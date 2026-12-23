//! Das Ziel überlebt Compact und Modellwechsel.
//!
//! # Verantwortungsbereich
//! [`GoalContextProvider`] ist ein `harw_extension_api::ContextProvider`, der
//! in **jedem** Turn dasselbe kompakte Fragment beisteuert: Zielsatz, offene
//! Akzeptanzkriterien, Invarianten, die aktuell ausführbaren Knoten und die
//! Coverage aus `harw_plan::goal::evaluate_goal`.
//!
//! Das ist der Punkt, an dem philosophy.md §5 praktisch wird: ein
//! Context-Compact, ein Modellwechsel oder ein neuer Worker dürfen das Ziel
//! nicht verlieren. Weil jeder Turn die Stores live prüft, kann das Fragment
//! weder veralten noch aus dem Fenster fallen; wiederverwendet wird es nur,
//! solange seine Quellrevision unverändert ist.
//!
//! # Warum der `impl` von Hand geschrieben ist
//! Das Attribut-Makro `#[harw_macros::context_provider]` erzeugt aus einer
//! freien `async fn(ctx: &TurnInputContext, state: &StateType)` eine Struct
//! mit **genau einem** Feld `state` und einem `new(state)`-Konstruktor
//! (siehe `harw-macros/src/contributor.rs`, `expand_context_provider`). Der
//! hier verlangte Provider hält drei Werte (Goal-Store, Plan-Store,
//! Zeichenlimit) und soll sie einzeln benennen; er müsste sie sonst in eine
//! künstliche State-Struct verpacken und hieße dann `GoalContextProvider {
//! state: … }`. Die Makro-Signatur passt also nicht — der `impl` steht von
//! Hand, das `Box::pin`-Boilerplate ist genau eine Zeile.
//!
//! # Deckelung
//! Der Inhalt ist auf `max_chars` Zeichen begrenzt (Default
//! [`DEFAULT_MAX_CHARS`]). Gekappt wird auf Zeichen-, nicht auf Byte-Grenzen,
//! und das Ende wird mit `…` markiert, damit ein Leser sieht, dass etwas fehlt.
//!
//! # Exportierte Typen
//! [`GoalContextProvider`], [`DEFAULT_MAX_CHARS`].
//!
//! # Concurrency
//! `Send + Sync`; hält nur `Arc`-Zeiger auf die Stores und erzeugt pro Aufruf
//! einen frischen String. `contribute` blockiert nicht — es liest die Stores
//! synchron und verpackt das Ergebnis in ein bereits fertiges Future.
//!
//! # Fehler
//! Keine. Ist kein Goal oder kein Plan vorhanden, ist das Ergebnis eine leere
//! Fragmentliste — ein fehlendes Ziel ist zur Kontext-Zusammenstellung kein
//! Fehler, sondern schlicht nichts beizutragen. Ein gescheiterter Lesezugriff
//! liefert ebenfalls nichts, meldet sich aber als
//! [`ContextSourceRevision::Unavailable`] und nie als unveränderte Quelle.

use std::sync::Arc;

use harw_extension_api::contributors::{
    ContextOutput, ContextProvider, ContextRead, ContextReadRequest, ContextSourceRevision,
    ExtFuture,
};
use harw_extension_api::types::{ContextFragment, TurnInputContext};
use harw_plan::goal::{Goal, GoalId, GoalStatus, GoalStore, evaluate_goal};
use harw_plan::{PlanError, PlanId, PlanNodeKind, PlanResult, PlanStore, RevisionId};
use harw_types::ContentDigest;

/// Voreingestelltes Zeichenlimit eines Ziel-Fragments.
pub const DEFAULT_MAX_CHARS: usize = 2000;

/// Beschriftung des beigesteuerten Fragments.
const FRAGMENT_LABEL: &str = "plan-goal";

/// Injiziert Goal, offene Kriterien und ausführbare Knoten in jeden Turn.
///
/// # Description
/// Siehe Modul-Dokumentation. Der Provider hält keine Kopie des Ziels — er
/// liest bei jedem Turn den aktuellen Zustand, damit ein verfeinertes Goal
/// sofort wirkt.
///
/// # Concurrency
/// `Send + Sync`; klont beim Erzeugen nur `Arc`-Zeiger.
///
/// # Examples
/// ```rust,no_run
/// use std::sync::Arc;
/// use harw_plan::{InMemoryPlanStore, PlanStore};
/// use harw_plan_bridge::GoalContextProvider;
///
/// # fn demo(goal: Arc<dyn harw_plan::goal::GoalStore>) {
/// let plan: Arc<dyn PlanStore> = Arc::new(InMemoryPlanStore::new());
/// let provider = GoalContextProvider::new(goal, plan);
/// assert_eq!(provider.max_chars(), harw_plan_bridge::DEFAULT_MAX_CHARS);
/// # }
/// ```
pub struct GoalContextProvider {
    /// Quelle des Ziels.
    goal: Arc<dyn GoalStore>,
    /// Quelle des Plans (für ausführbare Knoten und Coverage).
    plan: Arc<dyn PlanStore>,
    /// Obergrenze des beigesteuerten Textes in Zeichen.
    max_chars: usize,
}

impl GoalContextProvider {
    /// Erzeugt einen Provider mit dem Standardlimit.
    ///
    /// # Arguments
    /// - `goal` (`Arc<dyn GoalStore>`): Quelle des Ziels.
    /// - `plan` (`Arc<dyn PlanStore>`): Quelle des Plans.
    ///
    /// # Returns
    /// Einen Provider mit `max_chars = ` [`DEFAULT_MAX_CHARS`].
    #[must_use]
    pub fn new(goal: Arc<dyn GoalStore>, plan: Arc<dyn PlanStore>) -> Self {
        Self::with_max_chars(goal, plan, DEFAULT_MAX_CHARS)
    }

    /// Erzeugt einen Provider mit eigenem Zeichenlimit.
    ///
    /// # Arguments
    /// - `goal` (`Arc<dyn GoalStore>`): Quelle des Ziels.
    /// - `plan` (`Arc<dyn PlanStore>`): Quelle des Plans.
    /// - `max_chars` (`usize`): Obergrenze in Zeichen. `0` schaltet den
    ///   Beitrag ab (leere Fragmentliste).
    ///
    /// # Returns
    /// Den konfigurierten Provider.
    #[must_use]
    pub fn with_max_chars(
        goal: Arc<dyn GoalStore>,
        plan: Arc<dyn PlanStore>,
        max_chars: usize,
    ) -> Self {
        Self {
            goal,
            plan,
            max_chars,
        }
    }

    /// Gibt das geltende Zeichenlimit zurück.
    #[must_use]
    pub fn max_chars(&self) -> usize {
        self.max_chars
    }

    /// Baut die Fragmente synchron.
    ///
    /// # Description
    /// Die eigentliche Arbeit von [`ContextProvider::contribute`], als
    /// synchrone Methode: sie macht keine `await`-Punkte, und so ist sie ohne
    /// Runtime testbar.
    ///
    /// Inhalt in dieser Reihenfolge: Zielsatz, nummerierte offene
    /// Akzeptanzkriterien, Invarianten, ausführbare Knoten mit ihrem
    /// `objective`, Coverage. Erfüllte Kriterien werden weggelassen — der
    /// Kontext soll sagen, was noch fehlt, nicht was schon erledigt ist.
    ///
    /// # Returns
    /// Genau ein [`ContextFragment`], oder eine leere Liste, wenn kein Ziel
    /// gebunden ist, der Plan fehlt, ein Store nicht lesbar ist oder
    /// `max_chars == 0`.
    ///
    /// # Concurrency
    /// Liest beide Stores nacheinander; hält danach keine Locks mehr.
    #[must_use]
    pub fn fragments(&self) -> Vec<ContextFragment> {
        self.try_fragment()
            .unwrap_or_else(|error| {
                tracing::debug!(error = %error, "goal.context.read_failed");
                None
            })
            .into_iter()
            .collect()
    }

    /// Wie [`Self::fragments`], hält aber „nichts beizutragen“ (`Ok(None)`) und
    /// einen gescheiterten Lesezugriff (`Err`) auseinander.
    fn try_fragment(&self) -> PlanResult<Option<ContextFragment>> {
        if self.max_chars == 0 {
            return Ok(None);
        }

        let goal = match self.goal.current() {
            Ok(goal) => goal,
            Err(PlanError::GoalNotFound) => {
                tracing::debug!("Kein Goal gebunden — kein Ziel-Fragment");
                return Ok(None);
            }
            Err(error) => return Err(error),
        };
        let plan = match self.plan.current() {
            Ok(plan) => plan,
            Err(PlanError::PlanNotFound) => {
                tracing::debug!("Kein Plan vorhanden — kein Ziel-Fragment");
                return Ok(None);
            }
            Err(error) => return Err(error),
        };

        let report = evaluate_goal(&goal, &plan);
        let mut content = String::new();

        content.push_str("# Ziel\n");
        content.push_str(goal.statement.trim());
        content.push('\n');

        if !report.criteria_open.is_empty() {
            content.push_str("\n## Offene Akzeptanzkriterien\n");
            for (position, &index) in report.criteria_open.iter().enumerate() {
                let Some(criterion) = goal.acceptance_criteria.get(index) else {
                    continue;
                };
                content.push_str(&format!(
                    "{}. {}\n",
                    position + 1,
                    criterion.description.trim()
                ));
            }
        }

        if !goal.invariants.is_empty() {
            content.push_str("\n## Invarianten\n");
            for invariant in &goal.invariants {
                let violated = report.invariants_violated.contains(&invariant.id);
                content.push_str(&format!(
                    "- {}{}\n",
                    invariant.statement.trim(),
                    if violated { " (noch nicht belegt)" } else { "" }
                ));
            }
        }

        let ready = harw_plan::graph::ready_nodes(&plan);
        if !ready.is_empty() {
            content.push_str("\n## Jetzt ausführbar\n");
            for node in ready {
                content.push_str(&format!(
                    "- {} [{}]: {}\n",
                    node.id,
                    kind_label(node.kind),
                    node.objective.trim()
                ));
            }
        }

        content.push_str(&format!(
            "\n## Abdeckung\n{} von {} Akzeptanzkriterien belegt ({:.0} %).\n",
            report.criteria_met.len(),
            goal.acceptance_criteria.len(),
            report.coverage * 100.0
        ));

        Ok(Some(ContextFragment {
            label: FRAGMENT_LABEL.to_owned(),
            content: truncate_to_chars(&content, self.max_chars),
        }))
    }
}

impl ContextProvider for GoalContextProvider {
    fn context_outputs(&self) -> Option<&'static [ContextOutput]> {
        const OUTPUTS: &[ContextOutput] = &[ContextOutput::legacy(FRAGMENT_LABEL)];
        Some(OUTPUTS)
    }

    fn context_revision(&self, _request: &ContextReadRequest<'_>) -> ContextSourceRevision {
        match self.try_fragment() {
            Ok(fragment) => goal_revision(fragment.as_ref()),
            Err(error) => {
                tracing::debug!(error = %error, "goal.context.read_failed");
                ContextSourceRevision::Unavailable
            }
        }
    }

    /// Das Fragment hängt nur von den beiden Stores ab, nicht von Turn, Anfrage
    /// oder Verlauf; die Revision bindet seinen vollständigen Inhalt.
    fn context_reusable_across_turns(&self) -> bool {
        true
    }

    fn read_context<'a>(
        &'a self,
        request: &'a ContextReadRequest<'a>,
    ) -> ExtFuture<'a, ContextRead> {
        Box::pin(async move {
            match self.try_fragment() {
                Ok(fragment) => {
                    let revision = goal_revision(fragment.as_ref());
                    ContextRead::from_v1(
                        fragment.filter(|_| request.wants(FRAGMENT_LABEL)),
                        revision,
                    )
                }
                Err(error) => {
                    tracing::debug!(error = %error, "goal.context.read_failed");
                    ContextRead::from_v1(None, ContextSourceRevision::Unavailable)
                }
            }
        })
    }

    fn contribute<'a>(&'a self, _ctx: &'a TurnInputContext) -> ExtFuture<'a, Vec<ContextFragment>> {
        // Der Provider liest nur zwei synchrone Stores; es gibt nichts
        // abzuwarten. Das Future ist beim ersten Poll bereits fertig.
        Box::pin(async move { self.fragments() })
    }
}

// ──────────────────────────────────────────────────────────────────────────────
// Interne Hilfsfunktionen
// ──────────────────────────────────────────────────────────────────────────────

/// Quellrevision des gerenderten Ziel-Fragments.
///
/// Bindet genau die Bytes, die das Modell sieht: eine Store-Änderung ohne
/// Wirkung auf das Fragment verwirft nichts, jede sichtbare Änderung schon. Das
/// führende Byte trennt „kein Ziel“ von jedem Inhalt.
fn goal_revision(fragment: Option<&ContextFragment>) -> ContextSourceRevision {
    let mut bytes = vec![u8::from(fragment.is_some())];
    if let Some(fragment) = fragment {
        bytes.extend_from_slice(fragment.content.as_bytes());
    }
    ContextSourceRevision::Current(ContentDigest::of(&bytes))
}

/// Kürzt einen Text auf höchstens `max_chars` Zeichen (zeichengenau).
///
/// Wird gekürzt, endet das Ergebnis auf `…`, damit ein Leser die Kürzung sieht.
/// Bei `max_chars == 0` ist das Ergebnis leer.
fn truncate_to_chars(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    // Ein Zeichen bleibt für die Ellipse reserviert.
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

/// Kurzform einer Knotenart für die Kontextzeile.
fn kind_label(kind: PlanNodeKind) -> &'static str {
    match kind {
        PlanNodeKind::Research => "research",
        PlanNodeKind::Explore => "explore",
        PlanNodeKind::Analysis => "analysis",
        PlanNodeKind::Synthesis => "synthesis",
        PlanNodeKind::Contract => "contract",
        PlanNodeKind::Coding => "coding",
        PlanNodeKind::Integration => "integration",
        PlanNodeKind::Verification => "verification",
        PlanNodeKind::Docs => "docs",
        PlanNodeKind::Composite => "composite",
    }
}

// ── Session→Goal-Bindung und read-only Zielmodus-Projektion (h9) ─────────────

/// Bindet eine UI-Session an das aktuell gültige Goal — **read-only**.
///
/// Die Bindung liegt bewusst außerhalb des Goal-Modells (`Goal` bleibt
/// session-frei, siehe `goal.rs`); sie ist eine Laufzeit-Zuordnung im
/// Bridge-Layer. Die Projektion [`SessionGoalBinding::projection`] erzeugt
/// eine reine Ansicht — keine Schreibpfade, keine Mutation.
#[derive(Debug, Clone)]
pub struct SessionGoalBinding {
    /// Id der UI-Session, für die die Projektion gebildet wird.
    session_id: String,
    /// True, wenn die Session nachweislich an ein Goal gebunden ist
    /// (Session→Goal-Bindung nachgewiesen); sonst gilt Profil-Scope.
    session_bound: bool,
}

impl SessionGoalBinding {
    /// Neue Bindungsansicht für `session_id`. `session_bound` nur setzen,
    /// wenn eine Session→Goal-Bindung nachgewiesen wurde.
    #[must_use]
    pub fn new(session_id: impl Into<String>, session_bound: bool) -> Self {
        Self {
            session_id: session_id.into(),
            session_bound,
        }
    }

    /// Session-Id der Bindung.
    #[must_use]
    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    /// Reine Projektion von Goal und gebundenem Plan in eine Ansicht für
    /// die UI. Nur lesend: Status, Kriterien, Invarianten, Plan-Id/Revision.
    /// (Welche Kriterien erfüllt sind, entscheidet `evaluate_goal` gegen
    /// den Plan — die Ansicht listet die Beschreibungen.)
    #[must_use]
    pub fn projection(&self, goal: &Goal) -> GoalModeView {
        GoalModeView {
            session_id: self.session_id.clone(),
            scope: if self.session_bound {
                GoalModeScope::Session
            } else {
                GoalModeScope::Profile
            },
            goal_id: goal.id.clone(),
            statement: goal.statement.clone(),
            status: goal.status,
            acceptance_criteria: goal
                .acceptance_criteria
                .iter()
                .map(|criterion| criterion.description.clone())
                .collect(),
            invariants: goal
                .invariants
                .iter()
                .map(|invariant| invariant.statement.clone())
                .collect(),
            plan_id: goal.plan_id.clone(),
            plan_revision: goal.plan_revision,
        }
    }
}

/// Scope-Angabe der Zielmodus-Anzeige (ehrlich degradieren, h9).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GoalModeScope {
    /// Session→Goal-Bindung nachgewiesen: Anzeige ist sessionspezifisch.
    Session,
    /// Keine nachgewiesene Session-Bindung: Profil-Scope anzeigen.
    Profile,
}

/// Read-only Ansicht des Goal-/Planstands für den TUI-Zielmodus.
///
/// Reine Projektion — die UI darf daraus nichts mutieren. Bei fehlender
/// oder veralteter Datenquelle zeigt die UI ehrlich „kein Ziel gebunden".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalModeView {
    /// Session, für die die Projektion gebildet wurde.
    pub session_id: String,
    /// Sessionspezifisch oder Profil-Scope (keine nachgewiesene Bindung).
    pub scope: GoalModeScope,
    /// Id des Ziels.
    pub goal_id: GoalId,
    /// Zielsatz.
    pub statement: String,
    /// Lebenszyklus-Status des Ziels.
    pub status: GoalStatus,
    /// Akzeptanzkriterien des Ziels (Beschreibungen).
    pub acceptance_criteria: Vec<String>,
    /// Invarianten des Ziels.
    pub invariants: Vec<String>,
    /// Gebundener Plan (falls vorhanden).
    pub plan_id: Option<PlanId>,
    /// Revision des gebundenen Plans (falls vorhanden).
    pub plan_revision: Option<RevisionId>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx};
    use crate::testing::{
        InMemoryGoalStore, coding_node, goal_with_open_criterion, seeded_plan_store,
    };
    use harw_plan::actions::PlanAction;
    use harw_plan::goal::{GoalAction, GoalEvent, GoalPatch};
    use harw_plan::{InMemoryPlanStore, PlanNodeStatus};
    use std::sync::atomic::{AtomicBool, Ordering};

    fn provider(max_chars: usize) -> TestResult<GoalContextProvider> {
        let goal_store = InMemoryGoalStore::new();
        goal_store
            .apply(
                GoalAction::Set {
                    goal: goal_with_open_criterion(),
                },
                "operator",
            )
            .map_err(ctx("Goal setzen"))?;
        let plan = seeded_plan_store(vec![
            coding_node("t-1", PlanNodeStatus::Ready),
            coding_node("t-2", PlanNodeStatus::Completed),
        ])?;

        Ok(GoalContextProvider::with_max_chars(
            Arc::new(goal_store),
            Arc::new(plan),
            max_chars,
        ))
    }

    #[test]
    fn test_fragments_contain_goal_open_criteria_ready_nodes_and_coverage() -> TestResult {
        let fragments = provider(DEFAULT_MAX_CHARS)?.fragments();

        assert_eq!(fragments.len(), 1);
        let fragment = &fragments[0];
        assert_eq!(fragment.label, FRAGMENT_LABEL);

        let content = fragment.content.as_str();
        assert!(content.contains("# Ziel"), "{content}");
        assert!(content.contains("Bridge fertigstellen"), "{content}");
        assert!(
            content.contains("## Offene Akzeptanzkriterien"),
            "{content}"
        );
        assert!(content.contains("1. alle Tests grün"), "{content}");
        assert!(content.contains("## Invarianten"), "{content}");
        assert!(content.contains("## Jetzt ausführbar"), "{content}");
        assert!(content.contains("t-1 [coding]"), "{content}");
        assert!(content.contains("## Abdeckung"), "{content}");
        Ok(())
    }

    #[test]
    fn test_completed_nodes_are_not_listed_as_ready() -> TestResult {
        let fragments = provider(DEFAULT_MAX_CHARS)?.fragments();
        let content = fragments[0].content.as_str();
        assert!(
            !content.contains("t-2 ["),
            "abgeschlossener Knoten gelistet: {content}"
        );
        Ok(())
    }

    #[test]
    fn test_fragments_respect_max_chars() -> TestResult {
        let limit = 80;
        let fragments = provider(limit)?.fragments();

        assert_eq!(fragments.len(), 1);
        let content = fragments[0].content.as_str();
        assert!(
            content.chars().count() <= limit,
            "Fragment ist {} Zeichen lang",
            content.chars().count()
        );
        assert!(content.ends_with('…'), "Kürzung nicht markiert: {content}");
        Ok(())
    }

    #[test]
    fn test_zero_max_chars_contributes_nothing() -> TestResult {
        assert!(provider(0)?.fragments().is_empty());
        Ok(())
    }

    #[test]
    fn test_missing_goal_contributes_nothing() -> TestResult {
        let provider = GoalContextProvider::new(
            Arc::new(InMemoryGoalStore::new()),
            Arc::new(seeded_plan_store(vec![coding_node(
                "t-1",
                PlanNodeStatus::Ready,
            )])?),
        );
        assert!(provider.fragments().is_empty());
        Ok(())
    }

    #[test]
    fn test_missing_plan_contributes_nothing() -> TestResult {
        let goal_store = InMemoryGoalStore::new();
        goal_store
            .apply(
                GoalAction::Set {
                    goal: goal_with_open_criterion(),
                },
                "operator",
            )
            .map_err(ctx("Goal setzen"))?;
        let provider =
            GoalContextProvider::new(Arc::new(goal_store), Arc::new(InMemoryPlanStore::new()));
        assert!(provider.fragments().is_empty());
        Ok(())
    }

    /// Goal-Store, dessen Lesezugriff sich auf Zuruf mit einem I/O-Fehler meldet.
    struct FlakyGoalStore {
        inner: InMemoryGoalStore,
        fail: AtomicBool,
    }

    impl GoalStore for FlakyGoalStore {
        fn current(&self) -> PlanResult<Goal> {
            if self.fail.load(Ordering::SeqCst) {
                return Err(PlanError::Io(std::io::Error::other("injizierter Fehler")));
            }
            self.inner.current()
        }

        fn revision(&self) -> u64 {
            self.inner.revision()
        }

        fn apply(&self, action: GoalAction, actor: &str) -> PlanResult<GoalEvent> {
            self.inner.apply(action, actor)
        }

        fn history(&self, since: Option<u64>) -> PlanResult<Vec<GoalEvent>> {
            self.inner.history(since)
        }
    }

    fn request(input: &TurnInputContext) -> ContextReadRequest<'_> {
        ContextReadRequest {
            input,
            outputs: None,
            user_query: None,
        }
    }

    #[tokio::test]
    async fn revision_is_stable_until_goal_or_plan_content_changes() -> TestResult {
        let goal = Arc::new(InMemoryGoalStore::new());
        let plan = Arc::new(seeded_plan_store(vec![coding_node(
            "t-1",
            PlanNodeStatus::Ready,
        )])?);
        let goal_store: Arc<dyn GoalStore> = goal.clone();
        let plan_store: Arc<dyn PlanStore> = plan.clone();
        let provider = GoalContextProvider::new(goal_store, plan_store);
        let input = TurnInputContext::default();
        let request = request(&input);

        let unbound = provider.read_context(&request).await;
        assert!(unbound.fragments.is_empty());
        assert!(matches!(
            unbound.revision,
            ContextSourceRevision::Current(_)
        ));

        goal.apply(
            GoalAction::Set {
                goal: goal_with_open_criterion(),
            },
            "operator",
        )
        .map_err(ctx("Goal setzen"))?;
        let first = provider.read_context(&request).await;
        assert_eq!(first.fragments.len(), 1);
        assert_ne!(first.revision, unbound.revision);
        assert_eq!(provider.context_revision(&request), first.revision);
        assert_eq!(provider.context_revision(&request), first.revision);

        goal.apply(
            GoalAction::Refine {
                patch: GoalPatch {
                    statement: Some("Bridge neu ausrichten".to_owned()),
                    ..GoalPatch::default()
                },
            },
            "operator",
        )
        .map_err(ctx("Goal verfeinern"))?;
        let refined = provider.context_revision(&request);
        assert!(matches!(refined, ContextSourceRevision::Current(_)));
        assert_ne!(refined, first.revision);

        plan.apply(
            PlanAction::SetStatus {
                id: harw_plan::TaskId::new("t-1"),
                status: PlanNodeStatus::InProgress,
                reason: None,
            },
            "runtime",
        )
        .map_err(ctx("Knoten starten"))?;
        let started = provider.context_revision(&request);
        assert!(matches!(started, ContextSourceRevision::Current(_)));
        assert_ne!(started, refined);
        Ok(())
    }

    #[tokio::test]
    async fn failed_goal_read_is_unavailable_and_not_an_unchanged_source() -> TestResult {
        let inner = InMemoryGoalStore::new();
        inner
            .apply(
                GoalAction::Set {
                    goal: goal_with_open_criterion(),
                },
                "operator",
            )
            .map_err(ctx("Goal setzen"))?;
        let goal = Arc::new(FlakyGoalStore {
            inner,
            fail: AtomicBool::new(false),
        });
        let goal_store: Arc<dyn GoalStore> = goal.clone();
        let provider = GoalContextProvider::new(
            goal_store,
            Arc::new(seeded_plan_store(vec![coding_node(
                "t-1",
                PlanNodeStatus::Ready,
            )])?),
        );
        let input = TurnInputContext::default();
        let request = request(&input);
        let intact = provider.context_revision(&request);
        assert!(matches!(intact, ContextSourceRevision::Current(_)));

        goal.fail.store(true, Ordering::SeqCst);
        assert_eq!(
            provider.context_revision(&request),
            ContextSourceRevision::Unavailable
        );
        let failed = provider.read_context(&request).await;
        assert_eq!(failed.revision, ContextSourceRevision::Unavailable);
        assert!(failed.fragments.is_empty());
        assert!(provider.fragments().is_empty());

        goal.fail.store(false, Ordering::SeqCst);
        assert_eq!(provider.context_revision(&request), intact);
        Ok(())
    }

    #[test]
    fn test_truncate_to_chars_is_character_safe() {
        let text = "äöüßéè";
        let cut = truncate_to_chars(text, 3);
        assert_eq!(cut.chars().count(), 3);
        assert!(cut.ends_with('…'));
        assert_eq!(truncate_to_chars(text, 100), text);
        assert!(truncate_to_chars(text, 0).is_empty());
    }

    #[test]
    fn test_default_max_chars_is_the_documented_two_thousand() {
        assert_eq!(DEFAULT_MAX_CHARS, 2000);
        let provider = GoalContextProvider::new(
            Arc::new(InMemoryGoalStore::new()),
            Arc::new(InMemoryPlanStore::new()),
        );
        assert_eq!(provider.max_chars(), DEFAULT_MAX_CHARS);
    }

    /// h9: die Projektion ist rein lesend und gibt Goal-/Planstand
    /// korrekt wieder; ohne nachgewiesene Session-Bindung gilt Profil-Scope.
    #[test]
    fn test_goal_mode_projection_is_read_only_and_scope_honest() {
        let goal = goal_with_open_criterion();
        let bound = SessionGoalBinding::new("session-1", true);
        let view = bound.projection(&goal);
        assert_eq!(view.session_id, "session-1");
        assert_eq!(view.scope, GoalModeScope::Session);
        assert_eq!(view.goal_id, goal.id);
        assert_eq!(view.statement, "Bridge fertigstellen");
        assert_eq!(view.status, GoalStatus::Active);
        assert_eq!(view.acceptance_criteria, vec!["alle Tests grün"]);
        assert_eq!(view.invariants, vec!["keine unsafe-Blöcke"]);
        assert_eq!(view.plan_id, goal.plan_id);
        assert_eq!(view.plan_revision, Some(RevisionId::new(1)));

        // Ohne nachgewiesene Bindung: Profil-Scope, ehrliches Degradieren.
        let unbound = SessionGoalBinding::new("session-2", false);
        let view = unbound.projection(&goal);
        assert_eq!(view.scope, GoalModeScope::Profile);
        assert_eq!(view.session_id, "session-2");
    }
}
