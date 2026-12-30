//! Review-Zyklus über beobachtete Faktenlieferungen.
//!
//! Wortübereinstimmungen in Antworten, erkannte Korrekturformulierungen
//! und zeitlich folgende Werkzeugresultate sind Hinweise zur Prüfung, keine
//! unabhängigen Belege für Wahrheit, Wirkung oder Kausalität. Die früher
//! aus diesen Zählern erzeugten Confirmed/Refuted-Einträge bleiben in der
//! Historie, dürfen aber nicht als verifizierte Outcomes zurückgegeben werden.
//! Offene Prüfungen ohne unabhängigen Nachweis schließen nur Inconclusive.
//! Dieser Zyklus verändert keine gespeicherte Fakten-Konfidenz.

use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use crate::facts::FactStore;
use crate::outcome_tracker::{OutcomeTracker, PendingOutcomeCheck, VerdictStats};

/// Dateiname des Tracker-Zustands in der Fakten-Wurzel.
pub const OUTCOMES_FILE: &str = "outcomes.json";
/// Beobachtungsfenster bis zur automatischen Auflösung (Tage).
pub const OUTCOME_WINDOW_DAYS: i64 = 14;
/// Historische Heuristik-Schwelle; keine Bestätigung.
pub const CONFIRM_MIN_USED: u64 = 2;
/// Historischer Konfidenzschritt; wird nicht mehr automatisch angewandt.
pub const CONFIDENCE_STEP: f32 = 0.05;
/// Historische Obergrenze; keine autorisierte Evidenz-Regel.
pub const CONFIDENCE_CEILING: f32 = 0.95;
/// So lange bleiben aufgelöste Reports in der History (Tage).
const HISTORY_MAX_AGE_DAYS: i64 = 90;

/// Zähler eines Zyklus.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct OutcomeCycleReport {
    /// Neu vorgemerkte Prüfungen.
    pub tracked: usize,
    /// Verifizierte Bestätigungen; dieser beobachtende Zyklus liefert keine.
    pub confirmed: usize,
    /// Verifizierte Widerlegungen; dieser beobachtende Zyklus liefert keine.
    pub refuted: usize,
    /// Per Fristablauf ohne klares Ergebnis geschlossen.
    pub inconclusive: usize,
}

fn state_path(memories_root: &Path) -> PathBuf {
    memories_root.join(OUTCOMES_FILE)
}

fn load(memories_root: &Path) -> OutcomeTracker {
    std::fs::read(state_path(memories_root))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn save(memories_root: &Path, tracker: &OutcomeTracker) {
    let Ok(bytes) = serde_json::to_vec(tracker) else {
        return;
    };
    if let Err(error) = harw_fsutil::write_atomic(
        &state_path(memories_root), &bytes, harw_fsutil::AtomicWriteOptions::private(),
    ) {
        tracing::warn!(%error, "memory.outcomes.save_failed");
    }
}

/// Führt einen beobachtenden Zyklus aus (best-effort). Nur der lokale
/// Review-Zustand wird geschrieben, nicht die Fakten selbst.
pub fn run_outcome_cycle(
    store: &FactStore,
    memories_root: &Path,
    now: OffsetDateTime,
) -> OutcomeCycleReport {
    let mut report = OutcomeCycleReport::default();
    let mut tracker = load(memories_root);
    let feedback = store.feedback_all();

    // 1. Neu gelieferte Fakten vormerken (nicht, wenn schon vorgemerkt oder
    //    in der History).
    for (name, fb) in &feedback {
        if fb.delivered == 0
            || tracker.pending.contains_key(name)
            || tracker.history.iter().any(|r| &r.signal_id == name)
        {
            continue;
        }
        tracker.track(PendingOutcomeCheck {
            signal_id: name.clone(),
            context: "beobachtete Lieferung; unabhängige Prüfung offen".to_owned(),
            applied_at: now,
            deadline: now + time::Duration::days(OUTCOME_WINDOW_DAYS),
        });
        report.tracked += 1;
    }

    // 2. Kein Confirmed/Refuted aus Name, Worttreffern oder Häufigkeit.
    // Es gibt hier weder einen ausgewählten Beleg noch dessen Revision und
    // unabhängige aktuelle Prüfung. Behauptung und Beobachtung bleiben getrennt.

    // 3. Überfälliges ohne Ergebnis schließen, Altes aus der History werfen.
    report.inconclusive = tracker.auto_close_overdue(now, "Frist ohne eindeutige Rückmeldung");
    tracker.prune_history(now, HISTORY_MAX_AGE_DAYS);
    save(memories_root, &tracker);
    report
}

/// Die unveränderten historischen Heuristik-Verdikte zur Diagnose.
/// Nicht als Beleg, Training-Label oder Konfidenz zu verwenden.
#[must_use]
pub fn legacy_heuristic_verdict_stats(memories_root: &Path) -> VerdictStats {
    load(memories_root).verdict_stats()
}

/// Keine Bestätigung/Widerlegung ist aus der name-basierten Historie
/// verifizierbar. Geschlossene Altfälle gelten epistemisch als unbestimmt;
/// die ursprünglichen Einträge bleiben unverändert in der Roh-Historie.
#[must_use]
pub fn verdict_stats(memories_root: &Path) -> VerdictStats {
    let old = legacy_heuristic_verdict_stats(memories_root);
    VerdictStats {
        confirmed: 0,
        refuted: 0,
        inconclusive: old.inconclusive.saturating_add(old.confirmed).saturating_add(old.refuted),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{Fact, FactScope, FactType};
    use crate::test_support::{TestResult, ctx};

    fn store(tag: &str) -> TestResult<(FactStore, PathBuf)> {
        let root = std::env::temp_dir().join(format!("harw-outcomes-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let store = FactStore::open(&root, FactScope::Project).map_err(ctx("open"))?;
        let now = OffsetDateTime::now_utc();
        for name in ["good-fact", "bad-fact", "quiet-fact"] {
            store
                .write(&Fact {
                    name: name.to_owned(),
                    description: format!("Beschreibung {name}"),
                    fact_type: FactType::Preference,
                    scope: FactScope::Project,
                    created: now,
                    updated: now,
                    confidence: 0.6,
                    sources: Vec::new(),
                    tags: Vec::new(),
                    body: "x".to_owned(),
                })
                .map_err(ctx("write"))?;
        }
        Ok((store, root))
    }

    #[test]
    fn feedback_does_not_resolve_truth_or_change_confidence() -> TestResult {
        let (store, root) = store("cycle")?;
        let now = OffsetDateTime::now_utc();
        for name in ["good-fact", "bad-fact", "quiet-fact"] {
            store.record_usage(&[name]).map_err(ctx("usage"))?;
        }
        // First cycle only tracks.
        let first = run_outcome_cycle(&store, &root, now);
        assert_eq!(first.tracked, 3);
        assert_eq!((first.confirmed, first.refuted), (0, 0));

        store
            .record_used(&["good-fact", "good-fact"])
            .map_err(ctx("used"))?;
        store.record_used(&["good-fact"]).map_err(ctx("used"))?;
        store
            .record_corrected(&["bad-fact"])
            .map_err(ctx("corrected"))?;
        let snapshots = ["good-fact", "bad-fact", "quiet-fact"].map(|name|
            std::fs::read(root.join("facts").join(format!("{name}.md"))));
        let second = run_outcome_cycle(&store, &root, now);
        assert_eq!(
            (second.confirmed, second.refuted, second.tracked),
            (0, 0, 0)
        );
        let good = store
            .read("good-fact")
            .map_err(ctx("read"))?
            .map(|f| f.confidence);
        assert!(good.is_some_and(|c| (c - 0.6).abs() < 0.001), "{good:?}");
        for (name, before) in ["good-fact", "bad-fact", "quiet-fact"].into_iter().zip(snapshots) {
            assert_eq!(std::fs::read(root.join("facts").join(format!("{name}.md")))
                .map_err(ctx("read fact after review"))?, before.map_err(ctx("read original fact"))?);
        }

        // All three remain unconfirmed until the review window expires.
        let later = now + time::Duration::days(OUTCOME_WINDOW_DAYS + 1);
        let third = run_outcome_cycle(&store, &root, later);
        assert_eq!(third.inconclusive, 3);
        let stats = verdict_stats(&root);
        assert_eq!(
            (stats.confirmed, stats.refuted, stats.inconclusive),
            (0, 0, 3)
        );
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn old_heuristic_verdicts_are_not_verified_outcomes() -> TestResult {
        use crate::epistemic::OutcomeVerdict;
        use crate::outcome_tracker::OutcomeReport;
        let (_store, root) = store("legacy")?;
        let now = OffsetDateTime::now_utc();
        let mut tracker = OutcomeTracker::default();
        for (signal, verdict) in [
            ("good-fact", OutcomeVerdict::Confirmed), ("bad-fact", OutcomeVerdict::Refuted),
        ] {
            tracker.history.push(OutcomeReport {
                signal_id: signal.to_owned(), verdict, note: None, reported_at: now,
            });
        }
        save(&root, &tracker);
        assert_eq!(legacy_heuristic_verdict_stats(&root),
            VerdictStats { confirmed: 1, refuted: 1, inconclusive: 0 });
        assert_eq!(verdict_stats(&root),
            VerdictStats { confirmed: 0, refuted: 0, inconclusive: 2 });
        assert_eq!(load(&root).history, tracker.history);
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }

    #[test]
    fn an_existing_review_is_not_tracked_again_and_a_corrupt_state_file_starts_empty() -> TestResult {
        let (store, root) = store("again")?;
        let now = OffsetDateTime::now_utc();
        store.record_usage(&["good-fact"]).map_err(ctx("usage"))?;
        store
            .record_used(&["good-fact", "good-fact"])
            .map_err(ctx("used"))?;
        let _ = run_outcome_cycle(&store, &root, now);
        let again = run_outcome_cycle(&store, &root, now);
        assert_eq!(again.tracked, 0, "still pending");
        std::fs::write(state_path(&root), b"not json").map_err(ctx("corrupt"))?;
        let recovered = run_outcome_cycle(&store, &root, now);
        assert_eq!(recovered.tracked, 1, "starts empty instead of failing");
        let _ = std::fs::remove_dir_all(&root);
        Ok(())
    }
}
