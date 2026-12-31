/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2025-2027 Ling YE <leaflet@leafok.com> */
//! `phpbbd` — the shared multi-process phpBB worker daemon (`utils/phpbb/phpbbd.c`).
//!
//! The daemon owns a pool of persistent `lbbs-worker.php` processes and serves one
//! newline-delimited JSON request per Unix socket connection, the same protocol
//! [`crate::phpbb::client`] speaks to a direct worker. Each worker handles one
//! request at a time; waiting clients are served in FIFO order.
//!
//! The C daemon is a single-threaded `poll()` loop over the listener, every client
//! socket and every worker's stdin/stdout/stderr. Here the listener, one task per
//! client request and one task per worker slot carry the same states:
//!
//! ```text
//! UnixListener ──▶ read_client (30 s deadline) ──▶ mpsc queue ──▶ worker slots (FIFO)
//!                                                                  │
//!                                                     php <worker> ├─ stdin  (request)
//!                                                                  ├─ stdout (records + end)
//!                                                                  └─ stderr (error log)
//! ```
//!
//! # Deviations from C
//!
//! * C's `PHPBBD_OUTPUT_HIGH_WATER` (256 KiB) is replaced by async backpressure on
//!   the client socket: a stalled client makes the worker task await `write_all`,
//!   which stops draining the worker's stdout pipe and so blocks the PHP worker.
//! * C waits up to 2 s after closing worker stdin pipes for workers to exit on
//!   EOF before sending `SIGKILL`; Tokio's `kill_on_drop(true)` reaps the child
//!   when the slot task ends, so shutdown is immediate.
//! * Worker stderr is logged line by line as it arrives rather than buffered into
//!   a 1024-byte line in the `poll()` loop; the message and the `phpBB worker[N]`
//!   slot prefix are the same.

use std::fs;
use std::io;
use std::os::unix::fs::{FileTypeExt, PermissionsExt};
use std::os::unix::net::{UnixListener as StdUnixListener, UnixStream as StdUnixStream};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::unix::OwnedWriteHalf;
use tokio::net::{UnixListener, UnixStream};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::{mpsc, watch};
use tokio::time::{Instant, sleep_until};

use crate::config::{Config, PHPBB_WORKER_COUNT_MAX, PHPBB_WORKER_COUNT_MIN};
/// `PHPBBD_REQUEST_MAX_LEN` (`phpbbd.c:36`).
pub const REQUEST_MAX_LEN: usize = 16 * 1024 * 1024;
/// `PHPBBD_IO_CHUNK_LEN` (`phpbbd.c:39`).
pub const IO_CHUNK_LEN: usize = 8192;
/// `PHPBBD_WORKER_RESPAWN_SEC` (`phpbbd.c:40`).
pub const WORKER_RESPAWN_DELAY: Duration = Duration::from_secs(1);
/// `BBS_BACKEND_WORKER_TIMEOUT_SEC` (`backend_phpbb_client.h:25`): request, dispatch
/// and response phases each get 30 s (`phpbbd.c:522`, `:878`, `:1070`).
pub const WORKER_TIMEOUT: Duration = Duration::from_secs(30);
/// The exact prefix `WORKER_END_PREFIX` (`phpbbd.c:131`) a worker stdout line must
/// start with to end one exchange. C matches these 13 bytes at the start of a line
/// and then waits for `\n` (`phpbbd_worker_detect_end`, `:594-632`).
pub const WORKER_END_PREFIX: &[u8] = br#"{"type":"end""#;

/// The preflight of `phpbbd_preflight()` (`phpbbd.c:1634-1672`), on the loaded
/// `bbsd.conf` after `paths_init()` has rebased the configuration directory.
pub fn preflight(config: &Config) -> Result<(), String> {
    if config.phpbb_daemon.is_empty() {
        return Err("phpbb_daemon is not configured".into());
    }
    if config.phpbb_worker.is_empty() {
        return Err("phpbb_worker is not configured".into());
    }
    if config.phpbb_root.is_empty() {
        return Err("phpbb_root is not configured".into());
    }
    if !(PHPBB_WORKER_COUNT_MIN..=PHPBB_WORKER_COUNT_MAX)
        .contains(&(config.phpbb_worker_count as i64))
    {
        return Err(format!(
            "phpbb_worker_count must be between {PHPBB_WORKER_COUNT_MIN} and {PHPBB_WORKER_COUNT_MAX}"
        ));
    }
    if fs::File::open(&config.phpbb_worker).is_err() {
        return Err(format!("Cannot read phpbb_worker {}", config.phpbb_worker));
    }
    let config_php = format!("{}/config.php", config.phpbb_root);
    if fs::File::open(&config_php).is_err() {
        return Err(format!("Cannot read {config_php}"));
    }
    Ok(())
}

/// `phpbbd_sbuf_append_json_string()` (`phpbbd.c:188-251`), for the two error
/// strings C quotes into an end record.
pub fn json_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

/// `phpbbd_client_queue_error()` (`phpbbd.c:507-524`): the single-line end record
/// C sends when a request is malformed or its worker fails.
pub fn error_end(code: &str, msg: &str) -> Vec<u8> {
    format!(
        "{{\"type\":\"end\",\"ok\":false,\"error\":\"{}\",\"error_message\":\"{}\"}}\n",
        json_escape(code),
        json_escape(msg)
    )
    .into_bytes()
}

/// `phpbbd_worker_detect_end()` (`phpbbd.c:594-632`) as a streaming state machine:
/// returns `true` on the chunk containing the `\n` that ends a line beginning with
/// [`WORKER_END_PREFIX`].
#[derive(Debug, Default)]
pub struct EndDetector {
    /// `line_prefix_pos`: `usize::MAX` stands for C's `-1` ("prefix no longer possible").
    prefix_pos: usize,
    /// `line_is_end`.
    line_is_end: bool,
}

impl EndDetector {
    pub fn feed(&mut self, chunk: &[u8]) -> bool {
        for &b in chunk {
            if self.prefix_pos != usize::MAX {
                if b == WORKER_END_PREFIX[self.prefix_pos] {
                    self.prefix_pos += 1;
                    if self.prefix_pos == WORKER_END_PREFIX.len() {
                        self.line_is_end = true;
                        self.prefix_pos = usize::MAX;
                    }
                } else {
                    self.prefix_pos = usize::MAX;
                }
            }
            if b == b'\n' {
                if self.line_is_end {
                    self.reset();
                    return true;
                }
                self.reset();
            }
        }
        false
    }

    pub fn reset(&mut self) {
        self.prefix_pos = 0;
        self.line_is_end = false;
    }
}

/// The bound Unix socket, unlinked when the daemon leaves cleanly. A `SIGKILL`
/// leaves the stale socket behind, which `open_socket` probes and replaces.
#[derive(Debug)]
pub struct SocketGuard {
    pub listener: UnixListener,
    path: PathBuf,
}

impl Drop for SocketGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// `phpbbd_open_socket()` (`phpbbd.c:1346-1437`): refuse a path already served by
/// another `phpbbd`, unlink a stale socket, bind with mode `0660` and listen.
pub fn open_socket(path: &str) -> Result<SocketGuard, String> {
    if path.is_empty() {
        return Err("phpbb_daemon is not configured".into());
    }
    if path.as_bytes().len() >= 108 {
        return Err(format!("phpbb_daemon path is too long: {path}"));
    }
    let target = Path::new(path);
    if let Ok(meta) = fs::symlink_metadata(target) {
        if !meta.file_type().is_socket() {
            return Err(format!("{path} exists and is not a socket"));
        }
        match StdUnixStream::connect(target) {
            Ok(_) => return Err(format!("{path} is already in use by another phpbbd")),
            Err(err)
                if err.kind() == io::ErrorKind::ConnectionRefused
                    || err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(format!("Cannot probe existing socket {path}: {err}")),
        }
        fs::remove_file(target).map_err(|err| format!("unlink({path}) error: {err}"))?;
    }
    let listener =
        StdUnixListener::bind(target).map_err(|err| format!("bind({path}) error: {err}"))?;
    fs::set_permissions(target, fs::Permissions::from_mode(0o660))
        .map_err(|err| format!("chmod({path}) error: {err}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|err| format!("listen({path}) error: {err}"))?;
    let listener =
        UnixListener::from_std(listener).map_err(|err| format!("listen({path}) error: {err}"))?;
    Ok(SocketGuard {
        listener,
        path: PathBuf::from(path),
    })
}

/// What `phpbbd` needs to run, from `bbsd.conf` plus `LBBS_PHP_CLI`.
#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket: String,
    pub worker: String,
    pub phpbb_root: String,
    pub worker_count: usize,
    pub php_cli: String,
}

impl DaemonConfig {
    pub fn from_config(config: &Config) -> DaemonConfig {
        let php_cli = std::env::var_os("LBBS_PHP_CLI")
            .filter(|v| !v.is_empty())
            .map(|v| v.to_string_lossy().into_owned())
            .unwrap_or_else(|| "php".to_string());
        DaemonConfig {
            socket: config.phpbb_daemon.clone(),
            worker: config.phpbb_worker.clone(),
            phpbb_root: config.phpbb_root.clone(),
            worker_count: config.phpbb_worker_count as usize,
            php_cli,
        }
    }
}

type ClientWriter = OwnedWriteHalf;

/// One client after its request line was read, waiting in the FIFO queue.
struct QueuedClient {
    #[allow(dead_code)]
    seq: u64,
    request: Vec<u8>,
    writer: ClientWriter,
    /// Set when the client's read half reaches EOF (`phpbbd_client_check_disconnect`).
    disconnect: watch::Receiver<bool>,
}

async fn wait_disconnect(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}

/// `phpbbd_client_read_request()` (`phpbbd.c:825-899`) plus the split of the
/// socket into a response writer and a disconnect watcher.
async fn read_client(
    mut stream: UnixStream,
    seq_counter: Arc<AtomicU64>,
    tx: mpsc::UnboundedSender<QueuedClient>,
) {
    let deadline = Instant::now() + WORKER_TIMEOUT;
    let mut buf: Vec<u8> = Vec::new();
    let mut chunk = [0u8; IO_CHUNK_LEN];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        let n = match tokio::time::timeout(remaining, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return,
            Ok(Ok(n)) => n,
        };
        buf.extend_from_slice(&chunk[..n]);
        if buf.len() > REQUEST_MAX_LEN {
            let _ = stream
                .write_all(&error_end(
                    "request_too_large",
                    "request exceeds maximum length",
                ))
                .await;
            return;
        }
        if let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            buf.truncate(pos + 1);
            if buf.len() <= 1 {
                let _ = stream
                    .write_all(&error_end("invalid_request", "empty request line"))
                    .await;
                return;
            }
            let seq = seq_counter.fetch_add(1, Ordering::Relaxed) + 1;
            let (mut read_half, write_half) = stream.into_split();
            let (disc_tx, disc_rx) = watch::channel(false);
            tokio::spawn(async move {
                let mut discard = [0u8; IO_CHUNK_LEN];
                loop {
                    match read_half.read(&mut discard).await {
                        Ok(0) | Err(_) => {
                            let _ = disc_tx.send(true);
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            });
            let _ = tx.send(QueuedClient {
                seq,
                request: buf,
                writer: write_half,
                disconnect: disc_rx,
            });
            return;
        }
    }
}

#[derive(Debug, Clone, Copy)]
enum ExchangeError {
    WriteFailed,
    WorkerEof,
    ClientGone,
}

/// One worker slot: `phpbbd_worker_spawn`, `phpbbd_process_worker_in/out/err` and
/// `phpbbd_worker_clear` for a single pool member.
struct WorkerSlot {
    slot: usize,
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: Option<ChildStdout>,
    next_spawn: Instant,
}

impl WorkerSlot {
    fn new(slot: usize) -> Self {
        WorkerSlot {
            slot,
            child: None,
            stdin: None,
            stdout: None,
            next_spawn: Instant::now(),
        }
    }

    /// `phpbbd_worker_clear()` (`phpbbd.c:308-327`): kill and reap the current child
    /// and close its three pipes.
    async fn kill(&mut self) {
        self.stdin.take();
        self.stdout.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill().await;
        }
    }

    /// `phpbbd_worker_spawn()` (`phpbbd.c:394-492`): exec `php <worker>` with
    /// `LBBS_PHPBB_ROOT` set, logging its stderr lines to the error stream.
    async fn spawn(&mut self, cfg: &DaemonConfig) {
        self.kill().await;
        let mut child = match Command::new(&cfg.php_cli)
            .arg(&cfg.worker)
            .env("LBBS_PHPBB_ROOT", &cfg.phpbb_root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                tracing::error!("phpBB worker[{}] spawn() error: {}", self.slot, err);
                self.next_spawn = Instant::now() + WORKER_RESPAWN_DELAY;
                return;
            }
        };
        let pid = child.id();
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        if let Some(stderr) = stderr {
            let slot = self.slot;
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::error!("phpBB worker[{slot}] stderr: {line}");
                }
            });
        }
        self.child = Some(child);
        self.stdin = stdin;
        self.stdout = stdout;
        self.next_spawn = Instant::now();
        tracing::info!(
            "phpBB worker[{}] started (pid {})",
            self.slot,
            pid.unwrap_or(0)
        );
    }

    /// Write the request to the worker and stream stdout to the client up to and
    /// including the end line.
    async fn exchange(
        &mut self,
        request: &[u8],
        writer: &mut ClientWriter,
    ) -> Result<(), ExchangeError> {
        let stdin = self.stdin.as_mut().ok_or(ExchangeError::WriteFailed)?;
        stdin
            .write_all(request)
            .await
            .map_err(|_| ExchangeError::WriteFailed)?;
        stdin
            .flush()
            .await
            .map_err(|_| ExchangeError::WriteFailed)?;
        let stdout = self.stdout.as_mut().ok_or(ExchangeError::WorkerEof)?;
        let mut detector = EndDetector::default();
        let mut chunk = [0u8; IO_CHUNK_LEN];
        loop {
            let n = stdout
                .read(&mut chunk)
                .await
                .map_err(|_| ExchangeError::WorkerEof)?;
            if n == 0 {
                return Err(ExchangeError::WorkerEof);
            }
            let end = detector.feed(&chunk[..n]);
            writer
                .write_all(&chunk[..n])
                .await
                .map_err(|_| ExchangeError::ClientGone)?;
            if end {
                return Ok(());
            }
        }
    }

    /// The lifecycle of one pool member, taking assignments from the dispatcher
    /// and reporting itself idle after each request (`phpbbd_dispatch_clients`).
    async fn run(
        mut self,
        mut rx: mpsc::UnboundedReceiver<QueuedClient>,
        idle_tx: mpsc::UnboundedSender<usize>,
        cfg: DaemonConfig,
        mut shutdown: watch::Receiver<bool>,
    ) {
        loop {
            // `phpbbd_respawn_workers()`: an empty slot respawns on its own timer
            // even when no client is waiting, and only reports itself idle once the
            // child is up (`phpbbd_dispatch_clients` checks `w->pid > 0`).
            if self.stdin.is_none() || self.stdout.is_none() {
                tokio::select! {
                    _ = shutdown.changed() => break,
                    _ = sleep_until(self.next_spawn) => {}
                }
                self.spawn(&cfg).await;
            }
            let _ = idle_tx.send(self.slot);
            let client = tokio::select! {
                _ = shutdown.changed() => break,
                item = rx.recv() => match item { Some(c) => c, None => break },
            };

            let deadline = Instant::now() + WORKER_TIMEOUT;
            let mut disconnect = client.disconnect;
            let mut writer = client.writer;
            enum Outcome {
                Disconnect,
                Timeout,
                Exchange(Result<(), ExchangeError>),
                Shutdown,
            }
            let outcome = tokio::select! {
                _ = shutdown.changed() => Outcome::Shutdown,
                _ = wait_disconnect(&mut disconnect) => Outcome::Disconnect,
                _ = sleep_until(deadline) => Outcome::Timeout,
                r = self.exchange(&client.request, &mut writer) => Outcome::Exchange(r),
            };
            match outcome {
                Outcome::Shutdown => break,
                Outcome::Disconnect | Outcome::Exchange(Err(ExchangeError::ClientGone)) => {
                    tracing::info!(
                        "Client disconnected during worker[{}] request; killing worker",
                        self.slot
                    );
                    self.kill().await;
                    self.next_spawn = Instant::now();
                }
                Outcome::Timeout => {
                    tracing::error!("phpBB worker[{}] timed out; killing worker", self.slot);
                    self.kill().await;
                    let _ = writer
                        .write_all(&error_end("worker_timeout", "worker timed out"))
                        .await;
                    self.next_spawn = Instant::now();
                }
                Outcome::Exchange(Err(ExchangeError::WriteFailed)) => {
                    tracing::error!(
                        "phpBB worker[{}] failed: write_failed: write to worker failed",
                        self.slot
                    );
                    self.kill().await;
                    let _ = writer
                        .write_all(&error_end("write_failed", "write to worker failed"))
                        .await;
                    self.next_spawn = Instant::now() + WORKER_RESPAWN_DELAY;
                }
                Outcome::Exchange(Err(ExchangeError::WorkerEof)) => {
                    tracing::error!(
                        "phpBB worker[{}] failed: worker_exit: worker closed stdout without end record",
                        self.slot
                    );
                    self.kill().await;
                    let _ = writer
                        .write_all(&error_end(
                            "worker_exit",
                            "worker closed stdout without end record",
                        ))
                        .await;
                    self.next_spawn = Instant::now() + WORKER_RESPAWN_DELAY;
                }
                Outcome::Exchange(Ok(())) => {}
            }
        }
        self.kill().await;
    }
}

/// Run the daemon until `shutdown` fires. The caller installs the log sink and
/// reopens it on `SIGHUP`.
pub async fn serve(cfg: DaemonConfig, mut shutdown: watch::Receiver<bool>) -> Result<(), String> {
    let guard = open_socket(&cfg.socket)?;
    let (tx, mut queue_rx) = mpsc::unbounded_channel();
    let (idle_tx, mut idle_rx) = mpsc::unbounded_channel();
    let seq = Arc::new(AtomicU64::new(0));

    // One dispatcher assigns the oldest waiting client to the lowest-numbered
    // idle worker, matching `phpbbd_find_waiting_client` + `phpbbd_dispatch_clients`.
    let mut slot_txs = Vec::with_capacity(cfg.worker_count);
    let mut slots = Vec::with_capacity(cfg.worker_count);
    for i in 0..cfg.worker_count {
        let (slot_tx, slot_rx) = mpsc::unbounded_channel();
        slot_txs.push(slot_tx);
        slots.push(tokio::spawn(WorkerSlot::new(i).run(
            slot_rx,
            idle_tx.clone(),
            cfg.clone(),
            shutdown.clone(),
        )));
    }
    drop(idle_tx);
    let dispatcher = tokio::spawn({
        let mut shutdown = shutdown.clone();
        let senders = slot_txs.clone();
        let mut idle = vec![true; cfg.worker_count];
        async move {
            while let Some(client) = queue_rx.recv().await {
                loop {
                    while let Ok(slot) = idle_rx.try_recv() {
                        idle[slot] = true;
                    }
                    if let Some(slot) = idle.iter().position(|&ready| ready) {
                        idle[slot] = false;
                        let _ = senders[slot].send(client);
                        break;
                    }
                    tokio::select! {
                        maybe = idle_rx.recv() => match maybe {
                            Some(slot) => idle[slot] = true,
                            None => return,
                        },
                        _ = shutdown.changed() => return,
                    }
                }
            }
        }
    });

    tracing::info!(
        "phpbbd ready: socket={} workers={} worker={} root={}",
        cfg.socket,
        cfg.worker_count,
        cfg.worker,
        cfg.phpbb_root
    );

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            accepted = guard.listener.accept() => match accepted {
                Ok((stream, _)) => {
                    let tx = tx.clone();
                    let seq = Arc::clone(&seq);
                    tokio::spawn(read_client(stream, seq, tx));
                }
                Err(err) => {
                    tracing::error!("accept() error: {err}");
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            },
        }
    }

    tracing::info!("Shutting down: closing clients and workers");
    drop(tx);
    dispatcher.abort();
    drop(slot_txs);
    let mut remaining = slots;
    let _ = tokio::time::timeout(Duration::from_millis(2000), async {
        for slot in &mut remaining {
            let _ = slot.await;
        }
    })
    .await;
    for slot in remaining {
        slot.abort();
    }
    drop(guard);
    tracing::info!("phpbbd stopped");
    Ok(())
}

#[cfg(test)]
#[path = "../tests/test_phpbbd.rs"]
mod tests;
