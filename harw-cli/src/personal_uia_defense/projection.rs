//! Optional advice for a currently authenticated Owner-reader. A projection
//! uses the same primary, policy and verified export as the local assistant.
//! Neither free text nor analysis inputs are part of these rows.

use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    num::NonZeroU64,
};

use harw_session_host::{membership::VerifiedUserMembership, uia_catalog::PersonalUiaRecord};

use super::{
    state::{self, Principal},
    *,
};

pub(crate) struct AssignedSource {
    frame: Frame,
    installation: Installation,
    assignments: BTreeMap<String, state::Pinned>,
}

pub(crate) struct Reader<'a> {
    pub record: &'a PersonalUiaRecord,
    pub member: &'a VerifiedUserMembership,
    pub epoch: NonZeroU64,
    pub name: &'a str,
    pub until: i64,
}

/// Names the source of a snapshot by the live epoch. Its assignments can stem
/// from different starts of the same host, its rows share one source.
fn source_digest(
    principal: &Principal,
    epoch: NonZeroU64,
    source: &Installation,
) -> Result<ContentDigest> {
    let coordinator = CoordinatorRef {
        epoch,
        ..principal.assistant.coordinator.clone()
    };
    digest(&(
        "harw.dod.assignment.source.v1",
        &principal.assistant.key.scope,
        &coordinator,
        source,
    ))
}

impl AssignedSource {
    /// Keep the exact assignment writer excluded while publishing a private
    /// overview. This inspects only sealed local grants, never finding text.
    pub(crate) fn overview_pin(
        directory: &File,
        reader: Reader<'_>,
        row: &dod::AssignedIncident,
    ) -> Result<Box<dyn Send + Sync>> {
        let scope = &reader.record.instance.scope;
        let (slot, saved) =
            state::covering(directory, scope, &row.rule, now())?.ok_or(HostError::Revoked)?;
        let pin = state::Pinned::hold(directory, slot, saved)?;
        let assigned = pin.state.assignment.as_ref().ok_or(HostError::Revoked)?;
        let principal = assigned.rebind(reader.record, reader.member, reader.epoch)?;
        let assignment = pin.state.current(&principal)?;
        if !assignment.covers_rule(&row.rule) {
            return Err(HostError::Revoked);
        }
        let grant = assignment.grant.as_ref().ok_or(HostError::Revoked)?;
        let source = source_digest(&principal, reader.epoch, &assignment.source)?;
        if source.to_string() != row.source
            || principal.assistant.key.instance_id.as_str() != row.assistant_instance
            || reader.name != row.assistant_name
            || reader.epoch.get() != row.coordinator_epoch
            || row.assignment_revision != assignment.revision.get()
            || row.grant_revision != grant.revision.get()
            || row.expires_unix <= now()
            || row.expires_unix
                > reader
                    .until
                    .min(grant.expires_unix)
                    .min(assignment.expires_unix)
            || (!grant.orient && row.advice != dod::AssignmentAdvice::MonitorOnly)
        {
            return Err(HostError::Revoked);
        }
        Ok(Box::new(pin))
    }

    /// `live` are the instances of this host with their live epoch.
    pub(crate) fn admitted(
        directory: &File,
        member: &VerifiedUserMembership,
        live: &[AssistantInstanceRef],
        record: impl Fn(&AssistantInstanceRef) -> Result<Option<PersonalUiaRecord>>,
    ) -> Result<bool> {
        for assignment in Principal::assigned(directory, member)? {
            let Some(instance) = live.iter().find(|instance| assignment.serves(instance)) else {
                continue;
            };
            let Some(current) = record(instance)? else {
                continue;
            };
            if current.is_active()
                && assignment.principal
                    == assignment.rebind(&current, member, instance.coordinator.epoch)?
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn open(
        snapshot: &Snapshot,
        directory: &File,
        member: &VerifiedUserMembership,
        candidates: &[&AssistantInstanceRef],
    ) -> Result<Option<Self>> {
        if !snapshot.installed || snapshot.findings.is_empty() || !snapshot.assignments.is_empty() {
            return Err(HostError::Revoked);
        }
        let Some(first) = candidates.first() else {
            return Ok(None);
        };
        let scope = &first.key.scope;
        if scope.user_id != member.user_id
            || scope.tenant != member.tenant
            || candidates.iter().any(|entry| &entry.key.scope != scope)
        {
            return Err(HostError::Revoked);
        }
        // One live assignment per rule and Owner, irrespective of how many
        // assistants are installed. Never enumerate local policy files.
        let mut assignments = BTreeMap::new();
        let rules: BTreeSet<_> = snapshot
            .findings
            .iter()
            .filter(|row| row.record_digest.is_some() && valid_rule(&row.rule))
            .map(|row| &row.rule)
            .collect();
        for rule in rules {
            let Some((name, saved)) = state::covering(directory, scope, rule, now())? else {
                continue;
            };
            let Some(a) = &saved.assignment else {
                continue;
            };
            if a.principal.device != member.device
                || !a.covers_rule(rule)
                || !candidates.iter().any(|instance| a.serves(instance))
                || !a
                    .grant
                    .as_ref()
                    .is_some_and(|grant| now() < grant.expires_unix)
            {
                continue;
            }
            assignments.insert(rule.clone(), state::Pinned::hold(directory, name, saved)?);
        }
        if assignments.is_empty() {
            return Ok(None);
        }
        let source = DodSystemSource::open().map_err(|_| HostError::Revoked)?;
        let frame = Frame {
            source,
            snapshot: snapshot.clone(),
        };
        let installation = frame.installation()?;
        frame.revalidate(&installation)?;
        Ok(Some(Self {
            frame,
            installation,
            assignments,
        }))
    }

    pub(crate) fn covers(&self, instance: &AssistantInstanceRef) -> bool {
        self.assignments.values().any(|pin| {
            pin.state
                .assignment
                .as_ref()
                .is_some_and(|a| a.serves(instance))
        })
    }

    pub(crate) fn confirm(&self, directory: &File) -> Result<()> {
        for pin in self.assignments.values() {
            pin.confirm(directory)?;
        }
        self.frame.revalidate(&self.installation)
    }

    pub(crate) fn project(
        &self,
        directory: &File,
        reader: Reader<'_>,
        output: &mut Vec<dod::AssignedIncident>,
    ) -> Result<()> {
        // The gateway's bounded page supplies candidate coordinates only.
        // Never interpret a summary, path, argv or externally provided rule.
        for row in &self.frame.snapshot.findings {
            if output.len() >= dod::MAX_ASSIGNED_INCIDENTS {
                break;
            }
            let (Some(sentinel), Some(sequence), Some(record_digest)) =
                (&row.instance, row.sequence, &row.record_digest)
            else {
                continue;
            };
            let Some(pin) = self.assignments.get(&row.rule) else {
                continue;
            };
            let Some(assigned) = &pin.state.assignment else {
                continue;
            };
            let principal = assigned.rebind(reader.record, reader.member, reader.epoch)?;
            let Ok(a) = pin.state.current(&principal) else {
                continue;
            };
            let Some(grant) = &a.grant else {
                continue;
            };
            // A row is only valid for a day, the right behind it can last
            // longer. Relative to the snapshot, as every reader checks it.
            let until = reader
                .until
                .min(grant.expires_unix)
                .min(a.expires_unix)
                .min(horizon(self.frame.snapshot.as_of_unix));
            if a.source != self.installation || now() >= until {
                continue;
            }
            let occurrence = DodOccurrence {
                finding_id: row.id.clone(),
                sentinel: sentinel.clone(),
                sequence,
                record_digest: record_digest.clone(),
            };
            let Ok(incident) = exact_incident(&occurrence) else {
                continue;
            };
            let duty = if grant.orient {
                DodReadDuty::Orient
            } else {
                DodReadDuty::Monitor
            };
            let observation = a.policy_for(duty, &row.rule)?.read_incident(
                incident,
                self.frame.source.verified_export(),
                OffsetDateTime::now_utc,
                |scope| {
                    self.frame.revalidate(&self.installation).ok()?;
                    pin.confirm(directory).ok()?;
                    Some(CurrentDodReadGrant {
                        scope: scope.clone(),
                        export_identity: a.source.identity,
                        expires_at: OffsetDateTime::from_unix_timestamp(until).ok()?,
                    })
                },
            );
            let Ok(observation) = observation else {
                continue;
            };
            // Only the verified record names the sensor of this finding.
            let finding = DodFinding {
                rule: &observation.rule,
                sensor: observation.sensor.as_deref(),
            };
            let needed = grant.orient.then_some(Duty::Orient);
            if a.authorize_duty(&principal, needed, &finding, now()).is_err() {
                continue;
            }
            let Ok(evidence) = Evidence::project(&self.frame, observation) else {
                continue;
            };
            let (advice, ticket, expires_unix) =
                guidance(self.frame.inbox()?, grant, &evidence, until);
            let assistant = &principal.assistant;
            let source = source_digest(&principal, reader.epoch, &self.installation)?;
            output.push(dod::AssignedIncident {
                finding_id: evidence.finding,
                record_digest: evidence.record.to_string(),
                rule: row.rule.clone(),
                assistant_instance: assistant.key.instance_id.as_str().to_owned(),
                assistant_name: reader.name.to_owned(),
                source: source.to_string(),
                coordinator_epoch: reader.epoch.get(),
                sentinel: evidence.position.instance,
                sequence,
                assignment_revision: a.revision.get(),
                grant_revision: grant.revision.get(),
                expires_unix,
                advice,
                ticket,
            });
        }
        Ok(())
    }
}

fn guidance(
    inbox: &dod::InboxPage,
    grant: &Grant,
    evidence: &Evidence,
    until: i64,
) -> (dod::AssignmentAdvice, Option<dod::QuestionTicket>, i64) {
    use dod::AssignmentAdvice::{AwaitingOwner, InspectControls, MonitorOnly, ReviewCoverage};
    if !grant.orient {
        return (MonitorOnly, None, until);
    }
    if evidence.gap {
        return (ReviewCoverage, None, until);
    }
    if evidence.terminal.is_none()
        && let Some(ticket) = &evidence.ticket
        && let Some(question) = inbox.questions.iter().find(|q| q.ticket == *ticket)
        && ticket.owner_epoch == inbox.owner_epoch
        && question.expires_unix > now()
    {
        return (
            AwaitingOwner,
            Some(ticket.clone()),
            until.min(question.expires_unix),
        );
    }
    let advice = if evidence.coverage_incomplete || !evidence.sensor_bound {
        ReviewCoverage
    } else if grant.recommend && evidence.live.is_some() {
        InspectControls
    } else {
        MonitorOnly
    };
    (advice, None, until)
}

#[cfg(test)]
mod tests {
    use super::state::fixture;
    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn granted(directory: &File, principal: &Principal, end: i64) -> TestResult {
        let state = fixture::put(directory, principal, None, end)?;
        let next = state.granted(principal, &[Duty::Orient], end, now())?;
        let name = principal.slot()?;
        let rule = principal.rule.clone();
        Locked::at(directory, principal.clone(), state, name, rule).store(&next)?;
        Ok(())
    }

    #[test]
    fn only_a_lasting_assignment_admits_an_overview_after_a_restart() -> TestResult {
        let record = fixture::record()?;
        let member = fixture::member()?;
        let principal = Principal::bind(&record, &member, fixture::revision(5)?, "exec")?;
        let at = |epoch| -> TestResult<AssistantInstanceRef> {
            let mut instance = principal.assistant.clone();
            instance.coordinator.epoch = fixture::revision(epoch)?;
            Ok(instance)
        };
        let admitted = |directory: &File, live: AssistantInstanceRef, record: &PersonalUiaRecord| {
            AssignedSource::admitted(directory, &member, &[live], |_| Ok(Some(record.clone())))
        };

        let temp = tempfile::tempdir()?;
        let lasting = File::open(temp.path())?;
        granted(&lasting, &principal, unlimited())?;
        assert!(admitted(&lasting, at(5)?, &record)? && admitted(&lasting, at(9)?, &record)?);
        assert!(!admitted(&lasting, at(4)?, &record)?);
        let mut foreign = at(9)?;
        foreign.coordinator.key_fingerprint = [9; 32];
        assert!(!admitted(&lasting, foreign, &record)?);
        let mut paused = record.clone();
        paused.lifecycle.state = harw_session_host::uia_catalog::PersonalUiaState::Paused;
        assert!(!admitted(&lasting, at(9)?, &paused)?);

        let temp = tempfile::tempdir()?;
        let timed = File::open(temp.path())?;
        granted(&timed, &principal, now() + 600)?;
        assert!(admitted(&timed, at(5)?, &record)?);
        assert!(!admitted(&timed, at(9)?, &record)?);
        Ok(())
    }
}
