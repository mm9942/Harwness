use super::*;
use harw_protocol::uia::{AssistantGoalDetails, AssistantGoalDraftState as State};

fn visit() -> Visit {
    let mut visit = Visit::new(NonZeroU64::MIN, Instant::now() + BUDGET);
    visit.access = Some(Access {
        view: true,
        save: true,
        select: true,
        revoke: true,
        forget: true,
    });
    visit
}

fn record() -> Fact {
    Fact {
        space: "ideas".into(),
        project: false,
        fact: "painting".into(),
        revision: u64::MAX - 2,
        updated: Timestamp::UNIX_EPOCH,
        can_save: true,
        read_revision: 10,
        inference_revision: Some(11),
        outreach_revision: None,
        inference: true,
        outreach: false,
    }
}

#[test]
fn memory_get_withholds_a_changed_body_and_exposes_only_the_matching_record() -> Result<()> {
    let mut visit = visit();
    let mut changed = record();
    changed.read_revision = 8;
    let data = visit.memory_projection(
        Read::Record(record()),
        Facts::Record {
            row: changed,
            text: "unrelated body".into(),
        },
    )?;
    assert_eq!(data["status"], "conflict");
    assert!(!data.to_string().contains("unrelated body"));
    assert!(visit.handles.is_empty());
    let data = visit.memory_projection(
        Read::Record(record()),
        Facts::Record {
            row: record(),
            text: "exact record".into(),
        },
    )?;
    assert_eq!(data["row"]["revision"], (u64::MAX - 2).to_string());
    let handle = data["row"]["handle"]
        .as_str()
        .ok_or(Failure::Invalid)?
        .to_owned();
    assert!(matches!(
        visit.memory_change(&Change::Revoke {
            handle: handle.clone(),
            right: MemoryRight::Inference
        }),
        Ok((
            Memory::Revoke {
                expected: 11,
                right: Right::Inference,
                ..
            },
            _
        ))
    ));
    assert!(
        visit
            .memory_change(&Change::Revoke {
                handle: handle.clone(),
                right: MemoryRight::Outreach,
            })
            .is_err()
    );
    visit.access = Some(Access::default());
    assert!(visit.memory_change(&Change::Forget { handle }).is_err());
    Ok(())
}

#[test]
fn memory_selection_requires_a_current_source_handle_and_separate_write_flag() -> Result<()> {
    let mut visit = visit();
    let projection = visit.memory_projection(
        Read::Memory,
        Facts::Overview {
            can_select: true,
            sources: vec![Source {
                space: "personal".into(),
                project: false,
                shared: false,
                online: true,
                writable: false,
            }],
            revision: 3,
            read: vec!["personal".into()],
            write: None,
        },
    )?;
    let handle = projection["sources"][0]["handle"]
        .as_str()
        .ok_or(Failure::Page)?
        .to_owned();
    assert!(
        visit
            .memory_change(&Change::Select {
                read: vec!["personal".into()],
                write: None
            })
            .is_err()
    );
    assert!(
        visit
            .memory_change(&Change::Select {
                read: vec![],
                write: Some(handle.clone())
            })
            .is_err()
    );
    assert!(matches!(
        visit.memory_change(&Change::Select {
            read: vec![handle],
            write: None
        }),
        Ok((Memory::Select { expected: 3, .. }, _))
    ));
    Ok(())
}

#[test]
fn project_projections_are_always_read_only_even_with_broader_ordinary_access() {
    let mut visit = visit();
    visit.handles.push((
        "project".into(),
        Target::Record(Fact {
            project: true,
            can_save: false,
            ..record()
        }),
    ));
    for change in [
        Change::Correct {
            handle: "project".into(),
            text: "overwrite".into(),
        },
        Change::Forget {
            handle: "project".into(),
        },
        Change::Revoke {
            handle: "project".into(),
            right: MemoryRight::Read,
        },
    ] {
        assert!(visit.memory_change(&change).is_err());
    }
}

#[test]
fn task_cannot_authorize_a_goal_or_use_an_unobserved_plan_revision() -> Result<()> {
    let mut visit = visit();
    visit.handles.push((
        "target".into(),
        Target::Task(EditTarget {
            id: "1234567890abcdef".into(),
            revision: 71,
            edit: false,
            block: true,
            parts: None,
        }),
    ));
    assert!(
        visit
            .plan_change(&Change::BlockGoal {
                handle: "target".into()
            })
            .is_err()
    );
    assert!(
        visit
            .plan_change(&Change::EditTask {
                handle: "target".into(),
                text: "overwrite".into()
            })
            .is_err()
    );
    assert!(matches!(
        visit.plan_change(&Change::BlockTask {
            handle: "target".into()
        }),
        Ok((Edit::BlockTask { expected: 71, .. }, Some(_)))
    ));
    assert_ne!(
        digest(&Change::Learn {
            proposal: "same".into(),
            accept: true
        })?,
        digest(&Change::Learn {
            proposal: "same".into(),
            accept: false
        })?
    );
    Ok(())
}

fn goal(id: &str, revision: u64, status: &str) -> GoalRow {
    let draft = status == "draft";
    GoalRow {
        id: id.repeat(8),
        revision,
        statement: format!("Goal {id}"),
        status: status.into(),
        can_edit: draft,
        can_block: !draft,
        details: Some(Box::new(AssistantGoalDetails {
            priority: None,
            due_at: Some(Timestamp::UNIX_EPOCH),
            criteria: vec!["Two beds".into()],
            criteria_total: 1,
            depends_on: vec!["g-soil".into()],
            can_edit: draft,
            can_edit_criteria: draft,
            can_edit_dependencies: draft,
        })),
    }
}

fn page(state: State, draft: Option<GoalRow>, current: Option<GoalRow>) -> Goals {
    Goals::Draft {
        state,
        create_expected: (state == State::Empty).then_some(7),
        can_activate: draft.is_some(),
        draft: draft.map(Box::new),
        current: current.map(Box::new),
    }
}

fn shown(row: &Value) -> Result<String> {
    row["handle"]
        .as_str()
        .map(str::to_owned)
        .ok_or(Failure::Page)
}

fn created() -> Change {
    Change::CreateGoal {
        text: "Plant a garden".into(),
        priority: Some(GoalPriority::High),
        due_at: Some("2030-01-01T00:00:00.123456789Z".into()),
        criteria: vec![],
        depends_on: vec![],
    }
}

#[test]
fn a_new_goal_takes_its_revision_only_from_the_page() -> Result<()> {
    let mut visit = visit();
    assert!(visit.plan_change(&created()).is_err());
    for (state, name) in [
        (State::NotReleased, "not_released"),
        (State::Activated, "activated"),
        (State::Unclear, "unclear"),
    ] {
        let data = visit.draft_projection(page(state, None, None))?;
        assert_eq!(data["status"], "goal_draft");
        assert_eq!(data["state"], name);
        assert_eq!(data["can_create"], false);
        assert!(visit.plan_change(&created()).is_err());
    }
    let current = goal("ab", 5, "active");
    let data = visit.draft_projection(page(State::Empty, None, Some(current)))?;
    assert_eq!(data["can_create"], true);
    assert!(data.get("create_expected").is_none());
    assert_eq!(data["current"]["revision"], "5");
    assert!(data["current"].get("handle").is_none() && visit.handles.is_empty());
    let due: Timestamp = "2030-01-01T00:00:00.123456789Z"
        .parse()
        .map_err(|_| Failure::Invalid)?;
    assert!(matches!(
        visit.plan_change(&created())?,
        (
            Edit::CreateGoal {
                expected: 7,
                priority: Some(Priority::High),
                due_at: Some(at),
                ..
            },
            None
        ) if at == due
    ));
    let data = visit.draft_projection(Goals::Conflict)?;
    assert_eq!(data["status"], "conflict");
    Ok(())
}

#[test]
fn an_activation_needs_the_offer_and_names_both_goals_from_the_page() -> Result<()> {
    let mut visit = visit();
    let (draft, current) = (goal("cd", 3, "draft"), goal("ab", 5, "active"));
    let data = visit.draft_projection(page(
        State::Open,
        Some(draft.clone()),
        Some(current.clone()),
    ))?;
    let activate = Change::ActivateGoal {
        handle: shown(&data["draft"])?,
    };
    let (change, summary) = visit.plan_change(&activate)?;
    assert!(summary.is_some() && activate.needs_device());
    assert!(
        change
            == Edit::ActivateGoal {
                id: draft.id.clone(),
                revision: 3,
                replaces: Some(current.id.clone()),
                expected: 5,
            }
    );
    let mut before = vec![digest(&visit.returned())?];
    let mut other = current.clone();
    other.statement = "Another goal".into();
    for replaces in [Some(&current), Some(&other), None] {
        let (goals, summary) = visit.activation_effect(&draft, replaces)?;
        assert_eq!(goals["replaces"].is_null(), replaces.is_none());
        assert!(summary.contains(&draft.statement));
        assert!(replaces.is_none_or(|row| summary.contains(&row.statement)));
        // The checksum follows the shown content.
        let proof = digest(&visit.returned())?;
        assert!(!before.contains(&proof));
        before.push(proof);
    }
    if let Some(page) = &mut visit.draft {
        page.current = None;
    }
    assert!(matches!(
        visit.plan_change(&activate)?.0,
        Edit::ActivateGoal {
            replaces: None,
            expected: 0,
            ..
        }
    ));
    if let Some(page) = &mut visit.draft {
        page.can_activate = false;
    }
    assert!(visit.plan_change(&activate).is_err());
    // Neither a task nor the goal of the plan page.
    let view = Goals::View {
        goal: Some(draft),
        plan: None,
        tasks: vec![],
        next_offset: None,
    };
    let mut other = self::visit();
    let data = other.planning_projection(0, view)?;
    let handle = shown(&data["goal"])?;
    assert!(other.plan_change(&Change::ActivateGoal { handle }).is_err());
    Ok(())
}

#[test]
fn goal_details_keep_unreported_and_unset_apart_and_need_each_right() -> Result<()> {
    let mut visit = visit();
    let view = |visit: &mut Visit, row: GoalRow| {
        visit.planning_projection(
            0,
            Goals::View {
                goal: Some(row),
                plan: None,
                tasks: vec![],
                next_offset: None,
            },
        )
    };
    let edit = |handle: String, text: Option<&str>, criteria: Option<&str>, goals: Option<&str>| {
        let list = |row: Option<&str>| row.map(|row| vec![row.to_owned()]);
        Change::EditGoalDetails {
            handle,
            text: text.map(str::to_owned),
            priority: None,
            due_at: None,
            criteria: list(criteria),
            depends_on: list(goals),
        }
    };
    let mut plain = goal("ab", 5, "draft");
    plain.details = None;
    let data = view(&mut visit, plain)?;
    assert!(data["goal"]["details"].is_null());
    let change = edit(shown(&data["goal"])?, None, None, None);
    assert!(visit.plan_change(&change).is_err());

    let mut row = goal("ab", 5, "draft");
    row.can_edit = false;
    if let Some(details) = &mut row.details {
        details.can_edit_dependencies = false;
    }
    let data = view(&mut visit, row)?;
    let details = &data["goal"]["details"];
    assert!(details["priority"].is_null() && details.get("priority").is_some());
    assert_eq!(details["due_at"], "1970-01-01T00:00:00Z");
    let handle = shown(&data["goal"])?;
    assert!(matches!(
        visit.plan_change(&edit(handle.clone(), None, Some("One tree"), None))?,
        (
            Edit::EditGoalDetails {
                expected: 5,
                statement: None,
                priority: None,
                due_at: None,
                criteria: Some(_),
                depends_on: None,
                ..
            },
            None
        )
    ));
    for refused in [
        edit(handle.clone(), Some("Text"), None, None),
        edit(handle.clone(), None, None, Some("g-other")),
    ] {
        assert!(visit.plan_change(&refused).is_err());
    }
    let wrong = Change::EditGoalDetails {
        handle,
        text: None,
        priority: None,
        due_at: Some("tomorrow".into()),
        criteria: None,
        depends_on: None,
    };
    assert!(matches!(visit.plan_change(&wrong), Err(Failure::Invalid)));
    Ok(())
}
