use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

use harw_node_transport::{NodeIdentity, NodeVerifier as _};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{
    DecisionKind, Digest, RolloverPlane, RouteScope, RouteVersion, SignedDecision, SignedOffer,
    VERSION, digest,
};
use harw_session_remote::rollover::{
    LocatorAuthority, LocatorGeneration, MAX_RECOVERY_BUNDLE_BYTES, RecoveryBundle,
    RolloverEnrollment,
};
use harw_types::NodeId;
use serde::{Deserialize, Serialize};

use super::{Result, Retained, ServerIdentity, UNAVAILABLE};
use crate::onion_rollover::PrivateDirectory;
use crate::session_listener::{PEERS_FILE, decode_hex, parse_peers};

const STATE: &str = "controller-v1.json";
const WAL: &str = "controller-v1.pending";

// Read only the public pins and completed transitions. Never open signer
// storage, acquire the writer lease or try to reconcile a pending write.
#[derive(Deserialize)]
struct Config {
    version: u16,
    scope: RouteScope,
    recipient_public_key_hex: String,
    authority_public_key_hex: String,
    journal_directory: PathBuf,
    genesis: RouteVersion,
}

#[derive(Deserialize)]
struct Journal {
    version: u16,
    anchor: Digest,
    history: Vec<Transition>,
}

#[derive(Deserialize, Serialize)]
struct Transition {
    offer: SignedOffer,
    decision: SignedDecision,
}

pub(super) fn current(
    server: &ServerIdentity,
    remote: &Path,
    tenant: &str,
    path: &Path,
    (anchor, active): Retained,
) -> Result<String> {
    let dir = PrivateDirectory::open(path.parent().ok_or(UNAVAILABLE)?)?;
    let name = path.file_name().and_then(|name| name.to_str()).ok_or(UNAVAILABLE)?;
    let (config_file, config): (_, Config) = read(&dir, name, 128 * 1024)?;
    let enrollment = config.enrollment(server, remote, tenant, anchor)?;
    let journal = PrivateDirectory::open(&config.journal_directory)?;
    if journal.file(WAL)?.is_some() {
        return Err(UNAVAILABLE);
    }
    let (state_file, state): (_, Journal) = read(&journal, STATE, MAX_RECOVERY_BUNDLE_BYTES)?;
    if state.version != VERSION || state.anchor != anchor {
        return Err(UNAVAILABLE);
    }
    let bundle = state.bundle()?;
    enrollment.verify_hub_observer_history(bundle.as_ref()).map_err(|_| UNAVAILABLE)?;
    // Abort advances lineage only. Pending offers, staging and proposal
    // storage never select a locator, even if they name a reachable service.
    let mut record = anchor;
    let mut locator = config.genesis.locator;
    if let Some((offer, signed)) = bundle.as_ref().and_then(|bundle| {
        bundle.transitions().iter().rev().find(|(_, signed)| {
            matches!(signed.decision.kind, DecisionKind::Commit { .. })
        })
    }) {
        record = signed.decision.commitment().map_err(|_| UNAVAILABLE)?;
        locator.clone_from(&offer.offer.candidate.locator);
    }
    dir.still_owned()?;
    journal.still_owned()?;
    if active != record
        || !dir.same_file(name, &config_file)?
        || !journal.same_file(STATE, &state_file)?
        || journal.file(WAL)?.is_some()
    {
        return Err(UNAVAILABLE);
    }
    Ok(locator)
}

impl Config {
    fn enrollment(
        &self,
        server: &ServerIdentity,
        remote: &Path,
        tenant: &str,
        anchor: Digest,
    ) -> Result<RolloverEnrollment> {
        let scope = &self.scope;
        let key = decode_hex(&self.authority_public_key_hex).ok_or(UNAVAILABLE)?;
        if self.version != VERSION
            || scope.plane != RolloverPlane::Client
            || scope.service != CLIENT_ONION_SERVICE
            || scope.tenant != tenant
            || self.genesis.generation != LocatorGeneration::FIRST.get()
            || self.genesis.anchor(scope, digest(&key)).map_err(|_| UNAVAILABLE)? != anchor
        {
            return Err(UNAVAILABLE);
        }
        let profile = server.onion_profile(&self.genesis.locator)?;
        let authority = LocatorAuthority::from_trusted_key(
            scope.authority_id.clone(), scope.authority_version, key,
        ).map_err(|_| UNAVAILABLE)?;
        let recipient = NodeIdentity {
            node_id: NodeId::try_from_str(&scope.recipient_node).map_err(|_| UNAVAILABLE)?,
            public_key: decode_hex(&self.recipient_public_key_hex).ok_or(UNAVAILABLE)?,
            key_ref: String::new(),
        };
        let text = crate::session_serve_remote::read_peer_pins(&remote.join(PEERS_FILE))
            .map_err(|_| UNAVAILABLE)?;
        let (peers, _) = parse_peers(&text);
        if !peers.sealed_peer_verifier().is_some_and(|pins| {
            pins.matches_pin(&recipient.node_id, &recipient.public_key)
        }) {
            return Err(UNAVAILABLE);
        }
        RolloverEnrollment::from_trusted_profile(
            scope.clone(), &profile, &recipient, authority, LocatorGeneration::FIRST,
        ).map_err(|_| UNAVAILABLE)
    }
}

impl Journal {
    fn bundle(&self) -> Result<Option<RecoveryBundle>> {
        if self.history.is_empty() {
            return Ok(None);
        }
        #[derive(Serialize)]
        struct Bundle<'a> {
            version: u16,
            transitions: &'a [Transition],
        }
        let bytes = serde_json::to_vec(&Bundle { version: VERSION, transitions: &self.history })
            .map_err(|_| UNAVAILABLE)?;
        RecoveryBundle::from_json(&bytes).map(Some).map_err(|_| UNAVAILABLE)
    }
}

fn read<T: serde::de::DeserializeOwned>(
    dir: &PrivateDirectory,
    name: &str,
    limit: usize,
) -> Result<(File, T)> {
    let file = dir.file(name)?.ok_or(UNAVAILABLE)?;
    let mut bytes = Vec::new();
    (&file).take(limit as u64 + 1).read_to_end(&mut bytes).map_err(|_| UNAVAILABLE)?;
    if bytes.len() > limit {
        return Err(UNAVAILABLE);
    }
    Ok((file, serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?))
}
