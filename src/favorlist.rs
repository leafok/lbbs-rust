/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The 我收藏的主题 page: the threads this reader starred, one row each.
//!
//! Port of `src/article_favor_display.c` — the screen `article_favor_draw_screen` (`39`),
//! the rows `article_favor_draw_items` (`:83`), the key loop `article_favor_select`
//! (`:169`) and the driver `article_favor_display` (`329`) — reached from the top
//! menu's `FAVOR_TOPIC` item (`menu_proc.c:485-498`), which is the name the C table gives it
//! while the file it lives in says "favor articles".
//!
//! The star table is [`crate::favorlog`]; this module only reads it, plus the one write the
//! `-` key makes. The page query is `query_favor_articles` (`article_favor.c:264-365`) with its
//! flush-and-merge still at the front, which is what makes a removal permanent before the list
//! is drawn again.
//!
//! A page is one screen tall: `article_favor_query_page` (`article_favor_display.c:62`) asks for `screen_list_rows()`
//! rows, the row drawer wipes `clrline(4, screen_rows - 1)` (`:99`), and a window change between
//! screens re-derives the page around the selected row — `KEY_RESIZE` returns `REDRAW_SCREEN`
//! (`297-298`), and both the loop top (`368-377`) and that arm (`442-452`) keep the selected article at
//! `pos = page_id * page_size + selected_index` under the new height.
//!
//! # Deviations from C
//!
//! * `p_articles[]` holds pointers into shared memory, so a row's fields are the live pool's and
//!   `article_favor_draw_items` can print a title the loader changed mid-screen. The page is a
//!   clone here, like [`crate::roster`]'s rows: a change lands at the next refresh.
//! * `static int display_sname` is [`Session::display_sname`]. C's static was per-fork, so it
//!   already lasted across openings of the screen and across the boards it opened from; only its
//!   lifetime is the port's, not its scope.
//! * The `NULL` argument guards of `query_favor_articles` (`article_favor.c:275-279`) and the
//!   `get_section_info` read that used to answer `-4` have no counterpart: the page is a `Vec` and
//!   the board name is a field, so a row is listed as soon as its post and board are found.
//! * A row the pool cannot answer no longer ends the screen. `article_favor.c:316-327` takes the star back,
//!   `article_favor.c:329-342` skips a row whose board or name is unavailable, and `article_favor.c:348-362` reports how many
//!   were skipped on the common stream before saving and folding the trimmed list. Only the
//!   parameter guard, a failed flush (`article_favor.c:281-290`) and a page id the list no longer
//!   has (`article_favor.c:301-305`) still return, and the screen ends on those
//!   (`article_favor_display.c:352-357`, `425-431`) — including when the abandoned page is the
//!   one a removal just made unreachable: unstar the last row of the last page and the `page_id`
//!   the key loop kept is out of range for the shorter list, so the list exits instead of clamping
//!   to the new tail.
//! * `article_favor_set` reports a failed save or merge as `-2` (`article_favor.c:207-263`); the port's merge is a
//!   `Vec` fold that cannot fail, so only its database half has an error to report.
//! * A favorite whose article is no longer visible is refused with a notice instead of opening
//!   the board's deleted-article viewer (`article_favor_display.c:468-476`), and the favorite
//!   header is redrawn after `LOCATE_ARTICLE` whatever the board or the notice left behind
//!   (`:478-482`).
//! * `user_online_update(NULL)` on each accepted key is [`Session::record_activity`], as
//!   elsewhere in the port.

use crate::backend::LogBackend;
use crate::board::Article;
use crate::browse;
use crate::favorlog::Marked;
use crate::paths::{DATA_ARTICLE_HELP, MAX_USER_IDLE_TIME, SECTION_NAME_MAX_LEN, USERNAME_MAX_LEN};
use crate::screen;
use crate::session::{self, Session};
use crate::term::KEY_RESIZE;
use crate::term::Terminal;
use crate::term::key::{
    CR, KEY_DOWN, KEY_END, KEY_ESC, KEY_HOME, KEY_LEFT, KEY_NULL, KEY_PGDN, KEY_PGUP, KEY_RIGHT,
    KEY_TIMEOUT, KEY_UP,
};
use crate::text;
use crate::viewlog::ViewLog;

/// The first row the drawer fills, inside `clrline(4, screen_rows - 1)` (`:99`).
const FIRST_ROW: usize = 4;

/// The letters of `article_favor_select`'s switch, which C writes bare.
const KEY_LOWER_K: u32 = b'k' as u32;
const KEY_LOWER_J: u32 = b'j' as u32;
const KEY_UPPER_P: u32 = b'P' as u32;
const KEY_UPPER_N: u32 = b'N' as u32;
const KEY_LOWER_N: u32 = b'n' as u32;
const KEY_DOLLAR: u32 = b'$' as u32;
const KEY_MINUS: u32 = b'-' as u32;
const KEY_LOWER_D: u32 = b'd' as u32;
const KEY_LOWER_E: u32 = b'e' as u32;
const KEY_R: u32 = b'r' as u32;
const KEY_LOWER_H: u32 = b'h' as u32;
const KEY_CTRL_B: u32 = b'B' as u32 & 0x1f;
const KEY_CTRL_F: u32 = b'F' as u32 & 0x1f;

/// The action `user_online_update` is called with at the top of each round (`:402`).
const ACTION_FAVOR: &str = "ARTICLE_FAVOR";

/// Row 2, the key line, whose `%s` names the column `n` will switch *to* (`:43-46`).
const KEY_LINE: &str = "离开[\x1b[1;32m←\x1b[0;37m,\x1b[1;32me\x1b[0;37m] 选择[\x1b[1;32m↑\x1b[0;37m,\x1b[1;32m↓\x1b[0;37m] \
	定位[\x1b[1;32m→\x1b[0;37m,\x1b[1;32mr\x1b[0;37m] 移除[\x1b[1;32md\x1b[0;37m] \
	{column}[\x1b[1;32mn\x1b[0;37m] 求助[\x1b[1;32mh\x1b[0;37m]\x1b[m";

/// Row 3, the two column titles (`:50` and `:54`), both padded to the same width.
const SNAME_TITLE: &str = "\x1b[44;37m  \x1b[1;37m 编  号   版块名称             日  期  文章标题                               \x1b[m";
const USERNAME_TITLE: &str = "\x1b[44;37m  \x1b[1;37m 编  号   发 布 者     日  期  文章标题                                       \x1b[m";

/// `select_cmd_t` (`:28-37`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FavorCmd {
    ExitList,
    LocateArticle,
    ChangePage,
    /// `KEY_RESIZE` (`:291`).
    RedrawScreen,
    ShowHelp,
    SwitchName,
    UnsetFavor,
}

/// One row: `p_articles[i]` with the board name `p_snames[i]` copied beside it.
struct Row {
    article: Article,
    sname: String,
}

/// The page in hand, which is `article_favor_display`'s locals that outlive one round.
struct View {
    rows: Vec<Row>,
    /// `page_count`.
    total_page: i32,
    /// `page_id`.
    page_id: i32,
    /// `selected_index`.
    selected: i32,
    /// `page_size`: the `screen_list_rows()` the page was built for.
    page_size: i32,
}

impl View {
    fn new(page_size: i32) -> View {
        View {
            rows: Vec::new(),
            total_page: 0,
            page_id: 0,
            selected: 0,
            page_size,
        }
    }

    /// `article_count`.
    fn count(&self) -> i32 {
        self.rows.len() as i32
    }

    /// `p_articles[selected_index]->aid` and the board name that goes with it, the two the
    /// `-` and `Enter` arms read.
    fn selected_row(&self) -> Option<(&str, i32)> {
        let index = usize::try_from(self.selected).ok()?;
        self.rows
            .get(index)
            .map(|row| (row.sname.as_str(), row.article.aid))
    }

    /// `article_favor_query_page` (`:62`) → `query_favor_articles` (`article_favor.c:264`):
    /// flush what the `-` key queued, fold it into the saved set, and read a page of
    /// `page_size` rows out of the pool. `false` is one of C's negative returns, each of which
    /// ends the screen — which since `f1d0272` is only the parameter guard, the failed flush and a
    /// page id the list no longer has; a row the pool cannot answer is skipped instead.
    async fn query(&mut self, session: &mut Session) -> bool {
        let page_size = self.page_size;
        if page_size <= 0 {
            tracing::error!("Invalid parameter error");
            return false;
        }
        if let Err(e) = session
            .favor
            .save_via(LogBackend::for_state(&session.state))
            .await
        {
            tracing::error!("article_favor_save_inc() error: {e}");
            return false;
        }
        session.favor.merge_inc();
        let aids = session.favor.favor_aids();

        self.total_page = (aids.len() as i32 + page_size - 1) / page_size;
        self.rows.clear();

        if aids.is_empty() {
            // C returns the empty list here, with `*p_page_count` left at 0.
            return true;
        }
        if self.page_id < 0 || self.page_id >= self.total_page {
            tracing::error!(
                "Invalid page_id = {}, not in range [0, {})",
                self.page_id,
                self.total_page
            );
            return false;
        }

        // `article_favor.c:312-345`: a row the pool can no longer answer is dropped from the page
        // and from the list, not an end to the screen. The two later lookups only skip the row,
        // because the star itself is still real — `article_favor_set(aid, p_favor, 0)` at `article_favor.c:320`
        // runs for the aid that has left the pool alone.
        let offset = self.page_id * page_size;
        let mut scan = offset;
        let mut page_limit = (offset + page_size).min(aids.len() as i32);
        let mut skipped = 0;
        let mut unstar = Vec::new();
        {
            let board = session.state.board();
            while (self.rows.len() as i32) < page_size && scan < page_limit {
                let aid = aids[scan as usize];
                scan += 1;
                let Some(article) = board.article_by_aid(aid) else {
                    tracing::error!(
                        "article_block_find_by_aid(aid={aid}) error: page_id={}",
                        self.page_id
                    );
                    unstar.push(aid);
                    skipped += 1;
                    if page_limit < aids.len() as i32 {
                        // The removed favorite frees a slot for the next one.
                        page_limit += 1;
                    }
                    continue;
                };
                let Some(section) = board.section(article.sid) else {
                    tracing::error!("section_list_find_by_sid({}) error", article.sid);
                    skipped += 1;
                    continue;
                };
                self.rows.push(Row {
                    article: article.clone(),
                    sname: section.sname.clone(),
                });
            }
        }
        // Deferred past the pool read because C's `article_favor_set` may flush the increment,
        // which writes; the list ends up the same either way, since the toggles it queues are
        // exactly these aids.
        for aid in unstar {
            if let Err(e) = session
                .favor
                .mark(LogBackend::for_state(&session.state), aid, false)
                .await
            {
                tracing::error!("article_favor_set(aid={aid}) error: {e}");
            }
        }
        if skipped > 0 {
            // C names the favorite list's own uid, not the session's (`article_favor.c:350`).
            let uid = session.favor.uid();
            tracing::info!("Skipped {skipped} unavailable favorite articles for uid={uid}");
            match session
                .favor
                .save_via(LogBackend::for_state(&session.state))
                .await
            {
                Err(e) => tracing::error!("article_favor_save_inc() error: {e}"),
                Ok(()) => session.favor.merge_inc(),
            }
            // Removed rows shortened the list; the page count the caller sees follows it.
            let total = session.favor.favor_aids().len() as i32;
            self.total_page = (total + page_size - 1) / page_size;
        }

        // `article_favor_display:410-418`: an empty page has nothing to select, and a removal
        // can leave the cursor past the end of the page it was on.
        if self.count() == 0 {
            self.selected = 0;
        } else if self.selected >= self.count() {
            self.selected = self.count() - 1;
        }

        true
    }

    /// `article_favor_query_page` (`article_favor_display.c:62-81`): a successful query that
    /// removed favorites may shrink the page count, so an out-of-range page is clamped to the
    /// last one and queried again. A page already out of range on entry still fails.
    async fn query_page(&mut self, session: &mut Session) -> bool {
        loop {
            if !self.query(session).await {
                return false;
            }
            if self.total_page <= 0 || self.page_id < self.total_page {
                return true;
            }
            self.page_id = self.total_page - 1;
        }
    }

    /// The loop-top / redraw re-derivation of `article_favor_display` (`:368`, `:443`): keep
    /// the selected article at `pos = page_id * page_size + selected_index` in the new grid,
    /// then requery. `false` is the `-2` of a failed `query_favor_articles`.
    async fn regrid(&mut self, session: &mut Session, rows: i32) -> bool {
        let pos = self.page_id * self.page_size + self.selected;
        self.page_id = pos / rows;
        self.selected = pos % rows;
        self.page_size = rows;
        self.query_page(session).await
    }

    /// `article_favor_draw_items` (`:83`), which starts by wiping the rows it is about to write.
    fn draw_items(&self, term: &mut Terminal, session: &Session) {
        screen::clrline(term, FIRST_ROW, term.rows() - 1);

        let fixed = term.width_mode();
        let now = session::now();
        let display_sname = session.display_sname;

        for (i, row) in self.rows.iter().enumerate() {
            term.moveto(FIRST_ROW + i, 1);
            term.print(&row_line(
                row,
                display_sname,
                &session.view_log,
                session.privs.uid,
                fixed,
                now,
            ));
        }
    }

    /// `show_bottom` of the page counter (`article_favor_display.c:401-405`), with an empty list as page 1/1.
    fn show_page_info(&self, term: &mut Terminal, session: &Session) {
        let info = format!(
            "\x1b[33m[第\x1b[36m{}\x1b[33m/\x1b[36m{}\x1b[33m页]",
            self.page_id + 1,
            self.total_page.max(1)
        );
        screen::show_bottom(term, &info, &session.username, session.login_tm);
    }

    /// `article_favor_select` (`:169`). The three fallthroughs of C's switch are the
    /// `matches!` tests below them: `Home` sets the page *and* the index before moving up, and
    /// `$`/`End` do the same on the way down.
    async fn select(&mut self, term: &mut Terminal, session: &mut Session) -> FavorCmd {
        let item_count = self.count();
        let total_page = self.total_page;
        let mut old_page_id = self.page_id;
        let mut old_selected = self.selected;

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
                // C logs `KEY_NULL` and falls through to the same return as `Esc`.
                KEY_NULL => {
                    tracing::debug!("KEY_NULL");
                    return FavorCmd::ExitList;
                }
                KEY_ESC | KEY_LEFT | KEY_LOWER_E => return FavorCmd::ExitList,
                KEY_TIMEOUT => {
                    if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                        tracing::debug!("User input timeout");
                        return FavorCmd::ExitList;
                    }
                    continue;
                }
                KEY_LOWER_N => return FavorCmd::SwitchName,
                KEY_MINUS | KEY_LOWER_D => {
                    if item_count > 0 {
                        return FavorCmd::UnsetFavor;
                    }
                }
                CR | KEY_RIGHT | KEY_R => {
                    if item_count > 0 {
                        return FavorCmd::LocateArticle;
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
                            // `:248`: the last row of the page above, one screen tall.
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
                KEY_DOLLAR
                | KEY_END
                | KEY_UPPER_N
                | KEY_CTRL_F
                | 0x20 // space pages down like PgDn
                | KEY_PGDN
                | KEY_LOWER_J
                | KEY_DOWN => {
                    if matches!(ch, KEY_DOLLAR | KEY_END) && total_page > 0 {
                        self.page_id = total_page - 1;
                    }
                    if matches!(
                        ch,
                        KEY_DOLLAR | KEY_END | KEY_UPPER_N | KEY_CTRL_F | 0x20 | KEY_PGDN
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
                KEY_LOWER_H => return FavorCmd::ShowHelp,
                KEY_RESIZE => return FavorCmd::RedrawScreen,
                _ => {}
            }

            if old_page_id != self.page_id {
                return FavorCmd::ChangePage;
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
                old_page_id = self.page_id;
            }
        }

        FavorCmd::ExitList
    }
}

/// `article_favor_draw_screen` (`:39`): clear, title, key line, column titles. The row the
/// cursor sits on belongs to `article_favor_select`, which is why a redraw after the help page
/// leaves the cursor to be placed again by the next key round.
fn draw_screen(term: &mut Terminal, session: &Session) {
    screen::clearscr(term);
    screen::show_top(
        term,
        "[主题收藏]",
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );
    term.moveto(2, 0);
    term.print(&KEY_LINE.replace(
        "{column}",
        // The key line names the *other* column, which is what `n` is for.
        if session.display_sname {
            "用户名"
        } else {
            "版块名称"
        },
    ));
    term.moveto(3, 0);
    term.print(if session.display_sname {
        SNAME_TITLE
    } else {
        USERNAME_TITLE
    });
}

/// The title with its topic and transship markers (`:118-121`). Unlike the board list this one
/// keeps the `Re: ` prefixes of a reply's title as they are.
fn row_title(article: &Article) -> String {
    let mut out = String::new();
    if article.is_topic_head() {
        out.push_str("● ");
    }
    if article.transship {
        out.push_str("[转载]");
    }
    out.push_str(&article.title);
    out
}

/// `  %7d %c %s%*s %s%c%s` of `article_favor_draw_items:129-139`: the article number, the read
/// flag, the name column the `n` key chooses, the date, the `@` on a post that carries
/// attachments and the title cut to what is left of the 59 cells.
fn row_line(
    row: &Row,
    display_sname: bool,
    view_log: &ViewLog,
    uid: i32,
    mode: impl Into<text::WidthMode>,
    now: i64,
) -> String {
    let mode = mode.into();
    let article = &row.article;
    let field = if display_sname {
        SECTION_NAME_MAX_LEN as i64
    } else {
        USERNAME_MAX_LEN as i64
    };
    let name = if display_sname {
        row.sname.as_str()
    } else {
        article.username.as_str()
    };
    let pad = browse::padding(field - text::display_width(name.as_bytes(), true, mode) as i64);

    let title = row_title(article);
    let cells = (59 - field).max(0) as usize;
    let split = text::split_line(title.as_bytes(), cells, true, mode);
    let cut = split.bytes.min(title.len());
    let title = String::from_utf8_lossy(&title.as_bytes()[..cut]).into_owned();

    let flag = browse::article_flag(article, uid, view_log);
    let time = browse::row_time(article.sub_dt, now);
    let att = if article.attachment_count > 0 {
        '@'
    } else {
        ' '
    };

    format!(
        "  {:>7} {flag} {name}{} {time}{att}{title}",
        article.aid,
        " ".repeat(pad)
    )
}

/// `article_favor_display` (`:323`), reached as `favor_topic` (`menu_proc.c:485-498`), which
/// drops the return code into a `log_error` and asks for a redraw either way. The `param` the
/// menu hands the item is discarded by C and so by the port.
pub async fn article_favor_display(term: &mut Terminal, session: &mut Session) {
    let mut view = View::new(term.list_rows() as i32);

    draw_screen(term, session);

    if !view.query_page(session).await {
        tracing::error!("query_favor_articles(page_id=0) error");
        return;
    }

    while !session.state.is_exiting() {
        // `article_favor_display.c:366-378`: the window may have changed while a sub-screen (the pager, the board
        // list) owned the display; re-derive the grid around the selected article.
        if term.list_rows() as i32 != view.page_size {
            if screen::screen_wait_min_size(term).await < 0 {
                return;
            }
            if !view.regrid(session, term.list_rows() as i32).await {
                tracing::error!("query_favor_articles(page_id={}) error", view.page_id);
                return;
            }
        }

        view.draw_items(term, session);
        view.show_page_info(term, session);
        let _ = term.flush().await;

        if let Err(e) = session.online_update(Some(ACTION_FAVOR)).await {
            tracing::error!("user_online_update(ARTICLE_FAVOR) error: {e}");
        }

        match view.select(term, session).await {
            FavorCmd::ExitList => return,
            FavorCmd::UnsetFavor => {
                // C indexes `p_articles[selected_index]` blindly; the key loop only returns this
                // command with a row on the page, so the guard is for a page that changed under it.
                let Some((_, aid)) = view.selected_row() else {
                    continue;
                };
                match session
                    .favor
                    .mark(LogBackend::for_state(&session.state), aid, false)
                    .await
                {
                    // `article_favor_set` returning 1 is the only answer that falls through to
                    // the refresh, which is where the removal reaches the database.
                    Ok(Marked::Pending) => {}
                    Ok(_) => continue,
                    Err(e) => {
                        tracing::error!("article_favor_set(aid={aid}, 0) error: {e}");
                        continue;
                    }
                }
                if !view.query_page(session).await {
                    tracing::error!("query_favor_articles(page_id={}) error", view.page_id);
                    return;
                }
            }
            FavorCmd::ChangePage => {
                if !view.query_page(session).await {
                    tracing::error!("query_favor_articles(page_id={}) error", view.page_id);
                    return;
                }
            }
            FavorCmd::RedrawScreen => {
                // `article_favor_display.c:442-467`: wait for a usable window, draw the frame, then rebuild the
                // screen-sized page around the selected article.
                if screen::screen_wait_min_size(term).await < 0 {
                    return;
                }
                draw_screen(term, session);
                if !view.regrid(session, term.list_rows() as i32).await {
                    tracing::error!("query_favor_articles(page_id={}) error", view.page_id);
                    return;
                }
            }
            FavorCmd::LocateArticle => {
                let Some((sname, aid)) = view.selected_row() else {
                    continue;
                };
                let visible = usize::try_from(view.selected)
                    .ok()
                    .and_then(|index| view.rows.get(index))
                    .is_some_and(|row| row.article.visible);
                if !visible {
                    // `article_favor_display.c:468-475`: a favorite whose article was deleted
                    // gets a notice instead of the board's deleted-article viewer.
                    screen::clearscr(term);
                    term.moveto(1, 1);
                    term.print("该文章已被删除，无法定位到所在版块");
                    screen::press_any_key(term).await;
                } else if let Err(e) = browse::Listing::run(term, session, sname, aid).await {
                    tracing::error!("section_list_display(sname={sname}, aid={aid}) error: {e:?}");
                }
                // `:478-482`: the board list or the notice owned the whole screen while it ran.
                draw_screen(term, session);
            }
            FavorCmd::SwitchName => {
                session.display_sname = !session.display_sname;
                draw_screen(term, session);
            }
            FavorCmd::ShowHelp => {
                session.display_file(term, DATA_ARTICLE_HELP(), 1).await;
                draw_screen(term, session);
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/test_favorlist.rs"]
mod tests;
