//! Optional owner-only incident projection. A source outage, an unavailable
//! profile or a concurrent policy writer removes guidance from this read.
//! Mandatory notifications and ordinary DoD access are independent.

mod overview;

use harw_protocol::dod::{AssignedIncident, Snapshot};
use harw_session_host::AssistantPresentationProvider;
use harw_types::PermissionTier;

use super::{events::EventMount, *};
use crate::{
    personal_uia_defense::{AssignedReader, AssignedSource},
    personal_uia_grant::active_device,
    personal_uia_provision::open_private,
};

pub(in crate::session_serve_remote) struct AssignedRead {
    mount: EventMount,
    remote: PathBuf,
    catalog: Arc<PersonalUiaCatalog>,
    grants: Arc<dyn AssistantGrantAuthority>,
    presentation: Arc<CatalogPersonalUiaPresentation>,
}

impl AssignedRead {
    pub(super) fn new(
        mount: EventMount,
        remote: &Path,
        catalog: Arc<PersonalUiaCatalog>,
        grants: Arc<dyn AssistantGrantAuthority>,
        presentation: Arc<CatalogPersonalUiaPresentation>,
    ) -> Self {
        Self {
            mount,
            remote: remote.to_owned(),
            catalog,
            grants,
            presentation,
        }
    }

    pub(in crate::session_serve_remote) fn append(
        &self,
        host: &SessionHost,
        member: &VerifiedUserMembership,
        snapshot: &mut Snapshot,
    ) {
        snapshot.assignments.clear();
        let Ok(rows) = self.project(host, member, snapshot) else {
            return;
        };
        snapshot.assignments = rows;
        if snapshot.validate().is_err() {
            snapshot.assignments.clear();
        }
    }

    /// Preflight a dedicated overview before touching the gateway export.
    /// Full alert reads have separate authority and always run independently.
    pub(in crate::session_serve_remote) fn admitted(
        &self,
        host: &SessionHost,
        member: &VerifiedUserMembership,
    ) -> Result<bool, HostError> {
        let directory = open_private(&self.remote)?;
        let _policy = lock_current_remote(&self.remote, &directory).map_err(HostError::Storage)?;
        if active_device(&self.remote, member)?.tier != PermissionTier::Owner {
            return Ok(false);
        }
        let active = self.mount.active(host)?;
        AssignedSource::admitted(&directory, member, |instance| {
            if !active.contains(instance) || self.discover(instance, member)?.is_none() {
                return Ok(None);
            }
            self.catalog.read_for_coordinator(instance)
        })
    }

    fn discover(
        &self,
        instance: &AssistantInstanceRef,
        member: &VerifiedUserMembership,
    ) -> Result<Option<AssistantDeviceGrant>, HostError> {
        if member.tenant != instance.key.scope.tenant
            || member.user_id != instance.key.scope.user_id
        {
            return Ok(None);
        }
        Ok(self
            .grants
            .current_grant(instance, member)?
            .filter(|grant| {
                &grant.instance == instance
                    && &grant.member == member
                    && grant.capabilities.contains(&AssistantCapability::Discover)
                    && grant.expires_at > Timestamp::now()
            }))
    }

    fn project(
        &self,
        host: &SessionHost,
        member: &VerifiedUserMembership,
        snapshot: &Snapshot,
    ) -> Result<Vec<AssignedIncident>, HostError> {
        let directory = open_private(&self.remote)?;
        let _policy = lock_current_remote(&self.remote, &directory).map_err(HostError::Storage)?;
        if active_device(&self.remote, member)?.tier != PermissionTier::Owner {
            return Err(HostError::Revoked);
        }
        let active = self.mount.active(host)?;
        let mut rows = Vec::new();
        let mut admitted = Vec::new();
        for instance in &active {
            let Some(grant) = self.discover(instance, member)? else {
                continue;
            };
            admitted.push((instance, grant));
        }
        let candidates: Vec<_> = admitted.iter().map(|(instance, _)| *instance).collect();
        let Some(source) = AssignedSource::open(snapshot, &directory, member, &candidates)? else {
            return Ok(rows);
        };
        let mut readers = Vec::new();
        for (instance, grant) in admitted {
            if !source.covers(instance) {
                continue;
            }
            let Some(record) = self.catalog.read_for_coordinator(instance)? else {
                continue;
            };
            record.require_active()?;
            let Some(view) = self
                .presentation
                .read_presentation(instance, member, false)?
            else {
                continue;
            };
            if view.instance != *instance
                || record.config_revision != view.config_revision
                || record.definition != view.definition
            {
                return Err(HostError::Revoked);
            }
            let prior = rows.len();
            source.project(
                &directory,
                AssignedReader {
                    record: &record,
                    member,
                    epoch: instance.coordinator.epoch,
                    name: &view.display_name,
                    until: grant.expires_at.as_second(),
                },
                &mut rows,
            )?;
            if rows.len() != prior {
                readers.push((instance, grant, record, view.display_name));
            }
        }
        if rows.is_empty() {
            return Ok(rows);
        }
        for (instance, grant, record, name) in readers {
            let current = self.discover(instance, member)?.ok_or(HostError::Revoked)?;
            if grant.revision != current.revision
                || grant.expires_at != current.expires_at
                || self.catalog.read_for_coordinator(instance)?.as_ref() != Some(&record)
                || !self
                    .presentation
                    .read_presentation(instance, member, false)?
                    .is_some_and(|view| {
                        view.instance == *instance
                            && view.display_name == name
                            && view.config_revision == record.config_revision
                    })
            {
                return Err(HostError::Revoked);
            }
        }
        source.confirm(&directory)?;
        if self.mount.active(host)? != active
            || rows
                .iter()
                .any(|row| row.expires_unix <= Timestamp::now().as_second())
        {
            return Err(HostError::Revoked);
        }
        Ok(rows)
    }
}
