/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use sqlx::Row;

use super::*;

#[test]
fn an_empty_favorite_list_has_no_slots() {
    let favor = SectionFavor::anonymous();
    assert_eq!(favor.uid(), 0);
    assert!(favor.is_empty());
    assert_eq!(favor.slots_used(), 0);
    assert!(!favor.is_favor(1));
}

#[test]
fn toggling_pairs_leaves_both_lists_empty() {
    let mut favor = SectionFavor::anonymous();
    for i in (1..=MAX_FAVOR_SID_BASE_CNT * 2).rev() {
        let sid = (i % MAX_FAVOR_SID_BASE_CNT + 1) as i32;
        assert!(!favor.is_favor(sid));
        assert_eq!(favor.set(sid, true), Marked::Pending);
        assert!(favor.is_favor(sid));
        assert_eq!(favor.set(sid, true), Marked::Unchanged);
        assert_eq!(favor.set(sid, false), Marked::Cancelled);
        assert!(!favor.is_favor(sid));
    }
    assert!(favor.base().is_empty());
    assert_eq!(favor.pending(), 0);
}

#[test]
fn the_favorite_list_stops_at_its_baseline_cap() {
    let mut favor = SectionFavor::anonymous();
    for i in 0..MAX_FAVOR_SID_BASE_CNT {
        let sid = (i + 1) as i32;
        assert_eq!(favor.set(sid, true), Marked::Pending);
    }
    assert!(favor.base().is_empty());
    assert_eq!(favor.pending(), MAX_FAVOR_SID_BASE_CNT);
    assert_eq!(favor.slots_used(), MAX_FAVOR_SID_BASE_CNT);
    let extra = (MAX_FAVOR_SID_BASE_CNT + 1) as i32;
    assert_eq!(favor.set(extra, true), Marked::Limited);
    assert!(!favor.is_favor(extra));
    assert_eq!(favor.pending(), MAX_FAVOR_SID_BASE_CNT);
    assert!(favor.is_favor(1));

    favor.merge_inc();
    assert_eq!(favor.base().len(), MAX_FAVOR_SID_BASE_CNT);
    assert_eq!(favor.pending(), 0);
    assert!(favor.is_favor(1));
    assert!(favor.is_favor(MAX_FAVOR_SID_BASE_CNT as i32));
    assert_eq!(favor.slots_used(), MAX_FAVOR_SID_BASE_CNT);
}

#[test]
fn a_removal_frees_a_slot_and_restoring_it_is_refused() {
    let mut favor = SectionFavor::anonymous();
    for i in 1..=MAX_FAVOR_SID_BASE_CNT as i32 {
        assert_eq!(favor.set(i, true), Marked::Pending);
    }
    favor.merge_inc();

    assert_eq!(favor.set(2, false), Marked::Pending);
    assert!(!favor.is_favor(2));
    assert_eq!(favor.slots_used(), MAX_FAVOR_SID_BASE_CNT - 1);

    let extra = (MAX_FAVOR_SID_BASE_CNT + 1) as i32;
    assert_eq!(favor.set(extra, true), Marked::Pending);
    assert_eq!(favor.set(2, true), Marked::Limited);
    assert_eq!(favor.set(2, false), Marked::Unchanged);
    assert_eq!(favor.set(extra, false), Marked::Cancelled);
    assert_eq!(favor.slots_used(), MAX_FAVOR_SID_BASE_CNT - 1);
}

#[tokio::test]
async fn a_guest_list_never_becomes_flushable() {
    let mut favor = SectionFavor::anonymous();
    assert!(!favor.flushable());
    favor.set(4, true);
    assert!(!favor.flushable());
    assert_eq!(favor.pending(), 1);
}

#[tokio::test]
async fn a_phpbb_session_keeps_section_favorites_locally() {
    // No worker save exists for section favorites, and C loads none for phpbb; the toggle
    // still takes effect for this session's screen.
    let config = crate::config::Config::default();
    let db = Db::detached(&config.db);
    let client = crate::phpbb::client::PhpbbClient::create("php", "", "").unwrap();
    let mut favor = SectionFavor::anonymous();
    assert_eq!(
        favor
            .mark(LogBackend::Phpbb(&client), 3, true)
            .await
            .unwrap(),
        Marked::Pending
    );
    assert!(favor.is_favor(3));
    // A detached Db would fail on a flush; a non-full guest toggle never reaches it.
    assert_eq!(
        favor.mark(LogBackend::Db(&db), 4, true).await.unwrap(),
        Marked::Pending
    );
}

/// Opt-in check of the two statements this module issues, against the live database:
/// `LBBS_REF_CONF=<C tree>/conf/bbsd.conf cargo test --lib -- --ignored`.
#[tokio::test]
#[ignore = "needs the live board database and LBBS_REF_CONF"]
async fn live_flush_writes_both_directions() {
    let path = std::env::var("LBBS_REF_CONF").expect("set LBBS_REF_CONF to conf/bbsd.conf");
    let text = std::fs::read_to_string(path).unwrap();
    let (config, _warnings) = crate::config::parse(&text);
    let db = Db::connect(&config.db).await.unwrap();

    let max_uid: i32 = sqlx::query("SELECT COALESCE(MAX(UID), 0) FROM user_pubinfo")
        .fetch_one(db.pool())
        .await
        .unwrap()
        .try_get(0)
        .unwrap();
    let uid = max_uid + 1;

    let mut favor = SectionFavor::from_base(uid, Vec::new());
    for sid in 1..=5 {
        assert_eq!(favor.set(sid, true), Marked::Pending);
    }
    assert_eq!(favor.save_inc(&db).await.unwrap(), (5, 0));

    let loaded = SectionFavor::load(&db, uid).await.unwrap();
    assert!(loaded.is_favor(1));
    assert!(loaded.is_favor(5));
    assert_eq!(loaded.slots_used(), 5);

    favor = loaded;
    assert_eq!(favor.set(2, false), Marked::Pending);
    assert_eq!(favor.save_inc(&db).await.unwrap(), (0, 1));

    let mut reloaded = SectionFavor::load(&db, uid).await.unwrap();
    assert!(!reloaded.is_favor(2));
    assert!(reloaded.is_favor(3));
    assert_eq!(reloaded.slots_used(), 4);

    reloaded.merge_inc();
    assert_eq!(reloaded.pending(), 0);

    sqlx::query("DELETE FROM section_favorite WHERE UID = ?")
        .bind(uid)
        .execute(db.pool())
        .await
        .unwrap();
    assert!(SectionFavor::load(&db, uid).await.unwrap().is_empty());
}
