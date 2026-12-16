use std::{path::Path, sync::Arc};

use harw_cloud_gateway::fleet::{
    HubBinding, HubStore, PeerBinding, PreparedCandidate, Role, TransferOutcome, Transition,
    wire::{ADVANCE_PATH, AdvanceRequest, BEGIN_PATH, BeginRequest, OUTCOME_PATH, OutcomeRequest},
};

use super::{
    FleetClient, FleetError, FleetOperationId, FleetPeer, FleetSnapshot, Result, Scope, bind,
    canonical_onion, require_pin, valid_label,
};
use crate::ConnectionProfile;

/// An existing local candidate preparation recovered from its private journal.
///
/// The selected predecessor still verifies current enrollment and independently
/// probes the candidate. A public profile alone cannot construct this handle.
pub struct FleetLocalCandidate {
    scope: Scope,
    profile: ConnectionProfile,
    store: HubStore,
    preparation: PreparedCandidate,
}

/// One fixed handover operation. Only the original predecessor may advance it.
pub struct FleetHandover {
    candidate: Arc<FleetLocalCandidate>,
    receipt: FleetHandoverReceipt,
    request: BeginRequest,
    attempted: bool,
}

/// Original source and operation selector for a read-only handover lookup.
#[derive(Clone, Debug)]
pub struct FleetHandoverReceipt(ReceiptFields);

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptFields {
    version: u8,
    scope: Scope,
    id: String,
    digest: [u8; 32],
    predecessor: HubBinding,
    candidate: PeerBinding,
}

impl FleetHandoverReceipt {
    /// The original identifier for this handover.
    #[must_use]
    pub fn operation_id(&self) -> &str {
        &self.0.id
    }

    /// Fleet in which the operation was prepared.
    #[must_use]
    pub fn fleet_id(&self) -> &str {
        &self.0.scope.fleet
    }

    /// Checks the original device binding before using a retained receipt
    /// as local routing metadata. A live Fleet operation still authenticates
    /// the device and applies the current role.
    #[must_use]
    pub fn belongs_to_caller(&self, node: &str, fingerprint: [u8; 32]) -> bool {
        self.0.scope.actor.node == node && self.0.scope.actor.fingerprint == fingerprint
    }

    /// The original predecessor which recorded the operation.
    #[must_use]
    pub fn predecessor(&self) -> FleetPeer<'_> {
        FleetPeer(&self.0.predecessor.endpoint)
    }

    /// The exact candidate selected in the local preparation.
    #[must_use]
    pub fn candidate(&self) -> FleetPeer<'_> {
        FleetPeer(&self.0.candidate)
    }

    /// Predecessor generation bound at preparation.
    #[must_use]
    pub fn predecessor_generation(&self) -> u64 {
        self.0.predecessor.generation
    }

    /// Membership revision bound at preparation.
    #[must_use]
    pub fn predecessor_revision(&self) -> u64 {
        self.0.predecessor.revision
    }

    /// Saves the read-only original source and operation selector.
    pub fn token(&self) -> Result<String> {
        serde_json::to_string(&self.0).map_err(|_| FleetError::Invalid)
    }

    /// Restores a bounded receipt selector. The authenticated predecessor
    /// still checks the original device and its current enrollment.
    pub fn parse(token: &str) -> Result<Self> {
        if token.len() > 8 * 1024 {
            return Err(FleetError::Invalid);
        }
        let receipt: ReceiptFields =
            serde_json::from_str(token).map_err(|_| FleetError::Invalid)?;
        FleetOperationId::new(&receipt.id)?;
        if receipt.version != 1
            || !valid_label(&receipt.scope.fleet)
            || !valid_label(&receipt.scope.actor.node)
            || receipt.scope.actor.fingerprint == [0; 32]
            || receipt.predecessor.endpoint != receipt.scope.hub
            || !receipt.predecessor.endpoint.valid()
            || !receipt.candidate.valid()
            || receipt.predecessor.generation == 0
            || receipt.predecessor.revision == 0
            || receipt.digest == [0; 32]
        {
            return Err(FleetError::Invalid);
        }
        let candidate = canonical_onion(&receipt.candidate.onion)?;
        let predecessor = canonical_onion(&receipt.predecessor.endpoint.onion)?;
        if candidate.host() == predecessor.host()
            || receipt.candidate.node == receipt.predecessor.endpoint.node
            || receipt.candidate.fingerprint == receipt.predecessor.endpoint.fingerprint
        {
            return Err(FleetError::Invalid);
        }
        Ok(Self(receipt))
    }

    fn verify(&self, outcome: TransferOutcome) -> Result<FleetHandoverOutcome> {
        let next = self
            .0
            .predecessor
            .generation
            .checked_add(1)
            .ok_or(FleetError::Invalid)?;
        let check = |transition: &Transition| {
            if transition.fleet != self.0.scope.fleet
                || transition.operation != self.0.id
                || transition.digest != self.0.digest
                || transition.successor != next
            {
                return Err(FleetError::ForeignSource);
            }
            Ok(())
        };
        match outcome {
            TransferOutcome::Unknown => Ok(FleetHandoverOutcome::Unknown),
            TransferOutcome::Pending(transition) => {
                check(&transition)?;
                Ok(FleetHandoverOutcome::Pending)
            }
            TransferOutcome::Surrendered(decision) => {
                check(&decision.stage.transition)?;
                if decision.previous != self.0.predecessor || decision.candidate != self.0.candidate
                {
                    return Err(FleetError::ForeignSource);
                }
                Ok(FleetHandoverOutcome::Surrendered)
            }
            TransferOutcome::Committed(receipt) => {
                let decision = &receipt.surrender.decision;
                check(&decision.stage.transition)?;
                if decision.previous != self.0.predecessor
                    || decision.candidate != self.0.candidate
                    || receipt.current.endpoint != self.0.candidate
                    || receipt.current.generation != next
                {
                    return Err(FleetError::ForeignSource);
                }
                Ok(FleetHandoverOutcome::Committed { generation: next })
            }
        }
    }
}

impl FleetHandover {
    /// A read-only selector that can be retained across a lost response.
    #[must_use]
    pub fn receipt(&self) -> &FleetHandoverReceipt {
        &self.receipt
    }
}

/// Durable status of the original cooperative transfer.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[non_exhaustive]
pub enum FleetHandoverOutcome {
    /// The predecessor has no confirmed outcome for this operation.
    Unknown,
    /// The predecessor is obtaining the required fences.
    Pending,
    /// The predecessor recorded its irreversible surrender.
    Surrendered,
    /// The successor committed this generation.
    Committed {
        /// Generation durably assigned to the successor.
        generation: u64,
    },
}

impl FleetClient {
    /// Restores an existing preparation from the local candidate's private
    /// journal. The live predecessor verifies the same candidate independently.
    pub fn load_local_candidate(
        &self,
        snapshot: &FleetSnapshot,
        candidate: &ConnectionProfile,
        private_journal: &Path,
        preparation_id: &FleetOperationId,
    ) -> Result<Arc<FleetLocalCandidate>> {
        self.require_scope(&snapshot.scope)?;
        let previous = snapshot.active()?;
        require_pin(&self.context, &self.trust, candidate)?;
        let locator = candidate.0.onion().ok_or(FleetError::Invalid)?;
        let endpoint = bind(candidate, locator)?;
        if endpoint.node == self.hub.node
            || endpoint.fingerprint == self.hub.fingerprint
            || endpoint.node == self.actor.node
            || endpoint.fingerprint == self.actor.fingerprint
            || locator.host() == self.profile.0.onion().ok_or(FleetError::Invalid)?.host()
        {
            return Err(FleetError::ForeignSource);
        }
        let grant = snapshot
            .wire
            .candidates
            .iter()
            .find(|row| {
                row.revoked.is_none()
                    && row.grant.role == Role::HubCandidate
                    && row.grant.endpoint == endpoint
                    && row.grant.host.node == self.actor.node
                    && row.grant.host.fingerprint == self.actor.fingerprint
            })
            .ok_or(FleetError::Denied)?;
        let store = HubStore::open(private_journal, &snapshot.scope.fleet, &endpoint)
            .map_err(|error| FleetError::from_wire(error, false))?;
        let preparation = store
            .read(|journal| {
                journal.local_preparation(
                    preparation_id.as_str(),
                    previous,
                    &self.actor.node,
                    self.actor.fingerprint,
                )
            })
            .map_err(|error| FleetError::from_wire(error, false))?;
        if preparation.actor != grant.grant.host
            || preparation.endpoint != endpoint
            || preparation.fleet != snapshot.scope.fleet
        {
            return Err(FleetError::ForeignSource);
        }
        Ok(Arc::new(FleetLocalCandidate {
            scope: snapshot.scope.clone(),
            profile: candidate.clone(),
            store,
            preparation,
        }))
    }

    /// Creates a single-use handover intent from the locally prepared proof.
    pub fn prepare_handover(
        &self,
        candidate: Arc<FleetLocalCandidate>,
        id: FleetOperationId,
    ) -> Result<FleetHandover> {
        self.require_scope(&candidate.scope)?;
        require_pin(&self.context, &self.trust, &candidate.profile)?;
        let request = BeginRequest {
            id: id.0.clone(),
            preparation: candidate.preparation.clone(),
        };
        let digest = request.digest().map_err(|_| FleetError::Invalid)?;
        let receipt = FleetHandoverReceipt(ReceiptFields {
            version: 1,
            scope: candidate.scope.clone(),
            id: id.0,
            digest,
            predecessor: candidate.preparation.previous.clone(),
            candidate: candidate.preparation.endpoint.clone(),
        });
        Ok(FleetHandover {
            candidate,
            receipt,
            request,
            attempted: false,
        })
    }

    /// Begins the exact cooperative handover once, after rechecking the local proof.
    pub async fn begin_handover(
        &self,
        operation: &mut FleetHandover,
    ) -> Result<FleetHandoverOutcome> {
        self.require_scope(&operation.receipt.0.scope)?;
        require_pin(&self.context, &self.trust, &operation.candidate.profile)?;
        if std::mem::replace(&mut operation.attempted, true) {
            return Err(FleetError::Expired);
        }
        operation
            .candidate
            .store
            .read(|journal| journal.confirm_preparation(&operation.request.preparation))
            .map_err(|error| FleetError::from_wire(error, false))?;
        let outcome = self
            .call_checked(BEGIN_PATH, &operation.request, true, || {
                require_pin(&self.context, &self.trust, &operation.candidate.profile).is_ok()
            })
            .await?;
        operation
            .receipt
            .verify(outcome)
            .map_err(|_| FleetError::OutcomeUnknown)
    }

    /// Asks the original predecessor to advance an already recorded handover.
    /// The same operation ID and digest must still identify its durable record.
    pub async fn advance_handover(
        &self,
        operation: &FleetHandover,
    ) -> Result<FleetHandoverOutcome> {
        let receipt = &operation.receipt;
        self.require_scope(&receipt.0.scope)?;
        require_pin(&self.context, &self.trust, &operation.candidate.profile)?;
        let outcome = self
            .call_checked(
                ADVANCE_PATH,
                &AdvanceRequest {
                    id: receipt.0.id.clone(),
                    digest: receipt.0.digest,
                },
                true,
                || require_pin(&self.context, &self.trust, &operation.candidate.profile).is_ok(),
            )
            .await?;
        receipt
            .verify(outcome)
            .map_err(|_| FleetError::OutcomeUnknown)
    }

    /// Reconciles Worker adoption on the independently selected, committed
    /// successor. Call this on a client pinned to the original candidate.
    pub async fn adopt_handover(&self, operation: &FleetHandover) -> Result<FleetHandoverOutcome> {
        let receipt = &operation.receipt;
        self.require_scope(&Scope {
            fleet: receipt.0.scope.fleet.clone(),
            hub: receipt.0.candidate.clone(),
            actor: receipt.0.scope.actor.clone(),
        })?;
        let outcome = self
            .call(
                OUTCOME_PATH,
                &OutcomeRequest {
                    id: receipt.0.id.clone(),
                },
                false,
            )
            .await?;
        if !matches!(
            receipt.verify(outcome)?,
            FleetHandoverOutcome::Committed { .. }
        ) {
            return Err(FleetError::Stale);
        }
        let outcome = self
            .call(
                ADVANCE_PATH,
                &AdvanceRequest {
                    id: receipt.0.id.clone(),
                    digest: receipt.0.digest,
                },
                true,
            )
            .await?;
        receipt
            .verify(outcome)
            .map_err(|_| FleetError::OutcomeUnknown)
    }

    /// Reads the exact original operation on the pinned predecessor.
    pub async fn handover_outcome(
        &self,
        receipt: &FleetHandoverReceipt,
    ) -> Result<FleetHandoverOutcome> {
        self.require_scope(&receipt.0.scope)?;
        let outcome = self
            .call(
                OUTCOME_PATH,
                &OutcomeRequest {
                    id: receipt.0.id.clone(),
                },
                false,
            )
            .await?;
        receipt.verify(outcome)
    }
}
