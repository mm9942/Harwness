use super::*;

#[test]
fn parser_projects_vt_styles_alternate_screen_and_resize() {
    let mut buffer = VtBuffer::new(4, 12, 0);
    let input = b"main\x1b[31mred\x1b[0m\x1b[?1049hALT";
    assert!(buffer.push(0, input));
    let alternate = buffer.project();
    assert!(alternate.lines[0].starts_with("ALT"));
    assert!(buffer.push(input.len() as u64, b"\x1b[?1049l"));
    buffer.resize(5, 14);
    let main = buffer.project();
    assert_eq!(main.lines.len(), 5);
    assert!(main.lines[0].starts_with("mainred"));
    assert!(
        main.styles[0]
            .iter()
            .any(|span| span.foreground == Some(0xcd0000))
    );
}

#[test]
fn control_strings_never_become_platform_actions_or_visible_payload() {
    let mut buffer = VtBuffer::new(4, 40, 0);
    let input = b"A\x1b]52;c;clip-payload\x07\x1b]0;title-data\x07\x1b]8;;https://outside.test\x1b\\B\x1b]8;;\x1b\\\x1bPqDCS-payload\x1b\\C";
    assert!(buffer.push(0, input));
    let shown = buffer.project().lines.join("\n");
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
    assert!(frame.lines[0].starts_with("new"));
    assert!(!frame.lines.join("\n").contains("previous"));
}
