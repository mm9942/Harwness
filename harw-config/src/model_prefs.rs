//! Eigene Modell-Festlegungen: `model-prefs.toml`.
//!
//! # Hintergrund
//! Ein Scan schreibt `models/*.toml` neu. Was die Nutzerin selbst festlegt
//! (Name, Alias, Grenzen, Sichtbarkeit, Testmodell, Zusammenstellungen),
//! steht deshalb in einer eigenen Datei je Ebene. `ModelToml`, `ProviderToml`
//! und `config.toml` bekommen dafür keine Felder: sie lehnen Unbekanntes ab,
//! eine ältere Version könnte sonst nicht mehr starten.
//!
//! # Regel
//! - Gelesen wird die Datei nur aus der Home-Ebene und dem aktiven Profil,
//!   nie aus einem Repository (siehe [`crate::discovery`]).
//! - Fehlt sie, gilt genau das Verhalten ohne eigene Werte.
//! - Ist sie defekt, lädt die Konfiguration trotzdem. Die Datei steht dann in
//!   [`crate::ResolvedConfig::model_prefs_broken`]; wer schreibt, muss einen
//!   dort genannten Pfad ablehnen.
//! - Sichtbarkeit ([`is_visible`]) wirkt nur auf Listen, nie auf die
//!   Namensauflösung und nie auf die Zulassungsliste des Anbieters.
//!
//! Fehlertexte nennen Tabelle, Position und Feld, nie einen Wert aus der
//! Datei.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use harw_types::ReasoningEffort;
use serde::{Deserialize, Serialize};

use crate::error::{ConfigError, ConfigResult};
use crate::internal_models::InternalModelChoice;
use crate::model_toml::ModelToml;
use crate::scope::FIELD_TABLE;
use crate::uia_worker_models::UiaWorkerModelChoice;

/// Dateiname innerhalb einer Ebene.
pub const MODEL_PREFS_FILE: &str = "model-prefs.toml";

/// Einzige Formatversion, die diese Version liest und schreibt.
pub const MODEL_PREFS_VERSION: u32 = 1;

/// Obergrenze der Dateigröße.
const MAX_MODEL_PREFS_BYTES: u64 = 1024 * 1024;

/// Obergrenze je Name, ID, Alias und Listeneintrag.
const MAX_TEXT_BYTES: usize = 512;

/// Schalter unter `internal_models.`; alle anderen Schlüssel dort sind
/// Modellstellen.
const OPENROUTER_DEFAULTS_KEY: &str = "internal_models.use_openrouter_defaults";

/// Ein Modell, eindeutig bestimmt durch Anbieter und Modell-ID.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelRef {
    /// Name des Anbieters.
    pub provider: String,
    /// Modell-ID, wie der Anbieter sie nennt.
    pub id: String,
}

impl ModelRef {
    /// Baut einen Verweis aus Anbieter und Modell-ID.
    #[must_use]
    pub fn new(provider: impl Into<String>, id: impl Into<String>) -> Self {
        Self {
            provider: provider.into(),
            id: id.into(),
        }
    }
}

/// Sichtbarkeitsregel eines Anbieters.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelVisibility {
    /// Alle Modelle (Vorgabe).
    #[default]
    All,
    /// Nur die genannten Modelle.
    Only,
    /// Alle außer den genannten Modellen.
    Except,
}

/// Ein Feld, das die Nutzerin je Modell selbst setzen kann.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ModelField {
    Name,
    Aliases,
    ContextWindow,
    MaxTokens,
    ImageInput,
    ToolCalling,
    Reasoning,
    DefaultReasoningEffort,
}

/// Inhalt von `model-prefs.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrefs {
    /// Formatversion; in der Datei Pflicht.
    pub version: u32,
    /// `[[provider]]` — Listenregeln je Anbieter.
    #[serde(rename = "provider", default, skip_serializing_if = "Vec::is_empty")]
    pub providers: Vec<ProviderPrefs>,
    /// `[[model]]` — eigene Werte je Modell.
    #[serde(rename = "model", default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<OwnModelPrefs>,
    /// `[[preset]]` — Zusammenstellungen der Modellrollen.
    #[serde(rename = "preset", default, skip_serializing_if = "Vec::is_empty")]
    pub presets: Vec<RolePreset>,
}

impl Default for ModelPrefs {
    fn default() -> Self {
        Self {
            version: MODEL_PREFS_VERSION,
            providers: Vec::new(),
            models: Vec::new(),
            presets: Vec::new(),
        }
    }
}

/// `[[provider]]` — Sichtbarkeit, Reihenfolge und Testmodell eines Anbieters.
/// `None` heißt „hier nicht festgelegt“, eine leere Liste ist eine Festlegung.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProviderPrefs {
    /// Name des Anbieters.
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<ModelVisibility>,
    /// Liste zur Regel `only` oder `except`; nur zusammen mit `visibility`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub models: Option<Vec<String>>,
    /// Stehen in Listen zuerst, in dieser Reihenfolge.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub favorites: Option<Vec<String>>,
    /// Folgen auf die Favoriten; der Rest ist alphabetisch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<String>>,
    /// Vom Scan neu gefunden und noch nicht angesehen.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub new: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub test_model: Option<String>,
}

/// `[[model]]` — nur die selbst gesetzten Werte eines Modells. Was fehlt,
/// kommt aus der Modelldatei oder dem Katalog.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OwnModelPrefs {
    /// Name des Anbieters.
    pub provider: String,
    /// Modell-ID.
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Ersetzt die Aliase der Modelldatei.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aliases: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image_input: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_calling: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reasoning: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_reasoning_effort: Option<ReasoningEffort>,
}

/// `[[preset]]` — eine gespeicherte Zusammenstellung der Modellrollen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RolePreset {
    /// Eindeutiger Name.
    pub name: String,
    /// Anzeigename.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// `config.toml`-Schlüssel (siehe [`preset_key_allowed`]) und ihr Wert.
    #[serde(default)]
    pub values: BTreeMap<String, PresetValue>,
}

/// Wert eines Schlüssels in einer Zusammenstellung.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PresetValue {
    /// Schalter (`internal_models.use_openrouter_defaults`).
    Flag(bool),
    /// Name, Modell-ID, `anbieter/modell` oder Denkstufe.
    Text(String),
    /// Wahl einer internen Stelle; leer heißt „Hauptmodell“.
    Choice(InternalModelChoice),
}

impl ModelPrefs {
    /// Liest und prüft den Inhalt einer `model-prefs.toml`.
    ///
    /// # Errors
    /// [`ConfigError::TomlParse`] mit Zeile und Grund (ohne Dateiinhalt) oder
    /// die Fehler von [`Self::validate`].
    pub fn parse(document: &str) -> ConfigResult<Self> {
        let prefs: Self = toml::from_str(document).map_err(|e| {
            ConfigError::TomlParse(ConfigError::toml_reason(document, e.span(), e.message()))
        })?;
        prefs.validate()?;
        Ok(prefs)
    }

    /// Prüft, was die TOML-Deserialisierung nicht ausdrücken kann: Version,
    /// Textform, doppelte Einträge, Grenzen und die erlaubten Schlüssel einer
    /// Zusammenstellung.
    ///
    /// # Errors
    /// [`ConfigError::Invalid`] mit Tabelle, Position (ab 1) und Feld.
    pub fn validate(&self) -> ConfigResult<()> {
        if self.version != MODEL_PREFS_VERSION {
            return Err(ConfigError::Invalid(format!(
                "model-prefs: 'version' must be {MODEL_PREFS_VERSION}"
            )));
        }

        let mut names = BTreeSet::new();
        for (index, provider) in self.providers.iter().enumerate() {
            let at = Position::new("provider", index);
            provider.validate(at)?;
            if !names.insert(provider.name.as_str()) {
                return Err(at.invalid("name", "repeats an earlier entry"));
            }
        }

        let mut targets = BTreeSet::new();
        for (index, model) in self.models.iter().enumerate() {
            let at = Position::new("model", index);
            model.validate(at)?;
            if !targets.insert((model.provider.as_str(), model.id.as_str())) {
                return Err(at.invalid("id", "repeats an earlier entry of this provider"));
            }
        }

        let mut names = BTreeSet::new();
        for (index, preset) in self.presets.iter().enumerate() {
            let at = Position::new("preset", index);
            preset.validate(at)?;
            if !names.insert(preset.name.as_str()) {
                return Err(at.invalid("name", "repeats an earlier entry"));
            }
        }
        Ok(())
    }

    /// Listenregeln des Anbieters `name`.
    #[must_use]
    pub fn provider(&self, name: &str) -> Option<&ProviderPrefs> {
        self.providers.iter().find(|entry| entry.name == name)
    }

    /// Eigene Werte des Modells `target`.
    #[must_use]
    pub fn model(&self, target: &ModelRef) -> Option<&OwnModelPrefs> {
        self.models
            .iter()
            .find(|entry| entry.provider == target.provider && entry.id == target.id)
    }

    /// Zusammenstellung `name`.
    #[must_use]
    pub fn preset(&self, name: &str) -> Option<&RolePreset> {
        self.presets.iter().find(|entry| entry.name == name)
    }

    /// Legt die stärkere Ebene (Profil) über diese (Home). Nur gesetzte
    /// Felder wirken; `visibility` und `models` bilden dabei eine Einheit,
    /// eine Zusammenstellung wird als Ganzes ersetzt.
    pub(crate) fn overlay(&mut self, stronger: ModelPrefs) {
        for provider in stronger.providers {
            match self
                .providers
                .iter_mut()
                .find(|entry| entry.name == provider.name)
            {
                Some(entry) => entry.overlay(provider),
                None => self.providers.push(provider),
            }
        }
        for model in stronger.models {
            match self
                .models
                .iter_mut()
                .find(|entry| entry.provider == model.provider && entry.id == model.id)
            {
                Some(entry) => entry.overlay(model),
                None => self.models.push(model),
            }
        }
        for preset in stronger.presets {
            match self
                .presets
                .iter_mut()
                .find(|entry| entry.name == preset.name)
            {
                Some(entry) => *entry = preset,
                None => self.presets.push(preset),
            }
        }
    }
}

impl ProviderPrefs {
    fn validate(&self, at: Position) -> ConfigResult<()> {
        at.check_provider("name", &self.name)?;
        if self.models.is_some() && self.visibility.is_none() {
            return Err(at.invalid("models", "requires 'visibility'"));
        }
        for (field, list) in [
            ("models", &self.models),
            ("favorites", &self.favorites),
            ("order", &self.order),
            ("new", &self.new),
        ] {
            if let Some(items) = list {
                at.check_list(field, items)?;
            }
        }
        if let Some(test_model) = &self.test_model {
            at.check_text("test_model", test_model)?;
        }
        Ok(())
    }

    fn overlay(&mut self, stronger: ProviderPrefs) {
        // Regel und Liste gehören zusammen: die Liste der Home-Ebene darf
        // nicht unter einer anderen Regel des Profils weitergelten.
        if stronger.visibility.is_some() {
            self.visibility = stronger.visibility;
            self.models = stronger.models;
        }
        replace_if_set(&mut self.favorites, stronger.favorites);
        replace_if_set(&mut self.order, stronger.order);
        replace_if_set(&mut self.new, stronger.new);
        replace_if_set(&mut self.test_model, stronger.test_model);
    }
}

impl OwnModelPrefs {
    /// Das Modell, für das diese Werte gelten.
    #[must_use]
    pub fn target(&self) -> ModelRef {
        ModelRef::new(self.provider.as_str(), self.id.as_str())
    }

    /// Die selbst gesetzten Felder.
    #[must_use]
    pub fn own_fields(&self) -> BTreeSet<ModelField> {
        [
            (ModelField::Name, self.name.is_some()),
            (ModelField::Aliases, self.aliases.is_some()),
            (ModelField::ContextWindow, self.context_window.is_some()),
            (ModelField::MaxTokens, self.max_tokens.is_some()),
            (ModelField::ImageInput, self.image_input.is_some()),
            (ModelField::ToolCalling, self.tool_calling.is_some()),
            (ModelField::Reasoning, self.reasoning.is_some()),
            (
                ModelField::DefaultReasoningEffort,
                self.default_reasoning_effort.is_some(),
            ),
        ]
        .into_iter()
        .filter_map(|(field, set)| set.then_some(field))
        .collect()
    }

    /// Schreibt die gesetzten Werte in `model`; alles andere bleibt.
    ///
    /// Bild- und Werkzeug-Angabe wirken nur über `image_input` und
    /// `tool_calling`. `vision`, `tool_use` und `input_types` bleiben, was der
    /// Anbieter gemeldet hat.
    pub fn apply_to(&self, model: &mut ModelToml) {
        if let Some(name) = &self.name {
            model.name = Some(name.clone());
        }
        if let Some(aliases) = &self.aliases {
            model.aliases = aliases.clone();
        }
        if let Some(context_window) = self.context_window {
            model.context_window = Some(context_window);
        }
        if let Some(max_tokens) = self.max_tokens {
            model.max_tokens = Some(max_tokens);
        }
        if let Some(image_input) = self.image_input {
            model.capabilities.image_input = Some(image_input);
        }
        if let Some(tool_calling) = self.tool_calling {
            model.capabilities.tool_calling = Some(tool_calling);
        }
        if let Some(reasoning) = self.reasoning {
            model.reasoning = reasoning;
        }
        if let Some(effort) = self.default_reasoning_effort {
            model.default_reasoning_effort = Some(effort);
        }
    }

    fn validate(&self, at: Position) -> ConfigResult<()> {
        at.check_provider("provider", &self.provider)?;
        at.check_text("id", &self.id)?;
        if let Some(name) = &self.name {
            at.check_text("name", name)?;
        }
        if let Some(aliases) = &self.aliases {
            at.check_list("aliases", aliases)?;
        }
        for (field, value) in [
            ("context_window", self.context_window),
            ("max_tokens", self.max_tokens),
        ] {
            // Null ist nicht „unbekannt“: dafür fehlt das Feld.
            if value == Some(0) {
                return Err(at.invalid(field, "must be greater than zero"));
            }
        }
        Ok(())
    }

    fn overlay(&mut self, stronger: OwnModelPrefs) {
        replace_if_set(&mut self.name, stronger.name);
        replace_if_set(&mut self.aliases, stronger.aliases);
        replace_if_set(&mut self.context_window, stronger.context_window);
        replace_if_set(&mut self.max_tokens, stronger.max_tokens);
        replace_if_set(&mut self.image_input, stronger.image_input);
        replace_if_set(&mut self.tool_calling, stronger.tool_calling);
        replace_if_set(&mut self.reasoning, stronger.reasoning);
        replace_if_set(
            &mut self.default_reasoning_effort,
            stronger.default_reasoning_effort,
        );
    }
}

impl RolePreset {
    fn validate(&self, at: Position) -> ConfigResult<()> {
        at.check_text("name", &self.name)?;
        if let Some(label) = &self.label {
            at.check_text("label", label)?;
        }
        for (key, value) in &self.values {
            // Der fremde Schlüssel wird nicht genannt, er stammt aus der Datei.
            if !preset_key_allowed(key) {
                return Err(at.invalid("values", "contains a key that presets must not set"));
            }
            if !preset_value_fits(key, value) {
                return Err(at.invalid(key, "has an unsuitable value"));
            }
        }
        Ok(())
    }
}

/// `true`, wenn eine Zusammenstellung den `config.toml`-Schlüssel `key`
/// setzen darf: nur Modellrollen und Denkstufen, die es in [`FIELD_TABLE`]
/// wirklich gibt.
#[must_use]
pub fn preset_key_allowed(key: &str) -> bool {
    let role_key = matches!(
        key,
        "default_provider"
            | "default_model"
            | "uia_provider"
            | "uia_model"
            | "uia_worker_model"
            | "session.title_model"
    ) || ["uia_worker_models.", "internal_models.", "reasoning."]
        .iter()
        .any(|prefix| key.starts_with(prefix));
    role_key && FIELD_TABLE.iter().any(|entry| entry.path == key)
}

/// `true`, wenn `value` die Form hat, die der erlaubte Schlüssel `key`
/// verlangt.
fn preset_value_fits(key: &str, value: &PresetValue) -> bool {
    if key == OPENROUTER_DEFAULTS_KEY {
        return matches!(value, PresetValue::Flag(_));
    }
    if key.starts_with("internal_models.") {
        // Eine leere Wahl ist gültig und heißt „Hauptmodell“.
        return match value {
            PresetValue::Choice(choice) => [&choice.provider, &choice.model]
                .into_iter()
                .flatten()
                .all(|text| !text.trim().is_empty()),
            PresetValue::Flag(_) | PresetValue::Text(_) => false,
        };
    }
    let PresetValue::Text(text) = value else {
        return false;
    };
    if key.starts_with("uia_worker_models.") {
        UiaWorkerModelChoice::parse(text).is_some()
    } else if key.starts_with("reasoning.") {
        text.parse::<ReasoningEffort>().is_ok()
    } else {
        !text.trim().is_empty()
    }
}

/// Ob das Modell `id` in Listen erscheint: die Regel erlaubt es, es wird
/// benutzt oder es ist gerade aktiv. Verglichen wird die genaue ID; ob das
/// Modell „neu“ ist, ändert nichts.
#[must_use]
pub fn is_visible(rule: &ProviderPrefs, id: &str, used: bool, active: bool) -> bool {
    let listed = || {
        rule.models
            .as_ref()
            .is_some_and(|models| models.iter().any(|model| model == id))
    };
    used || active
        || match rule.visibility.unwrap_or_default() {
            ModelVisibility::All => true,
            ModelVisibility::Only => listed(),
            ModelVisibility::Except => !listed(),
        }
}

fn replace_if_set<T>(slot: &mut Option<T>, stronger: Option<T>) {
    if stronger.is_some() {
        *slot = stronger;
    }
}

/// Ort eines Eintrags für Fehlertexte: Tabellenart und Position ab 1.
#[derive(Clone, Copy)]
struct Position {
    table: &'static str,
    number: usize,
}

impl Position {
    fn new(table: &'static str, index: usize) -> Self {
        Self {
            table,
            number: index + 1,
        }
    }

    fn invalid(self, field: &str, problem: &str) -> ConfigError {
        ConfigError::Invalid(format!(
            "model-prefs [[{}]] #{}: '{field}' {problem}",
            self.table, self.number
        ))
    }

    fn check_text(self, field: &str, value: &str) -> ConfigResult<()> {
        if value.trim().is_empty() {
            return Err(self.invalid(field, "must not be empty"));
        }
        if value.trim() != value {
            return Err(self.invalid(field, "must not have surrounding whitespace"));
        }
        if value.chars().any(char::is_control) {
            return Err(self.invalid(field, "must not contain control characters"));
        }
        if value.len() > MAX_TEXT_BYTES {
            return Err(self.invalid(field, "is too long"));
        }
        Ok(())
    }

    /// Wie [`Self::check_text`]; ohne `/`, weil die Adresse
    /// `<anbieter>/<modell>` am ersten `/` getrennt wird.
    fn check_provider(self, field: &str, value: &str) -> ConfigResult<()> {
        self.check_text(field, value)?;
        if value.contains('/') {
            return Err(self.invalid(field, "must not contain '/'"));
        }
        Ok(())
    }

    fn check_list(self, field: &str, items: &[String]) -> ConfigResult<()> {
        let mut seen = BTreeSet::new();
        for item in items {
            self.check_text(field, item)?;
            if !seen.insert(item.as_str()) {
                return Err(self.invalid(field, "contains an entry twice"));
            }
        }
        Ok(())
    }
}

/// Eine vorhandene, aber nicht lesbare `model-prefs.toml`. Sie gilt nicht und
/// darf nicht überschrieben werden, sonst gingen die Werte darin verloren.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BrokenModelPrefs {
    /// Pfad der Datei.
    pub path: PathBuf,
    /// Grund ohne Dateiinhalt.
    pub reason: String,
}

/// Liest `model-prefs.toml` der Ebene `base`.
///
/// `Ok(None)` heißt nur „nicht vorhanden“. Symlinks werden wie bei
/// `config.toml` verfolgt; ein Link ins Leere ist defekt, nicht fehlend.
///
/// # Errors
/// [`BrokenModelPrefs`], wenn die Datei da ist, aber nicht gelesen werden kann
/// oder ungültig ist. Der Aufrufer lädt die übrige Konfiguration weiter.
pub(crate) fn load_model_prefs(base: &Path) -> Result<Option<ModelPrefs>, BrokenModelPrefs> {
    use std::io::Read;

    let path = base.join(MODEL_PREFS_FILE);
    let broken = |reason: String| BrokenModelPrefs {
        path: path.clone(),
        reason,
    };
    match std::fs::symlink_metadata(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(broken(error.to_string())),
    }
    // Vor dem Öffnen prüfen: ein FIFO würde das Laden sonst anhalten.
    let metadata = std::fs::metadata(&path).map_err(|error| broken(error.to_string()))?;
    if !metadata.is_file() {
        return Err(broken("not a regular file".to_owned()));
    }
    let file = std::fs::File::open(&path).map_err(|error| broken(error.to_string()))?;
    let mut bytes = Vec::new();
    file.take(MAX_MODEL_PREFS_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| broken(error.to_string()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > MAX_MODEL_PREFS_BYTES {
        return Err(broken(format!("exceeds {MAX_MODEL_PREFS_BYTES} bytes")));
    }
    let document = String::from_utf8(bytes).map_err(|_| broken("not valid UTF-8".to_owned()))?;
    ModelPrefs::parse(&document)
        .map(Some)
        .map_err(|error| broken(error.to_string()))
}

/// Bereits per `warn!` gemeldete defekte Dateien dieses Prozesses. Die
/// Discovery läuft je Prozess oft mehrfach; die Menge bleibt klein (höchstens
/// Home und Profil).
static REPORTED_BROKEN_PREFS: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());

/// Meldet eine defekte Datei: je Prozess und Pfad genau ein `warn!` ohne Pfad
/// und Grund, beides nur auf `debug`. `layer` ist `"home"` oder `"profile"`.
pub(crate) fn report_broken_model_prefs(broken: &BrokenModelPrefs, layer: &'static str) {
    // Eine vergiftete Sperre wird übernommen: es geht nur um doppelte
    // Logzeilen.
    let first = REPORTED_BROKEN_PREFS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(broken.path.clone());
    if first {
        tracing::warn!(
            layer,
            "config: model-prefs.toml is unreadable; it is ignored and will not be overwritten"
        );
    }
    tracing::debug!(
        layer,
        path = %broken.path.display(),
        reason = %broken.reason,
        "config: ignored model-prefs.toml"
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    /// Beispiel aus dem Plan, Abschnitt 2.2.
    const EXAMPLE: &str = r#"
version = 1

[[provider]]
name = "claude-api"
visibility = "except"
models = ["claude-opus-4-6"]
favorites = ["claude-opus-5-5"]
order = ["claude-sonnet-5"]
new = ["claude-haiku-5-5"]
test_model = "claude-haiku-4-5"

[[model]]
provider = "claude-api"
id = "claude-opus-5-5"
name = "Opus für den Alltag"
aliases = ["opus"]
context_window = 400000
max_tokens = 32000
image_input = true
tool_calling = true
reasoning = true
default_reasoning_effort = "high"

[[preset]]
name = "test"
label = "Test"

[preset.values]
default_provider = "claude-api"
default_model = "claude-haiku-4-5"
"internal_models.explorer" = { provider = "claude-api", model = "claude-haiku-4-5" }
"uia_worker_models.uia_writer" = "claude-api/claude-haiku-4-5"
"#;

    fn rejection(document: &str) -> TestResult<String> {
        match ModelPrefs::parse(document) {
            Ok(_) => Err(TestError::Unexpected(format!(
                "Dokument hätte abgelehnt werden müssen: {document}"
            ))),
            Err(error) => Ok(error.to_string()),
        }
    }

    fn preset_document(entry: &str) -> String {
        format!("version = 1\n[[preset]]\nname = \"p\"\n[preset.values]\n{entry}\n")
    }

    #[test]
    fn plan_example_parses_and_round_trips() -> TestResult {
        let prefs = ModelPrefs::parse(EXAMPLE).map_err(ctx("Beispiel lesen"))?;
        let target = ModelRef::new("claude-api", "claude-opus-5-5");
        let own = prefs
            .model(&target)
            .ok_or(TestError::Missing("eigene Werte des Beispiels"))?;
        assert_eq!(own.target(), target);
        assert_eq!(own.own_fields().len(), 8);
        assert_eq!(own.default_reasoning_effort, Some(ReasoningEffort::High));
        let provider = prefs
            .provider("claude-api")
            .ok_or(TestError::Missing("Anbieter des Beispiels"))?;
        assert_eq!(provider.visibility, Some(ModelVisibility::Except));
        let preset = prefs
            .preset("test")
            .ok_or(TestError::Missing("Zusammenstellung des Beispiels"))?;
        assert_eq!(preset.values.len(), 4);
        assert!(matches!(
            preset.values.get("internal_models.explorer"),
            Some(PresetValue::Choice(_))
        ));

        let encoded = toml::to_string(&prefs).map_err(ctx("Beispiel schreiben"))?;
        let restored = ModelPrefs::parse(&encoded).map_err(ctx("Beispiel erneut lesen"))?;
        assert_eq!(restored, prefs);
        Ok(())
    }

    #[test]
    fn default_prefs_carry_the_current_version() -> TestResult {
        let prefs = ModelPrefs::default();
        assert_eq!(prefs.version, MODEL_PREFS_VERSION);
        prefs.validate().map_err(ctx("Vorgabe prüfen"))?;
        let encoded = toml::to_string(&prefs).map_err(ctx("Vorgabe schreiben"))?;
        assert_eq!(
            ModelPrefs::parse(&encoded).map_err(ctx("Vorgabe lesen"))?,
            prefs
        );
        Ok(())
    }

    #[test]
    fn visibility_follows_the_rule_unless_used_or_active() {
        let rule = |visibility| ProviderPrefs {
            name: "a".to_owned(),
            visibility,
            models: Some(vec!["listed".to_owned()]),
            new: Some(vec!["other".to_owned()]),
            ..ProviderPrefs::default()
        };
        for (visibility, listed, other) in [
            (None, true, true),
            (Some(ModelVisibility::All), true, true),
            (Some(ModelVisibility::Only), true, false),
            (Some(ModelVisibility::Except), false, true),
        ] {
            let rule = rule(visibility);
            assert_eq!(is_visible(&rule, "listed", false, false), listed);
            assert_eq!(is_visible(&rule, "other", false, false), other);
            for id in ["listed", "other"] {
                assert!(is_visible(&rule, id, true, false));
                assert!(is_visible(&rule, id, false, true));
            }
        }
        // Ohne Liste blendet `only` alles aus und `except` nichts.
        let mut rule = rule(Some(ModelVisibility::Only));
        rule.models = None;
        assert!(!is_visible(&rule, "listed", false, false));
        rule.visibility = Some(ModelVisibility::Except);
        assert!(is_visible(&rule, "listed", false, false));
    }

    #[test]
    fn validation_rejects_each_broken_rule() -> TestResult {
        let long = "x".repeat(MAX_TEXT_BYTES + 1);
        let provider = |body: &str| format!("version = 1\n[[provider]]\n{body}\n");
        let model =
            |body: &str| format!("version = 1\n[[model]]\nprovider = \"a\"\nid = \"m\"\n{body}\n");
        for document in [
            "[[provider]]\nname = \"a\"\n".to_owned(),
            "version = 2\n".to_owned(),
            "version = 1\nunknown = true\n".to_owned(),
            provider("name = \"\""),
            provider("name = \" a\""),
            provider("name = \"a\\u0007b\""),
            provider("name = \"a/b\""),
            provider(&format!("name = \"{long}\"")),
            provider("name = \"a\"\nmodels = [\"m\"]"),
            provider("name = \"a\"\nvisibility = \"some\""),
            provider("name = \"a\"\nfavorites = [\"m\", \"m\"]"),
            provider("name = \"a\"\norder = [\" \"]"),
            provider("name = \"a\"\nnew = [\"m \"]"),
            provider("name = \"a\"\ntest_model = \"\""),
            provider("name = \"a\"\n[[provider]]\nname = \"a\""),
            model("context_window = 0"),
            model("max_tokens = 0"),
            model("aliases = [\"x\", \"x\"]"),
            model("name = \"\""),
            model("vision = true"),
            model("[[model]]\nprovider = \"a\"\nid = \"m\""),
            "version = 1\n[[model]]\nprovider = \"a/b\"\nid = \"m\"\n".to_owned(),
            "version = 1\n[[model]]\nprovider = \"a\"\nid = \"\"\n".to_owned(),
            "version = 1\n[[preset]]\nname = \"p\"\n[[preset]]\nname = \"p\"\n".to_owned(),
            "version = 1\n[[preset]]\nname = \"p\"\nlabel = \"\"\n".to_owned(),
        ] {
            rejection(&document)?;
        }

        // Ein Modell ohne eigene Felder und eine ID mit `/` sind gültig.
        ModelPrefs::parse("version = 1\n[[model]]\nprovider = \"a\"\nid = \"v/m\"\n")
            .map_err(ctx("Modell ohne eigene Felder"))?;
        Ok(())
    }

    #[test]
    fn errors_name_position_and_field_but_never_the_value() -> TestResult {
        let message = rejection(
            "version = 1\n[[provider]]\nname = \"a\"\n[[provider]]\nname = \"geheim/wert\"\n",
        )?;
        assert!(message.contains("[[provider]] #2"), "{message}");
        assert!(message.contains("'name'"), "{message}");
        assert!(!message.contains("geheim"), "{message}");

        for document in [
            "version = \"geheim\"\n".to_owned(),
            "version = 1\n[[provider]]\nname = \"a\"\nvisibility = \"geheim\"\n".to_owned(),
            preset_document("geheim = \"x\""),
            preset_document("\"reasoning.uia\" = \"geheim\""),
        ] {
            let message = rejection(&document)?;
            assert!(!message.contains("geheim"), "{message}");
        }
        Ok(())
    }

    #[test]
    fn preset_keys_are_limited_to_model_roles() -> TestResult {
        for key in [
            "default_provider",
            "default_model",
            "uia_provider",
            "uia_model",
            "uia_worker_model",
            "session.title_model",
            "uia_worker_models.uia_writer",
            "internal_models.explorer",
            "internal_models.use_openrouter_defaults",
            "reasoning.uia",
        ] {
            assert!(preset_key_allowed(key), "{key}");
        }
        for key in [
            "permissions.default_mode",
            "dod.triage",
            "internal_models.nope",
            "internal_models.",
            "reasoning.nope",
            "tui.reasoning",
            "active_uia_definition",
        ] {
            assert!(!preset_key_allowed(key), "{key}");
            rejection(&preset_document(&format!("\"{key}\" = \"x\"")))?;
        }
        Ok(())
    }

    #[test]
    fn preset_values_must_fit_their_key() -> TestResult {
        for entry in [
            "default_model = \"m\"",
            "\"internal_models.explorer\" = {}",
            "\"internal_models.use_openrouter_defaults\" = false",
            "\"uia_worker_models.uia_writer\" = \"uia\"",
            "\"reasoning.uia\" = \"high\"",
        ] {
            ModelPrefs::parse(&preset_document(entry)).map_err(ctx("gültiger Rollenwert"))?;
        }
        for entry in [
            "default_model = \"\"",
            "default_model = true",
            "default_model = 5",
            "default_model = { model = \"m\" }",
            "\"internal_models.explorer\" = \"a/m\"",
            "\"internal_models.explorer\" = { model = \" \" }",
            "\"internal_models.explorer\" = { modell = \"m\" }",
            "\"internal_models.use_openrouter_defaults\" = \"false\"",
            "\"uia_worker_models.uia_writer\" = \"ohne-anbieter\"",
            "\"reasoning.uia\" = \"ultra\"",
            "\"reasoning.uia\" = true",
        ] {
            rejection(&preset_document(entry))?;
        }
        Ok(())
    }

    #[test]
    fn overlay_replaces_presets_whole_and_keeps_unset_lists() -> TestResult {
        let mut prefs = ModelPrefs::parse(EXAMPLE).map_err(ctx("Home-Werte lesen"))?;
        let stronger = ModelPrefs::parse(
            "version = 1\n[[provider]]\nname = \"claude-api\"\norder = []\n\
             [[provider]]\nname = \"b\"\n[[preset]]\nname = \"test\"\n",
        )
        .map_err(ctx("Profil-Werte lesen"))?;
        prefs.overlay(stronger);

        let provider = prefs
            .provider("claude-api")
            .ok_or(TestError::Missing("Anbieter nach dem Überlagern"))?;
        assert_eq!(provider.visibility, Some(ModelVisibility::Except));
        assert_eq!(provider.models, Some(vec!["claude-opus-4-6".to_owned()]));
        assert_eq!(provider.order, Some(Vec::new()));
        assert_eq!(provider.test_model.as_deref(), Some("claude-haiku-4-5"));
        assert!(prefs.provider("b").is_some());
        let preset = prefs
            .preset("test")
            .ok_or(TestError::Missing("Zusammenstellung nach dem Überlagern"))?;
        assert!(preset.values.is_empty());
        assert_eq!(preset.label, None);
        Ok(())
    }
}
