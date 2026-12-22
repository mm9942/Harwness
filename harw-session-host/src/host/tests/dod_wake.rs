//! A private wake visit must retain all independent authorities across
//! preparation, the local commit and every poll of the private response.

use super::*;
use crate::{
    dod_read::{DodReadGrant, DodWakeProvider, LocalDodService},
    membership::{UserMembershipResolver, VerifiedUserMembership as Member},
};
use harw_protocol::{
    channel::ClientChannel,
    dod::{self, WakeReply, WakeRequest},
    session_wire::features,
};
use harw_types::{AuthStrength, ContentDigest, IngressSurface, NodeId, Principal, PrincipalKind};
use std::sync::OnceLock;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Loss {
    Transport,
    Owner,
    Policy,
    Carrier,
    Membership,
    Reissued,
    Connection,
    Device,
    Epoch,
    Drain,
}

#[derive(Default)]
struct Access {
    loss: OnceLock<Loss>,
    held: AtomicUsize,
    effects: AtomicUsize,
}

impl Access {
    fn member(&self) -> TestResult<Member> {
        Ok(Member {
            user_id: "issued-human".into(),
            tenant: TenantId::try_from_str("tenant-a")?,
            device: DeviceId::try_from_str("phone-a")?,
            node: NodeId::try_from_str("node-a")?,
            key_fingerprint: [0x12; 32],
            issued_revision: if self.lost(Loss::Reissued) { 8 } else { 7 },
        })
    }

    fn lost(&self, cause: Loss) -> bool {
        self.loss.get() == Some(&cause)
    }

    fn gate(
        &self,
        cause: Loss,
        effect: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        if self.lost(cause) {
            return Err(PortError::Revoked);
        }
        self.held.fetch_add(1, Ordering::SeqCst);
        let result = effect();
        self.held.fetch_sub(1, Ordering::SeqCst);
        result
    }

    fn bind(self: &Arc<Self>, mut connection: HostConnection) -> HostConnection {
        connection.dod_projection_visit = true;
        let access = self.clone();
        connection.bind_transport_admission(Arc::new(move || !access.lost(Loss::Transport)));
        let access = self.clone();
        connection.dod_read_current = Some(Arc::new(move || !access.lost(Loss::Owner)));
        let access = self.clone();
        connection.dod_policy_gate = Some(Arc::new(move |write| access.gate(Loss::Policy, write)));
        let access = self.clone();
        connection.bind_dod_carrier(Arc::new(move |write| access.gate(Loss::Carrier, write)));
        connection
    }
}

impl UserMembershipResolver for Access {
    fn resolve_current(&self, _: &ClientIdentity) -> Result<Option<Member>, HostError> {
        if self.lost(Loss::Membership) {
            return Ok(None);
        }
        self.member().map(Some).map_err(|_| HostError::Revoked)
    }

    fn binding_is_current(&self, member: &Member) -> Result<bool, HostError> {
        Ok(!self.lost(Loss::Membership) && self.member().is_ok_and(|row| row == *member))
    }

    fn with_endpoint_members(
        &self,
        members: &[Member],
        write: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        let [member] = members else {
            return Err(PortError::Revoked);
        };
        if !self.binding_is_current(member)? {
            return Err(PortError::Revoked);
        }
        self.gate(Loss::Membership, write)
    }
}

fn grant() -> TestResult<DodReadGrant> {
    DodReadGrant::parse(&format!("tenant-a phone-a node-a {}", "12".repeat(32)))
        .ok_or_else(|| "invalid grant".into())
}

fn setup() -> TestResult<(Fixture, Arc<Access>)> {
    let fx = fixture()?;
    let access = Arc::new(Access::default());
    fx.host.install_user_memberships(access.clone())?;
    fx.host
        .install_dod_read(grant()?, Arc::new(|_, _| Err(PortError::Revoked)))?;
    Ok((fx, access))
}

fn offer() -> HelloParams {
    HelloParams {
        client_label: "wake".into(),
        wire_minor: dod::WIRE_MINOR,
        features: vec![features::DOD_WAKE_V1.into()],
        requested_caps: Some(ClientCaps::OBSERVE),
    }
}

fn request() -> WakeRequest {
    WakeRequest::Register {
        expected_authority: "ab".repeat(32),
        expected_revision: 3,
        token: "x".repeat(100),
    }
}

fn reply() -> WakeReply {
    WakeReply {
        authority: "ab".repeat(32),
        revision: 4,
        expires_unix: Some(jiff::Timestamp::now().as_second() + 300),
    }
}

#[tokio::test]
async fn requires_independent_matching_grants_and_a_live_member() -> TestResult {
    let provider: DodWakeProvider = Arc::new(|_, _, _| Err(PortError::Revoked));
    let missing = fixture()?;
    missing
        .host
        .install_dod_read(grant()?, Arc::new(|_, _| Err(PortError::Revoked)))?;
    assert!(
        missing
            .host
            .install_dod_wake(grant()?, provider.clone())
            .is_err()
    );
    let (fx, access) = setup()?;
    let before = access.bind(fx.host.connect(dod_phone_identity()?)?);
    assert!(before.hello(offer()).await.is_err());
    let key = "12".repeat(32);
    let read = grant()?;
    assert_eq!(read.scope(), ("tenant-a", "phone-a", "node-a", &[0x12; 32]));
    assert!(read.matches_member(&access.member()?));
    for raw in [
        format!("tenant-b phone-a node-a {key}"),
        format!("tenant-a phone-b node-a {key}"),
        format!("tenant-a phone-a node-b {key}"),
        format!("tenant-a phone-a node-a {}", "34".repeat(32)),
    ] {
        let other = DodReadGrant::parse(&raw).ok_or("grant")?;
        assert!(!read.same_scope(&other));
        assert!(!other.matches_member(&access.member()?));
        assert!(fx.host.install_dod_wake(other, provider.clone()).is_err());
    }
    fx.host.install_dod_wake(grant()?, provider.clone())?;
    assert!(fx.host.install_dod_wake(grant()?, provider).is_err());
    let _ = access.loss.set(Loss::Membership);
    let connection = access.bind(fx.host.connect(dod_phone_identity()?)?);
    assert!(connection.hello(offer()).await.is_err());
    assert!(!connection.dod_wake_armed());
    Ok(())
}

#[tokio::test]
async fn only_an_exclusive_pinned_owner_dod_visit_can_negotiate_wake() -> TestResult {
    let (fx, access) = setup()?;
    fx.host
        .install_dod_wake(grant()?, Arc::new(|_, _, _| Err(PortError::Revoked)))?;
    let mut session = access.bind(fx.host.connect(dod_phone_identity()?)?);
    session.dod_projection_visit = false;
    let action = access.bind(fx.host.connect_client_domain(
        dod_phone_identity()?,
        ClientChannel::DodAction,
        Arc::new(|write| write()),
    )?);
    let mut unix = fx.host.connect(local(500, PermissionTier::Owner))?;
    unix.bind_unix_dod(Arc::new(LocalDodService::new(
        500,
        None,
        Arc::new(|_, _| Err(PortError::Revoked)),
        None,
    )));
    let mut operator = dod_phone_identity()?;
    operator.principal = Principal::trusted_ingress(
        PrincipalKind::Human,
        "device:phone-a",
        IngressSurface::Gateway,
        PermissionTier::Operator,
    );
    let mut model = dod_phone_identity()?;
    model.principal = Principal::trusted_ingress(
        PrincipalKind::Model,
        "device:phone-a",
        IngressSurface::Gateway,
        PermissionTier::Owner,
    );
    let mut weak = dod_phone_identity()?;
    weak.strength = AuthStrength::Token;
    let mut other = dod_phone_identity()?;
    other.authenticated_key_fingerprint = Some([0x34; 32]);
    let mut no_carrier = access.bind(fx.host.connect(dod_phone_identity()?)?);
    no_carrier.dod_carrier_gate = OnceLock::new();
    for connection in [
        session,
        action,
        unix,
        no_carrier,
        access.bind(fx.host.connect(operator)?),
        access.bind(fx.host.connect(model)?),
        access.bind(fx.host.connect(weak)?),
        access.bind(fx.host.connect(other)?),
    ] {
        assert!(connection.hello(offer()).await.is_err());
        assert!(connection.dod_wake(request()).await.is_err());
    }
    let connection = access.bind(fx.host.connect(dod_phone_identity()?)?);
    for feature in [
        features::DOD_WAKE_V1,
        features::DOD_READ_V1,
        features::DOD_ANSWER_V1,
        features::DOD_OVERVIEW_V1,
        features::HISTORY,
        "unknown",
    ] {
        let mut mixed = offer();
        mixed.features.push(feature.into());
        assert!(connection.hello(mixed).await.is_err());
    }
    assert!(
        connection
            .hello(HelloParams {
                requested_caps: None,
                ..offer()
            })
            .await
            .is_err()
    );
    assert!(
        connection
            .hello(HelloParams {
                wire_minor: 4,
                ..offer()
            })
            .await
            .is_err()
    );
    assert!(connection.dod_wake(request()).await.is_err());
    connection
        .hello(HelloParams {
            features: vec![features::DOD_READ_V1.into()],
            ..offer()
        })
        .await?;
    assert!(connection.hello(offer()).await.is_err());
    assert!(connection.dod_wake(request()).await.is_err());
    Ok(())
}

#[tokio::test]
async fn wake_grants_no_session_read_or_answer_and_checks_every_write_poll() -> TestResult {
    let (fx, access) = setup()?;
    let held = access.clone();
    fx.host.install_dod_wake(
        grant()?,
        Arc::new(move |member, query, commit| {
            assert_eq!(member.issued_revision, 7);
            assert_eq!(held.held.load(Ordering::SeqCst), 0);
            if query == WakeRequest::Inspect {
                commit(&mut || Ok(()))?;
                return Ok(WakeReply {
                    revision: 3,
                    expires_unix: None,
                    ..reply()
                });
            }
            let result = if query == request() {
                reply()
            } else if matches!(
                query,
                WakeRequest::Withdraw {
                    expected_revision: 4,
                    ..
                }
            ) {
                WakeReply {
                    revision: 5,
                    expires_unix: None,
                    ..reply()
                }
            } else {
                return Err(PortError::Denied("unexpected request".into()));
            };
            commit(&mut || {
                assert_eq!(held.held.load(Ordering::SeqCst), 3);
                held.effects.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })?;
            Ok(result)
        }),
    )?;
    let connection = access.bind(fx.host.connect(dod_phone_identity()?)?);
    let ack = connection.hello(offer()).await?;
    assert_eq!(ack.features, offer().features);
    assert_eq!(ack.granted, ClientCaps::OBSERVE);
    assert!(connection.dod_wake_armed() && connection.dod_wake_current());
    assert!(
        connection
            .hello(HelloParams {
                features: Vec::new(),
                ..offer()
            })
            .await
            .is_err()
    );
    assert!(connection.list().await.is_err());
    assert!(
        connection
            .dod_snapshot(dod::SnapshotRequest::default())
            .await
            .is_err()
    );
    assert!(
        connection
            .dod_overview(dod::OverviewRequest::Bind {})
            .await
            .is_err()
    );
    let answer = dod_routing_receipt(ContentDigest::of(b"test")).request;
    assert!(connection.dod_answer(answer.clone()).await.is_err());
    assert!(connection.dod_answer_receipt(answer).await.is_err());
    let inspected = connection.dod_wake(WakeRequest::Inspect).await?;
    assert_eq!(inspected.revision, 3);
    let registered = connection.dod_wake(request()).await?;
    assert_eq!(registered.revision, 4);
    let withdrawn = connection
        .dod_wake(WakeRequest::Withdraw {
            expected_authority: inspected.authority,
            expected_revision: registered.revision,
        })
        .await?;
    assert_eq!(withdrawn.revision, 5);
    assert!(withdrawn.expires_unix.is_none());
    assert_eq!(access.effects.load(Ordering::SeqCst), 2);
    let mut writes = 0;
    let mut poll = || {
        assert_eq!(access.held.load(Ordering::SeqCst), 3);
        writes += 1;
        Ok(())
    };
    connection.while_dod_wake_current(&mut poll)?;
    assert_eq!(access.held.load(Ordering::SeqCst), 0);
    let _ = access.loss.set(Loss::Reissued);
    assert!(!connection.dod_wake_current());
    assert!(connection.while_dod_wake_current(&mut poll).is_err());
    assert_eq!(writes, 1);
    assert!(connection.dod_wake(request()).await.is_err());
    assert_eq!(access.effects.load(Ordering::SeqCst), 2);
    Ok(())
}

#[tokio::test]
async fn every_authority_must_survive_preparation_until_commit() -> TestResult {
    for loss in [
        Loss::Owner,
        Loss::Transport,
        Loss::Carrier,
        Loss::Policy,
        Loss::Membership,
        Loss::Reissued,
        Loss::Device,
        Loss::Connection,
        Loss::Drain,
        Loss::Epoch,
    ] {
        let (fx, access) = setup()?;
        let connection = access.bind(fx.host.connect(dod_phone_identity()?)?);
        let id = connection.identity().connection;
        let weak = Arc::downgrade(&fx.host.inner);
        let staged = access.clone();
        fx.host.install_dod_wake(
            grant()?,
            Arc::new(move |member, _, commit| {
                let host = SessionHost {
                    inner: weak.upgrade().ok_or(PortError::Revoked)?,
                };
                let _ = staged.loss.set(loss);
                match loss {
                    Loss::Device => host.revoke_device(&member.device),
                    Loss::Connection => host.revoke_connection(id),
                    Loss::Drain => host.drain(100),
                    Loss::Epoch => {
                        host.inner.records.next_epoch()?;
                    }
                    _ => {}
                }
                commit(&mut || {
                    staged.effects.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                })?;
                Ok(reply())
            }),
        )?;
        connection.hello(offer()).await?;
        assert!(matches!(
            connection.dod_wake(request()).await,
            Err(PortError::Revoked)
        ));
        assert!(access.lost(loss));
        assert_eq!(access.effects.load(Ordering::SeqCst), 0);
        assert!(!connection.dod_wake_current());
    }
    Ok(())
}

#[tokio::test]
async fn provider_must_commit_once_and_cannot_echo_bearer_in_errors() -> TestResult {
    let (fx, access) = setup()?;
    let calls = access.clone();
    fx.host.install_dod_wake(
        grant()?,
        Arc::new(move |_, query, commit| {
            let WakeRequest::Register { token, .. } = query else {
                return Err(PortError::Revoked);
            };
            match calls.effects.fetch_add(1, Ordering::SeqCst) {
                0 => Err(PortError::Busy(token)),
                1 => Ok(reply()),
                2 => {
                    commit(&mut || Ok(()))?;
                    let _ = commit(&mut || Ok(()));
                    Ok(reply())
                }
                3 => {
                    commit(&mut || Ok(()))?;
                    Ok(WakeReply {
                        revision: 3,
                        ..reply()
                    })
                }
                _ => {
                    commit(&mut || Ok(()))?;
                    Ok(WakeReply {
                        authority: "cd".repeat(32),
                        ..reply()
                    })
                }
            }
        }),
    )?;
    let connection = access.bind(fx.host.connect(dod_phone_identity()?)?);
    connection.hello(offer()).await?;
    let invalid = WakeRequest::Register {
        expected_authority: "ab".repeat(32),
        expected_revision: 3,
        token: "short".into(),
    };
    assert!(matches!(
        connection.dod_wake(invalid).await,
        Err(PortError::Protocol(_))
    ));
    assert_eq!(access.effects.load(Ordering::SeqCst), 0);
    assert!(matches!(connection.dod_wake(request()).await,
        Err(PortError::Busy(detail)) if detail == "DoD wake busy"));
    for _ in 0..2 {
        assert!(matches!(
            connection.dod_wake(request()).await,
            Err(PortError::Revoked)
        ));
    }
    for _ in 0..2 {
        assert!(matches!(
            connection.dod_wake(request()).await,
            Err(PortError::Protocol(_))
        ));
    }
    Ok(())
}

#[test]
fn disconnected_handoff_requires_both_scopes_and_a_live_device_and_host() -> TestResult {
    for loss in [
        Loss::Membership,
        Loss::Reissued,
        Loss::Device,
        Loss::Epoch,
        Loss::Drain,
    ] {
        let (fx, access) = setup()?;
        let member = access.member()?;
        let mut writes = 0;
        let mut handoff = || {
            assert_eq!(access.held.load(Ordering::SeqCst), 1);
            assert!(fx.host.inner.human_decision.try_lock().is_err());
            assert!(
                fx.host
                    .inner
                    .records
                    .with_current_epoch(fx.host.epoch(), || ())
                    .is_none()
            );
            writes += 1;
            Ok(())
        };
        assert!(
            fx.host
                .with_current_dod_wake_device(&member, &mut handoff)
                .is_err()
        );
        fx.host
            .install_dod_wake(grant()?, Arc::new(|_, _, _| Err(PortError::Revoked)))?;
        fx.host
            .with_current_dod_wake_device(&member, &mut handoff)?;
        let mut other = member.clone();
        other.key_fingerprint = [0x34; 32];
        assert!(
            fx.host
                .with_current_dod_wake_device(&other, &mut handoff)
                .is_err()
        );
        match loss {
            Loss::Device => fx.host.revoke_device(&member.device),
            Loss::Membership | Loss::Reissued => {
                let _ = access.loss.set(loss);
            }
            Loss::Epoch => {
                fx.host.inner.records.next_epoch()?;
            }
            _ => fx.host.drain(100),
        }
        assert!(
            fx.host
                .with_current_dod_wake_device(&member, &mut handoff)
                .is_err()
        );
        assert_eq!(writes, 1);
    }
    Ok(())
}
