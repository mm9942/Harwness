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
fn a_receipt_of_either_route_survives_a_restart_with_its_own_id() {
    let parent = tempfile::tempdir().unwrap();
    let source = client("server-a", "11", "caller-a", 4, 443);
    let direct = source
        .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
        .unwrap()
        .receipt();
    let sealed = OperatorCommandReceipt::parse(&format!("sealed1:{}", direct.token())).unwrap();
    let store = ReceiptStore::new(parent.path().to_owned()).unwrap();
    let entries = [(&direct, false), (&sealed, true)]
        .map(|(receipt, route)| (StoredReceipt::new(receipt, "ops", "scratch"), route));
    for (entry, _) in &entries {
        store.save(entry).unwrap();
    }

    let reopened = ReceiptStore::new(parent.path().to_owned()).unwrap();
    assert_eq!(reopened.entries(&source).unwrap().len(), 2);
    for (entry, route) in &entries {
        let loaded = reopened.load(&source, &entry.id()).unwrap();
        assert_eq!(loaded.token, entry.token);
        assert_eq!(loaded.receipt().unwrap().is_sealed(), *route);
    }
    let other = client("server-b", "11", "caller-a", 4, 443);
    assert!(reopened.entries(&other).unwrap().is_empty());
}

#[test]
fn a_record_from_before_the_sealed_route_keeps_its_id_and_the_direct_route() {
    use std::os::unix::fs::PermissionsExt;

    let parent = tempfile::tempdir().unwrap();
    let source = client("server-a", "11", "caller-a", 4, 443);
    let token = source
        .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
        .unwrap()
        .receipt()
        .token();
    assert!(token.starts_with("command1:"));
    let id = blake3::hash(token.as_bytes()).to_hex().to_string();
    let store = ReceiptStore::new(parent.path().to_owned()).unwrap();
    std::fs::create_dir(&store.dir).unwrap();
    std::fs::set_permissions(&store.dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let record = format!(r#"{{"token":"{token}","profile":"ops","cwd":"scratch"}}"#);
    std::fs::write(store.path(&id), record).unwrap();
    std::fs::set_permissions(store.path(&id), std::fs::Permissions::from_mode(0o600)).unwrap();

    let loaded = store.load(&source, &id).unwrap();
    assert_eq!(loaded.id(), id);
    assert!(!loaded.receipt().unwrap().is_sealed());
}

/// The Onion route of this source has already ended, which only a direct dial reports.
#[test]
fn a_sealed_receipt_without_files_is_unavailable_and_never_dialed_directly() {
    let mobile = MobileCore::new(vec![7; 32], "Phone".into()).unwrap();
    let target = ValidatedProfile::new(lab_profile()).unwrap();
    let ended = CancellationToken::new();
    ended.cancel();
    let mut route = mobile.shared.dialer.auxiliary_onion_route(&target).unwrap();
    route.lifetime = harw_session_remote::ChannelLiveness::new(ended, None);
    let dir = tempfile::tempdir().unwrap();
    let runtime = mobile.runtime.as_ref().unwrap();
    let commands = client("server-a", "11", "caller-a", 4, 443);
    let direct = commands
        .prepare("ops", "scratch", vec!["/usr/bin/true".into()])
        .unwrap()
        .receipt();
    let sealed = OperatorCommandReceipt::parse(&format!("sealed1:{}", direct.token())).unwrap();
    #[cfg_attr(
        not(all(unix, feature = "local-host")),
        expect(unused_mut, reason = "only files are changed below")
    )]
    let mut source = MobileCommandSource {
        runtime: runtime.handle().clone(),
        dialer: mobile.shared.dialer.clone(),
        target,
        route,
        #[cfg(all(unix, feature = "android-vpn"))]
        managed: false,
        client: commands,
        receipts: ReceiptStore::new(dir.path().to_owned()).unwrap(),
        link_stop: CancellationToken::new(),
        visit_stop: CancellationToken::new(),
        #[cfg(all(unix, feature = "local-host"))]
        files: None,
        #[cfg(all(unix, feature = "local-host", feature = "android-vpn"))]
        local: mobile.local.clone(),
    };
    let check = |source: &MobileCommandSource| {
        for (receipt, expected) in [
            (Some(&sealed), MobileCommandError::Unavailable),
            (Some(&direct), MobileCommandError::SourceChanged),
            (None, MobileCommandError::SourceChanged),
        ] {
            let dialed = runtime.block_on(source.dial(receipt));
            assert_eq!(dialed.err(), Some(expected));
        }
    };
    check(&source);
    #[cfg(all(unix, feature = "local-host"))]
    {
        // The transfer store was closed in the meantime.
        source.files = Some(sealed::CommandFiles {
            transfers: std::sync::Weak::new(),
            anchor: lab_profile(),
            target: lab_profile(),
        });
        check(&source);
    }
}

fn lab_profile() -> ServerProfile {
    ServerProfile {
        version: 1,
        label: "Lab".into(),
        endpoint: "127.0.0.1:8000".into(),
        server_node_id: "server-a".into(),
        server_public_key_hex: "11".repeat(1952),
        onion: Some("2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443".into()),
        admin_url: None,
        owner_status_hub: None,
    }
}

#[test]
fn operator_command_source_requires_an_existing_authenticated_onion_link() {
    let mobile = MobileCore::new(vec![7; 32], "Phone".into()).unwrap();
    let profile = lab_profile();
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
