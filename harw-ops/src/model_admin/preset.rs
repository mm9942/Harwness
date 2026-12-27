//! Zusammenstellungen der Modellrollen speichern, anwenden und löschen.
//!
//! Umschalten schreibt die `config.toml` des Profils in einem Schritt und gilt
//! ab der nächsten Sitzung. Vorher wird jeder Verweis geprüft, auch gegen den
//! Lebenszyklus der Modelle; ist einer nicht nutzbar, wird nichts geschrieben.

use std::collections::BTreeMap;

use harw_config::{
    FIELD_TABLE, ModelRef, ModelRole, ModelUse, PresetError, PresetPlan, PresetValue, ProviderToml,
    RoleModelSource, RolePreset, UiaWorkerModelChoice, capture_preset, catalog_providers_of,
    plan_preset, preset_key_allowed,
};
use harw_operations::OpError;
use toml::{Table, Value};

use super::draft::Draft;
use super::state::{State, unreadable};
use super::types::{Blocked, problem_text};

const NEXT_SESSION: &str = "Die Rollen gelten ab der nächsten Sitzung";

pub(super) fn save(draft: &mut Draft<'_>, name: &str, label: Option<&str>) -> Result<(), OpError> {
    let state = draft.state;
    let refused = state
        .profile_prefs
        .parsed
        .refused_presets
        .iter()
        .any(|preset| preset.name == name);
    if refused {
        return Err(not_understood(name));
    }
    let preset =
        capture_preset(state.role_layers(state.profile_text()), name, label).map_err(|_| {
            OpError::InvalidArguments(
                "Der Stand lässt sich nicht speichern: der Name ist ungültig oder ein \
                 Rollenwert ist leer oder unpassend"
                    .to_owned(),
            )
        })?;
    let values = Value::try_from(&preset.values)
        .map_err(|_| OpError::Execution("Die Zusammenstellung ist nicht darstellbar".to_owned()))?;

    let existing = state.config.model_prefs.preset(name);
    if existing == Some(&preset) && state.profile_prefs.parsed.preset(name) == Some(&preset) {
        return Ok(());
    }
    let detail = if state.profile_prefs.parsed.preset(name).is_some() {
        format!("Zusammenstellung '{name}' ersetzt")
    } else if existing.is_some() {
        format!("Zusammenstellung '{name}' gespeichert; sie verdeckt die gleichnamige aus Home")
    } else {
        format!("Zusammenstellung '{name}' gespeichert")
    };
    if let Some(open) = draft.prefs()? {
        let label = preset.label.clone().map(Value::String);
        open.edit(detail, |doc| {
            match doc.entry("preset", &[("name", name)]) {
                Some(index) => {
                    doc.set_in_entry("preset", index, "label", label)?;
                    doc.set_in_entry("preset", index, "values", Some(values))?;
                }
                None => {
                    let mut fields = vec![("name", Value::String(name.to_owned()))];
                    fields.extend(label.map(|label| ("label", label)));
                    fields.push(("values", values));
                    doc.push_entry("preset", fields)?;
                }
            }
            Ok(())
        })?;
    }

    // Speichern darf auch ein Stand, der gerade nicht nutzbar ist.
    if let Err(PresetError::Refused(problems)) = plan_preset(
        &state.config,
        state.role_layers(state.profile_text()),
        &preset,
    ) {
        for problem in problems {
            draft.warn(problem_text(&problem));
        }
    }
    Ok(())
}

pub(super) fn delete(draft: &mut Draft<'_>, name: &str) -> Result<(), OpError> {
    let state = draft.state;
    let has = |prefs: &harw_config::ModelPrefs| {
        prefs.preset(name).is_some()
            || prefs
                .refused_presets
                .iter()
                .any(|preset| preset.name == name)
    };
    let in_home = has(&state.home_prefs.parsed);
    if !has(&state.profile_prefs.parsed) {
        if in_home {
            draft.block(Blocked::HomeLayer {
                path: Some(state.home_prefs.file.path.clone()),
            });
            return Ok(());
        }
        return Err(unknown(name));
    }
    if in_home {
        draft.warn(format!(
            "Danach gilt wieder die Zusammenstellung '{name}' aus Home"
        ));
    }
    if let Some(open) = draft.prefs()? {
        open.edit(
            format!("Zusammenstellung '{name}' gelöscht"),
            |doc| match doc.entry("preset", &[("name", name)]) {
                Some(index) => doc.remove_entry("preset", index),
                None => Ok(()),
            },
        )?;
    }
    Ok(())
}

pub(super) fn activate(draft: &mut Draft<'_>, name: &str) -> Result<(), OpError> {
    let state = draft.state;
    let prefs = &state.config.model_prefs;
    let Some(preset) = prefs.preset(name) else {
        let refused = prefs
            .refused_presets
            .iter()
            .any(|preset| preset.name == name);
        return Err(if refused {
            not_understood(name)
        } else {
            unknown(name)
        });
    };
    let Some(plan) = switch_plan(draft, state, preset, true)? else {
        return Ok(());
    };
    // Projektwerte verdecken nur, was hier gespeichert wird; geprüft wird der
    // gespeicherte Stand ohne sie.
    if let Some(stored) = switch_plan(draft, state, preset, false)? {
        check_lifecycle(draft, state, &stored);
        // Die Zeilen zeigen nur, was gerade wirkt. Auch ein verdeckter Verweis
        // steht danach in der Konfiguration.
        for (provider, model) in stored_references(state, preset)? {
            if let Some(provider) = provider_named(state, &provider) {
                draft.refuse_retired(provider, &resolve_id(state, &provider.name, &model));
            }
        }
    }

    draft.effects = plan.effects;
    draft.overridden_by_project = plan.overridden_by_project;
    draft.not_switched = draft
        .uses
        .iter()
        .filter(|usage| {
            matches!(
                usage.usage,
                ModelUse::DodTriage | ModelUse::Agent(_) | ModelUse::PersonalUia(_)
            )
        })
        .cloned()
        .collect();
    let sources = draft.sources;
    for source in &sources.unreadable {
        draft.warn(format!(
            "Nicht umgeschaltete Verwendungen sind unvollständig: {source}"
        ));
    }
    draft.warn(NEXT_SESSION);

    if let Some(open) = draft.config()? {
        for (key, value) in &plan.set {
            let value = Value::try_from(value).map_err(|_| {
                OpError::Execution(format!("Der Wert von '{key}' ist nicht darstellbar"))
            })?;
            open.edit(format!("{key}: gesetzt"), |doc| doc.set(key, value))?;
        }
        for key in &plan.remove {
            open.edit(format!("{key}: entfernt"), |doc| doc.remove(key))?;
        }
    }
    Ok(())
}

/// Berechnet das Umschalten; ein nicht nutzbarer Verweis verhindert es.
fn switch_plan(
    draft: &mut Draft<'_>,
    state: &State,
    preset: &RolePreset,
    with_project: bool,
) -> Result<Option<PresetPlan>, OpError> {
    let mut layers = state.role_layers(state.profile_text());
    if !with_project {
        layers.project = None;
    }
    match plan_preset(&state.config, layers, preset) {
        Ok(plan) => Ok(Some(plan)),
        Err(PresetError::Refused(problems)) => {
            for problem in problems {
                draft.block(Blocked::Preset(problem));
            }
            Ok(None)
        }
        Err(PresetError::Config(_)) => Err(OpError::Execution(
            "Die Modellrollen sind nicht lesbar oder die Zusammenstellung ist ungültig; \
             nichts geändert"
                .to_owned(),
        )),
    }
}

/// Prüft jedes Modell nach dem Umschalten: abgeschaltet verhindert,
/// abgekündigt warnt.
fn check_lifecycle(draft: &mut Draft<'_>, state: &State, plan: &PresetPlan) {
    for effect in &plan.effects {
        let row = &effect.after;
        let (Some(provider), Some(model)) = (&row.provider, &row.model) else {
            continue;
        };
        let Some(provider) = provider_named(state, provider) else {
            continue;
        };
        let id = resolve_id(state, &provider.name, model);
        // Hier wählt das Programm selbst ein schnelles Modell; niemand hat es
        // gespeichert.
        let derived = matches!(
            row.role,
            ModelRole::AutoClassifier | ModelRole::WorkDriverJudge
        ) && effect.worker.is_none()
            && row.source != RoleModelSource::Explicit;
        match draft.lifecycle(provider, &id) {
            Ok(Some(warning)) => draft.warn(warning),
            Ok(None) => {}
            Err(retired) if derived => draft.warn(retired.text()),
            Err(retired) => draft.block(retired),
        }
    }
}

/// Jeder nach dem Umschalten gespeicherte Verweis als Anbieter und Modell: die
/// Werte der Zusammenstellung über denen aus Home.
fn stored_references(state: &State, preset: &RolePreset) -> Result<Vec<(String, String)>, OpError> {
    let invalid = || unreadable(&state.home_config.path);
    let home: Table = toml::from_str(state.home_config.text.as_deref().unwrap_or_default())
        .map_err(|_| invalid())?;
    let mut values = BTreeMap::new();
    for key in FIELD_TABLE
        .iter()
        .map(|entry| entry.path)
        .filter(|path| preset_key_allowed(path))
    {
        let value = match key.split_once('.') {
            None => home.get(key),
            Some((section, field)) => home.get(section).and_then(|section| section.get(field)),
        };
        if let Some(value) = value {
            let value = value
                .clone()
                .try_into::<PresetValue>()
                .map_err(|_| invalid())?;
            values.insert(key.to_owned(), value);
        }
    }
    values.extend(preset.values.clone());

    let text = |key: &str| match values.get(key) {
        Some(PresetValue::Text(text)) => Some(text.trim()).filter(|text| !text.is_empty()),
        _ => None,
    };
    let default_provider = text("default_provider");
    let uia_provider = text("uia_provider");
    let mut found = Vec::new();
    let mut add = |provider: Option<&str>, model: &str| {
        let provider = provider
            .map(str::to_owned)
            .or_else(|| owner_of(state, model, &[]));
        found.extend(provider.map(|provider| (provider, model.to_owned())));
    };

    if let Some(model) = text("default_model") {
        add(default_provider, model);
    }
    if let Some(model) = text("uia_model") {
        add(uia_provider, model);
    }
    if let Some(model) = text("uia_worker_model") {
        let owner = owner_of(state, model, &[uia_provider, default_provider]);
        add(owner.as_deref(), model);
    }
    for (key, value) in &values {
        match value {
            PresetValue::Text(raw) if key.starts_with("uia_worker_models.") => {
                if let Some(UiaWorkerModelChoice::Fixed { provider, model }) =
                    UiaWorkerModelChoice::parse(raw)
                {
                    add(Some(&provider), &model);
                }
            }
            PresetValue::Choice(choice) => {
                if let Some(model) = choice.model.as_deref().map(str::trim)
                    && !model.is_empty()
                {
                    add(choice.provider.as_deref().or(default_provider), model);
                }
            }
            PresetValue::Text(_) | PresetValue::Flag(_) => {}
        }
    }
    if let Some(raw) = text("session.title_model") {
        // Beschrieben ist `anbieter/modell`, gesucht wird der ganze Text bei
        // `default_provider`: beide Lesarten zählen.
        if let Some((provider, model)) = raw.split_once('/')
            && let Some(provider) = provider_named(state, provider.trim())
            && known_id(state, &provider.name, model.trim()).is_some()
        {
            add(Some(&provider.name), model.trim());
        }
        add(default_provider, raw);
    }
    Ok(found)
}

/// Der Anbieter `name` (Schlüssel oder `name`), wie bei der Prüfung in
/// `plan_preset`.
fn provider_named<'s>(state: &'s State, name: &str) -> Option<&'s ProviderToml> {
    let providers = &state.config.providers;
    providers
        .get(name)
        .or_else(|| providers.values().find(|provider| provider.name == name))
}

/// Anbieter eines Verweises, der keinen nennt: der einzige, der das Modell
/// anbietet, bei mehreren der erste aus `preferred`, der dazugehört.
fn owner_of(state: &State, model: &str, preferred: &[Option<&str>]) -> Option<String> {
    let mut owners = catalog_providers_of(&state.config, model);
    if owners.is_empty() {
        owners = state
            .config
            .providers
            .values()
            .filter(|provider| provider.models.iter().any(|id| id == model))
            .map(|provider| provider.name.clone())
            .collect();
    }
    if owners.len() <= 1 {
        return owners.into_iter().next();
    }
    preferred
        .iter()
        .flatten()
        .filter_map(|name| provider_named(state, name))
        .map(|provider| provider.name.clone())
        .find(|name| owners.contains(name))
}

/// Die Modell-ID hinter einem Namen oder Alias; ein unbekannter Name bleibt.
fn resolve_id(state: &State, provider: &str, name: &str) -> String {
    known_id(state, provider, name).unwrap_or_else(|| name.to_owned())
}

/// Die Modell-ID hinter einem Namen oder Alias, wenn der Anbieter sie kennt.
fn known_id(state: &State, provider: &str, name: &str) -> Option<String> {
    if state.knows(&ModelRef::new(provider, name)) {
        return Some(name.to_owned());
    }
    state
        .config
        .models_of(provider)
        .into_iter()
        .find(|model| model.aliases.iter().any(|alias| alias == name))
        .map(|model| model.id.clone())
}

fn unknown(name: &str) -> OpError {
    OpError::InvalidArguments(format!(
        "Unbekannte Zusammenstellung '{}'",
        name.escape_debug()
    ))
}

fn not_understood(name: &str) -> OpError {
    OpError::InvalidArguments(format!(
        "Diese Version versteht die Zusammenstellung '{}' nicht",
        name.escape_debug()
    ))
}
