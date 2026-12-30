//! Independently reviewed native advisory packs. The engine's two literal
//! evidence fields or bounded tool-selection request are distinct interfaces.
//! Product/plane/partition pins are not source admission or execution rights.
use super::{ArtifactDigest,DefinitionId,LinkError,Requirement,Storage,Version,Weights,
    MAX_MODEL_HOST_BYTES,MAX_MODEL_IR_BYTES,MAX_MODEL_PACK_BYTES,MAX_MODEL_WEIGHTS_BYTES,
    check_product_inputs,memory_context_pack::{decode,digest},
    signal_graph::{BoundProfile,HostBudgetKind,Installed,Processing,ProductStrand,StrandKind},
    signal_planes::{Plane,PlaneGraph}};
use serde::{Deserialize,Serialize};

#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(rename_all="kebab-case")]
pub enum Purpose { EvidenceMemory,EvidenceDream,EvidenceWork,ToolSelection,CommandEvidenceEncoding,LocalMemoryFeatureEncoding,LocalDreamFeedbackEncoding,LocalDiaryDensityEncoding,LocalWorkbenchDensityEncoding,LocalGoalHistoryEncoding,LocalPlanHistoryEncoding,LocalJobHistoryEncoding,CommandCognitionReview }
impl Purpose {
    /// Pin exactly the existing typed bridge interface; not a new codec.
    pub const fn interface(self)->&'static [u8] {
        match self {
            Self::EvidenceMemory=>b"harw/native/evidence-relation/memory/v1",
            Self::EvidenceDream=>b"harw/native/evidence-relation/dream/v1",
            Self::EvidenceWork=>b"harw/native/evidence-relation/work/v1",
            Self::ToolSelection=>b"harw/native/tool-selection/advice/v1",
            Self::CommandEvidenceEncoding=>b"harwness.command-evidence/v1:CommandEvidenceInput->CommandEvidenceEmbeddings;factory/v1:VerifiedPackage->CommandEvidenceCpu",
            Self::CommandCognitionReview=>b"harwness.command-cognition/v1:CommandEvidenceCognitionInput->CommandCognitionReviews;factory/v1:VerifiedPackage->CommandCognitionCpu",
            Self::LocalMemoryFeatureEncoding=>b"harwness.local-memory-features/v1:LocalMemoryFeatureInput->LocalMemoryEmbeddings;factory/v1:VerifiedPackage->LocalMemoryCpu",
            Self::LocalDreamFeedbackEncoding=>b"harwness.local-dream-feedback/v1:DreamFeedbackFeatures->DreamFeedbackEmbeddings;factory/v1:VerifiedPackage->DreamFeedbackCpu",
            Self::LocalDiaryDensityEncoding=>b"harwness.local-diary-density/v1:DiaryDensityInput->DiaryDensityEmbeddings;factory/v1:VerifiedPackage->DiaryDensityCpu",
            Self::LocalWorkbenchDensityEncoding=>b"harwness.local-workbench-density/v1:WorkbenchDensityInput->WorkbenchDensityEmbeddings;factory/v1:VerifiedPackage->WorkbenchDensityCpu",
            Self::LocalGoalHistoryEncoding=>b"harwness.local-goal-history/v1:GoalHistoryInput->GoalHistoryEmbeddings;factory/v1:VerifiedPackage->GoalHistoryCpu",
            Self::LocalPlanHistoryEncoding=>b"harwness.local-plan-history/v1:PlanHistoryInput->PlanHistoryEmbeddings;factory/v1:VerifiedPackage->PlanHistoryCpu",
            Self::LocalJobHistoryEncoding=>b"harwness.local-job-history/v1:JobHistoryInput->JobHistoryEmbeddings;factory/v1:VerifiedPackage->JobHistoryCpu",
        }
    }
    pub const fn plane(self)->Plane {
        match self {
            Self::EvidenceMemory|Self::EvidenceDream|Self::LocalMemoryFeatureEncoding|Self::LocalDreamFeedbackEncoding|Self::LocalDiaryDensityEncoding|Self::LocalWorkbenchDensityEncoding|Self::LocalGoalHistoryEncoding|Self::LocalPlanHistoryEncoding=>Plane::InternalInformation,
            Self::EvidenceWork|Self::CommandEvidenceEncoding|Self::LocalJobHistoryEncoding=>Plane::InternalSystem,
            Self::ToolSelection|Self::CommandCognitionReview=>Plane::Cognition,
        }
    }
    fn strand(self)->(StrandKind,HostBudgetKind,&'static [u8]) {
        match self {
            Self::EvidenceMemory=>(StrandKind::EvidenceMemoryReview,HostBudgetKind::EvidenceMemoryReviewV1,b"harwness.signal-graph/evidence-memory"),
            Self::EvidenceDream=>(StrandKind::EvidenceDreamReview,HostBudgetKind::EvidenceDreamReviewV1,b"harwness.signal-graph/evidence-dream"),
            Self::EvidenceWork=>(StrandKind::EvidenceWorkReview,HostBudgetKind::EvidenceWorkReviewV1,b"harwness.signal-graph/evidence-work"),
            Self::ToolSelection=>(StrandKind::ToolSelection,HostBudgetKind::ToolSelectionReviewV1,b"harwness.signal-graph/tool-selection"),
            Self::CommandEvidenceEncoding=>(StrandKind::CommandEvidenceEncoding,HostBudgetKind::CommandEvidenceEncodingV1,b"harwness.signal-graph/command-evidence"),
            Self::CommandCognitionReview=>(StrandKind::CommandCognitionReview,HostBudgetKind::CommandCognitionReviewV1,b"harwness.signal-graph/command-cognition"),
            Self::LocalMemoryFeatureEncoding=>(StrandKind::LocalMemoryFeatureEncoding,HostBudgetKind::LocalMemoryFeatureEncodingV1,b"harwness.signal-graph/local-memory-features"),
            Self::LocalDreamFeedbackEncoding=>(StrandKind::LocalDreamFeedbackEncoding,HostBudgetKind::LocalDreamFeedbackEncodingV1,b"harwness.signal-graph/local-dream-feedback"),
            Self::LocalDiaryDensityEncoding=>(StrandKind::LocalDiaryDensityEncoding,HostBudgetKind::LocalDiaryDensityEncodingV1,b"harwness.signal-graph/local-diary-density"),
            Self::LocalWorkbenchDensityEncoding=>(StrandKind::LocalWorkbenchDensityEncoding,HostBudgetKind::LocalWorkbenchDensityEncodingV1,b"harwness.signal-graph/local-workbench-density"),
            Self::LocalGoalHistoryEncoding=>(StrandKind::LocalGoalHistoryEncoding,HostBudgetKind::LocalGoalHistoryEncodingV1,b"harwness.signal-graph/local-goal-history"),
            Self::LocalPlanHistoryEncoding=>(StrandKind::LocalPlanHistoryEncoding,HostBudgetKind::LocalPlanHistoryEncodingV1,b"harwness.signal-graph/local-plan-history"),
            Self::LocalJobHistoryEncoding=>(StrandKind::LocalJobHistoryEncoding,HostBudgetKind::LocalJobHistoryEncodingV1,b"harwness.signal-graph/local-job-history"),
        }
    }
}
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
pub enum IrSchema {
    #[serde(rename="harwness.advisory-ir/v1")]
    V1,
}
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
pub enum PackSchema {
    #[serde(rename="harwness.advisory-pack/v1")]
    V1,
}
/// Reviewed maximum local CPU concurrency and elapsed wall budget.
/// Concrete runtime configuration may narrow, not enlarge these values.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandEvidenceBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
}
impl CommandEvidenceBudgetSpec {
    pub fn valid(self)->bool { (1..=256).contains(&self.slots) && self.max_millis!=0 }
}
fn present_command_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<CommandEvidenceBudgetSpec>,D::Error> {
    CommandEvidenceBudgetSpec::deserialize(d).map(Some)
}
/// A separate cognitive review budget. No reuse of an encoder reservation,
/// no command execution grant, and no ambient/zero/unbounded default.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandCognitionBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
}
impl CommandCognitionBudgetSpec {
    pub fn valid(self)->bool {
        (1..=32).contains(&self.slots) && (1..=60_000).contains(&self.max_millis)
            && (1..=512).contains(&self.max_rows)
    }
}
fn present_command_cognition_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<CommandCognitionBudgetSpec>,D::Error> {
    CommandCognitionBudgetSpec::deserialize(d).map(Some)
}
/// Independent reviewed budget for anonymous local Memory encoding, not
/// a Memory read grant, evidence-review budget or Dream admission.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MemoryFeatureBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
}
impl MemoryFeatureBudgetSpec {
    pub fn valid(self)->bool { (1..=256).contains(&self.slots) && self.max_millis!=0 }
}
fn present_memory_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<MemoryFeatureBudgetSpec>,D::Error> {
    MemoryFeatureBudgetSpec::deserialize(d).map(Some)
}
/// Independent reviewed Dream CPU budget and represented cohort ceiling.
/// The actual admitted Dream owner can only narrow these values.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DreamFeedbackBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
}
impl DreamFeedbackBudgetSpec {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0 && (1..=256).contains(&self.max_rows)
    }
}
fn present_dream_feedback_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<DreamFeedbackBudgetSpec>,D::Error> {
    DreamFeedbackBudgetSpec::deserialize(d).map(Some)
}
/// Independent reviewed resource ceilings for the exact local Diary day.
/// This neither grants the Diary role nor admits a Dream job. The byte limit
/// uses a portable bounded integer in the compiled contract.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiaryDensityBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
    pub max_bytes_per_file:u32,
}
impl DiaryDensityBudgetSpec {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=256).contains(&self.max_rows)
            && (1..=1_048_576).contains(&self.max_bytes_per_file)
    }
}
fn present_diary_density_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<DiaryDensityBudgetSpec>,D::Error> {
    DiaryDensityBudgetSpec::deserialize(d).map(Some)
}
/// Independent reviewed resource ceilings for the exact original-session Workbench source.
/// This neither grants self-only source access nor admits a live session. The byte limit
/// uses a portable bounded integer in the compiled contract.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkbenchDensityBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
    pub max_rows:u16,
    pub max_bytes_per_file:u32,
}
impl WorkbenchDensityBudgetSpec {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=256).contains(&self.max_rows)
            && (1..=1_048_576).contains(&self.max_bytes_per_file)
    }
}
fn present_workbench_density_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<WorkbenchDensityBudgetSpec>,D::Error> {
    WorkbenchDensityBudgetSpec::deserialize(d).map(Some)
}
/// Reviewed Goal history CPU and source ceilings. No source authorization.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GoalHistoryBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
    pub max_events:u16,
    pub max_entries:u16,
    pub max_bytes:u32,
}
impl GoalHistoryBudgetSpec {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=512).contains(&self.max_events)
            && (1..=2_048).contains(&self.max_entries)
            && (1..=67_108_864).contains(&self.max_bytes)
    }
}
fn present_goal_history_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<GoalHistoryBudgetSpec>,D::Error> {
    GoalHistoryBudgetSpec::deserialize(d).map(Some)
}
/// Reviewed Plan history CPU and source ceilings. No source authorization.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlanHistoryBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
    pub max_events:u16,
    pub max_entries:u16,
    pub max_bytes:u32,
}
impl PlanHistoryBudgetSpec {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=512).contains(&self.max_events)
            && (1..=2_048).contains(&self.max_entries)
            && (1..=67_108_864).contains(&self.max_bytes)
    }
}
fn present_plan_history_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<PlanHistoryBudgetSpec>,D::Error> {
    PlanHistoryBudgetSpec::deserialize(d).map(Some)
}
/// Reviewed Job history CPU and source ceilings. No source authorization.
#[derive(Debug,Clone,Copy,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JobHistoryBudgetSpec {
    pub slots:u16,
    pub max_millis:u32,
    pub max_slots:u16,
    pub max_record_bytes:u32,
    pub max_attempt_bytes:u32,
    pub max_total_bytes:u32,
    pub max_transitions_per_attempt:u8,
}
impl JobHistoryBudgetSpec {
    pub fn valid(self)->bool {
        (1..=256).contains(&self.slots) && self.max_millis!=0
            && (1..=512).contains(&self.max_slots)
            && (1..=1_048_576).contains(&self.max_record_bytes)
            && (1..=1_048_576).contains(&self.max_attempt_bytes)
            && (1..=67_108_864).contains(&self.max_total_bytes)
            && (1..=32).contains(&self.max_transitions_per_attempt)
    }
}
fn present_job_history_budget<'de,D:serde::Deserializer<'de>>(d:D)->Result<Option<JobHistoryBudgetSpec>,D::Error> {
    JobHistoryBudgetSpec::deserialize(d).map(Some)
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdviceIr {
    pub schema:IrSchema,pub owner:ArtifactDigest,pub partition:ArtifactDigest,
    pub plane:Plane,pub purpose:Purpose,pub pack:ArtifactDigest,pub review:Requirement,
    /// Omitted for every original advisory ABI; their canonical bytes are unchanged.
    #[serde(default,deserialize_with="present_command_budget",skip_serializing_if="Option::is_none")]
    pub command_budget:Option<CommandEvidenceBudgetSpec>,
    #[serde(default,deserialize_with="present_command_cognition_budget",skip_serializing_if="Option::is_none")]
    pub command_cognition_budget:Option<CommandCognitionBudgetSpec>,
    #[serde(default,deserialize_with="present_memory_budget",skip_serializing_if="Option::is_none")]
    pub memory_budget:Option<MemoryFeatureBudgetSpec>,
    #[serde(default,deserialize_with="present_dream_feedback_budget",skip_serializing_if="Option::is_none")]
    pub dream_feedback_budget:Option<DreamFeedbackBudgetSpec>,
    #[serde(default,deserialize_with="present_diary_density_budget",skip_serializing_if="Option::is_none")]
    pub diary_density_budget:Option<DiaryDensityBudgetSpec>,
    #[serde(default,deserialize_with="present_workbench_density_budget",skip_serializing_if="Option::is_none")]
    pub workbench_density_budget:Option<WorkbenchDensityBudgetSpec>,
    #[serde(default,deserialize_with="present_goal_history_budget",skip_serializing_if="Option::is_none")]
    pub goal_history_budget:Option<GoalHistoryBudgetSpec>,
    #[serde(default,deserialize_with="present_plan_history_budget",skip_serializing_if="Option::is_none")]
    pub plan_history_budget:Option<PlanHistoryBudgetSpec>,
    #[serde(default,deserialize_with="present_job_history_budget",skip_serializing_if="Option::is_none")]
    pub job_history_budget:Option<JobHistoryBudgetSpec>,
}
#[derive(Debug,Clone,PartialEq,Eq,Serialize,Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvicePack {
    pub schema:PackSchema,pub purpose:Purpose,pub product:DefinitionId,pub version:Version,
    pub target:String,pub interface:ArtifactDigest,pub implementation:ArtifactDigest,pub weights:Weights,
}
impl AdviceIr { pub fn digest(&self)->Result<ArtifactDigest,LinkError> { digest(self,LinkError::Contract) } }
impl AdvicePack { pub fn digest(&self)->Result<ArtifactDigest,LinkError> { digest(self,LinkError::Manifest) } }

/// The compile/release owner independently selects these fields. Plane and
/// partition are not inferred from a model name or from identical weights.
pub struct AdviceBuild<'a> {
    pub purpose:Purpose,pub plane:Plane,pub owner:ArtifactDigest,pub partition:ArtifactDigest,
    pub release:ArtifactDigest,pub target:&'a str,pub implementation:&'a [u8],pub weights:&'a [u8],pub storage:Storage,
}
pub struct CheckedAdvice<'a> {
    contract:AdviceIr,release:ArtifactDigest,pack:AdvicePack,weights:&'a [u8],
    installed:Installed,signal_profile:BoundProfile,
}
impl<'a> CheckedAdvice<'a> {
    pub fn purpose(&self)->Purpose { self.contract.purpose }
    pub fn plane(&self)->Plane { self.contract.plane }
    pub fn owner(&self)->ArtifactDigest { self.contract.owner }
    pub fn partition(&self)->ArtifactDigest { self.contract.partition }
    pub fn release(&self)->ArtifactDigest { self.release }
    pub fn command_budget(&self)->Option<CommandEvidenceBudgetSpec> { self.contract.command_budget }
    pub fn command_cognition_budget(&self)->Option<CommandCognitionBudgetSpec> { self.contract.command_cognition_budget }
    pub fn memory_budget(&self)->Option<MemoryFeatureBudgetSpec> { self.contract.memory_budget }
    pub fn dream_feedback_budget(&self)->Option<DreamFeedbackBudgetSpec> { self.contract.dream_feedback_budget }
    pub fn diary_density_budget(&self)->Option<DiaryDensityBudgetSpec> { self.contract.diary_density_budget }
    pub fn workbench_density_budget(&self)->Option<WorkbenchDensityBudgetSpec> { self.contract.workbench_density_budget }
    pub fn goal_history_budget(&self)->Option<GoalHistoryBudgetSpec> { self.contract.goal_history_budget }
    pub fn plan_history_budget(&self)->Option<PlanHistoryBudgetSpec> { self.contract.plan_history_budget }
    pub fn job_history_budget(&self)->Option<JobHistoryBudgetSpec> { self.contract.job_history_budget }
    pub fn pack(&self)->&AdvicePack { &self.pack }
    pub fn weights(&self)->&'a [u8] { self.weights }
    pub fn signal_profile(&self)->&BoundProfile { &self.signal_profile }
    /// Compiler inventory obtained from the checked exact package; it does
    /// not install a runtime or authenticate a caller.
    pub fn installed(&self)->Installed { self.installed }
    pub fn plane_graph(&self)->PlaneGraph {
        PlaneGraph { plane:self.plane(),partition:self.partition(),graph:self.signal_profile.graph().clone() }
    }
}

pub fn assemble_advice<'a>(build:AdviceBuild<'a>,ir:&[u8],manifest:&[u8])->Result<CheckedAdvice<'a>,LinkError> {
    if ir.len()>MAX_MODEL_IR_BYTES { return Err(LinkError::Contract); }
    if manifest.len()>MAX_MODEL_PACK_BYTES { return Err(LinkError::Manifest); }
    let contract:AdviceIr=decode(ir).ok_or(LinkError::Contract)?;
    if contract.digest()?!=build.release || contract.owner!=build.owner || contract.partition!=build.partition
        || build.owner.as_bytes()==&[0;32] || build.partition.as_bytes()==&[0;32]
        || contract.plane!=build.plane || contract.purpose!=build.purpose
        || build.purpose.plane()!=build.plane || contract.review==Requirement::Forbidden {
        return Err(LinkError::Contract);
    }
    // No purpose may inherit or borrow another strand's budget.
    let budget_count=[
        contract.command_budget.is_some(),
        contract.command_cognition_budget.is_some(),
        contract.memory_budget.is_some(),
        contract.dream_feedback_budget.is_some(),
        contract.diary_density_budget.is_some(),
        contract.workbench_density_budget.is_some(),
        contract.goal_history_budget.is_some(),
        contract.plan_history_budget.is_some(),
        contract.job_history_budget.is_some(),
    ].into_iter().filter(|present|*present).count();
    let budget_valid=match contract.purpose {
        Purpose::CommandEvidenceEncoding=>budget_count==1 && contract.command_budget.is_some_and(|budget|budget.valid()),
        Purpose::CommandCognitionReview=>budget_count==1 && contract.command_cognition_budget.is_some_and(|budget|budget.valid()),
        Purpose::LocalMemoryFeatureEncoding=>budget_count==1 && contract.memory_budget.is_some_and(|budget|budget.valid()),
        Purpose::LocalDreamFeedbackEncoding=>budget_count==1 && contract.dream_feedback_budget.is_some_and(|budget|budget.valid()),
        Purpose::LocalDiaryDensityEncoding=>budget_count==1 && contract.diary_density_budget.is_some_and(|budget|budget.valid()),
        Purpose::LocalWorkbenchDensityEncoding=>budget_count==1 && contract.workbench_density_budget.is_some_and(|budget|budget.valid()),
        Purpose::LocalGoalHistoryEncoding=>budget_count==1 && contract.goal_history_budget.is_some_and(|budget|budget.valid()),
        Purpose::LocalPlanHistoryEncoding=>budget_count==1 && contract.plan_history_budget.is_some_and(|budget|budget.valid()),
        Purpose::LocalJobHistoryEncoding=>budget_count==1 && contract.job_history_budget.is_some_and(|budget|budget.valid()),
        Purpose::EvidenceMemory|Purpose::EvidenceDream|Purpose::EvidenceWork|Purpose::ToolSelection=>budget_count==0,
    };
    if !budget_valid { return Err(LinkError::Contract); }
    let pack:AdvicePack=decode(manifest).ok_or(LinkError::Manifest)?;
    if pack.digest()?!=contract.pack { return Err(LinkError::Manifest); }
    if pack.purpose!=build.purpose || pack.interface!=ArtifactDigest::of(build.purpose.interface()) {
        return Err(LinkError::Interface);
    }
    if build.implementation.is_empty() || build.implementation.len()>MAX_MODEL_HOST_BYTES
        || std::str::from_utf8(build.implementation).is_err()
        || build.implementation.iter().all(u8::is_ascii_whitespace)
        || build.implementation.contains(&0) || pack.implementation!=ArtifactDigest::of(build.implementation) {
        return Err(LinkError::Implementation);
    }
    if build.weights.len()>MAX_MODEL_WEIGHTS_BYTES { return Err(LinkError::Weights); }
    check_product_inputs(&pack.product,&pack.version,&pack.target,build.target,
        Some(pack.weights),Some((build.storage,build.weights)))?;
    // The independently pinned bytes must also be a valid CPU layout.
    // Generic evidence/tool packages retain their original format rules.
    if build.purpose==Purpose::CommandEvidenceEncoding
        && !valid_command_evidence_weights(build.weights) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::CommandCognitionReview && !valid_history_weights(build.weights,b"HWCCOG01",2816) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::LocalMemoryFeatureEncoding
        && !valid_local_memory_weights(build.weights) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::LocalDreamFeedbackEncoding && !valid_dream_feedback_weights(build.weights) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::LocalDiaryDensityEncoding && !valid_diary_density_weights(build.weights) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::LocalWorkbenchDensityEncoding && !valid_workbench_density_weights(build.weights) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::LocalGoalHistoryEncoding && !valid_history_weights(build.weights,b"HWGOAL01",3176) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::LocalPlanHistoryEncoding && !valid_history_weights(build.weights,b"HWPLAN01",5832) {
        return Err(LinkError::Weights);
    }
    if build.purpose==Purpose::LocalJobHistoryEncoding && !valid_history_weights(build.weights,b"HWJOBH01",4392) {
        return Err(LinkError::Weights);
    }
    let (kind,budget,domain)=build.purpose.strand();
    let installed=Installed::single_abi(kind,domain,build.purpose.interface(),pack.digest()?,Processing::Unspecified);
    let signal_profile=BoundProfile::from_product(build.owner,&[ProductStrand {
        installed,requirement:contract.review,budget_owner:budget,
    }]).map_err(|_|LinkError::Contract)?;
    Ok(CheckedAdvice { contract,release:build.release,pack,weights:build.weights,installed,signal_profile })
}

// This format check is deliberately independent of the runtime crate. The
// native factory validates the same layout again before constructing itself.
fn valid_command_evidence_weights(weights:&[u8])->bool {
    weights.len()==1576 && weights.starts_with(b"HWCEV001")
        && weights[8..].chunks_exact(4).all(|chunk| {
            let Ok(raw)=<[u8;4]>::try_from(chunk) else { return false; };
            let value=f32::from_le_bytes(raw);
            value.is_finite() && value.abs()<=10_000.0
        })
}


// Independent compiler check; the concrete native factory checks again.
fn valid_local_memory_weights(weights:&[u8])->bool {
    weights.len()==1608 && weights.starts_with(b"HWMEM001")
        && weights[8..].chunks_exact(4).all(|chunk| {
            let Ok(raw)=<[u8;4]>::try_from(chunk) else { return false; };
            let value=f32::from_le_bytes(raw);
            value.is_finite() && value.abs()<=10_000.0
        })
}

// Independent package format check; the native factory validates again.
fn valid_dream_feedback_weights(weights:&[u8])->bool {
    weights.len()==2984 && weights.starts_with(b"HWDREAM1")
        && weights[8..].chunks_exact(4).all(|chunk| {
            let Ok(raw)=<[u8;4]>::try_from(chunk) else { return false; };
            let value=f32::from_le_bytes(raw);
            value.is_finite() && value.abs()<=10_000.0
        })
}

// Independent compiler check; the native factory validates again.
fn valid_diary_density_weights(weights:&[u8])->bool {
    weights.len()==1736 && weights.starts_with(b"HWDARY01")
        && weights[8..].chunks_exact(4).all(|chunk| {
            let Ok(raw)=<[u8;4]>::try_from(chunk) else { return false; };
            let value=f32::from_le_bytes(raw);
            value.is_finite() && value.abs()<=10_000.0
        })
}

// Independent compiler check; the native factory validates again.
fn valid_workbench_density_weights(weights:&[u8])->bool {
    weights.len()==1192 && weights.starts_with(b"HWWBEN01")
        && weights[8..].chunks_exact(4).all(|chunk| {
            let Ok(raw)=<[u8;4]>::try_from(chunk) else { return false; };
            let value=f32::from_le_bytes(raw);
            value.is_finite() && value.abs()<=10_000.0
        })
}

// Independent host-independent layout check. Each CPU factory checks its own ABI again.
fn valid_history_weights(weights:&[u8],magic:&[u8;8],size:usize)->bool {
    weights.len()==size && weights.starts_with(magic)
        && weights[8..].chunks_exact(4).all(|chunk| {
            let Ok(raw)=<[u8;4]>::try_from(chunk) else { return false; };
            let value=f32::from_le_bytes(raw);
            value.is_finite() && value.abs()<=10_000.0
        })
}
