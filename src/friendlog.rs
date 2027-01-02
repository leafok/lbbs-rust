/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The accounts this reader marked as friends.
//!
//! Port of `src/user_friend.c` (v1.14.2), which is a thin view over [`crate::idlist::IdList`]:
//! `friend_list(UID, fUID)` is the saved set, toggles buffer in the increment, and the table is
//! written only when the increment is full or the session ends. A friend page resolves the
//! merged uid list against the roster, queueing the removal of uids that no longer exist.

use crate::backend::LogBackend;
use crate::db::Db;
use crate::idlist::{IdList, MAX_INC_CNT, Marked};
use crate::roster::{Roster, UserInfo, username_starts_with};

/// `MAX_FRIEND_UID_BASE_CNT` / `MAX_FRIEND_UID_INC_CNT` (`include/user_friend.h:18-19`).
pub const MAX_FRIEND_UID_BASE_CNT: usize = 1000;
pub const MAX_FRIEND_UID_INC_CNT: usize = MAX_INC_CNT;

const TABLE: &str = "friend_list";
const OWNER_COL: &str = "UID";
const ID_COL: &str = "fUID";

/// `USER_FRIEND BBS_user_friend;` — one account's saved friends plus this session's toggles.
#[derive(Debug, Clone, Default)]
pub struct FriendLog {
    list: IdList,
}

impl FriendLog {
    /// The zeroed global a guest starts with; `user_friend_load(0, …)` reads nothing.
    pub fn anonymous() -> Self {
        Self::default()
    }

    pub fn from_base(uid: i32, fuids: Vec<i32>) -> Self {
        Self {
            list: IdList::from_base_capped(uid, fuids, MAX_FRIEND_UID_BASE_CNT),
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

    /// `user_friend_check` (`user_friend.c:94-106`).
    pub fn is_friend(&self, fuid: i32) -> bool {
        self.list.is_set(fuid)
    }

    /// `user_friend_slots_used` (`user_friend.c:108-134`): the effective (XOR-merged)
    /// friend count; below the raw-array cap the sum is already exact.
    pub fn slots_used(&self) -> usize {
        let raw = self.list.base_len() + self.list.pending();
        if raw < MAX_FRIEND_UID_BASE_CNT {
            return raw;
        }
        self.list.merged_ids_capped(MAX_FRIEND_UID_BASE_CNT).len()
    }

    /// `user_friend_set` (`user_friend.c:135-176`) without the flush. Adding oneself is
    /// refused, and a list already at [`MAX_FRIEND_UID_BASE_CNT`] refuses another friend.
    pub fn set(&mut self, fuid: i32, state: bool) -> Marked {
        if state && fuid == self.uid() {
            return Marked::Unchanged;
        }
        if state {
            if self.is_friend(fuid) {
                return Marked::Unchanged;
            }
            if self.slots_used() >= MAX_FRIEND_UID_BASE_CNT {
                return Marked::Limited;
            }
        }
        self.list.set(fuid, state)
    }

    /// `user_friend_merge_inc` (`:78-90`).
    pub fn merge_inc(&mut self) {
        self.list.merge_inc_capped(MAX_FRIEND_UID_BASE_CNT);
    }

    /// The uids [`save_inc`](Self::save_inc) would insert and delete, exposed for the
    /// phpBB session save, which diffs the increment itself
    /// (`backend_phpbb_login.c:355-400`).
    pub fn pending_changes(&self) -> (Vec<i32>, Vec<i32>) {
        self.list.pending_changes()
    }

    /// `user_friend_save_inc` (`:64-76`).
    pub async fn save_inc(&self, db: &Db) -> Result<(u64, u64), sqlx::Error> {
        self.list.save_inc(db, TABLE, OWNER_COL, ID_COL).await
    }

    /// [`save_inc`](Self::save_inc) under whichever backend the daemon runs: the leafok
    /// table, or the phpBB worker's `friend_save` — C routes the friend flush through
    /// `backend_phpbb_friend_save_inc` at session save (`backend_phpbb_login.c:499`), the
    /// friend analogue of the `save_inc` pointers view/favor get at load (`420`, `426`).
    pub async fn save_via(&self, via: LogBackend<'_>) -> Result<(), String> {
        match via {
            LogBackend::Db(db) => self
                .save_inc(db)
                .await
                .map(|_| ())
                .map_err(|e| e.to_string()),
            LogBackend::Phpbb(client) => crate::phpbb::login::friend_save_inc(client, self).await,
        }
    }

    /// A full increment flushes and merges before the new toggle, as C's xor engine does.
    /// The phpBB branch keeps the same ladder — the C engine is shared and only the
    /// `save_inc` pointer differs — flushing through the worker instead of the table.
    pub async fn mark(
        &mut self,
        via: LogBackend<'_>,
        fuid: i32,
        state: bool,
    ) -> Result<Marked, String> {
        if state && fuid == self.uid() {
            return Ok(Marked::Unchanged);
        }
        if state {
            if self.is_friend(fuid) {
                return Ok(Marked::Unchanged);
            }
            if self.slots_used() >= MAX_FRIEND_UID_BASE_CNT {
                return Ok(Marked::Limited);
            }
        }
        match via {
            LogBackend::Db(db) => self
                .list
                .mark(db, TABLE, OWNER_COL, ID_COL, fuid, state)
                .await
                .map_err(|e| e.to_string()),
            LogBackend::Phpbb(client) => {
                if self.list.is_set(fuid) == state {
                    return Ok(Marked::Unchanged);
                }
                if self.list.is_full() {
                    crate::phpbb::login::friend_save_inc(client, self).await?;
                    self.merge_inc();
                    self.list.push_inc(fuid);
                    return Ok(Marked::Pending);
                }
                Ok(self.list.set(fuid, state))
            }
        }
    }

    /// `user_friend_load` (`:35-48`): the saved friends for a logged-in uid. Guest id 0 gets
    /// no query.
    pub async fn load(db: &Db, uid: i32) -> Result<Self, sqlx::Error> {
        Ok(Self {
            list: IdList::load_capped(db, TABLE, OWNER_COL, ID_COL, uid, MAX_FRIEND_UID_BASE_CNT)
                .await?,
        })
    }

    /// `query_friend_users` (`user_friend.c:127-222`): one window-sized page of friends.
    /// A uid that is no longer in the roster is removed from the increment, and the scan
    /// reaches one row further so the page stays full; the page count is then recomputed from
    /// the shrunken list.
    pub fn users_page(
        &mut self,
        page_id: i32,
        page_size: i32,
        roster: &Roster,
    ) -> (Vec<UserInfo>, i32) {
        let fuids = self.list.merged_ids_capped(MAX_FRIEND_UID_BASE_CNT);
        let total = fuids.len() as i32;
        let page_count = if page_size <= 0 {
            0
        } else {
            (total + page_size - 1) / page_size
        };
        if page_size <= 0 || page_id < 0 || page_id >= page_count {
            return (Vec::new(), page_count);
        }

        let offset = page_id * page_size;
        let mut page_limit = (offset + page_size).min(total);
        let mut scan = offset;
        let mut users = Vec::new();
        let mut skipped = 0;
        while (users.len() as i32) < page_size && scan < page_limit {
            let fuid = fuids[scan as usize];
            scan += 1;
            match roster.by_uid(fuid) {
                Some(user) => users.push(user.clone()),
                None => {
                    tracing::error!("friend_list uid={fuid} not found");
                    if !matches!(self.set(fuid, false), Marked::Unchanged) && page_limit < total {
                        page_limit += 1;
                    }
                    skipped += 1;
                }
            }
        }
        if skipped > 0 {
            tracing::info!(
                "Skipped {skipped} unavailable friend users for uid={}",
                self.uid()
            );
            let total = self.list.merged_ids_capped(MAX_FRIEND_UID_BASE_CNT).len() as i32;
            let page_count = if page_size <= 0 {
                0
            } else {
                (total + page_size - 1) / page_size
            };
            return (users, page_count);
        }

        (users, page_count)
    }

    /// `query_friend_users_by_prefix` (`user_friend.c:275-369`, v1.16): the live prefix filter
    /// of the friend page. It walks the merged uid list in order, queues removal for friends
    /// no longer in the roster, and pages the ones whose username starts with `prefix`.
    /// Returns the page and its page count; a page outside the range is empty, as in
    /// [`FriendLog::users_page`].
    pub fn users_page_by_prefix(
        &mut self,
        prefix: &str,
        page_id: i32,
        page_size: i32,
        roster: &Roster,
    ) -> (Vec<UserInfo>, i32) {
        if prefix.is_empty() || page_size <= 0 {
            return (Vec::new(), 0);
        }
        let fuids = self.list.merged_ids_capped(MAX_FRIEND_UID_BASE_CNT);
        let start = i64::from(page_id) * i64::from(page_size);
        let mut users = Vec::new();
        let mut match_count: i32 = 0;
        let mut skipped = 0usize;

        for fuid in fuids {
            let Some(user) = roster.by_uid(fuid) else {
                tracing::error!("friend_list uid={fuid} not found");
                if self.set(fuid, false) == Marked::Limited {
                    tracing::error!("user_friend_set(uid={fuid}, 0) error");
                }
                skipped += 1;
                continue;
            };
            if !username_starts_with(&user.username, prefix) {
                continue;
            }
            if i64::from(match_count) >= start && (users.len() as i32) < page_size {
                users.push(user.clone());
            }
            match_count += 1;
        }

        let page_count = (match_count + page_size - 1) / page_size;
        if skipped > 0 {
            tracing::info!(
                "Skipped {skipped} unavailable friend users for uid={}",
                self.uid()
            );
        }
        if match_count > 0 && (page_id < 0 || page_id >= page_count) {
            return (Vec::new(), page_count);
        }
        (users, page_count)
    }
}

#[cfg(test)]
#[path = "../tests/test_friendlog.rs"]
mod tests;
