//! Übersicht der Modelle je Anbieter.
//!
//! Jede Angabe kommt aus der stärksten Quelle, die sie kennt: eigener Wert,
//! Modelldatei, eingebauter Katalog. Kennt sie keine, bleibt sie `None`; eine
//! Null oder ein „nein“ entsteht daraus nie. Der Katalog kann eine Fähigkeit
//! nur bestätigen.
//!
//! Adresse, Kopfzeilen und Zugangsdaten eines Anbieters stehen hier bewusst
//! nicht.

use std::collections::BTreeSet;
use std::path::PathBuf;

use harw_config::{
    ModelCapabilitiesToml, ModelCapability, ModelEntry, ModelField, ModelRef, ModelRole, ModelToml,
    ModelUsage, ModelUse, ModelVisibility, ProviderToml, UseLayer, is_visible,
    provider_is_logged_in,
};
use harw_model_catalog::descriptor::{
    ModelDescriptor, ReasoningSupport, ToolCallingSupport, bootstrap_descriptors,
};
use harw_model_catalog::lifecycle::{
    LifecycleEntry, LifecycleStatus, OffsetDateTime, bundled_lifecycles, lifecycle_vendor, lookup,
};
use harw_operations::{OpContext, OpError};
use serde_json::{Value, json};

use super::change::{field_key, sorted_ids};
use super::state::State;
use super::types::usage_json;
use super::uses::{Sources, implied, stored};

/// Ein Modell in der Übersicht.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelView {
    pub target: ModelRef,
    pub name: Option<String>,
    pub aliases: Vec<String>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    /// `None` heißt bei allen drei Fähigkeiten „unbekannt“.
    pub image_input: Option<bool>,
    pub reasoning: Option<bool>,
    pub tool_calling: Option<bool>,
    /// Selbst festgelegte Felder.
    pub own_fields: BTreeSet<ModelField>,
    pub stored_uses: Vec<ModelUsage>,
    /// Vom Programm nur abgeleitete Verwendungen.
    pub implied_uses: Vec<ModelUsage>,
    /// `active`, `deprecated`, `retirement_window`, `retired` oder `unknown`.
    pub lifecycle: &'static str,
    /// Alle Modelldateien; die letzte ist wirksam.
    pub files: Vec<PathBuf>,
    pub favorite: bool,
    pub new: bool,
    pub test_model: bool,
    /// In der laufenden Sitzung ausgewählt.
    pub active: bool,
    /// Die Listenregel blendet es aus.
    pub hidden_by_rule: bool,
    /// Trotz der Listenregel sichtbar, weil es benutzt wird oder aktiv ist.
    pub visible_because_used: bool,
}

impl ModelView {
    /// Ob das Modell in Listen erscheint.
    #[must_use]
    pub fn visible(&self) -> bool {
        !self.hidden_by_rule || self.visible_because_used
    }

    fn to_json(&self) -> Value {
        json!({
            "provider": self.target.provider,
            "id": self.target.id,
            "name": self.name,
            "aliases": self.aliases,
            "context_window": self.context_window,
            "max_tokens": self.max_tokens,
            "image_input": self.image_input,
            "reasoning": self.reasoning,
            "tool_calling": self.tool_calling,
            "own_fields": self.own_fields.iter().map(|field| field_key(*field)).collect::<Vec<_>>(),
            "stored_uses": self.stored_uses.iter().map(usage_json).collect::<Vec<_>>(),
            "implied_uses": self.implied_uses.iter().map(usage_json).collect::<Vec<_>>(),
            "lifecycle": self.lifecycle,
            "files": self.files,
            "favorite": self.favorite,
            "new": self.new,
            "test_model": self.test_model,
            "active": self.active,
            "hidden_by_rule": self.hidden_by_rule,
            "visible_because_used": self.visible_because_used,
        })
    }

    fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            target: ModelRef::new(text(value, "provider")?, text(value, "id")?),
            name: optional(value, "name", |name| name.as_str().map(str::to_owned))?,
            aliases: list(value, "aliases", string)?,
            context_window: optional(value, "context_window", Value::as_u64)?,
            max_tokens: optional(value, "max_tokens", Value::as_u64)?,
            image_input: optional(value, "image_input", Value::as_bool)?,
            reasoning: optional(value, "reasoning", Value::as_bool)?,
            tool_calling: optional(value, "tool_calling", Value::as_bool)?,
            own_fields: list(value, "own_fields", |key| field_from_key(key.as_str()?))?
                .into_iter()
                .collect(),
            stored_uses: list(value, "stored_uses", usage_from_json)?,
            implied_uses: list(value, "implied_uses", usage_from_json)?,
            lifecycle: match value.get("lifecycle")?.as_str()? {
                "active" => "active",
                "deprecated" => "deprecated",
                "retirement_window" => "retirement_window",
                "retired" => "retired",
                _ => "unknown",
            },
            files: list(value, "files", |path| path.as_str().map(PathBuf::from))?,
            favorite: flag(value, "favorite")?,
            new: flag(value, "new")?,
            test_model: flag(value, "test_model")?,
            active: flag(value, "active")?,
            hidden_by_rule: flag(value, "hidden_by_rule")?,
            visible_because_used: flag(value, "visible_because_used")?,
        })
    }
}

/// Ein Anbieter in der Übersicht.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderView {
    pub name: String,
    pub enabled: bool,
    pub logged_in: bool,
    pub rule: ModelVisibility,
    /// Liste zur Regel; leer ohne Liste.
    pub rule_models: Vec<String>,
    pub total: usize,
    pub visible: usize,
    pub new: usize,
    /// Favoriten, eigene Reihenfolge, dann alphabetisch.
    pub models: Vec<ModelView>,
}

impl ProviderView {
    /// Ausgeblendete Modelle, auch wenn sie in [`Self::models`] fehlen.
    #[must_use]
    pub fn hidden(&self) -> usize {
        self.total - self.visible
    }

    fn to_json(&self) -> Value {
        json!({
            "name": self.name,
            "enabled": self.enabled,
            "logged_in": self.logged_in,
            "rule": match self.rule {
                ModelVisibility::All => "all",
                ModelVisibility::Only => "only",
                ModelVisibility::Except => "except",
            },
            "rule_models": self.rule_models,
            "total": self.total,
            "visible": self.visible,
            "hidden": self.hidden(),
            "new": self.new,
            "models": self.models.iter().map(ModelView::to_json).collect::<Vec<_>>(),
        })
    }

    /// `hidden` wird nicht gelesen, sondern aus `total` und `visible` gebildet.
    fn from_json(value: &Value) -> Option<Self> {
        let total = count(value, "total")?;
        let visible = count(value, "visible")?;
        // Sonst liefe [`Self::hidden`] über.
        if visible > total {
            return None;
        }
        Some(Self {
            name: text(value, "name")?,
            enabled: flag(value, "enabled")?,
            logged_in: flag(value, "logged_in")?,
            rule: match value.get("rule")?.as_str()? {
                "all" => ModelVisibility::All,
                "only" => ModelVisibility::Only,
                "except" => ModelVisibility::Except,
                _ => return None,
            },
            rule_models: list(value, "rule_models", string)?,
            total,
            visible,
            new: count(value, "new")?,
            models: list(value, "models", ModelView::from_json)?,
        })
    }
}

/// Die ganze Übersicht.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelsView {
    /// Nach Namen sortiert.
    pub providers: Vec<ProviderView>,
    /// Quellen, die für die Verwendungen fehlen.
    pub unreadable: Vec<String>,
}

impl ModelsView {
    /// Strukturierte Fassung für Aufrufer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "providers": self.providers.iter().map(ProviderView::to_json).collect::<Vec<_>>(),
            "unreadable": self.unreadable,
        })
    }

    /// Gegenstück zu [`Self::to_json`]; weitere Schlüssel werden übergangen.
    /// `None` bei jeder fehlenden oder falschen Angabe, nie eine gekürzte
    /// Liste. Von den Verwendungen fehlen `targets` und `providers`: das JSON
    /// trägt sie nicht, sie bleiben leer. Die Ansichten lesen Name und Ort.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            providers: list(value, "providers", ProviderView::from_json)?,
            unreadable: list(value, "unreadable", string)?,
        })
    }
}

fn string(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn text(value: &Value, key: &str) -> Option<String> {
    string(value.get(key)?)
}

fn flag(value: &Value, key: &str) -> Option<bool> {
    value.get(key)?.as_bool()
}

fn count(value: &Value, key: &str) -> Option<usize> {
    usize::try_from(value.get(key)?.as_u64()?).ok()
}

/// `null` heißt unbekannt; ein fehlender Schlüssel oder ein falscher Typ ist
/// ein Fehler.
fn optional<T>(
    value: &Value,
    key: &str,
    read: impl FnOnce(&Value) -> Option<T>,
) -> Option<Option<T>> {
    let entry = value.get(key)?;
    if entry.is_null() {
        Some(None)
    } else {
        read(entry).map(Some)
    }
}

/// Alle Einträge oder gar keine.
fn list<T>(value: &Value, key: &str, read: impl Fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    value.get(key)?.as_array()?.iter().map(read).collect()
}

/// Umkehrung von [`field_key`].
fn field_from_key(key: &str) -> Option<ModelField> {
    [
        ModelField::Name,
        ModelField::Aliases,
        ModelField::ContextWindow,
        ModelField::MaxTokens,
        ModelField::ImageInput,
        ModelField::ToolCalling,
        ModelField::Reasoning,
        ModelField::DefaultReasoningEffort,
    ]
    .into_iter()
    .find(|field| field_key(*field) == key)
}

/// Umkehrung von [`usage_json`], ohne `targets` und `providers`.
fn usage_from_json(value: &Value) -> Option<ModelUsage> {
    let name = text(value, "name")?;
    let usage = match value.get("kind")?.as_str()? {
        "default_model" => ModelUse::DefaultModel,
        "role" => ModelUse::Role(ModelRole::parse(&name)?),
        "uia_worker" => ModelUse::UiaWorker(name),
        "dod_triage" => ModelUse::DodTriage,
        "fast_model" => ModelUse::FastModel,
        "agent" => ModelUse::Agent(name),
        "provider_list" => ModelUse::ProviderList(name),
        "preset" => ModelUse::Preset(name),
        "test_model" => ModelUse::TestModel(name),
        "personal_uia" => ModelUse::PersonalUia(name),
        "live_session" => ModelUse::LiveSession,
        _ => return None,
    };
    Some(ModelUsage {
        usage,
        place: text(value, "place")?,
        layer: optional(value, "layer", |layer| match layer.as_str()? {
            "home" => Some(UseLayer::Home),
            "profile" => Some(UseLayer::Profile),
            "project" => Some(UseLayer::Project),
            _ => None,
        })?,
        implied: flag(value, "implied")?,
        targets: BTreeSet::new(),
        providers: BTreeSet::new(),
    })
}

/// Zeigt die Modelle eines oder aller Anbieter. Ohne `all` fehlen
/// ausgeblendete Modelle; ihre Zahl steht in [`ProviderView::hidden`].
///
/// # Errors
/// - [`OpError::NotAvailable`]: kein gebundenes Home, oder der Aufrufer ist das
///   Sprachmodell.
/// - [`OpError::InvalidArguments`]: unbekannter Anbieter.
/// - [`OpError::Execution`]: die Konfiguration ist nicht lesbar.
pub fn view(ctx: &OpContext, provider: Option<&str>, all: bool) -> Result<ModelsView, OpError> {
    super::refuse_model(ctx)?;
    let state = State::load(ctx)?;
    let sources = Sources::collect(ctx, &state);
    let uses = sources.all(&state, &state.config, state.profile_text())?;
    let known = Known {
        state: &state,
        uses: &uses,
        descriptors: bootstrap_descriptors(),
        lifecycles: bundled_lifecycles(),
        now: OffsetDateTime::now_utc(),
    };
    let mut selected: Vec<&ProviderToml> = match provider {
        Some(name) => vec![state.provider(name)?],
        None => state.config.providers.values().collect(),
    };
    selected.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(ModelsView {
        providers: selected
            .into_iter()
            .map(|provider| known.provider(provider, all))
            .collect(),
        unreadable: sources.unreadable,
    })
}

/// Alles, woraus die Übersicht entsteht.
struct Known<'a> {
    state: &'a State,
    uses: &'a [ModelUsage],
    descriptors: Vec<ModelDescriptor>,
    lifecycles: Vec<LifecycleEntry>,
    now: OffsetDateTime,
}

impl Known<'_> {
    fn provider(&self, provider: &ProviderToml, all: bool) -> ProviderView {
        let rules = self.state.rules(&provider.name);
        let (favorites, rest) = sorted_ids(self.state, &provider.name);
        let mut models: Vec<ModelView> = favorites
            .iter()
            .chain(&rest)
            .map(|id| {
                let mut model = self.model(provider, id);
                model.favorite = favorites.contains(id);
                model.new = rules.new.as_ref().is_some_and(|new| new.contains(id));
                model.test_model = rules.test_model.as_ref() == Some(id);
                model.hidden_by_rule = !is_visible(&rules, id, false, false);
                model.visible_because_used = model.hidden_by_rule
                    && is_visible(&rules, id, !model.stored_uses.is_empty(), model.active);
                model
            })
            .collect();
        let total = models.len();
        let visible = models.iter().filter(|model| model.visible()).count();
        let new = models.iter().filter(|model| model.new).count();
        if !all {
            models.retain(ModelView::visible);
        }
        ProviderView {
            name: provider.name.clone(),
            enabled: provider.enabled,
            logged_in: provider_is_logged_in(&self.state.config, &provider.name),
            rule: rules.visibility.unwrap_or_default(),
            rule_models: rules.models.unwrap_or_default(),
            total,
            visible,
            new,
            models,
        }
    }

    fn model(&self, provider: &ProviderToml, id: &str) -> ModelView {
        let config = &self.state.config;
        let target = ModelRef::new(provider.name.as_str(), id);
        let vendor = lifecycle_vendor(&provider.name, &provider.base_url);
        let entry = self.entry(&target);
        let catalog = self.descriptors.iter().find(|descriptor| {
            descriptor.provider.as_str() == vendor && descriptor.model.as_str() == id
        });
        let confirmed =
            |known: Option<bool>, catalog_yes: bool| known.or_else(|| catalog_yes.then_some(true));
        let positive = |value: Option<u64>| value.filter(|value| *value > 0);
        let lifecycle = match lookup(&self.lifecycles, vendor, id)
            .map(|entry| entry.lifecycle.status(self.now))
        {
            Some(LifecycleStatus::Active) => "active",
            Some(LifecycleStatus::Deprecated) => "deprecated",
            Some(LifecycleStatus::RetirementWindow) => "retirement_window",
            Some(LifecycleStatus::Retired) => "retired",
            None => "unknown",
        };
        let stored_uses = stored(self.uses, &target);
        ModelView {
            name: entry.effective.name.clone(),
            aliases: entry.effective.aliases.clone(),
            context_window: positive(entry.effective.context_window)
                .or_else(|| positive(catalog.map(|model| u64::from(model.context_window)))),
            max_tokens: positive(entry.effective.max_tokens).or_else(|| {
                positive(
                    catalog
                        .and_then(|model| model.max_output_tokens)
                        .map(u64::from),
                )
            }),
            image_input: confirmed(
                entry.capability(ModelCapability::ImageInput),
                catalog.is_some_and(|model| model.capabilities.image_input),
            ),
            reasoning: confirmed(
                entry.capability(ModelCapability::Reasoning),
                catalog.is_some_and(|model| model.capabilities.reasoning != ReasoningSupport::None),
            ),
            tool_calling: confirmed(
                entry.capability(ModelCapability::ToolCalling),
                catalog.is_some_and(|model| {
                    model.capabilities.tool_calling != ToolCallingSupport::None
                }),
            ),
            own_fields: entry.own_fields,
            active: stored_uses
                .iter()
                .any(|usage| usage.usage == ModelUse::LiveSession),
            stored_uses,
            implied_uses: implied(self.uses, &target),
            lifecycle,
            files: config.model_files.get(&target).cloned().unwrap_or_default(),
            favorite: false,
            new: false,
            test_model: false,
            hidden_by_rule: false,
            visible_because_used: false,
            target,
        }
    }

    /// Der geladene Eintrag. Ohne Modelldatei, also nur aus der
    /// Zulassungsliste, ein leerer mit den eigenen Werten.
    fn entry(&self, target: &ModelRef) -> ModelEntry {
        let config = &self.state.config;
        if let Some(entry) = config.model_index.get(target) {
            return entry.clone();
        }
        let reported = config
            .find_model(target)
            .cloned()
            .unwrap_or_else(|| ModelToml {
                id: target.id.clone(),
                name: None,
                provider: target.provider.clone(),
                aliases: Vec::new(),
                context_window: None,
                max_tokens: None,
                prompt_caching: None,
                reasoning: false,
                input_types: Vec::new(),
                capabilities: ModelCapabilitiesToml::default(),
                default_reasoning_effort: None,
                stream: None,
                rate_limit: None,
            });
        let mut effective = reported.clone();
        let mut own_fields = BTreeSet::new();
        if let Some(own) = config.model_prefs.model(target) {
            own.apply_to(&mut effective);
            own_fields = own.own_fields();
        }
        ModelEntry {
            effective,
            reported,
            own_fields,
            file: None,
        }
    }
}

#[cfg(test)]
mod json_tests {
    use super::*;

    fn usage(usage: ModelUse, layer: Option<UseLayer>, implied: bool) -> ModelUsage {
        ModelUsage {
            usage,
            place: "config.toml".to_owned(),
            layer,
            implied,
            targets: BTreeSet::new(),
            providers: BTreeSet::new(),
        }
    }

    fn sample() -> ModelsView {
        let model = ModelView {
            target: ModelRef::new("p", "org/m"),
            name: Some("Modell".to_owned()),
            aliases: vec!["kurz".to_owned()],
            context_window: Some(8),
            max_tokens: None,
            image_input: None,
            reasoning: Some(false),
            tool_calling: None,
            own_fields: [ModelField::Name, ModelField::DefaultReasoningEffort]
                .into_iter()
                .collect(),
            stored_uses: vec![
                usage(
                    ModelUse::Role(ModelRole::CompactionSummary),
                    Some(UseLayer::Home),
                    false,
                ),
                usage(ModelUse::Preset("büro".to_owned()), None, false),
                usage(ModelUse::LiveSession, Some(UseLayer::Project), false),
            ],
            implied_uses: vec![usage(ModelUse::FastModel, Some(UseLayer::Profile), true)],
            lifecycle: "retirement_window",
            files: vec![PathBuf::from("/x/models/m.toml")],
            favorite: true,
            new: false,
            test_model: true,
            active: true,
            hidden_by_rule: true,
            visible_because_used: true,
        };
        ModelsView {
            providers: vec![ProviderView {
                name: "p".to_owned(),
                enabled: true,
                logged_in: false,
                rule: ModelVisibility::Except,
                rule_models: vec!["org/m".to_owned()],
                total: 2,
                visible: 1,
                new: 0,
                models: vec![model],
            }],
            unreadable: vec!["personal_uia".to_owned()],
        }
    }

    #[test]
    fn view_survives_json() {
        let view = sample();
        let mut value = view.to_json();
        value["action"] = json!("manage");
        value["presets"] = json!({});
        assert_eq!(ModelsView::from_json(&value), Some(view));
    }

    #[test]
    fn unknown_lifecycle_stays_unknown() {
        let mut value = sample().to_json();
        value["providers"][0]["models"][0]["lifecycle"] = json!("sunset");
        let read = ModelsView::from_json(&value);
        assert_eq!(
            read.map(|view| view.providers[0].models[0].lifecycle),
            Some("unknown")
        );
    }

    #[test]
    fn malformed_json_is_no_view() {
        assert_eq!(ModelsView::from_json(&json!({})), None);
        assert_eq!(ModelsView::from_json(&json!({ "providers": [] })), None);
        for (pointer, bad) in [
            ("/providers", json!(null)),
            ("/unreadable", json!([1])),
            ("/providers/0/rule", json!("some")),
            ("/providers/0/visible", json!(3)),
            ("/providers/0/models", json!([{}])),
            ("/providers/0/models/0/context_window", json!("8")),
            ("/providers/0/models/0/own_fields", json!(["colour"])),
            ("/providers/0/models/0/stored_uses/0/kind", json!("other")),
            ("/providers/0/models/0/stored_uses/0/layer", json!("system")),
        ] {
            let mut value = sample().to_json();
            let slot = value.pointer_mut(pointer);
            assert!(slot.is_some(), "{pointer}");
            if let Some(slot) = slot {
                *slot = bad;
            }
            assert_eq!(ModelsView::from_json(&value), None, "{pointer}");
        }
    }
}
