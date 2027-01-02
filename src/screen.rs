/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Screen primitives ported from `src/screen.c`: cursor control, the pager, the header
//! and footer rows, and the two line editors.
//!
//! Output is byte-faithful where the original has quirks callers depend on: zero-based
//! `moveto` columns, `%*s` widths that can go negative, the pager's bare `\n` instead of
//! a scroll sequence, and the double column charge when deleting a wide character.

use std::time::Duration;

use chrono::{Datelike, Timelike};

use crate::paths::{
    DATA_READER_HELP, LINE_BUFFER_LEN, MAX_SPLIT_FILE_LINES, MAX_USER_IDLE_TIME, SCREEN_COLS,
};
use crate::term::key::{
    self, BACKSPACE, CR, KEY_DEL, KEY_DOWN, KEY_END, KEY_ESC, KEY_HOME, KEY_LEFT, KEY_NULL,
    KEY_PGDN, KEY_PGUP, KEY_RIGHT, KEY_SPACE, KEY_TIMEOUT, KEY_UP,
};
use crate::term::{KEY_RESIZE, Terminal, truncate_cells};
use crate::text;
use crate::text_meta::TextMeta;

pub const CTRL_SEQ_CLR_LINE: &str = "\x1b[K";

/// `MSG_EXT_MAX_LEN` from `include/screen.h`.
pub const MSG_EXT_MAX_LEN: usize = 400;

/// The pager's help key.
const KEY_HELP: u32 = b'h' as u32;

/// `Ctrl('A')`, the link-page key the file, article and mail pagers share.
pub const KEY_CTRL_A: u32 = key::ctrl(b'A');

/// `show_top` charges half of each field buffer as its width budget (`screen.c:39-41`). The middle
/// grew from 40 bytes to 44 in v1.14 so the longest blink, `[有新的信件/文章回复]`, is not cut twice
/// over.
const TOP_LEFT_CELLS: usize = 40;
const TOP_MIDDLE_CELLS: usize = 22;
const TOP_RIGHT_CELLS: usize = 40;

const SCREEN_BEGIN_ROW: i32 = 1;

/// `%*s` with an empty argument: the field's padding. C's `printf` takes a negative width as
/// a `-` flag followed by the same positive width, so `-6` prints six spaces, exactly as
/// [`crate::browse::padding`] already does for the board rows. The status rows, which C wraps
/// in `MAX(0, …)`, clamp their own gaps where they call this.
fn spaces(width: i64) -> String {
    " ".repeat(width.unsigned_abs() as usize)
}

/// `clrline`.
pub fn clrline(term: &mut Terminal, line_begin: usize, line_end: usize) {
    for i in line_begin..=line_end {
        term.moveto(i, 0);
        term.print(CTRL_SEQ_CLR_LINE);
    }
}

/// `clrregion` (`screen.c:90-104`): blank `line_begin..=line_end` with one Delete Line.
/// `line_end` is the bottom row of the active DECSTBM region, which is what bounds the blanking:
/// unlike [`clrtobot`] this cannot reach the row below the region, and unlike [`clrline`] it costs
/// one sequence no matter how many rows it clears.
pub fn clrregion(term: &mut Terminal, line_begin: i64, line_end: i64) {
    let lines = line_end - line_begin + 1;
    if lines <= 0 {
        return;
    }

    term.moveto_signed(line_begin as i32, 0);
    term.print(&format!("\x1b[{lines}M"));
}

/// `clrtobot`.
pub fn clrtobot(term: &mut Terminal, line_begin: usize) {
    term.moveto(line_begin, 0);
    term.print("\x1b[J");
    term.moveto(line_begin, 0);
}

/// `clearscr`.
pub fn clearscr(term: &mut Terminal) {
    term.print("\x1b[2J");
    term.moveto(1, 1);
}

/// `feature_unavailable` (`menu_proc.c:76-86`): the notice a gated handler shows when the
/// configured backend does not offer the feature. C's callers all return `REDRAW` after it,
/// so each one re-draws whatever screen it came from once this returns.
pub async fn feature_unavailable(term: &mut Terminal) {
    clearscr(term);
    term.moveto(1, 1);
    term.print("该功能在当前后台模式下不可用");
    let _ = term.flush().await;
    press_any_key(term).await;
}

/// `screen_wait_min_size` (`screen.c:118-138`): park the reader on the "window too small" page
/// until the client reports a usable size. `-1` is C's disconnect or daemon shutdown.
pub async fn screen_wait_min_size(term: &mut Terminal) -> i32 {
    while !term.is_exiting() && term.too_small() {
        clearscr(term);
        term.moveto(1, 0);
        term.print("\x1b[1;33m终端窗口过小\x1b[m\r\n请调整到至少 80x24，调整后按任意键继续...");
        let _ = term.flush().await;

        // `igetch_t(60)`: resizes that leave the window too small keep waiting on the same
        // notice; any other key returns to the outer condition, which repaints if still small.
        loop {
            let ch = term.read_key_wait(60).await;
            if ch == KEY_NULL {
                return -1;
            }
            if !(ch == KEY_RESIZE && term.too_small()) {
                break;
            }
        }
    }
    if term.is_exiting() { -1 } else { 0 }
}

/// `press_any_key`.
pub async fn press_any_key(term: &mut Terminal) -> u32 {
    press_any_key_ex(
        term,
        "                           \x1b[1;33m按任意键继续...\x1b[m",
        60,
    )
    .await
}

/// `press_any_key_ex`.
pub async fn press_any_key_ex(term: &mut Terminal, msg: &str, sec: u64) -> u32 {
    term.moveto(term.rows(), 0);
    term.clrtoeol();
    term.print(msg);
    press_any_key_no_prompt(term, sec).await
}

/// `press_any_key_no_prompt`: repeats while `igetch` reports "no key yet".
pub async fn press_any_key_no_prompt(term: &mut Terminal, sec: u64) -> u32 {
    let begin = std::time::Instant::now();
    term.reset_input().await;

    let mut ch = term.read_key_wait(sec).await;
    while ch == key::KEY_RETRY && begin.elapsed().as_secs() < 60 {
        let elapsed = begin.elapsed().as_secs();
        ch = term.read_key_wait(sec.saturating_sub(elapsed)).await;
    }
    ch
}

/// `show_top`: the blue status row with left, middle and right fields.
///
/// `mail_notify` is `BBS_mail_notify_flags`, which C read from the process global: an unread letter
/// replaces the middle field with a blinking notice, whatever the screen had wanted to print there
/// (`screen.c:1143-1160`).
pub fn show_top(term: &mut Terminal, left: &str, middle: &str, right: &str, mail_notify: u32) {
    let width = term.width_mode();
    let cols = term.cols() as i64;

    let mut middle_prefix = "";
    let mut middle_suffix = "";
    let mut middle_src = middle;
    if mail_notify & (crate::session::MAIL_NOTIFY_MAIL | crate::session::MAIL_NOTIFY_REPLY) != 0 {
        middle_src = match (
            mail_notify & crate::session::MAIL_NOTIFY_MAIL != 0,
            mail_notify & crate::session::MAIL_NOTIFY_REPLY != 0,
        ) {
            (true, true) => "[有新的信件/文章回复]",
            (false, true) => "[有新的文章回复]",
            _ => "[有新的信件]",
        };
        middle_prefix = "\x1b[5m";
        middle_suffix = "\x1b[m\x1b[1;44m";
    }

    // The left and middle widths are measured on the copy that gets printed — `strncpy`'d into the
    // field buffer and then cut to half of it — while the right one is still measured on the raw
    // string (`screen.c:1162-1176`), so an over-long date mis-pads the row.
    let left_printed = truncate_cells(left, TOP_LEFT_CELLS, width);
    let left_len = text::display_width(left_printed.as_bytes(), true, width) as i64;
    let middle_printed = truncate_cells(middle_src, TOP_MIDDLE_CELLS, width);
    let middle_len = text::display_width(middle_printed.as_bytes(), true, width) as i64;
    let right_printed = truncate_cells(right, TOP_RIGHT_CELLS, width);
    let right_len = text::display_width(right.as_bytes(), true, width) as i64;

    // At 80 columns the left half keeps its classic 44 columns and the right half the rest;
    // wider terminals scale the split so the date on the right stays near the edge
    // (`screen.c:1179`). Both gaps are `MAX(0, …)` there (`1184-1186`), so an over-long
    // field eats its own padding instead of pushing the next one off the row.
    let left_width = 44 * cols / 80;

    term.moveto(1, 0);
    term.clrtoeol();
    term.print(&format!(
        "\x1b[1;44;33m{left}\x1b[37m{gap1}{prefix}{middle}{suffix}\x1b[33m{gap2}{right}\x1b[m",
        left = left_printed,
        gap1 = spaces((left_width - left_len - middle_len).max(0)),
        prefix = middle_prefix,
        middle = middle_printed,
        suffix = middle_suffix,
        gap2 = spaces((cols - left_width - right_len).max(0)),
        right = right_printed,
    ));
}

/// `show_bottom`: clock, message, user name and online time.
pub fn show_bottom(term: &mut Terminal, msg: &str, username: &str, login_tm: i64) {
    let width = term.width_mode();
    let cols = term.cols() as i64;

    let now = chrono::Local::now();
    let str_time = now.format("%m/%d %H:%M %Z").to_string();
    let len_str_time = text::display_width(str_time.as_bytes(), true, width);

    // The message window scales with the terminal; at 80 columns it is the classic 23.
    let msg_cells = (23 * cols / 80).max(1) as usize;
    let msg_printed = truncate_cells(msg, msg_cells, width);
    let len_msg = text::display_width(msg.as_bytes(), true, width);

    let len_username = text::display_width(username.as_bytes(), true, width);

    let uptime = chrono::DateTime::from_timestamp(now.timestamp() - login_tm, 0)
        .map(|dt| dt.naive_utc())
        .unwrap_or_default();
    let days = uptime.ordinal0();
    let str_online = if days > 0 {
        format!(
            "\x1b[36m{days}\x1b[33md \x1b[36m{}\x1b[33m:\x1b[36m{:02}",
            uptime.hour(),
            uptime.minute()
        )
    } else {
        format!(
            "\x1b[36m{}\x1b[33m:\x1b[36m{:02}",
            uptime.hour(),
            uptime.minute()
        )
    };
    let len_online = text::display_width(str_online.as_bytes(), true, width);

    // The fixed decorations take 15 display columns: 时间[ ] 用户[ ][ ]. The gap is
    // `MAX(0, …)` in C (`screen.c:1239`), like the one in `show_top`.
    term.moveto(term.rows(), 0);
    term.clrtoeol();
    term.print(&format!(
        "\x1b[1;44;33m时间[\x1b[36m{time}\x1b[33m]{msg}{gap} \x1b[33m用户[\x1b[36m{user}\x1b[33m][{online}\x1b[33m]\x1b[m",
        time = str_time,
        msg = msg_printed,
        gap = spaces(
            ((cols - 15)
                - len_str_time as i64
                - len_msg as i64
                - len_username as i64
                - len_online as i64)
                .max(0)
        ),
        user = username,
        online = str_online,
    ));
}

/// `DISPLAY_CTX`: what the pager reports to its key handler.
#[derive(Debug, Clone, Default)]
pub struct DisplayCtx {
    pub reach_begin: bool,
    pub reach_end: bool,
    pub line_top: i64,
    pub line_bottom: i64,
    pub msg: String,
}

/// Session services the pager needs, implemented by `session::Session`.
// Generic over the hook type, so `Send` inference on these futures still works.
#[allow(async_fn_in_trait)]
pub trait PagerHooks {
    /// `user_online_update(NULL)` plus the last-access timestamp.
    async fn on_activity(&mut self);

    /// `display_data_key_handler`: may rewrite `ch` or fill `ctx.msg`; non-zero stops.
    async fn key_handler(&mut self, ch: &mut u32, ctx: &mut DisplayCtx) -> i32;

    /// The `show_help` flag, shared across nested pagers the way the static was.
    fn help_enabled(&mut self) -> bool;

    fn set_help_enabled(&mut self, enabled: bool);

    /// `display_file(help_filename, 1)`. The pager hands its own terminal over, because the
    /// hooks live on the session, which cannot also own it.
    async fn show_help(&mut self, term: &mut Terminal, help_filename: &str) -> u32;

    /// `link_page_show` from [`display_file`]'s `Ctrl-A` (`screen.c:1147-1162`): the table of
    /// the `[article N]` links the text mentions. `Some(line)` is the top line the file pager
    /// resumes at (C's `display_file_top_line`); `None` keeps the line it had.
    async fn link_page(&mut self, term: &mut Terminal, meta: &TextMeta) -> Option<i64> {
        let _ = (term, meta);
        None
    }
}

/// `display_data`: page through pre-wrapped lines, returning the key that left.
pub async fn display_data<H: PagerHooks + ?Sized>(
    term: &mut Terminal,
    data: &[u8],
    lines: &text::Wrapped,
    eof_exit: i32,
    hooks: &mut H,
    help_filename: &str,
    idle_limit: u64,
) -> u32 {
    display_data_ex(
        term,
        data,
        lines,
        eof_exit,
        hooks,
        help_filename,
        idle_limit,
        None,
    )
    .await
}

/// `display_data_ex` (`screen.c:756-1041`): the pager with an optional resume line.
///
/// On entry `line_start` names the line to put on top — C's `*p_line_start` — and a
/// [`KEY_RESIZE`] leaves the line that was on top there before returning, so the caller can
/// redraw at the new grid without losing the reader's place.
#[allow(clippy::too_many_arguments)]
pub async fn display_data_ex<H: PagerHooks + ?Sized>(
    term: &mut Terminal,
    data: &[u8],
    lines: &text::Wrapped,
    eof_exit: i32,
    hooks: &mut H,
    help_filename: &str,
    idle_limit: u64,
    line_start: Option<&mut i64>,
) -> u32 {
    // A narrower client would wrap every pre-split line, the bottom bar included.
    if screen_wait_min_size(term).await < 0 {
        return KEY_NULL;
    }

    let screen_row_total = (term.rows() as i32) - SCREEN_BEGIN_ROW;
    let display_line_total = lines.count() as i64;

    let mut ctx = DisplayCtx::default();
    let mut ch: u32 = 0;
    let mut line_start = line_start;
    let mut line_current: i64 = match line_start.as_deref() {
        Some(start) if *start > 0 => (*start).min(display_line_total),
        _ => 0,
    };
    let mut output_current_row: i32 = SCREEN_BEGIN_ROW;
    let mut output_end_row: i32 = term.rows() as i32 - 1;

    clrline(term, SCREEN_BEGIN_ROW as usize, term.rows());

    if hooks.key_handler(&mut ch, &mut ctx).await != 0 {
        return ch;
    }

    let mut loop_on = true;
    while loop_on {
        if eof_exit > 0 && line_current >= display_line_total {
            ch = if eof_exit == 1 {
                press_any_key(term).await
            } else {
                let _ = term.flush().await;
                ch
            };
            break;
        }

        let offset_row = (output_current_row - SCREEN_BEGIN_ROW) as i64;

        if line_current >= display_line_total || output_current_row > output_end_row {
            ctx.reach_begin = line_current < output_current_row as i64;

            let upcoming = line_current - offset_row + screen_row_total as i64;
            let percentile = if upcoming < display_line_total {
                ctx.reach_end = false;
                upcoming * 100 / display_line_total.max(1)
            } else {
                ctx.reach_end = true;
                100
            };

            ctx.line_top = line_current - offset_row + 1;
            ctx.line_bottom = upcoming.min(display_line_total);

            // Built in a LINE_BUFFER_LEN buffer, so the reset sequence is lost when the
            // message already fills it, exactly as in the original.
            let raw = format!(
                "\x1b[1;44;33m第\x1b[32m{}\x1b[33m-\x1b[32m{}\x1b[33m行 (\x1b[32m{}%\x1b[33m) {}",
                ctx.line_top, ctx.line_bottom, percentile, ctx.msg
            );
            let mut buffer: Vec<u8> = raw.as_bytes().to_vec();
            buffer.truncate(LINE_BUFFER_LEN - 1);
            let sp = text::split_line(&buffer, term.cols(), true, term.width_mode());
            let end = sp.bytes.min(buffer.len());
            let mut status = buffer[..end].to_vec();
            for _ in sp.display_len..term.cols() {
                status.push(b' ');
            }
            status.extend_from_slice(b"\x1b[m");

            term.moveto(term.rows(), 0);
            term.print_bytes(&status);

            let mut input_ok = false;
            while !input_ok {
                ch = term.read_key_wait(idle_limit).await;
                input_ok = true;

                if ch != KEY_NULL && ch != KEY_TIMEOUT {
                    hooks.on_activity().await;
                }

                // Cterm's article pager mouse sends Ctrl-F/Ctrl-B for page down/up
                if ch == key::ctrl(b'F') {
                    ch = KEY_PGDN;
                } else if ch == key::ctrl(b'B') {
                    ch = KEY_PGUP;
                }

                if hooks.key_handler(&mut ch, &mut ctx).await != 0 {
                    return ch;
                }

                match ch {
                    KEY_NULL | KEY_TIMEOUT => return ch,
                    KEY_HOME => {
                        if line_current - (output_current_row as i64) < 0 {
                            break;
                        }
                        line_current = 0;
                        output_current_row = SCREEN_BEGIN_ROW;
                        output_end_row = term.rows() as i32 - 1;
                        clrline(term, SCREEN_BEGIN_ROW as usize, term.rows());
                    }
                    KEY_END => {
                        if display_line_total < screen_row_total as i64 {
                            break;
                        }
                        line_current = display_line_total - screen_row_total as i64;
                        output_current_row = SCREEN_BEGIN_ROW;
                        output_end_row = term.rows() as i32 - 1;
                        clrline(term, SCREEN_BEGIN_ROW as usize, term.rows());
                    }
                    KEY_UP => {
                        if line_current - (output_current_row as i64) < 0 {
                            break;
                        }
                        line_current -= output_current_row as i64;
                        output_current_row = SCREEN_BEGIN_ROW;
                        output_end_row = term.rows() as i32 - 1;
                    }
                    CR | KEY_DOWN => {
                        if line_current + (screen_row_total as i64 - offset_row)
                            >= display_line_total
                        {
                            break;
                        }
                        line_current += screen_row_total as i64 - offset_row;
                        output_current_row = screen_row_total;
                        output_end_row = term.rows() as i32 - 1;
                        term.moveto(term.rows(), 0);
                        term.clrtoeol();
                        // Legacy cterm only scrolls with a bare newline.
                        term.print("\n");
                    }
                    KEY_PGUP => {
                        if line_current - (output_current_row as i64) < 0 {
                            break;
                        }
                        line_current -= (screen_row_total as i64 - 1) + offset_row;
                        line_current = line_current.max(0);
                        output_current_row = SCREEN_BEGIN_ROW;
                        output_end_row = term.rows() as i32 - 1;
                        clrline(term, SCREEN_BEGIN_ROW as usize, term.rows());
                    }
                    KEY_SPACE | KEY_PGDN => {
                        if line_current + screen_row_total as i64 - offset_row >= display_line_total
                        {
                            break;
                        }
                        line_current += (screen_row_total as i64 - 1) - offset_row;
                        if line_current + screen_row_total as i64 > display_line_total {
                            line_current = display_line_total - screen_row_total as i64;
                        }
                        output_current_row = SCREEN_BEGIN_ROW;
                        output_end_row = term.rows() as i32 - 1;
                        clrline(term, SCREEN_BEGIN_ROW as usize, term.rows());
                    }
                    KEY_ESC | KEY_LEFT => loop_on = false,
                    KEY_RESIZE => {
                        // A narrower client would wrap every pre-split line, the bottom bar
                        // included.
                        if screen_wait_min_size(term).await < 0 {
                            return KEY_NULL;
                        }

                        if let Some(start) = line_start.as_deref_mut() {
                            *start = (line_current - offset_row).max(0);
                        }
                        return KEY_RESIZE;
                    }
                    KEY_HELP => {
                        if !hooks.help_enabled() {
                            break;
                        }
                        hooks.set_help_enabled(false);
                        let _ = hooks.show_help(term, help_filename).await;
                        hooks.set_help_enabled(true);
                        // Falls through to the refresh, as the original's switch does.
                        line_current -= offset_row;
                        output_current_row = SCREEN_BEGIN_ROW;
                        output_end_row = term.rows() as i32 - 1;
                        clrline(term, SCREEN_BEGIN_ROW as usize, term.rows());
                    }
                    key::KEY_F5 => {
                        line_current -= offset_row;
                        output_current_row = SCREEN_BEGIN_ROW;
                        output_end_row = term.rows() as i32 - 1;
                        clrline(term, SCREEN_BEGIN_ROW as usize, term.rows());
                    }
                    key::KEY_RETRY => {}
                    _ => input_ok = false,
                }
            }

            continue;
        }

        let chunk = lines.line(data, line_current as usize);
        let len = chunk.len().min(LINE_BUFFER_LEN - 1);
        term.moveto(output_current_row as usize, 0);
        term.clrtoeol();
        term.print_bytes(&chunk[..len]);
        line_current += 1;
        output_current_row += 1;
    }

    ch
}

/// `display_file_key_handler` (`screen.c:1045-1071`): the help line shown by file pagers, and the
/// `Ctrl-A` that asks for the link page — `true` stops the pager with the key.
pub fn file_key_handler(ch: u32, ctx: &mut DisplayCtx) -> bool {
    match ch {
        0 => {
            ctx.msg = "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] | \
                        移动[\x1b[32m↑\x1b[33m/\x1b[32m↓\x1b[33m/\x1b[32mPgUp\x1b[33m/\x1b[32mPgDn\x1b[33m] | \
                        帮助[\x1b[32mh\x1b[33m] |"
                .to_string();
            false
        }
        KEY_CTRL_A => true,
        _ => false,
    }
}

/// `display_file`: page an already-read text file with the file key handler
/// (`screen.c:1077-1127`, its handler `1045-1062`).
///
/// C took the pre-wrapped copy out of the shared-memory file cache; the port wraps the
/// bytes in this session's width mode, which for the 80-column terminal the original
/// hard-codes is the same output. `eof_exit` keeps its meaning: `1` ends with a
/// press-any-key, `2` only flushes.
///
/// The two wrap arguments are the loader's (`file_loader.c:85`): the widest width mode, because
/// that index is written once and read back by every later client, and `skip_ctrl_seq` keeps the
/// colour sequences of an ANSI logo out of the width budget — without it every decorated
/// row of `data/welcome.txt` is measured by its bytes and breaks in the middle — and the
/// count is one short of `MAX_SPLIT_FILE_LINES` because C bounds the offsets *array* and so
/// stores one line fewer than the port's `max_lines`, which bounds the lines themselves.
pub async fn display_file<H: PagerHooks + ?Sized>(
    term: &mut Terminal,
    hooks: &mut H,
    data: &[u8],
    eof_exit: i32,
    width: impl Into<text::WidthMode>,
) -> u32 {
    let width = width.into();
    // The text is split at the classic width, as the shared-memory files were; a resize only
    // redraws the same lines from the one that was on top (`screen.c:1106-1119`). The base file
    // is cut with the widest measure because every reader may show it; its `.eaw` sibling only
    // ever reaches variable-width clients, so it is cut with the measure they use (`c94eedb`).
    let lines = text::split_data_lines(data, SCREEN_COLS, true, width, MAX_SPLIT_FILE_LINES - 1);
    let mut line_start: i64 = 0;
    loop {
        let mut ret = display_data_ex(
            term,
            data,
            &lines,
            eof_exit,
            hooks,
            DATA_READER_HELP(),
            MAX_USER_IDLE_TIME,
            Some(&mut line_start),
        )
        .await;
        if ret == KEY_CTRL_A {
            // v1.14.3 builds the link metadata only when Ctrl-A asks for it, so a pager that
            // never opens the link page pays nothing for the text scan.
            let mut meta = TextMeta::new();
            meta.extract_articles(data);
            if let Some(top) = hooks.link_page(term, &meta).await {
                line_start = top;
            }
            ret = KEY_RESIZE;
        }
        if ret != KEY_RESIZE || term.is_exiting() {
            return ret;
        }
    }
}

/// Echo mode of the line editor, from `enum io_echo_t`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Echo {
    On,
    Off,
}
/// `iscntrl` over the byte-valued keys.
fn iscntrl(ch: u32) -> bool {
    ch < 32 || ch == 127
}

/// Cells charged for a multi-byte sequence: 2 in fixed mode, `wcwidth` otherwise.
fn multibyte_cells(seq: &[u8], width: text::WidthMode) -> usize {
    text::multibyte_width(seq, seq.len(), width)
}

/// Read a multi-byte character continuing from a lead byte, as `igetch(100)` does.
async fn read_multibyte(term: &mut Terminal, lead: u32) -> Option<Vec<u8>> {
    let mut seq = vec![lead as u8];
    let want = key::utf8_seq_len(lead as u8);
    while seq.len() < want {
        let next = term.read_key(Duration::from_millis(100)).await;
        if next == KEY_NULL || next == KEY_TIMEOUT {
            return None;
        }
        seq.push(next as u8);
    }
    Some(seq)
}

/// The byte index of the character containing `index`, walking back over continuations.
fn char_start(bytes: &[u8], index: usize) -> usize {
    let mut i = index;
    while i > 0 && bytes[i] & 0xc0 != 0xc0 {
        i -= 1;
    }
    i
}

/// `set_input_echo` (`screen.c:173-192`): tell the telnet client who is going to echo what the user
/// typed, with the negotiation that actually says so. RFC 857: `WILL ECHO` is the server offering to
/// do the echoing — which is what the application-level echo in [`str_input`] assumes — so the client
/// has to stop echoing locally; `WONT ECHO` hands echoing back to the client. `WILL SGA` travels with
/// the offer because the server also suppresses the go-ahead, and it is not undone on the way back:
/// who echoes and who send GA are separate questions.
///
/// The bytes go out through [`Terminal::telnet_negotiate`], so they reach a telnet socket unchanged
/// and never reach an SSH channel, where `0xff` is text. C's echo-on arm was `outc('\x83')`, a byte
/// naming no option.
pub async fn set_input_echo(term: &mut Terminal, echo: bool) {
    const SERVER_ECHOES: [u8; 6] = [0xff, 0xfb, 0x01, 0xff, 0xfb, 0x03];
    const CLIENT_ECHOES: [u8; 3] = [0xff, 0xfc, 0x01];

    let _ = term
        .telnet_negotiate(if echo { &CLIENT_ECHOES } else { &SERVER_ECHOES })
        .await;
    let _ = term.flush().await;
}

/// `_str_input` without a callback: the append-only line editor.
///
/// `None` means the client timed out or went away (C's `-1`); `Some(vec![])` is the
/// cancelled line an `ESC` produces.
pub async fn str_input(
    term: &mut Terminal,
    buf_size: usize,
    echo: Echo,
    idle_limit: u64,
) -> Option<Vec<u8>> {
    str_input_ex(term, b"", buf_size, echo, idle_limit).await
}

/// `str_input` with a pre-filled buffer, which is what the original accepts.
pub async fn str_input_ex(
    term: &mut Terminal,
    initial: &[u8],
    buf_size: usize,
    echo: Echo,
    idle_limit: u64,
) -> Option<Vec<u8>> {
    str_input_inner(term, initial, buf_size, echo, idle_limit, None, true).await
}

/// C's `str_input_ex` (`screen.c:395-410`) with a key handler: every non-timeout key is
/// offered to `handler(buffer, key, term)` after the editor applied its edit and flushed any
/// echo. A handler that answers `false` stops the input; `true` keeps waiting, so `CR` and
/// `ESC` can continue a live search. The buffer is returned as typed and the closing newline
/// is emitted once the input ends.
pub async fn str_input_with_handler<F>(
    term: &mut Terminal,
    buf_size: usize,
    echo: Echo,
    idle_limit: u64,
    mut handler: F,
) -> Option<Vec<u8>>
where
    F: FnMut(&[u8], u32, &mut Terminal) -> bool + Send,
{
    let callback: Option<&mut (dyn FnMut(&[u8], u32, &mut Terminal) -> bool + Send)> =
        Some(&mut handler);
    str_input_inner(term, b"", buf_size, echo, idle_limit, callback, true).await
}

async fn str_input_inner(
    term: &mut Terminal,
    initial: &[u8],
    buf_size: usize,
    echo: Echo,
    idle_limit: u64,
    mut handler: Option<&mut (dyn FnMut(&[u8], u32, &mut Terminal) -> bool + Send)>,
    newline_on_timeout: bool,
) -> Option<Vec<u8>> {
    let width = term.width_mode();
    // `str_input` passes the byte size as the display budget, so cells and bytes share
    // one limit here just as they do in the original.
    let max_display_len = buf_size;
    let limit = buf_size.saturating_sub(1);

    let sp = text::split_line(initial, max_display_len, false, width);
    let mut buffer = initial[..sp.bytes.min(initial.len())].to_vec();
    let mut offset = buffer.len();
    let mut display_len = sp.display_len;

    term.reset_input().await;

    let mut timed_out = false;
    loop {
        // `str_input`/`get_data` cap the idle wait at 60 seconds; the pager does not.
        let key = term.read_key_wait(idle_limit.min(60)).await;
        let mut flush_needed = false;
        let mut stop = false;

        if key == KEY_TIMEOUT || key == KEY_NULL {
            // C returns -1 straight out of `_str_input`; the callback API keeps the same
            // rule and `str_input` prints its newline afterwards as before.
            timed_out = true;
            break;
        } else if key == CR {
            if handler.is_none() {
                stop = true;
            }
        } else if key == key::LF || key == key::KEY_RETRY {
            if handler.is_none() {
                continue;
            }
        } else if key == KEY_ESC {
            buffer.clear();
            offset = 0;
            display_len = 0;
            if handler.is_none() {
                stop = true;
            }
        } else if (key == BACKSPACE || key == KEY_DEL) && offset > 0 {
            offset -= 1;
            if buffer[offset] >= 0x80 {
                offset = char_start(&buffer, offset);
                // A zero-width sequence (a combining mark, say) was charged nothing when it
                // was typed, so nothing may be subtracted for it here either.
                display_len = display_len.saturating_sub(1);
                term.print("\x1b[D \x1b[D");
            }
            buffer.truncate(offset);
            display_len = display_len.saturating_sub(1);
            term.print("\x1b[D \x1b[D");
            flush_needed = true;
        } else if key > 255 || iscntrl(key) {
            if handler.is_none() {
                continue;
            }
        } else if key::is_utf8_lead(key) {
            match read_multibyte(term, key).await {
                None => {
                    if handler.is_none() {
                        continue;
                    }
                }
                Some(seq) => {
                    let wc_len = multibyte_cells(&seq, width);
                    if offset + seq.len() > limit || display_len + wc_len > max_display_len {
                        term.bell();
                        flush_needed = true;
                    } else {
                        buffer.extend_from_slice(&seq);
                        offset += seq.len();
                        // The original always charges two cells for a multi-byte character here.
                        display_len += 2;
                        match echo {
                            Echo::On => term.print_bytes(&seq),
                            Echo::Off => term.print("**"),
                        }
                        flush_needed = true;
                    }
                }
            }
        } else if (32..127).contains(&key) {
            if offset + 1 > limit || display_len + 1 > max_display_len {
                term.bell();
                flush_needed = true;
            } else {
                buffer.push(key as u8);
                offset += 1;
                display_len += 1;
                match echo {
                    Echo::On => term.print_bytes(&[key as u8]),
                    Echo::Off => term.print("*"),
                }
                flush_needed = true;
            }
        } else if handler.is_none() {
            // Invalid character with no callback: skip it as before.
            continue;
        }

        if flush_needed {
            let _ = term.flush().await;
        }

        if let Some(callback) = handler.as_deref_mut() {
            if !callback(&buffer, key, term) {
                stop = true;
            }
            // The callback draws its live view; flush it before waiting for the next key.
            let _ = term.flush().await;
        }
        if stop {
            break;
        }
    }

    if !timed_out || newline_on_timeout {
        term.print("\r\n");
        let _ = term.flush().await;
    }
    if timed_out { None } else { Some(buffer) }
}

/// `get_data`: read a line at a fixed screen position with full cursor editing.
///
/// Returns the typed bytes, or `None` on timeout or disconnect. A cancel with `ESC`
/// yields an empty buffer, which is how callers tell the two apart from the C return
/// code (`0` versus `-1`).
pub async fn get_data(
    term: &mut Terminal,
    row: usize,
    col: usize,
    prompt: &str,
    initial: &[u8],
    buf_size: usize,
    max_display_len: usize,
    idle_limit: u64,
) -> Option<Vec<u8>> {
    get_data_impl(
        term,
        row,
        col,
        prompt,
        initial,
        buf_size,
        max_display_len,
        idle_limit,
        false,
    )
    .await
    .0
}

/// `get_data_ex` (`screen.c:415-781`): like [`get_data`], but on a window resize it returns the
/// current buffer with `resized = true` instead of redrawing the input line internally, so a
/// caller with a fixed layout can repaint the layout and call it again with the same buffer.
pub async fn get_data_ex(
    term: &mut Terminal,
    row: usize,
    col: usize,
    prompt: &str,
    initial: &[u8],
    buf_size: usize,
    max_display_len: usize,
    idle_limit: u64,
) -> (Option<Vec<u8>>, bool) {
    get_data_impl(
        term,
        row,
        col,
        prompt,
        initial,
        buf_size,
        max_display_len,
        idle_limit,
        true,
    )
    .await
}

async fn get_data_impl(
    term: &mut Terminal,
    mut row: usize,
    col: usize,
    prompt: &str,
    initial: &[u8],
    buf_size: usize,
    max_display_len: usize,
    idle_limit: u64,
    return_resize: bool,
) -> (Option<Vec<u8>>, bool) {
    let width = term.width_mode();
    let limit = buf_size.saturating_sub(1);
    let bottom_row = row == term.rows();

    let sp = text::split_line(initial, max_display_len, false, width);
    let mut bytes = initial[..sp.bytes.min(initial.len())].to_vec();
    bytes.truncate(limit);
    let mut cursor = sp.bytes.min(bytes.len());
    let mut len = bytes.len();
    let mut display_len = text::display_width(&bytes, false, width);
    let prompt_cells = text::display_width(prompt.as_bytes(), true, width);
    let mut col_cur = col + prompt_cells + display_len;

    term.moveto(row, col);
    term.print(prompt);
    term.print_bytes(&bytes);
    term.print(&spaces(max_display_len as i64 - display_len as i64));
    term.moveto(row, col_cur);

    term.reset_input().await;

    loop {
        let ch = term.read_key_wait(idle_limit.min(60)).await;

        match ch {
            CR => break,
            KEY_TIMEOUT | KEY_NULL => return (None, false),
            key::LF | key::KEY_RETRY => continue,
            KEY_ESC => {
                bytes.clear();
                break;
            }
            KEY_RESIZE => {
                // A narrower client would wrap this input line at its old column.
                if screen_wait_min_size(term).await < 0 {
                    return (None, false);
                }
                // The caller has a fixed layout to redraw first; hand the buffer back.
                if return_resize {
                    return (Some(bytes), true);
                }

                let old_row = row;
                if bottom_row {
                    row = term.rows();
                }
                if row > term.rows() {
                    row = term.rows();
                }
                if old_row != row && old_row >= 1 && old_row <= term.rows() {
                    term.moveto(old_row, col);
                    term.clrtoeol();
                }

                col_cur = col + prompt_cells + display_len;
                term.moveto(row, col);
                term.clrtoeol();
                term.print(prompt);
                term.print_bytes(&bytes);
                term.print(&spaces(max_display_len as i64 - display_len as i64));
                term.moveto(row, col_cur);
                let _ = term.flush().await;
            }
            BACKSPACE if cursor > 0 => {
                let mut str_len = 1usize;
                cursor -= 1;
                if bytes[cursor] >= 0x80 {
                    while cursor > 0 && bytes[cursor] & 0xc0 != 0xc0 {
                        str_len += 1;
                        cursor -= 1;
                    }
                    if multibyte_cells(&bytes[cursor..cursor + str_len], width) == 2 {
                        display_len = display_len.saturating_sub(1);
                        col_cur = col_cur.saturating_sub(1);
                    }
                }
                bytes.drain(cursor..cursor + str_len);
                len = bytes.len();
                display_len = display_len.saturating_sub(1);
                col_cur = col_cur.saturating_sub(1);
                redraw(
                    term,
                    row,
                    col_cur,
                    &bytes,
                    cursor,
                    display_len,
                    max_display_len,
                );
            }
            KEY_DEL if cursor < len => {
                let mut str_len = 1usize;
                if bytes[cursor] & 0x80 != 0 {
                    str_len = key::utf8_seq_len(bytes[cursor]).min(len - cursor);
                    display_len = display_len.saturating_sub(1);
                }
                bytes.drain(cursor..cursor + str_len);
                len = bytes.len();
                display_len = display_len.saturating_sub(1);
                redraw(
                    term,
                    row,
                    col_cur,
                    &bytes,
                    cursor,
                    display_len,
                    max_display_len,
                );
            }
            KEY_LEFT if cursor > 0 => {
                cursor -= 1;
                if bytes[cursor] >= 0x80 {
                    let start = char_start(&bytes, cursor);
                    if multibyte_cells(&bytes[start..cursor + 1], width) == 2 {
                        col_cur = col_cur.saturating_sub(1);
                    }
                    cursor = start;
                }
                col_cur = col_cur.saturating_sub(1);
                term.moveto(row, col_cur);
            }
            KEY_RIGHT if cursor < len => {
                let mut str_len = 1usize;
                if bytes[cursor] & 0x80 != 0 {
                    str_len = key::utf8_seq_len(bytes[cursor]).min(len - cursor);
                    if multibyte_cells(&bytes[cursor..cursor + str_len], width) == 2 {
                        col_cur += 1;
                    }
                }
                col_cur += 1;
                cursor += str_len;
                term.moveto(row, col_cur);
            }
            KEY_HOME | KEY_UP if cursor > 0 => {
                cursor = 0;
                col_cur = col + prompt_cells;
                term.moveto(row, col_cur);
            }
            KEY_END | KEY_DOWN if cursor < len => {
                cursor = len;
                col_cur = col + prompt_cells + display_len;
                term.moveto(row, col_cur);
            }
            ch if ch > 255 || iscntrl(ch) => {}
            ch if key::is_utf8_lead(ch) => {
                let Some(seq) = read_multibyte(term, ch).await else {
                    continue;
                };
                let wc_len = multibyte_cells(&seq, width);
                if len + seq.len() > limit || display_len + wc_len > max_display_len {
                    term.bell();
                    continue;
                }
                bytes.splice(cursor..cursor, seq.clone());
                len = bytes.len();
                display_len += wc_len;

                term.moveto(row, col_cur);
                term.print_bytes(&bytes[cursor..]);
                term.print(&spaces(max_display_len as i64 - display_len as i64));
                col_cur += wc_len;
                term.moveto(row, col_cur);
                cursor += seq.len();
            }
            ch if (32..127).contains(&ch) => {
                if len + 1 > limit || display_len + 1 > max_display_len {
                    term.bell();
                    continue;
                }
                bytes.insert(cursor, ch as u8);
                len = bytes.len();
                display_len += 1;

                term.moveto(row, col_cur);
                term.print_bytes(&bytes[cursor..]);
                term.print(&spaces(max_display_len as i64 - display_len as i64));
                col_cur += 1;
                term.moveto(row, col_cur);
                cursor += 1;
            }
            _ => {}
        }
    }

    (Some(bytes), false)
}

fn redraw(
    term: &mut Terminal,
    row: usize,
    col_cur: usize,
    bytes: &[u8],
    cursor: usize,
    display_len: usize,
    max_display_len: usize,
) {
    term.moveto(row, col_cur);
    term.print_bytes(&bytes[cursor..]);
    term.print(&spaces(max_display_len as i64 - display_len as i64));
    term.moveto(row, col_cur);
}

#[cfg(test)]
#[path = "../tests/test_screen.rs"]
mod tests;
