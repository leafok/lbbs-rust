/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `innbbsd.c`: the active round — register op-log events, send the pending outbound queue to the
//! upstream server, keep the watermark and retry budget, and pull the subscribed groups.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sqlx::{MySqlPool, Row};
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

use super::nntp;
use super::store::{self, BridgeEnv};
use super::{
    BridgeConfig, GROUP_BATCH, HEAD_LINE_MAX, INGEST_NOGROUP, INGEST_OK, INGEST_SELF,
    MSG_ID_MAX_LEN, OUT_BATCH, PULL_BATCH, RETRY_MAX, ROUND_BUDGET_SEC, SCAN_BATCH,
};

static WATERMARK_CHECKED: AtomicBool = AtomicBool::new(false);

struct Pending {
    id: i32,
    msg_id: String,
    server: String,
    newsgroup: String,
    aid: i32,
    sid: i32,
    tid: i32,
    is_cancel: bool,
}

struct PeerConf {
    server: String,
    ip: String,
    port: u16,
    use_post: bool,
    use_ihave: bool,
}

type Rdr = BufReader<tokio::net::tcp::OwnedReadHalf>;

async fn send_all(wr: &mut tokio::net::tcp::OwnedWriteHalf, data: &[u8]) -> bool {
    wr.write_all(data).await.is_ok() && wr.flush().await.is_ok()
}

/// `read_line`: one CRLF-terminated line (or up to cap bytes).
async fn read_line(rd: &mut Rdr, cap: usize) -> Option<String> {
    let mut line: Vec<u8> = Vec::new();
    loop {
        let mut c = [0u8; 1];
        match rd.read(&mut c).await {
            Ok(0) | Err(_) => return None,
            Ok(_) => {
                line.push(c[0]);
                if c[0] == b'\n' || line.len() + 1 >= cap {
                    break;
                }
            }
        }
    }
    Some(String::from_utf8_lossy(&line).into_owned())
}

async fn read_code(rd: &mut Rdr) -> i32 {
    match read_line(rd, HEAD_LINE_MAX + 2).await {
        Some(line) => nntp::parse_code(line.as_bytes()),
        None => -1,
    }
}

async fn expect_code(rd: &mut Rdr, expected: i32) -> bool {
    read_code(rd).await == expected
}

/// `read_block`: lines until ".\r\n", the leading dot of a stuffed line dropped.
async fn read_block(rd: &mut Rdr, cap: usize) -> Option<Vec<u8>> {
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let line = read_line(rd, HEAD_LINE_MAX + 2).await?;
        if line == ".\r\n" {
            break;
        }
        let src = line.strip_prefix('.').unwrap_or(line.as_str());
        if buf.len() + src.len() > cap {
            return None;
        }
        buf.extend_from_slice(src.as_bytes());
    }
    Some(buf)
}

async fn connect(cfg: &BridgeConfig, host: &str, port: u16) -> Option<TcpStream> {
    let addr = format!("{host}:{port}");
    match tokio::time::timeout(Duration::from_secs(cfg.timeout), TcpStream::connect(&addr)).await {
        Ok(Ok(stream)) => Some(stream),
        _ => {
            tracing::error!("outbound: connect({addr}) error");
            None
        }
    }
}

fn sanitize_header(s: &str) -> String {
    s.chars()
        .map(|c| if c == '\r' || c == '\n' { ' ' } else { c })
        .collect()
}

fn mask_last_two_octets(ip: &str) -> String {
    let mut dots = 0;
    for (i, c) in ip.char_indices() {
        if c == '.' {
            dots += 1;
            if dots == 2 {
                return format!("{}.*", &ip[..i]);
            }
        }
    }
    ip.to_string()
}

async fn state_get_watermark(pool: &MySqlPool) -> i64 {
    let existing = sqlx::query("SELECT 1 FROM innd_state WHERE ID = 1")
        .fetch_optional(pool)
        .await;
    if let Ok(None) = existing {
        let _ = sqlx::query("INSERT IGNORE INTO innd_state (ID, last_op_mid) VALUES (1, 0)")
            .execute(pool)
            .await;
    }
    sqlx::query("SELECT last_op_mid FROM innd_state WHERE ID = 1")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .and_then(|r| r.try_get::<Option<u32>, _>(0).ok().flatten())
        .map(i64::from)
        .unwrap_or(0)
}

async fn state_set_watermark(pool: &MySqlPool, mid: i64) {
    let _ = sqlx::query("UPDATE innd_state SET last_op_mid = ? WHERE ID = 1")
        .bind(mid)
        .execute(pool)
        .await;
}

async fn check_watermark_hole(pool: &MySqlPool, last: &mut i64) {
    if WATERMARK_CHECKED.swap(true, Ordering::SeqCst) {
        return;
    }
    let first: i64 = sqlx::query("SELECT MIN(MID) FROM bbs_article_op")
        .fetch_optional(pool)
        .await
        .ok()
        .flatten()
        .and_then(|r| r.try_get::<Option<i64>, _>(0).ok().flatten())
        .unwrap_or(0);
    if first > 0 && *last > 0 && *last + 1 < first {
        tracing::error!(
            "outbound: op-log prefix cleaned ({} < {}); jumping the watermark",
            *last,
            first
        );
        *last = first - 1;
        state_set_watermark(pool, *last).await;
    }
}

/// `load_peers`: the enabled outbound peers; with none, the scalar settings act as one peer with
/// an empty server name.
async fn load_peers(pool: &MySqlPool, cfg: &BridgeConfig) -> Vec<PeerConf> {
    let mut out: Vec<PeerConf> = Vec::new();
    if let Ok(rows) = sqlx::query(
        "SELECT server, ip, port, use_post, use_ihave FROM innd_access \
         WHERE enable = 1 AND (use_post = 1 OR use_ihave = 1) ORDER BY ID",
    )
    .fetch_all(pool)
    .await
    {
        for row in rows {
            let server: Option<String> = row.try_get(0).ok().flatten();
            let ip: Option<String> = row.try_get(1).ok().flatten();
            let port: Option<u16> = row.try_get(2).ok().flatten();
            let use_post: Option<u8> = row.try_get(3).ok().flatten();
            let use_ihave: Option<u8> = row.try_get(4).ok().flatten();
            out.push(PeerConf {
                server: server.unwrap_or_default(),
                ip: ip.unwrap_or_default(),
                port: port.unwrap_or(0),
                use_post: use_post.unwrap_or(0) != 0,
                use_ihave: use_ihave.unwrap_or(0) != 0,
            });
        }
    }
    if out.is_empty() && !cfg.news_server.is_empty() {
        out.push(PeerConf {
            server: String::new(),
            ip: cfg.news_server.clone(),
            port: cfg.news_port,
            use_post: true,
            use_ihave: cfg.out_ihave,
        });
    }
    for p in out.iter_mut() {
        if p.port == 0 {
            p.port = cfg.news_port;
        }
    }
    out
}

async fn find_peer(pool: &MySqlPool, cfg: &BridgeConfig, server: &str) -> Option<PeerConf> {
    if let Ok(Some(row)) = sqlx::query(
        "SELECT server, ip, port, use_post, use_ihave FROM innd_access \
         WHERE server = ? AND enable = 1 AND (use_post = 1 OR use_ihave = 1) LIMIT 1",
    )
    .bind(server)
    .fetch_optional(pool)
    .await
    {
        let s: Option<String> = row.try_get(0).ok().flatten();
        let ip: Option<String> = row.try_get(1).ok().flatten();
        let port: Option<u16> = row.try_get(2).ok().flatten();
        let use_post: Option<u8> = row.try_get(3).ok().flatten();
        let use_ihave: Option<u8> = row.try_get(4).ok().flatten();
        let port = port.unwrap_or(0);
        return Some(PeerConf {
            server: s.unwrap_or_default(),
            ip: ip.unwrap_or_default(),
            port: if port == 0 { cfg.news_port } else { port },
            use_post: use_post.unwrap_or(0) != 0,
            use_ihave: use_ihave.unwrap_or(0) != 0,
        });
    }
    if server.is_empty() && !cfg.news_server.is_empty() {
        return Some(PeerConf {
            server: String::new(),
            ip: cfg.news_server.clone(),
            port: cfg.news_port,
            use_post: true,
            use_ihave: cfg.out_ihave,
        });
    }
    None
}

/// `register_events`: turn the op log's article writes into outbound `innd_log` rows.
async fn register_events(pool: &MySqlPool, env: &BridgeEnv, last: &mut i64) {
    // Record the newest self-op before the filtered scan so watermarks can still advance over a
    // quiet tail that contains only inbound bridge operations.
    let self_floor: i64 = sqlx::query(
        "SELECT MAX(MID) FROM bbs_article_op WHERE MID > ? AND type IN ('A','D','X') AND UID = ?",
    )
    .bind(*last)
    .bind(env.innd_uid)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .and_then(|r| r.try_get::<Option<i64>, _>(0).ok().flatten())
    .unwrap_or(0);

    let rows = match sqlx::query(
        "SELECT MID, AID, type FROM bbs_article_op WHERE MID > ? \
         AND type IN ('A','D','X') AND UID <> ? ORDER BY MID LIMIT ?",
    )
    .bind(*last)
    .bind(env.innd_uid)
    .bind(SCAN_BATCH as i32)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::error!("outbound: op-log scan error: {err}");
            return;
        }
    };
    let mut batch_count = 0usize;
    for row in &rows {
        batch_count += 1;
        let mid: i64 = row.try_get::<Option<i64>, _>(0).ok().flatten().unwrap_or(0);
        let aid: i64 = row.try_get::<Option<i64>, _>(1).ok().flatten().unwrap_or(0);
        let ty: String = row
            .try_get::<Option<String>, _>(2)
            .ok()
            .flatten()
            .unwrap_or_default();
        let ty = ty.chars().next().unwrap_or('?');
        if mid == 0 || aid == 0 {
            if mid > *last {
                *last = mid;
            }
            continue;
        }
        if ty == 'A' {
            if let Ok(Some(b)) = sqlx::query("SELECT SID, UID, visible, CID FROM bbs WHERE AID = ?")
                .bind(aid)
                .fetch_optional(pool)
                .await
            {
                let sid: Option<i64> = b.try_get(0).ok().flatten();
                let uid: Option<i64> = b.try_get(1).ok().flatten();
                let visible: Option<u8> = b.try_get(2).ok().flatten();
                let cid: Option<i64> = b.try_get(3).ok().flatten();
                if let (Some(sid), Some(cid)) = (sid, cid)
                    && visible.map(|v| v != 0).unwrap_or(true)
                    && uid.map(|u| u != env.innd_uid as i64).unwrap_or(true)
                {
                    let msg_id = format!("<{aid}.{cid}@{}>", env.bbs_server);
                    if let Ok(servers) =
                        sqlx::query("SELECT server FROM innd_conf WHERE SID = ? AND `out` = 1")
                            .bind(sid)
                            .fetch_all(pool)
                            .await
                    {
                        for s in servers {
                            if let Some(server) = s.try_get::<Option<String>, _>(0).ok().flatten() {
                                let _ = sqlx::query(
                                    "INSERT INTO innd_log (msg_id, SID, server, AID, dir, code, attempts, dt) \
                                     VALUES (?, ?, ?, ?, 'O', 0, 0, NOW()) \
                                     ON DUPLICATE KEY UPDATE AID = VALUES(AID)",
                                )
                                .bind(&msg_id)
                                .bind(sid)
                                .bind(&server)
                                .bind(aid)
                                .execute(pool)
                                .await;
                            }
                        }
                    }
                }
            }
        } else if ty == 'D' || ty == 'X' {
            let sid: i64 = sqlx::query("SELECT SID FROM bbs WHERE AID = ?")
                .bind(aid)
                .fetch_optional(pool)
                .await
                .ok()
                .flatten()
                .and_then(|r| r.try_get::<Option<i64>, _>(0).ok().flatten())
                .unwrap_or(0);
            if let Ok(servers) = sqlx::query(
                "SELECT DISTINCT server FROM innd_log WHERE AID = ? AND dir = 'O' \
                 AND msg_id NOT LIKE '<cancel.%'",
            )
            .bind(aid)
            .fetch_all(pool)
            .await
            {
                for s in servers {
                    let server = s.try_get::<Option<String>, _>(0).ok().flatten();
                    let msg_id = format!("<cancel.{aid}@{}>", env.bbs_server);
                    let _ = sqlx::query(
                        "INSERT INTO innd_log (msg_id, SID, server, AID, dir, code, attempts, dt) \
                         VALUES (?, ?, ?, ?, 'O', 0, 0, NOW()) \
                         ON DUPLICATE KEY UPDATE AID = VALUES(AID)",
                    )
                    .bind(&msg_id)
                    .bind(sid)
                    .bind(server)
                    .bind(aid)
                    .execute(pool)
                    .await;
                }
            }
        }
        if mid > *last {
            *last = mid;
            state_set_watermark(pool, *last).await;
        }
    }

    if batch_count < SCAN_BATCH && self_floor > *last {
        *last = self_floor;
        state_set_watermark(pool, *last).await;
    }
    let _ = sqlx::query("UPDATE innd_state SET last_run_dt = NOW() WHERE ID = 1")
        .execute(pool)
        .await;
}

async fn fetch_pending(pool: &MySqlPool, max: usize) -> Vec<Pending> {
    let rows = match sqlx::query(
        "SELECT l.ID, l.msg_id, l.server, l.SID, l.AID, l.attempts, b.CID, b.TID, \
         (SELECT newsgroup FROM innd_conf WHERE SID = l.SID AND server = l.server \
          AND `out` = 1 LIMIT 1) AS ng \
         FROM innd_log l LEFT JOIN bbs b ON b.AID = l.AID \
         WHERE l.dir = 'O' AND l.code <> 240 AND l.attempts < ? \
         HAVING ng IS NOT NULL AND ng <> '' \
         ORDER BY l.ID LIMIT ?",
    )
    .bind(RETRY_MAX)
    .bind(max as i32)
    .fetch_all(pool)
    .await
    {
        Ok(r) => r,
        Err(err) => {
            tracing::error!("outbound: pending query error: {err}");
            return Vec::new();
        }
    };
    let mut out = Vec::new();
    for row in rows {
        let id: i32 = row.try_get::<Option<u32>, _>(0).ok().flatten().unwrap_or(0) as i32;
        let msg_id: String = row
            .try_get::<Option<String>, _>(1)
            .ok()
            .flatten()
            .unwrap_or_default();
        let server: String = row
            .try_get::<Option<String>, _>(2)
            .ok()
            .flatten()
            .unwrap_or_default();
        let sid: i32 = row.try_get::<Option<i32>, _>(3).ok().flatten().unwrap_or(0);
        let aid: i32 = row.try_get::<Option<i32>, _>(4).ok().flatten().unwrap_or(0);
        let tid: i32 = row.try_get::<Option<i32>, _>(7).ok().flatten().unwrap_or(0);
        let newsgroup: String = row
            .try_get::<Option<String>, _>(8)
            .ok()
            .flatten()
            .unwrap_or_default();
        if id != 0 && !newsgroup.is_empty() {
            out.push(Pending {
                id,
                is_cancel: msg_id.starts_with("<cancel."),
                msg_id,
                server,
                newsgroup,
                aid,
                sid,
                tid,
            });
        }
    }
    out
}

async fn lookup_original_msgid(pool: &MySqlPool, aid: i32) -> Option<String> {
    sqlx::query(
        "SELECT msg_id FROM innd_log WHERE AID = ? AND dir = 'O' \
         AND msg_id NOT LIKE '<cancel.%' LIMIT 1",
    )
    .bind(aid)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()
    .and_then(|r| r.try_get::<Option<String>, _>(0).ok().flatten())
}

fn rfc2822_now(epoch: i64) -> String {
    let dt = chrono::DateTime::<chrono::Utc>::from_timestamp(epoch, 0)
        .unwrap_or_else(|| chrono::DateTime::<chrono::Utc>::from_timestamp(0, 0).unwrap());
    dt.format("%a, %d %b %Y %H:%M:%S +0000").to_string()
}

/// `build_message`: the article as an RFC 5322/5536 message, dot-stuffed and terminated with
/// `.\r\n` on its own line. `None` means "not ready, retry later without spending an attempt".
async fn build_message(
    pool: &MySqlPool,
    cfg: &BridgeConfig,
    env: &BridgeEnv,
    p: &Pending,
) -> Option<Vec<u8>> {
    let _ = cfg;
    if p.is_cancel {
        let orig = lookup_original_msgid(pool, p.aid).await?;
        let orig = sanitize_header(&orig);
        let date = rfc2822_now(chrono::Utc::now().timestamp());
        let msg = format!(
            "Path: {id}!{srv}\r\n\
             From: {id}@{srv} ({name})\r\n\
             Newsgroups: {ng}\r\n\
             Subject: cmsg cancel {orig}\r\n\
             Control: cancel {orig}\r\n\
             Date: {date}\r\n\
             Message-ID: {mid}\r\n\
             Organization: {name}\r\n\
             \r\n\
             cancel {orig}\r\n\
             .\r\n",
            id = env.bbs_id,
            srv = env.bbs_server,
            name = env.bbs_name,
            ng = p.newsgroup,
            mid = p.msg_id
        );
        return Some(msg.into_bytes());
    }

    let row = sqlx::query(
        "SELECT b.title, b.username, b.nickname, CAST(UNIX_TIMESTAMP(b.sub_dt) AS SIGNED), c.content, b.sub_ip \
         FROM bbs b LEFT JOIN bbs_content c ON c.CID = b.CID WHERE b.AID = ?",
    )
    .bind(p.aid)
    .fetch_optional(pool)
    .await
    .ok()
    .flatten()?;

    let title = sanitize_header(
        &row.try_get::<Option<String>, _>(0)
            .ok()
            .flatten()
            .unwrap_or_default(),
    );
    let username = sanitize_header(
        &row.try_get::<Option<String>, _>(1)
            .ok()
            .flatten()
            .unwrap_or_default(),
    );
    let nickname = sanitize_header(
        &row.try_get::<Option<String>, _>(2)
            .ok()
            .flatten()
            .unwrap_or_default(),
    );
    let sub_epoch: i64 = row.try_get::<Option<i64>, _>(3).ok().flatten().unwrap_or(0);
    let content: Option<String> = row.try_get(4).ok().flatten();
    let sub_ip: String = row
        .try_get::<Option<String>, _>(5)
        .ok()
        .flatten()
        .unwrap_or_default();

    let date = if sub_epoch > 0 {
        rfc2822_now(sub_epoch)
    } else {
        "Thu, 01 Jan 1970 00:00:00 +0000".to_string()
    };

    let refs = if p.tid != 0 {
        lookup_original_msgid(pool, p.tid).await.unwrap_or_default()
    } else {
        String::new()
    };

    let mut rendered: Vec<u8> = match &content {
        None => Vec::new(),
        Some(c) => {
            // `lml_render(content, rendered, cap, 0, 0)`: no wrapping (width 0), LML to ANSI.
            let mut r = crate::lml::render(
                c.as_bytes(),
                crate::lml::ARTICLE_CONTENT_MAX_LEN,
                0,
                false,
                true,
            );
            crate::text::str_filter(&mut r, true);
            r
        }
    };

    // Source signature, as the 1.6.0 bridge appended it (IP masked to two octets)
    let masked_ip = mask_last_two_octets(&sub_ip);
    rendered.extend_from_slice(
        format!(
            "\r\n--\r\n※ 来源:．{} {} [FROM: {masked_ip}]",
            env.bbs_name, env.bbs_server
        )
        .as_bytes(),
    );

    let stuffed = nntp::stuff_body(&rendered, crate::lml::ARTICLE_CONTENT_MAX_LEN * 2 + 1)?;

    let mut head = format!(
        "Path: {id}!{srv}\r\n\
         From: {username}@{srv} ({nickname})\r\n\
         Newsgroups: {ng}\r\n\
         Subject: {title}\r\n\
         Date: {date}\r\n\
         Message-ID: {mid}\r\n\
         Organization: {name}\r\n",
        id = env.bbs_id,
        srv = env.bbs_server,
        ng = p.newsgroup,
        mid = p.msg_id,
        name = env.bbs_name
    );
    if !refs.is_empty() {
        head.push_str(&format!("References: {refs}\r\n"));
    }
    head.push_str(
        "Mime-Version: 1.0\r\n\
         Content-Type: text/plain; charset=\"utf-8\"\r\n\
         Content-Transfer-Encoding: 8bit\r\n",
    );
    head.push_str(&format!("X-Filename: {}/{}\r\n\r\n", p.sid, p.aid));
    let mut msg = head.into_bytes();
    msg.extend_from_slice(&stuffed);
    if stuffed.ends_with(b"\r\n") {
        msg.extend_from_slice(b".\r\n");
    } else {
        msg.extend_from_slice(b"\r\n.\r\n");
    }
    Some(msg)
}

async fn record_result(pool: &MySqlPool, p: &Pending, ok: bool, code: i32) {
    if ok {
        let _ = sqlx::query("UPDATE innd_log SET code = 240 WHERE ID = ?")
            .bind(p.id)
            .execute(pool)
            .await;
    } else {
        let _ = sqlx::query("UPDATE innd_log SET attempts = attempts + 1, code = ? WHERE ID = ?")
            .bind(code)
            .bind(p.id)
            .execute(pool)
            .await;
    }
}

/// `send_one`: hand one pending article to its peer over POST or IHAVE.
async fn send_one(pool: &MySqlPool, cfg: &BridgeConfig, env: &BridgeEnv, p: &Pending) {
    let Some(peer) = find_peer(pool, cfg, &p.server).await else {
        return;
    };
    if !peer.use_ihave && !peer.use_post {
        return;
    }
    let Some(msg) = build_message(pool, cfg, env, p).await else {
        return; // not ready: retry later without spending an attempt
    };
    let Some(stream) = connect(cfg, &peer.ip, peer.port).await else {
        record_result(pool, p, false, 0).await;
        return;
    };
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);

    if !expect_code(&mut rd, 200).await {
        record_result(pool, p, false, 0).await;
        return;
    }
    let final_code = if peer.use_ihave {
        if !send_all(&mut wr, b"MODE STREAM\r\n").await || !expect_code(&mut rd, 203).await {
            record_result(pool, p, false, 0).await;
            return;
        }
        let cmd = format!("IHAVE {}\r\n", p.msg_id);
        if !send_all(&mut wr, cmd.as_bytes()).await || !expect_code(&mut rd, 335).await {
            record_result(pool, p, false, 0).await;
            return;
        }
        235
    } else {
        if !send_all(&mut wr, b"MODE READER\r\n").await || !expect_code(&mut rd, 200).await {
            record_result(pool, p, false, 0).await;
            return;
        }
        if !send_all(&mut wr, b"POST\r\n").await || !expect_code(&mut rd, 340).await {
            record_result(pool, p, false, 0).await;
            return;
        }
        240
    };
    let got = if send_all(&mut wr, &msg).await {
        read_code(&mut rd).await
    } else {
        -1
    };
    let ok = got == final_code;
    record_result(pool, p, ok, if ok { final_code } else { got.max(0) }).await;
    drop(rd);
    drop(wr);
}

async fn pull_advance(pool: &MySqlPool, conf_id: i64, n: i64) {
    let _ = sqlx::query("UPDATE innd_conf SET last_in_art_id = ?, last_in_dt = NOW() WHERE ID = ?")
        .bind(n)
        .bind(conf_id)
        .execute(pool)
        .await;
}

/// `pull_set`: walk one query's groups on an open reader session. With `cancel_scan`, only
/// `Control: cancel` articles are fetched and ingested.
#[allow(clippy::too_many_arguments)]
async fn pull_set(
    pool: &MySqlPool,
    rd: &mut Rdr,
    wr: &mut tokio::net::tcp::OwnedWriteHalf,
    rows: Vec<sqlx::mysql::MySqlRow>,
    round_start: std::time::Instant,
    cancel_scan: bool,
    cfg: &BridgeConfig,
    env: &BridgeEnv,
    peer_ip: &str,
    peer_server: &str,
) -> bool {
    for row in rows {
        let conf_id: i64 = row.try_get::<Option<u32>, _>(0).ok().flatten().unwrap_or(0) as i64;
        let group: Option<String> = row.try_get(1).ok().flatten();
        let last: i64 = row.try_get::<Option<u32>, _>(3).ok().flatten().unwrap_or(0) as i64;
        let Some(group) = group else { continue };
        if conf_id == 0 {
            continue;
        }
        if round_start.elapsed().as_secs() as i64 >= ROUND_BUDGET_SEC {
            return true;
        }
        let cmd = format!("GROUP {group}\r\n");
        if !send_all(wr, cmd.as_bytes()).await {
            tracing::error!("outbound: GROUP {group} failed");
            continue;
        }
        let Some(line) = read_line(rd, HEAD_LINE_MAX + 2).await else {
            return false;
        };
        if nntp::parse_code(line.as_bytes()) != 211 {
            tracing::error!("outbound: GROUP {group} failed");
            continue;
        }
        // `211 count low high`
        let nums: Vec<&str> = line.split_whitespace().collect();
        let (art_begin, art_end) = match (
            nums.get(2).and_then(|s| s.parse::<i64>().ok()),
            nums.get(3).and_then(|s| s.parse::<i64>().ok()),
        ) {
            (Some(a), Some(b)) => (a, b),
            _ => continue,
        };
        if art_end < art_begin || art_end <= last {
            continue;
        }
        let start = (last + 1).max(art_begin);
        let end = (start + PULL_BATCH - 1).min(art_end);

        for n in start..=end {
            if round_start.elapsed().as_secs() as i64 >= ROUND_BUDGET_SEC {
                return true;
            }
            let cmd = format!("HEAD {n}\r\n");
            if !send_all(wr, cmd.as_bytes()).await {
                return false;
            }
            let Some(line) = read_line(rd, HEAD_LINE_MAX + 2).await else {
                return false;
            };
            let code = nntp::parse_code(line.as_bytes());
            if code == 423 || code == 430 {
                pull_advance(pool, conf_id, n).await;
                continue;
            }
            if code != 221 {
                return false;
            }
            let Some(head) = read_block(rd, crate::lml::ARTICLE_CONTENT_MAX_LEN).await else {
                return false;
            };
            if cancel_scan {
                let control = nntp::header_get(&head, "Control")
                    .ok()
                    .flatten()
                    .map(|v| String::from_utf8_lossy(&v).into_owned())
                    .unwrap_or_default();
                if !(control.len() >= 6 && control[..6].eq_ignore_ascii_case("cancel")) {
                    pull_advance(pool, conf_id, n).await;
                    continue;
                }
            }
            let cmd = format!("BODY {n}\r\n");
            if !send_all(wr, cmd.as_bytes()).await {
                return false;
            }
            let Some(line) = read_line(rd, HEAD_LINE_MAX + 2).await else {
                return false;
            };
            if nntp::parse_code(line.as_bytes()) != 222 {
                return false;
            }
            let Some(body) = read_block(rd, crate::lml::ARTICLE_CONTENT_MAX_LEN).await else {
                return false;
            };
            let mut article = head;
            article.extend_from_slice(b"\r\n");
            article.extend_from_slice(&body);
            let ing = store::ingest(env, pool, peer_ip, peer_server, &article, None).await;
            if ing == INGEST_SELF || ing == INGEST_NOGROUP {
                pull_advance(pool, conf_id, n).await;
                continue;
            }
            if ing != INGEST_OK {
                tracing::error!("outbound: ingest failed for {group} #{n} ({ing})");
                return false;
            }
            pull_advance(pool, conf_id, n).await;
        }
    }
    let _ = (cfg, peer_ip, peer_server);
    true
}

async fn pull_peer(
    pool: &MySqlPool,
    cfg: &BridgeConfig,
    env: &BridgeEnv,
    peer: &PeerConf,
    round_start: std::time::Instant,
) {
    let Some(stream) = connect(cfg, &peer.ip, peer.port).await else {
        return;
    };
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);
    if !expect_code(&mut rd, 200).await
        || !send_all(&mut wr, b"MODE READER\r\n").await
        || !expect_code(&mut rd, 200).await
    {
        return;
    }
    // Full pull for actively fed groups
    if let Ok(rows) = sqlx::query(
        "SELECT ID, newsgroup, SID, last_in_art_id FROM innd_conf \
         WHERE `in` = 1 AND passive_mode = 0 AND server = ? ORDER BY ID",
    )
    .bind(&peer.server)
    .fetch_all(pool)
    .await
        && !pull_set(
            pool,
            &mut rd,
            &mut wr,
            rows,
            round_start,
            false,
            cfg,
            env,
            &peer.ip,
            &peer.server,
        )
        .await
    {
        return;
    }
    // Cancel sweep for passively fed groups that enrolled in it
    if let Ok(rows) = sqlx::query(
        "SELECT ID, newsgroup, SID, last_in_art_id FROM innd_conf \
         WHERE `in` = 1 AND cancel = 1 AND passive_mode = 1 AND server = ? ORDER BY ID",
    )
    .bind(&peer.server)
    .fetch_all(pool)
    .await
    {
        let _ = pull_set(
            pool,
            &mut rd,
            &mut wr,
            rows,
            round_start,
            true,
            cfg,
            env,
            &peer.ip,
            &peer.server,
        )
        .await;
    }
}

async fn pull_groups(
    pool: &MySqlPool,
    cfg: &BridgeConfig,
    env: &BridgeEnv,
    round_start: std::time::Instant,
) {
    let peers = load_peers(pool, cfg).await;
    for peer in peers.iter().take(super::PEER_BATCH) {
        // Only peers that accepted POST are pulled through.
        if !peer.use_post {
            continue;
        }
        if round_start.elapsed().as_secs() as i64 >= ROUND_BUDGET_SEC {
            break;
        }
        pull_peer(pool, cfg, env, peer, round_start).await;
    }
    let _ = GROUP_BATCH;
    let _ = MSG_ID_MAX_LEN;
}

/// `innbbsd_tick`: one active round.
pub async fn tick(cfg: &BridgeConfig, env: &BridgeEnv, pool: &MySqlPool) {
    if cfg.disabled() {
        return;
    }
    let round_start = std::time::Instant::now();
    let mut last = state_get_watermark(pool).await;
    check_watermark_hole(pool, &mut last).await;
    register_events(pool, env, &mut last).await;

    let pending = fetch_pending(pool, OUT_BATCH).await;
    for (i, p) in pending.iter().enumerate() {
        if round_start.elapsed().as_secs() as i64 >= ROUND_BUDGET_SEC {
            tracing::info!("outbound: round budget reached after {i} article(s)");
            break;
        }
        send_one(pool, cfg, env, p).await;
    }
    pull_groups(pool, cfg, env, round_start).await;
}
