/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2026-2027 Ling YE <leaflet@leafok.com> */
//! phpBB roster and online-list loads.
//!
//! Mirrors `utils/phpbb/backend_phpbb_user_list.c`. C keeps a module-global backend
//! override (`backend_phpbb_user_list_set_backend`, installed by the loader's dedicated
//! instance); the port takes the client explicitly instead. The per-record
//! `copy_utf8_limit` truncations land as [`trunc_bytes`], which drops a sequence that
//! does not fit whole just like the C walker.

use crate::board::trunc_bytes;
use crate::db::UserRow;
use crate::paths::{
    CURRENT_ACTION_MAX_LEN, IP_ADDR_LEN, MAX_USER_COUNT, MAX_USER_ONLINE_COUNT, NICKNAME_MAX_LEN,
    SESSION_ID_LEN, USERNAME_MAX_LEN,
};
use crate::phpbb::client::{BackendOnlineUser, BackendUserListItem, PhpbbClient};
use crate::roster::{OnlineList, OnlineUser, Roster, UserInfo};

/// `backend_phpbb_user_list_load` (`backend_phpbb_user_list.c:128-160`): the callback's cap and one-shot
/// overflow log (`:98-106`) applied to the fetched records, then the shared
/// [`Roster::load`] sort and index.
pub async fn user_list_load(client: &PhpbbClient) -> Result<Roster, String> {
    let items = match client.user_list().await {
        Ok(items) => items,
        Err(err) => {
            tracing::error!("phpbb: user_list error: {err}");
            return Err(err);
        }
    };
    let roster = roster_from(&items);
    tracing::debug!("phpbb: loaded {} users", roster.users.len());
    Ok(roster)
}

/// The `phpbb_user_list_cb` body (`backend_phpbb_user_list.c:89-126`) as rows the roster already understands.
pub fn roster_from(items: &[BackendUserListItem]) -> Roster {
    let mut rows: Vec<UserRow> = Vec::new();
    let mut overflow_logged = false;
    for src in items {
        if rows.len() >= MAX_USER_COUNT {
            if !overflow_logged {
                tracing::error!("phpbb: too many users, exceeding limit {MAX_USER_COUNT}");
                overflow_logged = true;
            }
            continue;
        }
        rows.push(UserRow {
            uid: src.uid,
            username: src.username.clone(),
            // `:112-113`: both name fields are the username; `from_row` clips each.
            nickname: Some(src.username.clone()),
            gender: String::new(),
            gender_pub: false,
            life: 999,
            exp: Some(src.exp),
            visit_count: 0,
            signup_dt: Some(src.signup_dt),
            last_login_dt: Some(src.last_login_dt),
            last_logout_dt: None,
            birthday: Some(src.birthday),
            introduction: None,
        });
    }
    Roster::load(&rows)
}

/// `backend_phpbb_user_online_list_load` (`backend_phpbb_user_list.c:205-246`). The `login_count` out-parameter
/// of C is never written there, so the port does not carry it.
pub async fn online_list_load(client: &PhpbbClient) -> Result<OnlineList, String> {
    let (entries, guest_count) = match client.online_list().await {
        Ok(ok) => ok,
        Err(err) => {
            tracing::error!("phpbb: online_list error: {err}");
            return Err(err);
        }
    };
    let list = online_from(&entries, guest_count);
    tracing::debug!(
        "phpbb: loaded {} online users, {} guests",
        list.users.len(),
        guest_count
    );
    Ok(list)
}

/// The `phpbb_online_cb` body (`backend_phpbb_user_list.c:168-203`): `uid <= 0` skipped without guest counting,
/// the cap with its one-shot log, then [`OnlineList::prepare_users`] — C's shared
/// prepare pass runs for this backend too (`src/backend_user_list.c:101`).
pub fn online_from(entries: &[BackendOnlineUser], guest_count: i32) -> OnlineList {
    let mut users: Vec<OnlineUser> = Vec::new();
    let mut overflow_logged = false;
    for src in entries {
        if src.uid <= 0 {
            continue;
        }
        if users.len() >= MAX_USER_ONLINE_COUNT {
            if !overflow_logged {
                tracing::error!(
                    "phpbb: too many online users, exceeding limit {MAX_USER_ONLINE_COUNT}"
                );
                overflow_logged = true;
            }
            continue;
        }
        let id = users.len() as i32;
        users.push(OnlineUser {
            id,
            session_id: trunc_bytes(&src.session_id, SESSION_ID_LEN),
            user: UserInfo {
                id,
                uid: src.uid,
                username: trunc_bytes(&src.username, USERNAME_MAX_LEN),
                nickname: trunc_bytes(&src.username, NICKNAME_MAX_LEN),
                intro: String::new(),
                ..UserInfo::default()
            },
            ip: trunc_bytes(&src.ip, IP_ADDR_LEN),
            current_action: trunc_bytes(&src.current_action, CURRENT_ACTION_MAX_LEN),
            current_action_title: None,
            login_tm: src.login_tm,
            last_tm: src.last_tm,
        });
    }
    OnlineList::prepare_users(users, guest_count)
}
