//! Independently negotiated, read-only overview and a real private delivery
//! guard on the managed path. A generation change requires a fresh binding.

use super::*;
use harw_protocol::dod::{OverviewRequest as Request, Snapshot};

pub(super) struct Observation {
    port: RemotePort,
    scope: String,
}

impl Observation {
    pub(super) async fn open(
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult<Self> {
        let mut options = ConnectOptions::new("fixture-dod-overview");
        options.requested_caps = Some(ClientCaps::OBSERVE);
        options.features = [
            features::DOD_READ_V1,
            features::DOD_OVERVIEW_V1,
            features::DOD_INBOX_V1,
            features::DOD_ASSIGNED_V1,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect();
        let connection = owner
            .acquire_channel(
                ClientChannel::Dod,
                b"fixture-dod-overview",
                options,
                Instant::now() + NETWORK,
                cancel,
            )
            .await?;
        let port = RemotePort::from_rollover(connection, owner.clone());
        wake::unavailable(&port).await?;
        let reply = timeout(RPC, port.dod_overview(Request::Bind {})).await??;
        assert!(reply.summary.is_none());
        let scope = reply.scope.reference();
        let result = timeout(
            RPC,
            port.dod_overview(Request::Read {
                expected: scope.clone(),
                assignments_only: true,
            }),
        )
        .await??;
        assert!(result.scope == reply.scope);
        let display = result.summary.ok_or("no summary")?.into_display(true)?;
        assert_eq!(display, Snapshot::no_assignments());
        assert!(matches!(
            port.dod_snapshot(Default::default()).await,
            Err(PortError::Denied(_))
        ));
        Ok(Self { port, scope })
    }

    pub(super) async fn renew(
        self,
        owner: &Arc<MountedRollover>,
        cancel: &ConnectCancellation,
    ) -> TestResult {
        assert!(self.port.connection().route_retired());
        assert!(self.port.dod_overview(Request::Bind {}).await.is_err());
        let fresh = Self::open(owner, cancel).await?;
        assert_eq!(fresh.scope, self.scope);
        assert!(!std::ptr::eq(
            fresh.port.connection(),
            self.port.connection()
        ));
        Ok(())
    }
}
