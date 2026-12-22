use super::*;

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
