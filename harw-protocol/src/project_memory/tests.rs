use super::*;
use crate::ClientCaps;
use crate::test_support::{TestResult, ctx, missing};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn project(pair: &str) -> TestResult<ProjectId> {
    ProjectId::parse(&pair.repeat(16)).map_err(ctx("project ID"))
}

fn target() -> ProjectMemoryTarget {
    ProjectMemoryTarget {
        project_key: "notes".into(),
        instance_id: None,
    }
}

fn pin(pair: &str) -> TestResult<ProjectSourceSelection> {
    Ok(ProjectSourceSelection {
        project_id: project(pair)?,
        release_epoch: NonZeroU64::MIN,
    })
}

fn isolated() -> Value {
    json!({
        "project_key": "notes", "label": "Notes", "project_id": "a1".repeat(16),
        "part_id": "b2".repeat(32), "revision": 3, "state": "isolated",
        "settings": {"read_general": true, "include_unknown_origin": false,
                     "read_projects": false, "released": false}
    })
}

fn view(value: Value) -> TestResult<ProjectMemoryView> {
    serde_json::from_value(value).map_err(ctx("view"))
}

fn create(value: Value) -> TestResult<ProjectCreateParams> {
    serde_json::from_value(value).map_err(ctx("create params"))
}

fn update() -> TestResult<ProjectMemoryUpdateParams> {
    Ok(ProjectMemoryUpdateParams {
        target: target(),
        project_id: Some(project("a1")?),
        expected_revision: 3,
        read_general: Some(true),
        include_unknown_origin: None,
        read_projects: None,
        released: None,
        sources: None,
        confirmation: None,
    })
}

#[test]
fn ids_accept_only_their_exact_lower_case_hex() -> TestResult {
    let short = "a1".repeat(16);
    let long = "b2".repeat(32);
    assert_eq!(project("a1")?.as_str(), short);
    assert!(PartId::parse(&long).is_ok_and(|id| id.as_str() == long));
    assert!(ProjectConfirmation::parse(&long).is_ok());
    // The two lengths are never interchangeable.
    assert!(ProjectId::parse(&long).is_err());
    assert!(PartId::parse(&short).is_err());
    assert!(ProjectConfirmation::parse(&short).is_err());
    for bad in [
        String::new(),
        short[1..].to_owned(),
        format!("{short}a"),
        "A1".repeat(16),
        "g1".repeat(16),
        format!(" {}", &short[1..]),
    ] {
        assert!(ProjectId::parse(&bad).is_err());
        assert!(serde_json::from_value::<ProjectId>(json!(bad)).is_err());
    }
    let error = ProjectId::parse("PRIVATE").err();
    assert_eq!(
        error,
        Some(PortError::Protocol("invalid project ID".into()))
    );
    Ok(())
}

#[test]
fn debug_output_hides_every_id() -> TestResult {
    let badge = ProjectMemoryBadge {
        state: ProjectMemoryState::Isolated,
        project_id: Some(project("a1")?),
        part_id: Some(PartId::parse(&"b2".repeat(32)).map_err(ctx("part ID"))?),
        settings: None,
        learned_in: None,
    };
    let text = format!("{badge:?}");
    assert!(text.contains("ProjectId(..)") && text.contains("PartId(..)"));
    assert!(!text.contains("a1a1") && !text.contains("b2b2"));
    let confirmation = ProjectConfirmation::parse(&"c3".repeat(32)).map_err(ctx("confirmation"))?;
    assert_eq!(format!("{confirmation:?}"), "ProjectConfirmation(..)");
    Ok(())
}

#[test]
fn negotiation_needs_epoch_minor_both_caps_and_one_feature() {
    let good = HelloAck {
        wire_minor: PROJECT_MEMORY_WIRE_MINOR,
        host_epoch: 7,
        features: vec![PROJECT_MEMORY_V1.into()],
        granted: ClientCaps {
            steer: true,
            ..ClientCaps::OBSERVE
        },
    };
    assert!(negotiated(&good));
    let mut ack = good.clone();
    ack.host_epoch = 0;
    assert!(!negotiated(&ack));
    ack = good.clone();
    ack.wire_minor = 4;
    assert!(!negotiated(&ack));
    ack.wire_minor = SESSION_WIRE_MINOR + 1;
    assert!(!negotiated(&ack));
    ack = good.clone();
    ack.granted.steer = false;
    assert!(!negotiated(&ack));
    ack = good.clone();
    ack.granted.observe = false;
    assert!(!negotiated(&ack));
    ack = good.clone();
    ack.features.clear();
    assert!(!negotiated(&ack));
    ack = good;
    ack.features.push(PROJECT_MEMORY_V1.into());
    assert!(!negotiated(&ack));
}

#[test]
fn creation_switches_default_to_off_and_need_an_isolated_memory() -> TestResult {
    let plain = json!({"request_id": "r-1", "name": "Notes", "memory": "isolated"});
    let params = create(plain.clone())?;
    assert!(!params.read_general && !params.read_projects && !params.released);
    params.validate().map_err(ctx("isolated"))?;
    assert_eq!(
        serde_json::to_value(&params).map_err(ctx("encode"))?,
        plain,
        "defaults stay off the wire"
    );
    for switch in ["read_general", "read_projects", "released"] {
        let mut value = plain.clone();
        value[switch] = json!(true);
        create(value.clone())?
            .validate()
            .map_err(ctx("isolated switch"))?;
        value["memory"] = json!("normal");
        assert!(create(value)?.validate().is_err(), "{switch}");
    }
    for (field, bad) in [
        ("request_id", String::new()),
        ("request_id", "two words".into()),
        ("request_id", "r".repeat(MAX_CLIENT_MSG_ID_BYTES + 1)),
        ("name", String::new()),
        ("name", "two\nlines".into()),
        // 80 characters, but more bytes than a label may have.
        ("name", "\u{1f98a}".repeat(80)),
    ] {
        let mut value = plain.clone();
        value[field] = json!(bad);
        assert!(create(value)?.validate().is_err(), "{field}");
    }
    let mut future = plain;
    future["memory"] = json!("shared");
    assert!(create(future).is_err());
    Ok(())
}

#[test]
fn an_update_needs_a_consistent_change() -> TestResult {
    update()?.validate().map_err(ctx("one switch"))?;

    let mut empty = update()?;
    empty.read_general = None;
    assert!(empty.validate().is_err());

    let mut origin = update()?;
    origin.include_unknown_origin = Some(true);
    origin.validate().map_err(ctx("both switches"))?;
    origin.read_general = Some(false);
    assert!(origin.validate().is_err());

    let mut last = update()?;
    last.expected_revision = u64::MAX;
    assert!(last.validate().is_err());

    let mut no_key = update()?;
    no_key.target.project_key.clear();
    assert!(no_key.validate().is_err());
    Ok(())
}

#[test]
fn a_selection_is_bounded_unique_and_never_the_project_itself() -> TestResult {
    let mut params = update()?;
    params.read_general = None;
    let pins = |count: u8| {
        (0..count)
            .map(|index| pin(&format!("{index:02x}")))
            .collect::<TestResult<Vec<_>>>()
    };
    params.sources = Some(pins(16)?);
    params.validate().map_err(ctx("16 sources"))?;
    params.sources = Some(pins(17)?);
    assert!(params.validate().is_err());
    params.sources = Some(vec![pin("c3")?, pin("c3")?]);
    assert!(params.validate().is_err());
    params.sources = Some(vec![pin("a1")?]);
    assert!(params.validate().is_err());
    // An empty list clears the selection and is a change.
    params.sources = Some(Vec::new());
    params.validate().map_err(ctx("clear"))?;
    Ok(())
}

#[test]
fn revision_zero_registers_a_project_only_by_selecting_a_source() -> TestResult {
    let mut params = update()?;
    params.expected_revision = 0;
    params.read_general = None;
    params.sources = Some(vec![pin("c3")?]);
    assert!(params.validate().is_err(), "revision 0 has no project ID");
    params.project_id = None;
    params.validate().map_err(ctx("register"))?;
    params.released = Some(true);
    assert!(params.validate().is_err());
    params.released = None;
    params.expected_revision = 1;
    assert!(params.validate().is_err(), "a registered project has an ID");
    Ok(())
}

#[test]
fn relink_and_delete_need_a_registered_revision() -> TestResult {
    let mut relink = ProjectMemoryRelinkParams {
        project_key: "notes".into(),
        project_id: project("a1")?,
        expected_revision: 1,
        decision: ProjectFolderDecision::Moved,
        confirmation: None,
    };
    let mut delete = ProjectMemoryDeleteParams {
        target: target(),
        project_id: project("a1")?,
        part_id: PartId::parse(&"b2".repeat(32)).map_err(ctx("part ID"))?,
        expected_revision: 1,
        // Not a safe display name, but a possible folder name.
        name: " notes ".into(),
        delete_chats: false,
        confirmation: None,
    };
    relink.validate().map_err(ctx("relink"))?;
    delete.validate().map_err(ctx("delete"))?;
    for revision in [0, u64::MAX] {
        relink.expected_revision = revision;
        delete.expected_revision = revision;
        assert!(relink.validate().is_err() && delete.validate().is_err());
    }
    delete.expected_revision = 1;
    delete.name.clear();
    assert!(delete.validate().is_err());
    Ok(())
}

#[test]
fn every_request_rejects_an_extra_field_and_an_unknown_decision() -> TestResult {
    fn strict<T: DeserializeOwned>(mut value: Value) -> TestResult {
        assert!(serde_json::from_value::<T>(value.clone()).is_ok());
        value
            .as_object_mut()
            .ok_or_else(missing("request object"))?
            .insert("tenant".into(), json!("x"));
        assert!(serde_json::from_value::<T>(value).is_err());
        Ok(())
    }
    let id = "a1".repeat(16);
    let key = json!({"project_key": "notes"});
    strict::<ProjectMemoryTarget>(key.clone())?;
    strict::<ProjectCreateParams>(json!({"request_id": "r", "name": "N", "memory": "normal"}))?;
    strict::<ProjectMemoryUpdateParams>(
        json!({"target": key, "project_id": id, "expected_revision": 1, "released": false}),
    )?;
    let relink = json!({
        "project_key": "notes", "project_id": id, "expected_revision": 1, "decision": "part_of"
    });
    strict::<ProjectMemoryRelinkParams>(relink.clone())?;
    strict::<ProjectMemoryDeleteParams>(json!({
        "target": key, "project_id": id, "part_id": "b2".repeat(32),
        "expected_revision": 1, "name": "Notes"
    }))?;
    strict::<ProjectSourceSelection>(json!({"project_id": id, "release_epoch": 1}))?;

    let mut future = relink;
    future["decision"] = json!("merge");
    assert!(serde_json::from_value::<ProjectMemoryRelinkParams>(future).is_err());
    let unreleased = json!({"project_id": id, "release_epoch": 0});
    assert!(serde_json::from_value::<ProjectSourceSelection>(unreleased).is_err());
    Ok(())
}

#[test]
fn a_missing_switch_never_reads_as_off() -> TestResult {
    for switch in [
        "read_general",
        "include_unknown_origin",
        "read_projects",
        "released",
    ] {
        let mut value = isolated();
        value["settings"]
            .as_object_mut()
            .ok_or_else(missing("settings"))?
            .remove(switch);
        assert!(serde_json::from_value::<ProjectMemoryView>(value).is_err());
    }
    Ok(())
}

#[test]
fn replies_from_a_newer_host_decode_to_unknown() -> TestResult {
    let created: ProjectCreateResult =
        serde_json::from_value(json!({"result": "queued", "ticket": 1})).map_err(ctx("create"))?;
    assert!(matches!(created, ProjectCreateResult::Unknown));
    let change: ProjectMemoryChange =
        serde_json::from_value(json!({"result": "queued", "ticket": 1})).map_err(ctx("change"))?;
    assert!(matches!(change, ProjectMemoryChange::Unknown));
    let refused: ProjectCreateResult =
        serde_json::from_value(json!({"result": "refused", "reason": "future"}))
            .map_err(ctx("refusal"))?;
    assert!(matches!(
        refused,
        ProjectCreateResult::Refused {
            reason: ProjectCreateRefusal::Unknown,
            existing: None
        }
    ));
    let mut value = isolated();
    value["state"] = json!("archived");
    value["added_later"] = json!(true);
    assert_eq!(view(value)?.state, ProjectMemoryState::Unknown);
    Ok(())
}

#[test]
fn an_uncounted_number_of_entries_stays_distinct_from_zero() -> TestResult {
    let absent = view(isolated())?;
    assert_eq!(absent.unknown_origin_entries, None);
    let encoded = serde_json::to_value(&absent).map_err(ctx("encode"))?;
    assert_eq!(encoded, isolated());
    let mut counted = isolated();
    counted["unknown_origin_entries"] = json!(0);
    let zero = view(counted.clone())?;
    assert_eq!(zero.unknown_origin_entries, Some(0));
    assert_eq!(
        serde_json::to_value(&zero).map_err(ctx("encode zero"))?,
        counted
    );
    Ok(())
}

#[test]
fn a_view_matches_its_state_and_its_target() -> TestResult {
    view(isolated())?
        .validate_for(&target())
        .map_err(ctx("isolated"))?;
    for field in ["project_id", "part_id", "settings"] {
        let mut value = isolated();
        value
            .as_object_mut()
            .ok_or_else(missing("view"))?
            .remove(field);
        assert!(view(value)?.validate().is_err(), "{field}");
    }
    for (field, bad) in [
        ("state", json!("ordinary")),
        ("revision", json!(0)),
        ("label", json!("")),
        (
            "selected",
            json!([{"project_id": "a1".repeat(16), "release_epoch": 1}]),
        ),
    ] {
        let mut value = isolated();
        value[field] = bad;
        assert!(view(value)?.validate().is_err(), "{field}");
    }
    let unregistered = json!({
        "project_key": "notes", "label": "Notes", "revision": 0, "state": "ordinary"
    });
    view(unregistered)?
        .validate_for(&target())
        .map_err(ctx("unregistered"))?;

    let mut key = isolated();
    key["project_key"] = json!("other");
    assert!(view(key)?.validate_for(&target()).is_err());
    let mut instance = isolated();
    instance["instance_id"] = json!("assistant-1");
    assert!(view(instance)?.validate_for(&target()).is_err());
    Ok(())
}

#[test]
fn a_sources_reply_is_bounded_and_unique() -> TestResult {
    let rows = |count: usize| {
        let rows: Vec<Value> = (0..count)
            .map(|index| {
                json!({"project_id": format!("{index:032x}"), "label": "Notes", "release_epoch": 1})
            })
            .collect();
        serde_json::from_value::<ProjectMemorySourcesResult>(json!({"sources": rows}))
            .map_err(ctx("sources"))
    };
    rows(0)?.validate().map_err(ctx("no sources"))?;
    rows(MAX_ISOLATED_PROJECTS)?
        .validate()
        .map_err(ctx("full page"))?;
    assert!(rows(MAX_ISOLATED_PROJECTS + 1)?.validate().is_err());
    let mut twice = rows(1)?;
    twice.sources.extend(rows(1)?.sources);
    assert!(twice.validate().is_err());
    Ok(())
}

#[test]
fn a_creation_reply_must_match_the_request() -> TestResult {
    let params = create(json!({
        "request_id": "r-1", "name": "Notes", "memory": "isolated", "read_general": true
    }))?;
    let created = |memory: Value| -> TestResult<ProjectCreateResult> {
        serde_json::from_value(json!({"result": "created", "memory": memory}))
            .map_err(ctx("created"))
    };
    created(isolated())?
        .validate_for(&params)
        .map_err(ctx("matching reply"))?;
    let mut wider = isolated();
    wider["settings"]["released"] = json!(true);
    assert!(created(wider)?.validate_for(&params).is_err());
    let mut origin = isolated();
    origin["settings"]["include_unknown_origin"] = json!(true);
    assert!(created(origin)?.validate_for(&params).is_err());
    let mut instance = isolated();
    instance["instance_id"] = json!("assistant-1");
    assert!(created(instance)?.validate_for(&params).is_err());
    let ordinary = json!({
        "project_key": "notes", "label": "Notes", "project_id": "a1".repeat(16),
        "revision": 1, "state": "ordinary"
    });
    assert!(created(ordinary.clone())?.validate_for(&params).is_err());
    let normal = create(json!({"request_id": "r-1", "name": "Notes", "memory": "normal"}))?;
    created(ordinary)?
        .validate_for(&normal)
        .map_err(ctx("normal memory"))?;
    assert!(created(isolated())?.validate_for(&normal).is_err());

    let refused = ProjectCreateResult::Refused {
        reason: ProjectCreateRefusal::KnownParent,
        existing: Some(ProjectMemoryName {
            project_key: String::new(),
            label: "Notes".into(),
        }),
    };
    assert!(refused.validate_for(&params).is_err());
    Ok(())
}

#[test]
fn a_change_reply_moves_the_revision_forward() -> TestResult {
    let applied = ProjectMemoryChange::Applied {
        memory: Box::new(view(isolated())?),
    };
    applied
        .validate_for(&target(), Some(2))
        .map_err(ctx("next revision"))?;
    applied
        .validate_for(&target(), None)
        .map_err(ctx("relink"))?;
    assert!(applied.validate_for(&target(), Some(3)).is_err());
    let mut other = target();
    other.project_key = "other".into();
    assert!(applied.validate_for(&other, Some(2)).is_err());

    let conflict = ProjectMemoryChange::Conflict { revision: 3 };
    conflict
        .validate_for(&target(), Some(2))
        .map_err(ctx("conflict"))?;
    assert!(conflict.validate_for(&target(), Some(3)).is_err());
    let unavailable = serde_json::to_value(ProjectMemoryChange::Unavailable);
    assert_eq!(
        unavailable.map_err(ctx("encode"))?,
        json!({"result": "unavailable"})
    );
    Ok(())
}
