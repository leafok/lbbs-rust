/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Tests for the pure helpers of [`crate::mail`]: labels, list rows and the rendered letter.

use super::*;

fn item(mid: i32, subject: &str, preview: &str) -> Item {
    Item {
        mid,
        other_uid: 2,
        subject: subject.to_string(),
        preview: preview.to_string(),
        send_dt: 1_700_000_000,
        send_ip: "10.0.0.5".to_string(),
        is_new: true,
        other_username: "alice".to_string(),
        other_nickname: "Alice".to_string(),
        article_aid: 0,
        article_sname: String::new(),
    }
}

#[test]
fn user_label_names_the_account_and_optional_nickname() {
    assert_eq!(user_label("alice", "Alice"), "alice (Alice)");
    assert_eq!(user_label("alice", ""), "alice");
    assert_eq!(user_label("", ""), "已升天用户");
    assert_eq!(user_label("", "Ghost"), "已升天用户 (Ghost)");
}

#[test]
fn preview_flattens_newlines() {
    let preview = prepare_preview("first line\nsecond line\n\nfourth", 80, false);
    assert_eq!(preview, "first line second line  fourth");
}

#[test]
fn title_marks_a_letter_and_cuts_with_an_ellipsis() {
    assert_eq!(format_title("hello", "ignored", 20, false), "● hello");
    assert_eq!(
        format_title("", "body text", 20, false),
        "● body text",
        "an empty subject falls back to the preview"
    );

    let cut = format_title("abcdefghijklmnopqrstuvwxyz", "", 10, false);
    assert!(cut.starts_with("● "), "{cut}");
    assert!(cut.ends_with("……"), "{cut}");
    assert!(
        crate::text::display_width(cut.as_bytes(), true, false) as i64 <= 10,
        "{cut}"
    );
}

#[test]
fn row_line_shows_the_unread_flag_and_rewrites_reply_titles() {
    let now = 1_700_000_100;
    let mut letter = item(5, "Re: Re: 讨论", "preview");
    letter.is_new = false;

    let line = row_line(1, &letter, MailBox::Inbox, false, 12, 30, false, now);
    assert!(line.starts_with("        1\x1b[m   alice"), "{line}");
    assert!(
        line.contains("● Re: Re: 讨论"),
        "inbox keeps the subject: {line}"
    );

    // Only the reply box folds the repeated prefix.
    let reply = row_line(1, &letter, MailBox::Reply, false, 12, 30, false, now);
    assert!(reply.contains('N'), "unread flag: {reply}");
    assert!(reply.contains("● Re: ... 讨论"), "{reply}");
}

#[test]
fn row_line_replaces_a_missing_name_with_the_ghost_label() {
    let now = 1_700_000_100;
    let mut letter = item(5, "hi", "preview");
    letter.other_username.clear();
    letter.other_nickname.clear();
    letter.send_dt = 0;

    let line = row_line(7, &letter, MailBox::Sent, true, 12, 30, false, now);
    assert!(line.contains("已升天用户"), "{line}");
    // A letter with no send time shows no date at all.
    assert!(!line.contains("UTC"), "{line}");
}

#[test]
fn send_time_prints_a_colon_offset() {
    let moment = chrono::Local
        .timestamp_opt(1_700_000_000, 0)
        .single()
        .unwrap();
    let expected = format!(
        "{} (UTC {})",
        moment.format("%Y-%m-%d %H:%M:%S"),
        crate::text::tz_colon(&moment.format("%z").to_string())
    );
    assert_eq!(send_time(1_700_000_000), expected);
    assert_eq!(send_time(i64::MAX), "", "an unrepresentable time is empty");
}

#[tokio::test]
async fn render_message_builds_header_body_and_footer() {
    let session = crate::session::offline_session();
    let mut msg = Message {
        mid: 7,
        to_uid: 1,
        subject: "问候".to_string(),
        content: "你好[article 12]看看[/article]".to_string(),
        send_dt: 1_700_000_000,
        send_ip: "10.0.0.5".to_string(),
        is_new: true,
        from_username: "alice".to_string(),
        from_nickname: "Alice".to_string(),
        to_username: "bob".to_string(),
        to_nickname: String::new(),
    };

    let (buf, lines) = render_message(&msg, &session, 80, false).expect("message renders");
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains("发件人: alice (Alice)\n"), "{text}");
    assert!(text.contains("收件人: bob\n"), "{text}");
    assert!(text.contains("标  题: 问候\n"), "{text}");
    assert!(text.contains("来  源: 10.0.0.5\n\n"), "{text}");
    assert!(text.contains("你好看看（文章: 12）"), "{text}");
    assert!(text.contains("※ 来源: www.bbs.test"), "{text}");
    assert!(text.contains("[FROM: 10.0.0.5]"), "{text}");
    assert!(
        text.contains(FOOTER_COLORS[0]),
        "mid 7 wraps to colour 0: {text}"
    );
    assert!(lines.count() > 0);

    // An empty subject is shown as [无], an unset time leaves its row empty, and a negative
    // mid still picks colour 0.
    msg.subject.clear();
    msg.mid = -1;
    msg.send_dt = 0;
    let (buf, _) = render_message(&msg, &session, 80, false).expect("message renders");
    let text = String::from_utf8_lossy(&buf);
    assert!(text.contains("标  题: [无]\n"), "{text}");
    assert!(text.contains("发送于: \n"), "{text}");
    assert!(text.contains(FOOTER_COLORS[0]), "{text}");
}

#[test]
fn compose_trim_only_strips_ascii_spaces() {
    assert_eq!(trim_spaces(b"  hi \t "), b"hi \t");
    assert_eq!(trim_spaces(b"   "), b"");
    assert_eq!(trim_spaces(b""), b"");
    assert_eq!(trim_spaces("　x　".as_bytes()), "　x　".as_bytes());
}

#[test]
fn titles_and_columns_match_the_three_boxes() {
    assert_eq!(box_title(MailBox::Inbox), "[收件箱]");
    assert_eq!(box_title(MailBox::Sent), "[发件箱]");
    assert_eq!(box_title(MailBox::Reply), "[回复我的文章]");
    assert!(column_title(MailBox::Inbox, false).contains("发 信 者"));
    assert!(column_title(MailBox::Inbox, true).contains("发信者昵称"));
    assert!(column_title(MailBox::Sent, false).contains("收 信 者"));
    assert!(column_title(MailBox::Sent, true).contains("收信者昵称"));
    assert!(column_title(MailBox::Reply, false).contains("发 布 者"));
    assert!(column_title(MailBox::Reply, true).contains("发布者昵称"));
}
