//! Host-only integration. No public registry, general tool call or provider route.
use harw_app_adapter::{Error, private_job::Role};
use harw_app_adapter_host::{Admission, Authority};
#[cfg(feature = "agent-bridge")]
use harw_core_bridge::AgentToolAdapter;
use harw_job_core::{JobClaim, RunnerId};
use harw_job_store::JobRecordStore;
use harw_macros::operation;
use harw_operations::{
    FromRawArgs, OpContext, OpError, OpOutput, operation::PermissionTier,
    registry::OperationRegistry,
};
use std::sync::Arc;

mod operation_gate {
    use super::*;
    #[derive(Default, serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct TranslateArgs {
        operation_id: u64,
    }
    impl FromRawArgs for TranslateArgs {
        fn from_raw_args(_: &[String]) -> Result<Self, OpError> {
            Err(OpError::InvalidArguments("host only".into()))
        }
    }

    #[operation(
        name = "private_translate",
        summary = "Translate one authorized projection",
        domain = "agents",
        permission = "operator",
        agent_tool(
            child = "private_translator",
            authority = "reduce_to_projection_only",
            budget = "4k_tokens,0_tool_calls,30s"
        )
    )]
    async fn private_translate(_ctx: &OpContext, args: TranslateArgs) -> Result<OpOutput, OpError> {
        if args.operation_id == 0 {
            return Err(OpError::InvalidArguments("missing operation".into()));
        }
        Err(OpError::NotAvailable(
            "requires private host admission".into(),
        ))
    }
}
use operation_gate::PrivateTranslateOperation;
#[cfg(test)]
use operation_gate::TranslateArgs;
fn descriptor(tier: PermissionTier) -> Result<(), Error> {
    let mut registry = OperationRegistry::new();
    registry
        .try_register(Arc::new(PrivateTranslateOperation))
        .map_err(|_| Error::Conflict)?;
    let op = registry
        .find_by_name("private_translate")
        .ok_or(Error::Unsupported)?;
    if tier < op.meta().permission {
        return Err(Error::Denied);
    }
    if !matches!(
        op.meta().surfaces.as_slice(),
        [harw_operations::Surface::AgentTool {
            child_name: "private_translator",
            authority_reducer: "reduce_to_projection_only",
            budget_hint: "4k_tokens,0_tool_calls,30s",
        }]
    ) {
        return Err(Error::Unsupported);
    }
    #[cfg(feature = "agent-bridge")]
    check_ceiling(&AgentToolAdapter::from_operation(op.clone()).ok_or(Error::Unsupported)?)?;
    Ok(())
}

/// Trusted host extension. Look up the exact binding in the authenticated
/// runner context and private job index. Never deserialize a claim from IPC.
pub trait RunnerAuthority: Authority {
    /// Read from the authorized host job index, never from an app DTO.
    /// Evidence only narrows an independently authorized claim.
    fn plan_for_claim(
        &mut self,
        caller: &Self::Caller,
        claim: &JobClaim,
    ) -> Result<(harw_app_adapter::private_job::JobPlan, harw_app_adapter::private_job::Evidence), Error>;


    fn resolve_claim(
        &mut self,
        caller: &Self::Caller,
        admission: &Admission,
    ) -> Result<(PermissionTier, RunnerId, JobClaim), Error>;
}

/// Preflight only. Success of a read cannot authorize later dispatch.
pub fn translate<A: RunnerAuthority>(
    host: &mut A,
    store: &dyn JobRecordStore,
    caller: &A::Caller,
    grant: &A::Grant,
) -> Result<(), Error> {
    preflight(host, store, caller, grant)?;
    Err(Error::Unsupported)
}

fn resolve<A: RunnerAuthority>(
    host: &mut A,
    caller: &A::Caller,
    grant: &A::Grant,
) -> Result<(Admission, RunnerId, JobClaim), Error> {
    let (peer, job, limit) = host.bind(caller)?;
    let admission = host.authorize(caller, grant)?;
    let req = &admission.request;
    if admission.principal != peer
        || peer.package.trim().is_empty()
        || peer.signing_lineage == [0; 32]
        || [
            peer.tenant, peer.workspace, peer.device, peer.installation, peer.profile,
            peer.owner, peer.channel_epoch, admission.grant_epoch,
        ].contains(&0)
        || job.owner != peer.owner
        || req.job_ref != job
        || req.role != Role::Translate
        || admission.projection == [0; 32]
        || admission.ceiling.tokens == 0
    {
        return Err(Error::Denied);
    }
    if admission.ceiling.tokens > limit.tokens || admission.ceiling.micros > limit.micros {
        return Err(Error::Busy);
    }
    let (tier, runner, claim) = host.resolve_claim(caller, &admission)?;
    descriptor(tier)?;
    let (plan, evidence) = host.plan_for_claim(caller, &claim)?;
    plan.check_stage(req, job, claim.token.epoch, host.now(), evidence)?;
    Ok((admission, runner, claim))
}

fn reauthorize<A: RunnerAuthority>(
    host: &mut A,
    caller: &A::Caller,
    grant: &A::Grant,
    expected: &Admission,
    claim: &JobClaim,
) -> Result<(), Error> {
    let (fresh, runner, live) = resolve(host, caller, grant)?;
    if &fresh != expected
        || live.job.id != claim.job.id
        || live.job.attempts != claim.job.attempts
        || live.scope != claim.scope
        || live.token != claim.token
        || live.lease.holder != claim.lease.holder
        || runner.as_str() != claim.lease.holder.as_str()
        || !live.lease.matches_token(&live.token)
    {
        return Err(Error::Stale);
    }
    Ok(())
}

fn preflight<A: RunnerAuthority>(
    host: &mut A,
    store: &dyn JobRecordStore,
    caller: &A::Caller,
    grant: &A::Grant,
) -> Result<(Admission, JobClaim), Error> {
    let (admission, runner, claim) = resolve(host, caller, grant)?;
    let req = &admission.request;
    let records = store
        .load_recovery_set(&runner)
        .map_err(|_| Error::Unknown)?;
    let mut matching = records.iter().filter(|r| r.job.id == claim.job.id);
    let record = matching.next().ok_or(Error::Stale)?;
    if matching.next().is_some()
        || record.scope != claim.scope
        || claim.lease.holder != runner.as_str()
        || !claim.lease.matches_token(&claim.token)
        || req.claim_epoch != claim.token.epoch
        || !record
            .lease
            .as_ref()
            .is_some_and(|l| l.holder == runner.as_str() && l.matches_token(&claim.token))
        || !record.admits_endpoint_attempt(
            claim.job.attempts.checked_add(1).ok_or(Error::Stale)?,
            req.claim_epoch,
            claim.token.endpoint_commitment(),
            jiff::Timestamp::now(),
        )
        || req.deadline <= host.now()
    {
        return Err(Error::Stale);
    }
    reauthorize(host, caller, grant, &admission, &claim)?;
    Ok((admission, claim))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn closed_surface() {
        assert!(matches!(
            descriptor(PermissionTier::Observer),
            Err(Error::Denied)
        ));
        assert_eq!(descriptor(PermissionTier::Operator), Ok(()));
    }
    #[test]
    fn no_commands_or_embedded_payload() {
        assert!(TranslateArgs::from_raw_args(&[]).is_err());
        assert!(
            serde_json::from_str::<TranslateArgs>(r#"{"operation_id":1,"prompt":"x"}"#).is_err()
        );
    }
}

#[cfg(feature = "agent-bridge")]
fn check_ceiling(adapter: &AgentToolAdapter) -> Result<(), Error> {
    if adapter.authority_reducer() != "reduce_to_projection_only"
        || adapter.child_name() != "private_translator"
        || adapter.budget_hint() != "4k_tokens,0_tool_calls,30s"
    {
        return Err(Error::Unsupported);
    }
    Ok(())
}

#[cfg(test)]
mod store_test;

pub mod journal;
pub mod value;

mod dispatch;

// The production guard requires the real projection-only AgentTool ceiling.
// Tests can exercise the journal contract independently of that dependency.
#[cfg(any(feature = "agent-bridge", test))]
pub mod transaction;
