//! Typed link for evidence-review and tool-suggestion packages. No factory
//! construction, model evaluation, source access, dispatch, or authority.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{LinkError,
    advisory_pack::{AdviceBuild,CheckedAdvice,Purpose,assemble_advice},
    signal_graph::{BoundProfile,Installed},signal_planes::PlaneGraph};
use harw_core::turn_loop::capabilities::tool_suggestion::Choice;
use harw_native_model::{Engine,Error,PackagePin,VerifiedPackage};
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
            Purpose::ToolSelection=>return Err(LinkError::Interface),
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
impl<E:Engine> LinkedAdvice<E> {
    pub fn purpose(&self)->Purpose { self.checked.purpose() }
    pub fn owner(&self)->ArtifactDigest { self.checked.owner() }
    pub fn partition(&self)->ArtifactDigest { self.checked.partition() }
    pub fn release(&self)->ArtifactDigest { self.checked.release() }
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

impl<E:Engine<Request=tool_selection::Request,Response=Choice>> LinkedAdvice<E> {
    /// Called by the admitted owner on its separate local worker, never the
    /// interactive turn loop. The Work ticket remains owned through cold
    /// load, inference and actual engine destruction. A deadline alone does
    /// not release its slot. Cooperative/native computation may still drain.
    /// No ToolCall, effect grant, lease or user-context access is introduced.
    pub fn run_tool_work(&self,work:harw_core::turn_loop::capabilities::tool_suggestion::port::Work,
        actual:AdviceOwnerPin,
        mut current:impl FnMut(&AdviceOwnerPin,&harw_core::turn_loop::capabilities::tool_suggestion::port::Work)->bool,
    )->Result<harw_core::turn_loop::capabilities::tool_suggestion::port::Completed,tool_selection::Refusal> {
        use tool_selection::Refusal;
        let binding=self.owner_pin();
        if self.purpose()!=Purpose::ToolSelection || actual!=binding || !work.is_live()
            || !current(&binding,&work) { return Err(Refusal::Denied); }
        let model=harw_native_model::NativeModel::default();
        model.start(self.pin,self.factory.interface,self.weights(),work.round().catalog_revision(),self.factory.construct)
            .map_err(Refusal::Model)?;
        let result=tool_selection::infer_work(&model,self.pin,&work,||current(&binding,&work));
        let stopped=model.stop().map_err(Refusal::Model);
        // This is the sole model instance. The worker does not acknowledge
        // cleanup until after dropping it, even on an inference error.
        drop(model);
        stopped?;
        let choice=result?;
        if !current(&binding,&work) { return Err(Refusal::Stale); }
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
            pack:pack.digest()?,review:Requirement::Required };
        let build=AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest()?,target:"fixture-target",implementation:SOURCE,weights:WEIGHTS,storage:Storage::Embedded };
        Ok((build,serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?))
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
}
