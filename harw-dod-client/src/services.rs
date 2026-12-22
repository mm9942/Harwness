//! Per-service readiness: for every Harw-DoD service five separate facts,
//! installed, configured, running, ready and admitted.
//!
//! [`ServiceReport::build`] is pure. It takes a [`DodStatus`], the unit
//! states of [`SERVICE_UNITS`] ([`crate::units::unit_states_for`]) and what
//! the caller learned from its own side-effect-free probes.
//!
//! The facts are independent: running never implies ready, ready never
//! implies admitted, and evidence that cannot be read is
//! [`StageState::Unknown`], never yes or no. Nothing here connects to a
//! service. The report is for display only; no permission may be derived
//! from it.

use std::fs;
use std::io;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use crate::config::ConfigReport;
use crate::fsio::sanitize;
use crate::health::{HealthReport, SensorHealthState};
use crate::status::{DodStatus, ExportState};
use crate::units::{UnitState, UnitStatus};

/// The units behind the report, in query order.
pub const SERVICE_UNITS: [&str; 13] = [
    "harw-sentinel.service",
    "harw-probe-fs.service",
    "harw-probe-bpf.service",
    "harw-probe-netlink.service",
    "harw-escalator.socket",
    "harw-escalator.service",
    "harw-warden.socket",
    "harw-warden.service",
    "harw-dod-owner.service",
    "harw-owner-terminal.service",
    "harw-owner-commands.service",
    "harw-isolated-terminal.service",
    "harw-isolated-commands.service",
];

/// Longest kept detail text, in bytes.
const MAX_DETAIL_BYTES: usize = 256;

/// The sentinel's health row of the netlink audit probe.
const NETLINK_SENSOR_ID: &str = "audit-auth-ipc";

const NOT_INSTALLED: &str = "not installed";
const NOT_RUNNING: &str = "service not running";
const UNNAMED_PROBE: &str = "health counts connections but does not name the probe";
const NOT_CONTACTED: &str = "not contacted by this report";
const PEER_PER_CONNECTION: &str = "the peer is checked per connection";

/// One of the five facts of a service.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceStage {
    /// The unit files are known to systemd.
    Installed,
    /// The service is set up to be used.
    Configured,
    /// The service runs.
    Running,
    /// The service can do its work.
    Ready,
    /// The asking side is accepted by the service.
    Admitted,
}

impl ServiceStage {
    /// All stages, in order.
    pub const ALL: [Self; 5] = [
        Self::Installed,
        Self::Configured,
        Self::Running,
        Self::Ready,
        Self::Admitted,
    ];

    /// Stable lowercase name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Installed => "installed",
            Self::Configured => "configured",
            Self::Running => "running",
            Self::Ready => "ready",
            Self::Admitted => "admitted",
        }
    }
}

/// The answer for one stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StageState {
    /// Established.
    Yes,
    /// Established as not the case.
    No,
    /// The evidence does not decide it.
    Unknown,
    /// The stage does not exist for this service.
    NotApplicable,
}

impl StageState {
    /// Stable short name used in [`ServiceReport::table`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Unknown => "unknown",
            Self::NotApplicable => "n/a",
        }
    }
}

/// One stage answer with the reason for it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StageFact {
    /// The answer.
    pub state: StageState,
    /// Sanitized, bounded explanation; may be empty.
    pub detail: String,
}

impl StageFact {
    /// A fact with `detail` sanitized and cut to 256 bytes.
    #[must_use]
    pub fn new(state: StageState, detail: impl Into<String>) -> Self {
        Self {
            state,
            detail: sanitize(&detail.into(), MAX_DETAIL_BYTES, ' '),
        }
    }
}

/// What a caller's probe of an owner service or isolated launcher established.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceProbe {
    /// Whether the service answered as ready.
    pub ready: StageFact,
    /// Whether the service accepts the asking side.
    pub admitted: StageFact,
}

impl ServiceProbe {
    /// No probe was made, for `reason`: both facts are unknown.
    #[must_use]
    pub fn not_asked(reason: &str) -> Self {
        Self {
            ready: StageFact::new(StageState::Unknown, reason),
            admitted: StageFact::new(StageState::Unknown, reason),
        }
    }
}

/// Whether a guard file is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePresence {
    /// A regular file.
    Present,
    /// Nothing at the path.
    Absent,
    /// Not checkable, or something other than a regular file.
    Unknown,
}

impl FilePresence {
    /// Looks at `path` without following a final symlink.
    #[must_use]
    pub fn of(path: &Path) -> Self {
        match fs::symlink_metadata(path) {
            Ok(meta) if meta.is_file() => Self::Present,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::Absent,
            Ok(_) | Err(_) => Self::Unknown,
        }
    }
}

/// The caller's evidence about one owner service or isolated launcher.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OwnerServiceInputs {
    /// Whether the service is configured.
    pub configured: StageFact,
    /// What probing it established.
    pub probe: ServiceProbe,
}

/// Inputs of [`ServiceReport::build`].
#[derive(Debug, Clone)]
pub struct ServiceInputs<'a> {
    /// The suite snapshot (config, health, export source).
    pub status: &'a DodStatus,
    /// States of [`SERVICE_UNITS`]; a unit missing here counts as unknown.
    pub units: &'a [UnitState],
    /// Time the health report is judged against.
    pub now: OffsetDateTime,
    /// Oldest health report that still counts as current.
    pub health_max_age: Duration,
    /// The escalator's guard file.
    pub escalator_flag: FilePresence,
    /// The Warden's guard file.
    pub warden_flag: FilePresence,
    /// `harw-dod-owner`.
    pub dod_owner: OwnerServiceInputs,
    /// `harw-owner-terminal`.
    pub owner_terminal: OwnerServiceInputs,
    /// `harw-owner-commands`.
    pub owner_commands: OwnerServiceInputs,
    /// `harw-isolated-terminal`.
    pub isolated_terminal: OwnerServiceInputs,
    /// `harw-isolated-commands`.
    pub isolated_commands: OwnerServiceInputs,
}

/// The five facts of one service.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRow {
    /// Service name without unit suffix, e.g. `harw-sentinel`.
    pub service: String,
    /// See [`ServiceStage::Installed`].
    pub installed: StageFact,
    /// See [`ServiceStage::Configured`].
    pub configured: StageFact,
    /// See [`ServiceStage::Running`].
    pub running: StageFact,
    /// See [`ServiceStage::Ready`].
    pub ready: StageFact,
    /// See [`ServiceStage::Admitted`].
    pub admitted: StageFact,
}

impl ServiceRow {
    /// The fact of `stage`.
    #[must_use]
    pub const fn stage(&self, stage: ServiceStage) -> &StageFact {
        match stage {
            ServiceStage::Installed => &self.installed,
            ServiceStage::Configured => &self.configured,
            ServiceStage::Running => &self.running,
            ServiceStage::Ready => &self.ready,
            ServiceStage::Admitted => &self.admitted,
        }
    }

    /// A service that is not installed neither runs nor is ready.
    fn without_uninstalled_activity(mut self) -> Self {
        if self.installed.state == StageState::No {
            self.running = StageFact::new(StageState::No, NOT_INSTALLED);
            self.ready = StageFact::new(StageState::No, NOT_INSTALLED);
        }
        self
    }
}

/// The per-service readiness report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceReport {
    /// One row per service, in display order.
    pub services: Vec<ServiceRow>,
}

impl ServiceReport {
    /// Derives every row from `inputs`.
    #[must_use]
    pub fn build(inputs: &ServiceInputs<'_>) -> Self {
        let (netlink_ready, netlink_admitted) = netlink_facts(inputs);
        let services = vec![
            sentinel_row(inputs),
            probe_row(
                inputs,
                "harw-probe-fs",
                unnamed_probe_ready(inputs),
                StageFact::new(StageState::Unknown, UNNAMED_PROBE),
            ),
            probe_row(
                inputs,
                "harw-probe-bpf",
                unnamed_probe_ready(inputs),
                StageFact::new(StageState::Unknown, UNNAMED_PROBE),
            ),
            probe_row(
                inputs,
                "harw-probe-netlink",
                netlink_ready,
                netlink_admitted,
            ),
            socket_row(inputs, "harw-escalator", inputs.escalator_flag),
            socket_row(inputs, "harw-warden", inputs.warden_flag),
            owner_row(inputs, "harw-dod-owner", &inputs.dod_owner),
            owner_row(inputs, "harw-owner-terminal", &inputs.owner_terminal),
            owner_row(inputs, "harw-owner-commands", &inputs.owner_commands),
            owner_row(inputs, "harw-isolated-terminal", &inputs.isolated_terminal),
            owner_row(inputs, "harw-isolated-commands", &inputs.isolated_commands),
        ];
        Self { services }
    }

    /// Plain-text rendering: one line per service, followed by the reasons
    /// of its stages that are no or unknown.
    #[must_use]
    pub fn table(&self) -> String {
        let mut out = String::from("service readiness:");
        for row in &self.services {
            let pairs: Vec<String> = ServiceStage::ALL
                .iter()
                .map(|stage| format!("{}={}", stage.as_str(), row.stage(*stage).state.as_str()))
                .collect();
            out.push_str(&format!("\n  {:<24} {}", row.service, pairs.join(" ")));
            for stage in ServiceStage::ALL {
                let fact = row.stage(stage);
                if matches!(fact.state, StageState::No | StageState::Unknown)
                    && !fact.detail.is_empty()
                {
                    out.push_str(&format!("\n    {}: {}", stage.as_str(), fact.detail));
                }
            }
        }
        out
    }
}

fn find_unit<'a>(inputs: &ServiceInputs<'a>, name: &str) -> Option<&'a UnitState> {
    inputs.units.iter().find(|unit| unit.unit == name)
}

/// Why systemd gave no answer for `unit`.
fn unanswered(unit: Option<&UnitState>) -> String {
    match unit.map(|unit| &unit.status) {
        Some(UnitStatus::NotAvailable) => "systemctl is not available".to_owned(),
        Some(UnitStatus::Unknown { reason }) => reason.clone(),
        Some(UnitStatus::Reported { .. }) | None => "unit was not queried".to_owned(),
    }
}

fn installed_fact(unit: Option<&UnitState>) -> StageFact {
    match unit.and_then(UnitState::is_installed) {
        Some(true) => StageFact::new(StageState::Yes, ""),
        Some(false) => StageFact::new(StageState::No, "no unit file"),
        None => StageFact::new(StageState::Unknown, unanswered(unit)),
    }
}

fn running_fact(unit: Option<&UnitState>) -> StageFact {
    match unit.map(|unit| &unit.status) {
        Some(UnitStatus::Reported {
            active_state,
            sub_state,
            ..
        }) => {
            if active_state == "active" {
                StageFact::new(StageState::Yes, sub_state.as_str())
            } else {
                StageFact::new(StageState::No, format!("unit is {active_state}"))
            }
        }
        Some(UnitStatus::NotAvailable | UnitStatus::Unknown { .. }) | None => {
            StageFact::new(StageState::Unknown, unanswered(unit))
        }
    }
}

/// `ready`, unless the service does not run.
fn ready_while_running(running: &StageFact, ready: StageFact) -> StageFact {
    if running.state == StageState::No {
        StageFact::new(StageState::No, NOT_RUNNING)
    } else {
        ready
    }
}

/// The health report, only from the verified export and only while current.
fn current_health<'a>(inputs: &ServiceInputs<'a>) -> Option<&'a HealthReport> {
    let status: &'a DodStatus = inputs.status;
    status
        .health
        .as_ref()
        .filter(|_| status.export_verified())
        .filter(|report| !report.is_stale(inputs.now, inputs.health_max_age))
}

fn sentinel_configured(config: &ConfigReport) -> StageFact {
    match config {
        ConfigReport::Valid {
            active_profile: Some(profile),
            ..
        } => StageFact::new(StageState::Yes, profile.id.as_str()),
        ConfigReport::Valid {
            active_profile: None,
            ..
        } => StageFact::new(StageState::No, "no active profile"),
        ConfigReport::Missing { .. } => StageFact::new(StageState::No, "no system configuration"),
        ConfigReport::Invalid { reason, .. } => {
            StageFact::new(StageState::No, format!("invalid configuration: {reason}"))
        }
        ConfigReport::Untrusted { reason, .. } => {
            StageFact::new(StageState::No, format!("untrusted configuration: {reason}"))
        }
        ConfigReport::Unreadable { reason, .. } => StageFact::new(
            StageState::Unknown,
            format!("unreadable configuration: {reason}"),
        ),
    }
}

fn sentinel_ready(inputs: &ServiceInputs<'_>) -> StageFact {
    let status = inputs.status;
    if !status.export_verified() {
        return StageFact::new(StageState::Unknown, "health export is not verified");
    }
    match (&status.health, &status.health_export) {
        (Some(report), _) if report.is_stale(inputs.now, inputs.health_max_age) => {
            StageFact::new(StageState::No, "health report is stale")
        }
        (Some(_), _) => StageFact::new(StageState::Yes, "health report is current"),
        (None, ExportState::Missing) => StageFact::new(StageState::No, "no health report"),
        (None, ExportState::Unreadable { reason }) => {
            StageFact::new(StageState::Unknown, reason.as_str())
        }
        (None, ExportState::Readable) => {
            StageFact::new(StageState::Unknown, "no health report was interpreted")
        }
    }
}

fn sentinel_row(inputs: &ServiceInputs<'_>) -> ServiceRow {
    let unit = find_unit(inputs, "harw-sentinel.service");
    let running = running_fact(unit);
    let ready = ready_while_running(&running, sentinel_ready(inputs));
    ServiceRow {
        service: "harw-sentinel".to_owned(),
        installed: installed_fact(unit),
        configured: sentinel_configured(&inputs.status.config),
        running,
        ready,
        admitted: StageFact::new(StageState::NotApplicable, ""),
    }
    .without_uninstalled_activity()
}

/// Readiness of a probe the health report only counts, never names.
fn unnamed_probe_ready(inputs: &ServiceInputs<'_>) -> StageFact {
    let connected = current_health(inputs)
        .and_then(|report| report.ipc)
        .and_then(|ipc| ipc.probes_connected);
    if connected == Some(0) {
        StageFact::new(StageState::No, "the sentinel reports no connected probe")
    } else {
        StageFact::new(StageState::Unknown, UNNAMED_PROBE)
    }
}

/// `(ready, admitted)` of the netlink probe from its health row.
fn netlink_facts(inputs: &ServiceInputs<'_>) -> (StageFact, StageFact) {
    use StageState::{No, Unknown, Yes};
    let row = current_health(inputs).and_then(|report| {
        report
            .sensors
            .iter()
            .find(|sensor| sensor.id == NETLINK_SENSOR_ID)
    });
    let (ready, admitted, detail) = match row.map(|row| (row.health, row.degrade_reason.as_deref()))
    {
        Some((SensorHealthState::Bound, _)) => (Yes, Yes, "the audit probe row is bound"),
        Some((SensorHealthState::Degraded, Some("unsupported"))) => {
            (No, No, "the sentinel does not admit the probe account")
        }
        Some((SensorHealthState::Degraded, Some("stale"))) => {
            (Unknown, Yes, "no recent authentication evidence")
        }
        Some((SensorHealthState::Degraded, Some("probe_degraded"))) => {
            (No, Yes, "the probe reported degradation")
        }
        _ => (
            Unknown,
            Unknown,
            "no conclusive audit probe row in a verified, current health report",
        ),
    };
    (
        StageFact::new(ready, detail),
        StageFact::new(admitted, detail),
    )
}

fn probe_row(
    inputs: &ServiceInputs<'_>,
    name: &str,
    ready: StageFact,
    admitted: StageFact,
) -> ServiceRow {
    let unit = find_unit(inputs, &format!("{name}.service"));
    let configured = match unit.and_then(UnitState::unit_file_state) {
        Some(state @ ("enabled" | "enabled-runtime" | "static")) => {
            StageFact::new(StageState::Yes, state)
        }
        Some(state @ ("disabled" | "masked")) => {
            StageFact::new(StageState::No, format!("unit file is {state}"))
        }
        Some(state) => StageFact::new(StageState::Unknown, format!("unit file is {state}")),
        None => StageFact::new(StageState::Unknown, "no unit file state reported"),
    };
    let running = running_fact(unit);
    let ready = ready_while_running(&running, ready);
    ServiceRow {
        service: name.to_owned(),
        installed: installed_fact(unit),
        configured,
        running,
        ready,
        admitted,
    }
    .without_uninstalled_activity()
}

/// A socket-activated service: both units count, and neither is contacted.
fn socket_row(inputs: &ServiceInputs<'_>, name: &str, flag: FilePresence) -> ServiceRow {
    let socket = find_unit(inputs, &format!("{name}.socket"));
    let service = find_unit(inputs, &format!("{name}.service"));
    let socket_installed = installed_fact(socket);
    let service_installed = installed_fact(service);
    let installed = match (socket_installed.state, service_installed.state) {
        (StageState::Yes, StageState::Yes) => socket_installed,
        (StageState::No, _) => StageFact::new(StageState::No, "no socket unit file"),
        (_, StageState::No) => StageFact::new(StageState::No, "no service unit file"),
        (StageState::Unknown, _) => socket_installed,
        _ => service_installed,
    };
    let configured = match flag {
        FilePresence::Present => StageFact::new(StageState::Yes, "guard file present"),
        FilePresence::Absent => StageFact::new(StageState::No, "guard file absent"),
        FilePresence::Unknown => {
            StageFact::new(StageState::Unknown, "guard file cannot be checked")
        }
    };
    let socket_running = running_fact(socket);
    let mut running = running_fact(service);
    let ready = if socket_running.state == StageState::No && running.state == StageState::No {
        StageFact::new(StageState::No, "neither socket nor service is active")
    } else {
        StageFact::new(StageState::Unknown, NOT_CONTACTED)
    };
    if socket_running.state == StageState::Yes && running.state == StageState::No {
        running = StageFact::new(StageState::No, "socket listening, service not started");
    }
    ServiceRow {
        service: name.to_owned(),
        installed,
        configured,
        running,
        ready,
        admitted: StageFact::new(StageState::Unknown, PEER_PER_CONNECTION),
    }
    .without_uninstalled_activity()
}

fn owner_row(inputs: &ServiceInputs<'_>, name: &str, owner: &OwnerServiceInputs) -> ServiceRow {
    let unit = find_unit(inputs, &format!("{name}.service"));
    let running = running_fact(unit);
    let ready = ready_while_running(&running, owner.probe.ready.clone());
    ServiceRow {
        service: name.to_owned(),
        installed: installed_fact(unit),
        configured: owner.configured.clone(),
        running,
        ready,
        admitted: owner.probe.admitted.clone(),
    }
    .without_uninstalled_activity()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ActiveProfile, ProfileScope};
    use crate::paths::ExportSource;
    use crate::status::{DodClientContext, status};
    use crate::units::unit_states_for;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    const MAX_AGE: Duration = Duration::from_secs(60);

    /// A snapshot of an empty host; the system configuration is unreadable
    /// so that nothing depends on who owns the temporary directory.
    fn empty_host() -> Result<DodStatus, Box<dyn std::error::Error>> {
        let root = tempfile::tempdir()?;
        let mut ctx = DodClientContext::new(root.path().join("home"), OffsetDateTime::UNIX_EPOCH);
        ctx.system_export_dir = root.path().join("no-system-export");
        ctx.libexec_dir = root.path().join("no-libexec");
        ctx.warden_flag = root.path().join("warden.enable");
        ctx.search_path = None;
        ctx.config_path = Some(root.path().join("absent").join("config.toml"));
        let mut snapshot = status(&ctx);
        snapshot.config = ConfigReport::Unreadable {
            path: root.path().join("config.toml"),
            reason: "permission denied".to_owned(),
        };
        Ok(snapshot)
    }

    /// A verified host with a valid profile and a health report written at
    /// the epoch.
    fn observed_host(sensors: serde_json::Value) -> Result<DodStatus, Box<dyn std::error::Error>> {
        let mut snapshot = empty_host()?;
        snapshot.export_paths.source = ExportSource::System;
        snapshot.config = ConfigReport::Valid {
            path: "/etc/harw-dod/config.toml".into(),
            config_digest: "ab12".to_owned(),
            active_profile: Some(ActiveProfile {
                id: "harw-jobs".to_owned(),
                scope: ProfileScope::Host,
                sensors: Vec::new(),
                egress_allow_cidrs: 0,
            }),
        };
        snapshot.health = Some(serde_json::from_value(serde_json::json!({
            "schema_version": 1,
            "written_at": "1970-01-01T00:00:00Z",
            "sensors": sensors,
            "ipc": {"probes_connected": 1},
        }))?);
        snapshot.health_export = ExportState::Readable;
        Ok(snapshot)
    }

    fn unit(name: &str, active: &str) -> UnitState {
        UnitState {
            unit: name.to_owned(),
            status: UnitStatus::Reported {
                active_state: active.to_owned(),
                sub_state: "x".to_owned(),
                unit_file_state: Some("enabled".to_owned()),
            },
        }
    }

    fn all_active() -> Vec<UnitState> {
        SERVICE_UNITS
            .iter()
            .map(|name| unit(name, "active"))
            .collect()
    }

    fn owner(probe: ServiceProbe) -> OwnerServiceInputs {
        OwnerServiceInputs {
            configured: StageFact::new(StageState::Yes, ""),
            probe,
        }
    }

    fn inputs<'a>(status: &'a DodStatus, units: &'a [UnitState]) -> ServiceInputs<'a> {
        let unasked = || owner(ServiceProbe::not_asked("not asked"));
        ServiceInputs {
            status,
            units,
            now: OffsetDateTime::UNIX_EPOCH,
            health_max_age: MAX_AGE,
            escalator_flag: FilePresence::Present,
            warden_flag: FilePresence::Present,
            dod_owner: unasked(),
            owner_terminal: unasked(),
            owner_commands: unasked(),
            isolated_terminal: unasked(),
            isolated_commands: unasked(),
        }
    }

    fn states(
        report: &ServiceReport,
        name: &str,
    ) -> Result<[StageState; 5], Box<dyn std::error::Error>> {
        let row = report
            .services
            .iter()
            .find(|row| row.service == name)
            .ok_or("missing service row")?;
        Ok(ServiceStage::ALL.map(|stage| row.stage(stage).state))
    }

    #[test]
    fn without_systemctl_nothing_is_yes_or_no() -> TestResult {
        use StageState::{NotApplicable, Unknown};
        let snapshot = empty_host()?;
        let units = unit_states_for(&SERVICE_UNITS, None)?;
        let unasked = || OwnerServiceInputs {
            configured: StageFact::new(Unknown, "not read"),
            probe: ServiceProbe::not_asked("not asked"),
        };
        let mut facts = inputs(&snapshot, &units);
        facts.escalator_flag = FilePresence::Unknown;
        facts.warden_flag = FilePresence::Unknown;
        facts.dod_owner = unasked();
        facts.owner_terminal = unasked();
        facts.owner_commands = unasked();
        facts.isolated_terminal = unasked();
        facts.isolated_commands = unasked();
        let report = ServiceReport::build(&facts);
        let names: Vec<&str> = report
            .services
            .iter()
            .map(|row| row.service.as_str())
            .collect();
        assert_eq!(
            names,
            [
                "harw-sentinel",
                "harw-probe-fs",
                "harw-probe-bpf",
                "harw-probe-netlink",
                "harw-escalator",
                "harw-warden",
                "harw-dod-owner",
                "harw-owner-terminal",
                "harw-owner-commands",
                "harw-isolated-terminal",
                "harw-isolated-commands",
            ]
        );
        assert_eq!(
            states(&report, "harw-sentinel")?,
            [Unknown, Unknown, Unknown, Unknown, NotApplicable]
        );
        for name in &names[1..] {
            assert_eq!(states(&report, name)?, [Unknown; 5], "{name}");
        }
        // A unit list that lacks the unit is the same as no answer.
        let report = ServiceReport::build(&inputs(&snapshot, &[]));
        assert_eq!(states(&report, "harw-warden")?[0], Unknown);
        assert_eq!(states(&report, "harw-warden")?[2], Unknown);
        Ok(())
    }

    #[test]
    fn launcher_stages_stay_independent() -> TestResult {
        use StageState::{No, Unknown, Yes};
        let snapshot = empty_host()?;
        let mut units = all_active();
        units.retain(|state| state.unit != "harw-owner-commands.service");
        units.push(unit("harw-owner-commands.service", "inactive"));
        let mut facts = inputs(&snapshot, &units);
        facts.owner_terminal = owner(ServiceProbe {
            ready: StageFact::new(Yes, ""),
            admitted: StageFact::new(No, "no grant"),
        });
        facts.owner_commands = owner(ServiceProbe {
            ready: StageFact::new(Yes, ""),
            admitted: StageFact::new(Yes, ""),
        });
        let report = ServiceReport::build(&facts);
        assert_eq!(
            states(&report, "harw-dod-owner")?,
            [Yes, Yes, Yes, Unknown, Unknown]
        );
        assert_eq!(
            states(&report, "harw-owner-terminal")?,
            [Yes, Yes, Yes, Yes, No]
        );
        assert_eq!(
            states(&report, "harw-owner-commands")?,
            [Yes, Yes, No, No, Yes]
        );
        // The isolated launchers have their own units and their own evidence.
        assert_eq!(
            states(&report, "harw-isolated-terminal")?,
            [Yes, Yes, Yes, Unknown, Unknown]
        );
        assert_eq!(
            states(&report, "harw-isolated-commands")?,
            [Yes, Yes, Yes, Unknown, Unknown]
        );
        Ok(())
    }

    #[test]
    fn sentinel_readiness_needs_a_verified_current_report() -> TestResult {
        use StageState::{No, Unknown, Yes};
        let mut snapshot = observed_host(serde_json::json!([]))?;
        let units = all_active();
        let report = ServiceReport::build(&inputs(&snapshot, &units));
        assert_eq!(states(&report, "harw-sentinel")?[3], Yes);

        let mut later = inputs(&snapshot, &units);
        later.now += time::Duration::hours(1);
        let report = ServiceReport::build(&later);
        assert_eq!(states(&report, "harw-sentinel")?[3], No);

        snapshot.export_paths.source = ExportSource::Home;
        let report = ServiceReport::build(&inputs(&snapshot, &units));
        assert_eq!(states(&report, "harw-sentinel")?[3], Unknown);
        Ok(())
    }

    #[test]
    fn netlink_probe_follows_its_health_row() -> TestResult {
        use StageState::{No, Unknown, Yes};
        let units = all_active();
        for (row, ready, admitted) in [
            (serde_json::json!({"health": "bound"}), Yes, Yes),
            (
                serde_json::json!({"health": "degraded", "degrade_reason": "unsupported"}),
                No,
                No,
            ),
            (
                serde_json::json!({"health": "degraded", "degrade_reason": "stale"}),
                Unknown,
                Yes,
            ),
            (
                serde_json::json!({"health": "degraded", "degrade_reason": "probe_degraded"}),
                No,
                Yes,
            ),
            (serde_json::json!({"health": "retrying"}), Unknown, Unknown),
            (
                serde_json::json!({"health": "not_present"}),
                Unknown,
                Unknown,
            ),
        ] {
            let mut row = row;
            row["id"] = NETLINK_SENSOR_ID.into();
            let snapshot = observed_host(serde_json::json!([row]))?;
            let report = ServiceReport::build(&inputs(&snapshot, &units));
            let netlink = states(&report, "harw-probe-netlink")?;
            assert_eq!((netlink[3], netlink[4]), (ready, admitted), "{row}");
        }
        Ok(())
    }

    #[test]
    fn a_listening_socket_is_neither_running_nor_ready() -> TestResult {
        use StageState::{No, Unknown, Yes};
        let snapshot = empty_host()?;
        let units = [
            unit("harw-warden.socket", "active"),
            unit("harw-warden.service", "inactive"),
        ];
        let report = ServiceReport::build(&inputs(&snapshot, &units));
        assert_eq!(
            states(&report, "harw-warden")?,
            [Yes, Yes, No, Unknown, Unknown]
        );
        assert!(
            report
                .table()
                .contains("    running: socket listening, service not started")
        );
        Ok(())
    }

    #[test]
    fn json_names_and_table_header_are_stable() -> TestResult {
        assert_eq!(
            serde_json::to_value(StageState::NotApplicable)?,
            "not_applicable"
        );
        for stage in ServiceStage::ALL {
            assert_eq!(serde_json::to_value(stage)?, stage.as_str());
        }
        let snapshot = empty_host()?;
        let units = all_active();
        let table = ServiceReport::build(&inputs(&snapshot, &units)).table();
        assert_eq!(table.lines().next(), Some("service readiness:"));
        assert!(table.contains("\n  harw-sentinel            installed=yes configured=unknown"));
        Ok(())
    }
}
