//! The shared carrier checks the owner, live grant and coordinator. This
//! provider additionally requires the independently enrolled device and
//! the locally approved project selection, also on the delivery path.
use harw_protocol::{
    PortError,
    uia::{AssistantPlanningReply, AssistantPlanningRequest, AssistantPlanningResult as Reply},
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantPlanningProvider, HostError,
    uia_catalog::PersonalUiaRecord,
};
use jiff::Timestamp;

use super::super::planning::Selection;
use super::{Fleet, Opened, Source, Witness};

type Projection = (AssistantPlanningReply, Box<dyn AssistantNotebookWitness>);

impl AssistantPlanningProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantPlanningRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self.0.get(admission.instance()).ok_or(HostError::Revoked)?;
        let opened = source.open(
            record,
            admission.member(),
            admission.grant_revision(),
            admission.expires_at(),
        )?;
        source.planning(opened, record, request, admission.expires_at(), attached)
    }
}

impl Source {
    fn planning(
        &self,
        opened: Opened<'_>,
        record: &PersonalUiaRecord,
        request: &AssistantPlanningRequest,
        expires_at: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let Opened {
            session,
            snapshot,
            binding,
            ..
        } = opened;
        if request.instance != self.instance
            || request.config_revision != record.config_revision
            || request.definition != record.definition
            || !record.is_active()
        {
            return Err(HostError::Revoked);
        }
        let grant = session
            .state
            .planning
            .iter()
            .find(|row| row.binding == binding)
            .ok_or(HostError::Revoked)?;
        let checked_at = Timestamp::now();
        let result = grant.visit(
            &self.home,
            &self.profile,
            request,
            checked_at,
            expires_at,
            &|| {
                self.current().is_ok()
                    && snapshot.confirm(&self.directory).is_ok()
                    && attached()
                    && Timestamp::now() < expires_at
            },
        )?;
        let until = match &result {
            Reply::Review { review_until, .. } | Reply::ReviewActivation { review_until, .. } => {
                *review_until
            }
            _ => expires_at,
        };
        // The bare answer after an activation belongs to a release that already ended.
        let selection = matches!(
            result,
            Reply::View { .. }
                | Reply::Review { .. }
                | Reply::ReviewActivation { .. }
                | Reply::Draft { draft: Some(_), .. }
                | Reply::Draft {
                    create_expected: Some(_),
                    ..
                }
        )
        .then(|| grant.selection.clone());
        let reply = AssistantPlanningReply {
            instance: self.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: binding.grant_revision,
            sharing_revision: grant.revision,
            checked_at,
            expires_at,
            writable: grant.writable,
            result,
        };
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        self.current()?;
        snapshot.confirm(&self.directory)?;
        if !attached() || Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: self.clone(),
            snapshot,
            until,
        };
        Ok((reply, Box::new(PlanningWitness { witness, selection })))
    }
}

struct PlanningWitness {
    witness: Witness,
    selection: Option<Selection>,
}

impl AssistantNotebookWitness for PlanningWitness {
    fn while_current(
        &self,
        transmit: &mut dyn FnMut() -> Result<(), PortError>,
    ) -> Result<(), PortError> {
        self.witness.while_current(&mut || {
            let Some(selection) = &self.selection else {
                return transmit();
            };
            let source = &self.witness.source;
            selection
                .while_current(
                    &source.home,
                    &source.profile,
                    &source.instance.key.scope.tenant,
                    || {
                        source.current().map_err(|_| PortError::Revoked)?;
                        if Timestamp::now() >= self.witness.until {
                            return Err(PortError::Revoked);
                        }
                        transmit()
                    },
                )
                .map_err(|_| PortError::Revoked)?
        })
    }
}

#[cfg(test)]
pub(crate) fn planning_fixture(
    home: &std::path::Path,
    target: &crate::personal_uia_grant::Target,
    sharing_revision: Option<std::num::NonZeroU64>,
    action: harw_protocol::uia::AssistantPlanningAction,
    attached: &dyn Fn() -> bool,
) -> Result<Projection, HostError> {
    use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
    super::super::authorized_owner(home, target, None, |owner| {
        let instance = AssistantInstanceRef {
            key: owner.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: owner.record.coordinator_node.clone(),
                key_fingerprint: owner.record.coordinator_key,
                epoch: owner.epoch,
            },
        };
        let source = Source {
            home: home.to_owned(),
            remote: target.remote_dir().to_owned(),
            profile: target.profile_name().to_owned(),
            identity: target.directory_identity()?,
            instance: instance.clone(),
            directory: std::sync::Arc::new(owner.dir.try_clone()?),
        };
        let request = AssistantPlanningRequest {
            instance,
            definition: owner.record.definition.clone(),
            config_revision: owner.record.config_revision,
            grant_revision: owner.grant.revision,
            sharing_revision,
            action,
        };
        let opened = source.open(
            owner.record,
            target.member(),
            owner.grant.revision,
            owner.grant.expires_at,
        )?;
        source.planning(
            opened,
            owner.record,
            &request,
            owner.grant.expires_at,
            attached,
        )
    })
}
