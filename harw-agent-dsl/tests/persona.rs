//! Persona is declared metadata across the source and artifact compiler paths.

use harw_agent_dsl::{
    ExecutableAgentIr, compile_agent, diagnostics::SourceFile, ids::DefinitionId, ir_v2::AgentIr,
    layers::DefinitionLayer, lower, lower_v2::LowerSources, parse::parse_toml,
    resolve::resolve_definition,
};
use time::OffsetDateTime;

const ID: &str = "user.agent.persona-fixture@1";
const SOURCE: &str = r#"
schema = "harwness.agent/v1"
id = "user.agent.persona-fixture@1"
version = "1.0.0"
role = "user-interface"
specialization = "terminal-ui"
name = "Fixture"
"#;
const PERSONA: &str = r#"
[persona.identity]
self_description = "Synthetic persona canary"
pronouns = ["they", "them"]

[persona.identity.age]
mode = "birth-date"
birth_date = 2000-02-29
timezone = "Europe/Berlin"
leap_day = "march1"

[persona.interaction]
initiative = "proactive"

[persona.evolution]
mode = "allowlisted-automatic"
automatic_fields = ["interests"]
"#;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

fn file(layer: DefinitionLayer, name: &str, text: impl Into<String>) -> SourceFile {
    SourceFile::new(layer, name, text)
}

fn compile(files: &[SourceFile], now: OffsetDateTime) -> TestResult<AgentIr> {
    Ok(compile_agent(
        &DefinitionId::parse(ID)?,
        &LowerSources::new(files),
        now,
    )?)
}

#[test]
fn persona_reaches_both_snapshots_without_altering_behavior_or_legacy_identity() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let id = DefinitionId::parse(ID)?;
    let source = format!("{SOURCE}{PERSONA}");
    let plain = parse_toml(SOURCE)?;
    let authored = parse_toml(&source)?;
    let persona = authored.persona.as_ref().ok_or("typed source persona")?;
    assert!(!authored.tables.contains_key("persona"));
    assert_eq!(
        parse_toml(&toml::to_string(&authored)?)?.persona.as_ref(),
        Some(persona)
    );
    assert!(plain.persona.is_none());
    let prior = resolve_definition(&id, &[(DefinitionLayer::UserGlobal, plain)], now)?;
    let old_view = lower(&prior)?;
    assert_eq!(
        old_view.snapshot_id().to_string(),
        "4f0edd23ebfbf427147f535291d1c069b0c6ad2db3391d39bfc3961736b00b20"
    );
    let legacy = compile(
        &[file(DefinitionLayer::UserGlobal, "definition.toml", SOURCE)],
        now,
    )?;
    assert!(
        !serde_json::to_value(&legacy)?
            .as_object()
            .ok_or("legacy IR object")?
            .contains_key("persona")
    );
    let resolved =
        resolve_definition(&id, &[(DefinitionLayer::UserGlobal, authored.clone())], now)?;
    assert_eq!(resolved.persona.as_ref(), Some(persona));
    let view = lower(&resolved)?;
    assert_eq!(view.persona(), Some(persona));
    assert_eq!(view.persona_name(), Some("Fixture"));
    assert_eq!(old_view.persona_name(), None);
    assert_ne!(view.snapshot_id(), old_view.snapshot_id());

    let files = [file(
        DefinitionLayer::UserGlobal,
        "definition.toml",
        &source,
    )];
    let ir = compile(&files, now)?;
    assert_eq!(ir.persona.as_ref(), Some(persona));
    assert_eq!(ir.instructions, legacy.instructions);
    assert_eq!(ir.context, legacy.context);
    assert_eq!(ir.tools, legacy.tools);
    assert_eq!(ir.permissions, legacy.permissions);
    assert_eq!(ir.lifecycle, legacy.lifecycle);
    assert_eq!(ir.authority, legacy.authority);
    assert_eq!(
        ExecutableAgentIr::from(&ir).snapshot_id(),
        view.snapshot_id()
    );
    let clamped_view = view.clamped_to(&old_view);
    assert_eq!(clamped_view.persona(), Some(persona));
    assert_eq!(clamped_view.persona_name(), Some("Fixture"));
    assert_eq!(ir.clamped_to(&legacy).persona.as_ref(), Some(persona));
    assert!(ir.verify_snapshot());
    assert_ne!(ir.snapshot, legacy.snapshot);
    let renamed_source = source.replace("name = \"Fixture\"", "name = \"Renamed\"");
    let renamed = compile(
        &[file(
            DefinitionLayer::UserGlobal,
            "definition.toml",
            renamed_source,
        )],
        now,
    )?;
    assert_eq!(renamed.persona, ir.persona);
    assert_ne!(renamed.snapshot, ir.snapshot);
    let renamed_view = ExecutableAgentIr::from(&renamed);
    assert_eq!(renamed_view.persona_name(), Some("Renamed"));
    assert_ne!(renamed_view.snapshot_id(), view.snapshot_id());
    let described_source = format!("{SOURCE}description = \"Generic work description\"\n{PERSONA}");
    let described = compile(
        &[file(
            DefinitionLayer::UserGlobal,
            "definition.toml",
            described_source,
        )],
        now,
    )?;
    assert_eq!(
        ExecutableAgentIr::from(&described).snapshot_id(),
        view.snapshot_id()
    );
    let renamed_legacy = compile(
        &[file(
            DefinitionLayer::UserGlobal,
            "definition.toml",
            SOURCE.replace("name = \"Fixture\"", "name = \"Renamed\""),
        )],
        now,
    )?;
    assert_eq!(
        ExecutableAgentIr::from(&renamed_legacy).snapshot_id(),
        old_view.snapshot_id()
    );
    let later = compile(&files, OffsetDateTime::from_unix_timestamp(2_000_000_000)?)?;
    assert_eq!(ir.canonical_json(), later.canonical_json());
    assert_eq!(ir.snapshot, later.snapshot);
    let mut stripped = ir.clone();
    stripped.persona = None;
    assert_eq!(stripped.canonical_json(), legacy.canonical_json());
    assert_eq!(stripped.compute_snapshot(), legacy.compute_snapshot());
    let back: AgentIr = serde_json::from_slice(&serde_json::to_vec(&ir)?)?;
    assert_eq!(back, ir);
    let mut forged = ir;
    forged.role = harw_agent_dsl::roles::AgentRoleId::Worker;
    assert!(!forged.with_snapshot().verify_snapshot());
    Ok(())
}

#[test]
fn persona_stays_on_its_definition_and_unsupported_declarations_are_errors() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let base_id = "user.agent.persona-base@1";
    let base = format!("{}{PERSONA}", SOURCE.replace(ID, base_id));
    let child = format!("{SOURCE}extends = {{ id = \"{base_id}\" }}\n");
    let layers = [
        file(DefinitionLayer::UserGlobal, "base.toml", &base),
        file(DefinitionLayer::UserGlobal, "child.toml", child),
    ];
    assert!(compile(&layers, now)?.persona.is_none());
    let plain_overlay = compile(
        &[
            file(
                DefinitionLayer::UserGlobal,
                "personal.toml",
                format!("{SOURCE}{PERSONA}"),
            ),
            file(DefinitionLayer::Project, "overlay.toml", SOURCE),
        ],
        now,
    )?;
    assert_eq!(
        plain_overlay.persona,
        parse_toml(&format!("{SOURCE}{PERSONA}"))?.persona
    );
    let mixin = format!("{SOURCE}mixins = [{{ id = \"{base_id}\" }}]\n");
    assert!(
        compile(
            &[
                file(DefinitionLayer::UserGlobal, "base.toml", &base),
                file(DefinitionLayer::UserGlobal, "child.toml", mixin),
            ],
            now
        )
        .is_err()
    );
    let overlay = format!("{SOURCE}[persona.identity]\npronouns = [\"she\", \"her\"]\n");
    let same_definition = compile(
        &[
            file(
                DefinitionLayer::UserGlobal,
                "personal.toml",
                format!("{SOURCE}{PERSONA}"),
            ),
            file(DefinitionLayer::Project, "overlay.toml", &overlay),
        ],
        now,
    )?;
    assert_eq!(same_definition.persona, parse_toml(&overlay)?.persona);
    let worker = SOURCE.replace("user-interface", "worker");
    assert!(
        compile(
            &[
                file(DefinitionLayer::UserGlobal, "worker.toml", &worker),
                file(DefinitionLayer::Project, "overlay.toml", overlay),
            ],
            now
        )
        .is_err()
    );
    for unsupported in [
        format!("{worker}{PERSONA}"),
        format!("{SOURCE}[metadata.persona.identity]\ngender = \"neutral\"\n"),
        format!("{SOURCE}[patch.persona]\nreplace = {{}}\n"),
        format!("{SOURCE}[persona.identity]\ntools = [\"shell.exec\"]\n"),
        format!("{SOURCE}{}", PERSONA.replace("2000-02-29", "2000-02-30")),
    ] {
        assert!(parse_toml(&unsupported).is_err());
        assert!(
            compile(
                &[file(
                    DefinitionLayer::UserGlobal,
                    "unsupported.toml",
                    unsupported
                )],
                now
            )
            .is_err()
        );
    }
    Ok(())
}
