//! Synthetic layout/payloads only; no model inference.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{Requirement, Storage, Weights, LinkError,
    memory_context_pack::*, signal_graph::StrandKind};
use std::num::NonZeroU32;

#[test]
fn role_and_layout_bound_before_profile_selection() -> Result<(), Box<dyn std::error::Error>> {
    let source = b"fixture context implementation";
    let weights = b"fixture context weights";
    let owner = ArtifactDigest::of(b"owner");
    let mut slots = [FeatureTag::Unknown; WIDTH];
    slots[1] = FeatureTag::FactKind;
    slots[25] = FeatureTag::UsedRecords;
    for (role, strand) in [(ContextRole::Memory, StrandKind::MemoryContextReview),
                          (ContextRole::Dream, StrandKind::DreamContextReview)] {
        let layout = MemoryContextLayout { schema: LayoutSchema::V1, role, version: NonZeroU32::MIN, slots };
        let pack = MemoryContextPack {
            schema: PackSchema::V1, product: harw_agent_dsl::ids::DefinitionId::parse("fixture.model.context@1")?,
            version: serde_json::from_str(r#""1.0.0""#)?, target: "fixture-target".into(),
            interface: ArtifactDigest::of(&layout.interface()), implementation: ArtifactDigest::of(source),
            weights: Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(weights) },
        };
        let ir = MemoryContextIr { schema: IrSchema::V1, owner, role, layout: layout.digest()?,
            pack: pack.digest()?, review: Requirement::Required };
        let build = || MemoryContextBuild { role, owner, release: ir.digest().unwrap(),
            layout: ir.layout, target: "fixture-target", implementation: source,
            weights, storage: Storage::Embedded };
        let (i, p, l) = (serde_json::to_vec(&ir)?, serde_json::to_vec(&pack)?, serde_json::to_vec(&layout)?);
        let checked = assemble_memory_context(build(), &i, &p, &l)?;
        assert_eq!(checked.signal_profile().checked().order(), &[strand]);
        assert_eq!(checked.layout().interface(), layout.interface());
        assert_ne!(checked.signal_profile().graph().strands[0].input_schema,
                   checked.signal_profile().graph().strands[0].output_schema);
        assert!(checked.signal_profile().verify(checked.signal_profile().checked().digest(),
            checked.signal_profile().bytes()).is_ok());
        let other = if role == ContextRole::Memory { ContextRole::Dream } else { ContextRole::Memory };
        assert_eq!(assemble_memory_context(MemoryContextBuild { role: other, ..build() }, &i, &p, &l).err(), Some(LinkError::Contract));
        let changed = MemoryContextLayout { role: other, ..layout };
        assert_eq!(assemble_memory_context(build(), &i, &p, &serde_json::to_vec(&changed)?).err(), Some(LinkError::Interface));
    }
    Ok(())
}
