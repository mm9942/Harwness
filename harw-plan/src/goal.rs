//! Goal-Typen für `harw-plan` — Desired State statt Plan.
//!
//! # Goal ≠ Plan (philosophy.md §5)
//! Ein Goal beschreibt, was am Ende **wahr sein muss**: Invarianten, Akzeptanzkriterien,
//! Constraints. Es ist kein langer Prompt und kein Plan — der Plan ist nur die aktuell
//! gewählte Strategie, um das Goal zu erreichen. Ein Context-Compact, ein Modellwechsel
//! oder ein gescheiterter Worker dürfen das Goal deshalb **niemals** reduzieren:
//! [`GoalPatch`] (für [`GoalAction::Refine`]) und [`GoalAction::Condense`] können
//! `statement` und `open_questions` verdichten. `invariants` erreichen beide gar nicht,
//! `acceptance_criteria` erreicht `Condense` nicht und ein `Refine` eines Modells nie:
//! beide wachsen nur über [`GoalAction::AddCriterion`] / [`GoalAction::AddInvariant`].
//! Die einzige Ausnahme ist [`GoalPatch::draft_criteria`]: ein Mensch bearbeitet einen
//! Entwurf, den noch niemand verfolgt. [`validate_goal_action`] prüft dafür Akteur und
//! Status, unabhängig vom Aufrufer.
//!
//! # Priorität, Frist und Abhängigkeiten
//! Ein [`GoalTerm`] ist der lesbare Teil einer [`Constraint`]. Er ist nur eine Angabe:
//! kein Term startet, blockiert oder beendet etwas, und nichts in diesem Modul wertet
//! ihn aus. Ein Store hält genau ein Goal, eine Abhängigkeit nennt das andere Goal
//! deshalb nur mit seiner ID. Ein Entwurf neben dem aktuellen Ziel liegt in einem
//! eigenen Store.
//!
//! # Runtime besitzt Status, Modell schlägt vor
//! Ein Modell darf ein Goal per [`GoalAction::SetStatus`] vorschlagen, aber nur ein
//! menschlicher Akteur (`actor` beginnt nicht mit `"model:"`) darf es als `Achieved`
//! oder `Abandoned` erklären. [`validate_goal_action`] weist den Versuch eines
//! Modell-Akteurs mit [`PlanError::ActorNotAuthorized`] zurück — die Runtime (bzw.
//! der Mensch, der sie bedient) entscheidet über Zielerreichung, das Modell schlägt nur
//! vor.
//!
//! # Verantwortungsbereich
//! - Typisierte Kennung [`GoalId`] und Lebenszyklus-Status [`GoalStatus`].
//! - Domänentypen [`Invariant`], [`ConstraintKind`], [`Constraint`], [`GoalTerm`],
//!   [`GoalPriority`] und der Aggregat-Typ [`Goal`] selbst.
//! - Mutationsvokabular [`GoalAction`] / [`GoalPatch`] und das persistente Ergebnis
//!   [`GoalEvent`].
//! - Store-Schnittstelle [`GoalStore`].
//! - Reine Funktionen [`validate_goal_action`], [`apply_goal_action`],
//!   [`evaluate_goal`] und der Report-Typ [`GoalReport`].
//!
//! # Nicht in dieser Datei
//! Die persistenten Store-Implementierungen [`crate::goal_store::InMemoryGoalStore`]
//! und [`crate::goal_store::FileGoalStore`] liegen in `goal_store.rs`. Diese Datei
//! bleibt bewusst frei von Persistenz: [`validate_goal_action`] und
//! [`apply_goal_action`] sind reine Funktionen und dadurch ohne Dateisystem
//! testbar — die Stores rufen sie nur auf.
//!
//! # Concurrency
//! Alle Typen sind reine Werttypen (`Clone`, kein internes Mutex). [`GoalStore`] ist
//! `Send + Sync`; Implementierungen müssen selbst für Thread-Sicherheit sorgen
//! (analog zu `PlanStore`).
//!
//! # Fehler
//! [`validate_goal_action`] und [`GoalStore`] geben [`PlanError`] zurück, insbesondere
//! die goal-spezifischen Varianten `GoalNotFound`, `GoalTransitionReserved`,
//! `ActorNotAuthorized` und `InvalidId`.

use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::error::{PlanError, PlanResult};
use crate::ids::{PlanId, RevisionId, TaskId};
use crate::types::{Criterion, EvidenceKind, EvidenceRef, Plan, PlanNodeStatus, VerificationStep};

/// Höchstzahl der Goals, von denen ein Goal abhängen kann.
pub const MAX_GOAL_DEPENDENCIES: usize = 8;

/// Eindeutiger Bezeichner eines Goals.
///
/// # Description
/// Newtype über `String`, im Stil von [`crate::ids::PlanId`]. Formatierung ist nicht
/// erzwungen; empfohlen wird eine UUID v4 oder eine monotone Kurz-ID.
///
/// # Examples
/// ```rust,no_run
/// use harw_plan::goal::GoalId;
/// let id: GoalId = "goal-001".parse().unwrap();
/// assert_eq!(id.as_str(), "goal-001");
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct GoalId(String);

impl GoalId {
    /// Erstellt eine neue `GoalId` aus einem String.
    ///
    /// # Arguments
    /// - `s` (`impl Into<String>`): roher Bezeichner.
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    /// Gibt die innere String-Repräsentation zurück.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for GoalId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for GoalId {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Self(s.to_owned()))
    }
}

/// Lebenszyklus-Status eines Goals.
///
/// # Description
/// Übergänge werden durch die Status-Matrix in [`validate_goal_action`] geprüft.
/// `Achieved`, `Abandoned` und `Superseded` sind terminal.
///
/// # Concurrency
/// `Copy` + `Send + Sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    /// Entwurf — noch nicht aktiv verfolgt.
    Draft,
    /// Aktiv verfolgt.
    Active,
    /// Blockiert durch ein externes Hindernis.
    Blocked,
    /// Erreicht (terminal, nur durch einen menschlichen Akteur setzbar).
    Achieved,
    /// Aufgegeben (terminal, nur durch einen menschlichen Akteur setzbar).
    Abandoned,
    /// Durch ein neueres Goal ersetzt (terminal).
    Superseded,
}

/// Eine Invariante, die über die gesamte Lebensdauer des Goals gelten muss.
///
/// # Description
/// Im Unterschied zu [`Criterion`] beschreibt eine Invariante keinen einmaligen
/// Endzustand, sondern eine Bedingung, die während der gesamten Zielverfolgung nicht
/// verletzt werden darf (z. B. "keine Downtime", "Budget X nicht überschreiten").
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Invariant {
    /// Stabiler Bezeichner der Invariante (innerhalb des Goals eindeutig).
    pub id: String,
    /// Menschenlesbare Beschreibung der Invariante.
    pub statement: String,
    /// Verifikationsschritte, die belegen, dass die Invariante (weiterhin) gilt.
    pub verification: Vec<VerificationStep>,
}

/// Art eines Constraints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConstraintKind {
    /// Budget- bzw. Kostenrahmen.
    Budget,
    /// Scope-Grenze (was explizit nicht angefasst werden darf).
    Scope,
    /// Policy- bzw. Compliance-Vorgabe.
    Policy,
    /// Zeitliche Vorgabe (Deadline, Zeitfenster).
    Time,
    /// Abhängigkeit von einer externen Ressource oder einem anderen Team.
    Dependency,
}

/// Eine Rahmenbedingung, innerhalb derer das Goal verfolgt werden muss.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Constraint {
    /// Art der Rahmenbedingung.
    pub kind: ConstraintKind,
    /// Menschenlesbare Beschreibung der Rahmenbedingung.
    pub statement: String,
    /// Strukturierte Angabe, falls die Rahmenbedingung eine ist.
    ///
    /// Bestehende Zeilen haben keine: sie behalten ihre genaue Bedeutung und
    /// serialisieren byte-identisch, Digests über das Goal bleiben also gültig. Ein
    /// Freitext wird nie als Term gelesen, auch nicht bei [`ConstraintKind::Time`]
    /// oder [`ConstraintKind::Dependency`].
    ///
    /// Eine ältere Programmversion liest eine neue Zeile, zeigt `statement` als
    /// gewöhnlichen Freitext und ignoriert `term`. Schreibt sie das Goal danach, bleibt
    /// der Text, aber die Struktur ist weg: diese Version sieht dann eine einfache
    /// Rahmenbedingung und keine Frist, Priorität oder Abhängigkeit mehr.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub term: Option<GoalTerm>,
}

/// Priorität eines Goals. Sie ordnet nur für den Leser.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalPriority {
    /// Kann warten.
    Low,
    /// Üblich.
    Normal,
    /// Zuerst.
    High,
}

/// Strukturierte Angabe einer [`Constraint`] (siehe Modulkopf).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GoalTerm {
    /// Priorität des Goals.
    Priority {
        /// Die gewählte Stufe.
        priority: GoalPriority,
    },
    /// Frist des Goals.
    Due {
        /// Zeitpunkt, bis zu dem das Goal erreicht sein soll.
        #[serde(with = "time::serde::rfc3339")]
        at: OffsetDateTime,
    },
    /// Abhängigkeit von einem anderen Goal, dessen Stand hier unbekannt ist.
    Goal {
        /// ID des anderen Goals.
        id: GoalId,
    },
}

impl From<GoalTerm> for Constraint {
    /// Der Text bleibt auch ohne `term` verständlich (ältere Programmversion).
    fn from(term: GoalTerm) -> Self {
        let (kind, statement) = match &term {
            GoalTerm::Priority { priority } => (
                ConstraintKind::Policy,
                match priority {
                    GoalPriority::Low => "priority: low",
                    GoalPriority::Normal => "priority: normal",
                    GoalPriority::High => "priority: high",
                }
                .to_owned(),
            ),
            GoalTerm::Due { at } => (
                ConstraintKind::Time,
                at.format(&Rfc3339).unwrap_or_else(|_| at.to_string()),
            ),
            GoalTerm::Goal { id } => (ConstraintKind::Dependency, id.as_str().to_owned()),
        };
        Self {
            kind,
            statement,
            term: Some(term),
        }
    }
}

/// Ein Goal — Desired State, kein Plan (siehe Modulkopf).
///
/// # Description
/// `created_at`/`updated_at` und `revision` werden vom [`GoalStore`] gesetzt, nicht von
/// [`apply_goal_action`] (siehe dort).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Goal {
    /// Eindeutiger Bezeichner des Goals.
    pub id: GoalId,
    /// Monoton steigende Revisionsnummer (wird vom Store gesetzt).
    pub revision: u64,
    /// Das Ziel-Statement — was am Ende wahr sein muss.
    pub statement: String,
    /// Explizit ausgeschlossene Ziele (verhindert Scope-Creep durch Auslegung).
    pub non_goals: Vec<String>,
    /// Invarianten, die während der gesamten Zielverfolgung gelten müssen.
    pub invariants: Vec<Invariant>,
    /// Akzeptanzkriterien, die vor `Achieved` erfüllt sein müssen.
    pub acceptance_criteria: Vec<Criterion>,
    /// Rahmenbedingungen (Budget, Scope, Policy, Zeit, Abhängigkeit).
    pub constraints: Vec<Constraint>,
    /// Offene, noch ungeklärte Fragen.
    pub open_questions: Vec<String>,
    /// Aktueller Lebenszyklus-Status.
    pub status: GoalStatus,
    /// Aktuell gebundener Plan (falls vorhanden).
    pub plan_id: Option<PlanId>,
    /// Revision des gebundenen Plans (falls vorhanden).
    pub plan_revision: Option<RevisionId>,
    /// Direkt am Goal angehängte Evidenz (zusätzlich zur Evidenz der Plan-Knoten).
    pub evidence: Vec<EvidenceRef>,
    /// Zeitpunkt der Erstellung (wird vom Store gesetzt).
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// Zeitpunkt der letzten Aktualisierung (wird vom Store gesetzt).
    #[serde(with = "time::serde::rfc3339")]
    pub updated_at: OffsetDateTime,
    /// Mandant, dem dieses Ziel gehört (H12, Masterplan v2 §15).
    ///
    /// Gesetzt aus dem serverseitigen Mandanten-Scope des anlegenden
    /// Aufrufers (`OpContext::tenant()`), nie aus Nutzereingaben. `None` ist
    /// der Einzelnutzer-Betrieb bzw. Altbestand: `#[serde(default)]` hält
    /// bestehende Snapshots lesbar, `skip_serializing_if` hält ungescopte
    /// Ziele byte-identisch zum bisherigen Format. Sichtbarkeit regelt
    /// [`crate::tenant_scope`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<harw_types::TenantId>,
}

impl Goal {
    /// Baut einen leeren Entwurf für [`GoalAction::Set`].
    ///
    /// # Description
    /// Er nennt nur das Statement: keine Kriterien, keine Rahmenbedingungen, keinen Plan
    /// und keine Evidenz. `revision` und beide Zeitpunkte gehören dem Store und sind hier
    /// nur Platzhalter.
    #[must_use]
    pub fn draft(id: GoalId, statement: String, tenant: Option<harw_types::TenantId>) -> Self {
        Self {
            id,
            revision: 0,
            statement,
            non_goals: Vec::new(),
            invariants: Vec::new(),
            acceptance_criteria: Vec::new(),
            constraints: Vec::new(),
            open_questions: Vec::new(),
            status: GoalStatus::Draft,
            plan_id: None,
            plan_revision: None,
            evidence: Vec::new(),
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            tenant,
        }
    }

    /// Gibt die Priorität zurück. `None` heißt: keine gesetzt.
    #[must_use]
    pub fn priority(&self) -> Option<GoalPriority> {
        self.constraints.iter().find_map(|row| match row.term {
            Some(GoalTerm::Priority { priority }) => Some(priority),
            _ => None,
        })
    }

    /// Gibt die Frist zurück. `None` heißt: keine gesetzt.
    #[must_use]
    pub fn due_at(&self) -> Option<OffsetDateTime> {
        self.constraints.iter().find_map(|row| match row.term {
            Some(GoalTerm::Due { at }) => Some(at),
            _ => None,
        })
    }

    /// Die IDs der Goals, von denen dieses abhängt, in gespeicherter Reihenfolge.
    pub fn depends_on(&self) -> impl Iterator<Item = &GoalId> {
        self.constraints.iter().filter_map(|row| match &row.term {
            Some(GoalTerm::Goal { id }) => Some(id),
            _ => None,
        })
    }

    /// Baut die vollständige neue Liste für [`GoalPatch::constraints`].
    ///
    /// # Description
    /// Jede Rahmenbedingung ohne Term bleibt unverändert und in ihrer Reihenfolge.
    /// Dahinter stehen genau die übergebenen Angaben; `None` und eine leere Liste
    /// entfernen die bisherigen.
    #[must_use]
    pub fn constraints_with(
        &self,
        priority: Option<GoalPriority>,
        due_at: Option<OffsetDateTime>,
        depends_on: Vec<GoalId>,
    ) -> Vec<Constraint> {
        let terms = priority
            .map(|priority| GoalTerm::Priority { priority })
            .into_iter()
            .chain(due_at.map(|at| GoalTerm::Due { at }))
            .chain(depends_on.into_iter().map(|id| GoalTerm::Goal { id }));
        self.constraints
            .iter()
            .filter(|row| row.term.is_none())
            .cloned()
            .chain(terms.map(Constraint::from))
            .collect()
    }
}

/// Teilaktualisierung eines Goals für [`GoalAction::Refine`].
///
/// # Description
/// `invariants` ist bewusst **nicht** Teil dieses Typs: Invarianten können nie über
/// `Refine` entfernt oder ersetzt werden, sondern nur über
/// [`GoalAction::AddInvariant`] wachsen. Kriterien wachsen ebenso nur über
/// [`GoalAction::AddCriterion`]; allein [`Self::draft_criteria`] ersetzt sie, und
/// [`validate_goal_action`] lässt das nur einem Menschen an einem Entwurf zu.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GoalPatch {
    /// Neues Ziel-Statement (falls gesetzt).
    pub statement: Option<String>,
    /// Neue Liste ausgeschlossener Ziele (falls gesetzt, ersetzt die alte Liste).
    pub non_goals: Option<Vec<String>>,
    /// Neue Liste von Rahmenbedingungen (falls gesetzt, ersetzt die alte Liste).
    pub constraints: Option<Vec<Constraint>>,
    /// Neue Liste offener Fragen (falls gesetzt, ersetzt die alte Liste).
    pub open_questions: Option<Vec<String>>,
    /// Vollständige neue Kriterienliste. Nur für ein Goal in [`GoalStatus::Draft`] und
    /// nur durch einen Akteur ohne `"model:"`-Präfix.
    ///
    /// Eine ältere Programmversion ignoriert dieses Feld in der History; das Ergebnis
    /// steht im Snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_criteria: Option<Vec<Criterion>>,
}

/// Eine Goal-Aktion — die einzige Art, ein Goal zu mutieren.
///
/// # Description
/// Reine Werttypen, analog zu [`crate::actions::PlanAction`]. Serialisiert mit
/// `#[serde(tag = "op", rename_all = "snake_case")]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum GoalAction {
    /// Legt ein neues Goal an bzw. ersetzt es vollständig.
    Set {
        /// Das anzulegende Goal.
        goal: Goal,
    },
    /// Verfeinert Statement/Non-Goals/Constraints/offene Fragen (siehe [`GoalPatch`]).
    Refine {
        /// Die anzuwendende Teilaktualisierung.
        patch: GoalPatch,
    },
    /// Fügt ein Akzeptanzkriterium hinzu (kann nie entfernt werden).
    AddCriterion {
        /// Das hinzuzufügende Kriterium.
        criterion: Criterion,
    },
    /// Fügt eine Invariante hinzu (kann nie entfernt werden).
    AddInvariant {
        /// Die hinzuzufügende Invariante.
        invariant: Invariant,
    },
    /// Hängt einen Evidenz-Nachweis direkt an das Goal an.
    AttachEvidence {
        /// Anzuhängender Nachweis.
        evidence: EvidenceRef,
    },
    /// Bindet das Goal an einen konkreten Plan (Revision).
    BindPlan {
        /// Bezeichner des zu bindenden Plans.
        plan_id: PlanId,
        /// Revision des Plans zum Bindungszeitpunkt.
        revision: RevisionId,
    },
    /// Setzt den Status des Goals.
    SetStatus {
        /// Neuer Status.
        status: GoalStatus,
        /// Optionaler Grund für den Statuswechsel.
        reason: Option<String>,
    },
    /// Verdichtet `statement`/`open_questions`; Kriterien und Invarianten bleiben
    /// unverändert (durch Typ garantiert, siehe Modulkopf).
    Condense {
        /// Die verdichtete Zusammenfassung, die `statement` ersetzt.
        summary: String,
    },
    /// Lese-Aktion: gibt das aktuelle Goal zurück, ohne es zu mutieren.
    Inspect,
}

/// Das persistente Ergebnis einer angewendeten Goal-Aktion.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GoalEvent {
    /// Revision nach Anwendung der Aktion.
    pub revision: u64,
    /// Die angewendete Aktion.
    pub action: GoalAction,
    /// Akteur, der die Aktion ausgelöst hat (runtime-gesetzt).
    pub actor: String,
    /// Zeitpunkt der Anwendung (runtime-gesetzt).
    #[serde(with = "time::serde::rfc3339")]
    pub applied_at: OffsetDateTime,
}

/// Einheitliches Interface für Goal-Stores.
///
/// # Description
/// Alle Mutationen laufen über `apply`, welches intern [`validate_goal_action`] und
/// [`apply_goal_action`] nutzen sollte. Implementierungen setzen `updated_at` und
/// `revision` selbst (siehe [`apply_goal_action`]).
///
/// # Concurrency
/// `Send + Sync` — Implementierungen müssen thread-sicher sein.
pub trait GoalStore: Send + Sync {
    /// Optional anonymous history projection through this exact store.
    /// No default path reopen, generic history fallback, or authorization.
    /// The caller must supply an already authorized, still-live selection.
    /// The callback must not re-enter this store or acquire its mutation lock.
    #[cfg(unix)]
    fn observe_local_history(&self,_selection:crate::goal_history_density::GoalHistorySelection<'_>,
        _limits:crate::goal_history_density::GoalHistoryLimits,_live:&mut dyn FnMut()->bool)
        ->Result<crate::goal_history_density::GoalHistoryObservation,crate::goal_history_density::GoalHistoryRefusal> {
        Err(crate::goal_history_density::GoalHistoryRefusal::Unavailable)
    }

    /// Same owner and scope, with a pre-existing, non-resettable source
    /// byte allowance. Unsupported implementations retire it; no fallback
    /// to the ordinary unaccounted store interface.
    #[cfg(unix)]
    fn observe_local_history_with_budget(&self,_selection:crate::goal_history_density::GoalHistorySelection<'_>,
        _limits:crate::goal_history_density::GoalHistoryLimits,budget:&harw_fsutil::bounded_source::SourceReadBudget,_live:&mut dyn FnMut()->bool)
        ->Result<crate::goal_history_density::GoalHistoryObservation,crate::goal_history_density::GoalHistoryRefusal> {
        budget.retire();
        Err(crate::goal_history_density::GoalHistoryRefusal::Unavailable)
    }

    /// Read the actual current object and its validated source commitment
    /// under the same retained store owner and original byte allowance.
    #[cfg(unix)]
    fn observe_current_with_budget(&self,_selection:crate::goal_history_density::GoalCurrentSelection<'_>,
        _limits:crate::goal_history_density::GoalHistoryLimits,budget:&harw_fsutil::bounded_source::SourceReadBudget,_live:&mut dyn FnMut()->bool)
        ->Result<crate::goal_history_density::GoalCurrentSource,crate::goal_history_density::GoalHistoryRefusal> {
        budget.retire();
        Err(crate::goal_history_density::GoalHistoryRefusal::Unavailable)
    }

    /// Gibt das aktuelle Goal zurück.
    ///
    /// # Errors
    /// - [`PlanError::GoalNotFound`] wenn noch kein Goal per `Set` angelegt wurde.
    fn current(&self) -> PlanResult<Goal>;

    /// Gibt die aktuelle Revisionsnummer zurück.
    fn revision(&self) -> u64;

    /// Wendet eine Aktion auf das Goal an und gibt das resultierende Event zurück.
    ///
    /// # Arguments
    /// - `action` (`GoalAction`): anzuwendende Aktion.
    /// - `actor` (`&str`): Bezeichner des Akteurs (z. B. `"human:alice"`,
    ///   `"model:gpt"`).
    ///
    /// # Errors
    /// - Alle [`PlanError`]-Varianten aus [`validate_goal_action`], insbesondere
    ///   [`PlanError::GoalTransitionReserved`] und [`PlanError::InvalidId`].
    /// - [`PlanError::ActorNotAuthorized`] falls die Implementierung zusätzliche,
    ///   store-spezifische Rechteprüfungen jenseits der reinen Statuslogik durchführt.
    /// - [`PlanError::Io`] / [`PlanError::Serde`] bei Persistenzfehlern.
    fn apply(&self, action: GoalAction, actor: &str) -> PlanResult<GoalEvent>;

    /// Wie [`Self::apply`], prüft aber vorher `guard` gegen das aktuelle Ziel.
    ///
    /// # Description
    /// `guard` sieht das aktuell gespeicherte Ziel (`None`, wenn keins
    /// existiert) und kann die Aktion mit einem [`PlanError`] abweisen, bevor
    /// irgendetwas verändert wird. Genutzt vom Mandanten-Filter
    /// ([`crate::tenant_scope::ScopedGoalStore`]): „gehört das Ziel dem
    /// Aufrufer?“ und die Mutation müssen dasselbe Ziel sehen.
    ///
    /// [`crate::goal_store::InMemoryGoalStore`] und
    /// [`crate::goal_store::FileGoalStore`] prüfen `guard` unter demselben
    /// Schreib-Lock wie die Mutation (atomar). Die Standardimplementierung für
    /// Fremd-Stores liest [`Self::current`] und ruft danach [`Self::apply`] —
    /// nicht atomar, aber mit derselben Aussage.
    ///
    /// # Errors
    /// Der Fehler von `guard` unverändert, sonst wie [`Self::apply`].
    fn apply_guarded(
        &self,
        action: GoalAction,
        actor: &str,
        guard: &dyn Fn(Option<&Goal>) -> PlanResult<()>,
    ) -> PlanResult<GoalEvent> {
        match self.current() {
            Ok(goal) => guard(Some(&goal))?,
            Err(PlanError::GoalNotFound) => guard(None)?,
            Err(error) => return Err(error),
        }
        self.apply(action, actor)
    }

    /// Apply a decision derived from a particular goal revision. Pass `None`
    /// only when the operation observed an empty store. Compare the captured
    /// revision inside the write guard, even when a UI refresh has advanced
    /// the shared handle since the caller read the goal.
    ///
    /// # Errors
    /// [`PlanError::StoreContended`] on a stale decision. Other errors and
    /// atomicity guarantees are those of [`Self::apply_guarded`].
    fn apply_at_revision(
        &self,
        expected: Option<u64>,
        action: GoalAction,
        actor: &str,
    ) -> PlanResult<GoalEvent> {
        self.apply_guarded(action, actor, &|goal| {
            if goal.map(|goal| goal.revision) == expected {
                Ok(())
            } else {
                Err(PlanError::StoreContended)
            }
        })
    }

    /// Gibt die Event-History zurück.
    ///
    /// # Arguments
    /// - `since` (`Option<u64>`): filtert Events nach Revision (inklusiv). `None`
    ///   gibt alle Events zurück.
    fn history(&self, since: Option<u64>) -> PlanResult<Vec<GoalEvent>>;
}

/// Auswertung eines Goals gegen einen Plan.
#[derive(Debug, Clone)]
pub struct GoalReport {
    /// Indizes (in `Goal::acceptance_criteria`) der erfüllten Kriterien.
    pub criteria_met: Vec<usize>,
    /// Indizes (in `Goal::acceptance_criteria`) der noch offenen Kriterien.
    pub criteria_open: Vec<usize>,
    /// IDs der Invarianten, die (noch) nicht durch Evidenz belegt sind.
    pub invariants_violated: Vec<String>,
    /// Anteil erfüllter Kriterien an allen Kriterien (`1.0` wenn keine definiert sind).
    pub coverage: f32,
    /// Ready/Blocked-Knoten, deren Abschluss offene Kriterien belegen könnte.
    pub blocking_nodes: Vec<TaskId>,
    /// Menschenlesbare Vorschläge für die nächsten Schritte.
    pub next_actions: Vec<String>,
}

/// Legale Statusübergänge für [`GoalStatus`]: (Von, Nach).
///
/// Terminal-Zustände (`Achieved`, `Abandoned`, `Superseded`) haben keine ausgehenden
/// Kanten.
const GOAL_STATUS_MATRIX: &[(GoalStatus, GoalStatus)] = &[
    (GoalStatus::Draft, GoalStatus::Active),
    (GoalStatus::Draft, GoalStatus::Abandoned),
    (GoalStatus::Active, GoalStatus::Blocked),
    (GoalStatus::Active, GoalStatus::Achieved),
    (GoalStatus::Active, GoalStatus::Abandoned),
    (GoalStatus::Active, GoalStatus::Superseded),
    (GoalStatus::Blocked, GoalStatus::Active),
    (GoalStatus::Blocked, GoalStatus::Abandoned),
    (GoalStatus::Blocked, GoalStatus::Superseded),
];

/// Prüft, ob ein Goal-Statusübergang laut Matrix legal ist.
fn is_legal_goal_transition(from: GoalStatus, to: GoalStatus) -> bool {
    GOAL_STATUS_MATRIX
        .iter()
        .any(|&(f, t)| f == from && t == to)
}

/// Prüft einen `SetStatus`-Übergang: Matrix, Kriterien-Voraussetzung, Actor-Policy.
///
/// Reihenfolge (erste verletzte Regel gewinnt): FSM-Matrix → Kriterien-Voraussetzung
/// für `Achieved` → Actor-Policy für `Achieved`/`Abandoned`.
fn validate_status_transition(
    from: GoalStatus,
    to: GoalStatus,
    criteria_count: usize,
    actor: &str,
) -> PlanResult<()> {
    if !is_legal_goal_transition(from, to) {
        // `PlanError::IllegalTransition` passt hier nicht: ihr `id`-Feld ist
        // `TaskId`, ein Goal hat aber nur eine `GoalId` — beide Newtypes sind
        // nicht austauschbar, und diese Funktion kennt ohnehin keine `TaskId`.
        // `error.rs` gilt als Wahrheit und wird nicht geändert, daher weichen
        // wir auf `GoalTransitionReserved { status }` aus und packen den sonst
        // verlorenen Kontext (Ausgangsstatus, Grund) direkt in den
        // `status`-String.
        return Err(PlanError::GoalTransitionReserved {
            status: format!(
                "{to:?} (Übergang von {from:?} ist in der Goal-Status-Matrix nicht vorgesehen)"
            ),
        });
    }

    if to == GoalStatus::Achieved && criteria_count == 0 {
        // Für Goals existiert keine zu `EvidenceMissing` analoge Variante;
        // auch hier ist `GoalTransitionReserved { status }` die einzig
        // passende vorhandene Variante (siehe Begründung oben).
        return Err(PlanError::GoalTransitionReserved {
            status: format!("{to:?} (Achieved verlangt mindestens ein Akzeptanzkriterium)"),
        });
    }

    if matches!(to, GoalStatus::Achieved | GoalStatus::Abandoned) && actor.starts_with("model:") {
        // Das ist exakt der Zweck von `ActorNotAuthorized`: ein Modell-Akteur
        // versucht eine Owner-reservierte Aktion (Runtime besitzt Status,
        // Modell schlägt nur vor).
        return Err(PlanError::ActorNotAuthorized {
            action: format!("Goal::SetStatus({to:?})"),
            actor: actor.to_owned(),
        });
    }

    Ok(())
}

/// Prüft die Terme einer vollständigen Constraint-Liste des Goals `id`.
///
/// Höchstens eine Priorität und eine Frist, höchstens [`MAX_GOAL_DEPENDENCIES`]
/// verschiedene andere Goals. Rahmenbedingungen ohne Term sind immer gültig.
fn validate_terms(id: &GoalId, constraints: &[Constraint]) -> PlanResult<()> {
    let (mut priority, mut due) = (false, false);
    let mut goals: Vec<&GoalId> = Vec::new();
    for constraint in constraints {
        let valid = match &constraint.term {
            None => true,
            Some(GoalTerm::Priority { .. }) => !std::mem::replace(&mut priority, true),
            Some(GoalTerm::Due { .. }) => !std::mem::replace(&mut due, true),
            Some(GoalTerm::Goal { id: other }) => {
                let valid = !other.as_str().trim().is_empty()
                    && other != id
                    && goals.len() < MAX_GOAL_DEPENDENCIES
                    && !goals.contains(&other);
                goals.push(other);
                valid
            }
        };
        if !valid {
            return Err(PlanError::InvalidId {
                field: "constraints",
                value: constraint.statement.clone(),
            });
        }
    }
    Ok(())
}

/// Runtime-owned binding of one complete observation to its input revision.
/// The sealed snapshot contains this marker after all the referenced items.
/// It carries no authority independent of the store event and actor.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Observation {
    pub(crate) revision: u64,
    pub(crate) count: usize,
    work: String,
    epoch: u64,
    scope: harw_types::ContentDigest,
}

impl Observation {
    pub(crate) fn marker(&self, goal: &Goal, items: &[EvidenceRef]) -> PlanResult<EvidenceRef> {
        if self.epoch == 0 || self.work.trim().is_empty() || self.count == 0 || self.count != items.len()
            || self.revision == 0 || items.iter().any(|e| e.actor != "runtime:work-driver"
                || e.digest.is_none() || e.kind == EvidenceKind::Job || e.locator.trim().is_empty())
        {
            return Err(PlanError::StoreContended);
        }
        let material = serde_json::to_vec(&(
            "harw.verification/v1", self, &goal.id, &goal.tenant, &goal.plan_id,
            &goal.plan_revision, &goal.statement, &goal.acceptance_criteria, &goal.invariants,
            &goal.constraints, &goal.non_goals, &goal.open_questions, items,
        ))?;
        Ok(EvidenceRef {
            kind: EvidenceKind::Job,
            locator: format!("verification/v1/{}", serde_json::to_string(self)?),
            actor: "runtime:work-driver".into(),
            attached_at: items[0].attached_at,
            digest: Some(harw_types::ContentDigest::of(&material)),
        })
    }
}

/// Seal a single checked execution including typed expected exits and inputs.
///
/// # Errors
/// Returns an error for unbound or incomplete observations.
pub fn verification_marker(
    goal: &Goal, work: &str, epoch: u64, scope: harw_types::ContentDigest, items: &[EvidenceRef],
) -> PlanResult<EvidenceRef> {
    Observation {
        revision: goal.revision, count: items.len(), work: work.to_owned(), epoch, scope,
    }.marker(goal, items)
}

/// Exact verified batch at the end of a goal revision. Later human
/// attestations may follow it, but cannot fill in missing machine receipts.
pub struct VerifiedBatch<'a> {
    /// Job identity held by the runtime when the verifier ran.
    pub work: String,
    /// Fencing epoch of the attempt, not of an earlier attempt.
    pub epoch: u64,
    /// Immutable job admission commitment.
    pub scope: harw_types::ContentDigest,
    /// Goal revision at which the final batch marker was committed.
    pub revision: u64,
    /// Marker that the terminal job must return.
    pub marker: &'a EvidenceRef,
    /// Ordered observations preceding the marker.
    pub items: &'a [EvidenceRef],
}

/// Look up the latest complete batch without treating it as job success.
///
/// # Errors
/// Rejects missing or inconsistent markers, detached items and revision drift.
pub fn verified_batch(goal: &Goal) -> PlanResult<VerifiedBatch<'_>> {
    let (index, marker) = goal.evidence.iter().enumerate().rev()
        .find(|(_, item)| item.kind != EvidenceKind::Manual || !item.actor.starts_with("human:"))
        .ok_or(PlanError::StoreContended)?;
    let payload = marker.locator.strip_prefix("verification/v1/").ok_or(PlanError::StoreContended)?;
    let obs: Observation = serde_json::from_str(payload)?;
    let start = index.checked_sub(obs.count).ok_or(PlanError::StoreContended)?;
    let items = &goal.evidence[start..index];
    let expected = obs.marker(goal, items)?;
    let revision = goal.revision.checked_sub((goal.evidence.len() - index - 1) as u64)
        .ok_or(PlanError::StoreContended)?;
    if obs.revision.checked_add(obs.count as u64).and_then(|n| n.checked_add(1)) != Some(revision)
        || marker.kind != expected.kind || marker.actor != expected.actor
        || marker.locator != expected.locator || marker.digest != expected.digest
        || marker.attached_at != expected.attached_at
    {
        return Err(PlanError::StoreContended);
    }
    Ok(VerifiedBatch {
        work: obs.work, epoch: obs.epoch, scope: obs.scope, revision, marker, items,
    })
}

impl VerifiedBatch<'_> {
    /// Exact projection of this sealed batch in the WorkDriver terminal row.
    #[must_use]
    pub fn matches_result(&self, goal: &Goal, result: &serde_json::Value) -> bool {
        result["source"] == "work-driver" && result["job_id"] == self.work
            && result["goal_id"] == goal.id.as_str()
            && result["goal_revision"].as_u64() == Some(self.revision)
            && result["proposal"]["status"] == "achieved"
            && serde_json::to_value(self.items).is_ok_and(|items| result["receipts"] == items)
            && serde_json::to_value(self.marker).is_ok_and(|marker| result["verification"] == marker)
    }
}

/// Canonical verification locator. The signed exit is terminated before
/// the opaque command, so delimiters inside the command never alias an exit.
/// The content digest still addresses the actual observed trace bytes.
#[must_use]
pub fn command_receipt_locator(cmd: &str, expect_exit: i32) -> String {
    format!("verified-command/v1/{expect_exit}/{cmd}")
}

/// One invocation cannot simultaneously attest different expected exits.
#[must_use]
pub fn coherent_command_expectations<'a>(
    steps: impl IntoIterator<Item = &'a VerificationStep>,
) -> bool {
    let mut exits = std::collections::BTreeMap::new();
    steps.into_iter().all(|step| match step {
        VerificationStep::Command { cmd, expect_exit } => !cmd.trim().is_empty()
            && exits.insert(cmd, expect_exit).is_none_or(|old| old == expect_exit),
        _ => true,
    })
}

/// Check the evidence supplied by the guard owner for this revision. A
/// coverage projection, a plan node and a model verdict cannot substitute for
/// these receipts. The store additionally checks the contiguous event tail.
#[must_use]
pub fn completion_supported(goal: &Goal, receipts: &[EvidenceRef]) -> bool {
    let mut manual = std::collections::BTreeSet::new();
    let steps = goal.acceptance_criteria.iter().flat_map(|c| &c.verification)
        .chain(goal.invariants.iter().flat_map(|i| &i.verification));
    if !coherent_command_expectations(steps.clone()) || steps.into_iter().any(|step| {
        matches!(step, VerificationStep::Manual { note } if !manual.insert(note))
    }) {
        return false;
    }
    let checked = |steps: &[VerificationStep]| {
        !steps.is_empty() && steps.iter().all(|step| {
            receipts.iter().any(|item| {
                if item.digest.is_none() || item.locator.trim().is_empty() {
                    return false;
                }
                let driver = item.actor == "runtime:work-driver";
                match step {
                    VerificationStep::Command { cmd, expect_exit } => driver
                        && item.locator == command_receipt_locator(cmd, *expect_exit)
                        && matches!(item.kind, EvidenceKind::CargoTest | EvidenceKind::Clippy | EvidenceKind::VerifiedCommand),
                    VerificationStep::Artifact { path } => driver && item.locator == *path
                        && item.kind == EvidenceKind::Diff,
                    VerificationStep::Manual { note } => item.kind == EvidenceKind::Manual
                        && item.locator == *note
                        && item.actor.strip_prefix("human:").is_some_and(|id| !id.trim().is_empty()),
                    VerificationStep::TraceEvent { .. } | VerificationStep::CollectSources { .. } => false,
                }
            })
        })
    };
    goal.status == GoalStatus::Active
        && !goal.acceptance_criteria.is_empty()
        && goal.open_questions.is_empty()
        && goal.acceptance_criteria.iter().all(|c| checked(&c.verification))
        && goal.invariants.iter().all(|i| checked(&i.verification))
}

/// Validiert eine Goal-Aktion (rein).
///
/// # Description
/// Regeln:
/// - Status-Matrix: `Draft`→`Active`|`Abandoned`; `Active`→`Blocked`|`Achieved`|
///   `Abandoned`|`Superseded`; `Blocked`→`Active`|`Abandoned`|`Superseded`;
///   `Achieved`/`Abandoned`/`Superseded` terminal.
/// - `Achieved` verlangt einen menschlichen Akteur und Belege für alle
///   Kriterien und Invarianten. Der Store prüft den aktuellen Ereignisverlauf.
/// - `Abandoned` darf kein Modell veranlassen.
/// - `Refine`/`Condense` können `invariants` gar nicht berühren und `Condense` auch
///   `acceptance_criteria` nicht (durch die Typen [`GoalPatch`] und
///   [`GoalAction::Condense`] garantiert).
/// - `Refine` mit [`GoalPatch::draft_criteria`] ist nur ohne `"model:"`-Präfix
///   (sonst [`PlanError::ActorNotAuthorized`]) und nur im Status `Draft` erlaubt
///   (sonst [`PlanError::GoalTransitionReserved`]).
/// - Terme bei `Set` und `Refine`: höchstens eine Priorität, eine Frist und
///   [`MAX_GOAL_DEPENDENCIES`] verschiedene andere Goals, sonst
///   [`PlanError::InvalidId`] mit `field = "constraints"`. Ob eine Frist vorbei ist
///   oder ein anderes Goal erreicht wurde, prüft hier nichts.
/// - Eine leere `statement` bei `Set` → [`PlanError::InvalidId`] mit
///   `field = "statement"`.
/// - Jede Aktion außer `Set` verlangt ein bereits existierendes Goal, sonst
///   [`PlanError::GoalNotFound`].
///
/// # Arguments
/// - `goal` (`Option<&Goal>`): aktuelles Goal, `None` wenn noch keins angelegt wurde.
/// - `action` (`&GoalAction`): zu prüfende Aktion.
/// - `actor` (`&str`): Akteur, der die Aktion auslöst.
///
/// # Returns
/// `Ok(())` wenn die Aktion gültig ist.
///
/// # Errors
/// - [`PlanError::GoalNotFound`], [`PlanError::GoalTransitionReserved`],
///   [`PlanError::ActorNotAuthorized`], [`PlanError::InvalidId`] — siehe Regeln oben.
pub fn validate_goal_action(
    goal: Option<&Goal>,
    action: &GoalAction,
    actor: &str,
) -> PlanResult<()> {
    if let Some(current) = goal
        && matches!(current.status, GoalStatus::Achieved | GoalStatus::Abandoned | GoalStatus::Superseded)
        && !matches!(action, GoalAction::Inspect)
        && !matches!(action, GoalAction::Set { goal: next } if next.id != current.id)
    {
        return Err(PlanError::GoalTransitionReserved { status: "Terminal goal is immutable".into() });
    }
    match action {
        GoalAction::Set { goal: new_goal } => {
            if new_goal.status == GoalStatus::Achieved {
                return Err(PlanError::GoalTransitionReserved { status: "Set cannot bypass achievement review".into() });
            }
            if new_goal.statement.trim().is_empty() {
                return Err(PlanError::InvalidId {
                    field: "statement",
                    value: new_goal.statement.to_owned(),
                });
            }
            validate_terms(&new_goal.id, &new_goal.constraints)
        }

        GoalAction::SetStatus { status, .. } => {
            let current = goal.ok_or(PlanError::GoalNotFound)?;
            validate_status_transition(
                current.status,
                *status,
                current.acceptance_criteria.len(),
                actor,
            )?;
            if *status == GoalStatus::Achieved {
                if !actor.strip_prefix("human:").is_some_and(|id| !id.trim().is_empty()) {
                    return Err(PlanError::ActorNotAuthorized { action: "Goal::Achieved".into(), actor: actor.into() });
                }
                if !completion_supported(current, &current.evidence) {
                    return Err(PlanError::GoalTransitionReserved { status: "Achievement needs current evidence for every criterion and invariant".into() });
                }
            }
            Ok(())
        }

        GoalAction::Refine { patch } => {
            let current = goal.ok_or(PlanError::GoalNotFound)?;
            if patch.draft_criteria.is_some() {
                if actor.starts_with("model:") {
                    return Err(PlanError::ActorNotAuthorized {
                        action: "Goal::Refine(draft_criteria)".to_owned(),
                        actor: actor.to_owned(),
                    });
                }
                if current.status != GoalStatus::Draft {
                    return Err(PlanError::GoalTransitionReserved {
                        status: format!(
                            "{:?} (Kriterien lassen sich nur im Entwurf ersetzen)",
                            current.status
                        ),
                    });
                }
            }
            match &patch.constraints {
                Some(constraints) => validate_terms(&current.id, constraints),
                None => Ok(()),
            }
        }

        GoalAction::AddCriterion { .. }
        | GoalAction::AddInvariant { .. }
        | GoalAction::AttachEvidence { .. }
        | GoalAction::BindPlan { .. }
        | GoalAction::Condense { .. }
        | GoalAction::Inspect => {
            goal.ok_or(PlanError::GoalNotFound)?;
            Ok(())
        }
    }
}

/// Wendet eine validierte Aktion an (rein).
///
/// # Description
/// Setzt `updated_at` und `revision` **nicht** — das macht der [`GoalStore`], der
/// diese Felder nach erfolgreicher Validierung runtime-seitig zuweist. `now` wird
/// bewusst entgegengenommen (Symmetrie zur Store-Signatur, Erweiterbarkeit für
/// künftige Aktionen mit eigenem Zeitstempelbedarf), aber hier nicht auf `Goal`
/// geschrieben.
///
/// # Arguments
/// - `goal` (`&mut Goal`): zu mutierendes Goal (muss bereits validiert sein).
/// - `action` (`&GoalAction`): anzuwendende Aktion.
/// - `now` (`OffsetDateTime`): aktueller Zeitpunkt (vom Store durchgereicht, hier
///   ungenutzt — siehe oben).
pub fn apply_goal_action(goal: &mut Goal, action: &GoalAction, now: OffsetDateTime) {
    // Zeitstempel- und Revisionshoheit liegt beim Store (Runtime besitzt Status).
    let _ = now;

    match action {
        GoalAction::Set { goal: new_goal } => {
            *goal = new_goal.clone();
        }
        GoalAction::Refine { patch } => {
            if let Some(statement) = &patch.statement {
                goal.statement = statement.clone();
            }
            if let Some(non_goals) = &patch.non_goals {
                goal.non_goals = non_goals.clone();
            }
            if let Some(constraints) = &patch.constraints {
                goal.constraints = constraints.clone();
            }
            if let Some(open_questions) = &patch.open_questions {
                goal.open_questions = open_questions.clone();
            }
            if let Some(criteria) = &patch.draft_criteria {
                goal.acceptance_criteria = criteria.clone();
            }
        }
        GoalAction::AddCriterion { criterion } => {
            goal.acceptance_criteria.push(criterion.clone());
        }
        GoalAction::AddInvariant { invariant } => {
            goal.invariants.push(invariant.clone());
        }
        GoalAction::AttachEvidence { evidence } => {
            goal.evidence.push(evidence.clone());
        }
        GoalAction::BindPlan { plan_id, revision } => {
            goal.plan_id = Some(plan_id.clone());
            goal.plan_revision = Some(*revision);
        }
        GoalAction::SetStatus { status, .. } => {
            goal.status = *status;
        }
        GoalAction::Condense { summary } => {
            goal.statement = summary.clone();
            goal.open_questions.clear();
        }
        GoalAction::Inspect => {}
    }
}

/// Prüft, ob ein einzelner Verifikationsschritt durch eine der übergebenen
/// Evidenz-Einträge belegt wird.
///
/// Zuordnung (Design-Doc §5): `Command` → Evidenz mit `kind` [`EvidenceKind::CargoTest`]
/// oder [`EvidenceKind::Clippy`] oder [`EvidenceKind::VerifiedCommand`] und passendem [`command_receipt_locator`]. `Artifact` → Evidenz mit `kind`
/// [`EvidenceKind::Diff`] oder [`EvidenceKind::Job`] und `locator == path`;
/// `TraceEvent` → Evidenz mit `kind == `[`EvidenceKind::TraceSpan`] und
/// `locator == name`; `Manual` → Evidenz mit `kind == `[`EvidenceKind::Manual`] und
/// `locator == note`. `EvidenceKind` ist ein Enum (kein `String`), daher wird direkt
/// auf die Varianten gematcht statt auf String-Literale verglichen.
fn verification_satisfied_by(step: &VerificationStep, evidence: &[&EvidenceRef]) -> bool {
    match step {
        VerificationStep::CollectSources { .. } => false,
        VerificationStep::Command { cmd, expect_exit } => {
            let expected = command_receipt_locator(cmd, *expect_exit);
            evidence.iter().any(|e| {
                matches!(e.kind, EvidenceKind::CargoTest | EvidenceKind::Clippy | EvidenceKind::VerifiedCommand)
                    && e.actor == "runtime:work-driver" && e.digest.is_some()
                    && e.locator == expected
            })
        }
        VerificationStep::Artifact { path } => evidence.iter().any(|e| {
            matches!(e.kind, EvidenceKind::Diff | EvidenceKind::Job) && &e.locator == path
        }),
        VerificationStep::TraceEvent { name } => evidence
            .iter()
            .any(|e| e.kind == EvidenceKind::TraceSpan && &e.locator == name),
        VerificationStep::Manual { note } => evidence
            .iter()
            .any(|e| e.kind == EvidenceKind::Manual && &e.locator == note),
    }
}

/// Prüft, ob **alle** Verifikationsschritte durch die übergebene Evidenz belegt sind.
///
/// Eine leere Verifikationsliste gilt als nicht belegt (es gibt nichts, das die
/// Erfüllung nachweisen könnte) — sicherer Default statt stillschweigendem "erfüllt".
fn all_verification_satisfied(steps: &[VerificationStep], evidence: &[&EvidenceRef]) -> bool {
    !steps.is_empty() && steps.iter().all(|s| verification_satisfied_by(s, evidence))
}

/// Bewertet das Goal gegen einen Plan (rein).
///
/// # Description
/// Ein Kriterium gilt als erfüllt, wenn all seine `verification`-Schritte durch
/// Evidenz eines `Completed`-Knotens belegt sind (siehe
/// [`all_verification_satisfied`]). Invarianten werden identisch geprüft;
/// `invariants_violated` enthält die IDs der (noch) nicht belegten Invarianten.
/// `blocking_nodes` sammelt alle `Ready`/`Blocked`-Knoten, solange mindestens ein
/// Kriterium offen ist — sie sind Kandidaten, deren Abschluss die Coverage erhöhen
/// könnte; eine engere Kausalaussage trifft diese reine Funktion bewusst nicht.
///
/// # Arguments
/// - `goal` (`&Goal`): zu bewertendes Goal.
/// - `plan` (`&Plan`): Plan, dessen Knoten-Evidenz gegen die Kriterien gematcht wird.
///
/// # Returns
/// [`GoalReport`] mit erfüllten/offenen Kriterien, verletzten Invarianten,
/// `coverage` (`criteria_met.len() / acceptance_criteria.len()`, `1.0` wenn keine
/// Kriterien definiert sind), blockierenden Knoten und Vorschlägen für nächste
/// Schritte.
pub fn evaluate_goal(goal: &Goal, plan: &Plan) -> GoalReport {
    evaluate_evidence(goal, Some(plan), &[])
}

/// Evaluate a goal for interactive review or the WorkDriver. The caller
/// supplies only its visible plan, if any. This report never changes status.
#[must_use]
pub fn evaluate_goal_with_evidence(goal: &Goal, plan: Option<&Plan>) -> GoalReport {
    evaluate_evidence(goal, plan, &goal.evidence)
}

fn evaluate_evidence(goal: &Goal, plan: Option<&Plan>, direct: &[EvidenceRef]) -> GoalReport {
    let nodes = plan.map(|plan| plan.nodes.as_slice()).unwrap_or_default();
    let completed_evidence: Vec<&EvidenceRef> = nodes
        .iter()
        .filter(|n| n.status == PlanNodeStatus::Completed)
        .flat_map(|n| n.evidence.iter())
        .chain(direct)
        .collect();

    let mut criteria_met = Vec::new();
    let mut criteria_open = Vec::new();
    for (idx, criterion) in goal.acceptance_criteria.iter().enumerate() {
        if all_verification_satisfied(&criterion.verification, &completed_evidence) {
            criteria_met.push(idx);
        } else {
            criteria_open.push(idx);
        }
    }

    let invariants_violated: Vec<String> = goal
        .invariants
        .iter()
        .filter(|inv| !all_verification_satisfied(&inv.verification, &completed_evidence))
        .map(|inv| inv.id.clone())
        .collect();

    let coverage = if goal.acceptance_criteria.is_empty() {
        1.0
    } else {
        criteria_met.len() as f32 / goal.acceptance_criteria.len() as f32
    };

    let blocking_nodes: Vec<TaskId> = if criteria_open.is_empty() {
        Vec::new()
    } else {
        nodes
            .iter()
            .filter(|n| matches!(n.status, PlanNodeStatus::Ready | PlanNodeStatus::Blocked))
            .map(|n| n.id.clone())
            .collect()
    };

    let mut next_actions = Vec::new();
    for &idx in &criteria_open {
        next_actions.push(format!(
            "Kriterium {idx} ('{}') ist noch offen.",
            goal.acceptance_criteria[idx].description
        ));
    }
    for name in &invariants_violated {
        next_actions.push(format!("Invariante '{name}' ist (noch) nicht belegt."));
    }

    GoalReport {
        criteria_met,
        criteria_open,
        invariants_violated,
        coverage,
        blocking_nodes,
        next_actions,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::PathOrSymbol;
    use crate::test_support::{TestError, TestResult};
    use crate::types::{PlanNode, PlanNodeKind};

    /// Baut ein minimales Goal mit genau einem Akzeptanzkriterium (ohne
    /// Verifikationsschritte) — ausreichend für Matrix-/Actor-Tests, die nicht auf
    /// `evaluate_goal` abzielen.
    fn make_goal(status: GoalStatus) -> Goal {
        Goal {
            id: GoalId::new("g-test"),
            revision: 1,
            statement: "Testziel".to_owned(),
            non_goals: vec![],
            invariants: vec![],
            acceptance_criteria: vec![Criterion {
                description: "mindestens ein Kriterium".to_owned(),
                verification: vec![],
            }],
            constraints: vec![],
            open_questions: vec![],
            status,
            plan_id: None,
            plan_revision: None,
            evidence: vec![],
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            tenant: None,
        }
    }

    fn make_node(id: &str, status: PlanNodeStatus) -> PlanNode {
        PlanNode {
            id: TaskId::new(id),
            objective: "obj".to_owned(),
            dependencies: vec![],
            input_contracts: vec![],
            output_contracts: vec![],
            read_scope: vec![],
            write_scope: vec![PathOrSymbol::new(format!("src/{id}.rs"))],
            forbidden_scope: vec![],
            acceptance_criteria: vec![],
            invalidation_conditions: vec![],
            status,
            evidence: vec![],
            kind: PlanNodeKind::default(),
            wave: None,
            assignment: None,
            parent: None,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
        }
    }

    fn make_plan(nodes: Vec<PlanNode>) -> Plan {
        Plan {
            id: PlanId::new("p-goal-test"),
            revision: RevisionId::new(1),
            parent_revision: None,
            goal_statement: "Test".to_owned(),
            goal_id: None,
            nodes,
            created_at: OffsetDateTime::UNIX_EPOCH,
            updated_at: OffsetDateTime::UNIX_EPOCH,
            tenant: None,
        }
    }

    #[test]
    fn test_goal_id_display_and_from_str_roundtrip() -> TestResult {
        let id: GoalId = "goal-1".parse()?;
        assert_eq!(id.as_str(), "goal-1");
        assert_eq!(id.to_string(), "goal-1");
        Ok(())
    }

    #[test]
    fn test_goal_status_snake_case_serialization() -> TestResult {
        let cases = [
            (GoalStatus::Draft, "\"draft\""),
            (GoalStatus::Active, "\"active\""),
            (GoalStatus::Blocked, "\"blocked\""),
            (GoalStatus::Achieved, "\"achieved\""),
            (GoalStatus::Abandoned, "\"abandoned\""),
            (GoalStatus::Superseded, "\"superseded\""),
        ];
        for (status, expected) in cases {
            let json = serde_json::to_string(&status)?;
            assert_eq!(
                json, expected,
                "Status {:?} serialisiert nicht korrekt",
                status
            );
        }
        Ok(())
    }

    #[test]
    fn test_goal_action_op_tag_serialization() -> TestResult {
        let json = serde_json::to_string(&GoalAction::Inspect)?;
        assert!(json.contains("\"op\":\"inspect\""), "op-Tag fehlt: {json}");
        Ok(())
    }

    #[test]
    fn test_validate_goal_action_requires_existing_goal_for_non_set_actions() {
        assert!(matches!(
            validate_goal_action(None, &GoalAction::Inspect, "human:tester"),
            Err(PlanError::GoalNotFound)
        ));
    }

    #[test]
    fn test_validate_goal_action_set_rejects_empty_statement() -> TestResult {
        let mut goal = make_goal(GoalStatus::Draft);
        goal.statement = "   ".to_owned();
        let action = GoalAction::Set { goal };

        match validate_goal_action(None, &action, "human:tester") {
            Err(PlanError::InvalidId { field, value }) => {
                assert_eq!(field, "statement");
                assert_eq!(value, "   ");
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "Erwartet InvalidId{{field: \"statement\", ..}}, bekam {other:?}"
                )));
            }
        }
        Ok(())
    }

    #[test]
    fn test_validate_goal_action_status_matrix_legal_and_illegal() {
        let legal_pairs = [
            (GoalStatus::Draft, GoalStatus::Active),
            (GoalStatus::Draft, GoalStatus::Abandoned),
            (GoalStatus::Active, GoalStatus::Blocked),
            (GoalStatus::Active, GoalStatus::Abandoned),
            (GoalStatus::Active, GoalStatus::Superseded),
            (GoalStatus::Blocked, GoalStatus::Active),
            (GoalStatus::Blocked, GoalStatus::Abandoned),
            (GoalStatus::Blocked, GoalStatus::Superseded),
        ];
        let all_statuses = [
            GoalStatus::Draft,
            GoalStatus::Active,
            GoalStatus::Blocked,
            GoalStatus::Achieved,
            GoalStatus::Abandoned,
            GoalStatus::Superseded,
        ];

        for &from in &all_statuses {
            for &to in &all_statuses {
                let goal = make_goal(from);
                let action = GoalAction::SetStatus {
                    status: to,
                    reason: None,
                };
                // actor bewusst menschlich, um den Actor-Policy-Pfad hier nicht zu treffen.
                let result = validate_goal_action(Some(&goal), &action, "human:tester");
                let expected_legal = legal_pairs.contains(&(from, to));

                if expected_legal {
                    assert!(
                        result.is_ok(),
                        "{from:?} -> {to:?} sollte legal sein, war {result:?}"
                    );
                } else {
                    assert!(
                        matches!(result, Err(PlanError::GoalTransitionReserved { .. })),
                        "{from:?} -> {to:?} sollte illegal sein, war {result:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn achievement_requires_human_and_bound_receipts() {
        let goal = make_goal(GoalStatus::Active);
        let action = GoalAction::SetStatus {
            status: GoalStatus::Achieved,
            reason: None,
        };

        // Ein Modell-Akteur darf ein Goal nicht auf `Achieved` setzen — das bleibt
        // die Testabsicht. Die Fehlervariante ist `ActorNotAuthorized`, weil das
        // exakt ihr Zweck ist (Owner-reservierte Aktion durch nicht-menschlichen
        // Akteur), nicht `GoalTransitionReserved` (die für die Matrix- und
        // Kriterien-Prüfung reserviert bleibt, siehe `validate_status_transition`).
        assert!(matches!(
            validate_goal_action(Some(&goal), &action, "model:gpt"),
            Err(PlanError::ActorNotAuthorized { .. })
        ));
        assert!(validate_goal_action(Some(&goal), &action, "human:alice").is_err());
        let mut goal = goal;
        goal.acceptance_criteria[0].verification = vec![VerificationStep::Manual { note: "review".into() }];
        goal.evidence.push(EvidenceRef {
            kind: EvidenceKind::Manual, locator: "review".into(), actor: "human:alice".into(),
            attached_at: OffsetDateTime::UNIX_EPOCH, digest: Some(harw_types::ContentDigest::of(b"review")),
        });
        assert!(validate_goal_action(Some(&goal), &action, "human:alice").is_ok());
        assert!(validate_goal_action(Some(&goal), &action, "runtime:work-driver").is_err());
        goal.evidence[0].digest = None;
        assert!(validate_goal_action(Some(&goal), &action, "human:alice").is_err());
        goal.status = GoalStatus::Achieved;
        assert!(validate_goal_action(Some(&goal), &GoalAction::Refine { patch: GoalPatch::default() }, "human:alice").is_err());
        assert!(validate_goal_action(None, &GoalAction::Set { goal }, "human:alice").is_err());
    }

    #[test]
    fn test_apply_goal_action_refine_preserves_criteria_and_invariants() {
        let mut goal = make_goal(GoalStatus::Active);
        goal.invariants.push(Invariant {
            id: "inv-1".to_owned(),
            statement: "keine Downtime".to_owned(),
            verification: vec![],
        });
        let criteria_before = goal.acceptance_criteria.len();
        let invariants_before = goal.invariants.len();

        let patch = GoalPatch {
            statement: Some("neuer Wortlaut".to_owned()),
            ..GoalPatch::default()
        };
        apply_goal_action(
            &mut goal,
            &GoalAction::Refine { patch },
            OffsetDateTime::UNIX_EPOCH,
        );

        assert_eq!(goal.statement, "neuer Wortlaut");
        assert_eq!(goal.acceptance_criteria.len(), criteria_before);
        assert_eq!(goal.invariants.len(), invariants_before);
    }

    #[test]
    fn a_command_receipt_cannot_prove_a_different_exit() {
        let mut goal = make_goal(GoalStatus::Active);
        let command = |expect_exit| VerificationStep::Command { cmd: "check /7/report".into(), expect_exit };
        goal.acceptance_criteria[0].verification = vec![command(7)];
        goal.evidence.push(EvidenceRef {
            kind: EvidenceKind::VerifiedCommand,
            locator: command_receipt_locator("check /7/report", 7),
            actor: "runtime:work-driver".into(), attached_at: OffsetDateTime::UNIX_EPOCH,
            digest: Some(harw_types::ContentDigest::of(b"trace")),
        });
        assert!(completion_supported(&goal, &goal.evidence));
        goal.acceptance_criteria[0].verification = vec![command(0)];
        assert!(!completion_supported(&goal, &goal.evidence));
        assert_eq!(evaluate_goal_with_evidence(&goal, None).criteria_open, vec![0]);
        goal.evidence[0].locator = "check /7/report".into();
        assert!(!completion_supported(&goal, &goal.evidence));
        goal.evidence[0].locator = command_receipt_locator("check /7/report", 0);
        assert!(completion_supported(&goal, &goal.evidence));
        goal.invariants.push(Invariant {
            id: "exit".into(), statement: "Different expectation".into(),
            verification: vec![command(7)],
        });
        assert!(!completion_supported(&goal, &goal.evidence));
    }

    #[test]
    fn test_evaluate_goal_coverage_half_when_one_of_two_criteria_met() {
        let mut goal = make_goal(GoalStatus::Active);
        goal.acceptance_criteria = vec![
            Criterion {
                description: "Tests grün".to_owned(),
                verification: vec![VerificationStep::Command {
                    cmd: "cargo test".to_owned(),
                    expect_exit: 0,
                }],
            },
            Criterion {
                description: "Doku vollständig".to_owned(),
                verification: vec![VerificationStep::Manual {
                    note: "Review durch Alice".to_owned(),
                }],
            },
        ];

        let mut node = make_node("t1", PlanNodeStatus::Completed);
        node.evidence = vec![EvidenceRef {
            kind: EvidenceKind::CargoTest,
            locator: command_receipt_locator("cargo test", 0),
            attached_at: OffsetDateTime::UNIX_EPOCH,
            actor: "runtime:work-driver".to_owned(),
            digest: Some(harw_types::ContentDigest::of(b"trace")),
        }];
        let plan = make_plan(vec![node]);

        let report = evaluate_goal(&goal, &plan);

        assert_eq!(report.criteria_met, vec![0]);
        assert_eq!(report.criteria_open, vec![1]);
        assert!(
            (report.coverage - 0.5).abs() < f32::EPSILON,
            "Erwartet coverage 0.5, war {}",
            report.coverage
        );
    }

    /// Ein ungescoptes Ziel serialisiert kein `tenant`-Feld (Snapshots und
    /// `history.jsonl` bleiben byte-identisch), ein Snapshot von vor dem Feld
    /// lädt weiterhin als ungescopt.
    #[test]
    fn test_goal_tenant_is_optional_and_omitted_when_absent() -> TestResult {
        let goal = make_goal(GoalStatus::Active);
        let json = serde_json::to_string(&goal)?;
        assert!(
            !json.contains("tenant"),
            "kein tenant-Feld erwartet: {json}"
        );

        let mut value = serde_json::to_value(&goal)?;
        let obj = value
            .as_object_mut()
            .ok_or(TestError::Missing("Goal serialisiert als JSON-Objekt"))?;
        obj.remove("tenant");
        let legacy: Goal = serde_json::from_value(value)?;
        assert_eq!(legacy.tenant, None);
        assert_eq!(legacy.id.as_str(), "g-test");
        Ok(())
    }

    /// Ein gescoptes Ziel überlebt den Serde-Roundtrip mit seinem Mandanten.
    #[test]
    fn test_goal_with_tenant_roundtrips() -> TestResult {
        let goal = Goal {
            tenant: Some(harw_types::TenantId::from_str("tenant-a")),
            ..make_goal(GoalStatus::Active)
        };
        let json = serde_json::to_string(&goal)?;
        assert!(json.contains("\"tenant\":\"tenant-a\""), "{json}");
        let back: Goal = serde_json::from_str(&json)?;
        assert_eq!(back.tenant, goal.tenant);
        Ok(())
    }

    /// Ein neuer Entwurf ist sofort speicherbar und kann danach aktiv werden.
    #[test]
    fn test_goal_draft_can_be_stored_and_become_active() -> TestResult {
        let draft = Goal::draft(GoalId::new("g-new"), "Buch fertigstellen".to_owned(), None);
        assert_eq!((draft.status, draft.revision), (GoalStatus::Draft, 0));
        assert!(!serde_json::to_string(&draft)?.contains("tenant"));
        let actor = "owner-device:fixture";
        let set = GoalAction::Set {
            goal: draft.clone(),
        };
        validate_goal_action(None, &set, actor)?;
        let active = GoalAction::SetStatus {
            status: GoalStatus::Active,
            reason: None,
        };
        validate_goal_action(Some(&draft), &active, actor)?;

        let tenant = harw_types::TenantId::from_str("tenant-a");
        let owned = Goal::draft(GoalId::new("g-new"), "Buch".to_owned(), Some(tenant));
        assert!(serde_json::to_string(&owned)?.contains("\"tenant\":\"tenant-a\""));
        Ok(())
    }

    fn free(kind: ConstraintKind, statement: &str) -> Constraint {
        Constraint {
            kind,
            statement: statement.to_owned(),
            term: None,
        }
    }

    fn refine(patch: GoalPatch) -> GoalAction {
        GoalAction::Refine { patch }
    }

    /// Eine Zeile von vor den Termen bleibt byte-identisch.
    #[test]
    fn test_constraint_without_term_keeps_its_stored_form() -> TestResult {
        let stored = r#"{"kind":"time","statement":"2027-01-01T00:00:00Z"}"#;
        let row: Constraint = serde_json::from_str(stored)?;
        assert_eq!(row.term, None);
        assert_eq!(serde_json::to_string(&row)?, stored);
        // Auch ein lesbares Datum bleibt Freitext.
        let mut goal = make_goal(GoalStatus::Active);
        goal.constraints = vec![row, free(ConstraintKind::Dependency, "g-other")];
        assert_eq!(goal.due_at(), None);
        assert_eq!(goal.depends_on().count(), 0);

        let patch = serde_json::to_string(&GoalPatch::default())?;
        assert!(!patch.contains("draft_criteria"), "{patch}");
        let stored =
            r#"{"statement":null,"non_goals":null,"constraints":null,"open_questions":null}"#;
        assert_eq!(patch, stored);
        assert!(
            serde_json::from_str::<GoalPatch>(stored)?
                .draft_criteria
                .is_none()
        );
        Ok(())
    }

    /// Eine ältere Programmversion kennt `term` nicht und liest den Text.
    #[test]
    fn test_new_constraint_stays_readable_without_its_term() -> TestResult {
        #[derive(Serialize, Deserialize)]
        struct Old {
            kind: ConstraintKind,
            statement: String,
        }
        let goal = make_goal(GoalStatus::Draft);
        let rows = goal.constraints_with(
            Some(GoalPriority::High),
            Some(OffsetDateTime::UNIX_EPOCH),
            vec![GoalId::new("g-other")],
        );
        let stored = serde_json::to_string(&rows)?;
        let old: Vec<Old> = serde_json::from_str(&stored)?;
        let read: Vec<_> = old
            .iter()
            .map(|row| (row.kind, row.statement.as_str()))
            .collect();
        assert_eq!(
            read,
            [
                (ConstraintKind::Policy, "priority: high"),
                (ConstraintKind::Time, "1970-01-01T00:00:00Z"),
                (ConstraintKind::Dependency, "g-other"),
            ]
        );

        let mut goal = make_goal(GoalStatus::Draft);
        goal.constraints = serde_json::from_str(&stored)?;
        assert_eq!(goal.priority(), Some(GoalPriority::High));
        assert_eq!(goal.due_at(), Some(OffsetDateTime::UNIX_EPOCH));
        assert!(goal.depends_on().eq([&GoalId::new("g-other")]));

        // Was sie zurückschreibt, ist nur noch Freitext.
        goal.constraints = serde_json::from_str(&serde_json::to_string(&old)?)?;
        assert_eq!((goal.priority(), goal.due_at()), (None, None));
        assert_eq!(goal.depends_on().count(), 0);
        Ok(())
    }

    #[test]
    fn test_constraints_with_replaces_only_terms() {
        let mut goal = make_goal(GoalStatus::Active);
        goal.constraints = vec![
            free(ConstraintKind::Time, "vor dem Sommer"),
            GoalTerm::Priority {
                priority: GoalPriority::Low,
            }
            .into(),
            free(ConstraintKind::Policy, "priority: high"),
            GoalTerm::Goal {
                id: GoalId::new("g-old"),
            }
            .into(),
        ];
        goal.constraints = goal.constraints_with(
            Some(GoalPriority::Normal),
            None,
            vec![GoalId::new("g-b"), GoalId::new("g-a")],
        );
        let texts: Vec<_> = goal
            .constraints
            .iter()
            .map(|row| row.statement.as_str())
            .collect();
        assert_eq!(
            texts,
            [
                "vor dem Sommer",
                "priority: high",
                "priority: normal",
                "g-b",
                "g-a"
            ]
        );
        assert_eq!(goal.priority(), Some(GoalPriority::Normal));
        let kept = goal.constraints_with(None, None, Vec::new());
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|row| row.term.is_none()));
    }

    #[test]
    fn test_validate_goal_action_refuses_contradicting_terms() {
        let goal = make_goal(GoalStatus::Active);
        let ids = |ids: &[&str]| ids.iter().map(|id| GoalId::new(*id)).collect::<Vec<_>>();
        let many: Vec<_> = (0..=MAX_GOAL_DEPENDENCIES)
            .map(|index| GoalId::new(format!("g-{index}")))
            .collect();
        let mut twice = goal.constraints_with(Some(GoalPriority::Low), None, Vec::new());
        twice.extend(goal.constraints_with(Some(GoalPriority::High), None, Vec::new()));
        let now = Some(OffsetDateTime::UNIX_EPOCH);
        let mut dates = goal.constraints_with(None, now, Vec::new());
        dates.extend(goal.constraints_with(None, now, Vec::new()));
        for constraints in [
            twice,
            dates,
            goal.constraints_with(None, None, ids(&["g-test"])),
            goal.constraints_with(None, None, ids(&["g-a", "g-a"])),
            goal.constraints_with(None, None, ids(&[" "])),
            goal.constraints_with(None, None, many.clone()),
        ] {
            let set = GoalAction::Set {
                goal: Goal {
                    constraints: constraints.clone(),
                    ..goal.clone()
                },
            };
            let patch = GoalPatch {
                constraints: Some(constraints),
                ..GoalPatch::default()
            };
            for action in [refine(patch), set] {
                assert!(matches!(
                    validate_goal_action(Some(&goal), &action, "human:tester"),
                    Err(PlanError::InvalidId {
                        field: "constraints",
                        ..
                    })
                ));
            }
        }
        let most = many.into_iter().take(MAX_GOAL_DEPENDENCIES).collect();
        let mut constraints = goal.constraints_with(Some(GoalPriority::Low), now, most);
        // Gleiche Freitexte waren immer erlaubt.
        constraints.push(free(ConstraintKind::Dependency, "g-test"));
        constraints.push(free(ConstraintKind::Dependency, "g-test"));
        let patch = GoalPatch {
            constraints: Some(constraints),
            ..GoalPatch::default()
        };
        assert!(validate_goal_action(Some(&goal), &refine(patch), "human:tester").is_ok());
    }

    #[test]
    fn test_only_a_person_replaces_the_criteria_of_a_draft() {
        let action = refine(GoalPatch {
            draft_criteria: Some(vec![]),
            ..GoalPatch::default()
        });
        let mut draft = make_goal(GoalStatus::Draft);
        assert!(validate_goal_action(Some(&draft), &action, "owner-device:x").is_ok());
        assert!(matches!(
            validate_goal_action(Some(&draft), &action, "model:x"),
            Err(PlanError::ActorNotAuthorized { .. })
        ));
        assert!(matches!(
            validate_goal_action(None, &action, "owner-device:x"),
            Err(PlanError::GoalNotFound)
        ));
        for status in [
            GoalStatus::Active,
            GoalStatus::Blocked,
            GoalStatus::Achieved,
            GoalStatus::Abandoned,
            GoalStatus::Superseded,
        ] {
            assert!(matches!(
                validate_goal_action(Some(&make_goal(status)), &action, "owner-device:x"),
                Err(PlanError::GoalTransitionReserved { .. })
            ));
        }
        apply_goal_action(&mut draft, &action, OffsetDateTime::UNIX_EPOCH);
        assert!(draft.acceptance_criteria.is_empty());
        assert_eq!(draft.statement, "Testziel");
    }

    /// Eine vergangene Frist und offene Abhängigkeiten sind nur Angaben.
    #[test]
    fn test_terms_change_no_transition_and_no_report() {
        let statuses = [
            GoalStatus::Draft,
            GoalStatus::Active,
            GoalStatus::Blocked,
            GoalStatus::Achieved,
            GoalStatus::Abandoned,
            GoalStatus::Superseded,
        ];
        for from in statuses {
            let plain = make_goal(from);
            let mut dated = plain.clone();
            dated.constraints = plain.constraints_with(
                Some(GoalPriority::High),
                Some(OffsetDateTime::UNIX_EPOCH),
                vec![GoalId::new("g-open")],
            );
            for status in statuses {
                let action = GoalAction::SetStatus {
                    status,
                    reason: None,
                };
                assert_eq!(
                    validate_goal_action(Some(&plain), &action, "human:tester").is_ok(),
                    validate_goal_action(Some(&dated), &action, "human:tester").is_ok(),
                    "{from:?} -> {status:?}"
                );
            }
            let plan = make_plan(vec![make_node("t1", PlanNodeStatus::Ready)]);
            let (before, after) = (evaluate_goal(&plain, &plan), evaluate_goal(&dated, &plan));
            assert_eq!(format!("{before:?}"), format!("{after:?}"));
        }
    }
}
