//! What the producer knows about the sensor behind a health row.
//! Every value is optional. An absent one is unknown, never zero or "no".

use super::{Deserialize, MAX_LABEL_BYTES, SensorState, Serialize};

/// Most health changes carried per sensor, the newest ones.
pub const MAX_SENSOR_HISTORY: usize = 8;

/// Longest capability name, in bytes.
pub const MAX_CAPABILITY_BYTES: usize = 64;

/// Group a reader lists a sensor under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorFamily {
    Cpu,
    Memory,
    Thermal,
    Gpu,
    BlockIo,
    ProcessCgroup,
    Network,
    Integrity,
    Container,
    Advisory,
    Probe,
    Sandbox,
    #[serde(other)]
    Unknown,
}

/// Where the observed data comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorProvenance {
    Procfs,
    Sysfs,
    Cgroupfs,
    LocalFiles,
    ProbeIpc,
    #[serde(other)]
    Unknown,
}

/// One change of a sensor's health at the producer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorTransition {
    pub at_unix: i64,
    pub state: SensorState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorDetail {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<SensorFamily>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    /// Membership in the roster frozen before the first poll. Only a
    /// verified system export can establish it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<SensorProvenance>,
    /// Latest poll, successful or not. Absent for sources never polled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_poll_unix: Option<i64>,
    /// Losses attributed to this sensor since producer start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped: Option<u64>,
    /// Newest health changes, oldest first. Not a sampled time series.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<SensorTransition>>,
}

impl SensorDetail {
    pub(super) fn valid(&self, verified: bool) -> bool {
        (verified || self.configured.is_none())
            && self.capability.as_deref().is_none_or(|name| {
                !name.is_empty()
                    && name.len() <= MAX_CAPABILITY_BYTES
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            && self.history.as_ref().is_none_or(|rows| {
                rows.len() <= MAX_SENSOR_HISTORY
                    && rows.iter().all(|row| {
                        row.reason
                            .as_ref()
                            .is_none_or(|reason| reason.len() <= MAX_LABEL_BYTES)
                    })
            })
    }
}
