/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

fn dt(text: &str) -> Option<NaiveDateTime> {
    NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S").ok()
}

#[test]
fn a_directory_block_names_itself_by_sid_and_fid() {
    assert_eq!(
        menu_header(18, 0, "水区"),
        "#---------------------------------------------------------------------\n\
         %menu M_EX_18_0\n\
         title       0, 0, \"精华区 > 水区\"\n\
         screen      0, 0, S_EX_DIR\n\
         page        0, 0, 0\n"
    );
}

#[test]
fn a_directory_line_stores_the_date_in_name_and_the_display_name_in_text() {
    // `gen_ex_list.php:38-45`: spaces stay in the text field, so only the date and the
    // escaped name are written.
    assert_eq!(
        dir_item(18, 23, "老 站务", &dt("2026-01-02 03:04:05")),
        "!M_EX_18_23   0, 0, 0, 0, \"2026.01.02\", \"老 站务\"\n"
    );
    assert_eq!(
        dir_item(18, 24, "say \"hi\"", &dt("2026-01-02 03:04:05")),
        "!M_EX_18_24   0, 0, 0, 0, \"2026.01.02\", \"say \\\"hi\\\"\"\n"
    );
    assert_eq!(
        menu_header(18, 0, "a \"q\""),
        "#---------------------------------------------------------------------\n\
         %menu M_EX_18_0\n\
         title       0, 0, \"精华区 > a \\\"q\\\"\"\n\
         screen      0, 0, S_EX_DIR\n\
         page        0, 0, 0\n"
    );
}

#[test]
fn an_article_line_is_just_the_view_action_and_its_aid() {
    assert_eq!(
        article_item(472407),
        "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"472407\", \"\"\n"
    );
    assert_eq!(
        article_item(1),
        "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"1\", \"\"\n"
    );
}

#[test]
fn the_screen_block_is_the_php_bytes() {
    assert_eq!(
        SCREEN,
        "#---------------------------------------------------------------------\n%S_EX_DIR\n%\n"
    );
}

#[test]
fn the_board_file_is_named_by_its_sid() {
    assert_eq!(
        output_path(std::path::Path::new("var"), 18),
        std::path::PathBuf::from("var/gen_ex/18")
    );
}

/// `SELECT title FROM section_config WHERE SID = ?`: the board's name, which is the title of
/// the root menu block `:8-15` prints.
const BOARD_TITLE_SQL: &str = "SELECT title FROM section_config WHERE SID = ?";

/// The tree of two real boards against the reference tool's own files. The live run is
/// read-only, so the daemon's `ex_menu_update` flag is never set for it to find: the sandbox
/// copy of `gen_ex_list.php` selects these two boards by `SID`, skips its `UPDATE`, and its
/// output is what this compares against —
/// `LBBS_REF_CONF=<C tree>/conf/bbsd.conf cargo test --lib -- --ignored gen_ex`.
/// Each tree is also written to `/tmp/lbbs-gen_ex/` so the two files can be diffed by
/// hand when the oracle directory is not there.
#[tokio::test]
#[ignore = "needs the live board database and LBBS_REF_CONF"]
async fn a_real_digest_tree_is_the_php_bytes() {
    let conf = std::env::var("LBBS_REF_CONF").expect("set LBBS_REF_CONF to conf/bbsd.conf");
    let text = std::fs::read_to_string(&conf).unwrap();
    let (config, _warnings) = crate::config::parse(&text);
    let db = crate::db::Db::connect(&config.db).await.unwrap();

    let out_dir = std::path::Path::new("/tmp/lbbs-gen_ex");
    std::fs::create_dir_all(out_dir).unwrap();

    for sid in [13i16, 1] {
        let title: Option<String> = sqlx::query_scalar(BOARD_TITLE_SQL)
            .bind(sid)
            .fetch_one(db.pool())
            .await
            .unwrap();
        let buffer = gen_ex_dir(&db, sid, 0, "", batch::text(&title))
            .await
            .expect("the tree generates")
            .expect("the board's queries succeeded");
        let file = format!("{SCREEN}{buffer}");
        std::fs::write(out_dir.join(sid.to_string()), &file).unwrap();

        let oracle = std::path::Path::new("/tmp/phpgen/oracle_live2/gen_ex").join(sid.to_string());
        if oracle.exists() {
            assert_eq!(
                std::fs::read_to_string(&oracle).unwrap(),
                file,
                "board {sid} differs from the PHP"
            );
        }
    }
}
