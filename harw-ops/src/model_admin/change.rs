//! Aufnehmen, Bearbeiten, Entfernen und die Listenregeln.
//!
//! # Regel
//! - Eigene Werte und Listenregeln stehen allein in `model-prefs.toml`; eine
//!   Modelldatei wird dafür nie angefasst.
//! - Ein benutztes Modell wird nur entfernt, wenn der Aufrufer Ersatz nennt.
//!   Umgeschrieben werden dann allein Rollen im Profil; was danach noch auf
//!   das Modell zeigt, verhindert die Änderung weiter.
//! - Wer entfernt, hinterlässt im Profil einen Eintrag ohne eigene Werte.
//!   Daran erkennt ein Scan, dass er das Modell nicht wieder aufnehmen soll.

use std::collections::BTreeSet;

use harw_config::{
    ModelField, ModelRef, ModelUsage, ModelUse, ModelVisibility, OwnModelPrefs, ProviderPrefs,
    ProviderToml, ResolvedConfig, RoleEffect, RoleOrigin, UseLayer, is_visible, preset_key_allowed,
    provider_is_logged_in, resolve_role_models,
};
use harw_operations::OpError;
use toml::{Table, Value};

use super::draft::{Draft, list_of};
use super::state::State;
use super::types::{Blocked, OwnValues, VisibilityRule, model_text};
use super::uses::stored;

/// Höchstlänge einer Modell-ID, wie in `model-prefs.toml`.
const MAX_ID_BYTES: usize = 512;

const FIELDS: [ModelField; 8] = [
    ModelField::Name,
    ModelField::Aliases,
    ModelField::ContextWindow,
    ModelField::MaxTokens,
    ModelField::ImageInput,
    ModelField::ToolCalling,
    ModelField::Reasoning,
    ModelField::DefaultReasoningEffort,
];

/// Schlüssel eines eigenen Werts in `model-prefs.toml`.
pub(super) fn field_key(field: ModelField) -> &'static str {
    match field {
        ModelField::Name => "name",
        ModelField::Aliases => "aliases",
        ModelField::ContextWindow => "context_window",
        ModelField::MaxTokens => "max_tokens",
        ModelField::ImageInput => "image_input",
        ModelField::ToolCalling => "tool_calling",
        ModelField::Reasoning => "reasoning",
        ModelField::DefaultReasoningEffort => "default_reasoning_effort",
    }
}

/// Ob `id` als Modell-ID taugt: nicht leer, ohne Rand-Leerzeichen und
/// Steuerzeichen, nicht zu lang.
pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.trim() == id
        && id.len() <= MAX_ID_BYTES
        && !id.chars().any(char::is_control)
}

fn require_valid_id(id: &str) -> Result<(), OpError> {
    if valid_id(id) {
        return Ok(());
    }
    Err(OpError::InvalidArguments(
        "Die Modell-ID ist leer, zu lang oder enthält unzulässige Zeichen".to_owned(),
    ))
}

pub(super) fn add(
    draft: &mut Draft<'_>,
    target: &ModelRef,
    values: &OwnValues,
) -> Result<(), OpError> {
    let state = draft.state;
    require_valid_id(&target.id)?;
    let provider = state.provider(&target.provider)?;
    if !provider.enabled {
        return Err(OpError::InvalidArguments(format!(
            "Anbieter '{}' ist ausgeschaltet",
            target.provider
        )));
    }
    match draft.lifecycle(provider, &target.id) {
        Ok(Some(warning)) => draft.warn(warning),
        Ok(None) => {}
        Err(retired) => draft.warn(retired.text()),
    }

    if !state.config.model_files.contains_key(target)
        && !draft.create_model(target, Vec::new(), Vec::new())?
    {
        return Err(OpError::Execution(format!(
            "Der Platz für die Datei von '{}' ist schon belegt; nichts geändert",
            model_text(target)
        )));
    }

    // Eine leere Liste erlaubt alles und bleibt leer.
    if !provider.models.is_empty() && !provider.models.contains(&target.id) {
        let mut list = provider.models.clone();
        list.push(target.id.clone());
        if let Some(open) = draft.provider_list(&target.provider)? {
            open.edit(
                format!("Zulassungsliste: '{}' am Ende ergänzt", target.id),
                |doc| doc.set_list("models", &list),
            )?;
        }
    }

    let set = value_fields(values)?;
    if set.is_empty() {
        if state.is_marked_removed(target)
            && let Some(open) = draft.prefs()?
        {
            open.edit(
                format!("Vermerk über das Entfernen von '{}' gelöscht", target.id),
                |doc| match own_entry(doc, target) {
                    Some(index) => doc.remove_entry("model", index),
                    None => Ok(()),
                },
            )?;
        }
    } else {
        check_aliases(draft, target, values, &BTreeSet::new())?;
        write_values(draft, target, set, &BTreeSet::new())?;
    }

    let rules = state.rules(&target.provider);
    if !is_visible(&rules, &target.id, false, false) {
        draft.warn(format!(
            "Die Listenregel von '{}' blendet '{}' aus",
            target.provider, target.id
        ));
    }
    Ok(())
}

pub(super) fn edit(
    draft: &mut Draft<'_>,
    target: &ModelRef,
    values: &OwnValues,
    reset: &BTreeSet<ModelField>,
) -> Result<(), OpError> {
    let state = draft.state;
    state.require_known(target)?;
    let set = value_fields(values)?;
    if set.is_empty() && reset.is_empty() {
        return Err(OpError::InvalidArguments(
            "Keine Änderung angegeben".to_owned(),
        ));
    }
    if let Some((field, _)) = set.iter().find(|(field, _)| reset.contains(field)) {
        return Err(OpError::InvalidArguments(format!(
            "'{}' kann nicht zugleich gesetzt und zurückgesetzt werden",
            field_key(*field)
        )));
    }
    check_aliases(draft, target, values, reset)?;
    write_values(draft, target, set, reset)?;
    if let Some(home) = state.home_prefs.parsed.model(target) {
        for field in home.own_fields().intersection(reset) {
            draft.warn(format!(
                "'{}' ist auch in Home festgelegt; der Wert von dort gilt weiter",
                field_key(*field)
            ));
        }
    }
    draft.mark_seen(&target.provider, std::slice::from_ref(&target.id))
}

/// Die gesetzten Werte als TOML, in fester Reihenfolge.
fn value_fields(values: &OwnValues) -> Result<Vec<(ModelField, Value)>, OpError> {
    let mut fields = Vec::new();
    for field in FIELDS {
        let value = match field {
            ModelField::Name => values.name.clone().map(Value::String),
            ModelField::Aliases => values.aliases.as_deref().map(super::document::text_list),
            ModelField::ContextWindow => number(field, values.context_window)?,
            ModelField::MaxTokens => number(field, values.max_tokens)?,
            ModelField::ImageInput => values.image_input.map(Value::Boolean),
            ModelField::ToolCalling => values.tool_calling.map(Value::Boolean),
            ModelField::Reasoning => values.reasoning.map(Value::Boolean),
            ModelField::DefaultReasoningEffort => values
                .default_reasoning_effort
                .map(|effort| Value::String(effort.to_string())),
        };
        if let Some(value) = value {
            fields.push((field, value));
        }
    }
    Ok(fields)
}

/// Eine Token-Zahl. Null ist nicht „unbekannt“, dafür fehlt der Wert.
fn number(field: ModelField, value: Option<u64>) -> Result<Option<Value>, OpError> {
    let Some(value) = value else {
        return Ok(None);
    };
    token_value(value).map(Some).ok_or_else(|| {
        OpError::InvalidArguments(format!(
            "'{}' muss größer als null und darstellbar sein",
            field_key(field)
        ))
    })
}

/// `value` als TOML-Zahl; `None` bei null oder Überlauf.
pub(super) fn token_value(value: u64) -> Option<Value> {
    i64::try_from(value)
        .ok()
        .filter(|value| *value > 0)
        .map(Value::Integer)
}

fn own_entry(doc: &super::document::Document, target: &ModelRef) -> Option<usize> {
    doc.entry(
        "model",
        &[
            ("provider", target.provider.as_str()),
            ("id", target.id.as_str()),
        ],
    )
}

fn entry_head(target: &ModelRef) -> Vec<(&'static str, Value)> {
    vec![
        ("provider", Value::String(target.provider.clone())),
        ("id", Value::String(target.id.clone())),
    ]
}

/// Setzt und entfernt eigene Werte im Profil. Fällt der letzte weg,
/// verschwindet der Eintrag.
fn write_values(
    draft: &mut Draft<'_>,
    target: &ModelRef,
    set: Vec<(ModelField, Value)>,
    reset: &BTreeSet<ModelField>,
) -> Result<(), OpError> {
    let current = draft
        .state
        .profile_prefs
        .parsed
        .model(target)
        .map(OwnModelPrefs::own_fields)
        .unwrap_or_default();
    let reset: Vec<ModelField> = reset.intersection(&current).copied().collect();
    if set.is_empty() && reset.is_empty() {
        return Ok(());
    }
    let mut parts: Vec<String> = Vec::new();
    if !set.is_empty() {
        let names: Vec<&str> = set.iter().map(|(field, _)| field_key(*field)).collect();
        parts.push(format!("gesetzt {}", names.join(", ")));
    }
    if !reset.is_empty() {
        let names: Vec<&str> = reset.iter().map(|field| field_key(*field)).collect();
        parts.push(format!("zurückgesetzt {}", names.join(", ")));
    }
    let Some(open) = draft.prefs()? else {
        return Ok(());
    };
    open.edit(
        format!(
            "Eigene Werte von '{}': {}",
            model_text(target),
            parts.join("; ")
        ),
        |doc| {
            let index = match own_entry(doc, target) {
                Some(index) => index,
                None => doc.push_entry("model", entry_head(target))?,
            };
            for (field, value) in set {
                doc.set_in_entry("model", index, field_key(field), Some(value))?;
            }
            for field in reset {
                doc.set_in_entry("model", index, field_key(field), None)?;
            }
            if doc.entry_fields("model", index).len() <= 2 {
                doc.remove_entry("model", index)?;
            }
            Ok(())
        },
    )
}

/// Prüft neue Aliase: keine Verwechslung mit einem anderen Modell des
/// Anbieters, und kein gespeicherter Verweis darf sein Ziel verlieren.
fn check_aliases(
    draft: &mut Draft<'_>,
    target: &ModelRef,
    values: &OwnValues,
    reset: &BTreeSet<ModelField>,
) -> Result<(), OpError> {
    let state = draft.state;
    if let Some(aliases) = &values.aliases {
        for alias in aliases {
            let clash = state
                .known_ids(&target.provider)
                .iter()
                .any(|id| id == alias && *id != target.id)
                || state
                    .config
                    .models_of(&target.provider)
                    .into_iter()
                    .any(|model| model.id != target.id && model.aliases.contains(alias));
            if clash {
                return Err(OpError::InvalidArguments(format!(
                    "Der Alias '{}' gehört schon zu einem anderen Modell von '{}'",
                    alias.escape_debug(),
                    target.provider
                )));
            }
        }
    }

    let Some(entry) = state.config.model_index.get(target) else {
        return Ok(());
    };
    let after = match &values.aliases {
        Some(aliases) => aliases.clone(),
        None if reset.contains(&ModelField::Aliases) => state
            .home_prefs
            .parsed
            .model(target)
            .and_then(|own| own.aliases.clone())
            .unwrap_or_else(|| entry.reported.aliases.clone()),
        None => return Ok(()),
    };
    // Nur ein wegfallender Alias kann einen Verweis ins Leere laufen lassen.
    if entry
        .effective
        .aliases
        .iter()
        .all(|alias| after.contains(alias))
    {
        return Ok(());
    }
    let mut candidate = state.config.clone();
    if let Some(entry) = candidate.model_index.get_mut(target) {
        entry.effective.aliases = after.clone();
    }
    for model in candidate.models.values_mut() {
        if model.provider == target.provider && model.id == target.id {
            model.aliases = after.clone();
        }
    }
    let uses = draft.sources.all(state, &candidate, state.profile_text())?;
    // Eine Stelle kann mehrere Verweise enthalten; verglichen wird deshalb
    // alles, was sie meint.
    let meant = |list: &[ModelUsage], usage: &ModelUsage| -> Vec<BTreeSet<ModelRef>> {
        stored(list, target)
            .into_iter()
            .filter(|other| other.usage == usage.usage && other.place == usage.place)
            .map(|other| other.targets)
            .collect()
    };
    let lost: Vec<ModelUsage> = stored(&draft.uses, target)
        .into_iter()
        .filter(|usage| meant(&uses, usage) != meant(&draft.uses, usage))
        .collect();
    for usage in lost {
        draft.block(Blocked::Used(usage));
    }
    Ok(())
}

pub(super) fn remove(
    draft: &mut Draft<'_>,
    target: &ModelRef,
    replacement: Option<&ModelRef>,
) -> Result<(), OpError> {
    let state = draft.state;
    require_valid_id(&target.id)?;
    let provider = state.provider(&target.provider)?;
    let listed = provider.models.contains(&target.id);
    let own = state.profile_prefs.parsed.model(target);
    let has_values = own.is_some_and(|own| !own.own_fields().is_empty());
    let has_files = state.config.model_files.contains_key(target);
    let rules = state.rules(&target.provider);
    let in_lists = ["favorites", "order", "new", "models"]
        .iter()
        .any(|field| list_of(&rules, field).is_some_and(|list| list.contains(&target.id)));

    if !listed && !has_values && !has_files && !in_lists {
        if state.is_marked_removed(target) {
            draft.warn(format!("'{}' ist schon entfernt", model_text(target)));
            return Ok(());
        }
        // Auch der Rest eines unterbrochenen Entfernens sieht so aus: es fehlt
        // nur noch der Vermerk.
        draft.warn(format!(
            "'{}' ist nicht bekannt; es wird nur vermerkt, dass ein Scan es nicht aufnimmt",
            model_text(target)
        ));
    }

    let uses = match replacement {
        Some(replacement) => replace(draft, std::slice::from_ref(target), replacement)?,
        None => draft.uses.clone(),
    };
    draft.block_uses(&uses, target);
    draft.block_unreadable();
    draft.warn(
        "Andere laufende Prozesse und andere Profile werden nicht auf Verwendungen geprüft"
            .to_owned(),
    );

    if listed {
        drop_from_allowlist(draft, provider, &target.id)?;
    }
    let (deleted, kept) = draft.delete_files(target)?;
    if kept > 0 {
        draft.warn(format!(
            "'{}' bleibt bekannt, weil Dateien außerhalb des Profils stehen bleiben",
            model_text(target)
        ));
        if deleted == 0 && !listed && !has_values {
            let path = state
                .config
                .model_files
                .get(target)
                .and_then(|files| files.last())
                .cloned();
            draft.block(Blocked::HomeLayer { path });
        }
    }

    let id = std::slice::from_ref(&target.id);
    draft.drop_from_list(&target.provider, "favorites", id, "Favoriten")?;
    draft.drop_from_list(&target.provider, "order", id, "Reihenfolge")?;
    draft.drop_from_list(&target.provider, "new", id, "Neue Modelle")?;
    if rules
        .models
        .as_ref()
        .is_some_and(|models| models.contains(&target.id))
    {
        let rule = without(&rules, id);
        write_rule(draft, &target.provider, &rule)?;
    }
    if (own.is_none() || has_values)
        && let Some(open) = draft.prefs()?
    {
        open.edit(
            format!(
                "Eigene Werte von '{}' entfernt; Vermerk, dass ein Scan es nicht wieder aufnimmt",
                model_text(target)
            ),
            |doc| {
                let Some(index) = own_entry(doc, target) else {
                    return doc.push_entry("model", entry_head(target)).map(|_| ());
                };
                for field in doc.entry_fields("model", index) {
                    if field != "provider" && field != "id" {
                        doc.set_in_entry("model", index, &field, None)?;
                    }
                }
                Ok(())
            },
        )?;
    }
    draft.warn(format!(
        "Ein Scan nimmt '{}' nicht wieder auf, ausdrückliches Hinzufügen schon",
        target.id
    ));
    Ok(())
}

/// Nimmt eine ID aus der Zulassungsliste. Der letzte Eintrag bleibt immer: eine
/// leere Liste hieße „alles erlaubt“.
fn drop_from_allowlist(
    draft: &mut Draft<'_>,
    provider: &ProviderToml,
    id: &str,
) -> Result<(), OpError> {
    let list: Vec<String> = provider
        .models
        .iter()
        .filter(|model| *model != id)
        .cloned()
        .collect();
    let Some(first) = list.first() else {
        draft.block(Blocked::LastAllowed);
        return Ok(());
    };
    let was_first = provider.models.first().is_some_and(|model| model == id);
    let Some(open) = draft.provider_list(&provider.name)? else {
        return Ok(());
    };
    open.edit(format!("Zulassungsliste: ohne '{id}'"), |doc| {
        doc.set_list("models", &list)
    })?;
    if was_first {
        draft.warn(format!(
            "Erstes Modell von '{}' und damit seine Vorgabe ist danach '{first}'",
            provider.name
        ));
    }
    Ok(())
}

/// Setzt `replacement` an die Stelle von `targets` und liefert die
/// Verwendungen danach. Ist der Ersatz nicht nutzbar, bleibt alles, wie es
/// ist.
fn replace(
    draft: &mut Draft<'_>,
    targets: &[ModelRef],
    replacement: &ModelRef,
) -> Result<Vec<ModelUsage>, OpError> {
    let state = draft.state;
    if let Err(reason) = usable_replacement(draft, targets, replacement) {
        draft.block(reason);
        return Ok(draft.uses.clone());
    }
    if let Some(provider) = state.config.providers.get(&replacement.provider) {
        draft.refuse_retired(provider, &replacement.id);
    }

    let mut places = BTreeSet::new();
    let mut test_model = false;
    for target in targets {
        for usage in stored(&draft.uses, target) {
            if let ModelUse::TestModel(owner) = &usage.usage {
                test_model |= *owner == target.provider && replacement.provider == target.provider;
            } else if usage.layer == Some(UseLayer::Profile) && preset_key_allowed(&usage.place) {
                places.insert(usage.place);
            }
        }
    }

    let mut candidate = state.config.clone();
    let mut profile = state.profile_text().to_owned();
    if !places.is_empty()
        && let Some(open) = draft.config()?
    {
        for place in &places {
            let fields = role_fields(place, replacement);
            open.edit(format!("{place}: {}", model_text(replacement)), |doc| {
                for (key, value) in fields {
                    doc.set(&key, value)?;
                }
                Ok(())
            })?;
        }
        profile = open.text()?;
        candidate = state.candidate(&profile)?;
        draft.effects = changed_roles(&state.config, &candidate);
    }
    if test_model {
        draft.set_rule_field(
            &replacement.provider,
            "test_model",
            Some(Value::String(replacement.id.clone())),
            format!("Testmodell: '{}'", replacement.id),
        )?;
        for rules in &mut candidate.model_prefs.providers {
            if rules.name == replacement.provider {
                rules.test_model = Some(replacement.id.clone());
            }
        }
    }
    draft.sources.all(state, &candidate, &profile)
}

fn usable_replacement(
    draft: &Draft<'_>,
    targets: &[ModelRef],
    replacement: &ModelRef,
) -> Result<(), Blocked> {
    let state = draft.state;
    let refuse = |reason: &str| Err(Blocked::Replacement(reason.to_owned()));
    if targets.contains(replacement) {
        return refuse("es ist das betroffene Modell selbst");
    }
    let Some(provider) = state.config.providers.get(&replacement.provider) else {
        return refuse("der Anbieter ist nicht bekannt");
    };
    if !provider.enabled {
        return refuse("der Anbieter ist ausgeschaltet");
    }
    if !provider_is_logged_in(&state.config, &provider.name) {
        return Err(Blocked::NotLoggedIn(provider.name.clone()));
    }
    if !state.knows(replacement) {
        return refuse("das Modell ist nicht bekannt");
    }
    if !provider.models.is_empty() && !provider.models.contains(&replacement.id) {
        return refuse("es steht nicht in der Zulassungsliste seines Anbieters");
    }
    draft.lifecycle(provider, &replacement.id).map(|_| ())
}

/// Schlüssel und Werte, die `place` auf `model` umstellen. Anbieter und Modell
/// einer Wahl wechseln immer zusammen.
fn role_fields(place: &str, model: &ModelRef) -> Vec<(String, Value)> {
    let provider = Value::String(model.provider.clone());
    let id = Value::String(model.id.clone());
    match place {
        "default_provider" | "default_model" => vec![
            ("default_provider".to_owned(), provider),
            ("default_model".to_owned(), id),
        ],
        "uia_provider" | "uia_model" => vec![
            ("uia_provider".to_owned(), provider),
            ("uia_model".to_owned(), id),
        ],
        "uia_worker_model" => vec![(place.to_owned(), id)],
        _ if place.starts_with("internal_models.") => {
            let mut choice = Table::new();
            choice.insert("provider".to_owned(), provider);
            choice.insert("model".to_owned(), id);
            vec![(place.to_owned(), Value::Table(choice))]
        }
        _ if place == "session.title_model" || place.starts_with("uia_worker_models.") => {
            vec![(place.to_owned(), Value::String(model_text(model)))]
        }
        _ => Vec::new(),
    }
}

/// Rollen, deren wirksames Modell sich ändert.
fn changed_roles(before: &ResolvedConfig, after: &ResolvedConfig) -> Vec<RoleEffect> {
    resolve_role_models(before)
        .into_iter()
        .zip(resolve_role_models(after))
        .filter(|(before, after)| before.provider != after.provider || before.model != after.model)
        .map(|(before, after)| RoleEffect {
            worker: None,
            before,
            after,
            origin: RoleOrigin::Preset,
        })
        .collect()
}

pub(super) fn show(
    draft: &mut Draft<'_>,
    provider: &str,
    models: &[String],
) -> Result<(), OpError> {
    require_models(draft.state, provider, models)?;
    let rules = draft.state.rules(provider);
    let current = rules.models.clone().unwrap_or_default();
    let rule = match rules.visibility.unwrap_or_default() {
        ModelVisibility::All => VisibilityRule::All,
        ModelVisibility::Only => VisibilityRule::Only(joined(current, models)),
        ModelVisibility::Except => VisibilityRule::Except(
            current
                .into_iter()
                .filter(|id| !models.contains(id))
                .collect(),
        ),
    };
    write_rule(draft, provider, &rule)?;
    draft.mark_seen(provider, models)
}

pub(super) fn hide(
    draft: &mut Draft<'_>,
    provider: &str,
    models: &[String],
    replacement: Option<&ModelRef>,
) -> Result<(), OpError> {
    require_models(draft.state, provider, models)?;
    let targets: Vec<ModelRef> = models
        .iter()
        .map(|id| ModelRef::new(provider, id.as_str()))
        .collect();
    let uses = match replacement {
        Some(replacement) => replace(draft, &targets, replacement)?,
        None => draft.uses.clone(),
    };
    // Ausblenden nimmt nichts weg: ein benutztes Modell bleibt sichtbar, bis
    // es niemand mehr benutzt, und eine fehlende Quelle ist nur ein Hinweis.
    for target in &targets {
        if !stored(&uses, target).is_empty() {
            draft.warn(format!(
                "'{}' wird benutzt und bleibt deshalb trotz der Regel sichtbar",
                target.id
            ));
        }
    }
    let sources = draft.sources;
    for source in &sources.unreadable {
        draft.warn(format!(
            "Verwendungen sind unvollständig, nicht lesbar oder nicht verfügbar: {source}"
        ));
    }
    let rules = draft.state.rules(provider);
    let current = rules.models.clone().unwrap_or_default();
    let rule = match rules.visibility.unwrap_or_default() {
        ModelVisibility::All => VisibilityRule::Except(joined(Vec::new(), models)),
        ModelVisibility::Only => VisibilityRule::Only(
            current
                .into_iter()
                .filter(|id| !models.contains(id))
                .collect(),
        ),
        ModelVisibility::Except => VisibilityRule::Except(joined(current, models)),
    };
    write_rule(draft, provider, &rule)?;
    draft.mark_seen(provider, models)
}

pub(super) fn set_rule(
    draft: &mut Draft<'_>,
    provider: &str,
    rule: &VisibilityRule,
) -> Result<(), OpError> {
    draft.state.provider(provider)?;
    let rule = match rule {
        VisibilityRule::All => VisibilityRule::All,
        VisibilityRule::Only(models) => {
            require_all_known(draft.state, provider, models)?;
            VisibilityRule::Only(joined(Vec::new(), models))
        }
        VisibilityRule::Except(models) => {
            require_all_known(draft.state, provider, models)?;
            VisibilityRule::Except(joined(Vec::new(), models))
        }
    };
    let after = rule_prefs(provider, &rule);
    for id in draft.state.known_ids(provider) {
        let target = ModelRef::new(provider, id.as_str());
        if !is_visible(&after, &id, false, false) && !stored(&draft.uses, &target).is_empty() {
            draft.warn(format!(
                "'{id}' wird benutzt und bleibt deshalb trotz der Regel sichtbar"
            ));
        }
    }
    write_rule(draft, provider, &rule)
}

pub(super) fn mark_seen(
    draft: &mut Draft<'_>,
    provider: &str,
    models: &[String],
) -> Result<(), OpError> {
    draft.state.provider(provider)?;
    let new = draft.state.rules(provider).new.unwrap_or_default();
    if models.is_empty() {
        return draft.mark_seen(provider, &new);
    }
    let known = draft.state.known_ids(provider);
    if let Some(id) = models
        .iter()
        .find(|id| !new.contains(id) && !known.contains(*id))
    {
        return Err(unknown_model(provider, id));
    }
    draft.mark_seen(provider, models)
}

pub(super) fn favorite(draft: &mut Draft<'_>, target: &ModelRef, on: bool) -> Result<(), OpError> {
    draft.state.require_known(target)?;
    let mut list = draft
        .state
        .rules(&target.provider)
        .favorites
        .unwrap_or_default();
    if on && !list.contains(&target.id) {
        list.push(target.id.clone());
        let detail = format!("Favoriten: mit '{}'", target.id);
        draft.write_list(&target.provider, "favorites", &list, detail)?;
    } else if !on {
        let id = std::slice::from_ref(&target.id);
        draft.drop_from_list(&target.provider, "favorites", id, "Favoriten")?;
    }
    draft.mark_seen(&target.provider, std::slice::from_ref(&target.id))
}

/// Verschiebt ein Modell innerhalb seiner Gruppe. `order` bekommt nur so viele
/// Einträge, wie nötig sind; der Rest bleibt alphabetisch.
pub(super) fn move_to(
    draft: &mut Draft<'_>,
    target: &ModelRef,
    position: usize,
) -> Result<(), OpError> {
    let state = draft.state;
    state.require_known(target)?;
    let rules = state.rules(&target.provider);
    let (favorites, rest) = sorted_ids(state, &target.provider);
    let detail = |label: &str| format!("{label}: '{}' verschoben", target.id);
    if favorites.contains(&target.id) {
        let mut list = moved(favorites, &target.id, position);
        // Einträge ohne bekanntes Modell stehen in keiner Ansicht, bleiben
        // aber erhalten.
        list = joined(list, rules.favorites.as_deref().unwrap_or_default());
        if rules.favorites.as_ref() == Some(&list) {
            return Ok(());
        }
        return draft.write_list(&target.provider, "favorites", &list, detail("Favoriten"));
    }
    let list = moved(rest.clone(), &target.id, position);
    if list == rest {
        return Ok(());
    }
    let needed = (0..list.len())
        .find(|start| list[*start..].is_sorted())
        .unwrap_or(list.len());
    let mut order = list[..needed].to_vec();
    let known: BTreeSet<&String> = list.iter().collect();
    order.extend(
        rules
            .order
            .iter()
            .flatten()
            .filter(|id| !known.contains(*id))
            .cloned(),
    );
    draft.write_list(&target.provider, "order", &order, detail("Reihenfolge"))
}

pub(super) fn set_test_model(draft: &mut Draft<'_>, target: &ModelRef) -> Result<(), OpError> {
    let state = draft.state;
    state.require_known(target)?;
    draft.refuse_retired(state.provider(&target.provider)?, &target.id);
    if state.rules(&target.provider).test_model.as_ref() == Some(&target.id) {
        return Ok(());
    }
    draft.set_rule_field(
        &target.provider,
        "test_model",
        Some(Value::String(target.id.clone())),
        format!("Testmodell: '{}'", target.id),
    )
}

/// Anzeigereihenfolge der bekannten Modelle: Favoriten, dann der Rest, dort
/// zuerst `order` und danach alphabetisch.
pub(super) fn sorted_ids(state: &State, provider: &str) -> (Vec<String>, Vec<String>) {
    let mut known = state.known_ids(provider);
    let rules = state.rules(provider);
    let favorites: Vec<String> = rules
        .favorites
        .unwrap_or_default()
        .into_iter()
        .filter(|id| known.remove(id))
        .collect();
    let mut rest: Vec<String> = rules
        .order
        .unwrap_or_default()
        .into_iter()
        .filter(|id| known.remove(id))
        .collect();
    rest.extend(known);
    (favorites, rest)
}

fn moved(mut list: Vec<String>, id: &str, position: usize) -> Vec<String> {
    list.retain(|item| item != id);
    list.insert(position.min(list.len()), id.to_owned());
    list
}

/// `list` und die noch fehlenden Einträge aus `more`, ohne Wiederholung.
fn joined(mut list: Vec<String>, more: &[String]) -> Vec<String> {
    for id in more {
        if !list.contains(id) {
            list.push(id.clone());
        }
    }
    list
}

fn unknown_model(provider: &str, id: &str) -> OpError {
    OpError::InvalidArguments(format!(
        "Unbekanntes Modell '{}' bei Anbieter '{provider}'",
        id.escape_debug()
    ))
}

fn require_all_known(state: &State, provider: &str, models: &[String]) -> Result<(), OpError> {
    let known = state.known_ids(provider);
    match models.iter().find(|id| !known.contains(*id)) {
        Some(id) => Err(unknown_model(provider, id)),
        None => Ok(()),
    }
}

fn require_models(state: &State, provider: &str, models: &[String]) -> Result<(), OpError> {
    state.provider(provider)?;
    if models.is_empty() {
        return Err(OpError::InvalidArguments(
            "Kein Modell angegeben".to_owned(),
        ));
    }
    require_all_known(state, provider, models)
}

/// Die Regel ohne `ids`.
fn without(rules: &ProviderPrefs, ids: &[String]) -> VisibilityRule {
    let models: Vec<String> = rules
        .models
        .iter()
        .flatten()
        .filter(|id| !ids.contains(*id))
        .cloned()
        .collect();
    match rules.visibility.unwrap_or_default() {
        ModelVisibility::All => VisibilityRule::All,
        ModelVisibility::Only => VisibilityRule::Only(models),
        ModelVisibility::Except => VisibilityRule::Except(models),
    }
}

fn rule_prefs(provider: &str, rule: &VisibilityRule) -> ProviderPrefs {
    let (visibility, models) = match rule {
        VisibilityRule::All => (ModelVisibility::All, None),
        VisibilityRule::Only(models) => (ModelVisibility::Only, Some(models.clone())),
        VisibilityRule::Except(models) => (ModelVisibility::Except, Some(models.clone())),
    };
    ProviderPrefs {
        name: provider.to_owned(),
        visibility: Some(visibility),
        models,
        ..ProviderPrefs::default()
    }
}

/// Schreibt Regel und Liste zusammen; beide bilden eine Einheit.
fn write_rule(draft: &mut Draft<'_>, provider: &str, rule: &VisibilityRule) -> Result<(), OpError> {
    let rules = draft.state.rules(provider);
    let wanted = rule_prefs(provider, rule);
    if rules.visibility.unwrap_or_default() == wanted.visibility.unwrap_or_default()
        && rules.models.as_deref().unwrap_or_default()
            == wanted.models.as_deref().unwrap_or_default()
    {
        return Ok(());
    }
    let (key, models) = match rule {
        VisibilityRule::All => ("all", None),
        VisibilityRule::Only(models) => ("only", Some(models)),
        VisibilityRule::Except(models) => ("except", Some(models)),
    };
    let label = match models {
        None => "Listenregel: alle sichtbar".to_owned(),
        Some(models) => format!("Listenregel: {key} [{}]", models.join(", ")),
    };
    draft.set_rule_field(
        provider,
        "visibility",
        Some(Value::String(key.to_owned())),
        label,
    )?;
    let in_profile = draft
        .state
        .profile_prefs
        .parsed
        .provider(provider)
        .is_some_and(|rules| rules.models.is_some());
    match models {
        Some(models) => draft.set_rule_field(
            provider,
            "models",
            Some(super::document::text_list(models)),
            format!("Liste der Regel: {} Einträge", models.len()),
        ),
        None if in_profile => draft.set_rule_field(
            provider,
            "models",
            None,
            "Liste der Regel entfernt".to_owned(),
        ),
        None => Ok(()),
    }
}
