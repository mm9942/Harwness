use std::{fs, os::unix::fs::PermissionsExt as _};

use harw_knowledge::workbench::assistant::{Author, NoteChange, NoteContent};
use harw_ops::workbench::agenda::Plan;
use harw_types::WorkId;
use jiff::SignedDuration;

use super::*;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn private_scope_reopens_authorized_notes_and_only_due_routing_is_visible() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let dir = File::open(root.path())?;
    let scope = ContentDigest::of(b"instance A");
    let now = Timestamp::now();
    let due = now.checked_add(SignedDuration::from_secs(60))?;
    let expiry = due.checked_add(SignedDuration::from_secs(600))?;
    let device = DeviceId::try_from_str("device-a")?;
    let binding = Binding {
        device: device.clone(),
        enrollment: 1,
        grant_revision: std::num::NonZeroU64::MIN,
        digest: ContentDigest::of(b"credential"),
    };
    let id = WorkId::try_from_str("secret-note")?;
    let note = "private reminder with no plaintext copies";
    let mut store = Session::open(&dir, scope)?;
    assert!(Session::open(&dir, scope).is_err());
    let source = store
        .state
        .notes
        .apply(
            &id,
            0,
            NoteChange::Create {
                author: Author::Owner,
                content: NoteContent {
                    title: None,
                    text: note.into(),
                    tags: vec![],
                    checklist: vec![],
                },
            },
            now,
        )?
        .note;
    store.state.enrolled.push(binding.clone());
    store.state.agenda.register(
        Plan {
            id: WorkId::try_from_str("secret-alarm")?,
            source: source.clone(),
            action: Action::Reminder,
            due_at: due,
            expires_at: expiry,
            timezone: "UTC".into(),
        },
        &store.state.notes,
        binding,
        ContentDigest::of(b"approval"),
        now,
        expiry,
    )?;
    store.save(expiry)?;
    drop(store);
    assert!(due_devices(&dir, now)?.is_empty());
    assert_eq!(due_devices(&dir, due)?, vec![device]);
    let path = root.path().join(DATA);
    let sealed = fs::read(&path)?;
    for marker in [note, "secret-note", "secret-alarm"] {
        assert!(
            !sealed
                .windows(marker.len())
                .any(|part| part == marker.as_bytes())
        );
    }
    assert!(Session::open(&dir, ContentDigest::of(b"instance B")).is_err());
    let recovered = Session::open(&dir, scope)?;
    assert_eq!(
        recovered
            .state
            .notes
            .resolve(&source)
            .map(|value| value.text.as_str()),
        Some(note)
    );
    assert_eq!(recovered.state.agenda.entries.len(), 1);
    drop(recovered);
    let mut corrupt = sealed;
    let offset = corrupt
        .windows(8)
        .position(|part| part == b"device-a")
        .ok_or("missing route")?;
    corrupt[offset + 7] = b'b';
    fs::write(&path, corrupt)?;
    assert!(Session::open(&dir, scope).is_err());
    Ok(())
}

#[test]
fn storage_rejects_symlinked_locks_and_hardlinked_data() -> TestResult {
    let root = tempfile::tempdir()?;
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o700))?;
    let dir = File::open(root.path())?;
    let scope = ContentDigest::of(b"instance A");
    Session::open(&dir, scope)?.save(Timestamp::MAX)?;
    fs::hard_link(root.path().join(DATA), root.path().join("alias"))?;
    assert!(Session::open(&dir, scope).is_err());
    fs::remove_file(root.path().join("alias"))?;
    fs::remove_file(root.path().join(LOCK))?;
    std::os::unix::fs::symlink(root.path().join(DATA), root.path().join(LOCK))?;
    assert!(Session::open(&dir, scope).is_err());
    Ok(())
}
