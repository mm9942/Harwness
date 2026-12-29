//! Synthetic, inert factory fixtures. Nothing here loads or runs a model.
use harw_agent_artifact::ArtifactDigest;
use harw_agent_compiler::model_pack::{
    Capability, CompiledComponent, Component, LinkError, ModelAbi, ModelPack, PackSchema, Storage,
    Availability, ModelIr, ModelSchema, Requirement, Weights, WorkGuard,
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

fn contract(pack: &ModelPack) -> Result<ModelIr, LinkError> {
    Ok(ModelIr {
        schema: ModelSchema::V1,
        owner: ArtifactDigest::of(b"reviewed consumer"),
        pack: pack.digest()?,
        work_advice: Requirement::Required,
        work_guard: WorkGuard::HostedTurnV1,
        memory_review: Requirement::Optional,
        context_review: Requirement::Forbidden,
        weights: Requirement::Optional,
    })
}

#[test]
fn consumer_edges_are_total_and_pinned() -> TestResult {
    let pack = fixture()?;
    let entries = [entry()];
    let ir = contract(&pack)?;
    let release = ir.digest()?;
    let compiled = ir.compile(release, &pack, TARGET, &entries, None)?;
    assert_eq!(compiled.contract(), ir);
    assert_eq!(compiled.link().digest(), pack.digest()?);
    use harw_agent_compiler::model_pack::signal_graph::StrandKind;
    assert_eq!(compiled.signal_profile().checked().order(), &[StrandKind::WorkState]);
    assert_eq!(compiled.signal_profile().graph().strands.len(), 1);
    let absent = ModelIr { memory_review: Requirement::Required, ..ir };
    let forbidden = ModelIr {
        work_advice: Requirement::Forbidden, work_guard: WorkGuard::Forbidden, ..ir
    };
    let downgrade = ModelIr { work_guard: WorkGuard::LiveClaimV1, ..ir };
    let invalid = ModelIr { work_guard: WorkGuard::Forbidden, ..ir };
    let context = ModelIr { context_review: Requirement::Required, ..ir };
    let changed = ModelIr { owner: ArtifactDigest::of(b"other consumer"), ..ir };
    let unbound = ModelIr { owner: ArtifactDigest::from_bytes([0; 32]), ..ir };
    let weighted = ModelIr { weights: Requirement::Required, ..ir };
    for (candidate, error) in [
        (absent, LinkError::Missing(Capability::MemoryReview)),
        (forbidden, LinkError::Forbidden(Capability::WorkAdvice)),
        (context, LinkError::Missing(Capability::ContextReview)),
        (unbound, LinkError::Contract),
        (invalid, LinkError::Contract),
        (weighted, LinkError::Weights),
    ] {
        assert_eq!(
            candidate.compile(candidate.digest()?, &pack, TARGET, &entries, None).err(),
            Some(error)
        );
    }
    for candidate in [changed, absent, context, weighted, forbidden, downgrade] {
        assert_eq!(
            candidate.compile(release, &pack, TARGET, &entries, None).err(),
            Some(LinkError::Contract)
        );
    }
    Ok(())
}

#[test]
fn optional_absence_is_distinct_from_null_and_unavailable() -> TestResult {
    use Availability::{Available, Disabled, NotInstalled, Unavailable, Unknown};
    use Requirement::{Forbidden, Optional, Required};
    let pack = fixture()?;
    let mut json = serde_json::to_value(&pack)?;
    assert!(json.get("weights").is_none());
    json["weights"] = serde_json::Value::Null;
    assert!(serde_json::from_value::<ModelPack>(json).is_err());
    let json = serde_json::to_value(contract(&pack)?)?;
    for key in ["schema", "owner", "pack", "work_advice", "work_guard", "memory_review", "context_review", "weights"] {
        let mut candidate = json.clone();
        candidate.as_object_mut().ok_or("IR object")?.remove(key);
        assert!(serde_json::from_value::<ModelIr>(candidate.clone()).is_err());
        candidate[key] = serde_json::Value::Null;
        assert!(serde_json::from_value::<ModelIr>(candidate).is_err());
    }
    for requirement in [Forbidden, Optional, Required] {
        for demand in [false, true] {
            for state in [Unknown, Unavailable, Disabled] {
                assert_eq!(requirement.resolve(demand, state), Err(state));
            }
            assert_eq!(requirement.resolve(demand, Available),
                if requirement == Forbidden { Err(Available) } else { Ok(true) });
            assert_eq!(requirement.resolve(demand, NotInstalled),
                if demand || requirement == Required { Err(NotInstalled) } else { Ok(false) });
        }
    }
    Ok(())
}

#[test]
fn each_abi_requires_its_own_provider_and_interface() -> TestResult {
    let mut pack = fixture()?;
    let mut entries = vec![entry()];
    for (abi, capability, bytes) in [
        (ModelAbi::RecallMetadataV1, Capability::MemoryReview, &b"recall interface"[..]),
        (ModelAbi::SessionContextV1, Capability::ContextReview, &b"context interface"[..]),
    ] {
        let implementation = ArtifactDigest::of(bytes);
        entries.push(Entry { abi, interface: bytes, implementation, factory: never_called });
        pack.components.push(Component {
            capability, abi, interface: ArtifactDigest::of(bytes), implementation,
        });
    }
    let ir = ModelIr {
        memory_review: Requirement::Required,
        context_review: Requirement::Required,
        ..contract(&pack)?
    };
    let release = ir.digest()?;
    let compiled = ir.compile(release, &pack, TARGET, &entries, None)?;
    use harw_agent_compiler::model_pack::signal_graph::{StrandKind, Processing};
    let profile = compiled.signal_profile();
    assert_eq!(profile.checked().order(), &[StrandKind::Relevance, StrandKind::Recall, StrandKind::WorkState]);
    assert_eq!(profile.graph().strands.len(), 3);
    assert!(profile.graph().strands.iter().all(|s| s.inputs.is_empty()));
    assert!(profile.graph().strands.iter().all(|s| s.binding.is_some_and(|b| b.processing == Processing::Unspecified)));
    assert_eq!(profile.graph().strands.iter().map(|s| s.input_schema).collect::<std::collections::BTreeSet<_>>().len(), 3);
    assert!(profile.verify(profile.checked().digest(), profile.bytes()).is_ok());
    assert!(profile.verify(profile.checked().digest(), b"{}").is_err());
    for index in 0..entries.len() {
        let original = entries[index].interface;
        entries[index].interface = b"substitution";
        assert_eq!(
            ir.compile(release, &pack, TARGET, &entries, None).err(),
            Some(LinkError::Interface)
        );
        entries[index].interface = original;
        let original = entries[index].implementation;
        entries[index].implementation = ArtifactDigest::from_bytes([0; 32]);
        assert_eq!(
            ir.compile(release, &pack, TARGET, &entries, None).err(),
            Some(LinkError::Implementation)
        );
        entries[index].implementation = original;
    }
    Ok(())
}

mod hosted {
    use super::*;
    use harw_agent_compiler::model_pack::{
        MAX_MODEL_HOST_BYTES, MAX_MODEL_IR_BYTES, MAX_MODEL_PACK_BYTES,
        MAX_MODEL_WEIGHTS_BYTES, WORK_INTERFACE_V1, assemble_hosted_product,
    };

    const SOURCE: &[u8] = b"// inert source for byte preflight only";

    fn product(source: &[u8], data: &[u8]) -> Result<(ModelIr, ModelPack), Box<dyn std::error::Error>> {
        let mut pack = fixture()?;
        pack.components[0].interface = ArtifactDigest::of(WORK_INTERFACE_V1);
        pack.components[0].implementation = ArtifactDigest::of(source);
        pack.weights = Some(Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(data) });
        Ok((contract(&pack)?, pack))
    }

    #[test]
    fn operator_check_binds_real_uia_without_build_or_install() -> TestResult {
        use harw_agent_compiler::{
            AgentCommand, AgentInput, CommandContext, Compiler, CompilerEnv, CompilerOptions,
            ProcessProbe, commands::BuildArgs, run_command, testing::EchoStub, uia::native_binary_name,
        };
        use std::fs;
        harw_registry_defaults::compiler_defaults::install();
        let root = tempfile::tempdir()?;
        let src = root.path();
        let env = CompilerEnv::isolated(src.join("home"), src.to_path_buf());
        let definition = env.home.join("agents/example");
        fs::create_dir_all(&definition)?;
        fs::write(definition.join("definition.toml"), r#"schema = "harwness.agent/v1"
id = "user.agent.example@1"
version = "1.0.0"
role = "user-interface"
specialization = "terminal-ui"
name = "Example"
"#)?;
        let opts = CompilerOptions {
            binary_name: Some(native_binary_name(None, "example")),
            target: Some(TARGET.into()),
            ..CompilerOptions::default()
        };
        let compiled = Compiler::new(env.clone(), opts)?
            .compile_input(&AgentInput::Name("example".to_owned()))?;
        // A separate product checks the already compiled owner bytes only.
        // No release or ABI is inherited from the Work product below.
        {
            use harw_agent_compiler::{
                backend::native::check_relation_product,
                model_pack::{
                    relation_pack::{RelationAbi, RelationIr, RelationPack, RelationSchema, relation_interface},
                    relations::RelationLayout,
                },
            };
            let folder = src.join("direct-context");
            fs::create_dir(&folder)?;
            let wire = include_bytes!("fixtures/direct-context-layout.json");
            let layout = RelationLayout::decode(wire)?.digest()?;
            let base = fixture()?;
            let manifest = RelationPack {
                abi: RelationAbi::DirectContextV1,
                product: base.product, version: base.version, target: TARGET.into(),
                interface: ArtifactDigest::of(&relation_interface(layout)),
                implementation: ArtifactDigest::of(SOURCE),
                weights: Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(DATA) },
            };
            let contract = RelationIr {
                schema: RelationSchema::V1, owner: compiled.artifact.digest(),
                layout, pack: manifest.digest()?, review: Requirement::Required,
            };
            let pin = contract.digest()?.to_hex();
            fs::write(folder.join("agent.harwa"), compiled.artifact.to_bytes())?;
            fs::write(folder.join("model-ir.json"), serde_json::to_vec(&contract)?)?;
            fs::write(folder.join("model-pack.json"), serde_json::to_vec(&manifest)?)?;
            fs::write(folder.join("layout.json"), wire)?;
            fs::write(folder.join("host.rs"), SOURCE)?;
            fs::write(folder.join("weights.bin"), DATA)?;
            let read = || check_relation_product(&folder, &pin, &layout.to_hex(), TARGET);
            let report = read()?;
            assert_eq!(report["owner"], serde_json::to_value(contract.owner)?);
            assert_eq!(report["signal_strands"], serde_json::json!(["relevance"]));
            assert_ne!(report["signal_graph"], serde_json::Value::Null);
            assert_eq!(report["factory_verified"], false);
            assert_eq!(report["activated"], false);
            assert!(check_relation_product(&folder, &pin, &pin, TARGET).is_err());
            fs::write(folder.join("agent.harwa"), SOURCE)?;
            assert!(read().is_err());
        }
        let (mut ir, pack) = product(SOURCE, DATA)?;
        ir.owner = compiled.artifact.digest();
        let pin = ir.digest()?.to_hex();
        let dir = src.join("harw-native-work-product");
        fs::create_dir(&dir)?;
        fs::create_dir(src.join("harw-cli"))?;
        fs::write(src.join("Cargo.toml"), "")?;
        fs::write(src.join("harw-cli/Cargo.toml"), "")?;
        fs::write(dir.join("model-ir.json"), serde_json::to_vec(&ir)?)?;
        fs::write(dir.join("model-pack.json"), serde_json::to_vec(&pack)?)?;
        fs::write(dir.join("host.rs"), SOURCE)?;
        fs::write(dir.join("weights.bin"), DATA)?;

        let mut progress = |_: &str| {};
        let mut ctx = CommandContext {
            env: env.clone(), probe: &ProcessProbe, case_runner: &EchoStub, progress: &mut progress,
        };
        let mut check = || run_command(&mut ctx, AgentCommand::Build(BuildArgs {
            target: "example".into(), target_triple: Some(TARGET.into()), native: true,
            harw_src: Some(src.to_path_buf()), work_release: Some(pin.clone()),
            check_work_product: true, ..BuildArgs::default()
        }));
        let output = check();
        if std::env::var_os("HARW_NATIVE_WORK_RELEASE").is_some_and(|p| p != pin.as_str()) {
            assert_ne!(output.exit_code, 0);
        } else {
            assert_eq!(output.exit_code, 0, "{}", output.text);
            assert_eq!(output.json["owner"], serde_json::to_value(ir.owner)?);
            assert_eq!(output.json["built"], false);
            assert_eq!(output.json["activated"], false);
            fs::write(dir.join("weights.bin"), SOURCE)?;
            assert_ne!(check().exit_code, 0);
        }
        assert!(!env.bin_dir().exists() && !env.build_cache_dir().exists());
        Ok(())
    }

    #[test]
    fn checked_product_retains_original_buffers_and_rejects_replaced_inputs() -> TestResult {
        let (ir, pack) = product(SOURCE, DATA)?;
        let release = ir.digest()?;
        let owner = ArtifactDigest::of(b"reviewed consumer");
        let i = serde_json::to_vec_pretty(&ir)?;
        let p = serde_json::to_vec_pretty(&pack)?;
        let checked = assemble_hosted_product(release, owner, TARGET, &i, &p, SOURCE, DATA)?;
        assert_eq!(checked.ir(), &ir);
        assert_eq!(checked.pack(), &pack);
        assert_eq!(checked.release(), release);
        assert_eq!(checked.owner(), owner);
        assert_eq!(checked.target(), TARGET);
        assert!(std::ptr::eq(checked.ir_bytes(), i.as_slice()));
        assert!(std::ptr::eq(checked.pack_bytes(), p.as_slice()));
        assert_eq!(checked.host(), SOURCE);
        assert_eq!(checked.weights(), DATA);
        let compact = serde_json::to_vec(&ir)?;
        let manifest = serde_json::to_vec(&pack)?;
        let again = assemble_hosted_product(release, owner, TARGET, &compact, &manifest, SOURCE, DATA)?;
        assert_eq!(again.ir(), checked.ir());
        assert_eq!(again.pack(), checked.pack());
        let other = ArtifactDigest::of(b"foreign");
        let changed_ir = serde_json::to_vec(&ModelIr { owner: other, ..ir })?;
        let changed_pack = serde_json::to_vec(&ModelPack { target: "other".into(), ..pack })?;
        for (r, o, target, contract, provider, source, data, expected) in [
            (other, owner, TARGET, &i, &p, SOURCE, DATA, LinkError::Contract),
            (release, other, TARGET, &i, &p, SOURCE, DATA, LinkError::Contract),
            (release, owner, "other", &i, &p, SOURCE, DATA, LinkError::Target),
            (release, other, TARGET, &changed_ir, &p, SOURCE, DATA, LinkError::Contract),
            (release, owner, TARGET, &i, &changed_pack, SOURCE, DATA, LinkError::Manifest),
            (release, owner, TARGET, &i, &p, DATA, DATA, LinkError::Implementation),
            (release, owner, TARGET, &i, &p, SOURCE, SOURCE, LinkError::Weights),
        ] {
            assert_eq!(assemble_hosted_product(r, o, target, contract, provider, source, data).err(),
                Some(expected));
        }
        Ok(())
    }

    #[test]
    fn hosted_selection_demands_provider_and_weights_but_no_unrelated_optional_edges() -> TestResult {
        use Requirement::{Forbidden, Optional, Required};
        let (ir, pack) = product(SOURCE, DATA)?;
        let manifest = serde_json::to_vec(&pack)?;
        for work_advice in [Optional, Required] {
            for weights in [Optional, Required] {
                let candidate = ModelIr { work_advice, weights, ..ir };
                let bytes = serde_json::to_vec(&candidate)?;
                let release = candidate.digest()?;
                let linked = assemble_hosted_product(release, ir.owner, TARGET, &bytes, &manifest, SOURCE, DATA)?;
                assert_eq!(linked.ir().work_advice, work_advice);
                assert_eq!(linked.ir().weights, weights);
                assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, &bytes, &manifest, SOURCE, &[]).err(),
                    Some(LinkError::Weights));
                assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, &bytes, &manifest, &[], DATA).err(),
                    Some(LinkError::Implementation));
            }
        }
        for (candidate, error) in [
            (ModelIr { work_advice: Forbidden, ..ir }, LinkError::Contract),
            (ModelIr { weights: Forbidden, ..ir }, LinkError::Contract),
            (ModelIr { work_guard: WorkGuard::LiveClaimV1, ..ir }, LinkError::Contract),
            (ModelIr { memory_review: Required, ..ir }, LinkError::Missing(Capability::MemoryReview)),
            (ModelIr { context_review: Required, ..ir }, LinkError::Missing(Capability::ContextReview)),
        ] {
            assert_eq!(assemble_hosted_product(candidate.digest()?, ir.owner, TARGET,
                &serde_json::to_vec(&candidate)?, &manifest, SOURCE, DATA).err(), Some(error));
        }
        Ok(())
    }

    #[test]
    fn duplicate_fields_positional_arrays_and_null_cannot_share_release() -> TestResult {
        let (ir, pack) = product(SOURCE, DATA)?;
        let release = ir.digest()?;
        let i = serde_json::to_vec(&ir)?;
        let p = serde_json::to_vec(&pack)?;
        let duplicate = format!(r#"{{"owner":"{}",{}"#, ir.owner, &std::str::from_utf8(&i)?[1..]);
        let positional = serde_json::to_vec(&(ir.schema, ir.owner, ir.pack, ir.work_advice,
            ir.work_guard, ir.memory_review, ir.context_review, ir.weights))?;
        for bytes in [duplicate.as_bytes(), positional.as_slice(), b"null", b""] {
            assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, bytes, &p, SOURCE, DATA).err(),
                Some(LinkError::Contract));
        }
        let entry = pack.components[0];
        let weights = pack.weights.ok_or("fixture weights")?;
        let duplicate = format!(r#"{{"target":"{TARGET}",{}"#, &std::str::from_utf8(&p)?[1..]);
        let mut component_array = serde_json::to_value(&pack)?;
        component_array["components"][0] = serde_json::json!([
            entry.capability, entry.abi, entry.interface, entry.implementation
        ]);
        let mut weight_array = serde_json::to_value(&pack)?;
        weight_array["weights"] = serde_json::json!([weights.storage, weights.digest]);
        let mut null = serde_json::to_value(&pack)?;
        null["weights"] = serde_json::Value::Null;
        for bytes in [duplicate.into_bytes(), serde_json::to_vec(&component_array)?,
                      serde_json::to_vec(&weight_array)?, serde_json::to_vec(&null)?, vec![]] {
            assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, &i, &bytes, SOURCE, DATA).err(),
                Some(LinkError::Manifest));
        }
        Ok(())
    }

    #[test]
    fn embedded_limits_are_inclusive_and_invalid_source_is_not_a_product() -> TestResult {
        let mut payload = vec![b'x'; MAX_MODEL_HOST_BYTES.max(MAX_MODEL_WEIGHTS_BYTES) + 1];
        payload[..2].copy_from_slice(b"//");
        let source = &payload[..MAX_MODEL_HOST_BYTES];
        let data = &payload[..MAX_MODEL_WEIGHTS_BYTES];
        let (ir, pack) = product(source, data)?;
        let release = ir.digest()?;
        let mut i = serde_json::to_vec(&ir)?;
        let mut p = serde_json::to_vec(&pack)?;
        i.resize(MAX_MODEL_IR_BYTES + 1, b' ');
        p.resize(MAX_MODEL_PACK_BYTES + 1, b' ');
        let contract = &i[..MAX_MODEL_IR_BYTES];
        let manifest = &p[..MAX_MODEL_PACK_BYTES];
        assemble_hosted_product(release, ir.owner, TARGET, contract, manifest, source, data)?;
        for (a, b, c, d, expected) in [
            (i.as_slice(), manifest, source, data, LinkError::Contract),
            (contract, p.as_slice(), source, data, LinkError::Manifest),
            (contract, manifest, &payload[..MAX_MODEL_HOST_BYTES + 1], data, LinkError::Implementation),
            (contract, manifest, source, &payload[..MAX_MODEL_WEIGHTS_BYTES + 1], LinkError::Weights),
        ] {
            assert_eq!(assemble_hosted_product(release, ir.owner, TARGET, a, b, c, d).err(), Some(expected));
        }
        for invalid in [&b"\xff"[..], b" \n", b"a\0b"] {
            let (ir, pack) = product(invalid, DATA)?;
            assert_eq!(assemble_hosted_product(ir.digest()?, ir.owner, TARGET,
                &serde_json::to_vec(&ir)?, &serde_json::to_vec(&pack)?, invalid, DATA).err(),
                Some(LinkError::Implementation));
        }
        Ok(())
    }
}

#[test]
fn separate_relation_release_checks_owner_layout_constructor_and_payload() -> TestResult {
    use harw_agent_compiler::model_pack::{
        relation_pack::{RelationAbi, RelationBuild, RelationIr, RelationPack, RelationSchema,
                        assemble_relations, relation_interface},
        relations::RelationLayout,
    };
    // Existing inert fixture buffers only. No constructor is executed.
    let wire = include_bytes!("fixtures/direct-context-layout.json");
    let layout = RelationLayout::decode(wire)?.digest()?;
    let base = fixture()?;
    let pack = RelationPack {
        abi: RelationAbi::DirectContextV1,
        product: base.product.clone(),
        version: base.version.clone(),
        target: TARGET.into(),
        interface: ArtifactDigest::of(&relation_interface(layout)),
        implementation: ArtifactDigest::of(INTERFACE),
        weights: Weights { storage: Storage::Embedded, digest: ArtifactDigest::of(DATA) },
    };
    let owner = ArtifactDigest::of(b"fixture owner");
    let ir = RelationIr {
        schema: RelationSchema::V1, owner, layout, pack: pack.digest()?, review: Requirement::Required,
    };
    let release = ir.digest()?;
    let build = || RelationBuild {
        owner, release, reviewed_layout: layout, target: TARGET,
        implementation: INTERFACE, storage: Storage::Embedded, weights: DATA,
    };
    let bytes = serde_json::to_vec(&ir)?;
    let manifest = serde_json::to_vec(&pack)?;
    let checked = assemble_relations(build(), &bytes, &manifest, wire)?;
    assert_eq!(checked.layout().digest(), layout);
    assert_eq!(checked.owner(), owner);
    assert_eq!(checked.weights(), DATA);
    use harw_agent_compiler::model_pack::signal_graph::{StrandKind, HostBudget, HostBudgetKind, BudgetPolicy};
    let profile = checked.signal_profile();
    assert_eq!(profile.checked().order(), &[StrandKind::Relevance]);
    assert_eq!(profile.graph().strands[0].budget, BudgetPolicy::Inherited(HostBudget {
        inherit: HostBudgetKind::DirectContextReviewV1,
    }));
    assert_ne!(profile.graph().strands[0].input_schema, profile.graph().strands[0].output_schema);
    assert!(profile.verify(profile.checked().digest(), profile.bytes()).is_ok());
    assert!(profile.verify(owner, profile.bytes()).is_err());
    assert!(serde_json::from_slice::<ModelPack>(&manifest).is_err());
    assert!(serde_json::from_slice::<ModelIr>(&bytes).is_err());
    for (changed, error) in [
        (RelationBuild { owner: layout, ..build() }, LinkError::Contract),
        (RelationBuild { release: owner, ..build() }, LinkError::Contract),
        (RelationBuild { reviewed_layout: owner, ..build() }, LinkError::Interface),
        (RelationBuild { target: "other", ..build() }, LinkError::Target),
        (RelationBuild { implementation: DATA, ..build() }, LinkError::Implementation),
        (RelationBuild { weights: &[], ..build() }, LinkError::Weights),
        (RelationBuild { storage: Storage::External, ..build() }, LinkError::Weights),
    ] {
        assert_eq!(assemble_relations(changed, &bytes, &manifest, wire).err(), Some(error));
    }
    let mut swapped = pack.clone();
    swapped.interface = ArtifactDigest::of(harw_agent_compiler::model_pack::WORK_INTERFACE_V1);
    let incompatible = RelationIr { pack: swapped.digest()?, ..ir.clone() };
    let selected = RelationBuild { release: incompatible.digest()?, ..build() };
    assert_eq!(assemble_relations(selected, &serde_json::to_vec(&incompatible)?,
        &serde_json::to_vec(&swapped)?, wire).err(), Some(LinkError::Interface));
    let forbidden = RelationIr { review: Requirement::Forbidden, ..ir };
    let blocked = RelationBuild { release: forbidden.digest()?, ..build() };
    assert_eq!(assemble_relations(blocked, &serde_json::to_vec(&forbidden)?,
        &manifest, wire).err(), Some(LinkError::Contract));
    Ok(())
}
