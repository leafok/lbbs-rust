/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2004-2005, 2026-2027 Ling YE <leaflet@leafok.com> */
//! phpBB stored `post_text` → BBCode → LML.
//!
//! Mirrors `utils/phpbb/backend_phpbb_text.c`.
//!
//! * [`post_text_to_bbcode`] — `:1009-1094`: the s9e XML-ish storage drops every tag,
//!   keeps a newline for `<br…>`, and decodes entities.
//! * [`bbcode_to_lml`] — `:1096-1293`: the frame-stack BBCode renderer.
//! * [`text_to_lml`] — `:1295-1324`: the two composed, which is what the loader runs
//!   over `rec->content` (`backend_phpbb_loader.c:402`).
//!
//! # Deviations from C
//!
//! * The C output is cut at the caller's `dst_size` and every intermediate buffer
//!   (`PHPBB_TEXT_TARGET_MAX`/`PHPBB_TEXT_ATTR_MAX` 2048, `:23-27`) is fixed-size;
//!   the port keeps full `String`s, so a conversion that C truncated into its
//!   article-content buffer runs to completion here. Consumers that store the
//!   result into a C-sized destination apply the cap.
//! * A numeric entity for a lone surrogate encodes as U+FFFD on the way out — C
//!   emitted its raw three-byte `phpbb_text_encode_utf8` form (`208-272`) which no
//!   valid UTF-8 reader accepts.

/// `PHPBB_TEXT_FRAME_MAX` (`backend_phpbb_text.c:23`): frames past depth 32 are not
/// pushed at all, and `phpbb_frame_close` can only see the retained ones (`:396-400`).
const FRAME_MAX: usize = 32;

/// `PHPBB_TEXT_TAG_MAX_LEN` (`backend_phpbb_text.c:24`): how far a `[` may search for its `]` (`:887-891`).
const TAG_MAX_LEN: usize = 2048;

#[derive(Clone, Copy, PartialEq, Eq)]
enum FrameKind {
    Normal, // PHPBB_TEXT_FRAME_NORMAL
    Url,    // PHPBB_TEXT_FRAME_URL
    Email,  // PHPBB_TEXT_FRAME_EMAIL
    Quote,  // PHPBB_TEXT_FRAME_QUOTE
}

/// `PHPBB_TEXT_FRAME` (`backend_phpbb_text.c:37-45`).
struct Frame {
    name: String,
    close_lml: String,
    kind: FrameKind,
    open_start: usize,
    content_start: usize,
    target: String,
}

/// `PHPBB_TEXT_CTX` (`backend_phpbb_text.c:47-58`).
struct Ctx {
    dst: Vec<u8>,
    frames: Vec<Frame>,
    quote_depth: usize,
    at_line_start: bool,
    quote_skip_newline: bool,
    quote_skip_space: bool,
}

impl Ctx {
    fn new() -> Self {
        Self {
            dst: Vec::new(),
            frames: Vec::new(),
            quote_depth: 0,
            at_line_start: true,
            quote_skip_newline: false,
            quote_skip_space: false,
        }
    }

    /// `phpbb_text_append_raw_n` (`backend_phpbb_text.c:60-76`): byte-exact, no
    /// quoting logic.
    fn append_raw(&mut self, s: &[u8]) {
        self.dst.extend_from_slice(s);
    }

    /// `phpbb_text_append_quote_prefix` (`backend_phpbb_text.c:78-86`): `quote_depth` copies of `": "`.
    fn append_quote_prefix(&mut self) {
        for _ in 0..self.quote_depth {
            self.append_raw(b": ");
        }
    }

    /// `phpbb_text_append_n` (`backend_phpbb_text.c:88-131`): the only path that honours the quote
    /// skip/prefix state.
    fn append(&mut self, s: &[u8]) {
        for &c in s {
            if self.quote_skip_newline {
                self.quote_skip_newline = false;
                if c == b'\n' {
                    continue;
                }
            }
            if self.quote_skip_space {
                if c == b' ' || c == b'\t' {
                    continue;
                }
                self.quote_skip_space = false;
            }
            if self.at_line_start && self.quote_depth > 0 {
                self.append_quote_prefix();
            }
            if c == b'\n' {
                self.dst.push(c);
                self.at_line_start = true;
            } else {
                self.dst.push(c);
                self.at_line_start = false;
            }
        }
    }

    fn append_str(&mut self, s: &str) {
        self.append(s.as_bytes());
    }

    fn append_char(&mut self, c: u8) {
        self.append(&[c]);
    }

    /// `phpbb_text_append_cp` (`backend_phpbb_text.c:196-202`).
    fn append_cp(&mut self, cp: u32) {
        match char::from_u32(cp) {
            Some(ch) => self.append(ch.encode_utf8(&mut [0u8; 4]).as_bytes()),
            // C encoded surrogates as raw 3-byte sequences (`:177-182`); those are
            // not valid UTF-8, so the port surfaces U+FFFD instead.
            None => self.append("".as_bytes()),
        }
    }

    /// `phpbb_frame_push` (`backend_phpbb_text.c:391-411`): silently dropped at depth 32; `open_start` is
    /// the offset the caller captured before emitting its opening tag, while
    /// `content_start` is the output position now (`:406`).
    fn frame_push(
        &mut self,
        name: &str,
        close_lml: &str,
        kind: FrameKind,
        open_start: usize,
        target: &str,
    ) {
        if self.frames.len() >= FRAME_MAX {
            return;
        }
        self.frames.push(Frame {
            name: name.to_string(),
            close_lml: close_lml.to_string(),
            kind,
            open_start,
            content_start: self.dst.len(),
            target: target.to_string(),
        });
    }

    /// `phpbb_frame_close` (`backend_phpbb_text.c:413-482`): closes the innermost frame with this name,
    /// if any; inner frames above it are dropped like C's shift-out does.
    fn frame_close(&mut self, name: &str) {
        let Some(idx) = self.frames.iter().rposition(|f| f.name == name) else {
            return;
        };
        let frame = self.frames.remove(idx);
        match frame.kind {
            FrameKind::Url | FrameKind::Email => {
                if !frame.close_lml.is_empty() {
                    // C compares the rendered content against the target and, when it
                    // is empty or identical, rewinds to the tag and prints the bare
                    // target instead (`:437-450`).
                    let content = &self.dst[frame.content_start..];
                    if content.is_empty() || content == frame.target.as_bytes() {
                        self.dst.truncate(frame.open_start);
                        self.at_line_start = self.dst.is_empty()
                            || *self.dst.last().expect("non-empty after truncate") == b'\n';
                        self.append_str(&frame.target);
                    } else {
                        self.append_str(&frame.close_lml);
                    }
                }
            }
            FrameKind::Quote => {
                if !self.at_line_start {
                    self.append_raw(b"\n");
                    self.at_line_start = true;
                }
                self.quote_depth = self.quote_depth.saturating_sub(1);
                self.quote_skip_newline = false;
                self.quote_skip_space = true;
            }
            FrameKind::Normal => {
                if !frame.close_lml.is_empty() {
                    self.append_str(&frame.close_lml);
                }
            }
        }
    }

    /// `phpbb_open_simple` (`backend_phpbb_text.c:484-491`).
    fn open_simple(&mut self, name: &str, open_lml: &str, close_lml: &str) {
        let open_start = self.dst.len();
        self.append_str(open_lml);
        self.frame_push(name, close_lml, FrameKind::Normal, open_start, "");
    }
}

/// `phpbb_text_encode_utf8` needs no twin: the port round-trips code points through
/// `char::from_u32` in [`Ctx::append_cp`].

/// `phpbb_text_hex_value` (`backend_phpbb_text.c:204-219`).
fn hex_value(c: u8) -> Option<u32> {
    match c {
        b'0'..=b'9' => Some((c - b'0') as u32),
        b'a'..=b'f' => Some((c - b'a' + 10) as u32),
        b'A'..=b'F' => Some((c - b'A' + 10) as u32),
        _ => None,
    }
}

/// `phpbb_text_parse_entity` (`backend_phpbb_text.c:221-319`): the six named entities, the three apostrophe
/// spellings, `&nbsp;`, and decimal/hex numeric refs bounded to U+10FFFF. Returns the
/// consumed length and the code point.
fn parse_entity(src: &[u8]) -> Option<(usize, u32)> {
    if src.first() != Some(&b'&') {
        return None;
    }
    let named = |lit: &[u8], cp: u32| {
        (src.len() >= lit.len() && &src[..lit.len()] == lit).then_some((lit.len(), cp))
    };
    if let Some(r) = named(b"&amp;", b'&' as u32) {
        return Some(r);
    }
    if let Some(r) = named(b"&lt;", b'<' as u32) {
        return Some(r);
    }
    if let Some(r) = named(b"&gt;", b'>' as u32) {
        return Some(r);
    }
    if let Some(r) = named(b"&quot;", b'"' as u32) {
        return Some(r);
    }
    // C folds the three spellings and sizes them by the third byte (`:254-259`).
    if named(b"&#039;", 0).is_some()
        || named(b"&#39;", 0).is_some()
        || named(b"&apos;", 0).is_some()
    {
        let used = match src.get(2) {
            Some(b'0') => 6,
            Some(b'3') => 5,
            _ => 6,
        };
        return Some((used, '\'' as u32));
    }
    if let Some(r) = named(b"&nbsp;", b' ' as u32) {
        return Some(r);
    }
    if src.get(1) != Some(&b'#') {
        return None;
    }
    let mut i = 2usize;
    let mut base = 10u32;
    if matches!(src.get(i), Some(b'x') | Some(b'X')) {
        base = 16;
        i += 1;
    }
    let mut cp = 0u32;
    let mut digits = 0;
    while i < src.len() && src[i] != b';' {
        let d = if src[i].is_ascii_digit() && base == 10 {
            (src[i] - b'0') as u32
        } else if base == 16 {
            match hex_value(src[i]) {
                Some(d) => d,
                None => break,
            }
        } else {
            break;
        };
        // C's two overflow guards (`backend_phpbb_text.c:298-306`), keeping the digits already read.
        if cp > 0x10ffff / base {
            break;
        }
        cp = cp * base + d;
        if cp > 0x10ffff {
            break;
        }
        digits += 1;
        i += 1;
    }
    (digits > 0 && i < src.len() && src[i] == b';').then_some((i + 1, cp))
}

/// `phpbb_text_decode_into` (`backend_phpbb_text.c:321-354`): entity decode into a buffer, used for tag
/// parameters and image targets. An entity straddling the window's end is copied
/// literally (`used <= len - i`, `:337`).
fn decode_into(src: &[u8], window: std::ops::Range<usize>) -> String {
    let mut out: Vec<u8> = Vec::new();
    let mut i = window.start;
    while i < window.end {
        if src.get(i) == Some(&b'&') {
            if let Some((used, cp)) = parse_entity(&src[i..window.end]) {
                if used <= window.end - i {
                    let mut buf = [0u8; 4];
                    match char::from_u32(cp) {
                        Some(ch) => out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes()),
                        None => out.extend_from_slice("".as_bytes()),
                    }
                    i += used;
                    continue;
                }
            }
        }
        out.push(src[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_space(c: u8) -> bool {
    // isspace() in the C locale (`backend_phpbb_text.c:362`).
    c == b' ' || (0x09..=0x0d).contains(&c)
}

/// `phpbb_text_trim` (`backend_phpbb_text.c:356-377`).
fn trim_space(s: &str) -> &str {
    let start = s.bytes().position(|b| !is_space(b)).unwrap_or(s.len());
    let end = s
        .bytes()
        .rposition(|b| !is_space(b))
        .map(|p| p + 1)
        .unwrap_or(start);
    &s[start..end]
}

/// `phpbb_text_unquote` (`backend_phpbb_text.c:379-389`): matching outer quotes, then trim.
fn unquote(s: &str) -> String {
    let b = s.as_bytes();
    if b.len() >= 2
        && ((b[0] == b'"' && b[b.len() - 1] == b'"') || (b[0] == b'\'' && b[b.len() - 1] == b'\''))
    {
        trim_space(&s[1..s.len() - 1]).to_string()
    } else {
        s.to_string()
    }
}

/// `phpbb_quote_parse_author` (`backend_phpbb_text.c:493-541`): the quoted-or-word prefix of a
/// `[quote=…]` parameter.
fn quote_parse_author(param: &str) -> String {
    let b = param.as_bytes();
    let mut p = b.iter().position(|&c| !is_space(c)).unwrap_or(b.len());
    let mut out: Vec<u8> = Vec::new();
    if let Some(&q @ (b'"' | b'\'')) = b.get(p) {
        p += 1;
        while p < b.len() && b[p] != q {
            if b[p] == b'\\' && p + 1 < b.len() {
                p += 1;
            }
            out.push(b[p]);
            p += 1;
        }
    } else {
        while p < b.len() && !is_space(b[p]) {
            out.push(b[p]);
            p += 1;
        }
    }
    trim_space(&String::from_utf8_lossy(&out)).to_string()
}

/// `phpbb_quote_break_line` (`backend_phpbb_text.c:543-571`): strip this line's trailing blanks and end it.
fn quote_break_line(ctx: &mut Ctx) {
    if ctx.at_line_start {
        return;
    }
    let start = ctx
        .dst
        .iter()
        .rposition(|&b| b == b'\n')
        .map_or(0, |at| at + 1);
    let mut end = ctx.dst.len();
    while end > start && matches!(ctx.dst[end - 1], b' ' | b'\t') {
        end -= 1;
    }
    ctx.dst.truncate(end);
    if end == start {
        ctx.at_line_start = true;
        return;
    }
    ctx.append_raw(b"\n");
    ctx.at_line_start = true;
}

/// `phpbb_open_quote` (`backend_phpbb_text.c:573-600`).
fn open_quote(ctx: &mut Ctx, param: &str) {
    let mut author = quote_parse_author(param);
    if author.is_empty() {
        author = "未知用户".to_string();
    }
    quote_break_line(ctx);
    if ctx.quote_depth > 0 {
        ctx.append_quote_prefix();
    }
    ctx.append_raw(format!("【 在 {author} 的大作中提到: 】\n").as_bytes());
    ctx.at_line_start = true;
    ctx.quote_skip_newline = true;
    ctx.quote_skip_space = false;
    let depth_before = ctx.frames.len();
    // C pushes with close_lml "" at the post-header offset (`:595`).
    let open_start = ctx.dst.len();
    ctx.frame_push("quote", "", FrameKind::Quote, open_start, "");
    if ctx.frames.len() > depth_before {
        ctx.quote_depth += 1;
    }
}

/// `phpbb_color_lookup` (`backend_phpbb_text.c:602-738`): named colours fold onto the LBBS palette, hex
/// colours are matched to the nearest saturated palette entry, and greys/whites are
/// refused (returning no colour).
fn color_lookup(param: &str) -> Option<&'static str> {
    const NAMES: &[(&str, &str)] = &[
        ("red", "red"),
        ("green", "green"),
        ("lime", "green"),
        ("yellow", "yellow"),
        ("blue", "blue"),
        ("navy", "blue"),
        ("magenta", "magenta"),
        ("pink", "magenta"),
        ("fuchsia", "magenta"),
        ("cyan", "cyan"),
        ("aqua", "cyan"),
        ("teal", "cyan"),
        ("black", "black"),
        ("white", ""),
        ("gray", ""),
        ("grey", ""),
    ];
    let value = unquote(trim_space(param)).to_lowercase();
    if value.is_empty() {
        return None;
    }
    if let Some(hex) = value.strip_prefix('#') {
        let h = hex.as_bytes();
        let (r, g, b) = if h.len() == 3 {
            let hs: Option<Vec<u32>> = h.iter().map(|&c| hex_value(c)).collect();
            let hs = hs?;
            (hs[0] * 17, hs[1] * 17, hs[2] * 17)
        } else if h.len() == 6 {
            let vs: Option<Vec<u32>> = h.iter().map(|&c| hex_value(c)).collect();
            let vs = vs?;
            (vs[0] * 16 + vs[1], vs[2] * 16 + vs[3], vs[4] * 16 + vs[5])
        } else {
            return None;
        };
        // Desaturated or near-white colours are refused (`:703-706`).
        let maxc = r.max(g).max(b) as i32;
        let minc = r.min(g).min(b) as i32;
        if maxc - minc < 48 || minc > 200 {
            return None;
        }
        const PALETTE: &[(u32, u32, u32, &str)] = &[
            (255, 0, 0, "red"),
            (0, 255, 0, "green"),
            (255, 255, 0, "yellow"),
            (0, 0, 255, "blue"),
            (255, 0, 255, "magenta"),
            (0, 255, 255, "cyan"),
        ];
        let (_, _, _, name) = PALETTE
            .iter()
            .min_by_key(|(pr, pg, pb, _)| {
                let (dr, dg, db) = (
                    r as i64 - *pr as i64,
                    g as i64 - *pg as i64,
                    b as i64 - *pb as i64,
                );
                dr * dr + dg * dg + db * db
            })
            .expect("palette non-empty");
        // C took the first strict minimum in table order; min_by_key keeps the same
        // tie-break (earliest wins on equal distance).
        return Some(name);
    }
    NAMES
        .iter()
        .find(|(n, _)| *n == value)
        .and_then(|(_, out)| (!out.is_empty()).then_some(*out))
}

/// `phpbb_open_color` (`backend_phpbb_text.c:740-757`).
fn open_color(ctx: &mut Ctx, param: &str) {
    let open_start = ctx.dst.len();
    match color_lookup(param) {
        Some(color) => {
            ctx.append_str(&format!("[color {color}]"));
            ctx.frame_push("color", "[/color]", FrameKind::Normal, open_start, "");
        }
        None => ctx.frame_push("color", "", FrameKind::Normal, open_start, ""),
    }
}

/// `phpbb_open_url` (`backend_phpbb_text.c:759-783`).
fn open_url(ctx: &mut Ctx, param: &str) {
    let target = unquote(trim_space(param));
    let open_start = ctx.dst.len();
    if target.is_empty() {
        ctx.frame_push("url", "", FrameKind::Url, open_start, "");
    } else {
        ctx.append_str(&format!("[url {target}]"));
        ctx.frame_push("url", "[/url]", FrameKind::Url, open_start, &target);
    }
}

/// `phpbb_open_email` (`backend_phpbb_text.c:785-809`).
fn open_email(ctx: &mut Ctx, param: &str) {
    let target = unquote(trim_space(param));
    let open_start = ctx.dst.len();
    if target.is_empty() {
        ctx.frame_push("email", "", FrameKind::Email, open_start, "");
    } else {
        ctx.append_str(&format!("[email {target}]"));
        ctx.frame_push("email", "[/email]", FrameKind::Email, open_start, &target);
    }
}

/// `phpbb_append_bullet` (`backend_phpbb_text.c:811-818`).
fn append_bullet(ctx: &mut Ctx) {
    if !ctx.dst.is_empty() && *ctx.dst.last().expect("non-empty checked") != b'\n' {
        ctx.append_char(b'\n');
    }
    ctx.append_str("- ");
}

/// `phpbb_bbcode_tag_known` (`backend_phpbb_text.c:820-870`).
fn tag_known(name: &str) -> bool {
    [
        "b",
        "bold",
        "i",
        "italic",
        "u",
        "underline",
        "s",
        "strike",
        "url",
        "email",
        "img",
        "quote",
        "color",
        "size",
        "list",
        "*",
        "code",
        "center",
        "left",
        "right",
        "spoiler",
        "hide",
        "media",
        "youtube",
        "flash",
        "attachment",
        "sup",
        "sub",
        "table",
        "tr",
        "td",
        "th",
        "font",
        "plain",
        "nolml",
    ]
    .contains(&name)
}

/// `phpbb_parse_bbcode_tag` (`backend_phpbb_text.c:872-964`): a `[name=param]` head, closing forms
/// included. Returns `(next, name, param, closing)`; `param` arrives entity-decoded
/// and trimmed, and the name is lower-cased.
fn parse_bbcode_tag(src: &[u8], start: usize) -> Option<(usize, String, String, bool)> {
    if src.get(start) != Some(&b'[') {
        return None;
    }
    let p = start + 1;
    // The scan stops at `]`, either newline, or once TAG_MAX_LEN bytes past the
    // bracket are reached (`:886-891`).
    let mut end = p;
    while end < src.len()
        && src[end] != b']'
        && src[end] != b'\n'
        && src[end] != b'\r'
        && end - start <= TAG_MAX_LEN
    {
        end += 1;
    }
    if src.get(end) != Some(&b']') {
        return None;
    }
    let body_len = end - p;
    if body_len == 0 {
        return None;
    }
    let mut pos = 0;
    let closing = src[p] == b'/';
    if closing {
        pos = 1;
        while pos < body_len && is_space(src[p + pos]) {
            pos += 1;
        }
    }
    let mut name: Vec<u8> = Vec::new();
    // C caps the name at 31 chars (`char name[32]`); longer names simply never equal a
    // known tag either way.
    while pos < body_len && name.len() < 31 {
        let c = src[p + pos];
        if c.is_ascii_alphanumeric() || c == b'_' || c == b'*' {
            name.push(c.to_ascii_lowercase());
            pos += 1;
        } else {
            break;
        }
    }
    if name.is_empty() {
        return None;
    }
    let mut param = String::new();
    if !closing && pos < body_len {
        let c = src[p + pos];
        if c == b'=' || is_space(c) {
            while pos < body_len && is_space(src[p + pos]) {
                pos += 1;
            }
            if pos < body_len && src[p + pos] == b'=' {
                pos += 1;
            }
            while pos < body_len && is_space(src[p + pos]) {
                pos += 1;
            }
            if pos < body_len {
                param = trim_space(&decode_into(src, p + pos..p + body_len)).to_string();
            }
        }
    }
    Some((
        end + 1 - start,
        String::from_utf8_lossy(&name).into_owned(),
        param,
        closing,
    ))
}

/// `phpbb_find_ci` (`backend_phpbb_text.c:966-979`): the next `[`-anchored case-insensitive needle.
fn find_ci(src: &[u8], start: usize, needle: &[u8]) -> Option<usize> {
    (start..src.len()).find(|&i| {
        src[i] == b'['
            && i + needle.len() <= src.len()
            && src[i..i + needle.len()].eq_ignore_ascii_case(needle)
    })
}

/// `phpbb_append_plain_range` (`backend_phpbb_text.c:981-1007`): verbatim text with `\r` dropped and
/// entities decoded, routed through the quote-aware appender.
fn append_plain_range(ctx: &mut Ctx, src: &[u8], start: usize, end: usize) {
    let mut i = start;
    while i < end {
        if src[i] == b'\r' {
            i += 1;
            continue;
        }
        if src[i] == b'&' {
            if let Some((used, cp)) = parse_entity(&src[i..end]) {
                if i + used <= end {
                    ctx.append_cp(cp);
                    i += used;
                    continue;
                }
            }
        }
        ctx.append_char(src[i]);
        i += 1;
    }
}

/// `bbs_backend_phpbb_post_text_to_bbcode` (`backend_phpbb_text.c:1009-1094`): every
/// `<tag>` is dropped, but `<br>`, `<br/>`, `<br …>` become one newline (with the
/// source's own line ending swallowed, `:1055-1067`).
pub fn post_text_to_bbcode(src: &str) -> String {
    let b = src.as_bytes();
    let mut ctx = Ctx::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'<' {
            if let Some(gt) = b[i + 1..]
                .iter()
                .position(|&c| c == b'>')
                .map(|at| i + 1 + at)
            {
                let mut tag: Vec<u8> = b[i + 1..gt].to_vec();
                if tag.len() > 31 {
                    tag.truncate(31);
                }
                if !tag.is_empty() && tag[0] == b'/' {
                    tag.remove(0);
                }
                for c in tag.iter_mut() {
                    *c = c.to_ascii_lowercase();
                }
                i = gt + 1;
                if tag.starts_with(b"br") && matches!(tag.get(2), None | Some(b'/') | Some(b' ')) {
                    ctx.append_char(b'\n');
                    if b.get(i) == Some(&b'\r') {
                        i += 1;
                    }
                    if b.get(i) == Some(&b'\n') {
                        i += 1;
                    }
                }
                continue;
            }
        } else if b[i] == b'&' {
            if let Some((used, cp)) = parse_entity(&b[i..]) {
                ctx.append_cp(cp);
                i += used;
                continue;
            }
        } else if b[i] == b'\r' {
            i += 1;
            continue;
        }
        ctx.append_char(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&ctx.dst).into_owned()
}

/// `bbs_backend_phpbb_bbcode_to_lml` (`backend_phpbb_text.c:1096-1293`).
pub fn bbcode_to_lml(src: &str) -> String {
    let b = src.as_bytes();
    let mut ctx = Ctx::new();
    let mut i = 0usize;
    while i < b.len() {
        if b[i] == b'&' {
            if let Some((used, cp)) = parse_entity(&b[i..]) {
                ctx.append_cp(cp);
                i += used;
                continue;
            }
        } else if b[i] == b'\r' {
            i += 1;
            continue;
        } else if b[i] == b'[' {
            if let Some((next, name, param, closing)) = parse_bbcode_tag(b, i) {
                if tag_known(&name) {
                    if closing {
                        match name.as_str() {
                            "b" | "bold" => ctx.frame_close("b"),
                            "i" | "italic" => ctx.frame_close("i"),
                            "u" | "underline" => ctx.frame_close("u"),
                            "quote" => ctx.frame_close("quote"),
                            "color" => ctx.frame_close("color"),
                            "url" => ctx.frame_close("url"),
                            "email" => ctx.frame_close("email"),
                            "s" | "strike" => ctx.frame_close("s"),
                            // `[/list]` only guarantees the list ends on its own line (`:1180-1186`).
                            "list" => {
                                if !ctx.dst.is_empty()
                                    && *ctx.dst.last().expect("non-empty checked") != b'\n'
                                {
                                    ctx.append_char(b'\n');
                                }
                            }
                            // `[/code]` consumed with the open tag (`:1187-1189`).
                            "code" => {}
                            _ => {}
                        }
                        i = i + next;
                        continue;
                    }
                    match name.as_str() {
                        "b" | "bold" => ctx.open_simple("b", "[b]", "[/b]"),
                        "i" | "italic" => ctx.open_simple("i", "[i]", "[/i]"),
                        "u" | "underline" => ctx.open_simple("u", "[u]", "[/u]"),
                        // Strike has no LML form: the frame exists only to swallow `[/s]` (`:1206-1209`).
                        "s" | "strike" => {
                            ctx.frame_push("s", "", FrameKind::Normal, ctx.dst.len(), "")
                        }
                        "quote" => open_quote(&mut ctx, &param),
                        "color" => open_color(&mut ctx, &param),
                        "url" => open_url(&mut ctx, &param),
                        "email" => open_email(&mut ctx, &param),
                        "img" => {
                            i = open_img(&mut ctx, b, i + next, &param);
                            continue;
                        }
                        "code" => {
                            i = open_code(&mut ctx, b, i + next);
                            continue;
                        }
                        "*" => append_bullet(&mut ctx),
                        // `[list]` forces a line break; its body keeps flowing (`:1269-1275`).
                        "list" => {
                            if !ctx.dst.is_empty()
                                && *ctx.dst.last().expect("non-empty checked") != b'\n'
                            {
                                ctx.append_char(b'\n');
                            }
                        }
                        // Known-but-unrendered tags (size, center, sup, …) vanish here as
                        // they do in C: nothing is emitted and no frame is pushed.
                        _ => {}
                    }
                    i = i + next;
                    continue;
                }
                // A well-formed unknown tag is copied verbatim through the quote-aware
                // appender (`:1279-1285`).
                ctx.append(&b[i..i + next]);
                i = i + next;
                continue;
            }
        }
        ctx.append_char(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&ctx.dst).into_owned()
}

/// The `img` branch (`backend_phpbb_text.c:1226-1256`): returns the index after the
/// consumed `[/img]` (or just after the open tag when there is none).
fn open_img(ctx: &mut Ctx, src: &[u8], after_tag: usize, param: &str) -> usize {
    let (inner, next) = if !param.is_empty() {
        (param.to_string(), after_tag)
    } else if let Some(close) = find_ci(src, after_tag, b"[/img]") {
        (
            trim_space(&decode_into(src, after_tag..close)).to_string(),
            close + 6,
        )
    } else {
        (String::new(), after_tag)
    };
    if !inner.is_empty() {
        ctx.append_str("[image ");
        ctx.append_str(&inner);
        ctx.append_char(b']');
    }
    next
}

/// The `code` branch (`backend_phpbb_text.c:1257-1264`): unclosed code swallows the
/// rest of the source, as C's `next = close_pos` does.
fn open_code(ctx: &mut Ctx, src: &[u8], after_tag: usize) -> usize {
    let close = find_ci(src, after_tag, b"[/code]");
    append_plain_range(ctx, src, after_tag, close.unwrap_or(src.len()));
    close.map_or(src.len(), |c| c + 7)
}

/// `bbs_backend_phpbb_text_to_lml` (`backend_phpbb_text.c:1295-1324`).
pub fn text_to_lml(src: &str) -> String {
    bbcode_to_lml(&post_text_to_bbcode(src))
}
