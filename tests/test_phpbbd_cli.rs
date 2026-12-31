/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! CLI and relocated-layout tests for the `phpbbd` and `gen_section_menu_phpbb` binaries.
#![cfg(unix)]

use std::fs;
use std::io::{Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

static SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("lbbs_cli_{tag}_{}_{n}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn output(cmd: &mut Command) -> (i32, String) {
    let out = cmd.output().unwrap();
    (
        out.status.code().unwrap_or(-1),
        format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        ),
    )
}

#[test]
fn phpbbd_rejects_bad_arguments_and_prints_help_and_version() {
    let bin = env!("CARGO_BIN_EXE_phpbbd");
    assert_eq!(output(Command::new(bin).arg("-h")).0, 0);
    let (code, usage) = output(Command::new(bin).arg("--help"));
    assert_eq!(code, 0);
    assert!(usage.contains("--config-dir DIR"), "{usage}");

    let (code, version) = output(Command::new(bin).arg("-v"));
    assert_eq!(code, 0);
    assert!(version.contains("phpbbd "), "{version}");

    for args in [
        vec!["--data-dir"],
        vec!["--data-dir", ""],
        vec!["--no-such-option"],
    ] {
        let (code, text) = output(Command::new(bin).args(&args));
        assert_eq!(code, 1, "args {args:?}");
        assert!(text.contains("Invalid arguments"), "{text}");
    }
}

#[test]
fn gen_section_menu_phpbb_rejects_extra_arguments() {
    let bin = env!("CARGO_BIN_EXE_gen_section_menu_phpbb");
    let (code, text) = output(Command::new(bin).args(["a", "b"]));
    assert_eq!(code, 255);
    assert!(
        text.contains("Usage: php gen_section_menu_phpbb.php [data-dir]"),
        "{text}"
    );
}

fn wait_for_socket(path: &Path, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if UnixStream::connect(path).is_ok() {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn phpbbd_boots_on_relocated_directories_and_shuts_down_cleanly() {
    let dir = temp_dir("relocated");
    let conf_dir = dir.join("conf");
    let var_dir = dir.join("var");
    let log_dir = dir.join("log");
    for d in [&conf_dir, &var_dir, &log_dir] {
        fs::create_dir_all(d).unwrap();
    }
    let worker = dir.join("worker.sh");
    let config_php = dir.join("config.php");
    let socket = var_dir.join("phpbbd.sock");
    fs::write(&config_php, "<?php\n").unwrap();
    fs::write(
        &worker,
        "#!/bin/sh\nwhile IFS= read -r line; do\n  case \"$line\" in\n    *'\"action\":\"stderr\"'*) printf 'fake worker stderr marker\\n' >&2 ;;\n  esac\n  printf '{\"type\":\"end\",\"ok\":true,\"worker_version\":\"9.9.9\"}\\n'\ndone\n",
    )
    .unwrap();
    fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(
        conf_dir.join("bbsd.conf"),
        format!(
            "backend phpbb\nphpbb_worker {}\nphpbb_root {}\nphpbb_daemon {}\nphpbb_worker_count 2\n",
            worker.display(),
            dir.display(),
            socket.display()
        ),
    )
    .unwrap();

    let mut child = Command::new(env!("CARGO_BIN_EXE_phpbbd"))
        .env("LBBS_PHP_CLI", "sh")
        .args([
            "-f",
            "--config-dir",
            conf_dir.to_str().unwrap(),
            "--data-dir",
            var_dir.to_str().unwrap(),
            "--log-dir",
            log_dir.to_str().unwrap(),
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    assert!(
        wait_for_socket(&socket, Duration::from_secs(10)),
        "phpbbd did not bind the relocated socket"
    );
    assert!(log_dir.join("phpbbd.log").exists());
    assert!(log_dir.join("phpbbd_error.log").exists());
    assert!(
        var_dir.join("data").exists(),
        "paths_init created <data-dir>/data"
    );

    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(b"{\"action\":\"ping\"}\n").unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    assert!(resp.contains("\"ok\":true"), "{resp}");
    assert!(resp.contains("\"worker_version\":\"9.9.9\""), "{resp}");

    // Worker stderr lands in phpbbd_error.log with the worker slot prefix.
    let mut stream = UnixStream::connect(&socket).unwrap();
    stream.write_all(b"{\"action\":\"stderr\"}\n").unwrap();
    let mut resp = String::new();
    stream.read_to_string(&mut resp).unwrap();
    assert!(resp.contains("\"ok\":true"), "{resp}");
    let err_log = log_dir.join("phpbbd_error.log");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let text = fs::read_to_string(&err_log).unwrap_or_default();
        if text.contains("fake worker stderr marker") && text.contains("phpBB worker[") {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "worker stderr not logged: {text}"
        );
        thread::sleep(Duration::from_millis(50));
    }

    // Graceful SIGTERM removes the socket.
    let status = Command::new("kill")
        .arg("-TERM")
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(status.success());
    let _ = child.wait();
    assert!(!socket.exists(), "graceful shutdown unlinks the socket");
    let _ = fs::remove_dir_all(dir);
}
