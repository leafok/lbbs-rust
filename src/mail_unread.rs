/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The newest unread letter per user and type — a port of `src/mail_unread.c`.
//!
//! One map serves the whole server: the loader fills it from `bbs_msg` at startup
//! (`mail_unread.c:353`) and replays it incrementally on every pass
//! (`mail_unread.c:451`), keyed by the recipient's uid with one maximum `MID` per
//! `type` value (`private`, `reply`, `sysop`). A session compares the three maxima against the
//! watermarks it took at login (`backend_leafok_login.c:374`) and, when one is higher, the top row blinks
//! `[有新的信件]` or `[有新的文章回复]`.
//!
//! # Deviations from C
//!
//! * The POSIX-shm pool (`mail_unread.c:44-53`), its `generation`/`index_seq` seqlock
//!   (`mail_unread.c:116-127`, `mail_unread.c:515-586`) and the slot-index cache with its
//!   three retry rounds (`backend_leafok_login.c:697-807`) all exist because the C sessions are separate
//!   processes reading a segment the loader process rewrites in place. Here both sides share one
//!   address space, so the map is a [`MailUnreadMap`] behind the `Arc` swap
//!   [`crate::state::AppState`] already uses for the roster: one clone is the stable read the
//!   seqlock was trying to obtain, and there is no slot index to invalidate.
//! * `mail_unread_pool_init`/`_cleanup`/`detach_..._shm`/`set_..._readonly`
//!   (`mail_unread.c:248-351`) and `VAR_MAIL_UNREAD_SHM` have no counterpart; the map is simply
//!   constructed.
//! * The sorted `index[]` array (`mail_unread.c:129-162`) is a [`HashMap`]. The binary search
//!   only ever answered "which slot holds this uid", which is a lookup here.
//! * `mail_unread_update_map` keeps the highest `mid` seen per type (`mail_unread.c:164-190`);
//!   so does [`MailUnreadMap::merge`], and both refuse a table that reached
//!   [`MAX_USERS`] with the same log line.

use std::collections::HashMap;

/// `MAIL_UNREAD_MAX_USERS` (`include/mail_unread.h:18`).
pub const MAX_USERS: usize = 1 << 18;
/// The three `MAIL_UNREAD_MIDS` fields (`include/mail_unread.h:21-27`) as one array.
pub const MID_KINDS: usize = 3;
/// `mid_private` (`include/mail_unread.h:23`).
pub const KIND_PRIVATE: usize = 0;
/// `mid_reply` (`include/mail_unread.h:24`).
pub const KIND_REPLY: usize = 1;
/// `mid_sysop` (`include/mail_unread.h:25`).
pub const KIND_SYSOP: usize = 2;

/// `mail_unread_type_index` (`mail_unread.c:59`): the column `type` selects which maximum to raise, and
/// anything else — including a `NULL` — is not a letter this map tracks.
pub fn type_index(kind: &str) -> Option<usize> {
    match kind {
        "private" => Some(KIND_PRIVATE),
        "reply" => Some(KIND_REPLY),
        "sysop" => Some(KIND_SYSOP),
        _ => None,
    }
}

/// One row of `mail_unread_load_all`'s query (`:389-392`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UnreadRow {
    #[sqlx(rename = "toUID")]
    pub to_uid: i32,
    pub r#type: String,
    pub max_mid: i32,
}

/// One row of `mail_unread_load_incremental`'s query (`:470-473`): the largest `MID` in the
/// group, which carries the watermark forward even when nothing in it is unread, and the largest
/// that is still unread and not deleted, which is what the map records.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UnreadDeltaRow {
    #[sqlx(rename = "toUID")]
    pub to_uid: i32,
    pub r#type: String,
    pub max_mid: i32,
    pub unread_mid: i32,
}

/// `p_mail_unread_pool`, reduced to what the readers ask: the maxima per uid and the `MID` the
/// table had when they were last all collected.
#[derive(Debug, Clone, Default)]
pub struct MailUnreadMap {
    slots: HashMap<i32, [i32; MID_KINDS]>,
    watermark: i32,
}

impl MailUnreadMap {
    /// An empty map at watermark 0, which is what the loader starts from and what a failed
    /// full rebuild publishes (`mail_unread.c:382-387` zeroes the counts and leaves them zero
    /// when the build aborts).
    pub fn new() -> Self {
        Self::default()
    }

    /// `*p_watermark` of `:445`/`:509`.
    pub fn watermark(&self) -> i32 {
        self.watermark
    }

    /// `mail_unread_get` (`:633`): `None` covers both of C's non-positive returns — an uid that
    /// is not in the table and one that never had a slot — which the caller reads the same way.
    pub fn get(&self, uid: i32) -> Option<[i32; MID_KINDS]> {
        if uid <= 0 {
            return None;
        }
        self.slots.get(&uid).copied()
    }

    /// `mail_unread_slot_set_mid` (`:80`): only a positive `mid` moves a maximum, and only
    /// upward.
    fn set_mid(&mut self, uid: i32, kind: usize, mid: i32) {
        if mid <= 0 {
            return;
        }
        let slot = self.slots.entry(uid).or_insert([0; MID_KINDS]);
        if mid > slot[kind] {
            slot[kind] = mid;
        }
    }

    /// `mail_unread_update_map` (`:164`): the incremental path's entry point, with the same
    /// rejections — a non-positive uid, an unknown type, a non-positive `mid` are ignored
    /// (`:175-178`, returning 0, not an error) and a full table is one.
    pub fn merge(&mut self, uid: i32, kind: &str, mid: i32) -> Result<(), ()> {
        let Some(index) = type_index(kind) else {
            return Ok(());
        };
        if uid <= 0 || mid <= 0 {
            return Ok(());
        }
        if !self.slots.contains_key(&uid) && self.slots.len() >= MAX_USERS {
            tracing::error!("mail_unread map is full, cannot store uid={uid}");
            return Err(());
        }
        self.set_mid(uid, index, mid);

        Ok(())
    }

    /// The full rebuild loop of `mail_unread_load_all` (`:404-436`). The query already groups by
    /// `toUID, type`, so each uid arrives in consecutive rows and the `cur_uid` carry-over of C
    /// is just a repeated `set_mid` into the same slot. A row whose uid, type or maximum is
    /// unusable is skipped exactly as the C loop skips it (`:408-411`).
    ///
    /// `Err` is C's `-3` (`:415-420`), and as there the partial build is discarded.
    pub fn build(rows: impl IntoIterator<Item = UnreadRow>) -> Result<Self, ()> {
        let mut map = Self::new();
        for row in rows {
            let Some(index) = type_index(&row.r#type) else {
                continue;
            };
            if row.to_uid <= 0 || row.max_mid <= 0 {
                continue;
            }
            if !map.slots.contains_key(&row.to_uid) && map.slots.len() >= MAX_USERS {
                tracing::error!("mail_unread map is full, cannot store uid={}", row.to_uid);
                return Err(());
            }
            map.set_mid(row.to_uid, index, row.max_mid);
        }

        Ok(map)
    }

    /// The merge loop of `mail_unread_load_incremental` (`:486-512`), including the watermark it
    /// returns: the highest `MID` of any row, starting from the current one, so a group with
    /// nothing unread still advances it. On `Err` (C's `-3`) the watermark is left where it was.
    pub fn apply_delta(
        &mut self,
        rows: impl IntoIterator<Item = UnreadDeltaRow>,
    ) -> Result<(), ()> {
        let mut max_mid = self.watermark;
        for row in rows {
            if row.max_mid > max_mid {
                max_mid = row.max_mid;
            }
            if row.unread_mid > 0 && self.merge(row.to_uid, &row.r#type, row.unread_mid).is_err() {
                return Err(());
            }
        }
        self.watermark = max_mid;

        Ok(())
    }

    /// The `SELECT MAX(MID)` the full rebuild starts from (`mail_unread_query_max_mid`, `:218`):
    /// an empty table has no row value, which is 0 there and here.
    pub fn set_watermark(&mut self, mid: i32) {
        self.watermark = mid;
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }
}

#[cfg(test)]
#[path = "../tests/test_mail_unread.rs"]
mod tests;
