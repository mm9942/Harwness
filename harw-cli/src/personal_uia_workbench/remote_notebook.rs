//! Interleave real local commands with separately enrolled remote CAS reads.
use super::*;
use crate::personal_uia_workbench::setup::{
    notebook2_fixture as open, planning_fixture, workbench_fixture as visit,
};
use harw_protocol::uia::{
    AssistantNoteLinkKind, AssistantNoteLinkRef, AssistantNoteTarget,
    AssistantNotebook2Action as Full, AssistantNotebook2Change as Change,
    AssistantNotebook2Edit as Edit, AssistantNotebook2Result as Answer, AssistantPlanningAction,
    AssistantPlanningResult, AssistantTaskRow, AssistantWorkbenchAction as Request,
    AssistantWorkbenchResult as Reply,
};
use std::cell::Cell;

fn share(owner: &OwnerFixture, target: &Target, access: &str) -> TestResult<Value> {
    let args = ["share", "--access", access];
    let preview = invoke(owner, target, &args, b"")?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing share review")?;
    invoke(
        owner,
        target,
        &[args.as_slice(), &["--confirm", token]].concat(),
        b"",
    )
}

fn list() -> Request {
    Request::List {
        query: String::new(),
        archived: false,
        offset: 0,
    }
}

fn save(expected: u64, text: &str) -> Request {
    Request::Save {
        id: "shared".into(),
        expected,
        text: text.into(),
    }
}

#[test]
fn independent_share_stale_grant_delayed_write_conflict_and_deleted_replay() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, other, _, _) = enroll(root.path())?;
    let enabled = invoke(&owner, &other, &["enable"], b"")?;
    invoke(
        &owner,
        &other,
        &[
            "enable",
            "--confirm",
            enabled["confirmation"].as_str().ok_or("no enrollment")?,
        ],
        b"",
    )?;
    assert!(visit(&owner.home, &origin, list(), None, &|| true).is_err());
    let review = invoke(&owner, &origin, &["share", "--access", "edit"], b"")?;
    let token = review["confirmation"].as_str().ok_or("missing review")?;
    assert!(
        invoke(
            &owner,
            &other,
            &["share", "--access", "edit", "--confirm", token],
            b""
        )
        .is_err()
    );
    assert!(
        invoke(
            &owner,
            &origin,
            &["share", "--access", "read", "--confirm", token],
            b""
        )
        .is_err()
    );
    share(&owner, &origin, "read")?;
    let read = visit(&owner.home, &origin, list(), None, &|| true)?;
    assert!(!read.writable);
    assert!(
        visit(
            &owner.home,
            &origin,
            save(0, "denied"),
            Some(read.sharing_revision),
            &|| true
        )
        .is_err()
    );
    share(&owner, &origin, "edit")?;
    assert!(read.witness.while_current(&mut || Ok(())).is_err());
    let revision = visit(&owner.home, &origin, list(), None, &|| true)?.sharing_revision;
    assert_ne!(revision, read.sharing_revision);
    assert!(
        visit(
            &owner.home,
            &origin,
            save(0, "stale"),
            Some(read.sharing_revision),
            &|| true
        )
        .is_err()
    );
    assert!(visit(&owner.home, &other, list(), None, &|| true).is_err());
    let attached = Cell::new(true);
    assert!(
        visit(
            &owner.home,
            &origin,
            save(0, "revoked at commit"),
            Some(revision),
            &|| attached.replace(false)
        )
        .is_err()
    );
    let call = |action| visit(&owner.home, &origin, action, Some(revision), &|| true);
    assert!(matches!(call(list())?.result, Reply::Notes { rows, .. } if rows.is_empty()));
    let answer = call(save(0, "private marker"))?;
    assert!(matches!(
        answer.result,
        Reply::Saved {
            revision: 1,
            replay: false,
            ..
        }
    ));
    assert!(matches!(
        call(save(0, "private marker"))?.result,
        Reply::Saved { replay: true, .. }
    ));
    let get = || Request::Get {
        id: "shared".into(),
    };
    let snapshot = call(get())?;
    assert!(matches!(snapshot.result, Reply::Note { text, .. } if text == "private marker"));
    assert!(
        !fs::read(origin.instance_dir().join("personal-notebook.v1"))?
            .windows(b"private marker".len())
            .any(|bytes| bytes == b"private marker")
    );
    invoke(
        &owner,
        &other,
        &["edit", "--id", "shared", "--revision", "1"],
        b"concurrent edit",
    )?;
    assert!(snapshot.witness.while_current(&mut || Ok(())).is_err());
    assert!(matches!(
        call(save(1, "stale overwrite"))?.result,
        Reply::Conflict {
            current_revision: Some(2),
            ..
        }
    ));
    assert!(matches!(call(get())?.result, Reply::Note { text, .. } if text == "concurrent edit"));
    let delete = || Request::Delete {
        id: "shared".into(),
        expected: 2,
    };
    assert!(matches!(
        call(delete())?.result,
        Reply::Saved {
            deleted: true,
            replay: false,
            ..
        }
    ));
    assert!(matches!(
        call(delete())?.result,
        Reply::Saved {
            deleted: true,
            replay: true,
            ..
        }
    ));
    assert!(matches!(
        call(save(0, "private marker"))?.result,
        Reply::Saved {
            revision: 1,
            current_revision: 3,
            deleted: true,
            replay: true,
            ..
        }
    ));
    assert!(call(get()).is_err());
    share(&owner, &origin, "off")?;
    assert!(call(list()).is_err());
    share(&owner, &origin, "edit")?;
    assert!(call(list()).is_err());
    Ok(())
}

#[test]
fn schedule_and_setup_authority_do_not_travel_with_notebook_edit() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, expiry, _) = enroll(root.path())?;
    share(&owner, &origin, "edit")?;
    let revision = visit(&owner.home, &origin, list(), None, &|| true)?.sharing_revision;
    let call = |action| visit(&owner.home, &origin, action, Some(revision), &|| true);
    let source = ContentDigest::of(b"bootstrap");
    let proof = setup_handoff(&owner.home, &origin, source, None, || true)?;
    setup_handoff(&owner.home, &origin, source, Some((proof, expiry)), || true)?;
    assert!(matches!(call(list())?.result, Reply::Notes { rows, .. } if rows.is_empty()));
    assert!(
        call(Request::Get {
            id: format!("setup-{source}")
        })
        .is_err()
    );
    call(save(0, "approved reminder"))?;
    let due = Timestamp::now()
        .checked_add(SignedDuration::from_secs(60))?
        .to_string();
    let deadline = expiry.to_string();
    let args = [
        "remind",
        "--id",
        "private",
        "--note",
        "shared",
        "--revision",
        "1",
        "--due-at",
        &due,
        "--expires-at",
        &deadline,
    ];
    let preview = invoke(&owner, &origin, &args, b"")?;
    let token = preview["confirmation"].as_str().ok_or("no confirmation")?;
    invoke(
        &owner,
        &origin,
        &[args.as_slice(), &["--confirm", token]].concat(),
        b"",
    )?;
    assert!(matches!(call(Request::Scheduled { offset: 0 })?.result,
        Reply::Scheduled { rows, .. } if rows.len() == 1 && rows[0].id == "private"));
    assert!(matches!(
        call(save(1, "must not redirect existing reminder"))?.result,
        Reply::Protected { .. }
    ));
    assert!(matches!(
        call(Request::Delete {
            id: "shared".into(),
            expected: 1
        })?
        .result,
        Reply::Protected { .. }
    ));
    assert!(matches!(call(Request::Get { id: "shared".into() })?.result,
        Reply::Note { note, text } if note.protected && text == "approved reminder"));
    Ok(())
}

#[test]
fn one_selected_turn_is_create_only_and_never_implicitly_schedules_or_sends() -> TestResult {
    use harw_protocol::uia::{
        AssistantAvailability, AssistantHistoryMessage, AssistantHistoryPage, AssistantHistoryRole,
        AssistantInstanceRef, AssistantNoteSuggestion, AssistantPresentationSnapshot,
        CoordinatorRef,
    };
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, epoch) = enroll(root.path())?;
    let view = AssistantPresentationSnapshot {
        instance: AssistantInstanceRef {
            key: owner.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: owner.record.coordinator_node.clone(),
                key_fingerprint: owner.record.coordinator_key,
                epoch,
            },
        },
        definition: owner.record.definition.clone(),
        config_revision: owner.record.config_revision,
        display_name: "Fixture".into(),
        description: None,
        avatar: None,
        availability: AssistantAvailability::Available,
        last_verified_unix: NonZeroU64::MIN,
        capabilities: vec![
            AssistantCapability::Discover,
            AssistantCapability::ReadConversation,
            AssistantCapability::SendMessage,
        ],
        unread_count: None,
    };
    let page = AssistantHistoryPage {
        instance: view.instance.clone(),
        config_revision: view.config_revision,
        messages: vec![AssistantHistoryMessage {
            id: harw_types::ItemId::from_str("visible-turn"),
            role: AssistantHistoryRole::Assistant,
            text: "A film fact.\n/remind somebody now".into(),
            truncated: false,
        }],
        next: None,
        submit_proof: None,
    };
    let draft = || AssistantNoteSuggestion::from_visible(&view, &page, "visible-turn");
    let id = draft()?.id().to_owned();
    let save = || draft()?.into_save(&view, &page);
    // Constructing a draft grants nothing, even on an already enrolled device.
    assert!(
        visit(
            &owner.home,
            &origin,
            save()?,
            Some(NonZeroU64::MIN),
            &|| true
        )
        .is_err()
    );
    share(&owner, &origin, "edit")?;
    let lookup = || Request::List {
        query: id.clone(),
        archived: true,
        offset: 0,
    };
    let read = visit(&owner.home, &origin, lookup(), None, &|| true)?;
    assert!(matches!(read.result,Reply::Notes{rows,..} if rows.is_empty()));
    let call = |action| {
        visit(
            &owner.home,
            &origin,
            action,
            Some(read.sharing_revision),
            &|| true,
        )
    };
    for expected in [false, true] {
        assert!(
            matches!(call(save()?)?.result,Reply::Saved { revision:1, replay, .. } if replay == expected)
        );
    }
    assert!(matches!(call(lookup())?.result,Reply::Notes{rows,..}
        if rows.len()==1 && rows[0].id==id && !rows[0].protected));
    assert!(matches!(call(Request::Scheduled{offset:0})?.result,
        Reply::Scheduled{rows,..} if rows.is_empty()));
    assert!(
        matches!(call(Request::Get{id:id.clone()})?.result,Reply::Note{text,..} if text==page.messages[0].text)
    );
    assert!(matches!(
        call(Request::Save {
            id: id.clone(),
            expected: 0,
            text: "substitute".into()
        })?
        .result,
        Reply::Conflict { .. }
    ));
    Ok(())
}

/// One device with the second notebook version open for editing.
struct Desk<'a> {
    owner: &'a OwnerFixture,
    target: &'a Target,
    revision: NonZeroU64,
}

impl<'a> Desk<'a> {
    fn new(owner: &'a OwnerFixture, target: &'a Target) -> TestResult<Self> {
        share(owner, target, "edit")?;
        let list = Full::List {
            query: String::new(),
            archived: false,
            offset: 0,
        };
        let revision = open(&owner.home, target, None, list, &|| true)?
            .0
            .sharing_revision;
        Ok(Self {
            owner,
            target,
            revision,
        })
    }

    fn call(&self, action: Full, attached: &dyn Fn() -> bool) -> Result<Answer, HostError> {
        let revision = Some(self.revision);
        open(&self.owner.home, self.target, revision, action, attached)
            .map(|(reply, _)| reply.result)
    }

    fn preview(&self, change: &Change) -> TestResult<Answer> {
        let change = change.clone();
        Ok(self.call(Full::Preview { change }, &|| true)?)
    }

    fn refused(&self, change: &Change) -> TestResult<bool> {
        Ok(matches!(self.preview(change)?, Answer::Protected { .. }))
    }

    fn confirmed(&self, change: &Change) -> TestResult<Full> {
        let Answer::Review {
            review,
            review_until,
            ..
        } = self.preview(change)?
        else {
            return Err("missing review".into());
        };
        Ok(Full::Apply {
            change: change.clone(),
            review,
            review_until,
        })
    }

    /// Apply the change and repeat the same request.
    fn twice(&self, change: &Change) -> TestResult {
        let apply = self.confirmed(change)?;
        for repeated in [false, true] {
            assert!(matches!(
                self.call(apply.clone(), &|| true)?,
                Answer::Applied { replay, .. } if replay == repeated
            ));
        }
        Ok(())
    }

    /// Revision and kinds of the links of a note.
    fn links(&self, id: &str) -> TestResult<(u64, Vec<AssistantNoteLinkKind>)> {
        match self.call(Full::Get { id: id.into() }, &|| true)? {
            Answer::Note { note, links, .. } => {
                Ok((note.revision, links.iter().map(|link| link.kind).collect()))
            }
            _ => Err("no note".into()),
        }
    }
}

fn change(id: &str, expected: u64, edit: Edit) -> Change {
    Change {
        id: id.into(),
        expected,
        edit,
        schedules: None,
    }
}

/// Preview and confirm one owner change of the memory spaces.
fn spaces(owner: &OwnerFixture, root: &Path, id: &str, action: &[&str]) -> TestResult {
    let args = [&["spaces", "--mutation-id", id][..], action].concat();
    let call = |token| result_command(&owner.home, root, ORIGIN, INSTANCE, &args, token, &[]);
    let preview = call(None)?;
    let token = preview["confirmation"]
        .as_str()
        .ok_or("missing memory review")?;
    assert_eq!(call(Some(token))?["state"], "applied");
    Ok(())
}

#[test]
fn a_note_becomes_one_fact_only_with_the_memory_release_of_the_device() -> TestResult {
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, _) = enroll(root.path())?;
    let desk = Desk::new(&owner, &origin)?;
    for (note, text) in [("trip", "The train leaves at nine."), ("hotel", "Room 12.")] {
        let args = ["create", "--id", note];
        invoke(&owner, &origin, &args, text.as_bytes())?;
    }
    let keep = |note: &str| {
        let edit = Edit::Remember {
            space: "ideas".into(),
            fact: "train".into(),
        };
        change(note, 1, edit)
    };
    let expiry = Timestamp::now()
        .checked_add(SignedDuration::from_secs(1800))?
        .to_string();
    let expiry = expiry.as_str();
    let memory = |id: &str, action: &[&str]| spaces(&owner, root.path(), id, action);
    assert!(desk.refused(&keep("trip"))?);
    memory("create", &["create", "--space", "ideas"])?;
    memory(
        "select",
        &[
            "select",
            "--read",
            "ideas",
            "--write",
            "ideas",
            "--expected-revision",
            "0",
        ],
    )?;
    let write = ["grant", "--right", "write", "--space", "ideas"];
    memory("write", &[&write[..], &["--expires-at", expiry]].concat())?;
    // The local right to write does not release the memory to this device.
    assert!(desk.refused(&keep("trip"))?);
    let view = [
        "clients",
        "share",
        "--spaces",
        "ideas",
        "--expires-at",
        expiry,
        "--view",
    ];
    memory("view", &view)?;
    assert!(desk.refused(&keep("trip"))?);
    memory("save", &[&view[..], &["--save"]].concat())?;

    let apply = desk.confirmed(&keep("trip"))?;
    assert_eq!(desk.links("trip")?, (1, Vec::new()));
    // The connection ends at every step once, also between the fact and its
    // link. The same request then completes the change without a second fact.
    let mut finished = false;
    for steps in 0..64_usize {
        let left = Cell::new(steps);
        let attached = || {
            let open = left.get() > 0;
            left.set(left.get().saturating_sub(1));
            open
        };
        match desk.call(apply.clone(), &attached) {
            Ok(Answer::Applied { revision: 2, .. }) => {
                finished = true;
                break;
            }
            Ok(_) => return Err("another answer".into()),
            Err(_) => {}
        }
    }
    assert!(finished);
    assert!(matches!(
        desk.call(apply, &|| true)?,
        Answer::Applied {
            revision: 2,
            replay: true,
            ..
        }
    ));
    let (revision, links) = desk.links("trip")?;
    assert_eq!(revision, 2);
    assert_eq!(links, [AssistantNoteLinkKind::Memory]);
    // The fact keeps its text, and another note cannot take over its name.
    assert!(desk.refused(&keep("hotel"))?);

    // Without a right to read it, the device cannot link the fact by name.
    let target = || AssistantNoteTarget::Memory {
        space: "ideas".into(),
        fact: "train".into(),
    };
    let link = Edit::Link {
        target: target(),
        source: false,
        topic: false,
    };
    let link = change("hotel", 1, link);
    assert!(desk.refused(&link)?);
    let read = [
        "grant", "--right", "read", "--space", "ideas", "--fact", "train",
    ];
    memory("read", &[&read[..], &["--expires-at", expiry]].concat())?;
    desk.twice(&link)?;
    let link = AssistantNoteLinkRef::Target { target: target() };
    desk.twice(&change("hotel", 2, Edit::Unlink { link, topic: false }))?;
    assert_eq!(desk.links("hotel")?, (3, Vec::new()));
    Ok(())
}

#[test]
fn a_note_becomes_one_draft_task_only_with_the_planning_release() -> TestResult {
    use harw_plan::{FilePlanStore, PlanApproval, PlanId, PlanNodeStatus, PlanStore as _};
    let root = tempfile::tempdir()?;
    let (owner, origin, _, _, _) = enroll(root.path())?;
    let workspace = root.path().join("private-workspace");
    fs::create_dir_all(workspace.join(".harw"))?;
    fs::write(
        workspace.join(".harw/config.toml"),
        "[tools.plan]\nenabled = true\npersist = true\n",
    )?;
    let store = workspace.join(".harw/plans/default");
    let plans = FilePlanStore::new(&store)?;
    let plan = PlanId::new("hidden-plan-id");
    plans.create_for_tenant(
        plan.clone(),
        "Fixture purpose".into(),
        Some(owner.record.instance.scope.tenant.clone()),
        "human:fixture",
    )?;
    plans.set_approval(&plan, PlanApproval::Proposed, "human:fixture")?;
    drop(plans);
    harw_home::trust::trust_project(&owner.home, &workspace)?;
    let desk = Desk::new(&owner, &origin)?;
    invoke(
        &owner,
        &origin,
        &["create", "--id", "trip"],
        b"Buy a ticket",
    )?;
    let task = |expected| change("trip", expected, Edit::Task { objective: None });
    assert!(desk.refused(&task(1))?);
    let release = |access: &str| {
        let path = workspace.to_str().ok_or("workspace")?;
        let args = [
            "planning",
            "--workspace",
            path,
            "--plan",
            "--access",
            access,
        ];
        confirm(&owner, &origin, &args)
    };
    release("read")?;
    assert!(desk.refused(&task(1))?);
    release("edit")?;
    let shown = || -> TestResult<Vec<AssistantTaskRow>> {
        let action = AssistantPlanningAction::Inspect { offset: 0 };
        let reply = planning_fixture(&owner.home, &origin, None, action, &|| true)?.0;
        match reply.result {
            AssistantPlanningResult::View { tasks, .. } => Ok(tasks),
            _ => Err("no plan".into()),
        }
    };
    let apply = desk.confirmed(&task(1))?;
    assert!(shown()?.is_empty());
    for repeated in [false, true] {
        assert!(matches!(
            desk.call(apply.clone(), &|| true)?,
            Answer::Applied { revision: 2, replay, .. } if replay == repeated
        ));
        // The release still covers the plan without the task, so this reads
        // the store itself.
        let nodes = FilePlanStore::new(&store)?.current()?.nodes;
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].objective, "Buy a ticket");
        assert_eq!(nodes[0].status, PlanNodeStatus::Draft);
    }
    assert_eq!(desk.links("trip")?, (2, vec![AssistantNoteLinkKind::Task]));

    // The handle of the renewed view names the task for a link.
    release("edit")?;
    let mut tasks = shown()?;
    assert_eq!(tasks.len(), 1);
    let id = tasks.remove(0).id;
    let target = || AssistantNoteTarget::Task { id: id.clone() };
    let link = AssistantNoteLinkRef::Target { target: target() };
    desk.twice(&change("trip", 2, Edit::Unlink { link, topic: false }))?;
    let link = Edit::Link {
        target: target(),
        source: false,
        topic: false,
    };
    desk.twice(&change("trip", 3, link.clone()))?;
    confirm(&owner, &origin, &["planning", "--access", "off"])?;
    assert!(desk.refused(&change("trip", 4, link))?);
    Ok(())
}
