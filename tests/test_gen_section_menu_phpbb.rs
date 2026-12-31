/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::{Value, json};

#[cfg(unix)]
fn write_file(path: &Path, text: &str) {
    fs::write(path, text).unwrap();
}

#[cfg(unix)]
static SEQ: AtomicU64 = AtomicU64::new(0);

#[cfg(unix)]
fn temp_dir(tag: &str) -> PathBuf {
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let dir =
        std::env::temp_dir().join(format!("lbbs_menu_phpbb_{tag}_{}_{n}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn rec(fields: &[(&str, Value)]) -> Value {
    let mut obj = serde_json::Map::new();
    for (k, v) in fields {
        obj.insert(k.to_string(), v.clone());
    }
    Value::Object(obj)
}

fn sample_records() -> Vec<Value> {
    vec![
        rec(&[
            ("type", json!("board")),
            ("board_id", json!(1)),
            ("parent_id", json!(0)),
            ("forum_type", json!(0)),
            ("name", json!("主分类")),
            ("description", json!("A &amp; B <b>forum</b>  \n  info")),
        ]),
        rec(&[
            ("type", json!("board")),
            ("board_id", json!(2)),
            ("parent_id", json!(1)),
            ("forum_type", json!(1)),
            ("name", json!("技术讨论区名称很长需要截断处理")),
            ("description", json!("讨论 &quot;技术&quot;")),
            ("moderator_1", json!("alice")),
            ("moderator_2", json!("bob")),
            ("article_count", json!(12)),
            ("can_read", json!(1)),
        ]),
        rec(&[
            ("type", json!("board")),
            ("board_id", json!(3)),
            ("parent_id", json!(1)),
            ("forum_type", json!(1)),
            ("name", json!("")),
            ("description", json!("")),
            ("article_count", json!(0)),
            ("can_read", json!(0)),
        ]),
    ]
}

#[test]
fn parse_boards_counts_forums_and_guest_readability() {
    let parsed = parse_boards(&sample_records()).unwrap();
    assert_eq!(parsed.forum_count, 2);
    assert_eq!(parsed.top_menu_level, MENU_LEVEL_GUEST);
    assert!(parse_boards(&[]).unwrap_err().contains("No phpBB forum"));
    // A category-only record set (forum_type 0) has no forum either.
    let only_cat = vec![sample_records().remove(0)];
    assert!(
        parse_boards(&only_cat)
            .unwrap_err()
            .contains("No phpBB forum")
    );
    // When no forum is guest-readable the top menu stays at user level.
    let mut records = sample_records();
    records[1]["can_read"] = json!(0);
    assert_eq!(
        parse_boards(&records).unwrap().top_menu_level,
        MENU_LEVEL_USER
    );
}

#[test]
fn filter_base_menu_drops_regenerated_and_unavailable_blocks() {
    let src = "# screen\n%menu M_SERVICE\ntitle 0, 0, \"S\"\n%\n%menu TOPMENU\ntitle 0, 0, \"X\"\n%\n%menu M_MAIL\ntitle 0, 0, \"M\"\n%\n%menu M__C1\ntitle 0, 0, \"KEEP\"\n%\n";
    assert_eq!(
        filter_base_menu(src),
        "# screen\n%menu M_SERVICE\ntitle 0, 0, \"S\"\n%\n%menu M__C1\ntitle 0, 0, \"KEEP\"\n%\n"
    );
}

#[test]
fn assemble_emits_top_menu_native_board_entries_and_unavailable_markers() {
    let parsed = parse_boards(&sample_records()).unwrap();
    let out = assemble(&parsed, "%menu M_SERVICE\ntitle 0, 0, \"S\"\n%\n");
    assert!(out.contains("%menu TOPMENU\n"));
    assert!(out.contains("@UNAVAILABLE 0, 0, 0, 0,   \"0Announce\""));
    assert!(out.contains("@LIST_SECTION_GROUP 11, 5, 1, 0,   \"EGroup\""));
    assert!(out.contains("@LIST_SECTION_ALL   0, 0, 1, 0,    \"Board\""));
    assert!(out.contains("%menu M_SERVICE"));
    assert!(!out.contains("!M_EGROUP"));
    assert!(!out.contains("M_BOARD"));
    assert!(!out.contains("@LIST_SECTION "));
    assert!(!out.contains("%menu M_MAIL"));
    let (top_text, top_menu) = top10_placeholders();
    assert!(top_text.contains(TOP_BANNER));
    assert!(top_menu.contains("%menu M_TOP10"));
}

// Spawns a real `php` process as the fake worker; the Windows CI leg runs the
// cross-built test binary under wine, which has no `php` on PATH.
#[cfg(unix)]
#[tokio::test]
async fn worker_request_and_run_write_menu_and_top10_placeholders() {
    let dir = temp_dir("run");
    let root = dir.join("root");
    fs::create_dir_all(root.join("conf")).unwrap();
    fs::create_dir_all(root.join("var")).unwrap();
    let worker = dir.join("lbbs-worker.php");
    let config_php = dir.join("config.php");
    write_file(&config_php, "<?php\n");
    write_file(
        &root.join("conf/menu.conf"),
        "%menu M_SERVICE\ntitle 0, 0, \"S\"\n%\n",
    );
    let script = r#"<?php
while (($line = fgets(STDIN)) !== false) {
    $req = json_decode($line, true);
    if (($req['action'] ?? '') === 'boards') {
        echo json_encode(['type' => 'board', 'board_id' => 1, 'parent_id' => 0,
            'forum_type' => 0, 'name' => '主分类', 'description' => 'Board'], JSON_UNESCAPED_UNICODE), "\n";
        echo json_encode(['type' => 'board', 'board_id' => 2, 'parent_id' => 1,
            'forum_type' => 1, 'name' => 'Tech', 'description' => '',
            'article_count' => 3, 'can_read' => 1], JSON_UNESCAPED_UNICODE), "\n";
        echo "{\"type\":\"end\",\"ok\":true}\n";
    } else {
        echo "{\"type\":\"end\",\"ok\":false,\"error\":\"unknown_action\"}\n";
    }
}
"#;
    write_file(&worker, script);

    let records = worker_request(&worker, dir.to_str().unwrap(), r#"{"action":"boards"}"#)
        .await
        .unwrap();
    assert_eq!(records.len(), 2);
    assert!(
        worker_request(&worker, dir.to_str().unwrap(), r#"{"action":"nope"}"#)
            .await
            .unwrap_err()
            .message
            .contains("unknown_action")
    );

    // Temporarily set the env vars the PHP script read. Tests in one binary run
    // concurrently, so keep this test as the only one touching them.
    unsafe {
        std::env::set_var("LBBS_PHPBB_WORKER", &worker);
        std::env::set_var("LBBS_PHPBB_ROOT", &dir);
    }
    let result = run(&[], &root).await;
    unsafe {
        std::env::remove_var("LBBS_PHPBB_WORKER");
        std::env::remove_var("LBBS_PHPBB_ROOT");
    }
    result.unwrap();
    let menu = fs::read_to_string(root.join("var/menu_merged.conf")).unwrap();
    assert!(menu.contains("@LIST_SECTION_GROUP 11, 5, 1, 0,"));
    assert!(!menu.contains("%menu M_BOARD\n"));
    assert!(!menu.contains("\"Tech\""));
    assert!(
        fs::read_to_string(root.join("var/bbs_top.txt"))
            .unwrap()
            .contains(TOP_BANNER)
    );
    assert!(
        fs::read_to_string(root.join("var/bbs_top_menu.conf"))
            .unwrap()
            .contains("%menu M_TOP10")
    );
    assert_eq!(
        run(&["a".into(), "b".into()], &root)
            .await
            .unwrap_err()
            .code,
        -1
    );

    let _ = fs::remove_dir_all(dir);
}
