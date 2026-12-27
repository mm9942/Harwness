//! Die Antwort eines Anbieters in Modelldateien übernehmen.
//!
//! # Regel
//! - Die Netzabfrage macht der Aufrufer; hier kommt nur ihr Ergebnis an.
//! - Geändert werden allein gemeldete Zahlen und die Werkzeug-Angabe. Eigene
//!   Werte, Namen, Aliase und Kommentare bleiben. Null heißt „unbekannt“.
//! - Eine leere oder gefilterte Antwort belegt nicht, dass ein Modell weg ist.
//! - Nichts wird von selbst entfernt oder in die Zulassungsliste aufgenommen,
//!   und ein von Hand entferntes Modell kommt nicht zurück.

use std::collections::BTreeSet;
use std::path::Path;

use harw_config::{ModelRef, ModelToml, ProviderToml};
use harw_operations::OpError;
use harw_provider_http::discovery::DiscoveredModel;
use toml::Value;

use super::change::{token_value, valid_id};
use super::draft::{Draft, file_name_fits};
use super::state::ProviderFile;
use super::types::{Blocked, ScanCoverage, ScanReport, ScanUpdate};
use super::uses::{implied, stored};

/// Längste Anzeige einer unbrauchbaren ID.
const MAX_REPORTED_ID_CHARS: usize = 80;

pub(super) struct Request<'r> {
    pub(super) provider: &'r str,
    pub(super) reported: &'r [DiscoveredModel],
    pub(super) coverage: ScanCoverage,
    pub(super) free_only: bool,
    pub(super) prune: bool,
}

pub(super) fn scan(draft: &mut Draft<'_>, request: &Request<'_>) -> Result<(), OpError> {
    let state = draft.state;
    let provider = state.provider(request.provider)?;
    let mut report = ScanReport::default();
    if request.reported.is_empty() {
        report.suggested = suggestions(provider, &state.known_ids(&provider.name));
        draft
            .warn("Der Anbieter hat keine Modelle gemeldet; das belegt nicht, dass Modelle fehlen");
        draft.scan = Some(report);
        return Ok(());
    }

    let mut seen = BTreeSet::new();
    let mut new = Vec::new();
    for model in request.reported {
        if !valid_id(&model.id) {
            report.skipped.push((
                model
                    .id
                    .escape_debug()
                    .take(MAX_REPORTED_ID_CHARS)
                    .collect(),
                "die ID ist nicht verwendbar".to_owned(),
            ));
            continue;
        }
        if !seen.insert(model.id.clone()) {
            continue;
        }
        let target = ModelRef::new(provider.name.as_str(), model.id.as_str());
        match state
            .config
            .model_files
            .get(&target)
            .and_then(|files| files.last())
        {
            Some(path) => refresh(draft, &target, path, model, &mut report)?,
            None if state.is_marked_removed(&target) => {
                report.removed_still_reported.push(model.id.clone());
            }
            None if request.free_only && !is_free(model) => {}
            None if !file_name_fits(&target) => {
                report.skipped.push((
                    model.id.clone(),
                    "die ID ergibt einen zu langen Dateinamen".to_owned(),
                ));
            }
            None => {
                if !draft.create_model(&target, reported_fields(model), Vec::new())? {
                    report.skipped.push((
                        model.id.clone(),
                        "der Platz für die Modelldatei ist schon belegt".to_owned(),
                    ));
                    continue;
                }
                report.added.push(model.id.clone());
                if !provider.models.contains(&model.id) {
                    new.push(model.id.clone());
                }
            }
        }
    }

    if request.coverage == ScanCoverage::Complete {
        report.missing = state
            .known_ids(&provider.name)
            .into_iter()
            .filter(|id| !seen.contains(id))
            .collect();
        if request.prune {
            prune(draft, provider, &mut report)?;
        }
    } else if request.prune {
        draft.warn("Die Antwort war gefiltert; deshalb wird nichts entfernt");
    }
    note_new(draft, provider, &new, &report.pruned)?;
    draft.scan = Some(report);
    Ok(())
}

/// Vermerkt neu gefundene Modelle und vergisst die gerade entfernten.
fn note_new(
    draft: &mut Draft<'_>,
    provider: &ProviderToml,
    added: &[String],
    pruned: &[String],
) -> Result<(), OpError> {
    let current = draft.state.rules(&provider.name).new.unwrap_or_default();
    let mut list: Vec<String> = current
        .iter()
        .filter(|id| !pruned.contains(*id))
        .cloned()
        .collect();
    for id in added {
        if !list.contains(id) {
            list.push(id.clone());
        }
    }
    if list == current {
        return Ok(());
    }
    let detail = format!("Neue Modelle: {}", list.join(", "));
    draft.write_list(&provider.name, "new", &list, detail)
}

/// Gleicht eine vorhandene Datei an die Meldung an.
fn refresh(
    draft: &mut Draft<'_>,
    target: &ModelRef,
    path: &Path,
    reported: &DiscoveredModel,
    report: &mut ScanReport,
) -> Result<(), OpError> {
    let state = draft.state;
    if let Some(reason) = state.foreign_file(path) {
        report.skipped.push((
            target.id.clone(),
            format!("die Datei '{}' {reason}", path.display()),
        ));
        return Ok(());
    }
    let Some(entry) = state.config.model_index.get(target) else {
        return Ok(());
    };
    let (fields, updates) = differences(&entry.reported, reported, has_tool_use(path));
    if fields.is_empty() {
        return Ok(());
    }
    let details = updates
        .iter()
        .map(|update| {
            format!(
                "{}: {} -> {}",
                update.field,
                update.before.as_deref().unwrap_or("unbekannt"),
                update.after
            )
        })
        .collect();
    draft.change_model(target, path, fields, details)?;
    report.updated.extend(updates);
    Ok(())
}

/// Felder, die sich durch die Meldung ändern. Ein engeres Ausgabelimit der
/// Datei wird nie angehoben.
fn differences(
    current: &ModelToml,
    reported: &DiscoveredModel,
    has_tool_use: bool,
) -> (Vec<(&'static str, Value)>, Vec<ScanUpdate>) {
    let mut fields = Vec::new();
    let mut updates = Vec::new();
    let mut set = |field: &'static str, before: Option<String>, after: String, value: Value| {
        fields.push((field, value));
        updates.push(ScanUpdate {
            id: current.id.clone(),
            field,
            before,
            after,
        });
    };
    let known = |value: Option<u64>| value.filter(|value| *value > 0);

    if let Some(context) = known(reported.context_length)
        && current.context_window != Some(context)
        && let Some(value) = token_value(context)
    {
        set(
            "context_window",
            known(current.context_window).map(|value| value.to_string()),
            context.to_string(),
            value,
        );
    }
    let limit = known(current.max_tokens)
        .into_iter()
        .chain(known(reported.max_output_tokens))
        .min();
    if let Some(limit) = limit
        && current.max_tokens != Some(limit)
        && let Some(value) = token_value(limit)
    {
        set(
            "max_tokens",
            known(current.max_tokens).map(|value| value.to_string()),
            limit.to_string(),
            value,
        );
    }
    if let Some(tools) = reported.supports_tools {
        let capabilities = &current.capabilities;
        if capabilities.tool_calling != Some(tools) {
            set(
                "capabilities.tool_calling",
                capabilities.tool_calling.map(|value| value.to_string()),
                tools.to_string(),
                Value::Boolean(tools),
            );
        }
        // Ein fehlendes `tool_use` heißt „nicht gemeldet“ und wird für ein Nein
        // nicht angelegt.
        if capabilities.tool_use != tools && (tools || has_tool_use) {
            set(
                "capabilities.tool_use",
                has_tool_use.then(|| capabilities.tool_use.to_string()),
                tools.to_string(),
                Value::Boolean(tools),
            );
        }
    }
    (fields, updates)
}

/// Ob die Datei `tool_use` ausdrücklich nennt.
fn has_tool_use(path: &Path) -> bool {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|text| toml::from_str::<toml::Table>(&text).ok())
        .is_some_and(|table| {
            table
                .get("capabilities")
                .and_then(|capabilities| capabilities.get("tool_use"))
                .is_some()
        })
}

/// Felder einer neuen Modelldatei; nur, was wirklich gemeldet ist.
fn reported_fields(model: &DiscoveredModel) -> Vec<(&'static str, Value)> {
    let mut fields = Vec::new();
    if let Some(value) = model.context_length.and_then(token_value) {
        fields.push(("context_window", value));
    }
    if let Some(value) = model.max_output_tokens.and_then(token_value) {
        fields.push(("max_tokens", value));
    }
    if let Some(tools) = model.supports_tools {
        fields.push(("capabilities.tool_calling", Value::Boolean(tools)));
        if tools {
            fields.push(("capabilities.tool_use", Value::Boolean(true)));
        }
    }
    fields
}

/// Entfernt nicht mehr gemeldete Modelle. Behalten wird alles, was benutzt
/// wird, auch nur abgeleitet, und der letzte Eintrag der Zulassungsliste. Sind
/// nicht alle Verwendungen lesbar, bleibt alles.
fn prune(
    draft: &mut Draft<'_>,
    provider: &ProviderToml,
    report: &mut ScanReport,
) -> Result<(), OpError> {
    let state = draft.state;
    if !draft.sources.unreadable.is_empty() {
        draft.warn(format!(
            "Verwendungen sind nicht vollständig lesbar ({}); nichts wird entfernt",
            draft.sources.unreadable.join(", ")
        ));
        report.kept_in_use = report
            .missing
            .iter()
            .map(|id| (id.clone(), Vec::new()))
            .collect();
        return Ok(());
    }
    let list_is_editable = matches!(
        state.provider_file(&provider.name)?,
        ProviderFile::Profile { .. }
    );
    let mut list = provider.models.clone();
    for id in report.missing.clone() {
        let target = ModelRef::new(provider.name.as_str(), id.as_str());
        let mut uses = stored(&draft.uses, &target);
        uses.extend(implied(&draft.uses, &target));
        if !uses.is_empty() {
            report.kept_in_use.push((id, uses));
            continue;
        }
        let listed = list.contains(&id);
        if listed && !list_is_editable {
            report
                .skipped
                .push((id, "die Zulassungsliste ist hier nicht änderbar".to_owned()));
            continue;
        }
        if listed && list.iter().all(|item| *item == id) {
            draft.warn(Blocked::LastAllowed.text());
            report
                .skipped
                .push((id, "letzter Eintrag der Zulassungsliste".to_owned()));
            continue;
        }
        let (deleted, kept) = draft.delete_files(&target)?;
        if kept > 0 {
            report.skipped.push((
                id.clone(),
                "Dateien außerhalb des Profils bleiben".to_owned(),
            ));
        }
        if listed {
            list.retain(|item| *item != id);
        }
        if listed || deleted > 0 {
            report.pruned.push(id);
        }
    }
    if list == provider.models {
        return Ok(());
    }
    if let (Some(before), Some(after)) = (provider.models.first(), list.first())
        && before != after
    {
        draft.warn(format!(
            "Erstes Modell von '{}' und damit seine Vorgabe ist danach '{after}'",
            provider.name
        ));
    }
    if let Some(open) = draft.provider_list(&provider.name)? {
        let gone: Vec<&str> = provider
            .models
            .iter()
            .filter(|id| !list.contains(*id))
            .map(String::as_str)
            .collect();
        open.edit(
            format!("Zulassungsliste: ohne {}", gone.join(", ")),
            |doc| doc.set_list("models", &list),
        )?;
    }
    Ok(())
}

/// Modelle des eingebauten Katalogs für genau diesen Anbieter, die noch nicht
/// bekannt sind. Nur Vorschläge.
fn suggestions(provider: &ProviderToml, known: &BTreeSet<String>) -> Vec<String> {
    let base = provider.base_url.trim_end_matches('/');
    harw_model_catalog::embedded_catalog()
        .into_iter()
        .filter(|spec| spec.id == provider.name || spec.base_url.trim_end_matches('/') == base)
        .flat_map(|spec| spec.models)
        .filter(|id| !known.contains(id))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Kostenlos: `:free` am Ende der ID oder ein gemeldeter Preis von null. Wie
/// bei `harw models scan`.
fn is_free(model: &DiscoveredModel) -> bool {
    model.id.ends_with(":free")
        || [model.input_price_per_mtok, model.output_price_per_mtok]
            .into_iter()
            .flatten()
            .any(|price| price <= 0.0)
}
