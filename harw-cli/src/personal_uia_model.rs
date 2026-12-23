//! Explicit owner selection of the model route stored by one Personal UIA.

use std::{collections::BTreeMap, num::NonZeroU64, path::Path};

mod device;
pub(crate) use device::device_choices_text;

use harw_config::ResolvedConfig;
use harw_protocol::uia::AssistantModelChoice;
use harw_provider_http::ExactRequestAdmission;
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaProfilePolicy, PersonalUiaRecord},
};
use harw_types::{ContentDigest, DeviceId, ModelId, ProviderId};
use serde::Serialize;

use crate::{
    admin::membership::Registry,
    cli::GlobalArgs,
    output::Printer,
    personal_uia_grant::Target,
    personal_uia_provision::{INVALID_CONFIRMATION, STORAGE_ERROR},
};

const HISTORY_NOTICE: &str = concat!(
    "Das Speichern der Modellroute überträgt keinen Gesprächsverlauf. ",
    "Bei späteren Nachrichten kann der ausgewählte Anbieter Teile des bisherigen Gesprächs ",
    "erhalten. Dazu gehören frühere Antworten, die Fakten oder Ergebnisberichte wiedergeben, ",
    "auch nach Widerruf der Freigabe. Für /recall auf der neuen Modellroute ist eine neue ",
    "Freigabe erforderlich.",
);
const FOLLOW_HISTORY_NOTICE: &str = concat!(
    "Diese Instanz folgt künftig der gespeicherten UIA-Modellwahl. Fehlt die UIA-Auswahl ",
    "vollständig, gilt der Profilstandard. Damit erlaubst du auch spätere Modellwechsel ",
    "bei den hier bestätigten Anbieterzielen. Das Speichern überträgt keinen Gesprächsverlauf. ",
    "Bei späteren Nachrichten kann jedes dieser Ziele frühere Gesprächsteile erhalten, ",
    "auch Antworten mit persönlichen Fakten oder Ergebnissen aus inzwischen widerrufenen ",
    "Freigaben. Prüfe deshalb jedes Ziel. Für Persona, /recall und Arbeitsbudgets gelten ",
    "weiterhin eigene, an die jeweilige Route gebundene Freigaben.",
);
const MAX_PROFILE_DESTINATIONS: usize = 8;

#[derive(Debug, clap::Args)]
pub struct RouteArgs {
    /// Übernimmt die UIA-Modellwahl des Gateway-Profils einmalig.
    #[arg(long, conflicts_with_all = ["follow_profile", "provider_id", "model_id"])]
    from_profile: bool,
    /// Folgt der gespeicherten UIA-Modellwahl für diese Instanz an bestätigten Zielen.
    #[arg(long, conflicts_with_all = ["provider_id", "model_id"])]
    follow_profile: bool,
    /// Bestätigt ein weiteres Anbieterziel für die Profilbindung, insgesamt bis zu acht.
    #[arg(long, requires = "follow_profile", value_name = "ID")]
    allow_profile_provider: Vec<String>,
    /// Zusätzlich freigegebene Geräteauswahl als JSON mit provider, model und
    /// optional effort. Wiederholbar, einschließlich des Grundmodells max. acht.
    #[arg(long, requires_all = ["provider_id", "model_id", "instance"], conflicts_with_all = ["follow_profile", "from_profile"], value_name = "JSON")]
    allow_device_choice: Vec<String>,
    #[arg(long, required_unless_present_any = ["from_profile", "follow_profile"])]
    provider_id: Option<String>,
    #[arg(long, required_unless_present_any = ["from_profile", "follow_profile"])]
    model_id: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProfileSource {
    UiaPin,
    ProfileDefault,
    DeviceChoice,
}

#[derive(Clone, Eq, PartialEq)]
pub(crate) struct ProfileModelSnapshot {
    pub(crate) route: PersonalUiaModelRoute,
    pub(crate) destination: ContentDigest,
    source: ProfileSource,
}

/// Resolve exactly the Owner's persisted UIA choice. The ordinary role
/// resolver may fall back on a broken pin or trim identifiers. Neither is
/// appropriate for approving a destination for a private conversation.
pub(crate) fn resolve_profile_model(
    config: &ResolvedConfig,
) -> Result<ProfileModelSnapshot, String> {
    let settings = &config.harness;
    let (source, provider, model) = match (
        settings.uia_provider.as_deref(),
        settings.uia_model.as_deref(),
    ) {
        (Some(provider), Some(model)) => (ProfileSource::UiaPin, provider, model),
        (None, None) => {
            let (provider, model) = settings
                .default_provider
                .as_deref()
                .zip(settings.default_model.as_deref())
                .ok_or("Im Profil fehlt ein vollständiges Standardmodell mit Anbieter.")?;
            (ProfileSource::ProfileDefault, provider, model)
        }
        _ => return Err("Im Profil sind UIA-Anbieter und UIA-Modell unvollständig.".into()),
    };
    let route = model_route(provider, model)?;
    if config
        .providers
        .get(provider)
        .is_some_and(|entry| entry.api == "anthropic-messages" && entry.auth.is_none())
    {
        return Err("Für den gewählten UIA-Anbieter fehlt die Anmeldereferenz.".into());
    }
    // Same exact enabled provider, model, lifecycle and endpoint checks as
    // governed work. The digest includes routing metadata, never resolved keys.
    let destination = crate::personal_uia_cycle::execution::destination(config, &route)
        .map_err(|_| "Profilmodell und Anbieter sind für die Personal UIA nicht verfügbar.")?;
    Ok(ProfileModelSnapshot {
        route,
        destination,
        source,
    })
}

/// Bind the exact provider configuration independently of the selected model.
/// Hash references as configured, without opening a credential or a connection.
pub(crate) fn profile_destination(
    config: &ResolvedConfig,
    provider_id: &str,
) -> Result<ContentDigest, String> {
    if provider_id.is_empty()
        || provider_id.len() > 256
        || provider_id.trim() != provider_id
        || provider_id.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
    {
        return Err("Ungültige Provider-ID für die Profilbindung.".into());
    }
    let provider = config
        .providers
        .get(provider_id)
        .filter(|provider| {
            provider.name == provider_id
                && provider.enabled
                && !provider.api.trim().is_empty()
                && provider.api != harw_provider_http::CHATGPT_PLAN_API
                && (provider.api != "anthropic-messages" || provider.auth.is_some())
                && provider.validate().is_ok()
        })
        .ok_or("Das Anbieterziel ist für die Profilbindung nicht verfügbar.")?;
    let endpoint = ExactRequestAdmission::effective_endpoint(provider)
        .map_err(|_| "Das Anbieterziel ist für die Profilbindung ungeeignet.")?;
    let headers: BTreeMap<_, _> = provider.headers.iter().collect();
    let bytes = serde_json::to_vec(&(
        "harw.personal-uia.profile-destination/v1",
        provider_id,
        &provider.api,
        endpoint,
        &provider.auth,
        &provider.auth_header,
        provider
            .api_key
            .as_ref()
            .map(|key| ContentDigest::of(key.as_bytes())),
        headers,
        &provider.origin_allowlist,
        provider.gateway_identity_headers,
    ))
    .map_err(|_| "Das Anbieterziel konnte nicht geprüft werden.")?;
    Ok(ContentDigest::of(&bytes))
}

/// Check the live role and its specific destination. No fallback to a former route.
pub(crate) fn followed_selection(
    config: &ResolvedConfig,
    policy: &PersonalUiaProfilePolicy,
) -> Result<ProfileModelSnapshot, String> {
    let selected = match &policy.device_choices {
        Some(menu) => device::resolve_choice(config, menu.current().ok_or(INVALID_CONFIRMATION)?)?,
        None => resolve_profile_model(config)?,
    };
    let provider = selected.route.provider.as_str();
    if policy.destinations.len() > MAX_PROFILE_DESTINATIONS
        || policy.destinations.get(provider) != Some(&profile_destination(config, provider)?)
    {
        return Err("Für dieses Anbieterziel fehlt die Bestätigung der Profilbindung.".into());
    }
    Ok(selected)
}

/// Resolve another model for work or reflection. It must stand in the
/// owner-approved menu, at the destination which was confirmed with it.
/// Without a menu nothing is approved, and there is no fallback.
pub(crate) fn approved_choice(
    config: &ResolvedConfig,
    policy: &PersonalUiaProfilePolicy,
    route: &PersonalUiaModelRoute,
) -> Result<ProfileModelSnapshot, String> {
    let approved = policy
        .device_choices
        .iter()
        .flat_map(|menu| &menu.approved)
        .find(|choice| {
            choice.provider == route.provider.as_str() && choice.model == route.model.as_str()
        })
        .ok_or("Dieses Modell steht nicht in der bestätigten Auswahl.")?;
    let selected = device::resolve_choice(
        config,
        &AssistantModelChoice {
            effort: None,
            ..approved.clone()
        },
    )?;
    let provider = selected.route.provider.as_str();
    if policy.destinations.len() > MAX_PROFILE_DESTINATIONS
        || policy.destinations.get(provider) != Some(&profile_destination(config, provider)?)
    {
        return Err("Das Anbieterziel wurde seit der Bestätigung geändert.".into());
    }
    Ok(selected)
}

/// Additional owner check for a followed route. The caller still checks its
/// own live admission, exact catalog record and current provider destination.
pub(crate) fn authorizes_follow(remote_dir: &Path, record: &PersonalUiaRecord) -> bool {
    let Some(policy) = &record.profile_policy else {
        return true;
    };
    let scope = &record.instance.scope;
    Registry::open(remote_dir.to_path_buf())
        .and_then(|registry| registry.owner_provisioning_membership(&policy.owner_device))
        .is_ok_and(|member| {
            member.device == policy.owner_device
                && member.issued_revision == policy.membership_revision
                && member.user_id == scope.user_id
                && member.tenant == scope.tenant
        })
}

#[derive(Eq, PartialEq)]
struct ProfileReview {
    snapshot: ProfileModelSnapshot,
    policy: Option<PersonalUiaProfilePolicy>,
}

fn load_review(
    home: &Path,
    target: &Target,
    selection: &RouteArgs,
) -> Result<ProfileReview, String> {
    if harw_home::active_profile_name(home) != target.profile_name() {
        return Err(INVALID_CONFIRMATION.into());
    }
    let profile = harw_home::profile_dir(home, target.profile_name())
        .map_err(|_| "Aktives Profil nicht verfügbar.")?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile])
        .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
    if !selection.allow_device_choice.is_empty() {
        return device::review(&config, target, selection);
    }
    let snapshot = resolve_profile_model(&config)?;
    let policy = if selection.follow_profile {
        let mut destinations = BTreeMap::new();
        let selected = snapshot.route.provider.as_str();
        for id in std::iter::once(selected)
            .chain(selection.allow_profile_provider.iter().map(String::as_str))
        {
            destinations.insert(id.to_owned(), profile_destination(&config, id)?);
            if destinations.len() > MAX_PROFILE_DESTINATIONS {
                return Err("Die Profilbindung erlaubt höchstens acht Anbieterziele.".into());
            }
        }
        Some(PersonalUiaProfilePolicy {
            device_choices: None,
            owner_device: target.member().device.clone(),
            membership_revision: target.member().issued_revision,
            destinations,
        })
    } else {
        None
    };
    Ok(ProfileReview { snapshot, policy })
}

/// Preview or persist the exact model metadata for the provisioned UIA.
pub(crate) fn run(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    selection: &RouteArgs,
    confirm: Option<&str>,
) -> Result<(), String> {
    let (text, json) = configure(global, device, instance, selection, confirm)?;
    Printer::new(global.output()).value(&text, json)
}

pub(crate) fn configure(
    global: &GlobalArgs,
    device: &str,
    instance: Option<&str>,
    selection: &RouteArgs,
    confirm: Option<&str>,
) -> Result<(String, serde_json::Value), String> {
    if !selection.follow_profile && !selection.allow_profile_provider.is_empty() {
        return Err("--allow-profile-provider setzt --follow-profile voraus.".into());
    }
    let explicit = match (
        selection.from_profile,
        selection.follow_profile,
        selection.provider_id.as_deref(),
        selection.model_id.as_deref(),
    ) {
        (true, false, None, None) | (false, true, None, None) => None,
        (false, false, Some(provider), Some(model)) => Some(model_route(provider, model)?),
        _ => {
            return Err(
                "Wähle --from-profile, --follow-profile oder --provider-id mit --model-id.".into(),
            );
        }
    };
    if confirm.is_some_and(|token| {
        token.len() != 64
            || !token
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    }) {
        return Err(INVALID_CONFIRMATION.into());
    }
    let home = crate::home::resolve_home(global.home.clone())?;
    let device = DeviceId::try_from_str(device)
        .map_err(|_| "Ungültige Geräte-ID für die bestehende Mitgliedschaft.")?;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| "Lokale Laufzeit konnte nicht gestartet werden.")?;
    let target = runtime.block_on(Target::open(&home, &device, instance))?;
    let review = (selection.from_profile
        || selection.follow_profile
        || !selection.allow_device_choice.is_empty())
    .then(|| load_review(&home, &target, selection))
    .transpose()?;
    let snapshot = review.as_ref().map(|review| &review.snapshot);
    let policy = review.as_ref().and_then(|review| review.policy.as_ref());
    let desired = explicit
        .as_ref()
        .or_else(|| snapshot.map(|selected| &selected.route))
        .ok_or(INVALID_CONFIRMATION)?;
    let current = target.record();
    let next = next_record(current, desired, policy).map_err(|error| error.to_string())?;
    let history_notice = if policy.is_some_and(|policy| policy.device_choices.is_some()) {
        Some(device::HISTORY_NOTICE)
    } else if policy.is_some() {
        Some(FOLLOW_HISTORY_NOTICE)
    } else {
        next.is_some().then_some(HISTORY_NOTICE)
    };
    let token = confirmation(&target, desired, history_notice, snapshot, policy)?;
    let state = match confirm {
        Some(confirmed) if confirmed == token.as_str() => {
            target
                .with_current_catalog(|catalog, exact| {
                    if let Some(reviewed) = &review
                        && load_review(&home, &target, selection).as_ref().ok() != Some(reviewed)
                    {
                        return Err(HostError::Busy(INVALID_CONFIRMATION.into()));
                    }
                    if let Some(record) = &next {
                        catalog.compare_and_set(Some(exact.config_revision), record)?;
                    }
                    Ok(())
                })
                .map_err(|error| error.to_string())?;
            if next.is_some() {
                "applied"
            } else {
                "already_configured"
            }
        }
        Some(_) => return Err(INVALID_CONFIRMATION.into()),
        None => "preview",
    };
    let report = Report {
        version: 1,
        state,
        profile: target.profile_name(),
        coordinator: current.coordinator_node.as_str(),
        instance_id: current.instance.instance_id.as_str(),
        owner_device: target.member().device.as_str(),
        definition_id: &current.definition.id,
        definition_revision: current.definition.revision,
        definition_digest: current.definition.digest,
        expected_config_revision: current.config_revision,
        resulting_config_revision: next
            .as_ref()
            .map_or(current.config_revision, |record| record.config_revision),
        previous_route: current.model_route.as_ref(),
        selected_route: desired,
        profile_snapshot: snapshot.map(|reviewed| reviewed.source),
        previous_profile_policy: current.profile_policy.as_ref(),
        selected_profile_policy: policy,
        runtime_verified: false,
        history_notice,
        confirmation: confirm.is_none().then_some(token.as_str()),
    };
    let json = serde_json::to_value(&report)
        .map_err(|_| "Die Personal-UIA-Modellroute konnte nicht ausgegeben werden.")?;
    Ok((report.text(), json))
}

pub(crate) fn model_route(provider: &str, model: &str) -> Result<PersonalUiaModelRoute, String> {
    let route = PersonalUiaModelRoute {
        provider: ProviderId::try_from_str(provider).map_err(|_| "Ungültige Provider-ID.")?,
        model: ModelId::try_from_str(model).map_err(|_| "Ungültige Modell-ID.")?,
    };
    if !route.is_valid() {
        return Err("Provider- oder Modell-ID ist ungültig.".into());
    }
    Ok(route)
}

fn next_record(
    record: &PersonalUiaRecord,
    route: &PersonalUiaModelRoute,
    policy: Option<&PersonalUiaProfilePolicy>,
) -> Result<Option<PersonalUiaRecord>, HostError> {
    if record.model_route.as_ref() == Some(route) && record.profile_policy.as_ref() == policy {
        return Ok(None);
    }
    let mut next = record.clone();
    next.config_revision = record.config_revision.checked_add(1).ok_or_else(|| {
        HostError::Busy("Personal-UIA-Konfigurationsrevision ist ausgeschöpft.".into())
    })?;
    next.model_route = Some(route.clone());
    next.profile_policy = policy.cloned();
    Ok(Some(next))
}

fn confirmation(
    target: &Target,
    route: &PersonalUiaModelRoute,
    history_notice: Option<&str>,
    snapshot: Option<&ProfileModelSnapshot>,
    policy: Option<&PersonalUiaProfilePolicy>,
) -> Result<String, String> {
    let member = target.member();
    let exact = serde_json::to_vec(&(
        "harw.personal-uia.configure-model/v3",
        target.profile_name(),
        target.directory_identity().map_err(|_| STORAGE_ERROR)?,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        target.record(),
        route,
        (target.record().profile_policy.as_ref(), policy),
        snapshot.map(|review| (review.source, review.destination)),
        history_notice,
    ))
    .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
    Ok(ContentDigest::of(&exact).to_string())
}

#[derive(Serialize)]
struct Report<'a> {
    version: u8,
    state: &'static str,
    profile: &'a str,
    coordinator: &'a str,
    instance_id: &'a str,
    owner_device: &'a str,
    definition_id: &'a str,
    definition_revision: NonZeroU64,
    definition_digest: ContentDigest,
    expected_config_revision: NonZeroU64,
    resulting_config_revision: NonZeroU64,
    previous_route: Option<&'a PersonalUiaModelRoute>,
    selected_route: &'a PersonalUiaModelRoute,
    #[serde(skip_serializing_if = "Option::is_none")]
    profile_snapshot: Option<ProfileSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    previous_profile_policy: Option<&'a PersonalUiaProfilePolicy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    selected_profile_policy: Option<&'a PersonalUiaProfilePolicy>,
    runtime_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_notice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<&'a str>,
}

impl Report<'_> {
    fn policy_text(policy: Option<&PersonalUiaProfilePolicy>) -> String {
        let Some(policy) = policy else {
            return "aus".to_owned();
        };
        let destinations = policy
            .destinations
            .iter()
            .map(|(id, digest)| format!("{} ({digest})", id.escape_default()))
            .collect::<Vec<_>>()
            .join(", ");
        let choices = device_choices_text(Some(policy));
        format!(
            "Gerät {}, Mitgliedschaftsrevision {}, Ziele {destinations}, Geräteauswahl {choices}",
            policy.owner_device.as_str().escape_default(),
            policy.membership_revision,
        )
    }

    fn text(&self) -> String {
        let old = self.previous_route.map_or_else(
            || "keine".to_owned(),
            |route| {
                format!(
                    "{} / {}",
                    route.provider.as_str().escape_default(),
                    route.model.as_str().escape_default()
                )
            },
        );
        let binding =
            if self.previous_profile_policy.is_some() || self.selected_profile_policy.is_some() {
                format!(
                    "Profilbindung bisher · {}\nProfilbindung danach · {}\n",
                    Self::policy_text(self.previous_profile_policy),
                    Self::policy_text(self.selected_profile_policy),
                )
            } else {
                String::new()
            };
        let snapshot = match self.profile_snapshot {
            Some(ProfileSource::DeviceChoice) => {
                "Die bestätigte Geräteauswahl gilt nur für diese Instanz.\n"
            }
            Some(ProfileSource::UiaPin) if self.selected_profile_policy.is_some() => {
                "Aktuell gilt die UIA-Auswahl des Profils.\n"
            }
            Some(ProfileSource::ProfileDefault) if self.selected_profile_policy.is_some() => {
                "Aktuell gilt der Profilstandard.\n"
            }
            Some(ProfileSource::UiaPin) => {
                "Einmalige Übernahme der UIA-Auswahl. Spätere Profiländerungen gelten nicht automatisch.\n"
            }
            Some(ProfileSource::ProfileDefault) => {
                "Einmalige Übernahme des Profilstandards. Spätere Profiländerungen gelten nicht automatisch.\n"
            }
            None => "",
        };
        let notice = self
            .history_notice
            .map_or_else(String::new, |text| format!("{text}\n"));
        let action = match self.confirmation {
            Some(token) => format!("Bestätigung für --confirm: {token}"),
            None if self.state == "applied" => {
                "Modellroute gespeichert. Der Gateway-Dienst lädt sie beim nächsten Start."
                    .to_owned()
            }
            None => "Modellroute bereits gespeichert.".to_owned(),
        };
        format!(
            "Personal UIA · Modellroute\nProfil: {}\nCoordinator: {}\nInstanz: {}\nGerät: {}\nDefinition: {} (Revision {}, {})\nKonfigurationsrevision: {} → {}\nBisher: {old}\nAuswahl: {} / {}\n{binding}{snapshot}{notice}{action}\nVerfügbarkeit und Berechtigungen prüft der Laufzeitdienst.",
            self.profile.escape_default(),
            self.coordinator.escape_default(),
            self.instance_id.escape_default(),
            self.owner_device.escape_default(),
            self.definition_id.escape_default(),
            self.definition_revision,
            self.definition_digest,
            self.expected_config_revision,
            self.resulting_config_revision,
            self.selected_route.provider.as_str().escape_default(),
            self.selected_route.model.as_str().escape_default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantInstanceKey, AssistantScope, DefinitionRef,
    };
    use harw_session_host::uia_catalog::{PersonalUiaCatalog, PersonalUiaDeviceChoices};
    use harw_types::{NodeId, SessionId, TenantId};

    #[test]
    fn exact_route_validation_does_not_resolve_or_normalize_identifiers() -> TestResult {
        let route = model_route("my-provider", "vendor/Model-8").map_err(ctx("exact route"))?;
        assert_eq!(route.provider.as_str(), "my-provider");
        assert_eq!(route.model.as_str(), "vendor/Model-8");
        assert!(model_route(" my-provider", "Model").is_err());
        assert!(model_route("my-provider", "Model\u{202e}").is_err());
        assert!(model_route("my-provider", &"m".repeat(257)).is_err());
        Ok(())
    }

    fn write_endpoint(home: &Path, port: u16) -> TestResult {
        let providers = home.join("providers");
        std::fs::create_dir_all(&providers).map_err(ctx("providers"))?;
        std::fs::write(
            providers.join("menu-provider.toml"),
            format!(
                "name = \"menu-provider\"\napi = \"openai-chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nauth_header = \"none\"\nenabled = true\n"
            ),
        )
        .map_err(ctx("provider file"))
    }

    #[test]
    fn a_second_model_needs_the_menu_and_its_confirmed_destination() -> TestResult {
        let home = tempfile::tempdir().map_err(ctx("home"))?;
        write_endpoint(home.path(), 39_111)?;
        let models = home.path().join("models");
        std::fs::create_dir(&models).map_err(ctx("models"))?;
        for model in ["menu-model", "other-model"] {
            std::fs::write(
                models.join(format!("{model}.toml")),
                format!("id = {model:?}\nprovider = \"menu-provider\"\ncontext_window = 32768\n"),
            )
            .map_err(ctx("model file"))?;
        }
        let read = || {
            harw_config::discover_config(&[home.path().to_path_buf()]).map_err(ctx("configuration"))
        };
        let config = read()?;
        let mut policy = PersonalUiaProfilePolicy {
            device_choices: Some(PersonalUiaDeviceChoices {
                approved_revision: NonZeroU64::MIN,
                approved: vec![AssistantModelChoice {
                    provider: "menu-provider".into(),
                    model: "menu-model".into(),
                    effort: None,
                }],
                selected: 0,
            }),
            owner_device: DeviceId::try_from_str("phone").map_err(ctx("device"))?,
            membership_revision: 1,
            destinations: BTreeMap::from([(
                "menu-provider".to_owned(),
                profile_destination(&config, "menu-provider").map_err(ctx("destination"))?,
            )]),
        };
        let listed = model_route("menu-provider", "menu-model").map_err(ctx("listed"))?;
        let unlisted = model_route("menu-provider", "other-model").map_err(ctx("unlisted"))?;
        let chosen = approved_choice(&config, &policy, &listed).map_err(ctx("approved"))?;
        assert!(chosen.route == listed);
        assert!(approved_choice(&config, &policy, &unlisted).is_err());

        // The same provider ID now sends to another endpoint.
        write_endpoint(home.path(), 39_112)?;
        assert!(approved_choice(&read()?, &policy, &listed).is_err());

        policy.device_choices = None;
        assert!(approved_choice(&config, &policy, &listed).is_err());
        Ok(())
    }

    #[test]
    fn model_change_preview_explains_prior_replies_before_confirmation() -> TestResult {
        let old = model_route("original-provider", "first").map_err(ctx("old route"))?;
        let new = model_route("selected-provider", "second").map_err(ctx("new route"))?;
        let report = Report {
            version: 1,
            state: "preview",
            profile: "profile",
            coordinator: "coordinator",
            instance_id: "assistant",
            owner_device: "phone",
            definition_id: "fixture.agent.personal@1",
            definition_revision: NonZeroU64::MIN,
            definition_digest: ContentDigest::of(b"fixture definition"),
            expected_config_revision: NonZeroU64::MIN,
            resulting_config_revision: some_or(NonZeroU64::new(2), "next revision")?,
            previous_route: Some(&old),
            selected_route: &new,
            profile_snapshot: None,
            previous_profile_policy: None,
            selected_profile_policy: None,
            runtime_verified: false,
            history_notice: Some(HISTORY_NOTICE),
            confirmation: Some("review-token"),
        };
        let text = report.text();
        let (preview, _) = some_or(text.split_once("Bestätigung für --confirm"), "preview")?;
        assert!(preview.contains("überträgt keinen Gesprächsverlauf"));
        assert!(preview.contains("frühere Antworten, die Fakten oder Ergebnisberichte"));
        assert!(preview.contains("auch nach Widerruf der Freigabe"));
        assert!(preview.contains("/recall auf der neuen Modellroute ist eine neue Freigabe"));
        let json = serde_json::to_value(&report).map_err(ctx("review report"))?;
        assert_eq!(json["history_notice"], HISTORY_NOTICE);
        Ok(())
    }

    #[test]
    fn model_selection_updates_only_one_catalog_record_and_rejects_stale_revision() -> TestResult {
        let directory = tempfile::tempdir().map_err(ctx("private catalog fixture"))?;
        let catalog = PersonalUiaCatalog::open(directory.path()).map_err(ctx("open fixture"))?;
        let node = NodeId::try_from_str("fixture-node").map_err(ctx("fixture node"))?;
        let record = PersonalUiaRecord {
            created_at: None,
            lifecycle: Default::default(),
            instance: AssistantInstanceKey {
                instance_id: AssistantInstanceId::parse("fixture-personal-uia")
                    .map_err(ctx("fixture instance"))?,
                scope: AssistantScope {
                    issuer: node.clone(),
                    issuer_key_fingerprint: [1; 32],
                    tenant: TenantId::try_from_str("fixture-tenant")
                        .map_err(ctx("fixture tenant"))?,
                    user_id: "fixture-user".to_owned(),
                },
            },
            coordinator_node: node,
            coordinator_key: [1; 32],
            canonical_session: SessionId::new(),
            definition: DefinitionRef {
                id: "fixture.agent.personal@1".to_owned(),
                revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"fixture definition"),
            },
            config_revision: NonZeroU64::MIN,
            model_route: None,
            profile_policy: None,
        };
        catalog
            .compare_and_set(None, &record)
            .map_err(ctx("create fixture"))?;

        let route = model_route("test-provider", "test-model").map_err(ctx("fixture route"))?;
        let update = some_or(
            next_record(&record, &route, None).map_err(ctx("draft route"))?,
            "update",
        )?;
        assert!(
            catalog
                .read(&record.instance)
                .map_err(ctx("read preview"))?
                .as_ref()
                == Some(&record)
        );
        let update_without_model_change = PersonalUiaRecord {
            config_revision: record.config_revision,
            model_route: record.model_route.clone(),
            ..update.clone()
        };
        assert!(update_without_model_change == record);
        catalog
            .compare_and_set(Some(record.config_revision), &update)
            .map_err(ctx("apply route"))?;
        assert!(
            catalog
                .compare_and_set(Some(record.config_revision), &update)
                .is_err()
        );
        assert!(
            next_record(&update, &route, None)
                .map_err(ctx("same route"))?
                .is_none()
        );
        assert!(
            catalog
                .read(&record.instance)
                .map_err(ctx("read update"))?
                .as_ref()
                == Some(&update)
        );
        Ok(())
    }
}
