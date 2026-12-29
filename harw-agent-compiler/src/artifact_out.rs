//! From a finished [`CompileUnit`] to an [`Artifact`] and back.
//!
//! The artifact is a bundle (`agent-artifact-v1.md` §10,
//! [`harw_agent_artifact::bundle`]): a header with the root's IR and the
//! agent index, one entry per agent (the root and its whole delegation
//! closure) and a content-addressed pool that stores every file once.
//!
//! # Files and references (for the runner, wave 3)
//! | IR field | Reference in the agent entry |
//! |---|---|
//! | `instructions.blake3` (non-empty text) | `instructions` · `instructions/system.md` |
//! | `skills.entries[i].hash` | `skill` · `skills/<name>/instructions.md` |
//! | UIA bundle files | `knowledge` · `knowledge/<file>` |
//! | `spawn.delegation_targets`, `spawn.child_orchestrators` | `children[]` → `agents/<id>.json` |
//! | `"*"` in `spawn.child_orchestrators` | none: the runtime expands it, it has no `children[]` entry |
//!
//! Every hash is lowercase hex BLAKE3 of the bytes. Entries carry the IR
//! without its trace (timestamps and file labels), which keeps the artifact
//! reproducible.

use harw_agent_artifact::{AgentInput, Artifact, Bundle, BundleBuilder, ChildLink};
use harw_agent_dsl::ir_v2::{AGENT_IR_SCHEMA, AgentIr, Trace};

use crate::error::CompileError;
use crate::unit::CompileUnit;

/// Logical path of the instruction text.
pub const INSTRUCTIONS_PAYLOAD_PATH: &str = "instructions/system.md";

/// The IR as stored in an artifact: its JSON with the trace removed.
///
/// # Errors
/// [`CompileError::Other`] if the IR cannot be serialized (not expected).
pub fn header_value(ir: &AgentIr) -> Result<serde_json::Value, CompileError> {
    if ir.schema != AGENT_IR_SCHEMA {
        return Err(CompileError::Other("unsupported agent IR schema".into()));
    }
    if !ir.has_valid_persona_role() {
        return Err(CompileError::Other(
            "non-UIA IR cannot carry persona metadata".into(),
        ));
    }
    let mut header = ir.clone();
    header.trace = Trace::default();
    serde_json::to_value(&header)
        .map_err(|error| CompileError::Other(format!("serialize the IR: {error}")))
}

/// The bundle entry of one finished unit: its IR, its files (instruction
/// text first) and its direct children.
///
/// # Errors
/// As [`header_value`].
pub fn agent_input(unit: &CompileUnit) -> Result<AgentInput, CompileError> {
    if !unit.ir.has_valid_binding(&unit.ir.id.to_string()) || !unit.ir.verify_snapshot() {
        return Err(CompileError::Other(format!(
            "agent {} has an invalid identity, required tool or snapshot", unit.ir.id
        )));
    }
    let mut files: Vec<(String, String, Vec<u8>)> = Vec::new();
    if !unit.ir.instructions.text.is_empty() {
        files.push((
            "instructions".to_owned(),
            INSTRUCTIONS_PAYLOAD_PATH.to_owned(),
            unit.ir.instructions.text.as_bytes().to_vec(),
        ));
    }
    files.extend(
        unit.files
            .iter()
            .map(|file| (file.kind.clone(), file.path.clone(), file.bytes.clone())),
    );
    let children = unit
        .children
        .iter()
        .filter(|child| child.parent == unit.name && child.depth == unit.depth + 1)
        .map(|child| ChildLink {
            name: child.name.clone(),
            id: child.id.clone(),
            via: child.via.clone(),
        })
        .collect();
    Ok(AgentInput {
        id: unit.ir.id.to_string(),
        name: unit.name.clone(),
        ir: header_value(&unit.ir)?,
        files,
        children,
    })
}

/// Builds the artifact of a finished unit (snapshot already recomputed):
/// its own entry plus every agent entry below it, files pooled.
///
/// # Errors
/// [`CompileError::Artifact`] for a limit or path violation.
pub fn build_artifact(unit: &CompileUnit) -> Result<Artifact, CompileError> {
    let mut builder = BundleBuilder::new(agent_input(unit)?);
    if let Some(manifest) = unit.transport {
        builder = builder.transport(manifest);
    }
    for agent in &unit.agents {
        builder = builder.add_agent(agent.clone());
    }
    let artifact = builder.build()?;
    bundle_of(&artifact)?;
    Ok(artifact)
}

/// Verifies the bundle layout of an artifact.
///
/// # Errors
/// [`CompileError::Bundle`] for the first layout violation.
pub fn bundle_of(artifact: &Artifact) -> Result<Bundle, CompileError> {
    Bundle::from_artifact(artifact).map_err(CompileError::Bundle)
}

/// Any one consumer in the closure can require the new enforcement owner.
pub(crate) fn requires_bound_runner(bundle: &Bundle) -> bool {
    bundle.agents.values().any(|entry| {
        !entry.children.is_empty() || entry.ir.get("launch_contract").is_some()
            || entry.ir.pointer("/selection/requires").is_some_and(|tools| {
                !tools.as_array().is_some_and(Vec::is_empty)
            })
    })
}

/// A runner must understand Persona on every bundled entry, including ones
/// that are not selected as the root of this invocation.
pub(crate) fn requires_persona_ir(bundle: &Bundle) -> bool {
    std::iter::once(&bundle.header.ir)
        .chain(bundle.agents.values().map(|entry| &entry.ir))
        .any(|ir| {
            ir.get("persona")
                .is_some_and(|metadata| !metadata.is_null())
        })
}

/// A runner must know the persona values per language and the reflection
/// bindings if any bundled entry carries one. The key alone decides, not its
/// value, as in [`requires_selection_ir`].
pub(crate) fn requires_persona_fields_ir(bundle: &Bundle) -> bool {
    std::iter::once(&bundle.header.ir)
        .chain(bundle.agents.values().map(|entry| &entry.ir))
        .any(|ir| {
            ir.get("persona").is_some_and(|persona| {
                persona.get("by_language").is_some() || persona.get("reflection").is_some()
            })
        })
}

/// A runner must know the selection and pass-on fields if any bundled entry
/// carries one. The key alone decides, not its value: a decoder without the
/// field refuses even an empty one. `"*"` in `child_orchestrators` is an
/// ordinary string to such a decoder and requires nothing.
pub(crate) fn requires_selection_ir(bundle: &Bundle) -> bool {
    std::iter::once(&bundle.header.ir)
        .chain(bundle.agents.values().map(|entry| &entry.ir))
        .any(|ir| {
            ir.get("selection").is_some()
                || ir.get("spawn").is_some_and(|spawn| {
                    spawn.get("pass_on_tools").is_some()
                        || spawn.get("child_orchestrators_stated").is_some()
                })
        })
}

/// Reads the root IR back from an artifact.
///
/// # Errors
/// [`CompileError::Bundle`] or [`CompileError::Other`] if the header holds
/// no `AgentIr` v2.
pub fn ir_from_artifact(artifact: &Artifact) -> Result<AgentIr, CompileError> {
    let bundle = bundle_of(artifact)?;
    decode_ir(bundle.header.ir, &bundle.header.root, "artifact header")
}

/// The IR of one agent entry of a bundle.
///
/// # Errors
/// [`CompileError::Other`] if the entry's IR is no `AgentIr` v2.
pub fn entry_ir(bundle: &Bundle, id: &str) -> Result<AgentIr, CompileError> {
    let entry = bundle
        .agents
        .get(id)
        .ok_or_else(|| CompileError::Other(format!("no agent entry {id}")))?;
    decode_ir(entry.ir.clone(), id, &format!("agent entry {id}"))
}

fn decode_ir(value: serde_json::Value, id: &str, context: &str) -> Result<AgentIr, CompileError> {
    AgentIr::decode_artifact(&value, id)
        .map_err(|error| CompileError::Other(format!("{context} holds no valid AgentIr v2: {error}")))
}

#[cfg(test)]
mod tests {
    use harw_agent_dsl::diagnostics::SourceFile;
    use harw_agent_dsl::ids::DefinitionId;
    use harw_agent_dsl::layers::DefinitionLayer;
    use harw_agent_dsl::{LowerSources, compile_agent};
    use serde_json::{Value, json};

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn input(name: &str, ir: Value) -> AgentInput {
        AgentInput {
            id: format!("test.agent.{name}@1"),
            name: name.to_owned(),
            ir,
            files: Vec::new(),
            children: if name == "root" {
                vec![ChildLink {
                    name: "child".to_owned(),
                    id: "test.agent.child@1".to_owned(),
                    via: "delegation".to_owned(),
                }]
            } else {
                Vec::new()
            },
        }
    }

    /// Whether a bundle of `root` and one child needs the capability.
    fn required(root: Value, child: Value) -> TestResult<bool> {
        let artifact = BundleBuilder::new(input("root", root))
            .add_agent(input("child", child))
            .build()?;
        Ok(requires_selection_ir(&bundle_of(&artifact)?))
    }

    #[test]
    fn test_every_new_key_requires_the_selection_capability() -> TestResult {
        let plain = json!({"name": "demo", "spawn": {"child_orchestrators": []}});
        for ir in [
            json!({"selection": {"generic": true}}),
            json!({"selection": {}}),
            json!({"spawn": {"pass_on_tools": ["shell.exec"]}}),
            json!({"spawn": {"child_orchestrators_stated": true}}),
        ] {
            assert!(required(ir.clone(), plain.clone())?, "root: {ir}");
            assert!(required(plain.clone(), ir.clone())?, "child: {ir}");
        }
        Ok(())
    }

    #[test]
    fn test_older_fields_do_not_require_the_selection_capability() -> TestResult {
        for ir in [
            json!({"name": "demo"}),
            json!({"spawn": {"child_orchestrators": ["*"]}}),
        ] {
            assert!(!required(ir.clone(), json!({"name": "child"}))?, "{ir}");
        }
        Ok(())
    }

    #[test]
    fn test_only_the_later_persona_keys_require_the_persona_fields_capability() -> TestResult {
        let plain = json!({"name": "demo"});
        for (ir, expected) in [
            (json!({"persona": {"by_language": {"de": {}}}}), true),
            (json!({"persona": {"reflection": {}}}), true),
            (json!({"persona": {"identity": {}}}), false),
            (json!({"persona": null}), false),
            (json!({"by_language": {}, "reflection": {}}), false),
            (plain.clone(), false),
        ] {
            for (root, child) in [(&ir, &plain), (&plain, &ir)] {
                let artifact = BundleBuilder::new(input("root", root.clone()))
                    .add_agent(input("child", child.clone()))
                    .build()?;
                let bundle = bundle_of(&artifact)?;
                assert_eq!(
                    requires_persona_fields_ir(&bundle),
                    expected,
                    "root: {root}, child: {child}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn test_a_plain_header_has_none_of_the_new_keys() -> TestResult {
        let files = [SourceFile::new(
            DefinitionLayer::UserGlobal,
            "agents/t/definition.toml",
            "schema = \"harwness.agent/v1\"\nid = \"acme.agent.t@1\"\nversion = \"1.0.0\"\nrole = \"worker\"\nspecialization = \"t\"\n",
        )];
        let ir = compile_agent(
            &DefinitionId::parse("acme.agent.t@1")?,
            &LowerSources::new(&files),
            time::OffsetDateTime::UNIX_EPOCH,
        )
        .map_err(|diagnostics| diagnostics.to_string())?;
        let header = header_value(&ir)?;
        assert!(header.get("selection").is_none(), "{header}");
        let id = ir.id.to_string();
        assert!(decode_ir(header.clone(), &id, "fixture").is_ok());
        assert!(decode_ir(header.clone(), "other.agent.t@1", "fixture").is_err());
        for omitted in ["selection", "launch_contract", "work_driver", "persona"] {
            let mut changed = header.clone();
            changed[omitted] = Value::Null;
            assert!(decode_ir(changed, &id, "fixture").is_err(), "{omitted}");
        }
        // A nullable field is still mandatory on the emitted wire.
        assert_eq!(header.get("models"), Some(&Value::Null));
        for mandatory in ["models", "requirements", "permissions", "snapshot", "role"] {
            let mut changed = header.clone();
            changed.as_object_mut().ok_or("IR")?.remove(mandatory);
            assert!(decode_ir(changed, &id, "fixture").is_err(), "{mandatory}");
        }
        let spawn = header.get("spawn").ok_or("spawn")?;
        assert!(spawn.get("pass_on_tools").is_none(), "{spawn}");
        assert!(spawn.get("child_orchestrators_stated").is_none(), "{spawn}");
        assert!(!required(header, json!({"name": "child"}))?);
        Ok(())
    }
}
