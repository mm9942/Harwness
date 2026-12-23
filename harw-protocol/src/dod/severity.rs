//! Retained findings in one completely verified system export.
//! These counts exclude history outside the retained export and are
//! independent of the number of open incidents in the owner's queue.

use super::{Deserialize, FindingRow, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SeverityCounts {
    pub critical: u64,
    pub high: u64,
    pub medium: u64,
    pub low: u64,
    pub info: u64,
    pub other: u64,
}

impl SeverityCounts {
    /// Count one row, preserving unrecognized producer labels as other.
    pub fn observe(&mut self, severity: &str) {
        let slot = match severity {
            "critical" => &mut self.critical,
            "high" => &mut self.high,
            "medium" => &mut self.medium,
            "low" => &mut self.low,
            "info" => &mut self.info,
            _ => &mut self.other,
        };
        *slot = slot.saturating_add(1);
    }

    fn values(&self) -> [u64; 6] {
        [
            self.critical,
            self.high,
            self.medium,
            self.low,
            self.info,
            self.other,
        ]
    }

    #[must_use]
    pub fn total(&self) -> Option<u64> {
        self.values().into_iter().try_fold(0, u64::checked_add)
    }

    /// A reported distribution must account for each disclosed row,
    /// even when the response contains only a subset of the full export.
    #[must_use]
    pub fn covers(&self, rows: &[FindingRow]) -> bool {
        let mut visible = Self::default();
        for row in rows {
            visible.observe(&row.severity);
        }
        self.values()
            .into_iter()
            .zip(visible.values())
            .all(|(all, shown)| all >= shown)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dod::{ExportSource, MAX_FINDINGS, ReadState, Snapshot};

    #[test]
    fn retained_counts_require_authority_complete_sum_and_visible_severity() {
        let mut view = Snapshot::no_assignments();
        view.source = ExportSource::System;
        view.as_of_unix = 2;
        view.findings_state = ReadState::Readable;
        view.findings_complete = true;
        view.findings_retained_total = Some(0);
        view.findings_retained_severity = Some(SeverityCounts::default());
        assert!(view.validate().is_ok());
        view.findings_retained_total = None;
        assert!(view.validate().is_err());
        view.findings_retained_severity = None;
        assert!(view.validate().is_ok());
        let row = FindingRow {
            id: "test".into(),
            rule: "listener".into(),
            severity: "low".into(),
            observed_unix: 1,
            summary: "bounded".into(),
            instance: None,
            sequence: None,
            scope_obfuscated: false,
            basis: None,
            sensor: None,
            record_digest: None,
            containment: None,
            attribution: None,
            origin: None,
        };
        view.findings = vec![row; MAX_FINDINGS];
        view.findings_complete = false;
        view.findings_retained_total = Some(MAX_FINDINGS as u64 + 1);
        let mut counts = SeverityCounts {
            low: MAX_FINDINGS as u64,
            ..SeverityCounts::default()
        };
        counts.observe("future-severity");
        assert_eq!(counts.other, 1);
        view.findings_retained_severity = Some(counts);
        assert!(view.validate().is_ok());
        view.source = ExportSource::Unknown;
        assert!(view.validate().is_err());
        view.source = ExportSource::System;
        view.findings[0].severity = "critical".into();
        assert!(view.validate().is_err());
        counts.critical = u64::MAX;
        assert_eq!(counts.total(), None);
        view.findings_retained_severity = Some(counts);
        assert!(view.validate().is_err());
    }
}
