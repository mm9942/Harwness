//! Compiler-linked local CommandEvidenceEncoding product. The supplied host
//! must hold the real original session, turn, direct claim and driver pool.
//! No default weights, provider, ambient plugin or automatic execution.
use crate::{
    HomeChoice,embedded_uia::EmbeddedUia,
    native_advisory::{LinkedAdvice,link_command_evidence},
    native_work_claim::{WorkRefusal,turn::HostedTurnOwner},
};
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{Storage,advisory_pack::{AdviceBuild,Purpose},
    signal_planes::Plane};
use harw_native_model_bridge::work_state::command_evidence_cpu::{
    CommandEvidenceCpu,CommandEvidenceEmbeddings,
};
use harw_session_driver::bridge::{CommandEvidenceBudget,CoreTurnDriver};
use std::{num::NonZeroUsize,process::ExitCode,time::Duration};

pub struct EmbeddedCommandEvidenceRound<'a> {
    pub driver:&'a CoreTurnDriver,
    pub session:&'a harw_core::session::AgentSession,
    pub handle:&'a harw_core::session::TurnHandle,
    pub jobs:&'a harw_session_store::JobStore,
    pub claim:&'a harw_session_store::job_store::IssuedWorkerClaim,
}
impl EmbeddedCommandEvidenceRound<'_> {
    fn run(self,embedded:&EmbeddedUia,product:&LinkedAdvice<CommandEvidenceCpu>)
        ->CommandEvidenceResult {
        let owner=HostedTurnOwner::from_claim(self.driver,self.session,self.handle,self.jobs,self.claim)
            .and_then(|owner|owner.for_embedded(embedded)).ok_or(WorkRefusal::Denied)?;
        let selection=owner.select_command_evidence(product).ok_or(WorkRefusal::Denied)?;
        owner.encode_selected_command_evidence(&selection,product)
    }
}

pub type CommandEvidenceResult=Result<CommandEvidenceEmbeddings,WorkRefusal>;
/// Reviewed host supplies live borrows on its isolated runtime and configures
/// the driver at no more than the independently pinned budget. It receives
/// no model factory or direct claim credential from this entry.
pub type CommandEvidenceHost=fn(
    &EmbeddedUia,CommandEvidenceBudget,
    &mut dyn for<'a> FnMut(EmbeddedCommandEvidenceRound<'a>)->CommandEvidenceResult,
)->ExitCode;

pub struct CompiledCommandEvidenceInput {
    pub release:ArtifactDigest,
    pub partition:ArtifactDigest,
    pub target:&'static str,
    pub ir:&'static [u8],
    pub pack:&'static [u8],
    pub source:&'static [u8],
    pub weights:&'static [u8],
    pub signal_graph:ArtifactDigest,
    pub signal_graph_bytes:&'static [u8],
    pub host:CommandEvidenceHost,
}

/// Exactly one real admitted encoding must return a nonempty result. A host
/// cannot claim success by returning an exit code without executing it.
/// This entry is separate from the legacy WorkDriver review binary.
#[must_use]
pub fn run_compiled_command_evidence_product(artifact:&'static [u8],home:HomeChoice,
    input:CompiledCommandEvidenceInput)->ExitCode {
    use harw_runtime::deployment::{admit_local_embedded_transport,selected_deployed_transport};
    let denied=ExitCode::from(2);
    let Ok(embedded)=crate::embedded_uia::verify_embedded(artifact) else { return denied };
    if embedded.ir.launch_contract.is_some_and(|c|!c.valid() || c.needs_enforced_launch()) {
        return denied;
    }
    if embedded.transport.is_some_and(|t|t.profile!=harw_agent_artifact::TransportProfile::Offline) {
        return denied;
    }
    let Ok(selected)=selected_deployed_transport(embedded.transport) else { return denied };
    if admit_local_embedded_transport(embedded.transport,selected).is_err() { return denied; }
    let HomeChoice::Named(name)=home else { return denied };
    if name.trim().is_empty() || harw_home::paths::sanitize_home_name(name)!=name { return denied; }
    let build=AdviceBuild {
        purpose:Purpose::CommandEvidenceEncoding,plane:Plane::InternalSystem,
        owner:embedded.artifact.digest(),partition:input.partition,release:input.release,target:input.target,
        implementation:input.source,weights:input.weights,storage:Storage::Embedded,
    };
    let Ok(product)=link_command_evidence(build,input.ir,input.pack,ArtifactDigest::of(input.source))
        else { return denied };
    if product.signal_profile().verify(input.signal_graph,input.signal_graph_bytes).is_err() {
        return denied;
    }
    let Some(spec)=product.command_budget() else { return denied };
    let Some(slots)=NonZeroUsize::new(usize::from(spec.slots)) else { return denied };
    let Some(budget)=CommandEvidenceBudget::new(slots,Duration::from_millis(u64::from(spec.max_millis)))
        else { return denied };
    if harw_home::set_named_home(name).is_err() { return denied; }
    let mut attempted=false;
    let mut encoded=false;
    let status=(input.host)(&embedded,budget,&mut |round| {
        if std::mem::replace(&mut attempted,true) {
            encoded=false;
            return Err(WorkRefusal::Denied);
        }
        let result=round.run(&embedded,&product);
        encoded=result.as_ref().is_ok_and(|rows|!rows.rows().is_empty());
        result
    });
    if encoded { status } else { denied }
}
