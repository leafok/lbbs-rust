/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

#[test]
fn the_new_password_rule_needs_three_classes_and_no_username() {
    assert!(new_password_ok("alice", "Abc12345"));
    assert!(!new_password_ok("alice", "abcdefg1"));
    assert!(!new_password_ok("alice", "ABCDEFG1"));
    assert!(!new_password_ok("alice", "Abcdefgh"));
    assert!(new_password_ok("alice", "Abc123"));
    assert!(!new_password_ok("alice", "Abc12"));
    assert!(!new_password_ok("alice", "Abc1234567890"));
    assert!(!new_password_ok("Alice", "Xalice123"));
}

#[test]
fn a_birthday_must_be_a_real_date_and_sixteen_years_old() {
    let today = NaiveDate::from_ymd_opt(2026, 12, 22).unwrap();
    assert_eq!(birthday_ok("2010-12-22", today), (true, true));
    assert_eq!(birthday_ok("2010-12-23", today), (true, false));
    assert_eq!(birthday_ok("2011-01-01", today), (true, false));
    assert!(!birthday_ok("2023-02-29", today).0);
    assert!(birthday_ok("2024-02-29", today).0);
}
