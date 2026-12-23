//! Every additional required recipient of a stopped service. Opening one takes
//! its journal and custody leases. It provisions nothing and settles nothing,
//! so an uncertain write or an unfinished decision refuses the whole call.
use super::*;
use harw_protocol::onion_rollover::HandoverState;
use std::sync::Arc;

/// Read-only projection of one required recipient. The strict controller
/// configuration and the approved roster have already bound these values.
#[derive(Deserialize)]
struct Enrollment {
    scope: RouteScope,
    authority_public_key_hex: String,
    authority_directory: PathBuf,
    journal_directory: PathBuf,
    recovery_directory: PathBuf,
    genesis: RouteVersion,
    genesis_high_water: u64,
    retained_checkpoint: Digest,
}

pub(super) struct Member {
    joined_high_water: u64,
    revision: Digest,
    active: RouteVersion,
    pending: bool,
    completed: Arc<[HandoverState]>,
    // Keeps the recipient's controller lease until the choice has taken effect.
    journal: Journal,
    /// Only an Internal rotation depends on it, the Client one is optional.
    exchange: Option<PrivateDirectory>,
}

impl Member {
    pub(super) fn open(
        participant: &recipients::Participant,
        primary: &RouteScope,
    ) -> Result<Self> {
        let role: Enrollment = serde_json::to_value(participant)
            .and_then(serde_json::from_value)
            .map_err(|_| INVALID)?;
        let public =
            crate::session_listener::decode_hex(&role.authority_public_key_hex).ok_or(INVALID)?;
        let journal = Journal::open_recipient_at(
            &role.journal_directory,
            LocatorSigner::open_scoped(
                &role.authority_directory,
                role.scope,
                public,
                primary.plane,
                &primary.service,
            )?,
            role.genesis,
            role.genesis_high_water,
            role.retained_checkpoint,
            false,
        )?;
        let exchange = (primary.plane == RolloverPlane::Internal)
            .then(|| PrivateDirectory::open(&role.recovery_directory))
            .transpose()?;
        let view = journal.current()?;
        Ok(Self {
            joined_high_water: role.genesis_high_water,
            revision: view.revision,
            active: view.active,
            pending: view.pending.is_some(),
            completed: view.completed,
            journal,
            exchange,
        })
    }

    /// A recipient enrolled on a later route had no part in this Commit.
    pub(super) fn confirmed(&self, main: &HandoverState) -> Result<bool> {
        let offer = &main.offer.offer;
        if offer.candidate.generation <= self.joined_high_water {
            return Ok(true);
        }
        let own = self
            .completed
            .iter()
            .find(|state| state.offer.offer.candidate == offer.candidate)
            .ok_or(INVALID)?;
        match (&own.decision, &main.decision) {
            (Some(own_decision), Some(decision))
                if own.offer.offer.prior == offer.prior
                    && own_decision.decision.kind == decision.decision.kind
                    && own_decision.decision.decided_at_ms == decision.decision.decided_at_ms =>
            {
                Ok(own.progress.committed == own.progress.required)
            }
            _ => Err(INVALID),
        }
    }

    /// Whether this history is exactly the primary's since the enrollment.
    /// Only trailing Aborts may be missing, the next rotation replays those.
    fn follows(&self, main: &store::View) -> Result<()> {
        if self.pending || self.active != main.active {
            return Err(INVALID);
        }
        let mut own = self.completed.iter();
        for state in main
            .completed
            .iter()
            .filter(|state| state.offer.offer.candidate.generation > self.joined_high_water)
        {
            let decision = &state.decision.as_ref().ok_or(INVALID)?.decision;
            let aborted = decision.kind == DecisionKind::Abort;
            let Some(entry) = own.next() else {
                if aborted {
                    continue;
                }
                return Err(INVALID);
            };
            let same = entry.decision.as_ref().is_some_and(|signed| {
                signed.decision.kind == decision.kind
                    && (aborted || signed.decision.decided_at_ms == decision.decided_at_ms)
            });
            if !same
                || entry.offer.offer.prior != state.offer.offer.prior
                || entry.offer.offer.candidate != state.offer.offer.candidate
            {
                return Err(INVALID);
            }
        }
        if own.next().is_some() {
            return Err(INVALID);
        }
        Ok(())
    }

    pub(super) fn still_current(&self) -> Result<()> {
        if self.journal.current()?.revision != self.revision {
            return Err(INVALID);
        }
        self.exchange
            .as_ref()
            .map_or(Ok(()), PrivateDirectory::still_owned)
    }

    pub(super) fn directories(&self) -> impl Iterator<Item = &PrivateDirectory> {
        [self.journal.directory(), self.journal.authority_directory()]
            .into_iter()
            .chain(self.exchange.as_ref())
    }
}

/// Open all of them or none. An Internal peer also has to be in step with the
/// primary, which a Client recipient only proves for a retired generation.
pub(super) fn open_all(
    recipients: &[recipients::Participant],
    primary: &RouteScope,
    view: &store::View,
) -> Result<Vec<Member>> {
    let mut members = Vec::new();
    for participant in recipients {
        let member = Member::open(participant, primary)?;
        if primary.plane == RolloverPlane::Internal {
            member.follows(view)?;
        }
        members.push(member);
    }
    Ok(members)
}
