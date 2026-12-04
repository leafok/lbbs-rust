/* SPDX-License-Identifier: GPL-3.0-or-later */
//! 电子小鸡: the pocket chicken one user raises in a file under their own uid, reached from the
//! top menu's `【 电子小鸡 】` item.
//!
//! Port of `utils/game/chicken.c` — `chicken_main` (`:63-87`), `load_chicken` (`:89-137`),
//! `save_chicken` (`:139-165`), `create_a_egg` (`:167-219`), `show_chicken` (`:221-417`),
//! `ask_command` (`:421-458`), `select_menu` (`:460-739`), `death` (`:741-768`), `pressany` (`:770-781`), `guess`
//! (`:783-852`), `win_c` (`:854-863`), `tie` (`:865-873`), `lose` (`:875-884`), `situ`
//! (`:886-902`) and `sell` (`:904-958`). The menu reaches it through `exec_mbem`
//! (`src/menu_proc.c:107-110`) on the parameter `C@mod:game/so/libgame.so#chicken_main`
//! (`conf/menu.conf:238`), and the 糖糖 it spends is [`crate::money`].
//!
//! The record is one line of fourteen numbers and a name in `var/chicken/<UID>`, and the shared
//! `var/chicken/log` says who hatched, who sold and who lost. Age is never stored as an age:
//! `load_chicken` rebuilds it from the birth day and month the file does keep (`:127-134`), so the
//! picture on the screen is a function of the calendar rather than of the number in the file.
//!
//! # Deviations from C
//!
//! * The record lives in a [`Chicken`] handed from function to function, not in the globals of
//!   `:38-46`. Of those the file only reads and writes fourteen; `angery`, `sick`, `gold`, `x`,
//!   `ran`, `q_mon`, `p_mon`, `bank`, `birth`, `cfp`, `buf` and `buf1` are named and never used at
//!   all, and `agetmp` (`:96`) and `last` (`:107`, `:117`) are written and never read, so none of
//!   them has a field here.
//! * `chictime` (`:41`) *is* read — `show_chicken` (`:223-231`) thins and dirties the chicken past
//!   200 of them — but no line in `chicken.c` ever assigns it, so the branch is dead in C and is
//!   kept dead here with a test on both sides of it.
//! * `fopen(fname, "r+")` (`:101`) is asked for read *and* write, so a record the session cannot
//!   write to is treated as absent and hatched over. The port asks for the same two modes.
//! * The egg that was just laid is opened a second time to be read back (`:108`), and an open the
//!   kernel refuses there is the `Error!!cannot open file` of `:109-113` and a `-1` out of
//!   `load_chicken`: the game is refused rather than started on the zeroes an unread record parses
//!   to. A record that was already there is read through the `"r+"` of `:101`, which is never NULL,
//!   so for it the only failure left is the short line of `:121-124`.
//! * `fscanf` (`:119-120`) matches each `%d` and stops at the first token a number will not start
//!   in; [`Chicken::parse`] splits on whitespace and reads every field with
//!   [`crate::config::c_atoi`], which answers `0` where C would have left the rest of the line
//!   unread. The two agree on every line `save_chicken` and `create_a_egg` wrote, and the count C
//!   tested (`:121-124`) is the count reported here.
//! * `save_chicken` (`:139-165`) opens `"r+"`, writes the line and then cuts the file to the
//!   length it just wrote, so a chicken renamed shorter takes the tail of the longer name with it.
//!   `%s` stops at the first space either way. An open that fails is C's `Error!!cannot open
//!   file` and no write at all (`:145-149`).
//! * `create_a_egg`'s naming loop (`:181-197`) is left by a name, by `SYS_server_exit`, or by
//!   nothing at all: a `get_data` that times out leaves `chicken_name` empty and asks again, one
//!   `bbs_delay` at a time. The port takes the timeout as the reader having gone and writes the egg
//!   with the empty name it would have written on shutdown — the same record either way. The buffer
//!   the loop re-asks with is `name_tmp` (`:174`, seeded at `:177`), which starts out holding `宝宝`: a nameless
//!   Enter names the chicken 宝宝, and because `get_data` (`src/screen.c:352-354`) starts counting at
//!   that prefill and appends to it, a typed name rides on it too — `宝宝` then `新鸡` is accepted
//!   as `宝宝新鸡`. A name the filter masked is emptied first (`:191`), so the second round opens
//!   blank rather than offering the `***` back as an answer.
//! * `srand((unsigned) time(NULL))` and `rand() % 3` (`:798-799`) are glibc's additive-feedback
//!   generator, whose answer for a given second is a property of libc rather than of this game.
//!   [`opponent`] mixes the same one-second seed into one of the same three hands: a second still
//!   picks one hand for everyone and all three still come up, but which one is not glibc's answer.
//! * `check_badwords` (`:185`, `:717`) returns a negative when the filter cannot be consulted, and
//!   the two callers treat it differently: `create_a_egg` falls through to `strncpy` with the
//!   half-masked name, `select_menu` leaves the old one alone and only `log_error`s.
//!   [`crate::bwf::Badwords::mask`] has no such failure, the same swap documented in
//!   [`crate::user_info_update`].
//! * The name reaches the screen raw. C prints `chicken_name` with `prints` and never runs it
//!   through `lml_render`, so an escape sequence typed into the name goes to the terminal — kept.

use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{Datelike, Local, Timelike};

use crate::config::c_atoi;
use crate::money::{self, Wallet};
use crate::paths::MAX_USER_IDLE_TIME;
use crate::screen;
use crate::session::{self, Session};
use crate::term::key::{CR, KEY_ESC, KEY_NULL, KEY_TIMEOUT, LF};
use crate::term::{KEY_RESIZE, Terminal};

/// `CHICKEN_NAME_LEN` (`:29-30`), and the `+ 1` on every buffer that holds one.
const CHICKEN_NAME_LEN: usize = 40;

/// `DATA_FILE` (`:32`), the directory [`setuserfile`] puts the uid under — [`crate::paths::VAR_CHICKEN_DIR`],
/// which is the directory the daemon creates at startup.
const DATA_FILE: &str = crate::paths::VAR_CHICKEN_DIR;

/// `LOG_FILE` (`:33`), the one file every player's hatchings, sales and deaths share.
const LOG_FILE: &str = "var/chicken/log";

/// The `current_action` the game signs the online row with (`:77`).
pub const ACTION: &str = "CHICKEN";

/// `cstate` (`:35-36`): ten slots and seven words. The three that were never initialised print
/// what glibc's `printf` prints for a NULL, and no caller of `pressany` reaches them.
const CSTATE: [&str; 10] = [
    "我在吃饭",
    "偷吃零食",
    "拉便便",
    "笨蛋..输给鸡?",
    "哈..赢小鸡也没多光荣",
    "没食物啦..",
    "疲劳全消!",
    "(null)",
    "(null)",
    "(null)",
];

/// The name `create_a_egg` seeds its prompt with (`:177`), so an Enter with nothing typed hatches
/// a chicken called 宝宝.
const EGG_NAME: &str = "宝宝";

/// The one-byte answers `ask_command` (`:493`) and `sell`'s `get_data` (`:926`) read, and the
/// three hands of `:793`.
const KEY_ROCK: u32 = b'2' as u32;
const KEY_PAPER: u32 = b'3' as u32;
const KEY_YES: u8 = b'y';
const KEY_SCISSORS: u32 = b'1' as u32;

/// The pictures of the `switch (age)` of `:256-384` and the 大怪鸟 of `:388-402`.
const PICTURE_0: &str = "  ●●●●\r\n●  ●●  ●\r\n●●●●●●\r\n●●    ●●\r\n●●●●●●\r\n  ●●●●   ";
const PICTURE_2: &str = "    ●●●●●●\r\n  ●            ●\r\n●    ●    ●    ●\r\n●                ●\r\n●      ●●      ●\r\n●                ●\r\n●                ●\r\n  ●            ●\r\n    ●●●●●●   ";
const PICTURE_4: &str = "      ●●●●●●\r\n    ●            ●\r\n  ●  ●        ●  ●\r\n  ●                ●\r\n  ●      ●●      ●\r\n●●●    ●●      ●●\r\n  ●                ●\r\n  ●                ●\r\n    ●  ●●●●  ●\r\n      ●      ●  ●\r\n                ●    ";
const PICTURE_6: &str = "   ●    ●●●●●●\r\n●  ●●  ●        ●\r\n●              ●    ●\r\n  ●●●                ●\r\n●                      ●\r\n●  ●●                ●\r\n  ●  ●                ●\r\n      ●                ●\r\n        ●            ●\r\n          ●●●●●●        ";
const PICTURE_8: &str = "    ●●          ●●\r\n  ●●●●      ●●●●\r\n  ●●●●●●●●●●●\r\n  ●                  ●\r\n  ●    ●      ●    ●\r\n●                      ●\r\n●        ●●●        ●\r\n  ●                  ●\r\n●    ●          ●  ●\r\n  ●●            ●●●\r\n  ●                  ●\r\n    ●              ●\r\n      ●  ●●●  ●\r\n      ●  ●    ●\r\n        ●               ";
const PICTURE_11: &str = "        ●●●●●●\r\n      ●    ●    ●●\r\n    ●  ●      ●  ●●\r\n  ●●              ●●●\r\n●              ●    ●●\r\n●●●●●●●●      ●●\r\n  ●                  ●●\r\n    ●        ●  ●    ●\r\n    ●        ●  ●    ●\r\n    ●          ●      ●\r\n      ●              ●\r\n        ●  ●●●  ●\r\n        ●  ●  ●  ●\r\n          ●      ●             ";
const PICTURE_13: &str = "              ●●●●\r\n      ●●●●●●●●\r\n    ●●●●●●●●●●\r\n  ●●●●●●●●●●●●\r\n  ●    ●●●●●●●●●\r\n●●    ●            ●●\r\n●●●●                ●\r\n  ●                    ●\r\n    ●●            ●●\r\n  ●    ●●●●●●  ●\r\n  ●                  ●\r\n    ●                  ●\r\n      ●                ●\r\n    ●●●            ●●●        ";
const PICTURE_15: &str = "  ●    ●●●●●●\r\n●  ●●  ●        ●\r\n●              ●    ●\r\n  ●●●                ●\r\n●                      ●\r\n●  ●●                ●\r\n  ●  ●                ●\r\n      ●        ●  ●    ●\r\n      ●          ●      ●\r\n      ●                  ●\r\n        ●              ●\r\n        ●  ●●  ●●●\r\n        ●  ●●  ●\r\n          ●    ●             ";
const PICTURE_MONSTER: &str = "          ●●●●●●●\r\n        ●          ●●●\r\n      ●    ●    ●  ●●●\r\n  ●●●●●●●        ●●\r\n  ●          ●          ●\r\n  ●●●●●●●          ●            \x1b[1;5;31m我是大怪鸟\x1b[m\r\n  ●        ●            ●\r\n  ●●●●●●            ●\r\n  ●                    ●\r\n  ●                    ●\r\n    ●                ●\r\n●●  ●            ●\r\n●      ●●●●●●  ●●\r\n  ●                      ●\r\n●●●    我是大怪鸟       ●●● ";

/// The meal (`:535-543`), the snack (`:583-589`), the cleaned-out coop (`:609-618`) and the
/// 大补丸 (`:665-669`).
const SCENE_EAT: &str = "       □□□□□□\r\n         ∵∴ □  □\r\n              □  □                             □□□□  □          \r\n              □  □     □              □      □□□□□□□            \r\n         Ｃｏｋｅ □    _□□□□□□□□□_    □□□□□□□□                  \r\n             □   □     ％％％％％％％％％       □—∩∩—□          \r\n            □    □     □□□□□□□□□       │Mcdonald│      　　　 　\r\n           □     □     ※※※※※※※※※　     □————□          \r\n       □□□□□□      □□□□□□□□□     □□□□□□□□ ";
const SCENE_SNACK: &str = "             □\r\n       \x1b[33;1m□\x1b[m□○\r\n       \x1b[37;42m■■\x1b[m\r\n       \x1b[32m□□\x1b[m\r\n       \x1b[32;40;1m□□\x1b[m\r\n       \x1b[31m □ \x1b[m\r\n      \x1b[31m □□\x1b[m   \x1b[32;1m水果酒冰淇淋苏打\x1b[m   嗯!好喝!   ";
const SCENE_CLEAN: &str = "\x1b[1;36m                              □□□□□\x1b[m\r\n\x1b[1;33m                             『\x1b[37m□□□□\x1b[m\r\n\x1b[1;37m                               □□□□\x1b[m\r\n\x1b[1;37m             □□□□□□□□\x1b[32m◎\x1b[37m□□□□\x1b[m\r\n\x1b[37m             □□□□□□□□□\x1b[1;37m□□□□\x1b[m\r\n\x1b[37m             □□□□□□□□□\x1b[1;33m □\x1b[m\r\n\x1b[36m                  □□□□□□\x1b[1;33m□□\x1b[m\r\n\x1b[1;36m                  □□□□□□\x1b[m\r\n  \x1b[1;37m                □□□□□□\x1b[m\r\n                  耶耶耶...便便拉光光...                              ";
const SCENE_PILL: &str = "\r\n               □□□□\r\n               □□□□\r\n               □□□□\r\n                          偷吃禁药大补丸.....";

/// The three verdicts of `guess` (`:859`, `:869`, `:881`).
const VERDICT_WIN: &str = "判定:小鸡输了....    >_<~~~~~\r\n\r\n                                 ";
const VERDICT_TIE: &str =
    "判定:平手                    -_-\r\n\r\n                                              ";
const VERDICT_LOSE: &str =
    "小鸡赢罗                      ∩∩\r\n                               □       ";

/// The record as `var/chicken/<UID>` holds it: the fourteen numbers of the `fprintf` of
/// `:151-152` in that order, then the name. C declares them all `int` (`:38-46`), so `i32`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Chicken {
    weight: i32,
    day: i32,
    month: i32,
    satis: i32,
    age: i32,
    oo: i32,
    happy: i32,
    clean: i32,
    tiredstrong: i32,
    play: i32,
    winn: i32,
    losee: i32,
    food: i32,
    zfood: i32,
    name: Vec<u8>,
    /// `chictime` (`:41`): read by `show_chicken`, assigned by nothing — see the header note.
    chictime: i32,
}

impl Chicken {
    /// `fprintf(fp, "%d %d … %s ", …)` of `:151-152` and `:204-205`, trailing space included.
    fn line(&self) -> String {
        format!(
            "{} {} {} {} {} {} {} {} {} {} {} {} {} {} {} ",
            self.weight,
            self.day,
            self.month,
            self.satis,
            self.age,
            self.oo,
            self.happy,
            self.clean,
            self.tiredstrong,
            self.play,
            self.winn,
            self.losee,
            self.food,
            self.zfood,
            String::from_utf8_lossy(&self.name)
        )
    }

    /// The `fscanf` of `:119-120`, and the fifteen the return of `:121` is compared against.
    /// Fields past the fifteenth are not read, as they are not read in C either.
    fn parse(bytes: &[u8]) -> (Self, usize) {
        let text = String::from_utf8_lossy(bytes);
        let fields: Vec<&str> = text.split_ascii_whitespace().take(15).collect();

        let numbers =
            |index: usize| -> i32 { c_atoi(fields.get(index).copied().unwrap_or("")) as i32 };
        let chicken = Self {
            weight: numbers(0),
            day: numbers(1),
            month: numbers(2),
            satis: numbers(3),
            age: numbers(4),
            oo: numbers(5),
            happy: numbers(6),
            clean: numbers(7),
            tiredstrong: numbers(8),
            play: numbers(9),
            winn: numbers(10),
            losee: numbers(11),
            food: numbers(12),
            zfood: numbers(13),
            name: fields
                .get(14)
                .map(|field| field.as_bytes().to_vec())
                .unwrap_or_default(),
            chictime: 0,
        };
        (chicken, fields.len())
    }
}

/// `setuserfile(fname, sizeof(fname), DATA_FILE)` (`:70`), which is `snprintf("%s/%d", …, uid)`
/// (`bbs.c:161-165`): each record lives in the shared directory under its uid.
fn setuserfile(session: &Session) -> PathBuf {
    session
        .root
        .join(DATA_FILE)
        .join(session.privs.uid.to_string())
}

/// `chicken_main` (`:63-87`). The `-1`, `-2` and `0` of `:67`, `:74` and `:86` are returned to
/// nobody: `menu_proc.c:107-110` calls the entry and redraws the menu whatever it answers.
pub async fn chicken_main(term: &mut Terminal, session: &mut Session) -> i32 {
    let mut wallet = Wallet::default();
    if money::money_refresh(session, &mut wallet).await < 0 {
        return -1;
    }

    let path = setuserfile(session);

    let Some(mut chicken) = load_chicken(term, session, &path).await else {
        return -2;
    };

    if let Err(err) = session.online_update(Some(ACTION)).await {
        tracing::error!("user_online_update(CHICKEN) error: {err}");
    }

    show_chicken(term, session, &path, &mut chicken, &wallet).await;
    select_menu(term, session, &path, &mut chicken, &mut wallet).await;
    save_chicken(&path, &chicken);

    0
}

/// `load_chicken` (`:89-137`), keeping the record in place the way the C globals are refilled.
/// `None` is one of the two `-1`s of this function — the `create_a_egg` that could not write
/// (`:102-106`) and the egg that could not be read back (`:109-113`) — and `chicken_main`
/// (`:72-75`) turns either into its `-2`.
async fn load_chicken(term: &mut Terminal, session: &mut Session, path: &Path) -> Option<Chicken> {
    // `:97-99`: the clock is read before the naming loop can spend a minute inside `create_a_egg`,
    // and it is this fixed moment the age is computed from however long the name took.
    let now = Local::now();

    // `:101`: `r+` wants to write as well as read, so an unwritable file counts as no file.
    let existing = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .ok();

    let laid_an_egg = existing.is_none();
    if laid_an_egg {
        let mut egg = Chicken::default();
        if create_a_egg(term, session, path, &mut egg).await < 0 {
            return None;
        }
    }
    drop(existing);

    // `:109-113`: C reaches the egg through a handle it opens here, so an egg it cannot open is
    // reported and refused rather than parsed. A record that was already there is read through the
    // `"r+"` of `:101`, and that handle is never NULL, so its only failure is the short line below.
    let raw = match std::fs::read(path) {
        Ok(raw) => raw,
        Err(err) if laid_an_egg => {
            tracing::error!("Error!!cannot open file '{}': {err}", path.display());
            return None;
        }
        Err(_) => Vec::new(),
    };

    // `:119-124`: the reopened `fp` is read whether or not an egg was just written, and a short
    // line is the `Error in chicken data` of `:121-124`.
    let (mut chicken, fields) = Chicken::parse(&raw);
    if fields != 15 {
        tracing::error!("Error in chicken data");
    }

    // `:127-134`: the stored age is dropped and rebuilt from the birth day and month. The month
    // span is no longer taken modulo twelve, so a chicken of a year and a day is a year and a day
    // old, and the only negative left is the days before this year's birthday — `:131-134` adds
    // the year back, where the old formula aged the chicken backwards into a picture the `switch`
    // of `:256-384` has no `case` for.
    chicken.age = (now.month0() as i32 + 1 - chicken.month) * 31 + (now.day() as i32 - chicken.day);
    if chicken.age < 0 {
        chicken.age += 12 * 31;
    }

    Some(chicken)
}

/// `save_chicken` (`:139-165`): the front of the existing file is overwritten and the record is
/// then cut to the length just written, so a shortened name takes its tail with it.
fn save_chicken(path: &Path, chicken: &Chicken) {
    let text = chicken.line();
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(mut file) => {
            if let Err(err) = file.write_all(text.as_bytes()) {
                tracing::error!("fwrite({}) error: {err}", path.display());
            }
            // `:153-160`: `fflush` then `ftell` then `ftruncate` — the length the write reached.
            let len = u64::try_from(text.as_bytes().len()).unwrap_or(u64::MAX);
            if let Err(err) = file.set_len(len) {
                tracing::error!("ftruncate({}) error: {err}", path.display());
            }
        }
        // `:145-149`: the record the daemon could not open is one it does not write.
        Err(err) => tracing::error!("Error!!cannot open file '{}': {err}", path.display()),
    }
}

/// `create_a_egg` (`:167-219`): ask for a name until one passes the badword filter, then write the
/// egg and sign the shared log. A negative is the error `load_chicken` (`:103-106`) leaves on.
async fn create_a_egg(
    term: &mut Terminal,
    session: &mut Session,
    path: &Path,
    chicken: &mut Chicken,
) -> i32 {
    let now = Local::now();

    screen::clrtobot(term, 2);

    let mut initial: Vec<u8> = EGG_NAME.as_bytes().to_vec();
    chicken.name.clear();

    // `:181-197`: an empty name *is* the loop condition, so a rejected or absent answer asks again.
    while !session.state.is_exiting() && chicken.name.is_empty() {
        let Some(typed) = screen::get_data(
            term,
            2,
            1,
            "帮小鸡取个好名字: ",
            &initial,
            CHICKEN_NAME_LEN + 1,
            CHICKEN_NAME_LEN / 2,
            MAX_USER_IDLE_TIME,
        )
        .await
        else {
            // The timed-out prompt C would have re-asked once a second; see the header note.
            break;
        };

        let mut masked = typed.clone();
        let hit = !masked.is_empty() && session.state.badwords().mask(&mut masked, b'*') > 0;
        // `:189-193`: a masked answer is emptied instead of handed back, so the next round opens
        // on a blank line — `name_tmp[0] = '\0'` before the `continue`.
        initial = if hit { Vec::new() } else { masked };
        if hit || typed.is_empty() {
            continue;
        }
        chicken.name = typed;
    }

    // `:204-205`: the egg weighs twice the hour it was laid at, and starts with ten meals and five
    // snacks.
    chicken.weight = now.hour() as i32 * 2;
    chicken.day = now.day() as i32;
    chicken.month = now.month0() as i32 + 1;
    chicken.satis = 0;
    chicken.age = 0;
    chicken.oo = 0;
    chicken.happy = 0;
    chicken.clean = 0;
    chicken.tiredstrong = 0;
    chicken.play = 0;
    chicken.winn = 0;
    chicken.losee = 0;
    chicken.food = 10;
    chicken.zfood = 5;

    // `fopen(fname, "w")` (`:199`) truncates, which is the one write in this file that does.
    if let Err(err) = std::fs::write(path, chicken.line()) {
        tracing::error!("Error!!cannot open file '{}': {err}", path.display());
        return -2;
    }

    if append_log(
        session,
        &format!(
            "\x1b[32m{}\x1b[m 在 \x1b[34;43m[{}/{}  {}:{:02}]\x1b[m  养了一只叫 \x1b[33m{}\x1b[m 的小鸡\r\n",
            session.username,
            i64::from(now.month0()) + 1,
            now.day(),
            now.hour(),
            now.minute(),
            String::from_utf8_lossy(&chicken.name)
        ),
    )
    .is_err()
    {
        tracing::error!("Error!!cannot open file '{LOG_FILE}'!");
        return -2;
    }

    0
}

/// `show_chicken` (`:221-417`): the numbers, the picture the calendar age picks, the smell
/// warning, and the nine keys.
async fn show_chicken(
    term: &mut Terminal,
    session: &mut Session,
    path: &Path,
    chicken: &mut Chicken,
    wallet: &Wallet,
) {
    // `:223-231`: the ageing `chictime` gates, which nothing in C ever raises.
    if chicken.chictime >= 200 {
        chicken.weight -= 5;
        chicken.clean += 3;
        if chicken.tiredstrong > 2 {
            chicken.tiredstrong -= 2;
        }
    }
    if chicken.weight < 0 {
        // `:232-235` comes before the screen: a chicken already too thin does not get one.
        death(term, session, path, chicken).await;
    }

    screen::clrtobot(term, 1);
    term.print(&format!(
        "\x1b[33mName:{}\x1b[m  \x1b[45mAge :{}岁\x1b[m  重量:{}  食物:{}  零食:{}  疲劳:{}  便便:{}\r\n  生日:{}月{}日  糖糖:{:>8}  快乐度:{}  满意度:{}",
        String::from_utf8_lossy(&chicken.name),
        chicken.age,
        chicken.weight,
        chicken.food,
        chicken.zfood,
        chicken.tiredstrong,
        chicken.clean,
        chicken.month,
        chicken.day,
        wallet.balance(),
        chicken.happy,
        chicken.satis
    ));

    term.moveto(3, 0);
    if chicken.age <= 16 {
        // The `switch` of `:256-384` has no `default`, and no `case` for a negative age: C leaves
        // the picture out entirely.
        if let Some(picture) = picture(chicken.age) {
            term.print(picture);
        }
    } else {
        term.print(PICTURE_MONSTER);
    }

    if chicken.clean > 10 {
        term.moveto(10, 30);
        term.print("便便好多..臭臭...");
        if chicken.clean > 15 {
            // `:408-409`: the death happens mid-warning, and the rows below it still print.
            death(term, session, path, chicken).await;
        }
        screen::press_any_key(term).await;
    }

    term.moveto(17, 0);
    term.print(
        "\x1b[32m[1]-吃饭     [2]-吃零食   [3]-清理鸡舍   [4]-跟小鸡猜拳  [5]-目前战绩\x1b[m",
    );
    term.print("\r\n\x1b[32m[6]-买鸡饲料$20  [7]-买零食$30  [8]-吃大补丸  [9]-卖鸡喔 \x1b[m");
}

/// The eight `case` groups of `:256-384`, in the ages they cover.
fn picture(age: i32) -> Option<&'static str> {
    match age {
        0 | 1 => Some(PICTURE_0),
        2 | 3 => Some(PICTURE_2),
        4 | 5 => Some(PICTURE_4),
        6 | 7 => Some(PICTURE_6),
        8 | 9 | 10 => Some(PICTURE_8),
        11 | 12 => Some(PICTURE_11),
        13 | 14 => Some(PICTURE_13),
        15 | 16 => Some(PICTURE_15),
        _ => None,
    }
}

/// What one [`ask_command`] read produced.
enum Command {
    /// The printable byte the reader typed.
    Key(u8),
    /// `CR` or `ESC`: no command, the menu just redraws (`:439-442`).
    None,
    /// The window changed; the fixed layout has to be repainted at the new size (`:431-434`).
    Resize,
    /// An idle timeout or a gone client (`:435-438`).
    Lost,
}

/// `ask_command` (`:421-458`): one key, echoed, with a window change handed back to the caller —
/// unlike `get_data`, whose prompt cannot paint a layout at a new size.
async fn ask_command(term: &mut Terminal) -> Command {
    term.reset_input().await;

    while !term.is_exiting() {
        match term.read_key_wait(MAX_USER_IDLE_TIME.min(60)).await {
            KEY_RESIZE => return Command::Resize,
            KEY_TIMEOUT | KEY_NULL => return Command::Lost,
            CR | KEY_ESC => return Command::None,
            LF | 0 => continue,
            ch if (0x20..=0xff).contains(&ch) && ch != 0x7f => {
                term.print_bytes(&[ch as u8]);
                iflush(term).await;
                return Command::Key(ch as u8);
            }
            _ => {}
        }
    }

    Command::Lost
}

/// `select_menu` (`:460-739`): the help bar, the question, and one action per answer.
async fn select_menu(
    term: &mut Terminal,
    session: &mut Session,
    path: &Path,
    chicken: &mut Chicken,
    wallet: &mut Wallet,
) -> i32 {
    // `:464-467`: `ptime` is read once, before the loop, which is the second the `猜拳` bonus of
    // `:626` is taken from however many actions follow.
    let opened = Local::now();
    let mut loop_open = true;

    while !session.state.is_exiting() && loop_open {
        if term.screen().take() || term.too_small() {
            // `:473-484`: a narrower client would wrap the fixed layout; the size may already
            // be recorded even when a pause or prompt consumed the resize event.
            if screen::screen_wait_min_size(term).await < 0 {
                return 0;
            }
            screen::clearscr(term);
            show_chicken(term, session, path, chicken, wallet).await;
        }

        // `:485-490`: the help bar, then the question with its line cleared first.
        term.moveto(23, 0);
        term.print("\x1b[0;46;31m  使用帮助  \x1b[0;47;34m c 改名字   k 杀鸡   t 消除非疲劳($50)   q 退出     \x1b[m");
        term.moveto(22, 1);
        term.clrtoeol();
        term.print("要做些什么呢?: ");
        iflush(term).await;

        let answer = match ask_command(term).await {
            Command::Resize => {
                // `:494-504`: a narrower client would wrap the fixed layout.
                if screen::screen_wait_min_size(term).await < 0 {
                    return 0;
                }
                screen::clearscr(term);
                show_chicken(term, session, path, chicken, wallet).await;
                continue;
            }
            // `:505-508`: a timeout leaves the menu with no save beyond the one `chicken_main` does.
            Command::Lost => return 0,
            Command::None => b'\0',
            Command::Key(key) => key,
        };

        // `:510-516`: the access time, then the heartbeat that keeps `CHICKEN` as the action.
        session.last_access_tm = session::now();
        if let Err(err) = session.online_update(None).await {
            tracing::error!("user_online_update(NULL) error: {err}");
        }

        if chicken.tiredstrong > 20 {
            // `:518-524`: the rest is painted and then the action runs anyway.
            screen::clearscr(term);
            term.moveto(15, 30);
            term.print("呜~~~小鸡会累坏的...要先去休息一下..");
            term.print("\r\n\r\n休    养     中");
        }

        loop_open = handle_key(
            term,
            session,
            path,
            chicken,
            wallet,
            answer,
            opened.second() as i32,
        )
        .await;

        if loop_open {
            show_chicken(term, session, path, chicken, wallet).await;
        }
    }

    0
}

/// The `switch (inbuf[0])` of `:525-731`. The return is C's `loop`: only `q` of `:728-730` stops
/// the redraw of `:733-736`.
async fn handle_key(
    term: &mut Terminal,
    session: &mut Session,
    path: &Path,
    chicken: &mut Chicken,
    wallet: &mut Wallet,
    answer: u8,
    opened_second: i32,
) -> bool {
    match answer {
        b'1' => {
            if chicken.food <= 0 {
                pressany(term, 5).await;
                return true;
            }
            screen::clrtobot(term, 10);
            term.moveto(10, 0);
            term.print(SCENE_EAT);
            pressany(term, 0).await;
            iflush(term).await;

            chicken.food -= 1;
            chicken.tiredstrong += 1;
            chicken.satis += 1;
            // `:550-557`: a young chicken gains by how young it is.
            chicken.weight += if chicken.age < 5 { 5 - chicken.age } else { 1 };

            if chicken.weight > 100 {
                too_heavy(term, "太重了啦..肥鸡~~你想撑死鸡啊？....哇咧○●××").await;
            }
            if chicken.weight > 150 {
                too_heavy(term, "鸡撑晕了~~").await;
            }
            if chicken.weight > 200 {
                // `:570-573`: no message, just the two rows `death` prints.
                death(term, session, path, chicken).await;
            }
        }
        b'2' => {
            if chicken.zfood <= 0 {
                pressany(term, 5).await;
                return true;
            }
            screen::clrtobot(term, 10);
            term.moveto(10, 0);
            term.print(SCENE_SNACK);
            pressany(term, 1).await;

            chicken.zfood -= 1;
            chicken.tiredstrong += 1;
            chicken.happy += 1;
            chicken.weight += 2;
            if chicken.weight > 100 {
                too_heavy(term, "太重了啦..肥鸡~~").await;
            }
            if chicken.weight > 200 {
                death(term, session, path, chicken).await;
            }
        }
        b'3' => {
            screen::clrtobot(term, 10);
            term.moveto(10, 0);
            term.print(SCENE_CLEAN);
            pressany(term, 2).await;
            chicken.tiredstrong += 5;
            chicken.clean = 0;
        }
        b'4' => {
            guess(term, chicken, session::now() as u64).await;
            chicken.satis += opened_second % 2;
            chicken.tiredstrong += 1;
        }
        b'5' => {
            situ(term, chicken).await;
        }
        b'6' => {
            screen::clrtobot(term, 20);
            term.moveto(20, 0);
            if money::money_withdraw(session, wallet, 20).await <= 0 {
                // `:635-640`: `<= 0` covers `-1`, `-2` and the impossible `0` of `money.c:126-128`.
                term.print("糖果不足!!");
                screen::press_any_key(term).await;
                return true;
            }
            chicken.food += 5;
            term.print(&format!("\r\n食物有 \x1b[33;41m {} \x1b[m份", chicken.food));
            term.print(&format!(
                "   剩下 \x1b[33;41m {} \x1b[m糖",
                wallet.balance()
            ));
            screen::press_any_key(term).await;
        }
        b'7' => {
            screen::clrtobot(term, 20);
            term.moveto(20, 0);
            if money::money_withdraw(session, wallet, 30).await <= 0 {
                term.print("糖果不足!!");
                screen::press_any_key(term).await;
                return true;
            }
            chicken.zfood += 5;
            term.print(&format!(
                "\r\n零食有 \x1b[33;41m {} \x1b[m份",
                chicken.zfood
            ));
            term.print(&format!("  剩下 \x1b[33;41m {} \x1b[m糖", wallet.balance()));
            screen::press_any_key(term).await;
        }
        b'8' => {
            if chicken.oo > 0 {
                screen::clrtobot(term, 10);
                term.moveto(10, 0);
                term.print(SCENE_PILL);
                chicken.tiredstrong = 0;
                chicken.happy += 3;
                chicken.oo -= 1;
                pressany(term, 6).await;
                return true;
            }
            screen::clrtobot(term, 20);
            term.moveto(20, 4);
            term.print("没大补丸啦!!");
            screen::press_any_key(term).await;
        }
        b'9' => {
            if chicken.age < 5 {
                screen::clrtobot(term, 20);
                term.moveto(20, 4);
                term.print("太小了...不得贩售未成年小鸡.....");
                screen::press_any_key(term).await;
                return true;
            }
            sell(term, session, path, chicken, wallet).await;
        }
        b'k' => {
            death(term, session, path, chicken).await;
        }
        b't' => {
            if money::money_withdraw(session, wallet, 50).await <= 0 {
                screen::clrtobot(term, 20);
                term.moveto(20, 4);
                term.print("糖果不足!!");
                screen::press_any_key(term).await;
            } else {
                chicken.tiredstrong = 0;
            }
        }
        b'c' => {
            // `chicken.c:710-713`: the rename starts from the name the record already has.
            screen::clrline(term, 22, 22);
            let Some(typed) = screen::get_data(
                term,
                22,
                1,
                "帮小鸡取个好名字: ",
                &chicken.name,
                CHICKEN_NAME_LEN + 1,
                CHICKEN_NAME_LEN / 2,
                MAX_USER_IDLE_TIME,
            )
            .await
            else {
                return true;
            };
            if typed.is_empty() {
                return true;
            }
            let mut masked = typed.clone();
            if session.state.badwords().mask(&mut masked, b'*') == 0 {
                // `chicken.c:721-725`: a hit leaves the old name in place — unlike the naming loop, which asks
                // again.
                chicken.name = typed;
            }
        }
        b'q' => return false,
        // `chicken.c:731-736`: any other byte is no action at all, and the screen is redrawn.
        _ => {}
    }

    true
}

/// The two `moveto(9, 30)` warnings of `:560-562` and `:597-599`, which share everything but words.
async fn too_heavy(term: &mut Terminal, message: &str) {
    term.moveto(9, 30);
    term.print(message);
    screen::press_any_key(term).await;
}

/// `pressany` (`:770-781`): the status line over the menu, one key, and the line cleared again.
async fn pressany(term: &mut Terminal, index: usize) -> u32 {
    term.moveto(23, 0);
    term.print(&format!(
        "\x1b[33;46;1m                           \x1b[34m{}\x1b[37m                         \x1b[0m",
        CSTATE[index]
    ));
    iflush(term).await;
    let ch = screen::press_any_key_no_prompt(term, 60).await;
    term.moveto(23, 0);
    term.clrtoeol();
    iflush(term).await;
    ch
}

/// `iflush` (`:546`, `:775`, `:779`, `:790`): the flush C wants before it waits for a key.
async fn iflush(term: &mut Terminal) {
    if let Err(err) = term.flush().await {
        tracing::error!("io_flush() error: {err}");
    }
}

/// `guess` (`:783-852`). `-1` is the error input of `:793-796`, which `:625` throws away.
async fn guess(term: &mut Terminal, chicken: &mut Chicken, seed: u64) -> i32 {
    term.moveto(23, 0);
    term.print("[1]-剪刀 [2]-石头 [3]-布: ");
    term.clrtoeol();
    iflush(term).await;

    let ch = screen::press_any_key_no_prompt(term, 60).await;
    if ch != KEY_SCISSORS && ch != KEY_ROCK && ch != KEY_PAPER {
        return -1;
    }

    let com = opponent(seed);
    term.moveto(21, 35);
    term.print(match com {
        0 => "小鸡:剪刀",
        1 => "小鸡:石头",
        _ => "小鸡:布",
    });
    term.clrtoeol();

    term.moveto(19, 0);
    match ch {
        KEY_SCISSORS => {
            term.print("笨鸡---看我捡来的刀---");
            // `:822-827`.
            match com {
                0 => tie(term).await,
                1 => lose(term, chicken).await,
                _ => win_c(term, chicken).await,
            }
        }
        KEY_ROCK => {
            term.print("呆鸡---砸你一块石头!---");
            match com {
                0 => win_c(term, chicken).await,
                1 => tie(term).await,
                _ => lose(term, chicken).await,
            }
        }
        _ => {
            term.print("蠢鸡---送你一堆破布!---");
            match com {
                0 => lose(term, chicken).await,
                1 => win_c(term, chicken).await,
                _ => tie(term).await,
            }
        }
    }
    term.clrtoeol();

    screen::press_any_key(term).await;
    0
}

/// `srand((unsigned) time(NULL))` and `rand() % 3` (`:798-799`): one hand per second, three hands
/// in all. See the header note on why the mixing is the port's own.
fn opponent(seed: u64) -> i32 {
    let mut state = seed | 1;
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    (state % 3) as i32
}

/// `win_c` (`:854-863`): the player's win, which is the chicken's loss.
async fn win_c(term: &mut Terminal, chicken: &mut Chicken) {
    chicken.winn += 1;
    screen::clrtobot(term, 20);
    term.moveto(20, 0);
    term.print(VERDICT_WIN);
}

/// `tie` (`:865-873`): C's `tie(void)` moves no counter, so it takes no record.
async fn tie(term: &mut Terminal) {
    screen::clrtobot(term, 20);
    term.moveto(20, 0);
    term.print(VERDICT_TIE);
}

/// `lose` (`:875-884`): the chicken wins, and is happier for it.
async fn lose(term: &mut Terminal, chicken: &mut Chicken) {
    chicken.losee += 1;
    chicken.happy += 2;
    screen::clrtobot(term, 20);
    term.moveto(20, 0);
    term.print(VERDICT_LOSE);
}

/// `situ` (`:886-902`): the record, printed from both sides, and one of the two comments on it.
async fn situ(term: &mut Terminal, chicken: &Chicken) {
    screen::clrtobot(term, 16);
    term.moveto(16, 0);
    term.print("           ");
    term.moveto(17, 0);
    term.print(&format!(
        "你:\x1b[44m {}胜 {}负\x1b[m                   ",
        chicken.winn, chicken.losee
    ));
    term.moveto(18, 0);
    term.print(&format!(
        "鸡:\x1b[44m {}胜 {}负\x1b[m                   ",
        chicken.losee, chicken.winn
    ));

    if chicken.winn >= chicken.losee {
        pressany(term, 4).await;
    } else {
        pressany(term, 3).await;
    }
}

/// `death` (`:741-768`): the log line, two rows of text, the record deleted, and a new egg hatched
/// in its place — the name asked in the middle of whatever action called this, because in C the
/// globals are simply overwritten.
async fn death(term: &mut Terminal, session: &mut Session, path: &Path, chicken: &mut Chicken) {
    let now = Local::now();

    screen::clearscr(term);
    screen::clrtobot(term, 5);

    if append_log(
        session,
        &format!(
            "\x1b[32m{}\x1b[m 在 \x1b[34;43m[{}/{}  {}:{:02}]\x1b[m  的小鸡 \x1b[33m{}  \x1b[36m挂了~~\x1b[m \r\n",
            session.username,
            i64::from(now.month0()) + 1,
            now.day(),
            now.hour(),
            now.minute(),
            String::from_utf8_lossy(&chicken.name)
        ),
    )
    .is_err()
    {
        tracing::error!("Error!!cannot open file '{LOG_FILE}'!");
        return;
    }

    term.print("呜...小鸡挂了....");
    term.print("\r\n笨史了...赶出系统...");
    screen::press_any_key(term).await;

    // `:764-765`: the file goes, and `load_chicken` hatches a new one over the top of it.
    let _ = std::fs::remove_file(path);
    if let Some(fresh) = load_chicken(term, session, path).await {
        *chicken = fresh;
    }
}

/// `sell` (`:904-958`). The return codes of `-1` (`:926-933`), `-2` (`:935-941`, `:943-947`) and
/// `0` are all thrown away by `:690`.
async fn sell(
    term: &mut Terminal,
    session: &mut Session,
    path: &Path,
    chicken: &mut Chicken,
    wallet: &mut Wallet,
) -> i32 {
    let now = Local::now();

    // `:917-921`: happiness, satisfaction, weight, age, and a bonus decided by the second the
    // screen opened the question in.
    let sel = price(
        chicken.happy,
        chicken.satis,
        chicken.weight,
        chicken.age,
        now.second() as i32,
    );

    screen::clrtobot(term, 20);
    term.moveto(20, 0);
    term.print(&format!("小鸡值\x1b[33;45m$$ {sel} \x1b[m糖糖"));

    let Some(typed) = screen::get_data(
        term,
        19,
        1,
        "真的要卖掉小鸡?[y/N]",
        b"",
        2,
        1,
        MAX_USER_IDLE_TIME,
    )
    .await
    else {
        return -1;
    };
    if typed.first().copied() != Some(KEY_YES) {
        // `:930-933`: `N`, an empty answer and `Yes` all refuse; only a lowercase `y` sells.
        return -1;
    }

    if money::money_deposit(session, wallet, sel).await <= 0 {
        tracing::error!("Cannot deposit money {sel}");
        term.moveto(21, 0);
        term.print("无法存钱，放弃交易！");
        return -2;
    }

    if append_log(
        session,
        &format!(
            "\x1b[32m{}\x1b[m 在 \x1b[34;43m[{}/{}  {}:{:02}]\x1b[m  把小鸡 \x1b[33m{}  \x1b[31m以 \x1b[37;44m{sel}\x1b[m \x1b[31m糖果卖了\x1b[m\r\n",
            session.username,
            i64::from(now.month0()) + 1,
            now.day(),
            now.hour(),
            now.minute(),
            String::from_utf8_lossy(&chicken.name)
        ),
    )
    .is_err()
    {
        tracing::error!("Error!!cannot open file '{LOG_FILE}'!");
        return -2;
    }

    screen::clearscr(term);
    let _ = std::fs::remove_file(path);
    if let Some(fresh) = load_chicken(term, session, path).await {
        *chicken = fresh;
    }

    0
}

/// The sum of `:917-921`, in the order C adds it.
fn price(happy: i32, satis: i32, weight: i32, age: i32, second: i32) -> i32 {
    let mut sel = 0;
    sel += happy * 10;
    sel += satis * 7;
    sel += (second % 9) * 10;
    sel += weight;
    sel += age * 10;
    sel
}

/// The `fopen(LOG_FILE, "a")` and `fprintf` of `:208-216`, `:751-759` and `:943-951`: one
/// appended line in the directory every player shares.
fn append_log(session: &Session, text: &str) -> std::io::Result<()> {
    let path = session.root.join(LOG_FILE);
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    file.write_all(text.as_bytes())
}

#[cfg(test)]
#[path = "../tests/test_chicken.rs"]
mod tests;
