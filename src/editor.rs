/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The full-screen text editor, ported from `src/editor.c`.
//!
//! C keeps two views of the same text: the *data lines* it edits in place and the *display
//! lines* those bytes wrap into at the terminal width the text was loaded at. A display line is
//! a slice of a data line, so every edit re-splits the line it touched and slides the display
//! array behind it. Rust owns its buffers, so [`EditorData`] holds the data lines as byte
//! vectors and the wrap of each one beside it; the display-line numbering [`editor_display`]
//! works in is derived from the two, and an edit re-wraps only the line it changed
//! ([`EditorData::recount_line`])
//! instead of the whole document: re-splitting every line after every character made a pasted
//! article quadratic in its size, while C only re-splits the line it touched (`582-583`).
//! [`EditorData::recount`] is what loading does, and what an edit falls back to where the
//! display-line cap makes the lines depend on each other. Everything the screen half of C reads
//! — `display_line_lengths`, `display_line_widths`, the `split_line` that turns a column into an
//! offset — has a method here that returns the same number.
//!
//! A data line is the text up to and including its `'\n'`; only the last one may lack it, and
//! [`EditorData::load`] adds an empty line after a buffer that ends with one, which is what
//! makes the cursor land on a blank row after the last line of an existing post.
//!
//! # Deviations from C
//!
//! * The two memory pools (`editor_memory_pool_init`, `59-97`) are gone. What they bought
//!   was a fixed 1024-byte stride per line, and C keeps that stride honest in three places the
//!   port has no counterpart for: a loaded line leaves two bytes of its block free for the
//!   line feed and terminator an insert at its end writes (`132-136`), cleanup releases every
//!   block a logical line longer than one block spans (`331-341`), and a load that runs out of
//!   blocks publishes the rows it filled before it cleans up (`156-158`). All three are
//!   properties of the packing, not of the text.
//! * Since `dd5b5d1` the loader itself breaks a text line that no longer fits a block at each
//!   boundary, leaving a `'\n'` behind where it cut (`115-126`, `138-149`), so a line that
//!   ends on a line feed is already several data lines by the time C edits it;
//!   `break_over_long_lines` makes the same cut in [`EditorData::load`]. The bytes saved agree,
//!   and so do the rows, because a load re-splits the whole text on both sides. What differs is
//!   a line that ends without a line feed — only the unterminated tail of a loaded article can
//!   be one — which stays a single entry here where C spans several blocks, where
//!   `len_data_line` counts within the block of the cursor only (`is_data_line_end`,
//!   `369-389`, and `719-745`), so the split and merge guards measure that one document
//!   differently.
//! * C moves the cursor to the display line it re-wrote and returns it (`861-866`). The port's
//!   rows are slices of a buffer it owns, so the cursor is already on the row the edit left.
//! * The cap on display lines is applied the way C applies it: [`EditorData::load`] drops what
//!   does not fit in the [`MAX_EDITOR_DATA_LINES`] entries of its array (`:103, :89`) and an edit
//!   into a document that already fills it loses the text that needs a row the array has not
//!   got (`620-642`, `694-706`). One case is not reproduced: a deletion that joins the last
//!   line of a full array leaves C with one row more than the document has — a tail entry it
//!   no longer maintains, which paints blank where the port paints the row that is really
//!   there. The saved bytes agree either way.
//! * `684-691`, which moves the cursor to the next display line when an insert ran past the
//!   end of the current one, is kept; it is what makes typing at the end of a line feel like
//!   the text is pushing the cursor along.
//! * C maintains its display array as it edits, and the maintenance disagrees with the loader
//!   in one case: an Enter that ends a row already as wide as the wrap width glues that row's
//!   `'\n'` to the row itself (`503-505`, `548-550` set it to one byte longer and re-split
//!   only the text behind the cursor), while [`crate::text::split_data_lines`], what
//!   [`EditorData::recount`] runs over, gives that newline a row of its own. [`EditorData::insert`] follows the edit:
//!   [`EditorData::glue_row_line_feed`] folds the line feed back into the row the cursor stood
//!   on, so the cursor drops one row and the screen shows what C shows. The array is
//!   history-dependent on both sides — the same bytes reloaded gain that row back.

use std::time::{Duration, Instant};

use crate::backend;
use crate::config::Backend;
use crate::lml;
use crate::paths::{
    DATA_EDITOR_HELP, DATA_READER_HELP, MAX_SPLIT_FILE_LINES, MAX_USER_IDLE_TIME, TAB_SIZE,
    VAR_EDIT_TEMP_DIR,
};
use crate::screen;
use crate::session::{self, Session};
use crate::term::key::{
    BACKSPACE, CR, KEY_CTRL_DOWN, KEY_CTRL_LEFT, KEY_CTRL_RIGHT, KEY_CTRL_UP, KEY_DEL, KEY_DOWN,
    KEY_END, KEY_ESC, KEY_F1, KEY_F5, KEY_HOME, KEY_INS, KEY_LEFT, KEY_NULL, KEY_PGDN, KEY_PGUP,
    KEY_RIGHT, KEY_TAB, KEY_TIMEOUT, KEY_UP,
};
use crate::term::{KEY_RESIZE, SCREEN_COLS_MAX, SCREEN_COLS_MIN, Terminal};
use crate::text;

/// `MAX_EDITOR_DATA_LINES` (`include/editor.h:16`, and the comment `2f1a58b` added): the cap on
/// *display* lines, not on lines of text — a line longer than the screen width consumes one entry per
/// wrapped row.
pub const MAX_EDITOR_DATA_LINES: usize = 65536;

/// `MAX_EDITOR_DATA_LINE_LENGTH` (`include/editor.h:18`): the bytes one text line may hold,
/// its `'\n'` included. Growing past it forces a hard break (`editor.c:563`, `547`).
pub const MAX_EDITOR_DATA_LINE_LENGTH: usize = 1024;

/// `Ctrl(C)` (`include/io.h:89`), the control keys of the C switch.
const fn ctrl(ch: u8) -> u32 {
    (ch & 0x1f) as u32
}

const KEY_CTRL_W: u32 = ctrl(b'W');
const KEY_CTRL_X: u32 = ctrl(b'X');
const KEY_CTRL_S: u32 = ctrl(b'S');
const KEY_CTRL_E: u32 = ctrl(b'E');
const KEY_CTRL_T: u32 = ctrl(b'T');
const KEY_CTRL_B: u32 = ctrl(b'B');
const KEY_CTRL_K: u32 = ctrl(b'K');
const KEY_CTRL_Y: u32 = ctrl(b'Y');
const KEY_CTRL_Q: u32 = ctrl(b'Q');

/// `EDITOR_ESC_DISPLAY_STR` (`:81`): an escape byte in the text is shown as a green `*`, and
/// stays an escape byte in the saved body.
const ESC_DISPLAY_STR: &[u8] = b"\x1b[32m*\x1b[m";

/// `enum _editor_esc_t` (`:37-46`): the ESC commands this editor handles. `F` and `B` ask for
/// the colour of the text to follow, `R` restores the default, `E` is the refusal of a bad
/// answer; the value is the letter the escaped key carries.
const ESC_NONE: u32 = 0;
const ESC_FG: u32 = 'F' as u32;
const ESC_BG: u32 = 'B' as u32;
const ESC_PREVIEW: u32 = 'P' as u32;
const ESC_BLOCK_BEGIN: u32 = 'H' as u32;
const ESC_BLOCK_END: u32 = 'T' as u32;
const ESC_BLOCK_CLEAR: u32 = 'K' as u32;
const ESC_BLOCK_COPY: u32 = 'C' as u32;
const ESC_BLOCK_DELETE: u32 = 'D' as u32;
const ESC_BLOCK_PASTE: u32 = 'V' as u32;
const ESC_ERR: u32 = 'E' as u32;

/// `EDITOR_CLIP_MAX_LEN` (`editor.c:42-43`): one copied block, and the keyboard queue a paste
/// is fed through.
const EDITOR_CLIP_MAX_LEN: usize = 64 * 1024;

/// The block highlight (`b13046e`): reverse video for the marked bytes, and the attribute off
/// again after them. `27m` only clears reverse, so the text's own colours stay as they were.
const REVERSE_VIDEO_ON: &[u8] = b"\x1b[7m";
const REVERSE_VIDEO_OFF: &[u8] = b"\x1b[27m";

/// `enum _editor_esc_action_t` (`65-78`): what the key loop is to do with a key the ESC
/// handling has seen.
#[derive(Debug, PartialEq, Eq)]
enum EscAction {
    /// The key is no ESC input: handle it as a normal key.
    Continue,
    /// A question or its refusal changed: redraw the status row.
    Redraw,
    /// The key belongs to no ESC command: throw it away.
    Swallow,
    /// Show the preview now, then repaint the editor behind it.
    RunPreview,
    /// Run a block command, then repaint the text area.
    RunBlock,
}

/// One display row: which data line it comes from, and `split_line`'s byte and cell counts inside
/// it. C's `p_display_lines[]` holds the bytes of the row itself, so its index is the only
/// coordinate it needs; the port keeps the text in per-line buffers and therefore carries the line
/// along with the row, which is what makes an index a lookup instead of a scan.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Row {
    /// The data line this row shows.
    line: usize,
    /// Byte offset inside that data line.
    start: usize,
    /// Bytes in this display line, its `'\n'` included.
    len: usize,
    /// Cells in this display line, the `'\n'` charged one of them.
    width: usize,
}

/// `editor_data_insert`'s and `editor_data_delete`'s negative return: the document holds
/// [`MAX_EDITOR_DATA_LINES`] display lines and cannot grow.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OverLines;

/// `EDITOR_DATA`.
#[derive(Debug, Clone)]
pub struct EditorData {
    /// The width the display lines are wrapped at: `screen_cols` when the document was
    /// loaded or last re-split.
    cols: usize,
    /// The session's width mode (`UTF8_fixed_width` and `UTF8_gbk_output` in C).
    width: text::WidthMode,
    /// The data lines, `'\n'` included at the end of every line but the last.
    lines: Vec<Vec<u8>>,
    /// The display rows, in document order and sorted by data line: C's flat
    /// `p_display_lines[]` with the line number each row came from kept alongside it.
    rows: Vec<Row>,
    /// `static time_t reach_report_tm` (`editor.c:574`, named `limit_report_tm` until `2f1a58b`):
    /// the second the full-array refusal was last reported. C's is process-wide; the paste that
    /// meets it is confined to one document here.
    reach_report: Option<Instant>,
    /// `static time_t trunc_report_tm` (`editor.c:547`): the second the dropped re-split tail was
    /// last reported. Its own clock because the refusal above and the clamp below each keep one too,
    /// and one clock for two events lets whichever spoke first swallow the other.
    trunc_report: Option<Instant>,
    /// `static time_t clamp_report_tm` (`editor.c:763`): the second the last row's cut bytes were
    /// last reported.
    clamp_report: Option<Instant>,
}

impl EditorData {
    /// `editor_data_load_into` (`editor.c:129-227`).
    ///
    /// C wraps the whole buffer and packs the display lines back into 1024-byte data lines;
    /// the partition is the same as splitting the buffer after each `'\n'`, except that a
    /// buffer ending in a newline gets one more, empty, data line — the display line the C
    /// `do/while` produces after the last `'\n'` becomes its data line during packing
    /// (`134-164`).
    pub fn load(data: &[u8], width: impl Into<text::WidthMode>, cols: usize) -> EditorData {
        let width = width.into();
        // `:103, :89`: the wrap is computed into an array of [`MAX_EDITOR_DATA_LINES`] display
        // lines and only what fits in it is packed into data lines (`128-192`), so the text
        // past the cap is not merely hidden — it is not in the editor, and a `'\n'` left as the
        // array's last byte is trimmed off it (`183-190`).
        let wrapped = text::split_data_lines(data, cols, false, width, MAX_EDITOR_DATA_LINES);
        let rows = wrapped.count();
        let mut end = wrapped.offsets[rows] as usize;
        // C's `183-190` trims the `'\n'` off the array's last display line, which only bites
        // when the last row that fits in the cap is a terminated one: a buffer that ends in a
        // `'\n'` keeps its empty row after it, and that row has nothing to trim.
        if wrapped.offsets[rows] > wrapped.offsets[rows - 1] && data[..end].ends_with(b"\n") {
            end -= 1;
        }
        let data = &data[..end];

        let mut lines: Vec<Vec<u8>> = data
            .split_inclusive(|b| *b == b'\n')
            .map(|line| line.to_vec())
            .collect();
        if data.last() == Some(&b'\n') {
            lines.push(Vec::new());
        }
        if lines.is_empty() {
            lines.push(Vec::new());
        }

        // `:199-206`, tab to single space: the editor has no tab stops of its own, and a
        // typed tab already expands on the way in (`editor_display`).
        for line in lines.iter_mut() {
            for byte in line.iter_mut() {
                if *byte == b'\t' {
                    *byte = b' ';
                }
            }
        }

        // `:113-124, :115-126` (`dd5b5d1`): the loader packs display rows into data lines of
        // [`MAX_EDITOR_DATA_LINE_LENGTH`] bytes, and where a row no longer fits it leaves a line
        // feed behind in the data line it is finishing. Only up to the last row that already ends
        // on one: the tail of a buffer that has no line feed of its own keeps its boundaries
        // empty. The injected bytes are part of the document from then on, saved with it.
        let lines = break_over_long_lines(lines, cols, width);

        let mut this = EditorData {
            cols,
            width,
            lines,
            rows: Vec::new(),
            reach_report: None,
            trunc_report: None,
            clamp_report: None,
        };
        this.recount();
        this
    }

    /// `editor_data_reload` (`:252-350`): re-split the same text at another width.
    ///
    /// C saves the text into a buffer, drops the display lines, loads at `cols`, and on a
    /// failed load restores the old width. A `Vec`-backed load cannot fail, so neither
    /// restore path has a cause here — `-2`, the text lost, included; `false` is C's
    /// "nothing to do": a width outside the grid, or the one the lines already have.
    pub fn reload(&mut self, cols: usize) -> bool {
        if !(SCREEN_COLS_MIN..=SCREEN_COLS_MAX).contains(&cols) || cols == self.cols {
            return false;
        }

        // C sizes the save buffer from the display-line lengths, one byte in exactly one
        // line, so the save below cannot come up short.
        let data_len: usize = self.rows.iter().map(|r| r.len).sum();
        let Some(data) = self.save(data_len + 1) else {
            return false;
        };

        *self = EditorData::load(&data, self.width, cols);
        true
    }

    /// `editor_data_save` (`:352-379`). `None` is C's `-2`: the destination buffer was too
    /// small, and like C the port logs what it found and lets the caller give up.
    pub fn save(&self, buf_len: usize) -> Option<Vec<u8>> {
        let mut out: Vec<u8> = Vec::new();
        for line in &self.lines {
            if out.len() + line.len() + 1 > buf_len {
                tracing::error!(
                    "Data buffer not longer enough {} > {}",
                    out.len() + line.len() + 1,
                    buf_len
                );
                return None;
            }
            out.extend_from_slice(line);
        }
        Some(out)
    }

    /// `display_line_total`: the length of the flat row table.
    pub fn total(&self) -> usize {
        self.rows.len()
    }

    /// `p_display_lines[i]` with `display_line_lengths[i]` bytes of it, `'\n'` included when
    /// the display line ends a data line. An index off either end reads the nearest one,
    /// where C would have indexed out of its array.
    pub fn display_line(&self, index: i64) -> &[u8] {
        let row = self.row(index);
        &self.lines[row.line][row.start..row.start + row.len]
    }

    /// `display_line_lengths[i]`.
    pub fn display_line_length(&self, index: i64) -> usize {
        self.row(index).len
    }

    /// `display_line_widths[i]`.
    pub fn display_line_width(&self, index: i64) -> usize {
        self.row(index).width
    }

    /// `split_line(p_display_lines[display_line], col_pos - 1, &eol, &display_len, 0)`: the
    /// byte offset of the character that starts at column `col`, and the cells up to it.
    ///
    /// The C callers use the offset for the edit and `display_len` for the column, so both
    /// come back.
    pub fn col_to_offset(&self, index: i64, col: i64) -> (usize, usize) {
        let bytes = self.display_line(index);
        let max = (col - 1).max(0) as usize;
        let split = text::split_line(bytes, max, false, self.width);
        (split.bytes, split.display_len)
    }

    /// `editor_data_insert` (`:423-714`) for the bytes at the cursor.
    ///
    /// `display_line` and `offset` are the cursor in C's coordinates — a display line and a
    /// byte offset inside it — and come back on the slot C's edit leaves the text cursor at,
    /// which is what lets [`editor_display`] keep its `row_pos`/`col_pos` arithmetic.
    /// `last_updated_line` is the redraw bound the caller carries from edit to edit; C's
    /// `MAX()` over it (`:688`) is reproduced, so a line that grows repaints everything below.
    pub fn insert(
        &mut self,
        display_line: &mut i64,
        offset: &mut i64,
        bytes: &[u8],
        last_updated_line: &mut i64,
    ) -> Result<(), OverLines> {
        let segment = self.row(*display_line);
        let line = segment.line;
        let old_count = self.row_count(line);
        let pos = segment.start + (*offset).clamp(0, segment.len as i64) as usize;
        let len_data_line = self.lines[line].len();
        let old_total = self.total() as i64;
        let free = MAX_EDITOR_DATA_LINES.saturating_sub(old_total as usize);
        let cr = bytes == b"\r";
        // A carriage return is not text: it ends the line, and the cursor starts the next one.
        let inserted: &[u8] = if cr { &[] } else { bytes };
        let str_len = inserted.len();

        // `editor.c:413, :424` (`ae52b6a`): whether the line ends on a line feed decides how much
        // room a break at its end still needs — one byte for the terminator when the line feed is
        // already there, two when the break has to write one.
        let lf_ending = self.lines[line].ends_with(b"\n");
        let reserve = if lf_ending && pos < len_data_line {
            1
        } else {
            2
        };

        // `:515`, `:533`: the line is full, so the text is broken at the cursor and the rest
        // of it moves to a new data line. C picks the side of the break by whether the
        // insert itself still fits in the current line.
        if len_data_line + bytes.len() + reserve > MAX_EDITOR_DATA_LINE_LENGTH || cr {
            if self.total() >= MAX_EDITOR_DATA_LINES {
                // `editor.c:574-586` (`2f1a58b`): one of the two walls at the cap, the other breaking
                // out of the display-line insertion below. Every key after this one meets the same
                // wall, so it says so once a second rather than once per keystroke; C's `static` is
                // process-wide, a paste is confined to one document here.
                let stale = self
                    .reach_report
                    .is_none_or(|at| at.elapsed().as_secs() >= 1);
                if stale {
                    self.reach_report = Some(Instant::now());
                    tracing::error!(
                        "Split line error, display_line_total({}) reach limit({MAX_EDITOR_DATA_LINES})",
                        self.total()
                    );
                }

                return Err(OverLines);
            }

            // C chooses the side of the break by whether the insert still fits in the line it
            // is typed into (`:533`).
            let break_reserve = if lf_ending { 1 } else { 2 };
            let break_before_insert =
                pos + bytes.len() + break_reserve >= MAX_EDITOR_DATA_LINE_LENGTH || cr;
            let mut head = self.lines[line][..pos].to_vec();
            let mut tail = if break_before_insert {
                [&inserted[..], &self.lines[line][pos..]].concat()
            } else {
                head.extend_from_slice(inserted);
                self.lines[line][pos..].to_vec()
            };
            // Both halves of a break are terminated lines; the tail keeps the `'\n'` the line
            // it came from had, if it had one — except where the cursor is at the very end of a
            // line that already ends on one (`:559-567`, `:594-641`). A carriage return asked for
            // at that place does want the empty line, and C gives it the new data line's own
            // `'\n'`.
            let keeps_its_line_feed = break_before_insert
                && lf_ending
                && pos == len_data_line
                && *offset >= segment.len as i64;
            if keeps_its_line_feed {
                if cr {
                    tail = vec![b'\n'];
                }
            } else {
                head.push(b'\n');
            }

            *offset = if break_before_insert {
                str_len as i64
            } else {
                (pos - segment.start + str_len) as i64
            };

            self.lines[line] = head;
            // The new data line has no rows yet, so `recount_line` puts them exactly where the
            // table says they belong — C's `memmove` of the rows behind the edited line (`editor.c:706`).
            self.lines.insert(line + 1, tail);
            self.shift_rows(line + 1, 1);
            self.recount_line(line);
            if !keeps_its_line_feed {
                self.glue_row_line_feed(line);
            }
            self.recount_line(line + 1);

            if break_before_insert {
                // `:571`: C leaves the cursor on the display line after the head's last one, which
                // is the first row of the data line the break opened.
                *display_line = self.first_display(line + 1);
            }
            // The tail gets the rows the head did not use plus the ones the array still had.
            let allowed = old_count.saturating_sub(self.row_count(line)) + free;
            let cut = self.cut_overflow(line + 1, allowed, display_line, offset);
            // `:724`: the redraw reaches as far as the document used to.
            *last_updated_line = old_total.max(self.last_display(line + 1) + cut as i64);
        } else {
            // `:590-591`: the insert goes into the line at the cursor.
            self.lines[line].splice(pos..pos, inserted.iter().copied());
            // `:599`, before the re-split: the clamp below belongs to the offset the insert left
            // behind, not to the one it started from.
            *offset += str_len as i64;
            self.recount_line(line);
            let cut = self.cut_overflow(line, old_count + free, display_line, offset);
            // `:658`, `:688`: rows that appeared shove every row below them down, so the redraw
            // has to reach as far as the document used to end; one that only re-split inside the
            // line stops at the line's last row.
            let resplit = (*last_updated_line).max(self.last_display(line) + cut as i64);
            *last_updated_line = if (self.total() as i64) > old_total {
                old_total.max(resplit)
            } else {
                resplit
            };
        }

        // `:690-697`: an insert that ran to the end of its display line puts the cursor on
        // the next one.
        let length = self.display_line_length(*display_line) as i64;
        if *offset >= length && *display_line + 1 < self.total() as i64 {
            *offset -= length;
            *display_line += 1;
        }

        self.trim_last_row(display_line, offset);

        Ok(())
    }

    /// The line feed a break writes into the row the cursor stood on, `:566-568` and `:568-570`.
    ///
    /// A row that is filled to the last cell has no room left for that line feed, so the wrap of
    /// the head puts it on a row of its own — the shape the same bytes take once they are loaded
    /// again (`editor_data_load` splits them from scratch). The keystroke does not: C never
    /// re-splits the head, it only re-measures the width of the row it just extended (`:578-579`),
    /// so the head keeps the rows it had. Folding the line feed back into the row above gives the
    /// same array, which is what decides how far the cursor drops.
    fn glue_row_line_feed(&mut self, line: usize) {
        let rows = self.row_range(line);
        let Some(last) = self.rows.get(rows.end - 1).copied() else {
            return;
        };
        if rows.end - rows.start < 2
            || last.len != 1
            || self.lines[line].get(last.start) != Some(&b'\n')
        {
            return;
        }
        self.rows.remove(rows.end - 1);
        self.rows[rows.end - 2].len += 1;
    }

    /// `editor_data_delete` (`674-874`), one character or the rest of the display line.
    ///
    /// `exclude_lf` is C's `ae52b6a` argument: `Ctrl-K` asks for the text of the row and leaves
    /// its line feed, so the row stays as an empty one (`1432-1435`), while `Ctrl-Y` takes the
    /// line feed too and the line goes away.
    ///
    /// The return is C's: the bytes removed, `0` when the cursor was already at the end of
    /// the line and nothing could go.
    pub fn delete(
        &mut self,
        display_line: &mut i64,
        offset: &mut i64,
        last_updated_line: &mut i64,
        del_line: bool,
        exclude_lf: bool,
    ) -> i64 {
        let segment = self.row(*display_line);
        let line = segment.line;
        // C's `display_line` and `last_display_line` (`editor.c:544`, uses at `:641`): the row the cursor sits
        // on, and the last row the re-split may reach — the line's own last row, or the next
        // data line's when this deletion pulls that line up. Everything between them is rewritten
        // by one row of slack's worth of wrapping, which is what both keeps a row the cursor still
        // stands on and drops the ones the shortened text no longer fills.
        let from = (*display_line).clamp(0, self.total() as i64 - 1) as usize;
        let byte_at = segment.start;
        let pos = segment.start + (*offset).clamp(0, segment.len as i64) as usize;
        let len_data_line = self.lines[line].len();
        let old_total = self.total() as i64;
        let row_ends_lf =
            segment.len > 0 && self.lines[line][segment.start + segment.len - 1] == b'\n';

        // `:799`: at the end of the data line there is nothing to delete.
        if pos >= len_data_line {
            return 0;
        }

        // `:739-751`: a cursor at the end of a display line whose logical line goes on in the
        // next 1024-byte block is moved to the start of that block, where the character is. The
        // port keeps a logical line in one buffer, so `pos` already sits on the character and
        // there is no block to move into — see the module's deviations.
        // `:804-832`: how much the one deletion takes away.
        let str_len = if del_line {
            let rest = segment.len as i64 - (*offset).clamp(0, segment.len as i64);
            // `:808-812`: `Ctrl-K` leaves the line feed, and with it the row.
            if exclude_lf && rest > 0 && row_ends_lf {
                rest - 1
            } else {
                rest
            }
        } else {
            let byte = self.lines[line][pos];
            if byte > 0 && byte < 127 {
                1
            } else if byte & 0x80 != 0 {
                text::seq_len(byte) as i64
            } else {
                tracing::error!(
                    "Some strange character at display_line {display_line}, offset {offset}: {byte} {next}",
                    offset = *offset,
                    next = self.lines[line].get(pos + 1).copied().unwrap_or(0)
                );
                1
            }
        };

        // `:835-871`: the deletion reaches the end of the line, so the next line is pulled up
        // into this one instead of a plain cut.
        let reaches_end = pos + str_len as usize > len_data_line
            || (pos + str_len as usize == len_data_line
                && self.lines[line][if del_line { len_data_line - 1 } else { pos }] == b'\n');

        let mut last = self.row_range(line).end.saturating_sub(1);
        if reaches_end {
            if line + 1 >= self.lines.len() {
                // `:840-843`: nothing to merge into the last data line, so the delete is refused
                // and its text stands. A document ending in a line feed is loaded with an empty
                // data line after its last one — and a merge keeps that shape — so a terminated
                // line is never the last entry: this guard, like C's, is what stops the array
                // from being emptied from under `locate`.
                return 0;
            }
            let next_len = self.lines[line + 1].len();
            // `editor.c:869-871`: the merged line keeps the room a split of it at the end needs
            // for its terminator — and for the line feed, unless the line behind it already ends
            // on one and that byte comes along in the copy (`ae52b6a`, undoing `6dd6846`).
            let next_lf_ending = self.lines[line + 1].ends_with(b"\n");
            if pos + next_len + if next_lf_ending { 1 } else { 2 } > MAX_EDITOR_DATA_LINE_LENGTH {
                return 0;
            }
            // `830-833`: the merged line reaches as far as the line behind it did, so its rows are
            // inside the window the re-split writes back over.
            last = self.row_range(line + 1).end.saturating_sub(1).max(last);
            let next = self.lines.remove(line + 1);
            self.shift_rows(line + 2, -1);
            let mut head = self.lines[line][..pos].to_vec();
            head.extend_from_slice(&next);
            self.lines[line] = head;
        } else {
            self.lines[line].splice(pos..pos + str_len as usize, []);
        }

        let mut rows = Vec::new();
        // C's `split_line_total = last_display_line - display_line + 2` (`:890`).
        let budget = (last as i64 - from as i64 + 2).max(1) as usize;
        self.wrap_span(line, byte_at.min(self.lines[line].len()), budget, &mut rows);
        let written = rows.len() as i64;
        self.rows.splice(from..=last, rows);

        // `832-869`: the redraw reaches the last row the re-split wrote, or the end of what used to
        // be there when the document got shorter.
        let updated = from as i64 + written - 1;
        *last_updated_line = if updated < last as i64 {
            (old_total - 1).max(updated)
        } else {
            updated
        };

        str_len
    }

    /// The `mbstowcs` + `wcwidth` C applies to the character it just inserted or moved onto:
    /// two cells in fixed-width mode, the Unicode width otherwise, one if either fails.
    fn cells_of(&self, bytes: &[u8]) -> usize {
        let lead = bytes.first().copied().unwrap_or(0);
        let n = text::seq_len(lead).min(bytes.len()).max(1);
        text::multibyte_width(bytes, n, self.width)
    }

    /// `p_display_lines[index]`, `display_line_lengths[index]` and `display_line_widths[index]`
    /// together: the one row `index` names. An index off either end reads the nearest one, the way
    /// C's clamped callers do.
    fn row(&self, index: i64) -> Row {
        let last = self.rows.len() - 1;
        self.rows[index.clamp(0, last as i64) as usize]
    }

    /// The rows of data line `line`, in the flat table: `first_display(line)` to the same plus
    /// the line's row count. Sorted order is what makes this a pair of binary searches instead of
    /// the walk over every line before it, which made a keystroke cost the whole document.
    fn row_range(&self, line: usize) -> std::ops::Range<usize> {
        let begin = self.rows.partition_point(|row| row.line < line);
        let end = self.rows.partition_point(|row| row.line <= line);
        begin..end
    }

    /// C's `memmove` of the row array behind an edit that added or took away a data line
    /// (`editor.c:706`): the rows keep their order and their bytes, only the line they name moves. One pass
    /// over the tail of the table, which is what C pays for the same edit, and a keystroke that
    /// leaves the line structure alone never reaches it.
    fn shift_rows(&mut self, from: usize, delta: isize) {
        let begin = self.rows.partition_point(|row| row.line < from);
        for row in &mut self.rows[begin..] {
            row.line = (row.line as isize + delta) as usize;
        }
    }

    /// How many display rows data line `line` takes.
    fn row_count(&self, line: usize) -> usize {
        let range = self.row_range(line);
        range.end - range.start
    }

    /// The display index of the first line of data line `line`.
    fn first_display(&self, line: usize) -> i64 {
        self.row_range(line).start as i64
    }

    /// The display index of the last line of data line `line`.
    fn last_display(&self, line: usize) -> i64 {
        let range = self.row_range(line);
        if range.end == range.start {
            return range.start as i64;
        }
        (range.end - 1) as i64
    }

    /// Re-wrap every data line and update `display_line_total`. `split_data_lines` adds a
    /// display line after the one that ends on a `'\n'`; C's re-split stops at that newline
    /// instead (`:681-684`), so the empty tail of a terminated line is dropped here — but only
    /// when the split got far enough to produce it, which the display-line budget below can cut
    /// off.
    ///
    /// C splits the whole buffer into one display array of [`MAX_EDITOR_DATA_LINES`] entries
    /// (`:103, :89`), so a document longer than that keeps only its first 65536 display lines;
    /// the budget is what carries that into the per-line re-split.
    fn recount(&mut self) {
        self.rows.clear();
        for line in 0..self.lines.len() {
            let budget = MAX_EDITOR_DATA_LINES.saturating_sub(self.rows.len());
            if budget == 0 {
                tracing::debug!(
                    "Line count {} reaches limit {}",
                    self.rows.len(),
                    MAX_EDITOR_DATA_LINES
                );
                continue;
            }
            let mut rows = Vec::new();
            self.wrap_line(line, budget, &mut rows);
            self.rows.append(&mut rows);
        }
    }

    /// The wrap of data line `line`, at most `budget` display rows, appended to `out`.
    fn wrap_line(&self, line: usize, budget: usize, out: &mut Vec<Row>) {
        self.wrap_span(line, 0, budget, out);
    }

    /// The wrap of the part of data line `line` from `from_byte` on, at most `budget` rows,
    /// appended to `out`. C starts a re-split at the row the cursor sits on (`editor.c:890-894`),
    /// which is the same bytes measured from a non-zero offset.
    fn wrap_span(&self, line: usize, from_byte: usize, budget: usize, out: &mut Vec<Row>) {
        let bytes = &self.lines[line][from_byte..];
        let wrapped = text::split_data_lines(bytes, self.cols, false, self.width, budget);
        let before = out.len();
        out.extend((0..wrapped.count()).map(|index| Row {
            line,
            start: from_byte + wrapped.offsets[index] as usize,
            len: (wrapped.offsets[index + 1] - wrapped.offsets[index]) as usize,
            width: wrapped.widths[index] as usize,
        }));
        if bytes.last() == Some(&b'\n') && out.last().is_some_and(|r| r.len == 0) {
            out.pop();
        }
        if out.len() == before {
            out.push(Row {
                line,
                ..Row::default()
            });
        }
    }

    /// Re-wrap one data line in place, leaving the rest of the array as it is.
    ///
    /// C only ever re-splits the line it edited (`:602-603`, over at most
    /// [`MAX_EDITOR_DATA_LINE_LENGTH`] bytes), while a whole-document [`recount`] after every
    /// character made a pasted article quadratic in its size. Whether the re-wrap still fits the
    /// display array is the caller's business: [`EditorData::cut_overflow`] is what C does when it
    /// does not.
    fn recount_line(&mut self, line: usize) {
        let mut rows = Vec::new();
        self.wrap_line(line, usize::MAX, &mut rows);
        self.rows.splice(self.row_range(line), rows);
    }

    /// `:607-628`: the display array is [`MAX_EDITOR_DATA_LINES`] rows long, so an edit only
    /// gets the rows the array still has plus the ones its data line already occupied. What the
    /// re-split needs beyond that is lost: C terminates the last row the line can keep at a full
    /// row's width minus one cell with a `'\n'`, drops the text after it and pulls the cursor
    /// back inside that row. `true` is the redraw bound C then uses one row past the line's last.
    fn cut_overflow(
        &mut self,
        line: usize,
        allowed: usize,
        display_line: &mut i64,
        offset: &mut i64,
    ) -> bool {
        let range = self.row_range(line);
        if allowed == 0 || range.end - range.start <= allowed {
            return false;
        }

        let rows = range.end - range.start;
        let dropped = rows - allowed;
        // C reports the array it had when the loop broke, which is what the cut restores the
        // document to: the port's `Vec` already holds the rows the re-split produced.
        let total = self.total() - dropped;
        // `editor.c:667-679` (`2f1a58b`): the tail of the re-split line is dropped here and the
        // caller still sees a success, so this report is its only trace — a document short by a
        // few display lines is otherwise invisible. `display_line` is C's loop base: the first row
        // of what was re-split, which the caller already moved past the head in the break branch.
        let stale = self
            .trunc_report
            .is_none_or(|at| at.elapsed().as_secs() >= 1);
        if stale {
            self.trunc_report = Some(Instant::now());
            tracing::error!(
                "Insert truncated at limit, display_line_total({total}) of {MAX_EDITOR_DATA_LINES} drops {dropped} of {rows} split lines at display_line({})",
                range.start
            );
        }

        let row = self.rows[range.start + allowed - 1];
        let end = self.rows[range.start + allowed].start;
        let cut = text::split_line(
            &self.lines[line][row.start..end],
            self.cols - 1,
            false,
            self.width,
        );
        self.lines[line].truncate(row.start + cut.bytes);
        self.lines[line].push(b'\n');
        // `:620-621`: the terminating `'\n'` joins the row the cut left, it does not open
        // another one — that is how C keeps the array's row count while dropping the text.
        self.rows.drain(range.start + allowed..range.end);
        let last = &mut self.rows[range.start + allowed - 1];
        last.len = cut.bytes + 1;
        last.width = cut.display_len;

        // `:623-626`.
        let length = self.display_line_length(*display_line) as i64;
        if *offset >= length {
            *offset = length - 1;
        }
        true
    }

    /// `:700-711`: whatever the last row of a full display array cannot show in a full row's
    /// width minus one cell is cut off the document, its `'\n'` included, and the cursor is
    /// clamped onto what is left. C runs this after every insert that leaves the array full, so
    /// editing anywhere in such a document costs the text at the very end of it.
    fn trim_last_row(&mut self, display_line: &mut i64, offset: &mut i64) {
        if self.total() != MAX_EDITOR_DATA_LINES {
            return;
        }

        let last = self.rows.len() - 1;
        let segment = self.rows[last];
        let line = segment.line;
        let cut = text::split_line(
            &self.lines[line][segment.start..segment.start + segment.len],
            self.cols - 1,
            false,
            self.width,
        );
        // `editor.c:763-779` (`2f1a58b`): a byte clamped off the last row is a third event of the
        // cap with a clock of its own. Only the loss is named, so a session that sits at the limit
        // without losing a character stays silent.
        if cut.bytes < segment.len {
            let stale = self
                .clamp_report
                .is_none_or(|at| at.elapsed().as_secs() >= 1);
            if stale {
                self.clamp_report = Some(Instant::now());
                tracing::error!(
                    "Last line clamped at limit, display_line_total({}) of {MAX_EDITOR_DATA_LINES} cut display_line({last}) to {} columns, {} bytes dropped (bound {} columns)",
                    self.total(),
                    cut.display_len,
                    segment.len - cut.bytes,
                    self.cols - 1
                );
            }
        }

        self.lines[line].truncate(segment.start + cut.bytes);
        self.rows[last].len = cut.bytes;
        self.rows[last].width = cut.display_len;

        // `:706-710`.
        if *display_line + 1 >= self.total() as i64 {
            *offset = (*offset).min(cut.bytes as i64);
            *display_line = self.total() as i64 - 1;
        }
    }
}

/// `:113-124, :115-126` (`dd5b5d1`): the line feeds that the loader's block packing leaves
/// behind where it cuts a text line that has a line feed of its own.
fn break_over_long_lines(
    lines: Vec<Vec<u8>>,
    cols: usize,
    width: impl Into<text::WidthMode>,
) -> Vec<Vec<u8>> {
    let width = width.into();
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        // A line that fits a block with the two bytes the packing keeps free never crosses a
        // boundary, and the unclosed tail of the buffer has no line feed to be copied from.
        if !line.ends_with(b"\n") || line.len() + 2 <= MAX_EDITOR_DATA_LINE_LENGTH {
            out.push(line);
            continue;
        }

        let wrapped = text::split_data_lines(&line, cols, false, width, usize::MAX);
        let rows = wrapped.count();
        let mut piece = 0usize;
        let mut current = 0usize;
        for row in 0..rows {
            let len = (wrapped.offsets[row + 1] - wrapped.offsets[row]) as usize;
            if current > 0 && current + len + 2 > MAX_EDITOR_DATA_LINE_LENGTH {
                let at = wrapped.offsets[row] as usize;
                let mut broken = line[piece..at].to_vec();
                broken.push(b'\n');
                out.push(broken);
                piece = at;
                current = 0;
            }
            current += len;
        }
        out.push(line[piece..].to_vec());
    }
    out
}

/// `editor_render_line`'s block half (`b13046e`): the row's bytes with reverse video around
/// `rev_lo..rev_hi`. The `'*'` an escape byte expands to ends with a full reset, which clears
/// reverse too, so it is turned back on behind it; and the attribute is off again before the
/// line ends.
fn escape_display_block(bytes: &[u8], rev_lo: usize, rev_hi: usize) -> Vec<u8> {
    let rev = rev_lo < rev_hi;
    let mut out = Vec::with_capacity(bytes.len() + 16);
    let mut rev_on = false;
    for (i, byte) in bytes.iter().enumerate() {
        if rev && (i == rev_lo || i == rev_hi) {
            if i == rev_lo {
                out.extend_from_slice(REVERSE_VIDEO_ON);
                rev_on = true;
            } else {
                out.extend_from_slice(REVERSE_VIDEO_OFF);
                rev_on = false;
            }
        }
        if *byte == 0x1b {
            out.extend_from_slice(ESC_DISPLAY_STR);
            if rev_on {
                out.extend_from_slice(REVERSE_VIDEO_ON);
            }
        } else {
            out.push(*byte);
        }
    }
    if rev_on {
        out.extend_from_slice(REVERSE_VIDEO_OFF);
    }
    out
}

/// `screen.c:1065`'s window: the rows the text is painted on, the status row excluded.
const SCREEN_BEGIN_ROW: i64 = 1;

/// What C threads as two arguments now that `f14015e` removed `EDITOR_CTX`
/// (`include/editor.h:34-42`): the status message and the line number the status row shows. The
/// status row cache that `ecdc02d` added travels with them because both are the state of one
/// editor run; C keeps it in file scope, which a fork-per-connection process and a per-session task
/// reach by different routes.
#[derive(Debug, Default, Clone)]
pub struct EditorCtx {
    /// `msg`: the text the standard hint is replaced by, on the left of the row.
    pub msg: String,
    /// `line_cursor`: the line number the status row shows.
    pub line_cursor: i64,
    /// `editor_status_text` (`editor.c:1061`): the status row as the client last saw it.
    status_text: Vec<u8>,
    /// `editor_status_width` (`editor.c:1066`): its width in cells; 0 means the row is not known.
    status_width: usize,
}

/// `editor_status_row_dirty` (`editor.c:1064-1067`): anything that clears down to the status row, or
/// scrolls it away, leaves the client with a row the cache says nothing about, so the next draw of
/// it has to be a whole-row write.
fn status_row_dirty(ctx: &mut EditorCtx) {
    ctx.status_width = 0;
}

/// `editor_msg_reset` (`:933-935`): an ESC question that is over leaves the message empty, and
/// `draw_status` puts the standard hints back as it builds the row (`:998-1004) — so the hint always
/// carries the width mode the document was split under, not the one some earlier key saw.
fn msg_reset(ctx: &mut EditorCtx) {
    ctx.msg.clear();
}

/// `editor_msg_ask` (`:940-954`): the colour question of an ESC command, and the refusal of a
/// bad answer; both hold the message part of the status row until the question is over.
fn msg_ask(ctx: &mut EditorCtx, kind: u32) {
    ctx.msg = match kind {
        ESC_FG => "| \x1b[32m前景颜色?\x1b[33m 0黑 1红 2绿 3黄 4深蓝 5粉红 6浅蓝 7白",
        ESC_BG => "| \x1b[32m背景颜色?\x1b[33m 0黑 1红 2绿 3黄 4深蓝 5粉红 6浅蓝 7白",
        _ => "| \x1b[31m选项错误\x1b[33m",
    }
    .to_string();
}

/// `editor_ins_buf/len/pos` (`941-943`): the bytes an ESC command inserts, handed back one at a
/// time through the normal read path so the cursor and line bookkeeping stays the same as typing
/// the bytes of the sequence by hand.
#[derive(Debug, Default, Clone)]
struct InsQueue {
    bytes: Vec<u8>,
    pos: usize,
}

impl InsQueue {
    /// `editor_ins_put` (`947-957`): the queue holds one run of bytes at a time. C's buffer grew
    /// to [`EDITOR_CLIP_MAX_LEN`] for the block paste (`fdc858f`), so the cap is that, not the
    /// colour sequence's eight bytes.
    fn put(&mut self, seq: &[u8]) {
        self.bytes = seq[..seq.len().min(EDITOR_CLIP_MAX_LEN)].to_vec();
        self.pos = 0;
    }

    fn is_empty(&self) -> bool {
        self.pos >= self.bytes.len()
    }

    /// The next queued byte; an injected `ESC` is marked, as `editor_igetch` (`963-969`) does,
    /// so the insert path takes it literally instead of starting a new ESC command.
    fn next(&mut self, term: &mut Terminal) -> u32 {
        let ch = self.bytes[self.pos] as u32;
        self.pos += 1;
        if ch == KEY_ESC {
            term.set_esc_arg(KEY_ESC);
        }
        ch
    }
}

/// `editor_igetch` (`959-974`): a queued byte first, the terminal's key behind it.
async fn igetch(term: &mut Terminal, ins: &mut InsQueue, timeout: Duration) -> u32 {
    if !ins.is_empty() {
        return ins.next(term);
    }
    term.read_key(timeout).await
}

/// `editor_igetch_t` (`976-984`): the idle-limit variant, which drops the wait while bytes are
/// queued because a queued byte is always ready.
async fn igetch_t(term: &mut Terminal, ins: &mut InsQueue, seconds: u64) -> u32 {
    if !ins.is_empty() {
        return igetch(term, ins, Duration::ZERO).await;
    }
    term.read_key_wait(seconds).await
}

/// `editor_esc_command` (`1026-1046`): the escaped key of a plain `ESC`. `R` queues the restore
/// sequence on the spot; the Firebird BBS keys with no counterpart here have no effect.
fn esc_command(key: u32, ins: &mut InsQueue) -> u32 {
    if key >= 256 {
        return ESC_NONE;
    }
    match (key as u8).to_ascii_lowercase() {
        b'f' => ESC_FG,
        b'b' => ESC_BG,
        b'r' => {
            ins.put(b"\x1b[0m");
            ESC_NONE
        }
        b'p' => ESC_PREVIEW,
        b'h' => ESC_BLOCK_BEGIN,
        b't' => ESC_BLOCK_END,
        b'k' => ESC_BLOCK_CLEAR,
        b'c' => ESC_BLOCK_COPY,
        b'd' => ESC_BLOCK_DELETE,
        b'v' => ESC_BLOCK_PASTE,
        // The remaining Firebird BBS editor ESC keys (block, clipboard, signature, search, ...)
        // have no counterpart in this editor (`1040-1044`).
        _ => ESC_NONE,
    }
}

/// `editor_esc_answer` (`1048-1063`): queue the ANSI sequence of the chosen colour; anything
/// outside `0`-`7` is refused.
fn esc_answer(key: u32, cmd: u32, ins: &mut InsQueue) -> bool {
    if !(b'0' as u32..=b'7' as u32).contains(&key) {
        return false;
    }
    let seq = format!(
        "\x1b[{}{}m",
        if cmd == ESC_FG { '3' } else { '4' },
        key as u8 as char
    );
    ins.put(seq.as_bytes());
    true
}

/// `editor_esc_start` (`1066-1081`): a colour command asks its question on the status row and
/// waits for its digit; any other key is a command of no effect here, so the escaped key itself
/// is thrown away.
fn esc_start(ctx: &mut EditorCtx, key: u32, st: &mut EscState, ins: &mut InsQueue) -> EscAction {
    st.cmd = esc_command(key, ins);
    if st.cmd == ESC_NONE {
        return EscAction::Swallow;
    }
    if st.cmd == ESC_PREVIEW {
        // No question: the command runs on this key.
        return EscAction::RunPreview;
    }
    if matches!(
        st.cmd,
        ESC_BLOCK_BEGIN
            | ESC_BLOCK_END
            | ESC_BLOCK_CLEAR
            | ESC_BLOCK_COPY
            | ESC_BLOCK_DELETE
            | ESC_BLOCK_PASTE
    ) {
        // Block commands run on this key too, and redraw the text area.
        return EscAction::RunBlock;
    }
    msg_ask(ctx, st.cmd);
    EscAction::Redraw
}

/// `editor_display`'s ESC state (`1214-1217`): the escaped key a plain `ESC` still awaits, the
/// colour question that holds the next digit, and the refusal still on the status row.
#[derive(Debug, Default, Clone, Copy)]
struct EscState {
    in_esc: bool,
    cmd: u32,
    err: bool,
}

/// `editor_esc_key_handler` (`:1154-1304`): one key of the editor's own ESC sequences.
///
/// `Terminal::esc_arg` is C's `KEY_ESC_arg`: the byte the input layer read behind an `ESC` when
/// both arrived in one round, which is why a `KEY_ESC` can carry its escaped key with it.
fn esc_key_handler(
    term: &mut Terminal,
    ctx: &mut EditorCtx,
    ch: u32,
    st: &mut EscState,
    ins: &mut InsQueue,
) -> EscAction {
    let esc_arg = term.esc_arg();

    if st.err {
        // The refused answer is dismissed by the next key, which is thrown away; a resize
        // repaints the refusal and a timeout leaves it (`:1166-1177`).
        if ch == KEY_NULL || ch == KEY_TIMEOUT || ch == KEY_RESIZE {
            return EscAction::Continue;
        }
        st.err = false;
        msg_reset(ctx);
        return EscAction::Redraw;
    }

    if st.in_esc {
        st.in_esc = false;
        let key;
        if ch == KEY_ESC {
            if esc_arg == 0 || esc_arg == KEY_ESC {
                term.set_esc_arg(KEY_ESC);
                return EscAction::Continue; // ESC ESC: insert the ESC byte literally
            }
            key = esc_arg;
        } else if ch == KEY_NULL || ch == KEY_TIMEOUT || ch == KEY_RESIZE {
            return EscAction::Continue; // The escaped key never came
        } else {
            key = ch;
        }
        return esc_start(ctx, key, st, ins);
    }

    if ch == KEY_ESC {
        if st.cmd != ESC_NONE {
            st.cmd = ESC_NONE;
            msg_reset(ctx);
            // A lone ESC still has its escaped key to come; one that carried the key in the
            // same round has had that key swallowed by the cancel (`:1234-1240`).
            st.in_esc = esc_arg == 0;
            return EscAction::Redraw;
        }
        if esc_arg == 0 {
            st.in_esc = true; // ESC pressed alone: read the escaped key next round
            return EscAction::Continue;
        }
        if esc_arg == KEY_ESC {
            return EscAction::Continue; // ESC ESC: insert the ESC byte literally
        }
        return esc_start(ctx, esc_arg, st, ins); // Escaped key in one round
    }

    if st.cmd != ESC_NONE {
        if ch == KEY_RESIZE {
            return EscAction::Continue; // Keep the question pending, the resize repaints it
        }
        if ch == KEY_NULL || ch == KEY_TIMEOUT {
            st.cmd = ESC_NONE;
            return EscAction::Continue; // No repaint: the editor leaves on the timeout
        }
        st.err = !esc_answer(ch, st.cmd, ins);
        st.cmd = ESC_NONE;
        if st.err {
            msg_ask(ctx, ESC_ERR); // The refusal stays until the next key dismisses it
        } else {
            msg_reset(ctx);
        }
        return EscAction::Redraw;
    }

    EscAction::Continue
}

/// `EDITOR_VIEW` (`editor.c:1406-1414`, and the renaming `d51aa54` gave it): where the text is being
/// painted, and where the caret sits on the screen. `paint_line` and `paint_row` are one pair rather
/// than two states — display line `paint_line` goes on screen row `paint_row`, and painting advances
/// them together — so once a page is full `paint_line` is the first line that did not fit and
/// `paint_row` is one past the last text row. The window's first visible line is not stored: it
/// follows from the pair ([`View::top_line`]), and so does the line under the caret
/// ([`View::cursor_line`]).
#[derive(Debug, Clone)]
struct View {
    /// `paint_line`: display line to paint at `paint_row`.
    paint_line: i64,
    /// `paint_row`: screen row to paint `paint_line` on.
    paint_row: i64,
    /// `paint_end_row`: last screen row available to text.
    paint_end_row: i64,
    /// The cursor's screen row and column.
    row_pos: i64,
    col_pos: i64,
    /// `last_updated_line`, which C carries from one edit to the next.
    last_updated_line: i64,
    /// The screen rows a keystroke of the current batch left waiting for a paint pass: the
    /// delete path blanks them, and only the paint loop puts the text back.
    stale_from: i64,
    stale_through: i64,
}

impl View {
    fn new(rows: i64) -> View {
        View {
            paint_line: 0,
            paint_row: SCREEN_BEGIN_ROW,
            paint_end_row: rows - 1,
            row_pos: 1,
            col_pos: 1,
            last_updated_line: 0,
            stale_from: SCREEN_BEGIN_ROW,
            stale_through: SCREEN_BEGIN_ROW - 1,
        }
    }

    /// Widen the band about to be painted to the rows an earlier keystroke of the same batch
    /// left blank, keeping the `paint_line` ↔ `paint_row` mapping intact. C lets the
    /// later, narrower band win, so the rows the first keystroke cleared are never painted
    /// again: the delete looks like it did nothing and the following rows stay missing.
    fn cover_stale(&mut self) {
        if self.stale_through < self.stale_from {
            return;
        }
        let raise = self.paint_row - self.stale_from;
        if raise > 0 && self.paint_line >= raise {
            self.paint_line -= raise;
            self.paint_row = self.stale_from;
        }
        self.paint_end_row = self.paint_end_row.max(self.stale_through);
    }

    /// The band this keystroke changed now waits for the paint pass.
    fn note_stale(&mut self) {
        self.stale_from = self.paint_row;
        self.stale_through = self.paint_end_row;
    }

    /// `editor_top_line` (`:1416-1419`): the first document line of the window. Negative
    /// once the cursor has been scrolled above the start of the document, which is how the
    /// navigation cases recognise the beginning.
    fn top_line(&self) -> i64 {
        self.paint_line - self.paint_row
    }

    /// `editor_cursor_line` (`:1422-1425`): the top line plus the cursor's row, the display
    /// line under the cursor.
    fn cursor_line(&self) -> i64 {
        self.top_line() + self.row_pos
    }

    /// `MIN(col_pos, MAX(1, display_line_widths[cursor_line]))`, the clamp every vertical
    /// movement applies so the cursor does not land past a short line.
    fn clamp_col(&mut self, data: &EditorData) {
        let width = data.display_line_width(self.cursor_line()) as i64;
        self.col_pos = self.col_pos.min(width.max(1));
    }

    /// `1580-1613`, `KEY_LEFT`: one character back, or the last column of the row above.
    /// `false` is the fall-through into `KEY_UP`.
    fn left(&mut self, data: &EditorData, cols: i64) -> bool {
        let line = self.cursor_line();
        let (offset, display_len) = data.col_to_offset(line, self.col_pos);
        self.col_pos = display_len as i64;
        if offset > 0 {
            let bytes = data.display_line(line);
            let mut start = offset - 1;
            let mut len = 1;
            if bytes[start] & 0x80 != 0 {
                while start > 0 && bytes[start] & 0xc0 != 0xc0 {
                    len += 1;
                    start -= 1;
                }
                if len > 4 {
                    tracing::error!("Invalid UTF-8 data detected: str_len > 4");
                }
                // C walks back to the head byte and charges the character's width; the
                // cursor ends up one cell further back for a double-width one.
                if data.cells_of(&bytes[start..(start + len).min(bytes.len())]) == 2 {
                    self.col_pos -= 1;
                }
            }
        }
        if self.col_pos >= 1 {
            return true;
        }
        self.col_pos = cols;
        false
    }

    /// `1614-1631`, `KEY_UP`.
    fn up(&mut self, data: &EditorData, rows: i64) {
        if self.row_pos > SCREEN_BEGIN_ROW {
            self.row_pos -= 1;
            self.clamp_col(data);
            return;
        }
        if self.top_line() < 0 {
            self.col_pos = 1;
            return;
        }
        // `editor_anchor_top` (`:1447-1452`): the paint position points back at the top text row
        // after `paint_line` moved elsewhere.
        self.paint_line -= self.paint_row;
        self.paint_row = SCREEN_BEGIN_ROW;
        // The commented-out `\033[T` of C's: the whole window is repainted instead.
        self.paint_end_row = rows - 1;
        self.clamp_col(data);
    }

    /// `1632-1677`, `KEY_RIGHT`: one character on, or the first column of the row below.
    /// `false` is the fall-through into `KEY_DOWN`.
    fn right(&mut self, data: &EditorData) -> bool {
        let line = self.cursor_line();
        let (offset, display_len) = data.col_to_offset(line, self.col_pos);
        // The cell after the character the cursor is on: two past its own start, plus one
        // more when it is double-width.
        self.col_pos = display_len as i64 + 2;
        let bytes = data.display_line(line);
        if offset < data.display_line_length(line) && bytes[offset] & 0x80 != 0 {
            let len = text::seq_len(bytes[offset]);
            if len > 4 {
                tracing::error!("Invalid UTF-8 data detected: str_len > 4");
            }
            if data.cells_of(&bytes[offset..(offset + len).min(bytes.len())]) == 2 {
                self.col_pos += 1;
            }
        }
        if self.col_pos <= data.display_line_width(line) as i64 {
            return true;
        }
        self.col_pos = 1;
        false
    }

    /// `1678-1699`, `KEY_DOWN`: one row down, scrolling the window when it runs off.
    fn down(
        &mut self,
        data: &EditorData,
        term: &mut Terminal,
        row_total: i64,
        ctx: &mut EditorCtx,
        region: bool,
    ) {
        if self.row_pos < row_total.min(data.total() as i64) {
            self.row_pos += 1;
            self.clamp_col(data);
            return;
        }
        if self.cursor_line() == data.total() as i64 - 1 {
            // The last display line has no `'\n'`, so its width is the last column.
            self.col_pos = data.display_line_width(self.cursor_line()) as i64 + 1;
            return;
        }
        self.paint_line += row_total - (self.paint_row - SCREEN_BEGIN_ROW);
        self.paint_row = row_total;
        self.paint_end_row = term.rows() as i64 - 1;
        self.clamp_col(data);
        // `editor.c:1666-1671` (`5da34eb`): inside a scroll region the line feed moves the text and
        // nothing else, so the status row below the region keeps what the client already has.
        if region {
            term.moveto_signed(term.rows() as i32 - 1, 1);
            term.print("\n");
            return;
        }
        // C scrolls with a bare `"\n"` because the legacy terminals it was written for only
        // scrolled on that; `\033[S` is commented out beside it.
        let rows = term.rows();
        term.moveto(rows, 0);
        term.clrtoeol();
        term.print("\n");
        status_row_dirty(ctx);
    }

    /// `editor_view_place_line` (`1612-1624`): put `line_abs` under the cursor row and re-anchor the
    /// window — no blank rows left below the text, a text shorter than the grid stays at the top, a
    /// cursor row that no longer fits pulls the window down with it. `rows` is the grid's height and
    /// `line_total` the document's display lines, which is what caps how far the top may move.
    fn place_line(&mut self, row_total: i64, line_total: i64, line_abs: i64, rows: i64) {
        self.paint_line = (line_abs - (self.row_pos - SCREEN_BEGIN_ROW)).max(0);
        self.paint_line = self.paint_line.min((line_total - row_total).max(0));
        self.paint_row = SCREEN_BEGIN_ROW;
        self.row_pos = line_abs - self.paint_line + SCREEN_BEGIN_ROW;
        self.paint_end_row = rows - 1;
        if self.row_pos > row_total {
            // The row the cursor had is below the new grid.
            self.paint_line += self.row_pos - row_total;
            self.row_pos = row_total;
        }
    }

    /// The repaint C asks for after `Ctrl-Q` help or `KEY_F5` (`1810-1827`). The help pager can
    /// absorb a resize while it runs, so the row count is read from the new grid, the view is
    /// scrolled up off the rows the text no longer reaches, and the cursor is pulled back into
    /// the grid — exactly as the resize branch does. `line_total` is the document's display
    /// lines, which is what decides how far the view may scroll up.
    fn refresh(
        &mut self,
        term: &mut Terminal,
        row_total: &mut i64,
        line_total: i64,
        ctx: &mut EditorCtx,
    ) {
        let rows = term.rows() as i64;
        *row_total = rows - SCREEN_BEGIN_ROW;
        self.paint_line -= self.paint_row - SCREEN_BEGIN_ROW;
        // The same placement the resize branch uses, `editor_view_place_line` (`1450-1462`):
        // the window top is clamped at both ends, so a cursor above the first text row moves the
        // top to 0 rather than to a line the document does not have. The cursor keeps the display
        // line it was on, so only the window moves.
        let offset_in = self.paint_line + (self.row_pos - SCREEN_BEGIN_ROW);
        self.place_line(*row_total, line_total, offset_in, rows);
        clr_rows(term, self.paint_row, rows);
        status_row_dirty(ctx);
    }
}

/// `EDITOR_REGION_BOTTOM` (`editor.c:1433`, `5da34eb`): the last text row — the bottom of the
/// scroll region, and the row a bulk repaint clears down to.
fn region_bottom(rows: i64) -> i64 {
    rows - 1
}

/// `editor_scroll_region_apply` (`editor.c:1426-1434`): keep the status row out of the scrolling
/// text area. With the region ending at the last text row, a line feed there scrolls the text and
/// leaves `screen_rows` untouched, which is what lets the status cache survive a scroll instead of
/// repainting the whole row for every line that comes in.
fn apply_scroll_region(term: &mut Terminal, rows: i64) {
    term.print(&format!("\x1b[1;{}r", region_bottom(rows)));
}

/// `editor_display` (`editor.c:2593`)'s `cleanup:` tail (`editor.c:3292-3297`): give the whole screen back to the
/// caller — the region was set for the text area only.
fn reset_scroll_region(term: &mut Terminal, region: bool) {
    if region {
        term.print("\x1b[r");
    }
}

/// `clrline`, over the signed row numbers the editor keeps.
fn clr_rows(term: &mut Terminal, begin: i64, end: i64) {
    if end < begin {
        return;
    }
    screen::clrline(term, begin.max(1) as usize, end.max(1) as usize);
}

/// The row `editor_draw_status` (`editor.c:1073-1197`) builds: the mode and the message on the left, the
/// caret and the line counter on the right, joined by as much blank as the grid still has. Returns
/// the row and its width in cells; the row is already cut at the grid's edge.
fn status_row(
    data: &EditorData,
    view: &View,
    ctx: &EditorCtx,
    key_insert: bool,
    cols: usize,
) -> (Vec<u8>, usize) {
    // `1102-1108`: an empty message is not an empty status row — the standard hints come back here,
    // measured under the mode the document's own display lines were split with.
    let hint = format!(
        "| 退出[\x1b[32mCtrl-X\x1b[33m] | [\x1b[32m{}\x1b[33m]",
        if data.width.is_fixed() {
            "定宽"
        } else {
            "变宽"
        }
    );
    let msg = if ctx.msg.is_empty() { &hint } else { &ctx.msg };

    let left = format!(
        "\x1b[1;44;33m[\x1b[32m{}\x1b[33m] {}",
        if key_insert { "插入" } else { "替换" },
        msg
    );
    let right = format!(
        " \x1b[33m[\x1b[32m{}\x1b[33m,\x1b[32m{}\x1b[33m] \
         第\x1b[32m{}\x1b[33m/\x1b[32m{}\x1b[33m行",
        view.row_pos,
        view.col_pos,
        ctx.line_cursor,
        data.total()
    );
    // `:1045, :1052`: each half is measured over its own buffer, whose size caps the count at two
    // message lengths.
    let measure = 2 * screen::MSG_EXT_MAX_LEN;
    let left_cols = text::split_line(left.as_bytes(), measure, true, data.width).display_len;
    let right_cols = text::split_line(right.as_bytes(), measure, true, data.width).display_len;
    let fill = cols.saturating_sub(left_cols + right_cols);

    let mut buffer = Vec::with_capacity(left.len() + right.len() + fill);
    buffer.extend_from_slice(left.as_bytes());
    buffer.resize(buffer.len() + fill, b' ');
    buffer.extend_from_slice(right.as_bytes());

    // `:1124-1125`: cut where the grid ends, both in bytes and in cells.
    let split = text::split_line(&buffer, cols, true, data.width);
    buffer.truncate(split.bytes);
    (buffer, split.display_len)
}

/// `editor_draw_status` (`editor.c:1073-1197`): the row on the last screen line, written whole the first
/// time and afterwards only from the first column that differs, and the cursor put back where the
/// editor keeps it.
async fn draw_status(
    term: &mut Terminal,
    data: &EditorData,
    view: &View,
    ctx: &mut EditorCtx,
    key_insert: bool,
    rows: i64,
    cols: usize,
) {
    let (buffer, display_len) = status_row(data, view, ctx, key_insert, cols);

    // `:1127-1181`: with the row known, only the tail that changed goes out. The cut is made at an
    // atom boundary — the byte offset the prefix measures in cells — because half of a colour
    // sequence would restyle the rest of the row, so the attributes the skipped prefix established
    // are re-sent in front of the tail. Anything outside what `text::sgr_scan` models paints the row
    // whole instead.
    let mut col = 1usize;
    let mut paint: Vec<u8> = Vec::new();
    let mut partial = false;

    if ctx.status_width > 0 {
        let mut first_diff = buffer
            .iter()
            .zip(ctx.status_text.iter())
            .position(|(new, old)| new != old)
            .unwrap_or(buffer.len().min(ctx.status_text.len()));

        // Two different UTF-8 characters can share a leading byte, leaving the first
        // difference inside the character. Back up to its lead byte so a partial redraw
        // never starts a row with a continuation byte.
        while first_diff > 0 && first_diff < buffer.len() && (buffer[first_diff] & 0xc0) == 0x80 {
            first_diff -= 1;
        }

        if first_diff == buffer.len() && first_diff == ctx.status_text.len() {
            // `:1137-1144`: nothing on the row changed, but the caller still expects the caret put
            // back.
            term.moveto_signed(view.row_pos as i32, view.col_pos as i32);
            let _ = term.flush().await;
            return;
        }

        let pad = ctx.status_width.saturating_sub(display_len);
        let prefix_cells =
            text::split_line(&buffer[..first_diff], cols, true, data.width).display_len;

        match text::sgr_scan(&buffer, first_diff, data.width) {
            Some(sgr) => {
                paint = text::sgr_prefix(&sgr);
                paint.extend_from_slice(&buffer[first_diff..]);
                paint.resize(paint.len() + pad, b' ');
                paint.extend_from_slice(b"\x1b[m");
                col = prefix_cells + 1;
                partial = true;
            }
            // `editor.c:1158-1167` (`2f1a58b`): no prefix can be put in front of a partial write
            // when the colour run around the divergence could not be reconstructed, so the whole row
            // goes out. Saying so keeps a silent return to full-row output visible.
            None => tracing::error!(
                "editor_draw_status() falls back to a whole row: the SGR run at byte {first_diff} could not be reconstructed"
            ),
        }
    }

    if !partial {
        // `:1183-1185`: the whole row, blanked out to the edge of the grid. C's refusal when the
        // tail does not fit its `diff` buffer lands here too, and a vector has no such limit.
        paint = buffer.clone();
        paint.resize(paint.len() + cols.saturating_sub(display_len), b' ');
        paint.extend_from_slice(b"\x1b[m");
        col = 1;
    }

    ctx.status_text = buffer;
    ctx.status_width = display_len;

    term.moveto(rows as usize, col);
    term.print_bytes(&paint);
    term.moveto_signed(view.row_pos as i32, view.col_pos as i32);
    let _ = term.flush().await;
}

/// `editor_col_at_byte` (`907-938`): the 1-based display column of the byte at `byte_pos`
/// inside one display line. `split_line` gives the byte offset of a display prefix, so the
/// widest prefix not past `byte_pos` is found by bisection; a `byte_pos` past the row's last
/// prefix is one column past `width`.
fn editor_col_at_byte(
    line: &[u8],
    byte_pos: i64,
    width: usize,
    mode: impl Into<text::WidthMode>,
) -> i64 {
    let mode = mode.into();
    if byte_pos <= 0 {
        return 1;
    }

    let (mut lo, mut hi) = (0usize, width);
    while lo < hi {
        let mid = (lo + hi + 1) / 2;
        let offset = text::split_line(line, mid, false, mode).bytes as i64;
        if offset <= byte_pos {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }

    let offset = text::split_line(line, lo, false, mode).bytes as i64;
    if offset >= byte_pos {
        lo as i64 + 1
    } else {
        width as i64 + 1
    }
}

/// `editor_preview`'s opening (`editor.c:2557-2627`): the document as one buffer, and how far
/// into its rendering the editor's window top lies. The window's first line is what the pager
/// opens on, so the first page holds the text the user was looking at.
///
/// The C preview runs the buffer through `bbs_backend_content_to_lml` before rendering it
/// (`editor.c:1959`/`:1969`): under the phpbb backend the editor holds BBCode, which must become
/// LML first, while a leafok buffer already is LML. The cut walk stays on the raw buffer so the
/// logical line boundary is the one the user sees; only the two `lml::render` inputs convert.
fn preview_source(
    data: &EditorData,
    view: &View,
    cols: usize,
    backend_kind: Backend,
) -> Option<(Vec<u8>, Vec<u8>, i64)> {
    let src_len: usize = data.rows.iter().map(|r| r.len).sum();
    let src = data.save(src_len + 1)?;
    // `lml_buf_size` (`editor.c:1913`): big enough that the conversion never truncates the buffer.
    let lml_buf = src_len * 2 + 64;

    // A tag never spans a line end, so the prefix ending just after the previous line feed
    // renders to a prefix of the full rendering, and its length is the offset the pager starts
    // at.
    let mut first_line = view.top_line() + SCREEN_BEGIN_ROW;
    if first_line < 0 {
        first_line = 0;
    }
    if first_line >= data.total() as i64 {
        first_line = data.total() as i64 - 1;
    }

    let mut cut = 0usize;
    for row in &data.rows[..first_line.max(0) as usize] {
        cut += row.len;
    }
    // Walk back to the start of the logical line: `cut` is already just past its line feed.
    while cut > 0 && src[cut - 1] != b'\n' {
        cut -= 1;
    }

    let rendered_top = if cut > 0 {
        let prefix =
            backend::content_to_lml(backend_kind, &String::from_utf8_lossy(&src[..cut]), lml_buf);
        lml::render(
            prefix.as_bytes(),
            lml::ARTICLE_CONTENT_MAX_LEN,
            cols as i64,
            false,
            text::WIDTH_MODE_WIDEST,
        )
        .len() as i64
    } else {
        0
    };
    let lml_src =
        backend::content_to_lml(backend_kind, &String::from_utf8_lossy(&src), lml_buf).into_bytes();
    Some((src, lml_src, rendered_top))
}

/// The pager's line table for one rendering of the preview, and the row the page opens on.
fn preview_first_page(render: &[u8], rendered_top: i64, cols: usize) -> (text::Wrapped, i64) {
    let wrapped = text::split_data_lines(
        render,
        cols + 1,
        true,
        text::WIDTH_MODE_WIDEST,
        MAX_SPLIT_FILE_LINES - 1,
    );
    let line_total = wrapped.count() as i64;
    let mut line_start = 0i64;
    if line_total > 0 {
        while line_start < line_total
            && (wrapped.offsets[line_start as usize] as i64) < rendered_top
        {
            line_start += 1;
        }
        if line_start >= line_total {
            line_start = line_total - 1;
        }
    }
    (wrapped, line_start)
}

/// `editor_preview` (`editor.c:2495-2696`): show the text the way the article reader will. The
/// LML tags render into ANSI, the rows are split by the article cache's own function and width,
/// and the pager opens on the line at the top of the editor's window. A resize re-renders at
/// the new width and keeps the top line's relative position, the way the article list does
/// across its width buckets.
async fn editor_preview(
    term: &mut Terminal,
    session: &mut Session,
    data: &EditorData,
    view: &View,
) {
    let Some((src, lml_src, rendered_top)) =
        preview_source(data, view, term.cols(), session.state.backend())
    else {
        tracing::error!("editor_preview() serialize error");
        return;
    };

    let region = session.config.editor_scroll_region;
    // A full first page ends with a line feed on the region's bottom margin, which would scroll
    // the region and push the first line off the screen: the pager is an ordinary window.
    reset_scroll_region(term, region);

    // The row the last pager call left the page on; a resize re-renders and resumes there.
    let mut page_start: i64 = 0;
    let mut first = true;
    let mut top_total: i64 = 0;
    loop {
        let render = lml::render(
            &lml_src,
            lml::ARTICLE_CONTENT_MAX_LEN,
            term.cols() as i64,
            false,
            text::WIDTH_MODE_WIDEST,
        );
        let (wrapped, mut page) = preview_first_page(&render, rendered_top, term.cols());
        let line_total = wrapped.count() as i64;
        if line_total <= 0 {
            tracing::error!("editor_preview() split error: {line_total} lines");
            break;
        }

        if first {
            first = false;
        } else {
            // The same top line's relative position in the re-rendered text.
            page = if top_total > 0 {
                page_start * line_total / top_total
            } else {
                0
            };
            page = page.clamp(0, line_total - 1);
        }

        top_total = line_total;
        let mut ret = screen::display_data_ex(
            term,
            &render,
            &wrapped,
            0,
            session,
            DATA_READER_HELP(),
            MAX_USER_IDLE_TIME,
            Some(&mut page),
        )
        .await;
        // `editor.c:2000-2008`: the link page takes the `[article N]` links of the document
        // source (not its LML rendering), and the preview redraws as after a resize.
        if ret == screen::KEY_CTRL_A {
            let mut meta = crate::text_meta::TextMeta::new();
            meta.extract_articles(&src);
            crate::link_page::show(term, session, &meta).await;
            ret = KEY_RESIZE;
        }
        // `display_data_ex` leaves the row it started from in `page`, which is what the next
        // render has to keep its relative position by.
        page_start = page;
        if ret != KEY_RESIZE || term.is_exiting() {
            break;
        }
    }

    // The editor keeps the region it entered with, whether or not the pager ran.
    if region {
        apply_scroll_region(term, term.rows() as i64);
    }
}

/// Absolute byte offset of (line, offset inside that display line) (`b13046e`).
fn abs_offset(data: &EditorData, line: i64, offset_in_line: i64) -> i64 {
    data.rows
        .iter()
        .take(line.max(0) as usize)
        .map(|r| r.len as i64)
        .sum::<i64>()
        + offset_in_line
}

/// A block is the byte range `[begin, end)` of the document. It follows the text when bytes are
/// inserted at or before it, so the marks keep pointing at what was selected (`b13046e`).
fn block_adjust(begin: &mut i64, end: &mut i64, at_offset: i64, delta: i64) {
    if *begin < 0 || delta == 0 {
        return;
    }
    if at_offset <= *begin {
        *begin += delta;
        *end += delta;
    } else if at_offset < *end {
        *end += delta;
    }
    if *begin < 0 {
        *begin = 0;
    }
    if *end < *begin {
        *begin = -1;
        *end = -1;
    }
}

/// Apply a run of contiguous insertions once before the block range is read or painted.
/// A pending offset is -1 when there is no run waiting to be applied.
fn block_pending_flush(
    begin: &mut i64,
    end: &mut i64,
    pending_at: &mut i64,
    pending_delta: &mut i64,
) {
    if *pending_at >= 0 {
        block_adjust(begin, end, *pending_at, *pending_delta);
        *pending_at = -1;
        *pending_delta = 0;
    }
}

/// Display lines a stretch of text occupies once it is split the way the insert splits a data
/// line (`9705c33`). A line feed at the very end closes the data line it ends, so the empty line
/// it would open in the next data line is not counted.
fn text_display_lines(text: &[u8], cols: i64, mode: impl Into<text::WidthMode>) -> i64 {
    let mode = mode.into();
    let mut lines = 0i64;
    let mut rest = text;
    loop {
        let split = text::split_line(rest, cols.max(1) as usize, false, mode);
        if split.bytes == 0 {
            lines += 1;
            break;
        }
        lines += 1;
        rest = &rest[split.bytes..];
        if rest.is_empty() {
            if split.eol {
                // The empty tail the line feed opens: C's loop re-splits once more on end of
                // line, which splits nothing and counts the empty line.
                lines += 1;
            }
            break;
        }
    }
    if text.last() == Some(&b'\n') && lines > 1 {
        lines -= 1;
    }
    lines
}

/// ESC block commands (`b13046e`, `fdc858f`, `9705c33`). The head is the caret, the tail the
/// character before it, so the range is `[head, tail)`. Copy keeps the bytes in the session's
/// clipboard; paste feeds them back through the keyboard queue, so the editor loop types them
/// and they get the same splitting, scrolling and caret handling as a terminal paste. A paste
/// that would cross the line cap is refused whole instead of meeting the silent walls.
#[allow(clippy::too_many_arguments)]
fn block_command(
    cmd: u32,
    data: &mut EditorData,
    view: &mut View,
    rows: i64,
    clip: &mut Vec<u8>,
    ins: &mut InsQueue,
    msg: &mut String,
    block: &mut (i64, i64),
) {
    // A command starts a new message; only a refusal or a completed delete writes one.
    msg.clear();
    let (begin, end) = block;
    let mut line = view.cursor_line();
    if line < 0 {
        line = 0;
    }
    if line >= data.total() as i64 {
        line = data.total() as i64 - 1;
    }
    let (offset_in, _) = data.col_to_offset(line, view.col_pos);
    let offset_in = offset_in as i64;
    let abs = abs_offset(data, line, offset_in);

    match cmd {
        ESC_BLOCK_BEGIN => {
            // Both ends are the caret itself: no sequence in front of or behind it is absorbed
            *begin = abs;
            if *end < *begin {
                *end = *begin;
            }
        }
        ESC_BLOCK_END => {
            if *begin < 0 {
                *begin = abs;
            }
            *end = abs;
            if *end < *begin {
                std::mem::swap(begin, end);
            }
        }
        ESC_BLOCK_CLEAR => {
            *begin = -1;
            *end = -1;
        }
        ESC_BLOCK_DELETE => {
            if *begin < 0 || *end <= *begin {
                tracing::debug!("Delete refused: no block marked");
                return;
            }
            let (offset_in, _) = data.col_to_offset(line, view.col_pos);
            let caret = abs_offset(data, line, offset_in as i64);
            // The end is inclusive for this check, unlike the half-open copy/paste range.
            if caret < *begin || caret > *end {
                *msg = "| \x1b[31m光标不在块内\x1b[33m".to_string();
                return;
            }

            let mut delete_line = 0i64;
            let mut delete_prefix = 0i64;
            while delete_line + 1 < data.total() as i64
                && *begin >= delete_prefix + data.display_line_length(delete_line) as i64
            {
                delete_prefix += data.display_line_length(delete_line) as i64;
                delete_line += 1;
            }
            let mut delete_offset = *begin - delete_prefix;
            let mut remaining = *end - *begin;
            let mut last_updated = 0i64;
            while remaining > 0 {
                let line_len = data.display_line_length(delete_line) as i64;
                let whole_line = delete_offset == 0 && line_len > 0 && remaining >= line_len;
                let deleted = data.delete(
                    &mut delete_line,
                    &mut delete_offset,
                    &mut last_updated,
                    whole_line,
                    false,
                );
                if deleted <= 0 {
                    break;
                }
                remaining -= deleted;
            }
            // A partially deleted block still loses its marks.
            *begin = -1;
            *end = -1;
            if data.total() > 0 {
                delete_line = delete_line.clamp(0, data.total() as i64 - 1);
                view.col_pos = editor_col_at_byte(
                    data.display_line(delete_line),
                    delete_offset,
                    data.display_line_width(delete_line),
                    data.width,
                );
                view.place_line(
                    rows - SCREEN_BEGIN_ROW,
                    data.total() as i64,
                    delete_line,
                    rows,
                );
            }
            if remaining <= 0 {
                *msg = "| \x1b[32m块已删除\x1b[33m".to_string();
            }
        }
        ESC_BLOCK_COPY => {
            if *begin < 0 || *end < *begin {
                tracing::debug!("Copy refused: no block marked");
                return;
            }
            let len = *end - *begin;
            if len > EDITOR_CLIP_MAX_LEN as i64 {
                tracing::error!("Copy refused: block of {len} bytes exceeds {EDITOR_CLIP_MAX_LEN}");
                *msg = "| \x1b[31m块过大\x1b[33m".to_string();
                return;
            }

            clip.clear();
            let mut line_start = 0i64;
            for i in 0..data.total() {
                if line_start >= *end {
                    break;
                }
                let row_len = data.rows[i].len as i64;
                if line_start + row_len > *begin {
                    let from = (*begin - line_start).max(0) as usize;
                    let to = (*end - line_start).min(row_len) as usize;
                    let row = data.display_line(i as i64);
                    clip.extend_from_slice(&row[from..to]);
                }
                line_start += row_len;
            }
        }
        ESC_BLOCK_PASTE => {
            if clip.is_empty() {
                tracing::debug!("Paste refused: nothing copied");
                return;
            }

            // The cap counts display lines, so what matters is how many this paste adds at the
            // caret: the data line it lands on is cut into prefix + clipboard + suffix and the
            // result is split the way the insert will split it, not the clipboard on its own.
            let mut lo = line;
            while lo > 0 && !data.display_line(lo - 1).ends_with(b"\n") {
                lo -= 1;
            }
            let mut hi = line;
            while hi + 1 < data.total() as i64 && !data.display_line(hi).ends_with(b"\n") {
                hi += 1;
            }

            let mut line_start = 0i64;
            let mut line_len = 0i64;
            for i in lo..=hi {
                line_len += data.rows[i as usize].len as i64;
                if i < line {
                    line_start += data.rows[i as usize].len as i64;
                }
            }
            line_start += offset_in;

            // The rows of the data line are one buffer in C; here they are slices of the lines,
            // so the two are re-assembled from them.
            let mut old_doc = Vec::with_capacity(line_len as usize);
            for i in lo..=hi {
                old_doc.extend_from_slice(data.display_line(i));
            }
            let mut joined = Vec::with_capacity(line_len as usize + clip.len());
            let at = line_start.clamp(0, old_doc.len() as i64) as usize;
            joined.extend_from_slice(&old_doc[..at]);
            joined.extend_from_slice(clip);
            joined.extend_from_slice(&old_doc[at..]);

            let old_lines = text_display_lines(&old_doc, data.cols as i64, data.width);
            let new_lines = text_display_lines(&joined, data.cols as i64, data.width);

            // Each cut the insert makes at a data line boundary can add one display line of its own
            let lines = (new_lines - old_lines).max(0)
                + (line_len + clip.len() as i64) / MAX_EDITOR_DATA_LINE_LENGTH as i64;

            if data.total() as i64 + lines > MAX_EDITOR_DATA_LINES as i64 {
                tracing::error!(
                    "Paste refused: {lines} lines over the cap (total {} of {MAX_EDITOR_DATA_LINES})",
                    data.total()
                );
                *msg = "| \x1b[31m空间不足，粘贴取消\x1b[33m".to_string();
                return;
            }

            // A line feed is typed as the CR the input layer uses for a line break.
            let bytes: Vec<u8> = clip
                .iter()
                .map(|b| if *b == b'\n' { b'\r' } else { *b })
                .collect();
            ins.put(&bytes);
        }
        _ => {}
    }
}

/// `editor_recovery_path` (`editor.c:2295-2314`): the draft file of the logged-in user. A guest
/// has no draft, which also keeps the testers (empty username) away from the disk.
fn recovery_path(session: &Session, suffix: &str) -> Option<std::path::PathBuf> {
    if session.username.is_empty() {
        return None;
    }
    Some(
        session
            .root
            .join(VAR_EDIT_TEMP_DIR())
            .join(format!("{}{suffix}", session.username)),
    )
}

/// `editor_recovery_write` (`editor.c:2314-2384`): the buffer through a temporary name first,
/// so the file the next session offers is never a half-written one, and the previous draft kept
/// as one generation of history.
fn recovery_write(session: &Session, data: &EditorData) -> Option<i64> {
    let path = recovery_path(session, "")?;
    let path_tmp = recovery_path(session, ".tmp")?;
    let path_bak = recovery_path(session, ".bak")?;

    let len: usize = data.rows.iter().map(|r| r.len).sum();
    let text = data.save(len + 1)?;

    let mut tmp = std::fs::File::create(&path_tmp).ok()?;
    if let Err(err) = std::io::Write::write_all(&mut tmp, &text[..len]) {
        tracing::error!("write({}) error: {err}", path_tmp.display());
        let _ = std::fs::remove_file(&path_tmp);
        return None;
    }
    drop(tmp);

    let _ = std::fs::remove_file(&path_bak);
    if let Err(err) = std::fs::rename(&path, &path_bak)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::error!("rename({}) error: {err}", path.display());
    }
    if let Err(err) = std::fs::rename(&path_tmp, &path) {
        tracing::error!("rename({}) error: {err}", path_tmp.display());
        return None;
    }

    Some(len as i64)
}

/// `editor_recovery_discard_tmp`: throw away the throttled copy; a draft already offered to the
/// user is left alone.
fn recovery_discard_tmp(session: &Session) {
    if let Some(path) = recovery_path(session, ".tmp") {
        let _ = std::fs::remove_file(path);
    }
}

/// `editor_recovery_clear`: the draft has been taken or dropped.
fn recovery_clear(session: &Session) {
    for suffix in ["", ".tmp", ".bak"] {
        if let Some(path) = recovery_path(session, suffix) {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// `editor_recovery_offer` (`editor.c:2416-2488`): when an editor starts with an empty document,
/// offer the draft an abnormal end left behind. The prompt follows the other menus of the
/// session: a default in brackets, `CR` takes it, and a key outside the choices is ignored.
async fn recovery_offer(term: &mut Terminal, session: &Session) -> Option<Vec<u8>> {
    let path = recovery_path(session, "")?;
    if !path.exists() {
        return None; // No draft: no question
    }

    crate::screen::clearscr(term);
    term.moveto(term.rows(), 1);
    term.clrtoeol();
    term.print("(L)载入, (D)丢弃 or (N)下次再询问? [N]: ");
    let _ = term.flush().await;

    const KEY_L: u32 = b'L' as u32;
    const KEY_D: u32 = b'D' as u32;
    const KEY_N: u32 = b'N' as u32;

    loop {
        if session.state.is_exiting() {
            return None;
        }
        let ch = term.read_key_wait(MAX_USER_IDLE_TIME).await;
        let up = if ch < 256 {
            (ch as u8).to_ascii_uppercase() as u32
        } else {
            ch
        };
        match up {
            KEY_NULL | KEY_TIMEOUT => return None,
            CR | KEY_N => return None, // Keep the draft for the next time
            KEY_L => {
                let text = match std::fs::read(&path) {
                    Ok(text) => text,
                    Err(err) => {
                        tracing::error!("read({}) error: {err}", path.display());
                        return None;
                    }
                };
                recovery_clear(session); // The draft has been taken
                return Some(text);
            }
            KEY_D => {
                recovery_clear(session);
                return None;
            }
            _ => continue,
        }
    }
}

/// The `cleanup:` half of the recovery (`editor.c:3292-3307`): a session that ends without the
/// caller's confirmation leaves its draft behind, but only when this session actually changed
/// the document; a normal exit only clears an intermediate file a killed earlier run may have
/// left.
fn recovery_finish(session: &Session, data: &EditorData, ch: u32, edited: bool) {
    if ch == KEY_NULL || ch == KEY_TIMEOUT || ch == 0 {
        let non_empty = data.total() > 1 || data.display_line_length(0) > 0;
        if edited && non_empty {
            let _ = recovery_write(session, data);
        }
    } else {
        recovery_discard_tmp(session);
    }
}

/// `editor_display` (`1183-1905`): the full-screen edit of `data`.
///
/// The return is C's last key — `Ctrl-W`/`Ctrl-X` when the user left the way they should,
/// [`KEY_NULL`] or [`KEY_TIMEOUT`] when the connection or the idle limit ended it. C's
/// callers ignore it and ask their own question afterwards, which is what
/// [`crate::post`] does too; the value is kept because a port that can tell a saved body from
/// a dropped connection is worth the extra return.
///
/// # Deviations from C
///
/// * `show_help` (`1185`) was a process-wide `static int` guarding the help pager against
///   re-entering the editor. One task owns one editor here, so the flag has nothing to
///   guard and the refresh C falls through to is done directly.
/// * `1854-1858` catches a negative display-line length. Rust cannot produce one.
/// * `MIN`/`MAX` of C's `long`s are the same over [`i64`]; the array indexes they produce are
///   clamped to the document, where C would have read past `p_display_lines`.
pub async fn editor_display(
    term: &mut Terminal,
    session: &mut Session,
    data: &mut EditorData,
) -> u32 {
    // C reads `screen_rows`/`screen_cols` live but freezes `screen_row_total` at entry
    // (`1196`); only a resize or the `F1`/`F5` refresh re-derives it (`1746`, `1812`). The
    // snapshot is refreshed on every pass through the outer loop, which is where a resize lands.
    let mut rows = term.rows() as i64;
    let mut row_total = rows - SCREEN_BEGIN_ROW;
    let mut view = View::new(rows);

    // An empty buffer has not been typed in yet: offer the draft an abnormal end left behind
    // (`22e8fd6`). C reloads the same object; a failed reload cannot happen here.
    if data.total() == 1
        && data.display_line_length(0) == 0
        && let Some(text) = recovery_offer(term, session).await
    {
        *data = EditorData::load(&text, data.width, data.cols);
    }
    let mut ctx = EditorCtx::default();
    let mut key_insert = true;
    let mut ch: u32 = 0;
    // `input_str`, the bytes of the character about to be inserted.
    let mut input: Vec<u8> = Vec::new();
    // `tab_width`: the spaces a typed tab still owes; reset with every key read.
    let mut tab_width: i64;
    // The key that ends the edit, kept until the paint pass it interrupted is finished.
    let mut exit_key: Option<u32> = None;
    // `static time_t insert_error_tm` (`editor.c:2712`): the second the refused insert was last reported.
    let mut insert_error: Option<Instant> = None;
    // `editor_esc_key_handler`'s state and the bytes it inserts (`1214-1217`, `1219-1220`).
    let mut esc = EscState::default();
    let mut ins = InsQueue::default();
    // `BBS_editor_scroll_region` (`bbs.c:34`): the region the rest of this function keys on.
    let region = session.config.editor_scroll_region;
    // The marked block's byte range (`b13046e`); both ends negative when nothing is marked.
    let mut block_begin: i64 = -1;
    let mut block_end: i64 = -1;
    let mut block_pending_at: i64 = -1;
    let mut block_pending_delta: i64 = 0;
    let mut paint_block_offset: i64 = 0;
    let mut paint_block_line: i64 = -1;
    // `edited` (`6980d0c`): whether this session changed the document, which is what a recovery
    // draft is worth writing for.
    let mut edited = false;
    // `view_bulk` (`editor.c:2510`, `5da34eb`): `1` while a keystroke-driven page change is being
    // typed out without breaking to the redraw gate, `2` once the window has been re-anchored and
    // its tail still has to be cleared. Only reachable with a region — without one every such site
    // still breaks, as it always did.
    let mut view_bulk: u8 = 0;

    clr_rows(term, SCREEN_BEGIN_ROW, rows);
    status_row_dirty(&mut ctx);
    // `editor.c:2746-2748`: the region goes on before the first row is painted.
    if region {
        apply_scroll_region(term, rows);
    }
    // `msg[0] = '\0'` (`1680`): the message starts empty and the hints are built per draw.

    while !session.state.is_exiting() {
        rows = term.rows() as i64;
        let cols = term.cols() as i64;

        // The text area is behind when the window has run out of rows to paint.
        if view.paint_line >= data.total() as i64 || view.paint_row > view.paint_end_row {
            if view_bulk == 2 {
                // `editor.c:2752-2761`: deferred from the arming site, where `paint_row` was still
                // the top anchor — this pass stops at the first row it did not paint, and only below
                // it can older text survive. A pass that filled the region gives an empty range.
                view_bulk = 0;
                screen::clrregion(term, view.paint_row, region_bottom(rows));
            }
            if view.paint_row > view.paint_end_row {
                view.stale_from = SCREEN_BEGIN_ROW;
                view.stale_through = SCREEN_BEGIN_ROW - 1;
            }
            ctx.line_cursor = view.paint_line - view.paint_row + view.row_pos + 1;
            draw_status(term, data, &view, &mut ctx, key_insert, rows, cols as usize).await;

            // An exit key ends the edit only after the rows it left unpainted are drawn, so the
            // text the last keystroke changed is on the screen when control goes back. C stops at
            // `1508-1511` and leaves them blank.
            if let Some(ch) = exit_key {
                reset_scroll_region(term, region);
                recovery_finish(session, data, ch, edited);
                return ch;
            }

            tab_width = 0;
            input.clear();
            ch = igetch_t(term, &mut ins, MAX_USER_IDLE_TIME).await;

            // One keystroke, then the row that was typed on is repainted — which is what the
            // `break`s out of this loop are for.
            while !session.state.is_exiting() {
                if ch != KEY_NULL && ch != KEY_TIMEOUT {
                    session.last_access_tm = session::now();
                }

                // The editor's own ESC sequences; a question or its refusal lives in the message
                // part of the status row, so every change of it breaks out to redraw the row.
                match esc_key_handler(term, &mut ctx, ch, &mut esc, &mut ins) {
                    EscAction::Redraw => break,
                    EscAction::Swallow => {
                        ch = igetch_t(term, &mut ins, MAX_USER_IDLE_TIME).await;
                        continue;
                    }
                    EscAction::RunPreview => {
                        // The command consumed its ESC sequence; the preview is a full-screen
                        // sub-window, so the repaint behind it is the refresh `F5` asks for.
                        esc.cmd = ESC_NONE;
                        editor_preview(term, session, data, &view).await;
                        ch = KEY_F5;
                    }
                    EscAction::RunBlock => {
                        block_pending_flush(
                            &mut block_begin,
                            &mut block_end,
                            &mut block_pending_at,
                            &mut block_pending_delta,
                        );
                        let mut block = (block_begin, block_end);
                        block_command(
                            esc.cmd,
                            data,
                            &mut view,
                            rows,
                            &mut session.editor_clip,
                            &mut ins,
                            &mut ctx.msg,
                            &mut block,
                        );
                        (block_begin, block_end) = block;
                        esc.cmd = ESC_NONE;
                        // The marks changed what the text area shows: repaint it from the same
                        // top line.
                        row_total = rows - SCREEN_BEGIN_ROW;
                        view.paint_line -= view.paint_row - SCREEN_BEGIN_ROW;
                        view.paint_row = SCREEN_BEGIN_ROW;
                        clr_rows(term, SCREEN_BEGIN_ROW, rows);
                        status_row_dirty(&mut ctx);
                        break;
                    }
                    EscAction::Continue => {}
                }

                if ch == 0 {
                    // `:1828-1833`: a NUL byte from the terminal ends any pending ESC question.
                    msg_reset(&mut ctx);
                }

                // A tab is a space on the way in, and the editor fills the rest of the tab
                // stop before it reads another key.
                if ch == KEY_TAB {
                    ch = b' ' as u32;
                    tab_width = TAB_SIZE as i64 - (view.col_pos - 1) % TAB_SIZE as i64 - 1;
                }

                // The lead byte of a multi-byte character; the rest arrive on their own
                // `igetch(100)` calls (`1273-1297`).
                if ch < 256 && (ch as u8) & 0x80 != 0 {
                    input.clear();
                    let mut c: u8 = (ch as u8) & 0xf0;
                    while c & 0x80 != 0 {
                        input.push(ch as u8);
                        c = (c & 0x7f) << 1;
                        if c & 0x80 == 0 {
                            break;
                        }
                        ch = igetch(term, &mut ins, Duration::from_millis(100)).await;
                        if ch == KEY_NULL || ch == KEY_TIMEOUT {
                            tracing::debug!(
                                "Ignore {} bytes of incomplete UTF8 character",
                                input.len()
                            );
                            input.clear();
                            break;
                        }
                    }
                }

                // Printable text, `CR` and an `ESC` that carries itself as its escaped key all
                // go into the document; an `ESC` that opens a colour command is handled above.
                if (32..127).contains(&ch)
                    || input.len() >= 2
                    || ch == CR
                    || (ch == KEY_ESC && term.esc_arg() == KEY_ESC)
                {
                    // A block command's notice is one key old (`fdc858f`).
                    msg_reset(&mut ctx);
                    if let Err(e) = session.online_update(None).await {
                        tracing::error!("user_online_update(NULL) error: {e}");
                    }

                    if input.is_empty() {
                        input.push(ch as u8);
                    }

                    let display_line_in = view.cursor_line();
                    let offset_in = data.col_to_offset(display_line_in, view.col_pos).0 as i64;
                    let mut display_line_out = display_line_in;
                    let mut offset_out = offset_in;
                    view.last_updated_line = display_line_in;

                    let block_at = if block_begin >= 0 && key_insert && block_pending_at < 0 {
                        abs_offset(data, display_line_in, offset_in)
                    } else {
                        0
                    };

                    let mut overwritten = 0i64;
                    if !key_insert {
                        // `1322-1325`: overwrite mode deletes the character it is replacing, line
                        // feed included.
                        let n = data.delete(
                            &mut display_line_out,
                            &mut offset_out,
                            &mut view.last_updated_line,
                            false,
                            false,
                        );
                        if n < 0 {
                            tracing::error!("editor_data_delete() error");
                        } else {
                            overwritten = n;
                        }
                    }

                    let inserted = data.insert(
                        &mut display_line_out,
                        &mut offset_out,
                        &input,
                        &mut view.last_updated_line,
                    );
                    if inserted.is_err() {
                        // `editor.c:2881-2891`: one line per second, for the same reason as the full-array
                        // refusal inside `EditorData::insert` — every key after it meets the same
                        // wall. C's `static` lives in this function, which is one editor run here.
                        // The code is always the line-count one: C's `-1` is a null-pointer guard
                        // the port cannot reach.
                        if insert_error.is_none_or(|at| at.elapsed().as_secs() >= 1) {
                            insert_error = Some(Instant::now());
                            tracing::error!(
                                "editor_data_insert(str_len={}, ret=-2) error, display_line_total={} of {MAX_EDITOR_DATA_LINES}",
                                input.len(),
                                data.total()
                            );
                        }
                    } else {
                        if block_begin >= 0 {
                            if key_insert {
                                if block_pending_at < 0 {
                                    block_pending_at = block_at;
                                }
                                block_pending_delta += input.len() as i64 - overwritten;
                            } else {
                                let at = abs_offset(data, display_line_in, offset_in);
                                block_adjust(
                                    &mut block_begin,
                                    &mut block_end,
                                    at,
                                    input.len() as i64 - overwritten,
                                );
                            }
                        }
                        edited = true;
                        view.paint_end_row = (rows - 1)
                            .min(view.paint_row + view.last_updated_line - view.paint_line);
                        view.paint_line -= view.paint_row - view.row_pos;
                        view.paint_row = view.row_pos;

                        let scroll_rows = (display_line_out
                            - display_line_in
                            - (view.paint_end_row - view.paint_row))
                            .max(0);
                        if scroll_rows > 0 {
                            if region {
                                // `editor.c:2362-2371` (`5da34eb`): the line feeds scroll the region
                                // and touch nothing below it, so the status cache survives the
                                // typing burst instead of being marked dirty for every row pushed
                                // off the bottom.
                                term.moveto_signed(region_bottom(rows) as i32, 1);
                                for _ in 0..scroll_rows {
                                    term.print("\n");
                                }
                            } else {
                                term.moveto(rows as usize, 0);
                                term.clrtoeol();
                                status_row_dirty(&mut ctx);
                                for _ in 0..scroll_rows {
                                    term.print("\n");
                                }
                            }
                            view.paint_row -= scroll_rows;
                            if view.paint_row < SCREEN_BEGIN_ROW {
                                view.paint_line += SCREEN_BEGIN_ROW - view.paint_row;
                                view.paint_row = SCREEN_BEGIN_ROW;
                            }
                            view.row_pos = view.paint_end_row;
                        } else {
                            view.row_pos += display_line_out - display_line_in;
                        }

                        if offset_out != offset_in {
                            if display_line_out != display_line_in {
                                view.col_pos = 1;
                            }
                            if offset_out > 0 {
                                view.col_pos += if input.len() == 1 {
                                    1
                                } else {
                                    data.cells_of(&input) as i64
                                };
                            }
                        }
                        view.cover_stale();
                        view.note_stale();
                    }

                    if display_line_out != display_line_in {
                        // `editor.c:2957-2967` (`5da34eb`): with a region the page change is not a
                        // reason to stop typing — the bulk pass below re-anchors the window once the
                        // client goes quiet, so a paste repaints one page instead of one row per key.
                        if region {
                            view_bulk = 1;
                        } else {
                            break;
                        }
                    }

                    if ch == b' ' as u32 && tab_width > 0 {
                        tab_width -= 1;
                    } else {
                        // Keep reading while the client is still sending; paint as soon as it
                        // stops (`2809-2813`). An ESC command's queued bytes come out here too.
                        ch = igetch(term, &mut ins, Duration::ZERO).await;
                        if ch == KEY_NULL || ch == KEY_TIMEOUT {
                            break;
                        }
                    }

                    input.clear();
                    continue;
                }

                if ch == KEY_DEL || ch == BACKSPACE || ch == KEY_CTRL_K || ch == KEY_CTRL_Y {
                    if let Err(e) = session.online_update(None).await {
                        tracing::error!("user_online_update(NULL) error: {e}");
                    }

                    let mut del_line = false;
                    let mut exclude_lf = false;

                    if ch == BACKSPACE {
                        // At the very top of the document there is nothing back to.
                        if view.cursor_line() <= 0 && view.col_pos <= 1 {
                            break;
                        }
                        let display_len =
                            data.col_to_offset(view.cursor_line(), view.col_pos).1 as i64;
                        view.col_pos = display_len;
                        // `1428-1431`: the cursor is on the first cell, so it backs onto the
                        // last cell of the row above. `row_pos` is already decremented when C
                        // reads the width, so it reads the row the cursor just landed on.
                        if view.col_pos < 1 && view.cursor_line() >= 0 {
                            view.row_pos -= 1;
                            view.col_pos =
                                data.display_line_width(view.cursor_line()).max(1) as i64;
                        }
                    } else if ch == KEY_CTRL_K {
                        // `1432-1435`: `Ctrl-K` kills the text of the row and keeps its line
                        // feed, so the row is left standing empty.
                        del_line = true;
                        exclude_lf = true;
                    } else if ch == KEY_CTRL_Y {
                        view.col_pos = 1;
                        del_line = true;
                    }

                    let display_line_in = view.cursor_line();
                    let (offset_in, display_len) =
                        data.col_to_offset(display_line_in, view.col_pos);
                    let offset_in = offset_in as i64;
                    let mut display_line_out = display_line_in;
                    let mut offset_out = offset_in;

                    // A block command's notice is one key old (`fdc858f`).
                    msg_reset(&mut ctx);
                    block_pending_flush(
                        &mut block_begin,
                        &mut block_end,
                        &mut block_pending_at,
                        &mut block_pending_delta,
                    );
                    let str_len = data.delete(
                        &mut display_line_out,
                        &mut offset_out,
                        &mut view.last_updated_line,
                        del_line,
                        exclude_lf,
                    );
                    if str_len < 0 {
                        tracing::error!("editor_data_delete() error: {str_len}");
                    } else {
                        if block_begin >= 0 {
                            let block_at = abs_offset(data, display_line_in, offset_in);
                            block_adjust(&mut block_begin, &mut block_end, block_at, -str_len);
                        }
                        if str_len > 0 {
                            edited = true;
                        }
                        view.col_pos = display_len as i64 + 1;

                        view.paint_end_row = (rows - 1)
                            .min(view.paint_row + view.last_updated_line - view.paint_line);
                        view.paint_line -= view.paint_row - view.row_pos;
                        view.paint_row = view.row_pos;

                        if view.paint_row < SCREEN_BEGIN_ROW {
                            view.paint_row = SCREEN_BEGIN_ROW;
                            view.row_pos = SCREEN_BEGIN_ROW;
                            view.paint_end_row = rows - 1;
                        }

                        // The cursor ran past the end of the document: pull the window back
                        // to it (`1468-1478`).
                        if view.paint_line + (row_total - view.paint_row) >= data.total() as i64
                            && data.total() > row_total as usize
                        {
                            let scroll_rows = (view.paint_line
                                - (view.paint_row - SCREEN_BEGIN_ROW))
                                - (data.total() as i64 - row_total);
                            view.paint_line = data.total() as i64 - row_total;
                            view.row_pos += scroll_rows;
                            view.paint_row = SCREEN_BEGIN_ROW;
                            view.paint_end_row = rows - 1;
                        }

                        view.cover_stale();
                        clr_rows(term, view.paint_row, view.paint_end_row);
                        view.note_stale();
                    }

                    if display_line_out != display_line_in {
                        // `editor.c:3063-3079` (`5da34eb`): the delete path arms the same bulk pass.
                        if region {
                            view_bulk = 1;
                        } else {
                            break;
                        }
                    }

                    // `1489`: the delete path drains the client, and an ESC command's queued
                    // bytes, with the same zero wait.
                    ch = igetch(term, &mut ins, Duration::ZERO).await;
                    if ch == KEY_NULL || ch == KEY_TIMEOUT {
                        break;
                    }

                    input.clear();
                    continue;
                }

                let mut input_ok = true;
                match ch {
                    KEY_NULL => {
                        tracing::debug!("KEY_NULL");
                        exit_key = Some(ch);
                        break;
                    }
                    KEY_TIMEOUT => {
                        tracing::debug!("User input timeout");
                        exit_key = Some(ch);
                        break;
                    }
                    KEY_CTRL_W | KEY_CTRL_X => {
                        exit_key = Some(ch);
                        break;
                    }
                    KEY_CTRL_S | KEY_CTRL_LEFT => view.col_pos = 1,
                    KEY_CTRL_E | KEY_CTRL_RIGHT => {
                        if view.cursor_line() == data.total() as i64 - 1 {
                            view.col_pos = data.display_line_width(view.cursor_line()) as i64 + 1;
                        } else {
                            view.col_pos =
                                data.display_line_width(view.cursor_line()).max(1) as i64;
                        }
                    }
                    KEY_CTRL_T | KEY_CTRL_UP => {
                        view.row_pos = SCREEN_BEGIN_ROW;
                        view.clamp_col(data);
                    }
                    KEY_CTRL_B | KEY_CTRL_DOWN => {
                        if data.total() < row_total as usize {
                            view.row_pos = data.total() as i64;
                        } else {
                            view.row_pos = rows - 1;
                        }
                        let width = data.display_line_width(view.cursor_line()) as i64;
                        if view.paint_line + (row_total - (view.paint_row - SCREEN_BEGIN_ROW))
                            >= data.total() as i64
                        {
                            view.col_pos = view.col_pos.min(width + 1);
                        } else {
                            view.col_pos = view.col_pos.min(width.max(1));
                        }
                    }
                    KEY_INS => key_insert = !key_insert,
                    KEY_HOME => {
                        view.row_pos = 1;
                        view.col_pos = 1;
                        if view.paint_line - view.paint_row >= 0 {
                            view.paint_line = 0;
                            view.paint_row = SCREEN_BEGIN_ROW;
                            view.paint_end_row = rows - 1;
                            clr_rows(term, view.paint_row, rows);
                            status_row_dirty(&mut ctx);
                        }
                    }
                    KEY_END => {
                        if data.total() < row_total as usize {
                            view.row_pos = data.total() as i64;
                            view.col_pos = data.display_line_width(view.cursor_line()) as i64 + 1;
                        } else {
                            view.paint_line = data.total() as i64 - row_total;
                            view.paint_row = SCREEN_BEGIN_ROW;
                            view.paint_end_row = rows - 1;
                            view.row_pos = rows - 1;
                            view.col_pos = data.display_line_width(view.cursor_line()) as i64 + 1;
                            clr_rows(term, view.paint_row, rows);
                            status_row_dirty(&mut ctx);
                        }
                    }
                    KEY_LEFT => {
                        if !view.left(data, cols) {
                            view.up(data, rows);
                        }
                    }
                    KEY_UP => view.up(data, rows),
                    KEY_RIGHT => {
                        if !view.right(data) {
                            view.down(data, term, row_total, &mut ctx, region);
                        }
                    }
                    KEY_DOWN => view.down(data, term, row_total, &mut ctx, region),
                    KEY_PGUP => {
                        if view.paint_line - view.paint_row >= 0 {
                            view.paint_line -=
                                (row_total - 1) + (view.paint_row - SCREEN_BEGIN_ROW);
                            view.paint_line = view.paint_line.max(0);
                            view.paint_row = SCREEN_BEGIN_ROW;
                            view.paint_end_row = rows - 1;
                            view.clamp_col(data);
                            clr_rows(term, view.paint_row, rows);
                            status_row_dirty(&mut ctx);
                        }
                    }
                    KEY_PGDN => {
                        if view.paint_line + row_total - (view.paint_row - SCREEN_BEGIN_ROW)
                            < data.total() as i64
                        {
                            view.paint_line +=
                                (row_total - 1) - (view.paint_row - SCREEN_BEGIN_ROW);
                            if view.paint_line + row_total > data.total() as i64 {
                                view.paint_line = data.total() as i64 - row_total;
                            }
                            view.paint_row = SCREEN_BEGIN_ROW;
                            view.paint_end_row = rows - 1;
                            view.clamp_col(data);
                            clr_rows(term, view.paint_row, rows);
                            status_row_dirty(&mut ctx);
                        }
                    }
                    // `1731-1798`: re-split the text at the new width and find the cursor
                    // back on the byte of text it was standing on.
                    KEY_RESIZE => {
                        // A narrower client would wrap every drawn line, the bottom hint
                        // included.
                        if screen::screen_wait_min_size(term).await < 0 {
                            exit_key = Some(KEY_NULL);
                            break;
                        }

                        let new_rows = term.rows() as i64;
                        // The navigation below reads the new grid from now on (`1745-1746`).
                        row_total = new_rows - SCREEN_BEGIN_ROW;

                        // Remember where the cursor is as a byte of text, so it can be
                        // found back after the lines are re-split at the new width.
                        let mut line_abs = view.cursor_line();
                        line_abs = line_abs.clamp(0, data.total() as i64 - 1);
                        let mut byte_pos: i64 = (0..line_abs)
                            .map(|i| data.display_line_length(i) as i64)
                            .sum();
                        byte_pos += data.col_to_offset(line_abs, view.col_pos).0 as i64;

                        data.reload(term.cols());

                        let mut prefix = 0i64;
                        let mut i = 0i64;
                        while i + 1 < data.total() as i64
                            && byte_pos >= prefix + data.display_line_length(i) as i64
                        {
                            prefix += data.display_line_length(i) as i64;
                            i += 1;
                        }
                        view.col_pos = editor_col_at_byte(
                            data.display_line(i),
                            byte_pos - prefix,
                            data.display_line_width(i),
                            data.width,
                        );

                        view.paint_line = (i - (view.row_pos - SCREEN_BEGIN_ROW)).max(0);
                        // Keep no blank rows under the text (`1785-1788`): scroll up as far as
                        // the end of the text allows, so a text shorter than the new grid is
                        // anchored at the top and `down` is never handed a line past the text.
                        view.paint_line = view
                            .paint_line
                            .min((data.total() as i64 - row_total).max(0));
                        view.paint_row = SCREEN_BEGIN_ROW;
                        view.paint_end_row = new_rows - 1;
                        view.row_pos = i - view.paint_line + SCREEN_BEGIN_ROW;
                        if view.row_pos > row_total {
                            // The row the cursor had is below the new grid (`1792-1796`).
                            view.paint_line += view.row_pos - row_total;
                            view.row_pos = row_total;
                        }
                        screen::clearscr(term);
                        status_row_dirty(&mut ctx);
                        // `editor.c:1700-1703` (`5da34eb`): the region is a row range, so a grid that
                        // changed height has to have it re-set.
                        if region {
                            apply_scroll_region(term, new_rows);
                        }
                    }
                    // The help file, then the same refresh `F5` asks for — C reaches it by
                    // falling out of the `F1` case without a `break`.
                    KEY_CTRL_Q | KEY_F1 => {
                        // The pager fills the screen, so the editor's scrolling region has to
                        // be off while it runs or its last line feed would scroll the first
                        // row away (`360488d`).
                        reset_scroll_region(term, region);
                        session.display_file(term, DATA_EDITOR_HELP(), 1).await;
                        if region {
                            apply_scroll_region(term, rows);
                        }
                        view.refresh(term, &mut row_total, data.total() as i64, &mut ctx);
                    }
                    KEY_F5 => view.refresh(term, &mut row_total, data.total() as i64, &mut ctx),
                    0 => status_row_dirty(&mut ctx),
                    _ => input_ok = false,
                }

                if let Err(e) = session.online_update(None).await {
                    tracing::error!("user_online_update(NULL) error: {e}");
                }

                if input_ok {
                    break;
                }

                ch = igetch_t(term, &mut ins, MAX_USER_IDLE_TIME).await;
            }

            block_pending_flush(
                &mut block_begin,
                &mut block_end,
                &mut block_pending_at,
                &mut block_pending_delta,
            );

            if view_bulk == 1 {
                // `editor.c:2498-2506` (`5da34eb`): the client went quiet, so the window is put back
                // on the row the cursor reached, exactly as `Ctrl-Q`/`F5` does, and the clearing of
                // the rows this burst scrolled past is deferred to the gate above (`2`).
                rows = term.rows() as i64;
                row_total = rows - SCREEN_BEGIN_ROW;
                view.paint_line -= view.paint_row - SCREEN_BEGIN_ROW;
                let offset_in = view.paint_line + (view.row_pos - SCREEN_BEGIN_ROW);
                view.place_line(row_total, data.total() as i64, offset_in, rows);
                view_bulk = 2;
            }

            // The window may have moved and the text may have changed: the next paint pass
            // works out the first row's byte offset again.
            paint_block_line = -1;
            continue;
        }

        // One display line per row, escapes shown as stars (`1853-1900`). C's `len < 0`
        // guard for corrupt line offsets is unrepresentable here: the length and the slice
        // both come out of the same segment table.
        let len = data.display_line_length(view.paint_line);

        if block_begin >= 0 && (paint_block_line < 0 || paint_block_line + 1 != view.paint_line) {
            paint_block_offset = abs_offset(data, view.paint_line, 0);
        }
        // The block is a byte range: this row carries the part of it that falls inside the line.
        let (rev_lo, rev_hi) = if block_begin >= 0
            && block_end > block_begin
            && paint_block_offset < block_end
            && paint_block_offset + len as i64 > block_begin
        {
            let l = len as i64;
            (
                (block_begin - paint_block_offset).max(0).min(l) as usize,
                (block_end - paint_block_offset).max(0).min(l) as usize,
            )
        } else {
            (0, 0)
        };

        term.moveto_signed(view.paint_row as i32, 0);
        term.clrtoeol();
        // Each ESC grows to eleven bytes, which is why C flushes its fixed buffer part-way
        // through a wide line. A heap vector needs no flush yet still reaches the terminal as
        // one string per line, the property the C loop keeps.
        let mut painted =
            escape_display_block(&data.display_line(view.paint_line)[..len], rev_lo, rev_hi);
        // `editor.c:1847-2485` (`2f8d015`): a stored line carries its own end-of-line, so every row
        // paint ends with a line feed. On the region's bottom row that feed scrolls the whole text
        // area up one line, which is how a repaint shifted every row. Each row is addressed with an
        // absolute move anyway, so the byte has nothing left to do here. Only with a region: without
        // one the last text row is no boundary and the byte stays, keeping the old output byte for byte.
        if region && view.paint_row >= region_bottom(rows) {
            while painted.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
                painted.pop();
            }
        }
        if !painted.is_empty() {
            term.print_bytes(&painted);
        }
        paint_block_offset += len as i64;
        paint_block_line = view.paint_line;
        view.paint_line += 1;
        view.paint_row += 1;
    }

    // `editor.c:2517-2522` (`5da34eb`): give the whole screen back to the caller. An exit key can
    // drop a bulk refresh before its tail clear, leaving rows below the last paint stale, which is
    // what the caller's own screen clear is for.
    reset_scroll_region(term, region);
    recovery_finish(session, data, ch, edited);
    ch
}

#[cfg(test)]
#[path = "../tests/test_editor.rs"]
mod tests;
