# lbbs-rust — a Rust rewrite of LBBS

> English is the default version of this document; a Simplified Chinese translation is in
> [README.zh-CN.md](README.zh-CN.md).

## What this is

LBBS (LeafOK BBS Daemon, C, GPL-3.0-or-later, <leaflet@leafok.com>) is a telnet/SSH bulletin
board server. Its data lives in MySQL and in text files shared with a companion web board, so the
Rust rewrite keeps the **same database schema, configuration format and data files** and can run
beside the web application unchanged. Reference C source: `../lbbs` (v1.15.0).

The port keeps C's behaviour and screens, with one Rust module per C file; each module's header
comment names the C file and line ranges it follows and lists any deliberate deviations.

Binaries built by the Cargo package `lbbs`:

| Binary | Role |
| --- | --- |
| `bbsd` | the BBS daemon: telnet, SSH, WebSocket |
| `innbbsd` | the standalone NNTP bridge (`utils/innbbsd/`) |
| `phpbbd` | the shared phpBB worker daemon for `backend phpbb` (`utils/phpbb/phpbbd.c`) |
| `gen_top`, `gen_ex_list` | batch generators replacing the PHP scripts under `utils/bin/` |
| `gen_section_menu_phpbb` | phpBB menu generator replacing `utils/bin/gen_section_menu_phpbb.php` |

## Status

The server is complete: startup and signals, login, menus, board and article lists, the reader,
the editor, post/reply/modify/delete, favourites, digest trees, rosters and profiles, private mail,
the attachment/article link page, the friend list, terminal registration (with temporary
passwords), the chicken game, the loader and article cache, the two batch generators and the
NNTP bridge. The v1.15.0 pluggable backend layer is complete too: the `leafok` MySQL backend plus the
`phpbb` backend (`lbbs-connector-phpbb`), its shared `phpbbd` worker daemon and the phpBB menu
generator — see [PHPBB.md](PHPBB.md) for setup, behaviour and limitations. Everything listed
works and is covered by tests. Remaining work is Phase 2 polish: GBK corner cases and a final
screen-by-screen comparison with C. Details of a round's changes live in the source comments and
commit history, not here.

## Requirements

| What | Notes |
| --- | --- |
| Rust | 1.88 or newer (`edition = "2024"`) |
| MySQL | 8.x holding the board's data |
| Locale | `en_US.UTF-8` must exist: the daemon refuses to start without it |
| Platform | developed and tested on Linux; macOS (arm64) and Windows (GNU toolchain, tests under wine) also build |

## Build, test, run

```bash
cargo build --release
cargo test                 # offline suite; database/file and E2E tests are #[ignore]
cargo fmt                  # the tree is rustfmt-clean
```

Run from a server root (`bbsd` looks two levels up from the executable):

```bash
mkdir -p bin && cp target/release/{bbsd,innbbsd,phpbbd,gen_top,gen_ex_list,gen_section_menu_phpbb} bin/
cp conf/bbsd.conf.default conf/bbsd.conf        # then fill in db_host/db_username/db_password/db_database
for k in rsa ed25519 ecdsa; do ssh-keygen -t $k -f conf/ssh_host_${k}_key -N '' -q; done
./bin/bbsd --foreground
```

The template uses the standard ports (23/22/2345); set `bbs_port` / `bbs_ssh_port` /
`bbs_ws_port` for unprivileged ones. `bbsd`, `innbbsd` and `phpbbd` take `--config-dir DIR`,
`--data-dir DIR` and `--log-dir DIR` (defaults `conf`, `var`, `log`); on startup the daemon
creates `<data-dir>/data` and seeds the shipped screens into it. Two instances can share one
install as long as their data directories differ (each gets its own pools, lock and runtime
screens); give the second instance its own config directory too, point the data generators at
its data directory with the optional `[data-dir]` argument, and install a per-instance systemd
unit with the three directory options appended to `ExecStart`.

With the default `leafok` backend, copy the menu configuration and generate the data files once
with `cp conf/menu.conf var/menu_merged.conf` followed by `./bin/gen_top` and `./bin/gen_ex_list`
after copying them beside `bbsd`; each generator takes an optional `[data-dir]` argument (default
`var/` under the server root). Category/board lists and the excerption announcement list are read
from the shared section pool at runtime and need no generated entries. With `backend phpbb`, run
`./bin/gen_section_menu_phpbb` instead, and optionally start `./bin/phpbbd` when `phpbb_daemon` is
set; see [PHPBB.md](PHPBB.md).

Database-backed tests are opt-in and touch the real database or files:

```bash
export LBBS_REF_CONF=$PWD/conf/bbsd.conf        # a copy with db_password added
cargo test -- --ignored
```

Point that config at a test or backup database; the writing tests modify rows.

The real-daemon E2E test (`tests/test_e2e_bbsd.rs`) starts `bbsd` from a temporary sandbox and
drives telnet, SSH and WebSocket clients plus a fake station site. It needs a MySQL/MariaDB
database whose name contains `test` (it creates and drops its tables):

```bash
LBBS_TEST_DB_HOST=127.0.0.1 LBBS_TEST_DB_USER=root LBBS_TEST_DB_PASSWORD=secret \
LBBS_TEST_DB_DATABASE=test_lbbs cargo test --test test_e2e_bbsd -- --ignored --nocapture
```

The fuzz smoke runner drives the five Rust fuzz targets (LML, WebSocket frames, the telnet filter
and GBK conversion, bad words, and text helpers) over the same seed corpus as C for the given
seconds per target (60 by default; corpora and crash artifacts stay under `$OUT`):

```bash
sh tests/fuzz/run.sh 30
```

The INN regression (`tests/test_innbbsd_inn.sh`) needs a running INN with `nntpsend` configured
for site `innbbsd`, a test database holding the `innd_*` tables plus a matching `innd_conf` /
`innd_access` row, and a built `target/debug/innbbsd` (override with `INNBBSD_BIN` and
`BBS_CONF` as needed):

```bash
BBS_CONF=/path/to/test/bbsd.conf bash tests/test_innbbsd_inn.sh
```

Install into a server root (creates directories, copies binaries, conf and data, renders the
systemd units and the logrotate drop-in; leaves live `conf/`, `log/` and `var/` alone):

```bash
sudo make install PREFIX=/usr/local/lbbs
sudo make uninstall PREFIX=/usr/local/lbbs
```

`PREFIX`, `DESTDIR`, `BBS_USER`, `BBS_GROUP`, `SYSTEMD_UNIT_DIR` and `LOGROTATE_DIR` match
`utils/install.sh`; an empty unit or logrotate directory skips that file. Three units are installed:
`lbbs.service` (`bbsd`), `lbbs-innbbsd.service` (`innbbsd`) and `lbbs-phpbbd.service` (`phpbbd`).

## Configuration and data

`conf/bbsd.conf` keys (case-insensitive, identical to C):

| Group | Keys |
| --- | --- |
| identity and listeners | `bbs_id`, `bbs_name`, `bbs_server`, `bbs_address`, `bbs_port`, `bbs_ssh_port`, `bbs_ws_port` (0 closes), `bbs_max_client`, `bbs_max_client_per_ip`, `bbs_start_dt`, `bbs_sys_id` |
| database | `db_host`, `db_username`, `db_password`, `db_database`, `db_timezone`, `db_use_tls` (default 0; TLS costs memory) |
| phpBB backend | `backend` (`leafok`/`mysql`/`phpbb`), `phpbb_worker`, `phpbb_root`, `phpbb_daemon`, `phpbb_worker_count` (1-64, default 4), `phpbb_batch_limit` (1-1000, default 1000); see [PHPBB.md](PHPBB.md) |
| NNTP bridge | `news_server`, `news_port`, `innd_port`, `innd_uid`, `innd_interval`, `innd_out_mode`, `innd_timeout`, `innd_peer_idle`, `innd_max_article` |

Layout of a server root:

- `conf/` — `bbsd.conf`, `bbsnet.conf`, `badwords.conf`, `deny_reg.conf`, `menu.conf`; each `.default` template
  ships, the live files belong to the machine.
- `data/` — the shipped screen texts (welcome, help, EULA and so on), seed material only;
  some texts have `.eaw` siblings.
- `var/` — generated state: menus, article cache under `articles/<cols>/<CID>`, reading
  positions, digest trees, chicken files, locks; `var/data/` holds the site's own copies of
  the screens, seeded from `data/` on first start, never overwritten again, and edited by
  the data editor. The EULA re-acceptance clock is `var/data/eula.txt`'s mtime.
- `log/` — `bbsd.log` and the error log.

Security notes: `db_password` is plaintext in `conf/bbsd.conf`, which must never be committed or
printed. Login failure rows in `user_err_login_log` also contain the attempted plaintext password
(C behaviour kept for data compatibility). Password hashing is MySQL `SHA2(plain, 256)` without
salt, unchanged so web accounts work. `db_use_tls 0` (the default) disables DB TLS; with
`db_use_tls 1`, put the MySQL CA in `conf/ca_cert.pem` to verify the server certificate.

## Reading the source

Layout follows C: `src/*.rs` mirrors `src/*.c`, `src/term/` and `src/innbbsd/` group transport and
bridge modules, `src/bin/` holds the binaries, and tests live one file per module under `tests/`.
When something looks different from C, read the module's header comment first.

## Copyright

Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com>

## License

GPL-3.0-or-later.
