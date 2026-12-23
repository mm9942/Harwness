//! Work status and an independent two-step cycle admission. Only a fresh
//! completed send in this live selection can open a confirmation carrier.

mod follow;
mod tasks;

use std::{io::Read as _, path::Path};

use harw_fsutil::{OpenMode, ensure_private_regular, open_nofollow};
use harw_protocol::uia::{
    AssistantCycleResult, AssistantJobState as State, AssistantJobStatusReply,
    AssistantJobStatusRequest, AssistantWorkDriverStatusReply, AssistantWorkDriverStatusRequest,
};
use harwness_sdk::{
    AssistantActivityState as Observed, AssistantCycleStartState,
    MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES, PersonalUiaSelection, PersonalUiaUpdate,
};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::{
    CHANGED, Capability, Chat, Command, Kind, OptionRow, Report, UNAVAILABLE, digest, store::Watch,
};

pub(super) use tasks::{TasksArgs, WorkView};

pub(super) const REFERENCE: &str =
    "Eine private, aktuelle Statusreferenz des Owners ist erforderlich.";
pub(super) const LOST: &str =
    "Aufnahme unbestätigt. Den gespeicherten Auftragsstatus prüfen, ohne erneut zu starten.";

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum Observation {
    Cycle(AssistantJobStatusReply),
    Driver(AssistantWorkDriverStatusReply),
}

fn project(state: Observed) -> Result<State, String> {
    Ok(match state {
        Observed::Pending => State::Pending,
        Observed::Ready => State::Ready,
        Observed::Running => State::Running,
        Observed::OutcomeUnknown => State::OutcomeUnknown,
        Observed::Blocked => State::Blocked,
        Observed::Completed => State::Completed,
        Observed::Failed => State::Failed,
        Observed::TimedOut => State::TimedOut,
        Observed::Cancelled => State::Cancelled,
        _ => return Err(UNAVAILABLE.into()),
    })
}

fn label(chat: &Chat, state: State) -> &'static str {
    match state {
        State::Pending => chat.label("personal.waiting", "Waiting"),
        State::Ready => chat.label("personal.ready", "Ready"),
        State::Running => chat.label("personal.running", "Running"),
        State::OutcomeUnknown => chat.label("personal.unknown_outcome", "Outcome unknown"),
        State::Blocked => chat.label("personal.blocked", "Blocked"),
        State::Completed => chat.label("personal.completed", "Completed"),
        State::Failed => chat.label("personal.failed", "Failed"),
        State::TimedOut => chat.label("personal.timed_out", "Timed out"),
        State::Cancelled => chat.label("personal.cancelled", "Cancelled"),
    }
}

impl Observation {
    pub(super) fn follows(&self, previous: &Self) -> bool {
        match (self, previous) {
            (Self::Cycle(next), Self::Cycle(last)) => next.follows(last),
            (Self::Driver(next), Self::Driver(last)) => next.follows(last),
            _ => false,
        }
    }

    fn report(&self, chat: &Chat) -> Result<Report, String> {
        let (kind, id, revision, state, time, attempt, result) = match self {
            Self::Cycle(row) => (
                "cycle",
                row.work_id.as_str(),
                row.job_revision,
                row.state,
                row.updated_at,
                row.result.map(|result| result.attempt_epoch.get()),
                row.result,
            ),
            Self::Driver(row) => (
                "work_driver",
                row.request.work_id.as_str(),
                row.job_revision,
                row.state,
                row.updated_at,
                Some(row.attempt_epoch),
                None,
            ),
        };
        let mut report = chat.report(
            chat.label("personal.background", "Background job"),
            json!({
                "kind": kind, "work_id": id, "job_revision": revision, "state": state,
                "updated_at": time, "attempt_epoch": attempt, "result": result,
            }),
        )?;
        report.view.rows.extend([
            format!("{}  ·  {id}", chat.label("personal.job", "Job")),
            format!(
                "{}  ·  {}",
                chat.label("personal.state", "State"),
                label(chat, state)
            ),
            format!(
                "{} {revision}  ·  {time}",
                chat.label("personal.job_revision", "Revision")
            ),
        ]);
        if let Some(attempt) = attempt {
            report.view.rows.push(format!(
                "{}  ·  {attempt}",
                chat.label("personal.attempt", "Attempt")
            ));
        }
        if let Some(result) = result {
            report.view.rows.push(chat.translated(
                "personal.job_result",
                "{count} checks passed · Result {result} · Your decision: see results",
                &[
                    ("count", &result.verified_criteria.to_string()),
                    ("result", &result.sequence.to_string()),
                ],
            ));
        }
        report.view.status = chat
            .label(
                "personal.job_refresh",
                "F8 Refresh status · F5 Return to chat",
            )
            .into();
        Ok(report)
    }
}

impl Chat {
    pub(super) async fn watch(&mut self, kind: Kind, path: &Path) -> Result<Report, String> {
        let origin = self.require(Capability::ObserveActivity)?.clone();
        let file = open_nofollow(path, OpenMode::read_only()).map_err(|_| REFERENCE)?;
        ensure_private_regular(&file).map_err(|_| REFERENCE)?;
        let mut document = String::new();
        file.take(MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES as u64 + 1)
            .read_to_string(&mut document)
            .map_err(|_| REFERENCE)?;
        if document.len() > MAX_ASSISTANT_ACTIVITY_REFERENCE_BYTES {
            return Err(REFERENCE.into());
        }
        let driver = matches!(kind, Kind::WorkDriver);
        if self
            .store
            .state()
            .current()?
            .watch
            .as_ref()
            .is_some_and(|watch| watch.driver == driver && watch.document == document)
        {
            return self.activity().await;
        }
        self.observe(Watch {
            origin,
            document,
            driver,
            last: None,
        })
        .await
    }

    pub(super) async fn activity(&mut self) -> Result<Report, String> {
        let watch = self
            .store
            .state()
            .current()?
            .watch
            .clone()
            .ok_or(REFERENCE)?;
        self.observe(watch).await
    }

    async fn observe(&mut self, mut watch: Watch) -> Result<Report, String> {
        let next = self.read_observation(&watch).await?;
        let finished = matches!(&next, Observation::Cycle(reply) if reply.result.is_some());
        let mut report = next.report(self)?;
        watch.last = Some(next);
        self.store.edit(|state| {
            state.current_mut()?.watch = Some(watch);
            Ok(())
        })?;
        if finished && let Some(row) = self.decision_row() {
            report.view.options.push(row);
        }
        Ok(report)
    }

    async fn read_observation(&self, watch: &Watch) -> Result<Observation, String> {
        let current = self.require(Capability::ObserveActivity)?;
        let mut original = PersonalUiaSelection::default();
        original
            .select(watch.origin.clone())
            .map_err(|_| REFERENCE)?;
        let changed = watch.origin.instance.coordinator.epoch != current.instance.coordinator.epoch;
        let document = watch.document.as_bytes();
        self.verify().await?;
        let next = if watch.driver {
            let mut reference = original
                .import_work_driver(document)
                .map_err(|_| REFERENCE)?;
            let status = super::optional(if changed {
                self.reauthorize(&mut original).await?;
                self.client
                    .resume_work_driver(&original, &mut reference)
                    .await
            } else {
                self.client.read_work_driver(&original, &reference).await
            })?
            .ok_or(UNAVAILABLE)?;
            let mut request = AssistantWorkDriverStatusRequest::decode_document(document)
                .map_err(|_| REFERENCE)?;
            request.instance = current.instance.clone();
            let reply = AssistantWorkDriverStatusReply {
                request: request.clone(),
                job_revision: status.job_revision,
                attempt_epoch: status.attempt_epoch,
                state: project(status.state)?,
                updated_at: status.updated_at.parse().map_err(|_| CHANGED)?,
            };
            reply.validate_for(&request).map_err(|_| CHANGED)?;
            Observation::Driver(reply)
        } else {
            let mut reference = original.import_activity(document).map_err(|_| REFERENCE)?;
            let status = super::optional(if changed {
                self.reauthorize(&mut original).await?;
                self.client.resume_activity(&original, &mut reference).await
            } else {
                self.client.read_activity(&original, &reference).await
            })?
            .ok_or(UNAVAILABLE)?;
            let mut request: AssistantJobStatusRequest =
                serde_json::from_slice(document).map_err(|_| REFERENCE)?;
            request.instance = current.instance.clone();
            let reply = AssistantJobStatusReply {
                instance: request.instance.clone(),
                config_revision: request.config_revision,
                trigger_id: request.trigger_id.clone(),
                work_id: request.work_id.clone(),
                job_revision: status.job_revision,
                state: project(status.state)?,
                updated_at: status.updated_at.parse().map_err(|_| CHANGED)?,
                result: status.result.map(|result| AssistantCycleResult {
                    attempt_epoch: result.attempt_epoch,
                    sequence: result.sequence,
                    verified_criteria: result.verified_criteria,
                    requires_owner_acceptance: result.requires_owner_acceptance,
                }),
            };
            reply.validate_for(&request).map_err(|_| CHANGED)?;
            Observation::Cycle(reply)
        };
        self.verify().await?;
        if watch
            .last
            .as_ref()
            .is_some_and(|previous| !next.follows(previous))
        {
            return Err(CHANGED.into());
        }
        Ok(next)
    }

    async fn reauthorize(&self, original: &mut PersonalUiaSelection) -> Result<(), String> {
        let current = self.require(Capability::ObserveActivity)?;
        let update = self
            .client
            .reauthorize_same_coordinator(original)
            .await
            .map_err(|_| CHANGED)?;
        self.verify().await?;
        if update != PersonalUiaUpdate::Applied
            || !original.presentation().is_some_and(|next| {
                next.instance == current.instance
                    && next.config_revision == current.config_revision
                    && next.definition == current.definition
                    && next.display_name == current.display_name
            })
        {
            return Err(CHANGED.into());
        }
        Ok(())
    }

    pub(super) async fn preview(&mut self) -> Result<Report, String> {
        self.require(Capability::DelegateTasks)?;
        self.require(Capability::ObserveActivity)?;
        let receipt = self.completed.as_ref().ok_or(self.label(
            "personal.job_source",
            "First send a message in this view and wait for confirmation.",
        ))?;
        self.verify().await?;
        let confirmation = self
            .client
            .preview_cycle(&self.selection, receipt)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let offer = confirmation.offer();
        let review = digest(&("harw.cli.personal.cycle.v1", offer))?;
        let mut report = self.report(
            self.label("personal.job_title", "Approved read-only job"),
            json!({}),
        )?;
        report.view.rows.extend([
            format!("{}  ·  {} / {}",self.label("personal.source","Source"),offer.source.user_message.as_str(),offer.source.assistant_message.as_str()),
            format!("{}  ·  {} / {}",self.label("personal.job","Job"),offer.activity.trigger_id.as_str(),offer.activity.work_id.as_str()),
            format!("{}  ·  {}",self.label("personal.approval","Approval"),offer.approval_digest),
            self.translated("personal.job_limits","Due {due} · Expires {expiry}", &[("due",&offer.due_at.to_string()),("expiry",&offer.expires_at.to_string())]),
            self.translated("personal.job_budget","Read targets {targets} · Checks {checks} · Tokens {tokens}", &[("targets",&offer.read_targets.to_string()),("checks",&offer.checks.to_string()),("tokens",&offer.token_budget.to_string())]),
            self.label("personal.job_warning","Confirming replaces the job tracked on this device. Execution remains unconfirmed until a later status check.").into(),
        ]);
        report.view.options.push(OptionRow {
            label: self
                .label("personal.job_add", "Submit the reviewed job")
                .into(),
            command: Command::Confirm { review },
            confirmation: Some(self.translated(
                "personal.job_confirm",
                "Submit only the displayed read-only job {id}?",
                &[("id", offer.activity.work_id.as_str())],
            )),
        });
        self.preview = Some(confirmation);
        Ok(report)
    }

    pub(super) async fn confirm(&mut self, review: &str) -> Result<Report, String> {
        self.require(Capability::DelegateTasks)?;
        let origin = self.require(Capability::ObserveActivity)?.clone();
        let confirmation = self.preview.take().ok_or(CHANGED)?;
        if review != digest(&("harw.cli.personal.cycle.v1", confirmation.offer()))? {
            return Err(CHANGED.into());
        }
        let document = String::from_utf8(confirmation.export_activity().map_err(|_| CHANGED)?)
            .map_err(|_| CHANGED)?;
        self.selection
            .import_activity(document.as_bytes())
            .map_err(|_| CHANGED)?;
        self.verify().await?;
        self.store.edit(|state| {
            state.current_mut()?.watch = Some(Watch {
                origin,
                document,
                driver: false,
                last: None,
            });
            Ok(())
        })?;
        self.verify().await?;
        self.completed = None;
        let reply = confirmation
            .confirm(&self.selection)
            .await
            .map_err(|_| LOST)?;
        self.verify().await?;
        let mut report = self.report(
            self.label("personal.admission", "Job admission"),
            json!({"state": reply.state}),
        )?;
        report.view.rows.push(
            match reply.state {
                AssistantCycleStartState::Admitted => {
                    self.label("personal.job_admitted", "Job accepted.")
                }
                AssistantCycleStartState::AlreadyAdmitted => {
                    self.label("personal.job_duplicate", "Job already accepted.")
                }
            }
            .into(),
        );
        report.view.status = self
            .label(
                "personal.job_refresh",
                "F8 Refresh status · F5 Return to chat",
            )
            .into();
        Ok(report)
    }
}
