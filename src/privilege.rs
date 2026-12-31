/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! User privileges, ported from `src/user_priv.c` and `include/user_priv.h`.
//!
//! One record per session answers two questions: *what may this user do at all*
//! ([`UserPriv::g_priv`], the global word) and *what may they do in board N*
//! ([`UserPriv::getpriv`]). A third number, [`UserPriv::level`], is a rank used by the
//! menu layer and by the SSH-only staff rule in [`crate::login`].
//!
//! The two level predicates are deliberately different, as in C: [`UserPriv::checklevel`]
//! is a mask test and [`UserPriv::checklevel2`] is a numeric `>=` test on the same value.
//! Because the ranks are powers of two that get OR-ed together, `>=` behaves like "at
//! least this senior", which is what the staff gate relies on.
//!
//! # Deviations from C
//!
//! * `s_priv_list` is a `Vec` capped at [`paths::MAX_SECTION`] instead of a fixed array;
//!   C's array is a zero-initialized global whose unused slots still hold `0`, where the
//!   port has no entry at all. `UserPriv::search` answers with a hit flag, as C does, so
//!   neither one reads a slot that holds nothing.
//! * `load` takes the pool, not a live `MYSQL*`, and each statement autocommits. C's
//!   `load_priv` returns `1` when the connection is `NULL` and `-1` on a query error; the
//!   port returns the [`sqlx::Error`] instead, since every caller only tested `!= 0`.
//! * `load` builds a fresh record instead of resetting the fields of a reused global; C
//!   zeroes `s_priv_list` at the top of `load_priv` (`user_priv.c:151`), so both start from the same
//!   place.

use crate::db::Db;
use crate::paths;

/// `enum user_priv_t` — the exact values, including the unused `0x10` gap and the `0x80`
/// bit that `S_ADMIN` and `S_ALL` assume but no query ever sets.
pub const S_NONE: i32 = 0x0;
pub const S_LIST: i32 = 0x1;
pub const S_GETEXP: i32 = 0x2;
pub const S_POST: i32 = 0x4;
pub const S_MSG: i32 = 0x8;
pub const S_MAN_S: i32 = 0x20;
/// `0x40 | 0x20`
pub const S_MAN_M: i32 = 0x60;
/// `0x80 | 0x40 | 0x20`
pub const S_ADMIN: i32 = 0xe0;
pub const S_ALL: i32 = 0xff;
/// `S_LIST | S_GETEXP`, the baseline every logged-in user gets.
pub const S_DEFAULT: i32 = 0x3;

/// `enum user_level_t` — `P_AUTH_USER` and `P_MAN_C` are reserved and unused.
pub const P_GUEST: i32 = 0x0;
pub const P_USER: i32 = 0x1;
pub const P_AUTH_USER: i32 = 0x2;
pub const P_MAN_S: i32 = 0x4;
pub const P_MAN_M: i32 = 0x8;
pub const P_MAN_C: i32 = 0x10;
pub const P_ADMIN_S: i32 = 0x20;
pub const P_ADMIN_M: i32 = 0x40;

/// One row of `s_priv_list`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SectionPriv {
    pub sid: i16,
    pub s_priv: i32,
    pub is_favor: bool,
}

/// `BBS_user_priv`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserPriv {
    pub uid: i32,
    pub level: i32,
    pub g_priv: i32,
    /// `s_priv_list`, in `sid` order — the order the fixed insert maintains, not the order
    /// the boards arrived in.
    sections: Vec<SectionPriv>,
}

impl Default for UserPriv {
    /// The zeroed global, which is what a session sees before a login has filled it in.
    fn default() -> Self {
        Self {
            uid: 0,
            level: 0,
            g_priv: 0,
            sections: Vec::new(),
        }
    }
}

impl UserPriv {
    /// The starting point of `load_priv` (`:154-157`), before any query has run.
    pub fn new(uid: i32) -> Self {
        Self {
            uid,
            level: if uid == 0 { P_GUEST } else { P_USER },
            g_priv: S_DEFAULT,
            sections: Vec::new(),
        }
    }

    pub fn section_privs(&self) -> &[SectionPriv] {
        &self.sections
    }

    /// `search_priv` (`:31-63`): the binary search, with C's `found` flag. An insert at the
    /// offset it returns therefore keeps the list sorted, which is what makes every stored
    /// board findable again — the flag also means a miss is a miss, not the slot the search
    /// stopped beside.
    fn search(&self, sid: i16) -> (usize, bool) {
        // `left` and `right` are signed because C's are, and an empty list starts with
        // `right == -1`, which is what keeps its loop from running.
        let mut left: i64 = 0;
        let mut right = self.sections.len() as i64 - 1;
        let mut found = false;

        while left <= right {
            let mid = (left + right) / 2;
            let entry = self.sections[mid as usize].sid;
            if sid < entry {
                right = mid - 1;
            } else if sid > entry {
                left = mid + 1;
            } else {
                found = true;
                left = mid;
                break;
            }
        }

        // `left` is the insertion point when nothing matched, and the match when something
        // did; either way it stays inside `0..=len`.
        (left as usize, found)
    }

    /// `setpriv` (`:65-103`). `sid == 0` is the global word, not a list entry.
    pub fn setpriv(&mut self, sid: i16, s_priv: i32, is_favor: bool) -> Result<(), Full> {
        if sid == 0 {
            self.g_priv = s_priv;
            return Ok(());
        }

        let (offset, found) = self.search(sid);
        if let Some(entry) = self.sections.get_mut(offset).filter(|_| found) {
            entry.s_priv = s_priv;
            entry.is_favor = is_favor;
            return Ok(());
        }

        if self.sections.len() >= paths::MAX_SECTION {
            return Err(Full);
        }

        self.sections.insert(
            offset,
            SectionPriv {
                sid,
                s_priv,
                is_favor,
            },
        );

        Ok(())
    }

    /// `getpriv` (`:105-117`): the stored word, or the global one for an unknown board, or
    /// `S_NONE` for a negative `sid`. `sid == 0` is never a list entry, so it always reads
    /// the global word — which is how `checkpriv(&BBS_priv, 0, priv)` works in the menu.
    pub fn getpriv(&self, sid: i16) -> (i32, bool) {
        let (offset, found) = self.search(sid);
        if let Some(entry) = self.sections.get(offset).filter(|_| found) {
            return (entry.s_priv, entry.is_favor);
        }

        (if sid >= 0 { self.g_priv } else { S_NONE }, false)
    }

    /// `checkpriv` (`user_priv.h:81-85`): every bit asked for must be present.
    pub fn checkpriv(&self, sid: i16, priv_bits: i32) -> bool {
        (self.getpriv(sid).0 & priv_bits) == priv_bits
    }

    /// The global word, the form the menu layer uses (`checkpriv(&BBS_priv, 0, priv)`).
    pub fn check_global(&self, priv_bits: i32) -> bool {
        (self.g_priv & priv_bits) == priv_bits
    }

    /// `checklevel` (`user_priv.h:61-69`): a mask test, with `P_GUEST` meaning "anyone".
    pub fn checklevel(&self, level: i32) -> bool {
        if level == P_GUEST {
            return true;
        }
        self.level & level != 0
    }

    /// `checklevel2` (`user_priv.h:72-75`): a numeric comparison, which is how the
    /// per-board `read_user_level` / `write_user_level` gates and the staff-only SSH rule
    /// are evaluated.
    pub fn checklevel2(&self, level: i32) -> bool {
        self.level >= level
    }

    /// `is_favor` (`user_priv.h:87-92`).
    pub fn is_favor(&self, sid: i16) -> bool {
        self.getpriv(sid).1
    }

    /// The board privileges a session may exercise, or `None` when the board is not in the
    /// list, in which case [`UserPriv::getpriv`] reports the global word instead.
    pub fn section(&self, sid: i16) -> Option<SectionPriv> {
        let (offset, found) = self.search(sid);
        if found {
            self.sections.get(offset).copied()
        } else {
            None
        }
    }
}

/// Bookkeeping for `setpriv` refusals: the list holds [`paths::MAX_SECTION`] boards, and
/// each pass of [`load`] keeps going with the privileges it already gathered. A refused
/// entry reads back as the global word, so a dropped board ban or read restriction quietly
/// loosens access — hence the first refusal and the total are logged per pass.
#[derive(Default)]
struct Dropped {
    count: usize,
    first_sid: i16,
}

impl Dropped {
    fn add(&mut self, sid: i16) {
        if self.count == 0 {
            self.first_sid = sid;
        }
        self.count += 1;
    }

    fn report(&self, uid: i32, stage: &str) {
        if self.count > 0 {
            tracing::error!(
                "Drop privilege of {} section(s) of user {} from SID {} at {} stage: \
                 s_priv_list limit {} reached",
                self.count,
                uid,
                self.first_sid,
                stage,
                paths::MAX_SECTION
            );
        }
    }
}

/// `setpriv` had nowhere left to put the entry (`:83-86`); `Dropped` is what reports it
/// instead of leaving the refusal silent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Full;

/// `load_priv` (`user_priv.c:141-335`), one query per step in the original order — the
/// order matters because each pass reads the words the previous one left behind.
pub async fn load(db: &Db, uid: i32) -> Result<UserPriv, sqlx::Error> {
    let mut privs = UserPriv::new(uid);

    // Permission (`:164`): the two global bits come only from a verified account.
    if let Some(flags) = db.user_flags(uid).await? {
        if flags.p_post {
            privs.g_priv |= S_POST;
        }
        if flags.p_msg {
            privs.g_priv |= S_MSG;
        }
    }

    // Admin (`:185`).
    if let Some(major) = db.admin_major(uid).await? {
        privs.level |= if major { P_ADMIN_M } else { P_ADMIN_S };
        privs.g_priv |= if major { S_ALL } else { S_ADMIN };
    }

    // Section master (`:207`).
    let mut dropped = Dropped::default();
    for row in db.masterships(uid).await? {
        let sid = row.sid;
        let major = row.major;
        privs.level |= if major { P_MAN_M } else { P_MAN_S };
        let (current, is_favor) = privs.getpriv(sid);
        let s_priv = current | if major { S_MAN_M } else { S_MAN_S };
        if privs.setpriv(sid, s_priv, is_favor).is_err() {
            dropped.add(sid);
        }
    }
    dropped.report(uid, "section master");

    // Section status (`:239`), a per-board pass over every enabled board.
    let mut dropped = Dropped::default();
    for row in db.section_levels().await? {
        let sid = row.sid;
        let (mut s_priv, is_favor) = privs.getpriv(sid);
        if privs.level < row.read_user_level as i32 {
            s_priv &= !S_LIST;
        }
        if privs.level < row.write_user_level as i32 {
            s_priv &= !S_POST;
        }
        if !row.exp_get {
            s_priv &= !S_GETEXP;
        }
        if privs.setpriv(sid, s_priv, is_favor).is_err() {
            dropped.add(sid);
        }
    }
    dropped.report(uid, "section status");

    // Section ban (`:286`).
    let mut dropped = Dropped::default();
    for sid in db.banned_sids(uid).await? {
        let (s_priv, is_favor) = privs.getpriv(sid);
        if privs.setpriv(sid, s_priv & !S_POST, is_favor).is_err() {
            dropped.add(sid);
        }
    }
    dropped.report(uid, "section ban");

    // Favourites (`:346`): the flag lives on the list entry, and reaching a board through
    // the global word first is what materialises the entry.
    let mut dropped = Dropped::default();
    for sid in db.favorite_sids(uid).await? {
        let (s_priv, is_favor) = privs.getpriv(sid);
        if !is_favor && privs.setpriv(sid, s_priv, true).is_err() {
            dropped.add(sid);
        }
    }
    dropped.report(uid, "section favorite");

    Ok(privs)
}

#[cfg(test)]
#[path = "../tests/test_privilege.rs"]
mod tests;
