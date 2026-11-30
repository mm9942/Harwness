//! Bounded, transport-neutral mobile security snapshot. No Warden keys,
//! execution methods, or model authority. The server owns identity/grants.
use serde::{Deserialize, Serialize};

pub const MAX_SENSORS: usize = 64;
pub const MAX_FINDINGS: usize = 64;
pub const MAX_VERDICTS: usize = 16;
pub const MAX_LABEL_BYTES: usize = 256;
pub const MAX_SUMMARY_BYTES: usize = 1024;
pub const WIRE_MINOR: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportSource {
    System,
    Unverified,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadState {
    Readable,
    Missing,
    Unreadable,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorState {
    Bound,
    Retrying,
    Degraded,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WardenState {
    Enabled,
    Disabled,
    #[serde(other)]
    Unknown,
}

/// No caller-supplied path, tenant, device or node selector.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SnapshotRequest {
    /// Read the bounded model verdict page on demand, not on every poll.
    #[serde(default, skip_serializing_if = "is_false")]
    pub include_verdicts: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed: Option<FeedRequest>,
}

fn is_false(value: &bool) -> bool { !*value }

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedCursor {
    pub instance: String,
    pub sequence: u64,
}

impl FeedCursor {
    #[must_use]
    pub fn valid(&self) -> bool {
        let bytes = self.instance.as_bytes();
        self.sequence > 0 && bytes.len() == 36 && bytes[14] == b'4'
            && matches!(bytes[19], b'8' | b'9' | b'a' | b'b')
            && bytes.iter().enumerate().all(|(i, v)| {
                if matches!(i, 8 | 13 | 18 | 23) { *v == b'-' }
                else { v.is_ascii_digit() || matches!(*v, b'a'..=b'f') }
            })
    }
}

/// A first request with no cursor reads from the oldest retained position.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeedRequest {
    pub after: Option<FeedCursor>,
}

/// Replay from the durable Sentinel export; not the dispatcher journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FeedPage {
    pub gap: bool,
    pub more: bool,
    pub next: Option<FeedCursor>,
    /// Oldest first, at most MAX_FINDINGS.
    pub rows: Vec<FindingRow>,
}

impl SnapshotRequest {
    pub fn validate(&self) -> Result<(), crate::PortError> {
        if self.feed.as_ref().and_then(|feed| feed.after.as_ref()).is_some_and(|cursor| !cursor.valid()) {
            return Err(crate::PortError::Protocol("invalid DoD feed cursor".into()));
        }
        Ok(())
    }
}

/// Read-only model annotation, never a human approval or defense result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictRow {
    pub sequence: u64,
    pub finding_id: String,
    pub record_digest: String,
    pub verdict_digest: String,
    pub classification: String,
    pub severity: String,
    pub suggested_response: Option<String>,
    pub rationale: String,
    pub model: Option<String>,
    pub created_unix: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerdictPage {
    pub state: ReadState,
    /// None when chain verification failed. Counts only retained records.
    pub retained_total: Option<u64>,
    pub rows: Vec<VerdictRow>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorRow {
    pub id: String,
    pub state: SensorState,
    pub last_ok_unix: Option<i64>,
    pub readings: u64,
    pub errors: u64,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeCounters {
    pub connected: u64,
    pub events: u64,
    pub dropped: u64,
    pub rejected: u64,
    pub decode_errors: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingRow {
    pub id: String,
    pub rule: String,
    pub severity: String,
    pub observed_unix: i64,
    pub summary: String,
    /// Export cursor position when the producer supports it.
    pub instance: Option<String>,
    pub sequence: Option<u64>,
    #[serde(default)]
    pub scope_obfuscated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub as_of_unix: i64,
    pub source: ExportSource,
    pub installed: bool,
    pub warden: WardenState,
    pub health: ReadState,
    pub health_written_unix: Option<i64>,
    pub health_stale: Option<bool>,
    pub sensors: Vec<SensorRow>,
    pub probes: Option<ProbeCounters>,
    pub findings_state: ReadState,
    /// False for truncated/rotated tails or a bounded recent page.
    pub findings_complete: bool,
    pub findings: Vec<FindingRow>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verdicts: Option<VerdictPage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed_head: Option<FeedCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feed: Option<FeedPage>,
}

impl Snapshot {
    /// Check bounds and state consistency at both ends of the wire.
    pub fn validate(&self) -> Result<(), crate::PortError> {
        let invalid = || crate::PortError::Protocol("invalid DoD snapshot".into());
        let label = |s: &str| !s.is_empty() && s.len() <= MAX_LABEL_BYTES;
        if self.sensors.len() > MAX_SENSORS || self.findings.len() > MAX_FINDINGS {
            return Err(invalid());
        }
        if self.health != ReadState::Readable
            && (!self.sensors.is_empty() || self.probes.is_some()
                || self.health_written_unix.is_some() || self.health_stale.is_some())
        {
            return Err(invalid());
        }
        if self.health == ReadState::Readable
            && (self.health_written_unix.is_none() || self.health_stale.is_none())
        {
            return Err(invalid());
        }
        if self.findings_state != ReadState::Readable
            && (!self.findings.is_empty() || self.findings_complete)
        {
            return Err(invalid());
        }
        let mut sensors = std::collections::BTreeSet::new();
        for row in &self.sensors {
            if !label(&row.id) || !sensors.insert(&row.id)
                || row.reason.as_ref().is_some_and(|s| s.len() > MAX_LABEL_BYTES)
            {
                return Err(invalid());
            }
        }
        if let Some(page) = &self.verdicts {
            if page.rows.len() > MAX_VERDICTS
                || (page.state != ReadState::Readable && (page.retained_total.is_some() || !page.rows.is_empty()))
                || (page.state == ReadState::Readable && page.retained_total.is_none_or(|n| n < page.rows.len() as u64))
            { return Err(invalid()); }
            let digest = |s: &str| s.len() == 64 && s.bytes().all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
            let mut previous = 0;
            for row in &page.rows {
                if row.sequence <= previous || !label(&row.finding_id) || !digest(&row.record_digest)
                    || !digest(&row.verdict_digest) || !label(&row.classification) || !label(&row.severity)
                    || row.rationale.len() > MAX_SUMMARY_BYTES
                    || row.suggested_response.as_deref().is_some_and(|s| !label(s))
                    || row.model.as_ref().is_some_and(|s| s.len() > MAX_LABEL_BYTES)
                { return Err(invalid()); }
                previous = row.sequence;
            }
        }
        let replay_rows = self.feed.as_ref().map_or(&[][..], |page| page.rows.as_slice());
        if self.feed_head.as_ref().is_some_and(|cursor| !cursor.valid())
            || ((self.feed_head.is_some() || self.feed.is_some())
                && (self.source != ExportSource::System || self.findings_state != ReadState::Readable))
        {
            return Err(invalid());
        }
        if let Some(page) = &self.feed {
            if page.next.as_ref().is_some_and(|cursor| !cursor.valid())
                || page.rows.len() > MAX_FINDINGS || (page.more && page.rows.is_empty())
                || page.rows.last().is_some_and(|row| page.next.as_ref().is_none_or(|next|
                    row.instance.as_deref() != Some(next.instance.as_str()) || row.sequence != Some(next.sequence)))
                || page.rows.iter().any(|row| row.instance.is_none() || row.sequence.is_none())
            {
                return Err(invalid());
            }
        }
        for row in self.findings.iter().chain(replay_rows) {
            if !label(&row.id) || !label(&row.rule) || !label(&row.severity)
                || row.summary.len() > MAX_SUMMARY_BYTES
                || row.instance.as_deref().is_some_and(|s| !label(s))
                || row.sequence.is_some() != row.instance.is_some()
                || row.sequence == Some(0)
            {
                return Err(invalid());
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn empty() -> Snapshot {
        Snapshot {
            as_of_unix: 1, source: ExportSource::Unknown, installed: false,
            warden: WardenState::Unknown, health: ReadState::Missing,
            health_written_unix: None, health_stale: None, sensors: Vec::new(),
            probes: None, findings_state: ReadState::Missing,
            findings_complete: false, findings: Vec::new(), verdicts: None,
            feed_head: None, feed: None,
        }
    }

    #[test]
    fn unavailable_is_not_an_empty_verified_success() {
        let mut snapshot = empty();
        assert!(snapshot.validate().is_ok());
        snapshot.findings_complete = true;
        assert!(snapshot.validate().is_err());
        snapshot.findings_complete = false;
        snapshot.health_stale = Some(false);
        assert!(snapshot.validate().is_err());
    }

    #[test]
    fn request_cannot_select_another_tenant() {
        assert!(serde_json::from_str::<SnapshotRequest>(r#"{"tenant":"other"}"#).is_err());
        assert!(serde_json::from_str::<SnapshotRequest>("{}").is_ok());
        assert_eq!(serde_json::to_value(SnapshotRequest::default()).ok(), Some(serde_json::json!({})));
    }
}
