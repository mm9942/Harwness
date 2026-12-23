use std::{
    fs::{self, Permissions},
    os::unix::fs::{PermissionsExt as _, symlink},
};

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn receiver_is_independent_from_the_profile_and_readback_does_not_create_it() -> TestResult {
    let temp = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    assert!(receiver(temp.path(), false)?.is_none());
    assert_eq!(fs::read_dir(temp.path())?.count(), 0);
    let original = receiver(temp.path(), true)?.ok_or("receiver")?;
    assert_eq!(receiver(temp.path(), true)?, Some(original));
    let other = temp.path().join("another");
    let target = receiver(&other, true)?.ok_or("second receiver")?;
    assert_ne!(original, target);
    assert_eq!(receiver(&other, false)?, Some(target));
    assert_eq!(fs::metadata(other.join(RECEIVER))?.mode() & 0o777, 0o600);
    Ok(())
}

#[test]
fn bad_mode_changed_length_and_linked_custody_cannot_be_repaired_implicitly() -> TestResult {
    let temp = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let home = temp.path();
    let _ = receiver(home, true)?;
    let path = home.join(RECEIVER);
    fs::set_permissions(&path, Permissions::from_mode(0o644))?;
    assert!(receiver(home, true).is_err());
    fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    let other = home.join("linked");
    fs::hard_link(&path, &other)?;
    assert!(receiver(home, false).is_err());
    fs::remove_file(&other)?;
    fs::write(&path, b"incomplete")?;
    assert!(receiver(home, true).is_err());
    assert_eq!(fs::read(&path)?, b"incomplete");
    fs::rename(&path, &other)?;
    symlink(&other, &path)?;
    assert!(receiver(home, true).is_err());
    Ok(())
}

#[test]
fn transcript_must_match_the_live_name_and_be_private() -> TestResult {
    let temp = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let root = open_private(temp.path())?;
    let name = Path::new("one.jsonl");
    let path = temp.path().join(name);
    let write = |bytes| -> io::Result<()> {
        open_beneath(root.as_fd(), name, OpenMode::write_create_new(0o600))?.write_all(bytes)
    };
    write(b"first")?;
    let original = transcript_digest(&root, name, File::open(&path)?)?;
    let previous = File::open(&path)?;
    fs::rename(&path, temp.path().join("old"))?;
    write(b"other")?;
    assert!(transcript_digest(&root, name, previous).is_err());
    assert_ne!(
        transcript_digest(&root, name, File::open(&path)?)?,
        original
    );
    fs::hard_link(&path, temp.path().join("duplicate"))?;
    assert!(transcript_digest(&root, name, File::open(&path)?).is_err());
    Ok(())
}

#[test]
fn transfer_excludes_even_a_same_process_writer_and_rechecks_file_identity() -> TestResult {
    use harw_session_store::{HolderKind, SessionLease, lease_path};
    use harw_types::SessionId;
    let temp = tempfile::Builder::new()
        .permissions(Permissions::from_mode(0o700))
        .tempdir()?;
    let root = temp.path();
    let session = SessionId::new();
    let lock = lease_path(root, &session)?;
    let writer = SessionLease::acquire(root, &session, HolderKind::Gateway)?;
    let holder = fs::read(&lock)?;
    assert!(matches!(
        TransferLease::acquire(root, &session),
        Err(HostError::Busy(_))
    ));
    drop(writer);
    let fence = TransferLease::acquire(root, &session)?;
    assert_eq!(fs::read(&lock)?, holder);
    assert!(TransferLease::acquire(root, &session).is_err());
    assert!(SessionLease::acquire(root, &session, HolderKind::Gateway).is_err());
    fence.validate()?;
    let transcript = TranscriptStore::new(root).transcript_path(&session)?;
    let dir = open_private(root)?;
    let output = open_beneath(
        dir.as_fd(),
        Path::new(transcript.file_name().ok_or("missing session path")?),
        OpenMode::write_create_new(0o600),
    )?;
    (&output).write_all(b"first")?;
    assert!(fence.validate().is_err());
    drop(fence);
    let fence = TransferLease::acquire(root, &session)?;
    (&output).write_all(b"second")?;
    assert!(fence.validate().is_err());
    drop(fence);
    let fence = TransferLease::acquire(root, &session)?;
    fs::rename(&lock, root.join("old-lock"))?;
    assert!(fence.validate().is_err());
    drop(fence);
    fs::hard_link(&transcript, &lock)?;
    assert!(TransferLease::acquire(root, &session).is_err());
    assert_eq!(fs::read(&transcript)?, b"firstsecond");
    Ok(())
}

#[test]
fn new_work_has_its_own_commands_beside_the_whole_instance_switch() -> TestResult {
    use clap::Parser as _;
    for (name, expected) in [
        ("pause-work", Some(true)),
        ("resume-work", Some(false)),
        ("pause", None),
        ("resume", None),
    ] {
        let invocation = [
            "harw",
            "uia",
            "lifecycle",
            name,
            "--device",
            "original-device",
            "--instance",
            "assistant-1",
        ];
        assert!(crate::cli::Cli::try_parse_from(&invocation[..6]).is_err());
        let cli = crate::cli::Cli::try_parse_from(
            invocation.into_iter().chain(["--confirm", "reviewed"]),
        )?;
        let Some(crate::cli::Command::Uia {
            action: crate::cli::UiaAction::Lifecycle(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        assert_eq!(args.operation.work_paused(), expected);
        let (selected, confirm) = args.operation.selection().ok_or("missing selection")?;
        assert_eq!(selected.device, "original-device");
        assert_eq!(selected.instance, "assistant-1");
        assert_eq!(confirm, Some("reviewed"));
    }
    Ok(())
}

fn retire_args(extra: &[&str]) -> Result<RetireArgs, Box<dyn std::error::Error>> {
    use clap::Parser as _;
    let base = [
        "harw",
        "uia",
        "lifecycle",
        "retire",
        "--device",
        "original-device",
        "--instance",
        "assistant-1",
    ];
    let cli = crate::cli::Cli::try_parse_from([&base[..], extra].concat())?;
    let Some(crate::cli::Command::Uia {
        action: crate::cli::UiaAction::Lifecycle(args),
    }) = cli.command
    else {
        return Err("wrong command".into());
    };
    assert_eq!(args.operation.work_paused(), None);
    let (selected, _) = args.operation.selection().ok_or("missing selection")?;
    assert_eq!(selected.device, "original-device");
    assert_eq!(selected.instance, "assistant-1");
    match args.operation {
        Operation::Retire(args) => Ok(args),
        _ => Err("wrong operation".into()),
    }
}

#[test]
fn retire_takes_a_default_and_decisions_for_single_work_items() -> TestResult {
    let plain = retire_args(&["--confirm", "reviewed"])?;
    assert_eq!(plain.change.confirm.as_deref(), Some("reviewed"));
    assert_eq!(plain.choices()?, RetirementChoices::default());

    let choices = retire_args(&[
        "--open-work",
        "keep",
        "--settle-work",
        "one",
        "--settle-work",
        "two",
        "--keep-work",
        "three",
    ])?
    .choices()?;
    assert_eq!(choices.open_work, Some(OpenWork::Keep));
    assert_eq!(choices.decisions.len(), 3);
    assert_eq!(choices.decisions["one"], OpenWork::Settle);
    assert_eq!(choices.decisions["two"], OpenWork::Settle);
    assert_eq!(choices.decisions["three"], OpenWork::Keep);

    let both = retire_args(&["--settle-work", "one", "--keep-work", "one"])?;
    assert!(both.choices().is_err());
    assert!(retire_args(&["--open-work", "delete"]).is_err());
    Ok(())
}

#[test]
fn backup_and_restore_require_both_files_and_are_no_transition() -> TestResult {
    use clap::Parser as _;
    let parse = |command: &str, extra: &[&str]| {
        let base = [
            "harw",
            "uia",
            "lifecycle",
            command,
            "--device",
            "original-device",
            "--instance",
            "assistant-1",
        ];
        crate::cli::Cli::try_parse_from([&base[..], extra].concat())
    };
    let files = [
        "--file",
        "/media/backup/one",
        "--key-file",
        "/media/keys/key",
    ];
    for command in ["backup", "restore"] {
        assert!(parse(command, &files[..2]).is_err());
        assert!(parse(command, &files[2..]).is_err());
        let cli = parse(command, &[&files[..], &["--confirm", "reviewed"]].concat())?;
        let Some(crate::cli::Command::Uia {
            action: crate::cli::UiaAction::Lifecycle(args),
        }) = cli.command
        else {
            return Err("wrong command".into());
        };
        assert_eq!(args.operation.work_paused(), None);
        let (selected, confirm) = args.operation.selection().ok_or("missing selection")?;
        assert_eq!(selected.instance, "assistant-1");
        assert_eq!(confirm, Some("reviewed"));
        match args.operation {
            Operation::Backup(args) => assert_eq!(args.file, Path::new(files[1])),
            Operation::Restore(args) => {
                assert_eq!(args.key_file, Path::new(files[3]));
                assert!(!args.previous_coordinator_retired);
            }
            _ => return Err("wrong operation".into()),
        }
    }
    let flag = ["--previous-coordinator-retired"];
    assert!(parse("restore", &[&files[..], &flag].concat()).is_ok());
    assert!(parse("backup", &[&files[..], &flag].concat()).is_err());
    Ok(())
}

fn private_dir(path: &Path) -> io::Result<()> {
    fs::create_dir_all(path)?;
    fs::set_permissions(path, Permissions::from_mode(0o700))
}

/// A conversation that is bound to an isolated project.
fn project_session(
    root: &Path,
    id: &str,
    part: &PartId,
    text: Option<&[u8]>,
) -> Result<harw_types::SessionId, Box<dyn std::error::Error>> {
    let session = harw_types::SessionId::try_from_str(id)?;
    harw_session_store::bind_session(root, &session, part)?;
    if let Some(text) = text {
        let path = TranscriptStore::new(root).transcript_path(&session)?;
        fs::write(&path, text)?;
        fs::set_permissions(&path, Permissions::from_mode(0o600))?;
    }
    Ok(session)
}

fn part(byte: &str) -> Result<PartId, Box<dyn std::error::Error>> {
    Ok(PartId::parse(&byte.repeat(32))?)
}

#[test]
fn a_checkpoint_covers_the_conversations_of_projects() -> TestResult {
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    private_dir(root)?;
    let first = ContentDigest::of(b"first");
    assert_eq!(with_project_transcripts(root, first)?, first);
    // The route of a deleted conversation changes nothing.
    project_session(root, "gone", &part("a1")?, None)?;
    assert_eq!(with_project_transcripts(root, first)?, first);

    let talk = project_session(root, "talk", &part("a1")?, Some(b"one"))?;
    let one = with_project_transcripts(root, first)?;
    assert_ne!(one, first);
    assert_eq!(with_project_transcripts(root, first)?, one);
    let path = TranscriptStore::new(root).transcript_path(&talk)?;
    fs::write(&path, b"two")?;
    let two = with_project_transcripts(root, first)?;
    assert_ne!(two, one);
    project_session(root, "other", &part("b2")?, Some(b"one"))?;
    assert_ne!(with_project_transcripts(root, first)?, two);

    fs::remove_file(root.join(".isolated/routes/talk.route.json"))?;
    assert!(with_project_transcripts(root, first).is_err());
    Ok(())
}

#[test]
fn a_transfer_takes_the_conversations_of_projects_in_their_own_folder() -> TestResult {
    use harw_session_store::{HolderKind, SessionLease, lease_path};
    let temp = tempfile::tempdir()?;
    let root = temp.path();
    private_dir(root)?;
    assert!(TransferLease::acquire_projects(root)?.is_empty());
    let own = part("a1")?;
    let talk = project_session(root, "talk", &own, Some(b"one"))?;
    let gone = project_session(root, "gone", &own, None)?;
    let running = project_session(root, "running", &own, None)?;
    let writer = SessionLease::acquire(root, &running, HolderKind::Gateway)?;
    assert!(matches!(
        TransferLease::acquire_projects(root),
        Err(HostError::Busy(_))
    ));
    // Its lease file stays behind without a transcript.
    drop(writer);

    let leases = TransferLease::acquire_projects(root)?;
    assert_eq!(leases.len(), 2);
    for lease in &leases {
        lease.validate()?;
    }
    let folder = root.join(".isolated").join(own.as_str());
    assert!(folder.join("talk.lease").exists());
    assert!(!root.join("talk.lease").exists());
    assert!(!lease_path(root, &gone)?.exists());
    assert!(SessionLease::acquire(root, &talk, HolderKind::Gateway).is_err());
    fs::write(folder.join("talk.jsonl"), b"longer")?;
    assert!(leases.iter().any(|lease| lease.validate().is_err()));
    drop(leases);

    // A lease without a route could belong to any project.
    fs::write(folder.join("stray.lease"), b"")?;
    assert!(TransferLease::acquire_projects(root).is_err());
    fs::remove_file(folder.join("stray.lease"))?;
    TransferLease::acquire_projects(root)?;

    let lost = part("b2")?;
    project_session(root, "lost", &lost, None)?;
    fs::remove_dir(root.join(".isolated").join(lost.as_str()))?;
    assert!(TransferLease::acquire_projects(root).is_err());
    Ok(())
}

#[test]
fn a_transfer_never_takes_a_canonical_conversation_of_a_project() -> TestResult {
    let temp = tempfile::tempdir()?;
    let record = retirement::tests::paused_record("assistant")?;
    let root = temp.path().join(TRANSCRIPTS);
    private_dir(&root)?;
    project_session(&root, "talk", &part("a1")?, Some(b"one"))?;
    // The canonical conversation and the one of the project.
    let leases = TransferLease::acquire_present(temp.path(), &record)?;
    assert_eq!(leases.len(), 2);
    drop(leases);
    let canonical = record.canonical_session.as_str();
    fs::remove_file(root.join(canonical).with_extension("lease"))?;
    project_session(&root, canonical, &part("a1")?, None)?;
    assert!(matches!(
        TransferLease::acquire_present(temp.path(), &record),
        Err(HostError::Revoked)
    ));
    assert!(!root.join(canonical).with_extension("lease").exists());
    Ok(())
}

#[test]
fn kept_projects_are_counted_once_and_an_unknown_name_is_an_error() -> TestResult {
    let temp = tempfile::tempdir()?;
    let instance = temp.path();
    assert!(retirement::kept_projects(&instance.join("missing"))?.is_none());
    private_dir(&instance.join(TRANSCRIPTS))?;
    assert!(retirement::kept_projects(instance)?.is_none());
    let own = part("a1")?;
    private_dir(&instance.join(PROJECT_PARTS).join(own.as_str()))?;
    project_session(&instance.join(TRANSCRIPTS), "talk", &own, Some(b"one"))?;
    project_session(&instance.join(TRANSCRIPTS), "other", &part("b2")?, None)?;
    let kept = retirement::kept_projects(instance)?.ok_or("no project")?;
    assert_eq!((kept.kind, kept.id.as_str()), ("project_memories", "2"));

    let wrong = instance.join(PROJECT_PARTS).join("canary");
    private_dir(&wrong)?;
    let Err(error) = retirement::kept_projects(instance) else {
        return Err("an unknown name was counted".into());
    };
    assert!(!error.to_string().contains("canary"));
    fs::remove_dir(&wrong)?;
    symlink(instance, &wrong)?;
    assert!(retirement::kept_projects(instance).is_err());
    Ok(())
}
