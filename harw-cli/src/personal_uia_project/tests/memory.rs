//! Turns of project conversations on real stores: what each of them reads from
//! other projects, in which order, and what stays when a release ends.

use harw_home::{
    ProjectId as HomeProjectId,
    project_registry::{PolicyChange, deselect_source, select_source, update_policy},
};
use harw_memory::{
    Fact, FactScope, FactStore, FactType,
    facts::{FactTerms, Sensitivity},
};
use harw_protocol::{Cursor, ToolCallResult};
use harw_runtime::personal_tools::PersonalToolAuthority as _;
use harw_tools::{ToolCall, ToolName};
use harw_types::ToolCallId;
use time::{Duration, OffsetDateTime};

use super::super::{
    facts::{Forgotten, Stored},
    ledger,
};
use super::*;
use crate::runtime_entry::memory_fixture::tree;

/// The first assistant with the projects "garden" and "shed".
struct Two {
    case: Case,
    garden: HomeProjectId,
    shed: HomeProjectId,
}

impl Two {
    fn new() -> TestResult<Self> {
        let case = Case::new()?;
        let folder = case.world.isolated("shed")?;
        let shed = case
            .records()?
            .into_iter()
            .find(|record| record.canonical_root == folder);
        let garden = case
            .records()?
            .into_iter()
            .find(|record| record.canonical_root == case.folder);
        Ok(Self {
            garden: some_or(garden, "garden")?.id,
            shed: some_or(shed, "shed")?.id,
            case,
        })
    }

    fn record(&self, project: &HomeProjectId) -> TestResult<ProjectRecord> {
        let found = self
            .case
            .records()?
            .into_iter()
            .find(|record| record.id == *project);
        some_or(found, "project")
    }

    fn principal(&self) -> TestResult<UiaPrincipal> {
        Ok(self.case.scope(&self.case.hosted.first)?.principal)
    }

    fn change(&self, project: &HomeProjectId, change: PolicyChange) -> TestResult {
        let revision = self.record(project)?.revision;
        update_policy(
            &self.case.world.home,
            project,
            &self.principal()?,
            revision,
            change,
        )
        .map(drop)
        .map_err(ctx("change switches"))
    }

    fn release(&self, released: bool) -> TestResult {
        let change = PolicyChange {
            released: Some(released),
            ..PolicyChange::default()
        };
        self.change(&self.shed, change)
    }

    /// The garden may read the current release of the shed.
    fn select(&self) -> TestResult {
        let (home, revision) = (&self.case.world.home, self.record(&self.garden)?.revision);
        select_source(home, &self.garden, &self.principal()?, revision, &self.shed)
            .map(drop)
            .map_err(ctx("select source"))
    }

    fn deselect(&self) -> TestResult {
        let (home, revision) = (&self.case.world.home, self.record(&self.garden)?.revision);
        deselect_source(home, &self.garden, &self.principal()?, revision, &self.shed)
            .map(drop)
            .map_err(ctx("deselect source"))
    }

    fn connect(&self) -> TestResult {
        let change = PolicyChange {
            read_projects: Some(true),
            ..PolicyChange::default()
        };
        self.change(&self.garden, change)?;
        self.release(true)?;
        self.select()
    }

    fn conversation(
        &self,
        record: &PersonalUiaRecord,
        project: &HomeProjectId,
    ) -> TestResult<ProjectConversation> {
        let project = some_or(wire_project(project), "project id")?;
        let member = member(record);
        let opened = visit(&self.case.assistants, record, &member)
            .open(&self.case.catalog, &project, &|| true)
            .map_err(ctx("open conversation"))?;
        ready(opened)
    }

    fn turn(&self, project: &HomeProjectId) -> TestResult<Arc<ProjectTurn>> {
        self.turn_of(&self.case.hosted.first, project, None)
    }

    fn turn_of(
        &self,
        record: &PersonalUiaRecord,
        project: &HomeProjectId,
        days: Option<u16>,
    ) -> TestResult<Arc<ProjectTurn>> {
        let opened = self.conversation(record, project)?;
        let head = head(&opened)?;
        ProjectTurn::open(Arc::new(opened), head, true, days).map_err(ctx("open turn"))
    }

    /// The projects that ever read the memory of the shed.
    fn shed_readers(&self) -> TestResult<usize> {
        let scope = self.case.scope(&self.case.hosted.first)?;
        let part = self.record(&self.shed)?.part_id(&scope.principal);
        let part = harw_memory::PartId::parse(part.as_str()).map_err(ctx("part id"))?;
        let stored = scope.part_store().load(&part).map_err(ctx("load part"))?;
        Ok(some_or(stored, "part of the shed")?.readers().len())
    }

    fn tools(&self, turn: &Arc<ProjectTurn>) -> TestResult<ProjectTools> {
        Ok(ProjectTools::new(
            Arc::clone(turn),
            self.case.world.home.clone(),
            Arc::new(self.case.hosted.catalog()?),
            self.case.hosted.first.clone(),
        ))
    }
}

impl Case {
    fn records(&self) -> TestResult<Vec<ProjectRecord>> {
        self.scope(&self.hosted.first)?
            .records()
            .map_err(ctx("read registry"))
    }
}

fn head(conversation: &ProjectConversation) -> TestResult<Cursor> {
    let counted = Counted::of(&conversation.transcripts, &conversation.session)
        .map_err(ctx("count transcript"))?;
    Ok(Cursor {
        generation: 0,
        durable: counted.records,
        live: 0,
    })
}

fn keep(turn: &ProjectTurn, title: &str, text: &str) -> TestResult<String> {
    match turn.remember(title, text, None) {
        Stored::Saved { name } => Ok(name),
        other => Err(TestError::Unexpected(format!("{other:?}"))),
    }
}

/// Set the mark of the owner on one own fact.
fn mark(turn: &ProjectTurn, name: &str, sensitivity: Sensitivity) -> TestResult {
    let store = own_store(turn)?;
    let fact = some_or(store.read(name).map_err(ctx("read fact"))?, "fact")?;
    let terms = FactTerms {
        sensitivity,
        ..FactTerms::default()
    };
    store
        .write_with_terms(&fact, terms)
        .map_err(ctx("mark fact"))
}

fn own_store(turn: &ProjectTurn) -> TestResult<FactStore> {
    FactStore::open(turn.part_root().join("memories"), FactScope::Project).map_err(ctx("own store"))
}

fn message(turn: &ProjectTurn) -> TestResult {
    say(&turn.conversation.transcripts, turn.session())
}

fn section(turn: &ProjectTurn, text: &str) -> String {
    turn.memory_section(text).unwrap_or_default()
}

fn foreign(turn: &ProjectTurn, text: &str) -> String {
    turn.sources_section(text).unwrap_or_default()
}

/// The data below the guidance of a section.
fn body(section: &str) -> TestResult<Value> {
    let (_, data) = some_or(section.split_once("\n\n"), "data of the section")?;
    serde_json::from_str(data).map_err(ctx("parse section"))
}

fn call(name: &str, arguments: Value) -> ToolCall {
    ToolCall {
        id: ToolCallId::from_str("call-1"),
        name: ToolName::new(name),
        arguments,
    }
}

fn value(result: ToolCallResult) -> TestResult<Value> {
    match result {
        ToolCallResult::Success { value } => Ok(value),
        ToolCallResult::Error { message } => Err(TestError::Unexpected(message)),
    }
}

fn count(value: &Value) -> usize {
    value.as_array().map_or(0, Vec::len)
}

#[test]
fn projects_and_assistants_keep_their_facts_apart() -> TestResult {
    let two = Two::new()?;
    let (garden, shed) = (two.turn(&two.garden)?, two.turn(&two.shed)?);
    keep(&garden, "Canary garden", "heron canary")?;
    keep(&shed, "Canary shed", "badger canary")?;
    assert!(section(&garden, "canary").contains("heron"));
    assert!(!section(&garden, "canary").contains("badger"));
    assert!(section(&shed, "canary").contains("badger"));
    assert!(!section(&shed, "canary").contains("heron"));

    // Another assistant in the same project has a part of its own.
    let other = two.turn_of(&two.case.hosted.second, &two.garden, None)?;
    assert!(other.memory_section("canary").is_none());
    // Nothing was selected, so nothing is said and nothing was read.
    assert!(garden.sources_section("canary").is_none());
    let general = two.case.world.home.join("profiles/default/memories/facts");
    assert!(!format!("{:?}", tree(&general)?).contains("canary"));
    assert_eq!(two.shed_readers()?, 0);
    Ok(())
}

#[test]
fn a_release_is_noted_before_it_is_read_and_its_end_hides_what_came_from_it() -> TestResult {
    let two = Two::new()?;
    keep(&*two.turn(&two.shed)?, "Paint", "The badger paint is blue")?;
    two.connect()?;

    // A release that matches nothing is not used.
    let first = two.turn(&two.garden)?;
    keep(&first, "Own paint", "The heron paint is red")?;
    assert!(!foreign(&first, "unrelated question").contains("badger"));
    assert_eq!(two.shed_readers()?, 0);
    assert!(foreign(&first, "which paint").contains("badger"));
    assert_eq!(two.shed_readers()?, 1);
    assert_eq!(
        first
            .ledger
            .load()
            .map_err(ctx("ledger"))?
            .open_sources()
            .len(),
        1
    );
    assert!(first.is_current() && first.withheld().is_empty());

    // From now on a new fact may depend on the shed.
    keep(&first, "Mixed", "Use the badger paint for the heron")?;
    let mixed = body(&section(&first, "mixed"))?;
    assert!(mixed["facts"][0]["title"] == json!("Mixed"));
    assert!(mixed["facts"][0]["from_released"] == json!(true));
    assert!(mixed["facts"][1]["from_released"].is_null());
    message(&first)?;

    // Without the selection the fact and the message are hidden.
    two.deselect()?;
    assert!(!first.is_current());
    assert!(first.withheld_now().is_none());
    assert!(matches!(
        first.remember("Late", "Too late", None),
        Stored::Not
    ));
    let second = two.turn(&two.garden)?;
    assert_eq!(second.withheld(), std::slice::from_ref(&(0..1)));
    let own = section(&second, "mixed paint");
    assert!(own.contains("Own paint") && !own.contains("Mixed") && !own.contains("badger"));
    assert_eq!(second.forget("mixed"), Forgotten::Nothing);

    // The same release brings the fact back, and the message stays hidden.
    two.select()?;
    let third = two.turn(&two.garden)?;
    assert!(section(&third, "mixed").contains("Mixed"));
    assert_eq!(third.withheld(), std::slice::from_ref(&(0..1)));

    // A new release is another one.
    two.release(false)?;
    assert!(!third.is_current());
    let ended = two.turn(&two.garden)?;
    assert!(ended.reads().sources.is_empty());
    let told = foreign(&ended, "which paint");
    assert!(told.contains("\"unreadable\":1") && !told.contains("badger"));
    two.release(true)?;
    two.deselect()?;
    two.select()?;
    let renewed = two.turn(&two.garden)?;
    assert!(!section(&renewed, "mixed").contains("Mixed"));
    assert!(foreign(&renewed, "which paint").contains("badger"));
    Ok(())
}

#[test]
fn the_section_and_the_search_share_one_limit_for_other_projects() -> TestResult {
    let two = Two::new()?;
    let shed = two.turn(&two.shed)?;
    for number in 0..12 {
        keep(&shed, &format!("Paint {number}"), "blue paint")?;
    }
    for number in 0..3 {
        keep(
            &shed,
            &format!("Novel {number}"),
            &"long story ".repeat(170),
        )?;
    }
    two.connect()?;

    let turn = two.turn(&two.garden)?;
    let told = foreign(&turn, "which paint");
    assert_eq!(told.matches("blue paint").count(), 8);
    assert!(body(&told)?["omitted"] == json!(true));
    let tools = two.tools(&turn)?;
    let found = value(tools.call(&call("search_project_memory", json!({"query": "paint"}))))?;
    assert_eq!(count(&found["other_projects"]), 0);
    assert!(found["omitted"] == json!(true) && found["already_shown"] == json!(8));

    // A fact that no longer fits is announced, not cut.
    let next = two.turn(&two.garden)?;
    let story = body(&foreign(&next, "novel"))?;
    assert_eq!(count(&story["facts"]), 1);
    assert!(story["omitted"] == json!(true));
    Ok(())
}

#[test]
fn a_new_text_keeps_the_mark_of_the_owner() -> TestResult {
    let two = Two::new()?;
    let turn = two.turn(&two.garden)?;
    let name = keep(&turn, "Gate code", "under the old stone")?;
    assert!(section(&turn, "gate").contains("old stone"));
    mark(&turn, &name, Sensitivity::Sensitive)?;

    let until = OffsetDateTime::now_utc() + Duration::days(30);
    let again = turn.remember("Gate code", "under the new stone", Some(until));
    assert_eq!(again, Stored::Saved { name: name.clone() });
    let terms = own_store(&turn)?.terms(&name).map_err(ctx("read terms"))?;
    let terms = some_or(terms, "terms")?;
    assert_eq!(terms.sensitivity, Sensitivity::Sensitive);
    assert!(terms.valid_until.is_some());
    assert!(!section(&turn, "gate").contains("stone"));
    Ok(())
}

#[test]
fn a_marked_copy_does_not_hide_the_same_fact_of_another_project() -> TestResult {
    let two = Two::new()?;
    let folder = two.case.world.isolated("barn")?;
    let barn = two
        .case
        .records()?
        .into_iter()
        .find(|record| record.canonical_root == folder);
    let barn = some_or(barn, "barn")?.id;
    let sources = [two.turn(&two.shed)?, two.turn(&barn)?];
    let mut names = Vec::new();
    for source in &sources {
        names.push(keep(source, "Paint", "blue paint")?);
    }
    two.connect()?;
    let change = PolicyChange {
        released: Some(true),
        ..PolicyChange::default()
    };
    two.change(&barn, change)?;
    let revision = two.record(&two.garden)?.revision;
    select_source(
        &two.case.world.home,
        &two.garden,
        &two.principal()?,
        revision,
        &barn,
    )
    .map_err(ctx("select barn"))?;

    // Whichever of both comes first, the unmarked copy is delivered.
    let (free, marked) = (Sensitivity::Unspecified, Sensitivity::Sensitive);
    for (marks, shown) in [
        ([free, free], 1),
        ([marked, free], 1),
        ([free, marked], 1),
        ([marked, marked], 0),
    ] {
        for ((source, name), sensitivity) in sources.iter().zip(&names).zip(marks) {
            mark(source, name, sensitivity)?;
        }
        let told = body(&foreign(&*two.turn(&two.garden)?, "paint"))?;
        assert_eq!(count(&told["facts"]), shown);
        assert_eq!(told["omitted"], json!(marks.contains(&marked)));
    }
    Ok(())
}

#[test]
fn a_fact_past_the_limit_of_the_owner_is_deleted() -> TestResult {
    let two = Two::new()?;
    let turn = two.turn(&two.garden)?;
    let recent = keep(&turn, "Recent", "still valid")?;
    let store = own_store(&turn)?;
    let old = OffsetDateTime::now_utc() - Duration::days(40);
    store
        .write(&Fact {
            name: "old".to_owned(),
            description: "Old".to_owned(),
            fact_type: FactType::Fact,
            scope: FactScope::Project,
            created: old,
            updated: old,
            confidence: 0.9,
            sources: Vec::new(),
            tags: Vec::new(),
            body: "long ago".to_owned(),
        })
        .map_err(ctx("write old fact"))?;
    let stored = |name: &str| store.read(name).map(|fact| fact.is_some());

    // No known limit deletes nothing.
    two.turn(&two.garden)?;
    assert!(stored("old").map_err(ctx("read"))?);
    two.turn_of(&two.case.hosted.first, &two.garden, Some(30))?;
    assert!(!stored("old").map_err(ctx("read"))?);
    assert!(stored(&recent).map_err(ctx("read"))?);
    Ok(())
}

#[test]
fn the_tools_keep_find_and_delete_only_in_this_project() -> TestResult {
    let two = Two::new()?;
    let turn = two.turn(&two.garden)?;
    let tools = two.tools(&turn)?;
    assert_eq!(tools.offered().len(), 3);
    let remember = |title: &str| {
        call(
            "remember_in_project",
            json!({"title": title, "text": "every second day"}),
        )
    };
    let names = ["Bewässerung", "Bewusserung", "水"]
        .map(|title| value(tools.call(&remember(title))).map(|saved| saved["name"].clone()));
    let [first, second, third] = names;
    let (first, second, third) = (first?, second?, third?);
    assert!(first != second && second != third && first != third);

    let search = || value(tools.call(&call("search_project_memory", json!({"query": "second"}))));
    assert_eq!(count(&search()?["this_project"]), 3);
    let forget = |name: &Value| {
        value(tools.call(&call("forget_in_project", json!({ "name": name }))))
            .map(|gone| gone["deleted"].clone())
    };
    assert_eq!(forget(&first)?, json!(true));
    assert_eq!(forget(&first)?, json!(false));
    assert_eq!(count(&search()?["this_project"]), 2);

    for wrong in [
        call(
            "remember_in_project",
            json!({"title": "a", "text": "b", "project": "shed"}),
        ),
        call("remember_in_project", json!({"title": "a\nb", "text": "c"})),
        call("forget_in_project", json!({"name": "../old"})),
        call("search_project_memory", json!({"query": ""})),
        call("web_search", json!({"query": "paint"})),
    ] {
        assert!(!tools.call(&wrong).is_success());
    }
    Ok(())
}

#[test]
fn nothing_is_kept_without_the_owners_permission_or_after_a_change() -> TestResult {
    let two = Two::new()?;
    let first = &two.case.hosted.first;
    let fact = call(
        "remember_in_project",
        json!({"title": "Plan", "text": "dig a pond"}),
    );
    let refused = |tools: &ProjectTools| match tools.call(&fact) {
        ToolCallResult::Error { message } => message.contains("Not saved."),
        ToolCallResult::Success { .. } => false,
    };

    // The message itself may not teach anything.
    let opened = two.conversation(first, &two.garden)?;
    let head = head(&opened)?;
    let quiet = ProjectTurn::open(Arc::new(opened), head, false, None).map_err(ctx("open turn"))?;
    let tools = two.tools(&quiet)?;
    assert!(tools.offered().len() == 2 && refused(&tools));

    // The owner excluded this conversation.
    let turn = two.turn(&two.garden)?;
    let tools = two.tools(&turn)?;
    let switch = two
        .case
        .hosted
        .directory(first)?
        .join(".personal-conversation-memory.json");
    let excluded = json!({"version": 1, "excluded": [turn.session().as_str()]});
    private_json(&switch, &excluded)?;
    assert!(refused(&tools));
    fs::remove_file(&switch).map_err(ctx("remove switch"))?;

    // The switches of the project changed during the turn.
    let guard = some_or(tools.guard(), "guard")?;
    assert!((guard.current)() && (guard.commit)());
    two.change(
        &two.garden,
        PolicyChange {
            read_general: Some(true),
            ..PolicyChange::default()
        },
    )?;
    two.change(
        &two.garden,
        PolicyChange {
            read_general: Some(false),
            ..PolicyChange::default()
        },
    )?;
    // A right that came and went withdraws nothing from this turn.
    assert!((guard.current)());
    two.case.world.damage_registry()?;
    assert!(!(guard.current)() && !(guard.commit)());
    assert!(refused(&tools) && tools.offered().is_empty());
    assert!(
        turn.memory_section("pond")
            .is_some_and(|told| !told.contains("dig"))
    );
    Ok(())
}

#[test]
fn a_transcript_counts_messages_apart_from_other_records() -> TestResult {
    let two = Two::new()?;
    let turn = two.turn(&two.garden)?;
    message(&turn)?;
    let transcripts = &turn.conversation.transcripts;
    TranscriptStore::new(transcripts)
        .append(&TranscriptRecord::new(
            turn.session().clone(),
            ThreadRef::from_str("root"),
            1,
            jiff::Timestamp::now(),
            RecordKind::Lifecycle,
            json!({"type": "turn_completed"}),
        ))
        .map_err(ctx("append receipt"))?;
    message(&turn)?;
    let counted = Counted::of(transcripts, turn.session()).map_err(ctx("count"))?;
    assert_eq!((counted.records, counted.items), (3, 2));

    // The head of the turn must be exactly this transcript.
    let opened = two.conversation(&two.case.hosted.first, &two.garden)?;
    let stale = Cursor {
        generation: 0,
        durable: 2,
        live: 0,
    };
    assert!(ProjectTurn::open(Arc::new(opened), stale, true, None).is_err());
    assert_eq!(two.turn(&two.garden)?.items, 2);
    Ok(())
}

#[test]
fn a_damaged_ledger_ends_every_turn_and_a_missing_one_hides_the_past() -> TestResult {
    let two = Two::new()?;
    let turn = two.turn(&two.garden)?;
    message(&turn)?;
    let file = turn.part_root().join(ledger::FILE);
    fs::remove_file(&file).map_err(ctx("remove ledger"))?;
    assert!(turn.withheld_now().is_none());
    // Opening a conversation with messages does not hide the loss.
    let unknown = two.turn(&two.garden)?;
    assert_eq!(unknown.withheld(), std::slice::from_ref(&(0..1)));

    private_file(&file, b"damaged")?;
    let opened = two.conversation(&two.case.hosted.first, &two.garden)?;
    let head = head(&opened)?;
    assert!(ProjectTurn::open(Arc::new(opened), head, true, None).is_err());
    assert_eq!(fs::read(&file).map_err(ctx("ledger"))?, b"damaged");
    Ok(())
}
