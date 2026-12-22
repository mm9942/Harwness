//! Who did one piece of work, who asked for it and what it used. Every part is
//! a recorded fact, and a part without a record stays unknown. Names are
//! resolved at read time, only from the catalog and devices of the owner.

use harw_job_store::RecordStore;
use harw_node_listener::{DeviceRegistry, RegistryScan};
use harw_protocol::uia::{
    AssistantInstanceKey, AssistantInstanceRef, AssistantWorkAttribution, AssistantWorkDetail,
    AssistantWorkParty as Party, AssistantWorkResultRef, AssistantWorkState as State,
    AssistantWorkUsage, is_safe_display_name,
};
use harw_session_host::HostError;
use harw_types::{DeviceId, NodeId, TenantId, WorkId};
use jiff::SignedDuration;
use serde::Deserialize;

use super::{
    Visit,
    recorded::{Facts, FactsByWork},
};
use crate::{
    job_worker::measured_tokens,
    personal_uia_capabilities::activity::{
        ApprovedWorkDriver,
        list::{WorkItem, WorkTarget},
    },
    personal_uia_lifecycle::hosted_here,
};

const CYCLES: &str = "personal-intent-cycles";
const MAX_SIDECAR: usize = 8 * 1024;
const MAX_REGISTRY_BYTES: usize = 1024 * 1024;
const MAX_LABEL_BYTES: usize = 256;

/// The parts of a prepared cycle that name its approving device.
#[derive(Deserialize)]
struct Cycle {
    binding: CycleBinding,
}

#[derive(Deserialize)]
struct CycleBinding {
    instance: AssistantInstanceRef,
    device: DeviceId,
}

/// The same rule as for the labels of the device list.
fn label(text: &str) -> Option<String> {
    let valid = !text.is_empty()
        && text.trim() == text
        && text.len() <= MAX_LABEL_BYTES
        && !text.chars().any(|ch| {
            ch.is_control()
                || matches!(
                    ch,
                    '\u{061c}'
                        | '\u{200e}'..='\u{200f}'
                        | '\u{2028}'..='\u{202e}'
                        | '\u{2066}'..='\u{206f}'
                )
        });
    valid.then(|| text.to_owned())
}

/// The stored label of an unrevoked device. One unreadable line refuses all.
fn device_label(scan: &RegistryScan, device: &DeviceId, tenant: &TenantId) -> Option<String> {
    if !scan.rejected.is_empty() {
        return None;
    }
    scan.records
        .iter()
        .find(|row| row.device == *device && row.tenant == *tenant && !row.revoked)
        .and_then(|row| label(&row.label))
}

/// Only for a row that this answer lists as well.
fn parent(items: &[WorkItem], item: &WorkItem, facts: &Facts) -> Option<String> {
    let target = facts.parent.as_ref()?;
    items
        .iter()
        .find(|other| other.target == *target && other.row.work != item.row.work)
        .map(|other| other.row.work.clone())
}

/// `party` resolves the current name of one assistant.
fn attributed(
    facts: &Facts,
    parent_work: Option<String>,
    party: impl Fn(&AssistantInstanceRef) -> Party,
) -> AssistantWorkAttribution {
    AssistantWorkAttribution {
        executor: Some(party(&facts.recipient)),
        initiator: Some(party(&facts.issuer)),
        purpose: Some(facts.purpose.to_owned()),
        budget: facts.budget,
        usage: facts.usage,
        parent_work,
    }
}

fn wall_seconds(wall: SignedDuration) -> Option<u64> {
    u64::try_from(wall.as_secs()).ok()
}

/// None if neither part is known.
fn used(tokens: Option<u64>, wall_seconds: Option<u64>) -> Option<AssistantWorkUsage> {
    (tokens.is_some() || wall_seconds.is_some()).then(|| AssistantWorkUsage {
        tokens,
        wall_seconds,
        ..AssistantWorkUsage::default()
    })
}

impl Visit<'_> {
    pub(super) fn attribute(
        &self,
        items: &[WorkItem],
        item: &WorkItem,
        facts: &FactsByWork,
        detail: &mut AssistantWorkDetail,
    ) -> Result<(), HostError> {
        let attribution = match facts.get(&item.row.work) {
            Some(facts) => {
                if detail.row.state == State::Completed {
                    detail.result = facts.result.map(|digest| AssistantWorkResultRef {
                        digest,
                        revision: detail.row.revision,
                        requires_owner_acceptance: false,
                    });
                }
                let party = |assistant: &AssistantInstanceRef| {
                    self.assistant(&assistant.key, &assistant.coordinator.node)
                };
                attributed(facts, parent(items, item, facts), party)
            }
            None => self.own(item)?,
        };
        detail.attribution = Some(attribution);
        Ok(())
    }

    /// Work of the listed assistant itself.
    fn own(&self, item: &WorkItem) -> Result<AssistantWorkAttribution, HostError> {
        let record = self.record;
        let mut found = AssistantWorkAttribution {
            executor: Some(self.assistant(&record.instance, &record.coordinator_node)),
            initiator: None,
            purpose: None,
            budget: None,
            usage: None,
            parent_work: None,
        };
        let (work, device) = match &item.target {
            WorkTarget::Driver { job } => (job, self.driver_device(job)),
            WorkTarget::Cycle { job, .. } => (job, self.cycle_device(job)),
            _ => return Ok(found),
        };
        found.initiator = device.map(|device| Party::Device {
            label: self.device(&device),
        });
        let jobs = &self.fleet.jobs;
        let tokens = measured_tokens(jobs, work);
        // Read last. A job that moved on in the meantime mixes two states.
        let job = jobs.get(work)?;
        if job.revision != item.row.revision {
            return Err(HostError::Busy("Personal UIA work is changing".into()));
        }
        let (budget, usage) = (&job.job.budget, &job.job.usage);
        found.budget = used(budget.max_tokens, budget.max_wall.and_then(wall_seconds));
        // Zero can mean that nobody measured the time.
        let wall = Some(usage.wall).filter(|wall| *wall > SignedDuration::ZERO);
        found.usage = used(tokens, wall.and_then(wall_seconds));
        Ok(found)
    }

    /// The device whose approval started the job.
    fn driver_device(&self, work: &WorkId) -> Option<DeviceId> {
        let fleet = self.fleet;
        ApprovedWorkDriver::read(
            &self.mounted.source.directory,
            self.record,
            &fleet.jobs,
            work,
            |device| {
                fleet
                    .membership
                    .owner_provisioning_membership(device)
                    .map_err(|_| HostError::NotFound)
            },
        )
        .ok()
        .map(|driver| driver.origin_member().device.clone())
    }

    /// The device that a prepared cycle is bound to.
    fn cycle_device(&self, work: &WorkId) -> Option<DeviceId> {
        let store = RecordStore::<()>::open_existing_ambient(self.fleet.jobs.root()).ok()??;
        let bytes = store
            .read_sidecar(CYCLES, work.as_str())
            .ok()?
            .filter(|bytes| bytes.len() <= MAX_SIDECAR)?;
        let Cycle { binding } = serde_json::from_slice(&bytes).ok()?;
        (binding.instance.key == self.record.instance).then_some(binding.device)
    }

    /// The label of a device that provably still belongs to this owner. Its ID
    /// is never sent.
    fn device(&self, device: &DeviceId) -> Option<String> {
        let scope = &self.record.instance.scope;
        let member = self
            .fleet
            .membership
            .owner_provisioning_membership(device)
            .ok()?;
        if member.user_id != scope.user_id || member.tenant != scope.tenant {
            return None;
        }
        let scan = DeviceRegistry::new(&self.mounted.source.remote)
            .scan_bounded(MAX_REGISTRY_BYTES)
            .ok()?;
        device_label(&scan, device, &scope.tenant)
    }

    /// The recorded identity, with a name if the catalog here resolves it.
    fn assistant(&self, key: &AssistantInstanceKey, node: &NodeId) -> Party {
        Party::Assistant {
            instance: Some(key.instance_id.clone()),
            name: self.name(key, node),
            node: Some(node.clone()),
        }
    }

    /// The current name of an active assistant of the same owner on this
    /// gateway. Reading it changes nothing.
    fn name(&self, key: &AssistantInstanceKey, node: &NodeId) -> Option<String> {
        if key.scope != self.record.instance.scope {
            return None;
        }
        let mounted = self
            .fleet
            .instances
            .values()
            .find(|mounted| mounted.source.instance.key == *key)?;
        let record = self.fleet.catalog.read(key).ok()??;
        if !record.is_active()
            || record.instance != *key
            || record.coordinator_node != *node
            || !hosted_here(&mounted.source.home, &record)
            || mounted.instance.require_pinned_directory().is_err()
        {
            return None;
        }
        let persona = crate::personal_uia_persona::peek(&mounted.source.directory, &record).ok()?;
        persona
            .fields
            .name()
            .filter(|name| is_safe_display_name(name))
            .and_then(label)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroU64;

    use harw_node_listener::{DeviceRecord, RejectedLine};
    use harw_plan_bridge::team_contribution::ContributionStatus;
    use harw_protocol::uia::{
        AssistantPresence, AssistantPresenceState, AssistantWorkListAction, AssistantWorkListReply,
        AssistantWorkListRequest, AssistantWorkListResult, DefinitionRef,
    };
    use harw_types::{ContentDigest, PermissionTier};

    use super::super::recorded::tests::{TestResult, at, entry, instance, listed, verified};
    use super::*;

    /// Only `first` has a name here.
    fn party(assistant: &AssistantInstanceRef) -> Party {
        let id = &assistant.key.instance_id;
        Party::Assistant {
            instance: Some(id.clone()),
            name: (id.as_str() == "first").then(|| "Ada".into()),
            node: Some(assistant.coordinator.node.clone()),
        }
    }

    #[test]
    fn a_name_is_shown_only_if_it_was_resolved_and_the_answer_is_valid() -> TestResult {
        let (all, known) = listed(&instance("second")?.key, &[entry("one", verified())?])?;
        let item = &all.items[0];
        let facts = known.get(&item.row.work).ok_or("facts")?;
        let found = attributed(facts, None, party);
        assert!(matches!(
            &found.initiator,
            Some(Party::Assistant { name: Some(name), .. }) if name == "Ada"
        ));
        assert!(matches!(
            &found.executor,
            Some(Party::Assistant { instance: Some(id), name: None, node: Some(_) })
                if id.as_str() == "second"
        ));
        assert_eq!(found.purpose.as_deref(), Some("analysis"));

        let request = AssistantWorkListRequest {
            instance: instance("second")?,
            definition: DefinitionRef {
                id: "fixture.personal@1".into(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"definition"),
            },
            config_revision: NonZeroU64::MIN,
            grant_revision: NonZeroU64::MIN,
            action: AssistantWorkListAction::Detail {
                work: item.row.work.clone(),
            },
        };
        let detail = AssistantWorkDetail {
            row: item.row.clone(),
            history: Vec::new(),
            summary: None,
            plan: None,
            evidence: Vec::new(),
            result: facts.result.map(|digest| AssistantWorkResultRef {
                digest,
                revision: item.row.revision,
                requires_owner_acceptance: false,
            }),
            open: None,
            attribution: Some(found),
            gaps: Vec::new(),
        };
        let reply = AssistantWorkListReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at: at(100)?,
            expires_at: at(190)?,
            presence: AssistantPresence {
                state: AssistantPresenceState::Idle,
                since: None,
                reason: None,
                work: None,
            },
            result: AssistantWorkListResult::Detail {
                detail: Box::new(detail),
            },
        };
        reply.validate_for(&request)?;
        let text = serde_json::to_string(&reply)?;
        assert!(!text.contains("Secret brief") && !text.contains("request-1"));
        Ok(())
    }

    #[test]
    fn a_parent_is_named_only_while_its_row_is_listed() -> TestResult {
        let entries = [
            entry("child", ContributionStatus::Pending)?,
            entry("parent", verified())?,
        ];
        let (all, known) = listed(&instance("first")?.key, &entries)?;
        let (child, above) = (&all.items[0], &all.items[1]);
        let mut facts = known.get(&child.row.work).cloned().ok_or("facts")?;
        assert!(parent(&all.items, child, &facts).is_none());
        facts.parent = Some(above.target.clone());
        assert_eq!(
            parent(&all.items, child, &facts).as_ref(),
            Some(&above.row.work)
        );
        assert!(parent(&all.items[..1], child, &facts).is_none());
        // Work is never part of itself.
        facts.parent = Some(child.target.clone());
        assert!(parent(&all.items, child, &facts).is_none());
        Ok(())
    }

    #[test]
    fn only_a_current_and_readable_device_has_a_label() -> TestResult {
        let device = DeviceId::try_from_str("phone")?;
        let tenant = TenantId::try_from_str("fixture-tenant")?;
        let mut scan = RegistryScan {
            records: vec![DeviceRecord {
                node_id: NodeId::try_from_str("phone-node")?,
                device: device.clone(),
                tenant: tenant.clone(),
                tier: PermissionTier::Owner,
                revoked: false,
                label: "Phone".into(),
                approve_optin: true,
            }],
            ..RegistryScan::default()
        };
        assert_eq!(
            device_label(&scan, &device, &tenant).as_deref(),
            Some("Phone")
        );
        let other = TenantId::try_from_str("other-tenant")?;
        assert!(device_label(&scan, &device, &other).is_none());
        scan.records[0].label = "Phone\u{202e}".into();
        assert!(device_label(&scan, &device, &tenant).is_none());
        scan.records[0].label = "Phone".into();
        scan.rejected.push(RejectedLine {
            line: 2,
            text: "damaged".into(),
        });
        assert!(device_label(&scan, &device, &tenant).is_none());
        scan.rejected.clear();
        scan.records[0].revoked = true;
        assert!(device_label(&scan, &device, &tenant).is_none());
        Ok(())
    }

    #[test]
    fn use_without_any_measurement_is_not_known() -> TestResult {
        assert!(used(None, None).is_none());
        let tokens = used(Some(0), None).ok_or("usage")?;
        assert_eq!((tokens.tokens, tokens.wall_seconds), (Some(0), None));
        assert_eq!(wall_seconds(SignedDuration::from_secs(90)), Some(90));
        Ok(())
    }
}
