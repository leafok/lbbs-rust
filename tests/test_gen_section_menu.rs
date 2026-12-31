/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;
use crate::section_list::Section;

fn section(sid: i16, name: &str, title: &str) -> Section {
    Section {
        sid,
        name: name.to_string(),
        title: title.to_string(),
        comment: String::new(),
        read_user_level: 0,
        write_user_level: 0,
    }
}

#[test]
fn class_field_is_bracketed_and_padded_to_ten_cells() {
    assert_eq!(class_field("Water").unwrap(), "[Water]     ");
    assert_eq!(class_field("水区").unwrap(), "[水区]      ");
}

#[test]
fn class_title_lays_count_name_and_bracket_out() {
    // `gen_section_menu.php:126-128`: `5 - intval(log10(12))` is four spaces, and the class
    // name is padded on its raw byte length, so `Test` leaves twenty-eight spaces.
    assert_eq!(
        class_title(12, "Test", "水区").unwrap(),
        format!("    12 ＋  Test{}[水区]", " ".repeat(28))
    );
}

#[test]
fn zero_count_is_padded_as_one_and_printed_as_zero() {
    // A count of 0 is measured as if it were 1, which is `5 - intval(log10(1))` spaces.
    assert_eq!(count_pad(0).unwrap(), "     ");
    assert_eq!(
        section_title(0, "Test", &class_field("C").unwrap(), "T", "").unwrap(),
        format!(
            "     0 ＋  Test{}{}T{}诚征版主中",
            " ".repeat(16),
            class_field("C").unwrap(),
            " ".repeat(21)
        )
    );
}

#[test]
fn a_master_replaces_the_wanted_text() {
    assert_eq!(
        section_title(3, "Test", &class_field("C").unwrap(), "T", "boss").unwrap(),
        format!(
            "     3 ＋  Test{}{}T{}boss",
            " ".repeat(16),
            class_field("C").unwrap(),
            " ".repeat(21)
        )
    );
}

#[test]
fn ex_rows_put_the_generation_date_where_the_master_was() {
    let tm = NaiveDateTime::parse_from_str("2026-10-15 16:57:05", "%Y-%m-%d %H:%M:%S").ok();
    let groups = vec![Group {
        cid: 1,
        name: "Test".to_string(),
        title: "水区".to_string(),
        sections: vec![(
            section(7, "Board", "板块"),
            ExCounts {
                ex_menu_tm: tm,
                ex_article_count: 12,
            },
        )],
    }];
    let out = ex_class_menus(&groups).unwrap();
    // `:290-333`: the block opens with the divider and the class's own `%menu` header.
    assert!(out.starts_with("#---------------------------------------------------------------------\n%menu M_EX_Test\ntitle       0, 0, \"精华区 > 水区\"\n"));
    assert!(out.contains(&format!(
            "@LIST_EX_SECTION   4, 4, 1, 0,   \"Board\",    \"    12 ＋  Board{}[水区]{}板块{}2026.10.15\"\n",
            " ".repeat(15),
            " ".repeat(6),
            " ".repeat(18)
        )));
}

#[test]
fn an_empty_digest_board_is_dropped_and_the_next_one_takes_row_four() {
    let groups = vec![Group {
        cid: 1,
        name: "Test".to_string(),
        title: "C".to_string(),
        sections: vec![
            (
                section(1, "A", "a"),
                ExCounts {
                    ex_menu_tm: None,
                    ex_article_count: 0,
                },
            ),
            (
                section(2, "B", "b"),
                ExCounts {
                    ex_menu_tm: None,
                    ex_article_count: 1,
                },
            ),
            (
                section(3, "C", "c"),
                ExCounts {
                    ex_menu_tm: None,
                    ex_article_count: 2,
                },
            ),
        ],
    }];
    let out = ex_class_menus(&groups).unwrap();
    assert!(!out.contains("\"A\""));
    assert!(out.contains("@LIST_EX_SECTION   4, 4, 1, 0,   \"B\""));
    assert!(out.contains("@LIST_EX_SECTION   0, 4, 1, 0,   \"C\""));
}

#[test]
fn only_the_digest_blocks_are_generated() {
    let groups = vec![Group {
        cid: 1,
        name: "One".to_string(),
        title: "a".to_string(),
        sections: vec![(
            section(1, "A", "a"),
            ExCounts {
                ex_menu_tm: None,
                ex_article_count: 2,
            },
        )],
    }];
    let out = assemble(&groups).unwrap();
    for marker in [
        "%menu M_ANNOUNCE",
        "!M_EX_One",
        "%menu M_EX_One",
        "@LIST_EX_SECTION",
    ] {
        assert!(out.contains(marker), "{marker} missing");
    }
    // Since `92ecedb` the board lists come from the native section views; none of the old
    // generated board menus may reappear.
    for marker in [
        "%menu M_EGROUP",
        "!M__One",
        "%menu M__One",
        "%menu M_BOARD",
        "use_filter",
        "%menu M_FAVOR_SECTION",
        "@LIST_SECTION",
    ] {
        assert!(!out.contains(marker), "{marker} should not be generated");
    }
    // An empty digest pass contributes its headers but no class items.
    let empty = assemble(&[]).unwrap();
    assert!(empty.contains("%menu M_ANNOUNCE"));
    assert!(!empty.contains("!M_EX_One"));
    assert!(!empty.contains("%menu M_EX_One"));
}

#[test]
fn quotes_in_a_title_get_the_backslash_the_php_added() {
    assert!(class_field("他\"说").unwrap().starts_with("[他\\\"说]"));
}

#[test]
fn a_class_wider_than_its_field_fails_like_str_repeat() {
    let failure = class_field(&"超".repeat(6)).unwrap_err();
    assert_eq!(failure.code, batch::EXIT_FATAL);
}

#[test]
fn the_two_list_errors_keep_their_step_and_status() {
    let failure = list_error("Query section list error", sqlx::Error::RowNotFound);
    assert_eq!(failure.code, EXIT_DEEP);
    assert!(failure.message.starts_with("Query section list error: "));
}
