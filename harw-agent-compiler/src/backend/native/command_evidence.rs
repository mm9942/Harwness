//! Prepare the distinct embedded CommandEvidenceEncoding product without
//! consulting ambient Work releases, invoking Cargo, or installing a binary.
use super::*;
use crate::model_pack::{
    MAX_MODEL_HOST_BYTES,MAX_MODEL_IR_BYTES,MAX_MODEL_PACK_BYTES,MAX_MODEL_WEIGHTS_BYTES,
    Storage,advisory_pack::{AdviceBuild,CommandEvidenceBudgetSpec,Purpose,assemble_advice},
    signal_planes::Plane,
};
use std::io::Write as _;

struct Product {
    release:ArtifactDigest,
    partition:ArtifactDigest,
    owner:ArtifactDigest,
    target:String,
    budget:CommandEvidenceBudgetSpec,
    graph_pin:ArtifactDigest,
    graph:Vec<u8>,
    ir:Vec<u8>,
    pack:Vec<u8>,
    source:Vec<u8>,
    weights:Vec<u8>,
    spec:NativeSpec,
    checks:IrChecks,
}

fn read(root:&Path,release:ArtifactDigest,partition:ArtifactDigest,target:&str,
    home:&str,harw_src:&Path)->Result<Product,CompileError> {
    let bad=|message:&str|CompileError::Other(message.to_owned());
    if !std::fs::symlink_metadata(root)
        .map_err(CompileError::io("inspect command evidence product"))?.is_dir() {
        return Err(bad("expected a local command evidence product directory"));
    }
    if target.trim().is_empty() || target.len()>256 || target.trim()!=target
        || !target.bytes().all(|b|b.is_ascii_alphanumeric() || matches!(b,b'-'|b'_')) {
        return Err(bad("invalid explicit target triple"));
    }
    let bytes=product_file(root,NATIVE_ARTIFACT_FILE,harw_agent_artifact::MAX_ARTIFACT_LEN)?;
    let artifact=Artifact::from_bytes(&bytes).map_err(|_|bad("invalid encoder consumer artifact"))?;
    let bundle=Bundle::from_artifact(&artifact).map_err(|_|bad("invalid encoder consumer bundle"))?;
    if bundle.header.ir.get("role").and_then(serde_json::Value::as_str)!=Some("user-interface")
        || bundle.header.transport.is_some_and(|t|t.profile!=TransportProfile::Offline) {
        return Err(bad("command evidence requires a local UIA"));
    }
    NativeWorkProduct::check_launch(Some(home),&bundle.header.ir)?;
    let root_id=&bundle.header.root;
    if root_id.len()>256 || !root_id.bytes().all(|b|b.is_ascii_alphanumeric()||matches!(b,b'.'|b'-'|b'_'|b'@'))
        || bundle.header.ir.get("id").and_then(serde_json::Value::as_str)!=Some(root_id.as_str()) {
        return Err(bad("invalid native consumer identity"));
    }
    let definition=harw_agent_dsl::ids::DefinitionId::parse(root_id).map_err(|_|bad("invalid native consumer id"))?;
    let version:harw_agent_dsl::ids::Version=serde_json::from_value(
        bundle.header.ir.get("version").cloned().ok_or_else(||bad("missing consumer version"))?
    ).map_err(|_|bad("invalid native consumer version"))?;
    let version_text=version.0.to_string();
    if definition.to_string()!=*root_id || u64::from(definition.major)!=version.0.major
        || bundle.header.ir.get("version").and_then(serde_json::Value::as_str)!=Some(version_text.as_str()) {
        return Err(bad("noncanonical or incompatible native consumer identity"));
    }
    if harw_src.as_os_str().is_empty() { return Err(bad("explicit harw source checkout required")); }
    let harw_src=std::fs::canonicalize(harw_src).map_err(CompileError::io("resolve explicit harw source"))?;
    if !harw_src.join("Cargo.toml").is_file() || !harw_src.join("harw-cli/Cargo.toml").is_file() {
        return Err(bad("explicit harw source checkout required"));
    }
    let ir=product_file(root,"model-ir.json",MAX_MODEL_IR_BYTES)?;
    let pack=product_file(root,"model-pack.json",MAX_MODEL_PACK_BYTES)?;
    let source=product_file(root,"host.rs",MAX_MODEL_HOST_BYTES)?;
    let weights=product_file(root,"weights.bin",MAX_MODEL_WEIGHTS_BYTES)?;
    let owner=artifact.digest();
    let checked=assemble_advice(AdviceBuild {
        purpose:Purpose::CommandEvidenceEncoding,plane:Plane::InternalSystem,owner,partition,release,
        target,implementation:&source,weights:&weights,storage:Storage::Embedded,
    },&ir,&pack).map_err(|error|CompileError::Other(error.to_string()))?;
    let budget=checked.command_budget().ok_or_else(||bad("missing reviewed command evidence budget"))?;
    let graph=checked.signal_profile().bytes().to_vec();
    let graph_pin=checked.signal_profile().checked().digest();
    checked.signal_profile().verify(graph_pin,&graph).map_err(|error|CompileError::Other(error.to_string()))?;
    let spec=NativeSpec {
        flavor:NativeFlavor::Harw,
        binary:crate::uia::native_binary_name(None,&definition.name).replace('.',"-"),
        definition_id:root_id.to_owned(),home_name:Some(home.to_owned()),version:version_text,
        harw_src,features:BTreeSet::new(),transport:bundle.header.transport.map(|t|t.profile),artifact:bytes,
    };
    Ok(Product { release,partition,owner,target:target.to_owned(),budget,graph_pin,graph,
        ir,pack,source,weights,spec,checks:IrChecks::of(&bundle) })
}

impl Product {
    fn crate_files(&self)->NativeCrate {
        let spec=&self.spec;
        let home=spec.home_name.as_deref().expect("checked named home");
        let main=format!(r#"//! Explicit local command-evidence product, not an ordinary UIA binary.
#![forbid(unsafe_code)]
{decoder}
mod command_evidence_host;
const _: harw_cli::native_command_evidence_entry::CommandEvidenceHost = command_evidence_host::run;
{registration}fn main() -> std::process::ExitCode {{
{verification}
    harw_cli::native_command_evidence_entry::run_compiled_command_evidence_product(
        include_bytes!("../agent.harwa"),
        harw_cli::HomeChoice::Named({home:?}),
        harw_cli::native_command_evidence_entry::CompiledCommandEvidenceInput {{
            release: harw_agent_artifact::ArtifactDigest::from_bytes({release:?}),
            partition: harw_agent_artifact::ArtifactDigest::from_bytes({partition:?}),
            target: {target:?},
            ir: include_bytes!("../model-ir.json"),
            pack: include_bytes!("../model-pack.json"),
            source: include_bytes!("command_evidence_host.rs"),
            weights: include_bytes!("../weights.bin"),
            signal_graph: harw_agent_artifact::ArtifactDigest::from_bytes({graph:?}),
            signal_graph_bytes: include_bytes!("../signal-graph.json"),
            host: command_evidence_host::run,
        }}
    )
}}
"#,decoder=decoder_source_check(self.checks),registration=native_registration(spec),
            verification=native_verification(),release=self.release.as_bytes(),
            partition=self.partition.as_bytes(),target=self.target,graph=self.graph_pin.as_bytes());
        let target_check=format!(
            "fn main() {{ assert_eq!(std::env::var(\"TARGET\").as_deref(), Ok({:?})); }}\n",
            self.target
        );
        NativeCrate { package:spec.binary.clone(),files:vec![
            ("Cargo.toml".into(),harw_cargo_toml(spec,&spec.binary,self.checks,NativeProductKind::CommandEvidence).into_bytes()),
            ("src/main.rs".into(),main.into_bytes()),
            (NATIVE_ARTIFACT_FILE.into(),spec.artifact.clone()),
            ("build.rs".into(),target_check.into_bytes()),
            ("src/command_evidence_host.rs".into(),self.source.clone()),
            ("model-ir.json".into(),self.ir.clone()),
            ("model-pack.json".into(),self.pack.clone()),
            ("weights.bin".into(),self.weights.clone()),
            ("signal-graph.json".into(),self.graph.clone()),
        ] }
    }
}

/// Read the independently selected product, then optionally generate a new
/// standalone native crate. Existing directories/files are never replaced.
/// No toolchain or environment-based Work selection is consulted, and a
/// generated crate is not an installed or validated running binary.
pub fn prepare_command_evidence_product(root:&Path,release:&str,partition:&str,
    target:&str,home:&str,harw_src:&Path,output:Option<&Path>)
    ->Result<serde_json::Value,CompileError> {
    let product=read(root,release_pin(release)?,release_pin(partition)?,target,home,harw_src)?;
    if let Some(output)=output {
        let mut files=product.crate_files().files;
        // Only fixed inputs from the explicitly chosen checkout, exactly
        // as in native build generation. Read before creating the output.
        for name in ["rust-toolchain.toml","Cargo.lock"] {
            match std::fs::symlink_metadata(product.spec.harw_src.join(name)) {
                Ok(_)=>files.push((name.into(),product_file(&product.spec.harw_src,name,MAX_MODEL_HOST_BYTES)?)),
                Err(error) if error.kind()==std::io::ErrorKind::NotFound=>{},
                Err(error)=>return Err(CompileError::io(format!("inspect {name}"))(error)),
            }
        }
        std::fs::create_dir(output).map_err(CompileError::io(format!("create new {}",output.display())))?;
        for (name,bytes) in files {
            let path=output.join(&name);
            if let Some(parent)=path.parent() {
                std::fs::create_dir_all(parent).map_err(CompileError::io(format!("create {}",parent.display())))?;
            }
            let mut file=std::fs::OpenOptions::new().write(true).create_new(true).open(&path)
                .map_err(CompileError::io(format!("create {}",path.display())))?;
            file.write_all(&bytes).map_err(CompileError::io(format!("write {}",path.display())))?;
        }
    }
    Ok(serde_json::json!({
        "owner":product.owner,"partition":product.partition,"release":product.release,
        "target":product.target,"binary":product.spec.binary,"home":product.spec.home_name,
        "command_budget":product.budget,"signal_graph":product.graph_pin,
        "weight_bytes":product.weights.len(),"host_bytes":product.source.len(),
        "generated":output.is_some(),"output":output,"host_verified":false,"built":false,"activated":false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model_pack::{Requirement,Weights,
        advisory_pack::{AdviceIr,AdvicePack,IrSchema,PackSchema}};
    #[test]
    fn exact_product_generates_own_entry_without_build_or_implicit_weight() -> Result<(),Box<dyn std::error::Error>> {
        let dir=tempfile::tempdir()?;
        let root=dir.path().join("input");
        let checkout=dir.path().join("src");
        std::fs::create_dir(&root)?;
        std::fs::create_dir_all(checkout.join("harw-cli"))?;
        std::fs::write(checkout.join("Cargo.toml"),b"[workspace]")?;
        std::fs::write(checkout.join("harw-cli/Cargo.toml"),b"[package]")?;
        let id="fixture.agent.encoder@1";
        let artifact=harw_agent_artifact::BundleBuilder::new(harw_agent_artifact::AgentInput {
            id:id.into(),name:"encoder".into(),ir:serde_json::json!({"id":id,"version":"1.0.0","role":"user-interface"}),
            files:vec![],children:vec![],
        }).build()?;
        std::fs::write(root.join(NATIVE_ARTIFACT_FILE),artifact.to_bytes())?;
        let purpose=Purpose::CommandEvidenceEncoding;
        let partition=ArtifactDigest::of(b"partition");
        let source=b"// synthetic source pin; deliberately no host symbol";
        let mut weights=b"HWCEV001".to_vec();
        weights.resize(1576,0);
        let target="x86_64-unknown-linux-gnu";
        let pack=AdvicePack { schema:PackSchema::V1,purpose,
            product:harw_agent_dsl::ids::DefinitionId::parse("fixture.model.encoder@1")?,
            version:serde_json::from_str(r#""1.0.0""#)?,target:target.into(),
            interface:ArtifactDigest::of(purpose.interface()),implementation:ArtifactDigest::of(source),
            weights:Weights { storage:Storage::Embedded,digest:ArtifactDigest::of(&weights) } };
        let ir=AdviceIr { schema:IrSchema::V1,owner:artifact.digest(),partition,plane:Plane::InternalSystem,
            purpose,pack:pack.digest()?,review:Requirement::Required,
            command_budget:Some(CommandEvidenceBudgetSpec { slots:1,max_millis:100 }),memory_budget:None,dream_feedback_budget:None,diary_density_budget:None,workbench_density_budget:None,goal_history_budget:None,plan_history_budget:None,job_history_budget:None,command_cognition_budget:None };
        let release=ir.digest()?.to_hex();
        let partition_text=partition.to_hex();
        std::fs::write(root.join("model-ir.json"),serde_json::to_vec(&ir)?)?;
        std::fs::write(root.join("model-pack.json"),serde_json::to_vec(&pack)?)?;
        std::fs::write(root.join("host.rs"),source)?;
        let out=dir.path().join("generated");
        assert!(prepare_command_evidence_product(&root,&release,&partition_text,target,"encoder",&checkout,None).is_err());
        std::fs::write(root.join("weights.bin"),&weights)?;
        let report=prepare_command_evidence_product(&root,&release,&partition_text,target,"encoder",&checkout,None)?;
        assert_eq!(report["generated"],false);
        assert!(!out.exists());
        let report=prepare_command_evidence_product(&root,&release,&partition_text,target,"encoder",&checkout,Some(&out))?;
        assert_eq!(report["generated"],true);
        assert_eq!(report["built"],false);
        let main=std::fs::read_to_string(out.join("src/main.rs"))?;
        assert!(main.contains("CommandEvidenceHost = command_evidence_host::run"));
        assert!(main.contains("run_compiled_command_evidence_product"));
        assert!(!main.contains("run_compiled_work_product")&&!main.contains("run_with_embedded_uia("));
        assert!(std::fs::read_to_string(out.join("Cargo.toml"))?.contains("native-command-evidence"));
        assert_eq!(std::fs::read(out.join("weights.bin"))?,weights);
        assert_eq!(std::fs::read(out.join("src/command_evidence_host.rs"))?,source);
        assert!(prepare_command_evidence_product(&root,&release,&partition_text,target,"encoder",&checkout,Some(&out)).is_err());
        assert!(prepare_command_evidence_product(&root,&release,&ArtifactDigest::of(b"wrong").to_hex(),target,"encoder",&checkout,None).is_err());
        std::fs::write(root.join("host.rs"),b"replacement")?;
        assert!(prepare_command_evidence_product(&root,&release,&partition_text,target,"encoder",&checkout,None).is_err());
        Ok(())
    }
}
