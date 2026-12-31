/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

fn session() -> (Terminal, Pipe) {
    let (client, server) = Pipe::new();
    (Terminal::new(ByteIo::Pipe(server)), client)
}

#[tokio::test]
async fn reads_keys_until_disconnect() {
    let (mut term, client) = session();
    client.push(b"AB\r\n");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'A' as u32);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'B' as u32);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::CR);
    drop(client);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_NULL);
    assert!(term.is_closed());
}

#[tokio::test]
async fn timeout_when_nothing_arrives() {
    let (mut term, client) = session();
    assert_eq!(term.read_key(Duration::from_millis(20)).await, KEY_TIMEOUT);
    client.push(b"x");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'x' as u32);
}

#[tokio::test]
async fn pending_output_is_flushed_before_reading() {
    let (mut term, mut client) = session();
    term.print("菜单");
    client.push(b"\r");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::CR);
    let mut buf = vec![0u8; 64];
    assert_eq!(client.read(&mut buf).await.unwrap(), 6);
    assert_eq!(&buf[..6], "菜单".as_bytes());
}

/// `igetch` used to decode only the bytes its own read happened to return, so an arrow split
/// across reads came back as a bare escape and took the key typed behind it with it. The
/// incomplete sequence is now kept for the next read (`io.c:1922-1935`).
#[tokio::test]
async fn arrow_key_split_across_packets_is_rejoined() {
    let (mut term, client) = session();
    client.push(b"\x1b[");
    // Half a sequence is no key yet: `igetch` keeps it and answers `KEY_TIMEOUT`.
    assert_eq!(term.read_key(Duration::from_secs(1)).await, KEY_TIMEOUT);

    // A menu loops through the timeout, so the lagging tail still ends the call with the key.
    let (key, ()) = tokio::join!(term.read_key_wait(1), async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        client.push(b"Ax");
    });
    assert_eq!(key, key::KEY_UP, "the split arrow is one key");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        b'x' as u32,
        "the text typed behind it is not swallowed with it"
    );

    // The reported case: a `Del` whose tail lagged, with the `Enter` typed after it.
    client.push(b"\x1b[3");
    assert_eq!(term.read_key(Duration::from_secs(1)).await, KEY_TIMEOUT);
    client.push(b"~\r");
    assert_eq!(term.read_key(Duration::from_secs(1)).await, key::KEY_DEL);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::CR);
}

/// An escape that ends the read is the Escape key itself, answered at once: C only keeps a
/// sequence whose second byte has arrived (`io.c:1912-1916`).
#[tokio::test]
async fn a_lone_escape_is_the_escape_key() {
    let (mut term, client) = session();
    client.push(b"\x1b");
    let started = tokio::time::Instant::now();
    assert_eq!(term.read_key(Duration::from_secs(1)).await, key::KEY_ESC);
    assert!(
        started.elapsed() < Duration::from_millis(250),
        "the escape is not held back for a tail"
    );
}

/// A sequence that matches no known key is dead at the byte that cannot be part of one, and
/// since 1.10.0 the rest of the report goes with it instead of coming back as keystrokes: the
/// drop runs until a final byte closes it (`key_seq_viable` at `io.c:1026-1053`, the discard at
/// `1715-1733`), and only the bytes behind the closed report are keys again.
#[tokio::test]
async fn a_dead_sequence_is_dropped_and_reading_resumes_behind_it() {
    let (mut term, client) = session();
    client.push(b"\x1b[?25l");
    assert_eq!(
        term.read_key(Duration::from_millis(400)).await,
        KEY_RETRY,
        "the cursor-mode report is dropped whole, `2`, `5` and `l` included"
    );
    client.push(b"y");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'y' as u32);
}

/// C's `test_igetch_keys`: the keys a single read delivers, and the escaped byte that travels
/// with an `ESC` in `KEY_ESC_arg` (`io.c:77-79`, `1298-1311`, `1741-1745`).
#[tokio::test]
async fn a_single_read_delivers_its_keys_and_their_escape_argument() {
    let (mut term, client) = session();

    client.push(b"A");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'A' as u32);

    client.push(b"\x1b[A");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::KEY_UP);

    client.push(b"\x1b[2~");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::KEY_INS);

    // `ESC ESC` is Escape, and the escaped Escape is the argument the editor's insert-escape
    // gesture looks for.
    term.set_esc_arg(0);
    client.push(b"\x1b\x1b");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::KEY_ESC);
    assert_eq!(term.esc_arg(), key::KEY_ESC, "ESC ESC carries its own byte");

    // A lone Escape ends the read with nothing behind it, so the argument is empty.
    term.set_esc_arg(key::KEY_ESC);
    client.push(b"\x1b");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::KEY_ESC);
    assert_eq!(term.esc_arg(), 0, "a lone ESC has no escaped key");
}

/// C's `test_igetch_split_sequence` beyond the arrow already covered above: a parameter list
/// and a `0xff` control pair both wait for their continuation. On the pipe the lead byte arrives
/// on its own, which is what the telnet filter leaves behind for an `IAC IAC` pair.
#[tokio::test]
async fn a_control_pair_split_across_reads_completes_as_one_key() {
    let (mut term, client) = session();
    client.push(b"\x1b[1;");
    assert_eq!(term.read_key(Duration::from_secs(1)).await, KEY_TIMEOUT);
    client.push(b"5A");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        key::KEY_CTRL_UP
    );

    client.push(b"\xff");
    assert_eq!(
        term.read_key(Duration::from_secs(1)).await,
        KEY_TIMEOUT,
        "the lead byte alone is not a key"
    );
    client.push(b"x");
    assert_eq!(
        term.read_key(Duration::from_secs(1)).await,
        KEY_TIMEOUT,
        "one byte of the wide code is still not a key"
    );
    client.push(b"y");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        0x7879,
        "the pair completes as `x` `y`"
    );
}

/// C's `test_igetch_unknown_sequence`: an SGR or X10 mouse report yields one no-key answer and
/// its payload is never replayed, while a bracketed paste keeps the text it wraps.
#[tokio::test]
async fn a_mouse_report_never_returns_as_keys() {
    let (mut term, client) = session();
    client.push(b"\x1b[<0;10;5M");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RETRY);
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        KEY_TIMEOUT,
        "the SGR payload is not replayed on the next read"
    );

    client.push(b"\x1b[M\x28\x35\x41");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RETRY);
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        KEY_TIMEOUT,
        "the three X10 payload bytes are not replayed either"
    );
}

#[tokio::test]
async fn bracketed_paste_keeps_its_text_and_drops_its_markers() {
    let (mut term, client) = session();
    client.push(b"\x1b[200~abc\x1b[201~");
    for want in b"abc" {
        assert_eq!(term.read_key(Duration::from_millis(50)).await, *want as u32);
    }
    let tail = term.read_key(Duration::from_millis(50)).await;
    assert!(
        matches!(tail, KEY_RETRY | KEY_TIMEOUT | KEY_NULL),
        "the paste-end marker yields no key, saw {tail:#x}"
    );
}

/// C's `test_igetch_sequence_expiry`: the held sequence has C's own 100 ms window, so a key
/// typed after it is a key and not the completion of the escape. `reset_input` gives the held
/// bytes up too (`io.c:2006-2033`).
#[tokio::test]
async fn a_sequence_held_past_the_window_is_given_up() {
    let (mut term, client) = session();
    client.push(b"\x1b[");
    assert_eq!(term.read_key(Duration::from_secs(1)).await, KEY_TIMEOUT);

    tokio::time::sleep(Duration::from_millis(300)).await;
    client.push(b"A");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        b'A' as u32,
        "a late `A` is not merged into `ESC [`"
    );

    client.push(b"\x1b[");
    assert_eq!(term.read_key(Duration::from_secs(1)).await, KEY_TIMEOUT);
    term.reset_input().await;
    client.push(b"B");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        b'B' as u32,
        "reset_input drops the held sequence with the rest"
    );
}

/// C's `test_igetch_eof`: a held sequence must not hide a disconnect.
#[tokio::test]
async fn a_disconnect_wins_over_a_held_sequence() {
    let (mut term, client) = session();
    client.push(b"\x1b[");
    assert_eq!(term.read_key(Duration::from_secs(1)).await, KEY_TIMEOUT);

    drop(client);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_NULL);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_NULL);
}

/// C's `test_igetch_split_unknown`: the discard of an unknown sequence survives the split, so a
/// mouse report fragmented across reads still leaks nothing — and once its window has passed it
/// cannot swallow the next key either.
#[tokio::test]
async fn a_discard_continues_across_reads() {
    let (mut term, client) = session();

    // X10 report split after its marker.
    client.push(b"\x1b[M");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RETRY);
    client.push(b"\x28\x35\x41");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        KEY_RETRY,
        "the payload split from its marker is dropped by the carried discard"
    );
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_TIMEOUT);

    // SGR report split before its final `M`.
    client.push(b"\x1b[<0;10;5");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RETRY);
    client.push(b"M");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RETRY);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_TIMEOUT);

    // A truncated report must not eat a key typed after its window.
    client.push(b"\x1b[M");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RETRY);
    tokio::time::sleep(Duration::from_millis(300)).await;
    client.push(b"z");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        b'z' as u32,
        "the expired discard is not still dropping bytes"
    );
}

#[tokio::test]
async fn gbk_output_is_transcoded() {
    let (mut term, mut client) = session();
    term.set_charset(Charset::Gbk);
    term.print("中文");
    term.flush().await.unwrap();
    let mut buf = vec![0u8; 64];
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], [0xd6, 0xd0, 0xce, 0xc4]);
    assert_eq!(
        GBK.decode_without_bom_handling(&buf[..n]).0.as_ref(),
        "中文"
    );
}

#[tokio::test]
async fn gbk_input_rejoins_a_split_character() {
    let (mut term, client) = session();
    term.set_charset(Charset::Gbk);
    let gbk: Vec<u8> = GBK.encode("中").0.into_owned();
    client.push(&gbk[..1]);
    // Half a character is consumed but yields no key, which `igetch` reports as 0.
    assert_eq!(term.read_key(Duration::from_millis(20)).await, KEY_RETRY);
    client.push(&gbk[1..]);
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        "中".as_bytes()[0] as u32
    );
    // The lead byte is what the line editor reassembles the rest from.
    assert_eq!(term.input, &"中".as_bytes()[1..]);
}

#[test]
fn incomplete_utf8_is_detected() {
    assert_eq!(incomplete_utf8_len(b"abc"), 0);
    assert_eq!(incomplete_utf8_len("中".as_bytes()), 0);
    assert_eq!(incomplete_utf8_len(&["中".as_bytes()[0]],), 1);
    let two = vec!["中".as_bytes()[0], 'a' as u8];
    assert_eq!(incomplete_utf8_len(&two), 0);
    let partial = vec!["文".as_bytes()[0], "文".as_bytes()[1]];
    assert_eq!(incomplete_utf8_len(&partial), 2);
}

#[test]
fn fields_are_padded_to_cell_width() {
    assert_eq!(pad_field("ab", 5, true), "ab   ");
    assert_eq!(pad_field("中文", 5, true), "中文 ");
    // A wide character is never split to fill the last cell.
    assert_eq!(pad_field("中文", 3, true), "中 ");
}

#[tokio::test]
async fn reset_input_drains_pending_keys() {
    let (mut term, client) = session();
    client.push(b"abc");
    term.reset_input().await;
    assert_eq!(term.read_key(Duration::from_millis(20)).await, KEY_TIMEOUT);
}

/// The daemon's `kill(0, SIGTERM)` reached a C child in the middle of its `select()`, and
/// the `!SYS_server_exit` loop condition at `io.c:1145` answered that wait at once. Without the same cut-short, a session parked at
/// "press any key" for its idle limit never reaches the exit test its caller is in, and the
/// drain ends up reporting it as a straggler instead of closing it.
#[tokio::test]
async fn a_long_wait_ends_when_the_daemon_exits() {
    let (mut term, _client) = session();
    let exit = ExitWatch::default();
    term.set_exit_watch(exit.clone());

    let parked = tokio::spawn(async move { term.read_key_wait(600).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    exit.exit();

    let answered = tokio::time::timeout(Duration::from_secs(1), parked).await;
    assert!(answered.is_ok(), "the wait must not outlive the notify");
    assert_eq!(
        answered.unwrap().unwrap(),
        KEY_TIMEOUT,
        "the flag answers the wait as its own timeout, the way `igetch` did"
    );
}

/// A key typed at the moment the daemon exits is still the key: the read branch is polled
/// first, so the shutdown cannot eat the byte the client sent.
#[tokio::test]
async fn a_key_landing_with_the_exit_is_still_the_key() {
    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let exit = ExitWatch::default();
    exit.exit();
    term.set_exit_watch(exit);

    client.push(b"A");
    assert_eq!(term.read_key(Duration::from_secs(1)).await, b'A' as u32);
    assert_eq!(term.read_key(Duration::from_secs(1)).await, KEY_TIMEOUT);
}

/// `io_buf_conv` (`io.c:2010-2088`) hands a `0xff` and the byte after it to `igetch`
/// without converting them, so the `IAC` triple with which a telnet client answers the
/// session's negotiation is one unreadable key in either charset - and not, under GBK,
/// replacement characters whose bytes the line editor completes with real keystrokes.
#[tokio::test]
async fn a_control_escape_is_not_converted_as_text() {
    for charset in [Charset::Utf8, Charset::Gbk] {
        let (mut term, client) = session();
        term.set_charset(charset);
        client.push(&[0xff, 0xfb, 0x01, b'a', b'b']);
        let first = term.read_key(Duration::from_millis(200)).await;
        assert!(
            first > 255,
            "{charset:?}: {first:#x} is a wide code, not text"
        );
        assert_eq!(
            term.read_key(Duration::from_millis(200)).await,
            b'a' as u32,
            "{charset:?}"
        );
        assert_eq!(
            term.read_key(Duration::from_millis(200)).await,
            b'b' as u32,
            "{charset:?}"
        );
    }
}

/// C keeps an unconsumed byte in `stdin_buf` for the next read (`io.c:2094-2104`), so a
/// control escape split across packets is still one escape and not a lone `KEY_CONTROL`
/// followed by an option byte read as text.
#[tokio::test]
async fn a_control_escape_split_across_packets_is_kept_whole() {
    let (mut term, client) = session();
    term.set_charset(Charset::Gbk);
    client.push(&[0xff]);
    // Half an escape is not a key: `igetch` has the byte and returns 0 to be asked again.
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RETRY);

    client.push(&[0xfb, 0x01, b'a']);
    let first = term.read_key(Duration::from_secs(1)).await;
    assert!(first > 255, "the triple is a wide code again: {first:#x}");
    assert_eq!(term.read_key(Duration::from_millis(200)).await, b'a' as u32);
}

/// In UTF-8 nothing holds the `0xff` lead back at the transcoder, so the key reader keeps it
/// itself (`in_control`, `io.c:1413-1433`) until the bytes behind it arrive.
#[tokio::test]
async fn a_control_lead_split_in_utf8_is_kept_for_the_next_read() {
    let (mut term, client) = session();
    client.push(&[0xff]);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_TIMEOUT);
    client.push(&[0xfb, 0x01, b'a']);
    let first = term.read_key(Duration::from_secs(1)).await;
    assert!(first > 255, "the triple is a wide code again: {first:#x}");
    assert_eq!(term.read_key(Duration::from_millis(200)).await, b'a' as u32);
}

/// `io_conv_init` opens the input descriptor with `//IGNORE` (io.c:1785) and
/// `io_buf_conv` then skips what iconv reports as a malformed sequence (io.c:1726-1751).
/// Dropping it is what leaves the keys typed after it intact: a replacement character
/// would be three bytes and the line editor would treat them as a truncated character.
#[tokio::test]
async fn unconvertible_input_bytes_are_dropped() {
    let (mut term, client) = session();
    term.set_charset(Charset::Gbk);
    client.push(&[0xa1, b'!']);
    assert_eq!(term.read_key(Duration::from_millis(200)).await, b'!' as u32);
    assert!(
        term.input.is_empty(),
        "the malformed byte leaves nothing behind: {:x?}",
        term.input
    );
}

/// `tests/test_io.c` #7: a reported size stays pending until a reader takes it, the client's
/// own (unclamped) size is remembered for the relay, and a report that returns to the size in
/// effect cancels the pending change instead of queueing a no-op.
#[test]
fn screen_size_is_applied_only_when_taken() {
    let size = ScreenSize::new();
    assert_eq!((size.rows(), size.cols()), (SCREEN_ROWS, SCREEN_COLS));
    assert!(!size.take(), "nothing is pending at the start");

    assert!(size.set(40, 100), "a 100x40 window reports a change");
    assert_eq!(
        size.rows(),
        SCREEN_ROWS,
        "the height is not applied before the take"
    );
    assert_eq!(
        size.cols(),
        SCREEN_COLS,
        "the width is not applied before the take"
    );
    assert!(size.take(), "taking the change raises one resize event");
    assert_eq!(size.rows(), 40);
    assert_eq!(size.cols(), 100);
    assert!(!size.too_small(), "a 100x40 window is usable");
    assert!(!size.take(), "the resize event is consumed once");

    assert!(size.set(10, 60), "a short window reports the change");
    assert_eq!(
        size.rows(),
        40,
        "a short window does not change the grid before the take"
    );
    assert!(size.take());
    assert_eq!(
        size.rows(),
        SCREEN_ROWS_MIN,
        "a short window is clamped to the minimum height"
    );
    assert_eq!(
        size.cols(),
        SCREEN_COLS_MIN,
        "a narrow window is clamped to the minimum width"
    );
    assert!(
        size.too_small(),
        "the client size below the minimum is remembered"
    );
    assert_eq!(
        size.client_size(),
        (10, 60),
        "the relay sees the unclamped size"
    );

    assert!(size.set(300, 300));
    assert!(size.take());
    assert_eq!(
        size.rows(),
        SCREEN_ROWS_MAX,
        "an oversized height is clamped"
    );
    assert_eq!(
        size.cols(),
        SCREEN_COLS_MAX,
        "an oversized width is clamped"
    );
    assert!(!size.too_small(), "a large window is usable");

    assert!(!size.set(0, 0), "an unreported zero size is ignored");
    assert_eq!(
        (size.rows(), size.cols()),
        (SCREEN_ROWS_MAX, SCREEN_COLS_MAX)
    );

    assert!(
        size.set(SCREEN_ROWS as u32, SCREEN_COLS as u32),
        "a new size is recorded"
    );
    assert!(
        !size.set(SCREEN_ROWS_MAX as u32, SCREEN_COLS_MAX as u32),
        "returning to the size in effect reports no change"
    );
    assert!(!size.take(), "a cancelled change raises no event");
    assert_eq!(
        size.rows(),
        SCREEN_ROWS_MAX,
        "a cancelled change leaves the grid alone"
    );
}

/// `tests/test_io.c` #8: the telnet command stream is stripped before the charset converter
/// sees it, and an SB NAWS report becomes a pending size.
#[test]
fn telnet_filter_strips_commands_and_reports_naws() {
    let size = ScreenSize::new();
    let mut filter = TelnetFilter::default();
    let client_term = ClientTerm::new();

    let mut buf = *b"ab";
    assert_eq!(
        filter.filter(&mut buf, &size, &client_term),
        2,
        "plain bytes pass through"
    );
    assert_eq!(&buf[..2], b"ab", "plain bytes are unchanged");

    let mut buf = [0xff, 0xff, b'x'];
    assert_eq!(
        filter.filter(&mut buf, &size, &client_term),
        2,
        "IAC IAC collapses to one literal 0xff"
    );
    assert_eq!(
        &buf[..2],
        [0xff, b'x'],
        "the literal is kept and the next byte follows it"
    );

    let mut buf = [0xff, 0xfb, 0x1f, b'k'];
    assert_eq!(
        filter.filter(&mut buf, &size, &client_term),
        1,
        "a WILL NAWS command is stripped"
    );
    assert_eq!(buf[0], b'k', "the byte after the stripped command is kept");

    let mut buf = [0xff];
    assert_eq!(
        filter.filter(&mut buf, &size, &client_term),
        0,
        "a lone IAC yields no data"
    );
    let mut buf = [0xfd, 0x01, b'z'];
    assert_eq!(
        filter.filter(&mut buf, &size, &client_term),
        1,
        "a command split across chunks is stripped"
    );
    assert_eq!(buf[0], b'z', "data after a split command is kept");

    // SB NAWS 120 columns x 40 rows.
    let mut report = [0xff, 0xfa, 0x1f, 0x00, 0x78, 0x00, 0x28, 0xff, 0xf0];
    assert_eq!(
        filter.filter(&mut report, &size, &client_term),
        0,
        "an SB NAWS report yields no keystrokes"
    );
    assert_eq!(
        size.cols(),
        SCREEN_COLS,
        "SB NAWS does not apply the width before the take"
    );
    assert!(size.take(), "SB NAWS raises a resize event");
    assert_eq!(size.cols(), 120, "taking the SB NAWS applies the width");
    assert_eq!(size.rows(), 40, "taking the SB NAWS applies the height");

    // A doubled 0xff inside SB NAWS and a report split across chunks: width 255, height 24.
    let mut head = [0xff, 0xfa, 0x1f, 0x00, 0xff, 0xff, 0x00, 0x18];
    let mut tail = [0xff, 0xf0, b'q'];
    assert_eq!(
        filter.filter(&mut head, &size, &client_term),
        0,
        "the head of a split report yields no data"
    );
    assert_eq!(
        filter.filter(&mut tail, &size, &client_term),
        1,
        "the tail of a split report is not data"
    );
    assert_eq!(tail[0], b'q', "data after a split report is kept");
    assert!(size.take(), "the split SB NAWS raises a resize event");
    assert_eq!(
        size.cols(),
        SCREEN_COLS_MAX,
        "width 255 is decoded before the clamp"
    );
    assert_eq!(size.rows(), 24, "the height of the split report is decoded");

    // SB TERMINAL-TYPE (option 24) is not NAWS: discarded, no resize.
    let mut report = [0xff, 0xfa, 0x18, 0x01, b'x', 0xff, 0xf0, b'r'];
    assert_eq!(
        filter.filter(&mut report, &size, &client_term),
        1,
        "a non-NAWS subnegotiation is discarded"
    );
    assert_eq!(
        report[0], b'r',
        "data after a non-NAWS subnegotiation is kept"
    );
    assert!(!size.take(), "a non-NAWS subnegotiation raises no resize");
}

/// `io_client_term_set` (`io.c:304-328`) behind the TERMINAL-TYPE subnegotiation
/// (`io.c:259-265`, `c5d149e`): the `IS` answer is the only thing the transport keeps of the
/// client's own name, it never reaches the keystroke stream, and it is no resize.
#[test]
fn telnet_filter_records_the_announced_terminal_type() {
    let size = ScreenSize::new();
    let mut filter = TelnetFilter::default();
    let client_term = ClientTerm::new();

    // SB TERMINAL-TYPE IS "xterm", then a keystroke.
    let mut report = [
        0xff, 0xfa, 0x18, 0x00, b'x', b't', b'e', b'r', b'm', 0xff, 0xf0, b'k',
    ];
    assert_eq!(
        filter.filter(&mut report, &size, &client_term),
        1,
        "the IS subnegotiation yields no keystrokes"
    );
    assert_eq!(report[0], b'k', "the keystroke after it is kept");
    assert_eq!(
        client_term.get(),
        b"xterm",
        "the IS answer records the name the client announced"
    );
    assert!(
        !size.take(),
        "a terminal-type answer is not a geometry change"
    );

    // SEND (0x01) asks the server to answer; it announces nothing.
    let mut ask = [0xff, 0xfa, 0x18, 0x01, 0xff, 0xf0];
    assert_eq!(
        filter.filter(&mut ask, &size, &client_term),
        0,
        "the SEND request yields no keystrokes"
    );
    assert_eq!(
        client_term.get(),
        b"xterm",
        "a SEND does not overwrite the announced name"
    );

    // An IS with no name at all is nothing to record (`io.c:353`).
    let mut empty = [0xff, 0xfa, 0x18, 0x00, 0xff, 0xf0, b'z'];
    assert_eq!(filter.filter(&mut empty, &size, &client_term), 1);
    assert_eq!(
        client_term.get(),
        b"xterm",
        "an empty IS leaves the last announced name standing"
    );

    // A split report is recorded when its tail arrives, like the NAWS report above.
    let mut head = [0xff, 0xfa, 0x18, 0x00, b'v', b't', b'1', 0x00];
    let mut tail = [0xff, 0xf0];
    assert_eq!(filter.filter(&mut head, &size, &client_term), 0);
    assert_eq!(client_term.get(), b"xterm", "half a name is no name");
    assert_eq!(filter.filter(&mut tail, &size, &client_term), 0);
    assert_eq!(client_term.get(), b"vt1");
}

/// A name longer than the record is cut to the bytes it can hold, the way `strncpy` into
/// `io_client_term[TERMINAL_NAME_MAX]` does.
#[test]
fn client_term_holds_the_name_the_record_fits() {
    let term = ClientTerm::new();
    let long = vec![b'q'; ClientTerm::NAME_MAX + 8];
    term.set(&long);
    assert_eq!(
        term.get().len(),
        ClientTerm::NAME_MAX,
        "the announced name is cut to the record"
    );
    term.set(b"");
    assert_eq!(
        term.get().len(),
        ClientTerm::NAME_MAX,
        "an empty name is skipped"
    );
}

/// The key reader reports a taken size before it decodes anything, and a change that arrives
/// during a read reaches the caller even when the read itself came back empty.
#[test]
fn a_rearmed_resize_is_replayed_even_after_it_was_applied() {
    let size = ScreenSize::new();
    assert!(size.set(30, 100), "the first report is queued");
    assert!(size.take(), "and applied");
    assert!(!size.take(), "a normal resize is consumed once");

    size.rearm();
    assert!(
        size.take(),
        "a resize seen during an input flush is replayed once"
    );
    assert!(!size.take(), "and only once");
}

#[tokio::test]
async fn read_key_reports_resizes() {
    let (client, server) = Pipe::new();
    let size = ScreenSize::new();
    let mut term = Terminal::with_size(ByteIo::Pipe(server), size.clone());

    size.set(40, 100);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, KEY_RESIZE);
    assert_eq!(
        term.rows(),
        40,
        "the take applied the size before the reader saw it"
    );
    assert_eq!(term.cols(), 100);

    let watcher = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(30)).await;
        size.set(50, 120);
    });
    assert_eq!(
        term.read_key(Duration::from_millis(200)).await,
        KEY_RESIZE,
        "a size recorded during an empty read still ends the read with KEY_RESIZE"
    );
    watcher.await.unwrap();
    assert_eq!((term.rows(), term.cols()), (50, 120));

    client.push(b"x");
    assert_eq!(term.read_key(Duration::from_millis(100)).await, b'x' as u32);
}

/// `io_telnet_negotiate` (`io.c:577-621`) pinned on both transports, as C test #20 does: the SSH
/// arm emits nothing at all, and the telnet arm emits the option byte for byte — not the
/// `IAC IAC` an escaped data write would turn `0xff` into.
#[tokio::test]
async fn negotiation_bytes_reach_only_the_telnet_transport() {
    const OPTION: [u8; 6] = [0xff, 0xfb, 0x01, 0xff, 0xfb, 0x03];

    let (mut term, mut client) = session();
    assert!(
        term.telnet_negotiate(&OPTION).await.is_ok(),
        "the transport that skips the negotiation returns like C's 0"
    );
    assert!(
        term.telnet_negotiate(&[]).await.is_err(),
        "an empty option is C's -1"
    );
    assert!(
        client.take_available().is_empty(),
        "an SSH channel must never see protocol bytes"
    );

    let (mut term, mut peer) = telnet_pair().await;
    term.telnet_negotiate(&OPTION).await.expect("telnet write");
    let mut got = [0u8; OPTION.len()];
    tokio::time::timeout(Duration::from_secs(2), peer.read_exact(&mut got))
        .await
        .expect("the option reaches the client")
        .expect("read the option");
    assert_eq!(got, OPTION, "the option goes out unchanged");
}

/// `stdin_cr_pending` (`io.c:337-338`, `3087cd4`), C's test #21: the CR of a CRLF pair can end
/// one converted buffer and its LF open the next. A lookahead confined to its own buffer turns
/// the pair into two line breaks and inserts a blank line into whatever was typed or pasted.
#[tokio::test]
async fn a_crlf_pair_cut_across_reads_is_one_break() {
    let (mut term, client) = session();
    client.push(b"a\r\nb");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'a' as u32);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::CR);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'b' as u32);

    client.push(b"c\r");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'c' as u32);
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        key::CR,
        "the CR that ends a read is returned at once"
    );
    client.push(b"\nd");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        b'd' as u32,
        "the LF that opens the next read completes the pair instead of making a second break"
    );

    // CR CR LF is two breaks, and the pair belongs to the second CR.
    client.push(b"\r\r\n");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::CR);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::CR);

    client.push(b"\n");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        key::CR,
        "a lone LF is converted to a break"
    );

    // A byte that is not LF ends the pairing, so the LF behind it is a break again.
    client.push(b"e\r");
    assert_eq!(term.read_key(Duration::from_millis(50)).await, b'e' as u32);
    assert_eq!(term.read_key(Duration::from_millis(50)).await, key::CR);
    client.push(b"h\n");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        b'h' as u32,
        "a character opening the next read is not swallowed"
    );
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        key::CR,
        "the LF behind a non-LF byte is a break of its own"
    );
}

/// The pair must not survive the flush between screens: the drain consumes the CR as the last
/// byte of a buffer, so only the reset behind the drain can end it (`io.c:2026-2027`).
#[tokio::test]
async fn a_flush_ends_a_half_crlf_pair() {
    let (mut term, client) = session();
    client.push(b"g\r");
    term.reset_input().await;
    client.push(b"\ni");
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        key::CR,
        "a flush ends a pair left pending by its drain, so the LF is a break"
    );
    assert_eq!(
        term.read_key(Duration::from_millis(50)).await,
        b'i' as u32,
        "input after the flush continues"
    );
}

#[tokio::test]
async fn gbk_output_maps_the_legacy_middle_dot_and_dash() {
    let (mut term, mut client) = session();
    term.set_charset(Charset::Gbk);
    term.print("A・B");
    term.flush().await.unwrap();
    let mut buf = vec![0u8; 32];
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], &[b'A', 0xa1, 0xa4, b'B']);

    term.print("A\u{2015}B");
    term.flush().await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], &[b'A', 0xa1, 0xaa, b'B']);
}

#[test]
fn legacy_gbk_mapping_preserves_control_pairs_and_incomplete_tails() {
    assert_eq!(
        legacy_gbk_bytes(&[0xff, b'A', 0xe3, 0x83, 0xbb]),
        vec![0xff, b'A', 0xc2, 0xb7]
    );
    // A sequence split at the end of the buffer is left for the next chunk.
    assert_eq!(
        legacy_gbk_bytes(&[0xe6, 0xb5, 0x8b, 0xe3, 0x83]),
        vec![0xe6, 0xb5, 0x8b, 0xe3, 0x83]
    );
    // Without the flag the terminal leaves these characters alone; the helper itself maps
    // every complete occurrence.
    assert_eq!(
        legacy_gbk_bytes("\u{30fb}\u{2015}".as_bytes()),
        "\u{00b7}\u{2014}".as_bytes()
    );
}

#[test]
fn gbk_variable_width_mode_changes_the_middle_dot() {
    let (mut term, _client) = session();
    term.set_fixed_width(false);
    assert_eq!(term.width_mode(), crate::text::WidthMode::Variable);
    assert_eq!(term.width("・".as_bytes(), false), 2);

    term.set_charset(Charset::Gbk);
    assert_eq!(term.width_mode(), crate::text::WidthMode::GbkVariable);
    assert_eq!(term.width("・".as_bytes(), false), 1);

    term.set_fixed_width(true);
    assert_eq!(term.width_mode(), crate::text::WidthMode::Fixed);
    assert_eq!(term.width("・".as_bytes(), false), 2);
}

#[tokio::test]
async fn a_split_legacy_middle_dot_is_mapped_when_its_tail_arrives() {
    let (mut term, mut client) = session();
    term.set_charset(Charset::Gbk);
    // `测` followed by the first two bytes of U+30FB; the complete prefix converts now.
    term.print_bytes(&[0xe6, 0xb5, 0x8b, 0xe3, 0x83]);
    term.flush().await.unwrap();
    let mut buf = vec![0u8; 32];
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], GBK.encode("测").0.as_ref());

    term.print_bytes(&[0xbb]);
    term.flush().await.unwrap();
    let n = client.read(&mut buf).await.unwrap();
    assert_eq!(&buf[..n], &[0xa1, 0xa4]);
}
