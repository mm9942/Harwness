//! Rückmeldung zu gelieferten Gedächtnisfakten: genutzt oder korrigiert.
//!
//! # Verantwortungsbereich
//! Der Kontext-Provider liefert Fakten in den Prompt ([`FeedbackTracker::note_delivery`]).
//! Am Turn-Ende erfährt der Tracker den Text der Nutzernachricht und der
//! Assistentenantwort und verbucht daraus getrennte Beobachtungszähler:
//! Legacy in `usage.json`, versionierte Rückmeldung in `revision_feedback.json`.
//!
//! - **genutzt**, wenn die Antwort einen gelieferten Fakt erkennbar aufgreift
//!   ([`mentions`]);
//! - **korrigiert**, wenn die Nutzernachricht eine Korrektur anzeigt
//!   ([`crate::learning::score_correction`]) und dabei einen gelieferten Fakt
//!   aufgreift.
//!
//! Die Zähler speisen nur die beobachtende Review-Diagnostik. Weder
//! Worttreffer noch fehlende Worttreffer oder Korrekturheuristiken ändern
//! die Fakten-Konfidenz automatisch.
//!
//! # Grenzen
//! Die Erkennung ist eine **Heuristik** über Stichwörter, kein Verständnis:
//! sie verlangt mehrere gemeinsame Stichwörter und lieber zu wenig als zu
//! viel. Sie schreibt nie Inhalt, nur Zähler.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};

use crate::facts::FactStore;
use harw_types::{ContentDigest, ItemId, TurnId};
use crate::revision_feedback::{Observation, RevisionFeedbackWriter};
use crate::learning::score_correction;

/// Ab diesem Korrektur-Gewicht (`score_correction`, 0–100) gilt eine
/// Nutzernachricht als Korrektur.
pub const CORRECTION_MIN_SCORE: u8 = 60;
/// Obergrenze gemerkter Sitzungen (älteste Einträge fallen heraus).
const MAX_TRACKED_SESSIONS: usize = 64;
const MAX_FACTS_PER_TURN: usize = 128;
/// Mindestlänge eines aussagekräftigen Stichworts.
const MIN_TOKEN_LEN: usize = 5;

/// Wo ein gelieferter Fakt liegt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DeliveredScope {
    /// Projekt-Fakten-Wurzel.
    Project,
    /// Globale Fakten-Wurzel.
    Global,
}

/// Ein im Prompt gelieferter Fakt (Name und Beschreibung, kein Inhalt).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeliveredFact {
    /// Wurzel des Fakts.
    pub scope: DeliveredScope,
    /// Fakt-Name.
    pub name: String,
    /// Einzeilige Beschreibung, wie sie im Prompt stand.
    pub description: String,
    /// Exact canonical fact bytes for versioned deliveries. None belongs
    /// only to the explicitly legacy diagnostic path.
    pub revision: Option<ContentDigest>,
}

const STOPWORDS: &[&str] = &[
    "nicht", "dieser", "diese", "dieses", "wurde", "werden", "immer", "sollte", "sollen", "should",
    "always", "which", "their", "there", "about", "using", "would", "could", "before", "after",
    "wenn", "damit", "dabei", "durch", "(project", "(global",
];

fn significant_tokens(text: &str) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for raw in text.split(|c: char| !c.is_alphanumeric()) {
        let token = raw.to_lowercase();
        if token.chars().count() >= MIN_TOKEN_LEN
            && !STOPWORDS.contains(&token.as_str())
            && seen.insert(token.clone())
        {
            out.push(token);
        }
    }
    out
}

/// Ob `text` den Fakt (`name`, `description`) erkennbar aufgreift: mindestens
/// zwei seiner aussagekräftigen Stichwörter und mindestens 40 % davon kommen
/// vor (bei einem einzigen Stichwort genügt es).
#[must_use]
pub fn mentions(name: &str, description: &str, text: &str) -> bool {
    let mut keywords = significant_tokens(&name.replace('-', " "));
    for token in significant_tokens(description) {
        if !keywords.contains(&token) {
            keywords.push(token);
        }
    }
    if keywords.is_empty() {
        return false;
    }
    let present: HashSet<String> = significant_tokens(text).into_iter().collect();
    let hits = keywords.iter().filter(|k| present.contains(*k)).count();
    let need = if keywords.len() == 1 {
        1
    } else {
        // 40 % aufgerundet, mindestens 2.
        (keywords.len() * 2).div_ceil(5).max(2)
    };
    hits >= need
}

#[derive(Debug, Default)]
struct SessionDeliveries {
    /// Lieferung des laufenden Turns.
    current: Vec<DeliveredFact>,
    /// Lieferung des vorherigen Turns (Ziel einer Korrektur).
    previous: Vec<DeliveredFact>,
    live: Option<LiveRound>,
    turn_facts: Vec<DeliveredFact>,
}

#[derive(Debug)]
struct LiveRound {
    turn: TurnId,
    round: ItemId,
    accepted: bool,
    selection_ready: bool,
    correction_seen: bool,
    completed_text: bool,
    closed: bool,
}

fn entry_for<'a>(
    sessions: &'a mut HashMap<String, SessionDeliveries>, session: &str,
) -> &'a mut SessionDeliveries {
    if sessions.len() >= MAX_TRACKED_SESSIONS && !sessions.contains_key(session)
        && let Some(oldest) = sessions.keys().next().cloned()
    {
        sessions.remove(&oldest);
    }
    sessions.entry(session.to_owned()).or_default()
}

/// Verbucht Rückmeldung zu gelieferten Fakten (siehe Moduldoku).
pub struct FeedbackTracker {
    project: Option<Arc<FactStore>>,
    global: Option<Arc<FactStore>>,
    project_revision: Option<RevisionFeedbackWriter>,
    global_revision: Option<RevisionFeedbackWriter>,
    revision_access: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    sessions: Mutex<HashMap<String, SessionDeliveries>>,
}

impl std::fmt::Debug for FeedbackTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FeedbackTracker").finish_non_exhaustive()
    }
}

impl FeedbackTracker {
    /// Tracker über den beiden Fakt-Speichern (jeder optional).
    #[must_use]
    pub fn new(project: Option<Arc<FactStore>>, global: Option<Arc<FactStore>>) -> Self {
        let project_revision = project.clone().and_then(RevisionFeedbackWriter::pin);
        let global_revision = global.clone().and_then(RevisionFeedbackWriter::pin);
        Self {
            project, global, project_revision, global_revision,
            revision_access: None,
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Install the trusted runtime's live write/read boundary. A matching
    /// record digest, or merely opening a local store, grants no authority.
    #[must_use]
    pub fn with_revision_access(mut self, current: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        self.revision_access = Some(Arc::new(current));
        self
    }

    /// Merkt die Lieferung des laufenden Turns; die bisherige wird zur
    /// vorherigen. Leere Lieferungen räumen den Turn ebenfalls ab.
    pub fn note_delivery(&self, session_id: &str, facts: Vec<DeliveredFact>) {
        let Ok(mut sessions) = self.sessions.lock() else {
            return;
        };
        let entry = entry_for(&mut sessions, session_id);
        // Compatibility callers do not own an active versioned round.
        if entry.live.is_none() {
            // A direct legacy contribute is not a versioned response.
            let facts = facts.into_iter().map(|mut fact| { fact.revision = None; fact }).collect();
            entry.previous = std::mem::replace(&mut entry.current, facts);
        }
    }

    /// The actual dispatch begins a fresh ephemeral round, even if the
    /// context provider is disabled, absent from the projection or revoked.
    pub fn begin_response(&self, session_id: &str, turn: &TurnId, round: &ItemId) {
        let Ok(mut sessions) = self.sessions.lock() else { return };
        let entry = entry_for(&mut sessions, session_id);
        if let Some(live) = entry.live.as_mut()
            && &live.turn == turn
        {
            // A replay of this round or of a closed turn must not reopen it.
            if live.closed || &live.round == round { return; }
            live.round = round.clone();
            live.accepted = false;
            live.selection_ready = false;
            entry.current.clear();
            return;
        }
        let prior_completed = entry.live.as_ref().is_some_and(|live| live.closed && live.completed_text);
        entry.previous = if prior_completed { std::mem::take(&mut entry.turn_facts) } else { Vec::new() };
        entry.turn_facts.clear();
        entry.current.clear();
        entry.live = Some(LiveRound {
            turn: turn.clone(), round: round.clone(), accepted: false, selection_ready: false,
            correction_seen: false, completed_text: false, closed: false,
        });
    }

    /// Accept exactly one selected, returned observation for the current
    /// turn/round. No delayed or replayed response may refill a newer round.
    /// No source truth or causal verdict follows from acceptance.
    #[must_use]
    pub fn note_response_delivery(&self, session_id: &str, turn: &TurnId, round: &ItemId,
        facts: &[DeliveredFact]) -> bool {
        {
            let Ok(mut sessions) = self.sessions.lock() else { return false };
            let Some(entry) = sessions.get_mut(session_id) else { return false };
            let Some(live) = entry.live.as_mut() else { return false };
            if &live.turn != turn || &live.round != round || live.closed || live.accepted {
                return false;
            }
            live.accepted = true;
            entry.current.clear();
        }
        // The selected facts are recorded only against their exact current
        // physical store and revision. No legacy counter is incremented.
        let accepted = self.record_revisions(facts, Observation::Delivery);
        let Ok(mut sessions) = self.sessions.lock() else { return false };
        let Some(entry) = sessions.get_mut(session_id) else { return false };
        let Some(live) = entry.live.as_ref() else { return false };
        if &live.turn != turn || &live.round != round || live.closed {
            return false;
        }
        for fact in facts.iter().filter(|fact| fact.revision.is_some_and(|revision|
            accepted.contains(&(fact.scope, fact.name.clone(), revision)))).take(MAX_FACTS_PER_TURN) {
            if !entry.current.contains(fact) {
                entry.current.push(fact.clone());
            }
            if entry.turn_facts.len() < MAX_FACTS_PER_TURN && !entry.turn_facts.contains(fact) {
                entry.turn_facts.push(fact.clone());
            }
        }
        // A syntactically accepted response is not a completed selection
        // until its exact revision writer has returned and the round is live.
        if let Some(live)=entry.live.as_mut() { live.selection_ready=true; }
        true
    }

    /// Host-only opaque source selections from the exact current accepted
    /// response. None means unavailable/stale/pending, Some(empty) means
    /// the completed response admitted no own-project revision. No fact text,
    /// global/released records, prior turns or fallback names are returned.
    pub fn delivered_project_revisions(&self,session_id:&str,turn:&TurnId,round:&ItemId)
        ->Option<Vec<(String,ContentDigest)>> {
        let access=self.revision_access.as_ref()?;
        let read=|| {
            let sessions=self.sessions.try_lock().ok()?;
            let entry=sessions.get(session_id)?;
            let live=entry.live.as_ref()?;
            if live.closed || !live.accepted || !live.selection_ready || &live.turn!=turn || &live.round!=round {
                return None;
            }
            let mut rows:Vec<_>=entry.current.iter()
                .filter(|f| f.scope==DeliveredScope::Project)
                .filter_map(|f| Some((f.name.clone(),f.revision?)))
                .take(MAX_FACTS_PER_TURN).collect();
            rows.sort();
            rows.dedup();
            Some(rows)
        };
        if !access() { return None; }
        let rows=read()?;
        if !access() || read().as_ref()!=Some(&rows) { return None; }
        Some(rows)
    }

    /// Revalidate a single selected revision without allocating or cloning
    /// the round's whole candidate set. The physical fact and feedback
    /// read must still revalidate their own exact revisions independently.
    pub fn delivered_project_revision_current(&self,session_id:&str,turn:&TurnId,round:&ItemId,
        name:&str,revision:ContentDigest)->bool {
        let Some(access)=self.revision_access.as_ref() else { return false; };
        let read=|| {
            let Ok(sessions)=self.sessions.try_lock() else { return false; };
            let Some(entry)=sessions.get(session_id) else { return false; };
            let Some(live)=entry.live.as_ref() else { return false; };
            !live.closed && live.accepted && live.selection_ready && &live.turn==turn && &live.round==round
                && entry.current.iter().any(|f| f.scope==DeliveredScope::Project
                    && f.name.as_str()==name && f.revision==Some(revision))
        };
        access() && read() && access() && read()
    }

    /// On a terminal turn, clear current co-occurrence targets. Only a
    /// complete answer anchor may become the next turn's correction target.
    pub fn finish_turn(&self, session_id: &str) {
        let Ok(mut sessions) = self.sessions.lock() else { return };
        let Some(entry) = sessions.get_mut(session_id) else { return };
        let Some(live) = entry.live.as_mut() else { return };
        live.closed = true;
        entry.current.clear();
        if !live.completed_text {
            entry.turn_facts.clear();
        }
    }

    /// Vergisst eine beendete Sitzung.
    pub fn forget_session(&self, session_id: &str) {
        if let Ok(mut sessions) = self.sessions.lock() {
            sessions.remove(session_id);
        }
    }

    /// Verbucht `used` für gelieferte Fakten, die `answer` aufgreift.
    pub fn on_assistant_message(&self, session_id: &str, answer: &str) {
        let targets = {
            let Ok(mut sessions) = self.sessions.lock() else { return };
            let Some(entry) = sessions.get_mut(session_id) else { return };
            if let Some(live) = entry.live.as_mut() {
                if live.closed || live.completed_text { return; }
                live.completed_text = true;
                // A final answer can mention facts from earlier rounds of
                // this same turn. It says nothing about an unrelated turn.
                Self::matching_pool(&entry.turn_facts, answer, true)
            } else {
                Self::matching_pool(&entry.current, answer, false)
            }
        };
        self.apply(&targets, Observation::Mention, |store, names| store.record_used(names));
    }

    /// Verbucht das Ergebnis eines Werkzeugaufrufs für die Fakten, die im
    /// aktuellen Modellrunde angeboten wurden (zeitliche Koinzidenz,
    /// keine Kausalitätsaussage).
    pub fn on_tool_outcome(&self, session_id: &str, is_error: bool) {
        let targets = {
            let Ok(sessions) = self.sessions.lock() else {
                return;
            };
            sessions
                .get(session_id)
                .map(|entry| entry.current.clone())
                .unwrap_or_default()
        };
        self.apply(&targets, Observation::ToolResult { is_error }, |store, names| {
            store.record_outcome(names, is_error)
        });
    }

    /// Korrekturhinweise im aktuellen Benutzertext gelten für den vorigen
    /// vollständig beobachteten Turn. Die unversionierte Alt-API behält
    /// ihre bisherige Zwei-Lieferungen-Heuristik.
    pub fn on_user_message(&self, session_id: &str, message: &str) {
        if score_correction(message) < CORRECTION_MIN_SCORE {
            return;
        }
        let targets = {
            let Ok(mut sessions) = self.sessions.lock() else { return };
            let Some(entry) = sessions.get_mut(session_id) else { return };
            if let Some(live) = entry.live.as_mut() {
                if live.closed || live.correction_seen { return; }
                live.correction_seen = true;
                // The user message preceded the current turn's deliveries.
                // It cannot logically correct a fact first selected later.
                Self::matching_pool(&entry.previous, message, true)
            } else {
                let mut pool = entry.current.clone();
                pool.extend(entry.previous.iter().cloned());
                Self::matching_pool(&pool, message, false)
            }
        };
        self.apply(&targets, Observation::CorrectionHint, |store, names| store.record_corrected(names));
    }

    fn matching_pool(pool: &[DeliveredFact], text: &str, strict: bool) -> Vec<DeliveredFact> {
        let mut seen = HashSet::new();
        pool.iter()
            // If one name changed description across this turn, do not
            // guess which version the text mentioned.
            .filter(|fact| !strict || !pool.iter().any(|other|
                other.scope == fact.scope && other.name == fact.name
                    && (other.description != fact.description || other.revision != fact.revision)))
            .filter(|fact| mentions(&fact.name, &fact.description, text))
            .filter(|fact| seen.insert((fact.scope, fact.name.clone())))
            .cloned()
            .collect()
    }

    fn record_revisions(&self, facts: &[DeliveredFact], observation: Observation)
        -> HashSet<(DeliveredScope, String, ContentDigest)>
    {
        let mut accepted = HashSet::new();
        let Some(current) = &self.revision_access else { return accepted };
        for (scope, writer) in [(DeliveredScope::Project, &self.project_revision),
            (DeliveredScope::Global, &self.global_revision)]
        {
            let Some(writer) = writer else { continue };
            let selected: Vec<_> = facts.iter().filter(|fact| fact.scope == scope)
                .filter_map(|fact| Some((fact.name.as_str(), fact.revision?)))
                .take(MAX_FACTS_PER_TURN).collect();
            match writer.record(&selected, observation, || current()) {
                Ok(rows) => accepted.extend(rows.into_iter().map(|(name, revision)| (scope, name, revision))),
                Err(_) => tracing::warn!("memory.feedback.revision_observation_unavailable"),
            }
        }
        accepted
    }

    fn apply(
        &self,
        facts: &[DeliveredFact],
        observation: Observation,
        record: impl Fn(&FactStore, &[&str]) -> crate::error::MemoryResult<()>,
    ) {
        // Never reinterpret a refused typed observation as a legacy name update.
        let _ = self.record_revisions(facts, observation);
        for (scope, store) in [
            (DeliveredScope::Project, &self.project),
            (DeliveredScope::Global, &self.global),
        ] {
            let Some(store) = store else { continue };
            let names: Vec<&str> = facts
                .iter()
                .filter(|fact| fact.scope == scope && fact.revision.is_none())
                .map(|fact| fact.name.as_str())
                .collect();
            if names.is_empty() {
                continue;
            }
            if let Err(error) = record(store, &names) {
                tracing::warn!(error = %error, "memory.feedback.record_failed");
            }
        }
    }
}

/// Heuristischer Diagnosebericht über die Rückmeldung eines Fakten-Speichers
/// (`harw doctor`, `/memory stats`). Nur Zähler und Namen, kein Inhalt.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct FeedbackReport {
    /// Fakten mit mindestens einer Lieferung.
    pub facts: usize,
    /// Summe der Lieferungen.
    pub delivered: u64,
    /// Summe der genutzten Lieferungen.
    pub used: u64,
    /// Summe der Korrekturen.
    pub corrected: u64,
    /// Fakten, die oft geliefert und nie genutzt wurden (unverifizierte Review-Kandidaten).
    pub useless: Vec<String>,
    /// Werkzeugaufrufe nach Lieferung: erfolgreich.
    pub outcome_ok: u64,
    /// Werkzeugaufrufe nach Lieferung: fehlgeschlagen.
    pub outcome_err: u64,
    /// Separate counts for currently recallable exact fact revisions.
    pub revision_facts: usize,
    pub revision_delivered: u64,
    pub revision_mentions: u64,
    pub revision_correction_hints: u64,
    pub revision_tool_ok: u64,
    pub revision_tool_errors: u64,
    pub revision_without_mentions: usize,
    /// A failed or partial current-revision read is not an empty observation set.
    pub revision_unavailable: bool,
    pub revision_totals_overflow: bool,
    pub revision_source_present: bool,
    pub revision_coverage: Option<crate::revision_feedback::RevisionCoverage>,
}

impl FeedbackReport {
    /// Heuristische Erwähnungsquote `used / delivered` (`None` ohne Lieferung).
    #[must_use]
    pub fn precision(&self) -> Option<f64> {
        crate::facts::Feedback {
            delivered: self.delivered,
            used: self.used,
            corrected: self.corrected,
        }
        .precision()
    }

    /// Einzeilige Zusammenfassung für Doctor und `/memory stats`.
    #[must_use]
    pub fn summary(&self) -> String {
        let precision = self
            .precision()
            .map_or_else(|| "n/a".to_owned(), |p| format!("{:.0}%", p * 100.0));
        let current = match &self.revision_coverage {
            None => "revisionsgebundene Rückmeldung nicht lesbar".to_owned(),
            Some(_) if !self.revision_source_present => "keine revisionsgebundene Quelle".to_owned(),
            Some(c) if self.revision_totals_overflow => format!(
                "{} von {} gespeicherten Revisionszeilen aktuell; Zählersumme nicht darstellbar",
                c.current_rows, c.historical_rows),
            Some(c) => format!(
                "{} von {} gespeicherten Revisionszeilen aktuell ({} ersetzt, {} fehlend, {} nicht abrufbar, {} unbekannt, {} neue Revisionen unbeobachtet): {} beobachtete Lieferungen, {} Erwähnungen, {} Korrekturhinweise, {} ohne Treffer, {} Tool-OK / {} Fehler",
                c.current_rows, c.historical_rows, c.superseded_rows, c.missing_rows,
                c.not_recallable_rows, c.unavailable_rows, c.unobserved_current_names,
                self.revision_delivered, self.revision_mentions, self.revision_correction_hints,
                self.revision_without_mentions, self.revision_tool_ok, self.revision_tool_errors),
        };
        format!(
            "Legacy (nur Name): {} Fakten, Erwähnungsquote {precision} ({}/{}), {} Korrekturhinweise, {} ohne Treffer, {} Tool-OK / {} Fehler; {current} (keine Kausalitätsaussage)",
            self.facts, self.used, self.delivered, self.corrected, self.useless.len(),
            self.outcome_ok, self.outcome_err
        )
    }
}

/// Baut den heuristischen Diagnosebericht eines Fakten-Speichers.
#[must_use]
pub fn report(store: &FactStore) -> FeedbackReport {
    let mut report = FeedbackReport::default();
    for (name, feedback) in store.feedback_all() {
        if feedback.delivered == 0 {
            continue;
        }
        report.facts += 1;
        report.delivered += feedback.delivered;
        report.used += feedback.used;
        report.corrected += feedback.corrected;
        if feedback.delivered >= crate::facts::FEEDBACK_MIN_DELIVERIES && feedback.used == 0 {
            report.useless.push(name);
        }
    }
    for (_, ok, err) in store.outcomes_all() {
        report.outcome_ok += ok;
        report.outcome_err += err;
    }
    match crate::revision_feedback::observe(store) {
        Ok(snapshot) => {
            report.revision_source_present = snapshot.file_revision.is_some();
            report.revision_unavailable = snapshot.coverage.unavailable_rows != 0;
            report.revision_coverage = Some(snapshot.coverage);
            for record in snapshot.records {
                let row = record.feedback;
                report.revision_facts += 1;
                for (total, add) in [
                    (&mut report.revision_delivered, row.delivered),
                    (&mut report.revision_mentions, row.mentions),
                    (&mut report.revision_correction_hints, row.correction_hints),
                    (&mut report.revision_tool_ok, row.tool_ok),
                    (&mut report.revision_tool_errors, row.tool_errors),
                ] {
                    if let Some(sum) = total.checked_add(add) { *total = sum; }
                    else { report.revision_totals_overflow = true; }
                }
                if row.delivered >= crate::facts::FEEDBACK_MIN_DELIVERIES && row.mentions == 0 {
                    report.revision_without_mentions += 1;
                }
            }
        }
        Err(_) => report.revision_unavailable = true,
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{Fact, FactScope};
    use crate::test_support::{TestError, TestResult, ctx};
    use time::OffsetDateTime;

    fn delivered(name: &str, description: &str) -> DeliveredFact {
        DeliveredFact {
            scope: DeliveredScope::Project,
            name: name.to_owned(),
            description: description.to_owned(),
            revision: None,
        }
    }

    #[test]
    fn an_answer_that_applies_the_fact_is_a_mention_and_an_unrelated_one_is_not() {
        let desc = "Tests mit cargo nextest ausführen statt mit cargo test";
        assert!(mentions(
            "prefer-nextest",
            desc,
            "Ich führe die Tests mit cargo nextest aus, wie üblich."
        ));
        assert!(!mentions(
            "prefer-nextest",
            desc,
            "Die Datei wurde umbenannt und der Import angepasst."
        ));
        // One shared word is not enough for a multi-word fact.
        assert!(!mentions("prefer-nextest", desc, "Tests laufen gleich."));
    }

    #[test]
    fn short_facts_with_one_keyword_need_only_that_keyword() {
        assert!(mentions("uses-bazel", "bazel", "wir bauen mit Bazel"));
        assert!(!mentions("uses-bazel", "bazel", "wir bauen mit cargo"));
        assert!(
            !mentions("a", "b", "irgendein Text"),
            "no keywords, no match"
        );
    }

    fn store_with(tag: &str, name: &str) -> TestResult<(Arc<FactStore>, std::path::PathBuf)> {
        let root =
            std::env::temp_dir().join(format!("harw-feedback-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        let now = OffsetDateTime::now_utc();
        let fact = Fact {
            name: name.to_owned(),
            description: "Tests mit cargo nextest ausführen".to_owned(),
            fact_type: crate::facts::FactType::Preference,
            scope: FactScope::Project,
            created: now,
            updated: now,
            confidence: 0.8,
            sources: Vec::new(),
            tags: Vec::new(),
            body: "x".to_owned(),
        };
        store.write(&fact).map_err(ctx("write"))?;
        Ok((Arc::new(store), root))
    }

    #[test]
    fn used_and_corrected_are_recorded_for_the_delivered_facts_only() -> TestResult {
        let (store, root) = store_with("used", "prefer-nextest")?;
        let tracker = FeedbackTracker::new(Some(Arc::clone(&store)), None);
        let fact = delivered("prefer-nextest", "Tests mit cargo nextest ausführen");
        tracker.note_delivery("s1", vec![fact]);

        tracker.on_assistant_message("s1", "Ich starte die Tests mit cargo nextest.");
        tracker.on_assistant_message("s1", "Völlig anderer Text über Dateien.");
        tracker.on_user_message("s1", "Das ist falsch, nutze nicht cargo nextest dafür!");
        tracker.on_user_message("s1", "Danke, passt cargo nextest gut.");
        let feedback = store
            .feedback("prefer-nextest")
            .ok_or(TestError::Missing("feedback"))?;
        assert_eq!(feedback.used, 1, "one answer applied the fact");
        assert_eq!(feedback.corrected, 1, "only the correction counts");

        // An unknown session records nothing.
        tracker.on_assistant_message("other", "cargo nextest");
        assert_eq!(store.feedback("prefer-nextest").map(|f| f.used), Some(1));
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn a_correction_also_reaches_the_previous_turns_delivery() -> TestResult {
        let (store, root) = store_with("previous", "prefer-nextest")?;
        let tracker = FeedbackTracker::new(Some(Arc::clone(&store)), None);
        tracker.note_delivery(
            "s1",
            vec![delivered(
                "prefer-nextest",
                "Tests mit cargo nextest ausführen",
            )],
        );
        // Next turn delivers nothing, then the user corrects the earlier answer.
        tracker.note_delivery("s1", Vec::new());
        tracker.on_user_message("s1", "Das ist falsch, nutze nicht cargo nextest dafür!");
        assert_eq!(
            store.feedback("prefer-nextest").map(|f| f.corrected),
            Some(1)
        );
        tracker.forget_session("s1");
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn the_report_sums_feedback_and_lists_useless_facts() -> TestResult {
        let (store, root) = store_with("report", "prefer-nextest")?;
        for _ in 0..crate::facts::FEEDBACK_MIN_DELIVERIES {
            store
                .record_usage(&["prefer-nextest"])
                .map_err(ctx("usage"))?;
        }
        let report = report(&store);
        assert_eq!((report.facts, report.useless.len()), (1, 1));
        assert_eq!(report.precision(), Some(0.0));
        assert!(report.summary().contains("0%"));
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn tool_outcomes_after_a_delivery_are_counted_for_the_current_turn() -> TestResult {
        let (store, root) = store_with("outcome", "prefer-nextest")?;
        let tracker = FeedbackTracker::new(Some(Arc::clone(&store)), None);
        tracker.note_delivery(
            "s1",
            vec![delivered(
                "prefer-nextest",
                "Tests mit cargo nextest ausführen",
            )],
        );
        tracker.on_tool_outcome("s1", false);
        tracker.on_tool_outcome("s1", true);
        tracker.on_tool_outcome("other", true);
        assert_eq!(
            store.outcomes_all(),
            vec![("prefer-nextest".to_owned(), 1, 1)]
        );
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn response_selection_distinguishes_completed_empty_from_pending_and_revoked() {
        use std::sync::atomic::{AtomicBool,Ordering};
        let allowed=Arc::new(AtomicBool::new(true));
        let current=Arc::clone(&allowed);
        let tracker=FeedbackTracker::new(None,None).with_revision_access(move ||current.load(Ordering::Acquire));
        let turn=TurnId::new();let round=ItemId::new();
        tracker.begin_response("s",&turn,&round);
        assert!(tracker.delivered_project_revisions("s",&turn,&round).is_none());
        assert!(tracker.note_response_delivery("s",&turn,&round,&[]));
        assert_eq!(tracker.delivered_project_revisions("s",&turn,&round),Some(vec![]));
        allowed.store(false,Ordering::Release);
        assert!(tracker.delivered_project_revisions("s",&turn,&round).is_none());
    }

    #[test]
    fn versioned_rounds_separate_current_outcomes_previous_corrections_and_late_results() -> TestResult {
        let (store, root) = store_with("rounds", "prefer-nextest")?;
        let terms = crate::facts::FactTerms { sensitivity: crate::facts::Sensitivity::Normal, valid_until: None };
        let mut fact = store.read("prefer-nextest").map_err(ctx("read"))?
            .ok_or(TestError::Missing("first fact"))?;
        store.write_with_terms(&fact, terms).map_err(ctx("normal first"))?;
        fact.name = "prefer-bazel".into();
        fact.description = "Builds mit bazel durchführen".into();
        store.write_with_terms(&fact, terms).map_err(ctx("normal second"))?;
        let tracker = FeedbackTracker::new(Some(Arc::clone(&store)), None).with_revision_access(|| true);
        let mut a = delivered("prefer-nextest", "Tests mit cargo nextest ausführen");
        let mut b = delivered("prefer-bazel", "Builds mit bazel durchführen");
        for (fact, revision) in store.auto_recall_facts(FactScope::Project).map_err(ctx("fixtures"))? {
            if fact.name == a.name { a.revision = Some(revision); }
            if fact.name == b.name { b.revision = Some(revision); }
        }
        let read_a = || crate::revision_feedback::history(&store).map_err(ctx("history"))?
            .into_iter().find(|row| row.name == "prefer-nextest").ok_or(TestError::Missing("revision"));
        let turn = TurnId::new();
        let first = ItemId::new();
        let second = ItemId::new();
        tracker.begin_response("s", &turn, &first);
        assert!(tracker.delivered_project_revisions("s",&turn,&first).is_none());
        assert!(tracker.note_response_delivery("s", &turn, &first, &[a.clone()]));
        assert_eq!(tracker.delivered_project_revisions("s",&turn,&first),
            Some(vec![(a.name.clone(),a.revision.unwrap())]));
        assert!(tracker.delivered_project_revision_current("s",&turn,&first,&a.name,a.revision.unwrap()));
        assert!(!tracker.delivered_project_revision_current("s",&turn,&first,&a.name,b.revision.unwrap()));
        assert!(!tracker.note_response_delivery("s", &turn, &first, &[a.clone()]));
        tracker.on_tool_outcome("s", false);
        assert_eq!((read_a()?.tool_ok, read_a()?.tool_errors), (1, 0));
        // The following dispatch omitted all facts. No co-occurrence credit
        // survives the round boundary, even when the previous delivery was valid.
        tracker.begin_response("s", &turn, &second);
        assert!(tracker.delivered_project_revisions("s",&turn,&first).is_none());
        assert!(tracker.delivered_project_revisions("s",&turn,&second).is_none());
        assert!(!tracker.delivered_project_revision_current("s",&turn,&first,&a.name,a.revision.unwrap()));
        tracker.on_tool_outcome("s", true);
        assert!(!tracker.note_response_delivery("s", &turn, &first, &[a.clone()]));
        assert!(tracker.note_response_delivery("s", &turn, &second, &[b.clone()]));
        assert_eq!(tracker.delivered_project_revisions("s",&turn,&second),
            Some(vec![(b.name.clone(),b.revision.unwrap())]));
        tracker.on_user_message("s", "Das ist falsch, nutze nicht cargo nextest dafür!");
        assert_eq!(read_a()?.correction_hints, 0);
        tracker.on_assistant_message("s", "Ich starte die Tests mit cargo nextest.");
        assert_eq!(read_a()?.mentions, 1);
        tracker.finish_turn("s");
        tracker.on_tool_outcome("s", true);
        assert_eq!((read_a()?.tool_ok, read_a()?.tool_errors), (1, 0));
        assert!(!tracker.note_response_delivery("s", &turn, &second, &[a.clone()]));
        assert!(tracker.delivered_project_revisions("s",&turn,&second).is_none());

        let next = TurnId::new();
        let round = ItemId::new();
        tracker.begin_response("s", &next, &round);
        assert!(tracker.note_response_delivery("s", &next, &round, &[b]));
        // Prior completed turn, not the current model selection. Duplicate
        // notifications cannot increase the correction count twice.
        for _ in 0..2 {
            tracker.on_user_message("s", "Das ist falsch, nutze nicht cargo nextest dafür!");
        }
        assert_eq!(read_a()?.correction_hints, 1);
        tracker.finish_turn("s"); // no complete answer: do not promote inputs
        tracker.begin_response("s", &TurnId::new(), &ItemId::new());
        tracker.on_user_message("s", "Das ist falsch, nutze nicht cargo nextest dafür!");
        assert_eq!(read_a()?.correction_hints, 1);
        tracker.forget_session("s");
        assert!(!tracker.note_response_delivery("s", &next, &round, &[a]));
        assert!(store.feedback_all().is_empty(), "versioned path never writes name-only feedback");
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn the_session_map_stays_bounded() {
        let tracker = FeedbackTracker::new(None, None);
        for n in 0..(MAX_TRACKED_SESSIONS * 2) {
            tracker.note_delivery(&format!("s{n}"), Vec::new());
        }
        let len = tracker.sessions.lock().map(|s| s.len()).unwrap_or(0);
        assert!(len <= MAX_TRACKED_SESSIONS, "got {len}");
    }
}
