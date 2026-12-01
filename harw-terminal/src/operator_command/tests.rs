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
    _dir: tempfile::TempDir,
}

impl Gateway {
    fn new() -> io::Result<Self> {
        let owner = owner("operator-device", 4);
        let dir = tempfile::tempdir()?;
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700))?;
        let journal = state::fixture(dir.path().into())?;
        let profile = Profile {
            info: ProfileInfo {
                id: "maintenance".into(),
                account: "harw_command".into(),
                cwd: "diagnostics".into(),
                argv: vec!["/usr/bin/printf".into(), "%s".into(), "result".into()],
            },
            launcher_uid: 4444,
            socket: dir.path().join("absent-launcher.sock"),
        };
        let grants = TerminalGrantTable::new(1, vec![Self::grant(&owner)])?;
        let service = Arc::new(OperatorCommandService {
            node: owner.node.clone(),
            profiles: BTreeMap::from([(profile.info.id.clone(), profile)]),
            grants,
            journal,
            journal_unavailable: AtomicBool::new(false),
            table: Mutex::new(Table::default()),
        });
        Ok(Self {
            service,
            owner,
            _dir: dir,
        })
    }

    fn access(&self) -> Result<OperatorCommandAccess, Refusal> {
        self.service.admit(
            OperatorCommandIdentity {
                tenant: self.owner.tenant.clone(),
                device: self.owner.device.clone(),
                peer_node: self.owner.peer_node.clone(),
                key_fingerprint: self.owner.key_fingerprint,
                node: self.owner.node.clone(),
            },
            Arc::new(|| true),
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
        access.execute_inner(&key, &run, profile, 1).0,
        CommandState::Cancelled
    );
    gateway
        .service
        .grants
        .replace(2, vec![Gateway::grant(&gateway.owner)])?;
    assert_eq!(
        access.execute_inner(&key, &run, profile, 1).0,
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
    let writes = std::cell::Cell::new(0);
    let send = || {
        writes.set(writes.get() + 1);
        Ok(())
    };
    assert_eq!(access.authorize_gate(&run, profile, 1, send), Ok(()));
    assert_eq!(writes.get(), 1);
    run.inner
        .lock()
        .map_err(|_| io::Error::other("fixture state unavailable"))?
        .stop = Some(CommandState::Cancelled);
    assert_eq!(
        access.authorize_gate(&run, profile, 1, send),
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
        access.authorize_gate(&run, profile, 1, send),
        Err(Refusal::Denied)
    );
    assert_eq!(writes.get(), 1);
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
