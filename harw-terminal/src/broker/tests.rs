use std::os::unix::fs::PermissionsExt as _;

use super::*;

const ID: &str = "f123456789abcdef0123456789abcdef";
const REQUEST: &str = "1123456789abcdef0123456789abcdef";
const PROFILE: &str = "test-profile";
const SIZE: TerminalSize = TerminalSize { rows: 24, cols: 80 };

type Test = Result<(), Box<dyn std::error::Error>>;

/// Write an Owner host startup file and its empty grant file. Needs root.
fn owner_host_files(dir: &Path) -> Result<(PathBuf, PathBuf), Box<dyn std::error::Error>> {
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let journal = dir.join("journal");
    std::fs::create_dir(&journal)?;
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700))?;
    let grants = dir.join("grants.json");
    std::fs::write(
        &grants,
        r#"{"execution_scope":"owner_host","revision":1,"grants":[]}"#,
    )?;
    let config = dir.join("config.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "node": "node-a",
            "execution_scope": "owner_host",
            "state_dir": journal,
            "state_dir_identity": TerminalDirectoryIdentity::from_fd(std::fs::File::open(&journal)?)?,
            "grant_file": grants,
            "profiles": [{
                "id": "owner-root",
                "account": "root",
                "launcher_uid": 0,
                "socket": dir.join("launcher.sock"),
            }],
        }))?,
    )?;
    Ok((config, grants))
}

#[test]
fn owner_host_config_starts_terminal_on_root_gateway() -> Test {
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/root")?;
    let (config, grants) = owner_host_files(dir.path())?;
    let service = TerminalService::from_file(&config)?;
    assert_eq!(service.node().as_str(), "node-a");
    assert!(service.requires_owner());
    let owner = owner()?;
    assert!(matches!(
        service.access(owner.clone(), Arc::new(|| true)),
        Err(Refusal::Denied)
    ));
    let next = dir.path().join("grants.next");
    std::fs::write(
        &next,
        serde_json::to_vec(&serde_json::json!({
            "execution_scope": "owner_host", "revision": 2,
            "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": u64::MAX}],
        }))?,
    )?;
    std::fs::rename(next, &grants)?;
    assert!(service.access(owner.clone(), Arc::new(|| true)).is_ok());
    assert!(matches!(
        service.access(owner.clone(), Arc::new(|| false)),
        Err(Refusal::Denied)
    ));
    let changed_key = TerminalIdentity {
        key_fingerprint: [2; 32],
        ..owner
    };
    assert!(matches!(
        service.access(changed_key, Arc::new(|| true)),
        Err(Refusal::Denied)
    ));
    let mut implicit: serde_json::Value = serde_json::from_slice(&std::fs::read(&config)?)?;
    implicit
        .as_object_mut()
        .expect("startup object")
        .remove("execution_scope");
    std::fs::write(config, serde_json::to_vec(&implicit)?)?;
    assert!(TerminalService::from_file(&dir.path().join("config.json")).is_err());
    Ok(())
}

#[test]
fn inspection_keeps_readiness_grants_and_unknown_apart_without_the_state_lock() -> Test {
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/root")?;
    let (config, grants) = owner_host_files(dir.path())?;
    let publish = |policy: serde_json::Value| -> Test {
        let next = dir.path().join("grants.next");
        std::fs::write(&next, serde_json::to_vec(&policy)?)?;
        std::fs::rename(next, &grants)?;
        Ok(())
    };
    let expect = |ready_profiles, granted_profiles| LauncherInspection {
        profiles: 1,
        ready_profiles,
        granted_profiles,
    };
    assert_eq!(TerminalService::inspect(&config)?, expect(0, Some(0)));
    // Not even the lock file appears in the state directory.
    assert_eq!(std::fs::read_dir(dir.path().join("journal"))?.count(), 0);

    let service = TerminalService::from_file(&config)?;
    let owner = owner()?;
    publish(serde_json::json!({
        "execution_scope": "owner_host", "revision": 2,
        "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": u64::MAX}],
    }))?;
    assert_eq!(TerminalService::inspect(&config)?, expect(0, Some(1)));

    let socket = dir.path().join("launcher.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let launcher = std::thread::spawn(move || -> io::Result<()> {
        let mut ready = vec![local::READY];
        ready.extend_from_slice(&[1; 32]);
        // A listening launcher whose startup probe failed is not ready.
        for reply in [vec![local::FAILED], ready] {
            let (mut stream, _) = listener.accept()?;
            let mut opcode = [0];
            stream.read_exact(&mut opcode)?;
            assert_eq!(opcode, [local::probe_opcode(ExecutionScope::OwnerHost)]);
            stream.write_all(&reply)?;
        }
        Ok(())
    });
    assert_eq!(TerminalService::inspect(&config)?, expect(0, Some(1)));
    assert_eq!(TerminalService::inspect(&config)?, expect(1, Some(1)));
    launcher.join().expect("launcher fixture")?;
    drop(service);

    publish(serde_json::json!({
        "execution_scope": "owner_host", "revision": 3,
        "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": 1}],
    }))?;
    assert_eq!(TerminalService::inspect(&config)?, expect(0, Some(0)));
    // Command grants never count as terminal grants.
    publish(serde_json::json!({
        "capability": "operator_command", "execution_scope": "owner_host", "revision": 4,
        "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": u64::MAX}],
    }))?;
    assert_eq!(TerminalService::inspect(&config)?, expect(0, None));
    publish(serde_json::json!({}))?;
    assert_eq!(TerminalService::inspect(&config)?, expect(0, None));
    std::fs::remove_file(&grants)?;
    assert_eq!(TerminalService::inspect(&config)?, expect(0, None));

    let mut isolated: serde_json::Value = serde_json::from_slice(&std::fs::read(&config)?)?;
    isolated["execution_scope"] = "isolated".into();
    std::fs::write(&config, serde_json::to_vec(&isolated)?)?;
    assert!(TerminalService::inspect(&config).is_err());
    Ok(())
}

#[test]
fn current_grant_summary_binds_node_profile_and_expiry() -> Test {
    let owner = owner()?;
    let grants = TerminalGrantTable::new(1, vec![grant(&owner)])?;
    assert!(grants.has_current_grant(&owner.node, PROFILE));
    let other_node = NodeId::try_from_str("node-b")?;
    assert!(!grants.has_current_grant(&other_node, PROFILE));
    assert!(!grants.has_current_grant(&owner.node, "other"));
    grants.replace(
        2,
        vec![TerminalGrant {
            expires_unix_secs: 1,
            ..grant(&owner)
        }],
    )?;
    assert!(!grants.has_current_grant(&owner.node, PROFILE));
    Ok(())
}

fn owner() -> Result<TerminalIdentity, Box<dyn std::error::Error>> {
    Ok(TerminalIdentity {
        tenant: TenantId::try_from_str("tenant-a")?,
        device: DeviceId::try_from_str("phone")?,
        peer_node: NodeId::try_from_str("peer-a")?,
        key_fingerprint: [1; 32],
        node: NodeId::try_from_str("node-a")?,
    })
}

fn grant(owner: &TerminalIdentity) -> TerminalGrant {
    TerminalGrant {
        identity: owner.clone(),
        profile: PROFILE.into(),
        expires_unix_secs: u64::MAX,
    }
}

fn record(owner: TerminalIdentity) -> Record {
    Record {
        execution_scope: ExecutionScope::Isolated,
        owner,
        revision: 1,
        request_digest: open_digest(PROFILE, SIZE),
        launcher: [1; 32],
        boot: String::new(),
        snapshot: TerminalSnapshot {
            handle: TerminalHandle {
                id: ID.into(),
                epoch: 1,
            },
            profile: PROFILE.into(),
            open_request_id: REQUEST.into(),
            state: TerminalState::Detached,
            size: SIZE,
            input_offset: 5,
            output_start: 0,
            output_end: 0,
            exit_code: None,
            signal: None,
        },
        directory: None,
    }
}

fn fixture(
    dir: &Path,
) -> Result<(TerminalAccess, Arc<TerminalGrantTable>), Box<dyn std::error::Error>> {
    fixture_with_limits(dir, DEFAULT_LIMITS)
}

fn fixture_with_limits(
    dir: &Path,
    limits: TerminalLimits,
) -> Result<(TerminalAccess, Arc<TerminalGrantTable>), Box<dyn std::error::Error>> {
    let owner = owner()?;
    let grants = Arc::new(TerminalGrantTable::new(1, vec![grant(&owner)])?);
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    let state = state::fixture(dir.canonicalize()?)?;
    let profile = TerminalProfile {
        id: PROFILE.into(),
        account: "test-account".into(),
        launcher_uid: 12345,
        socket: dir.join("nonexistent.sock"),
    };
    let broker = Arc::new(TerminalService {
        execution_scope: ExecutionScope::Isolated,
        limits,
        node: owner.node.clone(),
        boot: String::new(),
        profiles: BTreeMap::from([(PROFILE.into(), profile)]),
        grants: Arc::clone(&grants),
        state,
        route_sockets: Mutex::new(RouteSockets::default()),
        sessions: Mutex::new(BTreeMap::from([(
            ID.into(),
            Session::new(record(owner.clone()), None, None, limits),
        )])),
    });
    let access = broker.access(owner, Arc::new(|| true))?;
    Ok((access, grants))
}

#[test]
fn exact_grant_differs_from_role_and_binds_all_identity_fields() -> Test {
    let owner = owner()?;
    let grants = TerminalGrantTable::new(1, vec![grant(&owner)])?;
    assert_eq!(grants.revision(&owner, PROFILE), Some(1));
    assert_eq!(grants.revision(&owner, "other"), None);
    for different in [
        TerminalIdentity {
            tenant: TenantId::try_from_str("tenant-b")?,
            ..owner.clone()
        },
        TerminalIdentity {
            device: DeviceId::try_from_str("laptop")?,
            ..owner.clone()
        },
        TerminalIdentity {
            peer_node: NodeId::try_from_str("peer-b")?,
            ..owner.clone()
        },
        TerminalIdentity {
            key_fingerprint: [2; 32],
            ..owner.clone()
        },
        TerminalIdentity {
            node: NodeId::try_from_str("node-b")?,
            ..owner.clone()
        },
    ] {
        assert_eq!(grants.revision(&different, PROFILE), None);
    }
    grants.replace(2, vec![])?;
    assert_eq!(grants.revision(&owner, PROFILE), None);
    assert!(grants.replace(1, vec![grant(&owner)]).is_err());
    Ok(())
}

#[test]
fn observation_requires_live_lease_exact_generation_and_current_grant() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, grants) = fixture(dir.path())?;
    let original = TerminalHandle {
        id: ID.into(),
        epoch: 1,
    };
    let digest = ContentDigest::of(b"synthetic observation");
    let (mut lease, _shell, launcher) = local::Lease::output_fixture()?;
    lease.observation = Some(digest);
    assert_eq!(access.session_observation(&original), None);
    {
        let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        session.lease = Some(lease);
        session.current = Some(Arc::clone(&access.current));
        session.activity_file = Some(tempfile::tempfile()?);
        assert_eq!(access.session_observation(&original), None);
    }
    assert_eq!(access.session_observation(&original), Some(digest));
    let (_writer, attached) = access.attach(&original, 0)?;
    assert_eq!(access.session_observation(&original), None);
    assert_eq!(access.session_observation(&attached.handle), Some(digest));
    let mut stale = access.clone();
    stale.current = Arc::new(|| false);
    assert_eq!(stale.session_observation(&attached.handle), None);
    local::send_outcome(&launcher, ExitOutcome::Exited(0))?;
    assert_eq!(access.session_observation(&attached.handle), None);
    let (next_lease, _peer, _launcher) = local::Lease::output_fixture()?;
    {
        let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        assert!(matches!(
            session.lease.as_mut().expect("lease").outcome()?,
            Some(ExitOutcome::Exited(0))
        ));
        session.lease = Some(next_lease);
    }
    // Replacing the whole lease cannot carry the previous observation.
    assert_eq!(access.session_observation(&attached.handle), None);
    {
        let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        session.lease.as_mut().expect("new lease").observation = Some(digest);
    }
    assert_eq!(access.session_observation(&attached.handle), Some(digest));
    grants.replace(2, vec![grant(&access.identity)])?;
    assert_eq!(access.session_observation(&attached.handle), None);
    Ok(())
}

#[test]
fn detached_generation_has_one_writer_and_never_resets_input_offset() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, grants) = fixture(dir.path())?;
    let original = TerminalHandle {
        id: ID.into(),
        epoch: 1,
    };
    let (first, attached) = access.attach(&original, 0)?;
    assert_eq!(attached.handle.epoch, 2);
    assert_eq!(attached.input_offset, 5);
    assert!(matches!(access.attach(&original, 0), Err(Refusal::Stale)));
    assert!(matches!(
        access.attach(&attached.handle, 0),
        Err(Refusal::Busy)
    ));
    let detached = first.detach()?;
    let (second, attached) = access.attach(&detached.handle, 0)?;
    drop(first);
    assert_eq!(access.status(&original)?.state, TerminalState::Attached);
    assert_eq!(attached.input_offset, 5);
    assert_eq!(attached.handle.epoch, 3);
    grants.replace(2, vec![grant(&access.identity)])?;
    assert!(matches!(second.resize(SIZE), Err(Refusal::Denied)));
    Ok(())
}

#[test]
fn lifecycle_audit_distinguishes_detach_disconnect_and_revocation() -> Test {
    use tracing::{Event, Metadata, Subscriber, field, span};

    struct Capture(Arc<Mutex<Vec<String>>>);

    impl Subscriber for Capture {
        fn enabled(&self, metadata: &Metadata<'_>) -> bool {
            metadata.target() == LIFECYCLE_AUDIT
        }

        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }

        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}

        fn event(&self, event: &Event<'_>) {
            struct Transition<'a>(&'a mut Vec<String>);

            impl field::Visit for Transition<'_> {
                fn record_debug(&mut self, _: &field::Field, _: &dyn std::fmt::Debug) {}

                fn record_str(&mut self, field: &field::Field, value: &str) {
                    if field.name() == "transition" {
                        self.0.push(value.to_owned());
                    }
                }
            }

            let fields: BTreeSet<_> = event.fields().map(|field| field.name()).collect();
            assert_eq!(
                fields,
                BTreeSet::from([
                    "closing_for",
                    "exit_code",
                    "generation",
                    "message",
                    "node",
                    "profile",
                    "signal",
                    "source",
                    "state",
                    "terminal_id",
                    "transition",
                ])
            );
            event.record(&mut Transition(&mut self.0.lock().expect("audit capture")));
        }
    }

    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    let events = Arc::new(Mutex::new(Vec::new()));
    tracing::subscriber::with_default(Capture(Arc::clone(&events)), || -> Test {
        let handle = TerminalHandle {
            id: ID.into(),
            epoch: 1,
        };
        let (first, _) = access.attach(&handle, 0)?;
        let detached = first.detach()?;
        drop(first);
        let (next, _) = access.attach(&detached.handle, 0)?;
        drop(next);

        let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
        let session = sessions.get_mut(ID).expect("test terminal");
        // The fixture uses no launcher. Simulate a live lease awaiting cleanup.
        session.recovery_pending = true;
        session.start_close(TerminalState::Revoked);
        session.start_close(TerminalState::Revoked);
        session.ended(ExitOutcome::Unknown);
        Ok(())
    })?;
    assert_eq!(
        events.lock().expect("audit events").as_slice(),
        [
            "reattached",
            "detached",
            "reattached",
            "disconnected",
            "closing",
            "recovered",
        ]
    );
    Ok(())
}

#[test]
fn detached_socket_cannot_be_claimed_after_writer_retirement() -> Test {
    let dir = tempfile::tempdir()?;
    let (mut previous, _) = fixture(dir.path())?;
    let (registration, closed) = watch::channel(false);
    let available = previous.bind_socket(closed);
    let handle = TerminalHandle {
        id: ID.into(),
        epoch: 1,
    };
    let (writer, _) = previous.attach(&handle, 0)?;
    drop(registration);
    assert!(!available());
    assert!(matches!(writer.detach(), Err(Refusal::Denied)));
    assert!(matches!(
        writer.input(&TerminalBlock {
            offset: 5,
            bytes: b"k".to_vec()
        }),
        Err(Refusal::Denied)
    ));
    Ok(())
}

#[test]
fn detached_socket_releases_writer_but_keeps_an_authorized_lease() -> Test {
    for explicit_detach in [false, true] {
        let dir = tempfile::tempdir()?;
        let (fresh, _) = fixture(dir.path())?;
        let (lease, _shell, _launcher) = local::Lease::output_fixture()?;
        {
            let mut sessions = fresh.broker.sessions.lock().expect("terminal sessions");
            let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
            session.lease = Some(lease);
            session.current = Some(Arc::clone(&fresh.current));
        }
        let mut previous = fresh.clone();
        let (registration, closed) = watch::channel(false);
        let available = previous.bind_socket(closed);
        let original = TerminalHandle {
            id: ID.into(),
            epoch: 1,
        };
        let (writer, attached) = previous.attach(&original, 0)?;
        if explicit_detach {
            assert_eq!(writer.detach()?.state, TerminalState::Detached);
        }
        drop(writer);
        // The listener removes its live table entry after the socket ends.
        drop(registration);
        assert!(!available());
        assert!(matches!(
            previous.attach(&attached.handle, 0),
            Err(Refusal::Denied)
        ));
        assert_eq!(
            fresh.status(&attached.handle)?.state,
            TerminalState::Detached
        );
        let (_writer, resumed) = fresh.attach(&attached.handle, 0)?;
        assert_eq!(resumed.handle.epoch, attached.handle.epoch + 1);
        assert_eq!(resumed.input_offset, attached.input_offset);
    }
    Ok(())
}

#[test]
fn detached_socket_never_preserves_withdrawn_authority() -> Test {
    use std::sync::atomic::{AtomicBool, Ordering};

    for explicit_revocation in [false, true] {
        let dir = tempfile::tempdir()?;
        let (fresh, _) = fixture(dir.path())?;
        let route = Arc::new(AtomicBool::new(true));
        let current = Arc::clone(&route);
        let mut previous = fresh.broker.access(
            fresh.identity.clone(),
            Arc::new(move || current.load(Ordering::Acquire)),
        )?;
        let (lease, _shell, _launcher) = local::Lease::output_fixture()?;
        {
            let mut sessions = fresh.broker.sessions.lock().expect("terminal sessions");
            let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
            session.lease = Some(lease);
            session.current = Some(Arc::clone(&previous.current));
        }
        let (registration, closed) = watch::channel(false);
        let available = previous.bind_socket(closed);
        let original = TerminalHandle {
            id: ID.into(),
            epoch: 1,
        };
        let (writer, attached) = previous.attach(&original, 0)?;
        drop(writer);
        if explicit_revocation {
            registration.send_replace(true);
        }
        drop(registration);
        if !explicit_revocation {
            route.store(false, Ordering::Release);
        }
        assert!(!available());
        assert!(matches!(
            fresh.attach(&attached.handle, 0),
            Err(Refusal::Denied)
        ));
    }
    Ok(())
}

#[test]
fn retired_route_cannot_revoke_a_reattached_terminal() -> Test {
    use std::sync::atomic::{AtomicBool, Ordering};

    let dir = tempfile::tempdir()?;
    let (active, _) = fixture(dir.path())?;
    let route_current = Arc::new(AtomicBool::new(true));
    let previous = active.broker.access(
        active.identity.clone(),
        Arc::new({
            let route_current = Arc::clone(&route_current);
            move || route_current.load(Ordering::Acquire)
        }),
    )?;
    let (lease, _shell, _launcher) = local::Lease::output_fixture()?;
    {
        let mut sessions = active
            .broker
            .sessions
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?;
        let terminal = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        terminal.lease = Some(lease);
        terminal.current = Some(Arc::clone(&previous.current));
    }

    let original = TerminalHandle {
        id: ID.into(),
        epoch: 1,
    };
    let (old_writer, _) = previous.attach(&original, 0)?;
    let detached = old_writer.detach()?;
    let (_new_writer, resumed) = active.attach(&detached.handle, 0)?;

    route_current.store(false, Ordering::Release);
    drop(old_writer);

    assert_eq!(
        active.status(&resumed.handle)?.state,
        TerminalState::Attached
    );
    Ok(())
}

#[test]
fn live_input_and_output_recheck_their_shared_admission_once_per_operation() -> Test {
    use std::sync::atomic::{AtomicUsize, Ordering};

    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    let checks = Arc::new(AtomicUsize::new(0));
    let writer_access = access.broker.access(
        access.identity.clone(),
        Arc::new({
            let checks = Arc::clone(&checks);
            move || {
                checks.fetch_add(1, Ordering::Relaxed);
                true
            }
        }),
    )?;
    let (lease, mut shell, _launcher) = local::Lease::output_fixture()?;
    {
        let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        session.lease = Some(lease);
        session.current = Some(Arc::clone(&writer_access.current));
    }

    let handle = TerminalHandle {
        id: ID.into(),
        epoch: 1,
    };
    let (writer, _) = writer_access.attach(&handle, 0)?;
    checks.store(0, Ordering::Relaxed);
    assert_eq!(
        writer.input(&TerminalBlock {
            offset: 5,
            bytes: b"k".to_vec()
        })?,
        6
    );
    assert_eq!(checks.load(Ordering::Relaxed), 1);
    shell.write_all(b"k")?;
    assert!(matches!(
        writer.output(0)?,
        TerminalOutput::Block(block) if block.bytes == b"k"
    ));
    assert_eq!(checks.load(Ordering::Relaxed), 2);
    Ok(())
}

#[test]
fn launcher_recovery_does_not_hold_the_live_session_lock() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    {
        let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        session.recovery_pending = true;
        session.close_state = TerminalState::Lost;
        session.snapshot_mut().state = TerminalState::Closing;
        session.timers.current_check = Instant::now() - Duration::from_secs(2);
    }

    let mut attempts = 0;
    access.broker.sweep_with_recovery(|profile, launcher, id| {
        assert_eq!(id, ID);
        assert_eq!(profile.id, PROFILE);
        assert_eq!(launcher, &[1; 32]);
        assert!(access.broker.sessions.try_lock().is_ok());
        attempts += 1;
        true
    });
    assert_eq!(attempts, 1);
    let original = TerminalHandle {
        id: ID.into(),
        epoch: 1,
    };
    assert_eq!(access.status(&original)?.state, TerminalState::Lost);
    Ok(())
}

#[test]
fn matching_open_receipt_never_launches_another_shell() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    let (writer, session) = access.open(REQUEST, PROFILE, SIZE)?;
    assert!(writer.is_none());
    assert_eq!(session.handle.id, ID);
    assert_eq!(session.open_request_id, REQUEST);
    assert!(matches!(
        access.open(REQUEST, PROFILE, TerminalSize { rows: 25, cols: 80 }),
        Err(Refusal::Invalid)
    ));
    assert!(matches!(
        access.open("aabbccddeeff00112233445566778811", PROFILE, SIZE),
        Err(Refusal::Unavailable)
    ));
    Ok(())
}

#[tokio::test]
async fn attached_output_reads_ready_bytes_without_a_broker_sweep() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    let (lease, mut shell, _launcher) = local::Lease::output_fixture()?;
    {
        let mut sessions = access
            .broker
            .sessions
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?;
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        session.lease = Some(lease);
        session.current = Some(Arc::new(|| true));
    }
    let handle = TerminalHandle {
        id: ID.into(),
        epoch: 1,
    };
    let (terminal, _) = access.attach(&handle, 0)?;
    let terminal = Arc::new(terminal);
    let mut watch = terminal.watch_output().await?;

    shell.write_all(b"echo")?;
    tokio::time::timeout(Duration::from_secs(1), watch.ready()).await?;
    assert!(matches!(
        terminal.output(0)?,
        TerminalOutput::Block(block) if block.offset == 0 && block.bytes == b"echo"
    ));
    assert!(matches!(terminal.output(4)?, TerminalOutput::Pending));
    let buffered = watch
        .buffered
        .as_ref()
        .ok_or_else(|| io::Error::other("missing buffered output watcher"))?;
    assert!(!buffered.has_changed()?);

    // The sweep may read the next bytes before the socket task is scheduled.
    // The ring notification must still wake the watcher.
    shell.write_all(b"!")?;
    access.broker.sweep();
    assert!(buffered.has_changed()?);
    tokio::time::timeout(Duration::from_secs(1), watch.ready()).await?;
    assert!(matches!(
        terminal.output(4)?,
        TerminalOutput::Block(block) if block.offset == 4 && block.bytes == b"!"
    ));
    Ok(())
}

#[test]
fn ring_eviction_reports_the_first_retained_application_byte() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    {
        let mut sessions = access
            .broker
            .sessions
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?;
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        for byte in 0..=16 {
            session.push_output(&vec![byte; MAX_TERMINAL_BLOCK_BYTES])?;
        }
        assert_eq!(
            session.output.len(),
            DEFAULT_LIMITS.output_buffer_bytes as usize
        );
    }
    let (writer, snapshot) = access.attach(
        &TerminalHandle {
            id: ID.into(),
            epoch: 1,
        },
        0,
    )?;
    let first_retained = MAX_TERMINAL_BLOCK_BYTES as u64;
    assert_eq!(snapshot.output_start, first_retained);
    assert!(
        matches!(writer.output(0)?, TerminalOutput::Gap { from: 0, to } if to == first_retained)
    );
    assert!(
        matches!(writer.output(first_retained)?, TerminalOutput::Block(block)
        if block.offset == first_retained && block.bytes == vec![1; MAX_TERMINAL_BLOCK_BYTES])
    );
    Ok(())
}

#[test]
fn revoked_revision_never_runs_the_commit_operation() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, grants) = fixture(dir.path())?;
    assert!(access.eligible());
    let observed = access.revision(PROFILE)?;
    grants.replace(2, vec![])?;
    assert!(!access.eligible());
    let issued = std::cell::Cell::new(false);
    let result = grants.commit_at_revision(
        &access.identity,
        PROFILE,
        observed,
        || true,
        || {
            issued.set(true);
            Ok(())
        },
    );
    assert_eq!(result, Err(Refusal::Denied));
    assert!(!issued.get());
    Ok(())
}

#[test]
fn terminal_socket_pool_is_reserved_only_by_eligible_bounded_devices() -> Test {
    let dir = tempfile::tempdir()?;
    let (phone, grants) = fixture(dir.path())?;
    let laptop = TerminalIdentity {
        device: DeviceId::try_from_str("laptop")?,
        ..phone.identity.clone()
    };
    let laptop = phone.broker.access(laptop, Arc::new(|| true))?;
    for _ in 0..TERMINAL_SOCKETS_PER_NODE {
        assert!(matches!(laptop.reserve_socket(), Err(Refusal::Denied)));
    }
    grants.replace(2, vec![grant(&phone.identity), grant(&laptop.identity)])?;
    let mut held = Vec::new();
    for _ in 0..TerminalService::SOCKETS_PER_DEVICE {
        held.push(phone.reserve_socket()?);
    }
    assert!(matches!(phone.reserve_socket(), Err(Refusal::Busy)));
    let _laptop_slot = laptop.reserve_socket()?;
    drop(held.pop());
    held.push(phone.reserve_socket()?);
    grants.replace(3, vec![grant(&laptop.identity)])?;
    assert!(matches!(phone.reserve_socket(), Err(Refusal::Denied)));
    Ok(())
}

#[test]
#[ignore = "requires root ownership for a real production grant file and its parents"]
fn file_grant_withdrawal_during_enrollment_check_fences_commit() -> Test {
    use std::sync::Barrier;

    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
    let path = dir.path().join("terminal-grants.json");
    let replacement = dir.path().join("replacement.json");
    let owner = owner()?;
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({"revision": 1, "grants": [grant(&owner)]}))?,
    )?;
    std::fs::write(&replacement, br#"{"revision":2,"grants":[]}"#)?;
    let grants = TerminalGrantTable::from_file(path.clone())?;
    let entered = Barrier::new(2);
    let published = Barrier::new(2);
    let committed = std::cell::Cell::new(false);
    let outcome = std::thread::scope(|scope| {
        let publish = scope.spawn(|| {
            entered.wait();
            let result = std::fs::rename(replacement, path);
            published.wait();
            result
        });
        let decision = grants.commit_at_revision(
            &owner,
            PROFILE,
            1,
            || {
                entered.wait();
                published.wait();
                true
            },
            || {
                committed.set(true);
                Ok(())
            },
        );
        publish
            .join()
            .map_err(|_| io::Error::other("grant publisher panicked"))??;
        Ok::<_, io::Error>(decision)
    })?;
    assert_eq!(outcome, Err(Refusal::Denied));
    assert!(!committed.get());
    Ok(())
}

#[test]
#[ignore = "requires root ownership for a real production grant file and its parents"]
fn same_revision_grant_file_replacement_cannot_authorize_commit() -> Test {
    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
    let path = dir.path().join("terminal-grants.json");
    let replacement = dir.path().join("replacement.json");
    let owner = owner()?;
    let data = serde_json::to_vec(&serde_json::json!({"revision": 1, "grants": [grant(&owner)]}))?;
    std::fs::write(&path, &data)?;
    std::fs::write(&replacement, &data)?;
    let grants = TerminalGrantTable::from_file(path.clone())?;
    assert_eq!(
        grants.commit_at_revision(&owner, PROFILE, 1, || true, || Ok(())),
        Ok(())
    );
    let replaced = std::cell::Cell::new(false);
    let committed = std::cell::Cell::new(false);
    let outcome = grants.commit_at_revision(
        &owner,
        PROFILE,
        1,
        || {
            replaced.set(std::fs::rename(replacement, path).is_ok());
            replaced.get()
        },
        || {
            committed.set(true);
            Ok(())
        },
    );
    assert!(replaced.get());
    assert_eq!(outcome, Err(Refusal::Denied));
    assert!(!committed.get());
    Ok(())
}

#[test]
fn owner_grant_replaced_during_final_registration_is_refused() -> Test {
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/root")?;
    let path = dir.path().join("grants.json");
    let replacement = dir.path().join("replacement.json");
    let owner = owner()?;
    let profile = "owner-root";
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({
            "execution_scope": "owner_host", "revision": 1,
            "grants": [{"identity": owner, "profile": profile, "expires_unix_secs": u64::MAX}],
        }))?,
    )?;
    std::fs::write(
        &replacement,
        br#"{"execution_scope":"owner_host","revision":2,"grants":[]}"#,
    )?;
    let grants = TerminalGrantTable::from_terminal_file(path.clone(), ExecutionScope::OwnerHost)?;
    let gate = OwnerExecutionGate::new(
        |decision| decision(),
        move |release| {
            std::fs::rename(&replacement, &path).map_err(|_| Refusal::Unavailable)?;
            release()
        },
    );
    let sent = std::cell::Cell::new(false);
    let result = grants.commit_owner_at_revision(
        &owner,
        profile,
        1,
        &gate,
        || true,
        || {
            sent.set(true);
            Ok(())
        },
    );
    assert_eq!(result, Err(Refusal::Denied));
    assert!(!sent.get());
    Ok(())
}

#[test]
fn idle_withdrawal_releases_capacity_and_a_stale_drop_preserves_the_replacement() -> Test {
    let dir = tempfile::tempdir()?;
    let (phone, grants) = fixture(dir.path())?;
    let broker = Arc::clone(&phone.broker);
    let identities: Vec<_> = (0..=8)
        .map(|index| {
            Ok(TerminalIdentity {
                device: DeviceId::try_from_str(&format!("device-{index}"))?,
                ..phone.identity.clone()
            })
        })
        .collect::<Result<_, Box<dyn std::error::Error>>>()?;
    grants.replace(2, identities.iter().map(grant).collect())?;
    let mut slots = Vec::new();
    for id in &identities[..8] {
        let device = broker.access(id.clone(), Arc::new(|| true))?;
        for _ in 0..TerminalService::SOCKETS_PER_DEVICE {
            slots.push(device.reserve_socket()?);
        }
    }
    let newcomer = broker.access(identities[8].clone(), Arc::new(|| true))?;
    assert!(matches!(newcomer.reserve_socket(), Err(Refusal::Busy)));
    grants.replace(3, vec![grant(&newcomer.identity)])?;
    for slot in slots {
        assert!(matches!(slot.revalidate(), Err(Refusal::Denied)));
    }
    let stale = newcomer.reserve_socket()?;
    broker
        .route_sockets
        .lock()
        .map_err(|_| io::Error::other("poisoned"))?
        .open
        .remove(&stale.id);
    let replacement = newcomer.reserve_socket()?;
    assert_ne!(stale.id, replacement.id);
    drop(stale);
    assert!(
        broker
            .route_sockets
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?
            .open
            .contains_key(&replacement.id)
    );
    Ok(())
}

#[test]
#[ignore = "requires root ownership for a real production grant file and its parents"]
fn grant_ancestor_exchange_fences_commit_and_increasing_leaf_publication_still_works() -> Test {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
    let live = dir.path().join("live");
    let other = dir.path().join("other");
    std::fs::create_dir(&live)?;
    std::fs::create_dir(&other)?;
    let path = live.join("grants.json");
    let owner = owner()?;
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({"revision": 1, "grants": [grant(&owner)]}))?,
    )?;
    std::fs::write(other.join("grants.json"), br#"{"revision":2,"grants":[]}"#)?;
    let grants = TerminalGrantTable::from_file(path.clone())?;
    let exchanged = std::cell::Cell::new(false);
    let committed = std::cell::Cell::new(false);
    let result = grants.commit_at_revision(
        &owner,
        PROFILE,
        1,
        || {
            let swap = || renameat_with(CWD, &live, CWD, &other, RenameFlags::EXCHANGE);
            let result = (|| {
                swap()?;
                let withdrawn = GrantPublication::read(&path);
                swap()?;
                Ok::<_, io::Error>(withdrawn?.policy.grants.is_empty())
            })();
            exchanged.set(result.is_ok_and(|withdrawn| withdrawn));
            exchanged.get()
        },
        || {
            committed.set(true);
            Ok(())
        },
    );
    assert!(exchanged.get());
    assert_eq!(result, Err(Refusal::Denied));
    assert!(!committed.get());

    let next = live.join("next.json");
    std::fs::write(
        &next,
        serde_json::to_vec(&serde_json::json!({"revision": 3, "grants": [grant(&owner)]}))?,
    )?;
    std::fs::rename(next, path)?;
    assert_eq!(
        grants.commit_at_revision(&owner, PROFILE, 3, || true, || Ok(())),
        Ok(())
    );
    Ok(())
}

#[test]
#[ignore = "requires root ownership for a real production grant file and its parents"]
fn grant_leaf_exchange_and_restore_cannot_authorize_commit() -> Test {
    use rustix::fs::{CWD, RenameFlags, renameat_with};

    let dir = tempfile::tempdir_in(env!("CARGO_MANIFEST_DIR"))?;
    let path = dir.path().join("live.json");
    let other = dir.path().join("other.json");
    let owner = owner()?;
    std::fs::write(
        &path,
        serde_json::to_vec(&serde_json::json!({"revision": 1, "grants": [grant(&owner)]}))?,
    )?;
    std::fs::write(&other, br#"{"revision":2,"grants":[]}"#)?;
    let grants = TerminalGrantTable::from_file(path.clone())?;
    let exchanged = std::cell::Cell::new(false);
    let committed = std::cell::Cell::new(false);
    let decision = grants.commit_at_revision(
        &owner,
        PROFILE,
        1,
        || {
            let swap = || renameat_with(CWD, &path, CWD, &other, RenameFlags::EXCHANGE);
            exchanged.set(swap().and_then(|_| swap()).is_ok());
            exchanged.get()
        },
        || {
            committed.set(true);
            Ok(())
        },
    );
    assert!(exchanged.get());
    assert_eq!(decision, Err(Refusal::Denied));
    assert!(!committed.get());
    Ok(())
}

#[test]
fn detached_terminal_expires_only_after_a_full_idle_hour() -> Test {
    let mut session = Session::new(record(owner()?), None, None, DEFAULT_LIMITS);
    let detached = session.timers.started;
    let hour = Duration::from_secs(60 * 60);
    session.timers.detached = Some(detached);
    let mut activity = tempfile::tempfile()?;
    activity.write_all(b"usage_usec 40\n")?;
    session.activity_file = Some(activity);
    session.cpu_usage = Some(40);

    assert!(!session.deadline_expired(detached + hour - Duration::from_secs(1)));
    assert!(session.deadline_expired(detached + hour));

    let file = session.activity_file.as_mut().expect("CPU sample");
    file.seek(SeekFrom::Start(0))?;
    file.write_all(b"usage_usec 51\n")?;
    session.sample_detached_activity(detached + hour);
    assert!(!session.deadline_expired(detached + hour));
    assert!(session.deadline_expired(detached + hour + hour));

    session.activity_file = None;
    session.sample_detached_activity(detached + hour + hour);
    assert!(session.cpu_usage.is_none());
    assert!(!session.deadline_expired(detached + hour + hour));
    let absolute = detached + Duration::from_secs(u64::from(DEFAULT_LIMITS.lifetime_secs));
    assert!(!session.deadline_expired(absolute - Duration::from_secs(1)));
    assert!(session.deadline_expired(absolute));
    Ok(())
}

#[test]
fn configured_limits_default_when_missing_and_refuse_values_outside_bounds() -> Test {
    let resolve = |limits: serde_json::Value| {
        serde_json::from_value::<ConfiguredLimits>(limits)
            .map_err(io::Error::from)
            .and_then(ConfiguredLimits::resolve)
    };
    assert_eq!(resolve(serde_json::json!({}))?, DEFAULT_LIMITS);
    assert_eq!(
        resolve(serde_json::json!({"idle_secs": 120}))?,
        TerminalLimits {
            idle_secs: 120,
            ..DEFAULT_LIMITS
        }
    );
    for (name, min, max) in [
        ("lifetime_secs", 60, 8 * 60 * 60),
        ("idle_secs", 60, 8 * 60 * 60),
        ("detached_grace_secs", 60, 8 * 60 * 60),
        ("sessions_per_device", 1, 8),
        ("sessions_per_node", 1, 8),
        ("output_buffer_bytes", 16 * 1024, 1024 * 1024),
    ] {
        for value in [min, max] {
            let limits = serde_json::to_value(resolve(serde_json::json!({ name: value }))?)?;
            assert_eq!(limits[name], value);
        }
        for value in [0, min - 1, max + 1] {
            let error = resolve(serde_json::json!({ name: value }))
                .expect_err("limit outside its bounds")
                .to_string();
            assert!(error.contains(name), "{error}");
            assert!(
                error.contains(&format!("between {min} and {max}")),
                "{error}"
            );
        }
        assert!(resolve(serde_json::json!({ name: -1 })).is_err());
    }
    // The block size is part of the wire contract, not an operator choice.
    assert!(resolve(serde_json::json!({"max_block_bytes": 1024})).is_err());
    Ok(())
}

#[test]
fn startup_file_limits_reach_the_service_and_invalid_ones_refuse_startup() -> Test {
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/root")?;
    let (config, _) = owner_host_files(dir.path())?;
    let mut file: serde_json::Value = serde_json::from_slice(&std::fs::read(&config)?)?;
    file["limits"] = serde_json::json!({"lifetime_secs": 28_801});
    std::fs::write(&config, serde_json::to_vec(&file)?)?;
    for refused in [
        TerminalService::from_file(&config).err(),
        TerminalService::inspect(&config).err(),
    ] {
        let error = refused.expect("refused startup file").to_string();
        assert!(error.contains("lifetime_secs"), "{error}");
    }

    file["limits"] = serde_json::json!({"lifetime_secs": 600, "sessions_per_node": 1});
    std::fs::write(&config, serde_json::to_vec(&file)?)?;
    let service = TerminalService::from_file(&config)?;
    assert_eq!(
        service.limits,
        TerminalLimits {
            lifetime_secs: 600,
            sessions_per_node: 1,
            ..DEFAULT_LIMITS
        }
    );
    Ok(())
}

#[test]
fn configured_session_quotas_bound_new_opens() -> Test {
    for (limits, expected) in [
        (DEFAULT_LIMITS, Refusal::Unavailable),
        (
            TerminalLimits {
                sessions_per_device: 1,
                ..DEFAULT_LIMITS
            },
            Refusal::Busy,
        ),
        (
            TerminalLimits {
                sessions_per_node: 1,
                ..DEFAULT_LIMITS
            },
            Refusal::Busy,
        ),
    ] {
        let dir = tempfile::tempdir()?;
        let (access, _) = fixture_with_limits(dir.path(), limits)?;
        access
            .broker
            .sessions
            .lock()
            .map_err(|_| io::Error::other("poisoned"))?
            .get_mut(ID)
            .ok_or(Refusal::NotFound)?
            .recovery_pending = true;
        // An admitted open gets as far as the fixture's absent launcher.
        let refused = access
            .open("2123456789abcdef0123456789abcdef", PROFILE, SIZE)
            .err();
        assert_eq!(refused, Some(expected));
    }
    Ok(())
}

#[test]
fn configured_timers_and_output_buffer_replace_the_defaults() -> Test {
    let limits = TerminalLimits {
        output_buffer_bytes: MAX_TERMINAL_BLOCK_BYTES as u32,
        detached_grace_secs: 90,
        idle_secs: 60,
        lifetime_secs: 120,
        ..DEFAULT_LIMITS
    };
    let mut session = Session::new(record(owner()?), None, None, limits);
    let started = session.timers.started;
    let after = |secs| started + Duration::from_secs(secs);
    assert!(!session.deadline_expired(after(59)));
    assert!(session.deadline_expired(after(60)));

    session.timers.detached = Some(started);
    session.cpu_usage = Some(40);
    assert!(!session.deadline_expired(after(89)));
    assert!(session.deadline_expired(after(90)));

    session.timers.activity = after(100);
    assert!(!session.deadline_expired(after(119)));
    assert!(session.deadline_expired(after(120)));

    // The smallest permitted ring still takes a full block in one piece.
    session.push_output(&[1])?;
    session.push_output(&[2; MAX_TERMINAL_BLOCK_BYTES])?;
    assert_eq!(session.output.len(), MAX_TERMINAL_BLOCK_BYTES);
    assert_eq!(session.snapshot().output_start, 1);
    Ok(())
}

const FOLDER: &str = "/srv/project";
const NEXT_REQUEST: &str = "2123456789abcdef0123456789abcdef";

#[test]
fn a_receipt_replays_only_with_its_exact_start_folder() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    // A receipt stored by a plain open stays valid, and only for plain opens.
    assert!(access.open(REQUEST, PROFILE, SIZE)?.0.is_none());
    assert_eq!(
        access.open_in(REQUEST, PROFILE, SIZE, FOLDER).err(),
        Some(Refusal::Invalid)
    );
    {
        let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
        let session = sessions.get_mut(ID).ok_or(Refusal::NotFound)?;
        session.record.request_digest = open_in_digest(PROFILE, SIZE, FOLDER);
        session.record.directory = Some(FOLDER.into());
    }
    let (writer, replayed) = access.open_in(REQUEST, PROFILE, SIZE, FOLDER)?;
    assert!(writer.is_none());
    assert_eq!(replayed.handle.id, ID);
    let taller = TerminalSize { rows: 25, cols: 80 };
    for refused in [
        access.open_in(REQUEST, PROFILE, SIZE, "/srv/other"),
        access.open_in(REQUEST, PROFILE, taller, FOLDER),
        access.open(REQUEST, PROFILE, SIZE),
    ] {
        assert_eq!(refused.err(), Some(Refusal::Invalid));
    }
    Ok(())
}

#[test]
fn a_record_names_its_start_folder_only_when_one_was_chosen() -> Test {
    let mut stored = record(owner()?);
    let ordinary = serde_json::to_value(&stored)?;
    assert!(ordinary.get("directory").is_none());
    let earlier: Record = serde_json::from_value(ordinary)?;
    assert_eq!(earlier.directory, None);

    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    stored.directory = Some(FOLDER.into());
    access.broker.state.put(ID, &stored)?;
    let loaded = access.broker.state.get::<Record>(ID)?;
    assert_eq!(
        loaded.and_then(|record| record.directory).as_deref(),
        Some(FOLDER)
    );
    Ok(())
}

#[test]
fn a_stored_invalid_start_folder_refuses_startup() -> Test {
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/root")?;
    let (config, _) = owner_host_files(dir.path())?;
    let mut stored = record(owner()?);
    stored.execution_scope = ExecutionScope::OwnerHost;
    stored.snapshot.profile = "owner-root".into();
    for (directory, accepted) in [("/srv/../etc", false), (FOLDER, true)] {
        stored.directory = Some(directory.into());
        // The journal is locked while open, so release it before the start.
        state::fixture(dir.path().join("journal"))?.put(ID, &stored)?;
        assert_eq!(TerminalService::from_file(&config).is_ok(), accepted);
    }
    Ok(())
}

#[test]
fn invalid_start_folders_are_refused_before_any_session_exists() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, _) = fixture(dir.path())?;
    let oversized = format!("/{}", "a".repeat(1024));
    for directory in [
        "",
        "srv",
        "/srv/../etc",
        "/srv/.",
        "/srv\n",
        oversized.as_str(),
    ] {
        assert_eq!(
            access.open_in(NEXT_REQUEST, PROFILE, SIZE, directory).err(),
            Some(Refusal::Invalid)
        );
    }
    let sessions = access.broker.sessions.lock().expect("terminal sessions");
    assert_eq!(sessions.len(), 1);
    Ok(())
}

#[test]
fn a_start_folder_never_replaces_the_grant_or_the_live_identity() -> Test {
    let dir = tempfile::tempdir()?;
    let (access, grants) = fixture(dir.path())?;
    let mut retired = access.clone();
    retired.current = Arc::new(|| false);
    assert_eq!(
        retired.open_in(NEXT_REQUEST, PROFILE, SIZE, FOLDER).err(),
        Some(Refusal::Denied)
    );
    grants.replace(2, vec![])?;
    assert_eq!(
        access.open_in(NEXT_REQUEST, PROFILE, SIZE, FOLDER).err(),
        Some(Refusal::Denied)
    );
    Ok(())
}

#[test]
fn a_device_holds_four_sessions_by_default() -> Test {
    for (live, expected) in [(3, Refusal::Unavailable), (4, Refusal::Busy)] {
        let dir = tempfile::tempdir()?;
        let (access, _) = fixture(dir.path())?;
        {
            let mut sessions = access.broker.sessions.lock().expect("terminal sessions");
            sessions.clear();
            for index in 0..live {
                let id = format!("{index:032x}");
                let mut stored = record(owner()?);
                stored.snapshot.handle.id = id.clone();
                stored.snapshot.open_request_id = id.clone();
                let mut session = Session::new(stored, None, None, DEFAULT_LIMITS);
                session.recovery_pending = true;
                sessions.insert(id, session);
            }
        }
        // An admitted open gets as far as the fixture's absent launcher.
        for refused in [
            access.open(NEXT_REQUEST, PROFILE, SIZE),
            access.open_in(NEXT_REQUEST, PROFILE, SIZE, FOLDER),
        ] {
            assert_eq!(refused.err(), Some(expected));
        }
        let sessions = access.broker.sessions.lock().expect("terminal sessions");
        assert_eq!(sessions.len(), live);
    }
    Ok(())
}

#[test]
fn a_definite_folder_refusal_leaves_no_session_and_frees_the_request_id() -> Test {
    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/root")?;
    let (config, grants) = owner_host_files(dir.path())?;
    let owner = owner()?;
    let next = dir.path().join("grants.next");
    std::fs::write(
        &next,
        serde_json::to_vec(&serde_json::json!({
            "execution_scope": "owner_host", "revision": 2,
            "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": u64::MAX}],
        }))?,
    )?;
    std::fs::rename(next, &grants)?;
    let service = TerminalService::from_file(&config)?;
    let gate = OwnerExecutionGate::new(|decision| decision(), |release| release());
    let access = service.access_with_owner_gate(owner, Arc::new(|| true), Arc::new(gate))?;

    let socket = dir.path().join("launcher.sock");
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let launcher = std::thread::spawn(move || -> io::Result<()> {
        for answer in [local::FAILED, local::DIRECTORY_REFUSED] {
            let (mut probe, _) = listener.accept()?;
            probe.read_exact(&mut [0])?;
            let mut ready = vec![local::READY];
            ready.extend_from_slice(&[1; 32]);
            probe.write_all(&ready)?;
            let (mut lease, _) = listener.accept()?;
            let mut header = [0; 33];
            lease.read_exact(&mut header)?;
            assert_eq!(header[0], local::PREPARE_IN);
            if answer == local::DIRECTORY_REFUSED {
                lease.write_all(&[local::READY])?;
                lease.read_exact(&mut [0; 4])?;
                assert_eq!(local::receive_directory(&lease)?, Path::new(FOLDER));
            }
            lease.write_all(&[answer])?;
        }
        Ok(())
    });
    for expected in [Refusal::UpdateRequired, Refusal::DirectoryUnavailable] {
        // The second attempt uses the same request ID again.
        assert_eq!(
            access
                .open_in(NEXT_REQUEST, "owner-root", SIZE, FOLDER)
                .err(),
            Some(expected)
        );
        assert!(
            service
                .sessions
                .lock()
                .expect("terminal sessions")
                .is_empty()
        );
        assert!(service.state.recover::<Record>()?.is_empty());
    }
    launcher.join().expect("launcher fixture")?;
    Ok(())
}
