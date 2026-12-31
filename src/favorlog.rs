/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Which threads this reader starred, including the stars not yet written.
//!
//! Mirrors `src/article_favor.c`. Like [`crate::viewlog`] this is a sorted saved set plus a
//! sorted per-session increment, but here the increment means "toggled since login" rather
//! than "added": starring a thread the account already owns puts its aid in the increment so
//! the flush can `DELETE` it. Membership is therefore the exclusive or of the two arrays
//! (`article_favor_check`, `xor_id_list.c:388-403`), and folding the increment in is a
//! symmetric difference (`article_favor_merge_inc`, `xor_id_list.c:353-386`).
//!
//! Only a topic root can be starred: every caller passes `aid` when `tid == 0` and `tid`
//! otherwise (`section_list_display.c:1436`, `1437`), and the table's own key is the root
//! article's id.
//!
//! # Deviations from C
//!
//! * `xor_id_list.c:429-449` cancels a pending toggle by removing `aid_inc[left]`, where
//!   `left` is whatever the membership search left behind — it happens to be the increment's
//!   index only when the aid was found there. The port searches the increment for the aid
//!   outright, which is the branch's stated intent.
//! * `MAX_FAVOR_AID_BASE_CNT` caps the effective star count (2000 since v1.14.3); loading
//!   more logs `Too many article_favorite records for uid=%d` and drops the tail, and adding
//!   past the cap returns [`Marked::Limited`] instead of growing an array past its C size.
//! * The overflow path in C returns -2 and keeps appending past the end of the array when
//!   the flush fails. The port propagates the error and leaves the arrays alone.

use crate::backend::LogBackend;
use crate::db::Db;

/// `MAX_FAVOR_AID_INC_CNT` (`include/article_favor.h:18`): toggles buffered before a flush.
pub const MAX_FAVOR_AID_INC_CNT: usize = 1000;

/// `MAX_FAVOR_AID_BASE_CNT` (`include/article_favor.h:19`): the effective star cap.
pub const MAX_FAVOR_AID_BASE_CNT: usize = 2000;

/// What asking to star or unstar a thread did. C's `article_favor_set` returns 0, 1 or 2;
/// 1 and 2 are distinguished here because they mean opposite things for the increment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marked {
    /// `return 0` (`xor_id_list.c:424-427`): the thread already looked like `state`.
    Unchanged,
    /// `return 1` (`:489`): the toggle now sits in the increment, waiting for a flush.
    Pending,
    /// `return 2` (`:448`): the increment held the toggle, so dropping it restores the saved
    /// answer and nothing needs writing.
    Cancelled,
    /// `return 3` (`ARTICLE_FAVOR_SET_LIMITED`): the effective star count already reached
    /// [`MAX_FAVOR_AID_BASE_CNT`].
    Limited,
}

/// The star state of one account: the saved aids, then this session's toggles.
#[derive(Debug, Clone, Default)]
pub struct FavorLog {
    /// `ARTICLE_FAVOR::uid`, the account the increment is written under.
    uid: i32,
    /// Topic-root aids from `article_favorite`, ascending.
    base: Vec<i32>,
    /// Roots toggled since the load, ascending.
    inc: Vec<i32>,
}

impl FavorLog {
    /// `ARTICLE_FAVOR BBS_article_favor;` — what a guest session keeps for its whole life,
    /// since `article_favor_load` returns early for uid 0 (`xor_id_list.c:110-112`).
    pub fn anonymous() -> Self {
        Self::default()
    }

    /// A loaded log whose saved set is already in hand, which is also what the tests use.
    pub fn from_base(uid: i32, base: Vec<i32>) -> Self {
        let mut base = sorted(base);
        base.truncate(MAX_FAVOR_AID_BASE_CNT);
        Self {
            uid,
            base,
            inc: Vec::new(),
        }
    }

    /// `aid_base_cnt` plus `aid_inc_cnt`.
    /// `ARTICLE_FAVOR::uid`, the account the message about a skipped page names.
    pub fn uid(&self) -> i32 {
        self.uid
    }

    pub fn len(&self) -> usize {
        self.base.len() + self.inc.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// `aid_inc_cnt`: how many toggles the next flush would write.
    pub fn pending(&self) -> usize {
        self.inc.len()
    }

    /// Whether the increment has room for another toggle.
    pub fn is_full(&self) -> bool {
        self.inc.len() >= MAX_FAVOR_AID_INC_CNT
    }

    /// Whether [`save_inc`](Self::save_inc) has anything to write — C's guard at
    /// `xor_id_list.c:292-294`, which keeps a guest out of the table entirely.
    pub fn flushable(&self) -> bool {
        self.uid > 0 && !self.inc.is_empty()
    }

    /// `article_favor_check` (`xor_id_list.c:388-403`): held by exactly one of the arrays.
    pub fn is_favor(&self, aid: i32) -> bool {
        self.base.binary_search(&aid).is_ok() ^ self.inc.binary_search(&aid).is_ok()
    }

    /// `article_favor_slots_used` (`article_favor.c:180-205`): the effective (XOR-merged)
    /// count of starred threads; below the raw-array cap the sum is already exact.
    pub fn slots_used(&self) -> usize {
        let raw = self.base.len() + self.inc.len();
        if raw < MAX_FAVOR_AID_BASE_CNT {
            return raw;
        }
        self.favor_aids().len()
    }

    /// The aids [`save_inc`](Self::save_inc) would insert and delete, which is the two-pointer
    /// walk at `xor_id_list.c:207-246` made a pair of vectors.
    ///
    /// An aid in the increment alone is a new star; an aid the saved set also holds is one
    /// the session just unstarred.
    pub fn pending_changes(&self) -> (Vec<i32>, Vec<i32>) {
        let mut add = Vec::new();
        let mut remove = Vec::new();

        for aid in &self.inc {
            if self.base.binary_search(aid).is_ok() {
                remove.push(*aid);
            } else {
                add.push(*aid);
            }
        }

        (add, remove)
    }

    /// The merged, ascending star list — what `query_favor_articles` walks after flushing
    /// (`article_favor.c:286-290`, walked at `:312-314`).
    pub fn favor_aids(&self) -> Vec<i32> {
        let mut aids: Vec<i32> = self
            .inc
            .iter()
            .copied()
            .filter(|aid| !self.base.binary_search(aid).is_ok())
            .collect();
        aids.extend(
            self.base
                .iter()
                .copied()
                .filter(|aid| !self.inc.binary_search(aid).is_ok()),
        );
        aids.sort_unstable();
        aids
    }

    /// `article_favor_set` (`article_favor.c:207-263`) minus the flush.
    ///
    /// Callers that want C's whole sequence use [`mark`](Self::mark).
    pub fn set(&mut self, aid: i32, state: bool) -> Marked {
        if self.is_favor(aid) == state {
            return Marked::Unchanged;
        }
        if state && self.slots_used() >= MAX_FAVOR_AID_BASE_CNT {
            return Marked::Limited;
        }

        if let Ok(at) = self.inc.binary_search(&aid) {
            // The toggle cancels itself: the saved set already says what state asks for.
            self.inc.remove(at);
            return Marked::Cancelled;
        }

        let at = self.inc.partition_point(|held| *held < aid);
        self.inc.insert(at, aid);
        Marked::Pending
    }

    /// `article_favor_save_inc` (`xor_id_list.c:168-277`): insert the new stars, delete the
    /// removed ones, both batched inside [`Db::favor_update`]. The increment stays in place,
    /// as in C — the session-end call at `backend_leafok_login.c:1248` never merges, because the process
    /// is about to exit.
    pub async fn save_inc(&self, db: &Db) -> Result<(u64, u64), sqlx::Error> {
        if !self.flushable() {
            return Ok((0, 0));
        }

        let (add, remove) = self.pending_changes();
        let (inserted, deleted) = db.favor_update(self.uid, &add, &remove).await?;

        tracing::info!(
            "Saved {inserted} and deleted {deleted} article_favorite records for uid={}",
            self.uid
        );

        Ok((inserted, deleted))
    }

    /// [`save_inc`](Self::save_inc) under whichever backend the daemon runs: the leafok
    /// table, or the phpBB worker's `favorite_save` — C swaps this log's `save_inc`
    /// pointer at session load (`backend_phpbb_login.c:418`).
    pub async fn save_via(&self, via: LogBackend<'_>) -> Result<(), String> {
        match via {
            LogBackend::Db(db) => self
                .save_inc(db)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            LogBackend::Phpbb(client) => crate::phpbb::login::favorite_save_inc(client, self).await,
        }
    }

    /// `article_favor.c:245-258`: v1.15.0 makes room only when the increment is full *and* this
    /// aid is not already in it — an aid the toggle is about to remove needs no flush.
    pub async fn mark(
        &mut self,
        via: LogBackend<'_>,
        aid: i32,
        state: bool,
    ) -> Result<Marked, String> {
        if self.is_favor(aid) == state {
            return Ok(Marked::Unchanged);
        }
        if state && self.slots_used() >= MAX_FAVOR_AID_BASE_CNT {
            return Ok(Marked::Limited);
        }

        if self.is_full() && self.inc.binary_search(&aid).is_err() {
            self.save_via(via).await?;
            self.merge_inc();
        }

        Ok(self.set(aid, state))
    }

    /// `article_favor_merge_inc` (`xor_id_list.c:353-386`): fold the increment into the
    /// saved set with the same exclusive or the readers use, so a star and an unstar of the
    /// same thread both cancel out and the list stays ascending.
    pub fn merge_inc(&mut self) {
        if self.inc.is_empty() {
            return;
        }

        let mut merged = Vec::with_capacity(self.base.len() + self.inc.len());
        let (mut i, mut j) = (0, 0);
        while i < self.base.len() || j < self.inc.len() {
            // The sentinel stands for "this list is exhausted", which no real aid reaches.
            let base = *self.base.get(i).unwrap_or(&i32::MAX);
            let fresh = *self.inc.get(j).unwrap_or(&i32::MAX);

            if base == fresh {
                // Both lists hold the aid: the session toggled a saved star, so the merged
                // answer is the opposite of the saved one and the aid goes into neither list
                // (`xor_id_list.c:341-346`).
                i += 1;
                j += 1;
            } else if base < fresh {
                merged.push(base);
                i += 1;
            } else {
                merged.push(fresh);
                j += 1;
            }
        }

        self.base = merged;
        self.inc.clear();
    }

    /// `article_favor_load` (`xor_id_list.c:87-166`): the saved stars for a logged-in uid,
    /// with the increment reset. A guest id has no rows and gets no query.
    pub async fn load(db: &Db, uid: i32) -> Result<Self, sqlx::Error> {
        if uid == 0 {
            return Ok(Self::anonymous());
        }

        let mut base = sorted(db.favor_aids(uid).await?);
        if base.len() >= MAX_FAVOR_AID_BASE_CNT {
            tracing::error!("Too many article_favorite records for uid={uid}");
        }
        base.truncate(MAX_FAVOR_AID_BASE_CNT);
        let len = base.len();

        tracing::info!("Loaded {len} article_favorite records for uid={uid}");

        Ok(Self {
            uid,
            base,
            inc: Vec::new(),
        })
    }
}

/// `ORDER BY AID` sorts the rows already, but both arrays are documented as ascending.
fn sorted(mut aids: Vec<i32>) -> Vec<i32> {
    aids.sort_unstable();
    aids
}

#[cfg(test)]
#[path = "../tests/test_favorlog.rs"]
mod tests;
