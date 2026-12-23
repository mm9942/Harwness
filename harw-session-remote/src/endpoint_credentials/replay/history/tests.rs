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

fn approve_as(
    role: ChildInfoJournal,
    path: &Path,
    pair: Option<&EndpointApproval>,
) -> Result<usize, Error> {
    let review = role.approve_endpoints(path, pair, None, || true)?;
    let result = role.approve_endpoints(path, pair, Some(review.approval), || true)?;
    Ok(result.revision)
}

fn approve(path: &Path, pair: Option<&EndpointApproval>) -> Result<usize, Error> {
    approve_as(ChildInfoJournal::Sender, path, pair)
}

/// The same lease with only a new recipient key and what follows from it.
/// Labels start above the versions of `fixture`.
fn replacement(prior: &EndpointApproval, label: u8) -> EndpointApproval {
    let digest = |part: u8| ContentDigest::of(&[part, label]);
    let mut pair = prior.0.clone();
    pair.context = digest(2);
    pair.storage = digest(42);
    pair.recipient.credential = digest(20);
    pair.recipient.enrollment += 1;
    pair.recipient.recipient += 1;
    pair.recipient.recipient_key = digest(22);
    EndpointApproval(pair)
}

fn event(pair: &EndpointApproval, revoked: bool) -> Event {
    Event {
        revoked,
        pair: pair.0.clone(),
        replaced_at_ms: None,
    }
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

#[test]
fn one_lease_admits_only_a_new_recipient_key() {
    let mut prior = fixture(1);
    prior.0.grant = 5;
    prior.0.not_after_ms = u64::MAX - 1;
    let next = replacement(&prior, 100);
    assert!(next.0.advances(&event(&prior, false)));
    assert!(!next.0.advances(&event(&prior, true)));

    let mut shorter = replacement(&prior, 100);
    shorter.0.not_after_ms -= 1;
    assert!(shorter.0.advances(&event(&prior, false)));
    let mut older_lease = replacement(&prior, 100);
    older_lease.0.grant -= 1;
    assert!(!older_lease.0.advances(&event(&prior, false)));

    fn renew_sender(pair: &mut Pair) {
        pair.sender.enrollment += 1;
        pair.sender.credential = ContentDigest::of(b"renewed sender");
    }
    // The last column is what a new lease admits today. Every row is refused
    // under the same lease.
    let cases: [(&str, fn(&mut Pair), bool); 15] = [
        ("sender credential", renew_sender, true),
        (
            "sender signing key",
            |pair| {
                renew_sender(pair);
                pair.sender.signing += 1;
                pair.sender.signing_key = ContentDigest::of(b"new sender signing key");
            },
            true,
        ),
        (
            "sender transport",
            |pair| {
                renew_sender(pair);
                pair.sender.transport = [77; 32];
            },
            true,
        ),
        (
            "recipient signing key",
            |pair| {
                pair.recipient.signing += 1;
                pair.recipient.signing_key = ContentDigest::of(b"new recipient signing key");
            },
            true,
        ),
        (
            "recipient transport",
            |pair| pair.recipient.transport = [77; 32],
            true,
        ),
        ("policy", |pair| pair.policy += 1, true),
        ("owner epoch", |pair| pair.owner_epoch += 1, true),
        (
            "issuer",
            |pair| {
                pair.issuer_version += 1;
                pair.issuer = ContentDigest::of(b"new issuer");
            },
            true,
        ),
        (
            "no new recipient key",
            |pair| {
                let first = fixture(1).0.recipient;
                pair.recipient.recipient = first.recipient;
                pair.recipient.recipient_key = first.recipient_key;
            },
            true,
        ),
        ("storage", |pair| pair.storage = fixture(1).0.storage, true),
        ("longer validity", |pair| pair.not_after_ms += 1, true),
        ("context", |pair| pair.context = fixture(1).0.context, false),
        (
            "recipient version",
            |pair| pair.recipient.recipient = fixture(1).0.recipient.recipient,
            false,
        ),
        (
            "recipient key",
            |pair| pair.recipient.recipient_key = fixture(1).0.recipient.recipient_key,
            false,
        ),
        (
            "namespace",
            |pair| pair.namespace = ContentDigest::of(b"other tenant"),
            false,
        ),
    ];
    for (changed, change, new_lease) in cases {
        let mut candidate = replacement(&prior, 100);
        change(&mut candidate.0);
        assert!(
            !candidate.0.advances(&event(&prior, false)),
            "{changed} changed under the same lease"
        );
        candidate.0.grant += 1;
        assert_eq!(
            candidate.0.advances(&event(&prior, false)),
            new_lease,
            "{changed} changed with a new lease"
        );
    }
}

#[test]
fn a_revoke_or_a_former_key_ends_replacement_under_the_same_lease() -> TestResult {
    for role in [ChildInfoJournal::Sender, ChildInfoJournal::Recipient] {
        let root = tempfile::tempdir()?;
        let path = config(root.path())?;
        let first = fixture(1);
        let second = replacement(&first, 100);
        assert_eq!(approve_as(role, &path, Some(&first))?, 1);
        assert_eq!(approve_as(role, &path, Some(&second))?, 2);
        // A higher version does not make a former key new.
        let mut former = replacement(&second, 101);
        former.0.recipient.recipient_key = first.0.recipient.recipient_key;
        assert!(approve_as(role, &path, Some(&former)).is_err());
        assert_eq!(approve_as(role, &path, None)?, 3);
        let further = replacement(&second, 101);
        assert!(approve_as(role, &path, Some(&further)).is_err());

        let root = tempfile::tempdir()?;
        let path = config(root.path())?;
        assert_eq!(approve_as(role, &path, Some(&first))?, 1);
        assert_eq!(approve_as(role, &path, None)?, 2);
        assert!(approve_as(role, &path, Some(&second)).is_err());
    }
    Ok(())
}

#[test]
fn a_replacement_is_pinned_with_its_first_retained_time() -> TestResult {
    let role = ChildInfoJournal::Recipient;
    let root = tempfile::tempdir()?;
    let path = config(root.path())?;
    let first = fixture(1);
    let second = replacement(&first, 100);
    assert_eq!(approve_as(role, &path, Some(&first))?, 1);
    assert!(role.pin_replaced(&path, &first, &first).is_err());
    let before = clock()?;
    assert_eq!(approve_as(role, &path, Some(&second))?, 2);
    let after = clock()?;
    let (pin, cutover) = role.pin_replaced(&path, &second, &first)?;
    assert!(pin.current());
    assert!((before..=after).contains(&cutover.get()));
    assert_eq!(role.pin_replaced(&path, &second, &first)?.1, cutover);
    // Enrolling the unchanged pair again is no new replacement.
    assert_eq!(approve_as(role, &path, Some(&second))?, 2);
    assert_eq!(role.pin_replaced(&path, &second, &first)?.1, cutover);
    assert!(pin.current());
    assert!(role.pin_endpoints(&path, &second)?.current());

    assert!(role.pin_replaced(&path, &second, &fixture(3)).is_err());
    assert!(role.pin_replaced(&path, &first, &second).is_err());
    assert!(
        ChildInfoJournal::Sender
            .pin_replaced(&path, &second, &first)
            .is_err()
    );

    let mut third = replacement(&second, 101);
    third.0.grant += 1;
    assert_eq!(approve_as(role, &path, Some(&third))?, 3);
    assert!(!pin.current());
    assert!(role.pin_replaced(&path, &third, &first).is_err());
    assert!(role.pin_replaced(&path, &second, &first).is_err());
    let (pin, later) = role.pin_replaced(&path, &third, &second)?;
    assert!(later >= cutover);
    assert!(pin.current());
    assert_eq!(approve_as(role, &path, None)?, 4);
    assert!(!pin.current());
    assert!(role.pin_replaced(&path, &third, &second).is_err());
    Ok(())
}

#[test]
fn only_a_new_recipient_key_on_the_recipient_side_has_a_time() -> TestResult {
    let first = fixture(1);
    let role = ChildInfoJournal::Recipient;
    let root = tempfile::tempdir()?;
    let path = config(root.path())?;
    let mut sender_only = fixture(1);
    sender_only.0.grant += 1;
    sender_only.0.context = ContentDigest::of(b"new context");
    sender_only.0.storage = ContentDigest::of(b"new storage");
    sender_only.0.sender.enrollment += 1;
    sender_only.0.sender.credential = ContentDigest::of(b"renewed sender");
    approve_as(role, &path, Some(&first))?;
    approve_as(role, &path, Some(&sender_only))?;
    assert!(role.pin_endpoints(&path, &sender_only)?.current());
    assert!(role.pin_replaced(&path, &sender_only, &first).is_err());

    let second = replacement(&first, 100);
    let role = ChildInfoJournal::Sender;
    approve_as(role, &path, Some(&first))?;
    approve_as(role, &path, Some(&second))?;
    assert!(role.pin_endpoints(&path, &second)?.current());
    assert!(role.pin_replaced(&path, &second, &first).is_err());
    Ok(())
}

#[test]
fn an_interrupted_replacement_keeps_its_first_time() -> TestResult {
    let role = ChildInfoJournal::Recipient;
    let root = tempfile::tempdir()?;
    let path = config(root.path())?;
    let first = fixture(1);
    let second = replacement(&first, 100);
    approve_as(role, &path, Some(&first))?;
    let preview = role.approve_endpoints(&path, Some(&second), None, || true)?;
    let calls = Cell::new(0);
    let response = role.approve_endpoints(&path, Some(&second), Some(preview.approval), || {
        calls.set(calls.get() + 1);
        calls.get() <= 3
    });
    assert_eq!(response.err(), Some(Error::Uncertain));
    assert!(role.pin_replaced(&path, &second, &first).is_err());
    let interrupted = clock()?;
    while clock()? <= interrupted {
        std::thread::sleep(std::time::Duration::from_millis(1));
    }
    assert_eq!(approve_as(role, &path, Some(&second))?, 2);
    let (_, cutover) = role.pin_replaced(&path, &second, &first)?;
    assert!(cutover.get() <= interrupted);
    Ok(())
}

#[test]
fn an_earlier_row_keeps_its_exact_bytes() -> TestResult {
    #[derive(Serialize)]
    struct Earlier<'a> {
        revoked: bool,
        pair: &'a Pair,
    }
    let pair = fixture(1);
    let earlier = encode(&Earlier {
        revoked: false,
        pair: &pair.0,
    })?;
    let row: Event = serde_json::from_slice(&earlier)?;
    assert!(row.replaced_at_ms.is_none());
    assert_eq!(encode(&row)?, earlier);

    let text = String::from_utf8(earlier)?;
    let open = text.strip_suffix('}').ok_or(Error::Storage)?;
    let with = |field: &str| serde_json::from_str::<Event>(&format!("{open},{field}}}"));
    let stamped = with(r#""replaced_at_ms":7"#)?;
    assert_eq!(stamped.replaced_at_ms, NonZeroU64::new(7));
    assert!(stamped.same(&row));
    assert!(with(r#""replaced_at_ms":0"#).is_err());
    assert!(with(r#""cutover_ms":7"#).is_err());
    Ok(())
}
