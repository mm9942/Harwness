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
        /// Present only when the host reported the work state.
        work: Option<Review>,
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
                let work = match reply.work_paused {
                    Some(paused) => {
                        let purpose = if paused {
                            "Neue Arbeit fortsetzen"
                        } else {
                            "Neue Arbeit pausieren"
                        };
                        Some(Review {
                            id: token()?,
                            summary: format!("{identity} · {purpose}"),
                        })
                    }
                    None => None,
                };
                // Each call replaces the list, so publish both together.
                self.binding
                    .reviews(
                        home,
                        std::iter::once(&review).chain(&work).cloned().collect(),
                    )
                    .map_err(|_| Failure::Review)?;
                let data = json!({
                    "paused": reply.paused, "review": review.id,
                    "work": work.as_ref().map(|review| json!({
                        "paused": reply.work_paused, "review": review.id,
                    })),
                });
                self.work.review = Some(Proposal::Lifecycle {
                    review,
                    work,
                    reply: Box::new(reply),
                });
                Ok(data)
            }
            Command::ApplyLifecycle { review } => {
                let Some(Proposal::Lifecycle {
                    review: expected,
                    work,
                    reply,
                }) = &self.work.review
                else {
                    return Err(Failure::Review);
                };
                let action = lifecycle_action(&review, expected, work.as_ref(), reply)?;
                reply.change_request(action).map_err(|_| Failure::Review)?;
                self.binding
                    .authorize(
                        home,
                        &review,
                        access.code.as_deref().ok_or(Failure::Review)?,
                    )
                    .map_err(|_| Failure::Review)?;
                let snapshot = reply.clone();
                self.work.withdraw_reviews();
                let result = self
                    .client
                    .apply_lifecycle(&self.selection, &snapshot, action)
                    .await;
                self.clear();
                let applied = result.map_err(|_| Failure::Changed)?;
                Ok(json!({
                    "applied":true, "paused":applied.paused, "work_paused":applied.work_paused,
                }))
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

/// The opaque review id selects the state and thereby exactly one change.
fn lifecycle_action(
    id: &str,
    review: &Review,
    work: Option<&Review>,
    reply: &AssistantLifecycleReply,
) -> Result<AssistantLifecycleAction> {
    if review.id == id {
        return Ok(if reply.paused {
            AssistantLifecycleAction::Resume
        } else {
            AssistantLifecycleAction::Pause
        });
    }
    if work.is_none_or(|work| work.id != id) {
        return Err(Failure::Review);
    }
    match reply.work_paused {
        Some(true) => Ok(AssistantLifecycleAction::ResumeWork),
        Some(false) => Ok(AssistantLifecycleAction::PauseWork),
        None => Err(Failure::Review),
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

#[cfg(test)]
mod tests {
    use super::*;

    fn review(id: &str) -> Review {
        Review {
            id: id.to_owned(),
            summary: String::new(),
        }
    }

    fn reply(
        paused: bool,
        work: Option<bool>,
    ) -> std::result::Result<AssistantLifecycleReply, serde_json::Error> {
        let mut reply: AssistantLifecycleReply = serde_json::from_value(json!({
            "instance": {
                "key": {
                    "scope": {"issuer":"hub","issuer_key_fingerprint":vec![1u8;32],
                              "tenant":"tenant","user_id":"member"},
                    "instance_id":"first"
                },
                "coordinator":{"node":"host","key_fingerprint":vec![2u8;32],"epoch":1}
            },
            "definition":{"id":"fixture","revision":1,"digest":"ab".repeat(32)},
            "config_revision":5, "grant_revision":9, "paused":paused
        }))?;
        reply.work_revision = work.map(|_| 4);
        reply.work_paused = work;
        Ok(reply)
    }

    #[test]
    fn each_review_selects_only_its_own_change() -> std::result::Result<(), serde_json::Error> {
        use AssistantLifecycleAction::{Pause, PauseWork, Resume, ResumeWork};

        let (instance, work) = (review("instance"), review("work"));
        let select = |id: &str, reply: &AssistantLifecycleReply| {
            lifecycle_action(id, &instance, Some(&work), reply)
        };
        let state = reply(true, Some(false))?;
        assert!(matches!(select("instance", &state), Ok(Resume)));
        assert!(matches!(select("work", &state), Ok(PauseWork)));
        let state = reply(false, Some(true))?;
        assert!(matches!(select("instance", &state), Ok(Pause)));
        assert!(matches!(select("work", &state), Ok(ResumeWork)));
        assert!(matches!(select("other", &state), Err(Failure::Review)));
        Ok(())
    }

    #[test]
    fn an_unreported_work_state_offers_no_change() -> std::result::Result<(), serde_json::Error> {
        let (instance, work) = (review("instance"), review("work"));
        let state = reply(false, None)?;
        for work in [None, Some(&work)] {
            assert!(matches!(
                lifecycle_action("work", &instance, work, &state),
                Err(Failure::Review)
            ));
        }
        Ok(())
    }
}
