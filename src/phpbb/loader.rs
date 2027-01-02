/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2003-2008, 2026-2027 Ling YE <leaflet@leafok.com> */
//! phpBB snapshot/change projection into the article pool.
//!
//! Mirrors `utils/phpbb/backend_phpbb_loader.c`. Three port-wide deviations:
//!
//! * C takes a per-section rw-lock around every record (`global_locked` distinguishes
//!   the one unlocked batch pass from the write-locked boot pass); Rust runs both passes
//!   with the whole [`Board`] borrowed mutably, so the flag only survives where it has
//!   semantics — the pending-reparent queue is built on the boot pass alone.
//! * C's line callback aborts the stream the moment one record fails; the port collects
//!   the batch first, and a failing record ends the *batch* with the same
//!   `callback_aborted` error text the client would have reported.
//! * `section_list_create` keys sections as `int32_t` while [`Section::sid`] is `i16`; a
//!   `board_id` that does not fit is refused with an error instead of silently wrapping.

use crate::board::{Article, Board, SectionClass, trunc_bytes};
use crate::cache;
use crate::paths::{
    ARTICLE_TITLE_MAX_LEN, MASTER_LIST_BYTES, MAX_CLASS, NICKNAME_MAX_LEN,
    SECTION_CLASS_NAME_MAX_LEN, SECTION_CLASS_TITLE_MAX_LEN, SECTION_NAME_MAX_LEN,
    SECTION_TITLE_MAX_LEN, USERNAME_MAX_LEN,
};
use crate::phpbb::client::{BackendArticle, BackendBoard, PhpbbClient};
use crate::phpbb::section::{self, aid_index, move_article};
use crate::phpbb::text::text_to_lml;
use crate::privilege::P_USER;
use crate::text_meta::{Attachment, FILENAME_MAX_LEN, MAX_ATTACHMENTS};

/// `phpbb_changes_cursor` (`backend_phpbb_loader.c:31`): the durable watermark between poll passes. C keeps it
/// as a module static; the port holds it in [`PhpbbLoader`].
pub struct PhpbbLoader {
    pub changes_cursor: String,
}

/// `PENDING_REPARENT` (`backend_phpbb_loader.c:38-45`): an appended article whose destination root had not
/// been loaded yet, retried once the whole batch is in.
struct PendingReparent {
    sid: i16,
    aid: i32,
    dest_tid: i32,
    visible: bool,
}

/// `APPLY_CTX` (`backend_phpbb_loader.c:47-53`).
struct ApplyCtx {
    /// True on the boot pass; gates the pending-reparent queue only.
    global_locked: bool,
    appended: i64,
    updated: i64,
    removed: i64,
    pending: Vec<PendingReparent>,
}

impl Default for ApplyCtx {
    fn default() -> Self {
        Self {
            global_locked: false,
            appended: 0,
            updated: 0,
            removed: 0,
            pending: Vec::new(),
        }
    }
}

/// Everything one cache render needs besides the article itself.
pub struct CacheEnv<'a> {
    pub cache_dir: &'a str,
    pub bbs_name: &'a str,
    pub bbs_server: &'a str,
}

/// `BBS_BACKEND_MODERATOR_MAX` joined into the section's buffer budget: the C stack
/// buffer is `(BBS_username_max_len + 1) * 3 + 1` (`backend_phpbb_loader.c:207`).
const MASTER_LIST_BUF: usize = MASTER_LIST_BYTES + 1;

/// `phpbb_make_cid` (`backend_phpbb_loader.c:99-118`): FNV-1a over `"%lld:%s"`, forced to an odd positive
/// value. C builds the key through `snprintf(key, 224, …)`; the port reproduces the
/// 223-byte cut.
pub fn make_cid(article_id: i64, revision: &str) -> i32 {
    let key = crate::board::trunc_bytes(&format!("{article_id}:{revision}"), 223);
    let mut h: u64 = 1469598103934665603;
    for b in key.as_bytes() {
        h ^= u64::from(*b);
        h = h.wrapping_mul(1099511628211);
    }
    ((h & 0x7fff_ffff) | 1) as i32
}

/// `phpbb_build_master_list` (`backend_phpbb_loader.c:120-147`): up to three moderators, each clipped to the
/// username buffer, space-joined with a trailing space, skipping any name that does not
/// fit the remaining budget.
pub fn build_master_list(board: &BackendBoard) -> String {
    let mut out = String::new();
    for name in &board.moderators {
        let name = crate::board::trunc_bytes(name, USERNAME_MAX_LEN);
        let len = name.len();
        if len == 0 || out.len() + len + 2 > MASTER_LIST_BUF {
            continue;
        }
        out.push_str(&name);
        out.push(' ');
    }
    out
}

fn section_pos(board: &Board, sid: i16) -> Option<usize> {
    board.sections.iter().position(|s| s.sid == sid)
}

/// `PHPBB_SECTION_CTX` (`backend_phpbb_loader.c:159-167`): the category table and section order
/// the callback builds during one `load_sections` pass.
struct SectionCtx {
    classes: Vec<SectionClass>,
    next_class_order: i32,
    next_section_order: i32,
    need_reorder: bool,
    count: i32,
}

impl Default for SectionCtx {
    fn default() -> Self {
        Self {
            classes: Vec::new(),
            next_class_order: 0,
            next_section_order: 0,
            need_reorder: false,
            count: 0,
        }
    }
}

impl SectionCtx {
    /// `phpbb_find_class` (`backend_phpbb_loader.c:169-181`).
    fn find_class_index(&self, class_id: i32) -> Option<usize> {
        self.classes.iter().position(|class| class.cid == class_id)
    }

    /// `phpbb_add_class` (`backend_phpbb_loader.c:183-200`): a new class takes the next `sort_order` in board order.
    fn add_class(&mut self, class_id: i32, name: &str, title: &str) -> Option<()> {
        if self.classes.len() >= MAX_CLASS {
            tracing::error!("phpBB section class count reached limit {MAX_CLASS}");
            return None;
        }
        self.classes.push(SectionClass {
            cid: class_id,
            sort_order: self.next_class_order,
            name: trunc_bytes(name, SECTION_CLASS_NAME_MAX_LEN),
            title: trunc_bytes(title, SECTION_CLASS_TITLE_MAX_LEN),
        });
        self.next_class_order += 1;
        Some(())
    }
}

/// `phpbb_section_cb` (`backend_phpbb_loader.c:202-304`) for one board record. Categories
/// (`forum_type = 0`) populate the class table; forums (`1`) become sections; links are skipped.
fn apply_board(board: &mut Board, b: &BackendBoard, ctx: &mut SectionCtx) -> Result<(), String> {
    let class_title = if b.title.is_empty() {
        &b.name
    } else {
        &b.title
    };

    if b.board_type == 0 {
        // FORUM_CAT: its own board id is the class id.
        match ctx.find_class_index(b.board_id) {
            Some(index) => {
                let class = &mut ctx.classes[index];
                class.name = trunc_bytes(&b.name, SECTION_CLASS_NAME_MAX_LEN);
                class.title = trunc_bytes(class_title, SECTION_CLASS_TITLE_MAX_LEN);
                return Ok(());
            }
            None => {
                return ctx
                    .add_class(b.board_id, &b.name, class_title)
                    .ok_or_else(|| "section class limit reached".to_string());
            }
        }
    }
    if b.board_type != 1 {
        // FORUM_POST; skip link (2).
        return Ok(());
    }

    // A forum whose category record was not seen (or has parent_id 0) gets a fallback class.
    if ctx.find_class_index(b.parent_id).is_none() {
        let fallback = if b.parent_id == 0 {
            "默认".to_string()
        } else {
            format!("分类{}", b.parent_id)
        };
        ctx.add_class(b.parent_id, &fallback, &fallback)
            .ok_or_else(|| "section class limit reached".to_string())?;
    }

    let Ok(sid) = i16::try_from(b.board_id) else {
        tracing::error!(
            "phpbb_loader: board_id {} exceeds the section id range",
            b.board_id
        );
        return Ok(());
    };
    let mut sname = trunc_bytes(&b.name, SECTION_NAME_MAX_LEN);
    if sname.is_empty() {
        sname = trunc_bytes(&format!("f{}", b.board_id), SECTION_NAME_MAX_LEN);
    }
    let stitle = trunc_bytes(class_title, SECTION_TITLE_MAX_LEN);
    let master_list = build_master_list(b);

    let existed = section_pos(board, sid);
    if existed.is_none() {
        if board
            .create_section(sid, &sname, &stitle, &master_list)
            .is_none()
        {
            tracing::error!("section_list_create(sid={sid}) error");
            return Err("section_list_create failed".to_string());
        }
        ctx.need_reorder = true;
    } else {
        // `section_list_update` fails only for a name collision; Board::update_section is
        // infallible here (v1.15 rename semantics), so the C error leg has no port equivalent.
        board.update_section(sid, &sname, &stitle, &master_list);
    }

    let i = section_pos(board, sid).expect("section just created or updated");
    let p_section = &mut board.sections[i];
    if p_section.class_id != b.parent_id || p_section.section_sort_order != ctx.next_section_order {
        ctx.need_reorder = true;
    }
    p_section.class_id = b.parent_id;
    p_section.read_user_level = if b.can_read != 0 { 0 } else { P_USER };
    p_section.write_user_level = if b.can_post != 0 || b.can_reply != 0 {
        0
    } else {
        P_USER
    };
    p_section.enable = true;
    p_section.ex_article_count = 0;
    p_section.section_sort_order = ctx.next_section_order;
    ctx.next_section_order += 1;
    ctx.count += 1;
    Ok(())
}

/// `phpbb_loader_load_sections` (`backend_phpbb_loader.c:306-344`). The uid/client-ip arguments C passes are
/// fixed (`0`, `"127.0.0.1"`). The reply arrives before the pool is touched, so no board
/// guard is held across the worker call.
pub async fn load_sections(
    client: &PhpbbClient,
    state: &crate::state::AppState,
) -> Result<(), String> {
    let boards = match client.boards(0, "127.0.0.1").await {
        Ok(boards) => boards,
        Err(err) => {
            tracing::error!("phpbb_loader_load_sections() error: {err}");
            return Err(err);
        }
    };
    let mut board = state.board_mut();
    let mut ctx = SectionCtx::default();
    let mut result: Result<(), String> = Ok(());
    for b in &boards {
        if let Err(err) = apply_board(&mut board, b, &mut ctx) {
            result = Err(err);
            break;
        }
    }

    // `backend_phpbb_loader.c:329-337`: class updates stay per-section; only class table changes,
    // new sections or changed section order make the sync take the global write lock.
    if let Err(err) = board.sync_classes(&ctx.classes, ctx.need_reorder) {
        tracing::error!("section_list_sync_classes() error ({err:?})");
        if result.is_ok() {
            result = Err(format!("section_list_sync_classes error: {err:?}"));
        }
    }
    if result.is_ok() {
        tracing::info!("Loaded {} phpBB forum section(s)", ctx.count);
    }
    result
}

/// `prepare_article` (`backend_phpbb_loader.c:344-406`): the article projection, its LML content, and the
/// masked source ip. `visible` is cleared together with `tid` when a visible reply's
/// root is missing or hidden.
fn prepare_article(board: &Board, rec: &BackendArticle, sid: i16) -> (Article, String, String) {
    let aid = rec.article_id as i32;
    let mut tid = 0;
    let mut visible = rec.visible != 0;
    if rec.article_id != rec.parent_post_id {
        tid = rec.parent_post_id as i32;
        if visible {
            let root_ok = board.article_by_aid(tid).is_some_and(|r| r.visible);
            if !root_ok {
                tid = 0;
                visible = false;
            }
        }
    }

    let article = Article {
        aid,
        tid,
        sid,
        cid: make_cid(rec.article_id, &rec.revision),
        uid: rec.poster_id,
        attachment_count: (rec.attachments.len()).min(MAX_ATTACHMENTS) as i32,
        visible,
        excerption: false,
        ontop: tid == 0 && rec.ontop != 0,
        lock: rec.lock != 0,
        transship: false,
        username: crate::board::trunc_bytes(&rec.author, USERNAME_MAX_LEN),
        nickname: crate::board::trunc_bytes(&rec.author, NICKNAME_MAX_LEN),
        title: crate::board::trunc_bytes(&rec.title, ARTICLE_TITLE_MAX_LEN),
        sub_dt: rec.sub_dt,
        ..Article::default()
    };

    let mut sub_ip = crate::board::trunc_bytes(&rec.sub_ip, 63);
    if sub_ip.is_empty() {
        sub_ip = "0.0.0.0".to_string();
    } else if sub_ip.contains('.') {
        sub_ip = crate::ipmask::mask(&sub_ip, 1, b'*');
    }

    let content_lml = text_to_lml(&rec.content);
    (article, content_lml, sub_ip)
}

/// `phpbb_sync_attachment_meta` (`backend_phpbb_loader.c:408-431`).
fn sync_attachment_meta(
    env: &CacheEnv<'_>,
    article: &Article,
    rec: &BackendArticle,
) -> Result<(), String> {
    let attachments: Vec<Attachment> = rec
        .attachments
        .iter()
        .map(|a| Attachment {
            file_aid: a.attach_id as i32,
            size: a.size,
            filename: crate::board::trunc_bytes(&a.filename, FILENAME_MAX_LEN),
        })
        .collect();
    cache::update_meta_attachments(env.cache_dir, article, &attachments).map_err(|e| e.to_string())
}

/// `phpbb_attachments_differ` (`backend_phpbb_loader.c:433-466`).
fn attachments_differ(
    env: &CacheEnv<'_>,
    existing: &Article,
    new_article: &Article,
    rec: &BackendArticle,
) -> bool {
    let count = new_article.attachment_count;
    if existing.attachment_count != count {
        return true;
    }
    if count <= 0 {
        return false;
    }
    if existing.cid != new_article.cid {
        return true;
    }
    let Ok(Some(meta)) = cache::load_meta(env.cache_dir, existing.cid) else {
        return true;
    };
    if meta.attachments.len() != count as usize {
        return true;
    }
    for (i, stored) in meta.attachments.iter().enumerate() {
        let src = &rec.attachments[i];
        let filename = crate::board::trunc_bytes(&src.filename, FILENAME_MAX_LEN);
        if stored.file_aid != src.attach_id as i32
            || stored.size != src.size
            || stored.filename != filename
        {
            return true;
        }
    }
    false
}

/// `phpbb_apply_article` (`backend_phpbb_loader.c:468-803`): the whole dispatch ladder. Returns the C `ret`:
/// a negative outcome aborts the batch like the aborting line callback.
fn apply_article(
    ctx: &mut ApplyCtx,
    board: &mut Board,
    env: &CacheEnv<'_>,
    rec: &BackendArticle,
) -> i32 {
    if rec.article_id <= 0 || rec.board_id <= 0 {
        return 0;
    }
    // Individual post-move records are superseded by the topic event emitted
    // after phpBB finishes syncing the source and destination topics.
    if rec.entity == "post" && rec.action == "move" {
        return 0;
    }
    let Ok(dest_sid) = i16::try_from(rec.board_id) else {
        tracing::error!(
            "phpbb_loader: board_id {} exceeds the section id range for article_id {}",
            rec.board_id,
            rec.article_id
        );
        return 0;
    };
    if section_pos(board, dest_sid).is_none() {
        tracing::error!(
            "phpbb_loader: unknown board_id={} for article_id={}",
            rec.board_id,
            rec.article_id
        );
        return 0;
    }

    let (new_article, content_lml, sub_ip) = prepare_article(board, rec, dest_sid);
    let is_move = rec.action == "move" || rec.action == "reroot";

    let p_existing = aid_index(&board.articles, new_article.aid);
    let mut skip_update = false;
    let mut ret = 0;
    let mut section_moved = false;

    // — section move leg —
    if let Some(idx) = p_existing {
        let src_sid_of = board.articles[idx].sid;
        if src_sid_of != dest_sid {
            match section_pos(board, src_sid_of) {
                None => {
                    tracing::error!(
                        "phpbb_loader: move article aid={} unknown source section sid={}",
                        board.articles[idx].aid,
                        src_sid_of
                    );
                    skip_update = true;
                    ret = -1;
                }
                Some(_) => {
                    if board.articles[idx].ontop {
                        board.articles[idx].ontop = false;
                        // C casts this `section_list_update_article_ontop` to void.
                        let _ = board.update_article_ontop(src_sid_of, idx);
                    }
                    let both_roots = board.articles[idx].tid == 0 && new_article.tid == 0;
                    let ok = if both_roots {
                        board
                            .move_topic(src_sid_of, dest_sid, board.articles[idx].aid)
                            .is_ok()
                    } else {
                        move_article(
                            board,
                            src_sid_of,
                            dest_sid,
                            new_article.aid,
                            new_article.tid,
                        ) >= 0
                    };
                    if ok {
                        section_moved = true;
                        if !both_roots {
                            tracing::info!(
                                "phpBB article move: aid={} sid={} -> {} root={}",
                                new_article.aid,
                                src_sid_of,
                                dest_sid,
                                new_article.tid
                            );
                        }
                    } else if both_roots {
                        tracing::error!(
                            "phpbb_loader: move topic aid={} from sid={} to sid={} failed",
                            new_article.aid,
                            src_sid_of,
                            dest_sid
                        );
                        skip_update = true;
                        ret = -1;
                    } else {
                        tracing::error!(
                            "phpbb_loader: move article aid={} from sid={} to sid={} root={} failed",
                            new_article.aid,
                            src_sid_of,
                            dest_sid,
                            new_article.tid
                        );
                        skip_update = true;
                        ret = -1;
                    }
                }
            }
        }
    }

    // — topic topology leg —
    if !skip_update {
        if let Some(idx) = p_existing {
            let cur_tid = board.articles[idx].tid;
            if cur_tid != new_article.tid {
                let ring_len_is_topic = board.articles[idx].topic_next != idx;
                if cur_tid == 0 && new_article.tid != 0 && ring_len_is_topic {
                    // Restoring an old first post re-emits the other root topic with its
                    // posts re-parented to the restored root: merge the whole source topic
                    // chain into the destination root chain.
                    let dest_root_ok =
                        aid_index(&board.articles, new_article.tid).is_some_and(|d| {
                            board.articles[d].tid == 0 && board.articles[d].sid == dest_sid
                        });
                    let merge_ret = if dest_root_ok {
                        let pos = section_pos(board, dest_sid).unwrap();
                        let (sections, articles) = (&mut board.sections, &mut board.articles);
                        section::merge_topics(
                            &mut sections[pos],
                            articles,
                            new_article.tid,
                            new_article.aid,
                        )
                    } else {
                        -2
                    };
                    if merge_ret < 0 {
                        tracing::error!(
                            "phpbb_loader: merge topic aid={} into root={} failed",
                            new_article.aid,
                            new_article.tid
                        );
                        skip_update = true;
                        ret = -1;
                    } else {
                        section_moved = true;
                        tracing::info!(
                            "phpBB topic merge: aid={} into root={}",
                            new_article.aid,
                            new_article.tid
                        );
                    }
                } else if rec.action == "reroot"
                    || (rec.entity == "post" && new_article.tid == 0 && cur_tid != 0)
                {
                    let new_root_aid = if new_article.tid == 0 {
                        new_article.aid
                    } else {
                        new_article.tid
                    };
                    let old_root_kept = cur_tid == 0 && new_article.tid != 0;
                    let pos = section_pos(board, dest_sid).unwrap();
                    let (sections, articles) = (&mut board.sections, &mut board.articles);
                    let rr = section::reroot_topic(&mut sections[pos], articles, new_root_aid);
                    let still_off = board.articles[idx].tid != new_article.tid;
                    if rr < 0 {
                        tracing::error!(
                            "phpbb_loader: reroot topic new_root={} (article={}) failed",
                            new_root_aid,
                            new_article.aid
                        );
                        skip_update = true;
                        ret = -1;
                    } else if still_off && !old_root_kept {
                        tracing::error!(
                            "phpbb_loader: reroot topic new_root={} left article={} tid={} (want {})",
                            new_root_aid,
                            new_article.aid,
                            board.articles[idx].tid,
                            new_article.tid
                        );
                        skip_update = true;
                        ret = -1;
                    } else {
                        tracing::info!(
                            "phpBB topic reroot: new_root={} (article={})",
                            new_root_aid,
                            new_article.aid
                        );
                    }
                } else if rec.action == "promote" {
                    let new_root_aid = if new_article.tid == 0 {
                        new_article.aid
                    } else {
                        new_article.tid
                    };
                    let pos = section_pos(board, dest_sid).unwrap();
                    let (sections, articles) = (&mut board.sections, &mut board.articles);
                    let pr =
                        section::promote_topic_root(&mut sections[pos], articles, new_root_aid);
                    let still_off = board.articles[idx].tid != new_article.tid;
                    if pr < 0 || still_off {
                        tracing::error!(
                            "phpbb_loader: promote topic root={} (article={}) failed",
                            new_root_aid,
                            new_article.aid
                        );
                        skip_update = true;
                        ret = -1;
                    } else {
                        section_moved = true;
                        tracing::info!(
                            "phpBB topic promote: root={} (article={})",
                            new_root_aid,
                            new_article.aid
                        );
                    }
                } else {
                    let mv =
                        move_article(board, dest_sid, dest_sid, new_article.aid, new_article.tid);
                    if mv < 0 {
                        tracing::error!(
                            "phpbb_loader: reparent article aid={} tid={} -> {} failed",
                            new_article.aid,
                            board.articles[idx].tid,
                            new_article.tid
                        );
                        skip_update = true;
                        ret = -1;
                    } else {
                        section_moved = true;
                        tracing::info!(
                            "phpBB article reparent: aid={} root={}",
                            new_article.aid,
                            new_article.tid
                        );
                    }
                }
            }
        }
    }

    if skip_update {
        // Keep the cursor moving; a reply moved independently needs topic re-rooting.
    } else if p_existing.is_none() {
        // — append leg —
        let appended = board.append_article(&new_article);
        match appended {
            Ok(idx) => {
                let sec_pos = section_pos(board, dest_sid).unwrap();
                let (sections, articles) = (&board.sections, &board.articles);
                let stored = &articles[idx];
                let generated = cache::generate_all(
                    env.cache_dir,
                    env.bbs_name,
                    env.bbs_server,
                    stored,
                    &sections[sec_pos],
                    content_lml.as_bytes(),
                    &sub_ip,
                );
                if generated.is_err() {
                    tracing::error!(
                        "phpbb_loader: cache generate aid={} cid={} failed",
                        stored.aid,
                        stored.cid
                    );
                    ret = -1;
                }
                if stored.attachment_count > 0 && sync_attachment_meta(env, stored, rec).is_err() {
                    tracing::error!("phpbb_loader: update attachments aid={} failed", stored.aid);
                    ret = -1;
                }
                if ctx.global_locked
                    && rec.visible != 0
                    && rec.article_id < rec.parent_post_id
                    && new_article.tid == 0
                {
                    ctx.pending.push(PendingReparent {
                        sid: dest_sid,
                        aid: new_article.aid,
                        dest_tid: rec.parent_post_id as i32,
                        visible: rec.visible != 0,
                    });
                }
                ctx.appended += 1;
            }
            Err(_) => {
                tracing::error!("phpbb_loader: append aid={} failed", new_article.aid);
                ret = -1;
            }
        }
    } else if let Some(idx) = p_existing {
        // — update leg —
        let visible = new_article.visible;
        let existing = &board.articles[idx];
        let ontop_value_changed = existing.ontop != new_article.ontop;
        let ontop_changed = existing.ontop != new_article.ontop;
        let content_changed = is_move
            || section_moved
            || existing.cid != new_article.cid
            || existing.title.is_empty()
            || existing.title != new_article.title
            || existing.visible != new_article.visible
            || existing.lock != new_article.lock
            || ontop_value_changed;
        let attachments_changed = attachments_differ(env, existing, &new_article, rec);
        if content_changed || attachments_changed {
            if content_changed {
                let existing = &mut board.articles[idx];
                existing.cid = new_article.cid;
                existing.username = new_article.username.clone();
                existing.nickname = new_article.nickname.clone();
                existing.title = new_article.title.clone();
                existing.sub_dt = new_article.sub_dt;
                existing.uid = new_article.uid;
                existing.lock = new_article.lock;
                existing.ontop = new_article.ontop;
                if ontop_changed && board.update_article_ontop(dest_sid, idx).is_err() {
                    tracing::error!("phpbb_loader: update ontop aid={} failed", new_article.aid);
                    ret = -1;
                }

                let sec_pos = section_pos(board, dest_sid).unwrap();
                let (sections, articles) = (&board.sections, &board.articles);
                if cache::generate_all(
                    env.cache_dir,
                    env.bbs_name,
                    env.bbs_server,
                    &articles[idx],
                    &sections[sec_pos],
                    content_lml.as_bytes(),
                    &sub_ip,
                )
                .is_err()
                {
                    tracing::error!(
                        "phpbb_loader: cache regenerate aid={} cid={} failed",
                        new_article.aid,
                        new_article.cid
                    );
                    ret = -1;
                }
                let aid = board.articles[idx].aid;
                let vis = board.articles[idx].visible;
                if vis != visible {
                    if board.set_article_visible(dest_sid, aid, visible).is_err() {
                        tracing::error!("phpbb_loader: set visible aid={aid} failed");
                        ret = -1;
                    }
                    let _ = board.calculate_page(dest_sid, aid);
                }
            }
            board.articles[idx].attachment_count = new_article.attachment_count;
            if attachments_changed {
                let stored = board.articles[idx].clone();
                if sync_attachment_meta(env, &stored, rec).is_err() {
                    tracing::error!("phpbb_loader: update attachments aid={} failed", stored.aid);
                    ret = -1;
                }
            }
            ctx.updated += 1;
        }
    }
    ret
}

/// `phpbb_apply_change` (`backend_phpbb_loader.c:805-853`): a change record only ever hides its article.
fn apply_change(ctx: &mut ApplyCtx, board: &mut Board, rec: &BackendArticle) -> i32 {
    if rec.article_id <= 0 {
        return 0;
    }
    // Fallback for change records without a current post row; topic events are
    // expanded into per-post article records by the worker.
    if !rec.entity.is_empty() && rec.entity != "post" {
        return 0;
    }
    let Some(idx) = aid_index(&board.articles, rec.article_id as i32) else {
        return 0;
    };
    let sid = board.articles[idx].sid;
    let visible = board.articles[idx].visible;
    let aid = board.articles[idx].aid;
    if section_pos(board, sid).is_none() {
        return 0;
    }
    if rec.action == "delete" && visible {
        let _ = board.set_article_visible(sid, aid, false);
        let _ = board.calculate_page(sid, aid);
        ctx.removed += 1;
    }
    0
}

/// `phpbb_article_cb` (`backend_phpbb_loader.c:855-866`).
fn apply_record(
    ctx: &mut ApplyCtx,
    board: &mut Board,
    env: &CacheEnv<'_>,
    rec: &BackendArticle,
) -> i32 {
    match rec.record_type.as_str() {
        "change" => apply_change(ctx, board, rec),
        "article" => apply_article(ctx, board, env, rec),
        _ => 0,
    }
}

/// `phpbb_drain_pending_reparent` (`backend_phpbb_loader.c:868-905`): C pushes onto a list head and walks it,
/// so records drain in reverse append order.
fn drain_pending_reparent(ctx: &mut ApplyCtx, board: &mut Board) -> i32 {
    let mut ret = 0;
    while let Some(p) = ctx.pending.pop() {
        if section_pos(board, p.sid).is_none() {
            tracing::error!(
                "phpbb_loader: pending reparent aid={} unknown sid={}",
                p.aid,
                p.sid
            );
            ret = -1;
            continue;
        }
        let mv = move_article(board, p.sid, p.sid, p.aid, p.dest_tid);
        if mv < 0 {
            tracing::error!(
                "phpbb_loader: pending reparent aid={} -> root={} failed",
                p.aid,
                p.dest_tid
            );
            ret = -1;
        } else if p.visible && board.set_article_visible(p.sid, p.aid, true).is_err() {
            tracing::error!(
                "phpbb_loader: pending reparent set visible aid={} failed",
                p.aid
            );
            ret = -1;
        } else {
            tracing::info!(
                "phpBB pending reparent: aid={} root={} visible={}",
                p.aid,
                p.dest_tid,
                i32::from(p.visible)
            );
            let _ = board.calculate_page(p.sid, p.aid);
        }
    }
    ret
}

/// `(batch_limit > 0) ? clamp : BBS_phpbb_batch_limit` (`backend_phpbb_loader.c:923`, `979`).
fn clamped_limit(batch_limit: i64) -> i64 {
    if batch_limit > 0 {
        batch_limit.min(1000)
    } else {
        1000
    }
}

/// `phpbb_loader_initial_snapshot` (`backend_phpbb_loader.c:907-972`): the whole board, projected under the
/// global lock, ending with the watermark set to the *baseline* — so the poll pass re-
/// reads whatever changed during the snapshot.
pub async fn initial_snapshot(
    loader: &mut PhpbbLoader,
    client: &PhpbbClient,
    state: &crate::state::AppState,
    env: &CacheEnv<'_>,
    batch_limit: i64,
) -> Result<(), String> {
    let baseline = match client.cursor().await {
        Ok(cursor) => cursor,
        Err(err) => {
            tracing::error!("phpbb_loader: read change cursor failed: {err}");
            "0".to_string()
        }
    };
    let limit = clamped_limit(batch_limit);

    let mut ctx = ApplyCtx {
        global_locked: true,
        ..ApplyCtx::default()
    };
    let mut cursor = "0".to_string();
    let mut total = 0i64;
    let mut loops = 0;
    loop {
        let mut batch: Vec<BackendArticle> = Vec::new();
        let (next_cursor, has_more) = match client.snapshot(&cursor, limit, &mut batch).await {
            Ok(ok) => ok,
            Err(err) => {
                tracing::error!(
                    "phpbb_loader: snapshot(cursor={cursor}, limit={limit}) error: {err}"
                );
                return Err(err);
            }
        };
        let count = batch.len() as i64;
        {
            // C holds the pool's global lock across the whole snapshot; the port locks the
            // board only for one batch's synchronous apply, which is what the leafok drain does
            // between its queries too, and the boot pass runs before any listener exists.
            let mut board = state.board_mut();
            for rec in &batch {
                let ret = apply_record(&mut ctx, &mut board, env, rec);
                if ret < 0 {
                    // C's line callback aborting the stream is exactly the error the
                    // snapshot call would have returned (`backend_phpbb_client.c:1077`).
                    let err = "callback_aborted: record callback aborted".to_string();
                    tracing::error!(
                        "phpbb_loader: snapshot(cursor={cursor}, limit={limit}) error: {err}"
                    );
                    return Err(err);
                }
            }
        }
        total += count;
        cursor = next_cursor;
        loops += 1;
        if !(has_more != 0 && count > 0 && loops < 100000) {
            break;
        }
    }

    if !ctx.pending.is_empty() {
        let mut board = state.board_mut();
        let _ = drain_pending_reparent(&mut ctx, &mut board);
    }

    loader.changes_cursor = baseline;
    tracing::info!(
        "phpBB initial snapshot loaded {total} article(s), appended={}, changes cursor={}",
        ctx.appended,
        loader.changes_cursor
    );
    Ok(())
}

/// `phpbb_loader_poll_changes` (`backend_phpbb_loader.c:974-1014`): one bounded catch-up pass over the change
/// log; the watermark advances even through a partial drain.
pub async fn poll_changes(
    loader: &mut PhpbbLoader,
    client: &PhpbbClient,
    state: &crate::state::AppState,
    env: &CacheEnv<'_>,
    batch_limit: i64,
) -> Result<(), String> {
    let limit = clamped_limit(batch_limit);
    let mut ctx = ApplyCtx::default();
    let mut cursor = loader.changes_cursor.clone();
    let mut loops = 0;
    loop {
        let mut batch: Vec<BackendArticle> = Vec::new();
        let (next_cursor, has_more) = match client.changes(&cursor, limit, &mut batch).await {
            Ok(ok) => ok,
            Err(err) => {
                tracing::error!(
                    "phpbb_loader: changes(cursor={cursor}, limit={limit}) error: {err}"
                );
                return Err(err);
            }
        };
        let count = batch.len() as i64;
        {
            let mut board = state.board_mut();
            for rec in &batch {
                let ret = apply_record(&mut ctx, &mut board, env, rec);
                if ret < 0 {
                    let err = "callback_aborted: record callback aborted".to_string();
                    tracing::error!(
                        "phpbb_loader: changes(cursor={cursor}, limit={limit}) error: {err}"
                    );
                    return Err(err);
                }
            }
        }
        if count > 0 {
            tracing::info!(
                "phpBB changes: {count} record(s), appended={}, updated={}, removed={}, next={next_cursor}",
                ctx.appended,
                ctx.updated,
                ctx.removed
            );
        }
        cursor = next_cursor;
        loops += 1;
        if !(has_more != 0 && count > 0 && loops < 1000) {
            break;
        }
    }
    loader.changes_cursor = cursor;
    Ok(())
}

#[cfg(test)]
#[path = "../../tests/test_phpbb_loader.rs"]
mod tests;
