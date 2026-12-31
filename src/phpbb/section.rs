/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2026-2027 Ling YE <leaflet@leafok.com> */
//! Topic topology surgery for the phpBB loader.
//!
//! Mirrors `utils/phpbb/backend_phpbb_section.c`. The C originals reach through
//! `ARTICLE *` pointers into shared memory; here a topic is the circular `topic_next` /
//! `topic_prior` ring through [`Board::articles`](crate::board::Board), so every
//! function takes the arena plus the owning [`Section`] explicitly, the way
//! [`crate::board`] already does.

use crate::board::{Article, Artp, Section};
use crate::paths::ARTICLE_LIMIT_PER_SECTION;

/// `article_block_find_by_aid` over the arena owned by the loader (the port's copy of
/// [`crate::board::Board::article_index`] for the split borrows these functions need).
pub(crate) fn aid_index(articles: &[Article], aid: i32) -> Option<Artp> {
    if aid <= 0 {
        return None;
    }
    let at = articles.partition_point(|a| a.aid < aid);
    (articles.get(at).is_some_and(|a| a.aid == aid)).then_some(at)
}

/// Outcome of `backend_phpbb_find_promotable_root` (`backend_phpbb_section.c:17-78`).
enum Promotable {
    /// `return 0`: a reply that can take over its own topic, with both ends in hand.
    Ready { new_root: Artp, old_root: Artp },
    /// `return 1`: the aid already roots its topic, so there is nothing to do.
    AlreadyRoot,
    /// `return -1`/`-2`: a NULL section, a missing article, or a topic the reply is not in.
    Failed,
}

/// `backend_phpbb_find_promotable_root` (`backend_phpbb_section.c:17-78`): the reply
/// `new_root_aid` must exist, belong to this section, and sit in a ring whose root is
/// loaded. The C walk `do { … } while (p_article != p_old_root)` starts at the root and
/// stops when the ring closes, which is what finds membership.
fn find_promotable_root(articles: &[Article], section: &Section, new_root_aid: i32) -> Promotable {
    let Some(p_new_root) = aid_index(articles, new_root_aid) else {
        tracing::error!(
            "backend_phpbb_find_promotable_root(aid = {new_root_aid}) error: article not found"
        );
        return Promotable::Failed;
    };
    if section.sid as i32 != articles[p_new_root].sid as i32 {
        tracing::error!(
            "backend_phpbb_find_promotable_root() error: section sid {} != article sid {}",
            section.sid,
            articles[p_new_root].sid
        );
        return Promotable::Failed;
    }
    if articles[p_new_root].tid == 0 {
        return Promotable::AlreadyRoot;
    }
    let old_root_aid = articles[p_new_root].tid;
    let Some(p_old_root) = aid_index(articles, old_root_aid) else {
        tracing::error!(
            "backend_phpbb_find_promotable_root(aid = {new_root_aid}) error: old root {old_root_aid} not found or not root"
        );
        return Promotable::Failed;
    };
    if articles[p_old_root].tid != 0 {
        tracing::error!(
            "backend_phpbb_find_promotable_root(aid = {new_root_aid}) error: old root {old_root_aid} not found or not root"
        );
        return Promotable::Failed;
    }
    // The reply must be reachable from the root by walking the ring.
    let mut iter = p_old_root;
    loop {
        if iter == p_new_root {
            return Promotable::Ready {
                new_root: p_new_root,
                old_root: p_old_root,
            };
        }
        iter = articles[iter].topic_next;
        if iter == p_old_root {
            break;
        }
    }
    tracing::error!(
        "backend_phpbb_find_promotable_root(aid = {new_root_aid}) error: article not in topic of root {old_root_aid}"
    );
    Promotable::Failed
}

/// `backend_phpbb_promote_root_in_place` (`backend_phpbb_section.c:80-102`): the ring keeps its order, the new
/// head gets `tid == 0` and every other member is rebound to its aid; the visible-topic
/// bookkeeping follows the two roots' visibility differing.
fn promote_root_in_place(
    section: &mut Section,
    articles: &mut [Article],
    new_root: Artp,
    old_root: Artp,
) {
    if articles[old_root].visible != articles[new_root].visible {
        if articles[new_root].visible {
            section.visible_topic_count += 1;
        } else {
            section.visible_topic_count -= 1;
        }
    }
    let new_aid = articles[new_root].aid;
    let mut article = new_root;
    loop {
        articles[article].tid = if article == new_root { 0 } else { new_aid };
        article = articles[article].topic_next;
        if article == new_root {
            break;
        }
    }
}

/// `backend_phpbb_detach_topic_node_as_root` (`backend_phpbb_section.c:104-123`): cut the node out of its ring
/// and re-make it a one-node root of its own topic.
fn detach_node_as_root(section: &mut Section, articles: &mut [Article], art: Artp) {
    let prior = articles[art].topic_prior;
    let next = articles[art].topic_next;
    articles[prior].topic_next = next;
    articles[next].topic_prior = prior;

    articles[art].topic_prior = art;
    articles[art].topic_next = art;
    articles[art].tid = 0;

    section.topic_count += 1;
    if articles[art].visible {
        section.visible_topic_count += 1;
    }
}

/// `backend_phpbb_reroot_topic` (`backend_phpbb_section.c:125-140`): hand the topic to one of its replies and
/// leave the old root as a standalone one-node topic — the shape of a phpBB
/// "delete first post, promote a reply" event.
pub fn reroot_topic(section: &mut Section, articles: &mut [Article], new_root_aid: i32) -> i32 {
    match find_promotable_root(articles, section, new_root_aid) {
        Promotable::Ready { new_root, old_root } => {
            promote_root_in_place(section, articles, new_root, old_root);
            detach_node_as_root(section, articles, old_root);
            0
        }
        Promotable::AlreadyRoot => 0,
        Promotable::Failed => -2,
    }
}

/// `backend_phpbb_promote_topic_root` (`backend_phpbb_section.c:145-159`): promote a reply without splitting
/// the topic circle — every member stays in one ring, rooted at the new head.
pub fn promote_topic_root(
    section: &mut Section,
    articles: &mut [Article],
    new_root_aid: i32,
) -> i32 {
    match find_promotable_root(articles, section, new_root_aid) {
        Promotable::Ready { new_root, old_root } => {
            promote_root_in_place(section, articles, new_root, old_root);
            0
        }
        Promotable::AlreadyRoot => 0,
        Promotable::Failed => -2,
    }
}

/// `backend_phpbb_merge_topics` (`backend_phpbb_section.c:163-228`): splice one topic ring in front of the
/// destination root and rebind every source member to it, so the source root becomes a
/// reply.
pub fn merge_topics(
    section: &mut Section,
    articles: &mut [Article],
    dest_root_aid: i32,
    src_root_aid: i32,
) -> i32 {
    if dest_root_aid == src_root_aid {
        return 0;
    }
    let (Some(p_dest_root), Some(p_src_root)) = (
        aid_index(articles, dest_root_aid),
        aid_index(articles, src_root_aid),
    ) else {
        tracing::error!(
            "backend_phpbb_merge_topics({dest_root_aid}, {src_root_aid}) error: article not found"
        );
        return -2;
    };
    if articles[p_dest_root].sid as i32 != section.sid as i32
        || articles[p_src_root].sid as i32 != section.sid as i32
    {
        tracing::error!(
            "backend_phpbb_merge_topics({dest_root_aid}, {src_root_aid}) error: section sid mismatch"
        );
        return -2;
    }
    if articles[p_dest_root].tid != 0 || articles[p_src_root].tid != 0 {
        tracing::error!(
            "backend_phpbb_merge_topics({dest_root_aid}, {src_root_aid}) error: both articles must be topic roots"
        );
        return -2;
    }

    // Splice the source circle before the destination root:
    //   dest circle -> src root -> ... -> src tail -> dest root
    let p_dest_tail = articles[p_dest_root].topic_prior;
    let p_src_tail = articles[p_src_root].topic_prior;
    articles[p_dest_tail].topic_next = p_src_root;
    articles[p_src_root].topic_prior = p_dest_tail;
    articles[p_src_tail].topic_next = p_dest_root;
    articles[p_dest_root].topic_prior = p_src_tail;

    // Rebind every source member to the destination root.
    let mut article = p_src_root;
    loop {
        articles[article].tid = dest_root_aid;
        article = articles[article].topic_next;
        if article == p_src_root {
            break;
        }
    }

    articles[p_dest_root].tid = 0;
    section.topic_count -= 1;
    if articles[p_src_root].visible {
        section.visible_topic_count -= 1;
    }
    0
}

/// `backend_phpbb_move_article` (`backend_phpbb_section.c:230-327`): re-parent one article. A reply is first
/// detached into its own one-node topic, an actual section change runs through
/// [`crate::board::Board::move_topic`], and a non-zero `dest_tid` merges the standalone
/// root into the destination circle — the same order as C, each step re-borrowing the
/// Board fields it needs.
pub fn move_article(
    board: &mut crate::board::Board,
    src_sid: i16,
    dest_sid: i16,
    aid: i32,
    dest_tid: i32,
) -> i32 {
    let Some(p_article) = aid_index(&board.articles, aid) else {
        tracing::error!("backend_phpbb_move_article(aid = {aid}) error: article not found");
        return -2;
    };
    if board.articles[p_article].sid != src_sid {
        tracing::error!(
            "backend_phpbb_move_article() error: src section sid {src_sid} != article {aid} sid {}",
            board.articles[p_article].sid
        );
        return -2;
    }
    if dest_tid == aid {
        tracing::error!(
            "backend_phpbb_move_article(aid = {aid}) error: cannot attach article to itself"
        );
        return -2;
    }

    let same_section = src_sid == dest_sid;
    let was_root = board.articles[p_article].tid == 0;
    let will_be_root = dest_tid == 0;

    if !will_be_root {
        let ok = match aid_index(&board.articles, dest_tid) {
            Some(p_dest_root) => {
                board.articles[p_dest_root].tid == 0 && board.articles[p_dest_root].sid == dest_sid
            }
            None => false,
        };
        if !ok {
            tracing::error!(
                "backend_phpbb_move_article(aid = {aid}) error: destination root {dest_tid} invalid"
            );
            return -2;
        }
    }

    if same_section && board.articles[p_article].tid == dest_tid {
        return 0; // Already in the requested topic
    }
    if was_root && will_be_root && same_section {
        return 0; // Already a standalone root in the same section
    }
    let ring_is_single = board.articles[p_article].topic_next == p_article;
    if was_root && !ring_is_single {
        tracing::error!(
            "backend_phpbb_move_article(aid = {aid}) error: root still has replies in topic"
        );
        return -2;
    }
    if !was_root && ring_is_single {
        tracing::error!("backend_phpbb_move_article(aid = {aid}) error: reply has no topic circle");
        return -2;
    }

    if position_of(board, src_sid).is_none() || position_of(board, dest_sid).is_none() {
        let missing = if position_of(board, src_sid).is_none() {
            src_sid
        } else {
            dest_sid
        };
        tracing::error!(
            "backend_phpbb_move_article(aid = {aid}) error: section sid {missing} not found"
        );
        return -2;
    }

    if !was_root {
        // Detach from the old topic circle, counted against the source section.
        let src = position_of(board, src_sid).unwrap();
        let (sections, articles) = (&mut board.sections, &mut board.articles);
        detach_node_as_root(&mut sections[src], articles, p_article);
    }
    if !same_section {
        if board.move_topic(src_sid, dest_sid, aid).is_err() {
            tracing::error!(
                "backend_phpbb_move_article(aid = {aid}) error: move between sections failed"
            );
            return -2;
        }
    }
    if !will_be_root {
        // `move_topic` may have re-appended the run, so re-derive the destination slot.
        let dest = position_of(board, dest_sid).unwrap();
        let (sections, articles) = (&mut board.sections, &mut board.articles);
        let ret = merge_topics(&mut sections[dest], articles, dest_tid, aid);
        if ret < 0 {
            tracing::error!(
                "backend_phpbb_move_article(aid = {aid}) error: attach to root {dest_tid} failed"
            );
            return ret;
        }
    }
    0
}

fn position_of(board: &crate::board::Board, sid: i16) -> Option<usize> {
    board.sections.iter().position(|s| s.sid == sid)
}

/// `backend_phpbb_locate_article_aid` (`backend_phpbb_section.c:329-418`): the neighbour walker for reading a
/// topic in phpBB's arbitrary post order. A step of a whole board's worth jumps between
/// topic roots; otherwise each step picks the nearest visible ring member in the
/// requested direction.
pub fn locate_article_aid(
    articles: &[Article],
    section: &Section,
    cur_aid: i32,
    direction: i32,
    step: i32,
) -> i32 {
    if direction != 1 && direction != -1 {
        return 0;
    }
    let Some(p_article_cur) = aid_index(articles, cur_aid) else {
        return 0;
    };

    if step >= ARTICLE_LIMIT_PER_SECTION {
        // tid == 0 identifies the topic root and therefore the topic boundary.
        let mut root = p_article_cur;
        let mut visited = 0;
        while articles[root].tid != 0 && visited < section.article_count {
            root = articles[root].topic_next;
            visited += 1;
        }
        if articles[root].tid != 0 {
            tracing::error!(
                "backend_phpbb_locate_article_aid(aid = {cur_aid}) error: topic root not found"
            );
            return 0;
        }
        if direction == -1 {
            return if articles[root].visible {
                articles[root].aid
            } else {
                0
            };
        }
        let mut iter = articles[root].topic_prior;
        let mut visited = 0;
        while iter != root && !articles[iter].visible && visited < section.article_count {
            iter = articles[iter].topic_prior;
            visited += 1;
        }
        return if iter != root && articles[iter].visible {
            articles[iter].aid
        } else {
            0
        };
    }

    // The topic circle is not guaranteed to follow AID order, so each pass
    // picks the nearest visible member in the requested direction.
    let mut step_aid = articles[p_article_cur].aid;
    let mut aid = 0;
    let mut step = step;
    while step > 0 {
        let mut next_aid = 0;
        let mut iter = articles[p_article_cur].topic_next;
        let mut visited = 0;
        while iter != p_article_cur && visited < section.article_count {
            let visible = articles[iter].visible;
            let nearer = if direction == 1 {
                articles[iter].aid > step_aid && (next_aid == 0 || articles[iter].aid < next_aid)
            } else {
                articles[iter].aid < step_aid && (next_aid == 0 || articles[iter].aid > next_aid)
            };
            if visible && nearer {
                next_aid = articles[iter].aid;
            }
            iter = articles[iter].topic_next;
            visited += 1;
        }
        if next_aid == 0 {
            break;
        }
        aid = next_aid;
        step_aid = next_aid;
        step -= 1;
    }
    aid
}
