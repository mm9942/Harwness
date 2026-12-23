//! Redacted Escalator journal projection. Outcomes describe stored history.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::ContentDigest;

pub const DEFENSE_AUDIT_DIR: &str = "/run/harw-escalator/audit";
pub const DEFENSE_AUDIT_FILE: &str = "outcomes.json";
pub const MAX_DEFENSE_AUDIT_ROWS: usize = 32;
pub const MAX_DEFENSE_AUDIT_BYTES: u64 = 8192;
/// Maximum age of an affirmative timer observation, independent of expiry.
pub const MAX_TIMED_HOLD_AGE_SECS: u64 = 10;

/// Observation-only equality key for a cgroup configured under the unified
/// mount. A mount-relative name or an old path alone cannot identify it.
#[must_use]
pub fn observed_cgroup(boot: &str, scope: &str, kernel_id: u64) -> Option<ContentDigest> {
    let id = uuid::Uuid::parse_str(boot).ok()?;
    let relative = scope.strip_prefix("/sys/fs/cgroup/")?;
    if id.get_version_num() != 4
        || id.get_variant() != uuid::Variant::RFC4122
        || id.to_string() != boot
        || kernel_id == 0
        || relative
            .split('/')
            .any(|part| matches!(part, "" | "." | ".."))
        || scope.chars().any(char::is_control)
    {
        return None;
    }
    Some(NetworkReadback::target(boot, scope, kernel_id))
}

/// Last affirmative Warden status of an exact timed freeze. The deadline
/// describes the original timer and is never evidence that thaw occurred.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TimedHoldReadback {
    pub record_digest: ContentDigest,
    pub kernel_id: u64,
    pub checked_unix: i64,
    pub thaw_at_unix: i64,
}

impl TimedHoldReadback {
    #[must_use]
    pub fn slot(record: ContentDigest) -> String {
        format!("hold-{:02x}.json", record.as_bytes()[0])
    }

    #[must_use]
    pub fn current(&self, record: ContentDigest, kid: u64, since: i64, at: i64) -> bool {
        self.record_digest == record
            && kid != 0
            && self.kernel_id == kid
            && (since.max(0)..=at).contains(&self.checked_unix)
            && at.abs_diff(self.checked_unix) <= MAX_TIMED_HOLD_AGE_SECS
            && self.thaw_at_unix > at
    }
}

/// A read-only native rule observation, independent of signed requests and
/// their outcomes. Only the current boot and a matching target can consume it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NetworkReadback {
    pub target_digest: ContentDigest,
    pub generation: u32,
    pub observed_unix: i64,
    pub ingress: bool,
    pub egress: bool,
}

impl NetworkReadback {
    /// Same definition on the trusted writer and unprivileged observer.
    /// Neither paths nor kernel IDs are disclosed to authenticated clients.
    #[must_use]
    pub fn target(boot: &str, scope: &str, kernel_id: u64) -> ContentDigest {
        ContentDigest::of(format!("harw:dod:cgroup:v1\0{boot}\0{kernel_id}\0{scope}").as_bytes())
    }

    /// Fixed-size direct-mapped cache. Collisions discard evidence and can
    /// never transfer a report across targets (the digest is checked too).
    #[must_use]
    pub fn slot(target: ContentDigest) -> String {
        format!("net-{:02x}.json", target.as_bytes()[0])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefenseAction {
    Freeze,
    Thaw,
    IsolateNetwork,
    LiftIsolation,
    KillProcessTree,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefenseOutcome {
    Denied,
    ObservedFrozen,
    ObservedThawed,
    RecordedExecution,
    RecordedFailure,
    NoEffect,
    Unresolved,
    RetiredUnresolved,
    ObservedIsolated,
    ObservedIsolationLifted,
    ObservedProcessesGone,
}

impl DefenseOutcome {
    /// Whether this outcome can belong to `action`. An observed state fits only
    /// the action that aims at it, every other outcome fits all actions.
    #[must_use]
    pub fn fits(self, action: DefenseAction) -> bool {
        match self {
            Self::ObservedFrozen => action == DefenseAction::Freeze,
            Self::ObservedThawed => action == DefenseAction::Thaw,
            Self::ObservedIsolated => action == DefenseAction::IsolateNetwork,
            Self::ObservedIsolationLifted => action == DefenseAction::LiftIsolation,
            Self::ObservedProcessesGone => action == DefenseAction::KillProcessTree,
            Self::Denied
            | Self::RecordedExecution
            | Self::RecordedFailure
            | Self::NoEffect
            | Self::Unresolved
            | Self::RetiredUnresolved => true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefenseAuditRow {
    pub record_digest: ContentDigest,
    pub issued_unix: i64,
    pub action: DefenseAction,
    pub outcome: DefenseOutcome,
}

impl DefenseAuditRow {
    fn order(&self) -> (i64, ContentDigest, DefenseAction) {
        (self.issued_unix, self.record_digest, self.action)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DefenseAudit {
    schema_version: u8,
    pub written_unix: i64,
    pub truncated: bool,
    pub rows: Vec<DefenseAuditRow>,
}

/// Readers of version 1 know only Freeze and Thaw. A report without a newer
/// action keeps its exact old bytes.
fn required_version(rows: &[DefenseAuditRow]) -> u8 {
    let newer = rows.iter().any(|row| match row.action {
        DefenseAction::Freeze | DefenseAction::Thaw => false,
        DefenseAction::IsolateNetwork
        | DefenseAction::LiftIsolation
        | DefenseAction::KillProcessTree => true,
    });
    if newer { 2 } else { 1 }
}

impl DefenseAudit {
    #[must_use]
    pub fn capture(written_unix: i64, retired: bool, mut rows: Vec<DefenseAuditRow>) -> Self {
        let total = rows.len();
        rows.retain(|row| (0..=written_unix).contains(&row.issued_unix));
        rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.order()));
        rows.truncate(MAX_DEFENSE_AUDIT_ROWS);
        Self {
            schema_version: required_version(&rows),
            written_unix,
            truncated: retired || rows.len() != total,
            rows,
        }
    }

    #[must_use]
    pub fn validate_at(&self, as_of_unix: i64) -> bool {
        if self.schema_version != required_version(&self.rows)
            || !(0..=as_of_unix).contains(&self.written_unix)
            || self.rows.len() > MAX_DEFENSE_AUDIT_ROWS
            || !self
                .rows
                .windows(2)
                .all(|pair| pair[0].order() > pair[1].order())
        {
            return false;
        }
        let mut keys = BTreeSet::new();
        self.rows.iter().all(|row| {
            (0..=self.written_unix).contains(&row.issued_unix)
                && row.outcome.fits(row.action)
                && keys.insert((row.record_digest, row.action))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timed_hold_is_only_a_recent_observation_of_the_exact_original() {
        let record = ContentDigest::of(b"record");
        let hold = TimedHoldReadback {
            record_digest: record,
            kernel_id: 44,
            checked_unix: 5,
            thaw_at_unix: 15,
        };
        assert!(hold.current(record, 44, 1, 14));
        assert!(!hold.current(record, 44, 1, 15));
        assert!(!hold.current(record, 44, 6, 14));
        assert!(!hold.current(record, 45, 1, 14));
        assert!(!hold.current(ContentDigest::of(b"another"), 44, 1, 14));
    }

    #[test]
    fn keeps_a_bounded_distinct_history_with_explicit_coverage() {
        let rows = (1..=64).map(|issued_unix| DefenseAuditRow {
            record_digest: ContentDigest::of(&i64::to_le_bytes(issued_unix)),
            issued_unix,
            action: DefenseAction::Freeze,
            outcome: DefenseOutcome::Unresolved,
        });
        let report = DefenseAudit::capture(100, false, rows.collect());
        assert!(report.validate_at(100));
        assert!(!report.validate_at(99));
        assert!(report.truncated);
        assert_eq!(report.rows.len(), MAX_DEFENSE_AUDIT_ROWS);
        assert_eq!(report.rows.first().map(|row| row.issued_unix), Some(64));
        let mut duplicate = report;
        duplicate.rows[1] = duplicate.rows[0];
        assert!(!duplicate.validate_at(100));
    }

    fn row(issued_unix: i64, action: DefenseAction, outcome: DefenseOutcome) -> DefenseAuditRow {
        DefenseAuditRow {
            record_digest: ContentDigest::of(&issued_unix.to_le_bytes()),
            issued_unix,
            action,
            outcome,
        }
    }

    #[test]
    fn version_is_implied_by_the_retained_actions() -> Result<(), serde_json::Error> {
        use DefenseAction::{Freeze, IsolateNetwork, KillProcessTree, LiftIsolation, Thaw};

        let old = vec![
            row(2, Thaw, DefenseOutcome::ObservedThawed),
            row(1, Freeze, DefenseOutcome::ObservedFrozen),
        ];
        let report = DefenseAudit::capture(100, false, old.clone());
        assert!(report.validate_at(100));
        assert!(serde_json::to_string(&report)?.starts_with(r#"{"schema_version":1,"#));
        let mut claimed = report;
        claimed.schema_version = 2;
        assert!(!claimed.validate_at(100));

        for action in [IsolateNetwork, LiftIsolation, KillProcessTree] {
            let mut rows = old.clone();
            rows.push(row(3, action, DefenseOutcome::Unresolved));
            let mut report = DefenseAudit::capture(100, false, rows);
            assert!(report.validate_at(100));
            assert!(serde_json::to_string(&report)?.starts_with(r#"{"schema_version":2,"#));
            report.schema_version = 1;
            assert!(!report.validate_at(100));
        }
        Ok(())
    }

    #[test]
    fn an_observed_state_fits_only_its_own_action() {
        let observed = [
            (DefenseAction::Freeze, DefenseOutcome::ObservedFrozen),
            (DefenseAction::Thaw, DefenseOutcome::ObservedThawed),
            (
                DefenseAction::IsolateNetwork,
                DefenseOutcome::ObservedIsolated,
            ),
            (
                DefenseAction::LiftIsolation,
                DefenseOutcome::ObservedIsolationLifted,
            ),
            (
                DefenseAction::KillProcessTree,
                DefenseOutcome::ObservedProcessesGone,
            ),
        ];
        for (action, own) in observed {
            for (_, outcome) in observed {
                let report = DefenseAudit::capture(100, false, vec![row(1, action, outcome)]);
                assert_eq!(report.validate_at(100), outcome == own);
            }
            assert!(DefenseOutcome::RecordedExecution.fits(action));
            assert!(DefenseOutcome::Unresolved.fits(action));
        }
    }

    #[test]
    fn a_full_report_of_the_longest_rows_stays_within_the_size_limit()
    -> Result<(), serde_json::Error> {
        let rows = (0..64).map(|age| {
            row(
                i64::MAX - age,
                DefenseAction::KillProcessTree,
                DefenseOutcome::ObservedProcessesGone,
            )
        });
        let report = DefenseAudit::capture(i64::MAX, true, rows.collect());
        assert_eq!(report.rows.len(), MAX_DEFENSE_AUDIT_ROWS);
        assert!(report.validate_at(i64::MAX));
        assert!(serde_json::to_vec(&report)?.len() as u64 <= MAX_DEFENSE_AUDIT_BYTES);
        Ok(())
    }

    #[test]
    fn does_not_claim_absence_after_receipts_retire() {
        let report = DefenseAudit::capture(100, true, Vec::new());
        assert!(report.validate_at(100));
        assert!(report.truncated);
        assert!(report.rows.is_empty());
    }
}
