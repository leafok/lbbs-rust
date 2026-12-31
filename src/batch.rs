/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! What the three batch generators have in common, ported from `utils/lib/db_open.inc.php`
//! (`:4-33` `db_open`, `:35-43` the connect-and-die step) and from the lines the scripts repeat.
//!
//! The originals were `php utils/bin/gen_top.php &c.` runs from a shell or a cron table: at most
//! one `[data-dir]` argument naming where the generated files go, the board's database, and one
//! or more files under that directory written at the end. [`run`] gives a generator exactly that
//! sequence and [`Batch`] is what it hands over.
//!
//! # Deviations from PHP
//!
//! * The credentials come from `conf/bbsd.conf` — the daemon's own configuration — instead of
//!   from `utils/conf/db_conn.conf.php`. One file then holds the address of the database for the
//!   server and for its generators: `db_host`, `db_username`, `db_password`, `db_database` and
//!   `db_timezone` stand for `$DB_hostname`, `$DB_username`, `$DB_password`, `$DB_database` and
//!   `$DB_session_timezone`, and sqlx sends the charset and the session time zone on connect the
//!   way `db_open` did with `set_charset("utf8")` and `SET time_zone` (`:19-30`).
//! * `!isset($_SERVER["argc"])` kept the scripts from running under a web server. A CLI binary
//!   always has an argument count, so that guard is gone; what remains is the `[data-dir]` check
//!   of `gen_top.php:8-12` — more than one argument or an empty one prints the script's usage
//!   line and leaves with `-1`.
//! * The two `chdir()`s that find the server root happen before the runtime is built, for the
//!   reason `main.rs` gives: `chdir()` is process-wide and would race with a worker thread that
//!   had already started. A generator is therefore expected to sit in `<root>/bin/`, next to the
//!   daemon, exactly as `bbsd` does.
//! * `file_put_contents()` failure in PHP is a warning, and the script still exits `0`. Here a
//!   failed write is reported and changes the status, because on a cron run that warning would be
//!   the only sign that a menu file had gone stale.
//! * `new DateTimeImmutable(null)` — which is what a `NULL` `sub_dt`, `dt` or `ex_menu_tm`
//!   becomes — is deprecated in PHP 8.4: it yields the current time *and* prints a notice. The
//!   port keeps the time and drops the notice.
//! * A date reaches PHP as the text of its column and is reformatted with no time zone
//!   arithmetic at all, so `NaiveDateTime` — not `DateTime<Utc>` or the session offset — is the
//!   faithful decode here. `db.rs` avoids chrono for the server's own queries because those ask
//!   MySQL for `UNIX_TIMESTAMP()`; these generators only print the wall clock the row already
//!   says.
//! * Every template the generators write is a PHP heredoc, and a heredoc does not keep the
//!   newline that ends the line its closing marker sits on: `<<<MENU`, an item line, a blank
//!   line and `MENU;` contribute `item\n`, one newline rather than the two the blank line
//!   suggests. The blocks in [`crate::gen_top`], [`crate::gen_section_menu`] and
//!   [`crate::gen_ex_list`] are therefore the bytes PHP emitted, one line per item, with no blank
//!   line between a header and its first item.

use std::future::Future;
use std::path::{Path, PathBuf};

use chrono::{Local, NaiveDateTime};

#[cfg(unix)]
use std::os::unix::fs::DirBuilderExt;

use crate::config::{self, Config};
use crate::daemon;
use crate::db::Db;
use crate::paths::CONF_BBSD;
use crate::text;

/// `db_open.inc.php:14-15` plus `:41` — `echo ("Mysqli connection error: " . …)` and
/// `exit(-1)`, and the same `-1` every script used for `Invalid usage` and for an uncaught error.
pub const EXIT_FATAL: i8 = -1;
/// `exit(-2)`: `gen_top.php:67`'s query failure, `gen_ex_list.php:132`'s, and the menu file
/// `gen_section_menu.php:42` could not read.
pub const EXIT_QUERY: i8 = -2;
/// `exit(-3)`, the failures one step further out: `gen_section_menu.php:108`'s and `:253`'s
/// section lists, `gen_ex_list.php:149`'s `UPDATE`, and `gen_top.php:31`'s data-dir mkdir.
pub const EXIT_DEEP: i8 = -3;
/// `exit(-4)`, the failure the two later scripts answer a refused output directory with:
/// `gen_section_menu.php:32` and `gen_ex_list.php:109`.
pub const EXIT_MKDIR: i8 = -4;

/// The server root, the configuration and the database a generator runs against, and the
/// directory its generated files land in — the `[data-dir]` argument resolved against the root,
/// or the tree's `var/` without one (`gen_top.php:14-23`).
pub struct Batch {
    pub root: PathBuf,
    pub config: Config,
    pub db: Db,
    pub data_dir: PathBuf,
}

impl Batch {
    pub fn path(&self, relative: &str) -> PathBuf {
        self.root.join(relative)
    }
}

/// One script's `[data-dir]` behavior: the usage line a refusal prints, and the directory it
/// creates itself — `gen_ex_list.php` its `gen_ex/` before the database opens, the other two the
/// data directory after.
pub struct Spec {
    pub usage: &'static str,
    pub mkdir: Option<Mkdir>,
}

pub struct Mkdir {
    /// Below the data directory; `""` is the data directory itself.
    pub sub: &'static str,
    /// `true` where the PHP `mkdir` sits above the `require_once db_open.inc.php` line.
    pub before_db: bool,
    pub exit: i8,
}

pub const SPEC_GEN_TOP: Spec = Spec {
    usage: "Usage: php gen_top.php [data-dir]\n",
    mkdir: Some(Mkdir {
        sub: "",
        before_db: false,
        exit: EXIT_DEEP,
    }),
};

pub const SPEC_GEN_SECTION_MENU: Spec = Spec {
    usage: "Usage: php gen_section_menu.php [data-dir]\n",
    mkdir: Some(Mkdir {
        sub: "",
        before_db: false,
        exit: EXIT_MKDIR,
    }),
};

pub const SPEC_GEN_EX_LIST: Spec = Spec {
    usage: "Usage: php gen_ex_list.php [data-dir]\n",
    mkdir: Some(Mkdir {
        sub: "gen_ex",
        before_db: true,
        exit: EXIT_MKDIR,
    }),
};

/// `!is_dir($dir) && !mkdir($dir, 0750, true)`: an existing directory is never an error, and the
/// recursive create stands for PHP's third argument.
fn make_dir(data_dir: &Path, mkdir: &Mkdir) -> Result<(), Failure> {
    let path = if mkdir.sub.is_empty() {
        data_dir.to_path_buf()
    } else {
        data_dir.join(mkdir.sub)
    };
    if path.is_dir() {
        return Ok(());
    }
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    builder.mode(0o750);
    match builder.create(&path) {
        Ok(()) => Ok(()),
        Err(_) => Err(Failure::new(
            format!("mkdir({}) error\n", path.display()),
            mkdir.exit,
        )),
    }
}

/// Why a generator is leaving: the text PHP echoed to stdout and the status it exited with.
#[derive(Debug)]
pub struct Failure {
    pub message: String,
    pub code: i8,
}

impl Failure {
    pub fn new(message: impl Into<String>, code: i8) -> Self {
        Failure {
            message: message.into(),
            code,
        }
    }

    /// `echo("Query data error: " . mysqli_error($db_conn)); exit(-2)`: the PHP prefixed most of
    /// its query failures with the step that failed, colon and space included.
    pub fn query(action: &str, error: &sqlx::Error) -> Self {
        Failure::new(format!("{action}{error}"), EXIT_QUERY)
    }
}

/// The whole life of one generator: arguments and the `[data-dir]` they name, server root,
/// configuration, runtime, database, then `generate`. The status is the script's and so is the
/// stream its errors went to — a cron run reads the mail this produces, so nothing here is
/// diverted to stderr or to the log files.
///
/// The generator takes the [`Batch`] by value rather than by reference: a borrow would make its
/// future capture a lifetime that `FnOnce(&Batch) -> Fut` cannot name.
pub fn run<F, Fut>(spec: &Spec, generate: F) -> std::process::ExitCode
where
    F: FnOnce(Batch) -> Fut,
    Fut: Future<Output = Result<(), Failure>>,
{
    let argv: Vec<String> = std::env::args().collect();
    let program = argv.first().cloned().unwrap_or_default();
    let args: &[String] = &argv[1..];

    // `gen_top.php:8-12`: at most one `[data-dir]`, and never an empty one.
    if args.len() > 1 || (args.len() == 1 && args[0].is_empty()) {
        print!("{}", spec.usage);
        return leave(EXIT_FATAL);
    }

    let root = match daemon::enter_server_root(&program) {
        Ok(root) => root,
        Err(error) => {
            println!("{error}");
            return leave(EXIT_FATAL);
        }
    };

    // `gen_top.php:14-23`: a relative name resolves against the server root, the default is the
    // tree's own `var/`.
    let data_dir = match args.first() {
        Some(arg) if arg.starts_with('/') => PathBuf::from(arg),
        Some(arg) => root.join(arg),
        None => root.join("var"),
    };

    // `gen_ex_list.php:94-110`: that script creates its `gen_ex/` before `require_once
    // db_open.inc.php` even runs, so before the configuration and the connection too.
    if let Some(mkdir) = &spec.mkdir {
        if mkdir.before_db {
            if let Err(failure) = make_dir(&data_dir, mkdir) {
                print!("{}", failure.message);
                return leave(failure.code);
            }
        }
    }

    let config = match config::load(CONF_BBSD()) {
        Ok(config) => config,
        Err(error) => {
            println!("{error}");
            return leave(EXIT_QUERY);
        }
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            println!("{error}");
            return leave(EXIT_FATAL);
        }
    };

    runtime.block_on(async move {
        let db = match Db::connect(&config.db).await {
            Ok(db) => db,
            Err(error) => {
                print!("Mysqli connection error: {error}");
                return leave(EXIT_FATAL);
            }
        };

        // `gen_top.php:28-31` and `gen_section_menu.php:29-32`: the other two mkdir after the
        // database is open.
        if let Some(mkdir) = &spec.mkdir {
            if !mkdir.before_db {
                if let Err(failure) = make_dir(&data_dir, mkdir) {
                    print!("{}", failure.message);
                    return leave(failure.code);
                }
            }
        }

        let batch = Batch {
            root,
            config,
            db,
            data_dir,
        };
        match generate(batch).await {
            Ok(()) => leave(0),
            Err(failure) => {
                print!("{}", failure.message);
                leave(failure.code)
            }
        }
    })
}

/// PHP's negative exit statuses are the same bytes the shell sees: `-1` is `255`.
fn leave(code: i8) -> std::process::ExitCode {
    std::process::ExitCode::from(code as u8)
}

/// PHP's `str_length` (`utils/lib/str_process.inc.php:2-64`). Its mask is `0x70` rather than C's
/// `0xf0` and it charges two cells for any lead byte, which is what [`text::display_width`] does
/// in fixed mode: the two agree on every well-formed sequence, and differ only on a lead byte of
/// `0xF8` or above, which UTF-8 does not have.
pub fn str_length(s: &str) -> usize {
    text::display_width(s.as_bytes(), false, true)
}

/// `split_line($str, "", $width, 1, "")` (`str_process.inc.php:66-163`): the longest prefix of
/// the first display line that fits in `$width` cells. With a one-line limit the wrap test
/// (`:124-135`, `:143-154`) breaks out of the scan instead of starting a second line, and the
/// newline branch (`:93-98`) breaks before appending it, so the result is the plain truncation
/// with the newline left out. `\r` and `\7` are dropped on the way (`:88-91`).
pub fn first_line(s: &str, width: usize) -> String {
    let split = text::split_line(s.as_bytes(), width, false, true);
    let mut end = split.bytes;
    if split.eol {
        end -= 1; // the '\n' the C-side splitter counts as a cell of its own.
    }
    s[..end]
        .chars()
        .filter(|c| *c != '\r' && *c != '\u{7}')
        .collect()
}

/// PHP's coercion of a `NULL` column to `""`, which is what every caller here does with one:
/// `strlen(null)`, `"[$title]"` interpolation and `str_repeat` all see the empty string.
pub fn text(value: &Option<String>) -> &str {
    value.as_deref().unwrap_or_default()
}

/// `str_repeat(" ", $width - $used)`. PHP 8 raises `ValueError` when the repeat count goes
/// negative — a board title wider than the column it is padded into does exactly that — and the
/// script dies before writing anything, so a negative width is an error here too rather than a
/// silent clamp. The message is PHP's own; its uncaught-error banner, which adds the file, the
/// line and a stack trace, is not reproduced.
pub fn pad(width: i64, used: i64) -> Result<String, Failure> {
    let times = width - used;
    if times < 0 {
        return Err(Failure::new(
            "str_repeat(): Argument #2 ($times) must be greater than or equal to 0\n",
            EXIT_FATAL,
        ));
    }
    Ok(" ".repeat(times as usize))
}

/// `addslashes` (`gen_section_menu.php:128`): the item text is written into a `"`-quoted field of
/// the menu file, and these are the four bytes PHP backslash-escapes.
pub fn addslashes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\0' => out.push_str("\\0"),
            '\'' | '"' | '\\' => {
                out.push('\\');
                out.push(c);
            }
            other => out.push(other),
        }
    }
    out
}

/// `(new DateTimeImmutable($row[$column]))->format($format)`: a `NULL` column becomes the current
/// time, and the value of a non-null one is read back as the text the server sent. `$format` is
/// the two PHP patterns the generators use, `"M d H:i:s"` and `"Y.m.d"`, translated to strftime.
pub fn format_datetime(value: &Option<NaiveDateTime>, format: &str) -> String {
    let strftime = match format {
        "M d H:i:s" => "%b %d %H:%M:%S",
        "Y.m.d" => "%Y.%m.%d",
        other => other,
    };
    match value {
        Some(value) => value.format(strftime).to_string(),
        None => Local::now().naive_local().format(strftime).to_string(),
    }
}

/// `file_put_contents($path, $buffer)`: the write the generators end with. PHP warned and carried
/// on; here the failure is the reason for leaving.
pub fn write_file(path: &std::path::Path, buffer: &str) -> Result<(), Failure> {
    std::fs::write(path, buffer).map_err(|error| {
        Failure::new(
            format!(
                "file_put_contents({}): Failed to open stream: {}\n",
                path.display(),
                error
            ),
            EXIT_FATAL,
        )
    })
}

#[cfg(test)]
#[path = "../tests/test_batch.rs"]
mod tests;
