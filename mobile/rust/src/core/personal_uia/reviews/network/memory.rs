use super::super::{
    MobileMemoryAccess as Access, MobileMemoryRight as Right, MobileMemoryRow as Row,
    MobileMemorySource as Source,
};
use super::{Binding, Command, Projection, Status, View, valid_interval};
use harw_protocol::uia::{
    AssistantMemoryAction as Action, AssistantMemoryReply, AssistantMemoryResult as Outcome,
    AssistantMemoryRight as Grant, AssistantMemoryRow,
};

pub(super) enum Bound {
    Sources {
        access: Access,
        revision: u64,
        sources: Vec<Source>,
    },
    Rows {
        access: Access,
        rows: Vec<Row>,
        next: Option<(String, u16)>,
    },
}

fn selection(
    sources: &[Source],
    expected: u64,
    read: Vec<u32>,
    write: Option<u32>,
) -> Result<Action, Status> {
    if sources.iter().any(|source| source.project) {
        return Err(Status::Denied);
    }
    let source = |index: u32| sources.get(index as usize).ok_or(Status::RefreshRequired);
    let read = read
        .into_iter()
        .map(|idx| Ok(source(idx)?.space.clone()))
        .collect::<Result<Vec<_>, Status>>()?;
    let write = write
        .map(|idx| {
            let target = source(idx)?;
            if !target.writable {
                return Err(Status::Denied);
            }
            Ok(target.space.clone())
        })
        .transpose()?;
    Ok(Action::Select {
        expected,
        read,
        write,
    })
}

fn revoke(row: Row, right: Right) -> Result<Action, Status> {
    if row.project {
        return Err(Status::Denied);
    }
    // Grants may be renewed without altering the text. A text revision
    // must never stand in for the reviewed grant on withdrawal.
    let (right, expected) = match right {
        Right::Read => (Grant::Read, row.read_revision),
        Right::Inference => (
            Grant::Inference,
            row.inference_revision.ok_or(Status::Denied)?,
        ),
        Right::Outreach => (
            Grant::Outreach,
            row.outreach_revision.ok_or(Status::Denied)?,
        ),
    };
    Ok(Action::Revoke {
        space: row.space,
        fact: row.fact,
        expected,
        right,
    })
}

impl Bound {
    pub(super) fn action(self, command: Command) -> Result<Action, Status> {
        match (self, command) {
            (Self::Sources { .. }, Command::Search { query }) => {
                Ok(Action::Search { query, offset: 0 })
            }
            (
                Self::Sources {
                    access,
                    revision,
                    sources,
                },
                Command::Select { read, write },
            ) if access.select => selection(&sources, revision, read, write),
            (
                Self::Sources {
                    access, sources, ..
                },
                Command::Create { source, fact, text },
            ) if access.save => {
                let target = sources
                    .into_iter()
                    .nth(source as usize)
                    .ok_or(Status::RefreshRequired)?;
                if target.project || !target.selected_write || !target.writable {
                    return Err(Status::Denied);
                }
                Ok(Action::Save {
                    space: target.space,
                    fact,
                    expected: 0,
                    text,
                })
            }
            (
                Self::Rows {
                    next: Some((query, offset)),
                    ..
                },
                Command::Next,
            ) => Ok(Action::Search { query, offset }),
            (Self::Rows { access, rows, .. }, command) => {
                let row = |index: u32| {
                    rows.into_iter()
                        .nth(index as usize)
                        .ok_or(Status::RefreshRequired)
                };
                match command {
                    Command::Get { index } if access.view => {
                        let row = row(index)?;
                        Ok(Action::Get {
                            space: row.space,
                            fact: row.fact,
                        })
                    }
                    Command::Update { index, text } if access.save => {
                        let row = row(index)?;
                        if row.project || !row.can_save {
                            return Err(Status::Denied);
                        }
                        Ok(Action::Save {
                            space: row.space,
                            fact: row.fact,
                            expected: row.revision,
                            text,
                        })
                    }
                    Command::Forget { index } if access.forget => {
                        let row = row(index)?;
                        if row.project {
                            return Err(Status::Denied);
                        }
                        Ok(Action::Forget {
                            space: row.space,
                            fact: row.fact,
                            expected: row.revision,
                        })
                    }
                    Command::Revoke { index, right } if access.revoke => revoke(row(index)?, right),
                    _ => Err(Status::Denied),
                }
            }
            _ => Err(Status::Denied),
        }
    }
}

impl From<AssistantMemoryRow> for Row {
    fn from(row: AssistantMemoryRow) -> Self {
        Self {
            space: row.space,
            fact: row.fact,
            project: row.project,
            revision: row.revision,
            updated: row.updated.to_string(),
            inference: row.inference,
            outreach: row.outreach,
            read_revision: row.read_revision,
            inference_revision: row.inference_revision,
            outreach_revision: row.outreach_revision,
            can_save: row.can_save && !row.project,
        }
    }
}

pub(super) fn project(
    reply: AssistantMemoryReply,
    query: Option<String>,
) -> Result<Projection, Status> {
    let mut access = Access {
        view: reply.access.view,
        save: reply.access.save,
        forget: reply.access.forget,
        select: reply.access.select,
        revoke: reply.access.revoke,
    };
    let (result, next) = match reply.result {
        Outcome::Overview {
            sources,
            can_select,
            revision,
            read,
            write,
        } => {
            access.select &= can_select && !sources.iter().any(|source| source.project);
            let sources = sources
                .into_iter()
                .map(|source| Source {
                    read_position: read
                        .iter()
                        .position(|name| name == &source.space)
                        .and_then(|i| u32::try_from(i).ok()),
                    selected_write: write.as_ref() == Some(&source.space),
                    space: source.space,
                    project: source.project,
                    shared: source.shared,
                    online: source.online,
                    writable: source.writable && !source.project,
                })
                .collect::<Vec<_>>();
            let next = Bound::Sources {
                access,
                revision,
                sources: sources.clone(),
            };
            (
                View::Sources {
                    partial: reply.partial,
                    access,
                    revision,
                    sources,
                },
                Some(Binding::Memory(next)),
            )
        }
        Outcome::Records { rows, next_offset } => {
            let query = query.ok_or(Status::Unavailable)?;
            let rows = rows.into_iter().map(Into::into).collect::<Vec<Row>>();
            let next = Bound::Rows {
                access,
                rows: rows.clone(),
                next: next_offset.map(|offset| (query, offset)),
            };
            (
                View::Records {
                    partial: reply.partial,
                    access,
                    rows,
                    more: next_offset.is_some(),
                },
                Some(Binding::Memory(next)),
            )
        }
        Outcome::Record { row, text } => {
            let row = Row::from(row);
            let next = Bound::Rows {
                access,
                rows: vec![row.clone()],
                next: None,
            };
            (
                View::Record { access, row, text },
                Some(Binding::Memory(next)),
            )
        }
        Outcome::Changed { revision, replay } => (View::Applied { revision, replay }, None),
        Outcome::Conflict { current_revision } => (View::Conflict { current_revision }, None),
    };
    Ok(Projection {
        grant: reply.grant_revision,
        sharing: Some(reply.sharing_revision),
        lifetime: valid_interval(reply.checked_at, reply.expires_at),
        result,
        next,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn metadata() -> Bound {
        Bound::Rows {
            access: Access {
                view: false,
                save: false,
                forget: true,
                select: false,
                revoke: true,
            },
            rows: vec![Row {
                space: "shared".into(),
                project: false,
                fact: "food".into(),
                revision: 4,
                updated: String::new(),
                can_save: false,
                inference: false,
                outreach: true,
                read_revision: 7,
                inference_revision: None,
                outreach_revision: Some(9),
            }],
            next: Some(("reviewed query".into(), 16)),
        }
    }

    #[test]
    fn project_metadata_cannot_be_modified_by_wider_device_rights() {
        let project = || {
            let mut rows = metadata();
            if let Bound::Rows { access, rows, .. } = &mut rows {
                access.view = true;
                access.save = true;
                for row in rows {
                    row.project = true;
                    row.can_save = true;
                }
            }
            rows
        };
        assert!(project().action(Command::Get { index: 0 }).is_ok());
        assert!(
            project()
                .action(Command::Update {
                    index: 0,
                    text: "new".into()
                })
                .is_err()
        );
        assert!(project().action(Command::Forget { index: 0 }).is_err());
        assert!(
            project()
                .action(Command::Revoke {
                    index: 0,
                    right: Right::Read
                })
                .is_err()
        );
    }

    #[test]
    fn metadata_access_never_unlocks_text_or_unreviewed_grant() {
        assert!(metadata().action(Command::Get { index: 0 }).is_err());
        assert!(metadata().action(Command::Forget { index: 1 }).is_err());
        assert!(matches!(
            metadata().action(Command::Forget { index: 0 }),
            Ok(Action::Forget { expected: 4, .. })
        ));
        let withdraw = |right| metadata().action(Command::Revoke { index: 0, right });
        assert!(withdraw(Right::Inference).is_err());
        assert!(matches!(
            withdraw(Right::Outreach),
            Ok(Action::Revoke { expected: 9, .. })
        ));
        assert!(matches!(
            withdraw(Right::Read),
            Ok(Action::Revoke { expected: 7, .. })
        ));
        assert!(
            matches!(metadata().action(Command::Next),Ok(Action::Search {query,offset:16}) if query=="reviewed query")
        );
    }
}
