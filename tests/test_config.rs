/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

#[test]
fn parses_live_style_config_with_crlf_and_comments() {
    let text = "bbs_id LBBS-devel\r\nbbs_name MyBBS\r\nbbs_port 2323\r\n\
                    bbs_editor_scroll_region 1\r\n\
                    bbs_max_client 1000 # Keep it as low as possible\r\n\
                    bbs_start_dt 2000-10-30\r\nbbs_sys_id 600\r\n\r\n";
    let (cfg, warns) = parse(text);
    assert_eq!(cfg.bbs_id, "LBBS-devel");
    assert_eq!(cfg.bbs_name, "MyBBS");
    assert_eq!(cfg.telnet_port, 2323);
    assert!(
        cfg.editor_scroll_region,
        "bbs_editor_scroll_region 1 turns the region on"
    );
    assert_eq!(cfg.max_client, 1000);
    assert_eq!(cfg.start_dt, "2000年10月30日");
    assert_eq!(cfg.sys_id, 600);
    assert!(warns.0.is_empty(), "{warns:?}");
}

/// `init.c:149-157` (`5da34eb`): a toggle, not a number — anything but `0` and `1` is reported and
/// left off, because an unverified DECSTBM client is exactly the case the switch exists for.
#[test]
fn editor_scroll_region_outside_the_toggle_falls_back_to_off() {
    let (cfg, warns) = parse("bbs_editor_scroll_region 7\n");
    assert!(!cfg.editor_scroll_region);
    assert_eq!(warns.0.len(), 1);
    assert!(warns.0[0].starts_with("Ignore config bbs_editor_scroll_region"));

    let (cfg, warns) = parse("bbs_editor_scroll_region 0\n");
    assert!(!cfg.editor_scroll_region);
    assert!(warns.0.is_empty(), "{warns:?}");
}

/// `bbs_ws_port` (`init.c:136-139`, `6a39ba3`): the third listener's port, 0 (the default) to
/// keep it closed.
#[test]
fn the_websocket_port_is_parsed_and_defaults_off() {
    let (cfg, warns) = parse("bbs_ws_port 2424\n");
    assert_eq!(cfg.ws_port, 2424);
    assert!(warns.0.is_empty(), "{warns:?}");

    let (cfg, _) = parse("");
    assert_eq!(cfg.ws_port, 0, "no listener until the site configures one");
}

#[test]
fn keys_are_case_insensitive() {
    let (cfg, _) = parse("DB_HOST db.example.com\nBBS_Name Whatever\n");
    assert_eq!(cfg.db.host, "db.example.com");
    assert_eq!(cfg.bbs_name, "Whatever");
}

#[test]
fn start_dt_pads_to_minimum_width() {
    let (cfg, _) = parse("bbs_start_dt 2000-1-5\n");
    assert_eq!(cfg.start_dt, "2000年 1月 5日");
}

#[test]
fn out_of_range_client_limits_fall_back_to_the_hard_limit() {
    let (cfg, warns) = parse("bbs_max_client 0\nbbs_max_client_per_ip 99999\n");
    assert_eq!(cfg.max_client, MAX_CLIENT_LIMIT);
    assert_eq!(cfg.max_client_per_ip, MAX_CLIENT_PER_IP_LIMIT);
    assert_eq!(warns.0.len(), 2);
}

#[test]
fn above_cap_client_limit_resets_to_the_cap() {
    let (cfg, warns) = parse("bbs_max_client 20000\n");
    assert_eq!(cfg.max_client, MAX_CLIENT_LIMIT);
    assert_eq!(warns.0.len(), 1);
}

#[test]
fn client_limit_caps_match_the_reference() {
    assert_eq!(MAX_CLIENT_LIMIT, 10000);
    assert_eq!(MAX_CLIENT_PER_IP_LIMIT, 10000);
    assert!(MAX_CLIENT_PER_IP_LIMIT <= MAX_CLIENT_LIMIT);
}

#[test]
fn extra_uncommented_token_rejects_the_line() {
    let (cfg, warns) = parse("bbs_port 2323 2324\nbbs_sys_id 7\n");
    assert_eq!(
        cfg.telnet_port, 23,
        "line with an extra token must be skipped"
    );
    assert_eq!(cfg.sys_id, 7);
    assert_eq!(warns.0.len(), 1);
}

#[test]
fn unknown_keys_are_logged_and_ignored() {
    let (cfg, warns) = parse("bbs_nonsense hi\n");
    assert_eq!(cfg.bbs_id, "Example BBS");
    assert_eq!(
        warns.0,
        vec!["Unknown config bbs_nonsense = hi".to_string()]
    );
}

#[test]
fn atoi_stops_at_the_first_non_digit() {
    assert_eq!(c_atoi("2323abc"), 2323);
    assert_eq!(c_atoi("  -12x"), -12);
    assert_eq!(c_atoi("abc"), 0);
    assert_eq!(c_atoi("+7"), 7);
}

#[test]
fn truncation_does_not_split_a_utf8_char() {
    assert_eq!(c_trunc("abcd", 2), "ab");
    assert_eq!(c_trunc("中文", 1), "");
    assert_eq!(c_trunc("中文", 4), "中");
}

#[test]
fn db_use_tls_is_off_by_default_and_only_accepts_zero_or_one() {
    let (cfg, _) = parse("db_host localhost\n");
    assert!(!cfg.db.use_tls);

    let (cfg, warns) = parse("db_use_tls 1\n");
    assert!(cfg.db.use_tls);
    assert!(warns.0.is_empty(), "{warns:?}");

    let (cfg, warns) = parse("db_use_tls 0\n");
    assert!(!cfg.db.use_tls);
    assert!(warns.0.is_empty(), "{warns:?}");

    let (cfg, warns) = parse("db_use_tls 2\n");
    assert!(!cfg.db.use_tls, "an invalid value falls back to off");
    assert!(
        warns.0.iter().any(|w| w.contains("db_use_tls")),
        "{warns:?}"
    );
}

/// `backend` (`init.c:343-356`): `leafok` and `mysql` are the same backend, `phpbb` selects the
/// deferred bridge, and an incorrect value keeps the current selection — which C spells by not
/// touching `BBS_backend` in the else branch.
#[test]
fn backend_accepts_three_names_and_keeps_the_value_on_nonsense() {
    let (cfg, _) = parse("");
    assert!(matches!(cfg.backend, Backend::Leafok));

    let (cfg, warns) = parse("backend mysql\n");
    assert!(matches!(cfg.backend, Backend::Leafok));
    assert!(warns.0.is_empty(), "{warns:?}");

    let (cfg, warns) = parse("BACKEND PhpBB\n");
    assert!(matches!(cfg.backend, Backend::Phpbb));
    assert!(warns.0.is_empty(), "{warns:?}");

    let (cfg, warns) = parse("backend nonsense\n");
    assert!(
        matches!(cfg.backend, Backend::Leafok),
        "an incorrect value keeps leafok"
    );
    assert_eq!(
        warns.0,
        vec!["Ignore config backend with incorrect value nonsense"]
    );
}

/// The phpbb path keys (`init.c:358-372`) parse into plain truncated strings; the numeric keys
/// (`:373-395`) keep the current value when out of range, unlike the innd keys which reset.
#[test]
fn phpbb_keys_parse_without_validation_and_keep_values_out_of_range() {
    let (cfg, warns) = parse(
        "phpbb_worker /srv/connector/bin/lbbs-worker.php\nphpbb_root /srv/phpBB3\nphpbb_daemon /srv/lbbs/var/phpbbd.sock\n",
    );
    assert_eq!(cfg.phpbb_worker, "/srv/connector/bin/lbbs-worker.php");
    assert_eq!(cfg.phpbb_root, "/srv/phpBB3");
    assert_eq!(cfg.phpbb_daemon, "/srv/lbbs/var/phpbbd.sock");
    assert!(warns.0.is_empty(), "{warns:?}");

    let (cfg, warns) = parse("phpbb_batch_limit 0\n");
    assert_eq!(cfg.phpbb_batch_limit, 1000, "the default stays");
    assert_eq!(
        warns.0,
        vec!["Ignore config phpbb_batch_limit with incorrect value 0"]
    );

    let (cfg, warns) = parse("phpbb_batch_limit 1001\nphpbb_worker_count 65\n");
    assert_eq!(cfg.phpbb_batch_limit, 1000);
    assert_eq!(cfg.phpbb_worker_count, 4);
    assert_eq!(warns.0.len(), 2);

    let (cfg, warns) = parse("phpbb_batch_limit 500\nphpbb_worker_count 8\n");
    assert_eq!(cfg.phpbb_batch_limit, 500);
    assert_eq!(cfg.phpbb_worker_count, 8);
    assert!(warns.0.is_empty(), "{warns:?}");
}

/// `section_list_load_interval` (`init.c:397-406`): 1..=3600 seconds, out-of-range keeps the
/// current value.
#[test]
fn section_list_load_interval_accepts_one_second_to_one_hour() {
    let (cfg, _) = parse("");
    assert_eq!(cfg.section_list_load_interval, 1);

    let (cfg, warns) = parse("section_list_load_interval 3600\n");
    assert_eq!(cfg.section_list_load_interval, 3600);
    assert!(warns.0.is_empty(), "{warns:?}");

    let (cfg, warns) = parse("section_list_load_interval 0\nsection_list_load_interval 3601\n");
    assert_eq!(cfg.section_list_load_interval, 1, "both refuse to move it");
    assert_eq!(warns.0.len(), 2);
}
