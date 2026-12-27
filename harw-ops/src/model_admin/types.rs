//! Änderungen, Vorschau und Gründe der Modellverwaltung.
//!
//! Die Typen von `harw-config` sind nicht serialisierbar; die JSON-Fassungen
//! ([`ChangePlan::to_json`], [`Blocked::to_json`]) sind deshalb von Hand
//! geschrieben. Sie nennen Schlüssel, Namen und Pfade, nie Dateiinhalte.

use std::collections::BTreeSet;
use std::path::PathBuf;

use harw_config::{
    ModelField, ModelRef, ModelUsage, PresetProblem, PresetProblemKind, RoleEffect, RoleModelRow,
    RoleOrigin, UseLayer,
};
use harw_provider_http::discovery::DiscoveredModel;
use harw_types::ReasoningEffort;
use serde_json::{Value, json};

/// Eigene Werte eines Modells; `None` heißt „nicht ändern“.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct OwnValues {
    pub name: Option<String>,
    /// Ersetzt die Aliase der Modelldatei.
    pub aliases: Option<Vec<String>>,
    pub context_window: Option<u64>,
    pub max_tokens: Option<u64>,
    pub image_input: Option<bool>,
    pub tool_calling: Option<bool>,
    pub reasoning: Option<bool>,
    pub default_reasoning_effort: Option<ReasoningEffort>,
}

/// Listenregel eines Anbieters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VisibilityRule {
    All,
    Only(Vec<String>),
    Except(Vec<String>),
}

/// Ob die Antwort des Anbieters alle seine Modelle nennt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanCoverage {
    Complete,
    /// Der Anbieter oder der Aufrufer hat gefiltert: ein fehlendes Modell sagt
    /// dann nichts aus.
    Filtered,
}

/// Eine gewünschte Änderung.
#[derive(Debug, Clone, PartialEq)]
pub enum ModelChange {
    Add {
        target: ModelRef,
        values: OwnValues,
    },
    Edit {
        target: ModelRef,
        values: OwnValues,
        /// Eigene Werte, die wegfallen sollen.
        reset: BTreeSet<ModelField>,
    },
    Remove {
        target: ModelRef,
        /// Tritt in den Rollen des Profils an die Stelle des Modells.
        replacement: Option<ModelRef>,
    },
    Show {
        provider: String,
        models: Vec<String>,
    },
    Hide {
        provider: String,
        models: Vec<String>,
        replacement: Option<ModelRef>,
    },
    /// Leere Liste: alle neuen Modelle des Anbieters.
    MarkSeen {
        provider: String,
        models: Vec<String>,
    },
    SetRule {
        provider: String,
        rule: VisibilityRule,
    },
    Favorite {
        target: ModelRef,
        on: bool,
    },
    Move {
        target: ModelRef,
        /// Ab 0, innerhalb der Gruppe des Modells (Favoriten oder der Rest);
        /// zu große Werte meinen das Ende.
        position: usize,
    },
    SetTestModel {
        target: ModelRef,
    },
    Scan {
        provider: String,
        /// Die ungefilterte Antwort des Anbieters.
        reported: Vec<DiscoveredModel>,
        coverage: ScanCoverage,
        /// Nur kostenlose Modelle neu aufnehmen. Wirkt sonst auf nichts.
        free_only: bool,
        /// Nicht mehr gemeldete, unbenutzte Modelle entfernen.
        prune: bool,
    },
    SavePreset {
        name: String,
        label: Option<String>,
    },
    UsePreset {
        name: String,
    },
    DeletePreset {
        name: String,
    },
}

/// Was mit einer Datei geschieht.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepAction {
    Create,
    Change,
    Delete,
    /// Nur genannt; die Datei wird nie angefasst.
    Keep,
}

impl StepAction {
    /// Stabiler Schlüssel für JSON.
    #[must_use]
    pub fn key(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Change => "change",
            Self::Delete => "delete",
            Self::Keep => "keep",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Create => "anlegen",
            Self::Change => "ändern",
            Self::Delete => "löschen",
            Self::Keep => "bleibt unverändert",
        }
    }
}

/// Ein Schritt der Vorschau: genau eine Datei.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanStep {
    pub path: PathBuf,
    pub action: StepAction,
    pub details: Vec<String>,
}

/// Grund, aus dem eine Änderung nicht angewendet wird. Keiner lässt sich
/// übergehen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Blocked {
    /// Eine gespeicherte Stelle benutzt das Modell.
    Used(ModelUsage),
    /// Der letzte Eintrag der Zulassungsliste: eine leere Liste hieße „alles
    /// erlaubt“.
    LastAllowed,
    /// Festgelegt außerhalb des aktiven Profils und hier nicht änderbar.
    HomeLayer {
        path: Option<PathBuf>,
    },
    NotLoggedIn(String),
    /// Eine Quelle ist nicht lesbar oder fehlt; genannt sind Art oder Pfad.
    Unreadable(String),
    Retired {
        target: ModelRef,
        replacements: Vec<String>,
    },
    Preset(PresetProblem),
    /// Das Ersatzmodell ist nicht nutzbar.
    Replacement(String),
}

impl Blocked {
    /// Verständlicher Satz ohne Dateiinhalt.
    #[must_use]
    pub fn text(&self) -> String {
        match self {
            Self::Used(usage) => format!("Wird benutzt: {}", usage_text(usage)),
            Self::LastAllowed => "Letztes Modell der Zulassungsliste; eine leere Liste würde \
                                  alle Modelle erlauben"
                .to_owned(),
            Self::HomeLayer { path: Some(path) } => format!(
                "Außerhalb des aktiven Profils festgelegt und hier nicht änderbar: '{}'",
                path.display()
            ),
            Self::HomeLayer { path: None } => {
                "Außerhalb des aktiven Profils festgelegt und hier nicht änderbar".to_owned()
            }
            Self::NotLoggedIn(provider) => {
                format!("Anbieter '{provider}' ist nicht angemeldet")
            }
            Self::Unreadable(source) => {
                format!("Nicht lesbar oder nicht verfügbar: {source}")
            }
            Self::Retired {
                target,
                replacements,
            } => {
                let mut text = format!("Modell '{}' ist abgeschaltet", model_text(target));
                if !replacements.is_empty() {
                    text.push_str(&format!(
                        "; Ersatz laut Anbieter: {}",
                        replacements.join(", ")
                    ));
                }
                text
            }
            Self::Preset(problem) => problem_text(problem),
            Self::Replacement(reason) => format!("Ersatzmodell nicht nutzbar: {reason}"),
        }
    }

    /// Strukturierte Fassung für Aufrufer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        let mut value = match self {
            Self::Used(usage) => json!({ "reason": "used", "use": usage_json(usage) }),
            Self::LastAllowed => json!({ "reason": "last_allowed" }),
            Self::HomeLayer { path } => json!({ "reason": "home_layer", "path": path }),
            Self::NotLoggedIn(provider) => {
                json!({ "reason": "not_logged_in", "provider": provider })
            }
            Self::Unreadable(source) => json!({ "reason": "unreadable", "source": source }),
            Self::Retired {
                target,
                replacements,
            } => json!({
                "reason": "retired",
                "model": model_json(target),
                "replacements": replacements,
            }),
            Self::Preset(problem) => json!({
                "reason": "preset",
                "key": problem.key,
                "origin": origin_key(problem.origin),
                "provider": problem.provider,
                "model": problem.model,
                "problem": problem_key(problem.kind),
            }),
            Self::Replacement(reason) => json!({ "reason": "replacement", "detail": reason }),
        };
        value["text"] = json!(self.text());
        value
    }
}

/// Ein geänderter Wert einer Modelldatei nach einem Scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanUpdate {
    pub id: String,
    /// Feld der Modelldatei.
    pub field: &'static str,
    /// `None`: bisher unbekannt.
    pub before: Option<String>,
    pub after: String,
}

/// Ergebnis eines Scans. Alle Listen nennen Modell-IDs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScanReport {
    pub added: Vec<String>,
    pub updated: Vec<ScanUpdate>,
    /// Nicht mehr gemeldet. Nur bei vollständiger Antwort gefüllt.
    pub missing: Vec<String>,
    pub pruned: Vec<String>,
    /// Nicht mehr gemeldet, aber behalten; ohne Verwendungen, wenn sich die
    /// Verwendungen nicht vollständig lesen ließen.
    pub kept_in_use: Vec<(String, Vec<ModelUsage>)>,
    /// Gemeldet, aber früher von Hand entfernt.
    pub removed_still_reported: Vec<String>,
    /// Vorschläge aus dem eingebauten Katalog bei leerer Antwort.
    pub suggested: Vec<String>,
    /// ID und Grund.
    pub skipped: Vec<(String, String)>,
}

impl ScanReport {
    fn to_json(&self) -> Value {
        json!({
            "added": self.added,
            "updated": self.updated.iter().map(|update| json!({
                "id": update.id,
                "field": update.field,
                "before": update.before,
                "after": update.after,
            })).collect::<Vec<_>>(),
            "missing": self.missing,
            "pruned": self.pruned,
            "kept_in_use": self.kept_in_use.iter().map(|(id, uses)| json!({
                "id": id,
                "uses": uses.iter().map(usage_json).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "removed_still_reported": self.removed_still_reported,
            "suggested": self.suggested,
            "skipped": self.skipped.iter().map(|(id, reason)| json!({
                "id": id,
                "reason": reason,
            })).collect::<Vec<_>>(),
        })
    }
}

/// Vollständige Vorschau einer Änderung.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangePlan {
    pub change: ModelChange,
    pub steps: Vec<PlanStep>,
    /// Nicht leer: [`super::apply`] lehnt ab.
    pub blocked_by: Vec<Blocked>,
    /// Vom Programm nur abgeleitete Verwendungen. Sie verhindern nichts.
    pub implied_uses: Vec<ModelUsage>,
    pub warnings: Vec<String>,
    /// Rollen vorher und nachher. [`RoleOrigin::Preset`] heißt hier: ein Wert,
    /// den diese Änderung ins Profil schreibt.
    pub effects: Vec<RoleEffect>,
    /// `config.toml`-Schlüssel, die das aktuelle Projekt überdeckt.
    pub overridden_by_project: Vec<String>,
    /// Was eine Zusammenstellung nicht umschaltet.
    pub not_switched: Vec<ModelUsage>,
    pub scan: Option<ScanReport>,
    /// Bindet das Anwenden an genau diesen Stand.
    pub digest: String,
}

impl ChangePlan {
    /// `true`, wenn keine Datei geändert würde.
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        self.steps
            .iter()
            .all(|step| step.action == StepAction::Keep)
    }

    /// Strukturierte Fassung für Aufrufer.
    #[must_use]
    pub fn to_json(&self) -> Value {
        json!({
            "steps": self.steps.iter().map(|step| json!({
                "path": step.path,
                "action": step.action.key(),
                "details": step.details,
            })).collect::<Vec<_>>(),
            "blocked_by": self.blocked_by.iter().map(Blocked::to_json).collect::<Vec<_>>(),
            "implied_uses": self.implied_uses.iter().map(usage_json).collect::<Vec<_>>(),
            "warnings": self.warnings,
            "effects": self.effects.iter().map(|effect| self.effect_json(effect)).collect::<Vec<_>>(),
            "overridden_by_project": self.overridden_by_project,
            "not_switched": self.not_switched.iter().map(usage_json).collect::<Vec<_>>(),
            "scan": self.scan.as_ref().map(ScanReport::to_json),
            "digest": self.digest,
        })
    }

    /// Mehrzeilige Vorschau.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut lines = Vec::new();
        for step in &self.steps {
            lines.push(format!("{}: {}", step.path.display(), step.action.label()));
            lines.extend(step.details.iter().map(|detail| format!("  - {detail}")));
        }
        if self.is_unchanged() {
            lines.push("Keine Datei wird geändert.".to_owned());
        }
        for effect in &self.effects {
            lines.push(format!(
                "Rolle {}: {} -> {}",
                effect.worker.unwrap_or_else(|| effect.after.role.key()),
                row_text(&effect.before),
                row_text(&effect.after),
            ));
        }
        if !self.overridden_by_project.is_empty() {
            lines.push(format!(
                "Vom aktuellen Projekt überdeckt: {}",
                self.overridden_by_project.join(", ")
            ));
        }
        for usage in &self.not_switched {
            lines.push(format!("Wird nicht umgeschaltet: {}", usage_text(usage)));
        }
        for usage in &self.implied_uses {
            lines.push(format!("Nur abgeleitete Verwendung: {}", usage_text(usage)));
        }
        lines.extend(
            self.warnings
                .iter()
                .map(|warning| format!("Hinweis: {warning}")),
        );
        lines.extend(
            self.blocked_by
                .iter()
                .map(|blocked| format!("Verhindert: {}", blocked.text())),
        );
        lines.join("\n")
    }

    fn effect_json(&self, effect: &RoleEffect) -> Value {
        let origin = match (effect.origin, &self.change) {
            (RoleOrigin::Preset, ModelChange::UsePreset { .. }) => "preset",
            (RoleOrigin::Preset, _) => "profile",
            (origin, _) => origin_key(origin),
        };
        json!({
            "role": effect.worker.unwrap_or_else(|| effect.after.role.key()),
            "before": row_json(&effect.before),
            "after": row_json(&effect.after),
            "origin": origin,
        })
    }
}

/// Verwendungen eines Anbieters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderUses {
    pub stored: Vec<ModelUsage>,
    /// Nur abgeleitet; verhindert nichts.
    pub implied: Vec<ModelUsage>,
    /// Quellen, die nicht vollständig lesbar waren.
    pub unreadable: Vec<String>,
}

impl ProviderUses {
    /// `true`, wenn der Anbieter nicht entfernt werden darf. Eine nicht
    /// lesbare Quelle zählt wie eine Verwendung.
    #[must_use]
    pub fn blocks(&self) -> bool {
        !self.stored.is_empty() || !self.unreadable.is_empty()
    }
}

pub(super) fn model_text(target: &ModelRef) -> String {
    format!("{}/{}", target.provider, target.id)
}

pub(super) fn model_json(target: &ModelRef) -> Value {
    json!({ "provider": target.provider, "id": target.id })
}

pub(super) fn usage_text(usage: &ModelUsage) -> String {
    let layer = match usage.layer {
        Some(UseLayer::Home) => ", Home",
        Some(UseLayer::Profile) => ", Profil",
        Some(UseLayer::Project) => ", Projekt",
        None => "",
    };
    format!("{} ({}{layer})", usage.usage.name(), usage.place)
}

/// Eine Verwendung als JSON; auch für [`ProviderUses`].
#[must_use]
pub fn usage_json(usage: &ModelUsage) -> Value {
    json!({
        "kind": usage.usage.kind(),
        "name": usage.usage.name(),
        "place": usage.place,
        "layer": usage.layer.map(|layer| match layer {
            UseLayer::Home => "home",
            UseLayer::Profile => "profile",
            UseLayer::Project => "project",
        }),
        "implied": usage.implied,
    })
}

fn row_text(row: &RoleModelRow) -> String {
    let model = row.model.as_deref().unwrap_or("nicht gesetzt");
    let effort = row
        .reasoning_effort
        .as_deref()
        .map(|effort| format!(" [{effort}]"))
        .unwrap_or_default();
    match &row.provider {
        Some(provider) => format!("{provider}/{model}{effort}"),
        None => format!("{model}{effort}"),
    }
}

fn row_json(row: &RoleModelRow) -> Value {
    json!({
        "provider": row.provider,
        "model": row.model,
        "source": row.source.label(),
        "reasoning_effort": row.reasoning_effort,
    })
}

fn origin_key(origin: RoleOrigin) -> &'static str {
    match origin {
        RoleOrigin::Preset => "preset",
        RoleOrigin::Home => "home",
        RoleOrigin::Project => "project",
        RoleOrigin::Default => "default",
    }
}

fn problem_key(kind: PresetProblemKind) -> &'static str {
    match kind {
        PresetProblemKind::ProviderMissing => "provider_missing",
        PresetProblemKind::ProviderDisabled => "provider_disabled",
        PresetProblemKind::ProviderNotLoggedIn => "provider_not_logged_in",
        PresetProblemKind::ModelMissing => "model_missing",
        PresetProblemKind::ModelAmbiguous => "model_ambiguous",
    }
}

pub(super) fn problem_text(problem: &PresetProblem) -> String {
    let reason = match problem.kind {
        PresetProblemKind::ProviderMissing => "der Anbieter fehlt",
        PresetProblemKind::ProviderDisabled => "der Anbieter ist ausgeschaltet",
        PresetProblemKind::ProviderNotLoggedIn => "der Anbieter ist nicht angemeldet",
        PresetProblemKind::ModelMissing => "das Modell fehlt",
        PresetProblemKind::ModelAmbiguous => "mehrere Anbieter bieten das Modell an",
    };
    let inherited = match problem.origin {
        RoleOrigin::Home => " (aus Home)",
        RoleOrigin::Preset | RoleOrigin::Project | RoleOrigin::Default => "",
    };
    let named: Vec<&str> = [problem.provider.as_deref(), problem.model.as_deref()]
        .into_iter()
        .flatten()
        .collect();
    format!(
        "'{}'{inherited}: {reason} [{}]",
        problem.key,
        named.join("/")
    )
}
