//! Blocking, one-record consumer called by the trusted projection supervisor.
//! No job discovery, credential lookup, claim retry, lease renewal or process launch.
use super::{
    accepts_job_kind, Attempt, BoundJob, ContentDigest, Context, Data, Diagnostic,
    ExistingJobReview, Frame, JobClaim, PeerEvidence, Prepared, Recovery, RendererOwner,
    RenderInput, RunnerId, SignedDuration, StoredJob, Timestamp,
};
use super::super::format;
use crate::Target;

/// Supplied by the existing authenticated owner. Only a digest manifest and
/// the last permitted instant for the exchange leave the worker. The owner
/// must enforce cancellation and this deadline on its own channel.
pub type VerifyPeer<'a> = Box<
    dyn FnOnce(&[u8], Timestamp) -> Result<PeerEvidence<'a>, Diagnostic> + Send + 'a
>;

/// Created by the host after scoped resolution, never decoded from job input.
/// Both callbacks are mandatory. The review is consumed under the job lock.
/// The independent channel is used only after successful local production.
pub struct Assignment<'a> {
    pub context: Context<'a>,
    pub job: &'a BoundJob,
    pub plan: &'a Prepared,
    pub review: ExistingJobReview,
    pub verify: VerifyPeer<'a>,
}

/// Keep this value at the supervisor until the outcome has been reconciled.
/// Its claim and original context never become model-visible.
#[must_use]
pub struct Claimed<'a> {
    context: Context<'a>,
    job: &'a BoundJob,
    plan: &'a Prepared,
    claim: JobClaim,
    verify: Option<VerifyPeer<'a>>,
}

/// Only the first confirmed delivery returns bytes. Recovery returns the
/// original receipt digest or a durable cancellation, never reconstructed data.
#[must_use]
pub enum Outcome {
    Delivered { receipt: ContentDigest, data: Data },
    AlreadyCommitted(ContentDigest),
    Cancelled,
}

fn previous(state: Recovery) -> Result<Outcome, Diagnostic> {
    match state {
        Recovery::Committed(digest) => Ok(Outcome::AlreadyCommitted(digest)),
        Recovery::Cancelled => Ok(Outcome::Cancelled),
        Recovery::Reconcile | Recovery::Unstarted => Err(Diagnostic::Reconcile),
    }
}

fn preflight(target: Target, frame: Frame, input: &RenderInput, plan: &Prepared)
    -> Result<(), Diagnostic>
{
    if format(target, Some(frame))? != input.format || input.frame != frame {
        return Err(Diagnostic::IncompatibleFrame);
    }
    if input.identity != plan.identity || input.identity.target != input.format
        || input.digest != plan.digest || ContentDigest::of(&input.envelope) != plan.digest
    {
        return Err(Diagnostic::StaleRevision);
    }
    Ok(())
}

/// Call only for one already admitted Ready row. The integrated host owns
/// the dispatch guard, runner and store. Do not first claim in a generic loop.
pub fn claim_one<'a>(
    assignment: Option<Assignment<'a>>, expected: StoredJob,
    runner: &RunnerId, lease_ttl: SignedDuration,
) -> Result<Claimed<'a>, Diagnostic> {
    let Assignment { context, job, plan, review, verify } =
        assignment.ok_or(Diagnostic::Unavailable)?;
    if !accepts_job_kind(&expected.job.kind) {
        return Err(Diagnostic::UnsupportedFeature);
    }
    let BoundJob::Render(step, input) = job else {
        return Err(Diagnostic::UnsupportedFeature);
    };
    let [crate::Node::Render { frame, .. }] = step.draft().nodes() else {
        return Err(Diagnostic::Unavailable);
    };
    preflight(step.binding().target, *frame, input, plan)?;
    let claim = context.claim_projection(job, expected, runner, lease_ttl, review)?;
    if claim.lease.holder != runner.as_str() || claim.token.epoch != 1
        || !claim.lease.matches_token(&claim.token)
    {
        // The write may already be durable. Never start a replacement here.
        return Err(Diagnostic::Reconcile);
    }
    Ok(Claimed { context, job, plan, claim, verify: Some(verify) })
}

fn check_window(now: Timestamp, start: Timestamp, end: Timestamp, cancelled: bool)
    -> Result<(), Diagnostic>
{
    if cancelled || now < start || now >= end { return Err(Diagnostic::Unavailable); }
    Ok(())
}

impl Claimed<'_> {
    /// Identifies this exact attempt in the host cancellation registry.
    pub fn token(&self) -> &harw_job_runtime::LeaseToken { &self.claim.token }

    fn owner(&self) -> Result<RendererOwner<'_>, Diagnostic> {
        RendererOwner::new(self.context, self.job, &self.claim)
    }

    /// Reconcile without producing, resubmitting or republishing anything.
    pub fn recover(&self) -> Result<Recovery, Diagnostic> {
        self.owner()?.recover()
    }

    /// Run on the supervisor's existing blocking lane. An error after claim
    /// requires the supervisor to inspect the original work ID. A turn stop
    /// or a channel error does not by itself prove a durable cancellation.
    pub fn consume(&mut self) -> Result<Outcome, Diagnostic> {
        let Some(verify) = self.verify.take() else {
            return previous(self.recover()?);
        };
        let owner = self.owner()?;
        let c = &self.context;
        // Do not extend the exchange if a heartbeat moves the store deadline.
        let deadline = self.claim.lease.expires_at.min(c.route.deadline).min(c.wire.timeout_at);
        let live = || -> Result<(), Diagnostic> {
            let row = c.jobs.load(&c.route.work).map_err(|_| Diagnostic::Reconcile)?;
            owner.live(&row)?;
            check_window(c.clock.now(), self.claim.lease.acquired_at, deadline,
                c.ctx.cancel().is_none_or(|token| token.is_cancelled()))
        };

        match owner.recover()? {
            Recovery::Unstarted => (),
            state => return previous(state),
        }
        live()?;
        let stage = match owner.invoke(self.plan)? {
            Attempt::Existing(state) => return previous(state),
            Attempt::Staged(stage) => stage,
        };
        // No job lock is held during the owner's channel exchange. Verify
        // revocation and the exact claim on both sides of that boundary.
        live()?;
        let peer = verify(stage.manifest(), deadline)?;
        live()?;
        let (receipt, data) = stage.commit(&peer)?;
        Ok(Outcome::Delivered { receipt, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::super::{tests::{admission_fixture, fixture}, Format};

    #[test]
    fn absent_assignment_cannot_claim_even_a_ready_record() -> Result<(), Diagnostic> {
        let (_, row, _) = admission_fixture();
        let runner = RunnerId::new("fixture").map_err(|_| Diagnostic::Unavailable)?;
        assert!(matches!(claim_one(None, row, &runner, SignedDuration::from_secs(1)),
            Err(Diagnostic::Unavailable)));
        Ok(())
    }

    #[test]
    fn target_and_frame_checked_before_spending_lease() -> Result<(), Diagnostic> {
        let (html, site) = fixture(Format::Html)?;
        let (react, app) = fixture(Format::ReactData)?;
        preflight(Target::Site, Frame::Phone, &site, &html)?;
        preflight(Target::App, Frame::Phone, &app, &react)?;
        assert!(preflight(Target::Site, Frame::Desktop, &site, &html).is_err());
        assert!(preflight(Target::Site, Frame::Phone, &app, &react).is_err());
        assert!(preflight(Target::App, Frame::Terminal, &app, &react).is_err());
        assert!(preflight(Target::Tui, Frame::Terminal, &site, &html).is_err());
        Ok(())
    }

    #[test]
    fn preflight_rejects_stale_plan_and_modified_envelope() -> Result<(), Diagnostic> {
        let (mut plan, mut input) = fixture(Format::Html)?;
        let check = |p: &Prepared, i: &RenderInput| preflight(Target::Site, Frame::Phone, i, p);
        plan.identity.source_revision += 1;
        assert_eq!(check(&plan, &input), Err(Diagnostic::StaleRevision));
        plan.identity.source_revision -= 1;
        plan.identity.generated_revision += 1;
        assert_eq!(check(&plan, &input), Err(Diagnostic::StaleRevision));
        plan.identity.generated_revision -= 1;
        input.envelope[0] ^= 1;
        assert_eq!(check(&plan, &input), Err(Diagnostic::StaleRevision));
        Ok(())
    }

    #[test]
    fn exchange_stops_at_deadline_on_clock_rollback_or_turn_cancel() {
        let start = Timestamp::UNIX_EPOCH;
        let end = Timestamp::MAX;
        assert!(check_window(start, start, end, false).is_ok());
        assert!(check_window(start, start, end, true).is_err());
        assert!(check_window(end, start, end, false).is_err());
        assert!(check_window(Timestamp::MIN, start, end, false).is_err());
    }

    #[test]
    fn repeated_consume_never_returns_fresh_data() {
        let digest = ContentDigest::of(b"fixture receipt");
        assert!(matches!(previous(Recovery::Committed(digest)),
            Ok(Outcome::AlreadyCommitted(d)) if d == digest));
        assert!(matches!(previous(Recovery::Cancelled), Ok(Outcome::Cancelled)));
        for state in [Recovery::Unstarted, Recovery::Reconcile] {
            assert!(matches!(previous(state), Err(Diagnostic::Reconcile)));
        }
    }
}
