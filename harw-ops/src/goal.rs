//! `/goal` — Ziel-Operation über `harw-plan`.
//!
//! # Verantwortungsbereich
//! Exponiert den in [`OpContext`] registrierten `GoalStore` als `/goal`-Command
//! (`channel_parity`) und als Modell-Tool. Ein Goal beschreibt den **gewünschten
//! Endzustand** — was am Ende wahr sein muss — und überlebt Plan-Revisionen,
//! Context-Compacts und Modellwechsel (philosophy.md §5). Der Plan ist nur die
//! aktuell gewählte Strategie.
//!
//! # `evidence`, `achieve` und `abandon` sind Command-only
//! Ein Modell darf ein Ziel schärfen, Kriterien ergänzen und es gegen den Plan
//! bewerten. Es darf ein Ziel **nicht** für erreicht oder für aufgegeben
//! erklären. Diese Grenze wird hier **zweifach und unabhängig** gezogen — das
//! ist Absicht, nicht Redundanz:
//!
//! 1. **Flächen-Grenze (in diesem Modul).** Kommt der Aufruf über die
//!    Modell-Tool- oder Agent-Tool-Fläche ([`CallSurface::Model`]) und lautet
//!    die Aktion `evidence`, `achieve` oder `abandon`, endet die Operation vor jedem
//!    Store-Zugriff mit [`OpError::NotAvailable`]. Der Store sieht die Aktion
//!    nie.
//! 2. **Akteur-Grenze (in `harw-plan`).** Selbst wenn Grenze 1 umgangen würde,
//!    prüft `harw_plan::goal::validate_goal_action` das `actor`-Präfix und
//!    weist jeden Akteur mit `"model:"` mit `PlanError::ActorNotAuthorized`
//!    zurück. Das Präfix stammt aus derselben Fläche
//!    ([`crate::plan::require_actor`]), wird aber in einer anderen Crate, an einer
//!    anderen Stelle und mit einem anderen Mechanismus geprüft.
//!
//! Bewusst **nicht** gewählt wurde der bequeme Weg, die Modell-Tool-Fläche
//! einfach wegzulassen: `show`, `check`, `refine`, `criteria`, `invariant`,
//! `constraint`, `question` und `bind` sind genau die Operationen, die ein
//! Modell braucht, um überhaupt zielgerichtet zu arbeiten. Eine Fläche
//! wegzunehmen, um eine einzelne Aktion zu schützen, würde das Werkzeug
//! entwerten statt es zu sichern.
//!
//! # Priorität, Frist und Abhängigkeiten: nur per Command
//! `goal constraint` nimmt auf der Command-Fläche zusätzlich
//! `priority <low|normal|high|none>`, `due <RFC3339|none>` und
//! `goal <goal-id|none>` an. `none` entfernt die Angabe, `goal` ergänzt je eine
//! ID. Ein Modell erhält dafür [`OpError::NotAvailable`]. Die Freitext-Arten,
//! auch `time` und `dependency`, setzen keine dieser Angaben, und keine Angabe
//! startet, blockiert oder beendet etwas.
//!
//! # Warum `NotAvailable` und nicht `PermissionDenied`
//! [`harw_operations::OpError`] hat genau drei Varianten: `InvalidArguments`,
//! `Execution`, `NotAvailable`. Eine `PermissionDenied`-Variante existiert
//! nicht. Die Doku von `NotAvailable` nennt „unzureichende Berechtigungen"
//! ausdrücklich als ihren Anwendungsfall — sie ist damit die passende
//! vorhandene Variante, nicht ein Notbehelf. Die Begründung im Text macht
//! unmissverständlich, dass es sich um eine Autoritätsgrenze handelt.
//!
//! # Approval-Politik
//! Wie bei [`crate::plan`]: deklariert ist `model_tool(approval = "always")`,
//! weil `map_approval` in `harw-macros/src/operation.rs` nur `"none"` und
//! `"always"` kennt. Gewollt wäre
//! [`harw_operations::ApprovalPolicy::RequireForScope`] — `show` und `check`
//! sind reine Lesezugriffe. Die nötige Makro-Erweiterung ist im Modulkopf von
//! [`crate::plan`] beschrieben.
//!
//! # Schlüsseltypen
//! - [`GoalArgs`] — Subcommand-Enum für beide Flächen.
//! - [`GoalCall`] — Hülle aus [`CallSurface`] + [`GoalArgs`]; wie in
//!   [`crate::plan`] leitet sie die Aufruf-Fläche aus dem Parse-Pfad des
//!   `#[operation]`-Makros ab.
//! - `GoalOperation` — vom `#[operation]`-Makro erzeugt.
//!
//! # Nebenläufigkeit
//! `GoalOperation` ist ein Unit-Struct ohne inneren Zustand (`Send + Sync`);
//! die Serialisierung liegt beim `GoalStore`.
//!
//! # Fehler
//! - [`OpError::NotAvailable`] — kein Goal-Store, Werkzeug deaktiviert, oder
//!   ein Modell versucht `achieve`/`abandon` oder will Priorität, Frist oder
//!   Abhängigkeiten setzen.
//! - [`OpError::InvalidArguments`] — Argumentgrammatik verletzt, noch kein Ziel
//!   gesetzt, unbekannte Constraint-Art, ungültige Priorität, Frist oder
//!   Abhängigkeit.
//! - [`OpError::Execution`] — `harw-plan` lehnt die Mutation ab.

use harw_macros::operation;
use harw_operations::require_service;
use harw_operations::{OpContext, OpError, OpOutput};
use harw_plan::PlanStore;
use harw_plan::error::PlanError;
use harw_plan::goal::{
    Constraint, ConstraintKind, Goal, GoalAction, GoalId, GoalPatch, GoalPriority, GoalReport,
    GoalStatus, GoalStore, Invariant, evaluate_goal_with_evidence,
};
use harw_plan::ids::RevisionId;
use harw_plan::tenant_scope::{FOREIGN_GOAL_SET_ACTION, ScopedGoalStore, ScopedPlanStore};
use harw_plan::types::{Criterion, EvidenceKind, EvidenceRef, Plan, VerificationStep};
use harw_plan_bridge::OpContextPlanExt;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::plan::CallSurface;

// ── Argumente ────────────────────────────────────────────────────────────────

/// Subcommands der `/goal`-Operation.
///
/// # Beschreibung
/// Ein Enum für beide Flächen — `#[raw(subcommand)]` für die Command-Zeile,
/// `#[serde(tag = "action")]` für die Modell-Tool-Fläche,
/// [`harw_macros::OpArgs`] für das JSON-Schema. Jedes Feld trägt
/// `#[serde(default)]`, damit die Tool-Fläche Optionales weglassen darf.
///
/// # Spec-Referenz
/// AP W4-09; `harw_plan::goal` (Goal ≠ Plan, philosophy.md §5).
#[derive(Debug, Default, serde::Deserialize, harw_macros::FromRawArgs, harw_macros::OpArgs)]
#[raw(subcommand)]
#[serde(tag = "action", rename_all = "kebab-case")]
pub enum GoalArgs {
    /// `goal set <goal-id> <statement…>` — legt das Ziel an.
    Set {
        /// Bezeichner des Ziels.
        #[serde(default)]
        #[raw(nth = 0)]
        id: Option<String>,
        /// Was am Ende wahr sein muss.
        #[serde(default)]
        #[raw(join_from = 1)]
        statement: Option<String>,
    },
    /// `goal show` — Statement, Kriterien, Status, Coverage.
    #[default]
    #[raw(default_subcommand)]
    Show,
    /// `goal refine <statement…>` — Formulierung schärfen (Kriterien bleiben unberührt).
    Refine {
        /// Neue Formulierung des Ziel-Statements.
        #[serde(default)]
        #[raw(join_from = 0)]
        statement: Option<String>,
    },
    /// `goal criteria <beschreibung…>` — Akzeptanzkriterium ergänzen.
    Criteria {
        /// Beschreibung des Akzeptanzkriteriums.
        #[serde(default)]
        #[raw(join_from = 0)]
        description: Option<String>,
    },
    /// `goal invariant <beschreibung…>` — Invariante ergänzen.
    Invariant {
        /// Beschreibung der Invariante.
        #[serde(default)]
        #[raw(join_from = 0)]
        description: Option<String>,
    },
    /// `goal constraint <art> <beschreibung…>` — Rahmenbedingung ergänzen.
    Constraint {
        /// Art: budget, scope, policy, time, dependency.
        #[serde(default)]
        #[raw(nth = 0)]
        kind: Option<String>,
        /// Beschreibung der Rahmenbedingung.
        #[serde(default)]
        #[raw(join_from = 1)]
        description: Option<String>,
    },
    /// `goal question <text…>` — offene Frage vermerken.
    Question {
        /// Die offene Frage.
        #[serde(default)]
        #[raw(join_from = 0)]
        text: Option<String>,
    },
    /// Nur Command. Manueller Beleg für eine konkrete Zielrevision.
    #[serde(skip_deserializing)]
    Evidence {
        #[raw(nth = 0)]
        id: Option<String>,
        #[raw(nth = 1)]
        revision: Option<String>,
        #[raw(nth = 2)]
        target: Option<String>,
        #[raw(nth = 3)]
        selector: Option<String>,
        #[raw(join_from = 4)]
        proof: Option<String>,
    },
    /// `goal check` — Bewertung gegen den gebundenen Plan.
    Check,
    /// `goal bind <plan-id>` — Plan binden.
    Bind {
        /// Bezeichner des zu bindenden Plans.
        #[serde(default)]
        #[raw(nth = 0)]
        plan_id: Option<String>,
    },
    /// `goal achieve <begründung…>` — nur per Command, nie durch das Modell.
    Achieve {
        /// Begründung, warum das Ziel erreicht ist.
        #[serde(default)]
        #[raw(join_from = 0)]
        reason: Option<String>,
    },
    /// `goal abandon <begründung…>` — nur per Command.
    Abandon {
        /// Begründung, warum das Ziel aufgegeben wird.
        #[serde(default)]
        #[raw(join_from = 0)]
        reason: Option<String>,
    },
}

impl GoalArgs {
    /// `true`, wenn diese Aktion einem menschlichen Akteur vorbehalten ist.
    ///
    /// # Beschreibung
    /// Manuelle Belege und terminale Entscheidungen benötigen einen Menschen.
    #[must_use]
    pub fn is_human_only(&self) -> bool {
        matches!(self, Self::Evidence { .. } | Self::Achieve { .. } | Self::Abandon { .. })
    }

    /// Der kanonische Subcommand-Name (identisch zum `action`-Tag der JSON-Fläche).
    #[must_use]
    pub fn action_name(&self) -> &'static str {
        match self {
            Self::Set { .. } => "set",
            Self::Show => "show",
            Self::Refine { .. } => "refine",
            Self::Criteria { .. } => "criteria",
            Self::Invariant { .. } => "invariant",
            Self::Constraint { .. } => "constraint",
            Self::Question { .. } => "question",
            Self::Evidence { .. } => "evidence",
            Self::Check => "check",
            Self::Bind { .. } => "bind",
            Self::Achieve { .. } => "achieve",
            Self::Abandon { .. } => "abandon",
        }
    }
}

/// Argumenttyp der `/goal`-Operation: Subcommand **plus** Aufruf-Fläche.
///
/// # Beschreibung
/// Identisches Muster wie [`crate::plan::PlanCall`] — die Fläche wird aus dem
/// Parse-Pfad des `#[operation]`-Makros abgeleitet:
/// `FromRawArgs` ⇒ [`CallSurface::Command`], `Deserialize`/`Default` ⇒
/// [`CallSurface::Model`]. Hier ist das keine Bequemlichkeit, sondern die
/// Grundlage der ersten Autoritätsgrenze (siehe Modulkopf).
#[derive(Debug, serde::Deserialize)]
#[serde(from = "GoalArgs")]
pub struct GoalCall {
    /// Fläche, über die der Aufruf kam.
    pub surface: CallSurface,
    /// Der gewählte Subcommand mit seinen Argumenten.
    pub args: GoalArgs,
}

impl GoalCall {
    /// Baut einen Aufruf der Command-Fläche (menschlicher Akteur).
    #[must_use]
    pub fn from_command(args: GoalArgs) -> Self {
        Self {
            surface: CallSurface::Command,
            args,
        }
    }

    /// Baut einen Aufruf der Modell-Tool-Fläche (Modell-Akteur).
    #[must_use]
    pub fn from_model(args: GoalArgs) -> Self {
        Self {
            surface: CallSurface::Model,
            args,
        }
    }
}

impl From<GoalArgs> for GoalCall {
    /// Serde-Pfad: erreicht nur aus `OpInvocation::ModelTool`/`AgentTool`.
    fn from(args: GoalArgs) -> Self {
        Self::from_model(args)
    }
}

impl Default for GoalCall {
    /// Default-Pfad: das Makro ruft `Default::default()` ausschließlich für die
    /// Tool-Flächen mit `Null`-Argumenten auf.
    fn default() -> Self {
        Self::from_model(GoalArgs::default())
    }
}

impl harw_operations::FromRawArgs for GoalCall {
    /// Command-Pfad: das Makro ruft `from_raw_args` **nur** für
    /// `OpInvocation::Command` auf — auch bei leerem Token-Slice.
    fn from_raw_args(tokens: &[String]) -> Result<Self, OpError> {
        Ok(Self::from_command(
            <GoalArgs as harw_operations::FromRawArgs>::from_raw_args(tokens)?,
        ))
    }
}

impl harw_operations::OpArgsSchema for GoalCall {
    /// Reicht das von [`GoalArgs`] abgeleitete Subcommand-Schema durch.
    fn json_schema() -> harw_tools::JsonSchema {
        // OpArgs reflects every Rust variant, including command-only ones.
        // Keep the evidence command and its payload off the model surface.
        let mut schema = <GoalArgs as harw_operations::OpArgsSchema>::json_schema();
        if let Some(properties) = &mut schema.properties {
            for field in ["revision", "target", "selector", "proof"] {
                properties.remove(field);
            }
            if let Some(action) = properties.get_mut("action") {
                action.description = None;
                if let Some(values) = &mut action.enum_values {
                    values.retain(|value| value.as_str() != Some("evidence"));
                }
            }
        }
        if let Some(description) = &mut schema.description {
            *description = description.lines()
                .filter(|line| !line.contains("`evidence`"))
                .collect::<Vec<_>>().join("\n");
        }
        schema
    }
}

// ── Operation ────────────────────────────────────────────────────────────────

/// Führt einen `/goal`-Subcommand gegen den registrierten Goal-Store aus.
///
/// # Beschreibung
/// Reihenfolge (fail-closed):
/// 1. [`OpContextPlanExt::plan_config`] + [`harw_plan::PlanToolConfig::require_enabled`] —
///    `[tools.plan]` regiert die gesamte Planungsfläche; Plan- und Goal-Store
///    werden von `harw_plan_bridge::register_plan_services` als ein Bündel
///    eingetragen.
/// 2. **Flächen-Grenze**: `achieve`/`abandon` über eine Modell-Fläche enden
///    hier — vor jedem Store-Zugriff.
/// 3. [`OpContextPlanExt::goal_store`] — ohne Store keine Aktion.
///
/// # Argumente
/// - `ctx` (`&OpContext`): Ausführungskontext; liefert Session-Identität und
///   die Plan-Dienste.
/// - `call` (`GoalCall`): Subcommand plus Aufruf-Fläche.
///
/// # Rückgabe
/// `Ok(OpOutput::from(text))` mit kompaktem, für ein Modell lesbarem Text.
///
/// # Fehler
/// - [`OpError::NotAvailable`]: kein Goal-Store, Werkzeug deaktiviert, oder ein
///   Modell versucht `achieve`/`abandon`.
/// - [`OpError::InvalidArguments`]: fehlende Argumente, kein Ziel gesetzt.
/// - [`OpError::Execution`]: `harw-plan` lehnt die Mutation ab (z. B. weil der
///   Statusübergang nicht in der Goal-Status-Matrix steht).
///
/// # Nebenläufigkeit
/// Zustandslos; die Serialisierung liegt beim `GoalStore`.
///
/// # Beispiel
/// ```rust,no_run
/// // Aufruf erfolgt über `Operation::run` — direkte Nutzung nur im Test.
/// ```
#[operation(
    name = "goal",
    summary = "Ziel verwalten: setzen, schärfen, Kriterien und Invarianten ergänzen, gegen den Plan bewerten.",
    domain = "execution",
    permission = "operator",
    command(
        path = "/goal",
        visibility = "channel_parity",
        busy_subcommands = "-=immediate, show=immediate, check=immediate"
    ),
    model_tool(approval = "always"),
    // Web-Fläche übernimmt dieselbe Achse wie das ModelTool: aus demselben
    // Grund wie `/plan` (siehe dortiger Kommentar) — gemischte Lese-/
    // Schreib-Sub-Kommandos über einen Aufrufpfad, `approval = "always"`
    // behandelt jeden Aufruf konservativ als bestätigungspflichtig.
    web(path = "/api/goal", method = "post", approval = "always")
)]
async fn goal(ctx: &OpContext, call: GoalCall) -> Result<OpOutput, OpError> {
    let config = require_service!(ctx.plan_config(), "Goal-Store");
    config.require_enabled().map_err(|error| {
        OpError::NotAvailable(format!(
            "Ziel-Werkzeug ist nicht nutzbar ({error}); aktiviere es über `[tools.plan] enabled = true`"
        ))
    })?;

    // ── Erste Autoritätsgrenze: die Aufruf-Fläche ───────────────────────────
    // Vor jedem Store-Zugriff, damit ein Modell nicht einmal einen Versuch in
    // der Goal-History hinterlässt.
    if call.surface.is_model() && call.args.is_human_only() {
        return Err(OpError::NotAvailable(format!(
            "`goal {}` ist der Command-Fläche vorbehalten: nur ein menschlicher Akteur darf ein \
             Ziel für erreicht oder für aufgegeben erklären. Ein Modell schlägt vor, die Runtime \
             entscheidet. Nutze `goal check`, um den Belegstand zu berichten.",
            call.args.action_name()
        )));
    }

    let store_handle = require_service!(ctx.goal_store(), "Goal-Store");
    // H12: jeder Zugriff sieht nur Ziele des eigenen Mandanten-Scopes; ein
    // fremdes Ziel verhält sich wie „kein Ziel“ (siehe `harw_plan::tenant_scope`).
    let scoped = ScopedGoalStore::new(store_handle.as_ref(), ctx.tenant().cloned());
    let store: &dyn GoalStore = &scoped;
    let actor = crate::plan::require_actor(ctx, call.surface)?;

    let text = match call.args {
        GoalArgs::Show => render_show(store, ctx)?,
        GoalArgs::Check => render_check(store, ctx)?,

        GoalArgs::Set { id, statement } => {
            let usage = "goal set <goal-id> <statement…>";
            let id = require_arg(id, usage)?;
            let statement = require_arg(statement, usage)?;
            let (expected, note) = guard_replacement(store, &id, &actor)?;
            let event = apply_at(
                store,
                expected,
                GoalAction::Set {
                    goal: new_goal(&id, statement, ctx),
                },
                &actor,
            )?;
            format!("Ziel '{id}' gesetzt (Revision {event}).{note}")
        }

        GoalArgs::Refine { statement } => {
            let statement = require_arg(statement, "goal refine <statement…>")?;
            let event = apply(
                store,
                GoalAction::Refine {
                    patch: GoalPatch {
                        statement: Some(statement),
                        ..GoalPatch::default()
                    },
                },
                &actor,
            )?;
            format!(
                "Statement geschärft (Revision {event}). Kriterien und Invarianten sind unberührt."
            )
        }

        GoalArgs::Criteria { description } => {
            let description = require_arg(description, "goal criteria <beschreibung…>")?;
            let goal = current(store)?;
            require_unused_manual_note(&goal, &description)?;
            let count = goal.acceptance_criteria.len().saturating_add(1);
            let event = apply_at(
                store,
                Some(goal.revision),
                GoalAction::AddCriterion { criterion: new_criterion(&description) },
                &actor,
            )?;
            format!(
                "Kriterium {count} ergänzt (Revision {event}): {description}\n\
                 Manueller Beleg mit `/goal evidence {} {event} criterion {count} <Belegtext>`.",
                goal.id
            )
        }

        GoalArgs::Invariant { description } => {
            let description = require_arg(description, "goal invariant <beschreibung…>")?;
            let goal = current(store)?;
            require_unused_manual_note(&goal, &description)?;
            let invariant = new_invariant(goal.invariants.len(), &description);
            let id = invariant.id.clone();
            let event = apply_at(
                store,
                Some(goal.revision),
                GoalAction::AddInvariant { invariant },
                &actor,
            )?;
            format!(
                "Invariante '{id}' ergänzt (Revision {event}): {description}\n\
                 Manueller Beleg mit `/goal evidence {} {event} invariant {id} <Belegtext>`.",
                goal.id
            )
        }

        GoalArgs::Constraint { kind, description } => {
            let usage = if call.surface.is_model() {
                "goal constraint <budget|scope|policy|time|dependency> <beschreibung…>"
            } else {
                "goal constraint <budget|scope|policy|time|dependency> <beschreibung…> oder \
                 goal constraint <priority|due|goal> <wert|none>"
            };
            let kind = require_arg(kind, usage)?;
            if let Some(term) = TermKind::parse(&kind) {
                // Beide Grenzen vor dem ersten Lesen des Stores.
                if call.surface.is_model() || actor.starts_with("model:") {
                    return Err(OpError::NotAvailable(
                        "Priorität, Frist und Abhängigkeiten eines Ziels setzt nur ein \
                         menschlicher Akteur über die Command-Fläche"
                            .to_owned(),
                    ));
                }
                set_term(store, term, description, &actor)?
            } else {
                let kind = parse_constraint_kind(&kind)?;
                let description = require_arg(description, usage)?;
                let goal = current(store)?;
                let mut constraints = goal.constraints;
                constraints.push(Constraint {
                    kind,
                    statement: description.clone(),
                    term: None,
                });
                let count = constraints.len();
                let event = apply_at(
                    store,
                    Some(goal.revision),
                    GoalAction::Refine {
                        patch: GoalPatch {
                            constraints: Some(constraints),
                            ..GoalPatch::default()
                        },
                    },
                    &actor,
                )?;
                format!(
                    "Rahmenbedingung [{}] ergänzt (Revision {event}); {count} insgesamt: \
                     {description}",
                    constraint_label(kind)
                )
            }
        }

        GoalArgs::Question { text } => {
            let text = require_arg(text, "goal question <text…>")?;
            let goal = current(store)?;
            let mut questions = goal.open_questions;
            questions.push(text.clone());
            let count = questions.len();
            let event = apply_at(
                store,
                Some(goal.revision),
                GoalAction::Refine {
                    patch: GoalPatch {
                        open_questions: Some(questions),
                        ..GoalPatch::default()
                    },
                },
                &actor,
            )?;
            format!("Offene Frage {count} vermerkt (Revision {event}): {text}")
        }

        GoalArgs::Bind { plan_id } => {
            let plan_id = require_arg(plan_id, "goal bind <plan-id>")?;
            let (revision, note) = plan_revision_for(ctx, &plan_id);
            let event = apply(
                store,
                GoalAction::BindPlan {
                    plan_id: harw_plan::ids::PlanId::new(plan_id.as_str()),
                    revision,
                },
                &actor,
            )?;
            format!(
                "Ziel an Plan '{plan_id}' @ Revision {revision} gebunden (Revision {event}).{note}"
            )
        }

        GoalArgs::Evidence { id, revision, target, selector, proof } => {
            let usage = "goal evidence <goal-id> <revision> <criterion|invariant> <Nummer|inv-ID> <Belegtext…>";
            let id = require_arg(id, usage)?;
            let revision = require_arg(revision, usage)?.parse::<u64>()
                .map_err(|_| OpError::InvalidArguments(usage.into()))?;
            let target = require_arg(target, usage)?;
            let selector = require_arg(selector, usage)?;
            let proof = require_arg(proof, usage)?;
            record_manual_receipt(ctx, store, &actor, &id, revision, &target, &selector, &proof)?
        }

        GoalArgs::Achieve { reason } => {
            let reason = require_arg(reason, "goal achieve <begründung…>")?;
            set_status(ctx, store, GoalStatus::Achieved, reason, &actor)?
        }

        GoalArgs::Abandon { reason } => {
            let reason = require_arg(reason, "goal abandon <begründung…>")?;
            set_status(ctx, store, GoalStatus::Abandoned, reason, &actor)?
        }
    };

    Ok(OpOutput::from(text))
}

// ── Store-Zugriff ────────────────────────────────────────────────────────────

/// Liest das aktuelle Ziel.
fn current(store: &dyn GoalStore) -> Result<Goal, OpError> {
    store.current().map_err(map_goal_error)
}

/// Wendet eine Goal-Aktion an und liefert die neue Revision.
fn apply(store: &dyn GoalStore, action: GoalAction, actor: &str) -> Result<u64, OpError> {
    store
        .apply(action, actor)
        .map(|event| event.revision)
        .map_err(map_goal_error)
}

fn apply_at(
    store: &dyn GoalStore,
    expected: Option<u64>,
    action: GoalAction,
    actor: &str,
) -> Result<u64, OpError> {
    store
        .apply_at_revision(expected, action, actor)
        .map(|event| event.revision)
        .map_err(map_goal_error)
}

fn manual_note_count(goal: &Goal, note: &str) -> usize {
    goal.acceptance_criteria.iter().flat_map(|c| c.verification.iter())
        .chain(goal.invariants.iter().flat_map(|i| i.verification.iter()))
        .filter(|step| matches!(step, VerificationStep::Manual { note: other } if other == note))
        .count()
}

fn require_unused_manual_note(goal: &Goal, note: &str) -> Result<(), OpError> {
    if manual_note_count(goal, note) != 0 {
        return Err(OpError::InvalidArguments("Prüfschritt bereits vergeben.".into()));
    }
    Ok(())
}

/// Record only a human attestation. The original text stays out of the
/// response and event history. The digest commits to the normalized command
/// text plus its issuer, tenant, workspace, goal, plan and verification step.
fn record_manual_receipt(
    ctx: &OpContext,
    store: &dyn GoalStore,
    actor: &str,
    id: &str,
    revision: u64,
    target: &str,
    selector: &str,
    proof: &str,
) -> Result<String, OpError> {
    let principal = crate::plan::require_principal(ctx)?;
    if principal.kind() != harw_types::PrincipalKind::Human
        || principal.id().trim().is_empty()
        || !actor.starts_with("human:")
    {
        return Err(OpError::NotAvailable("Manuelle Belege erfordern einen Menschen.".into()));
    }
    let goal = current(store)?;
    if goal.id.as_str() != id || goal.revision != revision || revision == 0
        || goal.status != GoalStatus::Active
    {
        return Err(OpError::InvalidArguments("Kein passendes aktives Ziel in dieser Revision.".into()));
    }
    let invalid = || OpError::InvalidArguments("Kein eindeutiger manueller Prüfschritt.".into());
    let steps = match target {
        "criterion" => {
            let n = selector.parse::<usize>().map_err(|_| invalid())?;
            let index = n.checked_sub(1).ok_or_else(invalid)?;
            &goal.acceptance_criteria.get(index).ok_or_else(invalid)?.verification
        }
        "invariant" => {
            let mut matching = goal.invariants.iter().filter(|item| item.id == selector);
            let item = matching.next().ok_or_else(invalid)?;
            if matching.next().is_some() {
                return Err(invalid());
            }
            &item.verification
        }
        _ => return Err(invalid()),
    };
    let [VerificationStep::Manual { note }] = steps.as_slice() else {
        return Err(invalid());
    };
    // EvidenceRef uses the locator for matching. Do not let one attestation
    // discharge two different obligations with identical verification text.
    if manual_note_count(&goal, note) != 1 || note.trim().is_empty() || proof.trim().is_empty() {
        return Err(invalid());
    }
    let workspace = ctx.sandbox().workspace();
    if goal.tenant.as_ref().is_some_and(|tenant| tenant != workspace.tenant()) {
        return Err(OpError::NotAvailable("Ziel außerhalb des Arbeitsbereichs.".into()));
    }
    let digest = harw_types::ContentDigest::of_domain_stream("harw.goal.manual-receipt.v1", |writer| {
        serde_json::to_writer(writer, &(
            actor, &goal.tenant, workspace.tenant(), workspace.workspace(),
            &goal.id, revision, &goal.plan_id, goal.plan_revision,
            target, selector, note, proof,
        ))
    }).map_err(|_| OpError::Execution("Beleg konnte nicht gebunden werden.".into()))?;
    let evidence = EvidenceRef {
        kind: EvidenceKind::Manual,
        locator: note.clone(),
        actor: actor.to_owned(),
        attached_at: OffsetDateTime::now_utc(),
        digest: Some(digest),
    };
    let event = store.apply_at_revision(Some(revision), GoalAction::AttachEvidence { evidence }, actor)
        .map_err(map_goal_error)?;
    Ok(format!("Manueller Beleg für {target} {selector} gespeichert (Revision {}). Digest {digest}", event.revision))
}

/// Die strukturierten Angaben von `goal constraint` (siehe Modulkopf).
#[derive(Clone, Copy)]
enum TermKind {
    Priority,
    Due,
    Goal,
}

impl TermKind {
    /// `None` für jede Freitext-Art und jedes unbekannte Wort.
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "priority" => Some(Self::Priority),
            "due" => Some(Self::Due),
            "goal" => Some(Self::Goal),
            _ => None,
        }
    }
}

/// Setzt, ersetzt oder entfernt Priorität, Frist oder Abhängigkeiten des Ziels.
///
/// # Errors
/// - [`OpError::InvalidArguments`]: kein Ziel, fehlender oder ungültiger Wert,
///   das eigene Ziel, eine doppelte ID oder zu viele Abhängigkeiten.
/// - Sonst wie [`map_goal_error`].
fn set_term(
    store: &dyn GoalStore,
    kind: TermKind,
    value: Option<String>,
    actor: &str,
) -> Result<String, OpError> {
    let value = require_arg(value, "goal constraint <priority|due|goal> <wert|none>")?;
    let set = !value.eq_ignore_ascii_case("none");
    let goal = current(store)?;
    let (mut priority, mut due_at) = (goal.priority(), goal.due_at());
    let mut depends_on: Vec<GoalId> = goal.depends_on().cloned().collect();
    let label = match kind {
        TermKind::Priority => {
            priority = set.then(|| parse_priority(&value)).transpose()?;
            "Priorität"
        }
        TermKind::Due => {
            due_at = set.then(|| parse_due(&value)).transpose()?;
            "Frist"
        }
        TermKind::Goal if set => {
            if value.contains(char::is_whitespace) {
                return Err(OpError::InvalidArguments(
                    "`goal constraint goal` nimmt genau eine Ziel-ID an".to_owned(),
                ));
            }
            depends_on.push(GoalId::new(value.as_str()));
            "Abhängigkeit"
        }
        TermKind::Goal => {
            depends_on.clear();
            "Abhängigkeiten"
        }
    };
    let patch = GoalPatch {
        constraints: Some(goal.constraints_with(priority, due_at, depends_on)),
        ..GoalPatch::default()
    };
    let event = store
        .apply_at_revision(Some(goal.revision), GoalAction::Refine { patch }, actor)
        .map_err(|error| match error {
            PlanError::InvalidId { value, .. } => OpError::InvalidArguments(format!(
                "'{value}' ist hier nicht zulässig: das eigene Ziel, eine doppelte ID oder mehr \
                 als {} Abhängigkeiten",
                harw_plan::goal::MAX_GOAL_DEPENDENCIES
            )),
            other => map_goal_error(other),
        })?;
    Ok(format!(
        "{label}: {value} (Revision {}). Die Angabe startet, blockiert oder beendet nichts.",
        event.revision
    ))
}

/// Parst die Priorität eines Ziels.
fn parse_priority(raw: &str) -> Result<GoalPriority, OpError> {
    match raw.to_ascii_lowercase().as_str() {
        "low" => Ok(GoalPriority::Low),
        "normal" => Ok(GoalPriority::Normal),
        "high" => Ok(GoalPriority::High),
        other => Err(OpError::InvalidArguments(format!(
            "unbekannte Priorität '{other}'; erwartet eines von: low, normal, high, none"
        ))),
    }
}

/// Parst die Frist eines Ziels. Eine vergangene Frist ist zulässig.
fn parse_due(raw: &str) -> Result<OffsetDateTime, OpError> {
    OffsetDateTime::parse(raw, &Rfc3339).map_err(|_| {
        OpError::InvalidArguments(format!(
            "'{raw}' ist kein Zeitpunkt nach RFC 3339, z. B. 2027-03-01T18:00:00+01:00, oder none"
        ))
    })
}

/// A verification marker can precede cancellation, lease loss or a failed
/// accounting flush. Only the final job row authorizes using that batch.
/// Terminal successful jobs cannot be reclaimed. Goal CAS below binds the
/// inspected batch even when a concurrent editor changes the goal.
fn require_driver_completion(ctx: &OpContext, goal: &Goal) -> Result<(), OpError> {
    use harw_job_runtime::{JobOutcome, JobState, WorkId};
    let machine = goal.acceptance_criteria.iter().flat_map(|c| &c.verification)
        .chain(goal.invariants.iter().flat_map(|i| &i.verification))
        .any(|step| !matches!(step, VerificationStep::Manual { .. }));
    if !machine {
        return Ok(());
    }
    let refused = || OpError::Execution("Kein passender abgeschlossener WorkDriver-Nachweis".into());
    let batch = harw_plan::goal::verified_batch(goal).map_err(|_| refused())?;
    let jobs = ctx.service::<std::sync::Arc<harw_session_store::JobStore>>()
        .ok_or_else(refused)?;
    if crate::project_memory::resolve(ctx)?.is_some_and(|scope| !scope.owns_ledger(jobs)) {
        return Err(refused());
    }
    let row = crate::job_tenant::get_bound_workspace_job(ctx, jobs, &WorkId::from_str(&batch.work))
        .map_err(|_| refused())?;
    let input = crate::work_driver::WorkDriverJobInput::from_job(&row).map_err(|_| refused())?;
    let material = serde_json::to_vec(&(
        jobs.root(), &row.job.id, row.submitted_at, &row.scope, &row.input,
    )).map_err(|_| refused())?;
    let completion = row.completion.as_ref().ok_or_else(refused)?;
    let JobOutcome::Succeeded { result } = &completion.outcome else { return Err(refused()) };
    if row.job.state != JobState::Completed || row.cancellation.is_some() || row.lease.is_some()
        || row.job.id.as_str() != batch.work || row.lease_epoch != batch.epoch
        || row.revision == 0 || row.job.updated_at != completion.completed_at
        || batch.scope != harw_types::ContentDigest::of(&material)
        || input.goal_id != goal.id.as_str() || input.tenant != goal.tenant
        || !batch.matches_result(goal, result)
    {
        return Err(refused());
    }
    Ok(())
}

/// Setzt einen terminalen Zielstatus und nennt Akteur und Begründung im Bericht.
///
/// # Beschreibung
/// Beide terminalen Übergänge laufen über dieselbe Stelle. `Achieved` verlangt
/// laut `validate_goal_action` mindestens ein Akzeptanzkriterium und einen
/// Ausgangsstatus, der laut Goal-Status-Matrix dorthin führen darf — beides
/// prüft `harw-plan`, nicht diese Operation.
///
/// # Errors
/// - [`OpError::NotAvailable`]: der Akteur trägt ein `"model:"`-Präfix (zweite
///   Autoritätsgrenze, siehe Modulkopf).
/// - [`OpError::Execution`]: der Übergang ist in der Status-Matrix nicht
///   vorgesehen oder es fehlt ein Akzeptanzkriterium.
fn set_status(
    ctx: &OpContext,
    store: &dyn GoalStore,
    status: GoalStatus,
    reason: String,
    actor: &str,
) -> Result<String, OpError> {
    let goal = current(store)?;
    if status == GoalStatus::Achieved {
        require_driver_completion(ctx, &goal)?;
    }
    let event = apply_at(
        store,
        Some(goal.revision),
        GoalAction::SetStatus {
            status,
            reason: Some(reason.clone()),
        },
        actor,
    )?;
    Ok(format!(
        "Ziel ist jetzt {} (Revision {event}), erklärt von '{actor}'.\nBegründung: {reason}",
        status_label(status)
    ))
}

/// Verhindert, dass ein laufendes Ziel durch `goal set` still ersetzt wird.
///
/// # Beschreibung
/// [`GoalAction::Set`] ersetzt das Ziel **vollständig** — Kriterien und
/// Invarianten inklusive. Genau das ist die Schrumpfung, die philosophy.md §5
/// verbietet. Ein bereits terminales Ziel (`Achieved`, `Abandoned`,
/// `Superseded`) darf dagegen von einem neuen abgelöst werden: dort ist nichts
/// mehr zu verlieren.
///
/// Runde 7, Teil B4: ein nicht-terminales Ziel **ohne** Kriterien und
/// Invarianten verliert beim Ersetzen nichts außer seiner Formulierung. Es
/// blockiert `goal set` nicht mehr. Die Ablösung von `Active` und `Blocked`
/// übernimmt [`supersede_empty`].
///
/// # Returns
/// Die beim Ersetzen zu prüfende Revision und der Hinweis zur Ablösung.
///
/// # Errors
/// - [`OpError::InvalidArguments`], wenn ein nicht-terminales Ziel mit
///   Kriterien oder Invarianten existiert.
/// - [`OpError::Execution`], wenn das laufende Ziel nicht lesbar ist (anderer
///   Fehler als `GoalNotFound`): dann wird nichts überschrieben.
fn guard_replacement(
    store: &dyn GoalStore,
    new_id: &str,
    actor: &str,
) -> Result<(Option<u64>, String), OpError> {
    let existing = match store.current() {
        Ok(goal) => goal,
        // Kein Ziel vorhanden — `Set` ist der reguläre Weg.
        Err(PlanError::GoalNotFound) => return Ok((None, String::new())),
        Err(error) => return Err(map_goal_error(error)),
    };
    if matches!(
        existing.status,
        GoalStatus::Achieved | GoalStatus::Abandoned | GoalStatus::Superseded
    ) {
        return Ok((Some(existing.revision), String::new()));
    }
    if existing.acceptance_criteria.is_empty() && existing.invariants.is_empty() {
        let (revision, note) = supersede_empty(store, &existing, new_id, actor)?;
        return Ok((Some(revision), note));
    }
    Err(OpError::InvalidArguments(format!(
        "es existiert bereits das Ziel '{}' ({}); `goal set` würde seine {} Kriterien und {} \
         Invarianten ersatzlos verwerfen. Schärfe es mit `goal refine <statement…>` oder schließe \
         es zuerst mit `goal achieve`/`goal abandon` ab.",
        existing.id,
        status_label(existing.status),
        existing.acceptance_criteria.len(),
        existing.invariants.len()
    )))
}

/// Löst ein leeres, nicht-terminales Ziel vor `goal set` ab (Runde 7, Teil B4).
///
/// # Beschreibung
/// `Active`/`Blocked` werden als `Superseded` markiert, damit die History den
/// Wechsel zeigt. Ein `Draft` kennt laut Status-Matrix keinen Übergang nach
/// `Superseded`; er wird direkt ersetzt (die History behält ihn trotzdem).
///
/// # Arguments
/// - `store` (`&dyn GoalStore`): Goal-Store.
/// - `old` (`&Goal`): das abzulösende, leere Ziel.
/// - `new_id` (`&str`): ID des neuen Ziels (für Begründung und Hinweis).
/// - `actor` (`&str`): Akteur der Ablösung.
///
/// # Returns
/// Die aktuelle Revision nach der Ablösung und den Hinweis für die Antwort.
///
/// # Errors
/// [`OpError`] aus [`map_goal_error`], wenn der Store die Ablösung ablehnt.
fn supersede_empty(
    store: &dyn GoalStore,
    old: &Goal,
    new_id: &str,
    actor: &str,
) -> Result<(u64, String), OpError> {
    if matches!(old.status, GoalStatus::Active | GoalStatus::Blocked) {
        let revision = apply_at(
            store,
            Some(old.revision),
            GoalAction::SetStatus {
                status: GoalStatus::Superseded,
                reason: Some(format!(
                    "ohne Kriterien und Invarianten, abgelöst durch `goal set {new_id}`"
                )),
            },
            actor,
        )?;
        let note = format!(
            "\nHinweis: das bisherige Ziel '{}' hatte weder Kriterien noch Invarianten und ist \
             jetzt als abgelöst (superseded) markiert.",
            old.id
        );
        Ok((revision, note))
    } else {
        let note = format!(
            "\nHinweis: der bisherige Entwurf '{}' hatte weder Kriterien noch Invarianten und \
             wurde ersetzt.",
            old.id
        );
        Ok((old.revision, note))
    }
}

/// Übersetzt einen [`PlanError`] aus dem Goal-Pfad in einen [`OpError`].
///
/// # Beschreibung
/// - `GoalNotFound` ist keine Störung, sondern ein Zustand: es gibt noch kein
///   Ziel. Das gehört zu `InvalidArguments`, damit ein Modell den nächsten
///   Schritt (`goal set`) ableiten kann.
/// - `ActorNotAuthorized` ist die **zweite Autoritätsgrenze**. Sie darf nicht
///   als beliebiger Ausführungsfehler durchgereicht werden, sondern wird als
///   `NotAvailable` gemeldet — mit derselben Aussage wie die erste Grenze.
fn map_goal_error(error: PlanError) -> OpError {
    match error {
        PlanError::StoreContended => OpError::Execution(
            "Ziel geändert oder belegt. Prüfe den aktuellen Stand mit `/goal show`.".to_owned(),
        ),
        PlanError::GoalNotFound => OpError::InvalidArguments(
            "es existiert noch kein Ziel; lege es mit `goal set <goal-id> <statement…>` an"
                .to_owned(),
        ),
        // H12: der Store hält ein Ziel außerhalb des eigenen Mandanten-Scopes;
        // `goal set` würde es ersetzen. Die Meldung nennt weder Ziel noch
        // Mandant.
        PlanError::ActorNotAuthorized { action, .. } if action == FOREIGN_GOAL_SET_ACTION => {
            OpError::NotAvailable(
                "`goal set` ist in diesem Kontext nicht möglich: der Goal-Store ist durch ein \
                 Ziel außerhalb deines Mandanten-Scopes belegt"
                    .to_owned(),
            )
        }
        PlanError::ActorNotAuthorized { action, actor } => OpError::NotAvailable(format!(
            "Akteur '{actor}' darf '{action}' nicht ausführen: nur ein menschlicher Akteur darf \
             ein Ziel für erreicht oder für aufgegeben erklären"
        )),
        other => OpError::Execution(format!("Goal-Store lehnt ab: {other}")),
    }
}

// ── Argument-Helfer ──────────────────────────────────────────────────────────

/// Fordert ein Pflichtargument oder meldet die Aufrufform.
fn require_arg(value: Option<String>, usage: &str) -> Result<String, OpError> {
    match value {
        Some(raw) if !raw.trim().is_empty() => Ok(raw.trim().to_owned()),
        _ => Err(OpError::InvalidArguments(format!(
            "fehlendes Argument; Aufruf: {usage}"
        ))),
    }
}

/// Parst eine Constraint-Art.
///
/// # Errors
/// [`OpError::InvalidArguments`] mit der vollständigen Werteliste.
fn parse_constraint_kind(raw: &str) -> Result<ConstraintKind, OpError> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "budget" => Ok(ConstraintKind::Budget),
        "scope" => Ok(ConstraintKind::Scope),
        "policy" => Ok(ConstraintKind::Policy),
        "time" => Ok(ConstraintKind::Time),
        "dependency" => Ok(ConstraintKind::Dependency),
        other => Err(OpError::InvalidArguments(format!(
            "unbekannte Constraint-Art '{other}'; erwartet eines von: budget, scope, policy, \
             time, dependency"
        ))),
    }
}

/// Baut ein frisches Ziel im Status [`GoalStatus::Active`].
///
/// # Beschreibung
/// `Active` und nicht `Draft`: die Goal-Status-Matrix kennt keinen Übergang
/// `Draft → Achieved`, und diese Operation bietet bewusst kein `activate`
/// an — ein mit `goal set` erklärtes Ziel wird verfolgt, sonst hätte man es
/// nicht gesetzt. `revision`, `created_at` und `updated_at` sind Platzhalter:
/// sie gehören dem Store. `tenant` stammt aus dem serverseitigen
/// Mandanten-Scope des Aufrufers (`OpContext::tenant`, H12), nie aus den
/// Argumenten.
fn new_goal(id: &str, statement: String, ctx: &OpContext) -> Goal {
    Goal {
        id: GoalId::new(id),
        revision: 0,
        statement,
        non_goals: Vec::new(),
        invariants: Vec::new(),
        acceptance_criteria: Vec::new(),
        constraints: Vec::new(),
        open_questions: Vec::new(),
        status: GoalStatus::Active,
        plan_id: None,
        plan_revision: None,
        evidence: Vec::new(),
        created_at: OffsetDateTime::UNIX_EPOCH,
        updated_at: OffsetDateTime::UNIX_EPOCH,
        tenant: ctx.tenant().cloned(),
    }
}

/// Baut ein Akzeptanzkriterium aus seiner Beschreibung.
///
/// # Beschreibung
/// Ein Kriterium **ohne** Verifikationsschritt gilt in
/// `harw_plan::goal::evaluate_goal` niemals als erfüllt — eine leere Liste ist
/// dort bewusst „nicht belegt". Ein von der Kommandozeile ergänztes Kriterium
/// bekommt deshalb einen [`VerificationStep::Manual`], dessen `note` die
/// Beschreibung ist. Damit belegt genau ein `EvidenceRef` der Art `manual` mit
/// demselben Lokator dieses Kriterium — siehe
/// `harw_plan::goal::verification_satisfied_by`.
fn new_criterion(description: &str) -> Criterion {
    Criterion {
        description: description.to_owned(),
        verification: vec![VerificationStep::Manual {
            note: description.to_owned(),
        }],
    }
}

/// Baut eine Invariante mit fortlaufender, deterministischer ID.
fn new_invariant(existing: usize, statement: &str) -> Invariant {
    Invariant {
        id: format!("inv-{}", existing.saturating_add(1)),
        statement: statement.to_owned(),
        verification: vec![VerificationStep::Manual {
            note: statement.to_owned(),
        }],
    }
}

/// Ermittelt die Revision, mit der ein Plan gebunden wird.
///
/// # Beschreibung
/// Bindet an die Revision des tatsächlich geladenen Plans, sofern dessen ID zum
/// Argument passt. Passt sie nicht (oder fehlt der Plan-Store), wird
/// `RevisionId::new(0)` gebunden und der Rückgabetext sagt das ausdrücklich —
/// eine erfundene Revision wäre schlimmer als eine sichtbar unbekannte.
///
/// # Rückgabe
/// `(RevisionId, Hinweistext)`; der Hinweistext ist leer, wenn die Revision aus
/// dem Store stammt.
fn plan_revision_for(ctx: &OpContext, plan_id: &str) -> (RevisionId, String) {
    let Some(handle) = ctx.plan_store() else {
        return (
            RevisionId::new(0),
            " Hinweis: kein Plan-Store verfügbar — Revision 0 gebunden.".to_owned(),
        );
    };
    // H12: ein fremder aktiver Plan zählt wie „kein Plan“.
    let store = ScopedPlanStore::new(handle.as_ref(), ctx.tenant().cloned());
    match store.current() {
        Ok(plan) if plan.id.as_str() == plan_id => (plan.revision, String::new()),
        Ok(plan) => (
            RevisionId::new(0),
            format!(
                " Hinweis: der geladene Plan heißt '{}' — Revision 0 gebunden.",
                plan.id
            ),
        ),
        Err(_) => (
            RevisionId::new(0),
            " Hinweis: noch kein Plan angelegt — Revision 0 gebunden.".to_owned(),
        ),
    }
}

// ── Ausgabe ──────────────────────────────────────────────────────────────────

/// Kanonischer Name eines Zielstatus (identisch zur Serde-Repräsentation).
fn status_label(status: GoalStatus) -> &'static str {
    match status {
        GoalStatus::Draft => "draft",
        GoalStatus::Active => "active",
        GoalStatus::Blocked => "blocked",
        GoalStatus::Achieved => "achieved",
        GoalStatus::Abandoned => "abandoned",
        GoalStatus::Superseded => "superseded",
    }
}

/// Kanonischer Name einer Constraint-Art.
fn constraint_label(kind: ConstraintKind) -> &'static str {
    match kind {
        ConstraintKind::Budget => "budget",
        ConstraintKind::Scope => "scope",
        ConstraintKind::Policy => "policy",
        ConstraintKind::Time => "time",
        ConstraintKind::Dependency => "dependency",
    }
}

/// Kurzform eines Verifikationsschrittes.
fn verification_label(step: &VerificationStep) -> String {
    match step {
        VerificationStep::Command { cmd, expect_exit } => {
            format!("command '{cmd}' (exit {expect_exit})")
        }
        VerificationStep::Artifact { path } => format!("artifact '{path}'"),
        VerificationStep::TraceEvent { name } => format!("trace '{name}'"),
        VerificationStep::CollectSources { sources } => {
            format!("collect admitted sources: {}", sources.join(", "))
        }
        VerificationStep::Manual { note } => format!("manual '{note}'"),
    }
}

/// Verbindet die Verifikationsschritte eines Kriteriums zu einer Zeile.
fn verification_line(steps: &[VerificationStep]) -> String {
    if steps.is_empty() {
        return "keine (kann nie als erfüllt gelten)".to_owned();
    }
    steps
        .iter()
        .map(verification_label)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Formatiert eine Coverage als ganzzahligen Prozentwert.
fn coverage_line(report: &GoalReport, total: usize) -> String {
    format!(
        "Coverage: {:.0} % ({} von {total} Kriterien belegt)",
        report.coverage * 100.0,
        report.criteria_met.len()
    )
}

/// Liest den aktuellen Plan-Snapshot, falls einer verfügbar und im
/// Mandanten-Scope des Aufrufers sichtbar ist (H12).
fn current_plan(ctx: &OpContext) -> Option<Plan> {
    ctx.plan_store().and_then(|store| {
        ScopedPlanStore::new(store.as_ref(), ctx.tenant().cloned())
            .current()
            .ok()
    })
}

/// `goal show` — Statement, Kriterien, Invarianten, Constraints, Status, Coverage.
///
/// # Errors
/// [`OpError::InvalidArguments`], wenn noch kein Ziel gesetzt wurde.
fn render_show(store: &dyn GoalStore, ctx: &OpContext) -> Result<String, OpError> {
    let goal = current(store)?;
    let binding = match (&goal.plan_id, goal.plan_revision) {
        (Some(plan_id), Some(revision)) => format!("{plan_id} @ Revision {revision}"),
        (Some(plan_id), None) => plan_id.to_string(),
        _ => "keine".to_owned(),
    };

    let mut lines = vec![
        format!(
            "Ziel {} [{}] (Revision {})",
            goal.id,
            status_label(goal.status),
            goal.revision
        ),
        format!("Statement: {}", goal.statement),
        format!("Plan-Bindung: {binding}"),
    ];
    // Runde 5, Teil P: Fortschritt des gebundenen Plans (n/m Schritte) und
    // der aktuelle Schritt.
    if let Some(progress) = crate::plan_catalog::goal_progress_line(ctx, &goal) {
        lines.push(progress);
    }

    if !goal.non_goals.is_empty() {
        lines.push(format!("Non-Goals: {}", goal.non_goals.join("; ")));
    }

    lines.push(format!("Kriterien ({}):", goal.acceptance_criteria.len()));
    for (index, criterion) in goal.acceptance_criteria.iter().enumerate() {
        lines.push(format!(
            "  {}. {}",
            index.saturating_add(1),
            criterion.description
        ));
        lines.push(format!(
            "     Verifikation: {}",
            verification_line(&criterion.verification)
        ));
    }

    lines.push(format!("Invarianten ({}):", goal.invariants.len()));
    for invariant in &goal.invariants {
        lines.push(format!("  {}: {}", invariant.id, invariant.statement));
    }

    lines.push(format!("Constraints ({}):", goal.constraints.len()));
    for constraint in &goal.constraints {
        lines.push(format!(
            "  [{}] {}",
            constraint_label(constraint.kind),
            constraint.statement
        ));
    }

    lines.push(format!("Offene Fragen ({}):", goal.open_questions.len()));
    for (index, question) in goal.open_questions.iter().enumerate() {
        lines.push(format!("  {}. {question}", index.saturating_add(1)));
    }

    if !goal.evidence.is_empty() {
        lines.push(format!("Nachweise am Ziel: {}", goal.evidence.len()));
    }
    let plan = current_plan(ctx);
    if plan.is_some() || !goal.evidence.is_empty() {
        let report = evaluate_goal_with_evidence(&goal, plan.as_ref());
        lines.push(coverage_line(&report, goal.acceptance_criteria.len()));
    } else {
        lines.push("Coverage: nicht bewertbar (kein Plan verfügbar)".to_owned());
    }

    Ok(lines.join("\n"))
}

/// `goal check` — vollständige Bewertung gegen den gebundenen Plan.
///
/// # Beschreibung
/// Ruft `harw_plan::goal::evaluate_goal_with_evidence` auf und rendert den [`GoalReport`]:
/// erfüllte und offene Kriterien mit **1-basierter** Nummer und Text, verletzte
/// Invarianten, Coverage in Prozent, blockierende Knoten und die vorgeschlagenen
/// nächsten Schritte.
///
/// # Errors
/// - [`OpError::InvalidArguments`]: kein Ziel oder weder Plan noch Zielnachweise.
/// - [`OpError::NotAvailable`]: weder Plan-Store noch Zielnachweise.
fn render_check(store: &dyn GoalStore, ctx: &OpContext) -> Result<String, OpError> {
    let goal = current(store)?;
    let plan = match ctx.plan_store() {
        Some(store) => {
            let scoped = ScopedPlanStore::new(store.as_ref(), ctx.tenant().cloned());
            match scoped.current() {
                Ok(plan) => Some(plan),
                Err(PlanError::PlanNotFound) if !goal.evidence.is_empty() => None,
                Err(PlanError::PlanNotFound) => {
                    return Err(OpError::InvalidArguments(
                        "es existiert noch kein Plan; lege ihn mit `plan create <plan-id> <ziel…>` an"
                            .to_owned(),
                    ));
                }
                Err(error) => {
                    return Err(OpError::Execution(format!("Plan-Store lehnt ab: {error}")));
                }
            }
        }
        None if !goal.evidence.is_empty() => None,
        None => {
            return Err(OpError::NotAvailable(
                "kein Plan-Store in diesem Kontext konfiguriert; ohne Plan gibt es keine Evidenz, \
                 gegen die ein Ziel bewertet werden könnte"
                    .to_owned(),
            ));
        }
    };
    let report = evaluate_goal_with_evidence(&goal, plan.as_ref());
    let source = match plan {
        Some(plan) => format!("gegen Plan {} (Revision {})", plan.id, plan.revision),
        None => format!("mit Zielnachweisen (Revision {})", goal.revision),
    };
    let mut lines = vec![
        format!(
            "Zielbewertung {} [{}] {source}",
            goal.id,
            status_label(goal.status)
        ),
        coverage_line(&report, goal.acceptance_criteria.len()),
    ];

    lines.push(format!("Erfüllt ({}):", report.criteria_met.len()));
    for &index in &report.criteria_met {
        lines.push(format!(
            "  {}. {}",
            index.saturating_add(1),
            goal.acceptance_criteria[index].description
        ));
    }

    lines.push(format!("Offen ({}):", report.criteria_open.len()));
    for &index in &report.criteria_open {
        lines.push(format!(
            "  {}. {}",
            index.saturating_add(1),
            goal.acceptance_criteria[index].description
        ));
    }

    lines.push(format!(
        "Verletzte Invarianten ({}):",
        report.invariants_violated.len()
    ));
    for id in &report.invariants_violated {
        let statement = goal
            .invariants
            .iter()
            .find(|invariant| &invariant.id == id)
            .map_or("(unbekannt)", |invariant| invariant.statement.as_str());
        lines.push(format!("  {id}: {statement}"));
    }

    if report.blocking_nodes.is_empty() {
        lines.push("Blockierende Knoten: keine".to_owned());
    } else {
        let ids = report
            .blocking_nodes
            .iter()
            .map(harw_plan::ids::TaskId::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        lines.push(format!(
            "Blockierende Knoten ({}): {ids}",
            report.blocking_nodes.len()
        ));
    }

    lines.push(format!("Nächste Schritte ({}):", report.next_actions.len()));
    for action in &report.next_actions {
        lines.push(format!("  - {action}"));
    }

    Ok(lines.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::{GoalArgs, GoalCall};
    use crate::plan::CallSurface;
    use crate::test_support::{TestError, TestResult, ctx};
    use crate::testutil::toks;
    use harw_authority::{PermissionSet, SandboxSpec, WorkspaceRegistration, WorkspaceRegistry};
    use harw_operations::context::ServiceMap;
    use harw_operations::{FromRawArgs, OpContext, OpError};
    use harw_plan::actions::PlanAction;
    use harw_plan::error::PlanError;
    use harw_plan::goal::{GoalAction, GoalId, GoalPriority, GoalStatus, GoalStore};
    use harw_plan::ids::{PlanId, TaskId};
    use harw_plan::types::{EvidenceKind, EvidenceRef, PlanNode, PlanNodeKind, PlanNodeStatus};
    use harw_plan::{InMemoryGoalStore, InMemoryPlanStore, PlanStore, PlanToolConfig};
    use harw_types::{
        IngressSurface, PermissionTier, Principal, PrincipalKind, SessionId, TenantId, TurnId,
        WorkspaceId,
    };
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};
    use time::OffsetDateTime;

    // ── Goal-Store: echte Implementierung ────────────────────────────────────
    //
    // Bis AP W1-08b lieferte `harw-plan` noch keine `GoalStore`-Implementierung,
    // und dieses Modul baute sich dafür ein eigenes `TestGoalStore`-Double, das
    // `validate_goal_action`/`apply_goal_action` nachbaute (Locking, Revisions-
    // und Zeitstempelvergabe, History). Seit `harw_plan::InMemoryGoalStore`
    // existiert, verwenden die Tests dieses Moduls sie direkt — kein zweiter Ort
    // mehr für dieselbe Store-Mechanik.

    // ── Fixtures ─────────────────────────────────────────────────────────────

    /// Menschlicher Test-Principal, wie ihn `local_principal(Cli)` baut.
    fn human_principal() -> Principal {
        Principal::trusted_ingress(
            PrincipalKind::Human,
            "uid:1000",
            IngressSurface::Cli,
            PermissionTier::Operator,
        )
    }

    /// Baut einen `OpContext` mit temporärem Workspace und den übergebenen
    /// Diensten; ergänzt einen menschlichen Principal, falls keiner darin
    /// liegt. Seit `require_actor`/`require_principal` an der Eingangsgrenze
    /// einen authentifizierten Principal verlangen (siehe `plan.rs`), bräuchte
    /// jeder Testfall sonst individuell einen — dieselbe Konvention wie
    /// `plan::tests::context_with`.
    fn context_with(mut services: ServiceMap) -> TestResult<(OpContext, std::path::PathBuf)> {
        if services.get::<Principal>().is_none() {
            services.insert(human_principal());
        }
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!("harw-goal-op-{}-{id}", std::process::id()));
        std::fs::create_dir_all(root.join("ws")).map_err(ctx("Test-Workspace anlegen"))?;
        let registry = WorkspaceRegistry::build(
            &root,
            [WorkspaceRegistration {
                tenant: TenantId::from_str("test-tenant"),
                workspace: WorkspaceId::from_str("ws"),
                root: std::path::PathBuf::from("ws"),
            }],
        )
        .map_err(ctx("WorkspaceRegistry bauen"))?;
        let binding = registry
            .resolve(
                &TenantId::from_str("test-tenant"),
                &WorkspaceId::from_str("ws"),
            )
            .map_err(ctx("Workspace auflösen"))?;
        let sandbox = SandboxSpec::from_resolved(binding, PermissionSet::empty());
        Ok((
            OpContext::new(SessionId::new(), TurnId::new(), sandbox, services),
            root,
        ))
    }

    /// Lokaler Alias, damit die Signatur nicht clippy::type_complexity auslöst.
    type ContextWithStores = TestResult<(
        OpContext,
        Arc<dyn GoalStore>,
        Arc<dyn PlanStore>,
        std::path::PathBuf,
    )>;

    /// Kontext mit aktiviertem Werkzeug, Goal-Store und Plan-Store.
    fn context_with_stores() -> ContextWithStores {
        let goal_store: Arc<dyn GoalStore> = Arc::new(InMemoryGoalStore::default());
        let plan_store: Arc<dyn PlanStore> = Arc::new(InMemoryPlanStore::new());
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&goal_store));
        services.insert(Arc::clone(&plan_store));
        services.insert(PlanToolConfig::enabled_defaults());
        let (ctx, root) = context_with(services)?;
        Ok((ctx, goal_store, plan_store, root))
    }

    fn cleanup(root: std::path::PathBuf) {
        std::fs::remove_dir_all(root).ok();
    }

    async fn run_command(ctx: &OpContext, tokens: &[&str]) -> Result<String, OpError> {
        let call = GoalCall::from_raw_args(&toks(tokens))?;
        super::goal(ctx, call).await.map(|output| output.text)
    }

    /// Baut einen minimalen Plan-Knoten im Status `Draft` ohne Scopes.
    fn draft_node(id: &str) -> PlanNode {
        PlanNode {
            id: TaskId::new(id),
            objective: "arbeiten".to_owned(),
            dependencies: Vec::new(),
            input_contracts: Vec::new(),
            output_contracts: Vec::new(),
            read_scope: Vec::new(),
            write_scope: Vec::new(),
            forbidden_scope: Vec::new(),
            acceptance_criteria: Vec::new(),
            invalidation_conditions: Vec::new(),
            status: PlanNodeStatus::Draft,
            evidence: Vec::new(),
            kind: PlanNodeKind::Coding,
            wave: None,
            assignment: None,
            parent: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    /// Legt einen Plan mit einem abgeschlossenen Knoten an, der genau einen
    /// `manual`-Nachweis mit dem übergebenen Lokator trägt.
    fn seed_completed_plan(store: &dyn PlanStore, locator: &str) -> TestResult {
        let seeded = store
            .apply(
                PlanAction::Create {
                    plan_id: PlanId::new("p-1"),
                    goal: "Belegter Plan".to_owned(),
                },
                "test",
            )
            .and_then(|_| {
                store.apply(
                    PlanAction::AddNode {
                        node: draft_node("t-1"),
                    },
                    "test",
                )
            })
            .and_then(|_| {
                store.apply(
                    PlanAction::AttachEvidence {
                        id: TaskId::new("t-1"),
                        evidence: EvidenceRef {
                            kind: EvidenceKind::Manual,
                            locator: locator.to_owned(),
                            attached_at: OffsetDateTime::UNIX_EPOCH,
                            actor: "test".to_owned(),
                            digest: None,
                        },
                    },
                    "test",
                )
            })
            .and_then(|_| {
                store.apply(
                    PlanAction::SetStatus {
                        id: TaskId::new("t-1"),
                        status: PlanNodeStatus::Ready,
                        reason: None,
                    },
                    "test",
                )
            })
            .and_then(|_| {
                store.apply(
                    PlanAction::SetStatus {
                        id: TaskId::new("t-1"),
                        status: PlanNodeStatus::InProgress,
                        reason: None,
                    },
                    "test",
                )
            })
            .and_then(|_| {
                store.apply(
                    PlanAction::SetStatus {
                        id: TaskId::new("t-1"),
                        status: PlanNodeStatus::Completed,
                        reason: None,
                    },
                    "test",
                )
            });
        if let Err(error) = seeded {
            return Err(TestError::Unexpected(format!(
                "Plan-Fixture schlug fehl: {error}"
            )));
        }
        Ok(())
    }

    // ── Argument-Parsing ─────────────────────────────────────────────────────

    #[test]
    fn from_raw_args_without_tokens_uses_default_subcommand_show() -> TestResult {
        match GoalCall::from_raw_args(&toks(&[])) {
            Ok(call) => {
                assert_eq!(call.surface, CallSurface::Command);
                assert!(matches!(call.args, GoalArgs::Show));
            }
            Err(error) => {
                return Err(TestError::Unexpected(format!(
                    "leerer Input muss den Default liefern: {error}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn from_raw_args_unknown_subcommand_is_invalid_arguments() {
        assert!(matches!(
            GoalCall::from_raw_args(&toks(&["wünschen"])),
            Err(OpError::InvalidArguments(_))
        ));
    }

    #[test]
    fn from_raw_args_set_takes_id_and_joined_statement() -> TestResult {
        match GoalCall::from_raw_args(&toks(&["set", "g-1", "Alles", "grün"])) {
            Ok(GoalCall {
                args: GoalArgs::Set { id, statement },
                surface,
            }) => {
                assert_eq!(surface, CallSurface::Command);
                assert_eq!(id.as_deref(), Some("g-1"));
                assert_eq!(statement.as_deref(), Some("Alles grün"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Set, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn from_raw_args_joined_single_argument_subcommands_parse() -> TestResult {
        match GoalCall::from_raw_args(&toks(&["refine", "Neuer", "Wortlaut"])).map(|c| c.args) {
            Ok(GoalArgs::Refine { statement }) => {
                assert_eq!(statement.as_deref(), Some("Neuer Wortlaut"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Refine, war: {other:?}"
                )));
            }
        }
        match GoalCall::from_raw_args(&toks(&["criteria", "Tests", "grün"])).map(|c| c.args) {
            Ok(GoalArgs::Criteria { description }) => {
                assert_eq!(description.as_deref(), Some("Tests grün"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Criteria, war: {other:?}"
                )));
            }
        }
        match GoalCall::from_raw_args(&toks(&["invariant", "keine", "Downtime"])).map(|c| c.args) {
            Ok(GoalArgs::Invariant { description }) => {
                assert_eq!(description.as_deref(), Some("keine Downtime"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Invariant, war: {other:?}"
                )));
            }
        }
        match GoalCall::from_raw_args(&toks(&["question", "Wie", "testen?"])).map(|c| c.args) {
            Ok(GoalArgs::Question { text }) => {
                assert_eq!(text.as_deref(), Some("Wie testen?"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Question, war: {other:?}"
                )));
            }
        }
        match GoalCall::from_raw_args(&toks(&["achieve", "alles", "belegt"])).map(|c| c.args) {
            Ok(GoalArgs::Achieve { reason }) => {
                assert_eq!(reason.as_deref(), Some("alles belegt"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Achieve, war: {other:?}"
                )));
            }
        }
        match GoalCall::from_raw_args(&toks(&["abandon", "nicht", "mehr", "nötig"])).map(|c| c.args)
        {
            Ok(GoalArgs::Abandon { reason }) => {
                assert_eq!(reason.as_deref(), Some("nicht mehr nötig"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Abandon, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn from_raw_args_constraint_takes_kind_and_joined_description() -> TestResult {
        match GoalCall::from_raw_args(&toks(&["constraint", "scope", "nur", "harw-ops"]))
            .map(|c| c.args)
        {
            Ok(GoalArgs::Constraint { kind, description }) => {
                assert_eq!(kind.as_deref(), Some("scope"));
                assert_eq!(description.as_deref(), Some("nur harw-ops"));
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Constraint, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn from_raw_args_bind_and_unit_subcommands_parse() -> TestResult {
        match GoalCall::from_raw_args(&toks(&["bind", "p-1"])).map(|c| c.args) {
            Ok(GoalArgs::Bind { plan_id }) => assert_eq!(plan_id.as_deref(), Some("p-1")),
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet Bind, war: {other:?}"
                )));
            }
        }
        assert!(matches!(
            GoalCall::from_raw_args(&toks(&["check"])).map(|c| c.args),
            Ok(GoalArgs::Check)
        ));
        assert!(matches!(
            GoalCall::from_raw_args(&toks(&["show"])).map(|c| c.args),
            Ok(GoalArgs::Show)
        ));
        Ok(())
    }

    #[test]
    fn json_surface_deserializes_to_model_surface() -> TestResult {
        let value = serde_json::json!({ "action": "criteria", "description": "Tests grün" });
        match serde_json::from_value::<GoalCall>(value) {
            Ok(call) => {
                assert_eq!(call.surface, CallSurface::Model);
                assert!(matches!(call.args, GoalArgs::Criteria { .. }));
            }
            Err(error) => {
                return Err(TestError::Unexpected(format!(
                    "JSON-Deserialisierung schlug fehl: {error}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn human_only_actions_include_manual_receipts_and_terminal_states() {
        assert!(GoalArgs::Evidence {
            id: None, revision: None, target: None, selector: None, proof: None,
        }.is_human_only());
        assert!(GoalArgs::Achieve { reason: None }.is_human_only());
        assert!(GoalArgs::Abandon { reason: None }.is_human_only());
        assert!(!GoalArgs::Show.is_human_only());
        assert!(!GoalArgs::Check.is_human_only());
        assert!(!GoalArgs::Refine { statement: None }.is_human_only());
        assert!(!GoalArgs::Criteria { description: None }.is_human_only());
    }

    // ── Verfügbarkeit ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn missing_goal_store_is_not_available() -> TestResult {
        let mut services = ServiceMap::new();
        services.insert(PlanToolConfig::enabled_defaults());
        let (ctx, root) = context_with(services)?;

        let result = super::goal(&ctx, GoalCall::from_command(GoalArgs::Show)).await;
        cleanup(root);

        match result {
            Err(OpError::NotAvailable(message)) => {
                assert!(message.contains("kein Goal-Store"), "war: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet NotAvailable, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn disabled_config_is_not_available_and_names_the_switch() -> TestResult {
        let goal_store: Arc<dyn GoalStore> = Arc::new(InMemoryGoalStore::default());
        let mut services = ServiceMap::new();
        services.insert(goal_store);
        services.insert(PlanToolConfig::default());
        let (ctx, root) = context_with(services)?;

        let result = super::goal(&ctx, GoalCall::from_command(GoalArgs::Show)).await;
        cleanup(root);

        match result {
            Err(OpError::NotAvailable(message)) => {
                assert!(message.contains("[tools.plan] enabled"), "war: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet NotAvailable, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    // ── Autoritätsgrenze ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn achievement_requires_evidence_even_on_the_human_command_surface()
    -> TestResult {
        let (ctx, store, _plan, root) = context_with_stores()?;

        let set = run_command(&ctx, &["set", "g-1", "Autorität", "prüfen"]).await;
        let criterion = run_command(&ctx, &["criteria", "Tests", "grün"]).await;

        let via_model = super::goal(
            &ctx,
            GoalCall::from_model(GoalArgs::Achieve {
                reason: Some("ich finde es fertig".to_owned()),
            }),
        )
        .await;
        let status_after_model = store.current().map(|goal| goal.status);
        let history_after_model = store.history(None).map(|events| events.len());

        let via_command = run_command(&ctx, &["achieve", "alle", "Kriterien", "belegt"]).await;
        let status_after_command = store.current().map(|goal| goal.status);
        cleanup(root);

        assert!(set.is_ok(), "set schlug fehl: {set:?}");
        assert!(criterion.is_ok(), "criteria schlug fehl: {criterion:?}");

        match via_model {
            Err(OpError::NotAvailable(message)) => {
                assert!(
                    message.contains("menschlicher Akteur"),
                    "die Begründung muss die Autoritätsgrenze nennen: {message}"
                );
                assert!(message.contains("goal achieve"), "war: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "Modell-Fläche muss abgelehnt werden, war: {other:?}"
                )));
            }
        }
        assert_eq!(
            status_after_model.ok(),
            Some(GoalStatus::Active),
            "der abgelehnte Versuch darf den Status nicht verändern"
        );
        assert_eq!(
            history_after_model.ok(),
            Some(2),
            "der abgelehnte Versuch darf keinen Eintrag in der Goal-History hinterlassen"
        );

        assert!(via_command.is_err(), "Command-Fläche: {via_command:?}");
        assert_eq!(status_after_command.ok(), Some(GoalStatus::Active));
        Ok(())
    }

    #[tokio::test]
    async fn a_valid_driver_marker_without_terminal_job_cannot_close_the_goal() -> TestResult {
        let (op, store, _plan, root) = context_with_stores()?;
        run_command(&op, &["set", "g-1", "Check"]).await.map_err(ctx("set"))?;
        run_command(&op, &["criteria", "Build"]).await.map_err(ctx("criterion"))?;
        let mut goal = store.current().map_err(ctx("read"))?;
        goal.acceptance_criteria[0].verification = vec![super::VerificationStep::Command {
            cmd: "check".into(), expect_exit: 0,
        }];
        let receipt = EvidenceRef {
            actor: "runtime:work-driver".into(), locator: harw_plan::goal::command_receipt_locator("check", 0),
            attached_at: OffsetDateTime::UNIX_EPOCH, kind: EvidenceKind::VerifiedCommand,
            digest: Some(harw_types::ContentDigest::of(b"observation")),
        };
        let marker = harw_plan::goal::verification_marker(
            &goal, "work-1", 1, harw_types::ContentDigest::of(b"scope"),
            std::slice::from_ref(&receipt),
        ).map_err(ctx("marker"))?;
        goal.evidence.extend([receipt, marker]);
        goal.revision += 2;
        assert!(harw_plan::goal::verified_batch(&goal).is_ok());
        assert!(super::require_driver_completion(&op, &goal).is_err());
        cleanup(root);
        Ok(())
    }

    #[tokio::test]
    async fn manual_receipts_bind_criterion_and_invariant_before_achievement() -> TestResult {
        let (op, store, _plan, root) = context_with_stores()?;
        run_command(&op, &["set", "g-1", "Review"]).await.map_err(ctx("set"))?;
        let criterion = run_command(&op, &["criteria", "Tests grün"]).await.map_err(ctx("criterion"))?;
        assert!(criterion.contains("/goal evidence g-1 2 criterion 1"));
        assert!(run_command(&op, &["invariant", "Tests grün"]).await.is_err());
        assert!(run_command(&op, &["criteria", "Tests grün"]).await.is_err());
        let invariant = run_command(&op, &["invariant", "Daten erhalten"]).await.map_err(ctx("invariant"))?;
        assert!(invariant.contains("/goal evidence g-1 3 invariant inv-1"));
        for invalid in [
            ["evidence", "g-1", "2", "criterion", "1", "stale"],
            ["evidence", "other", "3", "criterion", "1", "foreign"],
            ["evidence", "g-1", "3", "criterion", "0", "zero"],
            ["evidence", "g-1", "3", "criterion", "2", "absent"],
            ["evidence", "g-1", "3", "invariant", "inv-2", "absent"],
            ["evidence", "g-1", "3", "worker", "1", "unknown"],
            ["evidence", "g-1", "3", "criterion", "1", "   "],
        ] {
            assert!(run_command(&op, &invalid).await.is_err());
        }
        assert_eq!(store.revision(), 3);
        let receipt = run_command(&op, &["evidence", "g-1", "3", "criterion", "1", "Review", "R42"])
            .await.map_err(ctx("manual criterion"))?;
        assert!(!receipt.contains("R42"));
        assert!(run_command(&op, &["achieve", "zu früh"]).await.is_err());
        let goal = store.current().map_err(ctx("receipt"))?;
        let item = &goal.evidence[0];
        assert_eq!(item.kind, EvidenceKind::Manual);
        assert_eq!(item.locator, "Tests grün");
        assert!(item.actor.starts_with("human:uid:1000@"));
        let workspace = op.sandbox().workspace();
        let expected = harw_types::ContentDigest::of_domain_stream("harw.goal.manual-receipt.v1", |w| {
            serde_json::to_writer(w, &(
                &item.actor, &goal.tenant, workspace.tenant(), workspace.workspace(),
                &goal.id, 3_u64, &goal.plan_id, goal.plan_revision,
                "criterion", "1", "Tests grün", "Review R42",
            ))
        }).map_err(ctx("receipt digest"))?;
        assert_eq!(item.digest, Some(expected));
        run_command(&op, &["evidence", "g-1", "4", "invariant", "inv-1", "Abgleich R43"])
            .await.map_err(ctx("manual invariant"))?;
        run_command(&op, &["achieve", "geprüft"]).await.map_err(ctx("achieve"))?;
        let goal = store.current().map_err(ctx("current"))?;
        assert_eq!(goal.status, GoalStatus::Achieved);
        assert_eq!(goal.evidence[1].locator, "Daten erhalten");
        assert!(run_command(&op, &["evidence", "g-1", "6", "criterion", "1", "late"]).await.is_err());
        cleanup(root);
        Ok(())
    }

    #[tokio::test]
    async fn manual_receipts_are_unavailable_to_models_even_with_command_tokens() -> TestResult {
        let (op, store, _plan, root) = context_with_stores()?;
        run_command(&op, &["set", "g-1", "Review"]).await.map_err(ctx("set"))?;
        run_command(&op, &["criteria", "Prüfen"]).await.map_err(ctx("criterion"))?;
        let tokens = ["evidence", "g-1", "2", "criterion", "1", "R42"];
        let args = GoalCall::from_raw_args(&toks(&tokens)).map_err(ctx("tokens"))?.args;
        assert!(matches!(
            super::goal(&op, GoalCall::from_model(args)).await, Err(OpError::NotAvailable(_))
        ));
        assert!(serde_json::from_value::<GoalCall>(serde_json::json!({
            "action": "evidence", "id": "g-1", "revision": "2",
            "target": "criterion", "selector": "1", "proof": "R42"
        })).is_err());
        let schema = <GoalCall as harw_operations::OpArgsSchema>::json_schema();
        let json = serde_json::to_string(&schema).map_err(ctx("schema"))?;
        assert!(!json.contains("evidence") && !json.contains("proof"));
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(&store));
        services.insert(PlanToolConfig::enabled_defaults());
        services.insert(Principal::trusted_ingress(
            PrincipalKind::Model, "mock", IngressSurface::Cli, PermissionTier::Operator,
        ));
        let (model, other) = context_with(services)?;
        assert!(matches!(run_command(&model, &tokens).await, Err(OpError::NotAvailable(_))));
        assert_eq!(store.revision(), 2);
        assert!(store.current().map_err(ctx("unchanged"))?.evidence.is_empty());
        cleanup(other);
        cleanup(root);
        Ok(())
    }

    #[tokio::test]
    async fn abandon_is_rejected_on_the_model_tool_surface() -> TestResult {
        let (ctx, _store, _plan, root) = context_with_stores()?;
        let set = run_command(&ctx, &["set", "g-1", "Autorität", "prüfen"]).await;
        let result = super::goal(
            &ctx,
            GoalCall::from_model(GoalArgs::Abandon {
                reason: Some("lohnt nicht".to_owned()),
            }),
        )
        .await;
        cleanup(root);

        assert!(set.is_ok(), "set schlug fehl: {set:?}");
        assert!(matches!(result, Err(OpError::NotAvailable(_))));
        Ok(())
    }

    #[tokio::test]
    async fn the_second_boundary_rejects_a_model_actor_inside_harw_plan() -> TestResult {
        // Defense in depth: dieselbe Aktion direkt am Store, mit einem
        // `model:`-Akteur — die Flächen-Grenze dieses Moduls wird bewusst
        // umgangen, `validate_goal_action` muss trotzdem ablehnen.
        let store = InMemoryGoalStore::default();
        let (ctx, _root) = context_with(ServiceMap::new())?;
        let seeded = store.apply(
            GoalAction::Set {
                goal: super::new_goal("g-1", "Zweite Grenze".to_owned(), &ctx),
            },
            "human:tester",
        );
        let with_criterion = store.apply(
            GoalAction::AddCriterion {
                criterion: super::new_criterion("Tests grün"),
            },
            "human:tester",
        );
        let result = store.apply(
            GoalAction::SetStatus {
                status: GoalStatus::Achieved,
                reason: None,
            },
            "model:opus",
        );

        assert!(seeded.is_ok(), "Fixture schlug fehl: {seeded:?}");
        assert!(with_criterion.is_ok(), "Fixture: {with_criterion:?}");
        assert!(
            matches!(result, Err(PlanError::ActorNotAuthorized { .. })),
            "harw-plan muss den model:-Akteur ablehnen, war: {result:?}"
        );
        Ok(())
    }

    // ── Bewertung ────────────────────────────────────────────────────────────

    #[tokio::test]
    async fn check_reports_fifty_percent_when_one_of_two_criteria_is_covered() -> TestResult {
        let (ctx, _store, plan_store, root) = context_with_stores()?;
        seed_completed_plan(plan_store.as_ref(), "Tests grün")?;

        let set = run_command(&ctx, &["set", "g-1", "Halbe", "Strecke"]).await;
        let first = run_command(&ctx, &["criteria", "Tests", "grün"]).await;
        let second = run_command(&ctx, &["criteria", "Doku", "vollständig"]).await;
        let check = run_command(&ctx, &["check"]).await;
        cleanup(root);

        assert!(set.is_ok(), "set schlug fehl: {set:?}");
        assert!(first.is_ok(), "erstes Kriterium: {first:?}");
        assert!(second.is_ok(), "zweites Kriterium: {second:?}");

        match check {
            Ok(text) => {
                assert!(
                    text.contains("Coverage: 50 % (1 von 2 Kriterien belegt)"),
                    "erwartet 50 %, war:\n{text}"
                );
                assert!(text.contains("Erfüllt (1):"), "war:\n{text}");
                assert!(text.contains("1. Tests grün"), "war:\n{text}");
                assert!(text.contains("Offen (1):"), "war:\n{text}");
                assert!(text.contains("2. Doku vollständig"), "war:\n{text}");
            }
            Err(error) => {
                return Err(TestError::Unexpected(format!("check schlug fehl: {error}")));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn show_lists_statement_criteria_status_and_coverage() -> TestResult {
        let (ctx, _store, plan_store, root) = context_with_stores()?;
        seed_completed_plan(plan_store.as_ref(), "Tests grün")?;

        let set = run_command(&ctx, &["set", "g-1", "Sichtbar", "machen"]).await;
        let criterion = run_command(&ctx, &["criteria", "Tests", "grün"]).await;
        let constraint = run_command(&ctx, &["constraint", "scope", "nur", "harw-ops"]).await;
        let question = run_command(&ctx, &["question", "Wer", "prüft?"]).await;
        let show = run_command(&ctx, &["show"]).await;
        cleanup(root);

        assert!(set.is_ok(), "set: {set:?}");
        assert!(criterion.is_ok(), "criteria: {criterion:?}");
        assert!(constraint.is_ok(), "constraint: {constraint:?}");
        assert!(question.is_ok(), "question: {question:?}");

        match show {
            Ok(text) => {
                assert!(text.contains("Ziel g-1 [active]"), "war:\n{text}");
                assert!(text.contains("Statement: Sichtbar machen"), "war:\n{text}");
                assert!(text.contains("Kriterien (1):"), "war:\n{text}");
                assert!(text.contains("[scope] nur harw-ops"), "war:\n{text}");
                assert!(text.contains("1. Wer prüft?"), "war:\n{text}");
                assert!(
                    text.contains("Coverage: 100 % (1 von 1 Kriterien belegt)"),
                    "war:\n{text}"
                );
            }
            Err(error) => {
                return Err(TestError::Unexpected(format!("show schlug fehl: {error}")));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn show_without_a_goal_points_at_goal_set() -> TestResult {
        let (ctx, _store, _plan, root) = context_with_stores()?;
        let result = super::goal(&ctx, GoalCall::from_command(GoalArgs::Show)).await;
        cleanup(root);

        match result {
            Err(OpError::InvalidArguments(message)) => {
                assert!(message.contains("goal set"), "war: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet InvalidArguments, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn set_refuses_to_replace_a_live_goal_and_names_what_would_be_lost() -> TestResult {
        let (ctx, _store, _plan, root) = context_with_stores()?;
        let set = run_command(&ctx, &["set", "g-1", "Erstes", "Ziel"]).await;
        let criterion = run_command(&ctx, &["criteria", "Tests", "grün"]).await;
        let replaced = run_command(&ctx, &["set", "g-2", "Zweites", "Ziel"]).await;
        cleanup(root);

        assert!(set.is_ok(), "set: {set:?}");
        assert!(criterion.is_ok(), "criteria: {criterion:?}");
        match replaced {
            Err(OpError::InvalidArguments(message)) => {
                assert!(message.contains("g-1"), "war: {message}");
                assert!(message.contains("goal refine"), "war: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet InvalidArguments, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    /// Runde 7, Teil B4: ein aktives Ziel ohne Kriterien und Invarianten
    /// blockiert `goal set` nicht; es wird als `superseded` abgelöst.
    #[tokio::test]
    async fn set_replaces_an_empty_live_goal_and_marks_it_superseded() -> TestResult {
        let (op_ctx, store, _plan, root) = context_with_stores()?;
        let set = run_command(&op_ctx, &["set", "g-leer", "Altes", "Ziel"]).await;
        let replaced = run_command(&op_ctx, &["set", "g-neu", "Neues", "Ziel"]).await;
        let current = store.current();
        let superseded = store.history(None).map(|events| {
            events.iter().any(|event| {
                matches!(
                    &event.action,
                    GoalAction::SetStatus {
                        status: GoalStatus::Superseded,
                        ..
                    }
                )
            })
        });
        cleanup(root);

        assert!(set.is_ok(), "set: {set:?}");
        let replaced = replaced.map_err(ctx("zweites set"))?;
        assert!(replaced.contains("Ziel 'g-neu' gesetzt"), "{replaced}");
        assert!(replaced.contains("g-leer"), "Hinweis fehlt: {replaced}");
        assert!(replaced.contains("superseded"), "Hinweis fehlt: {replaced}");
        let current = current.map_err(ctx("current"))?;
        assert_eq!(current.id.as_str(), "g-neu");
        assert_eq!(current.status, GoalStatus::Active);
        assert!(
            superseded.map_err(ctx("history"))?,
            "das alte Ziel ist als superseded protokolliert"
        );
        Ok(())
    }

    #[tokio::test]
    async fn refine_changes_the_statement_and_keeps_the_criteria() -> TestResult {
        let (ctx, store, _plan, root) = context_with_stores()?;
        let set = run_command(&ctx, &["set", "g-1", "Alter", "Wortlaut"]).await;
        let criterion = run_command(&ctx, &["criteria", "Tests", "grün"]).await;
        let refined = run_command(&ctx, &["refine", "Neuer", "Wortlaut"]).await;
        let goal = store.current();
        cleanup(root);

        assert!(set.is_ok(), "set: {set:?}");
        assert!(criterion.is_ok(), "criteria: {criterion:?}");
        assert!(refined.is_ok(), "refine: {refined:?}");
        match goal {
            Ok(goal) => {
                assert_eq!(goal.statement, "Neuer Wortlaut");
                assert_eq!(goal.acceptance_criteria.len(), 1);
            }
            Err(error) => {
                return Err(TestError::Unexpected(format!(
                    "Ziel lesen schlug fehl: {error}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn bind_uses_the_revision_of_the_loaded_plan() -> TestResult {
        let (ctx, store, plan_store, root) = context_with_stores()?;
        seed_completed_plan(plan_store.as_ref(), "Tests grün")?;
        let expected = plan_store.revision();

        let set = run_command(&ctx, &["set", "g-1", "Binden"]).await;
        let bound = run_command(&ctx, &["bind", "p-1"]).await;
        let goal = store.current();
        cleanup(root);

        assert!(set.is_ok(), "set: {set:?}");
        assert!(bound.is_ok(), "bind: {bound:?}");
        match goal {
            Ok(goal) => {
                assert_eq!(goal.plan_id, Some(PlanId::new("p-1")));
                assert_eq!(goal.plan_revision, Some(expected));
            }
            Err(error) => {
                return Err(TestError::Unexpected(format!(
                    "Ziel lesen schlug fehl: {error}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn unknown_constraint_kind_is_rejected_with_the_full_value_list() -> TestResult {
        let (ctx, _store, _plan, root) = context_with_stores()?;
        let set = run_command(&ctx, &["set", "g-1", "Rahmen"]).await;
        let result = run_command(&ctx, &["constraint", "wetter", "sonnig"]).await;
        cleanup(root);

        assert!(set.is_ok(), "set: {set:?}");
        match result {
            Err(OpError::InvalidArguments(message)) => {
                assert!(message.contains("wetter"), "war: {message}");
                assert!(message.contains("policy"), "Werteliste fehlt: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet InvalidArguments, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn the_owner_sets_replaces_and_clears_priority_due_date_and_dependencies() -> TestResult {
        let (op_ctx, store, _plan, root) = context_with_stores()?;
        let run = async |tokens: &[&str]| {
            run_command(&op_ctx, tokens)
                .await
                .map_err(ctx("goal constraint"))?;
            store.current().map_err(ctx("Ziel lesen"))
        };
        run(&["set", "g-1", "Rahmen"]).await?;
        let goal = run(&["constraint", "time", "2020-01-01T00:00:00Z"]).await?;
        assert_eq!(goal.due_at(), None, "Freitext ist keine Frist");

        run(&["constraint", "priority", "low"]).await?;
        let goal = run(&["constraint", "priority", "HIGH"]).await?;
        assert_eq!(goal.priority(), Some(GoalPriority::High));
        run(&["constraint", "due", "2030-01-01T00:00:00Z"]).await?;
        let goal = run(&["constraint", "due", "2020-06-01T12:00:00+02:00"]).await?;
        assert_eq!(
            goal.due_at().map(|at| at.unix_timestamp()),
            Some(1_591_005_600)
        );
        run(&["constraint", "goal", "g-2"]).await?;
        let goal = run(&["constraint", "goal", "g-3"]).await?;
        assert!(goal.depends_on().map(GoalId::as_str).eq(["g-2", "g-3"]));
        // Je eine Angabe für Freitext, Priorität und Frist, dazu zwei Ziele.
        assert_eq!(goal.constraints.len(), 5);
        assert_eq!(goal.status, GoalStatus::Active, "eine Frist beendet nichts");
        let shown = run_command(&op_ctx, &["show"]).await.map_err(ctx("show"))?;
        for line in ["[policy] priority: high", "[dependency] g-2", "[active]"] {
            assert!(shown.contains(line), "{line} fehlt:\n{shown}");
        }

        run(&["constraint", "priority", "none"]).await?;
        run(&["constraint", "due", "none"]).await?;
        let goal = run(&["constraint", "goal", "none"]).await?;
        cleanup(root);
        assert_eq!((goal.priority(), goal.due_at()), (None, None));
        assert_eq!(goal.depends_on().count(), 0);
        assert_eq!(goal.constraints.len(), 1);
        assert_eq!(goal.constraints[0].statement, "2020-01-01T00:00:00Z");
        Ok(())
    }

    #[tokio::test]
    async fn bad_values_and_models_change_no_priority_due_date_or_dependency() -> TestResult {
        let (op_ctx, store, _plan, root) = context_with_stores()?;
        for tokens in [
            &["set", "g-1", "Rahmen"][..],
            &["constraint", "goal", "g-2"],
        ] {
            run_command(&op_ctx, tokens).await.map_err(ctx("Fixture"))?;
        }
        let before = store.revision();
        for tokens in [
            &["constraint", "priority", "urgent"][..],
            &["constraint", "due", "tomorrow"],
            &["constraint", "due", "2030-01-01"],
            &["constraint", "due"],
            &["constraint", "goal", "g-1"],
            &["constraint", "goal", "g-2"],
            &["constraint", "goal", "g-3", "g-4"],
        ] {
            let result = run_command(&op_ctx, tokens).await;
            assert!(
                matches!(result, Err(OpError::InvalidArguments(_))),
                "{tokens:?}: {result:?}"
            );
        }
        for (kind, value) in [("priority", "high"), ("due", "none"), ("goal", "none")] {
            let call = GoalCall::from_model(GoalArgs::Constraint {
                kind: Some(kind.to_owned()),
                description: Some(value.to_owned()),
            });
            let result = super::goal(&op_ctx, call).await;
            assert!(
                matches!(result, Err(OpError::NotAvailable(_))),
                "{kind}: {result:?}"
            );
        }
        let after = store.revision();
        cleanup(root);
        assert_eq!(after, before);
        Ok(())
    }

    #[tokio::test]
    async fn missing_arguments_report_the_usage_line() -> TestResult {
        let (ctx, _store, _plan, root) = context_with_stores()?;
        let result = super::goal(
            &ctx,
            GoalCall::from_command(GoalArgs::Set {
                id: None,
                statement: None,
            }),
        )
        .await;
        cleanup(root);

        match result {
            Err(OpError::InvalidArguments(message)) => {
                assert!(message.contains("goal set"), "war: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet InvalidArguments, war: {other:?}"
                )));
            }
        }
        Ok(())
    }

    // ── Mandanten-Scope (H12) ────────────────────────────────────────────────

    /// Kontext über **gegebenen** Stores, optional an einen Mandanten gebunden.
    fn tenant_context(
        goals: &Arc<dyn GoalStore>,
        plans: &Arc<dyn PlanStore>,
        tenant: Option<&str>,
    ) -> TestResult<(OpContext, std::path::PathBuf)> {
        let mut services = ServiceMap::new();
        services.insert(Arc::clone(goals));
        services.insert(Arc::clone(plans));
        services.insert(PlanToolConfig::enabled_defaults());
        let (ctx, root) = context_with(services)?;
        Ok(match tenant {
            Some(name) => (ctx.with_tenant(TenantId::from_str(name)), root),
            None => (ctx, root),
        })
    }

    fn fresh_stores() -> (Arc<dyn GoalStore>, Arc<dyn PlanStore>) {
        (
            Arc::new(InMemoryGoalStore::default()),
            Arc::new(InMemoryPlanStore::new()),
        )
    }

    #[tokio::test]
    async fn goal_set_records_the_callers_tenant() -> TestResult {
        let (goals, plans) = fresh_stores();
        let (scoped, scoped_root) = tenant_context(&goals, &plans, Some("tenant-a"))?;
        let set = run_command(&scoped, &["set", "g-a", "Ziel", "von", "A"]).await;
        let tenant = goals.current().map(|goal| goal.tenant);

        let (other_goals, other_plans) = fresh_stores();
        let (unscoped, unscoped_root) = tenant_context(&other_goals, &other_plans, None)?;
        let unscoped_set = run_command(&unscoped, &["set", "g-free", "Ziel"]).await;
        let untenanted = other_goals.current().map(|goal| goal.tenant);
        cleanup(scoped_root);
        cleanup(unscoped_root);

        set.map_err(ctx("gescoptes goal set"))?;
        unscoped_set.map_err(ctx("ungescoptes goal set"))?;
        assert_eq!(
            tenant.map_err(ctx("Ziel lesen"))?,
            Some(TenantId::from_str("tenant-a"))
        );
        assert_eq!(untenanted.map_err(ctx("Ziel lesen"))?, None);
        Ok(())
    }

    #[tokio::test]
    async fn foreign_goal_fails_exactly_like_a_missing_goal() -> TestResult {
        let (goals, plans) = fresh_stores();
        let (owner, owner_root) = tenant_context(&goals, &plans, Some("tenant-a"))?;
        run_command(&owner, &["set", "g-a", "Ziel", "von", "A"])
            .await
            .map_err(ctx("goal set als tenant-a"))?;
        run_command(&owner, &["criteria", "Tests", "grün"])
            .await
            .map_err(ctx("Kriterium als tenant-a"))?;
        let before = goals.current().map_err(ctx("Ziel vorher"))?;

        let (foreign, foreign_root) = tenant_context(&goals, &plans, Some("tenant-b"))?;
        let (empty_goals, empty_plans) = fresh_stores();
        let (missing, missing_root) = tenant_context(&empty_goals, &empty_plans, Some("tenant-b"))?;

        let commands: [&[&str]; 11] = [
            &["evidence", "g-a", "2", "criterion", "1", "Prüfbericht"],
            &["show"],
            &["check"],
            &["refine", "Neu"],
            &["criteria", "mehr"],
            &["invariant", "stabil"],
            &["constraint", "budget", "klein"],
            &["question", "wer?"],
            &["bind", "p-1"],
            &["achieve", "fertig"],
            &["abandon", "egal"],
        ];
        let mut mismatches = Vec::new();
        for command in commands {
            let seen = run_command(&foreign, command).await;
            let reference = run_command(&missing, command).await;
            if seen.is_ok() || format!("{seen:?}") != format!("{reference:?}") {
                mismatches.push(format!("{command:?}: {seen:?} ≠ {reference:?}"));
            }
        }
        let after = goals.current().map_err(ctx("Ziel nachher"));
        cleanup(owner_root);
        cleanup(foreign_root);
        cleanup(missing_root);

        assert!(mismatches.is_empty(), "{mismatches:#?}");
        let after = after?;
        assert_eq!(after.revision, before.revision, "fremdes Ziel unverändert");
        assert_eq!(after.statement, before.statement);
        assert_eq!(after.status, GoalStatus::Active);
        Ok(())
    }

    #[tokio::test]
    async fn goal_set_never_replaces_a_foreign_goal() -> TestResult {
        let (goals, plans) = fresh_stores();
        let (owner, owner_root) = tenant_context(&goals, &plans, Some("tenant-a"))?;
        run_command(&owner, &["set", "g-a", "Ziel", "von", "A"])
            .await
            .map_err(ctx("goal set als tenant-a"))?;
        let (foreign, foreign_root) = tenant_context(&goals, &plans, Some("tenant-b"))?;
        let result = run_command(&foreign, &["set", "g-b", "Ziel", "von", "B"]).await;
        let kept = goals.current();
        cleanup(owner_root);
        cleanup(foreign_root);

        match result {
            Err(OpError::NotAvailable(message)) => {
                assert!(message.contains("Mandanten-Scope"), "{message}");
                assert!(
                    !message.contains("tenant-a"),
                    "nennt den Mandanten: {message}"
                );
                assert!(!message.contains("g-a"), "nennt das Ziel: {message}");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "erwartet NotAvailable, war: {other:?}"
                )));
            }
        }
        let kept = kept.map_err(ctx("Ziel lesen"))?;
        assert_eq!(kept.id.as_str(), "g-a");
        assert_eq!(kept.tenant, Some(TenantId::from_str("tenant-a")));
        Ok(())
    }

    #[tokio::test]
    async fn unscoped_caller_sees_a_tenant_goal_and_scoped_caller_not_a_legacy_one() -> TestResult {
        let (goals, plans) = fresh_stores();
        let (owner, owner_root) = tenant_context(&goals, &plans, Some("tenant-a"))?;
        run_command(&owner, &["set", "g-a", "Ziel", "von", "A"])
            .await
            .map_err(ctx("goal set als tenant-a"))?;
        let (unscoped, unscoped_root) = tenant_context(&goals, &plans, None)?;
        let shown = run_command(&unscoped, &["show"]).await;

        let (legacy_goals, legacy_plans) = fresh_stores();
        let (legacy_owner, legacy_root) = tenant_context(&legacy_goals, &legacy_plans, None)?;
        run_command(&legacy_owner, &["set", "g-legacy", "Altziel"])
            .await
            .map_err(ctx("ungescoptes goal set"))?;
        let (scoped, scoped_root) = tenant_context(&legacy_goals, &legacy_plans, Some("tenant-a"))?;
        let hidden = run_command(&scoped, &["show"]).await;
        cleanup(owner_root);
        cleanup(unscoped_root);
        cleanup(legacy_root);
        cleanup(scoped_root);

        let shown = shown.map_err(ctx("ungescoptes goal show"))?;
        assert!(shown.contains("g-a"), "{shown}");
        assert!(
            matches!(hidden, Err(OpError::InvalidArguments(ref message)) if message.contains("goal set")),
            "{hidden:?}"
        );
        Ok(())
    }
}
