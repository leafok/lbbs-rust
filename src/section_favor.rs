/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The boards this reader marked as favorites, including the marks not yet written.
//!
//! Port of `src/section_favor.c` (v1.16.1), a thin view over [`crate::idlist::IdList`]:
//! `section_favorite(UID, SID)` is the saved set, toggles buffer in the increment, and the
//! table is written only when the increment is full or the session ends. Unlike the article
//! favorite and friend lists, the baseline is capped at [`MAX_FAVOR_SID_BASE_CNT`] (the
//! server's board ceiling), so a reader can hold at most that many favorite boards.
//!
//! # Deviations from C
//!
//! * C's `NULL` pointer checks answer `-1`; the port has no null inputs and returns the
//!   result directly.
//! * The session code loads the list in the leafok login path and flushes it at logout,
//!   matching `backend_leafok_login.c:1244-1249` and `1296-1300`; phpBB sessions keep an
//!   anonymous list because C loads and saves none for that backend either.

use crate::backend::LogBackend;
use crate::db::Db;
use crate::idlist::{IdList, MAX_INC_CNT, Marked};
use crate::paths::MAX_SECTION;

/// `MAX_FAVOR_SID_BASE_CNT` (`include/section_favor.h:19`): the board ceiling.
pub const MAX_FAVOR_SID_BASE_CNT: usize = MAX_SECTION;
/// `MAX_FAVOR_SID_INC_CNT` (`include/section_favor.h:20`).
pub const MAX_FAVOR_SID_INC_CNT: usize = MAX_INC_CNT;

const TABLE: &str = "section_favorite";
const OWNER_COL: &str = "UID";
const ID_COL: &str = "SID";

/// `SECTION_FAVOR BBS_section_favor;` — one account's saved favorite boards plus this
/// session's toggles.
#[derive(Debug, Clone, Default)]
pub struct SectionFavor {
    list: IdList,
}

impl SectionFavor {
    /// The zeroed global a guest starts with; `section_favor_load_db` with uid 0 reads nothing.
    pub fn anonymous() -> Self {
        Self::default()
    }

    pub fn from_base(uid: i32, sids: Vec<i32>) -> Self {
        Self {
            list: IdList::from_base_capped(uid, sids, MAX_FAVOR_SID_BASE_CNT),
        }
    }

    pub fn uid(&self) -> i32 {
        self.list.uid()
    }

    pub fn base(&self) -> &[i32] {
        self.list.base()
    }

    pub fn pending(&self) -> usize {
        self.list.pending()
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.list.is_full()
    }

    pub fn flushable(&self) -> bool {
        self.list.flushable()
    }

    /// `section_favor_check` (`section_favor.c:92-104`).
    pub fn is_favor(&self, sid: i32) -> bool {
        self.list.is_set(sid)
    }

    /// `section_favor_slots_used` (`section_favor.c:106-131`): the effective (XOR-merged)
    /// favorite count; below the raw-array cap the sum is already exact.
    pub fn slots_used(&self) -> usize {
        let raw = self.list.base_len() + self.list.pending();
        if raw < MAX_FAVOR_SID_BASE_CNT {
            return raw;
        }
        self.list.merged_ids_capped(MAX_FAVOR_SID_BASE_CNT).len()
    }

    /// `section_favor_set` (`section_favor.c:133-169`) without the flush. A list already at
    /// [`MAX_FAVOR_SID_BASE_CNT`] refuses another board.
    pub fn set(&mut self, sid: i32, state: bool) -> Marked {
        if state {
            if self.is_favor(sid) {
                return Marked::Unchanged;
            }
            if self.slots_used() >= MAX_FAVOR_SID_BASE_CNT {
                return Marked::Limited;
            }
        }
        self.list.set(sid, state)
    }

    /// `section_favor_merge_inc` (`section_favor.c:78-90`).
    pub fn merge_inc(&mut self) {
        self.list.merge_inc_capped(MAX_FAVOR_SID_BASE_CNT);
    }

    /// The sids [`save_inc`](Self::save_inc) would insert and delete.
    pub fn pending_changes(&self) -> (Vec<i32>, Vec<i32>) {
        self.list.pending_changes()
    }

    /// `section_favor_save_inc_db` (`section_favor.c:64-76`).
    pub async fn save_inc(&self, db: &Db) -> Result<(u64, u64), sqlx::Error> {
        self.list.save_inc(db, TABLE, OWNER_COL, ID_COL).await
    }

    /// A full increment flushes and merges before the new toggle, as C's xor engine does. The
    /// phpBB branch has no section-favorite worker call and its session keeps uid 0, matching
    /// C's unloaded `BBS_section_favor` there: the toggle only folds into the local list.
    pub async fn mark(
        &mut self,
        via: LogBackend<'_>,
        sid: i32,
        state: bool,
    ) -> Result<Marked, String> {
        if state {
            if self.is_favor(sid) {
                return Ok(Marked::Unchanged);
            }
            if self.slots_used() >= MAX_FAVOR_SID_BASE_CNT {
                return Ok(Marked::Limited);
            }
        }
        match via {
            LogBackend::Db(db) => self
                .list
                .mark(db, TABLE, OWNER_COL, ID_COL, sid, state)
                .await
                .map_err(|e| e.to_string()),
            LogBackend::Phpbb(_) => {
                if self.list.is_set(sid) == state {
                    return Ok(Marked::Unchanged);
                }
                if self.list.is_full() {
                    self.merge_inc();
                    self.list.push_inc(sid);
                    return Ok(Marked::Pending);
                }
                Ok(self.list.set(sid, state))
            }
        }
    }

    /// `section_favor_load_db` (`section_favor.c:35-48`): the saved favorites for a logged-in
    /// uid. Guest id 0 gets no query.
    pub async fn load(db: &Db, uid: i32) -> Result<Self, sqlx::Error> {
        Ok(Self {
            list: IdList::load_capped(db, TABLE, OWNER_COL, ID_COL, uid, MAX_FAVOR_SID_BASE_CNT)
                .await?,
        })
    }
}

#[cfg(test)]
#[path = "../tests/test_section_favor.rs"]
mod tests;
