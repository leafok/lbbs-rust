/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;
use crate::menu::MenuReturn;
use crate::roster::Roster;
use crate::term::Pipe;

/// 2023-11-14, a date whose month abbreviation is three cells in any zone.
const NOW: i64 = 1_700_000_000;
const DAY: i64 = 86_400;

fn post(aid: i32) -> Article {
    Article {
        aid,
        sid: 1,
        uid: 1,
        username: format!("user{aid}"),
        nickname: format!("nick{aid}"),
        title: format!("title {aid}"),
        sub_dt: NOW - 60,
        visible: true,
        ..Article::default()
    }
}

fn reply(aid: i32, tid: i32) -> Article {
    let mut article = post(aid);
    article.tid = tid;
    article
}

fn marked(aid: i32, ontop: bool) -> Article {
    let mut article = post(aid);
    article.ontop = ontop;
    article
}

fn board_with(articles: &[Article]) -> Board {
    let mut board = Board::default();
    assert!(
        board
            .create_section(1, "test", "测试板", "master")
            .is_some()
    );
    for article in articles {
        board.append_article(article).expect("append");
    }
    board
}

/// The page's rows as aids, which is what the assertions are about.
fn aids(board: &Board, page: &Page) -> Vec<i32> {
    page.rows
        .iter()
        .map(|&art| board.article(art).expect("row").aid)
        .collect()
}

fn page_of(board: &Board, page_id: i32) -> Page {
    let section = board.section(1).expect("section");
    query_section(board, section, page_id, ROWS as i32).expect("page")
}

/// The rows a page answers with, and where its sticky tail starts.
#[test]
fn the_first_page_holds_twenty_rows_oldest_first() {
    let articles: Vec<Article> = (100..125).map(post).collect();
    let board = board_with(&articles);

    let page = page_of(&board, 0);
    assert_eq!(aids(&board, &page), (100..120).collect::<Vec<i32>>());
    assert_eq!(page.count(), 20);
    assert_eq!(page.ontop_start_offset, 20);

    let page = page_of(&board, 1);
    assert_eq!(aids(&board, &page), (120..125).collect::<Vec<i32>>());
    // Two indexed pages, no stickies, so the with-sticky count is the index count.
    assert_eq!(page.page_count, 2);
}

#[test]
fn the_stickies_follow_the_rows_of_the_last_page() {
    let articles: Vec<Article> = (100..121).map(|aid| marked(aid, aid < 102)).collect();
    let board = board_with(&articles);

    // The indexed pages still show every article, stickies included …
    let page = page_of(&board, 0);
    assert_eq!(page.count(), 20);

    // … and the last one repeats them at the end, in the sticky list's own order.
    let page = page_of(&board, 1);
    assert_eq!(aids(&board, &page), vec![120, 100, 101]);
    assert_eq!(page.ontop_start_offset, 1);
    assert_eq!(page.page_count, 2);
}

#[test]
fn a_full_page_leaves_the_stickies_to_the_page_after_it() {
    let articles: Vec<Article> = (100..140).map(|aid| marked(aid, aid >= 130)).collect();
    let board = board_with(&articles);

    let page = page_of(&board, 1);
    assert_eq!(page.count(), 20);
    assert_eq!(
        page.ontop_start_offset, 20,
        "no room for a sticky on a full page"
    );

    let page = page_of(&board, 2);
    assert_eq!(aids(&board, &page), (130..140).collect::<Vec<i32>>());
    assert_eq!(page.ontop_start_offset, 0, "the whole page is stickies");
}

#[test]
fn a_page_number_outside_the_index_reports_itself() {
    let articles: Vec<Article> = (100..105).map(post).collect();
    let board = board_with(&articles);
    let section = board.section(1).unwrap();

    assert!(matches!(
        query_section(&board, section, 1, ROWS as i32),
        Err(BrowseError::OutOfRange { sid: 1, page_id: 1 })
    ));
    assert!(matches!(
        query_section(&board, section, -1, ROWS as i32),
        Err(BrowseError::OutOfRange { page_id: -1, .. })
    ));
}

#[test]
fn an_empty_board_has_a_page_of_nothing() {
    let board = board_with(&[]);
    let page = page_of(&board, 0);
    assert_eq!(page.count(), 0);
    assert_eq!(page.ontop_start_offset, ROWS as i32);
}

/// `query_section_articles` takes the window size (`section_list_display.c:93`),
/// so a 30-row window's 26 rows per page hold a different set than the 20-row grid did.
#[test]
fn a_page_is_as_tall_as_the_window_it_is_drawn_in() {
    let articles: Vec<Article> = (100..145).map(post).collect();
    let board = board_with(&articles);
    let section = board.section(1).unwrap();

    let page = query_section(&board, section, 0, 26).expect("page 0");
    assert_eq!(page.count(), 26);
    assert_eq!(page.page_count, 2);
    assert_eq!(aids(&board, &page).first(), Some(&100));
    assert_eq!(aids(&board, &page).last(), Some(&125));

    let page = query_section(&board, section, 1, 26).expect("page 1");
    assert_eq!(page.count(), 19);
    assert_eq!(aids(&board, &page).last(), Some(&144));
}

/// `query_section_articles` appends the sticky list after the visible rows of the last page:
/// with the page partly full, the stickies that do not fit finish on the page after it.
#[test]
fn a_sticky_list_can_span_the_page_break() {
    let articles: Vec<Article> = (100..125).map(|aid| marked(aid, aid < 103)).collect();
    let board = board_with(&articles);
    let section = board.section(1).unwrap();

    // 25 indexed rows and three stickies are 28 rows over two 20-row pages.
    let page = query_section(&board, section, 0, ROWS as i32).expect("page 0");
    assert_eq!(aids(&board, &page), (100..120).collect::<Vec<i32>>());
    assert_eq!(page.ontop_start_offset, 20);

    let page = query_section(&board, section, 1, ROWS as i32).expect("page 1");
    // Five visible rows fill the page to 25, and the three stickies follow to 28.
    assert_eq!(page.count(), 8);
    assert_eq!(
        aids(&board, &page),
        vec![120, 121, 122, 123, 124, 100, 101, 102]
    );
    assert_eq!(page.ontop_start_offset, 5);
    assert_eq!(page.page_count, 2);
}

/// `section_list_locate` (`section_list_display.c:133`): a position counted twenty to the
/// page becomes the window's page and row, which is what `KEY_RESIZE` re-derives.
#[test]
fn a_twenty_row_index_position_maps_onto_the_window_grid() {
    assert_eq!(view_position(0, 0, 20), (0, 0));
    assert_eq!(view_position(1, 19, 20), (1, 19));
    assert_eq!(view_position(1, 19, 26), (1, 13));
    assert_eq!(view_position(2, 5, 24), (1, 21));
    assert_eq!(view_position(3, 0, 10), (6, 0));
}

/// `section_list_display.c:1028-1061`: the first key read applies the transport's new size,
/// answers `KEY_RESIZE`, and the list repaints at the new grid — the page is rebuilt around
/// the selected row, so a 30-row window shows 26 rows of the same page.
#[tokio::test]
async fn a_window_change_rebuilds_the_board_page_at_the_new_grid() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let articles: Vec<Article> = (100..126).map(post).collect();
    let mut session = crate::session::offline_session();
    *session.state.board_mut() = board_with(&articles);
    session.privs.g_priv |= S_LIST;
    session.state.publish_roster(Roster::default());

    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    // The transport records a taller window; the list's first key read takes it and the
    // redraw arm rebuilds the grid before the `←` from the client closes the screen.
    term.screen().set(30, 100);
    let keyed = type_later(client, 250, b"\x1b[D");

    let ended = tokio::time::timeout(
        Duration::from_secs(10),
        Listing::run(&mut term, &mut session, "test", 0),
    )
    .await
    .expect("the listing ends on its key");
    assert!(ended.is_ok(), "{ended:?}");
    let mut client = keyed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    assert_eq!(term.rows(), 30);
    // At 20 rows the first page ends at 119; the redraw at 26 rows brings 125 into view.
    assert!(drawn.contains("title 125"), "{drawn}");
}

/// The aids the listing currently holds, whether or not they match the pool any more: the rows
/// are only refreshed by [`Listing::query`], which is what `section_list_resync_grid` decides.
fn shown_aids(board: &Board, listing: &Listing) -> Vec<i32> {
    listing
        .rows
        .iter()
        .map(|&art| board.article(art).expect("row").aid)
        .collect()
}

/// `section_list_display.c:1028-1061` with the helper answering `0` (`108-111`): a window whose
/// row count is the one the page was built for repaints its frame and leaves the rows alone —
/// the re-read the old arm ran unconditionally is what C dropped.
#[tokio::test]
async fn a_wider_window_of_the_same_height_keeps_the_page_on_screen() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let articles: Vec<Article> = (100..126).map(post).collect();
    let board = board_with(&articles);
    let page = page_of(&board, 0);
    let mut listing = listing_on(&board, &page);

    let mut session = crate::session::offline_session();
    session.privs.g_priv |= S_LIST;
    session.state.publish_roster(Roster::default());
    *session.state.board_mut() = board;

    // The loader hid the head post after the page was read. Re-reading the page would drop it;
    // the rows on screen are the ones the listing was built with either way.
    session
        .state
        .board_mut()
        .set_article_visible(1, 100, false)
        .expect("hide the head post");

    let (mut client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    term.screen().set(24, 100);

    let flow = tokio::time::timeout(
        Duration::from_secs(5),
        listing.dispatch(&mut term, &mut session, SelectCmd::RedrawScreen),
    )
    .await
    .expect("the arm ends without a key")
    .expect("dispatch");
    assert_eq!(flow, Flow::Stay);
    // Nothing in the arm reads a key, so the frame is still in the terminal's buffer.
    let _ = term.flush().await;
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    assert!(
        drawn.contains("讨论区 [test]"),
        "the frame is repainted: {drawn}"
    );
    assert_eq!(listing.page_size, 20, "the grid the page was queried on");
    assert_eq!(
        shown_aids(&session.state.board(), &listing).first(),
        Some(&100),
        "no query ran, so the hidden post is still on the page"
    );
}

/// `section_list_display.c:1677-1689`: the prompt took a window resize, and since
/// `section_list_locate` maps the match onto the window's grid (`134`), a search that lands on
/// the page number the cursor already holds still re-reads its rows — the page itself moved.
#[tokio::test]
async fn a_search_answered_in_a_taller_window_requeries_on_the_new_grid() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let articles: Vec<Article> = (100..145).map(post).collect();
    let board = board_with(&articles);
    let section = board.section(1).unwrap();
    let page = query_section(&board, section, 1, ROWS as i32).expect("page 1");
    let mut listing = listing_on(&board, &page);
    listing.page_id = 1;
    listing.selected = 0;

    let mut session = crate::session::offline_session();
    session.privs.g_priv |= S_LIST;
    session.state.publish_roster(Roster::default());
    *session.state.board_mut() = board;

    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    // The 30-row window the prompt absorbs: 26 list rows, where position 21 is on page 0.
    term.screen().set(30, 100);
    let typed = type_later(client, 250, b"121\r");

    let flow = tokio::time::timeout(
        Duration::from_secs(5),
        listing.dispatch(
            &mut term,
            &mut session,
            SelectCmd::ScanArticleForwardByTitle,
        ),
    )
    .await
    .expect("the scan ends on its key")
    .expect("dispatch");
    assert_eq!(flow, Flow::Stay);
    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    assert!(drawn.contains("↓搜寻标题: "), "the prompt: {drawn}");
    assert_eq!((listing.page_id, listing.selected), (0, 21));
    assert_eq!(listing.page_size, 26);
    let shown = shown_aids(&session.state.board(), &listing);
    assert_eq!(
        shown.first(),
        Some(&100),
        "page 0 of the new grid: {shown:?}"
    );
    assert_eq!(shown.len(), 26);
}

/// `section_list_display.c:1703-1709`: the repaint follows the read, not the match, so a search
/// cancelled at the prompt still puts the heading back over the notice the resize left there.
#[tokio::test]
async fn a_cancelled_search_repaints_the_heading_the_prompt_overwrote() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let articles: Vec<Article> = (100..126).map(post).collect();
    let board = board_with(&articles);
    let page = page_of(&board, 0);
    let mut listing = listing_on(&board, &page);

    let mut session = crate::session::offline_session();
    session.privs.g_priv |= S_LIST;
    session.state.publish_roster(Roster::default());
    *session.state.board_mut() = board;

    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    term.screen().set(30, 100);
    let typed = type_later(client, 250, b"\x1b");

    let flow = tokio::time::timeout(
        Duration::from_secs(5),
        listing.dispatch(
            &mut term,
            &mut session,
            SelectCmd::ScanArticleBackwardByTitle,
        ),
    )
    .await
    .expect("the cancelled prompt ends on its key")
    .expect("dispatch");
    assert_eq!(flow, Flow::Stay, "nothing was searched for");
    let mut client = typed.await.unwrap();
    // The repaint the fix adds is written after the prompt's last flush.
    let _ = term.flush().await;
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    let prompt = drawn.find("↑搜寻标题: ");
    let heading = drawn.rfind("讨论区 [test]");
    assert!(
        matches!((prompt, heading), (Some(p), Some(h)) if h > p),
        "the heading is repainted after the prompt: {drawn}"
    );
    assert!(
        heading > prompt,
        "the heading is repainted after the prompt: {drawn}"
    );
    assert_eq!(
        shown_aids(&session.state.board(), &listing).first(),
        Some(&100),
        "the abandoned search re-read nothing"
    );
}

/// `locate_article_in_section` with `direction == 0`, the page and visible row of a post.
#[test]
fn locate_names_the_page_and_row_of_a_post() {
    let articles: Vec<Article> = (100..130).map(post).collect();
    let board = board_with(&articles);
    let section = board.section(1).unwrap();

    let located = locate_article(
        &board,
        section,
        board.article_index(123).unwrap(),
        0,
        0,
        Backend::Leafok,
    )
    .expect("located");
    assert_eq!(located.page_id, 1);
    assert_eq!(located.offset, 3);
    // Page 1 is the last indexed one, which carries the sticky tail in its count.
    assert_eq!(located.count, 10);
}

#[test]
fn locate_reports_nothing_when_the_walk_leaves_the_thread() {
    let articles: Vec<Article> = (100..105).map(post).collect();
    let board = board_with(&articles);
    let section = board.section(1).unwrap();
    let art = |aid: i32| board.article_index(aid).unwrap();

    // Every topic head stands alone, so a step in either direction has nowhere to go.
    assert_eq!(
        locate_article(&board, section, art(102), 1, 1, Backend::Leafok),
        None
    );
    assert_eq!(
        locate_article(&board, section, art(102), -1, 1, Backend::Leafok),
        None
    );
    // A direction C never asks for keeps its aid at zero.
    assert_eq!(
        locate_article(&board, section, art(102), 2, 1, Backend::Leafok),
        None
    );
    // … and row 0 of the page is where a plain locate of an existing post lands.
    assert_eq!(
        locate_article(&board, section, art(100), 0, 0, Backend::Leafok)
            .map(|l| (l.page_id, l.offset)),
        Some((0, 0))
    );
}

/// The topic walks, which is what `=` and `\` do inside the reader.
#[test]
fn the_topic_walk_counts_only_the_posts_of_its_thread() {
    let articles = vec![
        post(100),
        reply(101, 100),
        post(102),
        reply(103, 100),
        reply(104, 100),
    ];
    let board = board_with(&articles);
    let section = board.section(1).unwrap();
    let art = |aid: i32| board.article_index(aid).unwrap();

    // Forward one step from the topic head lands on its first reply; the thread's own
    // post 102, which sits between them in the board, is not part of the walk.
    let located = locate_article(&board, section, art(100), 1, 1, Backend::Leafok).expect("next");
    assert_eq!((located.page_id, located.offset), (0, 1));

    // Backward from the first reply reaches the head.
    let located = locate_article(&board, section, art(101), -1, 1, Backend::Leafok).expect("prior");
    assert_eq!((located.page_id, located.offset), (0, 0));

    // A whole step finds the newest visible post of the thread.
    let located = locate_article(
        &board,
        section,
        art(100),
        1,
        ARTICLE_LIMIT_PER_SECTION,
        Backend::Leafok,
    )
    .expect("last of thread");
    assert_eq!((located.page_id, located.offset), (0, 4));

    // Nothing newer, nothing older: the walk comes back to the row it was asked from,
    // which C folds into "not found".
    assert_eq!(
        locate_article(&board, section, art(104), 1, 1, Backend::Leafok),
        None
    );
    assert_eq!(
        locate_article(&board, section, art(100), -1, 1, Backend::Leafok),
        None
    );
}

#[test]
fn a_hidden_post_is_stepped_over_inside_the_thread() {
    let articles = vec![post(100), reply(101, 100), reply(102, 100)];
    let mut board = board_with(&articles);
    board.set_article_visible(1, 101, false).expect("hide");

    let section = board.section(1).unwrap();
    let located = locate_article(
        &board,
        section,
        board.article_index(100).unwrap(),
        1,
        1,
        Backend::Leafok,
    )
    .expect("next visible");
    assert_eq!((located.page_id, located.offset), (0, 1));
}

#[test]
fn the_newest_visible_post_is_walked_back_from_the_tail() {
    let mut articles: Vec<Article> = (100..110).map(post).collect();
    for article in &mut articles[5..] {
        article.visible = false;
    }
    let board = board_with(&articles);
    let section = board.section(1).unwrap();

    assert_eq!(
        last_article(&board, section).map(|art| board.article(art).unwrap().aid),
        Some(104)
    );

    // A board with nothing to show has no last article, which is C's `0`.
    let hidden: Vec<Article> = (200..205)
        .map(|aid| Article {
            aid,
            sid: 1,
            visible: false,
            ..Article::default()
        })
        .collect();
    let board = board_with(&hidden);
    assert_eq!(last_article(&board, board.section(1).unwrap()), None);
}

#[test]
fn scan_unread_wraps_over_the_end_of_the_list() {
    let mut articles: Vec<Article> = (100..105).map(post).collect();
    for article in &mut articles {
        article.uid = 2;
    }
    articles[1].uid = 1; // this reader's own post, which C counts as read
    let board = board_with(&articles);

    let view_log = ViewLog::from_base(1, vec![100, 102]);
    let art = |aid: i32| board.article_index(aid).unwrap();

    // From 100: 101 is the reader's own, 102 is already read, so 103 answers.
    assert_eq!(
        scan_unread(&board, art(100), 1, &view_log).map(|a| board.article(a).unwrap().aid),
        Some(103)
    );
    // From 104 the walk wraps to the head and passes the same three posts again, so it
    // answers 103 as well — the wrap only matters for the newest row not being last.
    assert_eq!(
        scan_unread(&board, art(104), 1, &view_log).map(|a| board.article(a).unwrap().aid),
        Some(103)
    );
    // … and a reader who has seen everything gets nothing.
    let all = ViewLog::from_base(1, vec![100, 102, 103, 104]);
    assert_eq!(scan_unread(&board, art(104), 1, &all), None);
}

#[test]
fn the_author_scan_follows_the_direction_of_the_key() {
    let mut articles: Vec<Article> = (100..106).map(post).collect();
    articles[2].uid = 7;
    articles[2].username = "someone".into();
    articles[4].username = "Someone".into();
    let board = board_with(&articles);
    let art = |aid: i32| board.article_index(aid).unwrap();

    assert_eq!(
        scan_by_uid(&board, art(100), 1, 7).map(|a| board.article(a).unwrap().aid),
        Some(102)
    );
    assert_eq!(scan_by_uid(&board, art(102), -1, 7), None);
    assert_eq!(
        scan_by_uid(&board, art(102), -1, 1).map(|a| board.article(a).unwrap().aid),
        Some(101)
    );

    // An author id that is not in the user list any more is matched by name, case first.
    assert_eq!(
        scan_by_username(&board, art(100), 1, "SOMEONE").map(|a| board.article(a).unwrap().aid),
        Some(102)
    );
}

#[test]
fn the_title_scan_matches_anywhere_in_the_subject() {
    let mut articles: Vec<Article> = (100..104).map(post).collect();
    articles[1].title = "Re: 关于 ExampleBBS 的 标题".into();
    let board = board_with(&articles);
    let art = |aid: i32| board.article_index(aid).unwrap();

    assert_eq!(
        scan_by_title(&board, art(100), 1, "examplebbs").map(|a| board.article(a).unwrap().aid),
        Some(101)
    );
    // Backward starts at `prior`, so the row the reader is on never matches itself …
    assert_eq!(scan_by_title(&board, art(101), -1, "examplebbs"), None);
    // … and the walk reaches it from its neighbour.
    assert_eq!(
        scan_by_title(&board, art(102), -1, "examplebbs").map(|a| board.article(a).unwrap().aid),
        Some(101)
    );
    assert_eq!(scan_by_title(&board, art(100), 1, "没有这个标题"), None);
}

/// `strftime`, in the two shapes the year boundary selects.
#[test]
fn the_date_column_switches_at_a_year() {
    // Both shapes fill the same seven cells: `%b %e ` pads the day to two, `%m/%Y` does
    // not need to.
    let recent = row_time(NOW - 3600, NOW);
    assert_eq!(recent.chars().count(), 7, "%b %e plus its trailing space");
    assert!(recent.ends_with(' '));
    assert!(recent[..3].chars().all(|ch| ch.is_ascii_alphabetic()));

    let old = row_time(NOW - 400 * DAY, NOW);
    assert_eq!(old.chars().count(), 7, "%m/%Y");
    assert!(old.contains('/'));
    assert!(!old.ends_with(' '));

    // Exactly a year old is last year's shape, as in the C comparison.
    assert!(row_time(NOW - 3600 * 24 * 365, NOW).contains('/'));
    assert!(!row_time(NOW - 3600 * 24 * 365 + 1, NOW).contains('/'));
}

#[test]
fn a_repeated_reply_prefix_collapses() {
    let mut article = reply(2, 1);
    article.title = "Re: Re: Re: 讨论".into();
    assert_eq!(row_title(&article), "Re: ... 讨论");

    article.title = "Re: 讨论".into();
    assert_eq!(row_title(&article), "Re: 讨论");

    // The head of a thread keeps whatever it wrote, marker first.
    let mut article = post(1);
    article.title = "Re: Re: 讨论".into();
    assert_eq!(row_title(&article), "● Re: Re: 讨论");

    article.transship = true;
    assert_eq!(row_title(&article), "● [转载]Re: Re: 讨论");
}

#[test]
fn the_flag_column_reads_the_two_marker_tables() {
    let view_log = ViewLog::from_base(1, vec![100]);
    let mut article = post(100);

    // Read, and not the reader's own: a space.
    article.uid = 2;
    assert_eq!(article_flag(&article, 1, &view_log), ' ');

    // Unread: the capital.
    article.aid = 101;
    assert_eq!(article_flag(&article, 1, &view_log), 'N');

    // Your own posts are read posts, even before the log says so.
    article.aid = 100;
    article.uid = 1;
    assert_eq!(article_flag(&article, 1, &ViewLog::anonymous()), ' ');

    article.excerption = true;
    assert_eq!(article_flag(&article, 1, &ViewLog::anonymous()), 'm');
    article.uid = 2;
    assert_eq!(article_flag(&article, 1, &ViewLog::anonymous()), 'M');

    article.excerption = false;
    article.lock = true;
    assert_eq!(article_flag(&article, 1, &view_log), 'x');
    // A locked post nobody has read keeps its capital: `lock` only shows once it is read.
    assert_eq!(article_flag(&article, 1, &ViewLog::anonymous()), 'N');
    // The reader's own post counts as read, so it is the lowercase marker again.
    article.uid = 1;
    assert_eq!(article_flag(&article, 1, &ViewLog::anonymous()), 'x');
}

#[test]
fn only_a_topic_head_can_be_starred() {
    let favor = FavorLog::from_base(1, vec![100]);
    let topic = post(100);
    let reply = reply(101, 100);
    assert_eq!(favor_column(&topic, &favor), '@');
    assert_eq!(favor_column(&reply, &favor), ' ');

    let article = post(101);
    assert_eq!(favor_column(&article, &favor), ' ');
}

#[test]
fn the_thread_colours_its_head_and_its_replies() {
    assert_eq!(topic_color(&post(100), 100), "\x1b[1;33m");
    assert_eq!(topic_color(&reply(101, 100), 100), "\x1b[1;36m");
    assert_eq!(topic_color(&reply(102, 100), 101), "");
    assert_eq!(topic_color(&post(100), -1), "");
}

/// `%*s` with a negative width, which is what an over-long name produces.
#[test]
fn a_negative_padding_width_pads_to_its_absolute_value() {
    assert_eq!(padding(5), 5);
    assert_eq!(padding(-3), 3);
    assert_eq!(padding(0), 0);
}

#[test]
fn the_name_column_is_the_nickname_at_half_its_width() {
    let article = post(100);
    assert_eq!(name_field(false), USERNAME_MAX_LEN as i64);
    assert_eq!(name_field(true), (NICKNAME_MAX_LEN / 2) as i64);

    let (name, budget) = name_column(&article, false, false);
    assert_eq!(name, "user100");
    assert_eq!(budget, USERNAME_MAX_LEN as i64 - 7);

    let (name, budget) = name_column(&article, true, false);
    assert_eq!(name, "nick100");
    assert_eq!(budget, (NICKNAME_MAX_LEN / 2) as i64 - 7);
}

#[test]
fn a_pinned_row_replaces_the_number_with_the_notice_marker() {
    let article = post(12345);
    let view_log = ViewLog::anonymous();
    let favor = FavorLog::anonymous();
    let env = RowEnv {
        uid: 2,
        view_log: &view_log,
        favor: &favor,
        display_nickname: false,
        topic_tid: -1,
        width: crate::text::WidthMode::Variable,
        now: NOW,
        cols: 80,
    };

    let line = row_line(&article, false, &env);
    assert!(
        line.starts_with("    12345\x1b[m N user12345"),
        "an ordinary row shows its aid: {line}"
    );
    assert_eq!(
        crate::text::display_width(line.as_bytes(), true, false),
        80,
        "a row fills the screen width without a pre-clear: {line}"
    );

    let line = row_line(&article, true, &env);
    assert!(
        line.starts_with("   \x1b[1;33m[提示]\x1b[m N user12345"),
        "a pinned row shows 提示 and no aid: {line}"
    );

    // The thread being read keeps its colour in both shapes.
    let env = RowEnv {
        topic_tid: 12345,
        ..env
    };
    assert!(row_line(&article, false, &env).starts_with("  \x1b[1;33m  12345"));
    assert!(row_line(&reply(12346, 12345), true, &env).contains("\x1b[1;36mtitle 12346\x1b[m"));
}

#[test]
fn a_post_with_attachments_shows_an_at_marker_after_the_time() {
    let view_log = ViewLog::anonymous();
    let favor = FavorLog::anonymous();
    let env = RowEnv {
        uid: 2,
        view_log: &view_log,
        favor: &favor,
        display_nickname: false,
        topic_tid: -1,
        width: crate::text::WidthMode::Variable,
        now: NOW,
        cols: 80,
    };
    let plain = post(12345);
    let time = row_time(plain.sub_dt, env.now);
    let with_att = Article {
        attachment_count: 1,
        ..plain.clone()
    };

    assert!(
        row_line(&plain, false, &env).contains(&format!("{time} ● title 12345")),
        "no attachment leaves a space before the title"
    );
    for sticky in [false, true] {
        let line = row_line(&with_att, sticky, &env);
        assert!(
            line.contains(&format!("{time}@● title 12345")),
            "sticky={sticky}: {line}"
        );
    }
}

#[tokio::test]
async fn opening_the_aid_of_a_deleted_post_hands_it_to_the_deleted_viewer() {
    let mut hidden = post(101);
    hidden.visible = false;
    hidden.cid = 55;
    let mut other_board_hidden = post(102);
    other_board_hidden.visible = false;
    other_board_hidden.sid = 2;

    let board = {
        let mut board = board_with(&[post(100), hidden]);
        assert!(
            board
                .create_section(2, "other", "另一版", "master")
                .is_some()
        );
        board
            .append_article(&other_board_hidden)
            .expect("append other board hidden");
        board
    };

    let mut session = session::offline_session();
    session.privs.g_priv |= S_LIST;
    *session.state.board_mut() = board;

    let listing = Listing::open(&mut session, "test", 101, ROWS as i32).expect("the board opens");
    assert_eq!(listing.deleted_article, Some((101, 55)));

    // A post hidden in another board is not this board's deleted viewer.
    let listing = Listing::open(&mut session, "test", 102, ROWS as i32).expect("the board opens");
    assert_eq!(listing.deleted_article, None);

    // A visible post and a saved position (aid 0) take the ordinary list path.
    assert_eq!(
        Listing::open(&mut session, "test", 100, ROWS as i32)
            .expect("the board opens")
            .deleted_article,
        None
    );
    assert_eq!(
        Listing::open(&mut session, "test", 0, ROWS as i32)
            .expect("the board opens")
            .deleted_article,
        None
    );
}

#[tokio::test]
async fn a_deleted_post_reads_and_offers_its_link_page() {
    use crate::term::ByteIo;

    let root = std::env::temp_dir().join(format!("lbbs-deleted-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(VAR_ARTICLE_CACHE_DIR())).unwrap();

    let mut article = Article {
        aid: 100,
        cid: 9001,
        ..post(100)
    };
    article.visible = false;
    let board = board_with(&[article.clone()]);
    let dir = root.join(VAR_ARTICLE_CACHE_DIR());
    cache::generate(
        &dir.to_string_lossy(),
        "MyBBS",
        "www.bbs.test",
        &article,
        board.section(1).expect("section"),
        "回收站里的帖子\n".as_bytes(),
        "203.0.113.7",
    )
    .expect("the cache file must be written");

    let mut session = session::offline_session();
    session.root = root.clone();
    session.privs.g_priv |= S_LIST;
    *session.state.board_mut() = board;

    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(&[KEY_CTRL_A as u8]);
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b" ");
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\x1b");
        tokio::time::sleep(Duration::from_millis(250)).await;
        client
    });

    tokio::time::timeout(
        Duration::from_secs(8),
        Listing::run(&mut term, &mut session, "test", 100),
    )
    .await
    .expect("the deleted reader ends on Escape")
    .expect("deleted view returns");

    let mut client = typed.await.unwrap();
    let screen = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(screen.contains("回收站里的帖子"), "{screen}");
    assert!(screen.contains("没有附件或文章跳转"), "{screen}");
    std::fs::remove_dir_all(&root).unwrap();
}

#[test]
fn the_digest_pager_answers_ctrl_a_for_the_link_page() {
    let mut ctx = DisplayCtx::default();
    let mut ch = 0;
    assert_eq!(ex_article_key_handler(&mut ch, &mut ctx), 0);
    assert_eq!(ctx.msg, MSG_EX);

    let mut ch = KEY_CTRL_A;
    assert_eq!(ex_article_key_handler(&mut ch, &mut ctx), 1);
    assert_eq!(ch, KEY_CTRL_A, "the key is left to stop the pager");
}

#[test]
fn the_reader_keys_answer_with_the_move_they_stand_for() {
    let mut ctx = DisplayCtx::default();
    let mut topic_mode = false;

    // `p` flips the thread mode and stays inside the pager.
    let mut ch = KEY_LOWER_P;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 0);
    assert!(topic_mode);
    assert_eq!(ch, 0);
    assert_eq!(ctx.msg, MSG_TOPIC);

    // `Ctrl-X` is the same key, and the status row is rewritten on every other press.
    let mut ch = KEY_CTRL_X;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 0);
    assert!(!topic_mode);
    assert_eq!(ctx.msg, MSG_NORMAL);

    let mut ch = 0;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 0);
    assert_eq!(ctx.msg, MSG_NORMAL);

    // `r` leaves with the key itself, `=` and `\` likewise, and Ctrl-A opens the link page.
    for key in [KEY_R, KEY_EQUAL, KEY_BACKSLASH, KEY_CTRL_A] {
        let mut ch = key;
        assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 1);
        assert_eq!(ch, key);
    }

    // `k` and `j` are the list moves, in whichever mode the thread reading is in.
    let mut ch = KEY_LOWER_K;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 1);
    assert_eq!(ch, KEY_UP);
    topic_mode = true;
    let mut ch = KEY_LOWER_J;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 1);
    assert_eq!(ch, KEY_PGDN);

    // The scrolling keys follow the same mode and only leave the pager when the page
    // cannot scroll further.
    topic_mode = false;
    let mut ctx = DisplayCtx::default();
    let mut ch = KEY_UP;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 0);
    assert_eq!(ch, KEY_UP);

    ctx.reach_begin = true;
    let mut ch = KEY_HOME;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 1);
    assert_eq!(ch, KEY_UP);

    ctx.reach_end = true;
    let mut ch = KEY_PGDN;
    assert_eq!(article_key_handler(&mut ch, &mut ctx, &mut topic_mode), 1);
    assert_eq!(ch, KEY_DOWN);
}

#[test]
fn a_searched_author_is_a_letter_then_word_characters() {
    assert!(valid_username("a"));
    assert!(valid_username("Ab_1"));
    assert!(valid_username(&"a".repeat(USERNAME_MAX_LEN)));
    assert!(!valid_username(""));
    assert!(!valid_username(&"a".repeat(USERNAME_MAX_LEN + 1)));
    assert!(!valid_username("1abc"));
    assert!(!valid_username("_abc"));
    assert!(!valid_username("ab-c"));
}

/// The on-disk shape `section_aid_locations_save` writes for the C daemon to read back.
#[test]
fn saved_positions_are_pairs_of_native_integers() {
    let path = std::env::temp_dir().join(format!("lbbs-aid-loc-{}-{}", std::process::id(), NOW));

    let pairs = [(1i16, 100i32), (2, 0), (32_767, 1_234_567)];
    assert_eq!(aid_locations_write(&path, &pairs).unwrap(), 3);

    let mut expected = Vec::new();
    for (sid, aid) in pairs {
        expected.extend_from_slice(&(sid as i32).to_ne_bytes());
        expected.extend_from_slice(&aid.to_ne_bytes());
    }
    assert_eq!(std::fs::read(&path).unwrap(), expected);
    assert_eq!(aid_locations_read(&path).unwrap(), expected_pairs());

    fn expected_pairs() -> Vec<(i32, i32)> {
        vec![(1, 100), (2, 0), (32_767, 1_234_567)]
    }

    std::fs::remove_file(&path).unwrap();
}

#[test]
fn a_missing_position_file_is_nothing_saved() {
    let path = std::env::temp_dir().join(format!("lbbs-aid-loc-missing-{}", NOW));
    assert!(aid_locations_read(&path).unwrap().is_empty());
}

#[test]
fn a_cut_short_pair_is_dropped_like_the_c_loop_drops_it() {
    let path =
        std::env::temp_dir().join(format!("lbbs-aid-loc-cut-{}-{}", std::process::id(), NOW));

    let mut bytes = Vec::new();
    bytes.extend_from_slice(&7i32.to_ne_bytes());
    bytes.extend_from_slice(&700i32.to_ne_bytes());
    bytes.extend_from_slice(&8i32.to_ne_bytes()); // no aid behind it
    std::fs::write(&path, &bytes).unwrap();

    assert_eq!(aid_locations_read(&path).unwrap(), vec![(7, 700)]);
    std::fs::remove_file(&path).unwrap();
}

/// The same page walk over the real board pool, which is the only place its invariants are
/// worth checking: `LBBS_REF_CONF=<C tree>/conf/bbsd.conf cargo test --lib -- --ignored`.
/// Nothing here names a particular post, so a live site adding articles while it runs only
/// changes the counts the assertions compare, never their outcome.
#[tokio::test]
#[ignore = "needs the live board database and LBBS_REF_CONF"]
async fn live_pages_tile_the_list_and_render_it() {
    let (_root, state) = reference_site().await;
    let board = state.board();
    let view_log = ViewLog::anonymous();
    let favor = FavorLog::anonymous();
    let env = RowEnv {
        uid: 0,
        view_log: &view_log,
        favor: &favor,
        display_nickname: true,
        topic_tid: -1,
        width: crate::text::WidthMode::Variable,
        now: session::now(),
        cols: 80,
    };

    let mut listed = 0usize;
    for section in board.sections.iter() {
        if section.visible_article_count == 0 {
            continue;
        }
        let page_count = section.page_count_with_ontop();
        assert!(page_count > 0, "{} has no page", section.sname);
        assert!(
            matches!(
                query_section(&board, section, page_count, ROWS as i32),
                Err(BrowseError::OutOfRange { .. })
            ),
            "one page past the index of {} is out of range",
            section.sname
        );

        let mut rows_of_visible = 0usize;
        for page_id in 0..page_count {
            let page = query_section(&board, section, page_id, ROWS as i32).expect("page in range");
            assert_eq!(page.page_count, page_count);
            assert!(!page.rows.is_empty(), "{} page {page_id}", section.sname);
            // The C `<=` test lets one page hold a row too many; a second one means the
            // index and the walk have diverged.
            assert!(
                page.rows.len() <= ROWS + 1,
                "{} page {page_id} holds {} rows",
                section.sname,
                page.rows.len()
            );

            for (row, &art) in page.rows.iter().enumerate() {
                let article = board.article(art).expect("row");
                assert_eq!(article.sid, section.sid, "a row of another board");
                // The rows from `ontop_start_offset` on are the stickies this page repeats.
                // Before it the page is the index itself, which holds a pinned post in its
                // ordinary place as well — the duplication C's last page shows.
                let sticky = i32::try_from(row).unwrap() >= page.ontop_start_offset;
                if sticky {
                    assert!(article.ontop, "aid {} is not pinned", article.aid);
                }

                let line = row_line(article, sticky, &env);
                if sticky {
                    assert!(line.starts_with("   \x1b[1;33m[提示]\x1b[m"));
                } else {
                    assert!(line.starts_with("  "));
                    // C's `%7d` is the only place a row says which post it is.
                    assert!(line.contains(&article.aid.to_string()), "{line}");
                }

                if !sticky {
                    rows_of_visible += 1;
                    // The cursor on this row must find this row again: the same page, and
                    // the row of the page's indexed part, which is what the offset counts.
                    let located = locate_article(&board, section, art, 0, 0, Backend::Leafok)
                        .unwrap_or_else(|| panic!("locate aid {}", article.aid));
                    assert_eq!((located.page_id, located.offset), (page_id, row as i32));
                }
            }
        }
        // The stickies a page repeats are already counted in their own place in the index,
        // so the indexed rows of all pages are exactly the visible posts.
        assert_eq!(
            rows_of_visible,
            usize::try_from(section.visible_article_count).unwrap(),
            "{} pages",
            section.sname
        );
        listed += 1;
    }
    assert!(listed > 0, "the loader published no board with posts");
}

/// The reference config, the loaded board pool, and the server root the config sits in —
/// what every live check of this module starts with. The root is the same tree the other
/// live tests read `conf/` and `var/menu_merged.conf` from, so its `var/articles/` article
/// cache is reachable too. Nothing writes into it: the cache is only read, and a reading
/// position stays in memory because only [`Session::save_user_logs`] flushes it.
///
/// Nothing is written to the database either — `online_update` is the
/// `UPDATE … WHERE SID = ?` of the heartbeat, so the synthetic session id of [`guest_session`]
/// matches no row.
async fn reference_site() -> (std::path::PathBuf, std::sync::Arc<crate::state::AppState>) {
    let conf = std::env::var("LBBS_REF_CONF").expect("set LBBS_REF_CONF to conf/bbsd.conf");
    let root = Path::new(&conf)
        .ancestors()
        .nth(2)
        .expect("LBBS_REF_CONF must be <root>/conf/bbsd.conf")
        .to_path_buf();

    let text = std::fs::read_to_string(&conf).unwrap();
    let (config, _warnings) = crate::config::parse(&text);
    let db = crate::db::Db::connect(&config.db).await.unwrap();
    let state = std::sync::Arc::new(crate::state::AppState::new(config, db));
    let mut loader = crate::loader::Loader::new(state.clone(), &root);
    loader.initial_load().await.unwrap();

    (root, state)
}

/// A guest, with the privileges the reference database gives uid 0.
async fn guest_session(state: &std::sync::Arc<crate::state::AppState>, root: &Path) -> Session {
    let mut session = Session::new(
        state.clone(),
        root,
        "lbbs-smoke".to_string(),
        "127.0.0.1".to_string(),
        0,
        false,
    );
    session.privs = crate::privilege::load(&state.db, 0).await.unwrap();
    session
}

/// The first board a reader may list that holds posts.
fn first_readable_board<'a>(board: &'a Board, privs: &crate::privilege::UserPriv) -> &'a Section {
    board
        .sections
        .iter()
        .filter(|s| s.visible_article_count > 0)
        .find(|s| privs.checkpriv(s.sid, S_LIST))
        .expect("the guest may read at least one board with posts")
}

/// One guest sitting down at a real board and leaving again, which is the part of the list
/// the two checks above cannot reach: the drawing, the key loop and the position the reader
/// ends up on. `LBBS_REF_CONF=<C tree>/conf/bbsd.conf cargo test --lib -- --ignored`.
#[tokio::test]
#[ignore = "needs the live board database and LBBS_REF_CONF"]
async fn a_guest_lists_a_real_board_and_leaves() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (root, state) = reference_site().await;
    let mut session = guest_session(&state, &root).await;

    // The first board the guest may read that holds posts, with the row page 0 starts on.
    let (sname, sid, first_aid) = {
        let board = state.board();
        let section = first_readable_board(&board, &session.privs);
        let page =
            query_section(&board, section, 0, ROWS as i32).expect("page 0 of a board with posts");
        let aid = board.article(page.rows[0]).expect("first row").aid;
        (section.sname.clone(), section.sid, aid)
    };

    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    // The key arrives once the input reset has gone quiet, as `igetch_reset` requires.
    let keyed = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\x1b[D");
        client
    });

    // A key that never arrives would idle out only after `BBS_max_user_idle_time`, so the
    // listing has to end on the one pushed above.
    tokio::time::timeout(
        Duration::from_secs(30),
        Listing::run(&mut term, &mut session, &sname, 0),
    )
    .await
    .expect("the listing ends on its key")
    .expect("the guest listing");
    let mut client = keyed.await.unwrap();

    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(drawn.contains("文章标题"), "the column header row: {drawn}");
    assert!(
        drawn.contains(&format!("讨论区 [{sname}]")),
        "the board title row"
    );
    assert!(
        drawn.contains(&first_aid.to_string()),
        "the first row shows the number of the post it is on"
    );
    // The page counter of the footer row, and the cursor the list drew at row 0.
    assert!(drawn.contains("页]"), "the page counter of the footer");
    assert!(drawn.contains('>'), "the cursor");

    // Leaving stored where the reader got to, which is the row the cursor was on.
    assert_eq!(session.aid_locations.get(&sid), Some(&first_aid));
}

/// The same guest opening a post, so the read path runs against the body files the site's
/// web side writes rather than a fixture: the newest post of a readable board whose cache is
/// still on disk, reached the way a `LOCATE_ARTICLE` menu item reaches one.
#[tokio::test]
#[ignore = "needs the live board database, LBBS_REF_CONF and the reference article cache"]
async fn a_guest_reads_the_newest_post_of_a_real_board() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (root, state) = reference_site().await;
    let mut session = guest_session(&state, &root).await;

    let (sname, sid, aids, cache_dir) = {
        let board = state.board();
        let section = first_readable_board(&board, &session.privs);
        // The posts to try, newest first, which is where a reader who has been here before
        // is left and what the list's own `last_article` answers with.
        let mut aids = Vec::new();
        let mut art = last_article(&board, section);
        while let Some(at) = art {
            let article = board.article(at).expect("row of the section");
            aids.push((article.aid, article.cid));
            if aids.len() >= 40 {
                break;
            }
            art = Some(article.prior);
        }
        (
            section.sname.clone(),
            section.sid,
            aids,
            root.join(VAR_ARTICLE_CACHE_DIR()),
        )
    };
    let cache_dir = cache_dir.to_string_lossy().into_owned();

    let (aid, cached) = aids
        .iter()
        .find_map(|(aid, cid)| {
            cache::load(&cache_dir, *cid)
                .ok()
                .flatten()
                .map(|cache| (*aid, cache))
        })
        .expect("none of the 40 newest posts of this board has a cached body");

    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    // Enter opens the row the cursor is on, and `←` closes it again: the pager's own
    // `返回[←,ESC]` answers with KEY_LEFT, which `read_article` hands back to the list —
    // where the same key leaves. The arrows therefore follow the reader out one step at a
    // time, and the extras land on a pipe nobody is reading.
    let keyed = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        client.push(b"\r");
        for _ in 0..4 {
            tokio::time::sleep(Duration::from_millis(300)).await;
            client.push(b"\x1b[D");
        }
        client
    });

    // The listing would otherwise sit in `read_key_wait` for the whole idle limit, so a key
    // that does not reach it has to fail here rather than after ten minutes.
    tokio::time::timeout(
        Duration::from_secs(30),
        Listing::run(&mut term, &mut session, &sname, aid),
    )
    .await
    .expect("the listing ends on its keys")
    .expect("the guest listing that starts on one post");
    let mut client = keyed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    assert!(
        drawn.contains(&format!("讨论区 [{sname}]")),
        "the board header"
    );
    assert!(drawn.contains(&aid.to_string()), "the row of aid {aid}");
    // The pager's own status bar, which no row of the list writes.
    assert!(drawn.contains("回复["), "the pager bar");

    // A line of the body the cache holds, taken where the pager cannot have altered it: no
    // control sequences, and short enough to leave the terminal whole.
    let body_line = cached
        .data
        .split(|&byte| byte == b'\n')
        .map(|line| {
            let mut end = line.len();
            while end > 0 && matches!(line[end - 1], b'\r' | b' ') {
                end -= 1;
            }
            &line[..end]
        })
        .find(|line| {
            !line.is_empty()
                && !line.contains(&0x1b)
                && text::display_width(line, false, false) <= 76
        })
        .map(|line| String::from_utf8_lossy(line).into_owned())
        .expect("the cached body has no plain printable line");
    assert!(
        drawn.contains(&body_line),
        "the pager wrote the body of the cache file"
    );

    // Back in the list the cursor is still on the post that was opened, and leaving saves it.
    assert_eq!(session.aid_locations.get(&sid), Some(&aid));
}

/// The fixture board's list, positioned on the rows `page_of` read.
fn listing_on(board: &Board, page: &Page) -> Listing {
    let section = board.section(1).expect("fixture section");
    Listing {
        sid: 1,
        sname: section.sname.clone(),
        stitle: section.stitle.clone(),
        master_list: section.master_list.clone(),
        rows: page.rows.clone(),
        count: page.count(),
        page_count: page.page_count,
        ontop_start_offset: page.ontop_start_offset,
        page_id: 0,
        selected: 0,
        page_size: ROWS as i32,
        topic_mode: false,
        topic_tid: -1,
        title_search: String::new(),
        deleted_article: None,
    }
}

/// The list with an empty roster and one post of `uid = 1` under its cursor, which is all
/// both profile commands need: neither reaches a profile screen because no row is there.
fn author_listing() -> (Listing, Session) {
    let board = board_with(&[post(100)]);
    let page = page_of(&board, 0);
    let listing = listing_on(&board, &page);
    let session = crate::session::offline_session();
    *session.state.board_mut() = board;
    session.state.publish_roster(Roster::default());
    (listing, session)
}

/// A key typed once the screen's input reset has gone quiet, which is what `igetch_reset`
/// requires; anything earlier is drained away and never read.
fn type_later(client: Pipe, delay: u64, keys: &[u8]) -> tokio::task::JoinHandle<Pipe> {
    let keys = keys.to_vec();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(delay)).await;
        client.push(&keys);
        client
    })
}

/// `Ctrl-A` on a row whose author the roster does not hold (`section_list_display.c:1419`
/// with `query_user_info_by_uid` answering 0).
#[tokio::test]
async fn the_author_key_of_a_row_no_roster_holds_says_so() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut listing, mut session) = author_listing();
    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = type_later(client, 250, b" ");

    let flow = tokio::time::timeout(
        Duration::from_secs(5),
        listing.dispatch(&mut term, &mut session, SelectCmd::QueryUser),
    )
    .await
    .expect("the message ends on its key")
    .expect("dispatch");
    assert_eq!(flow, Flow::Redraw, "C draws the list again");

    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(
        drawn.contains("\x1b[2J"),
        "the screen is cleared first: {drawn}"
    );
    assert!(drawn.contains("该用户已升天"), "{drawn}");
    assert!(drawn.contains("按任意键继续"), "{drawn}");
}

/// `u` (`section_list_display.c:1754-1761`): the search screen prompts, and a prefix nothing
/// starts with is answered where it was typed.
#[tokio::test]
async fn the_search_key_prompts_and_answers_a_prefix_nothing_matches() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut listing, mut session) = author_listing();
    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"amy");
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\x1b");
        client
    });

    let flow = tokio::time::timeout(
        Duration::from_secs(5),
        listing.dispatch(&mut term, &mut session, SelectCmd::SearchUser),
    )
    .await
    .expect("the search ends on its keys")
    .expect("dispatch");
    assert_eq!(flow, Flow::Redraw);

    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(drawn.contains("查找谁: "), "the prompt: {drawn}");
    assert!(
        drawn.contains("没有找到符合条件的用户"),
        "an empty roster matches nothing: {drawn}"
    );
    assert!(!drawn.contains("存在多个匹配的用户"), "{drawn}");
}

/// The digest tree `gen_ex_list` writes for board 1 since v1.14.1: the empty `S_EX_DIR` screen
/// the daemon renders itself, the board's root directory, and the one post it holds. An article
/// item's name is its `AID`; the row title comes from the article block.
fn ex_menu_set() -> crate::menu::MenuSet {
    crate::menu::MenuSet::parse(
        concat!(
            "%S_EX_DIR\n",
            "%\n",
            "%menu M_EX_1_0\n",
            "title       0, 0, \"精华区 > 测试板\"\n",
            "screen      0, 0, S_EX_DIR\n",
            "page        0, 0, 0\n",
            "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"100\", \"\"\n",
            "%\n",
        )
        .as_bytes(),
    )
    .expect("the fixture must parse")
}

/// The v1.14.1 digest tree with two sub-directories and three posts.
fn ex_nested_menu_set() -> crate::menu::MenuSet {
    crate::menu::MenuSet::parse(
        concat!(
            "%S_EX_DIR\n",
            "%\n",
            "%menu M_EX_1_0\n",
            "title       0, 0, \"精华区 > Root\"\n",
            "screen      0, 0, S_EX_DIR\n",
            "page        0, 0, 0\n",
            "!M_EX_1_1   0, 0, 0, 0, \"2003.10.09\", \"“华山之家”\"\n",
            "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"101\", \"\"\n",
            "!M_EX_1_2   0, 0, 0, 0, \"2003.10.16\", \"普通目录\"\n",
            "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"102\", \"\"\n",
            "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"103\", \"\"\n",
            "%\n",
            "%menu M_EX_1_1\n",
            "title       0, 0, \"精华区 > “华山之家”\"\n",
            "screen      0, 0, S_EX_DIR\n",
            "page        0, 0, 0\n",
            "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"103\", \"\"\n",
            "%\n",
            "%menu M_EX_1_2\n",
            "title       0, 0, \"精华区 > 普通目录\"\n",
            "screen      0, 0, S_EX_DIR\n",
            "page        0, 0, 0\n",
            "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"101\", \"\"\n",
            "%\n",
        )
        .as_bytes(),
    )
    .expect("the nested fixture must parse")
}

/// A board with the three digest posts, each with its cache file, in a temp root.
fn ex_nested_session(name: &str) -> (Session, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("lbbs-ex-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(VAR_ARTICLE_CACHE_DIR())).unwrap();

    let articles: Vec<Article> = (101..=103)
        .map(|aid| {
            let mut article = Article {
                aid,
                cid: 9000 + aid - 100,
                title: format!("Ex {aid}"),
                sub_dt: 1_065_657_600,
                visible: true,
                ..post(aid)
            };
            if aid == 102 {
                article.attachment_count = 1;
            }
            article
        })
        .collect();
    let mut board = board_with(&articles);
    {
        let section = board.section_mut(1).expect("section");
        section.ex_menu_tm = NOW;
        section.ex_menu_set = Some(std::sync::Arc::new(ex_nested_menu_set()));
    }

    let mut session = crate::session::offline_session();
    session.root = root.clone();
    let dir = root.join(VAR_ARTICLE_CACHE_DIR());
    for article in &articles {
        cache::generate(
            &dir.to_string_lossy(),
            "MyBBS",
            "www.bbs.test",
            article,
            board.section(1).expect("section"),
            format!("cache {}\n", article.aid).as_bytes(),
            "203.0.113.7",
        )
        .expect("the cache file must be written");
    }
    *session.state.board_mut() = board;
    (session, root)
}

/// A board whose digest tree is loaded and whose post has a cache file, in a temp server root
/// the reader can open. `name` keeps the roots of the tests that use it apart.
fn digest_session(name: &str) -> (Session, std::path::PathBuf) {
    let root = std::env::temp_dir().join(format!("lbbs-ex-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(VAR_ARTICLE_CACHE_DIR())).unwrap();

    let mut board = board_with(&[]);
    let article = Article {
        aid: 100,
        cid: 9001,
        ..post(100)
    };
    board.append_article(&article).expect("append");
    {
        let section = board.section_mut(1).expect("section");
        section.ex_menu_tm = NOW;
        section.ex_menu_set = Some(std::sync::Arc::new(ex_menu_set()));
    }

    let mut session = crate::session::offline_session();
    session.root = root.clone();
    // The generated fixture asks no privilege; the bit is kept so a test adding a filtered
    // item still sees it.
    session.privs.g_priv |= crate::privilege::P_USER;
    let dir = root.join(VAR_ARTICLE_CACHE_DIR());
    cache::generate(
        &dir.to_string_lossy(),
        "MyBBS",
        "www.bbs.test",
        &article,
        board.section(1).expect("section"),
        "精华区的第一帖\n".as_bytes(),
        "203.0.113.7",
    )
    .expect("the cache file must be written");

    *session.state.board_mut() = board;
    (session, root)
}

/// `section_list_display.c:3640-3647`: a board the generator never stamped is not an empty
/// digest tree — it is one line and a key press, and the menu never opens.
#[tokio::test]
async fn a_board_that_was_never_stamped_says_its_digest_is_closed() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let mut session = crate::session::offline_session();
    *session.state.board_mut() = board_with(&[]);
    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = type_later(client, 250, b" ");

    let opened = tokio::time::timeout(
        Duration::from_secs(5),
        list_ex_dir(&mut term, &mut session, 1),
    )
    .await
    .expect("the message ends on its key");
    assert!(opened, "C answers a closed digest with 0");

    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(drawn.contains("该版块精华区未开放"), "{drawn}");
    assert!(!drawn.contains("精华区 > 测试板"), "{drawn}");
}

/// The whole `LIST_EX_SECTION` visit: the native digest directory draws, `Enter` opens the
/// article under the cursor, and the two Escapes that follow leave the reader and the tree.
#[tokio::test]
async fn a_digest_item_reads_its_post_and_hands_the_tree_back() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut session, root) = digest_session("item");
    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\r");
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\x1b");
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\x1b");
        client
    });

    let answered = tokio::time::timeout(
        Duration::from_secs(6),
        list_ex_section(&mut term, &mut session, "test"),
    )
    .await
    .expect("the tree leaves on its second Escape");
    assert!(answered, "a board the pool has always asks for a redraw");

    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(drawn.contains("精华区 > 测试板"), "{drawn}");
    assert!(drawn.contains("精华区的第一帖"), "{drawn}");
    // The digest pager: `display_ex_article_key_handler` answers every key with the bar that
    // has neither the thread switch nor the reply.
    assert!(drawn.contains("帮助[\x1b[32mh\x1b[33m] |"), "{drawn}");
    assert!(!drawn.contains("回复[\x1b[32mr\x1b[33m]"), "{drawn}");

    std::fs::remove_dir_all(&root).unwrap();
}

/// The row text a `moveto(row, 1)` wrote, up to the next escape sequence.
fn drawn_row(wire: &str, row: usize) -> String {
    let marker = format!("\x1b[{row};1H");
    let Some(pos) = wire.rfind(&marker) else {
        return String::new();
    };
    let rest = &wire[pos + marker.len()..];
    let end = rest.find('\x1b').unwrap_or(rest.len());
    rest[..end].to_string()
}

/// `section_list_display.c:655-674`: the digest article reader's own bar and article-at-a-time
/// navigation, mirrored from `tests/test_section_list_display.c`.
#[test]
fn the_digest_directory_article_reader_has_its_own_bar_and_keys() {
    let mut ctx = DisplayCtx::default();
    let mut key = 0;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 0);
    assert_eq!(key, 0);
    assert_eq!(
        ctx.msg,
        "| 返回[\x1b[32m←\x1b[33m,\x1b[32mESC\x1b[33m] 切换[\x1b[32m↑\x1b[33m/\x1b[32m↓\x1b[33m] 移动[\x1b[32mPgUp\x1b[33m/\x1b[32mPgDn\x1b[33m] 帮助[\x1b[32mh\x1b[33m] |"
    );

    let mut ctx = DisplayCtx::default();
    ctx.reach_end = true;
    let mut key = KEY_DOWN;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 1);
    assert_eq!(key, KEY_DOWN);

    let mut ctx = DisplayCtx::default();
    ctx.reach_begin = true;
    let mut key = KEY_PGUP;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 1);
    assert_eq!(
        key, KEY_UP,
        "ex page up at the head steps to the previous article"
    );

    let mut ctx = DisplayCtx::default();
    let mut key = KEY_UP;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 0);
    assert_eq!(key, KEY_UP);

    let mut ctx = DisplayCtx::default();
    let mut key = KEY_LOWER_J;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 1);
    assert_eq!(key, KEY_DOWN);
    let mut key = KEY_LOWER_K;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 1);
    assert_eq!(key, KEY_UP);

    let mut key = KEY_CTRL_A;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 1);
    let mut key = KEY_R;
    assert_eq!(display_ex_dir_article_key_handler(&mut key, &mut ctx), 0);
}

/// `section_list_display.c:3439-3584`: the digest directory draws its own 80-column rows,
/// taking directory dates from the item name, names from the item text, and article titles and
/// attachment markers from the article block.
#[tokio::test]
async fn the_digest_directory_renders_its_rows_natively() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut session, root) = ex_nested_session("native");
    let (mut client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    client.push(b"\x1b");

    let opened = tokio::time::timeout(
        Duration::from_secs(5),
        list_ex_dir(&mut term, &mut session, 1),
    )
    .await
    .expect("the digest exits on Escape");
    assert!(opened);
    let fixed = term.fixed_width();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    assert!(drawn.contains("精华区 > Root"), "{drawn}");
    assert!(drawn.contains(">  [目录]  “华山之家”"), "{drawn}");
    assert!(drawn.contains("普通目录"), "{drawn}");
    assert!(drawn.contains("Ex 101"), "{drawn}");
    assert!(drawn.contains("102 @"), "{drawn}");
    assert!(drawn.contains("2003.10.09"), "{drawn}");
    assert!(drawn.contains("2003.10.16"), "{drawn}");
    assert!(
        drawn.contains("[第\x1b[36m1\x1b[33m/\x1b[36m1\x1b[33m页]"),
        "{drawn}"
    );

    for row in [4usize, 5, 6, 7] {
        let text = drawn_row(&drawn, row);
        assert!(
            crate::text::display_width(text.as_bytes(), true, fixed) == 80,
            "row {row} is 80 columns: {text:?}"
        );
        assert!(
            text.ends_with("2003.10.09") || text.ends_with("2003.10.16"),
            "row {row}: {text:?}"
        );
    }
    assert_eq!(
        drawn_row(&drawn, 4).trim_end().ends_with("2003.10.09"),
        true
    );
    assert!(
        drawn_row(&drawn, 7).contains("102 @"),
        "{:?}",
        drawn_row(&drawn, 7)
    );

    std::fs::remove_dir_all(&root).unwrap();
}

/// `section_list_ex_dir_display`: a directory item opens its submenu, `Left` returns to the
/// parent cursor, and the parent title comes back.
#[tokio::test]
async fn a_digest_directory_opens_a_submenu_and_returns_to_its_parent() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut session, root) = ex_nested_session("submenu");
    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\r");
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\x1b[D");
        tokio::time::sleep(Duration::from_millis(250)).await;
        client.push(b"\x1b");
        client
    });

    let opened = tokio::time::timeout(
        Duration::from_secs(5),
        list_ex_dir(&mut term, &mut session, 1),
    )
    .await
    .expect("the digest exits on Escape");
    assert!(opened);
    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    assert!(drawn.contains("精华区 > “华山之家”"), "{drawn}");
    assert!(drawn.contains("Ex 103"), "{drawn}");
    assert!(drawn.contains(">  [目录]  “华山之家”"), "{drawn}");
    std::fs::remove_dir_all(&root).unwrap();
}

/// `section_list_ex_article_display`: Down at the end of an article moves to the next digest
/// article, Left returns to the directory with that article selected, and Ctrl-A stays on the
/// same article.
#[tokio::test]
async fn a_digest_article_steps_to_the_next_and_returns_to_the_directory() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut session, root) = ex_nested_session("step");
    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = tokio::spawn(async move {
        for key in [
            b"\x1b[B".as_slice(),
            b"\r".as_slice(),
            b"\x1b[B".as_slice(),
            b"\x1b[D".as_slice(),
            b"\x1b".as_slice(),
        ] {
            tokio::time::sleep(Duration::from_millis(250)).await;
            client.push(key);
        }
        client
    });

    let opened = tokio::time::timeout(
        Duration::from_secs(8),
        list_ex_dir(&mut term, &mut session, 1),
    )
    .await
    .expect("the digest exits on Escape");
    assert!(opened);
    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();

    assert!(drawn.contains("cache 101"), "{drawn}");
    assert!(drawn.contains("cache 102"), "{drawn}");
    assert!(
        drawn.contains("\x1b[7;1H>"),
        "the cursor follows the next article: {drawn}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

/// An empty digest directory pauses on `没有可选项` and then leaves.
#[tokio::test]
async fn an_empty_digest_directory_says_so_and_leaves() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let root = std::env::temp_dir().join(format!("lbbs-ex-empty-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join(VAR_ARTICLE_CACHE_DIR())).unwrap();
    let mut board = board_with(&[]);
    let set = crate::menu::MenuSet::parse(
        b"%S_EX_DIR\n%\n%menu M_EX_1_0\ntitle 0, 0, \"Empty\"\nscreen 0, 0, S_EX_DIR\npage 0, 0, 0\n%\n",
    )
    .expect("fixture parses");
    {
        let section = board.section_mut(1).expect("section");
        section.ex_menu_tm = NOW;
        section.ex_menu_set = Some(std::sync::Arc::new(set));
    }
    let mut session = crate::session::offline_session();
    session.root = root.clone();
    *session.state.board_mut() = board;

    let (client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let typed = type_later(client, 250, b" ");

    let opened = tokio::time::timeout(
        Duration::from_secs(5),
        list_ex_dir(&mut term, &mut session, 1),
    )
    .await
    .expect("the notice ends on its key");
    assert!(opened);
    let mut client = typed.await.unwrap();
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(drawn.contains("没有可选项"), "{drawn}");
    std::fs::remove_dir_all(&root).unwrap();
}

/// Moving past the rows on page one repaints the digest directory at page two, with the page
/// counter in the footer.
#[tokio::test]
async fn a_long_digest_directory_pages_and_keeps_the_counter() {
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut session, root) = ex_nested_session("paging");
    let rows = term_rows(&mut session).await;
    let items: String = (0..rows + 2)
        .map(|_| "@VIEW_EX_ARTICLE   0, 0, 0, 0, \"101\", \"\"\n")
        .collect();
    let set = crate::menu::MenuSet::parse(
        format!(
            "%S_EX_DIR\n%\n%menu M_EX_1_0\ntitle 0, 0, \"Long\"\nscreen 0, 0, S_EX_DIR\npage 0, 0, 0\n{items}%\n"
        )
        .as_bytes(),
    )
    .expect("fixture parses");
    session
        .state
        .board_mut()
        .section_mut(1)
        .expect("section")
        .ex_menu_set = Some(std::sync::Arc::new(set));

    let (mut client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    for _ in 0..rows {
        client.push(b"\x1b[B");
    }
    client.push(b"\x1b");

    let opened = tokio::time::timeout(
        Duration::from_secs(5),
        list_ex_dir(&mut term, &mut session, 1),
    )
    .await
    .expect("the digest exits on Escape");
    assert!(opened);
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(
        drawn.contains("[第\x1b[36m2\x1b[33m/\x1b[36m2\x1b[33m页]"),
        "{drawn}"
    );
    std::fs::remove_dir_all(&root).unwrap();
}

async fn term_rows(_session: &mut Session) -> usize {
    crate::term::Terminal::new(crate::term::ByteIo::Pipe(crate::term::Pipe::new().1)).list_rows()
}

/// `menu_proc.c:403-413`: the parameter is a board name, and a name the pool does not have is
/// the handler's `-1` — `menu_control` hands it to the caller's `NOREDRAW` arm, which leaves
/// the menu that ran it untouched. A board that is there but whose menu never loaded is C's
/// `-3`, which its caller logs and still answers `REDRAW` with (`342-347`).
#[tokio::test]
async fn a_missing_digest_board_redraws_nothing_and_a_broken_menu_does() {
    use crate::menu::Action;
    use crate::term::{ByteIo, Pipe, Terminal};

    let mut board = board_with(&[]);
    board.section_mut(1).expect("section").ex_menu_tm = NOW;

    let (mut client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));
    let mut session = crate::session::offline_session();
    *session.state.board_mut() = board;

    let answered = crate::bbs::bbs_do_choice(
        &mut term,
        &mut session,
        Action::ListExSection,
        "nope",
        false,
    )
    .await;
    assert_eq!(answered, MenuReturn::NoRedraw, "Section nope not found");
    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(!drawn.contains("该版块精华区未开放"), "{drawn}");

    let answered = crate::bbs::bbs_do_choice(
        &mut term,
        &mut session,
        Action::ListExSection,
        "test",
        false,
    )
    .await;
    assert_eq!(answered, MenuReturn::Redraw, "a stamped board with no menu");
}

/// `menu_proc.c:297-318`: a parameter that is not a number is `atoi`'s 0, and a post whose
/// cache file the loader never wrote both answer `NOREDRAW` — no screen, no database.
#[tokio::test]
async fn a_digest_post_that_is_not_there_leaves_the_screen_alone() {
    use crate::menu::Action;
    use crate::term::{ByteIo, Pipe, Terminal};

    let (mut session, root) = digest_session("uncached");
    {
        // A second post, whose cache file is deliberately not generated.
        let article = Article {
            aid: 200,
            cid: 9002,
            ..post(200)
        };
        session
            .state
            .board_mut()
            .append_article(&article)
            .expect("append");
    }
    let (mut client, server) = Pipe::new();
    let mut term = Terminal::new(ByteIo::Pipe(server));

    for (param, why) in [
        ("", "atoi of an empty name is 0, which is no article"),
        ("200", "the pool has the post but no cache file for it"),
    ] {
        let answered =
            crate::bbs::bbs_do_choice(&mut term, &mut session, Action::ViewExArticle, param, false)
                .await;
        assert_ne!(answered, MenuReturn::Redraw, "{why}");
    }

    let drawn = String::from_utf8_lossy(&client.take_available()).into_owned();
    assert!(!drawn.contains("精华区的第一帖"), "{drawn}");
    std::fs::remove_dir_all(&root).unwrap();
}

/// `section_list_display.c:880-887` (`b3d1d27`): a saved position whose post has left the pool is
/// forgotten and the board opens at its head. It used to be C's `-3`, which closed the list the
/// reader had just asked to see.
#[tokio::test]
async fn a_saved_position_whose_post_is_gone_is_forgotten() {
    let mut session = session::offline_session();
    session.privs.g_priv |= S_LIST;
    *session.state.board_mut() = board_with(&[post(101), post(102)]);
    session.aid_locations.insert(1, 999);

    let listing = Listing::open(&mut session, "test", 0, ROWS as i32).expect("the board opens");

    assert_eq!(
        listing.page_id, 0,
        "the list starts at the head, not nowhere"
    );
    assert_eq!(listing.selected, 0);
    assert_eq!(
        session.aid_locations.get(&1),
        Some(&0),
        "the unreachable post is dropped from the saved positions"
    );
}

/// C's #11: in a GBK session U+30FB is delivered as the narrow mapped dot, so the row that
/// names a nickname carrying it shifts the title one column left compared with UTF-8 and two
/// compared with the fixed-width measure.
#[test]
fn a_gbk_middle_dot_in_a_nickname_changes_the_title_column() {
    let mut article = post(10);
    article.username = "me".into();
    article.nickname = "Leaf・重出江湖".into();
    article.title = "Root Title".into();
    let view_log = ViewLog::anonymous();
    let favor = FavorLog::anonymous();
    let mut env = RowEnv {
        uid: 2,
        view_log: &view_log,
        favor: &favor,
        display_nickname: true,
        topic_tid: -1,
        width: text::WidthMode::GbkVariable,
        now: NOW,
        cols: 80,
    };

    let line = row_line(&article, false, &env);
    let title_at = line.find("Root Title").expect("title is drawn");
    let prefix = &line[..title_at];
    assert_eq!(
        text::display_width(prefix.as_bytes(), true, text::WidthMode::GbkVariable),
        43,
        "the GBK middle-dot row puts the title after the two-column bullet: {line:?}"
    );
    assert_eq!(
        text::display_width(prefix.as_bytes(), true, text::WidthMode::Fixed),
        45,
        "the narrow mapped glyph leaves one extra pad column over fixed-width measure"
    );

    env.width = text::WidthMode::Variable;
    let utf8_line = row_line(&article, false, &env);
    let utf8_at = utf8_line.find("Root Title").expect("title is drawn");
    let utf8_prefix = &utf8_line[..utf8_at];
    assert_eq!(
        text::display_width(utf8_prefix.as_bytes(), true, text::WidthMode::Variable),
        43,
        "UTF-8 has one less pad column and counts the unmapped dot as two columns: {utf8_line:?}"
    );
}

// ---------------------------------------------------------------------------
// Native section views and section prefix search (v1.15.2)
// ---------------------------------------------------------------------------

use crate::board::SectionClass;
use crate::privilege::{P_ADMIN_S, P_GUEST, P_USER, S_NONE};

/// The fixture of C's `test_section_list_display.c`: three classes and five sections whose
/// source order differs from the loader-maintained display order.
fn native_board() -> Board {
    let mut board = Board::default();
    let rows = [
        (
            10,
            "sBeta",
            "Beta Desc",
            "modB1 modB2 ",
            2,
            20,
            true,
            P_USER,
            7,
        ),
        (
            20,
            "Alpha",
            "Alpha Desc",
            "modA1 ",
            1,
            30,
            true,
            P_GUEST,
            123,
        ),
        (30, "Zero", "Zero Desc", "", 1, 10, true, P_GUEST, 0),
        (
            40,
            "Hidden",
            "Hidden Desc",
            "modH ",
            3,
            15,
            true,
            P_ADMIN_S,
            5,
        ),
        (
            50,
            "Disabled",
            "Disabled Desc",
            "",
            1,
            5,
            false,
            P_GUEST,
            99,
        ),
    ];
    for &(sid, sname, stitle, master, class_id, sort, enable, read_level, visible_count) in &rows {
        let section = board
            .create_section(sid, sname, stitle, master)
            .expect("fixture section");
        section.class_id = class_id;
        section.section_sort_order = sort;
        section.enable = enable;
        section.read_user_level = read_level;
        section.visible_article_count = visible_count;
    }
    let classes = vec![
        SectionClass {
            cid: 2,
            sort_order: 10,
            name: "catB".to_string(),
            title: "Cat B".to_string(),
        },
        SectionClass {
            cid: 1,
            sort_order: 5,
            name: "catA".to_string(),
            title: "Cat A".to_string(),
        },
        SectionClass {
            cid: 3,
            sort_order: 1,
            name: "catC".to_string(),
            title: "Cat C".to_string(),
        },
    ];
    board.sync_classes(&classes, true).expect("class sync");
    board
}

fn native_session() -> Session {
    let mut session = crate::session::offline_session();
    session.privs.uid = 0;
    session.privs.level = P_USER;
    session.privs.setpriv(0, S_LIST | S_POST).unwrap();
    *session.state.board_mut() = native_board();
    session.state.publish_roster(Roster::default());
    session
}

fn native_pair() -> (crate::term::Terminal, Pipe) {
    use crate::term::{ByteIo, Terminal};
    let (client, server) = Pipe::new();
    (Terminal::new(ByteIo::Pipe(server)), client)
}

fn native_screen(typed: (Vec<u8>, Pipe)) -> String {
    let (mut screen, mut client) = typed;
    screen.extend_from_slice(&client.take_available());
    String::from_utf8_lossy(&screen).into_owned()
}

const NATIVE_QUIET: Duration = Duration::from_millis(250);
const NATIVE_TIMEOUT: Duration = Duration::from_secs(10);

async fn native_settle(client: &mut Pipe, seen: &mut Vec<u8>, wait: Duration) {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        tokio::time::sleep(Duration::from_millis(100)).await;
        seen.extend_from_slice(&client.take_available());
        if tokio::time::Instant::now() >= deadline {
            return;
        }
    }
}

fn native_feed(client: Pipe, steps: &[&'static [u8]]) -> tokio::task::JoinHandle<(Vec<u8>, Pipe)> {
    let steps = steps.to_vec();
    tokio::spawn(async move {
        let mut client = client;
        let mut seen = Vec::new();
        for keys in steps {
            // Give the screen time to draw and finish its `reset_input` drain before each key.
            native_settle(&mut client, &mut seen, Duration::from_millis(450)).await;
            client.push(keys);
        }
        native_settle(&mut client, &mut seen, Duration::from_millis(450)).await;
        (seen, client)
    })
}

async fn native_run(session: &mut Session, view: &str, keys: &[u8]) -> String {
    let (mut term, mut client) = native_pair();
    client.push(keys);
    let which = view.to_string();
    tokio::time::timeout(NATIVE_TIMEOUT, async {
        match which.as_str() {
            "group" => {
                list_section_group(&mut term, session).await;
            }
            "all" => {
                list_section_all(&mut term, session).await;
            }
            "favor" => {
                list_section_favor(&mut term, session).await;
            }
            "ex" => {
                list_section_ex_group(&mut term, session).await;
            }
            other => panic!("unknown view {other}"),
        }
    })
    .await
    .expect("the native view ends on its keys");
    let _ = term.flush().await;
    String::from_utf8_lossy(&client.take_available()).into_owned()
}

#[test]
fn the_native_board_rows_are_formatted_like_c() {
    let group = SectionGroupEntry {
        class_id: 3,
        section_count: 1,
        class_name: "catC".to_string(),
        class_title: "Cat C".to_string(),
    };
    assert_eq!(
        section_board_format_group(&group),
        "     1 ＋  catC                            [Cat C]"
    );

    let entry = SectionBoardEntry {
        sid: 20,
        class_id: 1,
        section_sort_order: 30,
        visible_article_count: 123,
        read_user_level: P_GUEST,
        class_name: "catA".to_string(),
        class_title: "Cat A".to_string(),
        sname: "Alpha".to_string(),
        stitle: "Alpha Desc".to_string(),
        master_list: "modA1 ".to_string(),
        ex_article_count: 0,
        ex_menu_tm: 0,
        is_favor: false,
    };
    assert_eq!(
        section_board_format_entry(&entry),
        "   123 ＋  Alpha               [Cat A]     Alpha Desc            modA1"
    );
    let mut favorite = entry.clone();
    favorite.is_favor = true;
    assert_eq!(
        section_board_format_entry(&favorite),
        "   123 ＋ @Alpha               [Cat A]     Alpha Desc            modA1"
    );

    // The master list is trimmed by C's `isspace` (vertical tab included), and an empty one
    // falls back to the placeholder. Chinese columns are padded by their widest width.
    let mut cjk = SectionBoardEntry {
        visible_article_count: 0,
        class_title: "栏目".to_string(),
        stitle: "描述".to_string(),
        master_list: " \x0bmodB1\x0cmodB2 ".to_string(),
        ..entry.clone()
    };
    let text = section_board_format_entry(&cjk);
    assert!(text.starts_with("     0 ＋  Alpha"), "{text}");
    assert!(
        text.ends_with("modB1"),
        "only the first master shows: {text}"
    );
    assert!(
        text.contains("[栏目]    "),
        "class title padded to 10: {text}"
    );
    assert!(
        text.contains("描述              "),
        "stitle padded to 22: {text}"
    );

    cjk.master_list = "   ".to_string();
    assert!(section_board_format_entry(&cjk).ends_with("诚征版主中"));
}

#[test]
fn the_native_board_navigation_keys_wrap_and_page_by_the_window() {
    assert_eq!(section_board_move_pos(0, 3, KEY_DOWN, 2), 1);
    assert_eq!(section_board_move_pos(2, 3, KEY_DOWN, 2), 0);
    assert_eq!(section_board_move_pos(0, 3, KEY_UP, 2), 2);
    assert_eq!(section_board_move_pos(0, 3, KEY_PGDN, 2), 2);
    assert_eq!(section_board_move_pos(2, 3, KEY_PGDN, 2), 0);
    assert_eq!(section_board_move_pos(2, 3, KEY_PGUP, 2), 1);
    assert_eq!(section_board_move_pos(0, 3, KEY_PGUP, 2), 2);
    assert_eq!(section_board_move_pos(2, 3, KEY_HOME, 2), 0);
    assert_eq!(section_board_move_pos(0, 3, KEY_END, 2), 2);
    assert_eq!(section_board_move_pos(0, 3, KEY_DOLLAR, 2), 2);
    assert_eq!(section_board_move_pos(0, 3, KEY_SPACE, 2), 2);
    assert_eq!(section_board_move_pos(0, 3, KEY_CTRL_B, 2), 2);
    assert_eq!(section_board_move_pos(0, 3, KEY_CTRL_F, 2), 2);
    assert_eq!(section_board_move_pos(9, 3, b'q' as u32, 2), 2);
    assert_eq!(section_board_move_pos(0, 0, KEY_DOWN, 2), 0);
}

/// `test_section_list_display.c` #13: the category list counts only readable enabled
/// sections of a class, omits classes with none, and opens a class's readable sections.
#[tokio::test]
async fn the_category_list_counts_every_enabled_section_and_opens_a_class() {
    let mut session = native_session();
    let screen = native_run(&mut session, "group", b"\x1b").await;
    assert!(screen.contains("[栏目列表]"), "{screen}");
    assert!(screen.contains("版块数量"), "{screen}");
    assert!(
        screen.contains(
            "主选单[\x1b[1;32m←\x1b[0;37m,\x1b[1;32me\x1b[0;37m] \
             阅读[\x1b[1;32m→\x1b[0;37m,\x1b[1;32mr\x1b[0;37m] \
             选择[\x1b[1;32m↑\x1b[0;37m,\x1b[1;32m↓\x1b[0;37m] \
             添加[\x1b[1;32ma\x1b[0;37m,\x1b[1;32mA\x1b[0;37m] \
             搜寻[\x1b[1;32m/\x1b[0;37m] \
             求助[\x1b[1;32mh\x1b[0;37m]"
        ),
        "the KBS-style hint: {screen}"
    );
    // Class order by sort: Cat A (Zero, Alpha), Cat B (sBeta); Cat C has only the unreadable
    // Hidden, and the disabled section is not grouped and not counted.
    assert!(
        screen.contains("     2 ＋  catA                            [Cat A]"),
        "{screen}"
    );
    assert!(
        screen.contains("     1 ＋  catB                            [Cat B]"),
        "{screen}"
    );
    assert!(
        !screen.contains("catC"),
        "categories with no readable sections are omitted: {screen}"
    );
    assert!(
        !screen.contains("Disabled"),
        "disabled sections are not grouped: {screen}"
    );

    // A guest sees only the category holding guest-readable boards.
    let mut session = native_session();
    session.privs.level = P_GUEST;
    let screen = native_run(&mut session, "group", b"\x1b").await;
    assert!(screen.contains("catA"), "{screen}");
    assert!(
        !screen.contains("catB"),
        "guest omits categories without guest-readable boards: {screen}"
    );
    assert!(!screen.contains("catC"), "{screen}");

    // Down to Cat B, read it, leave the class screen, then leave the category list.
    let mut session = native_session();
    let screen = native_run(&mut session, "group", b"\x1b[Br\x1b[D\x1b[D").await;
    assert!(screen.contains("[Cat B]"), "class title: {screen}");
    assert!(
        screen.contains("sBeta"),
        "class screen lists its readable section: {screen}"
    );
    assert!(
        !screen.contains("Zero"),
        "other classes are hidden: {screen}"
    );
    assert!(
        screen.contains("[栏目列表]"),
        "the category list is redrawn on return: {screen}"
    );
}

/// An empty class (all members unreadable or disabled) shows the existing notice and takes a
/// key; a client without global `S_LIST` gets the same notice from the category list itself.
#[tokio::test]
async fn an_empty_native_list_shows_the_notice_and_takes_a_key() {
    let mut session = native_session();
    // Cat C has only Hidden (P_ADMIN_S), so its class view has no rows; the screen waits on
    // the notice for any key.
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b" "]);
    tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_class_display(&mut term, &mut session, 3, "Cat C"),
    )
    .await
    .expect("the empty class ends on its key");
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("没有可选项"), "{screen}");

    // Without S_LIST the category list itself has nothing to show.
    let mut session = native_session();
    session.privs.setpriv(0, S_POST).unwrap();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b" "]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_group(&mut term, &mut session))
        .await
        .expect("the empty category list ends on its key");
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("没有可选项"), "{screen}");
}

/// `test_section_list_display.c` #13: idle timeouts must not clear and redraw the list; only a
/// cursor move or a full redraw request repaints the native board lists.
#[tokio::test]
async fn idle_timeouts_do_not_redraw_the_native_board_lists() {
    for (view, title) in [("group", "[栏目列表]"), ("all", "[版块列表]")] {
        let mut session = native_session();
        let (mut term, client) = native_pair();
        let probe = tokio::spawn(async move {
            let mut client = client;
            let mut seen = Vec::new();
            let deadline = tokio::time::Instant::now() + NATIVE_TIMEOUT;
            while seen.is_empty() && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
                seen.extend_from_slice(&client.take_available());
            }
            // Let any trailing part of the first paint land, then sit idle across key timeouts.
            native_settle(&mut client, &mut seen, Duration::from_millis(150)).await;
            let mut idle = Vec::new();
            let idle_deadline = tokio::time::Instant::now() + NATIVE_QUIET;
            while tokio::time::Instant::now() < idle_deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
                idle.extend_from_slice(&client.take_available());
            }
            client.push(b"\x1b");
            (seen, idle)
        });
        let view = view.to_string();
        tokio::time::timeout(NATIVE_TIMEOUT, async {
            match view.as_str() {
                "group" => {
                    let _ = list_section_group(&mut term, &mut session).await;
                }
                _ => {
                    let _ = list_section_all(&mut term, &mut session).await;
                }
            }
        })
        .await
        .expect("the view ends on ESC");
        let (seen, idle) = probe.await.expect("probe task");
        let screen = String::from_utf8_lossy(&seen);
        assert!(screen.contains(title), "the view painted: {screen}");
        assert!(
            idle.is_empty(),
            "an idle timeout must not redraw the list: {} extra bytes: {}",
            idle.len(),
            String::from_utf8_lossy(&idle)
        );
    }
}

/// `test_section_list_display.c` #13: the all-boards list shows the live count, class,
/// description and trimmed master list in loader order, hides unreadable and disabled rows,
/// and follows the reader's level live.
#[tokio::test]
async fn the_all_boards_list_filters_by_privilege_and_level() {
    let mut session = native_session();
    let screen = native_run(&mut session, "all", b"\x1b").await;
    assert!(screen.contains("[版块列表]"), "{screen}");
    assert!(screen.contains("文章数量"), "{screen}");
    assert!(
        screen.contains("添加[\x1b[1;32ma\x1b[0;37m,\x1b[1;32mA\x1b[0;37m] 搜寻[\x1b[1;32m/\x1b[0;37m] 求助[\x1b[1;32mh\x1b[0;37m]"),
        "{screen}"
    );
    assert!(screen.contains("Zero"), "{screen}");
    assert!(screen.contains("诚征版主中"), "{screen}");
    assert!(
        screen.contains("   123 ＋  Alpha               [Cat A]     Alpha Desc            modA1"),
        "{screen}"
    );
    assert!(screen.contains("sBeta"), "{screen}");
    assert!(screen.contains("[Cat B]"), "{screen}");
    assert!(screen.contains("modB1"), "{screen}");
    assert!(
        !screen.contains("modB2"),
        "only the first master fits the row: {screen}"
    );
    assert!(
        !screen.contains("Hidden"),
        "unreadable sections are hidden: {screen}"
    );
    assert!(
        !screen.contains("Disabled"),
        "disabled sections are hidden: {screen}"
    );

    // A guest sees only guest-readable sections.
    let mut session = native_session();
    session.privs.level = P_GUEST;
    let screen = native_run(&mut session, "all", b"\x1b").await;
    assert!(screen.contains("Zero"), "{screen}");
    assert!(screen.contains("Alpha"), "{screen}");
    assert!(
        !screen.contains("sBeta"),
        "guest does not see user-level boards: {screen}"
    );
    assert!(!screen.contains("Hidden"), "{screen}");

    // Enter/r opens the selected board's article list and ESC returns to the board list.
    let mut session = native_session();
    let screen = native_run(&mut session, "all", b"r\x1b[D\x1b[D").await;
    assert!(
        screen.contains("讨论区 [Zero]"),
        "the board list opened: {screen}"
    );
    assert!(
        screen.contains("[版块列表]"),
        "the all-boards list is redrawn on return: {screen}"
    );
}

/// The favourites view runs each enabled section through `favor_section_filter`, so only the
/// starred, readable ones are listed; nothing starred shows the notice instead of an empty grid.
#[tokio::test]
async fn the_favorite_boards_view_lists_only_starred_sections() {
    let mut session = native_session();
    session.section_favor = crate::section_favor::SectionFavor::from_base(7, vec![10]);
    let screen = native_run(&mut session, "favor", b"\x1b").await;
    assert!(screen.contains("[版块收藏]"), "{screen}");
    assert!(screen.contains("     7 ＋ @sBeta"), "{screen}");
    assert!(
        !screen.contains("Alpha"),
        "non-favorites are hidden: {screen}"
    );

    let mut session = native_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b" "]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_favor(&mut term, &mut session))
        .await
        .expect("the empty favorite list ends on its key");
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("没有可选项"), "{screen}");
}

/// The favorite controls (`section_list_display.c:2829-2937`, v1.16.1): `a` stars the board
/// under the cursor and redraws its `@` marker; `d` asks first and removes it on `y`.
#[tokio::test]
async fn the_board_favorite_controls_add_and_remove_the_current_board() {
    // Row order: Zero (catA, sid 30), Alpha (catA, sid 20), sBeta (catB, sid 10).
    let mut session = native_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"a", b"\x1b"]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
        .await
        .expect("the board list ends on its keys");
    let screen = native_screen(typed.await.unwrap());
    assert!(session.section_favor.is_favor(30));
    assert!(screen.contains("     0 ＋ @Zero"), "{screen}");

    // `d` keeps the board when the [y/N] prompt is accepted as the default N.
    let mut session = native_session();
    session.section_favor = crate::section_favor::SectionFavor::from_base(7, vec![30]);
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"d", b"\r", b"\x1b"]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
        .await
        .expect("the board list ends on its keys");
    let screen = native_screen(typed.await.unwrap());
    assert!(
        screen.contains("确定删除收藏版块 Zero 吗[y/N]? "),
        "{screen}"
    );
    assert!(session.section_favor.is_favor(30));

    // Replacing the default N with y removes it and the row loses its marker.
    let mut session = native_session();
    session.section_favor = crate::section_favor::SectionFavor::from_base(7, vec![30]);
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"d", b"\x7f", b"y", b"\r", b"\x1b"]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
        .await
        .expect("the board list ends on its keys");
    let screen = native_screen(typed.await.unwrap());
    assert!(!session.section_favor.is_favor(30));
    assert!(screen.contains("     0 ＋  Zero"), "{screen}");
}

/// `A` opens the section prefix prompt, confirms with the default Y, and stars the chosen board.
#[tokio::test]
async fn the_board_favorite_search_adds_the_selected_board() {
    let mut session = native_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"A", b"al\r", b"\r", b"\x1b"]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
        .await
        .expect("the board list ends on its keys");
    let screen = native_screen(typed.await.unwrap());
    assert!(session.section_favor.is_favor(20));
    assert!(screen.contains("查找版块: "), "{screen}");
    assert!(screen.contains("确定收藏版块 Alpha 吗(Y/n)? "), "{screen}");
    assert!(screen.contains("   123 ＋ @Alpha"), "{screen}");
}

/// A full favorite list refuses a new board and shows the limit notice.
#[tokio::test]
async fn a_full_favorite_list_warns_on_add() {
    let mut session = native_session();
    let cap = crate::section_favor::MAX_FAVOR_SID_BASE_CNT as i32;
    session.section_favor =
        crate::section_favor::SectionFavor::from_base(7, (31..=30 + cap).collect());
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"a", b" ", b"\x1b"]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
        .await
        .expect("the board list ends on its keys");
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("收藏数量已达上限"), "{screen}");
    assert!(!session.section_favor.is_favor(30));
}

/// `/` opens the inline board search, typing filters rows live, and ESC returns to the
/// list; `s`/`S`/Ctrl-S no longer open the old prompt.
#[tokio::test]
async fn the_native_boards_search_key_prompt_cancels_back_to_the_list() {
    let mut session = native_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"/", b"a", b"\x1b", b"\x1b"]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
        .await
        .expect("the board list ends on its keys");
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("查找版块: "), "{screen}");
    assert!(screen.contains("Alpha"), "{screen}");
    assert!(
        screen.contains("[版块列表]"),
        "cancel returns to the list: {screen}"
    );

    for key in [b"s".as_slice(), b"S", b"\x13"] {
        let mut session = native_session();
        let (mut term, client) = native_pair();
        let typed = native_feed(client, &[key, b"\x1b"]);
        tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
            .await
            .expect("the board list ends on its keys");
        let screen = native_screen(typed.await.unwrap());
        assert!(
            !screen.contains("查找版块: "),
            "key {key:?} no longer opens the search: {screen}"
        );
    }
}

fn search_session() -> Session {
    let mut session = crate::session::offline_session();
    session.privs.setpriv(0, S_LIST).unwrap();
    let mut board = Board::default();
    board.create_section(1, "SysOp", "SysOp", "").unwrap();
    board.create_section(2, "SysOp2", "SysOp2", "").unwrap();
    board.create_section(3, "SMTP", "SMTP", "").unwrap();
    board.create_section(99, "Hidden", "Hidden", "").unwrap();
    *session.state.board_mut() = board;
    session.state.publish_roster(Roster::default());
    session
}

#[tokio::test]
async fn the_section_search_select_returns_a_single_readable_match() {
    let mut session = search_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"smt\r"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on its input");
    assert_eq!(found, Ok(Some("SMTP".to_string())));
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("查找版块: "), "{screen}");
    assert!(screen.contains("匹配到版块: SMTP"), "{screen}");

    // A match the reader may not list is reported and Enter keeps the search open; ESC cancels.
    let mut session = search_session();
    session.privs.setpriv(3, S_NONE).unwrap();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"smt", b"\r", b"\x1b"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on ESC");
    assert_eq!(found, Ok(None));
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("没有找到符合条件的版块"), "{screen}");
}

#[tokio::test]
async fn the_section_search_select_lists_candidates_and_selects_the_first_on_enter() {
    // Several candidates are listed live; ESC cancels without choosing.
    let mut session = search_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"s", b"\x1b"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on ESC");
    assert_eq!(found, Ok(None));
    let screen = native_screen(typed.await.unwrap());
    assert!(
        screen.contains("存在多个匹配的版块，请继续输入或按\x1b[1;33mEnter\x1b[m选择第一个"),
        "{screen}"
    );
    assert!(screen.contains("SysOp"), "{screen}");
    assert!(screen.contains("SMTP"), "{screen}");

    // Enter chooses the first candidate even when several match and the prefix is not a full name.
    let mut session = search_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"sy", b"\r"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on Enter");
    assert_eq!(found, Ok(Some("SysOp".to_string())));
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("存在多个匹配的版块"), "{screen}");

    // Enter without a match reports it and keeps editing; ESC cancels.
    let mut session = search_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"zz", b"\r", b"\x1b"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on ESC");
    assert_eq!(found, Ok(None));
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("没有找到符合条件的版块"), "{screen}");

    // An invalid section name is reported in place without waiting for a key.
    let mut session = search_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"bad-name", b"\r", b"\x1b"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on ESC");
    assert_eq!(found, Ok(None));
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("版块名称格式非法"), "{screen}");

    // Enter on an empty input asks for a name or prefix; ESC still cancels.
    let mut session = search_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"\r", b"\x1b"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on ESC");
    assert_eq!(found, Ok(None));
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("请输入版块名称或前缀"), "{screen}");

    // More than 60 candidates list the first 60 and print the overflow notice.
    let mut session = crate::session::offline_session();
    session.privs.setpriv(0, S_LIST).unwrap();
    let mut board = Board::default();
    for i in 0..61 {
        board
            .create_section(i + 1, &format!("Sec{i:03}"), "Sec", "")
            .unwrap();
    }
    *session.state.board_mut() = board;
    session.state.publish_roster(Roster::default());
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"sec", b"\r"]);
    let found = tokio::time::timeout(
        NATIVE_TIMEOUT,
        section_list_search_select(&mut term, &mut session),
    )
    .await
    .expect("the search ends on Enter");
    assert_eq!(found, Ok(Some("Sec000".to_string())));
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("还有更多..."), "{screen}");
    assert!(screen.contains("Sec059"), "{screen}");
    assert!(!screen.contains("Sec060"), "{screen}");
}

/// `section_board_format_ex_entry` (`section_list_display.c:2405-2432`, v1.16): the digest
/// view prints the visible digest count in the first column and the update date in the last.
#[test]
fn the_excerption_board_row_shows_its_count_and_update_date() {
    use chrono::TimeZone;
    let entry = SectionBoardEntry {
        sid: 20,
        class_id: 1,
        section_sort_order: 30,
        visible_article_count: 123,
        read_user_level: P_GUEST,
        class_name: "catA".to_string(),
        class_title: "Cat A".to_string(),
        sname: "Alpha".to_string(),
        stitle: "Alpha Desc".to_string(),
        master_list: "modA1 ".to_string(),
        ex_article_count: 7,
        ex_menu_tm: 1_700_000_000,
        is_favor: false,
    };
    let date = chrono::Local
        .timestamp_opt(1_700_000_000, 0)
        .single()
        .unwrap()
        .format("%Y.%m.%d")
        .to_string();
    assert_eq!(
        section_board_format_ex_entry(&entry),
        format!("     7 ＋  Alpha               [Cat A]     Alpha Desc            {date}")
    );
    let mut untimed = entry.clone();
    untimed.ex_menu_tm = 0;
    assert!(
        section_board_format_ex_entry(&untimed).ends_with("Alpha Desc            "),
        "a board with no digest timestamp leaves the date blank"
    );
}

/// `section_board_filter_entries` (`section_list_display.c:2583-2599`, v1.16): ASCII
/// case-insensitive prefix match; a name shorter than the prefix never matches.
#[test]
fn the_board_filter_matches_prefixes_case_insensitively() {
    let entry = |sname: &str| SectionBoardEntry {
        sname: sname.to_string(),
        ..SectionBoardEntry::default()
    };
    let entries = vec![entry("Alpha"), entry("alpha2"), entry("Beta"), entry("al")];
    let names =
        |rows: Vec<SectionBoardEntry>| rows.into_iter().map(|e| e.sname).collect::<Vec<_>>();
    assert_eq!(
        names(section_board_filter_entries(&entries, b"AL")),
        vec!["Alpha", "alpha2", "al"]
    );
    assert_eq!(
        names(section_board_filter_entries(&entries, b"alph")),
        vec!["Alpha", "alpha2"]
    );
    assert!(section_board_filter_entries(&entries, b"xyz").is_empty());
}

/// The native excerption announcement list (`list_section_ex_group`, v1.16): its category
/// screen opens the class's digest boards under the `更新时间` header.
#[tokio::test]
async fn the_excerption_announcement_list_uses_the_native_ex_views() {
    use chrono::TimeZone;
    let mut session = native_session();
    let date = chrono::Local
        .timestamp_opt(1_700_000_000, 0)
        .single()
        .unwrap()
        .format("%Y.%m.%d")
        .to_string();
    {
        let mut board = session.state.board_mut();
        let alpha = board.section_mut(20).unwrap();
        alpha.ex_article_count = 5;
        alpha.ex_menu_tm = 1_700_000_000;
        let zero = board.section_mut(30).unwrap();
        zero.ex_article_count = 2;
        zero.ex_menu_tm = 0;
    }
    let screen = native_run(&mut session, "ex", b"\r\x1b[D\x1b[D").await;
    assert!(screen.contains("精华公布栏"), "{screen}");
    assert!(screen.contains("[Cat A]"), "{screen}");
    assert!(screen.contains("精华区 > Cat A"), "{screen}");
    assert!(screen.contains("更新时间"), "{screen}");
    assert!(screen.contains("     5 ＋  Alpha"), "{screen}");
    assert!(screen.contains("     2 ＋  Zero"), "{screen}");
    assert!(screen.contains(&date), "{screen}");
}

/// The inline board search (`/` typing `z` Enter) opens the first matching board.
#[tokio::test]
async fn the_native_board_inline_search_opens_the_first_match() {
    let mut session = native_session();
    let (mut term, client) = native_pair();
    let typed = native_feed(client, &[b"/", b"z", b"\r", b"\x1b", b"\x1b"]);
    tokio::time::timeout(NATIVE_TIMEOUT, list_section_all(&mut term, &mut session))
        .await
        .expect("the board list ends on its keys");
    let screen = native_screen(typed.await.unwrap());
    assert!(screen.contains("查找版块: "), "{screen}");
    assert!(screen.contains("讨论区 [Zero]"), "{screen}");
    assert!(screen.contains("[版块列表]"), "{screen}");
}
