/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The board article list, and the reader it opens.
//!
//! Port of `src/section_list_display.c` plus the six list queries of
//! `src/section_list_loader.c` (`query_section_articles` `185`, `locate_article_in_section`
//! `:288`, `last_article_in_section` `:378`, `scan_unread_article_in_section` `:420`,
//! `scan_article_in_section_by_{uid,username,title}` `:465`, `:525`, `:585`). The screen is
//! the list of `screen_list_rows()` rows under two header lines, the cursor a `>` in column 1;
//! every key either moves that cursor, replaces the rows, or opens the article — which is the
//! only place browsing marks a post read and the only place a thread gets starred. The page
//! size is the window's height, so a `KEY_RESIZE` rebuilds the page grid around the selected
//! article (`section_list_query_view` `src/section_list_display.c:85`, `section_list_locate` `132`).
//!
//! # Deviations from C
//!
//! * `section_topic_view_mode` and `section_topic_view_tid` are process statics that a forked
//!   child inherits and that every board of that session shares. They are fields of
//!   [`Listing`] here, so the topic colouring starts fresh at every board and one connection
//!   cannot change another's. `display_nickname` moves one step further, onto
//!   [`Session::display_nickname`], because C's function-local `static int` is what makes the
//!   `n` key stick across every board of the session.
//! * `section_aid_locations[BBS_max_section]` is indexed by a board's position in the
//!   shared-memory pool. The port keys it by `sid` ([`Session::aid_locations`]), which
//!   survives a pool rebuild. The file format is unchanged: pairs of native `int32_t`, `sid`
//!   then `aid`, one pair per board.
//! * `p_articles[SCREEN_LIST_ROWS_MAX]` and `ontop_flags[SCREEN_LIST_ROWS_MAX]` are fixed C
//!   arrays; the port's page is a [`Vec`] of the same rows with the same `page_size` bound,
//!   and the sticky tail is [`Page::ontop_start_offset`] instead of a parallel flag array.
//! * `locate_article_in_section` returns "found" (`1`) on its dead-loop break without having
//!   written the page or the offset, so C's caller re-queries the page it was already showing.
//!   The port reports `None`, which the callers treat as "stay put": the same rows, one query
//!   less.
//! * `section_list_rd_lock` / `_rd_unlock` are the per-board semaphores between the loader and
//!   the children. [`crate::state::AppState::board`] is the same mutual exclusion, so those
//!   calls have no counterparts here; every list query takes the guard and drops it before the
//!   next `.await`.
//! * `article_cache_load` failing means the child cannot show the post, and C leaves the
//!   reader for it (`break` out of the do/while at `src/section_list_display.c:1098`). Nothing generates a missing cache
//!   file on the browse path — that is the loader's job — so the port does the same.
//! * `Ctrl-P`, `E`, `d`, `Ctrl-Q` and the reader's `r` reach the write and article-info
//!   screens, which are not ported yet. The privilege tests each of them runs first are here,
//!   so the keys that are allowed to do something are already the right ones. `Ctrl-A` and `u`
//!   are ported: the author's profile and the name search that ends in it.

use std::future::Future;
use std::io::{self, Read};
use std::path::Path;
use std::pin::Pin;
use std::time::Duration;

use chrono::TimeZone;

use crate::backend::BackendFeature;
use crate::backend::LogBackend;
use crate::board::{Article, Artp, Board, Section};
use crate::cache::{self, Cached};
use crate::config::Backend;
use crate::favorlog::{FavorLog, Marked as FavorMarked};
use crate::idlist::Marked as SectionMarked;
use crate::menu::{Action, Menu, MenuId, MenuItem, MenuSet, MenuView};
use crate::paths::{
    ARTICLE_LIMIT_PER_PAGE, ARTICLE_LIMIT_PER_SECTION, ARTICLE_TITLE_MAX_LEN, DATA_ARTICLE_HELP,
    DATA_READER_HELP, MAX_CLASS, MAX_SECTION, MAX_USER_IDLE_TIME, NICKNAME_MAX_LEN, SCREEN_COLS,
    SECTION_CLASS_NAME_MAX_LEN, SECTION_NAME_MAX_LEN, USERNAME_MAX_LEN, VAR_ARTICLE_CACHE_DIR,
};
use crate::post;
use crate::privilege::{S_LIST, S_MAN_S, S_POST};
use crate::screen::{self, DisplayCtx, PagerHooks};
use crate::session::{self, Session};
use crate::term::KEY_RESIZE;
use crate::term::Terminal;
use crate::term::key::{
    CR, KEY_DOWN, KEY_END, KEY_ESC, KEY_HOME, KEY_LEFT, KEY_NULL, KEY_PGDN, KEY_PGUP, KEY_RIGHT,
    KEY_SPACE, KEY_TIMEOUT, KEY_UP,
};
use crate::text;
use crate::viewlog::ViewLog;

/// `TITLE_SEARCH_MAX_LEN` (`section_list_display.c:45`).
pub const TITLE_SEARCH_MAX_LEN: usize = 60;

/// `BBS_article_limit_per_page` (`section_list.h:27`): the width of the loader's page groups
/// (`p_page_first_article[]`), which a 20-per-page location still counts in. The rows a
/// screen shows are the window's own `screen_list_rows()`.
pub const ROWS: usize = ARTICLE_LIMIT_PER_PAGE as usize;

/// The first list row, `moveto(4 + i, 1)`.
pub const FIRST_ROW: usize = 4;

/// `igetch(100)`, the resolution of the key loop.
pub const SELECT_KEY_TIMEOUT: Duration = Duration::from_millis(100);

/// The pager status bar in normal mode.
pub const MSG_NORMAL: &str = "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] \
    移动[\x1b[32m↑\x1b[33m/\x1b[32m↓\x1b[33m/\x1b[32mPgUp\x1b[33m/\x1b[32mPgDn\x1b[33m] \
    切换[\x1b[32mp\x1b[33m] 回复[\x1b[32mr\x1b[33m] 帮助[\x1b[32mh\x1b[33m] |";

/// …and in topic mode, where the up and down keys move inside the thread.
pub const MSG_TOPIC: &str = "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] \
    同主题阅读[\x1b[32m↑\x1b[33m/\x1b[32m↓\x1b[33m] \
    切换[\x1b[32mp\x1b[33m] 回复[\x1b[32mr\x1b[33m] 帮助[\x1b[32mh\x1b[33m] |";

/// …and for a post read out of a digest menu, whose pager offers neither the thread switch nor
/// the reply: `display_ex_article_key_handler` (`menu_proc.c:264-279`).
pub const MSG_EX: &str = "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] | \
    移动[\x1b[32m↑\x1b[33m/\x1b[32m↓\x1b[33m/\x1b[32mPgUp\x1b[33m/\x1b[32mPgDn\x1b[33m] | \
    帮助[\x1b[32mh\x1b[33m] |";

/// `enum select_cmd_t`, the return of `section_list_select`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectCmd {
    /// `EXIT_SECTION`, which is also how a broken pipe and an idle reader leave.
    ExitSection,
    ViewArticle,
    ChangePage,
    /// `REDRAW_SCREEN` (`section_list_display.c:60`, returned for `KEY_RESIZE` at `557-558`).
    RedrawScreen,
    ShowHelp,
    ChangeNameDisplay,
    PostArticle,
    EditArticle,
    DeleteArticle,
    QueryArticle,
    QueryUser,
    SetFavorArticle,
    UnsetFavorArticle,
    SetExcerptionArticle,
    FirstTopicArticle,
    LastTopicArticle,
    LastSectionArticle,
    ScanNewArticle,
    ScanArticleBackwardByUser,
    ScanArticleForwardByUser,
    ScanArticleBackwardByTitle,
    ScanArticleForwardByTitle,
    ViewExDir,
    ShowTop10,
    SearchUser,
}

/// The negative returns of `section_list_display`, each of which C logs at the failing call.
#[derive(Debug)]
pub enum BrowseError {
    /// `log_error("Section %s not found", sname)` (`:721`), and the same from a list query
    /// after the loader dropped the board out from under the listing.
    SectionNotFound,
    /// `log_error("Forbid access to unauthorized section, sid=%d, uid=%d", …)` (`:729`).
    Forbidden { sid: i16, uid: i32 },
    /// `log_debug("Invalid page_id=%d, not in range [0, %d)")` (`section_list_loader.c:228`).
    OutOfRange { sid: i16, page_id: i32 },
    /// `log_error("article_cache_load(aid=%d, cid=%d, cols=%d) error", …)` (`src/section_list_display.c:700-704`).
    CacheLoad { aid: i32, cid: i32 },
}

/// What an action leaves the screen doing, which is the tail of the `switch (ret)` arm:
/// [`Flow::Redraw`] is C's `section_list_draw_screen()` call, [`Flow::Stay`] the bare `break`
/// back to `section_list_draw_items`, and [`Flow::Out`] the `return 0`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flow {
    Redraw,
    Stay,
    Out,
}

/// `Ctrl(c)`, the control keys of the C switch.
const fn ctrl(ch: u8) -> u32 {
    (ch & 0x1f) as u32
}

const KEY_CTRL_P: u32 = ctrl(b'P');
const KEY_CTRL_A: u32 = ctrl(b'A');
const KEY_CTRL_Q: u32 = ctrl(b'Q');
const KEY_CTRL_X: u32 = ctrl(b'X');
const KEY_CTRL_B: u32 = ctrl(b'B');
const KEY_CTRL_F: u32 = ctrl(b'F');

const KEY_N: u32 = b'n' as u32;
const KEY_LOWER_E: u32 = b'e' as u32;
const KEY_LOWER_P: u32 = b'p' as u32;
const KEY_R: u32 = b'r' as u32;
const KEY_E: u32 = b'E' as u32;
const KEY_D: u32 = b'd' as u32;
const KEY_F: u32 = b'F' as u32;
const KEY_M: u32 = b'm' as u32;
const KEY_MINUS: u32 = b'-' as u32;
const KEY_UPPER_P: u32 = b'P' as u32;
const KEY_UPPER_N: u32 = b'N' as u32;
const KEY_LOWER_K: u32 = b'k' as u32;
const KEY_LOWER_J: u32 = b'j' as u32;
const KEY_LOWER_L: u32 = b'l' as u32;
const KEY_LOWER_N: u32 = b'n' as u32;
const KEY_DOLLAR: u32 = b'$' as u32;
const KEY_EQUAL: u32 = b'=' as u32;
const KEY_BACKSLASH: u32 = b'\\' as u32;
const KEY_UPPER_S: u32 = b'S' as u32;
const KEY_UPPER_A: u32 = b'A' as u32;
const KEY_LOWER_A: u32 = b'a' as u32;
const KEY_QUESTION: u32 = b'?' as u32;
const KEY_SLASH: u32 = b'/' as u32;
const KEY_U: u32 = b'u' as u32;
const KEY_H: u32 = b'h' as u32;
const KEY_X: u32 = b'x' as u32;
const KEY_UPPER_H: u32 = b'H' as u32;

// ---------------------------------------------------------------------------
// The list queries
// ---------------------------------------------------------------------------

/// One page of the list: `query_section_articles`' array and its two out-parameters.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Page {
    /// `p_articles[]`: arena indices of the rows, in the order the screen writes them.
    pub rows: Vec<Artp>,
    /// `*p_page_count`: the window-sized page grid's page count.
    pub page_count: i32,
    /// `*p_ontop_start_offset`: the first row that is a sticky post.
    pub ontop_start_offset: i32,
}

impl Page {
    /// `*p_article_count`.
    pub fn count(&self) -> i32 {
        self.rows.len() as i32
    }
}

/// `query_section_articles` (`section_list_loader.c:185-234`): the page layout is `page_size`
/// articles of the index followed by the sticky copies — the rows a window of
/// `screen_list_rows()` can show.
///
/// `Err` is C's `-3`, an out-of-range page. An empty board answers with no rows.
pub fn query_section(
    board: &Board,
    section: &Section,
    page_id: i32,
    page_size: i32,
) -> Result<Page, BrowseError> {
    let sid = section.sid;
    let visible_count = section.visible_article_count;
    let total_count = visible_count + section.ontop_article_count();
    let mut page = Page {
        rows: Vec::new(),
        page_count: (total_count + page_size - 1) / page_size,
        // C's `*p_ontop_start_offset = page_size`, the "no room left" value an empty board
        // keeps.
        ontop_start_offset: page_size,
    };

    if total_count == 0 {
        // empty section
        return Ok(page);
    }
    if page_id < 0 || page_id >= page.page_count {
        tracing::debug!(
            "Invalid page_id={page_id}, not in range [0, {})",
            page.page_count
        );
        return Err(BrowseError::OutOfRange { sid, page_id });
    }

    let articles = board.articles();
    let start_index = page_id * page_size;
    let page_item_count = page_size.min(total_count - start_index);
    let normal_count = page_item_count.min((visible_count - start_index).max(0));

    if normal_count > 0 {
        // The loader's page groups are still 20 wide, so the walk starts at the group holding
        // the page's first article and skips the rest of it.
        let bucket = (start_index / ARTICLE_LIMIT_PER_PAGE) as usize;
        if let Some(&first) = section.page_first.get(bucket) {
            let mut art = first;
            let mut skip = start_index % ARTICLE_LIMIT_PER_PAGE;
            let mut steps = section.article_count;
            while skip > 0 && steps > 0 {
                if articles[art].visible {
                    skip -= 1;
                }
                art = articles[art].next;
                steps -= 1;
            }
            while page.count() < normal_count && steps > 0 {
                if articles[art].visible {
                    page.rows.push(art);
                }
                art = articles[art].next;
                steps -= 1;
            }
        }
        if page.count() != normal_count {
            tracing::error!(
                "Inconsistent visible article count {} detected in section {sid} page {page_id}",
                page.count()
            );
        }
    }

    page.ontop_start_offset = page.count();

    // The stickies of this page: from the top once the visible articles have run out.
    let mut i = (start_index - visible_count).max(0);
    while page.count() < page_item_count && i < section.ontop_article_count() {
        if let Some(&art) = section.ontop.get(i as usize) {
            page.rows.push(art);
        }
        i += 1;
    }

    Ok(page)
}

/// `section_list_locate` (`section_list_display.c:133`): a 20-per-page location read back as
/// the window-sized page grid — `page20 * 20 + offset20` is the article's absolute position in
/// the visible list, and the grid is `page_size` rows per page.
pub fn view_position(page20: i32, offset20: i32, page_size: i32) -> (i32, i32) {
    let pos = page20 * ARTICLE_LIMIT_PER_PAGE + offset20;
    (pos / page_size, pos % page_size)
}

/// The out-parameters of `locate_article_in_section` (`section_list_loader.c:288`), still on
/// the 20-per-page index the loader builds; [`view_position`] reads them back on the screen's
/// grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Located {
    pub page_id: i32,
    /// `*p_visible_offset`: the row of the found article, counting visible posts only.
    pub offset: i32,
    /// `*p_article_count` when the function returns: the 20-per-page count with the stickies.
    pub count: i32,
}

/// `locate_article_in_section` for the three `direction` values the C callers use. The `backend`
/// picks the neighbour walker of `section_list_loader.c:313-327`: leafok follows the arena's
/// topic chains in AID order, phpbb the ring in phpBB's arbitrary post order
/// (`backend_phpbb_locate_article_aid`).
///
/// * `0` — the page and row holding `cur` itself, which is how a `LOCATE_ARTICLE` menu item, a
///   saved reading position and every scan result find their place.
/// * `1` and `-1` — `step` visible posts along the topic list, newer and older. A page turn
///   inside a thread asks for `step = 1`; the first and last post of a thread ask for the whole
///   section limit.
pub fn locate_article(
    board: &Board,
    section: &Section,
    cur: Artp,
    direction: i32,
    step: i32,
    backend: Backend,
) -> Option<Located> {
    let articles = board.articles();
    let current = articles.get(cur)?;

    let aid = match direction {
        0 => current.aid,
        1 | -1 if backend == Backend::Phpbb => crate::phpbb::section::locate_article_aid(
            articles,
            section,
            current.aid,
            direction,
            step,
        ),
        1 => {
            let mut last = cur;
            let mut art = current.topic_next;
            let mut left = step;
            while left > 0 && articles[art].aid > current.aid {
                if articles[art].visible {
                    left -= 1;
                    last = art;
                }
                art = articles[art].topic_next;
            }
            let found = &articles[last];
            if found.aid > current.aid && found.visible {
                found.aid
            } else {
                0
            }
        }
        -1 => {
            let mut last = cur;
            let mut art = current.topic_prior;
            let mut left = step;
            while left > 0 && articles[art].aid < current.aid {
                if articles[art].visible {
                    left -= 1;
                    last = art;
                }
                art = articles[art].topic_prior;
            }
            let found = &articles[last];
            if found.aid < current.aid && found.visible {
                found.aid
            } else {
                0
            }
        }
        // C initialises `aid = 0` and only overwrites it for the three cases above.
        _ => 0,
    };

    if aid <= 0 {
        return None;
    }

    // `section_list_find_article_with_offset`, whose page the rest of the function walks
    // again, because its `offset` counts every article of the page and the row index must
    // count only the visible ones.
    let at = section.find_article_with_offset(articles, aid)?;
    at.article?;
    let page_id = at.page;

    let mut count = if page_id >= section.page_count() - 1 {
        section.last_page_visible_article_count
    } else {
        ARTICLE_LIMIT_PER_PAGE
    };
    let first = section.page_first.get(page_id as usize).copied()?;

    let mut art = first;
    let mut offset = 0;
    let result = loop {
        if offset >= count {
            break None;
        }
        if articles[art].visible {
            if articles[art].aid == aid {
                break Some((page_id, offset));
            }
            offset += 1;
            if offset >= count {
                tracing::error!("Visible article (aid={aid}) not found in page {page_id}");
                break None;
            }
        }
        art = articles[art].next;
        if art == first {
            tracing::error!("Dead loop detected at page={page_id}, article_count={count}");
            break None;
        }
    };

    count = section.page_article_count_with_ontop(page_id);
    result.map(|(page_id, offset)| Located {
        page_id,
        offset,
        count,
    })
}

/// `last_article_in_section` (`section_list_loader.c:378`): the newest post still on show, walked back from the
/// tail of the section list. `None` is C's `0`, a board whose every article is hidden.
pub fn last_article(board: &Board, section: &Section) -> Option<Artp> {
    let articles = board.articles();
    let mut art = section.tail?;
    while Some(art) != section.head && !articles[art].visible {
        art = articles[art].prior;
    }
    articles.get(art).filter(|a| a.visible).map(|_| art)
}

/// `scan_unread_article_in_section` (`section_list_loader.c:420`): forward from `cur`, over the end of the list,
/// for the first post someone else wrote that this reader has not seen.
pub fn scan_unread(board: &Board, cur: Artp, uid: i32, view_log: &ViewLog) -> Option<Artp> {
    let articles = board.articles();
    let mut art = articles[cur].next;
    while art != cur {
        let article = &articles[art];
        if article.visible && article.uid != uid && !view_log.is_viewed(article.aid) {
            return Some(art);
        }
        art = articles[art].next;
    }
    None
}

/// `scan_article_in_section_by_uid` (`backend_leafok_loader.c:568-626`). `direction >= 0` walks the newer posts,
/// `< 0` the older.
pub fn scan_by_uid(board: &Board, cur: Artp, direction: i32, uid: i32) -> Option<Artp> {
    scan(board, cur, direction, |article| article.uid == uid)
}

/// `scan_article_in_section_by_username` (`section_list_loader.c:525`), for an author that is not in the user list
/// any more: C's `strcasecmp`, which for the ASCII-only username buffer is a lower-case
/// compare.
pub fn scan_by_username(board: &Board, cur: Artp, direction: i32, username: &str) -> Option<Artp> {
    let needle = username.to_lowercase();
    scan(board, cur, direction, |article| {
        article.username.to_lowercase() == needle
    })
}

/// `scan_article_in_section_by_title` (`backend_leafok_loader.c:688-746`): C's `strcasestr`, a case-insensitive
/// substring of the title.
pub fn scan_by_title(board: &Board, cur: Artp, direction: i32, title: &str) -> Option<Artp> {
    let needle = title.to_lowercase();
    scan(board, cur, direction, |article| {
        article.title.to_lowercase().contains(&needle)
    })
}

/// The walk the three scans share. C guards it with `p_article != p_article_cur`, which is the
/// circular list coming back around to where it started.
fn scan(
    board: &Board,
    cur: Artp,
    direction: i32,
    matches: impl Fn(&Article) -> bool,
) -> Option<Artp> {
    let articles = board.articles();
    let link = |article: &Article| {
        if direction >= 0 {
            article.next
        } else {
            article.prior
        }
    };

    let mut art = link(&articles[cur]);
    while art != cur {
        let article = &articles[art];
        if article.visible && matches(article) {
            return Some(art);
        }
        art = link(article);
    }
    None
}

// ---------------------------------------------------------------------------
// The row text
// ---------------------------------------------------------------------------

/// The name column, `section_list_draw_items:182-187`: the nickname at half its field width,
/// or the username at full width.
pub fn name_column(
    article: &Article,
    display_nickname: bool,
    width: impl Into<text::WidthMode>,
) -> (&str, i64) {
    let width = width.into();
    if display_nickname {
        let field = NICKNAME_MAX_LEN as i64 / 2;
        (
            &article.nickname,
            field - text::display_width(article.nickname.as_bytes(), true, width) as i64,
        )
    } else {
        (
            &article.username,
            USERNAME_MAX_LEN as i64
                - text::display_width(article.username.as_bytes(), true, width) as i64,
        )
    }
}

/// `%*s` of the padding: a negative width makes `printf` left-justify and pad to the absolute
/// value, so an over-long name still pushes the date right — by fewer cells.
pub fn padding(budget: i64) -> usize {
    if budget < 0 {
        budget.unsigned_abs() as usize
    } else {
        budget as usize
    }
}

/// The name field the title budget of `59 - …` is measured against.
pub fn name_field(display_nickname: bool) -> i64 {
    if display_nickname {
        NICKNAME_MAX_LEN as i64 / 2
    } else {
        USERNAME_MAX_LEN as i64
    }
}

/// `strftime` of the submission time: `%b %e ` inside the last year, `%m/%Y` before it. The
/// trailing space of the first form is why the year rows sit one column narrower.
pub fn row_time(sub_dt: i64, now: i64) -> String {
    let Some(local) = chrono::Local.timestamp_opt(sub_dt, 0).single() else {
        return String::new();
    };
    if now - sub_dt < 3600 * 24 * 365 {
        local.format("%b %e ").to_string()
    } else {
        local.format("%m/%Y").to_string()
    }
}

/// The title with its topic, transship and `Re: Re: ` markers, before the width cut
/// (`section_list_draw_items:147-168`).
pub fn row_title(article: &Article) -> String {
    let mut out = String::new();
    if article.is_topic_head() {
        out.push_str("● ");
    }
    if article.transship {
        out.push_str("[转载]");
    }

    if !article.is_topic_head() {
        if let Some(rewritten) =
            text::rewrite_reply_title(&article.title, ARTICLE_TITLE_MAX_LEN + 1)
        {
            out.push_str(&rewritten);
        } else {
            out.push_str(&article.title);
        }
    } else {
        out.push_str(&article.title);
    }
    out
}

/// The first flag column: `@` on a starred topic, a space on every reply.
pub fn favor_column(article: &Article, favor: &FavorLog) -> char {
    if article.is_topic_head() && favor.is_favor(article.aid) {
        '@'
    } else {
        ' '
    }
}

/// The second flag column, `section_list_draw_items` (`section_list_display.c:200-203`) and its
/// favorite-list twin (`article_favor_display.c:104`), both of which read the flag through
/// `article_excerption_of` (`article_op.c:70-101`) — the process-local view of a toggle the loader
/// has not replayed yet. A reader's own posts count as read, which is what hides the `N` from
/// one's own thread.
pub fn article_flag(article: &Article, uid: i32, view_log: &ViewLog) -> char {
    let is_viewed = article.uid == uid || view_log.is_viewed(article.aid);
    if article.excerption {
        if is_viewed { 'm' } else { 'M' }
    } else if article.lock && is_viewed {
        'x'
    } else if is_viewed {
        ' '
    } else {
        'N'
    }
}

/// The colour of a row's title: amber for the head of the thread being read, cyan for a post
/// in it, nothing for every other row.
pub fn topic_color(article: &Article, topic_tid: i32) -> &'static str {
    if article.aid == topic_tid {
        "\x1b[1;33m"
    } else if article.tid == topic_tid {
        "\x1b[1;36m"
    } else {
        ""
    }
}

/// What a row needs besides the article: the two marker tables, the name mode, the colouring
/// and the width mode. Built once per screen draw.
#[derive(Debug)]
pub struct RowEnv<'a> {
    pub uid: i32,
    pub view_log: &'a ViewLog,
    pub favor: &'a FavorLog,
    pub display_nickname: bool,
    pub topic_tid: i32,
    pub width: text::WidthMode,
    pub now: i64,
    /// `SCREEN_COLS` of the row, which the C row pads out to after its reset sequence.
    pub cols: usize,
}

/// One row of the list, from the two `prints` calls of `section_list_draw_items:179-215`: the
/// ordinary rows carry the article number, the pinned ones the `[提示]` marker in its place.
pub fn row_line(article: &Article, sticky: bool, env: &RowEnv) -> String {
    let title = row_title(article);
    let cells = (59 - name_field(env.display_nickname)).max(0) as usize;
    let split = text::split_line(title.as_bytes(), cells, true, env.width);
    let cut = split.bytes.min(title.len());
    let title = String::from_utf8_lossy(&title.as_bytes()[..cut]).into_owned();

    let (name, budget) = name_column(article, env.display_nickname, env.width);
    let pad = padding(budget);
    let color = topic_color(article, env.topic_tid);
    let favor = favor_column(article, env.favor);
    let flag = article_flag(article, env.uid, env.view_log);
    let time = row_time(article.sub_dt, env.now);
    let tail = env.cols.saturating_sub(
        14usize
            + name_field(env.display_nickname) as usize
            + text::display_width(time.as_bytes(), true, env.width)
            + split.display_len,
    );
    let att = if article.attachment_count > 0 {
        '@'
    } else {
        ' '
    };

    if sticky {
        format!(
            "   \x1b[1;33m[提示]\x1b[m{favor}{flag} {name}{:pad$} {time}{att}{color}{title}\x1b[m{}",
            "",
            " ".repeat(tail),
            pad = pad,
        )
    } else {
        format!(
            "  {color}{:>7}\x1b[m{favor}{flag} {name}{:pad$} {time}{att}{color}{title}\x1b[m{}",
            article.aid,
            "",
            " ".repeat(tail),
            pad = pad,
        )
    }
}

// ---------------------------------------------------------------------------
// The saved reading positions
// ---------------------------------------------------------------------------

/// `section_aid_locations_save` (`section_list_display.c:3973-3980`): one native `int32_t` pair per board of the pool, in
/// pool order. The port keeps an `i16` sid in memory and widens it here, so the file stays the
/// shape the C daemon reads back.
pub fn aid_locations_write(path: &Path, pairs: &[(i16, i32)]) -> io::Result<usize> {
    let mut bytes = Vec::with_capacity(pairs.len() * 8);
    for (sid, aid) in pairs {
        bytes.extend_from_slice(&(*sid as i32).to_ne_bytes());
        bytes.extend_from_slice(&aid.to_ne_bytes());
    }
    std::fs::write(path, &bytes)?;
    Ok(pairs.len())
}

/// `section_aid_locations_load` (`section_list_display.c:4019-4036`). A missing file is C's `return 0` — nothing saved,
/// no error — and a pair cut short by the end of the file is dropped the way C's `feof` loop
/// drops it.
pub fn aid_locations_read(path: &Path) -> io::Result<Vec<(i32, i32)>> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };

    let mut pairs = Vec::new();
    loop {
        let mut sid = [0u8; 4];
        if !read_pair_or_stop(&mut file, &mut sid)? {
            break;
        }
        let mut aid = [0u8; 4];
        if !read_pair_or_stop(&mut file, &mut aid)? {
            break;
        }
        pairs.push((i32::from_ne_bytes(sid), i32::from_ne_bytes(aid)));
    }

    Ok(pairs)
}

/// `fread(...) != 1` with `ferror(fp) == 0`, which is the end of the file; a part-written
/// column is C's `-2` and is dropped here too.
fn read_pair_or_stop(file: &mut impl Read, buf: &mut [u8; 4]) -> io::Result<bool> {
    let mut read = 0usize;
    while read < buf.len() {
        match file.read(&mut buf[read..]) {
            Ok(0) => return Ok(false),
            Ok(n) => read += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------------------
// The screen
// ---------------------------------------------------------------------------

/// The state of one visit to a board, which is `section_list_display`'s frame.
#[derive(Debug, Clone)]
pub struct Listing {
    pub sid: i16,
    pub sname: String,
    pub stitle: String,
    pub master_list: String,
    /// `p_articles[]`.
    pub rows: Vec<Artp>,
    /// `article_count`.
    pub count: i32,
    /// `page_count`: the window-sized page grid's page count the footer prints.
    pub page_count: i32,
    /// `ontop_start_offset`.
    pub ontop_start_offset: i32,
    pub page_id: i32,
    /// `selected_index`.
    pub selected: i32,
    /// `page_size`: the `screen_list_rows()` the page in hand was built for.
    pub page_size: i32,
    /// `section_topic_view_mode`.
    pub topic_mode: bool,
    /// `section_topic_view_tid`.
    pub topic_tid: i32,
    /// The `title` frame local of `section_list_display`, which the `/` and `?` prompts
    /// pre-fill with what the last search in this board typed.
    pub title_search: String,
    /// A deleted (invisible) post the caller asked for by `aid`: `section_list_display` hands it
    /// to `section_list_display_deleted_article` instead of drawing the list.
    pub deleted_article: Option<(i32, i32)>,
}

impl Listing {
    /// `section_list_display(sname, aid)` up to its first screen: the board lookup, the
    /// permission test, the board's own strings and the position the list starts at. The
    /// position is read on the `page_size` grid the window shows at the moment of the call.
    pub fn open(
        session: &mut Session,
        sname: &str,
        aid: i32,
        page_size: i32,
    ) -> Result<Self, BrowseError> {
        let board = session.state.board();
        let Some(section) = board.section_by_name(sname) else {
            tracing::error!("Section {sname} not found");
            return Err(BrowseError::SectionNotFound);
        };

        let sid = section.sid;
        if !session.privs.checkpriv(sid, S_LIST) {
            let uid = session.privs.uid;
            drop(board);
            tracing::error!("Forbid access to unauthorized section, sid={sid}, uid={uid}");
            return Err(BrowseError::Forbidden { sid, uid });
        }

        let mut listing = Listing {
            sid,
            sname: section.sname.clone(),
            stitle: section.stitle.clone(),
            master_list: section.master_list.clone(),
            rows: Vec::new(),
            count: 0,
            page_count: 1,
            ontop_start_offset: page_size,
            page_id: 0,
            selected: 0,
            page_size,
            topic_mode: false,
            topic_tid: -1,
            title_search: String::new(),
            deleted_article: None,
        };

        // `aid == 0` reads the board's saved position; anything else is the post the caller
        // asked for, which is how a `LOCATE_ARTICLE` item and a top-ten entry land on it.
        let aid_location = if aid == 0 {
            session.aid_locations.get(&sid).copied().unwrap_or(0)
        } else {
            aid
        };

        let mut stale_location = false;
        if aid_location > 0 {
            match board.article_index(aid_location) {
                // `section_list_display.c:880-887`: a saved position whose post has left the pool
                // is forgotten on the spot and the board opens at its default page. It used to be
                // C's `-3`, which closed the list the user had just asked to see.
                None => stale_location = true,
                Some(at) => {
                    let article = &board.articles()[at];
                    if aid > 0 && !article.visible && article.sid == sid {
                        listing.deleted_article = Some((article.aid, article.cid));
                    } else if let Some(located) =
                        locate_article(&board, section, at, 0, 0, session.state.backend())
                    {
                        (listing.page_id, listing.selected) =
                            view_position(located.page_id, located.offset, page_size);
                    }
                }
            }
        }
        if stale_location {
            tracing::error!("article_block_find_by_aid({aid_location}) error");
            drop(board);
            session.aid_locations.insert(sid, 0);
        }

        Ok(listing)
    }

    /// `query_section_articles` for the page the cursor is on, with C's two cursor rules: an
    /// empty page starts at row 0, a short one pulls the cursor back inside it.
    fn query(&mut self, session: &Session) -> Result<(), BrowseError> {
        let board = session.state.board();
        let Some(section) = board.section(self.sid) else {
            return Err(BrowseError::SectionNotFound);
        };
        let page = query_section(&board, section, self.page_id, self.page_size)?;

        self.count = page.rows.len() as i32;
        self.rows = page.rows;
        self.page_count = page.page_count;
        self.ontop_start_offset = page.ontop_start_offset;

        if self.count == 0 {
            self.selected = 0;
        } else if self.selected >= self.count {
            self.selected = self.count - 1;
        }

        Ok(())
    }

    /// `section_list_resync_grid` (`section_list_display.c:108-128`): re-derive the page grid around the selected
    /// article when a sub-screen absorbed a window resize while it owned the display.
    ///
    /// The answer is C's three-way code. `0` means the window is the one the page was built for,
    /// so the caller leaves the page alone — which is why `F5` no longer re-reads the rows it used
    /// to; `1` means the grid moved and the caller has to query the page it lands on; `-1` is C's
    /// unusable window, which closes the list.
    async fn resync(&mut self, term: &mut Terminal) -> i32 {
        if term.list_rows() as i32 == self.page_size {
            return 0;
        }
        if screen::screen_wait_min_size(term).await < 0 {
            return -1;
        }

        let rows = term.list_rows() as i32;
        let pos = self.page_id * self.page_size + self.selected;
        self.page_id = pos / rows;
        self.selected = pos % rows;
        self.page_size = rows;
        1
    }

    /// The row the cursor is on, `p_articles[selected_index]`.
    fn current(&self) -> Option<Artp> {
        if self.selected < 0 || self.selected >= self.count {
            return None;
        }
        self.rows.get(self.selected as usize).copied()
    }

    /// `section_list_draw_screen` (`section_list_display.c:294`).
    fn draw_screen(&self, term: &mut Terminal, session: &Session) {
        let master = if self.master_list.is_empty() {
            "诚征版主中".to_string()
        } else {
            format!("版主: {}", self.master_list)
        };

        screen::clearscr(term);
        screen::show_top(
            term,
            &master,
            &self.stitle,
            &format!("讨论区 [{}]", self.sname),
            session.mail_notify_flags,
        );

        term.moveto(2, 0);
        term.print(
            "离开[\x1b[1;32m←\x1b[0;37m,\x1b[1;32me\x1b[0;37m] 选择[\x1b[1;32m↑\x1b[0;37m,\x1b[1;32m↓\x1b[0;37m] \
             阅读[\x1b[1;32m→\x1b[0;37m,\x1b[1;32mr\x1b[0;37m] 发表文章[\x1b[1;32mCtrl-P\x1b[0;37m] \
             砍信[\x1b[1;32md\x1b[0;37m] 求助[\x1b[1;32mh\x1b[0;37m] ",
        );
        term.print(if session.display_nickname {
            "用户名[\x1b[1;32mn\x1b[0;37m]\x1b[m"
        } else {
            "昵称[\x1b[1;32mn\x1b[0;37m]\x1b[m"
        });

        term.moveto(3, 0);
        term.print(if session.display_nickname {
            "\x1b[44;37m  \x1b[1;37m 编  号   发布者昵称           日  期  文章标题                               \x1b[m"
        } else {
            "\x1b[44;37m  \x1b[1;37m 编  号   发 布 者     日  期  文章标题                                       \x1b[m"
        });
    }

    /// `section_list_draw_items` (`section_list_display.c:153`). The rows are composed under the board lock and
    /// written after it is released, because nothing here may hold a lock across a key.
    fn draw_items(&self, term: &mut Terminal, session: &Session) {
        let env = RowEnv {
            uid: session.privs.uid,
            view_log: &session.view_log,
            favor: &session.favor,
            display_nickname: session.display_nickname,
            topic_tid: self.topic_tid,
            width: term.width_mode(),
            now: session::now(),
            cols: term.cols(),
        };

        let board = session.state.board();
        let lines: Vec<String> = self
            .rows
            .iter()
            .enumerate()
            .map(|(index, &art)| match board.article(art) {
                Some(article) => row_line(article, (index as i32) >= self.ontop_start_offset, &env),
                None => String::new(),
            })
            .collect();
        drop(board);

        let lines_len = lines.len();
        for (index, line) in lines.into_iter().enumerate() {
            term.moveto(FIRST_ROW + index, 1);
            term.print(&line);
        }
        // The rows below the page are cleared one by one; the item rows above are
        // full-width, so the key loop can rewrite only their cursor column.
        for index in lines_len..term.list_rows() {
            term.moveto(FIRST_ROW + index, 0);
            term.clrtoeol();
        }
    }

    /// The footer between the rows and the key: `\033[33m[第\033[36m%d\033[33m/\033[36m%d\
    /// [33m页]`, an empty board shown as page 1/1.
    fn show_page_info(&self, term: &mut Terminal, session: &Session) {
        let info = format!(
            "\x1b[33m[第\x1b[36m{}\x1b[33m/\x1b[36m{}\x1b[33m页]",
            self.page_id + 1,
            self.page_count.max(1)
        );
        screen::show_bottom(term, &info, &session.username, session.login_tm);
    }

    /// `section_list_select` (`section_list_display.c:325`): the cursor, the key, and the movement rules with their
    /// documented fall-throughs — `HOME` sets the page and then behaves like `PgUp`, which
    /// behaves like `k`.
    async fn select(&mut self, term: &mut Terminal, session: &mut Session) -> SelectCmd {
        let old_page_id = self.page_id;
        let mut old_selected = self.selected;
        let last_refresh_tm = session::now();

        if self.count > 0 && self.selected >= 0 {
            term.moveto(FIRST_ROW + self.selected as usize, 1);
            term.print(">");
            let _ = term.flush().await;
        }

        loop {
            if session.state.is_exiting() {
                return SelectCmd::ExitSection;
            }

            let ch = term.read_key(SELECT_KEY_TIMEOUT).await;

            if ch != KEY_NULL && ch != KEY_TIMEOUT {
                session.record_activity().await;
            }

            match ch {
                KEY_NULL => {
                    tracing::debug!("KEY_NULL");
                    return SelectCmd::ExitSection;
                }
                KEY_TIMEOUT => {
                    if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                        tracing::debug!("User input timeout");
                        return SelectCmd::ExitSection;
                    }
                    continue;
                }
                KEY_ESC | KEY_LEFT | KEY_LOWER_E => return SelectCmd::ExitSection,
                KEY_N => return SelectCmd::ChangeNameDisplay,
                CR | KEY_R | KEY_RIGHT => {
                    if self.count > 0 {
                        return SelectCmd::ViewArticle;
                    }
                }
                KEY_CTRL_P => return SelectCmd::PostArticle,
                KEY_E => {
                    if self.count > 0 {
                        return SelectCmd::EditArticle;
                    }
                }
                KEY_D => {
                    if self.count > 0 {
                        return SelectCmd::DeleteArticle;
                    }
                }
                KEY_CTRL_Q => {
                    if self.count > 0 {
                        return SelectCmd::QueryArticle;
                    }
                }
                KEY_CTRL_A => {
                    if self.count > 0 {
                        return SelectCmd::QueryUser;
                    }
                }
                KEY_F => {
                    if self.count > 0 {
                        return SelectCmd::SetFavorArticle;
                    }
                }
                KEY_MINUS => {
                    if self.count > 0 {
                        return SelectCmd::UnsetFavorArticle;
                    }
                }
                KEY_M => {
                    if self.count > 0 {
                        return SelectCmd::SetExcerptionArticle;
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
                            // `section_list_display.c:436`: the last row of the page above, one screen tall.
                            self.selected = term.list_rows() as i32 - 1;
                        } else if matches!(ch, KEY_UP | KEY_LOWER_K) {
                            // Rotate to the tail of the section list.
                            if self.page_count > 0 {
                                self.page_id = self.page_count - 1;
                            }
                            if self.count > 0 {
                                self.selected = self.count - 1;
                            }
                        }
                    } else {
                        self.selected -= 1;
                    }
                }
                KEY_DOLLAR | KEY_END | KEY_UPPER_N | KEY_CTRL_F | KEY_SPACE | KEY_PGDN
                | KEY_LOWER_J | KEY_DOWN => {
                    if matches!(ch, KEY_DOLLAR | KEY_END)
                        && self.page_id + 1 == self.page_count
                        && self.selected + 1 == self.count
                    {
                        // Press END at the end of the list.
                        return SelectCmd::LastSectionArticle;
                    }
                    if matches!(ch, KEY_DOLLAR | KEY_END) && self.page_count > 0 {
                        self.page_id = self.page_count - 1;
                    }
                    if matches!(
                        ch,
                        KEY_DOLLAR | KEY_END | KEY_UPPER_N | KEY_CTRL_F | KEY_SPACE | KEY_PGDN
                    ) && self.count > 0
                    {
                        self.selected = self.count - 1;
                    }
                    if self.selected + 1 >= self.count {
                        if self.page_id + 1 < self.page_count {
                            self.page_id += 1;
                            self.selected = 0;
                        } else if matches!(ch, KEY_DOWN | KEY_LOWER_J) {
                            // Rotate to the head of the section list.
                            self.page_id = 0;
                            self.selected = 0;
                        }
                    } else {
                        self.selected += 1;
                    }
                }
                KEY_EQUAL => {
                    if self.count > 0 {
                        return SelectCmd::FirstTopicArticle;
                    }
                }
                KEY_BACKSLASH => {
                    if self.count > 0 {
                        return SelectCmd::LastTopicArticle;
                    }
                }
                KEY_UPPER_S => {
                    if self.count > 0 {
                        return SelectCmd::ScanNewArticle;
                    }
                }
                KEY_UPPER_A => {
                    if self.count > 0 {
                        return SelectCmd::ScanArticleBackwardByUser;
                    }
                }
                KEY_LOWER_A => {
                    if self.count > 0 {
                        return SelectCmd::ScanArticleForwardByUser;
                    }
                }
                KEY_QUESTION => {
                    if self.count > 0 {
                        return SelectCmd::ScanArticleBackwardByTitle;
                    }
                }
                KEY_SLASH => {
                    if self.count > 0 {
                        return SelectCmd::ScanArticleForwardByTitle;
                    }
                }
                KEY_U => return SelectCmd::SearchUser,
                KEY_H => return SelectCmd::ShowHelp,
                KEY_X => return SelectCmd::ViewExDir,
                KEY_UPPER_H => return SelectCmd::ShowTop10,
                KEY_RESIZE => return SelectCmd::RedrawScreen,
                _ => {}
            }

            if old_page_id != self.page_id {
                return SelectCmd::ChangePage;
            }

            if self.count > 0 && old_selected != self.selected {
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

            // `section_list_display.c:586`: the interval is the `section_list_load_interval`
            // config value, so a shortened loader tick shortens this refresh gate with it.
            if session.last_access_tm - last_refresh_tm
                >= session.state.config().section_list_load_interval
            {
                return SelectCmd::ChangePage; // force section list refresh
            }
        }
    }

    /// `section_list_display` (`section_list_display.c:813`) from its first screen on. `Ok(())` is C's `return 0`,
    /// reached both by the exit key and by the daemon shutting down; `Err` is one of the
    /// negative returns, whose message is already in the log.
    pub async fn run(
        term: &mut Terminal,
        session: &mut Session,
        sname: &str,
        aid: i32,
    ) -> Result<(), BrowseError> {
        let mut listing = Listing::open(session, sname, aid, term.list_rows() as i32)?;

        if let Some((deleted_aid, cid)) = listing.deleted_article {
            listing
                .display_deleted_article(term, session, deleted_aid, cid)
                .await;
            return Ok(());
        }

        listing.draw_screen(term, session);
        listing.query(session)?;
        listing.topic_tid = -1;

        if aid > 0 {
            // Update the current topic and the board's saved position from the row the caller
            // asked for.
            let board = session.state.board();
            if let Some(article) = listing.current().and_then(|art| board.article(art)) {
                listing.topic_tid = if article.tid == 0 {
                    article.aid
                } else {
                    article.tid
                };
                session.aid_locations.insert(listing.sid, article.aid);
            }
        }

        while !session.state.is_exiting() {
            // The window may have changed while a sub-screen (pager, editor, user info) owned
            // the display; re-derive the page grid around the selected article (`:817-842`).
            match listing.resync(term).await {
                changed if changed < 0 => return Ok(()),
                changed if changed > 0 => listing.query(session)?,
                _ => {}
            }

            listing.draw_items(term, session);
            listing.show_page_info(term, session);
            let _ = term.flush().await;

            let action = listing.sname.clone();
            if let Err(e) = session.online_update(Some(&action)).await {
                tracing::error!("user_online_update({action}) error: {e}");
            }

            let cmd = listing.select(term, session).await;
            match listing.dispatch(term, session, cmd).await? {
                Flow::Redraw => listing.draw_screen(term, session),
                Flow::Stay => {}
                Flow::Out => return Ok(()),
            }
        }

        Ok(())
    }

    /// The `switch (ret)` of `section_list_display`'s loop. `Redraw` is the
    /// `section_list_draw_screen()` call that ends the arm, `Stay` the bare `break` back to
    /// `section_list_draw_items`.
    async fn dispatch(
        &mut self,
        term: &mut Terminal,
        session: &mut Session,
        cmd: SelectCmd,
    ) -> Result<Flow, BrowseError> {
        match cmd {
            SelectCmd::ExitSection => {
                self.save_aid_location(session)?;
                Ok(Flow::Out)
            }
            SelectCmd::ChangePage => {
                self.query(session)?;
                Ok(Flow::Stay)
            }
            SelectCmd::RedrawScreen => {
                // `section_list_display.c:1028-1061`: wait for a usable window, draw the frame,
                // then re-derive the grid — and only re-read the rows when it moved.
                if screen::screen_wait_min_size(term).await < 0 {
                    return Ok(Flow::Out);
                }
                self.draw_screen(term, session);
                match self.resync(term).await {
                    changed if changed < 0 => return Ok(Flow::Out),
                    changed if changed > 0 => self.query(session)?,
                    _ => {}
                }
                Ok(Flow::Stay)
            }
            SelectCmd::ViewArticle => self.read_article(term, session).await,
            SelectCmd::ChangeNameDisplay => {
                session.display_nickname = !session.display_nickname;
                Ok(Flow::Redraw)
            }
            SelectCmd::SetFavorArticle | SelectCmd::UnsetFavorArticle => {
                // `section_list_display.c:1444-1448/1476-1480`: starring a topic needs the
                // FAVOR feature; without it the notice shows and the list is drawn again.
                if !session.state.feature_available(BackendFeature::Favor) {
                    screen::feature_unavailable(term).await;
                    return Ok(Flow::Redraw);
                }
                // A reply stars its whole thread, which is what `tid == 0 ? aid : tid` says.
                let set = cmd == SelectCmd::SetFavorArticle;
                let target = {
                    let board = session.state.board();
                    let Some(art) = self.current() else {
                        return Err(BrowseError::SectionNotFound);
                    };
                    let article = board.article(art).expect("row of the board");
                    if article.is_topic_head() {
                        article.aid
                    } else {
                        article.tid
                    }
                };
                match session
                    .favor
                    .mark(LogBackend::for_state(&session.state), target, set)
                    .await
                {
                    Ok(FavorMarked::Limited) => {
                        screen::clearscr(term);
                        term.print("收藏数量已达上限");
                        let _ = term.flush().await;
                        screen::press_any_key(term).await;
                        return Ok(Flow::Redraw);
                    }
                    Ok(_) => {}
                    Err(e) => {
                        tracing::error!(
                            "article_favor_set(aid={target}, {}) error: {e}",
                            set as i32
                        );
                    }
                }
                Ok(Flow::Stay)
            }
            SelectCmd::FirstTopicArticle | SelectCmd::LastTopicArticle => {
                let direction = if cmd == SelectCmd::FirstTopicArticle {
                    -1
                } else {
                    1
                };
                let located = self.step(term, session, direction, ARTICLE_LIMIT_PER_SECTION)?;
                self.jump(session, located).await
            }
            SelectCmd::LastSectionArticle => {
                let art = self.newest_visible(session)?;
                let located = match art {
                    Some(art) => self.locate(term, session, art, 0, 0)?,
                    None => None,
                };
                self.jump(session, located).await
            }
            SelectCmd::ScanNewArticle => {
                let located = {
                    let found = {
                        let board = session.state.board();
                        let cur = self.row_under_cursor()?;
                        scan_unread(&board, cur, session.privs.uid, &session.view_log)
                    };
                    match found {
                        Some(art) => self.locate(term, session, art, 0, 0)?,
                        None => None,
                    }
                };
                self.jump(session, located).await
            }
            SelectCmd::ScanArticleBackwardByUser | SelectCmd::ScanArticleForwardByUser => {
                let direction = if cmd == SelectCmd::ScanArticleForwardByUser {
                    1
                } else {
                    -1
                };
                let located = self.scan_author(term, session, direction).await?;
                self.jump_scanned(term, session, located).await
            }
            SelectCmd::ScanArticleBackwardByTitle | SelectCmd::ScanArticleForwardByTitle => {
                let direction = if cmd == SelectCmd::ScanArticleForwardByTitle {
                    1
                } else {
                    -1
                };
                let located = self.scan_title(term, session, direction).await?;
                self.jump_scanned(term, session, located).await
            }
            SelectCmd::ViewExDir => {
                // `section_list_display.c:1802-1810`: the digest directory is a leafok feature.
                if !session.state.feature_available(BackendFeature::Excerption) {
                    screen::feature_unavailable(term).await;
                    return Ok(Flow::Redraw);
                }
                self.view_ex_dir(term, session).await;
                Ok(Flow::Redraw)
            }
            SelectCmd::ShowTop10 => {
                crate::bbs::show_top10_menu(term, session).await;
                Ok(Flow::Redraw)
            }
            SelectCmd::ShowHelp => {
                session.display_file(term, DATA_ARTICLE_HELP(), 1).await;
                Ok(Flow::Redraw)
            }
            SelectCmd::PostArticle => {
                if let Err(e) = session.online_update(Some("POST_ARTICLE")).await {
                    tracing::error!("user_online_update(POST_ARTICLE) error: {e}");
                }
                // `section_list_display.c:1276-1314`: only a post that landed (`ret > 0`) re-reads
                // the page, and it re-derives the grid first, because the editor may have
                // absorbed a window resize. A cancelled post leaves both alone.
                match post::article_post(term, session, self.sid, &self.sname, &self.stitle).await {
                    Err(e) => tracing::error!("article_post(sid={}) error: {e}", self.sid),
                    Ok(false) => {}
                    Ok(true) => {
                        if self.resync(term).await < 0 {
                            return Ok(Flow::Out);
                        }
                        self.query(session)?;
                    }
                }
                Ok(Flow::Redraw)
            }
            SelectCmd::EditArticle => {
                let (allowed, target) = {
                    let board = session.state.board();
                    let article = self.current().and_then(|art| board.article(art));
                    let mine = article.is_some_and(|a| a.uid == session.privs.uid);
                    let allowed = session.privs.checkpriv(self.sid, S_POST) && mine;
                    (allowed, article.map(|a| (a.aid, a.excerption)))
                };
                if !allowed {
                    return Ok(Flow::Stay); // No permission
                }
                let Some((aid, excerption)) = target else {
                    tracing::error!(
                        "article_modify(sid={}) error: the cursor is not on an article",
                        self.sid
                    );
                    return Ok(Flow::Redraw);
                };

                if let Err(e) = session.online_update(Some("EDIT_ARTICLE")).await {
                    tracing::error!("user_online_update() error: {e}");
                }

                // `section_list_display.c:1331-1353`: the arm tests the `ret` the key handler
                // left behind, which is `EDIT_ARTICLE` (7), not the modify result — so any modify
                // that did not fail re-derives the grid and re-reads the page, cancelled or not.
                match post::article_modify(term, session, aid, excerption).await {
                    Err(e) => tracing::error!("article_modify(aid={aid}) error: {e}"),
                    Ok(_) => {
                        if self.resync(term).await < 0 {
                            return Ok(Flow::Out);
                        }
                        self.query(session)?;
                    }
                }
                Ok(Flow::Redraw)
            }
            SelectCmd::DeleteArticle => {
                let (allowed, target) = {
                    let board = session.state.board();
                    let article = self.current().and_then(|art| board.article(art));
                    let mine = article.is_some_and(|a| a.uid == session.privs.uid);
                    let allowed = session.privs.checkpriv(self.sid, S_POST)
                        && (session.privs.checkpriv(self.sid, S_MAN_S) || mine);
                    (allowed, article.map(post::Deletable::from))
                };
                if !allowed {
                    return Ok(Flow::Stay); // No permission
                }

                let Some(target) = target else {
                    // The row vanished between the draw and the key; C would have deleted a
                    // `NULL` article, which its own guard returns `-1` for.
                    tracing::error!(
                        "article_del(aid={}) error: the cursor is not on an article",
                        self.sid
                    );
                    return Ok(Flow::Redraw);
                };

                // C re-queries the page when this returns 1, which after a delete is only a
                // redraw: the arena still holds the article until the loader drops it. Its
                // re-query loop logs a failed read twice over now — the inner
                // `Invalid page_id=…` above and `query_section_articles(sid=%d, page_id=%d)
                // error` at `section_list_display.c:1375-1378` — a stage this list never runs.
                if let Err(e) = post::article_del(term, session, target).await {
                    tracing::error!("article_del(aid={}) error: {e}", target.aid);
                }
                Ok(Flow::Redraw)
            }
            SelectCmd::SetExcerptionArticle => {
                // `section_list_display.c:1506-1512`: the excerpting feature is refused before
                // the privilege test, with the notice and a redraw of the list.
                if !session.state.feature_available(BackendFeature::Excerption) {
                    screen::feature_unavailable(term).await;
                    return Ok(Flow::Redraw);
                }
                // `section_list_display.c:1472-1483`: the gate is `S_POST | S_MAN_S`, and a user
                // who fails it is refused in silence — no message, no beep, the list as it was.
                if !session.privs.checkpriv(self.sid, S_POST | S_MAN_S) {
                    return Ok(Flow::Stay);
                }

                // The key is its own toggle and asks for no confirmation: C hands the inverse of
                // what `article_excerption_of` answers straight to the write
                // (`section_list_display.c:1475-1476`).
                let (aid, set) = {
                    let board = session.state.board();
                    let Some(article) = self.current().and_then(|art| board.article(art)) else {
                        tracing::error!(
                            "article_excerption_set(sid={}) error: the cursor is not on an article",
                            self.sid
                        );
                        return Ok(Flow::Redraw);
                    };
                    (article.aid, !article.excerption)
                };

                if let Err(e) = post::article_excerption_set(session, self.sid, aid, set).await {
                    tracing::error!(
                        "article_excerption_set(sid={}, aid={aid}, set={}) error: {e}",
                        self.sid,
                        i32::from(set)
                    );
                }
                // The row's marker is the whole response, so the list has to be drawn again —
                // which is what C's loop top does after every command.
                Ok(Flow::Redraw)
            }
            SelectCmd::QueryArticle => {
                let aid = {
                    let board = session.state.board();
                    let Some(article) = self.current().and_then(|art| board.article(art)) else {
                        tracing::error!(
                            "display_article_meta error: the cursor is not on an article"
                        );
                        return Ok(Flow::Redraw);
                    };
                    article.aid
                };
                post::display_article_meta(term, session, aid).await;
                Ok(Flow::Redraw)
            }
            SelectCmd::QueryUser => {
                // `section_list_display.c:1427-1430`: reading a user card needs the USER_LIST
                // feature; without it the notice shows and the list is drawn again.
                if !session.state.feature_available(BackendFeature::UserList) {
                    screen::feature_unavailable(term).await;
                    return Ok(Flow::Redraw);
                }
                let uid = {
                    let board = session.state.board();
                    let Some(article) = self.current().and_then(|art| board.article(art)) else {
                        tracing::error!(
                            "query_user_info_by_uid error: the cursor is not on an article"
                        );
                        return Ok(Flow::Redraw);
                    };
                    article.uid
                };
                // C tells a uid that is not in the roster (`ret == 0`) from a shared-memory
                // lock it could not take (`ret < 0`, which leaves the list). The port's `Arc`
                // always loads, so one roster miss is all one screen can mean.
                let roster = session.state.roster();
                match roster.by_uid(uid) {
                    None => {
                        screen::clearscr(term);
                        term.print("该用户已升天");
                        screen::press_any_key(term).await;
                    }
                    Some(user) => crate::userinfo::user_info_display(term, session, user).await,
                }
                Ok(Flow::Redraw)
            }
            SelectCmd::SearchUser => {
                // `section_list_display.c:1778-1786`: search runs when the feature is present,
                // otherwise the notice; either way the list redraws.
                if session.state.feature_available(BackendFeature::UserSearch) {
                    crate::userinfo::user_list_search(term, session).await;
                } else {
                    screen::feature_unavailable(term).await;
                }
                Ok(Flow::Redraw)
            }
        }
    }

    /// `p_articles[selected_index]`, or C's `-1` through [`BrowseError::SectionNotFound`].
    fn row_under_cursor(&self) -> Result<Artp, BrowseError> {
        self.current().ok_or(BrowseError::SectionNotFound)
    }

    /// [`locate_article`] for the row under the cursor, re-read on the window's page grid —
    /// `section_list_locate`, which is the shape every movement key of the list has.
    fn step(
        &self,
        term: &Terminal,
        session: &Session,
        direction: i32,
        step: i32,
    ) -> Result<Option<Located>, BrowseError> {
        let board = session.state.board();
        let section = board
            .section(self.sid)
            .ok_or(BrowseError::SectionNotFound)?;
        let cur = self.row_under_cursor()?;
        Ok(locate_article(
            &board,
            section,
            cur,
            direction,
            step,
            session.state.backend(),
        )
        .map(|at| self.on_grid(at, term.list_rows() as i32)))
    }

    /// [`locate_article`] for an article the scan handed back.
    fn locate(
        &self,
        term: &Terminal,
        session: &Session,
        art: Artp,
        direction: i32,
        step: i32,
    ) -> Result<Option<Located>, BrowseError> {
        let board = session.state.board();
        let section = board
            .section(self.sid)
            .ok_or(BrowseError::SectionNotFound)?;
        Ok(locate_article(
            &board,
            section,
            art,
            direction,
            step,
            session.state.backend(),
        )
        .map(|at| self.on_grid(at, term.list_rows() as i32)))
    }

    /// A 20-per-page location written on the current window's grid: C's
    /// `section_list_locate` reads `screen_list_rows()` (`:133`) rather than the `page_size`
    /// the page in hand was built for, which is what lets a scan typed into a resized window
    /// land in the grid the list is about to draw.
    fn on_grid(&self, located: Located, page_size: i32) -> Located {
        let (page_id, offset) = view_position(located.page_id, located.offset, page_size);
        Located {
            page_id,
            offset,
            count: located.count,
        }
    }

    /// `page_id_cur = page_id`, `locate`, then re-query only when the page moved — the sequence
    /// the topic moves and the reader's own keys repeat verbatim.
    async fn jump(
        &mut self,
        session: &Session,
        located: Option<Located>,
    ) -> Result<Flow, BrowseError> {
        let Some(located) = located else {
            return Ok(Flow::Stay);
        };
        let page_id_cur = self.page_id;
        self.page_id = located.page_id;
        self.selected = located.offset;
        if self.page_id != page_id_cur {
            self.query(session)?;
        }
        Ok(Flow::Stay)
    }

    /// [`Self::jump`] as the two search arms changed it at `1506-1518` and `1567-1579`: the
    /// prompt may have absorbed a window resize, and since [`Self::on_grid`] located the article
    /// on the new grid, a page number that still matches the old one does not mean the rows can
    /// stay. Adopting the window here is what keeps the loop top from re-deriving the same grid.
    async fn jump_scanned(
        &mut self,
        term: &Terminal,
        session: &Session,
        located: Option<Located>,
    ) -> Result<Flow, BrowseError> {
        let Some(located) = located else {
            return Ok(Flow::Stay);
        };
        let page_id_cur = self.page_id;
        self.page_id = located.page_id;
        self.selected = located.offset;
        let rows = term.list_rows() as i32;
        if self.page_id != page_id_cur || rows != self.page_size {
            self.page_size = rows;
            self.query(session)?;
        }
        Ok(Flow::Stay)
    }

    /// [`last_article`] under its own lock.
    fn newest_visible(&self, session: &Session) -> Result<Option<Artp>, BrowseError> {
        let board = session.state.board();
        let section = board
            .section(self.sid)
            .ok_or(BrowseError::SectionNotFound)?;
        Ok(last_article(&board, section))
    }

    /// The `EXIT_SECTION` arm (`section_list_display.c:985-1011`): the row the cursor leaves on becomes the board's saved
    /// position, and a cursor on the sticky tail saves the newest readable post instead.
    fn save_aid_location(&mut self, session: &mut Session) -> Result<(), BrowseError> {
        if self.selected < 0 || self.selected >= self.count {
            return Ok(());
        }

        let stored = if self.selected >= self.ontop_start_offset {
            let art = self.newest_visible(session)?;
            match art {
                Some(art) => {
                    let board = session.state.board();
                    board.article(art).map(|a| a.aid).unwrap_or(0)
                }
                None => 0,
            }
        } else {
            let board = session.state.board();
            self.current()
                .and_then(|art| board.article(art))
                .map(|a| if a.visible { a.aid } else { 0 })
                .unwrap_or(0)
        };

        session.aid_locations.insert(self.sid, stored);
        Ok(())
    }

    /// The author scan (`section_list_display.c:1587-1692`): the prompt, whose default is the current post's author, the
    /// username format check, and the uid-or-name lookup that decides which of the two scans
    /// runs.
    async fn scan_author(
        &mut self,
        term: &mut Terminal,
        session: &mut Session,
        direction: i32,
    ) -> Result<Option<Located>, BrowseError> {
        let initial = {
            let board = session.state.board();
            self.current()
                .and_then(|art| board.article(art))
                .map(|a| a.username.clone())
                .unwrap_or_default()
        };

        term.moveto(term.rows(), 1);
        term.clrtoeol();

        let prompt = if direction == 1 {
            "↓搜寻作者: "
        } else {
            "↑搜寻作者: "
        };
        let typed = screen::get_data(
            term,
            term.rows(),
            1,
            prompt,
            initial.as_bytes(),
            USERNAME_MAX_LEN + 1,
            USERNAME_MAX_LEN,
            MAX_USER_IDLE_TIME,
        )
        .await;

        // The prompt may have absorbed a window resize, whose too-small notice overwrote the
        // heading; repaint it, as after any other sub-screen (`1429-1435`).
        self.draw_screen(term, session);

        let username = match typed {
            None => return Ok(None),
            Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        };
        if username.is_empty() || !valid_username(&username) {
            return Ok(None);
        }

        let uid = session
            .state
            .roster()
            .users
            .iter()
            .find(|user| user.username.eq_ignore_ascii_case(&username))
            .map(|user| user.uid)
            .unwrap_or(0);

        let found = {
            let board = session.state.board();
            let cur = self.row_under_cursor()?;
            if uid > 0 {
                scan_by_uid(&board, cur, direction, uid)
            } else {
                scan_by_username(&board, cur, direction, &username)
            }
        };

        Ok(match found {
            Some(art) => self.locate(term, session, art, 0, 0)?,
            None => None,
        })
    }

    /// The title scan (`section_list_display.c:1693-1753`), whose prompt pre-fills with the last title searched in this
    /// board because `title` is a frame local that `get_data` writes into.
    async fn scan_title(
        &mut self,
        term: &mut Terminal,
        session: &mut Session,
        direction: i32,
    ) -> Result<Option<Located>, BrowseError> {
        term.moveto(term.rows(), 1);
        term.clrtoeol();

        let prompt = if direction == 1 {
            "↓搜寻标题: "
        } else {
            "↑搜寻标题: "
        };
        let typed = screen::get_data(
            term,
            term.rows(),
            1,
            prompt,
            self.title_search.as_bytes(),
            ARTICLE_TITLE_MAX_LEN + 1,
            TITLE_SEARCH_MAX_LEN,
            MAX_USER_IDLE_TIME,
        )
        .await;

        // Repaint again for the same reason as the author scan (`1532-1538`).
        self.draw_screen(term, session);

        let title = match typed {
            None => return Ok(None),
            Some(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        };
        self.title_search = title.clone();
        if title.is_empty() {
            return Ok(None);
        }

        let found = {
            let board = session.state.board();
            let cur = self.row_under_cursor()?;
            scan_by_title(&board, cur, direction, &title)
        };

        Ok(match found {
            Some(art) => self.locate(term, session, art, 0, 0)?,
            None => None,
        })
    }

    /// The `VIEW_EX_DIR` arm (`section_list_display.c:1771-1788`): the board's digest menu, and
    /// C's `log_error` of a negative return — the list redraws either way, which the caller's
    /// [`Flow::Redraw`] is.
    async fn view_ex_dir(&self, term: &mut Terminal, session: &mut Session) {
        if !list_ex_dir(term, session, self.sid).await {
            tracing::error!("section_list_ex_dir_display(sid={}) error", self.sid);
        }
    }

    /// The `VIEW_ARTICLE` arm (`:944-1189`): the reader, the keys its pager hands back, and the
    /// row the cursor ends on. `loop` is C's `do … while (loop)`, which keeps the reader open
    /// after a move that landed on another post.
    async fn read_article(
        &mut self,
        term: &mut Terminal,
        session: &mut Session,
    ) -> Result<Flow, BrowseError> {
        // C's `line_top` / `line_top_total`, kept across a resize so the reader reopens the
        // wider bucket at the same relative position (`section_list_display.c:1063-1064`).
        let mut line_top: i64 = 0;
        let mut line_top_total: i64 = 1;

        loop {
            let mut again = false;

            // The pager of the last pass may have absorbed a window resize; re-derive the grid
            // before the article under the cursor is looked up again (`900-923`).
            match self.resync(term).await {
                changed if changed < 0 => return Ok(Flow::Out),
                changed if changed > 0 => self.query(session)?,
                _ => {}
            }

            let (cur, aid, cid) = {
                let board = session.state.board();
                let cur = self.row_under_cursor()?;
                let article = board.article(cur).ok_or(BrowseError::SectionNotFound)?;
                (cur, article.aid, article.cid)
            };

            let dir = session.root.join(VAR_ARTICLE_CACHE_DIR());
            let width = cache::width_select(term.cols());
            let cache = match cache::load_width(&dir.to_string_lossy(), cid, width) {
                Ok(Some(cached)) => cached,
                Ok(None) => {
                    tracing::error!("article_cache_load(aid={aid}, cid={cid}, cols={width}) error");
                    break;
                }
                Err(error) => {
                    tracing::error!(
                        "article_cache_load(aid={aid}, cid={cid}, cols={width}) error: {error}"
                    );
                    break;
                }
            };

            if let Err(e) = session.online_update(Some("VIEW_ARTICLE")).await {
                tracing::error!("user_online_update(VIEW_ARTICLE) error: {e}");
            }

            // The buckets are rendered apart, so the line count differs; the top line keeps its
            // relative position rather than its index.
            let mut line_start: i64 = 0;
            if line_top > 0 {
                line_start = line_top * cache.line_total as i64 / line_top_total;
                line_start = line_start.min((cache.line_total as i64 - 1).max(0));
            }

            let ret = self
                .display_cache(term, session, &cache, &mut line_start)
                .await;
            if ret == KEY_RESIZE {
                line_top = line_start;
                line_top_total = (cache.line_total as i64).max(1);
            } else {
                line_top = 0;
            }

            if let Err(e) = session
                .view_log
                .mark_viewed(LogBackend::for_state(&session.state), aid)
                .await
            {
                tracing::error!("article_view_log_set_viewed(aid={aid}) error: {e}");
            }

            match ret {
                KEY_RESIZE => {
                    // The pager asked for the terminal's new width; reread the cache file of
                    // that bucket and reopen the reader where it was.
                    again = true;
                }
                KEY_CTRL_A => {
                    let meta = cache::load_meta(&dir.to_string_lossy(), cid)
                        .ok()
                        .flatten()
                        .unwrap_or_default();
                    crate::link_page::show(term, session, &meta).await;
                    again = true;
                }
                KEY_UP => {
                    if self.selected <= 0 {
                        if self.page_id > 0 {
                            self.page_id -= 1;
                            self.query(session)?;
                            // C lands on the page's last row and only reopens the reader when
                            // the page has one.
                            self.selected = (self.count - 1).max(0);
                            again = self.count > 0;
                        }
                    } else {
                        self.selected -= 1;
                        again = true;
                    }
                }
                KEY_DOWN => {
                    if self.selected + 1 >= self.count {
                        if self.page_id + 1 < self.page_count {
                            self.page_id += 1;
                            self.selected = 0;
                            self.query(session)?;
                            if self.count > 0 {
                                again = true;
                            }
                        }
                    } else {
                        self.selected += 1;
                        again = true;
                    }
                }
                KEY_PGUP | KEY_PGDN => {
                    let direction = if ret == KEY_PGUP { -1 } else { 1 };
                    if let Some(located) = self.locate(term, session, cur, direction, 1)? {
                        self.page_id = located.page_id;
                        self.selected = located.offset;
                        self.query(session)?;
                        again = true;
                    }
                }
                KEY_R => {
                    // The arena row is copied out before the flow starts: a board guard cannot
                    // be held across its `.await`s.
                    let quoted = {
                        let board = session.state.board();
                        board.article(cur).map(post::Quoted::from)
                    };

                    if let Err(e) = session.online_update(Some("REPLY_ARTICLE")).await {
                        tracing::error!("user_online_update(REPLY_ARTICLE) error: {e}");
                    }

                    match quoted {
                        Some(target) => {
                            // `section_list_display.c:1205-1227`: like the modify arm this tests
                            // the stale key `'r'`, so a reply that merely ended re-reads the page.
                            match post::article_reply(
                                term,
                                session,
                                self.sid,
                                &self.sname,
                                &self.stitle,
                                &target,
                            )
                            .await
                            {
                                Err(e) => {
                                    tracing::error!("article_reply(aid={aid}) error: {e}")
                                }
                                Ok(_) => {
                                    if self.resync(term).await < 0 {
                                        return Ok(Flow::Out);
                                    }
                                    self.query(session)?;
                                }
                            }
                        }
                        None => {
                            tracing::error!(
                                "article_reply(aid={aid}) error: the cursor is not on an article"
                            );
                        }
                    }
                    again = true;
                }
                KEY_EQUAL | KEY_BACKSLASH => {
                    let direction = if ret == KEY_EQUAL { -1 } else { 1 };
                    if let Some(located) =
                        self.locate(term, session, cur, direction, ARTICLE_LIMIT_PER_SECTION)?
                    {
                        // C only re-queries when the page moved, and always keeps reading.
                        self.jump(session, Some(located)).await?;
                        again = true;
                    }
                }
                _ => {}
            }

            if !again {
                // Update current topic, which is what colours the thread in the list.
                let board = session.state.board();
                if let Some(article) = self.current().and_then(|art| board.article(art)) {
                    self.topic_tid = if article.tid == 0 {
                        article.aid
                    } else {
                        article.tid
                    };
                }
                break;
            }
        }

        Ok(Flow::Redraw)
    }

    /// `section_list_display_deleted_article` (`section_list_display.c:734`): a post that is no
    /// longer visible in the board is still readable when the caller names its `aid` (a link, a
    /// digest entry), and the reader gets the same keys as a live one. `0` is C's return.
    async fn display_deleted_article(
        &mut self,
        term: &mut Terminal,
        session: &mut Session,
        aid: i32,
        cid: i32,
    ) {
        let dir = session.root.join(VAR_ARTICLE_CACHE_DIR());
        let mut line_top: i64 = 0;
        let mut line_top_total: i64 = 1;

        loop {
            let width = cache::width_select(term.cols());
            let cached = match cache::load_width(&dir.to_string_lossy(), cid, width) {
                Ok(Some(cached)) => cached,
                Ok(None) => {
                    tracing::error!(
                        "article_cache_load_width(aid={aid}, cid={cid}, cols={width}) error"
                    );
                    return;
                }
                Err(error) => {
                    tracing::error!(
                        "article_cache_load_width(aid={aid}, cid={cid}, cols={width}) error: {error}"
                    );
                    return;
                }
            };

            if let Err(e) = session.online_update(Some("VIEW_ARTICLE")).await {
                tracing::error!("user_online_update(VIEW_ARTICLE) error: {e}");
            }

            let mut line_start: i64 = 0;
            if line_top > 0 {
                line_start = line_top * cached.line_total as i64 / line_top_total;
                line_start = line_start.min((cached.line_total as i64 - 1).max(0));
            }

            let ret = {
                let lines = cached.wrapped(term.width_mode());
                let mut hooks = ReaderHooks {
                    session: &mut *session,
                    topic_mode: &mut self.topic_mode,
                };
                screen::display_data_ex(
                    term,
                    &cached.data,
                    &lines,
                    0,
                    &mut hooks,
                    DATA_READER_HELP(),
                    MAX_USER_IDLE_TIME,
                    Some(&mut line_start),
                )
                .await
            };

            if ret == KEY_RESIZE {
                line_top = line_start;
                line_top_total = (cached.line_total as i64).max(1);
            } else {
                line_top = 0;
            }

            if let Err(e) = session
                .view_log
                .mark_viewed(LogBackend::for_state(&session.state), aid)
                .await
            {
                tracing::error!("article_view_log_set_viewed(aid={aid}) error: {e}");
            }

            if ret == KEY_RESIZE {
                if session.state.is_exiting() {
                    break;
                }
                continue;
            }
            if ret == KEY_CTRL_A {
                let meta = cache::load_meta(&dir.to_string_lossy(), cid)
                    .ok()
                    .flatten()
                    .unwrap_or_default();
                crate::link_page::show(term, session, &meta).await;
                line_top = 0;
                line_top_total = 1;
                if session.state.is_exiting() {
                    break;
                }
                continue;
            }
            break;
        }
    }

    /// The pager itself: `display_data_ex(cache.p_data, …, display_article_key_handler,
    /// DATA_READER_HELP, &line_start)` with `eof_exit == 0`, which is C's "the keys, forever".
    async fn display_cache(
        &mut self,
        term: &mut Terminal,
        session: &mut Session,
        cache: &Cached,
        line_start: &mut i64,
    ) -> u32 {
        let lines = cache.wrapped(term.width_mode());
        let mut hooks = ReaderHooks {
            session,
            topic_mode: &mut self.topic_mode,
        };
        screen::display_data_ex(
            term,
            &cache.data,
            &lines,
            0,
            &mut hooks,
            DATA_READER_HELP(),
            MAX_USER_IDLE_TIME,
            Some(line_start),
        )
        .await
    }
}

/// The username format `section_list_display.c:1613-1624` accepts: a letter first, then
/// letters, digits and underscores, at most `BBS_username_max_len` of them.
pub fn valid_username(username: &str) -> bool {
    let bytes = username.as_bytes();
    if bytes.is_empty() || bytes.len() > USERNAME_MAX_LEN {
        return false;
    }
    bytes
        .iter()
        .enumerate()
        .all(|(i, &ch)| ch.is_ascii_alphabetic() || (i > 0 && (ch.is_ascii_digit() || ch == b'_')))
}

/// `PagerHooks` for a post being read: the session does the bookkeeping, the listing owns the
/// topic mode that `p` flips.
struct ReaderHooks<'a> {
    session: &'a mut Session,
    topic_mode: &'a mut bool,
}

impl PagerHooks for ReaderHooks<'_> {
    async fn on_activity(&mut self) {
        Session::record_activity(self.session).await;
    }

    async fn key_handler(&mut self, ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
        article_key_handler(ch, ctx, self.topic_mode)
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

/// `display_article_nav_key` (`section_list_display.c:581`): the page-to-article movement the
/// article reader and the digest article reader share. `topic_view` makes each key a thread-only
/// step; without it the same key steps one article.
pub fn display_article_nav_key(ch: &mut u32, ctx: &DisplayCtx, topic_view: bool) -> i32 {
    match *ch {
        KEY_UP | KEY_PGUP | KEY_HOME => {
            if ctx.reach_begin {
                *ch = if topic_view { KEY_PGUP } else { KEY_UP };
                return 1;
            }
        }
        // 'l'/'n' are what Cterm's mouse sends for the previous/next article areas (v1.16).
        KEY_LOWER_K | KEY_LOWER_L => {
            *ch = if topic_view { KEY_PGUP } else { KEY_UP };
            return 1;
        }
        KEY_DOWN | KEY_PGDN | KEY_END => {
            if ctx.reach_end {
                *ch = if topic_view { KEY_PGDN } else { KEY_DOWN };
                return 1;
            }
        }
        KEY_LOWER_J | KEY_LOWER_N => {
            *ch = if topic_view { KEY_PGDN } else { KEY_DOWN };
            return 1;
        }
        _ => {}
    }
    0
}

/// `display_article_key_handler` (`section_list_display.c:616`). The `p` and `Ctrl-X` cases fall through to the one
/// that only writes the status bar, which is why switching modes does not leave the pager.
pub fn article_key_handler(ch: &mut u32, ctx: &mut DisplayCtx, topic_mode: &mut bool) -> i32 {
    /// The `case 0:` of the C switch: write the status bar for the current mode and swallow
    /// the key.
    fn set_msg(ch: &mut u32, ctx: &mut DisplayCtx, topic_mode: bool) {
        ctx.msg = if topic_mode {
            MSG_TOPIC.to_string()
        } else {
            MSG_NORMAL.to_string()
        };
        *ch = 0;
    }

    match *ch {
        KEY_LOWER_P | KEY_CTRL_X => {
            *topic_mode = !*topic_mode;
            set_msg(ch, ctx, *topic_mode);
            0
        }
        0 => {
            set_msg(ch, ctx, *topic_mode);
            0
        }
        // Reply, the two ends of a thread, and attachment/article links: stop the pager.
        KEY_R | KEY_EQUAL | KEY_BACKSLASH | KEY_CTRL_A => 1,
        _ => display_article_nav_key(ch, ctx, *topic_mode),
    }
}

/// `display_ex_dir_article_key_handler` (`section_list_display.c:655`): the status bar of an
/// article read from the digest directory, which always navigates one article at a time.
pub fn display_ex_dir_article_key_handler(ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
    if *ch == 0 {
        ctx.msg = "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] 切换[\x1b[32m↑\x1b[33m/\x1b[32m↓\x1b[33m] 移动[\x1b[32mPgUp\x1b[33m/\x1b[32mPgDn\x1b[33m] 帮助[\x1b[32mh\x1b[33m] |".to_string();
        *ch = 0;
    } else if *ch == KEY_CTRL_A {
        return 1;
    }
    display_article_nav_key(ch, ctx, false)
}

/// `list_section` (`menu_proc.c:46`): the menu's `LIST_SECTION` item, whose parameter is the
/// board name and which always asks for a redraw afterwards.
pub async fn list_section(term: &mut Terminal, session: &mut Session, sname: &str) {
    if let Err(e) = Listing::run(term, session, sname, 0).await {
        tracing::error!("section_list_display({sname}) error: {e:?}");
    }
}

/// `ex_article_action` (`section_list_display.c:48`).
const EX_ARTICLE_ACTION: &str = "VIEW_EX_ARTICLE";

/// One visit's `menu_id_path` and `menu_item_pos` over a board's digest tree
/// (`section_list_display.c:3619-3892`): the port keeps the copy C makes of the shared
/// `MENU_SET` in this small stack instead of mutating a shared pool.
struct ExNav {
    path: Vec<MenuId>,
    pos: Vec<usize>,
}

impl ExNav {
    fn new() -> Self {
        Self {
            path: vec![0],
            pos: vec![0],
        }
    }

    fn depth(&self) -> usize {
        self.path.len() - 1
    }

    fn current<'a>(&self, set: &'a MenuSet) -> Option<&'a Menu> {
        self.path.last().and_then(|id| set.menu(*id))
    }

    fn current_pos(&self) -> usize {
        self.pos.last().copied().unwrap_or(0)
    }

    fn set_pos(&mut self, pos: usize) {
        if let Some(slot) = self.pos.last_mut() {
            *slot = pos;
        }
    }

    fn push(&mut self, menu_id: MenuId) {
        self.path.push(menu_id);
        self.pos.push(0);
    }

    fn pop(&mut self) {
        self.path.pop();
        self.pos.pop();
    }
}

/// `section_list_ex_menu_item` (`section_list_display.c:1820`).
fn ex_menu_item<'a>(set: &'a MenuSet, menu: &Menu, pos: usize) -> Option<&'a MenuItem> {
    set.item(menu, pos)
}

/// `section_list_ex_dir_leave_menu` (`section_list_display.c:3606`).
fn ex_dir_leave_menu(set: &MenuSet, nav: &mut ExNav) -> usize {
    if nav.depth() > 0 {
        nav.pop();
    }
    let mut pos = nav.current_pos();
    if let Some(menu) = nav.current(set) {
        let count = menu.items.len();
        if pos >= count {
            pos = count.saturating_sub(1);
        }
    }
    pos
}

/// `section_list_ex_dir_draw_cursor` (`section_list_display.c:3433`).
fn ex_dir_draw_cursor(term: &mut Terminal, row: usize, show: bool) {
    term.moveto(row, 1);
    term.print(if show { ">" } else { " " });
}

/// `%-10.10s` of a row's date field: at most ten bytes, blank-padded to ten.
fn ex_date_field(text: &str) -> String {
    let bytes = &text.as_bytes()[..text.len().min(10)];
    let mut out = String::from_utf8_lossy(bytes).into_owned();
    if bytes.len() < 10 {
        out.push_str(&" ".repeat(10 - bytes.len()));
    }
    out
}

/// `section_list_ex_dir_draw_page` (`section_list_display.c:3439`): the rows of the digest
/// directory the cursor is on. Rows are fixed at the classic 80 columns, and the title width
/// is measured in the terminal's current width mode.
fn ex_dir_draw_page(
    term: &mut Terminal,
    session: &Session,
    set: &MenuSet,
    nav: &ExNav,
    item_pos: usize,
) -> i32 {
    let Some(menu) = nav.current(set) else {
        return -1;
    };
    if menu.items.is_empty() {
        return 0;
    }

    let item_pos = item_pos.min(menu.items.len() - 1);
    let page_size = term.list_rows().max(1);
    let page_id = item_pos / page_size;
    let page_start = page_id * page_size;
    let page_end = menu.items.len().min(page_start + page_size);
    let title_width = SCREEN_COLS - 22;
    let width = term.width_mode();

    screen::clrline(term, 4, term.rows().saturating_sub(1));

    let board = session.state.board();
    for i in page_start..page_end {
        let Some(item) = ex_menu_item(set, menu, i) else {
            continue;
        };
        term.moveto(4 + (i - page_start), 1);
        let cursor = if i == item_pos { '>' } else { ' ' };
        let mut str_time = String::new();
        let title_src;

        if item.submenu {
            title_src = item.text.clone();
            str_time = item.name.clone();
            term.print(&format!("{cursor}  [目录]  "));
        } else if item.action == EX_ARTICLE_ACTION {
            let aid = item.name.parse::<i32>().unwrap_or(0);
            let article = if aid > 0 {
                board.article_by_aid(aid)
            } else {
                None
            };
            if let Some(article) = article {
                title_src = article.title.clone();
                if let Some(when) = chrono::Local.timestamp_opt(article.sub_dt, 0).single() {
                    str_time = when.format("%Y.%m.%d").to_string();
                }
                let att = if article.attachment_count > 0 {
                    '@'
                } else {
                    ' '
                };
                term.print(&format!("{cursor} {:>7} {att}", article.aid));
            } else {
                title_src = "(文章不存在)".to_string();
                term.print(&format!("{cursor} {:>7}  ", aid));
            }
        } else {
            title_src = String::new();
            term.print(&format!("{cursor} {:>7}  ", ""));
        }

        let split = text::split_line(title_src.as_bytes(), title_width, true, width);
        let cut = split.bytes.min(title_src.len());
        let title_cut = String::from_utf8_lossy(&title_src.as_bytes()[..cut]);
        let pad = title_width.saturating_sub(split.display_len);
        term.print(&format!(
            "{title_cut}{} {}",
            " ".repeat(pad),
            ex_date_field(&str_time)
        ));
    }
    drop(board);

    0
}

/// `section_list_ex_dir_show_bottom` (`section_list_display.c:3533`).
fn ex_dir_show_bottom(
    term: &mut Terminal,
    session: &Session,
    set: &MenuSet,
    nav: &ExNav,
    item_pos: usize,
) {
    let page_size = term.list_rows().max(1);
    let mut page_id = 0usize;
    let mut page_count = 1usize;
    if let Some(menu) = nav.current(set) {
        let count = menu.items.len();
        if count > 0 {
            let pos = item_pos.min(count - 1);
            page_id = pos / page_size;
            page_count = count.div_ceil(page_size).max(1);
        }
    }
    let info = format!(
        "\x1b[33m[第\x1b[36m{}\x1b[33m/\x1b[36m{}\x1b[33m页]",
        page_id + 1,
        page_count
    );
    screen::show_bottom(term, &info, &session.username, session.login_tm);
}

/// `section_list_ex_dir_draw_screen` (`section_list_display.c:3555`): the digest directory's
/// own frame — top row, key line, the 80-column heading, rows and page footer.
fn ex_dir_draw_screen(
    term: &mut Terminal,
    session: &Session,
    set: &MenuSet,
    nav: &ExNav,
    item_pos: usize,
) -> i32 {
    let title = nav
        .current(set)
        .map(|menu| menu.title.text.as_str())
        .filter(|title| !title.is_empty())
        .unwrap_or("精华区");
    let title_width = SCREEN_COLS - 22;
    let width = term.width_mode();

    screen::clearscr(term);
    screen::show_top(
        term,
        title,
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );
    term.moveto(2, 0);
    term.print(
        "离开[\x1b[1;32m←\x1b[0;37m,\x1b[1;32me\x1b[0;37m] \
         选择[\x1b[1;32m↑\x1b[0;37m,\x1b[1;32m↓\x1b[0;37m] \
         阅读[\x1b[1;32m→\x1b[0;37m,\x1b[1;32mr\x1b[0;37m] \
         求助[\x1b[1;32mh\x1b[0;37m]\x1b[m",
    );

    term.moveto(3, 0);
    let header_title_len = text::display_width("文章标题".as_bytes(), true, width);
    term.print("\x1b[44;37m  \x1b[1;37m编  号\x1b[37m   \x1b[1;37m文章标题\x1b[37m");
    term.print(&" ".repeat(title_width.saturating_sub(header_title_len)));
    term.print(" \x1b[1;37m  日  期  \x1b[m");

    let ret = ex_dir_draw_page(term, session, set, nav, item_pos);
    ex_dir_show_bottom(term, session, set, nav, item_pos);
    ret
}

/// `section_list_ex_dir_change_pos` (`section_list_display.c:3586`): move the cursor inside a
/// page, or redraw the page and the footer when it changes page.
async fn ex_dir_change_pos(
    term: &mut Terminal,
    session: &Session,
    set: &MenuSet,
    nav: &mut ExNav,
    old_pos: usize,
    new_pos: usize,
) {
    nav.set_pos(new_pos);
    let page_size = term.list_rows().max(1);
    if old_pos / page_size != new_pos / page_size {
        ex_dir_draw_page(term, session, set, nav, new_pos);
        ex_dir_show_bottom(term, session, set, nav, new_pos);
    } else {
        ex_dir_draw_cursor(term, 4 + old_pos % page_size, false);
        ex_dir_draw_cursor(term, 4 + new_pos % page_size, true);
    }
    let _ = term.flush().await;
}

/// `PagerHooks` for an article opened from the digest directory. Its footer is the digest's
/// own bar (`display_ex_dir_article_key_handler`), without the thread switch or reply key.
struct ExDirArticleHooks<'a> {
    session: &'a mut Session,
}

impl PagerHooks for ExDirArticleHooks<'_> {
    async fn on_activity(&mut self) {
        Session::record_activity(self.session).await;
    }

    async fn key_handler(&mut self, ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
        display_ex_dir_article_key_handler(ch, ctx)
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

/// `section_article_display_once` (`section_list_display.c:676`) for the digest article reader:
/// load one cache file, page it, record it as viewed, and report the key that stopped the
/// pager (`-1` when the cache file could not be read).
async fn ex_article_display_once(
    term: &mut Terminal,
    session: &mut Session,
    aid: i32,
    cid: i32,
    line_top: &mut i64,
    line_top_total: &mut i64,
) -> i32 {
    let dir = session.root.join(VAR_ARTICLE_CACHE_DIR());
    let width = cache::width_select(term.cols());
    let cached = match cache::load_width(&dir.to_string_lossy(), cid, width) {
        Ok(Some(cached)) => cached,
        Ok(None) => {
            tracing::error!("article_cache_load(aid={aid}, cid={cid}, cols={width}) error");
            return -1;
        }
        Err(error) => {
            tracing::error!(
                "article_cache_load(aid={aid}, cid={cid}, cols={width}) error: {error}"
            );
            return -1;
        }
    };

    if let Err(e) = session.online_update(Some("VIEW_ARTICLE")).await {
        tracing::error!("user_online_update(VIEW_ARTICLE) error: {e}");
    }

    let mut line_start: i64 = 0;
    if *line_top > 0 {
        line_start = *line_top * cached.line_total as i64 / *line_top_total;
        line_start = line_start.min((cached.line_total as i64 - 1).max(0));
    }

    let lines = cached.wrapped(term.width_mode());
    let mut hooks = ExDirArticleHooks {
        session: &mut *session,
    };
    let ret = screen::display_data_ex(
        term,
        &cached.data,
        &lines,
        0,
        &mut hooks,
        DATA_READER_HELP(),
        MAX_USER_IDLE_TIME,
        Some(&mut line_start),
    )
    .await;

    if ret == KEY_RESIZE {
        *line_top = line_start;
        *line_top_total = (cached.line_total as i64).max(1);
    } else {
        *line_top = 0;
    }

    if let Err(e) = session
        .view_log
        .mark_viewed(LogBackend::for_state(&session.state), aid)
        .await
    {
        tracing::error!("article_view_log_set_viewed(aid={aid}) error: {e}");
    }

    ret as i32
}

/// `section_list_ex_article_display` (`section_list_display.c:3337`): walk the articles of the
/// digest menu the cursor is on with up/down, returning to the menu with the last article shown
/// selected. `-1` is C's refusal of a menu with no valid article under the cursor.
async fn ex_list_article_display(
    term: &mut Terminal,
    session: &mut Session,
    set: &MenuSet,
    nav: &mut ExNav,
) -> i32 {
    let Some(menu) = nav.current(set) else {
        return -1;
    };
    if menu.items.is_empty() {
        return -1;
    }
    let menu_pos = nav.current_pos();

    let mut articles: Vec<(i32, i32)> = Vec::new();
    let mut positions: Vec<usize> = Vec::new();
    let mut current_index: Option<usize> = None;
    {
        let board = session.state.board();
        for (i, item_id) in menu.items.iter().enumerate() {
            let Some(item) = set.items.get(*item_id) else {
                continue;
            };
            if item.action != EX_ARTICLE_ACTION {
                continue;
            }
            let aid = item.name.parse::<i32>().unwrap_or(0);
            if aid <= 0 {
                continue;
            }
            let Some(article) = board.article_by_aid(aid) else {
                continue;
            };
            articles.push((article.aid, article.cid));
            positions.push(i);
            if i == menu_pos {
                current_index = Some(articles.len() - 1);
            }
        }
    }

    let Some(mut current_index) = current_index else {
        tracing::error!("Invalid ex article item in menu [{}]", menu.name);
        return -1;
    };

    let mut line_top: i64 = 0;
    let mut line_top_total: i64 = 1;
    while !session.state.is_exiting() {
        let (aid, cid) = articles[current_index];
        let ret =
            ex_article_display_once(term, session, aid, cid, &mut line_top, &mut line_top_total)
                .await;
        if ret < 0 {
            break;
        }

        if ret == KEY_UP as i32 {
            if current_index == 0 {
                break;
            }
            current_index -= 1;
            line_top = 0;
            line_top_total = 1;
        } else if ret == KEY_DOWN as i32 {
            if current_index + 1 >= articles.len() {
                break;
            }
            current_index += 1;
            line_top = 0;
            line_top_total = 1;
        } else if ret == KEY_RESIZE as i32 {
            continue;
        } else if ret == KEY_CTRL_A as i32 {
            let dir = session.root.join(VAR_ARTICLE_CACHE_DIR());
            let meta = cache::load_meta(&dir.to_string_lossy(), cid)
                .ok()
                .flatten()
                .unwrap_or_default();
            crate::link_page::show(term, session, &meta).await;
            line_top = 0;
            line_top_total = 1;
        } else {
            break;
        }
    }

    nav.set_pos(positions[current_index]);

    0
}

/// `section_list_ex_dir_display` (`section_list_display.c:3619-3892`): the digest tree of one
/// board, rendered natively (since v1.14.1) rather than through `display_menu`, walked by this
/// session until it leaves it. `false` is one of the C negative returns — the board gone from
/// the pool, or a menu the loader could not read — which every caller logs before going on as
/// if the visit had succeeded.
pub async fn list_ex_dir(term: &mut Terminal, session: &mut Session, sid: i16) -> bool {
    let (ex_menu_tm, ex_menu_set) = {
        let board = session.state.board();
        let Some(section) = board.section(sid) else {
            tracing::error!("NULL pointer error");
            return false;
        };
        (section.ex_menu_tm, section.ex_menu_set.clone())
    };

    if ex_menu_tm == 0 {
        term.moveto(2, 1);
        term.clrtoeol();
        term.print("该版块精华区未开放");
        let _ = term.flush().await;
        screen::press_any_key(term).await;
        return true;
    }

    let Some(menus) = ex_menu_set else {
        tracing::error!("get_menu_shm_readonly(sid={sid}) error");
        return false;
    };
    let set = menus.as_ref();
    let mut nav = ExNav::new();
    let Some(menu) = nav.current(set) else {
        tracing::error!("Invalid ex menu set (sid={sid})");
        return true;
    };

    let count = menu.items.len();
    let mut item_pos = if count > 0 {
        nav.current_pos().min(count - 1)
    } else {
        0
    };
    nav.set_pos(item_pos);

    ex_dir_draw_screen(term, session, set, &nav, item_pos);

    while !session.state.is_exiting() {
        let Some(menu) = nav.current(set) else {
            tracing::error!("Invalid ex menu state (sid={sid})");
            break;
        };
        let count = menu.items.len();

        if count == 0 {
            term.moveto(4, 1);
            term.clrtoeol();
            term.print("没有可选项");
            screen::press_any_key(term).await;
            if nav.depth() > 0 {
                item_pos = ex_dir_leave_menu(set, &mut nav);
                ex_dir_draw_screen(term, session, set, &nav, item_pos);
                continue;
            }
            break;
        }

        if item_pos >= count {
            item_pos = 0;
        }
        nav.set_pos(item_pos);

        let _ = term.flush().await;
        let ch = term.read_key(SELECT_KEY_TIMEOUT).await;
        if ch != KEY_NULL && ch != KEY_TIMEOUT {
            session.record_activity().await;
        }

        let old_pos = item_pos;
        let page_size = term.list_rows().max(1);
        let page_id = item_pos / page_size;
        let page_count = count.div_ceil(page_size);

        match ch {
            KEY_NULL => {
                tracing::debug!("KEY_NULL");
                return true;
            }
            KEY_TIMEOUT => {
                if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                    tracing::debug!("User input timeout");
                    return true;
                }
            }
            KEY_RESIZE => {
                if screen::screen_wait_min_size(term).await < 0 {
                    return true;
                }
                ex_dir_draw_screen(term, session, set, &nav, item_pos);
            }
            KEY_H => {
                session.display_file(term, DATA_ARTICLE_HELP(), 1).await;
                ex_dir_draw_screen(term, session, set, &nav, item_pos);
            }
            KEY_ESC | KEY_LEFT | KEY_LOWER_E => {
                if nav.depth() > 0 {
                    item_pos = ex_dir_leave_menu(set, &mut nav);
                    ex_dir_draw_screen(term, session, set, &nav, item_pos);
                } else {
                    return true;
                }
            }
            KEY_HOME => {
                let new_pos = 0;
                if new_pos != item_pos {
                    ex_dir_change_pos(term, session, set, &mut nav, item_pos, new_pos).await;
                    item_pos = new_pos;
                }
            }
            KEY_END => {
                let new_pos = count - 1;
                if new_pos != item_pos {
                    ex_dir_change_pos(term, session, set, &mut nav, item_pos, new_pos).await;
                    item_pos = new_pos;
                }
            }
            KEY_UPPER_P | KEY_CTRL_B | KEY_PGUP => {
                let new_pos = if page_id > 0 {
                    (page_id * page_size - 1).min(count - 1)
                } else {
                    0
                };
                if new_pos != item_pos {
                    ex_dir_change_pos(term, session, set, &mut nav, item_pos, new_pos).await;
                    item_pos = new_pos;
                }
            }
            KEY_UPPER_N | KEY_CTRL_F | KEY_SPACE | KEY_PGDN => {
                let new_pos = if page_id + 1 < page_count {
                    ((page_id + 1) * page_size).min(count - 1)
                } else {
                    count - 1
                };
                if new_pos != item_pos {
                    ex_dir_change_pos(term, session, set, &mut nav, item_pos, new_pos).await;
                    item_pos = new_pos;
                }
            }
            KEY_LOWER_K | KEY_UP => {
                let new_pos = if item_pos > 0 {
                    item_pos - 1
                } else {
                    count - 1
                };
                if new_pos != item_pos {
                    ex_dir_change_pos(term, session, set, &mut nav, old_pos, new_pos).await;
                    item_pos = new_pos;
                }
            }
            KEY_LOWER_J | KEY_DOWN => {
                let new_pos = if item_pos + 1 < count {
                    item_pos + 1
                } else {
                    0
                };
                if new_pos != item_pos {
                    ex_dir_change_pos(term, session, set, &mut nav, old_pos, new_pos).await;
                    item_pos = new_pos;
                }
            }
            CR | KEY_RIGHT | KEY_R => 'arm: {
                let Some(item) = ex_menu_item(set, menu, item_pos) else {
                    break 'arm;
                };

                if item.submenu {
                    if item.action == ".." {
                        if nav.depth() > 0 {
                            item_pos = ex_dir_leave_menu(set, &mut nav);
                            ex_dir_draw_screen(term, session, set, &nav, item_pos);
                        } else {
                            return true;
                        }
                    } else {
                        if nav.depth() >= crate::menu::MAX_MENU_DEPTH - 1 {
                            tracing::error!(
                                "Menu [{}] is nested past {} levels",
                                menu.name,
                                crate::menu::MAX_MENU_DEPTH
                            );
                            break 'arm;
                        }
                        let Some(dest) = item.action_menu_id else {
                            tracing::error!("Invalid ex submenu [{}]", item.action);
                            break 'arm;
                        };
                        if set.menu(dest).is_none() {
                            tracing::error!("Invalid ex submenu [{}]", item.action);
                            break 'arm;
                        }
                        nav.set_pos(item_pos);
                        nav.push(dest);
                        item_pos = 0;
                        ex_dir_draw_screen(term, session, set, &nav, item_pos);
                    }
                } else if item.action == EX_ARTICLE_ACTION {
                    nav.set_pos(item_pos);
                    if ex_list_article_display(term, session, set, &mut nav).await < 0 {
                        tracing::error!("section_list_ex_article_display(sid={sid}) error");
                    }
                    let Some(menu) = nav.current(set) else {
                        break 'arm;
                    };
                    item_pos = nav.current_pos();
                    if item_pos >= menu.items.len() {
                        item_pos = 0;
                    }
                    ex_dir_draw_screen(term, session, set, &nav, item_pos);
                }
            }
            _ => {}
        }
    }

    true
}

/// `list_ex_section` (`menu_proc.c:366-388`): a `LIST_EX_SECTION` item names a board, and the
/// board's digest tree opens instead of its article list. `false` is C's `-1` — a board the pool
/// does not have, which `menu_control` passes straight back and its caller treats as `NOREDRAW`;
/// every other answer, including a menu that failed to open, asks for a redraw.
pub async fn list_ex_section(term: &mut Terminal, session: &mut Session, sname: &str) -> bool {
    let Some(sid) = session
        .state
        .board()
        .section_by_name(sname)
        .map(|section| section.sid)
    else {
        tracing::error!("Section {sname} not found");
        return false;
    };

    if !list_ex_dir(term, session, sid).await {
        tracing::error!("section_list_ex_dir_display(sid={sid}) error");
    }

    true
}

/// `view_ex_article` (`menu_proc.c:281-364`): a `VIEW_EX_ARTICLE` item carries the `AID` as its
/// name, so the digest reader starts from an id rather than from a row of a list. `false` is C's
/// `NOREDRAW`, which leaves the digest menu on the screen exactly as the reader left it.
pub async fn view_ex_article(term: &mut Terminal, session: &mut Session, param: &str) -> bool {
    // `atoi(param)`: anything that is not a number is 0, and 0 is not an article.
    let aid = param.parse::<i32>().unwrap_or_default();

    let cid = {
        let board = session.state.board();
        match board.article_by_aid(aid) {
            Some(article) => article.cid,
            None => {
                tracing::error!("article_block_find_by_aid({aid}) error");
                return false;
            }
        }
    };

    if let Err(e) = session.online_update(Some("VIEW_ARTICLE")).await {
        tracing::error!("user_online_update(VIEW_ARTICLE) error: {e}");
    }

    let dir = session.root.join(VAR_ARTICLE_CACHE_DIR());
    // `line_top` / `line_top_total` of `menu_proc.c:331-335`, kept across a resize.
    let mut line_top: i64 = 0;
    let mut line_top_total: i64 = 1;

    loop {
        let width = cache::width_select(term.cols());
        let cache = match cache::load_width(&dir.to_string_lossy(), cid, width) {
            Ok(Some(cached)) => cached,
            Ok(None) => {
                tracing::error!("article_cache_load(aid={aid}, cid={cid}, cols={width}) error");
                return false;
            }
            Err(error) => {
                tracing::error!(
                    "article_cache_load(aid={aid}, cid={cid}, cols={width}) error: {error}"
                );
                return false;
            }
        };

        // The width buckets are rendered apart, so keep the relative position of the top line.
        let mut line_start: i64 = 0;
        if line_top > 0 {
            line_start = line_top * cache.line_total as i64 / line_top_total;
            line_start = line_start.min((cache.line_total as i64 - 1).max(0));
        }

        let lines = cache.wrapped(term.width_mode());
        let mut hooks = ExArticleHooks { session };
        let mut ret = screen::display_data_ex(
            term,
            &cache.data,
            &lines,
            0,
            &mut hooks,
            DATA_READER_HELP(),
            MAX_USER_IDLE_TIME,
            Some(&mut line_start),
        )
        .await;

        if ret == KEY_RESIZE {
            line_top = line_start;
            line_top_total = (cache.line_total as i64).max(1);
        }

        if ret == KEY_CTRL_A {
            let meta = cache::load_meta(&dir.to_string_lossy(), cid)
                .ok()
                .flatten()
                .unwrap_or_default();
            crate::link_page::show(term, session, &meta).await;
            line_top = 0;
            line_top_total = 1;
            ret = KEY_RESIZE;
        }

        if ret != KEY_RESIZE || term.is_exiting() {
            break;
        }
    }

    if let Err(e) = session
        .view_log
        .mark_viewed(LogBackend::for_state(&session.state), aid)
        .await
    {
        tracing::error!("article_view_log_set_viewed(aid={aid}) error: {e}");
    }

    true
}

/// `PagerHooks` for a post read out of a digest menu: the session does the bookkeeping and the
/// status bar is the one `display_ex_article_key_handler` writes.
struct ExArticleHooks<'a> {
    session: &'a mut Session,
}

impl PagerHooks for ExArticleHooks<'_> {
    async fn on_activity(&mut self) {
        Session::record_activity(self.session).await;
    }

    async fn key_handler(&mut self, ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
        ex_article_key_handler(ch, ctx)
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

/// `display_ex_article_key_handler` (`menu_proc.c:264-279`): the `case 0` of the C switch, which
/// writes the status bar, and `Ctrl-A` for the link page. Every other key answers 0 and no key
/// is rewritten, so the digest reader has no thread switch, no reply and no end-of-file exit; it
/// leaves with the Esc and Left that [`screen::display_data`] handles itself, or with `h` into
/// the help file.
pub fn ex_article_key_handler(ch: &mut u32, ctx: &mut DisplayCtx) -> i32 {
    if *ch == 0 {
        ctx.msg = MSG_EX.to_string();
    }
    if *ch == KEY_CTRL_A {
        return 1;
    }
    0
}

/// `locate_article` (`menu_proc.c:478-498`): a `LOCATE_ARTICLE` item's `sname|aid` parameter,
/// which is how the top-ten menu opens a board on one post. `false` is C's `NOREDRAW` for a
/// parameter that does not split.
pub async fn locate_article_menu(term: &mut Terminal, session: &mut Session, param: &str) -> bool {
    let Some((sname, aid)) = param.split_once('|') else {
        tracing::error!("top10_locate({param}) error: invalid parameter");
        return false;
    };
    let aid = aid.parse::<i32>().unwrap_or(0);

    if let Err(e) = Listing::run(term, session, sname, aid).await {
        tracing::error!("section_list_display({sname}, {aid}) error: {e:?}");
    }
    true
}

// ---------------------------------------------------------------------------
// Section prefix search and the native section views (`section_list_display.c:1834-3314`)
// ---------------------------------------------------------------------------

/// `section_list_search_select`'s grid: 3 columns of 20 rows, 60 candidates shown and the
/// count compared against the same product so "还有更多..." appears past it.
const SEARCH_SECTIONS_PER_LINE: usize = 3;
const SEARCH_MAX_LINES: usize = 20;
const SEARCH_MAX_DISPLAY: usize = SEARCH_SECTIONS_PER_LINE * SEARCH_MAX_LINES;

/// `SECTION_BOARD_HINT` (`section_list_display.c:2042-2048`, v1.16): the KBS-style hint line of
/// the native board views (all, class, favour and excerption boards).
pub const SECTION_BOARD_HINT: &str = "  主选单[\x1b[1;32m←\x1b[0;37m,\x1b[1;32me\x1b[0;37m] \
     阅读[\x1b[1;32m→\x1b[0;37m,\x1b[1;32mr\x1b[0;37m] \
     选择[\x1b[1;32m↑\x1b[0;37m,\x1b[1;32m↓\x1b[0;37m] \
     添加[\x1b[1;32ma\x1b[0;37m,\x1b[1;32mA\x1b[0;37m] \
     搜寻[\x1b[1;32m/\x1b[0;37m] 求助[\x1b[1;32mh\x1b[0;37m]";

/// `SECTION_GROUP_HEADER` (`section_list_display.c:2050-2051`).
pub const SECTION_GROUP_HEADER: &str = "\x1b[44;37m    \x1b[1;37m版块数量  栏目名称                        中  文  叙  述                    \x1b[m";

/// `SECTION_BOARD_HEADER` (`section_list_display.c:2053-2054`).
pub const SECTION_BOARD_HEADER: &str = "\x1b[44;37m    \x1b[1;37m文章数量  版块名称              栏  目    中  文  叙  述        版  主      \x1b[m";

/// `SECTION_EX_BOARD_HEADER` (`section_list_display.c:2055-2056`, v1.16): the excerption
/// board list's last column is the update time instead of the masters.
pub const SECTION_EX_BOARD_HEADER: &str = "\x1b[44;37m    \x1b[1;37m文章数量  版块名称              栏  目    中  文  叙  述        更新时间    \x1b[m";

/// `SECTION_SEARCH_PROMPT` (`section_list_display.c:1834`, v1.16).
const SECTION_SEARCH_PROMPT: &str = "查找版块: ";
/// `SECTION_GROUP_SEARCH_PROMPT` (`section_list_display.c:2990`, v1.16).
const SECTION_GROUP_SEARCH_PROMPT: &str = "查找栏目: ";

/// `enum _section_board_filter_t` (`section_list_display.c:2008-2015`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SectionBoardFilter {
    #[allow(dead_code)]
    Group,
    All,
    Class,
    Favor,
    /// `SECTION_BOARD_FILTER_EX_CLASS` (`section_list_display.c:2014`, v1.16).
    ExClass,
}

/// `SECTION_BOARD_ENTRY` (`section_list_display.c:2017-2032`): one snapshot of a section row and the class it
/// belongs to, so the screen is drawn from one reload generation.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SectionBoardEntry {
    pub sid: i32,
    pub class_id: i32,
    pub section_sort_order: i32,
    pub visible_article_count: i32,
    pub read_user_level: i32,
    pub class_name: String,
    pub class_title: String,
    pub sname: String,
    pub stitle: String,
    pub master_list: String,
    /// `ex_article_count` / `ex_menu_tm` (`section_list_display.c:2029-2030`, v1.16).
    pub ex_article_count: i32,
    pub ex_menu_tm: i64,
    /// `int is_favor` (`section_list_display.c:2031`, v1.16.1): whether this board is in the
    /// session's favorite list; the row prints `@` in the marker column.
    pub is_favor: bool,
}

/// `SECTION_GROUP_ENTRY` (`section_list_display.c:2034-2040`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SectionGroupEntry {
    pub class_id: i32,
    pub section_count: i32,
    pub class_name: String,
    pub class_title: String,
}

/// `section_board_group_visible` (`section_list_display.c:2058-2061`).
fn section_board_group_visible(session: &Session) -> bool {
    session.privs.check_global(S_LIST) && session.privs.checklevel2(0)
}

/// `section_board_entry_visible` (`section_list_display.c:2063-2068`).
fn section_board_entry_visible(session: &Session, entry: &SectionBoardEntry) -> bool {
    session.privs.check_global(S_LIST)
        && session.privs.checkpriv(entry.sid as i16, S_LIST)
        && session.privs.checklevel2(entry.read_user_level)
}

/// `section_board_entry_favor_visible` (`section_list_display.c:2070-2078`): the same `favor_section_filter`
/// handler a `use_filter` menu runs, with the section's id in `priv` and its read level.
fn section_board_entry_favor_visible(session: &Session, entry: &SectionBoardEntry) -> bool {
    let item = MenuItem {
        row: 0,
        col: 0,
        action: String::new(),
        action_menu_id: None,
        action_cmd: None,
        submenu: false,
        priv_mask: entry.sid,
        level: entry.read_user_level,
        name: String::new(),
        text: String::new(),
    };
    MenuView::filter_allows(session, Action::FavorSectionFilter, &item)
}

/// `section_board_snapshot` (`section_list_display.c:2080-2227`). C's global read lock and per-section read locks
/// have no counterpart under the port's single board lock: the whole walk runs under one
/// board guard, which is the same consistency guarantee as the reload lock there.
fn section_board_snapshot(
    session: &Session,
    filter: SectionBoardFilter,
    class_id: i32,
) -> Vec<SectionBoardEntry> {
    let board = session.state.board();
    let section_cnt = board.sections.len().min(MAX_SECTION);
    let order_cnt = board.order_indexes.len().min(section_cnt);
    let mut entries = Vec::new();

    for &index in board.order_indexes.iter().take(order_cnt) {
        if index >= section_cnt {
            tracing::error!("Invalid section order index {index}");
            continue;
        }
        let section = &board.sections[index];
        if !section.enable {
            continue;
        }
        if matches!(
            filter,
            SectionBoardFilter::Class | SectionBoardFilter::ExClass
        ) && section.class_id != class_id
        {
            continue;
        }
        let (class_name, class_title) = match board.class_find_by_id(section.class_id) {
            Some(class) => (class.name.clone(), class.title.clone()),
            None => (String::new(), String::new()),
        };
        let entry = SectionBoardEntry {
            sid: section.sid as i32,
            class_id: section.class_id,
            section_sort_order: section.section_sort_order,
            visible_article_count: section.visible_article_count,
            read_user_level: section.read_user_level,
            class_name,
            class_title,
            sname: section.sname.clone(),
            stitle: section.stitle.clone(),
            master_list: section.master_list.clone(),
            ex_article_count: section.ex_article_count,
            ex_menu_tm: section.ex_menu_tm,
            is_favor: session.section_favor.is_favor(section.sid as i32),
        };

        let include = match filter {
            SectionBoardFilter::Group => true,
            SectionBoardFilter::All | SectionBoardFilter::Class | SectionBoardFilter::ExClass => {
                section_board_entry_visible(session, &entry)
            }
            SectionBoardFilter::Favor => section_board_entry_favor_visible(session, &entry),
        };
        if include {
            entries.push(entry);
        }
    }

    entries
}

/// `section_board_group_snapshot` (`section_list_display.c:2229-2346`, v1.16): classes in the
/// order their first readable section appears, each counting the enabled sections of its class
/// that this user may read. C walks the pool's order indexes directly under the section locks
/// instead of building the full board-entry array first; the port reads the same fields under
/// its board guard.
fn section_board_group_snapshot(session: &Session) -> Vec<SectionGroupEntry> {
    let board = session.state.board();
    let section_cnt = board.sections.len().min(MAX_SECTION);
    let order_cnt = board.order_indexes.len().min(section_cnt);
    let mut groups: Vec<SectionGroupEntry> = Vec::new();
    let group_visible = section_board_group_visible(session);

    for &index in board.order_indexes.iter().take(order_cnt) {
        if index >= section_cnt {
            tracing::error!("Invalid section order index {index}");
            continue;
        }
        let section = &board.sections[index];
        if !(section.enable
            && group_visible
            && session.privs.checkpriv(section.sid, S_LIST)
            && session.privs.checklevel2(section.read_user_level))
        {
            continue;
        }
        let class_id = section.class_id;
        if let Some(group) = groups.iter_mut().find(|group| group.class_id == class_id) {
            group.section_count += 1;
        } else {
            if groups.len() >= MAX_CLASS {
                continue;
            }
            let (class_name, class_title) = match board.class_find_by_id(class_id) {
                Some(class) => (class.name.clone(), class.title.clone()),
                None => (String::new(), String::new()),
            };
            groups.push(SectionGroupEntry {
                class_id,
                section_count: 1,
                class_name,
                class_title,
            });
        }
    }
    groups
}

/// `ispace`? No: the C master trim uses `isspace` (`section_list_display.c:2370-2382`), so
/// vertical tab counts too where [`char::is_ascii_whitespace`] leaves it out.
fn is_c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | 0x0b | 0x0c | b'\r')
}

/// `section_board_format_group` (`section_list_display.c:2348-2357`): `%6d ＋  %s%*s[%s]`, the name padded to 32
/// **bytes** exactly as C's `strlen` does.
pub fn section_board_format_group(group: &SectionGroupEntry) -> String {
    let pad = 32usize.saturating_sub(group.class_name.len());
    format!(
        "{:>6} ＋  {}{}[{}]",
        group.section_count,
        group.class_name,
        " ".repeat(pad),
        group.class_title
    )
}

/// `section_board_format_entry` (`section_list_display.c:2359-2403`): only the highest-ranked master is shown,
/// the name padded to 20 bytes and the two Chinese columns measured in the widest width mode.
pub fn section_board_format_entry(entry: &SectionBoardEntry) -> String {
    let bytes = entry.master_list.as_bytes();
    let mut start = 0;
    while start < bytes.len() && is_c_space(bytes[start]) {
        start += 1;
    }
    let mut end = start;
    while end < bytes.len() && !is_c_space(bytes[end]) {
        end += 1;
    }
    let master = &entry.master_list[start..end];

    let sname_pad = 20usize.saturating_sub(entry.sname.len());
    let class_width =
        text::display_width(entry.class_title.as_bytes(), true, text::WIDTH_MODE_WIDEST);
    let stitle_width = text::display_width(entry.stitle.as_bytes(), true, text::WIDTH_MODE_WIDEST);
    let tail = if master.is_empty() {
        "诚征版主中"
    } else {
        master
    };
    format!(
        "{:>6} ＋ {}{}{}[{}]{}{}{}{}",
        entry.visible_article_count,
        if entry.is_favor { '@' } else { ' ' },
        entry.sname,
        " ".repeat(sname_pad),
        entry.class_title,
        " ".repeat(10usize.saturating_sub(class_width)),
        entry.stitle,
        " ".repeat(22usize.saturating_sub(stitle_width)),
        tail
    )
}

/// `section_board_format_ex_entry` (`section_list_display.c:2405-2432`, v1.16): the excerption
/// board row, whose fourth column is the digest update date (or blank when none was stamped).
pub fn section_board_format_ex_entry(entry: &SectionBoardEntry) -> String {
    let date_str = if entry.ex_menu_tm > 0 {
        match chrono::Local.timestamp_opt(entry.ex_menu_tm, 0).single() {
            Some(when) => when.format("%Y.%m.%d").to_string(),
            None => String::new(),
        }
    } else {
        String::new()
    };
    let sname_pad = 20usize.saturating_sub(entry.sname.len());
    let class_width =
        text::display_width(entry.class_title.as_bytes(), true, text::WIDTH_MODE_WIDEST);
    let stitle_width = text::display_width(entry.stitle.as_bytes(), true, text::WIDTH_MODE_WIDEST);
    format!(
        "{:>6} ＋ {}{}{}[{}]{}{}{}{}{}",
        entry.ex_article_count,
        if entry.is_favor { '@' } else { ' ' },
        entry.sname,
        " ".repeat(sname_pad),
        entry.class_title,
        " ".repeat(10usize.saturating_sub(class_width)),
        entry.stitle,
        " ".repeat(22usize.saturating_sub(stitle_width)),
        date_str,
        ""
    )
}

fn section_board_format_entry_for(entry: &SectionBoardEntry, is_ex: bool) -> String {
    if is_ex {
        section_board_format_ex_entry(entry)
    } else {
        section_board_format_entry(entry)
    }
}

/// `section_board_draw_row` (`section_list_display.c:2436-2452`, v1.16): `split_line` cuts the
/// row to the columns left after column 2; the text starts in column 4 and the selection
/// cursor is drawn separately once every row is on screen.
fn section_board_draw_row(term: &mut Terminal, row: usize, text: &str) {
    let max_len = term.cols().saturating_sub(3).max(1);
    let split = text::split_line(text.as_bytes(), max_len, false, term.width_mode());
    let cut = split.bytes.min(text.len());
    let line = String::from_utf8_lossy(&text.as_bytes()[..cut]).into_owned();

    term.moveto(row, 1);
    term.print(" ");
    term.moveto(row, 4);
    term.print(&line);
}

/// `section_board_draw_groups` (`section_list_display.c:2454-2473`, v1.16).
fn section_board_draw_groups(term: &mut Terminal, groups: &[SectionGroupEntry], item_pos: usize) {
    let page_size = term.list_rows().max(1);
    let page_start = (item_pos / page_size) * page_size;
    let page_end = groups.len().min(page_start + page_size);

    screen::clrline(term, 4, 3 + page_size);
    for (i, group) in groups.iter().enumerate().take(page_end).skip(page_start) {
        let text = section_board_format_group(group);
        section_board_draw_row(term, 4 + (i - page_start), &text);
    }
    if !groups.is_empty() {
        term.moveto(4 + (item_pos - page_start), 1);
        term.print(">");
    }
}

/// `section_board_draw_entries` (`section_list_display.c:2475-2495`, v1.16).
fn section_board_draw_entries(
    term: &mut Terminal,
    entries: &[SectionBoardEntry],
    item_pos: usize,
    is_ex: bool,
) {
    let page_size = term.list_rows().max(1);
    let page_start = (item_pos / page_size) * page_size;
    let page_end = entries.len().min(page_start + page_size);

    screen::clrline(term, 4, 3 + page_size);
    for (i, entry) in entries.iter().enumerate().take(page_end).skip(page_start) {
        let text = section_board_format_entry_for(entry, is_ex);
        section_board_draw_row(term, 4 + (i - page_start), &text);
    }
    if !entries.is_empty() {
        term.moveto(4 + (item_pos - page_start), 1);
        term.print(">");
    }
}

/// `section_board_draw_screen` (`section_list_display.c:2497-2506`).
fn section_board_draw_screen(
    term: &mut Terminal,
    session: &Session,
    title: &str,
    group_view: bool,
) {
    section_board_draw_screen_with_header(
        term,
        session,
        title,
        if group_view {
            SECTION_GROUP_HEADER
        } else {
            SECTION_BOARD_HEADER
        },
    );
}

/// `section_ex_board_draw_screen` (`section_list_display.c:2508-2517`, v1.16): the excerption
/// board list keeps the same hint line and swaps the header's last column to the update time.
fn section_ex_board_draw_screen(term: &mut Terminal, session: &Session, title: &str) {
    section_board_draw_screen_with_header(term, session, title, SECTION_EX_BOARD_HEADER);
}

fn section_board_draw_screen_with_header(
    term: &mut Terminal,
    session: &Session,
    title: &str,
    header: &str,
) {
    screen::clearscr(term);
    screen::show_top(
        term,
        title,
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );
    term.moveto(2, 0);
    term.print(SECTION_BOARD_HINT);
    term.moveto(3, 0);
    term.print(header);
    screen::show_bottom(term, "", &session.username, session.login_tm);
}

/// `section_board_notice_empty` (`section_list_display.c:2519-2525`).
async fn section_board_notice_empty(term: &mut Terminal) {
    term.moveto(2, 0);
    term.clrtoeol();
    term.print("没有可选项");
    screen::press_any_key(term).await;
}

/// `section_board_move_pos` (`section_list_display.c:2527-2570`): the cursor rules of the native section views,
/// with the window's list rows passed in where C reads `screen_list_rows()`.
pub fn section_board_move_pos(item_pos: i32, item_count: i32, ch: u32, page_size: i32) -> i32 {
    let page_size = page_size.max(1);
    if item_count <= 0 {
        return 0;
    }
    let mut item_pos = item_pos;
    if item_pos >= item_count {
        item_pos = item_count - 1;
    }
    if item_pos < 0 {
        item_pos = 0;
    }

    match ch {
        KEY_HOME => 0,
        KEY_DOLLAR | KEY_END => item_count - 1,
        KEY_UP => {
            if item_pos > 0 {
                item_pos - 1
            } else {
                item_count - 1
            }
        }
        KEY_DOWN => {
            if item_pos + 1 < item_count {
                item_pos + 1
            } else {
                0
            }
        }
        KEY_CTRL_B | KEY_PGUP => {
            let page_id = item_pos / page_size;
            if page_id > 0 {
                page_id * page_size - 1
            } else {
                item_count - 1
            }
        }
        KEY_CTRL_F | KEY_SPACE | KEY_PGDN => {
            let page_id = item_pos / page_size;
            let page_count = (item_count + page_size - 1) / page_size;
            if page_id + 1 < page_count {
                (page_id + 1) * page_size
            } else {
                0
            }
        }
        _ => item_pos,
    }
}

/// `section_board_filter_entries` (`section_list_display.c:2583-2599`, v1.16): the rows whose
/// name starts with the typed prefix, ASCII case-insensitive like `strncasecmp`.
fn section_board_filter_entries(
    entries: &[SectionBoardEntry],
    prefix: &[u8],
) -> Vec<SectionBoardEntry> {
    entries
        .iter()
        .filter(|entry| {
            entry.sname.len() >= prefix.len()
                && entry.sname.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix)
        })
        .cloned()
        .collect()
}

/// The text rule shared by the three inline searches (`section_list_display.c:2620-2632` and
/// `3039-3051`): ASCII alphanumerics and `_`, no longer than the name column.
fn valid_search_prefix(buffer: &[u8], max_len: usize) -> bool {
    buffer.len() <= max_len
        && buffer
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
}

/// The cursor column the inline search keeps at the end of the prompt and typed prefix.
fn search_cursor_col(term: &mut Terminal, prompt: &str, buffer: &[u8]) -> usize {
    1 + term.width(prompt.as_bytes(), true) + term.width(buffer, true)
}

/// `section_board_inline_search` (`section_list_display.c:2660-2702`, v1.16): the live prefix
/// filter on the board list. `Err(())` is C's `-1` (the input lost the client); `Ok(Some)`
/// opens the first match chosen with Enter; `Ok(None)` is a cancelled search.
async fn section_board_inline_search(
    term: &mut Terminal,
    entries: &[SectionBoardEntry],
    base_item_pos: i32,
    is_ex: bool,
) -> Result<Option<String>, ()> {
    let mut matches: Vec<SectionBoardEntry> = Vec::new();
    let mut selected: Option<String> = None;

    term.moveto(2, 0);
    term.clrtoeol();
    term.moveto(2, 1);
    term.print(SECTION_SEARCH_PROMPT);
    let _ = term.flush().await;

    let result = screen::str_input_with_handler(
        term,
        SECTION_NAME_MAX_LEN + 1,
        screen::Echo::On,
        MAX_USER_IDLE_TIME,
        |buffer, key, term| {
            if key == KEY_ESC
                || key == crate::term::key::ctrl(b'C')
                || (key == CR && buffer.is_empty())
            {
                return false;
            }

            if buffer.is_empty() {
                section_board_draw_entries(term, entries, base_item_pos as usize, is_ex);
            } else if !valid_search_prefix(buffer, SECTION_NAME_MAX_LEN) {
                section_board_draw_entries(term, &[], 0, is_ex);
            } else {
                matches = section_board_filter_entries(entries, buffer);
                section_board_draw_entries(term, &matches, 0, is_ex);

                if key == CR && !matches.is_empty() {
                    selected = Some(matches[0].sname.clone());
                    let col = search_cursor_col(term, SECTION_SEARCH_PROMPT, buffer);
                    term.moveto(2, col);
                    return false;
                }
            }

            let col = search_cursor_col(term, SECTION_SEARCH_PROMPT, buffer);
            term.moveto(2, col);
            true
        },
    )
    .await;

    match result {
        None => Err(()),
        Some(_) => Ok(selected),
    }
}

/// `section_group_filter_entries` (`section_list_display.c:3003-3019`, v1.16).
fn section_group_filter_entries(
    groups: &[SectionGroupEntry],
    prefix: &[u8],
) -> Vec<SectionGroupEntry> {
    groups
        .iter()
        .filter(|group| {
            group.class_name.len() >= prefix.len()
                && group.class_name.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix)
        })
        .cloned()
        .collect()
}

/// `section_group_inline_search` (`section_list_display.c:3081-3124`, v1.16): the live category
/// filter on the category list. Answers the chosen class's id and title.
async fn section_group_inline_search(
    term: &mut Terminal,
    groups: &[SectionGroupEntry],
    base_item_pos: i32,
) -> Result<Option<(i32, String)>, ()> {
    let mut matches: Vec<SectionGroupEntry> = Vec::new();
    let mut selected: Option<(i32, String)> = None;

    term.moveto(2, 0);
    term.clrtoeol();
    term.moveto(2, 1);
    term.print(SECTION_GROUP_SEARCH_PROMPT);
    let _ = term.flush().await;

    let result = screen::str_input_with_handler(
        term,
        SECTION_CLASS_NAME_MAX_LEN + 1,
        screen::Echo::On,
        MAX_USER_IDLE_TIME,
        |buffer, key, term| {
            if key == KEY_ESC
                || key == crate::term::key::ctrl(b'C')
                || (key == CR && buffer.is_empty())
            {
                return false;
            }

            if buffer.is_empty() {
                section_board_draw_groups(term, groups, base_item_pos as usize);
            } else if !valid_search_prefix(buffer, SECTION_CLASS_NAME_MAX_LEN) {
                section_board_draw_groups(term, &[], 0);
            } else {
                matches = section_group_filter_entries(groups, buffer);
                section_board_draw_groups(term, &matches, 0);

                if key == CR && !matches.is_empty() {
                    selected = Some((matches[0].class_id, matches[0].class_title.clone()));
                    let col = search_cursor_col(term, SECTION_GROUP_SEARCH_PROMPT, buffer);
                    term.moveto(2, col);
                    return false;
                }
            }

            let col = search_cursor_col(term, SECTION_GROUP_SEARCH_PROMPT, buffer);
            term.moveto(2, col);
            true
        },
    )
    .await;

    match result {
        None => Err(()),
        Some(_) => Ok(selected),
    }
}

/// `section_list_board_display` (`section_list_display.c:2706-2968`, v1.16): the shared loop
/// of the all-boards, class, favourites and excerption views. C's `void` answer is `()`;
/// a snapshot error has no analogue because the snapshot runs under one board guard.
async fn section_list_board_display(
    term: &mut Terminal,
    session: &mut Session,
    filter: SectionBoardFilter,
    class_id: i32,
    title: &str,
) {
    let is_ex = filter == SectionBoardFilter::ExClass;
    let mut item_pos: i32 = 0;
    let mut full_redraw = true;
    let mut need_redraw = true;
    let mut entries: Vec<SectionBoardEntry> = Vec::new();
    let mut entry_count: i32 = 0;

    while !session.state.is_exiting() {
        if full_redraw || need_redraw {
            entries = section_board_snapshot(session, filter, class_id);
            entry_count = entries.len() as i32;
            if entry_count == 0 {
                section_board_notice_empty(term).await;
                return;
            }
            if item_pos >= entry_count {
                item_pos = entry_count - 1;
            }
            if item_pos < 0 {
                item_pos = 0;
            }
            let pos = item_pos as usize;

            if full_redraw {
                if is_ex {
                    section_ex_board_draw_screen(term, session, title);
                } else {
                    section_board_draw_screen(term, session, title, false);
                }
                full_redraw = false;
            }
            section_board_draw_entries(term, &entries, pos, is_ex);
            let _ = term.flush().await;
            need_redraw = false;
        }

        let ch = term.read_key(SELECT_KEY_TIMEOUT).await;
        if ch != KEY_NULL && ch != KEY_TIMEOUT {
            session.record_activity().await;
        }

        match ch {
            KEY_NULL => return,
            KEY_TIMEOUT => {
                if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                    return;
                }
                continue;
            }
            KEY_ESC | KEY_LEFT | KEY_LOWER_E => return,
            CR | KEY_RIGHT | KEY_R => {
                let sname = entries[item_pos as usize].sname.clone();
                if is_ex {
                    list_ex_section(term, session, &sname).await;
                } else {
                    list_section(term, session, &sname).await;
                }
                full_redraw = true;
            }
            KEY_SLASH => {
                match section_board_inline_search(term, &entries, item_pos, is_ex).await {
                    Err(()) => return,
                    Ok(Some(sname)) => {
                        if is_ex {
                            list_ex_section(term, session, &sname).await;
                        } else if list_ex_dir_or_list(term, session, &sname).await < 0 {
                            tracing::error!("section_list_display({sname}) error");
                        }
                    }
                    Ok(None) => {}
                }
                full_redraw = true;
            }
            KEY_LOWER_A | KEY_D => {
                if !session.state.feature_available(BackendFeature::Favor) {
                    screen::feature_unavailable(term).await;
                    full_redraw = true;
                } else {
                    let set = ch == KEY_LOWER_A;
                    let sid = entries[item_pos as usize].sid;
                    let sname = entries[item_pos as usize].sname.clone();
                    let mut confirmed = true;
                    if !set {
                        let prompt = format!("确定删除收藏版块 {sname} 吗[y/N]? ");
                        term.moveto(1, 0);
                        term.clrtoeol();
                        let answer =
                            screen::get_data(term, 1, 1, &prompt, b"N", 2, 1, MAX_USER_IDLE_TIME)
                                .await;
                        confirmed = answer
                            .as_deref()
                            .and_then(|b| b.first())
                            .map(|b| b.to_ascii_uppercase())
                            == Some(b'Y');
                    }
                    if confirmed {
                        match session
                            .section_favor
                            .mark(LogBackend::for_state(&session.state), sid, set)
                            .await
                        {
                            Err(e) => {
                                tracing::error!(
                                    "section_favor_set(sid={sid}, {}) error: {e}",
                                    set as i32
                                );
                            }
                            Ok(SectionMarked::Limited) => {
                                screen::clearscr(term);
                                term.print("收藏数量已达上限");
                                let _ = term.flush().await;
                                screen::press_any_key(term).await;
                                full_redraw = true;
                            }
                            Ok(SectionMarked::Unchanged) => {
                                if !set {
                                    full_redraw = true;
                                }
                            }
                            Ok(_) => {
                                if set {
                                    need_redraw = true;
                                } else {
                                    full_redraw = true;
                                }
                            }
                        }
                    } else {
                        full_redraw = true;
                    }
                }
            }
            KEY_UPPER_A => {
                if !session.state.feature_available(BackendFeature::Favor) {
                    screen::feature_unavailable(term).await;
                    full_redraw = true;
                } else {
                    match section_list_search_select(term, session).await {
                        Err(()) => {
                            tracing::error!("section_list_search_select() error");
                        }
                        Ok(Some(sname)) => {
                            let sid = session
                                .state
                                .board()
                                .section_by_name(&sname)
                                .map(|section| section.sid as i32);
                            match sid {
                                None => {
                                    tracing::error!("Section {sname} not found");
                                }
                                Some(sid) => {
                                    let prompt = format!("确定收藏版块 {sname} 吗(Y/n)? ");
                                    term.moveto(1, 0);
                                    term.clrtoeol();
                                    if let Some(answer) = screen::get_data(
                                        term,
                                        1,
                                        1,
                                        &prompt,
                                        b"Y",
                                        2,
                                        1,
                                        MAX_USER_IDLE_TIME,
                                    )
                                    .await
                                    {
                                        if answer.first().map_or(true, |&b| b != b'n' && b != b'N')
                                        {
                                            match session
                                                .section_favor
                                                .mark(
                                                    LogBackend::for_state(&session.state),
                                                    sid,
                                                    true,
                                                )
                                                .await
                                            {
                                                Err(e) => {
                                                    tracing::error!(
                                                        "section_favor_set(sid={sid}, 1) error: {e}"
                                                    );
                                                }
                                                Ok(SectionMarked::Limited) => {
                                                    screen::clearscr(term);
                                                    term.print("收藏数量已达上限");
                                                    let _ = term.flush().await;
                                                    screen::press_any_key(term).await;
                                                }
                                                Ok(_) => {}
                                            }
                                        }
                                    }
                                }
                            }
                        }
                        Ok(None) => {}
                    }
                    full_redraw = true;
                }
            }
            KEY_H => {
                session.display_file(term, DATA_ARTICLE_HELP(), 1).await;
                full_redraw = true;
            }
            KEY_UPPER_H => {
                crate::bbs::show_top10_menu(term, session).await;
                full_redraw = true;
            }
            KEY_UP | KEY_DOWN | KEY_PGUP | KEY_PGDN | KEY_HOME | KEY_END | KEY_CTRL_B
            | KEY_CTRL_F | KEY_SPACE | KEY_DOLLAR => {
                let new_pos =
                    section_board_move_pos(item_pos, entry_count, ch, term.list_rows() as i32);
                if new_pos != item_pos {
                    item_pos = new_pos;
                    need_redraw = true;
                }
            }
            KEY_RESIZE => {
                if screen::screen_wait_min_size(term).await < 0 {
                    return;
                }
                full_redraw = true;
            }
            _ => {}
        }
    }
}

/// `section_list_display` returns `0` in C and logs its own failures; the port only needs the
/// error sign for the inline search's log line.
async fn list_ex_dir_or_list(term: &mut Terminal, session: &mut Session, sname: &str) -> i32 {
    list_section(term, session, sname).await;
    0
}

/// `section_list_class_display` (`section_list_display.c:2970-2976`).
async fn section_list_class_display(
    term: &mut Terminal,
    session: &mut Session,
    class_id: i32,
    class_title: &str,
) {
    let title = format!("[{class_title}]");
    section_list_board_display(term, session, SectionBoardFilter::Class, class_id, &title).await;
}

/// `section_list_ex_class_display` (`section_list_display.c:3143-3149`, v1.16).
async fn section_list_ex_class_display(
    term: &mut Terminal,
    session: &mut Session,
    class_id: i32,
    class_title: &str,
) {
    let title = format!("精华区 > {class_title}");
    section_list_board_display(term, session, SectionBoardFilter::ExClass, class_id, &title).await;
}

/// `section_list_all_display` (`section_list_display.c:2978-2982`).
pub async fn list_section_all(term: &mut Terminal, session: &mut Session) -> i32 {
    section_list_board_display(term, session, SectionBoardFilter::All, 0, "[版块列表]").await;
    0
}

/// `section_list_favor_display` (`section_list_display.c:2984-2988`).
pub async fn list_section_favor(term: &mut Terminal, session: &mut Session) -> i32 {
    section_list_board_display(term, session, SectionBoardFilter::Favor, 0, "[版块收藏]").await;
    0
}

/// `section_list_group_display_mode` (`section_list_display.c:3151-3304`, v1.16): the category
/// list that `@LIST_SECTION_GROUP` opens, and with `ex_only` the native excerption announcement
/// list (`@LIST_EX_SECTION_GROUP`). A class opens the native board view filtered to it.
async fn section_list_group_display_mode(
    term: &mut Terminal,
    session: &mut Session,
    ex_only: bool,
) -> i32 {
    let mut item_pos: i32 = 0;
    let mut full_redraw = true;
    let mut need_redraw = true;
    let mut groups: Vec<SectionGroupEntry> = Vec::new();
    let mut group_count: i32 = 0;

    while !session.state.is_exiting() {
        if full_redraw || need_redraw {
            groups = section_board_group_snapshot(session);
            group_count = if section_board_group_visible(session) {
                groups.len() as i32
            } else {
                0
            };
            if group_count == 0 {
                section_board_notice_empty(term).await;
                return 0;
            }
            if item_pos >= group_count {
                item_pos = group_count - 1;
            }
            if item_pos < 0 {
                item_pos = 0;
            }
            let pos = item_pos as usize;

            if full_redraw {
                section_board_draw_screen(
                    term,
                    session,
                    if ex_only {
                        "精华公布栏"
                    } else {
                        "[栏目列表]"
                    },
                    true,
                );
                full_redraw = false;
            }
            section_board_draw_groups(term, &groups, pos);
            let _ = term.flush().await;
            need_redraw = false;
        }

        let ch = term.read_key(SELECT_KEY_TIMEOUT).await;
        if ch != KEY_NULL && ch != KEY_TIMEOUT {
            session.record_activity().await;
        }

        match ch {
            KEY_NULL => return 0,
            KEY_TIMEOUT => {
                if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                    return 0;
                }
                continue;
            }
            KEY_ESC | KEY_LEFT | KEY_LOWER_E => return 0,
            CR | KEY_RIGHT | KEY_R => {
                let (class_id, class_title) = {
                    let group = &groups[item_pos as usize];
                    (group.class_id, group.class_title.clone())
                };
                if ex_only {
                    section_list_ex_class_display(term, session, class_id, &class_title).await;
                } else {
                    section_list_class_display(term, session, class_id, &class_title).await;
                }
                full_redraw = true;
            }
            KEY_SLASH => {
                match section_group_inline_search(term, &groups, item_pos).await {
                    Err(()) => return 0,
                    Ok(Some((class_id, class_title))) => {
                        if ex_only {
                            section_list_ex_class_display(term, session, class_id, &class_title)
                                .await;
                        } else {
                            section_list_class_display(term, session, class_id, &class_title).await;
                        }
                    }
                    Ok(None) => {}
                }
                full_redraw = true;
            }
            KEY_H => {
                session.display_file(term, DATA_ARTICLE_HELP(), 1).await;
                full_redraw = true;
            }
            KEY_UPPER_H => {
                crate::bbs::show_top10_menu(term, session).await;
                full_redraw = true;
            }
            KEY_UP | KEY_DOWN | KEY_PGUP | KEY_PGDN | KEY_HOME | KEY_END | KEY_CTRL_B
            | KEY_CTRL_F | KEY_SPACE | KEY_DOLLAR => {
                let new_pos =
                    section_board_move_pos(item_pos, group_count, ch, term.list_rows() as i32);
                if new_pos != item_pos {
                    item_pos = new_pos;
                    need_redraw = true;
                }
            }
            KEY_RESIZE => {
                if screen::screen_wait_min_size(term).await < 0 {
                    return 0;
                }
                full_redraw = true;
            }
            _ => {}
        }
    }

    0
}

/// `section_list_group_display` (`section_list_display.c:3306-3309`).
pub async fn list_section_group(term: &mut Terminal, session: &mut Session) -> i32 {
    section_list_group_display_mode(term, session, false).await
}

/// `section_list_ex_group_display` (`section_list_display.c:3311-3314`, v1.16): the native
/// excerption announcement list opened from the main menu's `(0)` item.
pub async fn list_section_ex_group(term: &mut Terminal, session: &mut Session) -> i32 {
    section_list_group_display_mode(term, session, true).await
}

/// `section_list_search_select` (`section_list_display.c:1843-1992`, v1.16.1): type a section
/// name prefix and watch the grid of readable matches update on every key; Enter selects the
/// first match, ESC cancels. `Ok(Some(name))` is C's `1`, `Ok(None)` its `0`, `Err(())` its
/// `-1` (the input lost the client or timed out).
pub async fn section_list_search_select(
    term: &mut Terminal,
    session: &mut Session,
) -> Result<Option<String>, ()> {
    let mut selected: Option<String> = None;
    let state = session.state.clone();
    let privs = session.privs.clone();

    screen::clearscr(term);
    term.moveto(2, 1);
    term.print(SECTION_SEARCH_PROMPT);
    let _ = term.flush().await;

    let result = screen::str_input_with_handler(
        term,
        SECTION_NAME_MAX_LEN + 1,
        screen::Echo::On,
        MAX_USER_IDLE_TIME,
        |buffer, key, term| {
            if key == KEY_ESC || key == crate::term::key::ctrl(b'C') {
                return false;
            }

            screen::clrline(term, 3, term.rows());

            let valid = valid_search_prefix(buffer, SECTION_NAME_MAX_LEN);
            if buffer.is_empty() {
                if key == CR {
                    term.moveto(3, 1);
                    term.print("请输入版块名称或前缀");
                }
            } else if !valid {
                term.moveto(3, 1);
                term.print("版块名称格式非法");
            } else {
                let prefix = String::from_utf8_lossy(buffer);
                let mut matches = {
                    let board = state.board();
                    board.query_section_info_by_name_prefix(&prefix, MAX_SECTION)
                };
                matches.retain(|(sid, _)| privs.checkpriv(*sid as i16, S_LIST));
                if matches.is_empty() {
                    term.moveto(3, 1);
                    term.print("没有找到符合条件的版块");
                } else {
                    for (i, (_, name)) in matches.iter().take(SEARCH_MAX_DISPLAY).enumerate() {
                        term.moveto(
                            4 + i / SEARCH_SECTIONS_PER_LINE,
                            3 + i % SEARCH_SECTIONS_PER_LINE * (SECTION_NAME_MAX_LEN + 3),
                        );
                        term.print(name);
                    }
                    term.moveto(term.rows(), 1);
                    if matches.len() > SEARCH_MAX_DISPLAY {
                        term.print("还有更多...");
                    }
                    term.moveto(3, 1);
                    if key == CR {
                        selected = Some(matches[0].1.clone());
                        let col = search_cursor_col(term, SECTION_SEARCH_PROMPT, buffer);
                        term.moveto(2, col);
                        return false;
                    } else if matches.len() > 1 {
                        term.print(
                            "存在多个匹配的版块，请继续输入或按\x1b[1;33mEnter\x1b[m选择第一个",
                        );
                    } else {
                        term.print(&format!(
                            "匹配到版块: {}，按\x1b[1;33mEnter\x1b[m选择",
                            matches[0].1
                        ));
                    }
                }
            }

            let col = search_cursor_col(term, SECTION_SEARCH_PROMPT, buffer);
            term.moveto(2, col);
            true
        },
    )
    .await;

    if result.is_none() {
        return Err(());
    }
    if let Some(sname) = selected {
        screen::clrline(term, 3, term.rows());
        return Ok(Some(sname));
    }
    Ok(None)
}

/// `section_list_search` (`section_list_display.c:1994-2006`): the prefix prompt, then the chosen board's article
/// list. C returns the list's code; the only caller (`menu_control`) logs a negative one and
/// redraws, and [`list_section`] already logs its own failure.
pub fn section_list_search<'a>(
    term: &'a mut Terminal,
    session: &'a mut Session,
) -> Pin<Box<dyn Future<Output = ()> + Send + 'a>> {
    Box::pin(async move {
        match section_list_search_select(term, session).await {
            Ok(Some(sname)) => list_section(term, session, &sname).await,
            Ok(None) => {}
            Err(()) => tracing::error!("section_list_search() error"),
        }
    })
}

#[cfg(test)]
#[path = "../tests/test_browse.rs"]
mod tests;
