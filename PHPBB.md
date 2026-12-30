# LBBS phpBB Backend (Rust port)

The Simplified Chinese version of this guide is in [PHPBB.zh_CN.md](PHPBB.zh_CN.md).

`lbbs-rust` can serve an existing phpBB 3.3.x board without migrating its data. The phpBB database remains the single source of truth; a separate `lbbs-connector-phpbb` extension and persistent CLI worker expose it to LBBS through `backend phpbb`. The common build and install steps are in [README.md](README.md); the phpBB-specific setup follows below. This document mirrors the C project's `PHPBB.md`, with the PHP scripts and `phpbbd` replaced by the Rust binaries `gen_section_menu_phpbb` and `phpbbd`.

## Installation and configuration

The connector extension and persistent CLI worker live in the separate `lbbs-connector-phpbb` repository (GPL-2.0-only); LBBS itself remains GPL-3.0-or-later and communicates with the worker over its JSON line protocol.

Requirements:

- a working phpBB 3.3.x installation;
- PHP CLI with the same extensions as phpBB (`mbstring` is **not** needed by the Rust menu generator, but the connector worker may need it);
- the Unix user running `bbsd` must be able to read the worker and phpBB files (including `config.php`) and connect to the phpBB database;
- `php` must be in the `PATH` of the `bbsd` / `phpbbd` process (override with `LBBS_PHP_CLI` if needed).

### Install the connector extension

Place the `lbbs-connector-phpbb` checkout or release at `/path/to/lbbs-connector-phpbb`, then enable its extension in phpBB:

```bash
mkdir -p /path/to/phpBB3/ext/lbbs
ln -s /path/to/lbbs-connector-phpbb/ext/lbbs/connector /path/to/phpBB3/ext/lbbs/connector
cd /path/to/phpBB3
php bin/phpbbcli.php extension:enable lbbs/connector
php bin/phpbbcli.php cache:purge
```

If symbolic links are not practical, copy `ext/lbbs/connector` to `/path/to/phpBB3/ext/lbbs/connector` instead. Enabling the extension creates the `phpbb_lbbs_change_log` table and registers hooks that record post and topic mutations for LBBS.

### Configure bbsd.conf

Copy `conf/bbsd.conf.default` to `conf/bbsd.conf` as described in [README.md](README.md), then set the phpBB keys. Use absolute paths without spaces:

```
backend phpbb
phpbb_worker /path/to/lbbs-connector-phpbb/bin/lbbs-worker.php
phpbb_root /path/to/phpBB3
# Optional shared worker daemon; leave empty to keep direct per-process workers
phpbb_daemon /path/to/lbbs/var/phpbbd.sock
phpbb_worker_count 4
phpbb_batch_limit 1000
section_list_load_interval 1
```

`phpbb_root` is passed to the worker as `LBBS_PHPBB_ROOT`. `phpbb_batch_limit` sets how many snapshot or change-log records the loader requests per worker call (`1`-`1000`, default `1000`). `section_list_load_interval` sets the loader polling interval in seconds (`1`-`3600`, default `1`).

When `phpbb_daemon` is non-empty, `bbsd` connects to that Unix socket instead of starting a worker per process. Run `bin/phpbbd` as the `bbs` user; it owns `phpbb_worker_count` persistent `lbbs-worker.php` processes (`1`-`64`, default `4`), serves one request per connection in FIFO order, and creates the socket with mode `0660`. The socket directory must exist and be writable by `bbs`: the daemon only creates its own data directory (`--data-dir`, default `var`) and does so before binding, so a relocated instance should pair `--data-dir DIR` with `phpbb_daemon DIR/phpbbd.sock`; a socket path outside the data directory is never created for you. An empty `phpbb_daemon` keeps the default direct per-process worker mode.

### Generate the menu configuration

The Rust menu generator is installed as `bin/gen_section_menu_phpbb` (or run from `target/release/`). Run it as the `bbs` user:

```bash
sudo -u bbs env \
  LBBS_PHPBB_ROOT=/path/to/phpBB3 \
  LBBS_PHPBB_WORKER=/path/to/lbbs-connector-phpbb/bin/lbbs-worker.php \
  /usr/local/lbbs/bin/gen_section_menu_phpbb
```

`LBBS_PHPBB_WORKER` defaults to `<lbbs-root>/../lbbs-connector-phpbb/bin/lbbs-worker.php`. It accepts an optional `[data-dir]` argument (default `var/` under the server root) and writes `menu_merged.conf`, `bbs_top.txt` and `bbs_top_menu.conf` there. It rebuilds the top menu and forum lists from phpBB categories and forums (`sname` is the phpBB forum name, truncated to 20 bytes, falling back to `f<forum_id>` when blank), keeps the backend-independent static menus, and marks phpBB-unavailable top-level entries with `@UNAVAILABLE`. Re-run it after adding, renaming or removing phpBB forums or changing their permissions.

TOP10 is unavailable in phpBB mode, but `bbsd` still loads `var/bbs_top_menu.conf` and `var/bbs_top.txt` at startup. The generator writes format-valid empty placeholder files for both.

### phpBB worker daemon (phpbbd)

`make install` (or `utils/install.sh`) installs `bin/phpbbd` and, on Linux, `lbbs-phpbbd.service`. Its preflight refuses to start unless `phpbb_daemon`, `phpbb_worker`, `phpbb_root` and `phpbb_root/config.php` are readable, and the worker pool size is in range. Start it alongside `bbsd`:

```bash
sudo systemctl enable --now lbbs-phpbbd.service
journalctl -u lbbs-phpbbd -f
```

The daemon writes `phpbbd.log` and `phpbbd_error.log` into its log directory (`--log-dir`, default `log`), which are covered by the existing logrotate drop-in. `SIGHUP` reopens its log files; configuration changes need a restart. All three daemons (`bbsd`, `innbbsd`, `phpbbd`) accept `--config-dir DIR`, `--data-dir DIR` and `--log-dir DIR` for multi-instance deployments. If `phpbb_daemon` is left empty, `bbsd` keeps using direct per-process workers and `phpbbd` is not needed.

After these phpBB-specific steps, create SSH keys and start `bbsd` as in [README.md](README.md).

## Behaviour and limitations

- Users sign in with their phpBB account over Telnet or SSH; `guest` is available. Terminal registration (`new`) and profile editing are disabled and direct users to the phpBB Web site. phpBB users with any ACP (`a_*`) permission, including founders, receive LBBS system administrator privileges and can enter the Admin menu; other users receive board-level permissions only.
- Section/article browsing, the initial snapshot and change-log based incremental updates (including first-post reroot, split/merge and topic moves), posting, replying, editing and deleting are supported through phpBB APIs with the phpBB user's permissions and the terminal client IP.
- Post attachment metadata is synchronized into LBBS article metadata and caches; attachment download URLs come from the active backend (`/bbs/dl_file.php?aid=…` for leafok, `<board_url>/download/file.php?id=…` for phpBB).
- Online status is written to phpBB's sessions table and user last-active time; registered/online user lists are loaded from phpBB and refreshed by the loader; read state uses `topics_track`/`forums_track`, topic favorites use `bookmarks`, and friends use `zebra`.
- Other LBBS-native features unavailable in phpBB mode return "该功能在当前后台模式下不可用": private mail, profile editing, excerption and Top 10. The generated menu marks the corresponding top-menu entries.
- phpBB post text/BBCode is converted for display in LBBS. Writes are sent to phpBB as entered; LBBS does not translate LML to BBCode.
- `phpbb_lbbs_change_log` rows are appended by the extension; its cron task `cron.task.lbbs.prune_change_log` prunes old rows (default retention 86400 s). Low-traffic boards should run `php bin/phpbbcli.php cron:run` periodically.
- After a bulk import or large data change in phpBB, run `ANALYZE TABLE <prefix>posts, <prefix>topics, <prefix>users, <prefix>forums;`.

## Tests

`cargo test` exercises the phpBB bridge against fake workers offline: `tests/test_phpbbd.rs` drives the `phpbbd` protocol (persistent worker reuse, split requests, FIFO dispatch, backpressure, stderr logging, crash/disconnect recovery and the `PhpbbClient` daemon transport), and `tests/test_gen_section_menu_phpbb.rs` checks the menu generator's parsing and output. Live phpBB end-to-end coverage uses `tests/test_e2e_phpbb` from the C reference tree (`../lbbs`), with `LBBS_PHPBB_ROOT`, `LBBS_PHPBB_WORKER`, `LBBS_PHPBB_TEST_USER` and `LBBS_PHPBB_TEST_PASS` set.
