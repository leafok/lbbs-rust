/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The quoting and editor-prompt helpers a composed message shares — a port of `src/compose.c`.
//!
//! A reply to an article and a private letter quote their source the same way and then hand the
//! text to the same editor prompt, which is why `compose.c:101-152` exists: both callers used to
//! carry their own copy of the `(S)发送, (C)取消, (T)更改标题 or (E)再编辑?` loop.
//!
//! # Deviations from C
//!
//! * [`editor_loop`] takes the terminal and the session, which C reads from process globals
//!   (`SYS_server_exit`, `BBS_max_user_idle_time`).
//! * The two `NULL pointer or empty buffer error` refusals (`:31-33`, `:54-58`) are argument
//!   types here; a buffer is a `Vec` that the caller sizes by [`quote_build`]'s `out_len`.

use crate::editor::{EditorData, MAX_EDITOR_DATA_LINE_LENGTH, MAX_EDITOR_DATA_LINES};
use crate::lml;
use crate::paths::MAX_USER_IDLE_TIME;
use crate::session::Session;
use crate::term::Terminal;
use crate::term::key::{CR, KEY_NULL, KEY_TIMEOUT, to_upper};
use crate::{editor, screen, text};

/// The four answers of `compose_editor_loop`'s `switch (toupper(ch))`.
const SEND: u32 = b'S' as u32;
const CANCEL: u32 = b'C' as u32;
const TITLE: u32 = b'T' as u32;
const RE_EDIT: u32 = b'E' as u32;

/// `COMPOSE_QUOTE_DEFAULT_LINES` (`include/compose.h:17`): how much of the original a concise
/// quote carries.
pub const QUOTE_DEFAULT_LINES: usize = 20;

/// `compose_editor_result_t` (`include/compose.h:20-26`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Send,
    Cancel,
    Title,
    /// `KEY_NULL`, a timeout, or the server asking this session to stop.
    Abort,
}

/// `compose_quote_render` (`:25`): the body as a reader would have seen it in quote mode, with
/// the ANSI stripped back off. C's `-1` is its `lml_render` failure, which a `Vec` return cannot
/// reproduce (`crate::lml::render` documents the collapse).
pub fn quote_render(content: &[u8], out_len: usize, mode: impl Into<text::WidthMode>) -> Vec<u8> {
    let mode = mode.into();
    let mut out = lml::render(
        content,
        out_len,
        (MAX_EDITOR_DATA_LINE_LENGTH - 3) as i64,
        true,
        mode,
    );
    text::str_filter(&mut out, false);

    out
}

/// `compose_quote_build` (`:46`): the banner plus the first lines of `quote_source`, each prefixed
/// with `": "`. `None` is C's `-1`, the header or the closing newline not fitting `out_len`.
pub fn quote_build(
    quote_source: &[u8],
    author_label: &str,
    full_quote: bool,
    out_len: usize,
    mode: impl Into<text::WidthMode>,
) -> Option<Vec<u8>> {
    let mode = mode.into();
    let mut out: Vec<u8> = format!("\n\n【 在 {author_label} 的大作中提到: 】\n").into_bytes();
    if out.len() >= out_len {
        tracing::error!("Format quote header error");
        return None;
    }

    let max_lines = if full_quote {
        MAX_EDITOR_DATA_LINES
    } else {
        QUOTE_DEFAULT_LINES
    };
    let wrapped = text::split_data_lines(
        quote_source,
        MAX_EDITOR_DATA_LINE_LENGTH - 2,
        false,
        mode,
        max_lines,
    );
    for index in 0..wrapped.count() {
        let line = wrapped.line(quote_source, index);
        // `:75`: the header, this line, its `": "` and a newline that may still have to be added.
        if out.len() + 2 + line.len() + 2 >= out_len {
            break;
        }
        out.extend_from_slice(b": ");
        out.extend_from_slice(line);
        if line.is_empty() || out.last() != Some(&b'\n') {
            out.push(b'\n');
        }
    }
    if out.last() != Some(&b'\n') {
        if out.len() + 2 >= out_len {
            return None;
        }
        out.push(b'\n');
    }

    Some(out)
}

/// `compose_editor_loop` (`:101`): edit, then ask what to do with it. `(E)` re-opens the editor
/// with the text kept; the other answers end the loop.
pub async fn editor_loop(
    term: &mut Terminal,
    session: &mut Session,
    data: &mut EditorData,
    send_prompt: &str,
) -> Outcome {
    while !session.state.is_exiting() {
        editor::editor_display(term, session, data).await;

        screen::clearscr(term);
        term.moveto(1, 1);
        term.print(send_prompt);
        if let Err(err) = term.flush().await {
            tracing::error!("io_flush() error: {err}");
        }

        loop {
            if session.state.is_exiting() {
                return Outcome::Abort;
            }

            let ch = term.read_key_wait(MAX_USER_IDLE_TIME).await;
            match to_upper(ch) {
                KEY_NULL | KEY_TIMEOUT => return Outcome::Abort,
                CR | SEND => return Outcome::Send,
                CANCEL => {
                    screen::clearscr(term);
                    term.moveto(1, 1);
                    term.print("取消...");
                    screen::press_any_key(term).await;

                    return Outcome::Cancel;
                }
                TITLE => return Outcome::Title,
                RE_EDIT => break,
                _ => continue,
            }
        }
    }

    Outcome::Abort
}
