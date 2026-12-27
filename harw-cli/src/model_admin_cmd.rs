//! Die Befehle aus Abschnitt 4 des Plans
//! (`docs/planning/model-management/README.md`) als einfache Funktionen mit
//! getypten Argumenten.
//!
//! [`run`] verteilt die Unterbefehle aus [`ModelAdminAction`] darauf. Jede
//! Änderung läuft über [`crate::models::run_change`], also erst planen, dann
//! genau diesen Plan einmal anwenden.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Arc;

use harw_config::{ModelField, ModelRef, ModelUsage, ResolvedConfig};
use harw_operations::OpContext;
use harw_ops::model_admin::{
    self, ExactModelTest, ModelChange, ModelView, ModelsView, OwnValues, ProviderView,
    SharedModelTestBackend, VisibilityRule,
};
use harw_types::ReasoningEffort;
use serde_json::{Value, json};

use crate::cli::{GlobalArgs, ModelAdminAction, ModelPresetAction};
use crate::models::{
    ChangeOptions, admin_context, admin_context_with, admin_message, blocked_message, current_dir,
    load_config_and_profile, parse_target, personal_uses, run_change,
};
use crate::output::{OutputFormat, Printer, render_table};

// ---------------------------------------------------------------------
// Verteilung
// ---------------------------------------------------------------------

/// Führt einen verwaltenden Unterbefehl von `harw model` aus.
///
/// `-C` ist beim Start schon angewendet, deshalb zählt das Arbeitsverzeichnis
/// des Prozesses.
///
/// # Errors
/// Home, Projekt, Argumente, Schutzregel, Speichern, Test oder Ausgabe.
pub(crate) fn run(g: &GlobalArgs, action: ModelAdminAction) -> Result<(), String> {
    let home = crate::home::resolve_home(g.home.clone())?;
    crate::home::ensure_home(&home)?;
    dispatch(&home, &current_dir()?, g.output(), action)
}

fn target_ref(target: &str) -> Result<ModelRef, String> {
    parse_target(target).map_err(|error| error.to_string())
}

fn target_refs(targets: &[String]) -> Result<Vec<ModelRef>, String> {
    targets.iter().map(|target| target_ref(target)).collect()
}

/// Testbarer Kern von [`run`]. Die Argumente werden vor dem Kontext gelesen.
fn dispatch(
    home: &Path,
    cwd: &Path,
    output: OutputFormat,
    action: ModelAdminAction,
) -> Result<(), String> {
    let context = || admin_context(home, cwd);
    let options = ChangeOptions {
        output,
        ..ChangeOptions::default()
    };
    match action {
        ModelAdminAction::Info { target } => {
            let target = target_ref(&target)?;
            info(&context()?, &target, output)
        }
        ModelAdminAction::Edit {
            target,
            name,
            aliases,
            context: context_window,
            max_output,
            image,
            tools,
            reasoning,
            effort,
        } => {
            let target = target_ref(&target)?;
            let edits = OwnEdits {
                name: name.as_deref().map(own_text).transpose()?,
                aliases: own_aliases(aliases),
                context_window: context_window.as_deref().map(own_number).transpose()?,
                max_tokens: max_output.as_deref().map(own_number).transpose()?,
                image_input: image.as_deref().map(own_flag).transpose()?,
                tool_calling: tools.as_deref().map(own_flag).transpose()?,
                reasoning: reasoning.as_deref().map(own_flag).transpose()?,
                effort: effort.as_deref().map(own_effort).transpose()?,
            };
            edit(&context()?, target, edits, options)
        }
        ModelAdminAction::Hide { targets } => {
            let targets = target_refs(&targets)?;
            hide(&context()?, &targets, options)
        }
        ModelAdminAction::Unhide { targets } => {
            let targets = target_refs(&targets)?;
            unhide(&context()?, &targets, options)
        }
        ModelAdminAction::Seen { provider, models } => {
            seen(&context()?, &provider, models, options)
        }
        ModelAdminAction::Visibility {
            provider,
            rule: kind,
            models,
        } => {
            let visibility = rule_from(&kind, models)?;
            rule(&context()?, &provider, visibility, options)
        }
        ModelAdminAction::Favorite { target, off } => {
            let target = target_ref(&target)?;
            favorite(&context()?, target, !off, options)
        }
        ModelAdminAction::Move { target, place } => {
            let target = target_ref(&target)?;
            move_model(&context()?, target, place, options)
        }
        ModelAdminAction::Test {
            target,
            set_default,
        } => test(&test_context(home, cwd)?, &target, set_default, output),
        ModelAdminAction::Preset { action } => match action {
            ModelPresetAction::List => {
                let (config, _profile) =
                    load_config_and_profile(home).map_err(|error| error.to_string())?;
                preset_list(&config, output)
            }
            ModelPresetAction::Show { name } => preset_show(&context()?, &name, output),
            ModelPresetAction::Use { name } => preset_use(&context()?, &name, options),
            ModelPresetAction::Delete { name } => preset_delete(&context()?, &name, options),
            ModelPresetAction::Save { name, label } => {
                preset_save(&context()?, &name, label.as_deref(), options)
            }
        },
    }
}

// ---------------------------------------------------------------------
// Ansehen
// ---------------------------------------------------------------------

/// `harw model list [provider] [--all]`.
pub(crate) fn list(
    ctx: &OpContext,
    provider: Option<&str>,
    all: bool,
    output: OutputFormat,
) -> Result<(), String> {
    let view = model_admin::view(ctx, provider, all).map_err(admin_message)?;
    let text = list_text(&view, provider.is_some(), all);
    Printer::new(output).value(&text, view.to_json())
}

/// Die Übersicht als Text. `single`: ein Anbieter wurde genannt; sonst stehen
/// nicht angemeldete Anbieter nur gesammelt am Ende.
fn list_text(view: &ModelsView, single: bool, all: bool) -> String {
    let mut blocks = Vec::new();
    let mut logged_out = Vec::new();
    for provider in &view.providers {
        if !single && !provider.logged_in {
            logged_out.push(provider.name.as_str());
            continue;
        }
        blocks.push(provider_text(provider, all));
    }
    if !logged_out.is_empty() {
        blocks.push(format!(
            "Nicht angemeldet ({}): {}",
            logged_out.len(),
            logged_out.join(", ")
        ));
    }
    if view.providers.is_empty() {
        blocks.push("Keine Anbieter konfiguriert.".to_owned());
    }
    if !view.unreadable.is_empty() {
        blocks.push(format!(
            "Nicht lesbar, Verwendungen unvollständig: {}",
            view.unreadable.join(", ")
        ));
    }
    blocks.join("\n\n")
}

fn provider_text(provider: &ProviderView, all: bool) -> String {
    let mut head = format!(
        "{}   {}   {} von {} sichtbar",
        provider.name,
        if provider.logged_in {
            "angemeldet"
        } else {
            "nicht angemeldet"
        },
        provider.visible,
        provider.total
    );
    if provider.new > 0 {
        head.push_str(&format!(", {} neu", provider.new));
    }
    if !provider.enabled {
        head.push_str(", ausgeschaltet");
    }
    let mut text = head;
    if !provider.models.is_empty() {
        let rows: Vec<Vec<String>> = provider.models.iter().map(model_row).collect();
        let table = render_table(
            &[
                "MODELL",
                "NAME",
                "KONTEXT",
                "BILD",
                "DENKEN",
                "WERKZEUGE",
                "HINWEIS",
            ],
            &rows,
        );
        text.push('\n');
        text.push_str(table.trim_end());
    }
    let hidden = provider.hidden();
    if hidden > 0 && !all {
        text.push_str(&format!(
            "\n{hidden} ausgeblendet. Alle zeigen: harw model list {} --all",
            provider.name
        ));
    }
    text
}

fn model_row(model: &ModelView) -> Vec<String> {
    let mark = if !model.visible() {
        "- "
    } else if model.favorite {
        "* "
    } else {
        "  "
    };
    let mut notes = Vec::new();
    if !model.stored_uses.is_empty() {
        notes.push(format!("benutzt: {}", usage_names(&model.stored_uses)));
    }
    if model.new {
        notes.push("neu".to_owned());
    }
    if model.test_model {
        notes.push("Testmodell".to_owned());
    }
    if model.active {
        notes.push("aktiv".to_owned());
    }
    if model.hidden_by_rule {
        notes.push("ausgeblendet".to_owned());
    }
    match model.lifecycle {
        "deprecated" | "retirement_window" => notes.push("abgekündigt".to_owned()),
        "retired" => notes.push("abgeschaltet".to_owned()),
        _ => {}
    }
    vec![
        format!("{mark}{}", model.target.id),
        model.name.clone().unwrap_or_else(|| "-".to_owned()),
        model
            .context_window
            .map_or_else(|| "?".to_owned(), short_tokens),
        flag_text(model.image_input, "?").to_owned(),
        flag_text(model.reasoning, "?").to_owned(),
        flag_text(model.tool_calling, "?").to_owned(),
        notes.join("; "),
    ]
}

/// Glatte Vielfache als `1M` oder `400k`, sonst die Zahl.
fn short_tokens(tokens: u64) -> String {
    if tokens > 0 && tokens.is_multiple_of(1_000_000) {
        format!("{}M", tokens / 1_000_000)
    } else if tokens > 0 && tokens.is_multiple_of(1_000) {
        format!("{}k", tokens / 1_000)
    } else {
        tokens.to_string()
    }
}

fn flag_text(value: Option<bool>, unknown: &'static str) -> &'static str {
    match value {
        Some(true) => "ja",
        Some(false) => "nein",
        None => unknown,
    }
}

fn usage_names(uses: &[ModelUsage]) -> String {
    let names: BTreeSet<&str> = uses.iter().map(|usage| usage.usage.name()).collect();
    names.into_iter().collect::<Vec<_>>().join(", ")
}

/// `harw model info <provider/modell>`.
pub(crate) fn info(ctx: &OpContext, target: &ModelRef, output: OutputFormat) -> Result<(), String> {
    let mut view = model_admin::view(ctx, Some(&target.provider), true).map_err(admin_message)?;
    for provider in &mut view.providers {
        provider.models.retain(|model| model.target == *target);
    }
    let Some(model) = view
        .providers
        .first()
        .and_then(|provider| provider.models.first())
    else {
        return Err(format!(
            "Modell {}/{} ist nicht bekannt.",
            target.provider, target.id
        ));
    };
    let text = info_text(model, &view.unreadable);
    let document = view
        .to_json()
        .pointer("/providers/0/models/0")
        .cloned()
        .unwrap_or_default();
    Printer::new(output).value(&text, document)
}

fn info_text(model: &ModelView, unreadable: &[String]) -> String {
    let unknown = || "unbekannt".to_owned();
    let list = |items: Vec<String>| {
        if items.is_empty() {
            "keine".to_owned()
        } else {
            items.join(", ")
        }
    };
    let number = |value: Option<u64>| value.map_or_else(unknown, |value| value.to_string());
    let mut lines = vec![
        format!("Modell: {}/{}", model.target.provider, model.target.id),
        format!("Name: {}", model.name.clone().unwrap_or_else(unknown)),
        format!("Aliase: {}", list(model.aliases.clone())),
        format!("Kontextfenster: {}", number(model.context_window)),
        format!("Ausgabegrenze: {}", number(model.max_tokens)),
        format!("Bild: {}", flag_text(model.image_input, "unbekannt")),
        format!("Denken: {}", flag_text(model.reasoning, "unbekannt")),
        format!("Werkzeuge: {}", flag_text(model.tool_calling, "unbekannt")),
        format!(
            "Eigene Werte: {}",
            list(
                model
                    .own_fields
                    .iter()
                    .map(|field| field_label(*field).to_owned())
                    .collect()
            )
        ),
        format!(
            "Benutzt von: {}",
            list(
                model
                    .stored_uses
                    .iter()
                    .map(|usage| format!("{} ({})", usage.usage.name(), usage.place))
                    .collect()
            )
        ),
    ];
    if !model.implied_uses.is_empty() {
        lines.push(format!(
            "Nur abgeleitet benutzt von: {}",
            usage_names(&model.implied_uses)
        ));
    }
    if !unreadable.is_empty() {
        lines.push(format!(
            "Verwendungen unvollständig, nicht lesbar: {}",
            unreadable.join(", ")
        ));
    }
    let mut status = vec![
        match model.lifecycle {
            "active" => "aktuell",
            "deprecated" | "retirement_window" => "abgekündigt",
            "retired" => "abgeschaltet",
            _ => "Lebenszyklus unbekannt",
        }
        .to_owned(),
    ];
    for (set, label) in [
        (model.favorite, "Favorit"),
        (model.new, "neu"),
        (model.test_model, "Testmodell"),
        (model.active, "in der Sitzung gewählt"),
        (model.hidden_by_rule, "ausgeblendet"),
    ] {
        if set {
            status.push(label.to_owned());
        }
    }
    lines.push(format!("Status: {}", status.join(", ")));
    lines.push(format!(
        "Dateien: {}",
        list(
            model
                .files
                .iter()
                .map(|path| path.display().to_string())
                .collect()
        )
    ));
    lines.join("\n")
}

fn field_label(field: ModelField) -> &'static str {
    match field {
        ModelField::Name => "Name",
        ModelField::Aliases => "Aliase",
        ModelField::ContextWindow => "Kontextfenster",
        ModelField::MaxTokens => "Ausgabegrenze",
        ModelField::ImageInput => "Bild",
        ModelField::ToolCalling => "Werkzeuge",
        ModelField::Reasoning => "Denken",
        ModelField::DefaultReasoningEffort => "Denkstufe",
    }
}

// ---------------------------------------------------------------------
// Ändern
// ---------------------------------------------------------------------

/// Eine Änderung ohne Rückfrage.
fn change(
    ctx: &OpContext,
    action: &str,
    change: &ModelChange,
    options: ChangeOptions,
) -> Result<(), String> {
    run_change(ctx, action, change, None, options, &mut |_| Ok(false))
}

/// `harw model add <provider/modell>`.
pub(crate) fn add(
    ctx: &OpContext,
    target: ModelRef,
    values: OwnValues,
    options: ChangeOptions,
) -> Result<(), String> {
    change(ctx, "add", &ModelChange::Add { target, values }, options)
}

/// Ein selbst gesetzter Wert: festlegen oder wieder wegnehmen (`auto`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Own<T> {
    Set(T),
    Auto,
}

/// Die Werte von `harw model edit`; `None` heißt „nicht ändern“.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct OwnEdits {
    pub(crate) name: Option<Own<String>>,
    pub(crate) aliases: Option<Own<Vec<String>>>,
    pub(crate) context_window: Option<Own<u64>>,
    pub(crate) max_tokens: Option<Own<u64>>,
    pub(crate) image_input: Option<Own<bool>>,
    pub(crate) tool_calling: Option<Own<bool>>,
    pub(crate) reasoning: Option<Own<bool>>,
    pub(crate) effort: Option<Own<ReasoningEffort>>,
}

fn split<T>(
    edit: Option<Own<T>>,
    field: ModelField,
    reset: &mut BTreeSet<ModelField>,
) -> Option<T> {
    match edit {
        Some(Own::Set(value)) => Some(value),
        Some(Own::Auto) => {
            reset.insert(field);
            None
        }
        None => None,
    }
}

fn edit_parts(edits: OwnEdits) -> (OwnValues, BTreeSet<ModelField>) {
    let mut reset = BTreeSet::new();
    let values = OwnValues {
        name: split(edits.name, ModelField::Name, &mut reset),
        aliases: split(edits.aliases, ModelField::Aliases, &mut reset),
        context_window: split(edits.context_window, ModelField::ContextWindow, &mut reset),
        max_tokens: split(edits.max_tokens, ModelField::MaxTokens, &mut reset),
        image_input: split(edits.image_input, ModelField::ImageInput, &mut reset),
        tool_calling: split(edits.tool_calling, ModelField::ToolCalling, &mut reset),
        reasoning: split(edits.reasoning, ModelField::Reasoning, &mut reset),
        default_reasoning_effort: split(
            edits.effort,
            ModelField::DefaultReasoningEffort,
            &mut reset,
        ),
    };
    (values, reset)
}

/// Ein Text oder `auto`.
pub(crate) fn own_text(input: &str) -> Result<Own<String>, String> {
    match input {
        "" => Err("Der Wert darf nicht leer sein.".to_owned()),
        "auto" => Ok(Own::Auto),
        text => Ok(Own::Set(text.to_owned())),
    }
}

/// Eine Zahl größer als null oder `auto`.
pub(crate) fn own_number(input: &str) -> Result<Own<u64>, String> {
    if input == "auto" {
        return Ok(Own::Auto);
    }
    match input.parse::<u64>() {
        Ok(number) if number > 0 => Ok(Own::Set(number)),
        Ok(_) | Err(_) => Err(format!(
            "Erwartet wird eine Zahl größer als 0 oder `auto`: {input:?}"
        )),
    }
}

/// `yes`, `no` oder `auto`.
pub(crate) fn own_flag(input: &str) -> Result<Own<bool>, String> {
    match input {
        "yes" => Ok(Own::Set(true)),
        "no" => Ok(Own::Set(false)),
        "auto" => Ok(Own::Auto),
        other => Err(format!("Erwartet wird yes, no oder auto: {other:?}")),
    }
}

/// Eine Denkstufe oder `auto`.
pub(crate) fn own_effort(input: &str) -> Result<Own<ReasoningEffort>, String> {
    if input == "auto" {
        return Ok(Own::Auto);
    }
    input.parse::<ReasoningEffort>().map(Own::Set).map_err(|_| {
        format!("Erwartet wird minimal, low, medium, high, xhigh, max oder auto: {input:?}")
    })
}

/// Keine Angabe ändert nichts; genau `auto` nimmt die eigenen Aliase weg.
pub(crate) fn own_aliases(aliases: Vec<String>) -> Option<Own<Vec<String>>> {
    match aliases.as_slice() {
        [] => None,
        [only] if only == "auto" => Some(Own::Auto),
        _ => Some(Own::Set(aliases)),
    }
}

/// `harw model edit <provider/modell>`.
pub(crate) fn edit(
    ctx: &OpContext,
    target: ModelRef,
    edits: OwnEdits,
    options: ChangeOptions,
) -> Result<(), String> {
    let (values, reset) = edit_parts(edits);
    let edit = ModelChange::Edit {
        target,
        values,
        reset,
    };
    change(ctx, "edit", &edit, options)
}

/// Anbieter und IDs mehrerer Ziele: ein Befehl ist ein Plan.
fn one_provider(targets: &[ModelRef]) -> Result<(String, Vec<String>), String> {
    let Some(first) = targets.first() else {
        return Err("Bitte mindestens ein Modell angeben.".to_owned());
    };
    if targets
        .iter()
        .any(|target| target.provider != first.provider)
    {
        return Err("Alle Modelle müssen zum selben Anbieter gehören.".to_owned());
    }
    Ok((
        first.provider.clone(),
        targets.iter().map(|target| target.id.clone()).collect(),
    ))
}

/// `harw model hide <provider/modell>…`.
pub(crate) fn hide(
    ctx: &OpContext,
    targets: &[ModelRef],
    options: ChangeOptions,
) -> Result<(), String> {
    let (provider, models) = one_provider(targets)?;
    let hide = ModelChange::Hide {
        provider,
        models,
        replacement: None,
    };
    change(ctx, "hide", &hide, options)
}

/// `harw model unhide <provider/modell>…`.
pub(crate) fn unhide(
    ctx: &OpContext,
    targets: &[ModelRef],
    options: ChangeOptions,
) -> Result<(), String> {
    let (provider, models) = one_provider(targets)?;
    change(
        ctx,
        "unhide",
        &ModelChange::Show { provider, models },
        options,
    )
}

/// `harw model seen <provider> [modell…]`; ohne Modelle alle neuen.
pub(crate) fn seen(
    ctx: &OpContext,
    provider: &str,
    models: Vec<String>,
    options: ChangeOptions,
) -> Result<(), String> {
    let seen = ModelChange::MarkSeen {
        provider: provider.to_owned(),
        models,
    };
    change(ctx, "seen", &seen, options)
}

/// Liest die Regel von `harw model visibility`.
pub(crate) fn rule_from(kind: &str, models: Vec<String>) -> Result<VisibilityRule, String> {
    match kind {
        "all" if models.is_empty() => Ok(VisibilityRule::All),
        "all" => Err("`all` nimmt keine Modelle.".to_owned()),
        "only" | "except" if models.is_empty() => {
            Err(format!("`{kind}` braucht mindestens ein Modell."))
        }
        "only" => Ok(VisibilityRule::Only(models)),
        "except" => Ok(VisibilityRule::Except(models)),
        other => Err(format!("Erwartet wird all, only oder except: {other:?}")),
    }
}

/// `harw model visibility <provider> all|only|except`.
pub(crate) fn rule(
    ctx: &OpContext,
    provider: &str,
    rule: VisibilityRule,
    options: ChangeOptions,
) -> Result<(), String> {
    let rule = ModelChange::SetRule {
        provider: provider.to_owned(),
        rule,
    };
    change(ctx, "rule", &rule, options)
}

/// `harw model favorite <provider/modell> [--off]`.
pub(crate) fn favorite(
    ctx: &OpContext,
    target: ModelRef,
    on: bool,
    options: ChangeOptions,
) -> Result<(), String> {
    change(
        ctx,
        "favorite",
        &ModelChange::Favorite { target, on },
        options,
    )
}

/// `harw model move <provider/modell> <platz>`; der Platz zählt ab 1.
pub(crate) fn move_model(
    ctx: &OpContext,
    target: ModelRef,
    place: usize,
    options: ChangeOptions,
) -> Result<(), String> {
    let Some(position) = place.checked_sub(1) else {
        return Err("Der Platz zählt ab 1.".to_owned());
    };
    change(
        ctx,
        "move",
        &ModelChange::Move { target, position },
        options,
    )
}

// ---------------------------------------------------------------------
// Modelltest
// ---------------------------------------------------------------------

/// Kontext mit Testdienst. Ein Fehler des Secret-Stores bricht ab, bevor etwas
/// gesendet wird.
pub(crate) fn test_context(home: &Path, cwd: &Path) -> Result<OpContext, String> {
    let context = crate::runtime_entry::profile_memory_context(home, cwd)?;
    let uses = personal_uses(&context);
    let (config, _profile) =
        load_config_and_profile(&context.home).map_err(|error| error.to_string())?;
    let resolver = crate::secret_store::open_configured_secret_resolver(&context.home, &config)?
        .map(|resolver| {
            Arc::new(resolver) as Arc<dyn harw_provider_http::SecretResolver + Send + Sync>
        });
    let backend: SharedModelTestBackend =
        Arc::new(ExactModelTest::new(context.home.clone(), resolver));
    admin_context_with(context, uses, Some(backend))
}

/// `harw model test <provider>[/<modell>] [--set-default]`. Sendet höchstens
/// einmal.
///
/// # Errors
/// Nichts gesendet, der Test ist fehlgeschlagen oder das Testmodell ließ sich
/// nicht speichern.
pub(crate) fn test(
    ctx: &OpContext,
    target: &str,
    set_default: bool,
    output: OutputFormat,
) -> Result<(), String> {
    let target = if target.contains('/') {
        parse_target(target).map_err(|error| error.to_string())?
    } else {
        model_admin::test_target(ctx, target)
            .map_err(admin_message)?
            .ok_or_else(|| {
                format!(
                    "Für {target} ist kein Testmodell gesetzt; bitte \
                     `harw model test {target}/<modell>` angeben"
                )
            })?
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("Laufzeit nicht verfügbar, nichts gesendet: {error}"))?;
    let result = runtime
        .block_on(model_admin::test_model(ctx, &target))
        .map_err(admin_message)?;
    // Nur ein gelungener Test wird zum Testmodell.
    let saved =
        (set_default && result.outcome.is_ok()).then(|| save_test_model(ctx, &result.target));
    let mut text = result.to_text();
    match &saved {
        Some(Ok(())) => text.push_str("\nTestmodell gespeichert."),
        Some(Err(reason)) => text.push_str(&format!("\nTestmodell nicht gespeichert: {reason}")),
        None => {}
    }
    let document = json!({
        "ok": result.outcome.is_ok() && !matches!(saved, Some(Err(_))),
        "action": "test",
        "result": result.to_json(),
        "test_model_saved": matches!(saved, Some(Ok(()))),
    });
    Printer::new(output).value(&text, document)?;
    if result.outcome.is_err() {
        return Err("Der Modelltest ist fehlgeschlagen.".to_owned());
    }
    match saved {
        Some(Err(reason)) => Err(format!("Testmodell nicht gespeichert: {reason}")),
        Some(Ok(())) | None => Ok(()),
    }
}

fn save_test_model(ctx: &OpContext, target: &ModelRef) -> Result<(), String> {
    let change = ModelChange::SetTestModel {
        target: target.clone(),
    };
    let plan = model_admin::plan(ctx, &change).map_err(admin_message)?;
    if !plan.blocked_by.is_empty() {
        return Err(blocked_message(&plan));
    }
    model_admin::apply(ctx, &plan)
        .map(|_| ())
        .map_err(admin_message)
}

// ---------------------------------------------------------------------
// Zusammenstellungen
// ---------------------------------------------------------------------

/// `harw model preset list`. Die Werte selbst werden nicht ausgegeben.
pub(crate) fn preset_list(config: &ResolvedConfig, output: OutputFormat) -> Result<(), String> {
    let mut lines = Vec::new();
    for preset in &config.model_prefs.presets {
        let label = preset
            .label
            .as_deref()
            .map(|label| format!("  ({})", label.escape_debug()))
            .unwrap_or_default();
        lines.push(format!(
            "{}{label}  {} Werte",
            preset.name.escape_debug(),
            preset.values.len()
        ));
    }
    for refused in &config.model_prefs.refused_presets {
        lines.push(format!(
            "{}  nicht lesbar für diese Version: {}",
            refused.name.escape_debug(),
            refused.keys.join(", ")
        ));
    }
    if lines.is_empty() {
        lines.push("Keine Zusammenstellungen gespeichert.".to_owned());
    }
    let presets: Vec<Value> = config
        .model_prefs
        .presets
        .iter()
        .map(|preset| {
            json!({
                "name": preset.name,
                "label": preset.label,
                "values": preset.values.len(),
            })
        })
        .collect();
    let refused: Vec<Value> = config
        .model_prefs
        .refused_presets
        .iter()
        .map(|preset| json!({ "name": preset.name, "keys": preset.keys }))
        .collect();
    Printer::new(output).value(
        &lines.join("\n"),
        json!({ "presets": presets, "refused": refused }),
    )
}

/// `harw model preset save <name> [--label]`.
pub(crate) fn preset_save(
    ctx: &OpContext,
    name: &str,
    label: Option<&str>,
    options: ChangeOptions,
) -> Result<(), String> {
    let save = ModelChange::SavePreset {
        name: name.to_owned(),
        label: label.map(str::to_owned),
    };
    change(ctx, "preset save", &save, options)
}

/// `harw model preset show <name>`: die Vorschau des Umschaltens. Speichert
/// nichts.
pub(crate) fn preset_show(ctx: &OpContext, name: &str, output: OutputFormat) -> Result<(), String> {
    let activate = ModelChange::UsePreset {
        name: name.to_owned(),
    };
    let options = ChangeOptions {
        dry_run: true,
        output,
        ..ChangeOptions::default()
    };
    change(ctx, "preset show", &activate, options)
}

/// `harw model preset use <name>`.
pub(crate) fn preset_use(
    ctx: &OpContext,
    name: &str,
    options: ChangeOptions,
) -> Result<(), String> {
    let activate = ModelChange::UsePreset {
        name: name.to_owned(),
    };
    change(ctx, "preset use", &activate, options)
}

/// `harw model preset delete <name>`.
pub(crate) fn preset_delete(
    ctx: &OpContext,
    name: &str,
    options: ChangeOptions,
) -> Result<(), String> {
    let delete = ModelChange::DeletePreset {
        name: name.to_owned(),
    };
    change(ctx, "preset delete", &delete, options)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use harw_config::ModelVisibility;
    use harw_ops::model_admin::{
        ModelTestBackend, ModelTestCall, ModelTestFailure, ModelTestFuture, ModelUseSource,
        SharedModelUseSource,
    };

    use super::*;
    use crate::models::admin_fixture::Fixture;
    use crate::test_support::{TestError, TestResult, ctx, some_or};

    fn refused(result: Result<(), String>) -> TestResult<String> {
        match result {
            Err(message) => Ok(message),
            Ok(()) => Err(TestError::Unexpected("Ablehnung erwartet".into())),
        }
    }

    fn unknown_model() -> ModelView {
        ModelView {
            target: ModelRef::new("a", "rätsel"),
            name: None,
            aliases: Vec::new(),
            context_window: None,
            max_tokens: None,
            image_input: None,
            reasoning: None,
            tool_calling: None,
            own_fields: BTreeSet::new(),
            stored_uses: Vec::new(),
            implied_uses: Vec::new(),
            lifecycle: "unknown",
            files: Vec::new(),
            favorite: true,
            new: true,
            test_model: false,
            active: false,
            hidden_by_rule: false,
            visible_because_used: false,
        }
    }

    fn provider(name: &str, logged_in: bool) -> ProviderView {
        ProviderView {
            name: name.to_owned(),
            enabled: true,
            logged_in,
            rule: ModelVisibility::All,
            rule_models: Vec::new(),
            total: 3,
            visible: 1,
            new: 1,
            models: vec![unknown_model()],
        }
    }

    #[test]
    fn list_keeps_unknown_apart_from_no_and_zero() {
        let view = ModelsView {
            providers: vec![provider("a", true), provider("fremd", false)],
            unreadable: vec!["personal_uia".to_owned()],
        };
        let text = list_text(&view, false, false);
        assert!(
            text.contains("a   angemeldet   1 von 3 sichtbar, 1 neu"),
            "{text}"
        );
        assert!(text.contains("* rätsel"), "{text}");
        assert!(text.contains('?'), "{text}");
        assert!(!text.contains("nein"), "{text}");
        assert!(
            text.contains("2 ausgeblendet. Alle zeigen: harw model list a --all"),
            "{text}"
        );
        assert!(text.contains("Nicht angemeldet (1): fremd"), "{text}");
        assert!(text.contains("personal_uia"), "{text}");
        assert_eq!(short_tokens(1_000_000), "1M");
        assert_eq!(short_tokens(400_000), "400k");
        assert_eq!(short_tokens(131_072), "131072");
    }

    #[test]
    fn edit_sets_a_value_and_auto_takes_it_back() -> TestResult {
        let fixture = Fixture::new()?;
        let context = fixture.context()?;
        let target = ModelRef::new("a", "old");
        let name = |context: &OpContext| -> TestResult<Option<String>> {
            let view = model_admin::view(context, Some("a"), true).map_err(ctx("Ansicht"))?;
            let provider = some_or(view.providers.first(), "Anbieter")?;
            let model = provider
                .models
                .iter()
                .find(|model| model.target.id == "old");
            Ok(some_or(model, "Modell")?.name.clone())
        };
        let edits = OwnEdits {
            name: Some(own_text("Mein Modell").map_err(ctx("Name"))?),
            ..OwnEdits::default()
        };
        edit(&context, target.clone(), edits, ChangeOptions::default()).map_err(ctx("setzen"))?;
        assert_eq!(name(&context)?.as_deref(), Some("Mein Modell"));
        let edits = OwnEdits {
            name: Some(Own::Auto),
            ..OwnEdits::default()
        };
        edit(&context, target, edits, ChangeOptions::default()).map_err(ctx("zurück"))?;
        assert_eq!(name(&context)?, None);
        Ok(())
    }

    #[test]
    fn invalid_arguments_change_nothing() -> TestResult {
        let fixture = Fixture::new()?;
        let context = fixture.context()?;
        let before = fixture.snapshot()?;
        let message = refused(hide(
            &context,
            &[ModelRef::new("a", "old"), ModelRef::new("b", "old")],
            ChangeOptions::default(),
        ))?;
        assert!(message.contains("selben Anbieter"), "{message}");
        refused(move_model(
            &context,
            ModelRef::new("a", "old"),
            0,
            ChangeOptions::default(),
        ))?;
        assert_eq!(fixture.snapshot()?, before);

        assert!(rule_from("all", vec!["old".to_owned()]).is_err());
        assert!(rule_from("only", Vec::new()).is_err());
        assert!(rule_from("except", Vec::new()).is_err());
        assert!(own_number("0").is_err());
        assert_eq!(own_aliases(Vec::new()), None);
        assert_eq!(own_aliases(vec!["auto".to_owned()]), Some(Own::Auto));
        Ok(())
    }

    struct NoUses;

    impl ModelUseSource for NoUses {
        fn with_stable_uses(
            &self,
            _: &harw_home::ResolvedHomeContext,
            action: &mut dyn FnMut(),
        ) -> Result<(), String> {
            action();
            Ok(())
        }

        fn uses(&self) -> Result<Vec<harw_config::ExternalUse>, String> {
            Ok(Vec::new())
        }
    }

    struct FailingTest {
        calls: AtomicUsize,
    }

    impl ModelTestBackend for FailingTest {
        fn send<'a>(&'a self, _call: ModelTestCall<'a>) -> ModelTestFuture<'a> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            Box::pin(async { Err(ModelTestFailure::Timeout) })
        }
    }

    #[test]
    fn a_failed_test_is_sent_once_and_saves_nothing() -> TestResult {
        let fixture = Fixture::new()?;
        let backend = Arc::new(FailingTest {
            calls: AtomicUsize::new(0),
        });
        let uses: SharedModelUseSource = Arc::new(NoUses);
        let shared: SharedModelTestBackend = Arc::<FailingTest>::clone(&backend);
        let context = fixture.context_with(Some(uses), Some(shared))?;
        let before = fixture.snapshot()?;

        // Ohne Testmodell wird nicht geraten und nichts gesendet.
        let message = refused(test(&context, "a", true, OutputFormat::Text))?;
        assert!(message.contains("kein Testmodell"), "{message}");
        assert_eq!(backend.calls.load(Ordering::Relaxed), 0);

        refused(test(&context, "a/old", true, OutputFormat::Text))?;
        assert_eq!(backend.calls.load(Ordering::Relaxed), 1);
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    fn send(fixture: &Fixture, action: ModelAdminAction) -> Result<(), String> {
        let home = fixture.home();
        dispatch(
            &home,
            &home.with_file_name("project"),
            OutputFormat::Text,
            action,
        )
    }

    fn text(value: &str) -> String {
        value.to_owned()
    }

    #[test]
    fn dispatch_reaches_the_view_and_the_own_values() -> TestResult {
        let fixture = Fixture::new()?;
        send(
            &fixture,
            ModelAdminAction::Info {
                target: text("a/old"),
            },
        )
        .map_err(ctx("info"))?;
        refused(send(
            &fixture,
            ModelAdminAction::Info {
                target: text("a/fehlt"),
            },
        ))?;
        send(
            &fixture,
            ModelAdminAction::Edit {
                target: text("a/old"),
                name: Some(text("Mein Modell")),
                aliases: Vec::new(),
                context: None,
                max_output: None,
                image: None,
                tools: None,
                reasoning: None,
                effort: None,
            },
        )
        .map_err(ctx("edit"))?;
        let view =
            model_admin::view(&fixture.context()?, Some("a"), true).map_err(ctx("Ansicht"))?;
        let provider = some_or(view.providers.first(), "Anbieter")?;
        let model = provider
            .models
            .iter()
            .find(|model| model.target.id == "old");
        assert_eq!(
            some_or(model, "Modell")?.name.as_deref(),
            Some("Mein Modell")
        );
        Ok(())
    }

    #[test]
    fn dispatch_reaches_visibility_and_order() -> TestResult {
        let fixture = Fixture::new()?;
        let view = |fixture: &Fixture| -> TestResult<ProviderView> {
            let view =
                model_admin::view(&fixture.context()?, Some("a"), true).map_err(ctx("Ansicht"))?;
            some_or(view.providers.into_iter().next(), "Anbieter")
        };
        send(
            &fixture,
            ModelAdminAction::Hide {
                targets: vec![text("a/old")],
            },
        )
        .map_err(ctx("hide"))?;
        assert_eq!(view(&fixture)?.hidden(), 1);
        send(
            &fixture,
            ModelAdminAction::Unhide {
                targets: vec![text("a/old")],
            },
        )
        .map_err(ctx("unhide"))?;
        assert_eq!(view(&fixture)?.hidden(), 0);
        send(
            &fixture,
            ModelAdminAction::Visibility {
                provider: text("a"),
                rule: text("only"),
                models: vec![text("main")],
            },
        )
        .map_err(ctx("visibility"))?;
        assert_eq!(view(&fixture)?.hidden(), 1);
        send(
            &fixture,
            ModelAdminAction::Favorite {
                target: text("a/main"),
                off: false,
            },
        )
        .map_err(ctx("favorite"))?;
        let favorites = |fixture: &Fixture| -> TestResult<Vec<String>> {
            Ok(view(fixture)?
                .models
                .into_iter()
                .filter(|model| model.favorite)
                .map(|model| model.target.id)
                .collect())
        };
        assert_eq!(favorites(&fixture)?, ["main"]);
        send(
            &fixture,
            ModelAdminAction::Move {
                target: text("a/old"),
                place: 1,
            },
        )
        .map_err(ctx("move"))?;
        send(
            &fixture,
            ModelAdminAction::Favorite {
                target: text("a/main"),
                off: true,
            },
        )
        .map_err(ctx("favorite --off"))?;
        assert!(favorites(&fixture)?.is_empty());
        send(
            &fixture,
            ModelAdminAction::Seen {
                provider: text("a"),
                models: Vec::new(),
            },
        )
        .map_err(ctx("seen"))?;

        let before = fixture.snapshot()?;
        refused(send(
            &fixture,
            ModelAdminAction::Visibility {
                provider: text("a"),
                rule: text("except"),
                models: Vec::new(),
            },
        ))?;
        refused(send(
            &fixture,
            ModelAdminAction::Hide {
                targets: vec![text("ohne-anbieter")],
            },
        ))?;
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    #[test]
    fn dispatch_test_without_a_test_model_sends_nothing() -> TestResult {
        let fixture = Fixture::new()?;
        let before = fixture.snapshot()?;
        let message = refused(send(
            &fixture,
            ModelAdminAction::Test {
                target: text("a"),
                set_default: true,
            },
        ))?;
        assert!(message.contains("kein Testmodell"), "{message}");
        assert_eq!(fixture.snapshot()?, before);
        Ok(())
    }

    #[test]
    fn dispatch_show_changes_nothing_and_presets_work() -> TestResult {
        let fixture = Fixture::new()?;
        let preset = |action| ModelAdminAction::Preset { action };
        send(
            &fixture,
            preset(ModelPresetAction::Save {
                name: text("alltag"),
                label: None,
            }),
        )
        .map_err(ctx("speichern"))?;
        let before = fixture.snapshot()?;
        send(&fixture, preset(ModelPresetAction::List)).map_err(ctx("Liste"))?;
        send(
            &fixture,
            preset(ModelPresetAction::Show {
                name: text("alltag"),
            }),
        )
        .map_err(ctx("Vorschau"))?;
        assert_eq!(fixture.snapshot()?, before);
        send(
            &fixture,
            preset(ModelPresetAction::Use {
                name: text("alltag"),
            }),
        )
        .map_err(ctx("nutzen"))?;
        send(
            &fixture,
            preset(ModelPresetAction::Delete {
                name: text("alltag"),
            }),
        )
        .map_err(ctx("löschen"))?;
        Ok(())
    }

    #[test]
    fn presets_are_saved_used_and_deleted() -> TestResult {
        let fixture = Fixture::new()?;
        let context = fixture.context()?;
        let presets = || -> TestResult<Vec<String>> {
            let (config, _profile) =
                load_config_and_profile(&fixture.home()).map_err(ctx("Config"))?;
            preset_list(&config, OutputFormat::Text).map_err(ctx("Liste"))?;
            Ok(config
                .model_prefs
                .presets
                .iter()
                .map(|preset| preset.name.clone())
                .collect())
        };
        preset_save(&context, "alltag", Some("Alltag"), ChangeOptions::default())
            .map_err(ctx("speichern"))?;
        assert_eq!(presets()?, ["alltag"]);
        preset_use(&context, "alltag", ChangeOptions::default()).map_err(ctx("nutzen"))?;
        preset_delete(&context, "alltag", ChangeOptions::default()).map_err(ctx("löschen"))?;
        assert!(presets()?.is_empty());
        Ok(())
    }
}
