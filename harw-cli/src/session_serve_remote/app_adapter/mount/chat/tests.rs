use super::*;
use harw_types::TurnId;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn cursor(durable: u64) -> Cursor {
    Cursor { generation: 3, durable, live: 0 }
}

fn target(id: u8) -> Target {
    Target {
        job: WorkId::new(), session: SessionId::from_str("fixture"), generation: 3,
        installation: [6; 32], installation_key: [7; 32],
        revision: ContentDigest::of(b"revision"), approval: [id; 32],
        expires: Timestamp::MAX,
    }
}

#[test]
fn send_review_commits_to_exact_utf8_and_head() -> TestResult {
    let exact = text_commitment("Grün")?;
    assert_eq!(exact, *blake3::hash("Grün".as_bytes()).as_bytes());
    assert_ne!(exact, text_commitment("Grün ")?);
    assert_ne!(exact, text_commitment("Gru\u{308}n")?);
    assert!(text_commitment(" \t").is_err());
    assert!(text_commitment(&"ü".repeat(8193)).is_err());
    let digest = |head, key| send_binding([1; 32], 3, head, key, exact);
    let approved = digest(cursor(7), "msg")?;
    assert_ne!(approved, digest(cursor(8), "msg")?);
    assert_ne!(approved, digest(cursor(7), "other")?);
    assert!(digest(Cursor { live: 1, ..cursor(7) }, "msg").is_err());
    assert!(digest(Cursor { generation: 2, ..cursor(7) }, "msg").is_err());
    assert!(digest(cursor(7), "").is_err());
    Ok(())
}

#[test]
fn a_response_needs_a_distinct_review_and_the_exact_durable_window() -> TestResult {
    let send = target(1);
    let mut read = target(2);
    let a = TurnId::new();
    let b = TurnId::new();
    let proof = Mapping {
        session: &send.session, send_binding: [3; 32], message_key: "msg",
        turn: &a, after: cursor(7), before: cursor(10),
    };
    let digest = |read: &Target, evidence: Mapping<'_>| {
        response_binding([4; 32], &send, [3; 32], "msg", cursor(7), read, evidence)
    };
    let accepted = digest(&read, proof)?;
    assert_ne!(accepted, digest(&read, Mapping { turn: &b, ..proof })?);
    assert_ne!(accepted, digest(&read, Mapping { before: cursor(11), ..proof })?);
    assert!(digest(&read, Mapping { before: cursor(7), ..proof }).is_err());
    assert!(digest(&read, Mapping { after: cursor(6), ..proof }).is_err());
    assert!(digest(&read, Mapping { send_binding: [5; 32], ..proof }).is_err());
    assert!(digest(&read, Mapping { message_key: "other", ..proof }).is_err());
    assert!(digest(&send, proof).is_err());
    read.installation[0] ^= 1;
    assert!(digest(&read, proof).is_err());
    read.installation = send.installation;
    read.session = SessionId::from_str("other");
    assert!(digest(&read, proof).is_err());
    Ok(())
}

#[test]
fn a_lost_issue_acknowledgement_cannot_rearm_a_message() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let store = FsJobRecordStore::create_ambient(tmp.path())?;
    let name = marker(&SessionId::from_str("first"), "opaque message")?;
    assert_ne!(name, marker(&SessionId::from_str("second"), "opaque message")?);
    assert!(!name.contains("opaque"));
    let held = store.records().lock(&name)?;
    assert!(remember_first(&store, &name, [8; 32]).is_err());
    drop(held);
    remember_first(&store, &name, [8; 32])?;
    drop(store);
    let store = FsJobRecordStore::create_ambient(tmp.path())?;
    assert!(remember_first(&store, &name, [8; 32]).is_err());
    assert!(remember_first(&store, &name, [9; 32]).is_err());
    assert!(require_marker(&store, &name, [9; 32]).is_err());
    require_marker(&store, &name, [8; 32])?;
    Ok(())
}
