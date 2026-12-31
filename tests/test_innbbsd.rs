/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::nntp::*;
use super::*;

#[test]
fn find_line_and_parse_code() {
    assert_eq!(find_line(b"200 ok\r\n", 64), LineFind::Ok(6));
    assert_eq!(find_line(b"200 ok\r", 64), LineFind::Incomplete);
    assert_eq!(find_line(b"200", 64), LineFind::Incomplete);
    assert_eq!(find_line(b"", 64), LineFind::Incomplete);
    assert_eq!(find_line(b"abcdefrhij\r\n", 5), LineFind::TooLong);
    assert_eq!(find_line(b"abcde\r\n", 5), LineFind::Ok(5));

    assert_eq!(parse_code(b"200 ready"), 200);
    assert_eq!(parse_code(b"335"), 335);
    assert_eq!(parse_code(b"20"), -1);
    assert_eq!(parse_code(b"2a0"), -1);
    assert_eq!(parse_code(b""), -1);
}

#[test]
fn stuff_and_unstuff() {
    assert_eq!(
        stuff_body(b"hello\n.world", 64).unwrap(),
        b"hello\r\n..world"
    );
    assert_eq!(stuff_body(b"a\r\n.b\r\n", 64).unwrap(), b"a\r\n..b\r\n");
    assert_eq!(stuff_body(b".", 64).unwrap(), b"..");
    assert_eq!(stuff_body(b"", 64).unwrap(), b"");
    assert_eq!(stuff_body(b".", 2).unwrap(), b"..");
    assert!(stuff_body(b".", 1).is_none());

    assert_eq!(
        unstuff_body(b"..hello\r\n.dot\r\nplain\r\n", 64).unwrap(),
        b".hello\n.dot\nplain\n"
    );
    assert_eq!(unstuff_body(b"..\r\n", 64).unwrap(), b".\n");
    assert_eq!(unstuff_body(b"a\n..b\n", 64).unwrap(), b"a\n.b\n");
    assert_eq!(unstuff_body(b".\r\n", 64).unwrap(), b".\n");
    assert!(unstuff_body(b"..x", 1).is_none());
}

#[test]
fn block_end_split_and_headers() {
    assert_eq!(find_block_end(b"abc\r\n.\r\n", 0), Some((5, 8)));
    assert_eq!(find_block_end(b".\r\n", 0), Some((0, 3)));
    assert_eq!(find_block_end(b"abc\r\n", 0), None);
    assert_eq!(find_block_end(b"abc\r\n.\r", 0), None);
    assert_eq!(find_block_end(b"200 ok\r\nabc\r\n.\r\n", 8), Some((5, 8)));

    // Only the full buffer completes the block, however it is fed.
    let full = b"body line\r\n.dot line\r\n.\r\n";
    let hits: Vec<usize> = (0..=full.len())
        .filter(|&fed| find_block_end(&full[..fed], 0).is_some())
        .collect();
    assert_eq!(hits, vec![full.len()]);

    let article = b"A: 1\r\nB: 2\r\n\r\nbody";
    let (head_len, body_off) = split_head_body(article).unwrap();
    assert_eq!(&article[..head_len], b"A: 1\r\nB: 2\r\n");
    assert_eq!(&article[body_off..], b"body");
    assert!(split_head_body(b"A: 1\r\n\r").is_none());

    let head = b"From: a@b (Nick)\r\nSubject: hello\r\n world\r\nMessage-ID: <1.2@x>\r\n";
    let mut pos = 0usize;
    let h1 = next_header(head, &mut pos).unwrap().unwrap();
    assert_eq!(h1.name, b"From");
    assert_eq!(h1.value, b"a@b (Nick)");
    let h2 = next_header(head, &mut pos).unwrap().unwrap();
    assert_eq!(h2.name, b"Subject");
    assert_eq!(unfold(h2.value), b"hello world");
    let h3 = next_header(head, &mut pos).unwrap().unwrap();
    assert_eq!(h3.name, b"Message-ID");
    assert_eq!(h3.value, b"<1.2@x>");
    assert!(next_header(head, &mut pos).unwrap().is_none());

    assert_eq!(header_get(head, "message-id").unwrap().unwrap(), b"<1.2@x>");
    assert_eq!(
        header_get(head, "SUBJECT").unwrap().unwrap(),
        b"hello world"
    );
    assert!(header_get(head, "Control").unwrap().is_none());

    let mut pos = 0;
    assert!(next_header(b"NoColon\r\n", &mut pos).is_err());
    let mut pos = 0;
    assert!(next_header(b"\r\n", &mut pos).unwrap().is_none());
}

#[test]
fn decode_headers_and_charsets() {
    assert_eq!(
        decode_header(b"=?UTF-8?B?5L2g5aW9?=", 256).unwrap(),
        "你好".as_bytes()
    );
    assert_eq!(
        decode_header(b"=?gb2312?Q?=C4=E3=BA=C3?=", 256).unwrap(),
        "你好".as_bytes()
    );
    assert_eq!(decode_header(b"=?UTF-8?Q?a_b?=", 256).unwrap(), b"a b");
    assert_eq!(
        decode_header(b"a =?UTF-8?B?5L2g?= =?UTF-8?B?5aW9?= b", 256).unwrap(),
        "a 你好 b".as_bytes()
    );
    assert_eq!(
        decode_header(b"=?nope?Q?abc?=", 256).unwrap(),
        b"=?nope?Q?abc?="
    );
    assert_eq!(decode_header(b"plain text", 256).unwrap(), b"plain text");

    assert_eq!(
        to_utf8(&[0xC4, 0xE3, 0xBA, 0xC3], "gb2312").unwrap(),
        "你好".as_bytes()
    );
    assert_eq!(to_utf8(b"abc", "utf-8").unwrap(), b"abc");
    assert!(to_utf8(b"abc", "x-unknown-9").is_err());

    assert_eq!(
        content_charset(b"text/plain; charset=\"gb2312\""),
        Some("gb2312".to_string())
    );
    assert_eq!(
        content_charset(b"text/plain;charset=big5"),
        Some("big5".to_string())
    );
    assert_eq!(content_charset(b"text/plain"), None);
}

#[test]
fn dates_and_base64() {
    assert_eq!(
        parse_date("Mon, 01 Jan 2024 00:00:00 +0000"),
        Some(1704067200)
    );
    assert_eq!(
        parse_date("Mon, 01 Jan 2024 08:00:00 +0800"),
        Some(1704067200)
    );
    assert_eq!(parse_date("01 Jan 2024 00:00:00 GMT"), Some(1704067200));
    assert_eq!(parse_date("not a date"), None);

    assert_eq!(base64_encode(b"hello", 64).unwrap(), b"aGVsbG8=");
    assert_eq!(base64_encode(b"a", 64).unwrap(), b"YQ==");
    assert_eq!(base64_encode(b"", 64).unwrap(), b"");
    assert_eq!(base64_decode(b"aGVsbG8=", 64).unwrap(), b"hello");
    assert_eq!(base64_decode(b"aGVs bG8=\r\n", 64).unwrap(), b"hello");
    let raw = [0x00u8, 0xFF, 0x10, 0x20, 0x30];
    let enc = base64_encode(&raw, 64).unwrap();
    assert_eq!(base64_decode(&enc, 64).unwrap(), raw);
    assert!(base64_decode(b"a$", 64).is_none());
    assert!(base64_decode(b"A", 64).is_none());
    assert!(base64_decode(b"aGVsbG8=", 3).is_none());
    assert!(base64_encode(b"hello", 8).is_none());
}

#[test]
fn the_bridge_config_defaults_and_validation() {
    let cfg = crate::config::Config::default();
    let b = BridgeConfig::from_config(&cfg);
    // `INND_port` defaults to 7777, so the passive listener is on until configured off; with no
    // upstream (`news_server` empty) the active side has nothing to talk to.
    assert!(!b.disabled(), "the passive listener is on by default");
    assert!(b.news_server.is_empty());
    let (cfg_off, _) = crate::config::parse("innd_port 0\nnews_server \n");
    assert!(
        BridgeConfig::from_config(&cfg_off).disabled(),
        "innd_port 0 and no news_server leave nothing to do"
    );
    assert_eq!(b.news_port, 119);
    assert_eq!(b.innd_port, 7777);
    assert_eq!(b.innd_uid, 2333);
    assert_eq!(b.innd_interval, 60);
    assert_eq!(b.timeout, 8);
    assert_eq!(b.peer_idle, 60);
    assert_eq!(b.max_article, 65536);

    let (cfg, warns) = crate::config::parse(
        "news_server news.example.com\nnews_port 1119\ninnd_port 7778\ninnd_uid 100\n\
         innd_interval 30\ninnd_out_mode ihave\ninnd_timeout 12\ninnd_peer_idle 45\ninnd_max_article 4096\n",
    );
    let b = BridgeConfig::from_config(&cfg);
    assert!(warns.0.is_empty(), "{warns:?}");
    assert!(!b.disabled());
    assert_eq!(b.news_server, "news.example.com");
    assert_eq!(b.news_port, 1119);
    assert_eq!(b.innd_port, 7778);
    assert_eq!(b.innd_uid, 100);
    assert_eq!(b.innd_interval, 30);
    assert!(b.out_ihave);
    assert_eq!(b.timeout, 12);
    assert_eq!(b.peer_idle, 45);
    assert_eq!(b.max_article, 4096);

    let (cfg, warns) = crate::config::parse(
        "news_port 0\ninnd_port 70000\ninnd_uid 0\ninnd_interval 1\ninnd_out_mode bogus\n\
         innd_timeout 0\ninnd_peer_idle 1\ninnd_max_article 10\n",
    );
    let b = BridgeConfig::from_config(&cfg);
    assert_eq!(warns.0.len(), 8, "{warns:?}");
    assert_eq!(b.news_port, 119);
    assert_eq!(b.innd_port, 7777);
    assert_eq!(b.innd_uid, 2333);
    assert_eq!(b.innd_interval, 60);
    assert!(!b.out_ihave);
    assert_eq!(b.timeout, 8);
    assert_eq!(b.peer_idle, 60);
    assert_eq!(b.max_article, 65536);
}
