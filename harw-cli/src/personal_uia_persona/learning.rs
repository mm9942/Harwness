//! Owner-scoped, incremental learning. The post-commit hook considers only
//! explicit, bounded directives. Work evaluation uses a separate owner action.
mod access;
pub(crate) use access::review_access;
mod catalog;
mod conversation;
pub(crate) use conversation::{may_remember, require_remembered};
mod episodes;
mod event;
mod ingest;
pub(crate) mod lessons;
mod model;
pub(crate) mod remote;
mod sharing;
mod state;

use std::{
    fs::File,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::Arc,
};

use clap::{Args, Subcommand, ValueEnum};
use harw_config::UiLanguage;
use harw_runtime::{
    personal_persona::{
        PersonalPersonaOverrides, PersonalPersonaProjection, PreferenceField, PreferenceScope,
        PreferenceValue, ScopedPreference, resolve_preference,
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
                event::Input::Message { slot:*slot, value:*value, replaces:*replaces, source:source.as_ref().ok_or(HostError::Revoked)? },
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

#[cfg(test)]
mod tests;
