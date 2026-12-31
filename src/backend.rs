/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2026-2027 Ling YE <leaflet@leafok.com> */
//! The backend dispatch layer: which account/content store a running daemon uses and
//! what each one offers.
//!
//! Mirrors `src/backend_feature.c`, `src/backend_text.c` and the `BBS_backend` test the
//! other `src/backend_*.c` files are built from. The port threads the choice through
//! [`crate::state::AppState`] instead of a global, and every dispatch site below is the
//! same `BBS_backend == BBS_backend_phpbb` test of the original.

use std::sync::Arc;

use crate::config::Backend;
use crate::phpbb::client::PhpbbClient;
use crate::phpbb::text::bbcode_to_lml;
use crate::state::AppState;

/// `BBS_BACKEND_FEATURE_*` (`include/backend.h`): the feature names
/// `bbs_backend_feature_available` answers for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendFeature {
    /// `BBS_BACKEND_FEATURE_FAVOR`
    Favor,
    /// `BBS_BACKEND_FEATURE_FRIEND`
    Friend,
    /// `BBS_BACKEND_FEATURE_MAIL`
    Mail,
    /// `BBS_BACKEND_FEATURE_EXCERPTION`
    Excerption,
    /// `BBS_BACKEND_FEATURE_TOP10`
    Top10,
    /// `BBS_BACKEND_FEATURE_PROFILE_EDIT`
    ProfileEdit,
    /// `BBS_BACKEND_FEATURE_USER_LIST`
    UserList,
    /// `BBS_BACKEND_FEATURE_USER_ONLINE`
    UserOnline,
    /// `BBS_BACKEND_FEATURE_USER_SEARCH`
    UserSearch,
}

/// `bbs_backend_feature_available` (`src/backend_feature.c:15-32`): phpBB backs topic
/// favorites, friends, the registered user list, the online list and search over it;
/// every other leafok-native feature is unavailable, and the leafok backend has them all.
pub fn feature_available(backend: Backend, feature: BackendFeature) -> bool {
    if backend == Backend::Phpbb {
        matches!(
            feature,
            BackendFeature::Favor
                | BackendFeature::Friend
                | BackendFeature::UserList
                | BackendFeature::UserOnline
                | BackendFeature::UserSearch
        )
    } else {
        true
    }
}

impl AppState {
    /// `BBS_backend` (`bbs.h`): the store the daemon was configured with.
    pub fn backend(&self) -> Backend {
        self.backend
    }

    pub fn is_phpbb(&self) -> bool {
        self.backend == Backend::Phpbb
    }

    /// `bbs_backend_feature_available` for this daemon's backend.
    pub fn feature_available(&self, feature: BackendFeature) -> bool {
        feature_available(self.backend, feature)
    }

    /// `bbs_backend_phpbb_get_shared` (`backend_phpbb_client.c:1425-1441`): the
    /// process-wide client. `None` outside the phpbb backend; C's `NULL` answer to a
    /// broken configuration is refused at startup instead (`main.rs`).
    pub fn phpbb_client(&self) -> Option<Arc<PhpbbClient>> {
        self.phpbb.clone()
    }
}

/// The store a session's incremental log flushes go to: C keeps this decision in a
/// `save_inc` function pointer installed by the backend's session load
/// (`backend_phpbb_login.c:410/418/…` vs the leafok defaults); the port carries it as
/// an explicit target on every flush-capable call.
#[derive(Debug, Clone, Copy)]
pub enum LogBackend<'a> {
    Db(&'a crate::db::Db),
    Phpbb(&'a PhpbbClient),
}

impl<'a> LogBackend<'a> {
    /// The target for a daemon's configured backend. Call sites construct it from
    /// `&session.state` so the borrow stays disjoint from the log they then move.
    pub fn for_state(state: &'a AppState) -> Self {
        match state.phpbb.as_deref() {
            Some(client) => LogBackend::Phpbb(client),
            None => LogBackend::Db(&state.db),
        }
    }
}

/// `bbs_backend_content_to_lml` (`src/backend_text.c:18-38`): stored phpBB text needs
/// the BBCode→LML conversion, while leafok content is already LML and is only bounded
/// by the buffer. `max_len` is C's `buf_size - 1`.
pub fn content_to_lml(backend: Backend, content: &str, max_len: usize) -> String {
    if backend == Backend::Phpbb {
        let converted = bbcode_to_lml(content);
        if converted.len() <= max_len {
            return converted;
        }
        return crate::board::trunc_bytes(&converted, max_len);
    }
    crate::board::trunc_bytes(content, max_len)
}
