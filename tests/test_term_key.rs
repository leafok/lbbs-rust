use super::*;

fn key(bytes: &[u8]) -> u32 {
    match decode(bytes) {
        Decoded::Key(k, _) => k,
        other => panic!("not a key: {other:?}"),
    }
}

fn consumed(bytes: &[u8]) -> usize {
    match decode(bytes) {
        Decoded::Key(_, n) => n,
        other => panic!("not a key: {other:?}"),
    }
}

#[test]
fn crlf_is_one_cr() {
    assert_eq!(decode(b"\r\n"), Decoded::Key(CR, 2));
    assert_eq!(decode(b"\r"), Decoded::Key(CR, 1));
    assert_eq!(decode(b"\n"), Decoded::Key(CR, 1));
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
    assert_eq!(key(b"\x1b\x1b"), KEY_CSI);
}

/// `io.c` maps these only in the `<n>~` encodings, so a terminal sending the two-byte
/// forms got a bare escape and the editor inserted a star instead of moving the cursor.
#[test]
fn home_and_end_in_the_two_byte_encodings() {
    assert_eq!(key(b"\x1b[H"), KEY_HOME);
    assert_eq!(key(b"\x1b[F"), KEY_END);
    assert_eq!(key(b"\x1bOH"), KEY_HOME);
    assert_eq!(key(b"\x1bOF"), KEY_END);
    // A cursor-position report is not a key: `H` cannot be part of a sequence, so the bytes
    // through it are dropped rather than held for a continuation.
    assert_eq!(decode(b"\x1b[10;20H"), Decoded::Retry);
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
    assert_eq!(decode(b"\x1b[AX"), Decoded::Key(KEY_UP, 3));
    assert_eq!(decode(b"ab"), Decoded::Key(b'a' as u32, 1));
}

#[test]
fn truncated_escape_is_partial() {
    // An escape that ends the read is the Escape key itself: there is no tail behind it to
    // wait for (`out == 0 && in_esc`, `io.c:1162-1167`).
    assert_eq!(decode(b"\x1b"), Decoded::Key(KEY_ESC, 1));
    // Everything behind it can still become a sequence, so the whole tail is kept.
    assert_eq!(decode(b"\x1b["), Decoded::Partial(0));
    assert_eq!(decode(b"\x1b[1;"), Decoded::Partial(0));
    assert_eq!(decode(b"\x1bO"), Decoded::Partial(0));
    assert_eq!(decode(b"\x1b[2"), Decoded::Partial(0));
    // A `0xff` control lead waits for the two bytes of its wide code (`in_control`).
    assert_eq!(decode(b"\xff"), Decoded::Partial(0));
    assert_eq!(decode(b"\xff\x01"), Decoded::Partial(0));
}

/// The bytes kept for the next read start where the trailing sequence starts, even when the
/// dead bytes in front of it were dropped.
#[test]
fn the_partial_index_points_at_the_kept_sequence() {
    assert_eq!(decode(b"\x1b[?\x1b["), Decoded::Partial(3));
}

/// `key_seq_viable` (`io.c:467`): a body byte outside digits and `;` (or a second byte after
/// `O`, or an eighth body byte) makes the sequence dead, and C drops the bytes through it.
#[test]
fn a_dead_sequence_ends_at_its_offending_byte() {
    assert_eq!(decode(b"\x1b[?"), Decoded::Retry);
    assert_eq!(decode(b"\x1b[?q"), Decoded::Key(b'q' as u32, 4));
    // The eighth body byte is one too many for C's `len < 8`, and the digit behind it is a
    // plain key again.
    assert_eq!(decode(b"\x1b[99999999"), Decoded::Key(b'9' as u32, 10));
    assert_eq!(key(b"\x1b[1\x1b[A"), KEY_UP);
    // A control lead inside a sequence restarts it, as C's `in_control` branch does.
    assert_eq!(key(b"\x1b[\xff\x01\x01"), 0x0101);
    // A sequence can still grow while every byte is one C would accept.
    assert_eq!(decode(b"\x1b[1;5"), Decoded::Partial(0));
}

#[test]
fn unknown_sequence_terminated_by_m_is_discarded() {
    assert_eq!(decode(b"\x1b[999mQ"), Decoded::Key(b'Q' as u32, 7));
    assert_eq!(decode(b"\x1b[999m"), Decoded::Retry);
    // A colour code echoed back by a dumb client ends at its `m` ...
    assert_eq!(decode(b"\x1b[1;44m\r"), Decoded::Key(CR, 8));
    // ... but this one is already eight body bytes before the `m`, so C's `len < 8` has
    // ended it a byte early and the `m` behind it is a plain key.
    assert_eq!(decode(b"\x1b[1;44;33m\r"), Decoded::Key(b'm' as u32, 10));
}

#[test]
fn unknown_esc_sequence_keeps_scanning_then_is_partial() {
    // `2` and `5` are bytes a sequence may contain, so they are held for a continuation.
    assert_eq!(decode(b"\x1b[25"), Decoded::Partial(0));
    // `?` is not, and the bytes behind it are read on their own.
    assert_eq!(decode(b"\x1b[?25l"), Decoded::Key(b'2' as u32, 4));
}

#[test]
fn empty_buffer_is_retry() {
    assert_eq!(decode(b""), Decoded::Retry);
}

#[test]
fn ctrl_helper_matches_c_macro() {
    assert_eq!(ctrl(b'P'), 16);
    assert_eq!(ctrl(b'A'), 1);
    assert_eq!(ctrl(b'Z'), 26);
}
