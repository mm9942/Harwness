use super::*;
use clap::Parser;

#[derive(Parser)]
struct Parse {
    #[command(flatten)]
    args: NotebookArgs,
}

#[test]
fn commands_do_not_accept_ambient_identity_or_free_form_timers() {
    assert!(Parse::try_parse_from(["notebook", "--device", "owner", "list"]).is_err());
    let prefix = ["notebook", "--device", "owner", "--instance", "named"];
    let command = |tail: &[&str]| Parse::try_parse_from([prefix.as_slice(), tail].concat());
    assert!(command(&["remind", "--id", "reminder", "--note", "note"]).is_err());
    assert!(command(&["run-due", "--force"]).is_err());
    assert!(command(&["create", "--id", "note", "--text", "private"]).is_err());
    assert!(command(&["run-due", "--id", "reminder"]).is_ok());
    assert!(instant("tomorrow").is_err());
    assert!(instant("2026-10-25T02:30:00").is_err());
    assert!(instant("2026-10-25T02:30:00+02:00").is_ok());
}

#[test]
fn stdin_is_bounded_and_structured_data_cannot_inject_an_action() -> Result<(), HostError> {
    let source = read_content(b"check again tomorrow\r\n".as_slice(), false)?;
    assert_eq!(source.text, "check again tomorrow\n");
    assert!(read_content(vec![b'x'; MAX_NOTE_BYTES + 1].as_slice(), false).is_err());
    assert!(read_content(b"secret = sk-abcdefghijklmnopqrstuvwxyz".as_slice(), false).is_err());
    assert!(
        read_content(
            br#"{"text":"check","tags":[],"checklist":[],"schedule":"daily"}"#.as_slice(),
            true,
        )
        .is_err()
    );
    let list = read_content(
        br#"{"text":"check","tags":["travel"],"checklist":[{"text":"ticket","done":false}]}"#
            .as_slice(),
        true,
    )?;
    assert_eq!(list.checklist.len(), 1);
    Ok(())
}
