//! Verwendungen: die Aufzählung von `harw-config` plus das, was nur diese
//! Crate sehen kann.
//!
//! Dazu gehören Agentendefinitionen der DSL, die laufende Sitzung und die
//! persönlichen UIAs. Fehlt eine Quelle oder ist sie nicht lesbar, ist die
//! Aufzählung unvollständig; [`Sources::unreadable`] nennt sie, und Entfernen
//! wird abgelehnt. Andere laufende Prozesse und andere Profile sieht niemand;
//! darauf weist jede Vorschau eines Entfernens hin.

use std::sync::Arc;

use harw_config::{ExternalUse, ModelRef, ModelUsage, ModelUse, ResolvedConfig};
use harw_operations::{OpContext, OpError, SharedSessionController};
use harw_registry_defaults::ConfigAgents;

use super::state::State;
use super::types::ProviderUses;

/// Liefert Verweise persönlicher UIAs auf Modelle und Anbieter. Der Speicher
/// dafür liegt außerhalb dieser Crate.
pub trait ModelUseSource: Send + Sync {
    /// Alle Verweise.
    ///
    /// # Errors
    /// Ein Grund ohne Dateiinhalt. Er wird nicht angezeigt; die Quelle gilt
    /// dann als nicht lesbar und verhindert jedes Entfernen.
    fn uses(&self) -> Result<Vec<ExternalUse>, String>;

    /// Hold the bound profile's changing sources from the final recount
    /// through publication. Call the synchronous action exactly once.
    /// Preview-only sources cannot authorize a destructive commit.
    ///
    /// # Errors
    /// Return a redacted refusal without invoking the action on contention,
    /// unavailable custody or a different profile.
    fn with_stable_uses(
        &self,
        _home: &harw_home::ResolvedHomeContext,
        _action: &mut dyn FnMut(),
    ) -> Result<(), String> {
        Err("Keine Schreibsperre für Modellverwendungen".to_owned())
    }
}

/// Keep the effect one-shot even for a source supplied by an embedding.
pub(crate) fn with_stable_uses<T>(
    source: Option<&SharedModelUseSource>,
    home: &harw_home::ResolvedHomeContext,
    action: impl FnOnce() -> Result<T, OpError>,
) -> Result<T, OpError> {
    let unavailable = || OpError::Execution(
        "Modellverwendungen sind belegt oder nicht sicher prüfbar.".to_owned(),
    );
    let source = source.ok_or_else(unavailable)?;
    let mut pending = Some(action);
    let mut result = None;
    let guarded = source.with_stable_uses(home, &mut || {
        if let Some(action) = pending.take() {
            result = Some(action());
        }
    });
    // Preserve an actual commit result. In particular, do not invite a retry
    // after a partial write if a source reports a late failure.
    match result {
        Some(result) => result,
        None => {
            guarded.map_err(|_| unavailable())?;
            Err(unavailable())
        }
    }
}

/// Form, in der eine [`ModelUseSource`] in der `ServiceMap` steht. Fehlt der
/// Dienst, gilt die Quelle als nicht lesbar.
pub type SharedModelUseSource = Arc<dyn ModelUseSource>;

/// Verweise außerhalb von `harw-config` und die Quellen, die fehlen.
pub(super) struct Sources {
    external: Vec<ExternalUse>,
    pub(super) unreadable: Vec<String>,
}

impl Sources {
    pub(super) fn collect(ctx: &OpContext, state: &State) -> Self {
        let mut sources = Self {
            external: Vec::new(),
            unreadable: Vec::new(),
        };
        sources.agents(state);
        sources.session(ctx);
        match ctx
            .service::<SharedModelUseSource>()
            .map(|source| source.uses())
        {
            Some(Ok(uses)) => sources.external.extend(uses),
            Some(Err(_)) | None => sources.unreadable.push("personal_uia".to_owned()),
        }
        for broken in &state.config.model_prefs_broken {
            sources.unreadable.push(broken.path.display().to_string());
        }
        for refused in &state.config.model_prefs.refused_presets {
            sources
                .unreadable
                .push(format!("preset '{}'", refused.name.escape_debug()));
        }
        sources
    }

    /// Haupt- und Ersatzmodelle der Agentendefinitionen.
    fn agents(&mut self, state: &State) {
        // Der Fehlertext kann Quellzeilen enthalten und bleibt deshalb hier.
        let Ok(agents) = ConfigAgents::from_config(&state.config) else {
            self.unreadable.push("agents".to_owned());
            return;
        };
        let mut irs: Vec<_> = agents.agent_irs.iter().collect();
        irs.sort_unstable_by_key(|(id, _)| *id);
        for (id, ir) in irs {
            let Some(models) = &ir.models else { continue };
            let main = (models.provider.is_some() || models.model.is_some()).then(|| {
                (
                    models.provider.clone(),
                    models.model.clone().unwrap_or_default(),
                )
            });
            let fallbacks = models
                .fallbacks
                .iter()
                .map(|fallback| (Some(fallback.provider.clone()), fallback.model.clone()));
            for (provider, model) in main.into_iter().chain(fallbacks) {
                self.external.push(ExternalUse {
                    usage: ModelUse::Agent(id.clone()),
                    place: format!("agent '{id}' models"),
                    layer: None,
                    provider,
                    model,
                });
            }
        }
    }

    /// Aktives Modell und UIA-Auswahl der laufenden Sitzung.
    fn session(&mut self, ctx: &OpContext) {
        let Some(controller) = ctx.service::<SharedSessionController>() else {
            return;
        };
        let snapshot = controller.snapshot();
        for (place, provider, model) in [
            (
                "session active_model",
                snapshot.active_provider,
                snapshot.active_model,
            ),
            (
                "session uia_selection",
                snapshot.uia_selection.provider,
                snapshot.uia_selection.model,
            ),
        ] {
            if provider.is_none() && model.is_none() {
                continue;
            }
            self.external.push(ExternalUse {
                usage: ModelUse::LiveSession,
                place: place.to_owned(),
                layer: None,
                provider,
                model: model.unwrap_or_default(),
            });
        }
    }

    /// Alle Verwendungen in `config`; `profile` ist der Text der `config.toml`
    /// des Profils, der zu `config` gehört.
    ///
    /// # Errors
    /// [`OpError::Execution`], wenn sich die Ebenen nicht zuordnen lassen.
    pub(super) fn all(
        &self,
        state: &State,
        config: &ResolvedConfig,
        profile: &str,
    ) -> Result<Vec<ModelUsage>, OpError> {
        let mut uses = harw_config::all_uses(config, &self.external);
        annotate(state, &mut uses, profile)?;
        Ok(uses)
    }

    /// Verwendungen des Anbieters `name`.
    pub(super) fn of_provider(&self, state: &State, name: &str) -> Result<ProviderUses, OpError> {
        let mut uses = harw_config::provider_uses(&state.config, &self.external, name);
        annotate(state, &mut uses, state.profile_text())?;
        let (implied, stored) = uses.into_iter().partition(|usage| usage.implied);
        Ok(ProviderUses {
            stored,
            implied,
            unreadable: self.unreadable.clone(),
        })
    }
}

fn annotate(state: &State, uses: &mut [ModelUsage], profile: &str) -> Result<(), OpError> {
    harw_config::annotate_layers(uses, &state.role_layers(profile)).map_err(|_| {
        OpError::Execution(
            "Die Ebenen der Modellrollen sind nicht lesbar; nichts geändert".to_owned(),
        )
    })
}

/// Gespeicherte Verwendungen von `target`.
pub(super) fn stored(uses: &[ModelUsage], target: &ModelRef) -> Vec<ModelUsage> {
    select(uses, target, false)
}

/// Nur abgeleitete Verwendungen von `target`.
pub(super) fn implied(uses: &[ModelUsage], target: &ModelRef) -> Vec<ModelUsage> {
    select(uses, target, true)
}

fn select(uses: &[ModelUsage], target: &ModelRef, implied: bool) -> Vec<ModelUsage> {
    uses.iter()
        .filter(|usage| usage.implied == implied && usage.targets.contains(target))
        .cloned()
        .collect()
}
