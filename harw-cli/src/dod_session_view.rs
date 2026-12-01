//! Bounded operator DoD projection for the authenticated session listeners.

/// Project the bounded DoD reader into the operator session DTO.
/// No request-derived path, raw evidence, configuration or Warden authority.
pub(crate) fn snapshot(
    home: &std::path::Path,
    request: harw_protocol::dod::SnapshotRequest,
    options: harw_session_host::dod_read::DodReadOptions,
    owner: Option<&harw_runtime::dod_watch::DodWatch>,
) -> Result<harw_protocol::dod::Snapshot, harw_protocol::PortError> {
    use harw_dod_client::{DodClientContext, ExportState, SensorHealthState};
    use harw_protocol::dod as wire;
    let now = time::OffsetDateTime::now_utc();
    let ctx = DodClientContext::new(home, now);
    let mut snapshot = harw_ops::dod::read_snapshot(&ctx);
    let discovered = owner
        .is_none()
        .then(harw_runtime::dod_watch::DodSystemSource::open)
        .and_then(Result::ok);
    let source = owner
        .and_then(harw_runtime::dod_watch::DodWatch::system_source)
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
        match source.health_report() {
            Ok(health) => {
                snapshot.status.health_export = if health.is_some() {
                    ExportState::Readable
                } else {
                    ExportState::Missing
                };
                snapshot.status.health = health;
            }
            Err(_) => {
                snapshot.status.health_export = ExportState::Unreadable {
                    reason: "verified health unavailable".into(),
                };
                snapshot.status.health = None;
            }
        }
    }
    let status = &snapshot.status;
    let verified_current_capture = verified
        && !source_unstable
        && snapshot.findings.is_some()
        && status.health.as_ref().is_some_and(|health| {
            health.written_at <= now && !health.is_stale(now, harw_ops::dod::HEALTH_MAX_AGE)
        });
    let owner_status = match owner {
        Some(owner) if verified_current_capture => owner.route_status(),
        Some(_) => "observation source or durable owner unavailable",
        None => "dispatcher owner unavailable",
    };
    let bounded = |raw: &str, max: usize| -> String {
        let mut out = String::new();
        for c in raw.chars() {
            if out.len() + c.len_utf8() > max {
                break;
            }
            out.push(
                if c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
                {
                    ' '
                } else {
                    c
                },
            );
        }
        out
    };
    let state = |state: &ExportState| match state {
        ExportState::Readable => wire::ReadState::Readable,
        ExportState::Missing => wire::ReadState::Missing,
        ExportState::Unreadable { .. } => wire::ReadState::Unreadable,
    };
    let sensors = status
        .health
        .as_ref()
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
                    readings: row.readings_total,
                    errors: row.errors_total,
                    reason: row
                        .degrade_reason
                        .as_deref()
                        .map(|s| bounded(s, wire::MAX_LABEL_BYTES)),
                })
                .collect()
        })
        .unwrap_or_default();
    let finding_row = |row: &harw_dod_client::FindingLine| {
        let position = row.instance.as_ref().zip(row.seq);
        wire::FindingRow {
            id: bounded(row.finding_id.as_str(), wire::MAX_LABEL_BYTES),
            rule: bounded(&row.rule_id, wire::MAX_LABEL_BYTES),
            severity: row.severity.to_string(),
            observed_unix: row.observed_at.unix_timestamp(),
            summary: bounded(&row.summary, wire::MAX_SUMMARY_BYTES),
            instance: position.map(|(instance, _)| instance.clone()),
            sequence: position.map(|(_, seq)| seq),
            scope_obfuscated: row.scope_obfuscated,
        }
    };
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
    let verdicts = request.include_verdicts.then(|| {
        let store = owner.map_or_else(
            || harw_session_store::dod_verdict::VerdictStore::new(home),
            harw_runtime::dod_watch::DodWatch::verdict_store,
        );
        match store.recent_records(wire::MAX_VERDICTS) {
            Ok((summary, rows)) => wire::VerdictPage {
                state: wire::ReadState::Readable,
                retained_total: Some(summary.records),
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
                rows: Vec::new(),
            },
        }
    });
    let result = wire::Snapshot {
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
        health: state(&status.health_export),
        health_written_unix: status
            .health
            .as_ref()
            .map(|r| r.written_at.unix_timestamp()),
        health_stale: status
            .health
            .as_ref()
            .map(|r| r.is_stale(now, harw_ops::dod::HEALTH_MAX_AGE)),
        sensors,
        probes: status
            .health
            .as_ref()
            .and_then(|r| r.ipc)
            .map(|i| wire::ProbeCounters {
                connected: i.probes_connected,
                events: i.events_total,
                dropped: i.dropped_total,
                rejected: i.peers_rejected_total,
                decode_errors: i.decode_errors_total,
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
                    .inbox_query(
                        time::OffsetDateTime::now_utc().unix_timestamp(),
                        &request,
                        options.question_paging,
                        options.actor.as_deref(),
                        verified_current_capture,
                    )?,
            )
        } else {
            None
        },
    };
    result.validate()?;
    Ok(result)
}
