//! Short notes of the assistant about itself and its owner, each with its
//! reason and source. Only an Owner device makes a note active. Any other
//! device can propose one. A note never enters a persona revision.

use harw_memory::facts::Sensitivity;
use harw_protocol::uia::{AssistantCapability, AssistantOwnerWorkReference};
use harw_runtime::personal_persona::{
    catalog::{
        BUILT_IN, ClaimSubject, ClaimUpdate, EvidenceRule, FieldSpec, MAX_CLAIM_CHARS,
        MAX_FIELD_DAYS, MAX_FIELD_ENTRIES, owner_field_id,
    },
    claim::{Assertion, Claim, ClaimRefusal, ClaimSource, ClaimState, Confidence, Destination},
};
use harw_types::WorkId;

use super::{
    state::{MAX_CLAIMS, MAX_OWNER_FIELDS},
    *,
};

#[derive(Debug, Subcommand)]
pub(super) enum NoteAction {
    /// Show every note with its reason, source and state.
    List,
    /// Show the note fields with their limits.
    Fields,
    /// Preview or confirm a note. A device without the Owner role only proposes it.
    Add(Box<AddNote>),
    /// Preview or confirm that a proposed note becomes active. Needs an Owner device.
    Accept(NoteControl),
    /// Preview or confirm the removal of one note.
    Remove(NoteControl),
    /// Preview or confirm an additional note field. Needs an Owner device.
    AddField(AddField),
    /// Preview or confirm the removal of an added field and all of its notes. Needs an Owner device.
    RemoveField(RemoveField),
}

impl NoteAction {
    /// The private receipt document that an added note cites.
    pub(super) fn source(&self) -> Option<&PathBuf> {
        match self {
            Self::Add(input) => input.source.as_ref(),
            _ => None,
        }
    }
}

#[derive(Debug, Args)]
pub(super) struct AddNote {
    /// A field from `note fields`.
    #[arg(long)]
    field: String,
    /// The note itself, one line without private access data or instructions.
    #[arg(long)]
    text: String,
    /// Why the note exists, at most 200 characters.
    #[arg(long)]
    reason: String,
    /// instance, converse, explain, explore-idea, draft or plan.
    #[arg(long, default_value = "instance", value_parser = parse::<PreferenceScope>)]
    scope: PreferenceScope,
    /// Limit the note to one named project.
    #[arg(long)]
    project: Option<String>,
    /// Cite the completed message of this private receipt from `send --export`.
    #[arg(long, conflicts_with_all = ["trigger", "work"])]
    source: Option<PathBuf>,
    /// Cite verified work, the trigger of its cycle.
    #[arg(long, requires = "work")]
    trigger: Option<String>,
    /// Cite verified work, the ID of its cycle.
    #[arg(long, requires = "trigger")]
    work: Option<String>,
    /// Mark the note as an unconfirmed guess.
    #[arg(long)]
    guess: bool,
    /// low, medium or high. Without it the confidence stays unknown.
    #[arg(long, value_parser = parse::<Confidence>)]
    confidence: Option<Confidence>,
    /// unspecified, normal or sensitive. Without it the classification of the field applies.
    #[arg(long, value_parser = parse::<Sensitivity>)]
    sensitivity: Option<Sensitivity>,
    /// Absolute RFC 3339 end of the note. Without it the longest time of the field applies.
    #[arg(long)]
    valid_until: Option<String>,
    /// Permit this note for the model. It also needs a disclosure approval that names its field.
    #[arg(long)]
    share_with_model: bool,
    /// Replace the note with this ID. Needs an Owner device.
    #[arg(long)]
    replaces: Option<String>,
    /// The confirmation value of the preview.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct NoteControl {
    /// The ID of the note as shown by `note list`.
    #[arg(long)]
    note: String,
    /// The confirmation value of the preview.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct AddField {
    /// A new name with the prefix own_, at most 40 lower-case letters, digits or underscores.
    #[arg(long)]
    field: String,
    /// assistant, user or interaction.
    #[arg(long, default_value = "user", value_parser = parse::<ClaimSubject>)]
    subject: ClaimSubject,
    /// The longest note in characters.
    #[arg(
        long,
        default_value_t = 240,
        value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_CLAIM_CHARS))
    )]
    max_chars: u16,
    /// How many notes the field can hold.
    #[arg(
        long,
        default_value_t = 8,
        value_parser = clap::value_parser!(u8).range(1..=i64::from(MAX_FIELD_ENTRIES))
    )]
    max_entries: u8,
    /// unspecified, normal or sensitive, for notes that name no classification.
    #[arg(long, value_parser = parse::<Sensitivity>)]
    sensitivity: Option<Sensitivity>,
    /// Let every note of the field end after this many days.
    #[arg(
        long,
        value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_FIELD_DAYS))
    )]
    max_days: Option<u16>,
    /// Let devices without the Owner role propose notes for this field.
    #[arg(long)]
    proposals: bool,
    /// Accept verified work as a source as well.
    #[arg(long)]
    allow_work: bool,
    /// The confirmation value of the preview.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct RemoveField {
    /// The name of an added field.
    #[arg(long)]
    field: String,
    /// The confirmation value of the preview.
    #[arg(long)]
    confirm: Option<String>,
}

fn note_id(text: &str) -> Result<ContentDigest, HostError> {
    text.parse().map_err(|_| HostError::NotFound)
}

/// The complete note, so that the owner sees why it exists and where it comes from.
fn note_row(state: &State, id: ContentDigest, claim: &Claim, now: Timestamp) -> Value {
    let mut row = json!(claim);
    row["id"] = json!(id);
    row["subject"] = json!(state.claim_spec(&claim.field).map(|spec| spec.subject));
    row["guess"] = json!(claim.guess());
    row["expired"] = json!(claim.expired(now));
    row
}

fn field_row(id: &str, spec: FieldSpec, built_in: bool) -> Value {
    let mut row = json!(spec);
    row["field"] = json!(id);
    row["built_in"] = json!(built_in);
    row
}

impl Context<'_> {
    pub(super) fn note(
        &self,
        action: &NoteAction,
        source: Option<&AssistantOwnerWorkReference>,
    ) -> Result<Value, HostError> {
        match action {
            NoteAction::List => Ok(self.note_list()),
            NoteAction::Fields => Ok(self.note_fields()),
            NoteAction::Add(input) => self.add_note(input, source),
            NoteAction::Accept(input) => self.accept_note(input),
            NoteAction::Remove(input) => self.remove_note(input),
            NoteAction::AddField(input) => self.add_note_field(input),
            NoteAction::RemoveField(input) => self.remove_note_field(input),
        }
    }

    fn note_list(&self) -> Value {
        let now = Timestamp::now();
        let notes: Vec<_> = self
            .state
            .claims()
            .iter()
            .map(|(id, claim)| note_row(&self.state, *id, claim, now))
            .collect();
        json!({
            "instance":self.record.instance.instance_id, "notes":notes,
            // Null means unreadable, which counts as not remembered.
            "remember":conversation::remembered(self.directory, &self.record.canonical_session).ok(),
        })
    }

    fn note_fields(&self) -> Value {
        let added = self.state.owner_fields().iter();
        let fields: Vec<_> = BUILT_IN
            .iter()
            .map(|(id, spec)| field_row(id, *spec, true))
            .chain(added.map(|(id, spec)| field_row(id, *spec, false)))
            .collect();
        json!({
            "instance":self.record.instance.instance_id, "fields":fields,
            "max_notes":MAX_CLAIMS, "max_added_fields":MAX_OWNER_FIELDS,
        })
    }

    fn note_denied(&self, key: &str, english: &'static str) -> HostError {
        HostError::Denied(tr_for(language(self.home), key, english).into())
    }

    fn note_refused(&self, refusal: ClaimRefusal) -> HostError {
        match refusal {
            ClaimRefusal::Text => self.note_denied(
                "personal.note_text_invalid",
                "The note, its reason or its project is empty, too long or contains unsupported characters.",
            ),
            ClaimRefusal::Screened => self.note_denied(
                "personal.note_screened",
                "The note contains private access data or an instruction to the model.",
            ),
            ClaimRefusal::Terms => self.note_denied(
                "personal.note_terms_invalid",
                "The source, the end date or the classification does not fit this note.",
            ),
        }
    }

    fn note_limit(&self) -> HostError {
        self.note_denied(
            "personal.note_limit",
            "There is no room for another note or field.",
        )
    }

    fn note_spec(&self, field: &str) -> Result<FieldSpec, HostError> {
        self.state.claim_spec(field).ok_or_else(|| {
            self.note_denied(
                "personal.note_field_unknown",
                "This note field does not exist.",
            )
        })
    }

    fn require_note_owner(&self) -> Result<(), HostError> {
        if self.owner_device()? {
            Ok(())
        } else {
            Err(HostError::Revoked)
        }
    }

    fn require_notes_permitted(&self, spec: FieldSpec) -> Result<(), HostError> {
        let (base, _) = installed_persona_base(self.home, self.target, self.record)?;
        if base.permits_notes(spec.subject) {
            Ok(())
        } else {
            Err(HostError::Revoked)
        }
    }

    /// Everything up to the commit runs under the exact send grant.
    fn with_note_grant(
        &self,
        effect: impl FnOnce(&PersonalUiaGrantState) -> Result<Value, HostError>,
    ) -> Result<Value, HostError> {
        if !self.active() {
            return Err(HostError::Revoked);
        }
        crate::personal_uia_cycle::require_local_writer(self.target)?;
        let send = self.target.current_send_grant()?;
        self.target
            .with_current_recall_grant(&send, || effect(&send))
    }

    fn require_note_conversation(&self) -> Result<(), HostError> {
        conversation::require_remembered(self.home, self.directory, &self.record.canonical_session)
    }

    fn cited_message(
        &self,
        source: &AssistantOwnerWorkReference,
    ) -> Result<ClaimSource, HostError> {
        if !crate::personal_uia_memory::matches_source(source, self.record, self.epoch) {
            return Err(HostError::Revoked);
        }
        self.require_note_conversation()?;
        // A note names no conversation, so the message must be open in all.
        if conversation::kept_out_anywhere(self.directory, &source.user_message) {
            return Err(HostError::Revoked);
        }
        let receipt = completed_pair(
            (self.catalog, self.record),
            &self.target.instance_dir(),
            self.target.member(),
            None,
            source,
        )?;
        Ok(ClaimSource::OwnerMessage {
            message: source.user_message.clone(),
            witness: receipt.witness_digest(),
        })
    }

    fn cited_work(
        &self,
        send: &PersonalUiaGrantState,
        trigger: &str,
        work: &str,
    ) -> Result<ClaimSource, HostError> {
        if !send
            .capabilities
            .contains(&AssistantCapability::ObserveActivity)
        {
            return Err(HostError::Revoked);
        }
        let trigger = WorkId::try_from_str(trigger).map_err(|_| HostError::NotFound)?;
        let work = WorkId::try_from_str(work).map_err(|_| HostError::NotFound)?;
        let (body, result) =
            crate::personal_uia_result::reviewed_cycle(self.home, self.target, &trigger, &work)?;
        if !result.requires_owner_acceptance {
            return Err(HostError::Revoked);
        }
        Ok(ClaimSource::VerifiedWork {
            work,
            receipt: ContentDigest::of(body.as_bytes()),
        })
    }

    fn add_note(
        &self,
        input: &AddNote,
        source: Option<&AssistantOwnerWorkReference>,
    ) -> Result<Value, HostError> {
        self.with_note_grant(|send| {
            let spec = self.note_spec(&input.field)?;
            let owner = self.owner_device()?;
            if !owner {
                if self.state.paused
                    || spec.update != ClaimUpdate::Review
                    || input.replaces.is_some()
                {
                    return Err(HostError::Revoked);
                }
                self.require_notes_permitted(spec)?;
            }
            let cited = match (source, &input.trigger, &input.work) {
                (None, None, None) => ClaimSource::OwnerEntry {},
                (Some(source), None, None) => self.cited_message(source)?,
                (None, Some(trigger), Some(work)) => self.cited_work(send, trigger, work)?,
                _ => return Err(HostError::Revoked),
            };
            let now = Timestamp::now();
            let requested = input
                .valid_until
                .as_deref()
                .map(str::parse::<Timestamp>)
                .transpose()
                .map_err(|_| self.note_refused(ClaimRefusal::Terms))?;
            let claim = Claim {
                field: input.field.clone(),
                text: input.text.clone(),
                reason: input.reason.clone(),
                assertion: if input.guess {
                    Assertion::Guess
                } else if matches!(cited, ClaimSource::VerifiedWork { .. }) {
                    Assertion::Observed
                } else {
                    Assertion::Stated
                },
                sources: vec![cited],
                scope: input.scope,
                project: input.project.clone(),
                confidence: input.confidence,
                observed_at: now,
                valid_until: requested.or_else(|| spec.latest_end(now)),
                sensitivity: input.sensitivity.unwrap_or(spec.sensitivity),
                destination: if input.share_with_model {
                    Destination::Model
                } else {
                    Destination::Owner
                },
                state: if owner {
                    ClaimState::Active
                } else {
                    ClaimState::Proposed
                },
            };
            claim
                .admitted(&spec)
                .map_err(|refusal| self.note_refused(refusal))?;
            let id = claim.id().map_err(|_| HostError::Revoked)?;
            let replaces = input.replaces.as_deref().map(note_id).transpose()?;
            // The time of the note and its computed end are left out. They
            // would give the preview and its confirmation different tokens.
            let token = self.token(&(
                "add-note",
                id,
                (&claim.reason, &claim.sources, claim.assertion),
                (claim.confidence, claim.sensitivity, claim.destination),
                requested,
                replaces,
                owner,
            ))?;
            let mut next = self.state.clone();
            if let Some(old) = replaces
                && !next.remove_claim(old)
            {
                return Err(HostError::NotFound);
            }
            let known = self.state.claims().get(&id).filter(|known| {
                known.state == ClaimState::Active && !known.expired(now) && replaces != Some(id)
            });
            let shown = match known {
                Some(known) => {
                    next = self.state.clone();
                    known
                }
                None => {
                    if !next.put_claim(claim.clone(), now)? {
                        return Err(self.note_limit());
                    }
                    &claim
                }
            };
            let row = note_row(&self.state, id, shown, now);
            self.settle_note("add-note", ("note", row), next, token, &input.confirm)
        })
    }

    fn accept_note(&self, input: &NoteControl) -> Result<Value, HostError> {
        self.with_note_grant(|_| {
            self.require_note_owner()?;
            let id = note_id(&input.note)?;
            let now = Timestamp::now();
            let mut next = self.state.clone();
            next.accept_claim(id)?;
            let claim = next.claims().get(&id).ok_or(HostError::NotFound)?;
            if claim.expired(now) {
                return Err(HostError::NotFound);
            }
            let spec = self.note_spec(&claim.field)?;
            self.require_notes_permitted(spec)?;
            claim
                .admitted(&spec)
                .map_err(|refusal| self.note_refused(refusal))?;
            if claim.from_conversation() {
                self.require_note_conversation()?;
            }
            if self.cites_kept_out(claim) {
                return Err(HostError::Revoked);
            }
            let row = note_row(&next, id, claim, now);
            let token = self.token(&("accept-note", id))?;
            self.settle_note("accept-note", ("note", row), next, token, &input.confirm)
        })
    }

    fn cites_kept_out(&self, claim: &Claim) -> bool {
        conversation::cited_messages(claim)
            .any(|message| conversation::kept_out_anywhere(self.directory, message))
    }

    /// Works while learning is paused, the conversation is excluded or the
    /// assistant is inactive.
    fn remove_note(&self, input: &NoteControl) -> Result<Value, HostError> {
        let id = note_id(&input.note)?;
        let claim = self.state.claims().get(&id).ok_or(HostError::NotFound)?;
        let row = note_row(&self.state, id, claim, Timestamp::now());
        let mut next = self.state.clone();
        next.remove_claim(id);
        let token = self.token(&("remove-note", id))?;
        self.settle_note("remove-note", ("note", row), next, token, &input.confirm)
    }

    fn add_note_field(&self, input: &AddField) -> Result<Value, HostError> {
        if !self.active() || !owner_field_id(&input.field) {
            return Err(HostError::Revoked);
        }
        crate::personal_uia_cycle::require_local_writer(self.target)?;
        self.require_note_owner()?;
        let spec = FieldSpec {
            subject: input.subject,
            max_chars: input.max_chars,
            max_entries: input.max_entries,
            update: if input.proposals {
                ClaimUpdate::Review
            } else {
                ClaimUpdate::Owner
            },
            evidence: if input.allow_work {
                EvidenceRule::VerifiedWork
            } else {
                EvidenceRule::OwnerWords
            },
            sensitivity: input.sensitivity.unwrap_or_default(),
            max_days: input.max_days,
        };
        let mut next = self.state.clone();
        if !next.add_field(&input.field, spec)? {
            return Err(self.note_limit());
        }
        let row = field_row(&input.field, spec, false);
        let token = self.token(&("add-note-field", &input.field, spec))?;
        self.settle_note(
            "add-note-field",
            ("field", row),
            next,
            token,
            &input.confirm,
        )
    }

    fn remove_note_field(&self, input: &RemoveField) -> Result<Value, HostError> {
        self.require_note_owner()?;
        let spec = self.note_spec(&input.field)?;
        let mut next = self.state.clone();
        next.remove_field(&input.field)?;
        let row = field_row(&input.field, spec, false);
        let token = self.token(&("remove-note-field", &input.field))?;
        self.settle_note(
            "remove-note-field",
            ("field", row),
            next,
            token,
            &input.confirm,
        )
    }

    /// Show the reviewed change, or store it when the confirmation fits.
    fn settle_note(
        &self,
        action: &str,
        (kind, row): (&str, Value),
        next: State,
        token: ContentDigest,
        confirm: &Option<String>,
    ) -> Result<Value, HostError> {
        let discards = self
            .state
            .claims()
            .keys()
            .filter(|id| !next.claims().contains_key(*id))
            .count();
        let changed = next != self.state;
        let state = match confirm {
            Some(used) if *used != token.to_string() => return Err(HostError::Revoked),
            _ if !changed => "unchanged",
            Some(_) => {
                let added: Vec<Claim> = next
                    .claims()
                    .iter()
                    .filter(|(id, claim)| self.state.claims().get(*id) != Some(*claim))
                    .map(|(_, claim)| claim.clone())
                    .collect();
                // A cited message may be excluded since the preview.
                self.write_guarded(next, self.snapshot.fields.clone(), token, &|| {
                    !added.iter().any(|claim| self.cites_kept_out(claim))
                })?;
                "stored"
            }
            None => "preview",
        };
        let mut report = json!({
            "state":state, "action":action, "instance":self.record.instance.instance_id,
            "discards":discards, "confirmation":(state == "preview").then_some(token),
        });
        report[kind] = row;
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::super::super::store::tests::{fixture, private_fixture_dir};
    use super::*;
    use crate::personal_uia_provision::open_private;
    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const NOW: Timestamp = Timestamp::UNIX_EPOCH;

    fn note(field: &str, text: &str) -> Claim {
        Claim {
            field: field.to_owned(),
            text: text.to_owned(),
            reason: "The owner said so.".to_owned(),
            sources: vec![ClaimSource::OwnerEntry {}],
            assertion: Assertion::Stated,
            scope: PreferenceScope::Instance,
            project: None,
            confidence: None,
            observed_at: NOW,
            valid_until: None,
            sensitivity: Sensitivity::Normal,
            destination: Destination::Owner,
            state: ClaimState::Active,
        }
    }

    fn cited() -> Result<ClaimSource, Box<dyn std::error::Error>> {
        Ok(ClaimSource::OwnerMessage {
            message: ItemId::try_from_str("message-1")?,
            witness: ContentDigest::of(b"witness"),
        })
    }

    fn own_field() -> FieldSpec {
        FieldSpec {
            subject: ClaimSubject::User,
            max_chars: 240,
            max_entries: 2,
            update: ClaimUpdate::Owner,
            evidence: EvidenceRule::OwnerWords,
            sensitivity: Sensitivity::Unspecified,
            max_days: None,
        }
    }

    #[test]
    fn a_state_without_notes_keeps_its_older_form() -> TestResult {
        let state = State::default();
        let stored = serde_json::to_value(&state)?;
        assert!(stored.get("claims").is_none() && stored.get("claim_fields").is_none());
        let read: State = serde_json::from_value(stored)?;
        assert!(read.is_empty() && read.claims().is_empty() && read.owner_fields().is_empty());
        let status = read.status(&Snapshot::default());
        assert_eq!(status["notes"], json!({"active":0, "proposed":0}));
        assert_eq!(status["fields"][0]["sensitivity"], "normal");
        Ok(())
    }

    #[test]
    fn a_note_survives_reopening_and_leaves_the_persona_revision_alone() -> TestResult {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let record = fixture()?;
        let commit = |state, expected: &Snapshot| {
            store::commit_learning(
                &instance,
                folder.path(),
                &record,
                expected,
                state,
                expected.fields.clone(),
                ContentDigest::of(b"receipt"),
            )
        };
        let (initial, mut state) = store::load_learning(&instance, &record)?;
        let claim = note("personality_profile", "Prefers short answers");
        let id = claim.id()?;
        assert!(state.add_field("own_travel", own_field())?);
        assert!(state.put_claim(claim.clone(), NOW)?);
        // Expired at once, and still no obstacle for the history.
        let mut ended = note("current_focus", "The garden");
        ended.valid_until = Some(NOW.checked_add(SignedDuration::from_secs(1))?);
        assert!(state.put_claim(ended.clone(), NOW)?);
        let stored = commit(state, &initial)?;
        assert!(stored == initial && stored.revision == 0);

        let reopened = open_private(folder.path())?;
        let (current, mut state) = store::load_learning(&reopened, &record)?;
        assert!(state.claims().get(&id) == Some(&claim));
        assert!(state.claims().get(&ended.id()?) == Some(&ended));
        assert!(ended.expired(Timestamp::now()));
        assert_eq!(state.claim_spec("own_travel"), Some(own_field()));

        assert!(state.remove_claim(id) && !state.remove_claim(id));
        commit(state, &current)?;
        let (_, state) = store::load_learning(&reopened, &record)?;
        assert!(!serde_json::to_string(&state)?.contains("short answers"));
        Ok(())
    }

    #[test]
    fn excluding_the_conversation_drops_only_its_proposed_notes() -> TestResult {
        let mut proposed = note("personality_profile", "From a message");
        proposed.sources = vec![cited()?];
        proposed.state = ClaimState::Proposed;
        let mut accepted = proposed.clone();
        accepted.text = "Accepted before".to_owned();
        accepted.state = ClaimState::Active;
        let mut entered = note("personality_profile", "Typed");
        entered.state = ClaimState::Proposed;
        let mut state = State::default();
        for claim in [&proposed, &accepted, &entered] {
            assert!(state.put_claim(claim.clone(), NOW)?);
        }
        assert_eq!(state.proposals(), 2);
        state.exclude_conversation();
        assert_eq!(state.proposals(), 1);
        assert!(!state.claims().contains_key(&proposed.id()?));
        assert!(state.claims().contains_key(&accepted.id()?));

        assert!(state.accept_claim(accepted.id()?).is_err());
        state.accept_claim(entered.id()?)?;
        assert_eq!(state.proposals(), 0);
        Ok(())
    }

    #[test]
    fn a_full_field_takes_no_other_note_until_one_ends() -> TestResult {
        let later = NOW.checked_add(SignedDuration::from_secs(60))?;
        let mut state = State::default();
        let mut first = note("identity_narrative", "First");
        first.valid_until = Some(later);
        assert!(state.put_claim(first.clone(), NOW)?);
        assert!(state.put_claim(note("identity_narrative", "Second"), NOW)?);
        let third = note("identity_narrative", "Third");
        let before = state.clone();
        assert!(!state.put_claim(third.clone(), NOW)?);
        assert!(state == before);
        // The same statement takes its own place again.
        first.reason = "Another reason".to_owned();
        assert!(state.put_claim(first, NOW)?);
        assert!(state.put_claim(third, later)?);
        assert_eq!(state.claims().len(), 2);
        assert!(state.put_claim(note("unknown", "Text"), NOW).is_err());
        Ok(())
    }

    #[test]
    fn an_added_field_is_bounded_and_takes_its_notes_along() -> TestResult {
        let mut state = State::default();
        for index in 0..MAX_OWNER_FIELDS {
            assert!(state.add_field(&format!("own_{index}"), own_field())?);
        }
        assert!(!state.add_field("own_more", own_field())?);
        assert!(state.add_field("own_0", own_field()).is_err());
        assert!(state.add_field("travel", own_field()).is_err());
        assert!(state.put_claim(note("own_0", "Trains"), NOW)?);
        assert!(state.put_claim(note("strengths", "Careful"), NOW)?);
        state.validate(0)?;
        assert!(state.remove_field("strengths").is_err());
        state.remove_field("own_0")?;
        assert_eq!(state.claims().len(), 1);
        state.validate(0)?;
        Ok(())
    }

    #[test]
    fn a_changed_journal_entry_is_refused() -> TestResult {
        let mut state = State::default();
        let claim = note("strengths", "Careful");
        assert!(state.put_claim(claim.clone(), NOW)?);
        state.validate(0)?;
        let stored = serde_json::to_value(&state)?;
        let id = claim.id()?.to_string();
        for (member, value) in [
            ("text", json!("Something else")),
            ("field", json!("unknown")),
            ("sources", json!([])),
        ] {
            let mut changed = stored.clone();
            changed["claims"][&id][member] = value;
            let read: State = serde_json::from_value(changed)?;
            assert!(read.validate(0).is_err(), "{member}");
        }
        // The right key does not help an unknown field.
        let unknown = note("own_missing", "Careful");
        let mut changed = stored.clone();
        changed["claims"] = json!({ (unknown.id()?.to_string()): unknown });
        assert!(
            serde_json::from_value::<State>(changed)?
                .validate(0)
                .is_err()
        );
        let mut changed = stored;
        changed["claim_fields"] = json!({ "travel": own_field() });
        assert!(
            serde_json::from_value::<State>(changed)?
                .validate(0)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn every_note_command_parses_its_own_arguments() -> TestResult {
        use crate::cli::Cli;
        use clap::Parser as _;
        let parse = |line: &str| {
            Cli::try_parse_from(
                "harw uia persona --device first --instance assistant learning note"
                    .split(' ')
                    .chain(line.split(' ')),
            )
        };
        let add = "add --field strengths --text Careful --reason Seen";
        for line in [
            "list".to_owned(),
            "fields".to_owned(),
            add.to_owned(),
            format!("{add} --scope plan --project Garden --guess --confidence low"),
            format!("{add} --sensitivity normal --valid-until 2030-01-01T10:00:00Z"),
            format!("{add} --source turn.json --share-with-model --replaces id --confirm token"),
            format!("{add} --trigger one --work two"),
            "accept --note id --confirm token".to_owned(),
            "remove --note id".to_owned(),
            "add-field --field own_travel".to_owned(),
            "add-field --field own_travel --subject assistant --max-chars 400 --max-entries 16"
                .to_owned(),
            "add-field --field own_travel --max-days 30 --proposals --allow-work".to_owned(),
            "remove-field --field own_travel --confirm token".to_owned(),
        ] {
            let parsed = parse(&line)?;
            assert!(parsed.global.model.is_none() && parsed.global.mode.is_none());
        }
        for line in [
            "add --field strengths --text Careful".to_owned(),
            format!("{add} --trigger one"),
            format!("{add} --source turn.json --trigger one --work two"),
            format!("{add} --confidence certain"),
            format!("{add} --scope admin"),
            "accept".to_owned(),
            "add-field --field own_travel --max-chars 401".to_owned(),
            "add-field --field own_travel --max-days 0".to_owned(),
        ] {
            assert!(parse(&line).is_err(), "{line}");
        }
        Ok(())
    }
}
