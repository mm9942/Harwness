//! Synthetic, inert factory fixtures. Nothing here loads or runs a model.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{
    Capability, CompiledComponent, Component, LinkError, ModelAbi, ModelPack, PackSchema, Storage,
    Weights,
};
use harw_agent_dsl::ids::DefinitionId;

type TestResult = Result<(), Box<dyn std::error::Error>>;
type Entry = CompiledComponent<(), ()>;

const TARGET: &str = "x86_64-unknown-linux-gnu";
const INTERFACE: &[u8] = b"synthetic work advice input and output v1";
const DATA: &[u8] = b"synthetic immutable weights";

fn never_called(_: ()) {
    panic!("linking must not invoke a factory");
}

fn entry() -> Entry {
    Entry {
        abi: ModelAbi::WorkStateV1,
        interface: INTERFACE,
        implementation: ArtifactDigest::of(b"synthetic build A"),
        factory: never_called,
    }
}

fn fixture() -> Result<ModelPack, Box<dyn std::error::Error>> {
    Ok(ModelPack {
        schema: PackSchema::V1,
        product: DefinitionId::parse("fixture.model.advice@1")?,
        version: serde_json::from_str(r#""1.2.3""#)?,
        target: TARGET.into(),
        components: vec![Component {
            capability: Capability::WorkAdvice,
            abi: ModelAbi::WorkStateV1,
            interface: ArtifactDigest::of(INTERFACE),
            implementation: entry().implementation,
        }],
        weights: None,
    })
}

#[test]
fn code_only_and_exact_weight_sources() -> TestResult {
    let mut pack = fixture()?;
    let entries = [entry()];
    let code_pin = pack.digest()?;
    let link = pack.link(code_pin, TARGET, &entries, None)?;
    assert_eq!(link.digest(), code_pin);
    assert!(link.component(Capability::WorkAdvice).is_some());
    assert!(link.component(Capability::MemoryReview).is_none());
    assert!(link.weights().is_none());
    assert_eq!(
        pack.link(code_pin, TARGET, &entries, Some((Storage::Embedded, DATA)))
            .err(),
        Some(LinkError::Weights)
    );
    for storage in [Storage::Embedded, Storage::External] {
        pack.weights = Some(Weights {
            storage,
            digest: ArtifactDigest::of(DATA),
        });
        let pin = pack.digest()?;
        assert_ne!(pin, code_pin);
        let link = pack.link(pin, TARGET, &entries, Some((storage, DATA)))?;
        assert_eq!(link.weights(), Some((storage, DATA)));
        let wrong = if storage == Storage::Embedded {
            Storage::External
        } else {
            Storage::Embedded
        };
        for supplied in [
            None,
            Some((wrong, DATA)),
            Some((storage, &b""[..])),
            Some((storage, &b"changed"[..])),
        ] {
            assert_eq!(
                pack.link(pin, TARGET, &entries, supplied).err(),
                Some(LinkError::Weights)
            );
        }
    }
    Ok(())
}

#[test]
fn pins_are_independent_of_the_manifest() -> TestResult {
    let mut pack = fixture()?;
    let pin = pack.digest()?;
    let mut actual = entry();
    actual.interface = b"other";
    assert_eq!(
        pack.link(pin, TARGET, &[actual], None).err(),
        Some(LinkError::Interface)
    );
    let mut actual = entry();
    actual.implementation = ArtifactDigest::of(b"synthetic build B");
    assert_eq!(
        pack.link(pin, TARGET, &[actual], None).err(),
        Some(LinkError::Implementation)
    );
    assert_eq!(
        pack.link(pin, "another-target", &[entry()], None).err(),
        Some(LinkError::Target)
    );
    pack.version = serde_json::from_str(r#""1.2.4""#)?;
    assert_eq!(
        pack.link(pin, TARGET, &[entry()], None).err(),
        Some(LinkError::Manifest)
    );
    pack.product.major = 9;
    assert_eq!(
        pack.link(pack.digest()?, TARGET, &[entry()], None).err(),
        Some(LinkError::Product)
    );
    Ok(())
}

#[test]
fn no_cross_component_substitution_or_unsupported_capabilities() -> TestResult {
    let mut pack = fixture()?;
    let pin = pack.digest()?;
    let empty: [Entry; 0] = [];
    assert_eq!(
        pack.link(pin, TARGET, &empty, None).err(),
        Some(LinkError::Components)
    );
    assert_eq!(
        pack.link(pin, TARGET, &[entry(), entry()], None).err(),
        Some(LinkError::Components)
    );
    pack.components[0].capability = Capability::MemoryReview;
    assert_eq!(
        pack.link(pack.digest()?, TARGET, &[entry()], None).err(),
        Some(LinkError::Abi)
    );
    pack.components[0].abi = ModelAbi::RecallMetadataV1;
    assert_eq!(
        pack.link(pack.digest()?, TARGET, &[entry()], None).err(),
        Some(LinkError::Components)
    );
    pack.components.clear();
    assert_eq!(
        pack.link(pack.digest()?, TARGET, &empty, None).err(),
        Some(LinkError::Components)
    );
    let mut pack = fixture()?;
    pack.components.push(pack.components[0]);
    assert_eq!(
        pack.link(pack.digest()?, TARGET, &[entry(), entry()], None)
            .err(),
        Some(LinkError::Components)
    );
    let review = Entry {
        abi: ModelAbi::RecallMetadataV1,
        interface: b"synthetic recall review",
        implementation: ArtifactDigest::of(b"synthetic build B"),
        factory: never_called,
    };
    pack.components[1] = Component {
        abi: review.abi,
        capability: Capability::MemoryReview,
        interface: ArtifactDigest::of(review.interface),
        implementation: review.implementation,
    };
    let entries = [review, entry()];
    let link = pack.link(pack.digest()?, TARGET, &entries, None)?;
    assert!(link.component(Capability::MemoryReview).is_some());
    pack.components[0].interface = pack.components[1].interface;
    assert_eq!(
        pack.link(pack.digest()?, TARGET, &entries, None).err(),
        Some(LinkError::Interface)
    );
    Ok(())
}

#[test]
fn unknown_schema_privileges_and_state_are_rejected_on_decode() -> TestResult {
    let pack = fixture()?;
    let json = serde_json::to_value(&pack)?;
    assert_eq!(serde_json::from_value::<ModelPack>(json.clone())?, pack);
    for key in ["rights", "owner", "session", "state", "factory"] {
        let mut candidate = json.clone();
        candidate[key] = true.into();
        assert!(serde_json::from_value::<ModelPack>(candidate).is_err());
    }
    let mut candidate = json.clone();
    candidate["components"][0]["tools"] = true.into();
    assert!(serde_json::from_value::<ModelPack>(candidate).is_err());
    let mut candidate = json.clone();
    candidate["components"][0]["abi"] = "work-state-v99".into();
    assert!(serde_json::from_value::<ModelPack>(candidate).is_err());
    let mut candidate = json;
    candidate["schema"] = "harwness.model-pack/v2".into();
    assert!(serde_json::from_value::<ModelPack>(candidate).is_err());
    Ok(())
}
