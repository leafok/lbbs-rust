/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Terminal user registration, ported from `src/user_register.c` (v1.14.2).
//!
//! The login prompt's `new` account (and the SSH username `new`) runs this form. A successful
//! submit creates the unverified account with a ten-character temporary password, writes the
//! registration and nickname rows, and queues the confirmation mail that carries the password.

use std::io::Read;

use chrono::{Datelike, NaiveDate};
use sqlx::Row;

use crate::paths::{DATA_EULA, MAX_USER_IDLE_TIME};
use crate::screen::{self, Echo};
use crate::session::Session;
use crate::term::Terminal;
use crate::term::key::{CR, KEY_NULL, KEY_TIMEOUT};
use crate::text;

const COL: usize = 5;
const FIRST_ROW: usize = 6;
const STEP: usize = 2;
const FIELD_COUNT: usize = 8;
const PASSWORD_LEN: usize = 10;

const PROMPTS: [&str; FIELD_COUNT] = [
    "用户名: ",
    "昵称: ",
    "姓名: ",
    "性别(M-男/F-女): ",
    "公开性别?(Y/n) ",
    "邮件地址: ",
    "出生日期(YYYY-MM-DD): ",
    "QQ号码(可留空): ",
];
const MAX_DISPLAY: [usize; FIELD_COUNT] = [12, 20, 10, 1, 1, 30, 10, 11];
const BUF_SIZES: [usize; FIELD_COUNT] = [13, 21, 11, 2, 2, 31, 11, 12];

/// The form's fields, in the order the C enum addresses them.
#[derive(Debug, Clone, Default)]
struct Form {
    username: String,
    nickname: String,
    realname: String,
    gender: String,
    gender_pub: String,
    email: String,
    birthday: String,
    qq: String,
}

impl Form {
    fn field_mut(&mut self, index: usize) -> &mut String {
        match index {
            0 => &mut self.username,
            1 => &mut self.nickname,
            2 => &mut self.realname,
            3 => &mut self.gender,
            4 => &mut self.gender_pub,
            5 => &mut self.email,
            6 => &mut self.birthday,
            _ => &mut self.qq,
        }
    }
}

/// `user_new_password_valid` (`backend_leafok_login.c:56-95`): 6-12 alphanumeric with upper, lower and a
/// digit, and not containing the account name.
pub fn new_password_ok(username: &str, password: &str) -> bool {
    let bytes = password.as_bytes();
    if bytes.len() < 6 || bytes.len() > 12 {
        return false;
    }
    let upper = bytes.iter().any(u8::is_ascii_uppercase);
    let lower = bytes.iter().any(u8::is_ascii_lowercase);
    let digit = bytes.iter().any(u8::is_ascii_digit);
    upper
        && lower
        && digit
        && bytes.iter().all(u8::is_ascii_alphanumeric)
        && !password
            .to_ascii_lowercase()
            .contains(&username.to_ascii_lowercase())
}

fn real_date(value: &str) -> Option<NaiveDate> {
    let mut parts = value.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    let day: u32 = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    NaiveDate::from_ymd_opt(year, month, day)
}

fn birthday_ok(value: &str, today: NaiveDate) -> (bool, bool) {
    let Some(date) = real_date(value) else {
        return (false, false);
    };
    let Some(limit) = today
        .with_year(today.year() - 16)
        .or_else(|| today.with_year(today.year() - 17))
    else {
        return (true, false);
    };
    (true, date <= limit)
}

fn temp_password() -> String {
    const CHARS: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
    let mut bytes = [0u8; PASSWORD_LEN];
    let ok = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok();
    if !ok {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(1)
            ^ (std::process::id() as u64);
        let mut x = seed;
        for slot in &mut bytes {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            *slot = x as u8;
        }
    }
    bytes
        .iter()
        .map(|b| CHARS[(*b as usize) % CHARS.len()] as char)
        .collect()
}

fn trim(value: &str) -> String {
    value.trim().to_string()
}

async fn eula_gate(term: &mut Terminal, session: &mut Session) -> bool {
    screen::clearscr(term);
    term.moveto(2, 1);
    term.print("填写注册单前，请仔细阅读并接受本站的《用户许可协议》。");
    let _ = term.flush().await;
    if screen::press_any_key(term).await == KEY_NULL {
        return false;
    }

    loop {
        screen::clearscr(term);
        session.display_file(term, DATA_EULA(), 1).await;
        screen::clearscr(term);
        term.moveto(2, 1);
        let key = screen::press_any_key_ex(
            term,
            "您是否接受本站的《用户许可协议》? (A)接受, (D)拒绝, (R)再看看协议 [D]",
            60,
        )
        .await;
        match key {
            KEY_NULL => return false,
            KEY_TIMEOUT | CR => return false,
            k if k == b'A' as u32 || k == b'a' as u32 => return true,
            k if k == b'R' as u32 || k == b'r' as u32 => continue,
            k if k == b'D' as u32 || k == b'd' as u32 => {
                screen::clearscr(term);
                term.moveto(2, 1);
                term.print("您已拒绝《用户许可协议》，注册取消！");
                let _ = term.flush().await;
                let _ = screen::press_any_key(term).await;
                return false;
            }
            _ => {
                // An unknown answer asks again.
            }
        }
    }
}

/// One field, re-prompting until valid. `mask` carries the fields a conflict marked.
async fn ask_field(
    term: &mut Terminal,
    session: &Session,
    form: &mut Form,
    index: usize,
    force: bool,
) -> bool {
    let deny = session.state.deny_reg();
    loop {
        let row = FIRST_ROW + index * STEP;
        let initial = form.field_mut(index).clone();
        let Some(typed) = screen::get_data(
            term,
            row,
            COL,
            PROMPTS[index],
            initial.as_bytes(),
            BUF_SIZES[index],
            MAX_DISPLAY[index],
            MAX_USER_IDLE_TIME,
        )
        .await
        else {
            return false;
        };
        let value = trim(&String::from_utf8_lossy(&typed));
        term.moveto(row + 1, 0);
        term.clrtoeol();
        let error = match index {
            0 => {
                if !deny.username_ok(&value) {
                    Some("不符合格式要求")
                } else if deny.denied(&value) {
                    Some("用户名不可用")
                } else {
                    None
                }
            }
            1 => {
                if value.is_empty()
                    || text::display_width(value.as_bytes(), true, true) > 20
                    || value.chars().any(char::is_whitespace)
                {
                    Some("不符合格式要求")
                } else if deny.denied(&value) {
                    Some("昵称不可用")
                } else {
                    None
                }
            }
            2 => {
                if value.is_empty()
                    || value.contains(['\t', '\r', '\n'])
                    || text::display_width(value.as_bytes(), true, true) > 10
                {
                    Some("不符合格式要求")
                } else {
                    None
                }
            }
            3 => {
                let gender = value.to_ascii_uppercase();
                if gender == "M" || gender == "F" {
                    form.gender = gender;
                    None
                } else {
                    Some("未指定性别")
                }
            }
            4 => {
                let answer = value.to_ascii_uppercase();
                if answer == "Y" || answer == "N" {
                    form.gender_pub = answer;
                    None
                } else {
                    Some("不符合格式要求")
                }
            }
            5 => {
                if value.len() > 30 || !deny.email_ok(&value) {
                    Some("不符合格式要求")
                } else {
                    None
                }
            }
            6 => {
                let today = chrono::Local::now().date_naive();
                match birthday_ok(&value, today) {
                    (false, _) => Some("非法日期"),
                    (true, false) => Some("需年满16周岁才能使用本站服务"),
                    (true, true) => None,
                }
            }
            _ => {
                if value.is_empty() || deny.qq_ok(&value) {
                    None
                } else {
                    Some("不符合格式要求")
                }
            }
        };
        if let Some(message) = error {
            term.moveto(row + 1, COL);
            term.print(&format!("\x1b[1;31m{message}\x1b[m"));
            let _ = term.flush().await;
            *form.field_mut(index) = value;
            let _ = force;
            continue;
        }
        *form.field_mut(index) = value;
        return true;
    }
}

async fn collect_form(term: &mut Terminal, session: &mut Session, form: &mut Form) -> bool {
    for index in 0..FIELD_COUNT {
        if !ask_field(term, session, form, index, false).await {
            return false;
        }
    }
    true
}

/// `user_register_submit` (`user_register.c:543-791`). `Ok(true)` is success, `Ok(false)` a
/// conflict that should be re-prompted, `Err` a storage failure.
async fn submit(session: &Session, form: &Form) -> Result<bool, sqlx::Error> {
    let password = temp_password();
    let db = session.state.db.clone();
    let mut tx = db.begin().await?;

    if sqlx::query_scalar::<_, i32>("SELECT UID FROM user_list WHERE username = ? FOR UPDATE")
        .bind(&form.username)
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
    {
        tx.rollback().await?;
        return Ok(false);
    }
    if sqlx::query_scalar::<_, i32>("SELECT UID FROM user_nickname WHERE nickname = ? FOR UPDATE")
        .bind(&form.nickname)
        .fetch_optional(&mut *tx)
        .await?
        .is_some()
    {
        tx.rollback().await?;
        return Ok(false);
    }
    let same_email: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM user_pubinfo WHERE email = ? FOR UPDATE")
            .bind(&form.email)
            .fetch_one(&mut *tx)
            .await?;
    if same_email >= 3 {
        tx.rollback().await?;
        return Ok(false);
    }

    sqlx::query("INSERT INTO user_list(username, temp_password) VALUES (?, SHA2(?, 256))")
        .bind(&form.username)
        .bind(&password)
        .execute(&mut *tx)
        .await?;
    let uid = sqlx::query("SELECT UID FROM user_list WHERE username = ?")
        .bind(&form.username)
        .fetch_one(&mut *tx)
        .await?
        .try_get::<i32, _>(0)?;

    let birthday = real_date(&form.birthday)
        .map(|d| d.format("%Y-%m-%d").to_string())
        .unwrap_or_default();
    sqlx::query(
        "INSERT INTO user_reginfo(UID, name, birthday, signup_dt, signup_ip) \
         VALUES (?, ?, ?, NOW(), ?)",
    )
    .bind(uid)
    .bind(&form.realname)
    .bind(&birthday)
    .bind(&session.hostaddr)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO user_pubinfo(UID, nickname, email, gender, gender_pub, qq, last_login_dt) \
         VALUES (?, ?, ?, ?, ?, ?, NOW())",
    )
    .bind(uid)
    .bind(&form.nickname)
    .bind(&form.email)
    .bind(&form.gender)
    .bind(i32::from(form.gender_pub == "Y"))
    .bind(&form.qq)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "INSERT INTO user_nickname(UID, nickname, begin_dt, begin_reason) VALUES (?, ?, NOW(), 'R')",
    )
    .bind(uid)
    .bind(&form.nickname)
    .execute(&mut *tx)
    .await?;

    let sysop_email: String =
        sqlx::query_scalar("SELECT IFNULL(email, '') FROM user_pubinfo WHERE UID = ?")
            .bind(session.config.sys_id)
            .fetch_optional(&mut *tx)
            .await?
            .unwrap_or_default();
    let from = if sysop_email.is_empty() {
        "root@localhost".to_string()
    } else {
        sysop_email
    };
    let today = chrono::Local::now().format("%Y年%m月%d日").to_string();
    let subject = format!("{}注册确认", session.config.bbs_name);
    let body = format!(
        "{username}:\n    您好！\n    您的临时密码是：  {password}  （区分大小写）\n\
         请访问以下链接并在登录时修改密码：\nhttps://{server}/bbs/\n\n\
         感谢您的大力支持！\n\n{name}\n{today}\n\n\
         （本邮件来自一个无人值守的信箱，请不要回复本邮件。）\n",
        username = form.username,
        server = session.config.bbs_server,
        name = session.config.bbs_name,
    );
    sqlx::query(
        "INSERT INTO email(fromemail, fromname, toemail, toname, subject, body, set_dt) \
         VALUES (?, ?, ?, ?, ?, ?, NOW())",
    )
    .bind(&from)
    .bind(&session.config.bbs_name)
    .bind(&form.email)
    .bind(&form.username)
    .bind(&subject)
    .bind(&body)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    tracing::info!("Registered user [{}] (uid={uid})", form.username);
    Ok(true)
}

/// `user_register()` (`user_register.c:793-875`): `0` for success, `-1` for cancel/error.
pub async fn user_register(term: &mut Terminal, session: &mut Session) -> i32 {
    if !eula_gate(term, session).await {
        return -1;
    }

    let mut form = Form::default();
    let today = chrono::Local::now().date_naive();
    form.birthday = today
        .with_year(today.year() - 25)
        .unwrap_or(today)
        .format("%Y-%m-%d")
        .to_string();
    form.gender_pub = "Y".to_string();
    form.gender = "M".to_string();

    loop {
        screen::clearscr(term);
        term.moveto(2, COL);
        term.print("\x1b[1;37m新用户注册\x1b[m");
        term.moveto(4, COL);
        term.print("请填写以下信息");
        if !collect_form(term, session, &mut form).await {
            return -1;
        }

        match submit(session, &form).await {
            Ok(true) => {
                term.moveto(22, 1);
                term.print("注册成功，请查收邮件获取初始密码。");
                let _ = term.flush().await;
                let _ = screen::press_any_key(term).await;
                return 0;
            }
            Ok(false) => {
                term.moveto(22, 1);
                term.print("\x1b[1;31m用户名/昵称/邮箱已被使用\x1b[m");
                let _ = term.flush().await;
                let Some(answer) = screen::get_data(
                    term,
                    22,
                    1,
                    "是否继续注册(Y/n)? ",
                    b"Y",
                    2,
                    1,
                    MAX_USER_IDLE_TIME,
                )
                .await
                else {
                    return -1;
                };
                if answer
                    .first()
                    .is_some_and(|c| c.eq_ignore_ascii_case(&b'N'))
                {
                    return -1;
                }
            }
            Err(err) => {
                tracing::error!("user_register_submit() error: {err}");
                term.moveto(22, 1);
                term.print("\x1b[1;31m内部错误，请稍后再试\x1b[m");
                let _ = term.flush().await;
                let _ = screen::press_any_key(term).await;
                return -1;
            }
        }
    }
}

/// `user_change_temp_password` (`backend_leafok_login.c:98-301`): choose a new password after signing in
/// with the temporary one, then end the session so the account can sign in again.
pub async fn change_temp_password(term: &mut Terminal, session: &mut Session) -> i32 {
    if !session.temp_password_pending {
        return -1;
    }
    let username = std::mem::take(&mut session.temp_password_username);
    let old = std::mem::take(&mut session.temp_password_old);
    session.temp_password_pending = false;

    screen::clearscr(term);
    term.moveto(2, 1);
    term.print("您正在使用临时密码，请设置新密码。");
    term.moveto(3, 1);
    term.print("新密码需为6-12位字母数字，包含大小写字母和数字，且不能包含用户名。");

    let new_password = loop {
        term.moveto(5, 1);
        term.print("请输入新密码: ");
        let _ = term.flush().await;
        let Some(line) = screen::str_input(term, 13, Echo::Off, MAX_USER_IDLE_TIME).await else {
            return -1;
        };
        let password = String::from_utf8_lossy(&line).into_owned();
        term.moveto(6, 1);
        term.clrtoeol();
        if !new_password_ok(&username, &password) {
            term.print("\x1b[1;31m新密码不符合格式或复杂性要求\x1b[m");
            continue;
        }
        term.moveto(7, 1);
        term.print("再次输入新密码: ");
        let _ = term.flush().await;
        let Some(line) = screen::str_input(term, 13, Echo::Off, MAX_USER_IDLE_TIME).await else {
            return -1;
        };
        if line != password.as_bytes() {
            term.moveto(8, 1);
            term.print("\x1b[1;31m两次输入的密码不一致\x1b[m");
            continue;
        }
        break password;
    };

    let db = session.state.db.clone();
    let Ok(mut tx) = db.begin().await else {
        return -1;
    };
    let uid = match sqlx::query_scalar::<_, i32>(
        "SELECT UID FROM user_list WHERE username = ? AND temp_password = SHA2(?, 256) \
         AND enable FOR UPDATE",
    )
    .bind(&username)
    .bind(&old)
    .fetch_optional(&mut *tx)
    .await
    {
        Ok(Some(uid)) => uid,
        Ok(None) => {
            let _ = tx.rollback().await;
            screen::clearscr(term);
            term.moveto(2, 1);
            term.print("临时密码已失效，请重新登陆。");
            let _ = screen::press_any_key(term).await;
            return -1;
        }
        Err(err) => {
            tracing::error!("temp password lookup error: {err}");
            let _ = tx.rollback().await;
            return -1;
        }
    };
    let result = async {
        sqlx::query("UPDATE user_pubinfo SET life = GREATEST(150, life) WHERE UID = ?")
            .bind(uid)
            .execute(&mut *tx)
            .await?;
        sqlx::query(
            "UPDATE user_list SET password = SHA2(?, 256), temp_password = '', verified = 1 \
             WHERE UID = ?",
        )
        .bind(&new_password)
        .bind(uid)
        .execute(&mut *tx)
        .await?;
        sqlx::query("INSERT INTO user_login_log(UID, login_dt, login_ip) VALUES (?, NOW(), ?)")
            .bind(uid)
            .bind(&session.hostaddr)
            .execute(&mut *tx)
            .await?;
        tx.commit().await
    }
    .await;
    if let Err(err) = result {
        tracing::error!("temp password update error: {err}");
        return -1;
    }

    screen::clearscr(term);
    term.moveto(2, 1);
    term.print("密码修改成功，请重新登陆。");
    let _ = screen::press_any_key(term).await;
    0
}

#[cfg(test)]
#[path = "../tests/test_user_register.rs"]
mod tests;
