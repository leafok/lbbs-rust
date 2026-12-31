/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2003-2008, 2026-2027 Ling YE <leaflet@leafok.com> */
//! The phpBB bridge: everything under the C `utils/phpbb/` directory.
//!
//! * [`client`] — the worker line protocol (`utils/phpbb/backend_phpbb_client.c`).
//! * [`text`] — stored post text → BBCode → LML (`utils/phpbb/backend_phpbb_text.c`).
//! * [`article`] — the four article operations (`utils/phpbb/backend_phpbb_article.c`).
//! * [`loader`] — snapshot/change projection (`utils/phpbb/backend_phpbb_loader.c`).
//! * [`login`] — account login, online state and log plumbing (`utils/phpbb/backend_phpbb_login.c`).
//! * [`section`] — topic topology surgery (`utils/phpbb/backend_phpbb_section.c`).
//! * [`userlist`] — roster and online list loads (`utils/phpbb/backend_phpbb_user_list.c`).

pub mod article;
pub mod client;
pub mod loader;
pub mod login;
pub mod section;
pub mod text;
pub mod userlist;
