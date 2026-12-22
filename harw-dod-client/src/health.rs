//! The sentinel health report (`health.json`).
//!
//! Written atomically by the sentinel every poll cycle (PL-97 D1):
//!
//! ```json
//! {"schema_version":1,"written_at":"2026-10-28T10:00:00Z","config_digest":"…","profile":"harw-jobs",
//!  "sensors":[{"id":"exec","health":"bound","last_ok_at":"2026-10-28T09:59:58Z","readings_total":12,"errors_total":0}],
//!  "ipc":{"probes_connected":1,"events_total":40,"dropped_total":0}}
//! ```
//!
//! The reader is bounded ([`MAX_HEALTH_BYTES`], at most [`MAX_SENSORS`]
//! sensors), refuses symlinks, tolerates additive fields and health states
//! within schema V1, and sanitizes every string it keeps.
//!
//! Since PL-100 WP0.7 the sentinel also reports its Landlock
//! self-restriction (additive object, schema version unchanged):
//!
//! ```json
//! "landlock": {"outcome": "partially_enforced", "requested_abi": 1, "effective_abi": 3}
//! ```
//!
//! [`HealthReport::landlock`] is `None` for a sentinel that predates the
//! object (or writes `null`); an outcome this reader does not know reads as
//! [`LandlockOutcome::Unknown`].
//!
//! A sensor row may carry an additive `detail` object ([`SensorDetail`]):
//! family, capability, configured state, provenance, last poll, drops and a
//! short history of health changes. Every value the sentinel does not know
//! is absent.
//!
//! The additive `findings_export` object ([`FindingsExportCounters`]) counts
//! the written, lost and failed rows of the findings file.
//! [`HealthReport::findings_export`] is `None` when the sentinel runs no
//! findings export or predates the object; that never means zero.

use std::io::Read as _;
use std::num::NonZeroU32;
use std::path::Path;
use std::time::Duration;

use harw_types::dod_health::SCHEMA_V1;
use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::error::DodClientError;
use crate::fsio::{OpenedFile, open_regular_nofollow, sanitize};

/// Largest accepted health report, in bytes (64 KiB).
pub const MAX_HEALTH_BYTES: u64 = 64 * 1024;

/// Most sensors kept from one report.
pub const MAX_SENSORS: usize = 64;

/// Longest kept sensor id / profile / digest, in bytes.
const MAX_LABEL_BYTES: usize = 128;

/// Longest kept degrade reason, in bytes.
const MAX_REASON_BYTES: usize = 256;

/// Longest kept capability name, in bytes.
const MAX_CAPABILITY_BYTES: usize = 64;

/// Most health changes kept per sensor (the newest ones).
pub const MAX_SENSOR_HISTORY: usize = 8;

/// Health of one sentinel sensor, as written by the sentinel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorHealthState {
    /// The sensor delivers readings.
    #[serde(alias = "Bound")]
    Bound,
    /// A transient error; the sentinel retries.
    #[serde(alias = "Retrying")]
    Retrying,
    /// Given up; the sensor is no longer polled.
    #[serde(alias = "Degraded")]
    Degraded,
    /// The hardware does not exist on this machine. Neither a fault nor a
    /// degradation; only thermal and GPU rows may claim it (see
    /// [`HealthReport`] sanitizing).
    #[serde(alias = "NotPresent")]
    NotPresent,
    /// A state this reader does not know (newer sentinel).
    #[serde(other)]
    Unknown,
}

/// One sensor row of the health report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorHealthEntry {
    /// Sensor id.
    pub id: String,
    /// Current health.
    pub health: SensorHealthState,
    /// Why the sensor degraded, if it did. For
    /// [`SensorHealthState::NotPresent`] a short explanation such as
    /// `virtual_machine`, if the sentinel has evidence for one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degrade_reason: Option<String>,
    /// Last successful reading.
    #[serde(default, with = "time::serde::rfc3339::option")]
    pub last_ok_at: Option<OffsetDateTime>,
    /// Readings since sentinel start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readings_total: Option<u64>,
    /// Errors since sentinel start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors_total: Option<u64>,
    /// What the sentinel knows about the sensor behind the row; `None` for
    /// a sentinel that predates the object or wrote one this reader cannot
    /// decode (a malformed optional object must not cost the row).
    #[serde(
        default,
        deserialize_with = "detail_or_unknown",
        skip_serializing_if = "Option::is_none"
    )]
    pub detail: Option<SensorDetail>,
}

/// Group a sensor is listed under.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorFamily {
    /// Processor load.
    Cpu,
    /// Main memory.
    Memory,
    /// Temperature zones.
    Thermal,
    /// Graphics devices.
    Gpu,
    /// Block devices.
    BlockIo,
    /// Processes and control groups.
    ProcessCgroup,
    /// Interfaces, listeners and egress.
    Network,
    /// Files and workspace structure.
    Integrity,
    /// Container scopes.
    Container,
    /// Dependency advisories.
    Advisory,
    /// A separate probe process reporting over IPC.
    Probe,
    /// The sentinel's own sandbox.
    Sandbox,
    /// A family this reader does not know (newer sentinel).
    #[serde(other)]
    Unknown,
}

/// Where the data a sensor observes comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SensorProvenance {
    /// Read by the sentinel below `/proc`.
    Procfs,
    /// Read by the sentinel below `/sys`.
    Sysfs,
    /// Read by the sentinel from the cgroup v2 hierarchy.
    Cgroupfs,
    /// Read by the sentinel from ordinary local files.
    LocalFiles,
    /// Reported by an admitted probe process over IPC.
    ProbeIpc,
    /// A source this reader does not know (newer sentinel).
    #[serde(other)]
    Unknown,
}

/// One change of a sensor's health.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorTransition {
    /// When the sentinel observed the change.
    #[serde(with = "time::serde::rfc3339")]
    pub at: OffsetDateTime,
    /// The state it changed to.
    pub health: SensorHealthState,
    /// Why the sensor degraded, if it did.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub degrade_reason: Option<String>,
}

/// The additive `detail` object of a sensor row. `None` in any field means
/// the sentinel does not know the value, never zero or "no".
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SensorDetail {
    /// Group of the sensor.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub family: Option<SensorFamily>,
    /// Name of the capability its observations are collected with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capability: Option<String>,
    /// Whether the sensor is on the roster frozen before the first poll.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub configured: Option<bool>,
    /// Source of the observed data.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<SensorProvenance>,
    /// Latest poll, successful or not.
    #[serde(
        default,
        with = "time::serde::rfc3339::option",
        skip_serializing_if = "Option::is_none"
    )]
    pub last_poll_at: Option<OffsetDateTime>,
    /// Observations of this sensor lost since sentinel start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_total: Option<u64>,
    /// Latest health changes, oldest first, at most [`MAX_SENSOR_HISTORY`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history: Option<Vec<SensorTransition>>,
}

impl SensorDetail {
    fn sanitized(mut self) -> Self {
        self.capability = self.capability.filter(|name| {
            !name.is_empty()
                && name.len() <= MAX_CAPABILITY_BYTES
                && name
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        });
        if let Some(history) = &mut self.history {
            history.drain(..history.len().saturating_sub(MAX_SENSOR_HISTORY));
            for change in history {
                change.degrade_reason = change
                    .degrade_reason
                    .take()
                    .map(|reason| sanitize(&reason, MAX_REASON_BYTES, ' '));
            }
        }
        self
    }
}

/// The state a reader may show for a sensor of `family`.
///
/// Missing hardware is neutral, so only a hardware family may claim it. From
/// any other row, or without a known family, the claim proves nothing.
const fn admitted_state(
    state: SensorHealthState,
    family: Option<SensorFamily>,
) -> SensorHealthState {
    match (state, family) {
        (SensorHealthState::NotPresent, Some(SensorFamily::Thermal | SensorFamily::Gpu)) => state,
        (SensorHealthState::NotPresent, _) => SensorHealthState::Unknown,
        _ => state,
    }
}

/// Reads `sensors[].detail`, mapping `null` and an undecodable object to
/// `None` (a missing field is handled by `#[serde(default)]`).
fn detail_or_unknown<'de, D>(deserializer: D) -> Result<Option<SensorDetail>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<serde_json::Value>::deserialize(deserializer)?;
    Ok(value.and_then(|value| serde_json::from_value(value).ok()))
}

/// Probe IPC counters of the sentinel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct IpcCounters {
    /// Probes currently connected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub probes_connected: Option<u64>,
    /// Events received since start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub events_total: Option<u64>,
    /// Events dropped since start.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_total: Option<u64>,
    /// IPC peers refused by the sentinel's `SO_PEERCRED` allowlist since
    /// start (PL-100 WP0.5), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub peers_rejected_total: Option<u64>,
    /// Messages of admitted probes the sentinel discarded since start
    /// because they were malformed or oversized (PL-100 WP1), when reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub decode_errors_total: Option<u64>,
}

/// Counters of the sentinel's findings file since its start.
///
/// `None` in a field means the sentinel did not report it, never zero.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FindingsExportCounters {
    /// Rows written to the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub written_total: Option<u64>,
    /// Rows that took a sequence number but are not in the file.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lost_total: Option<u64>,
    /// Failed rows plus a failed open at startup.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failures_total: Option<u64>,
}

/// Outcome of the sentinel's Landlock self-restriction (PL-100 WP0.7).
///
/// The default is [`Self::Unknown`]: a `landlock` object without an
/// `outcome` (or with `"outcome": null`) reads as unknown instead of
/// failing the whole report.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LandlockOutcome {
    /// Every requested rule is enforced by the kernel.
    FullyEnforced,
    /// Only part of the requested rules is enforced (older kernel ABI).
    PartiallyEnforced,
    /// The kernel does not enforce Landlock; the sentinel runs without its
    /// filesystem sandbox.
    NotEnforced,
    /// Building or applying the ruleset failed; the sentinel runs without
    /// its filesystem sandbox.
    Failed,
    /// An outcome this reader does not know (newer sentinel), or none was
    /// reported.
    #[default]
    #[serde(other)]
    Unknown,
}

impl LandlockOutcome {
    /// `true` when the sentinel runs **without** its filesystem sandbox
    /// ([`Self::NotEnforced`], [`Self::Failed`]). [`Self::Unknown`] is not
    /// counted as degraded, since its meaning is unknown to this reader.
    #[must_use]
    pub const fn is_degraded(self) -> bool {
        matches!(self, Self::NotEnforced | Self::Failed)
    }
}

/// The sentinel's Landlock self-restriction as reported in `health.json`
/// (`landlock` object, PL-100 WP0.7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct LandlockHealth {
    /// What the kernel enforced; [`LandlockOutcome::Unknown`] when the
    /// object lacks the field or carries `null` (additive tolerance: one
    /// malformed optional object must not cost the sensor rows).
    #[serde(default, deserialize_with = "outcome_or_unknown")]
    pub outcome: LandlockOutcome,
    /// ABI level whose access rights the sentinel requested; `None` if the
    /// sentinel did not report it.
    #[serde(default)]
    pub requested_abi: Option<u32>,
    /// ABI level the running kernel supports; `None` without Landlock
    /// support or when the attempt failed early.
    #[serde(default)]
    pub effective_abi: Option<u32>,
}

/// Reads `landlock.outcome`, mapping `null` to [`LandlockOutcome::Unknown`]
/// (a missing field is handled by `#[serde(default)]`).
fn outcome_or_unknown<'de, D>(deserializer: D) -> Result<LandlockOutcome, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<LandlockOutcome>::deserialize(deserializer)?.unwrap_or_default())
}

/// A separate source coverage or freshness observation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoverageState {
    /// The local listener could be bound.
    Available,
    /// An independent updater successfully refreshed the current database.
    Fresh,
    /// The named unsupported layout was absent when checked.
    NotDetected,
    /// Explicitly disabled or opted out.
    Disabled,
    /// No source or freshness witness exists.
    Missing,
    /// The layout or collection backend is unsupported.
    Unsupported,
    /// The source or its evidence could not be verified.
    Degraded,
    /// An update witness exceeds its freshness window.
    Stale,
    /// The sentinel did not report this field or wrote a newer state.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Fixed source coverage fields from the sentinel.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SourceCoverage {
    /// Independent local inventory observation. Require fresh verified health.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener_baseline: Option<harw_types::dod_health::ListenerBaseline>,
    /// Filesystem metadata collection backend.
    pub filesystem: CoverageState,
    /// Freshness witness for the opt-in advisory database.
    pub advisory_db: CoverageState,
    /// Newly or persistently observed Docker cgroupfs layout.
    pub docker_cgroupfs: CoverageState,
    /// IPC bind status, independent of probe connections.
    pub ipc_listener: CoverageState,
}

/// The parsed, sanitized health report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthReport {
    /// Report schema version (`1`).
    pub schema_version: u32,
    /// When the sentinel wrote the report.
    #[serde(with = "time::serde::rfc3339")]
    pub written_at: OffsetDateTime,
    /// Digest of the configuration the sentinel runs with.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub config_digest: Option<String>,
    /// Active observation profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Sensor rows (at most [`MAX_SENSORS`]).
    #[serde(default)]
    pub sensors: Vec<SensorHealthEntry>,
    /// Configured row identifiers, captured before polling. An older or
    /// incomplete report cannot establish which sensors are absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_sensors: Option<Vec<String>>,
    /// The bounded reader omitted additional producer rows.
    #[serde(skip)]
    pub sensors_truncated: bool,
    /// IPC counters, if reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc: Option<IpcCounters>,
    /// The sentinel's Landlock self-restriction (PL-100 WP0.7); `None` for
    /// a sentinel that predates the field or did not report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub landlock: Option<LandlockHealth>,
    /// Source coverage for sentinels that report it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub coverage: Option<SourceCoverage>,
    /// Counters of the findings file; `None` when the sentinel runs no
    /// findings export or predates the field, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub findings_export: Option<FindingsExportCounters>,
}

impl HealthReport {
    /// `true` when the report is older than `max_age` at `now`, or its
    /// timestamp is more than five seconds in the future. The bounded skew
    /// allowance tolerates small clock adjustments without trusting future data.
    #[must_use]
    pub fn is_stale(&self, now: OffsetDateTime, max_age: Duration) -> bool {
        let age = now - self.written_at;
        age < -time::Duration::seconds(5) || (age.is_positive() && age.unsigned_abs() > max_age)
    }

    /// Number of sensors in [`SensorHealthState::Degraded`].
    #[must_use]
    pub fn degraded_sensors(&self) -> usize {
        self.sensors
            .iter()
            .filter(|sensor| sensor.health == SensorHealthState::Degraded)
            .count()
    }

    /// Omitted registrations within this report. Consumers must still check
    /// source custody and report age before displaying current absence.
    #[must_use]
    pub fn missing_sensors(&self) -> Option<Vec<&str>> {
        let ids = self.expected_sensors.as_deref()?;
        let mut seen = std::collections::BTreeSet::new();
        if self.schema_version != SCHEMA_V1
            || self.sensors_truncated
            || !harw_types::dod_health::valid_sensor_inventory(ids)
            || self
                .sensors
                .iter()
                .any(|sensor| ids.binary_search(&sensor.id).is_err() || !seen.insert(&sensor.id))
        {
            return None;
        }
        Some(
            ids.iter()
                .filter(|id| !self.sensors.iter().any(|row| row.id == **id))
                .map(String::as_str)
                .collect(),
        )
    }

    /// A sensor which the owner switched off can still report its row. It is
    /// known, so it must not make the whole roster unknown.
    fn admit_unconfigured(&mut self) {
        let Some(ids) = &mut self.expected_sensors else {
            return;
        };
        if !harw_types::dod_health::valid_sensor_inventory(ids) {
            return;
        }
        for row in &self.sensors {
            let switched_off = row
                .detail
                .as_ref()
                .is_some_and(|detail| detail.configured == Some(false));
            if let Err(at) = ids.binary_search(&row.id)
                && switched_off
            {
                ids.insert(at, row.id.clone());
            }
        }
    }

    fn sanitized(mut self) -> Self {
        let label = |value: Option<String>| {
            value
                .map(|value| sanitize(&value, MAX_LABEL_BYTES, '?'))
                .filter(|value| !value.is_empty())
        };
        self.config_digest = label(self.config_digest);
        if let Some(coverage) = &mut self.coverage {
            let configured = self
                .config_digest
                .as_deref()
                .is_some_and(|text| text.parse::<harw_types::ContentDigest>().is_ok());
            coverage.listener_baseline = coverage
                .listener_baseline
                .filter(|row| row.consistent(configured));
        }
        self.profile = label(self.profile);
        self.sensors_truncated |= self.sensors.len() > MAX_SENSORS;
        self.sensors.truncate(MAX_SENSORS);
        self.admit_unconfigured();
        if self.missing_sensors().is_none() {
            self.expected_sensors = None;
        }
        for sensor in &mut self.sensors {
            sensor.id = sanitize(&sensor.id, MAX_LABEL_BYTES, '?');
            sensor.degrade_reason = sensor
                .degrade_reason
                .take()
                .map(|reason| sanitize(&reason, MAX_REASON_BYTES, ' '));
            sensor.detail = sensor.detail.take().map(SensorDetail::sanitized);
            let family = sensor.detail.as_ref().and_then(|detail| detail.family);
            sensor.health = admitted_state(sensor.health, family);
            let history = sensor
                .detail
                .as_mut()
                .and_then(|detail| detail.history.as_mut());
            for change in history.into_iter().flatten() {
                change.health = admitted_state(change.health, family);
            }
        }
        self
    }
}

/// Result of inspecting a health document, retaining only the version of an
/// unsupported document.
#[derive(Debug)]
pub enum HealthDocumentRead {
    /// No health export is present.
    Missing,
    /// The supported schema passed bounded decoding and sanitization.
    Supported(HealthReport),
    /// Only the version is available from this document.
    Unsupported {
        /// Exact positive producer version.
        version: NonZeroU32,
    },
}

impl HealthDocumentRead {
    pub(crate) fn into_report(self, path: &Path) -> Result<Option<HealthReport>, DodClientError> {
        match self {
            Self::Missing => Ok(None),
            Self::Supported(report) => Ok(Some(report)),
            Self::Unsupported { version } => Err(DodClientError::Parse {
                path: path.to_path_buf(),
                reason: format!("unsupported schema_version {version}"),
            }),
        }
    }
}

/// Reads the sentinel health report.
///
/// Returns `Ok(None)` when the file does not exist.
///
/// # Errors
/// [`DodClientError::Symlink`] / [`DodClientError::NotRegularFile`] when
/// the path is refused,
/// [`DodClientError::TooLarge`] beyond [`MAX_HEALTH_BYTES`],
/// [`DodClientError::Parse`] when the content does not match the schema and
/// [`DodClientError::Io`] for read failures.
pub fn read_health(path: &Path) -> Result<Option<HealthReport>, DodClientError> {
    read_health_document(path)?.into_report(path)
}

pub(crate) fn read_health_document(path: &Path) -> Result<HealthDocumentRead, DodClientError> {
    read_health_file(path, open_regular_nofollow(path)?)
}

pub(crate) fn read_health_file(
    path: &Path,
    opened: Option<OpenedFile>,
) -> Result<HealthDocumentRead, DodClientError> {
    let Some(OpenedFile { file, size, .. }) = opened else {
        return Ok(HealthDocumentRead::Missing);
    };
    let too_large = || DodClientError::TooLarge {
        path: path.to_path_buf(),
        limit: MAX_HEALTH_BYTES,
    };
    if size > MAX_HEALTH_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_HEALTH_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| DodClientError::io(path, error))?;
    if bytes.len() as u64 > MAX_HEALTH_BYTES {
        return Err(too_large());
    }
    if bytes
        .iter()
        .copied()
        .find(|byte| !byte.is_ascii_whitespace())
        != Some(b'{')
    {
        return Err(DodClientError::Parse {
            path: path.to_path_buf(),
            reason: "health document must be a JSON object".to_owned(),
        });
    }
    #[derive(Deserialize)]
    struct Header {
        schema_version: NonZeroU32,
    }
    let parse_error = |error: serde_json::Error| DodClientError::Parse {
        path: path.to_path_buf(),
        reason: sanitize(&error.to_string(), MAX_REASON_BYTES, ' '),
    };
    let header: Header = serde_json::from_slice(&bytes).map_err(&parse_error)?;
    if header.schema_version.get() != SCHEMA_V1 {
        return Ok(HealthDocumentRead::Unsupported {
            version: header.schema_version,
        });
    }
    let report: HealthReport = serde_json::from_slice(&bytes).map_err(parse_error)?;
    Ok(HealthDocumentRead::Supported(report.sanitized()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use time::format_description::well_known::Rfc3339;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const SAMPLE: &str = r#"{
        "schema_version": 1,
        "written_at": "2026-10-28T10:00:00Z",
        "config_digest": "ab12",
        "profile": "harw-jobs",
        "sensors": [
            {"id": "exec", "health": "bound", "last_ok_at": "2026-10-28T09:59:58Z", "readings_total": 12, "errors_total": 0},
            {"id": "cgroup\u001b", "health": "degraded", "degrade_reason": "retry budget\nexhausted", "readings_total": 3, "errors_total": 9},
            {"id": "tcp", "health": "hibernating"}
        ],
        "ipc": {"probes_connected": 1, "events_total": 40, "dropped_total": 2},
        "added_later": {"ignored": true}
    }"#;

    #[test]
    fn configured_inventory_is_independent_of_poll_results_and_never_partially_trusted()
    -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("health.json");
        let read = |expected: Vec<&str>| -> Result<HealthReport, Box<dyn std::error::Error>> {
            fs::write(
                &path,
                serde_json::to_vec(&serde_json::json!({
                    "schema_version": 1, "written_at": "2026-10-28T10:00:00Z",
                    "expected_sensors": expected,
                    "sensors": [{"id":"cpu-0", "health":"degraded"}],
                }))?,
            )?;
            read_health(&path)?.ok_or_else(|| "report".into())
        };
        let mut report = read(vec!["cpu-0", "listener-0"])?;
        assert_eq!(report.missing_sensors(), Some(vec!["listener-0"]));
        report.sensors_truncated = true;
        assert_eq!(report.missing_sensors(), None);
        report.sensors_truncated = false;
        report.expected_sensors = Some(vec!["listener-0".into()]);
        assert_eq!(report.missing_sensors(), None);
        // A switched-off sensor is known, an unexplained row is not.
        assert!(report.clone().sanitized().expected_sensors.is_none());
        report.sensors[0].detail = Some(serde_json::from_value(
            serde_json::json!({"configured": false}),
        )?);
        assert_eq!(
            report.sanitized().missing_sensors(),
            Some(vec!["listener-0"])
        );
        for invalid in [
            vec![],
            vec!["x"],
            vec!["cpu-0", "cpu-0"],
            vec!["cpu-0", "x\n"],
        ] {
            assert!(read(invalid)?.expected_sensors.is_none());
        }
        Ok(())
    }

    #[test]
    fn parses_sanitizes_and_tolerates_unknown_states() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("health.json");
        fs::write(&path, SAMPLE)?;
        let report = read_health(&path)?.ok_or("report expected")?;
        assert_eq!(report.schema_version, 1);
        assert_eq!(report.profile.as_deref(), Some("harw-jobs"));
        assert_eq!(report.sensors.len(), 3);
        assert_eq!(report.sensors[0].health, SensorHealthState::Bound);
        assert_eq!(
            report.sensors[0].last_ok_at,
            Some(OffsetDateTime::parse("2026-10-28T09:59:58Z", &Rfc3339)?)
        );
        assert_eq!(report.sensors[1].id, "cgroup?");
        assert_eq!(
            report.sensors[1].degrade_reason.as_deref(),
            Some("retry budget exhausted")
        );
        assert_eq!(report.sensors[2].health, SensorHealthState::Unknown);
        assert_eq!(report.sensors[2].readings_total, None);
        assert_eq!(report.degraded_sensors(), 1);
        assert_eq!(report.ipc.and_then(|ipc| ipc.dropped_total), Some(2));

        let now = OffsetDateTime::parse("2026-10-28T10:00:30Z", &Rfc3339)?;
        assert!(!report.is_stale(now, Duration::from_secs(60)));
        assert!(report.is_stale(now, Duration::from_secs(10)));

        let json = serde_json::to_string(&report)?;
        let again: HealthReport = serde_json::from_str(&json)?;
        assert_eq!(again, report);
        Ok(())
    }

    #[test]
    fn sensor_detail_is_bounded_and_unknown_stays_distinct_from_zero() -> TestResult {
        let history: Vec<_> = (0..MAX_SENSOR_HISTORY + 2)
            .map(|second| {
                serde_json::json!({
                    "at": format!("2026-10-28T09:59:{second:02}Z"),
                    "health": "degraded", "degrade_reason": "gave\nup",
                })
            })
            .collect();
        let report: HealthReport = serde_json::from_value(serde_json::json!({
            "schema_version": 1, "written_at": "2026-10-28T10:00:00Z",
            "sensors": [
                {"id": "cpu-0", "health": "bound", "detail": {
                    "family": "cpu", "capability": "read-proc-stat", "configured": true,
                    "provenance": "procfs", "last_poll_at": "2026-10-28T09:59:59Z",
                    "dropped_total": 0, "history": history, "later": 1,
                }},
                {"id": "next", "health": "bound", "detail": {
                    "family": "quantum", "provenance": "satellite", "capability": "a b",
                    "last_poll_at": null,
                }},
                {"id": "broken", "health": "bound", "detail": {"dropped_total": -1}},
                {"id": "legacy", "health": "bound"},
            ],
        }))?;
        let report = report.sanitized();
        let [cpu, next, broken, legacy] = report.sensors.as_slice() else {
            return Err("four rows expected".into());
        };
        let cpu = cpu.detail.as_ref().ok_or("detail expected")?;
        assert_eq!(cpu.family, Some(SensorFamily::Cpu));
        assert_eq!(cpu.capability.as_deref(), Some("read-proc-stat"));
        assert_eq!(cpu.configured, Some(true));
        assert_eq!(cpu.provenance, Some(SensorProvenance::Procfs));
        assert_eq!(
            cpu.last_poll_at,
            Some(OffsetDateTime::parse("2026-10-28T09:59:59Z", &Rfc3339)?)
        );
        assert_eq!(cpu.dropped_total, Some(0));
        let kept = cpu.history.as_ref().ok_or("history expected")?;
        assert_eq!(kept.len(), MAX_SENSOR_HISTORY);
        assert_eq!(
            kept.first().map(|change| change.at),
            Some(OffsetDateTime::parse("2026-10-28T09:59:02Z", &Rfc3339)?)
        );
        assert!(
            kept.iter()
                .all(|change| change.degrade_reason.as_deref() == Some("gave up"))
        );
        let next = next.detail.as_ref().ok_or("detail expected")?;
        assert_eq!(next.family, Some(SensorFamily::Unknown));
        assert_eq!(next.provenance, Some(SensorProvenance::Unknown));
        assert_eq!(next.capability, None);
        assert_eq!(next.configured, None);
        assert_eq!(next.last_poll_at, None);
        assert_eq!(next.dropped_total, None);
        assert_eq!(next.history, None);
        assert_eq!(broken.detail, None);
        assert_eq!(legacy.detail, None);

        let again: HealthReport = serde_json::from_str(&serde_json::to_string(&report)?)?;
        assert_eq!(again, report);
        Ok(())
    }

    /// Missing hardware is neutral for the two hardware families only. A
    /// security sensor, or a row without a family, cannot hide behind it.
    #[test]
    fn only_hardware_rows_may_report_missing_hardware() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("health.json");
        let row = |id: &str, family: Option<&str>| {
            serde_json::json!({
                "id": id, "health": "not_present", "readings_total": 0, "errors_total": 0,
                "detail": {"family": family, "history": [
                    {"at": "2026-10-28T09:59:00Z", "health": "not_present"},
                ]},
            })
        };
        let mut thermal = row("thermal-0", Some("thermal"));
        thermal["degrade_reason"] = "virtual_machine".into();
        fs::write(
            &path,
            serde_json::to_vec(&serde_json::json!({
                "schema_version": 1, "written_at": "2026-10-28T10:00:00Z",
                "sensors": [
                    thermal,
                    row("gpu-0", Some("gpu")),
                    row("listener-0", Some("network")),
                    row("audit-auth-ipc", Some("probe")),
                    row("other", None),
                    {"id": "no-detail", "health": "not_present"},
                    {"id": "newer", "health": "hibernating"},
                ],
            }))?,
        )?;
        let report = read_health(&path)?.ok_or("report expected")?;
        assert_eq!(report.degraded_sensors(), 0);
        assert_eq!(
            report.sensors[0].degrade_reason.as_deref(),
            Some("virtual_machine")
        );
        assert_eq!(report.sensors[1].degrade_reason, None);
        for (index, sensor) in report.sensors.iter().enumerate() {
            let expected = if index < 2 {
                SensorHealthState::NotPresent
            } else {
                SensorHealthState::Unknown
            };
            assert_eq!(sensor.health, expected, "{}", sensor.id);
            for change in sensor
                .detail
                .iter()
                .flat_map(|detail| detail.history.iter().flatten())
            {
                assert_eq!(change.health, expected, "{}", sensor.id);
            }
        }
        assert_eq!(
            serde_json::to_value(SensorHealthState::NotPresent)?,
            "not_present"
        );
        let again: HealthReport = serde_json::from_str(&serde_json::to_string(&report)?)?;
        assert_eq!(again, report);
        Ok(())
    }

    #[test]
    fn reads_rejected_peers_and_ignores_the_windowed_sentinel_objects() -> TestResult {
        // PL-100 WP0.5/WP0.12/WP0.13: newer sentinels add `peers_rejected_total`
        // and the `ring`, `windows` and `spool` objects (additive, schema 1).
        let newer = r#"{
            "schema_version": 1,
            "written_at": "2026-10-28T10:00:00Z",
            "ipc": {"probes_connected": 2, "events_total": 7, "dropped_total": 1,
                    "peers_rejected_total": 3, "events_last_cycle": 1},
            "ring": {"overflow_events_total": 4},
            "windows": {"last_cycle_ms": 5000, "last_60s_ms": null},
            "spool": {"state": "ok"}
        }"#;
        let report: HealthReport = serde_json::from_str(newer)?;
        assert_eq!(report.ipc.and_then(|ipc| ipc.peers_rejected_total), Some(3));
        assert_eq!(report.ipc.and_then(|ipc| ipc.events_total), Some(7));
        let older: HealthReport = serde_json::from_str(SAMPLE)?;
        assert_eq!(older.ipc.and_then(|ipc| ipc.peers_rejected_total), None);
        Ok(())
    }

    /// PL-100 WP1: the sentinel reports discarded probe messages as
    /// `ipc.decode_errors_total`; older files leave it unknown.
    #[test]
    fn legacy_ipc_omission_is_distinct_from_a_reported_zero() -> TestResult {
        let newer = r#"{
            "schema_version": 1,
            "written_at": "2026-10-28T10:00:00Z",
            "ipc": {"probes_connected": 1, "events_total": 9, "dropped_total": 0,
                    "peers_rejected_total": 0, "decode_errors_total": 4}
        }"#;
        let report: HealthReport = serde_json::from_str(newer)?;
        assert_eq!(report.ipc.and_then(|ipc| ipc.decode_errors_total), Some(4));
        let older: HealthReport = serde_json::from_str(SAMPLE)?;
        assert_eq!(older.ipc.and_then(|ipc| ipc.decode_errors_total), None);
        assert_eq!(report.ipc.and_then(|ipc| ipc.dropped_total), Some(0));
        let json = serde_json::to_string(&report)?;
        let again: HealthReport = serde_json::from_str(&json)?;
        assert_eq!(again.ipc.and_then(|ipc| ipc.decode_errors_total), Some(4));
        Ok(())
    }

    /// A missing findings export, an unreported counter and a real zero stay
    /// three different things.
    #[test]
    fn findings_export_omission_is_distinct_from_a_reported_zero() -> TestResult {
        let with = |object: &str| {
            serde_json::from_str::<HealthReport>(&format!(
                r#"{{"schema_version": 1, "written_at": "2026-10-28T10:00:00Z",
                    "findings_export": {object}}}"#
            ))
        };
        let full = with(r#"{"written_total": 12, "lost_total": 1, "failures_total": 2}"#)?;
        assert_eq!(
            full.findings_export,
            Some(FindingsExportCounters {
                written_total: Some(12),
                lost_total: Some(1),
                failures_total: Some(2),
            })
        );
        let partial = with(r#"{"lost_total": 0}"#)?;
        assert_eq!(
            partial.findings_export,
            Some(FindingsExportCounters {
                written_total: None,
                lost_total: Some(0),
                failures_total: None,
            })
        );
        assert_eq!(with("null")?.findings_export, None);
        let older: HealthReport = serde_json::from_str(SAMPLE)?;
        assert_eq!(older.findings_export, None);
        for report in [full, partial, older] {
            let again: HealthReport = serde_json::from_str(&serde_json::to_string(&report)?)?;
            assert_eq!(again.findings_export, report.findings_export);
        }
        Ok(())
    }

    /// PL-100 WP0.7: the Landlock object is read with its outcome and ABI
    /// levels; older files without it and unknown outcomes stay readable.
    #[test]
    fn reads_the_landlock_outcome_and_tolerates_its_absence() -> TestResult {
        let newer = r#"{
            "schema_version": 1,
            "written_at": "2026-10-28T10:00:00Z",
            "landlock": {"outcome": "partially_enforced", "requested_abi": 1, "effective_abi": 3}
        }"#;
        let report: HealthReport = serde_json::from_str(newer)?;
        let landlock = report.landlock.ok_or("landlock expected")?;
        assert_eq!(landlock.outcome, LandlockOutcome::PartiallyEnforced);
        assert_eq!(landlock.requested_abi, Some(1));
        assert_eq!(landlock.effective_abi, Some(3));
        assert!(!landlock.outcome.is_degraded());

        let degraded = r#"{
            "schema_version": 1,
            "written_at": "2026-10-28T10:00:00Z",
            "landlock": {"outcome": "not_enforced", "requested_abi": 1, "effective_abi": null}
        }"#;
        let report: HealthReport = serde_json::from_str(degraded)?;
        let landlock = report.landlock.ok_or("landlock expected")?;
        assert!(landlock.outcome.is_degraded());
        assert_eq!(landlock.effective_abi, None);

        let future = r#"{
            "schema_version": 1,
            "written_at": "2026-10-28T10:00:00Z",
            "landlock": {"outcome": "enforced_with_audit"}
        }"#;
        let report: HealthReport = serde_json::from_str(future)?;
        let landlock = report.landlock.ok_or("landlock expected")?;
        assert_eq!(landlock.outcome, LandlockOutcome::Unknown);
        assert!(!landlock.outcome.is_degraded());
        assert_eq!(landlock.requested_abi, None);

        // A `landlock` object without an outcome, or with a null one, reads
        // as unknown instead of failing the whole report.
        for partial in [
            r#"{"schema_version": 1, "written_at": "2026-10-28T10:00:00Z", "landlock": {}}"#,
            r#"{"schema_version": 1, "written_at": "2026-10-28T10:00:00Z",
                "landlock": {"outcome": null, "requested_abi": 2}}"#,
        ] {
            let report: HealthReport = serde_json::from_str(partial)?;
            let landlock = report.landlock.ok_or("landlock expected")?;
            assert_eq!(landlock.outcome, LandlockOutcome::Unknown);
            assert!(!landlock.outcome.is_degraded());
        }
        assert_eq!(LandlockOutcome::default(), LandlockOutcome::Unknown);

        let explicit_null =
            r#"{"schema_version": 1, "written_at": "2026-10-28T10:00:00Z", "landlock": null}"#;
        let report: HealthReport = serde_json::from_str(explicit_null)?;
        assert_eq!(report.landlock, None);
        let older: HealthReport = serde_json::from_str(SAMPLE)?;
        assert_eq!(older.landlock, None);

        let json = serde_json::to_string(&serde_json::from_str::<HealthReport>(newer)?)?;
        let again: HealthReport = serde_json::from_str(&json)?;
        assert_eq!(
            again.landlock.map(|landlock| landlock.outcome),
            Some(LandlockOutcome::PartiallyEnforced)
        );
        Ok(())
    }

    #[test]
    fn health_freshness_bounds_past_age_and_future_clock_skew() -> TestResult {
        let report: HealthReport = serde_json::from_str(SAMPLE)?;
        let max_age = Duration::from_secs(60);
        for (offset_seconds, stale) in [
            (-3600, true),
            (-6, true),
            (-5, false),
            (0, false),
            (60, false),
            (61, true),
        ] {
            let now = report.written_at + time::Duration::seconds(offset_seconds);
            assert_eq!(
                report.is_stale(now, max_age),
                stale,
                "offset {offset_seconds}"
            );
        }
        // An enormous age allowance must still reject future-dated reports.
        assert!(report.is_stale(report.written_at - time::Duration::hours(1), Duration::MAX));
        assert!(!report.is_stale(report.written_at + time::Duration::hours(1), Duration::MAX));
        Ok(())
    }

    #[test]
    fn missing_is_none_and_hostile_files_are_refused() -> TestResult {
        let dir = tempfile::tempdir()?;
        assert!(read_health(&dir.path().join("health.json"))?.is_none());

        let target = dir.path().join("real.json");
        fs::write(&target, SAMPLE)?;
        let link = dir.path().join("link.json");
        std::os::unix::fs::symlink(&target, &link)?;
        assert!(matches!(
            read_health(&link),
            Err(DodClientError::Symlink { .. })
        ));

        let big = dir.path().join("big.json");
        fs::write(&big, vec![b' '; usize::try_from(MAX_HEALTH_BYTES)? + 1])?;
        assert!(matches!(
            read_health(&big),
            Err(DodClientError::TooLarge { .. })
        ));

        let broken = dir.path().join("broken.json");
        fs::write(&broken, "{\"schema_version\": 1}")?;
        assert!(matches!(
            read_health(&broken),
            Err(DodClientError::Parse { .. })
        ));
        let zero = dir.path().join("zero.json");
        fs::write(
            &zero,
            r#"{"schema_version":0,"written_at":"2026-10-28T10:00:00Z"}"#,
        )?;
        assert!(matches!(
            read_health(&zero),
            Err(DodClientError::Parse { .. })
        ));
        Ok(())
    }

    #[test]
    fn unsupported_schema_preserves_only_the_header() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("health.json");
        fs::write(
            &path,
            r#"{"schema_version":12,"written_at":{},"sensors":"changed layout"}"#,
        )?;
        assert!(matches!(
            read_health_document(&path)?,
            HealthDocumentRead::Unsupported { version } if version.get() == 12
        ));
        assert!(matches!(
            read_health(&path),
            Err(DodClientError::Parse { .. })
        ));

        for invalid in [
            r#"{"written_at":"2026-10-28T10:00:00Z"}"#,
            r#"{"schema_version":0}"#,
            r#"{"schema_version":"12"}"#,
            r#"{"schema_version":12,"schema_version":1}"#,
            r#"{"schema_version":4294967296}"#,
            "[12]",
        ] {
            fs::write(&path, invalid)?;
            assert!(matches!(
                read_health_document(&path),
                Err(DodClientError::Parse { .. })
            ));
        }
        Ok(())
    }

    #[test]
    fn sensor_list_is_capped() -> TestResult {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("health.json");
        let sensors: Vec<String> = (0..MAX_SENSORS + 5)
            .map(|i| format!(r#"{{"id":"s{i}","health":"bound"}}"#))
            .collect();
        fs::write(
            &path,
            format!(
                r#"{{"schema_version":1,"written_at":"2026-10-28T10:00:00Z","sensors":[{}]}}"#,
                sensors.join(",")
            ),
        )?;
        let report = read_health(&path)?.ok_or("report expected")?;
        assert_eq!(report.sensors.len(), MAX_SENSORS);
        assert!(report.sensors_truncated);
        Ok(())
    }
}
