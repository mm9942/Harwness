//! Reconcile one owner-selected committed event. Generated text, peer reports,
//! uncommitted messages and private fact stores are never event sources.
//!
//! The daily look back can only propose a note here. The text is a guess of the
//! model, so an Owner device must accept it before it counts.

use harw_memory::facts::Sensitivity;
use harw_protocol::uia::{AssistantCapability, AssistantOwnerWorkReference};
use harw_runtime::personal_persona::{
    catalog::{BUILT_IN, ClaimSubject, ClaimUpdate, FieldSpec},
    claim::{
        Assertion, ClaimRefusal, ClaimSource, ClaimState, Confidence, Destination, MAX_SOURCES,
    },
};
use harw_session_host::{PersonalUiaReceiptRequest, read_persistent_uia_completed_receipt};
use harw_session_store::TranscriptStore;
use harw_types::WorkId;

use super::*;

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

/// The same message always has the same event ID.
pub(super) fn message_event(
    record: &PersonalUiaRecord,
    user_message: &ItemId,
) -> Result<ContentDigest, HostError> {
    digest(&(
        "harw.personal-uia.preference-message/v1",
        &record.instance,
        &record.canonical_session,
        user_message,
    ))
}

pub(super) enum Input<'a> {
    Message {
        slot: Slot,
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
    pub path: &'a Path,
    pub member: &'a harw_session_host::membership::VerifiedUserMembership,
    pub epoch: NonZeroU64,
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
        {
            return Err(HostError::Revoked);
        }
        let text = directive(policy, &key(value)?, replaces)?;
        if ContentDigest::of(text.as_bytes()) != source.text_digest {
            return Err(HostError::Denied(
                "Der Beleg gehört nicht zur exakten Präferenzanweisung.".into(),
            ));
        }
        let transcripts = TranscriptStore::new(&self.path.join("transcripts"));
        let receipt = read_persistent_uia_completed_receipt(
            self.catalog,
            self.record,
            &transcripts,
            self.member,
            PersonalUiaReceiptRequest {
                client_request_id: &source.client_request_id,
                user_message: &source.user_message,
                assistant_message: &source.assistant_message,
                text_digest: source.text_digest,
            },
        )?;
        let message = message_event(self.record, &source.user_message)?;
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
        source: &AssistantOwnerWorkReference,
        policy: Policy,
        value: PreferenceValue,
        replaces: Option<ContentDigest>,
    ) -> Result<Observation, HostError> {
        MessageSource {
            catalog: self.catalog,
            record: self.record,
            path: &self.target.instance_dir(),
            member: self.target.member(),
            epoch: self.epoch,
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
            let mut message = None;
            let event = match input {
                Input::Message { source, value, replaces, .. } => {
                    message = Some(source.user_message.clone());
                    self.message(source, policy, value, replaces)?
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
            if let Some(known) = self.state.preflight(event, policy, now)? {
                if known.verdict == Verdict::Reserved {
                    return model::recover(self, event, policy, known);
                }
                return Ok(json!({
                    "state":"already_observed", "instance":self.record.instance.instance_id,
                    "persona_revision":self.snapshot.revision, "check":known,
                }));
            }
            let (base, config) = installed_persona_base(self.home, self.target, self.record)?;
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
                message,
            };
            let mut next = self.state.clone();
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
const FIXED_TEXTS: &str = "lessons_learned";
const REFLECTED: &str = "Proposed by the daily look back. It is a guess of the model.";

/// Whether the owner fixed the preference that this field describes.
fn fixed_by_owner(snapshot: &Snapshot, state: &State, field: &str) -> bool {
    let preference = match field {
        "personality_profile" => PreferenceField::SelfDescription,
        "cooperation_preferences" => PreferenceField::CommunicationStyle,
        _ => return false,
    };
    state.pins.contains(&preference) || snapshot.fields.owner().owns(preference)
}

/// The built-in fields for which a device may propose a note now.
fn open_fields(
    base: &PersonalPersonaProjection,
    snapshot: &Snapshot,
    state: &State,
) -> Vec<(&'static str, FieldSpec)> {
    if state.paused {
        return Vec::new();
    }
    BUILT_IN
        .into_iter()
        .filter(|(field, spec)| {
            *field != FIXED_TEXTS
                && spec.update == ClaimUpdate::Review
                && spec.sensitivity != Sensitivity::Sensitive
                && base.permits_notes(spec.subject)
                && !fixed_by_owner(snapshot, state, field)
        })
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

/// Why a proposed note is there or not. Only `proposed` waits for a review.
const PROPOSED: &str = "proposed";
const DUPLICATE: &str = "duplicate";
const NO_ROOM: &str = "no_room";
const FIELD_CLOSED: &str = "field_closed";
const UNSUPPORTED: &str = "unsupported";
const SCREENED: &str = "screened";

/// Add one proposal. A note that is already there is never changed, so a
/// repeated call stores nothing twice. The caller drops the state unless a
/// note was added.
fn add_reflected(
    state: &mut State,
    claim: Claim,
    spec: &FieldSpec,
    now: Timestamp,
) -> Result<(&'static str, bool), HostError> {
    let id = claim.id().map_err(|_| HostError::Revoked)?;
    match state.claims().get(&id).filter(|known| !known.expired(now)) {
        Some(known) if known.state == ClaimState::Proposed => return Ok((PROPOSED, false)),
        Some(_) => return Ok((DUPLICATE, false)),
        None => {}
    }
    match claim.admitted(spec) {
        Ok(()) => {}
        Err(ClaimRefusal::Terms) => return Ok((UNSUPPORTED, false)),
        Err(ClaimRefusal::Text | ClaimRefusal::Screened) => return Ok((SCREENED, false)),
    }
    if state.put_claim(claim, now)? {
        Ok((PROPOSED, true))
    } else {
        Ok((NO_ROOM, false))
    }
}

impl Target {
    /// The note fields that a look back may offer to its model, each with its
    /// longest text. The caller holds the instance.
    pub(crate) fn reflection_fields(
        &self,
        home: &Path,
        directory: &File,
        record: &PersonalUiaRecord,
    ) -> Result<Vec<(&'static str, u16)>, HostError> {
        let (snapshot, state) = store::load_learning(directory, record)?;
        let (base, _) = installed_persona_base(home, self, record)?;
        Ok(open_fields(&base, &snapshot, &state)
            .into_iter()
            .map(|(field, spec)| (field, spec.max_chars))
            .collect())
    }

    /// Propose one note of a look back with its verified sources. The answer
    /// is a fixed reason, and `proposed` means that the note waits for review.
    pub(crate) fn propose_reflected(
        &self,
        home: &Path,
        field: &str,
        text: &str,
        turns: &[(ItemId, ContentDigest)],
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
            let Some((field, spec)) = open_fields(&base, &ctx.snapshot, &ctx.state)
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
                .map(|(message, witness)| ClaimSource::OwnerMessage {
                    message: message.clone(),
                    witness: *witness,
                })
                .chain(works.iter().map(|(work, receipt)| ClaimSource::VerifiedWork {
                    work: work.clone(),
                    receipt: *receipt,
                }))
                .collect();
            let claim = reflected((field, spec), text, sources, at);
            self.with_current_recall_grant(&send, || {
                let receipt = claim.id().map_err(|_| HostError::Revoked)?;
                let mut next = ctx.state.clone();
                let (outcome, added) = add_reflected(&mut next, claim, &spec, Timestamp::now())?;
                if added {
                    ctx.write(next, ctx.snapshot.fields.clone(), receipt)?;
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
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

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

    #[test]
    fn a_pin_closes_the_field_that_describes_it() {
        let snapshot = Snapshot::default();
        let mut state = State::default();
        assert!(!fixed_by_owner(&snapshot, &state, "personality_profile"));
        state.pins.insert(PreferenceField::SelfDescription);
        assert!(fixed_by_owner(&snapshot, &state, "personality_profile"));
        assert!(!fixed_by_owner(&snapshot, &state, "cooperation_preferences"));
        state.pins.insert(PreferenceField::CommunicationStyle);
        assert!(fixed_by_owner(&snapshot, &state, "cooperation_preferences"));
        assert!(!fixed_by_owner(&snapshot, &state, "current_focus"));
    }
}
