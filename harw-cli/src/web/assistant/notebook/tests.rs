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

/// One page of runs: a new result, a withdrawn one and a gap.
fn runs(
    writable: bool,
    until: Instant,
) -> std::result::Result<(runs::State, Value), &'static str> {
    use harwness_sdk::AssistantAutomationAction as Check;
    let action = Check::Runs {
        schedule: "watch".into(),
        after: None,
    };
    runs::State::open(action, visit(writable, until, "timeout")?).map_err(|_| "open")
}

fn visit(
    writable: bool,
    until: Instant,
    gap: &str,
) -> std::result::Result<runs::Visit, &'static str> {
    let measured = |work: &str, evidence: &str| {
        json!({"work":work, "due_at":"2026-03-01T10:00:00Z", "completed_at":"2026-03-01T10:00:05Z",
            "outcome":{"kind":"measured", "url":"https://example.org/news",
                "observed_at":"2026-03-01T10:00:04Z", "change":"baseline",
                "digest":harw_types::ContentDigest::of(b"page"), "evidence":evidence}})
    };
    let result = json!({"kind":"runs", "schedule":"watch", "next":"work:1", "rows":[
        measured("work:3", "available"),
        measured("work:2", "withdrawn"),
        {"work":"work:1", "due_at":"2026-03-01T08:00:00Z", "completed_at":"2026-03-01T08:00:05Z",
            "outcome":{"kind":"unavailable", "gap":gap}},
    ]});
    Ok(runs::Visit {
        share: Share {
            revision: NonZeroU64::MIN,
            writable,
            until,
        },
        result: serde_json::from_value(result).map_err(|_| "wire")?,
        valid_ms: 90_000,
    })
}

#[test]
fn only_an_available_result_gets_a_handle_and_a_gap_names_no_change()
-> std::result::Result<(), &'static str> {
    use harwness_sdk::AssistantAutomationAction as Check;
    let until = Instant::now() + LEASE;
    let (state, data) = runs(true, until)?;
    let handle = data["rows"][0]["save"].as_str().ok_or("handle")?;
    assert!(data["rows"][1]["save"].is_null() && data["rows"][2]["save"].is_null());
    assert_eq!(
        data["rows"][2]["outcome"],
        json!({"kind":"unavailable", "gap":"timeout"})
    );
    let save = |run: &str| Op::SaveRun { run: run.into() };
    assert!(matches!(
        state.step(&save(handle)),
        Ok((Check::SaveResult { schedule, run }, runs::Step::Save))
            if schedule == "watch" && run.as_str() == "work:3"
    ));
    // The name of a run is no handle.
    assert!(state.step(&save("work:3")).is_err());
    let (_, read_only) = runs(false, until)?;
    assert!(read_only["rows"][0]["save"].is_null());
    let (expired, data) = runs(true, Instant::now())?;
    let handle = data["rows"][0]["save"].as_str().ok_or("handle")?;
    assert!(expired.step(&save(handle)).is_err());
    Ok(())
}

#[test]
fn runs_continue_with_their_own_handle_and_a_changed_page_retires()
-> std::result::Result<(), &'static str> {
    use harwness_sdk::AssistantAutomationAction as Check;
    let until = Instant::now() + LEASE;
    let (state, data) = runs(true, until)?;
    let more = |cursor: &str| Op::More {
        cursor: cursor.into(),
    };
    assert!(state.step(&more("work:1")).is_err());
    assert!(matches!(
        state.step(&more(data["more"].as_str().ok_or("cursor")?)),
        Ok((Check::Runs { after: Some(after), .. }, runs::Step::Page))
            if after.as_str() == "work:1"
    ));
    assert!(state.step(&Op::Get { note: "trip".into() }).is_err());
    assert!(matches!(
        state.step(&Op::Renew {}),
        Ok((Check::Runs { after: None, .. }, runs::Step::Renew))
    ));
    let (state, data) = state
        .renew(visit(true, until, "timeout")?)
        .map_err(|_| "renew")?;
    assert_eq!(data["status"], "renewed");
    let (state, data) = state
        .ok_or("kept")?
        .renew(visit(true, until, "gone")?)
        .map_err(|_| "renew")?;
    assert!(state.is_none() && data == json!({"status":"changed"}));
    Ok(())
}
