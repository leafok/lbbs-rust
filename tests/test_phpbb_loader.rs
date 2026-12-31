/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

fn category(id: i32, name: &str, title: &str) -> BackendBoard {
    BackendBoard {
        board_id: id,
        board_type: 0,
        name: name.to_string(),
        title: title.to_string(),
        ..BackendBoard::default()
    }
}

fn forum(
    id: i32,
    parent: i32,
    name: &str,
    title: &str,
    can_read: i32,
    can_post: i32,
    can_reply: i32,
    moderators: &[&str],
) -> BackendBoard {
    BackendBoard {
        board_id: id,
        parent_id: parent,
        board_type: 1,
        name: name.to_string(),
        title: title.to_string(),
        can_read,
        can_post,
        can_reply,
        moderators: moderators.iter().map(|s| s.to_string()).collect(),
        ..BackendBoard::default()
    }
}

/// `backend_phpbb_loader.c`: categories build the class table, forums become sections with
/// their loaded order, and a forum whose category record was never seen gets the fallback class.
#[test]
fn categories_and_forums_populate_classes_sections_and_order() {
    let mut board = Board::default();
    let mut ctx = SectionCtx::default();
    let records = vec![
        category(1, "Category", "Category Title"),
        forum(
            2,
            1,
            "Forum Two",
            "站长工作室",
            0,
            0,
            1,
            &["alice", "bob123456789012345", "张三李四王五"],
        ),
        forum(3, 0, "", "Fallback Title", 1, 1, 0, &[]),
        BackendBoard {
            board_id: 4,
            parent_id: 1,
            board_type: 2,
            name: "Link".to_string(),
            ..BackendBoard::default()
        },
    ];
    for b in &records {
        apply_board(&mut board, b, &mut ctx).unwrap();
    }
    assert_eq!(ctx.count, 2);
    assert!(board.section(4).is_none(), "a link is skipped");
    assert_eq!(
        board.classes,
        Vec::new(),
        "apply_board does not sync the pool"
    );

    let p2 = board.section(2).expect("forum 2");
    assert_eq!(p2.sname, "Forum Two");
    assert_eq!(p2.stitle, "站长工作室");
    assert_eq!(p2.class_id, 1);
    assert_eq!(p2.section_sort_order, 0);
    assert_eq!(p2.master_list, "alice bob123456789 张三李四 ");
    assert_eq!((p2.read_user_level, p2.write_user_level), (P_USER, 0));
    assert!(p2.enable);

    let p3 = board.section(3).expect("forum 3");
    assert_eq!(p3.sname, "f3", "blank forum name falls back to f<id>");
    assert_eq!(p3.stitle, "Fallback Title");
    assert_eq!(p3.class_id, 0);
    assert_eq!(p3.section_sort_order, 1);
    assert_eq!((p3.read_user_level, p3.write_user_level), (0, 0));
    assert_eq!(p3.master_list, "");

    assert_eq!(
        ctx.classes,
        vec![
            SectionClass {
                cid: 1,
                sort_order: 0,
                name: "Category".to_string(),
                title: "Category Title".to_string(),
            },
            SectionClass {
                cid: 0,
                sort_order: 1,
                name: "默认".to_string(),
                title: "默认".to_string(),
            },
        ]
    );
    assert!(ctx.need_reorder, "two sections were created");

    board.sync_classes(&ctx.classes, ctx.need_reorder).unwrap();
    assert_eq!(board.classes, ctx.classes);
    assert_eq!(
        board
            .order_indexes
            .iter()
            .map(|&i| board.sections[i].sid)
            .collect::<Vec<_>>(),
        vec![2, 3]
    );
}

/// The second pass compares against what the pool holds: unchanged keys skip the order rebuild,
/// and reordered forums get new sort keys and rebuild the display order.
#[test]
fn a_reordered_pass_rebuilds_the_order_and_an_unchanged_one_skips_it() {
    let mut board = Board::default();
    let cat = category(1, "Category", "Category Title");
    let f2 = forum(2, 1, "Forum Two", "Two", 1, 1, 1, &[]);
    let f3 = forum(3, 1, "Forum Three", "Three", 1, 1, 1, &[]);

    let mut ctx = SectionCtx::default();
    apply_board(&mut board, &cat, &mut ctx).unwrap();
    apply_board(&mut board, &f2, &mut ctx).unwrap();
    apply_board(&mut board, &f3, &mut ctx).unwrap();
    board.sync_classes(&ctx.classes, ctx.need_reorder).unwrap();
    assert_eq!(
        board
            .order_indexes
            .iter()
            .map(|&i| board.sections[i].sid)
            .collect::<Vec<_>>(),
        vec![2, 3]
    );

    // Same records in the same order: nothing moved, so the pass asks for no reorder.
    let mut ctx = SectionCtx::default();
    for b in [&cat, &f2, &f3] {
        apply_board(&mut board, b, &mut ctx).unwrap();
    }
    assert!(!ctx.need_reorder, "unchanged sort keys need no reorder");
    board.sync_classes(&ctx.classes, ctx.need_reorder).unwrap();
    assert_eq!(
        board
            .order_indexes
            .iter()
            .map(|&i| board.sections[i].sid)
            .collect::<Vec<_>>(),
        vec![2, 3]
    );

    // Forum 3 now precedes forum 2: its section sort becomes 0 and the order follows.
    let mut ctx = SectionCtx::default();
    for b in [&cat, &f3, &f2] {
        apply_board(&mut board, b, &mut ctx).unwrap();
    }
    assert!(ctx.need_reorder, "the section sort keys changed");
    assert_eq!(board.section(3).unwrap().section_sort_order, 0);
    assert_eq!(board.section(2).unwrap().section_sort_order, 1);
    board.sync_classes(&ctx.classes, ctx.need_reorder).unwrap();
    assert_eq!(
        board
            .order_indexes
            .iter()
            .map(|&i| board.sections[i].sid)
            .collect::<Vec<_>>(),
        vec![3, 2]
    );
}
