/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `var/menu_merged.conf` for `backend phpbb`, ported from
//! `utils/bin/gen_section_menu_phpbb.php`.
//!
//! Instead of reading the leafok_bbs MySQL tables, this generator asks the
//! `lbbs-connector-phpbb` worker for `{"action":"boards"}` and rebuilds the
//! top menu and the backend-independent static menus from whether any phpBB
//! forum is readable by guests. Since v1.15.2 (`92ecedb`) the board lists are
//! loaded natively from the phpBB forum data at runtime, so the generator no
//! longer emits class or board menus. It also writes format-valid empty TOP10
//! placeholders (`bbs_top.txt` and `bbs_top_menu.conf`), which `bbsd` still
//! loads at startup even though TOP10 is unavailable in phpBB mode.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::batch::Failure;

/// `gen_section_menu_phpbb.php:13-17`.
const USAGE: &str = "Usage: php gen_section_menu_phpbb.php [data-dir]\n";
/// `MENU_LEVEL_GUEST` / `MENU_LEVEL_USER` (`:132-133`).
const MENU_LEVEL_GUEST: i32 = 0;
const MENU_LEVEL_USER: i32 = 1;

/// `phpbbd.c:36`-style JSON error end for the worker call (`:72-118`).
fn worker_error(code: &str, msg: &str) -> Failure {
    Failure::new(format!("worker error: {code}: {msg}\n"), -3)
}

fn json_str(rec: &Value, key: &str) -> String {
    rec.get(key)
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string()
}

fn json_int(rec: &Value, key: &str) -> i64 {
    rec.get(key)
        .and_then(|v| v.as_i64().or_else(|| v.as_u64().map(|u| u as i64)))
        .unwrap_or(0)
}

fn json_bool(rec: &Value, key: &str) -> bool {
    rec.get(key)
        .and_then(|v| v.as_bool().or_else(|| v.as_i64().map(|i| i != 0)))
        .unwrap_or(false)
}

/// What the top menu needs from the worker's `board` records (`gen_section_menu_phpbb.php:128-141`): how many
/// `forum_type=1` forums exist, and whether any of them is guest-readable.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ParsedBoards {
    pub forum_count: i64,
    pub top_menu_level: i32,
}

/// Count the phpBB forums returned by `{"action":"boards"}` (`gen_section_menu_phpbb.php:128-147`). A record other
/// than `type=board` or `forum_type=1` is skipped; a guest-readable forum makes the top
/// menu's board entries visible to guests.
pub fn parse_boards(records: &[Value]) -> Result<ParsedBoards, String> {
    let mut forum_count = 0i64;
    let mut top_menu_level = MENU_LEVEL_USER;
    for rec in records {
        if json_str(rec, "type") != "board" || json_int(rec, "forum_type") != 1 {
            continue;
        }
        forum_count += 1;
        if json_bool(rec, "can_read") {
            top_menu_level = MENU_LEVEL_GUEST;
        }
    }
    if forum_count == 0 {
        return Err("No phpBB forum (forum_type=1) found\n".into());
    }
    Ok(ParsedBoards {
        forum_count,
        top_menu_level,
    })
}

/// Drop the menus regenerated below or unavailable in phpBB mode (`:238-260`).
pub fn filter_base_menu(input: &str) -> String {
    const SKIP: [&str; 5] = ["TOPMENU", "M_FAVOR", "M_MAIL", "M_TALK", "M_INFO"];
    let mut base = String::with_capacity(input.len());
    let mut skip = false;
    for line in input.split_inclusive('\n') {
        if !skip && line.starts_with("%menu ") {
            let name = line[6..].split_whitespace().next().unwrap_or("");
            if SKIP.contains(&name) {
                skip = true;
                continue;
            }
        }
        if skip {
            if line.trim() == "%" {
                skip = false;
            }
            continue;
        }
        base.push_str(line);
    }
    base
}

/// `TOP_BANNER` (`:388`).
pub const TOP_BANNER: &str = "                     \u{001b}[1;34m-----\u{001b}[37m=====\u{001b}[41;37m 本站十大热门话题 \u{001b}[40m=====\u{001b}[34m-----\u{001b}[m";

/// Format-valid empty placeholders for `bbs_top.txt` and `bbs_top_menu.conf` (`:388-398`).
pub fn top10_placeholders() -> (String, String) {
    let top_text = format!("{TOP_BANNER}\n\n");
    let top_menu = format!(
        "#---------------------------------------------------------------------\n\
         %menu M_TOP10\n\
         title       0, 0, \"十大热门话题\"\n\
         screen      2, 0, S_TOP10\n\
         %\n\
         #---------------------------------------------------------------------\n\
         %S_TOP10\n\
         {TOP_BANNER}\n\
         %\n"
    );
    (top_text, top_menu)
}

/// The full `menu_merged.conf` (`:288-386`): the rebuilt top/favorites/talk menus followed
/// by the static base menus. Board lists are no longer emitted here.
pub fn assemble(parsed: &ParsedBoards, menu_src: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "#---------------------------------------------------------------------\n\
         %menu TOPMENU\n\
         title       0, 0, \"★ 主选单 ★\"\n\
         screen      10, 0, S_MAIN\n\
         @LIST_SECTION_GROUP 11, 5, 1, {lv},   \"EGroup\",    \"(\u{001b}[1;36mE\u{001b}[m) 【 分类讨论区 】\"\n\
         @UNAVAILABLE 0, 0, 0, 0,   \"0Announce\", \"(\u{001b}[1;31m0\u{001b}[m) 【 精华公布栏 】\"\n\
         !M_FAVOR    0, 0, 0, 0,    \"FAVOR\",     \"(\u{001b}[1;32mF\u{001b}[m) 【 我的收藏夹 】\"\n\
         @LIST_SECTION_ALL   0, 0, 1, {lv},    \"Board\",     \"(\u{001b}[1;36mB\u{001b}[m) 【 所有讨论区 】\"\n\
         @UNAVAILABLE 0, 0, 0, 1,   \"Mail\",      \"(\u{001b}[1;37mM\u{001b}[m) 【 处理信件区 】\"\n\
         !M_TALK     0, 0, 0, 1,    \"Talk\",      \"(\u{001b}[1;37mT\u{001b}[m) 【 谈天说地区 】\"\n\
         !M_SERVICE  0, 0, 0, 1,    \"Service\",   \"(\u{001b}[1;33mS\u{001b}[m) 【 特别服务区 】\"\n\
         @UNAVAILABLE 0, 0, 0, 1,   \"Info\",      \"(\u{001b}[1;36mI\u{001b}[m) 【 工  具  箱 】\"\n\
         !M_SYSINFO  0, 0, 0, 0,    \"Config\",    \"(\u{001b}[1;33mC\u{001b}[m) 【 系统资讯区 】\"\n\
         @EXITBBS    0, 0, 0, 0,    \"GoodBye\",   \"(\u{001b}[1;31mG\u{001b}[m) 【 离开 BBS站 】\"\n\
         !M_ADMIN    0, 0, 128, 64,  \"Admin\",     \"(\u{001b}[1;36mA\u{001b}[m) 【 管理维护区 】\"\n\
         %\n",
        lv = parsed.top_menu_level
    ));
    out.push_str(
        "#---------------------------------------------------------------------\n\
         %menu M_FAVOR\n\
         title       0, 0, \"我的收藏夹\"\n\
         screen      10, 0, S_FAVOR\n\
         @UNAVAILABLE 11, 5, 0, 0, \"HotTopic\",   \"(\u{001b}[1;33mH\u{001b}[m) 【 十大热门话题 】\"\n\
         @FAVOR_TOPIC 0, 0, 0, 1,  \"Topic\",   \"(\u{001b}[1;36mT\u{001b}[m) 【 我收藏的主题 】\"\n\
         !..          0, 0, 0, 0,  \"Back\",   \"(\u{001b}[1;31mB\u{001b}[m) 【  返回上一级  】\"\n\
         %\n",
    );
    out.push_str(
        "#---------------------------------------------------------------------\n\
         %menu M_TALK\n\
         title       0, 0, \"谈天说地区\"\n\
         screen      10, 0, S_TALK\n\
         @LIST_ONLINE_USER  11, 5, 0, 1,  \"OnlineUser\", \"(\u{001b}[1;36mO\u{001b}[m) 【 线上使用者 】\"\n\
         @LIST_USER         0, 0, 0, 1,   \"UserList\",   \"(\u{001b}[1;32mU\u{001b}[m) 【 已注册用户 】\"\n\
         @LIST_FRIEND       0, 0, 0, 1,   \"FriendList\", \"(\u{001b}[1;33mF\u{001b}[m) 【  我的好友  】\"\n\
         @SEARCH_USER       0, 0, 0, 1,   \"SearchUser\", \"(\u{001b}[1;37mS\u{001b}[m) 【  查询用户  】\"\n\
         !..                0, 0, 0, 0,   \"Back\",       \"(\u{001b}[1;31mB\u{001b}[m) 【 返回上一级 】\"\n\
         %\n",
    );
    out.push_str(&filter_base_menu(menu_src));
    out.push('\n');
    out
}

/// `worker_request()` (`:60-118`): one shot `php <worker>` call reading JSON
/// lines until the `end` record.
pub async fn worker_request(
    worker: &Path,
    phpbb_root: &str,
    request: &str,
) -> Result<Vec<Value>, Failure> {
    let php_cli = std::env::var_os("LBBS_PHP_CLI")
        .filter(|v| !v.is_empty())
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_else(|| "php".to_string());
    let mut child = Command::new(php_cli)
        .arg(worker)
        .env("LBBS_PHPBB_ROOT", phpbb_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Failure::new(format!("worker spawn error: {e}\n"), -3))?;
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(format!("{request}\n").as_bytes()).await;
    }
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout piped"));
    let mut records = Vec::new();
    let mut end: Option<Value> = None;
    let mut line = String::new();
    while stdout.read_line(&mut line).await.unwrap_or(0) > 0 {
        let trimmed = line.trim().to_string();
        line.clear();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(rec) = serde_json::from_str::<Value>(&trimmed) else {
            continue;
        };
        if rec.get("type").and_then(Value::as_str) == Some("end") {
            let ok = rec.get("ok").and_then(Value::as_bool).unwrap_or(false);
            if !ok {
                let err = rec.get("error").and_then(Value::as_str).unwrap_or("");
                return Err(Failure::new(format!("worker error: {err}\n"), -3));
            }
            end = Some(rec);
        } else {
            records.push(rec);
        }
    }
    let mut stderr = String::new();
    if let Some(mut s) = child.stderr.take() {
        let _ = s.read_to_string(&mut stderr).await;
    }
    let status = child
        .wait()
        .await
        .map_err(|e| worker_error("wait", &e.to_string()))?;
    if !status.success() {
        return Err(Failure::new(
            format!("worker failed (status {}): {stderr}\n", status),
            -3,
        ));
    }
    if end.is_none() {
        return Err(worker_error("no_end", "worker did not send an end record"));
    }
    Ok(records)
}

/// The whole generator (`:10-413`).
pub async fn run(args: &[String], root: &Path) -> Result<(), Failure> {
    if args.len() > 1 || (args.len() == 1 && args[0].is_empty()) {
        return Err(Failure::new(USAGE, -1));
    }
    let worker_env = std::env::var_os("LBBS_PHPBB_WORKER")
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();
    let worker = if !worker_env.is_empty() && Path::new(&worker_env).is_file() {
        PathBuf::from(worker_env)
    } else {
        root.join("../lbbs-connector-phpbb/bin/lbbs-worker.php")
    };
    let phpbb_root = std::env::var_os("LBBS_PHPBB_ROOT")
        .map(|v| v.to_string_lossy().into_owned())
        .unwrap_or_default();

    let data_dir = match args.first() {
        Some(arg) if arg.starts_with('/') => PathBuf::from(arg),
        Some(arg) => root.join(arg),
        None => root.join("var"),
    };
    let output_path = data_dir.join("menu_merged.conf");

    if !worker.is_file() {
        return Err(Failure::new(
            "LBBS worker not found (set LBBS_PHPBB_WORKER)\n",
            -2,
        ));
    }
    if phpbb_root.is_empty() || !Path::new(&phpbb_root).join("config.php").is_file() {
        return Err(Failure::new(
            "phpBB root not found (set LBBS_PHPBB_ROOT)\n",
            -2,
        ));
    }
    if !data_dir.is_dir() {
        let mut builder = fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o750);
        }
        builder
            .create(&data_dir)
            .map_err(|_| Failure::new(format!("mkdir({}) error\n", data_dir.display()), -7))?;
    }

    let records = worker_request(
        &worker,
        &phpbb_root,
        r#"{"action":"boards","uid":0,"client_ip":"127.0.0.1"}"#,
    )
    .await?;
    let parsed = parse_boards(&records).map_err(|e| Failure::new(e, -4))?;
    let menu_src = fs::read_to_string(root.join("conf/menu.conf")).map_err(|_| {
        Failure::new(
            format!(
                "Unable to load menu config file {}\n",
                root.join("conf/menu.conf").display()
            ),
            -5,
        )
    })?;
    let buffer = assemble(&parsed, &menu_src);
    let (top_text, top_menu) = top10_placeholders();
    for (path, content) in [
        (data_dir.join("bbs_top.txt"), top_text),
        (data_dir.join("bbs_top_menu.conf"), top_menu),
        (output_path.clone(), buffer),
    ] {
        fs::write(&path, content)
            .map_err(|_| Failure::new(format!("Unable to write {}\n", path.display()), -6))?;
    }
    let mut stdout = std::io::stdout();
    let _ = writeln!(
        stdout,
        "Generated {} ({} forum(s))",
        output_path.display(),
        parsed.forum_count
    );
    Ok(())
}

#[cfg(test)]
#[path = "../tests/test_gen_section_menu_phpbb.rs"]
mod tests;
