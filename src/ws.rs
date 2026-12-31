/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! WebSocket transport (RFC 6455), server side only — port of `src/ws.c`.
//!
//! The BBS still writes and reads one byte stream; this module turns it into binary frames and
//! turns client frames back into keystrokes. Text messages that carry a `resize:<cols>x<rows>`
//! control message are consumed here and reported through [`WsIo::take_resize`].
//!
//! # Deviations from C
//!
//! * C's `ws_read` returns 0 when only control frames arrived, and `igetch` answers that with a
//!   retry so it does not wait out its timeout. Here a control frame is consumed and the read
//!   keeps waiting for a data message, so a ping-only read ends with the caller's timeout
//!   instead of a retry — the same "no key yet", one wake-up later.
//! * The outbound control queue (`ctl_out_buf`) exists in C because a control frame must not be
//!   written into an unfinished data frame's payload. One task here owns the socket and every
//!   frame is written whole before the next one starts, so a pong goes out on the spot.
//! * C's handshake polls the socket in 100 ms rounds for up to ten seconds; the port's reads are
//!   async, so the same ten seconds is the deadline around the read loop.

use std::collections::VecDeque;
use std::io;
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// `WS_REQUEST_MAX` (`ws.c:34`).
const WS_REQUEST_MAX: usize = 8192;
/// `WS_HEADER_WAIT_ROUNDS * WS_HEADER_WAIT_MS`: ten seconds to finish the HTTP request.
const WS_HEADER_WAIT: Duration = Duration::from_secs(10);
/// `WS_RD_BUF_SIZE`.
const WS_RD_BUF_SIZE: usize = 8192;
/// `WS_MSG_MAX`: the largest message a client may send.
const WS_MSG_MAX: usize = 256 * 1024;
/// `WS_CTL_MAX`: the largest control frame payload.
const WS_CTL_MAX: usize = 125;

const OP_CONTINUATION: u8 = 0x0;
const OP_TEXT: u8 = 0x1;
const OP_BINARY: u8 = 0x2;
const OP_CLOSE: u8 = 0x8;
const OP_PING: u8 = 0x9;
const OP_PONG: u8 = 0xa;

/// A WebSocket connection's framing state around one socket: the bytes read but not yet parsed,
/// the keystrokes a message left over, the frame whose payload is still arriving, and the size a
/// `resize:` text message asked for.
#[derive(Default)]
pub struct Codec {
    /// `rd_buf`/`rd_len`: the HTTP request and the first frames can arrive in one read; what is
    /// behind the request header stays here for the frame parser.
    rd: Vec<u8>,
    /// Keystroke bytes of the current message not yet handed to the terminal.
    app: VecDeque<u8>,
    /// The message being assembled from fragments.
    msg: Vec<u8>,
    msg_active: bool,
    msg_opcode: u8,
    /// The frame whose payload is still arriving: a header is consumed once, so a read that ends
    /// in the middle of a payload resumes there instead of parsing payload bytes as a header.
    frame_open: bool,
    frame_left: u64,
    frame_fin: bool,
    frame_control: bool,
    frame_opcode: u8,
    frame_mask: [u8; 4],
    frame_off: usize,
    /// `ws_take_resize`'s pending size.
    resize: Option<(u16, u16)>,
}

impl Codec {
    /// Bytes the HTTP handshake left behind: they already belong to the frame stream.
    pub fn with_leftover(leftover: &[u8]) -> Codec {
        Codec {
            rd: leftover.to_vec(),
            ..Codec::default()
        }
    }

    /// `ws_take_resize`: the terminal size a `resize:` message asked for, once.
    pub fn take_resize(&mut self) -> Option<(u16, u16)> {
        self.resize.take()
    }

    /// `ws_read`: copy up to `out.len()` keystroke bytes. `Ok(0)` is the peer gone, the way
    /// [`AsyncReadExt::read`] reports it.
    pub async fn read(&mut self, stream: &mut TcpStream, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if !self.app.is_empty() {
                let n = out.len().min(self.app.len());
                for slot in out.iter_mut().take(n) {
                    *slot = self.app.pop_front().unwrap_or(0);
                }
                return Ok(n);
            }
            if !self.parse(stream).await? {
                return Ok(0); // the peer is gone, or its close frame ended the stream
            }
            if self.app.is_empty() {
                return Ok(0);
            }
        }
    }

    /// `ws_write`: one binary frame. Every frame is written whole, so the count is the payload's.
    pub async fn write(&mut self, stream: &mut TcpStream, buf: &[u8]) -> io::Result<usize> {
        let mut hdr = [0u8; 10];
        let n = frame_header(&mut hdr, OP_BINARY, buf.len());
        stream.write_all(&hdr[..n]).await?;
        stream.write_all(buf).await?;
        Ok(buf.len())
    }

    /// Consume bytes until a data message is ready (`Ok(true)`) or the peer is gone (`Ok(false)`),
    /// handling control frames on the way.
    async fn parse(&mut self, stream: &mut TcpStream) -> io::Result<bool> {
        loop {
            if !self.frame_open && !self.read_header(stream).await? {
                return Ok(false);
            }

            while self.frame_left > 0 {
                if self.rd.is_empty() && !self.fill(stream).await? {
                    return Ok(false);
                }
                let take = self.rd.len().min(self.frame_left as usize);
                let payload: Vec<u8> = (0..take)
                    .map(|i| self.rd[i] ^ self.frame_mask[(self.frame_off + i) & 0x03])
                    .collect();
                self.rd.drain(..take);

                if self.frame_control {
                    self.msg.clear();
                    self.msg.extend_from_slice(&payload);
                } else {
                    if self.msg.len() + take > WS_MSG_MAX {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "ws: message larger than WS_MSG_MAX",
                        ));
                    }
                    self.msg.extend_from_slice(&payload);
                }
                self.frame_off += take;
                self.frame_left -= take as u64;
            }
            self.frame_open = false;

            if self.frame_control {
                let payload = std::mem::take(&mut self.msg);
                match self.frame_opcode {
                    OP_CLOSE => {
                        // Echo the close and end the stream.
                        let mut hdr = [0u8; 10];
                        let n = frame_header(&mut hdr, OP_CLOSE, payload.len());
                        let _ = stream.write_all(&hdr[..n]).await;
                        let _ = stream.write_all(&payload).await;
                        return Ok(false);
                    }
                    OP_PING => {
                        let mut hdr = [0u8; 10];
                        let n = frame_header(&mut hdr, OP_PONG, payload.len());
                        let _ = stream.write_all(&hdr[..n]).await;
                        let _ = stream.write_all(&payload).await;
                    }
                    _ => {} // pong and unknown control frames are ignored
                }
                continue;
            }

            if !self.frame_fin {
                continue; // fragment; the rest arrives later
            }

            let opcode = self.msg_opcode;
            let text = std::mem::take(&mut self.msg);
            self.msg_active = false;

            if opcode == OP_TEXT
                && let Some((cols, rows)) = parse_resize(&text)
            {
                self.resize = Some((rows, cols));
                continue;
            }
            if text.is_empty() {
                continue;
            }
            self.app.extend(text);
            return Ok(true);
        }
    }

    /// One frame header, filling the buffer as needed. `Ok(false)` is the peer gone.
    async fn read_header(&mut self, stream: &mut TcpStream) -> io::Result<bool> {
        loop {
            if self.rd.len() < 2 {
                if !self.fill(stream).await? {
                    return Ok(false);
                }
                continue;
            }

            let b0 = self.rd[0];
            let b1 = self.rd[1];
            let fin = b0 & 0x80 != 0;
            let opcode = b0 & 0x0f;

            if b0 & 0x70 != 0 {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ws: reserved frame bit set",
                ));
            }
            if b1 & 0x80 == 0 {
                // A client frame must be masked.
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "ws: unmasked client frame",
                ));
            }

            let mut left = (b1 & 0x7f) as u64;
            let mut need = 2usize;
            if left == 126 {
                if self.rd.len() < 4 {
                    if !self.fill(stream).await? {
                        return Ok(false);
                    }
                    continue;
                }
                left = ((self.rd[2] as u64) << 8) | self.rd[3] as u64;
                need = 4;
            } else if left == 127 {
                if self.rd.len() < 10 {
                    if !self.fill(stream).await? {
                        return Ok(false);
                    }
                    continue;
                }
                left = 0;
                for i in 0..8 {
                    left = (left << 8) | self.rd[2 + i] as u64;
                }
                if left & 0x8000_0000_0000_0000 != 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ws: frame length with its high bit set",
                    ));
                }
                need = 10;
            }
            if self.rd.len() < need + 4 {
                if !self.fill(stream).await? {
                    return Ok(false);
                }
                continue;
            }

            let mut mask = [0u8; 4];
            mask.copy_from_slice(&self.rd[need..need + 4]);
            self.rd.drain(..need + 4);

            if opcode >= 0x8 {
                // Control frames are short and never fragmented.
                if !fin {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ws: fragmented control frame",
                    ));
                }
                if left > WS_CTL_MAX as u64 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ws: oversized control frame",
                    ));
                }
                self.msg.clear();
            } else {
                if opcode != OP_CONTINUATION && opcode != OP_TEXT && opcode != OP_BINARY {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ws: unsupported opcode",
                    ));
                }
                if opcode != OP_CONTINUATION {
                    if self.msg_active {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "ws: new message inside a fragmented one",
                        ));
                    }
                    self.msg_active = true;
                    self.msg_opcode = opcode;
                    self.msg.clear();
                } else if !self.msg_active {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "ws: continuation without a message",
                    ));
                }
            }

            self.frame_opcode = opcode;
            self.frame_control = opcode >= 0x8;
            self.frame_fin = fin;
            self.frame_left = left;
            self.frame_mask = mask;
            self.frame_off = 0;
            self.frame_open = true;
            return Ok(true);
        }
    }

    /// One socket read into the buffer. `Ok(false)` is end of stream.
    async fn fill(&mut self, stream: &mut TcpStream) -> io::Result<bool> {
        let mut buf = [0u8; WS_RD_BUF_SIZE];
        loop {
            match stream.read(&mut buf).await {
                Ok(0) => return Ok(false),
                Ok(n) => {
                    self.rd.extend_from_slice(&buf[..n]);
                    return Ok(true);
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => return Err(err),
            }
        }
    }
}

/// `ws_frame_header`: server frames are unmasked, so the header is the opcode, the length and,
/// for 16- and 64-bit lengths, the big-endian length behind it.
fn frame_header(hdr: &mut [u8; 10], opcode: u8, len: usize) -> usize {
    hdr[0] = 0x80 | (opcode & 0x0f);
    if len < 126 {
        hdr[1] = len as u8;
        2
    } else if len <= 0xffff {
        hdr[1] = 126;
        hdr[2] = (len >> 8) as u8;
        hdr[3] = (len & 0xff) as u8;
        4
    } else {
        hdr[1] = 127;
        for i in 0..8 {
            hdr[2 + i] = ((len as u64) >> ((7 - i) * 8)) as u8;
        }
        10
    }
}

/// `ws_parse_resize` (`ws.c:785-834`): `resize:<cols>x<rows>`, both numbers capped at 10000 and
/// the whole message consumed.
fn parse_resize(s: &[u8]) -> Option<(u16, u16)> {
    let rest = s.strip_prefix(b"resize:".as_slice())?;
    let mut it = rest.split(|b| *b == b'x' || *b == b',');
    let cols = number(it.next()?)?;
    let rows = number(it.next()?)?;
    if it.next().is_some() {
        return None;
    }
    Some((cols, rows))
}

fn number(digits: &[u8]) -> Option<u16> {
    if digits.is_empty() {
        return None;
    }
    let mut n: u32 = 0;
    for d in digits {
        if !d.is_ascii_digit() {
            return None;
        }
        n = n * 10 + (*d - b'0') as u32;
        if n > 10000 {
            return None;
        }
    }
    Some(n as u16)
}

// ---- handshake ----

/// `ws_handshake` (`ws.c:390-532`): perform the HTTP upgrade on a connected socket. Returns the
/// framing that follows (with the bytes that arrived behind the request preloaded) and the
/// visitor address the loopback proxy forwarded, if it did.
pub async fn handshake(stream: &mut TcpStream, client_ip: &mut String) -> io::Result<Codec> {
    client_ip.clear();
    let deadline = Instant::now() + WS_HEADER_WAIT;
    let mut req: Vec<u8> = Vec::new();
    let header_end = loop {
        if let Some(at) = find(&req, b"\r\n\r\n") {
            break at;
        }
        if req.len() >= WS_REQUEST_MAX - 1 {
            reply_error(stream, "431 Request Header Fields Too Large").await;
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "header too large",
            ));
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            reply_error(stream, "408 Request Timeout").await;
            return Err(io::Error::new(io::ErrorKind::TimedOut, "header timeout"));
        }
        let mut buf = [0u8; 1024];
        match tokio::time::timeout(left, stream.read(&mut buf)).await {
            Ok(Ok(0)) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
            Ok(Ok(n)) => req.extend_from_slice(&buf[..n]),
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                reply_error(stream, "408 Request Timeout").await;
                return Err(io::Error::new(io::ErrorKind::TimedOut, "header timeout"));
            }
        }
    };

    let header = std::str::from_utf8(&req[..header_end]).unwrap_or("");
    if !header.starts_with("GET ") {
        reply_error(stream, "405 Method Not Allowed").await;
        return Err(io::Error::new(io::ErrorKind::InvalidData, "method"));
    }
    let upgrade = header_value(header, "Upgrade").unwrap_or_default();
    let connection = header_value(header, "Connection").unwrap_or_default();
    let key = header_value(header, "Sec-WebSocket-Key").unwrap_or_default();
    if key.is_empty()
        || !upgrade.eq_ignore_ascii_case("websocket")
        || !connection.to_ascii_lowercase().contains("upgrade")
    {
        reply_error(stream, "400 Bad Request").await;
        return Err(io::Error::new(io::ErrorKind::InvalidData, "upgrade"));
    }
    // The version is optional in old clients, but a value that is neither absent nor 13 is
    // refused.
    if let Some(version) = header_value(header, "Sec-WebSocket-Version")
        && version != "13"
    {
        reply_error(stream, "426 Upgrade Required").await;
        return Err(io::Error::new(io::ErrorKind::InvalidData, "version"));
    }

    let accept = accept_key(&key);
    let reply = format!(
        "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n"
    );
    stream.write_all(reply.as_bytes()).await?;

    // Frames that arrived in the same read as the request already belong to the frame stream.
    let leftover = req[header_end + 4..].to_vec();

    if let Ok(peer) = stream.peer_addr()
        && peer.ip().is_loopback()
    {
        // The proxy names the visitor in X-Real-IP; X-Forwarded-For is a list the client may
        // have started, so only its last entry (the one our proxy appended) means anything.
        let forwarded = header_value(header, "X-Real-IP").or_else(|| {
            header_value(header, "X-Forwarded-For")
                .and_then(|v| v.rsplit(',').next().map(|s| s.to_string()))
        });
        if let Some(ip) = forwarded.map(|v| v.trim().to_string())
            && ip.parse::<std::net::Ipv4Addr>().is_ok()
        {
            *client_ip = ip;
        }
    }

    Ok(Codec::with_leftover(&leftover))
}

async fn reply_error(stream: &mut TcpStream, status: &str) {
    let reply = format!("HTTP/1.1 {status}\r\nConnection: close\r\nContent-Length: 0\r\n\r\n");
    let _ = stream.write_all(reply.as_bytes()).await;
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

/// `ws_header_value` (`ws.c:209-263`): case-insensitive name, value from behind the colon to the
/// end of its line. Only the first match counts.
fn header_value(req: &str, name: &str) -> Option<String> {
    for line in req.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        if let Some((key, value)) = line.split_once(':')
            && key.trim().eq_ignore_ascii_case(name)
        {
            return Some(value.trim().to_string());
        }
    }
    None
}

/// `ws_accept_key` (`ws.c:181-193`): base64(SHA-1(key + GUID)).
fn accept_key(key: &str) -> String {
    const GUID: &str = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
    let mut input = key.as_bytes().to_vec();
    input.extend_from_slice(GUID.as_bytes());
    base64(&sha1(&input))
}

/// `base64_encode` (`base64.c:43-80`, extracted from `ws.c` by `a7da6ec`), padding included.
fn base64(input: &[u8]) -> String {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i + 2 < input.len() {
        out.push(ALPHABET[(input[i] >> 2) as usize] as char);
        out.push(ALPHABET[(((input[i] & 0x03) << 4) | (input[i + 1] >> 4)) as usize] as char);
        out.push(ALPHABET[(((input[i + 1] & 0x0f) << 2) | (input[i + 2] >> 6)) as usize] as char);
        out.push(ALPHABET[(input[i + 2] & 0x3f) as usize] as char);
        i += 3;
    }
    if i < input.len() {
        out.push(ALPHABET[(input[i] >> 2) as usize] as char);
        if i + 1 < input.len() {
            out.push(ALPHABET[(((input[i] & 0x03) << 4) | (input[i + 1] >> 4)) as usize] as char);
            out.push(ALPHABET[((input[i + 1] & 0x0f) << 2) as usize] as char);
        } else {
            out.push(ALPHABET[((input[i] & 0x03) << 4) as usize] as char);
            out.push('=');
            out.push('=');
            return out;
        }
        out.push('=');
    }
    out
}

/// `ws_sha1_*` (`ws.c:51-175`): SHA-1, exactly the block function the handshake needs.
fn sha1(input: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    let mut msg = input.to_vec();
    let bits = (input.len() as u64) * 8;
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bits.to_be_bytes());

    for block in msg.chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                block[i * 4],
                block[i * 4 + 1],
                block[i * 4 + 2],
                block[i * 4 + 3],
            ]);
        }
        for i in 16..80 {
            let t = w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16];
            w[i] = t.rotate_left(1);
        }

        let (mut a, mut b, mut c, mut d, mut e) = (h[0], h[1], h[2], h[3], h[4]);
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | ((!b) & d), 0x5A827999u32),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a
                .rotate_left(5)
                .wrapping_add(f)
                .wrapping_add(e)
                .wrapping_add(k)
                .wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
    }

    let mut digest = [0u8; 20];
    for (i, word) in h.iter().enumerate() {
        digest[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

#[cfg(test)]
#[path = "../tests/test_ws.rs"]
mod tests;
