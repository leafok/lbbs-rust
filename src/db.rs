/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! MySQL access: the connection bootstrap of `src/database.c` plus the statements the
//! server issues, transcribed from `reference/sql_inventory.md`.
//!
//! Deliberate differences from the C original:
//!
//! * Values that were spliced into the SQL after an escape are bound as parameters instead.
//!   Since `e7b2133` every one of them goes through `db_escape_string()` (`database.c:38-48`),
//!   the wrapper that keeps `mysql_real_escape_string` out of the callers. The escape and
//!   MySQL's unescaping cancelled out, so the stored bytes are identical. The exceptions are
//!   the `LIKE` patterns and the `sign_N` column name, which cannot be bound and are built from
//!   validated input.
//! * The C server opened one connection per forked session and bracketed multi-statement
//!   work with `SET autocommit=0` / `BEGIN` / `COMMIT`. Here a small pool is shared by all
//!   tasks, and those blocks become a [`sqlx::Transaction`] passed to the `_tx` helpers.
//! * `db_open()` hands every handle the waits of `db_set_timeouts()` (`database.c:50-67`) before
//!   anything that can wait (`database.c:88-94`). sqlx offers no such control: a MySQL connection
//!   has no read or write timeout and no separate connect one, only the pool's `acquire_timeout`.
//!   The port spends the [`DB_IO_TIMEOUT`] figure on that wait, which is the one it can bound, and
//!   leaves the socket itself uncapped: a task parked in a read is the session the shutdown drain
//!   has to escalate over (`net_server.c:894-936`, mirrored by `Gateway::drain` in net.rs).
//! * Column aliases were added where the original selected a bare `UNIX_TIMESTAMP(...)`;
//!   the expressions themselves are unchanged.
//!
//! Timestamps never cross the wire as `DATETIME`: queries select `UNIX_TIMESTAMP()` and
//! write `NOW()`, so they stay correct under the session `time_zone` without any
//! client-side offset assumption.

use std::path::Path;
use std::time::Duration;

use sqlx::mysql::{MySqlConnectOptions, MySqlPool, MySqlPoolOptions, MySqlSslMode};
use sqlx::{MySql, QueryBuilder, Row, Transaction};

use crate::config::DbConfig;
use crate::paths::CONF_CA_CERT;

/// Sessions share this many connections; the C original used one per forked child.
const POOL_SIZE: u32 = 8;

/// How long a statement against a [`Db::detached`] handle may wait for its first connection.
/// sqlx caps `acquire`, including the connection attempt, at the pool's 30 s default, and the
/// cost of failing that attempt is host-dependent: the empty host of an offline session is
/// refused in microseconds by one resolver and retried through a whole search list by another.
const DETACHED_ACQUIRE_TIMEOUT: Duration = Duration::from_millis(100);

/// `DB_io_timeout_second` (`database.h:35`), the value C installs as both `DB_read_timeout` (`:55`)
/// and `DB_write_timeout` (`database.h:56`, `database.c:32-33`) beside the
/// three-second `DB_connect_timeout` (`database.h:34`, `database.c:31`) it hands to the client
/// before the first packet moves.
const DB_IO_TIMEOUT: Duration = Duration::from_secs(10);

/// `mysql_set_character_set(db, "utf8")`: utf8mb3, which decides the collation used by the
/// string comparison in `check_user` and rejects 4-byte sequences. Not interchangeable
/// with the tables' utf8mb4.
const WIRE_CHARSET: &str = "utf8";

/// `user_online.SID` is `varchar(32)`, and the web application keys on the prefix the C
/// server wrote, so per-session identifiers extend it.
pub const SID_PREFIX: &str = "Telnet_Process_";

/// `SQL_BUFFER_LEN` from `include/database.h`, the C side's largest statement.
pub const SQL_BUFFER_LEN: usize = 10240;

/// How many rows one of the incremental `INSERT IGNORE` statements carries. The C writers
/// count this out inline — `(i + 1) % 100 == 0` (`article_view_log.c:161`) and
/// `cnt_pending_add >= 100` (`xor_id_list.c:233`) — and both use the same number, so the
/// port names it once. The increment that holds these rows is capped at
/// [`crate::viewlog::MAX_VIEWED_AID_INC_CNT`], which is a multiple of it.
const ROWS_PER_STATEMENT: usize = 100;

#[derive(Debug, Clone)]
pub struct Db {
    pool: MySqlPool,
}

impl Db {
    /// `connect_db()` (`database.c`): the C client asks for the server's default port.
    /// `db_use_tls` off (the default) selects `SSL_MODE_DISABLED`; on selects
    /// `SSL_MODE_VERIFY_CA` when `conf/ca_cert.pem` exists and `SSL_MODE_PREFERRED`
    /// otherwise. MariaDB Connector/C >= 3.4 verifies the server certificate even when
    /// TLS is off, so the C client also clears `MYSQL_OPT_SSL_VERIFY_SERVER_CERT` for
    /// `db_use_tls 0` (`database.c`, since v1.16.1); `MySqlSslMode::Disabled` sends no
    /// TLS request at all, the same outcome.
    ///
    /// sqlx appends `PIPES_AS_CONCAT,NO_ENGINE_SUBSTITUTION` to `@@sql_mode` by default. The
    /// C client never touched `sql_mode`, so both are switched off to leave the session on
    /// the server's own setting: whether an over-long `bbs.title` is truncated or rejected
    /// follows from that, and the port must not change it.
    pub fn options(db: &DbConfig, ca_cert: &Path) -> MySqlConnectOptions {
        let options = MySqlConnectOptions::new()
            .host(&db.host)
            .username(&db.username)
            .password(&db.password)
            .database(&db.database)
            .charset(WIRE_CHARSET)
            .timezone(db.timezone.clone())
            .pipes_as_concat(false)
            .no_engine_substitution(false);

        if !db.use_tls {
            options.ssl_mode(MySqlSslMode::Disabled)
        } else if ca_cert.exists() {
            options.ssl_mode(MySqlSslMode::VerifyCa).ssl_ca(ca_cert)
        } else {
            options.ssl_mode(MySqlSslMode::Preferred)
        }
    }

    pub async fn connect(db: &DbConfig) -> Result<Db, sqlx::Error> {
        let pool = MySqlPoolOptions::new()
            .max_connections(POOL_SIZE)
            .acquire_timeout(DB_IO_TIMEOUT)
            .connect_with(Self::options(db, Path::new(CONF_CA_CERT())))
            .await?;
        Ok(Db { pool })
    }

    /// A handle that opens its first connection on the first query, so a value that only
    /// has to exist — a [`crate::session::Session`] under test, say — can be built without
    /// a server.
    ///
    /// Its acquisition is capped at [`DETACHED_ACQUIRE_TIMEOUT`] instead of the pool default:
    /// what an unreachable address costs is a property of the host's resolver and firewall,
    /// not of this handle, and a screen that issues a statement per paint would otherwise sit
    /// in a wait no caller of it can afford. The live daemon uses [`Db::connect`].
    pub fn detached(db: &DbConfig) -> Db {
        Db {
            pool: MySqlPoolOptions::new()
                .acquire_timeout(DETACHED_ACQUIRE_TIMEOUT)
                .connect_lazy_with(Self::options(db, Path::new(CONF_CA_CERT()))),
        }
    }

    pub fn pool(&self) -> &MySqlPool {
        &self.pool
    }

    /// The C idiom `SET autocommit=0; BEGIN;` … `COMMIT;`.
    pub async fn begin(&self) -> Result<Transaction<'_, MySql>, sqlx::Error> {
        self.pool.begin().await
    }

    pub async fn ping(&self) -> Result<(), sqlx::Error> {
        sqlx::query("SELECT 1")
            .execute(&self.pool)
            .await
            .map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// Bulk load: `section_list_loader.c`
// ---------------------------------------------------------------------------

/// `load_section_config_from_db` (`backend_leafok_loader.c:237-268`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SectionRow {
    #[sqlx(rename = "SID")]
    pub sid: i16,
    #[sqlx(rename = "sname")]
    pub sname: Option<String>,
    #[sqlx(rename = "title")]
    pub title: Option<String>,
    #[sqlx(rename = "CID")]
    pub cid: i16,
    #[sqlx(rename = "read_user_level")]
    pub read_user_level: i16,
    #[sqlx(rename = "write_user_level")]
    pub write_user_level: i16,
    /// `section_config.enable * section_class.enable`, which MySQL widens to `int unsigned`.
    /// The original feeds it through `atoi` and only tests it for truth (`backend_leafok_loader.c:404`), and the
    /// product of two `tinyint unsigned` flags is 0 or 1, so it is read as a flag.
    #[sqlx(rename = "enable")]
    pub enable: bool,
    #[sqlx(rename = "ex_menu_tm")]
    pub ex_menu_tm: Option<i64>,
    /// `section_config.sort_order` (`backend_leafok_loader.c:265`).
    #[sqlx(rename = "section_sort_order")]
    pub section_sort_order: Option<i32>,
    /// `section_class.cname` (`backend_leafok_loader.c:265`).
    #[sqlx(rename = "class_name")]
    pub class_name: Option<String>,
    /// `section_class.title` (`backend_leafok_loader.c:265`).
    #[sqlx(rename = "class_title")]
    pub class_title: Option<String>,
    /// `section_class.sort_order` (`backend_leafok_loader.c:265`).
    #[sqlx(rename = "class_sort_order")]
    pub class_sort_order: Option<i32>,
    /// `ex_article_count` (`backend_leafok_loader.c:266`, v1.16): visible digest articles.
    #[sqlx(rename = "ex_article_count")]
    pub ex_article_count: Option<i32>,
}

/// One row of the article bulk load (`:219-225`), content included.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ArticleRow {
    #[sqlx(rename = "AID")]
    pub aid: i32,
    #[sqlx(rename = "TID")]
    pub tid: i32,
    #[sqlx(rename = "SID")]
    pub sid: i16,
    #[sqlx(rename = "CID")]
    pub cid: i32,
    #[sqlx(rename = "UID")]
    pub uid: i32,
    #[sqlx(rename = "visible")]
    pub visible: bool,
    #[sqlx(rename = "excerption")]
    pub excerption: bool,
    #[sqlx(rename = "ontop")]
    pub ontop: bool,
    #[sqlx(rename = "lock")]
    pub lock: bool,
    #[sqlx(rename = "transship")]
    pub transship: bool,
    #[sqlx(rename = "attachment_count")]
    pub attachment_count: i32,
    #[sqlx(rename = "username")]
    pub username: Option<String>,
    #[sqlx(rename = "nickname")]
    pub nickname: Option<String>,
    #[sqlx(rename = "title")]
    pub title: Option<String>,
    #[sqlx(rename = "sub_dt")]
    pub sub_dt: Option<i64>,
    #[sqlx(rename = "sub_ip")]
    pub sub_ip: Option<String>,
    #[sqlx(rename = "content")]
    pub content: Option<String>,
}

/// One row of `bbs_article_op`; the letter is the whole state transition.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OpRow {
    #[sqlx(rename = "MID")]
    pub mid: i32,
    #[sqlx(rename = "AID")]
    pub aid: i32,
    #[sqlx(rename = "type")]
    pub kind: String,
}

/// The new CID and content of a modified article (`:433`); the CID change is what
/// invalidates the rendered file.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct ContentRow {
    #[sqlx(rename = "CID")]
    pub cid: i32,
    #[sqlx(rename = "sub_ip")]
    pub sub_ip: Option<String>,
    #[sqlx(rename = "content")]
    pub content: Option<String>,
}

/// One row of the section-master query: the board the master belongs to and the name, which is
/// `NULL` only if `user_list` holds one (`:87-94`).
#[derive(Debug, Clone, sqlx::FromRow)]
struct SectionMasterRow {
    #[sqlx(rename = "SID")]
    sid: i16,
    username: Option<String>,
}

/// `char master_list[(BBS_username_max_len + 1) * 3 + 1]` (`backend_leafok_loader.c:244`): one
/// run of up to three masters, the NUL excluded.
const MASTER_LIST_BYTES: usize = crate::paths::MASTER_LIST_BYTES;

/// `strncat(dst, src, sizeof(master_list) - 1 - strnlen(dst, sizeof(master_list)))`.
fn append_bounded(dst: &mut String, src: &str, cap: usize) {
    let room = cap.saturating_sub(dst.len());
    // `strncat` counts bytes and can split a UTF-8 sequence; `user_list.username` is
    // `varchar(20)` of `utf8mb4`, so the port drops the partial character rather than keep
    // invalid UTF-8. Registered usernames are ASCII, where the two agree.
    let mut end = room.min(src.len());
    while end > 0 && !src.is_char_boundary(end) {
        end -= 1;
    }
    dst.push_str(&src[..end]);
}

/// `backend_leafok_loader.c:343-353`: the board's masters become one `"name "`-separated string,
/// each append bounded by the room left in the buffer, so a third long name is cut short and
/// loses its trailing space. `user_list.username` is `varchar(20)`, wider than the 12 the buffer
/// budgets, which is what makes the truncation reachable; a `NULL` name is skipped, as C's
/// `strncat` of a `NULL` pointer is not something the port reproduces.
///
/// Both inputs are ascending by `SID`, so one cursor walks the masters: rows of a board that
/// `section_config` no longer lists are dropped as the cursor passes them.
pub fn master_lists(sids: &[i16], masters: &[(i16, Option<String>)]) -> Vec<String> {
    let mut lists = Vec::with_capacity(sids.len());
    let mut at = 0;
    for &sid in sids {
        while at < masters.len() && masters[at].0 < sid {
            at += 1;
        }
        let mut list = String::new();
        while at < masters.len() && masters[at].0 == sid {
            if let Some(name) = masters[at].1.as_deref() {
                append_bounded(&mut list, name, MASTER_LIST_BYTES);
                append_bounded(&mut list, " ", MASTER_LIST_BYTES);
            }
            at += 1;
        }
        lists.push(list);
    }
    lists
}

impl Db {
    pub async fn sections(&self) -> Result<Vec<SectionRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT section_config.SID, sname, section_config.title, section_config.CID,
                    read_user_level, write_user_level,
                    section_config.enable * section_class.enable AS enable,
                    UNIX_TIMESTAMP(ex_menu_tm) AS ex_menu_tm,
                    section_config.sort_order AS section_sort_order,
                    section_class.cname AS class_name,
                    section_class.title AS class_title,
                    section_class.sort_order AS class_sort_order,
                    (SELECT COUNT(*) FROM bbs WHERE bbs.SID = section_config.SID AND bbs.visible AND bbs.gen_ex) AS ex_article_count
             FROM section_config INNER JOIN section_class ON section_config.CID = section_class.CID
             ORDER BY section_config.SID",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Every board's masters in one query (`backend_leafok_loader.c:285-292`): the window numbers each
    /// board's rows in C's old per-board order — `major DESC, begin_dt ASC` — and `rn <= 3` is that
    /// query's `LIMIT 3`, so one round trip replaces one per section_config row. The result comes
    /// back ordered by `(SID, rn)`, which is what lets [`master_lists`] merge it into the ascending
    /// config rows the way the reference walks them.
    pub async fn masters(&self) -> Result<Vec<(i16, Option<String>)>, sqlx::Error> {
        let rows: Vec<SectionMasterRow> = sqlx::query_as(
            "SELECT SID, username FROM (SELECT section_master.SID AS SID, user_list.username AS username,
                       ROW_NUMBER() OVER (PARTITION BY section_master.SID
                                          ORDER BY section_master.major DESC, section_master.begin_dt ASC) AS rn
                     FROM section_master INNER JOIN user_list ON section_master.UID = user_list.UID
                     WHERE section_master.enable AND (NOW() BETWEEN section_master.begin_dt AND section_master.end_dt)
                   ) AS masters
             WHERE rn <= 3 ORDER BY SID, rn",
        )
        .fetch_all(&self.pool)
        .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.sid, row.username))
            .collect())
    }

    /// Keyset pagination over `AID`, which is sparse (`:224`).
    pub async fn articles_from(
        &self,
        from_aid: i32,
        limit: i32,
    ) -> Result<Vec<ArticleRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT bbs.AID, TID, SID, bbs.CID, UID, visible, excerption, ontop, `lock`, transship,
                    attachment_count, username, nickname, title, UNIX_TIMESTAMP(sub_dt) AS sub_dt,
                    sub_ip, bbs_content.content
             FROM bbs INNER JOIN bbs_content ON bbs.CID = bbs_content.CID
             WHERE bbs.AID >= ? ORDER BY bbs.AID LIMIT ?",
        )
        .bind(from_aid)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }

    /// The incremental watermark (`:325`).
    pub async fn last_op_id(&self) -> Result<Option<i32>, sqlx::Error> {
        sqlx::query("SELECT MID FROM bbs_article_op ORDER BY MID DESC LIMIT 1")
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.and_then(|r| r.try_get("MID").ok()))
    }

    /// Ops to replay (`:373-377`). `'A'` is excluded because new articles arrive through the
    /// `AID` scan, and replaying it would insert them twice.
    pub async fn ops_after(&self, mid: i32, limit: i32) -> Result<Vec<OpRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT MID, AID, type FROM bbs_article_op WHERE MID > ? AND type NOT IN ('A') ORDER BY MID LIMIT ?",
        )
        .bind(mid)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
    }

    /// Re-read for op `'M'` (`:433`).
    pub async fn article_content(&self, aid: i32) -> Result<Option<ContentRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT bbs.CID, sub_ip, bbs_content.content
             FROM bbs INNER JOIN bbs_content ON bbs.CID = bbs_content.CID WHERE bbs.AID = ?",
        )
        .bind(aid)
        .fetch_optional(&self.pool)
        .await
    }

    /// Re-read for op `'T'` (`:475`).
    pub async fn article_sid(&self, aid: i32) -> Result<Option<i16>, sqlx::Error> {
        sqlx::query("SELECT SID FROM bbs WHERE AID = ?")
            .bind(aid)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.and_then(|r| r.try_get("SID").ok()))
    }
}

// ---------------------------------------------------------------------------
// Users and presence: `user_list.c`, `login.c`
// ---------------------------------------------------------------------------

/// The enabled roster (`backend_leafok_user_list.c:46-51`). The username ordering is load-bearing: it fixes both the
/// display order and the index the binary search runs over.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserRow {
    #[sqlx(rename = "UID")]
    pub uid: i32,
    #[sqlx(rename = "username")]
    pub username: String,
    #[sqlx(rename = "nickname")]
    pub nickname: Option<String>,
    /// `char(1)`; the C code reads its first byte.
    #[sqlx(rename = "gender")]
    pub gender: String,
    #[sqlx(rename = "gender_pub")]
    pub gender_pub: bool,
    #[sqlx(rename = "life")]
    pub life: i16,
    #[sqlx(rename = "exp")]
    pub exp: Option<i32>,
    #[sqlx(rename = "visit_count")]
    pub visit_count: i32,
    #[sqlx(rename = "signup_dt")]
    pub signup_dt: Option<i64>,
    #[sqlx(rename = "last_login_dt")]
    pub last_login_dt: Option<i64>,
    #[sqlx(rename = "last_logout_dt")]
    pub last_logout_dt: Option<i64>,
    #[sqlx(rename = "birthday")]
    pub birthday: Option<i64>,
    #[sqlx(rename = "introduction")]
    pub introduction: Option<String>,
}

/// A row of `user_online` (`:279-281`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct OnlineRow {
    #[sqlx(rename = "SID")]
    pub sid: String,
    #[sqlx(rename = "UID")]
    pub uid: i32,
    #[sqlx(rename = "ip")]
    pub ip: String,
    #[sqlx(rename = "current_action")]
    pub current_action: String,
    #[sqlx(rename = "login_tm")]
    pub login_tm: i64,
    #[sqlx(rename = "last_tm")]
    pub last_tm: Option<i64>,
}

/// `load_user_info` (`backend_leafok_login.c:822-842`). All five columns answer `NULL` in the schema, which is what
/// the five `row[i] == NULL` tests of `backend_leafok_login.c:519-528` are for.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct PubInfoRow {
    #[sqlx(rename = "life")]
    pub life: Option<i16>,
    #[sqlx(rename = "last_login_dt")]
    pub last_login_dt: Option<i64>,
    #[sqlx(rename = "user_timezone")]
    pub user_timezone: Option<String>,
    #[sqlx(rename = "exp")]
    pub exp: Option<i32>,
    #[sqlx(rename = "nickname")]
    pub nickname: Option<String>,
    /// `user_pubinfo.visit_count` (`backend_leafok_login.c:829`, v1.16).
    #[sqlx(rename = "visit_count")]
    pub visit_count: Option<i32>,
}

impl Db {
    pub async fn roster(&self) -> Result<Vec<UserRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT user_list.UID AS UID, username, nickname, gender, gender_pub, life, exp, visit_count,
                    UNIX_TIMESTAMP(signup_dt) AS signup_dt,
                    UNIX_TIMESTAMP(last_login_dt) AS last_login_dt,
                    UNIX_TIMESTAMP(last_logout_dt) AS last_logout_dt,
                    UNIX_TIMESTAMP(birthday) AS birthday, `introduction`
             FROM user_list INNER JOIN user_pubinfo ON user_list.UID = user_pubinfo.UID
                            INNER JOIN user_reginfo ON user_list.UID = user_reginfo.UID
             WHERE enable ORDER BY username",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// The online list over the last `window` seconds, most recently active first.
    pub async fn online(&self, window: i64) -> Result<Vec<OnlineRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT SID, UID, ip, current_action, UNIX_TIMESTAMP(login_tm) AS login_tm,
                    UNIX_TIMESTAMP(last_tm) AS last_tm
             FROM user_online WHERE last_tm >= SUBDATE(NOW(), INTERVAL ? SECOND) ORDER BY last_tm DESC",
        )
        .bind(window)
        .fetch_all(&self.pool)
        .await
    }

    /// The "login count" shown on the top page is the highest log id, not a row count
    /// (`backend_leafok_user_list.c:227`).
    pub async fn login_count(&self) -> Result<Option<i32>, sqlx::Error> {
        sqlx::query("SELECT ID FROM user_login_log ORDER BY ID DESC LIMIT 1")
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.and_then(|r| r.try_get("ID").ok()))
    }

    pub async fn pub_info(&self, uid: i32) -> Result<Option<PubInfoRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT life, UNIX_TIMESTAMP(last_login_dt) AS last_login_dt, user_timezone, exp, nickname, visit_count
             FROM user_pubinfo WHERE UID = ?",
        )
        .bind(uid)
        .fetch_optional(&self.pool)
        .await
    }

    pub async fn visit_log(&self, ip: &str) -> Result<(), sqlx::Error> {
        sqlx::query("INSERT INTO visit_log(dt, IP) VALUES(NOW(), ?)")
            .bind(ip)
            .execute(&self.pool)
            .await
            .map(|_| ())
    }

    /// `user_online_login`: insert, and the caller deletes on logout (`backend_leafok_login.c:622`).
    pub async fn online_login(&self, sid: &str, uid: i32, ip: &str) -> Result<(), sqlx::Error> {
        sqlx::query(
            "INSERT INTO user_online(SID, UID, ip, current_action, login_tm, last_tm)
             VALUES(?, ?, ?, 'LOGIN', NOW(), NOW())",
        )
        .bind(sid)
        .bind(uid)
        .bind(ip)
        .execute(&self.pool)
        .await
        .map(|_| ())
    }

    pub async fn online_delete(&self, sid: &str) -> Result<(), sqlx::Error> {
        sqlx::query("DELETE FROM user_online WHERE SID = ?")
            .bind(sid)
            .execute(&self.pool)
            .await
            .map(|_| ())
    }

    /// `user_online_update`: the current action doubles as the idle heartbeat.
    ///
    /// Most callers pass a section name, which is text a user picked when the section was
    /// created, so C concatenates it into the statement after `db_escape_string`
    /// (`backend_leafok_login.c:630-638`); a bound parameter is the same guarantee with no buffer to size.
    pub async fn online_action(&self, sid: &str, action: &str) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE user_online SET current_action = ?, last_tm = NOW() WHERE SID = ?")
            .bind(action)
            .bind(sid)
            .execute(&self.pool)
            .await
            .map(|_| ())
    }

    /// The logout bookkeeping (`backend_leafok_login.c:982`): one exp per 300 seconds online, capped at
    /// 288, computed by the server from the two timestamps.
    pub async fn online_logout(&self, uid: i32) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE user_pubinfo SET exp = exp + FLOOR(LEAST(TIMESTAMPDIFF(SECOND,
                 GREATEST(last_login_dt, IF(last_logout_dt IS NULL, last_login_dt, last_logout_dt)), NOW())
                 / 60 / 5, 12 * 24)), last_logout_dt = NOW() WHERE UID = ?",
        )
        .bind(uid)
        .execute(&self.pool)
        .await
        .map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// Login: `backend_leafok_login.c:198-454`
// ---------------------------------------------------------------------------

/// The row `check_user` looks for (`:381`). The password is hashed by the server, so the
/// clear-text value is what travels to MySQL over the wire.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AccountRow {
    #[sqlx(rename = "UID")]
    pub uid: i32,
    #[sqlx(rename = "username")]
    pub username: String,
    #[sqlx(rename = "p_login")]
    pub p_login: bool,
    #[sqlx(rename = "normal_pass")]
    pub normal_pass: bool,
    #[sqlx(rename = "temp_pass")]
    pub temp_pass: bool,
}

/// Failures from any address in the same /24 within the throttle window (`:180`).
///
/// `pattern` is the client address with its last octet already replaced by `%`, which is
/// how the C code builds it; `login.c` adds no trailing wildcard.
pub async fn count_errors_by_ip(
    tx: &mut Transaction<'_, MySql>,
    minutes: i64,
    pattern: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query(
        "SELECT COUNT(*) AS err_count FROM user_err_login_log
         WHERE login_dt >= SUBDATE(NOW(), INTERVAL ? MINUTE) AND login_ip LIKE ?",
    )
    .bind(minutes)
    .bind(pattern)
    .fetch_one(&mut **tx)
    .await
    .and_then(|row| row.try_get("err_count").map_err(Into::into))
}

/// Failures against one account since its last successful login (`:334`).
pub async fn count_errors_by_user(
    tx: &mut Transaction<'_, MySql>,
    username: &str,
) -> Result<i64, sqlx::Error> {
    sqlx::query(
        "SELECT COUNT(*) AS err_count FROM user_err_login_log
         LEFT JOIN user_list ON user_err_login_log.username = user_list.username
         LEFT JOIN user_pubinfo ON user_list.UID = user_pubinfo.UID
         WHERE user_err_login_log.username = ?
           AND (user_err_login_log.login_dt >= user_pubinfo.last_login_dt
                OR user_pubinfo.last_login_dt IS NULL)",
    )
    .bind(username)
    .fetch_one(&mut **tx)
    .await
    .and_then(|row| row.try_get("err_count").map_err(Into::into))
}

pub async fn find_account(
    tx: &mut Transaction<'_, MySql>,
    username: &str,
    password: &str,
) -> Result<Option<AccountRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT UID, username, p_login,
                (password = SHA2(?, 256)) AS normal_pass,
                (temp_password = SHA2(?, 256)) AS temp_pass
         FROM user_list
         WHERE username = ? AND enable
           AND (password = SHA2(?, 256) OR temp_password = SHA2(?, 256))
         FOR UPDATE",
    )
    .bind(password)
    .bind(password)
    .bind(username)
    .bind(password)
    .bind(password)
    .fetch_optional(&mut **tx)
    .await
}

/// `backend_leafok_login.c:641-656` (v1.16): the address of this account's latest earlier
/// login, read before the new row is inserted.
pub async fn previous_login_ip(
    tx: &mut Transaction<'_, MySql>,
    uid: i32,
) -> Result<Option<String>, sqlx::Error> {
    sqlx::query(
        "SELECT login_ip FROM user_login_log WHERE UID = ? ORDER BY login_dt DESC, ID DESC LIMIT 1",
    )
    .bind(uid)
    .fetch_optional(&mut **tx)
    .await?
    .map(|row| row.try_get::<Option<String>, _>("login_ip"))
    .transpose()
    .map(|inner| inner.flatten())
}

pub async fn record_login(
    tx: &mut Transaction<'_, MySql>,
    uid: i32,
    ip: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO user_login_log(UID, login_dt, login_ip) VALUES(?, NOW(), ?)")
        .bind(uid)
        .bind(ip)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// The failure row. `user_err_login_log.password` holds the clear-text password in the
/// reference schema, which the web application's unlock flow depends on; storing it is
/// preserved rather than extended.
pub async fn record_login_error(
    tx: &mut Transaction<'_, MySql>,
    username: &str,
    password: &str,
    ip: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO user_err_login_log(username, password, login_dt, login_ip) VALUES(?, ?, NOW(), ?)",
    )
    .bind(username)
    .bind(password)
    .bind(ip)
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

impl Db {
    /// `backend_leafok_login.c:773`, run after the login transaction has committed.
    pub async fn mark_login(&self, uid: i32) -> Result<(), sqlx::Error> {
        sqlx::query("UPDATE user_pubinfo SET visit_count = visit_count + 1, last_login_dt = NOW() WHERE UID = ?")
            .bind(uid)
            .execute(&self.pool)
            .await
            .map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// Privileges: `user_priv.c:131-298`
// ---------------------------------------------------------------------------

/// The `verified` gate on posting and mailing (`user_priv.c:153`). No row means the account is not
/// verified, which is what clears the bits.
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct UserFlagsRow {
    #[sqlx(rename = "p_post")]
    pub p_post: bool,
    #[sqlx(rename = "p_msg")]
    pub p_msg: bool,
}

/// A section the user moderates (`:204`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MasterRow {
    #[sqlx(rename = "SID")]
    pub sid: i16,
    #[sqlx(rename = "major")]
    pub major: bool,
}

/// The per-section level gates, fetched once at startup (`:236`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct SectionLevelRow {
    #[sqlx(rename = "SID")]
    pub sid: i16,
    #[sqlx(rename = "exp_get")]
    pub exp_get: bool,
    #[sqlx(rename = "read_user_level")]
    pub read_user_level: i16,
    #[sqlx(rename = "write_user_level")]
    pub write_user_level: i16,
}

impl Db {
    pub async fn user_flags(&self, uid: i32) -> Result<Option<UserFlagsRow>, sqlx::Error> {
        sqlx::query_as("SELECT p_post, p_msg FROM user_list WHERE UID = ? AND verified")
            .bind(uid)
            .fetch_optional(&self.pool)
            .await
    }

    /// `major` of the first `admin_config` row: truthy means the major administrator,
    /// falsy a normal one (`:182`).
    pub async fn admin_major(&self, uid: i32) -> Result<Option<bool>, sqlx::Error> {
        sqlx::query(
            "SELECT major FROM admin_config WHERE UID = ? AND enable AND (NOW() BETWEEN begin_dt AND end_dt)",
        )
        .bind(uid)
        .fetch_optional(&self.pool)
        .await
        .map(|row| row.and_then(|r| r.try_get("major").ok()))
    }

    pub async fn masterships(&self, uid: i32) -> Result<Vec<MasterRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT section_master.SID, major FROM section_master
             INNER JOIN section_config ON section_master.SID = section_config.SID
             WHERE UID = ? AND section_master.enable AND section_config.enable
               AND (NOW() BETWEEN begin_dt AND end_dt)",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await
    }

    pub async fn section_levels(&self) -> Result<Vec<SectionLevelRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT SID, exp_get, read_user_level, write_user_level FROM section_config
             INNER JOIN section_class ON section_config.CID = section_class.CID
             WHERE section_config.enable AND section_class.enable ORDER BY SID",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// Sections the user is currently banned from posting in (`:283`).
    pub async fn banned_sids(&self, uid: i32) -> Result<Vec<i16>, sqlx::Error> {
        sqlx::query(
            "SELECT SID FROM ban_user_list WHERE UID = ? AND enable AND (NOW() BETWEEN ban_dt AND unban_dt)",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await
        .map(|rows| rows.into_iter().filter_map(|r| r.try_get("SID").ok()).collect())
    }

    /// `article_view_log_load` (`article_view_log.c:60-63`): every thread this reader has
    /// opened, ascending. The `ORDER BY` is what lets the C code binary-search its array, so
    /// it stays in the query rather than becoming a sort afterwards.
    pub async fn view_log_aids(&self, uid: i32) -> Result<Vec<i32>, sqlx::Error> {
        sqlx::query("SELECT AID FROM view_article_log WHERE UID = ? ORDER BY AID")
            .bind(uid)
            .fetch_all(&self.pool)
            .await
            .map(|rows| {
                rows.into_iter()
                    .filter_map(|r| r.try_get("AID").ok())
                    .collect()
            })
    }

    /// `article_view_log_save_inc` (`article_view_log.c:160-187`): the aids this session read,
    /// as [`ROWS_PER_STATEMENT`] `-row` statements. `INSERT IGNORE` because the key is
    /// `(AID, UID)` and a reader can reach the same thread from another session — or, after
    /// the merge C logs as a duplicate, from this one.
    ///
    /// The `VALUES ` keyword comes from `push_values`, so the header above stops at the
    /// column list where C's `snprintf` buffer kept going.
    pub async fn view_log_insert(&self, uid: i32, aids: &[i32]) -> Result<u64, sqlx::Error> {
        let mut affected = 0;

        for chunk in aids.chunks(ROWS_PER_STATEMENT) {
            let mut builder =
                QueryBuilder::<MySql>::new("INSERT IGNORE INTO view_article_log(AID, UID, dt)");
            builder.push_values(chunk.iter().copied(), |mut row, aid| {
                row.push_bind(aid).push_bind(uid).push("NOW()");
            });

            affected += builder.build().execute(&self.pool).await?.rows_affected() as u64;
        }

        Ok(affected)
    }

    /// `xor_id_list_load` (`xor_id_list.c:122-128`): the saved ids of one owner, ascending.
    /// The identifiers are constants at every call site, so naming them in the statement is
    /// the same SQL the C `snprintf` builds.
    pub async fn id_list_ids(
        &self,
        table: &str,
        owner_col: &str,
        id_col: &str,
        uid: i32,
    ) -> Result<Vec<i32>, sqlx::Error> {
        let sql = format!("SELECT {id_col} FROM {table} WHERE {owner_col} = ? ORDER BY {id_col}");
        sqlx::query(sqlx::AssertSqlSafe(sql))
            .bind(uid)
            .fetch_all(&self.pool)
            .await
            .map(|rows| {
                rows.into_iter()
                    .filter_map(|r| r.try_get::<i32, _>(0).ok())
                    .filter(|id| *id > 0)
                    .collect()
            })
    }

    /// `xor_id_list_save_inc` (`xor_id_list.c:171-285`): `INSERT IGNORE` for the new ids and
    /// `DELETE ... IN (...)` for the removed ones, batched like the C writer's 100-row pages.
    pub async fn id_list_update(
        &self,
        uid: i32,
        table: &str,
        owner_col: &str,
        id_col: &str,
        add: &[i32],
        remove: &[i32],
    ) -> Result<(u64, u64), sqlx::Error> {
        let mut inserted = 0;
        for chunk in add.chunks(ROWS_PER_STATEMENT) {
            let mut builder = QueryBuilder::<MySql>::new(format!(
                "INSERT IGNORE INTO {table}({owner_col}, {id_col})"
            ));
            builder.push_values(chunk.iter().copied(), |mut row, id| {
                row.push_bind(uid).push_bind(id);
            });
            inserted += builder.build().execute(&self.pool).await?.rows_affected() as u64;
        }

        let mut deleted = 0;
        for chunk in remove.chunks(ROWS_PER_STATEMENT) {
            let mut builder =
                QueryBuilder::<MySql>::new(format!("DELETE FROM {table} WHERE {owner_col} = "));
            builder.push_bind(uid).push(format!(" AND {id_col} IN ("));
            let mut separated = builder.separated(", ");
            for id in chunk.iter().copied() {
                separated.push_bind(id);
            }
            separated.push_unseparated(")");
            deleted += builder.build().execute(&self.pool).await?.rows_affected() as u64;
        }
        Ok((inserted, deleted))
    }

    /// `article_favor_load` (`xor_id_list.c:120-124`): the topic-root aids this account
    /// starred, ascending, with C's 10 001st-record cap dropped.
    pub async fn favor_aids(&self, uid: i32) -> Result<Vec<i32>, sqlx::Error> {
        sqlx::query("SELECT AID FROM article_favorite WHERE UID = ? ORDER BY AID")
            .bind(uid)
            .fetch_all(&self.pool)
            .await
            .map(|rows| {
                rows.into_iter()
                    .filter_map(|r| r.try_get("AID").ok())
                    .collect()
            })
    }

    /// `article_favor_save_inc` (`xor_id_list.c:168-277`): the stars added this session as
    /// batched `INSERT IGNORE`s, and the ones it removed as `DELETE ... AID IN (...)`
    /// statements, which is the pair C builds side by side in one walk of the increment.
    ///
    /// Both counts come back because the log line C writes needs them both:
    /// `Saved %d and deleted %d article_favorite records for uid=%d`.
    pub async fn favor_update(
        &self,
        uid: i32,
        add: &[i32],
        remove: &[i32],
    ) -> Result<(u64, u64), sqlx::Error> {
        let mut inserted = 0;

        for chunk in add.chunks(ROWS_PER_STATEMENT) {
            let mut builder =
                QueryBuilder::<MySql>::new("INSERT IGNORE INTO article_favorite(AID, UID)");
            builder.push_values(chunk.iter().copied(), |mut row, aid| {
                row.push_bind(aid).push_bind(uid);
            });

            inserted += builder.build().execute(&self.pool).await?.rows_affected() as u64;
        }

        let mut deleted = 0;

        for chunk in remove.chunks(ROWS_PER_STATEMENT) {
            let mut builder =
                QueryBuilder::<MySql>::new("DELETE FROM article_favorite WHERE UID = ");
            builder.push_bind(uid).push(" AND AID IN (");
            let mut separated = builder.separated(", ");
            for aid in chunk.iter().copied() {
                separated.push_bind(aid);
            }
            separated.push_unseparated(")");

            deleted += builder.build().execute(&self.pool).await?.rows_affected() as u64;
        }

        Ok((inserted, deleted))
    }

    /// `sign_1` … `sign_3` of `user_pubinfo` (`:233`), the three signature slots the C code
    /// addresses as `sign_%d`. A column name cannot be a bind parameter, so the statements
    /// are spelled out per slot rather than interpolated.
    pub async fn signature(&self, uid: i32, slot: SignSlot) -> Result<Option<String>, sqlx::Error> {
        sqlx::query(slot.query())
            .bind(uid)
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.and_then(|r| r.try_get("sign").ok()))
    }

    /// `SELECT introduction FROM user_pubinfo WHERE UID = %d` (`user_info_update.c:61`).
    pub async fn introduction(&self, uid: i32) -> Result<Option<Option<String>>, sqlx::Error> {
        one_text(
            "SELECT introduction FROM user_pubinfo WHERE UID = ?",
            uid,
            &self.pool,
        )
        .await
    }

    /// [`Db::signature`] with the two reasons `user_info_update.c:242-257` separates them: an
    /// empty signature is a NULL column, a missing row is the error of `:249`.
    pub async fn signature_row(
        &self,
        uid: i32,
        slot: SignSlot,
    ) -> Result<Option<Option<String>>, sqlx::Error> {
        one_text(slot.query(), uid, &self.pool).await
    }

    /// `SELECT game_money FROM user_pubinfo WHERE UID = %d FOR UPDATE` as `money_refresh`
    /// (`money.c:216-218`) runs it on a connection of its own, outside any transaction.
    pub async fn game_money(&self, uid: i32) -> Result<Option<i32>, sqlx::Error> {
        one_game_money(GAME_MONEY_FOR_UPDATE, uid, &self.pool).await
    }
}

/// The two statements `utils/game/money.c` writes out three times each: the `SELECT … FOR UPDATE`
/// of `:60-62`, `:150-152` and `:216-218`, and the `UPDATE` of `:96-98` and `:181-183`.
const GAME_MONEY_FOR_UPDATE: &str = "SELECT game_money FROM user_pubinfo WHERE UID = ? FOR UPDATE";
const UPDATE_GAME_MONEY: &str = "UPDATE user_pubinfo SET game_money = ? WHERE UID = ?";

/// The [`Db::game_money`] statement asked inside the transaction that
/// [`money_deposit`](crate::money::money_deposit) and
/// [`money_withdraw`](crate::money::money_withdraw) open, which is where C locks the row too.
pub async fn lock_game_money(
    tx: &mut Transaction<'_, MySql>,
    uid: i32,
) -> Result<Option<i32>, sqlx::Error> {
    let row = sqlx::query(GAME_MONEY_FOR_UPDATE)
        .bind(uid)
        .fetch_optional(&mut **tx)
        .await?;
    Ok(row.map(|r| r.try_get::<i32, _>(0)).transpose()?)
}

/// `UPDATE user_pubinfo SET game_money = %d WHERE UID = %d`, in the same transaction.
pub async fn update_game_money(
    tx: &mut Transaction<'_, MySql>,
    uid: i32,
    money: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query(UPDATE_GAME_MONEY)
        .bind(money)
        .bind(uid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// The `atoi(row[0])` of the three money readers. The `Option` is C's `mysql_fetch_row` test:
/// no row leaves `BBS_user_money` at its previous value (`:72-75`, `:162-165`, `:355-358`),
/// which is the case `:67-71`, `:157-161` and `:223-227` label `Get user money failed` when the
/// result set itself is missing. A NULL column is the one thing C would crash on at `atoi`.
async fn one_game_money(
    sql: &'static str,
    uid: i32,
    pool: &MySqlPool,
) -> Result<Option<i32>, sqlx::Error> {
    let row = sqlx::query(sql).bind(uid).fetch_optional(pool).await?;
    Ok(row.map(|r| r.try_get::<i32, _>(0)).transpose()?)
}

/// The one-column `SELECT` behind the two profile editors: the outer `Option` is C's
/// `mysql_fetch_row` test, which treats no row at all as the error of `:77-81` and `:385-388`;
/// the inner one is the NULL column that `row[0] ? row[0] : ""` (`:116`, `:381`) opens the
/// editor on. `sqlx` reads a `mediumtext` as `Option<String>` either way.
async fn one_text(
    sql: &'static str,
    uid: i32,
    pool: &MySqlPool,
) -> Result<Option<Option<String>>, sqlx::Error> {
    let rows = sqlx::query(sql).bind(uid).fetch_optional(pool).await?;
    rows.map(|row| row.try_get::<Option<String>, _>(0))
        .transpose()
}

/// The signature columns of `user_pubinfo`, addressed by index as in the original.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SignSlot {
    One,
    Two,
    Three,
}

impl SignSlot {
    pub fn column(self) -> &'static str {
        match self {
            SignSlot::One => "sign_1",
            SignSlot::Two => "sign_2",
            SignSlot::Three => "sign_3",
        }
    }

    pub fn query(self) -> &'static str {
        match self {
            SignSlot::One => "SELECT sign_1 AS sign FROM user_pubinfo WHERE UID = ?",
            SignSlot::Two => "SELECT sign_2 AS sign FROM user_pubinfo WHERE UID = ?",
            SignSlot::Three => "SELECT sign_3 AS sign FROM user_pubinfo WHERE UID = ?",
        }
    }

    /// The [`Db::update_signature`] of each slot, spelled out for the same reason as
    /// [`SignSlot::query`].
    pub fn update_query(self) -> &'static str {
        match self {
            SignSlot::One => "UPDATE user_pubinfo SET sign_1 = ? WHERE UID = ?",
            SignSlot::Two => "UPDATE user_pubinfo SET sign_2 = ? WHERE UID = ?",
            SignSlot::Three => "UPDATE user_pubinfo SET sign_3 = ? WHERE UID = ?",
        }
    }

    /// `sign_id` of `user_sign_edit` (`:336-339`): the number the screen asks for is one past
    /// the slot, and anything else is C's `ret = -1`.
    pub fn from_index(index: i64) -> Option<SignSlot> {
        match index {
            1 => Some(SignSlot::One),
            2 => Some(SignSlot::Two),
            3 => Some(SignSlot::Three),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// The write path: `article_del.c`, `article_post.c`
//
// Every statement here is one C `snprintf` + `mysql_query` pair. The C code opens a
// connection, switches it to `SET autocommit=0`, sends `BEGIN`, and reaches `COMMIT` only on
// the success path — an error `goto cleanup` ends in `mysql_close`, which rolls back. A
// [`Transaction`] that is dropped without `commit` does exactly the same, so the C failure
// ladder maps onto `?` without any explicit rollback.
// ---------------------------------------------------------------------------

/// The two flags `backend_leafok_article.c:420-422` re-reads from the database while holding the row.
#[derive(Debug, Clone, Copy, sqlx::FromRow)]
pub struct ArticleStatusRow {
    #[sqlx(rename = "visible")]
    pub visible: bool,
    #[sqlx(rename = "excerption")]
    pub excerption: bool,
}

/// `SELECT visible, excerption FROM bbs WHERE AID = %d FOR UPDATE`.
pub async fn lock_article_status(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
) -> Result<Option<ArticleStatusRow>, sqlx::Error> {
    sqlx::query_as("SELECT visible, excerption FROM bbs WHERE AID = ? FOR UPDATE")
        .bind(aid)
        .fetch_optional(&mut **tx)
        .await
}

/// `UPDATE bbs SET visible = 0, reply_count = 0, m_del = %d WHERE (AID = %d OR TID = %d) AND
/// visible` (`backend_leafok_article.c:452-456`): the whole thread at once, which is why `reply_count`
/// is zeroed rather than decremented. `m_del` is 0 for an author and 1 for a moderator.
pub async fn hide_thread(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
    m_del: i32,
) -> Result<u64, sqlx::Error> {
    sqlx::query("UPDATE bbs SET visible = 0, reply_count = 0, m_del = ? WHERE (AID = ? OR TID = ?) AND visible")
        .bind(m_del)
        .bind(aid)
        .bind(aid)
        .execute(&mut **tx)
        .await
        .map(|r| r.rows_affected())
}

/// `UPDATE bbs SET reply_count = reply_count - 1 WHERE AID = %d` (`backend_leafok_article.c:522-524`),
/// only for a reply; the topic root keeps the zeroed count from [`hide_thread`].
pub async fn dec_reply_count(tx: &mut Transaction<'_, MySql>, tid: i32) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE bbs SET reply_count = reply_count - 1 WHERE AID = ?")
        .bind(tid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// The five columns `article_excerption_set` re-reads from the row it locks: the author the
/// experience is billable to, the topic the price is read off, the board the row has to belong
/// to, and the flag the requested change is measured against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::FromRow)]
pub struct ExcerptionRow {
    #[sqlx(rename = "UID")]
    pub uid: i32,
    #[sqlx(rename = "TID")]
    pub tid: i32,
    #[sqlx(rename = "SID")]
    pub sid: i16,
    #[sqlx(rename = "transship")]
    pub transship: bool,
    #[sqlx(rename = "excerption")]
    pub excerption: bool,
}

/// `SELECT UID, TID, SID, transship, excerption FROM bbs WHERE AID = %d AND visible FOR UPDATE`
/// (`article_op.c:164-168`). No row is C's `ret = -2`: the `visible` in the `WHERE` is what makes a
/// post deleted since the list was draw look absent rather than merely hidden.
pub async fn lock_article_for_excerption(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
) -> Result<Option<ExcerptionRow>, sqlx::Error> {
    sqlx::query_as(
        "SELECT UID, TID, SID, transship, excerption FROM bbs WHERE AID = ? AND visible FOR UPDATE",
    )
    .bind(aid)
    .fetch_optional(&mut **tx)
    .await
}

/// `UPDATE bbs SET excerption = %d WHERE AID = %d` (`article_op.c:208-212`): the flag the digest
/// marker is drawn from, and the one [`article_del`](hide_thread) refuses to work on.
pub async fn set_excerption(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
    set: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE bbs SET excerption = ? WHERE AID = ?")
        .bind(i32::from(set))
        .bind(aid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// `UPDATE bbs SET gen_ex = 0, static = 0 WHERE AID = %d OR TID = %d` (`article_op.c:220-224`),
/// sent only on the way *out* of the digest: whatever the generator made of the thread, and the
/// flag that froze it, go with it. `static` is quoted because it is a keyword — the dump of the
/// table quotes it too.
pub async fn clear_generated_digest(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE bbs SET gen_ex = 0, `static` = 0 WHERE AID = ? OR TID = ?")
        .bind(aid)
        .bind(aid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// `DELETE FROM ex_file WHERE AID = %d` (`article_op.c:230-238`): the digest directory entry of a
/// topic head, dropped when the head leaves the digest. A reply has no entry of its own, so the
/// caller only sends this for `tid == 0`.
pub async fn delete_ex_dir(tx: &mut Transaction<'_, MySql>, aid: i32) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM ex_file WHERE AID = ?")
        .bind(aid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// `UPDATE upload_file SET UID = %d WHERE ref_AID = %d AND deleted = 0`
/// (`article_op.c:244-250`): the attachments of an excerpted post move to owner `0` — out of the
/// reach of the account that uploaded them, since the digest outlives it — and back to the author
/// when the flag comes off.
pub async fn reassign_attachments(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
    uid: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE upload_file SET UID = ? WHERE ref_AID = ? AND deleted = 0")
        .bind(uid)
        .bind(aid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// `UPDATE user_pubinfo SET exp = exp + %d WHERE UID = %d`, the one statement the post,
/// reply and delete paths all share. The delta is negative on a delete, and the C arithmetic
/// is signed `int` either way.
pub async fn add_exp(
    tx: &mut Transaction<'_, MySql>,
    uid: i32,
    delta: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE user_pubinfo SET exp = exp + ? WHERE UID = ?")
        .bind(delta)
        .bind(uid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// `INSERT INTO bbs_article_op(AID, UID, type, op_dt, op_ip)`: the audit letter — `A` for a
/// post or reply, `M` for an edit, `D` for an author delete, `X` for a moderator delete, and
/// `E`/`O` for putting an article into the digest and taking it out. The loader replays the
/// last two onto the pools ([`crate::loader`]), which is how a change made by one process
/// reached the others.
pub async fn log_article_op(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
    uid: i32,
    kind: char,
    ip: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO bbs_article_op(AID, UID, type, op_dt, op_ip) VALUES(?, ?, ?, NOW(), ?)",
    )
    .bind(aid)
    .bind(uid)
    .bind(kind.to_string())
    .bind(ip)
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

/// `INSERT INTO bbs_content(AID, content) values(%d, '%s')` and the `mysql_insert_id` that
/// follows it (`article_store.c:130-144`, the write transaction shared since `75c95cf`). A new
/// post inserts with `AID = 0` and
/// links the row afterwards, because the article id does not exist yet; a modification
/// inserts the new body with the article id it already has.
pub async fn insert_content(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
    content: &[u8],
) -> Result<i32, sqlx::Error> {
    sqlx::query("INSERT INTO bbs_content(AID, content) values(?, ?)")
        .bind(aid)
        // The column is `mediumblob`-compatible text; bytes keep a body that is not valid
        // UTF-8 — which a GBK terminal can produce — exactly as `mysql_real_escape_string`
        // passed it through.
        .bind(content)
        .execute(&mut **tx)
        .await
        // `(int32_t)mysql_insert_id(db)`: C truncates, and neither path checks for a zero id.
        .map(|r| r.last_insert_id() as i32)
}

/// `UPDATE bbs_content SET AID = %d WHERE CID = %d` (`article_store.c:228-242`).
pub async fn link_content(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
    cid: i32,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE bbs_content SET AID = ? WHERE CID = ?")
        .bind(aid)
        .bind(cid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// The fifteen columns of `INSERT INTO bbs(…)` (`article_store.c:40-47`).
/// `sub_dt`, `last_reply_dt` and the `NOW()` defaults are left to the server; `icon` is the
/// literal `1` both paths write.
#[derive(Debug, Clone)]
pub struct NewArticleRow {
    pub sid: i16,
    pub tid: i32,
    pub uid: i32,
    pub username: String,
    pub nickname: String,
    pub title: String,
    pub cid: i32,
    pub transship: bool,
    pub reply_note: bool,
    pub exp: i32,
    pub length: i32,
    pub ip: String,
}

/// `INSERT INTO bbs(…)`, returning the `mysql_insert_id` that becomes the new `AID`.
pub async fn insert_article(
    tx: &mut Transaction<'_, MySql>,
    row: &NewArticleRow,
) -> Result<i32, sqlx::Error> {
    // `article_store.c:112-115` (`3c13005`): username, nickname and title are cut to their
    // column's width in UTF-8 code points (20/20/80), and the source address to 45 bytes, before
    // they are bound — the same fields `str_utf8_prefix` (`str_process.c:414-453`) cuts in C.
    let username =
        &row.username.as_bytes()[..crate::text::utf8_prefix(row.username.as_bytes(), 20)];
    let nickname =
        &row.nickname.as_bytes()[..crate::text::utf8_prefix(row.nickname.as_bytes(), 20)];
    let title = &row.title.as_bytes()[..crate::text::utf8_prefix(row.title.as_bytes(), 80)];
    let ip = &row.ip.as_bytes()[..row.ip.len().min(45)];
    sqlx::query(
        "INSERT INTO bbs(SID, TID, UID, username, nickname, title, CID, transship, \
         sub_dt, sub_ip, reply_note, exp, last_reply_dt, icon, length) \
         VALUES(?, ?, ?, ?, ?, ?, ?, ?, NOW(), ?, ?, ?, NOW(), 1, ?)",
    )
    .bind(row.sid)
    .bind(row.tid)
    .bind(row.uid)
    .bind(username)
    .bind(nickname)
    .bind(title)
    .bind(row.cid)
    .bind(row.transship as i8)
    .bind(ip)
    .bind(row.reply_note as i8)
    .bind(row.exp)
    .bind(row.length)
    .execute(&mut **tx)
    .await
    .map(|r| r.last_insert_id() as i32)
}

/// `UPDATE bbs SET CID = %d, length = %d, reply_note = %d, excerption = 0 WHERE AID = %d`
/// (`article_modify` at `:608-610`). The explicit `excerption = 0` is C's belt-and-braces
/// against "a rare condition" in which an excerpted post reaches the editor at all.
pub async fn apply_edit(
    tx: &mut Transaction<'_, MySql>,
    aid: i32,
    cid: i32,
    length: i32,
    reply_note: bool,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE bbs SET CID = ?, length = ?, reply_note = ?, excerption = 0 WHERE AID = ?")
        .bind(cid)
        .bind(length)
        .bind(reply_note as i8)
        .bind(aid)
        .execute(&mut **tx)
        .await
        .map(|_| ())
}

/// `SELECT `lock` FROM bbs WHERE AID = %d` (`backend_leafok_article.c:64-65`), which `article_reply`
/// asks of the topic root (`article_post.c:493-494`); no row is unlocked (`backend_leafok_article.c:76-79`).
pub async fn topic_lock(db: &Db, aid: i32) -> Result<bool, sqlx::Error> {
    sqlx::query("SELECT `lock` FROM bbs WHERE AID = ?")
        .bind(aid)
        .fetch_optional(&db.pool)
        .await
        .map(|row| {
            row.and_then(|r| r.try_get::<i8, _>("lock").ok())
                .unwrap_or(0)
                != 0
        })
}

/// The joined content row both `article_modify` (`article_post.c:271`, read at `:305-306`) and
/// `article_reply` (`article_post.c:433`, read at `:493-494`) ask for (`backend_leafok_article.c:93-97`); only the former reads `reply_note`.
#[derive(Debug, Clone)]
pub struct EditableContent {
    pub cid: i32,
    pub content: Option<String>,
    pub reply_note: Option<i8>,
}

/// The body of a stored article. `article_reply` reads it through the transaction-free
/// connection the C code closes before it starts quoting, so this takes a [`Db`].
pub async fn editable_content(
    db: &Db,
    aid: i32,
    with_reply_note: bool,
) -> Result<Option<EditableContent>, sqlx::Error> {
    let sql = if with_reply_note {
        "SELECT bbs_content.CID, bbs_content.content, reply_note \
         FROM bbs INNER JOIN bbs_content ON bbs.CID = bbs_content.CID WHERE bbs.AID = ?"
    } else {
        "SELECT bbs_content.CID, bbs_content.content \
         FROM bbs INNER JOIN bbs_content ON bbs.CID = bbs_content.CID WHERE bbs.AID = ?"
    };

    let row = sqlx::query(sql).bind(aid).fetch_optional(&db.pool).await?;
    let Some(row) = row else { return Ok(None) };

    Ok(Some(EditableContent {
        cid: row.try_get("CID")?,
        content: row.try_get("content").ok(),
        reply_note: if with_reply_note {
            row.try_get("reply_note").ok()
        } else {
            None
        },
    }))
}

/// `UPDATE user_pubinfo SET introduction = '%s' WHERE UID = %d` (`user_info_update.c:171-173`).
/// C opens its own connection for this one statement, so the [`Db`] is the pool rather than a
/// transaction.
pub async fn update_introduction(db: &Db, uid: i32, text: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE user_pubinfo SET introduction = ? WHERE UID = ?")
        .bind(text)
        .bind(uid)
        .execute(&db.pool)
        .await
        .map(|_| ())
}

/// `UPDATE user_pubinfo SET sign_%d = '%s' WHERE UID = %d` (`user_info_update.c:346-348`), the
/// column from [`SignSlot::update_query`] because a column name cannot be a bind parameter.
pub async fn update_signature(
    db: &Db,
    uid: i32,
    slot: SignSlot,
    text: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(slot.update_query())
        .bind(text)
        .bind(uid)
        .execute(&db.pool)
        .await
        .map(|_| ())
}

/// `UPDATE bbs SET reply_count = reply_count + 1, last_reply_dt = NOW(), last_reply_UID = …`
/// (`article_reply` at `1238-1243`), aimed at the topic root.
pub async fn touch_topic(
    tx: &mut Transaction<'_, MySql>,
    tid: i32,
    uid: i32,
    username: &str,
    nickname: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE bbs SET reply_count = reply_count + 1, last_reply_dt = NOW(), \
         last_reply_UID = ?, last_reply_username = ?, last_reply_nickname = ? WHERE AID = ?",
    )
    .bind(uid)
    .bind(username)
    .bind(nickname)
    .bind(tid)
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

/// `SELECT DISTINCT UID FROM bbs WHERE (AID = %d OR AID = %d) AND visible AND reply_note
/// AND UID <> %d` (`article_reply` at `1265-1268`): everybody who asked to be told.
pub async fn reply_notice_uids(
    tx: &mut Transaction<'_, MySql>,
    tid: i32,
    aid: i32,
    sender_uid: i32,
) -> Result<Vec<i32>, sqlx::Error> {
    sqlx::query(
        "SELECT DISTINCT UID FROM bbs WHERE (AID = ? OR AID = ?) AND visible AND reply_note AND UID <> ?",
    )
    .bind(tid)
    .bind(aid)
    .bind(sender_uid)
    .fetch_all(&mut **tx)
    .await
    .map(|rows| rows.into_iter().filter_map(|r| r.try_get("UID").ok()).collect())
}

/// `INSERT INTO bbs_msg(type, fromUID, toUID, subject, content, send_dt, send_ip)` with
/// `VALUES('reply', ?, ?, '', ?, NOW(), ?)` (`article_store.c:56-58`), the notice itself, sent
/// from `BBS_sys_id`. The `type` column is what lets the reply box find these rows
/// (`mail.c:338-351`), and the empty subject is why that box titles a row from its content.
pub async fn insert_message(
    tx: &mut Transaction<'_, MySql>,
    from_uid: i32,
    to_uid: i32,
    content: &str,
    ip: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO bbs_msg(type, fromUID, toUID, subject, content, send_dt, send_ip) \
         VALUES('reply', ?, ?, '', ?, NOW(), ?)",
    )
    .bind(from_uid)
    .bind(to_uid)
    .bind(content)
    .bind(ip)
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

// ---------------------------------------------------------------------------
// Private mail: `mail.c`, `mail_unread.c`, `login.c`
// ---------------------------------------------------------------------------

/// One row of `mail_list_load` (`mail.c:307`), the two column sets of its `if (box ==
/// MAIL_BOX_REPLY)` unified into one shape: the reply box supplies `article_aid` and
/// `article_sname`, the letter boxes leave them at C's `memset` defaults.
///
/// C copies every text column through `mail_copy_str` into a fixed buffer (`:392-402`). The bounds
/// are `MAIL_SUBJECT_BUF_LEN` 321 over `varchar(80)` and `MAIL_PREVIEW_BUF_LEN` 513 over
/// `LEFT(content, 128)`, and neither column can hold more bytes than its buffer, so no row reaches
/// a cut and the port keeps the database's text as it arrives.
#[derive(Debug, Clone)]
pub struct MailItemRow {
    pub mid: i32,
    pub other_uid: i32,
    pub subject: Option<String>,
    pub preview: Option<String>,
    pub send_dt: Option<i64>,
    pub send_ip: Option<String>,
    pub is_new: bool,
    pub other_username: Option<String>,
    pub other_nickname: Option<String>,
    pub article_aid: i32,
    pub article_sname: Option<String>,
}

/// The nine columns the letter boxes share (`:341-351`). `other_uid` is the alias the port gives
/// `m.fromUID` or `m.toUID`, which is what lets one row type serve the inbox and the sent box.
#[derive(Debug, Clone, sqlx::FromRow)]
struct MailLetterRow {
    #[sqlx(rename = "MID")]
    mid: i32,
    #[sqlx(rename = "other_uid")]
    other_uid: i32,
    #[sqlx(rename = "subject")]
    subject: Option<String>,
    #[sqlx(rename = "preview")]
    preview: Option<String>,
    #[sqlx(rename = "send_dt")]
    send_dt: Option<i64>,
    #[sqlx(rename = "send_ip")]
    send_ip: Option<String>,
    #[sqlx(rename = "is_new")]
    is_new: bool,
    #[sqlx(rename = "username")]
    username: Option<String>,
    #[sqlx(rename = "nickname")]
    nickname: Option<String>,
}

/// The eleven columns of the reply box (`:326-338`): the poster of the quoted article and the
/// article itself, which is what `mail_open_reply_article` jumps to.
#[derive(Debug, Clone, sqlx::FromRow)]
struct MailReplyRow {
    #[sqlx(rename = "MID")]
    mid: i32,
    #[sqlx(rename = "other_uid")]
    other_uid: i32,
    #[sqlx(rename = "subject")]
    subject: Option<String>,
    #[sqlx(rename = "preview")]
    preview: Option<String>,
    #[sqlx(rename = "send_dt")]
    send_dt: Option<i64>,
    #[sqlx(rename = "send_ip")]
    send_ip: Option<String>,
    #[sqlx(rename = "is_new")]
    is_new: bool,
    #[sqlx(rename = "username")]
    username: Option<String>,
    #[sqlx(rename = "nickname")]
    nickname: Option<String>,
    #[sqlx(rename = "article_aid")]
    article_aid: i32,
    #[sqlx(rename = "sname")]
    sname: Option<String>,
}

/// `MAIL_PREVIEW_CHARS` (`include/mail.h:18`), the `LEFT(m.content, %d)` of both list queries.
pub const MAIL_PREVIEW_CHARS: i32 = 128;

/// `TEXT_META_MAX_ATTACHMENTS` (`include/text_meta.h:17`), the `LIMIT` of both attachment queries.
pub const ATTACHMENT_LIMIT: i32 = crate::text_meta::MAX_ATTACHMENTS as i32;

impl Db {
    /// `mail_list_load` (`mail.c:307`) for the inbox and the sent box. `sent` selects the `toUID` /
    /// `s_deleted` half of C's three column-name variables (`:325-334`); both halves keep
    /// `type IN ('private', 'sysop')`, so a system notice is listed beside a personal letter.
    pub async fn mail_letters(
        &self,
        sent: bool,
        uid: i32,
    ) -> Result<Vec<MailItemRow>, sqlx::Error> {
        let (other_col, owner_col, deleted_col) = if sent {
            ("toUID", "fromUID", "s_deleted")
        } else {
            ("fromUID", "toUID", "deleted")
        };
        // The names come from that match, never from a caller, which is what lets them be pushed
        // into the statement — as C splices its `%s`.
        let mut builder = QueryBuilder::<MySql>::new("SELECT m.MID, m.");
        builder.push(other_col);
        builder.push(" AS other_uid, m.subject, LEFT(m.content, ");
        builder.push_bind(MAIL_PREVIEW_CHARS);
        builder.push(
            ") AS preview, UNIX_TIMESTAMP(m.send_dt) AS send_dt, m.send_ip, m.new AS is_new,
             IFNULL(u.username, '') AS username, IFNULL(p.nickname, '') AS nickname
             FROM bbs_msg m
             LEFT JOIN user_list u ON m.",
        );
        builder.push(other_col);
        builder.push(" = u.UID LEFT JOIN user_pubinfo p ON m.");
        builder.push(other_col);
        builder.push(" = p.UID WHERE m.type IN ('private', 'sysop') AND m.");
        builder.push(owner_col);
        builder.push(" = ");
        builder.push_bind(uid);
        builder.push(" AND m.");
        builder.push(deleted_col);
        builder.push(" = 0 ORDER BY m.MID DESC");

        let rows: Vec<MailLetterRow> = builder.build_query_as().fetch_all(&self.pool).await?;

        Ok(rows
            .into_iter()
            .map(|row| MailItemRow {
                mid: row.mid,
                other_uid: row.other_uid,
                subject: row.subject,
                preview: row.preview,
                send_dt: row.send_dt,
                send_ip: row.send_ip,
                is_new: row.is_new,
                other_username: row.username,
                other_nickname: row.nickname,
                article_aid: 0,
                article_sname: None,
            })
            .collect())
    }

    /// `mail_list_load` (`:326-338`) for the reply box. The join to the quoted post is the body's
    /// own `[article N]` link read from its **last** occurrence, the same `SUBSTRING_INDEX` pair the
    /// web side uses, because a reply notice carries its aid only inside its text.
    /// `IFNULL(b.UID, 0)` and `IFNULL(sc.sname, '')` are the deleted-post half: the row still lists,
    /// and opening it is what reports the post gone.
    pub async fn mail_reply_articles(&self, uid: i32) -> Result<Vec<MailItemRow>, sqlx::Error> {
        let rows: Vec<MailReplyRow> = sqlx::query_as(
            "SELECT m.MID, IFNULL(b.UID, 0) AS other_uid, IFNULL(b.title, '') AS subject,
                    LEFT(m.content, ?) AS preview, UNIX_TIMESTAMP(m.send_dt) AS send_dt, m.send_ip,
                    m.new AS is_new, IFNULL(u.username, '') AS username, IFNULL(p.nickname, '') AS nickname,
                    IFNULL(b.AID, 0) AS article_aid, IFNULL(sc.sname, '') AS sname
             FROM bbs_msg m
             LEFT JOIN bbs b ON b.AID = CASE WHEN LOCATE('[article ', m.content) > 0
                 THEN CAST(SUBSTRING_INDEX(SUBSTRING_INDEX(m.content, '[article ', -1), ']', 1) AS UNSIGNED)
                 ELSE 0 END
             LEFT JOIN section_config sc ON sc.SID = b.SID
             LEFT JOIN user_list u ON b.UID = u.UID
             LEFT JOIN user_pubinfo p ON b.UID = p.UID
             WHERE m.type = 'reply' AND m.toUID = ? AND m.deleted = 0
             ORDER BY m.MID DESC",
        )
        .bind(MAIL_PREVIEW_CHARS)
        .bind(uid)
        .fetch_all(&self.pool)
        .await?;

        Ok(rows
            .into_iter()
            .map(|row| MailItemRow {
                mid: row.mid,
                other_uid: row.other_uid,
                subject: row.subject,
                preview: row.preview,
                send_dt: row.send_dt,
                send_ip: row.send_ip,
                is_new: row.is_new,
                other_username: row.username,
                other_nickname: row.nickname,
                article_aid: row.article_aid,
                article_sname: row.sname,
            })
            .collect())
    }

    /// `mail_message_load` (`:880`): one letter with both parties' names. `sent` again selects the
    /// sender's view (`fromUID`, `s_deleted`) over the recipient's. An absent row is C's `0`, which
    /// the caller shows as 信件不存在或已被删除.
    pub async fn mail_message(
        &self,
        sent: bool,
        mid: i32,
        uid: i32,
    ) -> Result<Option<MailMessageRow>, sqlx::Error> {
        let (owner_col, deleted_col) = if sent {
            ("m.fromUID", "m.s_deleted")
        } else {
            ("m.toUID", "m.deleted")
        };
        let mut builder = QueryBuilder::<MySql>::new(
            "SELECT m.MID, m.fromUID, m.toUID, m.subject, m.content,
                    UNIX_TIMESTAMP(m.send_dt) AS send_dt, m.send_ip, m.new AS is_new,
                    IFNULL(fu.username, '') AS from_username, IFNULL(fp.nickname, '') AS from_nickname,
                    IFNULL(tu.username, '') AS to_username, IFNULL(tp.nickname, '') AS to_nickname
             FROM bbs_msg m
             LEFT JOIN user_list fu ON m.fromUID = fu.UID
             LEFT JOIN user_pubinfo fp ON m.fromUID = fp.UID
             LEFT JOIN user_list tu ON m.toUID = tu.UID
             LEFT JOIN user_pubinfo tp ON m.toUID = tp.UID
             WHERE m.MID = ",
        );
        builder.push_bind(mid);
        builder.push(" AND m.type IN ('private', 'sysop') AND ");
        builder.push(owner_col);
        builder.push(" = ");
        builder.push_bind(uid);
        builder.push(" AND ");
        builder.push(deleted_col);
        builder.push(" = 0 LIMIT 1");

        builder.build_query_as().fetch_optional(&self.pool).await
    }

    /// `mail_mark_read` (`:995`). The `toUID` guard keeps one account from clearing another's flag,
    /// and `new = 1` keeps the statement from rewriting a row already read.
    pub async fn mail_mark_read(&self, mid: i32, uid: i32) -> Result<(), sqlx::Error> {
        sqlx::query(
            "UPDATE bbs_msg SET new = 0 WHERE MID = ? AND toUID = ?
             AND type IN ('private', 'reply', 'sysop') AND deleted = 0 AND new = 1",
        )
        .bind(mid)
        .bind(uid)
        .execute(&self.pool)
        .await
        .map(|_| ())
    }

    /// `mail_mark_deleted` (`:1022`). The affected-row count C reads back with
    /// `mysql_affected_rows` decides whether the list drops the row, so it is the return here.
    pub async fn mail_mark_deleted(
        &self,
        sent: bool,
        mid: i32,
        uid: i32,
    ) -> Result<bool, sqlx::Error> {
        let result = if sent {
            sqlx::query(
                "UPDATE bbs_msg SET s_deleted = 1 WHERE MID = ? AND fromUID = ?
                 AND type IN ('private', 'reply', 'sysop') AND s_deleted = 0",
            )
            .bind(mid)
            .bind(uid)
            .execute(&self.pool)
            .await
        } else {
            sqlx::query(
                "UPDATE bbs_msg SET deleted = 1 WHERE MID = ? AND toUID = ?
                 AND type IN ('private', 'reply', 'sysop') AND deleted = 0",
            )
            .bind(mid)
            .bind(uid)
            .execute(&self.pool)
            .await
        }?;

        Ok(result.rows_affected() > 0)
    }

    /// `mail_lookup_recipient_by_uid` (`:1352`): the name the compose screen addresses and the
    /// answer to whether the account still exists.
    pub async fn mail_recipient(&self, uid: i32) -> Result<Option<MailRecipientRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT ul.UID, ul.username, IFNULL(up.nickname, '') AS nickname
             FROM user_list ul LEFT JOIN user_pubinfo up ON up.UID = ul.UID
             WHERE ul.UID = ? LIMIT 1",
        )
        .bind(uid)
        .fetch_optional(&self.pool)
        .await
    }

    /// `user_mail_watermark_load` (`backend_leafok_login.c:374-435`): the newest letter of each tracked type, which
    /// a session compares against [`crate::mail_unread`] to decide whether the top row blinks. Only
    /// a row that is not unread, or that is deleted, advances a maximum — an unread newest letter is
    /// exactly the one the reader has not seen, which the shared map reports instead.
    pub async fn mail_watermarks(&self, uid: i32) -> Result<Vec<MailWatermarkRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT t.type, t.MID, t.new, t.deleted FROM
             (SELECT type, MID, new, deleted,
                     ROW_NUMBER() OVER (PARTITION BY type ORDER BY MID DESC) AS rn
              FROM bbs_msg WHERE toUID = ? AND type IN ('private', 'reply', 'sysop')) t
             WHERE t.rn = 1",
        )
        .bind(uid)
        .fetch_all(&self.pool)
        .await
    }

    /// `mail_unread_query_max_mid` (`mail_unread.c:218`): the watermark a full rebuild starts from.
    /// An empty table answers `NULL`, which is C's 0.
    pub async fn mail_max_mid(&self) -> Result<Option<i32>, sqlx::Error> {
        sqlx::query("SELECT MAX(MID) AS max_mid FROM bbs_msg")
            .fetch_optional(&self.pool)
            .await
            .map(|row| row.and_then(|r| r.try_get("max_mid").ok()).flatten())
    }

    /// `mail_unread_load_all`'s query (`:389-392`).
    pub async fn mail_unread_all(&self) -> Result<Vec<crate::mail_unread::UnreadRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT toUID, type, MAX(MID) AS max_mid FROM bbs_msg
             WHERE new = 1 AND deleted = 0 AND type IN ('private', 'reply', 'sysop')
             GROUP BY toUID, type ORDER BY toUID, type",
        )
        .fetch_all(&self.pool)
        .await
    }

    /// `mail_unread_load_incremental`'s query (`:470-473`).
    pub async fn mail_unread_delta(
        &self,
        watermark: i32,
    ) -> Result<Vec<crate::mail_unread::UnreadDeltaRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT toUID, type, MAX(MID) AS max_mid,
                    MAX(CASE WHEN new = 1 AND deleted = 0 THEN MID ELSE 0 END) AS unread_mid
             FROM bbs_msg WHERE MID > ? GROUP BY toUID, type ORDER BY toUID, type",
        )
        .bind(watermark)
        .fetch_all(&self.pool)
        .await
    }

    /// `load_article_attachments_from_db` (`backend_leafok_loader.c:90-103`): the files one post
    /// carries, in `AID` order, capped at the metadata table's own limit.
    pub async fn article_attachments(
        &self,
        article_aid: i32,
    ) -> Result<Vec<AttachmentRow>, sqlx::Error> {
        sqlx::query_as(
            "SELECT AID, size, filename FROM upload_file
             WHERE ref_AID = ? AND `check` = 1 AND deny = 0 AND deleted = 0
             ORDER BY AID LIMIT ?",
        )
        .bind(article_aid)
        .bind(ATTACHMENT_LIMIT)
        .fetch_all(&self.pool)
        .await
    }

    /// `sync_article_meta_attachments_batch` (`backend_leafok_loader.c:135`): every attachment of a
    /// batch of newly loaded articles in one query, ordered so the caller can walk the rows beside
    /// its own aid list. An empty batch is C's early `return 0` (`150-153`).
    pub async fn articles_attachments(
        &self,
        article_aids: &[i32],
    ) -> Result<Vec<AttachmentBatchRow>, sqlx::Error> {
        if article_aids.is_empty() {
            return Ok(Vec::new());
        }

        let mut builder = QueryBuilder::<MySql>::new(
            "SELECT ref_AID, AID, size, filename FROM upload_file \
             WHERE `check` = 1 AND deny = 0 AND deleted = 0 AND ref_AID IN (",
        );
        for (i, aid) in article_aids.iter().enumerate() {
            if i > 0 {
                builder.push(",");
            }
            builder.push_bind(aid);
        }
        builder.push(") ORDER BY ref_AID, AID");

        builder.build_query_as().fetch_all(&self.pool).await
    }
}

/// One row of `mail_lookup_recipient_by_uid` (`:1370-1373`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MailRecipientRow {
    #[sqlx(rename = "UID")]
    pub uid: i32,
    #[sqlx(rename = "username")]
    pub username: Option<String>,
    #[sqlx(rename = "nickname")]
    pub nickname: Option<String>,
}

/// One row of `mail_message_load` (`:890-896`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MailMessageRow {
    #[sqlx(rename = "MID")]
    pub mid: i32,
    #[sqlx(rename = "fromUID")]
    pub from_uid: i32,
    #[sqlx(rename = "toUID")]
    pub to_uid: i32,
    #[sqlx(rename = "subject")]
    pub subject: Option<String>,
    #[sqlx(rename = "content")]
    pub content: Option<String>,
    #[sqlx(rename = "send_dt")]
    pub send_dt: Option<i64>,
    #[sqlx(rename = "send_ip")]
    pub send_ip: Option<String>,
    #[sqlx(rename = "is_new")]
    pub is_new: bool,
    #[sqlx(rename = "from_username")]
    pub from_username: Option<String>,
    #[sqlx(rename = "from_nickname")]
    pub from_nickname: Option<String>,
    #[sqlx(rename = "to_username")]
    pub to_username: Option<String>,
    #[sqlx(rename = "to_nickname")]
    pub to_nickname: Option<String>,
}

/// One row of `user_mail_watermark_load` (`backend_leafok_login.c:374-435`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct MailWatermarkRow {
    #[sqlx(rename = "type")]
    pub kind: String,
    #[sqlx(rename = "MID")]
    pub mid: i32,
    #[sqlx(rename = "new")]
    pub is_new: bool,
    #[sqlx(rename = "deleted")]
    pub deleted: bool,
}

/// One `upload_file` row of `load_article_attachments_from_db` (`backend_leafok_loader.c:90-103`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AttachmentRow {
    #[sqlx(rename = "AID")]
    pub file_aid: i32,
    #[sqlx(rename = "size")]
    pub size: Option<i32>,
    #[sqlx(rename = "filename")]
    pub filename: Option<String>,
}

/// The same columns plus the article they hang off, from the batch query
/// (`backend_leafok_loader.c:163-166`).
#[derive(Debug, Clone, sqlx::FromRow)]
pub struct AttachmentBatchRow {
    #[sqlx(rename = "ref_AID")]
    pub ref_aid: i32,
    #[sqlx(rename = "AID")]
    pub file_aid: i32,
    #[sqlx(rename = "size")]
    pub size: Option<i32>,
    #[sqlx(rename = "filename")]
    pub filename: Option<String>,
}

/// `mail_compose_to`'s insert (`mail.c:1768-1775`): a letter arrives unread in the recipient's
/// inbox and undeleted in both boxes. C escapes the three string values into the statement; the port
/// binds them.
pub async fn insert_letter(
    db: &Db,
    from_uid: i32,
    to_uid: i32,
    subject: &str,
    content: &str,
    ip: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO bbs_msg(type, fromUID, toUID, subject, content, send_dt, send_ip, new, deleted, s_deleted)
         VALUES('private', ?, ?, ?, ?, NOW(), ?, 1, 0, 0)",
    )
    .bind(from_uid)
    .bind(to_uid)
    .bind(subject)
    .bind(content)
    .bind(ip)
    .execute(db.pool())
    .await
    .map(|_| ())
}

/// The backend's notice to the author (`backend_leafok_article.c:480-506`): a removal by somebody else is
/// announced as a `sysop` letter, the type the inbox lists beside a private one. The empty
/// `subject` is C's `''`, which is why the row shows its content as its title.
pub async fn insert_sysop_notice(
    tx: &mut Transaction<'_, MySql>,
    from_uid: i32,
    to_uid: i32,
    content: &str,
    ip: &str,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO bbs_msg(fromUID, toUID, subject, content, type, send_dt, send_ip)
         VALUES(?, ?, '', ?, 'sysop', NOW(), ?)",
    )
    .bind(from_uid)
    .bind(to_uid)
    .bind(content)
    .bind(ip)
    .execute(&mut **tx)
    .await
    .map(|_| ())
}

#[cfg(test)]
#[path = "../tests/test_db.rs"]
mod tests;
