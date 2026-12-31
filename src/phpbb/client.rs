/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2003-2008, 2026-2027 Ling YE <leaflet@leafok.com> */
//! The phpBB connector client: newline-delimited JSON against `lbbs-worker.php`.
//!
//! Mirrors `utils/phpbb/backend_phpbb_client.c`. Every exchange is one request
//! line (`{"action":…,…}`) answered by record lines and a final
//! `{"type":"end",…}` line; the end line carries `ok`/`error`/`error_message`
//! (`:505-528`). Two transports, chosen at create time: a resident `php` child
//! over stdio pipes (`worker_start`, `:590-681`) or a fresh AF_UNIX connection to
//! `phpbbd` per request (`daemon_connect`, `:805-895`), dispatched like C's
//! `run_worker` (`:1340-1351`).
//!
//! # Deviations from C
//!
//! * C gives every session process its own resident worker; this port shares one
//!   per server process and serialises requests under an async mutex. The worker
//!   protocol is stateless between requests (every call passes `uid`/`client_ip`),
//!   so only throughput differs.
//! * Record string fields keep their full decoded length instead of being cut at
//!   the C `char[…]` sizes (`backend_phpbb_client.h:29-138`); consumers that write
//!   them into fixed-size destinations apply the same caps as C.
//! * The end-line buffer caps (`end[1024]`/`end[2048]`, `BBS_BACKEND_FETCH_END_MAX`
//!   `backend_phpbb_client.h:51`) are not enforced: a response line is kept whole,
//!   so a fetch message larger than 1 MiB survives here but was truncated in C.

use serde_json::{Map, Value};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::Mutex;
use tokio::time::{Duration, Instant, timeout};

/// `BBS_BACKEND_WORKER_TIMEOUT_SEC` (`backend_phpbb_client.h:25`): each request gets
/// this deadline for its write phase and again for its read phase (`backend_phpbb_client.c:943`, `:977`).
const WORKER_TIMEOUT: Duration = Duration::from_secs(30);

/// `BBS_BACKEND_MODERATOR_MAX` (`backend_phpbb_client.h:27`): the board record only
/// reads `moderator_1`…`moderator_3` (`backend_phpbb_client.c:1637-1650`).
pub const MODERATOR_MAX: usize = 3;

/// `BBS_BACKEND_ATTACHMENT_MAX` (`backend_phpbb_client.h:26`): attachment fields are
/// read as `attach_%d_id`/`attach_%d_filename`/`attach_%d_size` up to this count (`backend_phpbb_client.c:1729-1746`).
pub const ATTACHMENT_MAX: usize = 64;

/// `run_cursor_action` clamps an explicit limit to 1000 and falls back to
/// `BBS_phpbb_batch_limit_default` (`backend_phpbb_client.h:51`, `backend_phpbb_client.c:1815`).
const BATCH_LIMIT_CLAMP: i64 = 1000;
const BATCH_LIMIT_DEFAULT: i64 = 1000;

/// `set_err` (`backend_phpbb_client.c:481-503`): `"code: msg"` when both parts are
/// present, otherwise whichever one carries text.
pub(crate) fn set_err(code: &str, msg: &str) -> String {
    match (code.is_empty(), msg.is_empty()) {
        (false, false) => format!("{code}: {msg}"),
        (false, true) => code.to_string(),
        (true, false) => msg.to_string(),
        (true, true) => String::new(),
    }
}

/// `json_get` (`backend_phpbb_client.c:263-410`) read as C saw it: string values
/// arrive unescaped, every other scalar as its raw token text (`true`, `null`,
/// digits), and a missing key as [`None`].
fn json_get_token<'a>(line: &'a Value, key: &str) -> Option<std::borrow::Cow<'a, str>> {
    match line.get(key)? {
        Value::String(s) => Some(std::borrow::Cow::Owned(s.clone())),
        Value::Number(n) => Some(std::borrow::Cow::Owned(n.to_string())),
        Value::Bool(b) => Some(std::borrow::Cow::Borrowed(if *b {
            "true"
        } else {
            "false"
        })),
        Value::Null => Some(std::borrow::Cow::Borrowed("null")),
        // C's substring scan could match inside a nested object; worker records are
        // flat, so aggregate values simply carry no scalar to copy.
        Value::Object(_) | Value::Array(_) => None,
    }
}

/// The string half of `json_get`: any scalar token's text.
pub fn json_get_string(line: &Value, key: &str) -> Option<String> {
    json_get_token(line, key).map(|c| c.into_owned())
}

/// `json_get_int64` (`backend_phpbb_client.c:412-430`): `strtoll` over the token, so
/// numbers parse, numeric strings parse, and `true`/`false`/`null` fail (the field
/// then keeps its zeroed default).
pub fn json_get_i64(line: &Value, key: &str) -> Option<i64> {
    let token = json_get_token(line, key)?;
    let token = token.trim_start();
    let (sign, rest) = match token.as_bytes().first() {
        Some(b'-') => (-1i64, &token[1..]),
        Some(b'+') => (1, &token[1..]),
        _ => (1, token),
    };
    // strtoll consumed the leading digits and failed only when there were none.
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        return None;
    }
    digits.parse::<i64>().ok().map(|v| sign * v)
}

/// `json_get_int` (`backend_phpbb_client.c:432-442`): the i64 truncated to C `int`.
pub fn json_get_int(line: &Value, key: &str) -> Option<i32> {
    json_get_i64(line, key).map(|v| v as i32)
}

/// `BBS_BACKEND_USER` (`backend_phpbb_client.h:29-38`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendUser {
    pub uid: i32,
    pub username: String,
    pub email: String,
    pub timezone: String,
    pub user_type: i32,
    pub group_id: i32,
    pub user_posts: i32,
    pub is_admin: i32,
}

/// `BBS_BACKEND_BOARD` (`backend_phpbb_client.h:40-55`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendBoard {
    pub board_id: i32,
    pub parent_id: i32,
    pub board_type: i32,
    pub status: i32,
    pub article_count: i32,
    pub can_read: i32,
    pub can_post: i32,
    pub can_reply: i32,
    pub can_moderate: i32,
    pub name: String,
    pub title: String,
    pub moderators: Vec<String>,
}

/// `BBS_BACKEND_ONLINE_USER` (`backend_phpbb_client.h:57-66`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendOnlineUser {
    pub uid: i32,
    pub username: String,
    pub session_id: String,
    pub ip: String,
    pub current_action: String,
    pub login_tm: i64,
    pub last_tm: i64,
}

/// `BBS_BACKEND_USER_LIST_ITEM` (`backend_phpbb_client.h:68-76`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendUserListItem {
    pub uid: i32,
    pub username: String,
    pub signup_dt: i64,
    pub last_login_dt: i64,
    pub birthday: i64,
    pub exp: i32,
}

/// `BBS_BACKEND_ATTACHMENT` (`backend_phpbb_client.h:78-82`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendAttachment {
    pub attach_id: i64,
    pub size: i64,
    pub filename: String,
}

/// `BBS_BACKEND_ARTICLE` (`backend_phpbb_client.h:84-110`): one `article` or
/// `change` record of a snapshot/changes page.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendArticle {
    pub record_type: String,
    pub article_id: i64,
    pub thread_id: i64,
    pub board_id: i64,
    pub parent_post_id: i64,
    pub change_id: i64,
    pub sub_dt: i64,
    pub poster_id: i32,
    pub visible: i32,
    pub lock: i32,
    pub ontop: i32,
    pub transship: i32,
    pub post_visibility: i32,
    pub topic_visibility: i32,
    pub attachments: Vec<BackendAttachment>,
    pub action: String,
    pub entity: String,
    pub revision: String,
    pub title: String,
    pub author: String,
    pub sub_ip: String,
    pub bbcode_uid: String,
    pub content: String,
}

/// `BBS_BACKEND_PING` (`backend_phpbb_client.h:112-118`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendPing {
    pub worker_version: String,
    pub phpbb_version: String,
    pub table_prefix: String,
    pub change_log_exists: bool,
}

/// `BBS_BACKEND_REPLY` (`backend_phpbb_client.h:120-127`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendReply {
    pub post_id: i64,
    pub topic_id: i64,
    pub forum_id: i64,
    pub revision: String,
    pub redirect: String,
}

/// `BBS_BACKEND_POST` (`backend_phpbb_client.h:129-138`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BackendPost {
    pub post_id: i64,
    pub topic_id: i64,
    pub forum_id: i64,
    pub poster_id: i32,
    pub reply_note: i32,
    pub subject: String,
    pub revision: String,
    pub content: String,
}

/// Outcome of reading one response stream: the end line, or the C `set_err` text.
type WorkerResult<T> = Result<T, String>;

/// The record visitor: return non-zero to abort with `callback_aborted`, as the C
/// line callbacks' non-zero return does (`backend_phpbb_client.c:1063-1067`, `:1292-1296`).
type LineHandler<'a> = &'a mut (dyn FnMut(&Value) -> i32 + Send);

/// `build_action_request` (`backend_phpbb_client.c:1353-1365`) plus the
/// `sbuf_append_field_*` builders (`:1367-1390`): an object starting with `action`.
pub(crate) fn request(action: &str) -> RequestBuilder {
    RequestBuilder {
        fields: Map::new(),
        action: action.to_string(),
    }
}

pub(crate) struct RequestBuilder {
    fields: Map<String, Value>,
    action: String,
}

impl RequestBuilder {
    pub fn str(mut self, key: &str, value: &str) -> Self {
        // C passes "" for a NULL field (`backend_phpbb_client.c:1372`).
        self.fields.insert(key.into(), value.into());
        self
    }

    pub fn int(mut self, key: &str, value: i64) -> Self {
        self.fields.insert(key.into(), value.into());
        self
    }

    pub fn ints(mut self, key: &str, values: &[i32]) -> Self {
        let items: Vec<Value> = values.iter().copied().map(Value::from).collect();
        self.fields.insert(key.into(), Value::Array(items));
        self
    }

    pub fn build(self) -> String {
        let mut obj = Map::new();
        obj.insert("action".into(), self.action.into());
        for (k, v) in self.fields {
            obj.insert(k, v);
        }
        // C's manual builder emits no spaces (`backend_phpbb_client.c:1357`); serde_json's compact form matches.
        serde_json::to_string(&Value::Object(obj)).expect("json object serialises")
    }
}

/// Split the byte stream on `\n` with C's line hygiene: trim trailing `\r`/`\n`,
/// skip empty lines, and stop at the line whose `type` token is `end`. Malformed
/// JSON reaches the handler as `Value::Null` — the same no-keys line C handed the
/// callbacks, which every record parser ignores.
struct LineReader {
    pending: Vec<u8>,
}

enum Feed {
    More,
    /// The end line arrived; its text.
    End(String),
    /// The handler returned non-zero.
    Aborted,
}

impl LineReader {
    fn new() -> Self {
        Self {
            pending: Vec::new(),
        }
    }

    fn feed(&mut self, data: &[u8], cb: LineHandler<'_>) -> Feed {
        self.pending.extend_from_slice(data);
        while let Some(at) = self.pending.iter().position(|b| *b == b'\n') {
            let raw = self.pending.drain(..=at).collect::<Vec<u8>>();
            let mut text = raw;
            while matches!(text.last(), Some(b'\n') | Some(b'\r')) {
                text.pop();
            }
            if text.is_empty() {
                continue;
            }
            // C compares the type through a 16-byte buffer (`backend_phpbb_client.c:1045`, `:1056`), which
            // only ever matches the exact word: a longer "end…" cannot equal it.
            let record: Value = serde_json::from_slice(&text).unwrap_or(Value::Null);
            if json_get_string(&record, "type").is_some_and(|t| t == "end") {
                self.pending.clear();
                return Feed::End(String::from_utf8_lossy(&text).into_owned());
            }
            if cb(&record) != 0 {
                return Feed::Aborted;
            }
        }
        Feed::More
    }
}

/// `parse_end_line` (`backend_phpbb_client.c:505-528`): ok must read exactly
/// `true`; a failure carries the `error`/`error_message` pair.
fn parse_end_line(end: &Value) -> WorkerResult<()> {
    let is_ok = json_get_string(end, "ok").is_some_and(|v| v == "true");
    if is_ok {
        return Ok(());
    }
    let code = json_get_string(end, "error").unwrap_or_default();
    let msg = json_get_string(end, "error_message").unwrap_or_default();
    Err(set_err(&code, &msg))
}

struct DirectWorker {
    child: tokio::process::Child,
    stdin: tokio::process::ChildStdin,
    stdout: tokio::process::ChildStdout,
    stderr: tokio::process::ChildStderr,
}

enum Transport {
    /// The resident `php lbbs-worker.php` child (`run_worker_direct`, `backend_phpbb_client.c:897-1136`).
    Direct(Mutex<Option<DirectWorker>>),
    /// Connect to the phpbbd Unix socket per request (`run_daemon`, `:1138-1338`).
    #[cfg(unix)]
    Daemon(std::path::PathBuf),
    /// A daemon socket was configured on a platform this port builds AF_UNIX for.
    #[cfg(not(unix))]
    DaemonUnsupported,
}

/// One backend instance: the C `BBS_BACKEND_PHPBB` (`backend_phpbb_client.c:44-56`).
pub struct PhpbbClient {
    worker_path: String,
    phpbb_root: String,
    php_cli: String,
    transport: Transport,
    /// `board_url`/`board_url_loaded` (`:54-55`): fetched once, trailing slashes cut.
    board_url: Mutex<Option<String>>,
}

// The transport's live worker handle and the board-url cache are not printable state,
// the way the C handle's internals are not.
impl std::fmt::Debug for PhpbbClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhpbbClient")
            .field("worker_path", &self.worker_path)
            .field("phpbb_root", &self.phpbb_root)
            .field("php_cli", &self.php_cli)
            .finish_non_exhaustive()
    }
}

/// The end line of one exchange: the parsed record plus the raw text, which C
/// substring-searches for `"lbbs_change_log":true` (`backend_phpbb_client.c:1497`).
pub struct EndLine {
    pub raw: String,
    pub value: Value,
}

impl std::ops::Deref for EndLine {
    type Target = Value;
    fn deref(&self) -> &Value {
        &self.value
    }
}

impl PhpbbClient {
    /// `bbs_backend_phpbb_create` (`backend_phpbb_client.c:1392-1423`): `LBBS_PHP_CLI`
    /// selects the php binary (`:1396`), and without a daemon socket the worker path
    /// is required (`:1399-1402`).
    pub fn create(worker_path: &str, phpbb_root: &str, daemon_socket: &str) -> Option<Self> {
        if daemon_socket.is_empty() && worker_path.is_empty() {
            return None;
        }
        let php_cli = std::env::var("LBBS_PHP_CLI")
            .ok()
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "php".to_string());
        let transport = if daemon_socket.is_empty() {
            Transport::Direct(Mutex::new(None))
        } else {
            #[cfg(unix)]
            {
                Transport::Daemon(std::path::PathBuf::from(daemon_socket))
            }
            #[cfg(not(unix))]
            {
                Transport::DaemonUnsupported
            }
        };
        Some(Self {
            worker_path: worker_path.to_string(),
            phpbb_root: phpbb_root.to_string(),
            php_cli,
            transport,
            board_url: Mutex::new(None),
        })
    }

    /// `run_worker` (`backend_phpbb_client.c:1340-1351`). The transport-level failures
    /// already carry their `set_err` text, and a `{"ok":false,…}` end line returns its
    /// `error`/`error_message`.
    async fn run_worker(&self, request: &str, cb: LineHandler<'_>) -> WorkerResult<EndLine> {
        let raw = match &self.transport {
            Transport::Direct(_) => self.run_direct(request, cb).await,
            #[cfg(unix)]
            Transport::Daemon(path) => self.run_daemon(path, request, cb).await,
            #[cfg(not(unix))]
            Transport::DaemonUnsupported => Err(set_err("invalid_arg", "empty daemon socket path")),
        }?;
        let value: Value = serde_json::from_str(&raw).unwrap_or(Value::Null);
        let end = EndLine { raw, value };
        parse_end_line(&end)?;
        Ok(end)
    }

    /// `run_worker_direct` (`backend_phpbb_client.c:897-1136`).
    async fn run_direct(&self, request: &str, cb: LineHandler<'_>) -> WorkerResult<String> {
        let Transport::Direct(state) = &self.transport else {
            unreachable!("run_direct is only called for the direct transport");
        };
        let mut guard = state.lock().await;

        // `backend_phpbb_client.c:938-948`: a child that already died is discarded, then one is started.
        if let Some(w) = guard.as_mut() {
            match w.child.try_wait() {
                Ok(Some(_)) | Err(_) => {
                    kill_worker(w).await;
                    *guard = None;
                }
                Ok(None) => {}
            }
        }
        if guard.is_none() {
            *guard = Some(self.worker_start()?);
        }

        // Write phase: a fresh 30 s deadline (`backend_phpbb_client.c:943-962`); zero bytes written without
        // a timeout retry once after a restart (`:951-960`, `:1127-1129`).
        let req_line = format!("{request}\n");
        let mut attempt = 0;
        loop {
            let w = guard.as_mut().expect("worker started above");
            let wrote = timeout(WORKER_TIMEOUT, async {
                match w.stdin.write_all(req_line.as_bytes()).await {
                    Ok(()) => w.stdin.flush().await,
                    Err(e) => Err(e),
                }
            })
            .await;
            match wrote {
                Ok(Ok(())) => break,
                Ok(Err(e)) => {
                    // worker_write_fd retried EINTR, so anything surfacing here lost
                    // the pipe; C's can_retry only held for pre-timeout failures.
                    let can_retry = attempt == 0 && e.kind() != std::io::ErrorKind::TimedOut;
                    kill_worker(w).await;
                    *guard = None;
                    if can_retry {
                        attempt += 1;
                        *guard = Some(self.worker_start()?);
                        continue;
                    }
                    return Err(set_err("write_failed", &e.to_string()));
                }
                Err(_) => {
                    kill_worker(guard.as_mut().expect("worker still boxed above")).await;
                    *guard = None;
                    return Err(set_err("worker_timeout", "worker timed out"));
                }
            }
        }

        let w = guard.as_mut().expect("request written to worker");
        let result = self.response_direct(w, cb).await;
        if result.is_err() {
            // `response_abort` (`backend_phpbb_client.c:1127-1129`) kills the child; the next call restarts it.
            kill_worker(w).await;
            *guard = None;
        }
        result
    }

    /// `worker_start` (`backend_phpbb_client.c:590-681`): piped stdio,
    /// `LBBS_PHPBB_ROOT` only when the root is set (`:633-636`), `PR_SET_PDEATHSIG`
    /// on Linux (`:630-632`), `FD_CLOEXEC` on every fd (`:662-664`).
    fn worker_start(&self) -> WorkerResult<DirectWorker> {
        let mut cmd = tokio::process::Command::new(&self.php_cli);
        cmd.arg(&self.worker_path)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true);
        if !self.phpbb_root.is_empty() {
            cmd.env("LBBS_PHPBB_ROOT", &self.phpbb_root);
        }
        #[cfg(all(unix, target_os = "linux"))]
        unsafe {
            cmd.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        // C reports fork_failed for the fork and pipe_failed for the pipes; spawn
        // collapses both onto one failure point.
        let mut child = cmd
            .spawn()
            .map_err(|e| set_err("fork_failed", &e.to_string()))?;
        Ok(DirectWorker {
            stdin: child.stdin.take().expect("piped stdin"),
            stdout: child.stdout.take().expect("piped stdout"),
            stderr: child.stderr.take().expect("piped stderr"),
            child,
        })
    }

    /// The read half of `run_worker_direct` (`backend_phpbb_client.c:975-1125`):
    /// poll stdout records and stderr diagnostics until the end line, both pipes
    /// closed, or the deadline; stderr text only becomes the error when no end
    /// line arrived (`:1104-1111`).
    async fn response_direct(
        &self,
        w: &mut DirectWorker,
        cb: LineHandler<'_>,
    ) -> WorkerResult<String> {
        let mut reader = LineReader::new();
        let mut errbuf: Vec<u8> = Vec::new();
        let mut out_open = true;
        let mut err_open = true;
        let deadline = Instant::now() + WORKER_TIMEOUT;
        let mut abort: Option<String> = None;

        while abort.is_none() && (out_open || err_open) {
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                abort = Some(set_err("worker_timeout", "worker timed out"));
                break;
            };
            let mut out_chunk = [0u8; 4096];
            let mut err_chunk = [0u8; 4096];
            let read = timeout(remaining, async {
                if out_open && err_open {
                    tokio::select! {
                        r = w.stdout.read(&mut out_chunk) => r.map(|n| (n, 0u8)),
                        r = w.stderr.read(&mut err_chunk) => r.map(|n| (n, 1u8)),
                    }
                } else if out_open {
                    w.stdout.read(&mut out_chunk).await.map(|n| (n, 0u8))
                } else {
                    w.stderr.read(&mut err_chunk).await.map(|n| (n, 1u8))
                }
            })
            .await;
            let (n, side) = match read {
                Err(_) => {
                    abort = Some(set_err("worker_timeout", "worker timed out"));
                    break;
                }
                Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Ok(Err(_)) => {
                    if out_open {
                        out_open = false;
                    }
                    if err_open {
                        err_open = false;
                    }
                    continue;
                }
                Ok(Ok(pair)) => pair,
            };
            if side == 0 {
                if n == 0 {
                    out_open = false;
                    continue;
                }
                match reader.feed(&out_chunk[..n], cb) {
                    Feed::End(line) => return Ok(line),
                    Feed::Aborted => {
                        abort = Some(set_err("callback_aborted", "record callback aborted"));
                        break;
                    }
                    Feed::More => {}
                }
            } else {
                if n == 0 {
                    err_open = false;
                    continue;
                }
                errbuf.extend_from_slice(&err_chunk[..n]);
            }
        }

        match abort {
            Some(e) => Err(e),
            None => {
                // `backend_phpbb_client.c:1098-1113`: only without an end line and without a prior error
                // does the collected stderr become `worker_exit`.
                let stderr_text = String::from_utf8_lossy(&errbuf).into_owned();
                let trimmed = stderr_text.trim_end();
                if !trimmed.is_empty() {
                    Err(set_err("worker_exit", trimmed))
                } else {
                    Err(set_err("worker_exit", "worker produced no end record"))
                }
            }
        }
    }

    /// `run_daemon` (`backend_phpbb_client.c:1138-1338`): one connection per request
    /// carrying the same line protocol over a single socket.
    #[cfg(unix)]
    async fn run_daemon(
        &self,
        path: &std::path::Path,
        request: &str,
        mut cb: LineHandler<'_>,
    ) -> WorkerResult<String> {
        if path.as_os_str().is_empty() {
            return Err(set_err("invalid_arg", "empty daemon socket path"));
        }

        let req_line = format!("{request}\n");
        // C runs connect and write against one deadline that starts before the
        // connect (`backend_phpbb_client.c:1176`), and retries once when the connect or a zero-byte write
        // fails without a timeout (`:1183-1191`, `:1200-1206`).
        let mut retries = 0;
        loop {
            let started = Instant::now();
            let deadline = started + WORKER_TIMEOUT;
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(set_err("worker_timeout", "daemon connect timed out"));
            };
            let stream = match timeout(remaining, tokio::net::UnixStream::connect(path)).await {
                Err(_) => return Err(set_err("worker_timeout", "daemon connect timed out")),
                Ok(Err(_)) if retries == 0 => {
                    // A closed listener retries once, like the C loop's first failure.
                    retries += 1;
                    continue;
                }
                Ok(Err(e)) => return Err(set_err("connect_failed", &e.to_string())),
                Ok(Ok(s)) => s,
            };
            let mut stream = stream;
            let wrote = timeout(
                deadline.saturating_duration_since(Instant::now()),
                stream.write_all(req_line.as_bytes()),
            )
            .await;
            match wrote {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    // A daemon write cannot be attributed to partial progress here;
                    // C retried only when zero bytes had gone out (`:1200-1206`).
                    return Err(set_err("write_failed", &e.to_string()));
                }
                Err(_) => return Err(set_err("worker_timeout", "daemon timed out")),
            }

            // Fresh deadline for the read phase (`backend_phpbb_client.c:1211`).
            let read_deadline = Instant::now() + WORKER_TIMEOUT;
            let mut reader = LineReader::new();
            loop {
                let Some(remaining) = read_deadline.checked_duration_since(Instant::now()) else {
                    return Err(set_err("worker_timeout", "daemon timed out"));
                };
                let mut chunk = [0u8; 4096];
                let read = timeout(remaining, stream.read(&mut chunk)).await;
                let n = match read {
                    Err(_) => return Err(set_err("worker_timeout", "daemon timed out")),
                    Ok(Err(e)) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Ok(Err(_)) => {
                        return Err(set_err(
                            "worker_exit",
                            "daemon closed connection without end record",
                        ));
                    }
                    Ok(Ok(0)) => {
                        return Err(set_err(
                            "worker_exit",
                            "daemon closed connection without end record",
                        ));
                    }
                    Ok(Ok(n)) => n,
                };
                match reader.feed(&chunk[..n], &mut cb) {
                    Feed::End(line) => return Ok(line),
                    Feed::Aborted => {
                        return Err(set_err("callback_aborted", "record callback aborted"));
                    }
                    Feed::More => {}
                }
            }
        }
    }

    /// `bbs_backend_phpbb_ping` (`backend_phpbb_client.c:1469-1499`).
    pub async fn ping(&self) -> WorkerResult<BackendPing> {
        let end = self
            .run_worker(&request("ping").build(), &mut |_| 0)
            .await?;
        let mut ping = BackendPing::default();
        ping.worker_version = json_get_string(&end, "worker_version").unwrap_or_default();
        ping.phpbb_version = json_get_string(&end, "phpbb_version").unwrap_or_default();
        ping.table_prefix = json_get_string(&end, "table_prefix").unwrap_or_default();
        // C string-searches the raw end line for the exact unspaced pair (`:1497`).
        ping.change_log_exists = end.raw.contains(r#""lbbs_change_log":true"#);
        Ok(ping)
    }

    /// `bbs_backend_phpbb_board_url` (`backend_phpbb_client.c:1501-1555`): cached,
    /// trailing slashes cut, empty answers are an `invalid_response` error.
    pub async fn board_url(&self) -> WorkerResult<String> {
        let mut cached = self.board_url.lock().await;
        if let Some(url) = cached.as_ref() {
            return Ok(url.clone());
        }
        let end = self
            .run_worker(&request("board_url").build(), &mut |_| 0)
            .await?;
        let Some(mut url) = json_get_string(&end, "board_url") else {
            return Err(set_err("invalid_response", "board_url missing"));
        };
        while url.ends_with('/') {
            url.pop();
        }
        if url.is_empty() {
            return Err(set_err("invalid_response", "board_url is empty"));
        }
        *cached = Some(url.clone());
        Ok(url)
    }

    /// `bbs_backend_phpbb_auth` (`backend_phpbb_client.c:1557-1600`).
    pub async fn auth(
        &self,
        username: &str,
        password: &str,
        client_ip: &str,
    ) -> WorkerResult<BackendUser> {
        let req = request("auth")
            .str("username", username)
            .str("password", password)
            .str("client_ip", client_ip)
            .build();
        let end = self.run_worker(&req, &mut |_| 0).await?;
        Ok(BackendUser {
            uid: json_get_i64(&end, "uid").map(|v| v as i32).unwrap_or(0),
            username: json_get_string(&end, "username").unwrap_or_default(),
            email: json_get_string(&end, "email").unwrap_or_default(),
            timezone: json_get_string(&end, "timezone").unwrap_or_default(),
            user_type: json_get_int(&end, "user_type").unwrap_or(0),
            group_id: json_get_int(&end, "group_id").unwrap_or(0),
            user_posts: json_get_int(&end, "user_posts").unwrap_or(0),
            is_admin: json_get_int(&end, "is_admin").unwrap_or(0),
        })
    }

    /// `bbs_backend_phpbb_boards` (`backend_phpbb_client.c:1602-1693`).
    pub async fn boards(&self, uid: i32, client_ip: &str) -> WorkerResult<Vec<BackendBoard>> {
        let req = request("boards")
            .int("uid", uid as i64)
            .str("client_ip", client_ip)
            .build();
        let mut boards: Vec<BackendBoard> = Vec::new();
        self.run_worker(&req, &mut |line| {
            // A line without a type token, or with another one, is not a board (`:1619`).
            if !json_get_string(line, "type").is_some_and(|t| t == "board") {
                return 0;
            }
            let mut board = BackendBoard {
                board_id: json_get_int(line, "board_id").unwrap_or(0),
                parent_id: json_get_int(line, "parent_id").unwrap_or(0),
                board_type: json_get_int(line, "forum_type").unwrap_or(0),
                status: json_get_int(line, "status").unwrap_or(0),
                article_count: json_get_int(line, "article_count").unwrap_or(0),
                can_read: json_get_int(line, "can_read").unwrap_or(0),
                can_post: json_get_int(line, "can_post").unwrap_or(0),
                can_reply: json_get_int(line, "can_reply").unwrap_or(0),
                can_moderate: json_get_int(line, "can_moderate").unwrap_or(0),
                name: json_get_string(line, "name").unwrap_or_default(),
                title: json_get_string(line, "title").unwrap_or_default(),
                moderators: Vec::new(),
            };
            // C clamps the count to 0..=3 and reads 1-based moderator_N keys (`:1635-1650`).
            let count = json_get_int(line, "moderator_count")
                .unwrap_or(0)
                .clamp(0, MODERATOR_MAX as i32);
            for i in 0..count {
                let key = format!("moderator_{}", i + 1);
                board
                    .moderators
                    .push(json_get_string(line, &key).unwrap_or_default());
            }
            boards.push(board);
            0
        })
        .await?;
        Ok(boards)
    }

    /// `bbs_backend_phpbb_snapshot` / `bbs_backend_phpbb_changes` through
    /// `run_cursor_action` (`backend_phpbb_client.c:1800-1867`).
    pub async fn snapshot(
        &self,
        cursor: &str,
        limit: i64,
        articles: &mut Vec<BackendArticle>,
    ) -> WorkerResult<(String, i32)> {
        self.run_cursor("snapshot", cursor, limit, articles).await
    }

    pub async fn changes(
        &self,
        cursor: &str,
        limit: i64,
        articles: &mut Vec<BackendArticle>,
    ) -> WorkerResult<(String, i32)> {
        self.run_cursor("changes", cursor, limit, articles).await
    }

    async fn run_cursor(
        &self,
        action: &str,
        cursor: &str,
        limit: i64,
        articles: &mut Vec<BackendArticle>,
    ) -> WorkerResult<(String, i32)> {
        // limit <= 0 uses the default, > 1000 the clamp (`backend_phpbb_client.c:1815`).
        let limit_use = if limit > 0 {
            limit.min(BATCH_LIMIT_CLAMP)
        } else {
            BATCH_LIMIT_DEFAULT
        };
        let cursor_use = if cursor.is_empty() { "0" } else { cursor };
        let req = request(action)
            .str("cursor", cursor_use)
            .int("limit", limit_use)
            .build();
        let mut collected: Vec<BackendArticle> = Vec::new();
        let end = self
            .run_worker(&req, &mut |line| {
                if let Some(article) = parse_article(line) {
                    collected.push(article);
                }
                0
            })
            .await?;
        let next_cursor = json_get_string(&end, "next_cursor").unwrap_or_default();
        let has_more = json_get_int(&end, "has_more").unwrap_or(0);
        articles.extend(collected);
        Ok((next_cursor, has_more))
    }

    /// `bbs_backend_phpbb_cursor` (`backend_phpbb_client.c:1869-1898`).
    pub async fn cursor(&self) -> WorkerResult<String> {
        let end = self
            .run_worker(&request("cursor").build(), &mut |_| 0)
            .await?;
        Ok(json_get_string(&end, "cursor").unwrap_or_else(|| "0".into()))
    }

    /// `bbs_backend_phpbb_online_update` (`backend_phpbb_client.c:1900-1942`): the
    /// worker may answer with a fresh session id.
    pub async fn online_update(
        &self,
        uid: i32,
        session_id: &str,
        current_action: &str,
        forum_id: i32,
        start_time: i64,
        client_ip: &str,
    ) -> WorkerResult<String> {
        let req = request("online")
            .int("uid", uid as i64)
            .str("session_id", session_id)
            .str("current_action", current_action)
            .int("forum_id", forum_id as i64)
            .int("start_time", start_time)
            .str("client_ip", client_ip)
            .build();
        let end = self.run_worker(&req, &mut |_| 0).await?;
        Ok(json_get_string(&end, "session_id").unwrap_or_default())
    }

    /// `bbs_backend_phpbb_online_delete` (`backend_phpbb_client.c:1944-1973`).
    pub async fn online_delete(
        &self,
        uid: i32,
        session_id: &str,
        client_ip: &str,
    ) -> WorkerResult<()> {
        let req = request("offline")
            .int("uid", uid as i64)
            .str("session_id", session_id)
            .str("client_ip", client_ip)
            .build();
        self.run_worker(&req, &mut |_| 0).await?;
        Ok(())
    }

    /// `bbs_backend_phpbb_online_list` (`backend_phpbb_client.c:1975-2045`).
    pub async fn online_list(&self) -> WorkerResult<(Vec<BackendOnlineUser>, i32)> {
        let mut users: Vec<BackendOnlineUser> = Vec::new();
        let end = self
            .run_worker(&request("online_list").build(), &mut |line| {
                if json_get_string(line, "type").is_some_and(|t| t == "online_user") {
                    users.push(BackendOnlineUser {
                        uid: json_get_int(line, "uid").unwrap_or(0),
                        username: json_get_string(line, "username").unwrap_or_default(),
                        session_id: json_get_string(line, "session_id").unwrap_or_default(),
                        ip: json_get_string(line, "ip").unwrap_or_default(),
                        current_action: json_get_string(line, "current_action").unwrap_or_default(),
                        login_tm: json_get_i64(line, "login_tm").unwrap_or(0),
                        last_tm: json_get_i64(line, "last_tm").unwrap_or(0),
                    });
                }
                0
            })
            .await?;
        Ok((users, json_get_int(&end, "guest_count").unwrap_or(0)))
    }

    /// `bbs_backend_phpbb_user_list` (`backend_phpbb_client.c:2047-2109`).
    pub async fn user_list(&self) -> WorkerResult<Vec<BackendUserListItem>> {
        let mut users: Vec<BackendUserListItem> = Vec::new();
        self.run_worker(&request("user_list").build(), &mut |line| {
            if json_get_string(line, "type").is_some_and(|t| t == "user") {
                users.push(BackendUserListItem {
                    uid: json_get_int(line, "uid").unwrap_or(0),
                    username: json_get_string(line, "username").unwrap_or_default(),
                    signup_dt: json_get_i64(line, "signup_dt").unwrap_or(0),
                    last_login_dt: json_get_i64(line, "last_login_dt").unwrap_or(0),
                    birthday: json_get_i64(line, "birthday").unwrap_or(0),
                    exp: json_get_int(line, "exp").unwrap_or(0),
                });
            }
            0
        })
        .await?;
        Ok(users)
    }

    /// `bbs_backend_phpbb_view_log_load` (`backend_phpbb_client.c:2111-2199`): a
    /// guest uid asks no request at all.
    pub async fn view_log_load(&self, uid: i32) -> WorkerResult<Vec<i32>> {
        if uid <= 0 {
            return Ok(Vec::new());
        }
        let req = request("view_log").int("uid", uid as i64).build();
        let mut aids: Vec<i32> = Vec::new();
        self.run_worker(&req, &mut |line| {
            // C keeps only aids in 1..=INT32_MAX under a `view` type (`:2127-2131`).
            if json_get_string(line, "type").is_some_and(|t| t == "view") {
                if let Some(aid) = json_get_i64(line, "aid") {
                    if aid > 0 && aid <= i32::MAX as i64 {
                        aids.push(aid as i32);
                    }
                }
            }
            0
        })
        .await?;
        Ok(aids)
    }

    /// `bbs_backend_phpbb_view_log_save` (`backend_phpbb_client.c:2201-2255`):
    /// an empty set writes nothing; a guest uid is an argument error.
    pub async fn view_log_save(&self, uid: i32, aids: &[i32]) -> WorkerResult<()> {
        if aids.is_empty() {
            return Ok(());
        }
        if uid <= 0 {
            return Err(set_err("invalid_arg", "uid must be positive"));
        }
        let req = request("view_log_save")
            .int("uid", uid as i64)
            .ints("aids", aids)
            .build();
        self.run_worker(&req, &mut |_| 0).await?;
        Ok(())
    }

    /// `bbs_backend_phpbb_favorite_load` (`backend_phpbb_client.c:2257-2345`).
    pub async fn favorite_load(&self, uid: i32) -> WorkerResult<Vec<i32>> {
        if uid <= 0 {
            return Ok(Vec::new());
        }
        let req = request("favorite_load").int("uid", uid as i64).build();
        let mut aids: Vec<i32> = Vec::new();
        self.run_worker(&req, &mut |line| {
            if json_get_string(line, "type").is_some_and(|t| t == "favorite") {
                if let Some(aid) = json_get_i64(line, "aid") {
                    if aid > 0 && aid <= i32::MAX as i64 {
                        aids.push(aid as i32);
                    }
                }
            }
            0
        })
        .await?;
        Ok(aids)
    }

    /// `bbs_backend_phpbb_favorite_save` (`backend_phpbb_client.c:2369-2413`).
    pub async fn favorite_save(&self, uid: i32, adds: &[i32], removes: &[i32]) -> WorkerResult<()> {
        if adds.is_empty() && removes.is_empty() {
            return Ok(());
        }
        if uid <= 0 {
            return Err(set_err("invalid_arg", "uid must be positive"));
        }
        let req = request("favorite_save")
            .int("uid", uid as i64)
            .ints("adds", adds)
            .ints("removes", removes)
            .build();
        self.run_worker(&req, &mut |_| 0).await?;
        Ok(())
    }

    /// `bbs_backend_phpbb_friend_load` (`backend_phpbb_client.c:2415-2503`).
    pub async fn friend_load(&self, uid: i32) -> WorkerResult<Vec<i32>> {
        if uid <= 0 {
            return Ok(Vec::new());
        }
        let req = request("friend_load").int("uid", uid as i64).build();
        let mut uids: Vec<i32> = Vec::new();
        self.run_worker(&req, &mut |line| {
            if json_get_string(line, "type").is_some_and(|t| t == "friend") {
                if let Some(other) = json_get_i64(line, "uid") {
                    if other > 0 && other <= i32::MAX as i64 {
                        uids.push(other as i32);
                    }
                }
            }
            0
        })
        .await?;
        Ok(uids)
    }

    /// `bbs_backend_phpbb_friend_save` (`backend_phpbb_client.c:2505-2549`).
    pub async fn friend_save(&self, uid: i32, adds: &[i32], removes: &[i32]) -> WorkerResult<()> {
        if adds.is_empty() && removes.is_empty() {
            return Ok(());
        }
        if uid <= 0 {
            return Err(set_err("invalid_arg", "uid must be positive"));
        }
        let req = request("friend_save")
            .int("uid", uid as i64)
            .ints("adds", adds)
            .ints("removes", removes)
            .build();
        self.run_worker(&req, &mut |_| 0).await?;
        Ok(())
    }

    /// `phpbb_submit_write` (`backend_phpbb_client.c:2551-2613`): the shared builder
    /// behind reply/post/edit/delete. `sign_id` travels only with reply and post,
    /// `reply_note` with those plus edit (`:2571-2572`).
    #[allow(clippy::too_many_arguments)]
    async fn submit_write(
        &self,
        action: &str,
        uid: i32,
        topic_id: i64,
        post_id: i64,
        forum_id: i64,
        subject: &str,
        message: &str,
        sign_id: i32,
        reply_note: i32,
        reason: Option<&str>,
        client_ip: &str,
    ) -> WorkerResult<BackendReply> {
        let with_sign = action == "reply" || action == "post";
        let with_notify = with_sign || action == "edit";
        let mut builder = request(action)
            .int("uid", uid as i64)
            .str("subject", subject)
            .str("message", message);
        // C appends only the positive ids (`:2576-2578`).
        if topic_id > 0 {
            builder = builder.int("topic_id", topic_id);
        }
        if post_id > 0 {
            builder = builder.int("post_id", post_id);
        }
        if forum_id > 0 {
            builder = builder.int("forum_id", forum_id);
        }
        if with_sign {
            builder = builder.int("sign_id", sign_id as i64);
        }
        if with_notify {
            builder = builder.int("reply_note", i64::from(reply_note != 0));
        }
        if let Some(reason) = reason.filter(|r| !r.is_empty()) {
            builder = builder.str("reason", reason);
        }
        let req = builder.str("client_ip", client_ip).build();
        let end = self.run_worker(&req, &mut |_| 0).await?;
        Ok(BackendReply {
            post_id: json_get_i64(&end, "post_id").unwrap_or(0),
            topic_id: json_get_i64(&end, "topic_id").unwrap_or(0),
            forum_id: json_get_i64(&end, "forum_id").unwrap_or(0),
            revision: json_get_string(&end, "revision").unwrap_or_default(),
            redirect: json_get_string(&end, "redirect").unwrap_or_default(),
        })
    }

    /// `bbs_backend_phpbb_reply` (`backend_phpbb_client.c:2615-2622`).
    pub async fn reply(
        &self,
        uid: i32,
        topic_id: i64,
        subject: &str,
        message: &str,
        sign_id: i32,
        reply_note: i32,
        client_ip: &str,
    ) -> WorkerResult<BackendReply> {
        self.submit_write(
            "reply", uid, topic_id, 0, 0, subject, message, sign_id, reply_note, None, client_ip,
        )
        .await
    }

    /// `bbs_backend_phpbb_reply_post` (`backend_phpbb_client.c:2624-2631`).
    pub async fn reply_post(
        &self,
        uid: i32,
        post_id: i64,
        subject: &str,
        message: &str,
        sign_id: i32,
        reply_note: i32,
        client_ip: &str,
    ) -> WorkerResult<BackendReply> {
        self.submit_write(
            "reply", uid, 0, post_id, 0, subject, message, sign_id, reply_note, None, client_ip,
        )
        .await
    }

    /// `bbs_backend_phpbb_post` (`backend_phpbb_client.c:2633-2640`).
    pub async fn post(
        &self,
        uid: i32,
        forum_id: i64,
        subject: &str,
        message: &str,
        sign_id: i32,
        reply_note: i32,
        client_ip: &str,
    ) -> WorkerResult<BackendReply> {
        self.submit_write(
            "post", uid, 0, 0, forum_id, subject, message, sign_id, reply_note, None, client_ip,
        )
        .await
    }

    /// `bbs_backend_phpbb_edit` (`backend_phpbb_client.c:2710-2717`): no `sign_id`.
    pub async fn edit(
        &self,
        uid: i32,
        post_id: i64,
        subject: &str,
        message: &str,
        reply_note: i32,
        client_ip: &str,
    ) -> WorkerResult<BackendReply> {
        self.submit_write(
            "edit", uid, 0, post_id, 0, subject, message, 0, reply_note, None, client_ip,
        )
        .await
    }

    /// `bbs_backend_phpbb_delete` (`backend_phpbb_client.c:2719-2725`): empty subject
    /// and message, the reason instead.
    pub async fn delete(
        &self,
        uid: i32,
        post_id: i64,
        reason: &str,
        client_ip: &str,
    ) -> WorkerResult<BackendReply> {
        self.submit_write(
            "delete",
            uid,
            0,
            post_id,
            0,
            "",
            "",
            0,
            0,
            Some(reason),
            client_ip,
        )
        .await
    }

    /// `bbs_backend_phpbb_fetch` (`backend_phpbb_client.c:2642-2708`): the whole post
    /// arrives on the end line, `message` included.
    pub async fn fetch(&self, post_id: i64) -> WorkerResult<BackendPost> {
        if post_id <= 0 {
            return Err(set_err(
                "invalid_arg",
                "post_id and post buffer are required",
            ));
        }
        let req = request("fetch").int("post_id", post_id).build();
        let end = self.run_worker(&req, &mut |_| 0).await?;
        Ok(BackendPost {
            post_id,
            topic_id: json_get_i64(&end, "topic_id").unwrap_or(0),
            forum_id: json_get_i64(&end, "forum_id").unwrap_or(0),
            poster_id: json_get_i64(&end, "poster_id")
                .map(|v| v as i32)
                .unwrap_or(0),
            reply_note: json_get_int(&end, "reply_note").unwrap_or(0),
            subject: json_get_string(&end, "subject").unwrap_or_default(),
            revision: json_get_string(&end, "revision").unwrap_or_default(),
            content: json_get_string(&end, "message").unwrap_or_default(),
        })
    }
}

/// `parse_article` (`backend_phpbb_client.c:1695-1770`): a record without a `type`
/// token is not an article record at all.
pub(crate) fn parse_article(line: &Value) -> Option<BackendArticle> {
    let record_type = json_get_string(line, "type")?;
    let mut a = BackendArticle {
        record_type,
        article_id: json_get_i64(line, "article_id").unwrap_or(0),
        thread_id: json_get_i64(line, "thread_id").unwrap_or(0),
        board_id: json_get_i64(line, "board_id").unwrap_or(0),
        parent_post_id: json_get_i64(line, "parent_post_id").unwrap_or(0),
        change_id: json_get_i64(line, "change_id").unwrap_or(0),
        sub_dt: json_get_i64(line, "sub_dt").unwrap_or(0),
        poster_id: json_get_i64(line, "poster_id")
            .map(|v| v as i32)
            .unwrap_or(0),
        visible: json_get_int(line, "visible").unwrap_or(0),
        lock: json_get_int(line, "lock").unwrap_or(0),
        ontop: json_get_int(line, "ontop").unwrap_or(0),
        transship: json_get_int(line, "transship").unwrap_or(0),
        post_visibility: json_get_int(line, "post_visibility").unwrap_or(0),
        topic_visibility: json_get_int(line, "topic_visibility").unwrap_or(0),
        attachments: Vec::new(),
        action: json_get_string(line, "action").unwrap_or_default(),
        entity: json_get_string(line, "entity").unwrap_or_default(),
        revision: json_get_string(line, "revision").unwrap_or_default(),
        title: json_get_string(line, "title").unwrap_or_default(),
        author: json_get_string(line, "author").unwrap_or_default(),
        sub_ip: json_get_string(line, "sub_ip").unwrap_or_default(),
        bbcode_uid: json_get_string(line, "bbcode_uid").unwrap_or_default(),
        content: json_get_string(line, "content").unwrap_or_default(),
    };
    // C clamps the declared attachment count to 0..=64 and reads 1-based keys (`:1727-1746`).
    if let Some(count) = json_get_int(line, "attachment_count") {
        let count = count.clamp(0, ATTACHMENT_MAX as i32) as usize;
        for i in 0..count {
            a.attachments.push(BackendAttachment {
                attach_id: json_get_i64(line, &format!("attach_{}_id", i + 1)).unwrap_or(0),
                size: json_get_i64(line, &format!("attach_{}_size", i + 1)).unwrap_or(0),
                filename: json_get_string(line, &format!("attach_{}_filename", i + 1))
                    .unwrap_or_default(),
            });
        }
    }
    if a.record_type == "change" {
        // `object_id` names the changed object, falling back to the parsed article_id;
        // the parent comes from `parent_id`, defaulting to 0 (`:1747-1757`).
        a.article_id = json_get_i64(line, "object_id").unwrap_or(a.article_id);
        a.parent_post_id = json_get_i64(line, "parent_id").unwrap_or(0);
    }
    Some(a)
}

/// `worker_stop(…, graceful=0)` (`backend_phpbb_client.c:549-587`): drop the pipes,
/// kill, reap.
async fn kill_worker(w: &mut DirectWorker) {
    let _ = w.child.start_kill();
    // C reaps with a blocking waitpid after the SIGKILL (`:582-585`).
    let _ = w.child.wait().await;
}
