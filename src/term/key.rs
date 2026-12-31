/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Terminal key codes, values identical to `enum io_key_t` in `include/io.h`.
//!
//! Kept as integer constants rather than a Rust enum so ported call sites read like the
//! original `switch (ch)`.

#![allow(non_snake_case)]

pub const CR: u32 = '\r' as u32;
pub const LF: u32 = '\n' as u32;
pub const BACKSPACE: u32 = 8;
pub const BELL: u32 = 7;
pub const KEY_TAB: u32 = '\t' as u32;
pub const KEY_ESC: u32 = 0x1b;
pub const KEY_SPACE: u32 = 0x20;

pub const KEY_NULL: u32 = 0xffff;
pub const KEY_TIMEOUT: u32 = 0xfffe;
pub const KEY_CONTROL: u32 = 0xff;
pub const KEY_BACKSPACE: u32 = 0x7f;
pub const KEY_UP: u32 = 0x0101;
pub const KEY_DOWN: u32 = 0x0102;
pub const KEY_RIGHT: u32 = 0x0103;
pub const KEY_LEFT: u32 = 0x0104;
pub const KEY_HOME: u32 = 0x0201;
pub const KEY_INS: u32 = 0x0202;
pub const KEY_DEL: u32 = 0x0203;
pub const KEY_END: u32 = 0x0204;
pub const KEY_PGUP: u32 = 0x0205;
pub const KEY_PGDN: u32 = 0x0206;

pub const KEY_F1: u32 = 0x0207;
pub const KEY_F2: u32 = 0x0208;
pub const KEY_F3: u32 = 0x0209;
pub const KEY_F4: u32 = 0x020a;
pub const KEY_F5: u32 = 0x020b;
pub const KEY_F6: u32 = 0x020c;
pub const KEY_F7: u32 = 0x020d;
pub const KEY_F8: u32 = 0x020e;
pub const KEY_F9: u32 = 0x020f;
pub const KEY_F10: u32 = 0x0210;
pub const KEY_F11: u32 = 0x0211;
pub const KEY_F12: u32 = 0x0212;

pub const KEY_SHIFT_F1: u32 = 0x0213;
pub const KEY_SHIFT_F2: u32 = 0x0214;
pub const KEY_SHIFT_F3: u32 = 0x0215;
pub const KEY_SHIFT_F4: u32 = 0x0216;
pub const KEY_SHIFT_F5: u32 = 0x0217;
pub const KEY_SHIFT_F6: u32 = 0x0218;
pub const KEY_SHIFT_F7: u32 = 0x0219;
pub const KEY_SHIFT_F8: u32 = 0x021a;
pub const KEY_SHIFT_F9: u32 = 0x021b;
pub const KEY_SHIFT_F10: u32 = 0x021c;
pub const KEY_SHIFT_F11: u32 = 0x021d;
pub const KEY_SHIFT_F12: u32 = 0x021e;

pub const KEY_CTRL_F1: u32 = 0x021f;
pub const KEY_CTRL_F2: u32 = 0x0220;
pub const KEY_CTRL_F3: u32 = 0x0221;
pub const KEY_CTRL_F4: u32 = 0x0222;
pub const KEY_CTRL_F5: u32 = 0x0223;
pub const KEY_CTRL_F6: u32 = 0x0224;
pub const KEY_CTRL_F7: u32 = 0x0225;
pub const KEY_CTRL_F8: u32 = 0x0226;
pub const KEY_CTRL_F9: u32 = 0x0227;
pub const KEY_CTRL_F10: u32 = 0x0228;
pub const KEY_CTRL_F11: u32 = 0x0229;
pub const KEY_CTRL_F12: u32 = 0x022a;

pub const KEY_CTRL_UP: u32 = 0x0230;
pub const KEY_CTRL_DOWN: u32 = 0x0231;
pub const KEY_CTRL_RIGHT: u32 = 0x0232;
pub const KEY_CTRL_LEFT: u32 = 0x0233;
pub const KEY_CTRL_HOME: u32 = 0x0234;
pub const KEY_CTRL_END: u32 = 0x0235;

/// `Ctrl(C)` from `include/io.h:89`.
pub const fn ctrl(c: u8) -> u32 {
    (c as u32).wrapping_sub('A' as u32 - 1)
}

/// `igetch` returning literal `0`: no key yet, the caller retries.
pub const KEY_RETRY: u32 = 0;

/// Bytes that the line editor treats as text rather than as a command.
pub fn is_printable_ascii(key: u32) -> bool {
    (32..=126).contains(&key)
}

/// `isalnum` over the byte-valued keys.
pub fn is_alnum(key: u32) -> bool {
    key < 256 && (key as u8).is_ascii_alphanumeric()
}

/// `toupper` over the byte-valued keys, used for menu hotkeys.
pub fn to_upper(key: u32) -> u32 {
    if key < 256 {
        (key as u8).to_ascii_uppercase() as u32
    } else {
        key
    }
}

/// A UTF-8 lead byte: the line editor reassembles the rest byte by byte.
pub fn is_utf8_lead(key: u32) -> bool {
    key < 256 && (key as u8) & 0x80 != 0
}

/// Bytes in the sequence a lead byte announces, mirroring the `& 0xf0` bit loop.
pub fn utf8_seq_len(lead: u8) -> usize {
    crate::text::seq_len(lead)
}

/// Outcome of feeding the buffered bytes to the decoder.
#[derive(Debug, PartialEq, Eq)]
pub enum Decoded {
    /// A key plus the number of bytes it consumed.
    Key(u32, usize),
    /// An `ESC` key plus the number of bytes it consumed and, in the first slot, the byte that
    /// followed it: `KEY_ESC` for `ESC ESC`, the escaped key for an `ESC x` pair that starts no
    /// known sequence, `0` for an `ESC` that ended the read on its own. C carries the same byte
    /// in `KEY_ESC_arg` (`io.c:77-79`), which is why the pair needs a variant of its own.
    Esc(u32, usize),
    /// The buffer ends inside a sequence that can still become a key: the number is the index
    /// at which that sequence starts, so the caller can keep the tail for the next read.
    /// `igetch` stashes it the same way and answers `KEY_TIMEOUT`.
    Partial(usize),
    /// Every byte was spent on discarded sequences: `igetch` would return `KEY_RETRY`.
    Retry,
}

/// `KEY_SEQ_LEN_MAX` (`io.c:998`): the longest escape body C keeps for a continuation.
const KEY_SEQ_LEN_MAX: usize = 8;

/// `key_seq_is_final_byte` (`io.c:1092-1096`): the byte that closes a control sequence, known
/// or not.
fn is_final_byte(c: u8) -> bool {
    (0x40..=0x7e).contains(&c)
}

/// `key_seq_discard` (`io.c:1047-1052`): the tail of a sequence that matched no known key.
///
/// A sequence can be split over reads, so a discard that was still running when the previous
/// read ended keeps dropping bytes into this one — otherwise the payload of a fragmented mouse
/// report leaks out as keystrokes. [`key_seq_viable`] kills a sequence at its first impossible
/// byte, and everything through the final byte goes with it: either a fixed count for the X10
/// report, whose payload is not a sequence of bytes the grammar knows, or an open drop until a
/// final byte arrives.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Discard {
    /// Payload bytes still to throw away (`discard_left`).
    pub left: usize,
    /// Throwing away until a final byte or the next `ESC` (`in_discard`).
    pub open: bool,
    /// A discard began in this call and needs a deadline of its own (`discard_started`).
    pub started: bool,
}

/// `key_seq_viable` (`io.c:1063-1088`): whether the bytes after an escape can still become one of
/// the keys [`esc_sequence`] knows. A byte outside the grammar makes the sequence dead, and
/// both C and the port drop everything through it rather than wait for bytes that can only
/// make it deader.
fn key_seq_viable(seq: &[u8]) -> bool {
    match seq.first() {
        Some(b'O') => seq.len() == 1,
        Some(b'[') => {
            seq[1..].iter().all(|b| b.is_ascii_digit() || *b == b';') && seq.len() < KEY_SEQ_LEN_MAX
        }
        _ => false,
    }
}

/// A CSI/SS3 body scanned so far: `Some` only when it is a complete, known sequence.
/// Anything else keeps the scan going, because `ESC O` is a prefix of `ESC O P`.
fn esc_sequence(seq: &[u8]) -> Option<u32> {
    if seq.is_empty() {
        return None;
    }

    // SS3: ESC O <letter>
    if seq[0] == b'O' {
        return if seq.len() == 2 {
            match seq[1] {
                b'A' => Some(KEY_UP),
                b'B' => Some(KEY_DOWN),
                b'C' => Some(KEY_RIGHT),
                b'D' => Some(KEY_LEFT),
                b'H' => Some(KEY_HOME),
                b'F' => Some(KEY_END),
                b'P' => Some(KEY_F1),
                b'Q' => Some(KEY_F2),
                b'R' => Some(KEY_F3),
                b'S' => Some(KEY_F4),
                _ => None,
            }
        } else {
            None
        };
    }

    if seq[0] != b'[' {
        return None;
    }
    let body = &seq[1..];

    // Two-byte CSI: ESC [ <letter>
    if body.len() == 1 {
        return match body[0] {
            b'A' => Some(KEY_UP),
            b'B' => Some(KEY_DOWN),
            b'C' => Some(KEY_RIGHT),
            b'D' => Some(KEY_LEFT),
            // `io.c:1495-1519` maps no `H`/`F` here, so a terminal in the xterm-style encoding
            // loses its Home and End; the port reads them as the two editing keys they are.
            b'H' => Some(KEY_HOME),
            b'F' => Some(KEY_END),
            b'V' => Some(KEY_SHIFT_F1),
            b'Z' => Some(KEY_SHIFT_F2),
            b'a' => Some(KEY_SHIFT_F3),
            b'b' => Some(KEY_SHIFT_F4),
            b'c' => Some(KEY_SHIFT_F5),
            b'd' => Some(KEY_SHIFT_F6),
            b'e' => Some(KEY_SHIFT_F7),
            b'f' => Some(KEY_SHIFT_F8),
            b'g' => Some(KEY_SHIFT_F9),
            b'h' => Some(KEY_SHIFT_F10),
            b'k' => Some(KEY_CTRL_F1),
            b'l' => Some(KEY_CTRL_F2),
            b'm' => Some(KEY_CTRL_F3),
            b'p' => Some(KEY_CTRL_F6),
            b'q' => Some(KEY_CTRL_F7),
            b'r' => Some(KEY_CTRL_F8),
            b's' => Some(KEY_CTRL_F9),
            b't' => Some(KEY_CTRL_F10),
            _ => None,
        };
    }
    if body.is_empty() {
        return None;
    }

    // ESC [ <params> ; <modifier> <letter>
    let (final_byte, params) = body.split_last().expect("body is not empty");
    if final_byte.is_ascii_alphabetic()
        && let Some((head, modifier)) = split_modifier(params)
    {
        let keys = match *final_byte {
            b'A' => (KEY_UP, KEY_CTRL_UP, 0),
            b'B' => (KEY_DOWN, KEY_CTRL_DOWN, 0),
            b'C' => (KEY_RIGHT, KEY_CTRL_RIGHT, 0),
            b'D' => (KEY_LEFT, KEY_CTRL_LEFT, 0),
            b'H' => (KEY_HOME, KEY_CTRL_HOME, 0),
            b'F' => (KEY_END, KEY_CTRL_END, 0),
            b'P' => (KEY_F1, KEY_CTRL_F1, KEY_SHIFT_F1),
            b'Q' => (KEY_F2, KEY_CTRL_F2, KEY_SHIFT_F2),
            b'R' => (KEY_F3, KEY_CTRL_F3, KEY_SHIFT_F3),
            b'S' => (KEY_F4, KEY_CTRL_F4, KEY_SHIFT_F4),
            _ => return None,
        };
        if head.is_empty() || head == b"1" {
            let key = match modifier {
                b'2' => keys.2,
                b'5' => keys.1,
                _ => keys.0,
            };
            return Some(if key == 0 { keys.0 } else { key });
        }
        return None;
    }

    // ESC [ <digits> [ ; <modifier> ] ~
    for leading in b'1'..=b'6' {
        if let Some(rest) = body.strip_prefix_digit(leading)
            && let Some(key) = tilde_key(rest, leading)
        {
            return Some(key);
        }
    }

    None
}

trait StripDigit {
    fn strip_prefix_digit(&self, d: u8) -> Option<&[u8]>;
}

impl StripDigit for [u8] {
    fn strip_prefix_digit(&self, d: u8) -> Option<&[u8]> {
        if self.first() == Some(&d) {
            Some(&self[1..])
        } else {
            None
        }
    }
}

/// Splits `<head> ; <modifier>`; the modifier is a single digit.
fn split_modifier(params: &[u8]) -> Option<(&[u8], u8)> {
    let idx = params.iter().position(|&b| b == b';')?;
    let (head, rest) = params.split_at(idx);
    if rest.len() != 2 {
        return None;
    }
    Some((head, rest[1]))
}

/// Digits after the leading parameter of a tilde sequence.
fn tilde_key(rest: &[u8], leading: u8) -> Option<u32> {
    // ESC [ <n> ~
    if rest == [b'~'] {
        return match leading {
            b'1' => Some(KEY_HOME),
            b'2' => Some(KEY_INS),
            b'3' => Some(KEY_DEL),
            b'4' => Some(KEY_END),
            b'5' => Some(KEY_PGUP),
            b'6' => Some(KEY_PGDN),
            _ => None,
        };
    }

    // ESC [ <n><d> ~  (the xterm F1-F12 encoding)
    if rest.len() == 2 && rest[1] == b'~' {
        let key = match (leading, rest[0]) {
            (b'1', b'1') => KEY_F1,
            (b'1', b'2') => KEY_F2,
            (b'1', b'3') => KEY_F3,
            (b'1', b'4') => KEY_F4,
            (b'1', b'5') => KEY_F5,
            (b'1', b'7') => KEY_F6,
            (b'1', b'8') => KEY_F7,
            (b'1', b'9') => KEY_F8,
            (b'2', b'0') => KEY_F9,
            (b'2', b'1') => KEY_F10,
            (b'2', b'3') => KEY_F11,
            (b'2', b'4') => KEY_F12,
            _ => return None,
        };
        return Some(key);
    }

    // ESC [ <n><d> ; <mod> ~
    if rest.len() == 4 && rest[1] == b';' && rest[3] == b'~' {
        let (d, modifier) = (rest[0], rest[2]);
        let (plain, shift, ctl) = match (leading, d) {
            (b'1', b'5') => (KEY_F5, KEY_SHIFT_F5, KEY_CTRL_F5),
            (b'1', b'7') => (KEY_F6, KEY_SHIFT_F6, KEY_CTRL_F6),
            (b'1', b'8') => (KEY_F7, KEY_SHIFT_F7, KEY_CTRL_F7),
            (b'1', b'9') => (KEY_F8, KEY_SHIFT_F8, KEY_CTRL_F8),
            (b'2', b'0') => (KEY_F9, KEY_SHIFT_F9, KEY_CTRL_F9),
            (b'2', b'1') => (KEY_F10, KEY_SHIFT_F10, KEY_CTRL_F10),
            (b'2', b'3') => (KEY_F11, KEY_SHIFT_F11, KEY_CTRL_F11),
            (b'2', b'4') => (KEY_F12, KEY_SHIFT_F12, KEY_CTRL_F12),
            _ => return None,
        };
        return Some(match modifier {
            b'2' => shift,
            b'5' => ctl,
            _ => plain,
        });
    }

    None
}

/// Decodes one key from the head of `buf`, following `igetch`'s byte loop (`io.c:1355-1909`)
/// in its order: a running discard first, then the `0xff` control lead, then the escape, then
/// the body of an escape sequence, and only then the plain byte. `discard` is both read and
/// written across calls, the way `key_seq_discard` survives from one `igetch` to the next.
pub fn decode(buf: &[u8], discard: &mut Discard) -> Decoded {
    discard.started = false;

    let mut idx = 0usize;
    let mut in_esc = false;
    let mut in_ascii = false;
    let mut in_control = false;
    let mut start = 0usize;
    let mut body: Vec<u8> = Vec::new();

    while idx < buf.len() {
        let c = buf[idx];

        if discard.left > 0 {
            // X10 mouse report: the three payload bytes behind `ESC [ M` are neither keys nor
            // the start of a sequence.
            discard.left -= 1;
            idx += 1;
            continue;
        }

        if discard.open {
            if c != KEY_ESC as u8 {
                if is_final_byte(c) {
                    discard.open = false; // The final byte of the unrecognized sequence
                }
                idx += 1;
                continue;
            }
            discard.open = false; // A new sequence starts here
        }

        if c == 0xff && !in_control {
            in_control = true;
            start = idx;
            body.clear();
            idx += 1;
            continue;
        }
        if in_control {
            body.push(c);
            idx += 1;
            if body.len() >= 2 {
                return Decoded::Key((body[0] as u32) * 256 + body[1] as u32, idx);
            }
            continue;
        }

        if c == KEY_ESC as u8 {
            if !in_esc {
                in_esc = true;
                in_ascii = true;
                start = idx;
                body.clear();
                idx += 1;
                continue;
            }
            // `ESC ESC`: the escaped ESC itself (`io.c:1498-1500`).
            return Decoded::Esc(KEY_ESC, idx + 1);
        }
        in_esc = false;

        if in_ascii {
            body.push(c);
            idx += 1;

            if let Some(key) = esc_sequence(&body) {
                return Decoded::Key(key, idx);
            }
            if body.len() == 1 && !key_seq_viable(&body) {
                // `ESC x` starts no known sequence: report the escaped key (`io.c:1874-1881`).
                return Decoded::Esc(c as u32, idx);
            }
            if c == b'm' {
                in_ascii = false;
                body.clear();
            } else if !key_seq_viable(&body) {
                // Nothing can extend these bytes: the rest of the sequence is dropped rather
                // than replayed as keystrokes (`io.c:1886-1904`).
                if body.len() == 2 && body[0] == b'[' && body[1] == b'M' {
                    discard.left = 3; // X10 mouse report: `ESC [ M <button> <x> <y>`
                    discard.started = true;
                } else if !is_final_byte(c) {
                    discard.open = true;
                    discard.started = true;
                }
                in_ascii = false;
                body.clear();
            }
            continue;
        }

        // A plain byte: `igetch` folds a line feed into a carriage return and the trailing
        // `KEY_BACKSPACE -> BACKSPACE` (`io.c:1995-1997`) is applied here.
        if c == b'\n' {
            return Decoded::Key(CR, idx + 1);
        }
        if c == b'\r' && buf.get(idx + 1) == Some(&b'\n') {
            return Decoded::Key(CR, idx + 2);
        }
        if c == 0x7f {
            return Decoded::Key(BACKSPACE, idx + 1);
        }
        return Decoded::Key(c as u32, idx + 1);
    }

    // An escape that ends the read is the Escape key itself, answered without waiting for a
    // byte that may never come (`io.c:1912-1916`).
    if in_esc {
        return Decoded::Esc(0, idx);
    }

    // An incomplete sequence is kept for the bytes behind it while one can still become a key;
    // a dead one was handed to `discard` above (`io.c:1922-1935`).
    if in_control || (in_ascii && !body.is_empty() && key_seq_viable(&body)) {
        return Decoded::Partial(start);
    }

    Decoded::Retry
}

#[cfg(test)]
#[path = "../../tests/test_term_key.rs"]
mod tests;
