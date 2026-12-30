//! Concrete optional Job history CPU owner for the actual process Coordinator.
//! The reviewed host explicitly installs the matching product and policy;
//! no model can open a source, grant a capability or schedule this operation.
use super::LinkedAdvice;
use harw_agent_compiler::model_pack::advisory_pack::Purpose;
use harw_job_runtime::{StoredJob,JobScope,coordinator::{Coordinator,Executor,
    attempt_history::JobHistoryLimits,
    runner::job_history::{JobHistoryBudget,JobHistoryMode,JobHistoryProductPin}}};
use harw_job_store::{FsJobRecordStore,attempt_observation::{AttemptHistoryLimits,AttemptObservationRefusal}};
use harw_native_model::{NativeModel,Error};
use harw_native_model_bridge::job_history_cpu::{JobHistoryCpu,JobHistoryInput,JobHistoryEmbeddings};
use harw_types::ContentDigest;
use std::sync::Arc;

#[derive(Debug,Clone,Copy,PartialEq,Eq)]
pub enum JobHistoryEncodingError {
    Denied,Stale,Projection,Source(AttemptObservationRefusal),Model(Error),
}
use JobHistoryEncodingError as E;
type R<T>=Result<T,E>;

/// Host-local owner borrows the same actual coordinator for its lifetime.
/// A product link alone neither creates nor enables this observer.
pub struct NativeJobHistoryObserver<'a,B:Executor> {
    coordinator:&'a Coordinator<FsJobRecordStore,B>,
    product:LinkedAdvice<JobHistoryCpu>,
    pin:JobHistoryProductPin,
    reviewed:JobHistoryBudget,
}
impl<'a,B:Executor> NativeJobHistoryObserver<'a,B> {
    pub fn new(coordinator:&'a Coordinator<FsJobRecordStore,B>,product:LinkedAdvice<JobHistoryCpu>,
        scope:JobScope,runtime:JobHistoryBudget,mode:JobHistoryMode)->R<Self> {
        if product.purpose()!=Purpose::LocalJobHistoryEncoding {return Err(E::Denied);}
        let spec=product.job_history_budget().ok_or(E::Denied)?;
        let limits=JobHistoryLimits {source:AttemptHistoryLimits {max_slots:spec.max_slots,
            max_record_bytes:spec.max_record_bytes,max_attempt_bytes:spec.max_attempt_bytes,
            max_total_bytes:spec.max_total_bytes},max_transitions_per_attempt:spec.max_transitions_per_attempt};
        let reviewed=JobHistoryBudget::new(spec.slots,spec.max_millis,limits).ok_or(E::Denied)?;
        if !runtime.within(reviewed) {return Err(E::Denied);}
        let pin=JobHistoryProductPin {
            owner:product.owner().to_hex().parse().map_err(|_|E::Denied)?,
            partition:product.partition().to_hex().parse().map_err(|_|E::Denied)?,
            release:product.release().to_hex().parse().map_err(|_|E::Denied)?,
        };
        coordinator.install_local_job_history(scope,pin,runtime,mode).map_err(E::Source)?;
        Ok(Self {coordinator,product,pin,reviewed})
    }
    /// Run on the caller's isolated work runtime, not on the coordinator's
    /// lease heartbeat task. The independently admitted live policy must
    /// remain current; this initializer is not a permission from a model.
    pub fn encode(&self,expected:&StoredJob,live:impl Fn()->bool+Send+Sync+'static)->R<JobHistoryEmbeddings> {
        let live=Arc::new(live);
        let mut held=self.coordinator.reserve_local_job_history(self.pin,self.reviewed,expected,||live())
            .map_err(E::Source)?;
        let stop=held.abort_probe();
        let abort:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(move ||stop() || !live());
        if abort() || !self.coordinator.local_job_history_current(&held) {return Err(E::Stale);}
        let observation=self.coordinator.observe_reserved_job_history(&mut held,||!abort()).map_err(E::Source)?;
        let commitment=observation.source_commitment();
        let request=JobHistoryInput::from_observation(&observation).ok_or(E::Projection)?;
        if abort() || !self.coordinator.local_job_history_current(&held) {return Err(E::Stale);}
        self.coordinator.take_local_job_history_encoding(&mut held).map_err(E::Source)?;
        // Scope is a host-local pin; no identifying value enters the
        // engine's typed numerical input or its embeddings.
        let mut scope_bytes=b"harw.local-job-history/v1\0".to_vec();
        for digest in [self.pin.owner,self.pin.partition,self.pin.release,commitment] {
            scope_bytes.extend_from_slice(digest.as_bytes());
        }
        let scope=ContentDigest::of(&scope_bytes);
        let package=self.product.package_pin();
        let factory=self.product.factory();
        let model=NativeModel::<JobHistoryCpu>::default();
        model.start(package,factory.interface,self.product.weights(),scope,|verified| {
            if abort() {return Err(Error::Cancelled);}
            let engine=(factory.construct)(verified)?;
            if abort() {return Err(Error::Cancelled);}
            Ok(engine)
        }).map_err(E::Model)?;
        let result=if abort() || !self.coordinator.local_job_history_current(&held) {Err(E::Stale)}
            else {
                let stop=Arc::clone(&abort);
                model.infer_pinned_cancellable(scope,package,request.clone(),move ||stop()).map_err(E::Model)
            };
        let stopped=model.stop().map_err(E::Model);
        drop(model);
        stopped?;
        let output=result?;
        if abort() || !self.coordinator.local_job_history_current(&held) {return Err(E::Stale);}
        let after=self.coordinator.observe_reserved_job_history(&mut held,||!abort()).map_err(E::Source)?;
        if after.source_commitment()!=commitment
            || JobHistoryInput::from_observation(&after).as_ref()!=Some(&request)
            || abort() || !self.coordinator.local_job_history_current(&held) {
            return Err(E::Stale);
        }
        drop(held);
        Ok(output)
    }
}

impl<B:Executor> Drop for NativeJobHistoryObserver<'_,B> {
    fn drop(&mut self) {
        self.coordinator.revoke_local_job_history();
    }
}

#[cfg(all(test,target_os="linux"))]
mod tests {
    use super::*;
    use crate::native_advisory::link_local_job_history;
    use harw_agent_artifact::ArtifactDigest;
    use harw_agent_compiler::model_pack::{advisory_pack::{AdviceBuild,AdviceIr,AdvicePack,IrSchema,
        PackSchema,JobHistoryBudgetSpec},Requirement,Storage,Weights};
    use harw_job_runtime::{JobSpec,JobSpecEnvelope,RunnerId,coordinator::{
        CoordinatorConfig,LinuxExecutor,LinuxExecutorOptions}};
    #[tokio::test]
    async fn actual_process_history_links_and_encodes_once()->Result<(),Box<dyn std::error::Error>> {
        let temp=tempfile::tempdir()?;
        let root=temp.path().join("workspace");
        std::fs::create_dir(&root)?;
        let coordinator=Coordinator::new(FsJobRecordStore::create_ambient(&temp.path().join("jobs"))?,
            LinuxExecutor::new(LinuxExecutorOptions::default())?,
            CoordinatorConfig::new(RunnerId::new("fixture")?,root))?;
        let job=coordinator.submit(JobSpecEnvelope::new(JobSpec::command("/bin/sh").arg("-c").arg("exit 0").build()?)?).await?;
        let id=job.id().clone();
        assert!(tokio::time::timeout(std::time::Duration::from_secs(30),job.wait()).await??.is_success());
        let row=coordinator.store().load(&id)?;
        let purpose=Purpose::LocalJobHistoryEncoding;
        let mut bytes=b"HWJOBH01".to_vec();bytes.resize(4392,0);
        // Fused layer first bias = 2, all other coefficients zero.
        let offset=8+832*4;bytes[offset..offset+4].copy_from_slice(&2f32.to_le_bytes());
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        static SOURCE:&[u8]=b"fixture static native job encoder";
        let pack=AdvicePack {schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.job-history@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights {storage:Storage::Embedded,digest:ArtifactDigest::of(weights)}};
        let spec=JobHistoryBudgetSpec {slots:1,max_millis:5000,max_slots:16,max_record_bytes:65536,
            max_attempt_bytes:65536,max_total_bytes:1048576,max_transitions_per_attempt:16};
        let ir=AdviceIr {schema:IrSchema::V1,owner:ArtifactDigest::of(b"owner"),partition:ArtifactDigest::of(b"partition"),
            plane:purpose.plane(),purpose,pack:pack.digest()?,review:Requirement::Required,command_budget:None,
            memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,
            goal_history_budget:None,plan_history_budget:None,job_history_budget:Some(spec),command_cognition_budget:None};
        let build=AdviceBuild {purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,release:ir.digest()?,
            target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded};
        let linked=link_local_job_history(build,&serde_json::to_vec(&ir)?,&serde_json::to_vec(&pack)?,ArtifactDigest::of(SOURCE))?;
        let budget=JobHistoryBudget::new(spec.slots,spec.max_millis,JobHistoryLimits {
            source:AttemptHistoryLimits {max_slots:spec.max_slots,max_record_bytes:spec.max_record_bytes,
                max_attempt_bytes:spec.max_attempt_bytes,max_total_bytes:spec.max_total_bytes},
            max_transitions_per_attempt:spec.max_transitions_per_attempt}).ok_or("budget")?;
        let observer=NativeJobHistoryObserver::new(&coordinator,linked,coordinator.config().scope.clone(),budget,JobHistoryMode::Terminal)
            .map_err(|why|format!("{why:?}"))?;
        assert_eq!(observer.encode(&row,||false).err(),Some(E::Source(AttemptObservationRefusal::Denied)));
        let embeddings=observer.encode(&row,||true).map_err(|why|format!("{why:?}"))?;
        assert_eq!(embeddings.fused()[0],2.);
        assert_eq!(observer.encode(&row,||true).err(),Some(E::Source(AttemptObservationRefusal::Denied)));
        assert!(coordinator.revoke_local_job_history());
        assert_eq!(observer.encode(&row,||true).err(),Some(E::Source(AttemptObservationRefusal::Denied)));
        Ok(())
    }
}
