/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use crate::config::Config;
use crate::phpbb::client::PhpbbClient;

static TEST_DIR_SEQ: AtomicU64 = AtomicU64::new(0);

fn temp_dir(tag: &str) -> PathBuf {
    let n = TEST_DIR_SEQ.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("lbbs_phpbbd_{tag}_{}_{n}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn write_file(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
}

fn config_with(daemon: &str, worker: &Path, root: &Path, count: i32) -> Config {
    let mut cfg = Config::default();
    cfg.phpbb_daemon = daemon.to_string();
    cfg.phpbb_worker = worker.to_string_lossy().into_owned();
    cfg.phpbb_root = root.to_string_lossy().into_owned();
    cfg.phpbb_worker_count = count;
    cfg
}

#[test]
fn error_end_escapes_quotes_and_control_chars() {
    let bytes = error_end("bad\"req", "line\n\ttab");
    assert_eq!(
        String::from_utf8(bytes).unwrap(),
        "{\"type\":\"end\",\"ok\":false,\"error\":\"bad\\\"req\",\"error_message\":\"line\\n\\ttab\"}\n"
    );
    assert_eq!(json_escape("a\\b\u{0001}中"), "a\\\\b\\u0001中");
}

#[test]
fn end_detector_matches_only_a_full_prefix_at_line_start() {
    let mut d = EndDetector::default();
    // A record line containing the prefix in the middle must not end the exchange.
    assert!(!d.feed(b"{\"type\":\"bulk\",\"x\":\"{\"type\":\"end\"}\n"));
    // Prefix split across chunks, then a line ending in \n.
    assert!(!d.feed(b"{\"type\":\"en"));
    assert!(d.feed(b"d\",\"ok\":true,\"count\":3}\n"));

    let mut d2 = EndDetector::default();
    assert!(!d2.feed(b"{\"type\":\"bulk\",\"pad\":\"xxxx"));
    assert!(!d2.feed(b"\"}\n"));
}

#[test]
fn preflight_checks_paths_and_worker_count() {
    let dir = temp_dir("preflight");
    let worker = dir.join("worker.php");
    let config_php = dir.join("config.php");
    let socket = dir.join("phpbbd.sock");
    write_file(&worker, "#!/bin/sh\n");
    write_file(&config_php, "<?php\n");

    let bad = config_with("", &worker, &dir, 4);
    assert!(preflight(&bad).unwrap_err().contains("phpbb_daemon"));
    let bad = config_with(socket.to_str().unwrap(), &dir.join("missing.php"), &dir, 4);
    assert!(
        preflight(&bad)
            .unwrap_err()
            .contains("Cannot read phpbb_worker")
    );
    let bad = config_with(socket.to_str().unwrap(), &worker, &dir.join("missing"), 4);
    assert!(preflight(&bad).unwrap_err().contains("config.php"));
    let bad = config_with(socket.to_str().unwrap(), &worker, &dir, 65);
    assert!(preflight(&bad).unwrap_err().contains("between 1 and 64"));
    let good = config_with(socket.to_str().unwrap(), &worker, &dir, 4);
    assert!(preflight(&good).is_ok());

    let _ = fs::remove_dir_all(dir);
}

#[tokio::test]
async fn open_socket_handles_stale_socket_and_refuses_live_socket() {
    let dir = temp_dir("socket");
    let path = dir.join("phpbbd.sock");
    let path_str = path.to_string_lossy().into_owned();

    // A regular file at the path is refused.
    write_file(&path, "not a socket");
    assert!(open_socket(&path_str).unwrap_err().contains("not a socket"));
    fs::remove_file(&path).unwrap();

    let guard = open_socket(&path_str).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o660
        );
    }
    assert!(
        open_socket(&path_str)
            .unwrap_err()
            .contains("already in use")
    );
    drop(guard);
    assert!(!path.exists(), "graceful drop unlinks the socket");

    // A dead listener's socket file is stale and gets replaced.
    let stale = StdUnixListener::bind(&path).unwrap();
    drop(stale);
    assert!(path.exists());
    let guard = open_socket(&path_str).unwrap();
    assert!(guard.listener.local_addr().is_ok());
    drop(guard);
    let _ = fs::remove_dir_all(dir);
}

fn fake_worker_script(log_path: &Path) -> String {
    let log = log_path.to_string_lossy();
    format!(
        r#"#!/bin/sh
LOG="{log}"
printf 'START %s\n' "$$" >> "$LOG"
while IFS= read -r line; do
  printf 'REQ %s %s\n' "$$" "$line" >> "$LOG"
  case "$line" in
    *'"action":"ping"'*)
      printf '{{"type":"end","ok":true,"worker_version":"1.2.3","pid":%s}}\n' "$$"
      ;;
    *'"action":"slow"'*)
      sleep 0.4
      printf '{{"type":"end","ok":true,"pid":%s}}\n' "$$"
      ;;
    *'"action":"slowA"'*)
      sleep 0.3
      printf '{{"type":"end","ok":true,"pid":%s}}\n' "$$"
      ;;
    *'"action":"slowB"'*)
      sleep 0.9
      printf '{{"type":"end","ok":true,"pid":%s}}\n' "$$"
      ;;
    *'"action":"queueC"'*)
      printf '{{"type":"end","ok":true,"id":"C","pid":%s}}\n' "$$"
      ;;
    *'"action":"queueD"'*)
      printf '{{"type":"end","ok":true,"id":"D","pid":%s}}\n' "$$"
      ;;
    *'"action":"bulk"'*)
      i=0
      while [ "$i" -lt 100 ]; do
        printf '{{"type":"bulk","i":%s}}\n' "$i"
        i=$((i+1))
      done
      printf '{{"type":"end","ok":true,"count":100}}\n'
      ;;
    *'"action":"stderr"'*)
      printf 'fake worker stderr marker\n' >&2
      printf '{{"type":"end","ok":true}}\n'
      ;;
    *'"action":"crash"'*)
      exit 7
      ;;
    *'"action":"hang"'*)
      sleep 30
      printf '{{"type":"end","ok":true}}\n'
      ;;
    *'"action":"snapshot"'*)
      printf '%s\n' '{{"type":"article","article_id":10,"thread_id":10,"board_id":2,"parent_post_id":10,"change_id":0,"sub_dt":1700000000,"poster_id":7,"visible":1,"lock":0,"ontop":0,"transship":0,"post_visibility":1,"topic_visibility":1,"action":"","entity":"post","revision":"r1","title":"Hello","author":"bob","sub_ip":"1.2.3.4","bbcode_uid":"u1","content":"line1\nline2 \"q\" 中"}}'
      printf '{{"type":"end","ok":true,"next_cursor":"101","has_more":0,"count":1}}\n'
      ;;
    *)
      printf '{{"type":"end","ok":false,"error":"unknown_action"}}\n'
      ;;
  esac
done
"#
    )
}

async fn raw_request(socket: &Path, req: &str) -> String {
    let mut stream = UnixStream::connect(socket).await.unwrap();
    stream
        .write_all(format!("{req}\n").as_bytes())
        .await
        .unwrap();
    let mut out = Vec::new();
    let _ = tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut out)).await;
    String::from_utf8_lossy(&out).into_owned()
}

fn pid_of(response: &str) -> Option<u32> {
    let rec: Value = serde_json::from_str(response.trim()).ok()?;
    rec.get("pid").and_then(Value::as_u64).map(|p| p as u32)
}

fn starts_count(log: &Path) -> usize {
    fs::read_to_string(log)
        .unwrap_or_default()
        .matches("START ")
        .count()
}

async fn wait_starts(log: &Path, at_least: usize) {
    for _ in 0..80 {
        if starts_count(log) >= at_least {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!(
        "expected at least {at_least} worker starts, saw {}",
        starts_count(log)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn serve_dispatches_fifo_reuses_workers_and_recovers_from_failures() {
    let dir = temp_dir("serve");
    let worker = dir.join("worker.sh");
    let log = dir.join("worker.log");
    let socket = dir.join("phpbbd.sock");
    write_file(&worker, &fake_worker_script(&log));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&worker, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let cfg = DaemonConfig {
        socket: socket.to_string_lossy().into_owned(),
        worker: worker.to_string_lossy().into_owned(),
        phpbb_root: dir.to_string_lossy().into_owned(),
        worker_count: 2,
        php_cli: "sh".to_string(),
    };
    let (tx, rx) = watch::channel(false);
    let runner = tokio::spawn(serve(cfg, rx));

    // Give the worker pool time to spawn.
    wait_starts(&log, 2).await;

    // #1 sequential requests reuse one persistent worker.
    let r1 = raw_request(&socket, r#"{"action":"ping"}"#).await;
    assert!(r1.contains(r#""ok":true"#), "{r1}");
    assert!(r1.contains(r#""worker_version":"1.2.3""#), "{r1}");
    let pid1 = pid_of(&r1).expect("pid in response");
    let r2 = raw_request(&socket, r#"{"action":"ping"}"#).await;
    assert_eq!(pid_of(&r2), Some(pid1), "sequential pings reuse one worker");

    // #2 a request split across writes still works.
    {
        let mut stream = UnixStream::connect(&socket).await.unwrap();
        stream.write_all(br#"{"action":"#).await.unwrap();
        tokio::time::sleep(Duration::from_millis(80)).await;
        stream.write_all(br#""ping"}"#).await.unwrap();
        stream.write_all(b"\n").await.unwrap();
        let mut out = Vec::new();
        stream.read_to_end(&mut out).await.unwrap();
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains(r#""ok":true"#), "{text}");
    }

    // #3 two concurrent slow requests use both workers.
    let (a, b) = tokio::join!(
        raw_request(&socket, r#"{"action":"slow"}"#),
        raw_request(&socket, r#"{"action":"slow"}"#)
    );
    let (pa, pb) = (pid_of(&a).unwrap(), pid_of(&b).unwrap());
    assert_ne!(pa, pb, "concurrent slow requests use different workers");

    // #4 waiting clients are served in FIFO order.
    {
        let mut c1 = UnixStream::connect(&socket).await.unwrap();
        let mut c2 = UnixStream::connect(&socket).await.unwrap();
        c1.write_all(b"{\"action\":\"slowA\"}\n").await.unwrap();
        c2.write_all(b"{\"action\":\"slowB\"}\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let mut c3 = UnixStream::connect(&socket).await.unwrap();
        let mut c4 = UnixStream::connect(&socket).await.unwrap();
        c3.write_all(b"{\"action\":\"queueC\"}\n").await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        c4.write_all(b"{\"action\":\"queueD\"}\n").await.unwrap();
        for mut c in [c1, c2, c3, c4] {
            let mut buf = Vec::new();
            let _ = tokio::time::timeout(Duration::from_secs(5), c.read_to_end(&mut buf)).await;
        }
        let text = fs::read_to_string(&log).unwrap();
        let pos_c = text.find(r#""action":"queueC""#).unwrap();
        let pos_d = text.find(r#""action":"queueD""#).unwrap();
        assert!(pos_c < pos_d, "queueC dispatched before queueD");
    }

    // #5 large output streams completely.
    let bulk = raw_request(&socket, r#"{"action":"bulk"}"#).await;
    assert!(
        bulk.contains(r#""type":"end","ok":true,"count":100"#),
        "end record"
    );
    assert_eq!(bulk.matches(r#"{"type":"bulk","#).count(), 100);

    // #6 a worker writing to stderr still answers normally (the CLI test checks
    //    that the daemon logs those lines to phpbbd_error.log).
    let stderr_resp = raw_request(&socket, r#"{"action":"stderr"}"#).await;
    assert!(stderr_resp.contains(r#""ok":true"#));

    // #7 a crashing worker reports worker_exit and respawns.
    let starts_before = starts_count(&log);
    let crash = raw_request(&socket, r#"{"action":"crash"}"#).await;
    assert!(crash.contains(r#""ok":false"#), "{crash}");
    assert!(crash.contains(r#""error":"worker_exit""#), "{crash}");
    wait_starts(&log, starts_before + 1).await;
    assert!(
        raw_request(&socket, r#"{"action":"ping"}"#)
            .await
            .contains(r#""ok":true"#)
    );

    // #8 disconnecting a hanging request kills its worker and respawns it.
    let starts_before = starts_count(&log);
    let mut hang = UnixStream::connect(&socket).await.unwrap();
    hang.write_all(b"{\"action\":\"hang\"}\n").await.unwrap();
    for _ in 0..40 {
        if fs::read_to_string(&log)
            .unwrap_or_default()
            .contains(r#""action":"hang""#)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    drop(hang);
    wait_starts(&log, starts_before + 1).await;

    // #9 malformed requests get an error end line, and the daemon client works.
    let bad = raw_request(&socket, "").await;
    assert!(bad.contains(r#""error":"invalid_request""#), "{bad}");
    let client = PhpbbClient::create("", "", &socket.to_string_lossy()).unwrap();
    let ping = client.ping().await.unwrap();
    assert_eq!(ping.worker_version, "1.2.3");
    let mut articles = Vec::new();
    let (cursor, has_more) = client.snapshot("0", 200, &mut articles).await.unwrap();
    assert_eq!(cursor, "101");
    assert_eq!(has_more, 0);
    assert_eq!(articles.len(), 1);
    assert_eq!(articles[0].title, "Hello");

    // #10 shutdown closes the socket.
    tx.send(true).unwrap();
    tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(!socket.exists());
    let _ = fs::remove_dir_all(dir);
}
