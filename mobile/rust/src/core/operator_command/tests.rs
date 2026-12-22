use super::*;

struct OfflineSigner;

impl harwness_sdk::NodeSigner for OfflineSigner {
    fn sign<'a>(
        &'a self,
        _: &'a str,
        _: &'a [u8],
    ) -> harwness_sdk::BoxFuture<'a, std::result::Result<Vec<u8>, harwness_sdk::SigningError>> {
        Box::pin(async { panic!("receipt reconciliation preflight must not sign or dial") })
    }
}

fn client(server: &str, pin: &str, caller: &str, key: u8, port: u16) -> OperatorCommandClient {
    let profile = ConnectionProfile::from_json(&serde_json::json!({
        "version": 1,
        "label": "lab",
        "server_node_id": server,
        "server_public_key_hex": pin.repeat(1952),
        "onion": format!("2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:{port}"),
    }).to_string()).unwrap();
    NodeContext::new(
        harwness_sdk::NodeCredentials::new(caller, vec![key; 1952], OfflineSigner).unwrap(),
        std::slice::from_ref(&profile),
    )
    .unwrap()
    .operator_commands(&profile)
    .unwrap()
}

#[test]
fn operator_command_receipt_is_durable_private_and_pinned_to_original_identity() {
    use std::os::unix::fs::PermissionsExt;

    let parent = tempfile::tempdir().unwrap();
    let original = client("server-a", "11", "caller-a", 4, 443);
    let intent = original
        .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
        .unwrap();
    let entry = StoredReceipt::new(&intent.receipt(), "ops", "scratch");
    let store = ReceiptStore::new(parent.path().to_owned()).unwrap();
    store.save(&entry).unwrap();
    assert_eq!(
        std::fs::metadata(&store.dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        std::fs::metadata(store.path(&entry.id()))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );

    let fresh = ReceiptStore::new(parent.path().to_owned()).unwrap();
    let relocated = client("server-a", "11", "caller-a", 4, 444);
    assert_eq!(fresh.entries(&relocated).unwrap().len(), 1);
    assert_eq!(
        fresh.load(&relocated, &entry.id()).unwrap().token,
        intent.receipt().token()
    );
    for wrong in [
        client("server-b", "11", "caller-a", 4, 443),
        client("server-a", "22", "caller-a", 4, 443),
        client("server-a", "11", "caller-b", 4, 443),
        client("server-a", "11", "caller-a", 5, 443),
    ] {
        assert!(fresh.entries(&wrong).unwrap().is_empty());
        assert_eq!(
            fresh.load(&wrong, &entry.id()).err(),
            Some(MobileCommandError::ForeignSource)
        );
    }
}

#[test]
fn operator_recovery_ignores_corrupt_neighbors_and_rejects_replaced_receipt() {
    use std::os::unix::fs::{PermissionsExt, symlink};
    let parent = tempfile::tempdir().unwrap();
    let source = client("server-a", "11", "caller-a", 4, 443);
    let intent = source
        .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
        .unwrap();
    let entry = StoredReceipt::new(&intent.receipt(), "ops", "scratch");
    let store = ReceiptStore::new(parent.path().to_owned()).unwrap();
    store.save(&entry).unwrap();
    let broken = store.path(&"00".repeat(32));
    std::fs::write(&broken, b"{").unwrap();
    std::fs::set_permissions(&broken, std::fs::Permissions::from_mode(0o600)).unwrap();
    assert_eq!(store.entries(&source).unwrap().len(), 1);
    let path = store.path(&entry.id());
    let moved = parent.path().join("moved");
    std::fs::rename(&path, &moved).unwrap();
    symlink(&moved, &path).unwrap();
    assert_eq!(
        store.load(&source, &entry.id()).err(),
        Some(MobileCommandError::Storage)
    );
    assert_eq!(
        store.entries(&source).err(),
        Some(MobileCommandError::Storage)
    );
}

#[test]
fn operator_command_persists_receipt_before_one_submission_and_never_retries_unknown() {
    let parent = tempfile::tempdir().unwrap();
    let source = client("server-a", "11", "caller-a", 4, 443);
    let intent = source
        .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
        .unwrap();
    let entry = StoredReceipt::new(&intent.receipt(), "ops", "scratch");
    let store = ReceiptStore::new(parent.path().to_owned()).unwrap();
    let attempted = std::cell::Cell::new(0);
    let send = || {
        assert_eq!(
            store.load(&source, &entry.id()).unwrap().token,
            intent.receipt().token()
        );
        attempted.set(attempted.get() + 1);
        Err::<(), _>(MobileCommandError::OutcomeUnknown)
    };
    for expected in [
        MobileCommandError::OutcomeUnknown,
        MobileCommandError::Storage,
    ] {
        let result = store.save_before(&entry, send);
        assert_eq!(result, Err(expected));
    }
    assert_eq!(attempted.get(), 1);
}

#[test]
fn operator_command_source_requires_an_existing_authenticated_onion_link() {
    let mobile = MobileCore::new(vec![7; 32], "Phone".into()).unwrap();
    let profile = ServerProfile {
        version: 1,
        label: "Lab".into(),
        endpoint: "127.0.0.1:8000".into(),
        server_node_id: "server-a".into(),
        server_public_key_hex: "11".repeat(1952),
        onion: Some("2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into()),
        admin_url: None,
        owner_status_hub: None,
    };
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        mobile
            .operator_command_source(
                profile.clone(),
                profile,
                dir.path().to_str().unwrap().into()
            )
            .err(),
        Some(MobileCommandError::OnionRequired),
    );
    assert!(mobile.status().tor.is_none());
}

#[test]
fn operator_command_admits_only_the_full_reviewed_profile_from_the_fresh_catalog() {
    let reviewed = MobileCommandProfile {
        id: "ops".into(),
        account: "diagnostics".into(),
        cwd: "scratch".into(),
        argv: vec!["/usr/bin/printf".into(), "first".into(), "second".into()],
    };
    assert_eq!(
        require_reviewed_profile(&reviewed, [reviewed.clone()]),
        Ok(())
    );
    assert_eq!(
        require_reviewed_profile(&reviewed, []),
        Err(MobileCommandError::ProfileChanged)
    );
    for changed in [
        MobileCommandProfile {
            id: "alternate".into(),
            ..reviewed.clone()
        },
        MobileCommandProfile {
            account: "other".into(),
            ..reviewed.clone()
        },
        MobileCommandProfile {
            cwd: "other".into(),
            ..reviewed.clone()
        },
        MobileCommandProfile {
            argv: vec!["/usr/bin/printf".into(), "second".into(), "first".into()],
            ..reviewed.clone()
        },
    ] {
        assert_eq!(
            require_reviewed_profile(&reviewed, [changed]),
            Err(MobileCommandError::ProfileChanged)
        );
    }
}
