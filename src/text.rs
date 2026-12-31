/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Display-width aware text splitting, ported from `src/str_process.c`.
//!
//! The C original reads the global `UTF8_fixed_width`; because that value is chosen
//! per session (the `(V)变宽/(F)定宽` prompt) and the C server is fork-per-connection,
//! it is threaded explicitly through this module instead.

/// Cells consumed by a split, mirroring `split_line`'s out-parameters.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Split {
    /// Bytes consumed from the input, including the `\n` when `eol` is set.
    pub bytes: usize,
    /// Display cells consumed.
    pub display_len: usize,
    /// Split stopped on a newline rather than on the width limit.
    pub eol: bool,
}

/// Length of the UTF-8 sequence implied by a lead byte, reproducing the bit-shift loop
/// in `str_process.c:169-183`. Bytes >= 0x80 always start a sequence, so a stray
/// continuation byte yields 1, matching the C behaviour on malformed input.
pub fn seq_len(lead: u8) -> usize {
    let mut c = lead & 0xf0;
    let mut n = 0;
    while c & 0x80 != 0 {
        n += 1;
        c = (c & 0x7f) << 1;
    }
    n
}

/// `STR_WIDTH_MODE_WIDEST` (`str_process.h:31`): the mode every layout that is stored and shown
/// later is measured in. A fixed-width measure counts each non-ASCII character as two columns,
/// which is the largest value `wcwidth()` can return, so any reader's own measure of the same text
/// is equal or narrower and a stored line can never run past that reader's screen. C passes this
/// mode explicitly at every persisted split (`article_cache.c:345`, `233`, `251`,
/// `file_loader.c:85`) and refuses to write a cache from a process measured any other way
/// (`article_cache.c:360-365`); in the port the mode is not a runtime choice at all, so that
/// refusal has nothing to check.
pub const WIDTH_MODE_WIDEST: bool = true;

/// How display columns are measured. `Variable` is the UTF-8 variable-width mode;
/// `GbkVariable` is that same mode for a GBK session, where U+30FB is emitted as the
/// narrow mapped dot and therefore measures one column. Fixed mode ignores the output
/// charset, as `str_char_width` does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WidthMode {
    Fixed,
    Variable,
    GbkVariable,
}

impl WidthMode {
    /// `WidthMode` from C's two globals: `utf8_fixed_width` and `UTF8_gbk_output`.
    pub const fn new(fixed: bool, gbk_output: bool) -> Self {
        if fixed {
            WidthMode::Fixed
        } else if gbk_output {
            WidthMode::GbkVariable
        } else {
            WidthMode::Variable
        }
    }

    pub const fn is_fixed(self) -> bool {
        matches!(self, WidthMode::Fixed)
    }
}

impl From<bool> for WidthMode {
    /// A bare bool is the UTF-8 mode: `true` fixed, `false` variable.
    fn from(fixed: bool) -> Self {
        if fixed {
            WidthMode::Fixed
        } else {
            WidthMode::Variable
        }
    }
}

/// Width in cells of the multi-byte sequence `buf[..n]`, or the fixed-mode fallback.
pub fn multibyte_width(buf: &[u8], n: usize, width: impl Into<WidthMode>) -> usize {
    let width = width.into();
    if width.is_fixed() {
        return 2;
    }
    match std::str::from_utf8(&buf[..n]) {
        Ok(s) => match s.chars().next() {
            // `str_char_width` (`str_process.c:120`): in GBK variable-width output U+30FB is
            // emitted as the narrow mapped middle dot, so it takes one column instead of two.
            Some(c) if width == WidthMode::GbkVariable && c == '\u{30fb}' => 1,
            // `wcwidth` reports -1 for control characters; the C pager treated those as
            // invisible, so clamp to 0 instead of letting the column count go negative.
            Some(c) => unicode_width::UnicodeWidthChar::width(c)
                .unwrap_or(0)
                .max(0) as usize,
            None => 0,
        },
        // `mbstowcs` failure fallback in the C code is width 1 in variable mode.
        Err(_) => 1,
    }
}

/// `str_length_mode` (`str_process.c:137`), the body behind the `str_length` wrapper the rest of
/// C calls (`:455`).
pub fn display_width(buf: &[u8], skip_ctrl_seq: bool, width: impl Into<WidthMode>) -> usize {
    let width = width.into();
    let mut total = 0usize;
    let mut i = 0usize;
    while i < buf.len() {
        let c = buf[i];
        if c == b'\r' || c == b'\x07' {
            i += 1;
            continue;
        }

        if skip_ctrl_seq && c == 0x1b && buf.get(i + 1) == Some(&b'[') {
            // Parameter bytes, then a terminator. Only `m` is treated as valid, other
            // letters are silently consumed, anything else is re-scanned (C: `i--`).
            let mut j = i + 2;
            while j < buf.len() && (buf[j].is_ascii_digit() || buf[j] == b';' || buf[j] == b'?') {
                j += 1;
            }
            i = match buf.get(j) {
                Some(b'm') => j + 1,
                Some(b) if b.is_ascii_alphabetic() => j + 1,
                // Unrecognised terminator: the C code re-processes that byte as text.
                _ => j,
            };
            continue;
        }

        if c & 0x80 != 0 {
            let want = seq_len(c);
            let n = want.min(buf.len() - i).max(1);
            total += multibyte_width(&buf[i..i + n], n, width);
            i += n;
        } else {
            total += 1;
            i += 1;
        }
    }
    total
}

/// `split_line_mode` (`str_process.c:233`), behind the `split_line` wrapper (`:488`). Returns the
/// largest prefix whose display
/// width fits `max_display_len`, plus one extra byte when the prefix ends in `\n`.
pub fn split_line(
    buf: &[u8],
    max_display_len: usize,
    skip_ctrl_seq: bool,
    width: impl Into<WidthMode>,
) -> Split {
    let width = width.into();
    // A byte bound on top of the cell budget, so a run of invisible characters cannot grow
    // the line without limit (`131`). Four bytes is the widest a UTF-8 character gets.
    let max_line_bytes = max_display_len.saturating_mul(4).saturating_add(4);
    let mut i = 0usize;
    let mut display_len = 0usize;

    while i < buf.len() {
        let c = buf[i];
        if c == b'\r' || c == b'\x07' {
            if i >= max_line_bytes {
                break;
            }
            i += 1;
            continue;
        }

        if skip_ctrl_seq && c == 0x1b && buf.get(i + 1) == Some(&b'[') {
            // `:195-224`: parameters are digits, `;` and `?`, and only a run closed by `m`
            // or another letter counts as a sequence. A byte that is neither closes the skipped
            // prefix alone, so it is still measured as text; the end of the string inside the
            // sequence is not part of the line at all (`1aed96c`), so the split stops before
            // the `ESC` and a caller that emits the returned slice never sends a sequence it
            // cannot complete.
            let mut k = i + 2;
            while k < buf.len()
                && buf[k] != 0
                && (buf[k].is_ascii_digit() || buf[k] == b';' || buf[k] == b'?')
            {
                k += 1;
            }
            match buf.get(k) {
                Some(b) if *b == b'm' || b.is_ascii_alphabetic() => i = k + 1,
                None | Some(0) => break,
                _ => i = k,
            }
            continue;
        }

        if c & 0x80 != 0 {
            let want = seq_len(c);
            let n = want.min(buf.len() - i).max(1);
            let w = multibyte_width(&buf[i..i + n], n, width);
            if display_len + w > max_display_len {
                break;
            }
            if w == 0 && i + n > max_line_bytes {
                break;
            }
            display_len += w;
            i += n;
        } else {
            if display_len + 1 > max_display_len {
                break;
            }
            display_len += 1;
            i += 1;
            // A newline is one cell wide here, unlike the web rendering.
            if c == b'\n' {
                return Split {
                    bytes: i,
                    display_len,
                    eol: true,
                };
            }
        }
    }

    Split {
        bytes: i,
        display_len,
        eol: false,
    }
}

/// Soft-wrap result: byte offset of every display line plus its width in cells.
#[derive(Debug, Clone, Default)]
pub struct Wrapped {
    /// `line_offsets[i]`..`line_offsets[i+1]` is display line `i`. Has `count + 1` entries.
    pub offsets: Vec<u64>,
    /// Display cells per line, `count` entries.
    pub widths: Vec<u32>,
}

impl Wrapped {
    pub fn count(&self) -> usize {
        self.offsets.len().saturating_sub(1)
    }

    pub fn line<'a>(&self, buf: &'a [u8], index: usize) -> &'a [u8] {
        let start = self.offsets[index] as usize;
        let end = self.offsets[index + 1] as usize;
        &buf[start..end]
    }
}

/// `split_data_lines_mode` (`str_process.c:360`), behind the `split_data_lines` wrapper (`:493`),
/// capped at `max_lines` display lines.
pub fn split_data_lines(
    buf: &[u8],
    max_display_len: usize,
    skip_ctrl_seq: bool,
    width: impl Into<WidthMode>,
    max_lines: usize,
) -> Wrapped {
    let width = width.into();
    let mut offsets: Vec<u64> = vec![0];
    let mut widths: Vec<u32> = Vec::new();
    let mut pos = 0usize;

    loop {
        let rest = &buf[pos..];
        let split = split_line(rest, max_display_len, skip_ctrl_seq, width);
        widths.push(split.display_len as u32);

        // `max_lines` counts display lines, `offsets` one more entry than that; the saturating
        // add is what lets a caller ask for "no cap" with `usize::MAX`.
        //
        // The width of the line we are about to reject was already pushed, so the truncate is the
        // port of `336b670`: C wrote `p_line_widths[line_cnt]` before this check and left a width
        // describing a line the returned count excludes.
        if offsets.len() >= max_lines.saturating_add(1) {
            widths.truncate(offsets.len() - 1);
            break;
        }

        pos += split.bytes;
        offsets.push(pos as u64);

        // C's do/while ends on `len > 0`: a split that consumed nothing is either a caller's
        // width narrower than every character or an unterminated control sequence at the end,
        // and either way the empty line it just recorded is the last one (`1aed96c`).
        if split.bytes == 0 {
            break;
        }

        let exhausted = pos >= buf.len();
        if exhausted && !split.eol {
            break;
        }
    }

    Wrapped { offsets, widths }
}

/// `str_filter` from `str_process.c:394`, in place over a byte buffer.
pub fn str_filter(buf: &mut Vec<u8>, skip_ctrl_seq: bool) {
    let src = std::mem::take(buf);
    buf.reserve(src.len());
    let mut i = 0usize;
    while i < src.len() {
        let c = src[i];
        if c == b'\r' || c == b'\x07' {
            i += 1;
            continue;
        }
        if skip_ctrl_seq && c == 0x1b && src.get(i + 1) == Some(&b'[') {
            // `280-305`: only a run of parameters closed by `m` or another letter is a
            // sequence and may be dropped whole. Otherwise the byte that stopped the scan
            // stays in the text, and a NUL ends it there as it does in C.
            let mut k = i + 2;
            while k < src.len()
                && src[k] != 0
                && (src[k].is_ascii_digit() || src[k] == b';' || src[k] == b'?')
            {
                k += 1;
            }
            i = match src.get(k) {
                Some(b) if *b == b'm' || b.is_ascii_alphabetic() => k + 1,
                None | Some(0) => break,
                Some(_) => k,
            };
            continue;
        }
        buf.push(c);
        i += 1;
    }
}

/// `STR_SGR_DEFAULT` (`str_process.h:51`): no opinion, because the writer that ended the run reset
/// the attribute.
pub const SGR_DEFAULT: i32 = -1;

/// `STR_SGR_PARAMS_MAX` (`str_process.h:52`).
const SGR_PARAMS_MAX: usize = 8;

/// `str_sgr_t` (`str_process.h:51-60`): the colour state a partially written row has to restore.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sgr {
    /// 0..7, or [`SGR_DEFAULT`].
    pub fg: i32,
    /// 0..7, or [`SGR_DEFAULT`].
    pub bg: i32,
    /// 1 for bold, otherwise [`SGR_DEFAULT`].
    pub bold: i32,
}

impl Default for Sgr {
    fn default() -> Self {
        Self {
            fg: SGR_DEFAULT,
            bg: SGR_DEFAULT,
            bold: SGR_DEFAULT,
        }
    }
}

/// `str_sgr_scan` (`str_process.c:512`): walk `text` in display atoms up to `byte_pos` and fold the
/// SGR sequences strictly before the atom that holds it. `None` is C's 0 — the text uses something
/// outside the modelled subset (reset, bold and its off form, the eight foreground and background
/// colours) or holds a truncated character — and the caller then writes the whole row.
pub fn sgr_scan(text: &[u8], byte_pos: usize, width: impl Into<WidthMode>) -> Option<Sgr> {
    let width = width.into();
    let mut sgr = Sgr::default();
    let mut i = 0usize;

    while i < byte_pos && i < text.len() {
        let mut atom = 1usize;

        if text[i] == 0x1b {
            let mut params = [0i32; SGR_PARAMS_MAX];
            let mut count = 0usize;
            let mut value = 0i32;
            let mut have = false;
            let mut j = i + 1;

            if text.get(j) != Some(&b'[') {
                return None;
            }
            j += 1;

            while j < text.len() && text[j] != b'm' && (text[j].is_ascii_digit() || text[j] == b';')
            {
                if text[j] == b';' {
                    if count >= SGR_PARAMS_MAX {
                        return None;
                    }
                    // an empty field between semicolons means 0
                    params[count] = if have { value } else { 0 };
                    count += 1;
                    value = 0;
                    have = false;
                    j += 1;
                    continue;
                }
                value = value
                    .saturating_mul(10)
                    .saturating_add((text[j] - b'0') as i32);
                have = true;
                j += 1;
            }

            if text.get(j) != Some(&b'm') {
                return None;
            }
            j += 1;

            if have {
                if count >= SGR_PARAMS_MAX {
                    return None;
                }
                params[count] = value;
                count += 1;
            }
            if count == 0 {
                params[0] = 0;
                count = 1;
            }

            atom = j - i;
            if i + atom > byte_pos {
                break;
            }

            for &v in &params[..count] {
                if v == 0 {
                    sgr = Sgr::default();
                } else if v == 1 {
                    sgr.bold = 1;
                } else if v == 22 {
                    sgr.bold = SGR_DEFAULT;
                } else if (30..=37).contains(&v) {
                    sgr.fg = v - 30;
                } else if v == 39 {
                    sgr.fg = SGR_DEFAULT;
                } else if (40..=47).contains(&v) {
                    sgr.bg = v - 40;
                } else if v == 49 {
                    sgr.bg = SGR_DEFAULT;
                } else {
                    return None;
                }
            }

            i += atom;
            continue;
        }

        if text[i] & 0xf8 == 0xf0 {
            atom = 4;
        } else if text[i] & 0xf0 == 0xe0 {
            atom = 3;
        } else if text[i] & 0xe0 == 0xc0 {
            atom = 2;
        }

        if i + atom > byte_pos || i + atom > text.len() {
            break;
        }

        if atom > 1 {
            if text[i + 1..i + atom].iter().any(|&b| b & 0xc0 != 0x80) {
                return None;
            }
            let w = multibyte_width(&text[i..], atom, width);
            if !(1..=2).contains(&w) {
                return None;
            }
        }

        i += atom;
    }

    Some(sgr)
}

/// `str_sgr_prefix` (`str_process.c:686`): the one sequence that leaves the terminal in `sgr`, empty
/// when it asks for nothing the default state already gives. C's `-1` for a buffer too small has no
/// counterpart here — the returned vector is grown — so the caller's check for it is gone.
pub fn sgr_prefix(sgr: &Sgr) -> Vec<u8> {
    if sgr.fg == SGR_DEFAULT && sgr.bg == SGR_DEFAULT && sgr.bold != 1 {
        return Vec::new();
    }

    let mut out: Vec<u8> = b"\x1b[".to_vec();
    if sgr.bold == 1 {
        out.extend_from_slice(b"1;");
    }
    if sgr.bg != SGR_DEFAULT {
        out.extend_from_slice(format!("4{};", sgr.bg).as_bytes());
    }
    if sgr.fg != SGR_DEFAULT {
        out.extend_from_slice(format!("3{}", sgr.fg).as_bytes());
    }
    if out.last() == Some(&b';') {
        out.pop();
    }
    out.push(b'm');
    out
}

/// Truncate to at most `max_display_len` cells without splitting a wide character.
pub fn truncate_display(buf: &[u8], max_display_len: usize, width: impl Into<WidthMode>) -> &[u8] {
    let split = split_line(buf, max_display_len, false, width);
    &buf[..split.bytes]
}

/// Pad or truncate `text` to exactly `cells` display columns.
pub fn fit_display(text: &[u8], cells: usize, width: impl Into<WidthMode>) -> Vec<u8> {
    let width = width.into();
    let mut out = truncate_display(text, cells, width).to_vec();
    let used = display_width(&out, false, width);
    for _ in used..cells {
        out.push(b' ');
    }
    out
}

/// `str_rewrite_reply_title` (`str_process.c:74-114`, v1.14): a reply to a reply does not
/// accumulate prefixes. Every leading `Re: ` is counted; two or more collapse into `Re: ... `,
/// zero or one leave the title exactly as it is. `None` is C's `-1`, the result not fitting
/// `out_len` (the NUL slot included).
pub fn rewrite_reply_title(title: &str, out_len: usize) -> Option<String> {
    const REPLY_PREFIX: &str = "Re: ";
    const COLLAPSED_PREFIX: &str = "Re: ... ";

    let mut stripped = 0;
    let mut rest = title;
    while rest.starts_with(REPLY_PREFIX) {
        rest = &rest[REPLY_PREFIX.len()..];
        stripped += 1;
    }

    if stripped >= 2 {
        if COLLAPSED_PREFIX.len() + rest.len() + 1 > out_len {
            return None;
        }

        Some(format!("{COLLAPSED_PREFIX}{rest}"))
    } else {
        if title.len() + 1 > out_len {
            return None;
        }

        Some(title.to_owned())
    }
}

/// `strtol(3)` with base 10, and the `%ld` of a `sscanf` scan: leading `isspace`, an optional
/// sign, then the digits. `None` is the `endptr == str` case, where nothing matched at all;
/// trailing text is left where it is, which is why `12abc` yields 12. Overflow saturates, as it
/// does on the platforms the callers immediately clamp.
pub fn scan_long(field: &[u8]) -> Option<i64> {
    let mut i = 0;
    while matches!(
        field.get(i),
        Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(0x0b) | Some(0x0c)
    ) {
        i += 1;
    }
    let sign = match field.get(i) {
        Some(b'-') => {
            i += 1;
            -1i64
        }
        Some(b'+') => {
            i += 1;
            1
        }
        _ => 1,
    };
    let start = i;
    let mut value: i64 = 0;
    while let Some(digit @ 0..=9) = field.get(i).map(|c| i64::from(c.wrapping_sub(b'0'))) {
        value = value.saturating_mul(10).saturating_add(digit);
        i += 1;
    }
    if i == start {
        return None;
    }

    Some(sign * value)
}

#[cfg(test)]
#[path = "../tests/test_text.rs"]
mod tests;

/// `str_tz_colon` (`str_process.c:25-72`, `3c13005`): `strftime("%z")` writes an offset as
/// `+HHMM` while the web side prints `+HH:MM`; insert the colon when the value is an offset and
/// copy anything else (a zone name, an offset that has one) as is.
pub fn tz_colon(tz: &str) -> String {
    let b = tz.as_bytes();
    let offset =
        b.len() == 5 && (b[0] == b'+' || b[0] == b'-') && b[1..].iter().all(|c| c.is_ascii_digit());
    if offset {
        format!(
            "{}{}{}:{}{}",
            b[0] as char, b[1] as char, b[2] as char, b[3] as char, b[4] as char
        )
    } else {
        tz.to_string()
    }
}

/// `str_utf8_prefix` (`str_process.c:414-453`, `f4d9cf9`): the byte length of the longest
/// prefix with at most `max_chars` UTF-8 code points. A malformed sequence counts as one byte.
pub fn utf8_prefix(s: &[u8], max_chars: usize) -> usize {
    let mut p = 0usize;
    let mut chars = 0usize;
    while p < s.len() && chars < max_chars {
        let b = s[p];
        let mut seq = 1usize;
        if b & 0xE0 == 0xC0 {
            seq = 2;
        } else if b & 0xF0 == 0xE0 {
            seq = 3;
        } else if b & 0xF8 == 0xF0 {
            seq = 4;
        }
        if seq > 1 {
            let mut k = 1usize;
            while k < seq && p + k < s.len() && (s[p + k] & 0xC0) == 0x80 {
                k += 1;
            }
            if k != seq {
                seq = 1;
            }
        }
        p += seq;
        chars += 1;
    }
    p
}
