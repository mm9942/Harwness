use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use super::super::*;

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!("harw-fleet-{}-{nonce}", std::process::id()));
        fs::create_dir(&root).unwrap();
        Self(root)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn binding(name: &str, fingerprint: u8) -> PeerBinding {
    PeerBinding {
        node: name.into(),
        fingerprint: [fingerprint; 32],
        onion: format!("{name}.onion:443"),
    }
}

fn admin(tenant: &str) -> Member {
    Member {
        tenant: tenant.into(),
        user: "user".into(),
        device: "device".into(),
        node: "owner".into(),
        fingerprint: [42; 32],
        issued_revision: 1,
    }
}

#[test]
fn reopen_requires_pinned_local_identity_and_does_not_create_authority() {
    let scratch = Scratch::new();
    let path = scratch.0.join("coordinator");
    let pin = binding("hub", 4);
    assert!(matches!(
        HubStore::open(&path, "fleet", &pin),
        Err(FleetError::Unavailable)
    ));
    assert!(!path.exists());
    let state = HubJournal::candidate("fleet".into(), pin.clone()).unwrap();
    let journal = HubStore::provision(&path, state).unwrap();
    drop(journal);
    assert!(matches!(
        HubStore::open(&path, "fleet", &binding("hub", 5)),
        Err(FleetError::Invalid)
    ));
    let reopened = HubStore::open(&path, "fleet", &pin).unwrap();
    assert_eq!(
        reopened.read(|state| state.active().cloned()),
        Err(FleetError::Unavailable)
    );
}

#[test]
fn reopened_hubs_have_one_writer_and_rejected_mutation_leaves_no_receipt() {
    let scratch = Scratch::new();
    let path = scratch.0.join("coordinator");
    let pin = binding("hub", 4);
    let predecessor = HubBinding {
        endpoint: binding("old", 5),
        generation: 1,
        revision: 1,
    };
    let state = HubJournal::candidate("fleet".into(), pin.clone()).unwrap();
    let first = HubStore::provision(&path, state).unwrap();
    let second = HubStore::open(&path, "fleet", &pin).unwrap();
    let applied = first.update::<()>(|state| {
        assert_eq!(second.read(|_| Ok(())), Err(FleetError::Unavailable));
        state.prepare_local(&predecessor, &admin("tenant"), "failed", [61; 32])?;
        Err(FleetError::Denied)
    });
    assert_eq!(applied, Err(FleetError::Denied));
    let prepared = second
        .update(|state| state.prepare_local(&predecessor, &admin("tenant"), "success", [61; 32]))
        .unwrap();
    drop(first);
    drop(second);
    let reopened = HubStore::open(&path, "fleet", &pin).unwrap();
    assert_eq!(
        reopened.update(|state| state.prepare_local(
            &predecessor,
            &admin("tenant"),
            "success",
            [61; 32]
        )),
        Ok(prepared)
    );
    assert_eq!(
        reopened.update(|state| state.prepare_local(
            &predecessor,
            &admin("tenant"),
            "failed",
            [61; 32]
        )),
        Err(FleetError::Conflict)
    );
}

#[test]
fn publication_after_path_replacement_updates_only_the_locked_directory() {
    let scratch = Scratch::new();
    let path = scratch.0.join("coordinator");
    let moved = scratch.0.join("pinned");
    let pin = binding("hub", 4);
    let predecessor = HubBinding {
        endpoint: binding("old", 5),
        generation: 1,
        revision: 1,
    };
    let state = HubJournal::candidate("fleet".into(), pin.clone()).unwrap();
    let original = HubStore::provision(&path, state.clone()).unwrap();
    let prepared = original
        .update(|record| {
            fs::rename(&path, &moved).unwrap();
            HubStore::provision(&path, state).unwrap();
            record.prepare_local(&predecessor, &admin("tenant"), "durable", [61; 32])
        })
        .unwrap();
    let locked = HubStore::open(&moved, "fleet", &pin).unwrap();
    let replacement = HubStore::open(&path, "fleet", &pin).unwrap();
    assert_eq!(
        locked.update(|record| record.prepare_local(
            &predecessor,
            &admin("tenant"),
            "durable",
            [61; 32]
        )),
        Ok(prepared)
    );
    assert!(
        replacement
            .update(|record| record.prepare_local(
                &predecessor,
                &admin("tenant"),
                "different",
                [61; 32]
            ))
            .is_ok()
    );
}
