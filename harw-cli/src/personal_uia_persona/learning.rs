//! Owner-scoped, incremental learning. The post-commit hook considers only
//! explicit, bounded directives. Work evaluation uses a separate owner action.
mod access;
pub(crate) use access::review_access;
mod catalog;
mod conversation;
pub(crate) use conversation::{
    ReviewPermissions, exclude_message, kept_out, may_learn_from, may_remember, may_teach,
    require_remembered, session_of,
};
mod episodes;
pub(crate) use episodes::{MarkedTurn, ReviewEvidence, fresh_pairs};
mod event;
mod ingest;
pub(crate) mod lessons;
mod model;
pub(crate) mod remote;
mod sharing;
mod state;

use std::{
    collections::BTreeSet,
    fs::File,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::Arc,
};

use clap::{Args, Subcommand, ValueEnum};
use harw_config::UiLanguage;
use harw_protocol::uia::AssistantThreadId;
use harw_runtime::{
    personal_persona::{
        PersonalPersonaOverrides, PersonalPersonaProjection, PreferenceField, PreferenceScope,
        PreferenceValue, ScopedPreference,
        catalog::{built_in, owner_field_id},
        claim::{Claim, model_section},
        resolve_preference,
    },
    personal_recall::processor_route_for_config,
};
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaCatalog, PersonalUiaRecord},
    uia_grants::PersonalUiaGrantState,
};
use harw_tui::i18n::tr_for;
use harw_types::{ContentDigest, ItemId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};

use super::{Snapshot, Target, installed_persona_base, language, store};
pub(crate) use event::completed_pair;
pub(super) use event::validate_all;
pub(crate) use ingest::Signal;
pub(super) use state::State;
use state::{Check, Evidence, Observation, Policy, Verdict};

const MAX_BUDGET: u16 = 64;
/// Limit for devices that are not Owner devices. An Owner policy ends with
/// its device grant instead.
const MAX_TTL: SignedDuration = SignedDuration::from_secs(86_400);

pub(crate) fn parse<T: DeserializeOwned>(text: &str) -> Result<T, String> {
    serde_json::from_value(Value::String(text.to_owned()))
        .map_err(|_| "Unbekannter Persona-Wert.".into())
}

fn key(value: impl Serialize) -> Result<String, HostError> {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .ok_or(HostError::Revoked)
}

fn digest(value: &impl Serialize) -> Result<ContentDigest, HostError> {
    serde_json::to_vec(value)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| HostError::Revoked)
}

/// The default is the exact grant deadline. A value relative to the clock
/// would give the preview and its confirmation different tokens.
fn policy_expiry(
    owner: bool,
    requested: Option<Timestamp>,
    grant: Timestamp,
    now: Timestamp,
) -> Result<Timestamp, HostError> {
    let expiry = match requested {
        Some(expiry) => expiry,
        None if owner => grant,
        None => {
            return Err(HostError::Denied(
                "Ohne Owner-Gerät ist --expires-at innerhalb von 24 Stunden erforderlich.".into(),
            ));
        }
    };
    if expiry <= now || expiry > grant || (!owner && expiry.duration_since(now) > MAX_TTL) {
        return Err(HostError::Denied(
            "Lernfreigabe liegt außerhalb des erlaubten Zeitraums.".into(),
        ));
    }
    Ok(expiry)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Mode {
    Propose,
    Automatic,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, ValueEnum)]
#[serde(rename_all = "kebab-case")]
enum Outcome {
    Useful,
    NeedsReview,
    Uncertain,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, Args)]
#[serde(deny_unknown_fields)]
struct Slot {
    /// communication-style, interests, self-description or working-style.
    #[arg(long, value_parser = parse::<PreferenceField>)]
    field: PreferenceField,
    /// instance, converse, explain, explore-idea, draft or plan.
    #[arg(long, value_parser = parse::<PreferenceScope>)]
    scope: PreferenceScope,
}

impl Slot {
    fn valid(self) -> bool {
        match self.field {
            PreferenceField::SelfDescription | PreferenceField::Interests => {
                self.scope == PreferenceScope::Instance
            }
            PreferenceField::WorkingStyle => {
                matches!(self.scope, PreferenceScope::Plan | PreferenceScope::Draft)
            }
            PreferenceField::CommunicationStyle => true,
        }
    }

    fn work(self) -> bool {
        matches!(
            self.field,
            PreferenceField::SelfDescription | PreferenceField::WorkingStyle
        )
    }

    fn matches(self, record: &ScopedPreference) -> bool {
        self.scope == record.scope && self.field == record.value.field()
    }
}

#[derive(Debug, Args)]
pub(crate) struct LearningArgs {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Show active preferences, field ownership, per-source cursor and receipts.
    Status,
    /// Resolve a style for one context without saving the one-time request.
    Resolve {
        #[arg(long, value_parser = parse::<PreferenceScope>)]
        scope: PreferenceScope,
        #[arg(long, value_parser = parse::<PreferenceValue>)]
        once: Option<PreferenceValue>,
    },
    /// Approve one bounded learning grant independently of model disclosure.
    Configure {
        #[command(flatten)]
        slot: Slot,
        #[arg(long = "learning-mode", value_enum)]
        mode: Mode,
        /// Absolute RFC 3339 deadline within the current device grant. An Owner device may
        /// omit it to keep the policy until revocation or the end of that grant. Any other
        /// device must name a deadline within 24 hours.
        #[arg(long)]
        expires_at: Option<String>,
        #[arg(long, default_value_t = 8)]
        budget: u16,
        #[arg(long, default_value_t = 60)]
        interval_seconds: u32,
        /// Permit separate review of a tool-free model check of verified work counts.
        #[arg(long)]
        allow_model: bool,
        /// Allow this exact Owner device to review pending preference messages remotely.
        #[arg(long, conflicts_with = "allow_model")]
        allow_remote_review: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Check an exact /prefer directive from a completed, authenticated user turn.
    Observe {
        #[command(flatten)]
        slot: Slot,
        #[arg(long)]
        source: PathBuf,
        /// concise, detailed, conversational, formal, music, art, science or literature.
        #[arg(long, value_parser = parse::<PreferenceValue>)]
        value: PreferenceValue,
        /// Only a /correct-preference directive can supersede this exact active source.
        #[arg(long)]
        replaces: Option<ContentDigest>,
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Reconcile an authorized pending message from the owner inbox.
    Review {
        #[arg(long)]
        event: ContentDigest,
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Review one verified cycle. An evaluation cannot approve or change the job.
    Evaluate {
        #[command(flatten)]
        slot: Slot,
        #[arg(long)]
        trigger: String,
        #[arg(long)]
        work: String,
        #[arg(long, value_enum)]
        outcome: Outcome,
        /// One reviewed Dream job. Only the displayed counts and choice go to the model.
        #[arg(long = "use-model", conflicts_with = "reject")]
        model: bool,
        #[arg(long)]
        reject: bool,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Keep current values but stop checks until the owner resumes.
    Pause(Confirmation),
    /// Resume checks subject to the original expiry, budget and device grant.
    Resume(Confirmation),
    /// Protect this field in every scope. Owner edits remain possible.
    Pin(FieldControl),
    /// Remove protection without changing the owner’s current value.
    Unpin(FieldControl),
    /// Revoke the selected policy without removing reviewed values.
    Revoke(SlotControl),
    /// Remove the selected learned values from current and restorable projections.
    Forget(SlotControl),
    /// Choose whether the canonical conversation may be learned from and summarised.
    /// Excluding it discards its pending messages and its stored summary.
    Conversation {
        #[arg(long, value_enum)]
        memory: ConversationMemory,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Show, add, accept or remove short notes about the assistant and its owner.
    Note {
        #[command(subcommand)]
        action: catalog::NoteAction,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
enum ConversationMemory {
    On,
    Off,
}

#[derive(Debug, Args)]
struct Confirmation {
    #[arg(long)]
    confirm: Option<String>,
}
#[derive(Debug, Args)]
struct FieldControl {
    #[arg(long, value_parser = parse::<PreferenceField>)]
    field: PreferenceField,
    #[arg(long)]
    confirm: Option<String>,
}
#[derive(Debug, Args)]
struct SlotControl {
    #[command(flatten)]
    slot: Slot,
    #[arg(long)]
    confirm: Option<String>,
}

struct Context<'a> {
    home: &'a Path,
    target: &'a Target,
    directory: &'a File,
    catalog: &'a PersonalUiaCatalog,
    record: &'a PersonalUiaRecord,
    epoch: NonZeroU64,
    snapshot: Snapshot,
    state: State,
}

impl Context<'_> {
    fn active(&self) -> bool {
        self.record.is_active()
            && self.record.lifecycle.visible_at(self.epoch)
            && crate::personal_uia_lifecycle::hosted_here(self.home, self.record)
            && harw_home::active_profile_name(self.home) == self.target.profile_name()
    }

    fn binding(&self, send: Option<&PersonalUiaGrantState>) -> Result<ContentDigest, HostError> {
        let member = self.target.member();
        digest(&(
            "harw.personal-uia.learning-owner/v1",
            self.target.profile_name(),
            self.target.directory_identity()?,
            &member.device,
            &member.node,
            member.key_fingerprint,
            member.issued_revision,
            self.record,
            send,
        ))
    }

    fn token(&self, action: &impl Serialize) -> Result<ContentDigest, HostError> {
        digest(&(
            "harw.personal-uia.learning-action/v1",
            self.binding(None)?,
            self.epoch,
            &self.snapshot,
            self.snapshot.fields.preferences(),
            &self.state,
            action,
        ))
    }

    fn write(
        &self,
        state: State,
        fields: PersonalPersonaOverrides,
        token: ContentDigest,
    ) -> Result<Snapshot, HostError> {
        store::commit_learning(
            self.directory,
            &self.target.instance_dir(),
            self.record,
            &self.snapshot,
            state,
            fields,
            token,
        )
    }

    /// Commit what one message taught. An exclusion takes the same lock, so it
    /// is either seen here or comes after this commit.
    fn write_from(
        &self,
        state: State,
        fields: PersonalPersonaOverrides,
        token: ContentDigest,
        (thread, message): (Option<&AssistantThreadId>, &ItemId),
    ) -> Result<Snapshot, HostError> {
        self.write_guarded(state, fields, token, &|| {
            may_teach(self.directory, self.record, thread, message)
        })
    }

    /// `live` runs under the write lock and must not take it.
    fn write_guarded(
        &self,
        state: State,
        fields: PersonalPersonaOverrides,
        token: ContentDigest,
        live: &dyn Fn() -> bool,
    ) -> Result<Snapshot, HostError> {
        store::commit_learning_guarded(
            self.directory,
            &self.target.instance_dir(),
            self.record,
            &self.snapshot,
            state,
            fields,
            token,
            live,
        )
    }

    fn edit_policy(&self, action: &Action) -> Result<Value, HostError> {
        let mut next = self.state.clone();
        let mut fields = self.snapshot.fields.clone();
        let mut send = None;
        let mut route = None;
        let mut remember = None;
        let (operation, confirmation) = match action {
            Action::Configure {
                slot,
                mode,
                expires_at,
                budget,
                interval_seconds,
                allow_model,
                allow_remote_review,
                confirm,
            } => {
                if !self.active()
                    || !slot.valid()
                    || self.snapshot.fields.owner().owns(slot.field)
                    || self.state.pins.contains(&slot.field)
                    || !(1..=MAX_BUDGET).contains(budget)
                    || !(1..=86_400).contains(interval_seconds)
                    || *allow_model && !slot.work()
                    || *allow_remote_review && (slot.work() || *mode != Mode::Propose)
                {
                    return Err(HostError::Revoked);
                }
                crate::personal_uia_cycle::require_local_writer(self.target)?;
                self.require_policy_owner(
                    *mode == Mode::Automatic || *allow_remote_review,
                    *allow_model,
                )?;
                let (base, config) = installed_persona_base(self.home, self.target, self.record)?;
                let base = base.governed_by(&self.snapshot.fields);
                if !base.permits_learning(slot.field, *mode == Mode::Automatic) {
                    return Err(HostError::Denied(
                        "Die installierte Persona erlaubt diesen Lernmodus nicht.".into(),
                    ));
                }
                let current = self.target.current_send_grant()?;
                if slot.work()
                    && !current
                        .capabilities
                        .contains(&harw_protocol::uia::AssistantCapability::ObserveActivity)
                {
                    return Err(HostError::Revoked);
                }
                let binding = self.binding(Some(&current))?;
                let requested = expires_at
                    .as_deref()
                    .map(str::parse::<Timestamp>)
                    .transpose()
                    .map_err(|_| {
                        HostError::Protocol("RFC-3339-Zeitstempel erforderlich.".into())
                    })?;
                let expires_at = policy_expiry(
                    self.owner_device()?,
                    requested,
                    current.expires_at,
                    Timestamp::now(),
                )?;
                if *allow_model {
                    route = Some(processor(&config, self.directory, self.record)?);
                }
                let processor = route
                    .as_ref()
                    .map(|value| ContentDigest::of(value.as_bytes()));
                // The public directive tag is issued only on commit. A
                // message authored during preview must never be promotable.
                let code = ContentDigest::of(b"pending owner approval");
                let policy = Policy {
                    slot: *slot,
                    mode: *mode,
                    expires_at,
                    remaining: *budget,
                    binding,
                    code,
                    interval_seconds: *interval_seconds,
                    allow_model: *allow_model,
                    processor,
                    remote: if *allow_remote_review {
                        Some(remote::approval(
                            self.target.profile_name(),
                            self.target.directory_identity()?,
                            self.target.member(),
                            self.record,
                            current.revision,
                            current.expires_at,
                            (*slot, binding),
                        )?)
                    } else {
                        None
                    },
                };
                next.pending.retain(|row| row.event.slot != *slot);
                next.incomplete.remove(slot);
                next.policies.retain(|grant| grant.slot != *slot);
                next.policies.push(policy);
                send = Some(current);
                ("configure", confirm)
            }
            Action::Pause(args) => {
                next.paused = true;
                ("pause", &args.confirm)
            }
            Action::Resume(args) => {
                next.paused = false;
                ("resume", &args.confirm)
            }
            Action::Pin(args) => {
                next.pins.insert(args.field);
                ("pin", &args.confirm)
            }
            Action::Unpin(args) => {
                next.pins.remove(&args.field);
                ("unpin", &args.confirm)
            }
            Action::Revoke(args) => {
                next.pending.retain(|row| row.event.slot != args.slot);
                next.policies.retain(|policy| policy.slot != args.slot);
                ("revoke", &args.confirm)
            }
            Action::Forget(args) => {
                fields = next.forget(&self.snapshot, args.slot);
                ("forget", &args.confirm)
            }
            Action::Conversation { memory, confirm } => {
                let included = *memory == ConversationMemory::On;
                remember = Some(included);
                // The names differ, so no confirmation fits the other direction.
                if included {
                    ("include-conversation", confirm)
                } else {
                    next.exclude_conversation();
                    ("exclude-conversation", confirm)
                }
            }
            _ => return Err(HostError::Revoked),
        };
        let token = self.token(&(operation, &next, fields.preferences()))?;
        let proposed = Snapshot {
            revision: self.snapshot.revision + u64::from(fields != self.snapshot.fields),
            fields,
        };
        let path = self.target.instance_dir();
        let conversation = conversation::Conversation {
            directory: self.directory,
            path: &path,
            record: self.record,
            thread: None,
            session: &self.record.canonical_session,
            language: language(self.home),
        };
        let changed = match remember {
            Some(remember) => conversation.changes(&self.state, remember)? || next != self.state,
            None => next != self.state,
        };
        let discards = self.state.pending.len() - next.pending.len() + self.state.proposals()
            - next.proposals();
        let mut apply = || -> Result<Value, HostError> {
            let state = match confirmation.as_deref() {
                Some(used) if used != token.to_string() => return Err(HostError::Revoked),
                Some(_) if changed => {
                    if operation == "configure" {
                        let policy = next.policies.last_mut().ok_or(HostError::Revoked)?;
                        if Timestamp::now() >= policy.expires_at {
                            return Err(HostError::Revoked);
                        }
                        let mut random = [0; 32];
                        getrandom::fill(&mut random).map_err(|_| HostError::Revoked)?;
                        policy.code = ContentDigest::of(&random);
                    }
                    match remember {
                        Some(remember) => conversation.commit(
                            remember,
                            &self.snapshot,
                            next.clone(),
                            token,
                            &|| true,
                        )?,
                        None => self.write(next.clone(), proposed.fields.clone(), token)?,
                    };
                    "stored"
                }
                Some(_) => "unchanged",
                None => "preview",
            };
            let directive = if operation == "configure" && state == "stored" {
                next.policies
                    .last()
                    .filter(|policy| !policy.slot.work())
                    .map(|policy| event::directive(*policy, "<value>", None))
                    .transpose()?
            } else {
                None
            };
            let mut report = json!({
                "state":state, "action":operation, "instance":self.record.instance.instance_id,
                "previous":self.state.status(&self.snapshot), "proposed":next.status(&proposed),
                "persona_revision":if confirmation.is_some() { proposed.revision } else { self.snapshot.revision },
                "processor_route":route, "directive":directive,
                "confirmation":confirmation.is_none().then_some(token),
            });
            if let Some(remember) = remember {
                report["remember"] = json!(remember);
                report["discards"] = json!(discards);
            }
            Ok(report)
        };
        match &send {
            Some(send) => self.target.with_current_recall_grant(send, apply),
            None => apply(),
        }
    }
}

/// Rules with a model check which name another processor than this route. They
/// end with the new route.
pub(crate) fn policies_elsewhere(
    config: &harw_config::ResolvedConfig,
    directory: &File,
    record: &PersonalUiaRecord,
    route: &harw_session_host::uia_catalog::PersonalUiaModelRoute,
) -> Result<u16, HostError> {
    let current = processor_route_for_config(
        config,
        &route.provider,
        &route.model,
        record.config_revision,
    )
    .map_err(|_| HostError::Revoked)?;
    let current = Some(ContentDigest::of(current.as_bytes()));
    let (_, state) = store::peek_learning(directory, record)?;
    let ended = state
        .policies
        .iter()
        .filter(|policy| policy.allow_model && policy.processor != current)
        .count();
    u16::try_from(ended).map_err(|_| HostError::Revoked)
}

fn processor(
    config: &harw_config::ResolvedConfig,
    directory: &File,
    record: &PersonalUiaRecord,
) -> Result<String, HostError> {
    let route = crate::personal_uia_chat_settings::reflection_route(config, directory, record)?;
    processor_route_for_config(
        config,
        &route.provider,
        &route.model,
        record.config_revision,
    )
    .map_err(|_| HostError::Revoked)
}

pub(super) fn summary(
    directory: &File,
    record: &PersonalUiaRecord,
    expected: &Snapshot,
) -> Result<Value, HostError> {
    let (snapshot, state) = store::load_learning(directory, record)?;
    if snapshot != *expected {
        return Err(HostError::Revoked);
    }
    Ok(state.status(&snapshot))
}

pub(crate) fn run(
    home: &Path,
    target: Arc<Target>,
    args: &LearningArgs,
    runtime: &tokio::runtime::Runtime,
) -> Result<Value, String> {
    let source = match &args.action {
        Action::Observe { source, .. } => Some(source),
        Action::Note { action } => action.source(),
        _ => None,
    };
    let source = source
        .map(|path| crate::personal_uia_cycle::read_source(path))
        .transpose()?;
    let mut job = None;
    let report = target.with_current_work_directory_at_live_epoch(|directory, catalog, record, epoch| {
        let (snapshot, state) = store::load_learning(directory, record)?;
        let ctx = Context { home, target: &target, directory, catalog, record, epoch, snapshot, state };
        match &args.action {
            Action::Status => Ok(json!({
                "instance":record.instance.instance_id, "persona_revision":ctx.snapshot.revision,
                "learning":ctx.state.status(&ctx.snapshot), "checks":ctx.state.checks,
                // Null means unreadable, which counts as not remembered.
                "remember":conversation::remembered(directory, &record.canonical_session).ok(),
            })),
            Action::Resolve { scope, once } => {
                if once.is_some_and(|value| value.field() != PreferenceField::CommunicationStyle) {
                    return Err(HostError::Revoked);
                }
                let (base, _) = installed_persona_base(home, &target, record)?;
                let projection = base.at(&ctx.snapshot.fields, *scope, Timestamp::now()).map_err(|_| HostError::Revoked)?;
                let value = resolve_preference(ctx.snapshot.fields.preferences(), PreferenceField::CommunicationStyle, *scope, *once);
                let style = if once.is_some() { value.map(PreferenceValue::description) } else { projection.fields().communication_style.as_deref() };
                Ok(json!({"scope":scope, "style":style, "temporary":once.is_some(), "projection":projection, "persona_revision":ctx.snapshot.revision}))
            }
            Action::Observe { slot, value, replaces, reject, confirm, .. } => ctx.observe(
                event::Input::Message { slot:*slot, thread:None, value:*value, replaces:*replaces, source:source.as_ref().ok_or(HostError::Revoked)? },
                *reject, false, confirm.as_deref(), &mut job),
            Action::Evaluate { slot, trigger, work, outcome, model, reject, confirm } => ctx.observe(
                event::Input::Work { slot:*slot, trigger, work, outcome:*outcome }, *reject, *model, confirm.as_deref(), &mut job),
            Action::Review { event, reject, confirm } => ctx.review_queued(*event, *reject, confirm.as_deref()),
            Action::Note { action } => ctx.note(action, source.as_ref()),
            other => ctx.edit_policy(other),
        }
    }).map_err(|error| error.to_string())?;
    match job {
        Some(job) => job.execute(home, target, runtime),
        None => Ok(report),
    }
}

/// The note fields that a disclosure approval names. Lessons are left out,
/// because they have their own option and their own section.
pub(crate) fn approved_note_fields(approved: &BTreeSet<String>) -> BTreeSet<String> {
    let lessons = lessons::approved_fields();
    approved
        .iter()
        .filter(|name| !lessons.contains(*name))
        .filter(|name| built_in(name).is_some() || owner_field_id(name))
        .cloned()
        .collect()
}

/// Whether each name is a note field now, a built-in or an added one. For the
/// local owner, because this can migrate an older journal.
pub(crate) fn note_fields_exist(
    instance: &File,
    record: &PersonalUiaRecord,
    names: &BTreeSet<String>,
) -> Result<bool, HostError> {
    let (_, state) = store::load_learning(instance, record)?;
    Ok(names.iter().all(|name| state.claim_spec(name).is_some()))
}

/// Notes for one turn with the journal state they come from. No `Debug`,
/// because the texts are private.
pub(crate) struct ApprovedNotes {
    persona: Snapshot,
    generation: u64,
    /// Every note a model may read here, also one that no longer fitted into
    /// the body. That only makes the later check stricter.
    chosen: Vec<(ContentDigest, Claim)>,
    body: String,
}

/// The accepted notes of the approved fields. This only reads: a journal that
/// needs a migration is refused and left alone. The caller holds the approval
/// that names `approved`.
pub(crate) fn approved_notes(
    instance: &File,
    record: &PersonalUiaRecord,
    approved: &BTreeSet<String>,
    purpose: PreferenceScope,
) -> Result<Option<ApprovedNotes>, HostError> {
    if !may_remember(instance, &record.canonical_session) {
        return Ok(None);
    }
    let (persona, state) = store::peek_learning(instance, record)?;
    let fields = approved_note_fields(approved);
    let now = Timestamp::now();
    // An automatic note ends with the message it rests on.
    let open = |(id, claim): &(&ContentDigest, &Claim)| {
        !event::automatic_source_closed(instance, &state, id, claim)
    };
    let claims = state.claims().iter().filter(open).map(|(_, claim)| claim);
    let Some(body) = model_section(claims, &fields, purpose, now) else {
        return Ok(None);
    };
    let chosen = state
        .claims()
        .iter()
        .filter(open)
        .filter(|(_, claim)| model_section([*claim], &fields, purpose, now).is_some())
        .map(|(id, claim)| (*id, claim.clone()))
        .collect();
    Ok(Some(ApprovedNotes {
        persona,
        generation: state.generation,
        chosen,
        body,
    }))
}

impl ApprovedNotes {
    pub(crate) fn body(&self) -> &str {
        &self.body
    }

    pub(crate) fn persona(&self) -> &Snapshot {
        &self.persona
    }

    /// The earliest end of a chosen note. None means that none has an end.
    pub(crate) fn valid_until(&self) -> Option<Timestamp> {
        self.chosen
            .iter()
            .filter_map(|(_, claim)| claim.valid_until)
            .min()
    }

    /// Check the same notes again. A moved generation alone does not end their
    /// use: the check after the previous reply and a finished background cycle
    /// raise it too, and refusing then would lose the owner's message or a
    /// finished reply. It only means that each note must be compared again.
    pub(crate) fn require_current(
        &self,
        instance: &File,
        record: &PersonalUiaRecord,
    ) -> Result<(), HostError> {
        if !may_remember(instance, &record.canonical_session) {
            return Err(HostError::Revoked);
        }
        let (_, state) = store::peek_learning(instance, record)?;
        let now = Timestamp::now();
        let moved = state.generation != self.generation;
        for (id, claim) in &self.chosen {
            if claim.expired(now)
                || moved && state.claims().get(id) != Some(claim)
                || event::automatic_source_closed(instance, &state, id, claim)
            {
                return Err(HostError::Revoked);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod approved_note_tests {
    use harw_memory::facts::Sensitivity;
    use harw_runtime::personal_persona::claim::{Assertion, ClaimSource, ClaimState, Destination};

    use super::super::store::tests::{fixture, private_fixture_dir};
    use super::*;
    use crate::personal_uia_provision::open_private;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn names(fields: &[&str]) -> BTreeSet<String> {
        fields.iter().map(|field| (*field).to_owned()).collect()
    }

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
            observed_at: Timestamp::UNIX_EPOCH,
            valid_until: None,
            sensitivity: Sensitivity::Normal,
            destination: Destination::Model,
            state: ClaimState::Active,
        }
    }

    struct Stored {
        folder: tempfile::TempDir,
        instance: File,
        record: PersonalUiaRecord,
    }

    impl Stored {
        fn new(claims: &[Claim]) -> TestResult<Self> {
            let folder = private_fixture_dir()?;
            let stored = Self {
                instance: open_private(folder.path())?,
                record: fixture()?,
                folder,
            };
            stored.change(|state| {
                for claim in claims {
                    // This clock keeps an expired note in the journal.
                    assert!(state.put_claim(claim.clone(), Timestamp::UNIX_EPOCH)?);
                }
                Ok(())
            })?;
            Ok(stored)
        }

        fn change(&self, edit: impl FnOnce(&mut State) -> Result<(), HostError>) -> TestResult {
            let (snapshot, mut state) = store::load_learning(&self.instance, &self.record)?;
            edit(&mut state)?;
            store::commit_learning(
                &self.instance,
                self.folder.path(),
                &self.record,
                &snapshot,
                state,
                snapshot.fields.clone(),
                ContentDigest::of(b"receipt"),
            )?;
            Ok(())
        }

        fn notes(&self, approved: &[&str]) -> Result<Option<ApprovedNotes>, HostError> {
            let plan = PreferenceScope::Plan;
            approved_notes(&self.instance, &self.record, &names(approved), plan)
        }

        fn current(&self, notes: &ApprovedNotes) -> bool {
            notes.require_current(&self.instance, &self.record).is_ok()
        }
    }

    #[test]
    fn persona_categories_and_lessons_open_no_notes() {
        let persona = names(&["name", "language", "lessons_learned"]);
        assert!(approved_note_fields(&persona).is_empty());
        assert_eq!(
            approved_note_fields(&names(&["strengths", "own_travel", "unknown"])),
            names(&["strengths", "own_travel"])
        );
    }

    #[test]
    fn only_a_known_note_field_can_be_named() -> TestResult {
        let stored = Stored::new(&[])?;
        let exist =
            |fields: &[&str]| note_fields_exist(&stored.instance, &stored.record, &names(fields));
        assert!(exist(&[])? && exist(&["strengths", "current_focus"])?);
        for unknown in ["", "name", "strength", "own_travel"] {
            assert!(!exist(&["strengths", unknown])?, "{unknown}");
        }
        let spec = built_in("strengths").ok_or("field")?;
        stored.change(|state| {
            assert!(state.add_field("own_travel", spec)?);
            Ok(())
        })?;
        assert!(exist(&["own_travel"])?);
        Ok(())
    }

    #[test]
    fn a_turn_sees_only_notes_of_the_approved_fields() -> TestResult {
        let mut shown = note("strengths", "Careful");
        shown.valid_until = Some(Timestamp::MAX);
        let stored = Stored::new(&[
            shown,
            note("limitations", "Slow"),
            note("lessons_learned", "Trains need a reservation"),
        ])?;
        let notes = stored
            .notes(&["name", "strengths", "lessons_learned"])?
            .ok_or("section")?;
        assert!(notes.body().contains("Careful"));
        for hidden in ["Slow", "Trains", "The owner said so"] {
            assert!(!notes.body().contains(hidden), "{hidden}");
        }
        assert_eq!(notes.valid_until(), Some(Timestamp::MAX));
        assert!(stored.current(&notes));
        let closed: [&[&str]; 3] = [&[], &["name"], &["lessons_learned"]];
        for approved in closed {
            assert!(stored.notes(approved)?.is_none(), "{approved:?}");
        }
        Ok(())
    }

    #[test]
    fn a_note_without_its_own_release_is_left_out() -> TestResult {
        let refused: [fn(&mut Claim); 5] = [
            |claim| claim.state = ClaimState::Proposed,
            |claim| claim.destination = Destination::Owner,
            |claim| claim.sensitivity = Sensitivity::Unspecified,
            |claim| claim.scope = PreferenceScope::Draft,
            |claim| claim.valid_until = Timestamp::from_second(3600).ok(),
        ];
        for (index, change) in refused.into_iter().enumerate() {
            let mut claim = note("strengths", "Careful");
            change(&mut claim);
            let stored = Stored::new(&[claim])?;
            assert!(stored.notes(&["strengths"])?.is_none(), "{index}");
        }
        Ok(())
    }

    #[test]
    fn an_excluded_conversation_yields_no_notes() -> TestResult {
        let stored = Stored::new(&[note("strengths", "Careful")])?;
        let notes = stored.notes(&["strengths"])?.ok_or("section")?;
        let session = &stored.record.canonical_session;
        conversation::set_held(&stored.instance, session, false)?;
        assert!(stored.notes(&["strengths"])?.is_none());
        assert!(!stored.current(&notes));
        Ok(())
    }

    #[test]
    fn only_a_change_or_the_end_of_the_note_itself_ends_its_use() -> TestResult {
        let shown = note("strengths", "Careful");
        let id = shown.id()?;
        let stored = Stored::new(&[shown])?;
        let mut notes = stored.notes(&["strengths"])?.ok_or("section")?;
        stored.change(|state| {
            assert!(state.put_claim(note("limitations", "Slow"), Timestamp::now())?);
            Ok(())
        })?;
        let (_, state) = store::peek_learning(&stored.instance, &stored.record)?;
        assert_ne!(state.generation, notes.generation);
        assert!(stored.current(&notes));

        stored.change(|state| {
            assert!(state.remove_claim(id));
            Ok(())
        })?;
        assert!(!stored.current(&notes));
        assert!(stored.notes(&["strengths"])?.is_none());

        // An end counts even while the journal stays the same.
        let stored = Stored::new(&[note("strengths", "Careful")])?;
        notes = stored.notes(&["strengths"])?.ok_or("section")?;
        assert!(stored.current(&notes));
        for (_, claim) in &mut notes.chosen {
            claim.valid_until = Some(Timestamp::now());
        }
        assert!(!stored.current(&notes));
        Ok(())
    }
}
