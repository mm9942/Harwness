use super::*;

fn approval(deadline: Instant) -> std::result::Result<Review, &'static str> {
    let action = Action::Save {
        id: "approved".into(),
        expected: 9,
        text: "one".into(),
    };
    Ok(Review {
        handle: "reviewed".into(),
        until: deadline,
        change: Change {
            id: "approved".into(),
            expected: 9,
            delete: false,
            proof: stamp(&action).map_err(|_| "digest")?,
        },
    })
}

#[test]
fn same_review_cannot_authorize_a_different_body_or_deletion()
-> std::result::Result<(), &'static str> {
    let deadline = Instant::now() + LEASE;
    assert!(
        approval(deadline)?
            .confirm("other", Some("one".into()))
            .is_err()
    );
    assert!(
        approval(deadline)?
            .confirm("reviewed", Some("two".into()))
            .is_err()
    );
    assert!(approval(deadline)?.confirm("reviewed", None).is_err());
    assert!(
        approval(Instant::now())?
            .confirm("reviewed", Some("one".into()))
            .is_err()
    );
    assert!(
        matches!(approval(deadline)?.confirm("reviewed",Some("one".into())),
        Ok(Action::Save {id,expected:9,text}) if id=="approved"&&text=="one")
    );
    Ok(())
}

#[test]
fn a_new_note_revision_expires_the_open_page_and_protected_entries_do_not_edit()
-> std::result::Result<(), &'static str> {
    let mut book = Notebook::default();
    let action = Action::Get { id: "entry".into() };
    let note = AssistantNoteRow {
        id: "entry".into(),
        revision: 9,
        title: None,
        excerpt: "one".into(),
        author: harwness_sdk::AssistantNoteAuthor::Owner,
        updated_at: jiff::Timestamp::UNIX_EPOCH,
        archived: false,
        pinned: false,
        protected: true,
    };
    let entry = Entry {
        handle: "listed".into(),
        id: "entry".into(),
        revision: 9,
        protected: true,
    };
    let now = Instant::now();
    let response = Outcome::Note {
        note: note.clone(),
        text: "one".into(),
    };
    let opened = book
        .project(
            action.clone(),
            Step::Open(entry),
            response.clone(),
            now + LEASE,
        )
        .map_err(|_| "open")?;
    let handle = opened["note"]["handle"].as_str().ok_or("note handle")?;
    assert!(book.edit(handle, Some("two".into())).is_err());
    assert!(book.edit(handle, None).is_err());
    assert_eq!(
        book.project(action.clone(), Step::Renew, response, now + LEASE)
            .map_err(|_| "renew")?["status"],
        "renewed"
    );
    let changed = Outcome::Note {
        note: AssistantNoteRow {
            revision: 10,
            ..note
        },
        text: "one".into(),
    };
    assert_eq!(
        book.project(action, Step::Renew, changed, now + LEASE)
            .map_err(|_| "renew")?["status"],
        "changed"
    );
    assert!(book.observation.is_none());
    Ok(())
}
