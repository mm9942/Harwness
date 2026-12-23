//! What the dispatcher behind a snapshot does now and its newest gap.
//! Every absent value is unknown, never zero or "no".

use super::{Deserialize, FeedCursor, Serialize};

/// What the dispatcher does now. A recorded gap does not change it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatcherState {
    Following,
    /// No recent complete read of the source.
    WaitingForSource,
    Stopped,
    #[serde(other)]
    Unknown,
}

/// Why the dispatcher stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatcherStop {
    /// The owner state could not be saved or read back.
    StateNotDurable,
    /// A model run ended without a known outcome.
    RunUnsettled,
    /// The export or its health report was refused or could not be read.
    SourceRefused,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatcherGapReason {
    MissingRows,
    UnreadableLine,
    LegacyCoverage,
    /// An older state knew of a gap but no longer of its cause.
    Unrecorded,
    #[serde(other)]
    Unknown,
}

/// A loss between two source positions. It stays visible after it is historic.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatcherGap {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at_unix: Option<i64>,
    pub reason: DispatcherGapReason,
    /// Lines skipped because they cannot be read or carry no position.
    pub skipped_lines: u64,
    /// Positions between `after` and `before` that were never admitted.
    /// Absent is unknown, never zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing_rows: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after: Option<FeedCursor>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<FeedCursor>,
    /// Set once every row behind the gap has ended. The gap is then historic.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub closed_unix: Option<i64>,
}

/// The current state together with the newest recorded gap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DispatcherView {
    pub state: DispatcherState,
    /// When it stopped, or the last complete read while it waits. Absent is
    /// unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_unix: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop: Option<DispatcherStop>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<DispatcherGap>,
    pub gaps_total: u64,
    pub skipped_lines_total: u64,
}

impl DispatcherView {
    /// Times are not compared with the snapshot or with each other: a clock
    /// step must not hide the whole snapshot. An unverified source is valid,
    /// because a refused source is one reason to stop.
    pub(super) fn valid(&self) -> bool {
        let time = |at: Option<i64>| at.is_none_or(|at| at > 0);
        let stop = match self.state {
            DispatcherState::Following | DispatcherState::WaitingForSource => self.stop.is_none(),
            DispatcherState::Stopped => self.stop.is_some(),
            // A newer host may pair its state with anything.
            DispatcherState::Unknown => true,
        };
        stop && time(self.since_unix)
            && self.gap.as_ref().is_none_or(|gap| {
                time(gap.at_unix)
                    && time(gap.closed_unix)
                    && gap.after.as_ref().is_none_or(FeedCursor::valid)
                    && gap.before.as_ref().is_none_or(FeedCursor::valid)
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dod::{ExportSource, Snapshot};

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn cursor(sequence: u64) -> FeedCursor {
        FeedCursor {
            instance: "a1b2c3d4-e5f6-4a7b-9c8d-0e1f2a3b4c5d".into(),
            sequence,
        }
    }

    fn stopped() -> DispatcherView {
        DispatcherView {
            state: DispatcherState::Stopped,
            since_unix: Some(40),
            stop: Some(DispatcherStop::SourceRefused),
            gap: Some(DispatcherGap {
                at_unix: Some(20),
                reason: DispatcherGapReason::UnreadableLine,
                skipped_lines: 1,
                missing_rows: Some(0),
                after: Some(cursor(58)),
                before: Some(cursor(105)),
                closed_unix: None,
            }),
            gaps_total: 1,
            skipped_lines_total: 1,
        }
    }

    fn snapshot(view: Option<DispatcherView>) -> Snapshot {
        let mut snapshot = Snapshot::no_assignments();
        snapshot.dispatcher = view;
        snapshot
    }

    #[test]
    fn an_absent_view_leaves_no_key_and_an_older_host_parses() -> TestResult {
        let encoded = serde_json::to_value(snapshot(None))?;
        assert!(encoded.get("dispatcher").is_none());
        let decoded: Snapshot = serde_json::from_value(encoded)?;
        assert_eq!(decoded.dispatcher, None);
        Ok(())
    }

    #[test]
    fn an_older_reader_ignores_the_view() -> TestResult {
        /// Like the snapshot of an older app: it knows no dispatcher field.
        #[derive(Deserialize)]
        struct Older {
            as_of_unix: i64,
            installed: bool,
            #[serde(default)]
            owner_status: Option<String>,
        }
        let encoded = serde_json::to_string(&snapshot(Some(stopped())))?;
        assert!(encoded.contains("\"dispatcher\""));
        let older: Older = serde_json::from_str(&encoded)?;
        assert_eq!(older.as_of_unix, 0);
        assert!(!older.installed && older.owner_status.is_none());
        Ok(())
    }

    #[test]
    fn values_of_a_newer_host_become_unknown() -> TestResult {
        let mut encoded = serde_json::to_value(snapshot(None))?;
        encoded["dispatcher"] = serde_json::json!({
            "state": "resting", "stop": "moon_phase", "later": {"field": 1},
            "gap": {"reason": "cosmic_ray", "skipped_lines": 3, "later": true},
            "gaps_total": 4, "skipped_lines_total": 3,
        });
        let decoded: Snapshot = serde_json::from_value(encoded)?;
        decoded.validate()?;
        let view = decoded.dispatcher.ok_or("dispatcher")?;
        assert_eq!(view.state, DispatcherState::Unknown);
        assert_eq!(view.stop, Some(DispatcherStop::Unknown));
        let gap = view.gap.ok_or("gap")?;
        assert_eq!(gap.reason, DispatcherGapReason::Unknown);
        assert_eq!((gap.at_unix, gap.missing_rows), (None, None));
        Ok(())
    }

    #[test]
    fn unknown_missing_rows_stay_distinct_from_zero() -> TestResult {
        let mut gap = stopped().gap.ok_or("gap")?;
        let encoded = serde_json::to_value(&gap)?;
        assert_eq!(encoded["missing_rows"], 0);
        assert_eq!(serde_json::from_value::<DispatcherGap>(encoded)?, gap);
        gap.missing_rows = None;
        let encoded = serde_json::to_value(&gap)?;
        assert!(encoded.get("missing_rows").is_none());
        assert_eq!(serde_json::from_value::<DispatcherGap>(encoded)?, gap);
        Ok(())
    }

    #[test]
    fn a_stop_needs_its_state_and_positions_must_be_real() -> TestResult {
        let mut unverified = snapshot(Some(stopped()));
        unverified.source = ExportSource::Unverified;
        unverified.validate()?;

        let changes: [fn(&mut DispatcherView); 6] = [
            |view| view.state = DispatcherState::Following,
            |view| view.state = DispatcherState::WaitingForSource,
            |view| view.stop = None,
            |view| view.since_unix = Some(0),
            |view| view.gap.iter_mut().for_each(|gap| gap.at_unix = Some(0)),
            |view| {
                view.gap
                    .iter_mut()
                    .for_each(|gap| gap.after = Some(cursor(0)));
            },
        ];
        for (case, change) in changes.into_iter().enumerate() {
            let mut view = stopped();
            change(&mut view);
            assert!(
                snapshot(Some(view)).validate().is_err(),
                "accepted invalid case {case}"
            );
        }
        Ok(())
    }
}
