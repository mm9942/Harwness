//! Local equality keys only. A Sentinel occurrence cannot select a tenant,
//! device or job. Those bindings live in the authenticated session host.

use std::collections::BTreeSet;

use harw_dod_client::{FindingLine, FindingsTail, HealthReport, SensorHealthState};
use harw_protocol::dod as wire;
use harw_types::{ContentDigest, dod_health::SCHEMA_V1};
use time::OffsetDateTime;

use super::super::{DodWatch, containment::Collector, progress, project, snapshot};

type Link = (ContentDigest, ContentDigest);

pub(super) fn observe(watch: &DodWatch, view: &wire::Snapshot) -> Option<Vec<Link>> {
    collect(watch, view, OffsetDateTime::now_utc, Collector::cgroups)
}

fn owner_current(watch: &DodWatch, view: &wire::Snapshot) -> Option<()> {
    let source = watch.system_source()?;
    watch.ns.confirm().ok()?;
    source.verified_export().confirm().ok()?;
    let live = watch.live.try_lock().ok()?;
    let header = &live.header;
    let head = header.ingest.as_ref()?;
    (DodWatch::current(&live)
        && header.initialized
        && header.source.as_ref() == Some(&source.identity)
        && header.sentinel_uid == source.identity.uid
        && !header.coverage_gap
        && view.feed_head.as_ref() == Some(&progress::wire_cursor(head))
        && view.inbox.as_ref().is_none_or(|inbox| {
            inbox.owner_epoch == header.epoch && inbox.source_current && !inbox.coverage_gap
        }))
    .then_some(())
}

fn recent(unix: i64, now: OffsetDateTime) -> bool {
    unix > 0
        && unix <= now.unix_timestamp()
        && unix.abs_diff(now.unix_timestamp()) <= wire::MAX_CONTAINMENT_AGE_SECS
}

// Check the entire bounded export, including records outside the wire page.
// The same position, ID or record cannot silently name two different actors.
fn continuous(tail: &FindingsTail, view: &wire::Snapshot) -> Option<()> {
    if tail.truncated || view.findings_retained_total != Some(tail.lines.len() as u64) {
        return None;
    }
    let mut instances = BTreeSet::new();
    let mut ids = BTreeSet::new();
    let mut records = BTreeSet::new();
    let mut previous = None;
    let mut sequence = 0u64;
    for row in &tail.lines {
        let instance = row.instance.as_deref()?;
        if previous != Some(instance) {
            if !instances.insert(instance) {
                return None;
            }
            previous = Some(instance);
            sequence = 0;
        }
        sequence = sequence.checked_add(1)?;
        if row.seq != Some(sequence)
            || !ids.insert(row.finding_id.as_str())
            || row
                .record_digest
                .as_deref()
                .is_some_and(|id| !records.insert(id))
        {
            return None;
        }
    }
    let head = view.feed_head.as_ref()?;
    (previous == Some(head.instance.as_str()) && sequence == head.sequence).then_some(())
}

fn eligible(
    row: &FindingLine,
    visible: &wire::FindingRow,
    health: &HealthReport,
    now: OffsetDateTime,
) -> Option<Link> {
    let source = project(row)?;
    let observed = row.scope_identity()?;
    let sample = visible.containment.as_ref()?;
    if !recent(row.observed_at.unix_timestamp(), now)
        || !recent(sample.observed_unix, now)
        || sample.target_digest != observed.to_string()
        || health
            .sensors
            .iter()
            .any(|sensor| sensor.id == source.sensor && sensor.health != SensorHealthState::Bound)
        || row
            .config_digest
            .zip(health.config_digest.as_ref())
            .is_some_and(|(digest, active)| digest.to_string() != *active)
    {
        return None;
    }
    let record: ContentDigest = row.record_digest.as_deref()?.parse().ok()?;
    (record.as_bytes() != &[0; 32]).then_some((record, observed))
}

fn collect(
    watch: &DodWatch,
    view: &wire::Snapshot,
    clock: impl Fn() -> OffsetDateTime,
    cgroups: impl FnOnce() -> Option<Collector>,
) -> Option<Vec<Link>> {
    let now = clock();
    if view.source != wire::ExportSource::System
        || view.findings_state != wire::ReadState::Readable
        || view.findings.is_empty()
        || view.health_schema_version != Some(SCHEMA_V1)
        || view.health_stale != Some(false)
        || view.sensors_truncated
        || view.feed.as_ref().is_some_and(|feed| feed.gap)
        || !view.assignments.is_empty()
        || !recent(view.as_of_unix, now)
        || view.validate().is_err()
    {
        return None;
    }
    owner_current(watch, view)?;
    let source = watch.system_source()?;
    let health = source.health(now).ok()??;
    if health.schema_version != SCHEMA_V1
        || view.health_written_unix != Some(health.written_at.unix_timestamp())
        || health.sensors_truncated
        || health.expected_sensors.is_some() && !health.missing_sensors()?.is_empty()
        || health.ipc.is_some_and(|ipc| {
            ipc.dropped_total.unwrap_or_default() != 0
                || ipc.decode_errors_total.unwrap_or_default() != 0
        })
    {
        return None;
    }
    let capture = source.tail(now).ok()??;
    if capture.unstable {
        return None;
    }
    continuous(&capture.tail, view)?;
    let collector = cgroups()?;
    let mut pinned = Vec::new();
    for (row, visible) in capture.tail.lines.iter().rev().zip(&view.findings) {
        // Check the exact redacted fields. The optional target must also
        // match both the export's identity and the live pinned mount.
        // The origin is display only and no part of the equality key.
        let mut shown = visible.clone();
        shown.origin = None;
        if snapshot::project_finding(row, true, visible.containment.clone()) != shown {
            return None;
        }
        if let Some(link) = eligible(row, visible, &health, now)
            && let Some(target) = collector.pin(row, now)
        {
            pinned.push((row, link, target));
        }
    }
    if pinned.is_empty() {
        return None;
    }

    // Keep at most MAX_FINDINGS directory descriptors across the second
    // bounded read. A changed capture cannot inherit the earlier binding.
    let checked = clock();
    let current = source.tail(checked).ok()??;
    if current.unstable || current.tail != capture.tail || source.health(checked).ok()?? != health {
        return None;
    }
    owner_current(watch, view)?;
    let at = clock();
    if checked < now
        || at < checked
        || !recent(view.as_of_unix, at)
        || health.is_stale(at, harw_ops::dod::HEALTH_MAX_AGE)
    {
        return None;
    }
    Some(
        pinned
            .iter()
            .filter_map(|(row, link, _pin)| {
                collector.pin(row, at)?;
                recent(row.observed_at.unix_timestamp(), at).then_some(*link)
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests;
