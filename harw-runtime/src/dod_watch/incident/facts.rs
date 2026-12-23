//! Facts of one observation, read from the verified export and the owner's
//! snapshot. Nothing here comes from an assistant.

use std::collections::BTreeSet;
use std::time::Duration;

use harw_dod_client::is_uuid_v4;
use harw_protocol::dod::{
    self as wire, DefenseAuditState, LiveContainment,
    incident::{EvidenceRef, FindingOccurrence, IncidentHypothesis, IncidentReceipt},
};
use time::OffsetDateTime;

use super::IncidentError;
use crate::dod_watch::DodSystemSource;

/// What the owner's journal shows about the group of one finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObservedGrouping {
    Unknown,
    Ungrouped,
    /// The number is valid only inside the owner epoch of these facts.
    Group {
        number: u64,
        members: Vec<String>,
    },
}

#[derive(Debug, Clone)]
pub struct IncidentFacts {
    /// The dispatcher epoch of the snapshot.
    pub epoch: String,
    pub grouping: ObservedGrouping,
    pub occurrence: FindingOccurrence,
    /// None when no current sample exists. That is unknown, not released.
    pub containment: Option<LiveContainment>,
    pub evidence: Vec<EvidenceRef>,
    pub counterevidence: Vec<EvidenceRef>,
    pub hypotheses: Vec<IncidentHypothesis>,
    /// May name other findings. The record keeps only its own.
    pub receipts: Vec<IncidentReceipt>,
    pub observed_unix: i64,
}

impl IncidentFacts {
    /// Collects everything but evidence and hypotheses, which the caller adds.
    ///
    /// # Errors
    /// `Refused` when the snapshot has no inbox and therefore no owner epoch.
    pub fn read(
        source: &DodSystemSource,
        snapshot: &wire::Snapshot,
        occurrence: FindingOccurrence,
        containment: Option<LiveContainment>,
        at: i64,
    ) -> Result<Self, IncidentError> {
        let inbox = snapshot.inbox.as_ref().ok_or(IncidentError::Refused)?;
        let boot = boot(source, &occurrence);
        Ok(Self {
            epoch: inbox.owner_epoch.clone(),
            grouping: grouping(inbox, &occurrence.finding_id),
            occurrence: FindingOccurrence { boot, ..occurrence },
            containment,
            evidence: Vec::new(),
            counterevidence: Vec::new(),
            hypotheses: Vec::new(),
            receipts: receipts(snapshot, inbox),
            observed_unix: at,
        })
    }
}

/// The boot which the Sentinel recorded for this exact line. The current boot
/// of the host is no substitute for a missing one.
fn boot(source: &DodSystemSource, occurrence: &FindingOccurrence) -> Option<String> {
    let capture = source.tail(OffsetDateTime::now_utc()).ok()??;
    if capture.unstable {
        return None;
    }
    let digest = occurrence.record_digest.to_string();
    let mut lines = capture.tail.lines.iter().filter(|line| {
        line.finding_id.as_str() == occurrence.finding_id
            && line.instance.as_deref() == Some(occurrence.position.instance.as_str())
            && line.seq == Some(occurrence.position.sequence)
            && line.record_digest.as_deref() == Some(digest.as_str())
    });
    let line = lines.next()?;
    if lines.next().is_some() {
        return None;
    }
    line.scope_boot.clone().filter(|boot| is_uuid_v4(boot))
}

/// The page holds only the latest rows. Without a group row it proves that a
/// finding is ungrouped only while it still holds the whole history.
pub(super) fn grouping(inbox: &wire::InboxPage, finding: &str) -> ObservedGrouping {
    let Some(journal) = &inbox.journal else {
        return ObservedGrouping::Unknown;
    };
    let grouped = || {
        journal
            .rows
            .iter()
            .filter(|row| row.kind == wire::DispatchEventKind::Grouped)
            .filter_map(|row| Some((row.incident_id?, row.finding_id.as_deref()?)))
    };
    let numbers: BTreeSet<u64> = grouped()
        .filter(|(_, id)| *id == finding)
        .map(|(number, _)| number)
        .collect();
    let mut numbers = numbers.into_iter();
    match (numbers.next(), numbers.next()) {
        (Some(number), None) => {
            let members: BTreeSet<&str> = grouped()
                .filter(|(other, _)| *other == number)
                .map(|(_, id)| id)
                .collect();
            ObservedGrouping::Group {
                number,
                members: members.into_iter().map(str::to_owned).collect(),
            }
        }
        (None, _)
            if inbox.source_current
                && !journal.gap
                && usize::try_from(journal.head_sequence) == Ok(journal.rows.len()) =>
        {
            ObservedGrouping::Ungrouped
        }
        _ => ObservedGrouping::Unknown,
    }
}

fn receipts(snapshot: &wire::Snapshot, inbox: &wire::InboxPage) -> Vec<IncidentReceipt> {
    let mut found = Vec::new();
    let window = Duration::from_secs(wire::MAX_CONTAINMENT_AGE_SECS);
    // The publisher writes only on journal activity. An old report is still
    // valid history.
    if matches!(
        snapshot.defense_audit_state(window),
        DefenseAuditState::Verified | DefenseAuditState::Stale
    ) && let Some(audit) = &snapshot.defense_audit
    {
        found.extend(audit.rows.iter().map(|row| IncidentReceipt::Defense {
            row: *row,
            readback: None,
        }));
    }
    let mut requests = BTreeSet::new();
    for receipt in inbox.receipt.iter().chain(&inbox.recent_answers) {
        if receipt.request.ticket.owner_epoch == inbox.owner_epoch
            && requests.insert(&receipt.request.request_id)
        {
            found.push(IncidentReceipt::Answer {
                receipt: receipt.clone(),
            });
        }
    }
    for row in inbox.journal.iter().flat_map(|journal| &journal.rows) {
        // A plain notice carries its rule as detail but never a job.
        if row.kind == wire::DispatchEventKind::Notice
            && row.job_id.is_some()
            && row.detail.as_deref() == Some("triage-running")
            && let Some(finding_id) = &row.finding_id
        {
            found.push(IncidentReceipt::Running {
                epoch: inbox.owner_epoch.clone(),
                finding_id: finding_id.clone(),
                sequence: row.sequence,
                at_unix: row.at_unix,
            });
        }
    }
    for row in &inbox.terminal {
        if let Some(record_digest) = row
            .record_digest
            .as_deref()
            .and_then(|digest| digest.parse().ok())
        {
            found.push(IncidentReceipt::Terminal {
                position: row.position.clone(),
                finding_id: row.finding_id.clone(),
                record_digest,
                disposition: row.disposition.clone(),
            });
        }
    }
    found
}
