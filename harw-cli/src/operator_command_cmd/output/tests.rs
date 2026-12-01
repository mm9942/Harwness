use super::OutputText;

#[test]
fn split_codepoints_keep_independent_stdout_and_stderr_text() {
    let mut stdout = OutputText::default();
    let mut stderr = OutputText::default();
    assert_eq!(stdout.push(b"out \xe2\x82"), "out ");
    assert_eq!(stderr.push(b"err \xf0"), "err ");
    assert_eq!(stdout.push(b"\xac\x1b]52;x\x07"), "€\\u{1b}]52;x\\u{7}");
    assert_eq!(stderr.push(b"\x9f\x8c\x8d"), "🌍");
    assert_eq!(stdout.finish(), "");
    assert_eq!(stderr.finish(), "");
}

#[test]
fn malformed_text_is_sanitized_and_incomplete_final_suffix_is_flushed_once() {
    let mut text = OutputText::default();
    assert_eq!(text.push(b"\xff\r\xe2"), "�\\u{d}");
    assert_eq!(text.push(b"\x80"), "");
    assert_eq!(text.finish(), "�");
    assert_eq!(text.finish(), "");
}
