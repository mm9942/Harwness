//! The arguments of the model and what the host makes of them. The step to a
//! shown proposal is tested in `personal_uia_intents`.

use harw_tools::ToolName;
use harw_types::ToolCallId;
use jiff::civil::date;

use super::*;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

struct Fake {
    schedules: Vec<Target>,
    work: Vec<Target>,
    projects: Vec<String>,
}

impl Finder for Fake {
    fn schedules(&self) -> Result<Vec<Target>, Refusal> {
        Ok(self.schedules.clone())
    }

    fn work(&self) -> Result<Vec<Target>, Refusal> {
        Ok(self.work.clone())
    }

    fn projects(&self) -> Result<Vec<String>, Refusal> {
        Ok(self.projects.clone())
    }
}

fn target(kind: TargetKind, id: &str, label: &str) -> Target {
    Target {
        kind,
        id: id.to_owned(),
        revision: Some(1),
        label: label.to_owned(),
    }
}

fn fake() -> Fake {
    Fake {
        schedules: vec![
            target(TargetKind::Schedule, "one", "Garden"),
            target(TargetKind::Schedule, "two", "Garden shed"),
            target(TargetKind::Schedule, "three", "Taxes"),
        ],
        work: vec![target(TargetKind::Work, "job", "Site build")],
        projects: vec!["site".into(), "app".into()],
    }
}

fn now() -> TestResult<Zoned> {
    Ok(date(2026, 1, 6)
        .at(10, 0, 0, 0)
        .to_zoned(TimeZone::get("Europe/Berlin")?)?)
}

/// The order of a model, also with the nulls of a strict schema.
fn made(mut arguments: Value, finder: &Fake) -> TestResult<Result<Draft, Refusal>> {
    let fields = arguments.as_object_mut().ok_or("no object")?;
    fields.insert("evidence".into(), json!("the words"));
    for name in ["title", "url", "context", "which"] {
        fields.entry(name).or_insert(Value::Null);
    }
    let order: Order = serde_json::from_value(arguments)?;
    Ok(draft(order, finder, &now()?))
}

fn good(arguments: Value) -> TestResult<Draft> {
    made(arguments, &fake())?.map_err(|refusal| format!("{refusal:?}").into())
}

fn bad(arguments: Value, finder: &Fake) -> TestResult<Refusal> {
    made(arguments, finder)?
        .err()
        .ok_or_else(|| "accepted".into())
}

#[test]
fn the_schema_is_strict_and_offers_only_what_can_be_done() -> TestResult {
    let ToolSpec::Function(all) = spec(&now()?, &["site".to_owned()]);
    let schema = serde_json::to_value(&all.parameters)?;
    assert_eq!(schema["additionalProperties"], json!(false));
    let properties = schema["properties"].as_object().ok_or("no properties")?;
    assert_eq!(
        schema["required"].as_array().map(Vec::len),
        Some(properties.len())
    );
    let kinds = properties["kind"]["enum"].as_array().ok_or("no kinds")?;
    assert!(kinds.contains(&json!("execute")));
    for missing in ["plan", "do_not_generalize"] {
        assert!(!kinds.contains(&json!(missing)));
    }
    assert!(properties["project"].to_string().contains("site"));
    assert!(
        all.description
            .contains("2026-01-06T10:00 in Europe/Berlin")
    );
    // Every offered kind and every argument is understood.
    for kind in kinds {
        let kind: Kind = serde_json::from_value(kind.clone())?;
        let (needed, also) = kind.arguments();
        for name in needed.iter().chain(also) {
            assert!(properties.contains_key(*name), "{name}");
        }
    }

    let ToolSpec::Function(none) = spec(&now()?, &[]);
    let schema = serde_json::to_value(&none.parameters)?;
    assert!(!schema["properties"]["kind"].to_string().contains("execute"));
    assert!(schema["properties"].get("project").is_none());
    Ok(())
}

#[test]
fn arguments_of_another_kind_and_missing_ones_are_refused() -> TestResult {
    for arguments in [
        json!({"kind": "note"}),
        json!({"kind": "note", "text": "x", "title": "y"}),
        json!({"kind": "note", "text": "  "}),
        json!({"kind": "remind", "text": "x", "url": "https://example.org"}),
        json!({"kind": "remind", "text": "x", "due_at": "2026-01-07T09:00Z"}),
        json!({"kind": "remind", "text": "x", "due_at": "tomorrow at nine"}),
        json!({"kind": "remind", "text": "x", "repeat": {"every": "weekdays"}}),
        json!({"kind": "remind", "text": "x", "repeat": {"every": "day", "day": 3}}),
        json!({"kind": "remind", "text": "x", "repeat": {"every": "month", "day": 32}}),
        json!({"kind": "correct", "text": "x", "fact": "home:tea"}),
        json!({"kind": "correct", "text": "x", "fact": "tea", "fact_revision": 1}),
        json!({"kind": "correct", "text": "x", "fact": "home:tea", "fact_revision": 0}),
        json!({"kind": "persona", "field": "age", "value": "30"}),
        json!({"kind": "persona", "field": "name", "value": " "}),
        json!({"kind": "skip_learning", "text": "x"}),
        json!({"kind": "execute", "text": "x", "project": "/private/site"}),
    ] {
        let shown = arguments.to_string();
        assert_eq!(bad(arguments, &fake())?, Refusal::Arguments, "{shown}");
    }
    for arguments in [
        json!({"kind": "plan", "text": "x"}),
        json!({"kind": "note", "text": "x", "path": "/private"}),
    ] {
        assert!(made(arguments, &fake()).is_err());
    }
    Ok(())
}

#[test]
fn a_missing_or_past_time_is_a_question() -> TestResult {
    let draft = good(json!({"kind": "remind", "text": "call", "due_at": "2026-01-07T09:00"}))?;
    let Body::Remind {
        due_at: Some(due_at),
        time_zone,
        ..
    } = &draft.body
    else {
        return Err("no time".into());
    };
    assert_eq!(due_at.to_string(), "2026-01-07T08:00:00Z");
    assert!(time_zone == "Europe/Berlin" && draft.question.is_none());
    for arguments in [
        json!({"kind": "remind", "text": "call"}),
        json!({"kind": "remind", "text": "call", "due_at": "2026-01-06T09:00"}),
        json!({"kind": "remind", "text": "call", "due_at": "2026-03-29T02:30"}),
        json!({"kind": "remind", "text": "call", "repeat": {"every": "day", "days": null, "day": null}}),
        json!({"kind": "research", "text": "prices", "url": "https://example.org"}),
    ] {
        assert_eq!(good(arguments)?.question, Some(Question::Time));
    }
    for url in ["http://example.org", "https://example.org/?a=1"] {
        let draft = good(json!({"kind": "research", "text": "prices", "url": url}))?;
        assert_eq!(draft.question, Some(Question::Source));
        assert!(matches!(draft.body, Body::Research { url: None, .. }));
    }
    Ok(())
}

#[test]
fn the_host_finds_the_target_and_the_owner_chooses_between_several() -> TestResult {
    let one = good(json!({"kind": "cancel_schedule", "which": "TAXES"}))?;
    assert!(matches!(&one.body, Body::Cancel { target: Some(target) } if target.id == "three"));
    assert!(one.question.is_none() && one.candidates.is_empty());
    let several = good(json!({"kind": "cancel_schedule", "which": "garden"}))?;
    assert!(matches!(several.body, Body::Cancel { target: None }));
    assert_eq!(several.question, Some(Question::Schedule));
    assert_eq!(several.candidates.len(), 2);
    let watch = good(json!({"kind": "watch", "condition": "completed"}))?;
    assert!(matches!(&watch.body, Body::Watch { target: Some(target), .. } if target.id == "job"));
    assert_eq!(
        bad(
            json!({"kind": "cancel_work", "which": "nothing like it"}),
            &fake()
        )?,
        Refusal::NoTarget
    );
    // No refusal names what there is.
    for refusal in [Refusal::Arguments, Refusal::NotNow, Refusal::NoTarget] {
        assert!(!refusal.text().contains("Garden"));
    }

    let many = Fake {
        schedules: (0..20)
            .map(|number| target(TargetKind::Schedule, &format!("s{number}"), "Garden"))
            .collect(),
        ..fake()
    };
    let draft = made(json!({"kind": "cancel_schedule"}), &many)?.map_err(|_| "refused")?;
    assert_eq!(draft.candidates.len(), MAX_CANDIDATES);
    Ok(())
}

#[test]
fn work_starts_only_in_a_granted_project() -> TestResult {
    let named = good(json!({"kind": "execute", "text": "build", "project": "app"}))?;
    assert!(matches!(
        &named.body,
        Body::Execute { workspace: Some(name), .. } if name == "app"
    ));
    let open = good(json!({"kind": "execute", "text": "build"}))?;
    assert_eq!(open.question, Some(Question::Target));
    assert!(open.candidates.iter().all(|target| {
        target.kind == TargetKind::Project && target.valid() && target.revision.is_none()
    }));
    let mut finder = fake();
    finder.projects.truncate(1);
    let only =
        made(json!({"kind": "execute", "text": "build"}), &finder)?.map_err(|_| "refused")?;
    assert!(matches!(
        &only.body,
        Body::Execute { workspace: Some(name), .. } if name == "site"
    ));
    finder.projects.clear();
    assert_eq!(
        bad(json!({"kind": "execute", "text": "build"}), &finder)?,
        Refusal::NotNow
    );
    // A name that is no valid ID is still offered.
    let target = project_target("Mein Projekt");
    assert!(target.valid() && target.label == "Mein Projekt");
    Ok(())
}

#[test]
fn a_persona_field_gets_the_kind_of_value_that_it_has() -> TestResult {
    let draft = good(json!({"kind": "persona", "field": "traits", "value": "calm, curious,"}))?;
    let Body::PersonaPatch { fields } = &draft.body else {
        return Err("no patch".into());
    };
    let AssistantPersonaEdit::Set {
        value: AssistantPersonaValue::Labels { labels },
    } = &fields[0].edit
    else {
        return Err("no labels".into());
    };
    assert_eq!(labels, &["calm", "curious"]);
    let draft = good(
        json!({"kind": "correct", "text": "I like coffee", "fact": "home:tea", "fact_revision": 3}),
    )?;
    assert!(matches!(
        &draft.body,
        Body::Correct { target, .. } if target.id == "home:tea" && target.revision == Some(3)
    ));
    Ok(())
}

#[test]
fn the_persona_is_shown_without_any_value() -> TestResult {
    let shown = shown(4, &json!({"name": "Mira", "humor": "dry", "gender": null}));
    let fields = shown["fields"].as_object().ok_or("no fields")?;
    assert_eq!((shown["revision"].as_u64(), fields.len()), (Some(4), 16));
    assert_eq!(fields["name"], json!("set_by_owner"));
    assert_eq!(fields["humor"], json!("set_by_owner"));
    assert_eq!(fields["gender"], json!("inherited"));
    assert_eq!(fields["interests"], json!("inherited"));
    let text = shown.to_string();
    assert!(!text.contains("Mira") && !text.contains("dry"));
    Ok(())
}

#[test]
fn unknown_arguments_of_a_call_do_nothing() {
    let call = ToolCall {
        id: ToolCallId::new(),
        name: ToolName::new(PROPOSE.to_owned()),
        arguments: json!({"kind": "note", "evidence": "the words", "grant": "all"}),
    };
    let reply = parsed(&call, |_: Order| Reply::done(json!("noted")));
    assert!(!reply.result.is_success());
}
