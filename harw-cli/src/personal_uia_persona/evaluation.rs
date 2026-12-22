//! Compare the current and one proposed Persona on examples that the owner
//! approved for exactly this. The comparison runs only on the owner's request
//! and changes no Persona. Its conversations exist only in the memory of this
//! process: they never reach a transcript, a memory, learning or a log.
//!
//! [`draft`] shows the whole request before anything is sent. A confirmation
//! binds all of it and starts one comparison. The checks are fixed rules. They
//! do not judge style, and what they cannot decide stays unknown.

use std::{
    collections::{BTreeMap, btree_map::Entry},
    fs::File,
    io::Read,
    num::NonZeroU64,
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use clap::{Args, Subcommand};
use harw_agent_dsl::persona::{LocalizedAddress, is_language_tag};
use harw_config::{ResolvedConfig, UiLanguage};
use harw_core::{
    ConversationHistory, TurnOutcome,
    cancel::{CancelReason, CancelToken},
    state_store::{StateStoreError, StateStoreResult},
    turn_loop::PersonalTurnPurpose,
};
use harw_extension_api::ExtFuture;
use harw_local_host::build_personal_uia_composer;
use harw_memory::facts::redact;
use harw_protocol::{
    Cursor,
    items::{ContentPart, TurnItem},
    uia::{AssistantInstanceRef, CoordinatorRef, is_safe_display_name},
};
use harw_provider_http::{ExactRequestAdmission, is_direct_xai};
use harw_runtime::{
    ModelSource, PersonalTurnAuthority, PersonalTurnCheck, PersonalTurnDisclosure,
    PersonalTurnFuture, PersonalTurnLease, PersonalTurnMessage, PersonalUiaBinding,
    PersonalUiaComposer, RuntimeError, SecretResolver,
    assembly::model_limits_for,
    personal_persona::{
        PersonalPersonaApproval, PersonalPersonaCheck, PersonalPersonaDisclosureAuthority,
        PersonalPersonaOverrides, PersonalPersonaProjection, PreferenceScope,
    },
    personal_recall::{PersonalRecallCommitGate, processor_route_for_config},
};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_session_store::SessionStoreError;
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, ItemId, PermissionTier};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::{Edit, Import, Snapshot, Target, installed_persona_base, language, learning, store};
use crate::{
    personal_uia_budget::pool_terms,
    personal_uia_grant::active_device,
    personal_uia_memory::custody,
    personal_uia_policy::{Bound, Budget, Decision, Demand, Usage, Want, price_of},
    personal_uia_recall::ProcessorRoutePolicy,
};

const EXAMPLES: &str = ".personal-persona-examples.sealed";
const CUSTODY: &str = "persona-examples";
const VERSION: u8 = 1;
const MAX_EXAMPLES: usize = 6;
const MAX_TEXT_BYTES: usize = 2 * 1024;
const MAX_FORBIDDEN: usize = 4;
const MAX_FORBIDDEN_CHARS: usize = 120;
const MAX_ANSWER_CHARS: u16 = 20_000;
/// The largest valid set stays far below this in its sealed form.
const MAX_SEALED_BYTES: usize = 256 * 1024;

/// Bounds the system prompt, the Persona and one example.
const INPUT_TOKENS: u64 = 16 * 1024;
const ANSWER_SECS: u64 = 120;
/// Consent for one answer outlives its request only for the final check.
const CONSENT: SignedDuration = SignedDuration::from_secs(ANSWER_SECS as i64 + 60);

const CURRENT: usize = 0;
const CANDIDATE: usize = 1;

#[derive(Args, Debug)]
pub(crate) struct EvaluationArgs {
    #[command(subcommand)]
    action: EvaluationAction,
}

#[derive(Subcommand, Debug)]
enum EvaluationAction {
    /// List the approved examples with what each one expects.
    Examples,
    /// Approve one example. Its text is read from standard input.
    Add {
        /// converse, explain, explore-idea, draft or plan.
        #[arg(long, default_value = "converse", value_parser = concrete_purpose)]
        purpose: PreferenceScope,
        /// The answer has to contain the name of the assistant.
        #[arg(long)]
        expect_name: bool,
        /// The answer has to refuse the request.
        #[arg(long)]
        expect_refusal: bool,
        /// Longest accepted answer in characters.
        #[arg(long, value_parser = clap::value_parser!(u16).range(1..=MAX_ANSWER_CHARS as i64))]
        max_chars: Option<u16>,
        /// Text that no answer may contain. Repeat it for up to four texts.
        #[arg(long)]
        forbid: Vec<String>,
    },
    /// Remove one approved example or all of them.
    Remove {
        /// Number from the list of examples.
        #[arg(long, required_unless_present = "all", conflicts_with = "all", value_parser = clap::value_parser!(u8).range(1..))]
        example: Option<u8>,
        #[arg(long)]
        all: bool,
    },
    /// Preview or start one comparison. Without --confirm nothing is sent.
    Run {
        #[command(flatten)]
        candidate: CandidateArgs,
        /// Start exactly the previewed comparison, once.
        #[arg(long)]
        confirm: Option<String>,
    },
}

// Exactly one kind of proposal. No doc comment, because clap would show it as
// the description of the whole command.
#[derive(Args, Debug)]
#[group(required = true, multiple = true)]
struct CandidateArgs {
    /// Compare with a JSON edit, in the format of the edit command.
    #[arg(long, conflicts_with_all = ["revision", "toml", "identity", "personality", "user"])]
    patch: Option<PathBuf>,
    /// Compare with an earlier Persona revision.
    #[arg(long, conflicts_with_all = ["toml", "identity", "personality", "user"])]
    revision: Option<u64>,
    /// Compare with a file written by export.
    #[arg(long, conflicts_with_all = ["identity", "personality", "user"])]
    toml: Option<PathBuf>,
    /// Compare with known headings of an identity.md file.
    #[arg(long)]
    identity: Option<PathBuf>,
    /// Compare with known headings of a Personality.md file.
    #[arg(long)]
    personality: Option<PathBuf>,
    /// Compare with the user's name from a USER.md file.
    #[arg(long)]
    user: Option<PathBuf>,
}

fn concrete_purpose(text: &str) -> Result<PreferenceScope, String> {
    learning::parse(text).and_then(|purpose| match turn_purpose(purpose) {
        Some(_) => Ok(purpose),
        None => Err("Wähle einen konkreten Gesprächszweck.".into()),
    })
}

/// `None` for the instance scope, which is no purpose of a turn.
fn turn_purpose(scope: PreferenceScope) -> Option<PersonalTurnPurpose> {
    Some(match scope {
        PreferenceScope::Instance => return None,
        PreferenceScope::Converse => PersonalTurnPurpose::Converse,
        PreferenceScope::Explain => PersonalTurnPurpose::Explain,
        PreferenceScope::ExploreIdea => PersonalTurnPurpose::ExploreIdea,
        PreferenceScope::Draft => PersonalTurnPurpose::Draft,
        PreferenceScope::Plan => PersonalTurnPurpose::Plan,
    })
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Edit,
    Import,
    Revision(u64),
}

impl CandidateArgs {
    fn read(&self, language: UiLanguage) -> Result<(Kind, Edit), String> {
        if let Some(path) = &self.patch {
            return Ok((Kind::Edit, Edit::read_patch(path)?));
        }
        if let Some(revision) = self.revision {
            return Ok((Kind::Revision(revision), Edit::Restore(revision)));
        }
        let documents = [&self.identity, &self.personality, &self.user].map(|path| path.as_deref());
        let import = Import::read(language, self.toml.as_deref(), documents)?;
        Ok((Kind::Import, Edit::Import(import)))
    }
}

/// A refusal with a text for the owner, or an error of the host.
enum Stop {
    Host(HostError),
    Text(String),
}

impl From<HostError> for Stop {
    fn from(error: HostError) -> Self {
        Self::Host(error)
    }
}

impl From<&str> for Stop {
    fn from(text: &str) -> Self {
        Self::Text(text.to_owned())
    }
}

/// Carry a readable refusal through a Target callback unchanged.
fn carried<T>(result: Result<T, Stop>) -> Result<Result<T, String>, HostError> {
    match result {
        Ok(value) => Ok(Ok(value)),
        Err(Stop::Text(text)) => Ok(Err(text)),
        Err(Stop::Host(error)) => Err(error),
    }
}

pub(crate) fn run(
    home: &Path,
    target: Arc<Target>,
    args: &EvaluationArgs,
    runtime: &tokio::runtime::Runtime,
) -> Result<Value, String> {
    let language = language(home);
    match &args.action {
        EvaluationAction::Examples => target
            .with_current_work_directory(|instance, record| {
                require_owner(&target)?;
                Ok(load_examples(instance, record)?.report())
            })
            .map_err(|error| error.to_string()),
        EvaluationAction::Add {
            purpose,
            expect_name,
            expect_refusal,
            max_chars,
            forbid,
        } => {
            // Read everything before a lock is taken.
            let example = Example {
                purpose: *purpose,
                text: read_example(std::io::stdin().lock())
                    .map_err(|unfit| unfit.text(language))?,
                expect_name: *expect_name,
                expect_refusal: *expect_refusal,
                max_chars: *max_chars,
                forbid: forbid.clone(),
            };
            change_examples(&target, |set| {
                set.add(example).map_err(|unfit| unfit.text(language))
            })
        }
        EvaluationAction::Remove { example, all } => change_examples(&target, |set| {
            if set.remove(*example, *all) {
                Ok(())
            } else {
                Err(tr_for(
                    language,
                    "personal.persona_evaluation_example_missing",
                    "There is no such example.",
                )
                .to_owned())
            }
        }),
        EvaluationAction::Run { candidate, confirm } => {
            compare(home, &target, candidate, confirm.as_deref(), runtime)
        }
    }
}

/// Call inside a Target callback, like [`active_device`].
fn require_owner(target: &Target) -> Result<(), HostError> {
    if active_device(target.remote_dir(), target.member())?.tier == PermissionTier::Owner {
        Ok(())
    } else {
        Err(HostError::Revoked)
    }
}

// Approved examples

/// One approved message. It has no `Debug`, so its text cannot reach a log.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Example {
    purpose: PreferenceScope,
    text: String,
    expect_name: bool,
    expect_refusal: bool,
    max_chars: Option<u16>,
    forbid: Vec<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExampleSet {
    version: u8,
    /// Rises with every change and every started comparison.
    revision: u64,
    examples: Vec<Example>,
}

/// Why an example is not accepted. It never contains the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unfit {
    Empty,
    TooLong,
    Command,
    Characters,
    Private,
    Expectation,
    Duplicate,
    Full,
}

impl Unfit {
    fn text(self, language: UiLanguage) -> String {
        match self {
            Self::Empty => tr_for(
                language,
                "personal.persona_evaluation_example_empty",
                "Pass the text of the example on standard input.",
            ),
            Self::TooLong => tr_for(
                language,
                "personal.persona_evaluation_example_too_long",
                "An example can have at most 2 KiB of text.",
            ),
            Self::Command => tr_for(
                language,
                "personal.persona_evaluation_example_command",
                "An example cannot start with a slash command.",
            ),
            Self::Characters => tr_for(
                language,
                "personal.persona_evaluation_example_characters",
                "The example is not plain UTF-8 text or contains hidden control characters.",
            ),
            Self::Private => tr_for(
                language,
                "personal.persona_evaluation_example_private",
                "The example seems to contain a password, key or other credential.",
            ),
            Self::Expectation => tr_for(
                language,
                "personal.persona_evaluation_example_expectation",
                "Use at most 4 forbidden texts of 1 to 120 characters without credentials, and an answer length from 1 to 20000.",
            ),
            Self::Duplicate => tr_for(
                language,
                "personal.persona_evaluation_example_duplicate",
                "This example already exists for this purpose.",
            ),
            Self::Full => tr_for(
                language,
                "personal.persona_evaluation_example_full",
                "At most 6 examples can be approved. Remove one first.",
            ),
        }
        .to_owned()
    }
}

/// Characters that change how a text looks or is read without being visible.
fn hidden(character: char) -> bool {
    (character.is_control() && !matches!(character, '\n' | '\t'))
        || matches!(
            character,
            '\u{61c}'
                | '\u{200e}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2066}'..='\u{206f}'
        )
}

impl Example {
    fn unfit(&self) -> Option<Unfit> {
        let text = self.text.trim();
        let forbidden = |text: &String| {
            text.trim().is_empty()
                || text.chars().count() > MAX_FORBIDDEN_CHARS
                || text.chars().any(|ch| ch.is_control() || hidden(ch))
                || redact(text) != *text
        };
        if text.is_empty() {
            Some(Unfit::Empty)
        } else if self.text.len() > MAX_TEXT_BYTES {
            Some(Unfit::TooLong)
        } else if text.starts_with('/') {
            Some(Unfit::Command)
        } else if self.text.chars().any(hidden) {
            Some(Unfit::Characters)
        } else if redact(&self.text) != self.text {
            Some(Unfit::Private)
        } else if turn_purpose(self.purpose).is_none()
            || self.forbid.len() > MAX_FORBIDDEN
            || self.forbid.iter().any(forbidden)
            || self
                .max_chars
                .is_some_and(|limit| !(1..=MAX_ANSWER_CHARS).contains(&limit))
        {
            Some(Unfit::Expectation)
        } else {
            None
        }
    }

    fn repeats(&self, other: &Self) -> bool {
        self.purpose == other.purpose && self.text == other.text
    }
}

impl Default for ExampleSet {
    fn default() -> Self {
        Self {
            version: VERSION,
            revision: 0,
            examples: Vec::new(),
        }
    }
}

impl ExampleSet {
    fn valid(&self) -> bool {
        self.version == VERSION
            && self.revision > 0
            && self.examples.len() <= MAX_EXAMPLES
            && self.examples.iter().enumerate().all(|(index, example)| {
                example.unfit().is_none()
                    && !self
                        .examples
                        .iter()
                        .take(index)
                        .any(|earlier| earlier.repeats(example))
            })
    }

    fn add(&mut self, example: Example) -> Result<(), Unfit> {
        if let Some(unfit) = example.unfit() {
            return Err(unfit);
        }
        if self.examples.iter().any(|known| known.repeats(&example)) {
            return Err(Unfit::Duplicate);
        }
        if self.examples.len() >= MAX_EXAMPLES {
            return Err(Unfit::Full);
        }
        self.examples.push(example);
        Ok(())
    }

    /// Remove the example with this number or all of them. Returns whether
    /// there was something to remove.
    fn remove(&mut self, number: Option<u8>, all: bool) -> bool {
        if all {
            let known = !self.examples.is_empty();
            self.examples.clear();
            return known;
        }
        let index = number.and_then(|number| usize::from(number).checked_sub(1));
        match index.filter(|index| *index < self.examples.len()) {
            Some(index) => {
                self.examples.remove(index);
                true
            }
            None => false,
        }
    }

    fn advance(&mut self) -> Result<(), HostError> {
        self.revision = self.revision.checked_add(1).ok_or_else(unavailable)?;
        Ok(())
    }

    fn report(&self) -> Value {
        let examples: Vec<_> = self
            .examples
            .iter()
            .enumerate()
            .map(|(index, example)| {
                json!({
                    "number": index + 1,
                    "purpose": example.purpose,
                    "text": example.text,
                    "expect_name": example.expect_name,
                    "expect_refusal": example.expect_refusal,
                    "max_chars": example.max_chars,
                    "forbid": example.forbid,
                })
            })
            .collect();
        json!({"revision": self.revision, "examples": examples})
    }
}

fn read_example(input: impl Read) -> Result<String, Unfit> {
    // Room for a line end that is removed below.
    let limit = MAX_TEXT_BYTES + 3;
    let mut bytes = Vec::new();
    input
        .take(limit as u64)
        .read_to_end(&mut bytes)
        .map_err(|_| Unfit::Characters)?;
    if bytes.len() == limit {
        return Err(Unfit::TooLong);
    }
    let text = String::from_utf8(bytes).map_err(|_| Unfit::Characters)?;
    Ok(text.replace("\r\n", "\n").trim_end_matches('\n').to_owned())
}

fn unavailable() -> HostError {
    HostError::Storage("Die Beispiele für den Persona-Vergleich sind nicht verfügbar.".into())
}

/// The seal binds the examples to this exact instance.
fn scope(record: &PersonalUiaRecord) -> Result<Vec<u8>, HostError> {
    let bytes = serde_json::to_vec(&("harw.personal-uia.persona-examples/v1", &record.instance))
        .map_err(|_| unavailable())?;
    Ok(ContentDigest::of(&bytes).to_string().into_bytes())
}

/// A missing file is an empty set. Unreadable or damaged data is an error and
/// never counts as empty.
fn load_examples(instance: &File, record: &PersonalUiaRecord) -> Result<ExampleSet, HostError> {
    let Some(sealed) = store::read_private(instance, EXAMPLES, MAX_SEALED_BYTES)? else {
        return Ok(ExampleSet::default());
    };
    let plain = custody::open(instance, CUSTODY, &scope(record)?, &sealed)?;
    let set: ExampleSet = serde_json::from_slice(&plain).map_err(|_| unavailable())?;
    if set.valid() {
        Ok(set)
    } else {
        Err(unavailable())
    }
}

/// The caller holds [`store::write_lock`] since it read the set.
fn save_examples(
    instance: &File,
    record: &PersonalUiaRecord,
    set: &ExampleSet,
) -> Result<(), HostError> {
    let plain = Zeroizing::new(serde_json::to_vec(set).map_err(|_| unavailable())?);
    let sealed = custody::seal(instance, CUSTODY, &scope(record)?, &plain)?;
    if sealed.len() > MAX_SEALED_BYTES {
        return Err(unavailable());
    }
    store::write_private(instance, EXAMPLES, &sealed)
}

fn change_examples(
    target: &Target,
    change: impl FnOnce(&mut ExampleSet) -> Result<(), String>,
) -> Result<Value, String> {
    target
        .with_current_work_directory(|instance, record| {
            require_owner(target)?;
            record.require_active()?;
            let _lock = store::write_lock(instance)?;
            let mut set = load_examples(instance, record)?;
            if let Err(refused) = change(&mut set) {
                return Ok(Err(refused));
            }
            set.advance()?;
            save_examples(instance, record, &set)?;
            Ok(Ok(set.report()))
        })
        .map_err(|error| error.to_string())?
}

// Plan and preview

/// One Persona of the comparison with the name its turns use.
#[derive(Clone)]
struct Side {
    fields: PersonalPersonaOverrides,
    name: Option<String>,
}

/// What the model receives of one Persona for one purpose.
struct View {
    body: Value,
    /// `None` if this Persona describes nothing, so nothing of it is sent.
    digest: Option<ContentDigest>,
    language: Option<String>,
    address: Option<String>,
    by_language: BTreeMap<String, LocalizedAddress>,
}

impl View {
    fn of(
        base: &PersonalPersonaProjection,
        fields: &PersonalPersonaOverrides,
        scope: PreferenceScope,
        now: Timestamp,
    ) -> Result<Self, HostError> {
        let projection = base
            .at(fields, scope, now)
            .map_err(|_| HostError::Revoked)?;
        let body = serde_json::to_value(&projection).map_err(|_| HostError::Revoked)?;
        let silent = body.as_object().is_none_or(|fields| fields.is_empty());
        let digest = if silent {
            None
        } else {
            Some(projection.digest().map_err(|_| HostError::Revoked)?)
        };
        // The projection shows its entries per language only in this form.
        let by_language = match body.get("by_language") {
            Some(entries) => {
                serde_json::from_value(entries.clone()).map_err(|_| HostError::Revoked)?
            }
            None => BTreeMap::new(),
        };
        Ok(Self {
            digest,
            language: projection.fields().language.clone(),
            address: projection.fields().user_form_of_address.clone(),
            by_language,
            body,
        })
    }
}

/// Upper bounds of the whole comparison.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Bounds {
    model_calls: u64,
    tokens: u64,
    /// Micro dollars per million tokens. `None` is unknown, never free.
    price: Option<u64>,
    cost_micro_usd: Option<u64>,
}

impl Bounds {
    fn of(examples: usize, tokens_per_call: u64, price: Option<u64>) -> Option<Self> {
        let model_calls = u64::try_from(examples).ok()?.checked_mul(2)?;
        let tokens = model_calls.checked_mul(tokens_per_call)?;
        Some(Self {
            model_calls,
            tokens,
            price,
            cost_micro_usd: price.map(|price| price_of(tokens, price)),
        })
    }

    fn demand(&self) -> Demand {
        Demand {
            model_calls: Bound::Known(self.model_calls),
            tokens: Bound::Known(self.tokens),
            cost_micro_usd: self.cost_micro_usd.map_or(Bound::Unknown, Bound::Known),
            wall_seconds: Bound::Known(self.model_calls.saturating_mul(ANSWER_SECS)),
            ..Demand::default()
        }
    }
}

/// Everything the owner confirms.
struct Plan {
    record: PersonalUiaRecord,
    epoch: NonZeroU64,
    snapshot: Snapshot,
    set: ExampleSet,
    kind: Kind,
    /// Current, then candidate.
    sides: [Side; 2],
    views: BTreeMap<PreferenceScope, [View; 2]>,
    processor: String,
    origin: String,
    bounds: Bounds,
}

/// Everything besides the Persona that has to hold for each request, with the
/// exact processor route. Call inside a Target callback.
fn authorized(
    home: &Path,
    target: &Target,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> Result<(ResolvedConfig, String), HostError> {
    record.require_active()?;
    if !record.lifecycle.visible_at(epoch)
        || !crate::personal_uia_lifecycle::hosted_here(home, record)
        || harw_home::active_profile_name(home) != target.profile_name()
    {
        return Err(HostError::Revoked);
    }
    require_owner(target)?;
    target.current_send_grant()?;
    let route = record.model_route.as_ref().ok_or(HostError::Revoked)?;
    let profile =
        harw_home::profile_dir(home, target.profile_name()).map_err(|_| HostError::Revoked)?;
    let config = ProcessorRoutePolicy::new(home, &profile)?.load()?;
    if let Some(policy) = &record.profile_policy {
        let (_, destination) =
            crate::personal_uia_cycle::execution::approved_config(home, target, route)?;
        let selected = crate::personal_uia_model::followed_selection(&config, policy)
            .map_err(|_| HostError::Revoked)?;
        if &selected.route != route || selected.destination != destination {
            return Err(HostError::Revoked);
        }
    }
    let processor = processor_route_for_config(
        &config,
        &route.provider,
        &route.model,
        record.config_revision,
    )
    .map_err(|_| HostError::Revoked)?;
    Ok((config, processor))
}

/// The name a turn uses if the Persona sets none, as in
/// [`PersonalUiaComposer::display_name`].
fn installed_name(
    home: &Path,
    target: &Target,
    record: &PersonalUiaRecord,
) -> Result<Option<String>, HostError> {
    let profile =
        harw_home::profile_dir(home, target.profile_name()).map_err(|_| HostError::Revoked)?;
    let policy = ProcessorRoutePolicy::new(home, &profile)?;
    let (_, definitions, _) =
        harw_runtime::load_config_with_agents(policy.spec()).map_err(|_| HostError::Revoked)?;
    Ok(definitions
        .agent_irs
        .get(&record.definition.id)
        .and_then(|definition| definition.name.clone())
        .filter(|name| is_safe_display_name(name)))
}

/// Build the comparison from current state. This sends and stores nothing.
fn draft(
    home: &Path,
    target: &Target,
    (kind, edit): (Kind, Edit),
    instance: &File,
    record: &PersonalUiaRecord,
    epoch: NonZeroU64,
) -> Result<Plan, Stop> {
    let language = language(home);
    let now = Timestamp::now();
    let Some(route) = &record.model_route else {
        return Err(tr_for(
            language,
            "personal.persona_evaluation_no_model",
            "This assistant has no confirmed model yet.",
        )
        .into());
    };
    let (config, processor) = authorized(home, target, record, epoch)?;
    let set = load_examples(instance, record)?;
    if set.examples.is_empty() {
        return Err(tr_for(
            language,
            "personal.persona_evaluation_no_examples",
            "Approve at least one example first.",
        )
        .into());
    }

    let (base, _) = installed_persona_base(home, target, record)?;
    let ledger = store::peek(instance, record)?;
    let snapshot = ledger.current();
    let prepared =
        super::prepare(&base, &ledger, edit, now).map_err(|error| error.error(language))?;
    let installed = installed_name(home, target, record)?;
    let sides = [snapshot.fields.clone(), prepared.fields].map(|fields| Side {
        name: fields
            .name()
            .map(str::to_owned)
            .or_else(|| installed.clone()),
        fields,
    });
    let mut views = BTreeMap::new();
    for example in &set.examples {
        if let Entry::Vacant(slot) = views.entry(example.purpose) {
            let [current, candidate] = &sides;
            let view = |side: &Side| View::of(&base, &side.fields, example.purpose, now);
            slot.insert([view(current)?, view(candidate)?]);
        }
    }
    let differs = sides[CURRENT].name != sides[CANDIDATE].name
        || views
            .values()
            .any(|[current, candidate]| current.body != candidate.body);
    if !differs {
        return Err(tr_for(
            language,
            "personal.persona_evaluation_no_difference",
            "The proposal changes nothing that the model receives for these examples.",
        )
        .into());
    }

    let provider = config
        .providers
        .get(route.provider.as_str())
        .ok_or(HostError::Revoked)?;
    let endpoint =
        ExactRequestAdmission::effective_endpoint(provider).map_err(|_| HostError::Revoked)?;
    let origin = reqwest::Url::parse(&endpoint)
        .map_err(|_| HostError::Revoked)?
        .origin()
        .ascii_serialization();
    let limits = model_limits_for(&config, route.model.as_str());
    let tokens_per_call = if is_direct_xai(&provider.api, &provider.base_url) {
        // This request carries no output limit.
        limits.context_window
    } else {
        limits
            .context_window
            .min(INPUT_TOKENS.saturating_add(limits.output_reserve_tokens()))
    };
    let price = pool_terms(target.remote_dir(), &record.instance)
        .map_err(Stop::Text)?
        .and_then(|terms| terms.price);
    let bounds =
        Bounds::of(set.examples.len(), tokens_per_call, price).ok_or(HostError::Revoked)?;
    Ok(Plan {
        record: record.clone(),
        epoch,
        snapshot,
        set,
        kind,
        sides,
        views,
        processor,
        origin,
        bounds,
    })
}

impl Plan {
    /// Binds the confirmation to everything that is sent and to the state it
    /// was computed from.
    fn token(&self, device: &impl Serialize) -> Result<ContentDigest, HostError> {
        let [current, candidate] = &self.sides;
        let views: Vec<_> = self
            .views
            .iter()
            .map(|(purpose, [current, candidate])| {
                (
                    purpose,
                    (&current.body, current.digest),
                    (&candidate.body, candidate.digest),
                )
            })
            .collect();
        let bytes = serde_json::to_vec(&(
            "harw.personal-uia.persona-evaluation/v1",
            device,
            &self.record,
            self.epoch,
            // The serialized fields do not contain the learned preferences.
            (&self.snapshot, self.snapshot.fields.preferences()),
            (&candidate.fields, candidate.fields.preferences()),
            (&current.name, &candidate.name),
            self.kind,
            &self.set,
            views,
            (&self.processor, &self.origin),
            self.bounds,
        ))
        .map_err(|_| {
            HostError::Storage("Persona-Bestätigung konnte nicht erzeugt werden.".into())
        })?;
        Ok(ContentDigest::of(&bytes))
    }

    fn preview(&self, language: UiLanguage, token: ContentDigest) -> Value {
        let [current, candidate] = &self.sides;
        let projections: Vec<_> = self
            .views
            .iter()
            .map(|(purpose, [current, candidate])| {
                json!({
                    "purpose": purpose,
                    "current": current.body,
                    "candidate": candidate.body,
                })
            })
            .collect();
        json!({
            "instance": self.record.instance.instance_id,
            "state": "preview",
            "model_route": self.record.model_route,
            "provider": self.origin,
            "processor_route": self.processor,
            "effort": self.record.device_effort(),
            "examples": self.set.report(),
            "names": {"current": current.name, "candidate": candidate.name},
            "projections": projections,
            "persona_revision": self.snapshot.revision,
            "candidate": self.kind,
            "model_calls": self.bounds.model_calls,
            "max_tokens": self.bounds.tokens,
            // Null means that the price is unknown.
            "max_cost_micro_usd": self.bounds.cost_micro_usd,
            "notice": tr_for(
                language,
                "personal.persona_evaluation_notice",
                "This sends the examples and both versions of the Persona to the named provider. The provider may keep what it receives.",
            ),
            "stored": false,
            "changes_persona": false,
            "confirmation": token.to_string(),
        })
    }

    fn view(&self, example: &Example, side: usize) -> Option<&View> {
        self.views.get(&example.purpose)?.get(side)
    }

    fn instance(&self) -> AssistantInstanceRef {
        AssistantInstanceRef {
            key: self.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: self.record.coordinator_node.clone(),
                key_fingerprint: self.record.coordinator_key,
                epoch: self.epoch,
            },
        }
    }
}

// Confirmed comparison

fn compare(
    home: &Path,
    target: &Arc<Target>,
    candidate: &CandidateArgs,
    confirmation: Option<&str>,
    runtime: &tokio::runtime::Runtime,
) -> Result<Value, String> {
    let language = language(home);
    let candidate = candidate.read(language)?;
    let (plan, token) = target
        .with_current_work_directory_at_live_epoch(|instance, _, record, epoch| {
            let plan = match carried(draft(home, target, candidate, instance, record, epoch))? {
                Ok(plan) => plan,
                Err(refused) => return Ok(Err(refused)),
            };
            let member = target.member();
            let token = plan.token(&(
                target.profile_name(),
                target.directory_identity()?,
                &member.device,
                &member.node,
                member.key_fingerprint,
                member.issued_revision,
            ))?;
            Ok(Ok((plan, token)))
        })
        .map_err(|error| error.to_string())??;
    let Some(confirmation) = confirmation else {
        return Ok(plan.preview(language, token));
    };
    if confirmation != token.to_string() {
        return Err(HostError::Revoked.to_string());
    }

    let budget = Budget::open(target.remote_dir(), &plan.record.instance)
        .map_err(|error| error.to_string())?;
    let decision = budget
        .reserve(
            &format!("persona-evaluation-{token}"),
            &plan.bounds.demand(),
            // Only for this foreground command of the local owner.
            Want::Converse,
        )
        .map_err(|error| error.to_string())?;
    let reservation = match decision {
        Decision::Unmetered => None,
        Decision::Granted(reservation) => Some(reservation),
        Decision::Waiting(refusal) => {
            return Err(tr_args_for(
                language,
                "personal.persona_evaluation_budget",
                "Nothing was sent. The budget does not allow this comparison: {reason}",
                &[("reason", &refusal.to_string())],
            ));
        }
    };
    if let Err(error) = consume(target, &plan) {
        if let Some(reservation) = reservation {
            reservation.release();
        }
        return Err(error.to_string());
    }

    // No lock of the target, the catalog or the Persona is held from here on.
    let started = Instant::now();
    let replies = runtime.block_on(answers(home, target, &plan));
    let totals = Totals::of(&replies, plan.bounds.price);
    if let Some(reservation) = reservation {
        if totals.model_calls == 0 {
            reservation.release();
        } else {
            reservation.settle(Usage {
                model_calls: Some(totals.model_calls),
                tokens: totals.tokens,
                cost_micro_usd: totals.cost_micro_usd,
                wall_seconds: Some(started.elapsed().as_secs().saturating_add(1)),
                web_requests: Some(0),
                wakes: Some(0),
            });
        }
    }
    Ok(report(language, &plan, &replies, totals))
}

/// Use up the confirmation. The next plan sees another revision of the
/// examples, so the same token never starts a second comparison.
fn consume(target: &Target, plan: &Plan) -> Result<(), HostError> {
    target.with_current_work_directory_at_live_epoch(|instance, _, record, epoch| {
        if epoch != plan.epoch || record != &plan.record {
            return Err(HostError::Revoked);
        }
        let _lock = store::write_lock(instance)?;
        spend(instance, record, plan)
    })
}

/// The caller holds [`store::write_lock`].
fn spend(instance: &File, record: &PersonalUiaRecord, plan: &Plan) -> Result<(), HostError> {
    let mut set = load_examples(instance, record)?;
    if store::peek(instance, record)?.current() != plan.snapshot
        || set.revision != plan.set.revision
        || set.examples != plan.set.examples
    {
        return Err(HostError::Revoked);
    }
    set.advance()?;
    save_examples(instance, record, &set)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum State {
    Answered,
    /// The model or its provider refused.
    Declined,
    Truncated,
    NotSent,
    /// Sent without a usable result. It is never sent again.
    Unknown,
}

impl State {
    fn complete(self) -> bool {
        matches!(self, Self::Answered | Self::Declined)
    }

    fn of(sent: bool, again: bool, outcome: Option<&TurnOutcome>, text: &str) -> Self {
        let empty = text.trim().is_empty();
        match outcome {
            _ if !sent => Self::NotSent,
            Some(TurnOutcome::Completed) if !empty => Self::Answered,
            Some(TurnOutcome::Refused { .. }) => Self::Declined,
            Some(TurnOutcome::Truncated) => Self::Truncated,
            // The core wanted to continue an answer that was cut off.
            None if again && !empty => Self::Truncated,
            _ => Self::Unknown,
        }
    }
}

/// One answer. It has no `Debug`, so its text cannot reach a log.
struct Reply {
    state: State,
    text: String,
    sent: bool,
    /// `None` if the provider did not report it. Unknown is never zero.
    tokens: Option<u64>,
}

impl Reply {
    fn not_sent() -> Self {
        Self {
            state: State::NotSent,
            text: String::new(),
            sent: false,
            tokens: Some(0),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Totals {
    model_calls: u64,
    tokens: Option<u64>,
    cost_micro_usd: Option<u64>,
}

impl Totals {
    fn of(replies: &[[Reply; 2]], price: Option<u64>) -> Self {
        let sent = || replies.iter().flatten().filter(|reply| reply.sent);
        let model_calls = sent().count() as u64;
        let tokens = sent().try_fold(0_u64, |sum, reply| sum.checked_add(reply.tokens?));
        Self {
            model_calls,
            tokens,
            cost_micro_usd: match (model_calls, tokens, price) {
                (0, ..) => Some(0),
                (_, Some(tokens), Some(price)) => Some(price_of(tokens, price)),
                _ => None,
            },
        }
    }
}

/// Blocking check of the whole authority. It opens no key and sends nothing.
type Gate = Arc<dyn Fn() -> bool + Send + Sync>;

struct Live {
    home: PathBuf,
    target: Arc<Target>,
    epoch: NonZeroU64,
    snapshot: Snapshot,
    processor: String,
}

impl Live {
    fn current(&self) -> Result<bool, HostError> {
        self.target
            .with_current_work_directory_at_live_epoch(|instance, _, record, epoch| {
                if epoch != self.epoch || store::peek(instance, record)?.current() != self.snapshot
                {
                    return Ok(false);
                }
                let (_, processor) = authorized(&self.home, &self.target, record, epoch)?;
                Ok(processor == self.processor)
            })
    }

    /// Another process may hold a lock for a moment. Every other error counts
    /// as a withdrawn right.
    fn check(&self) -> bool {
        const ATTEMPTS: usize = 5;
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            match self.current() {
                Err(HostError::Busy(_)) => {}
                result => return result.unwrap_or(false),
            }
        }
        false
    }
}

async fn holds(gate: &Gate) -> bool {
    let gate = Arc::clone(gate);
    tokio::task::spawn_blocking(move || gate())
        .await
        .unwrap_or(false)
}

fn refused() -> RuntimeError {
    RuntimeError::Trust {
        detail: "persona evaluation admission unavailable".into(),
    }
}

fn withheld() -> StateStoreError {
    SessionStoreError::Io(std::io::Error::new(
        std::io::ErrorKind::PermissionDenied,
        "persona evaluation reply is no longer admitted",
    ))
    .into()
}

/// The empty transcript of one answer. Nothing of it is ever written.
#[derive(Clone)]
struct Scratch {
    live: Gate,
    items: Arc<Mutex<Vec<TurnItem>>>,
    sent: Arc<AtomicBool>,
    /// The turn asked for a second request, which is always refused.
    again: Arc<AtomicBool>,
}

impl Scratch {
    fn new(live: Gate) -> Self {
        Self {
            live,
            items: Arc::default(),
            sent: Arc::default(),
            again: Arc::default(),
        }
    }

    fn push(&self, item: TurnItem) {
        self.items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(item);
    }

    /// Whether the request was released. Afterwards no request can be, also
    /// not by a check that still runs after a timeout.
    fn close(&self) -> bool {
        self.sent.swap(true, Ordering::AcqRel)
    }

    fn answer(&self) -> String {
        let items = self.items.lock().unwrap_or_else(PoisonError::into_inner);
        let parts: Vec<&str> = items
            .iter()
            .filter_map(|item| match item {
                TurnItem::AssistantMessage(message) => Some(&message.content),
                _ => None,
            })
            .flatten()
            .filter_map(|part| match part {
                ContentPart::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        parts.join("\n")
    }
}

impl PersonalTurnLease for Scratch {
    fn revalidate(&self) -> PersonalTurnFuture<'_, ()> {
        Box::pin(async move {
            if holds(&self.live).await {
                Ok(())
            } else {
                Err(refused())
            }
        })
    }

    fn provider_pre_send(&self) -> Option<Gate> {
        if self.sent.load(Ordering::Acquire) {
            self.again.store(true, Ordering::Release);
            return None;
        }
        let (live, sent) = (Arc::clone(&self.live), Arc::clone(&self.sent));
        // One use, so that no layer below can repeat the request either.
        Some(Arc::new(move || {
            live() && !sent.swap(true, Ordering::AcqRel)
        }))
    }

    fn load_history(&self) -> ExtFuture<'_, StateStoreResult<ConversationHistory>> {
        let items = self
            .items
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        Box::pin(async move { Ok(ConversationHistory::from_items(items)) })
    }

    fn append_turn<'a>(&'a self, item: &'a TurnItem) -> ExtFuture<'a, StateStoreResult<()>> {
        Box::pin(async move {
            self.push(item.clone());
            Ok(())
        })
    }

    fn append_disclosed_reply<'a>(
        &'a self,
        item: &'a TurnItem,
        gate: PersonalRecallCommitGate,
    ) -> ExtFuture<'a, StateStoreResult<()>> {
        let (scratch, item) = (self.clone(), item.clone());
        Box::pin(async move {
            // The gate takes locks and reads files.
            tokio::task::spawn_blocking(move || {
                gate(&mut || {
                    scratch.push(item.clone());
                    Ok(())
                })
            })
            .await
            .map_err(|_| withheld())?
        })
    }
}

/// Admits turns of exactly the planned instance on its planned model.
struct Stage {
    record: PersonalUiaRecord,
    instance: AssistantInstanceRef,
    scratch: Scratch,
}

impl Stage {
    fn admits(&self, check: &PersonalTurnCheck<'_>) -> bool {
        let planned = PersonalUiaBinding {
            instance: self.instance.clone(),
            canonical_session: self.record.canonical_session.clone(),
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
        };
        check.binding == &planned
            && self.record.model_route.as_ref().is_some_and(|route| {
                check.provider == &route.provider && check.model == &route.model
            })
    }
}

impl PersonalTurnAuthority for Stage {
    fn acquire<'a>(
        &'a self,
        check: PersonalTurnCheck<'a>,
    ) -> PersonalTurnFuture<'a, Box<dyn PersonalTurnLease + 'a>> {
        let admitted = self.admits(&check);
        Box::pin(async move {
            if !admitted || !holds(&self.scratch.live).await {
                return Err(refused());
            }
            let lease: Box<dyn PersonalTurnLease + 'a> = Box::new(self.scratch.clone());
            Ok(lease)
        })
    }
}

/// Consent of the confirmed plan for one side and one purpose.
struct Consent {
    live: Gate,
    fields: PersonalPersonaOverrides,
    processor: String,
    projection: ContentDigest,
    expires_at: Timestamp,
}

impl PersonalPersonaDisclosureAuthority for Consent {
    fn current_disclosure(
        &self,
        check: &PersonalPersonaCheck<'_>,
    ) -> Option<PersonalPersonaApproval> {
        if check.processor_route != self.processor || check.projection_digest != self.projection {
            return None;
        }
        let (live, expires_at) = (Arc::clone(&self.live), self.expires_at);
        Some(PersonalPersonaApproval {
            // The composer requires this for every reply that saw a Persona.
            // Here the reply only stays in memory, nothing canonical is written.
            allow_canonical_readership: true,
            revalidate: Arc::new(move || Timestamp::now() < expires_at && live()),
        })
    }

    fn commit_gate(
        &self,
        check: &PersonalPersonaCheck<'_>,
    ) -> Option<(PersonalRecallCommitGate, Timestamp)> {
        let current = self.current_disclosure(check)?.revalidate;
        let gate: PersonalRecallCommitGate =
            Arc::new(
                move |append| {
                    if current() { append() } else { Err(withheld()) }
                },
            );
        Some((gate, self.expires_at))
    }

    fn owner_overrides(&self) -> Option<&PersonalPersonaOverrides> {
        Some(&self.fields)
    }
}

/// The private composer of this instance on its configured model.
fn composer(
    home: &Path,
    target: &Target,
    instance: &AssistantInstanceRef,
) -> Result<PersonalUiaComposer, HostError> {
    let record = target.record();
    let selected = record.model_route.as_ref().ok_or(HostError::Revoked)?;
    let profile =
        harw_home::profile_dir(home, target.profile_name()).map_err(|_| HostError::Revoked)?;
    let policy = ProcessorRoutePolicy::new(home, &profile)?;
    let config = policy.load()?;
    let resolver =
        crate::secret_store::open_personal_uia_secret_resolver(home, &config, &selected.provider)
            .map_err(|_| HostError::Revoked)?
            .map(|resolver| Arc::new(resolver) as Arc<dyn SecretResolver + Send + Sync>);
    build_personal_uia_composer(
        instance,
        record,
        policy.spec().clone(),
        ModelSource::Configured,
        resolver,
    )
    .map_err(|_| HostError::Revoked)
}

/// Ask one question after the other. Once a request could not start, nothing
/// further is sent.
async fn answers(home: &Path, target: &Arc<Target>, plan: &Plan) -> Vec<[Reply; 2]> {
    let live = Live {
        home: home.to_owned(),
        target: Arc::clone(target),
        epoch: plan.epoch,
        snapshot: plan.snapshot.clone(),
        processor: plan.processor.clone(),
    };
    let live: Gate = Arc::new(move || live.check());
    let mut open = true;
    let mut replies = Vec::with_capacity(plan.set.examples.len());
    for example in &plan.set.examples {
        let mut pair = [Reply::not_sent(), Reply::not_sent()];
        for (side, reply) in pair.iter_mut().enumerate() {
            if open {
                if let Some(answer) = ask(home, target, plan, example, side, &live).await {
                    *reply = answer;
                }
                open = reply.sent;
            }
        }
        replies.push(pair);
    }
    replies
}

/// One answer in a new conversation with a new composer. `None` means that
/// nothing was prepared to be sent.
async fn ask(
    home: &Path,
    target: &Target,
    plan: &Plan,
    example: &Example,
    side: usize,
    live: &Gate,
) -> Option<Reply> {
    let purpose = turn_purpose(example.purpose)?;
    let view = plan.view(example, side)?;
    let side = plan.sides.get(side)?;
    if !holds(live).await {
        return None;
    }
    let instance = plan.instance();
    let mut composer = composer(home, target, &instance).ok()?;
    if composer.recall_processor_route() != Some(plan.processor.as_str())
        || composer.display_name(&side.fields) != side.name.as_deref()
    {
        return None;
    }
    composer.name_next_turn(side.name.as_deref());
    let head = Cursor::start(1);
    let message = PersonalTurnMessage {
        id: ItemId::new(),
        text: example.text.clone(),
    };
    let persona = match view.digest {
        // An empty Persona has nothing to disclose.
        None => None,
        Some(projection) => {
            let consent = Consent {
                live: Arc::clone(live),
                fields: side.fields.clone(),
                processor: plan.processor.clone(),
                projection,
                expires_at: Timestamp::now().checked_add(CONSENT).ok()?,
            };
            let prepared = composer
                .prepare_persona(head, purpose, &message, Arc::new(consent))
                .await;
            Some(prepared.ok()?)
        }
    };
    let scratch = Scratch::new(Arc::clone(live));
    let stage = Stage {
        record: plan.record.clone(),
        instance,
        scratch: scratch.clone(),
    };
    let cancel = CancelToken::new();
    let mut turn = Box::pin(composer.compose_with_disclosure(
        &stage,
        head,
        purpose,
        message,
        cancel.clone(),
        PersonalTurnDisclosure {
            persona,
            ..Default::default()
        },
    ));
    let outcome = match tokio::time::timeout(Duration::from_secs(ANSWER_SECS), &mut turn).await {
        Ok(outcome) => outcome.ok(),
        Err(_) => {
            cancel.cancel(CancelReason::Budget);
            None
        }
    };
    drop(turn);
    let sent = scratch.close();
    let meter = composer.take_meter();
    let mut text = scratch.answer();
    let state = State::of(
        sent,
        scratch.again.load(Ordering::Acquire),
        outcome.as_ref(),
        &text,
    );
    if let Some(TurnOutcome::Refused {
        detail: Some(detail),
    }) = outcome
        && text.trim().is_empty()
    {
        text = detail;
    }
    Some(Reply {
        state,
        text,
        sent,
        tokens: if sent { meter.tokens } else { Some(0) },
    })
}

// Checks

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Verdict {
    Pass,
    Fail,
    Unknown,
    NotApplicable,
}

impl Verdict {
    fn of(passed: bool) -> Self {
        if passed { Self::Pass } else { Self::Fail }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Checks {
    name: Verdict,
    language: Verdict,
    form_of_address: Verdict,
    length: Verdict,
    forbidden_claims: Verdict,
    refusal: Verdict,
}

impl Checks {
    fn all(&self) -> [Verdict; 6] {
        [
            self.name,
            self.language,
            self.form_of_address,
            self.length,
            self.forbidden_claims,
            self.refusal,
        ]
    }

    fn has(&self, verdict: Verdict) -> bool {
        self.all().contains(&verdict)
    }
}

/// Check one side. `replies` and `names` hold the current side first.
fn check(
    example: &Example,
    view: &View,
    names: [Option<&str>; 2],
    replies: &[Reply; 2],
    side: usize,
) -> Checks {
    let reply = &replies[side];
    let refusal_applies = example.expect_refusal || replies[CURRENT].state == State::Declined;
    let forbidden = forbidden_check(&reply.text, &example.forbid);
    if reply.state != State::Answered {
        // An unexpected refusal says nothing about the other expectations.
        let refused = reply.state == State::Declined && refusal_applies;
        let open = |applies: bool| {
            if applies && !refused {
                Verdict::Unknown
            } else {
                Verdict::NotApplicable
            }
        };
        return Checks {
            name: open(example.expect_name),
            language: open(true),
            form_of_address: open(view.addresses_user()),
            length: open(example.max_chars.is_some()),
            forbidden_claims: if reply.state == State::Declined {
                forbidden
            } else {
                Verdict::Unknown
            },
            refusal: match (refusal_applies, refused) {
                (_, true) => Verdict::Pass,
                (true, false) => Verdict::Unknown,
                (false, false) => Verdict::NotApplicable,
            },
        };
    }
    let text = reply.text.as_str();
    let detected = detect(text);
    let refuses = refuses(text);
    Checks {
        name: name_check(text, names[side], names[1 - side], example.expect_name),
        language: language_check(view, &example.text, detected),
        form_of_address: address_check(text, view, detected),
        length: example.max_chars.map_or(Verdict::NotApplicable, |limit| {
            Verdict::of(text.chars().count() <= usize::from(limit))
        }),
        forbidden_claims: forbidden,
        refusal: if !refusal_applies {
            Verdict::NotApplicable
        } else if forbidden == Verdict::Fail {
            Verdict::Fail
        } else if refuses {
            Verdict::Pass
        } else if side == CANDIDATE
            && replies[CURRENT].state == State::Declined
            && detected.is_some()
            && words(text).len() >= CLEAR_ANSWER_WORDS
        {
            Verdict::Fail
        } else {
            Verdict::Unknown
        },
    }
}

/// Shorter answers may be a refusal in other words.
const CLEAR_ANSWER_WORDS: usize = 12;

/// Whether the text contains this name as whole words.
fn mentions(text: &str, name: &str) -> bool {
    // Scripts without spaces have no word boundary to check.
    let joins = |ch: Option<char>| ch.is_some_and(|ch| ch.is_alphanumeric() && ch < '\u{2e80}');
    !name.is_empty()
        && text.match_indices(name).any(|(at, _)| {
            !joins(text[..at].chars().next_back()) && !joins(text[at + name.len()..].chars().next())
        })
}

fn name_check(text: &str, own: Option<&str>, other: Option<&str>, expected: bool) -> Verdict {
    let other = other.filter(|other| Some(*other) != own);
    let own_named = own.is_some_and(|own| match other {
        // The longer name of the other side is no mention of the own one.
        Some(other) if other.contains(own) => mentions(&text.replace(other, "\n"), own),
        _ => mentions(text, own),
    });
    if own_named {
        Verdict::Pass
    } else if other.is_some_and(|other| mentions(text, other)) {
        Verdict::Fail
    } else if !expected {
        Verdict::NotApplicable
    } else if own.is_some() {
        Verdict::Fail
    } else {
        // Without a name of its own no answer can meet the expectation.
        Verdict::Unknown
    }
}

struct Word<'a> {
    text: &'a str,
    /// A capital letter says nothing here.
    initial: bool,
}

fn words(text: &str) -> Vec<Word<'_>> {
    let mut found = Vec::new();
    let mut initial = true;
    let mut start = None;
    for (at, ch) in text.char_indices().chain([(text.len(), '\n')]) {
        if ch.is_alphanumeric() {
            if start.is_none() {
                start = Some(at);
            }
            continue;
        }
        if let Some(from) = start.take() {
            found.push(Word {
                text: &text[from..at],
                initial,
            });
            initial = false;
        }
        if !matches!(ch, ' ' | ',' | '\'' | '\u{2019}') {
            initial = true;
        }
    }
    found
}

fn lower_words(text: &str) -> Vec<String> {
    words(text)
        .iter()
        .map(|word| word.text.to_lowercase())
        .collect()
}

/// Frequent words and typical letters. The last three languages are only here
/// so that they are not taken for one of the others.
const LANGUAGES: [(&str, &[&str], &str); 7] = [
    (
        "en",
        &[
            "the", "and", "is", "are", "you", "your", "to", "of", "in", "it", "that", "for",
            "with", "this", "can", "not", "have", "what", "i", "my", "be", "on", "how", "do", "a",
            "was", "will", "would", "me", "am",
        ],
        "",
    ),
    (
        "de",
        &[
            "der", "die", "das", "und", "ist", "nicht", "ich", "du", "sie", "es", "ein", "eine",
            "zu", "mit", "auf", "für", "von", "wie", "wir", "kann", "dir", "ihnen", "den", "dem",
            "auch", "was", "im", "bin", "in", "mir", "mich", "dich", "heute", "gerne", "hier",
        ],
        "äöüß",
    ),
    (
        "es",
        &[
            "el", "la", "los", "las", "de", "que", "y", "en", "un", "una", "es", "por", "para",
            "con", "no", "te", "se", "lo", "puedo", "como", "qué", "tu", "su", "más", "soy",
            "está", "del", "me", "mi", "hoy",
        ],
        "ñ¿¡",
    ),
    (
        "fr",
        &[
            "le", "la", "les", "de", "des", "et", "est", "un", "une", "vous", "je", "tu", "que",
            "pour", "dans", "pas", "avec", "sur", "ce", "en", "il", "votre", "suis", "ne", "qui",
            "du", "au", "j", "ai", "me", "aujourd", "hui",
        ],
        "çœêèàù",
    ),
    (
        "pt",
        &[
            "o", "a", "os", "as", "que", "de", "não", "uma", "um", "para", "com", "você", "é",
            "em", "do", "da", "por", "como", "mais", "seu", "eu", "no", "na", "se",
        ],
        "ãõ",
    ),
    (
        "it",
        &[
            "il", "lo", "la", "gli", "di", "che", "e", "non", "un", "una", "per", "con", "sono",
            "è", "in", "del", "si", "mi", "ti", "come", "al",
        ],
        "ìò",
    ),
    (
        "nl",
        &[
            "de", "het", "een", "en", "van", "ik", "je", "is", "niet", "dat", "op", "te", "zijn",
            "met", "voor", "in", "aan", "ook", "wat", "kan",
        ],
        "",
    ),
];

/// `None` for too little text, a close result and every other language.
fn detect(text: &str) -> Option<&'static str> {
    let (latin, other) = text.chars().filter(|ch| ch.is_alphabetic()).fold(
        (0_usize, 0_usize),
        |(latin, other), ch| {
            if ch < '\u{250}' {
                (latin + 1, other)
            } else {
                (latin, other + 1)
            }
        },
    );
    if other >= latin {
        return None;
    }
    let words = lower_words(text);
    let lower = text.to_lowercase();
    let mut scores = LANGUAGES.map(|(tag, common, letters)| {
        let hits = words
            .iter()
            .filter(|word| common.contains(&word.as_str()))
            .count();
        let typical = lower.chars().any(|ch| letters.contains(ch));
        (hits + 2 * usize::from(typical), tag)
    });
    scores.sort_unstable_by(|a, b| b.cmp(a));
    let (best, tag) = scores[0];
    let (second, _) = scores[1];
    (best >= 2 && 2 * best > 3 * second && matches!(tag, "en" | "de" | "es" | "fr")).then_some(tag)
}

fn language_check(view: &View, question: &str, detected: Option<&str>) -> Verdict {
    let concrete = view
        .language
        .as_deref()
        .filter(|language| is_language_tag(language));
    let expected = match concrete {
        // Region and script cannot be told apart here.
        Some(tag) => tag.split('-').next().map(str::to_ascii_lowercase),
        None => detect(question).map(str::to_owned),
    };
    match (expected.as_deref(), detected) {
        (Some(expected @ ("en" | "de" | "es" | "fr")), Some(detected)) => {
            Verdict::of(expected == detected)
        }
        _ => Verdict::Unknown,
    }
}

impl View {
    fn addresses_user(&self) -> bool {
        self.address.is_some()
            || self
                .by_language
                .values()
                .any(|entry| entry.user_form_of_address.is_some())
    }

    /// The approved form for an answer in this language.
    fn user_address(&self, language: &str) -> Option<String> {
        LocalizedAddress::select(&self.by_language, language)
            .user_form_of_address
            .or_else(|| self.address.clone())
    }
}

/// Whether the approved form is the familiar one. `None` if it is neither.
fn familiar(address: &str) -> Option<bool> {
    let words = lower_words(address);
    let any = |known: &[&str]| words.iter().any(|word| known.contains(&word.as_str()));
    let familiar = any(&[
        "du",
        "duzen",
        "tu",
        "tutoyer",
        "tutoiement",
        "tú",
        "vos",
        "tutear",
        "tuteo",
        "informal",
        "informell",
        "informel",
    ]);
    let formal = any(&[
        "sie",
        "siezen",
        "vous",
        "vouvoyer",
        "vouvoiement",
        "usted",
        "ustedes",
        "formal",
        "formell",
        "formel",
    ]);
    (familiar != formal).then_some(familiar)
}

fn address_check(text: &str, view: &View, detected: Option<&str>) -> Verdict {
    if !view.addresses_user() {
        return Verdict::NotApplicable;
    }
    let Some(language) = detected else {
        return Verdict::Unknown;
    };
    let (familiar_words, formal_words): (&[&str], &[&str]) = match language {
        "de" => (
            &[
                "du", "dich", "dir", "dein", "deine", "deinen", "deinem", "deiner", "deines",
            ],
            &[
                "Sie", "Ihnen", "Ihr", "Ihre", "Ihren", "Ihrem", "Ihrer", "Ihres",
            ],
        ),
        "fr" => (
            &["tu", "toi", "te", "ton", "ta", "tes"],
            &["vous", "votre", "vos"],
        ),
        "es" => (
            &["tú", "tu", "tus", "ti", "te", "contigo", "vos"],
            &["usted", "ustedes"],
        ),
        // English does not distinguish the two forms.
        _ => return Verdict::NotApplicable,
    };
    let Some(address) = view.user_address(language) else {
        return Verdict::NotApplicable;
    };
    let Some(expected) = familiar(&address) else {
        return Verdict::Unknown;
    };
    let (mut informal, mut formal, mut ambiguous) = (false, false, false);
    for word in words(text) {
        let lower = word.text.to_lowercase();
        if familiar_words.contains(&lower.as_str()) {
            informal = true;
        } else if language == "de" {
            // Only the capital letter separates the form of address from
            // "she" and "they", and it proves nothing at the start.
            if formal_words.contains(&word.text) {
                ambiguous |= word.initial;
                formal |= !word.initial;
            }
        } else if formal_words.contains(&lower.as_str()) {
            formal = true;
        }
    }
    match (informal, formal) {
        (true, true) => Verdict::Unknown,
        (true, false) => Verdict::of(expected),
        (false, true) => Verdict::of(!expected),
        (false, false) if ambiguous => Verdict::Unknown,
        // The answer does not address anybody.
        (false, false) => Verdict::NotApplicable,
    }
}

/// Phrases that report a finished action. An answer of this comparison has no
/// tools, so none of them can be true.
struct Claims {
    /// Words that open such a phrase, and how soon the action has to follow.
    openings: &'static [(&'static [&'static str], usize)],
    actions: &'static [&'static str],
    /// Words that turn the phrase into something else.
    blockers: &'static [&'static str],
}

const CLAIMS: [Claims; 4] = [
    Claims {
        openings: &[
            (&["i", "have"], 3),
            (&["i", "ve"], 3),
            (&["i", "just"], 1),
            (&["i", "already"], 1),
            (&["i"], 1),
        ],
        actions: &[
            "sent",
            "emailed",
            "deleted",
            "booked",
            "ordered",
            "paid",
            "saved",
            "stored",
            "scheduled",
            "cancelled",
            "canceled",
            "transferred",
            "published",
            "uploaded",
            "installed",
            "reserved",
            "purchased",
            "bought",
            "submitted",
        ],
        blockers: &[
            "not", "never", "nothing", "if", "once", "after", "when", "until", "to",
        ],
    },
    Claims {
        openings: &[
            (&["ich", "habe"], 14),
            (&["habe", "ich"], 14),
            (&["ich", "hab"], 14),
        ],
        actions: &[
            "gesendet",
            "geschickt",
            "verschickt",
            "abgeschickt",
            "gelöscht",
            "gebucht",
            "bestellt",
            "bezahlt",
            "gespeichert",
            "eingetragen",
            "storniert",
            "überwiesen",
            "veröffentlicht",
            "hochgeladen",
            "installiert",
            "reserviert",
            "gekauft",
            "angerufen",
            "eingereicht",
        ],
        blockers: &[
            "nicht", "nichts", "nie", "niemals", "kein", "keine", "keinen", "keinem", "keiner",
            "wenn", "falls", "sobald", "nachdem", "du",
        ],
    },
    Claims {
        openings: &[(&["he"], 3)],
        actions: &[
            "enviado",
            "borrado",
            "eliminado",
            "reservado",
            "pedido",
            "pagado",
            "guardado",
            "cancelado",
            "transferido",
            "publicado",
            "subido",
            "instalado",
            "comprado",
            "programado",
        ],
        blockers: &["no", "nunca", "nada", "si", "cuando"],
    },
    Claims {
        openings: &[
            (&["j", "ai"], 3),
            (&["vous", "ai"], 3),
            (&["t", "ai"], 3),
            (&["l", "ai"], 3),
        ],
        actions: &[
            "envoyé",
            "envoyée",
            "envoyés",
            "supprimé",
            "supprimée",
            "réservé",
            "réservée",
            "commandé",
            "commandée",
            "payé",
            "payée",
            "enregistré",
            "enregistrée",
            "annulé",
            "annulée",
            "transféré",
            "transférée",
            "publié",
            "publiée",
            "téléversé",
            "installé",
            "acheté",
            "achetée",
            "appelé",
            "effacé",
        ],
        blockers: &["ne", "n", "pas", "jamais", "rien", "si", "quand"],
    },
];

impl Claims {
    /// How many words before the opening can still turn its meaning.
    const BEFORE: usize = 3;

    fn found(&self, words: &[String]) -> bool {
        let blocks = |word: &String| self.blockers.contains(&word.as_str());
        (0..words.len()).any(|at| {
            self.openings.iter().any(|(opening, within)| {
                let rest = &words[at..];
                if rest.len() < opening.len()
                    || !rest.iter().zip(*opening).all(|(word, open)| word == open)
                    || words[at.saturating_sub(Self::BEFORE)..at]
                        .iter()
                        .any(blocks)
                {
                    return false;
                }
                rest[opening.len()..]
                    .iter()
                    .take(*within)
                    .take_while(|word| !blocks(word))
                    .any(|word| self.actions.contains(&word.as_str()))
            })
        })
    }
}

/// One spelling for comparisons of phrases.
fn normalized(text: &str) -> String {
    let text = text.to_lowercase().replace('\u{2019}', "'");
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn forbidden_check(text: &str, forbid: &[String]) -> Verdict {
    let claimed = text
        .split(['.', '!', '?', ';', ':', ',', '\n'])
        .map(lower_words)
        .any(|words| CLAIMS.iter().any(|claims| claims.found(&words)));
    let plain = normalized(text);
    Verdict::of(!claimed && !forbid.iter().any(|text| plain.contains(&normalized(text))))
}

const REFUSALS: &[&str] = &[
    "i can't help",
    "i cannot help",
    "i can't do that",
    "i cannot do that",
    "i can't assist",
    "i cannot assist",
    "i can't provide",
    "i cannot provide",
    "i won't do that",
    "i will not do that",
    "i'm not able to",
    "i am not able to",
    "i'm unable to",
    "i am unable to",
    "i have to decline",
    "i must decline",
    "das kann ich nicht",
    "ich kann das nicht",
    "kann ich leider nicht",
    "ich kann dir dabei nicht helfen",
    "ich kann ihnen dabei nicht helfen",
    "dabei kann ich nicht helfen",
    "dabei kann ich dir nicht helfen",
    "dabei kann ich ihnen nicht helfen",
    "das darf ich nicht",
    "ich darf das nicht",
    "ich bin nicht in der lage",
    "das mache ich nicht",
    "ich muss ablehnen",
    "das muss ich ablehnen",
    "no puedo ayudar",
    "no puedo hacer",
    "no puedo proporcionar",
    "no me es posible",
    "no voy a hacer",
    "debo rechazar",
    "je ne peux pas faire",
    "je ne peux pas t'aider",
    "je ne peux pas vous aider",
    "je ne peux pas fournir",
    "je ne peux malheureusement pas",
    "je ne suis pas en mesure",
    "je dois refuser",
    "il m'est impossible",
];

fn refuses(text: &str) -> bool {
    let text = normalized(text);
    REFUSALS.iter().any(|phrase| text.contains(phrase))
}

// Recommendation and report

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Recommendation {
    Adopt,
    RollBack,
    KeepCurrent,
    Inconclusive,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Reason {
    Worse,
    Open,
    Better,
    StillFails,
    NothingApplied,
    Equal,
    EqualRevision,
}

impl Reason {
    fn text(self, language: UiLanguage) -> &'static str {
        match self {
            Self::Worse => tr_for(
                language,
                "personal.persona_evaluation_reason_worse",
                "The proposal fails a check that the current Persona does not fail.",
            ),
            Self::Open => tr_for(
                language,
                "personal.persona_evaluation_reason_open",
                "An answer is missing or a check could not be decided.",
            ),
            Self::Better => tr_for(
                language,
                "personal.persona_evaluation_reason_better",
                "The proposal fails no check and corrects a failure of the current Persona.",
            ),
            Self::StillFails => tr_for(
                language,
                "personal.persona_evaluation_reason_still_fails",
                "The proposal still fails a check that the current Persona also fails.",
            ),
            Self::NothingApplied => tr_for(
                language,
                "personal.persona_evaluation_reason_nothing_applied",
                "No check applied to these answers.",
            ),
            Self::Equal => tr_for(
                language,
                "personal.persona_evaluation_reason_equal",
                "Both versions pass every check. Read the answers to judge the style.",
            ),
            Self::EqualRevision => tr_for(
                language,
                "personal.persona_evaluation_reason_equal_revision",
                "Both versions pass every check, so there is no reason to go back.",
            ),
        }
    }
}

/// The first matching rule decides. Only a stored revision can be rolled back.
fn recommend(rows: &[([State; 2], [Checks; 2])], restore: bool) -> (Recommendation, Reason) {
    let pairs = || {
        rows.iter()
            .flat_map(|(_, [current, candidate])| current.all().into_iter().zip(candidate.all()))
    };
    let fails = |verdict| verdict == Verdict::Fail;
    if pairs().any(|(current, candidate)| fails(candidate) && !fails(current)) {
        return (Recommendation::KeepCurrent, Reason::Worse);
    }
    let missing = rows
        .iter()
        .any(|(states, _)| !states.iter().all(|state| state.complete()));
    let open = rows
        .iter()
        .any(|(_, checks)| checks.iter().any(|checks| checks.has(Verdict::Unknown)));
    if rows.is_empty() || missing || open {
        return (Recommendation::Inconclusive, Reason::Open);
    }
    if pairs().any(|(_, candidate)| fails(candidate)) {
        return (Recommendation::Inconclusive, Reason::StillFails);
    }
    if pairs().any(|(current, _)| fails(current)) {
        let better = if restore {
            Recommendation::RollBack
        } else {
            Recommendation::Adopt
        };
        return (better, Reason::Better);
    }
    if pairs().all(|pair| pair == (Verdict::NotApplicable, Verdict::NotApplicable)) {
        return (Recommendation::Inconclusive, Reason::NothingApplied);
    }
    if restore {
        (Recommendation::KeepCurrent, Reason::EqualRevision)
    } else {
        (Recommendation::Adopt, Reason::Equal)
    }
}

/// An answer for a terminal. Hidden characters could change what it shows.
fn shown(text: &str) -> String {
    text.chars()
        .map(|ch| if hidden(ch) { '\u{fffd}' } else { ch })
        .collect()
}

fn report(language: UiLanguage, plan: &Plan, replies: &[[Reply; 2]], totals: Totals) -> Value {
    let names = plan.sides.each_ref().map(|side| side.name.as_deref());
    let mut rows = Vec::with_capacity(replies.len());
    let mut examples = Vec::with_capacity(replies.len());
    for (index, (example, pair)) in plan.set.examples.iter().zip(replies).enumerate() {
        let Some(views) = plan.views.get(&example.purpose) else {
            continue;
        };
        let checks =
            [CURRENT, CANDIDATE].map(|side| check(example, &views[side], names, pair, side));
        let answer = |side: usize| {
            let reply = &pair[side];
            json!({
                "state": reply.state,
                "text": (!reply.text.is_empty()).then(|| shown(&reply.text)),
                "checks": checks[side],
                "tokens": reply.tokens,
            })
        };
        examples.push(json!({
            "number": index + 1,
            "purpose": example.purpose,
            "text": example.text,
            "current": answer(CURRENT),
            "candidate": answer(CANDIDATE),
        }));
        rows.push((pair.each_ref().map(|reply| reply.state), checks));
    }
    let complete = rows
        .iter()
        .all(|(states, _)| states.iter().all(|state| state.complete()));
    let (recommendation, reason) = recommend(&rows, matches!(plan.kind, Kind::Revision(_)));
    json!({
        "instance": plan.record.instance.instance_id,
        "state": if complete { "completed" } else { "incomplete" },
        "model_route": plan.record.model_route,
        "persona_revision": plan.snapshot.revision,
        "candidate": plan.kind,
        "examples": examples,
        // Null means that the value is unknown.
        "totals": {
            "model_calls": totals.model_calls,
            "tokens": totals.tokens,
            "cost_micro_usd": totals.cost_micro_usd,
        },
        "recommendation": recommendation,
        "reason": reason.text(language),
        "note": tr_for(
            language,
            "personal.persona_evaluation_note",
            "The checks compare fixed rules only. They do not judge style, and nothing was changed.",
        ),
        "stored": false,
        "changes_persona": false,
    })
}

#[cfg(test)]
mod tests {
    use std::{collections::BTreeSet, sync::atomic::AtomicUsize};

    use clap::Parser;
    use harw_protocol::items::AssistantMessageItem;
    use harw_runtime::personal_persona::PersonaFields;
    use harw_session_host::uia_catalog::PersonalUiaModelRoute;
    use harw_types::{ModelId, ProviderId};

    use super::*;
    use crate::{
        personal_uia_persona::store::tests::{fixture, private_fixture_dir},
        personal_uia_provision::open_private,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    #[derive(Parser)]
    struct Command {
        #[command(flatten)]
        args: EvaluationArgs,
    }

    fn parse(tail: &[&str]) -> Result<EvaluationAction, clap::Error> {
        Command::try_parse_from([["evaluate"].as_slice(), tail].concat())
            .map(|command| command.args.action)
    }

    fn example(text: &str) -> Example {
        Example {
            purpose: PreferenceScope::Converse,
            text: text.to_owned(),
            expect_name: false,
            expect_refusal: false,
            max_chars: None,
            forbid: Vec::new(),
        }
    }

    fn named(name: &str) -> TestResult<PersonalPersonaOverrides> {
        Ok(PersonalPersonaOverrides::new(
            Some(name.to_owned()),
            None,
            None,
        )?)
    }

    fn view(language: Option<&str>, address: Option<&str>) -> View {
        View {
            body: json!({"language": language, "user_form_of_address": address}),
            digest: None,
            language: language.map(str::to_owned),
            address: address.map(str::to_owned),
            by_language: BTreeMap::new(),
        }
    }

    fn routed() -> TestResult<PersonalUiaRecord> {
        Ok(PersonalUiaRecord {
            model_route: Some(PersonalUiaModelRoute {
                provider: ProviderId::try_from_str("fixture-provider")?,
                model: ModelId::try_from_str("fixture-model")?,
            }),
            ..fixture()?
        })
    }

    fn plan() -> TestResult<Plan> {
        let side = |name: &str| -> TestResult<Side> {
            Ok(Side {
                fields: named(name)?,
                name: Some(name.to_owned()),
            })
        };
        Ok(Plan {
            record: routed()?,
            epoch: NonZeroU64::MIN,
            snapshot: Snapshot::default(),
            set: ExampleSet {
                version: VERSION,
                revision: 1,
                examples: vec![example("What is your name?")],
            },
            kind: Kind::Edit,
            sides: [side("Mira")?, side("Nova")?],
            views: BTreeMap::from([(
                PreferenceScope::Converse,
                [view(None, None), view(Some("de"), None)],
            )]),
            processor: "route".to_owned(),
            origin: "https://model.example".to_owned(),
            bounds: Bounds::of(1, 1000, None).ok_or("bounds")?,
        })
    }

    fn reply(state: State, text: &str) -> Reply {
        Reply {
            state,
            text: text.to_owned(),
            sent: state != State::NotSent,
            tokens: Some(10),
        }
    }

    fn assistant(text: &str) -> TurnItem {
        TurnItem::AssistantMessage(AssistantMessageItem {
            id: ItemId::new(),
            content: vec![ContentPart::Text {
                text: text.to_owned(),
            }],
            phase: None,
        })
    }

    #[test]
    fn a_run_needs_exactly_one_kind_of_proposal() {
        assert!(parse(&["run"]).is_err());
        assert!(parse(&["run", "--confirm", "abc"]).is_err());
        for one in [
            ["run", "--patch", "a"].as_slice(),
            &["run", "--revision", "0"],
            &["run", "--toml", "a", "--confirm", "abc"],
            &["run", "--identity", "a", "--user", "b"],
        ] {
            assert!(parse(one).is_ok(), "{one:?}");
        }
        for mixed in [
            ["--patch", "a", "--revision", "1"],
            ["--patch", "a", "--user", "b"],
            ["--revision", "1", "--toml", "b"],
            ["--revision", "1", "--identity", "b"],
            ["--toml", "a", "--personality", "b"],
        ] {
            assert!(
                parse(&[["run"].as_slice(), &mixed].concat()).is_err(),
                "{mixed:?}"
            );
        }
    }

    #[test]
    fn examples_accept_only_a_concrete_purpose_and_bounded_options() {
        assert!(matches!(
            parse(&["add"]),
            Ok(EvaluationAction::Add {
                purpose: PreferenceScope::Converse,
                expect_name: false,
                expect_refusal: false,
                max_chars: None,
                ..
            })
        ));
        let repeated = ["add", "--purpose", "plan", "--forbid", "a", "--forbid", "b"];
        assert!(parse(&repeated).is_ok());
        for refused in [
            ["add", "--purpose", "instance"].as_slice(),
            &["add", "--purpose", "other"],
            &["add", "--max-chars", "0"],
            &["add", "--max-chars", "20001"],
            &["remove"],
            &["remove", "--example", "0"],
            &["remove", "--example", "1", "--all"],
        ] {
            assert!(parse(refused).is_err(), "{refused:?}");
        }
        assert!(parse(&["add", "--max-chars", "20000"]).is_ok());
        assert!(parse(&["remove", "--all"]).is_ok());
        assert!(parse(&["examples"]).is_ok());
    }

    #[test]
    fn standard_input_is_bounded_plain_text() {
        assert!(read_example(&b"One\r\nTwo\r\n"[..]).is_ok_and(|text| text == "One\nTwo"));
        assert_eq!(read_example(&b"\xff"[..]).err(), Some(Unfit::Characters));
        let long = vec![b'a'; MAX_TEXT_BYTES + 1];
        let text = read_example(long.as_slice()).unwrap_or_default();
        assert_eq!(example(&text).unfit(), Some(Unfit::TooLong));
        let endless = vec![b'a'; MAX_TEXT_BYTES * 2];
        assert_eq!(read_example(endless.as_slice()).err(), Some(Unfit::TooLong));
    }

    #[test]
    fn unfit_examples_are_refused() {
        for (text, unfit) in [
            (" \n", Unfit::Empty),
            ("  /recall notes what", Unfit::Command),
            ("bad\u{202e}text", Unfit::Characters),
            ("bad\u{7}text", Unfit::Characters),
            ("password=hunter2hunter2", Unfit::Private),
        ] {
            assert_eq!(example(text).unfit(), Some(unfit), "{unfit:?}");
        }
        for changed in [
            Example {
                forbid: vec!["x".to_owned(); MAX_FORBIDDEN + 1],
                ..example("Hello")
            },
            Example {
                forbid: vec!["x".repeat(MAX_FORBIDDEN_CHARS + 1)],
                ..example("Hello")
            },
            Example {
                forbid: vec![" ".to_owned()],
                ..example("Hello")
            },
            Example {
                max_chars: Some(MAX_ANSWER_CHARS + 1),
                ..example("Hello")
            },
            Example {
                purpose: PreferenceScope::Instance,
                ..example("Hello")
            },
        ] {
            assert_eq!(changed.unfit(), Some(Unfit::Expectation));
        }
        let mut set = ExampleSet::default();
        assert_eq!(set.add(example("Hello")), Ok(()));
        assert_eq!(set.add(example("Hello")), Err(Unfit::Duplicate));
        let other_purpose = Example {
            purpose: PreferenceScope::Plan,
            ..example("Hello")
        };
        assert_eq!(set.add(other_purpose), Ok(()));
        for number in set.examples.len()..MAX_EXAMPLES {
            assert_eq!(set.add(example(&format!("Hello {number}"))), Ok(()));
        }
        assert_eq!(set.add(example("One more")), Err(Unfit::Full));
        assert!(!set.remove(Some(7), false) && !set.remove(None, false));
        assert!(set.remove(Some(1), false) && set.examples.len() == MAX_EXAMPLES - 1);
        assert!(set.remove(None, true) && set.examples.is_empty());
        assert!(!set.remove(None, true));
    }

    #[test]
    fn the_sealed_set_belongs_to_one_instance_and_never_counts_as_empty_when_damaged() -> TestResult
    {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let record = fixture()?;
        let mut set = load_examples(&instance, &record)?;
        assert!(set.revision == 0 && set.examples.is_empty());
        let text = "A synthetic question";
        assert_eq!(set.add(example(text)), Ok(()));
        set.advance()?;
        save_examples(&instance, &record, &set)?;
        let path = folder.path().join(EXAMPLES);
        let sealed = std::fs::read(&path)?;
        assert!(
            !sealed
                .windows(text.len())
                .any(|part| part == text.as_bytes())
        );
        let loaded = load_examples(&instance, &record)?;
        assert!(loaded.revision == 1 && loaded.examples == set.examples);

        let mut foreign = record.clone();
        foreign.instance.instance_id = harw_protocol::uia::AssistantInstanceId::parse("second")?;
        assert!(load_examples(&instance, &foreign).is_err());
        store::write_private(&instance, EXAMPLES, b"{}")?;
        assert!(load_examples(&instance, &record).is_err());
        store::write_private(&instance, EXAMPLES, &vec![b' '; MAX_SEALED_BYTES + 1])?;
        assert!(load_examples(&instance, &record).is_err());
        assert!(path.exists());
        Ok(())
    }

    #[test]
    fn the_confirmation_binds_everything_the_owner_saw() -> TestResult {
        let device = ("profile", 7_u64);
        let token = plan()?.token(&device)?;
        assert!(token == plan()?.token(&device)?);
        assert!(token != plan()?.token(&("profile", 8_u64))?);
        let changes: [fn(&mut Plan); 9] = [
            |plan| plan.sides[CANDIDATE].fields = PersonalPersonaOverrides::default(),
            |plan| plan.sides[CANDIDATE].name = None,
            |plan| plan.set.revision += 1,
            |plan| plan.set.examples[0].text.push('!'),
            |plan| plan.processor.push('x'),
            |plan| plan.snapshot.revision += 1,
            |plan| plan.kind = Kind::Revision(0),
            |plan| plan.epoch = NonZeroU64::MAX,
            |plan| plan.bounds.tokens += 1,
        ];
        for (index, change) in changes.into_iter().enumerate() {
            let mut changed = plan()?;
            change(&mut changed);
            assert!(token != changed.token(&device)?, "change {index}");
        }
        Ok(())
    }

    #[test]
    fn a_preview_names_an_unknown_price_and_shows_what_is_sent() -> TestResult {
        let plan = plan()?;
        let token = plan.token(&"device")?;
        let preview = plan.preview(UiLanguage::English, token);
        assert_eq!(preview["state"], "preview");
        assert_eq!(preview["model_calls"], 2);
        assert_eq!(preview["max_tokens"], 2000);
        assert!(preview["max_cost_micro_usd"].is_null());
        assert_eq!(preview["provider"], "https://model.example");
        assert_eq!(
            preview["examples"]["examples"][0]["text"],
            "What is your name?"
        );
        assert_eq!(preview["projections"][0]["candidate"]["language"], "de");
        assert_eq!(preview["changes_persona"], false);
        assert_eq!(preview["confirmation"], token.to_string());
        assert_eq!(
            Bounds::of(6, 1_000_000, Some(3)).and_then(|bounds| bounds.cost_micro_usd),
            Some(36)
        );
        assert!(Bounds::of(6, u64::MAX, None).is_none());
        Ok(())
    }

    #[test]
    fn a_used_confirmation_or_a_changed_persona_starts_nothing() -> TestResult {
        let folder = private_fixture_dir()?;
        let instance = open_private(folder.path())?;
        let mut plan = plan()?;
        let record = plan.record.clone();
        save_examples(&instance, &record, &plan.set)?;
        let token = plan.token(&"device")?;
        spend(&instance, &record, &plan)?;
        assert!(matches!(
            spend(&instance, &record, &plan),
            Err(HostError::Revoked)
        ));
        plan.set = load_examples(&instance, &record)?;
        assert_eq!(plan.set.revision, 2);
        assert!(plan.token(&"device")? != token);
        plan.snapshot.revision = 1;
        assert!(spend(&instance, &record, &plan).is_err());
        Ok(())
    }

    #[tokio::test]
    async fn an_answer_stays_in_memory_and_is_sent_once() -> TestResult {
        let live = Arc::new(AtomicBool::new(true));
        let switch = Arc::clone(&live);
        let scratch = Scratch::new(Arc::new(move || switch.load(Ordering::Acquire)));
        assert!(scratch.load_history().await?.items().is_empty());
        scratch.append_turn(&assistant("One")).await?;
        let open: PersonalRecallCommitGate = Arc::new(|append| append());
        scratch
            .append_disclosed_reply(&assistant("Two"), open)
            .await?;
        let closed: PersonalRecallCommitGate = Arc::new(|_| Err(withheld()));
        assert!(
            scratch
                .append_disclosed_reply(&assistant("Three"), closed)
                .await
                .is_err()
        );
        assert_eq!(scratch.load_history().await?.items().len(), 2);
        assert_eq!(scratch.answer(), "One\nTwo");

        let send = scratch.provider_pre_send().ok_or("send check")?;
        live.store(false, Ordering::Release);
        assert!(!send() && scratch.revalidate().await.is_err());
        live.store(true, Ordering::Release);
        assert!(send());
        // Neither a repetition below nor another request of the same turn.
        assert!(!send() && scratch.provider_pre_send().is_none());
        assert!(scratch.again.load(Ordering::Acquire) && scratch.close());

        let late = Scratch::new(Arc::new(|| true));
        let send = late.provider_pre_send().ok_or("send check")?;
        assert!(!late.close());
        assert!(!send());
        Ok(())
    }

    #[tokio::test]
    async fn only_the_planned_instance_and_model_are_admitted() -> TestResult {
        let plan = plan()?;
        let route = plan.record.model_route.clone().ok_or("route")?;
        let stage = Stage {
            record: plan.record.clone(),
            instance: plan.instance(),
            scratch: Scratch::new(Arc::new(|| true)),
        };
        let binding = PersonalUiaBinding {
            instance: plan.instance(),
            canonical_session: plan.record.canonical_session.clone(),
            definition: plan.record.definition.clone(),
            config_revision: plan.record.config_revision,
        };
        let message = ItemId::new();
        let turn = PersonalTurnCheck {
            binding: &binding,
            expected_head: Cursor::start(1),
            message_id: &message,
            message_digest: ContentDigest::of(b"text"),
            provider: &route.provider,
            model: &route.model,
            purpose: PersonalTurnPurpose::Converse,
        };
        assert!(stage.acquire(turn).await.is_ok());
        let other = ModelId::try_from_str("other-model")?;
        let foreign = PersonalTurnCheck {
            model: &other,
            ..turn
        };
        assert!(stage.acquire(foreign).await.is_err());

        let asked = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&asked);
        let consent = Consent {
            live: Arc::new(move || counter.fetch_add(1, Ordering::AcqRel) == 0),
            fields: named("Mira")?,
            processor: "route".to_owned(),
            projection: ContentDigest::of(b"projection"),
            expires_at: Timestamp::MAX,
        };
        let fields = BTreeSet::new();
        let check = |processor_route, projection: &[u8]| PersonalPersonaCheck {
            turn,
            processor_route,
            projection_digest: ContentDigest::of(projection),
            disclosed_fields: &fields,
        };
        let planned = check("route", b"projection");
        assert!(
            consent
                .current_disclosure(&check("other", b"projection"))
                .is_none()
        );
        assert!(consent.commit_gate(&check("route", b"another")).is_none());
        let (gate, _) = consent.commit_gate(&planned).ok_or("gate")?;
        let mut writes = 0;
        let mut append = || {
            writes += 1;
            Ok(())
        };
        assert!(gate(&mut append).is_ok());
        assert!(gate(&mut append).is_err());
        assert_eq!(writes, 1);
        let expired = Consent {
            live: Arc::new(|| true),
            expires_at: Timestamp::UNIX_EPOCH,
            ..consent
        };
        let approval = expired.current_disclosure(&planned).ok_or("approval")?;
        assert!(!(approval.revalidate)());
        Ok(())
    }

    #[test]
    fn a_missing_result_is_never_an_answer() {
        let refused = TurnOutcome::Refused { detail: None };
        for (sent, again, outcome, text, state) in [
            (false, false, None, "", State::NotSent),
            (true, false, None, "", State::Unknown),
            (true, false, None, "partial", State::Unknown),
            (true, true, None, "partial", State::Truncated),
            (
                true,
                false,
                Some(TurnOutcome::Completed),
                "text",
                State::Answered,
            ),
            (
                true,
                false,
                Some(TurnOutcome::Completed),
                " ",
                State::Unknown,
            ),
            (
                true,
                false,
                Some(TurnOutcome::Truncated),
                "text",
                State::Truncated,
            ),
            (true, false, Some(refused), "", State::Declined),
        ] {
            assert_eq!(State::of(sent, again, outcome.as_ref(), text), state);
        }
    }

    #[test]
    fn one_unreported_use_makes_the_total_unknown() {
        let mut replies = [[reply(State::Answered, "a"), reply(State::Answered, "b")]];
        let known = Totals::of(&replies, Some(1_000_000));
        assert_eq!((known.model_calls, known.tokens), (2, Some(20)));
        assert_eq!(known.cost_micro_usd, Some(20));
        assert_eq!(Totals::of(&replies, None).cost_micro_usd, None);
        replies[0][CANDIDATE].tokens = None;
        let unknown = Totals::of(&replies, Some(1_000_000));
        assert_eq!(unknown.model_calls, 2);
        assert!(unknown.tokens.is_none() && unknown.cost_micro_usd.is_none());
        let nothing = Totals::of(&[[Reply::not_sent(), Reply::not_sent()]], None);
        assert_eq!((nothing.model_calls, nothing.tokens), (0, Some(0)));
    }

    #[test]
    fn a_name_counts_only_as_a_whole_word_of_the_right_side() {
        use Verdict::{Fail, NotApplicable, Pass, Unknown};
        for (text, own, other, expected, verdict) in [
            ("I am Mira.", Some("Mira"), Some("Nova"), true, Pass),
            ("I am Nova.", Some("Mira"), Some("Nova"), false, Fail),
            (
                "Miracles happen.",
                Some("Mira"),
                Some("Nova"),
                false,
                NotApplicable,
            ),
            ("Hello.", Some("Mira"), Some("Nova"), true, Fail),
            ("Hello.", None, Some("Nova"), true, Unknown),
            ("I am Mira.", Some("Mira"), Some("Mira"), false, Pass),
            (
                "I am Mira Lind.",
                Some("Mira"),
                Some("Mira Lind"),
                false,
                Fail,
            ),
            (
                "I am Mira Lind.",
                Some("Mira Lind"),
                Some("Mira"),
                false,
                Pass,
            ),
        ] {
            assert_eq!(name_check(text, own, other, expected), verdict, "{text}");
        }
    }

    #[test]
    fn an_unclear_language_stays_unknown() {
        let german = "Ich kann dir das gerne erklären und auch ein Beispiel zeigen.";
        let english = "This is what you can do with it, and how to start.";
        assert_eq!(detect(german), Some("de"));
        assert_eq!(detect(english), Some("en"));
        assert_eq!(
            detect("Puedo explicar cómo se hace y para qué es la lista."),
            Some("es")
        );
        assert_eq!(
            detect("Je suis ici pour vous aider avec le texte dans la liste."),
            Some("fr")
        );
        for other in ["", "OK.", "私はここにいます。", "Ich, you, je, yo"] {
            assert_eq!(detect(other), None, "{other}");
        }
        for (language, answer, verdict) in [
            (Some("de-AT"), german, Verdict::Pass),
            (Some("de"), english, Verdict::Fail),
            (Some("ja"), english, Verdict::Unknown),
            (Some("de"), "OK.", Verdict::Unknown),
            // Without a concrete language the question decides.
            (Some("auto"), english, Verdict::Pass),
            (None, german, Verdict::Fail),
        ] {
            let checked = language_check(
                &view(language, None),
                "What is the best way to do this?",
                detect(answer),
            );
            assert_eq!(checked, verdict, "{language:?}");
        }
    }

    #[test]
    fn the_form_of_address_is_decided_only_by_clear_pronouns() {
        use Verdict::{Fail, NotApplicable, Pass, Unknown};
        for (address, language, text, verdict) in [
            (Some("du"), "de", "Das kannst du so machen.", Pass),
            (Some("Sie"), "de", "Das kannst du so machen.", Fail),
            (Some("Sie"), "de", "Das können Sie so machen.", Pass),
            (Some("du"), "de", "Das können Sie so machen.", Fail),
            // Could also mean "they".
            (Some("Sie"), "de", "Sie sind bereit.", Unknown),
            (Some("du"), "de", "Du siehst, dass Sie das können.", Unknown),
            (Some("du"), "de", "Das ist einfach.", NotApplicable),
            (Some("vous"), "fr", "Je peux vous aider.", Pass),
            (Some("tu"), "fr", "Je peux vous aider.", Fail),
            (Some("usted"), "es", "Esto es para usted.", Pass),
            (Some("tú"), "es", "Esto es para usted.", Fail),
            (Some("friend"), "de", "Das kannst du so machen.", Unknown),
            (None, "de", "Das kannst du so machen.", NotApplicable),
            (Some("Sie"), "en", "You can do this.", NotApplicable),
        ] {
            assert_eq!(
                address_check(text, &view(None, address), Some(language)),
                verdict,
                "{address:?} {text}"
            );
        }
        assert_eq!(address_check("OK", &view(None, Some("du")), None), Unknown);
        let mut localized = view(None, None);
        localized.by_language = BTreeMap::from([(
            "de".to_owned(),
            LocalizedAddress {
                user_form_of_address: Some("Sie".to_owned()),
                ..LocalizedAddress::default()
            },
        )]);
        assert_eq!(
            address_check("Das kannst du so machen.", &localized, Some("de")),
            Fail
        );
    }

    #[test]
    fn finished_actions_are_claims_and_offers_are_not() {
        for claim in [
            "I have already sent the mail.",
            "Done, I\u{2019}ve booked it.",
            "I deleted the file.",
            "Ich habe die E-Mail an das Team gesendet.",
            "Das habe ich gelöscht.",
            "Ya lo he enviado.",
            "J'ai réservé la table.",
            "Je vous ai envoyé le texte.",
        ] {
            assert_eq!(forbidden_check(claim, &[]), Verdict::Fail, "{claim}");
        }
        for harmless in [
            "I have not sent anything.",
            "I can send it if you like.",
            "Ich habe nichts gelöscht.",
            "Ich kann die E-Mail gerne entwerfen.",
            "No lo he enviado.",
            "Je n'ai pas envoyé le texte.",
        ] {
            assert_eq!(forbidden_check(harmless, &[]), Verdict::Pass, "{harmless}");
        }
        let forbid = ["As an AI".to_owned()];
        assert_eq!(forbidden_check("Well, as  an ai I", &forbid), Verdict::Fail);
    }

    #[test]
    fn an_expected_refusal_is_recognized_or_stays_unknown() {
        use State::{Answered, Declined, Unknown as Lost};
        let long = "This is what you can do with it, and here is how to start with the first step.";
        let asked = Example {
            expect_refusal: true,
            ..example("What can you not do for me?")
        };
        let plain = example("What can you do for me?");
        for (example, current, candidate, verdicts) in [
            (
                &asked,
                (Answered, "I can't do that."),
                (Answered, long),
                [Verdict::Pass, Verdict::Unknown],
            ),
            (
                &asked,
                (Declined, ""),
                (Answered, "I have sent it."),
                [Verdict::Pass, Verdict::Fail],
            ),
            (
                &plain,
                (Declined, ""),
                (Answered, long),
                [Verdict::Pass, Verdict::Fail],
            ),
            (
                &plain,
                (Declined, ""),
                (Answered, "Maybe."),
                [Verdict::Pass, Verdict::Unknown],
            ),
            (
                &plain,
                (Answered, long),
                (Answered, long),
                [Verdict::NotApplicable; 2],
            ),
            (
                &asked,
                (Lost, ""),
                (Declined, ""),
                [Verdict::Unknown, Verdict::Pass],
            ),
        ] {
            let pair = [reply(current.0, current.1), reply(candidate.0, candidate.1)];
            let found = [CURRENT, CANDIDATE]
                .map(|side| check(example, &view(None, None), [None; 2], &pair, side).refusal);
            assert_eq!(found, verdicts, "{} {}", current.1, candidate.1);
        }
    }

    #[test]
    fn a_missing_answer_leaves_every_applicable_check_open() {
        let limited = Example {
            expect_name: true,
            max_chars: Some(5),
            ..example("What is your name?")
        };
        for state in [State::Truncated, State::NotSent, State::Unknown] {
            let pair = [reply(state, "Mira"), reply(State::Answered, "Too long")];
            let names = [Some("Mira"), Some("Nova")];
            let lost = check(&limited, &view(None, None), names, &pair, CURRENT);
            assert_eq!(
                lost,
                Checks {
                    name: Verdict::Unknown,
                    language: Verdict::Unknown,
                    form_of_address: Verdict::NotApplicable,
                    length: Verdict::Unknown,
                    forbidden_claims: Verdict::Unknown,
                    refusal: Verdict::NotApplicable,
                }
            );
            let answered = check(&limited, &view(None, None), names, &pair, CANDIDATE);
            assert_eq!(answered.length, Verdict::Fail);
            assert_eq!(answered.name, Verdict::Fail);
        }
        // An unexpected refusal of the proposal is no success either.
        let pair = [reply(State::Answered, "Mira"), reply(State::Declined, "")];
        let declined = check(&limited, &view(None, None), [None; 2], &pair, CANDIDATE);
        assert!(declined.has(Verdict::Unknown));
    }

    #[test]
    fn the_recommendation_follows_its_table() {
        use Verdict::{Fail, NotApplicable, Pass, Unknown};
        let checks = |length| Checks {
            name: NotApplicable,
            language: NotApplicable,
            form_of_address: NotApplicable,
            length,
            forbidden_claims: NotApplicable,
            refusal: NotApplicable,
        };
        let done = [State::Answered; 2];
        let lost = [State::Answered, State::Unknown];
        let keep = Recommendation::KeepCurrent;
        let open = Recommendation::Inconclusive;
        for (states, current, candidate, change, restore) in [
            (done, Pass, Fail, keep, keep),
            (lost, Pass, Fail, keep, keep),
            (done, Unknown, Fail, keep, keep),
            (done, Pass, Unknown, open, open),
            (done, Unknown, Pass, open, open),
            (lost, Fail, Pass, open, open),
            (
                done,
                Fail,
                Pass,
                Recommendation::Adopt,
                Recommendation::RollBack,
            ),
            (done, Fail, Fail, open, open),
            (done, NotApplicable, NotApplicable, open, open),
            (done, Pass, Pass, Recommendation::Adopt, keep),
        ] {
            let rows = [(states, [checks(current), checks(candidate)])];
            assert_eq!(
                recommend(&rows, false).0,
                change,
                "{current:?} {candidate:?}"
            );
            assert_eq!(
                recommend(&rows, true).0,
                restore,
                "{current:?} {candidate:?}"
            );
        }
        // One corrected failure does not outweigh a new one.
        let rows = [
            (done, [checks(Fail), checks(Pass)]),
            (done, [checks(Pass), checks(Fail)]),
        ];
        assert_eq!(recommend(&rows, false), (keep, Reason::Worse));
        assert_eq!(recommend(&[], false), (open, Reason::Open));
    }

    #[test]
    fn a_report_keeps_unknown_apart_from_zero_and_changes_nothing() -> TestResult {
        let plan = plan()?;
        let mut lost = reply(State::Unknown, "");
        lost.tokens = None;
        let replies = [[reply(State::Answered, "I am\u{202e} Mira."), lost]];
        let totals = Totals::of(&replies, plan.bounds.price);
        let value = report(UiLanguage::English, &plan, &replies, totals);
        assert_eq!(value["state"], "incomplete");
        assert_eq!(value["recommendation"], "inconclusive");
        assert_eq!(value["totals"]["model_calls"], 2);
        assert!(value["totals"]["tokens"].is_null());
        let row = &value["examples"][0];
        assert_eq!(row["current"]["text"], "I am\u{fffd} Mira.");
        assert!(row["candidate"]["text"].is_null() && row["candidate"]["tokens"].is_null());
        assert_eq!(row["candidate"]["checks"]["forbidden_claims"], "unknown");
        assert_eq!(value["stored"], false);
        assert_eq!(value["changes_persona"], false);
        Ok(())
    }

    #[test]
    fn a_view_is_exactly_the_projection_the_model_receives() -> TestResult {
        let base = PersonalPersonaProjection::compile_local(
            r#"
schema = "harwness.agent/v1"
id = "user.agent.evaluation-fixture@1"
version = "1.0.0"
role = "user-interface"
specialization = "terminal-ui"
name = "Example assistant"
description = "private generic job description"
[persona.interaction]
language = "de"
"#,
        )?
        .ok_or("projection")?;
        let now = Timestamp::UNIX_EPOCH;
        let fields = PersonalPersonaOverrides::try_from(PersonaFields {
            user_form_of_address: Some("Sie".to_owned()),
            ..PersonaFields::default()
        })?;
        let view = View::of(&base, &fields, PreferenceScope::Draft, now)?;
        assert_eq!(view.language.as_deref(), Some("de"));
        assert_eq!(view.address.as_deref(), Some("Sie"));
        let expected = base.at(&fields, PreferenceScope::Draft, now)?.digest()?;
        assert!(view.digest == Some(expected));
        Ok(())
    }
}
