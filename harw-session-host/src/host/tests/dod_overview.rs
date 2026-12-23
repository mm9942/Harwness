//! Service-level admission and delivery gates, including a withdrawal after
//! the projection has completed and before its private response is sent.

use super::*;
use crate::{
    dod_read::DodReadGrant,
    membership::{UserMembershipResolver, VerifiedUserMembership},
};
use harw_protocol::{
    dod::{self, OverviewRequest as Request},
    session_wire::features,
};
use harw_types::NodeId;
use std::sync::atomic::AtomicBool;

struct Roster {
    row: VerifiedUserMembership,
    current: AtomicBool,
}

impl UserMembershipResolver for Roster {
    fn resolve_current(
        &self,
        _: &ClientIdentity,
    ) -> Result<Option<VerifiedUserMembership>, HostError> {
        Ok(self
            .current
            .load(Ordering::Acquire)
            .then(|| self.row.clone()))
    }
    fn binding_is_current(&self, binding: &VerifiedUserMembership) -> Result<bool, HostError> {
        Ok(self.current.load(Ordering::Acquire) && binding == &self.row)
    }
    fn with_endpoint_members(
        &self,
        rows: &[VerifiedUserMembership],
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        if rows != std::slice::from_ref(&self.row) || !self.current.load(Ordering::Acquire) {
            return Err(PortError::Revoked);
        }
        transmit()
    }
}

fn roster() -> TestResult<Arc<Roster>> {
    Ok(Arc::new(Roster {
        current: AtomicBool::new(true),
        row: VerifiedUserMembership {
            user_id: "local-human".into(),
            tenant: TenantId::try_from_str("tenant-a")?,
            device: DeviceId::try_from_str("phone-a")?,
            node: NodeId::try_from_str("node-a")?,
            key_fingerprint: [0x12; 32],
            issued_revision: 7,
        },
    }))
}

fn request() -> HelloParams {
    HelloParams {
        client_label: "private-overview".into(),
        wire_minor: dod::WIRE_MINOR,
        features: [
            features::DOD_READ_V1,
            features::DOD_INBOX_V1,
            features::DOD_ASSIGNED_V1,
            features::DOD_OVERVIEW_V1,
        ]
        .into_iter()
        .map(str::to_owned)
        .collect(),
        requested_caps: Some(ClientCaps::OBSERVE),
    }
}

#[tokio::test]
async fn separate_negotiation_before_any_findings_and_no_transmit_after_withdrawal() -> TestResult {
    let fx = fixture()?;
    let members = roster()?;
    fx.host.install_user_memberships(members.clone())?;
    let reads = Arc::new(AtomicUsize::new(0));
    let calls = reads.clone();
    let grant = DodReadGrant::parse(&format!("tenant-a phone-a node-a {}", "12".repeat(32)))
        .ok_or("grant")?;
    fx.host.install_dod_owner(
        grant,
        Arc::new(move |query, options| {
            assert_eq!(query, dod::SnapshotRequest::assigned());
            assert!(options.actor.is_none());
            assert!(
                options
                    .assignment_reader
                    .is_some_and(|row| row.issued_revision == 7)
            );
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(dod::Snapshot::no_assignments())
        }),
        true,
        None,
    )?;
    fx.host.install_dod_overview(
        NodeId::try_from_str("publisher")?,
        [11; 32],
        None,
        |_, _| None,
    )?;
    let mut connection = fx.host.connect(dod_phone_identity()?)?;
    connection.dod_read_current = Some(Arc::new(|| true));
    connection.dod_projection_visit = true;
    connection.dod_policy_gate = Some(Arc::new(|write| write()));
    let hello = connection.hello(request()).await?;
    assert!(!connection.dod_overview_armed());
    assert!(
        hello
            .features
            .iter()
            .any(|f| f == features::DOD_OVERVIEW_V1)
    );
    let query = |expected| Request::Read {
        expected,
        assignments_only: true,
    };
    assert!(
        connection
            .dod_overview(query("bb".repeat(32)))
            .await
            .is_err()
    );
    let bound = connection.dod_overview(Request::Bind {}).await?;
    assert!(connection.dod_overview_armed());
    assert!(bound.summary.is_none());
    assert!(
        connection
            .dod_snapshot(dod::SnapshotRequest::default())
            .await
            .is_err()
    );
    assert!(
        connection
            .dod_overview(query("ff".repeat(32)))
            .await
            .is_err()
    );
    assert_eq!(reads.load(Ordering::SeqCst), 0);
    let response = connection
        .dod_overview(query(bound.scope.reference()))
        .await?;
    let summary = response.summary.ok_or("summary")?;
    assert_eq!(summary.into_display(true)?, dod::Snapshot::no_assignments());
    let mut writes = 0;
    connection.while_dod_overview_current(&mut || {
        writes += 1;
        Ok(())
    })?;
    members.current.store(false, Ordering::Release);
    assert!(!connection.dod_overview_current());
    assert!(
        connection
            .while_dod_overview_current(&mut || {
                writes += 1;
                Ok(())
            })
            .is_err()
    );
    assert!(
        connection
            .dod_overview(query(bound.scope.reference()))
            .await
            .is_err()
    );
    assert_eq!(writes, 1);
    assert_eq!(reads.load(Ordering::SeqCst), 1);
    Ok(())
}

#[tokio::test]
async fn inherited_read_grant_and_broader_hello_never_offer_join_authority() -> TestResult {
    for (projection, extra) in [
        (false, None),
        (true, Some(features::DOD_ANSWER_V1)),
        (true, Some(features::DOD_FEED_V1)),
    ] {
        let fx = fixture()?;
        fx.host.install_user_memberships(roster()?)?;
        let grant = DodReadGrant::parse(&format!("tenant-a phone-a node-a {}", "12".repeat(32)))
            .ok_or("grant")?;
        fx.host
            .install_dod_owner(grant, Arc::new(|_, _| Err(PortError::Revoked)), true, None)?;
        fx.host.install_dod_overview(
            NodeId::try_from_str("publisher")?,
            [11; 32],
            None,
            |_, _| None,
        )?;
        let mut connection = fx.host.connect(dod_phone_identity()?)?;
        connection.dod_read_current = Some(Arc::new(|| true));
        connection.dod_projection_visit = projection;
        let mut params = request();
        params.features.extend(extra.map(str::to_owned));
        let hello = connection.hello(params).await?;
        assert!(
            !hello
                .features
                .iter()
                .any(|f| f == features::DOD_OVERVIEW_V1)
        );
        assert!(connection.dod_overview(Request::Bind {}).await.is_err());
    }
    Ok(())
}
