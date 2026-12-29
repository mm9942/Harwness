use super::*;
use crate::model_pack::signal_graph::{Activation,BudgetPolicy,Binding,Processing,GraphSchema,Strand};
use crate::model_pack::Requirement;

fn pin(v:&str)->ArtifactDigest { ArtifactDigest::of(v.as_bytes()) }
fn plane(kind:Plane)->PlaneGraph {
    let owner=pin(&format!("{kind:?} owner"));
    PlaneGraph { plane:kind,partition:pin(&format!("{kind:?} partition")), graph:SignalGraph {
        schema:GraphSchema::V1,owner,strands:vec![Strand {
            kind:StrandKind::Aggregation,requirement:Requirement::Required,activation:Activation::OnDemand,
            budget:BudgetPolicy::Fixed(Budget { max_events_per_cycle:1,max_millis_per_event:10 }),
            input_schema:pin(&format!("{kind:?} input")),output_schema:pin(&format!("{kind:?} output")),
            binding:Some(Binding { processing:Processing::Deterministic,implementation:pin("shared arithmetic") }),
            inputs:vec![],
        }],
    }}
}
fn junction(from:&PlaneGraph,to:&PlaneGraph,kind:JunctionKind,timing:Timing)->Junction {
    Junction { kind, timing, from:Endpoint { plane:from.plane,strand:StrandKind::Aggregation,
        schema:from.graph.strands[0].output_schema },to:Endpoint { plane:to.plane,strand:StrandKind::Aggregation,
        schema:to.graph.strands[0].input_schema }, owner:pin("transfer owner"),
        implementation:pin("transfer transform"),policy:pin("transfer policy"),
        budget:Budget { max_events_per_cycle:1,max_millis_per_event:10 } }
}
fn program()->PlaneProgram {
    let e=plane(Plane::ExternalInformation);
    let i=plane(Plane::InternalInformation);
    let s=plane(Plane::InternalSystem);
    let c=plane(Plane::Cognition);
    let junctions=vec![
        junction(&e,&i,JunctionKind::ExternalAdmission,Timing::SameCycle),
        junction(&i,&c,JunctionKind::InformationProjection,Timing::SameCycle),
        junction(&s,&c,JunctionKind::SystemObservation,Timing::SameCycle),
        junction(&c,&s,JunctionKind::ActionProposal,Timing::NextCycle),
        junction(&c,&i,JunctionKind::KnowledgeProposal,Timing::NextCycle),
        junction(&i,&e,JunctionKind::OutboundProjection,Timing::NextCycle),
        junction(&s,&e,JunctionKind::SystemExportProjection,Timing::NextCycle),
    ];
    PlaneProgram { schema:ProgramSchema::V1,product:pin("product"),planes:vec![e,i,s,c],junctions }
}
fn check(p:&PlaneProgram, install_junctions:&[Junction])->Result<CheckedProgram,ProgramError> {
    let mut inventories=Vec::new();
    for plane in &p.planes {
        let s=&plane.graph.strands[0];
        inventories.push(vec![Installed { kind:s.kind,input_schema:s.input_schema,
            output_schema:s.output_schema,port_schema:s.port_digest().map_err(ProgramError::Graph)?,
            binding:s.binding.ok_or(ProgramError::Partition)? }]);
    }
    let installed=p.planes.iter().zip(&inventories).map(|(plane,inventory)| Ok(InstalledPlane {
        plane:plane.plane,partition:plane.partition,owner:plane.graph.owner,
        graph:plane.graph.digest().map_err(ProgramError::Graph)?, inventory,
    })).collect::<Result<Vec<_>,ProgramError>>()?;
    let junctions=install_junctions.iter().map(|j|InstalledJunction { binding:*j }).collect::<Vec<_>>();
    p.check(p.product,p.digest()?,&installed,&junctions)
}

#[test]
fn same_semantic_kind_has_separate_plane_instances_and_directional_junctions()->Result<(),ProgramError> {
    let p=program();
    let result=check(&p,&p.junctions)?;
    assert_eq!(result.order().len(),4);
    assert_eq!(result.junctions().len(),7);
    assert_eq!(result.order()[0].0,Plane::ExternalInformation);
    assert_eq!(result.order()[3].0,Plane::Cognition);
    Ok(())
}
#[test]
fn same_partition_or_undeclared_junction_is_refused() {
    let mut p=program();
    p.planes[1].partition=p.planes[0].partition;
    assert_eq!(check(&p,&p.junctions).err(),Some(ProgramError::Partition));
    let p=program();
    assert_eq!(check(&p,&p.junctions[..6]).err(),Some(ProgramError::Junction));
}
#[test]
fn feedback_and_direct_external_execution_are_not_same_cycle_paths() {
    let mut p=program();
    p.junctions[3].timing=Timing::SameCycle;
    assert_eq!(check(&p,&p.junctions).err(),Some(ProgramError::Direction));
    let mut p=program();
    p.junctions[0]=junction(&p.planes[0],&p.planes[2],JunctionKind::ExternalAdmission,Timing::SameCycle);
    assert_eq!(check(&p,&p.junctions).err(),Some(ProgramError::Direction));
}
#[test]
fn endpoint_schema_or_policy_replacement_cannot_use_old_junction_binding() {
    let mut p=program();
    let installed=p.junctions.clone();
    p.junctions[0].policy=pin("new policy");
    assert_eq!(check(&p,&installed).err(),Some(ProgramError::Junction));
    let mut p=program();
    p.junctions[0].to.schema=pin("not destination schema");
    assert_eq!(check(&p,&p.junctions).err(),Some(ProgramError::Endpoint));
}

#[test]
fn junction_preserves_external_origin_and_next_cycle_boundary()->Result<(),ProgramError> {
    let p=program();
    let checked=check(&p,&p.junctions)?;
    let j=p.junctions[0];
    let source=ObservationPin {
        origin:Plane::ExternalInformation,scope:pin("source scope"),record:pin("source observation"),
        provenance:pin("external provenance"),payload:pin("source bytes"),epoch:4,endpoint:j.from,
    };
    let projected=ProjectionPin { source,destination:j.to,scope:pin("destination scope"),
        payload:pin("reviewed projection"),epoch:4 };
    let candidate=checked.correlate(j,source,projected)?;
    assert_eq!(candidate.source().origin,Plane::ExternalInformation);
    assert_eq!(candidate.program(),checked.digest());
    assert_eq!(candidate.destination_plane().partition,p.planes[1].partition);
    assert_eq!(candidate.destination_plane().owner,p.planes[1].graph.owner);
    assert_eq!(candidate.destination_installed().kind,StrandKind::Aggregation);
    let relabelled=ProjectionPin { source:ObservationPin { origin:Plane::InternalSystem,..source },..projected };
    assert_eq!(checked.correlate(j,source,relabelled).err(),Some(ProgramError::Projection));
    let feedback=p.junctions[3];
    let source=ObservationPin { endpoint:feedback.from,..source };
    let projection=ProjectionPin { source,destination:feedback.to,..projected };
    assert_eq!(checked.correlate(feedback,source,projection).err(),Some(ProgramError::Projection));
    assert!(checked.correlate(feedback,source,ProjectionPin { epoch:5,..projection }).is_ok());
    Ok(())
}
