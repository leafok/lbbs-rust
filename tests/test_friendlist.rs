/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

use std::time::Duration;

use crate::db::{OnlineRow, UserRow};
use crate::friendlog::FriendLog;
use crate::roster::{OnlineList, Roster};
use crate::term::{ByteIo, Pipe};

fn user_row(uid: i32, username: &str) -> UserRow {
    UserRow {
        uid,
        username: username.to_owned(),
        nickname: Some(format!("nick{uid}")),
        gender: "M".to_owned(),
        gender_pub: true,
        life: 100,
        exp: Some(1000),
        visit_count: 7,
        signup_dt: None,
        last_login_dt: Some(0),
        last_logout_dt: Some(0),
        birthday: None,
        introduction: None,
    }
}

fn online_row(sid: &str, uid: i32, action: &str) -> OnlineRow {
    OnlineRow {
        sid: sid.to_owned(),
        uid,
        ip: "202.38.64.1".to_owned(),
        current_action: action.to_owned(),
        login_tm: 0,
        last_tm: Some(0),
    }
}

#[tokio::test]
async fn the_friend_page_lists_the_saved_friends() {
    let roster = Roster::load(&[
        user_row(1, "alice"),
        user_row(2, "bob"),
        user_row(3, "carol"),
    ]);
    let online = OnlineList::load(&[online_row("s1", 2, "MENU")], &roster);
    let mut session = crate::session::offline_session();
    session.uid = 1;
    session.privs.uid = 1;
    session.state.publish_roster(roster);
    session.state.publish_online(online);
    session.friend = FriendLog::from_base(1, vec![2, 3]);

    let (mut client, server) = Pipe::new();
    let mut term = crate::term::Terminal::new(ByteIo::Pipe(server));
    client.push(b"\x1b");
    tokio::time::timeout(
        Duration::from_secs(5),
        user_friend_display(&mut term, &mut session),
    )
    .await
    .expect("the friend list ends on its keys");

    let screen = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(screen.contains("[我的好友]"), "{screen}");
    assert!(screen.contains("bob"), "{screen}");
    assert!(screen.contains("carol"), "{screen}");
    assert!(
        screen.contains("查找[\x1b[1;32m/\x1b[0;37m]"),
        "the friend list is searchable since v1.16: {screen}"
    );
    assert!(screen.contains("寄信[\x1b[1;32mm\x1b[0;37m]"), "{screen}");
    assert!(screen.contains("加,减朋友["), "{screen}");
    assert!(screen.contains("菜单选择"), "bob's activity: {screen}");
}

#[tokio::test]
async fn an_empty_friend_list_is_page_one_of_one() {
    let mut session = crate::session::offline_session();
    session.uid = 1;
    session.privs.uid = 1;
    session.state.publish_roster(Roster::default());
    session.state.publish_online(OnlineList::default());
    session.friend = FriendLog::from_base(1, vec![]);

    let (mut client, server) = Pipe::new();
    let mut term = crate::term::Terminal::new(ByteIo::Pipe(server));
    client.push(b"\x1b");
    tokio::time::timeout(
        Duration::from_secs(5),
        user_friend_display(&mut term, &mut session),
    )
    .await
    .expect("the empty list ends on Escape");
    let screen = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(
        screen.contains("[第\x1b[36m1\x1b[33m/\x1b[36m1\x1b[33m页]"),
        "{screen}"
    );
}
