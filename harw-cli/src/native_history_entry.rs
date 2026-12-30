//! Separate compiler-linked history products. A verified local host supplies
//! the original admitted session or process coordinator and live source
//! policy. Nothing here installs default weights, a provider or a model tool.
use crate::{HomeChoice,embedded_uia::EmbeddedUia,native_advisory::LinkedAdvice};
use harw_agent_artifact::{ArtifactDigest,TransportProfile};
use harw_agent_compiler::model_pack::{Storage,advisory_pack::{AdviceBuild,Purpose}};
use harw_native_model::Engine;
use std::process::ExitCode;

#[cfg(any(feature="native-local-goal-history",feature="native-local-plan-history"))]
use crate::native_work_claim::{WorkRefusal,turn::{HostedTurnOwner,history::HistoryEncodingRefusal}};
#[cfg(any(feature="native-local-goal-history",feature="native-local-plan-history"))]
use harw_session_driver::CoreTurnDriver;

pub struct CompiledHistoryInput {
    pub release:ArtifactDigest,
    pub partition:ArtifactDigest,
    pub target:&'static str,
    pub ir:&'static [u8],
    pub pack:&'static [u8],
    pub source:&'static [u8],
    pub weights:&'static [u8],
    pub signal_graph:ArtifactDigest,
    pub signal_graph_bytes:&'static [u8],
}
fn verified_local(artifact:&'static [u8],home:HomeChoice)->Option<(EmbeddedUia,&'static str)> {
    use harw_runtime::deployment::{admit_local_embedded_transport,selected_deployed_transport};
    let embedded=crate::embedded_uia::verify_embedded(artifact).ok()?;
    if embedded.ir.launch_contract.is_some_and(|c|!c.valid() || c.needs_enforced_launch())
        || embedded.transport.is_some_and(|t|t.profile!=TransportProfile::Offline) {return None;}
    let selected=selected_deployed_transport(embedded.transport).ok()?;
    admit_local_embedded_transport(embedded.transport,selected).ok()?;
    let HomeChoice::Named(name)=home else {return None;};
    if name.trim().is_empty() || harw_home::paths::sanitize_home_name(name)!=name {return None;}
    Some((embedded,name))
}
impl CompiledHistoryInput {
    fn build(&self,purpose:Purpose,owner:ArtifactDigest)->AdviceBuild<'static> {
        AdviceBuild {purpose,plane:purpose.plane(),owner,partition:self.partition,release:self.release,
            target:self.target,implementation:self.source,weights:self.weights,storage:Storage::Embedded}
    }
    fn verified_graph<E:Engine>(&self,product:&LinkedAdvice<E>)->bool {
        product.signal_profile().verify(self.signal_graph,self.signal_graph_bytes).is_ok()
    }
}
// Tracks exactly one callback: a host returning success without the actual
// encoding, or calling the callback again after the first result, fails closed.
#[derive(Default)]
struct Completion {attempted:bool,encoded:bool}
impl Completion {
    fn begin(&mut self)->bool {
        if std::mem::replace(&mut self.attempted,true) {self.encoded=false;false} else {true}
    }
    fn finish(&mut self,ok:bool) {self.encoded=ok;}
    fn exit(self,status:ExitCode)->ExitCode {if self.encoded {status} else {ExitCode::from(2)}}
}

#[cfg(any(feature="native-local-goal-history",feature="native-local-plan-history"))]
pub struct EmbeddedHistoryRound<'a> {
    pub driver:&'a CoreTurnDriver,
    pub session:&'a harw_core::session::AgentSession,
    pub handle:&'a harw_core::session::TurnHandle,
    pub jobs:&'a harw_session_store::JobStore,
    pub claim:&'a harw_session_store::job_store::IssuedWorkerClaim,
}
#[cfg(any(feature="native-local-goal-history",feature="native-local-plan-history"))]
impl<'a> EmbeddedHistoryRound<'a> {
    fn owner(self,embedded:&EmbeddedUia)->Result<HostedTurnOwner<'a>,HistoryEncodingRefusal> {
        HostedTurnOwner::from_claim(self.driver,self.session,self.handle,self.jobs,self.claim)
            .and_then(|owner|owner.for_embedded(embedded)).ok_or(WorkRefusal::Denied.into())
    }
}

#[cfg(feature="native-local-goal-history")]
pub type GoalHistoryResult=Result<harw_native_model_bridge::goal_history_cpu::GoalHistoryEmbeddings,HistoryEncodingRefusal>;
#[cfg(feature="native-local-goal-history")]
pub type GoalHistoryHost=fn(&EmbeddedUia,harw_session_driver::bridge::GoalHistoryBudget,
    &mut dyn for<'a> FnMut(EmbeddedHistoryRound<'a>)->GoalHistoryResult)->ExitCode;
#[cfg(feature="native-local-goal-history")]
#[must_use]
pub fn run_compiled_goal_history_product(artifact:&'static [u8],home:HomeChoice,
    input:CompiledHistoryInput,host:GoalHistoryHost)->ExitCode {
    use harw_session_driver::bridge::GoalHistoryBudget;
    let denied=ExitCode::from(2);
    let Some((embedded,name))=verified_local(artifact,home) else {return denied;};
    let Ok(product)=crate::native_advisory::link_local_goal_history(
        input.build(Purpose::LocalGoalHistoryEncoding,embedded.artifact.digest()),input.ir,input.pack,
        ArtifactDigest::of(input.source)) else {return denied;};
    if !input.verified_graph(&product) {return denied;}
    let Some(spec)=product.goal_history_budget() else {return denied;};
    let Some(budget)=GoalHistoryBudget::new(spec.slots,spec.max_millis,spec.max_events,spec.max_entries,spec.max_bytes)
        else {return denied;};
    if harw_home::set_named_home(name).is_err() {return denied;}
    let mut completion=Completion::default();
    let status=host(&embedded,budget,&mut |round| {
        if !completion.begin() {return Err(WorkRefusal::Denied.into());}
        let result=round.owner(&embedded).and_then(|owner|owner.encode_goal_history(&product));
        completion.finish(result.is_ok());
        result
    });
    completion.exit(status)
}

#[cfg(feature="native-local-plan-history")]
pub type PlanHistoryResult=Result<harw_native_model_bridge::plan_history_cpu::PlanHistoryEmbeddings,HistoryEncodingRefusal>;
#[cfg(feature="native-local-plan-history")]
pub type PlanHistoryHost=fn(&EmbeddedUia,harw_session_driver::bridge::PlanHistoryBudget,
    &mut dyn for<'a> FnMut(EmbeddedHistoryRound<'a>)->PlanHistoryResult)->ExitCode;
#[cfg(feature="native-local-plan-history")]
#[must_use]
pub fn run_compiled_plan_history_product(artifact:&'static [u8],home:HomeChoice,
    input:CompiledHistoryInput,host:PlanHistoryHost)->ExitCode {
    use harw_session_driver::bridge::PlanHistoryBudget;
    let denied=ExitCode::from(2);
    let Some((embedded,name))=verified_local(artifact,home) else {return denied;};
    let Ok(product)=crate::native_advisory::link_local_plan_history(
        input.build(Purpose::LocalPlanHistoryEncoding,embedded.artifact.digest()),input.ir,input.pack,
        ArtifactDigest::of(input.source)) else {return denied;};
    if !input.verified_graph(&product) {return denied;}
    let Some(spec)=product.plan_history_budget() else {return denied;};
    let Some(budget)=PlanHistoryBudget::new(spec.slots,spec.max_millis,spec.max_events,spec.max_entries,spec.max_bytes)
        else {return denied;};
    if harw_home::set_named_home(name).is_err() {return denied;}
    let mut completion=Completion::default();
    let status=host(&embedded,budget,&mut |round| {
        if !completion.begin() {return Err(WorkRefusal::Denied.into());}
        let result=round.owner(&embedded).and_then(|owner|owner.encode_plan_history(&product));
        completion.finish(result.is_ok());
        result
    });
    completion.exit(status)
}

// Job process ownership is not a hosted WorkDriver claim. The callback
// receives the platform Coordinator, not the logical session-store job.
#[cfg(all(feature="native-local-job-history",target_os="linux"))]
pub type HistoryExecutor=harw_job_runtime::coordinator::LinuxExecutor;
#[cfg(all(feature="native-local-job-history",target_os="macos"))]
pub type HistoryExecutor=harw_job_runtime::coordinator::DarwinExecutor;
#[cfg(all(feature="native-local-job-history",any(target_os="linux",target_os="macos")))]
pub struct EmbeddedJobHistoryRound<'a> {
    pub coordinator:&'a harw_job_runtime::coordinator::Coordinator<harw_job_store::FsJobRecordStore,HistoryExecutor>,
    pub expected:&'a harw_job_runtime::StoredJob,
    pub scope:harw_job_runtime::JobScope,
    pub mode:harw_job_runtime::coordinator::runner::job_history::JobHistoryMode,
    pub budget:harw_job_runtime::coordinator::runner::job_history::JobHistoryBudget,
    pub live:std::sync::Arc<dyn Fn()->bool+Send+Sync>,
}
#[cfg(all(feature="native-local-job-history",any(target_os="linux",target_os="macos")))]
pub type JobHistoryResult=Result<harw_native_model_bridge::job_history_cpu::JobHistoryEmbeddings,
    crate::native_advisory::job_history_owner::JobHistoryEncodingError>;
#[cfg(all(feature="native-local-job-history",any(target_os="linux",target_os="macos")))]
pub type JobHistoryHost=fn(&EmbeddedUia,harw_job_runtime::coordinator::runner::job_history::JobHistoryBudget,
    &mut dyn for<'a> FnMut(EmbeddedJobHistoryRound<'a>)->JobHistoryResult)->ExitCode;
#[cfg(all(feature="native-local-job-history",any(target_os="linux",target_os="macos")))]
#[must_use]
pub fn run_compiled_job_history_product(artifact:&'static [u8],home:HomeChoice,
    input:CompiledHistoryInput,host:JobHistoryHost)->ExitCode {
    use harw_job_runtime::coordinator::{attempt_history::JobHistoryLimits,runner::job_history::JobHistoryBudget};
    use harw_job_store::attempt_observation::AttemptHistoryLimits;
    use crate::native_advisory::job_history_owner::{NativeJobHistoryObserver,JobHistoryEncodingError};
    let denied=ExitCode::from(2);
    let Some((embedded,name))=verified_local(artifact,home) else {return denied;};
    let Ok(product)=crate::native_advisory::link_local_job_history(
        input.build(Purpose::LocalJobHistoryEncoding,embedded.artifact.digest()),input.ir,input.pack,
        ArtifactDigest::of(input.source)) else {return denied;};
    if !input.verified_graph(&product) {return denied;}
    let Some(spec)=product.job_history_budget() else {return denied;};
    let limits=JobHistoryLimits {source:AttemptHistoryLimits {max_slots:spec.max_slots,
        max_record_bytes:spec.max_record_bytes,max_attempt_bytes:spec.max_attempt_bytes,
        max_total_bytes:spec.max_total_bytes},max_transitions_per_attempt:spec.max_transitions_per_attempt};
    let Some(budget)=JobHistoryBudget::new(spec.slots,spec.max_millis,limits) else {return denied;};
    if harw_home::set_named_home(name).is_err() {return denied;}
    let mut completion=Completion::default();
    let mut product=Some(product);
    let status=host(&embedded,budget,&mut |round| {
        if !completion.begin() {return Err(JobHistoryEncodingError::Denied);}
        let result=(|| {
            if !(round.live)() || !round.budget.within(budget) {return Err(JobHistoryEncodingError::Denied);}
            let product=product.take().ok_or(JobHistoryEncodingError::Denied)?;
            let observer=NativeJobHistoryObserver::new(round.coordinator,product,round.scope,round.budget,round.mode)?;
            observer.encode(round.expected,move ||(round.live)())
        })();
        completion.finish(result.is_ok());
        result
    });
    completion.exit(status)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn host_exit_without_one_successful_callback_is_not_evidence() {
        let denied=ExitCode::from(2);
        assert_eq!(Completion::default().exit(ExitCode::SUCCESS),denied);
        let mut once=Completion::default();assert!(once.begin());once.finish(false);
        assert_eq!(once.exit(ExitCode::SUCCESS),denied);
        let mut duplicate=Completion::default();assert!(duplicate.begin());duplicate.finish(true);
        assert!(!duplicate.begin());assert_eq!(duplicate.exit(ExitCode::SUCCESS),denied);
        let mut success=Completion::default();assert!(success.begin());success.finish(true);
        assert_eq!(success.exit(ExitCode::SUCCESS),ExitCode::SUCCESS);
    }
}
