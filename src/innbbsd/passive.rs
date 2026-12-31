/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `innbbsd_passive.c`: the NNTP passive listener (`innd_port`): per-connection state machine,
//! access gating and IHAVE/TAKETHIS ingestion.
//!
//! C drives four peers from one level-triggered epoll loop; here each accepted connection is a
//! task and the shared state is the peer budget. The state machine itself is the same: a command
//! line, then (for IHAVE/TAKETHIS) the article block up to `.\r\n`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use sqlx::{MySqlPool, Row};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;

use super::nntp;
use super::store::{self, BridgeEnv};
use super::{
    BridgeConfig, CMD_LINE_MAX, HEAD_LINE_MAX, MAX_PEER_CONNECTIONS, MSG_ID_MAX_LEN, OUT_LEN_MAX,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum State {
    Cmd,
    Body,
}

struct Peer {
    state: State,
    access_ihave: bool,
    body_takethis: bool,
    body_denied: bool,
    msg_id: String,
    out: Vec<u8>,
}

impl Peer {
    fn new() -> Peer {
        Peer {
            state: State::Cmd,
            access_ihave: false,
            body_takethis: false,
            body_denied: false,
            msg_id: String::new(),
            out: Vec::new(),
        }
    }

    fn queue_str(&mut self, s: &str) {
        if self.out.len() + s.len() > OUT_LEN_MAX {
            tracing::error!("passive: response buffer overflow");
            return;
        }
        self.out.extend_from_slice(s.as_bytes());
    }

    /// Streaming replies carry the offered Message-ID back on the status line.
    fn queue_msgid_reply(&mut self, code: &str, reason: Option<&str>) {
        let line = match reason {
            Some(r) if !r.is_empty() => format!("{code} {} {r}\r\n", self.msg_id),
            _ => format!("{code} {}\r\n", self.msg_id),
        };
        if line.len() >= super::REPLY_BUF_LEN {
            self.queue_str(&format!("{code}\r\n"));
        } else {
            self.queue_str(&line);
        }
    }

    fn set_msg_id(&mut self, arg: Option<&str>) -> bool {
        let Some(a) = arg else { return false };
        if !a.starts_with('<') {
            return false;
        }
        if a.len() < 3 || !a.ends_with('>') || a.len() >= MSG_ID_MAX_LEN {
            return false;
        }
        self.msg_id = a.to_string();
        true
    }

    async fn flush(&mut self, stream: &mut TcpStream) -> bool {
        if !self.out.is_empty() {
            if stream.write_all(&self.out).await.is_err() {
                return false;
            }
            self.out.clear();
        }
        true
    }
}

/// Load the peer's access row: `(server, ihave)`. `Err(Some(msg))` is a protocol refusal to send,
/// `Err(None)` the database being unavailable.
async fn load_access(pool: &MySqlPool, ip: &str) -> Result<(String, bool), &'static str> {
    let row =
        sqlx::query("SELECT server, ihave FROM innd_access WHERE ip = ? AND enable = 1 LIMIT 1")
            .bind(ip)
            .fetch_optional(pool)
            .await
            .map_err(|err| {
                tracing::error!("passive: load access error: {err}");
                "502 Load access failed.\r\n"
            })?;
    match row {
        None => Err("502 You are not in my access file.\r\n"),
        Some(r) => {
            let server: String = r
                .try_get::<Option<String>, _>(0)
                .ok()
                .flatten()
                .unwrap_or_default();
            let ihave: u8 = r.try_get::<Option<u8>, _>(1).ok().flatten().unwrap_or(0);
            Ok((server, ihave != 0))
        }
    }
}

/// The connection loop, after the access row has been loaded.
#[allow(clippy::too_many_arguments)]
async fn serve_peer(
    stream: TcpStream,
    ip: String,
    server: String,
    access_ihave: bool,
    cfg: BridgeConfig,
    env: BridgeEnv,
    pool: MySqlPool,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut stream = stream;
    let mut peer = Peer::new();
    peer.access_ihave = access_ihave;
    peer.queue_str("200 innbbsd ready.\r\n");
    if !peer.flush(&mut stream).await {
        return;
    }

    let idle = Duration::from_secs(cfg.peer_idle.max(1) as u64);
    let mut inbuf: Vec<u8> = Vec::new();

    loop {
        // 1) process complete commands/blocks already buffered
        loop {
            match peer.state {
                State::Cmd => match nntp::find_line(&inbuf, CMD_LINE_MAX) {
                    nntp::LineFind::TooLong => {
                        peer.queue_str("500 Line too long\r\n");
                        let _ = peer.flush(&mut stream).await;
                        return;
                    }
                    nntp::LineFind::Incomplete => break,
                    nntp::LineFind::Ok(line_len) => {
                        let line = String::from_utf8_lossy(&inbuf[..line_len]).into_owned();
                        inbuf.drain(..line_len + 2);
                        let close = handle_cmd(&mut peer, &line, &cfg, &env, &pool, &server).await;
                        if !peer.flush(&mut stream).await || close {
                            return;
                        }
                    }
                },
                State::Body => {
                    if let Some((block_len, used)) = nntp::find_block_end(&inbuf, 0) {
                        if block_len > cfg.max_article {
                            if peer.body_takethis {
                                peer.queue_msgid_reply("439", Some("Article too large"));
                            } else {
                                peer.queue_str("436 Article too large\r\n");
                            }
                            let _ = peer.flush(&mut stream).await;
                            return;
                        }
                        let block = inbuf[..block_len].to_vec();
                        handle_article(&mut peer, &block, &ip, &server, &env, &pool).await;
                        inbuf.drain(..used);
                        peer.state = State::Cmd;
                        peer.body_takethis = false;
                        peer.body_denied = false;
                        if !peer.flush(&mut stream).await {
                            return;
                        }
                        continue;
                    }
                    if inbuf.len() > cfg.max_article {
                        if peer.body_takethis {
                            peer.queue_msgid_reply("439", Some("Article too large"));
                        } else {
                            peer.queue_str("436 Article too large\r\n");
                        }
                        let _ = peer.flush(&mut stream).await;
                        return;
                    }
                    break;
                }
            }
        }

        // 2) read more, waiting on idle timeout or shutdown
        let mut buf = [0u8; super::READ_BUF_LEN];
        let read = tokio::time::timeout(idle, stream.read(&mut buf));
        tokio::pin!(read);
        let n = tokio::select! {
            biased;
            _ = shutdown.changed(), if !*shutdown.borrow() => {
                peer.queue_str("421 innbbsd shutting down\r\n");
                let _ = peer.flush(&mut stream).await;
                return;
            }
            r = &mut read => match r {
                Err(_) => {
                    tracing::info!("passive: closing idle peer {ip}");
                    return;
                }
                Ok(Ok(0)) => return,
                Ok(Ok(n)) => n,
                Ok(Err(_)) => return,
            }
        };
        inbuf.extend_from_slice(&buf[..n]);
    }
}

/// One command line; returns true when the connection must close after the pending output is
/// flushed.
async fn handle_cmd(
    peer: &mut Peer,
    line: &str,
    cfg: &BridgeConfig,
    env: &BridgeEnv,
    pool: &MySqlPool,
    server: &str,
) -> bool {
    let mut cmd = line;
    let mut arg: Option<&str> = None;
    if let Some(sp) = line.find(' ') {
        cmd = &line[..sp];
        arg = Some(line[sp + 1..].trim_start_matches(' '));
    }

    if cmd.eq_ignore_ascii_case("MODE") {
        match arg {
            Some(a) if a.eq_ignore_ascii_case("READER") => {
                peer.queue_str("200 innbbsd ready <posting ok>.\r\n")
            }
            Some(a) if a.eq_ignore_ascii_case("STREAM") => peer.queue_str("203 StreamOK.\r\n"),
            _ => peer.queue_str("501 reader\r\n"),
        }
        return false;
    }

    if cmd.eq_ignore_ascii_case("LIST") {
        peer.queue_str("215 Newsgroups(newsgroup last first p)\r\n");
        match sqlx::query("SELECT newsgroup, `in` FROM innd_conf ORDER BY newsgroup")
            .fetch_all(pool)
            .await
        {
            Ok(rows) => {
                for row in rows {
                    let group: Option<String> = row.try_get(0).ok().flatten();
                    let in_flag: Option<u8> = row.try_get(1).ok().flatten();
                    if let Some(group) = group {
                        let flag = if in_flag.unwrap_or(0) != 0 { 'y' } else { 'n' };
                        peer.queue_str(&format!("{group} 0 1 {flag}\r\n"));
                    }
                }
            }
            Err(err) => tracing::error!("passive: LIST query error: {err}"),
        }
        peer.queue_str(".\r\n");
        return false;
    }

    if cmd.eq_ignore_ascii_case("CHECK") {
        if !peer.set_msg_id(arg) {
            peer.queue_str("501 Message-ID\r\n");
            return false;
        }
        if !peer.access_ihave {
            peer.queue_str("480 Transfer permission denied\r\n");
            return false;
        }
        match store::log_has_msg_id(pool, server, &peer.msg_id).await {
            Err(_) => peer.queue_msgid_reply("431", Some("Try again later")),
            Ok(true) => peer.queue_msgid_reply("438", None),
            Ok(false) => peer.queue_msgid_reply("238", None),
        }
        return false;
    }

    if cmd.eq_ignore_ascii_case("IHAVE") {
        if !peer.set_msg_id(arg) {
            peer.queue_str("501 Message-ID\r\n");
            return false;
        }
        if !peer.access_ihave {
            peer.queue_str("480 Transfer permission denied\r\n");
            return false;
        }
        peer.queue_str("335 OK, send article to be transferred.\r\n");
        peer.body_takethis = false;
        peer.body_denied = false;
        peer.state = State::Body;
        return false;
    }

    if cmd.eq_ignore_ascii_case("TAKETHIS") {
        if !peer.set_msg_id(arg) {
            peer.queue_str("501 Message-ID\r\n");
            return false;
        }
        peer.body_takethis = true;
        peer.body_denied = !peer.access_ihave;
        peer.state = State::Body;
        return false;
    }

    if cmd.eq_ignore_ascii_case("QUIT") {
        peer.queue_str("205 .\r\n");
        return true;
    }

    let _ = (cfg, env);
    peer.queue_str("500 What?\r\n");
    false
}

async fn handle_article(
    peer: &mut Peer,
    block: &[u8],
    ip: &str,
    server: &str,
    env: &BridgeEnv,
    pool: &MySqlPool,
) {
    if peer.body_takethis && peer.body_denied {
        peer.queue_msgid_reply("439", Some("Transfer permission denied"));
        return;
    }
    let msg_id = if peer.msg_id.is_empty() {
        None
    } else {
        Some(peer.msg_id.as_str())
    };
    let r = store::ingest(env, pool, ip, server, block, msg_id).await;
    let (code_ok, ok_reason, code_err, err_reason) = match r {
        super::INGEST_OK => (
            "239",
            Some("Article transferred ok"),
            "235",
            Some("Article transferred ok"),
        ),
        super::INGEST_NOGROUP => (
            "439",
            Some("Not in a allowed newsgroup"),
            "435",
            Some("Not in a allowed newsgroup"),
        ),
        super::INGEST_SELF => (
            "439",
            Some("I already have it"),
            "437",
            Some("I already have it"),
        ),
        super::INGEST_EMPTY => ("439", Some("Empty article"), "437", Some("Empty article")),
        super::INGEST_CHARSET => (
            "439",
            Some("Unsupported charset"),
            "436",
            Some("Unsupported charset"),
        ),
        super::INGEST_NOCANCEL => (
            "439",
            Some("Message-ID not found"),
            "437",
            Some("Message-ID not found"),
        ),
        super::INGEST_TOOLONG => (
            "439",
            Some("Message-ID too long"),
            "437",
            Some("Message-ID too long"),
        ),
        _ => (
            "439",
            Some("Storage failure"),
            "436",
            Some("Storage failure"),
        ),
    };
    if r == super::INGEST_OK {
        if peer.body_takethis {
            peer.queue_msgid_reply(code_ok, ok_reason);
        } else {
            peer.queue_str(&format!("{} {}\r\n", code_err, err_reason.unwrap_or("")));
        }
    } else if peer.body_takethis {
        peer.queue_msgid_reply(code_err, err_reason);
    } else {
        peer.queue_str(&format!("{} {}\r\n", code_err, err_reason.unwrap_or("")));
    }
}

/// `innbbsd_passive_run`: accept peers on the listener (when one is open) and run the active
/// round every second until `shutdown` is raised.
pub async fn run(
    cfg: BridgeConfig,
    env: BridgeEnv,
    pool: MySqlPool,
    bind_addr: &str,
    shutdown: watch::Receiver<bool>,
) {
    let listener = if cfg.innd_port != 0 {
        let addr = if bind_addr.parse::<std::net::Ipv4Addr>().is_ok() {
            format!("{bind_addr}:{}", cfg.innd_port)
        } else {
            format!("0.0.0.0:{}", cfg.innd_port)
        };
        match TcpListener::bind(&addr).await {
            Ok(l) => Some(l),
            Err(err) => {
                tracing::error!("Cannot listen on {bind_addr}:{} ({err})", cfg.innd_port);
                return;
            }
        }
    } else {
        None
    };

    let live = Arc::new(AtomicUsize::new(0));
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    let mut last_tick_round: Option<tokio::time::Instant> = None;

    loop {
        tokio::select! {
            _ = wait_shutdown(&shutdown) => break,
            accepted = async {
                match &listener {
                    Some(l) => l.accept().await,
                    None => std::future::pending().await,
                }
            } => {
                let (stream, peer) = match accepted {
                    Ok(pair) => pair,
                    Err(err) => {
                        tracing::error!("passive: accept() error: {err}");
                        tokio::time::sleep(Duration::from_millis(10)).await;
                        continue;
                    }
                };
                if live.load(Ordering::SeqCst) >= MAX_PEER_CONNECTIONS {
                    tracing::error!("passive: no free peer slot");
                    drop(stream);
                    continue;
                }
                live.fetch_add(1, Ordering::SeqCst);
                let ip = peer.ip().to_string();
                let cfg_c = cfg.clone();
                let env_c = env.clone();
                let pool_c = pool.clone();
                let shutdown_c = shutdown.clone();
                let live_c = Arc::clone(&live);
                tokio::spawn(async move {
                    let _slot = SlotGuard(live_c);
                    let mut stream = stream;
                    match load_access(&pool_c, &ip).await {
                        Ok((server, ihave)) => {
                            serve_peer(stream, ip, server, ihave, cfg_c, env_c, pool_c, shutdown_c).await;
                        }
                        Err(reply) => {
                            let _ = stream.write_all(reply.as_bytes()).await;
                        }
                    }
                });
            }
            _ = ticker.tick() => {
                let now = tokio::time::Instant::now();
                if last_tick_round.is_none_or(|t| (now - t).as_secs() >= cfg.innd_interval.max(1) as u64) {
                    last_tick_round = Some(now);
                    super::active::tick(&cfg, &env, &pool).await;
                }
            }
        }
    }
}

struct SlotGuard(Arc<AtomicUsize>);

impl Drop for SlotGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

async fn wait_shutdown(shutdown: &watch::Receiver<bool>) {
    let mut rx = shutdown.clone();
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

/// The unused head-line constant keeps the C limits visible next to the parser's.
#[allow(dead_code)]
const _HEAD_LINE_MAX: usize = HEAD_LINE_MAX;
