//! The access journal of all remote windows, and the one document this phone
//! keeps about a standing diagnosis grant. Neither is part of the diagnostic
//! ring, its export or any log.
use std::{
    collections::VecDeque,
    sync::atomic::{AtomicBool, Ordering},
};

use harw_protocol::endpoint::{DiagnosticOperation as Op, StandingEnd, StandingGrant};
use harw_types::{DeviceId, NodeId};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;

use super::DiagnosticLog;

const MAX_ACCESSES: usize = 64;
const MAX_DOCUMENT_BYTES: usize = 64 * 1024;
const VERSION: u32 = 1;
/// Reads of one viewer and kind within this distance are one entry.
const MERGE_MS: u64 = 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum AccessKind {
    Status,
    Events,
    LiveView,
    Recording,
    /// A diagnosis file was read.
    File,
}

impl AccessKind {
    /// Ending a lease reads nothing, and the relay also ends leases by itself.
    pub(super) fn of(operation: &Op) -> Option<Self> {
        match operation {
            Op::Status => Some(Self::Status),
            Op::Snapshot { .. } => Some(Self::Events),
            Op::BundlePreview { .. } | Op::BundleExport { .. } => Some(Self::File),
            Op::Subscribe { .. } | Op::Next { .. } => Some(Self::LiveView),
            Op::StartCapture { .. }
            | Op::StartCaptureV2 { .. }
            | Op::StartCorrelated { .. }
            | Op::ReadCorrelated { .. }
            | Op::CaptureStatus { .. } => Some(Self::Recording),
            Op::StopCapture { .. }
            | Op::Unsubscribe { .. }
            | Op::Inspect { .. }
            | Op::InspectV2 { .. }
            | Op::Capabilities => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Access {
    /// The device id of the viewer.
    pub(crate) viewer: String,
    pub(crate) kind: AccessKind,
    /// Unix milliseconds. `None` if this phone's clock was not readable.
    pub(crate) first_ms: Option<u64>,
    pub(crate) last_ms: Option<u64>,
    pub(crate) count: u32,
}

/// Survives `clear` and every log level. The latest access comes last.
#[derive(Default)]
pub(super) struct Journal {
    rows: VecDeque<Access>,
    dropped: u64,
    change: u64,
    restored: bool,
}

impl Journal {
    pub(super) fn record(&mut self, viewer: String, kind: AccessKind, at_ms: Option<u64>) {
        let known = self.rows.iter().rposition(|row| {
            row.viewer == viewer
                && row.kind == kind
                && match (row.last_ms, at_ms) {
                    (Some(last), Some(at)) => {
                        at.checked_sub(last).is_some_and(|age| age <= MERGE_MS)
                    }
                    (None, None) => true,
                    _ => false,
                }
        });
        let row = match known.and_then(|index| self.rows.remove(index)) {
            Some(row) => Access {
                last_ms: at_ms,
                count: row.count.saturating_add(1),
                ..row
            },
            None => Access {
                viewer,
                kind,
                first_ms: at_ms,
                last_ms: at_ms,
                count: 1,
            },
        };
        self.push(row);
        self.change = self.change.wrapping_add(1);
    }

    fn push(&mut self, row: Access) {
        if self.rows.len() >= MAX_ACCESSES {
            self.rows.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.rows.push_back(row);
    }

    /// Stored rows go before those of this process, once per process.
    fn restore(&mut self, rows: Vec<Access>, dropped: u64) {
        if std::mem::replace(&mut self.restored, true) {
            return;
        }
        let recent = std::mem::take(&mut self.rows);
        self.dropped = self.dropped.saturating_add(dropped);
        for row in rows.into_iter().chain(recent) {
            self.push(row);
        }
    }
}

#[derive(Default)]
pub(super) struct Signals {
    claimed: AtomicBool,
    recorded: Notify,
}

impl DiagnosticLog {
    /// One owner of the stored document per core.
    pub(crate) fn claim_standing(&self) -> bool {
        !self.standing.claimed.swap(true, Ordering::AcqRel)
    }

    pub(crate) fn release_standing(&self) {
        self.standing.claimed.store(false, Ordering::Release);
    }

    pub(super) fn note_access(
        &self,
        journal: &mut Journal,
        viewer: String,
        kind: AccessKind,
        at_ms: Option<u64>,
    ) {
        journal.record(viewer, kind, at_ms);
        self.standing.recorded.notify_one();
    }

    pub(crate) fn restore_accesses(&self, rows: Vec<Access>, dropped: u64) {
        self.state().journal.restore(rows, dropped);
    }

    /// The rows, how many older ones were dropped, and the change number.
    pub(crate) fn accesses(&self) -> (Vec<Access>, u64, u64) {
        let state = self.state();
        let journal = &state.journal;
        (
            journal.rows.iter().cloned().collect(),
            journal.dropped,
            journal.change,
        )
    }

    pub(crate) async fn access_recorded(&self) {
        self.standing.recorded.notified().await;
    }
}

/// How the other side ended the last grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Ended {
    pub(crate) reason: StandingEnd,
    pub(crate) device: DeviceId,
    pub(crate) at_ms: Option<u64>,
}

/// Bound to this phone's identity, so a copy is worthless on another one.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StandingDocument {
    version: u32,
    phone: NodeId,
    phone_key: [u8; 32],
    /// The one server that may relay the grant. `None` before the first grant.
    pub(crate) server: Option<NodeId>,
    pub(crate) grant: Option<StandingGrant>,
    pub(crate) ended: Option<Ended>,
    pub(crate) accesses: Vec<Access>,
    pub(crate) dropped: u64,
}

impl StandingDocument {
    pub(crate) fn new(phone: NodeId, phone_key: [u8; 32]) -> Self {
        Self {
            version: VERSION,
            phone,
            phone_key,
            server: None,
            grant: None,
            ended: None,
            accesses: Vec::new(),
            dropped: 0,
        }
    }

    /// Anything unexpected is refused as a whole. Refused means no grant.
    pub(crate) fn decode(text: &str, phone: &NodeId, phone_key: &[u8; 32]) -> Option<Self> {
        if text.len() > MAX_DOCUMENT_BYTES {
            return None;
        }
        let document: Self = serde_json::from_str(text).ok()?;
        (document.version == VERSION
            && document.phone == *phone
            && document.phone_key == *phone_key
            && document.accesses.len() <= MAX_ACCESSES
            && document.grant.as_ref().is_none_or(|grant| {
                document.server.is_some()
                    && grant.valid()
                    && grant.viewer.node != *phone
                    && grant.viewer.key_fingerprint != *phone_key
            }))
        .then_some(document)
    }

    pub(crate) fn encode(&self) -> Option<String> {
        serde_json::to_string(self)
            .ok()
            .filter(|text| text.len() <= MAX_DOCUMENT_BYTES)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::endpoint::{DiagnosticDomain, DiagnosticViewer};
    use harw_types::TenantId;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn document() -> Result<StandingDocument, Box<dyn std::error::Error>> {
        let mut document = StandingDocument::new(NodeId::try_from_str("phone")?, [1; 32]);
        document.server = Some(NodeId::try_from_str("server")?);
        document.grant = Some(StandingGrant {
            id: 5,
            viewer: DiagnosticViewer {
                tenant: TenantId::try_from_str("tenant")?,
                device: DeviceId::try_from_str("laptop")?,
                node: NodeId::try_from_str("laptop-node")?,
                key_fingerprint: [2; 32],
                membership_revision: 3,
            },
            domain: DiagnosticDomain::Stream,
            terms: StandingGrant::terms(true, true),
            since: 1_700_000_000_000,
        });
        document.accesses.push(Access {
            viewer: "laptop".into(),
            kind: AccessKind::Events,
            first_ms: Some(7),
            last_ms: None,
            count: 2,
        });
        Ok(document)
    }

    #[test]
    fn a_foreign_changed_or_damaged_document_gives_no_grant() -> TestResult {
        let document = document()?;
        let phone = NodeId::try_from_str("phone")?;
        let decode = |text: &str| StandingDocument::decode(text, &phone, &[1; 32]);
        let text = document.encode().ok_or("document")?;
        assert_eq!(decode(&text), Some(document.clone()));

        let other = NodeId::try_from_str("other")?;
        assert!(StandingDocument::decode(&text, &other, &[1; 32]).is_none());
        assert!(StandingDocument::decode(&text, &phone, &[9; 32]).is_none());
        assert!(decode("").is_none() && decode(&text[..text.len() - 1]).is_none());
        assert!(decode(&text.replacen("\"version\":1", "\"version\":2", 1)).is_none());
        assert!(decode(&text.replacen("\"version\"", "\"extra\":0,\"version\"", 1)).is_none());
        assert!(decode(&format!("{text}{}", " ".repeat(MAX_DOCUMENT_BYTES))).is_none());

        let changes: [fn(&mut StandingDocument); 4] = [
            |document| document.server = None,
            |document| {
                if let Some(grant) = &mut document.grant {
                    grant.id = 0;
                }
            },
            |document| {
                if let Some(grant) = &mut document.grant {
                    grant.terms.rights.action = true;
                }
            },
            |document| {
                if let Some(grant) = &mut document.grant {
                    grant.viewer.key_fingerprint = [1; 32];
                }
            },
        ];
        for change in changes {
            let mut wrong = document.clone();
            change(&mut wrong);
            assert!(decode(&wrong.encode().ok_or("document")?).is_none());
        }
        Ok(())
    }

    #[test]
    fn the_journal_merges_close_reads_and_stays_bounded() {
        let mut journal = Journal::default();
        let mut read = |kind, at| journal.record("laptop".into(), kind, at);
        read(AccessKind::LiveView, Some(1_000));
        read(AccessKind::Status, Some(2_000));
        read(AccessKind::LiveView, Some(61_000));
        // Too late, on a clock set back, and without a clock.
        read(AccessKind::LiveView, Some(121_001));
        read(AccessKind::LiveView, Some(5));
        read(AccessKind::LiveView, None);
        read(AccessKind::LiveView, None);
        let rows: Vec<_> = journal
            .rows
            .iter()
            .map(|row| (row.kind, row.first_ms, row.last_ms, row.count))
            .collect();
        assert_eq!(
            rows,
            [
                (AccessKind::Status, Some(2_000), Some(2_000), 1),
                (AccessKind::LiveView, Some(1_000), Some(61_000), 2),
                (AccessKind::LiveView, Some(121_001), Some(121_001), 1),
                (AccessKind::LiveView, Some(5), Some(5), 1),
                (AccessKind::LiveView, None, None, 2),
            ]
        );
        assert_eq!((journal.change, journal.dropped), (7, 0));

        for index in 0..MAX_ACCESSES {
            journal.record(format!("viewer-{index}"), AccessKind::Status, None);
        }
        assert_eq!(journal.rows.len(), MAX_ACCESSES);
        assert_eq!(journal.dropped, 5);
        assert!(journal.rows.iter().all(|row| row.viewer != "laptop"));
    }

    #[test]
    fn stored_accesses_return_once_before_new_ones() {
        let mut journal = Journal::default();
        journal.record("new".into(), AccessKind::Status, Some(9));
        let stored = Access {
            viewer: "old".into(),
            kind: AccessKind::Events,
            first_ms: Some(1),
            last_ms: Some(1),
            count: 1,
        };
        for _ in 0..2 {
            journal.restore(vec![stored.clone()], 3);
        }
        let viewers: Vec<_> = journal.rows.iter().map(|row| &row.viewer).collect();
        assert_eq!(viewers, ["old", "new"]);
        assert_eq!(journal.dropped, 3);
    }
}
