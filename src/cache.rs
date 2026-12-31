/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The article cache — a port of `src/article_cache.c`.
//!
//! The web application owns the `article` table; the terminal server cannot render a body from
//! SQL rows fast enough, so each article is materialised once per display width as
//! `var/articles/<cols>/<cid>`: an LML-rendered body wrapped at that many columns, a generated
//! header and footer, and a byte-offset index of the display lines. Reading the file back gives
//! the pager a random-access line index without any work.
//!
//! The width is one of [`ARTICLE_CACHE_WIDTHS`], and a session picks the largest bucket its
//! terminal fits ([`width_select`]). A bucket that has not been generated yet — a cache tree
//! carried over from before the buckets existed has only the classic files — is answered from
//! the 80-column file with an error in the log ([`load_width`]).
//!
//! The on-disk layout is the raw C struct followed by the data:
//!
//! ```text
//! p_mmap      i64   always 0 on disk (it is a runtime pointer)
//! mmap_len    u64   the file size
//! p_data      i64   always 0 on disk (runtime pointer into the mapping)
//! data_len    u64   the byte length of the data region
//! line_total  i64   the number of display lines
//! line_offsets[line_total + 1]   i64, byte offsets into the data region
//! data        data_len bytes: header, body, footer
//! ```
//!
//! The prefix is native-endian 8-byte words because C `write(2)`s the struct image. The web
//! side does not read these files and the two servers are meant to run on the same host, so
//! native order is the compatible choice.
//!
//! # Deviations from C
//!
//! * The header and footer are cut on a UTF-8 boundary; `snprintf` cuts at an arbitrary byte.
//! * The cache buffer C keeps as a `static` (`content_f`) is a local here, which is what lets
//!   two sessions generate caches at the same time.
//! * A negative `aid` cannot index the footer colour table out of bounds: the modulo is
//!   Euclidean. C reads before the start of the array.
//! * An unreadable cache file is one error here. C splits the `-2`s of `article_cache.c:494-531`
//!   (open, `fstat`, `mmap`, close) from the `-3` of `381-386` (the length inside the file does
//!   not describe it), and both of its callers branch on `< 0` and log one line, so the split
//!   earns no second error type.

use std::fs::OpenOptions;
use std::io::{self, Write};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use crate::board::{Article, Section};
use crate::lml;
use crate::paths::{
    ARTICLE_TITLE_MAX_LEN, FILE_PATH_LEN, MAX_SPLIT_FILE_LINES, NICKNAME_MAX_LEN, USERNAME_MAX_LEN,
};
use crate::text;
use crate::text_meta::{self, TextMeta};

/// `ARTICLE_HEADER_MAX_LEN`: the `snprintf` buffer of the C header.
pub const ARTICLE_HEADER_MAX_LEN: usize = 4096;
/// `ARTICLE_FOOTER_MAX_LEN`: the `snprintf` buffer of the C footer.
pub const ARTICLE_FOOTER_MAX_LEN: usize = 4096;

/// `BBS_article_footer_color[]`, selected by `aid % 7`.
const FOOTER_COLORS: [&str; 7] = [
    "\x1b[31m", "\x1b[32m", "\x1b[33m", "\x1b[34m", "\x1b[35m", "\x1b[36m", "\x1b[37m",
];

/// The fixed fields of `struct article_cache_t` ahead of the offset table, in words.
const PREFIX_WORDS: usize = 5;
const WORD: usize = 8;

/// `ARTICLE_CACHE_WIDTHS` (`article_cache.c:46`, declared at `article_cache.h:36`): the buckets a
/// cache can exist at, each one a directory of its own (`article_cache.h:17-18`). A screen wider
/// than the last bucket reuses it, so the render only ever runs at these three widths.
pub const ARTICLE_CACHE_WIDTHS: [usize; ARTICLE_CACHE_WIDTH_COUNT] = [80, 120, 160];
/// `ARTICLE_CACHE_WIDTH_COUNT`.
pub const ARTICLE_CACHE_WIDTH_COUNT: usize = 3;
/// `ARTICLE_CACHE_WIDTH_DEFAULT`, the bucket every cache tree has.
pub const ARTICLE_CACHE_WIDTH_DEFAULT: usize = 80;

/// `article_cache_width_select`: the largest bucket that fits `cols`, never below the classic
/// 80.
pub fn width_select(cols: usize) -> usize {
    let mut width = ARTICLE_CACHE_WIDTH_DEFAULT;
    for &bucket in &ARTICLE_CACHE_WIDTHS {
        if cols >= bucket {
            width = bucket;
        }
    }
    width
}

/// `article_cache_width_valid`.
fn width_valid(cols: usize) -> bool {
    ARTICLE_CACHE_WIDTHS.contains(&cols)
}

/// `article_cache_path`: `"%s/%d/%d"` into the `FILE_PATH_LEN` buffer. The directory constants
/// carry no trailing separator (`common.c:81-83`) and the separator is the literal C writes;
/// Windows accepts it in its own paths.
pub fn path(cache_dir: &str, cols: usize, cid: i32) -> String {
    let joined = format!("{cache_dir}/{cols}/{cid}");
    joined.chars().take(FILE_PATH_LEN - 1).collect()
}

/// `article_cache_meta_path` (`article_cache.c:93`): `"%s/%d.meta"`, named by the content id
/// so it sits beside the width directories, not inside one.
pub fn meta_path(cache_dir: &str, cid: i32) -> String {
    let joined = format!("{cache_dir}/{cid}.meta");
    joined.chars().take(FILE_PATH_LEN - 1).collect()
}

/// `article_cache_meta_exists` (`:105`): `access(meta_file, F_OK) == 0`.
pub fn meta_exists(cache_dir: &str, cid: i32) -> bool {
    Path::new(&meta_path(cache_dir, cid)).exists()
}

/// `article_cache_generate_meta` (`:115`): a fresh table with only the `[article N]` links the
/// text mentions. Attachments cannot come from the text; the loader fills those in from the
/// database with [`update_meta_attachments`].
pub fn generate_meta(cache_dir: &str, cid: i32, content: &[u8]) -> io::Result<()> {
    let meta_file = meta_path(cache_dir, cid);
    let mut meta = TextMeta::new();
    meta.extract_articles(content);
    meta.save(Path::new(&meta_file)).inspect_err(|_| {
        tracing::error!("text_meta_save({meta_file}) error");
    })
}

/// `article_cache_update_meta_attachments` (`:134`): replace the attachment list of the
/// table, creating the file when it is missing unless there is nothing to store.
pub fn update_meta_attachments(
    cache_dir: &str,
    article: &Article,
    attachments: &[text_meta::Attachment],
) -> io::Result<()> {
    let meta_file = meta_path(cache_dir, article.cid);
    let path = Path::new(&meta_file);

    let mut meta = match TextMeta::load(path)? {
        Some(meta) => meta,
        None if attachments.is_empty() => return Ok(()),
        None => TextMeta::new(),
    };

    meta.attachments.clear();
    for att in attachments {
        if meta
            .add_attachment(att.file_aid, att.size, &att.filename)
            .is_err()
        {
            tracing::error!("text_meta_add_attachment(aid={}) error", article.aid);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "attachment table is full",
            ));
        }
    }

    meta.save(path).inspect_err(|_| {
        tracing::error!("text_meta_save({meta_file}) error");
    })
}

/// `article_cache_load_meta` (`:197`): `Ok(None)` is C's `-2`, no file yet.
pub fn load_meta(cache_dir: &str, cid: i32) -> io::Result<Option<TextMeta>> {
    TextMeta::load(Path::new(&meta_path(cache_dir, cid)))
}

/// `article_cache_mkdir`: `"%s/%d"` with mode 0750, an existing directory answered as success.
fn mkdir(cache_dir: &str, cols: usize) -> io::Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::DirBuilderExt;

    // The `mut` is only used where there is a mode to set, so the Windows build must not be told
    // otherwise by an attribute that disappears with the statement it sat on.
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o750);
    match builder.create(format!("{cache_dir}/{cols}")) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(err),
    }
}

fn field(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// `str_sub_dt` of `article_cache.c:320-332`: the date, the literal `UTC` and the colon form of
/// the numeric zone (`text::tz_colon`, C's `str_tz_colon`). Until v1.14 this came from the
/// locale's `%c %Z` (`Sun Aug 31 03:41:55 2003 CST`); now both sides of the layout are numeric
/// and `chrono` renders the same string on every platform.
fn submission_time(sub_dt: i64) -> String {
    use chrono::TimeZone;

    let Some(when) = chrono::Local.timestamp_opt(sub_dt, 0).single() else {
        return String::new();
    };

    format!(
        "{} UTC {}",
        when.format("%Y-%m-%d %H:%M:%S"),
        text::tz_colon(&when.format("%z").to_string())
    )
}

/// The `发布者:` block, cut to the C buffer and then to the display-line limit by the caller.
fn header(article: &Article, section: &Section, bbs_name: &str, sub_dt: &str) -> Vec<u8> {
    let text = format!(
        "发布者: {} ({}), 版块: {} ({})\n标  题: {}\n发布于: {} ({})\n\n",
        field(&article.username, USERNAME_MAX_LEN),
        field(&article.nickname, NICKNAME_MAX_LEN),
        section.sname,
        section.stitle,
        field(&article.title, ARTICLE_TITLE_MAX_LEN),
        bbs_name,
        sub_dt,
    );
    // `snprintf` keeps the last byte of the buffer for the NUL.
    truncate_bytes(text.as_bytes(), ARTICLE_HEADER_MAX_LEN - 1)
}

/// The `--` signature line.
fn footer(article: &Article, bbs_name: &str, bbs_server: &str, sub_ip: &str) -> Vec<u8> {
    let color = FOOTER_COLORS[article.aid.rem_euclid(FOOTER_COLORS.len() as i32) as usize];
    let text = format!(
        "\n--\n{color}※ 来源: {} https://{} [FROM: {}]\x1b[m\n\n",
        bbs_name, bbs_server, sub_ip
    );
    truncate_bytes(text.as_bytes(), ARTICLE_FOOTER_MAX_LEN - 1)
}

fn truncate_bytes(bytes: &[u8], max: usize) -> Vec<u8> {
    if bytes.len() <= max {
        return bytes.to_vec();
    }
    let mut end = max;
    while end > 0 && bytes[end] & 0xc0 == 0x80 {
        end -= 1;
    }
    bytes[..end].to_vec()
}

/// `article_cache_generate`: the classic 80-column bucket. `Ok(false)` is the C early return —
/// the text of a content id never changes, so a cache that is already there is the document the
/// caller would write.
///
/// Wrapped lines are measured in [`crate::text::WIDTH_MODE_WIDEST`], as C now insists:
/// `article_cache.c:360-365` refuses a generator whose `UTF8_fixed_width` is not the widest mode,
/// because the file outlives the process that wrote it and a narrower measure would let a stored
/// line run past a wider reader's screen.
pub fn generate(
    cache_dir: &str,
    bbs_name: &str,
    bbs_server: &str,
    article: &Article,
    section: &Section,
    content: &[u8],
    sub_ip: &str,
) -> io::Result<bool> {
    generate_width(
        cache_dir,
        bbs_name,
        bbs_server,
        article,
        section,
        content,
        sub_ip,
        ARTICLE_CACHE_WIDTH_DEFAULT,
    )
}

/// `article_cache_generate_width`: one bucket. `cols` trails the arguments because it trails
/// C's, where `fixed` is not an argument at all.
pub fn generate_width(
    cache_dir: &str,
    bbs_name: &str,
    bbs_server: &str,
    article: &Article,
    section: &Section,
    content: &[u8],
    sub_ip: &str,
    cols: usize,
) -> io::Result<bool> {
    if !width_valid(cols) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid article cache width {cols}"),
        ));
    }

    let data_file = path(cache_dir, cols, article.cid);
    mkdir(cache_dir, cols)?;

    if Path::new(&data_file).exists() {
        // A cache file written before the metadata companion existed, or by a run that stopped
        // between the two writes, gets the table now so every reader can load it (`:301-306`).
        if !meta_exists(cache_dir, article.cid)
            && let Err(e) = generate_meta(cache_dir, article.cid, content)
        {
            tracing::error!(
                "article_cache_generate_meta(aid={}, cid={}) error: {e}",
                article.aid,
                article.cid
            );
            return Err(e);
        }
        return Ok(false);
    }

    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    // The mode C passes to `open`, which has no Windows counterpart; the ACL a fresh file
    // inherits from its directory stands in for it there.
    #[cfg(unix)]
    options.mode(0o640);
    let mut file = options.open(&data_file)?;

    let mut header = header(article, section, bbs_name, &submission_time(article.sub_dt));
    let mut footer = footer(article, bbs_name, bbs_server, sub_ip);
    // The render measures with the same mode as the splits below: C reaches for the
    // `UTF8_fixed_width` global here too, which `article_cache.c:360-365` has just insisted is
    // the widest one.
    let body = lml::render(
        content,
        lml::ARTICLE_CONTENT_MAX_LEN,
        cols as i64,
        false,
        crate::text::WIDTH_MODE_WIDEST,
    );

    // The offset table is filled the way C fills `cache.line_offsets`: the header split owns
    // indices `0..=header_lines`, the body split is written over it from `header_lines`, and
    // the footer overwrites the last of those again. Each part re-bases its own relative
    // offsets, and a part whose final offset falls short of its length was wrapped away.
    //
    // C hands `split_data_lines` the number of *slots* in that table and stops one line before
    // it fills them (`str_process.c:345`), so the port asks for one line fewer than the table
    // has places. A post that long is rare, but it decides how many bytes the body keeps:
    // 65535 lines here, exactly as in a file the C loader wrote.
    let header_lines = text::split_data_lines(
        &header,
        cols,
        true,
        crate::text::WIDTH_MODE_WIDEST,
        MAX_SPLIT_FILE_LINES - 1,
    );
    if let Some(&cut) = header_lines.offsets.get(header_lines.count()) {
        header.truncate(cut as usize);
    }
    let header_len = header.len();

    let body_lines = text::split_data_lines(
        &body,
        cols + 1,
        true,
        crate::text::WIDTH_MODE_WIDEST,
        (MAX_SPLIT_FILE_LINES - 1).saturating_sub(header_lines.count()),
    );
    // C compares the rendered length with the last offset and keeps the smaller of the two,
    // which is what cuts a body that does not fit in the offset table.
    let body_end = header_len + body_lines.offsets[body_lines.count()] as usize;

    let mut line_offsets: Vec<i64> =
        Vec::with_capacity(header_lines.count() + body_lines.count() + 1);
    line_offsets.extend(header_lines.offsets.iter().map(|&o| o as i64));
    line_offsets.extend(
        body_lines
            .offsets
            .iter()
            .skip(1)
            .map(|&o| (header_len + o as usize) as i64),
    );
    let line_total = header_lines.count() + body_lines.count();

    let footer_lines = text::split_data_lines(
        &footer,
        cols,
        true,
        crate::text::WIDTH_MODE_WIDEST,
        (MAX_SPLIT_FILE_LINES - 1).saturating_sub(line_total),
    );
    if let Some(&cut) = footer_lines.offsets.get(footer_lines.count()) {
        footer.truncate(cut as usize);
    }
    line_offsets.extend(
        footer_lines
            .offsets
            .iter()
            .skip(1)
            .map(|&o| (body_end + o as usize) as i64),
    );

    let line_total = line_total + footer_lines.count();
    let data_len = body_end + footer.len();
    // `sizeof(cache) - sizeof(long) * (MAX_SPLIT_FILE_LINES - line_total - 1) + data_len`
    let mmap_len = (PREFIX_WORDS + line_total + 1) * WORD + data_len;

    let mut prefix = Vec::with_capacity(mmap_len - data_len);
    prefix.extend_from_slice(&0u64.to_ne_bytes()); // p_mmap
    prefix.extend_from_slice(&(mmap_len as u64).to_ne_bytes());
    prefix.extend_from_slice(&0u64.to_ne_bytes()); // p_data
    prefix.extend_from_slice(&(data_len as u64).to_ne_bytes());
    prefix.extend_from_slice(&(line_total as i64).to_ne_bytes());
    for offset in &line_offsets {
        prefix.extend_from_slice(&offset.to_ne_bytes());
    }

    file.write_all(&prefix)?;
    file.write_all(&header)?;
    file.write_all(&body[..body_end - header_len])?;
    file.write_all(&footer)?;
    file.flush()?;

    if !meta_exists(cache_dir, article.cid)
        && let Err(e) = generate_meta(cache_dir, article.cid, content)
    {
        tracing::error!(
            "article_cache_generate_meta(aid={}, cid={}) error: {e}",
            article.aid,
            article.cid
        );
        return Err(e);
    }

    Ok(true)
}

/// `article_cache_generate_all`: every bucket, the first failure ending the run. The run's
/// `Ok` reports whether any bucket was written, which is what the loader counts as a rendered
/// post — C's `0` does not distinguish the two.
pub fn generate_all(
    cache_dir: &str,
    bbs_name: &str,
    bbs_server: &str,
    article: &Article,
    section: &Section,
    content: &[u8],
    sub_ip: &str,
) -> io::Result<bool> {
    let mut wrote = false;
    for cols in ARTICLE_CACHE_WIDTHS {
        match generate_width(
            cache_dir, bbs_name, bbs_server, article, section, content, sub_ip, cols,
        ) {
            Ok(generated) => wrote |= generated,
            Err(err) => {
                tracing::error!("article_cache_generate_width(cols={cols}) error: {err}");
                return Err(err);
            }
        }
    }
    Ok(wrote)
}

/// A cache file read into memory: `ARTICLE_CACHE` plus the mapping it points into.
pub struct Cached {
    pub mmap_len: usize,
    pub data_len: usize,
    pub line_total: usize,
    /// `line_offsets`: `line_total + 1` byte offsets into [`Cached::data`].
    pub line_offsets: Vec<i64>,
    /// `p_data`: header, body and footer.
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Cached {
    /// The body of an article is not something a test failure should print whole.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Cached")
            .field("mmap_len", &self.mmap_len)
            .field("data_len", &self.data_len)
            .field("line_total", &self.line_total)
            .finish_non_exhaustive()
    }
}

impl Cached {
    /// The offset index in the shape [`text::Wrapped`] wants, for `screen::display_data`.
    pub fn wrapped(&self, width: impl Into<text::WidthMode>) -> text::Wrapped {
        let width = width.into();
        let offsets: Vec<u64> = self.line_offsets.iter().map(|&o| o as u64).collect();
        let widths = (0..self.line_total)
            .map(|i| {
                let start = (self.line_offsets[i] as usize).min(self.data.len());
                let end = (self.line_offsets[i + 1] as usize).min(self.data.len());
                text::display_width(&self.data[start..end], true, width) as u32
            })
            .collect();
        text::Wrapped { offsets, widths }
    }
}

/// `article_cache_load`: the classic 80-column bucket.
pub fn load(cache_dir: &str, cid: i32) -> io::Result<Option<Cached>> {
    load_width(cache_dir, cid, ARTICLE_CACHE_WIDTH_DEFAULT)
}

/// `article_cache_load_width`. `Ok(None)` means the cache file is not there yet — C's `-2` out
/// of `open(2)` (`article_cache.c:494-507`), and the caller's cue to generate it. A file that
/// is there but is not a cache is an error: C's other `-2`s join its `-3`s in the one arm every
/// caller takes (`menu_proc.c:298-303`, `section_list_display.c:691-695`).
///
/// A bucket that is missing falls back to the classic file, which is what a cache tree carried
/// over from before the buckets existed has, and logs C's debug line once the fallback loaded.
pub fn load_width(cache_dir: &str, cid: i32, cols: usize) -> io::Result<Option<Cached>> {
    if !width_valid(cols) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("Invalid article cache width {cols}"),
        ));
    }

    let first = load_file(&path(cache_dir, cols, cid));

    // `-2` is "no file or no mapping": not there, unreadable, or a file of no bytes. `-3`
    // (`InvalidData`) is a file that maps but does not describe itself, and C does not fall
    // back for it.
    let missed = match &first {
        Ok(None) => true,
        Err(err) => err.kind() != io::ErrorKind::InvalidData,
        Ok(Some(_)) => false,
    };
    if !missed || cols == ARTICLE_CACHE_WIDTH_DEFAULT {
        return first;
    }

    let fallback = load_file(&path(cache_dir, ARTICLE_CACHE_WIDTH_DEFAULT, cid));
    if let Ok(Some(_)) = fallback {
        tracing::debug!(
            "Cache of cid={cid} for {cols} columns missing, falling back to \
             {ARTICLE_CACHE_WIDTH_DEFAULT} columns"
        );
    }
    fallback
}

/// `article_cache_load_file`: the open, the mapping and the length checks of C, with the path
/// named in every message.
fn load_file(data_file: &str) -> io::Result<Option<Cached>> {
    let bytes = match std::fs::read(data_file) {
        Ok(bytes) => bytes,
        // A cache that is not generated yet is a normal miss, not an error: a wider bucket is
        // probed before it exists and the loader fills it in later (`article_cache.c:496-507`).
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            tracing::debug!(
                "open({data_file}) error ({})",
                err.raw_os_error().unwrap_or_default()
            );
            return Ok(None);
        }
        Err(err) => {
            tracing::error!(
                "open({data_file}) error ({})",
                err.raw_os_error().unwrap_or_default()
            );
            return Err(err);
        }
    };

    if bytes.len() < PREFIX_WORDS * WORD {
        return Err(invalid(data_file, "shorter than the struct prefix"));
    }

    let word = |i: usize| i64::from_ne_bytes(bytes[i * WORD..i * WORD + WORD].try_into().unwrap());
    let mmap_len = word(1);
    let data_len = word(3);
    let line_total = word(4);

    if mmap_len != bytes.len() as i64 {
        // `article_cache.c:533-538` (`29eb758`), which is what catches a file truncated by a crash
        // mid-write. Until that commit C named the caller's struct in the message, which is the
        // value this fills a few lines later, so both `%ld`s could print the same number; the
        // length read from the mapping is the one this prints.
        return Err(invalid(
            data_file,
            &format!("inconsistent mmap len, {mmap_len} != {}", bytes.len()),
        ));
    }
    let line_total = usize::try_from(line_total).unwrap_or(usize::MAX);
    let prefix_len = (PREFIX_WORDS + line_total + 1)
        .checked_mul(WORD)
        .filter(|len| (PREFIX_WORDS * WORD..=bytes.len()).contains(len))
        .ok_or_else(|| invalid(data_file, "offset table does not fit"))?;
    let data_len = usize::try_from(data_len)
        .ok()
        .filter(|len| *len == bytes.len() - prefix_len)
        .ok_or_else(|| invalid(data_file, "data length disagrees with the file size"))?;

    let line_offsets = bytes[(PREFIX_WORDS * WORD)..prefix_len]
        .chunks_exact(WORD)
        .map(|w| i64::from_ne_bytes(w.try_into().unwrap()))
        .collect();

    Ok(Some(Cached {
        mmap_len: mmap_len as usize,
        data_len,
        line_total,
        line_offsets,
        data: bytes[prefix_len..prefix_len + data_len].to_vec(),
    }))
}

fn invalid(file: &str, why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{file}: {why}"))
}

#[cfg(test)]
#[path = "../tests/test_cache.rs"]
mod tests;
