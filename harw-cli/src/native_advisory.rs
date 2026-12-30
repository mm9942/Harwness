//! Typed link for evidence-review and tool-suggestion packages. No factory
//! construction, model evaluation, source access, dispatch, or authority.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{LinkError,
    advisory_pack::{AdviceBuild,CheckedAdvice,Purpose,assemble_advice},
    signal_graph::{BoundProfile,Installed,StrandKind},signal_planes::{Plane,PlaneGraph,JunctionCandidate,JunctionKind}};
use harw_core::turn_loop::capabilities::tool_suggestion::Choice;
use harw_native_model::{Engine,Error,PackagePin,VerifiedPackage};
#[cfg(feature="native-command-evidence")]
use harw_native_model_bridge::work_state::command_evidence_cpu::{self,CommandEvidenceCpu};
#[cfg(feature="native-command-cognition")]
use harw_native_model_bridge::work_state::command_cognition_cpu::{self,CommandCognitionCpu};
#[cfg(feature="native-local-memory-features")]
use harw_native_model_bridge::local_memory_cpu::{self,LocalMemoryCpu};
#[cfg(feature="native-local-dream-feedback")]
use harw_native_model_bridge::dream_feedback_cpu::{self,DreamFeedbackCpu};
#[cfg(feature="native-local-diary-density")]
use harw_native_model_bridge::diary_density_cpu::{self,DiaryDensityCpu};
#[cfg(feature="native-local-workbench-density")]
use harw_native_model_bridge::workbench_density_cpu::{self,WorkbenchDensityCpu};
#[cfg(feature="native-local-goal-history")]
use harw_native_model_bridge::goal_history_cpu::{self,GoalHistoryCpu};
#[cfg(feature="native-local-plan-history")]
use harw_native_model_bridge::plan_history_cpu::{self,PlanHistoryCpu};
#[cfg(feature="native-local-job-history")]
use harw_native_model_bridge::job_history_cpu::{self,JobHistoryCpu};
#[cfg(all(target_os="linux",feature="native-command-evidence"))]
pub(crate) mod job_owned_command;
#[cfg(all(target_os="linux",feature="native-command-evidence",feature="native-command-cognition"))]
pub(crate) mod job_owned_cognition;
#[cfg(all(target_os="linux",feature="native-command-evidence",feature="native-command-cognition"))]
pub use job_owned_cognition::{CommandCognitionAdvisory,CommandCognitionLimits};

#[cfg(all(unix,feature="native-local-job-history"))]
pub mod job_history_owner;
#[cfg(all(unix,feature="native-local-workbench-density"))]
pub mod workbench_density_owner;
#[cfg(all(unix,feature="native-local-memory-features",feature="native-local-workbench-density"))]
pub mod accepted_density_workers;
#[cfg(all(unix,feature="native-local-diary-density"))]
pub mod diary_density_owner;
#[cfg(feature="native-local-dream-feedback")]
pub mod dream_feedback_owner;
use harw_native_model_bridge::{tool_selection,
    verification::evidence_relation::{self,Observation,RelationAdvice}};

/// Actual statically linked implementation supplied by the build owner.
/// The selected product never replaces its engine interface with a string prompt.
pub struct AdviceFactory<E:Engine> {
    pub interface:&'static [u8],
    pub implementation:ArtifactDigest,
    pub construct:for<'a> fn(VerifiedPackage<'a>)->Result<E,Error>,
}
pub struct LinkedAdvice<E:Engine> {
    checked:CheckedAdvice<'static>,
    factory:AdviceFactory<E>,
    pin:PackagePin,
}
impl<E:Engine> AdviceFactory<E> {
    fn link_checked(self,build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],native:&[u8])
        ->Result<LinkedAdvice<E>,LinkError> {
        let checked=assemble_advice(build,ir,manifest)?;
        if native!=checked.purpose().interface() || self.interface!=native
            || ArtifactDigest::of(native)!=checked.pack().interface {
            return Err(LinkError::Interface);
        }
        if self.implementation!=checked.pack().implementation { return Err(LinkError::Implementation); }
        let pin=PackagePin {
            interface:checked.pack().interface.to_hex().parse().map_err(|_|LinkError::Interface)?,
            weights:checked.pack().weights.digest.to_hex().parse().map_err(|_|LinkError::Weights)?,
        };
        Ok(LinkedAdvice { checked,factory:self,pin })
    }
}
impl<E:Engine<Request=Observation,Response=RelationAdvice>> AdviceFactory<E> {
    pub fn link_evidence(self,build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8])
        ->Result<LinkedAdvice<E>,LinkError> {
        let purpose=match build.purpose {
            Purpose::EvidenceMemory=>evidence_relation::Purpose::MemoryReview,
            Purpose::EvidenceDream=>evidence_relation::Purpose::DreamReview,
            Purpose::EvidenceWork=>evidence_relation::Purpose::WorkReview,
            Purpose::ToolSelection|Purpose::CommandEvidenceEncoding|Purpose::CommandCognitionReview|Purpose::LocalMemoryFeatureEncoding|Purpose::LocalDreamFeedbackEncoding|Purpose::LocalDiaryDensityEncoding|Purpose::LocalWorkbenchDensityEncoding|Purpose::LocalGoalHistoryEncoding|Purpose::LocalPlanHistoryEncoding|Purpose::LocalJobHistoryEncoding=>return Err(LinkError::Interface),
        };
        self.link_checked(build,ir,manifest,evidence_relation::interface(purpose))
    }
}
impl<E:Engine<Request=tool_selection::Request,Response=Choice>> AdviceFactory<E> {
    pub fn link_tool_selection(self,build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8])
        ->Result<LinkedAdvice<E>,LinkError> {
        if build.purpose!=Purpose::ToolSelection { return Err(LinkError::Interface); }
        self.link_checked(build,ir,manifest,tool_selection::INTERFACE)
    }
}
/// Distinct typed CPU encoder selection. Even a verified WorkReview pack
/// cannot be reinterpreted as this input/output or spend its budget.
#[cfg(feature="native-command-evidence")]
pub fn link_command_evidence(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<CommandEvidenceCpu>,LinkError> {
    if build.purpose!=Purpose::CommandEvidenceEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:command_evidence_cpu::COMMAND_EVIDENCE_INTERFACE_V1,
        implementation,
        construct:command_evidence_cpu::command_evidence_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,command_evidence_cpu::COMMAND_EVIDENCE_INTERFACE_V1)
}

/// Separate cognitive review linker. No source owner is installed and no
/// inference, access grant, model activation or generic fallback occurs.
#[cfg(feature="native-command-cognition")]
pub fn link_command_cognition(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<CommandCognitionCpu>,LinkError> {
    if build.purpose!=Purpose::CommandCognitionReview
        || harw_native_model_bridge::work_state::command_evidence_cpu::COMMAND_EVIDENCE_PAIRING_INTERFACE_V1
            !=harw_agent_compiler::model_pack::command_cognition_junction::COMMAND_EVIDENCE_PAIRING_INTERFACE_V1 {
        return Err(LinkError::Interface);
    }
    let factory=AdviceFactory {
        interface:command_cognition_cpu::COMMAND_COGNITION_INTERFACE_V1,
        implementation,
        construct:command_cognition_cpu::command_cognition_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,command_cognition_cpu::COMMAND_COGNITION_INTERFACE_V1)
}

/// Exact linked allocations for both products. Merely providing identical
/// pack bytes in another allocation does not replace these mounts.
#[cfg(all(target_os="linux",feature="native-command-evidence",feature="native-command-cognition"))]
pub struct LinkedCommandCognitionJunction{
    encoder:std::sync::Arc<LinkedAdvice<CommandEvidenceCpu>>,
    cognition:std::sync::Arc<LinkedAdvice<CommandCognitionCpu>>,
    checked:harw_agent_compiler::model_pack::command_cognition_junction::CheckedCommandCognitionJunction,
}

/// Canonical source material of the statically linked direct pairing path.
/// Reviewers can pin this exact implementation before mounting it. Frame
/// both sources independently so a change of either changes the reviewed
/// implementation, not just a user-supplied label or generic encoder hook.
#[cfg(all(target_os="linux",feature="native-command-evidence",feature="native-command-cognition"))]
pub fn command_cognition_pairing_source()->Vec<u8>{
    let sources:&[&[u8]]=&[
        include_bytes!("native_advisory/job_owned_command.rs"),
        include_bytes!("../../harw-native-model-bridge/src/work_state/command_evidence_cpu.rs"),
    ];
    let mut bytes=b"harw.direct-command-pairing-source/v1\0".to_vec();
    for source in sources{
        bytes.extend_from_slice(&(source.len() as u64).to_le_bytes());
        bytes.extend_from_slice(source);
    }
    bytes
}

/// Link an independently selected two-product program and exact compiled
/// pairing implementation. No model starts and no scope is admitted here.
#[cfg(all(target_os="linux",feature="native-command-evidence",feature="native-command-cognition"))]
pub fn link_command_cognition_junction(
    encoder:std::sync::Arc<LinkedAdvice<CommandEvidenceCpu>>,
    cognition:std::sync::Arc<LinkedAdvice<CommandCognitionCpu>>,
    spec:&harw_agent_compiler::model_pack::command_cognition_junction::CommandCognitionJunctionSpec,
    expected_spec:ArtifactDigest,expected_program:ArtifactDigest,review_policy:&[u8])
    ->Result<LinkedCommandCognitionJunction,harw_agent_compiler::model_pack::signal_planes::ProgramError>{
    let source=command_cognition_pairing_source();
    let checked=spec.check(&encoder.checked,&cognition.checked,expected_spec,expected_program,&source,review_policy)?;
    Ok(LinkedCommandCognitionJunction{encoder,cognition,checked})
}

/// The local feature encoder has a unique native ABI and reviewed budget.
/// Linking does not admit a source, reserve resources or invoke the engine.
#[cfg(feature="native-local-memory-features")]
pub fn link_local_memory_features(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<LocalMemoryCpu>,LinkError> {
    if build.purpose!=Purpose::LocalMemoryFeatureEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:local_memory_cpu::LOCAL_MEMORY_INTERFACE_V1,
        implementation,
        construct:local_memory_cpu::local_memory_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,local_memory_cpu::LOCAL_MEMORY_INTERFACE_V1)
}

#[cfg(feature="native-local-memory-features")]
pub mod local_memory_owner {
    use super::*;
    use harw_core::{AgentSession,TurnHandle,turn_loop::accepted_context::AcceptedContextWork};
    use harw_runtime::assembly::{RuntimeAssembly,LocalMemoryProductPin,LocalMemoryFeaturePolicy,
        LocalMemoryFeatureSelection,LocalMemoryFeatureRefusal,LocalMemoryResponsePort,LocalMemoryDeliveredSelection};
    use harw_memory::routing::mounted_facts::LocalMemoryFeatureInput;
    use harw_types::ContentDigest;
    use local_memory_cpu::LocalMemoryEmbeddings;
    use std::sync::Arc;

    #[derive(Debug)]
    pub enum EncodeRefusal {
        Admission(LocalMemoryFeatureRefusal),
        Model(Error),
    }
    pub struct EncodedLocalMemory {
        observation:ContentDigest,
        embeddings:LocalMemoryEmbeddings,
    }
    impl EncodedLocalMemory {
        pub fn observation(&self)->ContentDigest { self.observation }
        pub fn embeddings(&self)->&LocalMemoryEmbeddings { &self.embeddings }
    }
    pub(super) fn pin(product:&LinkedAdvice<LocalMemoryCpu>)->Option<LocalMemoryProductPin> {
        Some(LocalMemoryProductPin {
            owner:product.owner().to_hex().parse().ok()?,
            release:product.release().to_hex().parse().ok()?,
            partition:product.partition().to_hex().parse().ok()?,
        })
    }

    /// The trusted local host separately selects the policy and exact
    /// verified release; the model cannot install its own authorization.
    /// Currently this is an explicit host entry, not an installed TUI tool.
    pub fn install(assembly:&RuntimeAssembly,product:&LinkedAdvice<LocalMemoryCpu>,
        policy:LocalMemoryFeaturePolicy)->Result<(),LocalMemoryFeatureRefusal> {
        let ceiling=product.memory_budget().ok_or(LocalMemoryFeatureRefusal::Denied)?;
        if product.purpose()!=Purpose::LocalMemoryFeatureEncoding || Some(policy.product)!=pin(product)
            || policy.slots>ceiling.slots || policy.max_millis>ceiling.max_millis {
            return Err(LocalMemoryFeatureRefusal::Denied);
        }
        assembly.install_local_memory_feature_policy(policy)
    }

    /// Optional per-turn mailbox for a real typed linked product. The
    /// trusted host supplies the control and independently services the
    /// bounded receiver; no automatic agent/model tool is exposed.
    pub fn open_response_port(assembly:&RuntimeAssembly,product:&LinkedAdvice<LocalMemoryCpu>,
        max_offers:u32)->Result<(LocalMemoryResponsePort,tokio::sync::mpsc::Receiver<AcceptedContextWork>),
            LocalMemoryFeatureRefusal> {
        if product.purpose()!=Purpose::LocalMemoryFeatureEncoding || product.memory_budget().is_none() {
            return Err(LocalMemoryFeatureRefusal::Denied);
        }
        assembly.open_local_memory_response_port(pin(product).ok_or(LocalMemoryFeatureRefusal::Denied)?,max_offers)
    }

    /// Join another independently opened original-root mailbox only after
    /// this exact Memory product and its budget have been reviewed.
    pub fn bind_response_port(assembly:&RuntimeAssembly,product:&LinkedAdvice<LocalMemoryCpu>,
        core:&Arc<harw_core::turn_loop::accepted_context::AcceptedContextPort>)
        ->Result<LocalMemoryResponsePort,LocalMemoryFeatureRefusal> {
        if product.purpose()!=Purpose::LocalMemoryFeatureEncoding || product.memory_budget().is_none() {
            return Err(LocalMemoryFeatureRefusal::Denied);
        }
        assembly.bind_local_memory_response_port(pin(product).ok_or(LocalMemoryFeatureRefusal::Denied)?,core)
    }

    /// The actual accepted-response ticket can be moved to a local worker.
    /// No AgentSession borrow or reconstructed TurnHandle is accepted here.
    /// The host retains the event until all model engines and permits drain.
    pub fn encode_accepted<'a>(assembly:&'a RuntimeAssembly,port:&'a LocalMemoryResponsePort,
        work:&'a AcceptedContextWork,product:&LinkedAdvice<LocalMemoryCpu>,selection:LocalMemoryFeatureSelection<'a>)
        ->Result<EncodedLocalMemory,EncodeRefusal> {
        let denied=||EncodeRefusal::Admission(LocalMemoryFeatureRefusal::Denied);
        if product.purpose()!=Purpose::LocalMemoryFeatureEncoding || Some(selection.product)!=pin(product) {
            return Err(denied());
        }
        let ceiling=product.memory_budget().ok_or_else(denied)?;
        let permit=assembly.reserve_accepted_local_memory_features(port,work,selection,ceiling.slots,ceiling.max_millis)
            .map_err(EncodeRefusal::Admission)?;
        let abort:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(permit.abort_probe());
        let result=run_encoder(product,permit.revision(),permit.features(),abort,||permit.current());
        drop(permit);
        result
    }

    struct BatchEntry {
        selected:LocalMemoryDeliveredSelection,
        encoded:EncodedLocalMemory,
    }

    /// The worker retains the actual event after inference and through
    /// owner-side validation of every returned observation. No raw text,
    /// source selection, or partial/stale batch is exposed to a model.
    pub struct AcceptedLocalMemoryBatch {
        assembly:Arc<RuntimeAssembly>,
        port:Arc<LocalMemoryResponsePort>,
        work:Arc<AcceptedContextWork>,
        entries:Vec<BatchEntry>,
        selected_count:usize,
    }
    pub struct ResolvedLocalMemoryBatch {
        pub selected_count:usize,
        pub omitted_by_cap:usize,
        pub encoded:Vec<EncodedLocalMemory>,
    }
    impl AcceptedLocalMemoryBatch {
        /// Consumes this lane's custody of the shared ticket. Anonymous embeddings are local
        /// observations, not evidence truth or authority to persist/learn.
        /// Empty is a completed empty accepted selection, distinct from
        /// an unavailable or stale event. All rows must still match.
        pub fn resolve(self)->Result<ResolvedLocalMemoryBatch,EncodeRefusal> {
            let stale=||EncodeRefusal::Admission(LocalMemoryFeatureRefusal::Stale);
            let current=|| self.work.is_live() && self.assembly
                .select_accepted_local_memory_features(&self.port,&self.work)
                .is_some_and(|rows|rows.len()==self.selected_count)
                && self.entries.iter().all(|entry|
                    self.assembly.accepted_local_memory_observation_current(&self.port,&self.work,
                        &entry.selected.selection(),entry.encoded.observation()))
                && self.work.is_live();
            if !current() || !current() { return Err(stale()); }
            // The source is revalidated immediately before releasing the
            // actual event; consumers must separately admit downstream use.
            let omitted_by_cap=self.selected_count.saturating_sub(self.entries.len());
            Ok(ResolvedLocalMemoryBatch { selected_count:self.selected_count,omitted_by_cap,
                encoded:self.entries.into_iter().map(|entry|entry.encoded).collect() })
        }
    }

    /// Explicit local worker dispatch for a genuine event received from
    /// open_response_port. Ownership, no borrowed session, bounded facts.
    /// The primary turn is never awaited by this worker. A dropped JoinHandle
    /// cannot fake native cleanup: the worker holds its actual event and
    /// compute permits through cooperative cancellation and model destruction.
    pub fn spawn_accepted_memory_worker(assembly:Arc<RuntimeAssembly>,port:Arc<LocalMemoryResponsePort>,
        work:AcceptedContextWork,product:Arc<LinkedAdvice<LocalMemoryCpu>>,max_facts:u8)
        ->Result<tokio::task::JoinHandle<Result<AcceptedLocalMemoryBatch,EncodeRefusal>>,EncodeRefusal> {
        spawn_shared_accepted_memory_worker(assembly,port,Arc::new(work),product,max_facts)
    }

    /// Share the one actual received event with independently admitted
    /// local observers. The Arc preserves original physical ticket custody;
    /// each Memory fact still has its own source and compute reservation.
    pub fn spawn_shared_accepted_memory_worker(assembly:Arc<RuntimeAssembly>,port:Arc<LocalMemoryResponsePort>,
        work:Arc<AcceptedContextWork>,product:Arc<LinkedAdvice<LocalMemoryCpu>>,max_facts:u8)
        ->Result<tokio::task::JoinHandle<Result<AcceptedLocalMemoryBatch,EncodeRefusal>>,EncodeRefusal> {
        let denied=||EncodeRefusal::Admission(LocalMemoryFeatureRefusal::Denied);
        if product.purpose()!=Purpose::LocalMemoryFeatureEncoding || product.memory_budget().is_none()
            || pin(&product)!=Some(port.product_pin()) || !(1..=32).contains(&max_facts) { return Err(denied()); }
        let runtime=tokio::runtime::Handle::try_current().map_err(|_|denied())?;
        Ok(runtime.spawn_blocking(move || {
            let stale=||EncodeRefusal::Admission(LocalMemoryFeatureRefusal::Stale);
            let selected=assembly.select_accepted_local_memory_features(&port,&work).ok_or_else(stale)?;
            let selected_count=selected.len();
            let mut entries=Vec::with_capacity(selected_count.min(usize::from(max_facts)));
            for candidate in selected.into_iter().take(usize::from(max_facts)) {
                if !work.is_live() { return Err(stale()); }
                let encoded=encode_accepted(&assembly,&port,&work,&product,candidate.selection())?;
                entries.push(BatchEntry { selected:candidate,encoded });
            }
            if !work.is_live() { return Err(stale()); }
            // No implicit persistence or provider transfer. A host must
            // receive and resolve the batch; an abandoned result drops it.
            Ok(AcceptedLocalMemoryBatch { assembly,port,work,entries,selected_count })
        }))
    }

    /// Run only the admitted local CPU encoder against the actual original
    /// root and turn, with the assembly-owned permit held through stop/drop.
    /// This does not schedule another agent, send text to a provider, learn,
    /// store a result or give the embeddings any execution authority.
    pub fn encode<'a>(assembly:&'a RuntimeAssembly,session:&'a AgentSession,handle:&'a TurnHandle,
        product:&LinkedAdvice<LocalMemoryCpu>,selection:LocalMemoryFeatureSelection<'a>)
        ->Result<EncodedLocalMemory,EncodeRefusal> {
        let denied=||EncodeRefusal::Admission(LocalMemoryFeatureRefusal::Denied);
        let stale=||EncodeRefusal::Admission(LocalMemoryFeatureRefusal::Stale);
        if product.purpose()!=Purpose::LocalMemoryFeatureEncoding || Some(selection.product)!=pin(product) {
            return Err(denied());
        }
        let ceiling=product.memory_budget().ok_or_else(denied)?;
        let permit=assembly.reserve_local_memory_features(session,handle,selection,ceiling.slots,ceiling.max_millis)
            .map_err(EncodeRefusal::Admission)?;
        let abort:Arc<dyn Fn()->bool+Send+Sync>=Arc::new(permit.abort_probe().ok_or_else(stale)?);
        let result=run_encoder(product,permit.revision(),permit.features(),abort,||permit.current());
        drop(permit);
        result
    }

    // Shared local execution path. The caller retains its physical
    // reservation through return, including errors and engine destruction.
    fn run_encoder(product:&LinkedAdvice<LocalMemoryCpu>,observation:ContentDigest,features:&LocalMemoryFeatureInput,
        abort:Arc<dyn Fn()->bool+Send+Sync>,current:impl Fn()->bool)
        ->Result<EncodedLocalMemory,EncodeRefusal> {
        let stale=||EncodeRefusal::Admission(LocalMemoryFeatureRefusal::Stale);
        if abort() || !current() { return Err(stale()); }
        let package=product.package_pin();
        let factory=product.factory();
        let model=harw_native_model::NativeModel::default();
        model.start(package,factory.interface,product.weights(),observation,|verified| {
            if abort() { return Err(Error::Cancelled); }
            let engine=(factory.construct)(verified)?;
            if abort() { return Err(Error::Cancelled); }
            Ok(engine)
        }).map_err(EncodeRefusal::Model)?;
        let result=if abort() || !current() {
            Err(stale())
        } else {
            let stop=Arc::clone(&abort);
            model.infer_pinned_cancellable(observation,package,(*features).clone(),move ||stop())
                .map_err(EncodeRefusal::Model)
        };
        let stopped=model.stop().map_err(EncodeRefusal::Model);
        drop(model);
        stopped?;
        let embeddings=result?;
        if abort() || !current() || abort() { return Err(stale()); }
        Ok(EncodedLocalMemory { observation,embeddings })
    }
}

/// Distinct verified local Dream feedback processor. The linker does not
/// grant Dream job access or an anonymous cohort read.
#[cfg(feature="native-local-dream-feedback")]
pub fn link_local_dream_feedback(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<DreamFeedbackCpu>,LinkError> {
    if build.purpose!=Purpose::LocalDreamFeedbackEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:dream_feedback_cpu::DREAM_FEEDBACK_INTERFACE_V1,
        implementation,
        construct:dream_feedback_cpu::dream_feedback_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,dream_feedback_cpu::DREAM_FEEDBACK_INTERFACE_V1)
}

/// A distinct verified Diary density package. Linking neither reads a
/// Diary nor proves source admission or runs local compute.
#[cfg(feature="native-local-diary-density")]
pub fn link_local_diary_density(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<DiaryDensityCpu>,LinkError> {
    if build.purpose!=Purpose::LocalDiaryDensityEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:diary_density_cpu::DIARY_DENSITY_INTERFACE_V1,
        implementation,
        construct:diary_density_cpu::diary_density_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,diary_density_cpu::DIARY_DENSITY_INTERFACE_V1)
}

/// A distinct checked Workbench density package. Linking does not
/// grant access to any session or reserve the original observation.
#[cfg(feature="native-local-workbench-density")]
pub fn link_local_workbench_density(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<WorkbenchDensityCpu>,LinkError> {
    if build.purpose!=Purpose::LocalWorkbenchDensityEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:workbench_density_cpu::WORKBENCH_DENSITY_INTERFACE_V1,
        implementation,
        construct:workbench_density_cpu::workbench_density_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,workbench_density_cpu::WORKBENCH_DENSITY_INTERFACE_V1)
}

/// A distinct checked Goal history package. No source access or evaluation.
#[cfg(feature="native-local-goal-history")]
pub fn link_local_goal_history(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<GoalHistoryCpu>,LinkError> {
    if build.purpose!=Purpose::LocalGoalHistoryEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:goal_history_cpu::GOAL_HISTORY_INTERFACE_V1,
        implementation,
        construct:goal_history_cpu::goal_history_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,goal_history_cpu::GOAL_HISTORY_INTERFACE_V1)
}

/// A distinct checked Plan history package. No source access or evaluation.
#[cfg(feature="native-local-plan-history")]
pub fn link_local_plan_history(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<PlanHistoryCpu>,LinkError> {
    if build.purpose!=Purpose::LocalPlanHistoryEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:plan_history_cpu::PLAN_HISTORY_INTERFACE_V1,
        implementation,
        construct:plan_history_cpu::plan_history_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,plan_history_cpu::PLAN_HISTORY_INTERFACE_V1)
}

/// A distinct checked Job history package. No source access or evaluation.
#[cfg(feature="native-local-job-history")]
pub fn link_local_job_history(build:AdviceBuild<'static>,ir:&[u8],manifest:&[u8],
    implementation:ArtifactDigest)->Result<LinkedAdvice<JobHistoryCpu>,LinkError> {
    if build.purpose!=Purpose::LocalJobHistoryEncoding { return Err(LinkError::Interface); }
    let factory=AdviceFactory {
        interface:job_history_cpu::JOB_HISTORY_INTERFACE_V1,
        implementation,
        construct:job_history_cpu::job_history_cpu_v1_factory,
    };
    factory.link_checked(build,ir,manifest,job_history_cpu::JOB_HISTORY_INTERFACE_V1)
}

impl<E:Engine> LinkedAdvice<E> {
    pub fn purpose(&self)->Purpose { self.checked.purpose() }
    pub fn owner(&self)->ArtifactDigest { self.checked.owner() }
    pub fn partition(&self)->ArtifactDigest { self.checked.partition() }
    pub fn release(&self)->ArtifactDigest { self.checked.release() }
    pub fn command_cognition_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::CommandCognitionBudgetSpec> {
        self.checked.command_cognition_budget()
    }
    pub fn command_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::CommandEvidenceBudgetSpec> {
        self.checked.command_budget()
    }
    pub fn memory_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::MemoryFeatureBudgetSpec> {
        self.checked.memory_budget()
    }
    pub fn dream_feedback_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::DreamFeedbackBudgetSpec> {
        self.checked.dream_feedback_budget()
    }
    pub fn diary_density_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::DiaryDensityBudgetSpec> {
        self.checked.diary_density_budget()
    }
    pub fn workbench_density_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::WorkbenchDensityBudgetSpec> {
        self.checked.workbench_density_budget()
    }
    pub fn goal_history_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::GoalHistoryBudgetSpec> {
        self.checked.goal_history_budget()
    }
    pub fn plan_history_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::PlanHistoryBudgetSpec> {
        self.checked.plan_history_budget()
    }
    pub fn job_history_budget(&self)->Option<harw_agent_compiler::model_pack::advisory_pack::JobHistoryBudgetSpec> {
        self.checked.job_history_budget()
    }
    pub fn signal_profile(&self)->&BoundProfile { self.checked.signal_profile() }
    pub fn plane_graph(&self)->PlaneGraph { self.checked.plane_graph() }
    pub fn installed(&self)->Installed { self.checked.installed() }
    pub fn package_pin(&self)->PackagePin { self.pin }
    /// Build artifact only. The actual live owner must bind source access,
    /// exact plane/partition, package, resource budget and confirmed cleanup
    /// before using this constructor. Linking itself invokes nothing.
    pub fn factory(&self)->&AdviceFactory<E> { &self.factory }
    pub fn weights(&self)->&'static [u8] { self.checked.weights() }
}

/// Independently selected local execution owner binding. This is correlated
/// by the actual owner with its live lease, source purpose and budget.
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
pub struct AdviceOwnerPin {
    pub owner:ArtifactDigest,pub partition:ArtifactDigest,pub release:ArtifactDigest,pub profile:ArtifactDigest,
}
impl<E:Engine> LinkedAdvice<E> {
    pub fn owner_pin(&self)->AdviceOwnerPin {
        AdviceOwnerPin { owner:self.owner(),partition:self.partition(),release:self.release(),
            profile:self.signal_profile().checked().digest() }
    }
}

/// Actual checked junction candidates from one independently selected live
/// PlaneProgram. A matching candidate is still not an authorization receipt.
/// The caller's owner check must verify actual source and transfer admission,
/// the round/epoch mapping, all scopes, the lease and resource budget.
pub struct ToolWorkJunctions<'a> {
    pub program:ArtifactDigest,
    pub system:&'a JunctionCandidate,
    pub information:&'a JunctionCandidate,
    pub system_scope:ArtifactDigest,
    pub information_scope:ArtifactDigest,
    pub cognitive_scope:ArtifactDigest,
    pub cognitive_epoch:u64,
    pub round_number:u32,
}
#[derive(Clone,Copy,Debug,Eq,PartialEq)]
struct ToolWorkPins {
    catalog:ArtifactDigest,offers:ArtifactDigest,item:ArtifactDigest,
    source:ArtifactDigest,intent:ArtifactDigest,round_number:u32,
}
impl ToolWorkPins {
    fn from_work(work:&harw_core::turn_loop::capabilities::tool_suggestion::port::Work)
        ->Result<Self,tool_selection::Refusal> {
        let offers=work.round().offers_digest().map_err(|_|tool_selection::Refusal::Stale)?;
        Ok(Self {
            catalog:ArtifactDigest::from_bytes(*work.round().catalog_revision().as_bytes()),
            offers:ArtifactDigest::from_bytes(*offers.as_bytes()),
            item:ArtifactDigest::of(work.source_item().as_str().as_bytes()),
            source:ArtifactDigest::from_bytes(*work.source_digest().as_bytes()),
            intent:ArtifactDigest::of(work.intent().as_bytes()),round_number:work.round_number(),
        })
    }
}
impl ToolWorkJunctions<'_> {
    fn verify(&self,owner:AdviceOwnerPin,installed:Installed,pins:ToolWorkPins)->bool {
        if self.program.as_bytes()==&[0;32] || self.round_number!=pins.round_number
            || self.cognitive_scope.as_bytes()==&[0;32] { return false; }
        for candidate in [self.system,self.information] {
            let plane=candidate.destination_plane();
            if candidate.program()!=self.program || plane.plane!=Plane::Cognition
                || plane.owner!=owner.owner || plane.partition!=owner.partition
                || candidate.destination_installed()!=installed
                || candidate.projection().destination.strand!=StrandKind::ToolSelection
                || candidate.projection().destination.schema!=installed.input_schema
                || candidate.projection().scope!=self.cognitive_scope
                || candidate.projection().epoch!=self.cognitive_epoch {
                return false;
            }
        }
        let sys=self.system.source();
        let info=self.information.source();
        self.system.junction().kind==JunctionKind::SystemObservation
            && sys.endpoint.plane==Plane::InternalSystem && sys.origin==Plane::InternalSystem
            && sys.scope==self.system_scope && sys.record==pins.catalog
            && self.system.projection().payload==pins.offers
            && self.information.junction().kind==JunctionKind::InformationProjection
            && info.endpoint.plane==Plane::InternalInformation
            && matches!(info.origin,Plane::ExternalInformation|Plane::InternalInformation)
            && info.scope==self.information_scope && info.record==pins.item && info.payload==pins.source
            && self.information.projection().payload==pins.intent
    }
}
impl<E:Engine<Request=tool_selection::Request,Response=Choice>> LinkedAdvice<E> {
    /// Called by the admitted owner on its separate local worker, never the
    /// interactive turn loop. The Work ticket remains owned through cold
    /// load, inference and actual engine destruction. A deadline alone does
    /// not release its slot. Cooperative/native computation may still drain.
    /// No ToolCall, effect grant, lease or user-context access is introduced.
    pub fn run_tool_work(&self,work:harw_core::turn_loop::capabilities::tool_suggestion::port::Work,
        actual:AdviceOwnerPin,junctions:&ToolWorkJunctions<'_>,
        mut current:impl FnMut(&AdviceOwnerPin,&ToolWorkJunctions<'_>,&harw_core::turn_loop::capabilities::tool_suggestion::port::Work)->bool,
    )->Result<harw_core::turn_loop::capabilities::tool_suggestion::port::Completed,tool_selection::Refusal> {
        use tool_selection::Refusal;
        let binding=self.owner_pin();
        let pins=ToolWorkPins::from_work(&work)?;
        if self.purpose()!=Purpose::ToolSelection || actual!=binding || !work.is_live()
            || !junctions.verify(binding,self.installed(),pins)
            || !current(&binding,junctions,&work) { return Err(Refusal::Denied); }
        let model=harw_native_model::NativeModel::default();
        model.start(self.pin,self.factory.interface,self.weights(),work.round().catalog_revision(),self.factory.construct)
            .map_err(Refusal::Model)?;
        let result=tool_selection::infer_work(&model,self.pin,&work,||current(&binding,junctions,&work));
        let stopped=model.stop().map_err(Refusal::Model);
        // This is the sole model instance. The worker does not acknowledge
        // cleanup until after dropping it, even on an inference error.
        drop(model);
        stopped?;
        let choice=result?;
        if !junctions.verify(binding,self.installed(),pins) || !current(&binding,junctions,&work) { return Err(Refusal::Stale); }
        work.complete(choice).ok_or(Refusal::Stale)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_agent_compiler::model_pack::{Requirement,Storage,Weights,
        advisory_pack::{AdviceIr,AdvicePack,IrSchema,PackSchema}};
    use harw_native_model::Cancellation;

    struct NeverEvidence;
    impl Engine for NeverEvidence {
        type Request=Observation; type Response=RelationAdvice;
        fn infer(&self,_:Observation,_:&Cancellation)->Result<RelationAdvice,Error> { panic!("no inference in link") }
    }
    struct NeverTool;
    impl Engine for NeverTool {
        type Request=tool_selection::Request; type Response=Choice;
        fn infer(&self,_:tool_selection::Request,_:&Cancellation)->Result<Choice,Error> { panic!("no inference in link") }
    }
    const SOURCE:&[u8]=b"fixture advice source";
    const WEIGHTS:&[u8]=b"fixture advice weights";
    fn documents(purpose:Purpose)->Result<(AdviceBuild<'static>,Vec<u8>,Vec<u8>),Box<dyn std::error::Error>> {
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.advice@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights { storage:Storage::Embedded,digest:ArtifactDigest::of(WEIGHTS) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:ArtifactDigest::of(b"owner"),
            partition:ArtifactDigest::of(b"partition"),plane:purpose.plane(),purpose,
            pack:pack.digest()?,review:Requirement::Required,command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest()?,target:"fixture-target",implementation:SOURCE,weights:WEIGHTS,storage:Storage::Embedded };
        Ok((build,serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?))
    }
    #[cfg(feature="native-command-cognition")]
    #[test]
    fn command_cognition_links_without_dispatch()->Result<(),Box<dyn std::error::Error>>{
        use harw_agent_compiler::model_pack::{advisory_pack::CommandCognitionBudgetSpec,
            signal_graph::StrandKind,signal_planes::Plane};
        let purpose=Purpose::CommandCognitionReview;
        let mut bytes=b"HWCCOG01".to_vec();
        bytes.extend([0u8;702*4]);
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let pack=AdvicePack{schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.command-cognition@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights{storage:Storage::Embedded,digest:ArtifactDigest::of(weights)}};
        let budget=CommandCognitionBudgetSpec{slots:1,max_millis:250,max_rows:16};
        let ir=AdviceIr{schema:IrSchema::V1,owner:ArtifactDigest::of(b"owner"),
            partition:ArtifactDigest::of(b"cognition partition"),plane:Plane::Cognition,purpose,
            pack:pack.digest()?,review:Requirement::Required,command_cognition_budget:Some(budget),
            command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,
            workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None};
        let build=||AdviceBuild{purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded};
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        let linked=link_command_cognition(build(),&i,&p,ArtifactDigest::of(SOURCE))?;
        assert_eq!(linked.command_cognition_budget(),Some(budget));
        assert_eq!(linked.command_budget(),None);
        assert_eq!(linked.installed().kind,StrandKind::CommandCognitionReview);
        assert_eq!(linked.plane_graph().plane,Plane::Cognition);
        assert_eq!(link_command_cognition(AdviceBuild{purpose:Purpose::CommandEvidenceEncoding,..build()},
            &i,&p,ArtifactDigest::of(SOURCE)).err(),Some(LinkError::Interface));
        assert_eq!(link_command_cognition(build(),&i,&p,ArtifactDigest::of(b"foreign")).err(),Some(LinkError::Implementation));
        Ok(())
    }

    #[cfg(all(target_os="linux",feature="native-command-evidence",feature="native-command-cognition"))]
    #[test]
    fn command_cognition_pool_links_distinct_products_without_dispatch()->Result<(),Box<dyn std::error::Error>>{
        use std::sync::Arc;
        use harw_agent_compiler::model_pack::{advisory_pack::{CommandEvidenceBudgetSpec,CommandCognitionBudgetSpec},
            command_cognition_junction::{CommandCognitionJunctionSpec,PairingSchema,COMMAND_EVIDENCE_PAIRING_INTERFACE_V1},
            signal_graph::Budget};
        use job_owned_cognition::{CommandCognitionLimits,CommandCognitionPool};
        fn fixture(purpose:Purpose,owner:ArtifactDigest,partition:ArtifactDigest,weights:&'static [u8])
            ->Result<(AdviceBuild<'static>,Vec<u8>,Vec<u8>),Box<dyn std::error::Error>>{
            let pack=AdvicePack{schema:PackSchema::V1,purpose,
                product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.command-pipeline@1")?,
                version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
                interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
                weights:Weights{storage:Storage::Embedded,digest:ArtifactDigest::of(weights)}};
            let ir=AdviceIr{schema:IrSchema::V1,owner,partition,plane:purpose.plane(),purpose,
                pack:pack.digest()?,review:Requirement::Required,
                command_budget:(purpose==Purpose::CommandEvidenceEncoding).then_some(CommandEvidenceBudgetSpec{slots:2,max_millis:500}),
                command_cognition_budget:(purpose==Purpose::CommandCognitionReview).then_some(CommandCognitionBudgetSpec{slots:1,max_millis:250,max_rows:16}),
                memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,
                goal_history_budget:None,plan_history_budget:None,job_history_budget:None};
            let build=AdviceBuild{purpose,plane:ir.plane,owner,partition,release:ir.digest()?,
                target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded};
            Ok((build,serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?))
        }
        let mut bytes=b"HWCEV001".to_vec();bytes.extend([0u8;392*4]);
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let build_encoder=||fixture(Purpose::CommandEvidenceEncoding,ArtifactDigest::of(b"system owner"),
            ArtifactDigest::of(b"system partition"),weights);
        let (build,ir,pack)=build_encoder()?;
        let encoder=Arc::new(link_command_evidence(build,&ir,&pack,ArtifactDigest::of(SOURCE))?);
        let (build,ir,pack)=build_encoder()?;
        let foreign_same_product=Arc::new(link_command_evidence(build,&ir,&pack,ArtifactDigest::of(SOURCE))?);
        let mut bytes=b"HWCCOG01".to_vec();bytes.extend([0u8;702*4]);
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let (build,ir,pack)=fixture(Purpose::CommandCognitionReview,ArtifactDigest::of(b"cognitive owner"),
            ArtifactDigest::of(b"cognitive partition"),weights)?;
        let cognition=Arc::new(link_command_cognition(build,&ir,&pack,ArtifactDigest::of(SOURCE))?);
        let policy=b"synthetic reviewed policy";
        let spec=CommandCognitionJunctionSpec{schema:PairingSchema::V1,product:ArtifactDigest::of(b"pipeline"),
            owner:ArtifactDigest::of(b"pairing owner"),encoder_release:encoder.release(),cognition_release:cognition.release(),
            encoder_egress:encoder.installed().output_schema,cognition_ingress:cognition.installed().input_schema,
            pairing_interface:ArtifactDigest::of(COMMAND_EVIDENCE_PAIRING_INTERFACE_V1),
            pairing_implementation:ArtifactDigest::of(&command_cognition_pairing_source()),review_policy:ArtifactDigest::of(policy),
            max_rows:8,budget:Budget{max_events_per_cycle:1,max_millis_per_event:60}};
        let spec_pin=spec.digest()?;
        let program_pin=spec.candidate(&encoder.checked,&cognition.checked)?.digest()?;
        assert!(link_command_cognition_junction(encoder.clone(),cognition.clone(),&spec,spec_pin,
            program_pin,b"foreign policy").is_err());
        let linked=Arc::new(link_command_cognition_junction(encoder.clone(),cognition.clone(),&spec,spec_pin,program_pin,policy)?);
        let limits=CommandCognitionLimits{slots:1,max_millis:200,max_rows:8};
        assert!(CommandCognitionPool::new(linked.clone(),CommandCognitionLimits{slots:2,..limits}).is_none());
        assert!(CommandCognitionPool::new(linked.clone(),CommandCognitionLimits{max_rows:9,..limits}).is_none());
        assert!(CommandCognitionPool::new(linked.clone(),CommandCognitionLimits{max_millis:251,..limits}).is_none());
        let pool=CommandCognitionPool::new(linked.clone(),limits).ok_or("cognition pool")?;
        assert!(pool.matches_encoder(&encoder));
        assert!(!pool.matches_encoder(&foreign_same_product));
        assert_eq!(pool.available_slots(),1);
        let declaration=pool.declaration().ok_or("declaration")?;
        assert_eq!(declaration.max_rows,8);
        assert_eq!(declaration.max_millis,200);
        assert_eq!(declaration.release.as_bytes(),cognition.release().as_bytes());
        assert_eq!(declaration.program.as_bytes(),program_pin.as_bytes());

        // The actual physical Review allocates separate unique receivers,
        // never an externally supplied sender or a foreign source Arc.
        use crate::job_worker::job_policy_owner::{JobPolicyReviewBootstrap,bind,
            fixture_idle_host,fixture_check_cognition_mount};
        use job_owned_command::CommandPolicyLimits;
        use harw_session_store::JobStore;
        let home=tempfile::tempdir()?;
        let root=home.path();
        let host=fixture_idle_host(&root.join("host"))?;
        let profile=harw_home::profile_dir(root,&harw_home::active_profile_name(root))?;
        let jobs=Arc::new(JobStore::new(&profile));
        std::fs::create_dir_all(jobs.root())?;
        let cwd=root.join("ws");
        std::fs::create_dir_all(&cwd)?;
        let cwd=cwd.canonicalize()?;
        let bootstrap=||JobPolicyReviewBootstrap::new(&host,harw_runtime::EntryKind::Tui,1,|_|Ok(()));
        let encoder_limits=CommandPolicyLimits{max_calls:1,max_millis_each:100,max_total_millis:100,
            max_observations:8,max_source_bytes:4096,max_goal_advance:0,max_age_millis:10_000};
        assert!(bootstrap().with_command_product(encoder.clone(),encoder_limits)?
            .with_command_cognition(linked.clone(),limits,1,|_|Ok(())).is_err());
        assert!(bootstrap().with_command_product(foreign_same_product,encoder_limits)?
            .with_command_consumer(1,|_|Ok(()))?
            .with_command_cognition(linked.clone(),limits,1,|_|Ok(())).is_err());
        let captured_encoder=Arc::new(std::sync::Mutex::new(None));
        let captured_cognition=Arc::new(std::sync::Mutex::new(None));
        let enc=captured_encoder.clone();let cog=captured_cognition.clone();
        let configured=bootstrap().with_command_product(encoder.clone(),encoder_limits)?
            .with_command_consumer(1,move|inbox|{*enc.lock().map_err(|_|"encoder")?=Some(inbox);Ok(())})?
            .with_command_cognition(linked,limits,1,move|inbox|{*cog.lock().map_err(|_|"cognition")?=Some(inbox);Ok(())})?;
        let mounted=bind(jobs.clone(),root,&cwd,configured)?;
        let mounted_pool=&mounted.command_product().ok_or("command mount")?.cognition.as_ref().ok_or("cognition mount")?.pool;
        assert!(mounted_pool.matches_encoder(&encoder));
        assert_eq!(mounted_pool.declaration(),Some(declaration));
        let encoder_inbox=captured_encoder.lock().map_err(|_|"encoder")?.take().ok_or("encoder inbox")?;
        let cognition_inbox=captured_cognition.lock().map_err(|_|"cognition")?.take().ok_or("cognition inbox")?;
        fixture_check_cognition_mount(&mounted,&jobs,encoder_inbox,cognition_inbox)?;
        Ok(())
    }

    #[test]
    fn exact_typed_bridge_interface_links_without_loading()->Result<(),Box<dyn std::error::Error>> {
        for purpose in [Purpose::EvidenceMemory,Purpose::EvidenceDream,Purpose::EvidenceWork] {
            let (build,ir,pack)=documents(purpose)?;
            let factory=AdviceFactory::<NeverEvidence> { interface:purpose.interface(),
                implementation:ArtifactDigest::of(SOURCE),construct:|_|panic!("no load in link") };
            let linked=factory.link_evidence(build,&ir,&pack)?;
            assert_eq!(linked.purpose(),purpose);
            assert_eq!(linked.plane_graph().plane,purpose.plane());
        }
        let purpose=Purpose::ToolSelection;
        let (build,ir,pack)=documents(purpose)?;
        let factory=AdviceFactory::<NeverTool> { interface:tool_selection::INTERFACE,
            implementation:ArtifactDigest::of(SOURCE),construct:|_|panic!("no load in link") };
        assert_eq!(factory.link_tool_selection(build,&ir,&pack)?.purpose(),purpose);
        let (build,ir,pack)=documents(Purpose::EvidenceMemory)?;
        let mismatch=AdviceFactory::<NeverEvidence> { interface:Purpose::EvidenceDream.interface(),
            implementation:ArtifactDigest::of(SOURCE),construct:|_|panic!("no load") };
        assert_eq!(mismatch.link_evidence(build,&ir,&pack).err(),Some(LinkError::Interface));
        Ok(())
    }
    #[cfg(feature="native-command-evidence")]
    #[test]
    fn command_encoder_links_exact_native_factory_without_dispatch()->Result<(),Box<dyn std::error::Error>> {
        let purpose=Purpose::CommandEvidenceEncoding;
        let mut bytes=b"HWCEV001".to_vec();
        bytes.resize(1576,0);
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.command-encoding@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights { storage:Storage::Embedded,digest:ArtifactDigest::of(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:ArtifactDigest::of(b"owner"),
            partition:ArtifactDigest::of(b"partition"),plane:purpose.plane(),purpose,
            pack:pack.digest()?,review:Requirement::Required,command_budget:Some(harw_agent_compiler::model_pack::advisory_pack::CommandEvidenceBudgetSpec { slots:2,max_millis:250 }),memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest()?,target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        let linked=std::sync::Arc::new(link_command_evidence(build,&i,&p,ArtifactDigest::of(SOURCE))?);
        assert_eq!(linked.command_budget(),ir.command_budget);
        assert_eq!(linked.purpose(),purpose);
        assert_eq!(linked.installed().kind,StrandKind::CommandEvidenceEncoding);
        assert_eq!(linked.factory().interface,command_evidence_cpu::COMMAND_EVIDENCE_INTERFACE_V1);
        assert_eq!(linked.weights(),weights);
        #[cfg(target_os="linux")]
        job_owned_command::tests::verify_linked_policy_nomination(&linked)?;
        let (foreign,ir,pack)=documents(Purpose::EvidenceWork)?;
        assert_eq!(link_command_evidence(foreign,&ir,&pack,ArtifactDigest::of(SOURCE)).err(),
            Some(LinkError::Interface));
        Ok(())
    }
    #[cfg(feature="native-local-memory-features")]
    #[test]
    fn local_memory_encoder_links_concrete_factory_without_admission()->Result<(),Box<dyn std::error::Error>> {
        let purpose=Purpose::LocalMemoryFeatureEncoding;
        let mut bytes=b"HWMEM001".to_vec();
        bytes.resize(1608,0);
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.local-memory@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights { storage:Storage::Embedded,digest:ArtifactDigest::of(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:ArtifactDigest::of(b"owner"),
            partition:ArtifactDigest::of(b"partition"),plane:purpose.plane(),purpose,
            pack:pack.digest()?,review:Requirement::Required,command_budget:None,
            memory_budget:Some(harw_agent_compiler::model_pack::advisory_pack::MemoryFeatureBudgetSpec { slots:2,max_millis:250 }),dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest()?,target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        let linked=link_local_memory_features(build,&i,&p,ArtifactDigest::of(SOURCE))?;
        assert_eq!(linked.memory_budget(),ir.memory_budget);
        assert_eq!(linked.purpose(),purpose);
        assert_eq!(linked.installed().kind,StrandKind::LocalMemoryFeatureEncoding);
        assert_eq!(linked.factory().interface,local_memory_cpu::LOCAL_MEMORY_INTERFACE_V1);
        assert_eq!(linked.weights(),weights);
        let (foreign,ir,pack)=documents(Purpose::EvidenceMemory)?;
        assert_eq!(link_local_memory_features(foreign,&ir,&pack,ArtifactDigest::of(SOURCE)).err(),
            Some(LinkError::Interface));
        Ok(())
    }
    #[cfg(feature="native-local-dream-feedback")]
    #[test]
    fn dream_feedback_links_only_own_concrete_factory_and_budget()->Result<(),Box<dyn std::error::Error>> {
        let purpose=Purpose::LocalDreamFeedbackEncoding;
        let mut bytes=b"HWDREAM1".to_vec();
        bytes.resize(2984,0);
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.dream-feedback@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights { storage:Storage::Embedded,digest:ArtifactDigest::of(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:ArtifactDigest::of(b"owner"),
            partition:ArtifactDigest::of(b"partition"),plane:purpose.plane(),purpose,
            pack:pack.digest()?,review:Requirement::Required,command_budget:None,memory_budget:None,
            dream_feedback_budget:Some(harw_agent_compiler::model_pack::advisory_pack::DreamFeedbackBudgetSpec {
                slots:2,max_millis:250,max_rows:64 }),diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest()?,target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        let linked=link_local_dream_feedback(build,&i,&p,ArtifactDigest::of(SOURCE))?;
        assert_eq!(linked.dream_feedback_budget(),ir.dream_feedback_budget);
        assert_eq!(linked.purpose(),purpose);
        assert_eq!(linked.installed().kind,StrandKind::LocalDreamFeedbackEncoding);
        assert_eq!(linked.factory().interface,dream_feedback_cpu::DREAM_FEEDBACK_INTERFACE_V1);
        assert_eq!(linked.weights(),weights);
        use harw_runtime::dream_run::LocalDreamFeedbackObserver;
        let observer=dream_feedback_owner::NativeDreamFeedbackObserver::new(linked,
            std::sync::Arc::new(|_|panic!("construction cannot observe")))?;
        assert!(observer.limits().slots==2 && observer.limits().max_millis==250 && observer.limits().max_rows==64);
        assert_eq!(observer.product().owner.to_string(),ir.owner.to_hex());
        let (foreign,ir,pack)=documents(Purpose::EvidenceDream)?;
        assert_eq!(link_local_dream_feedback(foreign,&ir,&pack,ArtifactDigest::of(SOURCE)).err(),
            Some(LinkError::Interface));
        Ok(())
    }
    #[cfg(all(unix,feature="native-local-diary-density"))]
    #[tokio::test]
    async fn actual_local_diary_job_runs_checked_cpu_and_rejects_changed_source()->Result<(),Box<dyn std::error::Error>> {
        use crate::runtime_entry::memory_fixture::World;
        use harw_knowledge::{AgentId,AgentRoleRef,VisibilityScope};
        use harw_knowledge::diary::{DiaryEntry,DiaryTrigger,append};
        use harw_ops::dream_run::{DreamLauncher,DreamTrigger};
        use harw_runtime::dream_run::{RuntimeDreamLauncher,DreamScope,LocalDiaryObserver,
            LocalDiaryPolicy,DiaryObservationRequirement};
        use harw_session_store::JobStore;
        use std::sync::{Arc,atomic::{AtomicBool,AtomicUsize,Ordering}};

        let purpose=Purpose::LocalDiaryDensityEncoding;
        let mut w=[0.0_f32;432];
        w[2]=2.;w[51]=3.;w[187]=4.;w[233]=1.;w[241]=1.;w[249]=1.;
        let mut bytes=b"HWDARY01".to_vec();
        for coefficient in w { bytes.extend_from_slice(&coefficient.to_le_bytes()); }
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.diary-density@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights { storage:Storage::Embedded,digest:ArtifactDigest::of(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:ArtifactDigest::of(b"diary-owner"),
            partition:ArtifactDigest::of(b"diary-partition"),plane:purpose.plane(),purpose,
            pack:pack.digest()?,review:Requirement::Required,command_budget:None,memory_budget:None,
            dream_feedback_budget:None,
            diary_density_budget:Some(harw_agent_compiler::model_pack::advisory_pack::DiaryDensityBudgetSpec {
                slots:1,max_millis:5000,max_rows:8,max_bytes_per_file:65536 }),workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest()?,target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        let linked=link_local_diary_density(build,&i,&p,ArtifactDigest::of(SOURCE))?;
        assert_eq!(linked.diary_density_budget(),ir.diary_density_budget);
        assert_eq!(linked.installed().kind,StrandKind::LocalDiaryDensityEncoding);
        assert_eq!(linked.factory().interface,diary_density_cpu::DIARY_DENSITY_INTERFACE_V1);
        let (foreign,foreign_ir,foreign_pack)=documents(Purpose::EvidenceDream)?;
        assert_eq!(link_local_diary_density(foreign,&foreign_ir,&foreign_pack,ArtifactDigest::of(SOURCE)).err(),
            Some(LinkError::Interface));

        let world=World::new()?;
        let folder=world.isolated("diary-density-native")?;
        let memory=world.memory(&folder)?;
        let context=memory.context();
        harw_runtime::prepare_project_home(context)?;
        let knowledge=Arc::new(harw_runtime::knowledge_store(context).ok_or("isolated knowledge missing")?);
        let part=harw_runtime::job_store_root(context).ok_or("isolated job root missing")?;
        let jobs=Arc::new(JobStore::new(&part));
        let agent=AgentId::new("source-agent");
        let reader=AgentRoleRef::new("diary-review");
        for (time,trigger) in [
            ("2026-12-29T00:00:00Z",DiaryTrigger::EndOfSession),
            ("2026-12-29T00:00:20Z",DiaryTrigger::DreamReflection),
        ] {
            append(&knowledge,&DiaryEntry {agent_id:agent.clone(),recorded_at:time.parse()?,trigger,
                visibility:VisibilityScope::ExplicitlyGranted(vec![reader.clone()]),
                body:"SYNTHETIC_DIARY_INTERNAL_ONLY".into() })?;
        }
        let provider=Arc::new(harw_core::EchoModelProvider::new(r#"{"summary":"fixture","suggestions":[]}"#));
        let launcher=RuntimeDreamLauncher::for_scope(provider,Arc::clone(&knowledge),Some(Arc::clone(&jobs)),
            world.sessions()?,Arc::new(harw_config::ResolvedConfig::default()),DreamScope::for_context(context));
        let scope=launcher.local_feedback_scope().ok_or("Diary scope missing")?;
        let calls=Arc::new(AtomicUsize::new(0));
        let change=Arc::new(AtomicBool::new(false));
        let observer=Arc::new(diary_density_owner::NativeDiaryDensityObserver::new(linked,Arc::new({
            let calls=Arc::clone(&calls); let change=Arc::clone(&change);
            let store=Arc::clone(&knowledge); let agent=agent.clone(); let reader=reader.clone();
            move |result| {
                assert_ne!(result.observation().as_bytes(),&[0;32]);
                assert!((result.embeddings().fused()[0]-9.*2f64.ln()).abs()<1e-12);
                calls.fetch_add(1,Ordering::SeqCst);
                // Simulate a competing trusted writer during consumption;
                // this is a fixture only, not a durable model action.
                if change.load(Ordering::Acquire) {
                    append(&store,&DiaryEntry {agent_id:agent.clone(),
                        recorded_at:"2026-12-29T00:01:00Z".parse().map_err(|e:jiff::Error|e.to_string())?,
                        trigger:DiaryTrigger::Manual,visibility:VisibilityScope::ExplicitlyGranted(vec![reader.clone()]),
                        body:"synthetic concurrent append".into() }).map_err(|e|e.to_string())?;
                }
                Ok(())
            }
        }))?);
        assert_eq!(calls.load(Ordering::SeqCst),0);
        let launcher=launcher.with_local_diary_observer(LocalDiaryPolicy {
            scope,product:observer.product(),agent,date:"2026-12-29".into(),reader,
            limits:observer.limits(),requirement:DiaryObservationRequirement::Required,
        },observer)?;
        assert!(launcher.launch(DreamTrigger::Schedule).await.is_err());
        let outcome=launcher.launch(DreamTrigger::Manual).await?;
        assert_eq!(calls.load(Ordering::SeqCst),1);
        let row=jobs.get(&harw_types::WorkId::from_str(&outcome.work_id))?;
        assert_eq!(row.job.state,harw_job_runtime::JobState::Completed);
        assert!(row.input["local_observation"].is_string());
        assert!(!serde_json::to_string(&row.input)?.contains("SYNTHETIC_DIARY_INTERNAL_ONLY"));
        change.store(true,Ordering::Release);
        assert!(launcher.launch(DreamTrigger::Manual).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst),2);
        launcher.revoke_local_diary_observer();
        assert!(launcher.launch(DreamTrigger::Manual).await.is_err());
        assert_eq!(calls.load(Ordering::SeqCst),2);
        Ok(())
    }

    #[cfg(all(unix,feature="native-local-workbench-density"))]
    #[test]
    fn workbench_link_and_observer_construction_do_not_dispatch()->Result<(),Box<dyn std::error::Error>> {
        let purpose=Purpose::LocalWorkbenchDensityEncoding;
        let mut bytes=b"HWWBEN01".to_vec();bytes.resize(1192,0);
        let weights:&'static [u8]=Box::leak(bytes.into_boxed_slice());
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.workbench-density@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(SOURCE),
            weights:Weights { storage:Storage::Embedded,digest:ArtifactDigest::of(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:ArtifactDigest::of(b"workbench-owner"),
            partition:ArtifactDigest::of(b"workbench-partition"),plane:purpose.plane(),purpose,
            pack:pack.digest()?,review:Requirement::Required,command_budget:None,memory_budget:None,
            dream_feedback_budget:None,diary_density_budget:None,
            workbench_density_budget:Some(harw_agent_compiler::model_pack::advisory_pack::WorkbenchDensityBudgetSpec {
                slots:2,max_millis:350,max_rows:64,max_bytes_per_file:65536 }),goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest()?,target:"fixture-target",implementation:SOURCE,weights,storage:Storage::Embedded };
        let linked=link_local_workbench_density(build,&serde_json::to_vec(&ir)?,&serde_json::to_vec(&pack)?,
            ArtifactDigest::of(SOURCE))?;
        assert_eq!(linked.workbench_density_budget(),ir.workbench_density_budget);
        assert_eq!(linked.installed().kind,StrandKind::LocalWorkbenchDensityEncoding);
        assert_eq!(linked.factory().interface,workbench_density_cpu::WORKBENCH_DENSITY_INTERFACE_V1);
        let observer=workbench_density_owner::NativeWorkbenchDensityObserver::new(linked,
            std::sync::Arc::new(|_|panic!("construction cannot observe")))?;
        assert_eq!(observer.limits().slots,2);
        assert_eq!(observer.limits().max_millis,350);
        assert_eq!(observer.limits().max_rows,64);
        assert_eq!(observer.limits().max_bytes_per_file,65536);
        assert_eq!(observer.product().owner.to_string(),ir.owner.to_hex());
        let (foreign,foreign_ir,foreign_pack)=documents(Purpose::EvidenceMemory)?;
        assert_eq!(link_local_workbench_density(foreign,&foreign_ir,&foreign_pack,ArtifactDigest::of(SOURCE)).err(),
            Some(LinkError::Interface));
        Ok(())
    }

    #[test]
    fn tool_worker_requires_both_exact_junctions_from_same_checked_program()->Result<(),Box<dyn std::error::Error>> {
        use harw_agent_compiler::model_pack::{signal_graph::{GraphSchema,SignalGraph,Strand,Binding,
            Processing,Activation,Budget,BudgetPolicy,Timing},signal_planes::{PlaneProgram,ProgramSchema,
            InstalledPlane,InstalledJunction,Junction,Endpoint,ObservationPin,ProjectionPin}};
        let pin=|text:&str|ArtifactDigest::of(text.as_bytes());
        let purpose=Purpose::ToolSelection;
        let (build,ir,pack)=documents(purpose)?;
        let factory=AdviceFactory::<NeverTool> { interface:tool_selection::INTERFACE,
            implementation:ArtifactDigest::of(SOURCE),construct:|_|panic!("no load") };
        let linked=factory.link_tool_selection(build,&ir,&pack)?;
        let cognitive=linked.plane_graph();
        let other=|plane:Plane,kind:StrandKind,label:&str|->Result<(PlaneGraph,Installed),Box<dyn std::error::Error>> {
            let strand=Strand { kind,requirement:Requirement::Required,activation:Activation::OnDemand,
                budget:BudgetPolicy::Fixed(Budget { max_events_per_cycle:1,max_millis_per_event:10 }),
                input_schema:pin(&format!("{label} input")),output_schema:pin(&format!("{label} output")),
                binding:Some(Binding { processing:Processing::Deterministic,implementation:pin(label) }),inputs:vec![] };
            let installed=Installed { kind,input_schema:strand.input_schema,output_schema:strand.output_schema,
                port_schema:strand.port_digest()?,binding:strand.binding.ok_or("fixture")? };
            Ok((PlaneGraph { plane,partition:pin(&format!("{label} partition")),
                graph:SignalGraph { schema:GraphSchema::V1,owner:pin(&format!("{label} owner")),strands:vec![strand] } },installed))
        };
        let (system,si)=other(Plane::InternalSystem,StrandKind::ToolDiscovery,"system")?;
        let (information,ii)=other(Plane::InternalInformation,StrandKind::Intent,"information")?;
        let junction=|source:&PlaneGraph,kind:JunctionKind| Junction {
            kind,timing:Timing::SameCycle,from:Endpoint { plane:source.plane,
                strand:source.graph.strands[0].kind,schema:source.graph.strands[0].output_schema },
            to:Endpoint { plane:Plane::Cognition,strand:StrandKind::ToolSelection,
                schema:linked.installed().input_schema },
            owner:pin("junction owner"),implementation:pin("transform"),policy:pin("policy"),
            budget:Budget { max_events_per_cycle:1,max_millis_per_event:10 },
        };
        let sj=junction(&system,JunctionKind::SystemObservation);
        let ij=junction(&information,JunctionKind::InformationProjection);
        let p=PlaneProgram { schema:ProgramSchema::V1,product:pin("product"),planes:vec![system,information,cognitive],
            junctions:vec![sj,ij] };
        let installed=[si,ii,linked.installed()];
        let planes=p.planes.iter().enumerate().map(|(index,plane)| Ok(InstalledPlane {
            plane:plane.plane,partition:plane.partition,owner:plane.graph.owner,
            graph:plane.graph.digest()?,inventory:&installed[index..index+1],
        })).collect::<Result<Vec<_>,harw_agent_compiler::model_pack::signal_graph::GraphError>>()?;
        let checked=p.check(p.product,p.digest()?,&planes,&[InstalledJunction { binding:sj },InstalledJunction { binding:ij }])?;
        let pins=ToolWorkPins { catalog:pin("catalog"),offers:pin("offered help"),item:pin("item"),
            source:pin("source text"),intent:pin("projected intent"),round_number:3 };
        let sys=ObservationPin { origin:Plane::InternalSystem,scope:pin("system scope"),record:pins.catalog,
            provenance:pin("system provenance"),payload:pin("system bytes"),epoch:8,endpoint:sj.from };
        let info=ObservationPin { origin:Plane::ExternalInformation,scope:pin("info scope"),record:pins.item,
            provenance:pin("external provenance"),payload:pins.source,epoch:8,endpoint:ij.from };
        let sp=ProjectionPin { source:sys,destination:sj.to,scope:pin("cognition scope"),payload:pins.offers,epoch:8 };
        let ip=ProjectionPin { source:info,destination:ij.to,scope:sp.scope,payload:pins.intent,epoch:8 };
        let sc=checked.correlate(sj,sys,sp)?;
        let ic=checked.correlate(ij,info,ip)?;
        let proofs=ToolWorkJunctions { program:checked.digest(),system:&sc,information:&ic,system_scope:sys.scope,
            information_scope:info.scope,cognitive_scope:sp.scope,cognitive_epoch:8,round_number:3 };
        assert!(proofs.verify(linked.owner_pin(),linked.installed(),pins));
        assert!(!proofs.verify(linked.owner_pin(),linked.installed(),ToolWorkPins { intent:pin("other intent"),..pins }));
        assert!(!proofs.verify(linked.owner_pin(),linked.installed(),ToolWorkPins { catalog:pin("other catalog"),..pins }));
        assert!(!(ToolWorkJunctions { program:pin("other program"),..proofs }).verify(linked.owner_pin(),linked.installed(),pins));
        let imported_sys=ObservationPin { origin:Plane::ExternalInformation,..sys };
        let wrong=checked.correlate(sj,imported_sys,ProjectionPin { source:imported_sys,..sp })?;
        let wrong=ToolWorkJunctions { system:&wrong,..proofs };
        assert!(!wrong.verify(linked.owner_pin(),linked.installed(),pins));
        Ok(())
    }

}
