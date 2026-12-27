//! Die Zusammenstellungen als fertige Daten für eine Oberfläche.
//!
//! Die Oberfläche bekommt weder die aufgelöste Konfiguration noch die Texte der
//! `config.toml`. [`presets_view`] rechnet hier alles aus demselben Stand wie
//! das Anwenden; [`PresetsView::to_json`] und [`PresetsView::from_json`] sind
//! zueinander invers.
//!
//! Ob ein Modell abgeschaltet ist, prüft erst die Vorschau.
//!
//! # Regel
//! Eine unverständliche Antwort ist `None`, nie eine leere Liste.

use harw_config::{
    ModelRole, PresetError, PresetProblem, PresetProblemKind, ResolvedConfig, RoleEffect,
    RoleLayers, RoleModelRow, RoleModelSource, RoleOrigin, RolePreset, UIA_WORKER_ROLES,
    capture_preset, plan_preset,
};
use harw_operations::{OpContext, OpError};
use serde_json::{Value, json};

use super::state::State;

/// Alle gespeicherten Zusammenstellungen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetsView {
    /// Erst die verstandenen, dann die abgelehnten.
    pub presets: Vec<PresetView>,
    /// Nicht lesbare `model-prefs.toml`: Dateiname und Grund. Nicht leer: nichts
    /// lässt sich anwenden, speichern oder löschen.
    pub broken: Vec<String>,
}

/// Eine Zusammenstellung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetView {
    pub name: String,
    pub label: Option<String>,
    /// Anwenden würde die gespeicherten Rollen nicht ändern.
    pub active: bool,
    pub state: PresetViewState,
}

/// Warum eine Zusammenstellung nicht angewendet werden kann, oder ihre
/// Wirkung.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PresetViewState {
    Usable {
        effects: Vec<RoleEffect>,
        overridden_by_project: Vec<String>,
    },
    /// Die Datei setzt Schlüssel, die diese Version nicht erlaubt.
    Refused(Vec<String>),
    /// Mindestens ein Verweis wäre nicht nutzbar.
    Problems(Vec<PresetProblem>),
    /// Eine Ebene oder die Zusammenstellung ist ungültig.
    Invalid(String),
}

/// Liest die Zusammenstellungen frisch von der Platte.
///
/// # Errors
/// - [`OpError::NotAvailable`]: kein gebundenes Home, oder der Aufrufer ist das
///   Sprachmodell.
/// - [`OpError::Execution`]: die Konfiguration ist nicht lesbar.
pub fn presets_view(ctx: &OpContext) -> Result<PresetsView, OpError> {
    super::refuse_model(ctx)?;
    let state = State::load(ctx)?;
    Ok(build(
        &state.config,
        state.role_layers(state.profile_text()),
    ))
}

/// `layers` sind die `config.toml`-Texte, auf die ein Umschalten wirken würde.
fn build(config: &ResolvedConfig, layers: RoleLayers<'_>) -> PresetsView {
    let prefs = &config.model_prefs;
    let current = capture_values(layers, "current");
    let home_only = capture_values(
        RoleLayers {
            home: layers.home,
            profile: "",
            project: None,
        },
        "current",
    );
    let mut presets: Vec<PresetView> = prefs
        .presets
        .iter()
        .filter(|preset| {
            !prefs
                .refused_presets
                .iter()
                .any(|refused| refused.name == preset.name)
        })
        .map(|preset| PresetView {
            name: preset.name.clone(),
            label: preset.label.clone(),
            active: is_active(current.as_ref(), home_only.as_ref(), preset),
            state: preset_state(config, layers, preset),
        })
        .collect();
    presets.extend(prefs.refused_presets.iter().map(|refused| PresetView {
        name: refused.name.clone(),
        label: None,
        active: false,
        state: PresetViewState::Refused(refused.keys.clone()),
    }));
    let broken = config
        .model_prefs_broken
        .iter()
        .map(|broken| match broken.path.file_name() {
            Some(file) => format!("{}: {}", file.to_string_lossy(), broken.reason),
            None => broken.reason.clone(),
        })
        .collect();
    PresetsView { presets, broken }
}

/// Die wirksamen Rollenwerte aus `layers`; `None`, wenn sie nicht bestimmbar
/// sind.
fn capture_values(layers: RoleLayers<'_>, name: &str) -> Option<RolePreset> {
    capture_preset(layers, name, None).ok()
}

/// Ob das Profil nach dem Umschalten denselben Stand hätte wie jetzt. Ein
/// unbestimmbarer Stand ist nie aktiv.
fn is_active(
    current: Option<&RolePreset>,
    home_only: Option<&RolePreset>,
    preset: &RolePreset,
) -> bool {
    let (Some(current), Some(home_only)) = (current, home_only) else {
        return false;
    };
    let mut after = home_only.values.clone();
    after.extend(preset.values.clone());
    after == current.values
}

fn preset_state(
    config: &ResolvedConfig,
    layers: RoleLayers<'_>,
    preset: &RolePreset,
) -> PresetViewState {
    match plan_preset(config, layers, preset) {
        Ok(plan) => PresetViewState::Usable {
            effects: plan.effects,
            overridden_by_project: plan.overridden_by_project,
        },
        Err(PresetError::Refused(problems)) => PresetViewState::Problems(problems),
        Err(PresetError::Config(error)) => PresetViewState::Invalid(error.to_string()),
    }
}

impl PresetsView {
    /// Fassung für die Operation.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "presets": self.presets.iter().map(|preset| json!({
                "name": preset.name,
                "label": preset.label,
                "active": preset.active,
                "state": state_json(&preset.state),
            })).collect::<Vec<_>>(),
            "broken": self.broken,
        })
    }

    /// Umkehrung von [`Self::to_json`]; `None` bei jeder Abweichung.
    #[must_use]
    pub fn from_json(value: &Value) -> Option<Self> {
        Some(Self {
            presets: list(value, "presets", |preset| {
                Some(PresetView {
                    name: text(preset, "name")?,
                    label: optional(preset, "label")?,
                    active: preset.get("active")?.as_bool()?,
                    state: state_from(preset.get("state")?)?,
                })
            })?,
            broken: texts(value, "broken")?,
        })
    }
}

fn state_json(state: &PresetViewState) -> Value {
    match state {
        PresetViewState::Usable {
            effects,
            overridden_by_project,
        } => json!({
            "kind": "usable",
            "effects": effects.iter().map(|effect| json!({
                "worker": effect.worker,
                "before": row_json(&effect.before),
                "after": row_json(&effect.after),
                "origin": origin_key(effect.origin),
            })).collect::<Vec<_>>(),
            "overridden_by_project": overridden_by_project,
        }),
        PresetViewState::Refused(keys) => json!({ "kind": "refused", "keys": keys }),
        PresetViewState::Problems(problems) => json!({
            "kind": "problems",
            "problems": problems.iter().map(|problem| json!({
                "key": problem.key,
                "origin": origin_key(problem.origin),
                "provider": problem.provider,
                "model": problem.model,
                "problem": kind_key(problem.kind),
            })).collect::<Vec<_>>(),
        }),
        PresetViewState::Invalid(reason) => json!({ "kind": "invalid", "reason": reason }),
    }
}

fn state_from(value: &Value) -> Option<PresetViewState> {
    match value.get("kind")?.as_str()? {
        "usable" => Some(PresetViewState::Usable {
            effects: list(value, "effects", |effect| {
                let worker = match optional(effect, "worker")? {
                    Some(name) => Some(UIA_WORKER_ROLES.into_iter().find(|role| *role == name)?),
                    None => None,
                };
                Some(RoleEffect {
                    worker,
                    before: row_from(effect.get("before")?)?,
                    after: row_from(effect.get("after")?)?,
                    origin: origin_from(effect)?,
                })
            })?,
            overridden_by_project: texts(value, "overridden_by_project")?,
        }),
        "refused" => Some(PresetViewState::Refused(texts(value, "keys")?)),
        "problems" => Some(PresetViewState::Problems(list(
            value,
            "problems",
            |problem| {
                Some(PresetProblem {
                    key: text(problem, "key")?,
                    origin: origin_from(problem)?,
                    provider: optional(problem, "provider")?,
                    model: optional(problem, "model")?,
                    kind: kind_from(problem.get("problem")?.as_str()?)?,
                })
            },
        )?)),
        "invalid" => Some(PresetViewState::Invalid(text(value, "reason")?)),
        _ => None,
    }
}

fn row_json(row: &RoleModelRow) -> Value {
    json!({
        "role": row.role.key(),
        "provider": row.provider,
        "model": row.model,
        "source": source_key(row.source),
        "reasoning_effort": row.reasoning_effort,
    })
}

fn row_from(value: &Value) -> Option<RoleModelRow> {
    let role = value.get("role")?.as_str()?;
    let source = value.get("source")?.as_str()?;
    Some(RoleModelRow {
        role: ModelRole::ALL
            .into_iter()
            .find(|known| known.key() == role)?,
        provider: optional(value, "provider")?,
        model: optional(value, "model")?,
        source: SOURCES
            .into_iter()
            .find(|known| source_key(*known) == source)?,
        reasoning_effort: optional(value, "reasoning_effort")?,
    })
}

const SOURCES: [RoleModelSource; 8] = [
    RoleModelSource::Explicit,
    RoleModelSource::OpenRouterDefault,
    RoleModelSource::UiaPin,
    RoleModelSource::UiaWorkerPin,
    RoleModelSource::InheritsUia,
    RoleModelSource::InheritsOrchestrator,
    RoleModelSource::DefaultModel,
    RoleModelSource::Unset,
];

fn source_key(source: RoleModelSource) -> &'static str {
    match source {
        RoleModelSource::Explicit => "explicit",
        RoleModelSource::OpenRouterDefault => "openrouter_default",
        RoleModelSource::UiaPin => "uia_pin",
        RoleModelSource::UiaWorkerPin => "uia_worker_pin",
        RoleModelSource::InheritsUia => "inherits_uia",
        RoleModelSource::InheritsOrchestrator => "inherits_orchestrator",
        RoleModelSource::DefaultModel => "default_model",
        RoleModelSource::Unset => "unset",
    }
}

const ORIGINS: [RoleOrigin; 4] = [
    RoleOrigin::Preset,
    RoleOrigin::Home,
    RoleOrigin::Project,
    RoleOrigin::Default,
];

fn origin_key(origin: RoleOrigin) -> &'static str {
    match origin {
        RoleOrigin::Preset => "preset",
        RoleOrigin::Home => "home",
        RoleOrigin::Project => "project",
        RoleOrigin::Default => "default",
    }
}

fn origin_from(value: &Value) -> Option<RoleOrigin> {
    let key = value.get("origin")?.as_str()?;
    ORIGINS.into_iter().find(|known| origin_key(*known) == key)
}

const KINDS: [PresetProblemKind; 5] = [
    PresetProblemKind::ProviderMissing,
    PresetProblemKind::ProviderDisabled,
    PresetProblemKind::ProviderNotLoggedIn,
    PresetProblemKind::ModelMissing,
    PresetProblemKind::ModelAmbiguous,
];

fn kind_key(kind: PresetProblemKind) -> &'static str {
    match kind {
        PresetProblemKind::ProviderMissing => "provider_missing",
        PresetProblemKind::ProviderDisabled => "provider_disabled",
        PresetProblemKind::ProviderNotLoggedIn => "provider_not_logged_in",
        PresetProblemKind::ModelMissing => "model_missing",
        PresetProblemKind::ModelAmbiguous => "model_ambiguous",
    }
}

fn kind_from(key: &str) -> Option<PresetProblemKind> {
    KINDS.into_iter().find(|known| kind_key(*known) == key)
}

fn text(value: &Value, key: &str) -> Option<String> {
    value.get(key)?.as_str().map(str::to_owned)
}

/// Der Schlüssel muss da sein; `null` heißt „keiner“.
fn optional(value: &Value, key: &str) -> Option<Option<String>> {
    match value.get(key)? {
        Value::Null => Some(None),
        Value::String(text) => Some(Some(text.clone())),
        _ => None,
    }
}

/// Die Liste unter `key`; ein einziger unverständlicher Eintrag verwirft alles.
fn list<T>(value: &Value, key: &str, item: impl Fn(&Value) -> Option<T>) -> Option<Vec<T>> {
    value.get(key)?.as_array()?.iter().map(item).collect()
}

fn texts(value: &Value, key: &str) -> Option<Vec<String>> {
    list(value, key, |item| item.as_str().map(str::to_owned))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use harw_config::{BrokenModelPrefs, PresetValue, ProviderToml, RefusedPreset};
    use harw_operations::ServiceMap;
    use harw_types::{IngressSurface, PermissionTier, Principal, PrincipalKind};

    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    const PROFILE: &str = "default_provider = \"a\"\ndefault_model = \"big\"\n";

    fn preset(name: &str, model: &str) -> RolePreset {
        RolePreset {
            name: name.to_owned(),
            label: None,
            values: BTreeMap::from([
                (
                    "default_provider".to_owned(),
                    PresetValue::Text("a".to_owned()),
                ),
                (
                    "default_model".to_owned(),
                    PresetValue::Text(model.to_owned()),
                ),
            ]),
        }
    }

    fn config(presets: Vec<RolePreset>) -> TestResult<ResolvedConfig> {
        let mut config = ResolvedConfig::default();
        let provider: ProviderToml = toml::from_str(
            "name = \"a\"\napi = \"openai-chat\"\nbase_url = \"https://example.invalid/v1\"\n\
             auth = \"env:TEST_API_KEY\"\nmodels = [\"big\", \"small\"]\n",
        )
        .map_err(ctx("Anbieter"))?;
        config.providers.insert("a".to_owned(), provider);
        // Wie `PROFILE`: die Zeilen „vorher“ kommen aus der Konfiguration.
        config.harness.default_provider = Some("a".to_owned());
        config.harness.default_model = Some("big".to_owned());
        config.model_prefs.presets = presets;
        Ok(config)
    }

    fn view(config: &ResolvedConfig, project: Option<&str>) -> PresetsView {
        build(
            config,
            RoleLayers {
                home: "",
                profile: PROFILE,
                project,
            },
        )
    }

    fn first(view: &PresetsView) -> TestResult<&PresetView> {
        view.presets
            .first()
            .ok_or(TestError::Missing("Zusammenstellung"))
    }

    fn same(effect: &RoleEffect) -> bool {
        effect.before.provider == effect.after.provider && effect.before.model == effect.after.model
    }

    #[test]
    fn refused_preset_keeps_its_keys_and_is_never_active() -> TestResult {
        let mut config = config(vec![preset("odd", "big")])?;
        config.model_prefs.refused_presets = vec![RefusedPreset {
            name: "odd".to_owned(),
            keys: vec!["permissions.mode".to_owned()],
        }];
        let view = view(&config, None);
        assert_eq!(view.presets.len(), 1);
        let entry = first(&view)?;
        assert!(!entry.active);
        assert_eq!(
            entry.state,
            PresetViewState::Refused(vec!["permissions.mode".to_owned()])
        );
        Ok(())
    }

    #[test]
    fn missing_model_is_a_problem_with_provider_and_id() -> TestResult {
        let view = view(&config(vec![preset("gone", "absent")])?, None);
        let PresetViewState::Problems(problems) = &first(&view)?.state else {
            return Err(TestError::Unexpected(format!("{view:?}")));
        };
        assert!(problems.iter().any(|problem| {
            problem.kind == PresetProblemKind::ModelMissing
                && problem.provider.as_deref() == Some("a")
                && problem.model.as_deref() == Some("absent")
        }));
        Ok(())
    }

    #[test]
    fn only_the_current_preset_is_active_and_keeps_its_roles() -> TestResult {
        let view = view(
            &config(vec![preset("same", "big"), preset("other", "small")])?,
            None,
        );
        let active: Vec<bool> = view.presets.iter().map(|entry| entry.active).collect();
        assert_eq!(active, [true, false]);
        let PresetViewState::Usable { effects, .. } = &first(&view)?.state else {
            return Err(TestError::Unexpected(format!("{view:?}")));
        };
        assert!(!effects.is_empty() && effects.iter().all(same));
        let PresetViewState::Usable { effects, .. } = &view
            .presets
            .get(1)
            .ok_or(TestError::Missing("zweite Zusammenstellung"))?
            .state
        else {
            return Err(TestError::Unexpected(format!("{view:?}")));
        };
        assert!(effects.iter().any(|effect| !same(effect)));
        Ok(())
    }

    #[test]
    fn project_override_names_the_key() -> TestResult {
        let view = view(
            &config(vec![preset("same", "big")])?,
            Some("default_model = \"small\"\n"),
        );
        let PresetViewState::Usable {
            overridden_by_project,
            ..
        } = &first(&view)?.state
        else {
            return Err(TestError::Unexpected(format!("{view:?}")));
        };
        assert!(
            overridden_by_project
                .iter()
                .any(|key| key == "default_model")
        );
        Ok(())
    }

    #[test]
    fn broken_prefs_show_the_file_name_not_the_path() -> TestResult {
        let mut config = config(Vec::new())?;
        config.model_prefs_broken = vec![BrokenModelPrefs {
            path: "/private/dir/model-prefs.toml".into(),
            line: None,
            reason: "bad".to_owned(),
        }];
        assert_eq!(view(&config, None).broken, ["model-prefs.toml: bad"]);
        Ok(())
    }

    /// Jeder Zustand einmal.
    fn every_state() -> TestResult<PresetsView> {
        let mut config = config(vec![preset("same", "big"), preset("gone", "absent")])?;
        config.model_prefs.refused_presets = vec![RefusedPreset {
            name: "odd".to_owned(),
            keys: vec!["permissions.mode".to_owned()],
        }];
        let mut view = view(&config, Some("default_model = \"small\"\n"));
        view.presets.push(PresetView {
            name: "bad".to_owned(),
            label: Some("Label".to_owned()),
            active: false,
            state: PresetViewState::Invalid("reason".to_owned()),
        });
        view.broken.push("model-prefs.toml: bad".to_owned());
        Ok(view)
    }

    #[test]
    fn json_round_trip_keeps_everything() -> TestResult {
        let view = every_state()?;
        assert_eq!(PresetsView::from_json(&view.to_json()), Some(view));
        Ok(())
    }

    #[test]
    fn malformed_json_is_none_and_never_an_empty_list() -> TestResult {
        let good = every_state()?.to_json();
        for bad in [
            Value::Null,
            json!({}),
            json!({ "presets": [] }),
            json!({ "broken": [] }),
            json!({ "presets": {}, "broken": [] }),
            json!({ "presets": [{}], "broken": [] }),
        ] {
            assert_eq!(PresetsView::from_json(&bad), None, "{bad}");
        }
        for (pointer, value) in [
            ("/presets/0/active", json!("yes")),
            ("/presets/0/label", json!(1)),
            ("/presets/0/state/kind", json!("new")),
            ("/presets/0/state/effects/0/after/role", json!("nobody")),
            ("/presets/0/state/effects/0/worker", json!("nobody")),
            ("/broken/0", json!(null)),
        ] {
            let mut bad = good.clone();
            *bad.pointer_mut(pointer)
                .ok_or(TestError::Missing("Stelle im JSON"))? = value;
            assert_eq!(PresetsView::from_json(&bad), None, "{pointer}");
        }
        Ok(())
    }

    #[test]
    fn the_model_itself_cannot_list_presets() -> TestResult {
        for kind in [PrincipalKind::Model, PrincipalKind::Operation] {
            let mut services = ServiceMap::new();
            services.insert(Principal::trusted_ingress(
                kind,
                "probe",
                IngressSurface::Tui,
                PermissionTier::Owner,
            ));
            let context = crate::knowledge_test_support::op_context(services)?;
            // Ohne gebundenes Home: die Ablehnung kommt vor allem anderen.
            assert!(matches!(
                presets_view(&context),
                Err(OpError::NotAvailable(message)) if message.contains("Menschen")
            ));
        }
        Ok(())
    }
}
