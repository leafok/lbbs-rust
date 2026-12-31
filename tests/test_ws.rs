/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// A loopback socket pair: the server end is what the codec drives, the client end scripts the
/// frames.
async fn pair() -> (TcpStream, TcpStream) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let client = TcpStream::connect(addr).await.unwrap();
    let (server, _) = listener.accept().await.unwrap();
    (server, client)
}

/// A masked client frame, as RFC 6455 requires.
fn frame(fin: bool, opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(if fin { 0x80 | opcode } else { opcode });
    let mask = [0x37u8, 0xfa, 0x21, 0x3d];
    let len = payload.len();
    if len < 126 {
        out.push(0x80 | len as u8);
    } else {
        out.push(0x80 | 126);
        out.push((len >> 8) as u8);
        out.push((len & 0xff) as u8);
    }
    out.extend_from_slice(&mask);
    for (i, byte) in payload.iter().enumerate() {
        out.push(byte ^ mask[i & 0x03]);
    }
    out
}

const HANDSHAKE: &str = "GET /wss HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\n\
Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
Sec-WebSocket-Version: 13\r\n\r\n";

#[tokio::test]
async fn the_handshake_answers_the_rfc_accept_key() {
    let (mut server, mut client) = pair().await;
    let mut ip = String::new();
    let task = tokio::spawn(async move { handshake(&mut server, &mut ip).await });
    client.write_all(HANDSHAKE.as_bytes()).await.unwrap();
    let mut reply = [0u8; 512];
    let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut reply))
        .await
        .unwrap()
        .unwrap();
    let reply = std::str::from_utf8(&reply[..n]).unwrap();
    assert!(
        reply.starts_with("HTTP/1.1 101 Switching Protocols"),
        "{reply}"
    );
    // RFC 6455's own example: the key above must produce this accept value.
    assert!(
        reply.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo="),
        "{reply}"
    );
    let codec = task.await.unwrap().expect("the handshake succeeds");
    drop(codec);
}

#[tokio::test]
async fn a_plain_request_and_an_old_version_are_refused() {
    for (request, status) in [
        ("GET / HTTP/1.1\r\nHost: x\r\n\r\n", "400 Bad Request"),
        (
            "GET / HTTP/1.1\r\nHost: x\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 8\r\n\r\n",
            "426 Upgrade Required",
        ),
        (
            "POST / HTTP/1.1\r\nHost: x\r\n\r\n",
            "405 Method Not Allowed",
        ),
    ] {
        let (mut server, mut client) = pair().await;
        let mut ip = String::new();
        let task = tokio::spawn(async move { handshake(&mut server, &mut ip).await });
        client.write_all(request.as_bytes()).await.unwrap();
        let mut reply = [0u8; 256];
        let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut reply))
            .await
            .unwrap()
            .unwrap();
        let reply = std::str::from_utf8(&reply[..n]).unwrap();
        assert!(reply.contains(status), "{reply}");
        assert!(task.await.unwrap().is_err());
    }
}

#[tokio::test]
async fn the_forwarded_address_is_read_from_the_loopback_proxy() {
    let request = HANDSHAKE.replace(
        "\r\n\r\n",
        "\r\nX-Forwarded-For: 6.6.6.6, 203.0.113.9\r\nX-Real-IP: 198.51.100.7\r\n\r\n",
    );
    let (mut server, mut client) = pair().await;
    let mut ip = String::new();
    let task = tokio::spawn(async move { handshake(&mut server, &mut ip).await.map(|_| ip) });
    client.write_all(request.as_bytes()).await.unwrap();
    let mut sink = [0u8; 512];
    let _ = client.read(&mut sink).await;
    assert_eq!(
        task.await.unwrap().unwrap(),
        "198.51.100.7",
        "X-Real-IP wins"
    );

    let request = HANDSHAKE.replace(
        "\r\n\r\n",
        "\r\nX-Forwarded-For: 6.6.6.6, 203.0.113.9\r\n\r\n",
    );
    let (mut server, mut client) = pair().await;
    let mut ip = String::new();
    let task = tokio::spawn(async move { handshake(&mut server, &mut ip).await.map(|_| ip) });
    client.write_all(request.as_bytes()).await.unwrap();
    let _ = client.read(&mut sink).await;
    assert_eq!(
        task.await.unwrap().unwrap(),
        "203.0.113.9",
        "the last forwarded entry is the proxy's"
    );
}

#[tokio::test]
async fn a_masked_text_frame_becomes_keystrokes() {
    let (mut server, mut client) = pair().await;
    client.write_all(&frame(true, 0x1, b"abc")).await.unwrap();
    let mut codec = Codec::default();
    let mut buf = [0u8; 16];
    let n = codec.read(&mut server, &mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"abc");
}

#[tokio::test]
async fn an_unmasked_client_frame_is_a_protocol_error() {
    let (mut server, mut client) = pair().await;
    // FIN + text, length 1, and no mask bit.
    client.write_all(&[0x81, 0x01, b'x']).await.unwrap();
    let mut codec = Codec::default();
    let mut buf = [0u8; 4];
    assert!(codec.read(&mut server, &mut buf).await.is_err());
}

#[tokio::test]
async fn a_ping_is_answered_before_the_next_message() {
    let (mut server, mut client) = pair().await;
    client.write_all(&frame(true, 0x9, b"hi")).await.unwrap();
    client.write_all(&frame(true, 0x2, b"k")).await.unwrap();
    let mut codec = Codec::default();
    let mut buf = [0u8; 4];
    let n = codec.read(&mut server, &mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"k");
    // The pong went out on the wire: unmasked, opcode 0xa, payload "hi".
    let mut pong = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut pong))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&pong[..n], &[0x8a, 0x02, b'h', b'i']);
}

#[tokio::test]
async fn a_resize_message_is_taken_and_not_typed() {
    let (mut server, mut client) = pair().await;
    client
        .write_all(&frame(true, 0x1, b"resize:100x30"))
        .await
        .unwrap();
    client.write_all(&frame(true, 0x1, b"a")).await.unwrap();
    let mut codec = Codec::default();
    let mut buf = [0u8; 4];
    let n = codec.read(&mut server, &mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"a", "the control message is not a keystroke");
    assert_eq!(codec.take_resize(), Some((30, 100)), "rows then cols");
    assert_eq!(codec.take_resize(), None, "the size is handed out once");
}

#[tokio::test]
async fn a_frame_split_across_reads_resumes() {
    let (mut server, mut client) = pair().await;
    let wire = frame(true, 0x2, b"0123456789");
    client.write_all(&wire[..6]).await.unwrap();
    let mut codec = Codec::default();
    let mut buf = [0u8; 16];
    let partial = tokio::time::timeout(
        Duration::from_millis(100),
        codec.read(&mut server, &mut buf),
    )
    .await;
    assert!(partial.is_err(), "half a frame is no message yet");
    client.write_all(&wire[6..]).await.unwrap();
    let n = codec.read(&mut server, &mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"0123456789");
}

#[tokio::test]
async fn a_close_frame_ends_the_stream_and_is_echoed() {
    let (mut server, mut client) = pair().await;
    client.write_all(&frame(true, 0x8, b"bye")).await.unwrap();
    let mut codec = Codec::default();
    let mut buf = [0u8; 4];
    assert_eq!(codec.read(&mut server, &mut buf).await.unwrap(), 0);
    let mut echo = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut echo))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&echo[..n], &[0x88, 0x03, b'b', b'y', b'e']);
}

#[tokio::test]
async fn a_write_arrives_as_one_binary_frame() {
    let (mut server, mut client) = pair().await;
    let mut codec = Codec::default();
    let n = codec.write(&mut server, b"hello").await.unwrap();
    assert_eq!(n, 5);
    let mut wire = [0u8; 8];
    let n = tokio::time::timeout(Duration::from_secs(2), client.read(&mut wire))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(&wire[..n], &[0x82, 0x05, b'h', b'e', b'l', b'l', b'o']);
}

#[tokio::test]
async fn frames_that_arrive_with_the_request_are_kept() {
    let mut request = HANDSHAKE.as_bytes().to_vec();
    request.extend_from_slice(&frame(true, 0x1, b"ok"));
    let (mut server, mut client) = pair().await;
    client.write_all(&request).await.unwrap();
    let mut ip = String::new();
    let mut codec = handshake(&mut server, &mut ip)
        .await
        .expect("the handshake succeeds");
    let mut buf = [0u8; 4];
    let n = codec.read(&mut server, &mut buf).await.unwrap();
    assert_eq!(&buf[..n], b"ok", "a frame behind the request is not lost");
}
