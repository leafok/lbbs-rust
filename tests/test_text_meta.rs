/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Tests for [`crate::text_meta`], mirroring `tests/test_text_meta.c`.

use std::fs;
use std::path::PathBuf;

use crate::text_meta::{FILENAME_MAX_LEN, MAX_ARTICLES, MAX_ATTACHMENTS, TextMeta};

fn temp_path(name: &str) -> PathBuf {
    std::env::temp_dir().join(format!("lbbs_test_text_meta_{}_{name}", std::process::id()))
}

#[test]
fn init_and_argument_errors() {
    let meta = TextMeta::new();
    assert_eq!(meta.attachments.len(), 0);
    assert_eq!(meta.article_aids.len(), 0);

    let mut meta = TextMeta::new();
    assert_eq!(meta.extract_articles(b"[article 1]"), 1);

    let missing_dir = std::env::temp_dir().join(format!(
        "lbbs_test_text_meta_{}_missing_dir/x.meta",
        std::process::id()
    ));
    let err = meta
        .save(&missing_dir)
        .expect_err("save into a missing directory fails");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

    let missing = temp_path("missing.meta");
    let _ = fs::remove_file(&missing);
    assert!(matches!(TextMeta::load(&missing), Ok(None)));
}

#[test]
fn extract_articles() {
    let mut meta = TextMeta::new();
    assert_eq!(
        meta.extract_articles(
            b"x[article 34]y[ARTICLE 12]z[article 34][article 0][article x][article -5][article 56]"
        ),
        3,
        "extract adds three unique article links"
    );
    assert_eq!(meta.article_aids, vec![12, 34, 56], "sorted order");

    assert_eq!(
        meta.extract_articles(b"[article 56][article 7][article 12][article 99]"),
        2,
        "extract skips already present links"
    );
    assert_eq!(
        meta.article_aids,
        vec![12, 34, 56, 7, 99],
        "new links appended"
    );

    let mut meta = TextMeta::new();
    let text: Vec<u8> = (1..=MAX_ARTICLES + 10)
        .flat_map(|i| format!("[article {i}]").into_bytes())
        .collect();
    assert_eq!(
        meta.extract_articles(&text),
        MAX_ARTICLES as i32,
        "extraction stops at the metadata article capacity"
    );
    assert_eq!(meta.article_aids.len(), MAX_ARTICLES);
    assert_eq!(meta.article_aids.first(), Some(&1));
    assert_eq!(meta.article_aids.last(), Some(&(MAX_ARTICLES as i32)));
}

#[test]
fn add_and_persist() {
    let meta_file = temp_path("rt.meta");
    let _ = fs::remove_file(&meta_file);

    let mut meta = TextMeta::new();
    assert_eq!(meta.extract_articles(b"[article 42][article 7]"), 2);
    assert_eq!(meta.add_attachment(701, 123, "a b.bin"), Ok(()));
    assert_eq!(meta.add_attachment(702, 456, "line\nbreak.txt"), Ok(()));
    assert_eq!(meta.add_attachment(703, 0, ""), Ok(()));
    let long_name = "x".repeat(FILENAME_MAX_LEN + 39);
    assert_eq!(meta.add_attachment(704, 789, &long_name), Ok(()));
    assert_eq!(
        meta.attachments[3].filename.chars().count(),
        FILENAME_MAX_LEN
    );

    meta.save(&meta_file).expect("save metadata");

    let loaded = TextMeta::load(&meta_file)
        .expect("load metadata")
        .expect("file exists");
    assert_eq!(loaded.article_aids, vec![7, 42]);
    assert_eq!(loaded.attachments.len(), 4);
    assert_eq!(loaded.attachments[0].file_aid, 701);
    assert_eq!(loaded.attachments[0].size, 123);
    assert_eq!(loaded.attachments[0].filename, "a b.bin");
    assert_eq!(loaded.attachments[1].file_aid, 702);
    assert_eq!(loaded.attachments[1].size, 456);
    assert_eq!(loaded.attachments[1].filename, "line\nbreak.txt");
    assert_eq!(loaded.attachments[2].file_aid, 703);
    assert_eq!(loaded.attachments[2].size, 0);
    assert_eq!(loaded.attachments[2].filename, "");
    assert_eq!(loaded.attachments[3].file_aid, 704);
    assert_eq!(loaded.attachments[3].size, 789);
    assert_eq!(
        loaded.attachments[3].filename.len(),
        FILENAME_MAX_LEN,
        "truncated filename round-trips"
    );

    let mut full = TextMeta::new();
    for i in 0..MAX_ATTACHMENTS {
        assert_eq!(full.add_attachment(800 + i as i32, i as i64, "f"), Ok(()));
    }
    assert_eq!(full.add_attachment(900, 1, "overflow"), Err(()));
    assert_eq!(full.attachments.len(), MAX_ATTACHMENTS);

    let _ = fs::remove_file(&meta_file);
}

#[test]
fn malformed_file() {
    let bad_file = temp_path("bad.meta");
    fs::write(
        &bad_file,
        "META 1\n\
         L 42\n\
         L bad\n\
         L 42\n\
         X ignored\n\
         A 9 10 61620a\n\
         A 8 20 zz\n\
         A 7 30\n\
         A 6 40 666f6f\n",
    )
    .expect("write malformed fixture");

    let meta = TextMeta::load(&bad_file)
        .expect("load malformed metadata succeeds")
        .expect("file exists");
    assert_eq!(
        meta.article_aids,
        vec![42],
        "malformed and duplicate link lines are ignored"
    );
    assert_eq!(meta.attachments.len(), 3);
    assert_eq!(
        (
            meta.attachments[0].file_aid,
            meta.attachments[0].size,
            meta.attachments[0].filename.as_str()
        ),
        (9, 10, "ab\n"),
        "hex filename decodes"
    );
    assert_eq!(
        (
            meta.attachments[1].file_aid,
            meta.attachments[1].size,
            meta.attachments[1].filename.as_str()
        ),
        (7, 30, ""),
        "empty hex filename is preserved"
    );
    assert_eq!(
        (
            meta.attachments[2].file_aid,
            meta.attachments[2].size,
            meta.attachments[2].filename.as_str()
        ),
        (6, 40, "foo"),
        "invalid hex line is skipped and later lines still load"
    );

    let _ = fs::remove_file(&bad_file);
}
