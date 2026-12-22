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
        format!("{SOURCE}[patch.persona.identity]\nreplace = {{}}\n"),
        format!("{SOURCE}[patch.persona.identity]\ngender = \"neutral\"\n"),
        format!("{SOURCE}[patch.persona.identity.gender]\nappend = [\"neutral\"]\n"),
        format!("{SOURCE}[patch.persona.identity.pronouns]\nmin = [\"they\"]\n"),
        format!("{SOURCE}[patch.persona.identity.pronouns]\nappend = \"they\"\n"),
        format!("{SOURCE}[patch.persona.identity.gender]\nunset = false\n"),
        format!("{SOURCE}[patch.persona.identity.gender]\nunset = true\nreplace = \"neutral\"\n"),
        format!("{SOURCE}[patch.persona.identity.gender]\nset = \"a\"\nreplace = \"b\"\n"),
        format!("{SOURCE}[patch.persona.identity.pronouns]\nset = [\"a\"]\nreplace = [\"b\"]\n"),
        format!("{SOURCE}[patch.persona.evolution.mode]\nunset = true\n"),
        format!("{SOURCE}[patch.persona.learning.enabled]\nappend = [true]\n"),
        format!("{SOURCE}[patch.persona.reflection.interests.mode]\nreplace = \"off\"\n"),
        format!("{SOURCE}[patch.metadata.persona]\nreplace = {{}}\n"),
        format!("{SOURCE}{PERSONA}[patch.persona.identity.gender]\nreplace = \"neutral\"\n"),
        format!("{worker}[patch.persona.identity.gender]\nreplace = \"neutral\"\n"),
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

const BASE_ID: &str = "user.agent.persona-base@1";

fn base_source() -> String {
    format!(
        "{}{PERSONA}[persona.personality]\ntraits = [\"curious\", \"calm\"]\nhumor = \"dry\"\n",
        SOURCE.replace(ID, BASE_ID)
    )
}

#[test]
fn persona_operators_change_single_fields_across_base_extends_and_overlay() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let child = format!(
        r#"{SOURCE}extends = {{ id = "{BASE_ID}" }}
[patch.persona.personality.traits]
append = ["calm", "patient"]
remove = ["curious"]
[patch.persona.by_language.de.pronouns]
replace = ["sie", "ihr"]
"#
    );
    let overlay = format!(
        r#"{SOURCE}[patch.persona.identity.pronouns]
prepend = ["she"]
[patch.persona.identity.age]
replace = {{ mode = "fixed", years = 32 }}
[patch.persona.by_language.de.form_of_address]
replace = "Freundin"
"#
    );
    // The same persona written out in full, including the inherited evolution
    // ceiling that no operator names.
    let expected = parse_toml(&format!(
        r#"{SOURCE}[persona.identity]
self_description = "Synthetic persona canary"
pronouns = ["she", "they", "them"]
[persona.identity.age]
mode = "fixed"
years = 32
[persona.personality]
traits = ["calm", "patient"]
humor = "dry"
[persona.interaction]
initiative = "proactive"
[persona.evolution]
mode = "allowlisted-automatic"
automatic_fields = ["interests"]
[persona.by_language.de]
pronouns = ["sie", "ihr"]
form_of_address = "Freundin"
"#
    ))?
    .persona;
    let files = [
        file(DefinitionLayer::UserGlobal, "base.toml", base_source()),
        file(DefinitionLayer::UserGlobal, "child.toml", &child),
        file(DefinitionLayer::Project, "overlay.toml", &overlay),
    ];
    let ir = compile(&files, now)?;
    assert_eq!(ir.persona, expected);
    assert!(ir.verify_snapshot());

    // A base that is itself only an overlay inherits from its lower layers.
    let base_overlay = format!(
        "{}[patch.persona.personality.humor]\nreplace = \"warm\"\n",
        SOURCE.replace(ID, BASE_ID)
    );
    let layered = compile(
        &[
            file(DefinitionLayer::UserGlobal, "base.toml", base_source()),
            file(DefinitionLayer::Project, "base-overlay.toml", base_overlay),
            file(
                DefinitionLayer::Project,
                "child.toml",
                format!("{SOURCE}extends = {{ id = \"{BASE_ID}\" }}\n[patch.persona]\n"),
            ),
        ],
        now,
    )?;
    let personality = layered
        .persona
        .as_ref()
        .and_then(|persona| persona.sections().personality.as_ref())
        .ok_or("inherited personality")?;
    assert_eq!(personality.humor.as_deref(), Some("warm"));
    assert_eq!(personality.traits, ["curious", "calm"]);
    Ok(())
}

#[test]
fn set_and_unset_equal_a_persona_written_out_in_full() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let base = format!(
        "{}[persona.by_language.de]\nform_of_address = \"Freundin\"\n",
        base_source()
    );
    let with_child = |operators: &str| {
        compile(
            &[
                file(DefinitionLayer::UserGlobal, "base.toml", &base),
                file(
                    DefinitionLayer::UserGlobal,
                    "child.toml",
                    format!("{SOURCE}extends = {{ id = \"{BASE_ID}\" }}\n{operators}"),
                ),
            ],
            now,
        )
    };
    // The only field of `interaction` and of `by_language.de` is unset, which
    // leaves neither section behind.
    let patched = with_child(
        r#"[patch.persona.identity]
gender = { set = "neutral" }
self_description = { unset = true }
pronouns = { set = ["she", "her"], append = ["they"] }
age = { unset = true }
[patch.persona.personality]
traits = { unset = true }
[patch.persona.interaction]
initiative = { unset = true }
[patch.persona.by_language.de]
form_of_address = { unset = true }
"#,
    )?;
    let expected = parse_toml(&format!(
        r#"{SOURCE}[persona.identity]
gender = "neutral"
pronouns = ["she", "her", "they"]
[persona.personality]
humor = "dry"
[persona.evolution]
mode = "allowlisted-automatic"
automatic_fields = ["interests"]
"#
    ))?
    .persona;
    assert_eq!(patched.persona, expected);
    assert_eq!(
        serde_json::to_string(&patched.persona)?,
        serde_json::to_string(&expected)?
    );

    // An unset names a value that is really inherited, in its own spelling.
    for path in [
        "identity.gender",
        "personality.interests",
        "by_language.DE.form_of_address",
        "by_language.fr.form_of_address",
    ] {
        let operators = format!("[patch.persona.{path}]\nunset = true\n");
        assert!(with_child(&operators).is_err(), "{path}");
    }
    Ok(())
}

/// Compile `ID`, which patches a built-in base from the given layer.
fn patched_policy(layer: DefinitionLayer, base: &str, operators: &str) -> TestResult<AgentIr> {
    compile(
        &[
            file(DefinitionLayer::BuiltIn, "base.toml", base),
            file(
                layer,
                "child.toml",
                format!("{SOURCE}extends = {{ id = \"{BASE_ID}\" }}\n{operators}"),
            ),
        ],
        OffsetDateTime::UNIX_EPOCH,
    )
}

#[test]
fn a_patch_below_the_owner_only_narrows_learning_and_evolution() -> TestResult {
    use harw_agent_dsl::persona::{
        EvolutionMode::{self, AllowlistedAutomatic, Off, Proposals},
        LearnedField::Interests,
        ReflectedField,
    };
    let base = format!(
        "{}{REFLECTION}[persona.learning]\ndevelop_interests = false\n",
        base_source()
    );
    let cases: [(&str, EvolutionMode, EvolutionMode, EvolutionMode); 5] = [
        (
            "evolution.mode]\nset = \"proposals\"",
            Proposals,
            Proposals,
            Proposals,
        ),
        ("evolution.mode]\nset = \"off\"", Off, Off, Off),
        (
            "evolution.automatic_fields]\nremove = [\"interests\"]",
            Proposals,
            Proposals,
            Proposals,
        ),
        (
            "evolution.automatic_fields]\nintersect = [\"interests\"]",
            AllowlistedAutomatic,
            AllowlistedAutomatic,
            Proposals,
        ),
        (
            "learning.enabled]\nset = false",
            AllowlistedAutomatic,
            AllowlistedAutomatic,
            Proposals,
        ),
    ];
    for layer in [
        DefinitionLayer::InstalledPack,
        DefinitionLayer::UserGlobal,
        DefinitionLayer::Project,
        DefinitionLayer::RunLocal,
    ] {
        for (operators, mode, interests, traits) in cases {
            let ir = patched_policy(layer, &base, &format!("[patch.persona.{operators}\n"))?;
            let sections = ir.persona.as_ref().ok_or("patched persona")?.sections();
            let evolution = sections.evolution.as_ref().ok_or("evolution")?;
            assert_eq!(evolution.mode, mode, "{operators}");
            let automatic: &[_] = if mode == AllowlistedAutomatic {
                &[Interests]
            } else {
                &[]
            };
            assert_eq!(evolution.automatic_fields, automatic, "{operators}");
            for (field, bound) in [
                (ReflectedField::Interests, interests),
                (ReflectedField::Traits, traits),
            ] {
                let binding = sections.reflection.get(&field).ok_or("binding")?;
                assert_eq!(binding.mode, bound, "{field:?}: {operators}");
            }
            let learning = sections.learning.as_ref().ok_or("learning")?;
            assert_eq!(learning.develop_interests, Some(false));
            let disabled = operators.starts_with("learning").then_some(false);
            assert_eq!(learning.enabled, disabled, "{operators}");
        }
    }
    // Both halves stated, but contradicting each other.
    let contradiction = "[patch.persona.evolution]\nmode = { set = \"proposals\" }\nautomatic_fields = { set = [\"interests\"] }\n";
    assert!(patched_policy(DefinitionLayer::Project, &base, contradiction).is_err());
    Ok(())
}

#[test]
fn only_the_owner_layer_can_widen_learning_and_evolution() -> TestResult {
    use harw_agent_dsl::persona::EvolutionMode;
    let limited = |evolution: &str| {
        format!(
            "{}[persona.personality]\nhumor = \"dry\"\n[persona.learning]\nenabled = false\n{evolution}",
            SOURCE.replace(ID, BASE_ID)
        )
    };
    let review = limited("[persona.evolution]\nmode = \"proposals\"\n");
    let off = limited("[persona.evolution]\nmode = \"off\"\n");
    // Without an evolution table the runtime allows review.
    let absent = limited("");
    let automatic = limited(
        "[persona.evolution]\nmode = \"allowlisted-automatic\"\nautomatic_fields = [\"interests\"]\n",
    );
    let to_automatic = "[patch.persona.evolution]\nmode = { set = \"allowlisted-automatic\" }\nautomatic_fields = { append = [\"interests\"] }\n";
    for (base, operators) in [
        (
            &off,
            "[patch.persona.evolution.mode]\nset = \"proposals\"\n",
        ),
        (&review, to_automatic),
        (&absent, to_automatic),
        (
            &automatic,
            "[patch.persona.evolution.automatic_fields]\nappend = [\"communication-style\"]\n",
        ),
        (&review, "[patch.persona.learning.enabled]\nset = true\n"),
    ] {
        for layer in [
            DefinitionLayer::InstalledPack,
            DefinitionLayer::Workspace,
            DefinitionLayer::Project,
            DefinitionLayer::RunLocal,
        ] {
            let Err(error) = patched_policy(layer, base, operators) else {
                return Err(format!("{layer:?} must not widen: {operators}").into());
            };
            assert!(error.to_string().contains("only narrow"), "{error}");
        }
        assert!(
            patched_policy(DefinitionLayer::UserGlobal, base, operators).is_ok(),
            "{operators}"
        );
    }
    // Stating what an absent table already allows is no widening.
    let stated = patched_policy(
        DefinitionLayer::Project,
        &absent,
        "[patch.persona.evolution.mode]\nset = \"proposals\"\n",
    )?;
    let evolution = stated
        .persona
        .as_ref()
        .and_then(|persona| persona.sections().evolution.as_ref())
        .ok_or("stated evolution")?;
    assert_eq!(evolution.mode, EvolutionMode::Proposals);
    Ok(())
}

#[test]
fn a_base_overlay_in_the_same_layer_patches_the_lower_file() -> TestResult {
    let overlay = format!(
        "{}[patch.persona.personality.humor]\nset = \"warm\"\n",
        SOURCE.replace(ID, BASE_ID)
    );
    let ir = compile(
        &[
            file(DefinitionLayer::UserGlobal, "home.toml", base_source()),
            file(DefinitionLayer::UserGlobal, "profile.toml", overlay),
            file(
                DefinitionLayer::Project,
                "child.toml",
                format!("{SOURCE}extends = {{ id = \"{BASE_ID}\" }}\n[patch.persona]\n"),
            ),
        ],
        OffsetDateTime::UNIX_EPOCH,
    )?;
    let personality = ir
        .persona
        .as_ref()
        .and_then(|persona| persona.sections().personality.as_ref())
        .ok_or("inherited personality")?;
    assert_eq!(personality.humor.as_deref(), Some("warm"));
    assert_eq!(personality.traits, ["curious", "calm"]);
    Ok(())
}

#[test]
fn persona_operators_need_an_inherited_persona_and_a_valid_result() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let trait_patch = |operators: &str| {
        format!(
            "{SOURCE}extends = {{ id = \"{BASE_ID}\" }}\n[patch.persona.personality.traits]\n{operators}\n"
        )
    };
    let with_base = |child: String| {
        compile(
            &[
                file(DefinitionLayer::UserGlobal, "base.toml", base_source()),
                file(DefinitionLayer::UserGlobal, "child.toml", child),
            ],
            now,
        )
    };
    assert!(with_base(trait_patch("append = [\"patient\"]")).is_ok());
    for invalid in [
        "append = [\"patient\", \"patient\"]",
        "replace = [\"\"]",
        "append = [1]",
    ] {
        assert!(with_base(trait_patch(invalid)).is_err(), "{invalid}");
    }
    let orphan = format!("{SOURCE}[patch.persona.identity.gender]\nreplace = \"neutral\"\n");
    assert!(parse_toml(&orphan).is_ok());
    assert!(
        compile(
            &[file(DefinitionLayer::UserGlobal, "orphan.toml", orphan)],
            now
        )
        .is_err()
    );
    let mixin = format!("{SOURCE}mixins = [{{ id = \"{BASE_ID}\" }}]\n");
    let contributed = format!(
        "{}[patch.persona.identity.gender]\nreplace = \"neutral\"\n",
        SOURCE.replace(ID, BASE_ID)
    );
    assert!(
        compile(
            &[
                file(DefinitionLayer::UserGlobal, "base.toml", contributed),
                file(DefinitionLayer::UserGlobal, "child.toml", mixin),
            ],
            now
        )
        .is_err()
    );
    Ok(())
}

const REFLECTION: &str = r#"
[persona.reflection.interests]
sources = ["explicit-feedback"]
purpose = "identity"
mode = "allowlisted-automatic"
seed = ["Astronomie"]
bounds = { max_chars = 32, max_entries = 4 }

[persona.reflection.traits]
sources = ["diary", "dream"]
purpose = "identity"
mode = "proposals"
"#;

#[test]
fn reflection_bindings_reach_both_snapshots_and_leave_no_trace_when_absent() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let source = |text: String| [file(DefinitionLayer::UserGlobal, "definition.toml", text)];
    let plain = compile(&source(format!("{SOURCE}{PERSONA}")), now)?;
    let bound_source = format!("{SOURCE}{PERSONA}{REFLECTION}");
    let bound = compile(&source(bound_source.clone()), now)?;
    let persona = bound.persona.as_ref().ok_or("compiled persona")?;
    assert_eq!(persona.sections().reflection.len(), 2);
    assert_eq!(parse_toml(&bound_source)?.persona.as_ref(), Some(persona));
    let view = ExecutableAgentIr::from(&bound);
    assert_eq!(view.persona(), Some(persona));
    assert_ne!(
        view.snapshot_id(),
        ExecutableAgentIr::from(&plain).snapshot_id()
    );
    assert!(bound.verify_snapshot());
    assert_ne!(bound.snapshot, plain.snapshot);
    assert_eq!(bound.instructions, plain.instructions);
    assert_eq!(bound.tools, plain.tools);
    assert_eq!(bound.permissions, plain.permissions);
    assert_eq!(bound.authority, plain.authority);
    let back: AgentIr = serde_json::from_slice(&serde_json::to_vec(&bound)?)?;
    assert_eq!(back, bound);

    // Without its bindings the definition has its previous identity.
    let mut sections = persona.clone().into_sections();
    sections.reflection.clear();
    let mut stripped = bound.clone();
    stripped.persona = Some(sections.try_into()?);
    assert_eq!(stripped.canonical_json(), plain.canonical_json());
    assert_eq!(stripped.compute_snapshot(), plain.compute_snapshot());
    assert!(!String::from_utf8(serde_json::to_vec(&plain)?)?.contains("reflection"));
    Ok(())
}

#[test]
fn reflection_bindings_travel_with_the_inherited_persona() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let base = format!("{}{REFLECTION}", base_source());
    let child = format!(
        r#"{SOURCE}extends = {{ id = "{BASE_ID}" }}
[patch.persona.personality.humor]
replace = "warm"
[patch.persona.personality.interests]
replace = ["art", "music", "science", "literature", "history"]
"#
    );
    let ir = compile(
        &[
            file(DefinitionLayer::UserGlobal, "base.toml", &base),
            file(DefinitionLayer::UserGlobal, "child.toml", child),
        ],
        now,
    )?;
    let sections = ir.persona.as_ref().ok_or("inherited persona")?.sections();
    let inherited = parse_toml(&base)?.persona.ok_or("base persona")?;
    assert_eq!(sections.reflection, inherited.sections().reflection);
    assert_eq!(sections.evolution, inherited.sections().evolution);
    let personality = sections.personality.as_ref().ok_or("personality")?;
    assert_eq!(personality.humor.as_deref(), Some("warm"));
    assert_eq!(personality.interests.len(), 5);
    Ok(())
}

#[test]
fn an_invalid_reflection_binding_is_a_compile_diagnostic() -> TestResult {
    let now = OffsetDateTime::UNIX_EPOCH;
    let text = format!(
        "{SOURCE}{PERSONA}{}",
        REFLECTION.replace("[\"diary\", \"dream\"]", "[]")
    );
    let files = [file(DefinitionLayer::UserGlobal, "definition.toml", text)];
    let Err(diagnostics) =
        compile_agent(&DefinitionId::parse(ID)?, &LowerSources::new(&files), now)
    else {
        return Err("an empty source list must not compile".into());
    };
    assert!(diagnostics.iter().any(|diagnostic| {
        diagnostic.code == "HARW-PARSE-002"
            && diagnostic.message.contains("persona.reflection.traits")
    }));
    Ok(())
}
