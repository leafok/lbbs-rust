/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

fn list(ids: &[i32]) -> IdList {
    IdList::from_base(7, ids.to_vec())
}

#[test]
fn membership_is_the_exclusive_or() {
    let mut list = list(&[2, 5]);
    assert!(list.is_set(2));
    assert!(!list.is_set(3));
    assert_eq!(list.set(9, true), Marked::Pending);
    assert!(list.is_set(9));
    assert_eq!(list.set(5, false), Marked::Pending);
    assert!(!list.is_set(5));
    assert_eq!(list.set(9, false), Marked::Cancelled);
    assert!(!list.is_set(9));
}

#[test]
fn merged_view_discards_a_saved_toggle_pair() {
    let mut list = list(&[1, 3, 8]);
    list.set(3, false);
    list.set(4, true);
    assert_eq!(list.merged_ids(), vec![1, 4, 8]);
    assert_eq!(list.pending_changes(), (vec![4], vec![3]));
}

#[test]
fn merge_folds_the_increment_and_clears_it() {
    let mut list = list(&[1, 5]);
    list.set(1, false);
    list.set(2, true);
    list.merge_inc();
    assert_eq!(list.base(), &[2, 5]);
    assert_eq!(list.pending(), 0);
}

#[test]
fn a_full_increment_is_the_cap() {
    let mut list = list(&[]);
    for id in 1..=MAX_INC_CNT as i32 {
        list.set(id, true);
    }
    assert!(list.is_full());
    assert_eq!(list.pending(), MAX_INC_CNT);
}
