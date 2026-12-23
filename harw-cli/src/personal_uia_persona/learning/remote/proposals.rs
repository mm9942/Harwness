//! Convert a bounded, authenticated pending directive to a closed proposal.
//! Recheck the same event, current field and cursor on each decision.

use harw_protocol::uia::{
    AssistantLearningProposal as Proposal, AssistantLearningScope as Scope,
    AssistantLearningValue as Value, AssistantThreadId,
};

use super::super::may_teach;
use super::*;

type Outcome = (ResultRow, Snapshot, u64, Deadline);

fn value(value: PreferenceValue) -> Result<Value, HostError> {
    Ok(match value {
        PreferenceValue::Concise => Value::Concise,
        PreferenceValue::Detailed => Value::Detailed,
        PreferenceValue::Conversational => Value::Conversational,
        PreferenceValue::Formal => Value::Formal,
        PreferenceValue::Music => Value::Music,
        PreferenceValue::Science => Value::Science,
        PreferenceValue::Literature => Value::Literature,
        PreferenceValue::Art => Value::Art,
        PreferenceValue::VerifiedCheckpoint
        | PreferenceValue::EvidenceFirst
        | PreferenceValue::AttemptAware => return Err(HostError::Revoked),
    })
}

fn scope(scope: PreferenceScope) -> Scope {
    match scope {
        PreferenceScope::Instance => Scope::Instance,
        PreferenceScope::Converse => Scope::Converse,
        PreferenceScope::Explain => Scope::Explain,
        PreferenceScope::ExploreIdea => Scope::ExploreIdea,
        PreferenceScope::Draft => Scope::Draft,
        PreferenceScope::Plan => Scope::Plan,
    }
}

struct Pending {
    binding: ContentDigest,
    policy: Policy,
    event: Observation,
    thread: Option<AssistantThreadId>,
    message: ItemId,
    verdict: Verdict,
    proposal: Proposal,
}

/// Whether this device may decide on the preference messages of the policy.
pub(super) fn allowed(
    device: &Device<'_>,
    (snapshot, state): (&Snapshot, &State),
    base: &PersonalPersonaProjection,
    policy: Policy,
) -> Result<bool, HostError> {
    let slot = policy.slot;
    if slot.work()
        || policy.mode != Mode::Propose
        || state.pins.contains(&slot.field)
        || snapshot.fields.owner().owns(slot.field)
        || !base.permits_learning(slot.field, false)
        || policy.expires_at <= Timestamp::now()
        || policy.remaining == 0
    {
        return Ok(false);
    }
    device.approved(policy)
}

impl Review<'_> {
    fn allowed(&self, policy: Policy) -> Result<bool, HostError> {
        let device = Device {
            profile: &self.source.profile,
            identity: self.source.identity,
            member: self.admission.member(),
            record: self.record,
            grant: self.admission.grant_revision(),
            expires_at: self.admission.expires_at(),
        };
        allowed(&device, (&self.snapshot, &self.state), &self.base, policy)
    }

    fn candidates(&self) -> Result<(Vec<Pending>, Timestamp), HostError> {
        let mut until = self.admission.expires_at();
        let mut allowed = false;
        let mut rows = Vec::new();
        for policy in &self.state.policies {
            if !self.allowed(*policy)? {
                continue;
            }
            allowed = true;
            until = until.min(policy.expires_at);
            // The approved scope binds the entire original local grant digest
            // and the live admission. A policy cannot validate its own digest.
            let current = *policy;
            for queued in self
                .state
                .pending
                .iter()
                .filter(|row| row.event.slot == policy.slot && row.policy == policy.code)
                .filter(|row| !row.expired(Timestamp::now()))
                // Before any check, because one refused row fails the whole list.
                .filter(|row| row.teaches(&self.source.directory, self.record))
            {
                match event::preflight(
                    &self.source.directory,
                    self.record,
                    &self.state,
                    (queued.thread.as_ref(), queued.event),
                    current,
                    Timestamp::now(),
                ) {
                    Err(HostError::Busy(_)) => continue,
                    Ok(None) => {}
                    _ => return Err(HostError::Revoked),
                }
                rows.push(self.proposal(queued, current)?);
                break;
            }
        }
        if !allowed {
            return Err(HostError::Revoked);
        }
        Ok((rows, until))
    }

    fn proposal(&self, queued: &ingest::Queued, policy: Policy) -> Result<Pending, HostError> {
        let observation = queued.event;
        let candidate = observation.value.ok_or(HostError::Revoked)?;
        let source = event::MessageSource {
            catalog: &self.source.catalog,
            record: self.record,
            directory: &self.source.directory,
            path: &self.source.path,
            member: self.admission.member(),
            epoch: self.admission.instance().coordinator.epoch,
            thread: queued.thread.as_ref(),
        };
        let event = source.message(&queued.source, policy, candidate, observation.replaces)?;
        if event != observation {
            return Err(HostError::Revoked);
        }
        let verdict = Context::gate(&self.snapshot, event, &self.base, policy)?;
        if !matches!(verdict, Verdict::Applied | Verdict::Unchanged) {
            return Err(HostError::Revoked);
        }
        let prior = self
            .snapshot
            .fields
            .preferences()
            .iter()
            .find(|row| policy.slot.matches(row))
            .map(|row| value(row.value))
            .transpose()?;
        let proposed = value(candidate)?;
        let proposal = Proposal {
            review: String::new(),
            field: proposed.field(),
            scope: scope(policy.slot.scope),
            prior,
            value: proposed,
            correction: event.replaces.is_some(),
        };
        let binding = digest(&(
            "harw.learning.proposal.v1",
            self.admission.instance(),
            policy,
            queued,
            &self.snapshot,
            self.snapshot.fields.preferences(),
            self.state.generation,
            verdict,
            &proposal,
        ))?;
        Ok(Pending {
            binding,
            policy,
            event,
            thread: queued.thread.clone(),
            message: queued.source.user_message.clone(),
            verdict,
            proposal,
        })
    }

    pub(super) fn list(&self) -> Result<Outcome, HostError> {
        let (items, until) = self.candidates()?;
        let deadline = Deadline::new(until)?;
        let bindings = items.iter().map(|item| item.binding).collect::<Vec<_>>();
        let tokens = self.source.tickets.issue(&bindings, deadline)?;
        let rows = items
            .into_iter()
            .zip(tokens)
            .map(|(item, review)| Proposal {
                review,
                ..item.proposal
            })
            .collect();
        Ok((
            ResultRow::Pending { rows },
            self.snapshot.clone(),
            self.state.generation,
            deadline,
        ))
    }

    pub(super) fn decide(
        &self,
        token: &str,
        reject: bool,
        attached: &dyn Fn() -> bool,
    ) -> Result<Outcome, HostError> {
        let (binding, deadline) = self.source.tickets.take(token)?;
        let (items, _) = self.candidates()?;
        let mut matches = items.into_iter().filter(|row| row.binding == binding);
        let Pending {
            policy,
            event,
            thread,
            message,
            verdict,
            ..
        } = matches.next().ok_or(HostError::Revoked)?;
        if matches.next().is_some() || !attached() || !deadline.active() {
            return Err(HostError::Revoked);
        }
        let verdict = if reject { Verdict::Rejected } else { verdict };
        let result = match verdict {
            Verdict::Applied => ResultRow::Applied,
            Verdict::Unchanged => ResultRow::Unchanged,
            Verdict::Rejected => ResultRow::Rejected,
            _ => return Err(HostError::Revoked),
        };
        let receipt = digest(&("harw.learning.review-receipt.v1", binding, verdict))?;
        let now = Timestamp::now();
        let check = Check {
            id: event.id,
            witness: event.witness,
            slot: event.slot,
            evidence: event.evidence,
            policy: policy.code,
            checked_at: now,
            before: self.snapshot.revision,
            after: self
                .snapshot
                .revision
                .checked_add(u64::from(verdict == Verdict::Applied))
                .ok_or(HostError::Revoked)?,
            verdict,
            receipt,
            reservation: None,
            processor: None,
            message: Some(message.clone()),
        };
        let mut next = self.state.clone();
        next.pending
            .retain(|row| row.teaches(&self.source.directory, self.record));
        let fields = next.record(&self.snapshot, event, policy, check, false)?;
        validate_all(&self.base, &fields, now)?;
        let generation = next.generation.checked_add(1).ok_or(HostError::Revoked)?;
        // This runs under the lock that an exclusion of the message takes.
        let current = || {
            self.source.current(self.record).is_ok()
                && may_teach(
                    &self.source.directory,
                    self.record,
                    thread.as_ref(),
                    &message,
                )
                && require_delegate_owner(&self.source.remote, self.admission.member()).is_ok()
                && attached()
                && deadline.active()
        };
        let snapshot = store::commit_learning_guarded(
            &self.source.directory,
            &self.source.path,
            self.record,
            &self.snapshot,
            next,
            fields,
            receipt,
            &current,
        )?;
        Ok((result, snapshot, generation, deadline))
    }
}
