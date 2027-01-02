/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The background loader, ported from `src/section_list_loader.c`.
//!
//! The C original keeps the pools current in a dedicated child process: `main.c:511-538`
//! fills them once at startup, then `section_list_loader_launch` (`section_list_loader.c:55`) forks a loop that
//! re-reads the board config, appends new articles, replays `bbs_article_op`, and reloads the
//! two user tables on their own timers, while every client process reaches a board through
//! `section_list_rw_lock`. The port keeps that pass order and those timers, and takes the
//! board write lock once per batch instead of once per board.
//!
//! The C loop re-`SELECT`s an article row while holding the lock, for the `'M'` and `'T'`
//! letters (`:775-779`, `:827-830`), and writes the render cache from the same rows. No lock guard may
//! be held across an `.await`, so [`fetch_op_extras`] runs those queries up front and
//! [`apply_ops`] works on the results. The cost is that a failing per-op `SELECT` now aborts a
//! batch the original would have applied in part, which is harmless: every letter the replay
//! reaches assigns a value read from the database (`visible = 0`, `lock = 1`, `CID = …`), and a
//! batch that is not counted leaves the cursor where it was, so its ops are simply applied
//! again.
//!
//! The two cache renders (`:509`, `:802`) are ported by [`generate_caches_from_rows`] and
//! [`generate_caches_from_modifies`], which the [`Loader`] calls after the pool step rather
//! than inside it — the same rows, but with the boards behind a read lock instead of the one
//! board's write lock that C holds while it writes the file. C answers a failed render by
//! breaking out of the batch (`ret = -4`); a cache file here is derived from rows the pool
//! already has, so one is logged and the rest of the batch is still rendered.
//!
//! The attachment tables of a post (`<cid>.meta`) are written in the same phase: the rows are
//! read up front ([`fetch_op_extras`] and [`sync_article_meta_attachments_batch`]) and the file
//! is laid down after the pool change. C's `ret = -5` from a failed attachment query or meta
//! write ([`LoaderError::MetaSync`]) fails a load pass; an op's meta write logs and the batch
//! goes on, the same way a failed cache render does.
//!
//! The C batch carries the board it is holding in `last_sid` and releases it twice: after each
//! hand-over (`293-303`, `:709-719`) and once more for the last board of the loop (`:517-533`, `:976-987`). Both
//! of those pairs were wrong until `27ffdde` cleared the id when the unlock left nothing held and
//! added the `p_section != NULL` the release was missing. The port has no handle to go stale:
//! [`append_articles_into`] and [`apply_ops`] are handed a `&mut Board` by a caller that locked
//! that one board for the whole batch, so the id, the hand-over and the final release are all
//! gone rather than ported.

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::board::{Article, Board, BoardError, Section, SectionClass, trunc_bytes};
use crate::cache;
use crate::db::{ArticleRow, ContentRow, Db, OpRow, SectionRow};
use crate::ipmask;
use crate::mail_unread::MailUnreadMap;
use crate::paths::{
    MAX_CLASS, SECTION_CLASS_NAME_MAX_LEN, SECTION_CLASS_TITLE_MAX_LEN, USER_OFF_LINE_SECS,
    VAR_ARTICLE_CACHE_DIR, VAR_GEN_EX_MENU_DIR,
};
use crate::roster::{OnlineList, Roster};
use crate::state::AppState;
use crate::text_meta::{self, TextMeta};

/// `LOAD_ARTICLE_COUNT_LIMIT` (`include/section_list_loader.h:19`): the rows one query
/// brings back, and the count the C loop compares against to decide whether to run again.
pub const LOAD_BATCH: usize = 1000;
/// `OP_LOG_BLOCKED_ALARM_TICKS` (`include/section_list_loader.h:20`): how many passes in a row the
/// same op-log row may hold the queue back before the loader says so. It is an alarm threshold and
/// not instance state, so a relaunched loader gets one more grace window before it complains.
pub const OP_LOG_BLOCKED_ALARM_TICKS: i32 = 60;
/// `BBS_user_list_load_interval` (`bbs.c:61`), which `user_info_update` also quotes.
pub const USER_LIST_INTERVAL: Duration = Duration::from_secs(60);
/// `BBS_user_online_list_load_interval` (`bbs.c:62`).
pub const USER_ONLINE_INTERVAL: Duration = Duration::from_secs(5);

/// `LOADER_PROCESS_RESTART_INTERVAL` (`net_server.c:78`): how long a relaunched loader has to
/// stay up before its next death counts as a new fault instead of the same one.
pub const LOADER_RESTART_INTERVAL: Duration = Duration::from_secs(10);
/// `WAIT_LOADER_PROCESS_EXIT_TIMEOUT` (`main.c:86`): how long the daemon gives the loader after
/// it has asked it to stop.
pub const LOADER_EXIT_TIMEOUT: Duration = Duration::from_secs(10);
/// `WAIT_LOADER_PROCESS_KILL_TIMEOUT` (`main.c:87`): how long it then waits for a loader it
/// stopped by force, before exiting without it.
pub const LOADER_KILL_TIMEOUT: Duration = Duration::from_secs(5);

/// Why a pass stopped before the end of its rows. Each variant is a `break` out of the C
/// `while`, so none of them means the loader is broken — they say how soon a retry can help.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Stop {
    /// `article_block_find_by_aid` found nothing (`backend_leafok_loader.c:797-818`): the article this
    /// op belongs to has not been appended yet, so the batch ends and the cursor stays on this
    /// op until the article arrives through the AID scan.
    NotLoaded,
    /// `ERR_UNKNOWN_SECTION` (`backend_leafok_loader.c:581-583`, `836-838`, `1005-1007`): an op names a board that the last
    /// config load did not include, which the C original answers by setting `SYS_conf_reload`.
    /// All three sites log the board they could not resolve.
    UnknownSection,
    /// `section_list_move_topic` refused the move. The original logs "retry in the next loop"
    /// and leaves the cursor on the op (`1024-1028`), so a topic whose head is not loaded yet
    /// moves as soon as it is.
    MoveLater,
    /// A row the op re-reads is gone: the `bbs`/`bbs_content` join of a modify (`backend_leafok_loader.c:888-890`, which
    /// also zeroes the article's CID at `928`) or the `bbs` row that holds a move's destination
    /// (`971-973`, `991-997`). Either way the batch ends on that op, so the cursor never passes it and every
    /// op behind it waits.
    ContentMissing,
    /// The daemon is going down (`SYS_server_exit` at `backend_leafok_loader.c:522-525`, `789-792`): the pass ends where
    /// it is and the cursor stays on the last op it applied, which is what lets the next one — or
    /// the next loader, since the cursor is in the pool — carry on from there.
    ServerExit,
}

impl fmt::Display for Stop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotLoaded => write!(f, "article not loaded yet"),
            Self::UnknownSection => write!(f, "unknown section"),
            Self::MoveLater => write!(f, "topic move deferred"),
            Self::ContentMissing => write!(f, "article content row missing"),
            Self::ServerExit => write!(f, "server is exiting"),
        }
    }
}

/// What one replay pass got through.
#[derive(Debug)]
pub struct Replay {
    /// Ops applied in `MID` order, which is how far the watermark may move. Whatever the pass
    /// did not reach is replayed by the next one.
    pub applied: usize,
    /// `Some` when the pass stopped early.
    pub stop: Option<Stop>,
}

impl Replay {
    fn complete(count: usize) -> Self {
        Self {
            applied: count,
            stop: None,
        }
    }

    fn stopped(applied: usize, stop: Stop) -> Self {
        Self {
            applied,
            stop: Some(stop),
        }
    }
}

#[derive(Debug)]
pub enum LoaderError {
    /// Any statement the loader runs. The C original closes its connection and returns a
    /// negative code; the port keeps the pool and lets the caller log and retry.
    Sql(sqlx::Error),
    /// An article or an op named a board that is not in the pool, which the caller answers by
    /// reloading the section config (`Stop::UnknownSection`).
    UnknownSection,
    /// `section_list_create` refused a board because the pool holds
    /// [`crate::paths::MAX_SECTION`] of them (`:145`). A repeated `sname` is not a refusal: C
    /// repoints the name at the newer board.
    SectionPoolFull,
    /// `section_list_append_article` refused a row — the board is at
    /// [`crate::paths::ARTICLE_LIMIT_PER_SECTION`], the arena is out of blocks, or the `AID` is no
    /// newer than the arena's last (`section_list.c:1019-1063`). The drain turns any of those into
    /// `ret = -3` (`backend_leafok_loader.c:610-615`), so the pass is a failure: the rows already in
    /// the pool stay, and the boot refuses to start on it (`main.c:534-537`).
    AppendRefused(BoardError),
    /// The class table snapshot overflowed [`crate::paths::MAX_CLASS`] or
    /// `section_list_sync_classes` (`backend_leafok_loader.c:441-450`, the class limit
    /// at `327-335`) failed to update it, which C reports as a negative return from
    /// the section pass.
    SectionSync,
    /// The attachment rows of a batch or an op could not be read, or the `<meta>` file could not
    /// be written (`ret = -5` of `backend_leafok_loader.c:664-670`, `955-964`, `1044-1055`). The
    /// specific failure has already been logged, the way C logs at the call site.
    MetaSync,
    /// A phpbb pass that the worker refused, with its reason (`utils/phpbb/`). The passes
    /// already log their own detail lines, so this reaches only the caller's C line.
    Phpbb(String),
}

impl fmt::Display for LoaderError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(e) => write!(f, "loader query failed: {e}"),
            Self::UnknownSection => write!(f, "unknown section"),
            Self::SectionPoolFull => {
                write!(f, "section list is full")
            }
            // C's pass line ends in the numeric code; the variant names which of the
            // `section_list.c` refusals it was.
            Self::AppendRefused(e) => write!(f, "section_list_append_article error: {e:?}"),
            Self::SectionSync => write!(f, "section class sync failed"),
            Self::MetaSync => write!(f, "attachment meta sync failed"),
            Self::Phpbb(e) => write!(f, "phpBB loader: {e}"),
        }
    }
}

impl Error for LoaderError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Sql(e) => Some(e),
            Self::UnknownSection
            | Self::SectionPoolFull
            | Self::AppendRefused(_)
            | Self::SectionSync
            | Self::MetaSync
            | Self::Phpbb(_) => None,
        }
    }
}

impl From<sqlx::Error> for LoaderError {
    fn from(e: sqlx::Error) -> Self {
        Self::Sql(e)
    }
}

/// One row of the bulk article load (`:234-345`) as an arena article. The row's content
/// column belongs to the render cache rather than the arena, and `sub_ip` only ever reaches
/// the cache masked, so neither is copied here.
pub fn article_from_row(row: &ArticleRow, board: &Board) -> Article {
    let mut article = Article {
        aid: row.aid,
        tid: row.tid,
        sid: row.sid,
        cid: row.cid,
        uid: row.uid,
        visible: row.visible,
        excerption: row.excerption,
        ontop: row.ontop,
        lock: row.lock,
        transship: row.transship,
        attachment_count: row.attachment_count,
        sub_dt: row.sub_dt.unwrap_or_default(),
        ..Default::default()
    };
    article.set_labels(
        row.username.as_deref(),
        row.nickname.as_deref(),
        row.title.as_deref(),
    );

    if article.visible && article.tid != 0 {
        // A reply to a head that is absent or invisible is detached from the topic and hidden
        // with it (`:366-376`).
        let head_visible = board
            .article_by_aid(article.tid)
            .is_some_and(|head| head.visible);
        if !head_visible {
            article.tid = 0;
            article.visible = false;
        }
    }

    article
}

/// `load_section_config_from_db` (`:61`) over rows already read, with the master names the
/// per-board query (`:107`) produced for each of them.
///
/// A board missing from the pool is created with its counters at zero; a board that is
/// already there keeps its articles, because `section_list_update` (`section_list.c:823`)
/// rewrites only `sname`, `stitle` and `master_list`. Renaming a board therefore leaves the
/// arena links alone, and the articles loaded under the old name stay where they are.
pub fn load_section_config_into(
    board: &mut Board,
    rows: &[SectionRow],
    master_lists: &[String],
) -> Result<(), LoaderError> {
    let mut classes: Vec<SectionClass> = Vec::new();
    let mut need_reorder = false;
    let mut failed: Option<LoaderError> = None;

    for (row, master_list) in rows.iter().zip(master_lists) {
        // `atoi(row[0])` of a `mediumint`. A NULL `sname` or `title` reaches `strncpy` in C
        // and becomes an empty string here.
        let sname = row.sname.as_deref().unwrap_or_default();
        let stitle = row.title.as_deref().unwrap_or_default();

        // `backend_leafok_loader.c:311-342`: every joined row contributes its class fields before
        // the row's board is touched, so a class is present even if the board later fails.
        let class_id = i32::from(row.cid);
        let class_idx = match classes.iter().position(|c| c.cid == class_id) {
            Some(index) => index,
            None => {
                if classes.len() >= MAX_CLASS {
                    tracing::error!(
                        "section class count reach limit {} >= {MAX_CLASS}",
                        classes.len()
                    );
                    failed = Some(LoaderError::SectionSync);
                    break;
                }
                classes.push(SectionClass::default());
                classes.last_mut().expect("just pushed").cid = class_id;
                classes.len() - 1
            }
        };
        classes[class_idx].sort_order = row.class_sort_order.unwrap_or(0);
        classes[class_idx].name = trunc_bytes(
            row.class_name.as_deref().unwrap_or_default(),
            SECTION_CLASS_NAME_MAX_LEN,
        );
        classes[class_idx].title = trunc_bytes(
            row.class_title.as_deref().unwrap_or_default(),
            SECTION_CLASS_TITLE_MAX_LEN,
        );

        let mut created = false;
        if board.section(row.sid).is_none() {
            if board
                .create_section(row.sid, sname, stitle, master_list)
                .is_none()
            {
                // C breaks out of the loop and still syncs the classes it already collected.
                failed = Some(LoaderError::SectionPoolFull);
                break;
            }
            created = true;
            need_reorder = true;
        } else {
            board.update_section(row.sid, sname, stitle, master_list);
        }

        let section = board
            .section_mut(row.sid)
            .expect("the board was just created or found");
        let old_class_id = section.class_id;
        let old_section_sort_order = section.section_sort_order;
        // `backend_leafok_loader.c:401-415`. The gen_ex menu of `175-192` is the other half of the pass, in
        // [`load_gen_ex_menus_into`], so `ex_menu_tm` here stays at zero until that lands.
        section.class_id = class_id;
        section.read_user_level = i32::from(row.read_user_level);
        section.write_user_level = i32::from(row.write_user_level);
        section.enable = row.enable;
        section.section_sort_order = row.section_sort_order.unwrap_or(0);
        section.ex_article_count = row.ex_article_count.unwrap_or(0);
        if !created
            && (section.class_id != old_class_id
                || section.section_sort_order != old_section_sort_order)
        {
            need_reorder = true;
        }
    }

    // `backend_leafok_loader.c:441-450`: the class snapshot and the display order are synced in
    // one call even after the loop broke on an error; a failure only replaces the result when
    // the loop itself succeeded (`ret >= 0`), like C's `ret`.
    if let Err(err) = board.sync_classes(&classes, need_reorder) {
        tracing::error!("section_list_sync_classes() error ({err:?})");
        if failed.is_none() {
            failed = Some(LoaderError::SectionSync);
        }
    }
    match failed {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The `update_gen_ex` half of `load_section_config_from_db` (`:175-192`): the digest menu of
/// every enabled board whose `section_config.ex_menu_tm` moved past the one the pool holds.
///
/// C runs it only from `main.c:529` and the reload `net_server.c:1103`, never from the article
/// loop's `section_list_loader.c:121`, which in the port is [`Loader::load_section_config`] — the
/// only caller, for all three of those passes go through it.
///
/// A menu that will not read or will not parse is unloaded and the timestamp is left where it
/// was (`172-183`), so the board keeps its stale menu until the next pass retries — which is how
/// C reaches `section_list_ex_dir_display` with `ex_menu_tm != 0` and an empty tree.
pub fn load_gen_ex_menus_into(board: &mut Board, rows: &[SectionRow], dir: &Path) {
    for row in rows {
        let Some(section) = board.section_mut(row.sid) else {
            continue;
        };

        // `db_row_time(row[7]) > p_section->ex_menu_tm` (`backend_leafok_loader.c:415`), after the
        // `enable` test — `db_row_time` (`database.h:42-50`) is the 2038-safe read `0359f49`..v1.10.3
        // spread across the timestamp columns.
        let tm = row.ex_menu_tm.unwrap_or(0);
        if !row.enable || tm <= section.ex_menu_tm {
            continue;
        }

        let path = dir.join(row.sid.to_string());
        let loaded = std::fs::read(&path)
            .map_err(|err| err.to_string())
            .and_then(|data| crate::menu::MenuSet::parse(&data).map_err(|err| err.to_string()));

        match loaded {
            Ok(set) => {
                section.ex_menu_set = Some(std::sync::Arc::new(set));
                section.ex_menu_tm = tm;
                tracing::debug!(
                    "Loaded gen_ex_menu of section {} [{}]",
                    row.sid,
                    section.sname
                );
            }
            Err(error) => {
                section.ex_menu_set = None;
                tracing::error!("load_menu({}) error: {error}", path.display());
            }
        }
    }
}

/// `append_articles_from_db` (`:210`) over rows already read. The arena links, the board
/// counters and the statistics map live behind one lock, so a batch has to go in as one step.
///
/// The count can be lower than the rows given only when the exit flag ended the batch: a board
/// at [`crate::paths::ARTICLE_LIMIT_PER_SECTION`] or an `AID` that is no newer than the arena's
/// last makes `section_list_append_article` fail, and C logs the refusal then leaves the pass with
/// `ret = -3` (`:391-396`) — the rows that landed stay in the pool, which is what the caller's
/// count is read from, and the pass is an error.
///
/// `exiting` is `SYS_server_exit`, for the same break at the same boundary (`:269-275`): one
/// article costs a full cache write set, so an exit signal stops the batch there and the partial
/// count is the answer rather than a failure. The caller reads the flag once per batch, since a row
/// here is a `Vec::push` with no wait in it.
pub fn append_articles_into(
    board: &mut Board,
    rows: &[ArticleRow],
    exiting: bool,
) -> Result<usize, LoaderError> {
    let (appended, err) = append_articles_pass(board, rows, exiting);
    match err {
        Some(err) => Err(err),
        None => Ok(appended),
    }
}

/// [`append_articles_into`] with both answers: the rows the pool took and the failure that ended
/// the pass, because C still syncs the attachment tables of the rows that landed before it
/// (`backend_leafok_loader.c:664-670`) and reports the partial count to the caller.
fn append_articles_pass(
    board: &mut Board,
    rows: &[ArticleRow],
    exiting: bool,
) -> (usize, Option<LoaderError>) {
    let mut appended = 0;
    // `attachment_aids[LOAD_ARTICLE_COUNT_LIMIT]` / `attachment_aid_count` (`470-471`): one aid
    // per post that carries attachments, the batch that is synced after the loop. C stops the
    // pass before a post whose attachment count would overflow the fixed array (`565`);
    // the list here is a `Vec`, so the same test is kept to keep batches within the same size
    // rather than for memory.
    let mut attachment_aid_count = 0i32;

    for row in rows {
        if exiting {
            break;
        }

        // `:355-359`: the retry signal (`APPEND_ARTICLES_RETRY`) leaves the row — and the rows
        // behind it — for the next batch, which starts from the last AID the pool took.
        if row.attachment_count > 0
            && row.attachment_count + attachment_aid_count >= LOAD_BATCH as i32
        {
            break;
        }

        // `section_list_find_by_sid` (`:361-368`): the pass names the lookup that came up empty
        // before it says that the pass stopped.
        if board.section(row.sid).is_none() {
            tracing::error!(
                "section_list_find_by_sid({}) error: unknown section \
                 (no section_config row, or its CID has no section_class row)",
                row.sid
            );
            return (appended, Some(LoaderError::UnknownSection));
        }

        let article = article_from_row(row, board);
        if let Err(err) = board.append_article(&article) {
            tracing::error!(
                "section_list_append_article(sid={}, aid={}) error",
                row.sid,
                row.aid
            );
            return (appended, Some(LoaderError::AppendRefused(err)));
        }
        appended += 1;

        if article.attachment_count > 0 {
            attachment_aid_count += 1;
        }
    }

    (appended, None)
}

/// `article_cache_generate_all` for the posts a load pass appended (`backend_leafok_loader.c:620`),
/// measured in [`crate::text::WIDTH_MODE_WIDEST`] as the cache's own generation now insists.
///
/// `rows` is the batch trimmed to what the pool took, in the `AID` order the query returns. The
/// article is rebuilt from its row rather than read back out of the arena: the render wants the
/// same `username` / `nickname` / `title` / `sub_dt` the row carries, and the body column the
/// arena has no place for is the one this function is for.
///
/// A post that was cached at an earlier startup keeps its file: the name is the `CID`, and only
/// a modify can change what those bytes should be — which is the `'M'` letter's job below.
/// Returns the number of files written, so a caller can tell a batch that rendered from a batch
/// that found everything already there.
pub fn generate_caches_from_rows(
    cache_dir: &str,
    bbs_name: &str,
    bbs_server: &str,
    board: &Board,
    rows: &[ArticleRow],
) -> usize {
    let mut rendered = 0;

    for row in rows {
        // The board this pass could not find (`:359`) has no names to put in a header, and the
        // caller is about to reload the section config anyway.
        let Some(section) = board.section(row.sid) else {
            continue;
        };
        let article = article_from_row(row, board);
        // `content == NULL` is the `NULL pointer error` of `article_cache.c:267-270`, which in C
        // breaks the batch with `ret = -4` before the row is even reached.
        let Some(content) = row.content.as_deref() else {
            tracing::error!(
                "article_cache_generate_all(aid={}, cid={}) error: no content row",
                article.aid,
                article.cid
            );
            continue;
        };

        if render_cache(
            cache_dir,
            bbs_name,
            bbs_server,
            &article,
            section,
            content,
            row.sub_ip.as_deref(),
        ) {
            rendered += 1;
        }
    }

    rendered
}

/// `article_cache_generate_all` for the `'M'` ops a replay got through (`backend_leafok_loader.c:914`).
///
/// C renders from `p_article` after it has assigned the new `CID`, and the port reads the same
/// article back out of the arena, so the file lands under the new name and the one the modify
/// left behind is simply never opened again — the same orphan C's `article_cache_cleanup` does
/// not remove either.
pub fn generate_caches_from_modifies(
    cache_dir: &str,
    bbs_name: &str,
    bbs_server: &str,
    board: &Board,
    ops: &[OpRow],
    extras: &[OpExtra],
    applied: usize,
) -> usize {
    let mut rendered = 0;

    for (op, extra) in ops.iter().take(applied).zip(extras) {
        if op.kind.as_bytes().first() != Some(&b'M') {
            continue;
        }
        let Some(art) = board.article_index(op.aid) else {
            continue;
        };
        let article = &board.articles[art];
        let Some(section) = board.section(article.sid) else {
            continue;
        };
        let Some(row) = extra.content.as_ref() else {
            continue;
        };
        let Some(content) = row.content.as_deref() else {
            tracing::error!(
                "article_cache_generate_all(aid={}, cid={}) error: no content row",
                article.aid,
                article.cid
            );
            continue;
        };

        if render_cache(
            cache_dir,
            bbs_name,
            bbs_server,
            article,
            section,
            content,
            row.sub_ip.as_deref(),
        ) {
            rendered += 1;
        }
    }

    rendered
}

/// The one call shape both renders share: mask the source address the way the loader does
/// (`:345`, `:650`), hand the six arguments to [`cache::generate_all`], and report whether a
/// file came out of it.
fn render_cache(
    cache_dir: &str,
    bbs_name: &str,
    bbs_server: &str,
    article: &Article,
    section: &Section,
    content: &str,
    sub_ip: Option<&str>,
) -> bool {
    let sub_ip = ipmask::mask(sub_ip.unwrap_or_default(), 1, b'*');

    match cache::generate_all(
        cache_dir,
        bbs_name,
        bbs_server,
        article,
        section,
        content.as_bytes(),
        &sub_ip,
    ) {
        Ok(true) => true,
        // The files were already there, which is the C early return.
        Ok(false) => false,
        Err(e) => {
            tracing::error!(
                "article_cache_generate_all(aid={}, cid={}) error: {e}",
                article.aid,
                article.cid
            );
            false
        }
    }
}

/// The rows the `'M'`, `'T'` and `'C'` letters re-`SELECT`, read before the board lock is taken.
/// There is one entry per op, because a batch can hold two ops on the same article and each has
/// to see the row as it was when its own turn came.
#[derive(Debug, Clone, Default)]
pub struct OpExtra {
    /// `SELECT bbs.CID, sub_ip, bbs_content.content … WHERE AID = ?` for `'M'` (`:627`).
    pub content: Option<ContentRow>,
    /// `SELECT SID FROM bbs WHERE AID = ?`, the destination of a `'T'` (`:690`).
    pub dest_sid: Option<i16>,
    /// The attachment table an `'M'` or `'C'` writes into the post's `<meta>` file (`:695-705`,
    /// `:745-764`). `None` on a non-matching op, and on an `'M'` whose post carries no attachments.
    pub attachments: Option<Vec<text_meta::Attachment>>,
}

/// `load_article_attachments_from_db` (`:47-84`): the live files one post carries. A failure has
/// already logged its own line; the caller names what it was trying to do.
async fn load_article_attachments_from_db(
    db: &Db,
    article_aid: i32,
) -> Result<TextMeta, LoaderError> {
    let mut meta = TextMeta::new();
    let rows = match db.article_attachments(article_aid).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Query article attachments error: {e}");
            return Err(LoaderError::MetaSync);
        }
    };
    for row in rows {
        let Some(filename) = row.filename.as_deref() else {
            continue;
        };
        let size = row.size.map(i64::from).unwrap_or(0);
        if meta.add_attachment(row.file_aid, size, filename).is_err() {
            tracing::error!(
                "text_meta_add_attachment(aid={article_aid}, file_aid={}) error",
                row.file_aid
            );
            return Err(LoaderError::MetaSync);
        }
    }

    Ok(meta)
}

/// `sync_article_meta_attachments_batch` (`:86-176`): one query for the attachments of every post
/// a load pass appended, written into each post's `<meta>` file.
async fn sync_article_meta_attachments_batch(
    db: &Db,
    cache_dir: &str,
    state: &AppState,
    article_aids: &[i32],
) -> Result<(), LoaderError> {
    if article_aids.is_empty() {
        return Ok(());
    }

    let rows = match db.articles_attachments(article_aids).await {
        Ok(rows) => rows,
        Err(e) => {
            tracing::error!("Query article attachments error: {e}");
            return Err(LoaderError::MetaSync);
        }
    };

    let board = state.board();
    let mut next = 0;
    for aid in article_aids {
        let mut meta = TextMeta::new();
        while next < rows.len() {
            let row = &rows[next];
            if row.ref_aid < *aid {
                next += 1;
                continue;
            }
            if row.ref_aid > *aid {
                break;
            }
            if meta.attachments.len() < text_meta::MAX_ATTACHMENTS
                && let Some(filename) = row.filename.as_deref()
            {
                let size = row.size.map(i64::from).unwrap_or(0);
                let _ = meta.add_attachment(row.file_aid, size, filename);
            }
            next += 1;
        }

        let Some(article) = board.article_by_aid(*aid) else {
            tracing::error!("article_block_find_by_aid({aid}) error after load");
            continue;
        };
        if cache::update_meta_attachments(cache_dir, article, &meta.attachments).is_err() {
            tracing::error!("article_cache_update_meta_attachments(aid={aid}) error");
            return Err(LoaderError::MetaSync);
        }
    }

    Ok(())
}

/// The `(cid, attachment_count)` an op's turn starts from, snapshotted from the pool before the
/// board lock is given up for the per-op queries. [`fetch_op_extras`] carries the pair forward the
/// way C's `p_article` changes between letters of one batch.
pub struct OpStates(HashMap<i32, (i32, i32)>);

impl OpStates {
    /// The pairs of the articles `ops` name, read under the board's read lock.
    pub fn snapshot(board: &Board, ops: &[OpRow]) -> Self {
        let mut states = HashMap::new();
        for op in ops {
            if !states.contains_key(&op.aid)
                && let Some(article) = board.article_by_aid(op.aid)
            {
                states.insert(op.aid, (article.cid, article.attachment_count));
            }
        }
        Self(states)
    }
}

pub async fn fetch_op_extras(
    db: &Db,
    cache_dir: &str,
    states: OpStates,
    ops: &[OpRow],
) -> Result<Vec<OpExtra>, LoaderError> {
    let mut current = states.0;
    let mut extras = Vec::with_capacity(ops.len());

    for op in ops {
        let mut extra = OpExtra::default();
        match op.kind.as_str() {
            "M" => {
                let row = db.article_content(op.aid).await?;
                if let Some(row) = row {
                    if let Some(slot) = current.get_mut(&op.aid) {
                        let old_cid = slot.0;
                        let attachment_count = slot.1;
                        slot.0 = row.cid;

                        if row.cid > 0 && attachment_count > 0 {
                            // `:695-703`: reuse the old `<meta>` table when it is there and
                            // agrees with the pool; otherwise re-read the files from the
                            // database.
                            let cached = cache::load_meta(cache_dir, old_cid)
                                .ok()
                                .flatten()
                                .filter(|meta| meta.attachments.len() as i32 == attachment_count)
                                .map(|meta| meta.attachments);
                            let attachments = match cached {
                                Some(attachments) => attachments,
                                None => match load_article_attachments_from_db(db, op.aid).await {
                                    Ok(meta) => meta.attachments,
                                    Err(e) => {
                                        tracing::error!(
                                            "load_article_attachments_from_db(aid={}) error",
                                            op.aid
                                        );
                                        return Err(e);
                                    }
                                },
                            };
                            extra.attachments = Some(attachments);
                        }
                    }
                    extra.content = Some(row);
                }
            }
            "C" => {
                let meta = match load_article_attachments_from_db(db, op.aid).await {
                    Ok(meta) => meta,
                    Err(e) => {
                        tracing::error!("load_article_attachments_from_db(aid={}) error", op.aid);
                        return Err(e);
                    }
                };
                if let Some(slot) = current.get_mut(&op.aid) {
                    slot.1 = meta.attachments.len() as i32;
                }
                extra.attachments = Some(meta.attachments);
            }
            "T" => extra.dest_sid = db.article_sid(op.aid).await?,
            _ => {}
        }
        extras.push(extra);
    }

    Ok(extras)
}

/// `apply_article_op_log_from_db` (`:488`) over rows already read, as one step over one board
/// pool rather than a lock handed from board to board.
///
/// The board an op applies to is the one its article is loaded in now, not a `SID` in the log
/// row: `article_block_find_by_aid` searches the arena globally (`:570`), so the ops around a
/// move land on the topic's new board.
///
/// The cursor moves here, once per op that was applied (`:818`), because the cursor belongs to the
/// board data and not to the caller that happens to be replaying it.
pub fn apply_ops(board: &mut Board, ops: &[OpRow], extras: &[OpExtra], exiting: bool) -> Replay {
    for (index, op) in ops.iter().enumerate() {
        // A row costs either an O(N) page recalculation or a cache render, so the exit signal is
        // honored between operations and never in the middle of one (`:561-568`).
        if exiting {
            return Replay::stopped(index, Stop::ServerExit);
        }

        let Some(art) = board.article_index(op.aid) else {
            return Replay::stopped(index, Stop::NotLoaded);
        };
        let sid = board.articles[art].sid;
        if board.section(sid).is_none() {
            tracing::error!(
                "section_list_find_by_sid({sid}) error: unknown section \
                 (no section_config row, or its CID has no section_class row)"
            );
            return Replay::stopped(index, Stop::UnknownSection);
        }
        let extra = extras.get(index).cloned().unwrap_or_default();

        // Only the first byte of `type`, which is how `row[2][0]` reads it.
        let letter = op.kind.as_bytes().first().copied().unwrap_or(b'?');

        match letter {
            b'D' | b'X' | b'S' => {
                let visible = letter == b'S';
                // Both failures are logged by the original, which then carries on with the
                // batch (`:597-617`).
                let _ = board.set_article_visible(sid, op.aid, visible);
                let _ = board.calculate_page(sid, op.aid);
            }
            b'L' | b'U' => board.articles[art].lock = letter == b'L',
            b'M' => match &extra.content {
                Some(row) => {
                    board.articles[art].cid = row.cid;
                    // "Set excerption = 0 implicitly in case of rare condition" (`:674`).
                    board.articles[art].excerption = false;
                }
                None => {
                    // `:658-670`: the web side writes the row and inserts the op in one transaction,
                    // so an empty join here is not a snapshot explaining the row away — the row is
                    // gone. The pass stops on this op, which is why the line says so.
                    let letter = op.kind.as_bytes().first().copied().unwrap_or(b'?') as char;
                    tracing::error!(
                        "op-log (mid = {}, aid = {}, type = {letter}) has no bbs/bbs_content row to re-read, op-log processing is stalled here",
                        op.mid,
                        op.aid
                    );
                    board.articles[art].cid = 0;
                    return Replay::stopped(index, Stop::ContentMissing);
                }
            },
            b'T' => {
                // `sid_dest > 0 && sid_dest != p_article->sid` (`:730`): a destination that is the
                // board the article already sits on means the topic is already where the log says.
                match extra.dest_sid {
                    // `:716-724`: same reasoning as the empty `'M'` result. The article is in the
                    // arena, so its row was there when it loaded, and a `bbs` row that has since
                    // gone leaves the destination unreadable. Stalls on this op.
                    None => {
                        let letter = op.kind.as_bytes().first().copied().unwrap_or(b'?') as char;
                        tracing::error!(
                            "op-log (mid = {}, aid = {}, type = {letter}) has no bbs row to read the destination SID from, op-log processing is stalled here",
                            op.mid,
                            op.aid
                        );
                        return Replay::stopped(index, Stop::ContentMissing);
                    }
                    Some(dest_sid) if dest_sid > 0 && dest_sid != sid => {
                        if board.section(dest_sid).is_none() {
                            // `44d7ed4` gave this branch the arguments that identify the row,
                            // because the batch-level line says only that the pass stopped.
                            let kind = letter as char;
                            tracing::error!(
                                "section_list_find_by_sid({dest_sid}) error: unknown section \
                                 (no section_config row, or its CID has no section_class row) \
                                 (op-log mid = {}, aid = {}, type = {kind})",
                                op.mid,
                                op.aid
                            );
                            return Replay::stopped(index, Stop::UnknownSection);
                        }
                        if board.move_topic(sid, dest_sid, op.aid).is_err() {
                            return Replay::stopped(index, Stop::MoveLater);
                        }
                    }
                    Some(_) => {}
                }
            }
            b'C' => {
                // `:744-764`: the attachment list was re-read before the lock; its length is the
                // count the post now carries.
                if let Some(attachments) = &extra.attachments {
                    board.articles[art].attachment_count = attachments.len() as i32;
                }
            }
            b'E' | b'O' => {
                let _ = board.set_article_excerption(sid, op.aid, letter == b'E');
            }
            b'F' | b'V' => {
                // The flag goes onto the arena first, which is how `update_article_ontop`
                // learns whether to add the article or evict it (`:766-769`).
                board.articles[art].ontop = letter == b'F';
                let _ = board.update_article_ontop(sid, art);
            }
            b'Z' => board.articles[art].transship = true,
            // An unknown letter is skipped and the op still counts as processed (`:791-793`, `:822`).
            // `'A'` lands here too; the query already filters it out.
            _ => {}
        }

        // `section_list_set_last_article_op_log_mid(atoi(row[0]))` (`:818`), reached only by an op
        // this pass finished applying: every early `return` above leaves the cursor behind it.
        board.set_last_op_mid(op.mid);
    }

    Replay::complete(ops.len())
}

/// The timers of the C loop, plus the two counters of the stalled-queue alarm.
///
/// It owns its [`AppState`] rather than borrowing it because the daemon hands one loader from
/// the startup pass straight to the periodic task, and a task that dies is relaunched with a new
/// one. The op cursor is *not* a field: `123de43` moved `last_article_op_log_mid` into the pool,
/// where it belongs to the instance rather than to whichever loader process is alive, so a
/// relaunched loader continues at the last op it applied instead of replaying from the watermark
/// the boot read. The port keeps it on the same [`Board`] the ops change ([`Board::last_op_mid`]).
pub struct Loader {
    state: std::sync::Arc<AppState>,
    /// `op_log_blocked_mid` (`backend_leafok_loader.c:31-32`): the op the last pass ended on without
    /// being able to apply it. Per loader on purpose — C's statics were per loader process too.
    blocked_mid: i32,
    /// `op_log_blocked_ticks`: how many passes in a row that has been the same op.
    blocked_ticks: i32,
    /// `SYS_conf_reload`, which the C original sets when a load runs into a board it does not
    /// know (`1259`, `1287`). Nothing else raises it: the loader's `SIGUSR1` handler only
    /// reopens the log files.
    reload_config: bool,
    /// `VAR_ARTICLE_CACHE_DIR` under the server root: where [`cache::generate_all`] writes the files
    /// that [`crate::browse`] reads back.
    cache_dir: PathBuf,
    /// `VAR_GEN_EX_MENU_DIR` under the same root: the one file per board that
    /// [`load_gen_ex_menus_into`] reads.
    gen_ex_dir: PathBuf,
    /// `tm_user_list_reload` and `tm_user_online_list_reload`, both started a full interval
    /// out because the startup pass has already loaded the two tables.
    next_users: Instant,
    next_online: Instant,
    /// `mail_unread_loaded` (`backend_leafok_loader.c:34`): whether the full rebuild of the
    /// unread-mail map has succeeded once; every pass before then retries the rebuild, and every
    /// pass after it applies a delta.
    mail_unread_loaded: bool,
    /// C's loader statics (`backend_phpbb_loader.c:31-34`): the loader's *dedicated* phpBB client —
    /// separate from the process-wide one the sessions share — and its state. `None` is the leafok
    /// backend, or a create refusal, which has no point retrying:
    /// [`crate::phpbb::client::PhpbbClient::create`] rejects only a config naming neither a worker
    /// nor a daemon socket.
    phpbb: Option<PhpbbLoaderState>,
}

/// The `backend_phpbb_loader.c:31-34` statics, kept per loader the way C keeps them per loader
/// process. A `None` clock is C's `0`: the table is due on the very next poll.
struct PhpbbLoaderState {
    client: std::sync::Arc<crate::phpbb::client::PhpbbClient>,
    /// `phpbb_changes_cursor` (`:31`), which starts at `"0"`.
    changes: crate::phpbb::loader::PhpbbLoader,
    /// `tm_user_list_reload` (`:33`) and `tm_user_online_list_reload` (`:34`).
    users_tm: Option<Instant>,
    online_tm: Option<Instant>,
}

impl Loader {
    /// `root` is the server root [`crate::daemon::enter_server_root`] settled on, the same one
    /// a session keeps as [`crate::session::Session::root`].
    pub fn new(state: std::sync::Arc<AppState>, root: &Path) -> Self {
        let now = Instant::now();
        let phpbb = state.is_phpbb().then(|| {
            let config = state.config();
            let client = crate::phpbb::client::PhpbbClient::create(
                &config.phpbb_worker,
                &config.phpbb_root,
                &config.phpbb_daemon,
            )?;
            Some(PhpbbLoaderState {
                client: std::sync::Arc::new(client),
                changes: crate::phpbb::loader::PhpbbLoader {
                    changes_cursor: "0".to_string(),
                },
                users_tm: None,
                online_tm: None,
            })
        });
        let phpbb = match phpbb {
            Some(Some(state_phpbb)) => Some(state_phpbb),
            Some(None) => {
                let config = state.config();
                tracing::error!("bbs_backend_phpbb_create({}) error", config.phpbb_worker);
                None
            }
            None => None,
        };
        Self {
            state,
            blocked_mid: 0,
            blocked_ticks: 0,
            reload_config: false,
            cache_dir: root.join(VAR_ARTICLE_CACHE_DIR()),
            gen_ex_dir: root.join(VAR_GEN_EX_MENU_DIR()),
            next_users: now + USER_LIST_INTERVAL,
            next_online: now + USER_ONLINE_INTERVAL,
            mail_unread_loaded: false,
            phpbb,
        }
    }

    /// `main.c:529-536`: `bbs_backend_loader_load_sections(1)` first — the board config has to
    /// exist before any article is placed — then [`Self::initial_sync`]: both user tables, the op
    /// cursor, every article, and the per-user counters.
    pub async fn initial_load(&mut self) -> Result<(), LoaderError> {
        self.load_section_config().await?;
        self.initial_sync().await
    }

    /// `backend_phpbb_loader_initial_sync` (`backend_phpbb_loader.c:1053-1077`): only the snapshot
    /// refuses the start. Both user tables are refreshed after their clock has been set, the clock
    /// stays set whether the refresh worked, and a failure is one log line each.
    async fn phpbb_initial_sync(&mut self) -> Result<(), LoaderError> {
        self.phpbb_snapshot().await?;

        let now = Instant::now();
        if let Some(phpbb) = self.phpbb.as_mut() {
            phpbb.users_tm = Some(now);
        }
        if self.phpbb_user_list_reload().await.is_err() {
            tracing::error!("phpbb_loader: initial user list refresh failed");
        }

        let now = Instant::now();
        if let Some(phpbb) = self.phpbb.as_mut() {
            phpbb.online_tm = Some(now);
        }
        if self.phpbb_online_list_reload().await.is_err() {
            tracing::error!("phpbb_loader: initial online list refresh failed");
        }

        Ok(())
    }

    /// `phpbb_loader_initial_snapshot` behind `backend_phpbb_loader.c:1060-1064`, the one phpbb
    /// startup failure that refuses the boot.
    async fn phpbb_snapshot(&mut self) -> Result<(), LoaderError> {
        let phpbb = self
            .phpbb
            .as_mut()
            .ok_or_else(|| LoaderError::Phpbb("loader backend was not created".to_string()))?;
        let client = std::sync::Arc::clone(&phpbb.client);
        let config = self.state.config();
        let cache_dir = self.cache_dir.to_string_lossy().into_owned();
        let env = crate::phpbb::loader::CacheEnv {
            cache_dir: &cache_dir,
            bbs_name: &config.bbs_name,
            bbs_server: &config.bbs_server,
        };
        crate::phpbb::loader::initial_snapshot(
            &mut phpbb.changes,
            &client,
            &self.state,
            &env,
            i64::from(config.phpbb_batch_limit),
        )
        .await
        .map_err(LoaderError::Phpbb)
    }

    /// `backend_leafok_loader_initial_sync` (`backend_leafok_loader.c:1160-1218`): the two user
    /// lists, then the op cursor, every article, and the per-user counters.
    async fn initial_sync(&mut self) -> Result<(), LoaderError> {
        if self.state.is_phpbb() {
            return self.phpbb_initial_sync().await;
        }

        // `backend_leafok_loader.c:1167-1176`: both reloads refuse the start, with their own line each.
        self.reload_roster().await?;
        self.reload_online().await?;

        // `set_last_article_op_log_from_db` (`backend_leafok_loader.c:1180-1189`). Everything below that cursor is
        // covered by the article scan, which reads every column the ops would have touched. An op
        // table with no rows leaves the pool's own zero, which is where the replay then starts —
        // the value C never overwrites because its `mysql_fetch_row` answers nothing. The seed
        // keeps C's return value from this commit on: a read that fails boots on with the cursor
        // where it is, instead of refusing the start.
        let seed = self
            .state
            .db
            .last_op_id()
            .await
            .map(|mid| mid.unwrap_or(0))
            .map_err(|err| err.to_string());
        Self::report_op_log_seed(&mut self.state.board_mut(), seed);

        // `backend_leafok_loader.c:1206-1207`: a C pool with no article block yet answers -1, which that line prints
        // as 0. The port's count is unsigned and starts at 0, so the clamp has nothing to clamp.
        let count = self.append_new_articles().await?;
        let last_aid = self.state.board().last_aid();
        tracing::info!("initially loaded {count} articles (last_aid={last_aid})");

        // `backend_leafok_loader.c:1209-1213`: the counters come last and a failure there also refuses the start.
        self.update_stats().await
    }

    /// `backend_leafok_loader.c:1180-1189`: the boot cursor reports the watermark it landed, and a query that fails
    /// names the replay it costs instead of ending the boot. Split out because the read itself
    /// needs a database.
    fn report_op_log_seed(board: &mut crate::board::Board, seed: Result<i32, String>) {
        match seed {
            Ok(watermark) => {
                board.set_last_op_mid(watermark);
                tracing::info!("Op-log watermark seeded to {watermark}");
            }
            Err(err) => tracing::error!(
                "set_last_article_op_log_from_db() error ({err}): the op-log watermark stays at 0, \
                 the section list loader will replay bbs_article_op from the beginning"
            ),
        }
    }

    /// The body of the C loop (`backend_leafok_loader.c:164-203` around `backend_leafok_loader.c:1220-1330`):
    /// config when a load asked for it, then new articles, then the op log, then whichever user
    /// table is due. Public so a caller with a shutdown signal can drive the passes itself instead
    /// of waiting for [`Loader::run`] to notice.
    ///
    /// A failed stage does not end the pass. C logs it and goes on to the next stage, including the
    /// op drain: `e7923ed` removed the `if (SYS_conf_reload) continue;` that used to jump from a
    /// failed article pass straight back to the top, and the comment left at `backend_leafok_loader.c:197-199`
    /// says why — the wait at the bottom is the loop's floor, and a pass that skipped it retried
    /// the same unresolvable board as fast as it could read. Asking for the config reload still
    /// means the *next* pass reads the config first; it no longer means the rows behind it go
    /// unread. The two exit tests between the stages (`backend_leafok_loader.c:1269-1272`,
    /// `1295-1298`) mean the articles a pass got through are still counted while the user tables
    /// are left for a pass that runs to the end.
    pub async fn tick(&mut self) {
        if self.state.is_phpbb() {
            self.phpbb_tick().await;
            return;
        }

        if self.reload_config {
            self.reload_config = false;
            Self::report_config_pass(self.load_section_config().await);
        }

        // `backend_leafok_loader.c:1231-1242`: the full rebuild on the first successful pass, a
        // delta on every pass after it.
        let load_all = !self.mail_unread_loaded;
        match self.load_unread_mail_from_db(load_all).await {
            Ok(watermark) if load_all => {
                self.mail_unread_loaded = true;
                tracing::info!("Unread mail map loaded, last_mid = {watermark}");
            }
            Ok(_) => {}
            Err(reason) => {
                let which = if load_all { "all" } else { "incremental" };
                tracing::error!("mail_unread_load_{which}() error ({reason})");
            }
        }

        // `:963-966` and `:947-961`: the figure in the line is what reached the arena, so a batch
        // that failed part way still reports the rows that landed before it.
        let before = self.state.board().article_count();
        if let Err(e) = self.append_new_articles().await {
            if matches!(e, LoaderError::UnknownSection) {
                self.reload_config = true;
            }
        }
        let load_count = self.state.board().article_count().saturating_sub(before);
        if load_count > 0 {
            let last_aid = self.state.board().last_aid();
            tracing::info!("incrementally loaded {load_count} articles (last_aid={last_aid})");
        }

        if self.state.is_exiting() {
            return;
        }

        let last_mid = self.state.board().last_op_mid();
        if let Err(e) = self.replay_ops().await {
            if matches!(e, LoaderError::UnknownSection) {
                self.reload_config = true;
            }
        }
        let watermark = self.state.board().last_op_mid();
        if watermark > last_mid {
            tracing::info!(
                "proceeded {} article logs (last_mid={watermark})",
                watermark - last_mid
            );
        }

        if self.state.is_exiting() {
            return;
        }

        let now = Instant::now();
        if now >= self.next_users {
            self.next_users = now + USER_LIST_INTERVAL;
            // `backend_leafok_loader.c:1303-1316`: the clock advances even when a reload fails.
            if let Err(e) = self.reload_roster().await {
                tracing::error!("user_list_reload() error: {e}");
            }
            if let Err(e) = self.update_stats().await {
                tracing::error!("user_stat_update() error: {e}");
            }
        }
        if now >= self.next_online {
            self.next_online = now + USER_ONLINE_INTERVAL;
            if let Err(e) = self.reload_online().await {
                tracing::error!("user_online_list_reload() error: {e}");
            }
        }
    }

    /// `section_list_loader_launch` (`section_list_loader.c:55`) minus the `fork()`, which is
    /// also why the daemon gives this task the loader that ran [`Loader::initial_load`]: the C
    /// child inherited the parent's `last_article_op_log_mid` along with the rest of its memory,
    /// and the cursor is what lets a pass reach the op log at all.
    ///
    /// Launching is guarded by `SYS_loader_process_count > 0` (`section_list_loader.c:62`) and
    /// sets that count instead of the children's (`:72`), so the loader is never one of the
    /// sessions the accept gate counts. [`supervise`] relaunches through this same rule, which is
    /// why a restart continues from the pool's cursor rather than from the head of the log.
    ///
    /// The C child wakes once a second until the configured interval has passed since the top of
    /// its loop (`:146-152`), and that wait is the loop's floor: no failed stage shortens it. The
    /// task sleeps for whatever is left of `section_list_load_interval`, which gives the same
    /// period, and stops when the daemon does.
    pub async fn run(mut self) {
        loop {
            let started = Instant::now();
            self.tick().await;
            // `:141-144`, the `while (!SYS_server_exit)` that heads the C loop: the daemon's flag
            // ends the loader at the stage boundary that skipped the rest of this pass, without
            // waiting out the interval.
            if self.state.is_exiting() {
                break;
            }
            let interval = self.state.config().section_list_load_interval.max(0) as u64;
            let rest = Duration::from_secs(interval).saturating_sub(started.elapsed());
            tokio::select! {
                _ = tokio::time::sleep(rest) => {}
                _ = self.state.shutdown() => break,
            }
        }
    }

    /// `backend_phpbb_loader_poll` (`backend_phpbb_loader.c:1079-1109`), which is all the phpbb
    /// loader pass contains: the change drain and the two clock-gated user tables. The drain
    /// never asks for a section reload, so the pass has no config stage, and it has none of the
    /// leafok stages — no mail map, no article or op replay, no counters. The clocks advance
    /// after every attempt, failed ones included, and a `None` clock (C's `0`) is always due.
    async fn phpbb_tick(&mut self) {
        match self.phpbb_poll_changes().await {
            Ok(()) => {}
            Err(err) => tracing::error!("bbs_backend_loader_poll() error ({err})"),
        }

        let now = Instant::now();
        let due = self.phpbb.as_ref().is_some_and(|phpbb| {
            phpbb
                .users_tm
                .is_none_or(|tm| now - tm >= USER_LIST_INTERVAL)
        });
        if due {
            if self.phpbb_user_list_reload().await.is_err() {
                tracing::error!("phpbb_loader: user list refresh failed");
            }
            if let Some(phpbb) = self.phpbb.as_mut() {
                phpbb.users_tm = Some(now);
            }
        }

        let now = Instant::now();
        let due = self.phpbb.as_ref().is_some_and(|phpbb| {
            phpbb
                .online_tm
                .is_none_or(|tm| now - tm >= USER_ONLINE_INTERVAL)
        });
        if due {
            if self.phpbb_online_list_reload().await.is_err() {
                tracing::error!("phpbb_loader: online list refresh failed");
            }
            if let Some(phpbb) = self.phpbb.as_mut() {
                phpbb.online_tm = Some(now);
            }
        }
    }

    /// `phpbb_loader_poll_changes`, gated by `backend_phpbb_loader.c:1088`. The drain logs its own
    /// per-batch failures; what comes back here feeds only the caller's one line.
    async fn phpbb_poll_changes(&mut self) -> Result<(), LoaderError> {
        let phpbb = self
            .phpbb
            .as_mut()
            .ok_or_else(|| LoaderError::Phpbb("loader backend was not created".to_string()))?;
        let client = std::sync::Arc::clone(&phpbb.client);
        let config = self.state.config();
        let cache_dir = self.cache_dir.to_string_lossy().into_owned();
        let env = crate::phpbb::loader::CacheEnv {
            cache_dir: &cache_dir,
            bbs_name: &config.bbs_name,
            bbs_server: &config.bbs_server,
        };
        crate::phpbb::loader::poll_changes(
            &mut phpbb.changes,
            &client,
            &self.state,
            &env,
            i64::from(config.phpbb_batch_limit),
        )
        .await
        .map_err(LoaderError::Phpbb)
    }

    /// The phpbb branch of `user_list_reload` (`src/backend_user_list.c:62-83`): publish, then
    /// count the pool rows on C's line. A failed load has logged its own reason inside
    /// `backend_phpbb_user_list.c:155`.
    async fn phpbb_user_list_reload(&self) -> Result<(), LoaderError> {
        let client = self.phpbb_client()?;
        let roster = crate::phpbb::userlist::user_list_load(client)
            .await
            .map_err(LoaderError::Phpbb)?;
        let count = roster.users.len();
        self.state.publish_roster(roster);
        tracing::error!("Loaded {count} users from phpBB");
        Ok(())
    }

    /// The phpbb branch of `user_online_list_reload` (`src/backend_user_list.c:110-128`). The
    /// load zeroes the login count (`backend_phpbb_user_list.c:228-231`) — there is no
    /// `user_login_log` behind a phpBB board — and the pair publishes as one pass.
    async fn phpbb_online_list_reload(&self) -> Result<(), LoaderError> {
        let client = self.phpbb_client()?;
        let online = crate::phpbb::userlist::online_list_load(client)
            .await
            .map_err(LoaderError::Phpbb)?;
        self.publish_online_pass(online, Some(0));
        Ok(())
    }

    /// The loader's dedicated client, never the process-wide one the sessions use
    /// (`backend_phpbb_loader.c:1022-1028`). A missing one is the create refusal [`Loader::new`]
    /// already logged; C's entries answer failure without retrying a config that names neither
    /// a worker nor a daemon socket.
    fn phpbb_client(&self) -> Result<&crate::phpbb::client::PhpbbClient, LoaderError> {
        self.phpbb
            .as_ref()
            .map(|phpbb| &*phpbb.client)
            .ok_or_else(|| LoaderError::Phpbb("loader backend was not created".to_string()))
    }

    /// `user_list_pool_reload(0)`: rebuild the roster and publish it, which is the buffer
    /// index swap of `user_list.c:691-693` expressed as an [`std::sync::Arc`].
    pub async fn reload_roster(&self) -> Result<(), LoaderError> {
        let rows = self.state.db.roster().await?;
        self.state.publish_roster(Roster::load(&rows));
        Ok(())
    }

    /// `user_list_pool_reload(1)`, whose query filters on `BBS_user_off_line` (`:296`). The pass
    /// is both queries and one publish: C loads the list, then `user_login_count_load` (`:429`),
    /// and reaches its index swap (`:759-765`) only if neither failed — so the online roster a
    /// user sees and the 累计访问人次 beside it always come from the same pass.
    pub async fn reload_online(&self) -> Result<(), LoaderError> {
        let rows = self.state.db.online(USER_OFF_LINE_SECS).await?;
        let online = {
            let roster = self.state.roster();
            OnlineList::load(&rows, &roster)
        };
        let count = self.state.db.login_count().await?;
        self.publish_online_pass(online, count);
        Ok(())
    }

    /// The publish half of [`Loader::reload_online`]: one swap carrying both results, so the
    /// pair a user sees is always a pair from the same pass. Split out because the queries
    /// cannot run without the board's database.
    fn publish_online_pass(&self, online: OnlineList, count: Option<i32>) {
        self.state.publish_online(online);
        // `:453-460` assigns in both branches, so a `user_login_log` with no rows resets the
        // total to 0 instead of leaving the previous pass standing.
        self.state.set_login_count(count.unwrap_or(0));
    }

    /// `user_stat_update`, which the C loader calls right after the roster because the
    /// counters only cover the uids the roster knows.
    pub async fn update_stats(&self) -> Result<(), LoaderError> {
        let roster = self.state.roster();
        self.state.board_mut().update_stats(&roster);
        Ok(())
    }

    /// `load_section_config_from_db(1)` (`backend_leafok_loader.c:237`): the config rows and the digest menus together, as
    /// `main.c:529` and `net_server.c:1103` ask for it. The loader child's own refresh (`section_list_loader.c:121`)
    /// passes `0`, and the port has no second process to keep the halves apart, so one pass does
    /// what C's two did. The master names are read before the board lock: they came back once per
    /// board, inside that board's lock, whose `break` did not release the lock until d7f2f5d, and a
    /// single query for all of them replaced that loop. A failed read leaves the previous config in
    /// place, which the next pass tries again.
    pub async fn load_section_config(&self) -> Result<(), LoaderError> {
        if self.state.is_phpbb() {
            // `backend_phpbb_loader_load_sections` (`backend_phpbb_loader.c:1043-1051`): the
            // `(void)update_gen_ex` flag means a phpbb pass never touches the digest menus.
            let client = self.phpbb_client()?;
            return crate::phpbb::loader::load_sections(client, &self.state)
                .await
                .map_err(LoaderError::Phpbb);
        }

        let rows = self.state.db.sections().await?;
        // `backend_leafok_loader.c:285-292` numbers each board's masters `1..=3` in the order the old
        // per-board query used, so one round trip feeds the merge at `351-361`.
        let masters = self.state.db.masters().await?;
        let sids = rows.iter().map(|row| row.sid).collect::<Vec<i16>>();
        let master_lists = crate::db::master_lists(&sids, &masters);

        let mut board = self.state.board_mut();
        load_section_config_into(&mut board, &rows, &master_lists)?;
        load_gen_ex_menus_into(&mut board, &rows, &self.gen_ex_dir);
        Ok(())
    }

    /// `backend_leafok_loader.c:172-179`: a config pass answers with exactly one line, the success
    /// one on the common stream (`log_common("Reloaded sections")`) and the failure one on the
    /// error stream.
    fn report_config_pass(result: Result<(), LoaderError>) {
        match result {
            Ok(()) => tracing::info!("Reloaded sections"),
            Err(e) => tracing::error!("bbs_backend_loader_load_sections(0) error: {e}"),
        }
    }

    /// `:947-948`: C prints one line for a batch that came back negative, from the loop that still
    /// holds the start AID it asked for. The `(%d)` there is the loader's own return code; the port
    /// has no numeric channel, so the reason it stopped is what goes into the parentheses.
    fn note_article_pass_failure(&self, start_aid: i32, reason: &dyn fmt::Display) {
        tracing::error!(
            "append_articles_from_db(start_aid = {start_aid}, global_lock = 0, limit = {LOAD_BATCH}) error ({reason})"
        );
    }

    /// `load_unread_mail_from_db` (`backend_leafok_loader.c:1109-1135`): rebuild the unread-mail map
    /// (`mail_unread_load_all`) or merge only the letters past its watermark
    /// (`mail_unread_load_incremental`), then publish the new map. The `Err` string is C's negative
    /// return (`-2` for a query, `-3` for a full table), which the caller reports in
    /// `mail_unread_load_%s() error (%d)`.
    async fn load_unread_mail_from_db(&self, load_all: bool) -> Result<i32, &'static str> {
        if load_all {
            let max_mid = self
                .state
                .db
                .mail_max_mid()
                .await
                .map_err(|e| {
                    tracing::error!("Query max mail MID error: {e}");
                    "-2"
                })?
                .unwrap_or(0);
            let rows = self.state.db.mail_unread_all().await.map_err(|e| {
                tracing::error!("Query unread mails error: {e}");
                "-2"
            })?;
            let mut map = MailUnreadMap::build(rows).map_err(|()| "-3")?;
            map.set_watermark(max_mid);
            self.state.publish_unread(map);
            Ok(max_mid)
        } else {
            let current = self.state.unread();
            let mut map = (*current).clone();
            let rows = self
                .state
                .db
                .mail_unread_delta(current.watermark())
                .await
                .map_err(|e| {
                    tracing::error!("Query incremental unread mails error: {e}");
                    "-2"
                })?;
            map.apply_delta(rows).map_err(|()| "-3")?;
            let watermark = map.watermark();
            self.state.publish_unread(map);
            Ok(watermark)
        }
    }

    /// `append_articles_from_db(last_aid + 1, 0, LOAD_ARTICLE_COUNT_LIMIT)`, run until a batch
    /// comes back short (`:941-955`). Returns the articles loaded.
    pub async fn append_new_articles(&self) -> Result<usize, LoaderError> {
        let mut total = 0;

        loop {
            let exiting = self.state.is_exiting();
            let start_aid = self.state.board().last_aid() + 1;
            let rows = match self
                .state
                .db
                .articles_from(start_aid, LOAD_BATCH as i32)
                .await
            {
                Ok(rows) => rows,
                Err(err) => {
                    self.note_article_pass_failure(start_aid, &err);
                    return Err(err.into());
                }
            };
            let fetched = rows.len();
            let (appended, append_err) = {
                let mut board = self.state.board_mut();
                append_articles_pass(&mut board, &rows, exiting)
            };

            // C renders the cache of each post as it appends it (`:401`), so the rows that
            // reached the pool are rendered even when the batch then failed. A failed batch
            // renders all of them: the rows whose board the pool does not have are exactly the
            // ones [`generate_caches_from_rows`] skips, and a file for a post the pool refused
            // for now only waits there for the pass that takes it.
            let to_render = match append_err {
                None => &rows[..appended],
                Some(_) => rows.as_slice(),
            };
            self.render_row_caches(to_render);

            // `:561-567`: the attachment tables of the rows that landed, even when the pass then
            // failed; a sync failure only becomes the pass's result when nothing else already
            // was.
            let attachment_aids: Vec<i32> = rows[..appended]
                .iter()
                .filter(|row| row.attachment_count > 0)
                .map(|row| row.aid)
                .collect();
            let sync = {
                let dir = self.cache_dir.to_string_lossy();
                sync_article_meta_attachments_batch(
                    &self.state.db,
                    &dir,
                    &self.state,
                    &attachment_aids,
                )
                .await
            };
            let mut failure = append_err;
            if let Err(e) = sync {
                tracing::error!("sync_article_meta_attachments_batch() error");
                if failure.is_none() {
                    failure = Some(e);
                }
            }

            if let Some(err) = failure {
                self.note_article_pass_failure(start_aid, &err);
                return Err(err);
            }
            total += appended;

            // A full batch is followed up (`:955`), and so is one that stopped at the attachment
            // capacity check (`APPEND_ARTICLES_RETRY`, `:355-359`, `:571-574`): both have more
            // rows behind them that the next query from the new `last_aid` picks up.
            if appended == fetched && fetched == LOAD_BATCH && !exiting {
                continue;
            }
            if appended < fetched && !exiting {
                continue;
            }
            return Ok(total);
        }
    }

    /// `article_cache_generate_all` for one batch of appended rows, under the boards' *read* lock.
    /// The two site strings come from the live config, so `SIGHUP` changes the header and
    /// footer of whatever is rendered after it.
    fn render_row_caches(&self, rows: &[ArticleRow]) {
        if rows.is_empty() {
            return;
        }

        let config = self.state.config();
        let board = self.state.board();
        let dir = self.cache_dir.to_string_lossy();
        let rendered =
            generate_caches_from_rows(&dir, &config.bbs_name, &config.bbs_server, &board, rows);
        if rendered > 0 {
            tracing::debug!("generated {rendered} article cache files");
        }
    }

    /// The same for the `'M'` ops a replay applied.
    fn render_modify_caches(&self, ops: &[OpRow], extras: &[OpExtra], applied: usize) {
        if applied == 0 {
            return;
        }

        let config = self.state.config();
        let board = self.state.board();
        let dir = self.cache_dir.to_string_lossy();
        let rendered = generate_caches_from_modifies(
            &dir,
            &config.bbs_name,
            &config.bbs_server,
            &board,
            ops,
            extras,
            applied,
        );
        if rendered > 0 {
            tracing::debug!("generated {rendered} article cache files");
        }
    }

    /// `article_cache_update_meta_attachments` for the applied `'M'`/`'C'` ops (`:695-705`,
    /// `:745-764`). C writes the table inside the op's own turn; the port writes it after
    /// [`Loader::render_modify_caches`] has laid a fresh `<meta>` file down, so the new file
    /// keeps the `[article N]` links of its text, and logs a failure where C's `ret = -5` breaks
    /// the batch.
    fn update_op_meta_attachments(&self, ops: &[OpRow], extras: &[OpExtra], applied: usize) {
        if applied == 0 {
            return;
        }

        let board = self.state.board();
        let dir = self.cache_dir.to_string_lossy();
        for (op, extra) in ops.iter().take(applied).zip(extras) {
            let letter = op.kind.as_bytes().first().copied().unwrap_or(b'?');
            if letter != b'M' && letter != b'C' {
                continue;
            }
            let Some(attachments) = extra.attachments.as_deref() else {
                continue;
            };
            let Some(article) = board.article_by_aid(op.aid) else {
                continue;
            };
            if cache::update_meta_attachments(&dir, article, attachments).is_err() {
                tracing::error!(
                    "article_cache_update_meta_attachments(aid={}) error",
                    op.aid
                );
            }
        }
    }

    /// `:577-589`: the counters of the stalled-queue alarm. A different op holds the queue back, so
    /// the streak starts again; the same op has now blocked this many passes in a row, and at
    /// [`OP_LOG_BLOCKED_ALARM_TICKS`] the pass says out loud that it is stuck. The pass ends on the
    /// row either way, which is why the early ones stay quiet.
    fn count_blocked(&mut self, op: &OpRow) {
        if op.mid != self.blocked_mid {
            self.blocked_mid = op.mid;
            self.blocked_ticks = 0;
        }
        self.blocked_ticks += 1;

        if self.blocked_ticks >= OP_LOG_BLOCKED_ALARM_TICKS {
            let board = self.state.board();
            // `row[2][0]` is the first byte of the type, and `article_block_last_aid()` the head of
            // the arena the missing article would have been appended under.
            let letter = op.kind.as_bytes().first().copied().unwrap_or(b'?') as char;
            tracing::error!(
                "article_block_find_by_aid({}) error: article of op-log (mid = {}, type = {letter}) \
                 is still not loaded after {} passes, op-log processing is stalled here (last_aid = {})",
                op.aid,
                op.mid,
                self.blocked_ticks,
                board.last_aid()
            );
        }
    }

    /// `:980-982`: the line C prints for every op pass that came back negative, naming the cursor
    /// the next pass starts from. C's `(%d)` is its return code (`-2` for a row whose article is
    /// not in the arena, `-3` for a query, `-101` for a board the pool does not have); the port has
    /// no numeric channel, so the reason it stopped is what goes into the parentheses.
    fn note_op_pass_failure(&self, reason: &dyn fmt::Display) {
        tracing::error!(
            "apply_article_op_log_from_db(limit = {LOAD_BATCH}) error ({reason}), next pass resumes after mid = {}",
            self.state.board().last_op_mid()
        );
    }

    /// `apply_article_op_log_from_db` in its batched form (`881-893`). Returns the ops applied, and
    /// [`LoaderError::UnknownSection`] when the board config should be read again before the next
    /// attempt. The cursor is read from the pool at the head of every batch, the way C reads it at
    /// the head of every call (`:494`), so a pass that applied nothing leaves the next one on the
    /// same op.
    pub async fn replay_ops(&mut self) -> Result<usize, LoaderError> {
        let mut total = 0;

        loop {
            let exiting = self.state.is_exiting();
            // Read the cursor and let the guard go before the query, or the batch loop would hold
            // the board across an `.await`.
            let mid = self.state.board().last_op_mid();
            let ops = match self.state.db.ops_after(mid, LOAD_BATCH as i32).await {
                Ok(ops) => ops,
                Err(err) => {
                    self.note_op_pass_failure(&err);
                    return Err(err.into());
                }
            };
            if ops.is_empty() {
                return Ok(total);
            }

            let states = {
                let board = self.state.board();
                OpStates::snapshot(&board, &ops)
            };
            let extras = match {
                let dir = self.cache_dir.to_string_lossy();
                fetch_op_extras(&self.state.db, &dir, states, &ops).await
            } {
                Ok(extras) => extras,
                Err(err) => {
                    self.note_op_pass_failure(&err);
                    return Err(err);
                }
            };
            let replay = {
                let mut board = self.state.board_mut();
                apply_ops(&mut board, &ops, &extras, exiting)
            };
            // `:646-652`, after the pool step: an op the replay did not reach has not changed the
            // article, so it needs no file yet.
            self.render_modify_caches(&ops, &extras, replay.applied);
            self.update_op_meta_attachments(&ops, &extras, replay.applied);
            total += replay.applied;

            if replay.applied > 0 {
                // `:819-820`: whatever was blocking, an op that got through ends the streak.
                self.blocked_mid = 0;
                self.blocked_ticks = 0;
            }

            match replay.stop {
                None if ops.len() == LOAD_BATCH && !exiting => {}
                None => return Ok(total),
                Some(Stop::ServerExit) => {
                    // Not a failure: `:561-568` breaks with `ret` still 0, so the C caller sees a
                    // non-negative count and prints nothing. The cursor is in the pool, which is
                    // what lets the next loader resume from here.
                    tracing::debug!("article op replay stopped at the exit flag");
                    return Ok(total);
                }
                Some(stop) => {
                    if let Stop::NotLoaded = stop {
                        self.count_blocked(&ops[replay.applied]);
                    }
                    self.note_op_pass_failure(&stop);
                    match stop {
                        Stop::UnknownSection => return Err(LoaderError::UnknownSection),
                        _ => return Ok(total),
                    }
                }
            }
        }
    }
}

/// What the daemon does with a loader that stopped on its own
/// (`net_server.c:835-875`, the branch that reaps the loader pid).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoaderStop {
    /// The daemon is exiting, so the loader was asked to stop and nothing is missing.
    Asked,
    /// Relaunch it: the board list would go stale otherwise.
    Restart,
    /// It died again inside [`LOADER_RESTART_INTERVAL`], so the fault is in the loader and the
    /// daemon goes down rather than relaunching it forever.
    Fatal,
}

/// The rule beside C's `section_list_loader process (%d) exited, status=%d` lines. `since_restart`
/// is how long the loader that just died had been running since it was last relaunched; `None` is
/// the state `net_server.c:644` seeds `tm_loader_restart` with, which makes every comparison
/// against [`LOADER_RESTART_INTERVAL`] pass — the first death of the daemon's life is always old
/// enough to repair, because the process had its whole uptime to prove itself.
pub fn loader_stop_action(exiting: bool, since_restart: Option<Duration>) -> LoaderStop {
    if exiting {
        LoaderStop::Asked
    } else if since_restart.is_some_and(|up| up < LOADER_RESTART_INTERVAL) {
        LoaderStop::Fatal
    } else {
        LoaderStop::Restart
    }
}

/// [`Loader::run`] under the reap-and-relaunch rule of `net_server.c:835-875` and the exit wait of
/// `main.c:584-642`, as one supervising task.
///
/// A loader task that ends on its own has seen the daemon's exit flag, which is C's
/// `SYS_server_exit` guard and means nothing needs doing. One that panics is the process death C
/// reaps: the daemon relaunches it, and the new loader takes up the op cursor where its predecessor
/// left it, because `123de43` moved that cursor into the pool the two of them share. `fork()` gave
/// C's replacement the parent's memory for the same effect; starting from the head of the log
/// instead would leave every op between the two unreplayed.
pub async fn supervise(loader: Loader, root: PathBuf) {
    let state = std::sync::Arc::clone(&loader.state);
    let mut last_restart: Option<Instant> = None;
    let mut running = tokio::spawn(loader.run());

    loop {
        let ended = tokio::select! {
            ended = &mut running => Some(ended),
            _ = state.shutdown() => None,
        };

        let Some(ended) = ended else {
            // `main.c:585-604`: the exit flag is the SIGTERM, and a loader stuck in a database
            // call is the process that has to be killed. An aborted task runs the `Drop` of its
            // future, so the board write lock it held is handed back the way a dead child's
            // `flock` was released by the kernel.
            if tokio::time::timeout(LOADER_EXIT_TIMEOUT, &mut running)
                .await
                .is_err()
            {
                tracing::error!("Force kill section_list_loader task");
                running.abort();
                if tokio::time::timeout(LOADER_KILL_TIMEOUT, &mut running)
                    .await
                    .is_err()
                {
                    // `main.c:605-609`: the last stage of the escalation, where the parent stops
                    // waiting on a loader that will not come. The task stays aborted-in-place
                    // here rather than reaped, and the flag is what says so at the end.
                    tracing::error!(
                        "Main process prepare to exit without waiting for loader process any longer"
                    );
                    state.mark_shutdown_incomplete();
                }
            }
            return;
        };

        if ended.is_ok() {
            return;
        }

        match loader_stop_action(state.is_exiting(), last_restart.map(|at| at.elapsed())) {
            LoaderStop::Asked => return,
            LoaderStop::Fatal => {
                // `net_server.c:780-784`: the code is what tells the parent's tail that a server
                // which ran gave up, as opposed to one that never started. C's second `-2` site is
                // a relaunch that cannot be forked (`818`), which a spawned task has no
                // equivalent of, and the loader's pool-not-attached line at
                // `backend_leafok_loader.c:754` has none either: this pool is always attached.
                tracing::error!("section_list_loader task exited too quickly. Exiting...");
                state.server_gave_up(-2);
                state.exit();
                return;
            }
            LoaderStop::Restart => {
                tracing::error!("section_list_loader task exited unexpectedly. Try restarting...");
                last_restart = Some(Instant::now());
                let next = Loader::new(std::sync::Arc::clone(&state), &root);
                running = tokio::spawn(next.run());
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/test_loader.rs"]
mod tests;
