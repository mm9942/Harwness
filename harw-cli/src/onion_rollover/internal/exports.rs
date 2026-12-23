//! Idempotent exports of the signed journal for the enrolled recipient. A
//! failed write stays pending and is repeated from the verified journal. It
//! never changes a decision and never counts as a confirmation.

use std::collections::BTreeSet;
use std::fmt;

use tokio::time::Instant;

use super::*;

const FIRST_RETRY: Duration = Duration::from_secs(1);
const MAX_RETRY: Duration = Duration::from_secs(60);

/// The exports the recipient may still be missing, for the local status.
#[derive(Clone, Default, PartialEq, Eq)]
pub(in crate::onion_rollover) struct PendingExports {
    latest: bool,
    decisions: BTreeSet<u64>,
    history: bool,
}

impl PendingExports {
    fn is_empty(&self) -> bool {
        !self.latest && self.decisions.is_empty() && !self.history
    }
}

impl fmt::Display for PendingExports {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let names = self
            .latest
            .then(|| "exchange".to_owned())
            .into_iter()
            .chain(
                self.decisions
                    .iter()
                    .map(|generation| format!("decision-{generation}")),
            )
            .chain(self.history.then(|| "history".to_owned()))
            .collect::<Vec<_>>();
        if names.is_empty() {
            f.write_str("none")
        } else {
            f.write_str(&names.join(", "))
        }
    }
}

pub(in crate::onion_rollover) struct Exports {
    directory: PrivateDirectory,
    scope: RouteScope,
    pending: PendingExports,
    reported: PendingExports,
    backoff: Duration,
    retry_at: Option<Instant>,
}

impl Exports {
    pub(in crate::onion_rollover) fn new(directory: PrivateDirectory, scope: RouteScope) -> Self {
        Self {
            directory,
            scope,
            pending: PendingExports::default(),
            reported: PendingExports::default(),
            backoff: FIRST_RETRY,
            retry_at: None,
        }
    }

    pub(in crate::onion_rollover) fn pending(&self) -> &PendingExports {
        &self.pending
    }

    /// Whether the pending set differs from the last reported one.
    pub(in crate::onion_rollover) fn take_change(&mut self) -> bool {
        let changed = self.pending != self.reported;
        if changed {
            self.reported = self.pending.clone();
        }
        changed
    }

    /// Only a decided handover may be repeated later. An open offer depends
    /// on fresh proof and consent, so its failure stays with the caller.
    pub(in crate::onion_rollover) fn latest(&mut self, state: &HandoverState) -> Result<()> {
        let result = write_exchange(&self.directory, OFFER_FILE, state);
        if result.is_ok() {
            self.pending.latest = false;
        } else if state.decision.is_some() {
            self.pending.latest = true;
        }
        self.schedule();
        result
    }

    pub(in crate::onion_rollover) fn decision(&mut self, state: &HandoverState) -> Result<()> {
        let generation = state.offer.offer.candidate.generation;
        let result = write_decided_exchange(&self.directory, &self.scope, state);
        if result.is_ok() {
            self.pending.decisions.remove(&generation);
        } else {
            self.pending.decisions.insert(generation);
        }
        self.schedule();
        result
    }

    pub(in crate::onion_rollover) fn history(&mut self, completed: &[HandoverState]) -> Result<()> {
        let result = self
            .scope
            .commitment()
            .map_err(|_| "invalid Agent Onion handover scope")
            .and_then(|id| {
                let name = format!("agent-recovery-{}.json", blake3::Hash::from_bytes(id));
                crate::onion_rollover::recovery_export::write_bundle(
                    &self.directory,
                    &name,
                    &self.scope,
                    completed,
                )
            });
        self.pending.history = result.is_err();
        self.schedule();
        result
    }

    /// Resolves at the next retry. The deadline is absolute, so callers may
    /// drop and recreate this future without postponing the retry.
    pub(in crate::onion_rollover) async fn due(&self) {
        match self.retry_at {
            Some(at) => tokio::time::sleep_until(at).await,
            None => pending().await,
        }
    }

    /// Repeat only the pending writes. While an offer is open, it owns the
    /// shared exchange file and an older handover must not replace it.
    pub(in crate::onion_rollover) fn retry(&mut self, completed: &[HandoverState], offer_open: bool) {
        let decisions = self.pending.decisions.clone();
        for state in completed {
            if decisions.contains(&state.offer.offer.candidate.generation) {
                let _ = self.decision(state);
            }
        }
        if self.pending.history {
            let _ = self.history(completed);
        }
        if self.pending.latest
            && !offer_open
            && let Some(state) = completed.last()
        {
            let _ = self.latest(state);
        }
        if !self.pending.is_empty() {
            self.defer();
        }
    }

    /// Double the wait up to its bound. The attempts themselves are not
    /// limited because a hold may outlast any fixed number of them.
    pub(in crate::onion_rollover) fn defer(&mut self) {
        self.backoff = self.backoff.saturating_mul(2).min(MAX_RETRY);
        self.retry_at = Some(Instant::now() + self.backoff);
    }

    fn schedule(&mut self) {
        if self.pending.is_empty() {
            self.backoff = FIRST_RETRY;
            self.retry_at = None;
        } else if self.retry_at.is_none() {
            self.retry_at = Some(Instant::now() + self.backoff);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

    fn scope() -> RouteScope {
        RouteScope {
            deployment: "deployment".into(),
            service: "internal-service".into(),
            plane: RolloverPlane::Internal,
            node: "owner".into(),
            transport_fingerprint: [1; 32],
            tenant: "tenant".into(),
            recipient_node: "agent".into(),
            recipient_fingerprint: [2; 32],
            enrollment_revision: 3,
            policy_revision: 4,
            authority_id: "authority".into(),
            authority_version: 1,
        }
    }

    fn committed() -> std::result::Result<HandoverState, Box<dyn std::error::Error>> {
        let offer = RouteOffer {
            version: VERSION,
            scope: scope(),
            prior: RouteVersion {
                generation: 1,
                locator: "aibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibaeaqcaibejsqd.onion:443"
                    .into(),
            },
            prior_high_water: 1,
            prior_record: [3; 32],
            prior_lineage: [3; 32],
            candidate: RouteVersion {
                generation: 2,
                locator: "ambqgaydambqgaydambqgaydambqgaydambqgaydambqgaydambqoyyd.onion:443"
                    .into(),
            },
            rotation_id: [4; 16],
            probe_nonce: [5; 32],
            not_before_ms: 100,
            expires_at_ms: 200,
        };
        let decision = RouteDecision {
            version: VERSION,
            offer_digest: offer.commitment()?,
            rotation_id: offer.rotation_id,
            candidate_generation: 2,
            decided_at_ms: 150,
            decision_epoch: 1,
            kind: DecisionKind::Commit {
                drain_until_ms: 160,
            },
        };
        Ok(HandoverState {
            offer: SignedOffer {
                offer,
                signature: vec![6; ML_DSA_87_SIGNATURE_BYTES],
            },
            decision: Some(SignedDecision {
                decision,
                signature: vec![7; ML_DSA_87_SIGNATURE_BYTES],
            }),
            progress: HandoverProgress {
                required: 1,
                staged: 1,
                committed: 0,
            },
        })
    }

    /// The directory stays the same inode but is refused while not private.
    fn private(path: &Path, private: bool) -> std::io::Result<()> {
        let mode = if private { 0o700 } else { 0o755 };
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    }

    fn files(path: &Path) -> std::io::Result<usize> {
        Ok(std::fs::read_dir(path)?.count())
    }

    #[tokio::test(start_paused = true)]
    async fn failed_commit_exports_are_retried_until_the_recipient_can_read_them() -> TestResult {
        let root = tempfile::tempdir()?;
        private(root.path(), true)?;
        let mut exports = Exports::new(PrivateDirectory::open(root.path())?, scope());
        let state = committed()?;
        let completed = [state.clone()];

        private(root.path(), false)?;
        assert!(exports.decision(&state).is_err());
        assert!(exports.history(&completed).is_err());
        assert!(exports.latest(&state).is_err());
        assert_eq!(
            exports.pending().to_string(),
            "exchange, decision-2, history"
        );
        assert!(exports.take_change() && !exports.take_change());

        let start = Instant::now();
        exports.due().await;
        assert!(start.elapsed() >= FIRST_RETRY);
        exports.retry(&completed, false);
        assert!(!exports.take_change());
        assert_eq!(files(root.path())?, 0);

        private(root.path(), true)?;
        exports.due().await;
        assert!(start.elapsed() >= FIRST_RETRY * 3);
        exports.retry(&completed, false);
        assert_eq!(exports.pending().to_string(), "none");
        assert!(exports.take_change());
        assert_eq!(files(root.path())?, 3);
        let exchanged = HandoverState::from_wire(&std::fs::read(root.path().join(OFFER_FILE))?)?;
        assert!(exchanged.offer == state.offer && exchanged.decision == state.decision);
        // An export is no receipt. The hold still waits for the recipient.
        assert!(!confirmation_complete(Some(exchanged.progress)));
        assert!(exports.retry_at.is_none() && exports.backoff == FIRST_RETRY);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn retry_backoff_is_bounded_and_survives_short_waits() -> TestResult {
        let root = tempfile::tempdir()?;
        private(root.path(), true)?;
        let mut exports = Exports::new(PrivateDirectory::open(root.path())?, scope());
        let state = committed()?;
        private(root.path(), false)?;
        assert!(exports.latest(&state).is_err());

        // The hold polls in short slices and must not restart the timer.
        let start = Instant::now();
        while tokio::time::timeout(Duration::from_millis(100), exports.due())
            .await
            .is_err()
        {
            assert!(start.elapsed() < FIRST_RETRY * 2);
        }
        for _ in 0..12 {
            exports.retry(std::slice::from_ref(&state), false);
            assert!(exports.backoff <= MAX_RETRY);
        }
        assert!(exports.backoff == MAX_RETRY && exports.retry_at.is_some());
        private(root.path(), true)?;
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn retry_neither_repeats_nor_replaces_an_open_offer() -> TestResult {
        let root = tempfile::tempdir()?;
        private(root.path(), true)?;
        let mut exports = Exports::new(PrivateDirectory::open(root.path())?, scope());
        let state = committed()?;
        let open = HandoverState {
            decision: None,
            ..state.clone()
        };

        private(root.path(), false)?;
        assert!(exports.latest(&open).is_err());
        assert!(exports.pending().is_empty() && exports.retry_at.is_none());
        assert!(exports.latest(&state).is_err());
        private(root.path(), true)?;
        exports.retry(std::slice::from_ref(&state), true);
        assert_eq!(exports.pending().to_string(), "exchange");
        assert_eq!(files(root.path())?, 0);
        exports.latest(&open)?;
        assert!(exports.pending().is_empty());
        exports.retry(std::slice::from_ref(&state), false);
        let exchanged = HandoverState::from_wire(&std::fs::read(root.path().join(OFFER_FILE))?)?;
        assert!(exchanged.decision.is_none());
        Ok(())
    }
}
