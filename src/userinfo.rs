/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! One user's profile screen, and the search that reaches it.
//!
//! Port of `src/user_info_display.c` (192 lines) and of `user_list_search`
//! (`src/user_list_display.c:393-419`), plus the attribute tables of `src/bbs.c` that the
//! profile is the only reader of: `astro_dates` `90-92` and `astro_names` `93-95`,
//! `BBS_user_level_points` `96-113` and `BBS_user_level_names` `115-132`, with the lookups
//! `get_astro_name` `136-148`, `get_user_level` `150-183` and `get_user_level_name`
//! `185-188`.
//!
//! Both screens are reached from the board list: `Ctrl-A` shows the author of the row under
//! the cursor (`section_list_display.c:1413-1439`) and `u` opens the search
//! (`section_list_display.c:1754-1761`), which ends in the same profile screen. Both are
//! reached from the two roster pages too, where the keys are `Enter` and `/` (or `s`)
//! ([`crate::userlist`]).
//!
//! The rest of `user_list_display.c` — 环顾四周 and the roster pages — is in
//! [`crate::userlist`]; their queries are in [`crate::roster`].
//!
//! # Deviations from C
//!
//! * C hands its callers a return code per failure (`-1` for a `NULL` row, `-2` for a lost
//!   user, `-3` for a failed profile screen) and both callers drop it: `user_list_search`'s
//!   value is discarded at `section_list_display.c:1782` and `user_info_display`'s at
//!   `1439-1441`, where only the `log_error` survives. The port returns nothing and logs in
//!   place. The `NULL` row is a `&UserInfo` here, so that branch has no input.
//! * `query_user_info_by_uid` copies the introduction into the caller's
//!   `char user_intro[BBS_user_intro_max_len + 1]` and points `USER_INFO::intro` at it, so
//!   `user_list_search` runs a second query after the prefix search to get one
//!   (`user_list_display.c:407-411`). [`crate::roster::UserInfo`] carries `intro` with the row,
//!   so the second query — and the `-2` for a user who vanished between the two — has no
//!   counterpart. Likewise `query_user_online_info_by_uid`'s `-2`/`-1`, which are the shared
//!   memory lock: [`crate::state::AppState::online`] is an `Arc` a reader cannot fail to take.
//! * `search_select` is the v1.16 live prefix picker (`user_list_display.c:254-390`): each
//!   key updates the match grid through `str_input_ex`'s callback and the search ends when the
//!   callback answers 0. A timeout or lost client is C's `-1` without a stale re-query, because
//!   the port's callback API returns `None` straight out of the input loop.
//! * The offset count `USER_INFO_MAX_LINE = BBS_user_intro_max_line + 9`
//!   (`user_info_display.c:33`) names it after the array that holds it — the nineteen
//!   slots of `:62` and the `MIN(screen_rows - 1, USER_INFO_MAX_LINE)` of `:185` are one
//!   constant since `9e1eff6`.
//!   [`crate::text::Wrapped`] grows, so the port keeps only the eighteen display lines that
//!   count asks for.
//! * `get_user_level`'s binary search and backward scan together give the largest index
//!   whose threshold the point has reached, because `BBS_user_level_points[0]` is `INT_MIN`.
//!   That is what the port computes, and it is why `get_user_level_name`'s unchecked array
//!   index (`bbs.c:190`) is in range here without a test.
//! * `lml_render` can fail with `!lml_ready` (`lml.c:285`, `:317-321`); the port's render cannot, and
//!   C's `intro_len > 0` test is `!intro.is_empty()`.
//! * Timestamps follow the rest of the port: `localtime_r` is `chrono::Local`, so the
//!   `user_info.user_tz` a user sets is recorded but not applied. A timestamp outside the
//!   zone's range is read as the epoch; C leaves the `struct tm` uninitialised.
//! * `user_info_f` is one `snprintf` into `char[USER_INFO_MAX_LEN]`, so the port builds the
//!   same bytes and cuts them at 8191 — the bound is out of reach (a 4096-byte introduction
//!   plus the header and ten action brackets does not fill it), and the buffer is a `Vec<u8>`
//!   rather than a `String` because a cut there would land inside a colour sequence or a
//!   UTF-8 character.

use chrono::{Datelike, TimeZone};

use crate::ipmask;
use crate::lml;
use crate::paths::{
    DATA_ARTICLE_HELP, LINE_BUFFER_LEN, MAX_USER_IDLE_TIME, USER_INTRO_MAX_LEN,
    USER_INTRO_MAX_LINE, USERNAME_MAX_LEN,
};
use crate::privilege::{P_ADMIN_M, P_ADMIN_S};
use crate::roster::UserInfo;
use crate::screen::{self, DisplayCtx, PagerHooks};
use crate::session::Session;
use crate::term::Terminal;
use crate::term::key::{self, CR, KEY_ESC};

/// `BBS_max_sessions_per_user` and `USER_INFO_MAX_LEN` (`user_info_display.c:27-34`). The
/// two members that only sized a C buffer — `LAST_LOGIN_DT_MAX_LEN` and
/// `ASTRO_STR_MAX_LEN` — format into a `String` here.
const MAX_SESSIONS_PER_USER: usize = 10;
const USER_INFO_MAX_LEN: usize = 8192;

/// `USER_INFO_MAX_LINE` (`:35`): the introduction plus the nine header lines above it, which since
/// `9e1eff6` is both the size of the C offset array (`:76`) and the count it asks for (`:187`).
const USER_INFO_MAX_LINE: usize = USER_INTRO_MAX_LINE + 9;

/// `user_list_search_select`'s grid (`user_list_display.c:256-258`), including the one extra slot
/// that is how a search of more than a hundred matches says so.
const USERS_PER_LINE: usize = 5;
const MAX_USER_LINES: usize = 20;
const MAX_USER_CNT: usize = USERS_PER_LINE * MAX_USER_LINES + 1;

/// `USER_SEARCH_PROMPT` (`user_list_display.c:244`, v1.16).
const USER_SEARCH_PROMPT: &str = "查找谁: ";

/// `astro_dates` and `astro_names` (`bbs.c:93-97`): the day the sign changes in month
/// `tm_mon`, and the twelve names with the first one repeated at the end so a December
/// birthday past its date wraps to 摩羯.
const ASTRO_DATES: [i32; 12] = [21, 20, 21, 21, 22, 22, 23, 24, 24, 24, 23, 22];
const ASTRO_NAMES: [&str; 13] = [
    "摩羯", "水瓶", "双鱼", "白羊", "金牛", "双子", "巨蟹", "狮子", "处女", "天秤", "天蝎", "射手",
    "摩羯",
];

/// `BBS_user_level_points` (`bbs.c:99-116`): the point each rank starts at.
const USER_LEVEL_POINTS: [i32; 16] = [
    i32::MIN,
    50,
    200,
    500,
    1000,
    2000,
    5000,
    10000,
    20000,
    30000,
    50000,
    60000,
    70000,
    80000,
    90000,
    100000,
];

/// `BBS_user_level_names` (`bbs.c:118-135`), one per threshold.
const USER_LEVEL_NAMES: [&str; 16] = [
    "新手上路",
    "初来乍练",
    "白手起家",
    "略懂一二",
    "小有作为",
    "对答如流",
    "精于此道",
    "博大精深",
    "登峰造极",
    "论坛砥柱",
    "☆☆☆☆☆",
    "★☆☆☆☆",
    "★★☆☆☆",
    "★★★☆☆",
    "★★★★☆",
    "★★★★★",
];

/// The immortal `life` values, which age neither (`user_info_display.c:156`).
const IMMORTAL_LIFE: [i32; 4] = [333, 365, 666, 999];

/// `get_astro_name` (`bbs.c:139-151`). A birthday of 0 is the epoch, so a user who never
/// filled the field in reads as 摩羯.
pub fn astro_name(birthday: i64) -> &'static str {
    let Some(birth) = chrono::Local.timestamp_opt(birthday, 0).single() else {
        return ASTRO_NAMES[0];
    };
    let month = birth.month0() as usize;
    if (birth.day() as i32) < ASTRO_DATES[month] {
        ASTRO_NAMES[month]
    } else {
        ASTRO_NAMES[month + 1]
    }
}

/// `get_user_level` (`bbs.c:153-186`).
pub fn user_level(point: i32) -> usize {
    USER_LEVEL_POINTS
        .iter()
        .rposition(|&start| point >= start)
        .unwrap_or(0)
}

/// `get_user_level_name` (`bbs.c:188-191`), whose C array index is unchecked.
pub fn user_level_name(level: usize) -> &'static str {
    USER_LEVEL_NAMES[level]
}

/// `strftime("%F %H:%M")` of an epoch second (`user_info_display.c:97-108`).
fn clock_minute(ts: i64) -> String {
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|moment| moment.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_default()
}

/// `user_info_display` (`:54`): the whole profile of one roster row, ending the way C's
/// `display_data(…, 1, …)` does — with a press-any-key.
///
/// `user_info_display.c:168-189`: the profile is re-rendered and re-split at the grid in effect
/// every time the pager answers [`KEY_RESIZE`](crate::term::KEY_RESIZE).
pub async fn user_info_display(term: &mut Terminal, session: &mut Session, user: &UserInfo) {
    loop {
        let profile = profile_screen(term, session, user);

        // `split_data_lines(user_info_f, screen_cols + 1, …, MIN(screen_rows - 1,
        // USER_INFO_MAX_LINE), 1, NULL)` (`187`): the `+1` is C's wrap budget, and the
        // nineteen offset slots it asks for are eighteen display lines.
        let max_lines = (term.rows() - 1).min(USER_INFO_MAX_LINE) - 1;
        let lines = term.wrap(&profile, term.cols() + 1, true, max_lines);

        screen::clearscr(term);
        let mut hooks = ProfileHooks { session };
        let ret = screen::display_data(
            term,
            &profile,
            &lines,
            1,
            &mut hooks,
            DATA_ARTICLE_HELP(),
            MAX_USER_IDLE_TIME,
        )
        .await;

        if ret != crate::term::KEY_RESIZE || term.is_exiting() {
            break;
        }
    }
}

/// The buffer C formats into `user_info_f` (`:172-183`), assembled in the same order.
fn profile_screen(term: &Terminal, session: &Session, user: &UserInfo) -> Vec<u8> {
    // `get_user_article_cnt` (`user_list.c:1953-1970`), whose `-1` for a uid the stat table does
    // not have is `unwrap_or(-1)` here.
    let article_cnt = session
        .state
        .board()
        .user_article_count(user.uid)
        .unwrap_or(-1);

    // `:91-109`, where the gender gate only chooses the colour.
    let gender = user.gender.to_ascii_uppercase();
    let astro = astro_name(user.birthday);
    let astro_str = if user.gender_pub && gender == 'M' {
        format!("\x1b[1;36m{astro}座\x1b[m")
    } else if user.gender_pub && gender == 'F' {
        format!("\x1b[1;35m{astro}座\x1b[m")
    } else {
        format!("\x1b[1;33m{astro}座\x1b[m")
    };

    let str_last_login = clock_minute(user.last_login_dt);
    let str_last_logout = if user.last_logout_dt <= user.last_login_dt {
        str_last_login.clone()
    } else {
        clock_minute(user.last_logout_dt)
    };

    let online = session.state.online();
    let sessions = online.sessions_of(user.uid, 0, MAX_SESSIONS_PER_USER);
    let is_online = !sessions.is_empty();

    // `action_str` (`:124-155`): `[标题] ` per session. C tests the room for the bracket, the
    // title, the space, the newline and the NUL before appending any of them, and gives up on
    // the rest of the sessions when it runs out.
    let mut action_str: Vec<u8> = Vec::with_capacity(LINE_BUFFER_LEN);
    for (i, session_row) in sessions.iter().enumerate() {
        let title = match session_row.current_action_title {
            Some(title) => title,
            None => session_row.current_action.as_str(),
        };
        if action_str.len() + title.len() + 4 >= LINE_BUFFER_LEN {
            tracing::error!("action_str of user(uid={}) truncated at i={}", user.uid, i);
            break;
        }
        action_str.extend_from_slice(b"[");
        action_str.extend_from_slice(title.as_bytes());
        action_str.extend_from_slice(b"] ");
    }
    action_str.push(b'\n');

    // `:157-168`: the first session's address, masked one octet deeper for a caller who is
    // not staff.
    let login_ip = match sessions.first() {
        Some(session_row) => ipmask::mask(
            &session_row.ip,
            if session.privs.checklevel(P_ADMIN_M | P_ADMIN_S) {
                1
            } else {
                2
            },
            b'*',
        ),
        None => String::new(),
    };

    // `:170-177`: one day of life per day since the last visit, except for the immortals.
    let life = if IMMORTAL_LIFE.contains(&user.life) {
        user.life
    } else {
        let now = chrono::Local::now().timestamp();
        user.life - ((now - user.last_login_dt) / 86400 + 1) as i32
    };

    let level = user_level(user.exp);
    let level_name = user_level_name(level);

    // `lml_render(intro, intro_f, sizeof(intro_f), screen_cols, 0)` (`:172`).
    let intro = lml::render(
        user.intro.as_bytes(),
        USER_INTRO_MAX_LEN + 1,
        term.cols() as i64,
        false,
        term.width_mode(),
    );

    let mut buf: Vec<u8> = Vec::with_capacity(USER_INFO_MAX_LEN);
    buf.extend(
        format!(
            "\n{} ({}) 上站 [{}] 发文 [{}]\n\
             上次在 [{}] 从 [{}] 访问本站 经验值 [{}]\n\
             离线于 [{}] 生命 [{}] 等级 [{}({})] 星座 [{}]\n",
            user.username,
            user.nickname,
            user.visit_count,
            article_cnt,
            str_last_login,
            if is_online { &login_ip } else { "未知" },
            user.exp,
            if is_online {
                "在线或因断线不详"
            } else {
                &str_last_logout
            },
            life,
            level_name,
            level + 1,
            astro_str,
        )
        .as_bytes(),
    );
    buf.extend(
        if is_online {
            "目前在线，状态如下: \n"
        } else {
            ""
        }
        .as_bytes(),
    );
    buf.extend(b"\x1b[1m");
    if is_online {
        buf.extend(&action_str);
    }
    buf.extend(b"\x1b[m");
    buf.extend(
        if intro.is_empty() {
            "\x1b[0;36m没有个人说明档\x1b[m"
        } else {
            "\x1b[0;36m个人说明档如下: \x1b[m"
        }
        .as_bytes(),
    );
    buf.push(b'\n');
    buf.extend(&intro);
    buf.push(b'\n');

    // `snprintf` leaves the NUL its room, which is 8191 bytes of text.
    buf.truncate(USER_INFO_MAX_LEN - 1);
    buf
}

/// `display_user_info_key_handler` (`:38-52`), which reports nothing and so leaves the
/// profile with no status row of its own. Everything else is the session's pager bookkeeping.
struct ProfileHooks<'a> {
    session: &'a mut Session,
}

impl PagerHooks for ProfileHooks<'_> {
    async fn on_activity(&mut self) {
        Session::record_activity(self.session).await;
    }

    async fn key_handler(&mut self, _ch: &mut u32, _ctx: &mut DisplayCtx) -> i32 {
        0
    }

    fn help_enabled(&mut self) -> bool {
        PagerHooks::help_enabled(self.session)
    }

    fn set_help_enabled(&mut self, enabled: bool) {
        PagerHooks::set_help_enabled(self.session, enabled);
    }

    async fn show_help(&mut self, term: &mut Terminal, help_filename: &str) -> u32 {
        self.session.display_file(term, help_filename, 1).await
    }
}

/// `user_list_search_select` (`user_list_display.c:354-390`, v1.16): type a prefix, watch the
/// grid of matching names update on every key, and press Enter to open the first match.
///
/// `Ok(Some(uid))` is C's `1`, `Ok(None)` its `0` (an empty buffer, `ESC`, or a single match
/// left unselected), and `Err(())` its `-1` (a lost client or timeout).
pub async fn search_select(term: &mut Terminal, session: &mut Session) -> Result<Option<i32>, ()> {
    let state = session.state.clone();
    let mut selected_uid: Option<i32> = None;

    screen::clearscr(term);
    term.moveto(2, 1);
    term.print(USER_SEARCH_PROMPT);
    let _ = term.flush().await;

    let result = screen::str_input_with_handler(
        term,
        USERNAME_MAX_LEN + 1,
        screen::Echo::On,
        MAX_USER_IDLE_TIME,
        |buffer, key, term| {
            if key == KEY_ESC || key == key::ctrl(b'C') {
                return false;
            }

            screen::clrline(term, 3, term.rows());

            let mut ok = true;
            for (i, b) in buffer.iter().enumerate() {
                if !(b.is_ascii_alphabetic() || (i > 0 && (b.is_ascii_digit() || *b == b'_'))) {
                    ok = false;
                    break;
                }
            }
            if ok && buffer.len() > USERNAME_MAX_LEN {
                ok = false;
            }

            if buffer.is_empty() {
                if key == CR {
                    term.moveto(3, 1);
                    term.print("请输入用户名或前缀");
                }
            } else if !ok {
                term.moveto(3, 1);
                term.print("用户名格式非法");
            } else {
                let prefix = String::from_utf8_lossy(buffer);
                let roster = state.roster();
                let matches = roster.by_username_prefix(&prefix, MAX_USER_CNT);
                if matches.is_empty() {
                    term.moveto(3, 1);
                    term.print("没有找到符合条件的用户");
                } else {
                    for (i, row) in matches
                        .iter()
                        .take(USERS_PER_LINE * MAX_USER_LINES)
                        .enumerate()
                    {
                        term.moveto(
                            4 + i / USERS_PER_LINE,
                            3 + i % USERS_PER_LINE * (USERNAME_MAX_LEN + 3),
                        );
                        term.print(&row.username);
                    }
                    term.moveto(term.rows(), 1);
                    if matches.len() > USERS_PER_LINE * MAX_USER_LINES {
                        term.print("还有更多...");
                    }
                    term.moveto(3, 1);
                    if key == CR {
                        selected_uid = Some(matches[0].uid);
                        let col = 1
                            + term.width(USER_SEARCH_PROMPT.as_bytes(), true)
                            + term.width(buffer, true);
                        term.moveto(2, col);
                        return false;
                    } else if matches.len() > 1 {
                        term.print(
                            "存在多个匹配的用户，请继续输入或按\x1b[1;33mEnter\x1b[m选择第一个",
                        );
                    } else {
                        term.print(&format!(
                            "匹配到用户: {}，按\x1b[1;33mEnter\x1b[m选择",
                            matches[0].username
                        ));
                    }
                }
            }

            let col =
                1 + term.width(USER_SEARCH_PROMPT.as_bytes(), true) + term.width(buffer, true);
            term.moveto(2, col);
            true
        },
    )
    .await;

    if result.is_none() {
        return Err(());
    }
    match selected_uid {
        Some(uid) => {
            screen::clrline(term, 3, term.rows());
            Ok(Some(uid))
        }
        None => Ok(None),
    }
}

/// `user_list_search` (`user_list_display.c:393`): the selection, then the profile of whoever
/// was picked. C's `ret != 1` early return, its `-2` for a user the second query lost and its
/// `-3` for a failed profile screen are all invisible here — the only caller
/// (`section_list_display.c:1755`) discards the value and the port has no third failure mode.
pub async fn user_list_search(term: &mut Terminal, session: &mut Session) {
    let Ok(Some(uid)) = search_select(term, session).await else {
        return;
    };

    let roster = session.state.roster();
    let Some(user) = roster.by_uid(uid) else {
        // `query_user_info_by_uid(uid=%d) error` (`:684`).
        tracing::error!("query_user_info_by_uid(uid={uid}) error");
        return;
    };
    user_info_display(term, session, user).await;
}

#[cfg(test)]
#[path = "../tests/test_userinfo.rs"]
mod tests;
