//! Read-only projection of independent containment observations.
//!
//! The trusted caller admits the source, target and purpose before collecting
//! evidence. Each sample represents an actual observation from that source.
//! This module checks the bindings and coverage without changing live state.

use std::{fmt, num::NonZeroU64};

use harw_dod_client::is_uuid_v4;
use harw_protocol::dod::containment_plan::{ProtectedTarget, TargetClass, TargetImpact};
use harw_types::dod_audit::DefenseAuditRow;
use harw_types::{CgroupId, ContentDigest, WorkId};
use time::OffsetDateTime;

use super::{DodAssignmentSource, DodIncidentObservation, DodIncidentRef};

/// Expected identity within the observed boot. A path can be reused.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct CgroupIdentity<'a> {
    pub path: &'a CgroupId,
    pub kernel_id: NonZeroU64,
    pub first_seen: OffsetDateTime,
}

/// Identity that the evidence producer actually bound to its capture.
#[derive(Clone, Copy, PartialEq, Eq)]
pub struct ContainmentBinding<'a> {
    pub source: &'a DodAssignmentSource,
    pub incident: &'a DodIncidentRef,
    pub boot_id: &'a str,
    pub target: CgroupIdentity<'a>,
}

/// Value confirmed by a trusted read-side collector at `observed_at`.
pub struct ContainmentSample<'a, T> {
    pub binding: ContainmentBinding<'a>,
    pub observed_at: OffsetDateTime,
    pub observation: T,
}

/// `freeze_requested` is the current cgroup.freeze control bit. `kernel_frozen`
/// comes only from the actual cgroup.events state. A pending transition or a
/// parent freeze can produce different values.
#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub struct ExecutionCoverage {
    pub freeze_requested: Option<bool>,
    pub kernel_frozen: Option<bool>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleReadback {
    Unavailable,
    Absent,
    /// Exact target, owned hook and expression matched in this generation.
    Exact,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopedNetworkRules {
    pub generation: u32,
    pub ingress: RuleReadback,
    pub egress: RuleReadback,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NetworkObservation {
    /// The bound containment policy did not request network filtering.
    NotRequested,
    /// One generation-consistent observation, limited to the named hooks.
    RuleReadback(ScopedNetworkRules),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NetworkCoverage {
    #[default]
    Unknown,
    NotRequested,
    /// Neither direction was verified. Keep absent rules distinct from unavailable
    /// checks and retain the observed generation for the incident review.
    NoVerifiedRules(ScopedNetworkRules),
    PartialRules(ScopedNetworkRules),
    VerifiedRules(ScopedNetworkRules),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilesystemEnforcement {
    Enforced,
    Partial,
    NotEnforced,
}

/// A report from the workload's exact launch attempt, confirmed against its
/// current identity. Host capability and Sentinel's own report cannot supply it.
pub struct FilesystemLaunchReport<'a> {
    pub job: &'a WorkId,
    pub attempt: NonZeroU64,
    pub report_digest: ContentDigest,
    pub reported_at: OffsetDateTime,
    pub filesystem: FilesystemEnforcement,
}

pub enum FilesystemCoverage<'a> {
    Unknown,
    LaunchReported(FilesystemLaunchReport<'a>),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnobservedCoverage {
    Unknown,
}

#[derive(Default)]
pub struct ContainmentEvidence<'a> {
    /// Exact live cgroup identity independently confirmed by the producer.
    pub live_target: Option<ContainmentSample<'a, ()>>,
    pub execution: Option<ContainmentSample<'a, ExecutionCoverage>>,
    pub network: Option<ContainmentSample<'a, NetworkObservation>>,
    pub launch_filesystem: Option<ContainmentSample<'a, FilesystemLaunchReport<'a>>>,
    /// Historical receipt from the independently verified Escalator projection.
    pub audit: Option<ContainmentSample<'a, DefenseAuditRow>>,
}

pub struct ContainmentCoverage<'a> {
    pub binding: ContainmentBinding<'a>,
    pub as_of: OffsetDateTime,
    pub target_verified_at: Option<OffsetDateTime>,
    pub execution: ExecutionCoverage,
    pub execution_observed_at: Option<OffsetDateTime>,
    pub network: NetworkCoverage,
    pub network_observed_at: Option<OffsetDateTime>,
    pub filesystem: FilesystemCoverage<'a>,
    pub filesystem_observed_at: Option<OffsetDateTime>,
    pub ipc: UnobservedCoverage,
    pub devices: UnobservedCoverage,
    pub inherited_handles: UnobservedCoverage,
    pub historical_audit: Option<DefenseAuditRow>,
    pub audit_observed_at: Option<OffsetDateTime>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverageError {
    BindingMismatch,
    InvalidWindow,
    StaleEvidence,
    FutureEvidence,
    UnconfirmedLiveTarget,
    ContradictoryEvidence,
}

impl fmt::Display for CoverageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::BindingMismatch => "containment evidence binding does not match",
            Self::InvalidWindow => "invalid containment observation window",
            Self::StaleEvidence => "stale containment evidence",
            Self::FutureEvidence => "containment evidence is newer than the observation window",
            Self::UnconfirmedLiveTarget => "live cgroup identity was not confirmed",
            Self::ContradictoryEvidence => "contradictory containment evidence",
        })
    }
}

impl std::error::Error for CoverageError {}

/// Compose exact observations in a caller-supplied freshness window. The
/// earliest allowed live sample is also bounded by the finding and target age.
///
/// # Errors
/// Refuses evidence from other incidents, nodes, epochs, boots or targets,
/// outside the window, or with internally inconsistent time/action metadata.
pub fn project_containment<'a>(
    incident: &DodIncidentObservation,
    binding: ContainmentBinding<'a>,
    fresh_since: OffsetDateTime,
    as_of: OffsetDateTime,
    evidence: ContainmentEvidence<'a>,
) -> Result<ContainmentCoverage<'a>, CoverageError> {
    use CoverageError::*;

    if binding.source != &incident.source
        || binding.incident != &incident.incident
        || binding.source.key_fingerprint == [0; 32]
        || !valid_boot_id(binding.boot_id)
        || !is_uuid_v4(binding.incident.finding.as_str())
        || !is_uuid_v4(&binding.incident.cursor.instance)
        || binding.incident.cursor.seq == 0
    {
        return Err(BindingMismatch);
    }
    if fresh_since > as_of
        || incident.observed_at > as_of
        || binding.target.first_seen > incident.observed_at
    {
        return Err(InvalidWindow);
    }
    let since = fresh_since.max(incident.observed_at);
    let target_at = evidence
        .live_target
        .map(|sample| {
            check(&sample, binding, since, as_of)?;
            Ok::<_, CoverageError>(sample.observed_at)
        })
        .transpose()?;
    let check_live = |observed_at| {
        if target_at.is_some_and(|verified| verified >= observed_at) {
            Ok(())
        } else {
            Err(UnconfirmedLiveTarget)
        }
    };

    let (execution_observed_at, execution) = evidence
        .execution
        .map(|sample| {
            check(&sample, binding, since, as_of)?;
            check_live(sample.observed_at)?;
            Ok::<_, CoverageError>((Some(sample.observed_at), sample.observation))
        })
        .transpose()?
        .unwrap_or_default();
    let (network_observed_at, network) = evidence
        .network
        .map(|sample| {
            check(&sample, binding, since, as_of)?;
            check_live(sample.observed_at)?;
            let coverage = match sample.observation {
                NetworkObservation::NotRequested => NetworkCoverage::NotRequested,
                NetworkObservation::RuleReadback(rules) => match (rules.ingress, rules.egress) {
                    (RuleReadback::Exact, RuleReadback::Exact) => {
                        NetworkCoverage::VerifiedRules(rules)
                    }
                    (RuleReadback::Exact, _) | (_, RuleReadback::Exact) => {
                        NetworkCoverage::PartialRules(rules)
                    }
                    _ => NetworkCoverage::NoVerifiedRules(rules),
                },
            };
            Ok::<_, CoverageError>((Some(sample.observed_at), coverage))
        })
        .transpose()?
        .unwrap_or_default();
    let (filesystem_observed_at, filesystem) = evidence
        .launch_filesystem
        .map(|sample| {
            check(&sample, binding, since, as_of)?;
            check_live(sample.observed_at)?;
            let report = sample.observation;
            if report.reported_at < binding.target.first_seen
                || report.reported_at > sample.observed_at
            {
                return Err(ContradictoryEvidence);
            }
            Ok((
                Some(sample.observed_at),
                FilesystemCoverage::LaunchReported(report),
            ))
        })
        .transpose()?
        .unwrap_or((None, FilesystemCoverage::Unknown));
    let (audit_observed_at, historical_audit) = evidence
        .audit
        .map(|sample| {
            check(&sample, binding, since, as_of)?;
            let row = sample.observation;
            if row.record_digest != incident.incident.record_digest
                || row.issued_unix < incident.observed_at.unix_timestamp()
                || row.issued_unix > sample.observed_at.unix_timestamp()
                || !row.outcome.fits(row.action)
            {
                return Err(ContradictoryEvidence);
            }
            Ok((Some(sample.observed_at), Some(row)))
        })
        .transpose()?
        .unwrap_or_default();
    Ok(ContainmentCoverage {
        binding,
        as_of,
        target_verified_at: target_at,
        execution,
        execution_observed_at,
        network,
        network_observed_at,
        filesystem,
        filesystem_observed_at,
        ipc: UnobservedCoverage::Unknown,
        devices: UnobservedCoverage::Unknown,
        inherited_handles: UnobservedCoverage::Unknown,
        historical_audit,
        audit_observed_at,
    })
}

fn check<T>(
    sample: &ContainmentSample<'_, T>,
    binding: ContainmentBinding<'_>,
    since: OffsetDateTime,
    as_of: OffsetDateTime,
) -> Result<(), CoverageError> {
    if sample.binding != binding {
        Err(CoverageError::BindingMismatch)
    } else if sample.observed_at < since {
        Err(CoverageError::StaleEvidence)
    } else if sample.observed_at > as_of {
        Err(CoverageError::FutureEvidence)
    } else {
        Ok(())
    }
}

fn valid_boot_id(value: &str) -> bool {
    value.len() == 36
        && value.bytes().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
        && value != "00000000-0000-0000-0000-000000000000"
}

/// One cgroup pinned by the reader. The path is relative to the cgroup mount
/// and stays local, so this type can be neither printed nor sent.
#[derive(Clone, PartialEq, Eq)]
pub struct ObservedTarget {
    pub path: CgroupId,
    pub kernel_id: NonZeroU64,
    pub boot_id: String,
    pub first_seen: OffsetDateTime,
    pub digest: ContentDigest,
    pub impact: TargetImpact,
}

impl ObservedTarget {
    /// The same cgroup, also when its size changed since then.
    #[must_use]
    pub fn same(&self, other: &Self) -> bool {
        self.path == other.path
            && self.kernel_id == other.kernel_id
            && self.boot_id == other.boot_id
            && self.first_seen == other.first_seen
            && self.digest == other.digest
    }
}

/// Mirrors the built-in deny list of the Warden, `BUILTIN_DENY_PATTERNS` in
/// `harw-dod-warden`. `warden.toml` can add more, and only the Warden decides.
const PROTECTED: [(&str, ProtectedTarget); 15] = {
    use ProtectedTarget::{DefenseService, Init, SystemService, UserManager, UserSession};
    [
        ("init.scope/**", Init),
        ("system.slice/**", SystemService),
        ("harw-dod.slice/**", DefenseService),
        ("system.slice/harw-warden.service/**", DefenseService),
        ("system.slice/harw-escalator.service/**", DefenseService),
        ("system.slice/harw-sentinel.service/**", DefenseService),
        ("system.slice/harw-probe-*.service/**", DefenseService),
        ("user.slice/user-*.slice/session-*.scope/**", UserSession),
        ("user.slice/user-*.slice/user@*.service", UserManager),
        (
            "user.slice/user-*.slice/user@*.service/init.scope/**",
            UserManager,
        ),
        (
            "user.slice/user-*.slice/user@*.service/*.slice",
            UserManager,
        ),
        (
            "user.slice/user-*.slice/user@*.service/session.slice/**",
            UserSession,
        ),
        (
            "user.slice/user-*.slice/user@*.service/*.service/**",
            UserManager,
        ),
        (
            "user.slice/user-*.slice/user@*.service/harw-dod-watch.service/**",
            DefenseService,
        ),
        (
            "user.slice/user-*.slice/user@*.service/*.slice/harw-dod-watch.service/**",
            DefenseService,
        ),
    ]
};

/// Every pattern above has at most one `*` in a component.
fn component_matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => name == pattern,
        Some((start, end)) => name
            .strip_prefix(start)
            .is_some_and(|rest| rest.ends_with(end)),
    }
}

/// The exact target, an ancestor of a possible match, or with `/**` also
/// everything below it.
fn pattern_matches(pattern: &str, target: &[&str]) -> bool {
    let (body, subtree) = match pattern.strip_suffix("/**") {
        Some(body) => (body, true),
        None => (pattern, false),
    };
    let names: Vec<_> = body.split('/').collect();
    names
        .iter()
        .zip(target)
        .all(|(name, part)| component_matches(name, part))
        && (subtree || target.len() <= names.len())
}

/// None for a component which names no unit.
fn unit_class(component: &str) -> Option<TargetClass> {
    let named = |suffix: &str| {
        component
            .strip_suffix(suffix)
            .is_some_and(|name| !name.is_empty())
    };
    if named(".slice") {
        Some(TargetClass::SharedGroup)
    } else if named(".service") {
        Some(if component.starts_with("user@") {
            TargetClass::SharedGroup
        } else {
            TargetClass::ServiceGroup
        })
    } else if named(".scope") {
        Some(
            if component == "init.scope" || component.starts_with("session-") {
                TargetClass::SharedGroup
            } else {
                TargetClass::ServiceGroup
            },
        )
    } else {
        None
    }
}

/// The class of a cgroup by its place in the tree, and which protected targets
/// a measure on it would hit. The name proves no restriction of a job.
#[must_use]
pub fn classify(path: &CgroupId) -> (TargetClass, Vec<ProtectedTarget>) {
    let parts: Vec<_> = path.as_str().split('/').collect();
    if parts
        .iter()
        .any(|part| matches!(*part, "" | "." | "..") || part.chars().any(char::is_control))
    {
        return (TargetClass::Unsupported, Vec::new());
    }
    let job = parts
        .last()
        .and_then(|leaf| leaf.strip_prefix("harw-job-"))
        .is_some_and(|attempt| !attempt.is_empty());
    let class = if job {
        TargetClass::JobCgroup
    } else {
        parts
            .iter()
            .rev()
            .find_map(|part| unit_class(part))
            .unwrap_or(TargetClass::Unsupported)
    };
    let mut protected = Vec::new();
    for (pattern, kind) in PROTECTED {
        if pattern_matches(pattern, &parts) && !protected.contains(&kind) {
            protected.push(kind);
        }
    }
    (class, protected)
}

#[cfg(test)]
mod tests;
