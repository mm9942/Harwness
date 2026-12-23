//! Group decision write-ahead record. A prepared decision is private. The
//! exact matching primary journal Commit is the only release point.
use super::*;

#[cfg(test)]
mod tests;
use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, unlink_at, write_atomic_at_with_outcome,
};

pub(super) const NAME: &str = "required-decision-v1.pending";
const MAX: u64 = 512 * 1024;
pub(super) const UNCERTAIN: &str = "required recipient decision needs local reconciliation";

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Prepared {
    pub(super) anchor: Digest,
    pub(super) revision: Digest,
    pub(super) decision: SignedDecision,
}

#[derive(Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub(super) struct Intent {
    pub(super) version: u16,
    pub(super) candidate: RouteVersion,
    pub(super) primary: Prepared,
    pub(super) participants: Vec<Prepared>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    Staged,
    Committed,
    Aborted,
}

impl Prepared {
    /// Match the exact retained reservation, never a generation alone.
    fn check(&self, journal: &Journal, candidate: &RouteVersion) -> Result<Position> {
        if self.anchor != journal.anchor()?
            || self.decision.decision.candidate_generation != candidate.generation
            || !matches!(self.decision.decision.kind, DecisionKind::Commit { .. })
        {
            return Err(UNCERTAIN);
        }
        let transcript = self.decision.decision.transcript().map_err(|_| UNCERTAIN)?;
        ParsedPublicKey::new(&ML_DSA_87, journal.public_key())
            .map_err(|_| UNCERTAIN)?
            .verify_sig(&transcript, &self.decision.signature)
            .map_err(|_| UNCERTAIN)?;
        let view = journal.current()?;
        let matches = |offer: &SignedOffer| {
            offer.offer.candidate == *candidate
                && offer.offer.rotation_id == self.decision.decision.rotation_id
                && offer.offer.commitment().ok() == Some(self.decision.decision.offer_digest)
        };
        if let Some(pending) = view.pending.as_ref() {
            if view.staged && view.revision == self.revision && matches(pending) {
                return Ok(Position::Staged);
            }
            return Err(UNCERTAIN);
        }
        let latest = view.completed.last().ok_or(UNCERTAIN)?;
        let durable = latest.decision.as_ref().ok_or(UNCERTAIN)?;
        if !matches(&latest.offer) {
            return Err(UNCERTAIN);
        }
        if *durable == self.decision && view.active == *candidate {
            return Ok(Position::Committed);
        }
        if durable.decision.kind == DecisionKind::Abort {
            return Ok(Position::Aborted);
        }
        Err(UNCERTAIN)
    }
}

impl Intent {
    pub(super) fn verify<L: Link>(&self, primary: &Journal, group: &Group<L>) -> Result<bool> {
        if self.version != VERSION
            || self.participants.len() != group.members.len()
            || self.participants.is_empty()
            || self.participants.len() > LIMIT
        {
            return Err(UNCERTAIN);
        }
        let committed = self.primary.check(primary, &self.candidate)? == Position::Committed;
        for (prepared, member) in self.participants.iter().zip(&group.members) {
            let position = prepared.check(&member.journal, &self.candidate)?;
            if !same_outcome(Some(&prepared.decision), Some(&self.primary.decision))
                || (committed && position == Position::Aborted)
                || (!committed && position == Position::Committed)
            {
                return Err(UNCERTAIN);
            }
        }
        Ok(committed)
    }

    fn retained(&self, directory: &PrivateDirectory) -> Result<()> {
        if read::<Self>(directory, NAME, MAX)?.as_ref() != Some(self) {
            return Err(UNCERTAIN);
        }
        Ok(())
    }

    fn clear(&self, directory: &PrivateDirectory) -> Result<()> {
        self.retained(directory)?;
        unlink_at(directory.dir.as_fd(), Path::new(NAME)).map_err(|_| UNCERTAIN)?;
        directory.dir.sync_all().map_err(|_| UNCERTAIN)
    }
}

impl<L: Link> Group<L> {
    /// A roster review must preserve the exact pending outcome, including a
    /// committed primary whose secondaries still require forward recovery.
    pub(super) fn reviewed_decision(&self, primary: &Journal) -> Result<Option<(Digest, bool)>> {
        let Some(intent) = read::<Intent>(primary.directory(), NAME, MAX)? else {
            return Ok(None);
        };
        let committed = intent.verify(primary, self)?;
        let bytes = serde_json::to_vec(&intent).map_err(|_| UNCERTAIN)?;
        Ok(Some((digest(&bytes), committed)))
    }

    pub(super) fn recover(&mut self, primary: &mut Journal) -> Result<()> {
        let Some(intent) = read::<Intent>(primary.directory(), NAME, MAX)? else {
            return Ok(());
        };
        let approval = self.authorization.as_ref().ok_or(UNCERTAIN)?;
        let _locks = L::current(approval)?;
        if intent.verify(primary, self)? {
            for (record, member) in intent.participants.iter().zip(&mut self.members) {
                if record.check(&member.journal, &intent.candidate)? == Position::Staged {
                    member.journal.finalize_group_commit(
                        record.revision,
                        &record.decision,
                        || {
                            intent.retained(primary.directory())?;
                            if intent.primary.check(primary, &intent.candidate)?
                                != Position::Committed
                            {
                                return Err(UNCERTAIN);
                            }
                            Ok(())
                        },
                    )?;
                }
                if record.check(&member.journal, &intent.candidate)? != Position::Committed {
                    return Err(UNCERTAIN);
                }
            }
        } else {
            // A crash before the primary CAS cannot make any private
            // pre-signature visible, even after a later restart.
            let view = primary.current()?;
            if view.pending.is_some() {
                primary.abort(view.revision)?;
            }
            for member in &mut self.members {
                member.abort()?;
            }
        }
        intent.clear(primary.directory())
    }

    /// Commit the primary as the only release point of a written intent, then
    /// complete every member from it. `live` rechecks the proofs of the plane
    /// and `fence` runs last, directly before the durable write.
    pub(super) fn release(
        &mut self,
        primary: &mut Journal,
        revision: Digest,
        intent: &Intent,
        now: u64,
        live: impl FnOnce(&Self, u64) -> bool,
        fence: impl FnOnce(&Self) -> Result<()>,
    ) -> Result<()> {
        let approval = self.authorization.clone().ok_or(UNCERTAIN)?;
        let directory = primary.directory().duplicate()?;
        let mut expiration = primary
            .current()?
            .pending
            .ok_or(OUT_OF_SYNC)?
            .offer
            .expires_at_ms;
        let group = &*self;
        primary.finalize_group_commit(revision, &intent.primary.decision, || {
            intent.retained(&directory)?;
            let _guard = L::current(&approval)?;
            for (prepared, member) in intent.participants.iter().zip(&group.members) {
                if prepared.check(&member.journal, &intent.candidate)? != Position::Staged {
                    return Err(UNCERTAIN);
                }
                expiration = expiration.min(
                    member
                        .journal
                        .current()?
                        .pending
                        .ok_or(UNCERTAIN)?
                        .offer
                        .expires_at_ms,
                );
            }
            let at = now_ms()?;
            if at < now || at >= expiration || !live(group, at) {
                return Err("required rollover proof expired before publication");
            }
            fence(group)
        })?;
        self.recover(primary)?;
        let main = primary.current()?;
        if intent.primary.check(primary, &intent.candidate)? != Position::Committed {
            return Err(UNCERTAIN);
        }
        for member in &self.members {
            member.verify_history(&main)?;
        }
        Ok(())
    }
}

impl Group {
    #[allow(clippy::too_many_arguments)]
    pub(in crate::onion_rollover) async fn commit(
        &mut self,
        primary: &mut Journal,
        revision: Digest,
        predecessor: &OnionPublication,
        candidate: &OnionPublication,
        stage: &RolloverStageObservation,
        drain_ms: u64,
        fence: impl FnOnce() -> Result<()>,
    ) -> Result<SignedDecision> {
        let Some(approval) = self.authorization.clone() else {
            return primary
                .commit(revision, predecessor, candidate, stage, drain_ms, fence)
                .await;
        };
        let _guard = approval.current()?;
        let dir = primary.directory().duplicate()?;
        if dir.file(NAME)?.is_some() {
            return Err(UNCERTAIN);
        }
        let now = now_ms()?;
        let deadline = now.checked_add(drain_ms).ok_or(OUT_OF_SYNC)?;
        let pending = primary.current()?.pending.ok_or(OUT_OF_SYNC)?;
        let mut intent = Intent {
            version: VERSION,
            candidate: pending.offer.candidate.clone(),
            primary: Prepared {
                anchor: primary.anchor()?,
                revision,
                decision: primary
                    .prepare_group_commit(revision, predecessor, candidate, stage, now, deadline)
                    .await?,
            },
            participants: Vec::new(),
        };
        for member in &self.members {
            let revision = member.journal.current()?.revision;
            let evidence = member.link.stage.as_ref().ok_or(OUT_OF_SYNC)?;
            intent.participants.push(Prepared {
                anchor: member.journal.anchor()?,
                revision,
                decision: member
                    .journal
                    .prepare_group_commit(revision, predecessor, candidate, evidence, now, deadline)
                    .await?,
            });
        }
        if intent.verify(primary, self)? {
            return Err(UNCERTAIN);
        }
        write(&dir, NAME, &intent)?;
        let mut proofs = Vec::new();
        let mut stamps = vec![(&intent.primary, stage)];
        for (record, member) in intent.participants.iter().zip(&self.members) {
            stamps.push((record, member.link.stage.as_ref().ok_or(OUT_OF_SYNC)?));
        }
        for (record, proof) in stamps {
            let (_, _, observed) = proof
                .receipt(record.decision.decision.offer_digest, candidate)
                .await
                .ok_or(OUT_OF_SYNC)?;
            proofs.push((proof.clone(), observed));
        }
        self.release(
            primary,
            revision,
            &intent,
            now,
            |_, at| {
                predecessor.is_live()
                    && candidate.is_live()
                    && proofs.iter().all(|(proof, observed)| {
                        proof.is_live(candidate)
                            && at
                                .checked_sub(*observed)
                                .is_some_and(|age| age <= STAGE_FRESHNESS_MS)
                    })
            },
            |group| {
                // The operator may have paused or withdrawn consent while the
                // live proofs were being rechecked. Fence the primary first.
                fence()?;
                for member in &group.members {
                    member
                        .link
                        .owner
                        .as_ref()
                        .ok_or(OUT_OF_SYNC)?
                        .hold_current_mutations();
                }
                Ok(())
            },
        )?;
        for member in &mut self.members {
            member.link.active = member.link.next.take();
            member.link.stage = None;
            member.link.export.publish(&member.journal.current()?)?;
        }
        Ok(intent.primary.decision)
    }
}

pub(super) fn write<T: Serialize>(
    directory: &PrivateDirectory,
    name: &str,
    value: &T,
) -> Result<()> {
    let bytes = serde_json::to_vec(value).map_err(|_| UNCERTAIN)?;
    if bytes.len() as u64 > MAX {
        return Err(UNCERTAIN);
    }
    directory.still_owned()?;
    directory.file(name)?;
    match write_atomic_at_with_outcome(
        directory.dir.as_fd(),
        OsStr::new(name),
        &bytes,
        AtomicWriteOptions::private(),
    ) {
        Ok(AtomicWriteOutcome::Committed) => Ok(()),
        _ => Err(UNCERTAIN),
    }
}

pub(super) fn read<T: serde::de::DeserializeOwned>(
    directory: &PrivateDirectory,
    name: &str,
    max: u64,
) -> Result<Option<T>> {
    directory.still_owned()?;
    let Some(file) = directory.file(name)? else {
        return Ok(None);
    };
    let mut bytes = Vec::new();
    (&file)
        .take(max + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| UNCERTAIN)?;
    if bytes.len() as u64 > max || !directory.same_file(name, &file)? {
        return Err(UNCERTAIN);
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .map_err(|_| UNCERTAIN)
}
