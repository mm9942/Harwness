//! Resolve every mutation from a witnessed row on the exact browser visit.
//! The client supplies only form values and opaque one-visit choices.
use super::*;

/// Longest end a browser can request. No end lasts until the owner withdraws.
const MAX_SHARE_DAYS: u16 = 90;

pub(super) fn right_name(right: ShareRight) -> &'static str {
    match right {
        ShareRight::Read => "Lesen",
        ShareRight::Write => "Schreiben",
    }
}

pub(super) fn purpose_name(purpose: Use) -> &'static str {
    match purpose {
        Use::Conversation => "Gespräche",
        Use::Lessons => "Lehren",
    }
}

pub(super) fn device_right_name(right: DeviceRight) -> &'static str {
    match right {
        DeviceRight::Read => "Lesen",
        DeviceRight::Inference => "Modellnutzung",
        DeviceRight::Outreach => "Kontaktaufnahme",
        DeviceRight::Write => "Schreiben",
    }
}

pub(super) fn memory_name(space: &str, fact: Option<&str>) -> String {
    fact.map_or_else(|| space.to_owned(), |fact| format!("{space}/{fact}"))
}

fn goal_priority(priority: GoalPriority) -> Priority {
    match priority {
        GoalPriority::Low => Priority::Low,
        GoalPriority::Normal => Priority::Normal,
        GoalPriority::High => Priority::High,
    }
}

/// None removes the due date.
fn goal_due(due: Option<&str>) -> Result<Option<Timestamp>> {
    due.map(|due| due.parse::<Timestamp>().map_err(|_| Failure::Invalid))
        .transpose()
}

/// End in host time. No days last until the owner withdraws.
fn end_after(checked: Timestamp, days: Option<u16>) -> Result<Option<Timestamp>> {
    days.map(|days| {
        if !(1..=MAX_SHARE_DAYS).contains(&days) {
            return Err(Failure::Review);
        }
        checked
            .checked_add(jiff::SignedDuration::from_hours(24 * i64::from(days)))
            .map_err(|_| Failure::Review)
    })
    .transpose()
}

impl Visit {
    pub(super) fn change(
        &self,
        change: &Change,
        grant: &AssistantPermissionsReply,
        approval: Option<(String, Timestamp)>,
    ) -> Result<(Call, Option<String>)> {
        // `writable` covers only the private facts of this device. The host
        // decides about shared memory, rights and settings from its own enrollment.
        let sharing = matches!(
            change,
            Change::ShareCreate { .. } | Change::ShareGrant { .. } | Change::ShareWithdraw { .. }
        );
        let rights = matches!(
            change,
            Change::GrantRight { .. } | Change::WithdrawRight { .. }
        );
        let settings = matches!(change, Change::ConfigureSpace { .. });
        let permitted = if sharing || rights || settings {
            self.shared
        } else {
            self.writable
        };
        if !permitted || self.until <= Instant::now() || self.grant != grant.grant_revision {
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
            | Change::Revoke { .. }
            | Change::ShareCreate { .. }
            | Change::ShareGrant { .. }
            | Change::ShareWithdraw { .. }
            | Change::GrantRight { .. }
            | Change::WithdrawRight { .. }
            | Change::ConfigureSpace { .. } => {
                let (action, summary) = if sharing {
                    self.share_change(change)?
                } else if rights {
                    self.right_change(change)?
                } else if settings {
                    self.settings_change(change)?
                } else {
                    self.memory_change(change)?
                };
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
            Change::CreateReminder { .. }
            | Change::CreateResearch { .. }
            | Change::EditAutomation { .. }
            | Change::ResumeAutomation { .. }
            | Change::RunAutomation { .. }
            | Change::DecideWebsite { .. } => self.automation_action(change, grant, approval)?,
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

    /// A grant is a host preview first. Only its saved offer can be applied.
    pub(super) fn share_change(&self, change: &Change) -> Result<(Memory, String)> {
        let target = |handle: &str| self.target(handle).map_err(|_| Failure::Review);
        let (action, summary) = match change {
            Change::ShareCreate { space } => {
                let taken = self
                    .handles
                    .iter()
                    .any(|(_, item)| matches!(item, Target::Space(name) if name == space));
                if self.shared_at.is_none() || taken {
                    return Err(Failure::Review);
                }
                (
                    Shared::Create {
                        space: space.clone(),
                    },
                    format!("Geteiltes Gedächtnis {space} anlegen · ohne Zugriffe"),
                )
            }
            Change::ShareGrant {
                space,
                recipient,
                right,
                purpose,
                days,
            } => {
                let right = match right {
                    SharedRight::Read => ShareRight::Read,
                    SharedRight::Write => ShareRight::Write,
                };
                let purpose = match purpose {
                    SharedPurpose::Conversation => Use::Conversation,
                    SharedPurpose::Lessons => Use::Lessons,
                };
                // The review shows the summary of the host's preview instead.
                let summary = format!(
                    "Geteiltes Gedächtnis · {} für {} freigeben",
                    right_name(right),
                    purpose_name(purpose)
                );
                if let Some(offer) = &self.offer {
                    return Ok((
                        Memory::Shared {
                            action: offer.clone(),
                        },
                        summary,
                    ));
                }
                let checked = self.shared_at.ok_or(Failure::Review)?;
                let (Target::Space(space), Target::Recipient(row)) =
                    (target(space)?, target(recipient)?)
                else {
                    return Err(Failure::Review);
                };
                // A read right names the exact model that gets the records.
                if !row.active
                    || right == ShareRight::Read
                        && (purpose != Use::Conversation
                            || row.provider.is_none()
                            || row.model.is_none())
                {
                    return Err(Failure::Review);
                }
                let expires_at = end_after(checked, *days)?;
                (
                    Shared::Preview {
                        space: space.clone(),
                        instance: row.instance.clone(),
                        right,
                        purpose,
                        expires_at,
                    },
                    summary,
                )
            }
            Change::ShareWithdraw { handle } => {
                // Also for an expired, paused or unavailable grant.
                let Target::Share { space, row } = target(handle)? else {
                    return Err(Failure::Review);
                };
                (
                    Shared::Revoke {
                        space: space.clone(),
                        instance: row.instance.clone(),
                        right: row.right,
                        purpose: row.purpose,
                        expected: row.revision,
                    },
                    format!(
                        "Geteiltes Gedächtnis {space} · Assistent {} · {} für {} Revision {} zurücknehmen",
                        row.instance.as_str(),
                        right_name(row.right),
                        purpose_name(row.purpose),
                        row.revision
                    ),
                )
            }
            _ => return Err(Failure::Review),
        };
        Ok((Memory::Shared { action }, summary))
    }

    /// A right is a host proposal first. Only its saved approval is applied.
    pub(super) fn right_change(&self, change: &Change) -> Result<(Memory, String)> {
        let target = |handle: &str| self.target(handle).map_err(|_| Failure::Review);
        match change {
            Change::GrantRight {
                handle,
                right,
                device,
                days,
            } => {
                let right = match right {
                    GrantRight::Read => DeviceRight::Read,
                    GrantRight::Inference => DeviceRight::Inference,
                    GrantRight::Outreach => DeviceRight::Outreach,
                    GrantRight::Write => DeviceRight::Write,
                };
                let Target::Right(row) = target(handle)? else {
                    return Err(Failure::Review);
                };
                // The review shows the summary of the host's proposal instead.
                let summary = format!(
                    "Gedächtnis {} · Recht {} freigeben",
                    memory_name(&row.space, row.fact.as_deref()),
                    device_right_name(right)
                );
                if let Some(offer) = &self.right_offer {
                    return Ok((offer.clone(), summary));
                }
                let checked = self.rights_at.ok_or(Failure::Review)?;
                let device = match device.as_deref().map(target).transpose()? {
                    Some(Target::Device(device)) => Some(device.clone()),
                    Some(_) => return Err(Failure::Review),
                    None => None,
                };
                // Another device can also get a right that this one has. The
                // page keeps only the active ones.
                let held = row.held.iter().any(|held| held.right == right);
                if !row.available.contains(&right) && !(device.is_some() && held)
                    || device.is_none() && days.is_some()
                {
                    return Err(Failure::Review);
                }
                let offer = RightOffer {
                    space: row.space.clone(),
                    fact: row.fact.clone(),
                    right,
                    device,
                    expires_at: end_after(checked, *days)?,
                };
                Ok((
                    Memory::Rights {
                        action: Rights::Propose { offer },
                    },
                    summary,
                ))
            }
            // The host refuses it for a device without this permission. A
            // refused write would look uncertain here.
            Change::WithdrawRight { .. } if !self.access.is_some_and(|access| access.revoke) => {
                Err(Failure::Review)
            }
            Change::WithdrawRight { handle } => {
                // Also for an expired or ended right.
                let Target::Held { space, fact, row } = target(handle)? else {
                    return Err(Failure::Review);
                };
                let summary = format!(
                    "Gedächtnis {} · Recht {} Revision {} entziehen{}",
                    memory_name(space, fact.as_deref()),
                    device_right_name(row.right),
                    row.revision,
                    if row.right == DeviceRight::Read {
                        " · beendet auch davon abhängige Rechte und abgeleitete Einträge"
                    } else {
                        ""
                    }
                );
                Ok((
                    Memory::Rights {
                        action: Rights::Withdraw {
                            space: space.clone(),
                            fact: fact.clone(),
                            right: row.right,
                            expected: row.revision,
                        },
                    },
                    summary,
                ))
            }
            _ => Err(Failure::Review),
        }
    }

    pub(super) fn plan_change(&self, change: &Change) -> Result<(Edit, Option<String>)> {
        if let Change::CreateGoal {
            text,
            priority,
            due_at,
            criteria,
            depends_on,
        } = change
        {
            let page = self.draft.as_ref().ok_or(Failure::Review)?;
            return Ok((
                Edit::CreateGoal {
                    expected: page.create_expected.ok_or(Failure::Review)?,
                    statement: text.clone(),
                    priority: priority.map(goal_priority),
                    due_at: goal_due(due_at.as_deref())?,
                    criteria: criteria.clone(),
                    depends_on: depends_on.clone(),
                },
                None,
            ));
        }
        let (handle, goal) = match change {
            Change::EditGoal { handle, .. }
            | Change::EditGoalDetails { handle, .. }
            | Change::ActivateGoal { handle }
            | Change::BlockGoal { handle } => (handle, true),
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
            Change::EditGoalDetails {
                text,
                priority,
                due_at,
                criteria,
                depends_on,
                ..
            } => {
                let parts = row.parts.as_ref().ok_or(Failure::Review)?;
                if text.is_some() && !row.edit
                    || criteria.is_some() && !parts.criteria
                    || depends_on.is_some() && !parts.dependencies
                {
                    return Err(Failure::Review);
                }
                Ok((
                    Edit::EditGoalDetails {
                        id,
                        expected,
                        statement: text.clone(),
                        priority: priority.map(goal_priority),
                        due_at: goal_due(due_at.as_deref())?,
                        criteria: criteria.clone(),
                        depends_on: depends_on.clone(),
                    },
                    None,
                ))
            }
            Change::ActivateGoal { .. } => {
                let page = self
                    .draft
                    .as_ref()
                    .filter(|page| page.can_activate)
                    .ok_or(Failure::Review)?;
                let (replaces, current) = match &page.current {
                    Some((id, revision)) => (Some(id.clone()), *revision),
                    None => (None, 0),
                };
                // The review shows the summary of the host's preview instead.
                Ok((
                    Edit::ActivateGoal {
                        id,
                        revision: expected,
                        replaces,
                        expected: current,
                    },
                    Some(format!(
                        "Zielentwurf {} Revision {expected} wird aktuelles Ziel",
                        row.id
                    )),
                ))
            }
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

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::{
        AssistantInstanceId, AssistantMemoryGrantState as RightState, AssistantSharedMemorySpace,
        AssistantSharedMemoryState as State,
    };
    use harw_types::ContentDigest;

    fn at(second: i64) -> Result<Timestamp> {
        Timestamp::new(second, 0).map_err(|_| Failure::Invalid)
    }

    fn instance(id: &str) -> Result<AssistantInstanceId> {
        AssistantInstanceId::parse(id).map_err(|_| Failure::Invalid)
    }

    fn house(records: u32) -> AssistantSharedMemorySpace {
        AssistantSharedMemorySpace {
            space: "house".into(),
            records,
            readers: 0,
            writers: 0,
        }
    }

    fn assistant(id: &str, active: bool, routed: bool) -> Result<Recipient> {
        Ok(Recipient {
            instance: instance(id)?,
            active,
            provider: routed.then(|| "local".into()),
            model: routed.then(|| "small".into()),
        })
    }

    fn handle(row: &Value) -> Result<String> {
        row["handle"]
            .as_str()
            .map(str::to_owned)
            .ok_or(Failure::Page)
    }

    /// The listing with a ready, an unrouted and an inactive assistant.
    fn listing(checked: Timestamp) -> Result<(Visit, Value)> {
        let mut visit = Visit::new(NonZeroU64::MIN, Instant::now() + BUDGET);
        visit.shared = true;
        let page = visit.shared_projection(
            Read::Shared,
            SharedView::Spaces {
                revision: 3,
                rows: vec![house(0)],
                assistants: vec![
                    assistant("research", true, true)?,
                    assistant("unrouted", true, false)?,
                    assistant("resting", false, true)?,
                ],
            },
            checked,
        )?;
        Ok((visit, page))
    }

    fn grant(
        page: &Value,
        row: usize,
        right: SharedRight,
        purpose: SharedPurpose,
        days: Option<u16>,
    ) -> Result<Change> {
        Ok(Change::ShareGrant {
            space: handle(&page["spaces"][0])?,
            recipient: handle(&page["assistants"][row])?,
            right,
            purpose,
            days,
        })
    }

    fn record(fact: &str) -> Result<SharedRecord> {
        Ok(SharedRecord {
            fact: fact.into(),
            revision: 2,
            updated: at(50)?,
            author: instance("personal")?,
            purpose: Use::Conversation,
            digest: ContentDigest::of(fact.as_bytes()),
        })
    }

    #[test]
    fn a_grant_previews_an_observed_recipient_with_an_end_in_host_time() -> Result<()> {
        let (visit, page) = listing(at(100)?)?;
        for (days, end) in [(Some(7), Some(at(100 + 7 * 24 * 3600)?)), (None, None)] {
            let change = grant(
                &page,
                0,
                SharedRight::Read,
                SharedPurpose::Conversation,
                days,
            )?;
            assert!(matches!(
                visit.share_change(&change),
                Ok((
                    Memory::Shared {
                        action: Shared::Preview { space, instance, right: ShareRight::Read, expires_at, .. }
                    },
                    _
                )) if space == "house" && instance.as_str() == "research" && expires_at == end
            ));
        }
        let read = SharedRight::Read;
        let talk = SharedPurpose::Conversation;
        for refused in [
            grant(&page, 0, read, talk, Some(0))?,
            grant(&page, 0, read, talk, Some(MAX_SHARE_DAYS + 1))?,
            grant(&page, 0, read, SharedPurpose::Lessons, None)?,
            grant(&page, 1, read, talk, None)?,
            grant(&page, 2, read, talk, None)?,
        ] {
            assert!(visit.share_change(&refused).is_err());
        }
        let write = grant(&page, 1, SharedRight::Write, SharedPurpose::Lessons, None)?;
        assert!(visit.share_change(&write).is_ok());
        Ok(())
    }

    #[test]
    fn only_the_exact_previewed_grant_is_applied_and_its_proof_stays_here() -> Result<()> {
        let (mut visit, page) = listing(at(100)?)?;
        let change = grant(
            &page,
            0,
            SharedRight::Read,
            SharedPurpose::Conversation,
            Some(1),
        )?;
        let proof = ContentDigest::of(b"proof");
        let end = at(100 + 24 * 3600)?;
        let (effect, summary) = visit.share_effect(Facts::Shared {
            result: SharedView::Preview {
                space: "house".into(),
                instance: instance("research")?,
                right: ShareRight::Read,
                purpose: Use::Conversation,
                expires_at: Some(end),
                provider: Some("local".into()),
                model: Some("small".into()),
                records: vec![record("heating")?, record("garden")?],
                current_revision: Some(u64::MAX - 2),
                proof,
            },
        })?;
        assert_eq!(effect["records"].as_array().map(Vec::len), Some(2));
        assert_eq!(effect["records"][1]["fact"], "garden");
        assert_eq!(effect["replaces"], (u64::MAX - 2).to_string());
        for hidden in [proof, ContentDigest::of(b"heating")] {
            assert!(!effect.to_string().contains(&hidden.to_string()));
        }
        assert!(summary.contains("research") && summary.contains("local/small"));
        let expected = Shared::Grant {
            space: "house".into(),
            instance: instance("research")?,
            right: ShareRight::Read,
            purpose: Use::Conversation,
            expires_at: Some(end),
            proof,
        };
        assert!(matches!(
            visit.share_change(&change),
            Ok((Memory::Shared { action }, _)) if action == expected
        ));
        assert!(
            visit
                .share_effect(Facts::Changed {
                    revision: 1,
                    replay: false,
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn an_expired_grant_is_withdrawn_with_its_own_revision() -> Result<()> {
        let (mut visit, _) = listing(at(100)?)?;
        let opened = |records| -> Result<SharedView> {
            Ok(SharedView::Space {
                space: house(records),
                grants: vec![Share {
                    instance: instance("research")?,
                    right: ShareRight::Write,
                    purpose: Use::Lessons,
                    revision: 8,
                    expires_at: Some(at(90)?),
                    state: State::Expired,
                    provider: None,
                    model: None,
                }],
                records: vec![record("heating")?],
            })
        };
        let read = || Read::SharedSpace("house".into());
        assert!(
            visit
                .shared_projection(read(), opened(2)?, at(100)?)
                .is_err()
        );
        let page = visit.shared_projection(read(), opened(1)?, at(100)?)?;
        assert_eq!(page["grants"][0]["state"], "expired");
        assert!(page["records"][0].get("digest").is_none());
        let change = Change::ShareWithdraw {
            handle: handle(&page["grants"][0])?,
        };
        assert!(matches!(
            visit.share_change(&change),
            Ok((
                Memory::Shared {
                    action: Shared::Revoke {
                        right: ShareRight::Write,
                        purpose: Use::Lessons,
                        expected: 8,
                        ..
                    }
                },
                _
            ))
        ));
        Ok(())
    }

    #[test]
    fn shared_changes_need_the_current_listing_and_the_acknowledgement() -> Result<()> {
        let (mut visit, page) = listing(at(100)?)?;
        let create = |space: &str| Change::ShareCreate {
            space: space.into(),
        };
        assert!(visit.share_change(&create("house")).is_err());
        assert!(visit.share_change(&create("garden")).is_ok());
        assert!(matches!(visit.read(Op::Shared {}), Ok(Read::Shared)));
        assert!(matches!(
            visit.read(Op::SharedSpace { handle: handle(&page["spaces"][0])? }),
            Ok(Read::SharedSpace(space)) if space == "house"
        ));
        let recipient = handle(&page["assistants"][0])?;
        assert!(visit.read(Op::SharedSpace { handle: recipient }).is_err());
        visit.shared_at = None;
        let write = grant(&page, 0, SharedRight::Write, SharedPurpose::Lessons, None)?;
        assert!(visit.share_change(&write).is_err());
        assert!(visit.share_change(&create("garden")).is_err());
        visit.shared = false;
        assert!(visit.read(Op::Shared {}).is_err());
        Ok(())
    }

    /// A record with an active read right, a dated write right and a device.
    fn rights(checked: Timestamp) -> Result<(Visit, Value)> {
        let held = |right, state, expires_at| HeldRight {
            right,
            revision: 6,
            expires_at,
            state,
            provider: None,
            model: None,
        };
        let mut visit = Visit::new(NonZeroU64::MIN, Instant::now() + BUDGET);
        visit.shared = true;
        visit.access = Some(Access {
            revoke: true,
            ..Access::default()
        });
        let page = visit.rights_projection(
            Read::Rights(0),
            RightsView::List {
                can_grant: true,
                rows: vec![
                    RightRow {
                        space: "house".into(),
                        fact: None,
                        revision: None,
                        selected: true,
                        held: vec![held(DeviceRight::Write, RightState::Expired, Some(at(90)?))],
                        available: vec![DeviceRight::Write],
                        renew: vec![],
                    },
                    RightRow {
                        space: "house".into(),
                        fact: Some("heating".into()),
                        revision: Some(2),
                        selected: true,
                        held: vec![held(DeviceRight::Read, RightState::Active, None)],
                        available: vec![DeviceRight::Inference],
                        renew: vec![DeviceRight::Inference],
                    },
                ],
                next_offset: None,
                devices: vec![DeviceId::try_from_str("phone").map_err(|_| Failure::Invalid)?],
                proposals: vec![],
            },
            checked,
        )?;
        Ok((visit, page))
    }

    #[test]
    fn a_right_needs_an_offered_row_and_an_end_only_for_another_device() -> Result<()> {
        let (mut visit, page) = rights(at(100)?)?;
        assert_eq!(page["can_revoke"], true);
        assert_eq!(page["rows"][0]["held"][0]["state"], "expired");
        assert_eq!(page["rows"][1]["renew"][0], "inference");
        let phone = handle(&page["devices"][0])?;
        let grant = |row: usize, right, device: Option<&String>, days| -> Result<Change> {
            Ok(Change::GrantRight {
                handle: handle(&page["rows"][row])?,
                right,
                device: device.cloned(),
                days,
            })
        };
        assert!(matches!(
            visit.right_change(&grant(1, GrantRight::Inference, None, None)?),
            Ok((Memory::Rights { action: Rights::Propose { offer } }, _))
                if offer.device.is_none() && offer.expires_at.is_none()
        ));
        let end = at(100 + 7 * 24 * 3600)?;
        assert!(matches!(
            visit.right_change(&grant(1, GrantRight::Read, Some(&phone), Some(7))?),
            Ok((Memory::Rights { action: Rights::Propose { offer } }, _))
                if offer.expires_at == Some(end)
                    && offer.device.as_ref().is_some_and(|device| device.as_str() == "phone")
        ));
        let foreign = handle(&page["rows"][0])?;
        for refused in [
            grant(1, GrantRight::Inference, None, Some(7))?,
            grant(1, GrantRight::Read, None, None)?,
            grant(1, GrantRight::Outreach, Some(&phone), None)?,
            grant(1, GrantRight::Read, Some(&foreign), None)?,
            grant(1, GrantRight::Read, Some(&phone), Some(0))?,
            grant(1, GrantRight::Read, Some(&phone), Some(MAX_SHARE_DAYS + 1))?,
        ] {
            assert!(visit.right_change(&refused).is_err());
        }
        let withdraw = Change::WithdrawRight {
            handle: handle(&page["rows"][0]["held"][0])?,
        };
        assert!(matches!(
            visit.right_change(&withdraw),
            Ok((
                Memory::Rights {
                    action: Rights::Withdraw {
                        fact: None,
                        right: DeviceRight::Write,
                        expected: 6,
                        ..
                    }
                },
                _
            ))
        ));
        // Without the permission to withdraw nothing is sent to the host.
        for access in [Some(Access::default()), None] {
            visit.access = access;
            assert!(visit.right_change(&withdraw).is_err());
        }
        // No shared space can be made from the page of the rights.
        let create = Change::ShareCreate {
            space: "garden".into(),
        };
        assert!(visit.share_change(&create).is_err());
        Ok(())
    }

    #[test]
    fn only_the_proposed_right_is_approved_and_its_proof_stays_here() -> Result<()> {
        let (mut visit, page) = rights(at(100)?)?;
        let change = Change::GrantRight {
            handle: handle(&page["rows"][1])?,
            right: GrantRight::Inference,
            device: None,
            days: None,
        };
        let offer = RightOffer {
            space: "house".into(),
            fact: Some("heating".into()),
            right: DeviceRight::Inference,
            device: None,
            expires_at: None,
        };
        let proof = ContentDigest::of(b"proof");
        let proposal = |provider: Option<&str>| Facts::Rights {
            result: Box::new(RightsView::Proposal {
                offer: offer.clone(),
                record_revision: Some(2),
                shared: false,
                provider: provider.map(str::to_owned),
                model: provider.map(|_| "small".to_owned()),
                expires_at: None,
                replaces: Some(5),
                proof,
            }),
        };
        // Without its processor the owner could not decide.
        assert!(visit.right_effect(proposal(None)).is_err());
        assert!(visit.right_offer.is_none());
        let (effect, summary) = visit.right_effect(proposal(Some("local")))?;
        assert!(!effect.to_string().contains(&proof.to_string()));
        assert_eq!(effect["replaces"], "5");
        for part in [
            "house/heating",
            "local/small",
            "Hauptgespräch",
            "bis du es entziehst",
        ] {
            assert!(summary.contains(part));
        }
        let expected = Memory::Rights {
            action: Rights::Approve {
                offer,
                acknowledged: true,
                proof,
            },
        };
        assert!(matches!(visit.right_change(&change), Ok((action, _)) if action == expected));
        Ok(())
    }

    #[test]
    fn rights_continue_only_a_visit_that_knows_them() -> Result<()> {
        let (mut visit, _) = rights(at(100)?)?;
        assert!(matches!(visit.read(Op::Rights {}), Ok(Read::Rights(0))));
        visit.shared = false;
        assert!(visit.read(Op::Rights {}).is_err());
        Ok(())
    }
}
