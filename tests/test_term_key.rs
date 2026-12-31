/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

/// Decode with a throwaway discard state, the way a single fresh `igetch` read starts.
fn once(bytes: &[u8]) -> Decoded {
    decode(bytes, &mut Discard::default())
}

fn key(bytes: &[u8]) -> u32 {
    match once(bytes) {
        Decoded::Key(k, _) => k,
        other => panic!("not a key: {other:?}"),
    }
}

fn consumed(bytes: &[u8]) -> usize {
    match once(bytes) {
        Decoded::Key(_, n) => n,
        other => panic!("not a key: {other:?}"),
    }
}

/// Feed the buffer through one shared [`Discard`] and return the keys, the way successive
/// `igetch` calls on the same connection share `key_seq_discard` (`io.c:1013-1026`).
fn keys(buf: &[u8]) -> Vec<u32> {
    let mut discard = Discard::default();
    let mut off = 0usize;
    let mut out = Vec::new();
    while off < buf.len() {
        match decode(&buf[off..], &mut discard) {
            Decoded::Key(k, n) | Decoded::Esc(k, n) if n > 0 => {
                out.push(k);
                off += n;
            }
            // Every byte was scanned and none of it was a key, so the slice is spent.
            Decoded::Retry => off = buf.len(),
            other => panic!("decoder stopped on {other:?} at {off}"),
        }
    }
    out
}

#[test]
fn crlf_is_one_cr() {
    assert_eq!(once(b"\r\n"), Decoded::Key(CR, 2));
    assert_eq!(once(b"\r"), Decoded::Key(CR, 1));
    assert_eq!(once(b"\n"), Decoded::Key(CR, 1));
}

#[test]
fn arrows_in_both_encodings() {
    assert_eq!(key(b"\x1b[A"), KEY_UP);
    assert_eq!(key(b"\x1bOB"), KEY_DOWN);
    assert_eq!(key(b"\x1b[C"), KEY_RIGHT);
    assert_eq!(key(b"\x1b[D"), KEY_LEFT);
}

#[test]
fn editing_keys() {
    assert_eq!(key(b"\x1b[1~"), KEY_HOME);
    assert_eq!(key(b"\x1b[2~"), KEY_INS);
    assert_eq!(key(b"\x1b[3~"), KEY_DEL);
    assert_eq!(key(b"\x1b[4~"), KEY_END);
    assert_eq!(key(b"\x1b[5~"), KEY_PGUP);
    assert_eq!(key(b"\x1b[6~"), KEY_PGDN);
    assert_eq!(key(b"\x7f"), BACKSPACE);
}

/// `ESC ESC` is the Escape key, and the escaped `ESC` travels with it in the first slot —
/// C's `KEY_ESC_arg` (`io.c:1444-1451`). `KEY_CSI`, the old stand-in for it, is gone.
#[test]
fn escaped_escape_carries_its_own_byte() {
    assert_eq!(once(b"\x1b\x1b"), Decoded::Esc(KEY_ESC, 2));
    assert_eq!(once(b"\x1b\x1bA"), Decoded::Esc(KEY_ESC, 2));
}

/// An `ESC x` pair that starts no known sequence reports `x` as the escaped key
/// (`io.c:1874-1881`) instead of a bare escape plus a stray character.
#[test]
fn escape_over_a_plain_key_reports_that_key() {
    assert_eq!(once(b"\x1bq"), Decoded::Esc(b'q' as u32, 2));
    assert_eq!(once(b"\x1b["), Decoded::Partial(0)); // `[` can still become a sequence
}

/// `io.c` maps these only in the `<n>~` encodings, so a terminal sending the two-byte
/// forms got a bare escape and the editor inserted a star instead of moving the cursor.
#[test]
fn home_and_end_in_the_two_byte_encodings() {
    assert_eq!(key(b"\x1b[H"), KEY_HOME);
    assert_eq!(key(b"\x1b[F"), KEY_END);
    assert_eq!(key(b"\x1bOH"), KEY_HOME);
    assert_eq!(key(b"\x1bOF"), KEY_END);
    // A cursor-position report is not a key: `H` cannot extend a parameter list, so the bytes
    // through it are dropped rather than held for a continuation.
    assert_eq!(once(b"\x1b[10;20H"), Decoded::Retry);
}

#[test]
fn f_keys_in_both_encodings() {
    assert_eq!(key(b"\x1bOP"), KEY_F1);
    assert_eq!(key(b"\x1bOS"), KEY_F4);
    assert_eq!(key(b"\x1b[11~"), KEY_F1);
    assert_eq!(key(b"\x1b[14~"), KEY_F4);
    assert_eq!(key(b"\x1b[15~"), KEY_F5);
    assert_eq!(key(b"\x1b[17~"), KEY_F6);
    assert_eq!(key(b"\x1b[19~"), KEY_F8);
    assert_eq!(key(b"\x1b[20~"), KEY_F9);
    assert_eq!(key(b"\x1b[23~"), KEY_F11);
    assert_eq!(key(b"\x1b[24~"), KEY_F12);
}

#[test]
fn modified_keys() {
    assert_eq!(key(b"\x1b[1;5A"), KEY_CTRL_UP);
    assert_eq!(key(b"\x1b[1;5D"), KEY_CTRL_LEFT);
    assert_eq!(key(b"\x1b[1;5H"), KEY_CTRL_HOME);
    assert_eq!(key(b"\x1b[1;2P"), KEY_SHIFT_F1);
    assert_eq!(key(b"\x1b[15;5~"), KEY_CTRL_F5);
    assert_eq!(key(b"\x1b[24;2~"), KEY_SHIFT_F12);
    assert_eq!(key(b"\x1b[20;5~"), KEY_CTRL_F9);
}

#[test]
fn wide_control_codes_pass_through() {
    assert_eq!(key(b"\xff\x01\x01"), KEY_UP);
    assert_eq!(key(b"\xff\xfe\xff"), 0xfeff);
}

#[test]
fn plain_bytes_are_returned_verbatim() {
    assert_eq!(key(b"a"), b'a' as u32);
    assert_eq!(key(b" "), KEY_SPACE);
    assert_eq!(key(b"\x01"), 1);
    // A UTF-8 lead byte is only the first byte; callers reassemble the rest.
    let lead = "中".as_bytes()[0];
    assert_eq!(key(&[lead]), lead as u32);
    assert!(is_utf8_lead(lead as u32));
}

#[test]
fn sequences_are_not_confused_with_following_input() {
    assert_eq!(consumed(b"\x1b[AX"), 3);
    assert_eq!(once(b"\x1b[AX"), Decoded::Key(KEY_UP, 3));
    assert_eq!(once(b"ab"), Decoded::Key(b'a' as u32, 1));
}

#[test]
fn truncated_escape_is_partial() {
    // An escape that ends the read on its own is the Escape key, with no escaped byte behind
    // it (`out == 0 && in_esc`, `io.c:1887-1892`).
    assert_eq!(once(b"\x1b"), Decoded::Esc(0, 1));
    // Everything behind it can still become a sequence, so the whole tail is kept.
    assert_eq!(once(b"\x1b["), Decoded::Partial(0));
    assert_eq!(once(b"\x1b[1;"), Decoded::Partial(0));
    assert_eq!(once(b"\x1bO"), Decoded::Partial(0));
    assert_eq!(once(b"\x1b[2"), Decoded::Partial(0));
    // A `0xff` control lead waits for the two bytes of its wide code (`in_control`).
    assert_eq!(once(b"\xff"), Decoded::Partial(0));
    assert_eq!(once(b"\xff\x01"), Decoded::Partial(0));
}

/// The bytes kept for the next read start where the trailing sequence starts, even when the
/// dead bytes in front of it were dropped.
#[test]
fn the_partial_index_points_at_the_kept_sequence() {
    assert_eq!(once(b"\x1b[?\x1b["), Decoded::Partial(3));
}

/// `key_seq_viable` (`io.c:1026-1053`): a body byte outside digits and `;` (or a second byte after
/// `O`, or an eighth body byte) makes the sequence dead, and C drops everything through the byte
/// that closes it rather than replaying the payload as keys.
#[test]
fn a_dead_sequence_ends_at_its_offending_byte() {
    assert_eq!(once(b"\x1b[?"), Decoded::Retry);
    // `q` closes the dead `[?` report (it is a final byte, 0x40-0x7e), so it is not a key.
    assert_eq!(once(b"\x1b[?q"), Decoded::Retry);
    // Eight body bytes are one too many for C's `len < 8`, and `9` cannot close a sequence, so
    // the drop stays open and every digit behind it goes with it.
    assert_eq!(once(b"\x1b[99999999"), Decoded::Retry);
    assert_eq!(key(b"\x1b[1\x1b[A"), KEY_UP);
    // A control lead inside a sequence restarts it, as C's `in_control` branch does.
    assert_eq!(key(b"\x1b[\xff\x01\x01"), 0x0101);
    // A sequence can still grow while every byte is one C would accept.
    assert_eq!(once(b"\x1b[1;5"), Decoded::Partial(0));
}

#[test]
fn unknown_sequence_terminated_by_m_is_discarded() {
    // A final byte closes the drop, so the key behind the report survives.
    assert_eq!(once(b"\x1b[999mQ"), Decoded::Key(b'Q' as u32, 7));
    assert_eq!(once(b"\x1b[999m"), Decoded::Retry);
    // A colour code echoed back by a dumb client ends at its `m` ...
    assert_eq!(once(b"\x1b[1;44m\r"), Decoded::Key(CR, 8));
    // ... but this one is already eight body bytes before the `m`, so C's `len < 8` has
    // ended it a byte early: the drop is open going into the `m`, which closes it as the final
    // byte it is, and the carriage return behind it is read on its own.
    assert_eq!(once(b"\x1b[1;44;33m\r"), Decoded::Key(CR, 11));
}

#[test]
fn unknown_esc_sequence_keeps_scanning_then_is_partial() {
    // `2` and `5` are bytes a sequence may contain, so they are held for a continuation.
    assert_eq!(once(b"\x1b[25"), Decoded::Partial(0));
    // `?` kills the sequence and the whole report goes with it, `25l` included.
    assert_eq!(once(b"\x1b[?25l"), Decoded::Retry);
}

/// The SGR mouse report is a sequence C knows nothing about: one call yields no key and the
/// payload never comes back as keys (`io.c:1886-1904`).
#[test]
fn an_sgr_mouse_report_yields_no_keys() {
    assert_eq!(keys(b"\x1b[<0;10;5M"), Vec::<u32>::new());
    assert_eq!(once(b"\x1b[<0;10;5M"), Decoded::Retry);
}

/// The X10 report's payload is not grammar at all, so it is dropped by count: three bytes
/// behind `ESC [ M`, and the drop must survive a split across reads the way `key_seq_discard`
/// does (`io.c:1013-1026`, `1776-1793`).
#[test]
fn an_x10_mouse_report_yields_no_keys() {
    assert_eq!(keys(b"\x1b[M\x28\x35\x41"), Vec::<u32>::new());
    // Split after the marker: the marker's call leaves the discard armed with three bytes.
    let mut discard = Discard::default();
    assert_eq!(decode(b"\x1b[M", &mut discard), Decoded::Retry);
    assert_eq!(discard.left, 3, "the payload is still owed to the discard");
    assert_eq!(decode(b"\x28\x35", &mut discard), Decoded::Retry);
    assert_eq!(discard.left, 1, "two of the three payload bytes were spent");
    assert_eq!(decode(b"\x41", &mut discard), Decoded::Retry);
    assert_eq!(discard, Discard::default(), "the report is fully spent");
    // The key typed after it is not swallowed by the finished report.
    assert_eq!(decode(b"z", &mut discard), Decoded::Key(b'z' as u32, 1));
}

/// A discard that ends mid-read carries its remaining count into the next one, and a key
/// behind a fully-spent report is read on its own.
#[test]
fn a_key_after_a_dropped_report_survives() {
    assert_eq!(keys(b"\x1b[M\x28\x35\x41z"), vec![b'z' as u32]);
    assert_eq!(keys(b"\x1b[<0;10;5Mz"), vec![b'z' as u32]);
}

/// Bracketed paste markers close on their `~`, so they vanish while the pasted text between
/// them stays keys.
#[test]
fn bracketed_paste_markers_are_dropped_and_text_kept() {
    assert_eq!(
        keys(b"\x1b[200~abc\x1b[201~"),
        vec![b'a' as u32, b'b' as u32, b'c' as u32]
    );
}

#[test]
fn empty_buffer_is_retry() {
    assert_eq!(once(b""), Decoded::Retry);
}

#[test]
fn ctrl_helper_matches_c_macro() {
    assert_eq!(ctrl(b'P'), 16);
    assert_eq!(ctrl(b'A'), 1);
    assert_eq!(ctrl(b'Z'), 26);
}
