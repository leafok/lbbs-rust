/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The two roster pages: who is on now, and who ever registered.
//!
//! Port of `src/user_list_display.c` and `src/user_list_view.c`, except for `user_list_search`
//! (`user_list_display.c:396-417`), which lives in [`crate::userinfo`]: the screen
//! `user_list_view_draw_screen` (`user_list_view.c:30-55`), the two row drawers
//! `user_online_list_draw_items` (`user_list_display.c:36-127`) and `user_list_draw_items` (`:31-34`),
//! the page query `user_list_view_query_page`
//! (`user_list_view.c:354-371`), the key loop `user_list_view_select` (`user_list_view.c:160-343`)
//! and the driver `user_list_display` (`user_list_display.c:228-242`). The same function serves both menu items,
//! `LIST_ONLINE_USER` and `LIST_USER` (`menu_proc.c:514-544`). A page is
//! `screen_list_rows()` rows, and a `KEY_RESIZE` rebuilds the grid around the selected user.
//!
//! The queries are already ported: [`crate::roster::Roster::page`] and
//! [`crate::roster::OnlineList::page`] are `query_user_list` (`user_list.c:1134`) and
//! `query_user_online_list` (`user_list.c:1190`), and their `page_count` accessors are `*p_page_count`.
//!
//! # Deviations from C
//!
//! * The `-2` `user_list_display` returns when a page query fails is `user_list.c`'s
//!   `user_list_rd_lock()` (`query_user_list` `1139`, `query_user_online_list` `1195`), and
//!   its `-3` is a row drawer failing, which neither is: both `return 0` unconditionally.
//!   [`crate::state::AppState::roster`] and [`crate::state::AppState::online`] are `Arc`s a
//!   reader cannot fail to take and their rows come back owned, so the port has no failure of
//!   either kind to report — and `menu_proc.c:514-544` drops the code into a `log_error` this
//!   module can never reach.
//! * A `page_id` outside `[0, page_count)` is C's `-3` there, which abandons the screen in the
//!   middle of its loop. The port reads it as no rows on the same page count
//!   ([`crate::roster::Roster::page`] answering `None`), because the key loop keeps `page_id`
//!   inside that range: the only values it assigns are `0`, `page_id - 1`, `page_id + 1` under
//!   `page_id + 1 < total_page`, and `total_page - 1` guarded by `total_page > 0`.
//! * C copies the page into two stack arrays of `SCREEN_LIST_ROWS_MAX` `USER_INFO` /
//!   `USER_ONLINE_INFO` (`user_list_display.c:232`, `229`) and rewrites them in place on every page change. The port
//!   clones the same rows into a [`Vec`] and replaces the whole `Vec`, which is the same
//!   snapshot: a user who leaves while the page is shown keeps their row until the next
//!   refresh.
//! * `gmtime` returning `NULL` for a duration it cannot represent — the `log_error("Invalid
//!   time duration")` and the empty field — is chrono's `None` for a timestamp outside its
//!   range, and the same empty field. The `tm_year > 70` test is "the duration reaches 1971",
//!   which is why it prints `year - 1970`.
//! * `user_online_update(NULL)` on each accepted key is [`Session::record_activity`], which is
//!   what the rest of the port uses for the pair of `BBS_last_access_tm = time(NULL)` and the
//!   refresh.
//! * `REFRESH_LIST` and `CHANGE_PAGE` are one `case` body in C (`user_list_view.c:604-621`); the port keeps
//!   both names because the key that answers them is worth reading, and matches them together.
//! * `%*s` of a negative width still pads, by the absolute value: an over-long nickname pushes
//!   the columns right rather than pulling them left ([`crate::browse::padding`]).

use chrono::{Datelike, Timelike};

use crate::backend::LogBackend;
use crate::browse::{self, padding};
use crate::friendlog::MAX_FRIEND_UID_BASE_CNT;
use crate::idlist::Marked;
use crate::paths::{DATA_USER_HELP, MAX_USER_IDLE_TIME, NICKNAME_MAX_LEN, USERNAME_MAX_LEN};
use crate::roster::{OnlineUser, UserInfo};
use crate::screen;
use crate::session::{self, Session};
use crate::state::AppState;
use crate::term::KEY_RESIZE;
use crate::term::Terminal;
use crate::term::key::{
    CR, KEY_DOWN, KEY_END, KEY_ESC, KEY_F5, KEY_HOME, KEY_LEFT, KEY_NULL, KEY_PGDN, KEY_PGUP,
    KEY_RIGHT, KEY_SPACE, KEY_TIMEOUT, KEY_UP, ctrl,
};
use crate::text;

/// The rows the two drawers fill: `moveto(4 + i, 1)` under `clrline(4, screen_rows - 1)`
/// (`:71`, `:131`).
const FIRST_ROW: usize = 4;

/// The letters of `user_list_select`'s switch, which C writes bare.
const KEY_LOWER_K: u32 = b'k' as u32;
const KEY_LOWER_J: u32 = b'j' as u32;
const KEY_UPPER_P: u32 = b'P' as u32;
const KEY_UPPER_N: u32 = b'N' as u32;
const KEY_DOLLAR: u32 = b'$' as u32;
const KEY_LOWER_S: u32 = b's' as u32;
const KEY_LOWER_A: u32 = b'a' as u32;
const KEY_LOWER_D: u32 = b'd' as u32;
const KEY_LOWER_H: u32 = b'h' as u32;
const KEY_LOWER_E: u32 = b'e' as u32;
const KEY_LOWER_R: u32 = b'r' as u32;
const KEY_LOWER_O: u32 = b'o' as u32;
const KEY_LOWER_M: u32 = b'm' as u32;
const KEY_SLASH: u32 = b'/' as u32;
const KEY_CTRL_P: u32 = b'P' as u32 & 0x1f;
const KEY_CTRL_B: u32 = ctrl(b'B');
const KEY_CTRL_F: u32 = ctrl(b'F');

/// `USER_LIST_VIEW_FLAG_*` (`include/user_list_view.h:141-146`).
#[derive(Debug, Clone, Copy, Default)]
struct ViewFlags {
    search: bool,
    refresh: bool,
    add_by_search: bool,
}

/// The three lists the shared engine serves (`user_list_view.c`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListMode {
    Registered,
    Online,
    Friends,
}

impl ListMode {
    fn title(self) -> &'static str {
        match self {
            ListMode::Registered => "[已注册用户]",
            ListMode::Online => "[线上使用者]",
            ListMode::Friends => "[我的好友]",
        }
    }

    fn action(self) -> &'static str {
        match self {
            ListMode::Registered => "USER_LIST",
            ListMode::Online => "USER_ONLINE",
            ListMode::Friends => "USER_FRIEND",
        }
    }

    fn flags(self) -> ViewFlags {
        match self {
            ListMode::Registered | ListMode::Online => ViewFlags {
                search: true,
                refresh: true,
                add_by_search: false,
            },
            ListMode::Friends => ViewFlags {
                search: true,
                refresh: false,
                add_by_search: true,
            },
        }
    }

    fn registered_layout(self) -> bool {
        self != ListMode::Online
    }
}

/// Row 2, the C pieces joined (`user_list_view.c:35-41`). Since v1.16 all three views carry
/// `USER_LIST_VIEW_FLAG_SEARCH`, so the lookup key is added for the friend page too.
const KEY_HELP_PREFIX: &str = "离开[\x1b[1;32m←\x1b[0;37m,\x1b[1;32me\x1b[0;37m] 寄信[\x1b[1;32mm\x1b[0;37m] \
加,减朋友[\x1b[1;32mo\x1b[0;37m,\x1b[1;32md\x1b[0;37m] 看说明档[\x1b[1;32m→\x1b[0;37m,\x1b[1;32mr\x1b[0;37m] \
选择[\x1b[1;32m↑\x1b[0;37m,\x1b[1;32m↓\x1b[0;37m] ";
const KEY_HELP_SUFFIX: &str = "求救[\x1b[1;32mh\x1b[0;37m]\x1b[m";
const KEY_HELP_SEARCH: &str = "查找[\x1b[1;32m/\x1b[0;37m] ";

/// Row 3, the column titles (`user_list_view.c:45-52`). The friend page uses the registered layout.
const ONLINE_TITLE: &str = "\x1b[44;37m \x1b[1;37m 编  号  用户名       昵称                 在线时长 空闲   最后活动            \x1b[m";
const REGISTERED_TITLE: &str = "\x1b[44;37m \x1b[1;37m 编  号  用户名       昵称                 上次登陆距今    最后活动            \x1b[m";

/// `USER_LIST_SEARCH_PROMPT` (`user_list_view.c:373`, v1.16): the inline search prompt.
const USER_LIST_SEARCH_PROMPT: &str = "查找谁: ";

/// `select_cmd_t` (`include/user_list_view.h:28-38`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ListCmd {
    Exit,
    ViewUser,
    ChangePage,
    /// `REDRAW_SCREEN` (`user_list_view.c:313-314`), the `KEY_RESIZE` answer.
    RedrawScreen,
    RefreshList,
    ShowHelp,
    SearchUser,
    ComposeMail,
    AddFriend,
    DelFriend,
}

/// The page in hand, which is `user_list_view_display`'s frame locals that outlive one round.
struct View {
    mode: ListMode,
    rows: Rows,
    /// `page_count`.
    total_page: i32,
    /// `page_id`.
    page_id: i32,
    /// `selected_index`.
    selected: i32,
    /// `page_size`: the `screen_list_rows()` the page in hand was built for.
    page_size: i32,
}

/// `USER_INFO users[]`, `USER_ONLINE_INFO online_users[]` and the friend page: the three
/// shapes the shared drawers know.
enum Rows {
    Registered(Vec<UserInfo>),
    Online(Vec<OnlineUser>),
    Friends(Vec<UserInfo>),
}

/// One page of the list in `mode`, either the whole view or the entries whose name starts
/// with `prefix` (the v1.16 live filter). `prefix = None` is `user_list_view_query_page`'s
/// ordinary `query` callback; `Some` is the view's `filter_items` callback.
fn query_rows(
    session: &mut Session,
    mode: ListMode,
    prefix: Option<&str>,
    page_id: i32,
    page_size: i32,
) -> (Rows, i32) {
    match mode {
        ListMode::Registered => {
            let roster = session.state.roster();
            let (rows, total) = match prefix {
                Some(prefix) => (
                    roster
                        .page_by_prefix(prefix, page_id, page_size)
                        .unwrap_or_default(),
                    roster.page_count_by_prefix(prefix, page_size),
                ),
                None => (
                    roster.page(page_id, page_size).unwrap_or_default().to_vec(),
                    roster.page_count(page_size),
                ),
            };
            (Rows::Registered(rows), total)
        }
        ListMode::Online => {
            let list = session.state.online();
            let (rows, total) = match prefix {
                Some(prefix) => (
                    list.page_by_prefix(prefix, page_id, page_size)
                        .unwrap_or_default(),
                    list.page_count_by_prefix(prefix, page_size),
                ),
                None => (
                    list.page(page_id, page_size).unwrap_or_default().to_vec(),
                    list.page_count(page_size),
                ),
            };
            (Rows::Online(rows), total)
        }
        ListMode::Friends => {
            let roster = session.state.roster();
            let (users, count) = match prefix {
                Some(prefix) => session
                    .friend
                    .users_page_by_prefix(prefix, page_id, page_size, &roster),
                None => session.friend.users_page(page_id, page_size, &roster),
            };
            (Rows::Friends(users), count)
        }
    }
}

/// `user_list_view_query_page` (`user_list_view.c:354-371`): one window-sized page, retried
/// on the last page when removed entries shortened the list.
impl View {
    fn query(&mut self, session: &mut Session) {
        let (rows, total_page) = query_rows(session, self.mode, None, self.page_id, self.page_size);
        self.rows = rows;
        self.total_page = total_page;
        if self.rows.count() == 0 {
            self.selected = 0;
        } else if self.selected >= self.rows.count() {
            self.selected = self.rows.count() - 1;
        }
    }

    fn query_page(&mut self, session: &mut Session) {
        loop {
            self.query(session);
            if self.total_page <= 0 || self.page_id < self.total_page {
                break;
            }
            // Removed unavailable entries may have shrunk the page count.
            self.page_id = self.total_page - 1;
        }
    }
}

/// `user_list_view_draw_screen` (`user_list_view.c:30-55`): clear, title, key line, columns.
fn draw_screen(term: &mut Terminal, session: &Session, mode: ListMode) {
    screen::clearscr(term);
    screen::show_top(
        term,
        mode.title(),
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );
    let mut keys = String::from(KEY_HELP_PREFIX);
    if mode.flags().search {
        keys.push_str(KEY_HELP_SEARCH);
    }
    keys.push_str(KEY_HELP_SUFFIX);
    term.moveto(2, 0);
    term.print(&keys);
    term.moveto(3, 0);
    term.print(if mode.registered_layout() {
        REGISTERED_TITLE
    } else {
        ONLINE_TITLE
    });
}

impl Rows {
    fn empty(mode: ListMode) -> Rows {
        match mode {
            ListMode::Registered => Rows::Registered(Vec::new()),
            ListMode::Online => Rows::Online(Vec::new()),
            ListMode::Friends => Rows::Friends(Vec::new()),
        }
    }

    /// `user_count`.
    fn count(&self) -> i32 {
        match self {
            Rows::Registered(users) | Rows::Friends(users) => users.len() as i32,
            Rows::Online(users) => users.len() as i32,
        }
    }

    /// `&(online_users[selected_index].user_info)` / `&users[selected_index]` (`:494`), the
    /// row the profile screen is called with.
    fn user(&self, index: i32) -> Option<UserInfo> {
        let index = usize::try_from(index).ok()?;
        match self {
            Rows::Registered(users) | Rows::Friends(users) => users.get(index).cloned(),
            Rows::Online(users) => users.get(index).map(|user| user.user.clone()),
        }
    }
}

/// Draw one page of `rows` at the window's list rows. `number_base` is the zero-based offset
/// the friend view adds to its row numbers; the registered and online drawers use the pool ids
/// (`number_by_id`/`p_users[i].id + 1`) instead.
fn draw_rows(
    term: &mut Terminal,
    session: &Session,
    mode: ListMode,
    rows: &Rows,
    number_base: i32,
) {
    screen::clrline(term, FIRST_ROW, term.rows() - 1);
    let fixed = term.width_mode();
    let now = session::now();
    match rows {
        Rows::Registered(users) | Rows::Friends(users) => {
            let show_mark = mode == ListMode::Registered;
            for (i, user) in users.iter().enumerate() {
                let number = if show_mark {
                    user.id + 1
                } else {
                    number_base + i as i32 + 1
                };
                let mark = show_mark && session.friend.is_friend(user.uid);
                let activity = last_activity(session.state.as_ref(), user.uid, fixed);
                term.moveto(FIRST_ROW + i, 1);
                term.print(&registered_line(number, user, mark, &activity, fixed, now));
            }
        }
        Rows::Online(users) => {
            for (i, user) in users.iter().enumerate() {
                let mark = session.friend.is_friend(user.user.uid);
                term.moveto(FIRST_ROW + i, 1);
                term.print(&online_line(user, mark, fixed, now));
            }
        }
    }
}

/// `user_list_view_show_page_info` (`user_list_view.c:388-396`, v1.16): the page counter,
/// with an empty list shown as page 1/1.
fn show_page_info(term: &mut Terminal, session: &Session, page_id: i32, page_count: i32) {
    let info = format!(
        "\x1b[33m[第\x1b[36m{}\x1b[33m/\x1b[36m{}\x1b[33m页]",
        page_id + 1,
        page_count.max(1)
    );
    screen::show_bottom(term, &info, &session.username, session.login_tm);
}

impl View {
    /// The window changed; re-derive the page grid around the selected user.
    fn regrid(&mut self, session: &mut Session, rows: i32) {
        let pos = self.page_id * self.page_size + self.selected;
        self.page_id = pos / rows;
        self.selected = pos % rows;
        self.page_size = rows;
        self.query_page(session);
    }

    /// `user_list_view_draw_registered_items` and the online drawer: wipe the rows, then put
    /// the friend mark and the last activity in their columns.
    fn draw_items(&self, term: &mut Terminal, session: &Session) {
        draw_rows(
            term,
            session,
            self.mode,
            &self.rows,
            self.page_id * self.page_size,
        );
    }

    /// `show_bottom` of the page counter (`:445-450`), with an empty list as page 1/1.
    fn show_page_info(&self, term: &mut Terminal, session: &Session) {
        show_page_info(term, session, self.page_id, self.total_page);
    }

    /// `user_list_select` (`:213`).
    async fn select(&mut self, term: &mut Terminal, session: &mut Session) -> ListCmd {
        let old_page_id = self.page_id;
        let mut old_selected = self.selected;
        let item_count = self.rows.count();
        let total_page = self.total_page;

        if item_count > 0 && self.selected >= 0 {
            term.moveto(FIRST_ROW + self.selected as usize, 1);
            term.print(">");
            let _ = term.flush().await;
        }

        while !session.state.is_exiting() {
            let ch = term.read_key(browse::SELECT_KEY_TIMEOUT).await;

            if ch != KEY_NULL && ch != KEY_TIMEOUT {
                session.record_activity().await;
            }

            match ch {
                KEY_NULL => {
                    tracing::debug!("KEY_NULL");
                    return ListCmd::Exit;
                }
                KEY_ESC | KEY_LEFT | KEY_LOWER_E => return ListCmd::Exit,
                KEY_TIMEOUT => {
                    if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                        tracing::debug!("User input timeout");
                        return ListCmd::Exit;
                    }
                    continue;
                }
                CR | KEY_RIGHT | KEY_LOWER_R => {
                    if item_count > 0 {
                        return ListCmd::ViewUser;
                    }
                }
                KEY_HOME | KEY_UPPER_P | KEY_CTRL_B | KEY_PGUP | KEY_LOWER_K | KEY_UP => {
                    if ch == KEY_HOME {
                        self.page_id = 0;
                    }
                    if matches!(ch, KEY_HOME | KEY_UPPER_P | KEY_CTRL_B | KEY_PGUP) {
                        self.selected = 0;
                    }
                    if self.selected <= 0 {
                        if self.page_id > 0 {
                            self.page_id -= 1;
                            // `user_list_view.c:222-225`: the last row of the page above, one screen tall.
                            self.selected = term.list_rows() as i32 - 1;
                        } else if matches!(ch, KEY_UP | KEY_LOWER_K) {
                            // Rotate to the tail of the list.
                            if total_page > 0 {
                                self.page_id = total_page - 1;
                            }
                            if item_count > 0 {
                                self.selected = item_count - 1;
                            }
                        }
                    } else {
                        self.selected -= 1;
                    }
                }
                KEY_DOLLAR | KEY_END | KEY_UPPER_N | KEY_CTRL_F | KEY_SPACE | KEY_PGDN
                | KEY_LOWER_J | KEY_DOWN => {
                    if matches!(ch, KEY_DOLLAR | KEY_END) && total_page > 0 {
                        self.page_id = total_page - 1;
                    }
                    if matches!(
                        ch,
                        KEY_DOLLAR | KEY_END | KEY_UPPER_N | KEY_CTRL_F | KEY_SPACE | KEY_PGDN
                    ) && item_count > 0
                    {
                        self.selected = item_count - 1;
                    }
                    if self.selected + 1 >= item_count {
                        if self.page_id + 1 < total_page {
                            self.page_id += 1;
                            self.selected = 0;
                        } else if matches!(ch, KEY_DOWN | KEY_LOWER_J) {
                            // Rotate to the head of the list.
                            self.page_id = 0;
                            self.selected = 0;
                        }
                    } else {
                        self.selected += 1;
                    }
                }
                KEY_LOWER_A | KEY_LOWER_O => {
                    if item_count > 0 || self.mode.flags().add_by_search {
                        return ListCmd::AddFriend;
                    }
                }
                KEY_LOWER_D => {
                    if item_count > 0 {
                        return ListCmd::DelFriend;
                    }
                }
                KEY_LOWER_S | KEY_SLASH => {
                    if self.mode.flags().search {
                        return ListCmd::SearchUser;
                    }
                }
                KEY_CTRL_P | KEY_LOWER_M => {
                    if item_count > 0 {
                        return ListCmd::ComposeMail;
                    }
                }
                KEY_F5 => {
                    if self.mode.flags().refresh {
                        return ListCmd::RefreshList;
                    }
                }
                KEY_LOWER_H => return ListCmd::ShowHelp,
                KEY_RESIZE => return ListCmd::RedrawScreen,
                _ => {}
            }

            if old_page_id != self.page_id {
                return ListCmd::ChangePage;
            }

            if item_count > 0 && old_selected != self.selected {
                if old_selected >= 0 {
                    term.moveto(FIRST_ROW + old_selected as usize, 1);
                    term.print(" ");
                }
                if self.selected >= 0 {
                    term.moveto(FIRST_ROW + self.selected as usize, 1);
                    term.print(">");
                }
                let _ = term.flush().await;

                old_selected = self.selected;
            }
        }

        ListCmd::Exit
    }

    /// `user_list_view_search_inline` (`user_list_view.c:486-519`, v1.16): the live prefix
    /// filter on row 2. `Ok(Some(user))` is Enter over a non-empty filtered page (the caller
    /// opens that row's profile), `Ok(None)` is a cancelled search, and `Err(())` is the
    /// `-1` C reports when the input lost the client.
    async fn search_inline(
        &mut self,
        term: &mut Terminal,
        session: &mut Session,
    ) -> Result<Option<UserInfo>, ()> {
        let mode = self.mode;
        let base_page_id = self.page_id;
        let base_page_size = self.page_size;
        let base_selected = self.selected;
        let mut selected_user: Option<UserInfo> = None;

        term.moveto(2, 0);
        term.clrtoeol();
        term.moveto(2, 1);
        term.print(USER_LIST_SEARCH_PROMPT);
        let _ = term.flush().await;

        let result = screen::str_input_with_handler(
            term,
            USERNAME_MAX_LEN + 1,
            screen::Echo::On,
            MAX_USER_IDLE_TIME,
            |buffer, key, term| {
                if key == KEY_ESC || key == ctrl(b'C') || (key == CR && buffer.is_empty()) {
                    return false;
                }

                if buffer.is_empty() {
                    let (rows, page_count) =
                        query_rows(session, mode, None, base_page_id, base_page_size);
                    draw_rows(term, session, mode, &rows, base_page_id * base_page_size);
                    if rows.count() > 0 && base_selected >= 0 && base_selected < rows.count() {
                        term.moveto(FIRST_ROW + base_selected as usize, 1);
                        term.print(">");
                    }
                    show_page_info(term, session, base_page_id, page_count);
                } else if !valid_username_search(buffer) {
                    draw_rows(term, session, mode, &Rows::empty(mode), 0);
                    show_page_info(term, session, 0, 0);
                } else {
                    let prefix = String::from_utf8_lossy(buffer).into_owned();
                    let (rows, page_count) =
                        query_rows(session, mode, Some(&prefix), 0, base_page_size);
                    draw_rows(term, session, mode, &rows, 0);
                    if rows.count() > 0 {
                        term.moveto(FIRST_ROW, 1);
                        term.print(">");
                    }
                    show_page_info(term, session, 0, page_count);

                    if key == CR && rows.count() > 0 {
                        selected_user = rows.user(0);
                        let col = 1
                            + term.width(USER_LIST_SEARCH_PROMPT.as_bytes(), true)
                            + term.width(buffer, true);
                        term.moveto(2, col);
                        return false;
                    }
                }

                let col = 1
                    + term.width(USER_LIST_SEARCH_PROMPT.as_bytes(), true)
                    + term.width(buffer, true);
                term.moveto(2, col);
                true
            },
        )
        .await;

        match result {
            None => Err(()),
            Some(_) => Ok(selected_user),
        }
    }
}

/// The username format rule of `user_list_view_search_handler` (`user_list_view.c:398-424`,
/// v1.16): a non-empty ASCII-letter initial followed by letters, digits or `_`, no longer
/// than the username column.
fn valid_username_search(buffer: &[u8]) -> bool {
    !buffer.is_empty()
        && buffer.len() <= USERNAME_MAX_LEN
        && buffer
            .iter()
            .enumerate()
            .all(|(i, b)| b.is_ascii_alphabetic() || (i > 0 && (b.is_ascii_digit() || *b == b'_')))
}

/// `user_list_display` (`user_list_display.c:228-242`), reached as `list_online_user` and
/// `list_user` (`menu_proc.c:514-544`), which is the same call with the other layout.
pub async fn user_list_display(term: &mut Terminal, session: &mut Session, online_user: bool) {
    display_mode(
        term,
        session,
        if online_user {
            ListMode::Online
        } else {
            ListMode::Registered
        },
    )
    .await;
}

/// `user_friend_display` (`user_friend_display.c:83-94`): the same engine with the friend
/// page, its add-by-search flag and the `USER_FRIEND` activity.
pub(crate) async fn friend_list_display(term: &mut Terminal, session: &mut Session) {
    display_mode(term, session, ListMode::Friends).await;
}

async fn display_mode(term: &mut Terminal, session: &mut Session, mode: ListMode) {
    let flags = mode.flags();
    let mut view = View {
        mode,
        rows: Rows::empty(mode),
        total_page: 0,
        page_id: 0,
        selected: 0,
        page_size: term.list_rows() as i32,
    };

    draw_screen(term, session, mode);
    view.query_page(session);

    while !session.state.is_exiting() {
        if term.list_rows() as i32 != view.page_size {
            if screen::screen_wait_min_size(term).await < 0 {
                return;
            }
            view.regrid(session, term.list_rows() as i32);
        }

        view.draw_items(term, session);
        view.show_page_info(term, session);
        let _ = term.flush().await;

        let action = mode.action();
        if let Err(e) = session.online_update(Some(action)).await {
            tracing::error!("user_online_update({action}) error: {e}");
        }

        match view.select(term, session).await {
            ListCmd::Exit => return,
            ListCmd::ChangePage | ListCmd::RefreshList => view.query_page(session),
            ListCmd::RedrawScreen => {
                if screen::screen_wait_min_size(term).await < 0 {
                    return;
                }
                draw_screen(term, session, mode);
                view.regrid(session, term.list_rows() as i32);
            }
            ListCmd::ViewUser => {
                if let Some(user) = view.rows.user(view.selected) {
                    crate::userinfo::user_info_display(term, session, &user).await;
                }
                draw_screen(term, session, mode);
            }
            ListCmd::SearchUser => {
                if flags.search {
                    match view.search_inline(term, session).await {
                        Ok(Some(user)) => {
                            crate::userinfo::user_info_display(term, session, &user).await;
                        }
                        Ok(None) => {}
                        Err(()) => {
                            tracing::error!("user list search() error");
                            return;
                        }
                    }
                    draw_screen(term, session, mode);
                    view.query_page(session);
                } else {
                    draw_screen(term, session, mode);
                }
            }
            ListCmd::ComposeMail => {
                if let Some(user) = view.rows.user(view.selected) {
                    let uid = user.uid;
                    if crate::mail::compose_to_user(term, session, uid).await < 0 {
                        tracing::error!("mail_compose_to_user(uid={uid}) error");
                    }
                }
                draw_screen(term, session, mode);
            }
            cmd @ (ListCmd::AddFriend | ListCmd::DelFriend) => {
                change_friend(term, session, &mut view, cmd == ListCmd::AddFriend).await;
            }
            ListCmd::ShowHelp => {
                session.display_file(term, DATA_USER_HELP(), 1).await;
                draw_screen(term, session, mode);
            }
        }
    }
}

/// `user_list_view.c:700-808`: add or remove the selected friend, or ask the username first
/// on an empty friend page. The confirmation and notices are the view engine's.
async fn change_friend(term: &mut Terminal, session: &mut Session, view: &mut View, add: bool) {
    if add && session.friend.slots_used() >= MAX_FRIEND_UID_BASE_CNT {
        let _ = show_notice(term, "好友数量已达上限").await;
        draw_screen(term, session, view.mode);
        view.query_page(session);
        return;
    }

    let use_search = add && view.mode.flags().add_by_search;
    let (uid, username) = if use_search {
        match crate::userinfo::search_select(term, session).await {
            Ok(Some(uid)) => {
                let name = session
                    .state
                    .roster()
                    .by_uid(uid)
                    .map(|u| u.username.clone())
                    .unwrap_or_default();
                (uid, name)
            }
            _ => {
                draw_screen(term, session, view.mode);
                return;
            }
        }
    } else {
        let Some(user) = view.rows.user(view.selected) else {
            draw_screen(term, session, view.mode);
            return;
        };
        (user.uid, user.username)
    };

    if use_search {
        // The list must stay visible behind the confirmation prompt.
        draw_screen(term, session, view.mode);
        view.draw_items(term, session);
        let _ = term.flush().await;
    }

    if add && uid == session.privs.uid {
        let _ = show_notice(term, "不能添加自己为好友").await;
        draw_screen(term, session, view.mode);
        view.query_page(session);
        return;
    }

    let is_friend = session.friend.is_friend(uid);
    if add && is_friend {
        let _ = show_notice(term, "该用户已经是您的好友").await;
        draw_screen(term, session, view.mode);
        view.query_page(session);
        return;
    }
    if !add && !is_friend {
        let _ = show_notice(term, "该用户不是您的好友").await;
        draw_screen(term, session, view.mode);
        view.query_page(session);
        return;
    }

    let prompt = if add {
        format!("确定添加 {username} 为好友吗[y/N]? ")
    } else {
        format!("确定删除好友 {username} 吗[y/N]? ")
    };
    term.moveto(1, 0);
    term.clrtoeol();
    let answer = screen::get_data(term, 1, 1, &prompt, b"N", 2, 1, MAX_USER_IDLE_TIME)
        .await
        .unwrap_or_default();
    if answer
        .first()
        .is_some_and(|c| c.eq_ignore_ascii_case(&b'Y'))
    {
        match session
            .friend
            .mark(LogBackend::for_state(&session.state), uid, add)
            .await
        {
            Ok(Marked::Unchanged) => {
                let _ = show_notice(
                    term,
                    if add {
                        "该用户已经是您的好友"
                    } else {
                        "该用户不是您的好友"
                    },
                )
                .await;
            }
            Ok(Marked::Limited) => {
                let _ = show_notice(term, "好友数量已达上限").await;
            }
            Ok(_) => {}
            Err(e) => tracing::error!("user_friend_set(uid={uid}, {add}) error: {e}"),
        }
    }
    draw_screen(term, session, view.mode);
    view.query_page(session);
}

async fn show_notice(term: &mut Terminal, msg: &str) -> u32 {
    term.moveto(1, 0);
    term.clrtoeol();
    term.print(msg);
    screen::press_any_key(term).await
}

/// `%s%*s` of `str_length(s, 1)`: the text, then the room the column has left.
fn field(text: &str, cells: usize, mode: impl Into<text::WidthMode>) -> String {
    let mode = mode.into();
    let used = crate::text::display_width(text.as_bytes(), true, mode) as i64;
    format!("{text}{}", " ".repeat(padding(cells as i64 - used)))
}

/// `gmtime(&duration)`: a duration read as seconds since the epoch, in UTC. `None` is the
/// `NULL` C's `gmtime` answers with.
fn broken_down(duration: i64) -> Option<chrono::NaiveDateTime> {
    chrono::DateTime::from_timestamp(duration, 0).map(|moment| moment.naive_utc())
}

/// `user_list_draw_items:73-100`, the field headed 上次登陆距今.
fn since_visit(duration: i64) -> String {
    let Some(moment) = broken_down(duration) else {
        tracing::error!("Invalid time duration");
        return String::new();
    };
    let years = moment.year() - 1970;
    if years > 0 {
        format!("{years}年{}天", moment.ordinal0())
    } else if moment.ordinal0() > 0 {
        format!("{}天", moment.ordinal0())
    } else if moment.hour() > 0 {
        format!("{}:{:02}", moment.hour(), moment.minute())
    } else {
        format!("{}'{:02}\"", moment.minute(), moment.second())
    }
}

/// `user_online_list_draw_items:134-155`, the field headed 在线时长. The years are not split
/// out here: a session of a week is `6d0h`.
fn since_login(duration: i64) -> String {
    let Some(moment) = broken_down(duration) else {
        tracing::error!("Invalid time duration");
        return String::new();
    };
    if moment.ordinal0() > 0 {
        format!("{}d{}h", moment.ordinal0(), moment.hour())
    } else if moment.hour() > 0 {
        format!("{}:{:02}", moment.hour(), moment.minute())
    } else {
        format!("{}'{:02}\"", moment.minute(), moment.second())
    }
}

/// `user_online_list_draw_items:157-173`, the field headed 空闲. Neither form pads the seconds.
fn since_activity(duration: i64) -> String {
    let Some(moment) = broken_down(duration) else {
        tracing::error!("Invalid time duration");
        return String::new();
    };
    if moment.minute() > 0 {
        format!("{}'{}\"", moment.minute(), moment.second())
    } else {
        format!("{}\"", moment.second())
    }
}

/// The last activity of a registered user (`user_list_view.c:120-138`): the first online
/// session's action title, clipped to twenty cells.
fn last_activity(state: &AppState, uid: i32, mode: impl Into<text::WidthMode>) -> String {
    let mode = mode.into();
    let online = state.online();
    let sessions = online.sessions_of(uid, 0, 1);
    let Some(session) = sessions.first() else {
        return String::new();
    };
    let action = match session.current_action_title {
        Some(title) => title,
        None => session.current_action.as_str(),
    };
    let split = crate::text::split_line(action.as_bytes(), 20, true, mode);
    String::from_utf8_lossy(&action.as_bytes()[..split.bytes]).into_owned()
}

/// One registered user: the number, friend mark, two names, age of the last visit and the
/// last activity (`user_list_view.c:142-154`).
fn registered_line(
    number: i32,
    user: &UserInfo,
    is_friend: bool,
    activity: &str,
    mode: impl Into<text::WidthMode>,
    now: i64,
) -> String {
    let mode = mode.into();
    format!(
        "  {:>6} {}{} {} {} {activity}",
        number,
        if is_friend { '@' } else { ' ' },
        field(&user.username, USERNAME_MAX_LEN, mode),
        field(&user.nickname, NICKNAME_MAX_LEN / 2, mode),
        field(&since_visit(now - user.last_login_dt), 16, mode),
    )
}

/// One session: the same three fields, then the two durations and what the session says it is
/// doing (`:183-197`). The number is `user_online`'s slot, not the user's.
fn online_line(
    user: &OnlineUser,
    is_friend: bool,
    mode: impl Into<text::WidthMode>,
    now: i64,
) -> String {
    let mode = mode.into();
    // `p_action_title` (`user_list_display.c:94-96`): the label of a known action, the raw code of one the
    // dictionary does not know (kept with a NULL title since `a0b6199`), or the empty title a
    // session that has not set an action yet carries.
    let title = match user.current_action_title {
        Some(title) => title,
        None => user.current_action.as_str(),
    };
    let login = since_login(now - user.login_tm);
    let idle = since_activity(now - user.last_tm);
    format!(
        "  {:>6} {}{} {} {} {} {title}",
        user.id + 1,
        if is_friend { '@' } else { ' ' },
        field(&user.user.username, USERNAME_MAX_LEN, mode),
        field(&user.user.nickname, NICKNAME_MAX_LEN / 2, mode),
        field(&login, 8, mode),
        field(&idle, 6, mode),
    )
}

#[cfg(test)]
#[path = "../tests/test_userlist.rs"]
mod tests;
