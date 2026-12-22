//! Read-only Escalator journal. A receipt describes one past action.
//! Several receipts can involve unrelated targets and times.

use harw_types::dod_audit::{DefenseAction, DefenseAudit, DefenseOutcome};
use harwness_sdk::{DodDefenseAuditState, DodSnapshot};

pub(super) struct History<'a> {
    as_of: i64,
    status: &'static str,
    published: Option<i64>,
    audit: Option<&'a DefenseAudit>,
}

impl<'a> History<'a> {
    pub(super) fn from_snapshot(view: &'a DodSnapshot) -> Self {
        Self::new(
            view.as_of_unix,
            view.current_defense_audit_state(),
            view.defense_audit.as_ref(),
        )
    }

    fn new(as_of: i64, state: DodDefenseAuditState, audit: Option<&'a DefenseAudit>) -> Self {
        let (status, published, audit) = match (state, audit) {
            (DodDefenseAuditState::Missing, None) => ("unavailable", None, None),
            (DodDefenseAuditState::Stale, Some(history)) if history.validate_at(as_of) => (
                "out of date · refresh the source",
                Some(history.written_unix),
                None,
            ),
            (DodDefenseAuditState::Verified, Some(history)) if history.validate_at(as_of) => (
                "verified history at snapshot",
                Some(history.written_unix),
                Some(history),
            ),
            _ => ("verification failed", None, None),
        };
        Self {
            as_of,
            status,
            published,
            audit,
        }
    }

    pub(super) fn row_count(&self) -> usize {
        self.audit.map_or(0, |audit| audit.rows.len())
    }

    pub(super) fn summary(&self) -> String {
        let mut line = format!("Defense audit · {}", self.status);
        if let Some(time) = self.published {
            line.push_str(&format!(" · published {time}"));
        }
        if let Some(audit) = self.audit {
            let scope = if audit.truncated {
                " · partial history"
            } else {
                ""
            };
            line.push_str(&format!(" · {} recorded outcomes{scope}", audit.rows.len()));
        }
        line.push_str(" · journal only, current containment unknown from history");
        line
    }

    pub(super) fn body(&self, selected: usize) -> String {
        let mut lines = vec![
            format!("Snapshot {} · {}", self.as_of, self.status),
            "Current containment and Warden holds are unknown. Check live evidence in Findings."
                .into(),
        ];
        if let Some(time) = self.published {
            lines.push(format!("Journal published {time}"));
        }
        let Some(audit) = self.audit else {
            return lines.join("\n");
        };
        if audit.truncated {
            lines.push("Partial history. Older outcomes may be missing.".into());
        }
        if audit.rows.is_empty() {
            lines.push("No retained outcomes in this snapshot.".into());
            return lines.join("\n");
        }
        if let Some(row) = audit.rows.get(selected) {
            let action = match row.action {
                DefenseAction::Freeze => "Freeze",
                DefenseAction::Thaw => "Thaw",
                DefenseAction::IsolateNetwork => "Isolate network",
                DefenseAction::LiftIsolation => "Lift isolation",
                DefenseAction::KillProcessTree => "Stop processes",
            };
            lines.push(format!(
                "Entry {} of {} · {action} · issued {}",
                selected + 1,
                audit.rows.len(),
                row.issued_unix
            ));
            lines.push(outcome(row.outcome).into());
            lines.push(format!("Record digest {}", row.record_digest));
        }
        // Keep counts scoped to retained events. Never infer one target's
        // live coverage by combining records or counting requested actions.
        let mut counts = std::collections::BTreeMap::new();
        for row in &audit.rows {
            *counts.entry(outcome(row.outcome)).or_insert(0usize) += 1;
        }
        lines.push("Retained journal entries across records".into());
        for (label, total) in counts {
            lines.push(format!("{total} · {label}"));
        }
        lines.join("\n")
    }
}

fn outcome(value: DefenseOutcome) -> &'static str {
    match value {
        DefenseOutcome::Denied => "Denied",
        DefenseOutcome::ObservedFrozen => "Frozen state observed",
        DefenseOutcome::ObservedThawed => "Thawed state observed",
        DefenseOutcome::RecordedExecution => "Execution recorded, effect unknown",
        DefenseOutcome::RecordedFailure => "Failure recorded",
        DefenseOutcome::NoEffect => "No effect recorded",
        DefenseOutcome::Unresolved => "Outcome unresolved",
        DefenseOutcome::RetiredUnresolved => "Approval retired, outcome unresolved",
        DefenseOutcome::ObservedIsolated => "Network isolation observed",
        DefenseOutcome::ObservedIsolationLifted => "Isolation rules observed absent",
        DefenseOutcome::ObservedProcessesGone => "No processes observed in target",
    }
}

#[cfg(test)]
mod tests {
    use harw_types::{ContentDigest, dod_audit::DefenseAuditRow};

    use super::*;

    fn row(issued_unix: i64, action: DefenseAction, outcome: DefenseOutcome) -> DefenseAuditRow {
        DefenseAuditRow {
            record_digest: ContentDigest::of(&issued_unix.to_le_bytes()),
            issued_unix,
            action,
            outcome,
        }
    }

    #[test]
    fn mixed_audit_outcomes_remain_distinct_and_never_report_current_containment() {
        use DefenseAction::{Freeze, IsolateNetwork, KillProcessTree, LiftIsolation, Thaw};
        use DefenseOutcome::*;

        let frozen = row(90, Freeze, ObservedFrozen);
        let failed = row(88, Thaw, RecordedFailure);
        let audit = DefenseAudit::capture(
            95,
            true,
            vec![
                failed,
                frozen,
                row(89, Freeze, RecordedExecution),
                row(87, Thaw, Unresolved),
                row(86, Freeze, Denied),
                row(85, Freeze, NoEffect),
                row(84, Thaw, ObservedThawed),
                row(83, Freeze, RetiredUnresolved),
                row(82, IsolateNetwork, ObservedIsolated),
                row(81, LiftIsolation, ObservedIsolationLifted),
                row(80, KillProcessTree, ObservedProcessesGone),
            ],
        );
        let history = History::new(100, DodDefenseAuditState::Verified, Some(&audit));
        assert_eq!(history.row_count(), 11);
        let summary = history.summary();
        assert!(summary.contains("partial history"));
        assert!(summary.contains("current containment unknown"));
        let first = history.body(0);
        assert!(first.contains("Snapshot 100"));
        assert!(first.contains("Journal published 95"));
        assert!(first.contains("Entry 1 of 11 · Freeze · issued 90\nFrozen state observed"));
        assert!(first.contains(&frozen.record_digest.to_string()));
        assert!(!first.contains(&failed.record_digest.to_string()));
        for label in [
            "Frozen state observed",
            "Thawed state observed",
            "Execution recorded, effect unknown",
            "Failure recorded",
            "No effect recorded",
            "Denied",
            "Outcome unresolved",
            "Approval retired, outcome unresolved",
            "Network isolation observed",
            "Isolation rules observed absent",
            "No processes observed in target",
        ] {
            assert!(first.lines().any(|line| line == format!("1 · {label}")));
        }
        let third = history.body(2);
        assert!(third.contains("Entry 3 of 11 · Thaw · issued 88\nFailure recorded"));
        assert!(third.contains(&failed.record_digest.to_string()));
        assert!(third.contains("Current containment and Warden holds are unknown."));
        for (selected, entry) in [
            (8, "Isolate network · issued 82\nNetwork isolation observed"),
            (
                9,
                "Lift isolation · issued 81\nIsolation rules observed absent",
            ),
            (
                10,
                "Stop processes · issued 80\nNo processes observed in target",
            ),
        ] {
            let body = history.body(selected);
            assert!(body.contains(entry));
            assert!(body.contains("Current containment and Warden holds are unknown."));
        }
    }

    #[test]
    fn stale_or_unverifiable_history_cannot_expose_an_observed_state() {
        use DodDefenseAuditState::{Invalid, Missing, Stale, Verified};

        let observation = row(5, DefenseAction::Freeze, DefenseOutcome::ObservedFrozen);
        let audit = DefenseAudit::capture(10, false, vec![observation]);
        let older = History::new(100, Stale, Some(&audit));
        assert!(older.body(0).contains("Journal published 10"));
        for view in [
            older,
            History::new(10, Invalid, Some(&audit)),
            History::new(10, Missing, None),
            History::new(10, Verified, None),
            History::new(9, Verified, Some(&audit)),
        ] {
            assert_eq!(view.row_count(), 0);
            let text = view.body(0);
            assert!(text.contains("Current containment and Warden holds are unknown."));
            assert!(!text.contains("Frozen state observed"));
            assert!(!text.contains(&observation.record_digest.to_string()));
            assert!(!view.summary().contains("recorded outcomes"));
        }
        let retired = DefenseAudit::capture(10, true, Vec::new());
        let empty = History::new(10, Verified, Some(&retired)).body(0);
        assert!(empty.contains("Partial history"));
        assert!(empty.contains("No retained outcomes"));
        assert!(empty.contains("Current containment and Warden holds are unknown."));
    }
}
