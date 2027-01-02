/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! One client session's user environment.
//!
//! The C daemon keeps this in process globals — `BBS_username`, `BBS_nickname`,
//! `BBS_user_exp`, `BBS_user_tz`, `BBS_priv`, `BBS_current_action`, `BBS_login_tm`,
//! `BBS_last_access_tm`, `hostaddr_client`, `port_client`, `SSH_v2`, `BBS_update_eula` —
//! which is safe only because `net_server.c:359` forks a process per connection. Here each
//! connection task owns one [`Session`], so the same fields are struct members and nothing
//! has to be reset between clients.
//!
//! # Deviations from C
//!
//! * `user_online.SID` is `Telnet_Process_<n>` with a per-connection number instead of
//!   `getpid()` (`backend_leafok_login.c:955`), because one process serves every session. The prefix stays
//!   so the web application's online list keeps recognising the row.
//! * `check_user` pushes the user's timezone into the process with `setenv("TZ", …)` plus
//!   `tzset()` (`backend_leafok_login.c:798-805`). That is a process-wide mutation, so the port records
//!   [`Session::user_tz`] and leaves the environment alone; timestamps keep coming out in
//!   the server's zone.
//! * `BBS_update_eula` was a global set in two places and read in one. It is a field here,
//!   so one session's pending agreement cannot leak into another.

use std::collections::HashMap;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;

use chrono::Local;

use crate::backend::BackendFeature;
use crate::db::SID_PREFIX;
use crate::favorlog::FavorLog;
use crate::friendlog::FriendLog;
use crate::menu::{Action, MenuItem, MenuView, is_permitted};
use crate::paths::{
    CURRENT_ACTION_MAX_LEN, DATA_GOODBYE, NICKNAME_MAX_LEN, USER_TZ_MAX_LEN, USERNAME_MAX_LEN,
    VAR_SECTION_AID_LOC_DIR,
};
use crate::privilege::{P_MAN_S, UserPriv};
use crate::screen::{self, DisplayCtx, PagerHooks};
use crate::section_favor::SectionFavor;
use crate::state::AppState;
use crate::term::Terminal;
use crate::term::key::KEY_NULL;
use crate::viewlog::ViewLog;

use crate::phpbb;

/// `BBS_current_action_refresh_interval` (`bbs.c:82`): how long an unchanged action may go
/// without another `UPDATE user_online`.
pub const CURRENT_ACTION_REFRESH_INTERVAL: i64 = 60;

/// `BBS_mail_check_interval` (`bbs.c:86`): how often the shared unread map is consulted, however
/// often a screen asks for a heartbeat.
pub const MAIL_CHECK_INTERVAL: i64 = 60;
/// `BBS_mail_notify_none`/`_mail`/`_reply` (`include/bbs.h:141-146`), the flags
/// [`crate::screen::show_top`] blinks over.
pub const MAIL_NOTIFY_NONE: u32 = 0;
pub const MAIL_NOTIFY_MAIL: u32 = 1 << 0;
pub const MAIL_NOTIFY_REPLY: u32 = 1 << 1;

/// The session's `user_online.SID`, in the width the column allows.
pub fn sid_for(id: u64) -> String {
    format!("{SID_PREFIX}{id}")
}

/// Wall-clock seconds, the unit every timestamp in the original is kept in.
pub fn now() -> i64 {
    Local::now().timestamp()
}

/// `strncpy(dst, src, sizeof(dst) - 1)` onto a `String`. C kept the raw bytes even when the
/// copy ended mid-character; the port drops the incomplete one.
pub fn clamp_bytes(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}

/// Everything one connection knows about who is typing.
pub struct Session {
    pub state: Arc<AppState>,
    /// The `BBS_*` snapshot this session prints from, refreshed at [`Session::refresh_config`].
    pub config: Arc<crate::config::Config>,
    /// The directory `data/`, `var/` and `conf/` hang off, as in `main.c:274-287`.
    pub root: PathBuf,
    pub sid: String,
    pub hostaddr: String,
    pub port: u16,
    /// `SSH_v2`, which the transport sets when the connection is accepted.
    pub is_ssh: bool,

    pub uid: i32,
    pub username: String,
    pub nickname: String,
    pub exp: i32,
    pub user_tz: String,
    pub privs: UserPriv,

    /// Set by the login path when the agreement was updated after this account last signed
    /// in; the session then runs the agreement exchange and ends.
    pub update_eula: bool,
    /// `BBS_register_pending` (`user_register.c:78`): the SSH username `new` asked for the
    /// registration form; the transport accepted any password.
    pub register_pending: bool,
    /// `temp_passwd_pending` (`backend_leafok_login.c:47`): the account signed in with its temporary
    /// password and must choose a new one before the session starts.
    pub temp_password_pending: bool,
    pub temp_password_username: String,
    pub temp_password_old: String,

    pub login_tm: i64,
    pub last_access_tm: i64,
    /// `BBS_visit_count` (`bbs.c:75`, v1.16): the ordinal of this visit shown under Top10,
    /// `user_pubinfo.visit_count + 1` as loaded at login; 0 for guests and phpBB accounts.
    pub visit_count: i32,
    /// `BBS_prev_login_tm` (`bbs.c:76`): `user_pubinfo.last_login_dt` before this login.
    pub prev_login_tm: i64,
    /// `BBS_prev_login_ip` (`bbs.c:77`): the address of the previous login row.
    pub prev_login_ip: String,
    pub current_action: String,
    pub current_action_tm: i64,

    /// `BBS_article_view_log` (`article_view_log.c:21`): what this reader has seen, loaded
    /// after login and flushed when the menu ends.
    /// The `backend_phpbb_login.c:31-34` module statics, per session: the C child forked
    /// them clean, this field is what a phpBB session owns instead. Unused on leafok.
    pub phpbb_online: crate::phpbb::login::PhpbbOnline,
    pub view_log: ViewLog,
    /// `BBS_article_favor` (`article_favor.c:21`): the same shape for the starred threads.
    pub favor: FavorLog,
    /// `BBS_section_favor` (`section_favor.c:19`, v1.16.1): the saved favorite boards plus
    /// this session's toggles, loaded between the article favorite and friend logs and
    /// flushed in the same order at logout.
    pub section_favor: SectionFavor,
    /// `BBS_user_friend` (`user_friend.c:21`): the saved friend uids plus this session's
    /// toggles, loaded with the three logs above and flushed with them at logout.
    pub friend: FriendLog,
    /// `section_aid_locations` (`section_list_display.c:51`): where this reader was last left
    /// in each board, keyed by `sid` instead of by the board's slot in the shared-memory pool.
    /// Loaded before the two tables above and written just after the goodbye file.
    pub aid_locations: HashMap<i16, i32>,
    /// `editor_clip` (`editor.c:1022-1023`): the block the last `ESC C` copied, pasted back by
    /// `ESC V`. C's is process state because a session was a process; here it is the session's,
    /// so it crosses editor calls exactly as C's crosses `editor_display` calls.
    pub editor_clip: Vec<u8>,
    /// The `static int display_nickname` of `section_list_display`, which is why the `n` key
    /// outlives the board it was pressed in.
    pub display_nickname: bool,
    /// The `static int display_sname` of `article_favor_display`, the other `n` key of the same
    /// shape: the starred-thread list keeps its column choice across openings.
    pub display_sname: bool,

    /// The pager's `show_help` static, which nested pagers shared.
    help_enabled: bool,
    /// `display_file_top_line` (`screen.c:1082`): the line the file pager resumes at after the
    /// `Ctrl-A` link page, kept across the link page's own paging.
    file_top_line: i64,

    /// `BBS_mail_notify_flags` (`bbs.c:84`): what the last [`Session::mail_notify_sync`] found,
    /// which is what [`crate::screen::show_top`] blinks.
    pub mail_notify_flags: u32,
    /// `BBS_mail_check_tm` (`bbs.c:85`): when the map was last consulted.
    pub mail_check_tm: i64,
    /// The `BBS_mail_seen_*_mid` trio (`bbs.c:87-89`): where this reader stood when the session
    /// started, advanced by [`Session::mail_notify_sync`] as the boxes are opened.
    pub mail_seen_private_mid: i32,
    pub mail_seen_reply_mid: i32,
    pub mail_seen_sysop_mid: i32,
}

impl Session {
    /// A session that has not authenticated yet, holding the zeroed globals a forked child
    /// would have started from.
    pub fn new(
        state: Arc<AppState>,
        root: impl Into<PathBuf>,
        sid: String,
        hostaddr: String,
        port: u16,
        is_ssh: bool,
    ) -> Self {
        let config = state.config();
        Self {
            state,
            config,
            root: root.into(),
            sid,
            hostaddr,
            port,
            is_ssh,
            uid: 0,
            editor_clip: Vec::new(),
            username: String::new(),
            nickname: String::new(),
            exp: 0,
            user_tz: String::new(),
            privs: UserPriv::default(),
            update_eula: false,
            register_pending: false,
            temp_password_pending: false,
            temp_password_username: String::new(),
            temp_password_old: String::new(),
            login_tm: 0,
            last_access_tm: now(),
            visit_count: 0,
            prev_login_tm: 0,
            prev_login_ip: String::new(),
            current_action: String::new(),
            current_action_tm: 0,
            phpbb_online: crate::phpbb::login::PhpbbOnline::default(),
            view_log: ViewLog::anonymous(),
            favor: FavorLog::anonymous(),
            section_favor: SectionFavor::anonymous(),
            friend: FriendLog::anonymous(),
            aid_locations: HashMap::new(),
            display_nickname: false,
            display_sname: false,
            help_enabled: true,
            file_top_line: 0,
            mail_notify_flags: MAIL_NOTIFY_NONE,
            mail_check_tm: 0,
            mail_seen_private_mid: 0,
            mail_seen_reply_mid: 0,
            mail_seen_sysop_mid: 0,
        }
    }

    /// `RELOADCONF` reaching this session: the next menu draw shows the reloaded site name and
    /// limits. C read the same globals out of the (write-protected) segment the parent updated.
    pub fn refresh_config(&mut self) {
        self.config = self.state.config();
    }

    /// `BBS_priv.uid == 0` with no name attached, which is what the pre-login screens and
    /// the anonymous count on the welcome page key off (`bbs_main.c:74-77`).
    pub fn is_anonymous(&self) -> bool {
        self.uid == 0 && self.username.is_empty()
    }

    pub fn is_guest(&self) -> bool {
        self.username == "guest"
    }

    /// The SSH-only staff rule (`backend_leafok_login.c:738-750`): at or above [`P_MAN_S`], telnet is refused.
    pub fn is_staff(&self) -> bool {
        self.privs.checklevel2(P_MAN_S)
    }

    /// The username, nickname, experience and timezone `check_user` copies out of the row
    /// (`backend_leafok_login.c:848-862`), each clamped to its column width.
    pub fn set_identity(&mut self, username: &str, nickname: &str, exp: i32, user_tz: &str) {
        self.username = clamp_bytes(username, USERNAME_MAX_LEN);
        self.nickname = clamp_bytes(nickname, NICKNAME_MAX_LEN);
        self.exp = exp;
        self.user_tz = clamp_bytes(user_tz, USER_TZ_MAX_LEN);
    }

    /// `user_online_add` (`backend_leafok_login.c:935-964`): the visit row, then this session's online row
    /// replacing whatever an earlier connection of the same id left behind.
    pub async fn online_add(&mut self) -> Result<(), sqlx::Error> {
        self.state.db.visit_log(&self.hostaddr).await?;
        self.online_delete().await?;
        self.state
            .db
            .online_login(&self.sid, self.privs.uid, &self.hostaddr)
            .await
    }

    /// `user_online_del` (`backend_leafok_login.c:966-980`).
    pub async fn online_delete(&mut self) -> Result<(), sqlx::Error> {
        self.state.db.online_delete(&self.sid).await
    }

    /// `user_online_exp` (`backend_leafok_login.c:982-1001`), the time-online allowance paid at logout.
    pub async fn online_exp(&mut self) -> Result<(), sqlx::Error> {
        self.state.db.online_logout(self.privs.uid).await
    }

    /// `user_online_update` (`backend_leafok_login.c:1003-1097`, `user_online_update_db`/`backend_leafok_user_online_update`) behind
    /// `bbs_backend_user_online_update` (`backend_session.c`), which routes phpBB daemons to
    /// `backend_phpbb_user_online_update` (`backend_phpbb_login.c:589-665`). `None` is C's `NULL`: keep the current action and
    /// only refresh the heartbeat. The return is C's `1` for "the row changed".
    ///
    /// The second reason to wake up arrived with the mail boxes: every minute the heartbeat also
    /// consults the unread map, so a reader who stays on one screen still gets the `[有新的信件]`
    /// blink. C's `-3`, which is [`Session::mail_notify_sync`] refusing to read a shared segment it
    /// could not lock, has no counterpart here.
    pub async fn online_update(&mut self, action: Option<&str>) -> Result<bool, String> {
        if let Some(client) = self.state.phpbb.clone() {
            // The phpBB heartbeat carries the forum marker and session id instead of the
            // mail notify: no mail stage exists in `backend_phpbb_user_online_update`.
            return match phpbb::login::user_online_update(&client, self, action).await {
                -1 => Err("user_online_update() failed".to_string()),
                ret => Ok(ret > 0),
            };
        }

        let now = now();
        let unchanged = action.is_none() || action == Some(self.current_action.as_str());
        let action_due =
            !(unchanged && now - self.current_action_tm < CURRENT_ACTION_REFRESH_INTERVAL);
        let mail_due = now - self.mail_check_tm >= MAIL_CHECK_INTERVAL;

        if !action_due && !mail_due {
            return Ok(false);
        }

        if action_due {
            if let Some(action) = action {
                self.current_action = clamp_bytes(action, CURRENT_ACTION_MAX_LEN);
            }
            self.current_action_tm = now;
        }

        let mut changed = false;
        if mail_due {
            self.mail_check_tm = now;
            self.mail_notify_sync(false, false);
            changed = true;
        }

        if action_due {
            self.state
                .db
                .online_action(&self.sid, &self.current_action)
                .await
                .map_err(|e| e.to_string())?;
            changed = true;
        }

        Ok(changed)
    }

    /// `user_mail_notify_sync` (`login.c:22`): compare the shared map against this session's
    /// watermarks, take the ones the reader has just been shown, and set the blink flags.
    ///
    /// C reads the pool under a seqlock, retries three times and caches the uid's slot index;
    /// [`crate::mail_unread`] explains why one `Arc` clone is the same stable read. The `BBS_priv.uid
    /// <= 0` case is C's zeroed maxima, which the map lookup of uid 0 answers the same way.
    pub fn mail_notify_sync(&mut self, ack_mail: bool, ack_reply: bool) {
        let mids = self
            .state
            .unread()
            .get(self.privs.uid)
            .unwrap_or([0; crate::mail_unread::MID_KINDS]);

        if ack_mail {
            self.mail_seen_private_mid = self
                .mail_seen_private_mid
                .max(mids[crate::mail_unread::KIND_PRIVATE]);
            self.mail_seen_sysop_mid = self
                .mail_seen_sysop_mid
                .max(mids[crate::mail_unread::KIND_SYSOP]);
        }
        if ack_reply {
            self.mail_seen_reply_mid = self
                .mail_seen_reply_mid
                .max(mids[crate::mail_unread::KIND_REPLY]);
        }

        let mut flags = MAIL_NOTIFY_NONE;
        if mids[crate::mail_unread::KIND_PRIVATE] > self.mail_seen_private_mid
            || mids[crate::mail_unread::KIND_SYSOP] > self.mail_seen_sysop_mid
        {
            flags |= MAIL_NOTIFY_MAIL;
        }
        if mids[crate::mail_unread::KIND_REPLY] > self.mail_seen_reply_mid {
            flags |= MAIL_NOTIFY_REPLY;
        }
        self.mail_notify_flags = flags;
    }

    /// `user_mail_watermark_load` (`backend_leafok_login.c:374-435`): where this reader stood, taken from the
    /// table rather than from the shared map, so a letter that arrived while nobody was looking
    /// still blinks. C resets the six mail statics first, which is what a fresh session already
    /// holds; the slot-index cache has no counterpart.
    pub async fn mail_watermark_load(&mut self) -> Result<(), sqlx::Error> {
        self.mail_notify_flags = MAIL_NOTIFY_NONE;
        self.mail_check_tm = 0;
        self.mail_seen_private_mid = 0;
        self.mail_seen_reply_mid = 0;
        self.mail_seen_sysop_mid = 0;

        for row in self.state.db.mail_watermarks(self.privs.uid).await? {
            // Only a newest letter that is already read, or deleted, counts as seen.
            if row.is_new && !row.deleted {
                continue;
            }
            match crate::mail_unread::type_index(&row.kind) {
                Some(crate::mail_unread::KIND_PRIVATE) => {
                    self.mail_seen_private_mid = self.mail_seen_private_mid.max(row.mid)
                }
                Some(crate::mail_unread::KIND_REPLY) => {
                    self.mail_seen_reply_mid = self.mail_seen_reply_mid.max(row.mid)
                }
                Some(crate::mail_unread::KIND_SYSOP) => {
                    self.mail_seen_sysop_mid = self.mail_seen_sysop_mid.max(row.mid)
                }
                Some(_) | None => {}
            }
        }

        Ok(())
    }

    /// `user_online_update(NULL)` and a fresh last-access time, which is what the pager
    /// calls on every key it accepts.
    pub async fn record_activity(&mut self) {
        let _ = self.online_update(None).await;
        self.last_access_tm = now();
    }

    /// `display_file` (`screen.c:1077-1127`) of a file under the server root. A read failure
    /// is logged and answered with `KEY_NULL`, the value C returns for it.
    ///
    /// The future is boxed: the pager calls back into [`PagerHooks::show_help`], which
    /// displays a file, so the recursive type cannot be sized.
    pub fn display_file<'a>(
        &'a mut self,
        term: &'a mut Terminal,
        filename: &'a str,
        eof_exit: i32,
    ) -> Pin<Box<dyn Future<Output = u32> + Send + 'a>> {
        Box::pin(async move {
            if let Err(e) = self.online_update(Some("VIEW_FILE")).await {
                tracing::error!("user_online_update(VIEW_FILE) error: {e}");
            }

            // A variable-width client measures by Unicode East Asian width, so it gets the
            // ".eaw" sibling when one was installed (`c94eedb`); the base file stays the one cut
            // with the widest measure.
            let mut name = filename.to_string();
            let mut width = crate::text::WidthMode::Fixed;
            if !term.fixed_width() {
                let variant = format!("{filename}{}", crate::paths::FILE_VARIANT_SUFFIX);
                if self.root.join(&variant).exists() {
                    name = variant;
                    width = term.width_mode();
                }
            }
            let path = self.root.join(&name);
            let data = match tokio::fs::read(&path).await {
                Ok(data) => data,
                Err(e) => {
                    tracing::error!("display_file({name}) error: {e}");
                    return KEY_NULL;
                }
            };

            screen::display_file(term, self, &data, eof_exit, width).await
        })
    }

    /// `snprintf(filename, sizeof(filename), "%s/%d", VAR_SECTION_AID_LOC_DIR, uid)`
    /// (`section_list_display.c:3901`, `1783`): one file per account, guests (uid 0) included.
    fn aid_locations_path(&self) -> PathBuf {
        self.root
            .join(VAR_SECTION_AID_LOC_DIR())
            .join(self.privs.uid.to_string())
    }

    /// `section_aid_locations_load` (`1755`). A missing file is C's `return 0`, and a board
    /// that is no longer in the pool is skipped rather than imported.
    fn load_aid_locations(&mut self) {
        let path = self.aid_locations_path();

        let pairs = match crate::browse::aid_locations_read(&path) {
            Ok(pairs) => pairs,
            Err(e) => {
                tracing::error!("fopen({}, rb) error: {e}", path.display());
                return;
            }
        };

        let board = self.state.board();
        for (sid, aid) in pairs {
            let Ok(sid) = i16::try_from(sid) else {
                continue; // a board number the pool cannot hold never existed here
            };
            if board.section(sid).is_some() {
                self.aid_locations.insert(sid, aid);
            }
        }
    }

    /// `section_aid_locations_save` (`1714`): one `sid`/`aid` pair per board of the pool, in
    /// pool order, with `0` for the boards this session never opened.
    fn save_aid_locations(&self) {
        let path = self.aid_locations_path();

        let pairs: Vec<(i16, i32)> = {
            let board = self.state.board();
            board
                .sections
                .iter()
                .map(|section| {
                    (
                        section.sid,
                        self.aid_locations.get(&section.sid).copied().unwrap_or(0),
                    )
                })
                .collect()
        };

        if let Err(e) = crate::browse::aid_locations_write(&path, &pairs) {
            tracing::error!("fopen({}, wb) error: {e}", path.display());
        }
    }

    /// `bbs_main.c:447-456`: the board reading positions come first because they are what the
    /// first board list of the session opens at, then the four per-user tables the reading,
    /// starring, section favorite and friend screens key off. C's `article_view_log_load` /
    /// `article_favor_load` / `section_favor_load_db` failures only aborted the child at the
    /// `goto cleanup`, so here a database that is briefly unreachable costs the reader's `n`
    /// marks, `@` stars and favorite boards for this session, not the session itself — a
    /// deliberate leafok deviation. The phpBB branch keeps C's answer: a worker that cannot
    /// load the logs ends the connection (`backend_phpbb_login.c:402-489`).
    pub async fn load_user_logs(&mut self) -> bool {
        self.load_aid_locations();

        if let Some(client) = self.state.phpbb.clone() {
            return phpbb::login::session_load(&client, self).await;
        }

        let db = &self.state.db;

        self.view_log = match ViewLog::load(db, self.uid).await {
            Ok(view_log) => view_log,
            Err(e) => {
                tracing::error!("Query view_article_log error: {e}");
                ViewLog::anonymous()
            }
        };

        self.favor = match FavorLog::load(db, self.uid).await {
            Ok(favor) => favor,
            Err(e) => {
                tracing::error!("Query article_favorite error: {e}");
                FavorLog::anonymous()
            }
        };

        self.section_favor = match SectionFavor::load(db, self.uid).await {
            Ok(section_favor) => section_favor,
            Err(e) => {
                tracing::error!("Query section_favorite error: {e}");
                SectionFavor::anonymous()
            }
        };

        self.friend = match FriendLog::load(db, self.uid).await {
            Ok(friend) => friend,
            Err(e) => {
                tracing::error!("Query friend_list error: {e}");
                FriendLog::anonymous()
            }
        };
        true
    }

    /// `bbs_main.c:472-482` and `bbs_backend_session_save`: the leafok save
    /// (`backend_leafok_login.c:1268-1310`, v1.16.1) pays the online allowance and flushes
    /// the view, article favorite, section favorite and friend logs; the phpBB save
    /// (`backend_phpbb_login.c:491-501`) only flushes the original three through the worker
    /// and logs each failure itself. Either way the board positions run before the goodbye
    /// file, and from v1.15.0 on none of them can swallow it — the old `bbs_logout_db`
    /// skipped `GOODBYE` and the logout line when `user_online_exp` failed, and C dropped that
    /// function into the backend session save. Reached only from the session loop, as in C —
    /// a login that never got past the prompt skips the whole block.
    pub async fn logout(&mut self, term: &mut Terminal) {
        if let Some(client) = self.state.phpbb.clone() {
            phpbb::login::session_save(&client, self).await;
        } else {
            if let Err(e) = self.online_exp().await {
                tracing::error!("user_online_exp() error: {e}");
            }

            // `backend_leafok_login.c:1284-1306`: the reads, stars, favorite boards and
            // friends this session accumulated.
            if let Err(e) = self.view_log.save_inc(&self.state.db).await {
                tracing::error!("article_view_log_save_inc() error: {e}");
            }

            if let Err(e) = self.favor.save_inc(&self.state.db).await {
                tracing::error!("article_favor_save_inc() error: {e}");
            }

            if let Err(e) = self.section_favor.save_inc(&self.state.db).await {
                tracing::error!("section_favor_save_inc() error: {e}");
            }

            if let Err(e) = self.friend.save_inc(&self.state.db).await {
                tracing::error!("user_friend_save_inc() error: {e}");
            }
        }

        // `bbs_main.c:476-479`: the board reading positions moved behind the three tables.
        self.save_aid_locations();

        // `bbs_main.c:481-483`: the goodbye file is the last thing the session prints, whatever
        // the saves above did.
        self.display_file(term, DATA_GOODBYE(), 1).await;

        tracing::info!(
            "User [{}] (uid={}) logout, idle for {} seconds since last input",
            self.username,
            self.privs.uid,
            now() - self.last_access_tm
        );
    }

    /// `bbs_backend_session_cleanup` at the `cleanup:` label, which every session end runs:
    /// `backend_leafok_login.c:1312-1337` drops the online row, `backend_phpbb_login.c:497-519`
    /// deletes the phpBB online row through the worker and zeroes the session's online state.
    /// C also releases its shared client there; the port keeps that in the process-wide state.
    pub async fn cleanup(&mut self) {
        if let Some(client) = self.state.phpbb.clone() {
            phpbb::login::session_cleanup(&client, self).await;
            return;
        }
        if let Err(e) = self.online_delete().await {
            tracing::error!("user_online_del() error: {e}");
        }
    }

    /// The line `bbs_main.c:439-440` writes for every accepted session.
    pub fn log_login(&self) {
        tracing::info!(
            "User [{}] (uid={}) login from {}:{}",
            self.username,
            self.privs.uid,
            self.hostaddr,
            self.port
        );
    }
}

impl MenuView for Session {
    fn permits(&self, item: &MenuItem) -> bool {
        // `checkpriv(&BBS_priv, 0, priv)`: a menu item is tested against the global word,
        // never against a per-board entry.
        is_permitted(self.privs.g_priv, self.privs.level, item)
    }

    fn filter_allows(&self, filter: Action, item: &MenuItem) -> bool {
        match filter {
            // `favor_section_filter` (`menu_proc.c:252-262`, v1.16.1), where the item's
            // "priv" field carries the board number to look up in the section favorite
            // list. The backend feature test (`:256`) hides the whole favourites menu when
            // the store does not back it; phpbb keeps FAVOR, so only a hypothetical backend
            // lacks it.
            Action::FavorSectionFilter => {
                self.state.feature_available(BackendFeature::Favor)
                    && self.section_favor.is_favor(item.priv_mask)
                    && self.privs.checklevel2(item.level)
            }
            // The parser rejects a `use_filter` menu whose name is not a known action, and
            // the shipped `menu_merged.conf` has only the favourites menu, so today this
            // arm cannot be reached.
            _ => self.permits(item),
        }
    }

    fn bbs_name(&self) -> &str {
        &self.config.bbs_name
    }

    fn mail_notify(&self) -> u32 {
        self.mail_notify_flags
    }
}

impl PagerHooks for Session {
    async fn on_activity(&mut self) {
        Session::record_activity(self).await;
    }

    /// `display_file_key_handler` (`screen.c:1084-1110`), the help row of a file pager. A
    /// feature with its own footer replaces this by wrapping the session in its own hooks.
    async fn key_handler(&mut self, ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
        if screen::file_key_handler(*ch, ctx) {
            self.file_top_line = if ctx.line_top > 0 {
                ctx.line_top - 1
            } else {
                0
            };
            return 1;
        }
        0
    }

    fn help_enabled(&mut self) -> bool {
        self.help_enabled
    }

    fn set_help_enabled(&mut self, enabled: bool) {
        self.help_enabled = enabled;
    }

    async fn show_help(&mut self, term: &mut Terminal, help_filename: &str) -> u32 {
        self.display_file(term, help_filename, 1).await
    }

    async fn link_page(
        &mut self,
        term: &mut Terminal,
        meta: &crate::text_meta::TextMeta,
    ) -> Option<i64> {
        crate::link_page::show(term, self, meta).await;
        Some(self.file_top_line)
    }
}

/// A session wired to an unreachable database, for the tests that only touch the parts of
/// a session that are pure state. Nothing here issues a query.
#[cfg(test)]
pub(crate) fn offline_session() -> Session {
    let db = crate::config::DbConfig {
        host: String::new(),
        username: String::new(),
        password: String::new(),
        database: String::new(),
        timezone: String::new(),
        use_tls: false,
    };
    let config = crate::config::Config {
        bbs_id: String::new(),
        bbs_name: "www.bbs.test".to_string(),
        bbs_server: String::new(),
        bbs_address: String::new(),
        telnet_port: 2323,
        ssh_port: 2222,
        ws_port: 0,
        editor_scroll_region: false,
        news_server: String::new(),
        news_port: 119,
        innd_port: 7777,
        innd_uid: 2333,
        innd_interval: 60,
        innd_out_mode: 0,
        innd_timeout: 8,
        innd_peer_idle: 60,
        innd_max_article: 65536,
        max_client: 1,
        max_client_per_ip: 1,
        start_dt: String::new(),
        sys_id: 0,
        backend: crate::config::Backend::Leafok,
        phpbb_worker: String::new(),
        phpbb_root: String::new(),
        phpbb_daemon: String::new(),
        phpbb_batch_limit: 1000,
        phpbb_worker_count: 4,
        section_list_load_interval: 1,
        db: db.clone(),
    };
    let state = AppState::new(config, crate::db::Db::detached(&db));

    Session::new(
        Arc::new(state),
        "/srv/lbbs",
        sid_for(7),
        "202.38.64.1".to_string(),
        2323,
        false,
    )
}

#[cfg(test)]
#[path = "../tests/test_session.rs"]
mod tests;
