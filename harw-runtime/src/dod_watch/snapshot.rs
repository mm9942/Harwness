//! Bounded operator DoD projection for the authenticated session listeners.

/// Project the bounded DoD reader into the operator session DTO.
/// No request-derived path, raw evidence, configuration or Warden authority.
pub(super) fn snapshot(
    home: &std::path::Path,
    request: harw_protocol::dod::SnapshotRequest,
    options: super::DodOwnerReadOptions,
    owner: Option<&super::DodWatch>,
) -> Result<harw_protocol::dod::Snapshot, harw_protocol::PortError> {
    use harw_dod_client::{DodClientContext, ExportState, health::HealthDocumentRead};
    use harw_protocol::dod as wire;
    use harw_types::dod_health::SCHEMA_V1;
    let now = time::OffsetDateTime::now_utc();
    let ctx = DodClientContext::new(home, now);
    let mut snapshot = harw_ops::dod::read_snapshot(&ctx);
    let discovered = owner
        .is_none()
        .then(super::DodSystemSource::open)
        .and_then(Result::ok);
    let source = owner
        .and_then(super::DodWatch::system_source)
        .or(discovered.as_ref());
    let checked = source.and_then(|source| {
        let tail = source.tail(now).ok()?;
        let empty = source.verified_empty().ok()?;
        Some((source, tail, empty))
    });
    let verified = checked.is_some();
    let mut verified_empty = false;
    let mut source_unstable = false;
    if owner.is_some() && checked.is_none() {
        snapshot.findings = None;
        snapshot.status.findings_export = ExportState::Unreadable {
            reason: "pinned findings unavailable".into(),
        };
        snapshot.status.health = None;
        snapshot.status.unsupported_health_schema_version = None;
        snapshot.status.health_export = ExportState::Unreadable {
            reason: "pinned health unavailable".into(),
        };
    }
    let mut damaged = Vec::new();
    if let Some((source, capture, empty)) = checked {
        source_unstable = capture.as_ref().is_some_and(|capture| capture.unstable);
        verified_empty = empty
            && capture
                .as_ref()
                .is_none_or(|capture| !capture.unstable && capture.tail.lines.is_empty());
        snapshot.findings = capture.map(|capture| {
            damaged = capture.damaged;
            capture.tail
        });
        snapshot.status.findings_export = if snapshot.findings.is_some() {
            ExportState::Readable
        } else {
            ExportState::Missing
        };
        let (health, unsupported_schema_version, health_export) = match source.health_document() {
            Ok(HealthDocumentRead::Supported(report)) => {
                (Some(report), None, ExportState::Readable)
            }
            Ok(HealthDocumentRead::Missing) => (None, None, ExportState::Missing),
            Ok(HealthDocumentRead::Unsupported { version }) => (
                None,
                Some(version.get()),
                ExportState::Unreadable {
                    reason: format!("unsupported health schema {version}"),
                },
            ),
            Err(_) => (
                None,
                None,
                ExportState::Unreadable {
                    reason: "verified health unavailable".into(),
                },
            ),
        };
        snapshot.status.health = health;
        snapshot.status.unsupported_health_schema_version = unsupported_schema_version;
        snapshot.status.health_export = health_export;
    }
    let status = &snapshot.status;
    // Unknown producer layouts do not establish current sensor evidence or counts.
    let health = status
        .health
        .as_ref()
        .filter(|report| report.schema_version == SCHEMA_V1);
    let verified_current_capture = verified
        && !source_unstable
        && snapshot.findings.is_some()
        && health.is_some_and(|health| {
            health.written_at <= now && !health.is_stale(now, harw_ops::dod::HEALTH_MAX_AGE)
        });
    let owner_status = match owner {
        Some(owner) if verified_current_capture => owner.route_status(),
        Some(_) => "observation source or durable owner unavailable",
        None => "dispatcher owner unavailable",
    };
    let state = |state: &ExportState| match state {
        ExportState::Readable => wire::ReadState::Readable,
        ExportState::Missing => wire::ReadState::Missing,
        ExportState::Unreadable { .. } => wire::ReadState::Unreadable,
    };
    let sensors = health
        .map(|report| {
            report
                .sensors
                .iter()
                .take(wire::MAX_SENSORS)
                .map(|row| wire::SensorRow {
                    id: bounded(&row.id, wire::MAX_LABEL_BYTES),
                    state: sensor_state(row.health),
                    last_ok_unix: row.last_ok_at.map(|t| t.unix_timestamp()),
                    readings: row.readings_total.unwrap_or_default(),
                    errors: row.errors_total.unwrap_or_default(),
                    readings_reported: row.readings_total.is_some(),
                    errors_reported: row.errors_total.is_some(),
                    reason: row
                        .degrade_reason
                        .as_deref()
                        .map(|s| bounded(s, wire::MAX_LABEL_BYTES)),
                    detail: row
                        .detail
                        .as_ref()
                        .map(|detail| sensor_detail(detail, verified)),
                })
                .collect()
        })
        .unwrap_or_default();
    let live = verified_current_capture
        .then(super::containment::Collector::open)
        .flatten();
    let users = request.include_origin.then(super::origin::Users::load);
    let finding_row = |line: &harw_dod_client::FindingLine| {
        let verified = verified && !source_unstable;
        let mut row = project_finding(
            line,
            verified,
            live.as_ref()
                .and_then(|collector| collector.sample(line, now)),
        );
        row.origin = users
            .as_ref()
            .map(|users| super::origin::of(line, verified, users));
        row
    };
    let (findings_retained_total, findings_retained_severity) =
        retained_counts(snapshot.findings.as_ref(), verified, source_unstable).unzip();
    let findings = snapshot
        .findings
        .as_ref()
        .map(|tail| {
            tail.lines
                .iter()
                .rev()
                .take(wire::MAX_FINDINGS)
                .map(&finding_row)
                .collect()
        })
        .unwrap_or_default();
    let cursor_row = |cursor: harw_dod_client::FindingsCursor| wire::FeedCursor {
        instance: cursor.instance,
        sequence: cursor.seq,
    };
    let feed_head = if verified && !source_unstable {
        snapshot
            .findings
            .as_ref()
            .and_then(|tail| {
                tail.lines
                    .iter()
                    .rev()
                    .find_map(harw_dod_client::FindingsCursor::of)
            })
            .map(cursor_row)
    } else {
        None
    };
    let feed = request.feed.as_ref().and_then(|input| {
        if !verified {
            return None;
        }
        if source_unstable {
            return Some(wire::FeedPage {
                gap: true,
                more: false,
                next: input.after.clone(),
                rows: Vec::new(),
            });
        }
        let tail = snapshot.findings.as_ref()?.clone();
        let after = input
            .after
            .as_ref()
            .map(|cursor| harw_dod_client::FindingsCursor {
                instance: cursor.instance.clone(),
                seq: cursor.sequence,
            });
        let page = harw_dod_client::cursor::replay_checked(
            tail,
            &damaged,
            after.as_ref(),
            wire::MAX_FINDINGS,
        );
        Some(wire::FeedPage {
            gap: page.gap,
            more: page.more,
            next: page.cursor.map(cursor_row),
            rows: page.lines.iter().map(&finding_row).collect(),
        })
    });
    let verdict_before = request
        .verdict_before
        .as_ref()
        .map(|cursor| {
            let verdict_digest = cursor.verdict_digest.parse().map_err(|_| {
                harw_protocol::PortError::Protocol("invalid DoD verdict cursor".into())
            })?;
            Ok::<_, harw_protocol::PortError>(harw_session_store::dod_verdict::VerdictRef {
                seq: cursor.sequence,
                verdict_digest,
            })
        })
        .transpose()?;
    let verdicts = request.include_verdicts.then(|| {
        let store = owner.map_or_else(
            || harw_session_store::dod_verdict::VerdictStore::new(home),
            super::DodWatch::verdict_store,
        );
        match store.records_before(wire::MAX_VERDICTS, verdict_before) {
            Ok((summary, rows, cursor_lost)) => wire::VerdictPage {
                state: wire::ReadState::Readable,
                retained_total: Some(summary.records),
                cursor_lost,
                next_before: rows
                    .first()
                    .filter(|first| first.seq() > summary.first_seq)
                    .map(|first| wire::VerdictCursor {
                        sequence: first.seq(),
                        verdict_digest: first.record_hash().to_string(),
                    }),
                rows: rows
                    .iter()
                    .map(|record| wire::VerdictRow {
                        sequence: record.seq(),
                        finding_id: bounded(record.finding_id().as_str(), wire::MAX_LABEL_BYTES),
                        record_digest: record.record_digest().to_string(),
                        verdict_digest: record.record_hash().to_string(),
                        classification: record.classification().as_str().into(),
                        severity: record.severity().as_str().into(),
                        suggested_response: record.suggested_response().map(|r| r.as_str().into()),
                        rationale: bounded(record.rationale(), wire::MAX_SUMMARY_BYTES),
                        model: record.model().map(|m| bounded(m, wire::MAX_LABEL_BYTES)),
                        created_unix: record.created_at().as_second(),
                    })
                    .collect(),
            },
            Err(_) => wire::VerdictPage {
                state: wire::ReadState::Unreadable,
                retained_total: None,
                next_before: None,
                cursor_lost: false,
                rows: Vec::new(),
            },
        }
    });
    let (defense_audit, defense_audit_unreadable) =
        match super::checked_defense_audit(now.unix_timestamp()) {
            Ok(report) => (Some(report), false),
            Err(error) => (None, error.kind() != std::io::ErrorKind::NotFound),
        };
    // Every reader of the snapshot learns what the dispatcher does and why it
    // stopped. A stopped owner has no inbox to show. Source positions stay with
    // the inbox.
    let follow = owner.map(super::DodWatch::follow);
    let halted = follow.as_ref().is_some_and(|follow| {
        matches!(
            follow.state,
            super::DispatcherState::Stopped {
                reason: super::DispatcherStop::StateNotDurable
                    | super::DispatcherStop::RunUnsettled,
                ..
            }
        )
    });
    let mut dispatcher = follow.map(dispatcher_view);
    if !request.include_inbox
        && let Some(gap) = dispatcher.as_mut().and_then(|view| view.gap.as_mut())
    {
        gap.after = None;
        gap.before = None;
    }
    // The history has a lock of its own, so a stopped owner still shows it.
    let (history, positions) = request
        .history
        .as_ref()
        .and_then(|query| owner?.history_page(query, request.include_origin))
        .unzip();
    let mut result = wire::Snapshot {
        assignments: Vec::new(),
        assigned_details: Vec::new(),
        defense_audit,
        defense_audit_unreadable,
        as_of_unix: now.unix_timestamp(),
        source: if verified {
            wire::ExportSource::System
        } else {
            wire::ExportSource::Unverified
        },
        verified_empty,
        owner_status: Some(owner_status.to_owned()),
        dispatcher,
        installed: status.suite_installed(),
        warden: match status.warden {
            harw_dod_client::WardenState::Enabled => wire::WardenState::Enabled,
            harw_dod_client::WardenState::Disabled => wire::WardenState::Disabled,
            harw_dod_client::WardenState::Unknown => wire::WardenState::Unknown,
        },
        health: if status.health.is_some() && health.is_none() {
            wire::ReadState::Unknown
        } else {
            state(&status.health_export)
        },
        health_schema_version: status.health_schema_version(),
        health_written_unix: health.map(|r| r.written_at.unix_timestamp()),
        health_stale: health.map(|r| r.is_stale(now, harw_ops::dod::HEALTH_MAX_AGE)),
        sensors,
        expected_sensors: health
            .filter(|report| {
                verified
                    && !source_unstable
                    && report.written_at <= now
                    && report.written_at.unix_timestamp() > 0
                    && !report.is_stale(now, harw_ops::dod::HEALTH_MAX_AGE)
                    && report.missing_sensors().is_some()
            })
            .and_then(|report| report.expected_sensors.clone()),
        sensors_truncated: health.is_some_and(|report| report.sensors_truncated),
        coverage: health.filter(|_| verified).and_then(health_coverage),
        probes: health.and_then(|r| r.ipc).map(|i| wire::ProbeCounters {
            connected: i.probes_connected.unwrap_or_default(),
            events: i.events_total.unwrap_or_default(),
            dropped: i.dropped_total.unwrap_or_default(),
            rejected: i.peers_rejected_total.unwrap_or_default(),
            decode_errors: i.decode_errors_total.unwrap_or_default(),
            reported: Some(wire::ProbeCounterPresence {
                connected: i.probes_connected.is_some(),
                events: i.events_total.is_some(),
                dropped: i.dropped_total.is_some(),
                rejected: i.peers_rejected_total.is_some(),
                decode_errors: i.decode_errors_total.is_some(),
            }),
        }),
        findings_state: if snapshot.findings.is_some() {
            wire::ReadState::Readable
        } else if status.findings_export == ExportState::Readable {
            wire::ReadState::Unreadable
        } else {
            state(&status.findings_export)
        },
        findings_complete: snapshot
            .findings
            .as_ref()
            .is_some_and(|t| !t.truncated && t.lines.len() <= wire::MAX_FINDINGS),
        application: None,
        findings_retained_total,
        findings_retained_severity,
        findings,
        verdicts,
        feed_head,
        feed,
        inbox: if request.include_inbox && !halted {
            Some(
                owner
                    .ok_or_else(|| {
                        harw_protocol::PortError::Denied("DoD inbox unavailable".into())
                    })?
                    .inbox_at_capture(
                        time::OffsetDateTime::now_utc().unix_timestamp(),
                        &request,
                        options.question_paging,
                        options.actor.as_deref(),
                        verified_current_capture,
                        snapshot.findings.as_ref(),
                    )?,
            )
        } else {
            None
        },
        history,
    };
    if request.include_origin || request.history.is_some() {
        fit(
            &mut result,
            positions.as_deref().unwrap_or_default(),
            request.include_origin,
            super::origin::MAX_SNAPSHOT,
        );
    }
    result.validate()?;
    result.validate_replay(request.feed.as_ref())?;
    result.validate_verdict_page(request.verdict_before.as_ref())?;
    Ok(result)
}

/// Keep an answer within its size limits. Origins of the history leave first,
/// then those of the reports, then the oldest history rows, which the next page
/// shows again. No report, warning or question is dropped.
fn fit(
    view: &mut harw_protocol::dod::Snapshot,
    positions: &[harw_protocol::dod::HistoryCursor],
    origins: bool,
    max: usize,
) {
    use super::history::{drop_origins, encoded, shorten};
    use super::origin::{MAX_ORIGINS, bound};
    if origins {
        bound(view, MAX_ORIGINS, usize::MAX);
    }
    let excess = encoded(&*view).saturating_sub(max);
    if excess != 0
        && let Some(page) = &mut view.history
    {
        let room = encoded(&*page).saturating_sub(excess);
        drop_origins(page, room);
    }
    if origins {
        bound(view, MAX_ORIGINS, max);
    }
    // The cursor of a shortened oldest page takes room of its own.
    loop {
        let excess = encoded(&*view).saturating_sub(max);
        let Some(page) = view
            .history
            .as_mut()
            .filter(|page| excess != 0 && page.rows.len() > 1)
        else {
            break;
        };
        let room = encoded(&*page).saturating_sub(excess);
        shorten(page, positions, room);
    }
}

// Both counts describe the same verified export, including rows older than
// the recent page. A partial read cannot establish even a zero count.
fn retained_counts(
    tail: Option<&harw_dod_client::FindingsTail>,
    verified: bool,
    source_unstable: bool,
) -> Option<(u64, harw_protocol::dod::SeverityCounts)> {
    let tail = tail.filter(|tail| verified && !source_unstable && !tail.truncated)?;
    let mut counts = harw_protocol::dod::SeverityCounts::default();
    for row in &tail.lines {
        counts.observe(&row.severity.to_string());
    }
    Some((tail.lines.len() as u64, counts))
}

pub(super) fn bounded(raw: &str, max: usize) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        if out.len() + c.len_utf8() > max {
            break;
        }
        out.push(
            if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') {
                ' '
            } else {
                c
            },
        );
    }
    out
}

/// The same redacted projection is used to match a local observation to
/// the exact rows already visible on the operator's bounded page.
pub(super) fn project_finding(
    row: &harw_dod_client::FindingLine,
    verified: bool,
    containment: Option<harw_protocol::dod::LiveContainment>,
) -> harw_protocol::dod::FindingRow {
    use harw_protocol::dod as wire;
    let position = row.instance.as_ref().zip(row.seq);
    let known = verified
        && row
            .schema_version
            .is_some_and(|version| (3..=4).contains(&version));
    wire::FindingRow {
        id: bounded(row.finding_id.as_str(), wire::MAX_LABEL_BYTES),
        rule: bounded(&row.rule_id, wire::MAX_LABEL_BYTES),
        severity: row.severity.to_string(),
        observed_unix: row.observed_at.unix_timestamp(),
        summary: bounded(&row.summary, wire::MAX_SUMMARY_BYTES),
        instance: position.map(|(instance, _)| instance.clone()),
        sequence: position.map(|(_, seq)| seq),
        scope_obfuscated: row.scope_obfuscated,
        basis: row.hardness.filter(|_| known).map(|basis| match basis {
            harw_dod_client::findings::FindingHardness::Observed => wire::FindingBasis::Observed,
            harw_dod_client::findings::FindingHardness::Correlated => {
                wire::FindingBasis::Correlated
            }
            harw_dod_client::findings::FindingHardness::Inferred => wire::FindingBasis::Inferred,
        }),
        sensor: row
            .dispatch
            .as_ref()
            .filter(|_| known && row.schema_version == Some(4))
            .map(|source| source.sensor.clone()),
        record_digest: row.record_digest.clone().filter(|_| known),
        containment,
        attribution: verified.then(|| attribution(row)),
        origin: None,
    }
}

/// Attribution of a record from a verified, stable export. Whatever its
/// boot-scoped identity does not cover stays explicitly unknown. The cgroup
/// path is withheld and only committed to by the target digest.
fn attribution(row: &harw_dod_client::FindingLine) -> harw_protocol::dod::FindingAttribution {
    use harw_protocol::dod as wire;
    wire::FindingAttribution {
        uid: row.attributed_uid(),
        process: row
            .attributed_process()
            .map(|process| wire::FindingProcess {
                pid: process.pid,
                comm: Some(bounded(&process.comm, wire::MAX_LABEL_BYTES))
                    .filter(|comm| !comm.is_empty()),
                start_boottime_ns: process.start_boottime_ns,
            }),
        cgroup: row
            .scope_identity()
            .zip(row.cgroup_kid)
            .map(|(target, kernel_id)| wire::FindingCgroup {
                kernel_id,
                target_digest: target.to_string(),
            }),
    }
}

fn sensor_state(state: harw_dod_client::SensorHealthState) -> harw_protocol::dod::SensorState {
    use harw_dod_client::SensorHealthState as S;
    use harw_protocol::dod::SensorState;
    match state {
        S::Bound => SensorState::Bound,
        S::Retrying => SensorState::Retrying,
        S::Degraded => SensorState::Degraded,
        S::NotPresent => SensorState::NotPresent,
        S::Unknown => SensorState::Unknown,
    }
}

/// Project the owner's own account one to one. An unknown value stays absent.
fn dispatcher_view(follow: super::DispatcherFollow) -> harw_protocol::dod::DispatcherView {
    use super::{DispatcherState as State, DispatcherStop as Stop, GapReason as Reason};
    use harw_protocol::dod as wire;
    let (state, stop, since_unix) = match follow.state {
        State::Following => (wire::DispatcherState::Following, None, None),
        State::WaitingForSource { since_unix } => {
            (wire::DispatcherState::WaitingForSource, None, since_unix)
        }
        State::Stopped { reason, since_unix } => {
            let stop = match reason {
                Stop::StateNotDurable => wire::DispatcherStop::StateNotDurable,
                Stop::RunUnsettled => wire::DispatcherStop::RunUnsettled,
                Stop::SourceRefused => wire::DispatcherStop::SourceRefused,
            };
            (wire::DispatcherState::Stopped, Some(stop), since_unix)
        }
    };
    wire::DispatcherView {
        state,
        since_unix,
        stop,
        gap: follow.gap.map(|gap| wire::DispatcherGap {
            at_unix: gap.at_unix,
            reason: match gap.reason {
                Reason::MissingRows => wire::DispatcherGapReason::MissingRows,
                Reason::UnreadableLine => wire::DispatcherGapReason::UnreadableLine,
                Reason::LegacyCoverage => wire::DispatcherGapReason::LegacyCoverage,
                Reason::Unrecorded => wire::DispatcherGapReason::Unrecorded,
            },
            skipped_lines: gap.skipped_lines,
            missing_rows: gap.missing_rows,
            after: gap.after.as_ref().map(super::progress::wire_cursor),
            before: gap.before.as_ref().map(super::progress::wire_cursor),
            closed_unix: gap.closed_unix,
        }),
        gaps_total: follow.gaps_total,
        skipped_lines_total: follow.skipped_lines_total,
    }
}

/// Project what the Sentinel reported about one sensor. An unreported value
/// stays absent. Only a verified export can establish the configured roster.
fn sensor_detail(
    detail: &harw_dod_client::health::SensorDetail,
    verified: bool,
) -> harw_protocol::dod::SensorDetail {
    use harw_dod_client::health::{SensorFamily as F, SensorProvenance as P};
    use harw_protocol::dod as wire;
    wire::SensorDetail {
        family: detail.family.map(|family| match family {
            F::Cpu => wire::SensorFamily::Cpu,
            F::Memory => wire::SensorFamily::Memory,
            F::Thermal => wire::SensorFamily::Thermal,
            F::Gpu => wire::SensorFamily::Gpu,
            F::BlockIo => wire::SensorFamily::BlockIo,
            F::ProcessCgroup => wire::SensorFamily::ProcessCgroup,
            F::Network => wire::SensorFamily::Network,
            F::Integrity => wire::SensorFamily::Integrity,
            F::Container => wire::SensorFamily::Container,
            F::Advisory => wire::SensorFamily::Advisory,
            F::Probe => wire::SensorFamily::Probe,
            F::Sandbox => wire::SensorFamily::Sandbox,
            F::Unknown => wire::SensorFamily::Unknown,
        }),
        capability: detail.capability.clone(),
        configured: detail.configured.filter(|_| verified),
        provenance: detail.provenance.map(|source| match source {
            P::Procfs => wire::SensorProvenance::Procfs,
            P::Sysfs => wire::SensorProvenance::Sysfs,
            P::Cgroupfs => wire::SensorProvenance::Cgroupfs,
            P::LocalFiles => wire::SensorProvenance::LocalFiles,
            P::ProbeIpc => wire::SensorProvenance::ProbeIpc,
            P::Unknown => wire::SensorProvenance::Unknown,
        }),
        last_poll_unix: detail.last_poll_at.map(|at| at.unix_timestamp()),
        dropped: detail.dropped_total,
        history: detail.history.as_ref().map(|rows| {
            let skipped = rows.len().saturating_sub(wire::MAX_SENSOR_HISTORY);
            rows.iter()
                .skip(skipped)
                .map(|row| wire::SensorTransition {
                    at_unix: row.at.unix_timestamp(),
                    state: sensor_state(row.health),
                    reason: row
                        .degrade_reason
                        .as_deref()
                        .map(|reason| bounded(reason, wire::MAX_LABEL_BYTES)),
                })
                .collect()
        }),
    }
}

fn health_coverage(
    report: &harw_dod_client::HealthReport,
) -> Option<harw_protocol::dod::HealthCoverage> {
    use harw_dod_client::{CoverageState as C, LandlockOutcome as L};
    use harw_protocol::dod as wire;
    if report.coverage.is_none() && report.landlock.is_none() {
        return None;
    }
    let coverage = report.coverage.unwrap_or_default();
    let map = |state| match state {
        C::Available => wire::CoverageState::Available,
        C::Fresh => wire::CoverageState::Fresh,
        C::NotDetected => wire::CoverageState::NotDetected,
        C::Disabled => wire::CoverageState::Disabled,
        C::Missing => wire::CoverageState::Missing,
        C::Unsupported => wire::CoverageState::Unsupported,
        C::Degraded => wire::CoverageState::Degraded,
        C::Stale => wire::CoverageState::Stale,
        C::Unknown => wire::CoverageState::Unknown,
    };
    let landlock = report.landlock;
    Some(wire::HealthCoverage {
        filesystem: map(coverage.filesystem),
        advisory_db: map(coverage.advisory_db),
        docker_cgroupfs: map(coverage.docker_cgroupfs),
        ipc_listener: map(coverage.ipc_listener),
        landlock: match landlock.map(|value| value.outcome).unwrap_or_default() {
            L::FullyEnforced => wire::LandlockState::FullyEnforced,
            L::PartiallyEnforced => wire::LandlockState::PartiallyEnforced,
            L::NotEnforced => wire::LandlockState::NotEnforced,
            L::Failed => wire::LandlockState::Failed,
            L::Unknown => wire::LandlockState::Unknown,
        },
        landlock_requested_abi: landlock.and_then(|value| value.requested_abi),
        landlock_effective_abi: landlock.and_then(|value| value.effective_abi),
    })
}

#[cfg(test)]
mod tests {
    use super::super::history::encoded;
    use super::super::tests::{fixture, line, tail};
    use super::super::{
        DispatcherFollow, DispatcherGap, DispatcherState, DispatcherStop, DodSystemSource,
        GapReason, progress::Loss,
    };
    use super::{
        dispatcher_view, fit, project_finding, retained_counts, sensor_detail, sensor_state,
    };
    use harw_protocol::dod::{self as wire, MAX_FINDINGS, SeverityCounts};
    use harw_types::{HostId, ImpactSeverity};
    use std::os::unix::fs::MetadataExt as _;

    #[test]
    fn attribution_needs_a_verified_boot_scoped_record() -> Result<(), Box<dyn std::error::Error>> {
        const BOOT: &str = "3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b";
        let mut row = line(1, 4)?;
        // The producer supplied a uid, but no boot, scope or process.
        let partial = project_finding(&row, true, None)
            .attribution
            .ok_or("attribution")?;
        assert_eq!(partial.uid, Some(1000));
        assert_eq!(partial.process, None);
        assert_eq!(partial.cgroup, None);

        row.first_seen = Some(row.observed_at);
        row.scope_boot = Some(BOOT.into());
        row.scope = Some("/sys/fs/cgroup/job".into());
        row.cgroup_kid = Some(77);
        row.evidence_card = Some(serde_json::from_value(serde_json::json!({
            "uid": 1000,
            "process": {"pid": 42, "comm": "curl", "start_boottime_ns": 7},
        }))?);
        let full = project_finding(&row, true, None)
            .attribution
            .ok_or("attribution")?;
        assert_eq!(full.uid, Some(1000));
        assert_eq!(
            full.process,
            Some(wire::FindingProcess {
                pid: 42,
                comm: Some("curl".into()),
                start_boottime_ns: Some(7),
            })
        );
        let cgroup = full.cgroup.as_ref().ok_or("cgroup")?;
        assert_eq!(cgroup.kernel_id, 77);
        assert_eq!(
            Some(&cgroup.target_digest),
            row.scope_identity().map(|id| id.to_string()).as_ref()
        );
        assert!(!serde_json::to_string(&full)?.contains("/sys/fs/cgroup"));

        // An unverified export carries no attribution at all, while an older
        // verified record says explicitly that nothing is known.
        assert_eq!(project_finding(&row, false, None).attribution, None);
        assert_eq!(
            project_finding(&line(1, 3)?, true, None).attribution,
            Some(wire::FindingAttribution {
                uid: None,
                process: None,
                cgroup: None,
            })
        );
        Ok(())
    }

    #[test]
    fn sensor_detail_keeps_unknown_values_and_the_newest_history() -> serde_json::Result<()> {
        let unknown = sensor_detail(&serde_json::from_value(serde_json::json!({}))?, true);
        assert_eq!(unknown, wire::SensorDetail::default());

        let history: Vec<_> = (0..10)
            .map(|second| {
                serde_json::json!({
                    "at": format!("2026-11-30T00:00:{second:02}Z"), "health": "retrying",
                })
            })
            .collect();
        let reported = serde_json::from_value(serde_json::json!({
            "family": "container", "capability": "read-container-scopes", "configured": false,
            "provenance": "cgroupfs", "last_poll_at": "1970-01-01T00:00:09Z",
            "dropped_total": 0, "history": history,
        }))?;
        let detail = sensor_detail(&reported, true);
        assert_eq!(detail.family, Some(wire::SensorFamily::Container));
        assert_eq!(detail.capability.as_deref(), Some("read-container-scopes"));
        assert_eq!(detail.configured, Some(false));
        assert_eq!(detail.provenance, Some(wire::SensorProvenance::Cgroupfs));
        assert_eq!(detail.last_poll_unix, Some(9));
        assert_eq!(detail.dropped, Some(0));
        let rows = detail.history.unwrap_or_default();
        assert_eq!(rows.len(), wire::MAX_SENSOR_HISTORY);
        assert_eq!(
            rows.last().map(|row| row.at_unix),
            reported
                .history
                .as_ref()
                .and_then(|rows| rows.last())
                .map(|row| row.at.unix_timestamp())
        );
        assert_eq!(sensor_detail(&reported, false).configured, None);
        Ok(())
    }

    #[test]
    fn missing_hardware_keeps_its_own_state_and_reason() -> serde_json::Result<()> {
        assert_eq!(
            sensor_state(harw_dod_client::SensorHealthState::NotPresent),
            wire::SensorState::NotPresent
        );
        let reported = serde_json::from_value(serde_json::json!({
            "family": "thermal",
            "history": [{
                "at": "2026-11-30T00:00:00Z", "health": "not_present",
                "degrade_reason": "virtual_machine",
            }],
        }))?;
        let rows = sensor_detail(&reported, true).history.unwrap_or_default();
        assert_eq!(
            rows.first().map(|row| (row.state, row.reason.as_deref())),
            Some((wire::SensorState::NotPresent, Some("virtual_machine")))
        );
        Ok(())
    }

    #[test]
    fn dispatcher_view_maps_every_state_and_keeps_unknown_values()
    -> Result<(), Box<dyn std::error::Error>> {
        let check = |state, gap| -> Result<wire::DispatcherView, harw_protocol::PortError> {
            let view = dispatcher_view(DispatcherFollow {
                state,
                gap,
                gaps_total: 7,
                skipped_lines_total: 9,
            });
            let mut snapshot = wire::Snapshot::no_assignments();
            snapshot.dispatcher = Some(view.clone());
            snapshot.validate()?;
            Ok(view)
        };
        let following = check(DispatcherState::Following, None)?;
        assert_eq!(following.state, wire::DispatcherState::Following);
        assert_eq!((following.stop, following.since_unix), (None, None));
        assert_eq!(following.gap, None);
        assert_eq!(
            (following.gaps_total, following.skipped_lines_total),
            (7, 9)
        );
        for since_unix in [None, Some(5)] {
            let waiting = check(DispatcherState::WaitingForSource { since_unix }, None)?;
            assert_eq!(waiting.state, wire::DispatcherState::WaitingForSource);
            assert_eq!((waiting.stop, waiting.since_unix), (None, since_unix));
        }
        for (reason, expected) in [
            (
                DispatcherStop::StateNotDurable,
                wire::DispatcherStop::StateNotDurable,
            ),
            (
                DispatcherStop::RunUnsettled,
                wire::DispatcherStop::RunUnsettled,
            ),
            (
                DispatcherStop::SourceRefused,
                wire::DispatcherStop::SourceRefused,
            ),
        ] {
            let stopped = check(
                DispatcherState::Stopped {
                    reason,
                    since_unix: Some(5),
                },
                None,
            )?;
            assert_eq!(stopped.state, wire::DispatcherState::Stopped);
            assert_eq!(
                (stopped.stop, stopped.since_unix),
                (Some(expected), Some(5))
            );
        }
        for (reason, expected) in [
            (
                GapReason::MissingRows,
                wire::DispatcherGapReason::MissingRows,
            ),
            (
                GapReason::UnreadableLine,
                wire::DispatcherGapReason::UnreadableLine,
            ),
            (
                GapReason::LegacyCoverage,
                wire::DispatcherGapReason::LegacyCoverage,
            ),
            (GapReason::Unrecorded, wire::DispatcherGapReason::Unrecorded),
        ] {
            let after = harw_dod_client::FindingsCursor::of(&line(3, 4)?);
            let gap = DispatcherGap {
                at_unix: Some(5),
                reason,
                skipped_lines: 2,
                missing_rows: None,
                after: after.clone(),
                before: None,
                through: None,
                closed_unix: Some(6),
            };
            let shown = check(DispatcherState::Following, Some(gap))?
                .gap
                .ok_or("gap")?;
            assert_eq!(shown.reason, expected);
            assert_eq!((shown.at_unix, shown.closed_unix), (Some(5), Some(6)));
            assert_eq!((shown.skipped_lines, shown.missing_rows), (2, None));
            assert_eq!(
                shown.after.map(|at| (at.instance, at.sequence)),
                after.map(|at| (at.instance, at.seq))
            );
            assert_eq!(shown.before, None);
        }
        Ok(())
    }

    #[test]
    fn a_stopped_owner_shows_why_but_no_inbox() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        let read = |include_inbox| {
            super::snapshot(
                temp.path(),
                wire::SnapshotRequest {
                    include_inbox,
                    ..Default::default()
                },
                Default::default(),
                Some(&owner),
            )
        };
        let fresh = read(true)?;
        assert!(fresh.inbox.is_some());
        assert_eq!(
            fresh.dispatcher.map(|view| (view.state, view.since_unix)),
            Some((wire::DispatcherState::WaitingForSource, None))
        );

        owner.invalidate();
        let stopped = read(true)?;
        assert_eq!(stopped.inbox, None);
        let view = stopped.dispatcher.ok_or("dispatcher")?;
        assert_eq!(view.state, wire::DispatcherState::Stopped);
        assert_eq!(view.stop, Some(wire::DispatcherStop::RunUnsettled));
        assert!(view.since_unix.is_some());
        let ordinary = read(false)?;
        assert_eq!(ordinary.inbox, None);
        assert_eq!(ordinary.dispatcher, Some(view));
        Ok(())
    }

    #[test]
    fn a_gap_shows_its_source_positions_only_with_the_inbox()
    -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let owner = fixture(temp.path())?;
        let after = harw_dod_client::FindingsCursor::of(&line(3, 4)?);
        let before = harw_dod_client::FindingsCursor::of(&line(9, 4)?);
        assert!(after.is_some() && before.is_some());
        owner.live.lock().map_err(|_| "lock")?.header.gaps.note(
            5,
            after.as_ref(),
            &Loss {
                reason: GapReason::UnreadableLine,
                lines: 2,
                before: before.as_ref(),
                missing: Some(5),
                lost: true,
            },
        );
        let read = |include_inbox| {
            super::snapshot(
                temp.path(),
                wire::SnapshotRequest {
                    include_inbox,
                    ..Default::default()
                },
                Default::default(),
                Some(&owner),
            )
        };
        let full = read(true)?.dispatcher.ok_or("dispatcher")?;
        let gap = full.gap.clone().ok_or("gap")?;
        assert_eq!(gap.after.map(|at| at.sequence), Some(3));
        assert_eq!(gap.before.map(|at| at.sequence), Some(9));

        let mut ordinary = read(false)?.dispatcher.ok_or("dispatcher")?;
        let gap = ordinary.gap.as_mut().ok_or("gap")?;
        assert_eq!((&gap.after, &gap.before), (&None, &None));
        assert_eq!(gap.reason, wire::DispatcherGapReason::UnreadableLine);
        assert_eq!((gap.at_unix, gap.closed_unix), (Some(5), None));
        assert_eq!((gap.skipped_lines, gap.missing_rows), (2, Some(5)));
        // Nothing but the two positions differs.
        gap.after = after.as_ref().map(super::super::progress::wire_cursor);
        gap.before = before.as_ref().map(super::super::progress::wire_cursor);
        assert_eq!(ordinary, full);
        Ok(())
    }

    #[test]
    fn an_origin_is_sent_only_when_requested() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let export = temp.path().join("export");
        std::fs::create_dir(&export)?;
        let mut row = line(1, 4)?;
        row.observed_at = time::OffsetDateTime::now_utc();
        std::fs::write(
            export.join("findings.jsonl"),
            format!("{}\n", serde_json::to_string(&row)?),
        )?;
        let uid = export.metadata()?.uid();
        let mut owner = fixture(temp.path())?;
        owner.source = Some(DodSystemSource::open_verified(
            &export,
            uid,
            HostId::try_from_str("host-a")?,
        )?);
        let read = |include_origin| {
            super::snapshot(
                temp.path(),
                wire::SnapshotRequest {
                    include_origin,
                    feed: Some(wire::FeedRequest { after: None }),
                    ..Default::default()
                },
                Default::default(),
                Some(&owner),
            )
        };
        let rows = |view: wire::Snapshot| -> Result<_, Box<dyn std::error::Error>> {
            assert_eq!(view.source, wire::ExportSource::System);
            let [finding] = <[_; 1]>::try_from(view.findings).map_err(|_| "findings")?;
            let [feed] = <[_; 1]>::try_from(view.feed.ok_or("feed")?.rows).map_err(|_| "rows")?;
            assert_eq!(finding, feed);
            Ok(finding)
        };
        let plain = rows(read(false)?)?;
        assert_eq!(plain.origin, None);

        let mut shown = rows(read(true)?)?;
        let origin = shown.origin.take().ok_or("origin")?;
        let host = origin.facts.first().ok_or("host")?;
        assert_eq!(host.kind, wire::OriginKind::Host);
        assert_eq!(host.value.as_deref(), Some("host-a"));
        assert_eq!(origin.occurrences, Some(1));
        assert_eq!(shown, plain);
        Ok(())
    }

    #[test]
    fn a_history_page_is_sent_only_when_requested() -> Result<(), Box<dyn std::error::Error>> {
        let temp = tempfile::tempdir()?;
        let export = temp.path().join("export");
        std::fs::create_dir(&export)?;
        let mut row = line(1, 4)?;
        row.observed_at = time::OffsetDateTime::now_utc();
        std::fs::write(
            export.join("findings.jsonl"),
            format!("{}\n", serde_json::to_string(&row)?),
        )?;
        let uid = export.metadata()?.uid();
        let mut owner = fixture(temp.path())?;
        owner.source = Some(DodSystemSource::open_verified(
            &export,
            uid,
            HostId::try_from_str("host-a")?,
        )?);
        owner.record_history();
        let read = |history: bool, include_origin, owner| {
            super::snapshot(
                temp.path(),
                wire::SnapshotRequest {
                    include_origin,
                    history: history.then(wire::HistoryRequest::default),
                    ..Default::default()
                },
                Default::default(),
                owner,
            )
        };
        assert_eq!(read(false, true, Some(&owner))?.history, None);
        assert_eq!(read(true, false, None)?.history, None);
        for include_origin in [false, true] {
            let view = read(true, include_origin, Some(&owner))?;
            assert_eq!(view.findings.len(), 1);
            let page = view.history.ok_or("history")?;
            assert!(page.complete && page.next_before.is_none());
            let [entry] = <[_; 1]>::try_from(page.rows).map_err(|_| "rows")?;
            assert_eq!(entry.findings, [row.finding_id.to_string()]);
            assert_eq!(entry.origin.is_some(), include_origin);
        }
        owner.invalidate();
        let stopped = read(true, false, Some(&owner))?;
        assert_eq!(stopped.history.map(|page| page.total), Some(1));
        Ok(())
    }

    #[test]
    fn a_size_limit_costs_history_origins_then_report_origins_then_rows()
    -> Result<(), Box<dyn std::error::Error>> {
        let origin = wire::FindingOrigin {
            facts: vec![wire::OriginFact {
                kind: wire::OriginKind::Host,
                value: Some("h".repeat(200)),
                certainty: wire::OriginCertainty::Observed,
                reason: None,
            }],
            first_seen_unix: None,
            occurrences: None,
        };
        let entry = |id: u64| wire::IncidentEntry {
            id: format!("e.{id}"),
            kind: wire::IncidentKind::Single,
            incident_id: None,
            rule: Some("listener-new".into()),
            severity: Some("high".into()),
            summary: Some("s".repeat(200)),
            first_unix: 1,
            last_unix: 1,
            reports: 1,
            findings: vec![format!("finding-{id}")],
            outcome: None,
            origin: Some(origin.clone()),
        };
        let positions = [5, 4, 3, 2, 1]
            .into_iter()
            .map(|id| wire::HistoryCursor::try_from(format!("e.{id}")))
            .collect::<Result<Vec<_>, _>>()?;
        let mut row = project_finding(&line(1, 4)?, true, None);
        row.origin = Some(origin.clone());
        let mut whole = wire::Snapshot::no_assignments();
        whole.source = wire::ExportSource::System;
        whole.findings_state = wire::ReadState::Readable;
        whole.findings.push(row);
        whole.history = Some(wire::HistoryPage {
            rows: [5, 4, 3, 2, 1].map(entry).to_vec(),
            next_before: None,
            cursor_lost: false,
            total: 5,
            oldest_unix: Some(1),
            unreadable_lines: 0,
            complete: true,
        });
        // Rows, origins among them, and whether the report has its origin.
        let carried = |max| -> Result<(usize, usize, bool), Box<dyn std::error::Error>> {
            let mut view = whole.clone();
            fit(&mut view, &positions, true, max);
            view.validate()?;
            let finding = view.findings.first().ok_or("finding")?;
            let reported = finding.origin.is_some();
            assert_eq!(finding.summary, whole.findings[0].summary);
            let size = encoded(&view);
            let page = view.history.ok_or("history")?;
            let shown = page.rows.len();
            assert!(size <= max || shown == 1);
            let next = positions.get(shown - 1).filter(|_| shown < 5).cloned();
            assert_eq!(page.next_before, next);
            let origins = page.rows.iter().filter(|row| row.origin.is_some()).count();
            assert!(page.rows.iter().take(origins).all(|row| row.origin.is_some()));
            Ok((shown, origins, reported))
        };
        let size = encoded(&whole);
        let one = encoded(&origin) + ",\"origin\":".len();
        assert_eq!(carried(size)?, (5, 5, true));
        assert_eq!(carried(size - 1)?, (5, 4, true));
        assert_eq!(carried(size - 5 * one)?, (5, 0, true));
        assert_eq!(carried(size - 5 * one - 1)?, (5, 0, false));
        assert_eq!(carried(size - 6 * one)?, (5, 0, false));
        // The cursor that appears with the cut fits as well.
        assert_eq!(carried(size - 6 * one - 1)?, (4, 0, false));
        assert_eq!(carried(0)?, (1, 0, false));
        Ok(())
    }

    #[test]
    fn retained_severity_includes_findings_before_the_recent_page() -> std::io::Result<()> {
        let mut first = line(1, 4)?;
        first.severity = ImpactSeverity::Critical;
        let mut export = tail(vec![first]);
        for seq in 2..=MAX_FINDINGS as u64 + 1 {
            export.lines.push(line(seq, 4)?);
        }
        assert_eq!(
            retained_counts(Some(&export), true, false),
            Some((
                MAX_FINDINGS as u64 + 1,
                SeverityCounts {
                    critical: 1,
                    medium: MAX_FINDINGS as u64,
                    ..Default::default()
                }
            ))
        );
        export.truncated = true;
        assert!(retained_counts(Some(&export), true, false).is_none());
        Ok(())
    }

    #[test]
    fn retained_counts_distinguish_verified_empty_from_incomplete_or_untrusted() {
        let mut export = tail(Vec::new());
        assert_eq!(
            retained_counts(Some(&export), true, false),
            Some((0, SeverityCounts::default()))
        );
        assert!(retained_counts(None, true, false).is_none());
        assert!(retained_counts(Some(&export), false, false).is_none());
        assert!(retained_counts(Some(&export), true, true).is_none());
        export.truncated = true;
        assert!(retained_counts(Some(&export), true, false).is_none());
    }
}
