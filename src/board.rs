/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The board in memory: `src/section_list.c`.
//!
//! The C daemon keeps three shared-memory regions for this — an append-only arena of
//! [`Article`]s carved into 1000-slot blocks, an array of 200 [`Section`]s and a pair of
//! semaphores per section. Here they are one value behind a single `RwLock` (see
//! [`crate::state`]): the port is one process, so the per-section reader/writer locks and
//! their 15-second deadlock guard have no work left to do. What is kept is what the locks
//! protected, namely the list invariants:
//!
//! * [`Board::articles`] only ever grows, and `aid`s are strictly ascending in it. That is
//!   what turns `article_block_find_by_aid`'s two-level binary search into
//!   [`Board::article_index`] and — more importantly — makes an index into the vector a
//!   stable replacement for the C `ARTICLE *` ([`Artp`]).
//! * Each section's articles form a circular doubly-linked list ordered by ascending `aid`,
//!   so `head` is the oldest and `tail` the newest article of the board.
//! * A topic is a second circular list through the same articles, threaded from its head
//!   (`tid == 0`) so that walking `topic_next` returns to the head.

use std::collections::HashMap;

use crate::paths::{
    ARTICLE_LIMIT_PER_PAGE, ARTICLE_LIMIT_PER_SECTION, ARTICLE_TITLE_MAX_LEN, MASTER_LIST_BYTES,
    MAX_CLASS, MAX_SECTION, NICKNAME_MAX_LEN, ONTOP_ARTICLE_LIMIT, PAGE_INDEX_CAPACITY,
    SECTION_CLASS_NAME_MAX_LEN, SECTION_CLASS_TITLE_MAX_LEN, SECTION_NAME_MAX_LEN,
    SECTION_TITLE_MAX_LEN, USERNAME_MAX_LEN,
};
use crate::roster::{Roster, UserStatMap};

/// The C `ARTICLE *`: a position in [`Board::articles`].
pub type Artp = usize;

/// `CALCULATE_PAGE_THRESHOLD`: how many articles [`Board::move_topic`] relocates before it
/// re-indexes the destination pages.
const CALCULATE_PAGE_THRESHOLD: i32 = 100;

/// The negative return codes of the `section_list_*` functions. The C callers log and move
/// on, so the port keeps them coarse and lets [`std::fmt::Debug`] describe them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardError {
    /// `section sid %d != article sid %d`.
    SidMismatch,
    /// `article_count reach limit in section %d` (`ARTICLE_LIMIT_PER_SECTION`).
    SectionFull,
    /// `aid <= last_aid`: the arena only accepts a newer article.
    AidNotAscending,
    /// No such `aid` / `sid`.
    NotFound,
    /// `article is not head of topic`, which is what a move works on.
    NotTopicHead,
    /// `section_class_set` refused a class because the table holds
    /// [`crate::paths::MAX_CLASS`] of them (`section_list.c:1953-1957`).
    ClassTableFull,
}

/// `SECTION_CLASS` (`include/section_list.h:58-65`): one row of the section class table the
/// loader keeps in the pool so the native board views can print a section's category.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SectionClass {
    pub cid: i32,
    pub sort_order: i32,
    pub name: String,
    pub title: String,
}

/// `SECTION_CLASS_UPDATE_INFO` / `SECTION_CLASS_UPDATE_ORDER` (`include/section_list.h:155-159`).
pub const CLASS_UPDATE_INFO: i32 = 1 << 0;
pub const CLASS_UPDATE_ORDER: i32 = 1 << 1;

/// `ARTICLE` (`include/section_list.h:34-56`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Article {
    pub aid: i32,
    pub tid: i32,
    pub sid: i16,
    pub cid: i32,
    pub uid: i32,
    /// `attachment_count` (`include/section_list.h:41`): how many live files the post carries,
    /// maintained by the op-log letters `'C'`/`'M'` and drawn as the `@` marker.
    pub attachment_count: i32,
    /// `p_prior` / `p_next`: the section list.
    pub prior: Artp,
    pub next: Artp,
    /// `p_topic_prior` / `p_topic_next`: the same topic.
    pub topic_prior: Artp,
    pub topic_next: Artp,
    pub visible: bool,
    pub excerption: bool,
    pub ontop: bool,
    pub lock: bool,
    pub transship: bool,
    pub username: String,
    pub nickname: String,
    pub title: String,
    pub sub_dt: i64,
}

impl Default for Article {
    /// What the loader starts from (`backend_leafok_loader.c:527` memsets the whole struct).
    /// The four links are placeholders: [`Section::append_article`] overwrites all of them
    /// before the article can be reached, so an unlinked article's links are never read.
    fn default() -> Self {
        Self {
            aid: 0,
            tid: 0,
            sid: 0,
            cid: 0,
            uid: 0,
            attachment_count: 0,
            prior: 0,
            next: 0,
            topic_prior: 0,
            topic_next: 0,
            visible: false,
            excerption: false,
            ontop: false,
            lock: false,
            transship: false,
            username: String::new(),
            nickname: String::new(),
            title: String::new(),
            sub_dt: 0,
        }
    }
}

impl Article {
    /// The `tid == 0` test that the C code spells out everywhere: a topic is identified by
    /// its head article, and the head is its own topic.
    pub fn is_topic_head(&self) -> bool {
        self.tid == 0
    }

    /// `strncpy` into the pool's `username` / `nickname` / `title` buffers
    /// (`backend_leafok_loader.c:543-548`), which is where the 12 / 40 / 160-byte limits bite.
    /// The C original feeds `strncpy` whatever the server returned, so a `NULL` column would
    /// crash it; the port reads an absent value as empty.
    pub fn set_labels(
        &mut self,
        username: Option<&str>,
        nickname: Option<&str>,
        title: Option<&str>,
    ) {
        self.username = trunc_bytes(username.unwrap_or(""), USERNAME_MAX_LEN);
        self.nickname = trunc_bytes(nickname.unwrap_or(""), NICKNAME_MAX_LEN);
        self.title = trunc_bytes(title.unwrap_or(""), ARTICLE_TITLE_MAX_LEN);
    }
}

/// `strncpy(dst, src, sizeof(dst) - 1)` into one of the pool's fixed buffers. The budget is
/// in bytes; a UTF-8 sequence that does not fit whole is dropped instead of split, which
/// only ever differs from the C original for a name longer than the buffer.
pub fn trunc_bytes(value: &str, cap: usize) -> String {
    if value.len() <= cap {
        return value.to_owned();
    }
    let mut end = cap;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_owned()
}

/// `SECTION_LIST` (`include/section_list.h:67-93`).
#[derive(Debug, Clone)]
pub struct Section {
    pub sid: i16,
    pub class_id: i32,
    /// `section_config.sort_order`: the position within its class in the native board views.
    pub section_sort_order: i32,
    pub enable: bool,
    pub sname: String,
    pub stitle: String,
    pub master_list: String,
    pub read_user_level: i32,
    pub write_user_level: i32,
    pub article_count: i32,
    pub topic_count: i32,
    pub visible_article_count: i32,
    pub visible_topic_count: i32,
    /// `p_article_head` / `p_article_tail`: oldest and newest article of the board.
    pub head: Option<Artp>,
    pub tail: Option<Artp>,
    /// `p_page_first_article`, the first article of every page of visible articles. Its
    /// length is the C `page_count`.
    pub page_first: Vec<Artp>,
    pub last_page_visible_article_count: i32,
    /// `p_ontop_articles`, ascending by `aid`.
    pub ontop: Vec<Artp>,
    /// `MENU_SET ex_menu_set` (`section_list.h:89`): the board's digest menu, the parsed
    /// `var/gen_ex/<sid>` that `backend_leafok_loader.c:413-430` swaps in. C re-attached its shared
    /// memory per reader (`section_list_display.c:3649-3658`); the port shares the parsed tree
    /// behind an `Arc`. `None` with a non-zero [`Section::ex_menu_tm`] is a failed `load_menu`.
    pub ex_menu_set: Option<std::sync::Arc<crate::menu::MenuSet>>,
    pub ex_menu_tm: i64,
    /// `ex_article_count` (`section_list.h:91`, v1.16): how many visible digest articles the
    /// board holds, shown in the native excerption lists.
    pub ex_article_count: i32,
}

impl Section {
    /// `section_list_create` (`:673`). `class_id`, `enable` and the two levels are not
    /// arguments there — the loader assigns them from its own queries afterwards.
    pub fn new(sid: i16, sname: &str, stitle: &str, master_list: &str) -> Self {
        Self {
            sid,
            class_id: 0,
            section_sort_order: 0,
            enable: true,
            sname: trunc_bytes(sname, SECTION_NAME_MAX_LEN),
            stitle: trunc_bytes(stitle, SECTION_TITLE_MAX_LEN),
            master_list: trunc_bytes(master_list, MASTER_LIST_BYTES),
            read_user_level: 0,
            write_user_level: 0,
            article_count: 0,
            topic_count: 0,
            visible_article_count: 0,
            visible_topic_count: 0,
            head: None,
            tail: None,
            page_first: Vec::new(),
            last_page_visible_article_count: 0,
            ontop: Vec::new(),
            ex_menu_set: None,
            ex_menu_tm: 0,
            ex_article_count: 0,
        }
    }

    /// `p_section->page_count`.
    pub fn page_count(&self) -> i32 {
        self.page_first.len() as i32
    }

    /// `p_section->ontop_article_count`.
    pub fn ontop_article_count(&self) -> i32 {
        self.ontop.len() as i32
    }

    /// `section_list_update` (`:727`): the config fields may change under a loaded board,
    /// and only `sname` feeds a lookup index (the `by_sid` dictionary is not re-set).
    pub fn update(&mut self, sname: &str, stitle: &str, master_list: &str) {
        self.sname = trunc_bytes(sname, SECTION_NAME_MAX_LEN);
        self.stitle = trunc_bytes(stitle, SECTION_TITLE_MAX_LEN);
        self.master_list = trunc_bytes(master_list, MASTER_LIST_BYTES);
    }

    /// `section_list_reset_articles` (`:775`).
    pub fn reset_articles(&mut self) {
        self.article_count = 0;
        self.topic_count = 0;
        self.visible_article_count = 0;
        self.visible_topic_count = 0;
        self.head = None;
        self.tail = None;
        self.page_first.clear();
        self.last_page_visible_article_count = 0;
        self.ontop.clear();
    }

    /// `section_list_append_article` (`:843`). `articles` is the arena the new article is
    /// copied to the end of.
    pub fn append_article(
        &mut self,
        articles: &mut Vec<Article>,
        src: &Article,
    ) -> Result<Artp, BoardError> {
        if self.sid != src.sid {
            return Err(BoardError::SidMismatch);
        }
        if self.article_count >= ARTICLE_LIMIT_PER_SECTION {
            return Err(BoardError::SectionFull);
        }
        // AID of articles should be strictly ascending.
        if articles.last().is_some_and(|last| src.aid <= last.aid) {
            return Err(BoardError::AidNotAscending);
        }

        let idx = articles.len();
        articles.push(src.clone());
        self.article_count += 1;
        if articles[idx].visible {
            self.visible_article_count += 1;
        }

        // Link the appended article as the tail node of its topic.
        let (topic_head, topic_tail);
        if articles[idx].tid != 0 {
            match arena_index(articles, articles[idx].tid) {
                Some(head) => {
                    topic_head = head;
                    topic_tail = articles[head].topic_prior;
                }
                None => {
                    // Reset tid to 0 to avoid linking to a non-existing topic, invisible so
                    // it stays out of the topic list. `visible_article_count` was already
                    // raised above and — as in the C original, which reaches this branch the
                    // same way — is not corrected.
                    articles[idx].tid = 0;
                    articles[idx].visible = false;
                    self.topic_count += 1;
                    topic_head = idx;
                    topic_tail = idx;
                }
            }
        } else {
            self.topic_count += 1;
            if articles[idx].visible {
                self.visible_topic_count += 1;
            }
            topic_head = idx;
            topic_tail = idx;
        }
        articles[idx].topic_prior = topic_tail;
        articles[idx].topic_next = topic_head;
        articles[topic_head].topic_prior = idx;
        articles[topic_tail].topic_next = idx;

        // Link the appended article as the tail node of the section list.
        if self.head.is_none() {
            self.head = Some(idx);
            self.tail = Some(idx);
        }
        let (head, tail) = (
            self.head.expect("head was just set"),
            self.tail.expect("tail was just set"),
        );
        articles[idx].prior = tail;
        articles[idx].next = head;
        articles[head].prior = idx;
        articles[tail].next = idx;
        self.tail = Some(idx);

        // Update the page index.
        let visible = articles[idx].visible;
        if (visible && self.last_page_visible_article_count == ARTICLE_LIMIT_PER_PAGE)
            || self.page_count() == 0
        {
            // The C original writes past `p_page_first_article[2500]` once a board holds
            // more than 50000 articles; the port stops extending the index instead, which
            // leaves the articles reachable through the list but off the page jumps.
            if (self.page_count() as usize) < PAGE_INDEX_CAPACITY {
                self.page_first.push(idx);
            }
            self.last_page_visible_article_count = 0;
        }
        if visible {
            self.last_page_visible_article_count += 1;
        }

        if articles[idx].ontop {
            self.update_article_ontop(articles, idx)?;
        }

        Ok(idx)
    }

    /// `section_list_set_article_visible` (`946`), returning the C `affected_count`.
    ///
    /// Hiding a topic head cascades to its visible replies; showing one does not bring them
    /// back, and neither direction re-indexes the pages — the caller decides whether to run
    /// [`Section::calculate_page`] (the C loader does not).
    pub fn set_article_visible(
        &mut self,
        articles: &mut Vec<Article>,
        aid: i32,
        visible: bool,
        stats: &mut UserStatMap,
    ) -> Result<i32, BoardError> {
        let idx = arena_index(articles, aid).ok_or(BoardError::NotFound)?;
        if self.sid != articles[idx].sid {
            return Err(BoardError::SidMismatch);
        }
        if articles[idx].visible == visible {
            return Ok(0);
        }

        let mut affected = 0;
        if !visible {
            self.visible_article_count -= 1;
            stats.article_cnt_inc(articles[idx].uid, -1);

            if articles[idx].tid == 0 {
                self.visible_topic_count -= 1;

                // Hide the still-visible replies of the topic.
                let mut reply = articles[idx].topic_next;
                while !articles[reply].is_topic_head() {
                    if articles[reply].tid != aid {
                        // `Inconsistent tid found in reply of topic` — the C original skips
                        // this reply and keeps walking.
                        reply = articles[reply].topic_next;
                        continue;
                    }
                    if articles[reply].visible {
                        articles[reply].visible = false;
                        self.visible_article_count -= 1;
                        affected += 1;
                        stats.article_cnt_inc(articles[reply].uid, -1);
                    }
                    reply = articles[reply].topic_next;
                }
            }
        } else {
            self.visible_article_count += 1;
            if articles[idx].tid == 0 {
                self.visible_topic_count += 1;
            }
            stats.article_cnt_inc(articles[idx].uid, 1);
        }

        articles[idx].visible = visible;
        affected += 1;

        Ok(affected)
    }

    /// The flag assignment C took out of `section_list.c` in `c92c83c`; what is left of it in the
    /// reference is the loader's `E`/`O` write (`backend_leafok_loader.c:1052-1057`), the same test
    /// without the audit trail. 1 if the flag changed, 0 if it was already set.
    pub fn set_article_excerption(
        &mut self,
        articles: &mut [Article],
        aid: i32,
        excerption: bool,
    ) -> Result<i32, BoardError> {
        let idx = arena_index(articles, aid).ok_or(BoardError::NotFound)?;
        if self.sid != articles[idx].sid {
            return Err(BoardError::SidMismatch);
        }
        if articles[idx].excerption == excerption {
            return Ok(0);
        }
        articles[idx].excerption = excerption;
        Ok(1)
    }

    /// `section_list_update_article_ontop` (`1091`): keeps [`Section::ontop`] ascending by
    /// `aid` and at [`ONTOP_ARTICLE_LIMIT`] entries long, evicting the oldest aid when it is
    /// full. Called for the flag the article already carries, which the C op handler assigns
    /// to the arena first.
    pub fn update_article_ontop(
        &mut self,
        articles: &[Article],
        art: Artp,
    ) -> Result<(), BoardError> {
        if self.sid != articles[art].sid {
            return Err(BoardError::SidMismatch);
        }
        let aid = articles[art].aid;

        if articles[art].ontop {
            let mut i = 0;
            while i < self.ontop.len() {
                let other = articles[self.ontop[i]].aid;
                if other == aid {
                    // `1095`: the pool says the article is stuck and the list already holds it.
                    tracing::error!(
                        "Inconsistent state found: article {aid} already ontop in section {}",
                        self.sid
                    );
                    return Ok(());
                } else if other > aid {
                    break;
                }
                i += 1;
            }

            if self.ontop.len() >= ONTOP_ARTICLE_LIMIT {
                if i == 0 {
                    // The new article is older than everything already stuck on the board.
                    return Ok(());
                }
                self.ontop.remove(0);
                self.ontop.insert(i - 1, art);
            } else {
                self.ontop.insert(i, art);
            }
        } else {
            let stuck = self.ontop.iter().position(|&x| articles[x].aid == aid);
            if let Some(i) = stuck {
                self.ontop.remove(i);
            } else {
                // `1138`: the flag is off but the list still holds the aid.
                tracing::error!(
                    "Inconsistent state found: article {aid} not ontop in section {}",
                    self.sid
                );
            }
        }

        Ok(())
    }

    /// The aids of [`Section::ontop`], oldest first.
    pub fn sticky_aids(&self, articles: &[Article]) -> Vec<i32> {
        self.ontop.iter().map(|&a| articles[a].aid).collect()
    }

    /// The aids [`Section::page_first`] indexes.
    pub fn page_aids(&self, articles: &[Article]) -> Vec<i32> {
        self.page_first.iter().map(|&a| articles[a].aid).collect()
    }

    /// `section_list_page_count_with_ontop` (`1151`): the page count the browse screens
    /// show, which folds the sticky articles into the last page.
    pub fn page_count_with_ontop(&self) -> i32 {
        let count = self.page_count() - 1
            + (self.last_page_visible_article_count
                + self.ontop_article_count()
                + ARTICLE_LIMIT_PER_PAGE
                - 1)
                / ARTICLE_LIMIT_PER_PAGE;
        count.max(0)
    }

    /// `section_list_page_article_count_with_ontop` (`1173`).
    pub fn page_article_count_with_ontop(&self, page_id: i32) -> i32 {
        if page_id < self.page_count() - 1 {
            ARTICLE_LIMIT_PER_PAGE
        } else {
            (self.last_page_visible_article_count + self.ontop_article_count()
                - ARTICLE_LIMIT_PER_PAGE * (page_id - self.page_count() + 1))
                .clamp(0, ARTICLE_LIMIT_PER_PAGE)
        }
    }

    /// `section_list_find_article_with_offset` (`1194`).
    ///
    /// [`ArticleAt::article`] is `None` when the board does not hold `aid`, in which case
    /// [`ArticleAt::next`] is where it belongs — the property `move_topic` inserts by.
    pub fn find_article_with_offset(&self, articles: &[Article], aid: i32) -> Option<ArticleAt> {
        let page = match self.find_page(articles, aid) {
            Some(page) => page,
            None => return Some(ArticleAt::default()),
        };
        let mut art = self.page_first[page];
        let mut offset = 0i32;
        // page_first[page]->aid <= aid < page_first[page + 1]->aid
        let right = if page == self.page_first.len().saturating_sub(1) {
            i32::MAX
        } else {
            articles[self.page_first[page + 1]].aid
        };

        while aid > articles[art].aid {
            art = articles[art].next;
            offset += 1;

            if aid == articles[art].aid {
                return Some(ArticleAt {
                    page: page as i32,
                    offset,
                    article: Some(art),
                    next: Some(articles[art].next),
                });
            }

            // Ran past the last article of the page.
            if Some(art) == self.head || articles[art].aid >= right {
                let next = if Some(art) == self.head {
                    self.head
                } else {
                    Some(self.page_first[page + 1])
                };
                return Some(ArticleAt {
                    page: page as i32,
                    offset,
                    article: None,
                    next,
                });
            }
        }

        if aid < articles[art].aid {
            Some(ArticleAt {
                page: page as i32,
                offset,
                article: None,
                next: Some(art),
            })
        } else {
            Some(ArticleAt {
                page: page as i32,
                offset,
                article: Some(art),
                next: Some(articles[art].next),
            })
        }
    }

    /// The page whose first article is the last one not newer than `aid`, which is the
    /// binary search `section_list_find_article_with_offset` opens with. `None` means the
    /// section is empty, where the C function reports page 0, offset 0 and no next article.
    fn find_page(&self, articles: &[Article], aid: i32) -> Option<usize> {
        if self.article_count == 0 || self.page_first.is_empty() {
            return None;
        }
        let mut left = 0usize;
        let mut right = self.page_first.len() - 1;
        while left < right {
            // The page id above the midpoint of the two candidate page ids.
            let mid = left + (right - left + 1) / 2;
            if aid < articles[self.page_first[mid]].aid {
                right = mid - 1;
            } else {
                left = mid;
            }
        }
        Some(left)
    }

    /// `section_list_calculate_page` (`1282`): rebuild the page index from `start_aid`
    /// (or from the head of the section when it is not positive).
    pub fn calculate_page(
        &mut self,
        articles: &[Article],
        start_aid: i32,
    ) -> Result<(), BoardError> {
        let Some(head) = self.head else {
            self.page_first.clear();
            self.last_page_visible_article_count = 0;
            return Ok(());
        };

        let mut art = head;
        let mut page = 0usize;

        if start_aid > 0 {
            let start = arena_index(articles, start_aid).ok_or(BoardError::NotFound)?;
            if self.sid != articles[start].sid {
                return Err(BoardError::SidMismatch);
            }
            let at = self
                .find_article_with_offset(articles, start_aid)
                .ok_or(BoardError::NotFound)?;
            let found = at.article.ok_or(BoardError::NotFound)?;
            page = at.page as usize;
            // An article in the middle of a page restarts the re-index at that page's head,
            // because the pages before it are untouched and stay correct.
            art = if at.offset > 0 {
                self.page_first[page]
            } else {
                found
            };
        }

        let mut visible = 0i32;
        let mut page_head_set = false;

        loop {
            if !page_head_set && visible == 0 {
                if page < self.page_first.len() {
                    self.page_first[page] = art;
                } else {
                    self.page_first.push(art);
                }
                page_head_set = true;
            }

            if articles[art].visible {
                visible += 1;
            }

            art = articles[art].next;

            // Skip the remaining invisible articles.
            while !articles[art].visible && Some(art) != self.head {
                art = articles[art].next;
            }

            if visible >= ARTICLE_LIMIT_PER_PAGE && Some(art) != self.head {
                page += 1;
                visible = 0;
                page_head_set = false;

                if page >= PAGE_INDEX_CAPACITY {
                    // The rest of the board stays out of the index, as in C.
                    tracing::error!("Count of page exceed limit in section {}", self.sid);
                    break;
                }
            }

            if Some(art) == self.head {
                break;
            }
        }

        // The last page only counts if it holds something visible; a run of invisible
        // articles at the tail is folded into the page before it.
        let page_count = page + usize::from(visible > 0);
        self.page_first.truncate(page_count);
        self.last_page_visible_article_count = if visible > 0 {
            visible
        } else if page > 0 {
            ARTICLE_LIMIT_PER_PAGE
        } else {
            0
        };

        Ok(())
    }

    /// The number of articles [`Board::move_topic`] would relocate: the head plus its
    /// replies (`article_count_of_topic`, `1412`). 0 when the `aid` is unknown.
    pub fn topic_len(articles: &[Article], aid: i32) -> i32 {
        let Some(mut art) = arena_index(articles, aid) else {
            return 0;
        };
        let mut count = 0;
        loop {
            if !articles[art].is_topic_head() && articles[art].tid != aid {
                // `article %d not linked to the topic`
                break;
            }
            count += 1;
            art = articles[art].topic_next;
            if articles[art].aid == aid {
                break;
            }
        }
        count
    }

    /// The browse order: the board's articles, newest first, as the C display code walks
    /// them from `p_article_tail` through `p_prior`.
    pub fn articles<'a>(&self, articles: &'a [Article]) -> SectionArticles<'a> {
        SectionArticles::new(articles, self.tail, self.article_count, false)
    }

    /// The page-index order: oldest first, which is how [`Section::page_first`] counts.
    pub fn articles_oldest_first<'a>(&self, articles: &'a [Article]) -> SectionArticles<'a> {
        SectionArticles::new(articles, self.head, self.article_count, true)
    }
}

/// A walk of one section's circular list, bounded by the section's `article_count` so a
/// mis-linked list stops instead of spinning.
#[derive(Debug, Clone)]
pub struct SectionArticles<'a> {
    articles: &'a [Article],
    next: Option<Artp>,
    left: usize,
    forwards: bool,
}

impl<'a> SectionArticles<'a> {
    fn new(articles: &'a [Article], start: Option<Artp>, count: i32, forwards: bool) -> Self {
        Self {
            articles,
            next: start,
            left: usize::try_from(count).unwrap_or(0).min(articles.len()),
            forwards,
        }
    }
}

impl<'a> Iterator for SectionArticles<'a> {
    type Item = &'a Article;

    fn next(&mut self) -> Option<Self::Item> {
        if self.left == 0 {
            return None;
        }
        let art = self.next?;
        self.left -= 1;
        self.next = Some(if self.forwards {
            self.articles[art].next
        } else {
            self.articles[art].prior
        });
        self.articles.get(art)
    }
}

/// The out-parameters of [`Section::find_article_with_offset`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArticleAt {
    pub page: i32,
    pub offset: i32,
    pub article: Option<Artp>,
    /// `pp_next`: the article after the one asked for, or the one it would precede.
    pub next: Option<Artp>,
}

impl Default for ArticleAt {
    /// The state `section_list_find_article_with_offset` writes before it looks at the
    /// section — which is also its answer for an empty section, page 0 offset 0.
    fn default() -> Self {
        Self {
            page: 0,
            offset: 0,
            article: None,
            next: None,
        }
    }
}

/// `p_section_list_pool`: the arena plus the boards, the two dictionaries the C code keeps
/// beside them (`p_trie_dict_section_by_name`, `p_trie_dict_section_by_sid`) and the
/// per-user article counters.
///
/// The counters are `p_user_list_pool->user_stat_map` in the C daemon, reached from
/// `section_list_set_article_visible` without taking the user-list lock — a race the original
/// lives with because the numbers are cosmetic. One `Board` makes the section edit and its
/// counter update atomic, and keeps the loader's statistics pass next to the arena it scans.
#[derive(Debug, Default)]
pub struct Board {
    /// `article_block_pool`: append-only, ascending by `aid`.
    pub articles: Vec<Article>,
    pub sections: Vec<Section>,
    /// `classes[BBS_max_class]` / `class_count`: the category table the loader maintains.
    pub classes: Vec<SectionClass>,
    /// `order_indexes[BBS_max_section]` / `order_index_count`: indices into [`Board::sections`]
    /// in display order (class sort, class id, section sort, creation order).
    pub order_indexes: Vec<usize>,
    pub stats: UserStatMap,
    /// `section_list_pool.last_article_op_log_mid` (`section_list.h:104`): how far the op log has
    /// been replayed. It rides with the board data rather than with whichever loader is alive, so
    /// one that is relaunched continues at the last applied op instead of at the watermark the
    /// boot read — and it is zeroed with the pool, like `section_list.c:546`.
    last_op_mid: i32,
    by_name: HashMap<String, usize>,
}

/// `article_block_find_by_aid`, over a vector that only ever grows to the right.
fn arena_index(articles: &[Article], aid: i32) -> Option<Artp> {
    let pos = articles
        .binary_search_by(|article| article.aid.cmp(&aid))
        .ok()?;
    Some(pos)
}

impl Board {
    /// `get_section_info` copies a section's three strings out under a read lock; the port
    /// hands back borrowed data instead and lets [`crate::state`] hold the lock.
    pub fn section(&self, sid: i16) -> Option<&Section> {
        self.sections.iter().find(|s| s.sid == sid)
    }

    pub fn section_mut(&mut self, sid: i16) -> Option<&mut Section> {
        self.sections.iter_mut().find(|s| s.sid == sid)
    }

    /// `section_list_find_by_name` — exact bytes, like the trie it replaces.
    pub fn section_by_name(&self, sname: &str) -> Option<&Section> {
        self.by_name.get(sname).map(|&i| &self.sections[i])
    }

    /// `section_list_create`, which the loader calls for every loaded `section_config` row. C
    /// lets two rows share an `sname`: `trie_dict_set` answers something other than 1 only when
    /// the key already maps to *this* value, so a second row repoints the name at its own index
    /// and both sections stay, the first reachable by `sid` alone (`trie_dict.c:210-236`,
    /// `section_list.c:804-808`).
    pub fn create_section(
        &mut self,
        sid: i16,
        sname: &str,
        stitle: &str,
        master_list: &str,
    ) -> Option<&mut Section> {
        if self.sections.len() >= MAX_SECTION {
            // `section_count reach limit %d`
            return None;
        }
        // The map is written before the section is pushed, so it stores the index the section
        // is about to have; a duplicate name simply moves the lookup to the newer row, exactly
        // as the trie does. Every stored index still names a section, which is what
        // `section_by_name` dereferences.
        self.by_name.insert(sname.to_owned(), self.sections.len());
        self.sections
            .push(Section::new(sid, sname, stitle, master_list));
        Some(self.sections.last_mut().expect("just pushed"))
    }

    /// `section_list_update`, reachable by name as well as by sid because that is how the
    /// loader's second pass looks a re-labelled board up.
    pub fn update_section(&mut self, sid: i16, sname: &str, stitle: &str, master_list: &str) {
        let Some(index) = self.sections.iter().position(|s| s.sid == sid) else {
            return;
        };
        self.sections[index].update(sname, stitle, master_list);
        self.by_name.insert(sname.to_owned(), index);
    }

    /// `section_class_find_by_id` (`section_list.c:1924-1932`). C's caller holds the global read
    /// lock; the port reads the one `Board` value under its lock.
    pub fn class_find_by_id(&self, cid: i32) -> Option<&SectionClass> {
        let class_cnt = self.classes.len().min(MAX_CLASS);
        self.classes[..class_cnt].iter().find(|c| c.cid == cid)
    }

    fn class_index(&self, cid: i32) -> Option<usize> {
        let class_cnt = self.classes.len().min(MAX_CLASS);
        self.classes[..class_cnt].iter().position(|c| c.cid == cid)
    }

    /// `section_class_set` (`section_list.c:1934-1985`): upsert one class, answering
    /// [`CLASS_UPDATE_INFO`] / [`CLASS_UPDATE_ORDER`] for what changed.
    pub fn class_set(
        &mut self,
        cid: i32,
        name: &str,
        title: &str,
        sort_order: i32,
    ) -> Result<i32, BoardError> {
        let name_f = trunc_bytes(name, SECTION_CLASS_NAME_MAX_LEN);
        let title_f = trunc_bytes(title, SECTION_CLASS_TITLE_MAX_LEN);
        let Some(index) = self.class_index(cid) else {
            if self.classes.len() >= MAX_CLASS {
                tracing::error!(
                    "section class count reach limit {} >= {MAX_CLASS}",
                    self.classes.len()
                );
                return Err(BoardError::ClassTableFull);
            }
            self.classes.push(SectionClass {
                cid,
                sort_order,
                name: name_f,
                title: title_f,
            });
            return Ok(CLASS_UPDATE_INFO);
        };

        let p_class = &mut self.classes[index];
        let mut ret = 0;
        if p_class.sort_order != sort_order {
            p_class.sort_order = sort_order;
            ret |= CLASS_UPDATE_ORDER;
        }
        if p_class.name != name_f {
            p_class.name = name_f;
            ret |= CLASS_UPDATE_INFO;
        }
        if p_class.title != title_f {
            p_class.title = title_f;
            ret |= CLASS_UPDATE_INFO;
        }
        Ok(ret)
    }

    /// `section_list_rebuild_order` (`section_list.c:2017-2039`): sort the section indices by
    /// the class's `sort_order` (missing classes count as 0), then class id, then the section's
    /// own `sort_order`, then creation order.
    pub fn rebuild_order(&mut self) {
        let section_cnt = self.sections.len().min(MAX_SECTION);
        let mut order: Vec<usize> = (0..section_cnt).collect();
        order.sort_by_key(|&index| {
            let section = &self.sections[index];
            let class_sort = self
                .classes
                .iter()
                .find(|class| class.cid == section.class_id)
                .map(|class| class.sort_order)
                .unwrap_or(0);
            (
                class_sort,
                section.class_id,
                section.section_sort_order,
                index,
            )
        });
        self.order_indexes = order;
    }

    /// `section_list_sync_classes` (`section_list.c:2041-2150`): bring the pool's class table in
    /// line with the loader's snapshot and rebuild the display order only when a class's sort
    /// order moved or `need_reorder` says a section's class/order changed.
    ///
    /// C's two-stage lock dance (read lock to detect changes, write lock only when something
    /// changed) has no work to do under the port's single board lock: the comparison below is
    /// exactly what that read-lock pass computes, and the updates run while the same guard is
    /// still held.
    pub fn sync_classes(
        &mut self,
        classes: &[SectionClass],
        need_reorder: bool,
    ) -> Result<(), BoardError> {
        let class_cnt = classes.len().min(MAX_CLASS);
        let mut need_reorder = need_reorder;
        let classes_changed = if class_cnt == 0 {
            false
        } else if need_reorder {
            true
        } else {
            classes[..class_cnt]
                .iter()
                .any(|given| match self.class_index(given.cid) {
                    Some(index) => {
                        let held = &self.classes[index];
                        held.sort_order != given.sort_order
                            || held.name != given.name
                            || held.title != given.title
                    }
                    None => true,
                })
        };

        if !classes_changed && !need_reorder {
            return Ok(());
        }

        let mut first_error: Option<BoardError> = None;
        if classes_changed {
            for given in &classes[..class_cnt] {
                match self.class_set(given.cid, &given.name, &given.title, given.sort_order) {
                    Ok(update) => {
                        if update & CLASS_UPDATE_ORDER != 0 {
                            need_reorder = true;
                        }
                    }
                    Err(err) => {
                        tracing::error!("section_class_set(cid={}) error", given.cid);
                        if first_error.is_none() {
                            first_error = Some(err);
                        }
                    }
                }
            }
        }

        if need_reorder {
            self.rebuild_order();
        }

        match first_error {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }

    /// `query_section_info_by_name_prefix` (`section_list.c:932-997`): enabled sections whose
    /// name starts with `prefix`, case-insensitively, sorted by name case-insensitively and
    /// capped at `max_section_cnt`.
    ///
    /// C hands the caller two fixed arrays; the port returns the pairs. `strncasecmp` compares
    /// raw bytes with ASCII case folding, so a name shorter than the prefix does not match (the
    /// NUL is compared against the next prefix byte), which the slice comparison reproduces.
    pub fn query_section_info_by_name_prefix(
        &self,
        sname_prefix: &str,
        max_section_cnt: usize,
    ) -> Vec<(i16, String)> {
        let prefix = sname_prefix.as_bytes();
        let section_cnt = self.sections.len().min(MAX_SECTION);
        let mut matches: Vec<(i16, String)> = Vec::new();
        for section in &self.sections[..section_cnt] {
            if !section.enable {
                continue;
            }
            let name = section.sname.as_bytes();
            if name.len() >= prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix) {
                matches.push((section.sid, section.sname.clone()));
            }
        }
        // `section_name_match_comp` (`section_list.c:927-930`): `strcasecmp` on the names.
        matches.sort_by(|a, b| {
            let (a_lower, b_lower) = (a.1.to_ascii_lowercase(), b.1.to_ascii_lowercase());
            a_lower
                .cmp(&b_lower)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.0.cmp(&b.0))
        });
        matches.truncate(max_section_cnt);
        matches
    }

    /// `article_block_find_by_aid`.
    pub fn article_index(&self, aid: i32) -> Option<Artp> {
        arena_index(&self.articles, aid)
    }

    pub fn article(&self, art: Artp) -> Option<&Article> {
        self.articles.get(art)
    }

    pub fn article_by_aid(&self, aid: i32) -> Option<&Article> {
        self.article_index(aid).map(|i| &self.articles[i])
    }

    /// `article_block_last_aid` — 0 while the arena is empty, which is what makes the first
    /// article of any `aid` acceptable.
    pub fn last_aid(&self) -> i32 {
        self.articles.last().map(|a| a.aid).unwrap_or(0)
    }

    /// `article_block_article_count`.
    pub fn article_count(&self) -> usize {
        self.articles.len()
    }

    /// `section_list_last_article_op_log_mid` (`section_list.c:647-656`). C answers `-1` for a pool
    /// that was never attached and the loader turns that into a refused pass; one `Board` sits in
    /// the port's [`crate::state::AppState`] from startup, so there is no such state to fail on.
    pub fn last_op_mid(&self) -> i32 {
        self.last_op_mid
    }

    /// `section_list_set_last_article_op_log_mid` (`section_list.c:658-667`), called once per op
    /// the replay applies. No lock of its own: the caller already holds this board for writing,
    /// which is the section lock C takes around the same statement.
    pub fn set_last_op_mid(&mut self, mid: i32) {
        self.last_op_mid = mid;
    }

    /// `article_block_find_by_index`, used by the statistics pass.
    pub fn articles(&self) -> &[Article] {
        &self.articles
    }

    /// `section_list_append_article` after `section_list_find_by_sid`.
    pub fn append_article(&mut self, src: &Article) -> Result<Artp, BoardError> {
        let index = self
            .sections
            .iter()
            .position(|s| s.sid == src.sid)
            .ok_or(BoardError::NotFound)?;
        self.sections[index].append_article(&mut self.articles, src)
    }

    /// `section_list_set_article_visible`, including the `user_article_cnt_inc` calls the C
    /// function makes, and returning its `affected_count`.
    pub fn set_article_visible(
        &mut self,
        sid: i16,
        aid: i32,
        visible: bool,
    ) -> Result<i32, BoardError> {
        let index = self
            .sections
            .iter()
            .position(|s| s.sid == sid)
            .ok_or(BoardError::NotFound)?;
        self.sections[index].set_article_visible(&mut self.articles, aid, visible, &mut self.stats)
    }

    /// `user_stat_update` (`user_list.c:1953`) and the map update it drives: widen the
    /// counters with the users the roster gained and fold in the articles the previous pass
    /// did not see.
    ///
    /// The window is C's `get_user_id_list(uid_list, &user_cnt, p_map->last_uid + 1)`
    /// (`user_stat.c:47`). Re-reading the whole roster would append the older users after the
    /// newer ones, and the table has to stay in uid order because every counter lookup
    /// binary-searches it.
    pub fn update_stats(&mut self, roster: &Roster) {
        self.stats.update(roster, &self.articles);
    }

    /// `get_user_article_cnt`.
    pub fn user_article_count(&self, uid: i32) -> Option<i32> {
        self.stats.article_count(uid)
    }

    /// The pool's side of [`crate::post::article_excerption_set`], named for the C function that
    /// no longer exists — see the note there for what replaced it.
    pub fn set_article_excerption(
        &mut self,
        sid: i16,
        aid: i32,
        excerption: bool,
    ) -> Result<i32, BoardError> {
        let index = self
            .sections
            .iter()
            .position(|s| s.sid == sid)
            .ok_or(BoardError::NotFound)?;
        self.sections[index].set_article_excerption(&mut self.articles, aid, excerption)
    }

    /// `section_list_update_article_ontop`, for the callers that set [`Article::ontop`] on
    /// the arena first — which is how the `O` operation reaches it in C.
    pub fn update_article_ontop(&mut self, sid: i16, art: Artp) -> Result<(), BoardError> {
        let index = self
            .sections
            .iter()
            .position(|s| s.sid == sid)
            .ok_or(BoardError::NotFound)?;
        self.sections[index].update_article_ontop(&self.articles, art)
    }

    /// `section_list_calculate_page`.
    pub fn calculate_page(&mut self, sid: i16, start_aid: i32) -> Result<(), BoardError> {
        let index = self
            .sections
            .iter()
            .position(|s| s.sid == sid)
            .ok_or(BoardError::NotFound)?;
        self.sections[index].calculate_page(&self.articles, start_aid)
    }

    /// `article_count_of_topic`.
    pub fn topic_len(&self, aid: i32) -> i32 {
        Section::topic_len(&self.articles, aid)
    }

    /// `section_list_move_topic`: walk the topic and re-thread every article into the
    /// destination list, re-indexing the destination every [`CALCULATE_PAGE_THRESHOLD`]
    /// articles and — when inserts remain — a last time at the end, with the source at the end.
    pub fn move_topic(&mut self, src_sid: i16, dest_sid: i16, aid: i32) -> Result<i32, BoardError> {
        // `src and dest section are the same` is rejected before either is looked up, which
        // also keeps the split below from asking for one board twice.
        if src_sid == dest_sid {
            return Err(BoardError::SidMismatch);
        }
        let src = self
            .sections
            .iter()
            .position(|s| s.sid == src_sid)
            .ok_or(BoardError::NotFound)?;
        let dest = self
            .sections
            .iter()
            .position(|s| s.sid == dest_sid)
            .ok_or(BoardError::NotFound)?;
        // Two boards move at once, which needs the slice split so the borrow checker can see
        // them as distinct.
        let (src, dest) = if src < dest {
            let (head, tail) = self.sections.split_at_mut(dest);
            (&mut head[src], &mut tail[0])
        } else {
            let (head, tail) = self.sections.split_at_mut(src);
            (&mut tail[0], &mut head[dest])
        };
        move_topic_at(&mut self.articles, src, dest, aid)
    }
}

/// The body of `section_list_move_topic`. A free function so the two sections and the arena
/// can be borrowed at once, which is what the C pointers do implicitly.
fn move_topic_at(
    articles: &mut Vec<Article>,
    src: &mut Section,
    dest: &mut Section,
    aid: i32,
) -> Result<i32, BoardError> {
    if src.sid == dest.sid {
        return Err(BoardError::SidMismatch);
    }
    let start = arena_index(articles, aid).ok_or(BoardError::NotFound)?;
    if src.sid != articles[start].sid {
        return Err(BoardError::SidMismatch);
    }
    if !articles[start].is_topic_head() {
        // `article is not head of topic`
        return Err(BoardError::SidMismatch);
    }

    // The article before the run, which is where the source's page index stays valid.
    let last_unaffected_aid_src = match src.head {
        Some(head) if head == start => 0,
        _ => articles[articles[start].prior].aid,
    };

    let move_article_count = Section::topic_len(articles, aid);
    if move_article_count <= 0 {
        return Err(BoardError::NotFound);
    }
    if dest.article_count + move_article_count > ARTICLE_LIMIT_PER_SECTION {
        return Err(BoardError::SectionFull);
    }

    let dest_article_count_old = dest.article_count;
    let mut move_counter = 0i32;
    // `section_list.c:1678`: v1.15.0 starts the tracking empty — the aid recorded for the next
    // re-index is the *minimum* inserted since the last one, not the topic head's aid.
    let mut first_inserted_aid_dest = 0i32;
    let mut art = start;

    loop {
        if src.sid != articles[art].sid {
            // `warning: src section sid != article sid` — skip this reply.
            art = articles[art].topic_next;
            if articles[art].aid == aid {
                break;
            }
            continue;
        }

        // Remove from the source section's list.
        if src.head == Some(art) {
            src.head = Some(articles[art].next);
        }
        if src.tail == Some(art) {
            src.tail = Some(articles[art].prior);
        }
        if src.head == Some(art) {
            // A single-element list: the head could not move.
            src.head = None;
            src.tail = None;
        } else {
            let (prior, next) = (articles[art].prior, articles[art].next);
            articles[prior].next = next;
            articles[next].prior = prior;
        }

        articles[art].sid = dest.sid;
        let moving = art;

        let at = match dest.find_article_with_offset(articles, articles[moving].aid) {
            Some(at) if at.article.is_some() => {
                // `warning: article already in section` — leave it where it is.
                art = articles[art].topic_next;
                if articles[art].aid == aid {
                    break;
                }
                continue;
            }
            Some(at) => at,
            None => ArticleAt::default(),
        };

        // Insert into the destination section's list.
        match at.next {
            None => {
                // An empty destination.
                dest.head = Some(moving);
                dest.tail = Some(moving);
                articles[moving].prior = moving;
                articles[moving].next = moving;
            }
            Some(next) => {
                if dest.head == Some(next) {
                    if articles[moving].aid < articles[next].aid {
                        dest.head = Some(moving);
                    } else {
                        dest.tail = Some(moving);
                    }
                }
                if dest.head == Some(moving) {
                    // `section_list.c:1748-1751`: an article threaded ahead of the old head is
                    // the first article of page 0 too, or the index starts one behind the list.
                    if let Some(first) = dest.page_first.first_mut() {
                        *first = moving;
                    }
                }
                let prior = articles[next].prior;
                articles[moving].prior = prior;
                articles[moving].next = next;
                articles[prior].next = moving;
                articles[next].prior = moving;
            }
        }

        // Move the counters.
        src.article_count -= 1;
        dest.article_count += 1;
        if articles[moving].is_topic_head() {
            src.topic_count -= 1;
            dest.topic_count += 1;
        }
        if articles[moving].visible {
            src.visible_article_count -= 1;
            dest.visible_article_count += 1;
            if articles[moving].is_topic_head() {
                src.visible_topic_count -= 1;
                dest.visible_topic_count += 1;
            }
        }

        if dest.article_count == 1 {
            dest.page_first.clear();
            dest.page_first.push(moving);
            dest.last_page_visible_article_count = i32::from(articles[moving].visible);
        }

        // `section_list.c:1793-1796`: the re-index must start at the smallest aid inserted
        // since the last one, so every moved article lands in a recalculated page.
        if first_inserted_aid_dest == 0 || articles[moving].aid < first_inserted_aid_dest {
            first_inserted_aid_dest = articles[moving].aid;
        }

        art = articles[art].topic_next;
        move_counter += 1;
        if move_counter % CALCULATE_PAGE_THRESHOLD == 0 {
            // A failed re-index is only logged in the C original: the list links, which are
            // what the next iteration relies on, are already consistent.
            let _ = dest.calculate_page(articles, first_inserted_aid_dest);
            first_inserted_aid_dest = 0;
        }
        if articles[art].aid == aid {
            break;
        }
    }

    debug_assert_eq!(
        dest.article_count - dest_article_count_old,
        move_article_count,
        "count of moved articles differs from the topic length, which the C original logs"
    );

    // Both page indexes are rebuilt from the first article that the moves left alone.
    let _ = src.calculate_page(articles, last_unaffected_aid_src);
    // `section_list.c:1817-1820`: v1.15.0 recalculates the destination only when inserts are
    // outstanding since the last threshold re-index, not on a move-count remainder.
    if first_inserted_aid_dest > 0 {
        let _ = dest.calculate_page(articles, first_inserted_aid_dest);
    }

    Ok(move_article_count)
}

#[cfg(test)]
#[path = "../tests/test_board.rs"]
mod tests;
