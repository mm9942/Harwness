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
//! - Nennt eine Zusammenstellung einen Schlüssel, den diese Version nicht
//!   kennt, gilt nur sie nicht. Sie steht dann in
//!   [`ModelPrefs::refused_presets`] und weiter in der Datei. Wer schreibt,
//!   ändert das Dokument an Ort und Stelle (`toml_edit`) und lässt sie stehen;
//!   [`ModelPrefs`] als Ganzes lässt sich dann nicht serialisieren.
//! - Sichtbarkeit ([`is_visible`]) wirkt nur auf Listen, nie auf die
//!   Namensauflösung und nie auf die Zulassungsliste des Anbieters.
//!
//! Fehlertexte nennen Tabelle, Position und Feld, nie einen Wert aus der
//! Datei.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use harw_types::ReasoningEffort;
use serde::de::IgnoredAny;
use serde::{Deserialize, Serialize, Serializer};
use toml::Spanned;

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

/// Obergrenze eines fremden Schlüssels in Meldungen, in Zeichen.
const MAX_REPORTED_KEY_CHARS: usize = 80;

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
    /// Zusammenstellungen der Datei, die nicht gelten (siehe
    /// [`RefusedPreset`]). Kein Feld der Datei; [`Self::parse`] füllt es.
    ///
    /// Solange hier etwas steht, schlägt das Serialisieren absichtlich fehl:
    /// die Datei verlöre diese Einträge sonst still. Wer schreibt, ändert das
    /// Dokument an Ort und Stelle und lässt sie stehen. Eine neue
    /// Zusammenstellung mit demselben Namen lehnt [`Self::validate`] als
    /// doppelt ab.
    #[serde(
        skip_deserializing,
        skip_serializing_if = "Vec::is_empty",
        serialize_with = "refuse_incomplete_write"
    )]
    pub refused_presets: Vec<RefusedPreset>,
}

/// Eine Zusammenstellung der Datei, die diese Version nicht versteht: sie
/// setzt mindestens einen Schlüssel, den [`preset_key_allowed`] ablehnt. Ihre
/// Werte werden weder geprüft noch behalten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedPreset {
    /// Name der Zusammenstellung.
    pub name: String,
    /// Die abgelehnten Schlüssel, für Meldungen maskiert und gekürzt.
    pub keys: Vec<String>,
}

/// Verhindert, dass ein Schreiber abgelehnte Zusammenstellungen verliert.
fn refuse_incomplete_write<S: Serializer>(
    _refused: &[RefusedPreset],
    _serializer: S,
) -> Result<S::Ok, S::Error> {
    Err(serde::ser::Error::custom(
        "model-prefs: a refused preset would be lost",
    ))
}

impl Default for ModelPrefs {
    fn default() -> Self {
        Self {
            version: MODEL_PREFS_VERSION,
            providers: Vec::new(),
            models: Vec::new(),
            presets: Vec::new(),
            refused_presets: Vec::new(),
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

/// Nur die Version der Datei; alles andere bleibt hier ungeprüft.
#[derive(Deserialize)]
struct VersionHeader {
    version: Spanned<u32>,
}

/// Lesefassung von [`ModelPrefs`] mit den Stellen der Einträge.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ModelPrefsFile {
    version: u32,
    #[serde(rename = "provider", default)]
    providers: Vec<Spanned<ProviderPrefs>>,
    #[serde(rename = "model", default)]
    models: Vec<Spanned<OwnModelPrefs>>,
    #[serde(rename = "preset", default)]
    presets: Vec<Spanned<PresetForm>>,
}

/// Lesefassung von [`RolePreset`]: erst die Schlüssel entscheiden, ob die
/// Werte zählen.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PresetForm {
    name: String,
    #[serde(default)]
    label: Option<String>,
    #[serde(default)]
    values: BTreeMap<String, Spanned<PresetValueForm>>,
}

/// Ein Wert, dessen Form unter einem fremden Schlüssel beliebig sein darf.
#[derive(Deserialize)]
#[serde(untagged)]
enum PresetValueForm {
    Known(PresetValue),
    Other(IgnoredAny),
}

/// Warum [`read_prefs`] ein Dokument ablehnt.
struct ReadFailure {
    /// Zeile ab 1, wenn bekannt.
    line: Option<usize>,
    error: ConfigError,
}

impl ReadFailure {
    /// Fehler an der Byte-Stelle `offset` von `document`.
    fn at(document: &str, offset: usize, error: ConfigError) -> Self {
        Self {
            line: line_at(document, offset),
            error,
        }
    }

    fn toml(document: &str, error: &toml::de::Error) -> Self {
        let span = error.span();
        Self {
            line: span.as_ref().and_then(|span| line_at(document, span.start)),
            error: ConfigError::TomlParse(ConfigError::toml_reason(
                document,
                span,
                error.message(),
            )),
        }
    }
}

/// Zeile ab 1 der Byte-Stelle `offset`; `None` außerhalb des Dokuments.
fn line_at(document: &str, offset: usize) -> Option<usize> {
    let before = document.as_bytes().get(..offset)?;
    Some(1 + before.iter().filter(|byte| **byte == b'\n').count())
}

/// Bereitet einen fremden Schlüssel für Meldungen auf: ohne Steuerzeichen und
/// höchstens [`MAX_REPORTED_KEY_CHARS`] Zeichen lang.
fn reported_key(key: &str) -> String {
    key.escape_debug().take(MAX_REPORTED_KEY_CHARS).collect()
}

fn check_version(version: u32) -> ConfigResult<()> {
    if version == MODEL_PREFS_VERSION {
        return Ok(());
    }
    Err(ConfigError::Invalid(format!(
        "model-prefs: 'version' must be {MODEL_PREFS_VERSION}"
    )))
}

/// Liest und prüft ein Dokument, siehe [`ModelPrefs::parse`].
///
/// Die Version kommt zuerst: eine neuere Datei darf Felder haben, die hier
/// unbekannt sind, und soll trotzdem an ihrer Version scheitern.
fn read_prefs(document: &str) -> Result<ModelPrefs, ReadFailure> {
    let header: VersionHeader =
        toml::from_str(document).map_err(|e| ReadFailure::toml(document, &e))?;
    check_version(*header.version.get_ref())
        .map_err(|error| ReadFailure::at(document, header.version.span().start, error))?;

    let file: ModelPrefsFile =
        toml::from_str(document).map_err(|e| ReadFailure::toml(document, &e))?;
    let provider_starts: Vec<usize> = file.providers.iter().map(|e| e.span().start).collect();
    let model_starts: Vec<usize> = file.models.iter().map(|e| e.span().start).collect();
    let (presets, refused_presets) = read_presets(document, file.presets)?;
    let prefs = ModelPrefs {
        version: file.version,
        providers: file
            .providers
            .into_iter()
            .map(Spanned::into_inner)
            .collect(),
        models: file.models.into_iter().map(Spanned::into_inner).collect(),
        presets,
        refused_presets,
    };
    prefs.check().map_err(|(at, error)| {
        // Zusammenstellungen sind hier schon geprüft.
        let starts = match at.table {
            "provider" => provider_starts.as_slice(),
            "model" => model_starts.as_slice(),
            _ => &[],
        };
        ReadFailure {
            line: starts
                .get(at.number - 1)
                .and_then(|start| line_at(document, *start)),
            error,
        }
    })?;
    Ok(prefs)
}

/// Trennt die gültigen Zusammenstellungen von denen mit fremden Schlüsseln.
/// Fehlertexte zählen die Einträge der Datei, auch die abgelehnten.
fn read_presets(
    document: &str,
    forms: Vec<Spanned<PresetForm>>,
) -> Result<(Vec<RolePreset>, Vec<RefusedPreset>), ReadFailure> {
    let mut presets = Vec::new();
    let mut refused = Vec::new();
    let mut names = BTreeSet::new();
    for (index, form) in forms.into_iter().enumerate() {
        let at = Position::new("preset", index);
        let start = form.span().start;
        let fail = |error| ReadFailure::at(document, start, error);
        let form = form.into_inner();
        at.check_preset_texts(&form.name, form.label.as_deref())
            .map_err(fail)?;
        if !names.insert(form.name.clone()) {
            return Err(fail(at.invalid("name", "repeats an earlier entry")));
        }

        let keys: Vec<String> = form
            .values
            .keys()
            .filter(|key| !preset_key_allowed(key))
            .map(|key| reported_key(key))
            .collect();
        if !keys.is_empty() {
            refused.push(RefusedPreset {
                name: form.name,
                keys,
            });
            continue;
        }

        let mut values = BTreeMap::new();
        for (key, value) in form.values {
            let value_start = value.span().start;
            match value.into_inner() {
                PresetValueForm::Known(value) => {
                    values.insert(key, value);
                }
                PresetValueForm::Other(IgnoredAny) => {
                    let error = at.invalid(&key, "has an unsuitable value");
                    return Err(ReadFailure::at(document, value_start, error));
                }
            }
        }
        let preset = RolePreset {
            name: form.name,
            label: form.label,
            values,
        };
        preset.validate(at).map_err(fail)?;
        presets.push(preset);
    }
    Ok((presets, refused))
}

impl ModelPrefs {
    /// Liest und prüft den Inhalt einer `model-prefs.toml`.
    ///
    /// Die Version wird vor allem anderen geprüft. Eine Zusammenstellung mit
    /// einem fremden Schlüssel macht die Datei nicht ungültig, sie steht dann
    /// in [`Self::refused_presets`]; alles andere Unbekannte ist ein Fehler.
    ///
    /// # Errors
    /// [`ConfigError::TomlParse`] mit Zeile und Grund (ohne Dateiinhalt) oder
    /// die Fehler von [`Self::validate`].
    pub fn parse(document: &str) -> ConfigResult<Self> {
        read_prefs(document).map_err(|failure| failure.error)
    }

    /// Prüft, was die TOML-Deserialisierung nicht ausdrücken kann: Version,
    /// Textform, doppelte Einträge, Grenzen und die erlaubten Schlüssel einer
    /// Zusammenstellung. Anders als beim Lesen ist ein fremder Schlüssel in
    /// [`Self::presets`] hier immer ein Fehler.
    ///
    /// # Errors
    /// [`ConfigError::Invalid`] mit Tabelle, Position (ab 1) und Feld.
    pub fn validate(&self) -> ConfigResult<()> {
        check_version(self.version)?;
        self.check().map_err(|(_, error)| error)
    }

    /// Alle Regeln außer der Version, im Fehlerfall mit dem Ort des Eintrags.
    fn check(&self) -> Result<(), (Position, ConfigError)> {
        let mut names = BTreeSet::new();
        for (index, provider) in self.providers.iter().enumerate() {
            let at = Position::new("provider", index);
            provider.validate(at).map_err(|error| (at, error))?;
            if !names.insert(provider.name.as_str()) {
                return Err((at, at.invalid("name", "repeats an earlier entry")));
            }
        }

        let mut targets = BTreeSet::new();
        for (index, model) in self.models.iter().enumerate() {
            let at = Position::new("model", index);
            model.validate(at).map_err(|error| (at, error))?;
            if !targets.insert((model.provider.as_str(), model.id.as_str())) {
                return Err((
                    at,
                    at.invalid("id", "repeats an earlier entry of this provider"),
                ));
            }
        }

        // Abgelehnte stehen noch in der Datei, ihr Name ist also vergeben.
        let mut names: BTreeSet<&str> = self
            .refused_presets
            .iter()
            .map(|refused| refused.name.as_str())
            .collect();
        for (index, preset) in self.presets.iter().enumerate() {
            let at = Position::new("preset", index);
            preset.validate(at).map_err(|error| (at, error))?;
            if !names.insert(preset.name.as_str()) {
                return Err((at, at.invalid("name", "repeats an earlier entry")));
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
    ///
    /// Auch eine abgelehnte Zusammenstellung verdeckt die gleichnamige der
    /// schwächeren Ebene: sonst gälten unter ihrem Namen still andere Werte.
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
            self.refused_presets
                .retain(|refused| refused.name != preset.name);
            match self
                .presets
                .iter_mut()
                .find(|entry| entry.name == preset.name)
            {
                Some(entry) => *entry = preset,
                None => self.presets.push(preset),
            }
        }
        for refused in stronger.refused_presets {
            self.presets.retain(|preset| preset.name != refused.name);
            self.refused_presets
                .retain(|earlier| earlier.name != refused.name);
            self.refused_presets.push(refused);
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
        at.check_preset_texts(&self.name, self.label.as_deref())?;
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

    fn check_preset_texts(self, name: &str, label: Option<&str>) -> ConfigResult<()> {
        self.check_text("name", name)?;
        label.map_or(Ok(()), |label| self.check_text("label", label))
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
    /// Zeile des Fehlers ab 1, wenn bekannt.
    pub line: Option<usize>,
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
        line: None,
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
    read_prefs(&document)
        .map(Some)
        .map_err(|failure| BrokenModelPrefs {
            line: failure.line,
            ..broken(failure.error.to_string())
        })
}

/// Bereits per `warn!` gemeldete defekte Dateien dieses Prozesses, je mit der
/// Zeile des Fehlers. Die Discovery läuft je Prozess oft mehrfach; die Menge
/// bleibt klein (Home und Profil, je Fehlerzeile ein Eintrag).
static REPORTED_BROKEN_PREFS: Mutex<BTreeSet<(PathBuf, Option<usize>)>> =
    Mutex::new(BTreeSet::new());

/// Text der Warnung: Dateiname und Zeile, nie Pfad, Grund oder Inhalt.
fn broken_prefs_notice(broken: &BrokenModelPrefs) -> String {
    match broken.line {
        Some(line) => format!(
            "config: {MODEL_PREFS_FILE} line {line} is not valid; the file is ignored and will \
             not be overwritten"
        ),
        None => format!(
            "config: {MODEL_PREFS_FILE} is unreadable; it is ignored and will not be overwritten"
        ),
    }
}

/// Meldet eine defekte Datei: je Prozess, Pfad und Zeile genau ein `warn!` mit
/// [`broken_prefs_notice`]. Pfad und Grund stehen nur auf `debug`. `layer` ist
/// `"home"` oder `"profile"`.
pub(crate) fn report_broken_model_prefs(broken: &BrokenModelPrefs, layer: &'static str) {
    // Eine vergiftete Sperre wird übernommen: es geht nur um doppelte
    // Logzeilen.
    let first = REPORTED_BROKEN_PREFS
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert((broken.path.clone(), broken.line));
    if first {
        tracing::warn!(layer, "{}", broken_prefs_notice(broken));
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
            let prefs = ModelPrefs::parse(&preset_document(&format!("\"{key}\" = \"x\"")))
                .map_err(ctx("fremder Rollenschlüssel"))?;
            assert!(prefs.presets.is_empty(), "{key}");
            assert_eq!(
                prefs.refused_presets,
                [RefusedPreset {
                    name: "p".to_owned(),
                    keys: vec![key.to_owned()],
                }]
            );

            // Nur das Lesen ist nachsichtig.
            let by_hand = ModelPrefs {
                presets: vec![RolePreset {
                    name: "p".to_owned(),
                    label: None,
                    values: BTreeMap::from([(key.to_owned(), PresetValue::Text("x".to_owned()))]),
                }],
                ..ModelPrefs::default()
            };
            assert!(by_hand.validate().is_err(), "{key}");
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
            "default_model = 1979-05-27",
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

    /// Jedes eigene Feld mit Schlüssel und zwei verschiedenen Werten.
    const OWN_FIELDS: [(ModelField, &str, &str, &str); 8] = [
        (ModelField::Name, "name", "\"eins\"", "\"zwei\""),
        (ModelField::Aliases, "aliases", "[\"eins\"]", "[\"zwei\"]"),
        (ModelField::ContextWindow, "context_window", "1000", "2000"),
        (ModelField::MaxTokens, "max_tokens", "10", "20"),
        (ModelField::ImageInput, "image_input", "false", "true"),
        (ModelField::ToolCalling, "tool_calling", "false", "true"),
        (ModelField::Reasoning, "reasoning", "false", "true"),
        (
            ModelField::DefaultReasoningEffort,
            "default_reasoning_effort",
            "\"low\"",
            "\"high\"",
        ),
    ];

    /// Eigene Werte für `a/m` aus Zeilen `schlüssel = wert`.
    fn own_values(lines: &str) -> TestResult<ModelPrefs> {
        ModelPrefs::parse(&format!(
            "version = 1\n[[model]]\nprovider = \"a\"\nid = \"m\"\n{lines}"
        ))
        .map_err(ctx("eigene Werte lesen"))
    }

    /// Modell `a/m` mit den ersten Werten aus [`OWN_FIELDS`]; nur `changed`
    /// hat den zweiten.
    fn model_with(changed: Option<ModelField>) -> TestResult<ModelToml> {
        let mut top = String::from("id = \"m\"\nprovider = \"a\"\n");
        let mut capabilities = String::from("[capabilities]\n");
        for (field, key, first, second) in OWN_FIELDS {
            let value = if changed == Some(field) {
                second
            } else {
                first
            };
            let part = match field {
                ModelField::ImageInput | ModelField::ToolCalling => &mut capabilities,
                _ => &mut top,
            };
            part.push_str(&format!("{key} = {value}\n"));
        }
        toml::from_str(&format!("{top}{capabilities}")).map_err(ctx("Modell-TOML parsen"))
    }

    #[test]
    fn each_own_field_reaches_the_model() -> TestResult {
        let target = ModelRef::new("a", "m");
        for (field, key, _, second) in OWN_FIELDS {
            let prefs = own_values(&format!("{key} = {second}\n"))?;
            let own = prefs
                .model(&target)
                .ok_or(TestError::Missing("eigene Werte von a/m"))?;
            assert_eq!(own.own_fields(), BTreeSet::from([field]));

            let mut model = model_with(None)?;
            own.apply_to(&mut model);
            assert_eq!(
                format!("{model:?}"),
                format!("{:?}", model_with(Some(field))?),
                "{key}"
            );
        }
        Ok(())
    }

    #[test]
    fn each_own_field_overlays_and_survives() -> TestResult {
        let lines = |changed: Option<ModelField>| -> String {
            OWN_FIELDS
                .into_iter()
                .map(|(field, key, first, second)| {
                    let value = if changed == Some(field) {
                        second
                    } else {
                        first
                    };
                    format!("{key} = {value}\n")
                })
                .collect()
        };
        let home = own_values(&lines(None))?;
        for (field, key, _, second) in OWN_FIELDS {
            // Das Profil setzt nur dieses Feld; die sieben anderen bleiben.
            let mut merged = home.clone();
            merged.overlay(own_values(&format!("{key} = {second}\n"))?);
            assert_eq!(merged, own_values(&lines(Some(field)))?, "{key}");
        }
        let mut merged = home.clone();
        merged.overlay(own_values("")?);
        assert_eq!(merged, home);
        Ok(())
    }

    #[test]
    fn unsupported_version_is_reported_before_anything_else() -> TestResult {
        for document in [
            "version = 2\nunbekannt = \"geheim\"\n",
            "unbekannt = \"geheim\"\nversion = 2\n",
            "version = 2\n[[preset]]\nname = \"p\"\n[preset.values]\nunbekannt = \"geheim\"\n",
        ] {
            let message = rejection(document)?;
            assert!(message.contains("'version' must be 1"), "{message}");
            assert!(!message.contains("unbekannt"), "{message}");
            assert!(!message.contains("geheim"), "{message}");
        }
        Ok(())
    }

    #[test]
    fn refused_presets_cannot_be_lost_by_writing() -> TestResult {
        let foreign = preset_document("zukunft = { wert = [1, 2] }");
        let mut prefs = ModelPrefs::parse(&foreign).map_err(ctx("fremder Schlüssel"))?;
        assert_eq!(prefs.refused_presets.len(), 1);
        assert!(toml::to_string(&prefs).is_err());

        // Der Name ist vergeben, solange der Eintrag in der Datei steht.
        prefs.validate().map_err(ctx("abgelehnte allein"))?;
        prefs.presets.push(RolePreset {
            name: "p".to_owned(),
            label: None,
            values: BTreeMap::new(),
        });
        assert!(prefs.validate().is_err());
        let message = rejection(&format!("{foreign}[[preset]]\nname = \"p\"\n"))?;
        assert!(message.contains("[[preset]] #2"), "{message}");

        // Das Feld gibt es in der Datei nicht.
        rejection("version = 1\nrefused_presets = []\n")?;
        Ok(())
    }

    #[test]
    fn preset_errors_count_refused_entries() -> TestResult {
        let document = format!(
            "{}[[preset]]\nname = \"q\"\n[preset.values]\ndefault_model = \"\"\n",
            preset_document("zukunft = 1")
        );
        match read_prefs(&document) {
            Ok(_) => Err(TestError::Unexpected("leeres Modell gilt".to_owned())),
            Err(failure) => {
                let message = failure.error.to_string();
                assert!(message.contains("[[preset]] #2"), "{message}");
                assert_eq!(failure.line, Some(6));
                Ok(())
            }
        }
    }

    #[test]
    fn refused_keys_are_escaped_and_shortened() -> TestResult {
        let prefs = ModelPrefs::parse(&preset_document(r#""a\u0007b" = 1"#))
            .map_err(ctx("Schlüssel mit Steuerzeichen"))?;
        let keys: Vec<&String> = prefs.refused_presets.iter().flat_map(|p| &p.keys).collect();
        assert_eq!(keys, ["a\\u{7}b"]);
        assert_eq!(
            reported_key(&"x".repeat(500)).chars().count(),
            MAX_REPORTED_KEY_CHARS
        );
        Ok(())
    }

    #[test]
    fn overlay_never_mixes_refused_and_valid_presets() -> TestResult {
        let valid = ModelPrefs::parse(&preset_document("default_model = \"m\""))
            .map_err(ctx("gültige Zusammenstellung"))?;
        let refused = ModelPrefs::parse(&preset_document("zukunft = \"m\""))
            .map_err(ctx("abgelehnte Zusammenstellung"))?;

        let mut merged = valid.clone();
        merged.overlay(refused.clone());
        assert_eq!(merged.preset("p"), None);
        assert_eq!(merged.refused_presets, refused.refused_presets);

        let mut merged = refused.clone();
        merged.overlay(valid.clone());
        assert_eq!(merged, valid);

        let mut merged = refused.clone();
        merged.overlay(refused.clone());
        assert_eq!(merged, refused);
        Ok(())
    }

    #[test]
    fn broken_prefs_notice_names_file_and_line_only() {
        let mut broken = BrokenModelPrefs {
            path: PathBuf::from("/heim/geheim/model-prefs.toml"),
            line: Some(3),
            reason: "unknown field `vertraulich`".to_owned(),
        };
        let with_line = broken_prefs_notice(&broken);
        assert!(with_line.contains("line 3"), "{with_line}");
        broken.line = None;
        let without_line = broken_prefs_notice(&broken);
        assert!(!without_line.contains("line "), "{without_line}");
        for notice in [with_line, without_line] {
            assert!(notice.contains(MODEL_PREFS_FILE), "{notice}");
            assert!(!notice.contains("geheim"), "{notice}");
            assert!(!notice.contains("vertraulich"), "{notice}");
        }
    }
}
