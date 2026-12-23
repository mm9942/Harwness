//! Reconcile one owner-selected committed event. Generated text, peer reports,
//! uncommitted messages and private fact stores are never event sources.
//!
//! The daily look back proposes a note here. The text is a guess of the model,
//! so an Owner device must accept it before it counts. Only a field with a live
//! automatic mode takes it over at once, and only from the owner's own messages.

use harw_memory::facts::Sensitivity;
use harw_protocol::uia::{AssistantCapability, AssistantOwnerWorkReference};
use harw_runtime::personal_persona::{
    catalog::{BUILT_IN, ClaimSubject, ClaimUpdate, FieldSpec},
    claim::{
        Assertion, ClaimRefusal, ClaimSource, ClaimState, Confidence, Destination, MAX_SOURCES,
    },
};
use harw_session_host::{
    CompletedPersonalUiaReceipt, PersonalUiaReceiptRequest, membership::VerifiedUserMembership,
    read_persistent_uia_completed_receipt,
};
use harw_session_store::TranscriptStore;
use harw_types::{SessionId, ThreadId, WorkId};

use super::{
    state::{NoteMode, note_mode_binding},
    *,
};

pub(super) fn directive(
    policy: Policy,
    value: &str,
    replaces: Option<ContentDigest>,
) -> Result<String, HostError> {
    let source = replaces.map_or_else(
        || "/prefer".to_owned(),
        |id| format!("/correct-preference {id}"),
    );
    Ok(format!(
        "{source} {} {} {} {value}",
        policy.code,
        key(policy.slot.scope)?,
        key(policy.slot.field)?
    ))
}

/// The same message always has the same event ID. The session is the one of its
/// conversation, so the same message ID in another conversation has another.
pub(super) fn message_event(
    record: &PersonalUiaRecord,
    session: &SessionId,
    user_message: &ItemId,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.preference-message/v1",
        &record.instance,
        session,
        user_message,
    ))
}

/// The completed pair of a message, read in its own conversation. The caller
/// asks whether the message may teach.
pub(crate) fn completed_pair(
    (catalog, record): (&PersonalUiaCatalog, &PersonalUiaRecord),
    instance_dir: &Path,
    member: &VerifiedUserMembership,
    thread: Option<&AssistantThreadId>,
    source: &AssistantOwnerWorkReference,
) -> Result<CompletedPersonalUiaReceipt, HostError> {
    let transcripts = TranscriptStore::new(&instance_dir.join("transcripts"));
    let request = PersonalUiaReceiptRequest {
        client_request_id: &source.client_request_id,
        user_message: &source.user_message,
        assistant_message: &source.assistant_message,
        text_digest: source.text_digest,
    };
    match thread {
        None => {
            read_persistent_uia_completed_receipt(catalog, record, &transcripts, member, request)
        }
        Some(thread) if conversation::in_project(thread) => Err(HostError::NotFound),
        Some(thread) => CompletedPersonalUiaReceipt::read_in_thread(
            catalog,
            record,
            &transcripts,
            member,
            &ThreadId::from_str(thread.as_str()),
            request,
        ),
    }
}

/// [`State::preflight`] for a message of one conversation. A position is only
/// compared within its own conversation. Checks of another conversation keep
/// their effect on the interval, the budget and the room. An excluded message
/// that still waits blocks nothing.
pub(super) fn preflight(
    directory: &File,
    record: &PersonalUiaRecord,
    state: &State,
    (thread, event): (Option<&AssistantThreadId>, Observation),
    policy: Policy,
    now: Timestamp,
) -> Result<Option<Check>, HostError> {
    if !matches!(event.evidence, Evidence::OwnerMessage { .. }) {
        return Ok(state.preflight(event, policy, now)?.cloned());
    }
    let mut view = state.clone();
    view.pending
        .retain(|row| row.thread.as_ref() == thread && row.teaches(directory, record));
    let places = Places::read(directory, record, thread)?;
    for check in &mut view.checks {
        if check.id != event.id && check.slot == event.slot && places.foreign(record, check)? {
            check.evidence = Evidence::OwnerCorrection { request: check.id };
        }
    }
    Ok(view.preflight(event, policy, now)?.cloned())
}

/// Whether the message of a check may be shown as one of the main conversation.
/// One that is not known to be so is only shown while the list of the named
/// conversations proves that it is none of theirs.
pub(super) fn of_main(directory: &File, record: &PersonalUiaRecord, check: &Check) -> bool {
    let Some(message) = &check.message else {
        return true;
    };
    let Evidence::OwnerMessage { message: event, .. } = check.evidence else {
        return true;
    };
    if message_event(record, &record.canonical_session, message).ok() == Some(event) {
        return true;
    }
    crate::personal_uia_threads::sessions(directory, record)
        .and_then(|named| Places::Main(named).foreign(record, check))
        .is_ok_and(|foreign| !foreign)
}

/// The sessions that decide to which conversation an older check belongs.
enum Places {
    /// For the main conversation, all named ones.
    Main(Vec<SessionId>),
    Named(SessionId),
}

impl Places {
    fn read(
        directory: &File,
        record: &PersonalUiaRecord,
        thread: Option<&AssistantThreadId>,
    ) -> Result<Self, HostError> {
        Ok(match thread {
            // Without the list every older check still counts for the main one.
            None => Self::Main(
                crate::personal_uia_threads::sessions(directory, record).unwrap_or_default(),
            ),
            Some(_) => Self::Named(conversation::session_of(directory, record, thread)?),
        })
    }

    /// The main conversation gives up a position only with proof. An older check
    /// names no message and belongs to it.
    fn foreign(&self, record: &PersonalUiaRecord, check: &Check) -> Result<bool, HostError> {
        let Evidence::OwnerMessage { message: event, .. } = check.evidence else {
            return Ok(false);
        };
        let of = |session: &SessionId| {
            check.message.as_ref().map_or(Ok(false), |message| {
                message_event(record, session, message).map(|id| id == event)
            })
        };
        match self {
            Self::Named(session) => Ok(!of(session)?),
            Self::Main(_) if of(&record.canonical_session)? => Ok(false),
            Self::Main(named) => {
                for session in named {
                    if of(session)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
        }
    }
}

pub(super) enum Input<'a> {
    Message {
        slot: Slot,
        /// The conversation of the message. None is the main one.
        thread: Option<&'a AssistantThreadId>,
        source: &'a AssistantOwnerWorkReference,
        value: PreferenceValue,
        replaces: Option<ContentDigest>,
    },
    Work {
        slot: Slot,
        trigger: &'a str,
        work: &'a str,
        outcome: Outcome,
    },
}

pub(super) struct MessageSource<'a> {
    pub catalog: &'a PersonalUiaCatalog,
    pub record: &'a PersonalUiaRecord,
    pub directory: &'a File,
    pub path: &'a Path,
    pub member: &'a VerifiedUserMembership,
    pub epoch: NonZeroU64,
    /// The conversation of the message. None is the main one.
    pub thread: Option<&'a AssistantThreadId>,
}

impl MessageSource<'_> {
    pub(super) fn message(
        &self,
        source: &AssistantOwnerWorkReference,
        policy: Policy,
        value: PreferenceValue,
        replaces: Option<ContentDigest>,
    ) -> Result<Observation, HostError> {
        if policy.slot.work()
            || value.field() != policy.slot.field
            || !crate::personal_uia_memory::matches_source(source, self.record, self.epoch)
            || !may_teach(
                self.directory,
                self.record,
                self.thread,
                &source.user_message,
            )
        {
            return Err(HostError::Revoked);
        }
        let text = directive(policy, &key(value)?, replaces)?;
        if ContentDigest::of(text.as_bytes()) != source.text_digest {
            return Err(HostError::Denied(
                "Der Beleg gehört nicht zur exakten Präferenzanweisung.".into(),
            ));
        }
        let receipt = completed_pair(
            (self.catalog, self.record),
            self.path,
            self.member,
            self.thread,
            source,
        )?;
        let session = conversation::session_of(self.directory, self.record, self.thread)?;
        let message = message_event(self.record, &session, &source.user_message)?;
        Ok(Observation {
            id: message,
            witness: receipt.witness_digest(),
            slot: policy.slot,
            evidence: Evidence::OwnerMessage {
                sequence: receipt.user_sequence(),
                message,
            },
            value: Some(value),
            replaces,
        })
    }
}

impl Context<'_> {
    pub(super) fn message(
        &self,
        thread: Option<&AssistantThreadId>,
        source: &AssistantOwnerWorkReference,
        policy: Policy,
        value: PreferenceValue,
        replaces: Option<ContentDigest>,
    ) -> Result<Observation, HostError> {
        MessageSource {
            catalog: self.catalog,
            record: self.record,
            directory: self.directory,
            path: &self.target.instance_dir(),
            member: self.target.member(),
            epoch: self.epoch,
            thread,
        }
        .message(source, policy, value, replaces)
    }

    pub(super) fn work(
        &self,
        slot: Slot,
        trigger: &WorkId,
        work: &WorkId,
        outcome: Outcome,
    ) -> Result<Observation, HostError> {
        if !slot.work() || !slot.valid() {
            return Err(HostError::Revoked);
        }
        let (body, result) =
            crate::personal_uia_result::reviewed_cycle(self.home, self.target, trigger, work)?;
        if !result.requires_owner_acceptance {
            return Err(HostError::Revoked);
        }
        let value = match (slot.field, outcome) {
            (PreferenceField::SelfDescription, Outcome::Useful) => {
                Some(PreferenceValue::VerifiedCheckpoint)
            }
            (PreferenceField::WorkingStyle, Outcome::Useful)
                if result.attempt_epoch == NonZeroU64::MIN =>
            {
                Some(PreferenceValue::EvidenceFirst)
            }
            (PreferenceField::WorkingStyle, Outcome::Useful) => Some(PreferenceValue::AttemptAware),
            _ => None,
        };
        Ok(Observation {
            id: digest(&(
                "harw.personal-uia.preference-work/v1",
                &self.record.instance,
                &self.record.canonical_session,
                trigger,
                work,
                slot,
            ))?,
            witness: ContentDigest::of(body.as_bytes()),
            slot,
            evidence: Evidence::VerifiedWork {
                attempt: result.attempt_epoch,
                checkpoint: result.sequence,
                criteria: result.verified_criteria,
                outcome,
            },
            value,
            replaces: None,
        })
    }

    /// The exact send grant is held under the owner's epoch, membership and
    /// catalog fences. ObserveActivity, where required, is checked on this
    /// same immutable grant revision. No network request is made under it.
    pub(super) fn authorized<T>(
        &self,
        slot: Slot,
        effect: impl FnOnce(Policy) -> Result<T, HostError>,
    ) -> Result<T, HostError> {
        if !self.active() || !slot.valid() {
            return Err(HostError::Revoked);
        }
        crate::personal_uia_cycle::require_local_writer(self.target)?;
        let send = self.target.current_send_grant()?;
        if slot.work()
            && !send
                .capabilities
                .contains(&AssistantCapability::ObserveActivity)
        {
            return Err(HostError::Revoked);
        }
        self.target.with_current_recall_grant(&send, || {
            conversation::require_remembered(
                self.home,
                self.directory,
                &self.record.canonical_session,
            )?;
            let now = Timestamp::now();
            let policy = self.state.policy(slot, self.binding(Some(&send))?, now)?;
            self.require_policy_owner(policy.mode == Mode::Automatic, policy.allow_model)?;
            // A device that lost its Owner tier must not keep a standing policy.
            // With at most 24 hours left it is within the limit for any device.
            if policy.expires_at.duration_since(now) > MAX_TTL && !self.owner_device()? {
                return Err(HostError::Revoked);
            }
            if self.snapshot.fields.owner().owns(slot.field) {
                return Err(HostError::Revoked);
            }
            effect(policy)
        })
    }

    pub(super) fn gate(
        snapshot: &Snapshot,
        event: Observation,
        base: &PersonalPersonaProjection,
        policy: Policy,
    ) -> Result<Verdict, HostError> {
        let slot = event.slot;
        if slot != policy.slot
            || !base.permits_learning(slot.field, policy.mode == Mode::Automatic)
            || slot.work() != matches!(event.evidence, Evidence::VerifiedWork { .. })
            || slot.work() && policy.mode == Mode::Automatic
            || snapshot.fields.owner().owns(slot.field)
        {
            return Err(HostError::Revoked);
        }
        let Some(value) = event.value else {
            return Ok(Verdict::Inconclusive);
        };
        if value.field() != slot.field {
            return Err(HostError::Revoked);
        }
        let existing = snapshot
            .fields
            .preferences()
            .iter()
            .find(|row| slot.matches(row));
        if event.replaces.is_some() && event.replaces != existing.map(|row| row.source) {
            return Err(HostError::Revoked);
        }
        if let Some(active) = existing {
            if active.value == value {
                return Ok(Verdict::Unchanged);
            }
            if active.explicit && event.replaces != Some(active.source) {
                return Err(HostError::Denied(
                    "Ein Widerspruch erfordert /correct-preference mit der aktuellen Quelle."
                        .into(),
                ));
            }
        }
        if slot.field == PreferenceField::SelfDescription
            && base.defines(PreferenceField::SelfDescription)
        {
            return Err(HostError::Denied(
                "Eine vorgegebene Selbstbeschreibung bleibt Eigentümertext.".into(),
            ));
        }
        // Do not generate a Persona revision for a reflection that would
        // leave all effective data unchanged. A scoped explicit assertion
        // can still intentionally override a broader, different default.
        let now = Timestamp::now();
        let projected = base
            .at(&snapshot.fields, slot.scope, now)
            .map_err(|_| HostError::Revoked)?;
        let same = match slot.field {
            PreferenceField::CommunicationStyle => {
                projected.fields().communication_style.as_deref() == Some(value.description())
            }
            PreferenceField::Interests => projected
                .fields()
                .interests
                .as_ref()
                .is_some_and(|values| values.iter().any(|text| text == value.description())),
            PreferenceField::WorkingStyle => {
                projected.fields().working_style.as_deref() == Some(value.description())
            }
            PreferenceField::SelfDescription => {
                projected.fields().self_description.as_deref() == Some(value.description())
            }
        };
        Ok(if same {
            Verdict::Unchanged
        } else {
            Verdict::Applied
        })
    }

    pub(super) fn observe(
        &self,
        input: Input<'_>,
        reject: bool,
        use_model: bool,
        confirm: Option<&str>,
        job: &mut Option<model::Pending>,
    ) -> Result<Value, HostError> {
        let slot = match &input {
            Input::Message { slot, .. } | Input::Work { slot, .. } => *slot,
        };
        self.authorized(slot, |policy| {
            let mut work_source = None;
            // The conversation and the message, only for a message.
            let mut taught = None;
            let event = match input {
                Input::Message { thread, source, value, replaces, .. } => {
                    taught = Some((thread, &source.user_message));
                    self.message(thread, source, policy, value, replaces)?
                }
                Input::Work { trigger, work, outcome, .. } => {
                    let trigger = WorkId::try_from_str(trigger).map_err(|_| HostError::NotFound)?;
                    let work = WorkId::try_from_str(work).map_err(|_| HostError::NotFound)?;
                    let event = self.work(slot, &trigger, &work, outcome)?;
                    work_source = Some((trigger, work, outcome));
                    event
                }
            };
            let now = Timestamp::now();
            let thread = taught.and_then(|(thread, _)| thread);
            if let Some(known) = preflight(self.directory, self.record, &self.state, (thread, event), policy, now)? {
                if known.verdict == Verdict::Reserved {
                    return model::recover(self, event, policy, &known);
                }
                return Ok(json!({
                    "state":"already_observed", "instance":self.record.instance.instance_id,
                    "persona_revision":self.snapshot.revision, "check":known,
                }));
            }
            let (base, config) = installed_persona_base(self.home, self.target, self.record)?;
            let base = base.governed_by(&self.snapshot.fields);
            let verdict = if reject { Verdict::Rejected } else { Self::gate(&self.snapshot, event, &base, policy)? };
            let route = if use_model {
                let route = processor(&config, self.directory, self.record)?;
                if !policy.allow_model || policy.processor != Some(ContentDigest::of(route.as_bytes()))
                    || verdict != Verdict::Applied
                {
                    return Err(HostError::Denied("Keine fällige, zugelassene Modellreflexion für dieses Feld.".into()));
                }
                Some(route)
            } else { None };
            let receipt = self.token(&("check", event, policy, verdict, &route))?;
            let auto = policy.mode == Mode::Automatic && !slot.work() && !reject;
            let apply = match confirm {
                Some(used) if used != receipt.to_string() => return Err(HostError::Revoked),
                Some(_) => true,
                None => auto,
            };
            let check = Check {
                id:event.id, witness:event.witness, slot, evidence:event.evidence, policy:policy.code,
                checked_at:now, before:self.snapshot.revision,
                after:self.snapshot.revision + u64::from(verdict == Verdict::Applied),
                verdict, receipt, reservation:None, processor:route.as_ref().map(|value| ContentDigest::of(value.as_bytes())),
                message: taught.map(|(_, message)| message.clone()),
            };
            let mut next = self.state.clone();
            if taught.is_some() {
                next.pending.retain(|row| row.teaches(self.directory, self.record));
            }
            let proposed = next.record(&self.snapshot, event, policy, check.clone(), false)?;
            validate_all(&base, &proposed, now)?;
            let previous = base.at(&self.snapshot.fields, slot.scope, now).map_err(|_| HostError::Revoked)?;
            let proposal = base.at(&proposed, slot.scope, now).map_err(|_| HostError::Revoked)?;
            let approved = if apply {
                if Timestamp::now() >= policy.expires_at { return Err(HostError::Revoked); }
                if let Some(route) = &route {
                    // A model reflection is a new job. Recording without a model is not.
                    self.catalog.require_new_work(self.record)?;
                    let pending = model::Pending::reserve(self, work_source.ok_or(HostError::Revoked)?, route.clone(), event, policy, check.clone())?;
                    *job = Some(pending);
                    self.snapshot.revision
                } else if let Some(source) = taught {
                    self.write_from(next, proposed, receipt, source)?.revision
                } else {
                    self.write(next, proposed, receipt)?.revision
                }
            } else { self.snapshot.revision };
            Ok(json!({
                "state": if !apply { "preview" } else if use_model { "reserved" } else { "recorded" },
                "instance":self.record.instance.instance_id, "subject":slot.field.subject(),
                "automatic":auto, "event":event, "verdict":verdict, "receipt":receipt,
                "previous":previous, "proposed":proposal, "persona_revision":approved,
                "processor_route":route, "model_input":use_model.then(|| model::payload(event)),
                "confirmation":(!apply).then_some(receipt),
                "recommendation":(verdict == Verdict::Inconclusive).then_some("review-baseline"),
            }))
        })
    }
}

/// Lessons have their own fixed texts and are never written by a model.
pub(super) const FIXED_TEXTS: &str = "lessons_learned";
const REFLECTED: &str = "Proposed by the daily look back. It is a guess of the model.";
const TAKEN_OVER: &str =
    "Taken over automatically from your own messages. It is a guess of the model.";

/// The preference that this field describes in free words.
pub(super) fn described_preference(field: &str) -> Option<PreferenceField> {
    match field {
        "personality_profile" => Some(PreferenceField::SelfDescription),
        "cooperation_preferences" => Some(PreferenceField::CommunicationStyle),
        _ => None,
    }
}

/// Whether the owner fixed the preference that this field describes.
fn fixed_by_owner(snapshot: &Snapshot, state: &State, field: &str) -> bool {
    described_preference(field).is_some_and(|preference| {
        state.pins.contains(&preference) || snapshot.fields.owner().owns(preference)
    })
}

/// The fields for which a device may propose a note now. The name of a field
/// that the owner defined is private, so it is offered only while the owner
/// keeps its automatic mode.
fn open_fields(
    base: &PersonalPersonaProjection,
    snapshot: &Snapshot,
    state: &State,
    (binding, now): (ContentDigest, Timestamp),
) -> Vec<(String, FieldSpec)> {
    if state.paused {
        return Vec::new();
    }
    let owned = state.owner_fields().iter().filter(|(field, spec)| {
        spec.update == ClaimUpdate::Review
            && spec.sensitivity != Sensitivity::Sensitive
            && base.permits_automatic_notes(spec.subject)
            && state.note_mode(field, binding, now).is_some()
    });
    BUILT_IN
        .into_iter()
        .filter(|(field, spec)| {
            *field != FIXED_TEXTS
                && spec.update == ClaimUpdate::Review
                && spec.sensitivity != Sensitivity::Sensitive
                && base.permits_notes(spec.subject)
                && !fixed_by_owner(snapshot, state, field)
        })
        .map(|(field, spec)| (field.to_owned(), spec))
        .chain(owned.map(|(field, spec)| (field.clone(), *spec)))
        .collect()
}

/// Always a guess with low confidence that waits for an Owner device. The
/// destination alone discloses nothing and is part of what the owner reviews.
fn reflected(
    (field, spec): (&str, FieldSpec),
    text: &str,
    sources: Vec<ClaimSource>,
    at: Timestamp,
) -> Claim {
    Claim {
        field: field.to_owned(),
        text: text.to_owned(),
        reason: REFLECTED.to_owned(),
        sources,
        assertion: Assertion::Guess,
        scope: PreferenceScope::Instance,
        project: None,
        confidence: Some(Confidence::Low),
        observed_at: at,
        valid_until: spec.latest_end(at),
        sensitivity: spec.sensitivity,
        destination: match spec.subject {
            ClaimSubject::Assistant => Destination::Model,
            ClaimSubject::User | ClaimSubject::Interaction => Destination::Owner,
        },
        state: ClaimState::Proposed,
    }
}

/// Why a proposed note is there or not. Only `proposed` waits for a review,
/// and only `accepted` took effect without one.
const PROPOSED: &str = "proposed";
const ACCEPTED: &str = "accepted";
const DUPLICATE: &str = "duplicate";
const NO_ROOM: &str = "no_room";
const FIELD_CLOSED: &str = "field_closed";
const UNSUPPORTED: &str = "unsupported";
const SCREENED: &str = "screened";

/// Why this note is not stored. A note that is already there is never changed,
/// so a repeated call stores nothing twice.
fn settled(
    state: &State,
    claim: &Claim,
    spec: &FieldSpec,
    now: Timestamp,
) -> Result<Option<&'static str>, HostError> {
    let id = claim.id().map_err(|_| HostError::Revoked)?;
    Ok(
        match state.claims().get(&id).filter(|known| !known.expired(now)) {
            Some(known) if known.state == ClaimState::Proposed => Some(PROPOSED),
            Some(_) => Some(DUPLICATE),
            None => match claim.admitted(spec) {
                Ok(()) => None,
                Err(ClaimRefusal::Terms) => Some(UNSUPPORTED),
                Err(ClaimRefusal::Text | ClaimRefusal::Screened) => Some(SCREENED),
            },
        },
    )
}

/// Add one proposal. The caller drops the state unless a note was added.
fn add_reflected(
    state: &mut State,
    claim: Claim,
    spec: &FieldSpec,
    now: Timestamp,
) -> Result<(&'static str, bool), HostError> {
    if let Some(outcome) = settled(state, &claim, spec, now)? {
        return Ok((outcome, false));
    }
    if state.put_claim(claim, now)? {
        Ok((PROPOSED, true))
    } else {
        Ok((NO_ROOM, false))
    }
}

/// Take one note over under the mode of its field. It stays a guess with low
/// confidence and says where it comes from. The mode decides who may read it.
fn add_automatic(
    state: &mut State,
    claim: Claim,
    spec: &FieldSpec,
    mode: NoteMode,
    now: Timestamp,
) -> Result<(&'static str, bool), HostError> {
    let claim = Claim {
        reason: TAKEN_OVER.to_owned(),
        state: ClaimState::Active,
        destination: mode.destination,
        sensitivity: mode.sensitivity,
        ..claim
    };
    if let Some(outcome) = settled(state, &claim, spec, now)? {
        return Ok((outcome, false));
    }
    if state.take_over(claim, now)? {
        Ok((ACCEPTED, true))
    } else {
        Ok((NO_ROOM, false))
    }
}

/// The mode under which evidence of this kind takes effect at once. A work
/// result never does.
fn taking_over(
    base: &PersonalPersonaProjection,
    state: &State,
    (field, spec): (&str, &FieldSpec),
    (messages, works): (usize, usize),
    (binding, now): (ContentDigest, Timestamp),
) -> Option<NoteMode> {
    if messages == 0
        || works > 0
        || field == FIXED_TEXTS
        || !base.permits_automatic_notes(spec.subject)
    {
        return None;
    }
    state.note_mode(field, binding, now)
}

/// Whether a note that no owner has reviewed cites a message that was excluded
/// later. A reviewed note stays, as learned values do.
pub(super) fn automatic_source_closed(
    instance: &File,
    state: &State,
    id: &ContentDigest,
    claim: &Claim,
) -> bool {
    state.is_automatic(id)
        && conversation::cited_messages(claim)
            .any(|message| conversation::kept_out_anywhere(instance, message))
}

impl Target {
    /// The note fields that a look back may offer to its model, each with its
    /// longest text. The caller holds the instance.
    pub(crate) fn reflection_fields(
        &self,
        home: &Path,
        directory: &File,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<(String, u16)>, HostError> {
        let (snapshot, state) = store::load_learning(directory, record)?;
        let (base, _) = installed_persona_base(home, self, record)?;
        let base = base.governed_by(&snapshot.fields);
        let modes = (note_mode_binding(record)?, Timestamp::now());
        Ok(open_fields(&base, &snapshot, &state, modes)
            .into_iter()
            .map(|(field, spec)| (field, spec.max_chars))
            .collect())
    }

    /// Propose one note of a look back with its verified sources, each message
    /// with its conversation. The answer is a fixed reason. `proposed` means
    /// that the note waits for review, `accepted` that the automatic mode of
    /// its field took it over.
    pub(crate) fn propose_reflected(
        &self,
        home: &Path,
        field: &str,
        text: &str,
        turns: &[(Option<AssistantThreadId>, ItemId, ContentDigest)],
        works: &[(WorkId, ContentDigest)],
        at: Timestamp,
    ) -> Result<&'static str, HostError> {
        self.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
            if !catalog.policy(record)?.settings.memory_capture {
                return Ok(FIELD_CLOSED);
            }
            let (snapshot, state) = store::load_learning(directory, record)?;
            // Only after the journal. An exclusion in between raises its
            // generation, so the commit below then fails.
            if !may_remember(directory, &record.canonical_session) || state.paused {
                return Ok(FIELD_CLOSED);
            }
            let teach = || {
                turns.iter().all(|(thread, message, _)| {
                    may_teach(directory, record, thread.as_ref(), message)
                })
            };
            if !teach() {
                return Ok(UNSUPPORTED);
            }
            let ctx = Context {
                home,
                target: self,
                directory,
                catalog,
                record,
                epoch,
                snapshot,
                state,
            };
            if !ctx.active() {
                return Err(HostError::Revoked);
            }
            crate::personal_uia_cycle::require_local_writer(self)?;
            let send = self.current_send_grant()?;
            let (base, _) = installed_persona_base(home, self, record)?;
            let base = base.governed_by(&ctx.snapshot.fields);
            let modes = (note_mode_binding(record)?, Timestamp::now());
            let Some((field, spec)) = open_fields(&base, &ctx.snapshot, &ctx.state, modes)
                .into_iter()
                .find(|(name, _)| *name == field)
            else {
                return Ok(FIELD_CLOSED);
            };
            let observed = works.is_empty()
                || send
                    .capabilities
                    .contains(&AssistantCapability::ObserveActivity);
            let supported = spec.subject == ClaimSubject::Assistant || !turns.is_empty();
            if !observed || !supported || turns.len() + works.len() > MAX_SOURCES {
                return Ok(UNSUPPORTED);
            }
            let sources = turns
                .iter()
                .map(|(_, message, witness)| ClaimSource::OwnerMessage {
                    message: message.clone(),
                    witness: *witness,
                })
                .chain(
                    works
                        .iter()
                        .map(|(work, receipt)| ClaimSource::VerifiedWork {
                            work: work.clone(),
                            receipt: *receipt,
                        }),
                )
                .collect();
            let claim = reflected((field.as_str(), spec), text, sources, at);
            let evidence = (turns.len(), works.len());
            let mode = taking_over(&base, &ctx.state, (field.as_str(), &spec), evidence, modes);
            // The mode must also last until the note is stored.
            let live = || teach() && mode.is_none_or(|mode| Timestamp::now() < mode.expires_at);
            self.with_current_recall_grant(&send, || {
                let receipt = claim.id().map_err(|_| HostError::Revoked)?;
                let mut next = ctx.state.clone();
                let now = Timestamp::now();
                let (outcome, added) = match mode {
                    Some(mode) => add_automatic(&mut next, claim, &spec, mode, now)?,
                    None => add_reflected(&mut next, claim, &spec, now)?,
                };
                if added {
                    // A message or its conversation may be excluded meanwhile.
                    ctx.write_guarded(next, ctx.snapshot.fields.clone(), receipt, &live)?;
                }
                Ok(outcome)
            })
        })
    }
}

/// A change to an instance-wide default may affect multiple purposes.
pub(in crate::personal_uia_persona) fn validate_all(
    base: &PersonalPersonaProjection,
    fields: &PersonalPersonaOverrides,
    now: Timestamp,
) -> Result<(), HostError> {
    use PreferenceScope::{Converse, Draft, Explain, ExploreIdea, Instance, Plan};
    for scope in [Instance, Converse, Draft, Explain, ExploreIdea, Plan] {
        base.at(fields, scope, now).map_err(|_| {
            HostError::Protocol("Effektive Persona ist für den ausgewählten Zweck ungültig.".into())
        })?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use harw_protocol::uia::{AssistantInstanceRef, CoordinatorRef};

    use super::super::super::store::tests::{fixture, private_fixture_dir};
    use super::*;
    use crate::{personal_uia_provision::open_private, personal_uia_threads::store_test_threads};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const STYLE: Slot = Slot {
        field: PreferenceField::CommunicationStyle,
        scope: PreferenceScope::Converse,
    };

    /// An observed message at one place of its conversation.
    fn observed(
        record: &PersonalUiaRecord,
        session: &SessionId,
        id: &str,
        sequence: u64,
    ) -> Result<Observation, HostError> {
        let message = message_event(record, session, &ItemId::from_str(id))?;
        Ok(Observation {
            id: message,
            witness: ContentDigest::of(id.as_bytes()),
            slot: STYLE,
            evidence: Evidence::OwnerMessage { sequence, message },
            value: Some(PreferenceValue::Concise),
            replaces: None,
        })
    }

    fn checked(event: Observation, id: &str, at: Timestamp) -> Check {
        Check {
            id: event.id,
            witness: event.witness,
            slot: event.slot,
            evidence: event.evidence,
            policy: ContentDigest::of(b"code"),
            checked_at: at,
            before: 0,
            after: 1,
            verdict: Verdict::Applied,
            receipt: ContentDigest::of(b"receipt"),
            processor: None,
            reservation: None,
            message: Some(ItemId::from_str(id)),
        }
    }

    fn policy(now: Timestamp) -> Result<Policy, Box<dyn std::error::Error>> {
        Ok(Policy {
            slot: STYLE,
            binding: ContentDigest::of(b"binding"),
            code: ContentDigest::of(b"code"),
            mode: Mode::Propose,
            expires_at: now.checked_add(SignedDuration::from_secs(3600))?,
            remaining: 5,
            interval_seconds: 60,
            allow_model: false,
            processor: None,
            remote: None,
        })
    }

    #[test]
    fn a_position_counts_only_within_its_own_conversation() -> TestResult {
        let folder = private_fixture_dir()?;
        let (record, dir) = (&fixture()?, &open_private(folder.path())?);
        let named = store_test_threads(dir, &record.instance, &[("one", false)])?;
        let one = &AssistantThreadId::parse(named[0].as_str())?;
        let main = &record.canonical_session;
        let other = &conversation::session_of(dir, record, Some(one))?;
        let now = Timestamp::now();
        let policy = policy(now)?;
        let past = now.checked_sub(SignedDuration::from_secs(600))?;
        let ask = |state: &State, thread, event| {
            preflight(dir, record, state, (thread, event), policy, now)
        };

        // The main conversation keeps its event IDs of before.
        let message = ItemId::from_str("message");
        let before = digest(&(
            "harw.personal-uia.preference-message/v1",
            &record.instance,
            main,
            &message,
        ))?;
        assert_eq!(message_event(record, main, &message)?, before);
        assert_ne!(message_event(record, other, &message)?, before);

        // A later message of the named conversation does not close the main one.
        let mut state = State::default();
        let far = observed(record, other, "far", 9)?;
        state.checks.push(checked(far, "far", past));
        let event = observed(record, main, "message", 3)?;
        assert!(matches!(
            state.preflight(event, policy, now),
            Err(HostError::Revoked)
        ));
        assert!(ask(&state, None, event)?.is_none());
        assert!(matches!(
            ask(&state, Some(one), observed(record, other, "message", 3)?),
            Err(HostError::Revoked)
        ));
        assert!(ask(&state, Some(one), far)?.is_some());

        // Nor the other way round, and within the main one nothing changed.
        let mut state = State::default();
        let first = observed(record, main, "first", 5)?;
        state.checks.push(checked(first, "first", past));
        assert!(matches!(ask(&state, None, event), Err(HostError::Revoked)));
        assert!(ask(&state, None, first)?.is_some());
        assert!(ask(&state, Some(one), observed(record, other, "first", 3)?)?.is_none());
        // A check that names no message belongs to the main conversation.
        state.checks[0].message = None;
        assert!(matches!(ask(&state, None, event), Err(HostError::Revoked)));

        // The interval still holds for all of them together.
        state.checks[0].checked_at = now;
        assert!(matches!(
            ask(&state, Some(one), observed(record, other, "message", 3)?),
            Err(HostError::Busy(_))
        ));
        Ok(())
    }

    #[test]
    fn a_waiting_message_blocks_only_its_own_conversation_and_only_while_it_may_teach() -> TestResult
    {
        let folder = private_fixture_dir()?;
        let (record, dir) = (&fixture()?, &open_private(folder.path())?);
        let named = store_test_threads(dir, &record.instance, &[("one", false)])?;
        let one = &AssistantThreadId::parse(named[0].as_str())?;
        let main = &record.canonical_session;
        let other = &conversation::session_of(dir, record, Some(one))?;
        let now = Timestamp::now();
        let policy = policy(now)?;
        let waiting = |thread: Option<&AssistantThreadId>, session| {
            Ok::<_, Box<dyn std::error::Error>>(ingest::Queued {
                event: observed(record, session, "waiting", 1)?,
                source: AssistantOwnerWorkReference {
                    version: AssistantOwnerWorkReference::VERSION,
                    instance: AssistantInstanceRef {
                        key: record.instance.clone(),
                        coordinator: CoordinatorRef {
                            epoch: NonZeroU64::MIN,
                            node: record.coordinator_node.clone(),
                            key_fingerprint: record.coordinator_key,
                        },
                    },
                    config_revision: record.config_revision,
                    client_request_id: ItemId::from_str("request"),
                    user_message: ItemId::from_str("waiting"),
                    assistant_message: ItemId::from_str("answer"),
                    text_digest: ContentDigest::of(b"text"),
                },
                policy: policy.code,
                revision: 0,
                sensitivity: Default::default(),
                valid_until: None,
                thread: thread.cloned(),
            })
        };
        let ask = |state: &State, thread, session| {
            let event = observed(record, session, "message", 3)?;
            preflight(dir, record, state, (thread, event), policy, now)
        };
        let exclude = |thread| {
            conversation::exclude_message(
                dir,
                &record.instance,
                thread,
                &ItemId::from_str("waiting"),
                &|| true,
            )
        };

        let row = waiting(None, main)?;
        // A row of the main conversation is stored as before.
        let stored = serde_json::to_value(&row)?;
        assert!(stored.get("thread").is_none());
        assert!(serde_json::from_value::<ingest::Queued>(stored)? == row);
        let mut state = State::default();
        state.pending.push(waiting(Some(one), other)?);
        assert!(ask(&state, None, main)?.is_none());
        assert!(matches!(
            ask(&state, Some(one), other),
            Err(HostError::Busy(_))
        ));
        exclude(Some(one))?;
        assert!(!state.pending[0].teaches(dir, record));
        assert!(ask(&state, Some(one), other)?.is_none());

        // The same message ID in the main conversation still waits.
        state.pending.push(row);
        assert!(state.pending[1].teaches(dir, record));
        assert!(matches!(ask(&state, None, main), Err(HostError::Busy(_))));
        exclude(None)?;
        assert!(ask(&state, None, main)?.is_none());
        Ok(())
    }

    fn spec(field: &str) -> Result<FieldSpec, Box<dyn std::error::Error>> {
        Ok(built_in(field).ok_or("unknown field")?)
    }

    fn message(id: &str) -> Result<ClaimSource, Box<dyn std::error::Error>> {
        Ok(ClaimSource::OwnerMessage {
            message: ItemId::try_from_str(id)?,
            witness: ContentDigest::of(id.as_bytes()),
        })
    }

    #[test]
    fn a_reflected_note_waits_as_a_guess_and_never_changes_a_known_one() -> TestResult {
        let now = Timestamp::now();
        let field = "current_focus";
        let spec = spec(field)?;
        let claim = |text: &str| -> Result<Claim, Box<dyn std::error::Error>> {
            Ok(reflected((field, spec), text, vec![message("one")?], now))
        };
        let mut state = State::default();
        let added = add_reflected(&mut state, claim("Plans a garden.")?, &spec, now)?;
        assert_eq!(added, (PROPOSED, true));
        let id = claim("Plans a garden.")?.id()?;
        let stored = &state.claims()[&id];
        assert!(stored.guess() && stored.state == ClaimState::Proposed);
        assert!(stored.destination == Destination::Owner && stored.valid_until.is_some());

        // The same proposal again, and then as an accepted note.
        let again = add_reflected(&mut state, claim("Plans a garden.")?, &spec, now)?;
        assert_eq!(again, (PROPOSED, false));
        state.accept_claim(id)?;
        let before = state.clone();
        let known = add_reflected(&mut state, claim("Plans a garden.")?, &spec, now)?;
        assert_eq!(known, (DUPLICATE, false));
        assert!(state == before);

        for text in ["Learns to sail.", "Paints the fence."] {
            assert!(add_reflected(&mut state, claim(text)?, &spec, now)?.1);
        }
        let full = add_reflected(&mut state, claim("Writes a book.")?, &spec, now)?;
        assert_eq!(full, (NO_ROOM, false));
        Ok(())
    }

    #[test]
    fn a_reflected_note_needs_evidence_that_its_field_accepts() -> TestResult {
        let now = Timestamp::now();
        let work = || ClaimSource::VerifiedWork {
            work: WorkId::new(),
            receipt: ContentDigest::of(b"receipt"),
        };
        for (field, accepted) in [("strengths", true), ("user_understanding", false)] {
            let spec = spec(field)?;
            let claim = reflected((field, spec), "Checks twice.", vec![work()], now);
            let (outcome, added) = add_reflected(&mut State::default(), claim, &spec, now)?;
            assert_eq!(added, accepted, "{field}");
            assert_eq!(outcome == UNSUPPORTED, !accepted, "{field}");
        }
        let spec = spec("strengths")?;
        let secret = "key = sk-abcdefghijklmnopqrstuvwxyz";
        let claim = reflected(("strengths", spec), secret, vec![work()], now);
        let screened = add_reflected(&mut State::default(), claim, &spec, now)?;
        assert_eq!(screened, (SCREENED, false));
        Ok(())
    }

    fn mode(now: Timestamp, remaining: u16) -> Result<NoteMode, Box<dyn std::error::Error>> {
        Ok(NoteMode {
            binding: ContentDigest::of(b"binding"),
            expires_at: now.checked_add(SignedDuration::from_secs(3600))?,
            remaining,
            destination: Destination::Owner,
            sensitivity: Sensitivity::Normal,
        })
    }

    /// The definition as it is under this learning rule of the owner.
    fn ruled(choice: &str) -> Result<PersonalPersonaProjection, Box<dyn std::error::Error>> {
        let base = PersonalPersonaProjection::compile_local(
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
        .ok_or("projection")?;
        let edits = serde_json::from_str::<PersonalPersonaOverrides>(&format!(
            r#"{{"learning_choice":{choice}}}"#
        ))?;
        Ok(base.governed_by(&edits))
    }

    const AUTOMATIC: &str = r#"{"mode":"allowlisted-automatic","automatic_fields":["interests"]}"#;

    #[test]
    fn a_mode_takes_a_note_over_as_an_attributed_guess_and_pays_for_it() -> TestResult {
        let now = Timestamp::now();
        let field = "current_focus";
        let spec = spec(field)?;
        let claim = |text: &str| -> Result<Claim, Box<dyn std::error::Error>> {
            Ok(reflected((field, spec), text, vec![message("one")?], now))
        };
        let mode = mode(now, 2)?;
        let mut state = State::default();
        // Without a stored mode nothing is taken over.
        assert!(matches!(
            add_automatic(
                &mut state.clone(),
                claim("Plans a garden.")?,
                &spec,
                mode,
                now
            ),
            Err(HostError::Revoked)
        ));
        state.set_note_mode(field, mode);
        let added = add_automatic(&mut state, claim("Plans a garden.")?, &spec, mode, now)?;
        assert_eq!(added, (ACCEPTED, true));
        let id = claim("Plans a garden.")?.id()?;
        let stored = &state.claims()[&id];
        assert!(stored.state == ClaimState::Active && stored.guess());
        assert!(stored.confidence == Some(Confidence::Low) && stored.reason == TAKEN_OVER);
        assert!(stored.destination == Destination::Owner);
        assert!(stored.sensitivity == Sensitivity::Normal);
        assert!(state.is_automatic(&id));
        let left = state.note_mode(field, mode.binding, now).ok_or("mode")?;
        assert_eq!(left.remaining, 1);

        // A known note is never changed and costs nothing.
        let before = state.clone();
        let known = add_automatic(&mut state, claim("Plans a garden.")?, &spec, mode, now)?;
        assert_eq!(known, (DUPLICATE, false));
        assert!(state == before);
        let mut waiting = State::default();
        waiting.set_note_mode(field, mode);
        assert!(add_reflected(&mut waiting, claim("Plans a garden.")?, &spec, now)?.1);
        let known = add_automatic(&mut waiting, claim("Plans a garden.")?, &spec, mode, now)?;
        assert_eq!(known, (PROPOSED, false));
        assert!(!waiting.is_automatic(&id));

        // The last unit is used up, then the mode is over.
        assert!(add_automatic(&mut state, claim("Learns to sail.")?, &spec, mode, now)?.1);
        assert!(state.note_mode(field, mode.binding, now).is_none());
        assert!(matches!(
            add_automatic(&mut state.clone(), claim("Paints.")?, &spec, mode, now),
            Err(HostError::Revoked)
        ));

        // A full field takes nothing over.
        assert!(add_reflected(&mut state, claim("Paints the fence.")?, &spec, now)?.1);
        state.set_note_mode(field, mode);
        let full = add_automatic(&mut state, claim("Writes a book.")?, &spec, mode, now)?;
        assert_eq!(full, (NO_ROOM, false));
        assert_eq!(
            state
                .note_mode(field, mode.binding, now)
                .map(|mode| mode.remaining),
            Some(2)
        );
        Ok(())
    }

    #[test]
    fn only_a_live_mode_and_own_messages_take_a_note_over() -> TestResult {
        let now = Timestamp::now();
        let field = "current_focus";
        let spec = &spec(field)?;
        let mode = mode(now, 2)?;
        let mut state = State::default();
        state.set_note_mode(field, mode);
        state.set_note_mode(FIXED_TEXTS, mode);
        let base = ruled(AUTOMATIC)?;
        let at = (mode.binding, now);
        assert!(taking_over(&base, &state, (field, spec), (1, 0), at) == Some(mode));
        for (evidence, at) in [
            ((0, 0), at),
            ((1, 1), at),
            ((0, 1), at),
            ((1, 0), (ContentDigest::of(b"other"), now)),
            ((1, 0), (mode.binding, mode.expires_at)),
        ] {
            assert!(taking_over(&base, &state, (field, spec), evidence, at).is_none());
        }
        assert!(taking_over(&base, &state, (FIXED_TEXTS, spec), (1, 0), at).is_none());
        for choice in [r#"{"mode":"proposals"}"#, r#"{"mode":"off"}"#] {
            let base = ruled(choice)?;
            assert!(taking_over(&base, &state, (field, spec), (1, 0), at).is_none());
        }
        state.set_note_mode(
            field,
            NoteMode {
                remaining: 0,
                ..mode
            },
        );
        assert!(taking_over(&base, &state, (field, spec), (1, 0), at).is_none());
        Ok(())
    }

    #[test]
    fn an_own_field_is_offered_only_with_its_automatic_mode() -> TestResult {
        let now = Timestamp::now();
        let mode = mode(now, 2)?;
        let at = (mode.binding, now);
        let snapshot = Snapshot::default();
        let mut state = State::default();
        let own = "own_travel";
        assert!(state.add_field(own, spec("shared_history")?)?);
        let base = ruled(AUTOMATIC)?;
        let offers = |base: &PersonalPersonaProjection, state: &State| {
            open_fields(base, &snapshot, state, at)
                .iter()
                .any(|(field, _)| field == own)
        };
        assert!(!offers(&base, &state));
        state.set_note_mode(own, mode);
        assert!(offers(&base, &state));
        assert!(!offers(&ruled(r#"{"mode":"proposals"}"#)?, &state));
        state.paused = true;
        assert!(!offers(&base, &state));
        Ok(())
    }

    #[test]
    fn a_message_that_is_excluded_later_closes_only_an_automatic_note() -> TestResult {
        let folder = private_fixture_dir()?;
        let (record, dir) = (&fixture()?, &open_private(folder.path())?);
        let now = Timestamp::now();
        let field = "current_focus";
        let spec = spec(field)?;
        let mode = mode(now, 2)?;
        let mut state = State::default();
        state.set_note_mode(field, mode);
        let claim = reflected((field, spec), "Plans a garden.", vec![message("one")?], now);
        let id = claim.id()?;
        assert!(add_automatic(&mut state, claim, &spec, mode, now)?.1);
        let closed = |state: &State| {
            state
                .claims()
                .get(&id)
                .is_some_and(|claim| automatic_source_closed(dir, state, &id, claim))
        };
        assert!(!closed(&state));
        conversation::exclude_message(
            dir,
            &record.instance,
            None,
            &ItemId::try_from_str("one")?,
            &|| true,
        )?;
        assert!(closed(&state));
        // After a review the note is the owner's decision.
        state.release_claim(id, Destination::Owner, Sensitivity::Normal)?;
        assert!(!closed(&state));
        Ok(())
    }

    #[test]
    fn a_pin_closes_the_field_that_describes_it() {
        let snapshot = Snapshot::default();
        let mut state = State::default();
        assert!(!fixed_by_owner(&snapshot, &state, "personality_profile"));
        state.pins.insert(PreferenceField::SelfDescription);
        assert!(fixed_by_owner(&snapshot, &state, "personality_profile"));
        assert!(!fixed_by_owner(
            &snapshot,
            &state,
            "cooperation_preferences"
        ));
        state.pins.insert(PreferenceField::CommunicationStyle);
        assert!(fixed_by_owner(&snapshot, &state, "cooperation_preferences"));
        assert!(!fixed_by_owner(&snapshot, &state, "current_focus"));
    }
}
