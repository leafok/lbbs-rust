/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The friend list screen.
//!
//! Port of `src/user_friend_display.c` (v1.14.2): the shared user-list engine in
//! [`crate::userlist`] with the `[我的好友]` title, the `ADD_BY_SEARCH` flag and the
//! `USER_FRIEND` activity. A friend row opens the same profile screen as a roster row.

use crate::session::Session;
use crate::term::Terminal;

/// `user_friend_display` (`user_friend_display.c:83-94`).
pub async fn user_friend_display(term: &mut Terminal, session: &mut Session) {
    crate::userlist::friend_list_display(term, session).await;
}

#[cfg(test)]
#[path = "../tests/test_friendlist.rs"]
mod tests;
