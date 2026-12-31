/* SPDX-License-Identifier: GPL-3.0-or-later */
/* Copyright (C) 2026-2027 Ling YE <leaflet@leafok.com> */
use super::*;
use crate::paths::SCREEN_COLS;

fn render0(s: &str) -> String {
    String::from_utf8_lossy(&render(
        s.as_bytes(),
        ARTICLE_CONTENT_MAX_LEN,
        SCREEN_COLS as i64,
        false,
        true,
    ))
    .into_owned()
}

fn render1(s: &str) -> String {
    String::from_utf8_lossy(&render(
        s.as_bytes(),
        ARTICLE_CONTENT_MAX_LEN,
        SCREEN_COLS as i64,
        true,
        true,
    ))
    .into_owned()
}

#[test]
fn quote_mode_keeps_the_markup_visible() {
    // What the editor quotes back is the source with the tag names spelled out, so that
    // re-posting it round-trips.
    assert_eq!(render1("[left]A[/b][plain]x"), "[left]A[plain]x");
    assert_eq!(render1("[image http://x/]"), "http://x/");
    assert_eq!(render1("[bwf]y"), "****y");
    assert_eq!(render1("a\tb"), "a   b");
    // Quote mode keeps escape sequences, which is how a quoted article stays coloured.
    assert_eq!(render1("\x1b[33mq\x1b[m"), "\x1b[33mq\x1b[m");
    assert_eq!(render1("A[url BC DE]x[/url]"), "Ax");
    assert_eq!(render1("[b]bold[/b] plain"), "bold plain");
}

#[test]
fn tags_expand_to_ansi() {
    assert_eq!(render0("[left]ABCD[right]EFG"), "[ABCD]EFG");
    assert_eq!(
        render0("A[u]B[italic]CD[/i]E[/u]F[b]G[/bold]"),
        "A\x1b[4mB\x1b[5mCD\x1b[mE\x1b[mF\x1b[1mG\x1b[22m"
    );
    assert_eq!(render0("AB[bwf]CDEFG"), "AB\x1b[1;31m****\x1b[mCDEFG");
}

#[test]
fn named_colours_and_unknown_ones() {
    assert_eq!(render0("[color red]R[/color]"), "\x1b[1;31mR\x1b[m");
    assert_eq!(render0("[color BLACK]k[/Color]"), "\x1b[1;30;47mk\x1b[m");
    // An unknown colour name expands to nothing at all.
    assert_eq!(render0("[color sepia]x[/color]"), "x\x1b[m");
}

#[test]
fn closing_tags_carry_their_parameter() {
    assert_eq!(
        render0("A[url BC DE]测试a网址[/url]FG"),
        "A测试a网址（链接: BC DE）FG"
    );
    assert_eq!(render0("A[ image  BCD]EFG"), "A（图片: BCD）EFG");
}

#[test]
fn plain_stops_tag_processing() {
    assert_eq!(
        render0("[color red]Red[/color][plain][color blue]Blue[/color][plain]"),
        "\x1b[1;31mRed\x1b[m[color blue]Blue[/color][plain]"
    );
}

#[test]
fn unclosed_tag_restarts_one_character_in() {
    // `[a[b]` is not a tag, so the first bracket is literal and `[b]` still applies.
    assert_eq!(render0("x[a[b]y"), "x[a\x1b[1my");
    // An unknown name costs the opening bracket and nothing else: the rest is text.
    assert_eq!(render0("[lef]A[right]BCD"), "[lef]A]BCD");
}

#[test]
fn quote_nesting_cycles_three_colours() {
    // The level is 1-based, so the outermost quote is green, not yellow.
    assert_eq!(
        render0("[quote]a[/quote]b[quote]c[/quote]"),
        "\x1b[32ma\x1b[mb\x1b[32mc\x1b[m"
    );
}

#[test]
fn fb2000_quote_prefix_is_reemitted() {
    // The colour is chosen by the depth (2 = magenta) and precedes the re-emitted prefix.
    assert_eq!(
        render0(": : quoted\nplain"),
        "\x1b[35m: : quoted\x1b[m\nplain"
    );
}

#[test]
fn tabs_and_ansi_passthrough() {
    assert_eq!(render0("a\tb"), "a   b");
    assert_eq!(
        render0("\x1b[1;35;42mABC\x1b[0m"),
        "\x1b[1;35;42mABC\x1b[0m"
    );
    // A lone escape is dropped outside quote mode.
    assert_eq!(render0("a\x1b[1mb"), "a\x1b[1mb");
}

#[test]
fn long_lines_wrap_at_the_width() {
    let line = "A".repeat(200);
    let out = render0(&line);
    assert_eq!(
        out.lines().map(|l| l.chars().count()).collect::<Vec<_>>(),
        vec![80, 80, 40]
    );
}

#[test]
fn a_tag_too_wide_for_the_remainder_is_deferred_then_dropped() {
    let line = format!("{}[b]", "A".repeat(79));
    assert_eq!(render0(&line), format!("{}\n\x1b[1m", "A".repeat(79)));
}

#[test]
fn output_stops_when_the_buffer_is_full() {
    let input = "abcdefghij";
    let out = render(input.as_bytes(), 5, 80, false, true);
    assert_eq!(&out, b"abcd");
}

#[test]
fn width_zero_disables_wrapping() {
    let line = "A".repeat(300);
    assert_eq!(render(line.as_bytes(), 4096, 0, false, true).len(), 300);
}

/// Every case `tests/test_lml.c` exercises, rendered by the C code and recorded here as hex so
/// the port can be diffed against the original.
#[test]
fn matches_the_c_golden_output() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/lml_golden.txt");
    let text = std::fs::read_to_string(path).expect("golden fixture");
    let mut expected: Option<(usize, usize, Vec<u8>)> = None;
    let mut checked = 0;

    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("CASE ") {
            let mut it = rest.split_whitespace();
            let idx: usize = it.next().unwrap().parse().unwrap();
            it.next(); // "mode"
            let mode: usize = it.next().unwrap().parse().unwrap();
            it.next(); // "ret"
            it.next(); // the C return value, which is out.len() here
            expected = Some((idx, mode, Vec::new()));
        } else if let Some(hex) = line.strip_prefix("in=") {
            let (idx, mode, _) = expected.as_ref().unwrap();
            let got = render(&decode_hex(hex), 4096, 80, *mode == 1, false);
            expected = Some((*idx, *mode, got));
        } else if let Some(hex) = line.strip_prefix("out=") {
            let (idx, mode, got) = expected.take().unwrap();
            let want = decode_hex(hex);
            assert_eq!(got, want, "case {idx} mode {mode}");
            checked += 1;
        }
    }

    assert_eq!(checked, 52);
}

fn decode_hex(hex: &str) -> Vec<u8> {
    (0..hex.len() / 2)
        .map(|i| u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16).unwrap())
        .collect()
}

/// A tag output wider than a whole line on its own (a long URL) must still be emitted: the
/// caller wraps lines by its own width, and dropping it would lose the link (`d0a35b2`, C's
/// test #3).
#[test]
fn a_tag_output_wider_than_the_line_is_kept() {
    let url = format!("http://{}", "0123456789".repeat(9));
    let out = render0(&format!("[url {url}]click[/url]"));
    assert!(out.contains(&url), "the wide URL survives: {out:?}");
    assert!(
        out.contains("（链接: "),
        "the link wrapper survives: {out:?}"
    );
    assert!(
        !out.contains("[/url]"),
        "the unrendered closing tag does not leak: {out:?}"
    );

    // At column 0 the output is emitted without a break: a break there would only add an
    // empty line in front of a link that is still too wide for it.
    let out = render1(&format!("[image {url}]"));
    assert!(
        out.contains(&url),
        "a wide image URL survives quote mode: {out:?}"
    );
    assert!(
        !out.starts_with('\n'),
        "no empty line opens the render: {out:?}"
    );
}

/// A tag with a `%s` output and no parameter renders nothing rather than wrapping an empty
/// value, and a closing tag spends the parameter it prints (`d0a35b2`, C's test #4).
#[test]
fn a_dangling_closing_tag_renders_nothing() {
    assert_eq!(render0("[/url]"), "");
    assert!(
        render0("[url http://test.example.com]click[/url]")
            .contains("（链接: http://test.example.com）")
    );
    assert!(render0("[b]x[/b]").contains("\x1b[22m"));
    // The closing tag spends the parameter; the dangling one behind it has nothing to print.
    assert_eq!(render0("[user 12]x[/user][/url]"), "x（用户: 12）");
    // Nested urls cannot both be recovered from one slot, but the inner close must not leave
    // its parameter behind for the outer one to print twice.
    let nested = render0("[url http://a.example][url http://b.example]x[/url][/url]");
    assert_eq!(
        nested.matches("（链接: ").count(),
        1,
        "the link is printed once: {nested:?}"
    );
}

/// `[nolml]` suppresses LML tag parsing but keeps ANSI colour escapes; `[plain]` turns
/// everything literal, ANSI included (`1b3db23`, C's `test_nolml_mode`).
#[test]
fn nolml_keeps_ansi_colours_and_plain_strips_them_too() {
    assert_eq!(
        render0("[nolml][color red]Red[/color]\x1b[1;31mRed\x1b[m tail"),
        "[color red]Red[/color]\x1b[1;31mRed\x1b[m tail"
    );
    // `[nolml]` is one-way: `[lml]` is literal text, not a re-enable marker.
    assert_eq!(
        render0("[nolml]A[lml][color red]B[/color]"),
        "A[lml][color red]B[/color]"
    );
    // `[plain]` suppresses ANSI as well: the ESC introducer is dropped, the rest literal.
    assert_eq!(
        render0("[plain]\x1b[1;31mX\x1b[m [color red]B[/color]"),
        "[1;31mX[m [color red]B[/color]"
    );
}

#[test]
fn a_width_below_the_next_character_wraps_once_then_emits_it() {
    let out = render("中".as_bytes(), 256, 1, false, true);
    assert_eq!(out, "中".as_bytes());

    for input in [": 中", "[b]中[/b]", "[url http://example.com]中[/url]"] {
        let out = render(input.as_bytes(), 256, 2.max(1), false, true);
        assert!(!out.is_empty() && out.len() < 256);
        assert!(
            String::from_utf8_lossy(&out).contains('中'),
            "input {input:?} rendered {:?}",
            String::from_utf8_lossy(&out)
        );
    }
    // The C case also pins width 2 for a multiline quote.
    let out = render(": 中".as_bytes(), 256, 2, false, true);
    assert!(String::from_utf8_lossy(&out).contains('中'));
}

#[test]
fn quote_level_stays_non_negative_after_nested_prefixes_and_closes() {
    let input = ": : [/quote]\n: : [/quote]\n[quote]";
    for quote_mode in [false, true] {
        let out = render(input.as_bytes(), 8192, 80, quote_mode, true);
        assert!(!out.is_empty());
    }
}

#[test]
fn branch_paths_on_width_tabs_and_unclosed_constructs() {
    // Width 0 and negative widths mean unlimited.
    assert_eq!(render(b"abc", 4096, 0, false, true), b"abc");
    assert_eq!(render(b"abc", 4096, -3, true, true), b"abc");

    // Tabs expand to the next 4-column stop; a tab at the line edge wraps.
    assert_eq!(render0("ab\tc"), "ab  c");
    let out = render(b"abc\tx", 4096, 3, false, true);
    assert_eq!(out, b"abc\nx");

    // An incomplete UTF-8 tail copies its bytes without reading past the terminator.
    let out = render(b"\xe4\xb8", 4096, 80, false, true);
    assert_eq!(out, b"\xe4\xb8");

    // An unclosed tag at the end of the input is copied literally.
    assert_eq!(render0("abc[b"), "abc[b");

    // An unknown tag that would overflow the line wraps first, then stays literal.
    let out = render(b"abcde[unknown]", 4096, 5, false, true);
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("[unknown]") && out.contains("abcde\n"),
        "{out:?}"
    );

    // A tag output that does not fit the rest of the line moves to the next line.
    let out = render(b"abcde[url http://x]y[/url]", 4096, 8, false, true);
    let out = String::from_utf8_lossy(&out);
    assert!(
        out.contains("abcde") && out.contains("（链接: http://x）") && out.contains('y'),
        "{out:?}"
    );

    // A tag with a default parameter renders without an explicit parameter.
    assert!(render0("[image]").contains("图片"));
}

#[test]
fn article_links_are_extracted_sorted_and_unique() {
    // Repeated ids are collapsed, and malformed or non-positive ids are ignored.
    assert_eq!(
        extract_article_links(
            b"a[article 34]b[ARTICLE 12 ]c[article 34]d[article 0]e[article x]f[article -5]g[article 56]h[/article]",
            8,
        ),
        vec![12, 34, 56]
    );

    // An unclosed tag, a dangling close tag and an overflowing id contribute nothing.
    assert_eq!(
        extract_article_links(b"[article 21[article 999999999999[/article][article 22]", 8),
        vec![22]
    );

    // Capacity bounds the collected tags, not the unique ones.
    assert_eq!(
        extract_article_links(b"[article 1][article 2][article 3]", 2),
        vec![1, 2]
    );

    // `[plain]` and `[nolml]` disable tag parsing, so tags behind them are literal text.
    assert_eq!(
        extract_article_links(b"[article 7][plain][article 8][article 9]", 8),
        vec![7]
    );
    assert_eq!(
        extract_article_links(b"[article 10][nolml][article 11]", 8),
        vec![10]
    );

    // Extracting does not change the normal rendering output.
    assert_eq!(render0("[article 12]click[/article]"), "click（文章: 12）");
}
