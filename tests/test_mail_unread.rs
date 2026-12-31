/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Tests for [`crate::mail_unread`], covering the semantics of `tests/test_mail_unread_db.c`
//! without its shared-memory pool: the map itself is a value here.

use crate::mail_unread::{
    KIND_PRIVATE, KIND_REPLY, KIND_SYSOP, MailUnreadMap, UnreadDeltaRow, UnreadRow, type_index,
};

fn unread(uid: i32, kind: &str, max_mid: i32) -> UnreadRow {
    UnreadRow {
        to_uid: uid,
        r#type: kind.to_string(),
        max_mid,
    }
}

fn delta(uid: i32, kind: &str, max_mid: i32, unread_mid: i32) -> UnreadDeltaRow {
    UnreadDeltaRow {
        to_uid: uid,
        r#type: kind.to_string(),
        max_mid,
        unread_mid,
    }
}

#[test]
fn type_index_tracks_the_three_unread_kinds() {
    assert_eq!(type_index("private"), Some(KIND_PRIVATE));
    assert_eq!(type_index("reply"), Some(KIND_REPLY));
    assert_eq!(type_index("sysop"), Some(KIND_SYSOP));
    assert_eq!(type_index("mention"), None);
    assert_eq!(type_index("like"), None);
    assert_eq!(type_index(""), None);
}

#[test]
fn full_snapshot_collects_max_unread_per_type() {
    let map = MailUnreadMap::build([
        unread(1, "private", 2),
        unread(1, "private", 1),
        unread(1, "sysop", 3),
        unread(1, "reply", 4),
        unread(1, "reply", 2),
        unread(1, "mention", 8),
        unread(2, "private", 7),
        unread(0, "private", 9),
        unread(3, "private", 0),
        unread(4, "unknown", 5),
    ])
    .expect("snapshot builds");

    assert_eq!(map.len(), 2);
    assert_eq!(map.get(0), None, "uid 0 has no entry");
    assert_eq!(map.get(1), Some([2, 4, 3]));
    assert_eq!(map.get(2), Some([7, 0, 0]));
    assert_eq!(map.get(3), None, "non-positive mid is skipped");
    assert_eq!(map.get(4), None, "unknown type is skipped");
    assert_eq!(map.get(99), None, "unseen uid is absent");

    let mut map = map;
    map.set_watermark(10);
    assert_eq!(map.watermark(), 10);
    assert!(!map.is_empty());
    assert!(MailUnreadMap::new().is_empty());
    assert_eq!(MailUnreadMap::new().watermark(), 0);
}

#[test]
fn merge_raises_only_positive_maxima() {
    let mut map = MailUnreadMap::new();
    assert_eq!(map.merge(1, "private", 5), Ok(()));
    assert_eq!(map.merge(1, "private", 3), Ok(()), "lower mid is ignored");
    assert_eq!(
        map.merge(1, "private", 0),
        Ok(()),
        "non-positive mid is ignored"
    );
    assert_eq!(map.merge(1, "private", -1), Ok(()));
    assert_eq!(
        map.merge(0, "private", 5),
        Ok(()),
        "non-positive uid is ignored"
    );
    assert_eq!(
        map.merge(2, "mention", 5),
        Ok(()),
        "unknown type is ignored"
    );
    assert_eq!(map.get(1), Some([5, 0, 0]));
    assert_eq!(map.get(2), None);
}

#[test]
fn incremental_rows_advance_the_watermark() {
    let mut map = MailUnreadMap::build([
        unread(1, "private", 2),
        unread(1, "sysop", 3),
        unread(1, "reply", 4),
        unread(2, "private", 7),
    ])
    .expect("snapshot builds");
    map.set_watermark(10);

    // 11: unread private raises uid 1's private max; 12: read reply only moves the watermark;
    // 13: deleted sysop has unread_mid 0; 14: unread reply raises uid 2's reply max;
    // 15/16: unknown types only move the watermark or nothing.
    map.apply_delta([
        delta(1, "private", 11, 11),
        delta(1, "reply", 12, 0),
        delta(2, "sysop", 13, 0),
        delta(2, "reply", 14, 14),
        delta(1, "mention", 15, 15),
        delta(3, "private", 16, 16),
    ])
    .expect("delta applies");

    assert_eq!(map.watermark(), 16);
    assert_eq!(map.get(1), Some([11, 4, 3]), "read reply stays at 4");
    assert_eq!(map.get(2), Some([7, 14, 0]), "deleted sysop is ignored");
    assert_eq!(map.get(3), Some([16, 0, 0]), "new uid is inserted");

    map.apply_delta(std::iter::empty::<UnreadDeltaRow>())
        .expect("empty delta");
    assert_eq!(map.watermark(), 16, "an empty delta keeps the watermark");

    map.apply_delta([delta(1, "sysop", 17, 17), delta(1, "private", 18, 0)])
        .expect("second delta");
    assert_eq!(map.watermark(), 18);
    assert_eq!(map.get(1), Some([11, 4, 17]));
}
