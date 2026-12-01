use super::OutputCapture;

#[test]
fn split_utf8_and_osc_are_rendered_as_inert_text() {
    let mut output = OutputCapture::default();
    assert!(output.push(0, b"a\xe2\x82"));
    assert_eq!(output.text(), "a");
    assert!(output.push(3, b"\xac\x1b]52;c;private"));
    assert!(output.push(18, b"\x1b"));
    assert!(output.push(19, b"\\b\x1b[31m\x00\xe2\x80\xaetest\n"));
    assert_eq!(output.text(), "a€btest\n");
}

#[test]
fn offsets_are_checked_per_channel_and_bad_blocks_do_not_move_the_cursor() {
    let mut stdout = OutputCapture::default();
    let mut stderr = OutputCapture::default();
    assert!(stdout.push(0, b"out"));
    assert!(stderr.push(0, b"err"));
    assert!(!stdout.push(0, b"replay"));
    assert!(!stderr.push(4, b"gap"));
    assert!(stderr.push(3, b"or"));
    assert_eq!(stdout.text(), "out");
    assert_eq!(stderr.text(), "error");
}

#[test]
fn both_wire_and_rendered_output_are_bounded() {
    let mut output = OutputCapture::default();
    let invalid = vec![0xff; 65536];
    assert!(output.push(0, &invalid));
    assert!(!output.push(65536, b"extra"));
    assert!(output.truncated());
    assert_eq!(output.text().len(), 65535);
    assert!(output.text().chars().all(|ch| ch == '\u{fffd}'));
}

#[test]
fn final_incomplete_utf8_is_replaced_and_c1_strings_cannot_inject_text() {
    let mut output = OutputCapture::default();
    assert!(output.push(0, "x\u{90}ignored\u{9c}y".as_bytes()));
    assert!(output.push(13, b"\xf0\x9f"));
    output.finish();
    assert_eq!(output.text(), "xy�");
}

#[test]
fn raw_eight_bit_control_strings_are_discarded() {
    let mut output = OutputCapture::default();
    assert!(output.push(0, b"a\x9d52;c;private"));
    assert!(output.push(14, b"\x9cb"));
    assert_eq!(output.text(), "ab");
}

#[test]
fn split_supplementary_tags_are_absent_from_display_and_review_text() {
    let mut output = OutputCapture::default();
    assert!(output.push(0, b"a\xf3\xa0"));
    assert!(output.push(3, b"\x81\xa1b"));
    output.finish();
    assert_eq!(output.text(), "ab");
}
