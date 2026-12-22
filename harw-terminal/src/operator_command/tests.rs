use super::*;
use std::os::unix::fs::PermissionsExt as _;

fn owner(device: &str, key: u8) -> TerminalIdentity {
    TerminalIdentity {
        tenant: harw_types::TenantId::try_from_str("tenant").expect("fixture tenant"),
        device: harw_types::DeviceId::try_from_str(device).expect("fixture device"),
        peer_node: NodeId::try_from_str("device-node").expect("fixture enrolled node"),
        key_fingerprint: [key; 32],
        node: NodeId::try_from_str("target-node").expect("fixture target node"),
    }
}

fn receipt() -> Receipt {
    Receipt {
        request_id: "abcdefabcdefabcdefabcdefabcdefab".into(),
        digest: [9; 32],
    }
}

#[test]
fn journal_scope_excludes_digest_but_binds_identity() -> io::Result<()> {
    let original = receipt();
    let changed = Receipt {
        digest: [3; 32],
        ..original.clone()
    };
    assert_eq!(
        record_key(&owner("one", 1), &original)?,
        record_key(&owner("one", 1), &changed)?
    );
    assert_ne!(
        record_key(&owner("one", 1), &original)?,
        record_key(&owner("one", 2), &original)?
    );
    assert_ne!(
        record_key(&owner("one", 1), &original)?,
        record_key(&owner("two", 1), &original)?
    );
    Ok(())
}

#[test]
fn output_offsets_preserve_each_channel_and_capture_is_bounded() {
    let mut buffer = Capture::default();
    buffer.push(Channel::Stdout, &[7; MAX_OUTPUT_BYTES]);
    buffer.push(Channel::Stdout, b"overflow");
    buffer.push(Channel::Stderr, b"error");
    let final_stdout = buffer
        .block(Channel::Stdout, MAX_OUTPUT_BYTES as u64 - 2)
        .expect("retained bytes");
    assert_eq!(final_stdout.offset, MAX_OUTPUT_BYTES as u64 - 2);
    assert_eq!(final_stdout.bytes, &[7; 2]);
    assert_eq!(
        buffer
            .block(Channel::Stderr, 0)
            .expect("independent stream")
            .bytes,
        b"error"
    );
    assert!(buffer.stdout_truncated);
    assert!(!buffer.stderr_truncated);
}

struct Gateway {
    service: Arc<OperatorCommandService>,
    owner: TerminalIdentity,
    dir: tempfile::TempDir,
}

impl Gateway {
    fn new() -> io::Result<Self> {
        let owner = owner("operator-device", 4);
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let journal = state::fixture(dir.path().into())?;
        let profile = Profile {
            execution_scope: ExecutionScope::Isolated,
            info: ProfileInfo {
                id: "maintenance".into(),
                account: "harw_command".into(),
                cwd: "diagnostics".into(),
                argv: vec!["/usr/bin/printf".into(), "%s".into(), "result".into()],
            },
            launcher_uid: 4444,
            socket: dir.path().join("absent-launcher.sock"),
            custody: Some([7; 32]),
        };
        let grants = TerminalGrantTable::new(1, vec![Self::grant(&owner)])?;
        let service = Arc::new(OperatorCommandService {
            execution_scope: ExecutionScope::Isolated,
            boot: None,
            node: owner.node.clone(),
            profiles: BTreeMap::from([(profile.info.id.clone(), profile)]),
            grants,
            expressions: None,
            journal,
            journal_unavailable: AtomicBool::new(false),
            table: Mutex::new(Table::default()),
        });
        Ok(Self {
            service,
            owner,
            dir,
        })
    }

    fn access(&self) -> Result<OperatorCommandAccess, Refusal> {
        self.access_with(Arc::new(|| true))
    }

    fn access_with(
        &self,
        current: Arc<dyn Fn() -> bool + Send + Sync>,
    ) -> Result<OperatorCommandAccess, Refusal> {
        self.service.admit(
            OperatorCommandIdentity {
                tenant: self.owner.tenant.clone(),
                device: self.owner.device.clone(),
                peer_node: self.owner.peer_node.clone(),
                key_fingerprint: self.owner.key_fingerprint,
                node: self.owner.node.clone(),
            },
            current,
        )
    }

    fn specification(&self) -> CommandSpec {
        let info = &self.service.profiles["maintenance"].info;
        CommandSpec {
            node: self.owner.node.clone(),
            profile: info.id.clone(),
            cwd: info.cwd.clone(),
            argv: info.argv.clone(),
        }
    }

    fn grant(owner: &TerminalIdentity) -> crate::TerminalGrant {
        crate::TerminalGrant {
            identity: owner.clone(),
            profile: "maintenance".into(),
            expires_unix_secs: u64::MAX,
        }
    }

    fn seed_pending(&self, receipt: Receipt) -> io::Result<(String, Arc<OperatorCommandRun>)> {
        let key = record_key(&self.owner, &receipt)?;
        let record = Record {
            owner: self.owner.clone(),
            revision: 1,
            recovery: None,
            mode: Mode::Argv,
            status: CommandStatus {
                receipt,
                profile: "maintenance".into(),
                cwd: "diagnostics".into(),
                state: CommandState::Pending,
                exit_code: None,
                signal: None,
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_truncated: false,
                stderr_truncated: false,
            },
        };
        self.service.journal.put(&key, &record)?;
        let run = Arc::new(OperatorCommandRun {
            device: self.owner.device.clone(),
            inner: Mutex::new(RunData {
                record,
                stop: None,
                capture: Capture::default(),
            }),
        });
        Ok((key, run))
    }
}

fn command_receipt(spec: &CommandSpec) -> Receipt {
    Receipt {
        digest: spec.digest().expect("valid fixture spec"),
        ..receipt()
    }
}

#[test]
fn full_receipt_journal_retains_originals_and_refuses_new_work_after_restart() -> io::Result<()> {
    use std::io::Write as _;
    use std::os::unix::fs::OpenOptionsExt as _;

    let gateway = Gateway::new()?;
    let access = gateway.access().expect("fixture authorization");
    let spec = gateway.specification();
    let first = command_receipt(&spec);
    let (key, _) = gateway.seed_pending(first.clone())?;
    let journal = &gateway.service.journal;
    let mut row = journal.get::<Record>(&key)?.expect("seeded receipt");
    row.status.state = CommandState::Exited;
    row.status.exit_code = Some(0);
    // Seed independent completed receipts without thousands of journal
    // syncs. Recovery itself must handle the actual number of distinct files.
    let seed = |index: usize| -> io::Result<()> {
        let mut item = row.clone();
        item.status.receipt.request_id = format!("{index:032x}");
        let key = record_key(&gateway.owner, &item.status.receipt)?;
        let path = gateway.dir.path().join(format!("{key}.json"));
        let mut file = std::fs::OpenOptions::new()
            .mode(0o600)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.write_all(&serde_json::to_vec(&item)?)
    };
    for index in 1..MAX_RECEIPTS {
        seed(index)?;
    }
    let reopen = || recover(journal, &gateway.service.profiles, &gateway.owner.node);
    {
        let mut table = gateway.service.table.lock().expect("fixture table");
        table.receipts = reopen()?;
        assert_eq!(table.receipts, MAX_RECEIPTS);
        assert_eq!(
            table.check_capacity(&gateway.owner.device),
            Err(Refusal::Busy)
        );
    }
    let retry = access
        .submit(spec, first.clone())
        .expect("original receipt");
    assert!(retry.run.is_none());
    assert_eq!(retry.status.state, CommandState::OutcomeUnknown);
    assert_eq!(journal.record_count()?, MAX_RECEIPTS);
    seed(MAX_RECEIPTS)?;
    assert!(reopen().is_err());
    assert_eq!(journal.record_count()?, MAX_RECEIPTS + 1);
    assert_eq!(
        access.status(&first).expect("retained receipt"),
        retry.status
    );
    Ok(())
}

#[test]
fn matching_retry_only_returns_durable_receipt_after_lost_ack_and_restart() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let access = gateway.access().expect("fixture authorization");
    let spec = gateway.specification();
    let receipt = command_receipt(&spec);
    gateway.seed_pending(receipt.clone())?;
    // Gateway loss after the reservation is durable but before a reply.
    let count = recover(
        &gateway.service.journal,
        &gateway.service.profiles,
        &gateway.owner.node,
    )?;
    assert_eq!(count, 1);
    let old = access
        .submit(spec.clone(), receipt.clone())
        .expect("receipt lookup by duplicate request");
    assert!(old.run.is_none());
    assert_eq!(old.status.state, CommandState::OutcomeUnknown);
    let mut conflicting = spec;
    conflicting.argv[2] = "different".into();
    assert!(matches!(
        access.submit(conflicting.clone(), command_receipt(&conflicting)),
        Err(Refusal::Conflict)
    ));
    assert_eq!(
        access.status(&receipt).expect("durable original result"),
        old.status
    );
    assert_eq!(gateway.service.journal.record_count()?, 1);
    assert!(
        gateway
            .service
            .table
            .lock()
            .map_err(|_| io::Error::other("fixture state unavailable"))?
            .active
            .is_empty()
    );
    Ok(())
}

#[test]
fn changed_selection_cannot_reserve_or_execute() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let access = gateway.access().expect("fixture authorization");
    let spec = gateway.specification();
    let different_cwd = CommandSpec {
        cwd: "other".into(),
        ..spec.clone()
    };
    let different_target = CommandSpec {
        node: NodeId::try_from_str("other-node").expect("valid fixture node"),
        ..spec.clone()
    };
    let different_profile = CommandSpec {
        profile: "other".into(),
        ..spec.clone()
    };
    for (input, refusal) in [
        (different_cwd, Refusal::Denied),
        (different_target, Refusal::Invalid),
        (different_profile, Refusal::Denied),
    ] {
        assert!(
            matches!(access.submit(input.clone(), command_receipt(&input)), Err(actual) if actual == refusal)
        );
    }
    assert!(matches!(
        access.submit(spec, receipt()),
        Err(Refusal::Invalid)
    ));
    assert_eq!(gateway.service.journal.record_count()?, 0);
    Ok(())
}

#[test]
fn cancellation_and_revised_grants_stop_pending_work_before_any_launcher_contact() -> io::Result<()>
{
    let gateway = Gateway::new()?;
    let access = gateway.access().expect("fixture authorization");
    let receipt = command_receipt(&gateway.specification());
    let (key, run) = gateway.seed_pending(receipt.clone())?;
    let profile = &gateway.service.profiles["maintenance"];
    gateway
        .service
        .table
        .lock()
        .map_err(|_| io::Error::other("fixture state unavailable"))?
        .active
        .insert(key.clone(), Arc::clone(&run));
    let status = access.cancel(&receipt).expect("cancel exact receipt");
    assert_eq!(status.state, CommandState::Cancelling);
    let persisted = gateway
        .service
        .journal
        .get::<Record>(&key)?
        .expect("durable cancel request");
    assert_eq!(persisted.status.state, CommandState::Cancelling);
    assert_eq!(
        access.authority.execute_inner(&key, &run, profile, 1).0,
        CommandState::Cancelled
    );
    gateway
        .service
        .grants
        .replace(2, vec![Gateway::grant(&gateway.owner)])?;
    assert_eq!(
        access.authority.execute_inner(&key, &run, profile, 1).0,
        CommandState::Revoked
    );
    assert!(matches!(access.status(&receipt), Err(Refusal::Denied)));
    Ok(())
}

#[test]
fn revocation_and_cancellation_fence_the_final_exec_release() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let access = gateway.access().expect("fixture authorization");
    let (_, run) = gateway.seed_pending(command_receipt(&gateway.specification()))?;
    let profile = &gateway.service.profiles["maintenance"];
    use std::{io::Write as _, os::unix::net::UnixStream};
    let (writer, mut launcher) = UnixStream::pair()?;
    launcher.set_nonblocking(true)?;
    let stage = || (&writer).write_all(&[local::COMMIT]);
    let release = || (&writer).write_all(&[local::RELEASE]);
    assert_eq!(
        access
            .authority
            .authorize_gate(&run, profile, 1, false, stage),
        Ok(())
    );
    let mut decision = [0];
    launcher.read_exact(&mut decision)?;
    assert_eq!(decision, [local::COMMIT]);
    let mut withdrawn = access.authority.clone();
    for (epoch, policy, lifetime) in [(false, true, 60), (true, false, 60), (true, true, 0)] {
        withdrawn.fleet_release = Some(harw_protocol::fleet_process::ProcessRelease {
            preflight: Arc::new(move || epoch),
            local: Arc::new(move || policy),
            deadline: std::time::Instant::now() + std::time::Duration::from_secs(lifetime),
        });
        assert_eq!(
            withdrawn.authorize_gate(&run, profile, 1, true, release),
            Err(Refusal::Denied)
        );
    }
    run.inner
        .lock()
        .map_err(|_| io::Error::other("fixture state unavailable"))?
        .stop = Some(CommandState::Cancelled);
    assert_eq!(
        access
            .authority
            .authorize_gate(&run, profile, 1, true, release),
        Err(Refusal::Busy)
    );
    run.inner
        .lock()
        .map_err(|_| io::Error::other("fixture state unavailable"))?
        .stop = None;
    gateway
        .service
        .grants
        .replace(2, vec![Gateway::grant(&gateway.owner)])?;
    assert_eq!(
        access
            .authority
            .authorize_gate(&run, profile, 1, true, release),
        Err(Refusal::Denied)
    );
    assert_eq!(
        launcher
            .read(&mut decision)
            .expect_err("no RELEASE was sent")
            .kind(),
        io::ErrorKind::WouldBlock
    );
    Ok(())
}

#[test]
fn a_separately_granted_identity_cannot_observe_the_original_live_run() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let other = owner("other-device", 8);
    gateway.service.grants.replace(
        2,
        vec![Gateway::grant(&gateway.owner), Gateway::grant(&other)],
    )?;
    let access = gateway
        .service
        .admit(
            OperatorCommandIdentity {
                tenant: other.tenant,
                device: other.device,
                peer_node: other.peer_node,
                key_fingerprint: other.key_fingerprint,
                node: other.node,
            },
            Arc::new(|| true),
        )
        .expect("other identity has its own grant");
    let receipt = command_receipt(&gateway.specification());
    let (_, run) = gateway.seed_pending(receipt.clone())?;
    run.inner
        .lock()
        .map_err(|_| io::Error::other("fixture state unavailable"))?
        .record
        .revision = 2;
    assert!(matches!(access.progress(&run, 0, 0), Err(Refusal::Denied)));
    assert!(matches!(access.status(&receipt), Err(Refusal::NotFound)));
    Ok(())
}

fn seed_owned_recovery(gateway: &Gateway) -> io::Result<String> {
    let (key, run) = gateway.seed_pending(command_receipt(&gateway.specification()))?;
    let mut data = run
        .inner
        .lock()
        .map_err(|_| io::Error::other("fixture lock"))?;
    data.record.recovery = Some(Recovery {
        boot: None,
        profile: gateway.service.profiles["maintenance"]
            .fingerprint()
            .map_err(|_| io::Error::other("fixture profile"))?,
        custody: [7; 32],
        id: "1234567890abcdef1234567890abcdef".into(),
    });
    gateway.service.journal.put(&key, &data.record)?;
    Ok(key)
}

#[test]
fn unavailable_launcher_cannot_establish_recovery_readiness() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let key = seed_owned_recovery(&gateway)?;
    assert!(
        recover(
            &gateway.service.journal,
            &gateway.service.profiles,
            &gateway.owner.node
        )
        .is_err()
    );
    let record: Record = gateway
        .service
        .journal
        .get(&key)?
        .expect("retained receipt");
    assert!(
        record.recovery.is_some(),
        "uncertain owned process must retain cleanup authority"
    );
    assert_eq!(record.status.state, CommandState::OutcomeUnknown);
    Ok(())
}

#[test]
fn removing_profile_cannot_hide_an_owned_recovery() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let key = seed_owned_recovery(&gateway)?;
    assert!(
        recover(
            &gateway.service.journal,
            &BTreeMap::new(),
            &gateway.owner.node
        )
        .is_err()
    );
    let record: Record = gateway
        .service
        .journal
        .get(&key)?
        .expect("retained receipt");
    assert!(record.recovery.is_some());
    Ok(())
}

#[test]
fn recovery_visits_every_owned_lease_and_preserves_only_unconfirmed_custody() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let profile = &gateway.service.profiles["maintenance"];
    let mut keys = Vec::new();
    // Historical/restart records are not bounded by the current concurrency
    // limit. Each must still be reconciled, including after an earlier failure.
    for index in 1..=MAX_JOBS + 1 {
        let receipt = Receipt {
            request_id: format!("{index:032x}"),
            digest: command_receipt(&gateway.specification()).digest,
        };
        let (key, run) = gateway.seed_pending(receipt)?;
        let mut data = run
            .inner
            .lock()
            .map_err(|_| io::Error::other("fixture lock"))?;
        data.record.recovery = Some(Recovery {
            boot: None,
            profile: profile
                .fingerprint()
                .map_err(|_| io::Error::other("fixture profile"))?,
            custody: [7; 32],
            id: format!("{index:032x}"),
        });
        gateway.service.journal.put(&key, &data.record)?;
        keys.push(key);
    }
    let failed = format!("{:032x}", 1);
    let mut visited = BTreeSet::new();
    let result = recover_with(
        &gateway.service.journal,
        &gateway.service.profiles,
        &gateway.owner.node,
        |_, lease| {
            visited.insert(lease.id.clone());
            lease.id != failed
        },
    );
    assert!(result.is_err());
    assert_eq!(visited.len(), MAX_JOBS + 1);
    let mut pending = 0;
    for key in keys {
        let record: Record = gateway
            .service
            .journal
            .get(&key)?
            .expect("receipt retained");
        assert_eq!(record.status.state, CommandState::OutcomeUnknown);
        pending += usize::from(record.recovery.is_some());
    }
    assert_eq!(pending, 1);
    Ok(())
}

#[test]
fn malformed_record_does_not_skip_other_owned_cleanup() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let key = seed_owned_recovery(&gateway)?;
    gateway.service.journal.put(
        "ffffffffffffffffffffffffffffffff",
        &serde_json::json!({"invalid_record": true}),
    )?;
    let mut visited = false;
    assert!(
        recover_with(
            &gateway.service.journal,
            &gateway.service.profiles,
            &gateway.owner.node,
            |_, _| {
                visited = true;
                true
            },
        )
        .is_err()
    );
    assert!(visited);
    let record: Record = gateway
        .service
        .journal
        .get(&key)?
        .expect("receipt retained");
    assert!(record.recovery.is_none());
    Ok(())
}

#[test]
fn live_quota_waits_for_exact_launcher_cleanup_without_claiming_no_effect() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let key = seed_owned_recovery(&gateway)?;
    let record: Record = gateway.service.journal.get(&key)?.expect("pending receipt");
    let run = Arc::new(OperatorCommandRun {
        device: gateway.owner.device.clone(),
        inner: Mutex::new(RunData {
            record,
            stop: None,
            capture: Capture::default(),
        }),
    });
    gateway
        .service
        .table
        .lock()
        .map_err(|_| io::Error::other("fixture lock"))?
        .active
        .insert(key.clone(), Arc::clone(&run));
    let access = gateway.access().expect("fixture authorization");
    let profile = &gateway.service.profiles["maintenance"];
    access
        .authority
        .finish(&key, &run, CommandState::OutcomeUnknown, None, false);
    assert!(!access.authority.retire_cleaned_with(&key, &run, |_| false));
    assert_eq!(
        gateway
            .service
            .table
            .lock()
            .map_err(|_| io::Error::other("fixture lock"))?
            .active
            .len(),
        1
    );
    // Inject only the trusted launcher's cleanup decision. This fixture
    // exercises the actual durable quota/outcome owner, not kernel cleanup.
    let mut acknowledgements = 0;
    assert!(
        access
            .authority
            .retire_cleaned_with(&key, &run, |recovery| {
                assert_eq!(
                    recovery.profile,
                    profile.fingerprint().expect("fixture profile")
                );
                assert_eq!(recovery.custody, [7; 32]);
                assert_eq!(recovery.id, "1234567890abcdef1234567890abcdef");
                acknowledgements += 1;
                true
            })
    );
    assert_eq!(acknowledgements, 1);
    assert!(
        gateway
            .service
            .table
            .lock()
            .map_err(|_| io::Error::other("fixture lock"))?
            .active
            .is_empty()
    );
    let record: Record = gateway
        .service
        .journal
        .get(&key)?
        .expect("uncertain receipt retained");
    assert_eq!(record.status.state, CommandState::OutcomeUnknown);
    assert!(record.recovery.is_none());
    Ok(())
}

#[test]
fn detached_command_authority_retains_no_socket_admission_permit() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let access = gateway.access().expect("fixture authorization");
    let lease_authority = access.authority.clone();
    assert_eq!(
        gateway
            .service
            .table
            .lock()
            .map_err(|_| io::Error::other("fixture lock"))?
            .sockets
            .values()
            .sum::<usize>(),
        1
    );
    drop(access);
    assert!(
        gateway
            .service
            .table
            .lock()
            .map_err(|_| io::Error::other("fixture lock"))?
            .sockets
            .is_empty()
    );
    assert_eq!(lease_authority.revision("maintenance"), Ok(1));
    Ok(())
}

#[test]
fn known_command_metadata_and_cancel_recheck_revocation_after_waiting_for_the_run_lock()
-> io::Result<()> {
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    for operation in ["status", "cancel", "duplicate"] {
        let gateway = Gateway::new()?;
        let specification = gateway.specification();
        let receipt = command_receipt(&specification);
        let (key, run) = gateway.seed_pending(receipt.clone())?;
        gateway
            .service
            .table
            .lock()
            .map_err(|_| io::Error::other("fixture state unavailable"))?
            .active
            .insert(key.clone(), Arc::clone(&run));
        let locked = run
            .inner
            .lock()
            .map_err(|_| io::Error::other("fixture state unavailable"))?;
        let authorized = Arc::new(AtomicBool::new(true));
        let remaining_checks = Arc::new(AtomicUsize::new(0));
        let (ready, waiting) = mpsc::channel();
        let access = gateway
            .access_with(Arc::new({
                let authorized = Arc::clone(&authorized);
                let remaining_checks = Arc::clone(&remaining_checks);
                move || {
                    let current = authorized.load(Ordering::Acquire);
                    if remaining_checks.fetch_update(
                        Ordering::AcqRel,
                        Ordering::Acquire,
                        |checks| checks.checked_sub(1),
                    ) == Ok(1)
                    {
                        let _ = ready.send(());
                    }
                    current
                }
            }))
            .expect("initially authorized");
        // Submit checks the spec first and checks the existing record before blocking.
        remaining_checks.store(
            if operation == "duplicate" { 2 } else { 1 },
            Ordering::Release,
        );
        let lookup = std::thread::spawn(move || match operation {
            "status" => access.status(&receipt),
            "cancel" => access.cancel(&receipt),
            _ => access
                .submit(specification, receipt)
                .map(|result| result.status),
        });
        let observed = waiting.recv_timeout(Duration::from_secs(2));
        authorized.store(false, Ordering::Release);
        drop(locked);
        observed.expect("operation reached its pre-lock authorizer");
        assert_eq!(
            lookup.join().expect("lookup completed"),
            Err(Refusal::Denied),
            "{operation}"
        );
        let data = run
            .inner
            .lock()
            .map_err(|_| io::Error::other("fixture state unavailable"))?;
        assert_eq!(data.stop, None);
        assert_eq!(
            gateway
                .service
                .journal
                .get::<Record>(&key)?
                .expect("durable original record")
                .status
                .state,
            CommandState::Pending
        );
    }
    Ok(())
}

#[test]
fn inspection_keeps_readiness_grants_and_unknown_apart_without_the_state_lock() -> io::Result<()> {
    use std::io::Write as _;

    if !rustix::process::geteuid().is_root() {
        return Ok(());
    }
    let dir = tempfile::tempdir_in("/root")?;
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
    let journal = dir.path().join("journal");
    std::fs::create_dir(&journal)?;
    std::fs::set_permissions(&journal, std::fs::Permissions::from_mode(0o700))?;
    let grants = dir.path().join("grants.json");
    let publish = |policy: serde_json::Value| -> io::Result<()> {
        let next = dir.path().join("grants.next");
        std::fs::write(&next, serde_json::to_vec(&policy)?)?;
        std::fs::rename(next, &grants)
    };
    publish(serde_json::json!({
        "capability": "operator_command", "execution_scope": "owner_host",
        "revision": 1, "grants": [],
    }))?;
    let owner = owner("operator-device", 4);
    let pinned = [7_u8; 32];
    let socket = dir.path().join("launcher.sock");
    let config = dir.path().join("config.json");
    std::fs::write(
        &config,
        serde_json::to_vec(&serde_json::json!({
            "node": owner.node,
            "execution_scope": "owner_host",
            "state_dir": journal,
            "state_dir_identity": TerminalDirectoryIdentity::from_fd(File::open(&journal)?)?,
            "grant_file": grants,
            "profiles": [{
                "info": {
                    "id": "owner-root",
                    "account": "root",
                    "cwd": "/root",
                    "argv": ["/usr/bin/printf", "%s", "result"],
                },
                "launcher_uid": 0,
                "socket": socket,
                "custody": pinned,
            }],
        }))?,
    )?;
    let expect = |ready_profiles, granted_profiles| LauncherInspection {
        profiles: 1,
        ready_profiles,
        granted_profiles,
    };
    assert_eq!(
        OperatorCommandService::inspect(&config)?,
        expect(0, Some(0))
    );
    // Not even the lock file appears in the state directory.
    assert_eq!(std::fs::read_dir(&journal)?.count(), 0);

    let service = OperatorCommandService::from_file(&config)?;
    publish(serde_json::json!({
        "capability": "operator_command", "execution_scope": "owner_host", "revision": 2,
        "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": u64::MAX}],
    }))?;
    let listener = std::os::unix::net::UnixListener::bind(&socket)?;
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o600))?;
    let launcher = std::thread::spawn(move || -> io::Result<()> {
        // Only the pinned custody counts as this profile's ready launcher.
        for custody in [[8; 32], pinned] {
            let (mut stream, _) = listener.accept()?;
            let mut request = [0; 36];
            stream.read_exact(&mut request)?;
            assert_eq!(&request[..3], local::MAGIC);
            assert_eq!(request[3], local::PROBE);
            stream.write_all(&[local::READY])?;
            stream.write_all(&custody)?;
        }
        Ok(())
    });
    assert_eq!(
        OperatorCommandService::inspect(&config)?,
        expect(0, Some(1))
    );
    assert_eq!(
        OperatorCommandService::inspect(&config)?,
        expect(1, Some(1))
    );
    launcher.join().expect("launcher fixture")?;
    drop(service);

    publish(serde_json::json!({
        "capability": "operator_command", "execution_scope": "owner_host", "revision": 3,
        "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": 1}],
    }))?;
    assert_eq!(
        OperatorCommandService::inspect(&config)?,
        expect(0, Some(0))
    );
    // Terminal grants never count as command grants.
    publish(serde_json::json!({
        "execution_scope": "owner_host", "revision": 4,
        "grants": [{"identity": owner, "profile": "owner-root", "expires_unix_secs": u64::MAX}],
    }))?;
    assert_eq!(OperatorCommandService::inspect(&config)?, expect(0, None));
    std::fs::remove_file(&grants)?;
    assert_eq!(OperatorCommandService::inspect(&config)?, expect(0, None));

    let mut isolated: serde_json::Value = serde_json::from_slice(&std::fs::read(&config)?)?;
    isolated["execution_scope"] = "isolated".into();
    std::fs::write(&config, serde_json::to_vec(&isolated)?)?;
    assert!(OperatorCommandService::inspect(&config).is_err());
    Ok(())
}

#[test]
fn command_profiles_require_distinct_launcher_accounts_even_with_distinct_sockets() -> io::Result<()>
{
    let gateway = Gateway::new()?;
    let original = gateway.service.profiles["maintenance"].clone();
    let mut other = original.clone();
    other.info.id = "another".into();
    other.info.account = "some_other_account_label".into();
    other.socket = other.socket.with_file_name("another-launcher.sock");
    assert!(
        indexed_profiles(
            vec![original.clone(), other.clone()],
            5555,
            ExecutionScope::Isolated
        )
        .is_err()
    );
    other.launcher_uid += 1;
    assert_eq!(
        indexed_profiles(vec![original, other], 5555, ExecutionScope::Isolated)?.len(),
        2
    );
    Ok(())
}

fn completion_after_nominal_runtime(
    cause: local::CompletionCause,
    outcome: ExitOutcome,
    requested_stop: Option<CommandState>,
) -> io::Result<(CommandStatus, bool)> {
    let gateway = Gateway::new()?;
    let receipt = command_receipt(&gateway.specification());
    let (key, run) = gateway.seed_pending(receipt.clone())?;
    let (lease, mut launcher) = local::Lease::completion_fixture()?;
    // The launcher has an exit to report. Its pipe writers are gone, but
    // exact cleanup proof has not reached the broker yet.
    let nominal_end = Instant::now();
    let confirmation_deadline = nominal_end + CLEANUP_GRACE;
    let (reached, entered) = std::sync::mpsc::channel();
    let armed = Arc::new(AtomicBool::new(false));
    let access = gateway
        .access_with(Arc::new({
            let armed = Arc::clone(&armed);
            move || {
                if armed.swap(false, Ordering::AcqRel) {
                    let _ = reached.send(());
                }
                true
            }
        }))
        .expect("valid gateway access");
    {
        let mut data = run
            .inner
            .lock()
            .map_err(|_| io::Error::other("fixture run state"))?;
        data.record.status.state = CommandState::Running;
        data.stop = requested_stop;
    }
    armed.store(true, Ordering::Release);
    std::thread::scope(|scope| {
        let task = scope.spawn(|| {
            let profile = &gateway.service.profiles["maintenance"];
            let (state, exit) = access
                .authority
                .await_completion(&run, profile, 1, lease, confirmation_deadline)
                .expect("launcher confirmed cleanup");
            access.authority.finish(&key, &run, state, Some(exit), true);
            access.status(&receipt).expect("durable command outcome")
        });
        entered
            .recv_timeout(Duration::from_secs(2))
            .map_err(io::Error::other)?;
        assert!(Instant::now() >= nominal_end);
        local::send_completion(&launcher, cause, outcome)?;
        let status = task.join().expect("completion fixture finished");
        let mut input = [0];
        let stopped = launcher.read(&mut input)? == 1;
        if stopped {
            assert_eq!(input, [local::STOP]);
        }
        Ok((status, stopped))
    })
}

#[test]
fn natural_exit_keeps_success_when_cleanup_outlasts_nominal_runtime() -> io::Result<()> {
    let (status, stopped) = completion_after_nominal_runtime(
        local::CompletionCause::Observed,
        ExitOutcome::Exited(0),
        None,
    )?;
    assert_eq!(status.state, CommandState::Exited);
    assert_eq!(status.exit_code, Some(0));
    assert!(!stopped, "gateway must not synthesize a runtime STOP");
    Ok(())
}

#[test]
fn confirmed_launcher_deadline_remains_timed_out_in_the_gateway_receipt() -> io::Result<()> {
    let (status, _) = completion_after_nominal_runtime(
        local::CompletionCause::TimedOut,
        ExitOutcome::Signaled {
            signal: 9,
            core_dumped: false,
        },
        None,
    )?;
    assert_eq!(status.state, CommandState::TimedOut);
    assert_eq!(status.signal, Some(9));
    Ok(())
}

#[test]
fn removing_gateway_runtime_stop_preserves_an_explicit_operator_cancel() -> io::Result<()> {
    let (status, stopped) = completion_after_nominal_runtime(
        local::CompletionCause::Observed,
        ExitOutcome::Signaled {
            signal: 9,
            core_dumped: false,
        },
        Some(CommandState::Cancelled),
    )?;
    assert_eq!(status.state, CommandState::Cancelled);
    assert!(stopped);
    Ok(())
}

#[test]
fn lost_cleanup_proof_still_bounds_the_gateway_wait() -> io::Result<()> {
    let gateway = Gateway::new()?;
    let access = gateway.access().expect("valid gateway access");
    let (_, run) = gateway.seed_pending(command_receipt(&gateway.specification()))?;
    let profile = &gateway.service.profiles["maintenance"];
    let (lease, mut launcher) = local::Lease::completion_fixture()?;
    assert!(
        access
            .authority
            .await_completion(&run, profile, 1, lease, Instant::now())
            .is_none()
    );
    assert_eq!(
        launcher.read(&mut [0])?,
        0,
        "gateway closed the lease without a runtime STOP"
    );
    Ok(())
}
