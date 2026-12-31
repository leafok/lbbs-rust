/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! innbbsd — the standalone NNTP bridge (`utils/innbbsd/`, C `INNBBSD_VERSION` 2.0.0, `v1.13.1`).
//!
//! A separate daemon from `bbsd`: it speaks NNTP on two sides (a passive listener on `innd_port`
//! for peers that push articles, and an active round that POSTs/IHAVEs the BBS's own articles and
//! pulls its groups from `news_server`) and writes into the BBS's own tables through the same
//! `article_store` write path. It shares the C server's database and storage layout but none of
//! its in-process state, which is why it is a binary of its own.

pub mod active;
pub mod nntp;
pub mod passive;
pub mod store;

use crate::config::Config;

/// `enum innbbsd_const_t` (`innbbsd.h:28-40`).
pub const MAX_PEER_CONNECTIONS: usize = 4;
pub const CMD_LINE_MAX: usize = 512;
pub const HEAD_LINE_MAX: usize = 2048;
pub const OUT_LEN_MAX: usize = 256 * 1024;
pub const SCAN_BATCH: usize = 50;
pub const OUT_BATCH: usize = 20;
pub const PULL_BATCH: i64 = 50;
pub const ROUND_BUDGET_SEC: i64 = 20;
pub const RETRY_MAX: i32 = 5;
pub const PEER_BATCH: usize = 32;
pub const GROUP_BATCH: usize = 16;
pub const HEADER_LINE_MAX: usize = 2048;
pub const HEADER_BUF_LEN: usize = 4096;
pub const DECODED_BUF_LEN: usize = 4096;
pub const FIELD_BUF_LEN: usize = 1024;
pub const ESCAPE_BUF_LEN: usize = 2048;
pub const GROUP_LIST_BUF_LEN: usize = 2048;
pub const FROM_USER_BUF_LEN: usize = 64;
pub const FROM_NICK_BUF_LEN: usize = 128;
pub const ORG_BUF_LEN: usize = 512;
pub const CONTROL_BUF_LEN: usize = 512;
pub const CTYPE_BUF_LEN: usize = 512;
pub const CHARSET_BUF_LEN: usize = 64;
pub const DATE_BUF_LEN: usize = 128;
pub const TITLE_BUF_LEN: usize = 512;
pub const REFS_BUF_LEN: usize = 512;
pub const MSG_ID_MAX_LEN: usize = 255;
pub const IP_MAX_LEN: usize = 45;
pub const NEWSGROUP_MAX_LEN: usize = 255;
pub const REPLY_BUF_LEN: usize = 768;
pub const LIST_LINE_BUF_LEN: usize = 400;
pub const READ_BUF_LEN: usize = 8192;
pub const CMD_BUF_LEN: usize = 600;

/// `enum innbbsd_ingest_t` (`innbbsd.h:169-178`).
pub const INGEST_OK: i32 = 0;
pub const INGEST_STORAGE: i32 = -1;
pub const INGEST_NOGROUP: i32 = -2;
pub const INGEST_SELF: i32 = -3;
pub const INGEST_EMPTY: i32 = -4;
pub const INGEST_CHARSET: i32 = -5;
pub const INGEST_NOCANCEL: i32 = -6;
pub const INGEST_TOOLONG: i32 = -7;

/// The bridge settings the daemon reads out of `conf/bbsd.conf` (`bbs.c:59-69`).
#[derive(Debug, Clone)]
pub struct BridgeConfig {
    /// `NEWS_server`: the upstream server's address, empty for none.
    pub news_server: String,
    /// `NEWS_port`: the upstream's NNTP port (and the default for peers without one).
    pub news_port: u16,
    /// `INND_port`: the passive listener's port; 0 disables it.
    pub innd_port: u16,
    /// `INND_uid`: the account inbound articles are stored under.
    pub innd_uid: i32,
    /// `INND_interval`: seconds between active rounds.
    pub innd_interval: i64,
    /// `INND_out_mode`: true = IHAVE (streaming), false = POST.
    pub out_ihave: bool,
    /// `INND_timeout`: upstream connect/read timeout in seconds.
    pub timeout: u64,
    /// `INND_peer_idle`: seconds a passive peer may stay silent.
    pub peer_idle: i64,
    /// `INND_max_article`: the largest article body accepted, in bytes.
    pub max_article: usize,
}

impl BridgeConfig {
    pub fn from_config(c: &Config) -> BridgeConfig {
        BridgeConfig {
            news_server: c.news_server.clone(),
            news_port: c.news_port,
            innd_port: c.innd_port,
            innd_uid: c.innd_uid,
            innd_interval: c.innd_interval as i64,
            out_ihave: c.innd_out_mode != 0,
            timeout: c.innd_timeout.max(1) as u64,
            peer_idle: c.innd_peer_idle as i64,
            max_article: c.innd_max_article.max(0) as usize,
        }
    }

    /// `innd_port == 0 && news_server is empty`: nothing for the daemon to do.
    pub fn disabled(&self) -> bool {
        self.innd_port == 0 && self.news_server.is_empty()
    }
}

#[cfg(test)]
#[path = "../../tests/test_innbbsd.rs"]
mod tests;
