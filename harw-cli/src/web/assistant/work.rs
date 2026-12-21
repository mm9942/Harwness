//! Exact owner reviews for one settings CAS or one cycle admission.
//! Ordinary activity visits can only observe an already approved job.

use harw_web::assistant::ActivityKind;
use harwness_sdk::{
    AssistantActivityReference, AssistantActivityState, AssistantCycleConfirmation,
    AssistantLifecycleAction, AssistantLifecycleReply, AssistantSettingsReply,
    AssistantWorkDriverReference,
};

use super::{
    BrowserAccess, Client, Command, Failure, Path, PersonalUiaSelection, Result, Session, Value,
    json, pairing::Review, token,
};

#[derive(Default)]
pub(super) struct Work {
    review: Option<Proposal>,
    watch: Option<Watch>,
    reconnect: bool,
}

enum Proposal {
    Lifecycle {
        review: Review,
        reply: Box<AssistantLifecycleReply>,
    },
    Settings {
        reviews: Vec<Review>,
        reply: Box<AssistantSettingsReply>,
    },
    Cycle {
        review: Review,
        confirmation: Box<AssistantCycleConfirmation>,
    },
}

enum Watch {
    Cycle(AssistantActivityReference),
    Driver(AssistantWorkDriverReference),
}

impl Session {
    pub(super) async fn review(
        &mut self,
        home: &Path,
        access: &BrowserAccess,
        command: Command,
    ) -> Result<Value> {
        if self.chat.pending() {
            return Err(Failure::Unknown);
        }
        let view = self.selection.presentation().ok_or(Failure::Changed)?;
        let identity = format!(
            "{} · {} · Revision {}",
            view.display_name,
            view.instance.key.instance_id.as_str(),
            view.config_revision
        );
        match command {
            Command::Lifecycle {} => {
                self.work.withdraw_reviews();
                let reply = self.client.lifecycle(&self.selection).await?;
                let purpose = if reply.paused {
                    "Fortsetzen"
                } else {
                    "Pausieren"
                };
                let review = Review {
                    id: token()?,
                    summary: format!("{identity} · {purpose}"),
                };
                self.binding
                    .reviews(home, vec![review.clone()])
                    .map_err(|_| Failure::Review)?;
                let data = json!({"paused": reply.paused, "review": review.id});
                self.work.review = Some(Proposal::Lifecycle {
                    review,
                    reply: Box::new(reply),
                });
                Ok(data)
            }
            Command::ApplyLifecycle { review } => {
                let Some(Proposal::Lifecycle {
                    review: expected,
                    reply,
                }) = &self.work.review
                else {
                    return Err(Failure::Review);
                };
                if expected.id != review {
                    return Err(Failure::Review);
                }
                self.binding
                    .authorize(
                        home,
                        &review,
                        access.code.as_deref().ok_or(Failure::Review)?,
                    )
                    .map_err(|_| Failure::Review)?;
                let action = if reply.paused {
                    AssistantLifecycleAction::Resume
                } else {
                    AssistantLifecycleAction::Pause
                };
                let snapshot = reply.clone();
                self.work.withdraw_reviews();
                let result = self
                    .client
                    .apply_lifecycle(&self.selection, &snapshot, action)
                    .await;
                self.clear();
                let applied = result.map_err(|_| Failure::Changed)?;
                Ok(json!({"applied":true, "paused":applied.paused}))
            }
            Command::Settings {} => {
                self.work.withdraw_reviews();
                let reply = self.client.settings(&self.selection).await?;
                let mut reviews = Vec::new();
                let mut choices = Vec::new();
                for choice in &reply.choices {
                    let review = Review {
                        id: token()?,
                        summary: format!(
                            "{identity} · Modell {}/{} · Rechenaufwand {}",
                            choice.provider,
                            choice.model,
                            choice.effort.as_deref().unwrap_or("Vorgabe")
                        ),
                    };
                    choices.push(json!({"value":choice, "review":review.id}));
                    reviews.push(review);
                }
                self.binding
                    .reviews(home, reviews.clone())
                    .map_err(|_| Failure::Review)?;
                let data = json!({"current":reply.current, "choices":choices});
                self.work.review = Some(Proposal::Settings {
                    reviews,
                    reply: Box::new(reply),
                });
                Ok(data)
            }
            Command::ApplySettings { review, choice } => {
                let Some(Proposal::Settings { reviews, reply }) = &self.work.review else {
                    return Err(Failure::Review);
                };
                let index = usize::from(choice);
                let proposal = reviews
                    .get(index)
                    .filter(|r| r.id == review)
                    .ok_or(Failure::Review)?;
                let candidate = reply.choices.get(index).ok_or(Failure::Review)?;
                reply
                    .change_request(candidate)
                    .map_err(|_| Failure::Review)?;
                self.binding
                    .authorize(
                        home,
                        &proposal.id,
                        access.code.as_deref().ok_or(Failure::Review)?,
                    )
                    .map_err(|_| Failure::Review)?;
                let selected = candidate.clone();
                let snapshot = reply.clone();
                self.work.withdraw_reviews();
                // A disconnected or concurrent reply must force a fresh
                // discovery and review, never a repeated write.
                let result = self
                    .client
                    .apply_settings(&self.selection, &snapshot, &selected)
                    .await;
                self.clear();
                let applied = result.map_err(|_| Failure::Changed)?;
                Ok(json!({"applied":true, "revision":applied.config_revision.to_string()}))
            }
            Command::PreviewCycle {} => {
                self.work.withdraw_reviews();
                let confirmation = self
                    .client
                    .preview_cycle(&self.selection, self.chat.completed()?)
                    .await?;
                let offer = confirmation.offer();
                let digest =
                    serde_json::to_string(&offer.approval_digest).map_err(|_| Failure::Invalid)?;
                let review = Review {
                    id: token()?,
                    summary: format!(
                        "{identity} · Leseauftrag {} · {} Quellen · {} Prüfungen · {} Tokens · fällig {} · gültig bis {} · Prüfsumme {digest}",
                        offer.activity.work_id.as_str(),
                        offer.read_targets,
                        offer.checks,
                        offer.token_budget,
                        offer.due_at,
                        offer.expires_at,
                    ),
                };
                let document = String::from_utf8(confirmation.export_activity()?)
                    .map_err(|_| Failure::Invalid)?;
                let data = json!({
                    "id":offer.activity.work_id.as_str(), "review":review.id, "document":document,
                    "digest":offer.approval_digest, "due_at":offer.due_at.to_string(), "expires_at":offer.expires_at.to_string(),
                    "token_budget":offer.token_budget.to_string(), "read_targets":offer.read_targets, "checks":offer.checks,
                });
                self.binding
                    .reviews(home, vec![review.clone()])
                    .map_err(|_| Failure::Review)?;
                self.work.review = Some(Proposal::Cycle {
                    review,
                    confirmation: Box::new(confirmation),
                });
                Ok(data)
            }
            Command::StartCycle { review } => {
                let Some(Proposal::Cycle {
                    review: expected,
                    confirmation,
                }) = &self.work.review
                else {
                    return Err(Failure::Review);
                };
                if expected.id != review {
                    return Err(Failure::Review);
                }
                let reference = self
                    .selection
                    .import_activity(&confirmation.export_activity()?)?;
                self.binding
                    .authorize(
                        home,
                        &review,
                        access.code.as_deref().ok_or(Failure::Review)?,
                    )
                    .map_err(|_| Failure::Review)?;
                let Some(Proposal::Cycle { confirmation, .. }) = self.work.review.take() else {
                    return Err(Failure::Review);
                };
                self.work.watch = Some(Watch::Cycle(reference));
                self.work.reconnect = false;
                let reply = (*confirmation)
                    .confirm(&self.selection)
                    .await
                    .map_err(|e| match Failure::from(e) {
                        Failure::Denied => Failure::Denied,
                        _ => Failure::Unknown,
                    })?;
                Ok(json!({"admission":reply.state}))
            }
            _ => Err(Failure::Invalid),
        }
    }
}

impl Work {
    pub(super) fn watching(&self) -> bool {
        self.watch.is_some()
    }

    pub(super) fn withdraw_reviews(&mut self) {
        self.review = None;
    }

    pub(super) fn reconnect(&mut self) {
        self.reconnect = self.watching();
    }

    pub(super) fn watch(
        &mut self,
        selected: &PersonalUiaSelection,
        kind: ActivityKind,
        document: &str,
    ) -> Result<()> {
        if document.len() > 32 * 1024 {
            return Err(Failure::Invalid);
        }
        let watch = match kind {
            ActivityKind::Cycle => Watch::Cycle(
                selected
                    .import_activity(document.as_bytes())
                    .map_err(|_| Failure::Invalid)?,
            ),
            ActivityKind::WorkDriver => Watch::Driver(
                selected
                    .import_work_driver(document.as_bytes())
                    .map_err(|_| Failure::Invalid)?,
            ),
        };
        self.watch = Some(watch);
        self.reconnect = false;
        Ok(())
    }

    pub(super) async fn read(
        &mut self,
        client: &Client,
        selected: &PersonalUiaSelection,
    ) -> Result<Value> {
        let data = match self.watch.as_mut().ok_or(Failure::Invalid)? {
            Watch::Cycle(reference) => {
                let status = if self.reconnect {
                    client.resume_activity(selected, reference).await?
                } else {
                    client.read_activity(selected, reference).await?
                };
                json!({
                    "kind":"cycle", "id":reference.work_id(), "revision":status.job_revision.to_string(),
                    "state":state(status.state), "updated_at":status.updated_at,
                    "result":status.result.map(|result|json!({
                        "attempt":result.attempt_epoch.to_string(), "sequence":result.sequence.to_string(),
                        "verified":result.verified_criteria, "owner_acceptance":result.requires_owner_acceptance,
                    })),
                })
            }
            Watch::Driver(reference) => {
                let status = if self.reconnect {
                    client.resume_work_driver(selected, reference).await?
                } else {
                    client.read_work_driver(selected, reference).await?
                };
                json!({
                    "kind":"work_driver", "id":reference.work_id(), "revision":status.job_revision.to_string(),
                    "state":state(status.state), "updated_at":status.updated_at,
                    "attempt":status.attempt_epoch.to_string(),
                })
            }
        };
        self.reconnect = false;
        Ok(data)
    }
}

fn state(state: AssistantActivityState) -> &'static str {
    match state {
        AssistantActivityState::Pending => "pending",
        AssistantActivityState::Ready => "ready",
        AssistantActivityState::Running => "running",
        AssistantActivityState::OutcomeUnknown => "outcome_unknown",
        AssistantActivityState::Blocked => "blocked",
        AssistantActivityState::Completed => "completed",
        AssistantActivityState::Failed => "failed",
        AssistantActivityState::TimedOut => "timed_out",
        AssistantActivityState::Cancelled => "cancelled",
        _ => "unsupported",
    }
}
