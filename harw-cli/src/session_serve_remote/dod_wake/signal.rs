//! Select a single local wake candidate from two current owner snapshots.
//! Neither the occurrence keys nor their aggregate are provider payloads.

use std::collections::{BTreeMap, BTreeSet};

use harw_protocol::dod::{
    CoverageState, DispatchEventKind, ExportSource, LandlockState, ReadState, SensorState, Snapshot,
};
use harw_types::{
    ContentDigest,
    dod_audit::DefenseOutcome,
    dod_health::{MAX_HEALTH_AGE_SECS, SCHEMA_V1},
};

// Match the owner's live poll window, independently of Sentinel report age.
const MAX_CAPTURE_AGE_SECS: u64 = 30;

/// One bounded, memory-only baseline per registration. The caller replaces
/// it even on removals and drops it on withdrawal or loss of the source.
#[derive(Clone)]
pub(super) struct Observation {
    owner: ContentDigest,
    as_of_unix: i64,
    health_written_unix: i64,
    losses: BTreeSet<ContentDigest>,
    occurrences: BTreeSet<ContentDigest>,
    questions: BTreeMap<ContentDigest, i64>,
    partial_questions: bool,
}

impl Observation {
    /// Only additions can wake. A new owner or a clock rollback starts a
    /// silent baseline, just like the first successful observation.
    pub(super) fn added_since(&self, previous: &Self) -> Option<ContentDigest> {
        if self.owner != previous.owner
            || self.as_of_unix < previous.as_of_unix
            || self.health_written_unix < previous.health_written_unix
        {
            return None;
        }
        let questions = self.questions.iter().filter_map(|(key, opened)| {
            // Removing a question can expose an older ticket on page one.
            // A partial baseline cannot prove that such a ticket is new.
            (!previous.questions.contains_key(key)
                && (!previous.partial_questions || *opened > previous.as_of_unix))
                .then_some(key)
        });
        let mut added: Vec<_> = self
            .occurrences
            .difference(&previous.occurrences)
            .chain(questions)
            .copied()
            .collect();
        // A later loss after recovery must have its own durable claim.
        // Compare stable keys first so each new report of an ongoing loss
        // does not generate another candidate.
        for key in self.losses.difference(&previous.losses) {
            added.push(digest("loss", (self.health_written_unix, key))?);
        }
        if added.is_empty() {
            return None;
        }
        digest("batch", (self.owner, added))
    }
}

fn digest(kind: &str, key: impl serde::Serialize) -> Option<ContentDigest> {
    let bytes = serde_json::to_vec(&("harw.dod.wake/v1", kind, key)).ok()?;
    Some(ContentDigest::of(&bytes))
}

/// Accept only the verified owner projection, never a partial client feed,
/// a notification, or a model verdict. Validation bounds every set below.
pub(super) fn observe(snapshot: &Snapshot, now_unix: i64) -> Option<Observation> {
    snapshot.validate().ok()?;
    let inbox = snapshot.inbox.as_ref()?;
    let written = snapshot.health_written_unix?;
    if snapshot.source != ExportSource::System
        || !snapshot.installed
        || snapshot.health != ReadState::Readable
        || snapshot.health_schema_version != Some(SCHEMA_V1)
        || snapshot.health_stale != Some(false)
        || snapshot.findings_state != ReadState::Readable
        || !inbox.source_current
        || inbox.question_gap
        || !(1..=snapshot.as_of_unix).contains(&written)
        || !(snapshot.as_of_unix..=now_unix).contains(&inbox.as_of_unix)
        || now_unix.abs_diff(snapshot.as_of_unix) > MAX_CAPTURE_AGE_SECS
        || now_unix.abs_diff(written) > MAX_HEALTH_AGE_SECS
    {
        return None;
    }

    let recent = |at: i64, as_of: i64| {
        (1..=as_of).contains(&at) && now_unix.abs_diff(at) <= MAX_HEALTH_AGE_SECS
    };
    let mut occurrences = BTreeSet::new();
    for row in &snapshot.findings {
        if matches!(row.severity.as_str(), "high" | "critical")
            && recent(row.observed_unix, snapshot.as_of_unix)
            && let (Some(instance), Some(sequence), Some(record)) =
                (&row.instance, row.sequence, &row.record_digest)
        {
            occurrences.insert(digest("finding", (instance, sequence, record))?);
        }
    }
    let mut questions = BTreeMap::new();
    for row in &inbox.questions {
        if row.asked_unix > 0 && row.expires_unix > now_unix {
            questions.insert(digest("question", &row.ticket)?, row.asked_unix);
        }
    }
    if let Some(page) = &inbox.journal
        && !page.gap
        && !page.more
    {
        for row in &page.rows {
            if matches!(
                row.kind,
                DispatchEventKind::Starved | DispatchEventKind::SourceGap
            ) && recent(row.at_unix, inbox.as_of_unix)
            {
                occurrences.insert(digest("dispatch", row.sequence)?);
            }
        }
    }
    if let Some(audit) = &snapshot.defense_audit {
        // Snapshot validation verifies the independent audit projection.
        // A recent publication can also contain much older outcomes.
        for row in &audit.rows {
            if matches!(
                row.outcome,
                DefenseOutcome::RecordedFailure | DefenseOutcome::NoEffect
            ) && recent(row.issued_unix, audit.written_unix)
            {
                occurrences.insert(digest("defense", row)?);
            }
        }
    }
    if inbox.coverage_gap {
        occurrences.insert(digest("owner-gap", ())?);
    }
    Some(Observation {
        owner: digest("owner", &inbox.owner_epoch)?,
        as_of_unix: inbox.as_of_unix,
        health_written_unix: written,
        losses: health_losses(snapshot)?,
        occurrences,
        questions,
        partial_questions: inbox.pending_total as usize > inbox.questions.len(),
    })
}

fn health_losses(snapshot: &Snapshot) -> Option<BTreeSet<ContentDigest>> {
    let mut losses = BTreeSet::new();
    for sensor in &snapshot.sensors {
        if matches!(sensor.state, SensorState::Degraded | SensorState::Retrying) {
            losses.insert(digest("sensor", &sensor.id)?);
        }
    }
    // Validation permits this inventory only for complete, current reports.
    // Keep the same loss key as a retrying or degraded sensor.
    if let Some(expected) = &snapshot.expected_sensors {
        for id in expected {
            if !snapshot.sensors.iter().any(|sensor| &sensor.id == id) {
                losses.insert(digest("sensor", id)?);
            }
        }
    }
    if let Some(coverage) = snapshot.coverage {
        for (name, state) in [
            ("filesystem", coverage.filesystem),
            ("advisory_db", coverage.advisory_db),
            ("docker_cgroupfs", coverage.docker_cgroupfs),
            ("ipc_listener", coverage.ipc_listener),
        ] {
            if matches!(
                state,
                CoverageState::Degraded | CoverageState::Missing | CoverageState::Stale
            ) {
                losses.insert(digest("coverage", name)?);
            }
        }
        if coverage.landlock == LandlockState::Failed {
            losses.insert(digest("coverage", "landlock")?);
        }
    }
    Some(losses)
}

#[cfg(test)]
mod tests;
