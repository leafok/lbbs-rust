/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026 Ling YE <leaflet@leafok.com> */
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
fn plain_text_strips_tags_decodes_entities_and_collapses_space() {
    assert_eq!(
        menu_plain_text("A &amp; B <b>forum</b>  \n  &#x4E2D;&#25991; &nbsp; x"),
        "A & B forum 中文 \u{00a0} x"
    );
}

#[test]
fn mb_strcut_respects_utf8_boundaries() {
    assert_eq!(mb_strcut("技术讨论区", 7), "技术");
    assert_eq!(mb_strcut("abc", 10), "abc");
    assert_eq!(menu_section_name(&sample_records()[1]), "技术讨论区名");
    assert_eq!(menu_section_name(&sample_records()[2]), "f3");
}

#[test]
fn masters_and_pad_match_php_widths() {
    let masters = menu_masters(&rec(&[
        ("moderator_1", json!("abcdefghijklmnop")),
        ("moderator_2", json!("bob")),
    ]));
    assert_eq!(masters, "abcdefghijkl bob");
    assert_eq!(menu_pad("水区", 20), format!("水区{}", " ".repeat(16)));
    assert_eq!(menu_class_title("水区"), "[水区]      ");
    assert_eq!(menu_escape("a\\b\"c'd"), "a\\\\b\\\"c\\'d");
    assert_eq!(
        menu_title(0, "水区", "Test", "T", ""),
        format!(
            "     0 ＋  Test{}[水区]      T{}诚征版主中",
            " ".repeat(16),
            " ".repeat(21)
        )
    );
}

#[test]
fn parse_boards_keeps_worker_order_and_guest_levels() {
    let parsed = parse_boards(&sample_records()).unwrap();
    assert_eq!(parsed.categories.len(), 1);
    assert_eq!(parsed.categories[0].title, "A & B forum info");
    assert_eq!(parsed.forums.len(), 2);
    assert_eq!(parsed.forums[0].sname, "技术讨论区名");
    assert_eq!(parsed.forums[0].masters, "alice bob");
    assert_eq!(parsed.forums[1].level, MENU_LEVEL_USER);
    assert_eq!(parsed.groups.len(), 1);
    assert_eq!(parsed.groups[0].level, MENU_LEVEL_GUEST);
    assert_eq!(parsed.top_menu_level, MENU_LEVEL_GUEST);
    assert!(parse_boards(&[]).unwrap_err().contains("No phpBB forum"));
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
fn assemble_emits_top_menu_class_boards_and_unavailable_markers() {
    let parsed = parse_boards(&sample_records()).unwrap();
    let out = assemble(&parsed, "%menu M_SERVICE\ntitle 0, 0, \"S\"\n%\n");
    assert!(out.contains("%menu TOPMENU\n"));
    assert!(out.contains("@UNAVAILABLE 0, 0, 0, 0,   \"0Announce\""));
    assert!(out.contains("!M_EGROUP   11, 5, 1, 0,"));
    assert!(out.contains("%menu M__C1\n"));
    assert!(out.contains("!M__C1   4, 4, 1, 0,"));
    assert!(out.contains("%menu M_BOARD\n"));
    assert!(out.contains("@LIST_SECTION   4, 4, 1, 0,   \"技术讨论区名\""));
    assert!(out.contains("诚征版主中"));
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
    assert!(menu.contains("%menu M_BOARD\n"));
    assert!(menu.contains("\"Tech\""));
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
