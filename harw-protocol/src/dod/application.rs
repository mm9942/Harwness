//! Optional local-only correlations for authenticated service events.
//! Handles are opaque labels scoped to one mounting of the gateway. A
//! match identifies the same observed cgroup, never a request to act on it.

use super::{ApplicationEvent as Event, ApplicationWindow, ExportSource, ReadState, Snapshot};
use harw_types::ContentDigest;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApplicationBinding {
    /// One verified tenant, peer node, device and public key on this host.
    pub peer: ContentDigest,
    pub activity: ApplicationActivity,
    /// An exact record in the same bounded finding list, if established.
    pub record: Option<ContentDigest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum ApplicationActivity {
    Peer,
    Session {
        session: ContentDigest,
    },
    Terminal {
        terminal: ContentDigest,
        generation: u64,
    },
    Work {
        session: ContentDigest,
        work: ContentDigest,
    },
}

impl ApplicationBinding {
    fn compatible(self, event: Event) -> bool {
        use ApplicationActivity as Activity;
        match self.activity {
            Activity::Peer => self.record.is_none() && event != Event::DeviceRefused,
            Activity::Session { .. } => {
                self.record.is_none()
                    && matches!(
                        event,
                        Event::ToolAdmitted
                            | Event::ToolRefused
                            | Event::ToolResultWithheld
                            | Event::SandboxRefused
                    )
            }
            Activity::Terminal { generation, .. } => {
                generation != 0
                    && match event {
                        Event::TerminalOpened | Event::TerminalAttached => true,
                        Event::TerminalCloseAccepted
                        | Event::TerminalDetached
                        | Event::TerminalExited
                        | Event::TerminalRevoked
                        | Event::TerminalLost => self.record.is_none(),
                        _ => false,
                    }
            }
            Activity::Work { .. } => event == Event::ToolAdmitted,
        }
    }
}

pub(super) fn valid_links(window: &ApplicationWindow, snapshot: &Snapshot) -> bool {
    if snapshot.findings.len() > super::MAX_FINDINGS {
        return false;
    }
    window.rows.iter().all(|row| {
        let Some(link) = row.binding else { return true };
        if !link.compatible(row.event) {
            return false;
        }
        let Some(record) = link.record else {
            return true;
        };
        let digest = record.to_string();
        let mut matches = snapshot
            .findings
            .iter()
            .filter(|finding| finding.record_digest.as_deref() == Some(digest.as_str()));
        snapshot.source == ExportSource::System
            && snapshot.health == ReadState::Readable
            && snapshot.health_stale == Some(false)
            && snapshot.findings_state == ReadState::Readable
            && matches.next().is_some_and(|finding| {
                !finding.scope_obfuscated
                    && finding.instance.is_some()
                    && finding.sequence.is_some()
                    && finding.sensor.is_some()
                    && finding.containment.is_some()
                    && matches!(
                        finding.basis,
                        Some(super::FindingBasis::Observed | super::FindingBasis::Correlated)
                    )
                    && (row.observed_unix..=snapshot.as_of_unix).contains(&finding.observed_unix)
            })
            && matches.next().is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_a_started_workload_can_correlate_a_finding() {
        let peer = ContentDigest::of(b"peer");
        let target = ContentDigest::of(b"terminal");
        let mut link = ApplicationBinding {
            peer,
            activity: ApplicationActivity::Terminal {
                terminal: target,
                generation: 1,
            },
            record: Some(ContentDigest::of(b"record")),
        };
        assert!(link.compatible(Event::TerminalOpened));
        assert!(link.compatible(Event::TerminalAttached));
        assert!(!link.compatible(Event::TerminalCloseAccepted));
        assert!(!link.compatible(Event::TerminalOpenReplayed));
        assert!(!link.compatible(Event::CommandAdmitted));
        link.record = None;
        assert!(link.compatible(Event::TerminalCloseAccepted));
        link.activity = ApplicationActivity::Terminal {
            terminal: target,
            generation: 0,
        };
        assert!(!link.compatible(Event::TerminalAttached));
        link.activity = ApplicationActivity::Work {
            session: peer,
            work: target,
        };
        assert!(link.compatible(Event::ToolAdmitted));
        assert!(!link.compatible(Event::ToolResultWithheld));
    }
}
