/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026 Ling YE <leaflet@leafok.com> */
//! `var/menu_merged.conf` for `backend phpbb`, ported from
//! `utils/bin/gen_section_menu_phpbb.php`.
//!
//! Instead of reading the leafok_bbs MySQL tables, this generator asks the
//! `lbbs-connector-phpbb` worker for `{"action":"boards"}` and rebuilds the
//! top menu, the class list, the per-category board menus and the flat board
//! list from phpBB categories and forums. It also writes format-valid empty
//! TOP10 placeholders (`bbs_top.txt` and `bbs_top_menu.conf`), which `bbsd`
//! still loads at startup even though TOP10 is unavailable in phpBB mode.
//!
//! # Deviations from PHP
//!
//! * The PHP `mbstring` check is gone: Rust's `unicode_width` and UTF-8 char
//!   boundaries give the same byte and display-cell cuts.
//! * `strip_tags`, `html_entity_decode(ENT_QUOTES | ENT_HTML5, 'UTF-8')` and
//!   `preg_replace('/\s+/u', ' ', …)` are implemented with a small entity table
//!   covering HTML5 named references plus decimal/hex numeric references, and a
//!   Unicode-aware regex for whitespace collapsing.
//! * `PHP_BINARY` becomes `php` from `PATH`, overridable with `LBBS_PHP_CLI`
//!   (the same variable `phpbbd` uses).

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use regex::Regex;
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

use crate::batch::Failure;

/// `gen_section_menu_phpbb.php:13-17`.
const USAGE: &str = "Usage: php gen_section_menu_phpbb.php [data-dir]\n";
/// `MENU_LEVEL_GUEST` / `MENU_LEVEL_USER` (`:132-133`).
const MENU_LEVEL_GUEST: i32 = 0;
const MENU_LEVEL_USER: i32 = 1;
/// `MENU_SECTION_NAME_MAX_BYTES` (`:134`).
const SECTION_NAME_MAX_BYTES: usize = 20;
/// `MENU_MODERATOR_MAX` / `MENU_MODERATOR_NAME_MAX_BYTES` (`:149-150`).
const MODERATOR_MAX: usize = 3;
const MODERATOR_NAME_MAX_BYTES: usize = 12;

/// `phpbbd.c:36`-style JSON error end for the worker call (`:72-118`).
fn worker_error(code: &str, msg: &str) -> Failure {
    Failure::new(format!("worker error: {code}: {msg}\n"), -3)
}

/// `menu_plain_text()` (`:136-141`): strip tags, decode HTML entities, collapse
/// Unicode whitespace and trim.
pub fn menu_plain_text(s: &str) -> String {
    let stripped = strip_tags(s);
    let decoded = html_entity_decode(&stripped);
    // PCRE's `\s` without `PCRE2_UCP` matches ASCII whitespace only, so `&nbsp;`
    // (U+00A0) survives as a distinct character just as it does in PHP.
    let collapsed = Regex::new(r"(?-u:[\t\n\x0B\x0C\r ])+")
        .expect("static regex")
        .replace_all(&decoded, " ");
    collapsed.trim().to_string()
}

/// PHP `strip_tags()` for the simple tag shapes phpBB writes in forum descriptions.
pub fn strip_tags(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(open) = rest.find('<') {
        out.push_str(&rest[..open]);
        match rest[open..].find('>') {
            Some(close) => rest = &rest[open + close + 1..],
            None => {
                rest = "";
                break;
            }
        }
    }
    out.push_str(rest);
    out
}

/// PHP `html_entity_decode(…, ENT_QUOTES | ENT_HTML5, 'UTF-8')` for the named
/// entities phpBB emits, plus decimal and hexadecimal numeric references.
pub fn html_entity_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('&') {
        out.push_str(&rest[..start]);
        let tail = &rest[start..];
        let Some(end) = tail.find(';') else {
            out.push_str(tail);
            rest = "";
            break;
        };
        let entity = &tail[1..end];
        let decoded = if let Some(num) = entity.strip_prefix('#') {
            let (radix, digits) =
                if let Some(hex) = num.strip_prefix('x').or_else(|| num.strip_prefix('X')) {
                    (16, hex)
                } else {
                    (10, num)
                };
            u32::from_str_radix(digits, radix)
                .ok()
                .and_then(char::from_u32)
        } else {
            named_entity(entity)
        };
        match decoded {
            Some(ch) => out.push(ch),
            None => out.push_str(&tail[..=end]),
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out
}

/// The named HTML5 entities most likely to appear in phpBB forum descriptions.
fn named_entity(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" => '\u{00a0}',
        "iexcl" => '\u{00a1}',
        "cent" => '\u{00a2}',
        "pound" => '\u{00a3}',
        "curren" => '\u{00a4}',
        "yen" => '\u{00a5}',
        "brvbar" => '\u{00a6}',
        "sect" => '\u{00a7}',
        "uml" => '\u{00a8}',
        "copy" => '\u{00a9}',
        "ordf" => '\u{00aa}',
        "laquo" => '\u{00ab}',
        "not" => '\u{00ac}',
        "shy" => '\u{00ad}',
        "reg" => '\u{00ae}',
        "macr" => '\u{00af}',
        "deg" => '\u{00b0}',
        "plusmn" => '\u{00b1}',
        "sup2" => '\u{00b2}',
        "sup3" => '\u{00b3}',
        "acute" => '\u{00b4}',
        "micro" => '\u{00b5}',
        "para" => '\u{00b6}',
        "middot" => '\u{00b7}',
        "cedil" => '\u{00b8}',
        "sup1" => '\u{00b9}',
        "ordm" => '\u{00ba}',
        "raquo" => '\u{00bb}',
        "frac14" => '\u{00bc}',
        "frac12" => '\u{00bd}',
        "frac34" => '\u{00be}',
        "iquest" => '\u{00bf}',
        "times" => '\u{00d7}',
        "divide" => '\u{00f7}',
        "hellip" => '\u{2026}',
        "ndash" => '\u{2013}',
        "mdash" => '\u{2014}',
        "lsquo" => '\u{2018}',
        "rsquo" => '\u{2019}',
        "ldquo" => '\u{201c}',
        "rdquo" => '\u{201d}',
        "bull" => '\u{2022}',
        "trade" => '\u{2122}',
        "euro" => '\u{20ac}',
        _ => return None,
    })
}

/// PHP `mb_strcut($s, 0, $max_bytes, 'UTF-8')`: the longest prefix of `s` no
/// longer than `max_bytes` that ends on a UTF-8 character boundary.
pub fn mb_strcut(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// PHP `mb_strwidth($s, 'UTF-8')`, using the same `unicode_width` measure as the
/// rest of the port (`text::multibyte_width` in variable-width mode).
pub fn mb_strwidth(s: &str) -> usize {
    s.chars()
        .map(|c| unicode_width::UnicodeWidthChar::width(c).unwrap_or(0))
        .sum()
}

/// `menu_pad()` (`:267-271`): `mb_strimwidth($s, 0, $width, '', 'UTF-8')` plus
/// enough spaces to reach `$width` cells.
pub fn menu_pad(s: &str, width: usize) -> String {
    let mut out = String::new();
    let mut used = 0;
    for ch in s.chars() {
        let w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + w > width {
            break;
        }
        out.push(ch);
        used += w;
    }
    out.push_str(&" ".repeat(width.saturating_sub(used)));
    out
}

/// `menu_escape()` (`:262-265`), PHP `addslashes()`.
pub fn menu_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\'' => out.push_str("\\'"),
            '\0' => out.push_str("\\0"),
            c => out.push(c),
        }
    }
    out
}

/// `menu_section_name()` (`:143-147`).
pub fn menu_section_name(rec: &Value) -> String {
    let name = json_str(rec, "name");
    let cut = mb_strcut(&name, SECTION_NAME_MAX_BYTES);
    if !cut.is_empty() {
        cut.to_string()
    } else {
        format!("f{}", json_int(rec, "board_id"))
    }
}

/// `menu_masters()` (`:152-164`).
pub fn menu_masters(rec: &Value) -> String {
    let mut names = Vec::new();
    for i in 1..=MODERATOR_MAX {
        let name = json_str(rec, &format!("moderator_{i}"));
        let cut = mb_strcut(&name, MODERATOR_NAME_MAX_BYTES);
        if !cut.is_empty() {
            names.push(cut.to_string());
        }
    }
    names.join(" ")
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

#[derive(Debug, Clone)]
pub struct Category {
    pub id: i64,
    pub name: String,
    pub title: String,
}

#[derive(Debug, Clone)]
pub struct Forum {
    pub id: i64,
    pub parent_id: i64,
    pub name: String,
    pub description: String,
    pub sname: String,
    pub masters: String,
    pub article_count: i64,
    pub level: i32,
}

#[derive(Debug, Clone)]
pub struct Group {
    pub parent_id: i64,
    pub level: i32,
    pub forums: Vec<Forum>,
}

#[derive(Debug, Default)]
pub struct ParsedBoards {
    pub categories: Vec<Category>,
    pub forums: Vec<Forum>,
    /// In first-seen parent order, which is the worker's `left_id` category order.
    pub groups: Vec<Group>,
    pub top_menu_level: i32,
}

impl ParsedBoards {
    pub fn category(&self, id: i64) -> Option<&Category> {
        self.categories.iter().find(|c| c.id == id)
    }

    pub fn category_title(&self, id: i64) -> String {
        self.category(id)
            .map(|c| c.title.clone())
            .unwrap_or_else(|| format!("分类{id}"))
    }
}

/// Parse the `board` records returned by `{"action":"boards"}` (`:166-228`).
pub fn parse_boards(records: &[Value]) -> Result<ParsedBoards, String> {
    let mut parsed = ParsedBoards::default();
    for rec in records {
        if json_str(rec, "type") != "board" {
            continue;
        }
        match json_int(rec, "forum_type") {
            0 => {
                let name = json_str(rec, "name");
                let title = menu_plain_text(&json_str(rec, "description"));
                let title = if title.is_empty() {
                    name.clone()
                } else {
                    title
                };
                let cat = Category {
                    id: json_int(rec, "board_id"),
                    name,
                    title,
                };
                if let Some(existing) = parsed.categories.iter_mut().find(|c| c.id == cat.id) {
                    *existing = cat;
                } else {
                    parsed.categories.push(cat);
                }
            }
            1 => {
                let level = if json_bool(rec, "can_read") {
                    MENU_LEVEL_GUEST
                } else {
                    MENU_LEVEL_USER
                };
                parsed.forums.push(Forum {
                    id: json_int(rec, "board_id"),
                    parent_id: json_int(rec, "parent_id"),
                    name: json_str(rec, "name"),
                    description: menu_plain_text(&json_str(rec, "description")),
                    sname: menu_section_name(rec),
                    masters: menu_masters(rec),
                    article_count: json_int(rec, "article_count"),
                    level,
                });
            }
            _ => {}
        }
    }
    if parsed.forums.is_empty() {
        return Err("No phpBB forum (forum_type=1) found\n".into());
    }
    parsed.top_menu_level = MENU_LEVEL_USER;
    for forum in &parsed.forums {
        let pid = forum.parent_id;
        if parsed.category(pid).is_none() {
            let fallback = if pid == 0 {
                "默认".to_string()
            } else {
                format!("分类{pid}")
            };
            parsed.categories.push(Category {
                id: pid,
                name: fallback.clone(),
                title: fallback,
            });
        }
        if let Some(group) = parsed.groups.iter_mut().find(|g| g.parent_id == pid) {
            group.level = group.level.min(forum.level);
            group.forums.push(forum.clone());
        } else {
            parsed.groups.push(Group {
                parent_id: pid,
                level: forum.level,
                forums: vec![forum.clone()],
            });
        }
        if forum.level == MENU_LEVEL_GUEST {
            parsed.top_menu_level = MENU_LEVEL_GUEST;
        }
    }
    Ok(parsed)
}

/// `menu_class_title()` (`:273-276`).
pub fn menu_class_title(class_title: &str) -> String {
    format!(
        "[{class_title}]{}",
        " ".repeat(10usize.saturating_sub(mb_strwidth(class_title)))
    )
}

/// `menu_title()` (`:278-286`).
pub fn menu_title(
    count: i64,
    class_title: &str,
    name: &str,
    description: &str,
    masters: &str,
) -> String {
    let cnt = if count == 0 { 1 } else { count };
    let pad = 5 - ((cnt as f64).log10() as i32);
    format!(
        "{}{} ＋  {}{}{}{}",
        " ".repeat(pad.max(0) as usize),
        count,
        menu_pad(name, 20),
        menu_class_title(class_title),
        menu_pad(description, 22),
        if masters.is_empty() {
            "诚征版主中"
        } else {
            masters
        }
    )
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

/// The full `menu_merged.conf` (`:288-386`).
pub fn assemble(parsed: &ParsedBoards, menu_src: &str) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "#---------------------------------------------------------------------\n\
         %menu TOPMENU\n\
         title       0, 0, \"★ 主选单 ★\"\n\
         screen      10, 0, S_MAIN\n\
         !M_EGROUP   11, 5, 1, {lv},   \"EGroup\",    \"(\u{001b}[1;36mE\u{001b}[m) 【 分类讨论区 】\"\n\
         @UNAVAILABLE 0, 0, 0, 0,   \"0Announce\", \"(\u{001b}[1;31m0\u{001b}[m) 【 精华公布栏 】\"\n\
         !M_FAVOR    0, 0, 0, 0,    \"FAVOR\",     \"(\u{001b}[1;32mF\u{001b}[m) 【 我的收藏夹 】\"\n\
         !M_BOARD    0, 0, 1, {lv},    \"Board\",     \"(\u{001b}[1;36mB\u{001b}[m) 【 所有讨论区 】\"\n\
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
    out.push_str("#---------------------------------------------------------------------\n");
    out.push_str("%menu M_EGROUP\n");
    out.push_str("title       0, 0, \"[栏目列表]\"\n");
    out.push_str("screen      2, 0, S_EGROUP\n");
    let mut row = 4;
    for group in &parsed.groups {
        let cname = format!("C{}", group.parent_id);
        let category = parsed.category(group.parent_id);
        let name = category.map(|c| c.name.as_str()).unwrap_or("分类");
        let title = parsed.category_title(group.parent_id);
        let title_f = format!(
            "{}{} ＋  {}[{}]",
            " ".repeat((5 - ((group.forums.len().max(1) as f64).log10() as i32)).max(0) as usize),
            group.forums.len(),
            menu_pad(name, 32),
            title
        );
        out.push_str(&format!(
            "!M__{cname}   {row}, 4, 1, {},   \"{}\",    \"{}\"\n",
            group.level,
            menu_escape(&cname),
            menu_escape(&title_f)
        ));
        row = 0;
    }
    out.push_str("%\n\n");

    for group in &parsed.groups {
        let cname = format!("C{}", group.parent_id);
        let ctitle = parsed.category_title(group.parent_id);
        out.push_str("#---------------------------------------------------------------------\n");
        out.push_str(&format!("%menu M__{cname}\n"));
        out.push_str(&format!(
            "title       0, 0, \"[{}]\"\n",
            menu_escape(&ctitle)
        ));
        out.push_str("screen      2, 0, S_BOARD\n");
        let mut row = 4;
        for forum in &group.forums {
            let title_f = menu_title(
                forum.article_count,
                &ctitle,
                &forum.name,
                &forum.description,
                &forum.masters,
            );
            out.push_str(&format!(
                "@LIST_SECTION   {row}, 4, 1, {},   \"{}\",    \"{}\"\n",
                forum.level,
                menu_escape(&forum.sname),
                menu_escape(&title_f)
            ));
            row = 0;
        }
        out.push_str("%\n\n");
    }

    out.push_str("#---------------------------------------------------------------------\n");
    out.push_str("%menu M_BOARD\n");
    out.push_str("title       0, 0, \"[版块列表]\"\n");
    out.push_str("screen      2, 0, S_BOARD\n");
    out.push_str("page        4, 1, 20\n");
    let mut row = 4;
    for group in &parsed.groups {
        let ctitle = parsed.category_title(group.parent_id);
        for forum in &group.forums {
            let title_f = menu_title(
                forum.article_count,
                &ctitle,
                &forum.name,
                &forum.description,
                &forum.masters,
            );
            out.push_str(&format!(
                "@LIST_SECTION   {row}, 4, 1, {},   \"{}\",    \"{}\"\n",
                forum.level,
                menu_escape(&forum.sname),
                menu_escape(&title_f)
            ));
            row = 0;
        }
    }
    out.push_str("%\n");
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
        parsed.forums.len()
    );
    Ok(())
}

#[cfg(test)]
#[path = "../tests/test_gen_section_menu_phpbb.rs"]
mod tests;
