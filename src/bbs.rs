/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
//! The body of one interactive session, ported from `src/bbs_main.c`.
//!
//! C runs this in a forked child that inherits the daemon's read-only shared memory, so the
//! whole session is a straight-line program: charset, welcome, login, [`bbs_center`], logout.
//! Here it is one task per connection, which changes two things and nothing else:
//!
//! * The per-child `static`s of `show_active_board()` become [`ActiveBoard`], owned by
//!   [`bbs_center`]. Two sessions therefore scroll their own copy of the panel, which is what
//!   two children did.
//! * The signal handlers of `bbs_main()` disappear. `SIGUSR1` was the parent's order to reopen
//!   the logs and `SIGHUP` in a child only kept it alive across a reload; a task sharing one
//!   [`crate::log::LogSink`] needs neither. Exiting is
//!   [`crate::state::AppState::is_exiting`], which the key loop polls the way
//!   `while (!SYS_server_exit && loop)` did.
//!
//! The menu tree is taken once, at [`bbs_center`], and held for the session — the same
//! snapshot a child attached to at `fork`. A reload reaches the next connection.

use std::pin::Pin;
use std::time::Duration;

use chrono::TimeZone;

use crate::backend::BackendFeature;
use crate::bbsnet;
use crate::browse;
use crate::data_file_mgr;
use crate::favorlist;
use crate::friendlist;
use crate::login::{self, Login};
use crate::mail;
use crate::menu::{Action, Draw, MenuFlow, MenuNav, MenuReturn};
use crate::paths::{
    DATA_ACTIVE_BOARD, DATA_ARTICLE_HELP, DATA_COPYRIGHT, DATA_EULA, DATA_LICENSE, DATA_VERSION,
    DATA_WELCOME, MAX_USER_COUNT, MAX_USER_IDLE_TIME, VAR_BBS_TOP,
};
use crate::phpbb;
use crate::screen;
use crate::session::{self, Session};
use crate::term::Charset;
use crate::term::KEY_RESIZE;
use crate::term::Terminal;
use crate::term::key::{CR, KEY_NULL, KEY_TIMEOUT};
use crate::user_info_update;
use crate::userinfo;
use crate::userlist;

/// `ACTIVE_BOARD_HEIGHT` (`screen.c:37`): the rows of `data/active_board.txt` the
/// center menu keeps open below the header.
pub const ACTIVE_BOARD_HEIGHT: usize = 8;

/// `bbs_center`'s `igetch(100)`: a tenth of a second, the resolution of the panel refresh.
pub const MENU_KEY_TIMEOUT: Duration = Duration::from_millis(100);

/// `BBS_max_user_idle_time` in the loop's own units: the seconds a keyless session may idle.
const IDLE_LIMIT: i64 = MAX_USER_IDLE_TIME as i64;

/// The letters the two prompts accept, uppercase because the C switch ran `toupper` first.
const KEY_UPPER_U: u32 = b'U' as u32;
const KEY_UPPER_G: u32 = b'G' as u32;
const KEY_UPPER_V: u32 = b'V' as u32;
const KEY_UPPER_F: u32 = b'F' as u32;
const KEY_UPPER_Y: u32 = b'Y' as u32;

/// The `toupper()` of the C switch: only the ASCII letters take part in the two prompts.
fn toupper(key: u32) -> u32 {
    if ((b'a' as u32)..=(b'z' as u32)).contains(&key) {
        key - (b'a' - b'A') as u32
    } else {
        key
    }
}

/// `bbs_info` (`bbs_main.c:58-64`).
pub async fn bbs_info(term: &mut Terminal, session: &Session) {
    term.print(&format!(
        "\r\n欢迎光临 \x1b[1;33m{} \x1b[32m[{}] \x1b[37m({})\x1b[m\r\n",
        session.config.bbs_name,
        session.config.bbs_server,
        crate::daemon::app_info()
    ));
    let _ = term.flush().await;
}

/// `bbs_welcome` (`bbs_main.c:66-113`): the logo file, then the counts line.
///
/// The online list is the loader's snapshot, which does not contain this connection yet; the
/// `+1` for the caller and the conditional `+1` of the anonymous count are C's.
pub async fn bbs_welcome(term: &mut Terminal, session: &mut Session) {
    let (online, anonymous) = session.state.online().counts();
    let online = online + anonymous + 1;
    let anonymous = anonymous + i32::from(session.is_anonymous());
    let total = session.state.roster().count();
    let login_count = session.state.login_count();
    let (max_client, _) = session.state.limits();

    session.display_file(term, DATA_WELCOME(), 2).await;

    term.print(&format!(
        "\r\x1b[1;35m欢迎光临\x1b[33m 【 {} 】 \x1b[35mBBS\r\n\
         \x1b[32m目前上站人数 [\x1b[36m{}/{}\x1b[32m] \
         匿名游客[\x1b[36m{}\x1b[32m] \
         注册用户数[\x1b[36m{}/{}\x1b[32m]\r\n\
         从 [\x1b[36m{}\x1b[32m] 起，累计访问人次: [\x1b[36m{}\x1b[32m]\x1b[m\r\n",
        session.config.bbs_name,
        online,
        max_client,
        anonymous,
        total,
        MAX_USER_COUNT,
        session.config.start_dt,
        login_count,
    ));
    let _ = term.flush().await;
}

/// `bbs_charset_select` (`bbs_main.c:257-334`): five seconds for the charset, five for the
/// wide-character rule. A timeout, Enter or the default letter leaves UTF-8 variable-width in
/// place, exactly as C's `break` out of the two loops did. A resize parks on the
/// too-small page if needed (`bbs_main.c:272-278`, `267-273`) and then reissues the prompt.
///
/// `false` is C's `-1`: the pipe broke or the daemon is stopping, and the session must not
/// continue into a login prompt nobody will read.
pub async fn bbs_charset_select(term: &mut Terminal) -> bool {
    const CHARSET_PROMPT: &str = "\rChoose character set in 5 seconds, (U)UTF-8, (G)GBK [U]: ";
    const WIDTH_PROMPT: &str = "\r请在5秒内选择宽字符显示规则, (V)变宽, (F)定宽? [V]: ";

    loop {
        match toupper(screen::press_any_key_ex(term, CHARSET_PROMPT, 5).await) {
            KEY_NULL => return false,
            KEY_RESIZE => {
                if screen::screen_wait_min_size(term).await < 0 {
                    return false;
                }
                screen::clearscr(term);
                continue;
            }
            KEY_TIMEOUT | CR | KEY_UPPER_U => break,
            KEY_UPPER_G => {
                term.set_charset(Charset::Gbk);
                break;
            }
            _ => continue,
        }
    }

    loop {
        match toupper(screen::press_any_key_ex(term, WIDTH_PROMPT, 5).await) {
            KEY_NULL => return false,
            KEY_RESIZE => {
                if screen::screen_wait_min_size(term).await < 0 {
                    return false;
                }
                screen::clearscr(term);
                continue;
            }
            KEY_TIMEOUT | CR | KEY_UPPER_V => {
                term.set_fixed_width(false);
                break;
            }
            KEY_UPPER_F => {
                term.set_fixed_width(true);
                break;
            }
            _ => continue,
        }
    }

    true
}

/// The rotating panel `show_active_board()` keeps in `static`s.
#[derive(Default)]
pub struct ActiveBoard {
    /// `p_data` + `p_line_offsets`: the preloaded file, split into rows.
    lines: Vec<String>,
    /// `line_current`.
    current: usize,
    /// `line_last`: the row the next ten-second tick continues from.
    last: usize,
    /// `t_last_show`.
    last_show: i64,
}

impl ActiveBoard {
    /// `get_file_shm_readonly(DATA_ACTIVE_BOARD)`, from the published table — so the panel a
    /// session sees is the one that was current when its task started, as in a forked child.
    ///
    /// `None` covers both C failures: the file missing from `data/`, which makes
    /// `show_active_board()` return `KEY_NULL`, and an empty file.
    pub fn load(session: &Session, fixed: bool) -> Option<ActiveBoard> {
        // `display_file_name` (`screen.c:1063-1075`): a variable-width client is shown the `.eaw`
        // sibling when one was installed.
        let mut name = DATA_ACTIVE_BOARD().to_string();
        if !fixed {
            let variant = format!(
                "{}{}",
                DATA_ACTIVE_BOARD(),
                crate::paths::FILE_VARIANT_SUFFIX
            );
            if session.state.data_file(&variant).is_some() {
                name = variant;
            }
        }
        let data = session.state.data_file(&name)?;
        let mut lines: Vec<String> = String::from_utf8_lossy(&data)
            .split('\n')
            .map(|line| line.trim_end_matches('\r').to_string())
            .collect();
        while lines.last().is_some_and(|last| last.is_empty()) {
            lines.pop();
        }
        if lines.is_empty() {
            return None;
        }
        Some(ActiveBoard::default().with_lines(lines))
    }

    fn with_lines(mut self, lines: Vec<String>) -> Self {
        self.lines = lines;
        self
    }

    /// `show_active_board` (`screen.c:1292-1356`). The return is the original's `KEY_NULL` for
    /// a file it could not map, which its caller ignores.
    pub fn show(&mut self, term: &mut Terminal) {
        if self.lines.is_empty() {
            return;
        }

        let at = session::now();
        if at - self.last_show >= 10 {
            self.last = self.current;
            self.last_show = at;
        } else {
            self.current = self.last;
        }

        screen::clrline(term, 2, 2 + ACTIVE_BOARD_HEIGHT);

        // One line per row, then wrap — which is why a file shorter than the panel leaves the
        // remaining rows cleared and stops the rotation early, as C's `break` did.
        for row in 0..ACTIVE_BOARD_HEIGHT {
            let Some(line) = self.lines.get(self.current) else {
                break;
            };
            term.moveto(3 + row, 0);
            term.print(line);
            self.current += 1;
            if self.current >= self.lines.len() {
                self.current = 0;
                break;
            }
        }
    }
}

/// `bbs_main.c:189`'s `time(NULL) - t_last_action >= 10`: the gap between two panel rotations.
const PANEL_TICK_SECS: i64 = 10;

/// `bbs_menu.choose_step == 0 && time(NULL) - t_last_action >= 10`. The rotation belongs to the
/// root menu alone — [`MenuNav::depth`] is 0 there and 1 as soon as a submenu is open — so a user
/// reading a board list never has the rows under the menu repainted.
fn panel_due(depth: usize, since_last_tick: i64) -> bool {
    depth == 0 && since_last_tick >= PANEL_TICK_SECS
}

/// `bbs_center` (`bbs_main.c:153-255`), the menu loop a user lives in.
pub async fn bbs_center(term: &mut Terminal, session: &mut Session) {
    let menus = session.state.menus();
    let mut nav = MenuNav::new(&menus);
    let mut board = ActiveBoard::load(session, term.fixed_width());
    let mut last_action = session::now();
    session.last_access_tm = last_action;

    if let Err(e) = session.online_update(Some("MENU")).await {
        tracing::error!("user_online_update(MENU) error: {e}");
    }

    redraw(term, session, &mut nav, board.as_mut()).await;

    while !session.state.is_exiting() {
        let key = term.read_key(MENU_KEY_TIMEOUT).await;
        if key == KEY_NULL {
            tracing::debug!("KEY_NULL");
            break;
        }
        if key != KEY_TIMEOUT {
            session.last_access_tm = session::now();
            // tracing::debug!("Debug: BBS_last_access_tm is updated");
        }

        if let Err(e) = session.online_update(Some("MENU")).await {
            tracing::error!("user_online_update(MENU) error: {e}");
        }

        if panel_due(nav.depth(), session::now() - last_action) {
            last_action = session::now();
            // `bbs_center` ignores the return, so a `data/active_board.txt` that cannot be
            // read leaves the panel rows empty rather than ending the session.
            screen::show_top(
                term,
                "",
                &session.config.bbs_name,
                "",
                session.mail_notify_flags,
            );
            if let Some(board) = board.as_mut() {
                board.show(term);
            }
            screen::show_bottom(term, "", &session.username, session.login_tm);
            nav.draw_cursor(term, true);
            let _ = term.flush().await;
        }

        if key == KEY_TIMEOUT {
            if session::now() - session.last_access_tm >= IDLE_LIMIT {
                tracing::debug!("User input timeout");
                break;
            }
            continue;
        }

        // `bbs_main.c:214-228`: a window change repaints the whole center page at the grid the
        // key reader has already applied, and restarts the panel clock with it.
        if key == KEY_RESIZE {
            if screen::screen_wait_min_size(term).await < 0 {
                break;
            }
            last_action = session::now();
            redraw(term, session, &mut nav, board.as_mut()).await;
            continue;
        }

        match nav.control(term, session, key).await {
            MenuFlow::ExitBbs | MenuFlow::ExitMenu => break,
            MenuFlow::Redraw => {
                last_action = session::now();
                redraw(term, session, &mut nav, board.as_mut()).await;
            }
            MenuFlow::NoRedraw => {}
            // `menu.c:1281-1289` (v1.16): the generated excerpt/announcement list screens open the
            // legacy section search on `/` and ask for a full redraw afterwards, exactly like a
            // handler that answered `REDRAW`.
            MenuFlow::SectionSearch => {
                browse::section_list_search(term, session).await;
                last_action = session::now();
                redraw(term, session, &mut nav, board.as_mut()).await;
            }
            // `menu.c:1291-1303` (v1.16): `h` shows the article help and `H` opens the top-ten
            // menu from the generated excerpt/announcement list screens; both answer `REDRAW`.
            MenuFlow::ArticleHelp => {
                session.display_file(term, DATA_ARTICLE_HELP(), 1).await;
                last_action = session::now();
                redraw(term, session, &mut nav, board.as_mut()).await;
            }
            MenuFlow::Top10 => {
                show_top10_menu(term, session).await;
                last_action = session::now();
                redraw(term, session, &mut nav, board.as_mut()).await;
            }
            MenuFlow::Run(action, param) => {
                match bbs_do_choice(term, session, action, &param, false).await {
                    MenuReturn::ExitBbs | MenuReturn::ExitMenu => break,
                    // `bbs_main.c:237-244`: the handler that finished a file or a list asks for
                    // the whole screen, menu included.
                    MenuReturn::Redraw => {
                        last_action = session::now();
                        redraw(term, session, &mut nav, board.as_mut()).await;
                    }
                    _ => {}
                }
            }
        }
        let _ = term.flush().await;
    }
}

/// The `REDRAW` branch (`bbs_main.c:237-244`): header, panel, footer, menu.
async fn redraw(
    term: &mut Terminal,
    session: &mut Session,
    nav: &mut MenuNav<'_>,
    board: Option<&mut ActiveBoard>,
) {
    screen::clearscr(term);
    screen::show_top(
        term,
        "",
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );
    if let Some(board) = board {
        board.show(term);
    }
    screen::show_bottom(term, "", &session.username, session.login_tm);
    nav.draw(term, session).await;
    let _ = term.flush().await;
}

/// The `bbs_cmd_list` dispatch (`bbs_cmd.c:19-48`, looked up by `get_cmd_handler` at `:bbs_cmd.c:81-96`)
/// over the handlers the port has.
///
/// C handed the handler's `menu_return_t` straight back out of `menu_control`, so the center
/// loop repaints the menu when the handler asks for it — which is how the screen comes back
/// from EULA, a board list or the top-ten menu with the menu on the item it was left on. Every
/// handler answers `REDRAW` except `EXITBBS`, the top-ten guard and the paths that bail out
/// before drawing anything. `nested` is the `static int show_top10` guard of
/// `show_top10_menu`: a `TOP10` item inside the top-ten menu does nothing there and answers
/// `NOREDRAW`.
///
/// The future is boxed because the top-ten handler calls back into this function: C had the
/// same recursion through a per-child `static int`, and the two frames are sized in the port
/// only by handing one of them to the heap.
pub fn bbs_do_choice<'a>(
    term: &'a mut Terminal,
    session: &'a mut Session,
    action: Action,
    param: &'a str,
    nested: bool,
) -> Pin<Box<dyn Future<Output = MenuReturn> + Send + 'a>> {
    Box::pin(async move {
        match action {
            Action::ExitBbs => MenuReturn::ExitBbs,
            // `menu_proc.c:77-87`: the phpbb digest menu binds the leafok-only entries
            // (0Announce / Mail / Info / HotTopic) straight to `UNAVAILABLE`, so selecting one
            // shows the notice and redraws the menu it came from.
            Action::Unavailable => {
                screen::feature_unavailable(term).await;
                MenuReturn::Redraw
            }
            // `menu_proc.c:196-208`: EULA and License are read with `eof_exit` 0, so the pager
            // waits for `q` or Esc at the end instead of taking any key. The two below it are 1.
            Action::Eula => {
                session.display_file(term, DATA_EULA(), 0).await;
                MenuReturn::Redraw
            }
            Action::License => {
                session.display_file(term, DATA_LICENSE(), 0).await;
                MenuReturn::Redraw
            }
            Action::Copyright => {
                session.display_file(term, DATA_COPYRIGHT(), 1).await;
                MenuReturn::Redraw
            }
            Action::Version => {
                session.display_file(term, DATA_VERSION(), 1).await;
                MenuReturn::Redraw
            }
            Action::ShowTop10Menu => {
                if nested {
                    return MenuReturn::NoRedraw;
                }
                show_top10_menu(term, session).await;
                MenuReturn::Redraw
            }
            Action::ReloadConf => {
                // `menu_proc.c:224-242`: the ask is announced on screen and paid for with a key
                // press, because the reload lands under the menu the user is looking at.
                screen::clearscr(term);
                // C's `发送指令失败` branch is `kill(getppid(), SIGHUP) < 0`. Here the ask is a
                // flag on the shared state, which has no failure to report.
                session.state.request_reload();
                term.print("已发送指令\r\n");
                screen::press_any_key(term).await;
                MenuReturn::Redraw
            }
            Action::ListSection => {
                browse::list_section(term, session, param).await;
                MenuReturn::Redraw
            }
            // `menu_proc.c:53-75`: the native section views ignore the menu item's parameter.
            Action::ListSectionGroup => {
                browse::list_section_group(term, session).await;
                MenuReturn::Redraw
            }
            // `menu_proc.c:89-101` (v1.16): the excerption announcement list is leafok-only.
            Action::ListExSectionGroup => {
                if !session.state.feature_available(BackendFeature::Excerption) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                browse::list_section_ex_group(term, session).await;
                MenuReturn::Redraw
            }
            Action::ListSectionAll => {
                browse::list_section_all(term, session).await;
                MenuReturn::Redraw
            }
            Action::ListSectionFavor => {
                browse::list_section_favor(term, session).await;
                MenuReturn::Redraw
            }
            Action::LocateArticle => {
                // A parameter that is not `sname|aid` is `menu_proc.c:486-494`'s `NOREDRAW`: the top-ten
                // entry leaves the screen exactly as the list before it left it.
                if !browse::locate_article_menu(term, session, param).await {
                    return MenuReturn::NoRedraw;
                }
                MenuReturn::Redraw
            }
            // `menu_proc.c:403-420`: the parameter is a board name. Only a board the pool does not
            // have answers `NOREDRAW`; a digest menu that failed to open still redraws.
            Action::ListExSection => {
                // `menu_proc.c:367-372`: a digest board is a leafok-only feature.
                if !session.state.feature_available(BackendFeature::Excerption) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if !browse::list_ex_section(term, session, param).await {
                    return MenuReturn::NoRedraw;
                }
                MenuReturn::Redraw
            }
            // `menu_proc.c:311-341`: an unknown `AID` or a missing cache is `NOREDRAW`, so the digest
            // menu stays on screen exactly as the item left it.
            Action::ViewExArticle => {
                // `menu_proc.c:289-295`: the digest article viewer is gated on the same feature.
                if !session.state.feature_available(BackendFeature::Excerption) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if !browse::view_ex_article(term, session, param).await {
                    return MenuReturn::NoRedraw;
                }
                MenuReturn::Redraw
            }
            Action::Shutdown => {
                // `shutdown_bbs` (`menu_proc.c:231-249`): a cleared screen, one character asked for
                // with a default of `N`, and the order to exit only when what stands in that
                // character after Enter is a `Y`. Enter alone leaves the `N` there, Esc empties the
                // answer, and a timeout keeps it — and C ignores `get_data`'s return code, so all
                // three leave the system running. Nothing is printed for the answer either way:
                // the `REDRAW` the handler returns repaints the menu over the question.
                //
                // The answer cell is already full when the question is drawn (`char buf[2]`, shown
                // `max_display_len` 1), so `get_data`'s printable arm rings the bell at anything
                // typed over the default: the way to answer yes is to erase the `N` first, which is
                // what the confirmation has always looked like from a terminal.
                screen::clearscr(term);
                let answer = screen::get_data(
                    term,
                    1,
                    1,
                    "真的要关闭系统吗[y/N]? ",
                    b"N",
                    2,
                    1,
                    MAX_USER_IDLE_TIME,
                )
                .await
                .unwrap_or_default();

                if answer
                    .first()
                    .is_some_and(|c| toupper(u32::from(*c)) == KEY_UPPER_Y)
                {
                    tracing::info!("Notify main process to exit by [{}]", session.username);
                    // `kill(getppid(), SIGTERM)`: the daemon owns the drain, so a session only
                    // asks for it and then keeps serving until the loop notices.
                    session.state.exit();
                }
                MenuReturn::Redraw
            }
            // `menu_proc.c:515-543`: the two rosters are the same call with the other flag, and
            // neither looks at the menu parameter. C turns a negative return into a `log_error`
            // and still redraws, which [`userlist::user_list_display`] does in place.
            Action::ListUser => {
                // `menu_proc.c:515-526`.
                if !session.state.feature_available(BackendFeature::UserList) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                userlist::user_list_display(term, session, false).await;
                MenuReturn::Redraw
            }
            Action::ListOnlineUser => {
                // `menu_proc.c:530-543`.
                if !session.state.feature_available(BackendFeature::UserOnline) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                userlist::user_list_display(term, session, true).await;
                MenuReturn::Redraw
            }
            // `menu_proc.c:545-577`: the friend list and the search screen ignore the menu
            // parameter and redraw whichever way they answer.
            Action::ListFriend => {
                // `menu_proc.c:547-560`.
                if !session.state.feature_available(BackendFeature::Friend) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                friendlist::user_friend_display(term, session).await;
                MenuReturn::Redraw
            }
            Action::SearchUser => {
                // `menu_proc.c:564-577`.
                if !session.state.feature_available(BackendFeature::UserSearch) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                userinfo::user_list_search(term, session).await;
                MenuReturn::Redraw
            }
            // `menu_proc.c:109-177`: the parameter carries the entry name after `@mod:`, so the item
            // picks its own screen and every answer — including a shuttle that never connected —
            // redraws the menu it came from.
            Action::RunMbem => {
                bbsnet::exec_mbem(term, session, param).await;
                MenuReturn::Redraw
            }
            // `menu_proc.c:500-513`: the menu parameter is ignored, and C's `log_error` of a negative
            // return is where [`favorlist::article_favor_display`] already reports each failed query
            // before it gives the list up. Either way the menu comes back.
            Action::FavorTopic => {
                // `menu_proc.c:500-513`: favourites are gated on the FAVOR feature.
                if !session.state.feature_available(BackendFeature::Favor) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                favorlist::article_favor_display(term, session).await;
                MenuReturn::Redraw
            }
            // `bbs_cmd.c:32` calls `data_file_mgr.c:58-235`, which ignores its menu parameter and
            // answers `REDRAW` whichever way it leaves: the number that was not a row, the file that
            // could not be opened, the key that timed out, the cancel, the shutdown, or the save.
            Action::DataMgr => {
                data_file_mgr::data_file_mgr(term, session).await;
                MenuReturn::Redraw
            }
            // `menu_proc.c:579-607`: the two profile editors ignore the menu parameter, answer a
            // negative return with a `log_error` of their own and redraw the menu either way — the
            // cancel, the timeout and the failed query all look the same from here.
            Action::EditIntro => {
                // `menu_proc.c:579-592`: the profile editors are leafok-only.
                if !session.state.feature_available(BackendFeature::ProfileEdit) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if user_info_update::user_intro_edit(term, session).await < 0 {
                    tracing::error!("user_intro_edit({}) error", session.privs.uid);
                }
                MenuReturn::Redraw
            }
            Action::EditSign => {
                // `menu_proc.c:594-607`.
                if !session.state.feature_available(BackendFeature::ProfileEdit) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if user_info_update::user_sign_edit(term, session).await < 0 {
                    tracing::error!("user_sign_edit({}) error", session.privs.uid);
                }
                MenuReturn::Redraw
            }
            // `menu_proc.c:609-667`: each mail screen answers REDRAW whatever its own result,
            // and the negative ones are logged under the view's name.
            Action::MailInbox => {
                // `menu_proc.c:609-667`: every mail screen is gated on the MAIL feature.
                if !session.state.feature_available(BackendFeature::Mail) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if mail::inbox_view(term, session).await < 0 {
                    tracing::error!("mail_inbox_view() error");
                }
                MenuReturn::Redraw
            }
            Action::MailSent => {
                if !session.state.feature_available(BackendFeature::Mail) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if mail::sent_view(term, session).await < 0 {
                    tracing::error!("mail_sent_view() error");
                }
                MenuReturn::Redraw
            }
            Action::MailReplyArticles => {
                if !session.state.feature_available(BackendFeature::Mail) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if mail::reply_articles_view(term, session).await < 0 {
                    tracing::error!("mail_reply_articles_view() error");
                }
                MenuReturn::Redraw
            }
            Action::MailCompose => {
                if !session.state.feature_available(BackendFeature::Mail) {
                    screen::feature_unavailable(term).await;
                    return MenuReturn::Redraw;
                }
                if mail::compose_view(term, session).await < 0 {
                    tracing::error!("mail_compose_view() error");
                }
                MenuReturn::Redraw
            }
            // Of the twenty-seven names `Action::TABLE` holds, only `M_FAVOR_SECTION` has no arm here: the menu
            // asks it per row and `Session::filter_allows` answers, so it is never dispatched. The wildcard
            // keeps the match total and lets an unwired action report itself instead of looking like a hung key.
            _ => {
                tracing::error!("Action {}({param}) is not implemented", action.name());
                MenuReturn::Redraw
            }
        }
    })
}

/// `show_top10_menu` (`menu_proc.c:390-476`): a nested loop over the second tree, which the
/// daemon loaded with `allow_exit` precisely so this loop has a way out.
///
/// Visible to [`crate::browse`] because `H` inside a board list opens it, as C's
/// `SHOW_TOP10` arm does, and the board screen is redrawn when it returns.
pub(crate) async fn show_top10_menu(term: &mut Terminal, session: &mut Session) {
    // `menu_proc.c:394-399`: the top-ten board is a leafok-only feature, checked before the
    // screen is touched. Reached here from the menu and from `H` inside a board list, so one
    // gate covers both `SHOW_TOP10` entries.
    if !session.state.feature_available(BackendFeature::Top10) {
        screen::feature_unavailable(term).await;
        return;
    }
    let menus = session.state.top10();
    let mut nav = MenuNav::new(&menus);
    nav.set_allow_exit(true);

    screen::clearscr(term);
    screen::show_top(
        term,
        "",
        &session.config.bbs_name,
        "",
        session.mail_notify_flags,
    );
    screen::show_bottom(term, "", &session.username, session.login_tm);
    // `menu_proc.c:411`: `if (display_menu(&top10_menu) == 0)`. A menu with no selectable item
    // answers -1 after printing 没有可选项 and taking one key press, and C then returns without
    // opening the read loop — so that one press is the whole visit.
    if nav.draw(term, session).await != Draw::Show {
        return;
    }

    while !session.state.is_exiting() {
        let key = term.read_key(MENU_KEY_TIMEOUT).await;

        // `menu_proc.c:451-454`: the nested loop keeps the same idle clock `bbs_center` does, so
        // a key typed here counts as activity for the whole session.
        if key != KEY_NULL && key != KEY_TIMEOUT {
            session.last_access_tm = session::now();
        }

        if let Err(e) = session.online_update(Some("TOP10_MENU")).await {
            tracing::error!("user_online_update(TOP10_MENU) error: {e}");
        }

        match key {
            KEY_NULL => break,
            // `:353-360`: a timeout leaves the menu standing until the idle clock runs out, and
            // then closes it — otherwise the screen sat here for as long as the client stayed
            // connected, holding a slot of `MaxClient` with nobody at the keyboard.
            KEY_TIMEOUT => {
                if session::now() - session.last_access_tm >= IDLE_LIMIT {
                    tracing::debug!("User input timeout");
                    break;
                }
                continue;
            }
            _ => {}
        }

        // `menu_proc.c:442-452`: a resize repaints the top-ten page at the new grid; the center's
        // active board is not part of it.
        if key == KEY_RESIZE {
            if screen::screen_wait_min_size(term).await < 0 {
                break;
            }
            screen::clearscr(term);
            screen::show_top(
                term,
                "",
                &session.config.bbs_name,
                "",
                session.mail_notify_flags,
            );
            screen::show_bottom(term, "", &session.username, session.login_tm);
            nav.draw(term, session).await;
            let _ = term.flush().await;
            continue;
        }

        match nav.control(term, session, key).await {
            MenuFlow::ExitBbs | MenuFlow::ExitMenu => break,
            // `menu_proc.c:451-456`: the nested loop repaints itself — header excluded, which
            // is what `show_top10_menu`'s `clearscr()`/`show_bottom("")`/`display_menu()` did —
            // and stays open, because a handler's `REDRAW` reaches this switch and not the one
            // in `bbs_center`.
            MenuFlow::Redraw => {
                screen::clearscr(term);
                screen::show_bottom(term, "", &session.username, session.login_tm);
                nav.draw(term, session).await;
            }
            MenuFlow::NoRedraw => {}
            MenuFlow::SectionSearch => {
                browse::section_list_search(term, session).await;
                screen::clearscr(term);
                screen::show_bottom(term, "", &session.username, session.login_tm);
                nav.draw(term, session).await;
            }
            MenuFlow::ArticleHelp => {
                session.display_file(term, DATA_ARTICLE_HELP(), 1).await;
                screen::clearscr(term);
                screen::show_bottom(term, "", &session.username, session.login_tm);
                nav.draw(term, session).await;
            }
            // `H` inside the top-ten menu itself is the `show_top10` reentry guard of
            // `show_top10_menu`: C answers `NOREDRAW` and `menu_control` still repaints.
            MenuFlow::Top10 => {
                screen::clearscr(term);
                screen::show_bottom(term, "", &session.username, session.login_tm);
                nav.draw(term, session).await;
            }
            MenuFlow::Run(action, param) => {
                match bbs_do_choice(term, session, action, &param, true).await {
                    MenuReturn::ExitBbs | MenuReturn::ExitMenu => break,
                    MenuReturn::Redraw => {
                        screen::clearscr(term);
                        screen::show_bottom(term, "", &session.username, session.login_tm);
                        nav.draw(term, session).await;
                    }
                    _ => {}
                }
            }
        }
        let _ = term.flush().await;
    }
}

/// `bbs_top_display` (`bbs_main.c:114-151`, v1.16): the Top10 file, with two summary lines
/// under it on a user's first screen: which visit this is, where the previous login came from,
/// and when it was. Guests and phpBB accounts have `visit_count == 0` and see the file alone.
async fn bbs_top_display(term: &mut Terminal, session: &mut Session) {
    if session.visit_count > 0 {
        let prev_time = if session.prev_login_tm > 0 {
            match chrono::Local
                .timestamp_opt(session.prev_login_tm, 0)
                .single()
            {
                Some(when) => when.format("%a %b %e %H:%M:%S %Y %Z").to_string(),
                None => "未知".to_string(),
            }
        } else {
            "未知".to_string()
        };
        let prev_ip = if session.prev_login_ip.is_empty() {
            "未知"
        } else {
            session.prev_login_ip.as_str()
        };

        let line1 = format!(
            "\x1b[0;1;36m☆ 这是您第 \x1b[33m{} \x1b[36m次上站，上次您是从 \x1b[33m{} \x1b[36m连往本站。\x1b[m",
            session.visit_count, prev_ip
        );
        let line2 = format!("\x1b[0;1;36m☆ 上次连线时间为 \x1b[33m{prev_time}\x1b[m");

        session.display_file(term, VAR_BBS_TOP(), 2).await;
        term.moveto(term.rows() - 1, 0);
        term.clrtoeol();
        term.print(&line1);
        term.moveto(term.rows(), 0);
        term.clrtoeol();
        term.print(&line2);
        let _ = term.flush().await;
        screen::press_any_key_no_prompt(term, 60).await;
    } else {
        session.display_file(term, VAR_BBS_TOP(), 1).await;
    }
}

/// `bbs_main` (`bbs_main.c:336-519`) from its `set_input_echo(0)` on: everything a transport owes
/// a connection once its terminal and [`Session`] exist.
///
/// What C does around this belongs elsewhere: the signal handlers and the `mprotect` calls to
/// the process, the editor memory pool to the write path, and the per-board reading positions
/// (`section_aid_locations`) to the browse path. The per-user read and star tables are here,
/// loaded after the agreement check and flushed after the goodbye file, as in C.
pub async fn bbs_main(term: &mut Terminal, session: &mut Session) {
    // C sends this on both transports; an SSH client has no use for the option, and reads it as
    // the six bytes C's client would have read.
    screen::set_input_echo(term, false).await;

    // `bbs_main.c:330-335`: apply the size the transport learned before the session loop, then
    // park on the "window too small" page until the client reports a usable one.
    let _ = term.screen().take();
    if screen::screen_wait_min_size(term).await < 0 {
        return;
    }

    // A WebSocket terminal is UTF-8 by definition, and its user cannot answer the prompt before
    // the first screen arrives. The browser renderer measures every character by its Unicode
    // East Asian width, which is the telnet prompt's default (variable): counting every
    // non-ASCII character as two columns would put narrow ones one column too wide.
    if term.is_ws() {
        term.set_fixed_width(false);
    } else if !bbs_charset_select(term).await {
        return;
    }

    bbs_info(term, session).await;
    bbs_welcome(term, session).await;

    if let Some(client) = session.state.phpbb.clone() {
        // `bbs_backend_login` (`backend_session.c`) → `backend_phpbb_login`
        // (`backend_phpbb_login.c:175-283`): the ssh greeting, the phpBB-only registration
        // notice and the terminal account loop all live inside the backend login.
        if !phpbb::login::login(term, session, &client).await {
            return;
        }
    } else if session.is_ssh {
        // `backend_leafok_login.c:1203-1204` and `screen.c:148-157`: the transport authenticated the account, so
        // the login prompt is replaced by a greeting — and C hands that greeting to
        // `press_any_key_ex`, which parks the cursor on the bottom row and clears it first.
        // Printing it at wherever the pager left the cursor instead lets that clear erase it.
        let msg = format!(
            "\x1b[1m{} 欢迎使用ssh方式访问 \x1b[1;33m按任意键继续...\x1b[m",
            session.username
        );
        if screen::press_any_key_ex(term, &msg, 60).await == KEY_NULL {
            return;
        }
    } else if login::login(term, session).await == Login::Out {
        return;
    }

    if session.temp_password_pending {
        crate::user_register::change_temp_password(term, session).await;
        return;
    }
    if session.register_pending {
        session.register_pending = false;
        crate::user_register::user_register(term, session).await;
        return;
    }

    session.log_login();

    if session.update_eula {
        // C's `user_update_agreement()` falls through to `cleanup`, ending the connection so
        // the agreement is read from the start. The phpBB backend claims the update without
        // touching the site text (`backend_phpbb_login.c:527-530`), which never sets the flag.
        if session.state.phpbb.is_none() {
            login::update_agreement(term, session).await;
        }
        return;
    }

    if !session.load_user_logs().await {
        // `bbs_main.c:454-456`: the phpBB log load refused, so C's `goto cleanup` skipped the
        // logout block entirely; the transport's own cleanup still runs.
        return;
    }

    screen::clearscr(term);
    // `bbs_main.c:466-467` (v1.16): Top10 with the login summary underneath.
    bbs_top_display(term, session).await;

    bbs_center(term, session).await;

    session.logout(term).await;
}

#[cfg(test)]
#[path = "../tests/test_bbs.rs"]
mod tests;
