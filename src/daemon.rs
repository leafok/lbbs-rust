/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Command line, daemonization and server-root derivation, mirroring `src/main.c` and
//! `init_daemon()` from `src/init.c`.
//!
//! The C entry parses its arguments through a table of option descriptors, each with a handler
//! that either sets a flag or prints something and exits (`main.c:71-81`):
//!
//! ```text
//! -f  --foreground        Run in foreground
//! -h  --help              Display help message
//! -v  --version           Display version information
//!     --display-log       Display standard log information
//!     --display-error-log Display error log information
//! -C  --compile-config    Display compile configuration
//!     --config-dir DIR    Configuration directory [conf]
//!     --data-dir DIR      Data directory [var]
//!     --log-dir DIR       Log directory [log]
//! ```
//!
//! A value-taking option consumes the next argument as its directory (`main.c:259`); a missing,
//! empty, or `FILE_PATH_LEN`-long one is an argument error. Everything else is an error:
//! `Invalid arguments`, the usage block, and exit code 1. The handlers run in argument order,
//! so `bbsd -h -f` prints the usage and leaves before the `-f` is ever seen.
//!
//! After the arguments, the C process detaches from the terminal, moves into the server root
//! derived from its own location, and prints `APP_INFO` to stderr before the log is opened. The
//! two steps cannot be copied literally:
//!
//! * `setlocale(LC_ALL, "en_US.UTF-8")` is kept as [`apply_locale`], because C's startup
//!   refuses to run without that locale (`main.c:289-294`) and the port keeps the same startup
//!   contract. Since v1.14 the article cache header formats its UTC offset numerically rather
//!   than through libc's `strftime("%c %Z")`, so the locale no longer changes any server output.
//!   Every string the port writes is UTF-8 bytes it never hands to libc.
//! * Rust has no preprocessor build timestamp, so `app_info()` reports the package version and
//!   target architecture without the `on Nov 19 2026 09:41:02` tail.
//!
//! Once the startup directories exist, the daemon takes the install-directory lock
//! ([`instance_lock`], `main.c:391-423`) before it touches anything a running instance of the same
//! directory also owns, and releases it on the way out (`main.c:655-656`).

use std::io::Write;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// What `arg_usage()` prints as the program name (`main.c:103`): the literal string, not
/// `argv[0]`, so a call through a path or a symlink still reads the way the C help does. The
/// server root, by contrast, really is derived from `argv[0]` (`main.c:275-278`).
pub const PROG_NAME: &str = "bbsd";

/// One row of `arg_options` (`main.c:71-81`): the spellings, the description, whether the option
/// consumes the next argument as a directory (`takes_value`), and the handler it drives.
pub struct OptionSpec {
    pub short: &'static str,
    pub long: &'static str,
    pub description: &'static str,
    pub takes_value: bool,
}

/// `arg_options` (`main.c:71-81`), in order and with the same descriptions.
pub const OPTIONS: [OptionSpec; 9] = [
    OptionSpec {
        short: "-f",
        long: "--foreground",
        description: "Run in foreground",
        takes_value: false,
    },
    OptionSpec {
        short: "-h",
        long: "--help",
        description: "Display help message",
        takes_value: false,
    },
    OptionSpec {
        short: "-v",
        long: "--version",
        description: "Display version information",
        takes_value: false,
    },
    OptionSpec {
        short: "",
        long: "--display-log",
        description: "Display standard log information",
        takes_value: false,
    },
    OptionSpec {
        short: "",
        long: "--display-error-log",
        description: "Display error log information",
        takes_value: false,
    },
    OptionSpec {
        short: "-C",
        long: "--compile-config",
        description: "Display compile configuration",
        takes_value: false,
    },
    OptionSpec {
        short: "",
        long: "--config-dir",
        description: "Configuration directory [conf]",
        takes_value: true,
    },
    OptionSpec {
        short: "",
        long: "--data-dir",
        description: "Data directory [var]",
        takes_value: true,
    },
    OptionSpec {
        short: "",
        long: "--log-dir",
        description: "Log directory [log]",
        takes_value: true,
    },
];

/// What the arguments asked for.
#[derive(Debug, PartialEq, Eq)]
pub enum Args {
    /// Start the daemon with these settings.
    Run(Flags),
    /// `arg_help()`: print the usage and exit 0.
    Help,
    /// `arg_version()`: print `APP_INFO` and the copyright and exit 0.
    Version,
    /// `arg_compile_info()`: print the build configuration and exit 0.
    CompileConfig,
    /// `arg_error()`: `Invalid arguments`, the usage and exit 1.
    Invalid,
}

/// The flags the C globals `daemon_service`, `std_log_redir` and `error_log_redir` held, plus the
/// three directories `BBS_config_dir` / `BBS_data_dir` / `BBS_log_dir` (`common.c:162-164`)
/// carry once an option sets one.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Flags {
    /// `daemon_service`, inverted: the default is to detach.
    pub foreground: bool,
    pub display_log: bool,
    pub display_error_log: bool,
    /// `--config-dir`, `None` for the packaged default.
    pub config_dir: Option<String>,
    /// `--data-dir`, `None` for the packaged default.
    pub data_dir: Option<String>,
    /// `--log-dir`, `None` for the packaged default.
    pub log_dir: Option<String>,
}

impl Args {
    /// The flags of [`Args::Run`], or `None` for the options that print and leave.
    pub fn into_flags(self) -> Option<Flags> {
        match self {
            Args::Run(flags) => Some(flags),
            _ => None,
        }
    }
}

/// `arg_dir_set()` (`main.c:199-207`): a directory argument must be present, non-empty, and
/// shorter than `FILE_PATH_LEN`; anything else is `arg_error()`.
fn dir_value(argv: &[String], at: usize) -> Result<String, ()> {
    let value = argv.get(at + 1).map(String::as_str);
    match value {
        Some(value) if !value.is_empty() && value.len() < crate::paths::FILE_PATH_LEN => {
            Ok(value.to_string())
        }
        _ => Err(()),
    }
}

/// `main.c:244-266`: the two nested scans, with the handlers applied as they are matched and a
/// value-taking option consuming the next argument (`main.c:259`).
pub fn parse(argv: &[String]) -> Args {
    let mut flags = Flags::default();

    let mut index = 1;
    while index < argv.len() {
        let arg = &argv[index];
        let mut matched = false;
        let mut step = 1;
        for spec in OPTIONS {
            if (!spec.short.is_empty() && arg == spec.short) || arg == spec.long {
                let value = if spec.takes_value {
                    match dir_value(argv, index) {
                        Ok(value) => value,
                        Err(()) => return Args::Invalid,
                    }
                } else {
                    String::new()
                };
                match spec.long {
                    "--foreground" => flags.foreground = true,
                    "--help" => return Args::Help,
                    "--version" => return Args::Version,
                    "--display-log" => flags.display_log = true,
                    "--display-error-log" => flags.display_error_log = true,
                    "--compile-config" => return Args::CompileConfig,
                    "--config-dir" => flags.config_dir = Some(value),
                    "--data-dir" => flags.data_dir = Some(value),
                    "--log-dir" => flags.log_dir = Some(value),
                    _ => return Args::Invalid,
                }
                if spec.takes_value {
                    step = 2;
                }
                matched = true;
                break;
            }
        }
        if !matched {
            return Args::Invalid;
        }
        // The value of `--config-dir DIR` etc. is consumed with its option, exactly as `argv[++i]`.
        index += step;
    }

    Args::Run(flags)
}

/// `arg_usage()`, including the two `%*s` paddings that line the descriptions up.
pub fn usage(prog: &str) -> String {
    let mut out = format!(
        "Usage: {prog} [-fhvC] [--config-dir DIR] [--data-dir DIR] [--log-dir DIR] [...]\n\n"
    );
    for spec in OPTIONS {
        // fprintf("%s%*s%s%*s%s\n", short, 8 - len(short), "", long, 24 - len(long), "", desc)
        let short_pad = 8_usize.saturating_sub(spec.short.chars().count());
        let long_pad = 24_usize.saturating_sub(spec.long.chars().count());
        out.push_str(spec.short);
        out.push_str(&" ".repeat(short_pad));
        out.push_str(spec.long);
        out.push_str(&" ".repeat(long_pad));
        out.push_str(spec.description);
        out.push('\n');
    }
    out.push_str("\n    If meet any bug, please report to <leaflet@leafok.com>\n\n");
    out
}

/// `APP_INFO` (`common.c:26`): `PACKAGE_STRING " build (x86_64) on " __DATE__ " " __TIME__`.
pub fn app_info() -> String {
    format!(
        "lbbs-rust {} build ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH
    )
}

/// `COPYRIGHT_INFO` (`common.c:35-39`), reproduced with the original author line kept.
pub const COPYRIGHT_INFO: &str = concat!(
    "Copyright (C) 2004-2005, 2025-2027  Ling YE <leaflet@leafok.com>\n",
    "This program comes with ABSOLUTELY NO WARRANTY.\n",
    "This is free software, and you are welcome to redistribute it \n",
    "under certain conditions; see the GNU General Public License \n",
    "version 3 for details.\n"
);

/// `arg_compile_info()`. The C answers come from configure; the Rust equivalents are what the
/// crate actually depends on, so the six original keys are answered in place.
pub fn compile_config() -> String {
    format!("{}\n{}", app_info(), compile_flags())
}

/// The six configure answers shared by `bbsd` and `innbbsd` (`main.c:152-197`,
/// `innbbsd_main.c:148-193`).
pub fn compile_flags() -> String {
    let mut out = String::new();
    for (key, value) in [
        // No shared objects: the crate links statically.
        ("--enable-shared", "no"),
        // The three states of `Type=notify` are written by `systemd::notify` rather than by
        // libsystemd, and only a Linux system answers them.
        (
            "--enable-systemd",
            if cfg!(target_os = "linux") {
                "yes"
            } else {
                "no"
            },
        ),
        (
            "--enable-debug",
            if cfg!(debug_assertions) { "yes" } else { "no" },
        ),
        // tokio's IO driver is epoll(7) on Linux.
        (
            "--with-epoll",
            if cfg!(target_os = "linux") {
                "yes"
            } else {
                "no"
            },
        ),
        // sqlx speaks the MySQL protocol directly, no client library.
        ("--with-mariadb", "no"),
        // The pools are Arc<RwLock> in one process instead of shm segments. C added the option in
        // 1.10.2: without System V it maps the pools itself, keeps the lock words in a page of
        // their own (`lbbs_sem.h:8-24`) and waits by polling instead of on a semaphore
        // (`LBBS_SEM_POLL_INTERVAL_NS`), which is the build its new CI cell checks.
        ("--with-sysv", "no"),
    ] {
        out.push_str(&flag_line(key, value));
    }
    out
}

/// One `arg_compile_info()` row. C wrote the paddings into its format string — `\t\t` after every
/// name but `\t` after `--enable-systemd` — and what that lands on is the column the eight-column
/// tab stops put the bracket in: 24.
fn flag_line(key: &str, value: &str) -> String {
    let mut column = key.len();
    let mut out = String::from(key);
    while column < 24 {
        column += 8 - (column % 8);
        out.push('\t');
    }
    out.push_str(&format!("[{value}]\n"));
    out
}

/// `main.c:274-287`: `chdir(dirname(argv[0]))` and then `chdir("..")`.
///
/// The daemon loads every path relative to the server root, which the C executable assumes is
/// one level above the directory it was started from.
#[derive(Debug)]
pub enum RootError {
    /// `chdir(<dirname>) error: <errno>`
    ExecDir(String, i32),
    /// `chdir(..) error: <errno>`
    Parent(i32),
    /// The current directory could not be read back after both moves.
    Getcwd(i32),
}

impl std::fmt::Display for RootError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RootError::ExecDir(dir, errno) => write!(f, "chdir({dir}) error: {errno}"),
            RootError::Parent(errno) => write!(f, "chdir(..) error: {errno}"),
            RootError::Getcwd(errno) => write!(f, "getcwd() error: {errno}"),
        }
    }
}

impl RootError {
    /// C returned -1 from `main()` for both failures.
    pub fn exit_code(&self) -> i32 {
        -1
    }
}

pub fn enter_server_root(argv0: &str) -> Result<PathBuf, RootError> {
    // dirname("bbsd") is "." and dirname("/usr/bin/bbsd") is "/usr/bin". Path::parent() gives
    // Some("") for the former, which set_current_dir would reject.
    let exec_dir = match Path::new(argv0).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };

    let exec_dir_str = exec_dir.to_string_lossy().to_string();
    std::env::set_current_dir(&exec_dir)
        .map_err(|err| RootError::ExecDir(exec_dir_str, errno(&err)))?;
    std::env::set_current_dir("..").map_err(|err| RootError::Parent(errno(&err)))?;

    let root = std::env::current_dir().map_err(|err| RootError::Getcwd(errno(&err)))?;
    Ok(root.canonicalize().unwrap_or(root))
}

/// `main.c:289-294`: the locale C installs, and refuses to start without. It is the locale
/// libc's `strftime` writes an article cache header in, which is the one place the port hands a
/// formatted string rather than a byte it copied.
#[cfg(unix)]
pub fn apply_locale() -> Result<(), &'static str> {
    let name = c"en_US.UTF-8";
    if unsafe { libc::setlocale(libc::LC_ALL, name.as_ptr()) }.is_null() {
        return Err("setlocale(LC_ALL, en_US.UTF-8) error");
    }
    Ok(())
}

/// There is no locale to install on Windows: the UCRT rejects `en_US.UTF-8` as a name, which
/// would otherwise fail the check above and stop the daemon at startup even though no server
/// output depends on libc's locale.
#[cfg(not(unix))]
pub fn apply_locale() -> Result<(), &'static str> {
    Ok(())
}

/// C reported `errno` by number in these messages, so the OS error code is pulled back out.
fn errno(err: &std::io::Error) -> i32 {
    err.raw_os_error().unwrap_or(-1)
}

/// `init_daemon()` (`init.c:29-62`): the classic double fork, `setsid()` and `umask(022)`.
///
/// The parent of each fork exits with status 0, so a shell that started `bbsd &` returns
/// immediately while the daemon goes on without a controlling terminal. `_exit()` rather than
/// `exit()` because the C used it: the parent must not flush anything it had buffered.
///
/// The tokio runtime is built only after this returns, which is what keeps `fork()` away from
/// the runtime's worker threads.
#[cfg(unix)]
pub fn init_daemon() -> Result<(), DaemonError> {
    match unsafe { fork() } {
        Err(err) => return Err(err),
        Ok(pid) if pid > 0 => unsafe { libc::_exit(0) },
        Ok(_) => {}
    }

    // Become a session leader so the terminal it came from can no longer signal it.
    let sid = unsafe { libc::setsid() };
    if sid == -1 {
        return Err(DaemonError(errno(&std::io::Error::last_os_error())));
    }

    match unsafe { fork() } {
        Err(err) => return Err(err),
        Ok(pid) if pid > 0 => unsafe { libc::_exit(0) },
        Ok(_) => {}
    }

    // The process is no longer a session leader, so it can never reacquire a controlling
    // terminal; only the file mode is left to set.
    unsafe { libc::umask(0o022) };

    Ok(())
}

/// Windows has no `fork`, no session to leave and no `umask`, so `-d` keeps the process in the
/// foreground on the console it was started from. That is what a service wrapper or a scheduled
/// task wants in any case, and the failures this function could report are all detaching failures.
#[cfg(not(unix))]
pub fn init_daemon() -> Result<(), DaemonError> {
    Ok(())
}

/// `init_daemon()` failed; `main.c` ignored the code and carried on, which is the one place the
/// port refuses to do the same.
#[derive(Debug)]
pub struct DaemonError(pub i32);

impl std::fmt::Display for DaemonError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "fork()/setsid() error: {}", self.0)
    }
}

impl std::error::Error for DaemonError {}

#[cfg(unix)]
unsafe fn fork() -> Result<i32, DaemonError> {
    let pid = unsafe { libc::fork() };
    if pid == -1 {
        return Err(DaemonError(errno(&std::io::Error::last_os_error())));
    }
    Ok(pid)
}

/// The descriptor of the install-directory lock, the port of the `bbsd_lock_fd` static
/// (`common.c:222-226`). C caches it so one process can ask twice (`common.c:238-241`); the port
/// caches the `File` that owns it, so closing — and with it releasing — happens when the slot is
/// emptied or the process leaves.
static INSTANCE_LOCK: std::sync::Mutex<Option<std::fs::File>> = std::sync::Mutex::new(None);

/// `main.c:396-420`: the two refusals are picked by the `errno` the lock call leaves behind.
#[derive(Debug)]
pub enum InstanceLockError {
    /// Another `bbsd` of this install directory holds it. C reports `EWOULDBLOCK`; the port keeps
    /// the number so the log line reads the way the C one does.
    Contended { errno: i32, install_dir: String },
    /// Anything else: the file could not be opened, or the lock could not be trusted. The C arm
    /// says so in one sentence whatever the number was.
    Unavailable(i32),
}

impl std::fmt::Display for InstanceLockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InstanceLockError::Contended { errno, install_dir } => write!(
                f,
                "bbsd_instance_lock({}) error ({errno}): another bbsd is running from this \
                 install directory ({install_dir}), refusing to start; fuser(1) on that file \
                 lists the processes holding the lock",
                crate::paths::VAR_BBSD_LOCK()
            ),
            InstanceLockError::Unavailable(errno) => write!(
                f,
                "bbsd_instance_lock({}) error ({errno}): cannot open the install directory lock, \
                 refusing to start",
                crate::paths::VAR_BBSD_LOCK()
            ),
        }
    }
}

impl std::error::Error for InstanceLockError {}

impl InstanceLockError {
    /// `main.c:404-415`: the contended refusal names the directory it could not take, and falls
    /// back to `"?"` when even the current one cannot be read.
    fn contended(errno: i32) -> Self {
        let install_dir = std::env::current_dir()
            .map(|dir| dir.to_string_lossy().into_owned())
            .unwrap_or_else(|_| "?".to_string());
        InstanceLockError::Contended { errno, install_dir }
    }
}

/// Open `path` and take its non-blocking exclusive lock, the body of `bbsd_instance_lock()`
/// (`common.c:243-265`). The caller owns the returned descriptor: closing it is the release.
///
/// `flock` is per open file description, so a second handle to the same file within one process
/// contends exactly as another process would — which is what makes `acquire_instance_lock` the
/// testable half and [`instance_lock`] the one that has to remember it holds the lock.
pub fn acquire_instance_lock(path: &Path) -> Result<std::fs::File, InstanceLockError> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true).write(true).create(true);
    // `open(path, O_RDWR | O_CREAT | O_CLOEXEC, 0600)`. std marks every descriptor it opens
    // close-on-exec, so the `O_CLOEXEC` is already there; the mode has no Windows counterpart and
    // the ACL a fresh file inherits from `var/` stands in for it there.
    #[cfg(unix)]
    options.mode(0o600);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) => return Err(InstanceLockError::Unavailable(errno(&err))),
    };

    // The retry arm is C's: only a pending signal is worth asking again, since nothing else that
    // a non-blocking lock can answer is going to change on its own.
    #[cfg(unix)]
    let locked = loop {
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if rc == 0 {
            break Ok(());
        }
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EINTR) {
            break Err(err);
        }
    };
    #[cfg(not(unix))]
    let locked = file.try_lock().map_err(std::io::Error::from);

    match locked {
        Ok(()) => Ok(file),
        Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
            Err(InstanceLockError::contended(errno(&err)))
        }
        Err(err) => Err(InstanceLockError::Unavailable(errno(&err))),
    }
}

/// `bbsd_instance_lock()` (`common.c:228-266`), for the daemon that takes the directory once at
/// startup and keeps it until it exits. `install_dir` is the server root, so the lock sits next to
/// the pool anchors like C's relative `VAR_BBSD_LOCK` does.
pub fn instance_lock(install_dir: &Path) -> Result<(), InstanceLockError> {
    let mut slot = INSTANCE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    if slot.is_some() {
        return Ok(());
    }
    let file = acquire_instance_lock(&install_dir.join(crate::paths::VAR_BBSD_LOCK()))?;
    *slot = Some(file);
    Ok(())
}

/// `bbsd_instance_unlock()` (`common.c:268-278`): drop this process' reference, idempotent.
/// Anything that inherited the descriptor keeps the lock until it is gone, which is the note the C
/// parent carries at `main.c:655`.
pub fn instance_unlock() {
    let mut slot = INSTANCE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
    *slot = None;
}

/// Write a message where C used `fprintf(stderr, …)` for the argument handlers and `APP_INFO`.
pub fn print_stderr(text: &str) {
    let mut stderr = std::io::stderr();
    let _ = stderr.write_all(text.as_bytes());
    let _ = stderr.flush();
}

/// `main.c:701-710`, the tail of a run that *did* reach the accept loop and then gave up: C keeps
/// `net_server`'s code because the server failure is not a refusal to start, and says so on both
/// the error stream and stderr. `main.c:734` still answers `1`, so a supervisor restarts.
pub fn server_failure(status: i32, error_log_on_console: bool) {
    tracing::error!("Main process exit after the socket server returned ({status})");
    if !error_log_on_console {
        print_stderr(&format!(
            "bbsd: server failed, see {}\n",
            crate::paths::LOG_FILE_ERROR()
        ));
    }
}

/// `main.c:722-726`, the middle case: the stop was asked for and every stage of it ran, but the
/// escalation abandoned a process on the way out. C's exit code is still the ordinary one
/// (`main.c:734` fails only a daemon that never served), but the line says the shutdown was not
/// clean, so the log does not read as a normal stop.
pub fn shutdown_incomplete() {
    tracing::error!("Main process exit with a child process left unresolved");
}

/// `main.c:699-721`, the tail of a start-up that never reached the accept loop: the refusal on the
/// error stream and, unless `--display-error-log` already put that stream on stderr, the same words
/// there too — a supervisor that restarts on any status has to tell refusal from shutdown.
/// `main.c:734` turns this into the status the process leaves with.
pub fn startup_refusal(error_log_on_console: bool) {
    tracing::error!("Main process exit after startup failure");
    if !error_log_on_console {
        print_stderr(&format!(
            "bbsd: startup failed, see {}\n",
            crate::paths::LOG_FILE_ERROR()
        ));
    }
}

#[cfg(test)]
#[path = "../tests/test_daemon.rs"]
mod tests;
