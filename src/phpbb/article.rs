/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2026-2027 Ling YE <leaflet@leafok.com> */
//! phpBB article operations.
//!
//! Mirrors `utils/phpbb/backend_phpbb_article.c`. C reads `BBS_priv.uid` and
//! `hostaddr_client` from globals; the port threads them through the arguments, and the
//! shared backend handle (`bbs_backend_phpbb_get_shared`) is the caller's
//! [`crate::state::AppState::phpbb`] client passed in.

use crate::phpbb::client::PhpbbClient;
use crate::phpbb::text::post_text_to_bbcode;

/// `BBS_BACKEND_URL_MAX_LEN` (`include/backend.h:27`), the attachment URL buffer.
pub const URL_MAX_LEN: usize = 1024;

/// The `BBS_BACKEND_RESULT_*` codes (`include/backend.h:19-22`) the write operations
/// return; the phpBB backend only ever yields OK, REFUSED (an edit of a locked post) and
/// ERROR with the worker text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BackendResult {
    Ok,
    Refused,
    Error(String),
}

/// What `backend_phpbb_article_content` (`backend_phpbb_article.c:24-75`) writes back through its out
/// parameters: `buf` is the BBCode of the post body, `reply_note` the fetched flag, and
/// `locked` set when `check_lock` refused a locked article (empty text, not an error).
#[derive(Debug, Clone, Default)]
pub struct ArticleContent {
    pub text: String,
    pub reply_note: bool,
    pub locked: bool,
}

/// `backend_phpbb_article_content` (`backend_phpbb_article.c:24-75`).
pub async fn article_content(
    client: &PhpbbClient,
    aid: i32,
    article_locked: bool,
    check_lock: bool,
) -> Result<ArticleContent, String> {
    let mut out = ArticleContent::default();
    if check_lock && article_locked {
        out.locked = true;
        return Ok(out);
    }
    let post = match client.fetch(aid as i64).await {
        Ok(post) => post,
        Err(err) => {
            tracing::error!("phpBB fetch article aid={aid} error: {err}");
            return Err(err);
        }
    };
    out.reply_note = post.reply_note != 0;
    // C hands NULL content to the converter as "" (`:72`); an absent message is already
    // the empty string on the struct.
    out.text = post_text_to_bbcode(&post.content);
    Ok(out)
}

/// The fields of `BBS_ARTICLE_SUBMIT_REQ` (`src/post.c`) the phpBB submit path reads.
pub struct SubmitReq<'a> {
    pub uid: i32,
    pub sid: i16,
    /// `p_reply_to`: a non-zero `aid` routes the write to `reply_post`.
    pub reply_to_aid: i32,
    pub title: &'a str,
    pub content: &'a str,
    pub sign_id: i32,
    pub reply_note: bool,
    pub client_ip: &'a str,
}

/// `backend_phpbb_submit_article` (`backend_phpbb_article.c:77-123`): the new post id becomes the article aid
/// on success; the `String` is the `p_req->error` text.
pub async fn submit_article(client: &PhpbbClient, req: SubmitReq<'_>) -> Result<i64, String> {
    let result = if req.reply_to_aid != 0 {
        client
            .reply_post(
                req.uid,
                req.reply_to_aid as i64,
                req.title,
                req.content,
                req.sign_id,
                i32::from(req.reply_note),
                req.client_ip,
            )
            .await
    } else {
        client
            .post(
                req.uid,
                req.sid as i64,
                req.title,
                req.content,
                req.sign_id,
                i32::from(req.reply_note),
                req.client_ip,
            )
            .await
    };
    match result {
        Ok(result) => Ok(result.post_id),
        Err(err) => Err(err),
    }
}

/// `backend_phpbb_update_article` (`backend_phpbb_article.c:125-151`).
pub async fn update_article(
    client: &PhpbbClient,
    uid: i32,
    aid: i32,
    locked: bool,
    title: &str,
    content: &str,
    reply_note: bool,
    client_ip: &str,
) -> BackendResult {
    if locked {
        return BackendResult::Refused;
    }
    match client
        .edit(
            uid,
            aid as i64,
            title,
            content,
            i32::from(reply_note),
            client_ip,
        )
        .await
    {
        Ok(_) => BackendResult::Ok,
        Err(err) => BackendResult::Error(err),
    }
}

/// `backend_phpbb_delete_article` (`backend_phpbb_article.c:153-173`): C always passes an empty reason.
pub async fn delete_article(
    client: &PhpbbClient,
    uid: i32,
    aid: i32,
    client_ip: &str,
) -> BackendResult {
    match client.delete(uid, aid as i64, "", client_ip).await {
        Ok(_) => BackendResult::Ok,
        Err(err) => BackendResult::Error(err),
    }
}

/// `backend_phpbb_attachment_url` (`backend_phpbb_article.c:175-207`): `"%s/download/file.php?id=%d"` over the
/// cached board URL, refused (and cleared) when it will not fit the caller's buffer.
pub async fn attachment_url(client: &PhpbbClient, file_aid: i32) -> Option<String> {
    let board_url = match client.board_url().await {
        Ok(url) => url,
        Err(err) => {
            tracing::error!("phpBB board URL error: {err}");
            return None;
        }
    };
    let url = format!("{board_url}/download/file.php?id={file_aid}");
    // C tests `n >= buf_size`, i.e. the NUL must fit inside the 1024-byte buffer.
    if url.len() >= URL_MAX_LEN {
        tracing::error!("Attachment URL buffer too small");
        return None;
    }
    Some(url)
}
