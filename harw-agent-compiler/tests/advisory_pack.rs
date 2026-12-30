//! Synthetic product bytes only; no model engine or data owner.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{advisory_pack::*,signal_graph::StrandKind,signal_planes::Plane,
    LinkError,Requirement,Storage,Weights};

fn pin(v:&[u8])->ArtifactDigest { ArtifactDigest::of(v) }

#[test]
fn separate_purposes_pin_their_actual_plane_interface_and_package()->Result<(),Box<dyn std::error::Error>> {
    let source=b"synthetic implementation";
    let weights=b"synthetic weights";
    let owner=pin(b"owner");
    let partition=pin(b"partition");
    for (purpose,plane,strand) in [
        (Purpose::EvidenceMemory,Plane::InternalInformation,StrandKind::EvidenceMemoryReview),
        (Purpose::EvidenceDream,Plane::InternalInformation,StrandKind::EvidenceDreamReview),
        (Purpose::EvidenceWork,Plane::InternalSystem,StrandKind::EvidenceWorkReview),
        (Purpose::ToolSelection,Plane::Cognition,StrandKind::ToolSelection),
    ] {
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.advice@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner,partition,plane,purpose,pack:pack.digest()?,
            review:Requirement::Required,command_budget:None };
        let release=ir.digest()?;
        let build=|| AdviceBuild { purpose,plane,owner,partition,release,target:"fixture-target",
            implementation:source,weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        assert!(serde_json::to_value(&ir)?.get("command_budget").is_none());
        let forbidden=AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:forbidden.digest()?,..build() },
            &serde_json::to_vec(&forbidden)?,&p).err(),Some(LinkError::Contract));
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.purpose(),purpose);
        assert_eq!(checked.plane_graph().plane,plane);
        assert_eq!(checked.plane_graph().partition,partition);
        assert_eq!(checked.signal_profile().checked().order(),&[strand]);
        assert_eq!(checked.installed().kind,strand);
        assert_eq!(assemble_advice(AdviceBuild { partition:pin(b"other"),..build() },&i,&p).err(),Some(LinkError::Contract));
        assert_eq!(assemble_advice(AdviceBuild { plane:Plane::ExternalInformation,..build() },&i,&p).err(),Some(LinkError::Contract));
        assert_eq!(assemble_advice(AdviceBuild { weights:b"replacement",..build() },&i,&p).err(),Some(LinkError::Weights));
    }
    Ok(())
}

#[test]
fn purpose_mismatch_is_not_a_valid_install_even_if_reviewed_bytes_match()->Result<(),Box<dyn std::error::Error>> {
    let purpose=Purpose::EvidenceMemory;let plane=purpose.plane();
    let pack=AdvicePack { schema:PackSchema::V1,purpose:Purpose::EvidenceDream,
        product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.advice@1")?,
        version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
        interface:pin(Purpose::EvidenceDream.interface()),implementation:pin(b"source"),
        weights:Weights { storage:Storage::Embedded,digest:pin(b"weights") },
    };
    let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"partition"),plane,purpose,
        pack:pack.digest()?,review:Requirement::Required,command_budget:None };
    let build=AdviceBuild { purpose,plane,owner:ir.owner,partition:ir.partition,release:ir.digest()?,
        target:"fixture-target",implementation:b"source",weights:b"weights",storage:Storage::Embedded };
    assert_eq!(assemble_advice(build,&serde_json::to_vec(&ir)?,&serde_json::to_vec(&pack)?).err(),Some(LinkError::Interface));
    Ok(())
}

#[test]
fn command_encoder_has_its_own_layout_purpose_and_budget()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind};
    let purpose=Purpose::CommandEvidenceEncoding;
    let source=b"synthetic implementation";
    let mut valid=b"HWCEV001".to_vec();
    valid.resize(1576,0);
    // A correctly pinned malformed pack must still fail before native load.
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
    let mut wrong_magic=valid.clone();
    wrong_magic[0]=b'X';
    for (weights,accept) in [(&valid[..],true),(&valid[..1575],false),
        (&nonfinite[..],false),(&wrong_magic[..],false)] {
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.command-encoding@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"partition"),
            plane:Plane::InternalSystem,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:Some(CommandEvidenceBudgetSpec { slots:2,max_millis:350 }) };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if accept {
            let checked=assemble_advice(build(),&i,&p)?;
            assert_eq!(checked.installed().kind,StrandKind::CommandEvidenceEncoding);
            assert_eq!(checked.command_budget(),ir.command_budget);
            // The release binds the concrete ceilings, not just the budget kind.
            for bad in [None,Some(CommandEvidenceBudgetSpec { slots:0,max_millis:350 }),
                Some(CommandEvidenceBudgetSpec { slots:257,max_millis:350 }),
                Some(CommandEvidenceBudgetSpec { slots:2,max_millis:0 })] {
                let changed=AdviceIr { command_budget:bad,..ir.clone() };
                let bytes=serde_json::to_vec(&changed)?;
                assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },&bytes,&p).err(),
                    Some(LinkError::Contract));
            }
            let changed=AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:3,max_millis:350 }),..ir.clone() };
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
            let mut null=serde_json::to_value(&ir)?;
            null["command_budget"]=serde_json::Value::Null;
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
            assert_eq!(checked.signal_profile().graph().strands[0].budget,
                BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::CommandEvidenceEncodingV1 }));
            assert_eq!(assemble_advice(AdviceBuild { purpose:Purpose::EvidenceWork,..build() },&i,&p).err(),
                Some(LinkError::Contract));
        } else {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
        }
    }
    Ok(())
}
