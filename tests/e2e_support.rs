/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Client, process and fake-site helpers for the real daemon E2E test
//! (`tests/test_e2e_bbsd.rs`). This mirrors the helpers of `tests/test_e2e_bbsd.c`: a telnet
//! reader, a WebSocket frame client, a russh password client, a fake remote site for the station
//! hopper, and a child-process wrapper for the daemon.

#![cfg(unix)]

use std::io::{self, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use russh::{ChannelMsg, ChannelReadHalf, ChannelWriteHalf};

pub const STEP_PAUSE_MS: u64 = 200;
pub const CONNECT_TIMEOUT_MS: u64 = 15_000;

#[derive(Default)]
pub struct Checks {
    pub count: usize,
    pub failed: usize,
}

impl Checks {
    pub fn that(&mut self, ok: bool, what: &str) {
        self.count += 1;
        if !ok {
            self.failed += 1;
            println!("FAIL: {what}");
        }
    }

    pub fn step(
        &mut self,
        stream: &mut TcpStream,
        data: Option<&[u8]>,
        marker: &str,
        timeout_ms: u64,
        what: &str,
    ) -> bool {
        if let Some(data) = data {
            sleep_ms(STEP_PAUSE_MS);
            if write_all(stream, data).is_err() {
                self.that(false, what);
                return false;
            }
        }
        let (ok, tail) = wait_marker(stream, marker.as_bytes(), timeout_ms);
        self.that(ok, what);
        if !ok {
            println!("  missing [{marker}] on [{what}]; tail=[{tail}]");
        }
        ok
    }

    pub fn finish(self) {
        if self.failed == 0 {
            println!(
                "e2e_bbsd: {} of {} checks passed",
                self.count - self.failed,
                self.count
            );
        } else {
            panic!("e2e_bbsd: FAILED {} of {} checks", self.failed, self.count);
        }
    }
}

pub fn sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

pub fn write_all(stream: &mut TcpStream, data: &[u8]) -> io::Result<()> {
    stream.write_all(data)?;
    stream.flush()
}

pub fn find_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

pub fn tail_text(acc: &[u8], max: usize) -> String {
    let keep = acc.len().min(max.saturating_sub(1));
    let slice = &acc[acc.len() - keep..];
    String::from_utf8_lossy(slice)
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect()
}

fn set_read_timeout(stream: &TcpStream, ms: u64) {
    let _ = stream.set_read_timeout(Some(Duration::from_millis(ms)));
}

pub fn wait_marker(stream: &mut TcpStream, marker: &[u8], timeout_ms: u64) -> (bool, String) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let mut acc: Vec<u8> = Vec::new();
    let mut found = false;
    while Instant::now() < deadline {
        set_read_timeout(stream, 100);
        let mut buf = [0u8; 4096];
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                acc.extend_from_slice(&buf[..n]);
                if find_bytes(&acc, marker) {
                    found = true;
                    break;
                }
                if acc.len() > 65536 - 2049 {
                    let start = acc.len() - 2048;
                    acc.drain(..start);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
    (found, tail_text(&acc, 400))
}

pub fn send_pause(stream: &mut TcpStream, data: &[u8]) {
    sleep_ms(STEP_PAUSE_MS);
    let _ = write_all(stream, data);
}

pub fn connect_tcp(port: u16) -> io::Result<TcpStream> {
    TcpStream::connect(("127.0.0.1", port))
}

pub fn wait_eof(stream: &mut TcpStream, timeout_ms: u64) -> bool {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        set_read_timeout(stream, 200);
        let mut buf = [0u8; 1024];
        match stream.read(&mut buf) {
            Ok(0) => return true,
            Ok(_) => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) =>
            {
                continue;
            }
            Err(_) => continue,
        }
    }
    false
}

pub fn pick_free_port() -> io::Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    Ok(listener.local_addr()?.port())
}

pub fn open_loopback_listener() -> io::Result<(TcpListener, u16)> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    Ok((listener, port))
}

/// `bind_loopback_port`: holds a port busy for the startup-conflict case.
pub fn bind_loopback_port(port: u16) -> io::Result<socket2::Socket> {
    let socket = socket2::Socket::new(
        socket2::Domain::IPV4,
        socket2::Type::STREAM,
        Some(socket2::Protocol::TCP),
    )?;
    socket.set_reuse_address(true)?;
    let addr: SocketAddr = format!("127.0.0.1:{port}")
        .parse()
        .expect("loopback address");
    socket.bind(&addr.into())?;
    socket.listen(1)?;
    Ok(socket)
}

pub fn read_file_head(path: &std::path::Path) -> Option<String> {
    let bytes = std::fs::read(path).ok()?;
    let head = &bytes[..bytes.len().min(65535)];
    Some(String::from_utf8_lossy(head).into_owned())
}

pub struct FakeSite {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
}

impl FakeSite {
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

pub fn start_fake_site(listener: TcpListener) -> io::Result<FakeSite> {
    listener.set_nonblocking(true)?;
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = Arc::clone(&stop);
    let join = std::thread::spawn(move || {
        while !stop_thread.load(Ordering::Acquire) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.write_all(b"REMOTE_BANNER\r\n");
                    let mut acc: Vec<u8> = Vec::new();
                    loop {
                        set_read_timeout(&stream, 100);
                        let mut buf = [0u8; 1024];
                        match stream.read(&mut buf) {
                            Ok(0) => break,
                            Ok(n) => {
                                acc.extend_from_slice(&buf[..n]);
                                if find_bytes(&acc, b"PING") {
                                    let _ = stream.write_all(b"PONG\r\n");
                                    acc.clear();
                                } else if find_bytes(&acc, b"QUIT") {
                                    let _ = stream.write_all(b"BYE\r\n");
                                    sleep_ms(50);
                                    break;
                                }
                            }
                            Err(err)
                                if matches!(
                                    err.kind(),
                                    io::ErrorKind::WouldBlock
                                        | io::ErrorKind::TimedOut
                                        | io::ErrorKind::Interrupted
                                ) =>
                            {
                                continue;
                            }
                            Err(_) => break,
                        }
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => sleep_ms(20),
                Err(_) => break,
            }
        }
    });
    Ok(FakeSite {
        stop,
        join: Some(join),
    })
}

pub struct ChildProc {
    child: Child,
}

impl ChildProc {
    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGTERM);
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            sleep_ms(50);
        }
        unsafe {
            libc::kill(self.child.id() as i32, libc::SIGKILL);
        }
        let _ = self.child.wait();
    }
}

pub fn spawn_bbsd(
    bbsd_path: &std::path::Path,
    out_path: &std::path::Path,
) -> io::Result<ChildProc> {
    let out = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(out_path)?;
    let err = out.try_clone()?;
    let child = Command::new(bbsd_path)
        .arg("-f")
        .stdin(Stdio::null())
        .stdout(Stdio::from(out))
        .stderr(Stdio::from(err))
        .spawn()?;
    Ok(ChildProc { child })
}

pub fn wait_port_open(port: u16, timeout_ms: u64, child: &mut ChildProc) -> (bool, bool) {
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    while Instant::now() < deadline {
        if connect_tcp(port).is_ok() {
            return (true, false);
        }
        if child.try_wait().ok().flatten().is_some() {
            return (false, true);
        }
        sleep_ms(50);
    }
    (false, false)
}

pub fn open_telnet_login(checks: &mut Checks, port: u16) -> Option<TcpStream> {
    let Some(mut stream) = connect_tcp(port).ok() else {
        checks.that(false, "auth session connects");
        return None;
    };
    let (ok, _) = wait_marker(&mut stream, b"[U]: ", 8000);
    if !ok {
        checks.that(false, "auth charset prompt");
        return None;
    }
    if !checks.step(
        &mut stream,
        Some(b"U\r"),
        "[V]: ",
        5000,
        "auth UTF-8 selection",
    ) || !checks.step(
        &mut stream,
        Some(b"F\r"),
        "guest",
        5000,
        "auth fixed width selection",
    ) {
        return None;
    }
    Some(stream)
}

// ---------------------------------------------------------------------------
// WebSocket frame client
// ---------------------------------------------------------------------------

pub struct WsClient {
    pub stream: TcpStream,
    raw: Vec<u8>,
    closed: bool,
}

pub fn ws_connect(port: u16) -> io::Result<WsClient> {
    let mut stream = connect_tcp(port)?;
    let req = "GET / HTTP/1.1\r\n\
               Host: 127.0.0.1\r\n\
               Upgrade: websocket\r\n\
               Connection: Upgrade\r\n\
               Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
               Sec-WebSocket-Version: 13\r\n\r\n";
    write_all(&mut stream, req.as_bytes())?;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut resp: Vec<u8> = Vec::new();
    let mut hdr_end: Option<usize> = None;
    while Instant::now() < deadline && hdr_end.is_none() {
        set_read_timeout(&stream, 100);
        let mut buf = [0u8; 2048];
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&buf[..n]);
                if let Some(pos) = resp.windows(4).position(|w| w == b"\r\n\r\n") {
                    hdr_end = Some(pos + 4);
                }
            }
            Err(err)
                if matches!(
                    err.kind(),
                    io::ErrorKind::WouldBlock
                        | io::ErrorKind::TimedOut
                        | io::ErrorKind::Interrupted
                ) => {}
            Err(_) => break,
        }
    }
    let Some(header_len) = hdr_end else {
        return Err(io::Error::other("no HTTP response header"));
    };
    let head = String::from_utf8_lossy(&resp[..header_len]);
    if !head.starts_with("HTTP/1.1 101")
        || !head.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=")
    {
        return Err(io::Error::other("WebSocket handshake refused"));
    }
    let leftover = resp[header_len..].to_vec();
    Ok(WsClient {
        stream,
        raw: leftover,
        closed: false,
    })
}

impl WsClient {
    pub fn send_frame(&mut self, opcode: u8, data: &[u8]) -> io::Result<()> {
        const MASK: [u8; 4] = [0x37, 0xfa, 0x21, 0x3d];
        let mut frame: Vec<u8> = Vec::with_capacity(data.len() + 14);
        frame.push(0x80 | (opcode & 0x0f));
        if data.len() < 126 {
            frame.push(0x80 | data.len() as u8);
        } else if data.len() < 65536 {
            frame.push(0x80 | 126);
            frame.extend_from_slice(&(data.len() as u16).to_be_bytes());
        } else {
            frame.push(0x80 | 127);
            frame.extend_from_slice(&(data.len() as u64).to_be_bytes());
        }
        frame.extend_from_slice(&MASK);
        for (i, b) in data.iter().enumerate() {
            frame.push(b ^ MASK[i & 3]);
        }
        write_all(&mut self.stream, &frame)
    }

    pub fn wait_marker(&mut self, marker: &[u8], timeout_ms: u64) -> (bool, String) {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut acc: Vec<u8> = Vec::new();
        let mut found = false;
        while Instant::now() < deadline && !found && !self.closed {
            loop {
                if self.raw.len() < 2 {
                    break;
                }
                let b0 = self.raw[0];
                let b1 = self.raw[1];
                let opcode = b0 & 0x0f;
                let masked = (b1 & 0x80) != 0;
                let mut plen = (b1 & 0x7f) as usize;
                let mut hdr = 2usize;
                if plen == 126 {
                    if self.raw.len() < 4 {
                        break;
                    }
                    plen = (usize::from(self.raw[2]) << 8) | usize::from(self.raw[3]);
                    hdr = 4;
                } else if plen == 127 {
                    if self.raw.len() < 10 {
                        break;
                    }
                    plen = 0;
                    for &b in &self.raw[2..10] {
                        plen = (plen << 8) | usize::from(b);
                    }
                    hdr = 10;
                }
                let pay_off = hdr + if masked { 4 } else { 0 };
                let total = pay_off + plen;
                if self.raw.len() < total {
                    break;
                }
                if opcode == 0x8 {
                    self.closed = true;
                } else if opcode < 0x8 {
                    for k in 0..plen {
                        let mut ch = self.raw[pay_off + k];
                        if masked {
                            ch ^= self.raw[hdr + (k & 3)];
                        }
                        if acc.len() + 2 > 65536 {
                            let start = acc.len() - 2048;
                            acc.drain(..start);
                        }
                        acc.push(ch);
                    }
                    if find_bytes(&acc, marker) {
                        found = true;
                    }
                }
                self.raw.drain(..total);
                if found || self.closed {
                    break;
                }
            }
            if found || self.closed {
                break;
            }
            set_read_timeout(&self.stream, 50);
            let mut buf = [0u8; 4096];
            match self.stream.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => self.raw.extend_from_slice(&buf[..n]),
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => break,
            }
        }
        (found, tail_text(&acc, 400))
    }

    pub fn step(
        &mut self,
        checks: &mut Checks,
        data: Option<&[u8]>,
        opcode: u8,
        marker: &str,
        timeout_ms: u64,
        what: &str,
    ) -> bool {
        if let Some(data) = data {
            sleep_ms(STEP_PAUSE_MS);
            if self.send_frame(opcode, data).is_err() {
                checks.that(false, what);
                return false;
            }
        }
        let (ok, tail) = self.wait_marker(marker.as_bytes(), timeout_ms);
        checks.that(ok, what);
        if !ok {
            println!("  missing [{marker}] on [{what}]; tail=[{tail}]");
        }
        ok
    }

    pub fn send_pause(&mut self, data: &[u8]) {
        sleep_ms(STEP_PAUSE_MS);
        let _ = self.send_frame(0x2, data);
    }

    pub fn close(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
    }
}

// ---------------------------------------------------------------------------
// SSH client (russh)
// ---------------------------------------------------------------------------

pub struct ClientHandler;

impl russh::client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        _server_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        Ok(true)
    }
}

pub struct SshClient {
    pub handle: russh::client::Handle<ClientHandler>,
    read: ChannelReadHalf,
    write: ChannelWriteHalf<russh::client::Msg>,
    eof: bool,
}

pub async fn ssh_connect(
    port: u16,
    user: &str,
    password: &str,
) -> Result<russh::client::Handle<ClientHandler>, String> {
    let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("tcp connect: {e}"))?;
    let config = Arc::new(russh::client::Config::default());
    let mut handle = russh::client::connect_stream(config, stream, ClientHandler)
        .await
        .map_err(|e| format!("ssh connect: {e}"))?;
    let result = handle
        .authenticate_password(user, password)
        .await
        .map_err(|e| format!("ssh auth: {e}"))?;
    if !result.success() {
        return Err("ssh password refused".to_string());
    }
    Ok(handle)
}

pub async fn ssh_open(port: u16, user: &str, password: &str) -> Result<SshClient, String> {
    let handle = ssh_connect(port, user, password).await?;
    let channel = handle
        .channel_open_session()
        .await
        .map_err(|e| format!("ssh channel: {e}"))?;
    channel
        .request_pty(false, "xterm", 80, 24, 0, 0, &[])
        .await
        .map_err(|e| format!("ssh pty: {e}"))?;
    channel
        .request_shell(false)
        .await
        .map_err(|e| format!("ssh shell: {e}"))?;
    let (read, write) = channel.split();
    Ok(SshClient {
        handle,
        read,
        write,
        eof: false,
    })
}

impl SshClient {
    pub async fn wait_marker(&mut self, marker: &[u8], timeout_ms: u64) -> (bool, String) {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        let mut acc: Vec<u8> = Vec::new();
        let mut found = false;
        while Instant::now() < deadline && !found && !self.eof {
            let left = deadline.saturating_duration_since(Instant::now());
            let wait = left.min(Duration::from_millis(50));
            match tokio::time::timeout(wait, self.read.wait()).await {
                Ok(Some(ChannelMsg::Data { data })) => {
                    acc.extend_from_slice(&data);
                    if find_bytes(&acc, marker) {
                        found = true;
                        break;
                    }
                    if acc.len() > 65536 - 2049 {
                        let start = acc.len() - 2048;
                        acc.drain(..start);
                    }
                }
                Ok(Some(ChannelMsg::ExtendedData { .. })) => {}
                Ok(Some(ChannelMsg::Eof)) | Ok(Some(ChannelMsg::Close)) | Ok(None) => {
                    self.eof = true;
                    break;
                }
                Ok(Some(_)) => {}
                Err(_) => {}
            }
        }
        (found, tail_text(&acc, 400))
    }

    pub async fn step(
        &mut self,
        checks: &mut Checks,
        data: Option<&[u8]>,
        marker: &str,
        timeout_ms: u64,
        what: &str,
    ) -> bool {
        if let Some(data) = data {
            sleep_ms(STEP_PAUSE_MS);
            if self.write.data_bytes(data.to_vec()).await.is_err() {
                checks.that(false, what);
                return false;
            }
        }
        let (ok, tail) = self.wait_marker(marker.as_bytes(), timeout_ms).await;
        checks.that(ok, what);
        if !ok {
            println!("  missing [{marker}] on [{what}]; tail=[{tail}]");
        }
        ok
    }

    pub async fn send_pause(&mut self, data: &[u8]) {
        sleep_ms(STEP_PAUSE_MS);
        let _ = self.write.data_bytes(data.to_vec()).await;
    }

    pub async fn window_change(&self, cols: u32, rows: u32) -> bool {
        self.write.window_change(cols, rows, 0, 0).await.is_ok()
    }

    pub async fn wait_eof(&mut self, timeout_ms: u64) -> bool {
        let deadline = Instant::now() + Duration::from_millis(timeout_ms);
        while Instant::now() < deadline {
            if self.eof {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            let wait = left.min(Duration::from_millis(50));
            match tokio::time::timeout(wait, self.read.wait()).await {
                Ok(Some(ChannelMsg::Eof)) | Ok(Some(ChannelMsg::Close)) | Ok(None) => {
                    self.eof = true;
                    return true;
                }
                Ok(Some(ChannelMsg::Data { .. }))
                | Ok(Some(ChannelMsg::ExtendedData { .. }))
                | Ok(Some(_))
                | Err(_) => {}
            }
        }
        false
    }

    pub async fn close(self) {
        let _ = self.write.eof().await;
        let _ = self.write.close().await;
        let _ = self
            .handle
            .disconnect(russh::Disconnect::ByApplication, "", "")
            .await;
    }
}

pub async fn ssh_password_auth(port: u16, user: &str, password: &str) -> bool {
    ssh_connect(port, user, password).await.is_ok()
}

pub async fn ssh_password_retries(port: u16, user: &str, attempts: usize) -> usize {
    let mut denied = 0usize;
    let Ok(stream) = tokio::net::TcpStream::connect(("127.0.0.1", port)).await else {
        return 0;
    };
    let config = Arc::new(russh::client::Config::default());
    let Ok(mut handle) = russh::client::connect_stream(config, stream, ClientHandler).await else {
        return 0;
    };
    for _ in 0..attempts {
        match handle.authenticate_password(user, "badpass").await {
            Ok(result) if result.success() => break,
            Ok(_) => denied += 1,
            Err(_) => {
                denied += 1;
                break;
            }
        }
        sleep_ms(50);
    }
    sleep_ms(300);
    let _ = handle
        .disconnect(russh::Disconnect::ByApplication, "", "")
        .await;
    denied
}
