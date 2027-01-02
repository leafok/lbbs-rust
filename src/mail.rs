/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The private-mail boxes — a port of `src/mail.c`.
//!
//! Three screens share one list driver: the inbox, the sent box and the replies to your own
//! articles. The first two are rows of `bbs_msg` seen from either side of the same letter, which is
//! why [`MailBox::Sent`] only swaps three column names (`:325-336`); the third joins each `reply`
//! notice to the article its text links, so opening it lands in the board instead of in a letter
//! (`1836`). A selected letter is rendered with a header, the LML-rendered body and the site
//! signature footer (`1111`), the arrow keys walk the list from inside the pager (`1291`), and
//! `(Ctrl-A)` opens its [`crate::link_page`] over the `[article N]` links in the text.
//!
//! # Deviations from C
//!
//! * The fixed character arrays of `MAIL_ITEM` (`:69-83`) and the `mail_copy_str` that fills them
//!   (`:120`) are owned [`String`]s. None of those bounds was reachable: `subject` is a
//!   `varchar(80)` against `MAIL_SUBJECT_BUF_LEN` 321 and the preview is `LEFT(content, 128)`
//!   against `MAIL_PREVIEW_BUF_LEN` 513, so a copy never cut a value. The one place C does clamp —
//!   the preview into `char raw[513]` — is kept in [`prepare_preview`].
//! * `mail_list_add`'s doubling `realloc` (`:260-268`), `mail_list_free` (`:284-290`) and
//!   `mail_list_remove`'s `memmove` (`:292-303`) are a [`Vec`]. The `malloc(mail SQL buffer) error: OOM` and the three
//!   `db_escape_string` calls of the compose path (`mail.c:1768-1770`) have no counterpart because
//!   [`crate::db`] binds its parameters.
//! * `static int display_nickname` (`1871`) is [`Session::display_nickname`], which the port keeps
//!   per *session* rather than per screen, so the `n` key here also switches the board list.
//! * `mail_message_free`, `editor_data_cleanup` and `mail_compose_to`'s `goto cleanup` ladder are
//!   `Drop` and early returns. The return codes survive as the `i32`s of [`list_display`] and
//!   [`compose_to`], which is all their callers log.
//! * `check_badwords` returning negative — `BWF not loaded` (`bwf.c:131-145`) — cannot happen here,
//!   so its two `check_badwords(…) error` lines (`mail.c:1647`, `mail.c:1745`) have no counterpart, as elsewhere
//!   in the port. `mask` reports only how many words it replaced.

use chrono::TimeZone;

use crate::board::trunc_bytes;
use crate::browse;
use crate::compose;
use crate::db::{self, MailItemRow, MailMessageRow};
use crate::editor::EditorData;
use crate::lml;
use crate::paths::{DATA_MAIL_HELP, MAX_SPLIT_FILE_LINES, MAX_USER_IDLE_TIME, USERNAME_MAX_LEN};
use crate::screen::{self, DisplayCtx, PagerHooks};
use crate::session::{self, Session};
use crate::term::key::{
    CR, KEY_DOWN, KEY_END, KEY_ESC, KEY_F5, KEY_HOME, KEY_LEFT, KEY_NULL, KEY_PGDN, KEY_PGUP,
    KEY_RIGHT, KEY_TIMEOUT, KEY_UP, ctrl, to_upper,
};
use crate::term::{KEY_RESIZE, Terminal};
use crate::text_meta::TextMeta;
use crate::{link_page, privilege, text, userinfo};

/// `MAIL_TITLE_INPUT_MAX_LEN` (`:48`).
const TITLE_INPUT_MAX_LEN: usize = 72;
/// `MAIL_SUBJECT_MAX_CHARS` (`include/mail.h:16`).
const SUBJECT_MAX_CHARS: usize = 80;
/// `MAIL_SUBJECT_BUF_LEN` (`include/mail.h:17`).
const SUBJECT_BUF_LEN: usize = SUBJECT_MAX_CHARS * 4 + 1;
/// `MAIL_PREVIEW_BUF_LEN` (`include/mail.h:19`), and the `raw`/`reply_title` buffer width (`mail.c:194`, `mail.c:1423`).
const PREVIEW_BUF_LEN: usize = 129 * 4 + 1;
/// `sizeof(title_input)` in `mail_compose_to` (`mail.c:1412-1422`).
const TITLE_BUF_LEN: usize = SUBJECT_BUF_LEN + PREVIEW_BUF_LEN + "Re: ".len();
/// The first row the drawer fills, inside `clrline(4, screen_rows - 1)` (`mail.c:593`).
const FIRST_ROW: usize = 4;
/// `MAIL_REFRESH_MIN_INTERVAL` (`mail.c:49`): the quiet period between two `F5` reloads.
const REFRESH_MIN_INTERVAL: i64 = 10;
/// The name column of the list row / the `char name[64]` row buffer (`mail.c:581`).
const NAME_BUF_LEN: usize = 64;
/// `MAIL_FOOTER_COLORS[]` (`mail.c:110-118`), indexed by `mid % 7` (`mail.c:1159`).
const FOOTER_COLORS: [&str; 7] = [
    "\x1b[31m", "\x1b[32m", "\x1b[33m", "\x1b[34m", "\x1b[35m", "\x1b[36m", "\x1b[37m",
];

/// The letters `mail_list_select`'s switch matches bare (`700-823`).
const KEY_LOWER_A: u32 = b'a' as u32;
const KEY_UPPER_A: u32 = b'A' as u32;
const KEY_UPPER_C: u32 = b'C' as u32;
const KEY_LOWER_D: u32 = b'd' as u32;
const KEY_UPPER_D: u32 = b'D' as u32;
const KEY_LOWER_H: u32 = b'h' as u32;
const KEY_UPPER_H: u32 = b'H' as u32;
const KEY_LOWER_J: u32 = b'j' as u32;
const KEY_LOWER_K: u32 = b'k' as u32;
const KEY_LOWER_N: u32 = b'n' as u32;
const KEY_UPPER_P: u32 = b'P' as u32;
const KEY_UPPER_Q: u32 = b'Q' as u32;
const KEY_LOWER_R: u32 = b'r' as u32;
const KEY_UPPER_R: u32 = b'R' as u32;
const KEY_UPPER_T: u32 = b'T' as u32;
const KEY_UPPER_Y: u32 = b'Y' as u32;
const KEY_DOLLAR: u32 = b'$' as u32;
const KEY_CTRL_A: u32 = ctrl(b'A');
const KEY_CTRL_N: u32 = ctrl(b'N');
const KEY_CTRL_P: u32 = ctrl(b'P');
const KEY_CTRL_B: u32 = ctrl(b'B');
const KEY_CTRL_F: u32 = ctrl(b'F');
const KEY_SPACE: u32 = b' ' as u32;

/// `user_online_update`'s argument at `1475`, `1950` and `1264`, and the name
/// [`crate::roster::USER_ACTIONS`] shows beside each.
const ACTION_SEND_MAIL: &str = "SEND_MAIL";
const ACTION_MAIL_LIST: &str = "MAIL_LIST";
const ACTION_VIEW_MAIL: &str = "VIEW_MAIL";

/// `enum mail_box_t` (`:39-44`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MailBox {
    Inbox,
    Sent,
    Reply,
}

/// `enum mail_list_cmd_t` (`:51-67`), less `MAIL_CMD_UNKNOWN`, which is C's `default` arm of the
/// driver switch and unreachable while every command is handled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Cmd {
    Exit,
    Read,
    Reply,
    Delete,
    Refresh,
    ChangePage,
    Redraw,
    Help,
    Compose,
    ScanUnread,
    ChangeName,
    ScanUserBackward,
    ScanUserForward,
    QueryUser,
}

/// `MAIL_ITEM` (`:69-82`), one row of [`db::mail_letters`] or [`db::mail_reply_articles`].
#[derive(Debug, Clone)]
pub struct Item {
    pub mid: i32,
    pub other_uid: i32,
    pub subject: String,
    pub preview: String,
    pub send_dt: i64,
    pub send_ip: String,
    pub is_new: bool,
    pub other_username: String,
    pub other_nickname: String,
    /// Reply box only: the post the notice quotes, which selecting it opens (`:363-366`).
    pub article_aid: i32,
    pub article_sname: String,
}

impl Item {
    /// The row mapping of `mail_list_load` (`:389-405`): a `NULL` text is C's empty string, and in
    /// a letter box the two reply-only columns keep their `memset` defaults.
    fn from_row(row: MailItemRow) -> Item {
        Item {
            mid: row.mid,
            other_uid: row.other_uid,
            subject: row.subject.unwrap_or_default(),
            preview: row.preview.unwrap_or_default(),
            send_dt: row.send_dt.unwrap_or(0),
            send_ip: row.send_ip.unwrap_or_default(),
            is_new: row.is_new,
            other_username: row.other_username.unwrap_or_default(),
            other_nickname: row.other_nickname.unwrap_or_default(),
            article_aid: row.article_aid,
            article_sname: row.article_sname.unwrap_or_default(),
        }
    }
}

/// `MAIL_MESSAGE` (`:93-107`): one letter with both parties resolved. C also keeps `from_uid`, which
/// no reader in `mail.c` consults, so the port leaves it out.
#[derive(Debug, Clone)]
struct Message {
    mid: i32,
    to_uid: i32,
    subject: String,
    content: String,
    send_dt: i64,
    send_ip: String,
    is_new: bool,
    from_username: String,
    from_nickname: String,
    to_username: String,
    to_nickname: String,
}

impl Message {
    fn from_row(row: MailMessageRow) -> Message {
        Message {
            mid: row.mid,
            to_uid: row.to_uid,
            subject: row.subject.unwrap_or_default(),
            // A `NULL` content is the `malloc(1)` of an empty string (`939-950`).
            content: row.content.unwrap_or_default(),
            send_dt: row.send_dt.unwrap_or(0),
            send_ip: row.send_ip.unwrap_or_default(),
            is_new: row.is_new,
            from_username: row.from_username.unwrap_or_default(),
            from_nickname: row.from_nickname.unwrap_or_default(),
            to_username: row.to_username.unwrap_or_default(),
            to_nickname: row.to_nickname.unwrap_or_default(),
        }
    }
}

/// `mail_user_label` (`:140`): the name a letter shows for one party — `已升天用户` when the account
/// is gone, and the nickname in parentheses beside the username when it has one.
fn user_label(username: &str, nickname: &str) -> String {
    let name = if username.is_empty() {
        "已升天用户"
    } else {
        username
    };

    if nickname.is_empty() {
        name.to_string()
    } else {
        format!("{name} ({nickname})")
    }
}

/// `mail_prepare_preview` (`:154`): the body's leading lines as one flat row. Rendered through LML
/// at the caller's width, stripped of control sequences, then every newline and tab becomes a space,
/// because the row it fills is one line tall.
fn prepare_preview(preview: &str, width: i64, mode: impl Into<text::WidthMode>) -> String {
    let mode = mode.into();
    let mut bytes = lml::render(preview.as_bytes(), PREVIEW_BUF_LEN * 4, width, false, mode);
    // `snprintf(dst, dst_size, "%s", rendered)` (`:181`).
    bytes.truncate(PREVIEW_BUF_LEN - 1);
    text::str_filter(&mut bytes, true);
    for byte in &mut bytes {
        if *byte == b'\n' || *byte == b'\t' {
            *byte = b' ';
        }
    }

    String::from_utf8_lossy(&bytes).into_owned()
}

/// `mail_format_title` (`:192`): the title column — `● ` plus the subject, or the preview when a
/// letter has none — cut to `max_width` display cells with an ellipsis when anything was left off.
///
/// The cut is C's `split_line_mode` (`:231`) with control sequences *not* skipped, so a colour
/// sequence already inside `subject` counts against the width exactly as it does there, and a wide
/// character is never halved. The ellipsis goes in when the source still has bytes past the cut and
/// still fits the row (`:252`); the row buffer is `char title_f[LINE_BUFFER_LEN]`, wide enough that
/// the second half of that test always holds.
fn format_title(
    subject: &str,
    preview: &str,
    max_width: i64,
    mode: impl Into<text::WidthMode>,
) -> String {
    let mode = mode.into();
    let raw = if !subject.is_empty() {
        let mut bytes = subject.as_bytes().to_vec();
        bytes.truncate(PREVIEW_BUF_LEN - 1);
        text::str_filter(&mut bytes, true);
        String::from_utf8_lossy(&bytes).into_owned()
    } else {
        prepare_preview(preview, max_width, mode)
    };
    let text = format!("● {raw}");

    let ellipsis_width = text::display_width("……".as_bytes(), false, mode) as i64;
    let avail_width = (max_width - ellipsis_width).max(0) as usize;

    let split = text::split_line(text.as_bytes(), avail_width, false, mode);
    let len = split.bytes.min(text.len());
    let mut out = text[..len].to_string();
    if len < text.len() {
        out.push_str("……");
    }

    out
}

/// `mail_box_title` (`:509`).
fn box_title(mail_box: MailBox) -> &'static str {
    match mail_box {
        MailBox::Inbox => "[收件箱]",
        MailBox::Sent => "[发件箱]",
        MailBox::Reply => "[回复我的文章]",
    }
}

/// `mail_redraw_top` (`:524`).
fn redraw_top(term: &mut Terminal, session: &Session, mail_box: MailBox) {
    screen::show_top(
        term,
        box_title(mail_box),
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );
}

/// `mail_draw_screen` (`:529`): the frame. Its third row names the column the `n` key switches to.
fn draw_screen(term: &mut Terminal, session: &Session, mail_box: MailBox) {
    screen::clearscr(term);
    redraw_top(term, session, mail_box);
    term.moveto(2, 0);
    term.print(
        "返回[\x1b[1;32mESC\x1b[0;37m] 阅读[\x1b[1;32mEnter\x1b[0;37m] \
         回复[\x1b[1;32mR\x1b[0;37m] 删除[\x1b[1;32mD\x1b[0;37m] 刷新[\x1b[1;32mF5\x1b[0;37m] \
         写信[\x1b[1;32mCtrl-P\x1b[0;37m] ",
    );
    term.print(if session.display_nickname {
        "用户名"
    } else {
        "昵称"
    });
    term.print("[\x1b[1;32mn\x1b[0;37m] 帮助[\x1b[1;32mH\x1b[0;37m]");
    term.moveto(3, 0);
    term.print(column_title(mail_box, session.display_nickname));
}

/// The six header variants of `mail_draw_screen` (`:539-571`). The nickname column is four cells
/// wider, which the title column gives back in its trailing padding.
fn column_title(mail_box: MailBox, display_nickname: bool) -> &'static str {
    match (mail_box, display_nickname) {
        (MailBox::Inbox, false) => {
            "\x1b[44;37m  \x1b[1;37m 编  号   发 信 者     日  期  信件标题                                       \x1b[m"
        }
        (MailBox::Inbox, true) => {
            "\x1b[44;37m  \x1b[1;37m 编  号   发信者昵称           日  期  信件标题                               \x1b[m"
        }
        (MailBox::Sent, false) => {
            "\x1b[44;37m  \x1b[1;37m 编  号   收 信 者     日  期  信件标题                                       \x1b[m"
        }
        (MailBox::Sent, true) => {
            "\x1b[44;37m  \x1b[1;37m 编  号   收信者昵称           日  期  信件标题                               \x1b[m"
        }
        (MailBox::Reply, false) => {
            "\x1b[44;37m  \x1b[1;37m 编  号   发 布 者     日  期  信件标题                                       \x1b[m"
        }
        (MailBox::Reply, true) => {
            "\x1b[44;37m  \x1b[1;37m 编  号   发布者昵称           日  期  信件标题                               \x1b[m"
        }
    }
}

/// `mail_list_t` with the page in hand: the locals of `mail_list_display` (`1873-1880`) that
/// outlive one key round.
struct View {
    items: Vec<Item>,
    /// `page_size`.
    page_size: i32,
    /// `page_id`.
    page_id: i32,
    /// `selected_index`: the row *of the current page*, which is why the drawer and the cursor
    /// movement use it directly and the list index needs `index()`.
    selected: i32,
}

impl View {
    fn new(items: Vec<Item>, page_size: i32) -> View {
        View {
            items,
            page_size: page_size.max(1),
            page_id: 0,
            selected: 0,
        }
    }

    /// `mail_page_count` (`:437`).
    fn page_count(&self) -> i32 {
        if self.page_size <= 0 || self.items.is_empty() {
            return 0;
        }

        (self.items.len() as i32 + self.page_size - 1) / self.page_size
    }

    /// `mail_page_rows` (`:447`) for the page the view is on.
    fn page_rows(&self) -> i32 {
        if self.page_size <= 0 || self.page_id < 0 {
            return 0;
        }
        let start = self.page_id as usize * self.page_size as usize;
        if start >= self.items.len() {
            return 0;
        }

        (self.items.len() - start).min(self.page_size as usize) as i32
    }

    /// `mail_clamp_position` (`:467`).
    fn clamp(&mut self) {
        let page_size = self.page_size.max(1);
        let page_count = {
            let count = self.items.len() as i32;
            if count <= 0 {
                0
            } else {
                (count + page_size - 1) / page_size
            }
        };
        if page_count <= 0 {
            self.page_id = 0;
            self.selected = 0;
            return;
        }

        self.page_id = self.page_id.clamp(0, page_count - 1);
        let rows = self.page_rows();
        self.selected = if rows <= 0 {
            0
        } else {
            self.selected.clamp(0, rows - 1)
        };
    }

    /// `page_id * page_size + selected_index`, the absolute index C computes at each of the six
    /// command arms (`1967`, `2026`, `2040`, `2099`, `2163`, `2186`).
    fn index(&self) -> usize {
        self.page_id.max(0) as usize * self.page_size.max(1) as usize
            + self.selected.max(0) as usize
    }

    /// `mail_list_remove` (`:292`), after a delete the database confirmed.
    fn remove(&mut self, index: usize) {
        if index < self.items.len() {
            self.items.remove(index);
        }
    }

    /// `mail_draw_items` (`:574`). C's `selected_index` parameter is `(void)`-discarded (`:591`);
    /// the cursor itself is painted by [`View::select`].
    fn draw_items(&self, term: &mut Terminal, session: &Session, mail_box: MailBox) {
        screen::clrline(term, FIRST_ROW, term.rows() - 1);
        if self.page_size <= 0 {
            return;
        }

        let fixed = term.width_mode();
        let now = session::now();
        let name_width = browse::name_field(session.display_nickname);
        let title_width = 59 - name_width;
        let start = self.page_id.max(0) as usize * self.page_size as usize;
        let rows = self.page_rows().max(0) as usize;

        for (i, item) in self.items[start..start + rows].iter().enumerate() {
            term.moveto(FIRST_ROW + i, 1);
            term.print(&row_line(
                start + i + 1,
                item,
                mail_box,
                session.display_nickname,
                name_width,
                title_width,
                fixed,
                now,
            ));
        }
    }

    /// `mail_list_select` (`:654`). `total_page` is `mail_page_count` and the `item_count` C is
    /// handed at `1955` is this page's row count, which is what makes the up/down wrap turn within
    /// the page.
    async fn select(&mut self, term: &mut Terminal, session: &mut Session, total_page: i32) -> Cmd {
        let old_page_id = self.page_id;
        let mut old_selected = self.selected;
        let rows = self.page_rows();
        let list_rows = term.list_rows() as i32;

        if rows > 0 && self.selected >= 0 {
            term.moveto(FIRST_ROW + self.selected as usize, 1);
            term.print(">");
            let _ = term.flush().await;
        }

        while !session.state.is_exiting() {
            let ch = term.read_key(browse::SELECT_KEY_TIMEOUT).await;

            if ch != KEY_NULL && ch != KEY_TIMEOUT {
                session.last_access_tm = session::now();
                if let Err(e) = session.online_update(None).await {
                    tracing::error!("user_online_update(NULL) error: {e}");
                }
            }

            match ch {
                // C logs the dead connection and shares `Esc`'s return through the fallthrough.
                KEY_NULL => {
                    tracing::debug!("KEY_NULL");
                    return Cmd::Exit;
                }
                KEY_ESC | KEY_LEFT => return Cmd::Exit,
                KEY_TIMEOUT => {
                    if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                        tracing::debug!("User input timeout");
                        return Cmd::Exit;
                    }
                    continue;
                }
                CR | KEY_RIGHT => {
                    if rows > 0 {
                        return Cmd::Read;
                    }
                }
                KEY_LOWER_R | KEY_UPPER_R => {
                    if rows > 0 {
                        return Cmd::Reply;
                    }
                }
                KEY_LOWER_D | KEY_UPPER_D => {
                    if rows > 0 {
                        return Cmd::Delete;
                    }
                }
                KEY_F5 => return Cmd::Refresh,
                KEY_CTRL_P => return Cmd::Compose,
                KEY_LOWER_H | KEY_UPPER_H => return Cmd::Help,
                KEY_CTRL_A => {
                    if rows > 0 {
                        return Cmd::QueryUser;
                    }
                }
                KEY_UPPER_A => {
                    if rows > 0 {
                        return Cmd::ScanUserBackward;
                    }
                }
                KEY_LOWER_A => {
                    if rows > 0 {
                        return Cmd::ScanUserForward;
                    }
                }
                KEY_HOME => {
                    self.page_id = 0;
                    self.selected = 0;
                }
                KEY_UPPER_P | KEY_CTRL_B | KEY_PGUP => {
                    if self.page_id > 0 {
                        self.page_id -= 1;
                        self.selected = list_rows - 1;
                    } else {
                        self.selected = 0;
                    }
                }
                KEY_CTRL_N => {
                    if rows > 0 {
                        return Cmd::ScanUnread;
                    }
                }
                KEY_LOWER_N => return Cmd::ChangeName,
                KEY_CTRL_F | KEY_SPACE | KEY_PGDN => {
                    if self.page_id + 1 < total_page {
                        self.page_id += 1;
                        self.selected = 0;
                    } else if rows > 0 {
                        self.selected = rows - 1;
                    }
                }
                KEY_DOLLAR | KEY_END => {
                    if total_page > 0 {
                        self.page_id = total_page - 1;
                    }
                    self.selected = list_rows - 1;
                }
                KEY_LOWER_K | KEY_UP => {
                    if self.selected <= 0 {
                        if self.page_id > 0 {
                            self.page_id -= 1;
                            self.selected = list_rows - 1;
                        } else if total_page > 0 {
                            // Wrap to the tail of the list.
                            self.page_id = total_page - 1;
                            if rows > 0 {
                                self.selected = list_rows - 1;
                            }
                        }
                    } else {
                        self.selected -= 1;
                    }
                }
                KEY_LOWER_J | KEY_DOWN => {
                    if self.selected + 1 >= rows {
                        if self.page_id + 1 < total_page {
                            self.page_id += 1;
                            self.selected = 0;
                        } else {
                            // Wrap to the head of the list.
                            self.page_id = 0;
                            self.selected = 0;
                        }
                    } else {
                        self.selected += 1;
                    }
                }
                KEY_RESIZE => return Cmd::Redraw,
                _ => {}
            }

            if old_page_id != self.page_id {
                return Cmd::ChangePage;
            }

            // A wrap or an end-of-list jump asks for a screen-sized index while this page may be
            // shorter; keep the cursor on an item that exists on the same page.
            if rows > 0 {
                self.selected = self.selected.clamp(0, rows - 1);
            } else {
                self.selected = 0;
            }

            if rows > 0 && old_selected != self.selected {
                if old_selected >= 0 {
                    term.moveto(FIRST_ROW + old_selected as usize, 1);
                    term.print(" ");
                }
                term.moveto(FIRST_ROW + self.selected as usize, 1);
                term.print(">");
                let _ = term.flush().await;

                old_selected = self.selected;
            }
        }

        Cmd::Exit
    }
}

/// `  %s%7d\033[m%c%c %s%*s %s %s%s\033[m` of `mail_draw_items` (`:640-650`): the sequence number in
/// the list, the unread flag, the name column the `n` key chooses, the date and the title cut to
/// what is left of the 59 cells.
fn row_line(
    seq: usize,
    item: &Item,
    mail_box: MailBox,
    display_nickname: bool,
    name_width: i64,
    title_width: i64,
    mode: impl Into<text::WidthMode>,
    now: i64,
) -> String {
    let mode = mode.into();
    // `:612-626`: a letter with no send time shows no date at all rather than the epoch.
    let str_time = if item.send_dt > 0 {
        browse::row_time(item.send_dt, now)
    } else {
        String::new()
    };

    let chosen = if display_nickname {
        item.other_nickname.as_str()
    } else {
        item.other_username.as_str()
    };
    let name = trunc_bytes(chosen, NAME_BUF_LEN - 1);
    let name = if name.is_empty() {
        "已升天用户".to_string()
    } else {
        name
    };

    // Only the reply box folds the `Re: ` prefixes an article title accumulates (`:632-636`); a
    // letter shows its subject as it was typed.
    let display_subject = match mail_box {
        MailBox::Reply => text::rewrite_reply_title(&item.subject, SUBJECT_BUF_LEN),
        _ => None,
    }
    .unwrap_or_else(|| trunc_bytes(&item.subject, SUBJECT_BUF_LEN - 1));
    let title = format_title(&display_subject, &item.preview, title_width, mode);

    let pad = browse::padding(name_width - text::display_width(name.as_bytes(), true, mode) as i64);

    format!(
        "  {seq:>7}\x1b[m {} {name}{} {str_time} {title}\x1b[m",
        if item.is_new { 'N' } else { ' ' },
        " ".repeat(pad)
    )
}

/// `mail_read_key_handler` (`1070`): the letter's own footer, and the ends of the letter turning
/// into the keys that move to the previous or next one.
struct ReadHooks<'a> {
    session: &'a mut Session,
}

impl PagerHooks for ReadHooks<'_> {
    async fn on_activity(&mut self) {
        Session::record_activity(self.session).await;
    }

    async fn key_handler(&mut self, ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
        match *ch {
            0 => {
                ctx.msg = "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] | \
                           回复[\x1b[32mR\x1b[33m] | \
                           移动[\x1b[32m↑\x1b[33m/\x1b[32m↓\x1b[33m/\x1b[32mPgUp\x1b[33m/\x1b[32mPgDn\x1b[33m] | \
                           帮助[\x1b[32mh\x1b[33m] |"
                    .to_string();
            }
            KEY_UP | KEY_PGUP | KEY_HOME => {
                if ctx.reach_begin {
                    *ch = KEY_UP;
                    return 1;
                }
            }
            KEY_DOWN | KEY_PGDN | KEY_END => {
                if ctx.reach_end {
                    *ch = KEY_DOWN;
                    return 1;
                }
            }
            KEY_LOWER_R | KEY_UPPER_R | KEY_CTRL_A => return 1,
            _ => {}
        }

        0
    }

    fn help_enabled(&mut self) -> bool {
        PagerHooks::help_enabled(self.session)
    }

    fn set_help_enabled(&mut self, enabled: bool) {
        PagerHooks::set_help_enabled(self.session, enabled);
    }

    async fn show_help(&mut self, term: &mut Terminal, help_filename: &str) -> u32 {
        self.session.display_file(term, help_filename, 1).await
    }
}

/// The `发送于` row of `mail_render_message` (`1132-1144`): the local clock and its zone offset,
/// with the literal `UTC` the site has always printed between them and the colon
/// [`text::tz_colon`] puts in the offset. An unset time leaves the field empty, as in C.
fn send_time(send_dt: i64) -> String {
    let Some(moment) = chrono::Local.timestamp_opt(send_dt, 0).single() else {
        return String::new();
    };

    format!(
        "{} (UTC {})",
        moment.format("%Y-%m-%d %H:%M:%S"),
        text::tz_colon(&moment.format("%z").to_string())
    )
}

/// `mail_render_message` (`1111`): header, LML-rendered body and signature footer in one buffer,
/// with its wrapped lines. `None` is C's `-1`/`-2` — the render failing or the buffer holding no
/// line — which [`read_item`] reports as `mail_render_message(mid=%d) error`.
fn render_message(
    msg: &Message,
    session: &Session,
    cols: i64,
    mode: impl Into<text::WidthMode>,
) -> Option<(Vec<u8>, text::Wrapped)> {
    let mode = mode.into();
    let from_label = user_label(&msg.from_username, &msg.from_nickname);
    let to_label = user_label(&msg.to_username, &msg.to_nickname);
    let str_dt = if msg.send_dt > 0 {
        send_time(msg.send_dt)
    } else {
        String::new()
    };

    let header = format!(
        "发件人: {from_label}\n收件人: {to_label}\n标  题: {}\n发送于: {str_dt}\n来  源: {}\n\n",
        if msg.subject.is_empty() {
            "[无]"
        } else {
            &msg.subject
        },
        msg.send_ip
    );
    let footer = format!(
        "\n--\n{}※ 来源: {} https://{} [FROM: {}]\x1b[m\n\n",
        FOOTER_COLORS[if msg.mid >= 0 {
            (msg.mid % 7) as usize
        } else {
            0
        }],
        session.config.bbs_name,
        session.config.bbs_server,
        msg.send_ip
    );

    let rendered = lml::render(
        msg.content.as_bytes(),
        lml::ARTICLE_CONTENT_MAX_LEN,
        cols,
        false,
        mode,
    );

    let mut buf = Vec::with_capacity(header.len() + rendered.len() + footer.len());
    buf.extend_from_slice(header.as_bytes());
    buf.extend_from_slice(&rendered);
    buf.extend_from_slice(footer.as_bytes());

    let lines = text::split_data_lines(
        &buf,
        cols.max(0) as usize,
        true,
        mode,
        MAX_SPLIT_FILE_LINES + 1,
    );
    if lines.count() == 0 {
        return None;
    }

    Some((buf, lines))
}

/// `mail_read_item` (`1212`): load the letter, mark it read, page it, and let the arrow keys at
/// either end walk into the neighbouring row without returning to the list. `1` asks the caller to
/// open the reply composer on the row the cursor ended on; `-1` is any failure.
async fn read_item(
    term: &mut Terminal,
    session: &mut Session,
    items: &mut [Item],
    idx: &mut usize,
    mail_box: MailBox,
) -> i32 {
    if *idx >= items.len() {
        return -1;
    }

    let mut result = 0;
    while !session.state.is_exiting() {
        let mut moved = false;
        let mid = items[*idx].mid;
        let mut msg = match session
            .state
            .db
            .mail_message(mail_box == MailBox::Sent, mid, session.privs.uid)
            .await
        {
            Ok(Some(row)) => Message::from_row(row),
            Ok(None) => {
                screen::clearscr(term);
                term.moveto(1, 1);
                term.print("信件不存在或已被删除");
                screen::press_any_key(term).await;
                return -1;
            }
            Err(e) => {
                tracing::error!("Query mail error: {e}");
                return -1;
            }
        };

        if mail_box != MailBox::Sent && msg.to_uid == session.privs.uid && msg.is_new {
            match session
                .state
                .db
                .mail_mark_read(msg.mid, session.privs.uid)
                .await
            {
                Ok(()) => {
                    msg.is_new = false;
                    items[*idx].is_new = false;
                }
                Err(e) => tracing::error!("mail_mark_read(mid={}) error: {e}", msg.mid),
            }
        }

        if let Err(e) = session.online_update(Some(ACTION_VIEW_MAIL)).await {
            tracing::error!("user_online_update(VIEW_MAIL) error: {e}");
        }

        let mut line_top: i64 = 0;
        let mut line_top_total: i64 = 1;
        let mut display_ret;

        loop {
            let fixed = term.width_mode();
            let Some((buf, lines)) = render_message(&msg, session, term.cols() as i64, fixed)
            else {
                tracing::error!("mail_render_message(mid={}) error", msg.mid);
                return -1;
            };
            let line_total = lines.count() as i64;

            let mut line_start: i64 = 0;
            if line_top > 0 {
                line_start = (line_top * line_total / line_top_total)
                    .min(line_total - 1)
                    .max(0);
            }

            let mut hooks = ReadHooks {
                session: &mut *session,
            };
            display_ret = screen::display_data_ex(
                term,
                &buf,
                &lines,
                0,
                &mut hooks,
                DATA_MAIL_HELP(),
                MAX_USER_IDLE_TIME,
                Some(&mut line_start),
            )
            .await;

            if display_ret == KEY_RESIZE {
                line_top = line_start;
                line_top_total = line_total.max(1);
            }

            if display_ret == KEY_CTRL_A {
                let mut meta = TextMeta::new();
                meta.extract_articles(msg.content.as_bytes());
                link_page::show(term, session, &meta).await;
                line_top = 0;
                line_top_total = 1;
                display_ret = KEY_RESIZE;
            } else if display_ret == KEY_UP {
                if *idx > 0 {
                    *idx -= 1;
                    moved = true;
                    break;
                }
                display_ret = KEY_ESC;
            } else if display_ret == KEY_DOWN {
                if *idx + 1 < items.len() {
                    *idx += 1;
                    moved = true;
                    break;
                }
                display_ret = KEY_ESC;
            }

            if display_ret != KEY_RESIZE || session.state.is_exiting() {
                break;
            }
        }

        if moved {
            continue;
        }

        result = if display_ret == KEY_LOWER_R || display_ret == KEY_UPPER_R {
            1
        } else {
            0
        };
        break;
    }

    result
}

/// `mail_scan_by_user` (`1806`): the next row of the list — wrapping at both ends — whose other
/// party is the user asked for. A resolved uid is matched numerically; the name is compared
/// case-insensitively, which is how a party whose account no longer exists is still found.
/// `None` covers C's `-1` (a list too short, an index off it, no direction) and the `-2` of no
/// match, which the caller treats identically.
fn scan_by_user(
    items: &[Item],
    cur_index: usize,
    direction: i32,
    uid: i32,
    username: &str,
) -> Option<usize> {
    let count = items.len() as i32;
    if items.len() <= 1 || cur_index >= items.len() || direction == 0 {
        return None;
    }

    for i in 1..count {
        let mut j = (cur_index as i32 + if direction > 0 { i } else { -i }) % count;
        if j < 0 {
            j += count;
        }

        let item = &items[j as usize];
        if (uid > 0 && item.other_uid == uid)
            || (uid <= 0 && item.other_username.eq_ignore_ascii_case(username))
        {
            return Some(j as usize);
        }
    }

    None
}

/// `mail_open_reply_article` (`1836`): `1` when the board took the screen, `-1` when the display
/// refused, `0` when there is nothing to open. A notice whose article has left the pool has no
/// board name either, which is the second `return 0`.
async fn open_reply_article(term: &mut Terminal, session: &mut Session, item: &Item) -> i32 {
    if item.article_aid <= 0 {
        return 0;
    }

    let mut sname = item.article_sname.clone();
    if sname.is_empty() {
        let board = session.state.board();
        if let Some(article) = board.article_by_aid(item.article_aid) {
            if let Some(section) = board.section(article.sid) {
                sname = section.sname.clone();
            }
        }
    }
    if sname.is_empty() {
        return 0;
    }

    match browse::Listing::run(term, session, &sname, item.article_aid).await {
        Ok(()) => 1,
        Err(_) => -1,
    }
}

/// `mail_list_load` (`:307`) and `mail_list_reload`'s fresh load (`:420`): the rows, or `None` when
/// the query refused. C prints 读取信件列表失败 only on the first load, so that stays here.
async fn load(session: &mut Session, mail_box: MailBox) -> Result<Vec<Item>, sqlx::Error> {
    let rows = match mail_box {
        MailBox::Reply => {
            session
                .state
                .db
                .mail_reply_articles(session.privs.uid)
                .await
        }
        box_kind => {
            session
                .state
                .db
                .mail_letters(box_kind == MailBox::Sent, session.privs.uid)
                .await
        }
    };

    Ok(rows?.into_iter().map(Item::from_row).collect())
}

/// The `%d` of C's two `box` log arguments (`1898`, `1913`, and `mail_message_load`'s at `1576`).
fn box_index(mail_box: MailBox) -> i32 {
    match mail_box {
        MailBox::Inbox => 0,
        MailBox::Sent => 1,
        MailBox::Reply => 2,
    }
}

/// `MAIL_CMD_QUERY_USER` (`2157-2182`): the profile of the party of the selected row.
async fn query_user(term: &mut Terminal, session: &mut Session, uid: i32) {
    // C tells a uid that is not in the pool (`ret == 0`) from a shared-memory lock it could not
    // take (`ret < 0`, which leaves the list). The port's roster always loads, so one miss is all
    // one screen can mean, exactly as in `browse`'s `SelectCmd::QueryUser`.
    let roster = session.state.roster();
    match roster.by_uid(uid) {
        None => {
            screen::clearscr(term);
            term.moveto(1, 1);
            term.print("该用户已升天");
            screen::press_any_key(term).await;
        }
        Some(user) => userinfo::user_info_display(term, session, user).await,
    }
}

/// `MAIL_CMD_SCAN_USER_*` (`2092-2156`): type over the current row's party, then jump the page to
/// the next letter with them.
async fn scan_user(
    term: &mut Terminal,
    session: &mut Session,
    view: &mut View,
    mail_box: MailBox,
    direction: i32,
) {
    let cur_index = view.index();
    let mut username: Vec<u8> = view
        .items
        .get(cur_index)
        .map(|item| trunc_bytes(&item.other_username, USERNAME_MAX_LEN).into_bytes())
        .unwrap_or_default();

    term.moveto(term.rows(), 1);
    term.clrtoeol();
    let typed = screen::get_data(
        term,
        term.rows(),
        1,
        if direction == 1 {
            "↓搜寻用户: "
        } else {
            "↑搜寻用户: "
        },
        &username,
        USERNAME_MAX_LEN + 1,
        USERNAME_MAX_LEN,
        MAX_USER_IDLE_TIME,
    )
    .await;
    draw_screen(term, session, mail_box);

    // A cancel returns the buffer untouched and a timeout the empty one (`get_data`'s `None`), both
    // of which C reads as no target (`2115-2118`).
    let Some(typed) = typed else { return };
    username = typed;
    if username.is_empty() {
        return;
    }
    let username = String::from_utf8_lossy(&username).into_owned();
    if !browse::valid_username(&username) {
        return;
    }

    let uid = session
        .state
        .roster()
        .by_username_prefix(&username, 1)
        .first()
        .map_or(0, |user| user.uid);

    let Some(target) = scan_by_user(&view.items, cur_index, direction, uid, &username) else {
        return;
    };
    if term.list_rows() as i32 != view.page_size {
        view.page_size = (term.list_rows() as i32).max(1);
    }
    view.page_id = target as i32 / view.page_size;
    view.selected = target as i32 % view.page_size;
}

/// `mail_list_display` (`1869`). C's return goes into a `log_error` in `menu_proc.c`, which is why
/// the port hands back the same code and lets the caller name the command.
pub async fn list_display(term: &mut Terminal, session: &mut Session, mail_box: MailBox) -> i32 {
    if session.privs.uid == 0 {
        refuse(term, "请先登录").await;
        return 0;
    }

    // C's `-1` here is a shared segment it could not lock; the port's map always answers, so the
    // `user_mail_notify_sync(box=%d) error` line has no counterpart.
    session.mail_notify_sync(mail_box == MailBox::Inbox, mail_box == MailBox::Reply);

    let items = match load(session, mail_box).await {
        Ok(items) => items,
        Err(e) => {
            tracing::error!("Query mail list error: {e}");
            refuse(term, "读取信件列表失败").await;
            return -1;
        }
    };

    let mut view = View::new(items, term.list_rows() as i32);
    let mut last_refresh_tm = 0i64;
    draw_screen(term, session, mail_box);

    while !session.state.is_exiting() {
        // `1918-1932`: the window may have changed while the pager, the board or the profile owned
        // the display; rebuild the grid around the absolute row the cursor is on.
        if term.list_rows() as i32 != view.page_size {
            let pos = view.page_id * view.page_size + view.selected;
            view.page_size = (term.list_rows() as i32).max(1);
            view.page_id = pos / view.page_size;
            view.selected = pos % view.page_size;
        }

        view.clamp();
        let page_count = view.page_count();
        let mut rows = view.page_rows();
        if rows <= 0 {
            view.selected = 0;
            rows = 0;
        }

        view.draw_items(term, session, mail_box);
        screen::show_bottom(
            term,
            &format!(
                "\x1b[33m[第\x1b[36m{}\x1b[33m/\x1b[36m{}\x1b[33m页] 共\x1b[36m{}\x1b[33m封",
                view.page_id + 1,
                page_count.max(1),
                view.items.len()
            ),
            &session.username,
            session.login_tm,
        );
        let _ = term.flush().await;

        if let Err(e) = session.online_update(Some(ACTION_MAIL_LIST)).await {
            tracing::error!("user_online_update(MAIL_LIST) error: {e}");
        }

        let cmd = view.select(term, session, page_count).await;
        match cmd {
            Cmd::Exit => return 0,
            Cmd::ChangePage => view.clamp(),
            Cmd::Read => {
                if rows > 0 {
                    let mut idx = view.index();
                    let mid = view.items[idx].mid;
                    if mail_box == MailBox::Reply {
                        let mut item = view.items[idx].clone();
                        if item.is_new {
                            match session
                                .state
                                .db
                                .mail_mark_read(item.mid, session.privs.uid)
                                .await
                            {
                                Ok(()) => {
                                    item.is_new = false;
                                    view.items[idx].is_new = false;
                                }
                                Err(e) => {
                                    tracing::error!("mail_mark_read(mid={}) error: {e}", item.mid)
                                }
                            }
                        }
                        if open_reply_article(term, session, &item).await <= 0 {
                            refuse(term, "对应文章不存在或已被删除").await;
                        }
                        draw_screen(term, session, mail_box);
                    } else {
                        let read_ret =
                            read_item(term, session, &mut view.items, &mut idx, mail_box).await;
                        if read_ret >= 0 {
                            view.page_id = idx as i32 / view.page_size;
                            view.selected = idx as i32 % view.page_size;
                            draw_screen(term, session, mail_box);
                            if read_ret > 0 {
                                let item = view.items[idx].clone();
                                if compose_to(term, session, item.other_uid, Some(&item), mail_box)
                                    .await
                                    < 0
                                {
                                    tracing::error!(
                                        "mail_compose_to(uid={}) error",
                                        item.other_uid
                                    );
                                }
                                draw_screen(term, session, mail_box);
                            }
                        } else {
                            tracing::error!("mail_read_item(mid={mid}) error");
                            draw_screen(term, session, mail_box);
                        }
                    }
                }
            }
            Cmd::Reply => {
                if rows > 0 {
                    let item = view.items[view.index()].clone();
                    if compose_to(term, session, item.other_uid, Some(&item), mail_box).await < 0 {
                        tracing::error!("mail_compose_to(uid={}) error", item.other_uid);
                    }
                    draw_screen(term, session, mail_box);
                }
            }
            Cmd::Delete => {
                if rows > 0 {
                    let idx = view.index();
                    let mid = view.items[idx].mid;
                    term.moveto(1, 0);
                    term.clrtoeol();
                    let answer = screen::get_data(
                        term,
                        1,
                        1,
                        "确定删除这封信件吗[y/N]? ",
                        b"N",
                        2,
                        1,
                        MAX_USER_IDLE_TIME,
                    )
                    .await
                    .unwrap_or_else(|| b"N".to_vec());

                    if to_upper(u32::from(answer.first().copied().unwrap_or(b'N'))) == KEY_UPPER_Y {
                        match session
                            .state
                            .db
                            .mail_mark_deleted(mail_box == MailBox::Sent, mid, session.privs.uid)
                            .await
                        {
                            Ok(_) => view.remove(idx),
                            Err(e) => tracing::error!("mail_mark_deleted(mid={mid}) error: {e}"),
                        }
                    }
                    redraw_top(term, session, mail_box);
                }
            }
            Cmd::Refresh => {
                // `mail.c:2061-2080`: a throttled F5 does nothing at all, and the stamp is
                // armed before the reload, so a failed one also waits out the interval.
                let now = session::now();
                if now - last_refresh_tm < REFRESH_MIN_INTERVAL {
                    continue;
                }
                last_refresh_tm = now;
                match load(session, mail_box).await {
                    Ok(items) => view.items = items,
                    Err(e) => {
                        tracing::error!("mail_list_reload(box={}) error: {e}", box_index(mail_box))
                    }
                }
                view.clamp();
                draw_screen(term, session, mail_box);
            }
            Cmd::Redraw => {
                // `2072-2078`: no usable window means leaving the box, not redrawing it.
                if screen::screen_wait_min_size(term).await < 0 {
                    return 0;
                }
                draw_screen(term, session, mail_box);
            }
            Cmd::Help => {
                session.display_file(term, DATA_MAIL_HELP(), 1).await;
                draw_screen(term, session, mail_box);
            }
            Cmd::Compose => {
                if compose_to(term, session, 0, None, mail_box).await < 0 {
                    tracing::error!("mail_compose_to() error");
                }
                draw_screen(term, session, mail_box);
            }
            Cmd::ChangeName => {
                session.display_nickname = !session.display_nickname;
                draw_screen(term, session, mail_box);
            }
            Cmd::ScanUserBackward => {
                if rows > 0 {
                    scan_user(term, session, &mut view, mail_box, -1).await;
                }
            }
            Cmd::ScanUserForward => {
                if rows > 0 {
                    scan_user(term, session, &mut view, mail_box, 1).await;
                }
            }
            Cmd::QueryUser => {
                if rows > 0 {
                    let uid = view.items[view.index()].other_uid;
                    query_user(term, session, uid).await;
                    draw_screen(term, session, mail_box);
                }
            }
            Cmd::ScanUnread => {
                // Forward, wrapping through the whole list, and only in the inbox: the sent box has
                // nothing unread in it by construction (`2184-2209`).
                if mail_box == MailBox::Inbox && !view.items.is_empty() {
                    let cur = view.index() as i32;
                    let count = view.items.len() as i32;
                    for i in 1..count {
                        let j = (cur + i) % count;
                        if view.items[j as usize].is_new {
                            view.page_id = j / view.page_size;
                            view.selected = j % view.page_size;
                            break;
                        }
                    }
                }
            }
        }
    }

    0
}

/// The one-line notices of the compose path and of the list driver, each followed by a key.
async fn refuse(term: &mut Terminal, msg: &str) {
    screen::clearscr(term);
    term.moveto(1, 1);
    term.print(msg);
    screen::press_any_key(term).await;
}

/// C's space trim of `mail_compose_to` (`1539-1543`, `1637-1641`): the ASCII space only, since a
/// full-width one is a different byte sequence and part of what the reader typed.
fn trim_spaces(bytes: &[u8]) -> &[u8] {
    let start = bytes.iter().position(|&b| b != b' ').unwrap_or(bytes.len());
    let end = bytes
        .iter()
        .rposition(|&b| b != b' ')
        .map_or(start, |p| p + 1);

    &bytes[start..end]
}

/// `mail_compose_to` (`1412`): resolve the recipient, set the title, edit, send. `1` is a letter
/// that reached the database, `0` a refusal or a cancel, `-1` a failure its caller logs.
///
/// The reply item, when there is one, supplies both the title's `Re: ` prefix and the text quoted
/// into the editor; `Q` switches that quote between the last 20 lines and the whole letter.
pub async fn compose_to(
    term: &mut Terminal,
    session: &mut Session,
    to_uid: i32,
    p_reply: Option<&Item>,
    mail_box: MailBox,
) -> i32 {
    if session.privs.uid == 0 {
        refuse(term, "没有登录").await;
        return 0;
    }

    if !session.privs.checkpriv(0, privilege::S_MSG) {
        refuse(term, "没有权限").await;
        return 0;
    }

    // The site account is refused before its name is looked up, so the refusal cannot confirm what
    // an unknown uid is, and again after, in case the search resolved to it.
    if to_uid > 0 && to_uid == session.config.sys_id {
        refuse(term, "没有权限").await;
        return 0;
    }

    if let Err(e) = session.online_update(Some(ACTION_SEND_MAIL)).await {
        tracing::error!("user_online_update(SEND_MAIL) error: {e}");
    }

    let mut to_uid = to_uid;
    if to_uid <= 0 {
        match userinfo::search_select(term, session).await {
            Err(()) => {
                tracing::error!("user_list_search_select() error");
                return -1;
            }
            Ok(None) => return 0,
            Ok(Some(uid)) => to_uid = uid,
        }
    }

    let recipient = match session.state.db.mail_recipient(to_uid).await {
        Ok(Some(row)) => row,
        Ok(None) => {
            refuse(term, "收件人不存在").await;
            return 0;
        }
        Err(e) => {
            tracing::error!("mail_lookup_recipient_by_uid(uid={to_uid}) error: {e}");
            refuse(term, "收件人不存在").await;
            return 0;
        }
    };
    let resolved_uid = recipient.uid;
    let to_username = recipient.username.unwrap_or_default();
    let to_nickname = recipient.nickname.unwrap_or_default();

    if resolved_uid == session.config.sys_id {
        refuse(term, "没有权限").await;
        return 0;
    }

    let recipient_label = user_label(&to_username, &to_nickname);

    let fixed = term.width_mode();
    let cols = term.cols() as i64;
    let mut subject = String::new();
    let mut title_input: Vec<u8> = Vec::new();
    if let Some(reply) = p_reply {
        let base_title = if reply.subject.is_empty() {
            let preview = prepare_preview(&reply.preview, TITLE_INPUT_MAX_LEN as i64, fixed);
            let trimmed = trim_spaces(preview.as_bytes());
            String::from_utf8_lossy(trimmed).into_owned()
        } else {
            reply.subject.clone()
        };

        let titled = format!("Re: {base_title}");
        let split = text::split_line(titled.as_bytes(), TITLE_INPUT_MAX_LEN, false, fixed);
        title_input = titled.as_bytes()[..split.bytes.min(titled.len())].to_vec();
    }

    // The text to quote, loaded once: what `Q` switches between is the *whole* letter, so the
    // rendered source stays for the life of the composer.
    let mut quote_buf: Vec<u8> = Vec::new();
    let mut quote_label = String::new();
    let mut quote_available = false;
    if let Some(reply) = p_reply {
        match session
            .state
            .db
            .mail_message(mail_box == MailBox::Sent, reply.mid, session.privs.uid)
            .await
        {
            Ok(Some(row)) => {
                let msg = Message::from_row(row);
                quote_buf = compose::quote_render(
                    msg.content.as_bytes(),
                    lml::ARTICLE_CONTENT_MAX_LEN,
                    fixed,
                );
                quote_label = user_label(&msg.from_username, &msg.from_nickname);
                quote_available = true;
            }
            Ok(None) => {}
            Err(e) => tracing::error!(
                "mail_message_load(box={}, mid={}) error: {e}",
                box_index(mail_box),
                reply.mid
            ),
        }
    }

    let mut data: Option<EditorData> = None;
    let mut full_quote = false;
    let mut ch: u32 = KEY_UPPER_T;

    while !session.state.is_exiting() {
        screen::clearscr(term);
        if quote_available {
            term.moveto(term.rows() - 3, 1);
            term.print(&format!("写信给 {recipient_label}"));
            term.moveto(term.rows() - 2, 1);
            term.print(&format!(
                "引用模式: {}",
                if full_quote { "完整" } else { "精简" }
            ));
        } else {
            term.moveto(term.rows() - 2, 1);
            term.print(&format!("写信给 {recipient_label}"));
        }
        term.moveto(term.rows() - 1, 1);
        term.print(&format!(
            "标题: {}",
            if subject.is_empty() {
                "[无]"
            } else {
                &subject
            }
        ));

        if to_upper(ch) != KEY_UPPER_T {
            term.moveto(term.rows(), 1);
            if quote_available && data.is_none() {
                term.print("\x1b[1;32mT\x1b[m改标题, \x1b[1;32mC\x1b[m取消, \x1b[1;32mQ\x1b[m");
                term.print(if full_quote {
                    "精简引用"
                } else {
                    "完整引用"
                });
                term.print(", \x1b[1;32mEnter\x1b[m继续: ");
            } else {
                term.print(
                    "\x1b[1;32mT\x1b[m改标题, \x1b[1;32mC\x1b[m取消, \x1b[1;32mEnter\x1b[m继续: ",
                );
            }
            let _ = term.flush().await;
            ch = 0;
        }

        loop {
            if session.state.is_exiting() {
                return 0;
            }
            if ch == KEY_RESIZE {
                ch = 0;
                break;
            }

            match to_upper(ch) {
                KEY_NULL | KEY_TIMEOUT => return 0,
                KEY_UPPER_C => {
                    refuse(term, "取消...").await;
                    return 0;
                }
                KEY_UPPER_T => {
                    let (typed, resized) = screen::get_data_ex(
                        term,
                        term.rows(),
                        1,
                        "标题: ",
                        &title_input,
                        TITLE_BUF_LEN,
                        TITLE_INPUT_MAX_LEN,
                        MAX_USER_IDLE_TIME,
                    )
                    .await;
                    let Some(typed) = typed else {
                        return 0;
                    };
                    title_input = typed;
                    if resized {
                        ch = KEY_UPPER_T;
                        break;
                    }

                    let mut typed = trim_spaces(&title_input).to_vec();
                    if typed.is_empty() {
                        subject.clear();
                    } else if session.state.badwords().mask(&mut typed, b'*') > 0 {
                        // The masked text stays in the buffer and the title is asked for again.
                        title_input = typed;
                        continue;
                    } else {
                        subject =
                            trunc_bytes(&String::from_utf8_lossy(&typed), SUBJECT_BUF_LEN - 1);
                        title_input = subject.as_bytes().to_vec();
                    }
                    ch = 0;
                    break;
                }
                KEY_UPPER_Q => {
                    if data.is_some() || !quote_available {
                        ch = term.read_key_wait(MAX_USER_IDLE_TIME).await;
                        continue;
                    }
                    full_quote = !full_quote;
                    break;
                }
                CR => break,
                _ => ch = term.read_key_wait(MAX_USER_IDLE_TIME).await,
            }
        }

        if ch != CR {
            continue;
        }

        if data.is_none() {
            let content = if quote_available {
                match compose::quote_build(
                    &quote_buf,
                    &quote_label,
                    full_quote,
                    lml::ARTICLE_CONTENT_MAX_LEN,
                    fixed,
                ) {
                    Some(built) => built,
                    None => {
                        tracing::error!("Format quoted mail error");
                        return -1;
                    }
                }
            } else {
                Vec::new()
            };

            data = Some(EditorData::load(&content, fixed, cols as usize));
        }

        let editor = data
            .as_mut()
            .expect("created on this pass or an earlier one");
        match compose::editor_loop(
            term,
            session,
            editor,
            "(S)发送, (C)取消, (T)更改标题 or (E)再编辑? [S]: ",
        )
        .await
        {
            compose::Outcome::Title => {
                ch = KEY_UPPER_T;
                continue;
            }
            compose::Outcome::Send => break,
            _ => return 0,
        }
    }

    if session.state.is_exiting() {
        return 0;
    }

    let Some(mut content) = data
        .as_ref()
        .and_then(|data| data.save(lml::ARTICLE_CONTENT_MAX_LEN))
    else {
        tracing::error!("editor_data_save() error");
        return -1;
    };
    session.state.badwords().mask(&mut content, b'*');

    if let Err(e) = db::insert_letter(
        &session.state.db,
        session.privs.uid,
        resolved_uid,
        &subject,
        &String::from_utf8_lossy(&content),
        &session.hostaddr,
    )
    .await
    {
        tracing::error!("Insert mail error: {e}");
        return -1;
    }

    refuse(term, "信件发送完成").await;
    1
}

/// `mail_inbox_view` (`2218`).
pub async fn inbox_view(term: &mut Terminal, session: &mut Session) -> i32 {
    list_display(term, session, MailBox::Inbox).await
}

/// `mail_sent_view` (`2223`).
pub async fn sent_view(term: &mut Terminal, session: &mut Session) -> i32 {
    list_display(term, session, MailBox::Sent).await
}

/// `mail_reply_articles_view` (`2228`).
pub async fn reply_articles_view(term: &mut Terminal, session: &mut Session) -> i32 {
    list_display(term, session, MailBox::Reply).await
}

/// `mail_compose_view` (`2233`): the composer alone, addressed to nobody yet.
pub async fn compose_view(term: &mut Terminal, session: &mut Session) -> i32 {
    compose_to(term, session, 0, None, MailBox::Inbox).await
}

/// `mail_compose_to_user` (`2238`), reached from the user roster.
pub async fn compose_to_user(term: &mut Terminal, session: &mut Session, uid: i32) -> i32 {
    compose_to(term, session, uid, None, MailBox::Inbox).await
}

#[cfg(test)]
#[path = "../tests/test_mail.rs"]
mod tests;
