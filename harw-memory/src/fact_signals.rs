//! Name-based memory feedback contrasts, not epistemic contradictions.
//!
//! Keyword mentions, correction heuristics and their counts are distinct
//! information signals. Opposite tendencies in one topic may prioritize a
//! later review; neither fact is proved, disproved, or independently linked
//! to an outcome. No EpistemicSignal or OutcomeVerdict is constructed.

use std::{collections::{BTreeMap, HashMap}, path::Path};
use time::OffsetDateTime;
use crate::consolidation::Conflict;
use crate::error::{MemoryError, MemoryResult};
use crate::facts::{Fact, FactStore, Feedback};

/// A bounded local diagnostic snapshot, separate from _conflicts.json.
pub const FEEDBACK_REVIEW_FILE: &str = "_feedback_review.json";
const MAX_REVIEW_HINTS: usize = 256;
const MIN_TOPIC_LEN: usize = 4;

fn topic_key(fact: &Fact) -> String {
    let word = fact
        .name
        .split(|c: char| !c.is_alphanumeric())
        .find(|w| w.chars().count() >= MIN_TOPIC_LEN)
        .unwrap_or(&fact.name)
        .to_lowercase();
    format!("{:?}/{}/{word}", fact.scope, fact.fact_type)
}

/// Descriptive name-based counts, never a proof or a training verdict.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct FeedbackContrast {
    pub left: String,
    pub right: String,
    pub left_delivered: u64,
    pub left_mentions: u64,
    pub left_corrections: u64,
    pub right_delivered: u64,
    pub right_mentions: u64,
    pub right_corrections: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tendency { MentionHeavy, CorrectionHeavy }

fn tendency(feedback: &Feedback) -> Option<Tendency> {
    if feedback.delivered == 0 { return None; }
    if feedback.corrected > feedback.used {
        Some(Tendency::CorrectionHeavy)
    } else if feedback.used > feedback.corrected {
        Some(Tendency::MentionHeavy)
    } else {
        None
    }
}

/// Same-scope and same-topic contrasts, capped and ambiguity-safe. Fact
/// names are legacy keys, not independent source or current revision proofs.
#[must_use]
pub fn review_hints_from_feedback(facts: &[Fact], feedback: &[(String, Feedback)]) -> Vec<FeedbackContrast> {
    let mut by_name = HashMap::new();
    for (name, counts) in feedback {
        by_name.entry(name.as_str()).and_modify(|slot| *slot = None).or_insert(Some(counts));
    }
    let mut groups = BTreeMap::<String, Vec<(&Fact, &Feedback, Tendency)>>::new();
    for fact in facts {
        let Some(counts) = by_name.get(fact.name.as_str()).copied().flatten() else { continue };
        let Some(tendency) = tendency(counts) else { continue };
        groups.entry(topic_key(fact)).or_default().push((fact, counts, tendency));
    }
    let mut hints = Vec::new();
    for rows in groups.values() {
        let corrections: Vec<_> = rows.iter()
            .filter(|(_, _, direction)| *direction == Tendency::CorrectionHeavy).collect();
        if corrections.is_empty() { continue; }
        for (left, a, _) in rows.iter().filter(|(_, _, direction)| *direction == Tendency::MentionHeavy) {
            for (right, b, _) in &corrections {
                if left.name == right.name { continue; }
                hints.push(FeedbackContrast {
                    left: left.name.clone(), right: right.name.clone(),
                    left_delivered: a.delivered, left_mentions: a.used, left_corrections: a.corrected,
                    right_delivered: b.delivered, right_mentions: b.used, right_corrections: b.corrected,
                });
                if hints.len() == MAX_REVIEW_HINTS { return hints; }
            }
        }
    }
    hints
}

/// Legacy view for callers displaying review hints as pairs. The
/// consolidation writer no longer feeds this into the contradiction store.
#[must_use]
pub fn conflicts_from_feedback(facts: &[Fact], feedback: &[(String, Feedback)]) -> Vec<Conflict> {
    review_hints_from_feedback(facts, feedback).into_iter().map(|hint| Conflict {
        left: hint.left,
        right: hint.right,
        note: "Heuristischer Prüfhinweis: unterschiedliche Erwähnungs-/Korrekturzähler zum selben Thema; kein belegter Widerspruch".to_owned(),
    }).collect()
}

/// Replace the local, explicitly unverified diagnostic snapshot. No
/// descriptions or bodies, no EpistemicSignal IDs and no historic evidence
/// deletion. Empty snapshots clear old candidates without inventing a verdict.
pub(crate) fn write_feedback_review(store: &FactStore, memories_root: &Path,
    now: OffsetDateTime) -> MemoryResult<()> {
    let facts = store.list()?;
    let hints = review_hints_from_feedback(&facts, &store.feedback_all());
    let path = memories_root.join("facts").join(FEEDBACK_REVIEW_FILE);
    if hints.is_empty() && matches!(std::fs::symlink_metadata(&path),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound)
    {
        return Ok(());
    }
    let bytes = serde_json::to_vec_pretty(&serde_json::json!({
        "schema": "harw.memory.feedback-review/v1",
        "classification": "name_based_unverified",
        "observed_unix_seconds": now.unix_timestamp(),
        "possibly_truncated": hints.len() == MAX_REVIEW_HINTS,
        "hints": hints,
    })).map_err(|source| MemoryError::Serde {
        context: "memory feedback review", source,
    })?;
    harw_fsutil::write_atomic(&path, &bytes, harw_fsutil::AtomicWriteOptions::private())
        .map_err(|source| MemoryError::Io { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{FactScope, FactType};

    fn fact(name: &str, fact_type: FactType) -> Fact {
        let now = OffsetDateTime::now_utc();
        Fact {
            name: name.to_owned(),
            description: name.to_owned(),
            fact_type,
            scope: FactScope::Project,
            created: now,
            updated: now,
            confidence: 0.7,
            sources: Vec::new(),
            tags: Vec::new(),
            body: "x".to_owned(),
        }
    }

    fn fb(used: u64, corrected: u64) -> Feedback {
        Feedback {
            delivered: used + corrected,
            used,
            corrected,
        }
    }

    #[test]
    fn opposite_feedback_on_the_same_topic_becomes_an_unverified_review_hint() {
        let facts = [
            fact("nextest-preferred", FactType::Preference),
            fact("nextest-forbidden", FactType::Preference),
            fact("bazel-preferred", FactType::Preference),
        ];
        let feedback = vec![
            ("nextest-preferred".to_owned(), fb(4, 0)),
            ("nextest-forbidden".to_owned(), fb(0, 3)),
            ("bazel-preferred".to_owned(), fb(0, 3)),
        ];
        let hints = review_hints_from_feedback(&facts, &feedback);
        assert_eq!(hints.len(), 1, "{hints:?}");
        assert_eq!(hints[0].left, "nextest-preferred");
        assert_eq!(hints[0].right, "nextest-forbidden");
        assert_eq!((hints[0].left_mentions, hints[0].right_corrections), (4, 3));
        assert!(conflicts_from_feedback(&facts, &feedback)[0].note.contains("kein belegter Widerspruch"));
    }

    #[test]
    fn diagnostic_file_does_not_modify_contradictions() -> crate::test_support::TestResult {
        use crate::test_support::ctx;
        let root = tempfile::tempdir().map_err(ctx("review root"))?;
        let store = FactStore::open(root.path(), FactScope::Project).map_err(ctx("store"))?;
        for name in ["nextest-one", "nextest-two"] {
            store.write(&fact(name, FactType::Preference)).map_err(ctx("seed"))?;
            store.record_usage(&[name]).map_err(ctx("delivery"))?;
        }
        store.record_used(&["nextest-one"]).map_err(ctx("mention"))?;
        store.record_corrected(&["nextest-two"]).map_err(ctx("correction"))?;
        let old = root.path().join("facts/_conflicts.json");
        std::fs::write(&old, b"fixture original").map_err(ctx("old conflicts"))?;
        write_feedback_review(&store, root.path(), OffsetDateTime::now_utc()).map_err(ctx("review"))?;
        assert_eq!(std::fs::read(&old).map_err(ctx("conflicts"))?, b"fixture original");
        let bytes = std::fs::read(root.path().join("facts").join(FEEDBACK_REVIEW_FILE))
            .map_err(ctx("diagnostic"))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(ctx("parse"))?;
        assert_eq!(value["classification"], "name_based_unverified");
        assert_eq!(value["hints"].as_array().map(Vec::len), Some(1));
        assert!(value["hints"][0].get("verdict").is_none());
        store.record_used(&["nextest-two", "nextest-two"]).map_err(ctx("updated mentions"))?;
        write_feedback_review(&store, root.path(), OffsetDateTime::now_utc()).map_err(ctx("clear review"))?;
        let bytes = std::fs::read(root.path().join("facts").join(FEEDBACK_REVIEW_FILE))
            .map_err(ctx("cleared diagnostic"))?;
        let value: serde_json::Value = serde_json::from_slice(&bytes).map_err(ctx("parse cleared"))?;
        assert_eq!(value["hints"].as_array().map(Vec::len), Some(0));
        assert_eq!(std::fs::read(&old).map_err(ctx("conflicts"))?, b"fixture original");
        Ok(())
    }

    #[test]
    fn facts_without_decisive_feedback_or_in_other_topics_never_conflict() {
        let facts = [
            fact("alpha-one", FactType::Pitfall),
            fact("beta-two", FactType::Pitfall),
            fact("alpha-three", FactType::Preference),
        ];
        let feedback = vec![
            ("alpha-one".to_owned(), fb(0, 3)),
            ("beta-two".to_owned(), fb(3, 0)),
            ("alpha-three".to_owned(), fb(2, 2)),
        ];
        assert!(conflicts_from_feedback(&facts, &feedback).is_empty());
    }
}
