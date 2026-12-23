use harw_protocol::dod;

/// Retained findings across the full verified export, independent of the recent page.
#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct MobileDodSeverityCounts {
    pub critical: u64,
    pub high: u64,
    pub medium: u64,
    pub low: u64,
    pub info: u64,
    pub other: u64,
}

impl From<dod::SeverityCounts> for MobileDodSeverityCounts {
    fn from(counts: dod::SeverityCounts) -> Self {
        Self {
            critical: counts.critical,
            high: counts.high,
            medium: counts.medium,
            low: counts.low,
            info: counts.info,
            other: counts.other,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MobileDodSnapshot;
    use serde_json::json;

    #[test]
    fn owner_and_export_counts_keep_unknown_and_zero_distinct() {
        let mut wire = json!({
            "as_of_unix": 50, "source": "system", "installed": true,
            "warden": "unknown", "health": "readable", "health_written_unix": 45,
            "health_stale": false, "sensors": [],
            "findings_state": "readable", "findings_complete": false, "findings": [],
            "inbox": {
                "owner_epoch": harw_types::SessionId::new().as_str(),
                "source_current": true, "coverage_gap": false, "skipped_unattributed": 0,
                "queued": 3, "in_flight": 1, "pending_total": 0, "as_of_unix": 50,
                "questions": []
            }
        });
        let project = |value| {
            MobileDodSnapshot::from(serde_json::from_value::<dod::Snapshot>(value).unwrap())
        };
        let legacy = project(wire.clone());
        assert_eq!(legacy.inbox.unwrap().open_incidents, None);
        assert_eq!(legacy.findings_retained_severity, None);

        wire["inbox"]["open_incidents"] = 2.into();
        wire["findings_retained_total"] = 15.into();
        wire["findings_retained_severity"] = json!({
            "critical": 0, "high": 1, "medium": 2, "low": 3, "info": 4, "other": 5
        });
        let current = project(wire.clone());
        assert_eq!(current.inbox.unwrap().open_incidents, Some(2));
        assert_eq!(
            current.findings_retained_severity,
            Some(MobileDodSeverityCounts {
                critical: 0,
                high: 1,
                medium: 2,
                low: 3,
                info: 4,
                other: 5,
            })
        );

        wire["inbox"]["open_incidents"] = 0.into();
        let empty = project(wire);
        assert_eq!(empty.inbox.unwrap().open_incidents, Some(0));
    }
}
