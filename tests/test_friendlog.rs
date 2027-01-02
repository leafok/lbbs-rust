/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;
use crate::db::UserRow;

fn user_row(uid: i32, name: &str) -> UserRow {
    UserRow {
        uid,
        username: name.to_owned(),
        nickname: None,
        gender: "M".to_owned(),
        gender_pub: true,
        life: 100,
        exp: None,
        visit_count: 0,
        signup_dt: None,
        last_login_dt: None,
        last_logout_dt: None,
        birthday: None,
        introduction: None,
    }
}

fn roster() -> Roster {
    Roster::load(&[
        user_row(10, "ann"),
        user_row(20, "bob"),
        user_row(30, "cy"),
        user_row(40, "dee"),
    ])
}

#[test]
fn adding_and_removing_friends_uses_the_xor_increment() {
    let mut friend = FriendLog::from_base(1, vec![20]);
    assert!(friend.is_friend(20));
    assert_eq!(friend.set(30, true), Marked::Pending);
    assert!(friend.is_friend(30));
    assert_eq!(friend.pending(), 1);
    assert_eq!(friend.set(20, false), Marked::Pending);
    assert!(!friend.is_friend(20));
    assert_eq!(friend.set(30, false), Marked::Cancelled);
    assert_eq!(friend.pending(), 1);
}

#[test]
fn adding_oneself_is_refused() {
    let mut friend = FriendLog::from_base(10, vec![]);
    assert_eq!(friend.set(10, true), Marked::Unchanged);
    assert!(!friend.is_friend(10));
}

#[test]
fn merge_folds_the_pending_changes() {
    let mut friend = FriendLog::from_base(1, vec![10, 20]);
    friend.set(10, false);
    friend.set(30, true);
    friend.merge_inc();
    assert_eq!(friend.base(), &[20, 30]);
    assert_eq!(friend.pending(), 0);
}

#[test]
fn a_friend_page_skips_a_missing_uid_and_refills() {
    let mut friend = FriendLog::from_base(1, vec![10, 20, 30, 40]);
    let (page, count) = friend.users_page(0, 2, &roster());
    assert_eq!(page.iter().map(|u| u.uid).collect::<Vec<_>>(), vec![10, 20]);
    assert_eq!(count, 2);

    // uid 15 is not in the roster: the page reaches one further and the count shrinks.
    let mut friend = FriendLog::from_base(1, vec![10, 15, 20, 30]);
    let (page, count) = friend.users_page(0, 2, &roster());
    assert_eq!(page.iter().map(|u| u.uid).collect::<Vec<_>>(), vec![10, 20]);
    assert_eq!(count, 2);
    assert_eq!(friend.pending(), 1);
    assert!(!friend.is_friend(15));
    assert_eq!(friend.pending(), 1);
}

#[test]
fn pages_beyond_the_list_are_empty() {
    let mut friend = FriendLog::from_base(1, vec![10]);
    assert!(friend.users_page(1, 2, &roster()).0.is_empty());
    assert_eq!(friend.users_page(0, 0, &roster()), (Vec::new(), 0));
}

#[test]
fn the_friend_list_stops_at_its_baseline_cap() {
    let mut friend =
        FriendLog::from_base(1, (10..=10 + MAX_FRIEND_UID_BASE_CNT as i32 - 1).collect());
    assert_eq!(friend.slots_used(), MAX_FRIEND_UID_BASE_CNT);
    let extra = 10 + MAX_FRIEND_UID_BASE_CNT as i32;
    assert_eq!(friend.set(extra, true), Marked::Limited);
    assert!(!friend.is_friend(extra));

    assert_eq!(friend.set(10, false), Marked::Pending);
    assert_eq!(friend.slots_used(), MAX_FRIEND_UID_BASE_CNT - 1);
    assert_eq!(friend.set(extra, true), Marked::Pending);
    assert_eq!(friend.slots_used(), MAX_FRIEND_UID_BASE_CNT);
    assert_eq!(friend.set(10, true), Marked::Limited);
}

/// `query_friend_users_by_prefix` (`user_friend.c:275-369`, v1.16): the live friend filter
/// walks the merged uid list, drops a friend no longer in the roster, and pages the matches.
#[test]
fn the_friend_prefix_page_filters_and_skips_missing_users() {
    let roster = roster();
    let mut friend = FriendLog::from_base(1, vec![10, 20, 30, 40, 15]);
    let (page, count) = friend.users_page_by_prefix("b", 0, 2, &roster);
    assert_eq!(page.iter().map(|u| u.uid).collect::<Vec<_>>(), vec![20]);
    assert_eq!(count, 1);
    // The missing uid 15 was queued for removal while walking the list.
    assert!(friend.pending() >= 1);
    assert!(!friend.is_friend(15));

    // An empty prefix is invalid and returns nothing; an out-of-range page reports the count.
    assert_eq!(
        friend.users_page_by_prefix("", 0, 2, &roster),
        (Vec::new(), 0)
    );
    let (page, count) = friend.users_page_by_prefix("a", 2, 1, &roster);
    assert!(page.is_empty());
    assert_eq!(count, 1);
}
