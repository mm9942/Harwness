//! Resolve every mutation from a witnessed row on the exact browser visit.
//! The client supplies only form values and opaque one-visit choices.
use super::*;

impl Visit {
    pub(super) fn change(
        &self,
        change: &Change,
        grant: &AssistantPermissionsReply,
        approval: Option<(String, Timestamp)>,
    ) -> Result<(Call, Option<String>)> {
        if !self.writable || self.until <= Instant::now() || self.grant != grant.grant_revision {
            return Err(Failure::Review);
        }
        let (call, summary) = match change {
            Change::Learn { proposal, accept } => {
                let Target::Proposal(review) = self.target(proposal)? else {
                    return Err(Failure::Review);
                };
                let action = if *accept {
                    Learn::Approve {
                        review: review.clone(),
                    }
                } else {
                    Learn::Reject {
                        review: review.clone(),
                    }
                };
                (Call::Learn(action), None)
            }
            Change::Select { .. }
            | Change::Create { .. }
            | Change::Correct { .. }
            | Change::Forget { .. }
            | Change::Revoke { .. } => {
                let (action, summary) = self.memory_change(change)?;
                let checked = harw_protocol::uia::AssistantMemoryRequest {
                    instance: grant.instance.clone(),
                    definition: grant.definition.clone(),
                    config_revision: grant.config_revision,
                    grant_revision: self.grant,
                    sharing_revision: self.share,
                    action,
                };
                checked.validate().map_err(|_| Failure::Invalid)?;
                (Call::Memory(checked.action), Some(summary))
            }
            Change::Remind { .. }
            | Change::Snooze { .. }
            | Change::PauseSchedule { .. }
            | Change::CancelSchedule { .. } => self.schedule_action(change, grant, approval)?,
            Change::WatchInbox { .. }
            | Change::QuietHours { .. }
            | Change::WithdrawContact { .. }
            | Change::PauseOutreach { .. }
            | Change::StopOutreach {} => self.outreach_action(change, grant, approval)?,
            change => {
                let (change, summary) = self.plan_change(change)?;
                let action = match approval {
                    Some((review, review_until)) => Plan::Apply {
                        change,
                        review,
                        review_until,
                    },
                    None => Plan::Preview { change },
                };
                let checked = harw_protocol::uia::AssistantPlanningRequest {
                    instance: grant.instance.clone(),
                    definition: grant.definition.clone(),
                    config_revision: grant.config_revision,
                    grant_revision: self.grant,
                    sharing_revision: self.share,
                    action,
                };
                checked.validate().map_err(|_| Failure::Invalid)?;
                (Call::Plan(checked.action), summary)
            }
        };
        if change.needs_device() != summary.is_some() {
            return Err(Failure::Review);
        }
        Ok((call, summary))
    }

    fn source(&self, handle: &str, write: bool) -> Result<String> {
        match self.target(handle)? {
            Target::Source(source) if !source.project && (!write || source.writable) => {
                Ok(source.space.clone())
            }
            _ => Err(Failure::Review),
        }
    }

    pub(super) fn memory_change(&self, change: &Change) -> Result<(Memory, String)> {
        let access = self.access.as_ref().ok_or(Failure::Review)?;
        match change {
            Change::Select { read, write } if access.select && read.len() <= 8 => {
                let expected = self.memory_revision.ok_or(Failure::Review)?;
                let read = read
                    .iter()
                    .map(|handle| self.source(handle, false))
                    .collect::<Result<Vec<_>>>()?;
                let write = write
                    .as_ref()
                    .map(|handle| self.source(handle, true))
                    .transpose()?;
                let summary = format!(
                    "Speicherauswahl Revision {expected} · Lesen [{}] · Schreiben [{}]",
                    read.join(", "),
                    write.as_deref().unwrap_or("aus")
                );
                Ok((
                    Memory::Select {
                        expected,
                        read,
                        write,
                    },
                    summary,
                ))
            }
            Change::Create { source, fact, text } if access.save => {
                let space = self.source(source, true)?;
                if self.write_space.as_ref() != Some(&space)
                    || !matches!(self.target(source)?, Target::Source(item) if item.online)
                {
                    return Err(Failure::Review);
                }
                let summary = format!(
                    "Gedächtnis {space}/{fact} neu anlegen · {} Byte",
                    text.len()
                );
                Ok((
                    Memory::Save {
                        space,
                        fact: fact.clone(),
                        expected: 0,
                        text: text.clone(),
                    },
                    summary,
                ))
            }
            Change::Correct { handle, .. }
            | Change::Forget { handle }
            | Change::Revoke { handle, .. } => {
                let row = match self.target(handle)? {
                    Target::Record(row) => row,
                    Target::Row(row)
                        if !matches!(change, Change::Correct { .. }) && !access.view =>
                    {
                        row
                    }
                    _ => return Err(Failure::Review),
                };
                if row.project {
                    return Err(Failure::Review);
                }
                let key = format!("{}/{}", row.space, row.fact);
                let (space, fact, expected) = (row.space.clone(), row.fact.clone(), row.revision);
                match change {
                    Change::Correct { text, .. } if access.save && row.can_save => Ok((
                        Memory::Save {
                            space,
                            fact,
                            expected,
                            text: text.clone(),
                        },
                        format!(
                            "Gedächtnis {key} Revision {expected} ändern · {} Byte",
                            text.len()
                        ),
                    )),
                    Change::Forget { .. } if access.forget => Ok((
                        Memory::Forget {
                            space,
                            fact,
                            expected,
                        },
                        format!("Gedächtnis {key} Revision {expected} löschen"),
                    )),
                    Change::Revoke { right, .. } if access.revoke => {
                        let (right, expected, name) = match right {
                            MemoryRight::Read => (Right::Read, row.read_revision, "Lesen"),
                            MemoryRight::Inference => (
                                Right::Inference,
                                row.inference_revision.ok_or(Failure::Review)?,
                                "Modellnutzung",
                            ),
                            MemoryRight::Outreach => (
                                Right::Outreach,
                                row.outreach_revision.ok_or(Failure::Review)?,
                                "Kontaktaufnahme",
                            ),
                        };
                        Ok((
                            Memory::Revoke {
                                space,
                                fact,
                                expected,
                                right,
                            },
                            format!(
                                "Gedächtnis {key} · Recht {name} Revision {expected} entziehen"
                            ),
                        ))
                    }
                    _ => Err(Failure::Review),
                }
            }
            _ => Err(Failure::Review),
        }
    }

    pub(super) fn plan_change(&self, change: &Change) -> Result<(Edit, Option<String>)> {
        let (handle, goal) = match change {
            Change::EditGoal { handle, .. } | Change::BlockGoal { handle } => (handle, true),
            Change::EditTask { handle, .. } | Change::BlockTask { handle } => (handle, false),
            _ => return Err(Failure::Review),
        };
        let row = match (self.target(handle)?, goal) {
            (Target::Goal(row), true) | (Target::Task(row), false) => row,
            _ => return Err(Failure::Review),
        };
        let (id, expected) = (row.id.clone(), row.revision);
        match change {
            Change::EditGoal { text, .. } if row.edit => Ok((
                Edit::EditGoal {
                    id,
                    expected,
                    statement: text.clone(),
                },
                None,
            )),
            Change::BlockGoal { .. } if row.block => Ok((
                Edit::BlockGoal { id, expected },
                Some(format!("Ziel {} Revision {expected} sperren", row.id)),
            )),
            Change::EditTask { text, .. } if row.edit => Ok((
                Edit::EditTask {
                    id,
                    expected,
                    objective: text.clone(),
                },
                None,
            )),
            Change::BlockTask { .. } if row.block => Ok((
                Edit::BlockTask { id, expected },
                Some(format!(
                    "Aufgabe {} in Planrevision {expected} sperren",
                    row.id
                )),
            )),
            _ => Err(Failure::Review),
        }
    }
}
