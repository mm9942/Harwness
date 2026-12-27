//! „Benutzt von“: jede Stelle, die ein Modell oder einen Anbieter nennt.
//!
//! # Hintergrund
//! Ein Modell darf erst entfernt werden, wenn nichts mehr darauf verweist.
//! Die Verweise liegen verstreut: Rollen, UIA-Worker, interne Stellen, DoD,
//! Agenten, Zulassungslisten, Zusammenstellungen. Dieses Modul zählt sie auf.
//! Es liest nur [`ResolvedConfig`] und schreibt nichts.
//!
//! # Regel
//! - Ein Verweis mit Anbieter trifft das Modell dieses Anbieters. Ein Verweis
//!   ohne Anbieter trifft **jedes** Modell mit dieser ID, diesem Alias oder
//!   diesem Schlüssel. Kennt der genannte Anbieter das Modell nicht, zählen
//!   ebenfalls alle gleichnamigen: ein veralteter Anbietername darf den Schutz
//!   nicht öffnen.
//! - Die Zulassungsliste eines Anbieters ist kein Verweis auf sein eigenes
//!   Modell, sonst ließe sich nie etwas entfernen.
//! - Sichtbarkeit und `enabled` spielen keine Rolle.
//! - [`ModelUsage::implied`] kennzeichnet Verwendungen, die das Programm nur
//!   ableitet. Ob sie eine Änderung verhindern, entscheidet der Aufrufer.
//!
//! # Was hier fehlt
//! Agentendefinitionen der DSL ([`ResolvedConfig::agent_sources`], `[models]`
//! mit `provider`, `model`, `fallbacks`) sind in dieser Crate ungeparst.
//! `harw-ops` übergibt dafür je Haupt- und Ersatzmodell eine [`ExternalUse`],
//! ebenso für persönliche UIAs und laufende Sitzungen. Lässt sich eine solche
//! Quelle nicht lesen oder ist [`ResolvedConfig::model_prefs_broken`] nicht
//! leer, ist die Aufzählung unvollständig: der Aufrufer muss das Entfernen
//! dann ablehnen.
//!
//! Steht in [`crate::ModelPrefs::refused_presets`] etwas, fehlen hier die
//! Modelle dieser Zusammenstellungen. Wer entfernt, muss dann ablehnen, wie
//! bei einer defekten Datei.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use crate::discovery::ResolvedConfig;
use crate::error::ConfigResult;
use crate::internal_models::{
    InternalModelChoice, InternalModelPoint, InternalModelSource, fast_model_for_active_provider,
    resolve_internal_model,
};
use crate::model_prefs::{ModelRef, PresetValue, RolePreset, preset_key_allowed};
use crate::role_models::ModelRole;
use crate::role_presets::{RoleLayers, layer_value, parse_layer};
use crate::uia_worker_models::{
    UIA_WORKER_ROLES, UiaWorkerModelChoice, UiaWorkerModelsToml, canonical_name,
};

/// Ort des Triage-Modells; kein Schlüssel einer Zusammenstellung.
const DOD_TRIAGE_KEY: &str = "dod.triage.model";

/// Art einer Verwendung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelUse {
    /// `default_provider`/`default_model`.
    DefaultModel,
    /// Modellrolle mit eigener Wahl.
    Role(ModelRole),
    /// Rolle aus [`UIA_WORKER_ROLES`] mit eigener Wahl.
    UiaWorker(String),
    /// `[dod.triage] model`.
    DodTriage,
    /// Schnelles Modell des aktiven Anbieters.
    FastModel,
    /// Agent samt Ersatzmodellen.
    Agent(String),
    /// Zulassungsliste eines **anderen** Anbieters.
    ProviderList(String),
    /// Zusammenstellung der Modellrollen.
    Preset(String),
    /// Testmodell des genannten Anbieters.
    TestModel(String),
    /// Persönliche UIA (nur über [`ExternalUse`]).
    PersonalUia(String),
    /// Laufende Sitzung (nur über [`ExternalUse`]).
    LiveSession,
}

impl ModelUse {
    /// Stabiler Schlüssel der Art, z. B. für JSON.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::DefaultModel => "default_model",
            Self::Role(_) => "role",
            Self::UiaWorker(_) => "uia_worker",
            Self::DodTriage => "dod_triage",
            Self::FastModel => "fast_model",
            Self::Agent(_) => "agent",
            Self::ProviderList(_) => "provider_list",
            Self::Preset(_) => "preset",
            Self::TestModel(_) => "test_model",
            Self::PersonalUia(_) => "personal_uia",
            Self::LiveSession => "live_session",
        }
    }

    /// Name der Stelle innerhalb ihrer Art; ohne eigenen Namen [`Self::kind`].
    #[must_use]
    pub fn name(&self) -> &str {
        match self {
            Self::Role(role) => role.key(),
            Self::UiaWorker(name)
            | Self::Agent(name)
            | Self::ProviderList(name)
            | Self::Preset(name)
            | Self::TestModel(name)
            | Self::PersonalUia(name) => name,
            Self::DefaultModel | Self::DodTriage | Self::FastModel | Self::LiveSession => {
                self.kind()
            }
        }
    }
}

/// Ebene, aus der ein Verweis stammt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseLayer {
    Home,
    Profile,
    Project,
}

/// Eine Stelle, die Modelle oder Anbieter benutzt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelUsage {
    pub usage: ModelUse,
    /// Fundort, sprachneutral: `config.toml`-Schlüssel oder eine Bezeichnung
    /// wie bei [`crate::discovery::ConfigDiagnostic`].
    pub place: String,
    /// Ebene, sofern bekannt (siehe [`annotate_layers`]); `None` heißt
    /// unbekannt.
    pub layer: Option<UseLayer>,
    /// `true`, wenn kein gespeicherter Verweis vorliegt, sondern das Programm
    /// dieses Modell von sich aus wählt. Ob das zählt, entscheidet der
    /// Aufrufer.
    pub implied: bool,
    /// Alle Modelle, die gemeint sein können. Leer, wenn kein bekanntes Modell
    /// passt.
    pub targets: BTreeSet<ModelRef>,
    /// Genannte Anbieter und die Anbieter aller [`Self::targets`].
    pub providers: BTreeSet<String>,
}

/// Ein Verweis, den diese Crate nicht selbst kennt (siehe Moduldoku).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalUse {
    pub usage: ModelUse,
    /// Fundort, sprachneutral.
    pub place: String,
    pub layer: Option<UseLayer>,
    /// `None`: der Verweis nennt keinen Anbieter und zählt für jeden.
    pub provider: Option<String>,
    /// Modell-ID oder Alias; leer, wenn nur der Anbieter genannt ist.
    pub model: String,
}

/// Zählt alle Verwendungen auf, in stabiler Reihenfolge: erst die
/// Konfiguration, zuletzt `external`.
#[must_use]
pub fn all_uses(config: &ResolvedConfig, external: &[ExternalUse]) -> Vec<ModelUsage> {
    let catalog = Catalog::new(config);
    let mut uses = Vec::new();
    push_roles(&catalog, &mut uses);
    push_dod_triage(&catalog, &mut uses);
    push_agents(&catalog, &mut uses);
    push_provider_lists(&catalog, &mut uses);
    push_prefs(&catalog, &mut uses);
    push_implied(&catalog, &mut uses);
    for entry in external {
        let mut found = Found::default();
        found.reference(&catalog, entry.provider.as_deref(), Some(&entry.model));
        let mut usage = found.into_usage(entry.usage.clone(), entry.place.clone());
        usage.layer = entry.layer;
        uses.push(usage);
    }
    uses
}

/// Verwendungen des Modells `target`, auch die nur möglichen: siehe Regel in
/// der Moduldoku.
#[must_use]
pub fn model_uses(
    config: &ResolvedConfig,
    external: &[ExternalUse],
    target: &ModelRef,
) -> Vec<ModelUsage> {
    let target = ModelRef::new(canonical_name(config, &target.provider), target.id.as_str());
    let mut uses = all_uses(config, external);
    uses.retain(|usage| usage.targets.contains(&target));
    uses
}

/// Verwendungen des Anbieters `provider`, ohne sein eigenes Testmodell: das
/// ist eine Einstellung dieses Anbieters und fällt mit ihm weg.
#[must_use]
pub fn provider_uses(
    config: &ResolvedConfig,
    external: &[ExternalUse],
    provider: &str,
) -> Vec<ModelUsage> {
    let provider = canonical_name(config, provider);
    let mut uses = all_uses(config, external);
    uses.retain(|usage| {
        usage.providers.contains(&provider)
            && !matches!(&usage.usage, ModelUse::TestModel(owner) if *owner == provider)
    });
    uses
}

/// Trägt die Ebene nach, aus der ein `config.toml`-Verweis stammt: die
/// stärkste, die den Schlüssel setzt. Schon bekannte Ebenen und Verweise aus
/// anderen Dateien bleiben unverändert.
///
/// # Errors
/// Die Fehler beim Lesen einer Ebene; `uses` ist dann unverändert.
pub fn annotate_layers(uses: &mut [ModelUsage], layers: &RoleLayers<'_>) -> ConfigResult<()> {
    let home = parse_layer(layers.home)?;
    let profile = parse_layer(layers.profile)?;
    let project = layers.project.map(parse_layer).transpose()?;
    let mut found = Vec::new();
    for (index, usage) in uses.iter().enumerate() {
        let key = usage.place.as_str();
        // `[dod.triage]` gilt nur aus Home und Profil.
        let project = match key {
            DOD_TRIAGE_KEY => None,
            _ if preset_key_allowed(key) => project.as_ref(),
            _ => continue,
        };
        if usage.layer.is_some() {
            continue;
        }
        for (table, layer) in [
            (project, UseLayer::Project),
            (Some(&profile), UseLayer::Profile),
            (Some(&home), UseLayer::Home),
        ] {
            let Some(table) = table else { continue };
            if layer_value(table, key)?.is_some() {
                found.push((index, layer));
                break;
            }
        }
    }
    for (index, layer) in found {
        if let Some(usage) = uses.get_mut(index) {
            usage.layer = Some(layer);
        }
    }
    Ok(())
}

/// Alle bekannten Modelle und die Namen, unter denen sie gemeint sein können.
/// Anbieter sind kanonisiert.
struct Catalog<'a> {
    config: &'a ResolvedConfig,
    /// Modelle mit Modelldatei.
    filed: BTreeMap<ModelRef, BTreeSet<&'a str>>,
    /// `filed` und die Einträge der Zulassungslisten.
    known: BTreeMap<ModelRef, BTreeSet<&'a str>>,
}

impl<'a> Catalog<'a> {
    fn new(config: &'a ResolvedConfig) -> Self {
        let mut filed: BTreeMap<ModelRef, BTreeSet<&'a str>> = BTreeMap::new();
        let entries = config
            .model_index
            .values()
            .map(|entry| (None::<&'a str>, &entry.effective))
            .chain(
                config
                    .models
                    .iter()
                    .map(|(key, model)| (Some(key.as_str()), model)),
            );
        for (key, model) in entries {
            let target = ModelRef::new(canonical_name(config, &model.provider), model.id.as_str());
            let names = filed.entry(target).or_default();
            names.insert(model.id.as_str());
            names.extend(model.aliases.iter().map(String::as_str));
            names.extend(key);
        }
        let mut known = filed.clone();
        for provider in config.providers.values() {
            for id in &provider.models {
                known
                    .entry(ModelRef::new(provider.name.as_str(), id.as_str()))
                    .or_default()
                    .insert(id);
            }
        }
        Self {
            config,
            filed,
            known,
        }
    }

    /// Jedes Modell, das `name` meinen kann, bei jedem Anbieter.
    fn bare(&self, name: &str) -> BTreeSet<ModelRef> {
        let split = name
            .split_once('/')
            .map(|(provider, model)| (canonical_name(self.config, provider), model));
        self.known
            .iter()
            .filter(|(target, names)| {
                names.contains(name)
                    || split.as_ref().is_some_and(|(provider, model)| {
                        target.provider == *provider && names.contains(*model)
                    })
            })
            .map(|(target, _)| target.clone())
            .collect()
    }

    /// Das Modell `name` bei `provider`. Kennt er es nicht, das genannte Paar
    /// und jedes gleichnamige Modell.
    fn pair(&self, provider: &str, name: &str) -> BTreeSet<ModelRef> {
        let provider = canonical_name(self.config, provider);
        let mut all = self.bare(name);
        if all.iter().any(|target| target.provider == provider) {
            all.retain(|target| target.provider == provider);
        } else {
            all.insert(ModelRef::new(provider, name));
        }
        all
    }

    /// Ob `provider` für `name` eine eigene Modelldatei hat.
    fn has_file(&self, provider: &str, name: &str) -> bool {
        self.filed
            .iter()
            .any(|(target, names)| target.provider == provider && names.contains(name))
    }
}

/// Sammelt, was eine Stelle nennt.
#[derive(Default)]
struct Found {
    /// Ob die Stelle überhaupt etwas nennt.
    named: bool,
    targets: BTreeSet<ModelRef>,
    providers: BTreeSet<String>,
}

impl Found {
    /// Verweis aus Anbieter und Modell; fehlt der Anbieter, zählt jeder.
    fn reference(&mut self, catalog: &Catalog<'_>, provider: Option<&str>, model: Option<&str>) {
        let provider = set_text(provider);
        let model = set_text(model);
        self.named |= provider.is_some() || model.is_some();
        if let Some(name) = provider {
            self.providers.insert(canonical_name(catalog.config, name));
        }
        match (provider, model) {
            (Some(provider), Some(name)) => self.targets.extend(catalog.pair(provider, name)),
            (None, Some(name)) => self.targets.extend(catalog.bare(name)),
            (_, None) => {}
        }
    }

    /// Verweis ohne eigenen Anbieter, der zur Laufzeit bei `default_provider`
    /// gesucht wird: beide Lesarten zählen.
    fn with_default(&mut self, catalog: &Catalog<'_>, default: Option<&str>, model: &str) {
        self.reference(catalog, None, Some(model));
        if set_text(default).is_some() && set_text(Some(model)).is_some() {
            self.reference(catalog, default, Some(model));
        }
    }

    /// Wahl einer internen Stelle. Eine leere Wahl nennt nichts.
    fn choice(
        &mut self,
        catalog: &Catalog<'_>,
        default: Option<&str>,
        choice: &InternalModelChoice,
    ) {
        match (set_text(choice.provider.as_deref()), &choice.model) {
            (None, Some(model)) => self.with_default(catalog, default, model),
            (provider, model) => self.reference(catalog, provider, model.as_deref()),
        }
    }

    /// Wert unter `[uia_worker_models]`. „wie UIA“ nennt nichts.
    fn uia_worker(&mut self, catalog: &Catalog<'_>, raw: &str) {
        match UiaWorkerModelChoice::parse(raw) {
            Some(UiaWorkerModelChoice::FollowUia) => {}
            Some(UiaWorkerModelChoice::Fixed { provider, model }) => {
                self.reference(catalog, Some(&provider), Some(&model));
            }
            None => self.reference(catalog, None, Some(raw)),
        }
    }

    fn into_usage(mut self, usage: ModelUse, place: impl Into<String>) -> ModelUsage {
        self.providers
            .extend(self.targets.iter().map(|target| target.provider.clone()));
        ModelUsage {
            usage,
            place: place.into(),
            layer: None,
            implied: false,
            targets: self.targets,
            providers: self.providers,
        }
    }

    /// Hängt die Verwendung an, sofern die Stelle etwas nennt.
    fn push(self, uses: &mut Vec<ModelUsage>, usage: ModelUse, place: impl Into<String>) {
        if self.named {
            uses.push(self.into_usage(usage, place));
        }
    }
}

/// Getrimmter Text; ein leerer zählt als nicht gesetzt.
fn set_text(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|text| !text.is_empty())
}

/// Interne Stellen mit ihrer Rolle, in Anzeige-Reihenfolge.
fn internal_points() -> impl Iterator<Item = (ModelRole, InternalModelPoint)> {
    ModelRole::ALL
        .into_iter()
        .filter_map(|role| role.internal_point().map(|point| (role, point)))
}

fn internal_place(point: InternalModelPoint) -> String {
    format!("internal_models.{}", point.key())
}

/// Nach Schlüssel sortiert, damit die Reihenfolge stabil ist.
fn sorted<T>(map: &HashMap<String, T>) -> Vec<(&String, &T)> {
    let mut entries: Vec<(&String, &T)> = map.iter().collect();
    entries.sort_unstable_by_key(|(key, _)| *key);
    entries
}

fn push_roles(catalog: &Catalog<'_>, uses: &mut Vec<ModelUsage>) {
    let harness = &catalog.config.harness;
    let default_provider = harness.default_provider.as_deref();
    for (usage, provider, model, provider_place, model_place) in [
        (
            ModelUse::DefaultModel,
            default_provider,
            harness.default_model.as_deref(),
            "default_provider",
            "default_model",
        ),
        // Auch ein gerade unwirksamer UIA-Pin ist ein gespeicherter Verweis.
        (
            ModelUse::Role(ModelRole::Uia),
            harness.uia_provider.as_deref(),
            harness.uia_model.as_deref(),
            "uia_provider",
            "uia_model",
        ),
    ] {
        let mut found = Found::default();
        found.reference(catalog, provider, model);
        let place = if set_text(model).is_some() {
            model_place
        } else {
            provider_place
        };
        found.push(uses, usage, place);
    }

    let mut found = Found::default();
    found.reference(catalog, None, harness.uia_worker_model.as_deref());
    found.push(
        uses,
        ModelUse::Role(ModelRole::UiaWorker),
        "uia_worker_model",
    );

    for role in UIA_WORKER_ROLES {
        let (Some(key), Some(raw)) = (
            UiaWorkerModelsToml::toml_key(role),
            harness.uia_worker_models.get(role),
        ) else {
            continue;
        };
        let mut found = Found::default();
        found.uia_worker(catalog, raw);
        found.push(
            uses,
            ModelUse::UiaWorker(role.to_owned()),
            format!("uia_worker_models.{key}"),
        );
    }

    for (role, point) in internal_points() {
        if let Some(choice) = harness.internal_models.choice(point) {
            let mut found = Found::default();
            found.choice(catalog, default_provider, choice);
            found.push(uses, ModelUse::Role(role), internal_place(point));
        }
    }

    if let Some(model) = &harness.session.title_model {
        // Beschrieben ist `anbieter/modell`, gesucht wird bei
        // `default_provider`: beides zählt.
        let mut found = Found::default();
        found.with_default(catalog, default_provider, model);
        found.push(
            uses,
            ModelUse::Role(ModelRole::SessionTitle),
            "session.title_model",
        );
    }
}

fn push_dod_triage(catalog: &Catalog<'_>, uses: &mut Vec<ModelUsage>) {
    let triage = &catalog.config.dod.triage;
    let mut found = Found::default();
    match triage.provider_and_model() {
        Some((provider, model)) => found.reference(catalog, Some(provider), Some(model)),
        None => found.reference(catalog, None, triage.model.as_deref()),
    }
    found.push(uses, ModelUse::DodTriage, DOD_TRIAGE_KEY);
}

fn push_agents(catalog: &Catalog<'_>, uses: &mut Vec<ModelUsage>) {
    for (name, agent) in sorted(&catalog.config.agents) {
        let mut found = Found::default();
        // Das erste und jedes Ersatzmodell, alle ohne Anbieter.
        for model in &agent.models {
            found.reference(catalog, None, Some(model));
        }
        for provider in agent
            .providers
            .iter()
            .chain(&agent.primary_provider)
            .chain(&agent.secondary_providers)
        {
            found.reference(catalog, Some(provider), None);
        }
        found.push(
            uses,
            ModelUse::Agent(name.clone()),
            format!("agent '{name}' models"),
        );
    }
}

/// Zulassungslisten, die sich auf die Modelldatei eines anderen Anbieters
/// stützen, weil der eigene keine hat.
fn push_provider_lists(catalog: &Catalog<'_>, uses: &mut Vec<ModelUsage>) {
    for (key, provider) in sorted(&catalog.config.providers) {
        let mut found = Found::default();
        for model in &provider.models {
            if !catalog.has_file(&provider.name, model) {
                found.targets.extend(
                    catalog
                        .bare(model)
                        .into_iter()
                        .filter(|target| target.provider != provider.name),
                );
            }
        }
        found.named = !found.targets.is_empty();
        found.push(
            uses,
            ModelUse::ProviderList(provider.name.clone()),
            format!("provider '{key}' models"),
        );
    }
}

/// Testmodelle und Zusammenstellungen aus `model-prefs.toml`.
fn push_prefs(catalog: &Catalog<'_>, uses: &mut Vec<ModelUsage>) {
    let prefs = &catalog.config.model_prefs;
    for provider in &prefs.providers {
        if let Some(model) = &provider.test_model {
            let mut found = Found::default();
            found.reference(catalog, Some(&provider.name), Some(model));
            found.push(
                uses,
                ModelUse::TestModel(canonical_name(catalog.config, &provider.name)),
                format!("provider '{}' test_model", provider.name),
            );
        }
    }
    for preset in &prefs.presets {
        preset_references(catalog, preset).push(
            uses,
            ModelUse::Preset(preset.name.clone()),
            format!("preset '{}'", preset.name),
        );
    }
}

/// Alles, was eine Zusammenstellung nennt. Schalter und Denkstufen nennen
/// kein Modell.
fn preset_references(catalog: &Catalog<'_>, preset: &RolePreset) -> Found {
    let text = |key: &str| match preset.values.get(key) {
        Some(PresetValue::Text(text)) => Some(text.as_str()),
        _ => None,
    };
    let default_provider = text("default_provider");
    let mut found = Found::default();
    found.reference(catalog, default_provider, text("default_model"));
    found.reference(catalog, text("uia_provider"), text("uia_model"));
    found.reference(catalog, None, text("uia_worker_model"));
    if let Some(model) = text("session.title_model") {
        found.with_default(catalog, default_provider, model);
    }
    for (key, value) in &preset.values {
        match value {
            PresetValue::Text(raw) if key.starts_with("uia_worker_models.") => {
                found.uia_worker(catalog, raw);
            }
            PresetValue::Choice(choice) => found.choice(catalog, default_provider, choice),
            PresetValue::Text(_) | PresetValue::Flag(_) => {}
        }
    }
    found
}

/// Modelle, die das Programm ohne gespeicherten Verweis wählt.
fn push_implied(catalog: &Catalog<'_>, uses: &mut Vec<ModelUsage>) {
    let config = catalog.config;
    for (role, point) in internal_points() {
        let resolved = resolve_internal_model(config, point);
        let (usage, provider, model) = match resolved.source {
            InternalModelSource::Explicit => continue,
            InternalModelSource::OpenRouterDefault => {
                (ModelUse::Role(role), resolved.provider, resolved.model)
            }
            InternalModelSource::MainModel => {
                if !matches!(role, ModelRole::AutoClassifier | ModelRole::WorkDriverJudge) {
                    continue;
                }
                let Some((provider, model)) = fast_model_for_active_provider(config) else {
                    continue;
                };
                (ModelUse::FastModel, provider, Some(model))
            }
        };
        let mut found = Found::default();
        found.reference(catalog, provider.as_deref(), model.as_deref());
        let mut usage = found.into_usage(usage, internal_place(point));
        usage.implied = true;
        uses.push(usage);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dod_toml::DodTriageSection;
    use crate::model_index::ModelEntry;
    use crate::model_prefs::ModelPrefs;
    use crate::model_toml::ModelToml;
    use crate::provider_toml::ProviderToml;
    use crate::test_support::{TestError, TestResult, ctx};

    fn add_provider(config: &mut ResolvedConfig, name: &str, models: &[&str]) -> TestResult {
        let provider: ProviderToml = toml::from_str(&format!(
            "name = {name:?}\napi = \"openai-chat\"\nbase_url = \"https://example.invalid/v1\"\n\
             auth = \"env:TEST_API_KEY\"\nmodels = {models:?}\n"
        ))
        .map_err(ctx("Anbieter lesen"))?;
        config.providers.insert(name.to_owned(), provider);
        Ok(())
    }

    /// Wie beim Laden: der Index behält beide Anbieter, die alte Map nur den
    /// letzten.
    fn add_model(
        config: &mut ResolvedConfig,
        provider: &str,
        id: &str,
        aliases: &[&str],
    ) -> TestResult {
        let model: ModelToml = toml::from_str(&format!(
            "id = {id:?}\nprovider = {provider:?}\naliases = {aliases:?}\n"
        ))
        .map_err(ctx("Modell lesen"))?;
        config.model_index.insert(
            ModelRef::new(provider, id),
            ModelEntry {
                effective: model.clone(),
                reported: model.clone(),
                own_fields: BTreeSet::new(),
                file: None,
            },
        );
        config.models.insert(id.to_owned(), model);
        Ok(())
    }

    /// Anbieter `a` und `b` mit je einem eigenen Modell und dem gemeinsamen
    /// `m`; `a/used` heißt auch `kurz`.
    fn config() -> TestResult<ResolvedConfig> {
        let mut config = ResolvedConfig::default();
        add_provider(&mut config, "a", &["used", "m"])?;
        add_provider(&mut config, "b", &[])?;
        add_model(&mut config, "a", "used", &["kurz"])?;
        add_model(&mut config, "a", "free", &[])?;
        add_model(&mut config, "b", "other", &[])?;
        add_model(&mut config, "a", "m", &[])?;
        add_model(&mut config, "b", "m", &[])?;
        Ok(config)
    }

    fn used() -> ModelRef {
        ModelRef::new("a", "used")
    }

    /// Prüft genau eine Verwendung von `target` und dass `a/free` frei bleibt.
    fn assert_only_use(
        config: &ResolvedConfig,
        external: &[ExternalUse],
        target: &ModelRef,
        (kind, name, place): (&str, &str, &str),
    ) -> TestResult<ModelUsage> {
        let uses = model_uses(config, external, target);
        let [usage] = uses.as_slice() else {
            return Err(TestError::Unexpected(format!(
                "{kind}: eine Verwendung erwartet, war {uses:?}"
            )));
        };
        assert_eq!(usage.usage.kind(), kind);
        assert_eq!(usage.usage.name(), name);
        assert_eq!(usage.place, place);
        assert!(usage.providers.contains(&target.provider));
        assert!(
            model_uses(config, external, &ModelRef::new("a", "free")).is_empty(),
            "{kind}"
        );
        Ok(usage.clone())
    }

    fn choice(provider: Option<&str>, model: Option<&str>) -> InternalModelChoice {
        InternalModelChoice {
            provider: provider.map(str::to_owned),
            model: model.map(str::to_owned),
        }
    }

    fn external(usage: ModelUse, provider: Option<&str>, model: &str) -> ExternalUse {
        ExternalUse {
            usage,
            place: "extern".to_owned(),
            layer: None,
            provider: provider.map(str::to_owned),
            model: model.to_owned(),
        }
    }

    /// Schaltet die abgeleiteten Schnellmodelle ab: beide Stellen nutzen dann
    /// eine gespeicherte Wahl bei `b`.
    fn pin_fast_points(config: &mut ResolvedConfig) {
        for point in [
            InternalModelPoint::AutoClassifier,
            InternalModelPoint::WorkDriverJudge,
        ] {
            config
                .harness
                .internal_models
                .set_choice(point, Some(choice(Some("b"), Some("other"))));
        }
    }

    #[test]
    fn unused_models_have_no_uses() -> TestResult {
        // Die eigene Zulassungsliste von `a` blockiert `a/used` nicht.
        assert!(all_uses(&config()?, &[]).is_empty());
        Ok(())
    }

    #[test]
    fn default_model_and_uia_pin_are_uses() -> TestResult {
        let mut config = config()?;
        pin_fast_points(&mut config);
        config.harness.default_provider = Some("a".to_owned());
        config.harness.default_model = Some("used".to_owned());
        let expected = ("default_model", "default_model", "default_model");
        assert!(!assert_only_use(&config, &[], &used(), expected)?.implied);

        config.harness.default_provider = None;
        config.harness.default_model = None;
        config.harness.uia_provider = Some("a".to_owned());
        config.harness.uia_model = Some("used".to_owned());
        assert_only_use(&config, &[], &used(), ("role", "uia", "uia_model"))?;

        // Nur der Anbieter ist genannt: eine Verwendung des Anbieters.
        config.harness.uia_model = None;
        let uses = provider_uses(&config, &[], "a");
        assert_eq!(uses.len(), 1);
        assert_eq!(uses[0].place, "uia_provider");
        assert!(uses[0].targets.is_empty());
        Ok(())
    }

    #[test]
    fn uia_worker_choices_are_uses() -> TestResult {
        let mut config = config()?;
        config.harness.uia_worker_model = Some("used".to_owned());
        let expected = ("role", "uia-worker", "uia_worker_model");
        assert_only_use(&config, &[], &used(), expected)?;

        config.harness.uia_worker_model = None;
        let workers = &mut config.harness.uia_worker_models;
        workers.set("uia-writer", Some("a/used".to_owned()));
        workers.set("uia-explorer", Some("uia".to_owned()));
        let expected = ("uia_worker", "uia-writer", "uia_worker_models.uia_writer");
        assert_only_use(&config, &[], &used(), expected)?;
        assert_eq!(all_uses(&config, &[]).len(), 1);

        // Ein unlesbarer Wert zählt als Name ohne Anbieter.
        config
            .harness
            .uia_worker_models
            .set("uia-writer", Some("used".to_owned()));
        assert_only_use(&config, &[], &used(), expected)?;
        Ok(())
    }

    #[test]
    fn internal_models_and_title_model_are_uses() -> TestResult {
        let mut config = config()?;
        for selected in [choice(Some("a"), Some("used")), choice(None, Some("used"))] {
            config
                .harness
                .internal_models
                .set_choice(InternalModelPoint::Explorer, Some(selected));
            let expected = ("role", "explorer", "internal_models.explorer");
            assert_only_use(&config, &[], &used(), expected)?;
        }
        config
            .harness
            .internal_models
            .set_choice(InternalModelPoint::Explorer, Some(choice(None, None)));
        assert!(all_uses(&config, &[]).is_empty());

        for text in ["used", "a/used"] {
            config.harness.session.title_model = Some(text.to_owned());
            let expected = ("role", "title", "session.title_model");
            assert_only_use(&config, &[], &used(), expected)?;
        }
        Ok(())
    }

    #[test]
    fn dod_triage_is_a_use() -> TestResult {
        let mut config = config()?;
        for text in ["a/used", "used"] {
            config.dod.triage = DodTriageSection {
                model: Some(text.to_owned()),
                ..DodTriageSection::default()
            };
            let expected = ("dod_triage", "dod_triage", "dod.triage.model");
            assert_only_use(&config, &[], &used(), expected)?;
        }
        Ok(())
    }

    #[test]
    fn agents_count_with_every_fallback() -> TestResult {
        let mut config = config()?;
        config.agents.insert(
            "planer".to_owned(),
            toml::from_str(
                "name = \"planer\"\nmodels = [\"other\", \"used\"]\nprimary_provider = \"b\"\n",
            )
            .map_err(ctx("Agent lesen"))?,
        );
        let expected = ("agent", "planer", "agent 'planer' models");
        let usage = assert_only_use(&config, &[], &used(), expected)?;
        assert!(usage.targets.contains(&ModelRef::new("b", "other")));

        // DSL-Agenten kommen von außen, je Haupt- und Ersatzmodell einer.
        config.agents.clear();
        let agent = || ModelUse::Agent("dsl".to_owned());
        let external = [
            external(agent(), Some("b"), "other"),
            external(agent(), None, "used"),
        ];
        assert_only_use(&config, &external, &used(), ("agent", "dsl", "extern"))?;
        assert_eq!(
            model_uses(&config, &external, &ModelRef::new("b", "other")).len(),
            1
        );
        Ok(())
    }

    #[test]
    fn aliases_and_map_keys_are_resolved() -> TestResult {
        let mut config = config()?;
        if let Some(model) = config.models.remove("used") {
            config.models.insert("datei".to_owned(), model);
        }
        for name in ["kurz", "datei", "a/kurz"] {
            config.harness.uia_worker_model = Some(name.to_owned());
            let expected = ("role", "uia-worker", "uia_worker_model");
            assert_only_use(&config, &[], &used(), expected)?;
        }
        Ok(())
    }

    #[test]
    fn foreign_provider_lists_are_uses() -> TestResult {
        let mut config = config()?;
        add_provider(&mut config, "c", &["used", "eigen"])?;
        let expected = ("provider_list", "c", "provider 'c' models");
        let usage = assert_only_use(&config, &[], &used(), expected)?;
        assert_eq!(usage.targets, BTreeSet::from([used()]));
        assert!(provider_uses(&config, &[], "c").is_empty());

        // Mit eigener Modelldatei braucht `c` die von `a` nicht mehr.
        add_model(&mut config, "c", "used", &[])?;
        assert!(model_uses(&config, &[], &used()).is_empty());
        Ok(())
    }

    #[test]
    fn presets_and_test_models_are_uses() -> TestResult {
        for entry in [
            "default_provider = \"a\"\ndefault_model = \"used\"",
            "default_model = \"used\"",
            "uia_provider = \"a\"\nuia_model = \"used\"",
            "uia_worker_model = \"used\"",
            "\"uia_worker_models.uia_writer\" = \"a/used\"",
            "\"internal_models.explorer\" = { model = \"used\" }",
            "\"session.title_model\" = \"a/used\"",
        ] {
            let mut config = config()?;
            config.model_prefs = ModelPrefs::parse(&format!(
                "version = 1\n[[preset]]\nname = \"alltag\"\n[preset.values]\n\
                 \"reasoning.uia\" = \"high\"\n{entry}\n"
            ))
            .map_err(ctx("Zusammenstellung lesen"))?;
            assert_only_use(
                &config,
                &[],
                &used(),
                ("preset", "alltag", "preset 'alltag'"),
            )?;
        }

        let mut config = config()?;
        config.model_prefs = ModelPrefs::parse(
            "version = 1\n[[provider]]\nname = \"a\"\ntest_model = \"used\"\n\
             [[preset]]\nname = \"leer\"\n",
        )
        .map_err(ctx("Testmodell lesen"))?;
        let expected = ("test_model", "a", "provider 'a' test_model");
        assert_only_use(&config, &[], &used(), expected)?;
        // Mit dem Anbieter fällt auch sein Testmodell weg.
        assert!(provider_uses(&config, &[], "a").is_empty());
        Ok(())
    }

    #[test]
    fn derived_models_are_marked_as_implied() -> TestResult {
        let mut config = config()?;
        add_model(&mut config, "a", "x-mini", &[])?;
        config.harness.default_provider = Some("a".to_owned());
        let fast = ModelRef::new("a", "x-mini");
        let uses = model_uses(&config, &[], &fast);
        let places: Vec<&str> = uses.iter().map(|usage| usage.place.as_str()).collect();
        assert_eq!(
            places,
            [
                "internal_models.auto_classifier",
                "internal_models.work_driver_judge"
            ]
        );
        for usage in &uses {
            assert_eq!(usage.usage, ModelUse::FastModel);
            assert_eq!(usage.usage.kind(), "fast_model");
            assert_eq!(usage.usage.name(), "fast_model");
            assert!(usage.implied);
        }
        assert!(model_uses(&config, &[], &ModelRef::new("a", "free")).is_empty());

        // OpenRouter-Standard ohne gespeicherte Wahl.
        add_provider(&mut config, "openrouter", &[])?;
        let target = ModelRef::new(
            "openrouter",
            InternalModelPoint::Explorer.openrouter_default_model(),
        );
        let uses = model_uses(&config, &[], &target);
        assert!(uses.iter().all(|usage| usage.implied));
        assert!(
            uses.iter()
                .any(|usage| usage.usage == ModelUse::Role(ModelRole::Explorer))
        );
        Ok(())
    }

    #[test]
    fn personal_uias_and_sessions_come_from_outside() -> TestResult {
        let config = config()?;
        for (usage, kind, name) in [
            (
                ModelUse::PersonalUia("mail".to_owned()),
                "personal_uia",
                "mail",
            ),
            (ModelUse::LiveSession, "live_session", "live_session"),
        ] {
            let mut entry = external(usage, Some("a"), "used");
            entry.layer = Some(UseLayer::Profile);
            let found = assert_only_use(&config, &[entry], &used(), (kind, name, "extern"))?;
            assert_eq!(found.layer, Some(UseLayer::Profile));
        }
        // Nur der Anbieter ist bekannt.
        let entry = external(ModelUse::LiveSession, Some("a"), " ");
        assert_eq!(provider_uses(&config, &[entry], "a").len(), 1);
        Ok(())
    }

    /// Zwei Anbieter, eine ID: ohne Anbieter zählt der Verweis für beide, als
    /// Paar nur für einen, mit veraltetem Anbieter wieder für alle.
    #[test]
    fn ambiguous_and_stale_references_protect_every_candidate() -> TestResult {
        let mut config = config()?;
        let (at_a, at_b) = (ModelRef::new("a", "m"), ModelRef::new("b", "m"));
        let bare = [external(ModelUse::Agent("x".to_owned()), None, "m")];
        let pair = [external(ModelUse::Agent("x".to_owned()), Some("a"), "m")];
        assert_eq!(model_uses(&config, &bare, &at_a).len(), 1);
        assert_eq!(model_uses(&config, &bare, &at_b).len(), 1);
        assert_eq!(provider_uses(&config, &bare, "b").len(), 1);
        assert_eq!(model_uses(&config, &pair, &at_a).len(), 1);
        assert!(model_uses(&config, &pair, &at_b).is_empty());

        config.model_index.remove(&at_a);
        if let Some(provider) = config.providers.get_mut("a") {
            provider.models.clear();
        }
        assert_eq!(model_uses(&config, &pair, &at_a).len(), 1);
        assert_eq!(model_uses(&config, &pair, &at_b).len(), 1);

        // Ein unbekannter Name bleibt sichtbar, ohne Ziel.
        let unknown = [external(ModelUse::LiveSession, None, "weg")];
        let uses = all_uses(&config, &unknown);
        assert_eq!(uses.len(), 1);
        assert!(uses[0].targets.is_empty());
        Ok(())
    }

    /// Schlüssel und Name eines Anbieters können sich unterscheiden.
    #[test]
    fn provider_keys_and_names_are_the_same_provider() -> TestResult {
        let mut config = config()?;
        if let Some(mut provider) = config.providers.remove("a") {
            provider.name = "a-name".to_owned();
            config.providers.insert("a".to_owned(), provider);
        }
        let external = [external(ModelUse::LiveSession, Some("a-name"), "used")];
        for name in ["a", "a-name"] {
            let target = ModelRef::new(name, "used");
            assert_eq!(model_uses(&config, &external, &target).len(), 1, "{name}");
            assert_eq!(provider_uses(&config, &external, name).len(), 1, "{name}");
        }
        Ok(())
    }

    #[test]
    fn layers_are_named_only_when_known() -> TestResult {
        let mut config = config()?;
        pin_fast_points(&mut config);
        config.harness.default_provider = Some("a".to_owned());
        config.harness.default_model = Some("used".to_owned());
        config.harness.uia_worker_model = Some("used".to_owned());
        config.harness.session.title_model = Some("used".to_owned());
        config.dod.triage.model = Some("a/used".to_owned());
        config
            .harness
            .uia_worker_models
            .set("uia-writer", Some("a/used".to_owned()));
        let mut uses = model_uses(&config, &[], &used());
        assert!(uses.iter().all(|usage| usage.layer.is_none()));
        annotate_layers(
            &mut uses,
            &RoleLayers {
                home: "default_model = \"used\"\nuia_worker_model = \"used\"\n\
                       [dod.triage]\nmodel = \"a/used\"\n",
                profile: "uia_worker_model = \"used\"\n[session]\ntitle_model = \"alt\"\n",
                project: Some("[session]\ntitle_model = \"used\"\n[dod.triage]\nmodel = \"a/x\"\n"),
            },
        )
        .map_err(ctx("Ebenen zuordnen"))?;
        let layers: Vec<(&str, Option<UseLayer>)> = uses
            .iter()
            .map(|usage| (usage.place.as_str(), usage.layer))
            .collect();
        assert_eq!(
            layers,
            [
                ("default_model", Some(UseLayer::Home)),
                ("uia_worker_model", Some(UseLayer::Profile)),
                ("uia_worker_models.uia_writer", None),
                ("session.title_model", Some(UseLayer::Project)),
                ("dod.triage.model", Some(UseLayer::Home)),
            ]
        );

        let broken = RoleLayers {
            profile: "default_model = ",
            ..RoleLayers::default()
        };
        assert!(annotate_layers(&mut uses, &broken).is_err());
        Ok(())
    }
}
