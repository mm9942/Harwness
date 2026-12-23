use crate::{ServerProfile, identity::ValidatedProfile, parse_server_profile};

use super::{
    CandidateGrant, CoordinatorStatus, Error, FleetError, FleetTrust, MobileFleetHubOrigin,
    MobileFleetHubWorker, PeerBinding, Result, Role, Run, node_key_fingerprint, worker,
};

/// The authenticated coordinator and exact adopted Worker observed for a
/// separately pinned session profile. It does not grant session access.
#[derive(Clone, Debug, Eq, PartialEq, uniffi::Record)]
pub struct MobileFleetWorkerProof {
    pub origin: MobileFleetHubOrigin,
    pub worker: MobileFleetHubWorker,
    pub coordinator_node: String,
    pub coordinator_pin: String,
    pub coordinator_onion: String,
    pub coordinator_generation: u64,
    pub membership_revision: u64,
    pub worker_epoch: u64,
}

/// Validate the independently imported transport key and session Onion.
/// The Fleet row supplies a comparison digest and a distinct control route.
#[uniffi::export]
pub fn validate_fleet_worker_session_profile(
    document: String,
    expected: MobileFleetHubWorker,
) -> Result<ServerProfile> {
    let profile = parse_server_profile(document).map_err(|_| Error::InvalidWorkerProfile)?;
    binding(&profile, &expected)?;
    Ok(profile)
}

fn binding(profile: &ServerProfile, expected: &MobileFleetHubWorker) -> Result<PeerBinding> {
    let profile =
        ValidatedProfile::new(profile.clone()).map_err(|_| Error::InvalidWorkerProfile)?;
    let session = profile.onion.as_ref().ok_or(Error::InvalidWorkerProfile)?;
    let control = expected
        .onion
        .parse::<harw_onion::OnionLocator>()
        .map_err(|_| Error::InvalidWorkerProfile)?;
    let public = hex::decode(&profile.profile.server_public_key_hex)
        .map_err(|_| Error::InvalidWorkerProfile)?;
    let fingerprint = node_key_fingerprint(&public).ok_or(Error::InvalidWorkerProfile)?;
    if expected.node != profile.profile.server_node_id
        || expected.pin != hex::encode(fingerprint)
        || expected.onion != control.to_string()
        || session.host() == control.host()
        || profile.profile.owner_status_hub.is_some()
    {
        return Err(Error::InvalidWorkerProfile);
    }
    let endpoint = PeerBinding {
        node: expected.node.clone(),
        fingerprint,
        onion: expected.onion.clone(),
    };
    endpoint
        .valid()
        .then_some(endpoint)
        .ok_or(Error::InvalidWorkerProfile)
}

impl Run {
    pub(super) fn worker_proof(
        &self,
        expected: &MobileFleetHubWorker,
        profile: &ServerProfile,
    ) -> Result<MobileFleetWorkerProof> {
        let endpoint = binding(profile, expected)?;
        let view = self.trust.view().ok_or(Error::AuthorityExpired)?;
        if self.completed.borrow().is_some() || matches!(view.grant, CandidateGrant::Revoked) {
            return Err(Error::Denied);
        }
        let local = self
            .store
            .read(|journal| {
                let Ok(hub) = journal.active() else {
                    return Ok(None);
                };
                if !self.trust.role_is_current()
                    || !self.published()
                    || !journal.worker_adopted(&endpoint)
                {
                    return Err(FleetError::Denied);
                }
                let revision = journal.snapshot(&view.owner)?.revision;
                let epoch = journal
                    .current_role(Role::Worker, &endpoint)
                    .and_then(|grant| grant.worker_epoch)
                    .ok_or(FleetError::Denied)?;
                Ok(Some((hub.clone(), revision, epoch)))
            })
            .map_err(|_| Error::Denied)?;
        let (hub, revision, epoch) = if let Some(local) = local {
            local
        } else {
            let CoordinatorStatus::Active(hub) = &view.status.coordinator else {
                return Err(Error::AuthorityExpired);
            };
            if hub != &view.original {
                return Err(Error::AuthorityExpired);
            }
            let row = view
                .status
                .workers
                .iter()
                .find(|row| {
                    row.membership.grant.role == Role::Worker
                        && row.membership.grant.endpoint == endpoint
                        && row.membership.revoked.is_none()
                        && row.adopted_generation == Some(hub.generation)
                })
                .ok_or(Error::Denied)?;
            (
                hub.clone(),
                view.status.membership_revision,
                row.membership.grant.worker_epoch.ok_or(Error::Denied)?,
            )
        };
        let current = self.trust.view().ok_or(Error::AuthorityExpired)?;
        if current.owner != view.owner
            || current.original != view.original
            || current.status.coordinator != view.status.coordinator
            || current.grant != view.grant
            || current.status.membership_revision != view.status.membership_revision
            || self.completed.borrow().is_some()
        {
            return Err(Error::StaleReview);
        }
        Ok(MobileFleetWorkerProof {
            origin: self.source.public.clone(),
            worker: worker(&endpoint, false, Some(hub.generation)),
            coordinator_node: hub.endpoint.node,
            coordinator_pin: hex::encode(hub.endpoint.fingerprint),
            coordinator_onion: hub.endpoint.onion,
            coordinator_generation: hub.generation,
            membership_revision: revision,
            worker_epoch: epoch.get(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_onion::{OnionServer, OnionServerConfig};

    #[test]
    fn imported_worker_requires_exact_independent_key_and_separate_session_service()
    -> std::result::Result<(), Box<dyn std::error::Error>> {
        let directory = tempfile::tempdir()?;
        let service = |name| {
            let root = directory.path().join(name);
            OnionServer::provision_identity(&OnionServerConfig::new(
                root.join("state"),
                root.join("cache"),
            ))
        };
        let session = service("session")?;
        let control = service("control")?;
        let (enrolled, _) = crate::identity::restore_identity(&[9; 32], "Worker".into())?;
        let pin = node_key_fingerprint(&hex::decode(&enrolled.public_key_hex)?)
            .ok_or("Worker test key is invalid")?;
        let mut profile = ServerProfile {
            version: 1,
            label: enrolled.label,
            endpoint: String::new(),
            server_node_id: enrolled.node_id.clone(),
            server_public_key_hex: enrolled.public_key_hex,
            onion: Some(session.to_string()),
            admin_url: None,
            owner_status_hub: None,
        };
        let mut worker = MobileFleetHubWorker {
            node: enrolled.node_id,
            pin: hex::encode(pin),
            onion: control.to_string(),
            revoked: false,
            adopted_generation: Some(5),
        };
        assert_eq!(binding(&profile, &worker)?.onion, control.to_string());
        worker.pin = "0".repeat(64);
        assert!(matches!(
            binding(&profile, &worker),
            Err(Error::InvalidWorkerProfile)
        ));
        worker.pin = hex::encode(pin);
        profile.onion =
            Some(harw_onion::OnionLocator::new(control.host(), control.port() + 1)?.to_string());
        assert!(matches!(
            binding(&profile, &worker),
            Err(Error::InvalidWorkerProfile)
        ));
        Ok(())
    }
}
