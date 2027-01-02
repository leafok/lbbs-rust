/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2026-2027 Ling YE <leaflet@leafok.com> */
//! phpBB account login, per-session online state and the log plumbing around them.
//!
//! Mirrors `utils/phpbb/backend_phpbb_login.c`. C keeps its online row state in
//! process globals because every session runs in a dedicated fork; the port moves the
//! four statics (`phpbb_ssh_authenticated`, `phpbb_online_session_id`,
//! `phpbb_online_forum_id`, `phpbb_online_start_tm`) into a [`PhpbbOnline`] the session
//! owns. C's per-log `save_inc` function pointers become the explicit
//! [`view_log_save_inc`], [`favorite_save_inc`] and [`friend_save_inc`] calls the
//! dispatch layer makes on this backend.

use crate::favorlog::{FavorLog, MAX_FAVOR_AID_BASE_CNT};
use crate::friendlog::{FriendLog, MAX_FRIEND_UID_BASE_CNT};
use crate::login::{LOGIN_RETRY_TIMES, say};
use crate::paths::{CURRENT_ACTION_MAX_LEN, MAX_USER_IDLE_TIME};
use crate::phpbb::client::{BackendUser, PhpbbClient};
use crate::privilege::{P_ADMIN_M, P_MAN_S, S_ALL, S_GETEXP, S_LIST, S_MAN_S, S_POST, UserPriv};
use crate::screen::{self, Echo, clearscr, press_any_key, press_any_key_ex};
use crate::section_favor::SectionFavor;
use crate::session::{CURRENT_ACTION_REFRESH_INTERVAL, Session, clamp_bytes, now};
use crate::term::Terminal;
use crate::viewlog::ViewLog;

/// `phpbb_online_session_id[33]` (`backend_phpbb_login.c:32`), and the `session_id[33]` scratch in
/// `backend_phpbb_user_online_update` — a 32-character id plus terminator.
const SESSION_ID_BYTES: usize = 32;
/// `sizeof(username)` in `backend_phpbb_login` (`183`).
const USERNAME_INPUT_BYTES: usize = 64;
/// `sizeof(password)` in `backend_phpbb_login` (`184`).
const PASSWORD_INPUT_BYTES: usize = 128;
/// The `press_any_key_ex` deadline on the ssh hand-off (`200`).
const SSH_WELCOME_SECONDS: u64 = 60;

/// The module-static online row state (`backend_phpbb_login.c:31-34`). A fresh session starts exactly like
/// the zeroed globals of a freshly forked C child.
#[derive(Debug, Default)]
pub struct PhpbbOnline {
    /// `phpbb_ssh_authenticated`: set by [`ssh_auth`], consumed by the terminal login,
    /// which runs after the transport-level authentication on the same child state.
    ssh_authenticated: bool,
    /// `phpbb_online_session_id`.
    online_session_id: String,
    /// `phpbb_online_forum_id`.
    online_forum_id: i32,
    /// `phpbb_online_start_tm`.
    online_start_tm: i64,
}

impl PhpbbOnline {
    /// `login_phpbb_online_reset` (`backend_phpbb_login.c:36-41`).
    fn reset(&mut self) {
        self.online_session_id = String::new();
        self.online_forum_id = 0;
        self.online_start_tm = now();
    }
}

/// `login_phpbb_board_cb` (`backend_phpbb_login.c:91-117`): the per-board privilege bits. C ignores the
/// `setpriv` return value, and its `short` sid parameter truncates the board id, so the
/// port passes `board_id as i16` to mirror the conversion.
fn apply_board_priv(privs: &mut UserPriv, board: &crate::phpbb::client::BackendBoard) {
    let mut priv_bits = 0;
    if board.can_read != 0 {
        priv_bits |= S_LIST | S_GETEXP;
    }
    if board.can_post != 0 || board.can_reply != 0 {
        priv_bits |= S_POST;
    }
    if board.can_moderate != 0 {
        priv_bits |= S_MAN_S | S_POST;
        privs.level |= P_MAN_S;
    }
    let _ = privs.setpriv(board.board_id as i16, priv_bits);
}

/// `load_priv_phpbb` (`backend_phpbb_login.c:120-137`): the zeroed baseline plus the board walk.
async fn load_priv(client: &PhpbbClient, uid: i32, session: &mut Session) -> Result<(), String> {
    // [`UserPriv::new`] is the C baseline: uid, `P_GUEST`/`P_USER` and `S_DEFAULT`.
    let mut privs = UserPriv::new(uid);
    match client.boards(uid, &session.hostaddr).await {
        Ok(boards) => {
            for board in &boards {
                apply_board_priv(&mut privs, board);
            }
        }
        Err(err) => {
            tracing::error!("phpBB boards(uid={uid}) error: {err}");
            session.privs = privs;
            return Err(err);
        }
    }
    session.privs = privs;
    Ok(())
}

/// `login_phpbb_guest` (`backend_phpbb_login.c:139-152`).
async fn login_guest(client: &PhpbbClient, session: &mut Session) -> Result<(), String> {
    session.uid = 0;
    session.set_identity("guest", "Guest", 0, "");
    // `login_phpbb_guest` (`backend_phpbb_login.c:141-154`, v1.16).
    session.visit_count = 0;
    session.prev_login_tm = 0;
    session.prev_login_ip.clear();
    load_priv(client, 0, session).await
}

/// `login_phpbb_user` (`backend_phpbb_login.c:154-173`): the row's username for both name fields, experience
/// pinned to zero, and the admin uplift only when the privilege load succeeded.
async fn login_user(
    client: &PhpbbClient,
    session: &mut Session,
    user: &BackendUser,
) -> Result<(), String> {
    session.uid = user.uid;
    // `login_copy_utf8` (`:43-86`) is a UTF-8-boundary clamp, which is what
    // [`set_identity`]'s `clamp_bytes` does for the same column widths.
    session.set_identity(&user.username, &user.username, 0, &user.timezone);
    // `login_phpbb_user` (`backend_phpbb_login.c:156-175`, v1.16).
    session.visit_count = 0;
    session.prev_login_tm = 0;
    session.prev_login_ip.clear();
    load_priv(client, user.uid, session).await?;
    if user.is_admin != 0 {
        session.privs.level |= P_ADMIN_M;
        session.privs.g_priv |= S_ALL;
    }
    Ok(())
}

/// `backend_phpbb_login` (`backend_phpbb_login.c:175-283`): the terminal account loop against the phpBB
/// worker. `true` is C's `0`.
pub async fn login(term: &mut Terminal, session: &mut Session, client: &PhpbbClient) -> bool {
    if session.is_ssh && session.register_pending {
        session.register_pending = false;
        clearscr(term);
        say(
            term,
            "当前站点使用 phpBB 帐号，请先在 Web 端注册或登录。\r\n",
        )
        .await;
        press_any_key(term).await;
        return false;
    }

    if session.is_ssh && session.phpbb_online.ssh_authenticated {
        session.phpbb_online.ssh_authenticated = false;
        let msg = format!(
            "\x1b[1m{} 欢迎使用ssh方式访问 \x1b[1;33m按任意键继续...\x1b[m",
            session.username
        );
        press_any_key_ex(term, &msg, SSH_WELCOME_SECONDS).await;
        return true;
    }

    let mut ret = false;
    for _ in 0..LOGIN_RETRY_TIMES {
        term.clrtoeol();
        say(
            term,
            "\x1b[1;33m请输入帐号\x1b[m(试用请输入`\x1b[1;36mguest\x1b[m'): ",
        )
        .await;
        let Some(line) =
            screen::str_input(term, USERNAME_INPUT_BYTES, Echo::On, MAX_USER_IDLE_TIME).await
        else {
            continue;
        };
        let username = String::from_utf8_lossy(&line).into_owned();

        if username.eq_ignore_ascii_case("guest") {
            if login_guest(client, session).await.is_ok() {
                let tm = now();
                session.login_tm = tm;
                session.last_access_tm = tm;
                session.phpbb_online.reset();
                ret = true;
            }
            break;
        }

        if username.eq_ignore_ascii_case("new") {
            clearscr(term);
            say(
                term,
                "当前站点使用 phpBB 帐号，请先在 Web 端注册或登录。\r\n",
            )
            .await;
            press_any_key(term).await;
            ret = false;
            break;
        }

        if username.is_empty() {
            continue;
        }

        term.clrtoeol();
        say(term, "\x1b[1;33m请输入密码\x1b[m: ").await;
        let Some(line) =
            screen::str_input(term, PASSWORD_INPUT_BYTES, Echo::Off, MAX_USER_IDLE_TIME).await
        else {
            continue;
        };
        let password = String::from_utf8_lossy(&line).into_owned();
        // C prints the closing newline again after the NOECHO read; the wrapper's own
        // newline matches C's `str_input`, so this line is the original's second one.
        say(term, "\r\n").await;

        let user = match client.auth(&username, &password, &session.hostaddr).await {
            Ok(user) => user,
            Err(err) => {
                tracing::info!(
                    "phpBB authentication failed for user [{username}] from {}: {err}",
                    session.hostaddr
                );
                say(term, "\x1b[1;31m错误的用户名或密码...\x1b[m\r\n").await;
                continue;
            }
        };

        if login_user(client, session, &user).await.is_err() {
            say(term, "\x1b[1;31m读取权限失败，请稍后再试\x1b[m\r\n").await;
            continue;
        }
        let tm = now();
        session.login_tm = tm;
        session.last_access_tm = tm;
        session.phpbb_online.reset();
        tracing::info!(
            "User [{}] (uid={}) authenticated via phpBB from {}:{}",
            user.username,
            user.uid,
            session.hostaddr,
            session.port
        );
        ret = true;
        break;
    }

    ret
}

/// `backend_phpbb_view_log_save_inc` (`backend_phpbb_login.c:280-303`). The C guard (`uid <= 0 || empty
/// increment`) is [`ViewLog::flushable`]; a non-flushable log saves nothing, no error.
pub async fn view_log_save_inc(client: &PhpbbClient, view_log: &ViewLog) -> Result<(), String> {
    if !view_log.flushable() {
        return Ok(());
    }
    let uid = view_log.uid();
    client
        .view_log_save(uid, view_log.pending_aids())
        .await
        .map_err(|err| {
            tracing::error!("phpBB view_log_save(uid={uid}) error: {err}");
            err
        })
}

/// `backend_phpbb_favorite_save_inc` (`backend_phpbb_login.c:305-352`): the two-pointer base/inc diff is
/// [`FavorLog::pending_changes`].
pub async fn favorite_save_inc(client: &PhpbbClient, favor: &FavorLog) -> Result<(), String> {
    if !favor.flushable() {
        return Ok(());
    }
    let uid = favor.uid();
    let (adds, removes) = favor.pending_changes();
    client
        .favorite_save(uid, &adds, &removes)
        .await
        .map_err(|err| {
            tracing::error!("phpBB favorite_save(uid={uid}) error: {err}");
            err
        })
}

/// `backend_phpbb_friend_save_inc` (`backend_phpbb_login.c:354-401`).
pub async fn friend_save_inc(client: &PhpbbClient, friend: &FriendLog) -> Result<(), String> {
    if !friend.flushable() {
        return Ok(());
    }
    let uid = friend.uid();
    let (adds, removes) = friend.pending_changes();
    client
        .friend_save(uid, &adds, &removes)
        .await
        .map_err(|err| {
            tracing::error!("phpBB friend_save(uid={uid}) error: {err}");
            err
        })
}

/// `backend_phpbb_session_load` (`backend_phpbb_login.c:402-489`): the three logs are unloaded to
/// uid-only shells with the phpBB save path attached, then refilled from the worker.
/// The `save_inc` callbacks of C are this module's explicit save functions; the
/// dispatch layer routes flushes here while the backend is phpBB.
pub async fn session_load(client: &PhpbbClient, session: &mut Session) -> bool {
    let uid = session.uid;
    session.view_log = ViewLog::from_base(uid, Vec::new());
    session.favor = FavorLog::from_base(uid, Vec::new());
    // phpBB backs topic favorites, not leafok's section favorite table
    // (`backend_phpbb_login.c:402-489` loads none); keep the list anonymous.
    session.section_favor = SectionFavor::anonymous();
    session.friend = FriendLog::from_base(uid, Vec::new());

    if uid <= 0 {
        return true;
    }

    match client.view_log_load(uid).await {
        Ok(aids) => session.view_log = ViewLog::from_base(uid, aids),
        Err(err) => {
            tracing::error!("phpBB view_log(uid={uid}) error: {err}");
            return false;
        }
    }

    match client.favorite_load(uid).await {
        Ok(aids) => {
            let count = aids.len();
            if count > MAX_FAVOR_AID_BASE_CNT {
                tracing::error!(
                    "Too many phpBB bookmarks for uid={uid}: {count}, truncated to {MAX_FAVOR_AID_BASE_CNT}"
                );
            }
            session.favor = FavorLog::from_base(uid, aids);
            tracing::info!(
                "Loaded {} phpBB favorite records for uid={uid}",
                count.min(MAX_FAVOR_AID_BASE_CNT)
            );
        }
        Err(err) => {
            tracing::error!("phpBB favorite_load(uid={uid}) error: {err}");
            return false;
        }
    }

    match client.friend_load(uid).await {
        Ok(fuids) => {
            let count = fuids.len();
            if count > MAX_FRIEND_UID_BASE_CNT {
                tracing::error!(
                    "Too many phpBB friends for uid={uid}: {count}, truncated to {MAX_FRIEND_UID_BASE_CNT}"
                );
            }
            session.friend = FriendLog::from_base(uid, fuids);
            tracing::info!(
                "Loaded {} phpBB friend records for uid={uid}",
                count.min(MAX_FRIEND_UID_BASE_CNT)
            );
        }
        Err(err) => {
            tracing::error!("phpBB friend_load(uid={uid}) error: {err}");
            return false;
        }
    }

    true
}

/// `backend_phpbb_session_save` (`backend_phpbb_login.c:491-501`): all three increments run even when an
/// earlier one fails; any failure is C's `-1`.
pub async fn session_save(client: &PhpbbClient, session: &Session) -> bool {
    let view_ok = view_log_save_inc(client, &session.view_log).await.is_ok();
    let favor_ok = favorite_save_inc(client, &session.favor).await.is_ok();
    let friend_ok = friend_save_inc(client, &session.friend).await.is_ok();
    view_ok && favor_ok && friend_ok
}

/// `backend_phpbb_session_cleanup` (`backend_phpbb_login.c:503-525`), without C's
/// `bbs_backend_phpbb_cleanup_shared()`: the port keeps the shared client in the
/// process-wide state instead of a per-child handle.
pub async fn session_cleanup(client: &PhpbbClient, session: &mut Session) {
    let online = &mut session.phpbb_online;
    if !online.online_session_id.is_empty() {
        let uid = session.privs.uid;
        if let Err(err) = client
            .online_delete(uid, &online.online_session_id, &session.hostaddr)
            .await
        {
            tracing::error!("phpBB online delete error: {err}");
        }
    }

    online.online_session_id = String::new();
    online.online_forum_id = 0;
    online.online_start_tm = 0;
}

/// `backend_phpbb_update_agreement` (`backend_phpbb_login.c:527-530`): the site text is the phpBB board's
/// business, so the backend never claims an agreement update.
pub fn update_agreement() -> bool {
    true
}

/// `backend_phpbb_ssh_auth` (`backend_phpbb_login.c:532-583`). C's tri-state: `0` authenticates, `1` is a
/// refused password (the transport may ask again), `-1` is a fatal backend error.
pub async fn ssh_auth(
    client: &PhpbbClient,
    session: &mut Session,
    username: &str,
    password: &str,
) -> i32 {
    if username.eq_ignore_ascii_case("guest") {
        return match login_guest(client, session).await {
            Ok(()) => {
                let tm = now();
                session.login_tm = tm;
                session.last_access_tm = tm;
                session.phpbb_online.ssh_authenticated = true;
                session.phpbb_online.reset();
                tracing::info!(
                    "User [guest] authenticated via phpBB from {}",
                    session.hostaddr
                );
                0
            }
            Err(_) => -1,
        };
    }

    let user = match client.auth(username, password, &session.hostaddr).await {
        Ok(user) => user,
        Err(err) => {
            tracing::info!(
                "phpBB authentication failed for user [{username}] from {}: {err}",
                session.hostaddr
            );
            return 1;
        }
    };

    match login_user(client, session, &user).await {
        Ok(()) => {
            let tm = now();
            session.login_tm = tm;
            session.last_access_tm = tm;
            session.phpbb_online.ssh_authenticated = true;
            session.phpbb_online.reset();
            tracing::info!(
                "User [{}] (uid={}) authenticated via phpBB from {}",
                user.username,
                user.uid,
                session.hostaddr
            );
            0
        }
        Err(_) => -1,
    }
}

/// `backend_phpbb_ssh_cleanup` (`backend_phpbb_login.c:585-587`): nothing to undo, but the dispatch names
/// the hook, so the port keeps it explicit.
pub fn ssh_cleanup() {}

/// The `f<digits>` forum marker of `backend_phpbb_user_online_update` (`backend_phpbb_login.c:607-622`):
/// only a full decimal tail counts, and the value has to fit the C `int32_t`.
fn forum_from_action(action: &str) -> Option<i32> {
    let rest = action.strip_prefix('f')?;
    let second = rest.as_bytes().first()?;
    if !second.is_ascii_digit() {
        return None;
    }
    if !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sid: i64 = rest.parse().ok()?;
    if sid > 0 && sid <= i32::MAX as i64 {
        Some(sid as i32)
    } else {
        None
    }
}

/// `backend_phpbb_user_online_update` (`backend_phpbb_login.c:589-665`): the throttled heartbeat that
/// carries this session's action, forum marker and session id to the phpBB side.
/// Returns C's `1` when the row was written, `0` when not yet due and `-1` on error.
pub async fn user_online_update(
    client: &PhpbbClient,
    session: &mut Session,
    action: Option<&str>,
) -> i32 {
    let online = &mut session.phpbb_online;
    let now_tm = now();
    let unchanged = action.is_none() || action == Some(session.current_action.as_str());
    let action_due =
        !(unchanged && now_tm - session.current_action_tm < CURRENT_ACTION_REFRESH_INTERVAL);
    if !action_due {
        return 0;
    }

    if let Some(action) = action {
        session.current_action = clamp_bytes(action, CURRENT_ACTION_MAX_LEN);
        if let Some(forum) = forum_from_action(action) {
            online.online_forum_id = forum;
        } else if action.eq_ignore_ascii_case("MENU") {
            online.online_forum_id = 0;
        }
    }
    session.current_action_tm = now_tm;

    if online.online_start_tm <= 0 {
        online.online_start_tm = now_tm;
    }
    // C keeps a `current_action_max_len`-clamped copy of the effective action for the wire.
    let action_buf = clamp_bytes(
        action.unwrap_or(&session.current_action),
        CURRENT_ACTION_MAX_LEN,
    );
    let session_id = online
        .online_session_id
        .chars()
        .take(SESSION_ID_BYTES)
        .collect::<String>();

    let uid = session.privs.uid;
    match client
        .online_update(
            uid,
            &session_id,
            &action_buf,
            online.online_forum_id,
            online.online_start_tm,
            &session.hostaddr,
        )
        .await
    {
        Ok(returned) => {
            if !returned.is_empty() {
                online.online_session_id =
                    returned.chars().take(SESSION_ID_BYTES).collect::<String>();
            }
            1
        }
        Err(err) => {
            tracing::error!("phpBB online update error: {err}");
            -1
        }
    }
}
