/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! `innbbsd_nntp.c`: NNTP wire primitives (buffers only: no socket, no database).

use super::{CHARSET_BUF_LEN, HEADER_LINE_MAX};

/// `nntp_find_line`: finds the first CRLF in `buf` without scanning past `max_line`.
#[derive(Debug, PartialEq, Eq)]
pub enum LineFind {
    TooLong,
    Incomplete,
    Ok(usize),
}

pub fn find_line(buf: &[u8], max_line: usize) -> LineFind {
    for i in 0..buf.len() {
        if i + 1 < buf.len() && buf[i] == b'\r' && buf[i + 1] == b'\n' {
            return LineFind::Ok(i);
        }
        if i >= max_line {
            return LineFind::TooLong;
        }
    }
    LineFind::Incomplete
}

/// `nntp_parse_code`: the three-digit status code, or -1.
pub fn parse_code(line: &[u8]) -> i32 {
    if line.len() < 3 || !line[..3].iter().all(|b| b.is_ascii_digit()) {
        return -1;
    }
    (line[0] - b'0') as i32 * 100 + (line[1] - b'0') as i32 * 10 + (line[2] - b'0') as i32
}

/// `nntp_stuff_body`: bare LF becomes CRLF, and a '.' at the start of a line is doubled.
pub fn stuff_body(text: &[u8], cap: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut at_line_start = true;
    let mut i = 0usize;
    while i < text.len() {
        let mut c = text[i];
        if c == b'\r' && i + 1 < text.len() && text[i + 1] == b'\n' {
            i += 1;
            c = b'\n';
        }
        if c == b'\r' || c == b'\n' {
            if out.len() + 2 > cap {
                return None;
            }
            out.extend_from_slice(b"\r\n");
            at_line_start = true;
            i += 1;
            continue;
        }
        if at_line_start && c == b'.' {
            if out.len() >= cap {
                return None;
            }
            out.push(b'.');
        }
        if out.len() >= cap {
            return None;
        }
        out.push(c);
        at_line_start = false;
        i += 1;
    }
    Some(out)
}

/// `nntp_unstuff_body`: ".." at the start of a line loses one '.', CRLF becomes LF, a bare CR is
/// dropped (becomes LF here, as the C code does).
pub fn unstuff_body(text: &[u8], cap: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut at_line_start = true;
    let mut i = 0usize;
    while i < text.len() {
        let mut c = text[i];
        if c == b'\r' && i + 1 < text.len() && text[i + 1] == b'\n' {
            i += 1;
            c = b'\n';
        } else if c == b'\r' {
            c = b'\n';
        }
        if c == b'\n' {
            if out.len() >= cap {
                return None;
            }
            out.push(b'\n');
            at_line_start = true;
            i += 1;
            continue;
        }
        if at_line_start && c == b'.' && i + 1 < text.len() && text[i + 1] == b'.' {
            i += 1;
        }
        if out.len() >= cap {
            return None;
        }
        out.push(c);
        at_line_start = false;
        i += 1;
    }
    Some(out)
}

/// `nntp_find_block_end`: the end of a multi-line data block whose body starts at `start`.
/// Returns `(block_len, consumed)` on success (termintor excluded / included).
pub fn find_block_end(buf: &[u8], start: usize) -> Option<(usize, usize)> {
    if start >= buf.len() {
        return None;
    }
    // An empty data block is a bare ".\r\n" right at `start`.
    if buf.len() - start >= 3
        && buf[start] == b'.'
        && buf[start + 1] == b'\r'
        && buf[start + 2] == b'\n'
    {
        return Some((0, 3));
    }
    let mut j = start;
    while j + 4 < buf.len() {
        if buf[j] == b'\r'
            && buf[j + 1] == b'\n'
            && buf[j + 2] == b'.'
            && buf[j + 3] == b'\r'
            && buf[j + 4] == b'\n'
        {
            return Some((j + 2 - start, j + 5 - start));
        }
        j += 1;
    }
    None
}

/// `nntp_split_head_body`: the article split at the blank line. Returns `(head_len, body_off)`.
pub fn split_head_body(article: &[u8]) -> Option<(usize, usize)> {
    for i in 0..article.len().saturating_sub(3) {
        if article[i] == b'\r'
            && article[i + 1] == b'\n'
            && article[i + 2] == b'\r'
            && article[i + 3] == b'\n'
        {
            return Some((i + 2, i + 4));
        }
    }
    None
}

/// One logical header: name and value are slices into the header block.
pub struct Header<'a> {
    pub name: &'a [u8],
    pub value: &'a [u8],
}

/// `nntp_next_header`: `Ok(Some((header, next_pos)))`, `Ok(None)` at the end of the header block,
/// `Err(())` when malformed.
#[allow(clippy::result_unit_err)]
pub fn next_header<'a>(head: &'a [u8], pos: &mut usize) -> Result<Option<Header<'a>>, ()> {
    let p = *pos;
    if p >= head.len() {
        return Ok(None);
    }
    if head[p] == b'\r' && p + 1 < head.len() && head[p + 1] == b'\n' {
        *pos = p + 2;
        return Ok(None);
    }
    let line_len = match find_line(&head[p..], HEADER_LINE_MAX) {
        LineFind::Incomplete => return Ok(None),
        LineFind::TooLong => return Err(()),
        LineFind::Ok(n) => n,
    };
    let line = &head[p..p + line_len];
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return Err(());
    };
    if colon == 0 {
        return Err(());
    }
    let name = &line[..colon];
    let mut value_begin = p + colon + 1;
    while value_begin < p + line_len && (head[value_begin] == b' ' || head[value_begin] == b'\t') {
        value_begin += 1;
    }
    let mut next = p + line_len + 2;
    while next < head.len() && (head[next] == b' ' || head[next] == b'\t') {
        match find_line(&head[next..], HEADER_LINE_MAX) {
            LineFind::Ok(n) => next += n + 2,
            _ => break,
        }
    }
    // `next - 2` is the CRLF of the last physical line of this header.
    let value_end = next.saturating_sub(2);
    let value = if value_end > value_begin {
        &head[value_begin..value_end]
    } else {
        &head[0..0]
    };
    *pos = next;
    Ok(Some(Header { name, value }))
}

/// `nntp_unfold`: CRLF followed by WSP is removed; the WSP stays.
pub fn unfold(value: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::with_capacity(value.len());
    let mut i = 0usize;
    while i < value.len() {
        if value[i] == b'\r' && i + 1 < value.len() && value[i + 1] == b'\n' {
            i += 2;
            continue;
        }
        if value[i] == b'\n' {
            i += 1;
            continue;
        }
        out.push(value[i]);
        i += 1;
    }
    out
}

/// `nntp_header_get`: case-insensitive lookup; the value unfolded.
#[allow(clippy::result_unit_err)]
pub fn header_get(head: &[u8], name: &str) -> Result<Option<Vec<u8>>, ()> {
    let mut pos = 0usize;
    let want = name.as_bytes();
    loop {
        match next_header(head, &mut pos)? {
            None => return Ok(None),
            Some(h) => {
                if h.name.len() == want.len()
                    && h.name
                        .iter()
                        .zip(want)
                        .all(|(a, b)| a.eq_ignore_ascii_case(b))
                {
                    return Ok(Some(unfold(h.value)));
                }
            }
        }
    }
}

/// `nntp_to_utf8`: `Ok(bytes)` or `Err(())` (unknown charset or a conversion error — the caller
/// must not fall back to a lossy copy).
#[allow(clippy::result_unit_err)]
pub fn to_utf8(input: &[u8], charset: &str) -> Result<Vec<u8>, ()> {
    let cs = charset.trim();
    if cs.is_empty()
        || cs.eq_ignore_ascii_case("utf-8")
        || cs.eq_ignore_ascii_case("utf8")
        || cs.eq_ignore_ascii_case("us-ascii")
        || cs.eq_ignore_ascii_case("ascii")
    {
        return Ok(input.to_vec());
    }
    let enc = encoding_rs::Encoding::for_label(cs.as_bytes()).ok_or(())?;
    enc.decode_without_bom_handling_and_without_replacement(input)
        .map(|s| s.into_owned().into_bytes())
        .ok_or(())
}

fn hex_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'A'..=b'F' => Some(c - b'A' + 10),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

fn decode_q(input: &[u8], cap: usize) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < input.len() {
        if out.len() + 1 > cap {
            return None;
        }
        if input[i] == b'_' {
            out.push(b' ');
            i += 1;
            continue;
        }
        if input[i] == b'='
            && i + 2 < input.len()
            && let (Some(hi), Some(lo)) = (hex_value(input[i + 1]), hex_value(input[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(input[i]);
        i += 1;
    }
    Some(out)
}

/// `base64_encode` (`base64.c:43-88`): padding included, `None` when the output does not fit.
pub fn base64_encode(input: &[u8], cap: usize) -> Option<Vec<u8>> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let need = input.len().div_ceil(3) * 4;
    if need + 1 > cap {
        return None;
    }
    let mut out: Vec<u8> = Vec::with_capacity(need + 1);
    let mut i = 0usize;
    while i + 2 < input.len() {
        out.push(ALPHABET[(input[i] >> 2) as usize]);
        out.push(ALPHABET[(((input[i] & 0x03) << 4) | (input[i + 1] >> 4)) as usize]);
        out.push(ALPHABET[(((input[i + 1] & 0x0f) << 2) | (input[i + 2] >> 6)) as usize]);
        out.push(ALPHABET[(input[i + 2] & 0x3f) as usize]);
        i += 3;
    }
    if i < input.len() {
        out.push(ALPHABET[(input[i] >> 2) as usize]);
        if i + 1 < input.len() {
            out.push(ALPHABET[(((input[i] & 0x03) << 4) | (input[i + 1] >> 4)) as usize]);
            out.push(ALPHABET[((input[i + 1] & 0x0f) << 2) as usize]);
            out.push(b'=');
        } else {
            out.push(ALPHABET[((input[i] & 0x03) << 4) as usize]);
            out.push(b'=');
            out.push(b'=');
        }
    }
    Some(out)
}

/// `base64_decode` (`base64.c:83-142`): whitespace is skipped, `=` ends the stream, an invalid
/// character or a dangling single value is an error, and so is an output buffer too small.
pub fn base64_decode(input: &[u8], cap: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut quad = [0u8; 4];
    let mut qn = 0usize;
    for &c in input {
        if c == b' ' || c == b'\t' || c == b'\r' || c == b'\n' {
            continue;
        }
        if c == b'=' {
            break;
        }
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        quad[qn] = v;
        qn += 1;
        if qn == 4 {
            if out.len() + 3 > cap {
                return None;
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
            out.push(((quad[1] & 0x0f) << 4) | (quad[2] >> 2));
            out.push(((quad[2] & 0x03) << 6) | quad[3]);
            qn = 0;
        }
    }
    match qn {
        2 => {
            if out.len() + 1 > cap {
                return None;
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
        }
        3 => {
            if out.len() + 2 > cap {
                return None;
            }
            out.push((quad[0] << 2) | (quad[1] >> 4));
            out.push(((quad[1] & 0x0f) << 4) | (quad[2] >> 2));
        }
        1 => return None,
        _ => {}
    }
    Some(out)
}

/// `nntp_decode_header`: RFC 2047 encoded-words to UTF-8. Adjacent encoded words are joined
/// without the separating whitespace. Unknown charsets or malformed words are copied literally.
pub fn decode_header(input: &[u8], cap: usize) -> Option<Vec<u8>> {
    let mut out: Vec<u8> = Vec::new();
    let mut i = 0usize;
    let mut last_decoded = false;
    while i < input.len() {
        if input[i] == b'=' && i + 2 < input.len() && input[i + 1] == b'?' {
            let cs_start = i + 2;
            let mut cs_end = cs_start;
            while cs_end < input.len() && input[cs_end] != b'?' {
                cs_end += 1;
            }
            if cs_end + 3 < input.len() && input[cs_end + 2] == b'?' {
                let cs_n = cs_end - cs_start;
                let enc = input[cs_end + 1];
                let data_start = cs_end + 3;
                let mut data_end = data_start;
                while data_end + 1 < input.len()
                    && !(input[data_end] == b'?' && input[data_end + 1] == b'=')
                {
                    data_end += 1;
                }
                if data_end + 1 < input.len() && cs_n > 0 && cs_n < CHARSET_BUF_LEN {
                    let charset = String::from_utf8_lossy(&input[cs_start..cs_end]).into_owned();
                    let raw = if enc == b'B' || enc == b'b' {
                        base64_decode(&input[data_start..data_end], cap - out.len())
                    } else if enc == b'Q' || enc == b'q' {
                        decode_q(&input[data_start..data_end], cap - out.len())
                    } else {
                        None
                    };
                    if let Some(raw) = raw {
                        match to_utf8(&raw, &charset) {
                            Ok(conv) if out.len() + conv.len() < cap => {
                                out.extend_from_slice(&conv);
                                i = data_end + 2;
                                last_decoded = true;
                                continue;
                            }
                            _ => {
                                // Keep the word literal; the caller still gets valid UTF-8.
                            }
                        }
                    }
                }
            }
        }

        if last_decoded && (input[i] == b' ' || input[i] == b'\t') {
            let mut j = i;
            while j < input.len() && (input[j] == b' ' || input[j] == b'\t') {
                j += 1;
            }
            if j + 1 < input.len() && input[j] == b'=' && input[j + 1] == b'?' {
                i = j;
                continue;
            }
        }
        if out.len() + 1 >= cap {
            return None;
        }
        out.push(input[i]);
        i += 1;
        last_decoded = false;
    }
    Some(out)
}

/// `nntp_content_charset`: the `charset` parameter of a Content-Type value.
pub fn content_charset(ctype: &[u8]) -> Option<String> {
    let mut p = 0usize;
    while p < ctype.len() {
        let boundary =
            p == 0 || ctype[p - 1] == b';' || ctype[p - 1] == b' ' || ctype[p - 1] == b'\t';
        if boundary && p + 7 <= ctype.len() && ctype[p..p + 7].eq_ignore_ascii_case(b"charset") {
            let mut q = p + 7;
            while q < ctype.len() && (ctype[q] == b' ' || ctype[q] == b'\t') {
                q += 1;
            }
            if q >= ctype.len() || ctype[q] != b'=' {
                p += 1;
                continue;
            }
            q += 1;
            while q < ctype.len() && (ctype[q] == b' ' || ctype[q] == b'\t') {
                q += 1;
            }
            let mut out = String::new();
            if q < ctype.len() && ctype[q] == b'"' {
                q += 1;
                while q < ctype.len() && ctype[q] != b'"' {
                    out.push(ctype[q] as char);
                    q += 1;
                }
            } else {
                while q < ctype.len() && ctype[q] != b';' && ctype[q] != b' ' && ctype[q] != b'\t' {
                    out.push(ctype[q] as char);
                    q += 1;
                }
            }
            return if out.is_empty() { None } else { Some(out) };
        }
        p += 1;
    }
    None
}

/// `nntp_parse_date`: RFC 2822 Date to a UTC epoch, numeric offsets honoured; "GMT"/"UT"/a
/// missing zone are UTC.
pub fn parse_date(date: &str) -> Option<i64> {
    // `[Day, ]DD Mon YYYY HH:MM:SS [zone]`
    let rest = match date.find(", ") {
        Some(at) => &date[at + 2..],
        None => date,
    };
    let parts: Vec<&str> = rest.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let mon = match parts[1].to_ascii_lowercase().as_str() {
        "jan" => 1,
        "feb" => 2,
        "mar" => 3,
        "apr" => 4,
        "may" => 5,
        "jun" => 6,
        "jul" => 7,
        "aug" => 8,
        "sep" => 9,
        "oct" => 10,
        "nov" => 11,
        "dec" => 12,
        _ => return None,
    };
    let year: i32 = parts[2].parse().ok()?;
    let hms: Vec<&str> = parts[3].split(':').collect();
    if hms.len() != 3 {
        return None;
    }
    let hh: u32 = hms[0].parse().ok()?;
    let mm: u32 = hms[1].parse().ok()?;
    let ss: u32 = hms[2].parse().ok()?;
    let naive = chrono::NaiveDate::from_ymd_opt(year, mon, day)?.and_hms_opt(hh, mm, ss)?;
    let mut base = naive.and_utc().timestamp();
    if let Some(tz) = parts.get(4) {
        let tb = tz.as_bytes();
        if tb.len() >= 5
            && (tb[0] == b'+' || tb[0] == b'-')
            && tb[1..5].iter().all(|c| c.is_ascii_digit())
        {
            let hh = (tb[1] - b'0') as i64 * 10 + (tb[2] - b'0') as i64;
            let mm = (tb[3] - b'0') as i64 * 10 + (tb[4] - b'0') as i64;
            let mut offset = hh * 3600 + mm * 60;
            if tb[0] == b'-' {
                offset = -offset;
            }
            base -= offset;
        }
    }
    Some(base)
}
