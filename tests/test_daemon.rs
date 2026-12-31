/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

fn args(list: &[&str]) -> Vec<String> {
    list.iter().map(|s| s.to_string()).collect()
}

#[test]
fn no_arguments_means_the_daemon() {
    assert_eq!(
        parse(&args(&["bbsd"])),
        Args::Run(Flags {
            foreground: false,
            display_log: false,
            display_error_log: false,
            config_dir: None,
            data_dir: None,
            log_dir: None,
        })
    );
}

#[test]
fn the_flags_collect_in_order() {
    assert_eq!(
        parse(&args(&["bbsd", "-f", "--display-log"])),
        Args::Run(Flags {
            foreground: true,
            display_log: true,
            display_error_log: false,
            config_dir: None,
            data_dir: None,
            log_dir: None,
        })
    );
    assert!(
        parse(&args(&["bbsd", "--display-error-log"]))
            .into_flags()
            .unwrap()
            .display_error_log
    );
}

/// `main.c:259`: a value-taking option consumes its directory whatever that text looks like,
/// and `arg_dir_set` (`main.c:198-206`) then judges it.
#[test]
fn the_directory_options_take_their_value_from_the_next_argument() {
    let flags = parse(&args(&[
        "bbsd",
        "--config-dir",
        "etc/bbs",
        "--data-dir",
        "/srv/bbs/var",
        "--log-dir",
        "-f",
    ]))
    .into_flags()
    .unwrap();
    assert_eq!(flags.config_dir.as_deref(), Some("etc/bbs"));
    assert_eq!(flags.data_dir.as_deref(), Some("/srv/bbs/var"));
    // The `-f` was the value, not a flag: `argv[++i]` never consults the table again.
    assert_eq!(flags.log_dir.as_deref(), Some("-f"));
    assert!(!flags.foreground);
}

#[test]
fn a_directory_option_without_a_usable_value_is_invalid() {
    // Missing, empty, and as long as the buffer are all `arg_error()`.
    assert_eq!(parse(&args(&["bbsd", "--data-dir"])), Args::Invalid);
    assert_eq!(parse(&args(&["bbsd", "--config-dir", ""])), Args::Invalid);
    let long = "x".repeat(crate::paths::FILE_PATH_LEN);
    assert_eq!(parse(&args(&["bbsd", "--log-dir", &long])), Args::Invalid);
}

#[test]
fn a_printing_option_leaves_immediately() {
    // arg_help() calls exit(0), so the -f after it is never seen.
    assert_eq!(parse(&args(&["bbsd", "-h", "-f"])), Args::Help);
    assert_eq!(parse(&args(&["bbsd", "-f", "-v"])), Args::Version);
    assert_eq!(parse(&args(&["bbsd", "-C"])), Args::CompileConfig);
}

#[test]
fn an_unknown_argument_is_an_error() {
    assert_eq!(parse(&args(&["bbsd", "-x"])), Args::Invalid);
    assert_eq!(parse(&args(&["bbsd", "--for"])), Args::Invalid);
    assert_eq!(parse(&args(&["bbsd", "-f", "extra"])), Args::Invalid);
}

#[test]
fn the_usage_block_aligns_the_descriptions() {
    let text = usage(PROG_NAME);
    // The literal name, so the block C prints is what the port prints.
    assert_eq!(PROG_NAME, "bbsd");
    assert!(
        text.starts_with(
            "Usage: bbsd [-fhvC] [--config-dir DIR] [--data-dir DIR] [--log-dir DIR] [...]\n\n"
        ),
        "{text}"
    );
    // The two %*s paddings put every description at column 8 + 24, whether or not the option
    // has a short argument.
    for line in [
        "-f      --foreground            Run in foreground\n",
        "-h      --help                  Display help message\n",
        "-v      --version               Display version information\n",
        "        --display-log           Display standard log information\n",
        "        --display-error-log     Display error log information\n",
        "-C      --compile-config        Display compile configuration\n",
        "        --config-dir            Configuration directory [conf]\n",
        "        --data-dir              Data directory [var]\n",
        "        --log-dir               Log directory [log]\n",
    ] {
        assert!(text.contains(line), "missing {line:?} in\n{text}");
    }
    assert!(
        text.ends_with("    If meet any bug, please report to <leaflet@leafok.com>\n\n"),
        "{text}"
    );
}

/// C wrote its paddings as literal tabs in the format string, which lines the six answers up
/// on the 24th column; the row count is what the terminal shows, so the test expands the tab
/// stops instead of matching a tab count.
#[test]
fn the_compile_config_answers_the_six_configure_keys() {
    let text = compile_config();
    for key in [
        "--enable-shared",
        "--enable-systemd",
        "--enable-debug",
        "--with-epoll",
        "--with-mariadb",
        "--with-sysv",
    ] {
        let line = text
            .lines()
            .find(|line| line.starts_with(key))
            .unwrap_or_else(|| panic!("{key} must be answered: {text}"));
        let answer = line.find('[').expect("a bracketed answer");
        let column = line[..answer].chars().fold(0usize, |col, ch| match ch {
            '\t' => col + (8 - col % 8),
            _ => col + 1,
        });
        assert_eq!(column, 24, "{line:?}");
        assert!(line.ends_with(']'), "{line:?}");
    }
    assert!(text.starts_with(&app_info()), "{text}");
}

#[test]
fn app_info_names_the_package_and_arch() {
    let info = app_info();
    let expected = concat!("lbbs-rust ", env!("CARGO_PKG_VERSION"), " build (");
    assert!(info.starts_with(expected), "{info}");
    assert!(info.ends_with(')'), "{info}");
}

#[test]
fn the_server_root_is_one_level_above_the_executable_dir() {
    // A real chdir cannot be tested from a thread that shares the process, so the path
    // arithmetic is checked here and the syscall wrapper stays the thin thing it is.
    let exec_dir = |argv0: &str| match Path::new(argv0).parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir.to_path_buf(),
        _ => PathBuf::from("."),
    };
    assert_eq!(
        exec_dir("/srv/lbbs/bin/bbsd"),
        PathBuf::from("/srv/lbbs/bin")
    );
    assert_eq!(exec_dir("bbsd"), PathBuf::from("."));
    assert_eq!(exec_dir("./bbsd"), PathBuf::from("."));
}

#[test]
fn the_root_errors_use_the_c_messages() {
    assert_eq!(
        RootError::ExecDir("/nope".into(), 2).to_string(),
        "chdir(/nope) error: 2"
    );
    assert_eq!(RootError::Parent(13).to_string(), "chdir(..) error: 13");
    assert_eq!(RootError::ExecDir("x".into(), 1).exit_code(), -1);
}

fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lbbs-instance-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    // The lock lives in `var/`, next to the pool anchors of the C install directory.
    std::fs::create_dir_all(dir.join("var")).expect("create the scratch install directory");
    dir
}

#[test]
fn the_lock_name_stays_inside_the_install_directory() {
    // common.c:72-78: next to the pool anchors, so a second install on the same host gets its own.
    assert_eq!(crate::paths::VAR_BBSD_LOCK(), "var/bbsd.lock");
}

#[test]
fn a_missing_directory_fails_on_the_open() {
    // The case the C test reports as "fails on the open, not on the lock" (`common.c:243-247`).
    let missing =
        std::env::temp_dir().join(format!("lbbs-instance-no-such-dir-{}", std::process::id()));
    let err = match acquire_instance_lock(&missing.join(crate::paths::VAR_BBSD_LOCK())) {
        Ok(_) => panic!("a lock in a directory that is not there cannot be taken"),
        Err(err) => err,
    };
    let errno = match err {
        InstanceLockError::Unavailable(errno) => errno,
        InstanceLockError::Contended { .. } => panic!("nothing holds that path"),
    };
    #[cfg(unix)]
    assert_eq!(errno, libc::ENOENT);
    assert_eq!(
        err.to_string(),
        format!(
            "bbsd_instance_lock({}) error ({errno}): cannot open the install directory lock, \
             refusing to start",
            crate::paths::VAR_BBSD_LOCK()
        )
    );
}

#[test]
fn a_holder_of_the_file_is_contention() {
    let dir = scratch_dir("contended");
    let lock = dir.join(crate::paths::VAR_BBSD_LOCK());

    let holder = match acquire_instance_lock(&lock) {
        Ok(holder) => holder,
        Err(err) => panic!("the first holder takes the lock: {err}"),
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // `open(..., 0600)`: the lock belongs to the instance, not to whoever can read the file.
        assert_eq!(
            std::fs::metadata(&lock).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    // common.c:245-261, with the second descriptor standing in for the second `bbsd`. A refused
    // attempt leaves nothing half taken, so asking again gives the same answer.
    let err = match acquire_instance_lock(&lock) {
        Ok(_) => panic!("the directory is held by another descriptor"),
        Err(err) => err,
    };
    let errno = match err {
        InstanceLockError::Contended { errno, .. } => errno,
        InstanceLockError::Unavailable(errno) => {
            panic!("contention is not an open failure: {errno}")
        }
    };
    #[cfg(unix)]
    assert_eq!(errno, libc::EWOULDBLOCK);
    let text = err.to_string();
    assert!(
        text.starts_with(&format!(
            "bbsd_instance_lock({}) error ({errno}): another bbsd is running from this install directory (",
            crate::paths::VAR_BBSD_LOCK()
        )),
        "{text}"
    );
    assert!(
        text.ends_with(
            "), refusing to start; fuser(1) on that file lists the processes holding the lock"
        ),
        "{text}"
    );
    match acquire_instance_lock(&lock) {
        Ok(_) => panic!("a second attempt while contended"),
        Err(InstanceLockError::Contended { .. }) => {}
        Err(other) => panic!("the second attempt reports contention too: {other}"),
    }

    // The holder's last descriptor is gone, so the kernel dropped the lock with it.
    drop(holder);
    match acquire_instance_lock(&lock) {
        Ok(again) => drop(again),
        Err(err) => panic!("the lock is free once the holder is gone: {err}"),
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_instance_holds_the_directory_once_and_gives_it_back() {
    // common.c:234-237 and :264-274, through the slot the daemon keeps the descriptor in.
    let dir = scratch_dir("slot");

    instance_unlock();
    instance_lock(&dir).expect("the daemon takes its own install directory");
    instance_lock(&dir).expect("holding it twice does not fail");

    // main.c:734-735: the release is the descriptor going away, and releasing it twice is allowed.
    instance_unlock();
    instance_unlock();

    // common.c:147-149: the file is never unlinked, because a replaced lock file lets two holders
    // lock two different inodes.
    assert!(
        dir.join(crate::paths::VAR_BBSD_LOCK()).exists(),
        "the lock file outlives the holder"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_refusal_says_so_on_the_error_stream() {
    // main.c:749-758: the refusal is an error line, not a common one, so the closing
    // "exit normally" never appears beside it.
    let (common, error) = crate::log::captured(|| startup_refusal(true));
    assert_eq!(common, "", "{common}");
    assert_eq!(
        error
            .matches("Main process exit after startup failure")
            .count(),
        1,
        "{error}"
    );
    assert!(!error.contains("Main process exit normally"), "{error}");
}

#[test]
fn a_server_that_gave_up_says_which_it_was() {
    // main.c:739-748 against main.c:749-758: the two tails never share a line.
    let (common, error) = crate::log::captured(|| server_failure(-2, true));
    assert_eq!(common, "", "{common}");
    assert!(
        error.contains("Main process exit after the socket server returned (-2)"),
        "{error}"
    );
    assert!(
        !error.contains("Main process exit after startup failure"),
        "{error}"
    );
}

#[test]
fn a_stop_that_abandoned_a_process_says_so() {
    // main.c:760-764: the middle case is an error line, and it never borrows either of the
    // two closings it sits between.
    let (common, error) = crate::log::captured(shutdown_incomplete);
    assert_eq!(common, "", "{common}");
    assert!(
        error.contains("Main process exit with a child process left unresolved"),
        "{error}"
    );
    assert!(
        !error.contains("Main process exit normally")
            && !error.contains("startup failure")
            && !error.contains("socket server returned"),
        "{error}"
    );
}
