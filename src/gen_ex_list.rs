/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The digest trees under `var/gen_ex/`, ported from `utils/bin/gen_ex_list.php`.
//!
//! One file per board, named by its `SID` (`:117`), holding a `%menu M_EX_<sid>_<fid>` block for
//! the board's digest root and for every directory below it, plus the `S_EX_DIR` screen that
//! `M_EX_*` items open (`:91-96`). `gen_ex_dir` (`:2-80`) is the recursion: a directory's block
//! is emitted, then each sub-directory's whole tree is generated *before* the line that opens it
//! (`:28-46`), which is why a sub-menu always precedes its parent's item.
//!
//! Only the boards the daemon flagged are touched — `ex_menu_update` (`:98-102`) is set when a
//! digest article appears or disappears — and each file written is followed by the `UPDATE` that
//! clears the flag and stamps `ex_menu_tm` (`:120`), the timestamp `gen_section_menu` prints in
//! its own board rows. Since v1.14.1 the directory's date is its menu item's `name` and its
//! display name is `text`; an article item carries only the `AID` and an empty `text`, and the
//! daemon renders the rows itself (`section_list_display.c`).
//!
//! # Deviations from PHP
//!
//! * `dir REGEXP '^<dir>[^/]+/$'` and `IF(dir IS NULL, '', dir) = '<dir>'` had their argument
//!   interpolated by the PHP after `mysqli_real_escape_string` (`18-21`, `50-56`). The pattern
//!   is now built by `CONCAT` and the path is a bound parameter, so the same text reaches the
//!   server with no escaping left to audit; `SID` was already a column value.
//! * `ex_dir.dt` of `NULL` formats as the current date, as PHP's `new DateTimeImmutable(null)`
//!   did; a malformed one, which PHP rejected with `DateMalformedStringException`, is a decode
//!   failure of the query and drops that file.
//! * `file_put_contents()` into `var/gen_ex/` needs the directory to exist. PHP assumed the
//!   board's own copy of it does, and so this reports the failure as a fatal write error.

use chrono::NaiveDateTime;
use sqlx::FromRow;

use crate::batch::{self, Batch, EXIT_DEEP, Failure};
use crate::db::Db;

/// `:91-96`, the screen every digest menu names: v1.14.1 renders the digest directory natively,
/// so the screen is empty and the daemon supplies the header and rows itself.
const SCREEN: &str = concat!(
    "#---------------------------------------------------------------------\n",
    "%S_EX_DIR\n",
    "%\n",
);

/// `:18-20`: the directories one level below the given path. The PHP interpolated the escaped
/// path into the `REGEXP`; `CONCAT` hands the same pattern to the server with nothing to audit.
const CHILDREN_SQL: &str = concat!(
    "SELECT FID, dir, name, dt FROM ex_dir WHERE SID = ? AND dir REGEXP ",
    "CONCAT('^', ?, '[^/]+/$') AND enable ORDER BY dir"
);

/// `:49-55`: the articles of one directory, `IF(dir IS NULL, '', dir)` being how the root — whose
/// path is the empty string — collects the files that are in no directory.
const ARTICLES_SQL: &str = concat!(
    "SELECT bbs.AID FROM bbs
				LEFT JOIN ex_file ON bbs.AID = ex_file.AID
				LEFT JOIN ex_dir ON ex_file.FID = ex_dir.FID
				WHERE bbs.SID = ? AND TID = 0 AND visible AND gen_ex
				AND IF(dir IS NULL, '', dir) = ? ORDER BY bbs.AID"
);

/// `:98-102`: the boards whose digest tree is out of date.
const SECTIONS_SQL: &str = concat!(
    "SELECT section_config.SID, section_config.title AS s_title
				FROM section_config
				INNER JOIN section_class ON	section_config.CID = section_class.CID
				WHERE section_config.enable AND section_class.enable AND ex_menu_update
				ORDER BY section_class.sort_order, section_config.sort_order"
);

/// `:120`: the flag this tool clears and the timestamp `gen_section_menu` prints.
const MARK_FRESH_SQL: &str =
    "UPDATE section_config SET ex_menu_tm = NOW(), ex_menu_update = 0 WHERE SID = ?";

/// A directory's own block, `:8-16`: the title carries the escaped board or directory name.
fn menu_header(sid: i16, fid: i32, name: &str) -> String {
    let title_name = batch::addslashes(name);
    format!(
        "#---------------------------------------------------------------------\n\
         %menu M_EX_{sid}_{fid}\n\
         title       0, 0, \"精华区 > {title_name}\"\n\
         screen      0, 0, S_EX_DIR\n\
         page        0, 0, 0\n"
    )
}

/// `:38-45`: the line that opens a sub-directory. Menu item names cannot hold spaces, so the
/// date lives in `name` and the display name in `text`.
fn dir_item(sid: i16, fid: i32, name: &str, dt: &Option<NaiveDateTime>) -> String {
    format!(
        "!M_EX_{sid}_{fid}   0, 0, 0, 0, \"{}\", \"{}\"\n",
        batch::format_datetime(dt, "Y.m.d"),
        batch::addslashes(name)
    )
}

/// `:65-68`: an article of one directory, just its `AID`; the daemon looks the row up itself.
fn article_item(aid: i32) -> String {
    format!("@VIEW_EX_ARTICLE   0, 0, 0, 0, \"{aid}\", \"\"\n")
}

/// `:2-90`: this directory's block, then every directory below it, then its own articles. `None`
/// is the `false` the PHP returned after printing the reason.
async fn gen_ex_dir(
    db: &Db,
    sid: i16,
    fid: i32,
    dir: &str,
    name: &str,
) -> Result<Option<String>, Failure> {
    let mut output = String::new();
    let mut output_cur_dir = menu_header(sid, fid, name);

    // `:18-47`, the child directories of this one: the pattern is this path plus exactly one more
    // segment, which is how the flat `ex_dir` table is walked as a tree.
    let children: Vec<DirRow> = match sqlx::query_as::<_, DirRow>(CHILDREN_SQL)
        .bind(sid)
        .bind(dir)
        .fetch_all(db.pool())
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            print!("Query dir_list error: {error}");
            return Ok(None);
        }
    };

    for child in children {
        let child_dir = batch::text(&child.dir);
        match Box::pin(gen_ex_dir(
            db,
            sid,
            child.fid,
            child_dir,
            batch::text(&child.name),
        ))
        .await?
        {
            Some(subtree) => output.push_str(&subtree),
            None => {
                print!("gen_ex_dir({sid}, {child_dir}) error\n");
                return Ok(None);
            }
        }

        output_cur_dir.push_str(&dir_item(
            sid,
            child.fid,
            batch::text(&child.name),
            &child.dt,
        ));
    }

    // `:49-70`, the articles filed in exactly this directory.
    let articles: Vec<ArticleRow> = match sqlx::query_as::<_, ArticleRow>(ARTICLES_SQL)
        .bind(sid)
        .bind(dir)
        .fetch_all(db.pool())
        .await
    {
        Ok(rows) => rows,
        Err(error) => {
            print!("Query article error: {error}");
            return Ok(None);
        }
    };

    for article in articles {
        output_cur_dir.push_str(&article_item(article.aid));
    }

    // `:72-79`.
    output_cur_dir.push_str("%\n");
    output.insert_str(0, &output_cur_dir);

    Ok(Some(output))
}

/// `:98-132`: every board whose digest tree is out of date, regenerated and marked fresh.
pub async fn run(tool: Batch) -> Result<(), Failure> {
    let sections: Vec<SectionRow> = sqlx::query_as::<_, SectionRow>(SECTIONS_SQL)
        .fetch_all(tool.db.pool())
        .await
        .map_err(|error| Failure::query("Query section error: ", &error))?;

    for section in sections {
        let name = batch::text(&section.s_title);
        let Some(buffer) = gen_ex_dir(&tool.db, section.sid, 0, "", name).await? else {
            // `:130`: this board failed, the next one still runs.
            print!("gen_ex_dir({}, /) error\n", section.sid);
            continue;
        };

        batch::write_file(
            &output_path(&tool.data_dir, section.sid),
            &format!("{SCREEN}{buffer}"),
        )?;

        // `:120-126`: the write is what earned the timestamp, so a failure stops the run here.
        sqlx::query(MARK_FRESH_SQL)
            .bind(section.sid)
            .execute(tool.db.pool())
            .await
            .map_err(|error| Failure::new(format!("Update tm error: {error}"), EXIT_DEEP))?;
    }

    Ok(())
}

#[derive(Debug, Clone, FromRow)]
struct SectionRow {
    #[sqlx(rename = "SID")]
    sid: i16,
    s_title: Option<String>,
}

#[derive(Debug, Clone, FromRow)]
struct DirRow {
    #[sqlx(rename = "FID")]
    fid: i32,
    dir: Option<String>,
    name: Option<String>,
    dt: Option<NaiveDateTime>,
}

#[derive(Debug, Clone, FromRow)]
struct ArticleRow {
    #[sqlx(rename = "AID")]
    aid: i32,
}

/// The board's own file: `gen_ex_list.php:141`'s `$gen_ex_dir . "/" . $row["SID"]`, the
/// directory the run guard created under `[data-dir]`.
fn output_path(data_dir: &std::path::Path, sid: i16) -> std::path::PathBuf {
    data_dir.join("gen_ex").join(sid.to_string())
}

#[cfg(test)]
#[path = "../tests/test_gen_ex_list.rs"]
mod tests;
