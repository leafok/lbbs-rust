/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The site shuttle: the station list behind `@RunMBEM` and the relay that carries a session
//! through to the station picked from it.
//!
//! Ported from `src/bbs_net.c` — the constants at `50-83`, the station table and its reader at
//! `95-283`, `progress_bar` at `303-344`, `connect_timeout` at `346-379`, `bbsnet_connect` at
//! `482-1706`, `bbsnet_refresh` at `1708-1731`, `bbsnet_selchange` at `1733-1754`, and the
//! key loop of `bbs_net` at `1756-1862` — together with `exec_mbem`, the `@mod:` dispatcher
//! `menu.c:1332` reaches with the item's name (`src/menu_proc.c:70-138`, item
//! `conf/menu.conf:129`).
//!
//! The screen comes out of [`MenuSet::hand_built`] and [`MenuNav`], because C builds its
//! `MENU_SET` with `calloc` and then calls `display_menu`/`menu_control` on it like any other
//! menu; the rows below the frame are what the port adds.
//!
//! # Deviations from C
//!
//! * `configure.ac:113-115` turns `dlopen` on with `--enable-shared`, which is how the reference
//!   tree is configured (`config.h` answers `_ENABLE_SHARED 1`), so C looks the name after the
//!   `#` up as a symbol in the named `.so` and prints `dlerror`'s text when it is not there, or
//!   `加载库文件 [...] 失败!!` when the library itself will not load. The port has no dynamic
//!   loading, so it answers with the table the `#else` branch of `menu_proc.c:163-187` compiles to:
//!   the two names that branch knows, `bbs_net` here and `chicken_main` in [`crate::chicken`], and
//!   the `未知入口` line for anything else. With no `#` in the parameter, C hands a NULL `strstr`
//!   never found to `strcasecmp`; the port reports the empty entry name instead of crashing.
//! * The relay is one `tokio::select!` over the two reads instead of an `epoll`/`poll` round over
//!   three descriptors, so `stdout_write_wait` and the `O_NONBLOCK` toggling of `STDIN`/`STDOUT`
//!   (`bbs_net.c:712-746`) have no counterpart: output goes through [`Terminal`], which owns the buffer
//!   and the socket. A `sleep` arm stands in for `epoll_wait`'s 100 ms deadline (`1238`), so the
//!   500 ms resize debounce still elapses on a quiet link; a key typed during the connect wait is
//!   also looked at once per 100 ms round rather than the instant `poll` reports it. The rule C added in
//!   `922c0c5` for the case of a write that takes nothing — `io_write_peer_gone` (`io.h:166-178`),
//!   which keeps an SSH channel with a full window alive and ends a socket that writes nothing — has no
//!   counterpart for the same reason: a port write is an await that resumes when the peer drains, so
//!   the two cases never arrive as the same zero-length return.
//! * The resize forward picks its protocol by the station's tunnel flag (`bbs_net.c:1219` and `1221`): a
//!   Telnet station gets the NAWS subnegotiation, an SSH one the channel's window-change request,
//!   which C has to guard against a NULL channel because the flag and the transport are decided
//!   apart. The port asks which transport [`Outbound`] actually holds, so the two cannot disagree.
//! * `igetch(0)` answering `0` is C's "nothing to decode", which the port reports as
//!   [`key::KEY_RETRY`]; when it answers `0` because the client went away C spins in that
//!   `do … while`, and the port ends the connect instead.
//! * The SSH leg keeps C's ten-second budget and its messages but not its plumbing: libssh is put
//!   in non-blocking mode and each call is retried until it stops answering `SSH_AGAIN`, while
//!   russh is awaited once per stage ([`stage`]) with the progress bar running beside it. russh
//!   never reads the user's SSH configuration, which is what
//!   `SSH_OPTIONS_PROCESS_CONFIG = 0` asked libssh for, and the host-key list is russh's own
//!   default rather than `+ssh-ed25519,ecdsa-sha2-nistp256,ssh-rsa`.
//! * `var/known_hosts` is resolved under the server root; C gave libssh a path relative to the
//!   working directory. C asks `ssh_session_is_known_server` once the handshake is over and acts
//!   on its answer, while russh decides during the handshake, so a refused key ends the connect
//!   from inside [`ShuttleClient::check_server_key`] and the verdict travels out to be reported
//!   there. russh's own `check_known_hosts_path` calls a host whose recorded key has a different
//!   algorithm "unknown", which would add the new key; the port reads the recorded entries itself
//!   so `SSH_KNOWN_HOSTS_OTHER` is refused as C refuses it. `SSH_KNOWN_HOSTS_ERROR`, which C's
//!   `switch` has no arm for and so walks past into the password prompt, is refused too.
//! * Conversion runs through the session's UTF-8 rather than through two iconv descriptors:
//!   [`Terminal::read_raw`] hands over what the client sent already transcoded, and
//!   [`Terminal::print_bytes`] takes the station's output back in UTF-8 and lets [`Terminal`]
//!   transcode it for the client. What C drops (`//IGNORE`), the station's encoder replaces, and
//!   what C would copy through unchanged (`//TRANSLIT`, and any byte iconv rejects) becomes the
//!   replacement character. The `ESC`-plus-one-byte pass-through of `io_buf_conv` (`io.c:2071-2115`)
//!   is not needed: ANSI sequences are ASCII, and both charsets carry those through untouched.
//! * A station charset other than `UTF-8` or `GBK` takes C's `iconv_open() error` path.
//! * `load_bbsnet_conf`'s `-1` (two `calloc` failures) and `-3` (an exhausted item pool, which
//!   the loop bound already prevents) cannot happen; `-2`, the file not opening, is the only
//!   failure the port reports.
//! * Lines longer than `LINE_BUFFER_LEN` are read whole, where C's `fgets` would split them into
//!   two records and reject the tail half.
//! * `%-20s` pads by bytes, the port pads by display cells: they differ only for a host name
//!   containing characters wider than one cell.

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use encoding_rs::{Decoder, GBK};
use russh::keys::{PublicKey, PublicKeyOrCertificate, known_hosts};
use russh::{Channel, ChannelMsg, ChannelReadHalf, ChannelWriteHalf};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::browse;
use crate::menu::{MenuItem, MenuNav, MenuSet};
use crate::paths::{
    CHARSET_MAX_LEN, CONF_BBSNET, LINE_BUFFER_LEN, MAX_USER_IDLE_TIME, SCREEN_COLS, SSH_KNOWN_HOSTS,
};
use crate::screen::{self, Echo};
use crate::session::{self, Session};
use crate::term::key::{
    self, CR, KEY_DOWN, KEY_END, KEY_ESC, KEY_HOME, KEY_LEFT, KEY_NULL, KEY_PGDN, KEY_PGUP,
    KEY_RETRY, KEY_RIGHT, KEY_TIMEOUT, KEY_UP,
};
use crate::term::{Charset, KEY_RESIZE, RawRead, Terminal, telnet};

/// `MAXSTATION` (`:52`, v1.16): the number of stations the table, and so the menu, can hold.
pub const MAX_STATION: usize = 45;
/// `STATION_PER_LINE` (`:54`, v1.16): the columns of the grid, and how far the arrow keys step.
/// Cterm's menu-item width heuristic cannot separate more than the last item past column 40,
/// so the grid is three columns wide.
pub const STATION_PER_LINE: usize = 3;
/// `STATION_COL_SPACING` (`:55`, v1.16): spreads the three columns evenly over 80 columns.
const STATION_COL_SPACING: usize = 25;
/// `STATION_LETTER_COUNT` (`:56`, v1.16): `A`-`Z`, then lowercase letters for the rest.
const STATION_LETTER_COUNT: usize = 26;
/// The first row of the station grid depends on whether a second row can be filled
/// (`bbs_net.c:278-292`, v1.16): a full second row lets Cterm match the first row, otherwise a
/// blank row is kept above the first row.
fn station_row_base(count: usize) -> usize {
    if count >= 2 * STATION_PER_LINE { 4 } else { 5 }
}
/// `ORG_NAME_MAX_LEN` … `PORT_STR_MAX_LEN` (`57-60`), the field widths of the config file.
pub const ORG_NAME_MAX_LEN: usize = 40;
pub const SITE_NAME_MAX_LEN: usize = 40;
pub const HOSTNAME_MAX_LEN: usize = 253;
pub const PORT_STR_MAX_LEN: usize = 5;
/// `USERNAME_MAX_LEN` and `PASSWORD_MAX_LEN` (`61-62`): the remote login prompt's buffers.
/// They are `bbs_net`'s own constants, narrower in one case and wider in the other than the
/// site's [`crate::paths::USERNAME_MAX_LEN`].
pub const REMOTE_USERNAME_MAX_LEN: usize = 20;
pub const REMOTE_PASSWORD_MAX_LEN: usize = 20;
/// `REMOTE_CONNECT_TIMEOUT` (`63`): the budget every connect stage shares. The
/// `SSH_CONNECT_TIMEOUT` beside it is never read.
pub const REMOTE_CONNECT_TIMEOUT: u64 = 10;

/// `SSH_KEEPALIVE_INTERVAL_MS` (`bbs_net.c:65`): the interval of the outbound SSH session's
/// `keepalive@openssh.com` request. The local client's keepalives are consumed by the local
/// SSH server, so the remote side needs its own or the shuttle idles out.
pub const SSH_KEEPALIVE_INTERVAL_MS: i64 = 30 * 1000;

/// `bbsnet_ssh_keepalive_due` (`bbs_net.c:501-510`): whether enough monotonic time passed
/// since the last keepalive, advancing the mark when it did. A backward clock never fires.
pub fn ssh_keepalive_due(now_ms: i64, last_ms: &mut i64) -> bool {
    if now_ms - *last_ms < SSH_KEEPALIVE_INTERVAL_MS {
        return false;
    }
    *last_ms = now_ms;
    true
}
/// `PROGRESS_BAR_LEN` (`66`): the width of the bar between the rules.
pub const PROGRESS_BAR_LEN: usize = 30;

/// The name `load_bbsnet_conf` gives its one menu (`147`), and the only way back out of it is
/// the `Ctrl+C` the frame advertises.
pub const MENU_NAME: &str = "BBSNET";
/// What `user_online_update` is told while the shuttle is on screen (`576` and `1380`).
pub const ACTION: &str = "BBS_NET";

/// `MENU_CONF_DELIM` (`107`): the delimiters `strtok_r` splits a station line on.
const CONFIG_DELIM: [u8; 4] = [b' ', b'\t', b'\r', b'\n'];
/// `igetch(100)` in the key loop, and the `poll` timeout in the relay.
const POLL: Duration = Duration::from_millis(100);
/// `REMOTE_CONNECT_TIMEOUT * 1000`, the unit `connect_timeout` works in.
const CONNECT_BUDGET_MS: i64 = REMOTE_CONNECT_TIMEOUT as i64 * 1000;
/// `ssh_channel_request_pty_size`'s terminal name at `1016`; the size beside it is the visitor's
/// own window, read at `574`, not the site's 80×24 grid.
const PTY_TERM: &str = "xterm";
/// `RESIZE_DEBOUNCE_MS` (`66`): a burst of client window changes forwards only its final size.
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(500);

/// `struct _bbsnet_conf` (`97-105`), one line of `conf/bbsnet.conf`. The port keeps the port
/// number as the token C stored in it, because both the display and the lookup print or resolve
/// that string.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Station {
    pub org_name: String,
    pub site_name: String,
    pub host_name: String,
    pub port: String,
    /// `tunnel` from the config (`217-240`): how the station is reached.
    pub tunnel: Tunnel,
    pub charset: String,
}

/// `enum _bbs_net_tunnel_t` (`90-95`): the tunnel flag of one `conf/bbsnet.conf` line.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Tunnel {
    /// `N`/`n`: Telnet.
    #[default]
    Telnet,
    /// `Y`/`y`: SSH, from a Telnet or an SSH login alike.
    Ssh,
    /// `S`, uppercase only: SSH, and only for a session that itself came in over SSH.
    SshLocalOnly,
}

/// `MENU_ITEM *p_menu_item` as `load_bbsnet_conf` fills it (`256-274`): the grid position, the
/// one- or two-letter hot key, and the cyan initial in front of the station name.
fn station_item(id: usize, station: &Station, row_base: usize) -> MenuItem {
    let hotkey = hotkey_name(id);
    MenuItem {
        row: (row_base + id / STATION_PER_LINE) as i16,
        col: (5 + (id % STATION_PER_LINE) * STATION_COL_SPACING) as i16,
        action: id.to_string(),
        action_menu_id: None,
        action_cmd: None,
        submenu: false,
        priv_mask: 0,
        level: 0,
        name: hotkey.to_string(),
        text: format!("\x1b[1;36m{hotkey}.\x1b[m {}", station.site_name),
    }
}

/// `p_menu_item->name[0] = menu_item_id < STATION_LETTER_COUNT ? 'A' + … : 'a' + …` (`270-273`,
/// v1.16): `A`-`Z`, then `a`-`s` for the remaining stations.
fn hotkey_name(id: usize) -> char {
    if id < STATION_LETTER_COUNT {
        (b'A' + id as u8) as char
    } else {
        (b'a' + (id - STATION_LETTER_COUNT) as u8) as char
    }
}

/// `load_bbsnet_conf` (`113-290`): the stations to show, in file order. The `Err` is C's `-2`;
/// a line with anything wrong in it is skipped after its own message, exactly as C `continue`s
/// past it without spending a `menu_item_id`.
pub fn load_conf(root: &Path) -> io::Result<Vec<Station>> {
    let bytes = std::fs::read(root.join(CONF_BBSNET()))?;
    let mut stations = Vec::new();

    for (fin_line, line) in bytes.split(|b| *b == b'\n').enumerate() {
        let mut tokens = line
            .split(|b| CONFIG_DELIM.contains(b))
            .filter(|f| !f.is_empty());
        // `strtok_r` returns NULL for a blank line, which is the same as having no fields at all.
        let Some(org_name) = tokens.next() else {
            continue;
        };
        if org_name[0] == b'#' {
            continue;
        }
        let mut fields: [Option<&[u8]>; 6] = [Some(org_name), None, None, None, None, None];
        for slot in fields[1..].iter_mut() {
            *slot = tokens.next();
        }

        let text = |field: Option<&[u8]>, max: usize, name: &str| -> Option<String> {
            match field {
                // C tests the missing field and the over-long one in the same `if`, and so gives
                // them the same message.
                None => {
                    tracing::error!("Error {name} in BBSNET config line {}", fin_line + 1);
                    None
                }
                Some(value) if value.len() > max => {
                    tracing::error!("Error {name} in BBSNET config line {}", fin_line + 1);
                    None
                }
                Some(value) => Some(String::from_utf8_lossy(value).into_owned()),
            }
        };

        let Some(org_name) = text(Some(org_name), ORG_NAME_MAX_LEN, "org_name") else {
            continue;
        };
        let Some(site_name) = text(fields[1], SITE_NAME_MAX_LEN, "site_name") else {
            continue;
        };
        let Some(host_name) = text(fields[2], HOSTNAME_MAX_LEN, "host_name") else {
            continue;
        };
        let Some(port) = text(fields[3], PORT_STR_MAX_LEN, "port") else {
            continue;
        };
        // `strtol` with the whole token consumed, then the range check (`207-212`): the message
        // quotes the number either way, so `22x` is reported as `22` and `007` is kept as written
        // while resolving as seven.
        let (parsed, complete) = strtol_decimal(port.as_bytes());
        if !complete || parsed <= 0 || parsed > 65535 {
            tracing::error!(
                "Invalid port {parsed} in BBSNET config line {}",
                fin_line + 1
            );
            continue;
        }
        // `strlen(p) != 1` is its own error: the flag is a single letter. It is matched with
        // `strcmp`'s case, except that `S` is uppercase only, so a stray `s` in an old config
        // keeps meaning Telnet (`217-240`).
        let tunnel = match fields[4] {
            Some(flag) if flag.len() == 1 => match flag[0] {
                b'N' | b'n' => Tunnel::Telnet,
                b'Y' | b'y' => Tunnel::Ssh,
                b'S' => Tunnel::SshLocalOnly,
                // Older configs may hold any other character, which always meant Telnet
                other => {
                    tracing::error!(
                        "Invalid tunnel flag '{}' in BBSNET config line {}, Telnet is used",
                        other as char,
                        fin_line + 1
                    );
                    Tunnel::Telnet
                }
            },
            _ => {
                tracing::error!(
                    "Error tunnel (N/Y/S) in BBSNET config line {}",
                    fin_line + 1
                );
                continue;
            }
        };
        let Some(charset) = text(fields[5], CHARSET_MAX_LEN, "charset") else {
            continue;
        };

        stations.push(Station {
            org_name,
            site_name,
            host_name,
            port,
            tunnel,
            charset,
        });
        if stations.len() == MAX_STATION {
            break;
        }
    }

    Ok(stations)
}

/// `bbsnet_refresh` (`1881-1904`, v1.16): the frame the stations are drawn inside, now under
/// the standard title bar with the exit hint on the status row. Column 80 is where C puts the
/// right-hand border, one cell past the last column of the screen.
async fn refresh(term: &mut Terminal, session: &Session) {
    screen::clearscr(term);
    screen::show_top(
        term,
        "站点穿梭",
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );

    let rule = format!(" {} ", "-".repeat(SCREEN_COLS - 2));
    term.moveto(3, 1);
    term.print(&rule);
    for row in 4..19 {
        term.moveto(row, 1);
        term.print("|");
        term.moveto(row, SCREEN_COLS);
        term.print("|");
    }
    term.moveto(19, 1);
    term.print(&format!("|{}|", "-".repeat(SCREEN_COLS - 2)));
    term.moveto(22, 1);
    term.print(&rule);
    screen::show_bottom(
        term,
        " [\x1b[1;32mCtrl-C \x1b[33m退出]",
        &session.username,
        session.login_tm,
    );
    let _ = term.flush().await;
}

/// `bbsnet_selchange` (`1692-1713`): the two detail rows under the frame, which follow the
/// cursor rather than the key that was pressed.
async fn selchange(term: &mut Terminal, station: &Station, row: Option<i16>) {
    // The two rows are laid out before anything is written: the padding needs the display
    // width, which the terminal is only asked for read-only.
    let padded = |field: &str, cells: usize| -> String {
        let budget = cells as i64 - term.width(field.as_bytes(), true) as i64;
        " ".repeat(browse::padding(budget))
    };
    let justified = |field: &str, cells: usize| -> String {
        let used = term.width(field.as_bytes(), true);
        format!("{field}{}", " ".repeat(cells.saturating_sub(used)))
    };

    let detail = format!(
        "|\x1b[1m单位: \x1b[1;33m{}\x1b[m{}  站名: \x1b[1;33m{}\x1b[m{}  类型: \x1b[1;33m{}\x1b[m",
        station.org_name,
        padded(&station.org_name, 20),
        station.site_name,
        padded(&station.site_name, 20),
        if station.tunnel != Tunnel::Telnet {
            "SSH"
        } else {
            "Telnet"
        }
    );
    let target = format!(
        "|\x1b[1m连往: \x1b[1;33m{}\x1b[m  端口: \x1b[1;33m{}\x1b[m                 编码: \x1b[1;33m{}\x1b[m",
        justified(&station.host_name, 20),
        justified(&station.port, 5),
        station.charset
    );

    term.moveto(20, 1);
    term.clrtoeol();
    term.print(&detail);
    term.moveto(20, SCREEN_COLS);
    term.print("|");

    term.moveto(21, 1);
    term.clrtoeol();
    term.print(&target);
    term.moveto(21, SCREEN_COLS);
    term.print("|");
    // Cterm judges a menu by the cursor resting in columns 0..60, not at the info panel
    // (`bbs_net.c:1929-1934`, v1.16).
    if let Some(row) = row {
        term.moveto(row as usize, 1);
    }
    let _ = term.flush().await;
}

/// `progress_bar` (`341-382`): the percentage of the connect budget that has gone, between two
/// rules and centred inside them.
async fn progress_bar(term: &mut Terminal, percent: i64, len: usize) {
    let len = len.clamp(4, LINE_BUFFER_LEN - 3);
    let percent = percent.clamp(0, 100);
    let pos = len * percent as usize / 100;

    let rule = format!(" {} ", "-".repeat(len));
    let bar = format!(
        "{}{:>3}%{}",
        " ".repeat((len - 4) / 2),
        percent,
        " ".repeat((len - 4 + 1) / 2)
    );

    term.moveto(4, 1);
    term.print(&format!("{rule}\r\n"));
    term.print(&format!(
        "|\x1b[46m{}\x1b[44m{}\x1b[m|\r\n",
        &bar[..pos],
        &bar[pos..]
    ));
    term.print(&format!("{rule}\r\n"));
    let _ = term.flush().await;
}

/// The clock `connect_timeout` (`384-417`) reads, with the percentage it last painted.
struct Clock {
    begin: Instant,
    progress_last: i64,
}

impl Clock {
    fn start() -> Clock {
        Clock {
            begin: Instant::now(),
            progress_last: 0,
        }
    }

    /// `connect_timeout`: repaint when the percentage moves, and answer `true` once the budget
    /// is gone, which is when C shows `连接超时！` and waits for a key.
    async fn tick(&mut self, term: &mut Terminal) -> bool {
        let duration_ms = self.begin.elapsed().as_millis() as i64;
        if duration_ms >= CONNECT_BUDGET_MS {
            progress_bar(term, 100, PROGRESS_BAR_LEN).await;
            term.print("\x1b[1;31m连接超时！\x1b[m\r\n");
            screen::press_any_key(term).await;
            return true;
        }

        let progress = duration_ms * 100 / CONNECT_BUDGET_MS + 1;
        if progress != self.progress_last {
            self.progress_last = progress;
            progress_bar(term, progress, PROGRESS_BAR_LEN).await;
        }

        false
    }
}

/// What a connect stage answers: the value C's `ssh_*` call finally returns, or nothing because
/// the ten-second budget ran out first.
enum Stage<T> {
    Done(T),
    TimedOut,
}

/// C retries a non-blocking libssh call until it stops answering `SSH_AGAIN`, checking the bar
/// between tries (`954-1135`); the port awaits the stage once and keeps the bar moving beside it.
async fn stage<F: Future>(term: &mut Terminal, clock: &mut Clock, fut: F) -> Stage<F::Output> {
    tokio::pin!(fut);
    loop {
        tokio::select! {
            out = &mut fut => return Stage::Done(out),
            _ = tokio::time::sleep(POLL) => {
                if clock.tick(term).await {
                    return Stage::TimedOut;
                }
            }
        }
    }
}

/// `getaddrinfo(host, service, AF_INET)` (`637-642`, `687-698`): C's hints ask for IPv4 only,
/// so the first v4 answer is the address used.
async fn resolve_v4(host: &str, port: u16) -> io::Result<SocketAddr> {
    let mut addrs = tokio::net::lookup_host((host, port)).await?;
    addrs
        .find(|addr| addr.is_ipv4())
        .ok_or_else(|| io::Error::new(io::ErrorKind::AddrNotAvailable, "no IPv4 address"))
}

/// C's `hints.ai_family = AF_INET`, the `bind`/`connect` half of what `resolve_v4` already asked
/// the resolver for. `SockAddr` builds the `sockaddr_in` — including the BSD length byte that
/// Linux has no field for — on every platform, which is what this replaces.
fn v4_only(addr: SocketAddr) -> io::Result<SockAddr> {
    match addr {
        SocketAddr::V4(_) => Ok(SockAddr::from(addr)),
        SocketAddr::V6(_) => Err(io::Error::new(io::ErrorKind::AddrNotAvailable, "not IPv4")),
    }
}

/// Why the socket could not be prepared (`657-703`): the two `log_error` calls C makes for them
/// name the stage, so the port keeps them apart.
enum SocketError {
    Socket(io::Error),
    Bind(io::Error),
    NonBlocking(io::Error),
}

/// `socket`/`bind`/`fcntl(O_NONBLOCK)` (`657-703`), the socket left bound to the site's own
/// address so that the station sees the connection coming from where the session came in.
///
/// The handle is still unregistered when this returns: C's first loop retries `connect()` on it
/// before anything waits on the runtime, and `registered` moves it into the reactor afterwards.
/// `Socket` owns the descriptor throughout, which is what the paired `libc::close` calls on each
/// failure path used to do by hand.
fn bound_socket(local: SocketAddr) -> Result<Socket, SocketError> {
    let addr = v4_only(local).map_err(SocketError::Bind)?;
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP))
        .map_err(SocketError::Socket)?;
    if let Err(err) = sock.bind(&addr) {
        return Err(SocketError::Bind(err));
    }
    set_lowdelay(&sock);
    if let Err(err) = sock.set_nonblocking(true) {
        return Err(SocketError::NonBlocking(err));
    }
    Ok(sock)
}

/// The `poll(POLLOUT)` of C's second loop (`829-900`) waits through the runtime, which needs to
/// own the registration; `set_nonblocking` above is what lets it take the socket.
fn registered(sock: Socket) -> io::Result<TcpStream> {
    TcpStream::from_std(std::net::TcpStream::from(sock))
}

/// `connect()` in C's first loop (`798-815`): `Ok` is the connection completing at once, and
/// [`connect_pending`] decides whether a failure still means the loop should watch the socket.
fn connect_now(sock: &Socket, remote: SocketAddr) -> io::Result<()> {
    sock.connect(&v4_only(remote)?)
}

/// The `errno`s C's first loop reads as "the connect is still going": `EAGAIN`, `EALREADY` and
/// `EINPROGRESS`.
#[cfg(unix)]
const CONNECT_PENDING: [i32; 3] = [libc::EAGAIN, libc::EALREADY, libc::EINPROGRESS];

/// The same three as Winsock numbers — `WSAEWOULDBLOCK`, `WSAEINPROGRESS`, `WSAEALREADY`. A socket
/// failure on Windows carries the Winsock code from `WSAGetLastError`, not the CRT `errno` values
/// that `libc` re-exports there, which is why the `unix` list above cannot be reused.
#[cfg(windows)]
const CONNECT_PENDING: [i32; 3] = [10035, 10036, 10037];

#[cfg(not(any(unix, windows)))]
const CONNECT_PENDING: [i32; 0] = [];

/// Whether a failed `connect()` only means the answer has not come back yet.
///
/// This compares the OS error code rather than the `io::ErrorKind` because no kind covers C's
/// three: `ErrorKind` classifies `EINPROGRESS` as `InProgress`, leaves `EALREADY` uncategorised,
/// and Windows files all three under codes `ErrorKind::WouldBlock` does not stand for.
fn connect_pending(err: &io::Error) -> bool {
    err.raw_os_error()
        .is_some_and(|code| CONNECT_PENDING.contains(&code))
}

/// `netinet/in.h`'s low-delay bit of the ToS byte, spelled out because the value is the same on
/// every platform and `libc::IP_TOS` (3 on Darwin, 1 on Linux) is not it. `set_tos_v4` applies it
/// as the `IPPROTO_IP`/`IP_TOS` pair C uses.
const IPTOS_LOWDELAY: u32 = 0x10;

/// `setsockopt(IP_TOS, IPTOS_LOWDELAY)` (`907-911`): a failure is only worth the log line C
/// writes for it.
///
/// C sets it after the connect is confirmed. The option is per-socket and no traffic has been
/// sent by then on either path, so the only difference is that the SYN carries the bit too.
fn set_lowdelay(sock: &Socket) {
    if let Err(err) = sock.set_tos_v4(IPTOS_LOWDELAY) {
        tracing::error!("setsockopt IP_TOS={IPTOS_LOWDELAY} error ({err})");
    }
}

/// C's `do { ch = igetch(0); } while (ch == 0)` (`888-891`): look at the terminal without
/// waiting, and take again when the bytes read did not make a key.
async fn peek_key(term: &mut Terminal) -> u32 {
    loop {
        let ch = term.read_key(Duration::ZERO).await;
        if ch != KEY_RETRY {
            return ch;
        }
    }
}

/// `ssh_session_is_known_server`'s four answers (`908-931`), of which two refuse the station.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KeyVerdict {
    Accepted,
    /// C's `NOT_FOUND`/`UNKNOWN` fall-through: the key was recorded, and the log line says so.
    Learned,
    AddFailed,
    Changed,
}

fn decide_key(path: &Path, host: &str, port: u16, key: &PublicKey) -> KeyVerdict {
    let recorded = match known_hosts::known_host_keys_path(host, port, path) {
        Ok(recorded) => recorded,
        // A file this cannot read is no licence to believe whatever the station presents.
        Err(_) => return KeyVerdict::Changed,
    };
    if recorded.iter().any(|(_, known)| known == key) {
        return KeyVerdict::Accepted;
    }
    if recorded.is_empty() {
        return match known_hosts::learn_known_hosts_path(host, port, key, path) {
            Ok(()) => KeyVerdict::Learned,
            Err(_) => KeyVerdict::AddFailed,
        };
    }
    KeyVerdict::Changed
}

/// `ssh_options_set` plus the one question libssh is asked during the handshake (`939-949`):
/// the verdict travels out through the handler, because the key arrives mid-handshake and a
/// refusal ends it.
#[derive(Clone)]
struct ShuttleClient {
    known_hosts: PathBuf,
    host: String,
    port: u16,
    verdict: Arc<Mutex<Option<KeyVerdict>>>,
}

impl russh::client::Handler for ShuttleClient {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let verdict = decide_key(
            &self.known_hosts,
            &self.host,
            self.port,
            &server_key.public_key(),
        );
        let accepted = matches!(verdict, KeyVerdict::Accepted | KeyVerdict::Learned);
        *self.verdict.lock().unwrap() = Some(verdict);
        Ok(accepted)
    }
}

/// The station end of the relay: the socket C keeps as `sock`, or the libssh channel it keeps as
/// `outbound_channel`/`outbound_session`.
enum Outbound {
    Tcp(TcpStream),
    Ssh {
        /// russh's session task lives as long as its handle does, so the relay owns both halves
        /// of the channel and the handle beside them.
        handle: russh::client::Handle<ShuttleClient>,
        read: ChannelReadHalf,
        write: ChannelWriteHalf<russh::client::Msg>,
    },
}

impl Outbound {
    /// `read(sock)` or `ssh_channel_read_nonblocking(outbound_channel, …, 0)`: an empty answer is
    /// end of stream, which is C's `0` and its `SSH_EOF`.
    ///
    /// C also polls `ssh_channel_poll` before each `epoll_wait` (`bbs_net.c:1197-1215`, the wait at `:1274`) because a
    /// libssh call such as `ssh_channel_write` may already have taken channel data out of the
    /// socket buffer. `read.wait()` is the channel's own queue, so there is no readiness flag to
    /// re-arm and no window in which data sits there unread.
    async fn read(&mut self) -> io::Result<Vec<u8>> {
        match self {
            Outbound::Tcp(stream) => {
                let mut buf = vec![0u8; LINE_BUFFER_LEN];
                let n = stream.read(&mut buf).await?;
                buf.truncate(n);
                Ok(buf)
            }
            Outbound::Ssh { read, .. } => loop {
                match read.wait().await {
                    Some(ChannelMsg::Data { data }) => return Ok(data.to_vec()),
                    // `is_stderr` was 0, so libssh would not have returned it.
                    Some(ChannelMsg::ExtendedData { .. }) => continue,
                    Some(ChannelMsg::Eof) | Some(ChannelMsg::Close) | None => {
                        return Ok(Vec::new());
                    }
                    Some(_) => continue,
                }
            },
        }
    }

    /// `write(sock, …)` or `ssh_channel_write(outbound_channel, …)` (`1418-1470`): the failure ends
    /// the relay, and `b72a74d` put the queue length in the line — how much was still waiting is
    /// what tells a station that hung up from one that merely stopped draining. C's own `0`-length
    /// write branch (`1590-1603`) is what `write_all`/`data_bytes` already wait through here, so
    /// the peer-gone question the shared helper answers has no second place to be asked.
    async fn write(&mut self, data: &[u8]) -> io::Result<()> {
        match self {
            Outbound::Tcp(stream) => stream.write_all(data).await.map_err(|err| {
                tracing::error!("write(socket, pending={}) error ({err})", data.len());
                err
            }),
            Outbound::Ssh { write, .. } => write.data_bytes(data.to_vec()).await.map_err(|err| {
                tracing::error!(
                    "ssh_channel_write(remote, pending={}) error: {err}",
                    data.len()
                );
                io::Error::other(err)
            }),
        }
    }

    /// C's cleanup (`1783-1796`): `ssh_channel_send_eof`, `ssh_channel_close` and then
    /// `ssh_disconnect` on the session the channel belonged to.
    async fn shutdown(&mut self) {
        match self {
            Outbound::Tcp(stream) => {
                let _ = stream.shutdown().await;
            }
            Outbound::Ssh { handle, write, .. } => {
                let _ = write.eof().await;
                let _ = write.close().await;
                // `ssh_disconnect(session)` (`1641`) is libssh's own disconnect, whose reason
                // text this port does not reproduce: only the code is matched.
                let _ = handle
                    .disconnect(russh::Disconnect::ByApplication, "", "")
                    .await;
            }
        }
    }
}

/// The station half of the two `iconv_open` calls (`1072-1090`). C names the descriptor by the
/// session charset and the station's own spelling, with `//IGNORE` on the way out and
/// `//TRANSLIT` on the way in unless the two names match; the port has one implementation of each
/// direction, so only the two charsets it can actually convert are accepted.
fn station_charset(name: &str) -> Option<Charset> {
    match name.to_ascii_lowercase().as_str() {
        "utf-8" => Some(Charset::Utf8),
        "gbk" => Some(Charset::Gbk),
        _ => None,
    }
}

/// The two iconv descriptors of `1072-1090`, met in the middle: the session side is always UTF-8
/// here, so only the station's charset has to be converted to and from.
struct Codec {
    remote: Charset,
    /// GBK decodes with its own state, so a character split across reads is rejoined.
    gbk: Option<Decoder>,
}

impl Codec {
    fn to_remote(&self, utf8: &[u8]) -> Vec<u8> {
        match self.remote {
            Charset::Utf8 => utf8.to_vec(),
            Charset::Gbk => {
                let mapped = crate::term::legacy_gbk_bytes(utf8);
                GBK.encode(&String::from_utf8_lossy(&mapped)).0.into_owned()
            }
        }
    }

    fn to_local(&mut self, remote: &[u8]) -> Vec<u8> {
        match self.remote {
            Charset::Utf8 => remote.to_vec(),
            Charset::Gbk => {
                let decoder = self
                    .gbk
                    .get_or_insert_with(|| GBK.new_decoder_without_bom_handling());
                let mut text = String::new();
                let room = decoder
                    .max_utf8_buffer_length(remote.len())
                    .unwrap_or(remote.len() * 3);
                text.reserve(room);
                let _ = decoder.decode_to_string(remote, &mut text, false);
                text.into_bytes()
            }
        }
    }
}

/// `bbsnet_connect` (`482-1668`). `1` is a relay that ended, `0` a connect the user cancelled or
/// the station refused, and `-1` an error: the three answers C leaves in `ret`.
async fn connect(term: &mut Terminal, session: &mut Session, station: &Station) -> i32 {
    let ret = connect_inner(term, session, station).await;
    // `bbs_net.c:1817-1820` (v1.16): cleanup restores the default terminal attributes before
    // returning, because the remote site may have left an SGR colour active.
    term.print("\x1b[m");
    let _ = term.flush().await;
    ret
}

async fn connect_inner(term: &mut Terminal, session: &mut Session, station: &Station) -> i32 {
    if let Err(e) = session.online_update(Some(ACTION)).await {
        tracing::error!("user_online_update({ACTION}) error: {e}");
    }

    // `remote_user`/`remote_pass` (`632-633`): only an SSH station asks for them, and only while
    // this scope lives.
    let mut remote_user = String::new();
    let mut remote_pass = String::new();
    if station.tunnel != Tunnel::Telnet {
        screen::clearscr(term);
        // Only the `S` form refuses a Telnet session: with `Y`, the visitor may tunnel out over
        // SSH from a Telnet login, so the check C made against "any SSH station" now names the
        // one value that wants the stricter rule (`585-588`).
        if !session.is_ssh && station.tunnel == Tunnel::SshLocalOnly {
            term.moveto(1, 1);
            term.print("只有在以SSH方式登陆本站时，才能使用SSH站点穿梭。");
            screen::press_any_key(term).await;
            return 0;
        }

        term.moveto(1, 1);
        term.print(&format!(
            "\x1b[1;32m正在准备往 {} ({}:{}) 的SSH连接... \x1b[m\r\n",
            station.site_name, station.host_name, station.port
        ));
        term.print("请输入用户名: ");
        let Some(line) = screen::str_input(
            term,
            REMOTE_USERNAME_MAX_LEN + 1,
            Echo::On,
            MAX_USER_IDLE_TIME,
        )
        .await
        else {
            return -1;
        };
        remote_user = String::from_utf8_lossy(&line).into_owned();
        if remote_user.is_empty() {
            return 0;
        }

        term.moveto(3, 1);
        term.print("请输入密码: ");
        let Some(line) = screen::str_input(
            term,
            REMOTE_PASSWORD_MAX_LEN + 1,
            Echo::Off,
            MAX_USER_IDLE_TIME,
        )
        .await
        else {
            return -1;
        };
        remote_pass = String::from_utf8_lossy(&line).into_owned();
        if remote_pass.is_empty() {
            return 0;
        }
    }

    screen::clearscr(term);
    term.moveto(1, 1);
    term.print(&format!(
        "\x1b[1;32m正在测试往 {} ({}:{}) 的{}连接，请稍候... \x1b[m\r\n",
        station.site_name,
        station.host_name,
        station.port,
        if station.tunnel != Tunnel::Telnet {
            "SSH"
        } else {
            "Telnet"
        }
    ));
    term.print("\x1b[1;32m连接进行中，按\x1b[1;33mCtrl-C\x1b[1;32m中断。\x1b[m\r\n");
    progress_bar(term, 0, PROGRESS_BAR_LEN).await;
    let mut clock = Clock::start();

    let local = match resolve_v4(&session.config.bbs_address, 0).await {
        Ok(addr) => addr,
        Err(e) => {
            tracing::error!("getaddrinfo({}) error: {e}", session.config.bbs_address);
            return -1;
        }
    };
    let sock = match bound_socket(local) {
        Ok(sock) => sock,
        Err(SocketError::Socket(e)) => {
            tracing::error!("socket() error: {e}");
            return -1;
        }
        Err(SocketError::Bind(e)) => {
            tracing::error!("bind({local}) error: {e}");
            return -1;
        }
        Err(SocketError::NonBlocking(e)) => {
            tracing::error!("fcntl(F_SETFL) error: {e}");
            return -1;
        }
    };

    // `AI_NUMERICSERV` on the stored token, which is read the way `strtol` read it at load time:
    // a token that is not a number never reaches the resolver, as it never reaches the table.
    let (parsed, complete) = strtol_decimal(station.port.as_bytes());
    let remote = match (complete, u16::try_from(parsed)) {
        (true, Ok(port)) => resolve_v4(&station.host_name, port).await,
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a port number",
        )),
    };
    let remote = match remote {
        Ok(addr) => addr,
        Err(e) => {
            tracing::error!(
                "getaddrinfo({} {}) error: {e}",
                station.host_name,
                station.port
            );
            term.print("\x1b[1;31m查找主机名失败！\x1b[m\r\n");
            screen::press_any_key(term).await;
            return -1;
        }
    };

    let mut connected = false;
    while !session.state.is_exiting() {
        if clock.tick(term).await {
            break;
        }
        match connect_now(&sock, remote) {
            Ok(()) => {
                connected = true;
                break;
            }
            Err(e) if connect_pending(&e) => break,
            // `socket2` already restarts on `EINTR`, so this only fires where a retry is not
            // possible; C's loop just calls `connect()` again.
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                tracing::error!("connect(socket) error: {e}");
                term.print("\x1b[1;31m连接失败！\x1b[m\r\n");
                screen::press_any_key(term).await;
                return -1;
            }
        }
    }

    // C waits on the same descriptor in both loops; the runtime can only do the second one, so
    // the socket is registered once the `connect()` retries are done.
    let stream = match registered(sock) {
        Ok(stream) => stream,
        Err(e) => {
            tracing::error!("poll(socket) error: {e}");
            return -1;
        }
    };

    // C's second loop (`829-900`): the socket becomes writable when the answer arrives, and a
    // failed answer stays writable and unconnected until the budget runs out. `连接超时！` is what
    // C shows then, from `connect_timeout`, so the port keeps the same wait: `clock.tick` below
    // prints it and waits for a key. A failure only has to be remembered, because `take_error()`
    // clears `SO_ERROR` and the next round would otherwise answer `None` and mark the station
    // connected.
    let mut connect_failed = false;
    while !connected && !session.state.is_exiting() && !clock.tick(term).await {
        let ready = tokio::time::timeout(POLL, stream.writable()).await;
        match ready {
            // `getsockopt(SO_ERROR)` (`864-871`): what a non-blocking connect answered.
            Ok(Ok(())) => match stream.take_error() {
                Ok(None) if !connect_failed => connected = true,
                // The socket is writable after a refused connect, but it is not connected:
                // only a round that has seen no failure at all may set `connected`.
                Ok(None) => {}
                Ok(Some(err)) if !connect_pending(&err) => {
                    if !connect_failed {
                        connect_failed = true;
                        tracing::debug!("connect(socket) error: {err}");
                    }
                }
                Ok(Some(_)) => {}
                Err(e) => {
                    tracing::error!("getsockopt() error: {e}");
                    return -1;
                }
            },
            Ok(Err(e)) => {
                tracing::error!("poll(socket) error: {e}");
                return -1;
            }
            Err(_) => {}
        }

        let ch = peek_key(term).await;
        if ch == KEY_NULL {
            return 0;
        }
        if ch == key::ctrl(b'C') || ch == KEY_ESC {
            return 0;
        }

        // A failed socket is immediately writable, so without this the wait for the budget
        // would busy-loop the executor for up to ten seconds. A poll interval matches the
        // granularity of the progress bar and leaves Ctrl-C responsive.
        if connect_failed {
            tokio::time::sleep(POLL).await;
        }
    }
    if !connected {
        return -1;
    }

    // `getsockname` (`913-921`): the port the kernel chose for the bound socket.
    let bound = match stream.local_addr() {
        Ok(addr) => addr,
        Err(e) => {
            tracing::error!("getsockname() error: {e}");
            return -1;
        }
    };

    let mut outbound = if station.tunnel != Tunnel::Telnet {
        match ssh_setup(
            term,
            session,
            &mut clock,
            stream,
            station,
            remote,
            &remote_user,
            &remote_pass,
        )
        .await
        {
            Ok(outbound) => outbound,
            Err(code) => return code,
        }
    } else {
        Outbound::Tcp(stream)
    };

    // C wipes the credential buffers at `cleanup` (`1761-1762`); russh has its own copy of the
    // password by now, so nothing below reads these again.
    remote_user.clear();
    remote_pass.clear();

    term.print("\x1b[1;31m连接成功！\x1b[m\r\n");
    // `iflush()` here and everywhere in this file is the *output* flush (`io.c:713-961`): nothing
    // in C's shuttle ever discards typed input, so whatever was pressed while the bar was
    // running is still waiting to reach the station.
    let _ = term.flush().await;
    tracing::info!(
        "BBSNET connect to {}:{} from {}:{} by [{}]",
        remote.ip(),
        remote.port(),
        bound.ip(),
        bound.port(),
        session.username
    );

    let local_charset = term.charset();
    let Some(remote_charset) = station_charset(&station.charset) else {
        // The descriptor that fails first is the outbound one, and it is named with the
        // `//IGNORE` suffix unless the two charsets already match.
        let suffix = if local_charset.name().eq_ignore_ascii_case(&station.charset) {
            ""
        } else {
            "//IGNORE"
        };
        tracing::error!(
            "iconv_open({}->{}{}) error",
            local_charset.name(),
            station.charset,
            suffix
        );
        outbound.shutdown().await;
        return -1;
    };

    let begin = session::now();
    session.last_access_tm = begin;
    relay(term, session, &mut outbound, remote_charset).await;

    // C refreshes the access time before it measures the session, so a relay that ends on the
    // idle timeout does not also expire the user's own idle clock.
    session.last_access_tm = session::now();
    let used = session.last_access_tm - begin;
    tracing::info!(
        "BBSNET disconnect, {} days {} hours {} minutes {} seconds used",
        used / 86400,
        used % 86400 / 3600,
        used % 3600 / 60,
        used % 60
    );
    outbound.shutdown().await;

    1
}

/// `ssh_connect` through `ssh_channel_request_shell` (`930-1135`), each stage inside the same
/// budget as the TCP connect. The `Err` is the code `bbsnet_connect` answers with.
async fn ssh_setup(
    term: &mut Terminal,
    session: &Session,
    clock: &mut Clock,
    stream: TcpStream,
    station: &Station,
    remote: SocketAddr,
    remote_user: &str,
    remote_pass: &str,
) -> Result<Outbound, i32> {
    let verdict = Arc::new(Mutex::new(None));
    let handler = ShuttleClient {
        known_hosts: session.root.join(SSH_KNOWN_HOSTS()),
        host: station.host_name.clone(),
        port: remote.port(),
        verdict: verdict.clone(),
    };

    let mut handle = match stage(
        term,
        clock,
        russh::client::connect_stream(Arc::new(russh::client::Config::default()), stream, handler),
    )
    .await
    {
        Stage::Done(Ok(handle)) => handle,
        Stage::Done(Err(e)) => {
            // The handshake stops on a refused key, so the verdict has to be read before the
            // failure is reported: it says whether C's switch would have shown a message.
            let seen = *verdict.lock().unwrap();
            match seen {
                Some(KeyVerdict::AddFailed) => {
                    tracing::error!(
                        "ssh_session_update_known_hosts({}) error",
                        station.host_name
                    );
                    term.print("\x1b[1;31m无法添加服务器证书\x1b[m\r\n");
                    screen::press_any_key(term).await;
                }
                Some(KeyVerdict::Changed) => {
                    tracing::error!(
                        "ssh_session_is_known_server({}) error: changed",
                        station.host_name
                    );
                    term.print("\x1b[1;31m服务器证书已变更\x1b[m\r\n");
                    screen::press_any_key(term).await;
                }
                _ => tracing::error!("ssh_connect() error: {e}"),
            }
            return Err(-1);
        }
        Stage::TimedOut => return Err(-1),
    };

    let learned = *verdict.lock().unwrap() == Some(KeyVerdict::Learned);
    if learned {
        tracing::info!(
            "SSH key of ({}) is added into {}",
            station.host_name,
            SSH_KNOWN_HOSTS()
        );
    }

    let auth = stage(
        term,
        clock,
        handle.authenticate_password(remote_user, remote_pass),
    )
    .await;
    match auth {
        Stage::Done(Ok(result)) if result.success() => {}
        // `SSH_AUTH_DENIED` is C's `else` arm, so any other answer is treated as one.
        Stage::Done(Ok(result)) => {
            tracing::debug!("ssh_userauth_password() error: {result:?}");
            term.print("\x1b[1;31m身份验证失败！\x1b[m\r\n");
            screen::press_any_key(term).await;
            return Err(0);
        }
        Stage::Done(Err(e)) => {
            tracing::error!("ssh_userauth_password() error: {e}");
            return Err(-1);
        }
        Stage::TimedOut => return Err(-1),
    }

    let channel: Channel<russh::client::Msg> =
        match stage(term, clock, handle.channel_open_session()).await {
            Stage::Done(Ok(channel)) => channel,
            Stage::Done(Err(e)) => {
                tracing::error!("ssh_channel_open_session() error: {e}");
                return Err(-1);
            }
            Stage::TimedOut => return Err(-1),
        };

    // `1014-1025` asks for a pty the size of the visitor's own window, which `574` read
    // before the connect began; a client that never reported one keeps the 24×80 default.
    let (client_rows, client_cols) = term.screen().client_size();
    if let Stage::Done(Err(e)) = stage(
        term,
        clock,
        channel.request_pty(
            false,
            PTY_TERM,
            client_cols as u32,
            client_rows as u32,
            0,
            0,
            &[],
        ),
    )
    .await
    {
        tracing::error!("ssh_channel_request_pty() error: {e}");
        return Err(-1);
    }
    if let Stage::Done(Err(e)) = stage(term, clock, channel.request_shell(false)).await {
        tracing::error!("ssh_channel_request_shell() error: {e}");
        return Err(-1);
    }

    let (read, write) = channel.split();
    Ok(Outbound::Ssh {
        handle,
        read,
        write,
    })
}

/// `bbsnet_naws_payload` (`482-507`): width then height, both 16-bit big-endian.
fn naws_payload(rows: usize, cols: usize) -> [u8; 4] {
    let cols = cols as u16;
    let rows = rows as u16;
    [(cols >> 8) as u8, cols as u8, (rows >> 8) as u8, rows as u8]
}

/// `bbsnet_answer_naws` (`510-517`): `WILL NAWS` together with the window size, in one write.
fn naws_answer(rows: usize, cols: usize) -> [u8; 12] {
    let p = naws_payload(rows, cols);
    [
        telnet::IAC,
        telnet::WILL,
        telnet::OPT_NAWS,
        telnet::IAC,
        telnet::SB,
        telnet::OPT_NAWS,
        p[0],
        p[1],
        p[2],
        p[3],
        telnet::IAC,
        telnet::SE,
    ]
}

/// `bbsnet_report_naws` (`520-527`): the subnegotiation alone, once NAWS is in effect.
fn naws_report(rows: usize, cols: usize) -> [u8; 9] {
    let p = naws_payload(rows, cols);
    [
        telnet::IAC,
        telnet::SB,
        telnet::OPT_NAWS,
        p[0],
        p[1],
        p[2],
        p[3],
        telnet::IAC,
        telnet::SE,
    ]
}

/// `enum _bbsnet_telnet_state_t` (`77-85`), for the station's own command stream.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum RemoteState {
    #[default]
    Data,
    Iac,
    Option,
    Sb,
    SbIac,
}

/// `bbsnet_remote_filter` (`421-480`): drop the telnet command stream the station sends so the
/// charset conversion only sees text, and note the server's `DO NAWS` (`458-462`).
///
/// Unlike the client side's filter of `io_telnet_input_filter`, an escaped `0xff` is dropped like
/// any other two-byte command, because here everything that is not text is noise.
#[derive(Default)]
struct RemoteFilter {
    state: RemoteState,
    option_cmd: u8,
    /// `remote_naws_req` (`640`): the server asked for the window size. C never clears it, so
    /// neither does this.
    naws_requested: bool,
}

impl RemoteFilter {
    /// Filter `input` in place, returning the new length — C's `out_len`.
    fn filter(&mut self, input: &mut [u8]) -> usize {
        let mut out_len = 0;
        for i in 0..input.len() {
            let ch = input[i];
            match self.state {
                RemoteState::Data => {
                    if ch == telnet::IAC {
                        self.state = RemoteState::Iac;
                    } else {
                        input[out_len] = ch;
                        out_len += 1;
                    }
                }
                RemoteState::Iac => match ch {
                    telnet::WILL | telnet::WONT | telnet::DO | telnet::DONT => {
                        self.option_cmd = ch;
                        self.state = RemoteState::Option;
                    }
                    telnet::SB => self.state = RemoteState::Sb,
                    // Escaped 0xff or another two-byte command, neither is text.
                    _ => self.state = RemoteState::Data,
                },
                RemoteState::Option => {
                    if self.option_cmd == telnet::DO && ch == telnet::OPT_NAWS {
                        self.naws_requested = true;
                    }
                    self.state = RemoteState::Data;
                }
                RemoteState::Sb => {
                    if ch == telnet::IAC {
                        self.state = RemoteState::SbIac;
                    }
                }
                RemoteState::SbIac => {
                    self.state = if ch == telnet::SE {
                        RemoteState::Data
                    } else {
                        RemoteState::Sb
                    };
                }
            }
        }
        out_len
    }
}

/// The `epoll`/`poll` round of `1124-1607`, reduced to the two reads it waits on plus a 100 ms
/// tick standing in for `epoll_wait`'s timeout. Everything that ends the round early ends it the
/// way C's `break` does: as a normal disconnect.
async fn relay(
    term: &mut Terminal,
    session: &mut Session,
    outbound: &mut Outbound,
    remote_charset: Charset,
) {
    let mut codec = Codec {
        remote: remote_charset,
        gbk: None,
    };
    // `638-646`: the station's telnet state and the resize forwarding state.
    let mut filter = RemoteFilter::default();
    let ssh_station = matches!(outbound, Outbound::Ssh { .. });
    let mut remote_naws = false;
    let mut size_changed = false;
    let mut resize_tm = Instant::now();
    let mono_base = Instant::now();
    let mut keepalive_tm = mono_base.elapsed().as_millis() as i64;

    loop {
        if session.state.is_exiting() {
            break;
        }

        // `1156-1164`: what the local telnet filter made of the client's NAWS becomes the new
        // client size, and every change refreshes the debounce timer.
        if term.screen().take() {
            size_changed = true;
            resize_tm = Instant::now();
        }
        let (client_rows, client_cols) = term.screen().client_size();

        if !ssh_station {
            if filter.naws_requested && !remote_naws {
                // `1170-1177`: the answer to `DO NAWS` carries the size itself.
                if outbound
                    .write(&naws_answer(client_rows, client_cols))
                    .await
                    .is_ok()
                {
                    remote_naws = true;
                    size_changed = false;
                }
            } else if remote_naws && size_changed && resize_tm.elapsed() >= RESIZE_DEBOUNCE {
                if outbound
                    .write(&naws_report(client_rows, client_cols))
                    .await
                    .is_ok()
                {
                    size_changed = false;
                }
            }
        } else if size_changed
            && resize_tm.elapsed() >= RESIZE_DEBOUNCE
            && let Outbound::Ssh { write, .. } = outbound
            && write
                .window_change(client_cols as u32, client_rows as u32, 0, 0)
                .await
                .is_ok()
        {
            // `1187-1201`: a window-change request for the station's pty.
            size_changed = false;
        }

        // `bbs_net.c:1266-1271`: the client's keepalives end at the local SSH server, so the
        // outbound SSH session sends its own every 30 s while idle. russh's
        // `send_keepalive` issues the request directly; libssh's completed-request state quirk
        // that needed two `ssh_send_keepalive` calls has no counterpart.
        //
        // `bbs_net.c:1391-1396` (v1.16): when the session-level keepalive traffic wakes the
        // outbound SSH socket but yields no channel data, C appends a NUL NO-OP to the remote
        // channel and refreshes `BBS_last_access_tm`, keeping an idle shuttle from being timed
        // out. russh consumes session-level packets inside its own task, so the port performs
        // the same NO-OP and access-time refresh on each keepalive tick.
        if ssh_station
            && ssh_keepalive_due(mono_base.elapsed().as_millis() as i64, &mut keepalive_tm)
        {
            if let Outbound::Ssh { handle, .. } = outbound {
                let _ = handle.send_keepalive(false).await;
            }
            let _ = outbound.write(&[0]).await;
            session.last_access_tm = session::now();
        }

        let local = term.read_raw(POLL);
        let remote = outbound.read();
        tokio::select! {
            bytes = local => match bytes {
                RawRead::Closed => break,
                RawRead::Idle => {
                    if session::now() - session.last_access_tm
                        >= MAX_USER_IDLE_TIME as i64
                    {
                        tracing::debug!("User input timeout");
                        break;
                    }
                }
                RawRead::Bytes(bytes) => {
                    session.last_access_tm = session::now();
                    if let Err(e) = session.online_update(Some(ACTION)).await {
                        tracing::error!("user_online_update({ACTION}) error: {e}");
                    }
                    if outbound.write(&codec.to_remote(&bytes)).await.is_err() {
                        break;
                    }
                }
            },
            bytes = remote => match bytes {
                Ok(bytes) if !bytes.is_empty() => {
                    let mut text = bytes;
                    if !ssh_station {
                        // `1499-1505`: the station's telnet commands stay out of the charset
                        // conversion.
                        let kept = filter.filter(&mut text);
                        text.truncate(kept);
                    }
                    let wire = codec.to_local(&text);
                    term.print_bytes(&wire);
                    if let Err(err) = term.flush().await {
                        // `1741-1769`: the client stopped taking the relay. C picks the name of
                        // the failed call by transport and quotes libssh's reason text; the port's
                        // client half is one pipe either way, so the pending count is what is left
                        // to say.
                        tracing::error!("write(STDOUT, pending={}) error ({err})", wire.len());
                        break;
                    }
                }
                // `read(sock)` answering `0`, or `SSH_EOF`: the station hung up.
                _ => break,
            },
            // C's `epoll_wait(epollfd, events, MAX_EVENTS, 100)` (`1204`): the round has a
            // deadline even with no traffic, which is what lets the resize debounce elapse.
            _ = tokio::time::sleep(POLL) => {}
        }
    }
}

/// `Ctrl('C')`, the other key C cancels the menu with.
const CTRL_C: u32 = key::ctrl(b'C');

/// `strtol(p, &endptr, 10)` (`207`): the sign and the run of digits are the value, and the
/// answer says whether anything else was left behind. glibc saturates a token too big for a
/// `long`, which the range check then rejects.
fn strtol_decimal(token: &[u8]) -> (i64, bool) {
    let signed = matches!(token.first(), Some(b'+') | Some(b'-'));
    let negative = token.first() == Some(&b'-');
    let digits = &token[if signed { 1 } else { 0 }..];

    let mut value: i64 = 0;
    let mut used = 0;
    for &c in digits {
        if !c.is_ascii_digit() {
            break;
        }
        let digit = i64::from(c - b'0');
        value = if negative {
            value.saturating_mul(10).saturating_sub(digit)
        } else {
            value.saturating_mul(10).saturating_add(digit)
        };
        used += 1;
    }

    (value, used == digits.len())
}

/// `bbs_net` (`1718-1824`): the station grid, and the keys that move through it.
pub async fn bbs_net(term: &mut Terminal, session: &mut Session) -> i32 {
    // `396545e`: the WebSocket transport reads and writes through the same terminal queue as
    // telnet, so the shuttle works there too.

    let stations = match load_conf(&session.root) {
        Ok(stations) => stations,
        Err(e) => {
            screen::clearscr(term);
            term.moveto(1, 1);
            term.print("加载穿梭配置失败！");
            screen::press_any_key(term).await;
            tracing::error!("load_bbsnet_conf({}) error: {e}", CONF_BBSNET());
            return -1;
        }
    };
    let row_base = station_row_base(stations.len());
    let items: Vec<MenuItem> = stations
        .iter()
        .enumerate()
        .map(|(id, station)| station_item(id, station, row_base))
        .collect();
    let set = MenuSet::hand_built(MENU_NAME, items);
    let mut nav = MenuNav::new(&set);

    let chosen = |id: usize| -> Station {
        // `bbsnet_conf[menu_item_pos[0]]`: an empty table still has the zeroed entry C would use.
        stations.get(id).cloned().unwrap_or_default()
    };

    refresh(term, session).await;
    nav.draw(term, session).await;
    selchange(
        term,
        &chosen(nav.cursor()),
        nav.current_item().map(|item| item.row),
    )
    .await;

    while !session.state.is_exiting() {
        let ch = term.read_key(POLL).await;

        if ch != KEY_NULL && ch != KEY_TIMEOUT {
            session.last_access_tm = session::now();
        }

        match ch {
            KEY_NULL => {
                tracing::debug!("KEY_NULL");
                break;
            }
            KEY_TIMEOUT => {
                if session::now() - session.last_access_tm >= MAX_USER_IDLE_TIME as i64 {
                    tracing::debug!("User input timeout");
                    break;
                }
                continue;
            }
            // `1756-1764`: a window change repaints the fixed 80-column frame at the new grid.
            KEY_RESIZE => {
                if screen::screen_wait_min_size(term).await < 0 {
                    break;
                }
                refresh(term, session).await;
                nav.draw(term, session).await;
                selchange(
                    term,
                    &chosen(nav.cursor()),
                    nav.current_item().map(|item| item.row),
                )
                .await;
            }
            KEY_ESC | CTRL_C => break,
            CR => {
                if connect(term, session, &chosen(nav.cursor())).await < 0 {
                    tracing::debug!("bbsnet_connect() error");
                }
                // C clears the screen twice here: once to throw the relay's output away, and
                // once again inside the frame it redraws.
                screen::clearscr(term);
                let _ = term.flush().await;
                refresh(term, session).await;
                nav.draw(term, session).await;
                selchange(
                    term,
                    &chosen(nav.cursor()),
                    nav.current_item().map(|item| item.row),
                )
                .await;
            }
            KEY_UP | KEY_DOWN => {
                let step = if ch == KEY_UP {
                    key::KEY_UP
                } else {
                    key::KEY_DOWN
                };
                // The grid is four stations wide, so an arrow key walks a whole row.
                for _ in 0..STATION_PER_LINE {
                    nav.control(term, session, step).await;
                }
                selchange(
                    term,
                    &chosen(nav.cursor()),
                    nav.current_item().map(|item| item.row),
                )
                .await;
            }
            KEY_LEFT | KEY_RIGHT => {
                let step = if ch == KEY_LEFT {
                    key::KEY_UP
                } else {
                    key::KEY_DOWN
                };
                nav.control(term, session, step).await;
                selchange(
                    term,
                    &chosen(nav.cursor()),
                    nav.current_item().map(|item| item.row),
                )
                .await;
            }
            KEY_HOME | KEY_PGUP => {
                nav.control(term, session, key::KEY_PGUP).await;
                selchange(
                    term,
                    &chosen(nav.cursor()),
                    nav.current_item().map(|item| item.row),
                )
                .await;
            }
            KEY_END | KEY_PGDN => {
                nav.control(term, session, key::KEY_PGDN).await;
                selchange(
                    term,
                    &chosen(nav.cursor()),
                    nav.current_item().map(|item| item.row),
                )
                .await;
            }
            _ => {
                nav.control(term, session, ch).await;
                selchange(
                    term,
                    &chosen(nav.cursor()),
                    nav.current_item().map(|item| item.row),
                )
                .await;
            }
        }
    }

    0
}

/// `exec_mbem`'s entry table (`menu_proc.c:108-176`), matched statically where C asks `dlsym`: the
/// parameter is the menu item's name, `N@mod:lib/libbbs.so#bbs_net` for the shuttle (`conf/menu.conf:129`) and
/// `C@mod:game/so/libgame.so#chicken_main` for the chicken (`conf/menu.conf:238`), and only the part after the
/// first `#` is looked at.
pub async fn exec_mbem(term: &mut Terminal, session: &mut Session, param: &str) {
    let Some((_, rest)) = param.split_once("@mod:") else {
        return;
    };
    // C looks for the first `#` after `@mod:` and compares everything past it.
    let entry = match rest.split_once('#') {
        Some((_, entry)) => entry,
        // C passes the NULL `strstr` never found to `strcasecmp`.
        None => "",
    };

    if entry.eq_ignore_ascii_case("bbs_net") {
        bbs_net(term, session).await;
        return;
    }
    if entry.eq_ignore_ascii_case("chicken_main") {
        crate::chicken::chicken_main(term, session).await;
        return;
    }

    screen::clearscr(term);
    term.print(&format!("未知入口 [{entry}] !!\r\n"));
    screen::press_any_key(term).await;
}

#[cfg(test)]
#[path = "../tests/test_bbsnet.rs"]
mod tests;
