/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! Filesystem layout, mirroring the relocation tables of `src/common.c`
//! (`config_file_paths` `:48`, `log_file_paths` `:59`, `data_dir_paths` `:69`,
//! `data_screen_paths` `88`) and `paths_init()` (`364-443`).
//!
//! All paths are relative to the server root, which the C daemon derives from its own
//! executable location (`main.c:274-287`). [`paths_init`] (`main.c:298-304`) rebases every
//! relocatable name onto
//! the startup directories of `--config-dir` / `--data-dir` / `--log-dir` and seeds the
//! site-maintained screens into `<data-dir>/data`, which the site owns from then on. The
//! accessors below answer the install-layout defaults (`common.c:162-164`) until then, where
//! C leaves its global buffers empty and asks each tester to pin the names it drives — a
//! tester that never calls `paths_init()` still sees the packaged layout here.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;
use std::sync::{Mutex, OnceLock};

#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

/// The defaults of `BBS_config_dir` / `BBS_data_dir` / `BBS_log_dir` (`common.c:162-164`),
/// which reproduce the install layout.
pub const DEFAULT_CONFIG_DIR: &str = "conf";
pub const DEFAULT_DATA_DIR: &str = "var";
pub const DEFAULT_LOG_DIR: &str = "log";

/// `gen_section_menu.php:35`: the hand-written half of the menu, which that tool copies into
/// [`CONF_MENU`] before appending the section menus it reads from the database.
pub const CONF_MENU_SRC: &str = "conf/menu.conf";

/// `FILE_VARIANT_SUFFIX` (`include/file_loader.h:18`): the variable-width sibling of a data file.
pub const FILE_VARIANT_SUFFIX: &str = ".eaw";

/// `DATA_FILE` (`utils/game/chicken.c:31`): the chicken records stay under the install tree's
/// `var/`; the game is a separate program and its directory is not in C's relocation tables.
pub const VAR_CHICKEN_DIR: &str = "var/chicken";

/// The relocated name of one path, spelled out per [`PathSet`] field below.
fn rebased(dir: &str, name: &str) -> String {
    format!("{dir}/{name}")
}

/// Every path C keeps in a global buffer that `paths_init()` writes, under one of the three
/// startup directories. `DB_ca_cert` is not here: C owns it in `database.c:24` and rebases it
/// from `bbsd`'s own `main()` (`main.c:328`), not from `paths_init()`.
pub struct PathSet {
    /// `config_file_paths` (`common.c:48-56`).
    pub conf_bbsd: String,
    pub conf_bbsnet: String,
    pub conf_bwf: String,
    pub conf_deny_reg: String,
    pub ssh_host_rsa_key: String,
    pub ssh_host_ed25519_key: String,
    pub ssh_host_ecdsa_key: String,

    /// `log_file_paths` (`common.c:59-66`).
    pub log_file_info: String,
    pub log_file_error: String,
    pub log_file_innbbsd_info: String,
    pub log_file_innbbsd_error: String,
    pub log_file_phpbbd_info: String,
    pub log_file_phpbbd_error: String,

    /// `data_dir_paths` (`common.c:69-85`), minus the five `*.~` shm anchors and
    /// `trie_dict_shm_innbbsd.~`: the port's pools are ordinary memory.
    pub conf_menu: String,
    pub conf_top10_menu: String,
    pub ssh_known_hosts: String,
    pub var_bbs_top: String,
    pub var_bbsd_lock: String,
    pub var_article_cache_dir: String,
    pub var_edit_temp_dir: String,
    pub var_gen_ex_menu_dir: String,
    pub var_section_aid_loc_dir: String,

    /// `data_screen_paths` (`common.c:88-102`): `<data-dir>/data/<name>`.
    pub data_welcome: String,
    pub data_goodbye: String,
    pub data_eula: String,
    pub data_license: String,
    pub data_copyright: String,
    pub data_version: String,
    pub data_login_error: String,
    pub data_active_board: String,
    pub data_article_help: String,
    pub data_reader_help: String,
    pub data_user_help: String,
    pub data_mail_help: String,
    pub data_editor_help: String,
}

impl PathSet {
    fn build(config_dir: &str, data_dir: &str, log_dir: &str) -> PathSet {
        PathSet {
            conf_bbsd: rebased(config_dir, "bbsd.conf"),
            conf_bbsnet: rebased(config_dir, "bbsnet.conf"),
            conf_bwf: rebased(config_dir, "badwords.conf"),
            conf_deny_reg: rebased(config_dir, "deny_reg.conf"),
            ssh_host_rsa_key: rebased(config_dir, "ssh_host_rsa_key"),
            ssh_host_ed25519_key: rebased(config_dir, "ssh_host_ed25519_key"),
            ssh_host_ecdsa_key: rebased(config_dir, "ssh_host_ecdsa_key"),

            log_file_info: rebased(log_dir, "bbsd.log"),
            log_file_error: rebased(log_dir, "error.log"),
            log_file_innbbsd_info: rebased(log_dir, "innbbsd.log"),
            log_file_innbbsd_error: rebased(log_dir, "innbbsd_error.log"),
            log_file_phpbbd_info: rebased(log_dir, "phpbbd.log"),
            log_file_phpbbd_error: rebased(log_dir, "phpbbd_error.log"),

            conf_menu: rebased(data_dir, "menu_merged.conf"),
            conf_top10_menu: rebased(data_dir, "bbs_top_menu.conf"),
            ssh_known_hosts: rebased(data_dir, "known_hosts"),
            var_bbs_top: rebased(data_dir, "bbs_top.txt"),
            var_bbsd_lock: rebased(data_dir, "bbsd.lock"),
            var_article_cache_dir: rebased(data_dir, "articles"),
            var_edit_temp_dir: rebased(data_dir, "edit_temp"),
            var_gen_ex_menu_dir: rebased(data_dir, "gen_ex"),
            var_section_aid_loc_dir: rebased(data_dir, "section_aid_loc"),

            data_welcome: rebased(data_dir, "data/welcome.txt"),
            data_goodbye: rebased(data_dir, "data/goodbye.txt"),
            data_eula: rebased(data_dir, "data/eula.txt"),
            data_license: rebased(data_dir, "data/license.txt"),
            data_copyright: rebased(data_dir, "data/copyright.txt"),
            data_version: rebased(data_dir, "data/version.txt"),
            data_login_error: rebased(data_dir, "data/login_error.txt"),
            data_active_board: rebased(data_dir, "data/active_board.txt"),
            data_article_help: rebased(data_dir, "data/article_help.txt"),
            data_reader_help: rebased(data_dir, "data/reader_help.txt"),
            data_user_help: rebased(data_dir, "data/user_help.txt"),
            data_mail_help: rebased(data_dir, "data/mail_help.txt"),
            data_editor_help: rebased(data_dir, "data/editor_help.txt"),
        }
    }
}

/// The directories in force, set by [`paths_init`]. A daemon calls it once; a test that wants
/// another layout calls it again, as `test_common.c`'s seed section does.
static PATHS: Mutex<Option<&'static PathSet>> = Mutex::new(None);
static PATHS_DEFAULT: OnceLock<&'static PathSet> = OnceLock::new();

fn current() -> &'static PathSet {
    let set = {
        let guard = PATHS.lock().unwrap_or_else(|err| err.into_inner());
        *guard
    };
    set.unwrap_or_else(|| {
        *PATHS_DEFAULT.get_or_init(|| {
            Box::leak(Box::new(PathSet::build(
                DEFAULT_CONFIG_DIR,
                DEFAULT_DATA_DIR,
                DEFAULT_LOG_DIR,
            )))
        })
    })
}

// One accessor per C global buffer, under the C name, filled from the table on first read.
// `CONF_BBSD` (`common.c:107`).
#[allow(non_snake_case)]
pub fn CONF_BBSD() -> &'static str {
    current().conf_bbsd.as_str()
}
/// `CONF_BBSNET` (`common.c:109`).
#[allow(non_snake_case)]
pub fn CONF_BBSNET() -> &'static str {
    current().conf_bbsnet.as_str()
}
/// `CONF_BWF` (`common.c:110`).
#[allow(non_snake_case)]
pub fn CONF_BWF() -> &'static str {
    current().conf_bwf.as_str()
}
/// `CONF_DENY_REG` (`common.c:111`).
#[allow(non_snake_case)]
pub fn CONF_DENY_REG() -> &'static str {
    current().conf_deny_reg.as_str()
}
/// `SSH_HOST_RSA_KEY_FILE` (`common.c:113`).
#[allow(non_snake_case)]
pub fn SSH_HOST_RSA_KEY() -> &'static str {
    current().ssh_host_rsa_key.as_str()
}
/// `SSH_HOST_ED25519_KEY_FILE` (`common.c:114`).
#[allow(non_snake_case)]
pub fn SSH_HOST_ED25519_KEY() -> &'static str {
    current().ssh_host_ed25519_key.as_str()
}
/// `SSH_HOST_ECDSA_KEY_FILE` (`common.c:115`).
#[allow(non_snake_case)]
pub fn SSH_HOST_ECDSA_KEY() -> &'static str {
    current().ssh_host_ecdsa_key.as_str()
}
/// `LOG_FILE_INFO` (`common.c:118`).
#[allow(non_snake_case)]
pub fn LOG_FILE_INFO() -> &'static str {
    current().log_file_info.as_str()
}
/// `LOG_FILE_ERROR` (`common.c:119`).
#[allow(non_snake_case)]
pub fn LOG_FILE_ERROR() -> &'static str {
    current().log_file_error.as_str()
}
/// `LOG_FILE_INNBBSD_INFO` (`common.c:120`), which the innbbsd binary used to keep to itself.
#[allow(non_snake_case)]
pub fn LOG_FILE_INNBBSD_INFO() -> &'static str {
    current().log_file_innbbsd_info.as_str()
}
/// `LOG_FILE_INNBBSD_ERROR` (`common.c:121`).
#[allow(non_snake_case)]
pub fn LOG_FILE_INNBBSD_ERROR() -> &'static str {
    current().log_file_innbbsd_error.as_str()
}
/// `LOG_FILE_PHPBBD_INFO` (`common.c:122`).
#[allow(non_snake_case)]
pub fn LOG_FILE_PHPBBD_INFO() -> &'static str {
    current().log_file_phpbbd_info.as_str()
}
/// `LOG_FILE_PHPBBD_ERROR` (`common.c:123`).
#[allow(non_snake_case)]
pub fn LOG_FILE_PHPBBD_ERROR() -> &'static str {
    current().log_file_phpbbd_error.as_str()
}
/// `CONF_MENU` (`common.c:108`).
#[allow(non_snake_case)]
pub fn CONF_MENU() -> &'static str {
    current().conf_menu.as_str()
}
/// `CONF_TOP10_MENU` (`common.c:112`).
#[allow(non_snake_case)]
pub fn CONF_TOP10_MENU() -> &'static str {
    current().conf_top10_menu.as_str()
}
/// `SSH_KNOWN_HOSTS_FILE` (`common.c:116`).
#[allow(non_snake_case)]
pub fn SSH_KNOWN_HOSTS() -> &'static str {
    current().ssh_known_hosts.as_str()
}
/// `VAR_BBS_TOP` (`common.c:139`).
#[allow(non_snake_case)]
pub fn VAR_BBS_TOP() -> &'static str {
    current().var_bbs_top.as_str()
}

/// `VAR_BBSD_LOCK` (`common.c:151-154`): the instance lock that keeps one data directory to a
/// single `bbsd`. It sits next to the pool anchors inside the directory, so a second data
/// directory on the same host gets its own (`common.c:151-153`), and it is never unlinked: a
/// lock file that gets replaced lets two holders lock two different inodes.
#[allow(non_snake_case)]
pub fn VAR_BBSD_LOCK() -> &'static str {
    current().var_bbsd_lock.as_str()
}

/// `VAR_ARTICLE_CACHE_DIR` (`common.c:156`).
#[allow(non_snake_case)]
pub fn VAR_ARTICLE_CACHE_DIR() -> &'static str {
    current().var_article_cache_dir.as_str()
}
/// `VAR_EDIT_TEMP_DIR` (`common.c:157`): the editor draft files, one per account.
#[allow(non_snake_case)]
pub fn VAR_EDIT_TEMP_DIR() -> &'static str {
    current().var_edit_temp_dir.as_str()
}
/// `VAR_GEN_EX_MENU_DIR` (`common.c:158`).
#[allow(non_snake_case)]
pub fn VAR_GEN_EX_MENU_DIR() -> &'static str {
    current().var_gen_ex_menu_dir.as_str()
}
/// `VAR_SECTION_AID_LOC_DIR` (`common.c:159`).
#[allow(non_snake_case)]
pub fn VAR_SECTION_AID_LOC_DIR() -> &'static str {
    current().var_section_aid_loc_dir.as_str()
}

/// `DATA_WELCOME` (`common.c:125`).
#[allow(non_snake_case)]
pub fn DATA_WELCOME() -> &'static str {
    current().data_welcome.as_str()
}
/// `DATA_GOODBYE` (`common.c:126`).
#[allow(non_snake_case)]
pub fn DATA_GOODBYE() -> &'static str {
    current().data_goodbye.as_str()
}
/// `DATA_EULA` (`common.c:127`).
#[allow(non_snake_case)]
pub fn DATA_EULA() -> &'static str {
    current().data_eula.as_str()
}
/// `DATA_LICENSE` (`common.c:128`).
#[allow(non_snake_case)]
pub fn DATA_LICENSE() -> &'static str {
    current().data_license.as_str()
}
/// `DATA_COPYRIGHT` (`common.c:129`).
#[allow(non_snake_case)]
pub fn DATA_COPYRIGHT() -> &'static str {
    current().data_copyright.as_str()
}
/// `DATA_VERSION` (`common.c:130`).
#[allow(non_snake_case)]
pub fn DATA_VERSION() -> &'static str {
    current().data_version.as_str()
}
/// `DATA_LOGIN_ERROR` (`common.c:131`).
#[allow(non_snake_case)]
pub fn DATA_LOGIN_ERROR() -> &'static str {
    current().data_login_error.as_str()
}
/// `DATA_ACTIVE_BOARD` (`common.c:132`).
#[allow(non_snake_case)]
pub fn DATA_ACTIVE_BOARD() -> &'static str {
    current().data_active_board.as_str()
}
/// The five paged help files of `common.c:133-137`: the article list, the text reader, the user
/// screens, the mail boxes and the editor. `DATA_ARTICLE_HELP` (`common.c:133`).
#[allow(non_snake_case)]
pub fn DATA_ARTICLE_HELP() -> &'static str {
    current().data_article_help.as_str()
}
/// `DATA_READER_HELP` (`common.c:134`).
#[allow(non_snake_case)]
pub fn DATA_READER_HELP() -> &'static str {
    current().data_reader_help.as_str()
}
/// `DATA_USER_HELP` (`common.c:135`).
#[allow(non_snake_case)]
pub fn DATA_USER_HELP() -> &'static str {
    current().data_user_help.as_str()
}
/// `DATA_MAIL_HELP` (`common.c:136`).
#[allow(non_snake_case)]
pub fn DATA_MAIL_HELP() -> &'static str {
    current().data_mail_help.as_str()
}
/// `DATA_EDITOR_HELP` (`common.c:137`).
#[allow(non_snake_case)]
pub fn DATA_EDITOR_HELP() -> &'static str {
    current().data_editor_help.as_str()
}

/// `data_files_load_startup` (`common.c:167-181`): files preloaded into memory at startup, in
/// the C order. A function, not a table, because the names it spells are only in force once
/// [`paths_init`] has run.
#[allow(non_snake_case)]
pub fn DATA_FILES_STARTUP() -> [&'static str; 14] {
    [
        DATA_WELCOME(),
        DATA_GOODBYE(),
        DATA_EULA(),
        DATA_LICENSE(),
        DATA_COPYRIGHT(),
        DATA_VERSION(),
        DATA_LOGIN_ERROR(),
        DATA_ACTIVE_BOARD(),
        DATA_ARTICLE_HELP(),
        DATA_READER_HELP(),
        DATA_USER_HELP(),
        DATA_MAIL_HELP(),
        DATA_EDITOR_HELP(),
        VAR_BBS_TOP(),
    ]
}

/// `DB_ca_cert` (`database.c:24`): the packaged default, until `bbsd`'s `main()` rewrites it
/// onto the configuration directory (`main.c:328`). `innbbsd` never rewrites it, as in C.
/// C truncates at `FILE_PATH_LEN - 14`; the port keeps the whole string.
pub const DEFAULT_DB_CA_CERT: &str = "conf/ca_cert.pem";

static DB_CA_CERT: Mutex<Option<&'static str>> = Mutex::new(None);

/// The `snprintf(DB_ca_cert, …, "%.*s/ca_cert.pem", …)` of `main.c:328`.
pub fn rebase_db_ca_cert(config_dir: &str) {
    let path: &'static str = Box::leak(rebased(config_dir, "ca_cert.pem").into_boxed_str());
    *DB_CA_CERT.lock().unwrap_or_else(|err| err.into_inner()) = Some(path);
}

/// The CA certificate path in force for the database connection.
#[allow(non_snake_case)]
pub fn CONF_CA_CERT() -> &'static str {
    let guard = DB_CA_CERT.lock().unwrap_or_else(|err| err.into_inner());
    (*guard).unwrap_or(DEFAULT_DB_CA_CERT)
}

/// `paths_init()` refused: a joined path of `FILE_PATH_LEN` or more (`common.c:371-420`'s
/// `snprintf` guards), or a startup directory that could not be created. C reports the detail
/// through `log_error()`, which before `log_begin()` only reaches the error stream.
#[derive(Debug)]
pub struct PathSetupError {
    pub path: String,
    pub message: String,
}

impl std::fmt::Display for PathSetupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for PathSetupError {}

/// `data_dir_ensure()` (`common.c:280-290`): `mkdir(path, 0750)`, where `EEXIST` is success.
fn ensure_dir(path: &Path, display: &str) -> Result<(), PathSetupError> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o750);
    match builder.create(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(err) => Err(PathSetupError {
            path: display.to_string(),
            message: format!("mkdir({display}) error: {err}"),
        }),
    }
}

/// `data_file_seed()` (`common.c:293-362`): copy the shipped screen to the data directory only
/// while the runtime copy is missing — `<data-dir>/data` belongs to the site from then on. A
/// missing shipped file is success; a partial copy is unlinked, because it would win over the
/// shipped file on every later start.
fn seed_file(from: &Path, to: &Path) -> Result<(), io::Error> {
    if from.metadata().is_err() {
        return Ok(());
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    options.mode(0o640);
    let mut out = match options.open(to) {
        Ok(out) => out,
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => return Ok(()),
        Err(err) => return Err(err),
    };
    match File::open(from).and_then(|mut source| io::copy(&mut source, &mut out)) {
        Ok(_) => Ok(()),
        Err(err) => {
            drop(out);
            let _ = fs::remove_file(to);
            Err(err)
        }
    }
}

/// `paths_init()` (`common.c:364-443`): point every relocatable path at the startup directories
/// and seed the editable screens under `<data-dir>/data` from the install tree, which must be
/// the process's current directory — the shipped files resolve there. `install_root` stands for
/// that directory so the port can hand the join to an absolute root.
///
/// C returns `-1` when a directory cannot be created and reports a seed failure as a log line
/// only; the port returns the mkdir error and prints the seed lines on the error stream, which
/// is all `log_error()` reaches before `log_begin()`.
pub fn paths_init(
    config_dir: &str,
    data_dir: &str,
    log_dir: &str,
    install_root: &Path,
) -> Result<(), PathSetupError> {
    let set = prepare(config_dir, data_dir, log_dir, install_root)?;
    *PATHS.lock().unwrap_or_else(|err| err.into_inner()) = Some(set);
    Ok(())
}

/// The `snprintf` guards of `common.c:371-420`: a joined `dir/name` reaching `FILE_PATH_LEN`
/// refuses the whole pass, with each table's own wording. The port builds `String`s, so the
/// length is checked after the join rather than truncated into a fixed buffer.
fn refuse_long(
    set: &PathSet,
    config_dir: &str,
    data_dir: &str,
    log_dir: &str,
) -> Result<(), PathSetupError> {
    let joined: [(&str, &str, &String); 35] = [
        ("Configuration", config_dir, &set.conf_bbsd),
        ("Configuration", config_dir, &set.conf_bbsnet),
        ("Configuration", config_dir, &set.conf_bwf),
        ("Configuration", config_dir, &set.conf_deny_reg),
        ("Configuration", config_dir, &set.ssh_host_rsa_key),
        ("Configuration", config_dir, &set.ssh_host_ed25519_key),
        ("Configuration", config_dir, &set.ssh_host_ecdsa_key),
        ("Log", log_dir, &set.log_file_info),
        ("Log", log_dir, &set.log_file_error),
        ("Log", log_dir, &set.log_file_innbbsd_info),
        ("Log", log_dir, &set.log_file_innbbsd_error),
        ("Log", log_dir, &set.log_file_phpbbd_info),
        ("Log", log_dir, &set.log_file_phpbbd_error),
        ("Data", data_dir, &set.conf_menu),
        ("Data", data_dir, &set.conf_top10_menu),
        ("Data", data_dir, &set.ssh_known_hosts),
        ("Data", data_dir, &set.var_bbs_top),
        ("Data", data_dir, &set.var_bbsd_lock),
        ("Data", data_dir, &set.var_article_cache_dir),
        ("Data", data_dir, &set.var_edit_temp_dir),
        ("Data", data_dir, &set.var_gen_ex_menu_dir),
        ("Data", data_dir, &set.var_section_aid_loc_dir),
        ("Data", data_dir, &set.data_welcome),
        ("Data", data_dir, &set.data_goodbye),
        ("Data", data_dir, &set.data_eula),
        ("Data", data_dir, &set.data_license),
        ("Data", data_dir, &set.data_copyright),
        ("Data", data_dir, &set.data_version),
        ("Data", data_dir, &set.data_login_error),
        ("Data", data_dir, &set.data_active_board),
        ("Data", data_dir, &set.data_article_help),
        ("Data", data_dir, &set.data_reader_help),
        ("Data", data_dir, &set.data_user_help),
        ("Data", data_dir, &set.data_mail_help),
        ("Data", data_dir, &set.data_editor_help),
    ];
    for (kind, dir, value) in joined {
        if value.len() >= FILE_PATH_LEN {
            let name = value.get(dir.len() + 1..).unwrap_or("");
            return Err(PathSetupError {
                path: value.clone(),
                message: format!("{kind} path too long: {dir}/{name}"),
            });
        }
    }
    Ok(())
}

/// The whole of C's `paths_init()` except the publish, so a tester can check the relocated
/// strings and the seeded tree without moving the global the whole binary reads.
fn prepare(
    config_dir: &str,
    data_dir: &str,
    log_dir: &str,
    install_root: &Path,
) -> Result<&'static PathSet, PathSetupError> {
    let set: &'static PathSet = Box::leak(Box::new(PathSet::build(config_dir, data_dir, log_dir)));
    refuse_long(set, config_dir, data_dir, log_dir)?;

    ensure_dir(&install_root.join(log_dir), log_dir)?;
    ensure_dir(&install_root.join(data_dir), data_dir)?;
    let screens_dir = rebased(data_dir, "data");
    ensure_dir(&install_root.join(&screens_dir), &screens_dir)?;

    let screens: [(&str, &str); 13] = [
        ("welcome.txt", &set.data_welcome),
        ("goodbye.txt", &set.data_goodbye),
        ("eula.txt", &set.data_eula),
        ("license.txt", &set.data_license),
        ("copyright.txt", &set.data_copyright),
        ("version.txt", &set.data_version),
        ("login_error.txt", &set.data_login_error),
        ("active_board.txt", &set.data_active_board),
        ("article_help.txt", &set.data_article_help),
        ("reader_help.txt", &set.data_reader_help),
        ("user_help.txt", &set.data_user_help),
        ("mail_help.txt", &set.data_mail_help),
        ("editor_help.txt", &set.data_editor_help),
    ];
    for (name, target) in screens {
        let from = format!("data/{name}");
        let from_path = install_root.join(&from);
        let to_path = install_root.join(target);
        if let Err(err) = seed_file(&from_path, &to_path) {
            io::stderr()
                .write_all(format!("seed({from} -> {target}) error: {err}\n").as_bytes())
                .ok();
        }

        // The widest-measure variant splits differently, so it is a separate shipped file
        let variant = format!("{target}{FILE_VARIANT_SUFFIX}");
        let variant_from = format!("{from}{FILE_VARIANT_SUFFIX}");
        if let Err(err) = seed_file(
            &install_root.join(&variant_from),
            &install_root.join(&variant),
        ) {
            io::stderr()
                .write_all(format!("seed({variant_from} -> {variant}) error: {err}\n").as_bytes())
                .ok();
        }
    }

    Ok(set)
}

/// `FILE_PATH_LEN` (`include/common.h:26`).
pub const FILE_PATH_LEN: usize = 4096;

/// `CHARSET_MAX_LEN` (`include/io.h:99`), the width of a charset name such as `UTF-8` or `GBK`.
pub const CHARSET_MAX_LEN: usize = 20;

/// The `SCREEN_ROWS_MIN`/`SCREEN_COLS_MIN` floor (`io.h:104-105`): the grid a session starts at
/// before the client reports another. The effective size afterwards lives in
/// [`crate::term::ScreenSize`]; these two remain the defaults and the width of the classic
/// article cache bucket.
pub const SCREEN_ROWS: usize = 24;
pub const SCREEN_COLS: usize = 80;
pub const LINE_BUFFER_LEN: usize = 1024;
pub const TAB_SIZE: usize = 4;

pub const MAX_CLIENT_LIMIT: usize = 10000;
pub const MAX_CLIENT_PER_IP_LIMIT: usize = 10000;

/// `MAX_SPLIT_FILE_LINES` from `include/str_process.h`.
pub const MAX_SPLIT_FILE_LINES: usize = 65536;

/// The `bbs_const_t` limits of `include/bbs.h` that size a buffer or a truncation.
pub const USERNAME_MAX_LEN: usize = 12;
pub const SECTION_NAME_MAX_LEN: usize = 20;
pub const SECTION_TITLE_MAX_LEN: usize = 40;
pub const SECTION_CLASS_NAME_MAX_LEN: usize = 20;
pub const SECTION_CLASS_TITLE_MAX_LEN: usize = 40;
pub const NICKNAME_MAX_LEN: usize = 40;
pub const USER_TZ_MAX_LEN: usize = 50;
pub const CURRENT_ACTION_MAX_LEN: usize = 20;
pub const SESSION_ID_LEN: usize = 32;
pub const IP_ADDR_LEN: usize = 50;
pub const MAX_USER_IDLE_TIME: u64 = 600;

/// `BBS_user_off_line` (`bbs.c:63`) — the idle window the online list is filtered by. It is
/// deliberately wider than `MAX_USER_IDLE_TIME`, which only expires a session's own lock.
pub const USER_OFF_LINE_SECS: i64 = 900;

/// `BBS_user_limit_per_page` (`include/user_list.h:18`).
pub const USER_LIMIT_PER_PAGE: i32 = 20;

/// `BBS_user_intro_max_len` / `BBS_user_intro_max_line` (`include/user_list.h:22-23`): the
/// size of the `user_info.intro` buffer and the line limit the editor enforces on it.
pub const USER_INTRO_MAX_LEN: usize = 4096;
pub const USER_INTRO_MAX_LINE: usize = 10;

/// `user_intro_buf[BBS_user_intro_avg_len * BBS_max_user_count]` (`include/user_list.h:21,57`):
/// the whole roster shares this one introduction buffer, and `user_list_prepare`
/// (`user_list.c:233-235`) refuses an intro that would overflow it — that user keeps none.
pub const USER_INTRO_BUF_LEN: usize = 256 * 100_000;

/// `char master_list[(BBS_username_max_len + 1) * 3 + 1]` (`section_list.h:75`): one run of
/// up to three masters, the NUL excluded.
pub const MASTER_LIST_BYTES: usize = (USERNAME_MAX_LEN + 1) * 3;

/// `section_list_constant_t` (`include/section_list.h:23`).
pub const ARTICLE_TITLE_MAX_LEN: usize = 160;
pub const ARTICLE_LIMIT_PER_SECTION: i32 = 50000;
pub const ARTICLE_LIMIT_PER_PAGE: i32 = 20;
pub const ONTOP_ARTICLE_LIMIT: usize = 10;

/// `BBS_article_limit_per_section / BBS_article_limit_per_page`, the capacity of the
/// `p_page_first_article` index.
pub const PAGE_INDEX_CAPACITY: usize =
    (ARTICLE_LIMIT_PER_SECTION / ARTICLE_LIMIT_PER_PAGE) as usize;

/// `BBS_max_section`, `BBS_max_user_count` and `BBS_max_user_online_count`: the sizes the C
/// pools are `mmap`ed with.
pub const MAX_SECTION: usize = 200;
pub const MAX_CLASS: usize = 30;
pub const MAX_USER_COUNT: usize = 100000;
pub const MAX_USER_ONLINE_COUNT: usize = 10000;

#[cfg(test)]
#[path = "../tests/test_paths.rs"]
mod tests;
