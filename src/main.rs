/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `bbsd` — the entry point, ported from `src/main.c` and the parent half of
//! `src/net_server.c`.
//!
//! The order is `main()`'s: arguments, daemonize, server root, the startup directories, log,
//! configuration, badwords,
//! the EULA timestamp, the runtime directories, the menus and text files, the first load from
//! the database, then the listeners — and on `SIGTERM` the drain, then the exit. What the two
//! `fork()`-based halves of the original were for becomes task and state work:
//!
//! * `net_server()` accepted on both sockets from one `epoll` loop and `fork_server()`d per
//!   connection. [`net::Gateway`] holds the two limits and [`net::listen`] runs the loop; each
//!   accepted connection is a task ([`net`], [`ssh`]).
//! * `section_list_loader_launch()` started a second process that polled the database once a
//!   second for the whole life of the daemon. [`Loader::tick`] is that body, driven by a task
//!   here that stops when the daemon does — and by the *same* loader the startup pass used,
//!   because the forked child inherited the op-log cursor it had just read, and a periodic pass
//!   without that cursor appends new articles but never replays a change. A loader task that dies
//!   with the daemon still serving is relaunched under [`crate::loader::supervise`], which is
//!   the reap-and-relaunch branch of `net_server.c:835-875`.
//! * The `SYS_conf_reload` branch of `net_server.c:1019-1130` — `log_restart`, `load_conf`,
//!   `bwf_load`, the EULA `stat`, both menu trees, `load_file`, `bbs_backend_loader_load_sections`,
//!   then `kill(0, SIGUSR1)` so the children picked up the same — is [`reload_configuration`],
//!   run by `SIGHUP`. The last step has no equivalent: there are no children to tell, and the
//!   sessions read the published [`Arc`] snapshots the next time they draw a screen.
//!
//! Deviations worth naming up front:
//!
//! * The runtime is built here by hand rather than with `#[tokio::main]`, because `init_daemon()`
//!   is still a `fork()`: a runtime built before it would leave its worker threads nonexistent
//!   in the process that goes on serving.
//! * A start-up that never reached the accept loop leaves through C's `cleanup:` tail: the reason
//!   on the error stream, then `Main process exit after startup failure` and status `1`, which is
//!   what `main.c:243`/`699-734` settled on for every `goto cleanup`. The codes still match the
//!   original where it has a distinct one: `1` for a bad argument and for a refusal, `255` for the
//!   `-1` returns before the log is open, `254` for its `-2`.
//! * The five `var/*.shm` files `main.c:428-457` truncate are the SysV segment backing files
//!   and are not created at all. `trie_dict_init`, `article_block_init`, `section_list_init` and
//!   `lml_init` need no startup step either, since the pools are ordinary memory.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::UNIX_EPOCH;

use lbbs::bwf::Badwords;
use lbbs::config::{self, Config};
use lbbs::daemon::{self, Args};
use lbbs::db::Db;
use lbbs::deny_reg::DenyReg;
use lbbs::loader::{self, Loader};
use lbbs::log::{self, LogSink};
use lbbs::menu::MenuSet;
use lbbs::net::{self, Front, Gateway};
use lbbs::paths::{
    self, CONF_BBSD, CONF_BWF, CONF_DENY_REG, CONF_MENU, CONF_TOP10_MENU, DATA_EULA,
    DEFAULT_CONFIG_DIR, DEFAULT_DATA_DIR, DEFAULT_LOG_DIR, VAR_ARTICLE_CACHE_DIR, VAR_CHICKEN_DIR,
    VAR_EDIT_TEMP_DIR, VAR_SECTION_AID_LOC_DIR,
};
use lbbs::phpbb;
use lbbs::ssh;
use lbbs::state::AppState;
use lbbs::systemd;

/// `main()`'s successful return.
const EXIT_OK: u8 = 0;
/// `arg_error()`'s `exit(1)`.
const EXIT_USAGE: u8 = 1;
/// The `-1` returns of `main.c:266`, `283`, `288`, `295` and `net_server()`'s own failures.
const EXIT_STARTUP: u8 = 255;
/// `load_conf()` or `bwf_load()` failing, which `main.c:331`/`337` answered with `-2`.
const EXIT_CONFIG: u8 = 254;
/// `main.c:734`, `startup_failed ? 1 : 0`: a daemon that never served.
const EXIT_REFUSAL: u8 = 1;

/// The tokio worker stack, replacing the 2 MiB default. The C daemon gives every session a
/// forked child on the default 8 MiB process stack; a Rust session is one task on a worker, and
/// the `bbs_main -> bbs_center -> bbs_do_choice -> browse -> article_post` chain overflows 2 MiB
/// in an unoptimized build (the debug-only crash is the same nested poll that a release build
/// fits). Tied to the C child's stack, not to an arbitrary headroom figure.
const WORKER_STACK_BYTES: usize = 8 * 1024 * 1024;

/// The `cleanup:` (`main.c:583`) tail of a refusal (`main.c:699-721`). The reason is already on the error
/// stream, so what goes here is that the run ended *before* it served, plus — when the error
/// stream was not redirected there — the same words on stderr, because a supervisor that
/// restarts on any status must be able to tell refusal from shutdown.
fn refuse(display_error_log: bool) -> ExitCode {
    daemon::startup_refusal(display_error_log);
    code(EXIT_REFUSAL)
}

fn main() -> ExitCode {
    let argv: Vec<String> = std::env::args().collect();
    let argv0 = argv
        .first()
        .cloned()
        .unwrap_or_else(|| daemon::PROG_NAME.to_string());

    // main.c:247-268, handlers applied in argument order, so the first printing option wins.
    let flags = match daemon::parse(&argv) {
        Args::Help => {
            daemon::print_stderr(&daemon::usage(daemon::PROG_NAME));
            return code(EXIT_OK);
        }
        Args::Version => {
            daemon::print_stderr(&format!(
                "{}\n{}\n",
                daemon::app_info(),
                daemon::COPYRIGHT_INFO
            ));
            return code(EXIT_OK);
        }
        Args::CompileConfig => {
            daemon::print_stderr(&daemon::compile_config());
            return code(EXIT_OK);
        }
        Args::Invalid => {
            daemon::print_stderr("Invalid arguments\n");
            daemon::print_stderr(&daemon::usage(daemon::PROG_NAME));
            return code(EXIT_USAGE);
        }
        Args::Run(flags) => flags,
    };

    // main.c:272-276. C ignored the code of init_daemon() and carried on as a foreground
    // process; detaching is the point of the option, so the port stops instead.
    if !flags.foreground {
        if let Err(err) = daemon::init_daemon() {
            daemon::print_stderr(&format!("{err}\n"));
            return code(EXIT_STARTUP);
        }
    }

    // main.c:278-291: chdir(dirname(argv[0])) and then chdir("..").
    let root = match daemon::enter_server_root(&argv0) {
        Ok(root) => root,
        Err(err) => {
            daemon::print_stderr(&format!("{err}\n"));
            return code(EXIT_STARTUP);
        }
    };

    // main.c:293-298: the locale is part of the article cache header's format, so a server
    // without it writes different bytes than the C one. APP_INFO is printed where the C one was.
    if let Err(err) = daemon::apply_locale() {
        daemon::print_stderr(&format!("{err}\n"));
        return code(EXIT_STARTUP);
    }
    daemon::print_stderr(&format!("{}\n", daemon::app_info()));

    // main.c:302-308: rebase every relocatable path onto the startup directories and seed
    // `<data-dir>/data` from the install tree, which the already-chdir'd root resolves. Before
    // the log is open the failure detail only reaches the error stream.
    let config_dir = flags.config_dir.as_deref().unwrap_or(DEFAULT_CONFIG_DIR);
    let data_dir = flags.data_dir.as_deref().unwrap_or(DEFAULT_DATA_DIR);
    let log_dir = flags.log_dir.as_deref().unwrap_or(DEFAULT_LOG_DIR);
    if let Err(err) = paths::paths_init(config_dir, data_dir, log_dir, &root) {
        daemon::print_stderr(&format!("{err}\n"));
        return code(EXIT_CONFIG);
    }

    // main.c:310-314.
    let sink = match log::begin(&root) {
        Ok(sink) => sink,
        Err(err) => {
            daemon::print_stderr(&format!("{err}\n"));
            return code(EXIT_STARTUP);
        }
    };
    if flags.foreground {
        if flags.display_log {
            sink.redirect_common_to_console();
        }
        if flags.display_error_log {
            sink.redirect_error_to_console();
        }
    }
    if let Err(err) = sink.install() {
        daemon::print_stderr(&format!("{err}\n"));
        return code(EXIT_STARTUP);
    }
    tracing::info!("Starting {}", daemon::app_info());
    // main.c:326-330, including the CA certificate C rebases onto the configuration directory.
    tracing::info!(
        "Configuration directory {}, data directory {}, log directory {}",
        config_dir,
        data_dir,
        log_dir
    );
    paths::rebase_db_ca_cert(config_dir);

    // main.c:333-348, all of which answer -2.
    let config = match config::load(CONF_BBSD()) {
        Ok(config) => config,
        Err(err) => {
            tracing::error!("{err}");
            return code(EXIT_CONFIG);
        }
    };

    // main.c leaves the backend choice to the `BBS_backend` dispatch (`src/backend_*.c`).
    // A phpbb daemon whose worker cannot even be constructed refuses here, the way
    // `backend_phpbb_loader_init` (`backend_phpbb_loader.c:1011-1028`) refuses the start.
    if config.backend == config::Backend::Phpbb
        && phpbb::client::PhpbbClient::create(
            &config.phpbb_worker,
            &config.phpbb_root,
            &config.phpbb_daemon,
        )
        .is_none()
    {
        tracing::error!("bbs_backend_phpbb_create({}) error", config.phpbb_worker);
        return code(EXIT_CONFIG);
    }

    let badwords = match Badwords::load(root.join(CONF_BWF())) {
        Ok(badwords) => badwords,
        Err(err) => {
            tracing::error!("bwf_load({}) error: {err}", CONF_BWF());
            return code(EXIT_CONFIG);
        }
    };

    let deny_reg = match DenyReg::load(root.join(CONF_DENY_REG())) {
        Ok(deny_reg) => deny_reg,
        Err(err) => {
            tracing::error!("deny_reg_load({}) error: {err}", CONF_DENY_REG());
            return code(EXIT_CONFIG);
        }
    };

    // main.c:350-393: the EULA timestamp and the directories the article cache uses. From here
    // on a failure goes through `refuse`, which is where C's `goto cleanup` leads.
    let eula_tm = match file_mtime(&root.join(DATA_EULA())) {
        Some(tm) => tm,
        None => {
            tracing::error!("stat({}) error", DATA_EULA());
            return refuse(flags.display_error_log);
        }
    };
    if let Err(err) = create_dir(&root.join(VAR_ARTICLE_CACHE_DIR())) {
        tracing::error!("mkdir({}) error: {err}", VAR_ARTICLE_CACHE_DIR());
        return refuse(flags.display_error_log);
    }
    // main.c:366-377: one directory per cache width under the base one.
    for cols in lbbs::cache::ARTICLE_CACHE_WIDTHS {
        let dir = format!("{}/{}", VAR_ARTICLE_CACHE_DIR(), cols);
        if let Err(err) = create_dir(&root.join(&dir)) {
            tracing::error!("mkdir({dir}) error: {err}");
            return refuse(flags.display_error_log);
        }
    }
    if let Err(err) = create_dir(&root.join(VAR_SECTION_AID_LOC_DIR())) {
        tracing::error!("mkdir({}) error: {err}", VAR_SECTION_AID_LOC_DIR());
        return refuse(flags.display_error_log);
    }
    // The editor's recovery drafts (`22e8fd6`); C refuses to start without the directory too.
    if let Err(err) = create_dir(&root.join(VAR_EDIT_TEMP_DIR())) {
        tracing::error!("mkdir({}) error: {err}", VAR_EDIT_TEMP_DIR());
        return refuse(flags.display_error_log);
    }
    // The chicken records and the one log they share (`chicken.c:31-32`); without the directory
    // `create_a_egg` cannot write its egg and `chicken_main` answers its `-2`.
    if let Err(err) = create_dir(&root.join(VAR_CHICKEN_DIR)) {
        tracing::error!("mkdir({VAR_CHICKEN_DIR}) error: {err}");
        return refuse(flags.display_error_log);
    }

    // main.c:395-427: the install directory is claimed before the daemon touches anything a
    // running instance of the same directory also owns — for C the pool anchors and semaphore sets
    // that follow, for the port the cache files and the rows the loader writes. Both refusals answer
    // -2, and neither runs the cleanup that would unlink what the holder still uses.
    if let Err(err) = daemon::instance_lock(&root) {
        tracing::error!("{err}");
        return code(EXIT_CONFIG);
    }

    // main.c:429-482 need no database, so they run before the runtime is built;
    // the menus are read from disk by read_menu_file below.

    // The tokio runtime, built after the daemonize so no worker thread is ever forked.
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .thread_stack_size(WORKER_STACK_BYTES)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            tracing::error!("runtime construction error: {err}");
            daemon::instance_unlock();
            return refuse(flags.display_error_log);
        }
    };

    let startup = Startup {
        root,
        config,
        badwords,
        deny_reg,
        eula_tm,
        sink,
    };
    match runtime.block_on(serve(startup)) {
        // `main.c:580-581` keeps the server's code so the tail can tell three endings apart
        // (`main.c:699-721`): a start that never came up, a server that gave up on its loader,
        // and a stop that had to abandon a process. The first two leave with `1` and differ only
        // in wording; the third leaves with `0`, because that daemon did run.
        Ok((0, false)) => {
            tracing::info!("Main process exit normally");
            code(EXIT_OK)
        }
        Ok((0, true)) => {
            daemon::shutdown_incomplete();
            code(EXIT_OK)
        }
        Ok((status, _)) => {
            daemon::server_failure(status, flags.display_error_log);
            code(EXIT_REFUSAL)
        }
        Err(err) => {
            tracing::error!("{err}");
            // The install directory goes back before the refusal is written, which is the order
            // of C's `cleanup:` label; serve() already released it on the path that completed.
            daemon::instance_unlock();
            refuse(flags.display_error_log)
        }
    }
}

/// Everything the synchronous half of `main()` worked out for the async half.
struct Startup {
    root: PathBuf,
    config: Config,
    badwords: Badwords,
    deny_reg: DenyReg,
    eula_tm: i64,
    sink: LogSink,
}

/// The database, the in-memory state, both listeners and the loader task, then the drain.
async fn serve(startup: Startup) -> Result<(i32, bool), StartupError> {
    let Startup {
        root,
        config,
        badwords,
        deny_reg,
        eula_tm,
        sink,
    } = startup;

    // ssh_finalize() had no equivalent until the listeners existed: a server that cannot sign a
    // handshake cannot answer one connection, which is why net_server.c returned -1 here.
    let host_keys = ssh::load_host_keys(&root).map_err(|err| StartupError {
        message: err.to_string(),
    })?;
    let ssh_config = ssh::config(host_keys);

    let db = Db::connect(&config.db).await.map_err(|err| StartupError {
        message: format!("Db::connect() error: {err}"),
    })?;

    let state = AppState::new(config, db);
    state.publish_badwords(badwords);
    state.publish_deny_reg(deny_reg);
    state.set_eula_tm(eula_tm);

    // main.c:491-502, then the reload path's copy of the same two loads.
    let menus = read_menu_file(&root, CONF_MENU(), "bbs_menu")?;
    state.publish_menus(menus);
    let top10 = read_menu_file(&root, CONF_TOP10_MENU(), "top10_menu")?;
    state.publish_top10(top10);

    // main.c:504-511: every missing text file is a log line and nothing more.
    state.load_data_files(&root);

    // main.c:512-537: the boards, then the two user tables, the op cursor, all articles and the
    // per-user counters (`bbs_backend_loader_load_sections(1)` then
    // `bbs_backend_loader_initial_sync()`), before the first client can be accepted. The `Arc`
    // comes first because the loader that does this pass is the one that carries on doing them:
    // C's `section_list_loader_launch` forked (`backend_leafok_loader.c:1207-1210`), so the child kept the op
    // cursor `backend_leafok_loader.c:1178-1187` had read
    // — and a loader that starts a second one from scratch never replays an article change.
    let state = std::sync::Arc::new(state);
    let mut loader = Loader::new(std::sync::Arc::clone(&state), &root);
    loader.initial_load().await.map_err(|err| StartupError {
        message: format!("initial load error: {err}"),
    })?;

    // main.c:581-611: SIGHUP reloads, SIGTERM exits, SIGUSR1 reopens the logs, SIGPIPE is
    // ignored. The port's `SIGPIPE` equivalent is that a failed write is an `io::Error` the
    // session loops already turn into an end of session.
    spawn_signal_handlers(std::sync::Arc::clone(&state), sink.clone());

    // net_server.c:623-698: bind both sockets, or the daemon does not start. The two addresses
    // are kept because the startup `READY=1` of `net_server.c:792-808` reports them.
    let ports = state.config();
    let telnet_addr = listener_addr(&ports, ports.telnet_port);
    let ssh_addr = listener_addr(&ports, ports.ssh_port);
    let ws_addr = listener_addr(&ports, ports.ws_port);
    let telnet = net::bind(&telnet_addr).await.map_err(|err| StartupError {
        message: err.to_string(),
    })?;
    let ssh_listener = net::bind(&ssh_addr).await.map_err(|err| StartupError {
        message: err.to_string(),
    })?;
    // The WebSocket port defaults to 0, which keeps that listener closed (`net_server.c:662-670`).
    let ws_listener = if ports.ws_port != 0 {
        Some(net::bind(&ws_addr).await.map_err(|err| StartupError {
            message: err.to_string(),
        })?)
    } else {
        None
    };
    let ws_addr_bound = ws_listener.as_ref().map(|_| ws_addr.clone());
    drop(ports);

    let gateway = Gateway::new(std::sync::Arc::clone(&state), root.clone());

    // section_list_loader_launch(), as a task that stops when the daemon does — the same loader,
    // so the pass order starts from the cursor the startup pass left behind. Supervised: a loader
    // that dies while the daemon serves is relaunched, and the daemon stops with it if the
    // relaunch dies too quickly ([`crate::loader::supervise`]).
    let loader_task = tokio::spawn(loader::supervise(loader, root.clone()));

    // The two accept loops, which in C were the same epoll over two sockets.
    let telnet_task = tokio::spawn(net::listen(
        std::sync::Arc::clone(&gateway),
        telnet,
        Front::Telnet,
    ));
    let ssh_task = tokio::spawn(net::listen(
        std::sync::Arc::clone(&gateway),
        ssh_listener,
        Front::Ssh(ssh_config),
    ));
    let ws_task = ws_listener.map(|listener| {
        tokio::spawn(net::listen(
            std::sync::Arc::clone(&gateway),
            listener,
            Front::Ws,
        ))
    });

    // net_server.c:733-739, the line `Type=notify` makes `systemctl start` wait for. Both
    // listeners are bound and both accept loops are running, so nothing after it is startup.
    // `net_server.c:713-729` (`97b5108`): a configured WebSocket listener is named in the
    // startup status too.
    if let Some(ws) = ws_addr_bound {
        systemd::ready(&format!(
            "Listening at {telnet_addr} (Telnet), {ssh_addr} (SSH2) and {ws} (WebSocket)"
        ));
    } else {
        systemd::ready(&format!(
            "Listening at {telnet_addr} (Telnet) and {ssh_addr} (SSH2)"
        ));
    }

    // The parent loop of net_server.c:741-: every 100 ms either a reload pass or the exit flag.
    loop {
        tokio::select! {
            _ = state.shutdown() => break,
            _ = state.wait_reload() => {
                reload_configuration(&state, &root, &sink).await;
            }
        }
    }

    // net_server.c:741-749: the flag alone earns the `STOPPING=1`, and it goes out before the
    // children are told anything — here, before the sessions are drained.
    systemd::notify("STOPPING=1");

    tracing::info!("Main process exiting");
    // net_server.c:865-938: notify, wait 15 s, then stop waiting 5 s later.
    gateway.drain().await;
    telnet_task.abort();
    ssh_task.abort();
    if let Some(task) = ws_task {
        task.abort();
    }
    // main.c:626-683 in the other order: C cleans the loader up on every exit path, including a
    // startup failure, and the port's only exit path is this one. The supervisor keeps the
    // loader's own two clocks, so this await is bounded whether or not the pass finished.
    let _ = loader_task.await;

    // main.c:734-735: the reference this process took at startup goes back before the closing log
    // line. A child that inherited the descriptor would keep the directory from a second instance
    // anyway, and by here every one of them is drained.
    daemon::instance_unlock();

    // `net_server.c:1306`: what the parent's tail is told — `0` for a run that ended on a
    // shutdown request and `-2` for one that gave up on its loader — beside whether the escalation
    // abandoned a process (`net_server.c:1013`, `main.c:608`).
    Ok((state.server_status(), state.is_shutdown_incomplete()))
}

/// The reload branch of the C accept loop, minus the `kill(0, SIGUSR1)` that told the children.
///
/// A load that fails leaves the previous snapshot published where C would have dropped the
/// half-loaded one: the menus are swapped only once the whole file parses, because a session
/// that reaches a menu in the meantime would otherwise see an empty tree.
async fn reload_configuration(state: &std::sync::Arc<AppState>, root: &Path, sink: &LogSink) {
    systemd::notify("RELOADING=1");
    tracing::info!("Reload configuration");

    if sink.restart() < 0 {
        tracing::error!("Restart logging failed");
    }

    match config::load(CONF_BBSD()) {
        // The listeners already bound their addresses, so a changed `bbs_port` takes effect on
        // the next start — as it did in C, where the accept loop never re-bound.
        Ok(config) => state.publish_config(config),
        Err(err) => tracing::error!("Reload conf failed: {err}"),
    }

    match Badwords::load(root.join(CONF_BWF())) {
        Ok(badwords) => state.publish_badwords(badwords),
        Err(err) => tracing::error!("Reload BWF conf failed: {err}"),
    }

    match DenyReg::load(root.join(CONF_DENY_REG())) {
        Ok(deny_reg) => state.publish_deny_reg(deny_reg),
        Err(err) => tracing::error!("Reload deny_reg conf failed: {err}"),
    }

    match file_mtime(&root.join(DATA_EULA())) {
        Some(tm) => state.set_eula_tm(tm),
        None => tracing::error!("stat({}) error", DATA_EULA()),
    }

    match read_menu_file(root, CONF_MENU(), "bbs_menu") {
        Ok(menus) => state.publish_menus(menus),
        Err(err) => tracing::error!("{}", err.message),
    }
    match read_menu_file(root, CONF_TOP10_MENU(), "top10_menu") {
        Ok(menus) => state.publish_top10(menus),
        Err(err) => tracing::error!("{}", err.message),
    }

    state.load_data_files(root);

    let loader = Loader::new(std::sync::Arc::clone(state), root);
    if let Err(err) = loader.load_section_config().await {
        tracing::error!("bbs_backend_loader_load_sections(1) error: {err}");
    }

    // net_server.c:1128: reloaded, however many of the loads above answered with an error line.
    systemd::notify("READY=1");
}

/// `load_menu()`: read the file and hand the bytes to the parser, with C's error word.
fn read_menu_file(root: &Path, path: &str, name: &str) -> Result<MenuSet, StartupError> {
    let data = std::fs::read(root.join(path)).map_err(|err| StartupError {
        message: format!("load_menu({name}) error: {err}"),
    })?;
    MenuSet::parse(&data).map_err(|err| StartupError {
        message: format!("load_menu({name}) error: {err}"),
    })
}

/// `sin_addr = (hostaddr[0] != '\0' ? inet_addr(hostaddr) : INADDR_ANY)` (`net_server.c:644`):
/// an empty `bbs_ip`/`bbs_address` means every v4 address, not the local host.
fn listener_addr(config: &Config, port: u16) -> String {
    if config.bbs_address.is_empty() {
        format!("0.0.0.0:{port}")
    } else {
        format!("{}:{port}", config.bbs_address)
    }
}

/// `stat(path).st_mtim.tv_sec`, which `main.c:354` and the reload branch both read.
fn file_mtime(path: &Path) -> Option<i64> {
    let tm = std::fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()?;
    Some(tm.as_secs() as i64)
}

/// `mkdir(path, 0750)`, which the original tolerated `EEXIST` and nothing else.
fn create_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::DirBuilderExt;

    // `mode` is the only reason this needs to be mut, and it only exists on Unix.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    // No mode to ask for on Windows, where the directory inherits its ACL.
    #[cfg(unix)]
    builder.mode(0o750);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

/// The `sigaction` table of `main.c:539-570`, as tasks.
fn spawn_signal_handlers(state: std::sync::Arc<AppState>, sink: LogSink) {
    #[cfg(unix)]
    tokio::spawn(async move {
        use tokio::signal::unix::{SignalKind, signal};

        let mut hangup = signal(SignalKind::hangup()).expect("SIGHUP");
        let mut terminate = signal(SignalKind::terminate()).expect("SIGTERM");
        let mut interrupt = signal(SignalKind::interrupt()).expect("SIGINT");
        let mut reopen = signal(SignalKind::user_defined1()).expect("SIGUSR1");

        loop {
            tokio::select! {
                // `sig_hup_handler`: the flag the accept loop polls.
                _ = hangup.recv() => state.request_reload(),
                // `sig_term_handler`, and the same thing `shutdown_bbs` asks for.
                _ = terminate.recv() => state.exit(),
                // C installed no SIGINT handler, so the default disposition killed the daemon
                // at once; asking every session to close first is the gentler equivalent of a
                // ^C on a foreground `-f` run.
                _ = interrupt.recv() => state.exit(),
                // `sig_usr1_handler`, which the children ran and the parent ignored: the
                // daemon has the only copy of the two streams now.
                _ = reopen.recv() => {
                    if sink.restart() < 0 {
                        tracing::error!("Restart logging failed");
                    }
                }
            }
        }
    });

    // Windows delivers none of those: there is no SIGHUP to reload on and no SIGUSR1 to reopen the
    // logs with, which leaves the sink above with nothing to do. What it does deliver, the console
    // control events, all arrive through `ctrl_c`, and C had no handler for the ^C they stand for
    // beyond the default kill — the orderly exit above is the port's gentler version of it.
    #[cfg(not(unix))]
    {
        let _ = &sink;
        tokio::spawn(async move {
            while tokio::signal::ctrl_c().await.is_ok() {
                state.exit();
            }
        });
    }
}

/// A startup failure, in the words `main.c` wrote to the log before its `return`.
#[derive(Debug)]
struct StartupError {
    message: String,
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for StartupError {}

fn code(value: u8) -> ExitCode {
    ExitCode::from(value)
}

#[cfg(test)]
#[path = "../tests/test_main.rs"]
mod tests;
