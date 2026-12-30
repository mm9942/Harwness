//! Checked SystemObservation projection between two independently linked
//! products. The bare command encoder egress is not the paired cognitive
//! ingress: a reviewed owner must join the exact source/readback with the
//! original embedding. This checks topology and pins, not a live transfer.
use super::{ArtifactDigest, MAX_MODEL_HOST_BYTES, canonical_json,
    advisory_pack::{CheckedAdvice, Purpose},
    signal_graph::{Budget, StrandKind, Timing},
    signal_planes::{CheckedProgram, Endpoint, InstalledJunction, InstalledPlane, Junction,
        JunctionCandidate, JunctionKind, ObservationPin, Plane, PlaneProgram, ProgramError,
        ProgramSchema, ProjectionPin}};
use serde::{Deserialize, Serialize};

pub const COMMAND_EVIDENCE_PAIRING_INTERFACE_V1: &[u8] =
    b"harwness.command-pairing/v1:CommandEvidenceInput+CommandEvidenceEmbeddings+RecheckedProjection->CommandEvidenceCognitionInput";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PairingSchema {
    #[serde(rename="harwness.command-cognition-junction/v1")]
    V1,
}

/// An independently reviewed, separately pinned composition contract.
/// Ingress/egress require different exact endpoint digests. The policy
/// commits the paired readback semantics, source scope and no authority
/// crossing; the supplied source and policy bytes are checked separately.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommandCognitionJunctionSpec {
    pub schema: PairingSchema,
    pub product: ArtifactDigest,
    pub owner: ArtifactDigest,
    pub encoder_release: ArtifactDigest,
    pub cognition_release: ArtifactDigest,
    pub encoder_egress: ArtifactDigest,
    pub cognition_ingress: ArtifactDigest,
    pub pairing_interface: ArtifactDigest,
    pub pairing_implementation: ArtifactDigest,
    pub review_policy: ArtifactDigest,
    pub max_rows: u16,
    pub budget: Budget,
}

pub struct CheckedCommandCognitionJunction {
    spec: CommandCognitionJunctionSpec,
    spec_digest: ArtifactDigest,
    program: CheckedProgram,
    junction: Junction,
}
impl CheckedCommandCognitionJunction {
    pub fn spec(&self)->&CommandCognitionJunctionSpec { &self.spec }
    pub fn spec_digest(&self)->ArtifactDigest { self.spec_digest }
    pub fn program(&self)->&CheckedProgram { &self.program }
    pub fn junction(&self)->Junction { self.junction }

    /// The projection stays within the exact originating claim scope and
    /// cycle. This does not establish source identity, actual payload bytes,
    /// live lease, permissions or that the paired input was correctly made.
    /// The host must independently verify those against its real owner.
    pub fn correlate(&self, source:ObservationPin, projection:ProjectionPin)
        ->Result<JunctionCandidate,ProgramError>
    {
        if source.origin!=Plane::InternalSystem || source.scope!=projection.scope {
            return Err(ProgramError::Projection);
        }
        self.program.correlate(self.junction, source, projection)
    }
}

fn nonzero(pin:ArtifactDigest)->bool { pin.as_bytes()!=&[0;32] }

impl CommandCognitionJunctionSpec {
    pub fn digest(&self)->Result<ArtifactDigest,ProgramError>{
        let value=serde_json::to_value(self).map_err(|_|ProgramError::Pin)?;
        Ok(ArtifactDigest::of(&canonical_json(&value)))
    }

    /// Generate a candidate for independent selection. No signed release
    /// or installed program is inferred by calling this function.
    pub fn candidate(&self,encoder:&CheckedAdvice<'_>,cognition:&CheckedAdvice<'_>)
        ->Result<PlaneProgram,ProgramError>
    {
        if [self.product,self.owner,self.encoder_release,self.cognition_release,self.encoder_egress,
            self.cognition_ingress,self.pairing_interface,self.pairing_implementation,self.review_policy]
            .iter().any(|pin|!nonzero(*pin)) ||
            encoder.purpose()!=Purpose::CommandEvidenceEncoding || encoder.plane()!=Plane::InternalSystem
            || cognition.purpose()!=Purpose::CommandCognitionReview || cognition.plane()!=Plane::Cognition
            || encoder.release()!=self.encoder_release || cognition.release()!=self.cognition_release
            || self.encoder_release==self.cognition_release
            || encoder.owner()==cognition.owner() || encoder.partition()==cognition.partition(){
            return Err(ProgramError::Partition);
        }
        let source=encoder.installed();
        let target=cognition.installed();
        if source.kind!=StrandKind::CommandEvidenceEncoding || target.kind!=StrandKind::CommandCognitionReview
            || source.output_schema!=self.encoder_egress || target.input_schema!=self.cognition_ingress
            || self.encoder_egress==self.cognition_ingress
            || self.pairing_interface!=ArtifactDigest::of(COMMAND_EVIDENCE_PAIRING_INTERFACE_V1){
            return Err(ProgramError::Endpoint);
        }
        let ceiling=cognition.command_cognition_budget().ok_or(ProgramError::Junction)?;
        if encoder.command_budget().is_none() || !(1..=ceiling.max_rows).contains(&self.max_rows)
            || self.budget.max_events_per_cycle!=1 || !(1..=60_000).contains(&self.budget.max_millis_per_event){
            return Err(ProgramError::Junction);
        }
        let junction=Junction{
            kind:JunctionKind::SystemObservation,timing:Timing::SameCycle,
            from:Endpoint{plane:Plane::InternalSystem,strand:source.kind,schema:self.encoder_egress},
            to:Endpoint{plane:Plane::Cognition,strand:target.kind,schema:self.cognition_ingress},
            owner:self.owner,implementation:self.pairing_implementation,
            // The complete selected contract binds the policy bytes,
            // endpoint schemas, exact releases and independent budget.
            policy:self.digest()?,budget:self.budget,
        };
        Ok(PlaneProgram{schema:ProgramSchema::V1,product:self.product,
            planes:vec![encoder.plane_graph(),cognition.plane_graph()],junctions:vec![junction]})
    }

    /// Both independent selection pins must match. The implementation and
    /// review policy are actual reviewed bytes, never a free string provided
    /// by an agent. The existing generic graph checker independently checks
    /// the exact compiled product graphs and directional junction.
    pub fn check(&self,encoder:&CheckedAdvice<'_>,cognition:&CheckedAdvice<'_>,
        expected_spec:ArtifactDigest,expected_program:ArtifactDigest,
        pairing_source:&[u8],review_policy:&[u8])
        ->Result<CheckedCommandCognitionJunction,ProgramError>
    {
        if self.digest()?!=expected_spec || !nonzero(expected_spec)
            || pairing_source.is_empty() || pairing_source.len()>MAX_MODEL_HOST_BYTES
            || review_policy.is_empty() || review_policy.len()>MAX_MODEL_HOST_BYTES
            || ArtifactDigest::of(pairing_source)!=self.pairing_implementation
            || ArtifactDigest::of(review_policy)!=self.review_policy{
            return Err(ProgramError::Pin);
        }
        let candidate=self.candidate(encoder,cognition)?;
        let junction=candidate.junctions[0];
        let source=[encoder.installed()];
        let target=[cognition.installed()];
        let program=candidate.check(self.product,expected_program,&[
            InstalledPlane{plane:Plane::InternalSystem,partition:encoder.partition(),owner:encoder.owner(),
                graph:encoder.signal_profile().checked().digest(),inventory:&source},
            InstalledPlane{plane:Plane::Cognition,partition:cognition.partition(),owner:cognition.owner(),
                graph:cognition.signal_profile().checked().digest(),inventory:&target},
        ],&[InstalledJunction{binding:junction}])?;
        Ok(CheckedCommandCognitionJunction{spec:self.clone(),spec_digest:expected_spec,program,junction})
    }
}

#[cfg(test)]
mod tests{
    use super::*;
    use super::super::{Requirement,Storage,Weights,advisory_pack::{
        assemble_advice,AdviceBuild,AdviceIr,AdvicePack,CommandCognitionBudgetSpec,
        CommandEvidenceBudgetSpec,IrSchema,PackSchema,
    }};
    fn pin(bytes:&[u8])->ArtifactDigest { ArtifactDigest::of(bytes) }
    fn product<'a>(purpose:Purpose,owner:ArtifactDigest,partition:ArtifactDigest,weights:&'a [u8])
        ->Result<CheckedAdvice<'a>,Box<dyn std::error::Error>>
    {
        let source=b"synthetic reviewed product";
        let pack=AdvicePack{schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.pairing@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights{storage:Storage::Embedded,digest:pin(weights)}};
        let ir=AdviceIr{schema:IrSchema::V1,owner,partition,plane:purpose.plane(),purpose,
            pack:pack.digest()?,review:Requirement::Required,
            command_budget:(purpose==Purpose::CommandEvidenceEncoding).then_some(CommandEvidenceBudgetSpec{slots:2,max_millis:500}),
            command_cognition_budget:(purpose==Purpose::CommandCognitionReview).then_some(CommandCognitionBudgetSpec{slots:1,max_millis:250,max_rows:32}),
            memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,
            workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None};
        let build=AdviceBuild{purpose,plane:ir.plane,owner,partition,release:ir.digest()?,
            target:"fixture-target",implementation:source,weights,storage:Storage::Embedded};
        Ok(assemble_advice(build,&serde_json::to_vec(&ir)?,&serde_json::to_vec(&pack)?)?)
    }

    #[test]
    fn exact_paired_projection_is_not_the_encoder_output()->Result<(),Box<dyn std::error::Error>>{
        let mut encoder_bytes=b"HWCEV001".to_vec();encoder_bytes.extend([0u8;392*4]);
        let mut cognition_bytes=b"HWCCOG01".to_vec();cognition_bytes.extend([0u8;702*4]);
        let encoder=product(Purpose::CommandEvidenceEncoding,pin(b"system owner"),pin(b"system partition"),&encoder_bytes)?;
        let cognition=product(Purpose::CommandCognitionReview,pin(b"cognitive owner"),pin(b"cognitive partition"),&cognition_bytes)?;
        let spec=CommandCognitionJunctionSpec{schema:PairingSchema::V1,product:pin(b"composed model"),
            owner:pin(b"pairing owner"),encoder_release:encoder.release(),cognition_release:cognition.release(),
            encoder_egress:encoder.installed().output_schema,cognition_ingress:cognition.installed().input_schema,
            pairing_interface:pin(COMMAND_EVIDENCE_PAIRING_INTERFACE_V1),pairing_implementation:pin(b"fixture pairing"),
            review_policy:pin(b"fixture review policy"),max_rows:16,budget:Budget{max_events_per_cycle:1,max_millis_per_event:60}};
        let program=spec.candidate(&encoder,&cognition)?;
        let spec_pin=spec.digest()?;
        let program_pin=program.digest()?;
        let checked=spec.check(&encoder,&cognition,spec_pin,program_pin,b"fixture pairing",b"fixture review policy")?;
        assert_ne!(checked.junction().from.schema,checked.junction().to.schema);
        assert_eq!(checked.junction().kind,JunctionKind::SystemObservation);
        assert_eq!(checked.program().order(),&[(Plane::InternalSystem,StrandKind::CommandEvidenceEncoding),
            (Plane::Cognition,StrandKind::CommandCognitionReview)]);
        let source=ObservationPin{origin:Plane::InternalSystem,scope:pin(b"claim scope"),
            record:pin(b"record"),provenance:pin(b"readback"),payload:pin(b"bare embeddings"),epoch:2,endpoint:checked.junction().from};
        let projection=ProjectionPin{source,destination:checked.junction().to,scope:source.scope,
            payload:pin(b"paired facts and vectors"),epoch:2};
        assert!(checked.correlate(source,projection).is_ok());
        assert!(matches!(checked.correlate(source,ProjectionPin{scope:pin(b"foreign scope"),..projection}),Err(ProgramError::Projection)));
        assert!(matches!(checked.correlate(source,ProjectionPin{destination:source.endpoint,..projection}),Err(ProgramError::Projection)));
        assert!(matches!(checked.correlate(source,ProjectionPin{epoch:3,..projection}),Err(ProgramError::Projection)));
        let wrong=CommandCognitionJunctionSpec{cognition_ingress:spec.encoder_egress,..spec.clone()};
        assert!(matches!(wrong.candidate(&encoder,&cognition),Err(ProgramError::Endpoint)));
        let wrong=CommandCognitionJunctionSpec{max_rows:33,..spec.clone()};
        assert!(matches!(wrong.candidate(&encoder,&cognition),Err(ProgramError::Junction)));
        assert!(spec.candidate(&cognition,&encoder).is_err());
        assert!(spec.check(&encoder,&cognition,spec_pin,program_pin,b"foreign pairing",b"fixture review policy").is_err());
        assert!(spec.check(&encoder,&cognition,spec_pin,pin(b"foreign program"),b"fixture pairing",b"fixture review policy").is_err());
        let same_partition=product(Purpose::CommandCognitionReview,pin(b"cognitive owner"),encoder.partition(),&cognition_bytes)?;
        let same=CommandCognitionJunctionSpec{cognition_release:same_partition.release(),..spec.clone()};
        assert!(matches!(same.candidate(&encoder,&same_partition),Err(ProgramError::Partition)));
        Ok(())
    }
}
