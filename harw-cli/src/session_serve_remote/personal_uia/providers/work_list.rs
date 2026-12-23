//! Serves the read-only `WorkList` review of the mounted instances. The host
//! admits a review with the conversation right, so this provider additionally
//! proves the right to observe activity before it reads any source. Work with
//! other assistants needs the owner's own approving device on top of that.

mod attribution;
mod recorded;

use std::{
    collections::HashMap, num::NonZeroU64, os::fd::AsFd as _, path::Path, sync::Arc, time::Instant,
};

use harw_fsutil::open_dir_at;
use harw_protocol::{
    PortError,
    uia::{
        ASSISTANT_REVIEW_SECS, AssistantCapability, AssistantInstanceRef,
        AssistantWorkListAction as Action, AssistantWorkListReply as Reply,
        AssistantWorkListRequest as Request, AssistantWorkListResult as Outcome,
    },
};
use harw_session_host::{
    AssistantAdmission, AssistantGrantAuthority, AssistantNotebookWitness,
    AssistantWorkListProvider, HostError,
    membership::VerifiedUserMembership,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantStore,
};
use harw_session_store::JobStore;
use jiff::{SignedDuration, Timestamp};

use self::recorded::Recorded;
use super::{Mount, MountedInstance};
use crate::{
    admin::membership::Registry,
    personal_uia_capabilities::activity::list::{self, WorkSources},
    personal_uia_workbench::setup::{Source, identity},
};

type Projection = (Reply, Box<dyn AssistantNotebookWitness>);

struct Mounted {
    instance: MountedInstance,
    source: Source,
    grants: PersonalUiaGrantStore,
}

struct Fleet {
    instances: HashMap<AssistantInstanceRef, Mounted>,
    jobs: JobStore,
    catalog: Arc<PersonalUiaCatalog>,
    membership: Arc<Registry>,
}

pub(super) fn install(mount: &Mount<'_>) -> Result<(), HostError> {
    let identity = identity(mount.remote)?;
    let mut instances = HashMap::new();
    for mounted in mount.instances {
        let source = Source {
            home: mount.home.to_owned(),
            remote: mount.remote_dir.to_owned(),
            profile: mount.profile_name.to_owned(),
            identity,
            instance: mounted.instance.clone(),
            directory: Arc::clone(&mounted.instance_state),
        };
        let grants = PersonalUiaGrantStore::from_directory(
            open_dir_at(mounted.instance_state.as_fd(), Path::new("grants"))?,
            mounted.instance.clone(),
            mount.membership.clone(),
        )?
        .with_floor(crate::personal_uia_provision::open_private(
            &mount
                .remote_dir
                .join(crate::personal_uia_provision::STORE)
                .join("catalog"),
        )?)?;
        let entry = Mounted {
            instance: mounted.clone(),
            source,
            grants,
        };
        if instances.insert(mounted.instance.clone(), entry).is_some() {
            return Err(HostError::Revoked);
        }
    }
    mount.host.install_persistent_uia_work_list(Arc::new(Fleet {
        instances,
        jobs: JobStore::new(mount.profile),
        catalog: Arc::clone(mount.catalog),
        membership: Arc::clone(mount.membership),
    }))
}

impl AssistantWorkListProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let mounted = self
            .instances
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        request.validate().map_err(|_| HostError::Revoked)?;
        if !attached()
            || request.instance != mounted.source.instance
            || request.grant_revision != admission.grant_revision()
            || request.definition != record.definition
            || request.config_revision != record.config_revision
        {
            return Err(HostError::Revoked);
        }
        let visit = Visit {
            fleet: self,
            mounted,
            record,
            member: admission.member(),
            revision: admission.grant_revision(),
            expires_at: admission.expires_at(),
        };
        observed(
            &mounted.grants,
            &mounted.source.instance,
            visit.member,
            visit.revision,
            visit.expires_at,
            || visit.read(request, attached),
        )
    }
}

/// Run `read` only for a device that may observe activity right now. Every
/// refusal looks the same to the device.
fn observed<T>(
    grants: &dyn AssistantGrantAuthority,
    instance: &AssistantInstanceRef,
    member: &VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
    read: impl FnOnce() -> Result<T, HostError>,
) -> Result<T, HostError> {
    grants
        .with_current_delivery(
            instance,
            member,
            revision,
            expires_at,
            AssistantCapability::ObserveActivity,
            &mut || Ok(()),
        )
        .map_err(|error| match error {
            HostError::Busy(_) => error,
            _ => HostError::Denied("Personal UIA work list is unavailable".into()),
        })?;
    read()
}

struct Visit<'a> {
    fleet: &'a Fleet,
    mounted: &'a Mounted,
    record: &'a PersonalUiaRecord,
    member: &'a VerifiedUserMembership,
    revision: NonZeroU64,
    expires_at: Timestamp,
}

impl Visit<'_> {
    fn current(&self) -> Result<(), HostError> {
        let source = &self.mounted.source;
        let instance = &source.instance;
        if !self.record.is_active()
            || !self.record.lifecycle.visible_at(instance.coordinator.epoch)
            || self.record.instance != instance.key
            || self.record.coordinator_node != instance.coordinator.node
            || self.record.coordinator_key != instance.coordinator.key_fingerprint
            || self.record.canonical_session != self.mounted.instance.record.canonical_session
            || !crate::personal_uia_lifecycle::hosted_here(&source.home, self.record)
            || Timestamp::now() >= self.expires_at
        {
            return Err(HostError::Revoked);
        }
        self.mounted.instance.require_pinned_directory()?;
        source.current()
    }

    fn read(
        &self,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        self.current()?;
        let fleet = self.fleet;
        let started = Instant::now();
        let input = WorkSources {
            source: &self.mounted.source,
            record: self.record,
            member: self.member,
            grant_revision: self.revision,
            grant_expires_at: self.expires_at,
            instance_dir: &self.mounted.instance.directory,
            jobs: &fleet.jobs,
            new_work_paused: fleet
                .catalog
                .work_intake(self.record)
                .ok()
                .map(|intake| intake.paused),
        };
        let opened = Timestamp::now();
        let recorded = Recorded::read(self, opened, attached)?;
        let mut found = list::collect(&input, opened, attached)?;
        let facts = recorded.merge(&mut found);
        let presence = list::presence(
            &found.items,
            input.new_work_paused,
            self.record.model_route.is_some(),
            &found.gaps,
        );
        let result = match &request.action {
            Action::Page {
                state,
                after,
                limit,
            } => {
                let (rows, next) = list::page(
                    &found.items,
                    &self.record.instance,
                    *state,
                    after.as_deref(),
                    *limit,
                )?;
                Outcome::Page {
                    rows: rows.iter().map(|item| item.shown(&fleet.jobs)).collect(),
                    next,
                    gaps: found.gaps,
                }
            }
            Action::Detail { work } => {
                let item = list::resolve(&found.items, work)?;
                let mut detail = list::detail(&input, item, |device| {
                    fleet
                        .membership
                        .owner_provisioning_membership(device)
                        .map_err(|_| HostError::NotFound)
                })?;
                self.attribute(&found.items, item, &facts, &mut detail)?;
                Outcome::Detail {
                    detail: Box::new(detail),
                }
            }
        };
        let checked = found.checked_at;
        let until = checked
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?
            .min(self.expires_at);
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: self.revision,
            checked_at: checked,
            expires_at: until,
            presence,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        // The clock may not have moved back while the sources were read.
        if opened > checked
            || !attached()
            || self.current().is_err()
            || !fresh(started, checked, until)
        {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: self.mounted.source.clone(),
            record: self.record.clone(),
            schedules: found.schedules,
            started,
            checked,
            until,
        };
        Ok((reply, Box::new(witness)))
    }
}

/// `started` precedes the reads, so a slow read shortens the visible time.
fn fresh(started: Instant, checked: Timestamp, until: Timestamp) -> bool {
    let now = Timestamp::now();
    checked <= now
        && now < until
        && SignedDuration::try_from(started.elapsed())
            .is_ok_and(|age| age < until.duration_since(checked))
}

struct Witness {
    source: Source,
    record: PersonalUiaRecord,
    /// The notebook whose schedules are part of the answer.
    schedules: Option<Box<dyn AssistantNotebookWitness>>,
    started: Instant,
    checked: Timestamp,
    until: Timestamp,
}

impl AssistantNotebookWitness for Witness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        // The enclosing host guard rechecks membership, epoch, catalogue and
        // the device grant.
        if self.source.current().is_err()
            || !crate::personal_uia_lifecycle::hosted_here(&self.source.home, &self.record)
            || !fresh(self.started, self.checked, self.until)
        {
            return Err(PortError::Revoked);
        }
        match &self.schedules {
            Some(schedules) => schedules.while_current(transmit),
            None => transmit(),
        }
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, CoordinatorRef,
    };
    use harw_session_host::AssistantDeviceGrant;
    use harw_types::{DeviceId, NodeId, TenantId};

    use super::*;

    /// Grants exactly the listed capabilities.
    struct Grants(Vec<AssistantCapability>, bool);

    impl AssistantGrantAuthority for Grants {
        fn current_grant(
            &self,
            _instance: &AssistantInstanceRef,
            _member: &VerifiedUserMembership,
        ) -> Result<Option<AssistantDeviceGrant>, HostError> {
            Ok(None)
        }

        fn with_current_delivery(
            &self,
            _instance: &AssistantInstanceRef,
            _member: &VerifiedUserMembership,
            _revision: NonZeroU64,
            _expires_at: Timestamp,
            capability: AssistantCapability,
            deliver: &mut dyn FnMut() -> Result<(), HostError>,
        ) -> Result<(), HostError> {
            if self.1 {
                return Err(HostError::Busy("changing".into()));
            }
            if !self.0.contains(&capability) {
                return Err(HostError::Revoked);
            }
            deliver()
        }
    }

    #[test]
    fn a_device_without_the_observe_right_is_refused_before_any_source_is_read()
    -> Result<(), Box<dyn std::error::Error>> {
        let node = NodeId::try_from_str("coordinator")?;
        let tenant = TenantId::try_from_str("fixture-tenant")?;
        let instance = AssistantInstanceRef {
            key: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse("personal")?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: tenant.clone(),
                    user_id: "owner".into(),
                },
            },
            coordinator: CoordinatorRef {
                node,
                key_fingerprint: [1; 32],
                epoch: NonZeroU64::MIN,
            },
        };
        let member = VerifiedUserMembership {
            user_id: "owner".into(),
            tenant,
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [2; 32],
            issued_revision: 1,
        };
        let conversation = vec![
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ];
        let visit = |grants: &Grants| {
            let mut read = false;
            let answer = observed(
                grants,
                &instance,
                &member,
                NonZeroU64::MIN,
                Timestamp::MAX,
                || {
                    read = true;
                    Ok(())
                },
            );
            (answer, read)
        };
        let (answer, read) = visit(&Grants(conversation, false));
        assert!(matches!(answer, Err(HostError::Denied(_))) && !read);
        let (answer, read) = visit(&Grants(Vec::new(), true));
        assert!(matches!(answer, Err(HostError::Busy(_))) && !read);
        let (answer, read) = visit(&Grants(vec![AssistantCapability::ObserveActivity], false));
        assert!(answer.is_ok() && read);
        Ok(())
    }
}
