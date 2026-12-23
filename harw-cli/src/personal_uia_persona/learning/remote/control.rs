//! Learning control for owner devices: what is learned, from what and since
//! when, and the reviewed ways to narrow, correct or forget it. A device can
//! never create a policy, permit automatic learning of a preference, a model or
//! a work field, or go beyond the policy that the owner approved for it on the
//! coordinator. It can review the short notes and the automatic mode of a note
//! field, which the learning rule of the owner must allow. Reading and
//! narrowing keep working while learning is paused or while the conversation
//! is excluded.

use harw_memory::facts::Sensitivity;
use harw_protocol::{
    channel::MAX_ASSISTANT_REVIEW_MESSAGE_BYTES,
    uia::{
        ASSISTANT_LEARNING_ACTIVITY_PAGE, ASSISTANT_LEARNING_NOTE_MODE_DAYS, ASSISTANT_REVIEW_SECS,
        AssistantConversationMemory, AssistantLearnedField, AssistantLearnedPreference,
        AssistantLearnedValue, AssistantLearningActivityReason as Reason,
        AssistantLearningActivityRow, AssistantLearningActivityState as Progress,
        AssistantLearningControlAction as Action, AssistantLearningControlChange as Change,
        AssistantLearningControlReply as Reply, AssistantLearningControlRequest as Request,
        AssistantLearningControlResult as Outcome, AssistantLearningEvidence,
        AssistantLearningFieldRow, AssistantLearningMode,
        AssistantLearningNoteChange as NoteChange, AssistantLearningNoteEffect as NoteEffect,
        AssistantLearningNoteFieldRow, AssistantLearningNoteMode,
        AssistantLearningNoteRefusal as NoteRefusal, AssistantLearningNoteSubject,
        AssistantLearningPolicy, AssistantLearningRefusal as Refusal, AssistantLearningScope,
        AssistantLearningSlot, AssistantLearningSlotRow, AssistantLearningSource,
        AssistantSensitivity, AssistantThreadId,
    },
};
use harw_runtime::personal_persona::{
    PersonalPersonaOverrides, PreferenceField,
    catalog::{BUILT_IN, ClaimSubject, ClaimUpdate, FieldSpec},
    claim::{Assertion, Claim, ClaimRefusal, ClaimSource, ClaimState, Destination, ModelReach},
};
use harw_session_host::AssistantLearningControlProvider;
use harw_types::SessionId;
use subtle::ConstantTimeEq as _;
use zeroize::Zeroizing;

use super::super::{
    Evidence,
    catalog::{Closed, automatic_note_field},
    conversation::{Conversation, cited_messages, kept_out_anywhere, remembered},
    session_of,
    state::{NoteMode, Request as Mark, note_mode_binding},
};
use super::*;
use crate::personal_uia_grant::require_permanent_owner;

mod sharing;
#[cfg(test)]
mod tests;

/// The carrier also needs room for its own envelope.
const MAX_REPLY_BYTES: usize = MAX_ASSISTANT_REVIEW_MESSAGE_BYTES - 4096;

const SCOPES: [PreferenceScope; 6] = [
    PreferenceScope::Instance,
    PreferenceScope::Converse,
    PreferenceScope::Explain,
    PreferenceScope::ExploreIdea,
    PreferenceScope::Draft,
    PreferenceScope::Plan,
];

struct Fleet {
    sources: Sources,
    /// Only for reviews. A restart ends every open review.
    key: Zeroizing<[u8; 32]>,
}

/// Install the learning control for the mounted instances.
pub(crate) fn install(
    host: &SessionHost,
    home: &Path,
    remote: &Path,
    pinned: &File,
    profile: &str,
    catalog: &Arc<PersonalUiaCatalog>,
    instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>, PathBuf)>,
) -> Result<(), HostError> {
    let sources = sources(home, remote, pinned, profile, catalog, instances)?;
    let mut key = Zeroizing::new([0; 32]);
    getrandom::fill(&mut key[..]).map_err(|_| HostError::Revoked)?;
    host.install_persistent_uia_learning_control(Arc::new(Fleet { sources, key }))
}

impl AssistantLearningControlProvider for Fleet {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &Request,
        attached: &dyn Fn() -> bool,
    ) -> Result<(Reply, Box<dyn AssistantNotebookWitness>), HostError> {
        let source = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::NotFound)?;
        let member = admission.member();
        request.validate().map_err(|_| HostError::Revoked)?;
        if request.instance != source.instance
            || request.grant_revision != admission.grant_revision()
            || request.definition != record.definition
            || request.config_revision != record.config_revision
        {
            return Err(HostError::Revoked);
        }
        source.current(record)?;
        require_delegate_owner(&source.remote, member)?;
        require_permanent_owner(&source.remote, member, admission.expires_at())?;
        let (snapshot, state) = store::peek_learning(&source.directory, record)?;
        if !attached() {
            return Err(HostError::Revoked);
        }
        let (base, _) = installed_profile_base(&source.home, &source.profile, record)?;
        let base = base.governed_by(&snapshot.fields);
        // The deadline comes first, so that the reply never lasts too long.
        let deadline = Deadline::new(admission.expires_at())?;
        let control = Control {
            device: Device {
                profile: &source.profile,
                identity: source.identity,
                member,
                record,
                grant: admission.grant_revision(),
                expires_at: admission.expires_at(),
            },
            instance: &source.instance,
            home: &source.home,
            directory: &source.directory,
            path: &source.path,
            base: &base,
            snapshot,
            state,
            key: &self.key,
            now: Timestamp::now(),
            until: deadline.wall,
        };
        let live = || {
            source.current(record).is_ok()
                && require_delegate_owner(&source.remote, member).is_ok()
                && require_permanent_owner(&source.remote, member, admission.expires_at()).is_ok()
                && attached()
                && deadline.active()
        };
        let (reply, snapshot) = control.reply(request, &live)?;
        if !attached() || !deadline.active() {
            return Err(HostError::Revoked);
        }
        let witness = Witness {
            source: Arc::clone(source),
            record: record.clone(),
            member: member.clone(),
            snapshot,
            generation: reply.generation,
            deadline,
        };
        Ok((reply, Box::new(witness)))
    }
}

/// Fit the reply into one message. Only a list can continue on a next page.
fn bounded(mut reply: Reply, offset: u16) -> Result<Reply, HostError> {
    loop {
        let bytes = Zeroizing::new(serde_json::to_vec(&reply).map_err(|_| HostError::Revoked)?);
        if bytes.len() <= MAX_REPLY_BYTES {
            return Ok(reply);
        }
        match &mut reply.result {
            Outcome::Activity { rows, next_offset } if rows.len() > 1 => {
                rows.pop();
                *next_offset = Some(position(usize::from(offset) + rows.len())?);
            }
            Outcome::Notes { rows, next_offset } if rows.len() > 1 => {
                rows.pop();
                *next_offset = Some(position(usize::from(offset) + rows.len())?);
            }
            Outcome::Sharing {
                copies,
                next_offset,
                ..
            } if copies.len() > 1 => {
                copies.pop();
                *next_offset = Some(position(usize::from(offset) + copies.len())?);
            }
            _ => return Err(HostError::Revoked),
        }
    }
}

fn position(index: usize) -> Result<u16, HostError> {
    u16::try_from(index).map_err(|_| HostError::Revoked)
}

/// The control itself. Its caller has checked the device and its grant.
struct Control<'a> {
    device: Device<'a>,
    instance: &'a AssistantInstanceRef,
    home: &'a Path,
    directory: &'a File,
    path: &'a Path,
    base: &'a PersonalPersonaProjection,
    snapshot: Snapshot,
    state: State,
    key: &'a [u8; 32],
    now: Timestamp,
    until: Timestamp,
}

/// The complete next state of one change.
struct Candidate {
    state: State,
    fields: PersonalPersonaOverrides,
    /// Set only by the switch of a conversation.
    switch: Option<Switch>,
    /// Set only by a change of the short notes.
    note: Option<Noted>,
}

/// What the review of a note change shows.
struct Noted {
    effect: NoteEffect,
    /// The note afterwards, or the one that is removed.
    note: Option<(ContentDigest, Claim)>,
    replaces: Option<(ContentDigest, Claim)>,
    mode: Option<AssistantLearningNoteMode>,
}

impl Noted {
    fn removed(note: Option<(ContentDigest, Claim)>) -> Self {
        Self {
            effect: NoteEffect::Removed,
            note,
            replaces: None,
            mode: None,
        }
    }
}

struct Switch {
    /// None is the main conversation.
    thread: Option<AssistantThreadId>,
    session: SessionId,
    remember: bool,
}

struct Apply<'a> {
    expected: u64,
    change: &'a Change,
    review: &'a str,
    review_until: Timestamp,
    request_id: &'a str,
}

impl Control<'_> {
    fn reply(
        &self,
        request: &Request,
        live: &dyn Fn() -> bool,
    ) -> Result<(Reply, Snapshot), HostError> {
        let (result, snapshot, generation) = self.run(&request.action, live)?;
        let offset = match &request.action {
            Action::Activity { offset, .. }
            | Action::Notes { offset, .. }
            | Action::Sharing { offset } => *offset,
            _ => 0,
        };
        let reply = bounded(
            Reply {
                instance: request.instance.clone(),
                definition: request.definition.clone(),
                config_revision: request.config_revision,
                grant_revision: request.grant_revision,
                generation,
                persona_revision: snapshot.revision,
                checked_at: self.now,
                expires_at: self.until,
                writable: true,
                result,
            },
            offset,
        )?;
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        Ok((reply, snapshot))
    }

    /// The answer with the state after it.
    fn run(
        &self,
        action: &Action,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Snapshot, u64), HostError> {
        let outcome = match action {
            Action::Status { thread } => self.status(thread.as_ref())?,
            Action::Activity { offset, expected } => {
                if expected.is_some_and(|expected| expected != self.state.generation) {
                    Outcome::Conflict {}
                } else {
                    self.activity(*offset)?
                }
            }
            Action::Preview { expected, change } => self.preview(*expected, change)?,
            Action::Apply {
                expected,
                change,
                review,
                review_until,
                request_id,
            } => {
                let apply = Apply {
                    expected: *expected,
                    change,
                    review,
                    review_until: *review_until,
                    request_id,
                };
                return self.apply(&apply, live);
            }
            Action::Notes { offset, expected } => {
                if expected.is_some_and(|expected| expected != self.state.generation) {
                    Outcome::Conflict {}
                } else {
                    self.notes(*offset)?
                }
            }
            Action::Sharing { offset } => self.sharing(*offset)?,
            Action::NoteFields {} => self.note_fields()?,
        };
        Ok(self.answered(outcome))
    }

    /// An answer that changed nothing.
    fn answered(&self, outcome: Outcome) -> (Outcome, Snapshot, u64) {
        (outcome, self.snapshot.clone(), self.state.generation)
    }

    fn conversation<'b>(&'b self, switch: &'b Switch) -> Conversation<'b> {
        Conversation {
            directory: self.directory,
            path: self.path,
            record: self.device.record,
            thread: switch.thread.as_ref(),
            session: &switch.session,
            // A remote answer carries no text of an error.
            language: harw_config::UiLanguage::English,
        }
    }

    fn policy(&self, slot: Slot) -> Option<Policy> {
        self.state
            .policies
            .iter()
            .find(|policy| policy.slot == slot)
            .copied()
    }

    fn past(&self, time: Timestamp) -> Option<Timestamp> {
        // A clock that went back must not show a time to come.
        Some(time).filter(|time| *time <= self.now)
    }

    fn status(&self, thread: Option<&AssistantThreadId>) -> Result<Outcome, HostError> {
        let owner = self.snapshot.fields.owner();
        let mut fields = Vec::new();
        let mut slots = Vec::new();
        for field in PreferenceField::ALL {
            fields.push(AssistantLearningFieldRow {
                field: field_to_wire(field),
                ceiling: self.ceiling(field),
                owner_set: owner.owns(field),
                pinned: self.state.pins.contains(&field),
            });
            for slot in SCOPES.map(|scope| Slot { field, scope }) {
                if slot.valid() {
                    slots.push(self.slot_row(slot)?);
                }
            }
        }
        let preferences = self
            .snapshot
            .fields
            .preferences()
            .iter()
            .map(|row| {
                let slot = Slot {
                    field: row.value.field(),
                    scope: row.scope,
                };
                AssistantLearnedPreference {
                    slot: slot_to_wire(slot),
                    value: value_to_wire(row.value),
                    reference: row.source,
                    explicit: row.explicit,
                    evidence: self
                        .state
                        .checks
                        .iter()
                        .find(|check| check.id == row.source)
                        .map(|check| self.evidence(check)),
                    sensitivity: sensitivity_to_wire(row.value.field().sensitivity()),
                    valid_until: None,
                }
            })
            .collect();
        let pending = self
            .state
            .pending
            .iter()
            .filter(|row| !row.expired(self.now))
            .filter(|row| row.teaches(self.directory, self.device.record))
            .count();
        Ok(Outcome::Status {
            paused: self.state.paused,
            fields,
            slots,
            preferences,
            pending: position(pending)?,
            // For one that is not listed, for one of a project and for an
            // unreadable choice the answer stays open.
            conversation: session_of(self.directory, self.device.record, thread)
                .and_then(|session| remembered(self.directory, &session))
                .ok()
                .map(|remember| AssistantConversationMemory {
                    thread: thread.cloned(),
                    remember,
                }),
        })
    }

    fn ceiling(&self, field: PreferenceField) -> AssistantLearningMode {
        let work = Slot {
            field,
            scope: PreferenceScope::Instance,
        }
        .work();
        if !work && self.base.permits_learning(field, true) {
            AssistantLearningMode::Automatic
        } else if self.base.permits_learning(field, false) {
            AssistantLearningMode::Propose
        } else {
            AssistantLearningMode::Manual
        }
    }

    /// A policy of another device is shown without naming that device.
    fn slot_row(&self, slot: Slot) -> Result<AssistantLearningSlotRow, HostError> {
        let policy = self.policy(slot);
        Ok(AssistantLearningSlotRow {
            slot: slot_to_wire(slot),
            mode: match policy.map(|policy| policy.mode) {
                None => AssistantLearningMode::Manual,
                Some(Mode::Propose) => AssistantLearningMode::Propose,
                Some(Mode::Automatic) => AssistantLearningMode::Automatic,
            },
            policy: match policy {
                None => None,
                Some(policy) => Some(AssistantLearningPolicy {
                    sources: vec![source_of(slot)],
                    interval_seconds: policy.interval_seconds,
                    remaining: policy.remaining,
                    expires_at: policy.expires_at,
                    allow_model: policy.allow_model,
                    allow_remote_review: self.device.approved(policy)?,
                }),
            },
            last_check: self
                .state
                .checks
                .iter()
                .rev()
                .find(|check| check.slot == slot)
                .and_then(|check| self.past(check.checked_at)),
            incomplete: self.state.incomplete.contains(&slot),
        })
    }

    /// The answer has no place for a conversation, so a message of a named one
    /// is left out.
    fn evidence(&self, check: &Check) -> AssistantLearningEvidence {
        AssistantLearningEvidence {
            source: source_of(check.slot),
            observed_at: self.past(check.checked_at),
            message: check
                .message
                .clone()
                .filter(|_| event::of_main(self.directory, self.device.record, check)),
        }
    }

    /// What waits comes first, then the checks with the newest first. Expired
    /// rows stay in the list, so that the positions hold for one generation.
    fn activity(&self, offset: u16) -> Result<Outcome, HostError> {
        let start = usize::from(offset);
        let included = may_remember(self.directory, &self.device.record.canonical_session);
        let rows: Vec<_> = self
            .state
            .pending
            .iter()
            .map(|queued| self.waiting(queued, included))
            .chain(self.state.checks.iter().rev().map(|check| self.done(check)))
            .skip(start)
            .take(ASSISTANT_LEARNING_ACTIVITY_PAGE)
            .collect();
        let end = start + rows.len();
        let total = self.state.pending.len() + self.state.checks.len();
        Ok(Outcome::Activity {
            next_offset: (!rows.is_empty() && end < total)
                .then(|| position(end))
                .transpose()?,
            rows,
        })
    }

    fn waiting(&self, queued: &ingest::Queued, included: bool) -> AssistantLearningActivityRow {
        let slot = queued.event.slot;
        let policy = self.policy(slot);
        let reason = if !included || !queued.teaches(self.directory, self.device.record) {
            Some(Reason::NotRemembered)
        } else if self.state.pins.contains(&slot.field) {
            Some(Reason::Pinned)
        } else if queued.expired(self.now)
            || policy.is_some_and(|policy| policy.expires_at <= self.now)
        {
            Some(Reason::Expired)
        } else if policy.is_some_and(|policy| policy.remaining == 0) {
            Some(Reason::BudgetUsed)
        } else {
            None
        };
        AssistantLearningActivityRow {
            id: queued.event.id,
            slot: slot_to_wire(slot),
            state: if reason.is_some() {
                Progress::Blocked
            } else {
                Progress::Running
            },
            reason,
            evidence: Some(AssistantLearningEvidence {
                source: source_of(slot),
                observed_at: None,
                message: queued
                    .thread
                    .is_none()
                    .then(|| queued.source.user_message.clone()),
            }),
            checked_at: None,
            before: queued.revision,
            after: queued.revision,
            receipt: None,
        }
    }

    fn done(&self, check: &Check) -> AssistantLearningActivityRow {
        let (state, reason) = match check.verdict {
            Verdict::Applied => (Progress::Completed, None),
            Verdict::Unchanged => (Progress::NoChange, None),
            Verdict::Rejected => (Progress::NoChange, Some(Reason::Rejected)),
            Verdict::Inconclusive => (Progress::NoChange, Some(Reason::Inconclusive)),
            Verdict::ModelDeclined => (Progress::NoChange, Some(Reason::ModelDeclined)),
            Verdict::Reserved => (Progress::Running, None),
            Verdict::ModelUnavailable => (Progress::Failed, Some(Reason::ModelUnavailable)),
        };
        AssistantLearningActivityRow {
            id: check.id,
            slot: slot_to_wire(check.slot),
            state,
            reason,
            evidence: Some(self.evidence(check)),
            checked_at: self.past(check.checked_at),
            before: check.before,
            after: check.after,
            receipt: Some(check.receipt),
        }
    }

    fn preview(&self, expected: u64, change: &Change) -> Result<Outcome, HostError> {
        if expected != self.state.generation {
            return Ok(Outcome::Conflict {});
        }
        if matches!(change, Change::Share { .. } | Change::Unshare { .. }) {
            return self.preview_share(change);
        }
        // The real identity of a correction exists only in the request that
        // applies it. It does not decide whether the correction is possible.
        let unnamed = ContentDigest::of(b"learning control preview");
        let next = match self.candidate(change, unnamed, unnamed)? {
            Ok(next) => next,
            Err(outcome) => return Ok(outcome),
        };
        if let Some(noted) = next.note {
            let row = |(id, claim): (ContentDigest, Claim)| Box::new(self.note(id, &claim));
            return Ok(Outcome::NoteReview {
                review: self.review(change, self.until, None)?,
                review_until: self.until,
                effect: noted.effect,
                note: noted.note.map(row),
                replaces: noted.replaces.map(row),
                mode: noted.mode,
            });
        }
        let kept = next.fields.preferences();
        let removed = self
            .snapshot
            .fields
            .preferences()
            .iter()
            .filter(|old| {
                !kept
                    .iter()
                    .any(|new| new.scope == old.scope && new.value.field() == old.value.field())
            })
            .count();
        let discards = self.state.pending.len() - next.state.pending.len() + self.state.proposals()
            - next.state.proposals();
        Ok(Outcome::Review {
            review: self.review(change, self.until, None)?,
            review_until: self.until,
            discards: position(discards)?,
            preferences_removed: position(removed)?,
        })
    }

    /// The exact device, its enrolment and its grant on this instance.
    fn binding(&self) -> Result<ContentDigest, HostError> {
        let member = self.device.member;
        digest(&(
            "harw.personal-uia.learning-control.binding/v1",
            (
                self.device.profile,
                self.device.identity,
                identity(self.directory)?,
                self.instance,
            ),
            (
                &member.tenant,
                &member.user_id,
                &member.device,
                &member.node,
                member.key_fingerprint,
                member.issued_revision,
            ),
            (self.device.grant, self.device.expires_at),
        ))
    }

    /// Only this process can create a review, and it covers the exact state,
    /// the change, the device and the end of the review. `basis` adds the
    /// shared space of a change that concerns one.
    fn review(
        &self,
        change: &Change,
        until: Timestamp,
        basis: Option<ContentDigest>,
    ) -> Result<String, HostError> {
        let bytes = Zeroizing::new(
            serde_json::to_vec(&(
                "harw.personal-uia.learning-control.review/v1",
                self.binding()?,
                self.device.record,
                (&self.snapshot, self.snapshot.fields.preferences()),
                self.state.generation,
                change,
                until,
                basis,
            ))
            .map_err(|_| HostError::Revoked)?,
        );
        Ok(blake3::keyed_hash(self.key, &bytes).to_hex().to_string())
    }

    fn apply(
        &self,
        request: &Apply<'_>,
        live: &dyn Fn() -> bool,
    ) -> Result<(Outcome, Snapshot, u64), HostError> {
        let member = self.device.member;
        let record = self.device.record;
        let id = digest(&(
            "harw.personal-uia.learning-control.request/v1",
            &record.instance,
            &member.device,
            member.key_fingerprint,
            request.request_id,
        ))?;
        let content = digest(&(
            request.expected,
            request.change,
            request.review,
            request.review_until,
        ))?;
        if let Some(known) = self.state.request(id) {
            // One request ID names one change for ever.
            if known.content != content {
                return Err(HostError::Revoked);
            }
            return Ok(self.answered(Outcome::Applied {
                revision: known.revision,
                receipt: known.receipt,
                replayed: true,
            }));
        }
        let latest = self
            .now
            .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))
            .map_err(|_| HostError::Revoked)?;
        if matches!(
            request.change,
            Change::Share { .. } | Change::Unshare { .. }
        ) {
            let outcome = self.apply_share(request, id, content, latest, live)?;
            return Ok(self.answered(outcome));
        }
        if request.expected != self.state.generation {
            return Ok(self.answered(Outcome::Conflict {}));
        }
        let receipt = digest(&(
            "harw.personal-uia.learning-control.receipt/v1",
            (self.binding()?, id, content),
            (&self.snapshot, self.snapshot.fields.preferences()),
            self.state.generation,
        ))?;
        let mut next = match self.candidate(request.change, id, receipt)? {
            Ok(next) => next,
            Err(outcome) => return Ok(self.answered(outcome)),
        };
        let review = self.review(request.change, request.review_until, None)?;
        if request.review_until <= self.now
            || request.review_until > latest
            || !bool::from(request.review.as_bytes().ct_eq(review.as_bytes()))
        {
            return Err(HostError::Revoked);
        }
        let revision = self
            .state
            .generation
            .checked_add(1)
            .ok_or(HostError::Revoked)?;
        next.state.remember_request(Mark {
            id,
            content,
            revision,
            receipt,
        });
        let changed: Vec<Claim> = next
            .state
            .claims()
            .iter()
            .filter(|(id, claim)| self.state.claims().get(*id) != Some(*claim))
            .map(|(_, claim)| claim.clone())
            .collect();
        // A message that a note cites may be excluded since the preview.
        let live = || {
            live()
                && Timestamp::now() < request.review_until
                && !changed.iter().any(|claim| self.cites_kept_out(claim))
        };
        // An uncertain write is an error here and is never repeated. The
        // request ID finds its result later.
        let stored = match &next.switch {
            Some(switch) => self.conversation(switch).commit(
                switch.remember,
                &self.snapshot,
                next.state,
                receipt,
                &live,
            )?,
            None => store::commit_learning_guarded(
                self.directory,
                self.path,
                record,
                &self.snapshot,
                next.state,
                next.fields,
                receipt,
                &live,
            )?,
        };
        let outcome = Outcome::Applied {
            revision,
            receipt,
            replayed: false,
        };
        Ok((outcome, stored, revision))
    }

    /// Compute the next state again from the stored one. `Err` holds the
    /// answer when there is nothing to review.
    fn candidate(
        &self,
        change: &Change,
        request: ContentDigest,
        receipt: ContentDigest,
    ) -> Result<Result<Candidate, Outcome>, HostError> {
        let mut state = self.state.clone();
        let mut fields = self.snapshot.fields.clone();
        let mut switch = None;
        let mut note = None;
        match change {
            Change::Configure { .. } => {
                if let Some(reason) = self.configure(&mut state, change)? {
                    return Ok(Err(Outcome::Refused { reason }));
                }
            }
            Change::SetManual { slot } => {
                let slot = slot_from_wire(*slot);
                state.policies.retain(|policy| policy.slot != slot);
                state.pending.retain(|row| row.event.slot != slot);
                state.incomplete.remove(&slot);
            }
            Change::Pause {} => state.paused = true,
            Change::Resume {} => state.paused = false,
            Change::Pin { field } => {
                state.pins.insert(field_from_wire(*field));
            }
            Change::Unpin { field } => {
                state.pins.remove(&field_from_wire(*field));
            }
            Change::Correct {
                slot,
                value,
                replaces,
            } => {
                let correction = Observation {
                    id: request,
                    witness: digest(&(
                        "harw.personal-uia.learning-control.correction/v1",
                        request,
                        change,
                    ))?,
                    slot: slot_from_wire(*slot),
                    evidence: Evidence::OwnerCorrection { request },
                    value: Some(value_from_wire(*value)),
                    replaces: Some(*replaces),
                };
                match self.correct(&mut state, correction, receipt)? {
                    Ok(corrected) => fields = corrected,
                    Err(outcome) => return Ok(Err(outcome)),
                }
            }
            Change::Forget { slot } => {
                fields = state.forget(&self.snapshot, slot_from_wire(*slot));
            }
            Change::Conversation { thread, remember } => {
                let session = match session_of(self.directory, self.device.record, thread.as_ref())
                {
                    Ok(session) => session,
                    // Not listed, or of a project, which has its own rules.
                    Err(HostError::NotFound) => {
                        return Ok(Err(Outcome::Refused {
                            reason: Refusal::NotSupported,
                        }));
                    }
                    Err(error) => return Err(error),
                };
                let chosen = Switch {
                    thread: thread.clone(),
                    session,
                    remember: *remember,
                };
                match &chosen.thread {
                    _ if chosen.remember => {}
                    None => state.exclude_conversation(),
                    Some(thread) => self.conversation(&chosen).discard(thread, &mut state)?,
                }
                switch = Some(chosen);
            }
            Change::Note { change } => match self.note_change(&mut state, change)? {
                Ok(noted) => note = Some(noted),
                Err(outcome) => return Ok(Err(outcome)),
            },
            // These have their own path and never touch the learning state.
            Change::Share { .. } | Change::Unshare { .. } => return Err(HostError::Revoked),
        }
        let changed = match &switch {
            Some(switch) => {
                self.conversation(switch)
                    .changes(&self.state, switch.remember)?
                    || state != self.state
            }
            None => state != self.state,
        };
        if !changed {
            return Ok(Err(Outcome::Unchanged {}));
        }
        Ok(Ok(Candidate {
            state,
            fields,
            switch,
            note,
        }))
    }

    /// The note fields with their limits and the notes that were taken over.
    fn note_fields(&self) -> Result<Outcome, HostError> {
        let binding = note_mode_binding(self.device.record)?;
        let own = self.state.owner_fields().iter();
        let rows = BUILT_IN
            .iter()
            .map(|(field, spec)| (*field, *spec, true))
            .chain(own.map(|(field, spec)| (field.as_str(), *spec, false)))
            .map(|(field, spec, built_in)| {
                let used = self
                    .state
                    .claims()
                    .values()
                    .filter(|claim| claim.field == field)
                    .count();
                Ok(AssistantLearningNoteFieldRow {
                    field: field.to_owned(),
                    built_in,
                    subject: subject_to_wire(spec.subject),
                    max_chars: spec.max_chars,
                    max_entries: spec.max_entries,
                    used: position(used)?,
                    max_days: spec.max_days,
                    sensitivity: sensitivity_to_wire(spec.sensitivity),
                    proposals: spec.update == ClaimUpdate::Review
                        && self.base.permits_notes(spec.subject),
                    automatic_allowed: self.automatic_field(field, &spec).is_ok(),
                    automatic: self
                        .state
                        .note_mode(field, binding, self.now)
                        .map(mode_to_wire),
                })
            })
            .collect::<Result<Vec<_>, HostError>>()?;
        Ok(Outcome::NoteFields {
            rows,
            automatic_notes: self.state.automatic_notes().iter().copied().collect(),
        })
    }

    fn automatic_field(&self, field: &str, spec: &FieldSpec) -> Result<(), Closed> {
        automatic_note_field(self.base, &self.snapshot, &self.state, field, spec)
    }

    fn cites_kept_out(&self, claim: &Claim) -> bool {
        cited_messages(claim).any(|message| kept_out_anywhere(self.directory, message))
    }

    /// Change the notes on the copied state. `Err` holds the answer when there
    /// is nothing to review.
    fn note_change(
        &self,
        state: &mut State,
        change: &NoteChange,
    ) -> Result<Result<Noted, Outcome>, HostError> {
        let known = |id: &ContentDigest| {
            self.state
                .claims()
                .get(id)
                .map(|claim| (*id, claim.clone()))
        };
        let refused = |reason| Ok(Err(Outcome::NoteRefused { reason }));
        match change {
            NoteChange::Accept {
                note,
                for_model,
                sensitivity,
            } => self.accept(state, *note, *for_model, *sensitivity),
            // These two only take away. They also work while learning is paused,
            // the conversation is excluded or the definition forbids notes.
            NoteChange::Reject { note } => {
                let Some(row) =
                    known(note).filter(|(_, claim)| claim.state == ClaimState::Proposed)
                else {
                    return refused(NoteRefusal::UnknownNote);
                };
                state.remove_claim(*note);
                Ok(Ok(Noted::removed(Some(row))))
            }
            NoteChange::Remove { note } => {
                let Some(row) = known(note) else {
                    return refused(NoteRefusal::UnknownNote);
                };
                state.remove_claim(*note);
                Ok(Ok(Noted::removed(Some(row))))
            }
            NoteChange::Add { .. } => self.add(state, change),
            NoteChange::Automatic {
                field,
                budget,
                expires_at,
                for_model,
                sensitivity,
            } => {
                let Some(spec) = self.state.claim_spec(field) else {
                    return refused(NoteRefusal::UnknownField);
                };
                if let Err(closed) = self.automatic_field(field, &spec) {
                    return Ok(Err(Outcome::Refused {
                        reason: match closed {
                            Closed::NotSupported => Refusal::NotSupported,
                            Closed::OwnerSet => Refusal::OwnerSet,
                            Closed::Pinned => Refusal::Pinned,
                            Closed::Paused => Refusal::Paused,
                            Closed::NotPermitted => Refusal::NotPermitted,
                        },
                    }));
                }
                let days = i64::from(ASSISTANT_LEARNING_NOTE_MODE_DAYS);
                let latest = self
                    .now
                    .checked_add(SignedDuration::from_hours(24 * days))
                    .map_err(|_| HostError::Revoked)?
                    .min(self.device.expires_at);
                if *expires_at <= self.now || *expires_at > latest {
                    return Ok(Err(Outcome::Refused {
                        reason: Refusal::OutsideTime,
                    }));
                }
                let sensitivity = sensitivity.map_or(spec.sensitivity, sensitivity_from_wire);
                if sensitivity == Sensitivity::Sensitive {
                    return refused(NoteRefusal::Terms);
                }
                let mode = NoteMode {
                    binding: note_mode_binding(self.device.record)?,
                    expires_at: *expires_at,
                    remaining: *budget,
                    destination: destination(*for_model),
                    sensitivity,
                };
                state.set_note_mode(field, mode);
                Ok(Ok(Noted {
                    effect: match (mode.destination, sensitivity) {
                        (Destination::Owner, _) => NoteEffect::OwnerOnly,
                        (Destination::Model, Sensitivity::Normal) => NoteEffect::WhenDisclosed,
                        (Destination::Model, _) => NoteEffect::Unclassified,
                    },
                    note: None,
                    replaces: None,
                    mode: Some(mode_to_wire(mode)),
                }))
            }
            NoteChange::StopAutomatic { field } => Ok(if state.end_note_mode(field) {
                Ok(Noted::removed(None))
            } else {
                Err(Outcome::Unchanged {})
            }),
        }
    }

    /// Accept a waiting note or change who may read an active one. Without a
    /// choice the stored release stays, which a proposal starts carefully.
    fn accept(
        &self,
        state: &mut State,
        id: ContentDigest,
        for_model: Option<bool>,
        sensitivity: Option<AssistantSensitivity>,
    ) -> Result<Result<Noted, Outcome>, HostError> {
        let refused = |reason| Ok(Err(Outcome::NoteRefused { reason }));
        let Some(stored) = self.state.claims().get(&id) else {
            return refused(NoteRefusal::UnknownNote);
        };
        if stored.expired(self.now) {
            return Ok(Err(Outcome::Refused {
                reason: Refusal::OutsideTime,
            }));
        }
        let spec = self
            .state
            .claim_spec(&stored.field)
            .ok_or(HostError::Revoked)?;
        if !self.base.permits_notes(spec.subject) {
            return Ok(Err(Outcome::Refused {
                reason: Refusal::NotPermitted,
            }));
        }
        let claim = Claim {
            destination: for_model.map_or(stored.destination, destination),
            sensitivity: sensitivity.map_or(stored.sensitivity, sensitivity_from_wire),
            state: ClaimState::Active,
            ..stored.clone()
        };
        if claim == *stored && !self.state.is_automatic(&id) {
            return Ok(Err(Outcome::Unchanged {}));
        }
        if let Err(refusal) = claim.admitted(&spec) {
            return refused(refusal_to_wire(refusal));
        }
        // An unreadable choice counts as excluded.
        if claim.from_conversation()
            && (!may_remember(self.directory, &self.device.record.canonical_session)
                || self.cites_kept_out(&claim))
        {
            return refused(NoteRefusal::SourceExcluded);
        }
        state.release_claim(id, claim.destination, claim.sensitivity)?;
        Ok(Ok(Noted {
            effect: effect(&claim),
            note: Some((id, claim)),
            replaces: None,
            mode: None,
        }))
    }

    /// Store an entry of the owner. As on the coordinator it needs no
    /// permission to learn, because nothing is learned here.
    fn add(
        &self,
        state: &mut State,
        change: &NoteChange,
    ) -> Result<Result<Noted, Outcome>, HostError> {
        let NoteChange::Add {
            field,
            text,
            reason,
            for_model,
            sensitivity,
            valid_until,
            replaces,
        } = change
        else {
            return Err(HostError::Revoked);
        };
        let refused = |reason| Ok(Err(Outcome::NoteRefused { reason }));
        let Some(spec) = self.state.claim_spec(field) else {
            return refused(NoteRefusal::UnknownField);
        };
        let latest = spec.latest_end(self.now);
        if valid_until
            .is_some_and(|end| end <= self.now || latest.is_some_and(|latest| end > latest))
        {
            return Ok(Err(Outcome::Refused {
                reason: Refusal::OutsideTime,
            }));
        }
        let claim = Claim {
            field: field.clone(),
            text: text.clone(),
            reason: reason.clone(),
            sources: vec![ClaimSource::OwnerEntry {}],
            assertion: Assertion::Stated,
            scope: PreferenceScope::Instance,
            project: None,
            confidence: None,
            observed_at: self.now,
            valid_until: valid_until.or(latest),
            sensitivity: sensitivity.map_or(spec.sensitivity, sensitivity_from_wire),
            destination: destination(*for_model),
            state: ClaimState::Active,
        };
        if let Err(refusal) = claim.admitted(&spec) {
            return refused(refusal_to_wire(refusal));
        }
        let id = claim.id().map_err(|_| HostError::Revoked)?;
        let old = match replaces {
            None => None,
            Some(old) => match self.state.claims().get(old) {
                Some(claim) => Some((*old, claim.clone())),
                None => return refused(NoteRefusal::UnknownNote),
            },
        };
        match &old {
            Some((old, _)) => {
                state.remove_claim(*old);
            }
            // The same statement of the owner is already there.
            None if self.state.claims().get(&id).is_some_and(|known| {
                known.state == ClaimState::Active
                    && !known.expired(self.now)
                    && !self.state.is_automatic(&id)
            }) =>
            {
                return Ok(Err(Outcome::Unchanged {}));
            }
            None => {}
        }
        if !state.put_claim(claim.clone(), self.now)? {
            return refused(NoteRefusal::NoRoom);
        }
        Ok(Ok(Noted {
            effect: effect(&claim),
            note: Some((id, claim)),
            replaces: old,
            mode: None,
        }))
    }

    /// Why the owner's own choices or the pause stand against the slot.
    fn protected(&self, slot: Slot) -> Option<Refusal> {
        if self.snapshot.fields.owner().owns(slot.field) {
            Some(Refusal::OwnerSet)
        } else if self.state.pins.contains(&slot.field) {
            Some(Refusal::Pinned)
        } else if self.state.paused {
            Some(Refusal::Paused)
        } else {
            None
        }
    }

    /// Narrow a policy that the owner approved for exactly this device. Its
    /// binding, code and approval stay, because none of them names the values
    /// that change here.
    fn configure(&self, state: &mut State, change: &Change) -> Result<Option<Refusal>, HostError> {
        let Change::Configure {
            slot,
            mode,
            sources: _,
            interval_seconds,
            budget,
            expires_at,
            allow_model,
            allow_remote_review,
        } = change
        else {
            return Err(HostError::Revoked);
        };
        let slot = slot_from_wire(*slot);
        let Some(policy) = state.policies.iter_mut().find(|policy| policy.slot == slot) else {
            return Ok(Some(Refusal::NotPermitted));
        };
        if slot.work()
            || *mode != AssistantLearningMode::Propose
            || *allow_model
            || policy.mode != Mode::Propose
            || !self.device.approved(*policy)?
            || !self.base.permits_learning(slot.field, false)
        {
            return Ok(Some(Refusal::NotPermitted));
        }
        if let Some(reason) = self.protected(slot) {
            return Ok(Some(reason));
        }
        if *expires_at <= self.now || *expires_at > policy.expires_at {
            return Ok(Some(Refusal::OutsideTime));
        }
        if *budget > policy.remaining || *interval_seconds < policy.interval_seconds {
            return Ok(Some(Refusal::NotPermitted));
        }
        policy.expires_at = *expires_at;
        policy.remaining = *budget;
        policy.interval_seconds = *interval_seconds;
        if !allow_remote_review {
            policy.remote = None;
        }
        Ok(None)
    }

    /// Replace one active value under the same limits as a reviewed message.
    /// Waiting messages of the slot are older than this decision and are
    /// discarded. The last checked message stays the floor for later ones.
    fn correct(
        &self,
        state: &mut State,
        event: Observation,
        receipt: ContentDigest,
    ) -> Result<Result<PersonalPersonaOverrides, Outcome>, HostError> {
        let refused = |reason| Ok(Err(Outcome::Refused { reason }));
        let slot = event.slot;
        if slot.work() {
            return refused(Refusal::NotSupported);
        }
        if !may_remember(self.directory, &self.device.record.canonical_session) {
            return refused(Refusal::NotPermitted);
        }
        let policy = match self.policy(slot) {
            Some(policy) if self.device.approved(policy)? => policy,
            _ => return refused(Refusal::NotPermitted),
        };
        if let Some(reason) = self.protected(slot) {
            return refused(reason);
        }
        if policy.expires_at <= self.now {
            return refused(Refusal::OutsideTime);
        }
        let active = self
            .snapshot
            .fields
            .preferences()
            .iter()
            .find(|row| slot.matches(row))
            .map(|row| row.source);
        if active.is_none()
            || active != event.replaces
            || !proposals::allowed(
                &self.device,
                (&self.snapshot, &self.state),
                self.base,
                policy,
            )?
        {
            return refused(Refusal::NotPermitted);
        }
        match self.state.preflight(event, policy, self.now) {
            Ok(None) => {}
            // The next check of this slot is not due yet.
            Err(HostError::Busy(_)) => return refused(Refusal::OutsideTime),
            Ok(Some(_)) => return Err(HostError::Revoked),
            Err(error) => return Err(error),
        }
        match Context::gate(&self.snapshot, event, self.base, policy)? {
            Verdict::Applied => {}
            Verdict::Unchanged => return Ok(Err(Outcome::Unchanged {})),
            _ => return Err(HostError::Revoked),
        }
        let before = self.snapshot.revision;
        let check = Check {
            id: event.id,
            witness: event.witness,
            slot,
            evidence: event.evidence,
            policy: policy.code,
            checked_at: self.now,
            before,
            after: before.checked_add(1).ok_or(HostError::Revoked)?,
            verdict: Verdict::Applied,
            receipt,
            processor: None,
            reservation: None,
            message: None,
        };
        let fields = state.record(&self.snapshot, event, policy, check, false)?;
        validate_all(self.base, &fields, self.now)?;
        state.pending.retain(|row| row.event.slot != slot);
        Ok(Ok(fields))
    }
}

fn source_of(slot: Slot) -> AssistantLearningSource {
    if slot.work() {
        AssistantLearningSource::VerifiedWork
    } else {
        AssistantLearningSource::OwnerMessages
    }
}

fn slot_to_wire(slot: Slot) -> AssistantLearningSlot {
    AssistantLearningSlot {
        field: field_to_wire(slot.field),
        scope: scope_to_wire(slot.scope),
    }
}

fn scope_to_wire(scope: PreferenceScope) -> AssistantLearningScope {
    match scope {
        PreferenceScope::Instance => AssistantLearningScope::Instance,
        PreferenceScope::Converse => AssistantLearningScope::Converse,
        PreferenceScope::Explain => AssistantLearningScope::Explain,
        PreferenceScope::ExploreIdea => AssistantLearningScope::ExploreIdea,
        PreferenceScope::Draft => AssistantLearningScope::Draft,
        PreferenceScope::Plan => AssistantLearningScope::Plan,
    }
}

/// What an active note does. Whether a disclosure approval exists is not known
/// here, so nothing claims that the model reads it.
fn effect(claim: &Claim) -> NoteEffect {
    match claim.model_reach() {
        ModelReach::Owner => NoteEffect::OwnerOnly,
        ModelReach::Unclassified => NoteEffect::Unclassified,
        ModelReach::Project => NoteEffect::Project,
        ModelReach::WhenDisclosed => NoteEffect::WhenDisclosed,
    }
}

fn destination(for_model: bool) -> Destination {
    if for_model {
        Destination::Model
    } else {
        Destination::Owner
    }
}

fn mode_to_wire(mode: NoteMode) -> AssistantLearningNoteMode {
    AssistantLearningNoteMode {
        remaining: mode.remaining,
        expires_at: mode.expires_at,
        for_model: mode.destination == Destination::Model,
        sensitivity: sensitivity_to_wire(mode.sensitivity),
    }
}

fn subject_to_wire(subject: ClaimSubject) -> AssistantLearningNoteSubject {
    match subject {
        ClaimSubject::Assistant => AssistantLearningNoteSubject::Assistant,
        ClaimSubject::User => AssistantLearningNoteSubject::User,
        ClaimSubject::Interaction => AssistantLearningNoteSubject::Interaction,
    }
}

fn refusal_to_wire(refusal: ClaimRefusal) -> NoteRefusal {
    match refusal {
        ClaimRefusal::Text => NoteRefusal::Text,
        ClaimRefusal::Screened => NoteRefusal::Screened,
        ClaimRefusal::Terms => NoteRefusal::Terms,
    }
}

fn sensitivity_from_wire(sensitivity: AssistantSensitivity) -> Sensitivity {
    match sensitivity {
        AssistantSensitivity::Unspecified => Sensitivity::Unspecified,
        AssistantSensitivity::Normal => Sensitivity::Normal,
        AssistantSensitivity::Sensitive => Sensitivity::Sensitive,
    }
}

fn sensitivity_to_wire(sensitivity: Sensitivity) -> AssistantSensitivity {
    match sensitivity {
        Sensitivity::Unspecified => AssistantSensitivity::Unspecified,
        Sensitivity::Normal => AssistantSensitivity::Normal,
        Sensitivity::Sensitive => AssistantSensitivity::Sensitive,
    }
}

fn slot_from_wire(slot: AssistantLearningSlot) -> Slot {
    Slot {
        field: field_from_wire(slot.field),
        scope: match slot.scope {
            AssistantLearningScope::Instance => PreferenceScope::Instance,
            AssistantLearningScope::Converse => PreferenceScope::Converse,
            AssistantLearningScope::Explain => PreferenceScope::Explain,
            AssistantLearningScope::ExploreIdea => PreferenceScope::ExploreIdea,
            AssistantLearningScope::Draft => PreferenceScope::Draft,
            AssistantLearningScope::Plan => PreferenceScope::Plan,
        },
    }
}

fn field_to_wire(field: PreferenceField) -> AssistantLearnedField {
    match field {
        PreferenceField::CommunicationStyle => AssistantLearnedField::CommunicationStyle,
        PreferenceField::Interests => AssistantLearnedField::Interests,
        PreferenceField::SelfDescription => AssistantLearnedField::SelfDescription,
        PreferenceField::WorkingStyle => AssistantLearnedField::WorkingStyle,
    }
}

fn field_from_wire(field: AssistantLearnedField) -> PreferenceField {
    match field {
        AssistantLearnedField::CommunicationStyle => PreferenceField::CommunicationStyle,
        AssistantLearnedField::Interests => PreferenceField::Interests,
        AssistantLearnedField::SelfDescription => PreferenceField::SelfDescription,
        AssistantLearnedField::WorkingStyle => PreferenceField::WorkingStyle,
    }
}

fn value_to_wire(value: PreferenceValue) -> AssistantLearnedValue {
    match value {
        PreferenceValue::Concise => AssistantLearnedValue::Concise,
        PreferenceValue::Detailed => AssistantLearnedValue::Detailed,
        PreferenceValue::Conversational => AssistantLearnedValue::Conversational,
        PreferenceValue::Formal => AssistantLearnedValue::Formal,
        PreferenceValue::Music => AssistantLearnedValue::Music,
        PreferenceValue::Science => AssistantLearnedValue::Science,
        PreferenceValue::Literature => AssistantLearnedValue::Literature,
        PreferenceValue::Art => AssistantLearnedValue::Art,
        PreferenceValue::VerifiedCheckpoint => AssistantLearnedValue::VerifiedCheckpoint,
        PreferenceValue::EvidenceFirst => AssistantLearnedValue::EvidenceFirst,
        PreferenceValue::AttemptAware => AssistantLearnedValue::AttemptAware,
    }
}

fn value_from_wire(value: AssistantLearnedValue) -> PreferenceValue {
    match value {
        AssistantLearnedValue::Concise => PreferenceValue::Concise,
        AssistantLearnedValue::Detailed => PreferenceValue::Detailed,
        AssistantLearnedValue::Conversational => PreferenceValue::Conversational,
        AssistantLearnedValue::Formal => PreferenceValue::Formal,
        AssistantLearnedValue::Music => PreferenceValue::Music,
        AssistantLearnedValue::Science => PreferenceValue::Science,
        AssistantLearnedValue::Literature => PreferenceValue::Literature,
        AssistantLearnedValue::Art => PreferenceValue::Art,
        AssistantLearnedValue::VerifiedCheckpoint => PreferenceValue::VerifiedCheckpoint,
        AssistantLearnedValue::EvidenceFirst => PreferenceValue::EvidenceFirst,
        AssistantLearnedValue::AttemptAware => PreferenceValue::AttemptAware,
    }
}

#[cfg(test)]
mod named_tests {
    use harw_protocol::{
        project_memory::PartId,
        uia::{AssistantOwnerWorkReference, CoordinatorRef},
    };
    use harw_types::{DeviceId, NodeId, TenantId};

    use super::*;
    use crate::{
        personal_uia_persona::store::tests::{fixture, private_fixture_dir},
        personal_uia_threads::store_test_threads,
    };

    #[test]
    fn a_named_conversation_has_its_own_switch() -> Result<(), Box<dyn std::error::Error>> {
        let folder = private_fixture_dir()?;
        let (record, directory) = (&fixture()?, &open_private(folder.path())?);
        let listed = store_test_threads(directory, &record.instance, &[("one", false)])?;
        let thread = &AssistantThreadId::parse(listed[0].as_str())?;
        let member = &VerifiedUserMembership {
            user_id: "u_10000000000000000000000000000000".to_owned(),
            tenant: TenantId::try_from_str("persona-tenant")?,
            device: DeviceId::try_from_str("phone")?,
            node: NodeId::try_from_str("phone-node")?,
            key_fingerprint: [3; 32],
            issued_revision: 1,
        };
        let instance = &AssistantInstanceRef {
            key: record.instance.clone(),
            coordinator: CoordinatorRef {
                epoch: NonZeroU64::MIN,
                node: record.coordinator_node.clone(),
                key_fingerprint: record.coordinator_key,
            },
        };
        let base = &PersonalPersonaProjection::compile_local(
            r#"
schema = "harwness.agent/v1"
id = "user.agent.local@1"
version = "1.0.0"
role = "user-interface"
specialization = "terminal-ui"
name = "Sage"
[persona.identity]
gender = "female"
"#,
        )?
        .ok_or("expected a persona")?;
        let now = Timestamp::now();
        let until = now.checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))?;
        let run = |action: Action| -> Result<Outcome, Box<dyn std::error::Error>> {
            let (snapshot, state) = store::peek_learning(directory, record)?;
            let control = Control {
                device: Device {
                    profile: "default",
                    identity: (1, 2),
                    member,
                    record,
                    grant: NonZeroU64::MIN,
                    expires_at: Timestamp::MAX,
                },
                instance,
                home: folder.path(),
                directory,
                path: folder.path(),
                base,
                snapshot,
                state,
                key: &[7; 32],
                now,
                until,
            };
            let request = Request {
                instance: instance.clone(),
                definition: record.definition.clone(),
                config_revision: record.config_revision,
                grant_revision: NonZeroU64::MIN,
                action,
            };
            request.validate().map_err(|_| "invalid request")?;
            Ok(control.reply(&request, &|| true)?.0.result)
        };
        let shown = |thread: Option<&AssistantThreadId>| -> Result<
            Option<AssistantConversationMemory>,
            Box<dyn std::error::Error>,
        > {
            let thread = thread.cloned();
            match run(Action::Status { thread })? {
                Outcome::Status { conversation, .. } => Ok(conversation),
                _ => Err("expected a status".into()),
            }
        };
        let choice = |thread: Option<&AssistantThreadId>, remember| {
            Some(AssistantConversationMemory {
                thread: thread.cloned(),
                remember,
            })
        };

        // The same message waits in both conversations.
        let (snapshot, mut state) = store::load_learning(directory, record)?;
        let slot = Slot {
            field: PreferenceField::CommunicationStyle,
            scope: PreferenceScope::Converse,
        };
        let code = ContentDigest::of(b"code");
        state.policies.push(Policy {
            slot,
            binding: ContentDigest::of(b"binding"),
            code,
            mode: Mode::Propose,
            expires_at: until,
            remaining: 5,
            interval_seconds: 60,
            allow_model: false,
            processor: None,
            remote: None,
        });
        let user_message = ItemId::try_from_str("message")?;
        for thread in [None, Some(thread)] {
            let session = session_of(directory, record, thread)?;
            let message = event::message_event(record, &session, &user_message)?;
            state.pending.push(ingest::Queued {
                event: Observation {
                    id: message,
                    witness: ContentDigest::of(b"witness"),
                    slot,
                    evidence: Evidence::OwnerMessage {
                        sequence: 1,
                        message,
                    },
                    value: Some(PreferenceValue::Concise),
                    replaces: None,
                },
                source: AssistantOwnerWorkReference {
                    version: AssistantOwnerWorkReference::VERSION,
                    instance: instance.clone(),
                    config_revision: record.config_revision,
                    client_request_id: ItemId::try_from_str("request")?,
                    user_message: user_message.clone(),
                    assistant_message: ItemId::try_from_str("answer")?,
                    text_digest: ContentDigest::of(b"text"),
                },
                policy: code,
                revision: 0,
                sensitivity: Default::default(),
                valid_until: None,
                thread: thread.cloned(),
            });
        }
        let fields = snapshot.fields.clone();
        store::commit_learning(
            directory,
            folder.path(),
            record,
            &snapshot,
            state,
            fields,
            ContentDigest::of(b"fixture"),
        )?;

        assert!(shown(Some(thread))? == choice(Some(thread), true));
        let project = AssistantThreadId::for_project(&PartId::parse(&"a".repeat(64))?);
        let expected = store::peek_learning(directory, record)?.1.generation;
        for unknown in [AssistantThreadId::parse("unlisted")?, project] {
            assert!(shown(Some(&unknown))?.is_none());
            let change = Change::Conversation {
                thread: Some(unknown),
                remember: false,
            };
            assert!(matches!(
                run(Action::Preview { expected, change })?,
                Outcome::Refused {
                    reason: Refusal::NotSupported
                }
            ));
        }

        let change = Change::Conversation {
            thread: Some(thread.clone()),
            remember: false,
        };
        let Outcome::Review {
            review,
            review_until,
            discards: 1,
            ..
        } = run(Action::Preview {
            expected,
            change: change.clone(),
        })?
        else {
            return Err("expected a review that discards one row".into());
        };
        let applied = run(Action::Apply {
            expected,
            change,
            review,
            review_until,
            request_id: "request-1".to_owned(),
        })?;
        assert!(matches!(
            applied,
            Outcome::Applied {
                replayed: false,
                ..
            }
        ));
        assert!(shown(Some(thread))? == choice(Some(thread), false));
        assert!(shown(None)? == choice(None, true));
        let state = store::peek_learning(directory, record)?.1;
        assert_eq!(state.pending.len(), 1);
        assert!(state.pending[0].thread.is_none());
        Ok(())
    }
}
