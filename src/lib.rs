/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Rust port of LBBS, the LeafOK telnet/SSH BBS client server.
//!
//! Layout follows the original `src/` modules where the mapping is one to one, and
//! replaces the process-global state (`BBS_*`, shared memory segments, `UTF8_fixed_width`)
//! with an explicit [`session::Session`] plus [`state::AppState`] shared by tasks.

pub mod backend;
pub mod batch;
pub mod bbs;
pub mod bbsnet;
pub mod board;
pub mod browse;
pub mod bwf;
pub mod cache;
pub mod chicken;
pub mod compose;
pub mod config;
pub mod daemon;
pub mod data_file_mgr;
pub mod db;
pub mod deny_reg;
pub mod editor;
pub mod favorlist;
pub mod favorlog;
pub mod friendlist;
pub mod friendlog;
pub mod gen_ex_list;
pub mod gen_section_menu;
pub mod gen_section_menu_phpbb;
pub mod gen_top;
pub mod idlist;
pub mod innbbsd;
pub mod ipmask;
pub mod link_page;
pub mod lml;
pub mod loader;
pub mod log;
pub mod login;
pub mod mail;
pub mod mail_unread;
pub mod menu;
pub mod money;
pub mod net;
pub mod paths;
pub mod phpbb;
// `phpbbd` serves a Unix domain socket (`std::os::unix`, `tokio::net::UnixListener`), so the
// daemon and its tests are compiled only on Unix; the Windows CI leg cross-builds and tests the
// rest of the tree.
#[cfg(unix)]
pub mod phpbbd;
pub mod post;
pub mod privilege;
pub mod roster;
pub mod screen;
pub mod section_list;
pub mod session;
pub mod ssh;
pub mod state;
pub mod systemd;
pub mod term;
pub mod text;
pub mod text_meta;
pub mod user_info_update;
pub mod user_register;
pub mod userinfo;
pub mod userlist;
pub mod viewlog;
pub mod ws;

#[cfg(test)]
#[path = "../tests/test_fuzz.rs"]
mod fuzz_tests;
