//! Bounded operator DoD projection for the authenticated session listeners.

/// Project the bounded DoD reader into the operator session DTO.
/// No request-derived path, raw evidence, configuration or Warden authority.
pub(super) fn snapshot(
    home: &std::path::Path,
    request: harw_protocol::dod::SnapshotRequest,
    options: super::DodOwnerReadOptions,
    owner: Option<&super::DodWatch>,
) -> Result<harw_protocol::dod::Snapshot, harw_protocol::PortError> {
    use harw_dod_client::{
        DodClientContext, ExportState, SensorHealthState, health::HealthDocumentRead,
    };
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
    if let Some((source, capture, empty)) = checked {
        source_unstable = capture.as_ref().is_some_and(|capture| capture.unstable);
        verified_empty = empty
            && capture
                .as_ref()
                .is_none_or(|capture| !capture.unstable && capture.tail.lines.is_empty());
        snapshot.findings = capture.map(|capture| capture.tail);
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
                    state: match row.health {
                        SensorHealthState::Bound => wire::SensorState::Bound,
                        SensorHealthState::Retrying => wire::SensorState::Retrying,
                        SensorHealthState::Degraded => wire::SensorState::Degraded,
                        SensorHealthState::Unknown => wire::SensorState::Unknown,
                    },
                    last_ok_unix: row.last_ok_at.map(|t| t.unix_timestamp()),
                    readings: row.readings_total.unwrap_or_default(),
                    errors: row.errors_total.unwrap_or_default(),
                    readings_reported: row.readings_total.is_some(),
                    errors_reported: row.errors_total.is_some(),
                    reason: row
                        .degrade_reason
                        .as_deref()
                        .map(|s| bounded(s, wire::MAX_LABEL_BYTES)),
                })
                .collect()
        })
        .unwrap_or_default();
    let live = verified_current_capture
        .then(super::containment::Collector::open)
        .flatten();
    let finding_row = |row: &harw_dod_client::FindingLine| {
        project_finding(
            row,
            verified && !source_unstable,
            live.as_ref()
                .and_then(|collector| collector.sample(row, now)),
        )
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
        let page = harw_dod_client::cursor::replay_page(tail, after.as_ref(), wire::MAX_FINDINGS);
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
    let result = wire::Snapshot {
        assignments: Vec::new(),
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
        inbox: if request.include_inbox {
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
    };
    result.validate()?;
    result.validate_replay(request.feed.as_ref())?;
    result.validate_verdict_page(request.verdict_before.as_ref())?;
    Ok(result)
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

fn bounded(raw: &str, max: usize) -> String {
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
    use super::super::tests::{line, tail};
    use super::retained_counts;
    use harw_protocol::dod::{MAX_FINDINGS, SeverityCounts};
    use harw_types::ImpactSeverity;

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
