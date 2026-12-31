/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `conf/bbsd.conf` loader, ported from `load_conf()` in `src/init.c:64-418`.
//!
//! The C parser tokenises on `" \t\r\n"`, so the live file's CRLF line endings are tolerated;
//! keys are matched case-insensitively; and a third token is only accepted as a comment.

use crate::paths::{MAX_CLIENT_LIMIT, MAX_CLIENT_PER_IP_LIMIT};
use std::fmt;

/// Delimiters used by `strtok_r` in `init.c:82` and `bbs_net.c:162`.
const DELIM: [u8; 4] = [b' ', b'\t', b'\r', b'\n'];

/// `sizeof(char DB_*[max_len + 1]) - 1`: the buffers of `database.c:25-29`, filled by the
/// `strncpy` calls of `init.c:304-325`.
const DB_HOST_MAX_LEN: usize = 256;
const DB_FIELD_MAX_LEN: usize = 50;

/// `BBS_backend_path_max_len` (`bbs.h:74`): the `strncpy` targets of the `phpbb_*` path keys
/// (`init.c:358-372`).
const PHPBB_PATH_MAX_LEN: usize = 4096;
/// `BBS_phpbb_batch_limit_default` (`bbs.h:75`); the 1..=1000 range is the literal check of
/// `init.c:373-383`.
const PHPBB_BATCH_LIMIT_DEFAULT: i64 = 1000;
const PHPBB_BATCH_LIMIT_MIN: i64 = 1;
const PHPBB_BATCH_LIMIT_MAX: i64 = 1000;
/// `BBS_phpbb_worker_count_default/min/max` (`bbs.h:76-78`): `phpbb_worker_count` accepts
/// 1..=64 (`init.c:385-395`).
pub const PHPBB_WORKER_COUNT_DEFAULT: i64 = 4;
pub const PHPBB_WORKER_COUNT_MIN: i64 = 1;
pub const PHPBB_WORKER_COUNT_MAX: i64 = 64;
/// `BBS_section_list_load_interval` (`bbs.c:58`): `section_list_load_interval` accepts
/// 1..=3600 seconds (`init.c:397-406`).
const SECTION_LIST_LOAD_INTERVAL_DEFAULT: i64 = 1;
const SECTION_LIST_LOAD_INTERVAL_MIN: i64 = 1;
const SECTION_LIST_LOAD_INTERVAL_MAX: i64 = 3600;

fn is_delim(b: u8) -> bool {
    DELIM.contains(&b)
}

/// C `atoi`/`atol`: leading blanks, optional sign, then digits; stops at the first
/// non-digit instead of rejecting the token.
pub fn c_atoi(s: &str) -> i64 {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let negative = match bytes.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let mut value: i64 = 0;
    while let Some(&b) = bytes.get(i) {
        if !b.is_ascii_digit() {
            break;
        }
        value = value.saturating_mul(10).saturating_add((b - b'0') as i64);
        i += 1;
    }
    if negative { -value } else { value }
}

/// `strncpy(dst, src, n)` followed by a forced NUL: truncate to `max` bytes, then keep
/// whole characters so the result stays valid UTF-8.
fn c_trunc(src: &str, max: usize) -> String {
    if src.len() <= max {
        return src.to_string();
    }
    let mut end = max;
    while end > 0 && !src.is_char_boundary(end) {
        end -= 1;
    }
    src[..end].to_string()
}

/// `snprintf("%4s年%2s月%2s日", ...)` — right-padded with spaces to a minimum width.
fn pad_min(field: &str, width: usize) -> String {
    let cells = field.chars().count();
    format!("{}{field}", " ".repeat(width.saturating_sub(cells)))
}

/// `BBS_backend_leafok` / `BBS_backend_phpbb` (`bbs.h:72-73`). Only the leafok backend is
/// implemented by this port; `backend phpbb` is parsed so the config file stays compatible, but
/// the daemon refuses to start with it (see `main`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Backend {
    #[default]
    Leafok,
    Phpbb,
}

#[derive(Debug, Clone)]
pub struct DbConfig {
    pub host: String,
    pub username: String,
    pub password: String,
    pub database: String,
    /// Sent as `SET time_zone = '...'` on every connection; all `NOW()` and
    /// `UNIX_TIMESTAMP()` arithmetic in the SQL depends on it.
    pub timezone: String,
    /// `db_use_tls` (`init.c:302-317`): off by default because TLS over the DB connection
    /// costs significant memory; turns the client's SSL mode to preferred/verify-ca.
    pub use_tls: bool,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub bbs_id: String,
    pub bbs_name: String,
    pub bbs_server: String,
    pub bbs_address: String,
    pub telnet_port: u16,
    pub ssh_port: u16,
    /// `bbs_ws_port` (`init.c:136-139`): `BBS_port[BBS_listener_ws]`, 0 to keep the listener
    /// closed.
    pub ws_port: u16,
    /// `BBS_editor_scroll_region` (`bbs.c:34`): keep the editor's status row out of the DECSTBM
    /// scroll region, off until a client is known to honour one.
    pub editor_scroll_region: bool,
    /// NNTP bridge (innbbsd), `bbs.c:59-69`. `news_server` empty plus `innd_port` 0 keep it fully
    /// disabled.
    pub news_server: String,
    pub news_port: u16,
    pub innd_port: u16,
    pub innd_uid: i32,
    pub innd_interval: i32,
    /// `innd_out_mode`: 0 = post, 1 = ihave (`INND_out_mode_*`).
    pub innd_out_mode: i32,
    pub innd_timeout: i32,
    pub innd_peer_idle: i32,
    pub innd_max_article: i32,
    pub max_client: usize,
    pub max_client_per_ip: usize,
    pub start_dt: String,
    pub sys_id: i32,
    /// `backend` (`init.c:343-356`): `leafok`/`mysql` select the leafok backend, `phpbb` the
    /// phpBB bridge; an incorrect value is logged and the current selection kept.
    pub backend: Backend,
    /// `phpbb_worker`/`phpbb_root`/`phpbb_daemon` (`init.c:358-372`): paths truncated at
    /// 4096 bytes, parsed for config compatibility but unused while the phpbb bridge is deferred.
    pub phpbb_worker: String,
    pub phpbb_root: String,
    pub phpbb_daemon: String,
    /// `phpbb_batch_limit` (`init.c:373-383`), out-of-range values keep the current setting.
    pub phpbb_batch_limit: i32,
    /// `phpbb_worker_count` (`init.c:385-395`), out-of-range values keep the current setting.
    pub phpbb_worker_count: i32,
    /// `BBS_section_list_load_interval` (`bbs.c:58`, key at `init.c:397-406`): the loader's
    /// section-list tick period in seconds; `section_list.c`'s "visible in N seconds" screens
    /// show it.
    pub section_list_load_interval: i64,
    pub db: DbConfig,
}

/// Warnings collected while parsing, so a malformed line is reported but does not stop
/// the server — the C parser logs and skips.
#[derive(Debug, Default)]
pub struct ConfigWarnings(pub Vec<String>);

impl ConfigWarnings {
    /// `load_conf()` reported every skipped line through `log_error()` as it went, which is the
    /// error stream. A server started in the foreground sees the same lines on its stderr.
    pub fn log(&self) {
        for warning in &self.0 {
            tracing::error!("{warning}");
        }
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// `load_conf(CONF_BBSD)`: read the file, parse it and log what was skipped.
///
/// The C loader worked from the current directory, which `main` has already moved to the server
/// root, so the path here is taken as given.
pub fn load(path: &str) -> Result<Config, LoadError> {
    let data = std::fs::read(path).map_err(|err| LoadError {
        path: path.to_string(),
        cause: err.to_string(),
    })?;
    let text = String::from_utf8(data).map_err(|err| LoadError {
        path: path.to_string(),
        cause: err.to_string(),
    })?;

    let (config, warnings) = parse(&text);
    warnings.log();
    Ok(config)
}

/// The configuration file could not be read at all, which `main.c` treated as fatal (exit
/// code -2). The message is C's `Open %s failed` with the OS reason appended.
#[derive(Debug)]
pub struct LoadError {
    pub path: String,
    pub cause: String,
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Open {} failed: {}", self.path, self.cause)
    }
}

impl std::error::Error for LoadError {}

impl fmt::Display for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} ({}) {}:{}+{} sys_id={}",
            self.bbs_name,
            self.bbs_id,
            self.bbs_address,
            self.telnet_port,
            self.ssh_port,
            self.sys_id
        )
    }
}

impl Default for Config {
    /// Defaults from `src/bbs.c:29-38` and `src/database.c` for the `db_*` keys.
    fn default() -> Self {
        Config {
            bbs_id: "Example BBS".to_string(),
            bbs_name: "Example Site Name".to_string(),
            bbs_server: "bbs.example.com".to_string(),
            bbs_address: "0.0.0.0".to_string(),
            telnet_port: 23,
            ssh_port: 22,
            ws_port: 0,
            editor_scroll_region: false,
            news_server: String::new(),
            news_port: 119,
            innd_port: 7777,
            innd_uid: 2333,
            innd_interval: 60,
            innd_out_mode: 0,
            innd_timeout: 8,
            innd_peer_idle: 60,
            innd_max_article: 65536,
            max_client: MAX_CLIENT_LIMIT,
            max_client_per_ip: MAX_CLIENT_PER_IP_LIMIT,
            start_dt: "2000年 1月 1日".to_string(),
            sys_id: 1,
            backend: Backend::Leafok,
            phpbb_worker: String::new(),
            phpbb_root: String::new(),
            phpbb_daemon: String::new(),
            phpbb_batch_limit: PHPBB_BATCH_LIMIT_DEFAULT as i32,
            phpbb_worker_count: PHPBB_WORKER_COUNT_DEFAULT as i32,
            section_list_load_interval: SECTION_LIST_LOAD_INTERVAL_DEFAULT,
            db: DbConfig {
                host: "localhost".to_string(),
                username: "bbs".to_string(),
                password: String::new(),
                database: "bbs".to_string(),
                timezone: "SYSTEM".to_string(),
                use_tls: false,
            },
        }
    }
}

/// Splits one line the way `strtok_r` does: runs of delimiters collapse, so
/// `2000--10-30` yields three fields, not four.
fn tokens(line: &str) -> Vec<String> {
    split_collapsing(line, |b| is_delim(b))
}

fn tokens_on(value: &str, sep: u8) -> Vec<String> {
    split_collapsing(value, |b| b == sep)
}

fn split_collapsing(text: &str, mut is_sep: impl FnMut(u8) -> bool) -> Vec<String> {
    let mut out = Vec::new();
    let mut start: Option<usize> = None;
    for (idx, &b) in text.as_bytes().iter().enumerate() {
        if is_sep(b) {
            if let Some(from) = start.take() {
                out.push(text[from..idx].to_owned());
            }
        } else if start.is_none() {
            start = Some(idx);
        }
    }
    if let Some(from) = start {
        out.push(text[from..].to_owned());
    }
    out
}

pub fn parse(text: &str) -> (Config, ConfigWarnings) {
    let mut cfg = Config::default();
    let mut warnings = Vec::new();

    for line in text.split('\n') {
        let fields = tokens(line);
        let Some(key) = fields.first() else { continue };
        if key.starts_with('#') {
            continue;
        }

        let Some(value) = fields.get(1) else {
            warnings.push(format!("Skip empty value of config item: {key}"));
            continue;
        };

        if let Some(extra) = fields.get(2)
            && !extra.starts_with('#')
        {
            warnings.push(format!(
                "Skip config line with extra value {key} = {value} {extra}"
            ));
            continue;
        }

        // `strcasecmp` on the key.
        let lower = key.to_lowercase();
        match lower.as_str() {
            "bbs_id" => cfg.bbs_id = c_trunc(value, 20),
            "bbs_name" => cfg.bbs_name = c_trunc(value, 50),
            "bbs_server" => cfg.bbs_server = c_trunc(value, 255),
            "bbs_address" => cfg.bbs_address = c_trunc(value, 50),
            "bbs_port" => cfg.telnet_port = c_atoi(value) as u16,
            "bbs_ssh_port" => cfg.ssh_port = c_atoi(value) as u16,
            "bbs_ws_port" => cfg.ws_port = c_atoi(value) as u16,
            // `init.c:149-157`: anything but 0 or 1 is reported and left off.
            "bbs_editor_scroll_region" => {
                let v = c_atoi(value);
                cfg.editor_scroll_region = v != 0;
                if v != 0 && v != 1 {
                    warnings.push(format!(
                        "Ignore config bbs_editor_scroll_region with incorrect value {v}"
                    ));
                    cfg.editor_scroll_region = false;
                }
            }
            "news_server" => cfg.news_server = c_trunc(value, 255),
            "news_port" => {
                let v = c_atoi(value);
                if !(1..=65535).contains(&v) {
                    warnings.push(format!("Ignore config news_port with incorrect value {v}"));
                    cfg.news_port = 119;
                } else {
                    cfg.news_port = v as u16;
                }
            }
            "innd_port" => {
                let v = c_atoi(value);
                if !(0..=65535).contains(&v) {
                    warnings.push(format!("Ignore config innd_port with incorrect value {v}"));
                    cfg.innd_port = 7777;
                } else {
                    cfg.innd_port = v as u16;
                }
            }
            "innd_uid" => {
                let v = c_atoi(value);
                if v <= 0 {
                    warnings.push(format!("Ignore config innd_uid with incorrect value {v}"));
                    cfg.innd_uid = 2333;
                } else {
                    cfg.innd_uid = v as i32;
                }
            }
            "innd_interval" => {
                let v = c_atoi(value);
                if !(5..=3600).contains(&v) {
                    warnings.push(format!(
                        "Ignore config innd_interval with incorrect value {v}"
                    ));
                    cfg.innd_interval = 60;
                } else {
                    cfg.innd_interval = v as i32;
                }
            }
            "innd_out_mode" => {
                if value.eq_ignore_ascii_case("post") {
                    cfg.innd_out_mode = 0;
                } else if value.eq_ignore_ascii_case("ihave") {
                    cfg.innd_out_mode = 1;
                } else {
                    warnings.push(format!(
                        "Ignore config innd_out_mode with incorrect value {value}"
                    ));
                    cfg.innd_out_mode = 0;
                }
            }
            "innd_timeout" => {
                let v = c_atoi(value);
                if !(1..=120).contains(&v) {
                    warnings.push(format!(
                        "Ignore config innd_timeout with incorrect value {v}"
                    ));
                    cfg.innd_timeout = 8;
                } else {
                    cfg.innd_timeout = v as i32;
                }
            }
            "innd_peer_idle" => {
                let v = c_atoi(value);
                if !(5..=3600).contains(&v) {
                    warnings.push(format!(
                        "Ignore config innd_peer_idle with incorrect value {v}"
                    ));
                    cfg.innd_peer_idle = 60;
                } else {
                    cfg.innd_peer_idle = v as i32;
                }
            }
            "innd_max_article" => {
                let v = c_atoi(value);
                if !(1024..=4 * 1024 * 1024).contains(&v) {
                    warnings.push(format!(
                        "Ignore config innd_max_article with incorrect value {v}"
                    ));
                    cfg.innd_max_article = 65536;
                } else {
                    cfg.innd_max_article = v as i32;
                }
            }
            "bbs_max_client" => {
                let v = c_atoi(value);
                if v <= 0 || v > MAX_CLIENT_LIMIT as i64 {
                    warnings.push(format!(
                        "Ignore config bbs_max_client with incorrect value {v}"
                    ));
                    cfg.max_client = MAX_CLIENT_LIMIT;
                } else {
                    cfg.max_client = v as usize;
                }
            }
            "bbs_max_client_per_ip" => {
                let v = c_atoi(value);
                if v <= 0 || v > MAX_CLIENT_PER_IP_LIMIT as i64 {
                    warnings.push(format!(
                        "Ignore config bbs_max_client_per_ip with incorrect value {v}"
                    ));
                    cfg.max_client_per_ip = MAX_CLIENT_PER_IP_LIMIT;
                } else {
                    cfg.max_client_per_ip = v as usize;
                }
            }
            "bbs_start_dt" => {
                let parts = tokens_on(value, b'-');
                if parts.len() < 3 {
                    warnings.push("Ignore config bbs_start_dt with incorrect value".to_string());
                    continue;
                }
                cfg.start_dt = format!(
                    "{}年{}月{}日",
                    pad_min(&parts[0], 4),
                    pad_min(&parts[1], 2),
                    pad_min(&parts[2], 2)
                );
            }
            "bbs_sys_id" => {
                let v = c_atoi(value);
                if v <= 0 {
                    warnings.push(format!("Ignore config bbs_sys_id with incorrect value {v}"));
                    continue;
                }
                cfg.sys_id = v as i32;
            }
            // `strncpy(DB_*, q, sizeof(DB_*) - 1)` over `char DB_*[<name>_max_len + 1]`
            // (`database.h:27-31`).
            "db_use_tls" => {
                if value == "0" {
                    cfg.db.use_tls = false;
                } else if value == "1" {
                    cfg.db.use_tls = true;
                } else {
                    warnings.push(format!(
                        "Ignore config db_use_tls with incorrect value {value}"
                    ));
                    cfg.db.use_tls = false;
                }
            }
            "db_host" => cfg.db.host = c_trunc(value, DB_HOST_MAX_LEN),
            "db_username" => cfg.db.username = c_trunc(value, DB_FIELD_MAX_LEN),
            "db_password" => cfg.db.password = c_trunc(value, DB_FIELD_MAX_LEN),
            "db_database" => cfg.db.database = c_trunc(value, DB_FIELD_MAX_LEN),
            "db_timezone" => cfg.db.timezone = c_trunc(value, DB_FIELD_MAX_LEN),
            "backend" => {
                if value.eq_ignore_ascii_case("leafok") || value.eq_ignore_ascii_case("mysql") {
                    cfg.backend = Backend::Leafok;
                } else if value.eq_ignore_ascii_case("phpbb") {
                    cfg.backend = Backend::Phpbb;
                } else {
                    warnings.push(format!(
                        "Ignore config backend with incorrect value {value}"
                    ));
                }
            }
            "phpbb_worker" => cfg.phpbb_worker = c_trunc(value, PHPBB_PATH_MAX_LEN),
            "phpbb_root" => cfg.phpbb_root = c_trunc(value, PHPBB_PATH_MAX_LEN),
            "phpbb_daemon" => cfg.phpbb_daemon = c_trunc(value, PHPBB_PATH_MAX_LEN),
            // Out of range: C logs and leaves the current value in place (no default reset).
            "phpbb_batch_limit" => {
                let v = c_atoi(value);
                if !(PHPBB_BATCH_LIMIT_MIN..=PHPBB_BATCH_LIMIT_MAX).contains(&v) {
                    warnings.push(format!(
                        "Ignore config phpbb_batch_limit with incorrect value {v}"
                    ));
                } else {
                    cfg.phpbb_batch_limit = v as i32;
                }
            }
            "phpbb_worker_count" => {
                let v = c_atoi(value);
                if !(PHPBB_WORKER_COUNT_MIN..=PHPBB_WORKER_COUNT_MAX).contains(&v) {
                    warnings.push(format!(
                        "Ignore config phpbb_worker_count with incorrect value {v}"
                    ));
                } else {
                    cfg.phpbb_worker_count = v as i32;
                }
            }
            "section_list_load_interval" => {
                let v = c_atoi(value);
                if !(SECTION_LIST_LOAD_INTERVAL_MIN..=SECTION_LIST_LOAD_INTERVAL_MAX).contains(&v) {
                    warnings.push(format!(
                        "Ignore config section_list_load_interval with incorrect value {v}"
                    ));
                } else {
                    cfg.section_list_load_interval = v;
                }
            }
            _ => warnings.push(format!("Unknown config {key} = {value}")),
        }
    }

    (cfg, ConfigWarnings(warnings))
}

impl Config {
    pub fn telnet_addr(&self) -> String {
        format!("{}:{}", self.bbs_address, self.telnet_port)
    }

    pub fn ssh_addr(&self) -> String {
        format!("{}:{}", self.bbs_address, self.ssh_port)
    }

    pub fn ws_addr(&self) -> String {
        format!("{}:{}", self.bbs_address, self.ws_port)
    }
}

#[cfg(test)]
#[path = "../tests/test_config.rs"]
mod tests;
