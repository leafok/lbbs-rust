/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

#[test]
fn the_download_url_is_the_leafok_builder_shape() {
    assert_eq!(
        attachment_url("bbs.example", 123).as_deref(),
        Some("https://bbs.example/bbs/dl_file.php?aid=123")
    );
}

#[test]
fn a_url_reaching_the_backend_buffer_is_refused() {
    // `backend.h:27`: C writes into a `BBS_BACKEND_URL_MAX_LEN` buffer, so a URL whose length
    // reaches 1024 does not fit; one byte shorter still does.
    let prefix_len = "https://".len() + "/bbs/dl_file.php?aid=".len() + "1".len();
    let fits = "s".repeat(BACKEND_URL_MAX_LEN - prefix_len - 1);
    assert!(attachment_url(&fits, 1).is_some());

    let over = format!("{fits}x");
    assert_eq!(attachment_url(&over, 1), None);
}
