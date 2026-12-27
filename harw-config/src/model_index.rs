//! Modelle nach Anbieter **und** ID.
//!
//! # Hintergrund
//! [`ResolvedConfig::models`] ist nur nach Modell-ID geschlüsselt. Bieten zwei
//! Anbieter dieselbe ID an, bleibt dort allein der zuletzt gelesene Eintrag.
//! [`ResolvedConfig::model_index`] behält beide. Alle Quelldateien eines
//! Paares, auch verdeckte, nennt [`ResolvedConfig::model_files`].
//!
//! # Regel
//! Eigene Werte aus `model-prefs.toml` werden beim Laden in den Index **und**
//! in die alte Map eingerechnet, damit bestehende Leser sie sehen. Sie gelten
//! nur für ihr Paar aus Anbieter und ID.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use crate::discovery::ResolvedConfig;
use crate::model_prefs::{ModelField, ModelRef};
use crate::model_toml::ModelToml;

/// Ein geladenes Modell mit und ohne eigene Werte.
#[derive(Debug, Clone)]
pub struct ModelEntry {
    /// Wirksamer Stand mit eigenen Werten.
    pub effective: ModelToml,
    /// Stand der Modelldatei.
    pub reported: ModelToml,
    /// Felder, die aus `model-prefs.toml` stammen.
    pub own_fields: BTreeSet<ModelField>,
    /// Die gelesene Modelldatei.
    pub file: Option<PathBuf>,
}

/// Eine Fähigkeit, nach der [`ModelEntry::capability`] fragt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelCapability {
    ImageInput,
    ToolCalling,
    Reasoning,
    Vision,
    ToolUse,
    Streaming,
    JsonMode,
}

impl ModelEntry {
    /// Dreiwertige Auskunft: ja, nein oder unbekannt (`None`).
    ///
    /// Ein `false` in der Modelldatei heißt bei `reasoning`, `vision`,
    /// `streaming`, `tool_use` und `json_mode` nur „nicht gemeldet“. Ein
    /// echtes Nein sind allein `image_input = false`, `tool_calling = false`
    /// und ein selbst gesetztes `reasoning = false`.
    #[must_use]
    pub fn capability(&self, capability: ModelCapability) -> Option<bool> {
        let model = &self.effective;
        let reported = &model.capabilities;
        match capability {
            ModelCapability::ImageInput => reported.image_input.or_else(|| {
                yes_or_unknown(
                    reported.vision || model.input_types.iter().any(|kind| kind == "image"),
                )
            }),
            ModelCapability::ToolCalling => reported
                .tool_calling
                .or_else(|| yes_or_unknown(reported.tool_use)),
            ModelCapability::Reasoning => {
                if self.own_fields.contains(&ModelField::Reasoning) {
                    Some(model.reasoning)
                } else {
                    yes_or_unknown(model.reasoning)
                }
            }
            ModelCapability::Vision => yes_or_unknown(reported.vision),
            ModelCapability::ToolUse => yes_or_unknown(reported.tool_use),
            ModelCapability::Streaming => yes_or_unknown(reported.streaming),
            ModelCapability::JsonMode => yes_or_unknown(reported.json_mode),
        }
    }
}

fn yes_or_unknown(flag: bool) -> Option<bool> {
    flag.then_some(true)
}

impl ResolvedConfig {
    /// Sucht ein Modell nach Anbieter und ID, mit eigenen Werten.
    ///
    /// Der Index hat Vorrang. Fehlt das Paar dort, zählt ein Eintrag der alten
    /// Map mit genau diesem Anbieter und dieser ID. Aliase und Modelle anderer
    /// Anbieter werden nie geliefert; Sichtbarkeit spielt keine Rolle.
    ///
    /// Wer [`Self::models`] nach dem Laden ändert, sieht das hier bei einem
    /// Paar aus dem Index nicht.
    #[must_use]
    pub fn find_model(&self, target: &ModelRef) -> Option<&ModelToml> {
        if let Some(entry) = self.model_index.get(target) {
            return Some(&entry.effective);
        }
        self.models
            .iter()
            .filter(|(_, model)| model.provider == target.provider && model.id == target.id)
            .min_by(|(left, _), (right, _)| left.cmp(right))
            .map(|(_, model)| model)
    }

    /// Alle Modelle eines Anbieters, je ID eines, nach ID sortiert. Quellen
    /// und Vorrang wie bei [`Self::find_model`].
    #[must_use]
    pub fn models_of(&self, provider: &str) -> Vec<&ModelToml> {
        let mut by_id: BTreeMap<&str, &ModelToml> = self
            .model_index
            .iter()
            .filter(|(target, _)| target.provider == provider)
            .map(|(target, entry)| (target.id.as_str(), &entry.effective))
            .collect();
        let mut others: Vec<(&String, &ModelToml)> = self
            .models
            .iter()
            .filter(|(_, model)| model.provider == provider)
            .collect();
        others.sort_unstable_by_key(|(key, _)| *key);
        for (_, model) in others {
            by_id.entry(model.id.as_str()).or_insert(model);
        }
        by_id.into_values().collect()
    }
}

/// Dateiname einer neuen Modelldatei: `<anbieter>@<modell>.toml`.
///
/// Beide Teile sind kodiert wie die alten Namen `<id>.toml`: Bytes außerhalb
/// von `[A-Za-z0-9._-]` als `%XX`. Damit wird `@` zu `%40` und der Trenner ist
/// eindeutig. Wem eine Datei gehört, entscheiden trotzdem immer die Felder
/// `provider` und `id` darin.
#[must_use]
pub fn model_file_name(target: &ModelRef) -> String {
    format!(
        "{}@{}.toml",
        encode_part(&target.provider),
        encode_part(&target.id)
    )
}

fn encode_part(part: &str) -> String {
    use std::fmt::Write as _;

    let mut encoded = String::with_capacity(part.len());
    for byte in part.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.') {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
    }
    encoded
}

/// Rechnet die eigenen Werte in den Index und in die alte Map ein.
///
/// Werte ohne Modelldatei legen keinen Eintrag an: ein Rest nach dem Entfernen
/// darf das Modell nicht zurückbringen. In der alten Map bleibt der Schlüssel,
/// und ein Eintrag bekommt nur die Werte seines eigenen Anbieters.
pub(crate) fn apply_own_values(resolved: &mut ResolvedConfig) {
    let ResolvedConfig {
        model_prefs,
        model_index,
        models,
        ..
    } = resolved;
    for own in &model_prefs.models {
        if let Some(entry) = model_index.get_mut(&own.target()) {
            own.apply_to(&mut entry.effective);
            entry.own_fields = own.own_fields();
        }
    }
    for model in models.values_mut() {
        let target = ModelRef::new(model.provider.as_str(), model.id.as_str());
        if let Some(entry) = model_index.get(&target)
            && !entry.own_fields.is_empty()
        {
            *model = entry.effective.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    fn model(provider: &str, id: &str, extra: &str) -> TestResult<ModelToml> {
        toml::from_str(&format!("id = {id:?}\nprovider = {provider:?}\n{extra}"))
            .map_err(ctx("Modell-TOML parsen"))
    }

    fn entry(model: ModelToml) -> ModelEntry {
        ModelEntry {
            effective: model.clone(),
            reported: model,
            own_fields: BTreeSet::new(),
            file: None,
        }
    }

    #[test]
    fn lookups_fall_back_to_the_old_map() -> TestResult {
        let mut config = ResolvedConfig::default();
        config
            .models
            .insert("m".to_owned(), model("a", "m", "aliases = [\"kurz\"]\n")?);
        config
            .models
            .insert("b-key".to_owned(), model("a", "b", "")?);
        config.models.insert("x".to_owned(), model("b", "x", "")?);

        let found = config
            .find_model(&ModelRef::new("a", "m"))
            .ok_or(TestError::Missing("Modell nur in der alten Map"))?;
        assert_eq!(found.id, "m");
        assert!(config.find_model(&ModelRef::new("b", "m")).is_none());
        assert!(config.find_model(&ModelRef::new("a", "kurz")).is_none());
        assert!(config.find_model(&ModelRef::new("a", "b-key")).is_none());

        let ids: Vec<&str> = config
            .models_of("a")
            .into_iter()
            .map(|model| model.id.as_str())
            .collect();
        assert_eq!(ids, ["b", "m"]);
        assert!(config.models_of("c").is_empty());
        Ok(())
    }

    #[test]
    fn index_and_old_map_are_joined_without_duplicates() -> TestResult {
        let mut config = ResolvedConfig::default();
        for (id, window) in [("z", 1), ("m", 2)] {
            config.model_index.insert(
                ModelRef::new("a", id),
                entry(model("a", id, &format!("context_window = {window}\n"))?),
            );
        }
        config
            .models
            .insert("m".to_owned(), model("a", "m", "context_window = 99\n")?);
        config
            .models
            .insert("k".to_owned(), model("a", "k", "context_window = 3\n")?);

        let listed: Vec<(&str, Option<u64>)> = config
            .models_of("a")
            .into_iter()
            .map(|model| (model.id.as_str(), model.context_window))
            .collect();
        assert_eq!(listed, [("k", Some(3)), ("m", Some(2)), ("z", Some(1))]);
        assert_eq!(
            config
                .find_model(&ModelRef::new("a", "m"))
                .and_then(|model| model.context_window),
            Some(2)
        );
        Ok(())
    }

    #[test]
    fn unknown_capabilities_never_become_a_no() -> TestResult {
        const ALL: [ModelCapability; 7] = [
            ModelCapability::ImageInput,
            ModelCapability::ToolCalling,
            ModelCapability::Reasoning,
            ModelCapability::Vision,
            ModelCapability::ToolUse,
            ModelCapability::Streaming,
            ModelCapability::JsonMode,
        ];
        let silent = entry(model("a", "m", "")?);
        let old_false = entry(model(
            "a",
            "m",
            "reasoning = false\n[capabilities]\nvision = false\nstreaming = false\n\
             tool_use = false\njson_mode = false\n",
        )?);
        for capability in ALL {
            assert_eq!(silent.capability(capability), None, "{capability:?}");
            assert_eq!(old_false.capability(capability), None, "{capability:?}");
        }

        let positive = entry(model(
            "a",
            "m",
            "reasoning = true\n[capabilities]\nvision = true\nstreaming = true\n\
             tool_use = true\njson_mode = true\n",
        )?);
        for capability in ALL {
            assert_eq!(
                positive.capability(capability),
                Some(true),
                "{capability:?}"
            );
        }
        let image = entry(model("a", "m", "input_types = [\"text\", \"image\"]\n")?);
        assert_eq!(image.capability(ModelCapability::ImageInput), Some(true));
        assert_eq!(image.capability(ModelCapability::Vision), None);

        let refused = entry(model(
            "a",
            "m",
            "[capabilities]\nvision = true\ntool_use = true\nimage_input = false\n\
             tool_calling = false\n",
        )?);
        assert_eq!(refused.capability(ModelCapability::ImageInput), Some(false));
        assert_eq!(
            refused.capability(ModelCapability::ToolCalling),
            Some(false)
        );

        let mut own = entry(model("a", "m", "reasoning = false\n")?);
        own.own_fields.insert(ModelField::Reasoning);
        assert_eq!(own.capability(ModelCapability::Reasoning), Some(false));
        Ok(())
    }

    #[test]
    fn file_names_of_pairs_cannot_collide() {
        let targets = [
            ModelRef::new("a@b", "c"),
            ModelRef::new("a", "b@c"),
            ModelRef::new("a", "b/c"),
            ModelRef::new("a", "b%2Fc"),
            ModelRef::new("a", "b"),
            ModelRef::new("ä", "b"),
        ];
        let names: BTreeSet<String> = targets.iter().map(model_file_name).collect();
        assert_eq!(names.len(), targets.len());
        for name in &names {
            assert_eq!(name.matches('@').count(), 1, "{name}");
            assert!(!name.contains('/'), "{name}");
        }
        assert_eq!(model_file_name(&targets[2]), "a@b%2Fc.toml");
        // Alte Namen `<id>.toml` kodieren `@` und tragen deshalb nie eines.
        for id in ["a@b", "a@b.toml", "a/b"] {
            assert!(!names.contains(&format!("{}.toml", encode_part(id))));
        }
    }
}
