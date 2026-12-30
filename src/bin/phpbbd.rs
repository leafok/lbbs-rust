/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2025-2026 Ling YE <leaflet@leafok.com> */
//! `phpbbd` — the standalone shared phpBB worker daemon (`utils/phpbb/phpbbd.c`).

// A Unix-domain-socket daemon; on Windows the binary only reports that it is unavailable.
#![cfg_attr(not(unix), allow(dead_code, unused_imports))]

use std::process::ExitCode;

use tokio::sync::watch;

use lbbs::config;
use lbbs::daemon;
use lbbs::paths::{
    self, DEFAULT_CONFIG_DIR, DEFAULT_DATA_DIR, DEFAULT_LOG_DIR, FILE_PATH_LEN,
    LOG_FILE_PHPBBD_ERROR, LOG_FILE_PHPBBD_INFO,
};
#[cfg(unix)]
use lbbs::phpbbd::{self, DaemonConfig};

const USAGE: &str = "Usage: phpbbd [-fhv] [--display-log] [--display-error-log] [--config-dir DIR] [--data-dir DIR] [--log-dir DIR]

  -f      --foreground            Run in foreground
  -h      --help                  Display help message
  -v      --version               Display version information
          --display-log           Display standard log information
          --display-error-log     Display error log information
          --config-dir DIR        Configuration directory [conf]
          --data-dir DIR          Data directory [var]
          --log-dir DIR           Log directory [log]

    If meet any bug, please report to <leaflet@leafok.com>
";

fn app_info() -> String {
    format!(
        "phpbbd {} build ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH
    )
}

struct Opts {
    foreground: bool,
    std_log_redir: bool,
    error_log_redir: bool,
    config_dir: Option<String>,
    data_dir: Option<String>,
    log_dir: Option<String>,
}

/// `arg_dir_set` (`phpbbd.c:1565-1573`): a directory option without a usable value
/// is the same `arg_error()` as an unknown one.
fn dir_value(args: &[String], i: usize) -> Result<String, ()> {
    match args.get(i) {
        Some(v) if !v.is_empty() && v.len() < FILE_PATH_LEN => Ok(v.clone()),
        _ => Err(()),
    }
}

/// `phpbbd_parse_args()` (`phpbbd.c:1597-1632`).
fn parse_args(args: &[String]) -> Result<Result<Opts, ExitCode>, ()> {
    let mut o = Opts {
        foreground: false,
        std_log_redir: false,
        error_log_redir: false,
        config_dir: None,
        data_dir: None,
        log_dir: None,
    };
    let mut i = 0;
    while i < args.len() {
        let step = match args[i].as_str() {
            "-f" | "--foreground" => {
                o.foreground = true;
                1
            }
            "-h" | "--help" => {
                eprint!("{USAGE}");
                return Ok(Err(ExitCode::SUCCESS));
            }
            "-v" | "--version" => {
                eprintln!("{}", app_info());
                eprintln!("{}", daemon::COPYRIGHT_INFO);
                return Ok(Err(ExitCode::SUCCESS));
            }
            "--display-log" => {
                o.std_log_redir = true;
                1
            }
            "--display-error-log" => {
                o.error_log_redir = true;
                1
            }
            "--config-dir" => {
                o.config_dir = Some(dir_value(args, i + 1)?);
                2
            }
            "--data-dir" => {
                o.data_dir = Some(dir_value(args, i + 1)?);
                2
            }
            "--log-dir" => {
                o.log_dir = Some(dir_value(args, i + 1)?);
                2
            }
            _ => return Err(()),
        };
        i += step;
    }
    Ok(Ok(o))
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    eprintln!("phpbbd requires Unix domain sockets");
    ExitCode::from(1)
}

#[cfg(unix)]
fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let opts = match parse_args(&args) {
        Err(()) => {
            eprintln!("Invalid arguments");
            eprint!("{USAGE}");
            return ExitCode::from(1);
        }
        Ok(Err(code)) => return code,
        Ok(Ok(o)) => o,
    };

    // C's daemon_service defaults to 1; `-f`/`--foreground` clears it.
    if !opts.foreground
        && let Err(err) = daemon::init_daemon()
    {
        eprintln!("init_daemon() error: {err:?}");
        return ExitCode::from(1);
    }

    let argv0 = std::env::args()
        .next()
        .unwrap_or_else(|| "phpbbd".to_string());
    let root = match daemon::enter_server_root(&argv0) {
        Ok(root) => root,
        Err(err) => {
            eprintln!("{err}");
            return ExitCode::from(1);
        }
    };
    if let Err(err) = daemon::apply_locale() {
        eprintln!("{err}");
        return ExitCode::from(1);
    }
    eprintln!("{}", app_info());

    let config_dir = opts.config_dir.as_deref().unwrap_or(DEFAULT_CONFIG_DIR);
    let data_dir = opts.data_dir.as_deref().unwrap_or(DEFAULT_DATA_DIR);
    let log_dir = opts.log_dir.as_deref().unwrap_or(DEFAULT_LOG_DIR);
    // `phpbbd.c:1714-1717`: paths_init() after the chdir to the install root and
    // before log_begin(); C answered a failure with -2.
    if let Err(err) = paths::paths_init(config_dir, data_dir, log_dir, &root) {
        eprintln!("{err}");
        return ExitCode::from(254);
    }

    let sink = match lbbs::log::begin_named(&root, LOG_FILE_PHPBBD_INFO(), LOG_FILE_PHPBBD_ERROR())
    {
        Ok(sink) => sink,
        Err(err) => {
            eprintln!("log_begin error: {err:?}");
            return ExitCode::from(1);
        }
    };
    if opts.foreground && opts.std_log_redir {
        sink.redirect_common_to_console();
    }
    if opts.foreground && opts.error_log_redir {
        sink.redirect_error_to_console();
    }
    if let Err(err) = sink.install() {
        eprintln!("log install error: {err:?}");
        return ExitCode::from(1);
    }
    tracing::info!("Starting {}", app_info());

    let config = match config::load(paths::CONF_BBSD()) {
        Ok(config) => config,
        Err(err) => {
            tracing::error!("load_conf({}) error: {err:?}", paths::CONF_BBSD());
            return ExitCode::from(1);
        }
    };
    if let Err(err) = phpbbd::preflight(&config) {
        tracing::error!("{err}");
        return ExitCode::from(1);
    }
    let cfg = DaemonConfig::from_config(&config);

    // Build the Tokio runtime after daemonise(), the same reason bbsd gives.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(err) => {
            tracing::error!("tokio runtime error: {err}");
            return ExitCode::from(1);
        }
    };
    runtime.block_on(async move {
        let (tx, rx) = watch::channel(false);
        let signals = tokio::spawn({
            let sink = sink.clone();
            let tx = tx.clone();
            async move {
                #[cfg(unix)]
                {
                    use tokio::signal::unix::{SignalKind, signal};
                    let mut term = signal(SignalKind::terminate()).expect("SIGTERM");
                    let mut int = signal(SignalKind::interrupt()).expect("SIGINT");
                    let mut hup = signal(SignalKind::hangup()).expect("SIGHUP");
                    loop {
                        tokio::select! {
                            _ = term.recv() => break,
                            _ = int.recv() => break,
                            _ = hup.recv() => {
                                if sink.restart() == 0 {
                                    tracing::info!("Reloaded log files");
                                } else {
                                    tracing::error!("log_restart() error");
                                }
                            }
                        }
                    }
                }
                #[cfg(not(unix))]
                {
                    let _ = tokio::signal::ctrl_c().await;
                }
                let _ = tx.send(true);
            }
        });

        let result = phpbbd::serve(cfg, rx).await;
        signals.abort();
        match result {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                tracing::error!("{err}");
                ExitCode::from(1)
            }
        }
    })
}
