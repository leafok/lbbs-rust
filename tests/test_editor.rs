/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;
use crate::paths::{SCREEN_COLS, SCREEN_ROWS};
use crate::term::{ByteIo, ExitWatch, Pipe, ScreenSize, Terminal};

/// The callers save into the article body limit; the tests only need one big enough for
/// what they assert.
const BUF: usize = 1 << 16;

fn doc(text: &str) -> EditorData {
    EditorData::load(text.as_bytes(), false, SCREEN_COLS)
}

fn saved(data: &EditorData) -> Vec<u8> {
    data.save(BUF).unwrap()
}

/// The editor over a byte pipe: the client end comes back so a test can feed keys and
/// read the painted screen.
fn editor_pipe() -> (Terminal, Session, Pipe) {
    let (client, server) = Pipe::new();
    let mut session = crate::session::offline_session();
    // The insert and delete paths call `online_update(None)`; a fresh action time keeps it
    // inside the refresh interval and therefore off the database.
    session.current_action_tm = session::now();
    (Terminal::new(ByteIo::Pipe(server)), session, client)
}

fn painted(client: &mut Pipe) -> String {
    String::from_utf8_lossy(&client.take_available()).into_owned()
}

/// What a test feeds the editor, with the exit key the flows behind [`editor_display`]
/// always press.
fn keys(client: &Pipe, input: &[u8]) {
    client.push(input);
    client.push(&[ctrl(b'W') as u8]);
}

/// The editor with a wall-clock guard: a key sequence that does not end it would otherwise
/// wait out [`MAX_USER_IDLE_TIME`].
async fn edit(term: &mut Terminal, session: &mut Session, data: &mut EditorData) -> u32 {
    tokio::time::timeout(Duration::from_secs(5), editor_display(term, session, data))
        .await
        .expect("the editor stopped reading keys")
}

// ---- the document model ----

#[test]
fn a_carriage_return_costs_no_cells() {
    let data = doc("hello\r\nworld");
    assert_eq!(data.total(), 2);
    assert_eq!(data.display_line(0), b"hello\r\n");
    assert_eq!(data.display_line_length(0), 7);
    assert_eq!(data.display_line_width(0), 6);
    assert_eq!(data.display_line(1), b"world");
    assert_eq!(data.display_line_width(1), 5);
    // `split_line` counts the `'\r'` into the byte offset it returns without charging it a
    // cell, so the third column of the row is the `'\n'` two bytes further in: the row
    // reads `ab` in two cells and the newline is the third.
    assert_eq!(doc("ab\r\ncd").col_to_offset(0, 3), (3, 2));
}

#[test]
fn a_buffer_ending_in_a_newline_opens_a_row() {
    assert_eq!(doc("one\ntwo\n").total(), 3);
    assert_eq!(doc("one\ntwo").total(), 2);
    assert_eq!(doc("").total(), 1);
}

#[test]
fn tabs_load_as_spaces() {
    assert_eq!(doc("a\tb").display_line(0), b"a b");
}

#[test]
fn a_long_line_wraps_at_the_screen_width() {
    let data = doc(&"x".repeat(SCREEN_COLS + 5));
    assert_eq!(data.total(), 2);
    assert_eq!(data.display_line_length(0), SCREEN_COLS);
    assert_eq!(data.display_line_length(1), 5);
    assert_eq!(saved(&data), "x".repeat(SCREEN_COLS + 5).into_bytes());
}

#[test]
fn save_round_trips_and_leaves_a_byte_for_the_terminator() {
    assert_eq!(saved(&doc("one\ntwo\n")), b"one\ntwo\n");
    assert_eq!(doc("abc").save(3), None);
    assert_eq!(doc("abc").save(4), Some(b"abc".to_vec()));
}

#[test]
fn an_enter_breaks_the_line_at_the_cursor() {
    let mut data = doc("hello");
    let (mut line, mut offset) = (0i64, 2i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"\r", &mut last_updated)
        .unwrap();
    assert_eq!(data.display_line(0), b"he\n");
    assert_eq!(data.display_line(1), b"llo");
    // The cursor starts the next display line, which is what ends the inner key loop.
    assert_eq!((line, offset), (1, 0));
    assert_eq!(saved(&data), b"he\nllo");
}

/// An Enter on a row that is filled to the last cell. The break writes its line feed into the
/// row the cursor stands on (`:572-574`) and re-splits only the data line behind it (`:609`),
/// so the full row stays one row — the cursor lands at the head of the second one, not the
/// third. Measured against C's `editor_data_insert` for the same bytes.
#[test]
fn enter_on_a_row_filled_to_the_last_cell_lands_on_the_next_row() {
    let mut data = doc(&"a".repeat(SCREEN_COLS));
    assert_eq!(data.total(), 1);

    let (mut line, mut offset) = (0i64, SCREEN_COLS as i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"\r", &mut last_updated)
        .unwrap();

    assert_eq!(
        (line, offset),
        (1, 0),
        "the cursor starts the new data line"
    );
    assert_eq!(last_updated, 1);
    assert_eq!(data.total(), 2);
    assert_eq!(data.display_line_length(0), SCREEN_COLS + 1);
    assert_eq!(data.display_line_width(0), SCREEN_COLS);
    assert_eq!(
        data.display_line(0),
        format!("{}\n", "a".repeat(SCREEN_COLS)).into_bytes()
    );
    assert_eq!(data.display_line(1), b"");
    assert_eq!(
        saved(&data),
        format!("{}\n", "a".repeat(SCREEN_COLS)).into_bytes()
    );

    // The document those bytes reload into wraps differently: the line feed that leaves no
    // cell of its row behind gets a row of its own there.
    let reloaded = doc(&String::from_utf8_lossy(&saved(&data)));
    assert_eq!(reloaded.total(), 3);
}

/// The same break one row down, where the data line already spans two rows: `:574-576` glues
/// the line feed to the row under the cursor, which is the head's last one.
#[test]
fn enter_at_the_end_of_the_second_row_of_a_long_line_joins_that_row() {
    let mut data = doc(&"b".repeat(2 * SCREEN_COLS));
    assert_eq!(data.total(), 2);

    let (mut line, mut offset) = (1i64, SCREEN_COLS as i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"\r", &mut last_updated)
        .unwrap();

    assert_eq!((line, offset), (2, 0));
    assert_eq!(data.total(), 3);
    assert_eq!(data.display_line_length(0), SCREEN_COLS);
    assert_eq!(data.display_line_length(1), SCREEN_COLS + 1);
    assert_eq!(data.display_line_width(1), SCREEN_COLS);
    assert_eq!(data.display_line(2), b"");
}

/// A line feed that arrives as text instead of as an Enter goes through the insert that keeps
/// the line whole (`:594-609`), and that one re-splits — nothing is glued, and the cursor
/// still ends up inside the row the line feed was put on.
#[test]
fn a_line_feed_inserted_as_text_keeps_its_own_row_on_a_full_line() {
    let mut data = doc(&"a".repeat(SCREEN_COLS));
    let (mut line, mut offset) = (0i64, SCREEN_COLS as i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"\n", &mut last_updated)
        .unwrap();

    assert_eq!(data.total(), 2);
    assert_eq!(data.display_line_length(1), 1);
    assert_eq!((line, offset), (1, 1));
}

#[test]
fn typing_past_the_end_of_a_row_carries_the_cursor_onto_the_next() {
    // `:696-703`: an insert that fills a display line leaves the cursor one cell into the
    // row after it.
    let mut data = doc(&"x".repeat(SCREEN_COLS));
    assert_eq!(data.total(), 1);
    let (mut line, mut offset) = (0i64, SCREEN_COLS as i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"y", &mut last_updated)
        .unwrap();
    assert_eq!(data.total(), 2);
    assert_eq!((line, offset), (1, 1));
}

#[test]
fn a_deletion_at_the_end_of_a_line_joins_the_next_one() {
    let mut data = doc("ab\ncd");
    let (mut line, mut offset) = (0i64, 2i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, false, false),
        1
    );
    assert_eq!(data.total(), 1);
    assert_eq!(saved(&data), b"abcd");
    // And once the cursor is past the merged line's last byte there is nothing left.
    offset = 4;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, false, false),
        0
    );
}

/// `editor.c:905-907` (`6dd6846`) refuses a join that would leave the merged line without the
/// two bytes a split at its end keeps — the pair of checks C's `test_editor.c` #9 makes.
#[test]
fn a_join_that_would_leave_no_room_at_the_end_of_the_line_is_refused() {
    for fill in [
        MAX_EDITOR_DATA_LINE_LENGTH - 3,
        MAX_EDITOR_DATA_LINE_LENGTH - 4,
    ] {
        let text = format!("{}\nef", "g".repeat(fill));
        let mut data = doc(&text);
        let row = 12i64;
        assert_eq!(
            (data.total(), data.display_line_length(row)),
            (14, fill + 1 - 12 * SCREEN_COLS),
            "the full line takes thirteen rows and the short one a fourteenth"
        );

        let mut line = row;
        let mut offset = fill as i64 - 12 * SCREEN_COLS as i64;
        let mut last_updated = 0i64;
        let ret = data.delete(&mut line, &mut offset, &mut last_updated, false, false);
        if fill == MAX_EDITOR_DATA_LINE_LENGTH - 3 {
            assert_eq!(
                ret, 0,
                "the merged line would have no byte left for its terminator"
            );
            assert_eq!(
                (saved(&data), data.total()),
                (text.into_bytes(), 14),
                "the refused join changes nothing"
            );
        } else {
            assert_eq!(ret, 1, "one byte shorter and the lines do become one");
            assert_eq!(
                (saved(&data), data.total()),
                (format!("{}ef", "g".repeat(fill)).into_bytes(), 13),
                "the join drops the row the short line had"
            );
        }
    }
}

/// `editor.c:161-165` and `795-797` (`6dd6846`) reserve the two bytes a split at the end of
/// a data line writes, so a line only breaks there once that room is gone.
#[test]
fn typing_at_the_end_of_a_line_breaks_it_only_when_no_room_is_left() {
    fn end(data: &EditorData) -> (i64, i64) {
        let row = data.total() as i64 - 1;
        (row, data.display_line_length(row) as i64)
    }

    for fill in 0..5 {
        let len = MAX_EDITOR_DATA_LINE_LENGTH - 3 + fill;
        let breaks = len >= MAX_EDITOR_DATA_LINE_LENGTH - 2;
        let text = "a".repeat(len);
        let sep = if breaks { "\n" } else { "" };
        let mut data = doc(&text);
        let (mut line, mut offset) = end(&data);
        let mut last_updated = 0i64;

        data.insert(&mut line, &mut offset, b"z", &mut last_updated)
            .unwrap();
        assert_eq!(
            saved(&data),
            format!("{text}{sep}z").into_bytes(),
            "one byte at the end of a {len} byte line"
        );

        let (mut line, mut offset) = end(&data);
        data.insert(&mut line, &mut offset, b"\r", &mut last_updated)
            .unwrap();
        assert_eq!(
            saved(&data),
            format!("{text}{sep}z\n").into_bytes(),
            "a break at the end of a {len} byte line"
        );
    }
}

/// The fill sizes C's `test_wrapping` walks, with the display rows they take. C also counts
/// the 1024-byte blocks a long line fills; the port keeps the line in one buffer, so only
/// the rows are compared.
#[test]
fn a_loaded_line_wraps_into_the_rows_the_reference_counts() {
    for (fill, rows, tail) in [
        (80usize, 1usize, 80usize),
        (81, 2, 1),
        (200, 3, 40),
        (1022, 13, 62),
        (1023, 13, 63),
        (2000, 25, 80),
    ] {
        let data = doc(&"x".repeat(fill));
        assert_eq!(data.total(), rows, "{fill} characters take {rows} rows");
        assert_eq!(
            data.display_line_length((rows - 1) as i64),
            tail,
            "the last row of a {fill} character line"
        );
    }
}

/// C's `test_load_save` table: the display lines, lengths and widths one buffer loads into,
/// the data lines it splits into, and the round trip back out.
#[test]
fn a_buffer_loads_into_the_lines_and_widths_the_reference_measures() {
    let rows = |data: &EditorData| {
        (0..data.total() as i64)
            .map(|row| (data.display_line_length(row), data.display_line_width(row)))
            .collect::<Vec<_>>()
    };

    for (text, line_count, measured) in [
        ("", 1usize, vec![(0usize, 0usize)]),
        ("abc", 1, vec![(3, 3)]),
        ("abc\n", 2, vec![(4, 4), (0, 0)]),
        ("ab\ncd", 2, vec![(3, 3), (2, 2)]),
        ("one\ntwo\nthree", 3, vec![(4, 4), (4, 4), (5, 5)]),
        ("a\tb\n\tc", 2, vec![(4, 4), (2, 2)]),
        ("a\r\nb\rc", 2, vec![(3, 2), (3, 2)]),
    ] {
        let data = doc(text);
        assert_eq!(
            (data.lines.len(), data.total(), rows(&data)),
            (line_count, measured.len(), measured),
            "loading {text:?}"
        );
        let out = saved(&data);
        assert_eq!(
            out.as_slice(),
            text.replace('\t', " ").as_bytes(),
            "the round trip of {text:?}"
        );
    }

    let data = doc("a\tb\n\tc");
    assert_eq!(data.display_line(0), b"a b\n", "a tab loads as one space");
    assert_eq!(data.display_line(1), b" c");

    for (text, measured) in [
        ("中文", vec![(6usize, 4usize)]),
        ("a中b文c", vec![(9, 7)]),
        ("\x1b[32mred\x1b[m", vec![(11, 11)]),
    ] {
        let data = EditorData::load(text.as_bytes(), true, SCREEN_COLS);
        assert_eq!(rows(&data), measured, "the fixed width measure of {text:?}");
        assert_eq!(saved(&data), text.as_bytes());
    }

    let data = doc("Hello\nWorld");
    assert_eq!(data.save(12).unwrap(), b"Hello\nWorld");
    assert_eq!(data.save(11), None, "one byte short of the text");
    assert_eq!(data.save(5), None, "short of even the first line");
}

#[test]
fn a_deletion_cuts_a_multibyte_character_whole() {
    let mut data = doc("中x");
    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, false, false),
        3
    );
    assert_eq!(saved(&data), b"x");
}

#[test]
fn the_rest_of_a_row_deletes_as_one_block() {
    let mut data = doc("abcdef");
    let (mut line, mut offset) = (0i64, 2i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        4
    );
    assert_eq!(saved(&data), b"ab");
}

/// C's `test_editor.c` #8 with the `ae52b6a` `exclude_lf`: `Ctrl-K` takes the text of the row
/// and leaves its line feed, so the emptied row stays in the document (`editor.c:870-874`).
#[test]
fn ctrl_k_leaves_the_line_and_its_row() {
    let mut data = doc("one\ntwo\nthree");
    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, true),
        3,
        "the three characters go, the line feed stays"
    );
    assert_eq!(saved(&data), b"\ntwo\nthree");
    assert_eq!(data.total(), 3, "the emptied row is still a row");
    assert_eq!(data.display_line(0), b"\n");
}

/// `editor.c:563` (`ae52b6a`): a line that ends on a line feed is broken only when its text
/// plus the insert no longer fits with one byte free, not two — C's `test_editor.c` #13 types
/// in front of that line feed on a line already full to its reserve.
#[test]
fn a_terminated_line_holds_one_byte_more_than_an_unterminated_one() {
    let text = format!("{}\ntail", "a".repeat(1021));
    let mut data = doc(&text);
    assert_eq!(data.display_line_length(12), 62, "the tail row of the line");
    assert_eq!(data.display_line(12).last(), Some(&b'\n'));

    let (mut line, mut offset) = (12i64, 5i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"z", &mut last_updated)
        .unwrap();

    let mut want = text.clone();
    want.insert_str(960 + 5, "z");
    assert_eq!(
        saved(&data),
        want.as_bytes(),
        "the line only gained the character"
    );
}

/// `editor.c:519-527`, `563`: the break a split writes at the end of a line that already
/// ends on a line feed is that line feed, so typing there costs the document no empty row.
#[test]
fn typing_behind_a_full_line_starts_the_next_without_a_blank_one() {
    let text = format!("{}\ntail", "a".repeat(1021));
    let mut data = doc(&text);
    let end = data.display_line_length(12) as i64;
    let (mut line, mut offset) = (12i64, end);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"q", &mut last_updated)
        .unwrap();

    let mut want = text.clone();
    want.insert_str(1022, "q");
    assert_eq!(saved(&data), want.as_bytes());
    assert!(
        !saved(&data).windows(2).any(|pair| pair == b"\n\n"),
        "the line feed the break would have written is the one the line ends on"
    );
}

/// `editor.c:522-526`: a carriage return asked for at that same place does want the empty
/// line, and it is the new data line's own line feed — a row of exactly one byte.
#[test]
fn a_break_behind_a_full_line_asks_for_the_empty_row() {
    let text = format!("{}\ntail", "a".repeat(1021));
    let mut data = doc(&text);
    let end = data.display_line_length(12) as i64;
    let (mut line, mut offset) = (12i64, end);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"\r", &mut last_updated)
        .unwrap();

    let mut want = text.clone();
    want.insert_str(1022, "\n");
    assert_eq!(
        saved(&data),
        want.as_bytes(),
        "the break leaves an empty line"
    );
    assert_eq!(
        data.display_line_length(line),
        1,
        "the empty row is the lone line feed"
    );
}

/// `editor.c:905-907`: joining a line whose text ends on a line feed keeps one free byte, not
/// two — the line feed comes along in the copy and is itself the terminator's neighbour.
#[test]
fn a_join_with_a_terminated_line_keeps_one_byte_of_reserve() {
    let text = format!("x\n{}\ntail", "a".repeat(1021));
    let mut data = doc(&text);
    let (mut line, mut offset) = (0i64, 1i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        1,
        "the row's line feed goes"
    );
    assert_eq!(
        saved(&data),
        format!("x{}\ntail", "a".repeat(1021)).as_bytes(),
        "the terminated line joins with one byte to spare"
    );
}

/// `editor.c:167-178` (`dd5b5d1`), the round trip C's `test_editor.c` #7 measures: a closed
/// line that spills its block comes back terminated where it spilled, and the keystrokes at
/// the end of that document still only append.
#[test]
fn an_over_long_closed_line_loads_terminated_at_the_block_boundary() {
    for count in 1..=4usize {
        let text = format!("{}\n", "d".repeat(1025)).repeat(count);
        let want = format!("{}\n{}\n", "d".repeat(960), "d".repeat(65)).repeat(count);
        let mut data = doc(&text);
        assert_eq!(
            saved(&data),
            want.as_bytes(),
            "the load of {count} over-long lines"
        );
        assert_eq!(
            data.lines.len(),
            count * 2 + 1,
            "two data lines apiece and the empty tail"
        );

        let row = data.total() as i64 - 1;
        let len = data.display_line_length(row);
        let (mut line, mut offset) = (row, len as i64);
        let mut last_updated = 0i64;
        data.insert(&mut line, &mut offset, b"tail", &mut last_updated)
            .unwrap();
        assert_eq!(
            saved(&data),
            format!("{want}tail").as_bytes(),
            "typing at the end of the capacity text"
        );

        let row = data.total() as i64 - 1;
        let len = data.display_line_length(row);
        let (mut line, mut offset) = (row, len as i64);
        data.insert(&mut line, &mut offset, b"\r", &mut last_updated)
            .unwrap();
        assert_eq!(
            saved(&data),
            format!("{want}tail\n").as_bytes(),
            "the break at the end of the capacity text"
        );
    }
}

/// `editor.c:144-155` and `138-149` (`dd5b5d1`), from C's `test_editor.c` #13: three block
/// boundaries in one closed line load as three data lines, and typing inside the first one
/// only adds the character.
#[test]
fn a_closed_line_that_spills_two_blocks_loads_as_three_data_lines() {
    let text = format!("{}\ntail", "a".repeat(2000));
    let want = format!(
        "{}\n{}\n{}\ntail",
        "a".repeat(960),
        "a".repeat(960),
        "a".repeat(80)
    );
    let mut data = doc(&text);
    assert_eq!(
        saved(&data),
        want.as_bytes(),
        "the load of a line over two blocks"
    );
    assert_eq!(
        data.lines.len(),
        4,
        "one data line per block the reference packs"
    );

    let (mut line, mut offset) = (1i64, 10i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"x", &mut last_updated)
        .unwrap();

    let mut typed = want;
    typed.insert_str(90, "x");
    assert_eq!(
        saved(&data),
        typed.as_bytes(),
        "typing inside the first block only adds the character"
    );
    assert_eq!(
        (line, offset),
        (1, 11),
        "the cursor sits behind the character it typed"
    );
}

/// The same load with wide characters, which C measures in bytes: the boundary comes at a
/// display row, so the injected line feed never falls inside a character.
#[test]
fn a_wide_line_is_broken_between_characters_at_its_block_boundary() {
    let text = "一".repeat(400) + "\n";
    let want = format!("{}\n{}\n", "一".repeat(320), "一".repeat(80));
    let data = doc(&text);
    assert_eq!(
        saved(&data),
        want.as_bytes(),
        "the load of a wide line over one block"
    );
    assert_eq!(data.lines.len(), 3, "two blocks and the empty tail");
}

/// `editor.c:144-155` and `142` (`dd5b5d1`), the other half of C's `test_editor.c` #13: a
/// buffer whose last line has no line feed of its own is loaded with its block boundaries
/// byte-free, so it saves back exactly as it came in and the character at a boundary still
/// belongs to the block behind it.
#[test]
fn an_unclosed_line_crosses_blocks_without_gaining_a_line_feed() {
    let text = "a".repeat(2000);
    let data = doc(&text);
    assert_eq!(
        saved(&data),
        text.as_bytes(),
        "the unclosed tail of the buffer keeps its boundaries empty"
    );

    let mut data = doc(&text);
    let (mut line, mut offset) = (11i64, 80i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, false, false),
        1,
        "the delete at the end of a block takes the character behind the boundary"
    );

    let mut want = text;
    want.remove(960);
    assert_eq!(
        (saved(&data), line, offset),
        (want.into_bytes(), 11, 80),
        "the port sits at the end of the row where C moves the cursor to the next block"
    );
}

#[test]
fn an_escape_stays_text_and_shows_as_a_star() {
    assert_eq!(
        escape_display_block(b"a\x1bb", 0, 0),
        b"a\x1b[32m*\x1b[mb".to_vec(),
        "the ESC byte is replaced, its surroundings are untouched"
    );
}

#[test]
fn the_document_refuses_to_grow_past_the_display_line_limit() {
    let mut text = "a\n".repeat(MAX_EDITOR_DATA_LINES - 1);
    text.push('a');
    let mut data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.insert(&mut line, &mut offset, b"\r", &mut last_updated),
        Err(OverLines)
    );
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
}

/// The same cap as `include/editor.h:23`, where the display array is the size of the limit: a
/// body of short lines fills it and the rest of the document is not editable.
#[test]
fn loading_stops_counting_display_lines_at_the_limit() {
    let over = MAX_EDITOR_DATA_LINES + 4_000;
    let text = "a\n".repeat(over);
    let data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    // `183-190`: the cap cut the array off in front of the row that would have held the
    // last `'\n'`, so that newline is the array's last byte and gets trimmed with it.
    assert_eq!(data.display_line(data.total() as i64 - 1), b"a");
    assert_eq!(data.display_line(data.total() as i64 - 2), b"a\n");
    assert_eq!(
        data.save(2 * MAX_EDITOR_DATA_LINES).unwrap().len(),
        2 * MAX_EDITOR_DATA_LINES - 1
    );
    assert_eq!(
        data.row(data.total() as i64 - 1).line + 1,
        MAX_EDITOR_DATA_LINES,
        "the last display line is the last data line C had room for"
    );
}

/// `:613-634`, `:706-717`: an edit into a document that already fills the display array
/// never adds a row — the text that needs the row the array does not have is dropped, and
/// what C measured byte for byte on the reference article is what these tests pin.
#[test]
fn a_full_document_loses_its_overflow_when_a_row_grows() {
    const BIG: usize = 4 * MAX_EDITOR_DATA_LINES;
    let text = format!(
        "{}{}",
        "a\n".repeat(MAX_EDITOR_DATA_LINES - 1),
        "b".repeat(80)
    );
    let mut data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);

    let (mut line, mut offset) = (MAX_EDITOR_DATA_LINES as i64 - 1, 0i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"c", &mut last_updated)
        .unwrap();

    assert_eq!((line, offset), (MAX_EDITOR_DATA_LINES as i64 - 1, 1));
    assert_eq!(last_updated, MAX_EDITOR_DATA_LINES as i64);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    assert_eq!(
        data.save(BIG).unwrap(),
        format!(
            "{}c{}",
            "a\n".repeat(MAX_EDITOR_DATA_LINES - 1),
            "b".repeat(78)
        )
        .into_bytes(),
        "the row the array had no room for is lost, terminator with it"
    );
}

/// `:706-717`: the same cut runs on an edit that is nowhere near the end of the document:
/// a full array trims its last row to [`SCREEN_COLS`] - 1 cells whatever happened above it.
#[test]
fn a_full_document_loses_the_tail_of_its_last_row() {
    const BIG: usize = 4 * MAX_EDITOR_DATA_LINES;
    let text = format!(
        "{}{}",
        "a\n".repeat(MAX_EDITOR_DATA_LINES - 2),
        "b".repeat(160)
    );
    let mut data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);

    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"c", &mut last_updated)
        .unwrap();

    assert_eq!(
        (line, offset),
        (0, 1),
        "the edit is on its own row, but the document still lost the tail of the last one"
    );
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    assert_eq!(
        data.save(BIG).unwrap(),
        format!(
            "c{}{}",
            "a\n".repeat(MAX_EDITOR_DATA_LINES - 2),
            "b".repeat(159)
        )
        .into_bytes()
    );
}

/// `:706-717` (`4358c9b`), C's `test_editor.c` #14 (a): the reserve cut walks by whole
/// codepoints, so a two-column character at the screen edge comes off entire and the document
/// loses it for good — the shape of the reference article that started this round.
#[test]
fn a_wide_character_at_the_screen_edge_is_cut_whole() {
    const BIG: usize = 4 * MAX_EDITOR_DATA_LINES;
    const CAR: &[u8] = "车".as_bytes();
    let text = format!(
        "{}{}车",
        "\n".repeat(MAX_EDITOR_DATA_LINES - 1),
        "a".repeat(SCREEN_COLS - 2)
    );
    let mut data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    let last = data.total() as i64 - 1;
    assert_eq!(
        data.display_line_length(last),
        SCREEN_COLS + 1,
        "the wide tail takes three bytes for the last two columns"
    );
    assert_eq!(data.display_line_width(last), SCREEN_COLS);

    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"x", &mut last_updated)
        .unwrap();

    assert_eq!(
        data.display_line_length(last),
        SCREEN_COLS - 2,
        "the cut drops the whole wide character, not one byte of it"
    );
    assert_eq!(data.display_line_width(last), SCREEN_COLS - 2);
    let out = data.save(BIG).unwrap();
    assert!(
        !out.windows(CAR.len()).any(|w| w == CAR),
        "the wide character is gone from the saved document too"
    );

    let again = EditorData::load(&out, false, SCREEN_COLS);
    let last = again.total() as i64 - 1;
    assert!(
        !again
            .display_line(last)
            .windows(CAR.len())
            .any(|w| w == CAR),
        "the reloaded last row is still missing the wide character"
    );
}

/// C's `test_editor.c` #14 (b): a wide character with room for it inside [`SCREEN_COLS`] - 1
/// columns survives the cut, which then costs the single column of ASCII behind it and stops
/// on the codepoint boundary rather than mid-sequence.
#[test]
fn a_wide_character_before_its_ascii_tail_survives_the_cut() {
    let tail = format!("{}车", "a".repeat(SCREEN_COLS - 3));
    let text = format!("{}{}z", "\n".repeat(MAX_EDITOR_DATA_LINES - 1), tail);
    let mut data = doc(&text);
    let last = data.total() as i64 - 1;
    assert_eq!(data.display_line_length(last), SCREEN_COLS + 1);
    assert_eq!(data.display_line_width(last), SCREEN_COLS);

    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"y", &mut last_updated)
        .unwrap();

    assert_eq!(
        data.display_line_length(last),
        SCREEN_COLS,
        "the cut preserves the wide character and drops the ascii tail"
    );
    assert_eq!(data.display_line_width(last), SCREEN_COLS - 1);
    let row = data.display_line(last);
    assert_eq!(row[row.len() - 1], 0xa6, "the row ends on a byte");
    assert_eq!(
        row[row.len() - 3],
        0xe8,
        "the wide character begins three bytes from the end"
    );
}

/// C's `test_editor.c` #14 (c): with two wide characters at the tail the cut stops between
/// them, so the first stays whole and the second is what goes.
#[test]
fn two_wide_characters_are_cut_on_their_boundary() {
    let tail = format!("{}车车", "a".repeat(SCREEN_COLS - 4));
    let text = format!("{}{}", "\n".repeat(MAX_EDITOR_DATA_LINES - 1), tail);
    let mut data = doc(&text);
    let last = data.total() as i64 - 1;
    assert_eq!(
        data.display_line_length(last),
        SCREEN_COLS + 2,
        "two wide characters take six bytes for the last four columns"
    );
    assert_eq!(data.display_line_width(last), SCREEN_COLS);

    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"q", &mut last_updated)
        .unwrap();

    assert_eq!(
        data.display_line_length(last),
        SCREEN_COLS - 1,
        "the cut stops on the codepoint boundary between the two"
    );
    assert_eq!(data.display_line_width(last), SCREEN_COLS - 2);
}

/// The same document pasted into three times over, at the top of it, inside a wrapped row
/// and with double-width text: the reference stays at [`MAX_EDITOR_DATA_LINES`] rows and
/// pays for the added text at its own end, in the byte counts `editor_data_insert` leaves.
#[test]
fn pasting_into_a_full_document_keeps_it_at_the_limit() {
    const BIG: usize = 4 * MAX_EDITOR_DATA_LINES;
    let text = format!(
        "{}{}",
        "a\n".repeat(MAX_EDITOR_DATA_LINES - 2),
        "b".repeat(160)
    );

    let mut data = doc(&text);
    let (mut line, mut offset, mut last_updated) = (0i64, 0i64, 0i64);
    for _ in 0..4 {
        (line, offset, last_updated) = (0, 0, 0);
        data.insert(&mut line, &mut offset, b"0123456789", &mut last_updated)
            .unwrap();
    }
    assert_eq!(
        (line, offset, last_updated, data.total()),
        (0, 10, 0, MAX_EDITOR_DATA_LINES)
    );
    assert_eq!(data.save(BIG).unwrap().len(), 131_267);

    let mut data = doc(&text);
    for _ in 0..2 {
        (line, offset, last_updated) = (MAX_EDITOR_DATA_LINES as i64 - 2, 5, 0);
        data.insert(
            &mut line,
            &mut offset,
            b"0123456789abcdef",
            &mut last_updated,
        )
        .unwrap();
    }
    assert_eq!(
        (line, offset, last_updated, data.total()),
        (
            MAX_EDITOR_DATA_LINES as i64 - 2,
            21,
            MAX_EDITOR_DATA_LINES as i64,
            MAX_EDITOR_DATA_LINES
        )
    );
    let saved = data.save(BIG).unwrap();
    assert_eq!(saved.len(), 131_227);
    assert_eq!(
        &saved[2 * (MAX_EDITOR_DATA_LINES - 2)..2 * (MAX_EDITOR_DATA_LINES - 2) + 37],
        b"bbbbb0123456789abcdef0123456789abcdef",
        "both pastes land where they were typed, the text past the array's last row is gone"
    );

    let mut data = doc(&text);
    (line, offset, last_updated) = (MAX_EDITOR_DATA_LINES as i64 - 1, 5, 0);
    data.insert(&mut line, &mut offset, "中文".as_bytes(), &mut last_updated)
        .unwrap();
    (line, offset, last_updated) = (MAX_EDITOR_DATA_LINES as i64 - 1, 5, 0);
    data.insert(&mut line, &mut offset, "中".as_bytes(), &mut last_updated)
        .unwrap();
    assert_eq!((line, offset), (MAX_EDITOR_DATA_LINES as i64 - 1, 8));
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    assert_eq!(data.save(BIG).unwrap().len(), 131_230);
}

/// A document that ends on a line feed is loaded with an empty data line behind its last one,
/// which is what lets `Ctrl-Y` clear "c\n" down to a zero-width row. An unterminated document
/// has no such row: its last line takes the plain character delete, and once that has emptied
/// it the next keystroke is refused at `:805` — the document never loses its last data line.
#[test]
fn the_last_data_line_of_an_unterminated_document_outlives_a_line_delete() {
    let mut data = doc("a\nb\nc\n");
    assert_eq!(data.total(), 4, "the newline at the end is its own row");
    let (mut line, mut offset) = (2i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        2
    );
    assert_eq!(saved(&data), b"a\nb\n");
    assert_eq!(data.total(), 3);

    let mut data = doc("a\nb\nc");
    let (mut line, mut offset) = (2i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        1,
        "the unterminated last row has no terminator to reach, so it is a character cut"
    );
    assert_eq!(saved(&data), b"a\nb\n");

    let (mut line, mut offset) = (1i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        2,
        "the terminated row above it still joins with the row behind it"
    );
    assert_eq!(saved(&data), b"a\n");
    assert_eq!(data.total(), 2);

    let (mut line, mut offset) = (1i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        0,
        "and the empty row that is left is the one C refuses to take away"
    );
    assert_eq!(saved(&data), b"a\n");
    assert_eq!(data.total(), 2, "the empty row behind it is its own");

    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        2
    );
    assert_eq!(saved(&data), b"");
    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        0,
        "an emptied document keeps its one data line"
    );
    assert_eq!(data.total(), 1);
}

/// A line feed typed into the end of the last line (`Ctrl-J` reaches [`EditorData::insert`] as
/// text, not as the `'\r'` that breaks the line) leaves that line terminated with no empty row
/// behind it. That is the one shape where the `:846-849` refusal bites, and the one where a
/// whole-line delete would leave the document with no data line at all.
#[test]
fn a_terminated_last_line_without_its_own_row_survives_a_line_delete() {
    let mut data = doc("a");
    let (mut line, mut offset) = (0i64, 1i64);
    let mut last_updated = 0i64;
    data.insert(&mut line, &mut offset, b"\n", &mut last_updated)
        .unwrap();
    assert_eq!(saved(&data), b"a\n");
    assert_eq!(
        data.total(),
        1,
        "the re-split stops at the terminator, as C's does (`:687-690`)"
    );

    let (mut line, mut offset) = (0i64, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        0,
        "with no data line behind it there is nothing to merge into"
    );
    assert_eq!(saved(&data), b"a\n");
    assert_eq!(data.total(), 1);
}

/// `:888`: a deletion re-splits with the rows its line already had, so the document gets
/// no longer than the array C could show.
#[test]
fn a_deletion_at_the_limit_cuts_the_document_back() {
    const BIG: usize = 4 * MAX_EDITOR_DATA_LINES;
    let text = format!(
        "{}{}",
        "a\n".repeat(MAX_EDITOR_DATA_LINES - 2),
        "b".repeat(160)
    );
    let mut data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);

    let (mut line, mut offset) = (MAX_EDITOR_DATA_LINES as i64 - 2, 0i64);
    let mut last_updated = 0i64;
    assert_eq!(
        data.delete(&mut line, &mut offset, &mut last_updated, true, false),
        80,
        "the whole of the wrapped row goes"
    );

    assert_eq!((line, offset), (MAX_EDITOR_DATA_LINES as i64 - 2, 0));
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES - 1);
    assert_eq!(
        data.save(BIG).unwrap(),
        format!(
            "{}{}",
            "a\n".repeat(MAX_EDITOR_DATA_LINES - 2),
            "b".repeat(80)
        )
        .into_bytes()
    );
}

/// Testing #10 of the reference (`5da3fc6`): a line feed is worth a column of the row it ends
/// to the guard at `:705-717` but not to the loader, so a document whose last row exactly
/// fills the screen keeps all 80 columns until an edit asks for a row the array does not
/// have. Then the reserve comes off the end of the document, wherever the keystroke was.
#[test]
fn the_last_row_of_a_full_document_keeps_a_column_of_reserve() {
    const BIG: usize = 4 * MAX_EDITOR_DATA_LINES;
    const LAST: i64 = MAX_EDITOR_DATA_LINES as i64 - 1;
    let text = format!(
        "{}{}",
        "\n".repeat(MAX_EDITOR_DATA_LINES - 1),
        "x".repeat(SCREEN_COLS)
    );
    let cut = "x".repeat(SCREEN_COLS - 1);

    let mut data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    assert_eq!(
        data.display_line_length(LAST),
        SCREEN_COLS,
        "the screen wide last row of a full document loads whole"
    );
    assert_eq!(data.display_line_width(LAST), SCREEN_COLS);
    assert_eq!(
        data.save(BIG).unwrap(),
        text.as_bytes(),
        "a screen wide last row saves as it loaded"
    );

    let (mut line, mut offset, mut last_updated) = (0i64, 0i64, 0i64);
    data.insert(&mut line, &mut offset, b"y", &mut last_updated)
        .unwrap();
    assert_eq!(
        data.display_line_length(LAST),
        SCREEN_COLS - 1,
        "an edit at the top cuts the last row one column short"
    );
    assert_eq!(data.display_line_width(LAST), SCREEN_COLS - 1);
    assert_eq!(
        data.display_line(LAST),
        cut.as_bytes(),
        "the character lost is the last one of the document"
    );
    assert_eq!(
        data.save(BIG).unwrap(),
        format!("y{}{}", "\n".repeat(MAX_EDITOR_DATA_LINES - 1), cut).into_bytes()
    );

    // Typed at the screen edge of that last row, the keystroke is the one the guard drops:
    // the cursor is pulled back onto the reserve column and the row keeps the 79th `x`.
    let mut data = doc(&text);
    let (mut line, mut offset, mut last_updated) = (LAST, SCREEN_COLS as i64, 0i64);
    data.insert(&mut line, &mut offset, b"y", &mut last_updated)
        .unwrap();
    assert_eq!(
        (line, offset),
        (LAST, SCREEN_COLS as i64 - 1),
        "the cursor of the dropped character is pulled back one column"
    );
    assert_eq!(data.display_line_length(LAST), SCREEN_COLS - 1);
    assert_eq!(
        data.display_line(LAST),
        cut.as_bytes(),
        "the keystroke at the screen edge costs the document its last character"
    );

    // `:629-632`: the reserve column is not text either. The keystroke that asks for it is
    // paid for by the character it replaces, so the row never grows past 79 columns.
    let (mut line, mut offset, mut last_updated) = (LAST, SCREEN_COLS as i64 - 1, 0i64);
    data.insert(&mut line, &mut offset, b"z", &mut last_updated)
        .unwrap();
    assert_eq!((line, offset), (LAST, SCREEN_COLS as i64 - 1));
    assert_eq!(data.display_line_length(LAST), SCREEN_COLS - 1);
    assert_eq!(
        data.display_line(LAST),
        cut.as_bytes(),
        "the reserve column keeps the character it had"
    );
}

/// The other half of testing #10: one display line short of the array the overflow has
/// somewhere to go, so the same keystrokes cost the document nothing and the 80 columns of a
/// row stay a row of their own.
#[test]
fn a_row_short_of_the_limit_spills_onto_the_free_display_line() {
    const BIG: usize = 4 * MAX_EDITOR_DATA_LINES;
    const LAST: i64 = MAX_EDITOR_DATA_LINES as i64 - 2;
    let text = format!(
        "{}{}",
        "\n".repeat(MAX_EDITOR_DATA_LINES - 2),
        "x".repeat(SCREEN_COLS)
    );

    let mut data = doc(&text);
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES - 1);
    assert_eq!(data.display_line_length(LAST), SCREEN_COLS);

    let (mut line, mut offset, mut last_updated) = (0i64, 0i64, 0i64);
    data.insert(&mut line, &mut offset, b"y", &mut last_updated)
        .unwrap();
    assert_eq!(
        data.display_line_length(LAST),
        SCREEN_COLS,
        "an edit at the top costs the short model no column"
    );
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES - 1);

    // Typing at the screen edge of a row that is not the last of a full array grows the
    // logical line and re-wraps it: the character lands on a display line of its own without
    // a break of its own, and the document keeps every column.
    let (mut line, mut offset, mut last_updated) = (LAST, SCREEN_COLS as i64, 0i64);
    data.insert(&mut line, &mut offset, b"w", &mut last_updated)
        .unwrap();
    assert_eq!(
        data.total(),
        MAX_EDITOR_DATA_LINES,
        "the wrap takes the free row"
    );
    assert_eq!(data.display_line_length(LAST), SCREEN_COLS);
    assert_eq!(data.display_line_width(LAST), SCREEN_COLS);
    assert_eq!(data.display_line(LAST + 1), b"w");
    assert_eq!(
        data.save(BIG).unwrap(),
        format!(
            "y{}{}w",
            "\n".repeat(MAX_EDITOR_DATA_LINES - 2),
            "x".repeat(SCREEN_COLS)
        )
        .into_bytes(),
        "the wrap keeps every character of the document"
    );
}

// ---- the screen half ----

#[tokio::test]
async fn typed_text_reaches_the_document() {
    let (mut term, mut session, client) = editor_pipe();
    keys(&client, b"hi");

    let mut data = doc("");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"hi");
}

#[tokio::test]
async fn enter_after_a_row_that_is_exactly_full_starts_the_next_line() {
    let (mut term, mut session, client) = editor_pipe();
    // Rows that fill the screen to the last cell: their `'\n'` has no cell left to share the
    // row with, which is the one case where C's incremental wrap disagrees with the wrap it
    // loads with. Text typed after such an Enter used to land inside the row above it, and a
    // pasted article came out of the editor with its lines merged.
    let paste: String = (0..3)
        .map(|i| format!("{}{}\n", "z".repeat(SCREEN_COLS - 1), i))
        .collect();
    keys(&client, paste.as_bytes());

    let mut data = doc("");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), paste.as_bytes());
    // Each filled row keeps the line feed the Enter wrote inside it, the way the break leaves
    // it, and the last Enter opens the blank line the cursor is on. Reading the same bytes
    // back is what splits those line feeds into rows of their own.
    assert_eq!(data.total(), 4);
}

/// The same break on the screen: the row under the cursor is the second text row, not the
/// third, and the status row counts the two rows the document has become.
#[tokio::test]
async fn enter_on_a_full_row_puts_the_cursor_on_the_next_screen_row() {
    let (mut term, mut session, mut client) = editor_pipe();
    keys(&client, format!("{}\r", "a".repeat(SCREEN_COLS)).as_bytes());

    let mut data = doc("");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(data.total(), 2);
    let screen = painted(&mut client);
    // The row is painted with the line feed the break left in it, and the cursor goes to the
    // head of the row after it.
    assert!(
        screen.contains(&format!("{}\n", "a".repeat(SCREEN_COLS))),
        "{screen}"
    );
    assert!(screen.ends_with("\x1b[2;1H"), "{screen}");
}

/// An edit re-wraps only the data line it touched, which has to give the same display
/// rows as splitting the whole document again — including the edits that add or remove a
/// data line, where the wrap array and the data lines are moved separately.
#[test]
fn editing_rewraps_the_same_way_as_a_full_recount() {
    let mut state = 0x2545F49144A1C6E3u64;
    let mut rand = move |limit: u64| {
        state = state
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        (state >> 33) % limit
    };

    let mut data = doc("one\ntwo\nthree\n");
    let mut display_line = 0i64;
    let mut offset = 0i64;
    let mut last_updated = 0i64;

    for op in 0..2000u32 {
        if rand(4) == 0 {
            data.delete(
                &mut display_line,
                &mut offset,
                &mut last_updated,
                rand(3) == 0,
                false,
            );
        } else {
            let bytes: &[u8] = match rand(5) {
                0 => b"x",
                1 => b" ",
                2 => "中".as_bytes(),
                3 => b"\n",
                _ => b"\x1b",
            };
            let _ = data.insert(&mut display_line, &mut offset, bytes, &mut last_updated);
        }

        if rand(3) == 0 {
            display_line = rand(data.total() as u64) as i64;
            offset = rand(30) as i64;
        } else {
            // Most of the time the cursor stays at the end of the last row, where the lines
            // fill up and break and the joins happen.
            display_line = data.total() as i64 - 1;
            offset = data.display_line_length(display_line) as i64;
        }

        let mut whole = data.clone();
        whole.recount();
        assert_eq!(whole.total(), data.total(), "display lines after edit {op}");
        assert_eq!(whole.rows, data.rows, "wrap after edit {op}");
    }
}

#[tokio::test]
async fn an_enter_breaks_the_row_and_repaints_it() {
    let (mut term, mut session, mut client) = editor_pipe();
    // The `"\r\n"` pair is one Enter, as on the wire.
    keys(&client, b"hi\rthere\r");

    let mut data = doc("");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), b"hi\nthere\n");
    // An Enter ends the inner key loop, so the rows are painted again up to the status row,
    // which is the only place the port flushes. The text typed after the last Enter is not
    // on the screen yet — like C, `Ctrl-W` returns without repainting.
    let screen = painted(&mut client);
    assert!(screen.contains("hi"), "{screen}");
    assert!(screen.contains("there"), "{screen}");
}

#[tokio::test]
async fn a_tab_fills_the_rest_of_its_stop() {
    let (mut term, mut session, client) = editor_pipe();
    keys(&client, b"\tX");

    let mut data = doc("");
    edit(&mut term, &mut session, &mut data).await;
    let mut expected = vec![b' '; TAB_SIZE];
    expected.push(b'X');
    assert_eq!(saved(&data), expected);
}

#[tokio::test]
async fn the_status_row_describes_the_cursor_and_the_document() {
    let (mut term, mut session, mut client) = editor_pipe();
    keys(&client, b"\x1b[4~");

    let mut data = doc("one\ntwo\n");
    edit(&mut term, &mut session, &mut data).await;
    let painted = client.take_available();
    let status = screen(&painted).pop().expect("the status row").clone();
    // `[mode] … 第line/total行` (`editor.c:1300-1308`) — the mode and the hint open the row, the
    // cursor and the counter close it, and the last display line of a newline-terminated document
    // is the empty row the cursor ends on. The row is read off the screen rather than off the byte
    // stream because only the columns that changed are written again (`1152-1195`).
    assert!(
        status.starts_with("[插入] | 退出[Ctrl-X] | [变宽]"),
        "the mode and the hint open the row: {status:?}"
    );
    assert!(
        status.ends_with("[3,1] 第3/3行"),
        "the cursor and the counter close it: {status:?}"
    );
}

#[tokio::test]
async fn backspace_at_the_start_of_a_row_joins_it_to_the_one_above() {
    let (mut term, mut session, client) = editor_pipe();
    keys(&client, b"\x1b[B\x08");

    let mut data = doc("ab\ncd");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), b"abcd");
}

/// A document that ends on a line feed has the empty row the cursor stands on after `End`.
/// Backspace joins it upward, and C's re-split of the merged line starts at the cursor's own row
/// (`editor.c:926-928`) with the rows past it dropped (`908-933`) — so no empty row is left to
/// walk down onto, and the next backspace edits the text instead of joining a second time.
#[tokio::test]
async fn backspace_after_a_line_feed_leaves_no_row_below_the_text() {
    let (mut term, mut session, mut client) = editor_pipe();
    keys(&client, b"\x1b[F\x08\x1b[B");
    let mut data = doc("abc\n");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(data.total(), 1, "the join took the empty row with it");
    assert_eq!(saved(&data), b"abc");

    let painted = client.take_available();
    let rows = screen(&painted);
    let status = rows.last().expect("the status row");
    assert!(
        status.contains("第1/1行"),
        "walking down stayed on the document's last row: {status:?}"
    );

    let (mut term, mut session, client) = editor_pipe();
    keys(&client, b"\x1b[F\x08\x1b[B\x08");
    let mut data = doc("abc\n");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(
        data.total(),
        1,
        "the second backspace did not open a row again"
    );
    assert_eq!(saved(&data), b"ab");
}

/// A wrapped line keeps one display row per screen line, and a deletion that reaches the end of
/// the line pulls the line below up into that same window. C re-splits from the cursor's row across
/// `[from, last]` with one row of slack (`editor.c:926-928`) and lets the surplus rows go
/// (`908-933`), so a wrapped line shrinks its own rows instead of keeping a row the text no longer
/// fills — which is what left a row `↓` could walk onto.
#[tokio::test]
async fn backspace_in_a_wrapped_line_moves_its_rows_as_c_does() {
    let long = "y".repeat(100);
    for (suffix, total) in [("\n", 2usize), ("", 2usize)] {
        let (mut term, mut session, client) = editor_pipe();
        keys(&client, b"\x1b[F\x08\x1b[B");
        let mut data = doc(&format!("{long}{suffix}"));
        edit(&mut term, &mut session, &mut data).await;
        assert_eq!(
            data.total(),
            total,
            "a wrapped line ending in {suffix:?} keeps C's row count"
        );
    }
}

#[tokio::test]
async fn backspace_at_the_very_top_does_nothing() {
    let (mut term, mut session, client) = editor_pipe();
    keys(&client, b"a\x08\x08");

    let mut data = doc("");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), b"");
}

#[tokio::test]
async fn ctrl_k_takes_the_rest_of_the_row() {
    let (mut term, mut session, client) = editor_pipe();
    // `abc`, one column back onto the `c`, then the block delete.
    keys(&client, b"abc\x1b[D\x0b");

    let mut data = doc("");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), b"ab");
}

#[tokio::test]
async fn insert_switch_toggles_overwrite() {
    let (mut term, mut session, client) = editor_pipe();
    keys(&client, b"\x1b[2~ac");

    let mut data = doc("xyz");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), b"acz");
}

#[tokio::test]
async fn a_wide_character_takes_its_two_columns() {
    let (mut term, mut session, client) = editor_pipe();
    keys(&client, "中".as_bytes());

    let mut data = doc("");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), "中".as_bytes());
}

#[tokio::test]
async fn a_wide_character_deletes_whole() {
    let (mut term, mut session, client) = editor_pipe();
    // Right onto the last column of `中`, then one backspace: the character goes as one.
    keys(&client, b"\x1b[C\x08");

    let mut data = doc("中x");
    edit(&mut term, &mut session, &mut data).await;
    assert_eq!(saved(&data), b"x");
}

#[tokio::test]
async fn a_dropped_connection_ends_the_edit() {
    let (mut term, mut session, client) = editor_pipe();
    client.push(b"x");
    // Closing the client end is the end of stream the terminal reads.
    drop(client);

    let mut data = doc("");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, KEY_NULL);
    // Whatever was typed before the hang-up stays in the document, as in C.
    assert_eq!(saved(&data), b"x");
}

/// Filling the first data line to SCREEN_COLS pushes the cursor onto the second display row;
/// the view must scroll so the data line below the filled one stays visible on screen.
#[tokio::test]
async fn filling_a_line_to_full_keeps_the_next_data_line_visible() {
    let (mut term, mut session, mut client) = editor_pipe();
    let mut input = Vec::new();
    input.extend_from_slice(b"\x1b[B\x1b[A\x1b[C\x1b[C\x1b[C");
    for _ in 0..77 {
        input.push(b'a');
    }
    keys(&client, &input);

    let mut data = doc("abc\nkkk");
    edit(&mut term, &mut session, &mut data).await;

    let screen = painted(&mut client);
    assert!(
        screen.contains('k'),
        "second data line must remain visible: {screen}"
    );
}

/// The reported article-472411 keystrokes: down to the second data line, `Ctrl-Y` until nothing is
/// left below it, then `k`, `j`, `h`, one more `Ctrl-Y` and `b`. Each `Ctrl-Y` re-splits only the data
/// line it edited, from the row it edited (`editor.c:927-940`), so a row the cursor sits on survives an
/// emptied deletion as a zero-width row and the typing below it never reaches the first line: the digits
/// keep their 80 bytes and `b` is the whole of the second data line.
#[tokio::test]
async fn ctrl_y_then_typing_below_a_wrapped_first_line() {
    let (mut term, mut session, client) = editor_pipe();
    // Article 472411 content
    let content = "01234567890123456789012345678901234567890123456789012345678901234567890123456789\nabcdefg\n1234567890\n--\n※ 作者已于 2026-11-23 18:43:33 (UTC +0800) 修改本文※\n";

    let mut input = Vec::new();
    // Two down arrows: the first data line fills two display rows, so this is the second data line
    input.extend_from_slice(b"\x1b[B\x1b[B");
    // Delete all remaining lines (Ctrl-Y 4 times)
    input.extend_from_slice(&[0x19; 4]);
    // 'k' lands at the second data line's first column, 'jh' rides after it, the next
    // `Ctrl-Y` empties that row again and 'b' lands at its first column.
    input.push(b'k');
    input.extend_from_slice(b"jh");
    input.push(0x19);
    input.push(b'b');
    keys(&client, &input);

    let mut data = doc(content);
    edit(&mut term, &mut session, &mut data).await;

    let saved = String::from_utf8_lossy(&saved(&data)).into_owned();

    // The first data line is untouched: all 80 digits, and nothing typed joined itself to it.
    let first_line = saved.lines().next().unwrap_or("");
    assert_eq!(first_line.len(), 80, "first line: {first_line:?}");
    assert!(
        first_line.chars().all(|c| c.is_ascii_digit()),
        "first line is all digits: {first_line:?}"
    );

    let second_line = saved.lines().nth(1).unwrap_or("");
    assert_eq!(second_line, "b", "second line: {second_line:?}");
}

/// Regression for the article-472411 corruption: the first data line is exactly
/// SCREEN_COLS+'\n' (81 bytes), so it fills two display rows (row 0 = the 80 digits,
/// row 1 = the '\n'). Ctrl-Y from row 1 pulls each following line up into row 0; when
/// the last pull takes the empty trailing line, C keeps a zero-width row after the now
/// full-width line (`editor.c:927-940`) so `cursor_line()` stays a real row. A re-wrap
/// from the head drops that row, the cursor runs off the end, and the next keystroke is
/// located back onto row 0 — replacing the first digit and showing '9' where 'k' was typed.
#[tokio::test]
async fn typing_after_ctrl_y_all_below_wrapped_first_line() {
    let (mut term, mut session, client) = editor_pipe();
    let content = "01234567890123456789012345678901234567890123456789012345678901234567890123456789\nabcdefg\n1234567890\n--\n※ 作者已于 2026-11-23 18:43:33 (UTC +0800) 修改本文※\n";
    let mut input = Vec::new();
    // 1 down arrow → display row 1 = the '\n' segment of data line 0
    input.extend_from_slice(b"\x1b[B");
    // Five `Ctrl-Y`s: each pull takes the next data line up into row 0, until only the
    // 80 digits and C's empty trailing row are left.
    input.extend_from_slice(&[0x19; 5]);
    // 'k' lands on the row the cursor sits on, so it rides onto the digits.
    input.push(b'k');
    keys(&client, &input);
    let mut data = doc(content);
    edit(&mut term, &mut session, &mut data).await;
    let saved = String::from_utf8_lossy(&saved(&data)).into_owned();

    // First data line: 80 digits + 'k' = 81 bytes (k is appended, not inserted at pos 0)
    let first = saved.lines().next().unwrap_or("");
    assert_eq!(
        first.len(),
        81,
        "first data line should be 80 digits + 'k' = 81 bytes, got: {:?}",
        first
    );
    assert!(
        first.ends_with('k'),
        "'k' should be at end of first data line, not inserted at pos 0: {:?}",
        first
    );
    assert!(
        first.starts_with('0'),
        "first data line should start with '0' (not replaced by 'k'): {:?}",
        first
    );
}

/// Regression: the same keystrokes, then `Ctrl-Y` deletes the typed `k` and `b` lands on the
/// empty row the deletion left behind — the reported symptom was '8' showing there.
#[tokio::test]
async fn typing_after_repeated_ctrl_y_at_wrapped_first_line_end() {
    let (mut term, mut session, client) = editor_pipe();
    let content = "01234567890123456789012345678901234567890123456789012345678901234567890123456789\nabcdefg\n1234567890\n--\n※ 作者已于 2026-11-23 18:43:33 (UTC +0800) 修改本文※\n";
    let mut input = Vec::new();
    input.extend_from_slice(b"\x1b[B");
    input.extend_from_slice(&[0x19; 5]);
    input.push(b'k');
    // `Ctrl-Y` again empties that row: 'k' was the only text on it
    input.push(0x19);
    input.push(b'b');
    keys(&client, &input);
    let mut data = doc(content);
    edit(&mut term, &mut session, &mut data).await;
    let saved = String::from_utf8_lossy(&saved(&data)).into_owned();

    // First line: 80 digits + 'b' = 81 bytes ('b' appended, not replacing first digit)
    let first = saved.lines().next().unwrap_or("");
    assert_eq!(
        first.len(),
        81,
        "first line should be 80 digits + 'b' = 81 bytes, got len {}: {:?}",
        first.len(),
        first
    );
    assert!(
        first.ends_with('b'),
        "'b' should be at end of first line: {:?}",
        first
    );
    assert!(
        first.starts_with("0123456789"),
        "first line should start with digits (not replaced): {:?}",
        first
    );
}

/// `Ctrl-Y` deletes a blank line: "a\n\nb\nc\n" has a blank '\n' row at display row 1, and
/// one `Ctrl-Y` there collapses it exactly as C does, leaving "a\nb\nc\n".
#[tokio::test]
async fn ctrl_y_removes_a_blank_line() {
    let (mut term, mut session, client) = editor_pipe();
    let mut input = Vec::new();
    input.extend_from_slice(b"\x1b[B"); // down onto the blank row
    input.push(0x19); // Ctrl-Y
    keys(&client, &input);
    let mut data = doc("a\n\nb\nc\n");
    edit(&mut term, &mut session, &mut data).await;
    let saved = String::from_utf8_lossy(&saved(&data)).into_owned();
    assert_eq!(saved, "a\nb\nc\n", "the blank line is gone: {:?}", saved);
}

/// On the last content line, `Ctrl-Y` removes the text and — matching C — keeps a zero-width
/// trailing row (`editor.c:927-940`), so the next keystroke lands on it and appends ("a\nb\nk")
/// instead of corrupting the document; a second `Ctrl-Y` there is a no-op.
#[tokio::test]
async fn ctrl_y_on_last_line_keeps_empty_row_then_appends() {
    // Just the delete: the last line's text goes, an empty row survives.
    let (mut term, mut session, client) = editor_pipe();
    let mut input = Vec::new();
    input.extend_from_slice(b"\x1b[B\x1b[B"); // down to "c\n" (row 2)
    input.push(0x19);
    keys(&client, &input);
    let mut data = doc("a\nb\nc\n");
    edit(&mut term, &mut session, &mut data).await;
    let text = String::from_utf8_lossy(&saved(&data)).into_owned();
    assert_eq!(
        text, "a\nb\n",
        "the last line's text is deleted: {:?}",
        text
    );
    assert_eq!(
        data.total(),
        3,
        "C's empty trailing row survives: total {}",
        data.total()
    );

    // Delete then type: 'k' lands on that empty row and appends.
    let (mut term, mut session, client) = editor_pipe();
    let mut input = Vec::new();
    input.extend_from_slice(b"\x1b[B\x1b[B");
    input.push(0x19); // Ctrl-Y removes 'c'
    input.push(0x19); // Ctrl-Y on the empty row is a no-op
    input.push(b'k');
    keys(&client, &input);
    let mut data = doc("a\nb\nc\n");
    edit(&mut term, &mut session, &mut data).await;
    let text = String::from_utf8_lossy(&saved(&data)).into_owned();
    assert_eq!(
        text, "a\nb\nk",
        "typing after the empty row appends: {:?}",
        text
    );
}

// ---- the painted screen ----

/// The bytes the editor wrote, applied to a grid: the screen the user sees rather than the
/// escape sequences that produced it. Wide enough for the whole status line.
fn screen(bytes: &[u8]) -> Vec<String> {
    const ROWS: usize = SCREEN_ROWS;
    const COLS: usize = 240;
    // A cell, not a byte: `\033[row;colH` counts columns, and a Chinese character takes two of
    // them, so a byte grid would land a partial repaint of the status row two columns early.
    // `None` is the right half of a wide character and renders as nothing.
    let blank = || vec![Some(" ".to_string()); COLS];
    let mut grid = vec![blank(); ROWS];
    // DECSTBM, as the editor sets it (`editor.c:1438-1446`, `5da34eb`): a line feed scrolls only the
    // rows between the region's top and bottom, which is what keeps the status row out of it. `None`
    // is the whole grid, the way the model worked before the switch existed.
    let mut region: Option<(i64, i64)> = None;
    let (mut r, mut c) = (0usize, 0usize);
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == 0x1b {
            if i + 1 < bytes.len() && bytes[i + 1] == b'[' {
                let mut j = i + 2;
                let mut params: Vec<u8> = Vec::new();
                while j < bytes.len()
                    && !((bytes[j] as char).is_ascii_alphabetic() || bytes[j] == b'~')
                {
                    params.push(bytes[j]);
                    j += 1;
                }
                let f = if j < bytes.len() { bytes[j] } else { b' ' };
                let nums: Vec<i64> = String::from_utf8_lossy(&params)
                    .split(';')
                    .map(|s| s.trim_start_matches('?').parse().unwrap_or(0))
                    .collect();
                match f {
                    b'H' | b'f' => {
                        let rr = *nums.first().unwrap_or(&1);
                        let cc = *nums.get(1).unwrap_or(&1);
                        r = (rr.max(1) as usize - 1).min(ROWS - 1);
                        c = (cc.max(1) as usize - 1).min(COLS - 1);
                    }
                    b'K' => {
                        let row = &mut grid[r.min(ROWS - 1)];
                        for cell in row.iter_mut().skip(c.min(COLS - 1)) {
                            *cell = Some(" ".to_string());
                        }
                    }
                    b'J' if nums.first() == Some(&2) => {
                        for row in grid.iter_mut() {
                            *row = blank();
                        }
                    }
                    // `prints("\033[1;%dr")` sets the region and `\033[r` gives the grid back.
                    b'r' => {
                        region = match (nums.first(), nums.get(1)) {
                            (Some(t), Some(b)) if *b > 0 => Some((*t, *b)),
                            (Some(b), None) if *b > 0 => Some((1, *b)),
                            _ => None,
                        };
                    }
                    // `clrregion` (`screen.c:90-104`): delete `n` rows from the cursor down, inside
                    // the region, with the freed rows coming back blank at its bottom.
                    b'M' => {
                        let n = *nums.first().unwrap_or(&1).max(&1) as usize;
                        let (top, bottom) = region.unwrap_or((1, ROWS as i64));
                        let top = (top as usize).saturating_sub(1).min(ROWS - 1);
                        let bottom = (bottom as usize).clamp(1, ROWS) - 1;
                        let begin = r.clamp(top, bottom);
                        if begin < bottom {
                            for _ in 0..n {
                                for rr in begin..bottom {
                                    grid[rr] = grid[rr + 1].clone();
                                }
                                grid[bottom] = blank();
                            }
                        }
                    }
                    _ => {}
                }
                i = j + 1;
            } else {
                i += 1;
            }
            continue;
        }
        match b {
            b'\n' => {
                // A line feed on the region's bottom row scrolls the region, and nothing outside it.
                // Without a region the boundary is the last row of the grid, as it has always been.
                let (top, bottom) = region.unwrap_or((1, ROWS as i64));
                let top = (top as usize).saturating_sub(1).min(ROWS - 1);
                let bottom = (bottom as usize).clamp(1, ROWS) - 1;
                if r >= bottom {
                    for rr in top..bottom {
                        grid[rr] = grid[rr + 1].clone();
                    }
                    grid[bottom] = blank();
                } else {
                    r += 1;
                }
                i += 1;
            }
            b'\r' => {
                c = 0;
                i += 1;
            }
            // The bell and the backspace the status line never uses move nothing.
            7 => i += 1,
            8 => {
                c = c.saturating_sub(1);
                i += 1;
            }
            _ => {
                let n = crate::text::seq_len(b).min(bytes.len() - i).max(1);
                let ch = String::from_utf8_lossy(&bytes[i..i + n]);
                let width = crate::text::multibyte_width(&bytes[i..i + n], n, false).max(1);
                if r < ROWS && c < COLS {
                    grid[r][c] = Some(ch.to_string());
                    if width > 1 && c + 1 < COLS {
                        grid[r][c + 1] = None;
                    }
                }
                c = (c + width).min(COLS - 1);
                i += n;
            }
        }
    }
    grid.iter()
        .map(|row| {
            row.iter()
                .flatten()
                .map(String::as_str)
                .collect::<String>()
                .trim_end()
                .to_string()
        })
        .collect()
}

/// The editor in its own task over a byte pipe, so a test can hand the keys over in pieces and
/// read the screen back when the edit is over.
async fn spawn_edit(content: &str) -> (Pipe, tokio::task::JoinHandle<EditorData>) {
    let (client, server) = Pipe::new();
    let content = content.to_string();
    let task = tokio::spawn(async move {
        let mut term = Terminal::new(ByteIo::Pipe(server));
        let mut session = crate::session::offline_session();
        // A fresh action time keeps the paths' `online_update(None)` inside the refresh
        // interval and therefore off the database.
        session.current_action_tm = session::now();
        let mut data = doc(&content);
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            editor_display(&mut term, &mut session, &mut data),
        )
        .await;
        data
    });
    (client, task)
}

/// One burst of keys — every byte is already buffered when the editor next reads, which is
/// what a fast typist sends — and the exit that follows it. The screen and the document the
/// edit left behind come back.
async fn edit_burst(content: &str, input: &[u8]) -> (Vec<String>, EditorData) {
    let (mut client, task) = spawn_edit(content).await;
    let mut keys = input.to_vec();
    keys.push(ctrl(b'W') as u8);
    client.push(&keys);
    let data = task.await.expect("the burst ended the edit");
    (screen(&client.take_available()), data)
}

/// `[mode] … [row,col] 第line/total行` (`editor.c:1300-1308`) — the window the editor claims to be
/// showing, read from the cursor bracket that sits just before the line counter.
fn status_window(rows: &[String]) -> (i64, i64) {
    let status = rows.last().expect("the status row");
    let mark_at = status.find('第').expect("the line field");
    let close = status[..mark_at].rfind(']').expect("the cursor field");
    let open = status[..close].rfind('[').expect("the cursor field");
    let row_pos: i64 = status[open + 1..close]
        .split(',')
        .next()
        .expect("the row")
        .parse()
        .expect("a row number");
    let mark = mark_at + '第'.len_utf8();
    let line = &status[mark..];
    let cursor: i64 = line[..line.find('/').expect("the total")]
        .trim()
        .parse()
        .expect("a line number");
    (row_pos, cursor)
}

/// The text rows that do not show the document row the status window points at: the screen is
/// behind the text, which is the whole complaint about rows that vanish.
fn rows_behind_document(rows: &[String], data: &EditorData) -> Vec<String> {
    let (row_pos, cursor) = status_window(rows);
    let top = cursor - row_pos;
    let mut bad = Vec::new();
    for (i, shown) in rows[..SCREEN_ROWS - 1].iter().enumerate() {
        let index = top + i as i64;
        let want = if index < 0 || index >= data.total() as i64 {
            String::new()
        } else {
            let mut text = String::from_utf8_lossy(data.display_line(index)).into_owned();
            while text.ends_with('\n') || text.ends_with('\r') {
                text.pop();
            }
            text
        };
        if shown.trim_end() != want.trim_end() {
            bad.push(format!(
                "row {}: screen {:?} != document {:?}",
                i + 1,
                shown.trim_end(),
                want.trim_end()
            ));
        }
    }
    bad
}

/// A line of `n` letters, so a wrapped document is spelled out rather than pasted.
fn letters(n: usize) -> String {
    (0..n)
        .map(|i| (b'a' + (i % 26) as u8) as char)
        .collect::<String>()
}

/// Regression for the rows that disappear while the text stays intact: the keys arrive as one
/// batch, so `Ctrl-Y` blanks the rows below it and the `Ctrl-K` that follows narrows the paint
/// band to its own row (`editor.c:1504-1507`, and the batched `continue` at `2469-2480`). C lets
/// the narrower band win and leaves the rows blank until the file is reopened; the port widens
/// it back over everything the batch blanked.
#[tokio::test]
async fn a_batched_delete_and_kill_repaints_the_rows_it_blanked() {
    let content = format!(
        "a\n{}\n{}\nabc\n{}\n{}\n",
        letters(5),
        letters(78),
        letters(17),
        letters(80)
    );
    // `Ctrl-Y` on the second row, then `Ctrl-K` before the screen is repainted.
    let (rows, data) = edit_burst(&content, &[0x19, 0x0b]).await;
    assert!(
        rows_behind_document(&rows, &data).is_empty(),
        "every row the batch blanked came back: {rows:#?}"
    );
}

/// Regression for the same symptom from the typing side: a character that pushes its line over
/// the row boundary shoves every row below it down one, so the redraw has to reach as far as the
/// document used to end (`editor.c:743-750`, `702`). Stopping at the last row of the line that was
/// edited leaves the rows below showing the text one row too high.
#[tokio::test]
async fn a_row_created_by_typing_repaints_what_it_pushed_down() {
    let content = format!("{}\n{}\n{}\n", letters(79), letters(60), letters(60));
    let (rows, data) = edit_burst(&content, b"z").await;
    assert_eq!(data.total(), 5, "the line split into a second row");
    assert!(
        rows_behind_document(&rows, &data).is_empty(),
        "the rows the new one pushed down were redrawn: {rows:#?}"
    );
}

/// Regression for the typed character that never shows: an insert leaves its own row waiting
/// for the paint pass, and `Ctrl-W` in the same batch used to end the edit right there
/// (`1508-1511`), so the screen kept the text as it was before the keystroke. The port paints
/// the pending row before it returns.
#[tokio::test]
async fn the_exit_key_waits_for_the_row_just_typed() {
    let (rows, data) = edit_burst("abcdef\nghijkl\n", b"z").await;
    assert_eq!(data.display_line(0), b"zabcdef\n");
    assert_eq!(rows[0], "zabcdef", "the typed letter is on the screen");
    assert!(
        rows_behind_document(&rows, &data).is_empty(),
        "the whole screen caught up: {rows:#?}"
    );
}

/// Regression for the Enter or Delete that takes two presses: a sequence split across two
/// reads used to answer an escape key and throw the rest of the buffer away, which ate both the
/// key and the Enter typed behind it. `igetch` (`io.c:1355-1909`) consumes the buffer the same
/// way; the port waits briefly for the rest instead.
#[tokio::test]
async fn a_key_split_across_two_reads_still_edits() {
    let (mut client, task) = spawn_edit("abc\ndef\n").await;
    client.push(b"\x1b[3");
    tokio::time::sleep(Duration::from_millis(20)).await;
    client.push(b"~\r");
    tokio::time::sleep(Duration::from_millis(20)).await;
    client.push(&[ctrl(b'W') as u8]);
    let data = task.await.expect("the edit stopped");

    assert_eq!(
        saved(&data),
        b"\nbc\ndef\n",
        "one Delete and one Enter, not an escape and a lost Enter"
    );
    let rows = screen(&client.take_available());
    assert_eq!(rows[0], "", "the row the Enter opened");
    assert_eq!(rows[1], "bc");
}

/// `ESC[H` and `ESC[F`, the xterm-style Home and End, are editing keys: C's tables
/// (`io.c:1144-1250`) leave them unmapped, so they fall through as text and the editor paints a
/// star. The port reads them as the keys every terminal client sends.
#[tokio::test]
async fn home_and_end_move_the_cursor_rather_than_insert_text() {
    let (rows, data) = edit_burst("one\ntwo\nthree\n", b"\x1b[F").await;
    assert!(
        !rows.iter().any(|row| row.contains('*')),
        "no escape painted as a star: {rows:#?}"
    );
    assert_eq!(
        saved(&data),
        b"one\ntwo\nthree\n",
        "the keys edited nothing"
    );
    // The last display row of a newline-terminated document is the empty one after it.
    assert_eq!(status_window(&rows).1, data.total() as i64);

    let (rows, data) = edit_burst("one\ntwo\nthree\n", b"\x1b[H").await;
    assert_eq!(status_window(&rows).1, 1);
    assert_eq!(saved(&data), b"one\ntwo\nthree\n");
    assert!(rows_behind_document(&rows, &data).is_empty());
}

/// C's `test_editor.c` #15, the data half: a reload re-splits the text at another width
/// without changing a byte of it, measures wide text in columns, and ignores a width
/// outside the grid or the one already in effect.
#[test]
fn a_reload_resplits_the_text_at_another_width() {
    let text = "x".repeat(100);
    let mut data = doc(&text);
    assert_eq!(data.cols, SCREEN_COLS, "a loaded document knows its width");
    assert_eq!(data.total(), 2, "the 100 character line wraps once at 80");
    assert_eq!(data.display_line_length(0), SCREEN_COLS);

    assert!(data.reload(100), "editor_data_reload(100) succeeds");
    assert_eq!(data.cols, 100, "the document follows the new width");
    assert_eq!(data.total(), 1, "the whole line fits at 100 columns");
    assert_eq!(data.display_line_length(0), 100);
    assert_eq!(saved(&data), text.as_bytes(), "widening kept the text");

    assert!(data.reload(SCREEN_COLS), "editor_data_reload(80) succeeds");
    assert_eq!(data.display_line_length(0), SCREEN_COLS);
    assert_eq!(saved(&data), text.as_bytes(), "narrowing kept the text");

    assert!(!data.reload(50), "a width below the minimum is ignored");
    assert_eq!(data.cols, SCREEN_COLS);
    assert!(!data.reload(300), "a width above the maximum is ignored");
    assert!(!data.reload(SCREEN_COLS), "the same width is a no-op");

    // 60 wide characters take 120 columns: two lines at 80, one at 160.
    let wide = "测".repeat(60);
    let mut data = EditorData::load(wide.as_bytes(), true, SCREEN_COLS);
    assert_eq!(data.total(), 2, "120 display columns wrap into two lines");
    assert_eq!(
        data.display_line_length(0),
        120,
        "40 characters on the head"
    );
    assert_eq!(data.display_line_length(1), 60, "20 on the tail");

    assert!(data.reload(160), "editor_data_reload(160) succeeds");
    assert_eq!(data.total(), 1, "120 display columns fit one line at 160");
    assert_eq!(
        data.display_line_length(0),
        180,
        "all 60 characters in bytes"
    );
    assert_eq!(
        saved(&data),
        wide.as_bytes(),
        "the wide text survived widening"
    );

    assert!(data.reload(240));
    assert_eq!(data.total(), 1, "the wide text still fits at 240");

    assert!(data.reload(SCREEN_COLS));
    assert_eq!(
        data.display_line_length(0),
        120,
        "wraps back at 40 characters"
    );
    assert_eq!(
        saved(&data),
        wide.as_bytes(),
        "the wide text survived narrowing"
    );
}

/// C's `test_editor.c` #15, the live half: a client that grew to 100 columns is told
/// through the size handle, and the editor comes back on the same byte of text with the
/// cursor on the line it was on.
#[tokio::test]
async fn a_resize_resplits_the_text_under_the_cursor() {
    let (mut client, server) = Pipe::new();
    let size = ScreenSize::new();
    let task = tokio::spawn({
        let size = size.clone();
        async move {
            let mut term = Terminal::with_size(ByteIo::Pipe(server), size);
            let mut session = crate::session::offline_session();
            session.current_action_tm = session::now();
            let mut data = doc("one\ntwo\nthree");
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                editor_display(&mut term, &mut session, &mut data),
            )
            .await;
            data
        }
    });

    // The pending report is taken by the first read and surfaces as `KEY_RESIZE`; the end
    // key and the exit follow it.
    size.set(24, 100);
    client.push(b"\x1b[F");
    client.push(&[ctrl(b'W') as u8]);

    let data = task.await.expect("the resize ended the edit");
    let rows = screen(&client.take_available());
    assert_eq!(
        data.cols, 100,
        "the editor follows the resize to 100 columns"
    );
    assert_eq!(data.total(), 3);
    assert_eq!(saved(&data), b"one\ntwo\nthree", "the resize kept the text");
    assert!(
        !rows.iter().any(|row| row.contains("终端窗口过小")),
        "a usable size never shows the wait page"
    );
    let status = rows.last().expect("the status row");
    assert!(
        status.contains("[3,6]"),
        "the cursor stayed on the line it was on, behind the same text: {status:?}"
    );
    assert_eq!(status_window(&rows), (3, 3));
}

// ---- the ESC colour assistant, the resize clamp and a wide ESC line ----

/// The colour question, its refusal and the standard hint, as they reach the terminal.
const ASK_FG: &[u8] = "前景颜色?".as_bytes();
const ASK_BG: &[u8] = "背景颜色?".as_bytes();
const ASK_BAD: &[u8] = "选项错误".as_bytes();
const HINT: &[u8] = b"Ctrl-X";

/// How often a byte stream contains `needle`.
fn count(hay: &[u8], needle: &[u8]) -> usize {
    if needle.is_empty() || needle.len() > hay.len() {
        return 0;
    }
    hay.windows(needle.len()).filter(|w| *w == needle).count()
}

/// Every `ESC [ row ; col H` the editor wrote, in order: the last of them is where the cursor
/// was left, which is what C's `test_editor.c` reads out of its `moveto` stub.
fn cursor_moves(painted: &[u8]) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut i = 0usize;
    while i + 1 < painted.len() {
        if painted[i] != 0x1b || painted[i + 1] != b'[' {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        let mut params: Vec<u8> = Vec::new();
        while j < painted.len() && (painted[j].is_ascii_digit() || painted[j] == b';') {
            params.push(painted[j]);
            j += 1;
        }
        if j >= painted.len() || painted[j] != b'H' {
            i = j;
            continue;
        }
        let nums: Vec<usize> = String::from_utf8_lossy(&params)
            .split(';')
            .map(|s| s.parse().unwrap_or(1))
            .collect();
        out.push((*nums.first().unwrap_or(&1), *nums.get(1).unwrap_or(&1)));
        i = j + 1;
    }
    out
}

/// The screen row a piece of text was painted on: the cursor move just before its last print.
fn painted_row(painted: &[u8], needle: &[u8]) -> Option<usize> {
    let at = painted.windows(needle.len()).rposition(|w| w == needle)?;
    cursor_moves(&painted[..at]).pop().map(|(row, _)| row)
}

/// The standard hints came back on the status row after the question was last printed. C's
/// `prompt_restored` is about that order, not about both texts merely being present.
fn hints_after(painted: &[u8], needle: &[u8]) -> bool {
    let Some(at) = painted.windows(needle.len()).rposition(|w| w == needle) else {
        return false;
    };
    count(&painted[at..], HINT) > 0
}

/// The editor fed a script of separate reads, then `Ctrl-W`. An `ESC` and the byte behind it in
/// one chunk are the one round C's `push_esc(key)` scripts; two chunks are the split
/// `push_esc(0)` shape, where the escaped key arrives on a later read.
async fn edit_script(content: &str, script: &[&[u8]]) -> (Vec<String>, Vec<u8>, EditorData) {
    let (mut client, task) = spawn_edit(content).await;
    for chunk in script {
        client.push(chunk);
        tokio::time::sleep(Duration::from_millis(120)).await;
    }
    client.push(&[ctrl(b'W') as u8]);
    let data = task.await.expect("the script ended the edit");
    let painted = client.take_available();
    (screen(&painted), painted, data)
}

/// A resize is reported at the start of a read, the way `igetch` takes the size the transport
/// recorded (`io.c:1126-1129`), so a test cannot simply change the window while the editor is
/// parked on its next key: one key has to arrive to release the wait. `Ctrl-@` is that key — the
/// inner loop's `0` arm takes no action, keeps the loop going, and the read behind it reports the
/// window change. C's `test_editor.c` pushes the resize key itself for the same reason.
fn wake_resize(client: &Pipe, size: &ScreenSize, rows: usize, cols: usize) {
    size.set(rows as u32, cols as u32);
    client.push(&[0u8]);
}

/// The editor in its own task with the two handles a session may need to poke from outside:
/// the window size the transport reports, and the daemon's exit watch, whose wake answers a
/// waiting read with the `KEY_TIMEOUT` C's `igetch` returned. The key that ended the edit comes
/// back with the document.
async fn spawn_poked_edit(
    content: &str,
) -> (
    Pipe,
    ScreenSize,
    ExitWatch,
    tokio::task::JoinHandle<(u32, EditorData)>,
) {
    let (client, server) = Pipe::new();
    let size = ScreenSize::new();
    let exit = ExitWatch::default();
    let content = content.to_string();
    let task = tokio::spawn({
        let size = size.clone();
        let exit = exit.clone();
        async move {
            let mut term = Terminal::with_size(ByteIo::Pipe(server), size);
            term.set_exit_watch(exit);
            let mut session = crate::session::offline_session();
            session.current_action_tm = session::now();
            let mut data = doc(&content);
            let key = tokio::time::timeout(
                Duration::from_secs(5),
                editor_display(&mut term, &mut session, &mut data),
            )
            .await
            .expect("the edit stopped reading keys");
            (key, data)
        }
    });
    (client, size, exit, task)
}

/// C's `test_editor.c` #15, the shrink: the cursor's row is below the new grid, so the view
/// scrolls and leaves it on the last visible row (`editor.c:3109-3113`).
#[tokio::test]
async fn a_shrink_pulls_the_cursor_back_onto_the_last_visible_row() {
    let text = "x\n".repeat(50);
    let (mut client, size, _exit, task) = spawn_poked_edit(&text).await;

    // The 40-row window is in effect from the first read, and the bottom of the document is
    // row 39 of it.
    size.set(40, SCREEN_COLS as u32);
    client.push(&[ctrl(b'B') as u8]);
    tokio::time::sleep(Duration::from_millis(120)).await;
    wake_resize(&client, &size, SCREEN_ROWS, SCREEN_COLS);
    client.push(&[ctrl(b'W') as u8]);

    let (key, data) = task.await.expect("the shrink ended the edit");
    assert_eq!(
        key,
        ctrl(b'W'),
        "the edit ends on the exit key after a shrink"
    );
    let painted = client.take_available();
    let (row, col) = *cursor_moves(&painted)
        .last()
        .expect("the editor left the cursor somewhere");
    assert_eq!(
        row,
        SCREEN_ROWS - 1,
        "the cursor line of a shrink is on the last visible row"
    );
    assert_eq!(col, 1, "the cursor column survives the shrink");
    assert_eq!(saved(&data), text.as_bytes(), "a shrink keeps the text");
}

/// C's `test_editor.c` #15, the grow: the new grid has rows the old one lacked, and the
/// navigation walks onto them.
#[tokio::test]
async fn a_grow_makes_new_rows_walkable() {
    let text = "x\n".repeat(50);
    let (mut client, size, _exit, task) = spawn_poked_edit(&text).await;

    // Twenty-four rows first: the bottom of the screen is row 23, and a Down after the grow
    // steps onto the row that was not on screen before.
    client.push(&[ctrl(b'B') as u8]);
    tokio::time::sleep(Duration::from_millis(120)).await;
    wake_resize(&client, &size, 40, SCREEN_COLS);
    client.push(b"\x1b[B");
    client.push(&[ctrl(b'W') as u8]);

    let (key, data) = task.await.expect("the grow ended the edit");
    assert_eq!(
        key,
        ctrl(b'W'),
        "the edit ends on the exit key after a grow"
    );
    let painted = client.take_available();
    let (row, _) = *cursor_moves(&painted)
        .last()
        .expect("the editor left the cursor somewhere");
    assert_eq!(
        row, SCREEN_ROWS,
        "a Down after a grow steps onto a newly visible row"
    );
    assert_eq!(saved(&data), text.as_bytes(), "a grow keeps the text");
}

/// The new case of C's `test_editor.c` #15 (`2f7aa16`): a shrink with the cursor on the last
/// line, then growing back. The view scrolls up so the last line sits on the new bottom row, a
/// Down there is refused instead of stepping onto a line past the text, and a Left reads the
/// last data line — C's editor used to index a NULL line and crash.
#[tokio::test]
async fn growing_back_at_the_text_end_leaves_no_blank_rows() {
    // Fifty lines, the last one without a closing line feed, in a 40-row window.
    let text = format!("{}x", "x\n".repeat(49));
    let (mut client, size, _exit, task) = spawn_poked_edit(&text).await;

    size.set(40, SCREEN_COLS as u32);
    client.push(b"\x1b[F");
    tokio::time::sleep(Duration::from_millis(120)).await;
    wake_resize(&client, &size, SCREEN_ROWS, SCREEN_COLS);
    tokio::time::sleep(Duration::from_millis(120)).await;
    wake_resize(&client, &size, 40, SCREEN_COLS);
    client.push(b"\x1b[B");
    client.push(b"\x1b[D");
    client.push(&[ctrl(b'W') as u8]);

    let (key, data) = task.await.expect("the grow at the text end ended the edit");
    assert_eq!(
        key,
        ctrl(b'W'),
        "the edit ends on the exit key after a grow at the text end"
    );
    let painted = client.take_available();
    let (row, col) = *cursor_moves(&painted)
        .last()
        .expect("the editor left the cursor somewhere");
    assert_eq!(
        row,
        40 - 1,
        "the last line sits on the new bottom row after the grow"
    );
    assert_eq!(col, 1, "Left on the last line starts from its first column");
    assert_eq!(
        saved(&data),
        text.as_bytes(),
        "a grow at the text end keeps the text"
    );
}

/// The last case of C's #15: a resize the display layer cannot serve ends the edit at once.
/// C forces the refusal through a stub; the Rust wait answers it from the terminal's own exit
/// watch (`screen_wait_min_size`, `src/screen.rs:69-73`), which is what a daemon going down
/// while the client is too narrow looks like.
#[tokio::test]
async fn a_resize_to_an_usable_size_can_never_be_served_ends_the_edit() {
    let (client, size, exit, task) = spawn_poked_edit("one\ntwo").await;

    size.set(10, 40);
    exit.exit();

    // The pushed key only wakes the read: the pending size is reported before any byte of it
    // is decoded, and the refusal to redraw ends the edit behind it.
    client.push(&[ctrl(b'W') as u8]);

    let (key, _) = task.await.expect("the unusable size ended the edit");
    assert_eq!(
        key, KEY_NULL,
        "the editor leaves when no usable size can be reached"
    );
}

/// C's `test_editor.c` #16: `ESC F` takes the message part of the status row for its question,
/// and the digit answered becomes the foreground sequence typed into the text.
#[tokio::test]
async fn esc_f_asks_for_a_foreground_colour_and_inserts_it() {
    let (rows, painted, data) = edit_script("", &[b"\x1bF", b"5", b"Hi"]).await;
    assert_eq!(
        saved(&data),
        b"\x1b[35mHi",
        "ESC F 5 inserts the foreground colour sequence"
    );
    assert_eq!(
        data.display_line_length(0),
        7,
        "the colour sequence is stored byte by byte"
    );
    assert_eq!(
        data.display_line_width(0),
        7,
        "every byte of the colour sequence is one column"
    );
    assert_eq!(count(&painted, ASK_FG), 1, "ESC F asks for the colour");
    assert_eq!(
        painted_row(&painted, ASK_FG),
        Some(SCREEN_ROWS),
        "the question takes the message part of the status row"
    );
    assert!(
        hints_after(&painted, ASK_FG),
        "the standard hints come back after the question is answered"
    );
    assert_eq!(count(&painted, ASK_BAD), 0, "5 is a valid colour digit");
    assert!(
        rows.last().expect("the status row").contains("Ctrl-X"),
        "the edit ends with the hints, not the question"
    );
}

/// C's #16: the lowercase `b` takes the same digits for the background.
#[tokio::test]
async fn esc_b_asks_for_a_background_colour() {
    let (_rows, painted, data) = edit_script("", &[b"\x1bb", b"4"]).await;
    assert_eq!(
        saved(&data),
        b"\x1b[44m",
        "ESC b 4 inserts the background colour sequence"
    );
    assert_eq!(
        count(&painted, ASK_BG),
        1,
        "ESC b asks for the background colour"
    );
    assert_eq!(count(&painted, ASK_FG), 0, "and not the foreground one");
    assert!(hints_after(&painted, ASK_BG), "the hints come back");
}

/// C's #16: `ESC R` restores the default colour without asking anything.
#[tokio::test]
async fn esc_r_inserts_the_default_colour_and_asks_nothing() {
    let (_rows, painted, data) = edit_script("", &[b"\x1bR"]).await;
    assert_eq!(
        saved(&data),
        b"\x1b[0m",
        "ESC R inserts the default colour sequence"
    );
    assert_eq!(count(&painted, ASK_FG), 0, "ESC R asks nothing");
    assert_eq!(count(&painted, ASK_BG), 0, "ESC R asks nothing");
    assert_eq!(count(&painted, ASK_BAD), 0, "ESC R refuses nothing");
}

/// C's #16: a digit outside 0-7 is refused, the refusal holds the status row until a key
/// dismisses it, and that dismissing key is thrown away.
#[tokio::test]
async fn a_colour_digit_out_of_range_is_refused_and_its_dismissal_key_is_thrown_away() {
    let (_rows, painted, data) = edit_script("", &[b"\x1bF", b"9", b"AHi"]).await;
    assert_eq!(
        saved(&data),
        b"Hi",
        "an out of range colour inserts nothing, and its dismissal key is thrown away"
    );
    assert_eq!(
        count(&painted, ASK_BAD),
        1,
        "an out of range colour is refused"
    );
    assert_eq!(
        painted_row(&painted, ASK_BAD),
        Some(SCREEN_ROWS),
        "the refusal is shown in the message part of the status row"
    );
    assert!(
        hints_after(&painted, ASK_BAD),
        "the standard hints come back after the refusal is dismissed"
    );
}

/// C's #16: `ESC ESC` is an escape byte of its own, and typing goes on behind it.
#[tokio::test]
async fn esc_esc_inserts_a_literal_escape_byte() {
    let (_rows, painted, data) = edit_script("ab", &[&[ctrl(b'E') as u8], b"\x1b\x1b", b"X"]).await;
    assert_eq!(
        saved(&data),
        b"ab\x1bX",
        "ESC ESC inserts a literal ESC byte at the end of the line"
    );
    assert_eq!(count(&painted, ASK_FG), 0, "ESC ESC asks nothing");
    assert_eq!(count(&painted, ASK_BAD), 0, "ESC ESC refuses nothing");
}

/// C's #16, the split shape: the escaped key of an `ESC` pair arrives on a later read.
#[tokio::test]
async fn a_split_esc_pair_asks_the_same_question() {
    let (_rows, painted, data) = edit_script("", &[b"\x1b", b"F", b"5"]).await;
    assert_eq!(
        saved(&data),
        b"\x1b[35m",
        "a split ESC F 5 inserts the same sequence"
    );
    assert_eq!(
        count(&painted, ASK_FG),
        1,
        "a split ESC F asks for the foreground colour"
    );
}

/// C's #16, the split pair of the literal case: two lone escapes, one escape byte out.
#[tokio::test]
async fn a_split_esc_esc_inserts_one_literal_escape_byte() {
    let (_rows, _painted, data) =
        edit_script("ab", &[&[ctrl(b'E') as u8], b"\x1b", b"\x1b", b"X"]).await;
    assert_eq!(
        saved(&data),
        b"ab\x1bX",
        "a split ESC ESC inserts a literal ESC byte"
    );
}

/// C's #16: an ESC key with no command here is swallowed, not inserted.
#[tokio::test]
async fn an_esc_key_of_no_command_inserts_nothing() {
    let (_rows, _painted, data) = edit_script("", &[b"\x1bQ", b"Z"]).await;
    assert_eq!(saved(&data), b"Z", "an unknown ESC command inserts nothing");
}

/// C's #16: an ESC while a colour question is pending cancels it, and because the cancel was a
/// lone escape the next key is an escaped one — so the digit is swallowed instead of taken.
#[tokio::test]
async fn esc_cancels_a_pending_colour_selection() {
    let (_rows, painted, data) = edit_script("", &[b"\x1bF", b"\x1b", b"5", b"x"]).await;
    assert_eq!(
        saved(&data),
        b"x",
        "ESC cancels the selection, so the digit behind it is no colour argument"
    );
    assert_eq!(
        count(&painted, ASK_FG),
        1,
        "the cancelled selection asked once"
    );
    assert_eq!(
        count(&painted, ASK_BAD),
        0,
        "the digit behind the cancel is not refused as an answer"
    );
    assert!(
        hints_after(&painted, ASK_FG),
        "the standard hints come back after the selection is cancelled"
    );
}

/// C's #16, the same cancel in one round: the escaped key that came with it is swallowed by the
/// cancel, and the keys after it are plain input again.
#[tokio::test]
async fn a_one_round_esc_cancel_swallows_its_own_key() {
    let (_rows, painted, data) = edit_script("", &[b"\x1bF", b"\x1bx", b"y"]).await;
    assert_eq!(
        saved(&data),
        b"y",
        "the key after a one-round cancel is typed, not held as an escaped key"
    );
    assert_eq!(
        count(&painted, ASK_FG),
        1,
        "the one-round cancel asked once"
    );
    assert_eq!(
        count(&painted, ASK_BAD),
        0,
        "the one-round cancel leaves no refusal behind"
    );
    assert!(
        hints_after(&painted, ASK_FG),
        "the standard hints come back after a one-round cancel"
    );
}

/// C's #16: a window change between an ESC command and its answer keeps the question pending
/// and repaints it on the new grid.
#[tokio::test]
async fn a_resize_redraws_a_pending_colour_question() {
    let (mut client, size, _exit, task) = spawn_poked_edit("one").await;
    client.push(b"\x1bB");
    tokio::time::sleep(Duration::from_millis(120)).await;
    wake_resize(&client, &size, SCREEN_ROWS, 100);
    client.push(b"2");
    client.push(&[ctrl(b'W') as u8]);

    let (key, data) = task.await.expect("the resized question ended the edit");
    assert_eq!(
        key,
        ctrl(b'W'),
        "the edit ends on the exit key after a resize"
    );
    assert_eq!(
        saved(&data),
        b"\x1b[42mone",
        "the pending colour survives a resize"
    );
    let painted = client.take_available();
    assert_eq!(
        count(&painted, ASK_BG),
        2,
        "the resize redraws the pending background colour question"
    );
}

/// C's #16: a resize while a refusal is on the status row repaints it, and the key behind it
/// still dismisses it.
#[tokio::test]
async fn a_resize_redraws_a_refusal() {
    let (mut client, size, _exit, task) = spawn_poked_edit("one").await;
    client.push(b"\x1bF");
    tokio::time::sleep(Duration::from_millis(120)).await;
    client.push(b"9");
    tokio::time::sleep(Duration::from_millis(120)).await;
    wake_resize(&client, &size, SCREEN_ROWS, 100);
    client.push(b"A");
    client.push(&[ctrl(b'W') as u8]);

    let (key, data) = task.await.expect("the resized refusal ended the edit");
    assert_eq!(
        key,
        ctrl(b'W'),
        "the edit ends on the exit key after a resized refusal"
    );
    assert_eq!(saved(&data), b"one", "a resized refusal inserts nothing");
    let painted = client.take_available();
    assert_eq!(
        count(&painted, ASK_BAD),
        2,
        "the resize redraws the refusal"
    );
    assert!(
        hints_after(&painted, ASK_BAD),
        "the standard hints come back after the resized refusal is dismissed"
    );
}

/// C's #16: an idle timeout between an ESC command and its answer leaves the editor, with the
/// question asked and nothing inserted. The exit watch answers the waiting read with the same
/// `KEY_TIMEOUT` C's `igetch` returned.
#[tokio::test]
async fn a_timeout_during_a_colour_selection_ends_the_edit() {
    let (mut client, _size, exit, task) = spawn_poked_edit("").await;
    client.push(b"\x1bF");
    tokio::time::sleep(Duration::from_millis(120)).await;
    exit.exit();

    let (key, data) = task.await.expect("the timeout ended the edit");
    assert_eq!(
        key, KEY_TIMEOUT,
        "the editor returns on a timeout during a colour selection"
    );
    assert_eq!(
        saved(&data),
        b"",
        "a timed out colour selection inserts nothing"
    );
    let painted = client.take_available();
    // C's `prompt_fg_count` is 1 because `editor_display` returns on the timeout without
    // drawing again; the port paints the rows the last key left behind first
    // (`src/editor.rs:1398-1403`), so the question reaches the status row once more on the way
    // out. What both sides show when the edit ends is the unanswered question.
    assert!(
        count(&painted, ASK_FG) >= 1,
        "the colour question came before the timeout"
    );
    assert!(
        screen(&painted)
            .last()
            .expect("the status row")
            .contains("前景颜色?"),
        "the editor leaves the unanswered question on the status row"
    );
}

/// C's #16: an escape held for its key, then the idle timeout — the pending escape costs
/// nothing and the timeout still ends the edit.
#[tokio::test]
async fn a_timeout_after_a_lone_esc_ends_the_edit() {
    let (client, _size, exit, task) = spawn_poked_edit("").await;
    client.push(b"\x1b");
    tokio::time::sleep(Duration::from_millis(120)).await;
    exit.exit();

    let (key, data) = task.await.expect("the timeout ended the edit");
    assert_eq!(
        key, KEY_TIMEOUT,
        "the editor returns on a timeout after a lone ESC"
    );
    assert_eq!(saved(&data), b"", "ESC and a timeout insert nothing");
}

/// C's Testing #17 (`editor.c:2384-2429`): a wide client window holds far more literal ESC
/// bytes on one display line than the renderer's buffer can carry once every ESC has become a
/// coloured `*`. C therefore flushes its fixed buffer part-way through the line and asserts the
/// line reaches `prints()` in chunks, not one call per ESC; the port expands into a vector, so
/// one line is one write and that chunking check is satisfied by construction.
#[tokio::test]
async fn a_wide_line_of_escape_bytes_reaches_the_terminal_whole() {
    let (mut client, server) = Pipe::new();
    let size = ScreenSize::new();
    let task = tokio::spawn({
        let size = size.clone();
        async move {
            let mut term = Terminal::with_size(ByteIo::Pipe(server), size);
            let mut session = crate::session::offline_session();
            session.current_action_tm = session::now();
            let mut text = vec![0x1bu8; SCREEN_COLS_MAX];
            text.push(b'\n');
            let mut data = EditorData::load(&text, false, SCREEN_COLS_MAX);
            let _ = tokio::time::timeout(
                Duration::from_secs(5),
                editor_display(&mut term, &mut session, &mut data),
            )
            .await;
            data
        }
    });

    // The wide client is in effect before the first paint, so the line stays one display line
    // and reaches the terminal as one row.
    size.set(SCREEN_ROWS as u32, SCREEN_COLS_MAX as u32);
    size.take();
    client.push(&[ctrl(b'W') as u8]);

    let data = task.await.expect("the wide line ended the edit");
    // The run of escapes is one display row of [`SCREEN_COLS_MAX`] columns; the port's row model
    // then gives its line feed a row of its own and the empty row behind it.
    assert_eq!(
        data.total(),
        3,
        "the wide escape line and the rows behind it"
    );
    assert_eq!(
        data.display_line_length(0),
        SCREEN_COLS_MAX,
        "the whole run of escapes is one display line"
    );
    let painted = client.take_available();
    assert_eq!(
        count(&painted, ESC_DISPLAY_STR),
        SCREEN_COLS_MAX,
        "every ESC of the wide line is drawn as a '*'"
    );
    assert!(
        painted.len() >= SCREEN_COLS_MAX * ESC_DISPLAY_STR.len(),
        "the whole wide line reaches the terminal"
    );
}

/// C's Testing #18 (`tests/test_editor.c`): characters that cost no display column — a zero
/// width space, a BEL — used to grow a data line past the editor's line block, because the split
/// bounded cells only. `str_process.c:222` bounds it in bytes as well now, so such a run loads as
/// several rows and still keeps every byte of it.
#[test]
fn a_line_of_zero_width_characters_loads_and_saves_whole() {
    for (tag, text) in [
        ("zero-width spaces", "\u{200b}".repeat(2000).into_bytes()),
        ("BEL", b"\x07".repeat(6000).to_vec()),
    ] {
        assert_eq!(text.len(), 6000, "{tag}: C's case is 2000 three-byte runs");
        let data = EditorData::load(&text, false, SCREEN_COLS);
        assert!(
            data.total() > 1,
            "{tag}: the byte bound breaks the run into rows"
        );
        let mut tiled = 0usize;
        for row in 0..data.total() {
            let line = data.display_line(row as i64);
            assert_eq!(
                line.len(),
                data.display_line_length(row as i64),
                "{tag}: row {row} is as long as it reports"
            );
            tiled += line.len();
        }
        assert_eq!(tiled, text.len(), "{tag}: the rows tile the input");
        assert_eq!(saved(&data), text, "{tag}: the run round trips");
    }
}

/// `editor_view_place_line` (`editor.c:1673-1685`) clamps the window top at both ends, and the F5
/// re-anchor runs through it (`2031-2035`): a paint row that sits below the cursor's line leaves a
/// top the document does not have, and the old code pushed the cursor down by that much instead of
/// moving the window to line 0.
#[test]
fn a_refresh_never_places_the_window_above_the_first_line() {
    let mut view = View::new(SCREEN_ROWS as i64);
    // The state the help screen leaves: the window was painted from a row well below the top, while
    // the cursor's line is the second one of the document.
    view.paint_line = 3;
    view.paint_row = SCREEN_BEGIN_ROW + 6;
    view.row_pos = SCREEN_BEGIN_ROW + 4;
    let mut row_total = 0;
    let (_client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    term.screen().set(SCREEN_ROWS as u32, SCREEN_COLS as u32);

    view.refresh(&mut term, &mut row_total, 3, &mut EditorCtx::default());

    assert_eq!(
        view.paint_line, 0,
        "the window starts on the first line, not three above it"
    );
    assert_eq!(
        view.row_pos,
        SCREEN_BEGIN_ROW + 1,
        "and the cursor keeps line 1"
    );
}

#[tokio::test]
async fn typing_repaints_only_the_changed_tail_of_the_status_row() {
    let (mut term, mut session, mut client) = editor_pipe();
    keys(&client, b"xy");
    let mut data = doc("one\ntwo\n");
    edit(&mut term, &mut session, &mut data).await;
    let painted = painted(&mut client);
    // `editor.c:1319-1362`: the row is written whole once and afterwards only from the first
    // column that differs, with the colours of the skipped prefix put back. The mode word sits
    // at the head of the row, so meeting it twice would mean a whole row went out twice.
    assert_eq!(
        painted.matches("\x1b[32m插入").count(),
        1,
        "only the counters changed: {painted}"
    );

    // What the client ends up showing is still the whole row.
    let rows = screen(painted.as_bytes());
    let status = rows.last().expect("the status row");
    assert!(
        status.starts_with("[插入] | 退出[Ctrl-X]"),
        "the mode and the hint open the row: {status:?}"
    );
    assert!(status.ends_with("行"), "the counter closes it: {status:?}");
    assert!(
        status.contains("] 第"),
        "the position bracket and the line counter stay adjacent: {status:?}"
    );
}

#[tokio::test]
async fn a_key_that_clears_the_screen_repaints_the_whole_status_row() {
    // C's #22: the cache invalidation is only observable after a key that wiped the row — the
    // next draw must not trust what the client was shown before the clear.
    let (mut term, mut session, mut client) = editor_pipe();
    keys(&client, b"\x1b[F\x1b[H");
    let mut data = doc(&"line\n".repeat(200));
    edit(&mut term, &mut session, &mut data).await;
    let painted = painted(&mut client);
    // One whole row for the first draw, one after each of the two keys that cleared down to it.
    assert_eq!(
        painted.matches("\x1b[32m插入").count(),
        3,
        "the clear down to the status row forced a whole-row write: {painted}"
    );

    let rows = screen(painted.as_bytes());
    let status = rows.last().expect("the status row");
    assert!(
        status.starts_with("[插入]"),
        "column one itself is repainted, not skipped: {status:?}"
    );
    assert!(
        status.contains("| 退出[Ctrl-X]"),
        "the hints are back after the key that cleared the row: {status:?}"
    );
}

// ---- the scroll region (`bbs_editor_scroll_region`) ----

/// [`spawn_edit`] with the same switch, for the tests that hand the keys over in pieces.
async fn spawn_edit_region(
    content: &str,
    region: bool,
) -> (Pipe, tokio::task::JoinHandle<EditorData>) {
    let (client, server) = Pipe::new();
    let content = content.to_string();
    let task = tokio::spawn(async move {
        let mut term = Terminal::new(ByteIo::Pipe(server));
        let mut session = crate::session::offline_session();
        let mut cfg = session.config.as_ref().clone();
        cfg.editor_scroll_region = region;
        session.config = std::sync::Arc::new(cfg);
        session.current_action_tm = session::now();
        let mut data = doc(&content);
        let _ = tokio::time::timeout(
            Duration::from_secs(5),
            editor_display(&mut term, &mut session, &mut data),
        )
        .await;
        // Whatever follows the edit — the next prompt, the pager — flushes through its own read.
        // The region's reset sits behind that, so the harness gives the writer the flush a caller
        // would have.
        let _ = term.flush().await;
        data
    });
    (client, task)
}

/// A burst over the region switch, keeping the bytes as well as the screen they built: the region is
/// judged both by the sequences it issues and by the rows the client ends up looking at.
async fn edit_burst_region(
    content: &str,
    input: &[u8],
    region: bool,
) -> (Vec<u8>, Vec<String>, EditorData) {
    let (mut client, task) = spawn_edit_region(content, region).await;
    let mut keys = input.to_vec();
    keys.push(ctrl(b'W') as u8);
    client.push(&keys);
    let data = task.await.expect("the burst ended the edit");
    let raw = client.take_available();
    let rows = screen(&raw);
    (raw, rows, data)
}

/// The `prints()` that follow each cursor placement on `row`, as the reference harness counts them:
/// the erase and colour sequences between them belong to the paint, not to its text, so one entry is
/// one write of a body.
fn writes_after_move_to(out: &str, row: i64) -> Vec<String> {
    let bytes = out.as_bytes();
    let wanted = row.to_string();
    let mut at = 0;
    let mut bodies = Vec::new();
    while at < bytes.len() {
        let Some(head) = csi_at(bytes, at) else {
            at += 1;
            continue;
        };
        let params = &out[at + 2..head.params];
        if head.letter == b'H' && params.split(';').next() == Some(wanted.as_str()) {
            let mut body = String::new();
            let mut k = head.end;
            while let Some(next) = csi_at(bytes, k) {
                if next.letter != b'K' && next.letter != b'm' {
                    break;
                }
                k = next.end;
            }
            while k < bytes.len() && bytes[k] != 0x1b {
                body.push(bytes[k] as char);
                k += 1;
            }
            bodies.push(body);
            at = k;
            continue;
        }
        at = head.end;
    }
    bodies
}

/// A CSI sequence starting at `at`: where its parameters end and what its final byte is.
struct Csi {
    params: usize,
    end: usize,
    letter: u8,
}

fn csi_at(bytes: &[u8], at: usize) -> Option<Csi> {
    if bytes.get(at) != Some(&0x1b) || bytes.get(at + 1) != Some(&b'[') {
        return None;
    }
    let mut j = at + 2;
    while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
        j += 1;
    }
    let letter = *bytes.get(j)?;
    Some(Csi {
        params: j,
        end: j + 1,
        letter,
    })
}

/// Every Delete Line the run issued, with the row the cursor was placed on just before it: the range
/// `clrregion` asked the terminal to blank.
fn delete_line_runs(out: &str) -> Vec<(i64, i64)> {
    let bytes = out.as_bytes();
    let mut at = 0;
    let mut row = 0i64;
    let mut runs = Vec::new();
    while at < bytes.len() {
        if bytes[at] != 0x1b || at + 1 >= bytes.len() || bytes[at + 1] != b'[' {
            at += 1;
            continue;
        }
        let mut j = at + 2;
        while j < bytes.len() && (bytes[j].is_ascii_digit() || bytes[j] == b';') {
            j += 1;
        }
        let params = &out[at + 2..j];
        if j < bytes.len() && bytes[j] == b'H' {
            row = params
                .split(';')
                .next()
                .and_then(|p| p.parse().ok())
                .unwrap_or(1);
        } else if j < bytes.len() && bytes[j] == b'M' && !params.is_empty() && !params.contains(';')
        {
            runs.push((row, params.parse().unwrap_or(1)));
        }
        at = j + 1;
    }
    runs
}

/// `editor_scroll_region_apply` on the way in, `\033[r` on the way out, and one of each however long
/// the edit runs (`editor.c:2979-2982`, `2515-2521`; the reference's `test_editor.c` #25).
#[tokio::test]
async fn the_scroll_region_is_set_once_and_given_back_once() {
    let paste: String = (0..40).map(|i| format!("line {i}\n")).collect();

    let (raw_off, _, data_off) = edit_burst_region("", paste.as_bytes(), false).await;
    let (raw_on, _, data_on) = edit_burst_region("", paste.as_bytes(), true).await;
    let out_off = String::from_utf8_lossy(&raw_off).into_owned();
    let out_on = String::from_utf8_lossy(&raw_on).into_owned();
    let set = format!("\x1b[1;{}r", SCREEN_ROWS - 1);

    assert_eq!(
        out_off.matches(&set).count(),
        0,
        "the plain run sets no scroll region"
    );
    assert_eq!(
        out_off.matches("\x1b[r").count(),
        0,
        "and has nothing to give back"
    );
    assert_eq!(
        out_on.matches(&set).count(),
        1,
        "the region is set exactly once: {out_on}"
    );
    assert_eq!(
        out_on.matches("\x1b[r").count(),
        1,
        "and reset exactly once on the way out"
    );
    assert_eq!(
        saved(&data_on),
        saved(&data_off),
        "the region changes the painting, not the document"
    );
}

/// The same paste, judged by what it costs the status row: the reference's #27 counts the paints, this
/// counts the moves to the status row, which is what makes one.
#[tokio::test]
async fn a_paste_under_the_region_paints_the_status_row_once_per_burst() {
    let paste: String = (0..40).map(|i| format!("line {i}\n")).collect();
    let status_move = format!("\x1b[{};", SCREEN_ROWS);

    let (raw_off, rows_off, _) = edit_burst_region("", paste.as_bytes(), false).await;
    let (raw_on, rows_on, _) = edit_burst_region("", paste.as_bytes(), true).await;
    let out_off = String::from_utf8_lossy(&raw_off).into_owned();
    let out_on = String::from_utf8_lossy(&raw_on).into_owned();

    assert!(
        out_off.matches(&status_move).count() > 20,
        "the plain run repaints the row for every line the paste crosses: {}",
        out_off.matches(&status_move).count()
    );
    assert!(
        out_on.matches(&status_move).count() <= 5,
        "the region keeps the hint alive across the paste: {}",
        out_on.matches(&status_move).count()
    );
    assert_eq!(
        rows_on.last(),
        rows_off.last(),
        "and the row still ends up saying the same thing"
    );
}

/// The tail clear of a bulk pass must stay inside the region, and there must be exactly one of them
/// for the burst: the reference's #27 pins `clrregion_count == 0` with the switch off, and its #28
/// that a keystroke does not become a page clear.
#[tokio::test]
async fn one_bulk_pass_clears_one_tail_and_never_the_status_row() {
    // Short enough that the re-anchored pass stops above the region's bottom row: only then does the
    // tail of the region need blanking (`f1beeb6`). A burst that fills the region gives an empty range
    // and says nothing at all.
    let content = "one\ntwo\nthree\n";
    let paste = "tail\nbody\n";
    let bottom = (SCREEN_ROWS - 1) as i64;

    let (raw_off, rows_off, _) = edit_burst_region(content, paste.as_bytes(), false).await;
    let (raw_on, rows_on, _) = edit_burst_region(content, paste.as_bytes(), true).await;
    let out_off = String::from_utf8_lossy(&raw_off).into_owned();
    let out_on = String::from_utf8_lossy(&raw_on).into_owned();

    assert_eq!(
        delete_line_runs(&out_off).len(),
        0,
        "without the switch no row is cleared as a block"
    );
    let runs = delete_line_runs(&out_on);
    assert_eq!(runs.len(), 1, "one burst, one tail clear: {runs:?}");
    assert!(
        runs.iter()
            .all(|(begin, lines)| *begin + *lines - 1 == bottom),
        "the clear runs to the region's bottom row and no further: {runs:?}"
    );
    assert!(
        out_on.len() < out_off.len(),
        "the region spent {} bytes where the plain pass spent {}",
        out_on.len(),
        out_off.len()
    );
    assert_eq!(
        rows_on[..SCREEN_ROWS - 1],
        rows_off[..SCREEN_ROWS - 1],
        "the same paste ends on the same text either way"
    );
}

/// The reference's #26 (`test_region_bottom_no_scroll`, `editor.c:2891-2926`): a row paint that
/// lands on the region's bottom row must not leave its line feed behind, or the terminal scrolls
/// the whole text area for a row the editor is about to overwrite anyway.
#[tokio::test]
async fn a_row_paint_at_the_region_bottom_leaves_no_line_feed() {
    // A document whose last text row of the region carries its own line feed.
    let content: String = (0..60).map(|i| format!("line {i}\n")).collect();
    let bottom = (SCREEN_ROWS - 1) as i64;

    let (raw_on, _, _) = edit_burst_region(&content, b"x", true).await;
    let out_on = String::from_utf8_lossy(&raw_on).into_owned();

    let bodies = writes_after_move_to(&out_on, bottom);
    let offenders: Vec<&str> = bodies
        .iter()
        .filter(|body| body.len() >= 2 && body.ends_with('\n'))
        .map(String::as_str)
        .collect();
    assert!(
        offenders.is_empty(),
        "a body written at the region bottom ended in a line feed and scrolled the text: {offenders:?}"
    );

    // The plain path has no such rule: its paint at that row still ends in the feed.
    let (raw_off, _, _) = edit_burst_region(&content, b"x", false).await;
    let out_off = String::from_utf8_lossy(&raw_off).into_owned();
    assert!(
        writes_after_move_to(&out_off, bottom)
            .iter()
            .any(|body| body.ends_with('\n')),
        "without a region the bottom row is painted with its line feed as always"
    );
}

// ---- what the document cap reports (`2f1a58b`) ----

/// How many captured lines carry `needle`.
fn lines_with(hay: &str, needle: &str) -> usize {
    hay.lines().filter(|line| line.contains(needle)).count()
}

/// The second wall's line for the row it cut (`editor.c:707-710`).
fn trunc_needle(row: i64) -> String {
    let cap = MAX_EDITOR_DATA_LINES;
    let tail = format!("drops 1 of 2 split lines at display_line({row})");
    format!("Insert truncated at limit, display_line_total({cap}) of {cap} {tail}")
}

/// The over-length clamp's line, naming the columns it kept and the bytes it dropped
/// (`editor.c:845-850`).
fn clamp_needle(kept_cols: i64, dropped_bytes: i64) -> String {
    format!(
        "Last line clamped at limit, display_line_total({}) of {MAX_EDITOR_DATA_LINES} cut display_line({}) to {kept_cols} columns, {dropped_bytes} bytes dropped (bound {} columns)",
        MAX_EDITOR_DATA_LINES,
        MAX_EDITOR_DATA_LINES - 1,
        SCREEN_COLS - 1
    )
}

/// C's `event_at_cap` (`tests/test_editor.c:4742`): a document of empty lines whose last row carries
/// `last_width` characters, one keystroke typed on that row at `offset`, and the error log the breach
/// spoke with the saved document beside it.
///
/// Each call builds its own document, as C does. The port's clocks live on the document rather than in
/// a process-wide `static time_t`, so a fresh one always speaks — which is what lets one captured run
/// show all of the reports without waiting out a second between them.
fn type_at_cap(offset: i64, last_width: usize, key: &[u8]) -> (String, Vec<u8>) {
    let text = format!(
        "{}{}",
        "\n".repeat(MAX_EDITOR_DATA_LINES - 1),
        "x".repeat(last_width)
    );
    let mut out = Vec::new();
    let (_common, error) = crate::log::captured(|| {
        let mut data = doc(&text);
        assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
        let (mut line, mut off) = (MAX_EDITOR_DATA_LINES as i64 - 1, offset);
        let mut last_updated = 0i64;
        let _ = data.insert(&mut line, &mut off, key, &mut last_updated);
        out = data.save(4 * MAX_EDITOR_DATA_LINES).unwrap();
    });
    (error, out)
}

/// The bytes the last data line kept, the reference's `dl_len(p_ed, MAX - 1)`.
fn tail_len(saved: &[u8]) -> usize {
    saved.len() - (MAX_EDITOR_DATA_LINES - 1)
}

/// Both walls of the cap say what they threw away, in the reference's own words (`editor.c:696-710`,
/// `767-786`; its `test_editor.c` #29 and #30).
#[test]
fn each_wall_of_the_document_cap_names_the_row_and_the_loss() {
    // The second wall: 81 characters across an 80 column screen are two split lines and the second
    // has nowhere to go. The clamp then takes the last column too, so one keystroke reports twice.
    let (error, out) = type_at_cap(SCREEN_COLS as i64, SCREEN_COLS, b"y");
    assert_eq!(
        lines_with(&error, &trunc_needle(MAX_EDITOR_DATA_LINES as i64 - 1)),
        1,
        "{error}"
    );
    assert_eq!(lines_with(&error, &clamp_needle(79, 1)), 1, "{error}");
    assert_eq!(
        tail_len(&out),
        SCREEN_COLS - 1,
        "the keystroke costs the document its last column"
    );

    // A keystroke at the screen edge with a row that still fits the screen loses a byte to the clamp
    // and never asks the second wall for anything.
    let (error, out) = type_at_cap(SCREEN_COLS as i64 - 1, SCREEN_COLS - 1, b"z");
    assert_eq!(lines_with(&error, &clamp_needle(79, 1)), 1, "{error}");
    assert_eq!(
        error.matches("Insert truncated at limit").count(),
        0,
        "a keystroke whose line still fits the screen leaves the second wall out: {error}"
    );
    assert_eq!(tail_len(&out), SCREEN_COLS - 1);

    // Nothing lost is nothing worth a line.
    let (error, out) = type_at_cap(0, SCREEN_COLS / 2, b"w");
    assert!(
        error.is_empty(),
        "an insert away from the edge is silent: {error}"
    );
    assert_eq!(tail_len(&out), SCREEN_COLS / 2 + 1, "and kept");

    // The live shape, where the two column numbers differ: a double width character cannot start at
    // the bound, so the row stops one column short of it and the whole character is the loss.
    let (error, out) = type_at_cap(SCREEN_COLS as i64 - 2, SCREEN_COLS - 2, "车".as_bytes());
    assert_eq!(lines_with(&error, &clamp_needle(78, 3)), 1, "{error}");
    assert_eq!(
        tail_len(&out),
        SCREEN_COLS - 2,
        "the wide character is the part that does not fit"
    );
}

/// The three cap events keep three clocks, so whichever spoke first cannot swallow the others
/// (`editor.c:559-561`): one refusal plus one truncation plus one clamp in the same breath.
#[test]
fn the_cap_reports_do_not_share_a_clock() {
    let text = format!(
        "{}{}",
        "\n".repeat(MAX_EDITOR_DATA_LINES - 1),
        "x".repeat(SCREEN_COLS)
    );
    let (_common, error) = crate::log::captured(|| {
        let mut data = doc(&text);
        let mut last_updated = 0i64;

        // A carriage return always asks for a new data line, so the full document refuses it.
        let (mut line, mut off) = (MAX_EDITOR_DATA_LINES as i64 - 1, 0i64);
        assert_eq!(
            data.insert(&mut line, &mut off, b"\r", &mut last_updated),
            Err(OverLines)
        );

        // The same document then meets the second wall, which answers with a success.
        let (mut line, mut off) = (MAX_EDITOR_DATA_LINES as i64 - 1, SCREEN_COLS as i64);
        data.insert(&mut line, &mut off, b"y", &mut last_updated)
            .unwrap();
    });

    assert_eq!(
        lines_with(
            &error,
            &format!(
                "Split line error, display_line_total({}) reach limit({MAX_EDITOR_DATA_LINES})",
                MAX_EDITOR_DATA_LINES
            )
        ),
        1,
        "{error}"
    );
    assert_eq!(
        lines_with(&error, &trunc_needle(MAX_EDITOR_DATA_LINES as i64 - 1)),
        1,
        "{error}"
    );
    assert_eq!(lines_with(&error, &clamp_needle(79, 1)), 1, "{error}");
}

/// One line a second rather than one per keystroke, because every byte of a paste meets the same wall
/// (`editor.c:559-561`, `775-780`). The reference builds a fresh model per keystroke and waits for the
/// next second; the port's clock is per document, so a burst on one document is the same test.
#[test]
fn a_burst_at_the_cap_reports_each_wall_once() {
    let text = format!(
        "{}{}",
        "\n".repeat(MAX_EDITOR_DATA_LINES - 1),
        "x".repeat(SCREEN_COLS - 1)
    );
    let mut hits = 0;
    let (_common, error) = crate::log::captured(|| {
        let mut data = doc(&text);
        let mut last_updated = 0i64;
        for _ in 0..12 {
            let (mut line, mut off) = (MAX_EDITOR_DATA_LINES as i64 - 1, SCREEN_COLS as i64 - 1);
            // Two bytes over a row one column short of the screen: the row needs a display line the
            // full document does not have, and the clamp takes a byte off it as well.
            if data
                .insert(&mut line, &mut off, b"yz", &mut last_updated)
                .is_ok()
            {
                hits += 1;
            }
        }
        assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    });

    assert_eq!(hits, 12, "every keystroke of the burst met the wall");
    assert_eq!(
        error.matches("Insert truncated at limit").count(),
        1,
        "the truncation clock holds the burst to one line: {error}"
    );
    assert_eq!(
        error.matches("Last line clamped at limit").count(),
        1,
        "and so does the clamp clock: {error}"
    );
}

/// C's `load_cap_document` (`tests/test_editor.c:4812`): `MAX - 1` terminated lines, the one at
/// `row_line` carrying `row_text`. The unterminated tail line the loader adds puts the document exactly
/// on the cap, so a wall reached at `row_line` is reached a hundred rows above the last line.
fn cap_doc(row_line: usize, row_text: &str) -> String {
    let mut text = String::with_capacity(MAX_EDITOR_DATA_LINES + row_text.len());
    for i in 0..MAX_EDITOR_DATA_LINES - 1 {
        if i == row_line {
            text.push_str(row_text);
        }
        text.push('\n');
    }
    text
}

/// The cap belongs to the document, not to its last line (the reference's #31): the second wall cuts an
/// upper row and says so with that row's number, the clamp stays out of it, and a row with a column to
/// spare reaches neither.
#[test]
fn the_document_cap_is_reached_from_an_upper_row_too() {
    const ROW: usize = 100;
    let wide = "x".repeat(SCREEN_COLS);
    let full = "x".repeat(SCREEN_COLS - 1);
    let short = "x".repeat(SCREEN_COLS - 2);

    // A row of `SCREEN_COLS` characters spends its whole display line on text and hands its break to
    // the line below, so the keystroke has somewhere to go: nothing grows, nothing is lost.
    let text = cap_doc(ROW, &wide);
    let (mut line, mut off) = (ROW as i64, SCREEN_COLS as i64);
    let (_common, error) = crate::log::captured(|| {
        let mut data = doc(&text);
        let mut last_updated = 0i64;
        data.insert(&mut line, &mut off, b"y", &mut last_updated)
            .unwrap();
        assert_eq!(
            data.display_line(ROW as i64),
            b"xxxxxxxx".repeat(10),
            "the row keeps 80 columns"
        );
        assert_eq!(
            saved_row(&data, ROW as i64 + 1),
            b"y\n",
            "the break line takes the character"
        );
    });
    assert!(
        error.is_empty(),
        "an edit landing on an existing display line is not the second wall: {error}"
    );
    assert_eq!(
        (line, off),
        (ROW as i64 + 1, 1),
        "the cursor follows the character down"
    );

    // One character short of that, the row carries its break inside its own display line, so the typed
    // character needs a line the full document does not have. The report names the row it cut.
    let text = cap_doc(ROW, &full);
    let (mut line, mut off) = (ROW as i64, SCREEN_COLS as i64 - 1);
    let mut after = Vec::new();
    let (_common, error) = crate::log::captured(|| {
        let mut data = doc(&text);
        let before = data.save(4 * MAX_EDITOR_DATA_LINES).unwrap();
        let mut last_updated = 0i64;
        data.insert(&mut line, &mut off, b"y", &mut last_updated)
            .unwrap();
        after = data.save(4 * MAX_EDITOR_DATA_LINES).unwrap();
        assert_eq!(
            after, before,
            "the drop leaves the document byte for byte what the load produced"
        );
        assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    });
    assert_eq!(lines_with(&error, &trunc_needle(ROW as i64)), 1, "{error}");
    assert_eq!(
        error.matches("Last line clamped at limit").count(),
        0,
        "the clamp stays out of a cut that is not the last line's: {error}"
    );
    assert_eq!(
        (line, off),
        (ROW as i64, SCREEN_COLS as i64 - 1),
        "the cursor of the cut row cannot follow the drop"
    );

    // The same keystroke with a column to spare reaches neither wall.
    let text = cap_doc(ROW, &short);
    let (mut line, mut off) = (ROW as i64, SCREEN_COLS as i64 - 2);
    let (_common, error) = crate::log::captured(|| {
        let mut data = doc(&text);
        let mut last_updated = 0i64;
        data.insert(&mut line, &mut off, b"y", &mut last_updated)
            .unwrap();
        assert_eq!(
            saved_row(&data, ROW as i64).len(),
            SCREEN_COLS,
            "the row grows into the free column"
        );
        let row = saved_row(&data, ROW as i64);
        assert_eq!(
            row[SCREEN_COLS - 2],
            b'y',
            "the character sits in the column it was typed at, break behind it"
        );
    });
    assert!(
        error.is_empty(),
        "a row with room for the character is no wall at all: {error}"
    );
    assert_eq!((line, off), (ROW as i64, SCREEN_COLS as i64 - 1));
}

/// The bytes of one display row, without the reference's `dl_len`/`dl_count` pair.
fn saved_row(data: &EditorData, index: i64) -> Vec<u8> {
    data.display_line(index).to_vec()
}

// ---- the preview (`ESC P`, C's test #34) ----

/// C's #34 fixture: thirty lines, the eleventh carrying an LML colour tag, so the rendered
/// text is not the source.
fn preview_text() -> String {
    (1..=30)
        .map(|i| {
            if i == 11 {
                "[color red]red line[/color]\n".to_string()
            } else {
                format!("line {i:02}\n")
            }
        })
        .collect()
}

fn preview_view(paint_line: i64) -> View {
    let mut view = View::new(SCREEN_ROWS as i64);
    view.paint_line = paint_line;
    view
}

#[test]
fn the_preview_renders_the_document_the_way_the_reader_will() {
    let text = preview_text();
    let data = doc(&text);

    // The window still at the top with the caret ten rows down: the pager starts at the top.
    let (src, lml_src, top) =
        preview_source(&data, &preview_view(0), SCREEN_COLS, Backend::Leafok).unwrap();
    assert_eq!(src, text.as_bytes(), "the whole document is previewed");
    assert_eq!(top, 0, "the first line renders to nothing before it");

    let render = lml::render(
        &lml_src,
        lml::ARTICLE_CONTENT_MAX_LEN,
        SCREEN_COLS as i64,
        false,
        text::WIDTH_MODE_WIDEST,
    );
    assert!(
        render
            .windows(b"\x1b[1;31m".len())
            .any(|w| w == b"\x1b[1;31m"),
        "the LML colour tag is rendered to ANSI"
    );
    assert!(
        !render.windows(11).any(|w| w == b"[color red]"),
        "the tag itself does not reach the pager"
    );

    let (wrapped, page) = preview_first_page(&render, top, SCREEN_COLS);
    assert_eq!(
        wrapped.count(),
        31,
        "the rendered text keeps 30 lines and the empty tail"
    );
    assert_eq!(
        page, 0,
        "the pager starts at the top of the editor's window"
    );
    assert_eq!(
        wrapped.line(&render, page as usize),
        b"line 01\n",
        "the first page begins with the first line"
    );
    assert_eq!(
        saved(&data),
        text.as_bytes(),
        "the preview keeps the document"
    );
}

#[test]
fn a_scrolled_window_previews_from_its_first_line() {
    let text = preview_text();
    let data = doc(&text);
    // Page down clamps the window to its last page (`paint_line = 31 - 23 = 8`), so the editor's
    // first text row holds display line 7 and the pager opens on row 8, "line 09".
    let (_, lml_src, top) =
        preview_source(&data, &preview_view(8), SCREEN_COLS, Backend::Leafok).unwrap();
    let render = lml::render(
        &lml_src,
        lml::ARTICLE_CONTENT_MAX_LEN,
        SCREEN_COLS as i64,
        false,
        text::WIDTH_MODE_WIDEST,
    );
    let (wrapped, page) = preview_first_page(&render, top, SCREEN_COLS);
    assert_eq!(
        page, 8,
        "a scrolled window starts the pager at its first line"
    );
    assert_eq!(
        wrapped.line(&render, page as usize),
        b"line 09\n",
        "the first page is the window's first line"
    );
}

#[test]
fn ansi_sequences_take_no_columns_in_the_preview_layout() {
    // 8 bytes of sequence plus 78 columns of text is one line here, while the editor's own
    // layout (which counts the sequence) would already have wrapped it.
    let mut text = b"\x1b[1;31m".to_vec();
    text.extend(std::iter::repeat_n(b'x', 78));
    text.push(b'\n');
    let data = EditorData::load(&text, false, SCREEN_COLS);
    let (_, lml_src, top) =
        preview_source(&data, &preview_view(0), SCREEN_COLS, Backend::Leafok).unwrap();
    let render = lml::render(
        &lml_src,
        lml::ARTICLE_CONTENT_MAX_LEN,
        SCREEN_COLS as i64,
        false,
        text::WIDTH_MODE_WIDEST,
    );
    let (wrapped, page) = preview_first_page(&render, top, SCREEN_COLS);
    assert_eq!(wrapped.count(), 2, "one line and the empty tail");
    assert_eq!(page, 0);
    assert!(
        wrapped.line(&render, 0).starts_with(b"\x1b[1;31m"),
        "the sequence reaches the pager as is"
    );
}

/// Drive `ESC P` through the real editor and pager: the escape leaves the editor, the pager
/// exits on `ESC`, and the editor then takes the exit key.
async fn preview_run(content: &str, region: bool) -> (Vec<u8>, EditorData) {
    let (mut client, task) = spawn_edit_region(content, region).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1bP");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1b");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(&[ctrl(b'W') as u8]);
    let data = task.await.expect("the preview ended the edit");
    (client.take_available(), data)
}

#[tokio::test]
async fn esc_p_previews_and_returns_to_the_editor() {
    let text = preview_text();
    let (wire, data) = preview_run(&text, false).await;
    assert!(
        wire.windows(7).any(|w| w == b"\x1b[1;31m"),
        "the pager paints the rendered colour"
    );
    assert_eq!(
        saved(&data),
        text.as_bytes(),
        "the preview does not change the document"
    );
}

#[tokio::test]
async fn a_preview_with_the_region_on_gives_it_back() {
    let text = preview_text();
    let (wire, _) = preview_run(&text, true).await;
    // Set at entry, reset before the pager, set again behind it, reset on the exit: both
    // sequences appear twice.
    let set = b"\x1b[1;23r";
    let reset = b"\x1b[r";
    assert_eq!(
        wire.windows(set.len()).filter(|w| *w == set).count(),
        2,
        "the editor re-applies the region after the pager"
    );
    assert_eq!(
        wire.windows(reset.len()).filter(|w| *w == reset).count(),
        2,
        "the pager opens with the region reset, and the exit resets it"
    );
}

#[tokio::test]
async fn a_split_esc_p_previews_too() {
    let text = preview_text();
    let (mut client, task) = spawn_edit_region(&text, false).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1b");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"P");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1b");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(&[ctrl(b'W') as u8]);
    let _ = task.await.expect("the split ESC P ended the edit");
    let wire = client.take_available();
    assert!(
        wire.windows(7).any(|w| w == b"\x1b[1;31m"),
        "the escaped key arriving in a later read previews too"
    );
}

#[tokio::test]
async fn typing_continues_after_the_preview() {
    let (client, task) = spawn_edit_region("", false).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1bP");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1b");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"X");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(&[ctrl(b'W') as u8]);
    let data = task.await.expect("the edit ended");
    assert_eq!(
        saved(&data),
        b"X",
        "an empty document previews, and typing goes on behind it"
    );
}

/// The help screen is a pager too (`360488d`): with the scrolling region on, its last line feed
/// on the page's bottom margin would scroll the first row away, so the region is reset while it
/// runs and re-applied afterwards.
#[tokio::test]
async fn the_help_pager_runs_outside_the_region() {
    let (mut client, task) = spawn_edit_region("hello\n", true).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    // The help file is not under the offline session's root, so the read fails and the pager
    // never runs — C's stub in #34 is the same shape, and it is the reset around the call that
    // is under test here.
    client.push(b"\x1bOP"); // F1: the help screen
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(&[ctrl(b'W') as u8]);
    let _ = task.await.expect("the edit ended");
    let wire = client.take_available();
    let set = b"\x1b[1;23r";
    let reset = b"\x1b[r";
    assert_eq!(
        wire.windows(set.len()).filter(|w| *w == set).count(),
        2,
        "the editor re-applies the region after the help screen"
    );
    assert_eq!(
        wire.windows(reset.len()).filter(|w| *w == reset).count(),
        2,
        "the help pager opens with the region reset, and the exit resets it"
    );
}

// ---- block editing (`ESC h/t/k/c/v`, C's test #35) ----

/// The editor with a byte pipe and a named account, for the recovery tests: a draft belongs to
/// the logged-in user under the session's root.
fn editor_pipe_for(root: &std::path::Path, username: &str) -> (Terminal, Session, Pipe) {
    let (client, server) = Pipe::new();
    let mut session = crate::session::offline_session();
    session.root = root.to_path_buf();
    session.username = username.to_string();
    session.current_action_tm = session::now();
    (Terminal::new(ByteIo::Pipe(server)), session, client)
}

#[tokio::test]
async fn a_marked_block_is_drawn_in_reverse_video() {
    let (mut term, mut session, mut client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc");
    keys(&client, b"\x1bh\x1b[B\x1bt");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    let wire = client.take_available();
    assert!(
        wire.windows(4).any(|w| w == b"\x1b[7m"),
        "the marked rows are drawn in reverse video"
    );
    assert!(
        wire.windows(5).any(|w| w == b"\x1b[27m"),
        "reverse video is switched off again"
    );
}

#[tokio::test]
async fn a_marked_block_is_deleted_with_esc_d() {
    let (mut term, mut session, mut client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc\n");
    // Mark from the first character through the second row, with the caret on its last
    // character, then delete the block.
    keys(&client, b"\x1bh\x1b[B\x1b[B\x1bt\x1b[A\x1bd");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"ccc\n");
    let wire = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(wire.contains("块已删除"), "{wire}");
}

#[tokio::test]
async fn a_block_delete_can_remove_characters_inside_one_line() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("abcdef\n");
    keys(&client, b"\x1b[C\x1bh\x1b[C\x1b[C\x1b[C\x1bt\x1bd");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"aef\n");
}

#[tokio::test]
async fn a_block_delete_outside_the_marks_is_refused() {
    let (mut term, mut session, mut client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc\n");
    keys(&client, b"\x1bh\x1b[B\x1bt\x1b[B\x1bd");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"aaa\nbbb\nccc\n");
    let wire = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(wire.contains("光标不在块内"), "{wire}");
}

#[tokio::test]
async fn a_copied_block_is_typed_back_at_the_caret() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc\n");
    keys(&client, b"\x1bh\x1b[B\x1bt\x1bc\x1b[F\x1bv");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"aaa\nbbb\nccc\naaa\n");
}

#[tokio::test]
async fn the_tail_is_the_character_before_the_caret() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc\n");
    keys(&client, b"\x1bh\x1b[B\x1b[C\x1bt\x1bc\x1b[F\x1bv");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"aaa\nbbb\nccc\naaa\nb",
        "the range ends at the character before the caret"
    );
}

#[tokio::test]
async fn the_head_is_the_caret_and_does_not_swallow_a_sequence() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("ab\x1b[31mcd");
    // Seven columns right: a b ESC [ 3 1 m c
    keys(
        &client,
        b"\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x1b[C\x1bh\x1b[F\x1bt\x1bc\x1b[F\x1bv",
    );
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"ab\x1b[31mcdcd",
        "the block head is the caret and does not pull in the sequence in front of it"
    );
}

#[tokio::test]
async fn the_clipboard_survives_from_one_editor_call_to_the_next() {
    let (mut term, mut session, client) = editor_pipe();

    let mut first = doc("one\ntwo\n");
    keys(&client, b"\x1bh\x1b[B\x1bt\x1bc");
    assert_eq!(edit(&mut term, &mut session, &mut first).await, ctrl(b'W'));

    let mut second = doc("THREE\n");
    keys(&client, b"\x1b[F\x1bv");
    assert_eq!(edit(&mut term, &mut session, &mut second).await, ctrl(b'W'));
    assert_eq!(
        saved(&second),
        b"THREE\none\n",
        "the clipboard crosses editor calls the way C's process-wide one does"
    );
}

#[tokio::test]
async fn a_refused_paste_at_the_cap_says_so_and_adds_nothing() {
    let text = format!(
        "{}{}",
        "\n".repeat(MAX_EDITOR_DATA_LINES - 1),
        "x".repeat(SCREEN_COLS)
    );
    let (mut term, mut session, mut client) = editor_pipe();
    let mut data = doc(&text);
    let last_len = data.display_line_length(MAX_EDITOR_DATA_LINES as i64 - 1);
    keys(&client, b"\x1b[F\x1bh\x1b[D\x1bt\x1bc\x1b[F\x1bv");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        data.total(),
        MAX_EDITOR_DATA_LINES,
        "the refused paste adds no line"
    );
    assert_eq!(
        data.display_line_length(MAX_EDITOR_DATA_LINES as i64 - 1),
        last_len,
        "the refused paste leaves the last line alone"
    );
    let rows = screen(&client.take_available());
    assert!(
        rows.last().is_some_and(|row| row.contains("空间不足")),
        "the refusal is reported on the status row: {:?}",
        rows.last()
    );
}

// ---- the recovery draft (`22e8fd6`, `6980d0c`) ----

fn recovery_root(name: &str) -> std::path::PathBuf {
    let root = std::env::temp_dir().join(format!("lbbs_editor_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("var/edit_temp")).unwrap();
    root
}

fn draft_path(root: &std::path::Path, user: &str) -> std::path::PathBuf {
    root.join("var/edit_temp").join(user)
}

#[tokio::test]
async fn an_abnormal_end_writes_the_draft_the_logged_in_user_can_load() {
    let root = recovery_root("draft");
    let user = "tst_recov";

    // The input simply stops: an abnormal end promotes the buffer into the draft file.
    let (mut term, mut session, client) = editor_pipe_for(&root, user);
    let mut data = doc("hello\nworld\n");
    client.push(b"X");
    drop(client); // the input simply stops: the pipe closing is C's end of input
    assert_eq!(
        edit(&mut term, &mut session, &mut data).await,
        KEY_NULL,
        "the editor returns when the input ends"
    );
    assert_eq!(
        std::fs::read(draft_path(&root, user)).unwrap(),
        b"Xhello\nworld\n",
        "the draft holds the text the abnormal end left"
    );
    assert!(
        !draft_path(&root, user).with_extension("tmp").exists()
            && !root
                .join("var/edit_temp")
                .join(format!("{user}.tmp"))
                .exists(),
        "no temporary copy is left behind"
    );

    // The offer belongs to the editor: an invalid key is ignored, the L behind it loads the
    // draft, and taking it removes the file.
    let (mut term, mut session, client) = editor_pipe_for(&root, user);
    let mut data = doc("");
    keys(&client, b"xl");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"Xhello\nworld\n",
        "an invalid key is ignored and L loads the draft"
    );
    assert!(
        !draft_path(&root, user).exists(),
        "L removes the draft it took"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn n_cr_and_d_answer_the_draft_question() {
    let root = recovery_root("answers");
    let user = "tst_recov";
    std::fs::write(draft_path(&root, user), b"second\n").unwrap();

    // N and the default CR keep the draft; D removes it.
    let (mut term, mut session, client) = editor_pipe_for(&root, user);
    let mut data = doc("");
    keys(&client, b"n");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"", "N leaves the editor empty");
    assert!(draft_path(&root, user).exists(), "N keeps the draft");

    let (mut term, mut session, client) = editor_pipe_for(&root, user);
    let mut data = doc("");
    keys(&client, b"\r");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"", "CR leaves the editor empty");
    assert!(draft_path(&root, user).exists(), "CR keeps the draft");

    let (mut term, mut session, client) = editor_pipe_for(&root, user);
    let mut data = doc("");
    keys(&client, b"d");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert!(!draft_path(&root, user).exists(), "D removes the draft");
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn an_unchanged_document_writes_no_draft() {
    let root = recovery_root("unchanged");
    let user = "tst_recov";
    let (mut term, mut session, client) = editor_pipe_for(&root, user);
    let mut data = doc("hello\nworld\n");
    // No keystroke touches the document; the input simply stops.
    drop(client);
    assert_eq!(edit(&mut term, &mut session, &mut data).await, KEY_NULL);
    assert!(
        !draft_path(&root, user).exists(),
        "an abnormal end that changed nothing leaves no draft"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn ctrl_a_in_the_preview_opens_the_link_page() {
    let (mut client, task) = spawn_edit_region("[article 1]x\n", false).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1bP");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(&[ctrl(b'A') as u8]);
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b" ");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(b"\x1b");
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(&[ctrl(b'W') as u8]);

    let data = task.await.expect("the preview returned to the editor");
    let wire = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(wire.contains("没有附件或文章跳转"), "{wire}");
    assert_eq!(saved(&data), b"[article 1]x\n");
}

// ---- v1.14.5 editor fixes ----

/// Two different UTF-8 characters can share a leading byte; switching `[插入]` to `[替换]`
/// must not begin a partial status-row redraw inside the shared lead byte.
#[tokio::test]
async fn switching_the_mode_repaints_the_status_row_from_a_character_boundary() {
    let (mut term, mut session, mut client) = editor_pipe();
    keys(&client, b"\x1b[2~");
    let mut data = doc("abcd");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    let wire = client.take_available();
    let rows = screen(&wire);
    let status = rows.last().expect("the status row");
    assert!(
        status.starts_with("[替换]"),
        "the overwrite mode field is redrawn as whole characters: {status:?}"
    );
}

#[tokio::test]
async fn a_later_block_command_clears_the_previous_refusal() {
    let (mut term, mut session, mut client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc\n");
    // Mark the first two rows, try to delete from outside, then copy successfully.
    keys(&client, b"\x1bh\x1b[B\x1bt\x1b[B\x1bd\x1bc");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    let wire = client.take_available();
    let rows = screen(&wire);
    let status = rows.last().expect("the status row");
    assert!(
        !status.contains("光标不在块内"),
        "a successful block command clears the previous refusal: {status:?}"
    );
    assert!(
        status.contains("Ctrl-X"),
        "the status bar returns to the normal hint: {status:?}"
    );
}

#[tokio::test]
async fn a_pasted_multi_byte_block_reads_its_continuation_bytes_from_the_paste_queue() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("卡车ab\n测试cd\n");
    keys(&client, b"\x1bh\x1b[B\x1bt\x1bc\x1bd\x1bv");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        "卡车ab\n测试cd\n".as_bytes(),
        "the multi-byte block is pasted back unchanged"
    );
}

#[tokio::test]
async fn copying_an_empty_block_clears_the_clipboard() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("abc");
    // Copy 'a', then make a zero-length selection at the caret and copy it; the paste does nothing.
    keys(&client, b"\x1bh\x1b[C\x1bt\x1bc\x1bh\x1bt\x1bc\x1bv");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"abc",
        "copying an empty block clears the previous clipboard"
    );
}

#[tokio::test]
async fn queued_insertions_before_a_block_move_the_marks_by_their_total_length() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc\n");
    keys(&client, b"\x1b[B\x1bh\x1b[B\x1bt\x1b[HXYZ\x1bc\x1b[F\x1bv");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"XYZaaa\nbbb\nccc\nbbb\n",
        "the queued insertions before the block move the marks by their total length"
    );
}

#[tokio::test]
async fn pasting_inside_a_marked_block_grows_the_selection() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("abcdef");
    keys(
        &client,
        b"\x1b[C\x1bh\x1b[C\x1b[C\x1b[C\x1bt\x1bc\x1b[D\x1bv\x1bd",
    );
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"aef",
        "pasting inside a block grows the selection to include the pasted text"
    );
}

#[tokio::test]
async fn a_line_feed_in_a_pasted_block_counts_as_one_byte() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("aaa\nbbb\nccc\n");
    keys(
        &client,
        b"\x1b[B\x1bh\x1b[B\x1bt\x1bc\x1b[A\x1b[C\x1bv\x1bd",
    );
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"aaa\nccc\n",
        "pasting lines inside a block grows the selection by the pasted bytes"
    );
}

#[tokio::test]
async fn a_pending_insertion_is_flushed_before_a_delete() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("abcdef");
    keys(
        &client,
        b"\x1b[C\x1b[C\x1bh\x1b[C\x1b[C\x1bt\x1b[DX\x08\x1bd",
    );
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(
        saved(&data),
        b"abef",
        "the deletion sees the block shifted by the pending insertion"
    );
}

#[tokio::test]
async fn a_pending_insertion_is_flushed_before_a_movement_repaint() {
    let (mut term, mut session, mut client) = editor_pipe();
    let mut data = doc("abc");
    keys(&client, b"\x1bh\x1b[C\x1b[C\x1bt\x1b[DX\x1b[C");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"aXbc");
    let wire = client.take_available();
    assert!(
        wire.windows(12).any(|w| w == b"\x1b[7maXb\x1b[27m"),
        "the repaint after the movement highlights the grown block"
    );
}

#[tokio::test]
async fn overwriting_mode_still_adjusts_the_block_immediately() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc("abcd");
    keys(
        &client,
        b"\x1b[C\x1bh\x1b[C\x1b[C\x1bt\x1b[D\x1b[2~X\x1bc\x1b[F\x1bv",
    );
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(saved(&data), b"abXdbX");
}

#[tokio::test]
async fn a_refused_insertion_does_not_grow_the_marked_block() {
    let (mut term, mut session, client) = editor_pipe();
    let mut data = doc(&cap_doc(0, "ab"));
    keys(&client, b"\x1bh\x1b[C\x1b[C\x1bt\x1b[D\r\x1bd");
    assert_eq!(edit(&mut term, &mut session, &mut data).await, ctrl(b'W'));
    assert_eq!(data.total(), MAX_EDITOR_DATA_LINES);
    assert_eq!(
        data.display_line(0),
        b"\n",
        "the block deletion after a refused insertion removes only the marked text"
    );
}
