//! Mobile read-only DoD projection. No generic command, local fallback,
//! or privileged authorization path.
use harw_protocol::{dod, session_wire::features};
use crate::{MobileCore, MobileError};

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodSensor {
    pub id: String,
    pub state: String,
    pub last_ok_unix: Option<i64>,
    pub readings: u64,
    pub errors: u64,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodFinding {
    pub id: String,
    pub rule: String,
    pub severity: String,
    pub observed_unix: i64,
    pub summary: String,
    pub instance: Option<String>,
    pub sequence: Option<u64>,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodProbeCounters {
    pub connected: u64,
    pub events: u64,
    pub dropped: u64,
    pub rejected: u64,
    pub decode_errors: u64,
}

#[derive(Clone, Debug, uniffi::Record)]
pub struct MobileDodSnapshot {
    pub as_of_unix: i64,
    pub source: String,
    pub installed: bool,
    pub warden: String,
    pub health: String,
    pub health_written_unix: Option<i64>,
    pub health_stale: Option<bool>,
    pub sensors: Vec<MobileDodSensor>,
    pub probes: Option<MobileDodProbeCounters>,
    pub findings_state: String,
    pub findings_complete: bool,
    pub findings: Vec<MobileDodFinding>,
}

fn read_state(state: dod::ReadState) -> String {
    match state {
        dod::ReadState::Readable => "readable",
        dod::ReadState::Missing => "missing",
        dod::ReadState::Unreadable => "unreadable",
        dod::ReadState::Unknown => "unknown",
    }.into()
}

impl From<dod::Snapshot> for MobileDodSnapshot {
    fn from(value: dod::Snapshot) -> Self {
        Self {
            as_of_unix: value.as_of_unix,
            source: match value.source {
                dod::ExportSource::System => "system",
                dod::ExportSource::Unverified => "unverified",
                dod::ExportSource::Unknown => "unknown",
            }.into(),
            installed: value.installed,
            warden: match value.warden {
                dod::WardenState::Enabled => "enabled",
                dod::WardenState::Disabled => "disabled",
                dod::WardenState::Unknown => "unknown",
            }.into(),
            health: read_state(value.health),
            health_written_unix: value.health_written_unix,
            health_stale: value.health_stale,
            sensors: value.sensors.into_iter().map(|row| MobileDodSensor {
                id: row.id,
                state: match row.state {
                    dod::SensorState::Bound => "bound",
                    dod::SensorState::Retrying => "retrying",
                    dod::SensorState::Degraded => "degraded",
                    dod::SensorState::Unknown => "unknown",
                }.into(),
                last_ok_unix: row.last_ok_unix,
                readings: row.readings,
                errors: row.errors,
                reason: row.reason,
            }).collect(),
            probes: value.probes.map(|row| MobileDodProbeCounters {
                connected: row.connected, events: row.events, dropped: row.dropped,
                rejected: row.rejected, decode_errors: row.decode_errors,
            }),
            findings_state: read_state(value.findings_state),
            findings_complete: value.findings_complete,
            findings: value.findings.into_iter().map(|row| MobileDodFinding {
                id: row.id, rule: row.rule, severity: row.severity,
                observed_unix: row.observed_unix, summary: row.summary,
                instance: row.instance, sequence: row.sequence,
            }).collect(),
        }
    }
}

#[uniffi::export]
impl MobileCore {
    /// Negotiated only for the current authenticated connection.
    pub fn dod_read_supported(&self) -> bool {
        self.feature_granted(features::DOD_READ_V1)
    }

    /// Fixed read request, no client-provided path, identity or command.
    pub fn dod_snapshot(&self) -> Result<MobileDodSnapshot, MobileError> {
        self.manage_call(features::DOD_READ_V1, |port| port.dod_snapshot(dod::SnapshotRequest {}))
            .map(Into::into)
    }
}
