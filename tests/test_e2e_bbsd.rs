/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
#![cfg(unix)]
//! End-to-end tester for the running daemon, ported from `tests/test_e2e_bbsd.c` (v1.14.1).
//!
//! This runs a real `bbsd` from a private sandbox directory against a real test database, with
//! telnet, SSH and WebSocket clients plus a fake remote site for the station hopper. The
//! database tier is gated like the C test: without `LBBS_TEST_DB_*` it prints `SKIP:` and passes;
//! because it creates real (not TEMPORARY) tables, it refuses any database whose name does not
//! contain `test`, and refuses a database where any of those tables already exist. Unlike C, a
//! database that is named but cannot be connected to (or queried) fails the test, not passes it.
//!
//! Run with:
//! `LBBS_TEST_DB_HOST=127.0.0.1 LBBS_TEST_DB_USER=... LBBS_TEST_DB_PASSWORD=...`\
//! `LBBS_TEST_DB_DATABASE=test_lbbs cargo test --test test_e2e_bbsd -- --ignored --nocapture`
//!
//! Flow: login -> main menu -> section list -> article reader -> modify -> reply -> post ->
//! long article -> favourite -> delete -> user list -> online list -> favourite list -> intro ->
//! signature -> locate -> data manager -> top-ten -> version -> digest directory -> station
//! hopper -> logout, then auth failures, EULA, guest login, SSH, WebSocket, GBK, database side
//! effects, log assertions and the startup failure cases.
//!
//! # Deviations from the C test
//!
//! * The Rust daemon's loader is an in-process task, not a forked child: the C test's
//!   kill-the-loader-child case and the two log lines it asserts (`was killed, status=9`,
//!   `section_list_loader process exited unexpectedly`) have no externally reachable path here.
//! * `libbbs.so` does not exist in the port — the station hopper is built in, so the relay part
//!   always runs instead of only when that shared object is found.
//! * A missing SSH host key or a busy listener port makes `serve()` fail before the server
//!   loop starts, so the daemon exits through the startup-refusal tail
//!   (`bbsd: startup failed, see ...`) instead of C's `bbsd: server failed, see ...`.
//! * The bind failure names the address as `Failed to listen on 127.0.0.1:...` where C logs
//!   `Bind address 127.0.0.1:...`.

mod e2e_support;

use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::time::Duration;

use e2e_support::*;
use sqlx::MySqlPool;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};

const DB_TABLES: [&str; 24] = [
    "admin_config",
    "article_favorite",
    "ban_user_list",
    "bbs",
    "bbs_article_op",
    "bbs_content",
    "bbs_msg",
    "email",
    "ex_file",
    "friend_list",
    "section_class",
    "section_config",
    "section_favorite",
    "section_master",
    "upload_file",
    "user_err_login_log",
    "user_list",
    "user_login_log",
    "user_nickname",
    "user_online",
    "user_pubinfo",
    "user_reginfo",
    "view_article_log",
    "visit_log",
];

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
}

fn bbsd_binary() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_bbsd"))
}

fn write_text(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, text.as_bytes())
}

async fn run_sql(pool: &MySqlPool, sql: &str) -> bool {
    match sqlx::query(sqlx::AssertSqlSafe(sql)).execute(pool).await {
        Ok(_) => true,
        Err(err) => {
            let short: String = sql.chars().take(240).collect();
            println!("SQL error: {err}\n  [{short}]");
            false
        }
    }
}

async fn load_schema(pool: &MySqlPool, schema: &str) -> bool {
    let mut stmt = String::new();
    for line in schema.lines() {
        if line.starts_with("--") {
            continue;
        }
        stmt.push_str(line);
        stmt.push('\n');
        let trimmed = stmt.trim_end();
        if trimmed.ends_with(';') {
            let sql = trimmed.trim_end_matches(';');
            if !run_sql(pool, sql).await {
                return false;
            }
            stmt.clear();
        }
    }
    true
}

async fn check_existing_tables(pool: &MySqlPool, database: &str) -> Result<Option<String>, String> {
    let list = DB_TABLES
        .iter()
        .map(|name| format!("'{name}'"))
        .collect::<Vec<_>>()
        .join(",");
    let sql = format!(
        "SELECT GROUP_CONCAT(table_name ORDER BY table_name) FROM information_schema.tables \
         WHERE table_schema = DATABASE() AND table_name IN ({list})"
    );
    match sqlx::query_scalar::<_, Option<String>>(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
    {
        Ok(names) => {
            if names.as_deref().is_some_and(|n| !n.is_empty()) {
                Ok(Some(format!(
                    "SKIP: tables already exist in database [{database}]: {}; refusing to drop them",
                    names.unwrap_or_default()
                )))
            } else {
                Ok(None)
            }
        }
        Err(err) => Err(format!("FAIL: cannot check existing tables: {err}")),
    }
}

async fn drop_tables(pool: &MySqlPool) {
    for table in DB_TABLES {
        let _ = sqlx::query(sqlx::AssertSqlSafe(format!(
            "DROP TABLE IF EXISTS `{table}`"
        )))
        .execute(pool)
        .await;
    }
}

async fn query_long(pool: &MySqlPool, sql: &str) -> i64 {
    match sqlx::query_scalar::<_, Option<i64>>(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
    {
        Ok(Some(value)) => value,
        Ok(None) => -1,
        Err(err) => {
            println!("SQL query error: {err}\n  [{sql}]");
            -1
        }
    }
}

async fn query_string(pool: &MySqlPool, sql: &str) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>(sqlx::AssertSqlSafe(sql))
        .fetch_one(pool)
        .await
        .ok()
        .flatten()
}

fn extract_temp_password(body: &str) -> Option<String> {
    let tail = body.split("临时密码是：").nth(1)?;
    let password: String = tail
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(10)
        .collect();
    (password.len() == 10).then_some(password)
}

async fn seed_rows(pool: &MySqlPool) -> bool {
    let inserts = [
        "INSERT INTO section_class (CID, cname, title, enable, sort_order) \
         VALUES (1, 'e2e', 'E2E Class', 1, 10)",
        "INSERT INTO section_config (SID, sname, CID, title, comment, enable, exp_get, sort_order, \
         read_user_level, write_user_level) VALUES (1, 'S1', 1, 'E2E Board', 'e2e board', 1, 0, 10, 0, 0)",
        "INSERT INTO user_list (UID, username, password, temp_password, enable, verified, p_login, p_post, p_msg) \
         VALUES (1, 'e2euser', SHA2('e2epass', 256), '', 1, 1, 1, 1, 1)",
        "INSERT INTO user_pubinfo (UID, nickname, email, gender, life, exp, visit_count, last_login_dt, user_timezone) \
         VALUES (1, 'E2EUser', 'e2e@example.com', 'M', 333, 100, 0, NOW(), '')",
        "INSERT INTO user_reginfo (UID, name, birthday, signup_dt, signup_ip) \
         VALUES (1, 'E2E', NOW(), NOW(), '127.0.0.1')",
        "INSERT INTO user_list (UID, username, password, temp_password, enable, verified, p_login, p_post, p_msg) \
         VALUES (2, 'e2eold', SHA2('e2epass', 256), '', 1, 1, 1, 1, 1)",
        "INSERT INTO user_pubinfo (UID, nickname, email, gender, life, exp, visit_count, last_login_dt, user_timezone) \
         VALUES (2, 'OldUser', 'old@example.com', 'M', 333, 50, 0, '2020-01-01 00:00:00', '')",
        "INSERT INTO user_reginfo (UID, name, birthday, signup_dt, signup_ip) \
         VALUES (2, 'E2O', NOW(), NOW(), '127.0.0.1')",
        "INSERT INTO user_list (UID, username, password, temp_password, enable, verified, p_login, p_post, p_msg) \
         VALUES (3, 'e2emod', SHA2('e2epass', 256), '', 1, 1, 1, 1, 1)",
        "INSERT INTO user_pubinfo (UID, nickname, email, gender, life, exp, visit_count, last_login_dt, user_timezone) \
         VALUES (3, 'ModUser', 'mod@example.com', 'M', 333, 100, 0, NOW(), '')",
        "INSERT INTO user_reginfo (UID, name, birthday, signup_dt, signup_ip) \
         VALUES (3, 'E2M', NOW(), NOW(), '127.0.0.1')",
        "INSERT INTO user_list (UID, username, password, temp_password, enable, verified, p_login, p_post, p_msg) \
         VALUES (4, 'e2elock', SHA2('e2epass', 256), '', 1, 1, 1, 1, 1)",
        "INSERT INTO user_pubinfo (UID, nickname, email, gender, life, exp, visit_count, last_login_dt, user_timezone) \
         VALUES (4, 'LockUser', 'lock@example.com', 'M', 333, 10, 0, NOW(), '')",
        "INSERT INTO user_list (UID, username, password, temp_password, enable, verified, p_login, p_post, p_msg) \
         VALUES (5, 'e2edeny', SHA2('e2epass', 256), '', 1, 1, 0, 1, 1)",
        "INSERT INTO user_pubinfo (UID, nickname, email, gender, life, exp, visit_count, last_login_dt, user_timezone) \
         VALUES (5, 'DenyUser', 'deny@example.com', 'M', 333, 10, 0, NOW(), '')",
        "INSERT INTO user_list (UID, username, password, temp_password, enable, verified, p_login, p_post, p_msg) \
         VALUES (6, 'e2edead', SHA2('e2epass', 256), '', 1, 1, 1, 1, 1)",
        "INSERT INTO user_pubinfo (UID, nickname, email, gender, life, exp, visit_count, last_login_dt, user_timezone) \
         VALUES (6, 'DeadUser', 'dead@example.com', 'M', 1, 10, 0, DATE_SUB(NOW(), INTERVAL 10 DAY), '')",
        "INSERT INTO section_master (MID, SID, UID, begin_dt, end_dt, enable, major) \
         VALUES (1, 1, 3, DATE_SUB(NOW(), INTERVAL 1 DAY), DATE_ADD(NOW(), INTERVAL 1 DAY), 1, 1)",
        "INSERT INTO bbs (AID, SID, TID, UID, username, nickname, title, CID, sub_dt, sub_ip, reply_note, \
         visible, exp, last_reply_dt, last_reply_UID, last_reply_username, last_reply_nickname, transship, \
         `lock`, reply_count, icon, length, excerption, ontop, `static`, gen_ex, m_del, old_SID) \
         VALUES (1, 1, 0, 1, 'e2euser', 'E2EUser', 'Hello E2E', 1, NOW(), '127.0.0.1', 1, 1, 0, NOW(), \
         1, 'e2euser', 'E2EUser', 0, 0, 0, 0, 20, 0, 0, 0, 0, 0, 0)",
        "INSERT INTO bbs_content (CID, AID, content) \
         VALUES (1, 1, 'Hello E2E [b]bold[/b]\\nsecond line')",
        "INSERT INTO bbs (AID, SID, TID, UID, username, nickname, title, CID, sub_dt, sub_ip, reply_note, \
         visible, exp, last_reply_dt, last_reply_UID, last_reply_username, last_reply_nickname, transship, \
         `lock`, reply_count, icon, length, excerption, ontop, `static`, gen_ex, m_del, old_SID) \
         VALUES (2, 1, 0, 1, 'e2euser', 'E2EUser', 'Long E2E', 2, NOW(), '127.0.0.1', 1, 1, 0, NOW(), \
         1, 'e2euser', 'E2EUser', 0, 0, 0, 0, 1200, 0, 0, 0, 0, 0, 0)",
    ];
    for sql in inserts {
        if !run_sql(pool, sql).await {
            return false;
        }
    }

    let mut content = String::from("INSERT INTO bbs_content (CID, AID, content) VALUES (2, 2, '");
    for line in 1..=60 {
        content.push_str(&format!("Line-{line:02} pagercontent\\n"));
    }
    content.push_str("')");
    run_sql(pool, &content).await
}

fn menu_config() -> String {
    "%S_MAIN\n\
     e2e main\n\
     %\n\
     %menu TOPMENU\n\
     title       0, 0, \"E2E\"\n\
     screen      2, 0, S_MAIN\n\
     !M_EGROUP   4, 2, 1, 0,   \"EGroup\",    \"(E) Sections\"\n\
     !M_SERVICE  5, 2, 1, 0,   \"Service\",   \"(S) Service\"\n\
     !M_INFO     6, 2, 1, 0,   \"Info\",      \"(I) Info\"\n\
     @EXITBBS    7, 2, 1, 0,   \"GoodBye\",   \"(G) Quit\"\n\
     %\n\
     %S_EGROUP\n\
     e2e sections\n\
     %\n\
     %menu M_EGROUP\n\
     title       0, 0, \"Sections\"\n\
     screen      2, 0, S_EGROUP\n\
     @LIST_SECTION 4, 2, 1, 0,   \"S1\",    \"(1) E2E-Section\"\n\
     !..         6, 2, 0, 0,   \"Back\",   \"(B) Back\"\n\
     %\n\
     %S_SERVICE\n\
     e2e service\n\
     %\n\
     %menu M_SERVICE\n\
     title       0, 0, \"Service\"\n\
     screen      2, 0, S_SERVICE\n\
     @RunMBEM    4, 2, 0, 1, \"N@mod:lib/libbbs.so#bbs_net\", \"(N) Net\"\n\
     !..         5, 2, 0, 0,   \"Back\",   \"(B) Back\"\n\
     %\n\
     %S_INFO\n\
     e2e info\n\
     %\n\
     %menu M_INFO\n\
     title       0, 0, \"Info\"\n\
     screen      2, 0, S_INFO\n\
     @LIST_USER 4, 2, 1, 0,   \"U\",    \"(U) Users\"\n\
     @LIST_ONLINE_USER 5, 2, 1, 0,   \"O\",    \"(O) Online\"\n\
     @VERSION    6, 2, 1, 0,   \"V\",    \"(V) Version\"\n\
     @FAVOR_TOPIC 7, 2, 1, 0,   \"F\",    \"(F) Favorites\"\n\
     @EDIT_INTRO 8, 2, 1, 0,   \"N\",    \"(N) Intro\"\n\
     @EDIT_SIGN  9, 2, 1, 0,   \"G\",    \"(G) Sign\"\n\
     @LOCATE_ARTICLE 10, 2, 1, 0, \"S1|1\", \"(S) Locate\"\n\
     @DATAMGR 11, 2, 1, 0, \"D\", \"(D) Data\"\n\
     @RELOADCONF 12, 2, 1, 0, \"R\", \"(R) Reload\"\n\
     @TOP10     13, 2, 1, 0, \"T\", \"(T) Top10\"\n\
     !..         14, 2, 0, 0,   \"Back\",   \"(B) Back\"\n\
     %\n"
    .to_string()
}

fn top10_menu_config() -> &'static str {
    "%S_TOP10\n\
     Top10\n\
     %\n\
     %menu M_TOP10\n\
     title       0, 0, \"Top10\"\n\
     screen      2, 0, S_TOP10\n\
     @LOCATE_ARTICLE 4, 2, 0, 0, \"S1|1\", \"(1) Locate E2E\"\n\
     %\n"
}

fn gen_ex_menu() -> &'static str {
    "#---------------------------------------------------------------------\n\
     %S_EX_DIR\n\
     %\n\
     #---------------------------------------------------------------------\n\
     %menu M_EX\n\
     title       0, 0, \"精华区 > E2E-Section\"\n\
     screen      0, 0, S_EX_DIR\n\
     page        0, 0, 0\n\
     @VIEW_EX_ARTICLE   0, 0, 0, 0, \"1\", \"\"\n\
     %\n"
}

/// `E2E_EULA_LINE_COUNT` (`test_e2e_bbsd.c:65`) and the two markers (`:68-69`) framing the
/// generated sandbox EULA, so the paging assertions do not depend on the shipped sample.
const E2E_EULA_START: &str = "E2E EULA START";
const E2E_EULA_END: &str = "E2E EULA END";
const E2E_EULA_LINE_COUNT: usize = 40;

fn copy_data_files(sandbox: &Path) -> std::io::Result<()> {
    let data_files = [
        "welcome.txt",
        "goodbye.txt",
        "eula.txt",
        "license.txt",
        "copyright.txt",
        "version.txt",
        "login_error.txt",
        "active_board.txt",
        "article_help.txt",
        "reader_help.txt",
        "user_help.txt",
        "mail_help.txt",
        "editor_help.txt",
    ];
    for name in data_files {
        let src = repo_root().join("data").join(name);
        let dst = sandbox.join("data").join(name);
        std::fs::copy(&src, &dst)?;
    }
    // `test_e2e_bbsd.c:1903-1944`: v1.15.0 writes a deterministic multi-page EULA over the
    // copy. Seed rows get last_login_dt = NOW() before this; backdate the file so a slow
    // setup cannot make its mtime later than the seeded login and force every user through
    // the EULA prompt. e2eold's 2020 login still predates it.
    let eula = sandbox.join("data/eula.txt");
    let mut text = format!("{E2E_EULA_START}\n");
    for line_no in 1..=E2E_EULA_LINE_COUNT {
        text.push_str(&format!("E2E EULA line {line_no}\n"));
    }
    text.push_str(&format!("{E2E_EULA_END}\n"));
    std::fs::write(&eula, &text)?;
    // The daemon seeds `<data-dir>/data` from the install tree on startup, so a missing
    // `var/data/eula.txt` would be recreated with the startup mtime and force every account
    // through the EULA prompt whenever seeding and startup straddle a second boundary. Seed it
    // here with the same backdated copy and let startup's create-new skip it.
    let var_data = sandbox.join("var/data");
    std::fs::create_dir_all(&var_data)?;
    let var_eula = var_data.join("eula.txt");
    std::fs::write(&var_eula, &text)?;
    // Backdate by path via `utimensat`, matching C's `utime(path_tmp, &eula_tm)`.
    // `File::set_modified` uses `futimens(fd)`, which some sandboxed kernels refuse with
    // EPERM even when path-based timestamp updates are permitted.
    let past = (std::time::SystemTime::now() - Duration::from_secs(86400))
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as libc::time_t;
    let times = [
        libc::timespec {
            tv_sec: past,
            tv_nsec: 0,
        },
        libc::timespec {
            tv_sec: past,
            tv_nsec: 0,
        },
    ];
    for path in [&eula, &var_eula] {
        let c_path = std::ffi::CString::new(path.to_string_lossy().as_bytes()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidInput, "eula path has NUL")
        })?;
        let rc = unsafe { libc::utimensat(libc::AT_FDCWD, c_path.as_ptr(), times.as_ptr(), 0) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

fn write_bbsd_conf(
    path: &Path,
    bbsd_port: u16,
    ssh_port: u16,
    ws_port: u16,
    db: &(String, String, String, String),
) -> std::io::Result<()> {
    let (host, user, password, database) = db;
    let text = format!(
        "bbs_id LBBS-e2e\n\
         bbs_name E2EBBS\n\
         bbs_server 127.0.0.1\n\
         bbs_address 127.0.0.1\n\
         bbs_port {bbsd_port}\n\
         bbs_ssh_port {ssh_port}\n\
         bbs_ws_port {ws_port}\n\
         bbs_editor_scroll_region 1\n\
         bbs_max_client 10\n\
         bbs_max_client_per_ip 10\n\
         bbs_start_dt 2003-12-31\n\
         bbs_sys_id 1\n\
         db_host {host}\n\
         db_username {user}\n\
         db_password {password}\n\
         db_database {database}\n\
         db_timezone +00:00\n"
    );
    write_text(path, &text)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs LBBS_TEST_DB_* and a test database; creates and drops real tables"]
async fn e2e_bbsd() {
    let db_host = std::env::var("LBBS_TEST_DB_HOST").ok();
    let db_user = std::env::var("LBBS_TEST_DB_USER").ok();
    let db_password = std::env::var("LBBS_TEST_DB_PASSWORD").ok();
    let db_database = std::env::var("LBBS_TEST_DB_DATABASE").ok();
    let (Some(db_host), Some(db_user), Some(db_password), Some(db_database)) =
        (db_host, db_user, db_password, db_database)
    else {
        println!("SKIP: set LBBS_TEST_DB_HOST/USER/PASSWORD/DATABASE to run the e2e tier");
        return;
    };
    if !db_database.contains("test") {
        println!(
            "SKIP: refusing to create tables in database [{db_database}] without \"test\" in its name"
        );
        return;
    }

    let options = MySqlConnectOptions::new()
        .host(&db_host)
        .username(&db_user)
        .password(&db_password)
        .database(&db_database)
        .charset("utf8mb4")
        .timezone("+00:00".to_string())
        .pipes_as_concat(false)
        .no_engine_substitution(false);
    let pool = match MySqlPoolOptions::new()
        .max_connections(4)
        .connect_with(options)
        .await
    {
        Ok(pool) => pool,
        Err(err) => panic!("FAIL: mysql_real_connect(): {err}"),
    };

    match check_existing_tables(&pool, &db_database).await {
        Ok(Some(message)) => {
            println!("{message}");
            pool.close().await;
            return;
        }
        Ok(None) => {}
        Err(message) => {
            pool.close().await;
            panic!("{message}");
        }
    }

    let schema = include_str!("e2e_schema.sql");
    if !load_schema(&pool, schema).await {
        println!("FAIL: cannot create the schema");
        drop_tables(&pool).await;
        pool.close().await;
        return;
    }
    if !seed_rows(&pool).await {
        println!("FAIL: cannot seed the database");
        drop_tables(&pool).await;
        pool.close().await;
        return;
    }

    let db_info = (db_host, db_user, db_password, db_database);
    let mut checks = Checks::default();

    let unique = format!(
        "lbbs-e2e-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    );
    let sandbox = std::env::temp_dir().join(unique);
    let mut bbsd: Option<ChildProc> = None;
    let mut fake_site: Option<FakeSite> = None;

    // Pick distinct free ports, keeping the fake-site listener open.
    let mut chosen: Option<(u16, u16, u16, TcpListener)> = None;
    for _ in 0..16 {
        let Ok(p_telnet) = pick_free_port() else {
            break;
        };
        let Ok(p_ssh) = pick_free_port() else { break };
        let Ok(p_ws) = pick_free_port() else { break };
        if p_telnet == 0
            || p_ssh == 0
            || p_ws == 0
            || p_ssh == p_telnet
            || p_ws == p_telnet
            || p_ws == p_ssh
        {
            continue;
        }
        let Ok((listener, p_fake)) = open_loopback_listener() else {
            break;
        };
        if p_fake != p_telnet && p_fake != p_ssh && p_fake != p_ws {
            chosen = Some((p_telnet, p_ssh, p_ws, listener));
            break;
        }
    }
    let Some((bbsd_port, ssh_port, ws_port, fake_listener)) = chosen else {
        println!("FAIL: cannot pick distinct ports");
        checks.finish();
        return;
    };

    'cleanup: {
        let conf_dir = sandbox.join("conf");
        let data_dir = sandbox.join("data");
        let var_dir = sandbox.join("var");
        let log_dir = sandbox.join("log");
        let bin_dir = sandbox.join("bin");
        for dir in [&conf_dir, &data_dir, &var_dir, &log_dir, &bin_dir] {
            if let Err(err) = std::fs::create_dir_all(dir) {
                println!("FAIL: cannot create the sandbox directories: {err}");
                break 'cleanup;
            }
        }

        // Configuration
        if write_text(&conf_dir.join("badwords.conf"), "e2etestbad\n").is_err()
            || write_text(&conf_dir.join("deny_reg.conf"), "^admin\n^web\n").is_err()
            || write_text(&var_dir.join("menu_merged.conf"), &menu_config()).is_err()
            || write_text(&var_dir.join("bbs_top_menu.conf"), top10_menu_config()).is_err()
            || write_text(&var_dir.join("bbs_top.txt"), "e2e\n").is_err()
            || std::fs::create_dir_all(var_dir.join("gen_ex")).is_err()
            || write_text(&var_dir.join("gen_ex/1"), gen_ex_menu()).is_err()
        {
            println!("FAIL: cannot write the sandbox configuration");
            break 'cleanup;
        }
        if let Err(err) = copy_data_files(&sandbox) {
            println!("FAIL: cannot copy the data files: {err}");
            break 'cleanup;
        }

        // SSH host key: the daemon refuses to start without a valid key.
        let key_path = conf_dir.join("ssh_host_ed25519_key");
        let generated = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", "ed25519", "-N", "", "-f"])
            .arg(&key_path)
            .status();
        if !matches!(generated, Ok(status) if status.success()) {
            println!("FAIL: cannot generate an SSH host key");
            break 'cleanup;
        }

        // bbsd binary: symlink it into the sandbox so argv[0]'s parent-parent is the sandbox root.
        let source_bin = bbsd_binary();
        if !source_bin.exists() {
            println!(
                "FAIL: cannot find the bbsd binary at {}",
                source_bin.display()
            );
            break 'cleanup;
        }
        let bbsd_path = bin_dir.join("bbsd");
        if std::os::unix::fs::symlink(&source_bin, &bbsd_path).is_err() {
            println!("FAIL: symlink({}): failed", bbsd_path.display());
            break 'cleanup;
        }

        let fake_port = fake_listener.local_addr().map(|a| a.port()).unwrap_or(0);

        if write_bbsd_conf(
            &conf_dir.join("bbsd.conf"),
            bbsd_port,
            ssh_port,
            ws_port,
            &db_info,
        )
        .is_err()
        {
            println!("FAIL: cannot write bbsd.conf");
            break 'cleanup;
        }
        let bbsnet_conf = format!("E2E      TestSite    127.0.0.1       {fake_port}  N   UTF-8\n");
        if write_text(&conf_dir.join("bbsnet.conf"), &bbsnet_conf).is_err() {
            println!("FAIL: cannot write bbsnet.conf");
            break 'cleanup;
        }

        // Fake remote site
        match start_fake_site(fake_listener) {
            Ok(site) => fake_site = Some(site),
            Err(err) => {
                println!("FAIL: cannot start fake site: {err}");
                break 'cleanup;
            }
        }

        // Start the daemon
        let out_log = log_dir.join("out.log");
        let child = match spawn_bbsd(&bbsd_path, &out_log) {
            Ok(child) => child,
            Err(err) => {
                println!("FAIL: spawn(bbsd): {err}");
                break 'cleanup;
            }
        };
        bbsd = Some(child);
        let (ready, exited) = {
            let child = bbsd.as_mut().expect("child");
            wait_port_open(bbsd_port, CONNECT_TIMEOUT_MS, child)
        };
        checks.that(ready, "bbsd starts listening");
        if !ready {
            let out = read_file_head(&out_log).unwrap_or_default();
            let err = read_file_head(&log_dir.join("error.log")).unwrap_or_default();
            println!(
                "  bbsd exited={exited}, out=[{}], error=[{}]",
                out.chars().take(600).collect::<String>(),
                err.chars().take(600).collect::<String>()
            );
            break 'cleanup;
        }
        sleep_ms(300);

        // Telnet client session
        let stream = connect_tcp(bbsd_port).ok();
        checks.that(stream.is_some(), "telnet client connects");
        let Some(mut client) = stream else {
            break 'cleanup;
        };
        let _ = client.set_nodelay(true);

        // Startup: charset, width mode, login
        let (ok, _) = wait_marker(&mut client, b"[U]: ", 8000);
        checks.that(ok, "charset selection prompt");
        checks.step(&mut client, Some(b"U\r"), "[V]: ", 5000, "UTF-8 selection");
        checks.step(
            &mut client,
            Some(b"F\r"),
            "guest",
            5000,
            "fixed width selection",
        );
        checks.step(
            &mut client,
            Some("e2euser\r".as_bytes()),
            "请输入密码",
            5000,
            "username prompt",
        );
        checks.step(
            &mut client,
            Some("e2epass\r".as_bytes()),
            "次上站",
            8000,
            "login and welcome notice",
        );
        checks.step(&mut client, Some(b" "), "(G) Quit", 5000, "main menu");

        // Section list: main -> group -> board
        send_pause(&mut client, b"E");
        checks.step(
            &mut client,
            Some(b"\r"),
            "E2E-Section",
            5000,
            "section group menu",
        );
        checks.step(
            &mut client,
            Some(b"\r"),
            "● Hello E2E",
            5000,
            "section article list",
        );

        // Edit the first article (own post): the editor opens with the stored content; Ctrl-X
        // ends editing, S saves and appends the modification notice
        checks.step(
            &mut client,
            Some(b"E"),
            "Ctrl-X",
            5000,
            "modify editor opens",
        );
        checks.step(
            &mut client,
            Some(&[0x18]),
            "(S)",
            5000,
            "modify save prompt",
        );
        checks.step(
            &mut client,
            Some(b"S"),
            "按任意键继续",
            5000,
            "modify confirmation",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "● Hello E2E",
            5000,
            "modified article returns to the list",
        );

        // Navigate the article list (single article: keys must not lose the screen)
        send_pause(&mut client, b"\x1b[B");
        send_pause(&mut client, b"\x1b[A");
        send_pause(&mut client, b"\x1b[6~");
        send_pause(&mut client, b"\x1b[5~");
        checks.step(
            &mut client,
            Some(b"\r"),
            "bold",
            5000,
            "article reader renders LML",
        );

        // Reply to the article
        checks.step(
            &mut client,
            Some(b"r"),
            "回复文章于",
            5000,
            "reply options screen",
        );
        checks.step(
            &mut client,
            Some(b"\r"),
            "回复文章于",
            5000,
            "default reply title accepted",
        );
        checks.step(
            &mut client,
            Some(b"\r"),
            "Ctrl-X",
            5000,
            "reply editor opens",
        );
        checks.step(&mut client, Some(&[0x18]), "(S)", 5000, "reply send prompt");
        checks.step(
            &mut client,
            Some(b"S\r"),
            "按任意键继续",
            8000,
            "reply sent confirmation",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "bold",
            5000,
            "reply returns to the reader",
        );

        // Back to the article list
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "● Hello E2E",
            5000,
            "left returns to the article list",
        );

        // Post a new article
        checks.step(
            &mut client,
            Some(&[0x10]),
            "标题",
            5000,
            "Ctrl-P opens the title prompt",
        );
        checks.step(
            &mut client,
            Some(b"Post Title\r"),
            "Enter",
            5000,
            "post options screen",
        );
        checks.step(
            &mut client,
            Some(b"\r"),
            "Ctrl-X",
            5000,
            "editor opens with the exit hint",
        );
        checks.step(
            &mut client,
            Some(b"Posted body line"),
            "Posted body line",
            5000,
            "editor echoes the typed body",
        );
        checks.step(
            &mut client,
            Some(&[0x18]),
            "(S)",
            5000,
            "Ctrl-X asks whether to send",
        );
        checks.step(
            &mut client,
            Some(b"S\r"),
            "按任意键继续",
            8000,
            "send confirmation",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "● Hello E2E",
            8000,
            "board list redraws after send",
        );

        // The loader publishes the new article on its next pass (~1 s)
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "E2E-Section",
            5000,
            "left returns to the section group",
        );
        sleep_ms(2000);
        checks.step(
            &mut client,
            Some(b"\r"),
            "Post Title",
            5000,
            "board list shows the posted article",
        );

        // Long article
        send_pause(&mut client, b"\x1b[H");
        send_pause(&mut client, b"\x1b[B");
        checks.step(
            &mut client,
            Some(b"\r"),
            "Line-01 pagercontent",
            5000,
            "long article first page",
        );
        send_pause(&mut client, b"\x1b[6~");
        send_pause(&mut client, b"\x1b[5~");
        send_pause(&mut client, b"\x1b[B");
        send_pause(&mut client, b"\x1b[A");
        checks.step(
            &mut client,
            Some(b"\x1b[F"),
            "Line-60 pagercontent",
            5000,
            "End shows the article tail",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[H"),
            "Line-01 pagercontent",
            5000,
            "Home returns to the article head",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "● Hello E2E",
            5000,
            "left returns to the article list",
        );

        // Excerption directory is closed in this section
        checks.step(
            &mut client,
            Some(b"x"),
            "精华区未开放",
            5000,
            "excerption directory closed notice",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "● Hello E2E",
            5000,
            "closed excerption returns to the list",
        );

        // Favorite the first article (Home selects row 0), then delete the reply (row 2)
        send_pause(&mut client, b"\x1b[H");
        send_pause(&mut client, b"F");
        send_pause(&mut client, b"\x1b[B");
        send_pause(&mut client, b"\x1b[B");
        checks.step(
            &mut client,
            Some(b"d"),
            "真的要删除",
            5000,
            "delete confirmation",
        );
        checks.step(
            &mut client,
            Some(b"Y"),
            "按任意键继续",
            5000,
            "delete confirmation notice",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "● Hello E2E",
            5000,
            "deleted reply returns to the list",
        );

        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "E2E-Section",
            5000,
            "left returns to the section group",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(G) Quit",
            5000,
            "left returns to the main menu",
        );

        // User list and online list
        send_pause(&mut client, b"I");
        checks.step(&mut client, Some(b"\r"), "(U) Users", 5000, "info menu");
        checks.step(
            &mut client,
            Some(b"\r"),
            "E2EUser",
            5000,
            "user list shows the seeded user",
        );
        send_pause(&mut client, b"\x1b[B");
        send_pause(&mut client, b"\x1b[A");
        send_pause(&mut client, b"\x1b[6~");
        send_pause(&mut client, b"\x1b[5~");
        checks.step(
            &mut client,
            Some(b"s"),
            "查找谁",
            5000,
            "user search prompt",
        );
        checks.step(
            &mut client,
            Some(b"e2eu\r"),
            "上站",
            5000,
            "search shows the user detail",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "E2EUser",
            5000,
            "user detail returns to the user list",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(U) Users",
            5000,
            "left returns to the info menu",
        );
        send_pause(&mut client, b"O");
        checks.step(
            &mut client,
            Some(b"\r"),
            "e2euser",
            5000,
            "online user list shows the session",
        );
        send_pause(&mut client, b"\x1b[B");
        send_pause(&mut client, b"\x1b[A");
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(U) Users",
            5000,
            "left returns to the info menu",
        );
        send_pause(&mut client, b"F");
        checks.step(
            &mut client,
            Some(b"\r"),
            "Hello E2E",
            5000,
            "favorite list shows the favorited topic",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(U) Users",
            5000,
            "left returns from the favorite list",
        );
        send_pause(&mut client, b"N");
        checks.step(
            &mut client,
            Some(b"\r"),
            "Ctrl-X",
            5000,
            "intro editor opens",
        );
        checks.step(
            &mut client,
            Some(b"E2E intro line"),
            "E2E intro line",
            5000,
            "intro text is typed in the editor",
        );
        checks.step(&mut client, Some(&[0x18]), "(S)", 5000, "intro save prompt");
        checks.step(
            &mut client,
            Some(b"S\r"),
            "按任意键继续",
            5000,
            "intro save confirmation",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "(U) Users",
            5000,
            "intro returns to the info menu",
        );
        send_pause(&mut client, b"G");
        checks.step(
            &mut client,
            Some(b"\r"),
            "请输入需要编辑的签名档编号",
            5000,
            "sign slot prompt",
        );
        checks.step(
            &mut client,
            Some(b"1\r"),
            "Ctrl-X",
            5000,
            "sign editor opens",
        );
        checks.step(
            &mut client,
            Some(b"E2E sign line"),
            "E2E sign line",
            5000,
            "sign text is typed in the editor",
        );
        checks.step(&mut client, Some(&[0x18]), "(S)", 5000, "sign save prompt");
        checks.step(
            &mut client,
            Some(b"S\r"),
            "按任意键继续",
            5000,
            "sign save confirmation",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "(U) Users",
            5000,
            "sign returns to the info menu",
        );
        send_pause(&mut client, b"S");
        checks.step(
            &mut client,
            Some(b"\r"),
            "● Hello E2E",
            5000,
            "locate action opens the section article list",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(U) Users",
            5000,
            "left returns from locate to the info menu",
        );
        send_pause(&mut client, b"D");
        checks.step(
            &mut client,
            Some(b"\r"),
            "请输入需要编辑的文件编号",
            5000,
            "data manager asks for a file number",
        );
        checks.step(
            &mut client,
            Some(b"0\r"),
            "(U) Users",
            5000,
            "invalid data file number returns to the info menu",
        );
        checks.that(
            run_sql(
                &pool,
                "UPDATE section_config SET ex_menu_tm = NOW() WHERE SID = 1",
            )
            .await,
            "set section gen_ex timestamp",
        );
        send_pause(&mut client, b"R");
        checks.step(
            &mut client,
            Some(b"\r"),
            "已发送指令",
            5000,
            "reloadconf reports the signal",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "(U) Users",
            5000,
            "reloadconf returns to the info menu",
        );
        sleep_ms(400);
        send_pause(&mut client, b"T");
        checks.step(
            &mut client,
            Some(b"\r"),
            "(1) Locate E2E",
            5000,
            "top10 menu opens with its item",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(U) Users",
            5000,
            "left closes the top10 menu",
        );
        send_pause(&mut client, b"V");
        checks.step(
            &mut client,
            Some(b"\r"),
            "更新日志",
            5000,
            "version pager opens",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[F"),
            "按任意键继续",
            5000,
            "version reaches its end",
        );
        checks.step(
            &mut client,
            Some(b" "),
            "(U) Users",
            5000,
            "version returns to the info menu",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(G) Quit",
            5000,
            "left returns to the main menu",
        );

        // Open the gen_ex directory loaded by the SIGHUP reload and read its excerption article
        send_pause(&mut client, b"E");
        checks.step(
            &mut client,
            Some(b"\r"),
            "E2E-Section",
            5000,
            "section group re-entered for ex directory",
        );
        checks.step(
            &mut client,
            Some(b"\r"),
            "● Hello E2E",
            5000,
            "article list re-entered for ex directory",
        );
        checks.step(
            &mut client,
            Some(b"x"),
            "Hello E2E",
            5000,
            "open gen_ex directory",
        );
        checks.step(
            &mut client,
            Some(b"\r"),
            "bold",
            5000,
            "view excerption article from the directory",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "Hello E2E",
            5000,
            "left returns from reader to the ex menu",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "● Hello E2E",
            5000,
            "left closes the ex menu",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "E2E-Section",
            5000,
            "left returns to the section group",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(G) Quit",
            5000,
            "left returns to the main menu before the hopper",
        );

        // Station hopper: menu navigation and relay to the fake remote site. The port's shuttle
        // is built in, so this part always runs (C only ran it when libbbs.so was present).
        send_pause(&mut client, b"S");
        checks.step(&mut client, Some(b"\r"), "(N) Net", 5000, "service menu");
        checks.step(
            &mut client,
            Some(b"\r"),
            "TestSite",
            5000,
            "bbs_net station menu",
        );
        send_pause(&mut client, b"\x1b[C");
        send_pause(&mut client, b"\x1b[D");
        send_pause(&mut client, b"\x1b[B");
        send_pause(&mut client, b"\x1b[A");
        checks.step(
            &mut client,
            Some(b"\r"),
            "REMOTE_BANNER",
            10000,
            "relay connects and shows the remote banner",
        );
        checks.step(
            &mut client,
            Some(b"PING\r"),
            "PONG",
            5000,
            "client input reaches the remote site",
        );
        checks.step(
            &mut client,
            Some(b"QUIT\r"),
            "BYE",
            5000,
            "remote reply reaches the client",
        );
        checks.step(
            &mut client,
            None,
            "TestSite",
            8000,
            "relay returns to the station menu",
        );
        checks.step(
            &mut client,
            Some(&[0x03]),
            "(N) Net",
            5000,
            "Ctrl+C leaves the station menu",
        );
        checks.step(
            &mut client,
            Some(b"\x1b[D"),
            "(G) Quit",
            5000,
            "left returns to the main menu",
        );

        // Logout
        send_pause(&mut client, b"G");
        checks.step(
            &mut client,
            Some(b"\r"),
            "按任意键继续",
            5000,
            "goodbye notice",
        );
        send_pause(&mut client, b" ");
        checks.that(wait_eof(&mut client, 5000), "session closes after logout");
        drop(client);
        sleep_ms(200);

        // The C test kills its forked loader child here and checks the restart log lines. The
        // port's loader is an in-process task, so there is no child to find or kill.

        // Authentication failures over telnet
        {
            // Wrong password once, then the correct password in the same session
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some("e2euser\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "retry username prompt",
                );
                checks.step(
                    &mut client,
                    Some("wrongpass\r".as_bytes()),
                    "错误的用户名或密码",
                    5000,
                    "wrong password is reported",
                );
                checks.step(
                    &mut client,
                    Some("e2euser\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "retry password prompt",
                );
                checks.step(
                    &mut client,
                    Some("e2epass\r".as_bytes()),
                    "次上站",
                    8000,
                    "correct password after retry logs in",
                );
                checks.step(
                    &mut client,
                    Some(b" "),
                    "(G) Quit",
                    5000,
                    "retry login reaches the main menu",
                );
                send_pause(&mut client, b"G");
                checks.step(
                    &mut client,
                    Some(b"\r"),
                    "按任意键继续",
                    5000,
                    "retry logout notice",
                );
                send_pause(&mut client, b" ");
                checks.that(
                    wait_eof(&mut client, 5000),
                    "retry session closes after logout",
                );
                drop(client);
                sleep_ms(200);
            }

            // Three wrong passwords lock the account
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                for attempt in 0..3 {
                    checks.step(
                        &mut client,
                        Some("e2elock\r".as_bytes()),
                        "请输入密码",
                        5000,
                        "lock test username",
                    );
                    if attempt < 2 {
                        checks.step(
                            &mut client,
                            Some("wrongp\r".as_bytes()),
                            "错误的用户名或密码",
                            5000,
                            "wrong password is reported",
                        );
                    } else {
                        checks.step(
                            &mut client,
                            Some("wrongp\r".as_bytes()),
                            "曾经有三次输入密码",
                            5000,
                            "third failure shows the login error notice",
                        );
                    }
                }
                send_pause(&mut client, b" ");
                checks.that(wait_eof(&mut client, 5000), "failed login session closes");
                drop(client);
                sleep_ms(200);
            }
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some("e2elock\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "locked account username",
                );
                checks.step(
                    &mut client,
                    Some("e2epass\r".as_bytes()),
                    "账户存在多次失败登陆尝试",
                    5000,
                    "locked account is refused",
                );
                drop(client);
                sleep_ms(200);
            }

            // Too many recent failures from the same subnet block every account
            let mut sql = String::from(
                "INSERT INTO user_err_login_log (username, password, login_dt, login_ip) VALUES ",
            );
            for k in 0..10 {
                if k > 0 {
                    sql.push(',');
                }
                sql.push_str(&format!("('e2esrc{k}', 'wrongpass', NOW(), '127.0.0.1')"));
            }
            checks.that(
                run_sql(&pool, &sql).await,
                "synthetic failed login rows are seeded",
            );
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some("e2euser\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "source limit username",
                );
                checks.step(
                    &mut client,
                    Some("e2epass\r".as_bytes()),
                    "来源存在多次失败登陆尝试",
                    5000,
                    "source failure limit blocks login",
                );
                drop(client);
                sleep_ms(200);
            }
            checks.that(
                run_sql(
                    &pool,
                    "DELETE FROM user_err_login_log WHERE username LIKE 'e2esrc%'",
                )
                .await,
                "synthetic failed login rows are removed",
            );

            // Disabled login, expired account, moderator over telnet and the registration notice
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some("e2edeny\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "disabled user username",
                );
                checks.step(
                    &mut client,
                    Some("e2epass\r".as_bytes()),
                    "无权登陆",
                    5000,
                    "p_login=0 user is refused",
                );
                drop(client);
                sleep_ms(200);
            }
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some("e2edead\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "expired account username",
                );
                checks.step(
                    &mut client,
                    Some("e2epass\r".as_bytes()),
                    "永远离开了我们的世界",
                    5000,
                    "expired life account is refused",
                );
                drop(client);
                sleep_ms(200);
            }
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some("e2emod\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "moderator telnet username",
                );
                checks.step(
                    &mut client,
                    Some("e2epass\r".as_bytes()),
                    "必须使用SSH方式登录",
                    5000,
                    "moderator is refused on telnet",
                );
                drop(client);
                sleep_ms(200);
            }
            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some(b"new\r"),
                    "填写注册单前",
                    5000,
                    "new user opens the registration EULA",
                );
                checks.step(
                    &mut client,
                    Some(b" "),
                    E2E_EULA_START,
                    5000,
                    "registration EULA text opens",
                );
                checks.step(
                    &mut client,
                    Some(b"\x1b[F"),
                    "按任意键继续",
                    5000,
                    "registration EULA text reaches its end",
                );
                checks.step(
                    &mut client,
                    Some(b" "),
                    "是否接受",
                    5000,
                    "registration EULA prompt",
                );
                checks.step(
                    &mut client,
                    Some(b"A"),
                    "新用户注册",
                    5000,
                    "EULA acceptance opens the registration form",
                );
                drop(client);
                sleep_ms(200);
            }

            if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                checks.step(
                    &mut client,
                    Some(b"new\r"),
                    "填写注册单前",
                    5000,
                    "telnet registration EULA intro",
                );
                checks.step(
                    &mut client,
                    Some(b" "),
                    E2E_EULA_START,
                    5000,
                    "telnet registration EULA text",
                );
                checks.step(
                    &mut client,
                    Some(b"\x1b[F"),
                    "按任意键继续",
                    5000,
                    "telnet registration EULA text ends",
                );
                checks.step(
                    &mut client,
                    Some(b" "),
                    "是否接受",
                    5000,
                    "telnet registration EULA prompt",
                );
                checks.step(
                    &mut client,
                    Some(b"A"),
                    "新用户注册",
                    5000,
                    "telnet registration form opens",
                );
                checks.step(
                    &mut client,
                    Some(b"e2ereg1\r"),
                    "昵称: ",
                    5000,
                    "telnet registration username",
                );
                checks.step(
                    &mut client,
                    Some(b"RegOne\r"),
                    "姓名: ",
                    5000,
                    "telnet registration nickname",
                );
                checks.step(
                    &mut client,
                    Some(b"RegOne\r"),
                    "性别(M-男/F-女): ",
                    5000,
                    "telnet registration realname",
                );
                checks.step(
                    &mut client,
                    Some(b"M\r"),
                    "公开性别?(Y/n) ",
                    5000,
                    "telnet registration gender",
                );
                checks.step(
                    &mut client,
                    Some(b"Y\r"),
                    "邮件地址: ",
                    5000,
                    "telnet registration public gender",
                );
                checks.step(
                    &mut client,
                    Some(b"e2ereg1@example.com\r"),
                    "出生日期(YYYY-MM-DD): ",
                    5000,
                    "telnet registration email",
                );
                checks.step(
                    &mut client,
                    Some(b"2000-01-01\r"),
                    "QQ号码(可留空): ",
                    5000,
                    "telnet registration birthday",
                );
                checks.step(
                    &mut client,
                    Some(b"123456\r"),
                    "注册成功",
                    5000,
                    "telnet registration succeeds",
                );
                sleep_ms(250);
                send_pause(&mut client, b" ");
                checks.that(
                    wait_eof(&mut client, 5000),
                    "telnet registration session closes after success prompt",
                );
                drop(client);
                sleep_ms(200);

                let body = query_string(
                    &pool,
                    "SELECT body FROM email WHERE toemail = 'e2ereg1@example.com' ORDER BY ID DESC LIMIT 1",
                )
                .await
                .unwrap_or_default();
                let temp_password = extract_temp_password(&body).unwrap_or_default();
                checks.that(
                    !temp_password.is_empty(),
                    "telnet registration email contains a 10-character temporary password",
                );
                checks.that(
                    query_long(
                        &pool,
                        &format!(
                            "SELECT COUNT(*) FROM user_list WHERE username = 'e2ereg1' \
                             AND temp_password = SHA2('{temp_password}', 256) AND password = '' \
                             AND verified = 0"
                        ),
                    )
                    .await
                        == 1,
                    "telnet registration stores the emailed temporary password hashed",
                );

                if let Some(mut client) = open_telnet_login(&mut checks, bbsd_port) {
                    checks.step(
                        &mut client,
                        Some(b"e2ereg1\r"),
                        "请输入密码",
                        5000,
                        "telnet temp password username prompt",
                    );
                    checks.step(
                        &mut client,
                        Some(format!("{temp_password}\r").as_bytes()),
                        "请输入新密码",
                        5000,
                        "telnet temporary password login opens password change",
                    );
                    checks.step(
                        &mut client,
                        Some(b"weak\r"),
                        "新密码不符合格式或复杂性要求",
                        5000,
                        "telnet rejects a weak new password",
                    );
                    checks.step(
                        &mut client,
                        Some(b"Abcd1234\r"),
                        "再次输入新密码",
                        5000,
                        "telnet new password is accepted for confirmation",
                    );
                    checks.step(
                        &mut client,
                        Some(b"Wrong1234\r"),
                        "两次输入的密码不一致",
                        5000,
                        "telnet mismatched confirmation is rejected",
                    );
                    checks.step(
                        &mut client,
                        Some(b"Abcd1234\r"),
                        "再次输入新密码",
                        5000,
                        "telnet mismatch restarts the new password field",
                    );
                    checks.step(
                        &mut client,
                        Some(b"Abcd1234\r"),
                        "密码修改成功",
                        5000,
                        "telnet password change succeeds",
                    );
                    sleep_ms(250);
                    send_pause(&mut client, b" ");
                    checks.that(
                        wait_eof(&mut client, 5000),
                        "telnet temp password session closes after password change",
                    );
                }

                checks.that(
                    query_long(
                        &pool,
                        "SELECT COUNT(*) FROM user_list WHERE username = 'e2ereg1' \
                         AND password = SHA2('Abcd1234', 256) AND temp_password = '' \
                         AND verified = 1",
                    )
                    .await
                        == 1,
                    "telnet password change updates the permanent password",
                );
                checks.that(
                    query_long(
                        &pool,
                        "SELECT COUNT(*) FROM user_pubinfo p JOIN user_list u ON u.UID = p.UID \
                         WHERE u.username = 'e2ereg1' AND p.life >= 150",
                    )
                    .await
                        == 1,
                    "telnet password change raises life to at least 150",
                );
            }
        }

        // A user whose previous login predates the EULA is asked to accept it and sent back
        // to log in
        match connect_tcp(bbsd_port) {
            Ok(mut client) => {
                checks.that(true, "EULA session connects");
                let (ok, _) = wait_marker(&mut client, b"[U]: ", 8000);
                checks.that(ok, "EULA charset prompt");
                checks.step(
                    &mut client,
                    Some(b"U\r"),
                    "[V]: ",
                    5000,
                    "EULA UTF-8 selection",
                );
                checks.step(
                    &mut client,
                    Some(b"F\r"),
                    "guest",
                    5000,
                    "EULA fixed width selection",
                );
                checks.step(
                    &mut client,
                    Some("e2eold\r".as_bytes()),
                    "请输入密码",
                    5000,
                    "EULA username",
                );
                checks.step(
                    &mut client,
                    Some("e2epass\r".as_bytes()),
                    "按任意键继续",
                    8000,
                    "EULA update notice",
                );
                checks.step(
                    &mut client,
                    Some(b" "),
                    E2E_EULA_START,
                    5000,
                    "EULA agreement text opens",
                );
                checks.step(
                    &mut client,
                    Some(b"\x1b[F"),
                    "按任意键继续",
                    5000,
                    "EULA text reaches its end",
                );
                checks.step(
                    &mut client,
                    Some(b" "),
                    "是否接受",
                    5000,
                    "EULA accept prompt",
                );
                checks.step(
                    &mut client,
                    Some(b"A"),
                    "按任意键继续",
                    5000,
                    "EULA accepted notice",
                );
                send_pause(&mut client, b" ");
                checks.that(
                    wait_eof(&mut client, 5000),
                    "EULA session closes after acceptance",
                );
                drop(client);
                sleep_ms(200);
            }
            Err(_) => checks.that(false, "EULA session connects"),
        }

        // Guest login skips the password and gets the shared guest privileges
        match connect_tcp(bbsd_port) {
            Ok(mut client) => {
                checks.that(true, "guest session connects");
                let (ok, _) = wait_marker(&mut client, b"[U]: ", 8000);
                checks.that(ok, "guest charset prompt");
                checks.step(
                    &mut client,
                    Some(b"U\r"),
                    "[V]: ",
                    5000,
                    "guest UTF-8 selection",
                );
                checks.step(
                    &mut client,
                    Some(b"F\r"),
                    "guest",
                    5000,
                    "guest fixed width selection",
                );
                checks.step(
                    &mut client,
                    Some(b"guest\r"),
                    "按任意键继续",
                    8000,
                    "guest login notice",
                );
                checks.step(&mut client, Some(b" "), "(G) Quit", 5000, "guest main menu");
                send_pause(&mut client, b"G");
                checks.step(
                    &mut client,
                    Some(b"\r"),
                    "按任意键继续",
                    5000,
                    "guest goodbye notice",
                );
                send_pause(&mut client, b" ");
                checks.that(
                    wait_eof(&mut client, 5000),
                    "guest session closes after logout",
                );
                drop(client);
                sleep_ms(200);
            }
            Err(_) => checks.that(false, "guest session connects"),
        }

        // SSH session as a section moderator: charset and width prompts still run, then the
        // SSH welcome; resize the pty and toggle excerption on the first article twice
        {
            checks.that(
                !ssh_password_auth(ssh_port, "e2emod", "badpass").await,
                "SSH rejects a wrong password",
            );
            match ssh_open(ssh_port, "e2emod", "e2epass").await {
                Ok(mut sc) => {
                    checks.that(true, "SSH client connects and authenticates");
                    let (ok, _) = sc.wait_marker(b"[U]: ", 8000).await;
                    checks.that(ok, "SSH charset prompt");
                    sc.step(
                        &mut checks,
                        Some(b"U\r"),
                        "[V]: ",
                        5000,
                        "SSH UTF-8 selection",
                    )
                    .await;
                    sc.step(
                        &mut checks,
                        Some(b"F\r"),
                        "ssh方式访问",
                        8000,
                        "SSH welcome notice",
                    )
                    .await;
                    sc.step(&mut checks, Some(b" "), "次上站", 5000, "SSH top notice")
                        .await;
                    sc.step(&mut checks, Some(b" "), "(G) Quit", 5000, "SSH main menu")
                        .await;

                    sc.send_pause(b"E").await;
                    sc.step(
                        &mut checks,
                        Some(b"\r"),
                        "E2E-Section",
                        5000,
                        "SSH section group menu",
                    )
                    .await;
                    sc.step(
                        &mut checks,
                        Some(b"\r"),
                        "● Hello E2E",
                        5000,
                        "SSH section article list",
                    )
                    .await;

                    // Toggle excerption on the first article: on then off
                    sc.send_pause(b"m").await;
                    sleep_ms(300);
                    sc.send_pause(b"m").await;
                    sleep_ms(300);

                    let extra = sc.handle.channel_open_session().await;
                    checks.that(
                        extra.is_err(),
                        "SSH refuses a second channel on the same session",
                    );

                    // Notify the requested pty size change; the menu is redrawn at the new size
                    checks.that(
                        sc.window_change(100, 30).await,
                        "SSH window-change request is accepted",
                    );
                    sc.step(
                        &mut checks,
                        None,
                        "\x1b[30;0H",
                        5000,
                        "SSH resize redraws the list at 30 rows",
                    )
                    .await;

                    sc.send_pause(b"\x1b[D").await;
                    sc.step(
                        &mut checks,
                        None,
                        "E2E-Section",
                        5000,
                        "SSH left returns to the section group",
                    )
                    .await;
                    sc.send_pause(b"\x1b[D").await;
                    sc.step(
                        &mut checks,
                        None,
                        "(G) Quit",
                        5000,
                        "SSH left returns to the main menu",
                    )
                    .await;

                    sc.send_pause(b"G").await;
                    sc.step(
                        &mut checks,
                        Some(b"\r"),
                        "按任意键继续",
                        5000,
                        "SSH goodbye notice",
                    )
                    .await;
                    sc.send_pause(b" ").await;
                    checks.that(sc.wait_eof(5000).await, "SSH session closes after logout");
                    sc.close().await;
                    sleep_ms(200);
                }
                Err(err) => {
                    println!("SSH open error: {err}");
                    checks.that(false, "SSH client connects and authenticates");
                }
            }
        }

        // SSH guest login bypasses password authentication and gets the guest menu
        match ssh_open(ssh_port, "guest", "ignored").await {
            Ok(mut sc) => {
                checks.that(true, "SSH guest authenticates without a password");
                let (ok, _) = sc.wait_marker(b"[U]: ", 8000).await;
                checks.that(ok, "SSH guest charset prompt");
                sc.step(
                    &mut checks,
                    Some(b"U\r"),
                    "[V]: ",
                    5000,
                    "SSH guest UTF-8 selection",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"F\r"),
                    "ssh方式访问",
                    8000,
                    "SSH guest welcome notice",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    "按任意键继续",
                    5000,
                    "SSH guest top notice",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    "(G) Quit",
                    5000,
                    "SSH guest main menu",
                )
                .await;
                sc.send_pause(b"G").await;
                sc.step(
                    &mut checks,
                    Some(b"\r"),
                    "按任意键继续",
                    5000,
                    "SSH guest goodbye notice",
                )
                .await;
                sc.send_pause(b" ").await;
                checks.that(
                    sc.wait_eof(5000).await,
                    "SSH guest session closes after logout",
                );
                sc.close().await;
                sleep_ms(200);
            }
            Err(err) => {
                println!("SSH guest open error: {err}");
                checks.that(false, "SSH guest authenticates without a password");
            }
        }

        // SSH user "new" with any password enters the registration flow
        match ssh_open(ssh_port, "new", "anything").await {
            Ok(mut sc) => {
                checks.that(true, "SSH new user authenticates with any password");
                let (ok, _) = sc.wait_marker(b"[U]: ", 8000).await;
                checks.that(ok, "SSH new user charset prompt");
                sc.step(
                    &mut checks,
                    Some(b"U\r"),
                    "[V]: ",
                    5000,
                    "SSH new user UTF-8 selection",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"F\r"),
                    "ssh方式访问",
                    8000,
                    "SSH new user welcome notice",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    "填写注册单前",
                    5000,
                    "SSH new user opens the registration EULA",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    E2E_EULA_START,
                    5000,
                    "SSH registration EULA text opens",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"\x1b[F"),
                    "按任意键继续",
                    5000,
                    "SSH registration EULA text reaches its end",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    "是否接受",
                    5000,
                    "SSH registration EULA accept prompt",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"A"),
                    "新用户注册",
                    5000,
                    "SSH EULA acceptance opens the registration form",
                )
                .await;
                sc.close().await;
                sleep_ms(200);
            }
            Err(err) => {
                println!("SSH new user open error: {err}");
                checks.that(false, "SSH new user authenticates with any password");
            }
        }

        // SSH registration success -> email temporary password -> new SSH login -> change password
        match ssh_open(ssh_port, "new", "anything").await {
            Ok(mut sc) => {
                checks.that(true, "SSH registration user authenticates as new");
                let (ok, _) = sc.wait_marker(b"[U]: ", 8000).await;
                checks.that(ok, "SSH registration charset prompt");
                sc.step(
                    &mut checks,
                    Some(b"U\r"),
                    "[V]: ",
                    5000,
                    "SSH registration UTF-8 selection",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"F\r"),
                    "ssh方式访问",
                    8000,
                    "SSH registration welcome notice",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    "填写注册单前",
                    5000,
                    "SSH registration EULA intro",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    E2E_EULA_START,
                    5000,
                    "SSH registration EULA text opens",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"\x1b[F"),
                    "按任意键继续",
                    5000,
                    "SSH registration EULA text ends",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b" "),
                    "是否接受",
                    5000,
                    "SSH registration EULA accept prompt",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"A"),
                    "新用户注册",
                    5000,
                    "SSH registration form opens",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"e2ereg2\r"),
                    "昵称: ",
                    5000,
                    "SSH registration username",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"RegTwo\r"),
                    "姓名: ",
                    5000,
                    "SSH registration nickname",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"RegTwo\r"),
                    "性别(M-男/F-女): ",
                    5000,
                    "SSH registration realname",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"M\r"),
                    "公开性别?(Y/n) ",
                    5000,
                    "SSH registration gender",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"Y\r"),
                    "邮件地址: ",
                    5000,
                    "SSH registration public gender",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"e2ereg2@example.com\r"),
                    "出生日期(YYYY-MM-DD): ",
                    5000,
                    "SSH registration email",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"2000-01-01\r"),
                    "QQ号码(可留空): ",
                    5000,
                    "SSH registration birthday",
                )
                .await;
                sc.step(
                    &mut checks,
                    Some(b"123456\r"),
                    "注册成功",
                    5000,
                    "SSH registration succeeds",
                )
                .await;
                sleep_ms(250);
                sc.send_pause(b" ").await;
                checks.that(
                    sc.wait_eof(5000).await,
                    "SSH registration session closes after success prompt",
                );
                sc.close().await;
                sleep_ms(300);

                let body = query_string(
                    &pool,
                    "SELECT body FROM email WHERE toemail = 'e2ereg2@example.com' ORDER BY ID DESC LIMIT 1",
                )
                .await
                .unwrap_or_default();
                let temp_password = extract_temp_password(&body).unwrap_or_default();
                checks.that(
                    !temp_password.is_empty(),
                    "SSH registration email contains a 10-character temporary password",
                );
                checks.that(
                    query_long(
                        &pool,
                        &format!(
                            "SELECT COUNT(*) FROM user_list WHERE username = 'e2ereg2' \
                             AND temp_password = SHA2('{temp_password}', 256) AND password = '' \
                             AND verified = 0"
                        ),
                    )
                    .await
                        == 1,
                    "SSH registration stores the emailed temporary password hashed",
                );

                match ssh_open(ssh_port, "e2ereg2", &temp_password).await {
                    Ok(mut sc) => {
                        checks.that(
                            true,
                            "SSH login with the emailed temporary password authenticates",
                        );
                        let (ok, _) = sc.wait_marker(b"[U]: ", 8000).await;
                        checks.that(ok, "SSH temp login charset prompt");
                        sc.step(
                            &mut checks,
                            Some(b"U\r"),
                            "[V]: ",
                            5000,
                            "SSH temp login UTF-8 selection",
                        )
                        .await;
                        sc.step(
                            &mut checks,
                            Some(b"F\r"),
                            "ssh方式访问",
                            8000,
                            "SSH temp login welcome notice",
                        )
                        .await;
                        sc.step(
                            &mut checks,
                            Some(b" "),
                            "请输入新密码",
                            5000,
                            "SSH temporary password login opens password change",
                        )
                        .await;
                        sc.step(
                            &mut checks,
                            Some(b"Xyzw9876\r"),
                            "再次输入新密码",
                            5000,
                            "SSH new password is accepted for confirmation",
                        )
                        .await;
                        sc.step(
                            &mut checks,
                            Some(b"Xyzw9876\r"),
                            "密码修改成功",
                            5000,
                            "SSH password change succeeds",
                        )
                        .await;
                        sleep_ms(250);
                        sc.send_pause(b" ").await;
                        checks.that(
                            sc.wait_eof(5000).await,
                            "SSH password change session closes afterwards",
                        );
                        sc.close().await;
                    }
                    Err(err) => {
                        println!("SSH temp login error: {err}");
                        checks.that(
                            false,
                            "SSH login with the emailed temporary password authenticates",
                        );
                    }
                }

                checks.that(
                    query_long(
                        &pool,
                        "SELECT COUNT(*) FROM user_list WHERE username = 'e2ereg2' \
                         AND password = SHA2('Xyzw9876', 256) AND temp_password = '' \
                         AND verified = 1",
                    )
                    .await
                        == 1,
                    "SSH password change updates the permanent password",
                );
                checks.that(
                    query_long(
                        &pool,
                        "SELECT COUNT(*) FROM user_pubinfo p JOIN user_list u ON u.UID = p.UID \
                         WHERE u.username = 'e2ereg2' AND p.life >= 150",
                    )
                    .await
                        == 1,
                    "SSH password change raises life to at least 150",
                );
                checks.that(
                    query_long(
                        &pool,
                        "SELECT COUNT(*) FROM user_login_log l JOIN user_list u ON u.UID = l.UID \
                         WHERE u.username = 'e2ereg2'",
                    )
                    .await
                        == 1,
                    "SSH password change records a login log",
                );
            }
            Err(err) => {
                println!("SSH registration open error: {err}");
                checks.that(false, "SSH registration user authenticates as new");
            }
        }

        // WebSocket handshake rejects malformed requests
        {
            let cases = [
                (
                    "POST / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
                    "405 Method Not Allowed",
                    "WS rejects a non-GET handshake",
                ),
                (
                    "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n",
                    "400 Bad Request",
                    "WS rejects a handshake without a key",
                ),
                (
                    "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 12\r\n\r\n",
                    "426 Upgrade Required",
                    "WS rejects an unsupported version",
                ),
            ];
            for (req, marker, what) in cases {
                match connect_tcp(ws_port) {
                    Ok(mut hfd) => {
                        checks.that(true, "WS bad handshake connects");
                        if write_all(&mut hfd, req.as_bytes()).is_err() {
                            checks.that(false, what);
                        } else {
                            let (ok, _) = wait_marker(&mut hfd, marker.as_bytes(), 5000);
                            checks.that(ok, what);
                        }
                        drop(hfd);
                    }
                    Err(_) => checks.that(false, "WS bad handshake connects"),
                }
            }
        }

        // WebSocket session: handshake, password login over masked frames, section list,
        // resize control message and logout
        match ws_connect(ws_port) {
            Ok(mut wc) => {
                checks.that(true, "WebSocket handshake succeeds");
                let (ok, _) = wc.wait_marker(b"guest", 8000);
                checks.that(ok, "WS login prompt");
                wc.step(
                    &mut checks,
                    Some("e2euser\r".as_bytes()),
                    0x2,
                    "请输入密码",
                    5000,
                    "WS username prompt",
                );
                wc.step(
                    &mut checks,
                    Some("e2epass\r".as_bytes()),
                    0x2,
                    "次上站",
                    8000,
                    "WS login notice",
                );
                wc.step(
                    &mut checks,
                    Some(b" "),
                    0x2,
                    "(G) Quit",
                    5000,
                    "WS main menu",
                );
                wc.step(
                    &mut checks,
                    Some(b"resize:100x30"),
                    0x1,
                    "(G) Quit",
                    5000,
                    "WS resize control redraws the menu",
                );

                wc.send_pause(b"E");
                wc.step(
                    &mut checks,
                    Some(b"\r"),
                    0x2,
                    "E2E-Section",
                    5000,
                    "WS section group menu",
                );
                wc.step(
                    &mut checks,
                    Some(b"\r"),
                    0x2,
                    "● Hello E2E",
                    5000,
                    "WS section article list",
                );
                wc.send_pause(b"\x1b[D");
                wc.step(
                    &mut checks,
                    None,
                    0x2,
                    "E2E-Section",
                    5000,
                    "WS left returns to the section group",
                );
                wc.send_pause(b"\x1b[D");
                wc.step(
                    &mut checks,
                    None,
                    0x2,
                    "(G) Quit",
                    5000,
                    "WS left returns to the main menu",
                );

                wc.send_pause(b"S");
                wc.step(
                    &mut checks,
                    Some(b"\r"),
                    0x2,
                    "(N) Net",
                    5000,
                    "WS service menu",
                );
                wc.step(
                    &mut checks,
                    Some(b"\r"),
                    0x2,
                    "TestSite",
                    5000,
                    "WS bbs_net station menu",
                );
                wc.step(
                    &mut checks,
                    Some(b"\r"),
                    0x2,
                    "REMOTE_BANNER",
                    10000,
                    "WS relay shows the remote banner",
                );
                wc.step(
                    &mut checks,
                    Some(b"PING\r"),
                    0x2,
                    "PONG",
                    5000,
                    "WS relay forwards client input",
                );
                wc.step(
                    &mut checks,
                    Some(b"QUIT\r"),
                    0x2,
                    "BYE",
                    5000,
                    "WS relay returns the remote reply",
                );
                wc.step(
                    &mut checks,
                    None,
                    0x2,
                    "TestSite",
                    8000,
                    "WS relay returns to the station menu",
                );
                wc.step(
                    &mut checks,
                    Some(&[0x03]),
                    0x2,
                    "(N) Net",
                    5000,
                    "WS Ctrl+C leaves the station menu",
                );
                wc.send_pause(b"\x1b[D");
                wc.step(
                    &mut checks,
                    None,
                    0x2,
                    "(G) Quit",
                    5000,
                    "WS left returns to the main menu",
                );

                wc.send_pause(b"G");
                wc.step(
                    &mut checks,
                    Some(b"\r"),
                    0x2,
                    "按任意键继续",
                    5000,
                    "WS goodbye notice",
                );
                sleep_ms(STEP_PAUSE_MS);
                let _ = wc.send_frame(0x2, b" ");
                checks.that(
                    wait_eof(&mut wc.stream, 5000),
                    "WS session closes after logout",
                );
                wc.close();
                sleep_ms(200);
            }
            Err(err) => {
                println!("WS connect error: {err}");
                checks.that(false, "WebSocket handshake succeeds");
            }
        }

        // A telnet session choosing GBK and variable width, after an invalid charset key
        // re-prompts
        match connect_tcp(bbsd_port) {
            Ok(mut client) => {
                checks.that(true, "GBK charset test telnet connects");
                let (ok, _) = wait_marker(&mut client, b"[U]: ", 15000);
                checks.that(ok, "GBK session sees the charset prompt");
                send_pause(&mut client, b"Z");
                let (ok, _) = wait_marker(&mut client, b"[U]: ", 10000);
                checks.that(ok, "invalid charset key re-prompts");
                checks.step(
                    &mut client,
                    Some(b"G\r"),
                    "(V)",
                    10000,
                    "GBK selects and asks width mode",
                );
                checks.step(
                    &mut client,
                    Some(b"V\r"),
                    "E2EBBS",
                    10000,
                    "variable width selection reaches the welcome banner",
                );
                drop(client);
                sleep_ms(200);
            }
            Err(_) => checks.that(false, "GBK charset test telnet connects"),
        }

        // Database side effects of the sessions
        checks.that(
            query_long(&pool, "SELECT visit_count FROM user_pubinfo WHERE UID = 1").await >= 1,
            "login bumped user_pubinfo.visit_count",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM view_article_log WHERE UID = 1 AND AID = 1",
            )
            .await
                >= 1,
            "reading the article wrote view_article_log",
        );
        checks.that(
            query_long(&pool, "SELECT COUNT(*) FROM user_online WHERE UID = 1").await == 0,
            "logout removed the user_online row",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM user_pubinfo WHERE UID = 2 AND visit_count >= 1 \
                 AND last_login_dt >= DATE_SUB(NOW(), INTERVAL 1 DAY)",
            )
            .await
                == 1,
            "EULA acceptance recorded the new login time",
        );
        checks.that(
            query_long(&pool, "SELECT COUNT(*) FROM user_online").await == 0,
            "no session left an online row behind",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM bbs b JOIN bbs_content c ON b.CID = c.CID \
                 WHERE b.title = 'Post Title' AND c.content LIKE '%Posted body line%'",
            )
            .await
                == 1,
            "the posted article is stored with its body",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM bbs b JOIN bbs_content c ON b.CID = c.CID \
                 WHERE b.AID = 1 AND c.content LIKE '%修改本文%'",
            )
            .await
                == 1,
            "the modified article carries its modification notice",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM bbs b JOIN bbs_content c ON b.CID = c.CID \
                 WHERE b.title = 'Re: Hello E2E' AND b.TID = 1 AND b.visible = 0 \
                 AND b.m_del = 0 AND c.content LIKE '%的大作中提到%'",
            )
            .await
                == 1,
            "the reply was quoted, stored and deleted by its author",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM article_favorite WHERE UID = 1 AND AID = 1",
            )
            .await
                == 1,
            "the favorited topic is saved for the user",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT CAST(excerption AS SIGNED) FROM bbs WHERE AID = 1",
            )
            .await
                == 0,
            "excerption toggled on then off leaves the flag clear",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM bbs_article_op WHERE AID = 1 AND UID = 3 AND type = 'E'",
            )
            .await
                == 1
                && query_long(
                    &pool,
                    "SELECT COUNT(*) FROM bbs_article_op WHERE AID = 1 AND UID = 3 AND type = 'O'",
                )
                .await
                    == 1,
            "excerption toggles logged E and O operations by the moderator",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM user_pubinfo WHERE UID = 1 \
                 AND introduction LIKE '%E2E intro line%' AND sign_1 LIKE '%E2E sign line%'",
            )
            .await
                == 1,
            "intro and signature menu edits are stored",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM user_err_login_log WHERE username = 'e2euser'",
            )
            .await
                >= 1,
            "failed password attempt is recorded",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM user_err_login_log WHERE username = 'e2elock'",
            )
            .await
                == 3,
            "three failed attempts are recorded for the locked account",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM user_err_login_log WHERE username = 'e2emod'",
            )
            .await
                >= 1,
            "failed SSH password attempt is recorded",
        );
        checks.that(
            query_long(
                &pool,
                "SELECT COUNT(*) FROM user_err_login_log WHERE username LIKE 'e2esrc%'",
            )
            .await
                == 0,
            "synthetic source-limit rows were removed",
        );

        // SSH password authentication stops after the configured retry count
        let ssh_retries = ssh_password_retries(ssh_port, "e2esshretry", 3).await;
        if ssh_retries < 3 {
            println!("  SSH password retries observed: {ssh_retries}");
        }
        checks.that(
            ssh_retries >= 3,
            "SSH password attempts reach the retry limit",
        );
        {
            // The audit line is written by the session task after russh reports the last
            // failure; give a slow or instrumented build time to flush it.
            for _ in 0..100 {
                let err_buf = read_file_head(&log_dir.join("error.log")).unwrap_or_default();
                if err_buf.contains("SSH auth error, tried 3 times") {
                    break;
                }
                sleep_ms(100);
            }
        }

        // Daemon log shows the authenticated session and the relay
        if let Some(log_buf) = read_file_head(&log_dir.join("bbsd.log")) {
            checks.that(
                log_buf.contains("User [e2euser] authenticated successfully"),
                "bbsd log records the authentication",
            );
            checks.that(
                log_buf.contains("BBSNET connect to 127.0.0.1"),
                "bbsd log records the BBSNET connection",
            );
        } else {
            checks.that(false, "bbsd.log is readable");
        }
        if let Some(err_buf) = read_file_head(&log_dir.join("error.log")) {
            checks.that(
                err_buf.contains("SSH auth error, tried 3 times"),
                "error log records SSH auth retry exhaustion",
            );
        } else {
            checks.that(false, "error.log is readable");
        }

        // A second bbsd from the same install directory is refused while the first one holds
        // the lock
        {
            let second_out = log_dir.join("second.out");
            let second = spawn_bbsd(&bbsd_path, &second_out);
            match second {
                Ok(mut second_child) => {
                    checks.that(second_child.pid() > 0, "second bbsd forks");
                    let deadline = std::time::Instant::now() + Duration::from_secs(30);
                    let mut status = None;
                    while std::time::Instant::now() < deadline {
                        if let Ok(Some(st)) = second_child.try_wait() {
                            status = Some(st);
                            break;
                        }
                        sleep_ms(50);
                    }
                    if status.is_none() {
                        second_child.stop();
                    }
                    checks.that(status.is_some(), "second bbsd exits without hanging");
                    checks.that(
                        status
                            .as_ref()
                            .is_some_and(|st| st.code().is_some_and(|c| c != 0)),
                        "second bbsd refuses to start",
                    );
                    let err_buf = read_file_head(&log_dir.join("error.log")).unwrap_or_default();
                    checks.that(
                        err_buf.contains("another bbsd is running from this install directory"),
                        "lock contention is named in the error log",
                    );
                    let second_buf = read_file_head(&second_out).unwrap_or_default();
                    checks.that(
                        second_buf.contains("lbbs-rust "),
                        "second bbsd reports its identity before refusing",
                    );
                }
                Err(_) => {
                    checks.that(false, "second bbsd forks");
                }
            }
        }

        // Stop the running daemon, then a start without the EULA file must refuse through the
        // cleanup tail
        if let Some(mut child) = bbsd.take() {
            child.stop();
        }
        {
            let eula_path = data_dir.join("eula.txt");
            let eula_bak = data_dir.join("eula.txt.bak");
            let eula_var = var_dir.join("data/eula.txt");
            let eula_var_bak = var_dir.join("data/eula.txt.bak");
            // The daemon stats the seeded copy at var/data/eula.txt, so moving only the shipped
            // file aside would leave the started daemon's EULA in place.
            checks.that(
                std::fs::rename(&eula_path, &eula_bak).is_ok(),
                "EULA file is moved aside",
            );
            checks.that(
                std::fs::rename(&eula_var, &eula_var_bak).is_ok(),
                "seeded EULA copy is moved aside",
            );
            let refused_out = log_dir.join("refused.out");
            match spawn_bbsd(&bbsd_path, &refused_out) {
                Ok(mut refused_child) => {
                    checks.that(refused_child.pid() > 0, "refusing bbsd forks");
                    let deadline = std::time::Instant::now() + Duration::from_secs(30);
                    let mut status = None;
                    while std::time::Instant::now() < deadline {
                        if let Ok(Some(st)) = refused_child.try_wait() {
                            status = Some(st);
                            break;
                        }
                        sleep_ms(50);
                    }
                    if status.is_none() {
                        refused_child.stop();
                    }
                    checks.that(status.is_some(), "refusing bbsd exits without hanging");
                    checks.that(
                        status.as_ref().is_some_and(|st| st.code() == Some(1)),
                        "startup refusal exits with status 1",
                    );
                    let refused_buf = read_file_head(&refused_out).unwrap_or_default();
                    checks.that(
                        refused_buf.contains("bbsd: startup failed, see"),
                        "startup refusal names the error log",
                    );
                    let err_buf = read_file_head(&log_dir.join("error.log")).unwrap_or_default();
                    checks.that(
                        err_buf.contains("stat(var/data/eula.txt) error"),
                        "missing EULA is recorded in the error log",
                    );
                }
                Err(_) => checks.that(false, "refusing bbsd forks"),
            }
            checks.that(
                std::fs::rename(&eula_var_bak, &eula_var).is_ok(),
                "seeded EULA copy is restored",
            );
            checks.that(
                std::fs::rename(&eula_bak, &eula_path).is_ok(),
                "EULA file is restored",
            );
        }

        // A start without any SSH host key fails before the listeners are bound
        {
            let key_path = conf_dir.join("ssh_host_ed25519_key");
            let key_bak = conf_dir.join("ssh_host_ed25519_key.bak");
            checks.that(
                std::fs::rename(&key_path, &key_bak).is_ok(),
                "SSH host key is moved aside",
            );
            let failed_out = log_dir.join("keyless.out");
            match spawn_bbsd(&bbsd_path, &failed_out) {
                Ok(mut failed_child) => {
                    checks.that(failed_child.pid() > 0, "keyless bbsd forks");
                    let deadline = std::time::Instant::now() + Duration::from_secs(30);
                    let mut status = None;
                    while std::time::Instant::now() < deadline {
                        if let Ok(Some(st)) = failed_child.try_wait() {
                            status = Some(st);
                            break;
                        }
                        sleep_ms(50);
                    }
                    if status.is_none() {
                        failed_child.stop();
                    }
                    checks.that(status.is_some(), "keyless bbsd exits without hanging");
                    checks.that(
                        status.as_ref().is_some_and(|st| st.code() == Some(1)),
                        "server failure exits with status 1",
                    );
                    let failed_buf = read_file_head(&failed_out).unwrap_or_default();
                    // The port loads host keys in serve() before the listeners, so this is a
                    // startup refusal rather than C's net_server "server failed" wording.
                    checks.that(
                        failed_buf.contains("bbsd: startup failed, see"),
                        "missing host key names the error log",
                    );
                    let err_buf = read_file_head(&log_dir.join("error.log")).unwrap_or_default();
                    checks.that(
                        err_buf.contains("no valid SSH host key"),
                        "missing host key is recorded in the error log",
                    );
                }
                Err(_) => checks.that(false, "keyless bbsd forks"),
            }
            checks.that(
                std::fs::rename(&key_bak, &key_path).is_ok(),
                "SSH host key is restored",
            );
        }

        // A listener port already bound by another process makes startup fail through net_server
        {
            let blocker = bind_loopback_port(bbsd_port);
            checks.that(blocker.is_ok(), "blocker binds the telnet port");
            if let Ok(_blocker) = blocker {
                let busy_out = log_dir.join("busy.out");
                match spawn_bbsd(&bbsd_path, &busy_out) {
                    Ok(mut busy_child) => {
                        checks.that(busy_child.pid() > 0, "port-conflict bbsd forks");
                        let deadline = std::time::Instant::now() + Duration::from_secs(30);
                        let mut status = None;
                        while std::time::Instant::now() < deadline {
                            if let Ok(Some(st)) = busy_child.try_wait() {
                                status = Some(st);
                                break;
                            }
                            sleep_ms(50);
                        }
                        if status.is_none() {
                            busy_child.stop();
                        }
                        checks.that(status.is_some(), "port-conflict bbsd exits without hanging");
                        checks.that(
                            status.as_ref().is_some_and(|st| st.code() == Some(1)),
                            "port conflict exits with status 1",
                        );
                        let busy_buf = read_file_head(&busy_out).unwrap_or_default();
                        checks.that(
                            busy_buf.contains("bbsd: startup failed, see"),
                            "port conflict names the error log",
                        );
                        let err_buf =
                            read_file_head(&log_dir.join("error.log")).unwrap_or_default();
                        checks.that(
                            err_buf.contains("Failed to listen on 127.0.0.1:"),
                            "busy listener port is recorded in the error log",
                        );
                    }
                    Err(_) => checks.that(false, "port-conflict bbsd forks"),
                }
            }
        }
    }

    if let Some(mut child) = bbsd {
        child.stop();
    }
    if let Some(site) = fake_site {
        site.stop();
    }
    drop_tables(&pool).await;
    pool.close().await;
    let _ = std::fs::remove_dir_all(&sandbox);

    checks.finish();
}
