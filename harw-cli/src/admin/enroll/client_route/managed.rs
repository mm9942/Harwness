use harw_node_transport::{NodeIdentity, NodeVerifier as _};
use harw_protocol::channel::CLIENT_ONION_SERVICE;
use harw_protocol::onion_rollover::{
    CommittedAck, DecisionKind, Digest, RolloverPlane, RouteVersion, SignedDecision, SignedOffer,
    VERSION, digest,
};
use harw_session_remote::rollover::{
    LocatorAuthority, LocatorGeneration, RolloverEnrollment, archive::DecisionArchive,
};
use harw_types::NodeId;
use serde::Deserialize;
use std::fs::File;
use std::io::Read;
use std::path::Path;

use super::{Result, Retained, ServerIdentity, UNAVAILABLE};
use crate::onion_rollover::{
    PrivateDirectory,
    recipients::{Controller, controller_checkpoint, verify_enrollment},
};
use crate::session_listener::{PEERS_FILE, decode_hex, parse_peers};

const STATE: &str = "controller-v1.json";
const WAL: &str = "controller-v1.pending";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    version: u16,
    anchor: Digest,
    #[serde(default)]
    archive: DecisionArchive,
    history: Vec<Transition>,
    pending: Option<SignedOffer>,
    staged: Option<Stage>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Transition {
    offer: SignedOffer,
    decision: SignedDecision,
    stage: Option<Stage>,
    confirmation: Option<CommittedAck>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Stage {
    publication: u64,
    challenge: Digest,
    checkpoint: Digest,
    observed_at_ms: u64,
}

impl Stage {
    fn verify(&self, reservation: &SignedOffer, anchor: Digest) -> Result<()> {
        let offer = &reservation.offer;
        if self.publication == 0
            || self.challenge == [0; 32]
            || !offer.is_live(self.observed_at_ms)
            || offer.staged_checkpoint(anchor).map_err(|_| UNAVAILABLE)? != self.checkpoint
        {
            return Err(UNAVAILABLE);
        }
        Ok(())
    }
}

/// Read only independently pinned public inputs. A pending reservation can
/// advance the high-water mark but never selects the profile's route.
pub(super) fn current(
    server: &ServerIdentity,
    remote: &Path,
    tenant: &str,
    path: &Path,
    (anchor, active): Retained,
) -> Result<String> {
    let dir = PrivateDirectory::open(path.parent().ok_or(UNAVAILABLE)?)?;
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(UNAVAILABLE)?;
    let (config_file, bytes) = read(&dir, name, 128 * 1024)?;
    let config = Controller::decode(&bytes)?;
    let enrollment = config.enrollment(server, remote, tenant, anchor)?;
    let journal = PrivateDirectory::open(&config.journal_directory)?;
    let stable = || {
        if journal.file(WAL)?.is_some() {
            return Err(UNAVAILABLE);
        }
        verify_enrollment(&journal, remote, &config.scope, anchor, &config.recipients)
    };
    stable()?;
    let (state_file, bytes) = read(&journal, STATE, 2 * 1024 * 1024)?;
    let mut state: Journal = serde_json::from_slice(&bytes).map_err(|_| UNAVAILABLE)?;
    if state.version != VERSION || state.anchor != anchor {
        return Err(UNAVAILABLE);
    }
    state
        .archive
        .restore(&journal.dir, anchor, &mut state.history)
        .map_err(|_| UNAVAILABLE)?;
    let (record, version) = state.committed(&enrollment, &config)?;
    dir.still_owned()?;
    journal.still_owned()?;
    if active != record
        || !dir.same_file(name, &config_file)?
        || !journal.same_file(STATE, &state_file)?
    {
        return Err(UNAVAILABLE);
    }
    stable()?;
    Ok(version.locator)
}

impl Controller {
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
            || self
                .genesis
                .anchor(scope, digest(&key))
                .map_err(|_| UNAVAILABLE)?
                != anchor
        {
            return Err(UNAVAILABLE);
        }
        let profile = server.onion_profile(&self.genesis.locator)?;
        let authority = LocatorAuthority::from_trusted_key(
            scope.authority_id.clone(),
            scope.authority_version,
            key,
        )
        .map_err(|_| UNAVAILABLE)?;
        let recipient = NodeIdentity {
            node_id: NodeId::try_from_str(&scope.recipient_node).map_err(|_| UNAVAILABLE)?,
            public_key: decode_hex(&self.recipient_public_key_hex).ok_or(UNAVAILABLE)?,
            key_ref: String::new(),
        };
        let text = crate::session_serve_remote::read_peer_pins(&remote.join(PEERS_FILE))
            .map_err(|_| UNAVAILABLE)?;
        let (peers, skipped) = parse_peers(&text);
        if skipped != 0
            || !peers
                .sealed_peer_verifier()
                .is_some_and(|pins| pins.matches_pin(&recipient.node_id, &recipient.public_key))
        {
            return Err(UNAVAILABLE);
        }
        RolloverEnrollment::from_trusted_profile(
            scope.clone(),
            &profile,
            &recipient,
            authority,
            LocatorGeneration::FIRST,
        )
        .map_err(|_| UNAVAILABLE)
    }
}

impl Journal {
    fn committed(
        &self,
        enrollment: &RolloverEnrollment,
        config: &Controller,
    ) -> Result<(Digest, RouteVersion)> {
        let current = enrollment
            .verify_client_publication(
                self.history.iter().map(|row| (&row.offer, &row.decision)),
                self.pending.as_ref(),
            )
            .map_err(|_| UNAVAILABLE)?;
        let anchor = self.anchor;
        let mut active = anchor;
        let mut lineage = anchor;
        let mut high_water = config.genesis.generation;
        let floor = config
            .retained_checkpoint
            .unwrap_or_else(|| controller_checkpoint(anchor, anchor, anchor, high_water, None));
        let mut retained =
            controller_checkpoint(anchor, active, lineage, high_water, None) == floor;
        for (index, row) in self.history.iter().enumerate() {
            let offer = &row.offer.offer;
            let decision = &row.decision.decision;
            if decision.decision_epoch != index as u64 + 1 {
                return Err(UNAVAILABLE);
            }
            high_water = offer.candidate.generation;
            retained |= controller_checkpoint(
                anchor,
                active,
                lineage,
                high_water,
                Some(decision.offer_digest),
            ) == floor;
            lineage = decision.commitment().map_err(|_| UNAVAILABLE)?;
            if let Some(stage) = &row.stage {
                stage.verify(&row.offer, anchor)?;
            }
            if matches!(decision.kind, DecisionKind::Commit { .. }) {
                let stage = row.stage.as_ref().ok_or(UNAVAILABLE)?;
                if decision
                    .decided_at_ms
                    .checked_sub(stage.observed_at_ms)
                    .is_none_or(|age| age > 120_000)
                {
                    return Err(UNAVAILABLE);
                }
                active = lineage;
            }
            if let Some(receipt) = &row.confirmation {
                let expected = CommittedAck::from_transition(offer, decision, anchor)
                    .map_err(|_| UNAVAILABLE)?;
                if *receipt != expected {
                    return Err(UNAVAILABLE);
                }
            }
            retained |= controller_checkpoint(anchor, active, lineage, high_water, None) == floor;
        }
        if let Some(reservation) = &self.pending {
            if let Some(stage) = &self.staged {
                stage.verify(reservation, anchor)?;
            }
            high_water = reservation.offer.candidate.generation;
            let pending = reservation.offer.commitment().map_err(|_| UNAVAILABLE)?;
            retained |=
                controller_checkpoint(anchor, active, lineage, high_water, Some(pending)) == floor;
        } else if self.staged.is_some() {
            return Err(UNAVAILABLE);
        }
        if !retained || current.0 != active {
            return Err(UNAVAILABLE);
        }
        config.active_generation(&current.1, high_water)?;
        Ok(current)
    }
}

fn read(dir: &PrivateDirectory, name: &str, limit: usize) -> Result<(File, Vec<u8>)> {
    let file = dir.file(name)?.ok_or(UNAVAILABLE)?;
    let mut bytes = Vec::new();
    (&file)
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNAVAILABLE)?;
    if bytes.len() > limit {
        return Err(UNAVAILABLE);
    }
    Ok((file, bytes))
}
