//! One instance-local journal. It holds references to committed events and
//! typed, approved values. Short notes are the only free text, each with its
//! source and state. There is no transcript or unrestricted prompt here.

use std::collections::{BTreeMap, BTreeSet};

use harw_agent_dsl::persona::EvolutionMode;
use harw_memory::facts::Sensitivity;
use harw_runtime::personal_persona::{
    catalog::{FieldSpec, built_in, owner_field_id},
    claim::{Claim, ClaimState, Destination},
};

use super::*;

const MAX_OBSERVATIONS: usize = 1024;
const MAX_REQUESTS: usize = 32;
/// Notes share one bounded journal with the persona history.
pub(super) const MAX_CLAIMS: usize = 96;
pub(super) const MAX_OWNER_FIELDS: usize = 8;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Policy {
    pub slot: Slot,
    pub binding: ContentDigest,
    pub code: ContentDigest,
    pub mode: Mode,
    pub expires_at: Timestamp,
    pub remaining: u16,
    pub interval_seconds: u32,
    pub allow_model: bool,
    pub processor: Option<ContentDigest>,
    /// Independent affirmative local approval. Legacy policies have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote: Option<ContentDigest>,
}

impl Policy {
    pub fn check(&self, binding: ContentDigest, now: Timestamp) -> Result<(), HostError> {
        if self.binding != binding || now >= self.expires_at {
            return Err(HostError::Revoked);
        }
        Ok(())
    }
}

/// The owner lets later notes of one field take effect without a review. It is
/// always bounded in number and time. It never covers another field, a right,
/// a tool or a budget.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct NoteMode {
    pub binding: ContentDigest,
    pub expires_at: Timestamp,
    pub remaining: u16,
    pub destination: Destination,
    pub sensitivity: Sensitivity,
}

/// Names the exact installed record, as a policy does. A new definition ends
/// every note mode.
pub(super) fn note_mode_binding(record: &PersonalUiaRecord) -> Result<ContentDigest, HostError> {
    digest(&("harw.personal-uia.note-mode/v1", record))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub(super) enum Evidence {
    OwnerMessage {
        sequence: u64,
        message: ContentDigest,
    },
    VerifiedWork {
        attempt: NonZeroU64,
        checkpoint: NonZeroU64,
        criteria: std::num::NonZeroU32,
        outcome: Outcome,
    },
    /// A reviewed correction by an owner device. It names its request and has
    /// no place in the order of the messages.
    OwnerCorrection { request: ContentDigest },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Observation {
    /// Stable source identity. The witness below also binds the exact revision.
    pub id: ContentDigest,
    pub witness: ContentDigest,
    pub slot: Slot,
    pub evidence: Evidence,
    pub value: Option<PreferenceValue>,
    pub replaces: Option<ContentDigest>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum Verdict {
    Applied,
    Unchanged,
    Rejected,
    Inconclusive,
    Reserved,
    ModelDeclined,
    ModelUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Check {
    pub id: ContentDigest,
    pub witness: ContentDigest,
    pub slot: Slot,
    pub evidence: Evidence,
    pub policy: ContentDigest,
    pub checked_at: Timestamp,
    pub before: u64,
    pub after: u64,
    pub verdict: Verdict,
    pub receipt: ContentDigest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub processor: Option<ContentDigest>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reservation: Option<model::Reservation>,
    /// The user message behind this check. Older checks and work have none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<ItemId>,
}

/// One applied remote request without its content, so that a repeated one finds
/// its result. A dropped row cannot run twice, because every request also names
/// the exact generation it was reviewed on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Request {
    pub id: ContentDigest,
    pub content: ContentDigest,
    pub revision: u64,
    pub receipt: ContentDigest,
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(in crate::personal_uia_persona) struct State {
    pub(in crate::personal_uia_persona) generation: u64,
    pub(super) paused: bool,
    pub(super) policies: Vec<Policy>,
    pub(super) pins: BTreeSet<PreferenceField>,
    pub(super) checks: Vec<Check>,
    #[serde(default)]
    pub(super) pending: Vec<ingest::Queued>,
    #[serde(default)]
    pub(super) incomplete: BTreeSet<Slot>,
    // Each historical revision records only references. Forgetting a field
    // removes its values from every restorable revision while retaining
    // non-replayable receipts, per-source sequence floors and the owner seed.
    records: BTreeMap<ContentDigest, ScopedPreference>,
    versions: BTreeMap<u64, Vec<ContentDigest>>,
    /// The newest applied remote requests, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    requests: Vec<Request>,
    /// Short notes under the ID of their statement. No persona revision, no
    /// disclosure and no approval depends on them.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    claims: BTreeMap<ContentDigest, Claim>,
    /// Note fields the owner added to the built-in ones.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    claim_fields: BTreeMap<String, FieldSpec>,
    /// Note fields with an automatic mode. Records without this and the next
    /// member keep their form. An older program refuses the journal while one
    /// of them is present.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    note_modes: BTreeMap<String, NoteMode>,
    /// Active notes that no owner has reviewed.
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    automatic_notes: BTreeSet<ContentDigest>,
}

impl State {
    /// Approvals that have not expired. Reads no content.
    pub(in crate::personal_uia_persona) fn live_policies(&self, now: Timestamp) -> usize {
        self.policies
            .iter()
            .filter(|policy| now < policy.expires_at)
            .count()
    }

    pub(in crate::personal_uia_persona) fn is_empty(&self) -> bool {
        self == &Self::default()
    }

    pub(in crate::personal_uia_persona) fn at(&self, revision: u64) -> Vec<ScopedPreference> {
        self.versions
            .get(&revision)
            .into_iter()
            .flatten()
            .filter_map(|source| self.records.get(source).copied())
            .collect()
    }

    pub(in crate::personal_uia_persona) fn record_version(
        &mut self,
        revision: u64,
        records: &[ScopedPreference],
    ) -> Result<(), HostError> {
        if records.is_empty() {
            return Ok(());
        }
        if self.versions.contains_key(&revision)
            || records
                .iter()
                .any(|row| self.records.get(&row.source) != Some(row))
        {
            return Err(HostError::Revoked);
        }
        self.versions
            .insert(revision, records.iter().map(|row| row.source).collect());
        Ok(())
    }

    pub(in crate::personal_uia_persona) fn validate(&self, revision: u64) -> Result<(), HostError> {
        let mut policies = BTreeSet::new();
        let mut observations = BTreeSet::new();
        let mut requests = BTreeSet::new();
        if self.requests.len() > MAX_REQUESTS
            || self
                .requests
                .iter()
                .any(|row| !requests.insert(row.id) || row.revision > self.generation)
        {
            return Err(HostError::Revoked);
        }
        if self.checks.len() > MAX_OBSERVATIONS
            || self.pending.len() > ingest::MAX_PENDING
            || self.pending.iter().any(|entry| {
                entry.source.validate().is_err()
                    || entry.event.slot.work()
                    || entry.revision > revision
                    || !self.policies.iter().any(|policy| {
                        policy.slot == entry.event.slot && policy.code == entry.policy
                    })
            })
            || self.policies.iter().any(|policy| {
                !policies.insert(policy.slot)
                    || !policy.slot.valid()
                    || policy.remaining > MAX_BUDGET
                    || policy.allow_model != policy.processor.is_some()
                    || policy.allow_model && !policy.slot.work()
                    || policy.mode == Mode::Automatic && policy.slot.work()
                    || policy.remote.is_some()
                        && (policy.slot.work() || policy.mode != Mode::Propose)
            })
        {
            return Err(HostError::Revoked);
        }
        for check in &self.checks {
            if !observations.insert(check.id)
                || !check.slot.valid()
                || check.after > revision
                || check.slot.work() != matches!(check.evidence, Evidence::VerifiedWork { .. })
                || check.after
                    != check
                        .before
                        .checked_add(u64::from(check.verdict == Verdict::Applied))
                        .ok_or(HostError::Revoked)?
            {
                return Err(HostError::Revoked);
            }
            if let Some(record) = self.records.get(&check.id) {
                if check.verdict != Verdict::Applied
                    || record.source != check.id
                    || record.scope != check.slot.scope
                    || record.value.field() != check.slot.field
                    || record.explicit == check.slot.work()
                {
                    return Err(HostError::Revoked);
                }
            }
        }
        if self.records.keys().any(|id| !observations.contains(id)) {
            return Err(HostError::Revoked);
        }
        for (index, sources) in &self.versions {
            let mut keys = BTreeSet::new();
            if *index == 0
                || *index > revision
                || sources.iter().any(|id| {
                    self.records
                        .get(id)
                        .is_none_or(|record| !keys.insert((record.scope, record.value.field())))
                })
            {
                return Err(HostError::Revoked);
            }
        }
        self.validate_claims()
    }

    /// Every read runs this. The clock and the bounds of a field are left out,
    /// so an expired note never makes the history unreadable.
    fn validate_claims(&self) -> Result<(), HostError> {
        if self.claims.len() > MAX_CLAIMS
            || self.claim_fields.len() > MAX_OWNER_FIELDS
            || self
                .claim_fields
                .iter()
                .any(|(id, spec)| !owner_field_id(id) || !spec.valid())
            || self.claims.iter().any(|(id, claim)| {
                !claim.valid()
                    || self.claim_spec(&claim.field).is_none()
                    || claim.id().ok() != Some(*id)
            })
            || self.note_modes.iter().any(|(field, mode)| {
                self.claim_spec(field).is_none()
                    || mode.remaining > MAX_BUDGET
                    || mode.sensitivity == Sensitivity::Sensitive
            })
            || self.automatic_notes.iter().any(|id| {
                self.claims
                    .get(id)
                    .is_none_or(|claim| claim.state != ClaimState::Active)
            })
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    pub(super) fn status(&self, snapshot: &Snapshot) -> Value {
        let controls = PreferenceField::ALL.map(|field| {
            json!({
                "field":field, "subject":field.subject(), "pinned":self.pins.contains(&field),
                "owner_override":snapshot.fields.owner().owns(field),
                "sensitivity":field.sensitivity(),
            })
        });
        // Readable projection only. The stored policy keeps its exact deadline.
        let policies = self
            .policies
            .iter()
            .map(|policy| {
                let mut row = json!(policy);
                if policy.expires_at == Timestamp::MAX {
                    row["expires_at"] = Value::Null;
                    row["until_revoked"] = Value::Bool(true);
                }
                row
            })
            .collect::<Vec<_>>();
        json!({
            "generation":self.generation, "paused":self.paused, "fields":controls,
            "policies":policies, "active":snapshot.fields.preferences(),
            "observations":self.checks.len(), "last":self.checks.last(),
            "pending":self.pending.iter().map(|row| row.event).collect::<Vec<_>>(),
            "incomplete":self.incomplete,
            "notes":{"active":self.claims.len() - self.proposals(), "proposed":self.proposals()},
        })
    }

    /// A manual override or rollback supersedes the former learning
    /// authorization for the affected fields. It cannot revive a policy.
    pub(in crate::personal_uia_persona) fn owner_edit(
        &mut self,
        before: &PersonalPersonaOverrides,
        after: &PersonalPersonaOverrides,
    ) {
        for field in PreferenceField::ALL {
            let previous = before
                .preferences()
                .iter()
                .filter(|row| row.value.field() == field);
            let current = after
                .preferences()
                .iter()
                .filter(|row| row.value.field() == field);
            if previous.ne(current) || before.owner().owns(field) != after.owner().owns(field) {
                self.policies.retain(|grant| grant.slot.field != field);
                self.pending.retain(|entry| entry.event.slot.field != field);
                // The note field that describes it needs a new review as well.
                self.note_modes
                    .retain(|name, _| event::described_preference(name) != Some(field));
            }
        }
        let choice = &after.owner().learning_choice;
        if before.owner().learning_choice != *choice {
            // Another learning rule ends every automatic permission. Off ends
            // the ones with a review as well.
            self.note_modes.clear();
            if choice
                .as_ref()
                .is_some_and(|choice| choice.mode == EvolutionMode::Off)
            {
                self.policies.clear();
            }
            self.policies.retain(|grant| grant.mode != Mode::Automatic);
            self.pending.retain(|entry| {
                self.policies
                    .iter()
                    .any(|grant| grant.slot == entry.event.slot && grant.code == entry.policy)
            });
        }
    }

    pub(super) fn request(&self, id: ContentDigest) -> Option<&Request> {
        self.requests.iter().find(|row| row.id == id)
    }

    pub(super) fn remember_request(&mut self, request: Request) {
        if self.requests.len() >= MAX_REQUESTS {
            self.requests.remove(0);
        }
        self.requests.push(request);
    }

    /// Discard what still waits from the conversation. Only one conversation
    /// feeds this journal, so that is every waiting message and every note that
    /// cites one and that no owner has accepted. Accepted notes stay, as
    /// learned values do.
    pub(super) fn exclude_conversation(&mut self) {
        self.pending.clear();
        self.incomplete.clear();
        self.claims.retain(|id, claim| {
            !claim.from_conversation()
                || claim.state != ClaimState::Proposed && !self.automatic_notes.contains(id)
        });
        self.prune();
    }

    /// A mark never outlives its note.
    fn prune(&mut self) {
        self.automatic_notes
            .retain(|id| self.claims.contains_key(id));
    }

    /// The live automatic mode of a field under this definition.
    pub(super) fn note_mode(
        &self,
        field: &str,
        binding: ContentDigest,
        now: Timestamp,
    ) -> Option<NoteMode> {
        self.note_modes
            .get(field)
            .filter(|mode| mode.binding == binding && now < mode.expires_at && mode.remaining > 0)
            .copied()
    }

    /// Replaces an older mode of this field.
    pub(super) fn set_note_mode(&mut self, field: &str, mode: NoteMode) {
        self.note_modes.insert(field.to_owned(), mode);
    }

    /// The notes that were taken over stay. False means that there was none.
    pub(super) fn end_note_mode(&mut self, field: &str) -> bool {
        self.note_modes.remove(field).is_some()
    }

    /// Whether this active note was never reviewed.
    pub(super) fn is_automatic(&self, id: &ContentDigest) -> bool {
        self.automatic_notes.contains(id)
    }

    pub(super) fn automatic_notes(&self) -> &BTreeSet<ContentDigest> {
        &self.automatic_notes
    }

    pub(super) fn claims(&self) -> &BTreeMap<ContentDigest, Claim> {
        &self.claims
    }

    pub(super) fn owner_fields(&self) -> &BTreeMap<String, FieldSpec> {
        &self.claim_fields
    }

    pub(super) fn claim_spec(&self, id: &str) -> Option<FieldSpec> {
        built_in(id).or_else(|| self.claim_fields.get(id).copied())
    }

    /// How many notes wait for an Owner device.
    pub(super) fn proposals(&self) -> usize {
        self.claims
            .values()
            .filter(|claim| claim.state == ClaimState::Proposed)
            .count()
    }

    /// Drop expired notes and store this one. False means that there is no
    /// room, then the note is not stored.
    pub(super) fn put_claim(&mut self, claim: Claim, now: Timestamp) -> Result<bool, HostError> {
        let spec = self.claim_spec(&claim.field).ok_or(HostError::Revoked)?;
        let id = claim.id().map_err(|_| HostError::Revoked)?;
        self.claims.retain(|_, known| !known.expired(now));
        self.prune();
        let others = self.claims.len() - usize::from(self.claims.contains_key(&id));
        let in_field = self
            .claims
            .iter()
            .filter(|(known, other)| **known != id && other.field == claim.field)
            .count();
        if others >= MAX_CLAIMS || in_field >= usize::from(spec.max_entries) {
            return Ok(false);
        }
        self.automatic_notes.remove(&id);
        self.claims.insert(id, claim);
        Ok(true)
    }

    /// Store an active note under the mode of its field and pay for it. The
    /// caller has checked the mode and the note.
    pub(super) fn take_over(&mut self, claim: Claim, now: Timestamp) -> Result<bool, HostError> {
        let field = claim.field.clone();
        let id = claim.id().map_err(|_| HostError::Revoked)?;
        let remaining = self
            .note_modes
            .get(&field)
            .and_then(|mode| mode.remaining.checked_sub(1))
            .ok_or(HostError::Revoked)?;
        if !self.put_claim(claim, now)? {
            return Ok(false);
        }
        self.automatic_notes.insert(id);
        if let Some(mode) = self.note_modes.get_mut(&field) {
            mode.remaining = remaining;
        }
        Ok(true)
    }

    /// Activate a proposed note. The caller has checked it again.
    pub(super) fn accept_claim(&mut self, id: ContentDigest) -> Result<(), HostError> {
        let claim = self
            .claims
            .get_mut(&id)
            .filter(|claim| claim.state == ClaimState::Proposed)
            .ok_or(HostError::NotFound)?;
        claim.state = ClaimState::Active;
        Ok(())
    }

    /// The owner decides who may read the note. That also accepts a proposed
    /// one, and an automatic one counts as reviewed. The caller has checked it.
    pub(super) fn release_claim(
        &mut self,
        id: ContentDigest,
        destination: Destination,
        sensitivity: Sensitivity,
    ) -> Result<(), HostError> {
        let claim = self.claims.get_mut(&id).ok_or(HostError::NotFound)?;
        claim.destination = destination;
        claim.sensitivity = sensitivity;
        if claim.state == ClaimState::Proposed {
            self.accept_claim(id)?;
        }
        self.automatic_notes.remove(&id);
        Ok(())
    }

    pub(super) fn remove_claim(&mut self, id: ContentDigest) -> bool {
        let removed = self.claims.remove(&id).is_some();
        self.prune();
        removed
    }

    /// False means that there is no room for another field.
    pub(super) fn add_field(&mut self, id: &str, spec: FieldSpec) -> Result<bool, HostError> {
        if !owner_field_id(id) || !spec.valid() || self.claim_fields.contains_key(id) {
            return Err(HostError::Revoked);
        }
        if self.claim_fields.len() >= MAX_OWNER_FIELDS {
            return Ok(false);
        }
        self.claim_fields.insert(id.to_owned(), spec);
        Ok(true)
    }

    /// Remove a field of the owner together with its notes. A built-in field
    /// cannot be removed.
    pub(super) fn remove_field(&mut self, id: &str) -> Result<(), HostError> {
        self.claim_fields.remove(id).ok_or(HostError::NotFound)?;
        self.claims.retain(|_, claim| claim.field != id);
        self.note_modes.remove(id);
        self.prune();
        Ok(())
    }

    pub(super) fn forget(&mut self, snapshot: &Snapshot, slot: Slot) -> PersonalPersonaOverrides {
        self.pending.retain(|entry| entry.event.slot != slot);
        self.incomplete.remove(&slot);
        self.policies.retain(|policy| policy.slot != slot);
        self.records.retain(|_, row| !slot.matches(row));
        self.versions.retain(|_, sources| {
            sources.retain(|source| self.records.contains_key(source));
            !sources.is_empty()
        });
        snapshot
            .fields
            .clone()
            .with_preferences(self.at(snapshot.revision))
    }

    pub(super) fn policy(
        &self,
        slot: Slot,
        binding: ContentDigest,
        now: Timestamp,
    ) -> Result<Policy, HostError> {
        if self.paused || self.pins.contains(&slot.field) {
            return Err(HostError::Revoked);
        }
        let policy = self
            .policies
            .iter()
            .find(|row| row.slot == slot)
            .copied()
            .ok_or(HostError::Revoked)?;
        policy.check(binding, now)?;
        Ok(policy)
    }

    /// The cursor is a floor per source stream, not a cursor over unrelated
    /// transcripts. Work checkpoints have independent event IDs.
    pub(super) fn preflight(
        &self,
        event: Observation,
        policy: Policy,
        now: Timestamp,
    ) -> Result<Option<&Check>, HostError> {
        if let Some(known) = self.checks.iter().find(|row| row.id == event.id) {
            if event.slot != known.slot
                || event.witness != known.witness
                || event.evidence != known.evidence
            {
                return Err(HostError::Revoked);
            }
            return Ok(Some(known));
        }
        if let Evidence::OwnerMessage { sequence, .. } = event.evidence
            && self.pending.iter().any(|entry| entry.event.slot == event.slot && !entry.expired(now) && matches!(
                entry.event.evidence, Evidence::OwnerMessage { sequence:older, .. } if older < sequence
            ))
        {
            return Err(HostError::Busy("Prüfe zuerst den früheren offenen Gesprächsbeleg.".into()));
        }
        if self.checks.len() >= MAX_OBSERVATIONS {
            return Err(HostError::Storage(
                "Lernjournal voll. Es wurde kein Ereignis übersprungen.".into(),
            ));
        }
        if policy.remaining == 0 {
            return Err(HostError::Denied(
                "Lernbudget für dieses Feld ist ausgeschöpft.".into(),
            ));
        }
        // The floor is the last checked message. A correction in between has no
        // sequence and must not make older messages usable again.
        if let Evidence::OwnerMessage { sequence, .. } = event.evidence
            && self
                .checks
                .iter()
                .rev()
                .filter(|check| check.slot == event.slot)
                .find_map(|check| match check.evidence {
                    Evidence::OwnerMessage { sequence, .. } => Some(sequence),
                    Evidence::VerifiedWork { .. } | Evidence::OwnerCorrection { .. } => None,
                })
                .is_some_and(|previous| sequence <= previous)
        {
            return Err(HostError::Revoked);
        }
        if let Some(last) = self
            .checks
            .iter()
            .rev()
            .find(|check| check.slot == event.slot)
        {
            let due = last
                .checked_at
                .checked_add(SignedDuration::from_secs(i64::from(
                    policy.interval_seconds,
                )))
                .map_err(|_| HostError::Revoked)?;
            if now < due {
                return Err(HostError::Busy(
                    "Nächste Reflexion ist noch nicht fällig.".into(),
                ));
            }
        }
        Ok(None)
    }

    /// Consume budget only on a durable, authenticated check. A model
    /// reservation is consumed even when the outcome becomes unknown.
    pub(super) fn record(
        &mut self,
        before: &Snapshot,
        event: Observation,
        policy: Policy,
        check: Check,
        finishing: bool,
    ) -> Result<PersonalPersonaOverrides, HostError> {
        let slot = event.slot;
        let mut next = before.fields.clone();
        if check.verdict == Verdict::Applied {
            let value = event.value.ok_or(HostError::Revoked)?;
            if value.field() != slot.field || before.fields.owner().owns(slot.field) {
                return Err(HostError::Revoked);
            }
            let record = ScopedPreference {
                source: event.id,
                scope: slot.scope,
                value,
                explicit: !slot.work(),
            };
            let mut records: Vec<_> = next
                .preferences()
                .iter()
                .filter(|row| !slot.matches(row))
                .copied()
                .collect();
            records.push(record);
            if self.records.insert(event.id, record).is_some() {
                return Err(HostError::Revoked);
            }
            next = next.with_preferences(records);
        }
        if finishing {
            let pending = self
                .checks
                .iter_mut()
                .find(|row| row.id == event.id && row.verdict == Verdict::Reserved)
                .ok_or(HostError::Revoked)?;
            if pending.receipt != check.receipt || pending.policy != check.policy {
                return Err(HostError::Revoked);
            }
            *pending = check;
        } else {
            let grant = self
                .policies
                .iter_mut()
                .find(|row| **row == policy)
                .ok_or(HostError::Revoked)?;
            grant.remaining = grant.remaining.checked_sub(1).ok_or(HostError::Revoked)?;
            self.pending.retain(|row| row.event.id != event.id);
            self.checks.push(check);
        }
        Ok(next)
    }
}
