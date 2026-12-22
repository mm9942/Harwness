//! Optional UIA observation of a selected DoD finding from the installed export.
//!
//! The trusted coordinator resolves and rechecks the owner, assistant, node,
//! assignment and read grant. The dispatcher and mandatory operator notices
//! operate independently. The policy returns evidence for orientation.

use std::{collections::BTreeSet, fmt, num::NonZeroU64};

use harw_dod_client::findings::{MAX_RULE_ID_BYTES, VerifiedFindingsExport};
use harw_dod_client::{FindingsCursor, MAX_TAIL_BYTES, is_uuid_v4};
use harw_protocol::uia::AssistantInstanceRef;
use harw_types::{ContentDigest, FindingId, HostId, ImpactSeverity, NodeId};
use time::OffsetDateTime;

pub mod containment;

/// Exact enrolled installation and its current owner/dispatcher epoch.
#[derive(Clone, PartialEq, Eq)]
pub struct DodAssignmentSource {
    pub node: NodeId,
    pub key_fingerprint: [u8; 32],
    pub epoch: NonZeroU64,
    pub export_host: HostId,
}

/// The application-level read duties can be granted independently.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum DodReadDuty {
    Monitor,
    Orient,
}

/// Owner, assistant, coordinator, installation and the selected rule.
#[derive(Clone, PartialEq, Eq)]
pub struct DodAssignmentScope {
    pub assistant: AssistantInstanceRef,
    pub source: DodAssignmentSource,
    pub assignment_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub duty: DodReadDuty,
    pub rule: String,
}

pub struct DodReadAssignment {
    pub scope: DodAssignmentScope,
    pub expires_at: OffsetDateTime,
}

#[derive(Default)]
pub enum DodAssignmentPolicy {
    #[default]
    Disabled,
    ReadOnly(DodReadAssignment),
}

/// Fresh evidence from the trusted owner/admission service. The service binds
/// the descriptor identity of the installed Sentinel export to this scope and
/// checks the requesting assistant's current grant. This type has no wire form.
pub struct CurrentDodReadGrant {
    pub scope: DodAssignmentScope,
    pub export_identity: (u64, u64),
    pub expires_at: OffsetDateTime,
}

/// One exported occurrence and its exact underlying record digest.
#[derive(Clone, PartialEq, Eq)]
pub struct DodIncidentRef {
    pub finding: FindingId,
    pub cursor: FindingsCursor,
    pub record_digest: ContentDigest,
}

/// Evidence for the read duty. The summary remains untrusted source text.
pub struct DodIncidentObservation {
    pub source: DodAssignmentSource,
    pub incident: DodIncidentRef,
    pub observed_at: OffsetDateTime,
    pub severity: ImpactSeverity,
    pub rule: String,
    pub summary: String,
    pub sensor: Option<String>,
    pub basis: Option<harw_protocol::dod::FindingBasis>,
    pub target_digest: Option<ContentDigest>,
    /// Boot, scope, kernel identity, UID, PID and exact observed start.
    pub process_digest: Option<ContentDigest>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DodAssignmentReadError {
    Disabled,
    Denied,
    ExportUnavailable,
    FindingUnavailable,
}

impl fmt::Display for DodAssignmentReadError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Disabled => "DoD assistant assignment is disabled",
            Self::Denied => "DoD assistant read grant was refused",
            Self::ExportUnavailable => "verified DoD export is unavailable",
            Self::FindingUnavailable => "requested DoD occurrence is unavailable",
        })
    }
}

impl std::error::Error for DodAssignmentReadError {}

impl DodAssignmentPolicy {
    /// Reads one occurrence from a bounded descriptor-verified Sentinel capture.
    /// The coordinator resolves the fresh grant for the requesting assistant and
    /// selected source in `current_grant` on each invocation. Revalidate again
    /// after any later asynchronous handoff, before releasing the observation
    /// to another context. Processor admission belongs to the advisory runtime.
    ///
    /// # Errors
    /// Rejects disabled assignments, absent or stale grants, unstable exports
    /// and missing or ambiguous evidence without disclosing export metadata.
    pub fn read_incident(
        &self,
        incident: DodIncidentRef,
        export: &VerifiedFindingsExport,
        clock: impl Fn() -> OffsetDateTime,
        mut current_grant: impl FnMut(&DodAssignmentScope) -> Option<CurrentDodReadGrant>,
    ) -> Result<DodIncidentObservation, DodAssignmentReadError> {
        use DodAssignmentReadError::{Denied, Disabled, ExportUnavailable, FindingUnavailable};

        let Self::ReadOnly(assignment) = self else {
            return Err(Disabled);
        };
        let scope = &assignment.scope;
        if scope.assistant.validate().is_err()
            || scope.source.key_fingerprint == [0; 32]
            || !valid_rule(&scope.rule)
            || !is_uuid_v4(incident.finding.as_str())
            || !is_uuid_v4(&incident.cursor.instance)
            || incident.cursor.seq == 0
        {
            return Err(Denied);
        }

        let mut revalidate = || {
            let grant = current_grant(scope).ok_or(Denied)?;
            let now = clock();
            if grant.scope != *scope
                || grant.export_identity != export.identity()
                || now >= assignment.expires_at
                || now >= grant.expires_at
            {
                return Err(Denied);
            }
            Ok(now)
        };
        let now = revalidate()?;
        let capture = export.read_checked(MAX_TAIL_BYTES, now);
        let checked_at = revalidate()?;
        export.confirm().map_err(|_| ExportUnavailable)?;
        let capture = capture.map_err(|_| ExportUnavailable)?;
        if capture.unstable {
            return Err(ExportUnavailable);
        }
        let mut positions = capture.tail.lines.into_iter().filter(|row| {
            row.seq == Some(incident.cursor.seq)
                && row.instance.as_deref() == Some(incident.cursor.instance.as_str())
        });
        let row = positions.next().ok_or(FindingUnavailable)?;
        if positions.next().is_some()
            || !matches!(row.schema_version, Some(3 | 4))
            || row.observed_at > checked_at
            || row.finding_id != incident.finding
            || row.host != scope.source.export_host
            || row.rule_id != scope.rule
            || row
                .record_digest
                .as_deref()
                .and_then(|digest| digest.parse::<ContentDigest>().ok())
                != Some(incident.record_digest)
        {
            return Err(FindingUnavailable);
        }
        let target_digest = match (
            row.scope_boot.as_deref(),
            row.scope.as_deref(),
            row.cgroup_kid,
        ) {
            (Some(boot), Some(scope), Some(kid))
                if kid > 0
                    && !row.scope_obfuscated
                    && row.dispatch.is_some()
                    && row.first_seen.is_some_and(|at| at <= row.observed_at) =>
            {
                Some(harw_types::dod_audit::NetworkReadback::target(
                    boot, scope, kid,
                ))
            }
            _ => None,
        };
        use harw_dod_client::findings::FindingHardness;
        use harw_protocol::dod::FindingBasis;
        Ok(DodIncidentObservation {
            process_digest: row.process_identity(),
            source: scope.source.clone(),
            incident,
            observed_at: row.observed_at,
            severity: row.severity,
            rule: row.rule_id,
            summary: row.summary,
            sensor: row.dispatch.map(|dispatch| dispatch.sensor),
            basis: row.hardness.map(|basis| match basis {
                FindingHardness::Observed => FindingBasis::Observed,
                FindingHardness::Correlated => FindingBasis::Correlated,
                FindingHardness::Inferred => FindingBasis::Inferred,
            }),
            target_digest,
        })
    }
}

pub fn valid_rule(rule: &str) -> bool {
    !rule.is_empty()
        && rule.len() <= MAX_RULE_ID_BYTES
        && rule
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b':' | b'-'))
}

/// Named groups of the rules shipped with the installed Sentinel. They mirror
/// the triage routes. An unknown rule belongs to no class.
pub const FINDING_CLASSES: [(&str, &[&str]); 5] = [
    ("egress", &["egress-flow", "listener-new"]),
    ("endpoint", &["exec-writable-path", "persistence-write"]),
    ("structure", &["structure-drift", "advisory-correlate"]),
    ("baseline", &["baseline-deviation"]),
    (
        "sensor-health",
        &["sensor-degraded", "spool-degraded", "dispatch-starved"],
    ),
];

/// Rules of one class. None for an unknown class.
#[must_use]
pub fn class_rules(class: &str) -> Option<&'static [&'static str]> {
    FINDING_CLASSES
        .iter()
        .find(|(name, _)| *name == class)
        .map(|(_, rules)| *rules)
}

/// Sorted, distinct. None for an unknown class or an invalid rule.
#[must_use]
pub fn covered_rules(rules: &[String], classes: &[String]) -> Option<Vec<String>> {
    let mut covered = BTreeSet::new();
    for rule in rules {
        if !valid_rule(rule) {
            return None;
        }
        covered.insert(rule.clone());
    }
    for class in classes {
        covered.extend(class_rules(class)?.iter().map(|rule| (*rule).to_owned()));
    }
    Some(covered.into_iter().collect())
}

/// Finding coordinates for a policy check. A sensor of None is unknown.
#[derive(Clone, Copy)]
pub struct DodFinding<'a> {
    pub rule: &'a str,
    pub sensor: Option<&'a str>,
}

#[cfg(test)]
mod tests;
