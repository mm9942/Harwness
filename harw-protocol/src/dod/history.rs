//! Older reports and incidents the server keeps itself, read page by page.
//! Offered only after `dod_history_v1` was negotiated on the DoD read visit.

use super::{Deserialize, FindingOrigin, MAX_SUMMARY_BYTES, Serialize, label};

pub const MAX_HISTORY_ROWS: usize = 32;
pub const MAX_ENTRY_FINDINGS: usize = 16;
pub const MAX_HISTORY_CURSOR_BYTES: usize = 128;

/// Opaque position issued by the server. A client only returns it unchanged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct HistoryCursor(String);

impl HistoryCursor {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl TryFrom<String> for HistoryCursor {
    type Error = crate::PortError;

    fn try_from(text: String) -> Result<Self, Self::Error> {
        if text.is_empty()
            || text.len() > MAX_HISTORY_CURSOR_BYTES
            || !text.bytes().all(|b| b.is_ascii_graphic())
        {
            return Err(crate::PortError::Protocol(
                "invalid DoD history cursor".into(),
            ));
        }
        Ok(Self(text))
    }
}

/// Without a cursor the newest page is read.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HistoryRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<HistoryCursor>,
}

/// What an entry stands for. Only a group is an incident of the dispatcher.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentKind {
    Group,
    /// The same activity reported more than once.
    Repeated,
    Single,
    #[serde(other)]
    Unknown,
}

/// Last routing result in the dispatcher journal. Never proof that a model
/// judged correctly or that a defense was executed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IncidentOutcome {
    Notice,
    Dropped,
    Starved,
    Withdrawn,
    Answered,
    Failed,
    Verdict,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IncidentEntry {
    /// Stable within this server's history.
    pub id: String,
    pub kind: IncidentKind,
    /// Number of the dispatcher group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incident_id: Option<u64>,
    /// Absent, like severity and summary, when the report is no longer stored.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub severity: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub first_unix: i64,
    pub last_unix: i64,
    pub reports: u64,
    /// At most `MAX_ENTRY_FINDINGS` ids. `reports` counts all of them.
    pub findings: Vec<String>,
    /// Absent while nothing was recorded.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<IncidentOutcome>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin: Option<FindingOrigin>,
}

impl IncidentEntry {
    /// The two times are not compared: entries follow the order of recording
    /// and the server's clock may have been set back.
    fn valid(&self) -> bool {
        let numbered = match self.kind {
            IncidentKind::Group => self.incident_id.is_some_and(|id| id != 0),
            IncidentKind::Repeated | IncidentKind::Single => self.incident_id.is_none(),
            // A newer host may pair its kind with anything.
            IncidentKind::Unknown => true,
        };
        numbered
            && label(&self.id)
            && self.rule.as_deref().is_none_or(label)
            && self.severity.as_deref().is_none_or(label)
            && self
                .summary
                .as_ref()
                .is_none_or(|summary| summary.len() <= MAX_SUMMARY_BYTES)
            && self.first_unix > 0
            && self.last_unix > 0
            && self.findings.len() <= MAX_ENTRY_FINDINGS
            && self.findings.len() as u64 <= self.reports
            && self.reports > 0
            && self.findings.iter().all(|id| label(id))
            && self.origin.as_ref().is_none_or(FindingOrigin::valid)
    }
}

/// Newest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HistoryPage {
    pub rows: Vec<IncidentEntry>,
    /// Continue with older entries. Absent on the oldest page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_before: Option<HistoryCursor>,
    /// The requested position is gone. This is the newest page instead.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub cursor_lost: bool,
    /// Entries the server keeps now, not every report there ever was.
    pub total: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_unix: Option<i64>,
    /// Damaged lines that were skipped and may have held further reports.
    pub unreadable_lines: u64,
    /// False while the history is still filled or could not be saved.
    pub complete: bool,
}

impl HistoryPage {
    pub(super) fn valid(&self) -> bool {
        let shown = self.rows.len() as u64;
        let mut seen = std::collections::BTreeSet::new();
        self.rows.len() <= MAX_HISTORY_ROWS
            && shown <= self.total
            && (self.next_before.is_none() || (shown > 0 && shown < self.total))
            && self.oldest_unix.is_none_or(|at| at > 0 && self.total > 0)
            && self
                .rows
                .iter()
                .all(|row| row.valid() && seen.insert(&row.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dod::{Snapshot, SnapshotRequest};
    use serde_json::json;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn cursor(text: &str) -> Result<HistoryCursor, crate::PortError> {
        HistoryCursor::try_from(text.to_owned())
    }

    fn entry(id: &str) -> IncidentEntry {
        IncidentEntry {
            id: id.into(),
            kind: IncidentKind::Group,
            incident_id: Some(4),
            rule: Some("listener-new".into()),
            severity: Some("high".into()),
            summary: Some("evidence".into()),
            first_unix: 20,
            last_unix: 10,
            reports: 2,
            findings: vec!["finding".into()],
            outcome: Some(IncidentOutcome::Dropped),
            origin: Some(FindingOrigin {
                facts: Vec::new(),
                first_seen_unix: None,
                occurrences: Some(2),
            }),
        }
    }

    fn page() -> Result<HistoryPage, crate::PortError> {
        Ok(HistoryPage {
            rows: vec![entry("b"), entry("a")],
            next_before: Some(cursor("e1.41")?),
            cursor_lost: false,
            total: 48,
            oldest_unix: Some(10),
            unreadable_lines: 0,
            complete: true,
        })
    }

    fn snapshot(history: Option<HistoryPage>) -> Snapshot {
        let mut snapshot = Snapshot::no_assignments();
        snapshot.history = history;
        snapshot
    }

    #[test]
    fn requests_without_the_new_fields_keep_their_exact_bytes() -> TestResult {
        let old = r#"{"include_verdicts":true,"feed":{"after":null},"include_inbox":true}"#;
        let request: SnapshotRequest = serde_json::from_str(old)?;
        request.validate()?;
        assert!(!request.include_origin && request.history.is_none());
        assert_eq!(serde_json::to_string(&request)?, old);

        let current = SnapshotRequest {
            include_origin: true,
            history: Some(HistoryRequest {
                before: Some(cursor("e1.41")?),
            }),
            ..SnapshotRequest::default()
        };
        current.validate()?;
        let wire = serde_json::to_value(&current)?;
        assert_eq!(
            wire,
            json!({"include_origin": true, "history": {"before": "e1.41"}})
        );
        assert_eq!(serde_json::from_value::<SnapshotRequest>(wire)?, current);
        let newest: SnapshotRequest = serde_json::from_str(r#"{"history":{}}"#)?;
        assert_eq!(newest.history, Some(HistoryRequest::default()));
        assert!(serde_json::from_str::<HistoryRequest>(r#"{"path":"/"}"#).is_err());
        Ok(())
    }

    #[test]
    fn assignment_and_receipt_queries_refuse_origin_and_history() -> TestResult {
        let receipt = SnapshotRequest {
            include_inbox: true,
            receipt_request_id: Some("3f2b8c1e-9d4a-4b7e-8a6f-1c2d3e4f5a6b".into()),
            ..SnapshotRequest::default()
        };
        for base in [SnapshotRequest::assigned(), receipt] {
            base.validate()?;
            let mut origin = base.clone();
            origin.include_origin = true;
            assert!(origin.validate().is_err());
            let mut history = base;
            history.history = Some(HistoryRequest::default());
            assert!(history.validate().is_err());
        }
        Ok(())
    }

    #[test]
    fn cursors_are_bounded_printable_text() -> TestResult {
        let longest = "x".repeat(MAX_HISTORY_CURSOR_BYTES);
        assert_eq!(cursor(&longest)?.as_str(), longest);
        for bad in ["", "a b", "a\n", "\u{fc}", &format!("{longest}x")] {
            assert!(cursor(bad).is_err());
            assert!(serde_json::from_value::<HistoryCursor>(json!(bad)).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_page_round_trips_and_an_older_host_sends_none() -> TestResult {
        let current = snapshot(Some(page()?));
        current.validate()?;
        let wire = serde_json::to_value(&current)?;
        assert_eq!(wire["history"]["next_before"], "e1.41");
        assert!(wire["history"].get("cursor_lost").is_none());
        assert_eq!(serde_json::from_value::<Snapshot>(wire)?, current);

        let older = serde_json::to_value(snapshot(None))?;
        assert!(older.get("history").is_none());
        assert_eq!(serde_json::from_value::<Snapshot>(older)?.history, None);
        Ok(())
    }

    #[test]
    fn values_of_a_newer_host_become_unknown_and_lost_details_stay_absent() -> TestResult {
        let mut wire = serde_json::to_value(snapshot(None))?;
        wire["history"] = json!({
            "rows": [
                {"id": "a", "kind": "campaign", "incident_id": 9, "first_unix": 1,
                 "last_unix": 2, "reports": 3, "findings": [], "outcome": "eclipsed", "later": 1},
                {"id": "b", "kind": "single", "first_unix": 1, "last_unix": 1,
                 "reports": 1, "findings": ["finding"]},
            ],
            "total": 2, "unreadable_lines": 5, "complete": false, "later": {},
        });
        let decoded: Snapshot = serde_json::from_value(wire)?;
        decoded.validate()?;
        let page = decoded.history.ok_or("history")?;
        assert_eq!(page.oldest_unix, None);
        assert_eq!(page.rows[0].kind, IncidentKind::Unknown);
        assert_eq!(page.rows[0].outcome, Some(IncidentOutcome::Unknown));
        let gone = &page.rows[1];
        assert!(gone.rule.is_none() && gone.severity.is_none() && gone.summary.is_none());
        assert!(gone.outcome.is_none() && gone.origin.is_none());
        Ok(())
    }

    #[test]
    fn contradictory_and_unbounded_pages_are_refused() -> TestResult {
        let changes: [fn(&mut HistoryPage); 17] = [
            |p| p.total = 1,
            |p| p.total = 2,
            |p| p.rows.clear(),
            |p| p.oldest_unix = Some(0),
            |p| p.rows[1].id = "b".into(),
            |p| p.rows[0].id.clear(),
            |p| p.rows[0].incident_id = None,
            |p| p.rows[0].incident_id = Some(0),
            |p| p.rows[0].kind = IncidentKind::Single,
            |p| p.rows[0].kind = IncidentKind::Repeated,
            |p| p.rows[0].reports = 0,
            |p| p.rows[0].first_unix = 0,
            |p| p.rows[0].last_unix = 0,
            |p| p.rows[0].rule = Some("a\nb".into()),
            |p| p.rows[0].summary = Some("x".repeat(MAX_SUMMARY_BYTES + 1)),
            |p| {
                p.rows[0].reports = 99;
                p.rows[0].findings = vec!["finding".into(); MAX_ENTRY_FINDINGS + 1];
            },
            |p| {
                p.rows[0]
                    .origin
                    .iter_mut()
                    .for_each(|origin| origin.occurrences = Some(0));
            },
        ];
        for (case, change) in changes.into_iter().enumerate() {
            let mut bad = page()?;
            change(&mut bad);
            assert!(
                snapshot(Some(bad)).validate().is_err(),
                "accepted invalid case {case}"
            );
        }
        let mut full = page()?;
        full.rows = (0..MAX_HISTORY_ROWS)
            .map(|id| entry(&id.to_string()))
            .collect();
        snapshot(Some(full.clone())).validate()?;
        full.rows.push(entry("extra"));
        assert!(snapshot(Some(full)).validate().is_err());
        Ok(())
    }
}
