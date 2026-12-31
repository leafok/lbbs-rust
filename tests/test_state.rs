/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;

#[test]
fn the_shared_state_crosses_task_boundaries() {
    // Every client task is handed `Arc<AppState>`, so the tables behind the locks have to
    // be shareable. This fails the moment a `Rc`/`RefCell` reaches into them.
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<AppState>();
}

#[test]
fn a_poisoned_lock_still_serves_state() {
    let lock = RwLock::new(7u32);
    let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let _guard = write(&lock);
        panic!("a client task died holding the board");
    }));
    assert!(panicked.is_err());

    // The daemon would have left the same torn segment mapped into every child, so the
    // port keeps the data and carries on.
    assert_eq!(*read(&lock), 7);
}

fn state() -> AppState {
    let config = Config::default();
    let db = Db::detached(&config.db);
    AppState::new(config, db)
}

/// A `TOPMENU` of `count` items, which is what the reload path swaps. `..` is the only
/// submenu reference that needs no target menu.
fn topmenu(count: usize) -> MenuSet {
    let mut items = String::new();
    for _ in 0..count {
        items.push_str("!.. 4, 5, 0, 0, \"Up\", \"(U) up\"\n");
    }
    let data = format!("%S_MAIN\n welcome\n%\n%menu TOPMENU\nscreen 1, 0, S_MAIN\n{items}%\n");
    MenuSet::parse(data.as_bytes()).expect("the fixture must parse")
}

/// The item count of the `TOPMENU` in a published set.
fn topmenu_len(set: &MenuSet) -> usize {
    set.menu(set.menu_by_name("TOPMENU").unwrap())
        .unwrap()
        .items
        .len()
}

#[tokio::test]
async fn a_published_menu_replaces_the_previous_one() {
    let state = state();
    assert_eq!(state.menus().menus.len(), 0);

    state.publish_menus(topmenu(1));
    assert_eq!(topmenu_len(&state.menus()), 1);

    // A task holding the old Arc is not disturbed by the swap.
    let held = state.menus();
    state.publish_menus(topmenu(2));
    assert_eq!(topmenu_len(&held), 1);
    assert_eq!(topmenu_len(&state.menus()), 2);
}

#[tokio::test]
async fn the_limits_are_clamped_the_way_load_conf_does() {
    let state = state();
    state.publish_limits(0, usize::MAX);
    assert_eq!(state.limits(), (1, crate::paths::MAX_CLIENT_PER_IP_LIMIT));

    state.publish_limits(50, 7);
    assert_eq!(state.limits(), (50, 7));
}

#[tokio::test]
async fn exiting_wakes_a_task_waiting_for_the_shutdown() {
    let state = Arc::new(state());
    let waiting = {
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            state.shutdown().await;
            state.is_exiting()
        })
    };

    state.exit();
    assert!(waiting.await.unwrap());
}

#[tokio::test]
async fn a_task_that_arrives_after_the_exit_does_not_hang() {
    let state = state();
    state.exit();
    // C's children saw the flag through shared memory, so a late child never waited for a
    // signal that had already been sent.
    state.shutdown().await;
}

#[tokio::test]
async fn the_badwords_are_swapped_as_a_whole() {
    let state = state();
    assert_eq!(state.badwords().patterns, 0);

    state.publish_badwords(Badwords::empty());
    assert_eq!(state.badwords().patterns, 0);
}

#[tokio::test]
async fn a_run_ends_with_what_the_loops_recorded() {
    // `net_server.c:645` starts at 0 and `860`/`872` record the give-up; `common.c:204` is a
    // second, separate flag — a stop that abandoned a process still leaves happily.
    let state = state();
    assert_eq!(
        state.server_status(),
        0,
        "a run that never gave up reports 0"
    );
    assert!(
        !state.is_shutdown_incomplete(),
        "an orderly drain is not an incomplete one"
    );
    state.mark_shutdown_incomplete();
    assert!(state.is_shutdown_incomplete());
    assert_eq!(
        state.server_status(),
        0,
        "an abandoned process is not a failed start"
    );
    state.server_gave_up(-2);
    assert_eq!(state.server_status(), -2);
}

/// `load_file()` (`c94eedb`): the `.eaw` sibling is preloaded beside its base, so a session
/// reads one cache entry or the other by its own width mode.
#[tokio::test]
async fn data_files_cache_their_eaw_sibling() {
    let root = std::env::temp_dir().join(format!("lbbs_state_eaw_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let screen = crate::paths::DATA_WELCOME();
    std::fs::create_dir_all(root.join(screen).parent().unwrap()).unwrap();
    std::fs::write(root.join(screen), b"base\n").unwrap();
    std::fs::write(
        root.join(format!("{screen}{}", crate::paths::FILE_VARIANT_SUFFIX)),
        b"variant\n",
    )
    .unwrap();

    let state = state();
    let failed = state.load_data_files(&root);
    assert_eq!(state.data_file(screen).unwrap(), b"base\n");
    assert_eq!(
        state
            .data_file(&format!("{screen}{}", crate::paths::FILE_VARIANT_SUFFIX))
            .unwrap(),
        b"variant\n",
        "the variant is cached under its own name"
    );
    assert!(
        !failed.is_empty(),
        "the other startup files are absent from this root"
    );

    let _ = std::fs::remove_dir_all(&root);
}
