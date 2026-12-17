# lbbs-rust — a Rust rewrite of LBBS

> English is the default version of this document and the one kept up to date.
> A Simplified Chinese translation is available in [README.zh-CN.md](README.zh-CN.md).

This document explains **what the project is for someone who has never run a BBS and is new to Rust**.
The sections build on each other, so reading top to bottom works.

---

## 1. What this is

### 1.1 The original software (LBBS)

| Item | Value |
| --- | --- |
| Name | LBBS (Leaflet BBS Daemon) |
| Version | 1.13.0 |
| Language | C (79,065 lines across `src/*.c`, `include/*.h` and `tests/*.c` — 35,511 of them the server and 43,554 its own test programs, plus the 5,018-line standalone `utils/innbbsd/` bridge) |
| License | GPL-3.0-or-later |
| Author | Leaflet &lt;leaflet@leafok.com&gt; |
| Reference copy, alongside this repo | `../lbbs` — the C checkout every `file.c:NNN` citation points into; when a round has to change it, the change is committed there |

LBBS is a **bulletin board server you connect to from a text terminal**. Users connect over telnet or SSH,
press menu keys, read boards, and write posts. There is no mouse and no images: everything is drawn with text
plus **terminal control sequences** (strings like `ESC[...H` that set colours and cursor position).

The other important fact: **LBBS does not own its data.** Post bodies and attachments live in files on disk,
and the index of users, boards and posts lives in a **MySQL database**. The site's **web bulletin board** reads
that same database. So LBBS is really a *terminal front-end to that web board*, and that gives us a
hard constraint: **we must not change the schema.**

The C original is still developed, so a code citation only means something if it names a revision. Every
`file.c:NNN` comment in the Rust sources points into a **committed** revision of `../lbbs`, never into its
working tree, which is the author's own and is often dirty; `git -C ../lbbs show HEAD:src/<file>` — or
`…:tests/test_<name>.c` for a C test program, `…:utils/game/chicken.c` for the game — prints exactly
the text the comment describes. Upstream's release tags are not all on `main`'s history, which is why
the reference is named by revision rather than by tag.

### 1.2 This project (lbbs-rust)

We are rewriting that C server in Rust.

- The structure of the code (which module does what) is deliberately mapped one-to-one onto the C original.
- We use **the same database** and read/write **the same configuration and data file formats**, so the web
  application keeps working unchanged. No data migration is needed.
- Details a user can see — output, key handling, UTF-8/GBK character sets — are kept as close to the original
  as we can get them.
- The **server body is in**: `main.rs` starts the daemon, the loader task and both listeners, and a
  connection runs the real C order of events — charset prompts, welcome, login, top menu. A guest can
  open a board, page through its articles and read one, and the write path (post, reply, modify, delete,
  plus the editor) is wired behind the same privilege gates C uses.
  [Section 6](#6-what-works-and-what-does-not) states what is still missing.

> **Common misconception**: "`cargo run` starts a bulletin board." — **It does now**, and a guest can
> reach the top menu, open a board and read a post.

---

## 2. Mini dictionary

Words that appear over and over in this document and in the source.

| Term | Meaning |
| --- | --- |
| BBS | Bulletin board system. People connect to it and read/write posts |
| telnet | The old way of attaching a terminal over plain TCP. LBBS speaks a little telnet protocol itself (echo and go-ahead negotiation) |
| SSH | Encrypted connection. LBBS implements the server side; users arrive with `ssh -p 2322` |
| session | One connection: from the first prompt to disconnect |
| section / board | A category of the board (e.g. "Poetry", "Computers"). Table `section_config`, grouped by `section_class`; its id is **SID** |
| article | One post on a board. Its id is **AID**, one row of the `bbs` index plus a body in `bbs_content` |
| user | A person who logs in. Their id is **UID**, split across tables `user_list` (credentials, flags) and `user_pubinfo` (profile) |
| privilege | The bits saying whether this person may read, post, moderate, administer. In C these live in the global `BBS_priv` |
| menu | The item table in `menu.conf`; it decides which key runs which function |
| LML | LBBS Markup Language — the board's own colour/coordinate markup, used when rendering posts |
| badwords | A list of banned terms that get masked to `*` in posts automatically |
| AID location (`section_aid_loc`) | The files that remember "which article was last read here" and similar state |
| GBK / UTF-8 | Chinese character encodings; the user picks one at connect time |
| the web board | The bulletin board software that shares this database and these files |

---

## 3. How the thing works (the C design)

Understanding the original makes every porting decision later fall into place.

```
                  ┌──────────────────────────────────────────────┐
 terminal ─ telnet►  bbsd (parent process)                       │
 terminal ─ ssh ──►  waits for connections → fork() a child     │
                  └───────────────┬──────────────────────────────┘
                                  │ one child = one session
                                  │  · keeps its state in process-global BBS_* variables
                                  │  · sends raw SQL to MySQL through libmysqlclient
                                  │  · reads boards/articles/users from shared memory
                                  ▼
                        MySQL (the same database the web board uses)
                        var/articles/<cols>/<CID>, data/*.txt, var/*.conf
```

Two things define that design:

1. **One connection = one forked process.** That is why the C code can use global variables without shame —
   and why every connection opens its own MySQL connection.
2. **Boards, articles and users stay resident in shared memory**, and refreshed *incrementally*: only rows that
   changed since the last pass are re-read. The pass is a **timer**, not a signal — the loader process loops on
   `BBS_section_list_load_interval` (`bbs.c:51`, one second), while `SIGUSR1` only reopens the log files (and the
   parent ignores it outright).

---

## 4. The four design decisions for the Rust version

Each one was chosen deliberately, and each has a reason.

### 4.1 One process, Tokio async tasks (no fork)

`fork()`, POSIX shared memory and System V semaphores fight Rust's safety model and only add raw `libc` calls.
Instead the whole server is one process running **Tokio** tasks.

- C's per-process globals → fields of a [`Session`](src/session.rs) struct.
- C's shared memory → [`Arc<RwLock<...>>`](src/state.rs) inside the process.

> New to async? An `async fn` is a function that has to wait for something. At each `.await` it hands the
> thread to another task, so a single thread can serve many connections. The trap is that code which does not
> await is not finished running — that is the biggest difference from synchronous code.

### 4.2 Same database, same file formats (coexist with the web app)

We read and write `conf/bbsd.conf`, `conf/menu.conf`, `var/menu_merged.conf`, `var/bbs_top_menu.conf`,
`data/*.txt` and `var/articles/<cols>/<CID>` exactly as the C server does. Authentication keeps the original
`SHA2(?, 256)` expression evaluated inside MySQL, so accounts created through the web site log in fine here.

### 4.3 Deliver in phases, starting with the core loop

| Phase | Contents | Status |
| --- | --- | --- |
| Phase 1a | daemon startup, both listeners, connection limits, logging, signals, charset prompts, login, menus | **done**, and smoke-tested against the real database |
| Phase 1b | board list, article list, reading (pager), post/reply, badwords wired to menu actions | **done**, including the write path and the editor |
| Phase 2 | the digest tree, statistics, the user-profile editor, GBK polish, SSH window size | **mostly done**: the digest tree and its generator, the article counter behind a profile, both profile texts and the client's window size are in. What is left is GBK corner cases (§6.3) |

Every phase ends with **a clean compile and a green test run**. We do not pile up broken code and hope.

### 4.4 SSH through russh, reusing the existing host keys

The private keys in `conf/ssh_host_*` are reused, and the `russh` crate's server implementation calls the same
session code the telnet path uses. The plan is to replace only the transport, not the behaviour, of what C
achieved with libssh.

---

## 5. How to read the source

The rule is **one Rust module ↔ one C file**. Every module begins with a doc comment that says which C file and
line ranges it ports, followed by a **`# Deviations from C`** list.

That layout is intentional: if you know the C, you can always find the Rust. And if something seems to behave
differently from C, read the deviations section first — the reason is written there.

### 5.1 Module map

| Rust file | Source lines | Original C | Responsibility | Status |
| --- | ---:| --- | --- | --- |
| [src/paths.rs](src/paths.rs) | 130 | `include/bbs.h` etc. | screen defaults, field lengths, path names | done |
| [src/daemon.rs](src/daemon.rs) | 513 | `src/main.c`, `src/init.c` (`init_daemon`) | command line, `--help`/`--version`, `fork` into background | done |
| [src/systemd.rs](src/systemd.rs) | 127 | the `HAVE_SYSTEMD_SD_DAEMON_H` blocks of `src/net_server.c` | `READY=1`, `RELOADING=1`, `STOPPING=1` written to `NOTIFY_SOCKET` without libsystemd | done |
| [src/config.rs](src/config.rs) | 450 | `src/init.c` | reads `conf/bbsd.conf` | done |
| [src/log.rs](src/log.rs) | 449 | `src/log.c` | the two append-mode log files, `log_restart()` | done |
| [src/text.rs](src/text.rs) | 518 | `src/str_process.c` | display width (wide chars = 2 columns, a closed control sequence = none), which bytes one display line holds, line wrapping, and the colour state a row written in parts has to restore | done |
| [src/term/mod.rs](src/term/mod.rs) | 1355 | `src/io.c` | byte pipes, GBK transcoding, `prints`/`iflush`, `igetch`, the client's window size, the telnet input filter with the terminal type it records, `io_telnet_negotiate`, and the argument a bare `ESC` hands the next key | done |
| [src/term/key.rs](src/term/key.rs) | 493 | `src/io.c` | turns ESC sequences into key codes, and drops a sequence whose payload never arrives | done |
| [src/screen.rs](src/screen.rs) | 930 | `src/screen.c` | clearing, `clrregion`'s one-sequence blanking, the echo handoff `set_input_echo`, line input `str_input`, pager `display_data`, the minimum-size page | done |
| [src/db.rs](src/db.rs) | 1455 | `src/database.c` etc. | MySQL queries through sqlx | done |
| [src/board.rs](src/board.rs) | 1171 | `src/section_list.c` | in-memory pools of sections, articles, users | done |
| [src/browse.rs](src/browse.rs) | 2362 | `src/section_list_display.c`, `src/section_list_loader.c`, `src/menu_proc.c` (the two digest items) | the article list, its keys, reading a post, the saved reading position, and a board's digest tree | done |
| [src/editor.rs](src/editor.rs) | 2808 | `src/editor.c` | the full-screen editor: rows, window, status row, key handling, the ESC colour assistant, the reload after a window change, the optional DECSTBM scroll region, and the three rate-limited cap reports | done |
| [src/post.rs](src/post.rs) | 1132 | `src/article_post.c`, `src/article_del.c`, `src/article_op.c` | post, reply, modify, delete, the 精华 toggle, the article's web link, and the transaction each write runs in | done |
| [src/viewlog.rs](src/viewlog.rs) | 210 | `src/article_view_log.c` | which posts this user has read | done |
| [src/favorlog.rs](src/favorlog.rs) | 271 | `src/article_favor.c` | which posts this user starred | done |
| [src/favorlist.rs](src/favorlist.rs) | 587 | `src/article_favor_display.c`, `src/article_favor.c` (the page query), `src/menu_proc.c` (the `FAVOR_TOPIC` item) | the 我收藏的主题 list: two name columns, the star removed in place, the board each row opens, and a page that follows a window change | done |
| [src/roster.rs](src/roster.rs) | 491 | `src/user_list.c`, `src/user_stat.c` | the online-user roster and the article counters | done |
| [src/userinfo.rs](src/userinfo.rs) | 486 | `src/user_info_display.c`, `src/user_list_display.c` (the search), `src/bbs.c` (the level and sign tables) | one user's profile page, and the name search that reaches it | done |
| [src/user_info_update.rs](src/user_info_update.rs) | 325 | `src/user_info_update.c`, `src/menu_proc.c` (the two profile items) | the 说明档 and 签名档 editors: one `user_pubinfo` column through the editor, masked, counted and written back | done |
| [src/userlist.rs](src/userlist.rs) | 528 | `src/user_list_display.c`, `src/menu_proc.c` (the two roster items) | the 线上使用者 and 已注册用户 pages: titles, columns, screen-sized paging, and the keys between them | done |
| [src/loader.rs](src/loader.rs) | 1260 | `src/section_list_loader.c` | the incremental refresh task, the article cache files it writes, each board's digest menu, and the relaunch a dead loader gets | done |
| [src/state.rs](src/state.rs) | 340 | the shared-memory segments | what the loader publishes and a session reads | done |
| [src/cache.rs](src/cache.rs) | 560 | `src/article_cache.c` | render and load `var/articles/<cols>/<CID>` at three widths, with its line index | done |
| [src/data_file_mgr.rs](src/data_file_mgr.rs) | 210 | `src/data_file_mgr.c`, `src/bbs_cmd.c` (the `DATAMGR` entry) | the `@DATAMGR` list: pick one of the eight site texts by number, edit it (`ESC P` previews inside the editor), and write the result to both the packaged file and its `.user` copy | done |
| [src/menu.rs](src/menu.rs) | 1498 | `src/menu.c` | `menu.conf` parsing and navigation | parsing/navigation done, feature bodies not |
| [src/lml.rs](src/lml.rs) | 610 | `src/lml.c` | LML markup rendering | done |
| [src/bwf.rs](src/bwf.rs) | 160 | `src/trie_dict.c` etc. | badword matching and masking | done |
| [src/ipmask.rs](src/ipmask.rs) | 57 | `src/ip_mask.c` | address masking (`202.38.64.x`) | done |
| [src/privilege.rs](src/privilege.rs) | 334 | `src/user_priv.c` | privilege words and levels | done |
| [src/session.rs](src/session.rs) | 525 | the `BBS_*` globals | one connection's state + online bookkeeping | done |
| [src/login.rs](src/login.rs) | 475 | `src/login.c` | login, authentication, user-agreement (EULA) | done |
| [src/bbsnet.rs](src/bbsnet.rs) | 1589 | `src/bbs_net.c`, `src/menu_proc.c` (the `@mod:` dispatcher) | the station table and its `N`/`Y`/`S` tunnel flag, the shuttle grid, the outbound connect, the two-way relay that also forwards the client's window size | done |
| [src/chicken.rs](src/chicken.rs) | 1083 | `utils/game/chicken.c` | 电子小鸡: one line of fourteen numbers and a name, the naming prompt, the nine things you do with a chicken, single-key input, the resize repaint, and the death that hatches the next egg | done |
| [src/money.rs](src/money.rs) | 188 | `utils/game/money.c` | 糖糖: the balance a session caches, the deposit that stops at the cap, and the withdrawal that is all or nothing | done |
| [src/bbs.rs](src/bbs.rs) | 683 | `src/bbs_main.c`, `src/bbs_cmd.c` | the session's own order of events, echo handoff included, `bbs_center` and its window-change redraw | menu loop done, and every action `conf/menu.conf` binds has a handler (the favourites filter is a menu filter, not an action) |
| [src/net.rs](src/net.rs) | 557 | `src/net_server.c` | accept, connection limits, the notify and kill waves over the listed sessions in the graceful drain | done |
| [src/ssh.rs](src/ssh.rs) | 582 | `src/net_server.c` (the libssh half) | host keys, password auth, the session channel, the pty window the client asks for and later resizes, and the terminal name its `pty-req` carries | done |
| [src/ws.rs](src/ws.rs) | 595 | `src/ws.c` | the WebSocket transport (RFC 6455, server side): the HTTP upgrade, masked client frames, ping/pong and close, a `resize:` control message, and one binary frame per write | done |
| [src/main.rs](src/main.rs) | 601 | `src/main.c`, `src/net_server.c` | startup order, signal handling, `SIGHUP` reload, shutdown | done |
| [src/batch.rs](src/batch.rs) | 264 | `utils/lib/db_open.inc.php` + the lines the three scripts repeat | one generator's life: arguments, server root, `conf/bbsd.conf`, database, the PHP's own stdout text and exit bytes | done |
| [src/section_list.rs](src/section_list.rs) | 149 | `utils/lib/section_list.inc.php` | the class/board hierarchy the generators walk, with the caller's per-board values | done |
| [src/gen_top.rs](src/gen_top.rs) | 158 | `utils/bin/gen_top.php` | `var/bbs_top.txt` and `var/bbs_top_menu.conf`: the ten hottest posts of the week | done |
| [src/gen_section_menu.rs](src/gen_section_menu.rs) | 480 | `utils/bin/gen_section_menu.php` | `var/menu_merged.conf`: `conf/menu.conf` plus the six generated menu blocks | done |
| [src/gen_ex_list.rs](src/gen_ex_list.rs) | 287 | `utils/bin/gen_ex_list.php` | one `var/gen_ex/<SID>` digest tree per board the daemon flagged | done |
| [src/bin/gen_top.rs](src/bin/gen_top.rs), [gen_section_menu.rs](src/bin/gen_section_menu.rs), [gen_ex_list.rs](src/bin/gen_ex_list.rs) | 30 | the `php utils/bin/*.php` cron lines | three binaries that call the three generators and return the script's exit byte | done |
| [src/innbbsd/mod.rs](src/innbbsd/mod.rs), [active.rs](src/innbbsd/active.rs), [nntp.rs](src/innbbsd/nntp.rs), [passive.rs](src/innbbsd/passive.rs), [store.rs](src/innbbsd/store.rs) | 2,727 | `utils/innbbsd/*.c` | the standalone NNTP bridge: wire primitives, IHAVE/TAKETHIS ingestion and the article_store write path, the passive listener, and the active POST/IHAVE/pull round | done |
| [src/bin/innbbsd.rs](src/bin/innbbsd.rs) | 286 | `utils/innbbsd/innbbsd_main.c` | the `innbbsd` command line, config and logs, the preflight check, and shutdown on signals | done |

33,129 lines of server code in `src/`, plus 21,739 lines of tests in `tests/test_<module>.rs` — one file per
module that has tests, the way C keeps its test programs in `tests/test_<name>.c`; 54,868 in total. Each test
file is pulled back into the module it tests by `#[cfg(test)] #[path = "../tests/test_<module>.rs"] mod tests;`,
so it still sees that module's private items. There are 774 tests: 768 in the library and 6 in the binary. 760
of them need nothing but the checked-out tree; the other 14 are ignored because they read the real database and
files.

> Counts drift as work continues. Trust `cargo test --lib` output over this table.

---

## 6. What works, and what does not

Being honest about status is part of the method: everything listed as working is covered by a test, and nothing
that does not run is described as if it did.

### 6.1 ✅ Done (and tested)

1. **Configuration parsing** — `conf/bbsd.conf` tokenised exactly like C (space, tab, CR, LF as separators;
   keys case-insensitive).
2. **Display-width arithmetic** — wide CJK characters count as two columns and a control sequence that a final
   byte closes (`ESC[…m`, `ESC[2J`, `ESC[?25l`) counts as zero, using the same rules as C's `str_process.c`. An
   `ESC [` that never closes is text: only its scanned prefix is invisible, and the rest of the line still costs
   its columns.
3. **Key decoding** — `ESC [ A` arrives as "up arrow" and `ESC [ H`/`ESC [ F` as Home and End. A sequence split
   across packets is kept for up to a second and completed by the reads behind it, so neither it nor the key
   typed behind it is lost; a byte no sequence can contain ends it there and reading resumes behind it; a
   buffer holding nothing but `ESC` is answered as `ESC` at once. A discard that is still running when a read
   ends carries into the next one (`io.c:1926-1936`), so a report whose payload arrives late keeps being dropped
   instead of replayed as keys. An `ESC x` pair that names no known key is delivered as `ESC`, with `x` in
   `KEY_ESC_arg` (`io.c:76-79`, `io.h:155-157`) — `KEY_ESC` for `ESC ESC`, `0` for a plain `ESC`. A CRLF pair
   cut between two converted reads is still one line break (`io.c:1320-1347`), and an unterminated control
   sequence at the end of the text renders as nothing and belongs to no line (`str_process.c:195-224`).
4. **Character sets** — UTF-8 and GBK both work; a GBK character split across packets is rejoined correctly,
   and so is a `0xff` control escape. `io_buf_conv` (`io.c:2010-2088`) keeps such an escape and the byte behind
   it away from the converter, which matters because that is exactly what a telnet client's `IAC` answer to
   the session's negotiation is: transcoded as text it reached the login line as junk and swallowed the keys
   typed after it, which is why output looked wrong after `(G)GBK`. Telnet sub-negotiation is protocol, not text:
   `io_telnet_negotiate` (`io.c:584-621`) writes the option bytes straight to a telnet socket and nothing at all
   on an SSH channel, and the TERMINAL-TYPE `IS` answer is kept as the client's own name (`io_client_term_set`,
   `io.c:304-328`).
5. **Line input (`str_input`)** and **pager (`display_data`)** — hidden password entry (a `NOECHO` prompt
   prints C's `*`/`**` mask), `q` to quit, and the rest of C's key behaviour. A window change hands the
   caller the line that was on top and returns `KEY_RESIZE`, so the reader reopens at that line in the new
   width's cache file (`screen.c:909-925`).
6. **MySQL queries** — credential checks, board and article indexes, online list, experience accrual.
7. **In-memory pools** of sections/articles/users (the replacement for shared memory) **plus the incremental
   update logic**.
8. **`menu.conf` parsing**, cursor navigation, and privilege-based filtering of items. A background whose
   glyphs are ambiguous-width can carry an `_eaw` sibling (`c5fcb61`), padded so a variable-width client
   measures it like the base; each width mode draws the block that fits it, and a config without the sibling
   keeps its one background.
9. **LML rendering** and **badword masking**. A tag output wider than a whole line on its own (a long URL)
   is emitted anyway instead of being dropped, a tag with a `%s` output and no parameter renders nothing
   rather than wrapping an empty value, and a closing tag spends the parameter it prints (`d0a35b2`).
   `[nolml]` turns LML tag parsing off for the rest of the string but keeps ANSI colour escapes — the old
   deprecated empty tag is gone — while `[plain]` makes everything literal, ANSI included (`1b3db23`).
10. **The privilege model** (`user_priv.c`) and **IP masking** (`ip_mask.c`).
11. **Login**: three attempts, `guest` and `new` special cases, re-acceptance of the user agreement, the
    brute-force throttles (per /24 and per account) and the rule that staff accounts must arrive over SSH. The
    offline tests in [`login`](src/login.rs) pin the username and password shapes, the account deadline, the two
    prompts and the three-silent-tries exit. The throttles and `staff_must_use_ssh` need an existing
    `user_err_login_log` row to count, so nothing offline can drive them; their two queries run in the
    read-only live test of §7.2.
12. **The server body**: `conf/bbsd.conf` → shared state → the loader task → both listeners, with C's command
    line, `--foreground`/`--display-log`, the `fork()` before the runtime exists, the two log files and
    `log_restart()`, `SIGHUP` reload, and the `SIGTERM` drain with its two clocks — 15 s of grace, then 5 s more
    before the parent stops waiting (`net_server.c:76-77`). The
    [`net`](src/net.rs) tests pin the two accept gates, the drain's walk over the listed sessions and the three
    numbers its notify stage reports; the
    two clocks and the reload are checked by hand
    against a running daemon (§6.2). The periodic task is the very loader that finished the startup pass, which
    is what the fork gave the C child, and [`loader::supervise`](src/loader.rs) relaunches it the way the parent's
    reap loop does — from the startup cursor, not from the head of the log. `last_article_op_log_mid` is the cursor
    a pass needs to reach
    `bbs_article_op` at all, so a loop started from a fresh one keeps appending new articles while every change
    to an old one goes unseen. The startup pass names the watermark it seeded, and a read that fails says what
    that costs instead of ending the boot — C logs the replay it owes and carries on with the cursor at 0
    (`main.c:455-465`). An op the arena has not reached yet ends its pass where it stands, and the loader
    counts how many passes in a row the *same* row held the queue back: at sixty it says so, naming the op and the
    last article it has (`section_list_loader.c:512-524`). The wait at the bottom of the loop is that loop's
    floor (`:937-943`): a pass that came away asking for a config reload still replays the op log it reached,
    because retrying without the wait only spins on the board that cannot be resolved.
13. **Connection limits**: total `bbs_max_client` and per-IP `bbs_max_client_per_ip`, counted the way the C
    parent counted its children, with the log lines it logged.
14. **SSH** through russh on the same host keys: password-only auth, the same three tries, one session channel,
    the pty size the client asks for and every later `window-change` fed to the session, and the session
    running the same `bbs_main` as telnet. This is the one front end with no offline test of its own — the §6.2
    session that arrives over russh is the check — and the one deliberate difference from C, the missing
    60-second auth clock, is recorded at the head of [`ssh`](src/ssh.rs). A third listener speaks
   **WebSocket** (`bbs_ws_port`, off until configured): [`ws`](src/ws.rs) performs the RFC 6455 upgrade
   (the SHA-1 accept key, `X-Real-IP`/`X-Forwarded-For` honored only from the loopback proxy), turns
   masked client frames back into keystrokes, answers ping/close, and takes a `resize:<cols>x<rows>` text
   message as the window size. The transport is UTF-8 and variable-width, so the charset prompt is skipped,
   and the station shuttle runs over it too (`396545e`).
15. **The session's opening**, in C's order: [`screen::set_input_echo`](src/screen.rs)
    sending `IAC WILL ECHO, IAC WILL SGA` so the client stops echoing what it types (and `IAC WONT ECHO` to
    hand the echo back), then the two 5-second
    prompts, `bbs_info`, `data/welcome.txt` — or its `.eaw` sibling for a variable-width client
    (`c94eedb`) — the counts line, `var/bbs_top.txt` and the top menu with its
    ten-second board panel.
16. **The article list of a board** — pages, the pinned rows the last page repeats, the cursor and every key
    that moves it, the thread colours, the `[提示]`/`@`/`N`/`x` markers, the two date shapes, and the
    scans by author, title and unread posts. A page is `screen_list_rows()` rows — the client's window minus
    four header and footer rows — and a window change redraws the frame and re-numbers the page under the
    cursor's article (`section_list_display.c:877-910`, `783-808`), as C does. Returning from a post, the
    editor or a search re-reads the page only when the window's row count changed, so a width-only change keeps
    the rows already on screen (`:102-122`). Reading a post goes through
    `var/articles/<cols>/<CID>` and the same pager, and leaving the board writes `var/section_aid_loc/<UID>`
    where C wrote it.
17. **Which posts are read and which are starred**, per user, in the same tables the web site reads, flushed
    at the same point of the session as C flushed them.
18. **The write path**, driven from the article list's keys: `article_post`, `article_reply`, `article_modify`
   and `article_del`, each behind the same privilege gate as C, with the title/class prompts, the post header,
   the `article`/`thread`/`section` index updates, the experience change and the `article_log` row in one
   transaction — the shape of C's `*_tx` helpers. A guest pressing `^P` gets `您没有权限在本版块发表文章`
   before any SQL runs. The `m` key is `article_excerption_set` (`article_op.c:115-338`), the 精华 toggle: the
   locked row's five columns, the flag, the generated-digest columns and the `ex_file` row on the way out, the
   attachments' owner, the author's experience — 50 for an original topic, 20 for a reprint, 10 for a reply, all
   of it at the same rate backwards — and the `'E'`/`'O'` audit row, then the pool's copy of the flag before the
   commit that C's failed commit gives back. It draws nothing: the row's marker is the whole response, and for a
   user who fails `S_POST | S_MAN_S` the response is the list as it was, without a word or a bell.
   `Ctrl-Q` is the same file's other function, `display_article_meta` (`article_op.c:103-113`): the cleared screen,
   the `Web版 文章链接:` label on row 3, the site's own `https://<BBS_server>/bbs/view_article.php?id=<AID>#<AID>`
   on row 4, then the wait for a key. C's `log_error` on its return cannot fire — the function only ever
   answers `0` — so the port has nothing to report either.
19. **The full-screen editor** (`editor.c`): insert and overwrite, the row and window arithmetic, `Ctrl-K` and
   `Ctrl-Y` deletes, backspace joining rows, wide characters deleted whole, `Ctrl-W`/`Ctrl-X` leaving without
   repainting, the status row, and the `MAX_EDITOR_DATA_LINES` limit. The status row puts the mode word and its
   hint on the left and the caret with the line counter on the right, joined by as much blank as the grid has
   (`editor.c:1108-1122`), and after the first draw it writes only the columns that changed, behind the colours
   the skipped prefix had established (`str_process.c:442`, `519`); any key that clears down to the row, or
   scrolls the screen past it, drops that memory so the next draw is a whole row again (`editor.c:1066-1069`).
   The rows of a document live in one flat table — C's `p_display_lines[]` with the data line each came from
   alongside it — so a keystroke indexes the row it is on instead of counting every row before it, and only an
   edit that adds or removes a data line walks the rows behind it, which is the `memmove` C does there
   (`editor.c:704`). A document that has filled the display array refuses every further keystroke and says so
   once a second rather than once per key (`editor.c:566-574`, `2852-2862`), and each wall names the row and
   the bytes it loses (`:665-677`, `:761-777`). The two guards that decide whether a
   keystroke splits a row or a merge joins one also ask whether the row they are looking at ends on a line feed,
   and `Ctrl-K` leaves that line feed where it used to take it. A `Ctrl-Y` that empties a full display row keeps
   that row as an empty one, so the cursor stays below it and the next character lands there instead of back at the
   head of the first line — but only for a cursor below the head row, since C's re-split starts on the cursor's own
   row (`editor.c:888-890`) and drops the rows past it (`:906-931`): backspace on the empty row a trailing line feed
   leaves joins it upward and takes that row with it, so `Ctrl-B`/`↓` cannot reach a line the document no longer
   has. The loader makes the same cut itself: a text line that no longer fits its 1,024-byte block
   is broken at the boundary and keeps a line feed there. An Enter typed on a row that has filled its last cell
   leaves its own line feed inside that row rather than opening one for it, so the cursor comes to rest at the head
   of the row the break opened. A window change re-splits the text at the new width and puts the cursor back on
   the byte of text it stood on (`editor.c:1720-1755`), and pulls a cursor whose row fell below the shorter grid
   back onto its last row (`:1683-1694`), plus scrolls the window up so the rows the text never reaches stay off
   screen instead of painting blank beneath it (`:1683-1687`, and the same clamp on the refresh that follows the
   help page at `:2469-2475`). `ESC F`, `ESC B` and `ESC R` are the colour assistant: the status row
   asks for a digit (`:950-966`), the answer inserts `ESC [ 3n` or `ESC [ 4n` (`:1242-1255`), `ESC R` queues the
   default-colour sequence at once (`:1183-1185`), and a digit outside `0..7` refuses with `选项错误` until the
   next key dismisses it (`:1246-1249`, `:1302-1312`).
   `ESC ESC` inserts a literal `ESC` byte, whether the input layer hands the pair over whole or split — the split case is what `KEY_ESC_arg` (`io.c:76-79`) carries. With
   `bbs_editor_scroll_region` on, the text area gets a DECSTBM region ending on the last text row
   (`editor.c:1436-1444`, set again after a resize at `:1698-1701` and given back on every exit at `:2486-2492`),
   a bulk pass's tail is cleared with one Delete Line (`clrregion`, `screen.c:88-102`), and the line feed a row
   paint would leave on the region's bottom is stripped (`editor.c:1845-2456`), so no repaint scrolls the status
   row away. Off by default; without it the output is C's byte for byte. `ESC h`/`ESC t` mark a block by byte
   offset (`ESC k` clears it), the marked rows are drawn in reverse video, `ESC c` copies the range into a
   clipboard that outlives one editor call and `ESC v` types it back through the input queue — so a paste takes
   the same path as a terminal paste, and one that would cross the display-line cap is refused whole with
   `空间不足` on the status row. A session that ends without a key (the socket dies or the idle clock runs out)
   leaves its own draft in `var/edit_temp/<user>`, and the next empty editor offers it: `(L)` loads it, `(D)`
   discards it, `(N)` or `CR` keeps it for next time. The exit hint now names `Ctrl-X`. `ESC P` previews the buffer the way the
   article reader will show it: the LML tags render into ANSI, the rows are split by the article cache's own
   function and width, and the pager opens on the line at the top of the editor's window (`editor.c:2466-2667`);
   a resize re-renders at the new width and keeps the top line in view the way the article list does. The help
   pager is an ordinary window too, so the region is reset while it runs and re-applied behind it.
20. **Writing the article cache.** [`cache::generate_all`](src/cache.rs)
   is C's `article_cache_generate_all` down to the byte, once per bucket of `ARTICLE_CACHE_WIDTHS`
   (`article_cache.c:46`) — 80, 120 and 160 columns — and the loader calls it for every post a
   pass appends and every `'M'` a replay applies (`section_list_loader.c:356`, `621`), so
   `var/articles/<cols>/<CID>` appears on its own — within a second of the post landing, the same as C. A
   bucket that already exists is left as it is instead of rewritten (`article_cache.c:169-175`), since the text
   of a content id never changes. The reference's own cache suite, [`tests/test_article_cache.c`](../lbbs/tests/test_article_cache.c), is replayed
   here test for test, writing the same documents and reading the files back through a terminal model of their
   own.
21. **The two roster pages and the profile behind them** — `user_list_display(1)` and `user_list_display(0)`
    ([`userlist::user_list_display`](src/userlist.rs)), reached from the
    top menu's `线上使用者`/`已注册用户` items and from nothing else. Both are one screen with the other flag: the
    title line, the column headers, `screen_list_rows()` rows a page — 20 on a 24-row terminal — and the keys
    `k`/`j`/`p`/`n`/`↑`/`↓`/`Home`/`End`/`PgUp`/`PgDn`
    over them — including C's habit of letting one key do both jobs at once, so `Home` on the last row of a page
    sets page one *and* moves the cursor, and `Enter` on a row opens that user's profile
    ([`userinfo::user_info_display`](src/userinfo.rs)) before the page
    repaints. `s` runs the name search inside the list, `h` shows the reader help, `N` rotates to the tail and `P`
    to the head, and a window change re-numbers the page under the cursor's user (`user_list_display.c:393-401`).
    The three duration columns are `gmtime` of a raw second count read as a date, which is why an hour
    of idleness prints `0"` and a login a year old prints `1年0天`.
22. **The sysop's 关闭系统 item** — `shutdown_bbs` (`menu_proc.c:177-195`), question and all. Its answer is one
   character wide and starts out holding the default `N`, so `get_data` refuses what is typed over it with a bell
   and a `Y` only gets in once the `N` is erased; Enter, `Esc` and an idle timeout each leave the system running,
   and the handler returns `REDRAW` either way, so the menu repaints over the question.
23. **The site shuttle** — `bbs_net` ([`bbsnet::bbs_net`](src/bbsnet.rs))
   behind the 特别服务区 menu's `【 网络连线 】` item, reached the way C reaches it: `@RunMBEM` whose parameter
   `N@mod:lib/libbbs.so#bbs_net` carries the entry name after the `#`, and whose `REDRAW` repaints the menu
   whatever the shuttle answered. The station table comes out of `conf/bbsnet.conf` with C's field limits (40, 40,
   253, 5 and 20 bytes), its `#` comments and its `strtol`-then-`1..65535` port test, so a broken line is skipped
   rather than half-read. Its fifth column is the tunnel: `N` is reached over Telnet, `Y` over SSH from either
   kind of login, and `S` over SSH only when the visitor itself arrived over SSH — and only an uppercase `S` says
   so, so a stray `s` in an older file still means Telnet, which is what the warning line is for (`bbs_net.c:84-92`,
   `:214-237`). The grid is four stations to a row — `'A'…'Z'` then `'a'…'z'`, at row `2+id/4` and column
   `5+id%4*20` — above the detail block of the selected station, and `↑`/`↓` walk a whole row while `←`/`→` step
   one station. Enter runs `bbsnet_connect`: the ten-second budget beside the inverted progress bar, the
   resolve-bind-non-blocking-connect sequence whose refused answer C only reports once the budget has gone (kept),
   `IPTOS_LOWDELAY`, then the two-way relay that converts to and from the station's own charset and, when a
   write stops, reports how much was still queued (`bbs_net.c:1466`, `1454`, `1578`, `1601`) because that is what
   separates a station that hung up from one that merely stopped draining — and for a station
   marked `S`, only for a session that arrived over SSH, the libssh leg rebuilt on russh with its four
   known-host answers and its five messages. The visitor's own window follows the station over whichever tunnel it
   uses: NAWS subnegotiation to a Telnet station (`:1180-1189`), a channel window-change to an SSH one
   (`:1199-1213`), each once a burst of changes has been still for `RESIZE_DEBOUNCE_MS` (`:63`). A key typed while
   the bar is running is spent on the connect, as in C;
   `Ctrl+C` and `Esc` cancel it, and every answer redraws the frame.
24. **The 我收藏的主题 list** — `article_favor_display` (`article_favor_display.c:309-470`) behind the top menu's
   `@FAVOR_TOPIC` item (`menu_proc.c:408-416`), whose parameter C ignores. Each row is `"  %7d %c %s%*s %s %s"` of
   the article number, the read flag, whichever of the two columns `n` has chosen (the poster in 12 cells, the board
   name in 20), the date and the title cut to the 59 cells that are left — with `● ` for a thread head and `[转载]`
   for a transship, but without the board list's collapsing of repeated `Re: ` prefixes. The star list is read
   through `query_favor_articles` (`article_favor.c:454-543`), whose flush-and-merge runs first, so `-` removes a row
   for good before the page is drawn again. Its pages are `screen_list_rows()` rows tall like the board list's
   (`:317`), and a window change redraws the frame and re-derives page and cursor from the row's place in the whole
   list (`:347-356`). C's three loose ends are kept: `KEY_NULL` is logged and then behaves like
   `Esc`; `UNSET_FAVOR` has no `break` and falls into the refresh `CHANGE_PAGE` does; and after `LOCATE_ARTICLE` only
   the list rows and the bottom row are redrawn, never the header, so the board the reader came back from leaves its own
   title on the screen. A removal that makes the retained `page_id` unreachable — the last row of the last page —
   ends the list instead of clamping to the new tail, as C's out-of-range check does. A star whose post has
   left the pool is no longer that kind of ending: `article_favor.c:504-511` takes the star back, `:513-526`
   skips a row whose board cannot answer, and `:528-541` reports the count on the common stream before the
   trimmed list is saved and folded, so the page goes on with what is still there.
25. **The three batch generators** — `utils/bin/gen_top.php`, `gen_section_menu.php` and `gen_ex_list.php`, now
   [`gen_top::run`](src/gen_top.rs),
   [`gen_section_menu::run`](src/gen_section_menu.rs) and
   [`gen_ex_list::run`](src/gen_ex_list.rs) behind three binaries in
   `bin/`, on top of the shared [`batch`](src/batch.rs) and
   [`section_list`](src/section_list.rs). They read the database the
   daemon already uses, through the same `conf/bbsd.conf`, and write the same files: the ten-post text and menu,
   the six generated menu blocks appended to the hand-written `conf/menu.conf`, and one digest tree per board whose
   `ex_menu_update` flag the daemon set. Where the PHP and a plain Rust reading of it disagreed, the PHP won: a
   heredoc loses the newline its last body line ends on, so a block is one line per item with no blank line inside
   it; `str_repeat` of a negative count is a fatal error that leaves the boards after it unwritten; an escaped title
   keeps the padding it was measured with before the backslash went in; a `NULL` date prints the current time; and
   `intval(log10($n))` counts the digits of a float, with `0` measured as if it were `1`.
26. **A board's digest tree** — `section_list_ex_dir_display` (`section_list_display.c:1641-1732`), entered from the
   article list's `x` key (`VIEW_EX_DIR`, `section_list_display.c:1614-1624`) and from the top menu's
   `@LIST_EX_SECTION` (`menu_proc.c:284-301`), its posts read by `view_ex_article` (`menu_proc.c:219-282`). The tree
   is the `var/gen_ex/<SID>` file of item 25, parsed once per board by the loader — C's `update_gen_ex` half of
   `load_section_config_from_db` (`section_list_loader.c:175-192`) — and shared behind an `Arc` in place of the
   shared memory C re-attached for every reader. C's three ways out of a visit stay three: a board whose
   `ex_menu_tm` is still 0 prints 该版块精华区未开放 and waits for a key; a menu the loader could not read is the
   `get_menu_shm_readonly` failure, and its timestamp is left behind so the next pass retries it; a
   `VIEW_EX_ARTICLE` whose post is gone leaves the tree on screen exactly as the reader left it. The digest pager
   writes only the status bar of `display_ex_article_key_handler` (`menu_proc.c:204-217`) — no thread switch, no
   reply — and `Esc`/`←` is the only way out of it.
26a. **The post and reply headers** sit on the bottom of the client's grid (`screen_rows - 3` down to
   `screen_rows`) instead of fixed rows 21–24, and the title prompt follows the last one (`659428c`).

27. **The 数据文件 page** — `data_file_mgr` ([`data_file_mgr::data_file_mgr`](src/data_file_mgr.rs)), the
   `@DATAMGR` item of the top menu (`bbs_cmd.c:28`) and the one menu action that rewrites files under the site
   root. The eight rows are numbered on the screen and the answer is read two cells wide into a three-byte buffer,
   so what `atoi` makes of it is the whole selection: nothing typed, `0`, and a number past the list leave the same
   way they came. The file opens as `<path>.user` where the site has one and as the packaged path where it does
   not, and it opens in the same [`editor::editor_display`](src/editor.rs) the write path uses; the question
   below it is `(S)保存, (C)取消 or (E)再编辑? [E]: `, with `CR` and `E` both going back into the editor and a
   save writing both copies. The standalone preview step is gone, because the editor's own `ESC P` shows the
   same thing. An edit that ends because the daemon is going down writes nothing. A save goes to both paths — the `.user` copy first, since it is the copy a reinstall leaves alone — and
   the page then says a reload is what makes the change count, which is the truth:
   [`load_data_files`](src/state.rs) is what reads these files again.
28. **The two profile texts** — `user_intro_edit` and `user_sign_edit`
   ([`user_info_update::user_intro_edit`](src/user_info_update.rs)), the `@EDIT_INTRO`/`@EDIT_SIGN` pair of the top
   menu's toolbox (`conf/menu.conf:154-155`, `menu_proc.c:438-456`) and the only two items there that write a row.
   Each reads one `user_pubinfo` column — `introduction`, or the `sign_1`…`sign_3` whose number the signature
   screen asks for one cell at a time — hands it to the same editor as item 27, and asks
   `(S)保存, (C)取消 or (E)再编辑? [S]: ` until one answer settles it: `(C)` and a key that timed out leave with no
   SQL at all, `(E)` goes back through the editor, anything else redraws the question, and `CR`/`(S)` masks the
   text through the badword filter, renders it, counts its lines and writes it. Two of these screens' limits are
   not what their numbers say: the mask is one `*` per byte rather than per character, and the line count includes
   the empty display line a closing newline leaves behind, so nine lines are the longest save that passes the test
   against ten. The update binds the text where C escaped and spliced it, the introduction's closing line quotes
   the roster's own 60-second interval, and a text that does not fit the 4 KB buffer is C's `-3`, logged and
   dropped. `M_FAVOR_SECTION`, the third name that used to be listed beside these two, turns out never to have
   been an action: C asks its handler whether each row of the favourites submenu is visible
   (`menu.c:1161-1163`, `menu_proc.c:197-202`), which is what
   [`Session::filter_allows`](src/session.rs) already does.
29. **电子小鸡** — `chicken_main` ([`chicken::chicken_main`](src/chicken.rs)) behind the top menu's
   `【 电子小鸡 】` item (`conf/menu.conf:238`), reached the same way C reaches it — `@RunMBEM` with
   `C@mod:game/so/libgame.so#chicken_main`, the entry name after the `#` — and spending 糖糖 through
   [`money`](src/money.rs), the other half of the same `libgame.so`. The whole game lives in one line per user in
   `var/chicken/<UID>`: fourteen numbers and a name, written without truncation and read back with the age rebuilt
   from the birth day and month rather than stored. The screen is C's: the picture `age` picks, the `生日` month and
   day beside a `糖糖` balance padded to eight columns, the two help rows, and the nine actions that answer one key at
   a time — 吃饭, 吃零食, 清理鸡舍, 猜拳, 目前战绩, 买饲料, 买零食, 吃大补丸, 卖鸡 — plus `c` 改名字, `k` 杀鸡,
   `t` 休息 and `q` 退出. The question is answered one key at a time — C's `ask_command`
   (`chicken.c:421-458`), which resets the input buffer and waits `MIN(idle, 60)` seconds for a single
   `igetch_t` — so no action needs Enter, and a window change during the question returns to the top of the
   loop, which takes the new size, waits out the `终端窗口过小` page if it must, and repaints the chicken and the
   question (`chicken.c:473-504`). Every
   number moves the way C moves it, including the ones nobody would choose: the rest screen paints over a tired
   chicken and then runs the action anyway, `tiredstrong` only clears for a player who can pay fifty 糖糖, a deposit
   the database refuses leaves the chicken unsold with `无法存钱，放弃交易！`, and two hundred and one grams dies.
   Death is `呜...小鸡挂了....`, a line in `var/chicken/log`, the record unlinked and a new egg hatched in the middle
   of the action that asked for the kill — named from the same prompt that starts out holding `宝宝`.
30. **The two clocks of the idle loops** — the 活跃版块 panel that rotates underneath the top menu
    ([`bbs::bbs_center`](src/bbs.rs)) and the 十大热门榜 that `w` opens
    ([`bbs::show_top10_menu`](src/bbs.rs)). Both are gated by the same rule C wrote twice: any key but
    `KEY_NULL`/`KEY_TIMEOUT` refreshes `BBS_last_access_tm`, and a timeout only leaves when the clock has run
    `BBS_max_user_idle_time` seconds ([`net::IDLE_LIMIT`](src/net.rs), `include/bbs.h:42`); before that it repaints
    (`bbs_main.c:169-206`, `menu_proc.c:321-379`). The panel has one more condition: it belongs to the root menu
    alone, and only moves ten seconds after the last key (`bbs_main.c:179`), so an open submenu stops the rotation
    instead of repainting it under the submenu's own screen. `KEY_RESIZE` is neither a key nor a timeout: each
    loop takes it, waits out a window below 80x24, repaints what it owns and restarts its clock — panel, header,
    footer and menu for the root screen (`bbs_main.c:208-222`), header, footer and the ten rows for the top-ten
    list (`menu_proc.c:350-360`).
31. **累计访问人次** — the visit total the welcome page quotes, which C loads in the same pass as the online list
    and not on its own schedule ([`user_list.c:386`](../lbbs/src/user_list.c), reached from `691-740`). The
    reload queries the list, then `SELECT ID FROM user_login_log ORDER BY ID DESC LIMIT 1`, and publishes the two
    together ([`loader::Loader::reload_online`](src/loader.rs)); `400-407` assigns in both branches, so an empty
    log is published as `0` rather than left at whatever the previous pass measured.
32. **What the command surface prints** — `bbsd -h` quotes the literal `bbsd` the way `arg_usage()` does
    ([`daemon::PROG_NAME`](src/daemon.rs)), not the path the shell started it from; `bbsd -C` lands every bracketed
    answer on column 24 the way C's tab stops do ([`daemon::flag_line`](src/daemon.rs)); and `@RELOADCONF` answers
    on the screen with `已发送指令` before it returns to the menu
    ([`bbs::Action::ReloadConf`](src/bbs.rs), `menu_proc.c:157-175`), instead of asking a key press of nobody.
33. **The lines the load paths write** — the pool loads report themselves as C reported them: the roster's
    `Rebuild index of %d users, last_uid=%d` and `Loaded %d users` (`user_list.c:259`/`263`), the two
    `Inconsistent state found: article %d …` answers a sticky list gives when the flags and the index disagree
    (`section_list.c:1190`/`1225`), and `Reload section config successfully` on the common stream when a config
    pass comes back (`section_list_loader.c:857`) — each pinned by a test that captures both streams and compares
    them byte for byte. `Count of page exceed limit in section %d` (`section_list.c:1448`) is the exception: it
    fires only past `PAGE_INDEX_CAPACITY` ([`paths.rs`](src/paths.rs), 2 500 pages because
    `section_list.h:26-27` says 50 000 articles per board and 20 per page), so the line is ported and
    unrehearsed. The loader's own counts are formatted into the message rather than passed as tracing fields,
    because the C log has one string per line — see
    [`log::format_line`](src/log.rs) and the test that pins it.
34. **Two limits that follow their configuration** — the accept gate compares the live session count with the
    `bbs_max_client` the reload just published ([`net::Gateway::reserve_total`](src/net.rs)), which is what
    `SYS_child_process_count < BBS_max_client` (`net_server.c:1175`) does on every accept; a connection refused
    for its address hands the total slot back rather than leaking one per rejection. And a reply's title buffer is
    the size C's array is ([`post::TITLE_REPLY_BUF_LEN`](src/post.rs)): `BBS_article_title_max_len + sizeof("Re: ")`
    counts the terminator twice over (`article_post.c:679`), so 165 bytes, not the 161 of a new post (`:44`).
35. **The client's window size, as state** — no screen is laid out for a fixed 80x24 any more. A telnet
    client's `NAWS` answer is read out of the byte stream (the `IAC`/`SB` envelope never reaches the GBK
    converter, and the session offers `DO NAWS` before the first screen, `net_server.c:510-548`, after turning
    Nagle off on the socket so the few bytes of a keystroke are not held back beside the client's delayed ACK
    (`net_server.c:508-523`)), an SSH
    client's `pty_request` and every later `window-change` arrive through russh, and both land in one
    [`ScreenSize`](src/term/mod.rs)
    shared between the session and its transport — the port's stand-in for C's two process globals. `set`
    only records a request; the next key read applies it and answers `KEY_RESIZE` (`io.h:28`), which is C's
    `io_screen_set_size`/`io_screen_take_resize` split (`io.h:120-121`, `io.c:99-160`), so no screen ever
    sees a half-changed grid. Sizes clamp to 24-200 rows and 80-240 columns, and anything smaller is the
    `终端窗口过小` page with its one-minute wait (`screen.c:116-136`). Each screen then takes its height from
    `screen_list_rows()` (`screen.c:110-113`) — the pager (item 5), the board list (item 16), the editor
    (item 19), the rosters (item 21), the favourites (item 24), the chicken (item 29), the menu clocks
    (item 30) — while the article cache follows the width through its three buckets (item 20), and the shuttle
    forwards the client's size to the station it dialled (item 23).
36. **The NNTP bridge (`innbbsd`)** — a second binary, [`src/bin/innbbsd.rs`](src/bin/innbbsd.rs) over
    [`innbbsd`](src/innbbsd/mod.rs), ported from `utils/innbbsd/` (C `INNBBSD_VERSION` 2.0.0) and installed
    with the same `conf/bbsd.conf` and database. Its passive listener on `innd_port` answers `MODE READER`/
    `MODE STREAM`, `LIST`, `CHECK`, `IHAVE`/`TAKETHIS` and `QUIT`, admits at most four peers from `innd_access`
    (`ip`, `server`, `ihave`) and ingests an article once per matching `innd_conf` row through the same
    `article_store` write transaction the BBS uses — RFC 2047 header decoding, charset conversion to UTF-8,
    `cancel`/`checkgroups` control messages, `innd_log` Message-ID de-duplication and `innd_conf.last_in_msg_id`.
    The active round runs every `innd_interval` seconds: it sends pending `bbs_article_op` `A`/`D`/`X` rows to
    `news_server` (`POST` or `IHAVE`, `innd_out_mode`), pulls enabled groups (`GROUP`/`HEAD`/`BODY`) and runs the
    same ingest path. `innd_uid` is the posting account, notifications go through `bbs_msg`, and the unit template
    is C's `conf/lbbs-innbbsd.service.in`. Configuration keys are in §8.
37. **Small parity details from 1.13.0** — a reply keeps its quote draft when the title is re-edited: `Q` is
    ignored once the editor has opened (C's `p_editor_data` lock); the modify footer writes the zone as
    `(UTC +08:00)` (`str_tz_colon`); LML wraps once at a line width narrower than the next character instead of
    looping, and a closing `[/quote]` cannot drive the quote level negative; usernames, nicknames and titles are
    cut to 20/20/80 UTF-8 code points and the IP to 45 bytes before insert (`str_utf8_prefix`); and a badword
    pattern that can match the empty string (`x*`) masks only its real matches instead of spinning.

### 6.2 Verified against the live board database

A guest telnet session answers the two 5-second prompts, takes `data/welcome.txt` in one screen the way C's file
cache wraps it, logs in as `guest`, opens `B` → a board → the article list, reads a real post out of
`var/articles/<cols>/<CID>` through the pager, and is refused `^P`. The same list then takes the digest key `m` from a
guest: the gate refuses it in silence, so the only bytes that come back are the repaint of the rows.
The same session arrives over russh SSH: password
auth, the welcome page, the pager.
`SIGHUP` logs `Reload configuration`; `SIGTERM` logs `Main process exiting` and `Main process exit normally`
inside the drain, and every session deleted its own `user_online` row — the table picked up nothing from these
runs. No article, message or flag was written to the production database during verification.

The digest ladder is the part that could only be measured against the live schema, so
[`the_digest_ladder_rolls_everything_back`](src/post.rs) runs it there
in a transaction that is dropped instead of committed: the flag and the author's `exp` are read back while the
transaction is still open, and again after the rollback took them. A rolled-back `INSERT` does advance
`bbs_article_op`'s auto-increment counter, which is the only mark any of this left.

Booted with an empty `var/articles/`, the loader re-rendered every cache file the C server's tree holds at the
80-column bucket — 28 220 of them, in about two seconds — and each byte matched the file C had written for the
same post, including the `strftime` header line, which is why the server installs the `en_US.UTF-8` locale before
it starts. The one file C's tree did not have was the newest post on the board.

What the idle daemon asks the database for is measurable without writing anything: `SHOW GLOBAL STATUS LIKE
'Com_select'` rises by 34 per 15 seconds with nobody connected — one AID scan and one op-log replay per second,
one online-list reload per five, one roster per minute. A loop that starts its own loader replays nothing and
measures 19; that gap is the whole difference between the two shapes, and it is why the periodic task takes the
loader from the startup pass instead of building one.

The generators were checked the same way: each PHP script was run from a sandbox copy against the live database —
read-only, with `gen_ex_list.php`'s `UPDATE` replaced by `SELECT 1` so no flag was cleared — and the Rust binary's
files compared byte for byte. `var/menu_merged.conf` matched at 36 966 bytes, with every class block, board row,
favourite row and digest row populated; the digest trees of the two biggest boards matched at 90 087 and 55 959
bytes; and the top-ten pair matched both in its empty shape (the live board had nothing in the last seven days, so
102 and 335 bytes of header) and in its populated one, which the sandbox reached by widening the date window in the
PHP and in `gen_top`'s `#[ignore]`-marked parity test to the same ten years (2 544 and 3 316 bytes).

### 6.3 ⬜ Not done

1. **Phase 2 polish**: GBK corner cases, and a side-by-side comparison with C over the whole phase-1 surface.

Two entries left this list, and neither of them was work waiting to be done. The 说明档/签名档
editors are item 28. The "statistics page" beside them was a name for `src/user_stat.c`, which is not a screen at
all and has no menu key: it is the in-memory article counter behind a profile's 发文 figure, ported as
[`roster::UserStatMap`](src/roster.rs) and read by [`userinfo::user_info_display`](src/userinfo.rs).
`M_FAVOR_SECTION` went the same way — a filter the menu asks per row, already answered, never a key that only
logged. So §13's "then" row is closed: of the twenty names `bbs_cmd.c:19-40` binds, the nineteen that are actions
all have handlers.

So today the repository is "the server runs, a guest can browse a board and read a post, and the write path is
wired and unit-tested". The first account that really posts should do it against a test database.

---

## 7. Setting up a development environment

### 7.1 Requirements

| What | Version | Notes |
| --- | --- | --- |
| Rust | 1.88 or newer | `Cargo.toml` asks for `edition = "2024"`, which needs 1.85, and four `if let … && let` chains — [`net.rs`](src/net.rs) and [`term/`](src/term/key.rs) — need the 1.88 stabilisation. There is no `rust-version` key to enforce either floor |
| MySQL | 8.x | the database that holds the board's data |
| Linux | — | development and verification happen on Linux |
| macOS | 11 or newer (arm64) | built and tested there natively: the whole suite passes. The daemon itself was only taken as far as `Db::connect()`, since everything after it needs a database. Cross-building from Linux needs two things a Mac has anyway: a clang that takes Apple flags, which `aws-lc-sys` and `ring` need — zig's does — and `.tbd` stubs naming `libiconv` (`libc`'s own link declaration) and `CoreFoundation` (chrono's time-zone backend), which otherwise come from `MacOSX.sdk` |
| Windows | 10 or newer (x86_64, GNU toolchain) | builds and links against mingw-w64, and its test binaries run under wine. The four a unix build has are `#[cfg(unix)]` on purpose — the three `systemd` socket-address tests, and the article-cache byte comparison, whose C fixture spells the time zone `CST` where the port can only write a UTC offset |
| Locale | `en_US.UTF-8` | `locale -a` must list it: the server installs it before it writes any article cache, as C does, and refuses to start without it |

`cargo` is Rust's build-and-test tool and comes with the toolchain. Run everything from the `lbbs-rust/` directory.

```bash
cd lbbs-rust
cargo build            # compile the library and the binary
cargo test             # 760 tests that need no database (14 more are opt-in, see 7.2)
cargo fmt              # the tree is rustfmt-clean; run it before you commit
```

A healthy run looks like this:

```
test result: ok. 666 passed; 0 failed; 14 ignored; 0 measured; 0 filtered out
...
test result: ok. 6 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out
```

> **Formatting is `cargo fmt`'s job, not yours.** The tree passes `cargo fmt --check`, so run it before committing
> and the diff you read contains only what you actually changed. Four-space indent and the naming below stay as
> they are.

GitHub Actions runs the same two commands on every platform: **CI** checks the formatting, then builds `--all-targets`
and tests Linux x86_64, Linux aarch64 and Windows x86_64 — the three on a Linux image, the last cross-compiled with
mingw-w64 and its suite run under wine — for a push to `main` or a `v*.*` branch and for a pull request. A `v*.*.*` tag
builds the same three in release mode and adds macOS arm64 on a runner of its own: a Mach-O cross-built on Linux can be
neither run nor tested there, so Darwin is the one platform that needs its image, and it is checked where a release is
made rather than on every push. wine runs the code, not the platform, so a behaviour that belongs to a real Windows
host — how its resolver handles an unreachable database, say — shows up only on a machine. The same tag job unpacks and
tests a source tarball, stages each build as a server root — `bin/` with the five binaries, `conf/`, `data/`
and the empty `log/` and `var/` the daemon does not make for itself — and opens a draft release holding the
archives and their `.sha256` files. A job needs nothing but the tree: no database, since the fourteen tests that
want one stay `#[ignore]`d (§7.2), and no generated `var/` file, since those come from §7.4. The Windows job takes what
the cross build needs — the mingw-w64 gcc, the NASM that `aws-lc-sys` assembles with, the wine that runs the suite —
from the image's package manager, and the test step names the zone the cache fixtures were cut in, since their
`strftime("%c %Z")` follows the host.

### 7.2 The tests that use the real database and real files

Fourteen tests carry `#[ignore]` because they touch the live database or need the real generated files. Those
files are **not** in git: `var/menu_merged.conf`, `var/bbs_top_menu.conf` and `conf/bbsd.conf` are all
gitignored, the first two because §7.4 generates them and the third because it holds a password. A fresh clone
therefore builds them first (§7.4, then copy `conf/bbsd.conf.default` and add `db_password`); in a tree that has
already done this they only need pointing at. `LBBS_REF_CONF` decides the server root the session tests read
`var/` from, so give it an absolute path:

```bash
export LBBS_REF_CONF=$PWD/conf/bbsd.conf     # add a db_password line first; see §8
export LBBS_REF_MENU=$PWD/var/menu_merged.conf
export LBBS_REF_TOP10=$PWD/var/bbs_top_menu.conf
cargo test --all-targets -- --include-ignored
```

Pointing the same three variables at the C tree (`../lbbs/...`) works too and is the stricter test,
since those are the files C generated.

To keep the run read-only — which is what you want against a database the live site is using — leave out the
two tests that write rows:

```bash
cargo test --lib -- --ignored --skip live_flush
```

The two generator parity tests belong to this read-only set: `gen_top`'s and `gen_ex_list`'s each run one `SELECT`,
write their output under `/tmp`, and compare it with the reference PHP's own files if those are present (§7.4).
`gen_ex_list` never runs the `UPDATE` that would clear a board's `ex_menu_update` flag, because that is a write.

These are the heart of the porting quality gate: they check that Rust interprets the files **C actually
generated** the same way C did. Four of them go further and drive a session against the live board pool —
the page tiling and the row text of every board, two guests who each open a real board, one of whom reads
a real post out of `var/articles/<cols>/<CID>` and leaves, and both roster pages drawn from the loaded `user` and
`user_online` tables, paged to the end and closed with `Esc`.

> **Careful**: `--ignored` **connects to the real board database**. The session tests only read: the online
> heartbeat is an `UPDATE … WHERE SID = ?` that matches no row for their synthetic session ids, and a guest has
> no view log or reading position to flush. The view-log and favourite tests do write, so take a backup first.
> And the file you pass in `LBBS_REF_CONF` contains a password — never echo it or commit it.

### 7.3 Running the server

The binary expects to start inside a **server root** — the directory that holds `conf/`, `data/`, `var/` and a
writable `log/` — and it finds that root two levels up from the executable, the way C did with `bin/bbsd`. This
repository is such a root, so a development run means putting the binary in `bin/`:

```bash
cargo build --release
mkdir -p bin && cp target/release/bbsd bin/
./bin/bbsd --foreground           # reads conf/bbsd.conf, listens for telnet and SSH
telnet -c localhost 2323             # connect over telnet
ssh -p 2322 guest@localhost          # connect over SSH
```

The Cargo package is `lbbs`; the daemon it builds is `bbsd` — the same name as the C server's — the three
generators from 7.4 build as `gen_top`, `gen_section_menu` and `gen_ex_list`, and the NNTP bridge as
`innbbsd`. `cargo run` picks the daemon.

`cargo run` alone is still not enough to serve: with the binary under `target/debug/` the derived root is
`target/`, which has no `conf/` to read. `--foreground` (C's `-f`) keeps the server attached to the terminal;
without it the process detaches and leaves only the log files.

`--display-log` and `--display-error-log` send the two streams to stderr as well, and `--help`, `--version` and
`--compile-config` print what their names say. `SIGHUP` reloads the configuration, `SIGUSR1` reopens the log
files for logrotate and `SIGTERM` drains the sessions before exiting: the exit flag ends every key wait, so a
session parked at a prompt runs its own goodbye instead of waiting out its idle limit — which is what C's
children did when the parent's `kill(0, SIGTERM)` interrupted their `select()`.

A start-up that never reaches the accept loop leaves the way C's `cleanup:` label does (`main.c:536`, `:640-675`):
the reason on the error stream, then `Main process exit after startup failure`, then status `1`. Unless
`--display-error-log` already sent that stream to stderr, one more line goes there naming the log to read, so
a supervisor that restarts on any exit status can tell a refusal from a shutdown.

A run that *did* start and then lost its loader is told apart the same way (`net_server.c:861`/`818` are the
two give-up sites, `main.c:642-651` the report): the server's own code is kept, the error stream gets
`Main process exit after the socket server returned (-2)`, stderr gets `bbsd: server failed`, and the status is
still `1` — which is the difference between a daemon that refused to come up and one that could not stay up.

The third case is the one an ordinary log used to hide: when the last stage of the escalation stopped
waiting — for a session (`net_server.c:1010`) or for the loader task (`main.c:561`) — the run ends as it was
asked to and keeps status `0`, but the closing line is `Main process exit with a child process left
unresolved` on the error stream rather than the usual one (`main.c:663-667`). The stop was honoured; a
process simply was not.

Under systemd the three states a `Type=notify` unit waits for are written to `NOTIFY_SOCKET` directly, with no
libsystemd: `READY=1` once both listeners are bound, `RELOADING=1` and `READY=1` around a reload, and
`STOPPING=1` when the exit flag is raised. The unit the C build installs — the same one §7.5 renders for this
tree — therefore starts this `bbsd` unchanged.

The development tree's `conf/bbsd.conf` listens on telnet `2323` and SSH `2322` (`bbs_port` and
`bbs_ssh_port`) — the pair the reference C installation uses for its own, equally uncommitted file. The tracked
template `conf/bbsd.conf.default` still has C's `23` and `22`, which need root to bind.
When you connect over telnet, use `telnet -c`: the server tells the client to stop echoing locally, and `-c`
keeps the client from displaying characters twice before that negotiation lands.

> **Run one front end at a time against a given database.** The Rust `bin/bbsd` and the C `bbsd` write
> the same `user_online` and `visit_log` rows; they will not corrupt anything, but the online list and
> the counters double-count while both are up. Two `bbsd` from **one install directory** are refused
> outright: the daemon takes `var/bbsd.lock` before it touches anything the running instance owns
> (`main.c:319-351`, [`daemon::instance_lock`](src/daemon.rs)), and the refusal names the directory and
> points at `fuser(1)` for the processes that hold it.

A guest session goes all the way through: the two prompts, the welcome page, login, the top menu, a board group,
a board, the article list, and a real post. The local `tools/guest_smoke.py` drives exactly that walk and stops
at the permission gate, so it never writes anything; run it with `python3 tools/guest_smoke.py 2323` against a
server started as above. It is a scratch helper, not repository content — `tools/` is gitignored (§8) — so the
same walk is open by hand in `telnet -c` or with any script of your own.

### 7.4 Running the batch generators

The three scripts the web admin used to cron are binaries now. They find their server root the way `bin/bbsd`
does — two levels up from the executable — so they live beside it:

```bash
cargo build --release
ln -s ../target/release/gen_top bin/gen_top                     # as with bin/bbsd
ln -s ../target/release/gen_section_menu bin/gen_section_menu
ln -s ../target/release/gen_ex_list bin/gen_ex_list
./bin/gen_top                    # var/bbs_top.txt, var/bbs_top_menu.conf
./bin/gen_section_menu           # var/menu_merged.conf: conf/menu.conf plus the database
./bin/gen_ex_list                # var/gen_ex/<SID> for every board the daemon flagged
```

None of them takes an argument: one more prints `Invalid usage` and leaves `255`, which is what the script did
under `php`. Whatever a generator's reason for stopping was goes to **stdout**, because a cron run mails that
stream rather than the log files. The statuses are PHP's own, seen through the shell's single byte: `255` for a
fatal step (`-1`), `254` for a failed query or a `conf/menu.conf` that could not be read (`-2`), `253` for the
failures one level out — a section list, or the `UPDATE` that stamps `ex_menu_tm` and clears a board's
`ex_menu_update` flag (`-3`). `gen_ex_list` writes into `var/gen_ex/` and, like the C daemon's own copy of that
directory, expects it to exist.

Those three reads of the database are ordinary `SELECT`s; the only write anywhere in the generators is that one
`UPDATE` per regenerated board. Against a database the live site is using, run `gen_top` and `gen_section_menu`
freely and leave `gen_ex_list` to the machine that owns the flag — its parity is checked instead by the
`#[ignore]`-marked `a_real_digest_tree_is_the_php_bytes`, which generates the tree without clearing anything.

Comparing a generator with the PHP it replaced is mechanical: run a sandbox copy of the script, with its `UPDATE`
replaced by a `SELECT 1` so no flag is cleared, and the binary over the same database, then `cmp` the two files.
The figures in §6.2 were measured that way.

### 7.5 Installing

`make install` stages the built server as a server root and renders the two service files, which is what the C
tree's `make install` does — the same layout, the same file names, the same destinations:

```bash
sudo make install                                    # PREFIX=/usr/local/lbbs, unit in /etc/systemd/system
sudo make install PREFIX=/opt/lbbs                    # any absolute directory
make install PREFIX=$HOME/lbbs SYSTEMD_UNIT_DIR= LOGROTATE_DIR=   # a tree without the service files
sudo make install DESTDIR=/tmp/stage                  # everything under a staging root, the unit still names PREFIX
sudo make uninstall PREFIX=/opt/lbbs
```

The variables are [utils/install.sh](utils/install.sh)'s options, which can be run without make: `PREFIX` is the
server root, `DESTDIR` prepends a staging directory to every path without changing what the unit points at,
`BBS_USER`/`BBS_GROUP` (default `bbs`) fill the unit's `User=`/`Group=` and logrotate's `create`, and
`SYSTEMD_UNIT_DIR`/`LOGROTATE_DIR` are where the two service files go. An empty value skips that file, and outside
Linux both default to empty; the script is a bash script because the deployment is a Linux one.

The install is the five binaries in `bin/` (`bbsd`, the three generators and `innbbsd`), the three `*.default`
templates and `menu.conf` in `conf/`, the eleven `data/*.txt`, the empty `log/` and `var/{articles,chicken,gen_ex}`
— the directories the daemon and `gen_ex_list` expect to find — and `conf/lbbs.service`, `conf/lbbs-innbbsd.service`
and `conf/lbbs.logrotate` rendered from [conf/lbbs.service.in](conf/lbbs.service.in),
[conf/lbbs-innbbsd.service.in](conf/lbbs-innbbsd.service.in) and [conf/lbbs.logrotate.in](conf/lbbs.logrotate.in) for
the chosen prefix and account. What it does not carry is
everything `.gitignore` names — `conf/bbsd.conf` and the other live files with their credentials, `conf/ca_cert.pem`,
the SSH host keys — because those belong to the machine; copy them yourself when moving an installation. `make
uninstall` removes exactly the files `make install` wrote and leaves `log/`, `var/` and the live files alone.
Those names are written out one by one, in the script and in the release staging step, the way the reference names
every entry of its `dist_` lists: a wildcard would take a file a developer left in `data/` into an installed tree,
and the staged `conf/` of a published package is checked for exactly that.

The eleven `data/*.txt` are copied only where their content differs from what is installed, and with `-p`
when it does: the daemon takes the EULA clock from `data/eula.txt`'s mtime (`main.c:288`, `net_server.c:1049`)
and makes anyone who last signed in before it read the agreement again (`login.c:474`), so an install that
rewrote an unchanged file would put the whole site back in front of the EULA, while a copy that only trusted
the source timestamp could hide a real change. The CI install step stages a tree twice to hold both halves
of that rule.

On Linux the units land in `/etc/systemd/system/lbbs.service` and `/etc/systemd/system/lbbs-innbbsd.service`, and
the drop-in in `/etc/logrotate.d/lbbs`. The `lbbs.service` unit is the C one unchanged — `Type=notify`,
`ExecStart=<prefix>/bin/bbsd -f`, `KillSignal=SIGTERM`, `ExecReload=/bin/kill -HUP $MAINPID` — because the port
answers `READY=1`, `RELOADING=1` and `STOPPING=1` on `NOTIFY_SOCKET` itself (§7.3), and the drop-in's
`systemctl reload` reaches the SIGHUP path that restarts both log files. The bridge's unit is C's as well
(`Type=simple`, `ExecStart=<prefix>/bin/innbbsd -f`). `make install` does not create the account, chown the tree or write `conf/bbsd.conf`; the script prints
those three steps when it finishes, as C's INSTALL.md leaves them to the reader. A release archive is already an
installed tree of this shape, so it is unpacked at `/` instead.

---

## 8. Where the configuration and data live

The repository carries its own server root, so it runs instead of or next to `bbsd` with no C checkout in
reach. What git holds is what a human wrote: `conf/menu.conf`, the three `*.default` templates, and the eleven
`data/*.txt`. Everything else the directory has is generated or belongs to the machine, and `.gitignore` keeps
it out — `conf/bbsd.conf` with the password, `conf/bbsnet.conf`, `conf/badwords.conf`, `conf/ca_cert.pem`, the
host keys, the rendered `conf/lbbs.service` and `conf/lbbs.logrotate`, the whole of `var/`, `log/`, and the symlinks
in `bin/`. A fresh clone is therefore not a runnable
root yet: §7.4 builds the generated menus and `conf/bbsd.conf.default` copied over supplies the credentials.

```
lbbs-rust/                      ← the server root (§7.3)
├── Makefile                   ← `make install` / `make uninstall`, the C tree's targets (§7.5)
├── utils/install.sh           ← what those targets run: the tree, the copies, the rendered service files
├── bin/                       ← symlinks to the built `bbsd`, `innbbsd` and the three generators — not in git
├── conf/
│   ├── bbsd.conf.default      ← main configuration template
│   ├── bbsd.conf              ← your copy, with the credentials — not in git, see below
│   ├── bbsnet.conf.default    ← the other stations this board knows (your `bbsnet.conf` is not in git)
│   ├── badwords.conf.default  ← banned terms (your `badwords.conf` is not in git)
│   ├── menu.conf              ← menu definitions, the source of var/menu_merged.conf
│   ├── lbbs.service.in        ← the unit template; lbbs.service is rendered from it by the install
│   ├── lbbs-innbbsd.service.in ← the NNTP bridge's unit template, rendered the same way
│   ├── lbbs.logrotate.in      ← the logrotate template, rendered the same way
│   ├── ca_cert.pem            ← MySQL TLS verification, used only if present — not in git
│   └── ssh_host_*             ← SSH host keys: generated, never committed, see below
├── data/                      ← the eleven texts the screens show: welcome, goodbye, eula, register,
│   │                             login_error, license, copyright, version, active_board, read_help and
│   │                             editor_help
│   └── *.txt.user             ← the copy a user edited, written beside the shipped file and read first
├── var/                       ← generated or written while the server runs; none of it is in git
│   ├── menu_merged.conf       ← the menu set the daemon actually reads, from conf/menu.conf (§7.4)
│   ├── bbs_top.txt            ← the screen shown just after login, and the twelfth text the loader preloads
│   ├── bbs_top_menu.conf      ← the top-ten menu as generated, by the same run (§7.4)
│   ├── gen_ex/<SID>           ← one board's digest tree, rewritten by gen_ex_list
│   ├── chicken/<UID>          ← one user's 电子小鸡 record, with chicken/log beside it; made at startup
│   ├── articles/<cols>/<CID>  ← article bodies, one file per width bucket — data, not configuration; see below
│   ├── section_aid_loc/<UID>  ← "last read article" state, written as people browse
│   ├── bbsd.lock              ← the install-directory lock the running `bbsd` holds, never unlinked (§7.3)
│   └── known_hosts            ← the far side's key, learned the first time this board shuttles out
└── log/                       ← bbsd.log and error.log
```

Three of those need a word of explanation:

- **`conf/bbsd.conf` is the one file you write.** `cp conf/bbsd.conf.default conf/bbsd.conf`, then replace the
  sample `db_*` values (`user` / `db` are not a real account) and the two ports, which the template leaves at
  23 and 22. `.gitignore` names the file so a password cannot reach a commit by accident, and the template
  carries no working credential. Without a password the server does not start at all: it logs
  `Db::connect() error: ... Access denied for user '<who>'@'<host>' (using password: NO)` and exits.
- **`conf/ssh_host_{rsa,ed25519,ecdsa}_key` are yours to make.** The SSH listener reads all three and gives up
  if none loads (`ssh::load_host_keys`), but reusing the deployment's signing keys in a development tree is
  exactly what they are not for:

  ```bash
  for k in rsa ed25519 ecdsa; do ssh-keygen -t $k -f conf/ssh_host_${k}_key -N '' -q; done
  ```
- **`var/articles/` is content, and the server generates it.** The `bbs` table holds the index, `bbs_content`
  holds the body text, and the file a reader sees is rendered from the two into `var/articles/<cols>/<CID>`,
  once per width bucket (§6.1 item 20); a missing 80-column file is a hard error, logged as
  `article_cache_load(aid=…, cid=…) error`, exactly as in C, and a missing narrower bucket falls back to 80
  with `Cache of cid=… for … columns missing, falling back to 80 columns`
  (`article_cache.c:429-443`). The loader writes those files as it ingests a post
  ([`cache::generate_all`](src/cache.rs) is that renderer, three files per post), so an empty
  directory fills itself from the database — the live tree's 28 220 posts re-rendered byte for byte in the
  80-column bucket in about two seconds — and nothing has to be copied from another tree. It stays out of
  git, which `.gitignore` already does.

Rust keeps these names in [src/paths.rs](src/paths.rs)
and resolves them relative to the server root held by [`Session`](src/session.rs).

Keys in `conf/bbsd.conf` (identical names, meanings and quirks as C):

| Key in the file | Rust field | Meaning |
| --- | --- | --- |
| `bbs_id` | `bbs_id` | board's internal name (e.g. `LBBS-devel`) |
| `bbs_name` | `bbs_name` | display name (e.g. MyBBS) |
| `bbs_server` | `bbs_server` | domain / advertised URL |
| `bbs_address` | `bbs_address` | bind address |
| `bbs_port` | `telnet_port` | telnet port (23 in the template, 2323 in this tree's local file) |
| `bbs_ssh_port` | `ssh_port` | SSH port (22 in the template, 2322 locally) |
| `bbs_ws_port` | `ws_port` | WebSocket port; 0 (the default) keeps that listener closed |
| `news_server` | `news_server` | upstream NNTP server the active round talks to (empty keeps it idle) |
| `news_port` | `news_port` | upstream NNTP port (119) |
| `innd_port` | `innd_port` | passive NNTP listener port (7777; 0 closes it) |
| `innd_uid` | `innd_uid` | user UID the bridge posts and sends notifications as (2333) |
| `innd_interval` | `innd_interval` | seconds between active rounds (60) |
| `innd_out_mode` | `innd_out_mode` | outbound mode, `post` or `ihave` (default `post`) |
| `innd_timeout` | `innd_timeout` | socket timeout in seconds (8) |
| `innd_peer_idle` | `innd_peer_idle` | idle seconds before a passive peer is closed (60) |
| `innd_max_article` | `innd_max_article` | largest accepted article in bytes (65536) |
| `bbs_max_client` | `max_client` | global concurrent-connection limit |
| `bbs_max_client_per_ip` | `max_client_per_ip` | per-IP concurrent-connection limit |
| `bbs_start_dt` | `start_dt` | opening date, written `YYYY-M-D` |
| `bbs_sys_id` | `sys_id` | system id |
| `db_host` / `db_username` / `db_password` / `db_database` / `db_timezone` | the `db` struct | MySQL connection settings |

The parsing quirks are ported too, and they are the usual reason "my setting had no effect":

- Separators are space, tab, CR and LF, so values cannot contain spaces (the file's own header says this).
- **Keys are case-insensitive** (C used `strcasecmp`).
- A line whose first token starts with `#` is a comment.
- A key with no value is skipped with a "Skip empty value" warning.
- A line with a **third token that does not start with `#` is skipped entirely**.
  Example: `bbs_port 2323 2324` → warning, the value is not applied and the **default (23) stays**.
  `bbs_port 2323 # note` → applied.
- Numbers are read like C's `atoi`: digits until the first non-digit, so `bbs_port 2323a` reads as 2323.
- Out-of-range numbers (`bbs_max_client 0`) are warned about and **not applied**.
- String values are truncated to the C buffer sizes (`bbs_id` 20, `bbs_name` 50, `bbs_server` 255).

### ⚠️ Security, things you must know

- `db_password` is stored **in plaintext** in the config file. That is inherited from the C version.
  **Do not commit that file; never print the value** to logs, error output or this repository. During the port,
  the password is only ever passed programmatically from the config file, never echoed. `.gitignore` is what
  keeps the promise: `conf/bbsd.conf` is ignored, `conf/bbsd.conf.default` is what ships, and no tree in this
  repository has ever held the value.
- The MySQL connection verifies the server certificate **when `conf/ca_cert.pem` is present** ([`db::options`](src/db.rs));
  without it sqlx falls back to `PREFERRED`, which is what the C client did with `SSL_MODE_PREFERRED`. The file
  is gitignored because it is a host's CA, not the port's.
- The original C version logged the **plaintext password** into `user_err_login_log` when a login failed.
  We reproduce it as-is for data compatibility (the web side reads the same column). Porting did **not** make
  this table safe: treat it as sensitive and consider it a real improvement candidate for the deployment, not a
  quiet change inside the port.
- Password hashing is `SHA2(plaintext, 256)` computed by MySQL, with no salt. Kept identical so web accounts work.

---

## 9. The life of one connection

What a user sees, in the C version's real order. The right-hand column gives the Rust location and its status.

| # | What the user sees | In C | In Rust / status |
| --- | --- | --- | --- |
| 1 | connects | `net_server.c` accepts, then forks | [`net::listen`](src/net.rs) accepts one task per connection, with C's limit checks and its `Accept ... connection from` log line ✅ |
| 1a | over SSH | `net_server.c`'s libssh child | [`ssh.rs`](src/ssh.rs): password auth, then the same session; `欢迎使用ssh方式访问` replaces the login prompt ✅ |
| 2 | asked `(U)UTF-8/(G)GBK? [U]` | `bbs_charset_select`, two 5-second prompts | [`bbs_charset_select`](src/bbs.rs) ✅ |
| 3 | `(V)变宽/(F)定宽` (width mode) | same prompt set | same call, both answers wired to [`Terminal::set_fixed_width`](src/term/mod.rs); the status row reads the mode off the document it is drawing (`editor.c:1136-1142`), and anything **stored** — the article cache, `data/*.txt` — is cut in the widest measure regardless of it (`str_process.h:27`); a `data/*.txt.eaw` sibling, when installed, is the pre-cut variable-width copy a variable client is shown (`c94eedb`) ✅ |
| 4 | welcome screen | `data/welcome.txt` via `display_file(..., 2)` | [`Session::display_file`](src/session.rs#L247) ✅ |
| 5 | "please enter your account" | `bbs_login`, up to 3 tries | [`login()`](src/login.rs#L160) ✅ |
| 6 | typing `guest` or `new` | trial account / registration notice | ✅ (`new` shows the notice and ends the session) |
| 7 | "please enter your password" | `check_user` | [`check_user()`](src/login.rs#L235) ✅ |
| 8 | blocked for too many failures | 10 failures per /24 in 10 minutes; 3 per account | ✅ (`ipmask::subnet_pattern` + `db::count_errors_by_*`) |
| 9 | "您目前无权登陆..." | reproduced, including the log row written first | ✅ |
| 10 | "the user agreement changed" | `user_update_agreement` | [`update_agreement()`](src/login.rs#L418) ✅, called by both transports |
| 11 | online entry, visit counters | `user_online_add`, `visit_log` | [`Session::online_add`](src/session.rs#L192) ✅ |
| 12 | `var/bbs_top.txt` + the top menu | `display_file(VAR_BBS_TOP)` → `bbs_center` | [`bbs_main`](src/bbs.rs) ✅, with the ten-second `data/active_board.txt` panel |
| 13 | pick a board → pick an article → read it | menu item + `display_file` + `section_list_*` | [`menu`](src/menu.rs) parsing and navigation ✅, [`browse`](src/browse.rs) ✅ — this is the guest path `tools/guest_smoke.py` walks |
| 14 | post, reply, modify, delete | editor + writes into `var/articles/` + DB updates + badwords | [`editor`](src/editor.rs) ✅, [`post`](src/post.rs) ✅ (one transaction each, badwords on submit); a guest is refused before any SQL runs |
| 15 | experience accrual and goodbye | `user_online_exp` + `data/goodbye.txt` | [`Session::logout`](src/session.rs#L359) ✅ |
| 16 | removed from the online list | `user_online_del` | [`Session::cleanup`](src/session.rs#L390) ✅ |

The cells that are still ⬜ are the screens behind those keys — see §6.3.

---

## 10. What changed and what we refused to "fix"

### 10.1 Deliberate changes (mechanics)

| C's mechanism | Rust version | Why |
| --- | --- | --- |
| `fork()` per connection | Tokio tasks, one process | safety, resource use, and far fewer MySQL connections |
| process-global `BBS_*` | `Session` / `AppState` fields | state must be explicit once many sessions share a process |
| POSIX shared memory + semaphores + `mprotect` | `Arc<RwLock<...>>` | same reason |
| a 精华 toggle is visible only to the process that made it: the article blocks are `mprotect`-ed read-only for a session (`section_list.c:256-276`), with the lock words moved into their own page-aligned block past the data so protecting one does not protect the other (`lbbs_sem.h:8-24`), and the change waits in a process-local LRU keyed by aid until the loader's op-log watermark passes its mid (`article_op.c:36-68`, `:70-101`) | the pool is written where it stands ([`post::article_excerption_set`](src/post.rs)), and the loader's `E`/`O` replay is then a no-op | one address space has no other copy to be late for; what differs is that a second reader here sees the marker before the next loader pass |
| `shm_name_set()` folds the install directory into every pool name — FNV-1a of that directory plus the file base, written as `/%s_%.*s_%08llX` (`shm_name.h:51-109`), or a 48-bit hash of the whole path where macOS caps a name at 31 characters — and the two semaphore sets use fixed `ftok` project ids (`SECTION_LIST_SEM_PROJ_ID`, `section_list.c:49`; `USER_LIST_SEM_PROJ_ID`, `user_list.c:56`) so the set a killed run left behind is found again and reclaimed only when `sem_perm.cuid` is ours (`section_list.c:569-606`, `user_list.c:526-564`) | one `Arc<RwLock<...>>` per pool inside the process ([`state.rs`](src/state.rs)) | the port names no kernel object, so nothing of it can collide with another install's or sit stale after a kill. What it does share is the files under its own `var/`, and the install-directory lock ([`daemon::instance_lock`](src/daemon.rs)) is what keeps a second `bbsd` from rewriting them (`main.c:319-351`) |
| the screen grid as process globals, `screen_rows`/`screen_cols` (`io.c:73-74`), with `io_screen_set_size` only recording a request and `io_screen_take_resize` applying it (`io.c:99-160`) | one `Arc<ScreenSize>` per session, handed to its transport as well ([`term::ScreenSize`](src/term/mod.rs)) | C's two steps have to stay — a resize arrives from another thread while a reader still holds positions computed for the old grid — and keeping the grid per session rather than per process is what lets two clients at different sizes share one daemon |
| `db_escape_string` (`database.c:38-48`) + `sprintf` SQL | sqlx **bound parameters** | removes the SQL-injection class of bugs at the root |
| transactions left open until `mysql_close` | explicit `commit` / `rollback` on every path | a pooled connection handed back with an open transaction corrupts the next user |
| `db_open()` gives every handle the waits of `db_set_timeouts()` — `connect_timeout` 3 s and both the read and the write timeout 10 s (`database.h:32-33`, `database.c:50-67`, applied at `database.c:88-94`) | the 10 s figure becomes the pool's `acquire_timeout` ([`db.rs`](src/db.rs)) | sqlx exposes no socket-level read, write or connect timeout for a MySQL connection, so the port bounds the one wait it can name. A task parked in a socket read is what the `SIGKILL` wave of the drain counts (`net_server.c:987-997`), and aborting it is the only way the port has to pre-empt that read. |
| `setenv("TZ", ...)` + `tzset()` | stored in `Session::user_tz` | mutating the process environment would leak into other sessions |
| `kill(0, SIGUSR1)` at the end of a reload (`net_server.c:1082`) so the children re-read what the parent just loaded | [`reload_configuration`](src/main.rs) publishes new `Arc` snapshots and every session draws from them | there is nobody to signal. The refresh of the resident tables is a **timer** either way — the loader loops on `BBS_section_list_load_interval` (`bbs.c:51`, `section_list_loader.c:949-952`, copied by [`Loader::run`](src/loader.rs)) — and `SIGUSR1` in C only reopens the log files (`bbs_main.c:41-47`), which the parent ignores (`main.c:518-523`) |
| On exit, C walks `hash_dict_pid_sockaddr` and kills one child at a time (`kill((pid_t)p_child->key, SIGKILL)`, `net_server.c:987-997`), then reports `Kill %d of the %d child process listed for this pid, %d process counted is not listed` (`944-946`) | [`Gateway::kill_listed`](src/net.rs) aborts each session [`Gateway::track`](src/net.rs) listed, and [`Gateway::drain`](src/net.rs) prints the same three numbers in the same order | There is no per-session pid to signal, and an abort still runs the task's `Drop`, so the two accept counts unwind the way a reaped child's did. The sessions C had to kill are the ones here that never noticed the exit flag: a task parked on the database or on a client that stopped reading. A task that finished before the drain looks is dropped from the list instead of counted, which is C's `kill()` answering `ESRCH` and skipping `killed++` (`935-941`). |
| The same walk one stage earlier: `SIGTERM` to each listed pid (`net_server.c:953-963`), reported as `Notify %d of the %d child process listed for this pid, %d process counted is not listed` (`910-912`), with 15 s (`WAIT_CHILD_PROCESS_EXIT_TIMEOUT`, `74`) before the `SIGKILL` wave and 5 s (`WAIT_CHILD_PROCESS_KILL_TIMEOUT`, `75`) before the parent stops waiting (`951-956`) | [`Gateway::drain`](src/net.rs) opens with the same report, built by [`Gateway::listed_running`](src/net.rs), and keeps the same two clocks | C's first number counts the `kill()` calls that succeeded, so a child that had already left the process table is in the middle number and not in the first. The port asks everyone at once through one shared flag, so its first number counts the listed tasks that are *still running* — the same set the wave is meant to reach, and the reason the port has no `ESRCH` case here. |
| A loader process that dies is reaped by the parent's own loop (`net_server.c:836-875`) and relaunched, unless it died within `LOADER_PROCESS_RESTART_INTERVAL` of the last launch (`76`) — then the daemon calls it fatal and exits (`802-808`). It gets its own counter, `SYS_loader_process_count` (`common.c:108`), which the accept gate at `net_server.c:1175` never reads (`section_list_loader.c:796`, `808`) | [`loader::supervise`](src/loader.rs) restarts the task through the same rule, and the drain ends with the bounded wait of `main.c:538-595` — 10 s for an orderly exit and 5 s more before the abort (`main.c:75-76`) | The restarted task is a new `Loader` carrying the cursor the daemon started with, which is what the fork inherited in C: the point of the relaunch is to re-read the tables, not to resume mid-pass. The first death of a daemon's life always restarts, because the reference clock is zeroed (`net_server.c:645`) rather than unset. |

| `editor.c` re-splits only the data line an edit touched, then slides the display-pointer array | the same, per line ([`EditorData::recount_line`](src/editor.rs)) | the first port re-wrapped the **whole document** after every character, so a pasted article cost quadratically more work and pinned one CPU core while C stayed nearly idle |
| `srand((unsigned) time(NULL))` then `rand() % 3` inside every game of 猜拳 (`chicken.c:798-799`) | [`chicken::opponent`](src/chicken.rs) mixes the same one-second seed | glibc's additive-feedback generator is a property of libc, not of this game, and a port that replayed it would be a second libm to keep in step. The seed still changes once per second and still has three answers, so two guesses inside one second are still the same hand — which is the part the player sees. |
| The chicken record is read with `fscanf` of fourteen `%d` and one `%s` (`chicken.c:119-120`) | [`Chicken::parse`](src/chicken.rs) splits the line and reads each field with [`c_atoi`](src/config.rs) | the count C tested against `15` is the count reported here, and a field C leaves unread reads as `0` — the two agree on every line `save_chicken` and `create_a_egg` wrote |
| An edit into a document that already fills the [`MAX_EDITOR_DATA_LINES`](src/paths.rs) rows loses whatever needs a row the array has not got: the touched line is cut short with a `'\n'` glued to its last kept row (`editor.c:679-710`) and, for an edit further up, the row at the very end of the array is trimmed to one cell short (`693-706`) | same, at the cap | the first port refused the edit instead, so a full article accepted nothing more; a real edit there now silently truncates the tail exactly as C does. One case is not reproduced: deleting the last row of a full array leaves C counting one row more than the document has — a tail entry it no longer maintains, which paints blank where the port paints the row that is really there. The saved bytes agree either way. |
| `SO_REUSEADDR` **and** `SO_REUSEPORT` on every listening socket (`net_server.c:731-742`) | `SO_REUSEADDR` only ([`net::bind`](src/net.rs)) | the second option exists so several processes can bind one port and have the kernel split the connections between them; with `fork()` gone there is exactly one listener, so setting it would only turn "another `bbsd` is still running" from a refused bind into two daemons quietly sharing the port. A restart fails loudly instead. |
| A parent that counts its children in `SYS_child_process_count` and compares it to `BBS_max_client` on each accept (`net_server.c:1175`) | [`net::Gateway::reserve_total`](src/net.rs) compares the live task count to the limit the reload published | the first port sized a semaphore once at startup, which is the number the C process could never be: raise or lower `bbs_max_client` and the gate now moves on the next accept, as C's does. |
| `arg_usage()` prints the literal `bbsd` (`main.c:88-90`) | the same literal ([`daemon::PROG_NAME`](src/daemon.rs)) | `argv[0]` is what the shell typed, so a start through a path or a symlink would print a usage line the C server never prints; the server root still comes from `argv[0]`, as `main.c:230` has it. |
| A pending partial sequence is answered `KEY_TIMEOUT` on every call, and each answer re-stashes it with a fresh deadline (`io.c:1894-1910`), so a client that has already hung up is never seen while it is there | [`Terminal::read_key`](src/term/mod.rs#L344) drops the kept bytes and answers `KEY_NULL` when the transport reports end of stream | C's sequence would never expire, because the re-stash refreshes it on every call |
| `ssh_channel_poll` re-arms `sock_read_wait` before `epoll_wait` (`bbs_net.c:1157-1166`), because a libssh call such as `ssh_channel_write` may already have taken channel data out of the socket buffer | [`Outbound::read`](src/bbsnet.rs) awaits the channel's own message queue | russh's session task delivers inbound data to that queue itself, so there is no readiness flag to re-arm and no window in which data sits unread |
| `ESC [ H` and `ESC [ F` are in neither of C's two-byte tables (`io.c:1495-1611`), so they reach the editor as text and paint a star | [`key::decode`](src/term/key.rs) reads them as Home and End | xterm-style clients send exactly these bytes for those two keys |
| Keys that arrive in one batch share a paint pass and the last one's band wins: `Ctrl-Y` blanks the rows below it, the `Ctrl-K` behind it narrows the band to a single row (`editor.c:3109-3124`, the batched `continue` at `1884-1891`), and `Ctrl-W`/`Ctrl-X` (`1903-1906`) returns before the row just typed is drawn | [`View::cover_stale`](src/editor.rs) widens each band back over the rows the batch blanked, and an exit key waits for the paint pass it interrupted | the bytes were in the file all along; only the screen had lost them, and reopening the post brought them back |

### 10.2 C quirks we reproduced on purpose

The most dangerous thing in a port is fixing a bug "helpfully": the display and the data change, and the web
app disagrees with us. These behaviours are therefore reproduced verbatim and pinned by tests.

| Original behaviour | Where | Why it must not be "fixed" |
| --- | --- | --- |
| `ip_mask` **truncates the string at the first masked octet**, so an address with a fifth octet loses its tail | [`ipmask.rs`](src/ipmask.rs) | the throttle's `LIKE '202.38.64.%'` depends on exactly this expression |
| The username/password **format check issues no SQL at all**, so a malformed attempt is never logged | [`login.rs`](src/login.rs) | the web unlock feature counts those rows |
| A disabled account (`p_login = 0`) still has its login row **committed before** the rejection | same | otherwise the visit counters move |
| The EULA path updates neither visit counters nor the online list | same | same reason |
| `moveto` prints a negative coordinate with its sign, and with a negative row emits a bare `\r` | [`Terminal::moveto_signed`](src/term/mod.rs#L292) | menu cursors rely on it |
| `S_DEFAULT = 0x3` (list + experience) and **no post bit** | [`privilege.rs`](src/privilege.rs) | making new accounts "more convenient" would diverge from the web app |
| A station that **refuses** the connection is only reported when the ten-second budget runs out, and then as `连接超时！` | [`bbsnet::connect`](src/bbsnet.rs) | C's wait loop keeps spinning on a socket that is writable but unconnected, and the keys pressed while the bar runs are spent on the connect; failing fast would change both the screen and what reaches the station |
| The editors' **ten-line limit admits nine**: `split_data_lines` is a do/while, so the newline that closes the tenth line is counted as an eleventh line of its own | [`user_info_update.rs`](src/user_info_update.rs), [`text::split_data_lines`](src/text.rs) | counting the lines the way a reader does would accept texts C refuses with `长度超过限制 (10行)`, and the same counter decides what the profile page and the board lists fit on their screens |
| A delete ending exactly at the end of a data line keeps **the display row the cursor sat on** as a zero-width row: `editor_data_delete` re-splits that one line from the edited row, not from its head (`editor.c:924-940`) | [`EditorData::delete`](src/editor.rs) | re-wrapping from the head drops the row, the cursor's line then runs past the end of the document, and the next keystroke is located back onto row 0 — which types over the first line |
| The naming prompt **starts out holding `宝宝`** (`chicken.c:177`) and `get_data` counts that prefill as the beginning of the line (`screen.c:375-377`), so Enter alone names the chicken 宝宝 and a typed name rides on it: `宝宝` then `新鸡` is accepted as `宝宝新鸡` | [`chicken::create_a_egg`](src/chicken.rs) | the same buffer seeds the 改名字 prompt with the current name, so an editor that cleared the prefill would rename the chicken to something its owner never typed |
| `chictime` is **read and never assigned**: `show_chicken` (`chicken.c:221-231`) thins and dirties a chicken past 200 of them, and no line in `chicken.c` sets the field, so the starved-and-dirty coop C describes cannot happen | [`chicken::show_chicken`](src/chicken.rs) | it is a documented feature of the game that the code does not deliver; delivering it would be a design change, and the field is kept so the record still parses the same fourteen numbers |
| The site's text files are **split at 80 columns in the widest width measure when they are loaded** (`file_loader.c:85`, `STR_WIDTH_MODE_WIDEST` at `str_process.h:27`), so a wider client sees the help pages, `welcome.txt` and the active-board panel wrapped at 80, and a resize only redraws the pager around those same lines from the one that was on top (`screen.c:1035-1042`) | [`display_file`](src/screen.rs) pre-splits at `SCREEN_COLS` and pages the same offsets; only the frame follows the window | re-splitting per client width would change the page count and the line a reader resumes on, diverging from every help screen C ever showed; the article cache got its per-width buckets for exactly this reason, and these files did not |

That is the rule this table runs by: an entry leaves it only when the reference has already left, never because we
decided the C was wrong.

If any of these is ever repaired, it should be a coordinated change with the data and the web application —
never smuggled into a port.

---

## 11. Rules for working on this code

- **Four-space indent, and `cargo fmt` owns the rest.** Keep the tree passing `cargo fmt --check`; a hand-tidied
  block just fights the next format run.
- Every module header must state which C file and line ranges it ports, and carry a `# Deviations from C`
  section. **A port without both gets sent back.**
- C's constants (`BBS_max_section = 200`, `USERNAME_MAX_LEN = 12`, …) belong in `paths.rs`. No magic numbers.
- Tests that do not need the database are `#[test]` / `#[tokio::test]`. Anything touching the live DB is
  `#[ignore]` + an `LBBS_REF_*` environment variable.
- Need a `Session` in an offline test? Use [`session::offline_session()`](src/session.rs):
  it builds a detached pool that never opens a connection and issues no queries.
- Watch borrow conflicts when passing `&mut Session` around inside `async fn`.
  For example [`Session::display_file`](src/session.rs#L247)
  is recursive — the pager can ask to show help, which displays a file — so its future is boxed with
  `Pin<Box<dyn Future<...>>>`; a plain `async fn` cannot have a recursive return type.
- Before adding a SQL statement, read what C does around it, **especially where it commits**.
- Output is buffered in `Terminal` and only reaches the wire on `flush` (C's `iflush`). Reading a key always
  flushes first, so a prompt can never be swallowed. The buffer is not bounded to 8 KiB like C's, so a queue
  that fills up is not a state the port has: a slow client makes the write itself wait, and a broken one fails
  it, which is where the session notices the peer is gone (`io.c:877-885`).

### 11.1 The handful of types worth learning first

| Type | File | In one line |
| --- | --- | --- |
| `AppState` | `state.rs` | everything shared by all connections: the config and menu snapshots, the DB pool, the loaded data texts, the badword trie, and the resident `Board`, `Roster` and `OnlineList` |
| `Session` | `session.rs` | one connection: uid, username, privileges, peer address, current action, timestamps |
| `Terminal` | `term/mod.rs` | that connection's buffered input and output |
| `Config` / `DbConfig` | `config.rs` | the parsed `bbsd.conf` |
| `Db` | `db.rs` | the sqlx pool; `Clone` is cheap because it wraps an `Arc` |
| `UserPriv` | `privilege.rs` | a person's level, global privilege word, and per-board words |
| `MenuSet` / `MenuItem` / `Action` | `menu.rs` | a menu's items and which function a key press maps to |
| `Board` | `board.rs` | the sections, the append-only article arena, and the per-user article counters — the people themselves are `Roster` and `OnlineList`, held one level up |

---

## 12. FAQ and common traps

**Q: Why chase C's every detail? Wouldn't a clean rewrite be better?**
A: Because the database and files are shared **live** with the web application. A post that displays one column
off, a body that truncates differently, or privileges that suddenly widen — all of those are failed ports.
The original behaviour is the closest thing this project has to a specification.

**Q: Why is the interface still in Chinese?**
A: The text comes from `data/*.txt` and from string literals in the C source. There is no localisation layer in
the original, and the web side shows the same strings, so translating during a port would diverge from the data.

**Q: My test fails with "this functionality requires a Tokio context".**
A: `Db::detached(...)` can only be created inside a runtime. Make that test `#[tokio::test]`.

**Q: Wide characters render misaligned.**
A: C has a fixed-width (F) / variable-width (V) choice that changes the width arithmetic. Ask
[`Terminal::fixed_width`](src/term/mod.rs) — the choice lives on the connection's terminal, not on `Session` —
and pass its answer to `text::display_width` instead of taking the default.

**Q: The characters I type as my password appear on screen.**
A: They should not. A session opens by sending `IAC WILL ECHO, IAC WILL SGA`
([`screen::set_input_echo`](src/screen.rs)), which is what tells a
telnet client this side does the echoing; the `NOECHO` prompt then prints one `*` per character and erases them.
If the clear text comes back, the six negotiation bytes are missing from what the transport wrote — the mask
alone cannot hide what the client echoes itself.

**Q: I want to try this next to a web installation.**
A: Point `conf/bbsd.conf` at a **backup or test database**, and keep `db_password` in that file only (never
committed, never printed).

**Q: Where is an article's body?**
A: `var/articles/<cols>/<CID>`, one file per width bucket. `CID` is the column the `bbs` index row carries
(`UNIQUE KEY CID`) and the primary key of its `bbs_content` body — there is no `article` table. `<cols>` is
the largest of `ARTICLE_CACHE_WIDTHS` (80, 100, 120, 160, 200, 240) that is no wider than the reader's window,
so a classic 80-column terminal reads the 80 bucket, and a missing narrower file falls back to the 80-column one
with a log line. The port opens the file the
same way
([`cache::load_width`](src/cache.rs), called from
[`browse`](src/browse.rs)) and writes it from the loader
([`cache::generate_all`](src/cache.rs), called from
[`loader`](src/loader.rs)). A live guest read of a real post is covered
by section 6.2.

**Q: My script drives a session and the keys do nothing.**
A: `display_data` scrolls **one line** per `Enter`/`↓` and a whole page only per space/`PgDn`
(`screen.c:839-852, :867-881`), and a key it does not know prints nothing at all (`screen.c:944-946`) — so a fixed
`sleep`-and-send script reads a 40-line welcome page as a hang. Wait for the text you expect before sending the
next key, and page with space.

---

## 13. Plan from here

| Step | Work | Done when |
| --- | --- | --- |
| done | listeners: raw TCP + russh SSH, connection limits, the real `main.rs`, EULA hook-in | `bin/bbsd --foreground` accepts a connection on both ports (§7.3 — `cargo run` cannot, because the root it derives has no `conf/`) |
| done | live smoke test against the board database: guest login, menus, SSH auth, reload, log reopen | the session behaves like the C one on the same screens |
| done | browse features end to end: `list_section`, the article list, reading a post, `LOCATE_ARTICLE` | a menu key opens a board, and a live guest session reads a real post |
| done | write path: new/reply/edit/delete, the editor, index updates, cache generation, badwords on submit | unit-tested, and a live guest is refused before any SQL runs |
| done | the three `utils/bin` PHP generators as binaries: `gen_top`, `gen_section_menu`, `gen_ex_list` (§7.4) | their files match the PHP's byte for byte against the live database (§6.2) |
| next | one real post end to end against a **test** database, then the same reply/modify/delete | the web site shows what the Rust server wrote, with the header and cache files C would have produced |
| done | the menu actions left: the two profile editors (§6.1 item 28), and finding out what `M_FAVOR_SECTION` is — a menu filter, already ported | the top menu has no key that only logs |
| done | the two `libgame.so` entries `@RunMBEM` names: 电子小鸡 and the 糖糖 it spends (§6.1 item 29) | the chicken page, its nine actions and its death run against a record file, with no database write outside a money transaction |
| done | the C behaviours the first pass left out: the two connection limits read at each accept, the `-h`/`-C` command surface, `@RELOADCONF`, the load-path log lines, the menu clocks and the panel rotation (§6.1 items 30–34) | each of them has an offline test, and `bbsd -C` answers the six configure keys on column 24 |
| done | the client's window size: telnet `NAWS`, the SSH pty, `KEY_RESIZE` through the pager, the lists, the editor, the menus and the chicken, and the article cache's three width buckets (§6.1 item 35) | a session changes size under each of those screens and the next key acts where a C session's would; the 80-column cache files still match C's byte for byte (§6.2) |
| done | what the reference grew afterwards: the editor's `ESC F`/`ESC B`/`ESC R` colour assistant and the `ESC x` pair behind a bare `ESC` (§6.1 items 3 and 19), the `N`/`Y`/`S` tunnel column and the window size forwarded through whichever tunnel the station uses (§6.1 item 23), and a discarded control sequence that survives the read it started in | each of them answers to a key sequence in a test, and the editor's help text is the reference's own |
| done | what an invisible control sequence is: only a run closed by a final byte disappears, so `ESC[2J` no longer eats the text behind it and an `ESC[` that never closes eats nothing; a line of characters that cost no column is bounded by bytes, and a wide line of literal `ESC` bytes paints without a fixed buffer (§6.1 item 2) | the split, the filter and the width replay the reference's own `test_str_process.c` case for case, and a screen-width run of escapes loads, paints and saves whole |
| done | the editor keeping no blank rows under the text after the window changes size or the help page closes: the view scrolls up as far as the end of the text allows, and a text shorter than the grid is anchored at the top (§6.1 item 19) | growing a 40-row window back at the last line leaves that line on row 39, where `Down` refuses to step past the text instead of painting an empty row |
| last | a side-by-side comparison with C over the whole phase-1 surface | the same actions produce the same screen |

---

## 14. Further reading

- **The original C source**: `../lbbs/src/` and `../lbbs/include/` — the reference.
- [reference/schema.sql](reference/schema.sql) — the full database schema. **Start here when a table is confusing.**
- [reference/sql_inventory.md](reference/sql_inventory.md) — every statement the C server issues. **Start here when hunting for a missing port.**
- [tests/](tests) — the `#[cfg(test)]` blocks of every module, one `test_<module>.rs` per module that has tests (C keeps its tests the same way, in `tests/test_<name>.c`), plus the fixtures below.
- [tests/fixtures/](tests/fixtures) — sample article files and golden output captured from the C build.
- The header comment of each module — what it ports and how it deviates. **That is the detailed documentation.**

## 15. License

GPL-3.0-or-later, the same as the original LBBS.
Original author: Leaflet &lt;leaflet@leafok.com&gt; (Copyright (C) 2004-2026).
