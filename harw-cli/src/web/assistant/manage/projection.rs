//! Content and wire credentials never enter the same browser object.
//! Revision counters are decimal strings, including values above 2^53.
use super::*;

pub(super) fn outcome(answer: Answer) -> Result<Value> {
    match answer {
        Answer::Learn(reply) => {
            let status = match reply.result {
                Decision::Applied => "applied",
                Decision::Unchanged => "unchanged",
                Decision::Rejected => "rejected",
                _ => return Err(Failure::Unknown),
            };
            Ok(json!({"status":status, "revision":reply.persona_revision.to_string()}))
        }
        Answer::Memory(reply) => match reply.result {
            Facts::Changed { revision, replay } => Ok(json!({
                "status":"applied", "revision":revision.to_string(), "replay":replay,
            })),
            Facts::Conflict { current_revision } => Ok(json!({
                "status":"conflict", "revision":current_revision.map(|r| r.to_string()),
            })),
            _ => Err(Failure::Unknown),
        },
        Answer::Reach(reply) => match reply.result {
            Options::Applied { revision } => {
                Ok(json!({"status":"applied","revision":revision.to_string()}))
            }
            Options::Conflict => Ok(json!({"status":"conflict"})),
            Options::Protected => Ok(json!({"status":"protected"})),
            _ => Err(Failure::Unknown),
        },
        Answer::Schedule(reply) => match reply.result {
            ScheduleResult::Applied { row } => Ok(
                json!({"status":"applied","revision":row.revision.to_string(),
                "scheduled":recurring::row(&row)?}),
            ),
            ScheduleResult::Conflict => Ok(json!({"status":"conflict"})),
            ScheduleResult::Protected => Ok(json!({"status":"protected"})),
            _ => Err(Failure::Unknown),
        },
        Answer::Plan(reply) => match reply.result {
            Goals::Applied { revision } => {
                Ok(json!({"status":"applied", "revision":revision.to_string()}))
            }
            Goals::Conflict => Ok(json!({"status":"conflict"})),
            Goals::Protected => Ok(json!({"status":"protected"})),
            _ => Err(Failure::Unknown),
        },
    }
}

impl Visit {
    pub(super) fn index(&mut self, target: Target) -> Result<String> {
        let handle = token()?;
        self.handles.push((handle.clone(), target));
        Ok(handle)
    }

    pub(super) fn next_page(&mut self, next: Option<Read>) -> Result<Option<String>> {
        let handle = next.as_ref().map(|_| token()).transpose()?;
        self.next = handle.clone().zip(next);
        Ok(handle)
    }

    fn fact(&mut self, row: Fact, opened: bool) -> Result<Value> {
        let mut projection = json!({
            "space":row.space, "fact":row.fact,"project":row.project, "revision":row.revision.to_string(),
            "updated":row.updated.to_string(), "inference":row.inference, "outreach":row.outreach,
            "read_revision":row.read_revision.to_string(), "can_save":row.can_save,
            "inference_revision":row.inference_revision.map(|r| r.to_string()),
            "outreach_revision":row.outreach_revision.map(|r| r.to_string()),
        });
        let handle = self.index(if opened {
            Target::Record(row)
        } else {
            Target::Row(row)
        })?;
        projection["handle"] = json!(handle);
        Ok(projection)
    }

    pub(super) fn project(&mut self, read: Read, answer: Answer) -> Result<Value> {
        self.handles.clear();
        self.memory_revision = None;
        self.write_space = None;
        self.preview = None;
        self.next = None;
        match (read, answer) {
            (Read::Learn, Answer::Learn(reply)) => {
                let Decision::Pending { rows } = reply.result else {
                    return Err(Failure::Changed);
                };
                let rows = rows.into_iter().map(|proposal| {
                    let handle = self.index(Target::Proposal(proposal.review))?;
                    Ok(json!({
                        "handle":handle, "field":proposal.field, "scope":proposal.scope,
                        "value":proposal.value, "prior":proposal.prior, "correction":proposal.correction,
                    }))
                }).collect::<Result<Vec<_>>>()?;
                Ok(
                    json!({"status":"learning","rows":rows,"revision":reply.persona_revision.to_string()}),
                )
            }
            (read, Answer::Memory(reply)) => {
                let mut value = self.memory_projection(read, reply.result)?;
                value["access"] = json!(reply.access);
                if matches!(value["status"].as_str(), Some("memory" | "facts")) {
                    value["partial"] = json!(reply.partial);
                }
                Ok(value)
            }
            (Read::Scheduling(_), Answer::Schedule(reply)) => self.schedules(reply),
            (Read::Outreach, Answer::Reach(reply)) => self.restrictions(reply),
            (Read::Plan(offset), Answer::Plan(reply)) => {
                self.planning_projection(offset, reply.result)
            }
            _ => Err(Failure::Changed),
        }
    }

    pub(super) fn memory_projection(&mut self, read: Read, result: Facts) -> Result<Value> {
        match (read, result) {
            (
                Read::Memory,
                Facts::Overview {
                    can_select,
                    sources,
                    revision,
                    read,
                    write,
                },
            ) => {
                self.memory_revision = can_select.then_some(revision);
                self.write_space = write.clone();
                let rows = sources
                    .into_iter()
                    .map(|source| {
                        let mut row =
                            serde_json::to_value(&source).map_err(|_| Failure::Invalid)?;
                        row["read"] = json!(read.contains(&source.space));
                        row["write"] = json!(write.as_ref() == Some(&source.space));
                        row["handle"] = json!(self.index(Target::Source(source))?);
                        Ok(row)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(
                    json!({"status":"memory","revision":revision.to_string(),"sources":rows,"can_select":can_select}),
                )
            }
            (Read::Search(query, _), Facts::Records { rows, next_offset }) => {
                let entries = rows
                    .into_iter()
                    .map(|row| self.fact(row, false))
                    .collect::<Result<Vec<_>>>()?;
                let more = self.next_page(next_offset.map(|offset| Read::Search(query, offset)))?;
                Ok(json!({"status":"facts","rows":entries,"more":more}))
            }
            (Read::Record(expected), Facts::Record { row, text }) if row == expected => {
                let row = self.fact(row, true)?;
                Ok(json!({"status":"fact","row":row,"text":text}))
            }
            (Read::Record(_), Facts::Record { .. }) => Ok(json!({"status":"conflict"})),
            _ => Err(Failure::Changed),
        }
    }

    pub(super) fn planning_projection(&mut self, offset: u16, result: Goals) -> Result<Value> {
        let Goals::View {
            goal,
            plan,
            tasks,
            next_offset,
        } = result
        else {
            return Err(Failure::Changed);
        };
        let version = plan.as_ref().map(|row| (row.id.clone(), row.revision));
        if offset != 0 && (version.is_none() || version != self.plan_version) {
            return Ok(json!({"status":"conflict"}));
        }
        self.plan_version = version;
        let goal = goal
            .map(|row| {
                let mut value = serde_json::to_value(&row).map_err(|_| Failure::Invalid)?;
                value["revision"] = json!(row.revision.to_string());
                value["handle"] = json!(self.index(Target::Goal(EditTarget {
                    id: row.id,
                    revision: row.revision,
                    edit: row.can_edit,
                    block: row.can_block,
                }))?);
                Ok::<_, Failure>(value)
            })
            .transpose()?;
        let tasks = tasks
            .into_iter()
            .map(|row| {
                let revision = plan.as_ref().ok_or(Failure::Changed)?.revision;
                let mut value = serde_json::to_value(&row).map_err(|_| Failure::Invalid)?;
                value["handle"] = json!(self.index(Target::Task(EditTarget {
                    id: row.id,
                    revision,
                    edit: row.can_edit,
                    block: row.can_block,
                }))?);
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        let plan = plan.map(|row| {
            json!({"id":row.id,"revision":row.revision.to_string(),
            "statement":row.statement,"total":row.total,"completed":row.completed})
        });
        let more = self.next_page(next_offset.map(Read::Plan))?;
        Ok(
            json!({"status":"planning","goal":goal,"plan":plan,"tasks":tasks,"offset":offset,"more":more}),
        )
    }
}
