//! Trusted serve-worker entry for one already activated profile lane.
//! Keep provider custody in the native owner. Never call a second dispatcher.
use super::*;
pub(in crate::session_serve_remote) mod checkpoint;
use harw_app_adapter_worker::execution::{
    owner::{Domain, Head, Reopened},
    settlement::Commit,
};

#[must_use]
pub(in crate::session_serve_remote) enum Completion {
    Delivered,
    // Only after durable terminal failure before the first reservation.
    Refused,
    // Query the job and owner journal. Never invoke or reserve again.
    Reconcile,
}

impl Issuer {
    /// The owner constructs its transaction with admitted.claim() before
    /// entering. open reads the exact settled output and returns a short
    /// owner revision fence. Neither operation can grant a new invocation.
    /// The fence and final owner clock read must be nonblocking and must
    /// not re-enter the host, membership, grant or job storage.
    pub(in crate::session_serve_remote) fn run_managed<A, F>(
        &self,
        member: &VerifiedUserMembership,
        binding: [u8; 32],
        admitted: &worker::ManagedClaim,
        stage: &Stage<'_>,
        owner: &mut A,
        caller: &A::Caller,
        grant: &A::Grant,
        key: &dyn harw_secrets::DekWrapper,
        retained: &checkpoint::Checkpoint,
        open: impl FnOnce(&mut A, &JobClaim, &Commit, &checkpoint::Checkpoint)
            -> Result<(Reopened, F), ExecutionError>,
    ) -> Completion
    where
        A: Authority,
        F: FnOnce(Domain, Head) -> bool,
    {
        let Ok(claim) = admitted.begin(binding) else {
            // Another caller may already be inside the provider fence.
            return Completion::Reconcile;
        };
        let refuse = || {
            if mounted_epoch(&self.1, self.0.epoch, || {
                worker::fail_unstarted(&self.0.records, claim, binding)
            }).is_ok() {
                Completion::Refused
            } else {
                Completion::Reconcile
            }
        };
        let Ok(recipient) = harw_app_adapter_worker::delivery::recipient(key) else {
            return refuse();
        };
        let request = Request::Result { job: claim.job.id.clone() };
        let check = |origin| {
            self.local_job(origin, &request, |job| {
                if job.recipient != recipient || job.binding != binding
                    || stage.review_commitment().map_err(|_| HostError::Revoked)? != job.reviewed_stage
                {
                    return Err(HostError::Revoked);
                }
                job.check_claim(&self.0.records, claim)
            })
        };
        if retained.verify_owner(stage.job.owner).is_err()
            || check(Origin::Dispatch(member)).is_err()
        {
            return refuse();
        }
        let committed = match self.execute_claim(member, binding, claim, stage, owner, caller, grant) {
            // execute_claim can fail directly only before the worker enters
            // the bridge. Afterwards Attempt classifies every error.
            Err(_) | Ok(Dispatch::Refused) => return refuse(),
            Ok(Dispatch::Reconcile) => return Completion::Reconcile,
            Ok(Dispatch::Committed(commit)) => commit,
        };

        // No job, membership or grant lock spans this owner journal read.
        // Settlement can finish after disconnect. No result goes to a port.
        if check(Origin::Settlement(member)).is_err() { return Completion::Reconcile; }
        let Ok((row, current)) = open(owner, claim, &committed, retained) else {
            return Completion::Reconcile;
        };
        let published = row.deliver(
            *committed, stage, claim, binding, recipient, |output, domain, checkpoint| {
                if retained.current(domain)? != checkpoint { return Err(ExecutionError::Stale); }
                // Do not hold a read guard over encryption. Acquire it at the
                // final owner check and retain it through the store write.
                let mut hold = None;
                let result = self.publish_settled(member, stage, admitted, output, key, owner.now(), || {
                    hold = Some(retained.pin(domain, checkpoint)?);
                    current(domain, checkpoint).then(|| owner.now())
                });
                drop(hold);
                result.map_err(|_| ExecutionError::Unknown)
            },
        );
        match published {
            Ok(()) => Completion::Delivered,
            Err(_) => Completion::Reconcile,
        }
    }
}
