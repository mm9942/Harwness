use harw_cloud_gateway::fleet::wire::{
    COMPILE_LOOKUP_PATH, COMPILE_START_PATH, CompileSelector, CompileStartRequest,
};
pub use harw_cloud_gateway::fleet::wire::{
    CompileArtifactProblem as FleetCompileArtifactProblem,
    CompileArtifactSummary as FleetCompileArtifact, CompileAttempt as FleetCompileAttempt,
    CompileOutcome as FleetCompileOutcome,
};
use serde::{Deserialize, Serialize};

use super::{
    ActorPin, FleetClient, FleetDialer, FleetError, FleetReceiptReader, FleetWorker,
    FleetWorkerProfile, NodeIdentity, Result, canonical_onion, require_pin,
};

const MAX_RECEIPT_BYTES: usize = 8 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Fields {
    version: u8,
    actor: ActorPin,
    selector: CompileSelector,
}

/// Read-only selector for an exact local approval on the original Worker.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FleetCompileReceipt(Fields);

impl FleetCompileReceipt {
    /// Encode before submission so an uncertain response cannot lose lookup.
    pub fn token(&self) -> Result<String> {
        serde_json::to_string(&self.0).map_err(|_| FleetError::Invalid)
    }

    /// Imports a bounded selector. The Worker still authenticates the
    /// original Member, registration and current source on every lookup.
    pub fn parse(token: &str) -> Result<Self> {
        if token.len() > MAX_RECEIPT_BYTES {
            return Err(FleetError::Invalid);
        }
        let fields: Fields = serde_json::from_str(token).map_err(|_| FleetError::Invalid)?;
        if fields.version != 1
            || !super::valid_label(&fields.actor.node)
            || fields.actor.fingerprint == [0; 32]
            || !fields.selector.valid()
        {
            return Err(FleetError::Invalid);
        }
        canonical_onion(&fields.selector.worker.onion)?;
        Ok(Self(fields))
    }
}

/// Single-use SDK handle for a previously approved local compile.
pub struct FleetCompile {
    worker: FleetWorker,
    receipt: FleetCompileReceipt,
    attempted: bool,
}

impl FleetCompile {
    /// Read-only original selector. Persist it before submitting.
    pub fn receipt(&self) -> &FleetCompileReceipt {
        &self.receipt
    }
}

impl FleetClient {
    /// Selects one Worker-local approval by exact opaque ID and digest.
    /// The caller cannot select a command, source path or output destination.
    pub fn prepare_compile(
        &self,
        worker: &FleetWorker,
        registration: &str,
        approval: [u8; 32],
    ) -> Result<FleetCompile> {
        self.require_worker(worker)?;
        let selector = CompileSelector {
            fleet: worker.scope.fleet.clone(),
            worker: worker.profile.control.clone(),
            worker_epoch: worker.epoch,
            registration: registration.to_owned(),
            approval,
        };
        if !selector.valid() {
            return Err(FleetError::Invalid);
        }
        Ok(FleetCompile {
            worker: worker.clone(),
            receipt: FleetCompileReceipt(Fields {
                version: 1,
                actor: self.actor.clone(),
                selector,
            }),
            attempted: false,
        })
    }

    /// Submits once to the exact active Hub and selected original Worker.
    /// Use the original read-only receipt after an uncertain result.
    pub async fn submit_compile(&self, compile: &mut FleetCompile) -> Result<FleetCompileOutcome> {
        let worker = &compile.worker;
        self.require_worker(worker)?;
        if std::mem::replace(&mut compile.attempted, true) {
            return Err(FleetError::Expired);
        }
        self.call_checked(
            COMPILE_START_PATH,
            &CompileStartRequest {
                selector: compile.receipt.0.selector.clone(),
                hub: worker.hub.clone(),
            },
            true,
            || self.require_worker(worker).is_ok(),
        )
        .await
    }
}

impl FleetReceiptReader {
    /// Reads the original compile result on its independently pinned Worker.
    pub async fn compile(
        &self,
        worker: &FleetWorkerProfile,
        receipt: &FleetCompileReceipt,
    ) -> Result<FleetCompileOutcome> {
        let actor = ActorPin::from_context(&self.context)?;
        if actor != receipt.0.actor || worker.control != receipt.0.selector.worker {
            return Err(FleetError::ForeignSource);
        }
        require_pin(&self.context, &self.trust, &worker.service)?;
        let connector = self
            .context
            .onion_connector()
            .await
            .map_err(|_| FleetError::Unavailable)?;
        let profile = &worker.service;
        require_pin(&self.context, &self.trust, profile)?;
        let dialer = FleetDialer::new(
            self.context.fleet_caller().clone(),
            connector.onion_client_owner(),
        );
        let target = NodeIdentity {
            node_id: profile.0.node_id().clone(),
            public_key: profile.public_key().to_vec(),
            key_ref: String::new(),
        };
        let result = dialer
            .call_while(
                &worker.control,
                &target,
                COMPILE_LOOKUP_PATH,
                &receipt.0.selector,
                || require_pin(&self.context, &self.trust, profile).is_ok(),
            )
            .await
            .map_err(|error| FleetError::from_wire(error, false))?;
        require_pin(&self.context, &self.trust, profile)?;
        Ok(result)
    }
}
