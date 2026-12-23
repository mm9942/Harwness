//! Short notes of the assistant about itself and its owner, each with its
//! reason and source. Only an Owner device makes a note active, or an automatic
//! mode that it confirmed for one field. Any other device can propose one. A
//! note never enters a persona revision.

use harw_memory::facts::Sensitivity;
use harw_protocol::uia::{
    ASSISTANT_LEARNING_NOTE_MODE_DAYS, AssistantCapability, AssistantOwnerWorkReference,
};
use harw_runtime::personal_persona::{
    catalog::{
        BUILT_IN, ClaimSubject, ClaimUpdate, EvidenceRule, FieldSpec, MAX_CLAIM_CHARS,
        MAX_FIELD_DAYS, MAX_FIELD_ENTRIES, owner_field_id,
    },
    claim::{
        Assertion, Claim, ClaimRefusal, ClaimSource, ClaimState, Confidence, Destination,
        ModelReach,
    },
};
use harw_types::WorkId;

use super::{
    state::{MAX_CLAIMS, MAX_OWNER_FIELDS, NoteMode, note_mode_binding},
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
    /// Preview or confirm that a proposed note becomes active, or who may read an active one. Needs an Owner device.
    Accept(AcceptNote),
    /// Preview or confirm the removal of one note.
    Remove(NoteControl),
    /// Preview or confirm that a field takes over later notes from your own messages without a review. Needs an Owner device.
    Automatic(AutomaticNotes),
    /// Preview or confirm that every later note of a field waits for you again. Needs an Owner device.
    Manual(ManualNotes),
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
pub(super) struct AcceptNote {
    /// The ID of the note as shown by `note list`.
    #[arg(long)]
    note: String,
    /// Permit this note for the model, or withdraw that with `=false`. It also needs a disclosure approval that names its field. Without it the stored value stays.
    #[arg(long, num_args = 0..=1, require_equals = true, default_missing_value = "true")]
    share_with_model: Option<bool>,
    /// unspecified, normal or sensitive. Without it the stored value stays. Only a normal note can reach the model.
    #[arg(long, value_parser = parse::<Sensitivity>)]
    sensitivity: Option<Sensitivity>,
    /// The confirmation value of the preview.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct AutomaticNotes {
    /// A field from `note fields`.
    #[arg(long)]
    field: String,
    /// How many notes the field may take over.
    #[arg(long, value_parser = clap::value_parser!(u16).range(1..=i64::from(MAX_BUDGET)))]
    budget: u16,
    /// After how many days the mode ends. It never outlasts the grant of this device.
    #[arg(
        long,
        value_parser = clap::value_parser!(u16)
            .range(1..=i64::from(ASSISTANT_LEARNING_NOTE_MODE_DAYS))
    )]
    days: u16,
    /// Permit these notes for the model. They also need a disclosure approval that names the field.
    #[arg(long)]
    share_with_model: bool,
    /// unspecified or normal. Without it the classification of the field applies.
    #[arg(long, value_parser = parse::<Sensitivity>)]
    sensitivity: Option<Sensitivity>,
    /// The confirmation value of the preview.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, Args)]
pub(super) struct ManualNotes {
    /// A field with an automatic mode.
    #[arg(long)]
    field: String,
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

/// Never a promise that the model reads the note.
fn reach_name(reach: ModelReach) -> &'static str {
    match reach {
        ModelReach::Owner => "owner_only",
        ModelReach::Unclassified => "unclassified",
        ModelReach::Project => "project",
        ModelReach::WhenDisclosed => "when_disclosed",
    }
}

/// Why a note field cannot get an automatic mode now.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Closed {
    NotSupported,
    OwnerSet,
    Pinned,
    Paused,
    NotPermitted,
}

impl Closed {
    /// Catalog key and English text. The reasons that a remote device can get
    /// as well share its wording.
    fn text(self) -> (&'static str, &'static str) {
        match self {
            Self::NotSupported => (
                "uia_learning_control.refused_unsupported",
                "The server does not support this change.",
            ),
            Self::OwnerSet => (
                "uia_learning_control.refused_owner",
                "The server refused this: you set this field yourself.",
            ),
            Self::Pinned => (
                "uia_learning_control.refused_pinned",
                "The server refused this: the field is pinned.",
            ),
            Self::Paused => (
                "uia_learning_control.refused_paused",
                "The server refused this: learning is paused.",
            ),
            Self::NotPermitted => (
                "personal.note_mode_not_permitted",
                "The learning rule of this assistant does not allow automatic notes for this field. Choose the automatic learning mode first.",
            ),
        }
    }
}

/// The one check for both ways to give a field an automatic mode. `base` is
/// the definition under the learning rule of the owner.
pub(super) fn automatic_note_field(
    base: &PersonalPersonaProjection,
    snapshot: &Snapshot,
    state: &State,
    field: &str,
    spec: &FieldSpec,
) -> Result<(), Closed> {
    if field == event::FIXED_TEXTS
        || spec.update != ClaimUpdate::Review
        || spec.sensitivity == Sensitivity::Sensitive
    {
        return Err(Closed::NotSupported);
    }
    if let Some(preference) = event::described_preference(field) {
        if snapshot.fields.owner().owns(preference) {
            return Err(Closed::OwnerSet);
        }
        if state.pins.contains(&preference) {
            return Err(Closed::Pinned);
        }
    }
    if state.paused {
        return Err(Closed::Paused);
    }
    if !base.permits_automatic_notes(spec.subject) {
        return Err(Closed::NotPermitted);
    }
    Ok(())
}

impl Context<'_> {
    pub(super) fn note(
        &self,
        action: &NoteAction,
        source: Option<&AssistantOwnerWorkReference>,
    ) -> Result<Value, HostError> {
        match action {
            NoteAction::List => Ok(self.note_list()),
            NoteAction::Fields => self.note_fields(),
            NoteAction::Add(input) => self.add_note(input, source),
            NoteAction::Accept(input) => self.accept_note(input),
            NoteAction::Remove(input) => self.remove_note(input),
            NoteAction::Automatic(input) => self.automatic_notes(input),
            NoteAction::Manual(input) => self.manual_notes(input),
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

    fn note_fields(&self) -> Result<Value, HostError> {
        let binding = note_mode_binding(self.record)?;
        let now = Timestamp::now();
        let row = |id: &str, spec: FieldSpec, built_in: bool| {
            let mut row = field_row(id, spec, built_in);
            // Null means that each note waits for the owner.
            row["automatic"] = json!(self.state.note_mode(id, binding, now));
            row
        };
        let added = self.state.owner_fields().iter();
        let fields: Vec<_> = BUILT_IN
            .iter()
            .map(|(id, spec)| row(id, *spec, true))
            .chain(added.map(|(id, spec)| row(id, *spec, false)))
            .collect();
        Ok(json!({
            "instance":self.record.instance.instance_id, "fields":fields,
            "max_notes":MAX_CLAIMS, "max_added_fields":MAX_OWNER_FIELDS,
            // Active notes that you have never reviewed.
            "automatic_notes":self.state.automatic_notes(),
        }))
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

    /// The definition under the learning rule that the owner chose.
    fn governed_base(&self) -> Result<PersonalPersonaProjection, HostError> {
        let (base, _) = installed_persona_base(self.home, self.target, self.record)?;
        Ok(base.governed_by(&self.snapshot.fields))
    }

    fn require_notes_permitted(&self, spec: FieldSpec) -> Result<(), HostError> {
        if self.governed_base()?.permits_notes(spec.subject) {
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
            // An automatic note is not yet the owner's own one.
            let known = self.state.claims().get(&id).filter(|known| {
                known.state == ClaimState::Active
                    && !known.expired(now)
                    && !self.state.is_automatic(&id)
                    && replaces != Some(id)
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

    /// Without an option the stored release stays. On an active note this only
    /// changes who may read it.
    fn accept_note(&self, input: &AcceptNote) -> Result<Value, HostError> {
        self.with_note_grant(|_| {
            self.require_note_owner()?;
            let id = note_id(&input.note)?;
            let now = Timestamp::now();
            let mut next = self.state.clone();
            let stored = next.claims().get(&id).ok_or(HostError::NotFound)?;
            let destination = match input.share_with_model {
                None => stored.destination,
                Some(true) => Destination::Model,
                Some(false) => Destination::Owner,
            };
            let sensitivity = input.sensitivity.unwrap_or(stored.sensitivity);
            next.release_claim(id, destination, sensitivity)?;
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
            let reach = reach_name(claim.model_reach());
            let token = self.token(&("accept-note", id, destination, sensitivity))?;
            let mut report =
                self.settle_note("accept-note", ("note", row), next, token, &input.confirm)?;
            report["model_reach"] = json!(reach);
            Ok(report)
        })
    }

    /// The mode covers only later notes of the look back that rest on messages
    /// of the owner. It never changes a pinned or owner-written entry.
    fn automatic_notes(&self, input: &AutomaticNotes) -> Result<Value, HostError> {
        self.with_note_grant(|send| {
            self.require_note_owner()?;
            let spec = self.note_spec(&input.field)?;
            let base = self.governed_base()?;
            automatic_note_field(&base, &self.snapshot, &self.state, &input.field, &spec).map_err(
                |closed| {
                    let (key, english) = closed.text();
                    self.note_denied(key, english)
                },
            )?;
            let sensitivity = input.sensitivity.unwrap_or(spec.sensitivity);
            if sensitivity == Sensitivity::Sensitive {
                return Err(self.note_refused(ClaimRefusal::Terms));
            }
            let end = Timestamp::now()
                .checked_add(SignedDuration::from_hours(24 * i64::from(input.days)))
                .map_err(|_| self.note_refused(ClaimRefusal::Terms))?;
            let mode = NoteMode {
                binding: note_mode_binding(self.record)?,
                expires_at: end.min(send.expires_at),
                remaining: input.budget,
                destination: if input.share_with_model {
                    Destination::Model
                } else {
                    Destination::Owner
                },
                sensitivity,
            };
            // The computed end is left out. It would give the preview and its
            // confirmation different tokens.
            let token = self.token(&(
                "automatic-notes",
                &input.field,
                (input.budget, input.days),
                (mode.destination, sensitivity),
            ))?;
            let mut next = self.state.clone();
            next.set_note_mode(&input.field, mode);
            let mut row = field_row(&input.field, spec, self.built_in_field(&input.field));
            row["automatic"] = json!(mode);
            self.settle_note(
                "automatic-notes",
                ("field", row),
                next,
                token,
                &input.confirm,
            )
        })
    }

    /// Works while learning is paused or the assistant is inactive. The notes
    /// that were taken over stay.
    fn manual_notes(&self, input: &ManualNotes) -> Result<Value, HostError> {
        self.require_note_owner()?;
        let spec = self.note_spec(&input.field)?;
        let mut next = self.state.clone();
        next.end_note_mode(&input.field);
        let mut row = field_row(&input.field, spec, self.built_in_field(&input.field));
        row["automatic"] = Value::Null;
        let token = self.token(&("manual-notes", &input.field))?;
        self.settle_note("manual-notes", ("field", row), next, token, &input.confirm)
    }

    fn built_in_field(&self, field: &str) -> bool {
        !self.state.owner_fields().contains_key(field)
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
        for member in ["claims", "claim_fields", "note_modes", "automatic_notes"] {
            assert!(stored.get(member).is_none(), "{member}");
        }
        let read: State = serde_json::from_value(stored.clone())?;
        assert_eq!(serde_json::to_value(&read)?, stored);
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

    fn mode(remaining: u16) -> Result<NoteMode, Box<dyn std::error::Error>> {
        Ok(NoteMode {
            binding: ContentDigest::of(b"binding"),
            expires_at: NOW.checked_add(SignedDuration::from_secs(3600))?,
            remaining,
            destination: Destination::Owner,
            sensitivity: Sensitivity::Normal,
        })
    }

    #[test]
    fn excluding_the_conversation_drops_automatic_notes_and_keeps_reviewed_ones() -> TestResult {
        let mut state = State::default();
        state.set_note_mode("shared_history", mode(3)?);
        let mut ids = Vec::new();
        for text in ["First", "Second"] {
            let mut claim = note("shared_history", text);
            claim.sources = vec![cited()?];
            ids.push(claim.id()?);
            assert!(state.take_over(claim, NOW)?);
        }
        state.validate(0)?;
        // Changing its release is a review.
        state.release_claim(ids[1], Destination::Model, Sensitivity::Normal)?;
        assert!(state.is_automatic(&ids[0]) && !state.is_automatic(&ids[1]));
        assert!(state.claims()[&ids[1]].destination == Destination::Model);
        state.exclude_conversation();
        assert!(!state.claims().contains_key(&ids[0]));
        assert!(state.claims().contains_key(&ids[1]));
        assert!(state.automatic_notes().is_empty());
        state.validate(0)?;
        Ok(())
    }

    #[test]
    fn a_mark_and_a_mode_never_outlive_their_note_and_field() -> TestResult {
        let later = NOW.checked_add(SignedDuration::from_secs(60))?;
        let mut state = State::default();
        assert!(state.add_field("own_travel", own_field())?);
        state.set_note_mode("own_travel", mode(4)?);
        let mut ended = note("own_travel", "Trains");
        ended.valid_until = Some(later);
        assert!(state.take_over(ended, NOW)?);
        let removed = note("own_travel", "Boats");
        assert!(state.take_over(removed.clone(), NOW)?);
        assert_eq!(state.automatic_notes().len(), 2);
        assert!(state.remove_claim(removed.id()?));
        assert_eq!(state.automatic_notes().len(), 1);
        // An expired note takes its mark along, also when nothing is stored.
        let mut full = state.clone();
        for text in ["First", "Second"] {
            assert!(full.put_claim(note("own_travel", text), later)?);
        }
        assert!(!full.put_claim(note("own_travel", "Third"), later)?);
        assert!(full.automatic_notes().is_empty());
        full.validate(0)?;
        // The owner writes the same statement as an own one.
        let mut own = note("own_travel", "Trains");
        own.reason = "Typed".to_owned();
        assert!(state.put_claim(own, NOW)?);
        assert!(state.automatic_notes().is_empty());
        assert!(
            state
                .note_mode("own_travel", ContentDigest::of(b"binding"), NOW)
                .is_some()
        );
        state.remove_field("own_travel")?;
        state.validate(0)?;
        assert!(!state.end_note_mode("own_travel"));
        Ok(())
    }

    #[test]
    fn a_foreign_mark_or_mode_makes_the_journal_invalid() -> TestResult {
        let mut state = State::default();
        let mut waiting = note("shared_history", "Waits");
        waiting.state = ClaimState::Proposed;
        assert!(state.put_claim(waiting.clone(), NOW)?);
        state.set_note_mode("shared_history", mode(MAX_BUDGET)?);
        state.validate(0)?;
        let stored = serde_json::to_value(&state)?;
        let mut unknown = stored.clone();
        unknown["automatic_notes"] = json!([ContentDigest::of(b"missing")]);
        let mut proposed = stored.clone();
        proposed["automatic_notes"] = json!([waiting.id()?]);
        let mut field = stored.clone();
        field["note_modes"]["own_missing"] = json!(mode(1)?);
        let mut much = stored.clone();
        much["note_modes"]["shared_history"]["remaining"] = json!(MAX_BUDGET + 1);
        let mut sensitive = stored;
        sensitive["note_modes"]["shared_history"]["sensitivity"] = json!("sensitive");
        for changed in [unknown, proposed, field, much, sensitive] {
            let read: State = serde_json::from_value(changed)?;
            assert!(read.validate(0).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_new_learning_choice_ends_every_automatic_permission() -> TestResult {
        let fields = |choice: Value| -> Result<PersonalPersonaOverrides, serde_json::Error> {
            serde_json::from_value(json!({"learning_choice":choice}))
        };
        let automatic =
            fields(json!({"mode":"allowlisted-automatic","automatic_fields":["interests"]}))?;
        let policy = |field, mode| Policy {
            slot: Slot {
                field,
                scope: PreferenceScope::Converse,
            },
            binding: ContentDigest::of(b"binding"),
            code: ContentDigest::of(b"code"),
            mode,
            expires_at: Timestamp::MAX,
            remaining: 5,
            interval_seconds: 60,
            allow_model: false,
            processor: None,
            remote: None,
        };
        let mut state = State::default();
        state.policies = vec![
            policy(PreferenceField::Interests, Mode::Automatic),
            policy(PreferenceField::CommunicationStyle, Mode::Propose),
        ];
        state.set_note_mode("shared_history", mode(3)?);
        assert!(state.take_over(note("shared_history", "First"), NOW)?);

        let mut same = state.clone();
        same.owner_edit(&automatic, &automatic);
        assert!(same == state);
        for (choice, left) in [
            (json!({"mode":"proposals"}), 1),
            (
                json!({"mode":"allowlisted-automatic",
                       "automatic_fields":["interests","communication-style"]}),
                1,
            ),
            (json!(null), 1),
            (json!({"mode":"off"}), 0),
        ] {
            let mut changed = state.clone();
            changed.owner_edit(&automatic, &fields(choice)?);
            assert_eq!(changed.policies.len(), left);
            assert!(changed.policies.iter().all(|row| row.mode == Mode::Propose));
            assert!(!changed.end_note_mode("shared_history"));
            // What was taken over stays until the owner removes it.
            assert_eq!(changed.claims().len(), 1);
            changed.validate(0)?;
        }
        Ok(())
    }

    #[test]
    fn an_own_value_ends_the_automatic_mode_of_the_field_that_describes_it() -> TestResult {
        let unset = PersonalPersonaOverrides::default();
        let owned: PersonalPersonaOverrides =
            serde_json::from_value(json!({"self_description":"A calm guide"}))?;
        let mut state = State::default();
        for field in [
            "personality_profile",
            "cooperation_preferences",
            "shared_history",
        ] {
            state.set_note_mode(field, mode(3)?);
        }
        // Setting the value ends the mode, and so does clearing it.
        for (before, after) in [(&unset, &owned), (&owned, &unset)] {
            let mut changed = state.clone();
            changed.owner_edit(before, after);
            changed.validate(0)?;
            assert!(!changed.end_note_mode("personality_profile"));
            assert!(changed.end_note_mode("cooperation_preferences"));
            assert!(changed.end_note_mode("shared_history"));
        }
        Ok(())
    }

    #[test]
    fn an_automatic_mode_needs_an_open_field_and_the_rule_of_the_owner() -> TestResult {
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
        let edits: PersonalPersonaOverrides = serde_json::from_value(json!({
            "learning_choice":{"mode":"allowlisted-automatic","automatic_fields":["interests"]},
        }))?;
        let ruled = base.governed_by(&edits);
        let snapshot = Snapshot::default();
        let state = State::default();
        let ask = |base: &PersonalPersonaProjection, snapshot: &Snapshot, state: &State, field| {
            let spec = state.claim_spec(field).ok_or(Closed::NotSupported)?;
            automatic_note_field(base, snapshot, state, field, &spec)
        };
        let profile = "personality_profile";
        assert_eq!(ask(&ruled, &snapshot, &state, profile), Ok(()));
        assert_eq!(
            ask(&base, &snapshot, &state, profile),
            Err(Closed::NotPermitted)
        );
        for field in ["lessons_learned", "identity_narrative"] {
            assert_eq!(
                ask(&ruled, &snapshot, &state, field),
                Err(Closed::NotSupported)
            );
        }
        let owned = Snapshot {
            revision: 1,
            fields: serde_json::from_value(json!({"self_description":"A calm guide"}))?,
        };
        assert_eq!(ask(&ruled, &owned, &state, profile), Err(Closed::OwnerSet));
        let mut pinned = State::default();
        pinned.pins.insert(PreferenceField::SelfDescription);
        assert_eq!(
            ask(&ruled, &snapshot, &pinned, profile),
            Err(Closed::Pinned)
        );
        let mut paused = State::default();
        paused.paused = true;
        assert_eq!(
            ask(&ruled, &snapshot, &paused, profile),
            Err(Closed::Paused)
        );
        let mut own = State::default();
        let sensitive = FieldSpec {
            update: ClaimUpdate::Review,
            sensitivity: Sensitivity::Sensitive,
            ..own_field()
        };
        assert!(own.add_field("own_health", sensitive)?);
        assert_eq!(
            ask(&ruled, &snapshot, &own, "own_health"),
            Err(Closed::NotSupported)
        );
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
            "accept --note id --share-with-model --sensitivity normal".to_owned(),
            "accept --note id --share-with-model=false".to_owned(),
            "automatic --field shared_history --budget 64 --days 90".to_owned(),
            "automatic --field strengths --budget 1 --days 1 --share-with-model --sensitivity normal --confirm token"
                .to_owned(),
            "manual --field shared_history --confirm token".to_owned(),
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
            "accept --note id --sensitivity secret".to_owned(),
            "automatic --field shared_history --budget 65 --days 30".to_owned(),
            "automatic --field shared_history --budget 5 --days 91".to_owned(),
            "automatic --field shared_history --budget 5".to_owned(),
            "manual".to_owned(),
            "add-field --field own_travel --max-chars 401".to_owned(),
            "add-field --field own_travel --max-days 0".to_owned(),
        ] {
            assert!(parse(&line).is_err(), "{line}");
        }
        Ok(())
    }
}
