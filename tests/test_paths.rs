/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Mirrors the seed section of `test_common.c:275` (`test_paths_seed`), the C tester added with
//! the `--config-dir/--data-dir/--log-dir` round. Where C checks its global buffers after each
//! `paths_init()`, the port checks the [`PathSet`] that `prepare` builds: the process global
//! answers the install layout until the daemon publishes one, and moving it under the other
//! tests of this binary would be a race C never has with its per-file tester.
use super::*;
use std::path::PathBuf;

fn scratch_root(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("lbbs-paths-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(dir.join("data")).unwrap();
    dir
}

/// The accessors answer the packaged layout before the daemon moves anything, where C leaves
/// its global buffers empty and asks the tester to pin names.
#[test]
fn the_defaults_reproduce_the_install_layout() {
    assert_eq!(CONF_BBSD(), "conf/bbsd.conf");
    assert_eq!(CONF_BBSNET(), "conf/bbsnet.conf");
    assert_eq!(CONF_BWF(), "conf/badwords.conf");
    assert_eq!(CONF_DENY_REG(), "conf/deny_reg.conf");
    assert_eq!(SSH_HOST_RSA_KEY(), "conf/ssh_host_rsa_key");
    assert_eq!(SSH_HOST_ED25519_KEY(), "conf/ssh_host_ed25519_key");
    assert_eq!(SSH_HOST_ECDSA_KEY(), "conf/ssh_host_ecdsa_key");
    assert_eq!(LOG_FILE_INFO(), "log/bbsd.log");
    assert_eq!(LOG_FILE_ERROR(), "log/error.log");
    assert_eq!(LOG_FILE_INNBBSD_INFO(), "log/innbbsd.log");
    assert_eq!(LOG_FILE_INNBBSD_ERROR(), "log/innbbsd_error.log");
    assert_eq!(CONF_MENU(), "var/menu_merged.conf");
    assert_eq!(CONF_TOP10_MENU(), "var/bbs_top_menu.conf");
    assert_eq!(SSH_KNOWN_HOSTS(), "var/known_hosts");
    assert_eq!(VAR_BBS_TOP(), "var/bbs_top.txt");
    assert_eq!(VAR_ARTICLE_CACHE_DIR(), "var/articles");
    assert_eq!(VAR_EDIT_TEMP_DIR(), "var/edit_temp");
    assert_eq!(VAR_GEN_EX_MENU_DIR(), "var/gen_ex");
    assert_eq!(VAR_SECTION_AID_LOC_DIR(), "var/section_aid_loc");
    assert_eq!(DATA_WELCOME(), "var/data/welcome.txt");
    // The ".~" shm placeholders of C's tables are not ported: the pools are memory here.
    assert_eq!(CONF_CA_CERT(), DEFAULT_DB_CA_CERT);
}

/// C pins every table name through the relocation ("the names live only in the relocation
/// tables, so a typo would break deployment without a compile error").
#[test]
fn a_custom_triplet_rebases_every_name() {
    let set = PathSet::build("etc/bbs", "srv/var", "srv/log");
    assert_eq!(set.conf_bbsd, "etc/bbs/bbsd.conf");
    assert_eq!(set.conf_deny_reg, "etc/bbs/deny_reg.conf");
    assert_eq!(set.ssh_host_rsa_key, "etc/bbs/ssh_host_rsa_key");
    assert_eq!(set.ssh_host_ed25519_key, "etc/bbs/ssh_host_ed25519_key");
    assert_eq!(set.ssh_host_ecdsa_key, "etc/bbs/ssh_host_ecdsa_key");
    assert_eq!(set.log_file_info, "srv/log/bbsd.log");
    assert_eq!(set.log_file_error, "srv/log/error.log");
    assert_eq!(set.log_file_innbbsd_info, "srv/log/innbbsd.log");
    assert_eq!(set.log_file_innbbsd_error, "srv/log/innbbsd_error.log");
    assert_eq!(set.conf_menu, "srv/var/menu_merged.conf");
    assert_eq!(set.var_bbsd_lock, "srv/var/bbsd.lock");
    assert_eq!(set.var_article_cache_dir, "srv/var/articles");
    assert_eq!(set.var_section_aid_loc_dir, "srv/var/section_aid_loc");
    assert_eq!(set.data_welcome, "srv/var/data/welcome.txt");
    assert_eq!(set.data_editor_help, "srv/var/data/editor_help.txt");

    // The CA certificate rebases onto the configuration directory, C's precision of
    // `FILE_PATH_LEN - 14` being the room for `/ca_cert.pem`.
    let root = scratch_root("ca");
    std::fs::create_dir_all(root.join("etc/bbs")).unwrap();
    let rebased = rebased("etc/bbs", "ca_cert.pem");
    assert_eq!(rebased, "etc/bbs/ca_cert.pem");
    std::fs::remove_dir_all(&root).unwrap();
}

/// The seed section: `paths_init` with the default directories creates `<data-dir>/data`,
/// copies the shipped screens — and only those the tree ships — and leaves the site's later
/// edits alone on the next start.
#[test]
fn the_default_run_seeds_the_shipped_screens() {
    let root = scratch_root("seed");
    std::fs::write(root.join("data/welcome.txt"), "welcome\n").unwrap();
    std::fs::write(
        root.join(format!("data/welcome.txt{FILE_VARIANT_SUFFIX}")),
        "wide\n",
    )
    .unwrap();

    // The default directory strings, so publishing cannot change any other test's answer.
    paths_init(DEFAULT_CONFIG_DIR, DEFAULT_DATA_DIR, DEFAULT_LOG_DIR, &root)
        .expect("paths_init with the defaults");

    assert!(root.join("var/data").is_dir(), "<data-dir>/data is created");
    assert_eq!(
        std::fs::read(root.join("var/data/welcome.txt")).unwrap(),
        b"welcome\n"
    );
    assert!(
        root.join(format!("var/data/welcome.txt{FILE_VARIANT_SUFFIX}"))
            .exists(),
        "the .eaw variant is seeded too"
    );
    assert!(
        !root.join("var/data/goodbye.txt").exists(),
        "a screen the install tree does not ship is not faked"
    );
    assert!(root.join("log").is_dir() && root.join("var").is_dir());

    // The runtime copy wins: `data_file_seed` only creates a file that is not there.
    std::fs::write(root.join("var/data/welcome.txt"), "edited\n").unwrap();
    std::fs::write(root.join("data/welcome.txt"), "shipped again\n").unwrap();
    paths_init(DEFAULT_CONFIG_DIR, DEFAULT_DATA_DIR, DEFAULT_LOG_DIR, &root)
        .expect("paths_init again");
    assert_eq!(
        std::fs::read(root.join("var/data/welcome.txt")).unwrap(),
        b"edited\n",
        "a second pass does not overwrite the runtime copy"
    );

    std::fs::remove_dir_all(&root).unwrap();
}

/// `--log-dir` rebases the log names but keeps them, and the directory is created for the
/// log's own `fopen` (`test_common.c`, the custom-log pass).
#[test]
fn a_custom_log_directory_is_created_and_named() {
    let root = scratch_root("logdir");
    let set = prepare("conf", "var", "logs_seed", &root).expect("prepare with a custom log dir");
    assert!(root.join("logs_seed").is_dir());
    assert_eq!(set.log_file_info, "logs_seed/bbsd.log");
    assert_eq!(set.log_file_error, "logs_seed/error.log");

    // Back on the default, the names return; the directory created for the test goes with it.
    let back = prepare("conf", "var", "log", &root).expect("prepare back on the default");
    assert_eq!(back.log_file_info, "log/bbsd.log");
    let _ = std::fs::remove_dir(root.join("logs_seed"));
    std::fs::remove_dir_all(&root).unwrap();
}

/// The `.eaw` sibling is a separate shipped file; a seed whose copy fails must not leave the
/// half-written target standing, since it would win over the shipped file on every later start.
#[test]
fn a_seed_target_that_exists_is_left_alone() {
    let root = scratch_root("exists");
    std::fs::write(root.join("data/welcome.txt"), "shipped\n").unwrap();
    std::fs::create_dir_all(root.join("var/data")).unwrap();
    std::fs::write(root.join("var/data/welcome.txt"), "site\n").unwrap();

    seed_file(
        &root.join("data/welcome.txt"),
        &root.join("var/data/welcome.txt"),
    )
    .expect("an existing target is the success C reports");
    assert_eq!(
        std::fs::read(root.join("var/data/welcome.txt")).unwrap(),
        b"site\n"
    );
    std::fs::remove_dir_all(&root).unwrap();
}
