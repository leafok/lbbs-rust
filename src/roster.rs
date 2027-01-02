/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The people on the board: `src/user_list.c` and `src/user_stat.c`.
//!
//! [`Roster`], [`OnlineList`] and [`UserStatMap`] are the three tables the C daemon keeps in
//! the `user_list` shared-memory segment. The C code loads a fresh copy into the inactive
//! half of a double buffer and then swaps two indices under a write lock, so a reader never
//! waits for a reload; [`crate::state`] keeps that property by publishing a new `Arc` instead
//! of editing the old table.
//!
//! Two identities are kept apart throughout, exactly as the C structs do:
//!
//! * `uid` is the database key (`user_list.UID`), and
//! * `id` is the position of a user in [`Roster::users`], which [`Roster::load`] orders by
//!   `(strcasecmp(username), uid)` — the C pool's own sort from v1.15.0 on, where the load
//!   query's `ORDER BY username` was not enough — so an `id` is only meaningful for as
//!   long as the roster version it came from is current. Sessions carry an `id` for this
//!   reason, and every lookup that survives a reload goes through `uid`.

use std::cmp::Ordering;

use crate::board::{Article, trunc_bytes};
use crate::db::{OnlineRow, UserRow};
use crate::paths::{
    CURRENT_ACTION_MAX_LEN, IP_ADDR_LEN, MAX_USER_COUNT, MAX_USER_ONLINE_COUNT, NICKNAME_MAX_LEN,
    SESSION_ID_LEN, USER_INTRO_BUF_LEN, USER_INTRO_MAX_LEN, USERNAME_MAX_LEN,
};

/// `USER_ACTION_MAP` (`user_list.c:100`): the code a session writes into
/// `user_online.current_action` and the label the roster screens show for it.
pub const USER_ACTIONS: [(&str, &str); 18] = [
    ("ARTICLE_FAVOR", "浏览收藏"),
    ("BBS_NET", "站点穿梭"),
    ("CHICKEN", "电子小鸡"),
    ("EDIT_ARTICLE", "修改文章"),
    ("LOGIN", "进入大厅"),
    ("MAIL_LIST", "查收信件"),
    ("MENU", "菜单选择"),
    ("POST_ARTICLE", "撰写文章"),
    ("REPLY_ARTICLE", "回复文章"),
    ("SEND_MAIL", "寄语信鸽"),
    ("TOP10_MENU", "十大热门"),
    ("USER_FRIEND", "我的好友"),
    ("USER_LIST", "查花名册"),
    ("USER_ONLINE", "环顾四周"),
    ("VIEW_ARTICLE", "阅读文章"),
    ("VIEW_FILE", "查看文档"),
    ("VIEW_MAIL", "查看信件"),
    ("WWW", "Web浏览"),
];

/// `trie_dict_get(p_trie_action_dict, ...)`. `None` is an action missing from the dictionary:
/// section names are stored as `current_action` when a user enters a board (v1.15.2,
/// `a0b6199`), and the online list keeps those rows, falling back to the raw action.
pub fn action_title(action: &str) -> Option<&'static str> {
    USER_ACTIONS
        .iter()
        .find(|(name, _)| *name == action)
        .map(|(_, title)| *title)
}

/// `USER_INFO` (`include/user_list.h:43`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UserInfo {
    /// Position in [`Roster::users`]; the C pool's array index.
    pub id: i32,
    pub uid: i32,
    pub username: String,
    pub nickname: String,
    /// `char gender`, read as `toupper(gender) == 'M'` by the profile screens.
    pub gender: char,
    pub gender_pub: bool,
    /// Days of activity — the dead-account test of `check_user` reads it.
    pub life: i32,
    pub exp: i32,
    pub visit_count: i32,
    pub signup_dt: i64,
    pub last_login_dt: i64,
    pub last_logout_dt: i64,
    pub birthday: i64,
    /// `const char *intro`, which points into the pool's introduction buffer.
    pub intro: String,
}

impl UserInfo {
    /// One row of the roster query. `id` is assigned by [`Roster::load`], which knows the
    /// order; the buffers are the `strncpy` bounds of `backend_leafok_user_list.c:81-84`.
    fn from_row(id: i32, row: &UserRow) -> Self {
        Self {
            id,
            uid: row.uid,
            username: trunc_bytes(&row.username, USERNAME_MAX_LEN),
            nickname: trunc_bytes(row.nickname.as_deref().unwrap_or(""), NICKNAME_MAX_LEN),
            gender: row.gender.chars().next().unwrap_or('\0'),
            gender_pub: row.gender_pub,
            life: i32::from(row.life),
            exp: row.exp.unwrap_or(0),
            visit_count: row.visit_count,
            signup_dt: row.signup_dt.unwrap_or(0),
            last_login_dt: row.last_login_dt.unwrap_or(0),
            last_logout_dt: row.last_logout_dt.unwrap_or(0),
            birthday: row.birthday.unwrap_or(0),
            intro: row.introduction.clone().unwrap_or_default(),
        }
    }
}

/// `USER_INFO_INDEX_UID`: the secondary index the `uid` lookups binary-search.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct UidIndex {
    uid: i32,
    id: i32,
}

/// `USER_LIST` (`include/user_list.h:59`).
#[derive(Debug, Clone, Default)]
pub struct Roster {
    pub users: Vec<UserInfo>,
    /// `index_uid`, sorted by `user_info_index_uid_comp`: by `uid`, then by `id`.
    index_uid: Vec<UidIndex>,
}

impl Roster {
    /// `backend_leafok_user_list_load` (`backend_leafok_user_list.c:21-126`) and
    /// `user_list_prepare` (`user_list.c:447-565`) in one pass: the rows the query answered,
    /// with the `uid <= 0` rows compacted out (`user_list.c:470-485`), ordered by
    /// `(strcasecmp(username), uid)` — the sort C added in v1.15.0, where the pool used to trust
    /// the query's `ORDER BY username` alone — and renumbered so `id` is the position again.
    ///
    /// Each intro is capped at `BBS_user_intro_max_len` bytes and packed into the pool's shared
    /// `user_intro_buf`: from the row that no longer fits (`user_list.c:501-509`) the roster
    /// keeps no intro, which is the point of the `intro = ""` continue `backend_leafok_user_list.c:103-107`
    /// changed out of a load-breaking `break`. The port owns each string, so the pack is only an
    /// accounting total; it runs in query order like the C load rather than the sorted order of
    /// the C repack, which changes the outcome solely for the rows within one intro of the
    /// buffer's ceiling.
    ///
    /// The C code only rebuilt `index_uid` when the user count or the last `uid` moved, because
    /// a sort of 100000 entries is not free in a 200-process server; rebuilding it every load
    /// costs microseconds here and cannot go stale, so the port always does — which is also what
    /// C does from v1.15.0 on, without the two `Rebuild index` debug lines the old pass printed.
    pub fn load(rows: &[UserRow]) -> Self {
        // `backend_leafok_user_list.c:72-76`: the query answered with more accounts than the pool holds, and the tail is
        // dropped on the floor.
        if rows.len() > MAX_USER_COUNT {
            tracing::error!("Too many users, exceed limit {MAX_USER_COUNT}");
        }
        let mut users: Vec<UserInfo> = Vec::new();
        let mut intro_total: usize = 0;
        let mut loaded = 0usize;
        for row in rows.iter().take(MAX_USER_COUNT) {
            loaded += 1;
            // `user_list.c:470-473`: a row without a usable `UID` never reaches the pool.
            if row.uid <= 0 {
                continue;
            }
            let mut user = UserInfo::from_row(0, row);
            // `backend_leafok_user_list.c:95-107`: `strnlen(intro, BBS_user_intro_max_len)`, then the shared buffer.
            user.intro = trunc_bytes(&user.intro, USER_INTRO_MAX_LEN);
            if intro_total + user.intro.len() + 1 <= USER_INTRO_BUF_LEN {
                intro_total += user.intro.len() + 1;
            } else {
                tracing::error!(
                    "OOM for user introduction: len={}, i={}",
                    user.intro.len(),
                    users.len()
                );
                user.intro = String::new();
            }
            users.push(user);
        }
        // `user_list.c:489` with `user_info_username_comp` (`user_list.c:407-426`).
        users.sort_by(|a, b| {
            cmp_username_full(&a.username, &b.username).then_with(|| a.uid.cmp(&b.uid))
        });
        for (id, user) in users.iter_mut().enumerate() {
            // `user_list.c:501`: the repack numbers the users in their final order.
            user.id = id as i32;
        }
        let mut index_uid: Vec<UidIndex> = users
            .iter()
            .map(|u| UidIndex {
                uid: u.uid,
                id: u.id,
            })
            .collect();
        index_uid.sort_by(|a, b| a.uid.cmp(&b.uid).then(a.id.cmp(&b.id)));
        // `backend_leafok_user_list.c:116`: the load pass counts what it fetched, before
        // `user_list_prepare` compacts the `uid <= 0` rows out of the published count.
        tracing::debug!("Loaded {loaded} users",);
        Self { users, index_uid }
    }

    pub fn count(&self) -> i32 {
        self.users.len() as i32
    }

    /// `query_user_info` — by pool position, which is what a session remembers.
    pub fn by_id(&self, id: i32) -> Option<&UserInfo> {
        usize::try_from(id).ok().and_then(|i| self.users.get(i))
    }

    /// `query_user_info_by_uid` (`1240`).
    pub fn by_uid(&self, uid: i32) -> Option<&UserInfo> {
        let pos = self.index_uid.binary_search_by_key(&uid, |e| e.uid).ok()?;
        self.by_id(self.index_uid[pos].id)
    }

    /// `query_user_info_by_username` (`1306`): every user whose name starts with `prefix`,
    /// compared case-insensitively over the first `prefix.len()` bytes, because the pool is
    /// ordered by a case-insensitive MySQL collation.
    pub fn by_username_prefix(&self, prefix: &str, max: usize) -> Vec<&UserInfo> {
        if prefix.is_empty() {
            return Vec::new();
        }
        // The pool ascends by name, so `cmp_username(prefix, name)` runs Greater (names
        // before the prefix), Equal (the prefix match), then Less — two partition points
        // delimit the run, which is what the C function's three binary searches find.
        let first = self
            .users
            .partition_point(|u| cmp_username(prefix, &u.username) == Ordering::Greater);
        let len = self.users[first..]
            .partition_point(|u| cmp_username(prefix, &u.username) == Ordering::Equal);
        self.users[first..first + len].iter().take(max).collect()
    }

    /// `get_user_id_list` (`1558`): up to `max` uids from `start_uid` upwards, in index
    /// order, which is how the statistics pass walks the roster.
    pub fn uid_list_from(&self, start_uid: i32, max: usize) -> Vec<i32> {
        let first = self.index_uid.partition_point(|e| e.uid < start_uid);
        self.index_uid[first..]
            .iter()
            .take(max)
            .map(|e| e.uid)
            .collect()
    }

    /// `page_size` rows of the roster, which is `query_user_list` (`1028`) reading a window
    /// of the window's own height. `None` is `page_id` out of range, the C `-3`; the count it
    /// reports anyway is [`Roster::page_count`].
    pub fn page(&self, page_id: i32, page_size: i32) -> Option<&[UserInfo]> {
        page_window(&self.users, page_id, page_size)
    }

    /// `*p_page_count` of `query_user_list` (`1047`), left at the 0 of the parameter refusal
    /// when the C `page_size <= 0` test fails.
    pub fn page_count(&self, page_size: i32) -> i32 {
        if page_size <= 0 {
            return 0;
        }
        (self.users.len() as i32 + page_size - 1) / page_size
    }

    /// The slice of roster rows whose name starts with `prefix`, ASCII case-insensitive.
    fn prefix_range(&self, prefix: &str) -> Option<(usize, usize)> {
        if prefix.is_empty() {
            return None;
        }
        let first = self
            .users
            .partition_point(|u| cmp_username(prefix, &u.username) == Ordering::Greater);
        let len = self.users[first..]
            .partition_point(|u| cmp_username(prefix, &u.username) == Ordering::Equal);
        (len > 0).then_some((first, len))
    }

    /// `query_user_list_by_prefix` (`user_list.c:1246-1382`, v1.16): the binary search finds
    /// the first name with the prefix, then the matching run is paged. `None` is the C `-3`
    /// (or an invalid prefix/page size), the same shape [`Roster::page`] uses for its range
    /// check; [`Roster::page_count_by_prefix`] reports the count.
    pub fn page_by_prefix(
        &self,
        prefix: &str,
        page_id: i32,
        page_size: i32,
    ) -> Option<Vec<UserInfo>> {
        if page_size <= 0 {
            return None;
        }
        let (first, len) = self.prefix_range(prefix)?;
        let page_count = (len as i32 + page_size - 1) / page_size;
        if page_id < 0 || page_id >= page_count {
            return None;
        }
        let start = usize::try_from(page_id)
            .ok()?
            .checked_mul(usize::try_from(page_size).ok()?)?;
        if start >= len {
            return None;
        }
        let end = (start + page_size as usize).min(len);
        Some(self.users[first + start..first + end].to_vec())
    }

    /// `*p_page_count` of `query_user_list_by_prefix` (`user_list.c:1359`, the function at `:1246-1382`, v1.16).
    pub fn page_count_by_prefix(&self, prefix: &str, page_size: i32) -> i32 {
        if page_size <= 0 {
            return 0;
        }
        match self.prefix_range(prefix) {
            Some((_, len)) => (len as i32 + page_size - 1) / page_size,
            None => 0,
        }
    }
}

/// `strncasecmp(name, prefix, strlen(prefix)) == 0` (`user_list.c:1323`, v1.16): the prefix
/// test the online-list filter and the friend prefix query share. A name shorter than the
/// prefix never matches, because `strncasecmp` compares the prefix byte with the name's NUL.
pub(crate) fn username_starts_with(name: &str, prefix: &str) -> bool {
    let name = name.as_bytes();
    let prefix = prefix.as_bytes();
    name.len() >= prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix)
}

/// `strncasecmp(prefix, name, strlen(prefix))`: the roster's ordering key compared against a
/// search term, byte by byte, ASCII case-folded. A name that ends early is smaller, matching
/// the NUL that `strncasecmp` compares.
fn cmp_username(prefix: &str, name: &str) -> Ordering {
    let mut name = name.bytes();
    for byte in prefix.bytes() {
        let found = name.next().unwrap_or(0);
        let order = byte.to_ascii_lowercase().cmp(&found.to_ascii_lowercase());
        if order != Ordering::Equal {
            return order;
        }
    }
    Ordering::Equal
}

/// `strcasecmp(a, b)`, the first key of `user_info_username_comp` (`user_list.c:407`).
fn cmp_username_full(a: &str, b: &str) -> Ordering {
    let mut a = a.bytes();
    let mut b = b.bytes();
    loop {
        let (x, y) = (a.next().unwrap_or(0), b.next().unwrap_or(0));
        let order = x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase());
        if order != Ordering::Equal {
            return order;
        }
        if x == 0 {
            return Ordering::Equal;
        }
    }
}

/// `query_user_list` / `query_user_online_list` paging:
/// `MIN(page_size, count - page_id * page_size)` entries, or none at all when the page id is
/// outside `[0, page_count)`. A non-positive `page_size` is C's `Invalid parameter error`, read
/// as no rows like every other range error here.
fn page_window<T>(items: &[T], page_id: i32, page_size: i32) -> Option<&[T]> {
    let per_page = usize::try_from(page_size).ok()?;
    // The C parameter test is `page_size <= 0` (`user_list.c:1139`), an invalid argument
    // rather than an empty page.
    if per_page == 0 {
        return None;
    }
    let start = usize::try_from(page_id).ok()?.checked_mul(per_page)?;
    if start >= items.len() {
        return None;
    }
    Some(&items[start..(start + per_page).min(items.len())])
}

/// `USER_ONLINE_INFO` (`include/user_list.h:72`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OnlineUser {
    /// Position in [`OnlineList::users`].
    pub id: i32,
    /// `user_online.SID`, which is how the web application and the daemon share the table.
    pub session_id: String,
    pub user: UserInfo,
    pub ip: String,
    pub current_action: String,
    /// `current_action_title`: `Some("")` for a session that has not set an action yet,
    /// `Some(title)` for a known action, and `None` for an action missing from the dictionary
    /// (a board name), which the screens print verbatim.
    pub current_action_title: Option<&'static str>,
    pub login_tm: i64,
    pub last_tm: i64,
}

/// `USER_ONLINE_LIST` (`include/user_list.h:81`).
#[derive(Debug, Clone, Default)]
pub struct OnlineList {
    pub users: Vec<OnlineUser>,
    /// `index_uid`, ordered by `uid` then `id`, so a user's several sessions are adjacent.
    index_uid: Vec<UidIndex>,
    /// Guests are counted but not listed: `user_online` rows with `UID = 0` keep an
    /// unauthenticated connection's heartbeat without appearing in 环顾四周.
    pub user_count: i32,
    pub guest_count: i32,
}

impl OnlineList {
    /// `backend_leafok_user_online_list_load` (`backend_leafok_user_list.c:128-259`) followed by
    /// `user_online_list_prepare` (`user_list.c:567-653`), kept as two stages so the pool limit
    /// lands where C's does: on the *loaded* rows, before a missing user is resolved away. A
    /// row past the limit is skipped, not fatal — the one-shot `Too many online users`
    /// (`backend_leafok_user_list.c:186-192`) replaced the old `break` that also stopped counting
    /// later guests — and the action label is looked up in the prepare stage. Since v1.15.2
    /// (`a0b6199`) an action missing from the dictionary keeps its row with a NULL title rather
    /// than being dropped; only a lookup error would, and the port's `action_title` has none.
    ///
    /// The old deviation is gone with it: C's `user_count` now names exactly the kept rows.
    pub fn load(rows: &[OnlineRow], roster: &Roster) -> Self {
        let mut users: Vec<OnlineUser> = Vec::new();
        let mut guest_count = 0;
        let mut too_many_logged = false;

        for row in rows {
            // `backend_leafok_user_list.c:179-184`: a NULL `UID` reads as the guest's 0.
            let uid = row.uid;
            if uid == 0 {
                guest_count += 1;
                continue;
            }
            if users.len() >= MAX_USER_ONLINE_COUNT {
                if !too_many_logged {
                    tracing::error!("Too many online users, exceed limit {MAX_USER_ONLINE_COUNT}");
                    too_many_logged = true;
                }
                continue;
            }
            let Some(user) = roster.by_uid(uid) else {
                // `backend_leafok_user_list.c:194-197`: the user left the roster since the last pass.
                tracing::error!("query_user_info_by_uid({uid}) error");
                continue;
            };
            let mut user = user.clone();
            // `backend_leafok_user_list.c:200-204`: the entry is zeroed, keeps the roster row's fields, and carries no intro.
            user.id = users.len() as i32;
            user.intro = String::new();
            users.push(OnlineUser {
                id: users.len() as i32,
                session_id: trunc_bytes(&row.sid, SESSION_ID_LEN),
                user,
                ip: trunc_bytes(&row.ip, IP_ADDR_LEN),
                current_action: trunc_bytes(&row.current_action, CURRENT_ACTION_MAX_LEN),
                // `backend_leafok_user_list.c:214`: the title stays NULL until the prepare pass resolves it.
                current_action_title: None,
                login_tm: row.login_tm,
                last_tm: row.last_tm.unwrap_or(0),
            });
        }

        Self::prepare_users(users, guest_count)
    }

    /// `user_online_list_prepare` (`user_list.c:567-653`) on rows the backend already
    /// collected: the title rule (unknown actions keep a NULL title), the renumbering and the
    /// uid index. Shared with the phpBB loader, whose entries are synthesised from worker
    /// records instead of `user_online` rows (`phpbb::userlist`).
    pub(crate) fn prepare_users(users: Vec<OnlineUser>, guest_count: i32) -> Self {
        // `user_list.c:589-653`: the prepare pass — `uid <= 0` compaction (impossible here, the
        // roster only holds positive ids), string re-copies (owned already), the title rule, and
        // the renumbering.
        let mut users: Vec<OnlineUser> = users
            .into_iter()
            .map(|mut u| {
                u.current_action_title = if u.current_action.is_empty() {
                    // `user_list.c:614-617`: a session without an action yet reads as the empty title.
                    Some("")
                } else {
                    // `user_list.c:618-630` (`a0b6199`): a missing dictionary entry keeps the row
                    // with a NULL title instead of dropping the user.
                    action_title(&u.current_action)
                };
                u
            })
            .collect();
        for (id, u) in users.iter_mut().enumerate() {
            // `user_list.c:597-599`: both ids are the position in the compacted list.
            u.id = id as i32;
            u.user.id = id as i32;
        }

        let mut index_uid: Vec<UidIndex> = users
            .iter()
            .map(|u| UidIndex {
                uid: u.user.uid,
                id: u.id,
            })
            .collect();
        index_uid.sort_by(|a, b| a.uid.cmp(&b.uid).then(a.id.cmp(&b.id)));

        // `user_list.c:558`: the prepare pass's `out_cnt` is the published count.
        let user_count = users.len() as i32;
        Self {
            users,
            index_uid,
            user_count,
            guest_count,
        }
    }

    /// `query_user_online_info`.
    pub fn by_id(&self, id: i32) -> Option<&OnlineUser> {
        usize::try_from(id).ok().and_then(|i| self.users.get(i))
    }

    /// `query_user_online_info_by_uid` (`1468`): the sessions of one user, from the table index
    /// `start_id` onward.
    ///
    /// `start_id` is C's lower bound of the binary search (`left = start_id`, `1494` and again
    /// after the run is found at `1518`), a slot in the whole uid-ordered index rather than an
    /// offset into this user's run: a value below the run is pulled up to its first row, and a
    /// value inside the run is where the copy starts, dropping the sessions before it. C's only
    /// caller passes 0 (`user_info_display.c:112`), so the paging is never exercised there.
    pub fn sessions_of(&self, uid: i32, start_id: i32, max: usize) -> Vec<&OnlineUser> {
        let Ok(start) = usize::try_from(start_id) else {
            return Vec::new();
        };
        // A start past the table leaves C comparing `index_uid[left]` outside it (`user_list.c:1859-1863`)
        // before its copy loop gives up; the empty answer is what that loop would have returned.
        let Some(rest) = self.index_uid.get(start..) else {
            return Vec::new();
        };
        let first = rest.partition_point(|e| e.uid < uid);
        rest[first..]
            .iter()
            .take_while(|e| e.uid == uid)
            .take(max)
            .filter_map(|e| self.by_id(e.id))
            .collect()
    }

    /// `query_user_online_list` (`1084`), with the same out-of-range answer as
    /// [`Roster::page`].
    pub fn page(&self, page_id: i32, page_size: i32) -> Option<&[OnlineUser]> {
        page_window(&self.users, page_id, page_size)
    }

    /// `*p_page_count` of `query_user_online_list` (`1103`), with the same refusal.
    pub fn page_count(&self, page_size: i32) -> i32 {
        if page_size <= 0 {
            return 0;
        }
        (self.users.len() as i32 + page_size - 1) / page_size
    }

    /// `query_user_online_list_by_prefix` (`user_list.c:1384-1464`, v1.16): the online table
    /// is not sorted, so the filter walks it twice as C does — once to count matches and once
    /// to copy the requested window. `None` is the C `-3` / invalid argument / no match.
    pub fn page_by_prefix(
        &self,
        prefix: &str,
        page_id: i32,
        page_size: i32,
    ) -> Option<Vec<OnlineUser>> {
        if prefix.is_empty() || page_size <= 0 {
            return None;
        }
        let match_count = self
            .users
            .iter()
            .filter(|u| username_starts_with(&u.user.username, prefix))
            .count() as i32;
        if match_count == 0 {
            return None;
        }
        let page_count = (match_count + page_size - 1) / page_size;
        if page_id < 0 || page_id >= page_count {
            return None;
        }
        let start = page_id as usize * page_size as usize;
        let mut users = Vec::new();
        let mut seen = 0usize;
        for user in &self.users {
            if !username_starts_with(&user.user.username, prefix) {
                continue;
            }
            if seen >= start && users.len() < page_size as usize {
                users.push(user.clone());
            }
            seen += 1;
            if users.len() >= page_size as usize {
                break;
            }
        }
        Some(users)
    }

    /// `*p_page_count` of `query_user_online_list_by_prefix` (`user_list.c:1428`, the function at `:1384-1464`, v1.16).
    pub fn page_count_by_prefix(&self, prefix: &str, page_size: i32) -> i32 {
        if prefix.is_empty() || page_size <= 0 {
            return 0;
        }
        let match_count = self
            .users
            .iter()
            .filter(|u| username_starts_with(&u.user.username, prefix))
            .count() as i32;
        if match_count == 0 {
            0
        } else {
            (match_count + page_size - 1) / page_size
        }
    }

    /// `get_user_online_list_count`.
    pub fn counts(&self) -> (i32, i32) {
        (self.user_count, self.guest_count)
    }
}

/// `USER_STAT` and `USER_STAT_MAP` (`include/user_stat.h`): visible-article counters, held in
/// a table sorted by `uid` rather than in the roster, because the articles are scanned
/// separately from the users.
#[derive(Debug, Clone)]
pub struct UserStatMap {
    stats: Vec<(i32, i32)>,
    /// The highest `uid` the map covers: an article by a newer user is not counted, which is
    /// how the C map avoids inserting into a sorted table while scanning.
    last_uid: i32,
    /// How far [`UserStatMap::update`] has walked [`Board::articles`].
    last_article_index: i32,
}

/// The watermarks must be the `-1` of `user_stat_map_init`, not `0`: a derived default would
/// sit past the guest's uid 0 and past the first article of the arena, and both would go
/// uncounted for the life of the process.
impl Default for UserStatMap {
    fn default() -> Self {
        Self::new()
    }
}

impl UserStatMap {
    /// `user_stat_map_init`.
    pub fn new() -> Self {
        Self {
            stats: Vec::new(),
            last_uid: -1,
            last_article_index: -1,
        }
    }

    /// `user_stat_article_cnt_inc`, which reports whether the user is in the map at all.
    pub fn article_cnt_inc(&mut self, uid: i32, n: i32) -> bool {
        match self.stats.binary_search_by_key(&uid, |e| e.0) {
            Ok(pos) => {
                self.stats[pos].1 += n;
                true
            }
            Err(_) => false,
        }
    }

    /// `user_stat_get` / `get_user_article_cnt`.
    pub fn article_count(&self, uid: i32) -> Option<i32> {
        let pos = self.stats.binary_search_by_key(&uid, |e| e.0).ok()?;
        Some(self.stats[pos].1)
    }

    /// `p_map->last_uid + 1`, the first uid [`UserStatMap::update`] has not covered: what C
    /// hands `get_user_id_list()` (`user_stat.c:47`) so each pass only widens the tail.
    fn next_uid(&self) -> i32 {
        self.last_uid + 1
    }

    /// `user_stat_map_update` (`user_stat.c:33`): widen the table with the users the roster
    /// gained since the last pass, then count the articles the last pass did not see.
    ///
    /// C asks for the ids from `last_uid + 1` up (`user_stat.c:48`), so the table only ever
    /// grows at the tail and the binary searches in [`UserStatMap::article_count`] stay valid;
    /// `articles` is the whole arena, of which only `last_article_index + 1..` is scanned.
    pub fn update(&mut self, roster: &Roster, articles: &[Article]) {
        let new_uids = roster.uid_list_from(self.next_uid(), MAX_USER_COUNT);
        for &uid in &new_uids {
            if self.stats.len() >= MAX_USER_COUNT {
                // `BBS_max_user_count` is a hard ceiling in the C pool; a user past it simply
                // has no counter, and its articles are skipped by the `uid > last_uid` test.
                break;
            }
            debug_assert!(self.stats.last().is_none_or(|(last, _)| uid > *last));
            self.stats.push((uid, 0));
            self.last_uid = uid;
        }

        // `last_article_index` starts at -1, meaning "nothing scanned yet".
        for article in articles
            .iter()
            .skip((self.last_article_index + 1).max(0) as usize)
        {
            if !article.visible {
                continue;
            }
            if article.uid > self.last_uid {
                // `uid=%d of article(aid=%d) is greater than last_uid=%d`
                continue;
            }
            self.article_cnt_inc(article.uid, 1);
        }
        self.last_article_index = if articles.is_empty() {
            -1
        } else {
            i32::try_from(articles.len() - 1).unwrap_or(i32::MAX)
        };
    }

    pub fn covered_users(&self) -> usize {
        self.stats.len()
    }
}

#[cfg(test)]
#[path = "../tests/test_roster.rs"]
mod tests;
