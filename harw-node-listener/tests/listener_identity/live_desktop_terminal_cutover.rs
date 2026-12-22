//! Opt-in acceptance using a separate launcher account in a disposable Linux VM.

use super::*;
use harw_protocol::onion_rollover::Digest;
use harw_protocol::terminal::{TerminalProfileInfo, TerminalSize, TerminalSnapshot, TerminalState};
use harw_session_host::{ClientIdentity, membership::VerifiedUserMembership};
use harw_session_remote::ConnectCancellation;
use harw_session_remote::rollover::{MountedRollover, RolloverError};
use harw_session_remote::terminal::{
    Disconnect, OpenIntent, TerminalConnection, TerminalError, TerminalEvent,
};
use harw_terminal::{
    TerminalAccess, TerminalDirectoryIdentity, TerminalGrant, TerminalGrantTable, TerminalIdentity,
    TerminalProfile, TerminalService, TerminalServiceConfig,
};
use std::io;
use std::os::unix::fs::DirBuilderExt as _;
use std::path::{Path, PathBuf};
use tokio::time::{Instant, sleep, timeout};

const NETWORK: Duration = Duration::from_secs(500);
const LOCAL: Duration = Duration::from_secs(20);
const POLL: Duration = Duration::from_millis(100);
const PROFILE: &str = "fixture-terminal";
const ACCOUNT: &str = "fixture-launcher";

pub(super) struct Launcher {
    socket: PathBuf,
    uid: u32,
}

impl Launcher {
    pub(super) fn from_env() -> TestResult<Self> {
        let socket = PathBuf::from(
            std::env::var_os("HARW_TEST_TERMINAL_LAUNCHER_SOCKET").ok_or(
                "set HARW_TEST_TERMINAL_LAUNCHER_SOCKET to the disposable VM launcher socket",
            )?,
        );
        let uid = std::env::var("HARW_TEST_TERMINAL_LAUNCHER_UID")?.parse()?;
        Ok(Self { socket, uid })
    }

    pub(super) fn mount(
        self,
        listener: NodeListener,
        state_dir: &Path,
        node: NodeId,
        member: &VerifiedUserMembership,
    ) -> TestResult<(NodeListener, TerminalProbe)> {
        std::fs::DirBuilder::new().mode(0o700).create(state_dir)?;
        let identity = TerminalIdentity {
            tenant: member.tenant.clone(),
            device: member.device.clone(),
            peer_node: member.node.clone(),
            key_fingerprint: member.key_fingerprint,
            node: node.clone(),
        };
        let grants = TerminalGrantTable::new(
            1,
            vec![TerminalGrant {
                identity: identity.clone(),
                profile: PROFILE.into(),
                expires_unix_secs: u64::MAX,
            }],
        )?;
        let broker = TerminalService::start(TerminalServiceConfig {
            node,
            state_dir: state_dir.canonicalize()?,
            state_dir_identity: TerminalDirectoryIdentity::from_fd(std::fs::File::open(
                state_dir,
            )?)?,
            profiles: vec![TerminalProfile {
                id: PROFILE.into(),
                account: ACCOUNT.into(),
                launcher_uid: self.uid,
                socket: self.socket,
            }],
            grants: Arc::new(grants),
        })?;
        // Sample the original lease before retiring the carrier. Every client
        // operation under test uses the dedicated authenticated Onion route.
        let observer = broker
            .access(identity, Arc::new(|| true))
            .map_err(refusal)?;
        Ok((listener.with_terminal(broker)?, TerminalProbe { observer }))
    }
}

pub(super) struct TerminalProbe {
    observer: TerminalAccess,
}

fn refusal(code: harw_protocol::terminal::TerminalErrorCode) -> io::Error {
    io::Error::other(format!("fixture terminal broker refused: {code:?}"))
}

impl TerminalProbe {
    pub(super) async fn open(
        self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
        exercise_input: bool,
    ) -> TestResult<PendingOpen> {
        let mut connection = owner
            .connect_monitored_terminal(Instant::now() + NETWORK, cancel)
            .await?;
        let origin = connection
            .managed_route_record()
            .ok_or("missing original route binding")?;
        let profile = TerminalProfileInfo {
            id: PROFILE.into(),
            account: ACCOUNT.into(),
        };
        assert!(connection.profiles().contains(&profile));
        let mut intent = OpenIntent::new(PROFILE, TerminalSize { rows: 24, cols: 80 })?;
        connection.begin_open(&mut intent).await?;
        // Keep Open pending in the client. The broker observer proves it was
        // applied even though the client never reads its outcome.
        let original = timeout(LOCAL, async {
            loop {
                let rows = self.observer.list().map_err(refusal)?;
                if let Some(row) = intent.reconcile(&rows) {
                    return Ok::<_, io::Error>(row.clone());
                }
                sleep(POLL).await;
            }
        })
        .await??;
        assert_eq!(original.state, TerminalState::Attached);
        assert_eq!(original.handle.epoch, 1);
        assert_eq!(original.input_offset, 0);
        let original = if exercise_input {
            let TerminalEvent::Opened(opened) = timeout(LOCAL, connection.next_event()).await??
            else {
                return Err("original Open acknowledgement unavailable".into());
            };
            assert_eq!(opened.handle, original.handle);
            assert_eq!(opened.open_request_id, original.open_request_id);
            // One ordinary printable key, without Enter. Verify it reached
            // the launcher and leave its acknowledgement unread. Even if
            // buffered locally, it must be discarded on the signed cutover.
            connection.send_input(b"x").await?;
            timeout(LOCAL, async {
                loop {
                    let rows = self.observer.list().map_err(refusal)?;
                    if let Some(row) = intent.reconcile(&rows)
                        && row.input_offset != 0
                    {
                        assert_eq!(row.handle, original.handle);
                        assert_eq!(row.input_offset, 1);
                        return Ok::<_, io::Error>(row.clone());
                    }
                    sleep(POLL).await;
                }
            })
            .await??
        } else {
            original
        };
        Ok(PendingOpen {
            connection,
            origin,
            profile,
            intent,
            original,
            observer: self.observer,
        })
    }
}

pub(super) struct PendingOpen {
    connection: TerminalConnection,
    origin: Digest,
    profile: TerminalProfileInfo,
    intent: OpenIntent,
    original: TerminalSnapshot,
    observer: TerminalAccess,
}

impl PendingOpen {
    pub(super) async fn verify_successor(
        mut self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        assert!(self.connection.route_retired());
        assert!(self.connection.has_pending());
        assert!(matches!(
            self.connection.next_event().await,
            Err(TerminalError::OutcomeUnknown(Disconnect::Unavailable))
        ));
        assert!(!self.connection.has_pending());
        assert_eq!(
            self.connection.begin_list().await,
            Err(TerminalError::Disconnected(Disconnect::Unavailable))
        );

        // The committed origin permits receipt lookup only. It can no longer
        // select a Terminal channel, even while the old publisher is live.
        assert!(matches!(
            owner
                .connect_monitored_terminal_at(Instant::now() + NETWORK, cancel, Some(self.origin))
                .await,
            Err(RolloverError::Stale)
        ));

        let exact = self.intent.request_id();
        assert!(matches!(
            owner
                .lookup_terminal_open(
                    [0; 32],
                    exact,
                    &self.profile,
                    Instant::now() + NETWORK,
                    cancel
                )
                .await,
            Err(RolloverError::Stale),
        ));
        // The broker may hide a retired lease while its cleanup is in flight.
        // Permit an inconclusive List until it can report the original row.
        let deadline = Instant::now() + NETWORK;
        let recovered = loop {
            let receipt = owner
                .lookup_terminal_open(self.origin, exact, &self.profile, deadline, cancel)
                .await?;
            if let Some(receipt) = receipt
                && receipt.state == TerminalState::Revoked
            {
                break receipt;
            }
            if Instant::now() >= deadline {
                return Err("the successor did not confirm the original retired PTY".into());
            }
            sleep(POLL).await;
        };
        assert_eq!(recovered.handle, self.original.handle);
        assert_eq!(recovered.open_request_id, exact);
        assert_eq!(recovered.input_offset, self.original.input_offset);
        assert_eq!(recovered.output_start, recovered.output_end);
        assert!(
            recovered.signal.is_some(),
            "launcher must report the stopped process after cgroup cleanup"
        );
        assert!(
            recovered.exit_code.is_none(),
            "the fixture process must stay active until retirement"
        );

        let unknown = OpenIntent::new(PROFILE, recovered.size)?;
        assert!(
            owner
                .lookup_terminal_open(
                    self.origin,
                    unknown.request_id(),
                    &self.profile,
                    Instant::now() + NETWORK,
                    cancel,
                )
                .await?
                .is_none()
        );
        let wrong_account = TerminalProfileInfo {
            id: PROFILE.into(),
            account: "different-account".into(),
        };
        assert!(matches!(
            owner
                .lookup_terminal_open(
                    self.origin,
                    exact,
                    &wrong_account,
                    Instant::now() + NETWORK,
                    cancel
                )
                .await,
            Err(RolloverError::Terminal(TerminalError::Refused(
                harw_protocol::terminal::TerminalErrorCode::Denied,
            ))),
        ));
        let rows = self.observer.list().map_err(refusal)?;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].handle, recovered.handle);
        assert_eq!(rows[0].input_offset, self.original.input_offset);
        Ok(())
    }
}

pub(super) fn terminal_identity_current(
    registry: &RegistryIdentityMapper,
    identity: &ClientIdentity,
    member: &VerifiedUserMembership,
) -> bool {
    identity.authenticated_key_fingerprint == Some(member.key_fingerprint)
        && registry.enrolled_terminal_identity(identity)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
#[ignore = "requires Tor and a disposable non-root Linux VM launcher with delegated cgroup v2"]
async fn desktop_terminal_recovers_only_the_original_open_on_the_signed_successor() -> TestResult {
    super::live_desktop_chat_cutover::exercise_signed_cutover(Some(Launcher::from_env()?)).await
}
