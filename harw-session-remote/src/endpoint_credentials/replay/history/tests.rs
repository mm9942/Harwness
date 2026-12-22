use super::*;

use std::{cell::Cell, fs, os::unix::fs::PermissionsExt as _};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn fixture(version: u8) -> EndpointApproval {
    let n = u64::from(version);
    let digest = |label: u8| ContentDigest::of(&[label, version]);
    let endpoint = |label: u8| Endpoint {
        subject: ContentDigest::of(&[label]),
        transport: [label; 32],
        credential: digest(label),
        enrollment: n,
        signing: n,
        signing_key: digest(label + 1),
        recipient: n,
        recipient_key: digest(label + 2),
    };
    EndpointApproval(Pair {
        namespace: ContentDigest::of(b"tenant"),
        storage: digest(42),
        issuer: digest(1),
        issuer_version: n,
        sender: endpoint(10),
        recipient: endpoint(20),
        context: digest(2),
        owner_epoch: n,
        policy: n,
        work: ContentDigest::of(b"work"),
        attempt: 1,
        grant: n,
        not_before_ms: 1,
        not_after_ms: u64::MAX,
    })
}

fn config(root: &Path) -> Result<PathBuf, std::io::Error> {
    let authority = root.join("enrollment");
    fs::create_dir(&authority)?;
    fs::set_permissions(&authority, fs::Permissions::from_mode(0o700))?;
    Ok(authority.join("config.toml"))
}

fn approve(path: &Path, pair: Option<&EndpointApproval>) -> Result<usize, Error> {
    let role = ChildInfoJournal::Sender;
    let review = role.approve_endpoints(path, pair, None, || true)?;
    let result = role.approve_endpoints(path, pair, Some(review.approval), || true)?;
    Ok(result.revision)
}

#[test]
fn explicit_rotation_and_withdrawal_fence_existing_pins_and_old_credential_files() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = config(root.path())?;
    let first = fixture(1);
    let second = fixture(2);
    let role = ChildInfoJournal::Sender;
    let preview = role.approve_endpoints(&path, Some(&first), None, || true)?;
    assert_eq!(preview.revision, 1);
    assert!(role.pin_endpoints(&path, &first).is_err());
    assert!(
        role.approve_endpoints(&path, Some(&second), Some(preview.approval), || true)
            .is_err()
    );
    assert_eq!(approve(&path, Some(&first))?, 1);
    let pin = role.pin_endpoints(&path, &first)?;
    assert!(pin.current());
    assert!(
        ChildInfoJournal::Recipient
            .pin_endpoints(&path, &first)
            .is_err()
    );
    assert_eq!(approve(&path, Some(&first))?, 1);
    assert!(pin.current());
    let mut substitution = fixture(2);
    substitution.0.issuer_version = 1;
    assert!(approve(&path, Some(&substitution)).is_err());
    substitution = fixture(2);
    substitution.0.sender.signing_key = first.0.sender.signing_key;
    assert!(approve(&path, Some(&substitution)).is_err());
    substitution = fixture(1);
    substitution.0.storage = second.0.storage;
    assert!(approve(&path, Some(&substitution)).is_err());
    assert_eq!(approve(&path, Some(&second))?, 2);
    assert!(!pin.current());
    assert!(approve(&path, Some(&first)).is_err());
    assert!(role.pin_endpoints(&path, &first).is_err());
    let next = role.pin_endpoints(&path, &second)?;
    let equivalent = root.path().join("enrollment//./config.toml");
    assert!(role.pin_endpoints(&equivalent, &second)?.current());
    assert_eq!(approve(&equivalent, None)?, 3);
    assert!(!next.current());
    assert!(role.pin_endpoints(&path, &second).is_err());
    assert!(approve(&path, Some(&second)).is_err());
    assert!(approve(&equivalent, Some(&first)).is_err());
    let mut reused = fixture(3);
    reused.0.recipient = second.0.recipient.clone();
    assert!(approve(&path, Some(&reused)).is_err());
    assert_eq!(approve(&path, Some(&fixture(3)))?, 4);
    Ok(())
}

#[test]
fn losing_the_head_after_the_archive_write_never_publishes_or_reactivates_a_pair() -> TestResult {
    let root = tempfile::tempdir()?;
    let path = config(root.path())?;
    let role = ChildInfoJournal::Sender;
    let first = fixture(1);
    let next = fixture(2);
    approve(&path, Some(&first))?;
    let current = role.pin_endpoints(&path, &first)?;
    let preview = role.approve_endpoints(&path, Some(&next), None, || true)?;
    let calls = Cell::new(0);
    let response = role.approve_endpoints(&path, Some(&next), Some(preview.approval), || {
        calls.set(calls.get() + 1);
        calls.get() <= 3
    });
    assert_eq!(response.err(), Some(Error::Uncertain));
    assert!(!current.current());
    assert!(role.pin_endpoints(&path, &first).is_err());
    assert!(role.pin_endpoints(&path, &next).is_err());
    assert!(approve(&path, Some(&first)).is_err());
    assert_eq!(approve(&path, Some(&next))?, 2);
    assert!(role.pin_endpoints(&path, &next)?.current());
    let independent = fs::read_dir(root.path())?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .find(|path| path.join(HEAD).is_file())
        .ok_or(Error::Storage)?;
    fs::remove_file(independent.join(HEAD))?;
    assert!(role.pin_endpoints(&path, &next).is_err());
    assert!(approve(&path, Some(&first)).is_err());
    Ok(())
}
