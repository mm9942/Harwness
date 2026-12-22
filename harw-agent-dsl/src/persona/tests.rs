use super::*;
use crate::test_support::{TestError, TestResult, ctx};

const EXAMPLE: &str = r#"
[identity]
gender = "neutral"
pronouns = ["they", "them"]
self_description = "A curious personal AI."
form_of_address = "friend"

[identity.age]
mode = "birth-date"
birth_date = 2000-02-29
timezone = "Europe/Berlin"
leap_day = "march1"

[personality]
traits = ["curious", "thoughtful"]
interests = ["Astronomie", "音楽"]
humor = "playful"

[interaction]
relationship_style = "peer"
language = "auto"
initiative = "proactive"
user_form_of_address = "Dr. Rivera"

[learning]
learn_preferences = false
develop_interests = true

[evolution]
mode = "allowlisted-automatic"
automatic_fields = ["interests"]
"#;

#[test]
fn standalone_toml_and_json_roundtrip_have_canonical_dates_and_no_defaults_for_identity()
-> TestResult {
    let persona: PersonaDefinition = toml::from_str(EXAMPLE)?;
    let sections = persona.sections();
    let identity = sections
        .identity
        .as_ref()
        .ok_or(TestError::Missing("identity"))?;
    assert_eq!(identity.gender.as_deref(), Some("neutral"));
    let interaction = sections
        .interaction
        .as_ref()
        .ok_or(TestError::Missing("interaction"))?;
    assert_eq!(
        interaction.user_form_of_address.as_deref(),
        Some("Dr. Rivera")
    );
    assert_eq!(identity.form_of_address.as_deref(), Some("friend"));

    let json = serde_json::to_string(&persona)?;
    assert!(json.contains(r#""birth_date":"2000-02-29""#));
    assert_eq!(serde_json::from_str::<PersonaDefinition>(&json)?, persona);
    assert_eq!(
        toml::from_str::<PersonaDefinition>(&EXAMPLE.replace("2000-02-29", "\"2000-02-29\""))?,
        persona,
    );
    let absent: PersonaDefinition = toml::from_str("")?;
    assert_eq!(absent, PersonaDefinition::default());
    assert_eq!(serde_json::to_string(&absent)?, "{}");
    Ok(())
}

#[test]
fn schema_rejects_bad_dates_text_and_semantic_policy_conflicts() {
    for invalid in [
        "[identity]\ngender = \"neutral\\u202E\"",
        "[identity]\ndisplay_name = \"duplicate name\"",
        "[identity.age]\nmode = \"fixed\"\nyears = 10\nbirth_date = 2000-02-29",
        "[identity.age]\nmode = \"fixed\"\nyears = 10000",
        "[identity.age]\nmode = \"birth-date\"\nbirth_date = 2023-02-29\ntimezone = \"UTC\"",
        "[identity.age]\nmode = \"birth-date\"\nbirth_date = 2023-02-28T00:00:00Z\ntimezone = \"UTC\"",
        "[identity.age]\nmode = \"birth-date\"\nbirth_date = 2023-02-28\ntimezone = \"../UTC\"",
        "[evolution]\nmode = \"off\"\nautomatic_fields = [\"interests\"]",
        "[evolution]\nmode = \"allowlisted-automatic\"\nautomatic_fields = []",
        "[evolution]\nmode = \"allowlisted-automatic\"\nautomatic_fields = [\"interests\", \"interests\"]",
        "[evolution]\nmode = \"allowlisted-automatic\"\nautomatic_fields = [\"grant-tools\"]",
        "[personality]\ntraits = [\"thoughtful\", \"thoughtful\"]",
    ] {
        assert!(
            toml::from_str::<PersonaDefinition>(invalid).is_err(),
            "{invalid}"
        );
    }
    let sections = PersonaSections {
        personality: Some(PersonaPersonality {
            traits: (0..=MAX_LABELS).map(|i| format!("trait {i}")).collect(),
            ..PersonaPersonality::default()
        }),
        ..PersonaSections::default()
    };
    assert_eq!(
        PersonaDefinition::try_from(sections),
        Err(PersonaError::List("personality.traits")),
    );
}

#[test]
fn language_overrides_select_by_tag_and_stay_absent_by_default() -> TestResult {
    let persona: PersonaDefinition = toml::from_str(
        r#"
[identity]
pronouns = ["they", "them"]

[by_language.de]
pronouns = ["sie", "ihr"]
user_form_of_address = "Frau Rivera"

[by_language.de-AT]
user_form_of_address = "Frau Doktor Rivera"
"#,
    )?;
    let entries = &persona.sections().by_language;
    let austrian = LocalizedAddress::select(entries, "de-at");
    assert_eq!(austrian.pronouns, ["sie", "ihr"]);
    assert_eq!(
        austrian.user_form_of_address.as_deref(),
        Some("Frau Doktor Rivera")
    );
    assert!(austrian.form_of_address.is_none());
    assert_eq!(
        LocalizedAddress::select(entries, "de-CH")
            .user_form_of_address
            .as_deref(),
        Some("Frau Rivera")
    );
    assert!(LocalizedAddress::select(entries, "fr").is_empty());
    let json = serde_json::to_string(&persona)?;
    assert_eq!(serde_json::from_str::<PersonaDefinition>(&json)?, persona);
    let general: PersonaDefinition = toml::from_str(EXAMPLE)?;
    assert!(!serde_json::to_string(&general)?.contains("by_language"));

    assert!(is_language_tag("de") && is_language_tag("zh-Hant-TW"));
    for open in ["", "auto", "German", "de_DE", "de-", "d"] {
        assert!(!is_language_tag(open), "{open}");
    }
    for invalid in [
        "[by_language.auto]\npronouns = [\"they\"]",
        "[by_language.de]\nlanguage = \"de\"",
        "[by_language.de]\npronouns = [\"sie\", \"sie\"]",
        "[by_language.de]\nform_of_address = \"x\\u202E\"",
        "[by_language.pt-BR]\npronouns = [\"ela\"]\n[by_language.pt-br]\npronouns = [\"ele\"]",
    ] {
        assert!(
            toml::from_str::<PersonaDefinition>(invalid).is_err(),
            "{invalid}"
        );
    }
    Ok(())
}

#[test]
fn reflection_bindings_roundtrip_and_stay_absent_by_default() -> TestResult {
    let persona: PersonaDefinition = toml::from_str(
        r#"
[evolution]
mode = "allowlisted-automatic"
automatic_fields = ["interests"]

[reflection.interests]
sources = ["explicit-feedback", "diary"]
purpose = "research"
mode = "allowlisted-automatic"
seed = ["Astronomie", "音楽"]
bounds = { max_chars = 24, max_entries = 4 }

[reflection.self-description]
sources = ["verified-work"]
purpose = "identity"
mode = "proposals"
seed = "A curious personal AI."

[reflection.humor]
sources = ["dream"]
purpose = "identity"
mode = "off"
"#,
    )?;
    let bindings = &persona.sections().reflection;
    assert_eq!(
        bindings.keys().copied().collect::<Vec<_>>(),
        [
            ReflectedField::SelfDescription,
            ReflectedField::Interests,
            ReflectedField::Humor,
        ]
    );
    assert_eq!(
        bindings.get(&ReflectedField::Interests),
        Some(&ReflectionBinding {
            sources: vec![ReflectionSource::ExplicitFeedback, ReflectionSource::Diary],
            purpose: ReflectionPurpose::Research,
            mode: EvolutionMode::AllowlistedAutomatic,
            seed: Some(ReflectionSeed::Labels(vec![
                "Astronomie".to_owned(),
                "音楽".to_owned(),
            ])),
            bounds: Some(ReflectionBounds {
                max_chars: Some(24),
                max_entries: Some(4),
            }),
        })
    );
    let json = serde_json::to_string(&persona)?;
    assert_eq!(serde_json::from_str::<PersonaDefinition>(&json)?, persona);
    let source = toml::to_string(&persona).map_err(ctx("persona as TOML"))?;
    assert_eq!(toml::from_str::<PersonaDefinition>(&source)?, persona);
    for field in bindings.keys() {
        assert_eq!(serde_json::to_value(field)?, field.id());
    }

    let general: PersonaDefinition = toml::from_str(EXAMPLE)?;
    assert!(!serde_json::to_string(&general)?.contains("reflection"));
    Ok(())
}

#[test]
fn reflection_bindings_reject_every_unsafe_or_wider_declaration() -> TestResult {
    let binding = |field: &str, sources: &str, purpose: &str, rest: &str| {
        format!(
            "[reflection.{field}]\nsources = {sources}\npurpose = \"{purpose}\"\nmode = \"proposals\"\n{rest}\n"
        )
    };
    let feedback = "[\"explicit-feedback\"]";
    let interests_with = |rest: &str| binding("interests", feedback, "identity", rest);
    let interests = interests_with("");
    let style = binding("communication-style", feedback, "interaction", "");
    let description = binding("self-description", "[\"verified-work\"]", "identity", "");
    let manual = style.replace("\"proposals\"", "\"off\"");
    let automatic = |source: &str| source.replace("\"proposals\"", "\"allowlisted-automatic\"");
    let evolution = |mode: &str, source: &str| format!("[evolution]\nmode = {mode}\n{source}");
    let allowed = "\"allowlisted-automatic\"\nautomatic_fields = [\"communication-style\"]";
    let declared = interests_with("seed = [\"art\"]");
    for valid in [
        interests.clone(),
        style.clone(),
        description.clone(),
        evolution(allowed, &automatic(&style)),
        evolution("\"off\"", &manual),
        // Contradictory learning flags are reported by the runtime.
        format!("[learning]\nenabled = false\n{style}"),
        // The declared value wins over a seed.
        format!("[personality]\ninterests = [\"music\"]\n{declared}"),
    ] {
        toml::from_str::<PersonaDefinition>(&valid)?;
    }

    // Shape errors of the closed schema.
    for invalid in [
        binding("gender", feedback, "identity", ""),
        binding("interests", "[\"clipboard\"]", "identity", ""),
        binding("interests", feedback, "marketing", ""),
        interests_with("script = \"x\""),
        interests_with("seed = 1"),
        interests_with("bounds = { max_chars = -1 }"),
        interests_with("bounds = { max_words = 1 }"),
        interests.replace("mode = \"proposals\"\n", ""),
        interests.replace("purpose = \"identity\"\n", ""),
        interests.replace("sources = [\"explicit-feedback\"]\n", ""),
    ] {
        assert!(
            toml::from_str::<PersonaDefinition>(&invalid).is_err(),
            "{invalid}"
        );
    }

    // Every semantic error names its binding, never the authored seed.
    let rejected = |field: &str, invalid: String| -> TestResult {
        let Err(error) = toml::from_str::<PersonaDefinition>(&invalid) else {
            return Err(TestError::Unexpected(invalid));
        };
        let message = error.message();
        assert!(
            message.contains(&format!("persona.reflection.{field}: ")),
            "{invalid}: {message}"
        );
        assert!(!message.contains("canary"), "{invalid}");
        Ok(())
    };
    let labels: Vec<_> = (0..=MAX_LABELS)
        .map(|i| format!("\"canary {i}\""))
        .collect();
    let too_many = format!("seed = [{}]", labels.join(", "));
    for (field, sources, purpose, rest) in [
        ("interests", "[]", "identity", ""),
        ("interests", "[\"diary\", \"diary\"]", "identity", ""),
        ("interests", feedback, "work", ""),
        ("traits", feedback, "research", ""),
        ("humor", feedback, "interaction", ""),
        ("communication-style", feedback, "identity", ""),
        ("relationship-style", feedback, "work", ""),
        ("working-style", feedback, "identity", ""),
        (
            "communication-style",
            "[\"verified-work\"]",
            "interaction",
            "",
        ),
        ("interests", "[\"verified-work\"]", "research", ""),
        (
            "interests",
            feedback,
            "identity",
            "bounds = { max_chars = 0 }",
        ),
        (
            "interests",
            feedback,
            "identity",
            "bounds = { max_chars = 97 }",
        ),
        (
            "self-description",
            feedback,
            "identity",
            "bounds = { max_chars = 1025 }",
        ),
        (
            "interests",
            feedback,
            "identity",
            "bounds = { max_entries = 0 }",
        ),
        (
            "interests",
            feedback,
            "identity",
            "bounds = { max_entries = 17 }",
        ),
        (
            "humor",
            feedback,
            "identity",
            "bounds = { max_entries = 1 }",
        ),
        ("interests", feedback, "identity", "seed = \"canary\""),
        ("humor", feedback, "identity", "seed = [\"canary\"]"),
        ("interests", feedback, "identity", "seed = []"),
        ("interests", feedback, "identity", too_many.as_str()),
        (
            "interests",
            feedback,
            "identity",
            "seed = [\"canary\", \"canary\"]",
        ),
        (
            "interests",
            feedback,
            "identity",
            "seed = [\"canary a\", \"canary b\"]\nbounds = { max_entries = 1 }",
        ),
        (
            "interests",
            feedback,
            "identity",
            "seed = [\"canary\"]\nbounds = { max_chars = 5 }",
        ),
        (
            "humor",
            feedback,
            "identity",
            "seed = \"canary\"\nbounds = { max_chars = 5 }",
        ),
        ("humor", feedback, "identity", "seed = \"canary\\u202E\""),
        ("humor", feedback, "identity", "seed = \"\""),
    ] {
        rejected(field, binding(field, sources, purpose, rest))?;
    }
    for (field, invalid) in [
        ("communication-style", evolution("\"off\"", &style)),
        ("communication-style", automatic(&style)),
        (
            "communication-style",
            evolution("\"proposals\"", &automatic(&style)),
        ),
        ("interests", evolution(allowed, &automatic(&interests))),
        (
            "self-description",
            evolution(allowed, &automatic(&description)),
        ),
    ] {
        rejected(field, invalid)?;
    }
    Ok(())
}

#[test]
fn local_date_projection_observes_leap_day_rule_without_storing_derived_age() -> TestResult {
    let date = |text| PersonaDate::parse(text).map_err(ctx("calendar date"));
    let feb29 = date("2000-02-29")?;
    let calendar = |leap_day| PersonaAge::BirthDate {
        birth_date: feb29,
        timezone: "Europe/Berlin".to_owned(),
        leap_day,
    };
    let february = calendar(LeapDay::February28);
    let march = calendar(LeapDay::March1);
    assert_eq!(march.anniversary_in(2000), None);
    assert_eq!(march.anniversary_in(2023), Some(date("2023-03-01")?));
    assert_eq!(february.anniversary_in(2023), Some(date("2023-02-28")?));
    assert_eq!(march.anniversary_in(2024), Some(date("2024-02-29")?));
    assert_eq!(march.age_on(date("1999-12-31")?), None);
    assert_eq!(march.age_on(date("2000-02-29")?), Some(0));
    assert_eq!(february.age_on(date("2023-02-27")?), Some(22));
    assert_eq!(february.age_on(date("2023-02-28")?), Some(23));
    assert_eq!(march.age_on(date("2023-02-28")?), Some(22));
    assert_eq!(march.age_on(date("2023-03-01")?), Some(23));
    assert_eq!(march.age_on(date("2024-02-28")?), Some(23));
    assert_eq!(march.age_on(date("2024-02-29")?), Some(24));
    Ok(())
}

#[test]
fn age_anchor_uses_actual_next_annual_occurrence_and_fixed_age_has_no_calendar() -> TestResult {
    let date = |text| PersonaDate::parse(text).map_err(ctx("calendar date"));
    let anchored = PersonaAge::Anchored {
        years: 17,
        as_of_local_date: date("2025-12-31")?,
        birthday: Some(MonthDay { month: 1, day: 1 }),
        timezone: "UTC".to_owned(),
        leap_day: LeapDay::default(),
    };
    assert_eq!(anchored.age_on(date("2025-12-30")?), None);
    assert_eq!(anchored.age_on(date("2025-12-31")?), Some(17));
    assert_eq!(anchored.age_on(date("2026-01-01")?), Some(18));
    assert_eq!(anchored.age_on(date("2026-12-31")?), Some(18));
    assert_eq!(anchored.age_on(date("2027-01-01")?), Some(19));

    assert_eq!(anchored.anniversary_in(2025), None);
    assert_eq!(anchored.anniversary_in(2026), Some(date("2026-01-01")?));
    let fixed = PersonaAge::Fixed { years: 17 };
    assert_eq!(fixed.anniversary_in(2026), None);
    let omitted = PersonaAge::Unspecified {};
    assert_eq!(omitted.anniversary_in(2026), None);
    assert_eq!(omitted.age_on(date("2026-01-01")?), None);
    assert_eq!(fixed.age_on(date("2025-12-31")?), Some(17));
    assert_eq!(fixed.age_on(date("2035-12-31")?), Some(17));
    Ok(())
}
