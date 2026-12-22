//! Explicit local approval of an exact menu. The server verifies the
//! selected processor again before mounting the corresponding composer.

use std::collections::BTreeMap;

use harw_config::ResolvedConfig;
use harw_protocol::uia::{AssistantModelChoice, MAX_ASSISTANT_MODEL_CHOICES};
use harw_session_host::uia_catalog::{PersonalUiaDeviceChoices, PersonalUiaProfilePolicy};

use super::{
    INVALID_CONFIRMATION, ProfileModelSnapshot, ProfileReview, ProfileSource, RouteArgs, Target,
    model_route, profile_destination,
};

pub(super) const HISTORY_NOTICE: &str = concat!(
    "Ein Owner-Gerät mit eigener Konfigurationsfreigabe darf zwischen genau diesen ",
    "Zielen und Denkstufen wechseln. Spätere Nachrichten können Gesprächsteile an ",
    "jedes dieser Ziele übertragen, einschließlich früherer persönlicher Angaben. ",
    "Für Persona, /recall und Arbeitsbudgets gelten weiterhin die jeweiligen separaten Freigaben. ",
    "Bestätigst du eine geänderte Auswahl oder ein geändertes Anbieterziel, endet das ",
    "bestehende Recht aller Geräte zur Modellwahl, bis du es neu freigibst.",
);

pub(super) fn resolve_choice(
    config: &ResolvedConfig,
    choice: &AssistantModelChoice,
) -> Result<ProfileModelSnapshot, String> {
    choice.validate().map_err(|_| "Ungültige Modellauswahl.")?;
    let route = model_route(&choice.provider, &choice.model)?;
    let destination = crate::personal_uia_cycle::execution::destination(config, &route)
        .map_err(|_| "Dieses Modell ist im bestätigten Profil nicht verfügbar.")?;
    if choice.effort.is_some()
        && config
            .providers
            .get(&choice.provider)
            .is_none_or(|provider| {
                provider.api == "openai-chat" && !provider.effective_send_reasoning_effort()
            })
    {
        return Err("Für dieses Anbieterziel ist keine Denkstufe aktiviert.".into());
    }
    Ok(ProfileModelSnapshot {
        route,
        destination,
        source: ProfileSource::DeviceChoice,
    })
}

pub(super) fn review(
    config: &ResolvedConfig,
    target: &Target,
    selection: &RouteArgs,
) -> Result<ProfileReview, String> {
    if selection.from_profile
        || selection.follow_profile
        || selection.allow_device_choice.len() >= MAX_ASSISTANT_MODEL_CHOICES
        || !target.record().is_active()
    {
        return Err(INVALID_CONFIRMATION.into());
    }
    let first = AssistantModelChoice {
        provider: selection.provider_id.clone().ok_or(INVALID_CONFIRMATION)?,
        model: selection.model_id.clone().ok_or(INVALID_CONFIRMATION)?,
        effort: None,
    };
    let snapshot = resolve_choice(config, &first)?;
    let mut approved = vec![first];
    for document in &selection.allow_device_choice {
        if document.len() > 1024 {
            return Err(INVALID_CONFIRMATION.into());
        }
        let choice = serde_json::from_str::<AssistantModelChoice>(document)
            .map_err(|_| "Modellauswahl benötigt provider und model sowie optional effort.")?;
        resolve_choice(config, &choice)?;
        if approved.contains(&choice) {
            return Err("Doppelte Modellauswahl für Geräte.".into());
        }
        approved.push(choice);
    }
    let mut destinations = BTreeMap::new();
    for choice in &approved {
        destinations.insert(
            choice.provider.clone(),
            profile_destination(config, &choice.provider)?,
        );
    }
    if serde_json::to_vec(&approved)
        .map_err(|_| INVALID_CONFIRMATION)?
        .len()
        > 4096
    {
        return Err("Die bestätigte Modellauswahl ist zu groß.".into());
    }
    let current = target.record();
    let mut policy = PersonalUiaProfilePolicy {
        owner_device: target.member().device.clone(),
        membership_revision: target.member().issued_revision,
        device_choices: Some(PersonalUiaDeviceChoices {
            approved_revision: current
                .config_revision
                .checked_add(1)
                .ok_or(INVALID_CONFIRMATION)?,
            approved,
            selected: 0,
        }),
        destinations,
    };
    // A repeat of the same installed menu is a no-op. A changed or restored
    // policy must invalidate every previous device's settings scope.
    if let Some(prior) = &current.profile_policy
        && let Some(menu) = &prior.device_choices
        && let Some(next) = &mut policy.device_choices
        && prior.owner_device == policy.owner_device
        && prior.membership_revision == policy.membership_revision
        && prior.destinations == policy.destinations
        && menu.approved == next.approved
    {
        next.approved_revision = menu.approved_revision;
    }
    Ok(ProfileReview {
        snapshot,
        policy: Some(policy),
    })
}

pub(crate) fn device_choices_text(policy: Option<&PersonalUiaProfilePolicy>) -> String {
    let Some(menu) = policy.and_then(|policy| policy.device_choices.as_ref()) else {
        return "nur lesen".into();
    };
    menu.approved
        .iter()
        .map(|choice| {
            format!(
                "{} / {} · {}",
                choice.provider.escape_default(),
                choice.model.escape_default(),
                choice.effort.as_deref().unwrap_or("Standard"),
            )
        })
        .collect::<Vec<_>>()
        .join(", ")
}
