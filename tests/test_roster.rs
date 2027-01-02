/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

/// BBS_user_limit_per_page, the grid the C screens used before the page became a window.
const USER_LIMIT_PER_PAGE: i32 = 20;

fn user_row(uid: i32, username: &str) -> UserRow {
    UserRow {
        uid,
        username: username.to_owned(),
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
        introduction: Some("简介".to_owned()),
    }
}

fn online_row(sid: &str, uid: i32, action: &str) -> OnlineRow {
    OnlineRow {
        sid: sid.to_owned(),
        uid,
        ip: "10.0.0.1".to_owned(),
        current_action: action.to_owned(),
        login_tm: 1000,
        last_tm: Some(2000),
    }
}

fn roster() -> Roster {
    // From v1.15.0 the pool sorts the rows itself by `(strcasecmp(username), uid)`
    // (`user_list.c:489`), so the order the query answered in no longer matters. Deliberately
    // unsorted here to show it.
    Roster::load(&[
        user_row(20, "bob"),
        user_row(11, "anna"),
        user_row(30, "amy"),
        user_row(12, "annabelle"),
        user_row(10, "Ann"),
    ])
}

/// The load debug line counts the rows the query answered (`backend_leafok_user_list.c:116`,
/// before the publish), and `user_list_prepare` (`user_list.c:447-484`) compacts the rows without
/// a usable `UID` out of the pool. The old `Rebuild index of N users, last_uid=N` line is gone in
/// v1.15.0. Both lines are `log_debug()`, which is the error stream here.
#[test]
fn the_load_counts_what_it_fetched_and_drops_rows_without_a_uid() {
    let (common, error) = crate::log::captured(|| {
        let roster = Roster::load(&[
            user_row(0, "ghost"),
            user_row(30, "amy"),
            user_row(-5, "void"),
            user_row(10, "Ann"),
            user_row(11, "anna"),
            user_row(12, "annabelle"),
            user_row(20, "bob"),
        ]);
        assert_eq!(roster.count(), 5, "the two unusable rows are compacted out");
    });

    assert!(error.contains("Loaded 7 users\n"), "{error}");
    assert!(!error.contains("Rebuild index"), "{error}");
    assert_eq!(common, "", "{common}");
}

/// `user_info_username_comp` (`user_list.c:407-426`): names collide case-insensitively and the
/// `uid` breaks the tie; `id` is then the position in that order (`user_list.c:489-501`).
#[test]
fn same_name_rows_sort_by_uid_and_are_renumbered_by_position() {
    let roster = Roster::load(&[
        user_row(70, "Bob"),
        user_row(9, "ann"),
        user_row(4, "ANN"),
        user_row(3, "ann"),
    ]);
    assert_eq!(
        roster
            .page(0, USER_LIMIT_PER_PAGE)
            .unwrap()
            .iter()
            .map(|u| (u.username.as_str(), u.uid, u.id))
            .collect::<Vec<_>>(),
        vec![("ann", 3, 0), ("ANN", 4, 1), ("ann", 9, 2), ("Bob", 70, 3)]
    );
}

#[test]
fn the_roster_is_ordered_by_username_and_indexed_by_uid() {
    let roster = roster();
    assert_eq!(roster.count(), 5);
    assert_eq!(roster.page_count(USER_LIMIT_PER_PAGE), 1);
    assert_eq!(
        roster
            .page(0, USER_LIMIT_PER_PAGE)
            .unwrap()
            .iter()
            .map(|u| u.username.as_str())
            .collect::<Vec<_>>(),
        vec!["amy", "Ann", "anna", "annabelle", "bob"]
    );
    // `id` is the position in that order, `uid` the database key.
    assert_eq!(roster.by_id(0).unwrap().uid, 30);
    assert_eq!(roster.by_uid(20).unwrap().username, "bob");
    assert_eq!(roster.by_uid(11).unwrap().id, 2);
    assert_eq!(roster.by_uid(999), None);
    assert_eq!(roster.by_id(999), None);
    assert_eq!(roster.by_id(-1), None);
    assert_eq!(roster.by_uid(11).unwrap().intro, "简介");
}

#[test]
fn a_username_prefix_search_ignores_case_and_respects_the_limit() {
    let roster = roster();
    let found = roster.by_username_prefix("ANN", 10);
    assert_eq!(
        found
            .iter()
            .map(|u| u.username.as_str())
            .collect::<Vec<_>>(),
        vec!["Ann", "anna", "annabelle"]
    );
    assert_eq!(roster.by_username_prefix("ann", 2).len(), 2);
    assert!(roster.by_username_prefix("zoe", 10).is_empty());
    assert!(roster.by_username_prefix("", 10).is_empty());
    // A prefix longer than a name cannot match it, which is what the NUL that
    // `strncasecmp` compares gives the C original.
    assert!(roster.by_username_prefix("anna-b", 10).is_empty());
}

#[test]
fn paging_stops_past_the_last_page() {
    let rows: Vec<UserRow> = (0..21)
        .map(|i| user_row(i + 1, &format!("user{i:03}")))
        .collect();
    let roster = Roster::load(&rows);
    assert_eq!(roster.page_count(USER_LIMIT_PER_PAGE), 2);
    assert_eq!(roster.page(0, USER_LIMIT_PER_PAGE).unwrap().len(), 20);
    assert_eq!(roster.page(1, USER_LIMIT_PER_PAGE).unwrap().len(), 1);
    assert_eq!(roster.page(2, USER_LIMIT_PER_PAGE), None);
    assert_eq!(roster.page(-1, USER_LIMIT_PER_PAGE), None);
}

/// `query_user_list` / `query_user_online_list` take the page size from the window:
/// `MIN(page_size, count - page_id * page_size)` rows, out of a `(count + page_size - 1) /
/// page_size` page count.
#[test]
fn a_page_is_as_tall_as_the_window_it_is_drawn_in() {
    let rows: Vec<UserRow> = (0..45)
        .map(|i| user_row(i + 1, &format!("user{i:03}")))
        .collect();
    let roster = Roster::load(&rows);
    // A 30-row window lists 26 users a page.
    assert_eq!(roster.page_count(26), 2);
    let first = roster.page(0, 26).expect("page 0");
    assert_eq!(first.len(), 26);
    assert_eq!(first[25].username, "user025");
    let second = roster.page(1, 26).expect("page 1");
    assert_eq!(second.len(), 19);
    assert_eq!(second[0].username, "user026");
    assert_eq!(roster.page(2, 26), None);
    // A page size the C parameter test refuses is read as no rows at all.
    assert_eq!(roster.page(0, 0), None);

    let online_rows: Vec<OnlineRow> = (0..30)
        .map(|i| online_row(&format!("s{i}"), i + 1, "MENU"))
        .collect();
    let online = OnlineList::load(&online_rows, &roster);
    assert_eq!(online.page_count(26), 2);
    assert_eq!(online.page(0, 26).expect("page 0").len(), 26);
    assert_eq!(online.page(1, 26).expect("page 1").len(), 4);
    assert_eq!(online.page(2, 26), None);
}

#[test]
fn the_online_list_counts_guests_and_keeps_sessions_with_unknown_actions() {
    let roster = roster();
    let rows = vec![
        online_row("Telnet_Process_1", 0, "MENU"),
        online_row("Telnet_Process_2", 10, "VIEW_ARTICLE"),
        online_row("Telnet_Process_3", 11, "NOT_AN_ACTION"),
        online_row("Telnet_Process_4", 12, ""),
        online_row("Telnet_Process_5", 777, "MENU"),
    ];
    let (common, error) = crate::log::captured(|| {
        let online = OnlineList::load(&rows, &roster);

        let (users, guests) = online.counts();
        assert_eq!((users, guests), (3, 1));
        assert_eq!(
            online
                .users
                .iter()
                .map(|u| u.session_id.as_str())
                .collect::<Vec<_>>(),
            vec!["Telnet_Process_2", "Telnet_Process_3", "Telnet_Process_4"]
        );
        assert_eq!(online.users[0].user.username, "Ann");
        assert_eq!(online.users[0].current_action_title, Some("阅读文章"));
        // `a0b6199`: an action missing from the dictionary (a section name) keeps its row with
        // a NULL title, and the screens print the raw action instead.
        assert_eq!(online.users[1].current_action, "NOT_AN_ACTION");
        assert_eq!(online.users[1].current_action_title, None);
        // A session that has not chosen an action yet is listed with an empty label, which is
        // what `current_action_title = ""` means in the pool.
        assert_eq!(online.users[2].current_action_title, Some(""));
        assert_eq!(online.users[2].last_tm, 2000);
        assert_eq!(
            online.users[1].id, 1,
            "ids are renumbered after a missing user"
        );
    });

    // `backend_leafok_user_list.c:194-197` is the missing-roster-row log; an unknown action no
    // longer logs or drops anything.
    assert!(
        !error.contains("NOT_AN_ACTION"),
        "unknown actions are silent: {error}"
    );
    assert!(
        error.contains("query_user_info_by_uid(777) error\n"),
        "{error}"
    );
    assert_eq!(common, "", "{common}");
}

/// `backend_leafok_user_list.c:186-192`: the online cap logs once, the rows past it are skipped
/// rather than ending the pass — a guest behind the wall is still counted — while the roster
/// load's `:71-75` breaks out of the fetch entirely.
#[test]
fn the_online_cap_skips_later_users_but_the_roster_cap_stops_the_fetch() {
    let roster_one = Roster::load(&[user_row(10, "amy")]);
    let mut rows: Vec<OnlineRow> = (0..MAX_USER_ONLINE_COUNT + 5)
        .map(|i| online_row(&format!("Telnet_Process_{i}"), 10, "MENU"))
        .collect();
    rows.push(online_row("Telnet_Process_guest", 0, "MENU"));
    let (common, error) = crate::log::captured(|| {
        let online = OnlineList::load(&rows, &roster_one);
        assert_eq!(
            online.counts(),
            (MAX_USER_ONLINE_COUNT as i32, 1),
            "the over-cap rows are skipped and the later guest still counts"
        );
    });
    assert_eq!(
        error
            .matches("Too many online users, exceed limit 10000")
            .count(),
        1,
        "{error}"
    );
    assert_eq!(common, "", "{common}");

    let too_many: Vec<UserRow> = (0..MAX_USER_COUNT + 1)
        .map(|i| user_row(i as i32 + 1, &format!("user{i}")))
        .collect();
    let (common, error) = crate::log::captured(|| {
        let roster = Roster::load(&too_many);
        assert_eq!(roster.count() as usize, MAX_USER_COUNT);
    });
    assert!(
        error.contains("Too many users, exceed limit 100000\n"),
        "{error}"
    );
    assert_eq!(common, "", "{common}");
}

#[test]
fn sessions_of_pages_from_a_table_index_not_a_run_offset() {
    let roster = roster();
    let rows = vec![
        online_row("Telnet_Process_a", 10, "MENU"),
        online_row("Telnet_Process_b", 11, "MENU"),
        online_row("Telnet_Process_c", 11, "USER_ONLINE"),
    ];
    let online = OnlineList::load(&rows, &roster);

    // uid 11's run happens to begin at table index 1, so `start_id` 1 is its whole run: C
    // restarts its second search at `start_id` and the search lands on the user's first row.
    assert_eq!(online.sessions_of(11, 0, 10).len(), 2);
    let whole = online.sessions_of(11, 1, 10);
    assert_eq!(whole.len(), 2);
    assert_eq!(whole[0].session_id, "Telnet_Process_b");
    // One index further into the table is one of this user's own sessions dropped, because the
    // copy loop starts where the search left off.
    let paged = online.sessions_of(11, 2, 10);
    assert_eq!(paged.len(), 1);
    assert_eq!(paged[0].session_id, "Telnet_Process_c");
    // An index onto another user's row, or past the table, finds nothing.
    assert!(online.sessions_of(10, 1, 10).is_empty());
    assert!(online.sessions_of(11, 3, 10).is_empty());
}

#[test]
fn online_sessions_of_a_user_are_paged_by_index() {
    let roster = roster();
    let rows = vec![
        online_row("Telnet_Process_a", 10, "MENU"),
        online_row("Telnet_Process_b", 20, "MENU"),
        online_row("Telnet_Process_c", 10, "USER_ONLINE"),
    ];
    let online = OnlineList::load(&rows, &roster);

    let both = online.sessions_of(10, 0, 10);
    assert_eq!(both.len(), 2);
    assert_eq!(both[1].session_id, "Telnet_Process_c");
    // `start_id` is an index into the uid-ordered sessions, not a skip count: index 1 is
    // the second session of uid 10, index 2 belongs to uid 20 and so finds nothing.
    assert_eq!(online.sessions_of(10, 1, 10).len(), 1);
    assert!(online.sessions_of(10, 2, 10).is_empty());
    assert_eq!(online.sessions_of(10, 0, 1).len(), 1);
    assert!(online.sessions_of(30, 0, 10).is_empty());
    assert!(online.sessions_of(10, 9, 10).is_empty());
    assert_eq!(online.page_count(USER_LIMIT_PER_PAGE), 1);
    assert_eq!(online.page(0, USER_LIMIT_PER_PAGE).unwrap().len(), 3);
}

#[test]
fn action_title_maps_the_codes_the_web_side_writes() {
    assert_eq!(action_title("VIEW_ARTICLE"), Some("阅读文章"));
    assert_eq!(action_title("LOGIN"), Some("进入大厅"));
    assert_eq!(action_title(""), None);
    assert_eq!(action_title("view_article"), None);
}

#[test]
fn the_stat_map_counts_visible_articles_of_users_it_loaded() {
    let articles = vec![
        Article {
            aid: 100,
            sid: 1,
            uid: 1,
            visible: true,
            ..Article::default()
        },
        Article {
            aid: 101,
            sid: 1,
            uid: 1,
            visible: false,
            ..Article::default()
        },
        Article {
            aid: 102,
            sid: 1,
            uid: 5,
            visible: true,
            ..Article::default()
        },
    ];
    let first = Roster::load(&[user_row(1, "ann"), user_row(2, "bob"), user_row(3, "cy")]);
    let extended_roster = Roster::load(&[
        user_row(1, "ann"),
        user_row(2, "bob"),
        user_row(3, "cy"),
        user_row(5, "dee"),
    ]);

    let mut stats = UserStatMap::new();
    // `uid = 5` is not in the map yet, which is the C `last_uid` guard.
    stats.update(&first, &articles);
    assert_eq!(stats.article_count(1), Some(1));
    assert_eq!(stats.article_count(2), Some(0));
    assert_eq!(stats.article_count(5), None);

    // The watermark means a second pass only sees the users and articles added since.
    stats.update(&extended_roster, &articles);
    assert_eq!(stats.article_count(5), Some(0));
    let mut extended = articles.clone();
    extended.push(Article {
        aid: 103,
        sid: 1,
        uid: 5,
        visible: true,
        ..Article::default()
    });
    stats.update(&extended_roster, &extended);
    assert_eq!(stats.article_count(5), Some(1));
    assert_eq!(stats.covered_users(), 4);

    stats.article_cnt_inc(1, -1);
    assert_eq!(stats.article_count(1), Some(0));
    assert!(!stats.article_cnt_inc(99, 1));
}

#[test]
fn a_reload_does_not_recount_the_users_already_covered() {
    // The regression: `update_stats` used to hand the whole roster over every tick, which
    // appended ids below `last_uid` and broke the sorted table the lookups assume.
    let all = roster();
    let articles = vec![Article {
        aid: 7,
        sid: 1,
        uid: 30,
        visible: true,
        ..Article::default()
    }];

    let mut stats = UserStatMap::new();
    for _ in 0..3 {
        stats.update(&all, &articles);
    }
    assert_eq!(stats.covered_users(), 5);
    assert_eq!(stats.article_count(30), Some(1));
}

#[test]
fn uid_list_resumes_where_the_last_pass_stopped() {
    let roster = roster();
    assert_eq!(roster.uid_list_from(1, 10), vec![10, 11, 12, 20, 30]);
    assert_eq!(roster.uid_list_from(12, 2), vec![12, 20]);
    assert!(roster.uid_list_from(31, 10).is_empty());
}

/// `user_stat.c:54-64`: the watermark moves with the users a pass actually loaded, and with
/// none when it loaded none. The line `8e02db3` replaced ran even for `i == 0`, reading
/// `uid_list[-1]` — four bytes below the array — and publishing whatever was there.
#[test]
fn an_empty_window_leaves_the_watermark_where_it_was() {
    let nobody = Roster::load(&[]);
    let mut stats = UserStatMap::new();
    stats.update(&nobody, &[]);
    assert_eq!(
        stats.last_uid, -1,
        "a pass that loaded no user publishes no uid"
    );
    assert_eq!(stats.next_uid(), 0, "and asks for the same window again");

    stats.update(&roster(), &[]);
    let seen = stats.last_uid;
    assert_eq!(seen, 30);

    stats.update(&nobody, &[]);
    assert_eq!(stats.last_uid, seen, "and an empty pass cannot move it");
    assert_eq!(stats.next_uid(), seen + 1);
}

/// The map `build_map` (`tests/test_user_stat.c:65-79`) seeds: uids 1, 2, 3 and 5
/// with counts 0, 5, 0 and 7, so uid 4 is the gap, uid 5 the last entry and two stored users
/// read as zero.
fn build_map(last_uid: i32, last_article_index: i32) -> UserStatMap {
    UserStatMap {
        stats: vec![(1, 0), (2, 5), (3, 0), (5, 7)],
        last_uid,
        last_article_index,
    }
}

/// `test_lookup` (`test_user_stat.c:112-158`), whose stated point is that reading a count
/// must not depend on where the search settles: the two zero counts are found, and every
/// neighbour of a stored uid — below the first, in the gap, after the last, far above, and
/// the negative — reports no record rather than the slot next to it.
#[test]
fn the_reference_lookup_table() {
    let stats = build_map(100, -1);
    assert_eq!(
        UserStatMap::new().covered_users(),
        0,
        "user_stat_map_init: user_count"
    );
    assert_eq!(UserStatMap::new().last_uid, -1, "map_init: last_uid");
    assert_eq!(
        UserStatMap::new().last_article_index,
        -1,
        "map_init: last_article_index"
    );

    for (uid, want) in [(1, Some(0)), (2, Some(5)), (3, Some(0)), (5, Some(7))] {
        assert_eq!(stats.article_count(uid), want, "the count of uid {uid}");
    }
    for uid in [0, 4, 6, 1_000_000, -1] {
        assert_eq!(stats.article_count(uid), None, "no record for uid {uid}");
    }

    // A single entry is both the first and the last of the list.
    let only_one = UserStatMap {
        stats: vec![(1, 0)],
        ..build_map(100, -1)
    };
    assert_eq!(only_one.article_count(1), Some(0), "get of a single entry");
    assert_eq!(only_one.article_count(2), None, "get past a single entry");
    assert_eq!(
        only_one.article_count(3),
        None,
        "get far past a single entry"
    );

    // Counting up follows the same search and reports a miss instead of writing one.
    let mut stats = build_map(100, -1);
    assert!(stats.article_cnt_inc(3, 1), "inc uid 3");
    assert!(stats.article_cnt_inc(3, 4), "inc uid 3 again");
    assert_eq!(stats.article_count(3), Some(5), "increments accumulate");
    assert!(stats.article_cnt_inc(1, -2), "inc uid 1 by a negative");
    assert_eq!(stats.article_count(1), Some(-2), "the count went negative");

    for uid in [4, 6, 0] {
        assert!(
            !stats.article_cnt_inc(uid, 1),
            "inc of the absent uid {uid}"
        );
    }
    assert_eq!(stats.covered_users(), 4, "an absent uid adds no entry");
    assert_eq!(
        stats.article_count(2),
        Some(5),
        "an absent uid left uid 2 alone"
    );
    assert_eq!(
        stats.article_count(5),
        Some(7),
        "an absent uid left uid 5 alone"
    );
}

/// `test_update_without_users` and `test_update_at_the_end`
/// (`test_user_stat.c:162-222`), over the same five articles the C file builds: uids
/// 1, 1, 2, 3, 4 of which the third is hidden. No user is ever loaded in a test run, so the
/// scan runs against a map the caller seeded and the watermarks have to stay where they are.
#[test]
fn the_reference_scan_table() {
    let article = |uid: i32, visible: bool| Article {
        aid: 0,
        sid: 1,
        uid,
        visible,
        ..Article::default()
    };
    let articles = vec![
        article(1, true),
        article(1, true),
        article(2, false),
        article(3, true),
        article(4, true),
    ];
    let nobody = Roster::load(&[]);

    let mut stats = build_map(100, -1);
    stats.update(&nobody, &articles);
    assert_eq!(stats.covered_users(), 4, "an empty pool keeps user_count");
    assert_eq!(stats.last_uid, 100, "an empty pool keeps last_uid");
    assert_eq!(
        stats.last_article_index, 4,
        "the cursor is the last article scanned"
    );
    assert_eq!(
        stats.article_count(1),
        Some(2),
        "both of uid 1's articles counted"
    );
    assert_eq!(
        stats.article_count(2),
        Some(5),
        "uid 2's only article is hidden"
    );
    assert_eq!(stats.article_count(3), Some(1), "uid 3 counted once");
    assert_eq!(
        stats.article_count(5),
        Some(7),
        "uid 5 has no article at all"
    );

    // A pass over no new article changes nothing.
    stats.update(&nobody, &articles);
    assert_eq!(stats.last_article_index, 4, "nothing new: cursor");
    assert_eq!(stats.article_count(1), Some(2), "nothing new: uid 1");
    assert_eq!(stats.article_count(3), Some(1), "nothing new: uid 3");

    // An author above `last_uid` waits for the pass that loads it.
    let mut stats = build_map(2, -1);
    stats.update(&nobody, &articles);
    assert_eq!(stats.last_uid, 2, "low last_uid: still nothing loaded");
    assert_eq!(
        stats.article_count(1),
        Some(2),
        "low last_uid: uid 1 is covered"
    );
    assert_eq!(
        stats.article_count(2),
        Some(5),
        "low last_uid: its only article is hidden"
    );
    assert_eq!(
        stats.article_count(3),
        Some(0),
        "low last_uid: uid 3 is above it, so its article is skipped"
    );
    assert_eq!(
        stats.article_count(5),
        Some(7),
        "low last_uid: uid 5 has no article"
    );

    // A map that already reached the end of the block recounts nothing.
    let mut stats = build_map(100, 4);
    stats.article_cnt_inc(1, 41);
    stats.update(&nobody, &articles);
    assert_eq!(
        stats.article_count(1),
        Some(41),
        "update at the end recounts nothing"
    );
    assert_eq!(
        stats.article_count(5),
        Some(7),
        "update at the end leaves the last entry"
    );
    assert_eq!(stats.last_uid, 100, "update at the end: last_uid");
    assert_eq!(stats.last_article_index, 4, "update at the end: cursor");
}

/// `query_user_list_by_prefix` (`user_list.c:1246-1382`, v1.16): the matching run is paged
/// with the same window arithmetic as the full list.
#[test]
fn prefix_paging_windows_the_matching_run() {
    let roster = roster();
    // `ann` matches Ann, anna and annabelle, in roster (case-insensitive) order.
    assert_eq!(roster.page_count_by_prefix("ann", 2), 2);
    let page0 = roster.page_by_prefix("ann", 0, 2).expect("page 0");
    assert_eq!(
        page0.iter().map(|u| u.uid).collect::<Vec<_>>(),
        vec![10, 11]
    );
    let page1 = roster.page_by_prefix("ann", 1, 2).expect("page 1");
    assert_eq!(page1.iter().map(|u| u.uid).collect::<Vec<_>>(), vec![12]);
    assert!(roster.page_by_prefix("ann", 2, 2).is_none());
    assert!(roster.page_by_prefix("zzz", 0, 2).is_none());
    assert_eq!(roster.page_count_by_prefix("zzz", 2), 0);
    assert!(roster.page_by_prefix("", 0, 2).is_none());
    assert_eq!(roster.page_count_by_prefix("", 2), 0);
    assert!(roster.page_by_prefix("ann", 0, 0).is_none());
}

/// `username_starts_with` (`strncasecmp(name, prefix, strlen(prefix)) == 0`): a name shorter
/// than the prefix never matches, while a longer name matches case-insensitively.
#[test]
fn the_username_prefix_test_compares_like_strncasecmp() {
    assert!(username_starts_with("annabelle", "ANN"));
    assert!(username_starts_with("Ann", "ann"));
    assert!(!username_starts_with("an", "ann"));
    assert!(!username_starts_with("bob", "ann"));
}

/// `query_user_online_list_by_prefix` (`user_list.c:1384-1464`, v1.16): the online table is
/// unsorted, so each page walks the rows in stored order and counts the matches.
#[test]
fn online_prefix_paging_filters_in_table_order() {
    let roster = roster();
    let online = OnlineList::load(
        &[
            online_row("s1", 30, "MENU"),
            online_row("s2", 10, "MENU"),
            online_row("s3", 20, "MENU"),
        ],
        &roster,
    );
    assert_eq!(online.page_count_by_prefix("a", 1), 2);
    let page0 = online.page_by_prefix("a", 0, 1).expect("page 0");
    assert_eq!(page0.len(), 1);
    assert_eq!(page0[0].user.uid, 30);
    let page1 = online.page_by_prefix("a", 1, 1).expect("page 1");
    assert_eq!(page1[0].user.uid, 10);
    assert!(online.page_by_prefix("a", 2, 1).is_none());
    assert!(online.page_by_prefix("zzz", 0, 5).is_none());
    assert_eq!(online.page_count_by_prefix("zzz", 5), 0);
    assert!(online.page_by_prefix("", 0, 5).is_none());
}
