//! Explicit owner selection of the model route stored by one Personal UIA.

use std::{num::NonZeroU64, path::Path};

use harw_config::ResolvedConfig;
use harw_session_host::{
    HostError,
    uia_catalog::{PersonalUiaModelRoute, PersonalUiaRecord},
};
use harw_types::{ContentDigest, DeviceId, ModelId, ProviderId};
use serde::Serialize;

use crate::{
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

#[derive(Debug, clap::Args)]
pub struct RouteArgs {
    /// Übernimmt die UIA-Modellwahl des Gateway-Profils einmalig.
    #[arg(long, conflicts_with_all = ["provider_id", "model_id"])]
    from_profile: bool,
    #[arg(long, required_unless_present = "from_profile")]
    provider_id: Option<String>,
    #[arg(long, required_unless_present = "from_profile")]
    model_id: Option<String>,
}

#[derive(Clone, Copy, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ProfileSource {
    UiaPin,
    ProfileDefault,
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

fn load_snapshot(home: &Path, target: &Target) -> Result<ProfileModelSnapshot, String> {
    if harw_home::active_profile_name(home) != target.profile_name() {
        return Err(INVALID_CONFIRMATION.into());
    }
    let profile = harw_home::profile_dir(home, target.profile_name())
        .map_err(|_| "Aktives Profil nicht verfügbar.")?;
    let config = harw_config::discover_config(&[home.to_path_buf(), profile])
        .map_err(|_| "Lokale Harwness-Konfiguration nicht lesbar.")?;
    resolve_profile_model(&config)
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
    let explicit = match (
        selection.from_profile,
        selection.provider_id.as_deref(),
        selection.model_id.as_deref(),
    ) {
        (true, None, None) => None,
        (false, Some(provider), Some(model)) => Some(model_route(provider, model)?),
        _ => return Err("Wähle --from-profile oder --provider-id und --model-id.".into()),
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
    let snapshot = selection
        .from_profile
        .then(|| load_snapshot(&home, &target))
        .transpose()?;
    let desired = explicit
        .or_else(|| snapshot.as_ref().map(|selected| selected.route.clone()))
        .ok_or(INVALID_CONFIRMATION)?;
    let current = target.record();
    let next = next_record(current, &desired).map_err(|error| error.to_string())?;
    let history_notice = next.is_some().then_some(HISTORY_NOTICE);
    let token = confirmation(&target, &desired, history_notice, snapshot.as_ref())?;
    let state = match confirm {
        Some(confirmed) if confirmed == token.as_str() => {
            target
                .with_current_catalog(|catalog, exact| {
                    if let Some(reviewed) = &snapshot
                        && load_snapshot(&home, &target).as_ref().ok() != Some(reviewed)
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
        selected_route: &desired,
        profile_snapshot: snapshot.as_ref().map(|reviewed| reviewed.source),
        runtime_verified: false,
        history_notice,
        confirmation: confirm.is_none().then_some(token.as_str()),
    };
    let json = serde_json::to_value(&report)
        .map_err(|_| "Die Personal-UIA-Modellroute konnte nicht ausgegeben werden.")?;
    Ok((report.text(), json))
}

fn model_route(provider: &str, model: &str) -> Result<PersonalUiaModelRoute, String> {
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
) -> Result<Option<PersonalUiaRecord>, HostError> {
    if record.model_route.as_ref() == Some(route) {
        return Ok(None);
    }
    let mut next = record.clone();
    next.config_revision = record.config_revision.checked_add(1).ok_or_else(|| {
        HostError::Busy("Personal-UIA-Konfigurationsrevision ist ausgeschöpft.".into())
    })?;
    next.model_route = Some(route.clone());
    Ok(Some(next))
}

fn confirmation(
    target: &Target,
    route: &PersonalUiaModelRoute,
    history_notice: Option<&str>,
    snapshot: Option<&ProfileModelSnapshot>,
) -> Result<String, String> {
    let member = target.member();
    let exact = serde_json::to_vec(&(
        "harw.personal-uia.configure-model/v2",
        target.profile_name(),
        target.directory_identity().map_err(|_| STORAGE_ERROR)?,
        &member.device,
        &member.node,
        member.key_fingerprint,
        member.issued_revision,
        target.record(),
        route,
        history_notice,
    ))
    .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
    let manual = ContentDigest::of(&exact);
    let Some(snapshot) = snapshot else {
        return Ok(manual.to_string());
    };
    let review = serde_json::to_vec(&(
        "harw.personal-uia.configure-model.profile-snapshot/v1",
        manual,
        snapshot.source,
        snapshot.destination,
    ))
    .map_err(|_| "Personal-UIA-Bestätigung konnte nicht erzeugt werden.")?;
    Ok(ContentDigest::of(&review).to_string())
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
    runtime_verified: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    history_notice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    confirmation: Option<&'a str>,
}

impl Report<'_> {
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
        let snapshot = match self.profile_snapshot {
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
            "Personal UIA · Modellroute\nProfil: {}\nCoordinator: {}\nInstanz: {}\nGerät: {}\nDefinition: {} (Revision {}, {})\nKonfigurationsrevision: {} → {}\nBisher: {old}\nAuswahl: {} / {}\n{snapshot}{notice}{action}\nVerfügbarkeit und Berechtigungen prüft der Laufzeitdienst.",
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
    use harw_session_host::uia_catalog::PersonalUiaCatalog;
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
        };
        catalog
            .compare_and_set(None, &record)
            .map_err(ctx("create fixture"))?;

        let route = model_route("test-provider", "test-model").map_err(ctx("fixture route"))?;
        let update = some_or(
            next_record(&record, &route).map_err(ctx("draft route"))?,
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
            next_record(&update, &route)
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
