/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `innbbsd` — the standalone NNTP bridge (`utils/innbbsd/innbbsd_main.c`).

use std::process::ExitCode;
use std::time::Duration;

use lbbs::daemon;
use lbbs::db::Db;
use lbbs::innbbsd::store::BridgeEnv;
use lbbs::innbbsd::{BridgeConfig, passive};
use lbbs::paths::{
    self, DEFAULT_CONFIG_DIR, DEFAULT_DATA_DIR, DEFAULT_LOG_DIR, FILE_PATH_LEN,
    LOG_FILE_INNBBSD_ERROR, LOG_FILE_INNBBSD_INFO,
};

const INNBBSD_VERSION: &str = "2.0.0";

fn app_info() -> String {
    format!(
        "innbbsd-rust {INNBBSD_VERSION} build ({})",
        std::env::consts::ARCH
    )
}

/// `innbbsd_main.c:114-123`: the header names the directory options, and the table prints each
/// long option in a 24-column before its description.
const USAGE: &str = "Usage: innbbsd [-fhvC] [--check] [--display-log] [--display-error-log] [--config-dir DIR] [--data-dir DIR] [--log-dir DIR]

-f      --foreground            Run in foreground
-h      --help                  Display help message
-v      --version               Display version information
        --check                 Validate configuration and database, then exit
        --display-log           Display standard log information
        --display-error-log     Display error log information
        --config-dir            Configuration directory [conf]
        --data-dir              Data directory [var]
        --log-dir               Log directory [log]
-C      --compile-config        Display compile configuration

    If meet any bug, please report to <leaflet@leafok.com>
";

struct Opts {
    foreground: bool,
    check: bool,
    std_log_redir: bool,
    error_log_redir: bool,
    config_dir: Option<String>,
    data_dir: Option<String>,
    log_dir: Option<String>,
}

/// `arg_dir_set` (`innbbsd_main.c:195-203`): a directory option without a usable value is the
/// same `arg_error()` as an unknown one.
fn dir_value(args: &[String], i: usize) -> Result<String, ()> {
    match args.get(i) {
        Some(v) if !v.is_empty() && v.len() < FILE_PATH_LEN => Ok(v.clone()),
        _ => Err(()),
    }
}

fn parse_args(args: &[String]) -> Result<Result<Opts, ExitCode>, ()> {
    let mut o = Opts {
        foreground: false,
        check: false,
        std_log_redir: false,
        error_log_redir: false,
        config_dir: None,
        data_dir: None,
        log_dir: None,
    };
    // `:315-330`: a value-taking option consumes the next argument as its directory.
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
                eprintln!("Copyright (C) 2003-2008, 2026-2027  Ling YE <leaflet@leafok.com>");
                return Ok(Err(ExitCode::SUCCESS));
            }
            "--check" => {
                o.check = true;
                o.foreground = true;
                1
            }
            "--display-log" => {
                o.std_log_redir = true;
                1
            }
            "--display-error-log" => {
                o.error_log_redir = true;
                1
            }
            "-C" | "--compile-config" => {
                eprintln!("{}", app_info());
                eprint!("{}", daemon::compile_flags());
                return Ok(Err(ExitCode::SUCCESS));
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

/// Resolve `conf/`, `log/` and `data/` relative to the binary, as `bbsd` does: installed it is
/// `<prefix>/bin/innbbsd` (one level down); in the source tree `utils/innbbsd/innbbsd` (two).
fn enter_root(argv0: &str) -> Result<std::path::PathBuf, String> {
    let exec_dir = match std::path::Path::new(argv0).parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => std::path::PathBuf::from("."),
    };
    std::env::set_current_dir(&exec_dir)
        .map_err(|e| format!("chdir({}) error: {e}", exec_dir.display()))?;
    std::env::set_current_dir("..").map_err(|e| format!("chdir(..) error: {e}"))?;
    let has_conf = |p: &std::path::Path| {
        p.join("conf/bbsd.conf").exists() || p.join("conf/bbsd.conf.default").exists()
    };
    let here = std::env::current_dir().map_err(|e| format!("getcwd error: {e}"))?;
    if !has_conf(&here) {
        std::env::set_current_dir("..").map_err(|e| format!("chdir(..) error: {e}"))?;
    }
    let root = std::env::current_dir().map_err(|e| format!("getcwd error: {e}"))?;
    Ok(root.canonicalize().unwrap_or(root))
}

async fn preflight(cfg: &BridgeConfig, db: &Db) -> Result<(), String> {
    if cfg.disabled() {
        return Err("Both innd_port and news_server are unset: nothing to do".to_string());
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM innd_conf")
        .fetch_optional(db.pool())
        .await
        .map_err(|e| format!("Query error: {e} [SELECT COUNT(*) FROM innd_conf]"))?
        .unwrap_or(0);
    if count == 0 {
        return Err("innd_conf has no row: configure at least one newsgroup".to_string());
    }
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM user_list WHERE UID = ?")
        .bind(cfg.innd_uid as i64)
        .fetch_optional(db.pool())
        .await
        .map_err(|e| format!("Query error: {e} [SELECT COUNT(*) FROM user_list]"))?
        .unwrap_or(0);
    if count == 0 {
        tracing::error!(
            "Warning: innd_uid {} is not in user_list; inbound articles are still stored under bbs.username/nickname",
            cfg.innd_uid
        );
    }
    Ok(())
}

#[tokio::main]
async fn main() -> ExitCode {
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

    if !opts.foreground
        && let Err(err) = daemon::init_daemon()
    {
        eprintln!("init_daemon() error: {err:?}");
        return ExitCode::from(1);
    }

    let argv0 = std::env::args()
        .next()
        .unwrap_or_else(|| "innbbsd".to_string());
    let root = match enter_root(&argv0) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = daemon::apply_locale() {
        eprintln!("{e}");
        return ExitCode::from(1);
    }

    eprintln!("{}", app_info());

    // `innbbsd_main.c:370-375`: rebase the relocatable paths and seed `<data-dir>/data` from
    // the install root, after the chdir and before the log opens. C answers a failure with 1.
    let config_dir = opts.config_dir.as_deref().unwrap_or(DEFAULT_CONFIG_DIR);
    let data_dir = opts.data_dir.as_deref().unwrap_or(DEFAULT_DATA_DIR);
    let log_dir = opts.log_dir.as_deref().unwrap_or(DEFAULT_LOG_DIR);
    if let Err(err) = paths::paths_init(config_dir, data_dir, log_dir, &root) {
        eprintln!("{err}");
        return ExitCode::from(1);
    }

    let sink =
        match lbbs::log::begin_named(&root, LOG_FILE_INNBBSD_INFO(), LOG_FILE_INNBBSD_ERROR()) {
            Ok(s) => s,
            Err(e) => {
                eprintln!("log_begin error: {e:?}");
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
    // `innbbsd_main.c:392-393`. Unlike bbsd, innbbsd never rebases `DB_ca_cert`, so the port
    // leaves the certificate on its packaged default path.
    tracing::info!(
        "Configuration directory {}, data directory {}, log directory {}",
        config_dir,
        data_dir,
        log_dir
    );

    let config = match lbbs::config::load(paths::CONF_BBSD()) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("load_conf({}) error: {e:?}", paths::CONF_BBSD());
            return ExitCode::from(1);
        }
    };
    let cfg = BridgeConfig::from_config(&config);
    let env = BridgeEnv {
        bbs_id: config.bbs_id.clone(),
        bbs_name: config.bbs_name.clone(),
        bbs_server: config.bbs_server.clone(),
        bbs_sys_id: config.sys_id,
        innd_uid: cfg.innd_uid,
    };

    let db = match Db::connect(&config.db).await {
        Ok(db) => db,
        Err(e) => {
            tracing::error!("db_open() error: {e}");
            return ExitCode::from(1);
        }
    };
    if let Err(msg) = preflight(&cfg, &db).await {
        tracing::error!("{msg}");
        return ExitCode::from(1);
    }
    if opts.check {
        tracing::info!("Configuration and database check passed");
        return ExitCode::SUCCESS;
    }

    tracing::info!(
        "innbbsd ready: innd_port={} news_server={} news_port={} innd_uid={} interval={} out_mode={} timeout={} peer_idle={} max_article={}",
        cfg.innd_port,
        if cfg.news_server.is_empty() {
            "(none)"
        } else {
            &cfg.news_server
        },
        cfg.news_port,
        cfg.innd_uid,
        cfg.innd_interval,
        if cfg.out_ihave { "ihave" } else { "post" },
        cfg.timeout,
        cfg.peer_idle,
        cfg.max_article
    );

    let (tx, rx) = tokio::sync::watch::channel(false);
    let bind_addr = config.bbs_address.clone();
    let pool = db.pool().clone();
    let run_cfg = cfg.clone();
    let run_env = env.clone();
    let runner = tokio::spawn(async move {
        passive::run(run_cfg, run_env, pool, &bind_addr, rx).await;
    });

    // SIGTERM/SIGINT stop the daemon; SIGHUP reloads the configuration (`peer_idle`, interval and
    // the rest are read per use, while a changed listener needs a restart).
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
                    tracing::info!("Reloading configuration");
                    match lbbs::config::load(paths::CONF_BBSD()) {
                        Ok(c) => {
                            let new_cfg = BridgeConfig::from_config(&c);
                            tracing::info!("Configuration reloaded (innd_access and innd_conf are read per use)");
                            if new_cfg.innd_port != cfg.innd_port || c.bbs_address != config.bbs_address {
                                tracing::error!(
                                    "innd_port/bbs_address changed ({}/{} -> {}/{}): restart required",
                                    cfg.innd_port,
                                    config.bbs_address,
                                    new_cfg.innd_port,
                                    c.bbs_address
                                );
                            }
                        }
                        Err(e) => tracing::error!("load_conf({}) error: {e:?}", paths::CONF_BBSD()),
                    }
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }

    tracing::info!("Shutting down: closing peers and database");
    let _ = tx.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(2), runner).await;
    db.pool().close().await;
    tracing::info!("innbbsd stopped");
    ExitCode::SUCCESS
}
