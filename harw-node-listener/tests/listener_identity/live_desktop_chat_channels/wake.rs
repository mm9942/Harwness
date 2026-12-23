//! A fake write-only registration under the real signed publisher and
//! membership gates. The fixture never contacts a notification provider.

use super::*;
use harw_protocol::dod::{OverviewRequest, WakeReply, WakeRequest};
use harw_session_host::dod_read::DodWakeProvider;
use harw_session_remote::{RemoteConnection, channel_manager::UniqueChannelLease};

const TEST_VALUE: &str = "fixture-only-never-a-provider-bearer";

pub(super) fn provider(expected: VerifiedUserMembership) -> DodWakeProvider {
    let state = Mutex::new(WakeReply {
        authority: "a".repeat(64),
        revision: 0,
        expires_unix: None,
    });
    Arc::new(move |member, request, commit| {
        if member != &expected {
            return Err(PortError::Revoked);
        }
        let mut state = state.lock().map_err(|_| PortError::Revoked)?;
        let next = match request {
            WakeRequest::Inspect => state.clone(),
            WakeRequest::Register {
                expected_authority,
                expected_revision: 0,
                token,
            } if expected_authority == state.authority
                && token == TEST_VALUE
                && state.revision == 0 =>
            {
                let now = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_err(|_| PortError::Revoked)?
                    .as_secs();
                WakeReply {
                    authority: expected_authority,
                    revision: 1,
                    expires_unix: Some(i64::try_from(now).map_err(|_| PortError::Revoked)? + 3600),
                }
            }
            WakeRequest::Withdraw {
                expected_authority,
                expected_revision: 1,
            } if expected_authority == state.authority && state.revision == 1 => WakeReply {
                authority: expected_authority,
                revision: 2,
                expires_unix: None,
            },
            _ => return Err(PortError::Revoked),
        };
        commit(&mut || {
            *state = next.clone();
            Ok(())
        })?;
        Ok(next)
    })
}

pub(super) async fn unavailable(port: &RemotePort) -> TestResult {
    assert!(matches!(
        timeout(RPC, port.dod_wake(WakeRequest::Inspect)).await?,
        Err(PortError::Denied(_))
    ));
    Ok(())
}

pub(super) struct Visit {
    port: RemotePort,
    current: WakeReply,
    _lease: UniqueChannelLease<RemoteConnection>,
}

impl Visit {
    async fn open(owner: &Arc<MountedRollover>, cancel: &ConnectCancellation) -> TestResult<Self> {
        let mut options = ConnectOptions::new("fixture-dod-wake");
        options.requested_caps = Some(ClientCaps::OBSERVE);
        options.features = vec![features::DOD_WAKE_V1.into()];
        let mut lease = None;
        let purpose = SessionId::new();
        assert!(matches!(
            owner
                .acquire_channel(
                    ClientChannel::Dod,
                    purpose.as_str().as_bytes(),
                    options.clone(),
                    Instant::now() + NETWORK,
                    cancel,
                )
                .await,
            Err(RolloverError::Unsupported)
        ));
        let connection = owner
            .acquire_visit(
                ClientChannel::Dod,
                purpose.as_str().as_bytes(),
                options,
                Instant::now() + NETWORK,
                cancel,
                &mut lease,
            )
            .await?;
        let port = RemotePort::from_rollover(connection, owner.clone());
        assert!(matches!(
            port.dod_snapshot(Default::default()).await,
            Err(PortError::Denied(_))
        ));
        assert!(matches!(
            port.dod_overview(OverviewRequest::Bind {}).await,
            Err(PortError::Denied(_))
        ));
        let current = timeout(RPC, port.dod_wake(WakeRequest::Inspect)).await??;
        Ok(Self {
            port,
            current,
            _lease: lease.ok_or("missing wake lease")?,
        })
    }

    pub(super) async fn register(
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
        other: [&RemotePort; 3],
    ) -> TestResult<Self> {
        let mut visit = Self::open(owner, cancel).await?;
        for port in other {
            unavailable(port).await?;
            assert!(!std::ptr::eq(visit.port.connection(), port.connection()));
        }
        assert_eq!(visit.current.revision, 0);
        let register = WakeRequest::Register {
            expected_authority: visit.current.authority.clone(),
            expected_revision: 0,
            token: TEST_VALUE.into(),
        };
        visit.current = timeout(RPC, visit.port.dod_wake(register)).await??;
        assert!(visit.current.revision == 1 && visit.current.expires_unix.is_some());
        Ok(visit)
    }

    pub(super) async fn withdraw(
        self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        assert!(self.port.connection().route_retired());
        let withdraw = WakeRequest::Withdraw {
            expected_authority: self.current.authority.clone(),
            expected_revision: 1,
        };
        assert!(
            timeout(RPC, self.port.dod_wake(withdraw.clone()))
                .await?
                .is_err()
        );
        let next = Self::open(owner, cancel).await?;
        assert!(!std::ptr::eq(
            self.port.connection(),
            next.port.connection()
        ));
        assert!(next.current == self.current);
        let cleared = timeout(RPC, next.port.dod_wake(withdraw)).await??;
        assert!(cleared.revision == 2 && cleared.expires_unix.is_none());
        Ok(())
    }
}
