/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

fn write_tmp(name: &str, body: &[u8]) -> std::path::PathBuf {
    let path =
        std::env::temp_dir().join(format!("lbbs_deny_reg_{name}_{}.conf", std::process::id()));
    std::fs::write(&path, body).unwrap();
    path
}

#[test]
fn the_default_words_match_case_insensitively() {
    let path = write_tmp("default", include_bytes!("../conf/deny_reg.conf.default"));
    let deny = DenyReg::load(&path).unwrap();
    std::fs::remove_file(&path).unwrap();

    for word in ["webmaster", "ADMIN", "mysex", "fuck", "系统管理员", "法 轮"] {
        assert!(deny.denied(word), "{word}");
    }
    for word in ["hello", ""] {
        assert!(!deny.denied(word), "{word}");
    }
}

#[test]
fn an_empty_file_allows_everything() {
    let path = write_tmp("empty", b"\n\r\n");
    let deny = DenyReg::load(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(!deny.denied("anything"));
}

#[test]
fn the_fixed_formats_are_the_registration_rules() {
    let path = write_tmp("formats", b"^\n");
    let deny = DenyReg::load(&path).unwrap();
    std::fs::remove_file(&path).unwrap();

    assert!(deny.username_ok("alice_1"));
    assert!(!deny.username_ok("1alice"));
    assert!(!deny.username_ok("abc"));
    assert!(deny.email_ok("a.b-c@sub.example.com"));
    assert!(!deny.email_ok("a@b"));
    assert!(deny.qq_ok("12345"));
    assert!(!deny.qq_ok("1234"));
    assert!(!deny.qq_ok("123456789012"));
}

#[test]
fn a_long_line_and_a_broken_pattern_are_errors() {
    let long = format!("{}\n", "a".repeat(64));
    let path = write_tmp("long", long.as_bytes());
    assert!(matches!(
        DenyReg::load(&path),
        Err(DenyRegError::Truncated { len: 64, .. })
    ));
    std::fs::remove_file(&path).unwrap();

    let path = write_tmp("broken", b"(\n");
    assert!(matches!(
        DenyReg::load(&path),
        Err(DenyRegError::Compile(_))
    ));
    std::fs::remove_file(&path).unwrap();
}

#[test]
fn more_than_a_thousand_patterns_overflow() {
    let body = "x\n".repeat(MAX_PATTERN_CNT + 1);
    let path = write_tmp("many", body.as_bytes());
    assert!(matches!(DenyReg::load(&path), Err(DenyRegError::Overflow)));
    std::fs::remove_file(&path).unwrap();
}
