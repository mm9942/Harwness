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
            review:Requirement::Required,command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let release=ir.digest()?;
        let build=|| AdviceBuild { purpose,plane,owner,partition,release,target:"fixture-target",
            implementation:source,weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        assert!(serde_json::to_value(&ir)?.get("command_budget").is_none());
        assert!(serde_json::to_value(&ir)?.get("command_cognition_budget").is_none());
        let foreign=AdviceIr { command_cognition_budget:Some(CommandCognitionBudgetSpec {
            slots:1,max_millis:100,max_rows:8 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
            &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        assert!(serde_json::to_value(&ir)?.get("memory_budget").is_none());
        assert!(serde_json::to_value(&ir)?.get("dream_feedback_budget").is_none());
        assert!(serde_json::to_value(&ir)?.get("diary_density_budget").is_none());
        assert!(serde_json::to_value(&ir)?.get("workbench_density_budget").is_none());
        assert!(serde_json::to_value(&ir)?.get("goal_history_budget").is_none());
        let foreign=AdviceIr { goal_history_budget:Some(GoalHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
            &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        assert!(serde_json::to_value(&ir)?.get("plan_history_budget").is_none());
        let foreign=AdviceIr { plan_history_budget:Some(PlanHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
            &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        assert!(serde_json::to_value(&ir)?.get("job_history_budget").is_none());
        let foreign=AdviceIr { job_history_budget:Some(JobHistoryBudgetSpec { slots:2,max_millis:350,max_slots:32,max_record_bytes:65536,max_attempt_bytes:65536,max_total_bytes:1048576,max_transitions_per_attempt:16 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
            &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        let foreign_wb=AdviceIr { workbench_density_budget:Some(WorkbenchDensityBudgetSpec {
            slots:1,max_millis:100,max_rows:32,max_bytes_per_file:65536 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign_wb.digest()?,..build() },
            &serde_json::to_vec(&foreign_wb)?,&p).err(),Some(LinkError::Contract));
        let foreign_diary=AdviceIr { diary_density_budget:Some(DiaryDensityBudgetSpec {
            slots:1,max_millis:100,max_rows:32,max_bytes_per_file:65536 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign_diary.digest()?,..build() },
            &serde_json::to_vec(&foreign_diary)?,&p).err(),Some(LinkError::Contract));
        let forbidden=AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:forbidden.digest()?,..build() },
            &serde_json::to_vec(&forbidden)?,&p).err(),Some(LinkError::Contract));
        let foreign=AdviceIr { memory_budget:Some(MemoryFeatureBudgetSpec { slots:1,max_millis:100 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
            &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        let foreign_dream=AdviceIr { dream_feedback_budget:Some(DreamFeedbackBudgetSpec { slots:1,max_millis:100,max_rows:32 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign_dream.digest()?,..build() },
            &serde_json::to_vec(&foreign_dream)?,&p).err(),Some(LinkError::Contract));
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
        pack:pack.digest()?,review:Requirement::Required,command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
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
            command_budget:Some(CommandEvidenceBudgetSpec { slots:2,max_millis:350 }),memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if accept {
            let checked=assemble_advice(build(),&i,&p)?;
            assert_eq!(checked.installed().kind,StrandKind::CommandEvidenceEncoding);
            assert_eq!(checked.command_budget(),ir.command_budget);
            let foreign=AdviceIr { memory_budget:Some(MemoryFeatureBudgetSpec { slots:1,max_millis:100 }),..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },&serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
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

#[test]
fn local_memory_encoder_requires_its_own_layout_and_reviewed_budget()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind,Processing};
    let purpose=Purpose::LocalMemoryFeatureEncoding;
    let source=b"synthetic implementation";
    let mut valid=b"HWMEM001".to_vec();
    valid.resize(1608,0);
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
    let mut excessive=valid.clone();
    excessive[8..12].copy_from_slice(&10001f32.to_le_bytes());
    let mut wrong_magic=valid.clone();
    wrong_magic[0]=b'X';
    for (weights,accept) in [(&valid[..],true),(&valid[..1607],false),
        (&nonfinite[..],false),(&excessive[..],false),(&wrong_magic[..],false)] {
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.local-memory@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"memory partition"),
            plane:Plane::InternalInformation,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:None,memory_budget:Some(MemoryFeatureBudgetSpec { slots:2,max_millis:350 }),dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if !accept {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
            continue;
        }
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.installed().kind,StrandKind::LocalMemoryFeatureEncoding);
        assert_eq!(checked.installed().binding.processing,Processing::Unspecified);
        assert_eq!(checked.memory_budget(),ir.memory_budget);
        assert!(checked.dream_feedback_budget().is_none());
        let foreign_dream=AdviceIr { dream_feedback_budget:Some(DreamFeedbackBudgetSpec { slots:1,max_millis:100,max_rows:32 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign_dream.digest()?,..build() },
            &serde_json::to_vec(&foreign_dream)?,&p).err(),Some(LinkError::Contract));
        assert!(checked.command_budget().is_none());
        assert_eq!(checked.signal_profile().graph().strands[0].budget,
            BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::LocalMemoryFeatureEncodingV1 }));
        for bad in [None,Some(MemoryFeatureBudgetSpec { slots:0,max_millis:350 }),
            Some(MemoryFeatureBudgetSpec { slots:257,max_millis:350 }),
            Some(MemoryFeatureBudgetSpec { slots:2,max_millis:0 })] {
            let changed=AdviceIr { memory_budget:bad,..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },
                &serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        let changed=AdviceIr { memory_budget:Some(MemoryFeatureBudgetSpec { slots:3,max_millis:350 }),..ir.clone() };
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        let foreign=AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:350 }),..ir.clone() };
        assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
            &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        let mut null=serde_json::to_value(&ir)?;
        null["memory_budget"]=serde_json::Value::Null;
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
        assert_eq!(assemble_advice(AdviceBuild { purpose:Purpose::EvidenceMemory,..build() },&i,&p).err(),
            Some(LinkError::Contract));
        assert_eq!(assemble_advice(AdviceBuild { plane:Plane::InternalSystem,..build() },&i,&p).err(),
            Some(LinkError::Contract));
    }
    Ok(())
}

#[test]
fn dream_cohort_encoder_requires_distinct_layout_and_all_resource_ceilings()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind,Processing};
    let purpose=Purpose::LocalDreamFeedbackEncoding;
    let source=b"synthetic implementation";
    let mut valid=b"HWDREAM1".to_vec();
    valid.resize(2984,0);
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
    let mut excessive=valid.clone();
    excessive[8..12].copy_from_slice(&10001f32.to_le_bytes());
    let mut wrong_magic=valid.clone();
    wrong_magic[..8].copy_from_slice(b"HWMEM001");
    for (weights,accept) in [(&valid[..],true),(&valid[..2983],false),
        (&nonfinite[..],false),(&excessive[..],false),(&wrong_magic[..],false)] {
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.dream-feedback@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let approved=DreamFeedbackBudgetSpec { slots:2,max_millis:350,max_rows:64 };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"dream partition"),
            plane:Plane::InternalInformation,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:None,memory_budget:None,dream_feedback_budget:Some(approved),diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if !accept {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
            continue;
        }
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.installed().kind,StrandKind::LocalDreamFeedbackEncoding);
        assert_eq!(checked.installed().binding.processing,Processing::Unspecified);
        assert_eq!(checked.dream_feedback_budget(),Some(approved));
        assert!(checked.command_budget().is_none() && checked.memory_budget().is_none());
        assert_eq!(checked.signal_profile().graph().strands[0].budget,
            BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::LocalDreamFeedbackEncodingV1 }));
        for bad in [None,Some(DreamFeedbackBudgetSpec { slots:0,..approved }),
            Some(DreamFeedbackBudgetSpec { slots:257,..approved }),
            Some(DreamFeedbackBudgetSpec { max_millis:0,..approved }),
            Some(DreamFeedbackBudgetSpec { max_rows:0,..approved }),
            Some(DreamFeedbackBudgetSpec { max_rows:257,..approved })] {
            let changed=AdviceIr { dream_feedback_budget:bad,..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },
                &serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        for changed in [AdviceIr { dream_feedback_budget:Some(DreamFeedbackBudgetSpec { max_rows:63,..approved }),..ir.clone() },
            AdviceIr { dream_feedback_budget:Some(DreamFeedbackBudgetSpec { slots:3,..approved }),..ir.clone() },
            AdviceIr { dream_feedback_budget:Some(DreamFeedbackBudgetSpec { max_millis:351,..approved }),..ir.clone() }] {
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        for foreign in [AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() },
            AdviceIr { memory_budget:Some(MemoryFeatureBudgetSpec { slots:1,max_millis:100 }),..ir.clone() }] {
            assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
                &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        }
        let mut null=serde_json::to_value(&ir)?;
        null["dream_feedback_budget"]=serde_json::Value::Null;
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
        for other in [Purpose::EvidenceDream,Purpose::LocalMemoryFeatureEncoding] {
            assert_eq!(assemble_advice(AdviceBuild { purpose:other,..build() },&i,&p).err(),Some(LinkError::Contract));
        }
    }
    Ok(())
}

#[test]
fn diary_density_requires_distinct_layout_and_all_resource_ceilings()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind,Processing};
    let purpose=Purpose::LocalDiaryDensityEncoding;
    let source=b"synthetic implementation";
    let mut valid=b"HWDARY01".to_vec();
    valid.resize(1736,0);
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
    let mut excessive=valid.clone();
    excessive[8..12].copy_from_slice(&10001f32.to_le_bytes());
    let mut wrong_magic=valid.clone();
    wrong_magic[..8].copy_from_slice(b"HWMEM001");
    for (weights,accept) in [(&valid[..],true),(&valid[..1735],false),
        (&nonfinite[..],false),(&excessive[..],false),(&wrong_magic[..],false)] {
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.diary-density@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let approved=DiaryDensityBudgetSpec { slots:2,max_millis:350,max_rows:64,max_bytes_per_file:65536 };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"diary partition"),
            plane:Plane::InternalInformation,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:Some(approved),workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if !accept {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
            continue;
        }
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.installed().kind,StrandKind::LocalDiaryDensityEncoding);
        assert_eq!(checked.installed().binding.processing,Processing::Unspecified);
        assert_eq!(checked.diary_density_budget(),Some(approved));
        assert!(checked.command_budget().is_none() && checked.memory_budget().is_none() && checked.dream_feedback_budget().is_none());
        assert_eq!(checked.signal_profile().graph().strands[0].budget,
            BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::LocalDiaryDensityEncodingV1 }));
        for bad in [None,Some(DiaryDensityBudgetSpec { slots:0,..approved }),
            Some(DiaryDensityBudgetSpec { slots:257,..approved }),
            Some(DiaryDensityBudgetSpec { max_millis:0,..approved }),
            Some(DiaryDensityBudgetSpec { max_rows:0,..approved }),
            Some(DiaryDensityBudgetSpec { max_rows:257,..approved }),
            Some(DiaryDensityBudgetSpec { max_bytes_per_file:0,..approved }),
            Some(DiaryDensityBudgetSpec { max_bytes_per_file:1_048_577,..approved })] {
            let changed=AdviceIr { diary_density_budget:bad,..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },
                &serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        for changed in [AdviceIr { diary_density_budget:Some(DiaryDensityBudgetSpec { max_rows:63,..approved }),..ir.clone() },
            AdviceIr { diary_density_budget:Some(DiaryDensityBudgetSpec { slots:3,..approved }),..ir.clone() },
            AdviceIr { diary_density_budget:Some(DiaryDensityBudgetSpec { max_millis:351,..approved }),..ir.clone() },
            AdviceIr { diary_density_budget:Some(DiaryDensityBudgetSpec { max_bytes_per_file:65535,..approved }),..ir.clone() }] {
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        for foreign in [AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() },
            AdviceIr { memory_budget:Some(MemoryFeatureBudgetSpec { slots:1,max_millis:100 }),..ir.clone() },
            AdviceIr { dream_feedback_budget:Some(DreamFeedbackBudgetSpec { slots:1,max_millis:100,max_rows:32 }),..ir.clone() }] {
            assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
                &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        }
        let mut null=serde_json::to_value(&ir)?;
        null["diary_density_budget"]=serde_json::Value::Null;
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
        for other in [Purpose::EvidenceDream,Purpose::LocalMemoryFeatureEncoding,Purpose::LocalDreamFeedbackEncoding] {
            assert_eq!(assemble_advice(AdviceBuild { purpose:other,..build() },&i,&p).err(),Some(LinkError::Contract));
        }
    }
    Ok(())
}

#[test]
fn workbench_density_requires_distinct_layout_and_all_resource_ceilings()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind,Processing};
    let purpose=Purpose::LocalWorkbenchDensityEncoding;
    let source=b"synthetic implementation";
    let mut valid=b"HWWBEN01".to_vec();
    valid.resize(1192,0);
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::INFINITY.to_le_bytes());
    let mut excessive=valid.clone();
    excessive[8..12].copy_from_slice(&10001f32.to_le_bytes());
    let mut wrong_magic=valid.clone();
    wrong_magic[..8].copy_from_slice(b"HWMEM001");
    for (weights,accept) in [(&valid[..],true),(&valid[..1191],false),
        (&nonfinite[..],false),(&excessive[..],false),(&wrong_magic[..],false)] {
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.workbench-density@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let approved=WorkbenchDensityBudgetSpec { slots:2,max_millis:350,max_rows:64,max_bytes_per_file:65536 };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"workbench partition"),
            plane:Plane::InternalInformation,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:Some(approved),goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if !accept {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
            continue;
        }
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.installed().kind,StrandKind::LocalWorkbenchDensityEncoding);
        assert_eq!(checked.installed().binding.processing,Processing::Unspecified);
        assert_eq!(checked.workbench_density_budget(),Some(approved));
        assert!(checked.command_budget().is_none() && checked.memory_budget().is_none() && checked.dream_feedback_budget().is_none() && checked.diary_density_budget().is_none());
        assert_eq!(checked.signal_profile().graph().strands[0].budget,
            BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::LocalWorkbenchDensityEncodingV1 }));
        for bad in [None,Some(WorkbenchDensityBudgetSpec { slots:0,..approved }),
            Some(WorkbenchDensityBudgetSpec { slots:257,..approved }),
            Some(WorkbenchDensityBudgetSpec { max_millis:0,..approved }),
            Some(WorkbenchDensityBudgetSpec { max_rows:0,..approved }),
            Some(WorkbenchDensityBudgetSpec { max_rows:257,..approved }),
            Some(WorkbenchDensityBudgetSpec { max_bytes_per_file:0,..approved }),
            Some(WorkbenchDensityBudgetSpec { max_bytes_per_file:1_048_577,..approved })] {
            let changed=AdviceIr { workbench_density_budget:bad,..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },
                &serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        for changed in [AdviceIr { workbench_density_budget:Some(WorkbenchDensityBudgetSpec { max_rows:63,..approved }),..ir.clone() },
            AdviceIr { workbench_density_budget:Some(WorkbenchDensityBudgetSpec { slots:3,..approved }),..ir.clone() },
            AdviceIr { workbench_density_budget:Some(WorkbenchDensityBudgetSpec { max_millis:351,..approved }),..ir.clone() },
            AdviceIr { workbench_density_budget:Some(WorkbenchDensityBudgetSpec { max_bytes_per_file:65535,..approved }),..ir.clone() }] {
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        for foreign in [AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() },
            AdviceIr { memory_budget:Some(MemoryFeatureBudgetSpec { slots:1,max_millis:100 }),..ir.clone() },
            AdviceIr { dream_feedback_budget:Some(DreamFeedbackBudgetSpec { slots:1,max_millis:100,max_rows:32 }),..ir.clone() },
            AdviceIr { diary_density_budget:Some(DiaryDensityBudgetSpec { slots:1,max_millis:100,max_rows:32,max_bytes_per_file:65536 }),..ir.clone() }] {
            assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
                &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        }
        let mut null=serde_json::to_value(&ir)?;
        null["workbench_density_budget"]=serde_json::Value::Null;
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
        for other in [Purpose::EvidenceDream,Purpose::LocalMemoryFeatureEncoding,Purpose::LocalDreamFeedbackEncoding,Purpose::LocalDiaryDensityEncoding] {
            assert_eq!(assemble_advice(AdviceBuild { purpose:other,..build() },&i,&p).err(),Some(LinkError::Contract));
        }
    }
    Ok(())
}

#[test]
fn goal_history_pins_its_own_layout_plane_and_reviewed_limits()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind};
    let purpose=Purpose::LocalGoalHistoryEncoding;
    let mut valid=b"HWGOAL01".to_vec();valid.resize(3176,0);
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
    let mut excessive=valid.clone();
    excessive[8..12].copy_from_slice(&10001f32.to_le_bytes());
    let mut wrong_magic=valid.clone();wrong_magic[..8].copy_from_slice(b"HWWBEN01");
    for (weights,accept) in [(&valid[..],true),(&valid[..3175],false),
        (&nonfinite[..],false),(&excessive[..],false),(&wrong_magic[..],false)] {
        let source=b"synthetic implementation";
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.goal-history@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let approved=GoalHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"goal partition"),
            plane:Plane::InternalInformation,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,
            goal_history_budget:Some(approved),plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if !accept {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
            continue;
        }
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.installed().kind,StrandKind::LocalGoalHistoryEncoding);
        assert_eq!(checked.goal_history_budget(),Some(approved));
        assert_eq!(checked.signal_profile().graph().strands[0].budget,
            BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::LocalGoalHistoryEncodingV1 }));
        for bad in [None,
            Some(GoalHistoryBudgetSpec { slots:0,..approved }),
            Some(GoalHistoryBudgetSpec { slots:257,..approved }),
            Some(GoalHistoryBudgetSpec { max_millis:0,..approved }),
            Some(GoalHistoryBudgetSpec { max_events:0,..approved }),
            Some(GoalHistoryBudgetSpec { max_events:513,..approved }),
            Some(GoalHistoryBudgetSpec { max_entries:0,..approved }),
            Some(GoalHistoryBudgetSpec { max_entries:2049,..approved }),
            Some(GoalHistoryBudgetSpec { max_bytes:0,..approved }),
            Some(GoalHistoryBudgetSpec { max_bytes:67108865,..approved })] {
            let changed=AdviceIr { goal_history_budget:bad,..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },
                &serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        let changed=AdviceIr { goal_history_budget:Some(GoalHistoryBudgetSpec { slots:3,..approved }),..ir.clone() };
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        for foreign in [AdviceIr { plan_history_budget:Some(PlanHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 }),..ir.clone() },
            AdviceIr { job_history_budget:Some(JobHistoryBudgetSpec { slots:2,max_millis:350,max_slots:32,max_record_bytes:65536,max_attempt_bytes:65536,max_total_bytes:1048576,max_transitions_per_attempt:16 }),..ir.clone() },
            AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() }] {
            assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
                &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        }
        for field in ["goal_history_budget", "plan_history_budget", "job_history_budget"] {
            let mut null=serde_json::to_value(&ir)?;
            null[field]=serde_json::Value::Null;
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
        }
        for other in [Purpose::LocalPlanHistoryEncoding, Purpose::LocalJobHistoryEncoding] {
            assert_eq!(assemble_advice(AdviceBuild { purpose:other,..build() },&i,&p).err(),Some(LinkError::Contract));
        }
    }
    Ok(())
}

#[test]
fn plan_history_pins_its_own_layout_plane_and_reviewed_limits()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind};
    let purpose=Purpose::LocalPlanHistoryEncoding;
    let mut valid=b"HWPLAN01".to_vec();valid.resize(5832,0);
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
    let mut excessive=valid.clone();
    excessive[8..12].copy_from_slice(&10001f32.to_le_bytes());
    let mut wrong_magic=valid.clone();wrong_magic[..8].copy_from_slice(b"HWWBEN01");
    for (weights,accept) in [(&valid[..],true),(&valid[..5831],false),
        (&nonfinite[..],false),(&excessive[..],false),(&wrong_magic[..],false)] {
        let source=b"synthetic implementation";
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.plan-history@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let approved=PlanHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"plan partition"),
            plane:Plane::InternalInformation,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,
            goal_history_budget:None,plan_history_budget:Some(approved),job_history_budget:None,command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if !accept {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
            continue;
        }
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.installed().kind,StrandKind::LocalPlanHistoryEncoding);
        assert_eq!(checked.plan_history_budget(),Some(approved));
        assert_eq!(checked.signal_profile().graph().strands[0].budget,
            BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::LocalPlanHistoryEncodingV1 }));
        for bad in [None,
            Some(PlanHistoryBudgetSpec { slots:0,..approved }),
            Some(PlanHistoryBudgetSpec { slots:257,..approved }),
            Some(PlanHistoryBudgetSpec { max_millis:0,..approved }),
            Some(PlanHistoryBudgetSpec { max_events:0,..approved }),
            Some(PlanHistoryBudgetSpec { max_events:513,..approved }),
            Some(PlanHistoryBudgetSpec { max_entries:0,..approved }),
            Some(PlanHistoryBudgetSpec { max_entries:2049,..approved }),
            Some(PlanHistoryBudgetSpec { max_bytes:0,..approved }),
            Some(PlanHistoryBudgetSpec { max_bytes:67108865,..approved })] {
            let changed=AdviceIr { plan_history_budget:bad,..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },
                &serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        let changed=AdviceIr { plan_history_budget:Some(PlanHistoryBudgetSpec { slots:3,..approved }),..ir.clone() };
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        for foreign in [AdviceIr { goal_history_budget:Some(GoalHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 }),..ir.clone() },
            AdviceIr { job_history_budget:Some(JobHistoryBudgetSpec { slots:2,max_millis:350,max_slots:32,max_record_bytes:65536,max_attempt_bytes:65536,max_total_bytes:1048576,max_transitions_per_attempt:16 }),..ir.clone() },
            AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() }] {
            assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
                &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        }
        for field in ["goal_history_budget", "plan_history_budget", "job_history_budget"] {
            let mut null=serde_json::to_value(&ir)?;
            null[field]=serde_json::Value::Null;
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
        }
        for other in [Purpose::LocalGoalHistoryEncoding, Purpose::LocalJobHistoryEncoding] {
            assert_eq!(assemble_advice(AdviceBuild { purpose:other,..build() },&i,&p).err(),Some(LinkError::Contract));
        }
    }
    Ok(())
}

#[test]
fn job_history_pins_its_own_layout_plane_and_reviewed_limits()->Result<(),Box<dyn std::error::Error>> {
    use harw_agent_compiler::model_pack::signal_graph::{BudgetPolicy,HostBudget,HostBudgetKind};
    let purpose=Purpose::LocalJobHistoryEncoding;
    let mut valid=b"HWJOBH01".to_vec();valid.resize(4392,0);
    let mut nonfinite=valid.clone();
    nonfinite[8..12].copy_from_slice(&f32::NAN.to_le_bytes());
    let mut excessive=valid.clone();
    excessive[8..12].copy_from_slice(&10001f32.to_le_bytes());
    let mut wrong_magic=valid.clone();wrong_magic[..8].copy_from_slice(b"HWWBEN01");
    for (weights,accept) in [(&valid[..],true),(&valid[..4391],false),
        (&nonfinite[..],false),(&excessive[..],false),(&wrong_magic[..],false)] {
        let source=b"synthetic implementation";
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.job-history@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
            interface:pin(purpose.interface()),implementation:pin(source),
            weights:Weights { storage:Storage::Embedded,digest:pin(weights) },
        };
        let approved=JobHistoryBudgetSpec { slots:2,max_millis:350,max_slots:32,max_record_bytes:65536,max_attempt_bytes:65536,max_total_bytes:1048576,max_transitions_per_attempt:16 };
        let ir=AdviceIr { schema:IrSchema::V1,owner:pin(b"owner"),partition:pin(b"job partition"),
            plane:Plane::InternalSystem,purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,
            goal_history_budget:None,plan_history_budget:None,job_history_budget:Some(approved),command_cognition_budget:None };
        let build=|| AdviceBuild { purpose,plane:ir.plane,owner:ir.owner,partition:ir.partition,
            release:ir.digest().unwrap(),target:"fixture-target",implementation:source,
            weights,storage:Storage::Embedded };
        let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
        if !accept {
            assert_eq!(assemble_advice(build(),&i,&p).err(),Some(LinkError::Weights));
            continue;
        }
        let checked=assemble_advice(build(),&i,&p)?;
        assert_eq!(checked.installed().kind,StrandKind::LocalJobHistoryEncoding);
        assert_eq!(checked.job_history_budget(),Some(approved));
        assert_eq!(checked.signal_profile().graph().strands[0].budget,
            BudgetPolicy::Inherited(HostBudget { inherit:HostBudgetKind::LocalJobHistoryEncodingV1 }));
        for bad in [None,
            Some(JobHistoryBudgetSpec { slots:0,..approved }),
            Some(JobHistoryBudgetSpec { slots:257,..approved }),
            Some(JobHistoryBudgetSpec { max_millis:0,..approved }),
            Some(JobHistoryBudgetSpec { max_slots:0,..approved }),
            Some(JobHistoryBudgetSpec { max_slots:513,..approved }),
            Some(JobHistoryBudgetSpec { max_record_bytes:0,..approved }),
            Some(JobHistoryBudgetSpec { max_record_bytes:1048577,..approved }),
            Some(JobHistoryBudgetSpec { max_attempt_bytes:0,..approved }),
            Some(JobHistoryBudgetSpec { max_attempt_bytes:1048577,..approved }),
            Some(JobHistoryBudgetSpec { max_total_bytes:0,..approved }),
            Some(JobHistoryBudgetSpec { max_total_bytes:67108865,..approved }),
            Some(JobHistoryBudgetSpec { max_transitions_per_attempt:0,..approved }),
            Some(JobHistoryBudgetSpec { max_transitions_per_attempt:33,..approved })] {
            let changed=AdviceIr { job_history_budget:bad,..ir.clone() };
            assert_eq!(assemble_advice(AdviceBuild { release:changed.digest()?,..build() },
                &serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        }
        let changed=AdviceIr { job_history_budget:Some(JobHistoryBudgetSpec { slots:3,..approved }),..ir.clone() };
        assert_eq!(assemble_advice(build(),&serde_json::to_vec(&changed)?,&p).err(),Some(LinkError::Contract));
        for foreign in [AdviceIr { goal_history_budget:Some(GoalHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 }),..ir.clone() },
            AdviceIr { plan_history_budget:Some(PlanHistoryBudgetSpec { slots:2,max_millis:350,max_events:32,max_entries:64,max_bytes:65536 }),..ir.clone() },
            AdviceIr { command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),..ir.clone() }] {
            assert_eq!(assemble_advice(AdviceBuild { release:foreign.digest()?,..build() },
                &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
        }
        for field in ["goal_history_budget", "plan_history_budget", "job_history_budget"] {
            let mut null=serde_json::to_value(&ir)?;
            null[field]=serde_json::Value::Null;
            assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
        }
        for other in [Purpose::LocalGoalHistoryEncoding, Purpose::LocalPlanHistoryEncoding] {
            assert_eq!(assemble_advice(AdviceBuild { purpose:other,..build() },&i,&p).err(),Some(LinkError::Contract));
        }
    }
    Ok(())
}


#[test]
fn command_cognition_has_independent_budget_and_pins()->Result<(),Box<dyn std::error::Error>>{
    use harw_agent_compiler::model_pack::signal_graph::{Activation,BudgetPolicy,HostBudget,HostBudgetKind};
    let purpose=Purpose::CommandCognitionReview;
    let mut weights=b"HWCCOG01".to_vec();
    weights.extend([0u8;702*4]);
    let source=b"synthetic cognitive implementation";
    let owner=pin(b"owner");
    let partition=pin(b"cognition partition");
    let pack=AdvicePack{schema:PackSchema::V1,purpose,
        product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.command-cognition@1")?,
        version:serde_json::from_str(r#""1.0.0""#)?,target:"fixture-target".into(),
        interface:pin(purpose.interface()),implementation:pin(source),
        weights:Weights{storage:Storage::Embedded,digest:pin(&weights)}};
    let budget=CommandCognitionBudgetSpec{slots:2,max_millis:450,max_rows:32};
    let ir=AdviceIr{schema:IrSchema::V1,owner,partition,plane:Plane::Cognition,purpose,
        pack:pack.digest()?,review:Requirement::Required,command_cognition_budget:Some(budget),
        command_budget:None,memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,
        workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None};
    let build=||AdviceBuild{purpose,plane:Plane::Cognition,owner,partition,release:ir.digest().unwrap(),
        target:"fixture-target",implementation:source,weights:&weights,storage:Storage::Embedded};
    let (i,p)=(serde_json::to_vec(&ir)?,serde_json::to_vec(&pack)?);
    let linked=assemble_advice(build(),&i,&p)?;
    assert_eq!(linked.command_cognition_budget(),Some(budget));
    assert_eq!(linked.command_budget(),None);
    assert_eq!(linked.installed().kind,StrandKind::CommandCognitionReview);
    assert_ne!(purpose.interface(),Purpose::CommandEvidenceEncoding.interface());
    assert_eq!(linked.plane_graph().plane,Plane::Cognition);
    let graph=linked.plane_graph();
    let strand=&graph.graph.strands[0];
    assert_eq!(strand.activation,Activation::OnDemand);
    assert_eq!(strand.budget,BudgetPolicy::Inherited(HostBudget{inherit:HostBudgetKind::CommandCognitionReviewV1}));
    for invalid in [None,Some(CommandCognitionBudgetSpec{slots:0,..budget}),
        Some(CommandCognitionBudgetSpec{max_rows:513,..budget}),
        Some(CommandCognitionBudgetSpec{max_millis:60_001,..budget})]{
        let altered=AdviceIr{command_cognition_budget:invalid,..ir.clone()};
        assert_eq!(assemble_advice(AdviceBuild{release:altered.digest()?,..build()},
            &serde_json::to_vec(&altered)?,&p).err(),Some(LinkError::Contract));
    }
    let foreign=AdviceIr{command_budget:Some(CommandEvidenceBudgetSpec{slots:2,max_millis:450}),..ir.clone()};
    assert_eq!(assemble_advice(AdviceBuild{release:foreign.digest()?,..build()},
        &serde_json::to_vec(&foreign)?,&p).err(),Some(LinkError::Contract));
    let mut null=serde_json::to_value(&ir)?;
    null["command_cognition_budget"]=serde_json::Value::Null;
    assert_eq!(assemble_advice(build(),&serde_json::to_vec(&null)?,&p).err(),Some(LinkError::Contract));
    assert_eq!(assemble_advice(AdviceBuild{plane:Plane::InternalSystem,..build()},&i,&p).err(),Some(LinkError::Contract));
    for malformed in [b"HWCEV001".to_vec(),{
        let mut bad=weights.clone();bad[..8].copy_from_slice(b"HWCEV001");bad
    },{
        let mut bad=weights.clone();bad[8..12].copy_from_slice(&f32::NAN.to_le_bytes());bad
    }]{
        let bad_pack=AdvicePack{weights:Weights{digest:pin(&malformed),storage:Storage::Embedded},..pack.clone()};
        let bad_ir=AdviceIr{pack:bad_pack.digest()?,..ir.clone()};
        assert_eq!(assemble_advice(AdviceBuild{weights:&malformed,release:bad_ir.digest()?,..build()},
            &serde_json::to_vec(&bad_ir)?,&serde_json::to_vec(&bad_pack)?).err(),Some(LinkError::Weights));
    }
    Ok(())
}
