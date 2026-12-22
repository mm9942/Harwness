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
