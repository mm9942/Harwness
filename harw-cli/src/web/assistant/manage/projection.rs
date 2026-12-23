//! Content and wire credentials never enter the same browser object.
//! Revision counters are decimal strings, including values above 2^53.
use super::*;
use harw_protocol::uia::AssistantMemoryGrantState as RightState;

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
        Answer::Memory(reply, _) => match reply.result {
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
        Answer::Automation(reply) => recurring::automation_outcome(reply),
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

/// Attribution only. Neither text nor digest of a shared record is shown.
fn shared_records(rows: &[SharedRecord]) -> Vec<Value> {
    rows.iter()
        .map(|row| {
            json!({"fact":row.fact,"revision":row.revision.to_string(),
                "updated":row.updated.to_string(),"author":row.author.as_str(),
                "purpose":row.purpose})
        })
        .collect()
}

/// A goal without its handle. The details are null if the host did not report
/// them. Inside them null means that the owner set none.
fn goal_value(row: &GoalRow) -> Value {
    let details = row.details.as_ref().map(|details| {
        json!({"priority":details.priority,
            "due_at":details.due_at.map(|due| due.to_string()),
            "criteria":details.criteria,"criteria_total":details.criteria_total,
            "depends_on":details.depends_on,"can_edit":details.can_edit,
            "can_edit_criteria":details.can_edit_criteria,
            "can_edit_dependencies":details.can_edit_dependencies})
    });
    json!({"id":row.id,"revision":row.revision.to_string(),"statement":row.statement,
        "status":row.status,"can_edit":row.can_edit,"can_block":row.can_block,"details":details})
}

fn goal_target(row: GoalRow) -> Target {
    let details = row.details.as_ref().filter(|details| details.can_edit);
    Target::Goal(EditTarget {
        parts: details.map(|details| Parts {
            criteria: details.can_edit_criteria,
            dependencies: details.can_edit_dependencies,
        }),
        id: row.id,
        revision: row.revision,
        edit: row.can_edit,
        block: row.can_block,
    })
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
        self.automation = None;
        self.shared_at = None;
        self.offer = None;
        self.rights_at = None;
        self.right_offer = None;
        self.settings_offer = None;
        self.draft = None;
        self.activation = None;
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
            (read, Answer::Memory(reply, shared)) => {
                let result = match reply.result {
                    Facts::Shared { result } => {
                        return self.shared_projection(read, result, reply.checked_at);
                    }
                    Facts::Rights { result } => {
                        return self.rights_projection(read, *result, reply.checked_at);
                    }
                    Facts::Settings { result } => return self.settings_projection(read, *result),
                    result => result,
                };
                let mut value = self.memory_projection(read, result)?;
                value["access"] = json!(reply.access);
                value["access"]["share"] = json!(shared);
                if matches!(value["status"].as_str(), Some("memory" | "facts")) {
                    value["partial"] = json!(reply.partial);
                }
                Ok(value)
            }
            (Read::Scheduling(_), Answer::Schedule(reply)) => self.schedules(reply),
            (Read::Automation(_), Answer::Automation(reply)) => self.automations(reply),
            (Read::Outreach, Answer::Reach(reply)) => self.restrictions(reply),
            (Read::Plan(offset), Answer::Plan(reply)) => {
                self.planning_projection(offset, reply.result)
            }
            (Read::Draft, Answer::Plan(reply)) => self.draft_projection(reply.result),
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

    pub(super) fn shared_projection(
        &mut self,
        read: Read,
        result: SharedView,
        checked: Timestamp,
    ) -> Result<Value> {
        match (read, result) {
            (
                Read::Shared,
                SharedView::Spaces {
                    revision,
                    rows,
                    assistants,
                },
            ) => {
                self.shared_at = Some(checked);
                let spaces = rows
                    .into_iter()
                    .map(|row| {
                        let mut value = json!({"space":row.space,"records":row.records,
                            "readers":row.readers,"writers":row.writers});
                        value["handle"] = json!(self.index(Target::Space(row.space))?);
                        Ok(value)
                    })
                    .collect::<Result<Vec<_>>>()?;
                let assistants = assistants
                    .into_iter()
                    .map(|row| {
                        let mut value = json!({"instance":row.instance.as_str(),
                            "active":row.active,"provider":row.provider,"model":row.model});
                        value["handle"] = json!(self.index(Target::Recipient(row))?);
                        Ok(value)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({"status":"shared","revision":revision.to_string(),
                    "spaces":spaces,"assistants":assistants}))
            }
            (
                Read::SharedSpace(expected),
                SharedView::Space {
                    space,
                    grants,
                    records,
                },
            ) if space.space == expected => {
                if records.len() != space.records as usize {
                    return Err(Failure::Changed);
                }
                let grants = grants
                    .into_iter()
                    .map(|row| {
                        let mut value = json!({"instance":row.instance.as_str(),
                            "right":row.right,"purpose":row.purpose,
                            "revision":row.revision.to_string(),
                            "expires_at":row.expires_at.map(|end| end.to_string()),
                            "state":row.state,"provider":row.provider,"model":row.model});
                        value["handle"] = json!(self.index(Target::Share {
                            space: expected.clone(),
                            row,
                        })?);
                        Ok(value)
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(json!({"status":"shared_space",
                    "space":{"space":space.space,"records":space.records,
                        "readers":space.readers,"writers":space.writers},
                    "grants":grants,"records":shared_records(&records)}))
            }
            _ => Err(Failure::Changed),
        }
    }

    /// Keeps the previewed grant with its proof in this visit. The browser
    /// gets every record of the effect, the device a complete summary.
    pub(super) fn share_effect(&mut self, result: Facts) -> Result<(Value, String)> {
        let Facts::Shared {
            result:
                SharedView::Preview {
                    space,
                    instance,
                    right,
                    purpose,
                    expires_at,
                    provider,
                    model,
                    records,
                    current_revision,
                    proof,
                },
        } = result
        else {
            return Err(Failure::Review);
        };
        let processor = match (right, &provider, &model) {
            (ShareRight::Read, Some(provider), Some(model)) => {
                format!(" · verarbeitet durch {provider}/{model} · spätere Einträge eingeschlossen")
            }
            (ShareRight::Write, None, None) => String::new(),
            _ => return Err(Failure::Review),
        };
        let end = expires_at.map(|end| end.to_string());
        let summary = format!(
            "Geteiltes Gedächtnis {space} · Assistent {} · {} für {}{processor} · {} · {} vorhandene Einträge",
            instance.as_str(),
            changes::right_name(right),
            changes::purpose_name(purpose),
            end.as_ref().map_or_else(
                || "bis auf Widerruf".to_owned(),
                |end| format!("gültig bis {end}")
            ),
            records.len()
        );
        let effect = json!({"space":space,"instance":instance.as_str(),"right":right,
            "purpose":purpose,"expires_at":end,"provider":provider,"model":model,
            "replaces":current_revision.map(|revision| revision.to_string()),
            "records":shared_records(&records)});
        self.offer = Some(Shared::Grant {
            space,
            instance,
            right,
            purpose,
            expires_at,
            proof,
        });
        Ok((effect, summary))
    }

    pub(super) fn rights_projection(
        &mut self,
        read: Read,
        result: RightsView,
        checked: Timestamp,
    ) -> Result<Value> {
        let (
            Read::Rights(_),
            RightsView::List {
                can_grant,
                rows,
                next_offset,
                devices,
                proposals,
            },
        ) = (read, result)
        else {
            return Err(Failure::Changed);
        };
        self.rights_at = Some(checked);
        let rows = rows
            .into_iter()
            .map(|mut row| {
                let mut value = json!({"space":row.space,"fact":row.fact,
                    "revision":row.revision.map(|revision| revision.to_string()),
                    "selected":row.selected,"available":row.available,"renew":row.renew});
                let held = row
                    .held
                    .iter()
                    .map(|held| {
                        let mut value = json!({"right":held.right,
                            "revision":held.revision.to_string(),
                            "expires_at":held.expires_at.map(|end| end.to_string()),
                            "state":held.state,"provider":held.provider,"model":held.model});
                        value["handle"] = json!(self.index(Target::Held {
                            space: row.space.clone(),
                            fact: row.fact.clone(),
                            row: held.clone(),
                        })?);
                        Ok(value)
                    })
                    .collect::<Result<Vec<_>>>()?;
                value["held"] = json!(held);
                row.held.retain(|held| held.state == RightState::Active);
                value["handle"] = json!(self.index(Target::Right(row))?);
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        let proposals: Vec<_> = proposals
            .into_iter()
            .map(|row| {
                json!({"space":row.offer.space,"fact":row.offer.fact,"right":row.offer.right,
                    "device":row.offer.device.as_ref().map(DeviceId::as_str),
                    "expires_at":row.offer.expires_at.map(|end| end.to_string()),
                    "valid_until":row.valid_until.to_string()})
            })
            .collect();
        let devices = devices
            .into_iter()
            .map(|device| {
                let mut value = json!({"device":device.as_str()});
                value["handle"] = json!(self.index(Target::Device(device))?);
                Ok(value)
            })
            .collect::<Result<Vec<_>>>()?;
        let more = self.next_page(next_offset.map(Read::Rights))?;
        let can_revoke = self.access.is_some_and(|access| access.revoke);
        Ok(
            json!({"status":"rights","can_grant":can_grant,"can_revoke":can_revoke,"rows":rows,
            "devices":devices,"proposals":proposals,"more":more}),
        )
    }

    /// Keeps the approval of the proposed right with its proof in this visit,
    /// like `share_effect`.
    pub(super) fn right_effect(&mut self, result: Facts) -> Result<(Value, String)> {
        let Facts::Rights { result } = result else {
            return Err(Failure::Review);
        };
        let RightsView::Proposal {
            offer,
            shared,
            provider,
            model,
            expires_at,
            replaces,
            proof,
            ..
        } = *result
        else {
            return Err(Failure::Review);
        };
        let processor = match (offer.right.discloses(), &provider, &model) {
            (true, Some(provider), Some(model)) => {
                let mut line = format!(
                    " · Text geht an {provider}/{model} und bleibt im Hauptgespräch lesbar"
                );
                if offer.right == DeviceRight::Outreach {
                    line.push_str(" · auch im Hintergrund für Kontaktaufnahmen");
                }
                line
            }
            (false, None, None) => String::new(),
            _ => return Err(Failure::Review),
        };
        let end = expires_at.map(|end| end.to_string());
        let device = offer.device.as_ref().map(DeviceId::as_str);
        let summary = format!(
            "Gedächtnis {} · Recht {} für {}{processor} · {}{}",
            changes::memory_name(&offer.space, offer.fact.as_deref()),
            changes::device_right_name(offer.right),
            device.map_or_else(
                || "dieses Gerät".to_owned(),
                |device| format!("Gerät {device}")
            ),
            end.as_ref().map_or_else(
                || "bis du es entziehst".to_owned(),
                |end| format!("gültig bis {end}")
            ),
            if device.is_some() {
                " · nur Vorschlag, am Host bestätigen"
            } else {
                ""
            }
        );
        let effect = json!({"space":offer.space,"fact":offer.fact,"right":offer.right,
            "device":device,"expires_at":end,"provider":provider,"model":model,"shared":shared,
            "replaces":replaces.map(|revision| revision.to_string())});
        self.right_offer = Some(Memory::Rights {
            action: Rights::Approve {
                acknowledged: offer.right.discloses(),
                offer,
                proof,
            },
        });
        Ok((effect, summary))
    }

    pub(super) fn planning_projection(&mut self, offset: u16, result: Goals) -> Result<Value> {
        // The normal answer after an activation, until the owner confirms the
        // release again.
        if matches!(result, Goals::Conflict) {
            return Ok(json!({"status":"conflict"}));
        }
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
                let mut value = goal_value(&row);
                value["handle"] = json!(self.index(goal_target(row))?);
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
                    parts: None,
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

    /// The own draft goal. The current one is shown without a handle.
    pub(super) fn draft_projection(&mut self, result: Goals) -> Result<Value> {
        let (state, draft, current, create_expected, can_activate) = match result {
            Goals::Draft {
                state,
                draft,
                current,
                create_expected,
                can_activate,
            } => (state, draft, current, create_expected, can_activate),
            Goals::Conflict => return Ok(json!({"status":"conflict"})),
            _ => return Err(Failure::Changed),
        };
        let draft = draft
            .map(|row| {
                let mut value = goal_value(&row);
                value["handle"] = json!(self.index(goal_target(*row))?);
                Ok::<_, Failure>(value)
            })
            .transpose()?;
        let shown = current.as_deref().map(goal_value);
        self.draft = Some(DraftPage {
            create_expected,
            can_activate,
            current: current.map(|row| (row.id.clone(), row.revision)),
        });
        Ok(
            json!({"status":"goal_draft","state":state,"draft":draft,"current":shown,
            "can_create":create_expected.is_some(),"can_activate":can_activate}),
        )
    }

    /// Both complete goals for the browser and a summary for the device. Their
    /// digest becomes part of the checksum.
    pub(super) fn activation_effect(
        &mut self,
        goal: &GoalRow,
        replaces: Option<&GoalRow>,
    ) -> Result<(Value, String)> {
        let goals = json!({"goal":goal_value(goal),"replaces":replaces.map(goal_value)});
        self.activation = Some(digest(&goals)?);
        let name =
            |row: &GoalRow| format!("{} Revision {} „{}“", row.id, row.revision, row.statement);
        let summary = format!(
            "Zielentwurf {} wird aktuelles Ziel · {}",
            name(goal),
            replaces.map_or_else(
                || "kein Ziel wird ersetzt".to_owned(),
                |row| format!("ersetzt Ziel {}", name(row))
            )
        );
        Ok((goals, summary))
    }
}
