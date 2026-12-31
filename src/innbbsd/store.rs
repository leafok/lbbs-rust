/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `innbbsd_store.c`: shared article ingestion for the passive listener and the active pull:
//! header interpretation, charset conversion, `article_store` writes and the `innd_log` /
//! `innd_conf` bookkeeping.

use sqlx::{MySqlPool, Row};

use super::nntp;
use super::{
    DECODED_BUF_LEN, FROM_NICK_BUF_LEN, FROM_USER_BUF_LEN, GROUP_BATCH, HEAD_LINE_MAX,
    HEADER_BUF_LEN, INGEST_CHARSET, INGEST_EMPTY, INGEST_NOCANCEL, INGEST_NOGROUP, INGEST_OK,
    INGEST_SELF, INGEST_STORAGE, INGEST_TOOLONG, MSG_ID_MAX_LEN,
};

/// The `BBS_*` values the store reads, snapshotted from the daemon's configuration.
#[derive(Debug, Clone)]
pub struct BridgeEnv {
    pub bbs_id: String,
    pub bbs_name: String,
    pub bbs_server: String,
    pub bbs_sys_id: i32,
    pub innd_uid: i32,
}

/// One `article_store_req` (`article_store.h:25-46`) for `article_store_write` (`:57`).
pub struct StoreReq<'a> {
    pub sid: i32,
    pub tid: i32,
    pub parent_tid: i32,
    pub parent_aid: i32,
    pub uid: i32,
    pub sys_id: i32,
    pub username: &'a str,
    pub nickname: &'a str,
    pub title: &'a str,
    pub content: &'a [u8],
    pub transship: i32,
    pub sub_ip: &'a str,
    pub reply_note: i32,
    pub exp_snapshot: i32,
    pub icon: i32,
    pub exp_delta: i32,
    pub sub_epoch: i64,
    pub notify: i32,
}

/// `last_msgid` (`innbbsd_store.c:27-55`): the last `<...>` in a References value, brackets kept.
fn last_msgid(refs: &str) -> Option<String> {
    let b = refs.as_bytes();
    let mut last_open: Option<usize> = None;
    let mut last_close: Option<usize> = None;
    for (i, &c) in b.iter().enumerate() {
        if c == b'<' {
            last_open = Some(i);
        } else if c == b'>'
            && let Some(o) = last_open
            && o < i
        {
            last_close = Some(i);
        }
    }
    match (last_open, last_close) {
        (Some(o), Some(c)) if c > o + 1 => {
            let s = &refs[o..=c];
            if s.len() < HEAD_LINE_MAX {
                Some(s.to_string())
            } else {
                None
            }
        }
        _ => None,
    }
}

/// `parse_from` (`innbbsd_store.c:57-127`): the local part of a From value becomes the user name,
/// the display name (or the parenthesised comment, or the user name) the nickname.
fn parse_from(from: &str, ucap: usize, ncap: usize) -> (String, String) {
    let b = from.as_bytes();
    let lt = from.find('<');
    let gt = lt.and_then(|l| from[l + 1..].find('>').map(|g| l + 1 + g));
    let (local, local_end, disp) = match (lt, gt) {
        (Some(l), Some(g)) if g > l + 1 => {
            let local = l + 1;
            let region = &b[local..g];
            let local_end = region
                .iter()
                .position(|&c| c == b'@')
                .map(|at| local + at)
                .unwrap_or(g);
            (local, local_end, Some((0usize, l)))
        }
        _ => {
            let at = from.find('@');
            let local_end = at.unwrap_or(from.len());
            (0usize, local_end, None)
        }
    };
    let mut ls = local;
    let mut le = local_end;
    while ls < le && (b[ls] == b' ' || b[ls] == b'\t') {
        ls += 1;
    }
    while le > ls && (b[le - 1] == b' ' || b[le - 1] == b'\t') {
        le -= 1;
    }
    let n = (le - ls).min(ucap.saturating_sub(1));
    let user = String::from_utf8_lossy(&b[ls..ls + n]).into_owned();

    if let Some((mut ds, mut de)) = disp {
        while ds < de && (b[ds] == b' ' || b[ds] == b'\t') {
            ds += 1;
        }
        while de > ds && (b[de - 1] == b' ' || b[de - 1] == b'\t') {
            de -= 1;
        }
        let len = de - ds;
        if len > 0 && len < ncap {
            return (user, String::from_utf8_lossy(&b[ds..de]).into_owned());
        }
    }
    if let Some(lpar) = from.find('(')
        && let Some(rpar) = from[lpar + 1..].find(')').map(|r| lpar + 1 + r)
        && rpar > lpar + 1
    {
        let len = (rpar - lpar - 1).min(ncap.saturating_sub(1));
        return (
            user,
            String::from_utf8_lossy(&b[lpar + 1..lpar + 1 + len]).into_owned(),
        );
    }
    let nick = user
        .chars()
        .take(ncap.saturating_sub(1))
        .collect::<String>();
    (user, nick)
}

/// `innbbsd_log_has_msg_id` (`innbbsd_store.c:129-163`): is this Message-ID already logged for
/// this peer?
pub async fn log_has_msg_id(
    pool: &MySqlPool,
    server: &str,
    msg_id: &str,
) -> Result<bool, sqlx::Error> {
    let row = sqlx::query("SELECT 1 FROM innd_log WHERE server = ? AND msg_id = ? LIMIT 1")
        .bind(server)
        .bind(msg_id)
        .fetch_optional(pool)
        .await?;
    Ok(row.is_some())
}

/// `resolve_parent` (`innbbsd_store.c:165-243`): the parent article from the last References
/// entry, else the topic whose title is this subject without its "Re: " prefix.
async fn resolve_parent(
    pool: &MySqlPool,
    sid: i32,
    subject: &str,
    refs: &str,
) -> Result<(i32, i32), sqlx::Error> {
    if let Some(msg_id) = last_msgid(refs) {
        let row = sqlx::query(
            "SELECT l.AID, b.TID FROM innd_log l INNER JOIN bbs b ON b.AID = l.AID \
             WHERE l.msg_id = ? AND l.dir = 'I' LIMIT 1",
        )
        .bind(&msg_id)
        .fetch_optional(pool)
        .await?;
        if let Some(row) = row {
            let parent_aid: i64 = row.try_get(0)?;
            let root: Option<i64> = row.try_get(1).ok();
            let tid = match root {
                Some(t) if t != 0 => t as i32,
                _ => parent_aid as i32,
            };
            return Ok((tid, parent_aid as i32));
        }
    }
    if !subject.starts_with("Re: ") {
        return Ok((0, 0));
    }
    let title = &subject[4..];
    let row = sqlx::query(
        "SELECT AID, TID FROM bbs WHERE SID = ? AND TID = 0 AND visible \
         AND title = ? ORDER BY AID DESC LIMIT 1",
    )
    .bind(sid)
    .bind(title)
    .fetch_optional(pool)
    .await?;
    if let Some(row) = row {
        let parent_aid: i64 = row.try_get(0)?;
        let root: Option<i64> = row.try_get(1).ok();
        let tid = match root {
            Some(t) if t != 0 => t as i32,
            _ => parent_aid as i32,
        };
        return Ok((tid, parent_aid as i32));
    }
    Ok((0, 0))
}

/// `cancel_article` (`innbbsd_store.c:245-370`): hide the article a `cancel` control message
/// names, decrement its topic's reply count and write the op-log row.
async fn cancel_article(
    pool: &MySqlPool,
    env: &BridgeEnv,
    peer_ip: &str,
    peer_server: &str,
    control: &str,
) -> Result<i32, sqlx::Error> {
    let Some(id) = control.find('<') else {
        return Ok(INGEST_NOCANCEL);
    };
    let msg_id = &control[id..];
    let Some(row) = sqlx::query(
        "SELECT AID FROM innd_log WHERE msg_id = ? AND server = ? \
         AND dir = 'I' AND AID <> 0 LIMIT 1",
    )
    .bind(msg_id)
    .bind(peer_server)
    .fetch_optional(pool)
    .await?
    else {
        return Ok(INGEST_NOCANCEL);
    };
    let aid: i64 = row.try_get::<Option<i64>, _>(0).ok().flatten().unwrap_or(0);
    if aid == 0 {
        return Ok(INGEST_NOCANCEL);
    }
    let state = sqlx::query("SELECT TID, visible FROM bbs WHERE AID = ?")
        .bind(aid)
        .fetch_optional(pool)
        .await?;
    let (tid, already_hidden) = match state {
        Some(r) => {
            let t: Option<i64> = r.try_get(0).ok();
            let v: Option<u8> = r.try_get(1).ok();
            (t.unwrap_or(0), v == Some(0))
        }
        None => (0, false),
    };
    if already_hidden {
        // A second cancel is a no-op.
        return Ok(INGEST_OK);
    }
    sqlx::query("UPDATE bbs SET visible = 0, m_del = 0 WHERE AID = ?")
        .bind(aid)
        .execute(pool)
        .await?;
    if tid != 0 {
        let _ = sqlx::query("UPDATE bbs SET reply_count = reply_count - 1 WHERE AID = ?")
            .bind(tid)
            .execute(pool)
            .await;
    }
    let _ = sqlx::query(
        "INSERT INTO bbs_article_op(AID, UID, type, op_dt, op_ip) VALUES(?, ?, 'D', NOW(), ?)",
    )
    .bind(aid)
    .bind(env.innd_uid)
    .bind(peer_ip)
    .execute(pool)
    .await;
    Ok(INGEST_OK)
}

/// `collect_groups` (`innbbsd_store.c:408-493`): the enabled `innd_conf` rows that receive
/// articles for this peer and newsgroup list.
async fn collect_groups(
    pool: &MySqlPool,
    newsgroups: &str,
    server: &str,
) -> Result<Vec<(i32, i32)>, sqlx::Error> {
    let mut names: Vec<&str> = Vec::new();
    for tok in newsgroups.split(',') {
        let t = tok.trim_matches([' ', '\t']);
        if !t.is_empty() {
            names.push(t);
        }
    }
    if names.is_empty() {
        tracing::info!(
            "passive: empty group list in [{}]",
            &newsgroups[..newsgroups.len().min(80)]
        );
        return Ok(Vec::new());
    }
    let mut qb = sqlx::QueryBuilder::<sqlx::MySql>::new(
        "SELECT ID, SID FROM innd_conf WHERE `in` = 1 AND server = ",
    );
    qb.push_bind(server).push(" AND newsgroup IN (");
    let mut sep = qb.separated(", ");
    for n in &names {
        sep.push_bind(*n);
    }
    sep.push_unseparated(") ORDER BY ID");
    let rows = qb.build().fetch_all(pool).await?;
    let mut out = Vec::new();
    for row in rows {
        let id: i64 = row.try_get::<Option<u32>, _>(0).ok().flatten().unwrap_or(0) as i64;
        let sid: i64 = row.try_get(1).unwrap_or(0);
        if id != 0 {
            out.push((id as i32, sid as i32));
        }
    }
    Ok(out)
}

/// `article_store_write` (`article_store.c:36-402`): the whole write transaction.
pub async fn store_write(pool: &MySqlPool, req: &StoreReq<'_>) -> Result<(i32, i32), sqlx::Error> {
    let username_len = crate::text::utf8_prefix(req.username.as_bytes(), 20);
    let nickname_len = crate::text::utf8_prefix(req.nickname.as_bytes(), 20);
    let title_len = crate::text::utf8_prefix(req.title.as_bytes(), 80);
    let ip_len = req.sub_ip.len().min(45);
    let username = &req.username.as_bytes()[..username_len];
    let nickname = &req.nickname.as_bytes()[..nickname_len];
    let title = &req.title.as_bytes()[..title_len];
    let ip = &req.sub_ip.as_bytes()[..ip_len];
    let content_display_length = crate::text::display_width(req.content, true, true) as i32;

    let mut tx = pool.begin().await?;

    // Add content
    let cid: i32 = sqlx::query("INSERT INTO bbs_content(AID, content) VALUES(0, ?)")
        .bind(req.content)
        .execute(&mut *tx)
        .await?
        .last_insert_id() as i32;

    // Add article
    let aid: i32 = if req.sub_epoch > 0 {
        sqlx::query(
            "INSERT INTO bbs(SID, TID, UID, username, nickname, title, CID, transship, \
             sub_dt, sub_ip, reply_note, exp, last_reply_dt, icon, length) \
             VALUES(?, ?, ?, ?, ?, ?, ?, ?, FROM_UNIXTIME(?), ?, ?, ?, FROM_UNIXTIME(?), ?, ?)",
        )
        .bind(req.sid)
        .bind(req.tid)
        .bind(req.uid)
        .bind(username)
        .bind(nickname)
        .bind(title)
        .bind(cid)
        .bind(req.transship)
        .bind(req.sub_epoch)
        .bind(ip)
        .bind(req.reply_note)
        .bind(req.exp_snapshot)
        .bind(req.sub_epoch)
        .bind(req.icon)
        .bind(content_display_length)
        .execute(&mut *tx)
        .await?
        .last_insert_id() as i32
    } else {
        sqlx::query(
            "INSERT INTO bbs(SID, TID, UID, username, nickname, title, CID, transship, \
             sub_dt, sub_ip, reply_note, exp, last_reply_dt, icon, length) \
             VALUES(?, ?, ?, ?, ?, ?, ?, ?, NOW(), ?, ?, ?, NOW(), ?, ?)",
        )
        .bind(req.sid)
        .bind(req.tid)
        .bind(req.uid)
        .bind(username)
        .bind(nickname)
        .bind(title)
        .bind(cid)
        .bind(req.transship)
        .bind(ip)
        .bind(req.reply_note)
        .bind(req.exp_snapshot)
        .bind(req.icon)
        .bind(content_display_length)
        .execute(&mut *tx)
        .await?
        .last_insert_id() as i32
    };

    // Update topic article
    if req.tid != 0 {
        if req.sub_epoch > 0 {
            sqlx::query(
                "UPDATE bbs SET reply_count = reply_count + 1, last_reply_dt = FROM_UNIXTIME(?), \
                 last_reply_UID = ?, last_reply_username = ?, last_reply_nickname = ? WHERE AID = ?",
            )
            .bind(req.sub_epoch)
            .bind(req.uid)
            .bind(username)
            .bind(nickname)
            .bind(req.tid)
            .execute(&mut *tx)
            .await?;
        } else {
            sqlx::query(
                "UPDATE bbs SET reply_count = reply_count + 1, last_reply_dt = NOW(), \
                 last_reply_UID = ?, last_reply_username = ?, last_reply_nickname = ? WHERE AID = ?",
            )
            .bind(req.uid)
            .bind(username)
            .bind(nickname)
            .bind(req.tid)
            .execute(&mut *tx)
            .await?;
        }
    }

    // Link content to article
    sqlx::query("UPDATE bbs_content SET AID = ? WHERE CID = ?")
        .bind(aid)
        .bind(cid)
        .execute(&mut *tx)
        .await?;

    // Notify the authors of the topic / article which is replyed.
    if req.notify != 0 && req.tid != 0 {
        let uids = sqlx::query(
            "SELECT DISTINCT UID FROM bbs WHERE (AID = ? OR AID = ?) \
             AND visible AND reply_note AND UID <> ?",
        )
        .bind(req.parent_tid)
        .bind(req.parent_aid)
        .bind(req.uid)
        .fetch_all(&mut *tx)
        .await?;
        for row in uids {
            let Some(to_uid) = row.try_get::<Option<i64>, _>(0).ok().flatten() else {
                continue;
            };
            // `BBS_msg_max_len` is 1024 (`bbs.h`); C truncates through a snprintf into that
            // buffer, so the bound is one byte short of it.
            let message = crate::board::trunc_bytes(
                &format!(
                    "有人回复了您所发表/回复的文章，快来[article {aid}]看看[/article]《{}》吧！\n",
                    req.title
                ),
                1023,
            );
            sqlx::query(
                "INSERT INTO bbs_msg(fromUID, toUID, content, send_dt, send_ip) \
                 VALUES(?, ?, ?, NOW(), ?)",
            )
            .bind(req.sys_id)
            .bind(to_uid)
            .bind(message.as_bytes())
            .bind(ip)
            .execute(&mut *tx)
            .await?;
        }
    }

    // Add exp
    if req.exp_delta > 0 {
        sqlx::query("UPDATE user_pubinfo SET exp = exp + ? WHERE UID = ?")
            .bind(req.exp_delta)
            .bind(req.uid)
            .execute(&mut *tx)
            .await?;
    }

    // Add log
    sqlx::query(
        "INSERT INTO bbs_article_op(AID, UID, type, op_dt, op_ip) VALUES(?, ?, 'A', NOW(), ?)",
    )
    .bind(aid)
    .bind(req.uid)
    .bind(ip)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok((aid, cid))
}

/// `innbbsd_ingest` (`innbbsd_store.c:441-783`): store one received article, returning one of the
/// `INGEST_*` codes. It never formats a protocol reply.
pub async fn ingest(
    env: &BridgeEnv,
    pool: &MySqlPool,
    peer_ip: &str,
    peer_server: &str,
    block: &[u8],
    fallback_msgid: Option<&str>,
) -> i32 {
    let Some((head_len, body_off)) = nntp::split_head_body(block) else {
        return INGEST_EMPTY;
    };
    let head = &block[..head_len];

    let get = |name: &str| -> String {
        nntp::header_get(head, name)
            .ok()
            .flatten()
            .map(|v| String::from_utf8_lossy(&v).into_owned())
            .unwrap_or_default()
    };
    let newsgroups = get("Newsgroups");
    let path = get("Path");
    let org = get("Organization");
    let from = get("From");
    let subject = get("Subject");
    let control = get("Control");
    let refs = get("References");
    let ctype = get("Content-Type");
    let date_hdr = get("Date");
    let mut msg_id = get("Message-ID");

    // The IHAVE argument is authoritative when the caller has one; the header is the fallback for
    // the pull path.
    if let Some(fb) = fallback_msgid
        && !fb.is_empty()
    {
        msg_id = fb.to_string();
    }
    if msg_id.is_empty() {
        return INGEST_EMPTY;
    }
    if msg_id.len() > MSG_ID_MAX_LEN {
        return INGEST_TOOLONG;
    }

    let from_dec = nntp::decode_header(from.as_bytes(), DECODED_BUF_LEN)
        .map(|v| String::from_utf8_lossy(&v).into_owned());
    let from_use = from_dec.as_deref().unwrap_or(&from);
    let subject_dec = nntp::decode_header(subject.as_bytes(), DECODED_BUF_LEN)
        .map(|v| String::from_utf8_lossy(&v).into_owned());
    let subject_use = subject_dec.as_deref().unwrap_or(&subject);
    let title_len = crate::text::utf8_prefix(subject_use.as_bytes(), 80);
    let title_use = &subject_use.as_bytes()[..title_len];
    let title_use_lossy = String::from_utf8_lossy(title_use).into_owned();

    if !env.bbs_name.is_empty() && org == env.bbs_name {
        return INGEST_SELF;
    }
    if !env.bbs_id.is_empty() && path.len() >= env.bbs_id.len() && path.ends_with(&env.bbs_id) {
        return INGEST_SELF;
    }

    // Duplicate Message-ID for this peer or local article echoed by the feed
    match log_has_msg_id(pool, peer_server, &msg_id).await {
        Ok(true) => return INGEST_SELF,
        Ok(false) => {}
        Err(_) => return INGEST_STORAGE,
    }

    if control.len() >= 6 && control[..6].eq_ignore_ascii_case("cancel") {
        return match cancel_article(pool, env, peer_ip, peer_server, &control).await {
            Ok(code) => code,
            Err(_) => INGEST_STORAGE,
        };
    }
    if control.len() >= 11 && control[..11].eq_ignore_ascii_case("checkgroups") {
        // The hierarchy description is not ours to act on; acknowledge and drop.
        return INGEST_OK;
    }

    let groups = collect_groups(pool, &newsgroups, peer_server)
        .await
        .unwrap_or_default();
    if groups.is_empty() {
        tracing::info!("passive: no allowed newsgroup in [{newsgroups}]");
        return INGEST_NOGROUP;
    }
    let groups = &groups[..groups.len().min(GROUP_BATCH)];

    let body_raw = &block[body_off..];
    let Some(mut body) = nntp::unstuff_body(body_raw, body_raw.len() + 1) else {
        return INGEST_STORAGE;
    };

    if let Some(charset) = nntp::content_charset(ctype.as_bytes()) {
        match nntp::to_utf8(&body, &charset) {
            Ok(conv) => body = conv,
            Err(()) => {
                tracing::error!("passive: cannot convert body from charset [{charset}]");
                return INGEST_CHARSET;
            }
        }
    }

    let (username, nickname) = parse_from(from_use, FROM_USER_BUF_LEN, FROM_NICK_BUF_LEN);

    let mut header = format!(
        "[nolml]发信人：{from_use}，信区：{newsgroups}\n标  题：{subject_use}\n发信站：{org}\n转信站：{}!{path}\n\n",
        env.bbs_id
    );
    if header.len() >= HEADER_BUF_LEN {
        header.truncate(HEADER_BUF_LEN - 1);
    }
    let mut content = header.into_bytes();
    content.extend_from_slice(&body);
    let content_len = content.len();

    for (conf_id, sid) in groups {
        let (tid, parent_aid) = resolve_parent(pool, *sid, subject_use, &refs)
            .await
            .unwrap_or_default();
        let mut sub_epoch = 0i64;
        if !date_hdr.is_empty()
            && let Some(epoch) = nntp::parse_date(&date_hdr)
            && epoch > 0
        {
            sub_epoch = epoch;
        }
        let req = StoreReq {
            sid: *sid,
            tid,
            parent_tid: 0,
            parent_aid,
            uid: env.innd_uid,
            sys_id: env.bbs_sys_id,
            username: &username,
            nickname: &nickname,
            title: &title_use_lossy,
            content: &content[..content_len],
            transship: 1,
            sub_ip: peer_ip,
            reply_note: 1,
            exp_snapshot: 0,
            icon: 1,
            exp_delta: 0,
            sub_epoch,
            notify: i32::from(tid != 0),
        };
        let (aid, _cid) = match store_write(pool, &req).await {
            Ok(v) => v,
            Err(_) => {
                tracing::error!("passive: article_store_write() error");
                return INGEST_STORAGE;
            }
        };

        let res = sqlx::query(
            "INSERT INTO innd_log (msg_id, SID, server, AID, dir, code, attempts, dt) \
             VALUES (?, ?, ?, ?, 'I', 0, 0, NOW()) \
             ON DUPLICATE KEY UPDATE AID = VALUES(AID)",
        )
        .bind(&msg_id)
        .bind(*sid)
        .bind(peer_server)
        .bind(aid)
        .execute(pool)
        .await;
        if res.is_err() {
            return INGEST_STORAGE;
        }
        let _ =
            sqlx::query("UPDATE innd_conf SET last_in_msg_id = ?, last_in_dt = NOW() WHERE ID = ?")
                .bind(&msg_id)
                .bind(*conf_id)
                .execute(pool)
                .await;
    }
    INGEST_OK
}
