//! Owner-controlled policy and read-only assessment for proactive conversation.

use std::{
    io::Read,
    path::Path,
    sync::{Arc, OnceLock},
};

use harw_config::{ConfigSaveOutcome, ConfigWriter};
use harw_fsutil::{OpenMode, ensure_private_regular, open_nofollow};
use harw_home::ResolvedHomeContext;
use harw_macros::operation;
use harw_operations::{FromRawArgs, OpContext, OpError, OpOutput};
use harw_types::{ContentDigest, IngressSurface, PermissionTier, Principal, PrincipalKind};
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use serde_json::json;

const FILE: &str = "proactive-interaction.toml";
const MAX_POLICY_BYTES: usize = 16 * 1024;
const MAX_ID_BYTES: usize = 64;
const MAX_TOPICS: usize = 32;
const MAX_CANDIDATE_AGE_SECONDS: i64 = 7 * 24 * 60 * 60;
const MIN_CONTACT_INTERVAL_SECONDS: u32 = 24 * 60 * 60;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactMode {
    #[default]
    Off,
    FollowUps,
    Personal,
}

/// This policy covers unsolicited conversation. Requested reminders and
/// task results have their own delivery policies.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ContactPolicy {
    pub mode: ContactMode,
    /// Share results of the assistant's own research without a request.
    pub research_initiative: bool,
    pub scope: Option<ContactScope>,
    pub allowed_topics: Vec<String>,
    pub muted_topics: Vec<String>,
    pub quiet_hours: Option<QuietHours>,
    pub pause_until: Option<Timestamp>,
    pub min_interval_seconds: u32,
}

impl Default for ContactPolicy {
    fn default() -> Self {
        Self {
            mode: ContactMode::Off,
            research_initiative: false,
            scope: None,
            allowed_topics: Vec::new(),
            muted_topics: Vec::new(),
            quiet_hours: None,
            pause_until: None,
            min_interval_seconds: MIN_CONTACT_INTERVAL_SECONDS,
        }
    }
}

/// Identifiers supplied by the owning profile and checked against the
/// authenticated instance binding when assessing a candidate.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContactScope {
    pub tenant: String,
    pub assistant: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct QuietHours {
    pub timezone: String,
    pub start_minute: u16,
    pub end_minute: u16,
}

impl QuietHours {
    fn timezone(&self) -> Result<TimeZone, &'static str> {
        if self.timezone.is_empty()
            || self.timezone.len() > MAX_ID_BYTES
            || self.start_minute >= 1440
            || self.end_minute >= 1440
            || self.start_minute == self.end_minute
        {
            return Err("invalid quiet hours");
        }
        TimeZone::get(&self.timezone).map_err(|_| "invalid quiet hours timezone")
    }

    fn contains(&self, now: Timestamp, timezone: TimeZone) -> bool {
        let local = now.to_zoned(timezone);
        let minute =
            u16::from(local.hour().unsigned_abs()) * 60 + u16::from(local.minute().unsigned_abs());
        if self.start_minute < self.end_minute {
            (self.start_minute..self.end_minute).contains(&minute)
        } else {
            minute >= self.start_minute || minute < self.end_minute
        }
    }
}

impl ContactPolicy {
    fn validate(&self) -> Result<Option<TimeZone>, &'static str> {
        if self
            .scope
            .as_ref()
            .is_some_and(|scope| !valid_id(&scope.tenant) || !valid_id(&scope.assistant))
            || (self.mode != ContactMode::Off
                && (self.scope.is_none() || self.allowed_topics.is_empty()))
            || self.allowed_topics.len() > MAX_TOPICS
            || self.muted_topics.len() > MAX_TOPICS
            || self
                .allowed_topics
                .iter()
                .chain(&self.muted_topics)
                .any(|topic| !valid_id(topic))
            || self.min_interval_seconds < MIN_CONTACT_INTERVAL_SECONDS
        {
            return Err("invalid proactive contact policy");
        }
        self.quiet_hours
            .as_ref()
            .map(QuietHours::timezone)
            .transpose()
    }

    /// Evaluate only. The caller has verified the owner, the instance and the
    /// evidence, and serializes any admission with policy/history updates.
    #[must_use]
    pub fn assess(
        &self,
        revision: u32,
        candidate: &ContactCandidate,
        ctx: &ContactContext<'_>,
    ) -> ContactDecision {
        use ContactDecision::*;

        if self.mode == ContactMode::Off {
            return Disabled;
        }
        if self.scope.as_ref() != Some(ctx.scope)
            || &candidate.scope != ctx.scope
            || revision != candidate.revision
            || ctx.current_definition != candidate.definition
        {
            return StaleScopeOrPolicy;
        }
        if !valid_id(&candidate.topic)
            || candidate.causal_depth > 1
            || candidate.proposed_at > ctx.now
            || candidate.not_before < candidate.proposed_at
            || candidate.expires_at <= candidate.not_before
            || candidate.expires_at.as_second() - candidate.proposed_at.as_second()
                > MAX_CANDIDATE_AGE_SECONDS
        {
            return InvalidCandidate;
        }
        if ctx.authorized_source != Some(candidate.source)
            || !ctx.source_is_low_risk
            || ctx.follows_outgoing_contact
            || !match candidate.kind {
                ContactKind::AgreedFollowUp => ctx.agreed_follow_up,
                ContactKind::PersonalConversation => self.mode == ContactMode::Personal,
                // The mode is not Off here.
                ContactKind::ResearchFinding => self.research_initiative,
            }
        {
            return SourceNotAuthorized;
        }
        if !self.allowed_topics.contains(&candidate.topic)
            || self.muted_topics.contains(&candidate.topic)
        {
            return ExcludedTopic;
        }
        if ctx.now >= candidate.expires_at {
            return Expired;
        }
        if ctx.seen_dedup_key == Some(candidate.dedup_key) {
            return Duplicate;
        }
        if ctx.unanswered {
            return Unanswered;
        }
        if self.pause_until.is_some_and(|until| ctx.now < until) {
            return Paused;
        }
        if ctx.now < candidate.not_before {
            return TooEarly;
        }
        let Ok(timezone) = self.validate() else {
            return Disabled;
        };
        if let Some((quiet_hours, timezone)) = self.quiet_hours.as_ref().zip(timezone)
            && quiet_hours.contains(ctx.now, timezone)
        {
            return QuietHours;
        }
        if ctx.last_contact_at.is_some_and(|last| {
            ctx.now.as_second() - last.as_second() < i64::from(self.min_interval_seconds)
        }) {
            return Cooldown;
        }
        Eligible
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ContactKind {
    AgreedFollowUp,
    PersonalConversation,
    ResearchFinding,
}

/// A bounded proposal carrying an evidence identifier and an exact policy
/// revision. Its fields do not grant permission to access evidence or contact.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContactCandidate {
    pub profile_binding: ContentDigest,
    pub scope: ContactScope,
    pub kind: ContactKind,
    pub source: ContentDigest,
    pub dedup_key: ContentDigest,
    pub revision: u32,
    pub definition: ContentDigest,
    pub topic: String,
    pub proposed_at: Timestamp,
    pub not_before: Timestamp,
    pub expires_at: Timestamp,
    pub causal_depth: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ContactDecision {
    Eligible,
    Disabled,
    StaleScopeOrPolicy,
    InvalidCandidate,
    SourceNotAuthorized,
    ExcludedTopic,
    Duplicate,
    Unanswered,
    Paused,
    TooEarly,
    Expired,
    QuietHours,
    Cooldown,
}

/// Current evidence and contact history supplied by the trusted caller from
/// the exact owner and instance. Silence blocks future unsolicited contact.
pub struct ContactContext<'a> {
    pub scope: &'a ContactScope,
    pub current_definition: ContentDigest,
    pub authorized_source: Option<ContentDigest>,
    pub source_is_low_risk: bool,
    pub follows_outgoing_contact: bool,
    pub agreed_follow_up: bool,
    pub seen_dedup_key: Option<ContentDigest>,
    pub unanswered: bool,
    pub last_contact_at: Option<Timestamp>,
    pub now: Timestamp,
}

#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ContactSettings {
    revision: u32,
    owner: Option<String>,
    profile_binding: Option<ContentDigest>,
    policy: ContactPolicy,
}

impl ContactSettings {
    /// Evaluate the policy of this file for its owner and profile only. The
    /// caller must independently verify current scope and evidence and serialize
    /// any future admission with policy/history updates.
    #[must_use]
    pub fn assess(
        &self,
        candidate: &ContactCandidate,
        principal: &Principal,
        ctx: &ContactContext<'_>,
    ) -> ContactDecision {
        if self.policy.mode == ContactMode::Off {
            return ContactDecision::Disabled;
        }
        if !is_profile_owner(principal)
            || self.owner.as_deref() != Some(principal.id())
            || self.profile_binding != Some(candidate.profile_binding)
        {
            return ContactDecision::StaleScopeOrPolicy;
        }
        self.policy.assess(self.revision, candidate, ctx)
    }

    #[must_use]
    pub fn revision(&self) -> u32 {
        self.revision
    }

    #[must_use]
    pub fn profile_binding(&self) -> Option<ContentDigest> {
        self.profile_binding
    }
}

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID_BYTES
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

fn is_profile_owner(principal: &Principal) -> bool {
    // The local ingress authenticates the profile's OS owner by kernel UID.
    // Its permission tier for ordinary profile writes is Operator.
    principal.kind() == PrincipalKind::Human
        && principal.tier() >= PermissionTier::Operator
        && matches!(
            principal.surface(),
            IngressSurface::Tui | IngressSurface::Cli
        )
        && principal
            .id()
            .strip_prefix("uid:")
            .is_some_and(|uid| uid.parse::<u32>().is_ok())
}

fn profile_binding(profile_dir: &Path) -> ContentDigest {
    ContentDigest::of(profile_dir.as_os_str().as_encoded_bytes())
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileDocument {
    contact: ContactSettings,
}

fn parse_settings(doc: &str, profile_dir: &Path) -> Result<ContactSettings, OpError> {
    if doc.len() > MAX_POLICY_BYTES {
        return Err(config_error());
    }
    if doc.trim().is_empty() {
        return Ok(ContactSettings::default());
    }
    let settings = toml::from_str::<ProfileDocument>(doc)
        .map_err(|_| config_error())?
        .contact;
    settings.policy.validate().map_err(|_| config_error())?;
    if settings.revision == 0
        || settings.owner.is_none()
        || settings.profile_binding != Some(profile_binding(profile_dir))
    {
        return Err(config_error());
    }
    Ok(settings)
}

/// Read the exact bound profile policy. A missing policy is Off. Invalid or
/// inaccessible policy is an error and should suppress contact.
pub fn load(profile: &ResolvedHomeContext) -> Result<ContactSettings, OpError> {
    read_profile(&profile.profile_dir)
}

fn read_profile(profile_dir: &Path) -> Result<ContactSettings, OpError> {
    let path = profile_dir.join(FILE);
    let file = match open_nofollow(&path, OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ContactSettings::default());
        }
        Err(_) => return Err(config_error()),
    };
    ensure_private_regular(&file).map_err(|_| config_error())?;
    let mut doc = String::new();
    file.take(MAX_POLICY_BYTES as u64 + 1)
        .read_to_string(&mut doc)
        .map_err(|_| config_error())?;
    parse_settings(&doc, profile_dir)
}

fn config_error() -> OpError {
    OpError::Execution("Proactive contact settings are unavailable or invalid.".to_owned())
}

fn config_conflict() -> OpError {
    OpError::Execution("Proactive contact settings changed. Reload them before saving.".to_owned())
}

fn save(
    profile_dir: &Path,
    owner: &str,
    expected_revision: u32,
    policy: ContactPolicy,
) -> Result<(ContactSettings, ConfigSaveOutcome), OpError> {
    let path = profile_dir.join(FILE);
    read_profile(profile_dir)?;
    let mut writer = ConfigWriter::open_locked(&path).map_err(|_| config_error())?;
    let current = parse_settings(&writer.document(), profile_dir)?;
    if current.revision != expected_revision
        || current
            .owner
            .as_deref()
            .is_some_and(|current| current != owner)
    {
        return Err(config_conflict());
    }
    policy
        .validate()
        .map_err(|message| OpError::InvalidArguments(message.to_owned()))?;
    let next = ContactSettings {
        revision: current.revision.checked_add(1).ok_or_else(config_error)?,
        owner: Some(owner.to_owned()),
        profile_binding: Some(profile_binding(profile_dir)),
        policy,
    };
    let data = toml::to_string(&next).map_err(|_| config_error())?;
    let doc: toml_edit::DocumentMut = data.parse().map_err(|_| config_error())?;
    writer
        .set_value("contact", doc.into_item())
        .map_err(|_| config_error())?;
    parse_settings(&writer.document(), profile_dir)?;
    let outcome = writer.save_with_outcome().map_err(|_| config_error())?;
    Ok((next, outcome))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProactiveArgs {
    #[serde(default)]
    tokens: Vec<String>,
}

impl FromRawArgs for ProactiveArgs {
    fn from_raw_args(tokens: &[String]) -> Result<Self, OpError> {
        Ok(Self {
            tokens: tokens.to_vec(),
        })
    }
}

fn usage() -> OpError {
    OpError::InvalidArguments(
        "/proactive show | set <revision> [--confirm <token>] <policy-json> | off [<revision>]"
            .to_owned(),
    )
}

/// Contact policy of the assistant that this profile hosts.
#[derive(Clone, Debug, Serialize)]
pub struct AssistantContact {
    pub instance: String,
    pub revision: u64,
    pub policy: ContactPolicy,
}

#[derive(Clone, Debug)]
pub enum AssistantContactSave {
    Applied(AssistantContact),
    /// Nothing was saved. More contact needs this confirmation.
    Preview {
        contact: AssistantContact,
        confirmation: String,
    },
}

/// The policy that the hosted assistant really follows. `Ok(None)` means that
/// the profile hosts no assistant. An error ends the command and never falls
/// back to the policy file, which nobody follows then.
pub trait AssistantContactStore: Send + Sync {
    fn show(&self, profile: &ResolvedHomeContext) -> Result<Option<AssistantContact>, String>;

    fn set(
        &self,
        profile: &ResolvedHomeContext,
        expected: u64,
        policy: ContactPolicy,
        confirmation: Option<&str>,
    ) -> Result<Option<AssistantContactSave>, String>;

    /// Needs no revision, because stopping can only reduce contact.
    fn off(&self, profile: &ResolvedHomeContext) -> Result<Option<AssistantContact>, String>;
}

static ASSISTANT: OnceLock<Arc<dyn AssistantContactStore>> = OnceLock::new();

/// Let `/proactive` use the assistant of the bound profile. The first store of
/// the process stays.
pub fn install_assistant_policy(store: Arc<dyn AssistantContactStore>) {
    let _ = ASSISTANT.set(store);
}

fn parse_policy(tokens: &[&str]) -> Result<ContactPolicy, OpError> {
    if tokens.is_empty()
        || tokens
            .iter()
            .map(|token| token.len().saturating_add(1))
            .try_fold(0usize, usize::checked_add)
            .is_none_or(|size| size > MAX_POLICY_BYTES)
    {
        return Err(usage());
    }
    serde_json::from_str(&tokens.join(" ")).map_err(|_| usage())
}

/// `Ok(None)` when the profile hosts no assistant.
fn assistant_command(
    store: &dyn AssistantContactStore,
    profile: &ResolvedHomeContext,
    tokens: &[&str],
) -> Result<Option<OpOutput>, OpError> {
    let (contact, state) = match tokens {
        [] | ["show"] => (store.show(profile), "current"),
        ["off"] => (store.off(profile), "applied"),
        ["off", revision] => {
            revision.parse::<u64>().map_err(|_| usage())?;
            (store.off(profile), "applied")
        }
        ["set", revision, "--confirm", token, policy @ ..] => {
            return assistant_set(store, profile, revision, Some(*token), policy);
        }
        ["set", revision, policy @ ..] => {
            return assistant_set(store, profile, revision, None, policy);
        }
        _ => return Err(usage()),
    };
    let Some(contact) = contact.map_err(OpError::Execution)? else {
        return Ok(None);
    };
    Ok(Some(OpOutput {
        text: contact_text(&contact)?,
        data: Some(json!({"contact": contact, "state": state, "confirmation": null})),
    }))
}

fn assistant_set(
    store: &dyn AssistantContactStore,
    profile: &ResolvedHomeContext,
    revision: &str,
    confirmation: Option<&str>,
    policy: &[&str],
) -> Result<Option<OpOutput>, OpError> {
    let expected = revision.parse::<u64>().map_err(|_| usage())?;
    let policy = parse_policy(policy)?;
    let saved = store
        .set(profile, expected, policy, confirmation)
        .map_err(OpError::Execution)?;
    let output = match saved {
        None => return Ok(None),
        Some(AssistantContactSave::Applied(contact)) => OpOutput {
            text: contact_text(&contact)?,
            data: Some(json!({"contact": contact, "state": "applied", "confirmation": null})),
        },
        // The contact already carries the next revision. Confirming needs the
        // one that the user typed.
        Some(AssistantContactSave::Preview {
            contact,
            confirmation,
        }) => OpOutput {
            text: format!(
                "{}\nPreview only. Nothing was saved. This allows more contact.\n\
                 To apply it, run:\n\
                 /proactive set {expected} --confirm {confirmation} <same policy-json>",
                contact_text(&contact)?
            ),
            data: Some(json!({
                "contact": contact, "state": "preview", "confirmation": confirmation,
            })),
        },
    };
    Ok(Some(output))
}

fn contact_text(contact: &AssistantContact) -> Result<String, OpError> {
    serde_json::to_string_pretty(contact).map_err(|_| config_error())
}

#[operation(
    name = "proactive",
    summary = "Show, configure or disable proactive conversation for the bound profile.",
    domain = "session",
    permission = "operator",
    category = "session",
    command(path = "/proactive", visibility = "tui_only", busy = "immediate")
)]
async fn proactive(ctx: &OpContext, args: ProactiveArgs) -> Result<OpOutput, OpError> {
    let principal = crate::plan::require_principal(ctx)?;
    if !is_profile_owner(principal) {
        return Err(OpError::NotAvailable(
            "Only the local profile owner may manage proactive contact.".to_owned(),
        ));
    }
    let profile = crate::config_util::bound_home(ctx)?;
    let tokens = args.tokens.iter().map(String::as_str).collect::<Vec<_>>();
    if let Some(store) = ASSISTANT.get()
        && let Some(output) = assistant_command(store.as_ref(), profile, &tokens)?
    {
        return Ok(output);
    }
    let (settings, warning) = match tokens.as_slice() {
        [] | ["show"] => (load(profile)?, false),
        ["off", revision] => {
            let revision = revision.parse().map_err(|_| usage())?;
            let (settings, outcome) = save(
                &profile.profile_dir,
                principal.id(),
                revision,
                ContactPolicy::default(),
            )?;
            (
                settings,
                matches!(outcome, ConfigSaveOutcome::DurabilityUncertain(_)),
            )
        }
        ["set", revision, policy @ ..] => {
            let revision = revision.parse().map_err(|_| usage())?;
            let policy = parse_policy(policy)?;
            let (settings, outcome) = save(&profile.profile_dir, principal.id(), revision, policy)?;
            (
                settings,
                matches!(outcome, ConfigSaveOutcome::DurabilityUncertain(_)),
            )
        }
        _ => return Err(usage()),
    };
    if settings
        .owner
        .as_deref()
        .is_some_and(|owner| owner != principal.id())
    {
        return Err(OpError::NotAvailable(
            "This policy belongs to a different profile owner.".to_owned(),
        ));
    }
    let text = serde_json::to_string_pretty(&settings).map_err(|_| config_error())?;
    let text = if warning {
        format!("{text}\nSaved, but crash durability could not be confirmed.")
    } else {
        text
    };
    Ok(OpOutput {
        text,
        data: Some(json!({"contact": settings, "durability_uncertain": warning})),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> ContactScope {
        ContactScope {
            tenant: "tenant".into(),
            assistant: "assistant".into(),
        }
    }

    fn policy() -> ContactPolicy {
        ContactPolicy {
            mode: ContactMode::Personal,
            scope: Some(scope()),
            allowed_topics: vec!["gardening".into()],
            ..ContactPolicy::default()
        }
    }

    #[test]
    fn private_profile_policy_requires_current_revision_and_owner()
    -> Result<(), Box<dyn std::error::Error>> {
        let profile = tempfile::tempdir()?;
        let other_profile = tempfile::tempdir()?;
        let mut policy = policy();
        policy.pause_until = Some("2026-03-08T12:00:00Z".parse()?);
        assert_eq!(read_profile(profile.path())?.revision(), 0);

        let (saved, _) = save(profile.path(), "uid:7", 0, policy)?;
        let loaded = read_profile(profile.path())?;
        assert_eq!(loaded.revision(), 1);
        assert_eq!(loaded.profile_binding(), saved.profile_binding());
        assert_eq!(loaded.policy.pause_until, saved.policy.pause_until);
        assert!(save(profile.path(), "uid:7", 0, ContactPolicy::default()).is_err());
        assert!(save(profile.path(), "uid:8", 1, ContactPolicy::default()).is_err());

        std::fs::copy(profile.path().join(FILE), other_profile.path().join(FILE))?;
        assert!(read_profile(other_profile.path()).is_err());
        let (disabled, _) = save(profile.path(), "uid:7", 1, ContactPolicy::default())?;
        assert_eq!(disabled.revision(), 2);
        assert_eq!(disabled.policy.mode, ContactMode::Off);
        Ok(())
    }

    #[test]
    fn candidate_admission_fences_scope_source_silence_and_cooldown()
    -> Result<(), Box<dyn std::error::Error>> {
        let principal = Principal::trusted_ingress(
            PrincipalKind::Human,
            "uid:7",
            IngressSurface::Tui,
            PermissionTier::Operator,
        );
        let profile = ContentDigest::of(b"profile");
        let source = ContentDigest::of(b"authorized observation");
        let definition = ContentDigest::of(b"assistant definition");
        let candidate = ContactCandidate {
            profile_binding: profile,
            scope: scope(),
            kind: ContactKind::PersonalConversation,
            source,
            dedup_key: ContentDigest::of(b"observation + topic"),
            revision: 1,
            definition,
            topic: "gardening".into(),
            proposed_at: "2026-03-08T12:00:00Z".parse()?,
            not_before: "2026-03-08T13:00:00Z".parse()?,
            expires_at: "2026-03-12T12:00:00Z".parse()?,
            causal_depth: 1,
        };
        let settings = ContactSettings {
            revision: 1,
            owner: Some(principal.id().into()),
            profile_binding: Some(profile),
            policy: policy(),
        };
        let mut ctx = ContactContext {
            scope: &candidate.scope,
            current_definition: definition,
            authorized_source: Some(source),
            source_is_low_risk: true,
            follows_outgoing_contact: false,
            agreed_follow_up: false,
            seen_dedup_key: None,
            unanswered: false,
            last_contact_at: None,
            now: "2026-03-08T14:00:00Z".parse()?,
        };
        assert_eq!(
            ContactSettings::default().assess(&candidate, &principal, &ctx),
            ContactDecision::Disabled
        );
        assert_eq!(
            settings.assess(&candidate, &principal, &ctx),
            ContactDecision::Eligible
        );
        ctx.unanswered = true;
        assert_eq!(
            settings.assess(&candidate, &principal, &ctx),
            ContactDecision::Unanswered
        );
        ctx.unanswered = false;
        ctx.seen_dedup_key = Some(candidate.dedup_key);
        assert_eq!(
            settings.assess(&candidate, &principal, &ctx),
            ContactDecision::Duplicate
        );
        ctx.seen_dedup_key = None;
        ctx.last_contact_at = Some("2026-03-07T14:00:01Z".parse()?);
        assert_eq!(
            settings.assess(&candidate, &principal, &ctx),
            ContactDecision::Cooldown
        );
        ctx.last_contact_at = Some("2026-03-07T14:00:00Z".parse()?);
        assert_eq!(
            settings.assess(&candidate, &principal, &ctx),
            ContactDecision::Eligible
        );
        ctx.follows_outgoing_contact = true;
        assert_eq!(
            settings.assess(&candidate, &principal, &ctx),
            ContactDecision::SourceNotAuthorized
        );
        ctx.follows_outgoing_contact = false;
        let mut candidate = candidate.clone();
        candidate.revision += 1;
        assert_eq!(
            settings.assess(&candidate, &principal, &ctx),
            ContactDecision::StaleScopeOrPolicy
        );
        Ok(())
    }

    #[test]
    fn quiet_hours_handle_repeated_local_time_at_dst_end() -> Result<(), Box<dyn std::error::Error>>
    {
        let hours = QuietHours {
            timezone: "America/New_York".into(),
            start_minute: 22 * 60,
            end_minute: 2 * 60,
        };
        let zone = hours.timezone()?;
        assert!(hours.contains("2026-11-01T05:30:00Z".parse()?, zone.clone()));
        assert!(hours.contains("2026-11-01T06:30:00Z".parse()?, zone.clone()));
        assert!(!hours.contains("2026-11-01T07:00:00Z".parse()?, zone));
        Ok(())
    }

    #[test]
    fn each_kind_of_contact_needs_its_own_permission() -> Result<(), Box<dyn std::error::Error>> {
        let source = ContentDigest::of(b"authorized observation");
        let definition = ContentDigest::of(b"assistant definition");
        let scope = scope();
        let mut candidate = ContactCandidate {
            profile_binding: ContentDigest::of(b"profile"),
            scope: scope.clone(),
            kind: ContactKind::ResearchFinding,
            source,
            dedup_key: ContentDigest::of(b"observation + topic"),
            revision: 3,
            definition,
            topic: "gardening".into(),
            proposed_at: "2026-03-08T12:00:00Z".parse()?,
            not_before: "2026-03-08T13:00:00Z".parse()?,
            expires_at: "2026-03-12T12:00:00Z".parse()?,
            causal_depth: 1,
        };
        let mut ctx = ContactContext {
            scope: &scope,
            current_definition: definition,
            authorized_source: Some(source),
            source_is_low_risk: true,
            follows_outgoing_contact: false,
            agreed_follow_up: false,
            seen_dedup_key: None,
            unanswered: false,
            last_contact_at: None,
            now: "2026-03-08T14:00:00Z".parse()?,
        };
        let mut policy = ContactPolicy {
            mode: ContactMode::FollowUps,
            ..policy()
        };
        let refused = ContactDecision::SourceNotAuthorized;
        assert_eq!(policy.assess(3, &candidate, &ctx), refused);
        policy.research_initiative = true;
        assert_eq!(
            policy.assess(3, &candidate, &ctx),
            ContactDecision::Eligible
        );
        assert_eq!(
            policy.assess(4, &candidate, &ctx),
            ContactDecision::StaleScopeOrPolicy
        );
        candidate.kind = ContactKind::PersonalConversation;
        assert_eq!(policy.assess(3, &candidate, &ctx), refused);
        candidate.kind = ContactKind::AgreedFollowUp;
        assert_eq!(policy.assess(3, &candidate, &ctx), refused);
        ctx.agreed_follow_up = true;
        assert_eq!(
            policy.assess(3, &candidate, &ctx),
            ContactDecision::Eligible
        );
        policy.mode = ContactMode::Off;
        assert_eq!(
            policy.assess(3, &candidate, &ctx),
            ContactDecision::Disabled
        );
        Ok(())
    }

    /// Answers every call the same way. A `set` without the confirmation is a
    /// preview.
    struct FakeStore(Result<Option<AssistantContact>, String>);

    impl AssistantContactStore for FakeStore {
        fn show(&self, _: &ResolvedHomeContext) -> Result<Option<AssistantContact>, String> {
            self.0.clone()
        }

        fn set(
            &self,
            _: &ResolvedHomeContext,
            expected: u64,
            policy: ContactPolicy,
            confirmation: Option<&str>,
        ) -> Result<Option<AssistantContactSave>, String> {
            let Some(contact) = self.0.clone()? else {
                return Ok(None);
            };
            let contact = AssistantContact {
                revision: expected + 1,
                policy,
                ..contact
            };
            Ok(Some(if confirmation == Some("token") {
                AssistantContactSave::Applied(contact)
            } else {
                AssistantContactSave::Preview {
                    contact,
                    confirmation: "token".into(),
                }
            }))
        }

        fn off(&self, _: &ResolvedHomeContext) -> Result<Option<AssistantContact>, String> {
            self.0.clone()
        }
    }

    #[test]
    fn the_hosted_assistant_answers_and_its_error_never_means_no_assistant()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let profile = crate::config_util::test_home_context(temp.path())?;
        let run = |store: &FakeStore, tokens: &[&str]| assistant_command(store, &profile, tokens);
        let policy = r#"{"mode":"personal"}"#;
        let commands: [&[&str]; 3] = [&["show"], &["off"], &["set", "4", policy]];

        let absent = FakeStore(Ok(None));
        let failed = FakeStore(Err("unavailable".into()));
        for tokens in commands {
            assert!(run(&absent, tokens)?.is_none());
            assert!(matches!(run(&failed, tokens), Err(OpError::Execution(_))));
        }

        let hosted = FakeStore(Ok(Some(AssistantContact {
            instance: "first".into(),
            revision: 4,
            policy: ContactPolicy::default(),
        })));
        let state = |output: &OpOutput| {
            output
                .data
                .as_ref()
                .map(|data| data["state"].clone())
                .unwrap_or_default()
        };
        assert_eq!(state(&run(&hosted, &[])?.ok_or("show")?), "current");
        // The revision is optional, but it must be a number.
        assert_eq!(state(&run(&hosted, &["off", "1"])?.ok_or("off")?), "applied");
        assert!(run(&hosted, &["off", "x"]).is_err());

        let preview = run(&hosted, commands[2])?.ok_or("preview")?;
        assert_eq!(state(&preview), "preview");
        assert!(preview.text.contains("Nothing was saved"));
        assert!(
            preview
                .text
                .contains("/proactive set 4 --confirm token <same policy-json>")
        );
        let confirmed = ["set", "4", "--confirm", "token", policy];
        let applied = run(&hosted, &confirmed)?.ok_or("applied")?;
        assert_eq!(state(&applied), "applied");
        assert!(run(&hosted, &confirmed[..4]).is_err());
        assert!(run(&hosted, &["set", "4"]).is_err());
        Ok(())
    }
}
