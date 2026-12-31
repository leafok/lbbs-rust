/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The write path of a board — a port of `src/article_del.c`, `src/article_post.c` and
//! `src/article_op.c`.
//!
//! Both files split the same way: a screen half that asks questions, and a SQL half that runs
//! one transaction. The transaction stands in for C's `SET autocommit=0` / `BEGIN` / `COMMIT`
//! ladder and behaves the same: an error that leaves it uncommitted rolls back, which is what
//! C's `goto cleanup` reaching `mysql_close` did.
//!
//! Writing a post leaves the in-memory pools alone, because C let them be: a new article becomes
//! visible when [`crate::loader`] next reads it out of the database, which is what the
//! "新文章通常会在%d秒后可见" message promises. The digest flag is the exception — C set it on the
//! shared list in the same breath as the `UPDATE`, so [`article_excerption_set`] does too.
//!
//! # Deviations from C
//!
//! * The arena fields `article_del` needs are copied into [`Deletable`] by the caller: a board
//!   guard cannot be held across the `.await`s of the transaction.
//! * `article_modify` sends its `UPDATE bbs SET CID = …` twice (`backend_leafok_article.c:376` re-runs the
//!   same `sql` under an "Update content error" label). The port sends it once — the statement is
//!   idempotent and the second copy is a leftover.
//! * Titles and bodies are bound as SQL parameters instead of going through `db_escape_string`
//!   (`database.c:38-48`), the one `mysql_real_escape_string` entry point that a value cannot
//!   outgrow because it cuts the source to `(dst_size - 1) / 2` bytes. A quote in a title
//!   therefore cannot change the statement, and a long one cannot lose bytes either.
//! * `time(&now)` + `localtime_r` for the modification stamp uses the session's zone the same
//!   way C uses the server's; both format through `strftime`, so the string is the host's.
//! * The footers are no longer written where they are measured. v1.15.0 moved both writes into the
//!   leafok backend, sized to the room that is left: the modify stamp at `backend_leafok_article.c:306-308`,
//!   recounted with `strlen` after it, and the signature `article_post` and `article_reply` share at
//!   `backend_leafok_article.c:187-196`, whose over-count a2f6c10 clamps back to the buffer. The port
//!   hands each footer the room it held back (`article_post.c:377`) and counts what is really there.
//! * `get_data` returns `-1` when the reader goes away; C leaves the loop before the title trimming
//!   that would write its terminator at `title_input[-1]` (`article_post.c:122-135`). The port returns from the flow.
//! * `article_post` and `article_modify` return C's `-1` (an allocation that did not happen, a
//!   body that did not fit the buffer) as `Ok(false)`: the callers log the difference and the
//!   screen is the same either way.

use crate::backend;
use crate::board::Article;
use crate::db;
use crate::editor;
use crate::lml;
use crate::paths::{LINE_BUFFER_LEN, MAX_USER_IDLE_TIME};
use crate::phpbb;
use crate::privilege::{S_GETEXP, S_POST};
use crate::screen;
use crate::session::Session;
use crate::term::key::{KEY_ESC, KEY_NULL, KEY_TIMEOUT};
use crate::term::{KEY_RESIZE, Terminal};
use crate::text;

/// The four arena fields `article_del` reads (`:42`, `:153`, `:164-171`, `:189`, `:200`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deletable {
    pub aid: i32,
    pub tid: i32,
    pub uid: i32,
    pub excerption: bool,
}

impl From<&Article> for Deletable {
    fn from(article: &Article) -> Self {
        Deletable {
            aid: article.aid,
            tid: article.tid,
            uid: article.uid,
            excerption: article.excerption,
        }
    }
}

/// The three figures a delete derives from "who deletes what": `m_del`, the experience delta,
/// and the `bbs_article_op` letter (`:153`, `:164-171`, `:189`). An author pays 20 for a root
/// and 5 for a reply; a moderator takes 50 and 15 and leaves `m_del = 1` behind.
pub fn delete_cost(target: &Deletable, uid: i32) -> (i32, i32, char) {
    let own = target.uid == uid;
    let exp_change = match (own, target.tid == 0) {
        (true, true) => -20,
        (true, false) => -5,
        (false, true) => -50,
        (false, false) => -15,
    };

    (i32::from(!own), exp_change, if own { 'D' } else { 'X' })
}

/// `article_del`. `Ok(true)` is C's `ret = 1`; `Ok(false)` is any path that left the database
/// alone, which is what C returns `0` for.
pub async fn article_del(
    term: &mut Terminal,
    session: &mut Session,
    target: Deletable,
) -> Result<bool, sqlx::Error> {
    if target.excerption {
        notice(term, "该文章无法被删除，请联系版主。").await;
        return Ok(false);
    }

    if !ask(
        term,
        session,
        "真的要删除文章？(Y)是, (N)否 [N]: ",
        b'Y' as u32,
    )
    .await
    {
        return Ok(false);
    }

    // `article_del.c:77-103`: one screen per backend outcome, and the leafok backend never fills
    // its `err` buffer, so the ": %s" variants of the failure line are phpbb-only.
    // `bbs_backend_delete_article` (`backend_article.c:49-57`) on phpbb answers only OK and
    // ERROR — the digest and already-deleted refusals are leafok's transaction results.
    let outcome = match session.state.phpbb_client() {
        Some(client) => {
            match phpbb::article::delete_article(
                &client,
                session.privs.uid,
                target.aid,
                &session.hostaddr,
            )
            .await
            {
                phpbb::article::BackendResult::Ok => Ok(DelOutcome::Deleted),
                phpbb::article::BackendResult::Refused => Ok(DelOutcome::Refused),
                phpbb::article::BackendResult::Error(err) => {
                    backend_failure(term, "删除失败", &err).await;
                    return Err(sqlx::Error::protocol(err));
                }
            }
        }
        None => delete_transaction(session, &target).await,
    };
    match outcome {
        Err(e) => {
            failure_screen(term, "删除失败").await;
            Err(e)
        }
        Ok(DelOutcome::Refused) => {
            notice(term, "该文章已被删除，请稍后刷新列表。").await;
            Ok(false)
        }
        Ok(DelOutcome::Excerption) => {
            notice(term, "该文章无法被删除，请联系版主。").await;
            Ok(false)
        }
        Ok(DelOutcome::Deleted) => {
            notice(
                term,
                &format!(
                    "删除成功，请在{}秒后刷新列表。",
                    session.state.config().section_list_load_interval
                ),
            )
            .await;
            Ok(true)
        }
    }
}

/// The three non-error outcomes of `backend_leafok_delete_article`, named for the
/// `BBS_BACKEND_RESULT_*` constants (`backend.h:19-22`) C maps them to.
enum DelOutcome {
    Refused,
    Excerption,
    Deleted,
}

/// `backend_leafok_delete_article` (`backend_leafok_article.c:382-552`): the locked-status check
/// and the whole delete transaction; an `Err` is C's `BBS_BACKEND_RESULT_ERROR`, for which
/// `article_del` shows the red failure screen and the caller logs. C rolls the transaction back
/// explicitly (`:544-546`); dropping `tx` does the same here.
async fn delete_transaction(
    session: &mut Session,
    target: &Deletable,
) -> Result<DelOutcome, sqlx::Error> {
    let (m_del, exp_change, op_kind) = delete_cost(target, session.privs.uid);
    let mut tx = session.state.db.begin().await?;

    let status = db::lock_article_status(&mut tx, target.aid).await?;
    // C fetches one row and leaves both flags at their initialised 0 when there is none, so an
    // article that vanished since the list was drawn reads as already deleted.
    let (visible, excerption) = match status {
        Some(row) => (row.visible, row.excerption),
        None => (false, false),
    };

    if !visible {
        drop(tx);
        return Ok(DelOutcome::Refused);
    }

    if excerption {
        drop(tx);
        return Ok(DelOutcome::Excerption);
    }

    db::hide_thread(&mut tx, target.aid, m_del).await?;
    db::add_exp(&mut tx, session.privs.uid, exp_change).await?;

    if target.uid != session.privs.uid {
        let message = format!(
            "您所发表的[article {aid}]{aid}[/url]号文章，违反了本论坛的相关规定，现已被移至“回收站”。\
             [align right]执行人：[user {uid}]{username}[/user][/align]",
            aid = target.aid,
            uid = session.privs.uid,
            username = session.username,
        );
        db::insert_sysop_notice(
            &mut tx,
            session.config.sys_id,
            target.uid,
            &message,
            &session.hostaddr,
        )
        .await?;
    }

    db::log_article_op(
        &mut tx,
        target.aid,
        session.privs.uid,
        op_kind,
        &session.hostaddr,
    )
    .await?;

    if target.tid != 0 {
        db::dec_reply_count(&mut tx, target.tid).await?;
    }

    tx.commit().await?;

    Ok(DelOutcome::Deleted)
}

/// The experience a digest change bills, read off the row the transaction holds
/// (`article_op.c:261-274`): fifty for an original topic, twenty for a reprinted one, ten for a
/// reply, all of it taken back at the same rate when the flag comes off. The author earns or pays
/// it; the moderator who pressed the key is only in the audit row.
pub fn excerption_cost(row: &db::ExcerptionRow, set: bool) -> i32 {
    let base = match (row.tid == 0, row.transship) {
        (true, false) => 50,
        (true, true) => 20,
        (false, _) => 10,
    };

    if set { base } else { -base }
}

/// `display_article_meta` (`article_op.c:103-113`): the web link of the article the list cursor is
/// on, which is the whole of the metadata `Ctrl-Q` asks for.
///
/// C always returns `0`, so the `log_error` its caller hangs on a negative return cannot be
/// reached and there is nothing for this to report.
pub async fn display_article_meta(term: &mut Terminal, session: &Session, aid: i32) {
    screen::clearscr(term);
    term.moveto(3, 1);
    term.print("Web版 文章链接: ");
    term.moveto(4, 1);
    term.print(&format!(
        "https://{}/bbs/view_article.php?id={aid}#{aid}",
        session.config.bbs_server
    ));
    if let Err(err) = term.flush().await {
        tracing::error!("io_flush() error: {err}");
    }
    screen::press_any_key(term).await;
}

/// `article_excerption_set` (`article_op.c:115-338`): put an article into the 精华 digest, or take
/// it back out. The caller hands over the toggle it read off the list, which is what C's `x` handler
/// does with `article_excerption_of(p_articles[selected_index])`
/// (`section_list_display.c:1471-1472`).
///
/// Nothing is drawn. C runs this between two repaints of the list, and the marker on the row is
/// the whole response — including the silence of an article that already carried the flag.
///
/// `Ok(true)` is C's `ret = 1`: the database now says what was asked. `Ok(false)` is any path
/// that left it alone — C's `-1`, `-2` and `-3`, and the failed `COMMIT` that C rolls back and
/// reports as `0` — each of which logs C's own message on the way out.
///
/// This is the one write path here that touches the in-memory pool, and C no longer has it:
/// `c92c83c` removed `section_list_set_article_excerption` and made the article blocks read-only for
/// a session process (`section_list.c:257-277`), so a toggle now lives in a process-local view
/// instead — `article_op.c:36-68` parks `(mid, set)` in an LRU keyed by aid, and `:70-101` lets it
/// override the shared copy until the loader's watermark passes `mid` (`:89`), then retires it. The
/// commit failing deletes that entry (`:315-324`), which is the same step as the port restoring the
/// flag it had set.
///
/// With one pool for the whole daemon, writing it is both halves at once: the writer sees the marker
/// on the next draw, and the `E`/`O` replay of the audit row this transaction inserts finds it
/// already in place. What the port does not reproduce is the lag C now accepts for *other* sessions,
/// which learn the flag when the loader replays it rather than when the write returns.
pub async fn article_excerption_set(
    session: &Session,
    sid: i16,
    aid: i32,
    set: bool,
) -> Result<bool, sqlx::Error> {
    let mut tx = session.state.db.begin().await?;

    let Some(row) = db::lock_article_for_excerption(&mut tx, aid).await? else {
        tracing::error!("Article not found: aid={aid}");
        return Ok(false);
    };

    if row.sid != sid {
        tracing::error!(
            "Inconsistent SID of article (aid={aid}): {sid}!={}",
            row.sid
        );
        return Ok(false);
    }

    if row.excerption != set {
        db::set_excerption(&mut tx, aid, set).await?;

        if !set {
            db::clear_generated_digest(&mut tx, aid).await?;

            if row.tid == 0 {
                db::delete_ex_dir(&mut tx, aid).await?;
            }
        }

        db::reassign_attachments(&mut tx, aid, if set { 0 } else { row.uid }).await?;

        if session.privs.checkpriv(sid, S_GETEXP) {
            db::add_exp(&mut tx, row.uid, excerption_cost(&row, set)).await?;
        }

        db::log_article_op(
            &mut tx,
            aid,
            session.privs.uid,
            if set { 'E' } else { 'O' },
            &session.hostaddr,
        )
        .await?;
    }

    // C took the pool before committing and gave it back when a commit failed (`:206-272`), so
    // both the order and the revert are the original's. A pool that no longer holds the article
    // is C's `ret = -3`: no commit, and the dropped transaction undoes the SQL. The two `-3`s
    // of `:219-222` and `:257-260` hand the write lock back on the way out, which is what
    // `780e8ef` added; the guard here is a scope, so it has no path that could keep it.
    if let Err(err) = session
        .state
        .board_mut()
        .set_article_excerption(sid, aid, set)
    {
        tracing::error!(
            "section_list_set_article_excerption(sid={sid}, aid={aid}, set={}) error: {err:?}",
            i32::from(set)
        );
        return Ok(false);
    }

    if let Err(err) = tx.commit().await {
        tracing::error!("Mysqli error: {err}");
        let _ = session
            .state
            .board_mut()
            .set_article_excerption(sid, aid, row.excerption);
        return Ok(false);
    }

    Ok(true)
}

/// `TITLE_INPUT_MAX_LEN` (`article_post.c:33`): the display columns the title prompt holds.
const TITLE_INPUT_MAX_LEN: usize = 72;

/// `char title_input[BBS_article_title_max_len + 1]` (`article_post.c:40`).
const TITLE_POST_BUF_LEN: usize = crate::paths::ARTICLE_TITLE_MAX_LEN + 1;

/// `char title_input[BBS_article_title_max_len + sizeof("Re: ")]` (`article_post.c:436`). The
/// array the reply title is typed into is sized with the *string literal*, whose `sizeof` counts
/// its terminator, so a reply keeps the four prefix columns and the terminator byte a new post
/// has: 165, not 164.
const TITLE_REPLY_BUF_LEN: usize = crate::paths::ARTICLE_TITLE_MAX_LEN + "Re: ".len() + 1;

/// `article_post` (`article_post.c:37-269`): a new root article, from the title menu through
/// [`editor::editor_display`] to one transaction. `Ok(true)` is C's `ret = 1`, which is what
/// tells the board list to re-query the page; anything that left the database alone — the
/// permission refusal, a cancel, a disconnect or a timeout — is `Ok(false)`.
///
/// C returns `-1` for its own failures (an allocation that did not happen, a body that did
/// not fit) and the caller only logs them; the port logs the same message and returns `false`,
/// because the distinction changes nothing on the screen.
pub async fn article_post(
    term: &mut Terminal,
    session: &mut Session,
    sid: i16,
    sname: &str,
    stitle: &str,
) -> Result<bool, sqlx::Error> {
    if !session.privs.checkpriv(sid, S_POST) {
        notice(term, "您没有权限在本版块发表文章\n").await;
        return Ok(false);
    }

    let fixed = term.width_mode();
    let mut data = editor::EditorData::load(b"", fixed, term.cols());
    // `p_article_new->title`, which the header shows and the `INSERT` stores, and
    // `title_input`, the bytes the prompt holds between the two.
    let mut title: Vec<u8> = Vec::new();
    let mut title_input: Vec<u8> = Vec::new();
    let mut transship = false;
    let mut reply_note = true;
    let mut sign_id = 0i32;
    // C's loop variable doubles as the answer to every prompt below, and the header loop starts
    // with `'T'` so that the first pass skips its own command line.
    let mut ch: u32 = KEY_T;

    while !session.state.is_exiting() {
        screen::clearscr(term);
        // The three summary lines and the command line sit on the bottom of whatever grid the
        // client has (`659428c`).
        let rows = term.rows() as i32;
        term.moveto_signed(rows - 3, 1);
        term.print(&format!(
            "发表文章于 {stitle}[{sname}] 讨论区，类型: {}，回复通知: {}",
            if transship { "转载" } else { "原创" },
            if reply_note { "开启" } else { "关闭" }
        ));
        term.moveto_signed(rows - 2, 1);
        term.print(&format!(
            "标题: {}",
            if title.is_empty() {
                "[无]".to_string()
            } else {
                String::from_utf8_lossy(&title).into_owned()
            }
        ));
        term.moveto_signed(rows - 1, 1);
        term.print(&format!("使用第 \x1b[1;32m{sign_id}\x1b[m 个签名"));

        if upper(ch) != KEY_T {
            term.print("    按\x1b[1;32m0\x1b[m~\x1b[1;32m3\x1b[m选签名档(0表示不使用)");
            term.moveto_signed(rows, 1);
            term.print(&format!(
                "\x1b[1;32mT\x1b[m改标题, \x1b[1;32mC\x1b[m取消, \x1b[1;32mZ\x1b[m设为{}, \x1b[1;32mN\x1b[m{}, \x1b[1;32mEnter\x1b[m继续: ",
                if transship { "原创" } else { "转载" },
                if reply_note {
                    "关闭回复通知"
                } else {
                    "开启回复通知"
                }
            ));
            if let Err(err) = term.flush().await {
                tracing::error!("io_flush() error: {err}");
            }
            term.reset_input().await;
            ch = 0;
        }

        loop {
            if session.state.is_exiting() {
                break;
            }
            if ch == KEY_RESIZE {
                ch = 0;
                break;
            }

            match upper(ch) {
                KEY_NULL | KEY_TIMEOUT => return Ok(false),
                KEY_CR => {}
                KEY_T => {
                    let buf_len = TITLE_POST_BUF_LEN;
                    let (typed, resized) = screen::get_data_ex(
                        term,
                        rows as usize,
                        1,
                        "标题: ",
                        &title_input,
                        buf_len,
                        TITLE_INPUT_MAX_LEN,
                        MAX_USER_IDLE_TIME as u64,
                    )
                    .await;
                    let Some(typed) = typed else {
                        // C carries on with `len = -1` and writes one byte before the buffer;
                        // the reader is gone either way.
                        tracing::debug!("get_data(title) timeout");
                        return Ok(false);
                    };
                    title_input = typed;
                    if resized {
                        ch = KEY_T;
                        break;
                    }

                    let start = title_input
                        .iter()
                        .position(|&b| b != b' ')
                        .unwrap_or(title_input.len());
                    let mut end = title_input.len();
                    while end > start && title_input[end - 1] == b' ' {
                        end -= 1;
                    }
                    let trimmed = &title_input[start..end];
                    if !trimmed.is_empty() {
                        let mut masked = trimmed.to_vec();
                        if session.state.badwords().mask(&mut masked, b'*') > 0 {
                            // The stars go back into the prompt, and the title stays as it was.
                            title_input = masked;
                            continue;
                        }
                        title = masked.clone();
                        title_input = masked;
                    }
                    ch = 0;
                }
                KEY_C => {
                    notice(term, "取消...").await;
                    return Ok(false);
                }
                KEY_Z => transship = !transship,
                KEY_NO => reply_note = !reply_note,
                KEY_0..=KEY_3 => sign_id = (ch - KEY_0) as i32,
                // An unrecognised key is simply another chance: `ch` is replaced and the
                // command line is not repainted, because the loop never left.
                _ => {
                    ch = term.read_key_wait(MAX_USER_IDLE_TIME as u64).await;
                    continue;
                }
            }

            break;
        }

        if ch != KEY_CR || title.is_empty() {
            continue;
        }

        match crate::compose::editor_loop(
            term,
            session,
            &mut data,
            "(S)发送, (C)取消, (T)更改标题 or (E)再编辑? [S]: ",
        )
        .await
        {
            crate::compose::Outcome::Title => {
                ch = KEY_T;
                continue;
            }
            crate::compose::Outcome::Send => break,
            crate::compose::Outcome::Cancel | crate::compose::Outcome::Abort => return Ok(false),
        }
    }

    if session.state.is_exiting() {
        // "Do not save data on shutdown" (`:217`).
        return Ok(false);
    }

    let Some(mut content) = data.save(lml::ARTICLE_CONTENT_MAX_LEN) else {
        tracing::error!("editor_data_save() error");
        return Ok(false);
    };

    session.state.badwords().mask(&mut content, b'*');

    // `bbs_backend_submit_article` (`backend_article.c:26-34`), and the success screen below is
    // shared: both backends promise the same wait for the next loader pass.
    if let Some(client) = session.state.phpbb_client() {
        // `backend_phpbb_submit_article` (`backend_phpbb_article.c:77-123`): the worker gets the
        // editor text and the `sign_id` as they are — the signature footer and the article row
        // are phpBB's to make, and the loader brings the post back.
        let title = String::from_utf8_lossy(&title).into_owned();
        let content = String::from_utf8_lossy(&content).into_owned();
        let req = phpbb::article::SubmitReq {
            uid: session.privs.uid,
            sid,
            reply_to_aid: 0,
            title: &title,
            content: &content,
            sign_id,
            reply_note,
            client_ip: &session.hostaddr,
        };
        if let Err(err) = phpbb::article::submit_article(&client, req).await {
            backend_failure(term, "发送失败", &err).await;
            return Err(sqlx::Error::protocol(err));
        }
    } else {
        // `backend_leafok_submit_article` (`backend_leafok_article.c:128-248`): the sign lookup moved
        // into the backend with the rest of the write, and v1.15.0 gives its failure the red screen.
        let submitted = async {
            if sign_id > 0 {
                let slot = match sign_id {
                    1 => db::SignSlot::One,
                    2 => db::SignSlot::Two,
                    _ => db::SignSlot::Three,
                };
                if let Some(sign) = session.state.db.signature(session.privs.uid, slot).await? {
                    let tail = format!("\n\n--\n{sign}\n");
                    let room = lml::ARTICLE_CONTENT_MAX_LEN
                        .saturating_sub(1)
                        .saturating_sub(content.len());
                    content.extend_from_slice(&tail.as_bytes()[..tail.len().min(room)]);
                }
            }

            let content_display_length = text::display_width(&content, true, fixed) as i32;

            let mut tx = session.state.db.begin().await?;

            // A new post has no `AID` yet, so the body goes in attached to `0` and is linked back
            // after the article row exists.
            let cid = db::insert_content(&mut tx, 0, &content).await?;

            let row = db::NewArticleRow {
                sid,
                tid: 0,
                uid: session.privs.uid,
                username: session.username.clone(),
                nickname: session.nickname.clone(),
                title: String::from_utf8_lossy(&title).into_owned(),
                cid,
                transship,
                reply_note,
                exp: session.exp,
                length: content_display_length,
                ip: session.hostaddr.clone(),
            };
            let aid = db::insert_article(&mut tx, &row).await?;
            db::link_content(&mut tx, aid, cid).await?;

            if session.privs.checkpriv(sid, S_GETEXP) {
                db::add_exp(&mut tx, session.privs.uid, if transship { 5 } else { 15 }).await?;
            }

            db::log_article_op(&mut tx, aid, session.privs.uid, 'A', &session.hostaddr).await?;

            tx.commit().await
        }
        .await;
        if let Err(e) = submitted {
            failure_screen(term, "发送失败").await;
            return Err(e);
        }
    }

    notice(
        term,
        &format!(
            "发送完成，新文章通常会在{}秒后可见",
            session.state.config().section_list_load_interval
        ),
    )
    .await;

    Ok(true)
}

/// `article_modify` (`article_post.c:271-431`): an author's rewrite of their own article.
/// The body is read out of the database, stripped of its control sequences, edited, and stored
/// as a new `bbs_content` row that the article is pointed at.
///
/// `reply_note` starts from the article's own setting (`:305-306`) and the `(N)` key flips it as
/// often as the user likes before saving; the saved row gets whichever way it is left.
pub async fn article_modify(
    term: &mut Terminal,
    session: &mut Session,
    aid: i32,
    excerption: bool,
) -> Result<bool, sqlx::Error> {
    if excerption {
        notice(term, "该文章无法被编辑，请联系版主。").await;
        return Ok(false);
    }

    let fixed = term.width_mode();
    let mut reply_note;
    // `bbs_backend_article_content` (`backend_article.c:16-24`) with `check_lock = 0`
    // (`article_post.c:305-311`): the phpbb body comes back as BBCode, and the lock question is
    // deferred to the update; leafok reads its own content row.
    let mut content = match session.state.phpbb_client() {
        Some(client) => match phpbb::article::article_content(&client, aid, false, false).await {
            Ok(post) => {
                reply_note = post.reply_note;
                post.text.into_bytes()
            }
            Err(err) => {
                tracing::error!("Load article content (aid={aid}) error: {err}");
                return Err(sqlx::Error::protocol(err));
            }
        },
        None => {
            let Some(row) = db::editable_content(&session.state.db, aid, true).await? else {
                tracing::error!("Article content not found (aid={aid})");
                return Ok(false);
            };
            reply_note = row.reply_note.unwrap_or(0) != 0;
            row.content.unwrap_or_default().into_bytes()
        }
    };
    // The stored body carries the colours the last render added; the editor starts from the
    // text underneath them.
    text::str_filter(&mut content, false);
    let mut data = editor::EditorData::load(&content, fixed, term.cols());
    let mut ch: u32 = KEY_E;

    while !session.state.is_exiting() && upper(ch) == KEY_E {
        editor::editor_display(term, session, &mut data).await;

        loop {
            if session.state.is_exiting() {
                break;
            }

            screen::clearscr(term);
            term.moveto(1, 1);
            term.print(&format!(
                "(S)保存, (C)取消, (N){}回复通知 or (E)再编辑? [S]: ",
                if reply_note { "关闭" } else { "开启" }
            ));
            if let Err(err) = term.flush().await {
                tracing::error!("io_flush() error: {err}");
            }
            term.reset_input().await;

            ch = term.read_key_wait(MAX_USER_IDLE_TIME as u64).await;
            match upper(ch) {
                KEY_NULL | KEY_TIMEOUT => return Ok(false),
                KEY_C => {
                    notice(term, "取消...").await;
                    return Ok(false);
                }
                // `(N)` repaints the same question over the new setting; anything the switch
                // does not know is another chance to answer it.
                KEY_NO => {
                    reply_note = !reply_note;
                    continue;
                }
                KEY_CR | KEY_S | KEY_E => {}
                _ => continue,
            }

            break;
        }
    }

    if session.state.is_exiting() {
        return Ok(false);
    }

    let Some(mut content) = data.save(lml::ARTICLE_CONTENT_MAX_LEN - LINE_BUFFER_LEN) else {
        tracing::error!("editor_data_save() error");
        return Ok(false);
    };

    session.state.badwords().mask(&mut content, b'*');

    if let Some(client) = session.state.phpbb_client() {
        // `backend_phpbb_update_article` (`backend_phpbb_article.c:125-151`): the arena row's own
        // `lock` answers with `REFUSED`, the title it sends is the one already stored, and the
        // footer and length figures are leafok's alone.
        let (title, locked) = {
            let board = session.state.board();
            board.article_by_aid(aid).map_or_else(
                || (String::new(), false),
                |article| (article.title.clone(), article.lock),
            )
        };
        let content = String::from_utf8_lossy(&content).into_owned();
        match phpbb::article::update_article(
            &client,
            session.privs.uid,
            aid,
            locked,
            &title,
            &content,
            reply_note,
            &session.hostaddr,
        )
        .await
        {
            phpbb::article::BackendResult::Ok => {}
            phpbb::article::BackendResult::Refused => {
                notice(term, "该主题已锁定，无法编辑").await;
                return Ok(false);
            }
            phpbb::article::BackendResult::Error(err) => {
                backend_failure(term, "修改失败", &err).await;
                return Err(sqlx::Error::protocol(err));
            }
        }
        notice(
            term,
            &format!(
                "修改完成，新内容通常会在{}秒后可见",
                session.state.config().section_list_load_interval
            ),
        )
        .await;
        return Ok(true);
    }

    // `3c13005`: the marker reads the same as the web version's format P, which puts a colon
    // in the UTC offset (`+08:00`, not `+0800`).
    let now = chrono::Local::now();
    let stamp = format!(
        "{} (UTC {})",
        now.format("%Y-%m-%d %H:%M:%S"),
        text::tz_colon(&now.format("%z").to_string())
    );
    let tail = format!("\n--\n※ 作者已于 {stamp} 修改本文※\n");
    // v1.15.0 C writes the footer into the space left in the content buffer
    // (`backend_leafok_article.c:306-308`) and re-reads the length with `strlen`, so a footer
    // that did not fit is simply truncated. The port caps the footer at 1023 bytes and counts
    // the bytes that are really there.
    content.extend_from_slice(&tail.as_bytes()[..tail.len().min(LINE_BUFFER_LEN - 1)]);

    let content_display_length = text::display_width(&content, true, fixed) as i32;

    // `backend_leafok_update_article` (`backend_leafok_article.c:249-380`): v1.15.0 answers a
    // failed write with the red screen instead of only the caller's log line. Its `REFUSED` arm,
    // `该主题已锁定，无法编辑`, cannot fire for leafok, which never returns it.
    let updated = async {
        let mut tx = session.state.db.begin().await?;

        // The modified body is a new row, pointed at the article that already exists (`:599`).
        let new_cid = db::insert_content(&mut tx, aid, &content).await?;
        db::apply_edit(&mut tx, aid, new_cid, content_display_length, reply_note).await?;
        db::log_article_op(&mut tx, aid, session.privs.uid, 'M', &session.hostaddr).await?;

        tx.commit().await
    }
    .await;
    if let Err(e) = updated {
        failure_screen(term, "修改失败").await;
        return Err(e);
    }

    notice(
        term,
        &format!(
            "修改完成，新内容通常会在{}秒后可见",
            session.state.config().section_list_load_interval
        ),
    )
    .await;

    Ok(true)
}

/// `BBS_msg_max_len` (`bbs.h:29`), the size of the reply notification `article_reply` builds.
const MSG_MAX_LEN: usize = 1024;

/// The arena fields `article_reply` quotes from — `aid`, the thread it belongs to, and the
/// three strings that go into the header, the quote banner and the notification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Quoted {
    pub aid: i32,
    pub tid: i32,
    pub title: String,
    pub username: String,
    pub nickname: String,
}

impl From<&Article> for Quoted {
    fn from(article: &Article) -> Self {
        Quoted {
            aid: article.aid,
            tid: article.tid,
            title: article.title.clone(),
            username: article.username.clone(),
            nickname: article.nickname.clone(),
        }
    }
}

/// `article_reply` (`article_post.c:433-734`): a reply to a listed article, with the original
/// quoted into the editor. The thread root is the `tid` when there is one, and that is the
/// article whose `lock` flag refuses the reply (`article_post.c:500-507` via `backend_leafok_article.c:64-65`).
pub async fn article_reply(
    term: &mut Terminal,
    session: &mut Session,
    sid: i16,
    sname: &str,
    stitle: &str,
    target: &Quoted,
) -> Result<bool, sqlx::Error> {
    if !session.privs.checkpriv(sid, S_POST) {
        notice(term, "您没有权限在本版块发表文章\n").await;
        return Ok(false);
    }

    let fixed = term.width_mode();
    let mut title: Vec<u8> = Vec::new();
    let mut title_input = format!("Re: {}", target.title).into_bytes();
    // The prefilled title is cut to what the prompt can show before it is ever drawn (`:744`).
    let split = text::split_line(&title_input, TITLE_INPUT_MAX_LEN, false, fixed);
    title_input.truncate(split.bytes.min(title_input.len()));

    let root_aid = if target.tid == 0 {
        target.aid
    } else {
        target.tid
    };

    // `article_post.c:493-514`: the quoted body is read through `bbs_backend_article_content`
    // with `check_lock = 1` on both backends, but phpbb answers the lock question from the
    // quoted row's own `lock` flag and fetches the body from the worker, while leafok resolves
    // the thread root's; only then comes `bbs_backend_content_to_lml` and the quote render.
    let quoted = match session.state.phpbb_client() {
        Some(client) => {
            let locked = session
                .state
                .board()
                .article_by_aid(target.aid)
                .is_some_and(|article| article.lock);
            match phpbb::article::article_content(&client, target.aid, locked, true).await {
                Ok(post) if post.locked => {
                    notice(term, "该主题谢绝回复").await;
                    return Ok(false);
                }
                Ok(post) => {
                    let lml = backend::content_to_lml(
                        session.state.backend(),
                        &post.text,
                        lml::ARTICLE_CONTENT_MAX_LEN,
                    );
                    crate::compose::quote_render(
                        lml.as_bytes(),
                        lml::ARTICLE_CONTENT_MAX_LEN,
                        fixed,
                    )
                }
                Err(err) => {
                    tracing::error!("Load article content (aid={}) error: {err}", target.aid);
                    return Err(sqlx::Error::protocol(err));
                }
            }
        }
        None => {
            if db::topic_lock(&session.state.db, root_aid).await? {
                notice(term, "该主题谢绝回复").await;
                return Ok(false);
            }

            let Some(row) = db::editable_content(&session.state.db, target.aid, false).await?
            else {
                tracing::error!("Article content not found (aid={})", target.aid);
                return Ok(false);
            };
            // The quote is what a reader would have seen: rendered, then stripped back to text (`886-890`).
            let body = row.content.unwrap_or_default();
            crate::compose::quote_render(body.as_bytes(), lml::ARTICLE_CONTENT_MAX_LEN, fixed)
        }
    };

    // The editor data is built on the first accepted prompt and kept across a title change
    // (`c45218f`): rebuilding it there would throw away what the user already typed.
    let mut data: Option<editor::EditorData> = None;
    let mut sign_id = 0i32;
    // A reply starts with notification off, unlike a new post (`:710` versus `:48`).
    let mut reply_note = false;
    let mut full_quote = false;
    let mut ch: u32 = KEY_T;

    while !session.state.is_exiting() {
        screen::clearscr(term);
        // The three summary lines and the command line sit on the bottom of whatever grid the
        // client has (`659428c`).
        let rows = term.rows() as i32;
        term.moveto_signed(rows - 3, 1);
        term.print(&format!(
            "回复文章于 {stitle}[{sname}] 讨论区, 回复通知: {}, 引用模式: {}",
            if reply_note { "开启" } else { "关闭" },
            if full_quote { "完整" } else { "精简" }
        ));
        term.moveto_signed(rows - 2, 1);
        term.print(&format!(
            "标题: {}",
            if title.is_empty() {
                "[无]".to_string()
            } else {
                String::from_utf8_lossy(&title).into_owned()
            }
        ));
        term.moveto_signed(rows - 1, 1);
        term.print(&format!("使用第 \x1b[1;32m{sign_id}\x1b[m 个签名"));

        if upper(ch) != KEY_T {
            term.print("    按\x1b[1;32m0\x1b[m~\x1b[1;32m3\x1b[m选签名档(0表示不使用)");
            term.moveto_signed(rows, 1);
            if data.is_none() {
                term.print(&format!(
                    "\x1b[1;32mT\x1b[m改标题, \x1b[1;32mC\x1b[m取消, \x1b[1;32mN\x1b[m{}, \x1b[1;32mQ\x1b[m{}, \x1b[1;32mEnter\x1b[m继续: ",
                    if reply_note {
                        "关闭回复通知"
                    } else {
                        "开启回复通知"
                    },
                    if full_quote { "精简引用" } else { "完整引用" }
                ));
            } else {
                // Quote mode cannot change after editing started, or the edited text would be lost.
                term.print(&format!(
                    "\x1b[1;32mT\x1b[m改标题, \x1b[1;32mC\x1b[m取消, \x1b[1;32mN\x1b[m{}, \x1b[1;32mEnter\x1b[m继续: ",
                    if reply_note {
                        "关闭回复通知"
                    } else {
                        "开启回复通知"
                    }
                ));
            }
            if let Err(err) = term.flush().await {
                tracing::error!("io_flush() error: {err}");
            }
            term.reset_input().await;
            ch = 0;
        }

        loop {
            if session.state.is_exiting() {
                break;
            }
            if ch == KEY_RESIZE {
                ch = 0;
                break;
            }

            match upper(ch) {
                KEY_NULL | KEY_TIMEOUT => return Ok(false),
                KEY_CR => {}
                KEY_T => {
                    let buf_len = TITLE_REPLY_BUF_LEN;
                    let (typed, resized) = screen::get_data_ex(
                        term,
                        rows as usize,
                        1,
                        "标题: ",
                        &title_input,
                        buf_len,
                        TITLE_INPUT_MAX_LEN,
                        MAX_USER_IDLE_TIME as u64,
                    )
                    .await;
                    let Some(typed) = typed else {
                        tracing::debug!("get_data(title) timeout");
                        return Ok(false);
                    };
                    title_input = typed;
                    if resized {
                        ch = KEY_T;
                        break;
                    }

                    let start = title_input
                        .iter()
                        .position(|&b| b != b' ')
                        .unwrap_or(title_input.len());
                    let mut end = title_input.len();
                    while end > start && title_input[end - 1] == b' ' {
                        end -= 1;
                    }
                    let trimmed = &title_input[start..end];
                    if !trimmed.is_empty() {
                        let mut masked = trimmed.to_vec();
                        if session.state.badwords().mask(&mut masked, b'*') > 0 {
                            title_input = masked;
                            continue;
                        }
                        title = masked.clone();
                        title_input = masked;
                    }
                    ch = 0;
                }
                KEY_C => {
                    notice(term, "取消...").await;
                    return Ok(false);
                }
                KEY_NO => reply_note = !reply_note,
                KEY_Q => {
                    if data.is_some() {
                        ch = term.read_key_wait(MAX_USER_IDLE_TIME as u64).await;
                        continue;
                    }
                    full_quote = !full_quote;
                }
                KEY_0..=KEY_3 => sign_id = (ch - KEY_0) as i32,
                _ => {
                    ch = term.read_key_wait(MAX_USER_IDLE_TIME as u64).await;
                    continue;
                }
            }

            break;
        }

        if ch != KEY_CR || title.is_empty() {
            continue;
        }

        if data.is_none() {
            // The banner and the quoted lines, every one of them prefixed with `: ` (`982-1016`).
            let quote_label = format!("{} ({})", target.username, target.nickname);
            match crate::compose::quote_build(
                &quoted,
                &quote_label,
                full_quote,
                lml::ARTICLE_CONTENT_MAX_LEN,
                fixed,
            ) {
                Some(content) => {
                    data = Some(editor::EditorData::load(&content, fixed, term.cols()));
                }
                None => {
                    tracing::error!("Format quoted reply error");
                    return Ok(false);
                }
            }
        }

        let data = data.as_mut().expect("created on the first pass");
        match crate::compose::editor_loop(
            term,
            session,
            data,
            "(S)发送, (C)取消, (T)更改标题 or (E)再编辑? [S]: ",
        )
        .await
        {
            crate::compose::Outcome::Title => {
                ch = KEY_T;
                continue;
            }
            crate::compose::Outcome::Send => break,
            crate::compose::Outcome::Cancel | crate::compose::Outcome::Abort => return Ok(false),
        }
    }

    if session.state.is_exiting() {
        return Ok(false);
    }

    let Some(data) = data.as_ref() else {
        return Ok(false);
    };
    let Some(mut content) = data.save(lml::ARTICLE_CONTENT_MAX_LEN) else {
        tracing::error!("editor_data_save() error");
        return Ok(false);
    };

    session.state.badwords().mask(&mut content, b'*');

    if let Some(client) = session.state.phpbb_client() {
        // `article_post.c:687-712`: the reply submit routes to the worker's `reply_post` with the
        // quoted article's `aid`, and the worker owns the signature, the notices and the rows.
        let title = String::from_utf8_lossy(&title).into_owned();
        let content = String::from_utf8_lossy(&content).into_owned();
        let req = phpbb::article::SubmitReq {
            uid: session.privs.uid,
            sid,
            reply_to_aid: target.aid,
            title: &title,
            content: &content,
            sign_id,
            reply_note,
            client_ip: &session.hostaddr,
        };
        if let Err(err) = phpbb::article::submit_article(&client, req).await {
            backend_failure(term, "发送失败", &err).await;
            return Err(sqlx::Error::protocol(err));
        }
    } else {
        // `backend_leafok_submit_article` (`backend_leafok_article.c:128-248`) with `p_reply_to` set:
        // v1.15.0 gives a failed write the red screen before returning `-1`.
        let submitted = async {
            if sign_id > 0 {
                let slot = match sign_id {
                    1 => db::SignSlot::One,
                    2 => db::SignSlot::Two,
                    _ => db::SignSlot::Three,
                };
                if let Some(sign) = session.state.db.signature(session.privs.uid, slot).await? {
                    let tail = format!("\n\n--\n{sign}\n");
                    let room = lml::ARTICLE_CONTENT_MAX_LEN
                        .saturating_sub(1)
                        .saturating_sub(content.len());
                    content.extend_from_slice(&tail.as_bytes()[..tail.len().min(room)]);
                }
            }

            let content_display_length = text::display_width(&content, true, fixed) as i32;

            let mut tx = session.state.db.begin().await?;

            let cid = db::insert_content(&mut tx, 0, &content).await?;

            let row = db::NewArticleRow {
                sid,
                tid: root_aid,
                uid: session.privs.uid,
                username: session.username.clone(),
                nickname: session.nickname.clone(),
                title: String::from_utf8_lossy(&title).into_owned(),
                cid,
                transship: false,
                reply_note,
                exp: session.exp,
                length: content_display_length,
                ip: session.hostaddr.clone(),
            };
            let aid = db::insert_article(&mut tx, &row).await?;

            db::touch_topic(
                &mut tx,
                root_aid,
                session.privs.uid,
                &session.username,
                &session.nickname,
            )
            .await?;
            db::link_content(&mut tx, aid, cid).await?;

            // Both the thread root and the article that was replied to ask to be told, unless they are
            // the reader themself.
            let notice_uids =
                db::reply_notice_uids(&mut tx, target.tid, target.aid, session.privs.uid).await?;
            let message = format!(
                "有人回复了您所发表/回复的文章，快来[article {aid}]看看[/article]《{}》吧！\n",
                String::from_utf8_lossy(&title)
            );
            let message = crate::board::trunc_bytes(&message, MSG_MAX_LEN - 1);
            for to_uid in notice_uids {
                db::insert_message(
                    &mut tx,
                    session.config.sys_id,
                    to_uid,
                    &message,
                    &session.hostaddr,
                )
                .await?;
            }

            if session.privs.checkpriv(sid, S_GETEXP) {
                db::add_exp(&mut tx, session.privs.uid, 3).await?;
            }

            db::log_article_op(&mut tx, aid, session.privs.uid, 'A', &session.hostaddr).await?;

            tx.commit().await
        }
        .await;
        if let Err(e) = submitted {
            failure_screen(term, "发送失败").await;
            return Err(e);
        }
    }

    notice(
        term,
        &format!(
            "发送完成，新文章通常会在{}秒后可见",
            session.state.config().section_list_load_interval
        ),
    )
    .await;

    Ok(true)
}

/// `clearscr(); moveto(1, 1); prints(prompt); iflush();` and the key loop that follows it
/// (`:50-80`). `yes` is the uppercase letter that accepts; `CR`, `ESC`, `N`, a timeout and a
/// hung-up client all refuse, as they do in C.
async fn ask(term: &mut Terminal, session: &Session, prompt: &str, yes: u32) -> bool {
    screen::clearscr(term);
    term.moveto(1, 1);
    term.print(prompt);
    if let Err(err) = term.flush().await {
        tracing::error!("io_flush() error: {err}");
        return false;
    }
    term.reset_input().await;

    loop {
        if session.state.is_exiting() {
            return false;
        }

        let ch = upper(term.read_key_wait(MAX_USER_IDLE_TIME as u64).await);
        if ch == yes {
            return true;
        }
        if matches!(ch, KEY_NULL | KEY_TIMEOUT | KEY_ESC | KEY_CR | KEY_NO) {
            return false;
        }
    }
}

/// The two ASCII members of C's yes/no `switch`, which the `KEY_*` sentinels cannot join in a
/// pattern.
const KEY_CR: u32 = b'\r' as u32;
const KEY_NO: u32 = b'N' as u32;

/// The command letters of [`article_post`]'s two prompts, which like [`KEY_CR`] cannot be
/// written as byte patterns against a `u32` key code.
const KEY_T: u32 = b'T' as u32;
const KEY_E: u32 = b'E' as u32;
const KEY_C: u32 = b'C' as u32;
const KEY_S: u32 = b'S' as u32;
const KEY_Z: u32 = b'Z' as u32;
const KEY_Q: u32 = b'Q' as u32;
const KEY_0: u32 = b'0' as u32;
const KEY_3: u32 = b'3' as u32;

/// `toupper` over a key code: the two ASCII ranges move, everything else — including the
/// `KEY_*` sentinels — is passed through, which is what the C `switch` sees.
fn upper(ch: u32) -> u32 {
    if ch < 0x100 && (b'a'..=b'z').contains(&(ch as u8)) {
        ch - 0x20
    } else {
        ch
    }
}

/// `clearscr(); moveto(1, 1); prints(message); press_any_key();`
async fn notice(term: &mut Terminal, message: &str) {
    screen::clearscr(term);
    term.moveto(1, 1);
    term.print(message);
    if let Err(err) = term.flush().await {
        tracing::error!("io_flush() error: {err}");
    }
    screen::press_any_key(term).await;
}

/// v1.15.0's red failure screen, once per submit path: `clearscr(); moveto(1, 1);` and
/// `\033[1;31m发送失败\033[m` / `修改失败` / `删除失败`, with a `: %s` tail only when the
/// backend filled its error buffer — which leafok never does (`backend_leafok_article.c:244`).
async fn failure_screen(term: &mut Terminal, message: &str) {
    notice(term, &format!("\x1b[1;31m{message}\x1b[m")).await;
}

/// The same red screen with the phpBB worker's text appended — C prints `发送失败: %s` only
/// when the backend filled its error buffer (`article_del.c:99-104`, `article_post.c:243-249`).
async fn backend_failure(term: &mut Terminal, message: &str, err: &str) {
    if err.is_empty() {
        failure_screen(term, message).await;
    } else {
        failure_screen(term, &format!("{message}: {err}")).await;
    }
}

#[cfg(test)]
#[path = "../tests/test_post.rs"]
mod tests;
