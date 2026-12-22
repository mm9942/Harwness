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
