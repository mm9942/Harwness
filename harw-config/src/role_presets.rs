//! Zusammenstellungen der Modellrollen: Stand erfassen und Umschalten
//! berechnen.
//!
//! # Hintergrund
//! Rollen entstehen aus Home, aktivem Profil und freigegebenem Projekt. Eine
//! Zusammenstellung ([`RolePreset`]) hält den wirksamen Stand aus Home und
//! Profil fest, also auch geerbte Home-Werte, aber nie Projektwerte.
//!
//! # Regel
//! - Umschalten ändert nur die `config.toml` des Profils und dort nur Schlüssel
//!   aus [`preset_key_allowed`]. Ein erlaubter Schlüssel, den die
//!   Zusammenstellung nicht nennt, wird dort entfernt; danach gilt der
//!   Home-Wert, sonst die Vorgabe.
//! - Vorher wird alles geprüft. Fehlt ein Modell oder ist sein Anbieter
//!   ausgeschaltet oder nicht angemeldet, gibt es keinen Plan, auch keinen
//!   teilweisen. Ob ein Modell abgekündigt ist, weiß diese Crate nicht; das
//!   prüft der Aufrufer.
//! - Dieses Modul schreibt nichts. Der Aufrufer speichert
//!   [`PresetPlan::set`] und [`PresetPlan::remove`] in einem Schritt.
//!
//! Fehlertexte nennen Schlüssel, nie Werte.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use crate::discovery::ResolvedConfig;
use crate::error::{ConfigError, ConfigResult};
use crate::harness_config::HarnessConfig;
use crate::internal_models::{InternalModelChoice, InternalModelPoint};
use crate::model_prefs::{ModelPrefs, PresetValue, RolePreset, preset_key_allowed};
use crate::role_models::{
    ModelRole, RoleModelRow, RoleModelSource, resolve_role_model, resolve_uia_worker_row,
};
use crate::scope::FIELD_TABLE;
use crate::uia_worker_models::{
    FOLLOW_UIA_VALUE, UIA_WORKER_ROLES, UiaWorkerModelChoice, UiaWorkerModelsToml,
    catalog_providers_of, find_provider, legacy_pin_provider, models_at, provider_is_logged_in,
};

/// Einziger Schalter unter den erlaubten Schlüsseln.
const OPENROUTER_DEFAULTS_KEY: &str = "internal_models.use_openrouter_defaults";

/// Inhalte der `config.toml` je Ebene. Ein leerer Text heißt „keine Datei“.
#[derive(Debug, Clone, Copy, Default)]
pub struct RoleLayers<'a> {
    pub home: &'a str,
    /// Aktives Profil.
    pub profile: &'a str,
    /// Nur ein freigegebenes Projekt, dessen Rollenwerte wirklich gelten.
    pub project: Option<&'a str>,
}

/// Woher ein wirksamer Rollenwert nach dem Umschalten stammt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoleOrigin {
    Preset,
    Home,
    Project,
    /// Keine Ebene setzt ihn; es gilt die Vorgabe des Programms.
    Default,
}

/// Wirkung des Umschaltens auf eine Rolle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleEffect {
    /// Rolle aus [`UIA_WORKER_ROLES`]; sonst gilt `role` in den Zeilen.
    pub worker: Option<&'static str>,
    pub before: RoleModelRow,
    pub after: RoleModelRow,
    /// Ebene des Schlüssels, der `after` bestimmt.
    pub origin: RoleOrigin,
}

/// Was das Umschalten in der `config.toml` des Profils ändert.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetPlan {
    /// Zu setzende Schlüssel: immer alle der Zusammenstellung, auch
    /// unveränderte. So führt dasselbe Umschalten von jedem Ausgangsstand zum
    /// selben Ergebnis und lässt sich gefahrlos wiederholen.
    pub set: BTreeMap<String, PresetValue>,
    /// Zu entfernende Schlüssel in der Reihenfolge von [`FIELD_TABLE`].
    pub remove: Vec<String>,
    /// Je Rolle das wirksame Modell vorher und nachher.
    pub effects: Vec<RoleEffect>,
    /// Schlüssel, die das aktuelle Projekt überdeckt.
    pub overridden_by_project: Vec<String>,
}

/// Grund, aus dem ein Verweis nach dem Umschalten nicht nutzbar wäre.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresetProblemKind {
    ProviderMissing,
    ProviderDisabled,
    ProviderNotLoggedIn,
    ModelMissing,
    /// Mehrere Anbieter bieten das Modell an, und keiner ist genannt.
    ModelAmbiguous,
}

impl PresetProblemKind {
    fn text(self) -> &'static str {
        match self {
            Self::ProviderMissing => "provider is missing",
            Self::ProviderDisabled => "provider is disabled",
            Self::ProviderNotLoggedIn => "provider has no credentials configured",
            Self::ModelMissing => "model is missing",
            Self::ModelAmbiguous => "several providers offer this model",
        }
    }
}

/// Ein nicht nutzbarer Verweis im Stand nach dem Umschalten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetProblem {
    /// `config.toml`-Schlüssel.
    pub key: String,
    /// Ob der Wert aus der Zusammenstellung oder geerbt aus Home stammt.
    pub origin: RoleOrigin,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub kind: PresetProblemKind,
}

/// Fehler von [`plan_preset`].
#[derive(Debug)]
pub enum PresetError {
    /// Eine Ebene oder die Zusammenstellung ist ungültig.
    Config(ConfigError),
    /// Mindestens ein Verweis wäre nicht nutzbar; alle Funde.
    Refused(Vec<PresetProblem>),
}

impl fmt::Display for PresetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Config(error) => error.fmt(f),
            Self::Refused(problems) => {
                f.write_str("preset cannot be applied")?;
                for (index, problem) in problems.iter().enumerate() {
                    let separator = if index == 0 { ": " } else { "; " };
                    write!(f, "{separator}'{}' {}", problem.key, problem.kind.text())?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for PresetError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Config(error) => Some(error),
            Self::Refused(_) => None,
        }
    }
}

impl From<ConfigError> for PresetError {
    fn from(error: ConfigError) -> Self {
        Self::Config(error)
    }
}

/// Erfasst den wirksamen Stand aus Home und Profil als Zusammenstellung.
/// [`RoleLayers::project`] wird nicht gelesen.
///
/// Ein leerer Text zählt als nicht gesetzt und wird ausgelassen. Ausnahme: eine
/// leere Wahl unter `[uia_worker_models]` verdeckt `uia_worker_model`, die Rolle
/// folgt der UIA. Ist dieser Wert gesetzt, wird sie als „wie UIA“ erfasst.
///
/// # Errors
/// Ungültiges TOML, ein unpassender Wert oder ein Name, den
/// [`ModelPrefs::validate`] ablehnt. Auch ein leerer Profilwert über einem
/// Home-Wert: ausgelassen käme beim Umschalten der Home-Wert zurück.
pub fn capture_preset(
    layers: RoleLayers<'_>,
    name: &str,
    label: Option<&str>,
) -> ConfigResult<RolePreset> {
    let mut values = read_roles(&parse_layer(layers.home)?)?;
    let profile = read_roles(&parse_layer(layers.profile)?)?;
    let blank_workers: Vec<String> = values
        .iter()
        .chain(&profile)
        .filter(|(key, value)| key.starts_with("uia_worker_models.") && is_blank(value))
        .map(|(key, _)| key.clone())
        .collect();
    values.retain(|_, value| !is_blank(value));
    for (key, value) in profile {
        if !is_blank(&value) {
            values.insert(key, value);
        } else if values.contains_key(&key) {
            return Err(ConfigError::Invalid(format!(
                "'{key}' is empty in the profile but set in the home config; \
                 a preset cannot store this"
            )));
        }
    }
    if values.contains_key("uia_worker_model") {
        for key in blank_workers {
            values
                .entry(key)
                .or_insert_with(|| PresetValue::Text(FOLLOW_UIA_VALUE.to_owned()));
        }
    }
    let preset = RolePreset {
        name: name.to_owned(),
        label: label.map(str::to_owned),
        values,
    };
    validate_preset(&preset)?;
    Ok(preset)
}

/// Berechnet das Umschalten auf `preset`, ohne etwas zu schreiben.
///
/// # Arguments
/// - `config`: der aktuelle Stand; Grundlage für Anbieter, Modelle und die
///   Zeilen „vorher“.
/// - `layers`: die `config.toml`-Texte, auf die der Plan angewendet wird.
///
/// # Errors
/// [`PresetError::Config`] bei ungültigen Ebenen oder ungültiger
/// Zusammenstellung, [`PresetError::Refused`] mit allen nicht nutzbaren
/// Verweisen, auch geerbten aus Home.
pub fn plan_preset(
    config: &ResolvedConfig,
    layers: RoleLayers<'_>,
    preset: &RolePreset,
) -> Result<PresetPlan, PresetError> {
    validate_preset(preset)?;
    let home = parse_layer(layers.home)?;
    let profile = parse_layer(layers.profile)?;
    let project = parse_layer(layers.project.unwrap_or_default())?;

    let mut state = RoleState::default();
    state.overlay(read_roles(&home)?, RoleOrigin::Home);
    state.overlay(preset.values.clone(), RoleOrigin::Preset);
    let problems = check_state(&state.apply_to(config)?, &state);
    if !problems.is_empty() {
        return Err(PresetError::Refused(problems));
    }

    let mut remove = Vec::new();
    let mut overridden_by_project = Vec::new();
    for key in preset_keys() {
        if layer_value(&profile, key)?.is_some() && !preset.values.contains_key(key) {
            remove.push(key.to_owned());
        }
        if layer_value(&project, key)?.is_some() {
            overridden_by_project.push(key.to_owned());
        }
    }

    state.overlay(read_roles(&project)?, RoleOrigin::Project);
    Ok(PresetPlan {
        set: preset.values.clone(),
        remove,
        effects: effects(config, &state.apply_to(config)?, &state),
        overridden_by_project,
    })
}

/// Prüft eine einzelne Zusammenstellung wie beim Laden der Datei.
fn validate_preset(preset: &RolePreset) -> ConfigResult<()> {
    ModelPrefs {
        presets: vec![preset.clone()],
        ..ModelPrefs::default()
    }
    .validate()
}

/// Alle Schlüssel, die eine Zusammenstellung setzen darf.
fn preset_keys() -> impl Iterator<Item = &'static str> {
    FIELD_TABLE
        .iter()
        .map(|entry| entry.path)
        .filter(|path| preset_key_allowed(path))
}

/// Liest den Text einer Ebene. Nur als Tabelle: [`HarnessConfig`] kennt nicht
/// jeden Abschnitt einer `config.toml`.
pub(crate) fn parse_layer(text: &str) -> ConfigResult<toml::Table> {
    toml::from_str(text)
        .map_err(|e| ConfigError::TomlParse(ConfigError::toml_reason(text, e.span(), e.message())))
}

/// Wert des gepunkteten Schlüssels `key`, `None`, wenn die Ebene ihn nicht
/// setzt.
///
/// # Errors
/// [`ConfigError::Invalid`], wenn ein übergeordneter Teil keine Tabelle ist.
pub(crate) fn layer_value<'a>(
    table: &'a toml::Table,
    key: &str,
) -> ConfigResult<Option<&'a toml::Value>> {
    let mut table = table;
    let mut rest = key;
    while let Some((section, field)) = rest.split_once('.') {
        table = match table.get(section) {
            None => return Ok(None),
            Some(toml::Value::Table(inner)) => inner,
            Some(_) => {
                return Err(ConfigError::Invalid(format!("'{section}' must be a table")));
            }
        };
        rest = field;
    }
    Ok(table.get(rest))
}

/// Die Rollenwerte einer Ebene.
fn read_roles(table: &toml::Table) -> ConfigResult<BTreeMap<String, PresetValue>> {
    let mut roles = BTreeMap::new();
    for key in preset_keys() {
        let Some(value) = layer_value(table, key)? else {
            continue;
        };
        let fits = if key == OPENROUTER_DEFAULTS_KEY {
            value.is_bool()
        } else if key.starts_with("internal_models.") {
            value.is_table()
        } else {
            value.is_str()
        };
        let invalid = || ConfigError::Invalid(format!("'{key}' has an unsuitable value"));
        if !fits {
            return Err(invalid());
        }
        let value = value
            .clone()
            .try_into::<PresetValue>()
            .map_err(|_| invalid())?;
        roles.insert(key.to_owned(), value);
    }
    Ok(roles)
}

fn is_blank(value: &PresetValue) -> bool {
    matches!(value, PresetValue::Text(text) if text.trim().is_empty())
}

/// Rollenwerte mehrerer Ebenen, je Schlüssel mit seiner Herkunft. Eine
/// stärkere Ebene ersetzt den ganzen Schlüssel, wie beim Laden.
#[derive(Default)]
struct RoleState(BTreeMap<String, (PresetValue, RoleOrigin)>);

impl RoleState {
    fn overlay(&mut self, stronger: BTreeMap<String, PresetValue>, origin: RoleOrigin) {
        self.0.extend(
            stronger
                .into_iter()
                .map(|(key, value)| (key, (value, origin))),
        );
    }

    /// Nicht leerer Text unter `key`.
    fn text(&self, key: &str) -> Option<&str> {
        match self.0.get(key) {
            Some((PresetValue::Text(text), _)) => Some(text.trim()).filter(|text| !text.is_empty()),
            _ => None,
        }
    }

    fn choice(&self, key: &str) -> Option<&InternalModelChoice> {
        match self.0.get(key) {
            Some((PresetValue::Choice(choice), _)) => Some(choice),
            _ => None,
        }
    }

    fn origin(&self, key: &str) -> RoleOrigin {
        self.0
            .get(key)
            .map_or(RoleOrigin::Default, |(_, origin)| *origin)
    }

    /// `config` mit genau diesen Rollenwerten; alles andere bleibt.
    fn apply_to(&self, config: &ResolvedConfig) -> ConfigResult<ResolvedConfig> {
        let invalid =
            |key: &str| ConfigError::Invalid(format!("'{key}' cannot be used as a role value"));
        let mut table = toml::Table::new();
        for (key, (value, _)) in &self.0 {
            let value = toml::Value::try_from(value).map_err(|_| invalid(key))?;
            let Some((section, field)) = key.split_once('.') else {
                table.insert(key.clone(), value);
                continue;
            };
            let slot = table
                .entry(section)
                .or_insert_with(|| toml::Value::Table(toml::Table::new()));
            if let toml::Value::Table(fields) = slot {
                fields.insert(field.to_owned(), value);
            }
        }
        let roles: HarnessConfig = toml::Value::Table(table)
            .try_into()
            .map_err(|e| ConfigError::TomlParse(ConfigError::toml_reason("", None, e.message())))?;

        let mut applied = config.clone();
        let harness = &mut applied.harness;
        harness.default_provider = roles.default_provider;
        harness.default_model = roles.default_model;
        harness.uia_provider = roles.uia_provider;
        harness.uia_model = roles.uia_model;
        harness.uia_worker_model = roles.uia_worker_model;
        harness.uia_worker_models = roles.uia_worker_models;
        harness.internal_models = roles.internal_models;
        harness.session.title_model = roles.session.title_model;
        harness.reasoning = roles.reasoning;
        Ok(applied)
    }
}

fn internal_key(point: InternalModelPoint) -> String {
    format!("internal_models.{}", point.key())
}

/// Sammelt nicht nutzbare Verweise.
struct Check<'a> {
    config: &'a ResolvedConfig,
    state: &'a RoleState,
    problems: Vec<PresetProblem>,
}

/// Prüft jeden Verweis in `state`. `after` ist die Konfiguration mit diesem
/// Stand.
fn check_state(after: &ResolvedConfig, state: &RoleState) -> Vec<PresetProblem> {
    let mut check = Check {
        config: after,
        state,
        problems: Vec::new(),
    };
    let default_provider = state.text("default_provider");

    match (default_provider, state.text("default_model")) {
        (None, Some(model)) => check.report(
            "default_model",
            None,
            Some(model),
            PresetProblemKind::ProviderMissing,
        ),
        (provider, model) => check.role_pair("default_provider", "default_model", provider, model),
    }
    match (state.text("uia_provider"), state.text("uia_model")) {
        (None, Some(model)) => check.without_provider("uia_model", model),
        (provider, model) => check.role_pair("uia_provider", "uia_model", provider, model),
    }

    if let Some(model) = state.text("uia_worker_model") {
        match legacy_pin_provider(after, model) {
            Some(provider) => check.pair("uia_worker_model", &provider, Some(model)),
            None => {
                let kind = if catalog_providers_of(after, model).is_empty() {
                    PresetProblemKind::ModelMissing
                } else {
                    PresetProblemKind::ModelAmbiguous
                };
                check.report("uia_worker_model", None, Some(model), kind);
            }
        }
    }
    for field in UIA_WORKER_ROLES
        .into_iter()
        .filter_map(UiaWorkerModelsToml::toml_key)
    {
        let key = format!("uia_worker_models.{field}");
        let Some(raw) = state.text(&key) else {
            continue;
        };
        match UiaWorkerModelChoice::parse(raw) {
            Some(UiaWorkerModelChoice::FollowUia) => {}
            Some(UiaWorkerModelChoice::Fixed { provider, model }) => {
                check.pair(&key, &provider, Some(&model));
            }
            // Nur aus Home möglich; die Rolle folgte sonst still der UIA.
            None => check.report(&key, None, Some(raw), PresetProblemKind::ModelMissing),
        }
    }

    for point in InternalModelPoint::ALL {
        let key = internal_key(point);
        let Some(choice) = state.choice(&key) else {
            continue;
        };
        let Some(model) = choice
            .model
            .as_deref()
            .filter(|text| !text.trim().is_empty())
        else {
            continue;
        };
        match choice.provider.as_deref().or(default_provider) {
            Some(provider) => check.pair(&key, provider, Some(model)),
            None => check.without_provider(&key, model),
        }
    }

    if let Some(text) = state.text("session.title_model") {
        // Beschrieben ist `anbieter/modell`, gesucht wird der ganze Text bei
        // `default_provider`: eine nutzbare Lesart genügt.
        let as_pair = text.split_once('/').is_some_and(|(provider, model)| {
            pair_problem(after, provider.trim(), Some(model.trim())).is_none()
        });
        if !as_pair {
            match default_provider {
                Some(provider) => check.pair("session.title_model", provider, Some(text)),
                None => check.without_provider("session.title_model", text),
            }
        }
    }
    check.problems
}

impl Check<'_> {
    fn report(
        &mut self,
        key: &str,
        provider: Option<&str>,
        model: Option<&str>,
        kind: PresetProblemKind,
    ) {
        self.problems.push(PresetProblem {
            key: key.to_owned(),
            origin: self.state.origin(key),
            provider: provider.map(str::to_owned),
            model: model.map(str::to_owned),
            kind,
        });
    }

    fn pair(&mut self, key: &str, provider: &str, model: Option<&str>) {
        if let Some(kind) = pair_problem(self.config, provider, model) {
            self.report(key, Some(provider), model, kind);
        }
    }

    /// Paar aus zwei Schlüsseln: der Fund nennt den, an dem es liegt.
    fn role_pair(
        &mut self,
        provider_key: &str,
        model_key: &str,
        provider: Option<&str>,
        model: Option<&str>,
    ) {
        let Some(provider) = provider else { return };
        if let Some(kind) = pair_problem(self.config, provider, model) {
            let key = match kind {
                PresetProblemKind::ModelMissing | PresetProblemKind::ModelAmbiguous => model_key,
                PresetProblemKind::ProviderMissing
                | PresetProblemKind::ProviderDisabled
                | PresetProblemKind::ProviderNotLoggedIn => provider_key,
            };
            self.report(key, Some(provider), model, kind);
        }
    }

    /// Verweis ohne Anbieter: nutzbar nur, wenn genau einer das Modell
    /// anbietet.
    fn without_provider(&mut self, key: &str, model: &str) {
        let mut owners: BTreeSet<String> = catalog_providers_of(self.config, model);
        owners.extend(
            self.config
                .providers
                .values()
                .filter(|provider| provider.models.iter().any(|id| id == model))
                .map(|provider| provider.name.clone()),
        );
        let mut owners = owners.into_iter();
        match (owners.next(), owners.next()) {
            (None, _) => self.report(key, None, Some(model), PresetProblemKind::ModelMissing),
            (Some(provider), None) => self.pair(key, &provider, Some(model)),
            (Some(_), Some(_)) => {
                self.report(key, None, Some(model), PresetProblemKind::ModelAmbiguous);
            }
        }
    }
}

/// Prüft Anbieter und Modell. Ein Modell ist vorhanden, wenn der Anbieter es
/// im Katalog (ID oder Alias) oder in seiner Zulassungsliste führt; so weit
/// geht auch die Laufzeit.
fn pair_problem(
    config: &ResolvedConfig,
    provider: &str,
    model: Option<&str>,
) -> Option<PresetProblemKind> {
    let Some(entry) = find_provider(config, provider) else {
        return Some(PresetProblemKind::ProviderMissing);
    };
    if !entry.enabled {
        return Some(PresetProblemKind::ProviderDisabled);
    }
    if !provider_is_logged_in(config, provider) {
        return Some(PresetProblemKind::ProviderNotLoggedIn);
    }
    let model = model?;
    let offered = entry.models.iter().any(|id| id == model)
        || models_at(config, provider)
            .into_iter()
            .any(|known| known.id == model || known.aliases.iter().any(|alias| alias == model));
    (!offered).then_some(PresetProblemKind::ModelMissing)
}

fn effects(before: &ResolvedConfig, after: &ResolvedConfig, state: &RoleState) -> Vec<RoleEffect> {
    let roles = ModelRole::ALL
        .into_iter()
        // Die Familie steht unten je Rolle.
        .filter(|role| *role != ModelRole::UiaWorker)
        .map(|role| {
            (
                None,
                resolve_role_model(before, role),
                resolve_role_model(after, role),
            )
        });
    let workers = UIA_WORKER_ROLES.into_iter().map(|worker| {
        (
            Some(worker),
            resolve_uia_worker_row(before, worker),
            resolve_uia_worker_row(after, worker),
        )
    });
    roles
        .chain(workers)
        .map(|(worker, before, row)| RoleEffect {
            worker,
            before,
            origin: row_origin(after, state, &row, worker),
            after: row,
        })
        .collect()
}

/// Herkunft des Schlüssels, der `row` bestimmt.
fn row_origin(
    after: &ResolvedConfig,
    state: &RoleState,
    row: &RoleModelRow,
    worker: Option<&str>,
) -> RoleOrigin {
    match row.source {
        RoleModelSource::Explicit => row
            .role
            .internal_point()
            .map(internal_key)
            .filter(|key| state.choice(key).is_some())
            .map_or_else(
                || state.origin("session.title_model"),
                |key| state.origin(&key),
            ),
        RoleModelSource::UiaPin => state.origin("uia_model"),
        RoleModelSource::UiaWorkerPin => worker
            .and_then(UiaWorkerModelsToml::toml_key)
            .map(|field| format!("uia_worker_models.{field}"))
            .filter(|key| state.0.contains_key(key))
            .map_or_else(
                || state.origin("uia_worker_model"),
                |key| state.origin(&key),
            ),
        RoleModelSource::InheritsUia => {
            let uia = resolve_role_model(after, ModelRole::Uia);
            row_origin(after, state, &uia, None)
        }
        RoleModelSource::InheritsOrchestrator => {
            let orchestrator = resolve_role_model(after, ModelRole::Orchestrator);
            row_origin(after, state, &orchestrator, None)
        }
        // Das schnelle Modell folgt aus dem aktiven Anbieter.
        RoleModelSource::DefaultModel
            if matches!(
                row.role,
                ModelRole::AutoClassifier | ModelRole::WorkDriverJudge
            ) && state.text("default_provider").is_some() =>
        {
            state.origin("default_provider")
        }
        RoleModelSource::DefaultModel => state.origin("default_model"),
        RoleModelSource::OpenRouterDefault | RoleModelSource::Unset => RoleOrigin::Default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_toml::ModelToml;
    use crate::provider_toml::ProviderToml;
    use crate::test_support::{TestError, TestResult, ctx};

    fn add_provider(config: &mut ResolvedConfig, name: &str, extra: &str) -> TestResult {
        let provider: ProviderToml = toml::from_str(&format!(
            "name = {name:?}\napi = \"openai-chat\"\nbase_url = \"https://example.invalid/v1\"\n\
             {extra}\n"
        ))
        .map_err(ctx("Anbieter lesen"))?;
        config.providers.insert(name.to_owned(), provider);
        Ok(())
    }

    fn add_model(config: &mut ResolvedConfig, provider: &str, id: &str) -> TestResult {
        let model: ModelToml = toml::from_str(&format!("id = {id:?}\nprovider = {provider:?}\n"))
            .map_err(ctx("Modell lesen"))?;
        config.models.insert(id.to_owned(), model);
        Ok(())
    }

    /// Nutzbar sind `a` (Modelle `big`, `small`, erlaubt `listed`) und `b`
    /// (`other`); `off` ist ausgeschaltet, `anon` nicht angemeldet.
    fn config() -> TestResult<ResolvedConfig> {
        const AUTH: &str = "auth = \"env:TEST_API_KEY\"";
        let mut config = ResolvedConfig::default();
        add_provider(
            &mut config,
            "a",
            &format!("{AUTH}\nmodels = [\"big\", \"listed\"]"),
        )?;
        add_provider(&mut config, "b", AUTH)?;
        add_provider(&mut config, "off", &format!("{AUTH}\nenabled = false"))?;
        add_provider(&mut config, "anon", "")?;
        for (provider, id) in [
            ("a", "big"),
            ("a", "small"),
            ("b", "other"),
            ("off", "dark"),
            ("anon", "quiet"),
        ] {
            add_model(&mut config, provider, id)?;
        }
        Ok(config)
    }

    fn layers<'a>(home: &'a str, profile: &'a str) -> RoleLayers<'a> {
        RoleLayers {
            home,
            profile,
            project: None,
        }
    }

    /// Wendet einen Plan so an, wie es der Aufrufer in der Profildatei tut.
    fn apply(profile: &str, plan: &PresetPlan) -> TestResult<String> {
        let mut table = parse_layer(profile).map_err(ctx("Profil lesen"))?;
        for key in &plan.remove {
            match key.split_once('.') {
                None => {
                    table.remove(key.as_str());
                }
                Some((section, field)) => {
                    if let Some(toml::Value::Table(fields)) = table.get_mut(section) {
                        fields.remove(field);
                    }
                }
            }
        }
        for (key, value) in &plan.set {
            let value = toml::Value::try_from(value).map_err(ctx("Wert umwandeln"))?;
            match key.split_once('.') {
                None => {
                    table.insert(key.clone(), value);
                }
                Some((section, field)) => {
                    let slot = table
                        .entry(section)
                        .or_insert_with(|| toml::Value::Table(toml::Table::new()));
                    if let toml::Value::Table(fields) = slot {
                        fields.insert(field.to_owned(), value);
                    }
                }
            }
        }
        toml::to_string(&table).map_err(ctx("Profil schreiben"))
    }

    fn effect(plan: &PresetPlan, role: ModelRole) -> TestResult<&RoleEffect> {
        plan.effects
            .iter()
            .find(|effect| effect.worker.is_none() && effect.after.role == role)
            .ok_or(TestError::Missing("Wirkung der Rolle"))
    }

    fn problems(
        config: &ResolvedConfig,
        layers: RoleLayers<'_>,
        preset: &RolePreset,
    ) -> TestResult<Vec<PresetProblem>> {
        match plan_preset(config, layers, preset) {
            Err(PresetError::Refused(problems)) => Ok(problems),
            other => Err(TestError::Unexpected(format!(
                "Ablehnung erwartet, war {other:?}"
            ))),
        }
    }

    fn preset(values: &[(&str, &str)]) -> RolePreset {
        RolePreset {
            name: "p".to_owned(),
            label: None,
            values: values
                .iter()
                .map(|(key, text)| ((*key).to_owned(), PresetValue::Text((*text).to_owned())))
                .collect(),
        }
    }

    /// `test`, `alltag`, `test` ergibt wieder denselben Rollenstand, auch mit
    /// einer Rolle, die nur in Home steht.
    #[test]
    fn switching_back_restores_the_same_roles() -> TestResult {
        let config = config()?;
        let home = "[internal_models.research]\nprovider = \"b\"\nmodel = \"other\"\n\
                    [reasoning]\nuia = \"low\"\n";
        let test_profile = "default_provider = \"a\"\ndefault_model = \"small\"\n\
                            [permissions]\ndefault_mode = \"ask\"\n\
                            [internal_models]\nuse_openrouter_defaults = false\n\
                            [internal_models.explorer]\n";
        let alltag_profile = "default_provider = \"a\"\ndefault_model = \"big\"\n\
                              uia_worker_model = \"other\"\n\
                              [internal_models.research]\nprovider = \"a\"\nmodel = \"big\"\n";
        let capture = |profile: &str, name: &str| {
            capture_preset(layers(home, profile), name, None).map_err(ctx("Stand erfassen"))
        };
        let test = capture(test_profile, "test")?;
        // Der geerbte Home-Wert ist mitgespeichert, die leere Wahl auch.
        assert!(test.values.contains_key("internal_models.research"));
        assert_eq!(
            test.values.get("internal_models.explorer"),
            Some(&PresetValue::Choice(InternalModelChoice::default()))
        );
        assert_eq!(
            test.values.get(OPENROUTER_DEFAULTS_KEY),
            Some(&PresetValue::Flag(false))
        );
        let alltag = capture(alltag_profile, "alltag")?;

        let mut profile = test_profile.to_owned();
        for target in [&test, &alltag, &test] {
            let plan = plan_preset(&config, layers(home, &profile), target)
                .map_err(ctx("Umschalten planen"))?;
            profile = apply(&profile, &plan)?;
            assert_eq!(capture(&profile, &target.name)?, *target);
        }
        // Der Schlüssel, den nur `alltag` kennt, ist wieder weg.
        let table = parse_layer(&profile).map_err(ctx("Profil lesen"))?;
        assert!(!table.contains_key("uia_worker_model"));
        // Andere Schlüssel bleiben unberührt.
        assert!(
            layer_value(&table, "permissions.default_mode")
                .map_err(ctx("Freigabemodus lesen"))?
                .is_some()
        );
        Ok(())
    }

    #[test]
    fn every_allowed_key_can_be_captured_and_planned() -> TestResult {
        let config = config()?;
        let mut state = RoleState::default();
        for key in preset_keys() {
            let value = if key == OPENROUTER_DEFAULTS_KEY {
                PresetValue::Flag(true)
            } else if key.starts_with("internal_models.") {
                PresetValue::Choice(InternalModelChoice {
                    provider: Some("a".to_owned()),
                    model: Some("listed".to_owned()),
                })
            } else {
                let text = if key.starts_with("uia_worker_models.") {
                    "a/small"
                } else if key.starts_with("reasoning.") {
                    "high"
                } else if key.ends_with("_provider") {
                    "a"
                } else {
                    "big"
                };
                PresetValue::Text(text.to_owned())
            };
            state.0.insert(key.to_owned(), (value, RoleOrigin::Preset));
        }
        let all = RolePreset {
            name: "alle".to_owned(),
            label: Some("Alle".to_owned()),
            values: state
                .0
                .iter()
                .map(|(key, (value, _))| (key.clone(), value.clone()))
                .collect(),
        };
        assert_eq!(all.values.len(), preset_keys().count());

        let plan =
            plan_preset(&config, RoleLayers::default(), &all).map_err(ctx("Alles planen"))?;
        assert_eq!(plan.set, all.values);
        assert!(plan.remove.is_empty());
        assert_eq!(
            plan.effects.len(),
            ModelRole::ALL.len() - 1 + UIA_WORKER_ROLES.len()
        );
        assert!(
            plan.effects
                .iter()
                .all(|effect| effect.origin == RoleOrigin::Preset),
            "{:?}",
            plan.effects
        );

        let profile = apply("", &plan)?;
        let captured = capture_preset(layers("", &profile), "alle", Some("Alle"))
            .map_err(ctx("Alles erfassen"))?;
        assert_eq!(captured, all);

        // Eine leere Zusammenstellung entfernt genau diese Schlüssel.
        let plan = plan_preset(&config, layers("", &profile), &preset(&[]))
            .map_err(ctx("Alles entfernen"))?;
        let keys: Vec<&str> = preset_keys().collect();
        assert_eq!(plan.remove, keys);
        Ok(())
    }

    #[test]
    fn unusable_references_are_refused_as_a_whole() -> TestResult {
        use PresetProblemKind::*;

        let config = config()?;
        let profile = "default_provider = \"a\"\ndefault_model = \"big\"\n";
        for (values, key, kind) in [
            (
                vec![("default_provider", "a"), ("default_model", "gone")],
                "default_model",
                ModelMissing,
            ),
            (
                vec![("default_provider", "gone"), ("default_model", "big")],
                "default_provider",
                ProviderMissing,
            ),
            (
                vec![("default_model", "big")],
                "default_model",
                ProviderMissing,
            ),
            (
                vec![("uia_provider", "off"), ("uia_model", "dark")],
                "uia_provider",
                ProviderDisabled,
            ),
            (vec![("uia_model", "gone")], "uia_model", ModelMissing),
            (
                vec![("uia_worker_models.uia_writer", "anon/quiet")],
                "uia_worker_models.uia_writer",
                ProviderNotLoggedIn,
            ),
            (
                // Dem Anbieter `b` gehört dieses Modell nicht.
                vec![("uia_worker_models.uia_writer", "b/big")],
                "uia_worker_models.uia_writer",
                ModelMissing,
            ),
            (
                vec![("uia_worker_model", "gone")],
                "uia_worker_model",
                ModelMissing,
            ),
            (
                vec![("session.title_model", "a/gone")],
                "session.title_model",
                ModelMissing,
            ),
        ] {
            let found = problems(&config, layers("", profile), &preset(&values))?;
            assert_eq!(found.len(), 1, "{found:?}");
            assert_eq!(found[0].key, key);
            assert_eq!(found[0].kind, kind);
            assert_eq!(found[0].origin, RoleOrigin::Preset);
        }

        // Alle Funde auf einmal; der Text nennt Schlüssel, keine Werte.
        let mut several = preset(&[("default_provider", "off")]);
        several.values.insert(
            "internal_models.explorer".to_owned(),
            PresetValue::Choice(InternalModelChoice {
                provider: Some("a".to_owned()),
                model: Some("geheim".to_owned()),
            }),
        );
        let found = problems(&config, layers("", profile), &several)?;
        assert_eq!(found.len(), 2);
        let message = PresetError::Refused(found).to_string();
        assert!(message.contains("'internal_models.explorer'"), "{message}");
        assert!(!message.contains("geheim"), "{message}");
        Ok(())
    }

    #[test]
    fn inherited_and_ambiguous_references_are_refused_too() -> TestResult {
        let mut config = config()?;
        let home = "[internal_models.research]\nprovider = \"off\"\nmodel = \"dark\"\n";
        let found = problems(&config, layers(home, ""), &preset(&[]))?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].origin, RoleOrigin::Home);
        assert_eq!(found[0].kind, PresetProblemKind::ProviderDisabled);

        // `listed` steht jetzt bei zwei Anbietern.
        if let Some(provider) = config.providers.get_mut("b") {
            provider.models.push("listed".to_owned());
        }
        let found = problems(
            &config,
            RoleLayers::default(),
            &preset(&[("uia_model", "listed")]),
        )?;
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].kind, PresetProblemKind::ModelAmbiguous);
        Ok(())
    }

    #[test]
    fn title_model_is_accepted_in_both_readings() -> TestResult {
        let config = config()?;
        for text in ["big", "b/other"] {
            let preset = preset(&[
                ("default_provider", "a"),
                ("default_model", "big"),
                ("session.title_model", text),
            ]);
            plan_preset(&config, RoleLayers::default(), &preset).map_err(ctx("Titelmodell"))?;
        }
        Ok(())
    }

    #[test]
    fn capture_refuses_what_it_cannot_store() -> TestResult {
        let home = "uia_worker_model = \"other\"\n";
        let error = match capture_preset(layers(home, "uia_worker_model = \"\"\n"), "p", None) {
            Ok(_) => {
                return Err(TestError::Unexpected(
                    "leerer Profilwert über Home-Wert erfasst".to_owned(),
                ));
            }
            Err(error) => error.to_string(),
        };
        assert!(error.contains("'uia_worker_model'"), "{error}");

        let blank = capture_preset(layers("", "uia_worker_model = \"\"\n"), "p", None)
            .map_err(ctx("leeren Wert auslassen"))?;
        assert!(blank.values.is_empty());

        for profile in [
            "default_model = 5\n",
            "internal_models = \"geheim\"\n",
            "[reasoning]\nuia = \"geheim\"\n",
            "[internal_models]\nexplorer = \"geheim\"\n",
            "default_model = \"geheim\n",
        ] {
            match capture_preset(layers("", profile), "p", None) {
                Ok(_) => {
                    return Err(TestError::Unexpected(format!(
                        "ungültiges Profil erfasst: {profile}"
                    )));
                }
                Err(error) => assert!(!error.to_string().contains("geheim"), "{error}"),
            }
        }
        Ok(())
    }

    /// Eine leere Worker-Wahl verdeckt `uia_worker_model`. Nach dem Umschalten
    /// folgt die Rolle weiter der UIA, statt auf dieses Modell zu wechseln.
    #[test]
    fn blank_worker_choice_keeps_hiding_the_shared_worker_model() -> TestResult {
        const KEY: &str = "uia_worker_models.uia_writer";
        let config = config()?;
        let blank = "[uia_worker_models]\nuia_writer = \"\"\n";
        let pinned = format!("uia_worker_model = \"other\"\n{blank}");
        for (home, profile) in [
            ("", pinned.as_str()),
            (pinned.as_str(), ""),
            (blank, "uia_worker_model = \"other\"\n"),
        ] {
            let captured = capture_preset(layers(home, profile), "p", None)
                .map_err(ctx("leere Worker-Wahl erfassen"))?;
            assert_eq!(
                captured.values.get(KEY),
                Some(&PresetValue::Text(FOLLOW_UIA_VALUE.to_owned()))
            );
            let plan = plan_preset(&config, layers(home, ""), &captured)
                .map_err(ctx("Umschalten berechnen"))?;
            let writer = plan
                .effects
                .iter()
                .find(|effect| effect.worker == Some("uia-writer"))
                .ok_or(TestError::Missing("Wirkung des Writers"))?;
            assert_ne!(writer.after.source, RoleModelSource::UiaWorkerPin);
        }

        // Eine eigene Wahl im Profil geht einer leeren in Home vor.
        let chosen = "uia_worker_model = \"other\"\n\
                      [uia_worker_models]\nuia_writer = \"a/big\"\n";
        let captured = capture_preset(layers(blank, chosen), "p", None)
            .map_err(ctx("eigene Worker-Wahl erfassen"))?;
        assert_eq!(
            captured.values.get(KEY),
            Some(&PresetValue::Text("a/big".to_owned()))
        );

        // Ohne `uia_worker_model` ist die leere Wahl wie keine.
        let captured =
            capture_preset(layers("", blank), "p", None).map_err(ctx("leere Wahl auslassen"))?;
        assert!(captured.values.is_empty());
        Ok(())
    }

    /// Projektwerte werden nicht gespeichert, überdecken aber die Wirkung.
    #[test]
    fn effects_name_their_origin_and_project_overrides() -> TestResult {
        let config = config()?;
        let layers = RoleLayers {
            home: "uia_provider = \"b\"\nuia_model = \"other\"\n",
            profile: "",
            project: Some("default_model = \"small\"\n[network]\nunbekannt = true\n"),
        };
        let captured =
            capture_preset(layers, "p", None).map_err(ctx("ohne Projektwerte erfassen"))?;
        assert!(!captured.values.contains_key("default_model"));

        let mut target = preset(&[("default_provider", "a"), ("default_model", "big")]);
        target.values.insert(
            "internal_models.explorer".to_owned(),
            PresetValue::Choice(InternalModelChoice {
                provider: Some("b".to_owned()),
                model: Some("other".to_owned()),
            }),
        );
        let plan = plan_preset(&config, layers, &target).map_err(ctx("mit Projekt planen"))?;
        assert_eq!(plan.overridden_by_project, ["default_model"]);

        let orchestrator = effect(&plan, ModelRole::Orchestrator)?;
        assert_eq!(orchestrator.origin, RoleOrigin::Project);
        assert_eq!(orchestrator.after.model.as_deref(), Some("small"));
        assert_eq!(orchestrator.before.model, None);
        assert_eq!(
            effect(&plan, ModelRole::SubOrchestrator)?.origin,
            RoleOrigin::Project
        );
        assert_eq!(effect(&plan, ModelRole::Uia)?.origin, RoleOrigin::Home);
        assert_eq!(
            effect(&plan, ModelRole::Explorer)?.origin,
            RoleOrigin::Preset
        );
        assert_eq!(
            effect(&plan, ModelRole::AutoClassifier)?.origin,
            RoleOrigin::Preset
        );
        for worker in plan.effects.iter().filter(|effect| effect.worker.is_some()) {
            assert_eq!(worker.after.source, RoleModelSource::InheritsUia);
            assert_eq!(worker.origin, RoleOrigin::Home);
        }
        Ok(())
    }
}
