/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;
use crate::term::{ByteIo, Pipe};
use std::path::PathBuf;
use std::time::Duration;

/// The editor's leave key, which is what the prompt after it is answered with.
const CTRL_W: u8 = 0x17;

/// A site root with nothing in it but the directories the eleven paths need: the screens under
/// `var/data`, the configuration files under `conf/`.
fn root(name: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!("lbbs-datamgr-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(DATA_WELCOME()).parent().unwrap()).unwrap();
    std::fs::create_dir_all(root.join(CONF_BBSNET()).parent().unwrap()).unwrap();
    root
}

/// The offline session, moved out to `root` so the page has a site to read and write.
fn test_session(root: &Path) -> Session {
    let mut session = crate::session::offline_session();
    session.root = root.to_path_buf();
    session
}

/// The screen the page leaves behind. Every step of the script is pushed a quarter second
/// after the one before it, because [`screen::get_data`] and [`screen::press_any_key`] both
/// empty the input before they ask: a script fed at once is a script nobody was asking for.
async fn run(root: &Path, script: &[&[u8]]) -> String {
    let (mut client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let mut session = test_session(root);

    tokio::time::timeout(Duration::from_secs(15), async {
        tokio::join!(data_file_mgr(&mut term, &mut session), async {
            for step in script {
                tokio::time::sleep(Duration::from_millis(250)).await;
                client.push(step);
            }
        });
    })
    .await
    .expect("the page ends on its keys");
    let _ = term.flush().await;
    String::from_utf8_lossy(&client.take_available()).into_owned()
}

fn count(screen: &str, needle: &str) -> usize {
    screen.match_indices(needle).count()
}

/// A number that is not one of the eleven is C's first `return REDRAW`: the list is drawn, the
/// answer is read and nothing is opened, so nothing is created either.
#[tokio::test]
async fn a_number_past_the_list_is_answered_with_the_list() {
    let root = root("number");
    std::fs::write(root.join(DATA_WELCOME()), "欢迎回来\n").unwrap();

    let screen = run(&root, &[b"12\r"]).await;
    assert!(screen.contains("数据文件列表: "), "{screen}");
    assert!(screen.contains(" 1. 进站欢迎"), "{screen}");
    assert!(screen.contains("11. 穿梭配置"), "{screen}");
    assert!(screen.contains("请输入需要编辑的文件编号: "), "{screen}");
    assert_eq!(
        std::fs::read(root.join(DATA_WELCOME())).unwrap(),
        "欢迎回来\n".as_bytes()
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// An entry that is not a file on this site — the shuttle configuration of the last row — is
/// C's second `return REDRAW` (`data_file_mgr.c:89-92`), with `open(data_file_list[i].path)` named in the log.
#[tokio::test]
async fn a_file_that_is_not_there_writes_nothing() {
    let root = root("missing");
    std::fs::write(root.join(DATA_WELCOME()), "欢迎回来\n").unwrap();

    let screen = run(&root, &[b"11\r"]).await;
    assert!(!screen.contains("再编辑"), "{screen}");
    assert!(!root.join(CONF_BBSNET()).exists());
    std::fs::remove_dir_all(&root).unwrap();
}

/// A directory where a data file should be, C's case #8, is refused at the same `open` before
/// the editor — here `read` answers the way C's `mmap` does.
#[tokio::test]
async fn a_directory_is_refused_like_a_missing_file() {
    let root = root("directory");
    std::fs::create_dir(root.join(CONF_BWF())).unwrap();

    let screen = run(&root, &[b"10\r"]).await;
    assert!(!screen.contains("再编辑"), "{screen}");
    assert!(root.join(CONF_BWF()).is_dir());
    std::fs::remove_dir_all(&root).unwrap();
}

/// The whole round trip: `(S)` before anything has been previewed is not an answer, `CR`
/// previews what the editor holds, `ESC` leaves the pager, and `(S)` after that writes the one
/// file of the table and says a reload is what makes it count.
#[tokio::test]
async fn a_saved_edit_lands_on_the_listed_file() {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    let root = root("save");
    std::fs::write(root.join(DATA_WELCOME()), "欢迎回来\n").unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(
        root.join(DATA_WELCOME()),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();

    let screen = run(&root, &[b"1\r", b"HELLO\r", &[CTRL_W], b"S", b" "]).await;

    // The preview step is gone (`167e72a`): `ESC P` inside the editor shows the same thing, so
    // the question below it offers save, cancel and edit again from the first draw.
    assert!(
        screen.contains("(S)保存, (C)取消 or (E)再编辑? [E]: "),
        "{screen}"
    );
    assert!(
        screen.contains("修改已完成，需要重新加载配置后才会生效..."),
        "{screen}"
    );

    let saved = std::fs::read(root.join(DATA_WELCOME())).unwrap();
    let text = String::from_utf8_lossy(&saved).into_owned();
    assert!(
        text.contains("HELLO") && text.contains("欢迎回来"),
        "{text:?}"
    );

    // The mode `0640` is what C asks `open` for, and a mode argument only counts on create:
    // the file that was already there keeps the `0600` it was given. `v1.14.6` retired the
    // `.user` copy, so the listed file is all there is to look at. There is no mode to ask on
    // Windows, so only the bytes above are checked there.
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(root.join(DATA_WELCOME()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// The save of C's case #7 (`test_data_file_mgr.c`): a file no longer writable is refused by
/// the `open` of `:188`, the completion notice never prints, and the text on disk survives.
#[tokio::test]
#[cfg(unix)]
async fn a_read_only_file_survives_a_refused_save() {
    use std::os::unix::fs::PermissionsExt;

    let root = root("read-only");
    std::fs::write(root.join(DATA_WELCOME()), "hello\n").unwrap();
    std::fs::set_permissions(
        root.join(DATA_WELCOME()),
        std::fs::Permissions::from_mode(0o444),
    )
    .unwrap();

    let screen = run(&root, &[b"1\r", &[CTRL_W], b"S"]).await;

    assert!(
        !screen.contains("修改已完成，需要重新加载配置后才会生效..."),
        "{screen}"
    );
    assert_eq!(
        std::fs::read(root.join(DATA_WELCOME())).unwrap(),
        b"hello\n"
    );
    std::fs::set_permissions(
        root.join(DATA_WELCOME()),
        std::fs::Permissions::from_mode(0o644),
    )
    .unwrap();
    std::fs::remove_dir_all(&root).unwrap();
}

/// `(E)` re-enters the editor, and the answer line after it is the plain one again — the
/// `previewed = 0` of `:144`.
#[tokio::test]
async fn editing_again_reenters_the_editor_and_cancels() {
    let root = root("re-edit");
    std::fs::write(root.join(DATA_WELCOME()), "欢迎回来\n").unwrap();

    let screen = run(&root, &[b"1\r", &[CTRL_W], b"E", &[CTRL_W], b"C", b" "]).await;

    // `E` runs the editor again and draws the one question a second time; the cancel behind it
    // still writes nothing.
    assert_eq!(
        count(&screen, "(S)保存, (C)取消 or (E)再编辑? [E]: "),
        2,
        "{screen}"
    );
    assert!(screen.contains("取消更改..."), "{screen}");
    assert_eq!(
        std::fs::read(root.join(DATA_WELCOME())).unwrap(),
        "欢迎回来\n".as_bytes()
    );
    std::fs::remove_dir_all(&root).unwrap();
}
