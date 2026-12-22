//! Real receipt and local owner policy. No scheduler tick or network request.
use super::*;

#[test]
fn confirmed_chat_handoff_is_local_reviewed_and_bound_to_one_exact_pair() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, other, expiry, epoch) = enroll(root.path())?;
    confirm(&owner, &other, &["enable"])?;
    invoke(
        &owner,
        &origin,
        &["create", "--id", "release"],
        b"Release check",
    )?;
    let message = "Bitte recherchiere die aktuelle Version. Mein privater Vermerk bleibt hier.";
    let write = |complete| {
        write_fixture_message(
            &origin.instance_dir(),
            &owner.record,
            instance(&owner.record, epoch),
            origin.member(),
            message,
            complete,
        )
    };
    let first = write(true)?;
    let second = write(true)?;
    let file = root.path().join("turn.json");
    fs::write(&file, first.encode_document()?)?;
    let due = Timestamp::now().to_string();
    let deadline = expiry.to_string();
    let args = [
        "research",
        "--source",
        file.to_str().ok_or("source path")?,
        "--id",
        "check",
        "--note",
        "release",
        "--revision",
        "1",
        "--due-at",
        &due,
        "--expires-at",
        &deadline,
        "--url",
        "https://docs.rs/example/",
        "--term",
        "version",
    ];
    let call = |argv: &[&str]| invoke(&owner, &origin, argv, message.as_bytes());
    assert!(invoke(&owner, &other, &args, message.as_bytes()).is_err());
    assert!(invoke(&owner, &origin, &args, b"wrong bytes").is_err());
    assert!(call(&[args.as_slice(), &["--max-runs", "2"]].concat()).is_err());
    let preview = call(&args)?;
    assert_eq!(preview["state"], "preview");
    assert_eq!(preview["plan"]["action"]["max_runs"], 1);
    assert_eq!(preview["budget"]["includes_conversation"], false);
    assert_eq!(preview["result_destination"], "notebook_history");
    assert_eq!(preview["model_calls"], 0);
    let wire = serde_json::to_string(&preview)?;
    for private in [
        message,
        first.user_message.as_str(),
        first.assistant_message.as_str(),
    ] {
        assert!(!wire.contains(private));
    }
    let token = preview["confirmation"].as_str().ok_or("review")?;
    let commit = [args.as_slice(), &["--confirm", token]].concat();
    fs::write(&file, second.encode_document()?)?;
    assert!(call(&commit).is_err());
    fs::write(&file, first.encode_document()?)?;
    let mut changed = args;
    *changed.last_mut().ok_or("term")? = "new-term";
    assert!(call(&[changed.as_slice(), &["--confirm", token]].concat()).is_err());
    assert_eq!(call(&["scheduled"])?["schedules"], json!([]));
    assert_eq!(call(&commit)?["state"], "scheduled");
    assert_eq!(call(&commit)?["replay"], true);
    let saved = call(&["history", "--id", "check"])?;
    assert_eq!(saved["plan"]["action"], preview["plan"]["action"]);
    assert_eq!(saved["runs"], json!([]));
    let mut fresh = args;
    let schedule = fresh.iter_mut().find(|arg| **arg == "check").ok_or("id")?;
    *schedule = "another-check";
    assert_eq!(call(&fresh)?["state"], "preview");
    fs::write(&file, write(false)?.encode_document()?)?;
    assert!(call(&fresh).is_err());
    fs::write(&file, first.encode_document()?)?;
    RecordStore::new(&owner.remote.join("host")).next_epoch()?;
    assert!(call(&fresh).is_err());
    Ok(())
}
