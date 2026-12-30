//! Name-based memory feedback contrasts, not epistemic contradictions.
//!
//! Keyword mentions, correction heuristics and their counts are distinct
//! information signals. Opposite tendencies in one topic may prioritize a
//! later review; neither fact is proved, disproved, or independently linked
//! to an outcome. No EpistemicSignal or OutcomeVerdict is constructed.

use std::{collections::{BTreeMap, HashMap}, io::{self, Read}, os::unix::fs::MetadataExt, path::Path};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;
use crate::consolidation::Conflict;
use crate::error::{MemoryError, MemoryResult};
use crate::facts::{Fact, FactScope, FactStore, FactType, Feedback, FEEDBACK_MIN_DELIVERIES};
use crate::revision_feedback::{RevisionObservationSnapshot, RevisionRecord};

/// A bounded local diagnostic snapshot, separate from _conflicts.json.
pub const FEEDBACK_REVIEW_FILE: &str = "_feedback_review.json";
const MAX_REVIEW_HINTS: usize = 256;
const MIN_TOPIC_LEN: usize = 4;

fn topic_key(fact: &Fact) -> String {
    topic_for(&fact.name, fact.scope, fact.fact_type)
}

fn topic_for(name: &str, scope: FactScope, kind: FactType) -> String {
    let word = name
        .split(|c: char| !c.is_alphanumeric())
        .find(|w| w.chars().count() >= MIN_TOPIC_LEN)
        .unwrap_or(name)
        .to_lowercase();
    format!("{scope:?}/{kind}/{word}")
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

const MAX_REVIEW_BYTES: usize = 4 * 1024 * 1024;
const MAX_SAMPLE_ROWS: usize = 4096;

/// Distinct counters. Tool results are co-occurrence counts, not a
/// denominator for usage and not evidence of a fact's correctness.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Counts {
    deliveries: u64,
    mentions: u64,
    correction_hints: u64,
    tool_ok: u64,
    tool_errors: u64,
}
impl Counts {
    fn of(record: &RevisionRecord) -> Self {
        let f = &record.feedback;
        Self { deliveries: f.delivered, mentions: f.mentions, correction_hints: f.correction_hints,
            tool_ok: f.tool_ok, tool_errors: f.tool_errors }
    }
    fn checked_add(self, other: Self) -> Option<Self> {
        Some(Self { deliveries: self.deliveries.checked_add(other.deliveries)?,
            mentions: self.mentions.checked_add(other.mentions)?,
            correction_hints: self.correction_hints.checked_add(other.correction_hints)?,
            tool_ok: self.tool_ok.checked_add(other.tool_ok)?,
            tool_errors: self.tool_errors.checked_add(other.tool_errors)? })
    }
    fn checked_sub(self, other: Self) -> Option<Self> {
        Some(Self { deliveries: self.deliveries.checked_sub(other.deliveries)?,
            mentions: self.mentions.checked_sub(other.mentions)?,
            correction_hints: self.correction_hints.checked_sub(other.correction_hints)?,
            tool_ok: self.tool_ok.checked_sub(other.tool_ok)?,
            tool_errors: self.tool_errors.checked_sub(other.tool_errors)? })
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SampleRow {
    name: String,
    revision: ContentDigest,
    counts: Counts,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct TrendSample {
    observed_unix_seconds: i64,
    scope: FactScope,
    custody: ContentDigest,
    counter_file_revision: ContentDigest,
    rows: Vec<SampleRow>,
}

impl TrendSample {
    fn from_snapshot(snapshot: &RevisionObservationSnapshot, now: OffsetDateTime) -> Option<Self> {
        if snapshot.coverage.unavailable_rows != 0 { return None; }
        Some(Self {
            observed_unix_seconds: now.unix_timestamp(), scope: snapshot.scope,
            custody: snapshot.custody, counter_file_revision: snapshot.file_revision?,
            rows: snapshot.records.iter().map(|record| SampleRow {
                name: record.feedback.name.clone(), revision: record.feedback.revision, counts: Counts::of(record),
            }).collect(),
        })
    }
    fn valid(&self) -> bool {
        self.rows.len() <= MAX_SAMPLE_ROWS
            && self.rows.iter().all(|row| FactStore::is_valid_name(&row.name) && row.counts.deliveries > 0)
            && self.rows.windows(2).all(|pair| pair[0].name < pair[1].name)
    }
}

enum Baseline { Absent, Unavailable, Present(TrendSample) }

/// The previous bounded local diagnostic, not a verified receipt. A legacy
/// name-only snapshot is explicitly not a versioned comparison baseline.
fn read_baseline(path: &Path) -> Baseline {
    let file = match harw_fsutil::open_nofollow(path, harw_fsutil::OpenMode::read_only()) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Baseline::Absent,
        Err(_) => return Baseline::Unavailable,
    };
    if harw_fsutil::ensure_private_regular(&file).is_err() { return Baseline::Unavailable; }
    let Ok(before) = file.metadata() else { return Baseline::Unavailable };
    if before.nlink() != 1 { return Baseline::Unavailable; }
    let mut bytes = Vec::new();
    if (&file).take(MAX_REVIEW_BYTES as u64 + 1).read_to_end(&mut bytes).is_err()
        || bytes.len() > MAX_REVIEW_BYTES { return Baseline::Unavailable; }
    let (Ok(after), Ok(current)) = (file.metadata(), std::fs::symlink_metadata(path))
        else { return Baseline::Unavailable };
    if before.len() != bytes.len() as u64
        || (before.len(), before.mtime(), before.mtime_nsec(), before.ctime(), before.ctime_nsec())
            != (after.len(), after.mtime(), after.mtime_nsec(), after.ctime(), after.ctime_nsec())
        || (before.dev(), before.ino()) != (current.dev(), current.ino())
        || after.nlink() != 1 { return Baseline::Unavailable; }
    let Ok(value) = serde_json::from_slice::<serde_json::Value>(&bytes) else { return Baseline::Unavailable };
    match value.get("schema").and_then(serde_json::Value::as_str) {
        Some("harw.memory.feedback-review/v1") => return Baseline::Absent,
        Some("harw.memory.feedback-review/v2") => {}
        _ => return Baseline::Unavailable,
    }
    let Some(revision) = value.get("revision") else { return Baseline::Unavailable };
    match revision.get("state").and_then(serde_json::Value::as_str) {
        Some("source_absent") => return Baseline::Absent,
        Some("observed") => {}
        _ => return Baseline::Unavailable,
    }
    let Some(value) = revision.get("sample") else { return Baseline::Unavailable };
    if value.is_null() { return Baseline::Unavailable; }
    match serde_json::from_value::<TrendSample>(value.clone()) {
        Ok(sample) if sample.valid() => Baseline::Present(sample),
        _ => Baseline::Unavailable,
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum Trend {
    NoBaseline,
    PriorUnavailable,
    NoSource,
    IncompleteCoverage,
    NoObservedRows,
    SourceChanged,
    CohortChanged,
    UnorderedWindow,
    CounterReset,
    Overflow,
    Comparable { elapsed_seconds: i64, delta: Counts },
}

/// Compare exact current membership and every constituent counter before
/// aggregation. A reset on one row cannot be masked by growth on another.
fn compare(snapshot: &RevisionObservationSnapshot, sample: Option<&TrendSample>, baseline: &Baseline) -> Trend {
    if snapshot.file_revision.is_none() { return Trend::NoSource; }
    if snapshot.coverage.unavailable_rows != 0 { return Trend::IncompleteCoverage; }
    let Some(sample) = sample else { return Trend::IncompleteCoverage };
    if sample.rows.is_empty() { return Trend::NoObservedRows; }
    let old = match baseline {
        Baseline::Present(old) => old,
        Baseline::Absent => return Trend::NoBaseline,
        Baseline::Unavailable => return Trend::PriorUnavailable,
    };
    if !old.valid() || !sample.valid() { return Trend::PriorUnavailable; }
    if old.scope != sample.scope || old.custody != sample.custody {
        return Trend::SourceChanged;
    }
    if old.rows.len() != sample.rows.len() || old.rows.iter().zip(&sample.rows).any(|(a,b)| a.name != b.name || a.revision != b.revision) {
        return Trend::CohortChanged;
    }
    let Some(elapsed_seconds) = sample.observed_unix_seconds.checked_sub(old.observed_unix_seconds)
        .filter(|seconds| *seconds > 0) else { return Trend::UnorderedWindow };
    let mut delta = Counts::default();
    for (old, new) in old.rows.iter().zip(&sample.rows) {
        let Some(row_delta) = new.counts.checked_sub(old.counts) else { return Trend::CounterReset };
        let Some(total) = delta.checked_add(row_delta) else { return Trend::Overflow };
        delta = total;
    }
    Trend::Comparable { elapsed_seconds, delta }
}

#[derive(Serialize)]
struct RevisionHint<'a> {
    record: &'a RevisionRecord,
    reasons: Vec<&'static str>,
}

fn revision_hints(snapshot: &RevisionObservationSnapshot) -> (Vec<RevisionHint<'_>>, bool) {
    let mut hints = Vec::new();
    let mut truncated = false;
    for record in &snapshot.records {
        let f = &record.feedback;
        let mut reasons = Vec::new();
        if f.correction_hints > f.mentions { reasons.push("correction_dominant"); }
        if f.delivered >= FEEDBACK_MIN_DELIVERIES && f.mentions == 0 { reasons.push("no_observed_mentions"); }
        if f.tool_errors > 0 { reasons.push("tool_error_cooccurrence"); }
        if reasons.is_empty() { continue; }
        if hints.len() == MAX_REVIEW_HINTS { truncated = true; break; }
        hints.push(RevisionHint { record, reasons });
    }
    (hints, truncated)
}

#[derive(Serialize)]
struct RevisionContrast<'a> {
    mention_heavy: &'a RevisionRecord,
    correction_heavy: &'a RevisionRecord,
}

fn revision_contrasts(snapshot: &RevisionObservationSnapshot) -> (Vec<RevisionContrast<'_>>, bool) {
    let mut groups = BTreeMap::<String, (Vec<&RevisionRecord>, Vec<&RevisionRecord>)>::new();
    for record in &snapshot.records {
        let f = &record.feedback;
        let direction = tendency(&Feedback { delivered: f.delivered, used: f.mentions, corrected: f.correction_hints });
        let Some(direction) = direction else { continue };
        let group = groups.entry(topic_for(&f.name, snapshot.scope, record.fact_type)).or_default();
        match direction { Tendency::MentionHeavy => group.0.push(record), Tendency::CorrectionHeavy => group.1.push(record) }
    }
    let mut pairs = Vec::new();
    for (mentions, corrections) in groups.values() {
        for &mention_heavy in mentions {
            for &correction_heavy in corrections {
                if pairs.len() == MAX_REVIEW_HINTS { return (pairs, true); }
                pairs.push(RevisionContrast { mention_heavy, correction_heavy });
            }
        }
    }
    (pairs, false)
}

/// Replace the local, explicitly unverified diagnostic snapshot. No
/// descriptions or bodies, no EpistemicSignal IDs and no historic evidence
/// deletion. Empty snapshots clear old candidates without inventing a verdict.
pub(crate) fn write_feedback_review(store: &FactStore, memories_root: &Path,
    now: OffsetDateTime) -> MemoryResult<()> {
    let facts = store.list()?;
    let hints = review_hints_from_feedback(&facts, &store.feedback_all());
    let path = memories_root.join("facts").join(FEEDBACK_REVIEW_FILE);
    let observed = crate::revision_feedback::observe(store);
    if hints.is_empty() && observed.as_ref().is_ok_and(|s| s.file_revision.is_none())
        && matches!(std::fs::symlink_metadata(&path), Err(error) if error.kind() == io::ErrorKind::NotFound)
    { return Ok(()); }
    let baseline = read_baseline(&path);
    let revision = match &observed {
        Ok(snapshot) => {
            let sample = TrendSample::from_snapshot(snapshot, now);
            let trend = compare(snapshot, sample.as_ref(), &baseline);
            let totals = snapshot.records.iter().try_fold(Counts::default(), |total, record|
                total.checked_add(Counts::of(record)));
            let (candidates, candidates_truncated) = revision_hints(snapshot);
            let (contrasts, contrasts_truncated) = revision_contrasts(snapshot);
            serde_json::json!({
                "classification": "revision_bound_observations_not_evidence",
                "state": if snapshot.file_revision.is_none() { "source_absent" } else if snapshot.coverage.unavailable_rows > 0 { "partial" } else { "observed" },
                "scope": snapshot.scope, "local_custody": snapshot.custody,
                "counter_file_revision": snapshot.file_revision,
                "coverage": snapshot.coverage, "totals_observed_only": totals,
                "candidates": candidates, "candidates_truncated": candidates_truncated,
                "topic_contrasts_unverified": contrasts, "contrasts_truncated": contrasts_truncated,
                "trend": trend, "sample": sample,
            })
        }
        Err(_) => serde_json::json!({
            "classification": "revision_bound_observations_not_evidence",
            "state": "unavailable", "coverage": null, "totals_observed_only": null, "sample": null,
        }),
    };
    let bytes = serde_json::to_vec(&serde_json::json!({
        "schema": "harw.memory.feedback-review/v2",
        "classification": "name_based_unverified",
        "observed_unix_seconds": now.unix_timestamp(),
        "possibly_truncated": hints.len() == MAX_REVIEW_HINTS,
        "hints": hints, "revision": revision,
    })).map_err(|source| MemoryError::Serde {
        context: "memory feedback review", source,
    })?;
    if bytes.len() > MAX_REVIEW_BYTES {
        return Err(MemoryError::Io { path, source: io::ErrorKind::InvalidData.into() });
    }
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
    fn exact_revision_review_snapshot_and_same_cohort_deltas() -> crate::test_support::TestResult {
        use crate::facts::{FactTerms, Sensitivity};
        use crate::revision_feedback::{Observation, RevisionFeedbackWriter};
        use crate::test_support::{TestError, ctx};
        use std::sync::Arc;
        let root = tempfile::tempdir().map_err(ctx("review root"))?;
        let store = Arc::new(FactStore::open(root.path(), FactScope::Project).map_err(ctx("store"))?);
        for name in ["nextest-one", "nextest-two"] {
            store.write_with_terms(&fact(name, FactType::Preference),
                FactTerms { sensitivity: Sensitivity::Normal, valid_until: None }).map_err(ctx("seed"))?;
        }
        let writer = RevisionFeedbackWriter::pin(store.clone()).ok_or(TestError::Missing("writer"))?;
        let rows = store.auto_recall_facts(FactScope::Project).map_err(ctx("fact revisions"))?;
        let selected: Vec<_> = rows.iter().map(|(fact, revision)| (fact.name.as_str(), *revision)).collect();
        let a = selected.iter().find(|(name, _)| *name == "nextest-one").copied()
            .ok_or(TestError::Missing("left"))?;
        let b = selected.iter().find(|(name, _)| *name == "nextest-two").copied()
            .ok_or(TestError::Missing("right"))?;
        writer.record(&selected, Observation::Delivery, || true).map_err(ctx("delivery"))?;
        writer.record(&[a], Observation::Mention, || true).map_err(ctx("mention"))?;
        writer.record(&[b], Observation::CorrectionHint, || true).map_err(ctx("correction"))?;
        let now = OffsetDateTime::now_utc();
        let path = root.path().join("facts").join(FEEDBACK_REVIEW_FILE);
        write_feedback_review(&store, root.path(), now).map_err(ctx("first snapshot"))?;
        let read = || -> crate::test_support::TestResult<serde_json::Value> {
            let bytes = std::fs::read(&path).map_err(ctx("snapshot bytes"))?;
            serde_json::from_slice(&bytes).map_err(ctx("snapshot json"))
        };
        let initial = read()?;
        assert_eq!(initial["hints"].as_array().map(Vec::len), Some(0));
        assert_eq!(initial["revision"]["coverage"]["current_rows"], 2);
        assert_eq!(initial["revision"]["trend"]["state"], "no_baseline");
        assert_eq!(initial["revision"]["topic_contrasts_unverified"].as_array().map(Vec::len), Some(1));
        assert_eq!(initial["revision"]["candidates"].as_array().map(Vec::len), Some(1));
        assert!(initial["revision"]["candidates"][0].get("verdict").is_none());
        writer.record(&[a], Observation::Delivery, || true).map_err(ctx("next delivery"))?;
        writer.record(&[a], Observation::Mention, || true).map_err(ctx("next mention"))?;
        write_feedback_review(&store, root.path(), now + time::Duration::seconds(2)).map_err(ctx("second snapshot"))?;
        let next = read()?;
        assert_eq!(next["revision"]["trend"]["state"], "comparable");
        assert_eq!(next["revision"]["trend"]["delta"]["deliveries"], 1);
        assert_eq!(next["revision"]["trend"]["delta"]["mentions"], 1);

        // A reset on one row cannot be masked by a larger increase on
        // another. This is a pure counter scenario, not a forged receipt.
        let current = crate::revision_feedback::observe(&store).map_err(ctx("fresh"))?;
        let sample = TrendSample::from_snapshot(&current, now + time::Duration::seconds(4))
            .ok_or(TestError::Missing("sample"))?;
        let mut old = sample.clone();
        old.observed_unix_seconds -= 2;
        old.rows[0].counts.deliveries += 1;
        let mut masked = sample.clone();
        masked.rows[1].counts.deliveries += 10;
        assert_eq!(compare(&current, Some(&masked), &Baseline::Present(old)), Trend::CounterReset);
        let mut wrong_source = sample.clone();
        wrong_source.observed_unix_seconds -= 2;
        wrong_source.custody = ContentDigest::of(b"other mount");
        assert_eq!(compare(&current, Some(&sample), &Baseline::Present(wrong_source)), Trend::SourceChanged);

        let mut changed = store.read("nextest-one").map_err(ctx("read fact"))?
            .ok_or(TestError::Missing("current fact"))?;
        changed.body = "changed premise".into();
        store.write(&changed).map_err(ctx("replace"))?;
        write_feedback_review(&store, root.path(), now + time::Duration::seconds(6)).map_err(ctx("changed cohort"))?;
        let result = read()?;
        assert_eq!(result["revision"]["trend"]["state"], "cohort_changed");
        assert_eq!(result["revision"]["coverage"]["superseded_rows"], 1);
        assert_eq!(result["revision"]["coverage"]["unobserved_current_names"], 1);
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
