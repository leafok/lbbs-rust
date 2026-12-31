/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Session-local ordered id set with XOR incremental changes.
//!
//! Port of `src/xor_id_list.c` (v1.14.2). The same engine backs article favorites and the
//! user friend list: `base` is the saved set, `inc` holds the toggles made since the load,
//! and membership is the exclusive or of the two. A flush writes the new ids and deletes the
//! ones the session removed.

use crate::db::Db;

/// `XOR_ID_LIST_MAX_BASE_CNT` (`include/xor_id_list.h:14`): the largest saved set a caller
/// hands to the engine.
pub const MAX_BASE_CNT: usize = 10000;
/// `XOR_ID_LIST_MAX_INC_CNT` (`include/xor_id_list.h:18`): toggles buffered before a flush.
pub const MAX_INC_CNT: usize = 1000;

/// What asking to set or clear an id did, the values `xor_id_list_set` and the
/// favor/friend wrappers return.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Marked {
    /// `return 0`: the id already looked like the requested state.
    Unchanged,
    /// `return 1`: the toggle now sits in the increment.
    Pending,
    /// `return 2`: the increment held the toggle, so removing it restored the saved answer.
    Cancelled,
    /// `return 3`: the list is at its baseline cap and refused another entry.
    Limited,
}

/// The saved and incremental arrays of one owner. The table is named at the call sites, as
/// the C `XOR_ID_LIST_DB_SPEC` is: `friend_list(UID, fUID)` or `article_favorite(UID, AID)`.
#[derive(Debug, Clone, Default)]
pub struct IdList {
    uid: i32,
    base: Vec<i32>,
    inc: Vec<i32>,
}

impl IdList {
    pub fn from_base(uid: i32, base: Vec<i32>) -> Self {
        Self::from_base_capped(uid, base, MAX_BASE_CNT)
    }

    /// The baseline load of a caller with its own smaller cap (`MAX_FAVOR_AID_BASE_CNT`
    /// or `MAX_FRIEND_UID_BASE_CNT`).
    pub fn from_base_capped(uid: i32, base: Vec<i32>, cap: usize) -> Self {
        let mut base = base;
        base.sort_unstable();
        base.dedup();
        base.truncate(cap);
        Self {
            uid,
            base,
            inc: Vec::new(),
        }
    }

    pub fn uid(&self) -> i32 {
        self.uid
    }

    pub fn base(&self) -> &[i32] {
        &self.base
    }

    pub fn pending_ids(&self) -> &[i32] {
        &self.inc
    }

    pub fn base_len(&self) -> usize {
        self.base.len()
    }

    pub fn len(&self) -> usize {
        self.base.len() + self.inc.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn pending(&self) -> usize {
        self.inc.len()
    }

    pub fn is_full(&self) -> bool {
        self.inc.len() >= MAX_INC_CNT
    }

    pub fn flushable(&self) -> bool {
        self.uid > 0 && !self.inc.is_empty()
    }

    fn contains(ids: &[i32], id: i32) -> bool {
        ids.binary_search(&id).is_ok()
    }

    /// `xor_id_list_check` (`xor_id_list.c:366-381`).
    pub fn is_set(&self, id: i32) -> bool {
        Self::contains(&self.base, id) ^ Self::contains(&self.inc, id)
    }

    /// `xor_id_list_merge_view` (`:287-329`): the base and increment folded with XOR, without
    /// changing the list.
    pub fn merged_ids(&self) -> Vec<i32> {
        self.merged_ids_capped(MAX_BASE_CNT)
    }

    pub fn merged_ids_capped(&self, cap: usize) -> Vec<i32> {
        let mut out = Vec::with_capacity(self.len());
        let (mut i, mut j) = (0, 0);
        while i < self.base.len() || j < self.inc.len() {
            if out.len() >= cap {
                tracing::error!("Too many id list records for uid={}", self.uid);
                break;
            }
            if j >= self.inc.len() || (i < self.base.len() && self.base[i] < self.inc[j]) {
                out.push(self.base[i]);
                i += 1;
            } else if i >= self.base.len() || self.inc[j] < self.base[i] {
                out.push(self.inc[j]);
                j += 1;
            } else {
                i += 1;
                j += 1;
            }
        }
        out
    }

    /// The saves and removals [`save_inc`](Self::save_inc) writes: an increment id the saved
    /// set also holds is a removal, every other increment id is an addition.
    pub fn pending_changes(&self) -> (Vec<i32>, Vec<i32>) {
        let mut add = Vec::new();
        let mut remove = Vec::new();
        for id in &self.inc {
            if Self::contains(&self.base, *id) {
                remove.push(*id);
            } else {
                add.push(*id);
            }
        }
        (add, remove)
    }

    /// `xor_id_list_set` (`:383-468`) without the flush.
    pub fn set(&mut self, id: i32, state: bool) -> Marked {
        if self.is_set(id) == state {
            return Marked::Unchanged;
        }

        if let Ok(at) = self.inc.binary_search(&id) {
            self.inc.remove(at);
            return Marked::Cancelled;
        }

        let at = self.inc.partition_point(|held| *held < id);
        self.inc.insert(at, id);
        Marked::Pending
    }

    /// `xor_id_list_merge_inc` (`:331-364`): fold the XOR view into the saved set.
    pub fn merge_inc(&mut self) {
        self.merge_inc_capped(MAX_BASE_CNT);
    }

    pub fn merge_inc_capped(&mut self, cap: usize) {
        if self.inc.is_empty() {
            return;
        }
        self.base = self.merged_ids_capped(cap);
        self.inc.clear();
    }

    /// `xor_id_list_load` (`:87-169`): the saved ids for an owner, with the increment reset.
    pub async fn load(
        db: &Db,
        table: &str,
        owner_col: &str,
        id_col: &str,
        uid: i32,
    ) -> Result<Self, sqlx::Error> {
        Self::load_capped(db, table, owner_col, id_col, uid, MAX_BASE_CNT).await
    }

    pub async fn load_capped(
        db: &Db,
        table: &str,
        owner_col: &str,
        id_col: &str,
        uid: i32,
        cap: usize,
    ) -> Result<Self, sqlx::Error> {
        if uid == 0 {
            return Ok(Self::default());
        }
        let ids = db.id_list_ids(table, owner_col, id_col, uid).await?;
        let mut list = Self::from_base_capped(uid, ids, cap);
        if list.base.len() >= cap {
            tracing::error!("Too many {table} records for uid={uid}");
        }
        tracing::info!("Loaded {} {table} records for uid={uid}", list.base.len());
        list.inc.clear();
        Ok(list)
    }

    /// `xor_id_list_save_inc` (`:171-285`), with the two statements batched by
    /// [`Db::id_list_update`].
    pub async fn save_inc(
        &self,
        db: &Db,
        table: &str,
        owner_col: &str,
        id_col: &str,
    ) -> Result<(u64, u64), sqlx::Error> {
        if !self.flushable() {
            return Ok((0, 0));
        }
        let (add, remove) = self.pending_changes();
        let (inserted, deleted) = db
            .id_list_update(self.uid, table, owner_col, id_col, &add, &remove)
            .await?;
        tracing::info!(
            "Saved {inserted} and deleted {deleted} {table} records for uid={}",
            self.uid
        );
        Ok((inserted, deleted))
    }

    /// Appends to the increment after a backend-specific flush emptied it, the way the
    /// full-increment path of `xor_id_list_set` appends at the reset `inc_cnt`.
    pub(crate) fn push_inc(&mut self, id: i32) {
        self.inc.push(id);
    }

    /// `xor_id_list_set` made to flush a full increment first, as `mark` in the article log
    /// does.
    pub async fn mark(
        &mut self,
        db: &Db,
        table: &str,
        owner_col: &str,
        id_col: &str,
        id: i32,
        state: bool,
    ) -> Result<Marked, sqlx::Error> {
        if self.is_set(id) == state {
            return Ok(Marked::Unchanged);
        }
        if self.is_full() {
            self.save_inc(db, table, owner_col, id_col).await?;
            self.merge_inc();
            self.inc.push(id);
            return Ok(Marked::Pending);
        }
        Ok(self.set(id, state))
    }
}

#[cfg(test)]
#[path = "../tests/test_idlist.rs"]
mod tests;
