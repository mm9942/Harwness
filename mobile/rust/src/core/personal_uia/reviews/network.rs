use super::super::valid_interval;
use super::{
    MobilePersonalUiaOwnerCommand as Command, MobilePersonalUiaOwnerPage as Page,
    MobilePersonalUiaOwnerResult as View, MobilePersonalUiaOwnerReview as Review,
    MobilePersonalUiaVisit, Status,
};
use harw_protocol::uia::{
    AssistantLearningAction, AssistantLearningRequest, AssistantMemoryAction,
    AssistantMemoryRequest, AssistantOutreachAction, AssistantOutreachRequest,
    AssistantPermissionsRequest, AssistantPlanningAction, AssistantPlanningRequest,
    AssistantSchedulingAction, AssistantSchedulingRequest, AssistantWorkbenchAction,
    AssistantWorkbenchRequest,
};
use std::{
    num::NonZeroU64,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

mod learning;
mod memory;
mod outreach;
mod planning;
#[cfg(feature = "local-host")]
mod release;
mod scheduling;
mod suggestion;

pub(super) struct Authority {
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    until: Instant,
    state: Binding,
}

enum Binding {
    Suggestion(Box<suggestion::Bound>),
    Proposals(Vec<String>),
    Planning(planning::Bound),
    Memory(memory::Bound),
    Outreach(outreach::Bound),
    Scheduling(scheduling::Bound),
}

enum Action {
    Note(suggestion::Operation),
    Learning(AssistantLearningAction),
    Planning(AssistantPlanningAction, Option<Box<planning::Preview>>),
    Memory(AssistantMemoryAction),
    MemoryRights(memory::RightsPage),
    Outreach(AssistantOutreachAction, Option<outreach::Preview>),
    Scheduling(AssistantSchedulingAction, Option<scheduling::Preview>),
    ReminderNotes(scheduling::Notes),
    Automation(scheduling::Automation),
}

impl Authority {
    fn resolve(self, command: Command, now: Instant) -> Result<Action, Status> {
        if now >= self.until
            || (matches!(
                command,
                Command::PreviewMemoryRescan
                    | Command::RescanMemory
                    | Command::MemoryRescanStatus
                    | Command::PreviewBroadMemoryRescan
                    | Command::BroadRescanMemory
                    | Command::BroadMemoryRescanStatus
                    | Command::CancelBroadMemoryRescan
            ) && self.sharing.is_none())
        {
            return Err(Status::RefreshRequired);
        }
        match self.state {
            Binding::Suggestion(selection) if matches!(command, Command::SaveSuggestion) => {
                Ok(Action::Note(suggestion::Operation::Confirm(selection)))
            }
            Binding::Suggestion(_) => Err(Status::RefreshRequired),
            Binding::Proposals(tokens) => learning::decision(tokens, command).map(Action::Learning),
            Binding::Outreach(bound) => bound.action(command),
            Binding::Scheduling(bound) => bound.action(command),
            Binding::Planning(targets) => targets.action(command),
            Binding::Memory(records) => match records.rights_page(&command) {
                Some(page) => Ok(Action::MemoryRights(page)),
                None => records.action(command).map(Action::Memory),
            },
        }
    }
}

struct Projection {
    grant: NonZeroU64,
    sharing: Option<NonZeroU64>,
    lifetime: u64,
    result: View,
    next: Option<Binding>,
}

impl MobilePersonalUiaVisit {
    pub(super) async fn review_owner_request(
        &self,
        command: Command,
        reviewed: Option<Arc<Review>>,
    ) -> Result<Page, Status> {
        let started = Instant::now();
        if !self.reader.current() {
            return Err(Status::RefreshRequired);
        }
        let (grant_revision, sharing_revision, until, action) = if let Some(review) = reviewed {
            if !review.reader.ptr_eq(&Arc::downgrade(&self.reader)) {
                return Err(Status::RefreshRequired);
            }
            let saved = review
                .page
                .lock()
                .ok()
                .and_then(|mut slot| slot.take())
                .ok_or(Status::RefreshRequired)?;
            (
                saved.grant,
                saved.sharing,
                Some(saved.until),
                saved.resolve(command, started)?,
            )
        } else {
            let mut action = match command {
                Command::Suggest { selector } => Action::Note(suggestion::Operation::Inspect {
                    selector,
                    capabilities: Vec::new(),
                }),
                Command::Scheduling => {
                    Action::Scheduling(AssistantSchedulingAction::Inspect { offset: 0 }, None)
                }
                Command::Outreach => Action::Outreach(AssistantOutreachAction::Inspect, None),
                Command::Learning => Action::Learning(AssistantLearningAction::List),
                Command::Planning => {
                    Action::Planning(AssistantPlanningAction::InspectAll { offset: 0 }, None)
                }
                Command::GoalDraft => {
                    Action::Planning(AssistantPlanningAction::InspectDraft {}, None)
                }
                Command::Memory => Action::Memory(AssistantMemoryAction::Overview),
                _ => return Err(Status::RefreshRequired),
            };
            let permissions = self
                .exchange_permissions(
                    AssistantPermissionsRequest {
                        instance: self.reader.expected.clone(),
                        definition: self.definition.clone(),
                        config_revision: self.config_revision,
                    },
                    false,
                )
                .await?;
            let budget = valid_interval(permissions.checked_at, permissions.expires_at).min(90_000);
            if let Action::Note(suggestion::Operation::Inspect { capabilities, .. }) = &mut action {
                *capabilities = permissions.capabilities;
            }
            (
                permissions.grant_revision,
                None,
                Some(started + Duration::from_millis(budget)),
                action,
            )
        };
        let instance = self.reader.expected.clone();
        let definition = self.definition.clone();
        let config_revision = self.config_revision;
        let (projection, writing) = match action {
            Action::Note(operation) => {
                let writing = matches!(operation, suggestion::Operation::Confirm(_));
                (
                    self.suggest_note(operation, grant_revision, sharing_revision, until)
                        .await?,
                    writing,
                )
            }
            Action::Learning(action) => {
                let writing = !matches!(action, AssistantLearningAction::List);
                let request = AssistantLearningRequest {
                    instance,
                    definition,
                    config_revision,
                    grant_revision,
                    action,
                };
                request.validate().map_err(|_| Status::Denied)?;
                let reply = self.exchange_learning(request, (writing, until)).await?;
                (learning::project(reply), writing)
            }
            Action::Outreach(action, preview) => {
                let writing = matches!(action, AssistantOutreachAction::Apply { .. });
                let request = AssistantOutreachRequest {
                    instance,
                    definition,
                    config_revision,
                    grant_revision,
                    sharing_revision,
                    action,
                };
                request.validate().map_err(|_| Status::Denied)?;
                let reply = self.exchange_outreach(request, (writing, until)).await?;
                let inbox = self.watched_inbox(&reply, started).await?;
                (outreach::project(reply, preview, inbox)?, writing)
            }
            Action::Scheduling(action, preview) => {
                let writing = action.writes();
                let request = AssistantSchedulingRequest {
                    instance,
                    definition,
                    config_revision,
                    grant_revision,
                    sharing_revision,
                    action,
                };
                request.validate().map_err(|_| Status::Denied)?;
                let reply = self.exchange_scheduling(request, (writing, until)).await?;
                (scheduling::project(reply, preview)?, writing)
            }
            Action::ReminderNotes(params) => {
                // A separate read-only Workbench visit. Keep both policy
                // revisions bound and never extend the scheduling deadline.
                let request = AssistantWorkbenchRequest {
                    instance,
                    definition,
                    config_revision,
                    grant_revision,
                    sharing_revision: params.notebook,
                    action: AssistantWorkbenchAction::List {
                        query: params.query.clone(),
                        archived: false,
                        offset: params.offset,
                    },
                };
                request.validate().map_err(|_| Status::Denied)?;
                let reply = self.exchange_workbench(request, (false, until)).await?;
                let scheduling_policy = sharing_revision.ok_or(Status::RefreshRequired)?;
                let budget = until
                    .ok_or(Status::RefreshRequired)?
                    .saturating_duration_since(started);
                (
                    scheduling::notes(reply, params, scheduling_policy, budget)?,
                    false,
                )
            }
            Action::Automation(operation) => {
                let writing = operation.writes();
                (
                    self.automate(operation, grant_revision, sharing_revision, until)
                        .await?,
                    writing,
                )
            }
            Action::Planning(action, preview) => {
                let writing = action.writes();
                let request = AssistantPlanningRequest {
                    instance,
                    definition,
                    config_revision,
                    grant_revision,
                    sharing_revision,
                    action,
                };
                request.validate().map_err(|_| Status::Denied)?;
                let older = planning::older(&request.action);
                let first = self
                    .exchange_planning(request.clone(), (writing, until))
                    .await;
                let (reply, known) = match (first, older) {
                    // An older host refuses these reads, which is visible here
                    // only as unavailable. The plain read tells it from a lost
                    // connection. Neither of them stores anything.
                    (Err(Status::Unavailable), Some(action)) => {
                        let read = AssistantPlanningRequest {
                            action,
                            ..request.clone()
                        };
                        (self.exchange_planning(read, (false, until)).await?, false)
                    }
                    // The host can still answer these after it stored the
                    // change.
                    (Err(Status::Revoked | Status::Denied | Status::Busy), _) if writing => {
                        return Err(Status::Unconfirmed);
                    }
                    (reply, _) => (reply?, true),
                };
                (
                    planning::project(reply, &request.action, known, preview)?,
                    writing,
                )
            }
            Action::Memory(action) => {
                let writing = action.writes();
                let search = match &action {
                    AssistantMemoryAction::Search { query, .. } => Some(query.clone()),
                    _ => None,
                };
                let request = AssistantMemoryRequest {
                    instance,
                    definition,
                    config_revision,
                    grant_revision,
                    sharing_revision,
                    action,
                };
                request.validate().map_err(|_| Status::Denied)?;
                // Only this exact connection can say whether it knows shared memory.
                let rescanning = matches!(
                    request.action,
                    AssistantMemoryAction::Rescan { .. }
                        | AssistantMemoryAction::BroadRescan { .. }
                        | AssistantMemoryAction::CancelBroadRescan { .. }
                );
                let (reply, known) = match self.exchange_memory(request, (writing, until)).await {
                    Err(Status::Revoked | Status::Denied | Status::Busy) if rescanning => {
                        return Err(Status::Unconfirmed);
                    }
                    reply => reply?,
                };
                let projection = memory::project(reply, search, known).map_err(|status| {
                    if rescanning {
                        Status::Unconfirmed
                    } else {
                        status
                    }
                })?;
                (projection, writing)
            }
            Action::MemoryRights(page) => (
                self.memory_rights(page, grant_revision, sharing_revision, until)
                    .await?,
                false,
            ),
        };
        let Projection {
            grant,
            sharing,
            lifetime,
            result,
            next,
        } = projection;
        let valid_for_millis = lifetime.min(90_000);
        let until = started + Duration::from_millis(valid_for_millis);
        if Instant::now() >= until || !self.reader.current() {
            return Err(if writing {
                Status::Unconfirmed
            } else {
                Status::RefreshRequired
            });
        }
        let review = next.map(|state| {
            Arc::new(Review {
                reader: Arc::downgrade(&self.reader),
                page: Mutex::new(Some(Authority {
                    grant,
                    sharing,
                    until,
                    state,
                })),
                #[cfg(feature = "local-host")]
                definition: self.definition.clone(),
                #[cfg(feature = "local-host")]
                config_revision: self.config_revision,
            })
        });
        Ok(Page {
            status: Status::Ready,
            grant_revision: Some(grant.get()),
            sharing_revision: sharing.map(NonZeroU64::get),
            valid_for_millis,
            result: Some(result),
            review,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposals(now: Instant) -> Authority {
        Authority {
            grant: NonZeroU64::MIN,
            sharing: None,
            until: now + Duration::from_secs(5),
            state: Binding::Proposals(vec!["1".repeat(64), "2".repeat(64)]),
        }
    }

    #[test]
    fn only_a_specific_current_row_can_resolve_a_learning_decision() {
        let now = Instant::now();
        let reject = |index| Command::Decide {
            index,
            accept: false,
        };
        assert!(matches!(proposals(now).resolve(reject(1), now),
            Ok(Action::Learning(AssistantLearningAction::Reject{review})) if review=="2".repeat(64)));
        assert!(proposals(now).resolve(reject(2), now).is_err());
        assert!(proposals(now).resolve(Command::ConfirmPlan, now).is_err());
        assert!(
            proposals(now)
                .resolve(reject(0), now + Duration::from_secs(5))
                .is_err()
        );
    }

    #[test]
    fn a_schedule_confirm_needs_its_own_current_page() {
        let now = Instant::now();
        let confirm = || Command::Automation {
            step: super::super::MobileAutomationStep::Confirm,
        };
        assert!(matches!(
            proposals(now).resolve(confirm(), now),
            Err(Status::RefreshRequired)
        ));
        assert!(matches!(
            proposals(now).resolve(confirm(), now + Duration::from_secs(5)),
            Err(Status::RefreshRequired)
        ));
    }
}
