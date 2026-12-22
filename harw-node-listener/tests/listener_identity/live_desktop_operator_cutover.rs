//! Disposable Linux VM only. The isolated command profile must advertise
//! exactly /usr/bin/true. No shell, interpolated arguments or Owner Host.
use super::*;
use harw_session_remote::operator_command::{
    CommandError, CommandState, CommandStatus, Connection, Intent, ProfileInfo, Receipt, Refusal,
};
use harw_terminal::operator_command::{
    OperatorCommandAccess, OperatorCommandIdentity, OperatorCommandService,
};
use harw_types::ContentDigest;
use std::path::PathBuf;
use tokio::time::{Instant, sleep, timeout};

fn profile() -> ProfileInfo {
    ProfileInfo {
        id: "fixture-command".into(),
        account: "fixture-command-launcher".into(),
        cwd: "scratch".into(),
        argv: vec!["/usr/bin/true".into()],
    }
}

pub(super) struct Probe(OperatorCommandAccess);

impl Probe {
    pub(super) fn mount(
        listener: NodeListener,
        gateway: &NodeId,
        member: &VerifiedUserMembership,
    ) -> TestResult<(NodeListener, Self)> {
        let config = PathBuf::from(
            std::env::var_os("HARW_TEST_COMMAND_CONFIG")
                .ok_or("missing disposable VM fixed command configuration")?,
        );
        let service = OperatorCommandService::from_file(&config)?;
        if service.requires_owner() || service.node() != gateway {
            return Err("isolated fixture command service required".into());
        }
        let identity = OperatorCommandIdentity {
            tenant: member.tenant.clone(),
            device: member.device.clone(),
            peer_node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            node: gateway.clone(),
        };
        // This local observer can establish that the launcher finished
        // before losing the reply. All actual requests use Onion ingress.
        let observer = service
            .admit(identity, Arc::new(|| true))
            .map_err(|_| "fixture command grant missing")?;
        if observer.ready().map_err(|_| "fixture command offline")? != [profile()] {
            return Err("expected only the fixed non-root command test profile".into());
        }
        Ok((listener.with_operator_commands(service)?, Self(observer)))
    }

    pub(super) async fn submit_without_ack(
        self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult<Pending> {
        let mut connection = owner
            .connect_monitored_operator_command(Instant::now() + NETWORK, cancel)
            .await?;
        let expected = profile();
        assert_eq!(connection.profiles(), std::slice::from_ref(&expected));
        let mut intent = Intent::new(
            connection.node().clone(),
            expected.id.clone(),
            expected.cwd.clone(),
            expected.argv,
        )?;
        let token = intent.receipt().token();
        let receipt = Receipt::parse(&token).map_err(|_| "invalid original receipt")?;
        let status = {
            // Intentionally discard the acknowledgement even if already in
            // a buffer. Recovery below must happen over a different socket.
            let _pending_reply = connection.begin_submit(&mut intent).await?;
            timeout(Duration::from_secs(60), async {
                loop {
                    match self.0.status(&receipt) {
                        Ok(status) if status.state.is_final() => return Ok(status),
                        Ok(_) | Err(Refusal::NotFound) => sleep(Duration::from_millis(100)).await,
                        Err(other) => {
                            return Err(format!("fixture command metadata refused: {other:?}"));
                        }
                    }
                }
            })
            .await??
        };
        assert_eq!(status.receipt, receipt);
        assert_eq!(status.profile, expected.id);
        assert_eq!(status.cwd, expected.cwd);
        assert_eq!(status.state, CommandState::Exited);
        assert_eq!(status.exit_code, Some(0));
        assert_eq!((status.stdout_bytes, status.stderr_bytes), (0, 0));
        Ok(Pending {
            token,
            original: connection,
            intent,
            status,
            enrollment: owner.enrollment_digest(),
        })
    }
}

pub(super) struct Pending {
    token: String,
    original: Connection,
    intent: Intent,
    status: CommandStatus,
    enrollment: ContentDigest,
}

impl Pending {
    pub(super) async fn recover(
        mut self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        assert!(self.original.route_retired());
        assert!(self.original.profiles().is_empty());
        assert_eq!(owner.enrollment_digest(), self.enrollment);
        let receipt = Receipt::parse(&self.token).map_err(|_| "invalid saved receipt")?;
        let deadline = Instant::now() + NETWORK;
        let mut fresh = owner
            .connect_monitored_operator_command(deadline, cancel)
            .await?;
        // A second call must fail locally. The fresh connection still owns
        // its single server operation, used only for the exact metadata read.
        assert_eq!(
            fresh.submit(&mut self.intent).await,
            Err(CommandError::Invalid)
        );
        let result = timeout(RPC, fresh.status(&receipt)).await??;
        assert_eq!(result, self.status);
        assert!(!fresh.is_streaming());
        drop(fresh);
        let mut mismatch = receipt;
        mismatch.digest[0] ^= 1;
        let mut another = owner
            .connect_monitored_operator_command(deadline, cancel)
            .await?;
        assert_eq!(
            timeout(RPC, another.status(&mismatch)).await?,
            Err(CommandError::Refused(Refusal::Conflict))
        );
        Ok(())
    }
}
