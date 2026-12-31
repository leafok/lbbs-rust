/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The link page of one text document — a port of `src/link_page.c`.
//!
//! `(F5)`-style attachment viewing is a web thing; the terminal server instead keeps a pager over
//! the two lists a document's [`TextMeta`] describes: the files attached to it, with the download
//! URL the web side serves, and the articles its `[article N]` links point at, which the reader can
//! jump to by number (`link_page.c:119-294`).
//!
//! # Deviations from C
//!
//! * The three file-statics (`link_page_input`, `link_page_input_len`, `link_page_top_line`) are
//!   fields of the pager's own state: two sessions in one process cannot share a typed-in number.
//! * C holds `const ARTICLE *` into the article pool for the whole page. The port snapshots the
//!   three fields it prints and re-looks the article up when the reader jumps, so a reload that
//!   moves the pool cannot be read out of bounds — and an article that disappears in between is
//!   simply not found, which is the same answer `link_page_jump` gives for a dead aid.

use crate::paths::{DATA_READER_HELP, MAX_SPLIT_FILE_LINES, MAX_USER_IDLE_TIME};
use crate::screen::{self, DisplayCtx, PagerHooks};
use crate::session::Session;
use crate::term::key::BACKSPACE;
use crate::term::{KEY_RESIZE, Terminal};
use crate::text;
use crate::text_meta::TextMeta;

/// The aid a jump entry carries, plus the two fields its row prints (`:198`).
struct Jump {
    aid: i32,
    username: String,
    title: String,
}

/// `BBS_BACKEND_URL_MAX_LEN` (`backend.h:27`), the size of the buffer C builds each
/// download URL into.
const BACKEND_URL_MAX_LEN: usize = 1024;

/// `backend_leafok_attachment_url` (`backend_leafok_article.c:554-594`):
/// `https://{server}/bbs/dl_file.php?aid={aid}`; `None` is C's `-1`, which the leafok
/// builder only gives when the assembled URL reaches the buffer.
fn attachment_url(server: &str, file_aid: i32) -> Option<String> {
    let url = format!("https://{server}/bbs/dl_file.php?aid={file_aid}");
    (url.len() < BACKEND_URL_MAX_LEN).then_some(url)
}

/// `link_page_show` (`:118`). The return value is C's, but no caller uses it beyond the log line.
pub async fn show(term: &mut Terminal, session: &mut Session, meta: &TextMeta) -> i32 {
    let jumps: Vec<Jump> = {
        let board = session.state.board();
        meta.article_aids
            .iter()
            .filter_map(|aid| board.article_by_aid(*aid))
            .map(|article| Jump {
                aid: article.aid,
                username: article.username.clone(),
                title: article.title.clone(),
            })
            .collect()
    };

    if meta.attachments.is_empty() && jumps.is_empty() {
        screen::clearscr(term);
        term.moveto(2, 1);
        term.print("没有附件或文章跳转");
        screen::press_any_key(term).await;

        return 0;
    }

    let mut buf: Vec<u8> = Vec::new();
    if !meta.attachments.is_empty() {
        buf.extend_from_slice("附件链接:\n".as_bytes());
        for att in &meta.attachments {
            // `link_page.c:176-192`: v1.15.0 asks the backend for the url, and a row whose url
            // does not fit keeps only the name line. The phpbb worker logs its own reason
            // (`backend_phpbb_article.c:175-207`) before the shared caller line.
            let url = match session.state.phpbb_client() {
                Some(client) => crate::phpbb::article::attachment_url(&client, att.file_aid).await,
                None => attachment_url(&session.config.bbs_server, att.file_aid),
            };
            match url {
                Some(url) => buf.extend_from_slice(
                    format!(
                        "  * {} ({} 字节)\n    \x1b[4m{url}\x1b[m\n",
                        att.filename, att.size
                    )
                    .as_bytes(),
                ),
                None => {
                    tracing::error!("bbs_backend_attachment_url(aid={}) error", att.file_aid);
                    buf.extend_from_slice(
                        format!("  * {} ({} 字节)\n", att.filename, att.size).as_bytes(),
                    );
                }
            }
        }
    }
    if !jumps.is_empty() {
        if !buf.is_empty() {
            buf.push(b'\n');
        }
        buf.extend_from_slice("文章跳转:\n".as_bytes());
        for (i, jump) in jumps.iter().enumerate() {
            buf.extend_from_slice(
                format!(
                    "  {:>3}  {:<12}  《{}》\n",
                    i + 1,
                    jump.username,
                    jump.title
                )
                .as_bytes(),
            );
        }
        buf.extend_from_slice("\n输入文章编号后按 Enter 跳转，ESC返回\n".as_bytes());
    }

    let cols = term.cols();
    let lines = text::split_data_lines(
        &buf,
        cols,
        true,
        text::WIDTH_MODE_WIDEST,
        MAX_SPLIT_FILE_LINES + 1,
    );

    let mut state = State::default();
    let mut line_start: i64 = 0;
    while !session.state.is_exiting() {
        let ret = {
            let mut hooks = Hooks {
                session: &mut *session,
                state: &mut state,
            };
            screen::display_data_ex(
                term,
                &buf,
                &lines,
                0,
                &mut hooks,
                DATA_READER_HELP(),
                MAX_USER_IDLE_TIME,
                Some(&mut line_start),
            )
            .await
        };

        if (u32::from(b'0')..=u32::from(b'9')).contains(&ret) {
            state.type_digit(ret as u8);
            line_start = state.top_line;
            continue;
        }

        if ret == BACKSPACE {
            state.backspace();
            line_start = state.top_line;
            continue;
        }

        if ret == crate::term::key::CR {
            let choice: i32 = state.input.parse().unwrap_or(0);
            if choice == 0 {
                break;
            }
            if let Some(jump) = jumps.get(choice as usize - 1) {
                let aid = jump.aid;
                if jump_to(term, session, aid).await != 0 {
                    break;
                }
            }
            state.clear();
            line_start = state.top_line;
            continue;
        }

        if ret == KEY_RESIZE {
            continue;
        }

        break;
    }

    0
}

/// `link_page_jump` (`:53`): `1` when the board took over, `-1` when the display failed, `0` when
/// the article or its board is gone and the page should stay.
///
/// Boxed because the board's reader can come back here through `Ctrl-A` on the next article:
/// the cycle `show → jump_to → Listing::run → … → show` needs one indirection.
fn jump_to<'a>(
    term: &'a mut Terminal,
    session: &'a mut Session,
    aid: i32,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = i32> + Send + 'a>> {
    Box::pin(async move {
        let sname = {
            let board = session.state.board();
            match board.article_by_aid(aid) {
                Some(article) => board
                    .section(article.sid)
                    .map(|section| section.sname.clone()),
                None => None,
            }
        };
        let Some(sname) = sname else {
            return 0;
        };

        match crate::browse::Listing::run(term, session, &sname, aid).await {
            Ok(_) => 1,
            Err(_) => -1,
        }
    })
}

/// The file-statics of `link_page.c:29-31`.
#[derive(Debug, Default)]
struct State {
    input: String,
    top_line: i64,
}

impl State {
    /// `link_page_input[16]`, NUL included.
    fn type_digit(&mut self, ch: u8) {
        if self.input.len() < 15 {
            self.input.push(ch as char);
        }
    }

    fn backspace(&mut self) {
        self.input.pop();
    }

    fn clear(&mut self) {
        self.input.clear();
    }
}

struct Hooks<'a> {
    session: &'a mut Session,
    state: &'a mut State,
}

impl PagerHooks for Hooks<'_> {
    async fn on_activity(&mut self) {
        Session::record_activity(self.session).await;
    }

    /// `link_page_key_handler` (`:32`): the status line names the number typed so far, and a key
    /// that edits it asks the pager to redraw from the line it had on top.
    async fn key_handler(&mut self, ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
        if *ch == 0 {
            ctx.msg = format!(
                "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] | 移动[\x1b[32m↑\x1b[33m/\x1b[32m↓\
                 \x1b[33m/\x1b[32mPgUp\x1b[33m/\x1b[32mPgDn\x1b[33m] | 跳转编号: {} |",
                self.state.input
            );

            return 0;
        }

        let digit = *ch < 256 && (*ch as u8).is_ascii_digit();
        if digit || *ch == BACKSPACE || *ch == crate::term::key::CR {
            self.state.top_line = if ctx.line_top > 1 {
                ctx.line_top - 1
            } else {
                0
            };

            return 1;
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

#[cfg(test)]
#[path = "../tests/test_link_page.rs"]
mod tests;
