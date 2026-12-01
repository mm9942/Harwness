//! The original source-qualified Begin intent survives a process exit.

use std::{fs::File, path::Path};

use harw_cloud_gateway::fleet::{
    Digest, HubBinding, MembershipChange, PeerBinding, Role, SurrenderVerifier, TransferOutcome,
    Transition,
    wire::{BeginRequest, MembershipRequest},
};
use harw_fsutil::{ensure_owned_directory, open_dir_nofollow};
use harw_node_transport::{NodeIdentity, node_key_fingerprint};
use serde::{Deserialize, Serialize};

use super::{Error, Result, Source};
use crate::fleet_hub_publisher::local_identity::{read, write_new};

const RECEIPT: &str = "handover-receipt-v1.json";
const ENROLLMENT: &str = "candidate-enrollment-receipt-v1.json";

pub(super) struct Journal(File);

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Saved {
    pub request: BeginRequest,
    pub digest: Digest,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Enrollment {
    pub request: MembershipRequest,
    pub origin: HubBinding,
    pub fleet: String,
    pub digest: Digest,
}

impl Journal {
    pub(super) fn open(role: &Path) -> Result<Self> {
        let dir = File::from(open_dir_nofollow(role).map_err(|_| Error::Storage)?);
        ensure_owned_directory(&dir).map_err(|_| Error::Storage)?;
        Ok(Self(dir))
    }

    pub(super) fn read(&self) -> Result<Option<Saved>> {
        let row: Option<Saved> = read(&self.0, RECEIPT).map_err(|_| Error::Storage)?;
        if row
            .as_ref()
            .is_some_and(|row| row.request.digest().ok() != Some(row.digest))
        {
            return Err(Error::Storage);
        }
        Ok(row)
    }

    pub(super) fn record(&self, request: BeginRequest) -> Result<Saved> {
        let digest = request.digest().map_err(|_| Error::Storage)?;
        let row = Saved { request, digest };
        // Exclusive descriptor-relative file, fsync file and role directory.
        write_new(&self.0, RECEIPT, &row).map_err(|_| Error::Storage)?;
        Ok(row)
    }

    pub(super) fn enrollment(&self) -> Result<Option<Enrollment>> {
        let row: Option<Enrollment> = read(&self.0, ENROLLMENT).map_err(|_| Error::Storage)?;
        if row.as_ref().is_some_and(|row| {
            row.request.digest().ok() != Some(row.digest)
                || row.origin.revision != row.request.expected_revision
        }) {
            return Err(Error::Storage);
        }
        Ok(row)
    }

    pub(super) fn record_enrollment(&self, row: &Enrollment) -> Result<()> {
        write_new(&self.0, ENROLLMENT, row).map_err(|_| Error::Storage)
    }
}

pub(super) fn check_enrollment_scope(
    row: &Enrollment,
    source: &Source,
    local: &PeerBinding,
    phone: &NodeIdentity,
) -> Result<()> {
    let MembershipChange::Grant(grant) = &row.request.change else {
        return Err(Error::Denied);
    };
    if row.fleet != source.public.fleet
        || row.origin.endpoint != source.previous.endpoint
        || row.origin.generation != source.previous.generation
        || &grant.endpoint != local
        || grant.role != Role::HubCandidate
        || grant.worker_epoch.is_some()
        || grant.host.node != phone.node_id.as_str()
        || Some(grant.host.fingerprint) != node_key_fingerprint(&phone.public_key)
    {
        return Err(Error::Denied);
    }
    Ok(())
}

pub(super) fn check_scope(
    row: &Saved,
    source: &Source,
    local: &PeerBinding,
    phone: &NodeIdentity,
) -> Result<()> {
    let candidate = &row.request.preparation;
    if candidate.fleet != source.public.fleet
        || candidate.previous.endpoint != source.previous.endpoint
        || candidate.previous.generation != source.previous.generation
        || &candidate.endpoint != local
        || candidate.actor.node != phone.node_id.as_str()
        || Some(candidate.actor.fingerprint) != node_key_fingerprint(&phone.public_key)
    {
        return Err(Error::Denied);
    }
    Ok(())
}

pub(super) fn verify(
    row: &Saved,
    outcome: &TransferOutcome,
    surrender: &SurrenderVerifier,
) -> Result<()> {
    let local = &row.request.preparation;
    let generation = local
        .previous
        .generation
        .checked_add(1)
        .ok_or(Error::OutcomeUnknown)?;
    let expected = Transition {
        fleet: local.fleet.clone(),
        operation: row.request.id.clone(),
        digest: row.digest,
        successor: generation,
    };
    let matches = |decision: &harw_cloud_gateway::fleet::SurrenderDecision| {
        decision.stage.transition == expected
            && decision.previous == local.previous
            && decision.candidate == local.endpoint
            && decision.tenant == local.actor.tenant
    };
    let valid = match outcome {
        TransferOutcome::Unknown => true,
        TransferOutcome::Pending(transition) => transition == &expected,
        TransferOutcome::Surrendered(decision) => matches(decision),
        TransferOutcome::Committed(receipt) => {
            matches(&receipt.surrender.decision)
                && receipt.current.endpoint == local.endpoint
                && receipt.current.generation == generation
                && receipt.current.revision == local.previous.revision
                && surrender.verify(&receipt.surrender).is_ok()
        }
    };
    if valid {
        Ok(())
    } else {
        Err(Error::OutcomeUnknown)
    }
}
