use super::*;

#[test]
fn parser_projects_vt_styles_alternate_screen_and_resize() {
    let mut buffer = VtBuffer::new(4, 12, 0);
    let input = b"main\x1b[31mred\x1b[0m\x1b[?1049hALT";
    assert!(buffer.push(0, input));
    let alternate = buffer.project();
    assert!(alternate.rows[0].text.starts_with("ALT"));
    assert!(buffer.push(input.len() as u64, b"\x1b[?1049l"));
    buffer.resize(5, 14);
    let main = buffer.project();
    assert_eq!(main.rows.len(), 5);
    assert!(main.rows[0].text.starts_with("mainred"));
    assert!(
        main.rows[0]
            .styles
            .iter()
            .any(|span| span.foreground == Some(0xcd0000))
    );
}

#[test]
fn alternate_screen_switch_changes_scroll_routing_without_a_resize() {
    let mut buffer = VtBuffer::new(4, 12, 0);
    assert!(!buffer.alternate_screen());
    assert_eq!(buffer.scroll_input(1, 0, 0), None);

    assert!(buffer.push(0, b"\x1b[?1049h"));
    assert!(buffer.alternate_screen());
    assert_eq!(
        buffer.scroll_input(1, 0, 0).as_deref(),
        Some(b"\x1b[A".as_slice())
    );

    assert!(buffer.push(buffer.offset, b"\x1b[?1049l"));
    assert!(!buffer.alternate_screen());
    assert_eq!(buffer.scroll_input(1, 0, 0), None);
}

#[test]
fn control_strings_never_become_platform_actions_or_visible_payload() {
    let mut buffer = VtBuffer::new(4, 40, 0);
    let input = b"A\x1b]52;c;clip-payload\x07\x1b]0;title-data\x07\x1b]8;;https://outside.test\x1b\\B\x1b]8;;\x1b\\\x1bPqDCS-payload\x1b\\C";
    assert!(buffer.push(0, input));
    let frame = buffer.project();
    let shown = frame
        .rows
        .iter()
        .map(|row| row.text.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(shown.contains("ABC"));
    for forbidden in [
        "clip-payload",
        "title-data",
        "outside.test",
        "DCS-payload",
        "\x1b",
    ] {
        assert!(!shown.contains(forbidden));
    }
}

#[test]
fn output_gaps_reset_the_parser_and_stale_offsets_are_rejected() {
    let mut buffer = VtBuffer::new(4, 20, 10);
    assert!(buffer.push(10, b"previous"));
    assert!(!buffer.push(10, b"duplicate"));
    assert!(buffer.gap(18, 30));
    assert!(buffer.push(30, b"new"));
    let frame = buffer.project();
    assert!(frame.rows[0].text.starts_with("new"));
    assert!(frame.rows.iter().all(|row| !row.text.contains("previous")));
}

#[test]
fn returning_from_scrollback_exposes_the_prompt_and_only_the_remote_echo() {
    let mut buffer = VtBuffer::new(2, 12, 0);
    assert!(buffer.push(0, b"old\r\nnew\r\n$ "));
    let confirmed = buffer.offset;
    buffer.scroll(1);
    let history = buffer.project();
    assert_eq!(history.scrollback, 1);
    assert_eq!(history.rows[1].text.trim_end(), "new");

    assert!(buffer.return_to_live());
    let live = buffer.project();
    assert_eq!(live.scrollback, 0);
    assert_eq!(live.rows[1].text.trim_end(), "$");
    assert_eq!(buffer.offset, confirmed);
    assert!(!buffer.return_to_live());

    assert!(buffer.push(confirmed, b"x"));
    assert_eq!(buffer.project().rows[1].text.trim_end(), "$ x");
    buffer.scroll(1);
    assert!(buffer.push(buffer.offset, b"y"));
    assert_eq!(buffer.project().scrollback, 1);
}

#[test]
fn echo_reuses_unchanged_rows_but_reprojects_moved_cursor_and_new_geometry() {
    let mut buffer = VtBuffer::new(4, 12, 0);
    let initial = buffer.project();
    assert!(buffer.push(0, b"echo"));
    let echo = buffer.project();
    assert!(echo.rows[0].text.starts_with("echo"));
    assert!(!Arc::ptr_eq(&initial.rows[0], &echo.rows[0]));
    assert!(
        initial.rows[1..]
            .iter()
            .zip(&echo.rows[1..])
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );
    assert!(echo.rows[0].styles.iter().any(|span| span.inverse));

    assert!(buffer.push(4, b"\x1b[2;1H"));
    let moved = buffer.project();
    assert!(!moved.rows[0].styles.iter().any(|span| span.inverse));
    assert!(moved.rows[1].styles.iter().any(|span| span.inverse));
    assert!(Arc::ptr_eq(&moved.rows[2], &echo.rows[2]));

    buffer.resize(4, 14);
    let resized = buffer.project();
    assert_eq!(resized.rows[2].text.len(), 14);
    assert!(!Arc::ptr_eq(&moved.rows[2], &resized.rows[2]));
}

#[test]
fn changed_row_reuses_cell_text_with_the_same_utf16_style_offsets_as_a_fresh_projection() {
    let initial = "A界\x1b[31me\u{301}\x1b[0m".as_bytes();
    let replace_first_cell = "\x1b[1;1He\u{301}".as_bytes();
    let mut incremental = VtBuffer::new(4, 12, 0);
    assert!(incremental.push(0, initial));
    let _ = incremental.project();
    assert!(incremental.push(initial.len() as u64, replace_first_cell));
    let updated = incremental.project();

    let mut uncached = VtBuffer::new(4, 12, 0);
    assert!(uncached.push(0, initial));
    assert!(uncached.push(initial.len() as u64, replace_first_cell));
    let expected = uncached.project();
    let (updated, expected) = (&updated.rows[0], &expected.rows[0]);
    assert!(updated.text.starts_with("e\u{301}界e\u{301}"));
    assert_eq!(updated.text, expected.text);
    assert_eq!(updated.styles.len(), expected.styles.len());
    for (updated, expected) in updated.styles.iter().zip(&expected.styles) {
        assert_eq!((updated.start, updated.end), (expected.start, expected.end));
        assert!(updated.matching(expected));
    }
}

fn numbered(rows: u16, lines: usize) -> VtBuffer {
    let mut buffer = VtBuffer::new(rows, 8, 0);
    let text = (0..lines)
        .map(|line| format!("l{line}"))
        .collect::<Vec<_>>()
        .join("\r\n");
    assert!(buffer.push(0, text.as_bytes()));
    buffer
}

fn frozen_lines(text: &ScreenText) -> Vec<&str> {
    text.rows
        .iter()
        .map(|row| row.output.text.trim_end())
        .collect()
}

#[test]
fn freezing_returns_history_and_screen_once_and_keeps_the_viewport() {
    let mut buffer = numbered(3, 5);
    let live = buffer.freeze();
    assert_eq!(frozen_lines(&live), ["l0", "l1", "l2", "l3", "l4"]);
    assert_eq!((live.first_row, live.visible_rows), (2, 3));
    assert!(live.complete && !live.alternate_screen);
    // The cursor is not part of the text.
    assert!(
        live.rows
            .iter()
            .all(|row| row.output.styles.iter().all(|span| !span.inverse))
    );

    buffer.scroll(1);
    let before = buffer.project();
    let scrolled = buffer.freeze();
    assert_eq!(scrolled.first_row, 1);
    assert_eq!(frozen_lines(&scrolled), frozen_lines(&live));
    let after = buffer.project();
    assert_eq!((before.scrollback, after.scrollback), (1, 1));
    assert!(
        before
            .rows
            .iter()
            .zip(&after.rows)
            .all(|(a, b)| Arc::ptr_eq(a, b))
    );
}

// More history than screen rows needs `overflow-checks = false` for vt100 in
// the dev profile, because vt100 0.15.2 relies on a wrapping subtraction.
#[test]
fn freezing_pages_through_more_history_than_one_screen() {
    let mut buffer = numbered(3, 20);
    let text = buffer.freeze();
    let expected = (0..20).map(|line| format!("l{line}")).collect::<Vec<_>>();
    assert_eq!(frozen_lines(&text), expected);
    assert_eq!(text.first_row, 17);
    assert!(text.complete);

    let mut buffer = numbered(3, 250);
    let text = buffer.freeze();
    let expected = (47..250).map(|line| format!("l{line}")).collect::<Vec<_>>();
    assert_eq!(frozen_lines(&text), expected);
    assert_eq!(text.first_row, 200);
    assert!(!text.complete);
}

#[test]
fn freezing_marks_soft_wraps_but_not_real_line_ends() {
    let mut buffer = VtBuffer::new(3, 5, 0);
    assert!(buffer.push(0, b"abcdefg\r\n12345\r\nx\r\ny"));
    let text = buffer.freeze();
    assert_eq!(frozen_lines(&text), ["abcde", "fg", "12345", "x", "y"]);
    assert_eq!(
        text.rows.iter().map(|row| row.wrapped).collect::<Vec<_>>(),
        [true, false, false, false, false]
    );
}

#[test]
fn an_alternate_screen_freezes_without_the_history_behind_it() {
    let mut buffer = numbered(3, 5);
    assert!(buffer.push(buffer.offset, b"\x1b[?1049hALT"));
    let alternate = buffer.freeze();
    assert_eq!(frozen_lines(&alternate), ["ALT", "", ""]);
    assert_eq!((alternate.first_row, alternate.visible_rows), (0, 3));
    assert!(alternate.alternate_screen && !alternate.complete);

    assert!(buffer.push(buffer.offset, b"\x1b[?1049l"));
    let main = buffer.freeze();
    assert_eq!(frozen_lines(&main), ["l0", "l1", "l2", "l3", "l4"]);
    assert!(main.complete && !main.alternate_screen);
}

#[test]
fn history_wider_than_the_current_grid_keeps_its_full_text() {
    let mut buffer = VtBuffer::new(2, 10, 0);
    assert!(buffer.push(0, b"0123456789\r\na\r\nb"));
    buffer.resize(2, 4);
    let text = buffer.freeze();
    assert_eq!(text.rows[0].output.text, "0123456789");
    assert_eq!(text.rows[1].output.text, "a   ");
    assert_eq!(text.rows[2].output.text, "b   ");
}

#[test]
fn missing_older_output_is_never_reported_as_complete() {
    let mut replayed = VtBuffer::new(3, 8, 5);
    assert!(replayed.push(5, b"tail"));
    assert!(!replayed.freeze().complete);

    let mut buffer = VtBuffer::new(3, 8, 0);
    assert!(buffer.push(0, b"ab"));
    assert!(buffer.freeze().complete);
    assert!(buffer.gap(2, 9));
    assert!(!buffer.freeze().complete);
}
