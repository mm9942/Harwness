//! Separate proof for each private delivery. A later discovery grant on
//! the same device cannot revive an earlier read.

use super::*;
use harw_session_host::dod_read::DodOverviewDelivery;
use harw_types::ContentDigest;

struct Binding {
    grant: AssistantDeviceGrant,
    record: PersonalUiaRecord,
    rows: Vec<AssignedIncident>,
}

impl AssignedRead {
    /// Resolve all lookup-only state on the original blocking read worker.
    /// The callback holds no file lock between network writes.
    pub(in crate::session_serve_remote) fn overview_proof(
        self: &Arc<Self>,
        host: &Arc<SessionHost>,
        member: &VerifiedUserMembership,
        rows: &[AssignedIncident],
    ) -> Result<(ContentDigest, DodOverviewDelivery), HostError> {
        if rows.is_empty() || rows.len() > harw_protocol::dod::MAX_ASSIGNED_INCIDENTS {
            return Err(HostError::Revoked);
        }
        let active = self.mount.active(host)?;
        let mut bindings = Vec::<Binding>::new();
        for row in rows {
            let mut candidates = active.iter().filter(|instance| {
                instance.key.instance_id.as_str() == row.assistant_instance
                    && instance.coordinator.epoch.get() == row.coordinator_epoch
                    && instance.key.scope.tenant == member.tenant
                    && instance.key.scope.user_id == member.user_id
            });
            let instance = candidates.next().ok_or(HostError::Revoked)?;
            if candidates.next().is_some() || row.ticket.is_some() {
                return Err(HostError::Revoked);
            }
            if let Some(binding) = bindings.iter_mut().find(|b| b.grant.instance == *instance) {
                binding.rows.push(row.clone());
                continue;
            }
            let grant = self.discover(instance, member)?.ok_or(HostError::Revoked)?;
            let record = self
                .catalog
                .read_for_coordinator(instance)?
                .ok_or(HostError::Revoked)?;
            record.require_active()?;
            bindings.push(Binding {
                grant,
                record,
                rows: vec![row.clone()],
            });
        }
        let evidence = bindings
            .iter()
            .map(|b| {
                (
                    &b.grant.instance,
                    b.grant.revision,
                    b.grant.expires_at,
                    &b.record,
                )
            })
            .collect::<Vec<_>>();
        let evidence = serde_json::to_vec(&("harw.dod.overview.advisories/v1", evidence))
            .map_err(|_| HostError::Revoked)?;
        let host = Arc::downgrade(host);
        let source = Arc::downgrade(self);
        let member = member.clone();
        let delivery: DodOverviewDelivery = Arc::new(move |write| {
            let host = host.upgrade().ok_or(PortError::Revoked)?;
            let source = source.upgrade().ok_or(PortError::Revoked)?;
            let directory = open_private(&source.remote).map_err(|_| PortError::Revoked)?;
            if active_device(&source.remote, &member)?.tier != PermissionTier::Owner {
                return Err(PortError::Revoked);
            }
            let mut output = None;
            source.under_discovery(&directory, &bindings, &mut || {
                let active = source.mount.active(&host)?;
                let now = Timestamp::now();
                if output.is_some()
                    || bindings.iter().any(|binding| {
                        !active.contains(&binding.grant.instance)
                            || binding.grant.expires_at <= now
                            || binding
                                .rows
                                .iter()
                                .any(|row| row.expires_unix <= now.as_second())
                    })
                {
                    return Err(HostError::Revoked);
                }
                output = Some(write());
                Ok(())
            })?;
            output.ok_or(PortError::Revoked)?
        });
        Ok((ContentDigest::of(&evidence), delivery))
    }

    /// At most one binding per instance and sixteen rows across the visit.
    /// All locks here are nonblocking. Nothing survives a pending socket poll.
    fn under_discovery(
        &self,
        directory: &File,
        bindings: &[Binding],
        write: &mut dyn FnMut() -> Result<(), HostError>,
    ) -> Result<(), HostError> {
        let Some((binding, remaining)) = bindings.split_first() else {
            return write();
        };
        let grant = &binding.grant;
        let instance = &grant.instance;
        let record = &binding.record;
        self.catalog.with_current_delivery(instance, record, || {
            self.grants.with_current_delivery(
                instance,
                &grant.member,
                grant.revision,
                grant.expires_at,
                AssistantCapability::Discover,
                &mut || {
                    let view = self
                        .presentation
                        .read_presentation(instance, &grant.member, false)?
                        .filter(|view| {
                            view.instance == *instance
                                && view.definition == record.definition
                                && view.config_revision == record.config_revision
                        })
                        .ok_or(HostError::Revoked)?;
                    let mut pins = Vec::with_capacity(binding.rows.len());
                    for row in &binding.rows {
                        pins.push(AssignedSource::overview_pin(
                            directory,
                            AssignedReader {
                                record,
                                member: &grant.member,
                                epoch: instance.coordinator.epoch,
                                name: &view.display_name,
                                until: grant.expires_at.as_second(),
                            },
                            row,
                        )?);
                    }
                    self.under_discovery(directory, remaining, write)
                },
            )
        })
    }
}
