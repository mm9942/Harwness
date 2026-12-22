//! Passive diagnostics for an explicitly mounted endpoint. This module owns
//! no listener, probe, collection, session-control or logging capability.

use std::num::NonZeroU64;

use harw_types::{NodeId, TenantId};
use jiff::Timestamp;

use crate::{HostError, membership::VerifiedUserMembership};

/// Exact local runtime configured by the composition root. The node identity
/// comes from the authenticated endpoint configuration, never a request.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointDiagnosticIdentity {
    pub issuer: NodeId,
    pub issuer_key_fingerprint: [u8; 32],
    pub tenant: TenantId,
    pub owner_user_id: String,
    pub node: NodeId,
    pub node_key_fingerprint: [u8; 32],
    pub runtime_epoch: NonZeroU64,
}

/// Scope of a passive diagnostic grant, including the actual transport
/// generation. A displayed locator and registered device are insufficient.
#[derive(Clone, PartialEq, Eq)]
pub struct EndpointDiagnosticScope {
    pub endpoint: EndpointDiagnosticIdentity,
    pub transport: EndpointDiagnosticTransport,
}

/// Process-local accepted Client publication, independent of display names
/// and locator text. The actual launch identity is checked again on read.
#[derive(Clone, PartialEq, Eq)]
pub enum EndpointDiagnosticTransport {
    ClientOnion {
        service: String,
        locator_generation: NonZeroU64,
        publication_generation: NonZeroU64,
    },
}

/// Explicit grant for passive endpoint readiness only. A capture, log read,
/// subscription or session operation needs an independent authority.
#[derive(PartialEq, Eq)]
pub struct PassiveEndpointGrant {
    pub scope: EndpointDiagnosticScope,
    pub viewer: VerifiedUserMembership,
    pub revision: NonZeroU64,
    pub expires_at: Timestamp,
}

/// Trusted, current policy reader mounted for this endpoint by composition.
/// Returning a grant derived only from enrollment is invalid.
pub trait PassiveEndpointGrants: Send + Sync {
    fn current_grant(
        &self,
        scope: &EndpointDiagnosticScope,
        viewer: &VerifiedUserMembership,
    ) -> Result<Option<PassiveEndpointGrant>, HostError>;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PassiveEndpointStatus {
    /// Unsupported, unknown to this viewer, withdrawn, or no live authority.
    /// No identity, counts or reason are included in this response.
    #[default]
    Unavailable,
    Observed {
        observed_at: Timestamp,
        runtime_epoch: NonZeroU64,
        transport: PassiveMetadataState,
        runtime: PassiveMetadataState,
        session: PassiveMetadataState,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PassiveMetadataState {
    Ready,
    Unknown,
}

/// Default construction does not admit any reads.
#[derive(Default)]
pub struct EndpointDiagnostics {
    #[cfg(all(target_os = "linux", feature = "onion-files"))]
    mount: Option<client_onion::ClientEndpoint>,
}

#[cfg(any(test, all(target_os = "linux", feature = "onion-files")))]
fn admitted_grant(
    grant: &PassiveEndpointGrant,
    scope: &EndpointDiagnosticScope,
    viewer: &VerifiedUserMembership,
    now: Timestamp,
) -> bool {
    &grant.scope == scope
        && &grant.viewer == viewer
        && grant.viewer.tenant == scope.endpoint.tenant
        && grant.viewer.issued_revision != 0
        && grant.viewer.key_fingerprint != [0; 32]
        && now < grant.expires_at
}

#[cfg(any(test, all(target_os = "linux", feature = "onion-files")))]
fn observed(scope: &EndpointDiagnosticScope, observed_at: Timestamp) -> PassiveEndpointStatus {
    PassiveEndpointStatus::Observed {
        observed_at,
        runtime_epoch: scope.endpoint.runtime_epoch,
        transport: PassiveMetadataState::Ready,
        runtime: PassiveMetadataState::Ready,
        // Existing listener and host metadata do not establish chat/turn
        // health. This reader never inspects or enumerates sessions.
        session: PassiveMetadataState::Unknown,
    }
}

#[cfg(all(target_os = "linux", feature = "onion-files"))]
mod client_onion {
    use std::sync::Arc;

    use harw_onion::{AcceptedOnionIngress, OnionPlane, OnionPublication};
    use harw_types::{AuthStrength, IngressSurface, PrincipalKind, TrustZone};

    use super::*;
    use crate::{HostConnection, SessionHost, listeners::ListenerAdmission};

    impl SessionHost {
        /// Only a mounted trusted registry can support an endpoint visit.
        #[must_use]
        pub fn endpoint_memberships_available(&self) -> bool {
            self.inner.user_memberships.get().is_some() && !self.inner.is_draining()
        }
    }

    impl HostConnection {
        /// Resolve the exact human authenticated by this Client transport.
        /// This supplies identity evidence only. Each endpoint still grants
        /// access independently, including to a second device of that user.
        #[doc(hidden)]
        pub fn endpoint_member(&self) -> Option<VerifiedUserMembership> {
            let id = self.identity();
            if !self.ordinary_presence
                || self.transport_admission.is_none()
                || !self.granted().is_ok_and(|caps| caps.observe)
                || !self.identity_is_current()
                || self.host.is_draining()
                || id.zone != TrustZone::Remote
                || id.strength != AuthStrength::MutualTls
                || id.principal.kind() != PrincipalKind::Human
                || id.principal.surface() != IngressSurface::Gateway
                || id.agent.is_some()
                || !id
                    .device
                    .as_ref()
                    .is_some_and(|device| id.principal.id() == format!("device:{device}"))
            {
                return None;
            }
            self.host
                .user_memberships
                .get()?
                .resolve_current(id)
                .ok()
                .flatten()
                .filter(|binding| {
                    binding.matches(id)
                        && binding.issued_revision != 0
                        && binding.key_fingerprint != [0; 32]
                })
        }

        #[doc(hidden)]
        pub fn endpoint_member_current(&self, binding: &VerifiedUserMembership) -> bool {
            self.host
                .user_memberships
                .get()
                .is_some_and(|registry| registry.binding_is_current(binding).unwrap_or(false))
        }

        /// All current devices of this user, each with whether it holds the
        /// Owner role now. `None` means unknown, never that a device is gone.
        #[doc(hidden)]
        pub fn endpoint_user_members(&self) -> Option<Vec<(VerifiedUserMembership, bool)>> {
            let member = self.endpoint_member()?;
            let rows = self
                .host
                .user_memberships
                .get()?
                .user_members(&member)
                .ok()?;
            rows.iter().any(|(row, _)| *row == member).then_some(rows)
        }

        #[doc(hidden)]
        pub fn with_endpoint_members(
            &self,
            members: &[VerifiedUserMembership],
            write: &mut dyn FnMut() -> Result<(), harw_protocol::PortError>,
        ) -> Result<(), harw_protocol::PortError> {
            if !members
                .first()
                .is_some_and(|member| member.matches(self.identity()))
                || !self.identity_is_current()
                || self.host.is_draining()
            {
                return Err(harw_protocol::PortError::Revoked);
            }
            self.host
                .user_memberships
                .get()
                .ok_or(harw_protocol::PortError::Revoked)?
                .with_endpoint_members(members, write)
        }
    }

    pub(super) struct ClientEndpoint {
        host: SessionHost,
        scope: EndpointDiagnosticScope,
        publication: OnionPublication,
        listener: ListenerAdmission,
        grants: Arc<dyn PassiveEndpointGrants>,
    }

    impl EndpointDiagnostics {
        /// Bind passive status to an actual mounted local Client publisher.
        /// Trusted composition supplies the issuer/node pins and matching
        /// listener registration. This does not register a network path.
        pub fn for_client_onion(
            host: SessionHost,
            endpoint: EndpointDiagnosticIdentity,
            publication: OnionPublication,
            listener: ListenerAdmission,
            grants: Arc<dyn PassiveEndpointGrants>,
        ) -> Result<Self, HostError> {
            let unavailable =
                || HostError::Denied("passive endpoint diagnostics unavailable".into());
            if endpoint.issuer_key_fingerprint == [0; 32]
                || endpoint.node_key_fingerprint == [0; 32]
                || !valid_id(endpoint.issuer.as_str())
                || !valid_id(endpoint.tenant.as_str())
                || !valid_id(&endpoint.owner_user_id)
                || !valid_id(endpoint.node.as_str())
                || publication.plane() != OnionPlane::Client
                || !publication.is_live()
                || !listener.enabled()
                || !host.admits_owner_epoch(endpoint.runtime_epoch)
            {
                return Err(unavailable());
            }
            let transport = EndpointDiagnosticTransport::ClientOnion {
                service: publication.service_id().as_str().to_owned(),
                locator_generation: NonZeroU64::new(publication.locator_generation().get())
                    .ok_or_else(unavailable)?,
                publication_generation: NonZeroU64::new(publication.generation())
                    .ok_or_else(unavailable)?,
            };
            Ok(Self {
                mount: Some(ClientEndpoint {
                    host,
                    scope: EndpointDiagnosticScope {
                        endpoint,
                        transport,
                    },
                    publication,
                    listener,
                    grants,
                }),
            })
        }

        /// Read only the explicitly selected node, under the authenticated
        /// device connection. The issuer, tenant, epoch and carrier are
        /// derived from the mount and verified accepted inlet.
        pub async fn passive_status(
            &self,
            port: &HostConnection,
            ingress: &AcceptedOnionIngress,
            requested_node: &NodeId,
        ) -> PassiveEndpointStatus {
            let Some(mount) = self.mount.as_ref() else {
                return PassiveEndpointStatus::Unavailable;
            };
            let current = || mount.admits(port, ingress, requested_node);
            if !current() {
                return PassiveEndpointStatus::Unavailable;
            }
            let Some(grant) = mount.read_grant(port).await else {
                return PassiveEndpointStatus::Unavailable;
            };
            if !current() || mount.read_grant(port).await.as_ref() != Some(&grant) || !current() {
                return PassiveEndpointStatus::Unavailable;
            }
            // Return only an exact current listener's local metadata, without
            // calling status_view (which includes unrelated tenant counters).
            mount
                .listener
                .with_live_registration(|| {
                    let now = Timestamp::now();
                    if mount.publication.is_live()
                        && mount
                            .host
                            .admits_owner_epoch(mount.scope.endpoint.runtime_epoch)
                        && port.identity_is_current()
                        && now < grant.expires_at
                    {
                        observed(&mount.scope, now)
                    } else {
                        PassiveEndpointStatus::Unavailable
                    }
                })
                .unwrap_or_default()
        }
    }

    impl ClientEndpoint {
        fn admits(
            &self,
            port: &HostConnection,
            ingress: &AcceptedOnionIngress,
            requested_node: &NodeId,
        ) -> bool {
            let id = port.identity();
            Arc::ptr_eq(&self.host.inner, &port.host)
                && requested_node == &self.scope.endpoint.node
                && port.ordinary_presence
                && port.transport_admission.is_some()
                && port.granted().is_ok_and(|caps| caps.observe)
                && id.zone == TrustZone::Remote
                && id.strength == AuthStrength::MutualTls
                && id.principal.kind() == PrincipalKind::Human
                && id.principal.surface() == IngressSurface::Gateway
                && id.agent.is_none()
                && id.tenant.as_ref() == Some(&self.scope.endpoint.tenant)
                && id.authenticated_node.is_some()
                && id
                    .authenticated_key_fingerprint
                    .is_some_and(|pin| pin != [0; 32])
                && id
                    .device
                    .as_ref()
                    .is_some_and(|device| id.principal.id() == format!("device:{device}"))
                && ingress.is_client()
                && self.publication.same_launch(ingress.publication())
                && self.publication.is_live()
                && self.listener.enabled()
                && self
                    .host
                    .admits_owner_epoch(self.scope.endpoint.runtime_epoch)
        }

        async fn read_grant(&self, port: &HostConnection) -> Option<PassiveEndpointGrant> {
            let membership = port.host.user_memberships.get().cloned()?;
            let grants = Arc::clone(&self.grants);
            let scope = self.scope.clone();
            let identity = port.identity().clone();
            static READS: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(4);
            let permit = READS.try_acquire().ok()?;
            tokio::task::spawn_blocking(move || {
                // A disconnected requester cannot release this permit while
                // the blocking registry/policy work is still in progress.
                let _permit = permit;
                let viewer = membership.resolve_current(&identity).ok().flatten()?;
                if !viewer.matches(&identity) || viewer.tenant != scope.endpoint.tenant {
                    return None;
                }
                let grant = grants.current_grant(&scope, &viewer).ok().flatten()?;
                if !admitted_grant(&grant, &scope, &viewer, Timestamp::now())
                    || membership
                        .resolve_current(&identity)
                        .ok()
                        .flatten()
                        .as_ref()
                        != Some(&viewer)
                {
                    return None;
                }
                Some(grant)
            })
            .await
            .ok()?
        }
    }

    fn valid_id(value: &str) -> bool {
        !value.is_empty()
            && value.len() <= 256
            && value.trim() == value
            && !value.chars().any(|ch| {
                ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
    }
}

#[cfg(test)]
mod tests {
    use harw_types::DeviceId;

    use super::*;

    #[test]
    fn exact_passive_grant_hides_other_endpoints_and_contains_no_session_data()
    -> Result<(), Box<dyn std::error::Error>> {
        let first = NonZeroU64::MIN;
        let second = first.checked_add(1).ok_or("runtime epoch")?;
        let epoch = Timestamp::UNIX_EPOCH;
        let scope = EndpointDiagnosticScope {
            endpoint: EndpointDiagnosticIdentity {
                issuer: NodeId::try_from_str("registry")?,
                issuer_key_fingerprint: [1; 32],
                tenant: TenantId::try_from_str("tenant")?,
                owner_user_id: "owner".into(),
                node: NodeId::try_from_str("device-host")?,
                node_key_fingerprint: [2; 32],
                runtime_epoch: first,
            },
            transport: EndpointDiagnosticTransport::ClientOnion {
                service: "endpoint-status".into(),
                locator_generation: first,
                publication_generation: first,
            },
        };
        let viewer = VerifiedUserMembership {
            user_id: "owner".into(),
            tenant: scope.endpoint.tenant.clone(),
            device: DeviceId::try_from_str("viewer-device")?,
            node: NodeId::try_from_str("viewer-node")?,
            key_fingerprint: [3; 32],
            issued_revision: 10,
        };
        let mut grant = PassiveEndpointGrant {
            scope: scope.clone(),
            viewer: viewer.clone(),
            revision: first,
            expires_at: Timestamp::MAX,
        };
        assert!(admitted_grant(&grant, &scope, &viewer, epoch));

        let mut elsewhere = scope.clone();
        elsewhere.endpoint.node = NodeId::try_from_str("different-host")?;
        assert!(!admitted_grant(&grant, &elsewhere, &viewer, epoch));
        elsewhere = scope.clone();
        elsewhere.endpoint.issuer_key_fingerprint = [4; 32];
        assert!(!admitted_grant(&grant, &elsewhere, &viewer, epoch));
        elsewhere = scope.clone();
        elsewhere.endpoint.tenant = TenantId::try_from_str("other-tenant")?;
        assert!(!admitted_grant(&grant, &elsewhere, &viewer, epoch));
        elsewhere = scope.clone();
        elsewhere.endpoint.runtime_epoch = second;
        assert!(!admitted_grant(&grant, &elsewhere, &viewer, epoch));
        elsewhere = scope.clone();
        elsewhere.transport = EndpointDiagnosticTransport::ClientOnion {
            service: "endpoint-status".into(),
            locator_generation: first,
            publication_generation: second,
        };
        assert!(!admitted_grant(&grant, &elsewhere, &viewer, epoch));

        let mut different_key = viewer.clone();
        different_key.key_fingerprint = [5; 32];
        assert!(!admitted_grant(&grant, &scope, &different_key, epoch));
        grant.expires_at = epoch;
        assert!(!admitted_grant(&grant, &scope, &viewer, epoch));

        assert_eq!(
            PassiveEndpointStatus::default(),
            PassiveEndpointStatus::Unavailable
        );
        assert_eq!(
            observed(&scope, epoch),
            PassiveEndpointStatus::Observed {
                observed_at: epoch,
                runtime_epoch: first,
                transport: PassiveMetadataState::Ready,
                runtime: PassiveMetadataState::Ready,
                session: PassiveMetadataState::Unknown,
            }
        );
        Ok(())
    }
}
