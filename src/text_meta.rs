/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The `<meta>` side-file of a text document — a port of `src/text_meta.c`.
//!
//! Two kinds of reference hang off an article body: the `[article N]` links its text carries,
//! and the files the uploader attached to it (`upload_file.ref_AID`). Both are stored next to the
//! article cache as `var/articles/<cid>.meta`, in the line format `text_meta.c:187-255` writes:
//!
//! ```text
//! META 1
//! L 34
//! A 701 123 6120622e62696e
//! ```
//!
//! `L` rows are article aids and `A` rows are `file_aid size hex(filename)`; the filename is
//! hex-encoded because a name may contain a space, a tab or a newline, and the loader reads one
//! line at a time.
//!
//! # Deviations from C
//!
//! * The fixed arrays (`attachments[64]`, `article_aids[256]`) are [`Vec`]s bounded by the same
//!   [`MAX_ATTACHMENTS`] and [`MAX_ARTICLES`], and the counts are the lengths.
//! * A filename is a [`String`]. C keeps the raw bytes of the column, so a name that is not valid
//!   UTF-8 would survive a C round-trip and arrives here replacement-coded. Every name the daemon
//!   stores comes from a UTF-8 database column.
//! * `text_meta_init(NULL)` is a no-op in C and unrepresentable here; the four `NULL pointer
//!   error` refusals of `:27-30, 64-67, 87-90, 194-198` and `:262-266` are argument types instead.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use crate::lml;

/// `TEXT_META_MAX_ATTACHMENTS` (`include/text_meta.h:17`).
pub const MAX_ATTACHMENTS: usize = 64;
/// `TEXT_META_MAX_ARTICLES` (`include/text_meta.h:18`).
pub const MAX_ARTICLES: usize = 256;
/// `TEXT_META_FILENAME_MAX_LEN` (`include/text_meta.h:19`): the bytes a stored name may hold,
/// the NUL excluded.
pub const FILENAME_MAX_LEN: usize = 255;

/// `TEXT_META_ATTACHMENT` (`include/text_meta.h:22-28`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// `file_aid`: the `upload_file.AID` the download link points at.
    pub file_aid: i32,
    /// `long size`.
    pub size: i64,
    pub filename: String,
}

/// `TEXT_META` (`include/text_meta.h:30-36`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TextMeta {
    pub attachments: Vec<Attachment>,
    pub article_aids: Vec<i32>,
}

impl TextMeta {
    /// `text_meta_init` (`:25`).
    pub fn new() -> Self {
        Self::default()
    }

    /// `text_meta_add_article` (`:35`): `false` is the refusal of a non-positive aid, of a
    /// duplicate and of an already full table.
    fn add_article(&mut self, aid: i32) -> bool {
        if aid <= 0 || self.article_aids.len() >= MAX_ARTICLES {
            return false;
        }
        if self.article_aids.contains(&aid) {
            return false;
        }
        self.article_aids.push(aid);

        true
    }

    /// `text_meta_extract_articles` (`:57`): the number of links this text added. A collector
    /// failure is C's `-1` and its `lml_extract_article_links() error` log line.
    pub fn extract_articles(&mut self, text: &[u8]) -> i32 {
        let aids = lml::extract_article_links(text, MAX_ARTICLES);
        let mut added = 0;
        for aid in aids {
            if self.add_article(aid) {
                added += 1;
            }
        }

        added
    }

    /// `text_meta_add_attachment` (`:83`). The name is cut to [`FILENAME_MAX_LEN`] the way
    /// `strncpy(att->filename, filename, sizeof(att->filename) - 1)` cuts it.
    pub fn add_attachment(&mut self, file_aid: i32, size: i64, filename: &str) -> Result<(), ()> {
        if self.attachments.len() >= MAX_ATTACHMENTS {
            tracing::error!("Too many attachments in text meta, limit {MAX_ATTACHMENTS}");
            return Err(());
        }
        self.attachments.push(Attachment {
            file_aid,
            size,
            filename: crate::board::trunc_bytes(filename, FILENAME_MAX_LEN),
        });

        Ok(())
    }

    /// `text_meta_save` (`:187`): the whole file is written to `<path>.tmp` and renamed over the
    /// target, so a reader never sees a half-written table.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let tmp_path = format!("{}.tmp", path.display());
        let written = self.write_tmp(&tmp_path);
        match written {
            Ok(()) => fs::rename(&tmp_path, path).inspect_err(|_| {
                let _ = fs::remove_file(&tmp_path);
            }),
            // C's `goto error` (`:250-255`): the log names the temporary, and it is removed.
            Err(e) => {
                let _ = fs::remove_file(&tmp_path);
                Err(e)
            }
        }
    }

    fn write_tmp(&self, tmp_path: &str) -> io::Result<()> {
        let mut file = fs::File::create(tmp_path)?;
        let mut buf: Vec<u8> = Vec::new();

        buf.extend_from_slice(b"META 1\n");
        for aid in &self.article_aids {
            buf.extend_from_slice(format!("L {aid}\n").as_bytes());
        }
        for att in &self.attachments {
            let Some(hex) = hex_encode(att.filename.as_bytes()) else {
                tracing::error!("text_meta_save({tmp_path}) error: filename too long");
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "attachment filename does not fit the hex buffer",
                ));
            };
            buf.extend_from_slice(format!("A {} {} {hex}\n", att.file_aid, att.size).as_bytes());
        }

        file.write_all(&buf)
    }

    /// `text_meta_load` (`:257`). `Ok(None)` is C's `-2`: the file is not there, and the caller
    /// decides whether that is an empty table or a missing cache.
    pub fn load(path: &Path) -> io::Result<Option<Self>> {
        let bytes = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };

        let mut meta = Self::new();
        for line in fgets_lines(&bytes, LINE_READ_LEN) {
            match line.first() {
                Some(b'L') => {
                    if let Some(aid) = crate::text::scan_long(&line[1..]) {
                        meta.add_article(aid as i32);
                    }
                }
                Some(b'A') => {
                    let Some(fields) = parse_attachment(&line[1..]) else {
                        continue;
                    };
                    let _ = meta.add_attachment(fields.0, fields.1, &fields.2);
                }
                _ => {}
            }
        }

        Ok(Some(meta))
    }
}

/// `char line[2048]` of `text_meta_load` (`:260`): `fgets` hands back at most this many bytes
/// minus the NUL, and the rest of a longer line arrives as the next read.
const LINE_READ_LEN: usize = 2048;

/// The `fgets` loop: chunks of at most `limit - 1` bytes, each ending at a `\n` when one is
/// inside that window.
fn fgets_lines(bytes: &[u8], limit: usize) -> Vec<&[u8]> {
    let max = limit - 1;
    let mut lines: Vec<&[u8]> = Vec::new();
    let mut start = 0;
    while start < bytes.len() {
        let window = &bytes[start..(start + max).min(bytes.len())];
        let end = match window.iter().position(|b| *b == b'\n') {
            Some(nl) => start + nl + 1,
            None => start + window.len(),
        };
        lines.push(&bytes[start..end]);
        start = end;
    }

    lines
}

/// `text_meta_hex_value` + `text_meta_hex_encode` (`:126`): lower-case hex, and `None` where C
/// returns `-1` because the doubled name would not fit `char hex_filename[2 * 255 + 1]`.
fn hex_encode(src: &[u8]) -> Option<String> {
    if src.len() * 2 > FILENAME_MAX_LEN * 2 {
        return None;
    }
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(src.len() * 2);
    for byte in src {
        out.push(HEX[usize::from(byte >> 4)] as char);
        out.push(HEX[usize::from(byte & 0x0f)] as char);
    }

    Some(out)
}

/// `text_meta_hex_value` (`:108`).
fn hex_value(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// `text_meta_hex_decode` (`:155`): an odd length, a non-hex character, or `src_len / 2 >=
/// FILENAME_MAX_LEN + 1` is C's `-1`.
fn hex_decode(src: &[u8]) -> Option<String> {
    if src.len() % 2 != 0 || src.len() / 2 > FILENAME_MAX_LEN {
        return None;
    }
    let mut bytes: Vec<u8> = Vec::with_capacity(src.len() / 2);
    for pair in src.chunks_exact(2) {
        let hi = hex_value(pair[0])?;
        let lo = hex_value(pair[1])?;
        bytes.push((hi << 4) | lo);
    }

    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// One `A` line (`:292-307`): `%ld %ld %1023s` needs both numbers — the name is optional and
/// decodes to empty — and the hex has to decode, or C drops the row.
fn parse_attachment(line: &[u8]) -> Option<(i32, i64, String)> {
    let fields: Vec<&[u8]> = split_fields(line).take(3).collect();
    if fields.len() < 2 {
        return None;
    }
    let file_aid = crate::text::scan_long(fields[0])?;
    let size = crate::text::scan_long(fields[1])?;
    // A third field the scanner rejects (`parsed < 3`) leaves `hex_filename` at its initial empty
    // string, which decodes to an empty name.
    let hex = fields
        .get(2)
        .map_or(b"".as_slice(), |f| &f[..f.len().min(1023)]);
    let filename = hex_decode(hex)?;

    Some((file_aid as i32, size, filename))
}

/// The fields of one metadata line, split on the `isspace` set `sscanf` skips.
fn split_fields(line: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut rest = line;
    std::iter::from_fn(move || {
        let mut i = 0;
        while matches!(
            rest.get(i),
            Some(b' ') | Some(b'\t') | Some(b'\n') | Some(b'\r') | Some(0x0b) | Some(0x0c)
        ) {
            i += 1;
        }
        rest = &rest[i..];
        if rest.is_empty() {
            return None;
        }
        let end = rest
            .iter()
            .position(|b| matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c))
            .unwrap_or(rest.len());
        let field = &rest[..end];
        rest = &rest[end..];

        Some(field)
    })
}

#[cfg(test)]
#[path = "../tests/test_text_meta.rs"]
mod tests;
