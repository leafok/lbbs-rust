/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Session transport: byte pipes, charset transcoding, buffered output, and the
//! `igetch`/`prints` semantics the original `src/io.c` implements.
//!
//! The output side is unbounded, so C's 8192-byte `stdout_buf`, the flow-control wait it added
//! around a full buffer (`io.c:48-49`, `560-630`) and the drop counters behind it (`307-309`) have
//! no counterpart here: the port hands the whole queue to the transport and lets the runtime wait for
//! room. Neither does the peer-gone latch (`658-665`, `723-751`), whose job a C child needed
//! because a full buffer only fails the next `prints` — here the drawing loop reaches its next read,
//! where the same failed write ends the session. What does carry over is the reporting: a write that
//! fails for a reason other than a full socket is logged (`1000-1008`). The converter's half of those
//! branches has none: `io_buf_conv` learns to stop at a full output buffer and keep the rest of the
//! source for the next call (`:2092-2102`, `:2136-2158`), while the port transcodes the whole queue
//! in one pass into a buffer it grows to fit.

pub mod key;

use encoding_rs::{Decoder, DecoderResult, GBK};
use std::io;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Notify, mpsc};

use crate::paths::{LINE_BUFFER_LEN, SCREEN_COLS, SCREEN_ROWS};
use crate::text;

pub use key::{Decoded, KEY_ESC, KEY_NULL, KEY_RETRY, KEY_TIMEOUT};

/// `KEY_RESIZE` (`io.h:28`): the client changed its window size. Readers that lay out a grid
/// answer it by redrawing at the size [`ScreenSize::take`] has already applied.
pub const KEY_RESIZE: u32 = 0xfffd;

/// `SCREEN_ROWS_MIN`/`SCREEN_COLS_MAX` (`io.h:104-107`): the effective grid is clamped to this
/// range; a client below the minimum gets [`ScreenSize::too_small`] and `screen_wait_min_size`.
pub const SCREEN_ROWS_MIN: usize = 24;
pub const SCREEN_COLS_MIN: usize = 80;
pub const SCREEN_ROWS_MAX: usize = 200;
pub const SCREEN_COLS_MAX: usize = 240;

/// The screen geometry `src/io.c:73-157` keeps in process globals, shared by the transport
/// (which learns the size from the client) and the session task (which draws for it).
///
/// A window change can be dispatched while a reader still holds page positions computed for the
/// old grid, so [`ScreenSize::set`] only records it; [`ScreenSize::take`] applies it, and the
/// key reader calls `take` right before it reports [`KEY_RESIZE`], so the grid never changes
/// behind a reader's back.
#[derive(Clone)]
pub struct ScreenSize {
    inner: Arc<ScreenSizeInner>,
}

struct ScreenSizeInner {
    /// `screen_client_rows`/`_cols`: what the client last reported, unclamped, for the relay.
    client_rows: AtomicI32,
    client_cols: AtomicI32,
    effective: Mutex<Effective>,
}

struct Effective {
    /// `screen_rows`/`screen_cols`, the clamped size everything is drawn for.
    rows: usize,
    cols: usize,
    /// `screen_size_too_small`: the *client's* size is under the minimum.
    too_small: bool,
    /// `screen_pending_*`: the last differing size reported, applied by `take`.
    pending: (usize, usize, bool),
    /// `screen_resize_pending`.
    resize_pending: bool,
    /// `screen_resize_force`: a resize already applied during an input flush still has to be
    /// reported to the next reader even when the pending size now equals the effective size.
    resize_force: bool,
}

impl Default for ScreenSize {
    fn default() -> Self {
        ScreenSize::new()
    }
}

impl ScreenSize {
    /// The 24×80 an unnamed client starts at, as `io.c:73-79` did.
    pub fn new() -> ScreenSize {
        ScreenSize {
            inner: Arc::new(ScreenSizeInner {
                client_rows: AtomicI32::new(SCREEN_ROWS as i32),
                client_cols: AtomicI32::new(SCREEN_COLS as i32),
                effective: Mutex::new(Effective {
                    rows: SCREEN_ROWS,
                    cols: SCREEN_COLS,
                    too_small: false,
                    pending: (SCREEN_ROWS, SCREEN_COLS, false),
                    resize_pending: false,
                    resize_force: false,
                }),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Effective> {
        self.inner
            .effective
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// `io_screen_set_size` (`io.c:99-136`). Returns whether the effective grid or the
    /// too-small flag will change — C's `changed`.
    ///
    /// A zero dimension is a size the client has not reported yet and is ignored. A report that
    /// lands back on the size in effect clears a pending one instead of queueing a no-op.
    pub fn set(&self, rows: u32, cols: u32) -> bool {
        if rows == 0 || cols == 0 {
            return false;
        }
        let rows_i32 = rows.min(i32::MAX as u32) as i32;
        let cols_i32 = cols.min(i32::MAX as u32) as i32;
        self.inner.client_rows.store(rows_i32, Ordering::Relaxed);
        self.inner.client_cols.store(cols_i32, Ordering::Relaxed);

        let rows = rows as usize;
        let cols = cols as usize;
        let too_small = rows < SCREEN_ROWS_MIN || cols < SCREEN_COLS_MIN;
        let new_rows = rows.clamp(SCREEN_ROWS_MIN, SCREEN_ROWS_MAX);
        let new_cols = cols.clamp(SCREEN_COLS_MIN, SCREEN_COLS_MAX);

        let mut state = self.lock();
        if new_rows != state.rows || new_cols != state.cols || too_small != state.too_small {
            state.pending = (new_rows, new_cols, too_small);
            state.resize_pending = true;
            true
        } else {
            state.resize_pending = false;
            false
        }
    }

    /// `io_screen_take_resize` (`io.c:137-160`): apply the pending size, if it differs from the
    /// one in effect, and say whether anything changed.
    pub fn take(&self) -> bool {
        let mut state = self.lock();
        if !state.resize_pending && !state.resize_force {
            return false;
        }
        state.resize_pending = false;
        let mut changed = state.resize_force;
        state.resize_force = false;

        let (rows, cols, too_small) = state.pending;
        if rows != state.rows || cols != state.cols || too_small != state.too_small {
            state.rows = rows;
            state.cols = cols;
            state.too_small = too_small;
            changed = true;
        }
        changed
    }

    /// The `resize_seen` re-arm of `igetch_reset` (`io.c:2032-2055`): a resize taken while the
    /// flush discarded input must still reach the next reader, even though the flush already
    /// applied it and the pending size now equals the effective one.
    pub fn rearm(&self) {
        let mut state = self.lock();
        state.resize_pending = true;
        state.resize_force = true;
    }

    pub fn rows(&self) -> usize {
        self.lock().rows
    }

    pub fn cols(&self) -> usize {
        self.lock().cols
    }

    /// `io_screen_too_small`.
    pub fn too_small(&self) -> bool {
        self.lock().too_small
    }

    /// `io_screen_get_client_size`: the unclamped size, which the shuttle relays.
    pub fn client_size(&self) -> (usize, usize) {
        (
            self.inner.client_rows.load(Ordering::Relaxed).max(0) as usize,
            self.inner.client_cols.load(Ordering::Relaxed).max(0) as usize,
        )
    }
}

/// `KEY_SEQ_WAIT_MS` (`io.c:999`): how long a sequence that ended a read without its tail is
/// kept for the bytes behind it. C starts the clock when the incomplete bytes are stashed and
/// gives up at the next `igetch` that finds it expired. The window is deliberately short — a
/// stray prefix must not be able to swallow the keys typed after it.
const KEY_SEQ_WAIT: Duration = Duration::from_millis(100);
/// The hundred milliseconds `igetch_reset` and `igetch_t` poll with (`io.c:2019`, `:2032`).
const POLL_MS: Duration = Duration::from_millis(100);

/// The legacy GBK output mapping of `io_buf_conv_legacy_gbk_map` (`io.c:2065-2095`):
/// U+30FB becomes U+00B7 (GBK A1 A4) and U+2015 becomes U+2014 (GBK A1 AA). A
/// `KEY_CONTROL` byte and the byte behind it are copied unscanned, and an incomplete
/// sequence at the end is left unchanged.
pub(crate) fn legacy_gbk_bytes(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i] == 0xff {
            out.push(input[i]);
            i += 1;
            if i < input.len() {
                out.push(input[i]);
                i += 1;
            }
        } else if input[i..].starts_with(&[0xe3, 0x83, 0xbb]) {
            out.extend_from_slice(&[0xc2, 0xb7]);
            i += 3;
        } else if input[i..].starts_with(&[0xe2, 0x80, 0x95]) {
            out.extend_from_slice(&[0xe2, 0x80, 0x94]);
            i += 3;
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    out
}

/// Client character set, chosen by the `(U)UTF-8/(G)GBK` prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Charset {
    Utf8,
    Gbk,
}

impl Charset {
    /// Answers to the `(U)UTF-8/(G)GBK? [U]` prompt.
    pub fn from_answer(c: u8) -> Option<Charset> {
        match c.to_ascii_uppercase() {
            b'U' => Some(Charset::Utf8),
            b'G' => Some(Charset::Gbk),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Charset::Utf8 => "UTF-8",
            Charset::Gbk => "GBK",
        }
    }
}

/// A bidirectional byte stream. The telnet side owns a socket; the SSH side routes data
/// through a channel pipe so both backends share one session implementation.
pub enum ByteIo {
    Tcp(TcpStream),
    /// The WebSocket transport: one socket under the RFC 6455 framing (`fdc858f`-era `ws.c`).
    Ws(crate::ws::Codec, TcpStream),
    Pipe(Pipe),
}

/// Duplex byte pipe used by the SSH backend and by tests.
pub struct Pipe {
    inbound: mpsc::UnboundedReceiver<Vec<u8>>,
    outbound: mpsc::UnboundedSender<Vec<u8>>,
    pending: Vec<u8>,
}

impl Pipe {
    pub fn new() -> (Pipe, Pipe) {
        let (to_first, from_first) = mpsc::unbounded_channel();
        let (to_second, from_second) = mpsc::unbounded_channel();
        (
            Pipe {
                inbound: from_first,
                outbound: to_second,
                pending: Vec::new(),
            },
            Pipe {
                inbound: from_second,
                outbound: to_first,
                pending: Vec::new(),
            },
        )
    }

    /// Queue bytes for the far end to read.
    pub fn push(&self, data: &[u8]) {
        let _ = self.outbound.send(data.to_vec());
    }

    /// Everything the far end has written so far, without waiting for more.
    pub fn take_available(&mut self) -> Vec<u8> {
        let mut out = std::mem::take(&mut self.pending);
        while let Ok(data) = self.inbound.try_recv() {
            out.extend_from_slice(&data);
        }
        out
    }

    /// Tell the far end the conversation is over, as closing the telnet socket does.
    ///
    /// Bytes already queued still reach the reader; after them every read is end of stream and
    /// every write fails. The SSH transport calls this when the client's channel goes away,
    /// because unlike a socket it cannot make a blocked read return by itself.
    pub fn hang_up(&mut self) {
        self.inbound.close();
    }
}

/// `Ok(0)` means end of stream, the way `read`/`ssh_channel_read_nonblocking` report it.
async fn read_bytes(io: &mut ByteIo, buf: &mut [u8]) -> io::Result<usize> {
    match io {
        ByteIo::Tcp(stream) => stream.read(buf).await,
        ByteIo::Ws(codec, stream) => codec.read(stream, buf).await,
        ByteIo::Pipe(pipe) => pipe.read(buf).await,
    }
}

async fn write_bytes(io: &mut ByteIo, buf: &[u8]) -> io::Result<()> {
    match io {
        ByteIo::Tcp(stream) => stream.write_all(buf).await,
        ByteIo::Ws(codec, stream) => codec.write(stream, buf).await.map(|_| ()),
        ByteIo::Pipe(pipe) => pipe.write(buf).await,
    }
}

/// One `write` of the negotiation path, which reports how many bytes landed: C names that count in
/// the failure line, where [`write_bytes`] only says whether the whole buffer went.
async fn write_partial(io: &mut ByteIo, buf: &[u8]) -> io::Result<usize> {
    match io {
        ByteIo::Tcp(stream) => stream.write(buf).await,
        // Frames are written whole, so the count is either everything or an error.
        ByteIo::Ws(codec, stream) => codec.write(stream, buf).await,
        ByteIo::Pipe(pipe) => pipe.write(buf).await.map(|()| buf.len()),
    }
}

/// `telnet_*` of `io.c:47-63`.
pub(crate) mod telnet {
    pub const IAC: u8 = 255;
    pub const DONT: u8 = 254;
    pub const DO: u8 = 253;
    pub const WONT: u8 = 252;
    pub const WILL: u8 = 251;
    pub const SB: u8 = 250;
    pub const SE: u8 = 240;
    pub const OPT_NAWS: u8 = 31;
    /// `TELNET_OPT_TERMINAL_TYPE` (`io.c:54`): the subnegotiation that carries the client's name.
    pub const OPT_TERMINAL_TYPE: u8 = 24;
    /// `TELNET_SB_IS` (`io.c:55`): the payload's first byte, distinguishing `IS` from `SEND`.
    pub const SB_IS: u8 = 0;

    pub const SB_DATA_MAX: usize = 32;
}

/// `io_client_term` (`io.c:301`) and `TERMINAL_NAME_MAX` (`include/io.h:139-142`): the terminal
/// type the client announced, empty when it announced nothing. The bound is C's array size, whose
/// last byte is the terminator, so 31 bytes of name survive — the same length the subnegotiation
/// buffer can hold.
///
/// The announced name is the only capability signal available: SecureCRT sends no TERMINAL-TYPE
/// subnegotiation over telnet (verified on the wire), and legacy BBS terminals are documented as
/// "basic ANSI" only, so whatever does arrive has to be kept and reported once.
///
/// C's global is process scope, which a forked child reaches directly. Here two tasks live over one
/// session — the transport task, which sees the SSH `pty-req`, and the session task, which runs the
/// telnet filter — so the name is held behind a shared cell, written without an await in hand.
#[derive(Clone, Default)]
pub struct ClientTerm {
    latest: Arc<Mutex<Vec<u8>>>,
}

impl ClientTerm {
    /// `sizeof(io_client_term) - 1` (`io.c:358-369`): the longest name the record keeps.
    pub const NAME_MAX: usize = telnet::SB_DATA_MAX - 1;

    /// A handle for a session that has announced nothing yet.
    pub fn new() -> ClientTerm {
        ClientTerm::default()
    }

    /// The name the client announced, as bytes: the transport's, or the TERMINAL-TYPE
    /// subnegotiation's, whichever arrived. Empty until one does.
    pub fn get(&self) -> Vec<u8> {
        self.latest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// `io_client_term_set` (`io.c:304-328`): keep a non-empty announcement, cut to the bound, and
    /// report it only when it is not what is already held. The comparison C makes is against the
    /// truncated name, so an announcement that grows past the bound without changing its head neither
    /// replaces the record nor logs.
    pub fn set(&self, name: &[u8]) {
        // `strlen(p_name)` (`io.c:356`): the payload is a C string, so a line feed of a NUL ends the
        // name and everything after it — which is how an announcement with no name at all reads.
        let name = match name.iter().position(|byte| *byte == 0) {
            Some(end) => &name[..end],
            None => name,
        };
        if name.is_empty() {
            return;
        }

        let name = &name[..name.len().min(Self::NAME_MAX)];
        {
            let mut held = self
                .latest
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if held.as_slice() == name {
                return;
            }
            *held = name.to_vec();
        }

        tracing::info!("Client terminal type: {}", String::from_utf8_lossy(name));
    }
}

/// `enum _telnet_state_t` (`io.c:60-68`).
#[derive(Clone, Copy, PartialEq, Eq)]
enum TelnetState {
    Data,
    Iac,
    Option,
    SbOption,
    SbData,
    SbIac,
}

/// `io_telnet_input_filter` (`io.c:174-336`): pull the telnet command stream out of what the
/// client sent, turn an SB NAWS subnegotiation into a [`ScreenSize::set`] call and an SB
/// TERMINAL-TYPE `IS` into a [`ClientTerm::set`] one.
///
/// Only the telnet socket is filtered — C ran this on the child's stdin, while the SSH child's
/// channel bytes went straight to `io_buf_conv`. The state is per session, which is what the
/// file-scope statics were in a forked child.
#[derive(Default)]
pub(crate) struct TelnetFilter {
    state: Option<TelnetState>,
    option_cmd: u8,
    sb_option: u8,
    sb_data: [u8; telnet::SB_DATA_MAX],
    sb_len: usize,
}

impl TelnetFilter {
    fn state(&mut self) -> TelnetState {
        *self.state.get_or_insert(TelnetState::Data)
    }

    /// Filter `input` in place, returning the new length.
    pub(crate) fn filter(
        &mut self,
        input: &mut [u8],
        size: &ScreenSize,
        term: &ClientTerm,
    ) -> usize {
        let mut out_len = 0;
        for i in 0..input.len() {
            let ch = input[i];
            match self.state() {
                TelnetState::Data => {
                    if ch == telnet::IAC {
                        self.state = Some(TelnetState::Iac);
                    } else {
                        input[out_len] = ch;
                        out_len += 1;
                    }
                }
                TelnetState::Iac => match ch {
                    // Escaped 0xff is a literal data byte.
                    telnet::IAC => {
                        input[out_len] = ch;
                        out_len += 1;
                        self.state = Some(TelnetState::Data);
                    }
                    telnet::WILL | telnet::WONT | telnet::DO | telnet::DONT => {
                        self.option_cmd = ch;
                        self.state = Some(TelnetState::Option);
                    }
                    telnet::SB => {
                        self.sb_len = 0;
                        self.state = Some(TelnetState::SbOption);
                    }
                    // Any other two-byte command.
                    _ => self.state = Some(TelnetState::Data),
                },
                TelnetState::Option => {
                    if ch == telnet::OPT_NAWS
                        && (self.option_cmd == telnet::WILL || self.option_cmd == telnet::WONT)
                    {
                        tracing::debug!(
                            "Telnet client {} NAWS",
                            if self.option_cmd == telnet::WILL {
                                "accepted"
                            } else {
                                "refused"
                            }
                        );
                    }
                    self.state = Some(TelnetState::Data);
                }
                TelnetState::SbOption => {
                    self.sb_option = ch;
                    self.sb_len = 0;
                    self.state = Some(TelnetState::SbData);
                }
                TelnetState::SbData => {
                    if ch == telnet::IAC {
                        self.state = Some(TelnetState::SbIac);
                    } else if self.sb_len < telnet::SB_DATA_MAX {
                        self.sb_data[self.sb_len] = ch;
                        self.sb_len += 1;
                    }
                }
                TelnetState::SbIac => {
                    if ch == telnet::SE {
                        if self.sb_option == telnet::OPT_NAWS && self.sb_len >= 4 {
                            // Width first, both 16-bit big-endian (RFC 1073).
                            size.set(
                                u16::from_be_bytes([self.sb_data[2], self.sb_data[3]]) as u32,
                                u16::from_be_bytes([self.sb_data[0], self.sb_data[1]]) as u32,
                            );
                        } else if self.sb_option == telnet::OPT_TERMINAL_TYPE && self.sb_len >= 2 {
                            // `io.c:259-265`: the name follows the `IS` marker, so a subnegotiation
                            // that only carries the marker announces nothing.
                            if self.sb_data[0] == telnet::SB_IS {
                                term.set(&self.sb_data[1..self.sb_len]);
                            }
                        }
                        self.state = Some(TelnetState::Data);
                    } else if ch == telnet::IAC {
                        // Escaped 0xff inside the subnegotiation.
                        if self.sb_len < telnet::SB_DATA_MAX {
                            self.sb_data[self.sb_len] = ch;
                            self.sb_len += 1;
                        }
                        self.state = Some(TelnetState::SbData);
                    } else {
                        // Malformed payload, skip until IAC SE.
                        self.state = Some(TelnetState::SbData);
                    }
                }
            }
        }
        out_len
    }
}

impl Pipe {
    /// The far end's bytes, waiting for them if there are none. `Ok(0)` is end of stream,
    /// which is also what the SSH transport reports when the client's channel closes.
    pub async fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.pending.is_empty()
            && let Some(data) = self.inbound.recv().await
        {
            self.pending = data;
        }
        let n = buf.len().min(self.pending.len());
        buf[..n].copy_from_slice(&self.pending[..n]);
        self.pending.drain(..n);
        Ok(n)
    }

    async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        self.outbound
            .send(data.to_vec())
            .map_err(|_| io::Error::new(io::ErrorKind::BrokenPipe, "session gone"))
    }
}

/// `SYS_server_exit` as C's `io.c` reads it. A `select()` there was always cut short by the
/// flag — `while (!SYS_server_exit && ch == KEY_TIMEOUT && …)` at `io.c:1999`, and the same test
/// in the buffering loops at `:737`, `719`, `1053`, `1132` — because the parent's `kill(0, SIGTERM)`
/// reached every child and the handler only raised the flag. A task cannot be interrupted from
/// outside, so the port raises the flag *and* wakes a waiter: the wait then answers as its own
/// timeout, which is what lets the caller reach the exit test in its loop.
#[derive(Clone, Default)]
pub struct ExitWatch {
    exiting: Arc<AtomicBool>,
    shutdown: Arc<Notify>,
}

impl ExitWatch {
    pub fn is_exiting(&self) -> bool {
        self.exiting.load(Ordering::Relaxed)
    }

    /// Raises the flag and wakes the waits registered by [`ExitWatch::wait`].
    pub fn exit(&self) {
        self.exiting.store(true, Ordering::Relaxed);
        self.shutdown.notify_waiters();
    }

    /// Resolves once [`ExitWatch::exit`] has been called. The waiter registers before the flag
    /// is read, since `notify_waiters()` only reaches waiters already registered.
    pub async fn wait(&self) {
        loop {
            let notified = self.shutdown.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_exiting() {
                return;
            }
            notified.await;
        }
    }
}

/// One client session's terminal.
pub struct Terminal {
    io: ByteIo,
    /// The geometry the client reported, shared with the transport that learns it.
    size: ScreenSize,
    /// `io_telnet_input_filter`'s state: present only when the transport is a telnet socket.
    telnet: Option<TelnetFilter>,
    /// `io_client_term` (`io.c:301`): what the client announced itself as.
    client_term: ClientTerm,
    /// The daemon's shutdown flag, so a wait ends with it rather than with its own deadline.
    exit: ExitWatch,
    charset: Charset,
    /// The `(V)变宽/(F)定宽` choice handed to `src/str_process.c` as `UTF8_fixed_width`.
    fixed_width: bool,
    /// Client-charset bytes already transcoded to UTF-8, awaiting the key decoder.
    input: Vec<u8>,
    /// `key_seq` (`io.c:1007-1015`): a trailing key sequence whose remaining bytes had not
    /// arrived when the read that met it ended, and the moment it was stashed. The deadline
    /// belongs to the sequence, not to the read that last looked at it (`io.c:1929-1932`).
    pending: Vec<u8>,
    pending_since: Instant,
    /// `stdin_cr_pending` (`io.c:340`, `3087cd4`): a CR that ended the last converted
    /// buffer, whose LF may open the next one. Without it the pair becomes two line breaks and
    /// inserts a blank line into whatever was typed or pasted.
    cr_pending: bool,
    /// `key_seq_discard` (`io.c:1047-1052`): the payload of an unknown sequence, dropped across
    /// reads so a fragmented mouse report cannot leak out as keys.
    discard: key::Discard,
    discard_since: Instant,
    discard_active: bool,
    /// `KEY_ESC_arg` (`io.c:79`): the byte that followed the last `ESC` this terminal read.
    esc_arg: u32,
    /// A multi-byte lead whose tail has not arrived yet.
    pending_lead: Vec<u8>,
    /// GBK decodes with its own state, so a split character needs no lead buffer.
    gbk: Option<Decoder>,
    /// UTF-8 waiting for the wire.
    output: Vec<u8>,
    closed: bool,
}

impl Terminal {
    pub fn new(io: ByteIo) -> Terminal {
        Terminal::with_size(io, ScreenSize::new())
    }

    /// A terminal that shares its geometry with the transport that reports it — the telnet
    /// accept loop and the SSH connection.
    pub fn with_size(io: ByteIo, size: ScreenSize) -> Terminal {
        Terminal::with_client_term(io, size, ClientTerm::default())
    }

    /// [`Terminal::with_size`] for the SSH connection, whose handler records the client's
    /// `pty-req` terminal type before the session task ever holds the terminal.
    pub fn with_client_term(io: ByteIo, size: ScreenSize, client_term: ClientTerm) -> Terminal {
        let telnet = matches!(io, ByteIo::Tcp(_)).then(TelnetFilter::default);
        Terminal {
            io,
            size,
            telnet,
            client_term,
            exit: ExitWatch::default(),
            charset: Charset::Utf8,
            fixed_width: true,
            input: Vec::new(),
            pending: Vec::new(),
            pending_since: Instant::now(),
            cr_pending: false,
            discard: key::Discard::default(),
            discard_since: Instant::now(),
            discard_active: false,
            esc_arg: 0,
            pending_lead: Vec::new(),
            gbk: None,
            output: Vec::new(),
            closed: false,
        }
    }

    /// The size handle the transport reports into.
    pub fn screen(&self) -> ScreenSize {
        self.size.clone()
    }

    /// Whether the transport is the WebSocket one (`WS_v2`), which is UTF-8 by definition and
    /// skips the charset prompt (`bbs_main.c:366-378`).
    pub fn is_ws(&self) -> bool {
        matches!(self.io, ByteIo::Ws(..))
    }

    /// `ws_take_resize`: the size a `resize:` control message asked for, once.
    pub fn take_ws_resize(&mut self) -> Option<(u16, u16)> {
        match &mut self.io {
            ByteIo::Ws(codec, _) => codec.take_resize(),
            _ => None,
        }
    }

    /// The terminal-type record the transport reports into, shared with the SSH handler.
    pub fn client_term(&self) -> ClientTerm {
        self.client_term.clone()
    }

    /// `screen_rows`.
    pub fn rows(&self) -> usize {
        self.size.rows()
    }

    /// `screen_cols`.
    pub fn cols(&self) -> usize {
        self.size.cols()
    }

    /// `screen_list_rows`: the rows below the three header lines and above the bottom bar.
    pub fn list_rows(&self) -> usize {
        self.rows().saturating_sub(4)
    }

    /// `io_screen_too_small`.
    pub fn too_small(&self) -> bool {
        self.size.too_small()
    }

    pub fn charset(&self) -> Charset {
        self.charset
    }

    pub fn set_charset(&mut self, charset: Charset) {
        self.charset = charset;
        self.input.clear();
        self.pending.clear();
        self.clear_discard();
        self.pending_lead.clear();
        self.gbk = None;
    }

    /// Test-only driver for the stateful input transcoder, used by `tests/fuzz/run.sh`:
    /// feed one chunk and return the UTF-8 bytes it decoded while keeping decoder state.
    #[cfg(test)]
    pub(crate) fn fuzz_push(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.push_input(bytes);
        std::mem::take(&mut self.input)
    }

    /// Forgets the payload of an unknown sequence that was still being dropped.
    fn clear_discard(&mut self) {
        self.discard = key::Discard::default();
        self.discard_active = false;
    }

    /// `KEY_ESC_arg` (`io.c:79`): the byte that followed the last `ESC` this terminal read —
    /// `KEY_ESC` for `ESC ESC`, the escaped key for an `ESC x` pair that starts no known
    /// sequence, `0` for a plain `ESC`. Like C's global it keeps its value across a key that is
    /// not an escape, so only an `ESC` answer makes it meaningful.
    pub fn esc_arg(&self) -> u32 {
        self.esc_arg
    }

    /// The editor's own injected bytes pass through here so an injected `ESC` carries the same
    /// mark `igetch` gives one it read from the wire (`editor.c`'s `editor_igetch`).
    pub fn set_esc_arg(&mut self, arg: u32) {
        self.esc_arg = arg;
    }

    pub fn fixed_width(&self) -> bool {
        self.fixed_width
    }

    /// Hand the transport the daemon's shutdown flag, as a C child inherited it in shared memory.
    pub fn set_exit_watch(&mut self, exit: ExitWatch) {
        self.exit = exit;
    }

    pub fn set_fixed_width(&mut self, fixed: bool) {
        self.fixed_width = fixed;
    }

    /// The width mode this session measures with: fixed width, UTF-8 variable width, or
    /// GBK variable width (where the legacy-mapped middle dot is one column).
    pub fn width_mode(&self) -> text::WidthMode {
        text::WidthMode::new(self.fixed_width, self.charset == Charset::Gbk)
    }

    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// `SYS_server_exit`, which the drawing loops poll beside the key reads.
    pub fn is_exiting(&self) -> bool {
        self.exit.is_exiting()
    }

    /// Display width in terminal cells, using this session's width mode.
    pub fn width(&self, buf: &[u8], skip_ctrl_seq: bool) -> usize {
        text::display_width(buf, skip_ctrl_seq, self.width_mode())
    }

    /// Line wrapping in this session's width mode.
    pub fn wrap(
        &self,
        buf: &[u8],
        max_display_len: usize,
        skip_ctrl_seq: bool,
        max_lines: usize,
    ) -> text::Wrapped {
        text::split_data_lines(
            buf,
            max_display_len,
            skip_ctrl_seq,
            self.width_mode(),
            max_lines,
        )
    }

    /// `prints`: queue UTF-8 text. `igetch` flushes before reading, which is what keeps
    /// the buffer bounded, so this stays synchronous. C's version is `vfprintf`, so a `%` in
    /// the text is a format — the two call sites 51b1c7f quoting-ified have none here.
    pub fn print(&mut self, text: &str) {
        self.print_bytes(text.as_bytes());
    }

    /// `prints` for bytes that are not guaranteed to be valid UTF-8, such as the raw
    /// buffer the line editor echoes.
    pub fn print_bytes(&mut self, text: &[u8]) {
        self.output.extend_from_slice(text);
    }

    pub fn bell(&mut self) {
        self.print("\u{7}");
    }

    /// `moveto`: the original emits `\033[{row};{col}H` with a zero-based column, which
    /// callers rely on when they pass 0 and the terminal clamps to the first column.
    pub fn moveto(&mut self, row: usize, col: usize) {
        self.moveto_signed(row as i32, col as i32);
    }

    /// `moveto` for callers that hold coordinates as signed integers. A menu cursor two columns
    /// left of an item at column 1 goes negative, and the original's `%d` prints the sign; a
    /// negative row is the degenerate `\r` that `screen.c:57` emits instead of a sequence.
    pub fn moveto_signed(&mut self, row: i32, col: i32) {
        use std::fmt::Write as _;
        if row < 0 {
            self.print("\r");
            return;
        }
        let mut buf = String::with_capacity(16);
        let _ = write!(buf, "\x1b[{row};{col}H");
        self.print(&buf);
    }

    /// `clrtoeol`.
    pub fn clrtoeol(&mut self) {
        self.print("\x1b[K");
    }

    /// `iflush`: transcode and write everything pending.
    pub async fn flush(&mut self) -> io::Result<()> {
        if self.output.is_empty() {
            return Ok(());
        }
        let mut pending = std::mem::take(&mut self.output);
        let wire: Vec<u8> = match self.charset {
            Charset::Utf8 => pending,
            // The original pipes the buffer through `iconv UTF-8→GBK//TRANSLIT`, which
            // replaces what it cannot map; a lossy decode then encode is the same thing.
            Charset::Gbk => {
                // `io_buf_conv` leaves an incomplete UTF-8 sequence at the end of the
                // buffer unconsumed for the next call; hold the same tail here.
                let tail = incomplete_utf8_len(&pending);
                if tail > 0 {
                    let complete = pending.split_off(pending.len() - tail);
                    self.output = complete;
                }
                if pending.is_empty() {
                    return Ok(());
                }
                let mapped = legacy_gbk_bytes(&pending);
                let text = String::from_utf8_lossy(&mapped);
                GBK.encode(&text).0.into_owned()
            }
        };
        match write_bytes(&mut self.io, &wire).await {
            Ok(()) => Ok(()),
            Err(err) => {
                // `io.c:1095-1103`: an error that is not "not writable yet" is the peer being gone.
                // Tokio's `write_all` waits through the would-block case itself, so whatever comes
                // back here is the case C latches on and stops rendering for.
                tracing::error!("write(STDOUT) error ({err})");
                self.closed = true;
                Err(err)
            }
        }
    }

    /// `io_telnet_negotiate` (`io.c:584-621`): put a telnet sub-negotiation on the wire as it
    /// stands, bypassing both the charset conversion and the SSH channel.
    ///
    /// Sub-negotiation is protocol, not data: on an SSH channel those bytes arrive as ordinary text
    /// and a UTF-8 client renders the invalid `0xff` as a bad glyph, and the converter's `//IGNORE`
    /// would silently drop a byte that is not valid UTF-8. Whatever is already queued goes out first
    /// so the negotiation cannot overtake the screen text it belongs to — C only had that ordering
    /// question because it could be writing unbuffered.
    ///
    /// The skipped-SSH and empty-buffer cases return like C's, which the callers ignore: an
    /// announcement that could not be sent is not worth a session ending.
    pub async fn telnet_negotiate(&mut self, option: &[u8]) -> io::Result<()> {
        if option.is_empty() {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "empty option"));
        }

        if self.telnet.is_none() {
            return Ok(());
        }

        if !self.output.is_empty() && self.flush().await.is_err() {
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "output flush failed",
            ));
        }

        let mut written = 0;
        let mut failure = None;
        while written < option.len() {
            match write_partial(&mut self.io, &option[written..]).await {
                Ok(0) => break,
                Ok(n) => written += n,
                Err(err) => {
                    failure = Some(err);
                    break;
                }
            }
        }

        if written == option.len() {
            return Ok(());
        }

        // C reports the partial count it got; a transport that accepts nothing at all is the same
        // line with zero, which is what the pipe end of a hung-up session answers.
        tracing::error!(
            "write(telnet option, {written} of {} bytes) error ({})",
            option.len(),
            failure
                .as_ref()
                .map(|err| err.to_string())
                .unwrap_or_else(|| "short write".to_string())
        );
        Err(failure.unwrap_or_else(|| io::Error::new(io::ErrorKind::WriteZero, "short write")))
    }

    /// `igetch`: wait up to `timeout` for one key.
    ///
    /// `KEY_TIMEOUT` when nothing arrived, `KEY_NULL` when the client went away, one of
    /// the codes in [`key`] otherwise.
    pub async fn read_key(&mut self, timeout: Duration) -> u32 {
        // Output must be on the wire before the client can answer.
        if self.flush().await.is_err() {
            return KEY_NULL;
        }

        // A sequence whose continuation has not arrived within C's window is given up on
        // before the bytes behind it are read, so those bytes are decoded on their own.
        let had_pending = !self.pending.is_empty() && self.pending_since.elapsed() <= KEY_SEQ_WAIT;
        if !had_pending {
            self.pending.clear();
        }
        // The same window bounds a discard, so a truncated mouse report cannot swallow the
        // keys typed after it (`io.c:1110-1122`).
        if self.discard_active && self.discard_since.elapsed() > KEY_SEQ_WAIT {
            self.clear_discard();
        }

        // `igetch` (`io.c:1126-1129`) applies a size the transport recorded since the last key and
        // reports it before reading anything: the grid behind the caller is already the new
        // one, so it redraws instead of decoding bytes for a screen that no longer exists.
        if self.size.take() {
            return KEY_RESIZE;
        }

        if had_pending {
            // `igetch` seeds the kept bytes, then waits `timeout` for the rest of them; a
            // timeout leaves the stash to expire rather than refreshing it.
            match self.refill(timeout).await {
                Refill::Data => {}
                Refill::Timeout => return self.timeout_or_resize(),
                Refill::Closed => {
                    // EOF must reach the caller even while a sequence is held: the disconnect
                    // wins, and both the stash and any discard with it (`io.c:1920`, `1779`).
                    self.closed = true;
                    self.pending.clear();
                    self.clear_discard();
                    return KEY_NULL;
                }
            }
            self.input.splice(..0, std::mem::take(&mut self.pending));
        } else if self.input.is_empty() {
            match self.refill(timeout).await {
                Refill::Data => {}
                Refill::Timeout => return self.timeout_or_resize(),
                Refill::Closed => {
                    self.closed = true;
                    self.clear_discard();
                    return KEY_NULL;
                }
            }
            if self.input.is_empty() {
                // A partial multi-byte sequence decoded to nothing: `igetch` returns 0. A size
                // taken during that read still comes first, as the post-read take of `io.c`.
                return if self.size.take() {
                    KEY_RESIZE
                } else {
                    KEY_RETRY
                };
            }
        }

        // The LF of a CRLF pair cut between two converted buffers: the CR ended the last
        // read, this one opens with the rest of the pair (`io.c:1320-1347`, `3087cd4`).
        if self.cr_pending && !self.input.is_empty() {
            self.cr_pending = false;
            if self.input[0] == b'\n' {
                self.input.drain(..1);
                if self.input.is_empty() {
                    return if self.size.take() {
                        KEY_RESIZE
                    } else {
                        KEY_RETRY
                    };
                }
            }
        }

        let mut step = None;
        let out = match key::decode(&self.input, &mut self.discard) {
            Decoded::Key(code, n) => {
                self.input.drain(..n.min(self.input.len()));
                self.pending.clear();
                step = Some(n);
                code
            }
            Decoded::Esc(arg, n) => {
                self.input.drain(..n.min(self.input.len()));
                self.pending.clear();
                self.esc_arg = arg;
                KEY_ESC
            }
            // The tail of a sequence that can still become a key: it is kept for the next
            // reads instead of being thrown away, and the caller is told no key yet.
            Decoded::Partial(start) => {
                self.pending = self.input.split_off(start.min(self.input.len()));
                if !had_pending {
                    // C keeps the deadline the sequence got when it was first stashed
                    // (`io.c:1929-1932`), so a byte stream that dribbles in cannot extend the
                    // window forever.
                    self.pending_since = Instant::now();
                }
                self.input.clear();
                KEY_TIMEOUT
            }
            Decoded::Retry => {
                self.input.clear();
                self.pending.clear();
                KEY_RETRY
            }
        };
        // A CR that consumed the whole buffer is the half pair C remembers instead of deciding
        // it with a lookahead its buffer cannot answer: the next read may open with the LF.
        if out == key::CR && step == Some(1) && self.input.is_empty() {
            self.cr_pending = true;
        }
        self.carry_discard();

        // `io.c:1973-1978`: a window change processed during the read reaches a reader that got
        // no key, so it still learns about it before drawing again.
        if (out == KEY_TIMEOUT || out == KEY_RETRY) && self.size.take() {
            return KEY_RESIZE;
        }
        out
    }

    /// The `(out == 0 || out == KEY_TIMEOUT) && io_screen_take_resize()` rule of `igetch`.
    fn timeout_or_resize(&mut self) -> u32 {
        if self.size.take() {
            KEY_RESIZE
        } else {
            KEY_TIMEOUT
        }
    }

    /// Carries a discard that is still running to the next read (`io.c:1947-1964`), the way
    /// `key_seq_discard` does, so the rest of an unknown sequence split over reads keeps being
    /// dropped. A finished one is forgotten, and one that began here starts its own deadline.
    fn carry_discard(&mut self) {
        if self.discard.left > 0 || self.discard.open {
            if !self.discard_active || self.discard.started {
                self.discard_active = true;
                self.discard_since = Instant::now();
            }
        } else {
            self.clear_discard();
        }
    }

    /// `igetch_t`: wait up to `seconds`, retrying through timeouts.
    ///
    /// The polls are `POLL_MS` long like C's (`io.c:44`), so a resize the transport records
    /// mid-wait is taken by the next poll's timeout instead of waiting for a key that may take
    /// the whole idle limit to arrive.
    pub async fn read_key_wait(&mut self, seconds: u64) -> u32 {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(seconds);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return KEY_TIMEOUT;
            }
            let ch = self.read_key(remaining.min(POLL_MS)).await;
            if ch != KEY_TIMEOUT || self.exit.is_exiting() {
                // `io.c:1999`: `press_any_key` answers the moment the flag is up, which is how a
                // session parked here for its full idle limit still ends inside the drain.
                return ch;
            }
        }
    }

    /// One round of the site shuttle's raw read (`bbsnet_connect:1106`): whole bytes, not
    /// decoded keys.
    ///
    /// What an earlier `igetch` left in [`Terminal::input`] stays there, as it does in C's
    /// `io.c` conversion buffer: the shuttle reads the transport, and those bytes reach the
    /// next key reader after it.
    pub async fn read_raw(&mut self, timeout: Duration) -> RawRead {
        let mut buf = [0u8; LINE_BUFFER_LEN];
        let kept = self.input.len();
        loop {
            let exit = self.exit.clone();
            let done = {
                let read = tokio::time::timeout(timeout, read_bytes(&mut self.io, &mut buf));
                tokio::pin!(read);
                tokio::select! {
                    biased;
                    res = &mut read => res,
                    _ = exit.wait() => return RawRead::Idle,
                }
            };
            match done {
                Ok(Ok(0)) => {
                    self.closed = true;
                    return RawRead::Closed;
                }
                Ok(Ok(n)) => {
                    let n = self.filter_telnet(&mut buf, n);
                    self.push_input(&buf[..n]);
                    return RawRead::Bytes(self.input.split_off(kept));
                }
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(_)) => {
                    self.closed = true;
                    return RawRead::Closed;
                }
                Err(_) => return RawRead::Idle,
            }
        }
    }

    /// `igetch_reset`: drop whatever the client already sent, including a key sequence an
    /// earlier read left half-received and the payload of an unknown one it left mid-discard
    /// (`io.c:2006-2033` clears both states before and after the drain).
    ///
    /// A resize consumed by the drain was applied without its reader ever seeing it, so the
    /// pending flag is raised again, as `io.c:2032-2055` does.
    pub async fn reset_input(&mut self) {
        self.pending.clear();
        self.clear_discard();
        let mut resize_seen = false;
        loop {
            match self.read_key(POLL_MS).await {
                KEY_NULL | KEY_TIMEOUT => break,
                KEY_RESIZE => resize_seen = true,
                _ => continue,
            }
        }
        self.pending.clear();
        self.clear_discard();
        // A half CRLF pair belongs to the input being discarded, not to the next screen.
        self.cr_pending = false;
        if resize_seen {
            self.size.rearm();
        }
    }

    async fn refill(&mut self, timeout: Duration) -> Refill {
        let mut buf = [0u8; 1024];
        loop {
            let exit = self.exit.clone();
            let done = {
                let read = tokio::time::timeout(timeout, read_bytes(&mut self.io, &mut buf));
                tokio::pin!(read);
                // `biased` so a key that lands together with the shutdown is still a key: C's
                // `igetch` returned whatever the completed `select()` had read, and only tested
                // `SYS_server_exit` around a wait that produced nothing (`io.c:1197`). Dropping a
                // completed read here would swallow that byte, and the client would have to type
                // the same key twice against a server that is going down anyway.
                tokio::select! {
                    biased;
                    res = &mut read => res,
                    _ = exit.wait() => return Refill::Timeout,
                }
            };
            match done {
                Ok(Ok(0)) => {
                    self.apply_ws_resize();
                    return Refill::Closed;
                }
                Ok(Ok(n)) => {
                    self.apply_ws_resize();
                    let n = self.filter_telnet(&mut buf, n);
                    self.push_input(&buf[..n]);
                    return Refill::Data;
                }
                Ok(Err(err)) if err.kind() == io::ErrorKind::Interrupted => continue,
                Ok(Err(_)) => {
                    self.apply_ws_resize();
                    return Refill::Closed;
                }
                Err(_) => {
                    self.apply_ws_resize();
                    return Refill::Timeout;
                }
            }
        }
    }

    /// `io.c:1289-1299`: a WebSocket read that consumed a `resize:` message applies the size
    /// before the bytes around it are decoded, the way `io_screen_set_size` did.
    fn apply_ws_resize(&mut self) {
        if let Some((rows, cols)) = self.take_ws_resize() {
            self.size.set(rows as u32, cols as u32);
        }
    }

    /// The telnet command filter over freshly read bytes, before any charset conversion —
    /// the order of `io.c:1287-1338`. An SSH channel carries no telnet stream, so its pipe
    /// bytes pass through as they did in C.
    fn filter_telnet(&mut self, buf: &mut [u8], n: usize) -> usize {
        match &mut self.telnet {
            Some(filter) => filter.filter(&mut buf[..n], &self.size, &self.client_term),
            None => n,
        }
    }

    fn push_input(&mut self, bytes: &[u8]) {
        match self.charset {
            Charset::Utf8 => {
                if !self.pending_lead.is_empty() {
                    self.input.append(&mut self.pending_lead);
                }
                self.input.extend_from_slice(bytes);
                // Hold back a truncated multi-byte tail so it is not decoded as garbage.
                let tail = incomplete_utf8_len(&self.input);
                if tail > 0 {
                    let split = self.input.len() - tail;
                    self.pending_lead = self.input.split_off(split);
                }
            }
            Charset::Gbk => {
                // `io_buf_conv` (`io.c:2010-2088`, `KEY_CONTROL = 0xff` at `io.h:29`) keeps a `0xff` and the byte behind it away
                // from iconv, which is how the `IAC` triples with which a telnet client
                // answers the session's negotiation reach `igetch` whole - as the wide code
                // [`key::decode`] reads them. Converted as text they would come out as
                // replacement characters, whose three UTF-8 bytes the line editor takes for a
                // truncated Chinese character and completes with the keys typed behind them.
                let mut held = std::mem::take(&mut self.pending_lead);
                if !held.is_empty() {
                    held.extend_from_slice(bytes);
                }
                let mut src: &[u8] = if held.is_empty() { bytes } else { &held };

                // Stateful so a character split across packets decodes correctly.
                let decoder = self
                    .gbk
                    .get_or_insert_with(|| GBK.new_decoder_without_bom_handling());
                // `decode_to_*` writes into spare capacity and reports OutputFull when there
                // is none, so the worst case for the whole buffer is reserved up front.
                let room = decoder
                    .max_utf8_buffer_length(src.len())
                    .unwrap_or(src.len() * 3);
                let mut out: Vec<u8> = Vec::with_capacity(room);
                let mut decoded = String::with_capacity(room);

                while !src.is_empty() {
                    let cut = src
                        .iter()
                        .position(|&b| b == key::KEY_CONTROL as u8)
                        .unwrap_or(src.len());
                    let (segment, control) = src.split_at(cut);

                    decoded.clear();
                    let mut rest = segment;
                    while !rest.is_empty() {
                        let (result, read) =
                            decoder.decode_to_string_without_replacement(rest, &mut decoded, false);
                        // The `//IGNORE` of io.c:1322-1339: the malformed sequence has been
                        // consumed by the call above and nothing was written for it, so the
                        // text the decoder mapped behind it is kept and the scan goes on.
                        rest = &rest[read..];
                        if !matches!(result, DecoderResult::Malformed(..)) {
                            break;
                        }
                    }
                    out.extend_from_slice(decoded.as_bytes());

                    if control.is_empty() {
                        break;
                    }
                    if control.len() == 1 {
                        // The escape is split across packets. C leaves the unconsumed byte in
                        // `stdin_buf` to be converted again; the port holds it here.
                        self.pending_lead = control.to_vec();
                        break;
                    }
                    out.extend_from_slice(&control[..2]);
                    src = &control[2..];
                }

                self.input.extend_from_slice(&out);
            }
        }
    }
}

/// Bytes at the end of `buf` that start a UTF-8 sequence which is not complete.
fn incomplete_utf8_len(buf: &[u8]) -> usize {
    let mut i = buf.len();
    let mut needed = 0usize;
    while i > 0 {
        i -= 1;
        let b = buf[i];
        if b & 0xc0 == 0x80 {
            needed += 1;
            continue;
        }
        let total = if b & 0x80 == 0 {
            return 0;
        } else if b & 0xe0 == 0xc0 {
            2
        } else if b & 0xf0 == 0xe0 {
            3
        } else if b & 0xf8 == 0xf0 {
            4
        } else {
            return 0;
        };
        return if needed + 1 < total { needed + 1 } else { 0 };
    }
    0
}

enum Refill {
    Data,
    Timeout,
    Closed,
}

/// The three answers a raw read gets: `read(2)` returning bytes, `EAGAIN`, or end of stream.
pub enum RawRead {
    Bytes(Vec<u8>),
    Idle,
    Closed,
}

/// Cut a string to at most `cells` display columns.
pub fn truncate_cells(s: &str, cells: usize, width: impl Into<text::WidthMode>) -> &str {
    let width = width.into();
    let bytes = s.as_bytes();
    let split = text::split_line(bytes, cells, true, width);
    std::str::from_utf8(&bytes[..split.bytes.min(bytes.len())]).unwrap_or("")
}

/// `printf("%-*s")`: pad or truncate to exactly `cells` columns.
pub fn pad_field(s: &str, cells: usize, width: impl Into<text::WidthMode>) -> String {
    let width = width.into();
    let shown = truncate_cells(s, cells, width);
    let used = text::display_width(shown.as_bytes(), true, width);
    let mut out = shown.to_string();
    for _ in used..cells {
        out.push(' ');
    }
    out
}

/// A terminal on the transport that actually speaks telnet, for the tests that must see protocol
/// bytes on a wire: the real [`ByteIo::Tcp`] arm over a loopback socket pair, so both the
/// negotiation bypass and the input filter are the ones a client meets. The returned stream is the
/// client end.
#[cfg(test)]
pub async fn telnet_pair() -> (Terminal, TcpStream) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("loopback listener");
    let addr = listener.local_addr().expect("loopback address");
    let client = TcpStream::connect(addr).await.expect("loopback connect");
    let (server, _) = listener.accept().await.expect("loopback accept");
    let _ = client.set_nodelay(true);
    (Terminal::new(ByteIo::Tcp(server)), client)
}

#[cfg(test)]
#[path = "../../tests/test_term.rs"]
mod tests;
