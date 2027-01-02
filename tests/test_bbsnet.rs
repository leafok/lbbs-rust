/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

use std::sync::{Arc, Mutex};

use crate::config::{Config, DbConfig};
use crate::state::AppState;
use crate::term::{ByteIo, Pipe};

const KEY_A: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIOKuTzmcyfM/BOgoRA6lr27l5NOnboaGuJ1cUVD4M7je";
const KEY_B: &str = "AAAAC3NzaC1lZDI1NTE5AAAAIK3QrmKusG+6Z9z/du4ZeNu0F2sF7siNGSBGZz5nSVd+";

/// A terminal wired to a test end of the same pipe.
fn pair() -> (Terminal, Pipe) {
    let (client, server) = Pipe::new();
    (Terminal::new(ByteIo::Pipe(server)), client)
}

/// A session with no database behind it, on the address the site would bind to. The action is
/// pre-set to the shuttle's own so `user_online_update` never reaches for a pool.
fn shuttle_session(root: &Path, is_ssh: bool) -> Session {
    let db = DbConfig {
        host: "db.example".into(),
        username: "nobody".into(),
        password: "not-a-real-secret".into(),
        database: "boarddb".into(),
        timezone: "+08:00".into(),
        use_tls: false,
    };
    let config = Config {
        bbs_id: "test".into(),
        bbs_name: "MyBBS".into(),
        bbs_server: "www.bbs.test".into(),
        bbs_address: "127.0.0.1".into(),
        telnet_port: 2323,
        ssh_port: 2322,
        ws_port: 0,
        editor_scroll_region: false,
        news_server: String::new(),
        news_port: 119,
        innd_port: 7777,
        innd_uid: 2333,
        innd_interval: 60,
        innd_out_mode: 0,
        innd_timeout: 8,
        innd_peer_idle: 60,
        innd_max_article: 65536,
        max_client: 10,
        max_client_per_ip: 2,
        start_dt: "2023-11-14".into(),
        sys_id: 1,
        backend: crate::config::Backend::Leafok,
        phpbb_worker: String::new(),
        phpbb_root: String::new(),
        phpbb_daemon: String::new(),
        phpbb_batch_limit: 1000,
        phpbb_worker_count: 4,
        section_list_load_interval: 1,
        db: db.clone(),
    };
    let state = Arc::new(AppState::new(config, crate::db::Db::detached(&db)));
    let mut session = Session::new(
        state,
        root,
        "lbbs-test".into(),
        "127.0.0.1".into(),
        2323,
        is_ssh,
    );
    session.current_action = ACTION.to_string();
    session.current_action_tm = session::now();
    session
}

/// A server root holding one `conf/bbsnet.conf`, unique to this process and test name.
fn root_with_conf(name: &str, body: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-{name}-{}", std::process::id()));
    std::fs::create_dir_all(root.join("conf")).unwrap();
    std::fs::write(root.join(CONF_BBSNET()), body).unwrap();
    root
}

fn station(host: &str, port: u16, tunnel: Tunnel, charset: &str) -> Station {
    Station {
        org_name: "测试单位".into(),
        site_name: "回声站".into(),
        host_name: host.into(),
        port: port.to_string(),
        tunnel,
        charset: charset.into(),
    }
}

/// Everything the screen has written so far, with the ANSI moves kept: the tests look for the
/// cells C puts where, not for a rendered page.
async fn until(client: &mut Pipe, needle: &[u8]) -> Vec<u8> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut seen = Vec::new();
    loop {
        seen.extend(client.take_available());
        if seen.windows(needle.len()).any(|window| window == needle) {
            return seen;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "screen never wrote {:?}; saw {:?}",
                String::from_utf8_lossy(needle),
                String::from_utf8_lossy(&seen)
            );
        }
        tokio::time::sleep(POLL).await;
    }
}

/// The screen has asked for a key; only then is it safe to type one. A prompt first drops
/// whatever the client had already sent (`reset_input`, and it keeps dropping until the
/// client has been quiet for 100 ms), so an answer sent with the prompt lands in that drain.
async fn type_after(client: &mut Pipe, needle: &[u8], keys: &[u8]) -> Vec<u8> {
    let seen = until(client, needle).await;
    tokio::time::sleep(Duration::from_millis(250)).await;
    client.push(keys);
    seen
}

#[test]
fn conf_keeps_valid_stations_and_skips_broken_lines() {
    let root = root_with_conf(
        "load",
        "\
# 注释整行跳过
	水木社区   新水木 bbs.newsmth.net\t23\tN\tUTF-8

LBBS MyBBS 127.0.0.1 0022 y GBK
只收SSH 站甲 127.0.0.1 22 S UTF-8
别的标记 站乙 127.0.0.1 22 X UTF-8
小写s 站丙 127.0.0.1 23 s UTF-8
坏端口 站 127.0.0.1 22x Y UTF-8
缺字段 站 127.0.0.1 23
错标记 站 127.0.0.1 23 YY UTF-8
太长 编码超长 127.0.0.1 23 N UTF-8-and-then-some-more-than-twenty-bytes
",
    );

    let stations = load_conf(&root).unwrap();
    assert_eq!(stations.len(), 5);
    // Tabs, runs of spaces and the trailing newline are all one delimiter to `strtok_r`.
    assert_eq!(
        stations[0],
        Station {
            org_name: "水木社区".into(),
            site_name: "新水木".into(),
            host_name: "bbs.newsmth.net".into(),
            port: "23".into(),
            tunnel: Tunnel::Telnet,
            charset: "UTF-8".into(),
        }
    );
    // The port keeps the token rather than the number. In the 1.10.0 flag set `N`/`n` is plain
    // Telnet, `Y`/`y` opens the SSH tunnel to any session and `S` — uppercase only, so a stray
    // `s` left in an old config means Telnet again — restricts it to sessions that themselves
    // came in over SSH. Any other letter is Telnet with a line in the log.
    assert_eq!(
        stations[1],
        Station {
            org_name: "LBBS".into(),
            site_name: "MyBBS".into(),
            host_name: "127.0.0.1".into(),
            port: "0022".into(),
            tunnel: Tunnel::Ssh,
            charset: "GBK".into(),
        }
    );
    assert_eq!(stations[2].tunnel, Tunnel::SshLocalOnly);
    assert_eq!(stations[3].tunnel, Tunnel::Telnet);
    assert_eq!(stations[4].tunnel, Tunnel::Telnet);
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn strtol_accepts_what_the_resolver_would() {
    assert_eq!(strtol_decimal(b"23"), (23, true));
    assert_eq!(strtol_decimal(b"0022"), (22, true));
    assert_eq!(strtol_decimal(b"+7"), (7, true));
    assert_eq!(strtol_decimal(b"-1"), (-1, true));
    // `22x` is the value `strtol` stopped at, and the leftover is what makes it invalid.
    assert_eq!(strtol_decimal(b"22x"), (22, false));
    assert_eq!(strtol_decimal(b"telnet"), (0, false));
    assert_eq!(strtol_decimal(b"99999999999999999999"), (i64::MAX, true));
}

#[test]
fn grid_uses_three_columns_and_forty_five_stations() {
    let station = Station {
        org_name: "单位".into(),
        site_name: "站名".into(),
        host_name: "bbs.test".into(),
        port: "23".into(),
        tunnel: Tunnel::Telnet,
        charset: "UTF-8".into(),
    };

    // Cterm can click a menu only from the fourth line down; a full second row lets the
    // grid start there, otherwise a blank row stays above it.
    assert_eq!(STATION_PER_LINE, 3);
    assert_eq!(MAX_STATION, 45);
    assert_eq!(station_row_base(2 * STATION_PER_LINE - 1), 5);
    assert_eq!(station_row_base(2 * STATION_PER_LINE), 4);

    let first = station_item(0, &station, 4);
    assert_eq!((first.row, first.col), (4, 5));
    assert_eq!(first.name, "A");
    assert_eq!(first.text, "\x1b[1;36mA.\x1b[m 站名");

    // The row only turns over after the third station, 25 columns apart.
    assert_eq!(
        (
            station_item(2, &station, 4).row,
            station_item(2, &station, 4).col
        ),
        (4, 55)
    );
    assert_eq!(
        (
            station_item(3, &station, 4).row,
            station_item(3, &station, 4).col
        ),
        (5, 5)
    );
    assert_eq!(station_item(25, &station, 4).name, "Z");
    // `'a' + 26 - 26`, lowercase after the 26 uppercase stations.
    assert_eq!(station_item(26, &station, 4).name, "a");
    assert_eq!(station_item(MAX_STATION - 1, &station, 4).name, "s");
    assert_eq!(
        (
            station_item(MAX_STATION - 1, &station, 4).row,
            station_item(MAX_STATION - 1, &station, 4).col
        ),
        (18, 55)
    );
}

#[tokio::test]
async fn frame_draws_the_rules_c_writes() {
    let (mut term, mut client) = pair();
    let session = shuttle_session(std::env::temp_dir().as_path(), false);
    refresh(&mut term, &session).await;
    let seen = String::from_utf8_lossy(&client.take_available()).into_owned();

    // 78 dashes between a space on either side, at the top and again at row 22.
    let rule = format!(" {} ", "-".repeat(78));
    assert_eq!(seen.matches(&rule).count(), 2);
    assert!(seen.starts_with("\x1b[2J"), "{seen}");
    // The v1.16 frame sits under the standard title bar.
    assert!(seen.contains("站点穿梭"), "{seen}");
    assert!(seen.contains("MyBBS"), "{seen}");
    assert!(seen.contains("\x1b[3;1H"), "{seen}");
    // The side borders: column 80 is one cell past the screen, where C puts them.
    assert!(seen.contains("\x1b[4;1H|\x1b[4;80H|"), "{seen}");
    assert!(seen.contains("\x1b[18;1H|\x1b[18;80H|"), "{seen}");
    // Row 19 is the one rule that closes with the border characters instead of spaces.
    assert!(
        seen.contains(&format!("\x1b[19;1H|{}|", "-".repeat(78))),
        "{seen}"
    );
    assert!(seen.contains("\x1b[1;32mCtrl-C \x1b[33m退出]"), "{seen}");
}

#[tokio::test]
async fn detail_rows_pad_by_display_cells() {
    let (mut term, mut client) = pair();
    let station = Station {
        org_name: "示例站点".into(),
        site_name: "LBBS".into(),
        host_name: "bbs.test".into(),
        port: "2323".into(),
        tunnel: Tunnel::Ssh,
        charset: "GBK".into(),
    };
    selchange(&mut term, &station, None).await;
    let seen = String::from_utf8_lossy(&client.take_available()).into_owned();

    // Eight cells of CJK in a 20-cell field, so `%*s` owes twelve spaces rather than the six
    // a byte count of 示例站点 would give, and C's own two spaces come after them.
    assert!(
            seen.contains("\x1b[20;1H\x1b[K|\x1b[1m单位: \x1b[1;33m示例站点\x1b[m              \
                           站名: \x1b[1;33mLBBS\x1b[m                  类型: \x1b[1;33mSSH\x1b[m\x1b[20;80H|"),
            "{seen}"
        );
    // `%-20s` pads the host name out and `%-5s` leaves the four-digit port one short.
    assert!(
        seen.contains("连往: \x1b[1;33mbbs.test            \x1b[m  端口: \x1b[1;33m2323 \x1b[m"),
        "{seen}"
    );
    assert!(
        seen.ends_with("编码: \x1b[1;33mGBK\x1b[m\x1b[21;80H|"),
        "{seen}"
    );

    // With a station row the cursor parks there inside Cterm's menu column range.
    let (mut term, mut client) = pair();
    selchange(&mut term, &station, Some(5)).await;
    let seen = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(seen.ends_with("\x1b[5;1H"), "{seen}");
}

#[tokio::test]
async fn progress_bar_inverts_the_part_it_has_reached() {
    let (mut term, mut client) = pair();
    progress_bar(&mut term, 0, PROGRESS_BAR_LEN).await;
    let empty = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(empty.starts_with("\x1b[4;1H"), "{empty}");
    // `(30 - 4) / 2` of room on either side of `  0%`.
    assert!(
        empty.contains(&format!(
            "|\x1b[46m\x1b[44m{:<13}{:>3}%{:<13}\x1b[m|\r\n",
            "", 0, ""
        )),
        "{empty}"
    );

    progress_bar(&mut term, 50, PROGRESS_BAR_LEN).await;
    let half = String::from_utf8_lossy(&client.take_available()).into_owned();
    let buf = format!("{:<13}{:>3}%{:<13}", "", 50, "");
    let (cyan, blue) = buf.split_at(PROGRESS_BAR_LEN / 2);
    assert!(
        half.contains(&format!("|\x1b[46m{cyan}\x1b[44m{blue}\x1b[m|\r\n")),
        "{half}"
    );
    assert!(
        half.contains(&format!(" {} \r\n", "-".repeat(PROGRESS_BAR_LEN))),
        "{half}"
    );
}

#[tokio::test]
async fn an_ssh_station_needs_an_ssh_login() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-sshgate-{}", std::process::id()));
    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);
    let station = station("127.0.0.1", 2322, Tunnel::SshLocalOnly, "UTF-8");

    // C returns 0 before it resolves anything, so this cannot reach the network.
    let (code, mut seen) = tokio::join! {
        connect(&mut term, &mut session, &station),
        type_after(&mut client, "只有在以SSH方式登陆本站时".as_bytes(), b"\r")
    };
    assert_eq!(code, 0);
    seen.extend(client.take_available());
    let seen = String::from_utf8_lossy(&seen).into_owned();
    assert!(
        seen.contains("只有在以SSH方式登陆本站时，才能使用SSH站点穿梭。"),
        "{seen}"
    );
    // No username prompt, because the gate answers before the credentials are asked for.
    assert!(!seen.contains("请输入用户名"), "{seen}");
}

/// `Y`/`y` is the looser answer: a session that came in over Telnet still reaches the SSH
/// tunnel, so the refusal belongs to the `S` value alone.
#[tokio::test]
async fn an_any_session_ssh_station_lets_a_telnet_session_tunnel() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-sshany-{}", std::process::id()));
    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);
    // A name that will not resolve, so the test stops short of any real connection.
    let station = station("no-such-station.invalid", 23, Tunnel::Ssh, "UTF-8");

    let (code, seen) = tokio::join! {
        connect(&mut term, &mut session, &station),
        async {
            let mut seen = type_after(&mut client, "请输入用户名".as_bytes(), b"user\r").await;
            seen.extend(type_after(&mut client, "请输入密码".as_bytes(), b"pass\r").await);
            seen.extend(type_after(&mut client, "查找主机名失败".as_bytes(), b"\r").await);
            seen
        }
    };
    assert_eq!(code, -1);
    let seen = String::from_utf8_lossy(&seen).into_owned();
    assert!(!seen.contains("只有在以SSH方式登陆本站时"), "{seen}");
    assert!(seen.contains("正在准备往 回声站"), "{seen}");
    assert!(seen.contains("请输入用户名"), "{seen}");
    assert!(
        seen.contains("正在测试往 回声站 (no-such-station.invalid:23) 的SSH连接"),
        "{seen}"
    );
}

#[tokio::test]
async fn a_name_that_will_not_resolve_is_reported() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-dns-{}", std::process::id()));
    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);
    let station = station("no-such-station.invalid", 23, Tunnel::Telnet, "UTF-8");

    let (code, mut seen) = tokio::join! {
        connect(&mut term, &mut session, &station),
        type_after(&mut client, "查找主机名失败".as_bytes(), b"\r")
    };
    assert_eq!(code, -1);
    seen.extend(client.take_available());
    let seen = String::from_utf8_lossy(&seen).into_owned();
    assert!(
        seen.contains("正在测试往 回声站 (no-such-station.invalid:23) 的Telnet连接"),
        "{seen}"
    );
    assert!(
        seen.contains("\x1b[1;32m连接进行中，按\x1b[1;33mCtrl-C\x1b[1;32m中断。"),
        "{seen}"
    );
    assert!(
        seen.ends_with("\x1b[m"),
        "cleanup resets terminal attributes: {seen:?}"
    );
}

#[tokio::test]
async fn the_relay_carries_both_ways_in_the_station_charset() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-relay-{}", std::process::id()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    // The station side echoes what the shuttle forwards and hangs up, which is how the relay
    // learns the conversation is over.
    let station_read = Arc::new(Mutex::new(Vec::new()));
    let read_log = station_read.clone();
    let echo = tokio::spawn(async move {
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 64];
        let n = peer.read(&mut buf).await.unwrap();
        read_log.lock().unwrap().extend_from_slice(&buf[..n]);
        // `世界` in GBK, which the shuttle has to turn back into UTF-8.
        peer.write_all(&GBK.encode("世界").0).await.unwrap();
        peer.shutdown().await.unwrap();
    });

    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);
    let station = station("127.0.0.1", port, Tunnel::Telnet, "GBK");

    let (code, seen) = tokio::join! {
        connect(&mut term, &mut session, &station),
        async {
            // Nothing typed before the connection is up: a key the connect wait reads is a
            // key C throws away.
            tokio::time::sleep(Duration::from_millis(300)).await;
            client.push("你好".as_bytes());
            until(&mut client, "世界".as_bytes()).await
        }
    };

    assert_eq!(code, 1);
    echo.await.unwrap();
    // Out went GBK, and what came back was re-encoded for the session's own charset.
    assert_eq!(*station_read.lock().unwrap(), GBK.encode("你好").0.as_ref());
    assert!(seen.windows(6).any(|window| window == "世界".as_bytes()));
}

#[tokio::test]
async fn a_station_charset_the_converter_lacks_is_refused() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-charset-{}", std::process::id()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let accepted = tokio::spawn(async move {
        let (peer, _) = listener.accept().await.unwrap();
        // Hold the connection open until the shuttle gives it up.
        tokio::time::sleep(Duration::from_secs(2)).await;
        drop(peer);
    });

    let (mut term, mut client) = pair();
    term.set_charset(Charset::Utf8);
    let mut session = shuttle_session(&root, false);
    let station = station("127.0.0.1", port, Tunnel::Telnet, "BIG5");

    // The failure comes where C opens its descriptors, after the connect and its message, and
    // C's answer for it is `-1` with nothing more on screen.
    assert_eq!(connect(&mut term, &mut session, &station).await, -1);
    let seen =
        String::from_utf8_lossy(&until(&mut client, "连接成功".as_bytes()).await).into_owned();
    assert!(!seen.contains("按任意键"), "{seen}");
    accepted.abort();
}

#[test]
fn known_hosts_decides_as_libssh_does() {
    let dir = std::env::temp_dir().join(format!("lbbs-bbsnet-keys-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("known_hosts");
    let key_a = russh::keys::parse_public_key_base64(KEY_A).unwrap();
    let key_b = russh::keys::parse_public_key_base64(KEY_B).unwrap();

    // An unseen host is recorded and accepted, and the recording is what the log line claims.
    assert_eq!(
        decide_key(&path, "bbs.test", 22, &key_a),
        KeyVerdict::Learned
    );
    assert!(std::fs::read_to_string(&path).unwrap().contains("bbs.test"));
    assert_eq!(
        decide_key(&path, "bbs.test", 22, &key_a),
        KeyVerdict::Accepted
    );
    // A different key for a recorded host is C's `SSH_KNOWN_HOSTS_CHANGED`.
    assert_eq!(
        decide_key(&path, "bbs.test", 22, &key_b),
        KeyVerdict::Changed
    );
    // The port is part of the identity, so a station on 2322 is still unknown.
    assert_eq!(
        decide_key(&path, "bbs.test", 2322, &key_b),
        KeyVerdict::Learned
    );

    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn an_unknown_entry_names_itself() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-entry-{}", std::process::id()));
    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);

    // `money_balance` is a symbol of `libgame.so` (`utils/game/money.c:23`) that C's `dlsym`
    // branch would find, and that the `#else` table this port mirrors does not know.
    let (_, mut seen) = tokio::join! {
        exec_mbem(&mut term, &mut session, "C@mod:game/so/libgame.so#money_balance"),
        type_after(&mut client, "未知入口 [money_balance]".as_bytes(), b" ")
    };
    seen.extend(client.take_available());
    let seen = String::from_utf8_lossy(&seen).into_owned();
    assert!(seen.contains("未知入口 [money_balance] !!\r\n"), "{seen}");

    // With no `#` at all C hands a NULL pointer to `strcasecmp`; the port reports the empty
    // entry instead of crashing on it.
    let (_, mut seen) = tokio::join! {
        exec_mbem(&mut term, &mut session, "X@mod:lib/libbbs.so"),
        type_after(&mut client, "未知入口 []".as_bytes(), b" ")
    };
    seen.extend(client.take_available());
    let seen = String::from_utf8_lossy(&seen).into_owned();
    assert!(seen.contains("未知入口 [] !!\r\n"), "{seen}");

    // A parameter with no `@mod:` is not this entry's business, and nothing is drawn.
    exec_mbem(&mut term, &mut session, "N").await;
    assert!(client.take_available().is_empty());
}

#[tokio::test]
async fn the_menu_follows_the_cursor_and_exits_on_ctrl_c() {
    let root = root_with_conf(
        "menu",
        "\
单位甲 甲站 bbs-a.test 23 N UTF-8
单位乙 乙站 bbs-b.test 22 Y GBK
单位丙 丙站 bbs-c.test 23 N UTF-8
",
    );
    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);

    // `KEY_RIGHT` walks one station; the arrow keys move by a whole column.
    client.push(b"\x1b[C\x1b[C\x03");
    assert_eq!(bbs_net(&mut term, &mut session).await, 0);
    let seen = String::from_utf8_lossy(&client.take_available()).into_owned();

    // Three stations keep a blank row above the grid (row 5), 25 columns apart.
    assert!(seen.contains("\x1b[5;5H\x1b[1;36mA.\x1b[m 甲站"), "{seen}");
    assert!(seen.contains("\x1b[5;30H\x1b[1;36mB.\x1b[m 乙站"), "{seen}");
    assert!(seen.contains("\x1b[5;55H\x1b[1;36mC.\x1b[m 丙站"), "{seen}");
    // The cursor is two columns left of the item it marks.
    assert!(seen.contains("\x1b[5;3H>"), "{seen}");

    // The detail rows follow the cursor from A to B and then to C.
    let start = seen.find("单位甲").unwrap();
    let after_down = seen[start..].find("单位乙").unwrap() + start;
    let after_right = seen[after_down..].find("单位丙").unwrap() + after_down;
    assert!(
        seen[after_down..after_right].contains("bbs-b.test"),
        "{seen}"
    );
    assert!(seen[after_down..after_right].contains("SSH"), "{seen}");
    assert!(seen[after_down..after_right].contains("GBK"), "{seen}");
    // One more step reaches the third station, and the cursor with it.
    assert!(seen[after_right..].starts_with("单位丙"), "{seen}");
    assert!(seen[after_right..].contains("bbs-c.test"), "{seen}");
    assert!(seen[after_right..].contains("Telnet"), "{seen}");
    assert!(seen.contains("\x1b[5;28H>"), "{seen}");
    assert!(seen.contains("\x1b[5;53H>"), "{seen}");
    // The selection detail leaves the cursor parked on the station's own row.
    assert!(seen.ends_with("\x1b[5;1H"), "{seen}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_naws_payload_puts_the_columns_first() {
    // `bbsnet_naws_payload`: `cols >> 8`, `cols`, `rows >> 8`, `rows` — width before height,
    // which is the opposite order of the `io.c` filter's own bytes.
    assert_eq!(naws_payload(24, 80), [0, 80, 0, 24]);
    assert_eq!(naws_payload(40, 120), [0, 120, 0, 40]);
    assert_eq!(naws_payload(200, 240), [0, 240, 0, 200]);
}

#[test]
fn the_naws_writes_are_the_byte_sequences_c_builds() {
    // `bbsnet_answer_naws`: `IAC WILL NAWS` ahead of the subnegotiation, in one write.
    assert_eq!(
        naws_answer(24, 80),
        [0xff, 0xfb, 0x1f, 0xff, 0xfa, 0x1f, 0, 80, 0, 24, 0xff, 0xf0]
    );
    // `bbsnet_report_naws`: the subnegotiation alone, once NAWS is agreed.
    assert_eq!(
        naws_report(40, 120),
        [0xff, 0xfa, 0x1f, 0, 120, 0, 40, 0xff, 0xf0]
    );
}

#[test]
fn the_remote_filter_keeps_text_and_drops_the_command_stream() {
    let mut filter = RemoteFilter::default();
    // `WILL ECHO` and a `SB` block: neither reaches the charset conversion, the two runs of
    // text around them do.
    let mut text = *b"he\xff\xfb\x01llo\xff\xfa\x18\x05\xff\xf0";
    let kept = filter.filter(&mut text);
    assert_eq!(&text[..kept], b"hello");
    assert!(!filter.naws_requested);
}

#[test]
fn the_remote_filter_latches_do_naws() {
    let mut filter = RemoteFilter::default();
    let mut ask = *b"\xff\xfd\x1f";
    assert_eq!(filter.filter(&mut ask), 0);
    assert!(filter.naws_requested);
    // C never clears `remote_naws_req`, so a later `DONT NAWS` does not unlatch it.
    let mut take_back = *b"\xff\xfe\x1f";
    assert_eq!(filter.filter(&mut take_back), 0);
    assert!(filter.naws_requested);
}

#[test]
fn an_escaped_iac_is_not_text_on_the_station_side() {
    // Unlike `io_telnet_input_filter`, `bbsnet_remote_filter` drops the escaped `0xff` like
    // any other two-byte command.
    let mut filter = RemoteFilter::default();
    let mut text = *b"\xff\xff";
    assert_eq!(filter.filter(&mut text), 0);
}

#[test]
fn a_subnegotiation_spanning_two_reads_stays_dropped() {
    let mut filter = RemoteFilter::default();
    let mut first = *b"ab\xff\xfa\x1f\x00";
    let kept = filter.filter(&mut first);
    assert_eq!(&first[..kept], b"ab");
    let mut second = *b"\x50\xff\xf0cd";
    let kept = filter.filter(&mut second);
    assert_eq!(&second[..kept], b"cd");
}

#[tokio::test]
async fn the_relay_answers_naws_and_reports_a_later_resize() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-naws-{}", std::process::id()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    // The station asks for the window size, then waits for the answer and for the report a
    // window change produces after the debounce. Only after the answer is the client's window
    // resized, which is what makes the report the debounced one and not the answer's copy.
    let (answered_tx, answered_rx) = tokio::sync::oneshot::channel::<()>();
    let exchange = tokio::spawn(async move {
        let (mut peer, _) = listener.accept().await.unwrap();
        peer.write_all(b"\xff\xfb\x01\xff\xfd\x1f").await.unwrap();
        let mut answer = [0u8; 12];
        tokio::time::timeout(Duration::from_secs(3), peer.read_exact(&mut answer))
            .await
            .unwrap()
            .unwrap();
        let _ = answered_tx.send(());
        let mut report = [0u8; 9];
        tokio::time::timeout(Duration::from_secs(3), peer.read_exact(&mut report))
            .await
            .unwrap()
            .unwrap();
        peer.write_all(b"hi!\xff\xfa\x18\x05\xff\xf0")
            .await
            .unwrap();
        peer.shutdown().await.unwrap();
        (answer, report)
    });

    let (mut term, mut client) = pair();
    let size = term.screen();
    let mut session = shuttle_session(&root, false);
    let station = station("127.0.0.1", port, Tunnel::Telnet, "UTF-8");

    let (code, seen) = tokio::join! {
        connect(&mut term, &mut session, &station),
        async {
            answered_rx.await.unwrap();
            size.set(40, 120);
            until(&mut client, b"hi!").await
        }
    };

    assert_eq!(code, 1);
    let (answer, report) = exchange.await.unwrap();
    assert_eq!(answer, naws_answer(24, 80));
    assert_eq!(report, naws_report(40, 120));
    // The station's `SB` bytes never reached the charset conversion, so the text after them is
    // exactly what it sent.
    assert!(seen.windows(3).any(|window| window == b"hi!"));
    assert!(!seen.windows(3).any(|window| window == [0xef, 0xbf, 0xbd]));
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn a_window_under_the_minimum_holds_the_shuttle_on_the_wait_page() {
    let root = root_with_conf("minsize", "单位甲 甲站 bbs-a.test 23 N UTF-8\n");
    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);
    let size = term.screen();
    // The transport reports a window below 80×24, so the first key read yields KEY_RESIZE and
    // the menu arm has to park on the wait page instead of repainting.
    size.set(10, 40);

    let (code, mut seen) = tokio::join! {
        bbs_net(&mut term, &mut session),
        async {
            let seen = until(&mut client, "终端窗口过小".as_bytes()).await;
            size.set(24, 80);
            tokio::time::sleep(Duration::from_millis(250)).await;
            // The wait page takes one key to look at the size again; the second one answers
            // the menu.
            client.push(b"\x03\x03");
            seen
        }
    };
    assert_eq!(code, 0);
    seen.extend(client.take_available());
    let seen = String::from_utf8_lossy(&seen).into_owned();
    let page = seen.find("终端窗口过小").unwrap();
    assert!(
        seen[page..].contains("\x1b[1;32mCtrl-C \x1b[33m退出]"),
        "the frame has to come back after the window is big enough: {seen}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

#[tokio::test]
async fn an_empty_table_still_offers_the_zeroed_station() {
    let root = root_with_conf("empty", "# 只有注释\n");
    let (mut term, mut client) = pair();
    let mut session = shuttle_session(&root, false);

    // The hand-built menu has no rows to page through, so C's `display_menu` complains and
    // waits; the cursor then still selects `bbsnet_conf[0]`, which was never written to.
    let (code, mut seen) = tokio::join! {
        bbs_net(&mut term, &mut session),
        async {
            // The first key answers the pager prompt, the second leaves the menu.
            let mut seen = type_after(&mut client, "没有可选项".as_bytes(), b"\r\x03").await;
            seen.extend(client.take_available());
            seen
        }
    };
    assert_eq!(code, 0);
    seen.extend(client.take_available());
    let seen = String::from_utf8_lossy(&seen).into_owned();
    assert!(seen.contains("没有可选项"), "{seen}");
    // Empty fields, and the padding `%*s` owes a full 20 cells for each of them.
    assert!(seen.contains("\x1b[20;1H\x1b[K|\x1b[1m单位: \x1b[1;33m\x1b[m                      \
                               站名: \x1b[1;33m\x1b[m                      类型: \x1b[1;33mTelnet\x1b[m"), "{seen}");
    assert!(
        seen.contains("连往: \x1b[1;33m                    \x1b[m  端口: \x1b[1;33m     \x1b[m"),
        "{seen}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// A GBK station receives the legacy-mapped middle dot: U+30FB in the UTF-8 session
/// stream is sent as GBK A1 A4 rather than glibc's `?` or a raw transliteration.
#[tokio::test]
async fn the_relay_applies_the_legacy_gbk_mapping_toward_a_gbk_station() {
    let root = std::env::temp_dir().join(format!("lbbs-bbsnet-legacy-{}", std::process::id()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let station_read = Arc::new(Mutex::new(Vec::new()));
    let read_log = station_read.clone();
    let echo = tokio::spawn(async move {
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut buf = [0u8; 64];
        let n = peer.read(&mut buf).await.unwrap();
        read_log.lock().unwrap().extend_from_slice(&buf[..n]);
        peer.shutdown().await.unwrap();
    });

    let (mut term, client) = pair();
    let mut session = shuttle_session(&root, false);
    let station = station("127.0.0.1", port, Tunnel::Telnet, "GBK");
    let (code, _seen) = tokio::join! {
        connect(&mut term, &mut session, &station),
        async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            client.push("A・B".as_bytes());
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    };
    assert_eq!(code, 1);
    echo.await.unwrap();
    assert_eq!(*station_read.lock().unwrap(), &[b'A', 0xa1, 0xa4, b'B']);
}

/// `test_bbs_net.c` #15: the outbound SSH keepalive fires once per 30-second interval, never
/// on a backward clock, and advances its mark only when it fires.
#[test]
fn the_ssh_keepalive_fires_at_the_interval_and_not_before() {
    let mut last_ms = 5000;
    assert_eq!(SSH_KEEPALIVE_INTERVAL_MS, 30_000);
    assert!(!ssh_keepalive_due(5000, &mut last_ms));
    assert!(!ssh_keepalive_due(
        5000 + SSH_KEEPALIVE_INTERVAL_MS - 1,
        &mut last_ms
    ));
    assert_eq!(last_ms, 5000, "a not-due check keeps the mark");
    assert!(ssh_keepalive_due(
        5000 + SSH_KEEPALIVE_INTERVAL_MS,
        &mut last_ms
    ));
    assert_eq!(last_ms, 5000 + SSH_KEEPALIVE_INTERVAL_MS);
    assert!(!ssh_keepalive_due(
        5000 + SSH_KEEPALIVE_INTERVAL_MS + 1,
        &mut last_ms
    ));
    assert!(
        !ssh_keepalive_due(4000, &mut last_ms),
        "a backward clock never triggers a keepalive"
    );
    assert_eq!(last_ms, 5000 + SSH_KEEPALIVE_INTERVAL_MS);
}
