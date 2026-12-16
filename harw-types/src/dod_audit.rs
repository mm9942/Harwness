//! Redacted Escalator journal projection. Outcomes describe stored history.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::ContentDigest;

pub const DEFENSE_AUDIT_DIR: &str = "/run/harw-escalator/audit";
pub const DEFENSE_AUDIT_FILE: &str = "outcomes.json";
pub const MAX_DEFENSE_AUDIT_ROWS: usize = 32;
pub const MAX_DEFENSE_AUDIT_BYTES: u64 = 8192;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DefenseAction {
    Freeze,
    Thaw,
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

impl DefenseAudit {
    #[must_use]
    pub fn capture(written_unix: i64, retired: bool, mut rows: Vec<DefenseAuditRow>) -> Self {
        let total = rows.len();
        rows.retain(|row| (0..=written_unix).contains(&row.issued_unix));
        rows.sort_unstable_by_key(|row| std::cmp::Reverse(row.order()));
        rows.truncate(MAX_DEFENSE_AUDIT_ROWS);
        Self {
            schema_version: 1,
            written_unix,
            truncated: retired || rows.len() != total,
            rows,
        }
    }

    #[must_use]
    pub fn validate_at(&self, as_of_unix: i64) -> bool {
        if self.schema_version != 1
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
                && !matches!(
                    (row.action, row.outcome),
                    (DefenseAction::Freeze, DefenseOutcome::ObservedThawed)
                        | (DefenseAction::Thaw, DefenseOutcome::ObservedFrozen)
                )
                && keys.insert((row.record_digest, row.action))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn does_not_claim_absence_after_receipts_retire() {
        let report = DefenseAudit::capture(100, true, Vec::new());
        assert!(report.validate_at(100));
        assert!(report.truncated);
        assert!(report.rows.is_empty());
    }
}
