//! Completed runs of one schedule from the notebook page. They belong to the
//! automation release, so nothing of a shown note is valid here and nothing
//! from here is valid for a note. Saving a result is sent once. Without an
//! answer it stays uncertain until the runs are read again.

use harw_types::WorkId;
use harwness_sdk::{
    AssistantAutomationAction as Check, AssistantAutomationRequest,
    AssistantAutomationResult as Checked, AssistantEvidenceState as Evidence,
    AssistantRunOutcome as Run, AssistantRunRow,
};

use super::*;

/// The shown page. It keeps handles and digests, never a result.
pub(super) struct State {
    share: Share,
    schedule: String,
    /// Handle and run of every row that can still become a note.
    saveable: Vec<(String, WorkId)>,
    next: Option<(String, WorkId)>,
    observation: (Check, blake3::Hash),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Step {
    Page,
    Renew,
    Save,
}

/// One answered request.
pub(super) struct Visit {
    pub(super) share: Share,
    pub(super) result: Checked,
    pub(super) valid_ms: u128,
}

fn saveable(row: &AssistantRunRow) -> bool {
    row.saved_note.is_none()
        && matches!(
            row.outcome,
            Run::Measured {
                evidence: Evidence::Available,
                ..
            }
        )
}

impl State {
    /// Every step consumes the shown page. Only a renewed one stays.
    pub(super) fn step(&self, operation: &Op) -> Result<(Check, Step)> {
        if self.share.until <= Instant::now() {
            return Err(Failure::Page);
        }
        match operation {
            Op::More { cursor } => {
                let (_, after) = self
                    .next
                    .as_ref()
                    .filter(|(handle, _)| handle == cursor)
                    .ok_or(Failure::Page)?;
                Ok((
                    Check::Runs {
                        schedule: self.schedule.clone(),
                        after: Some(after.clone()),
                    },
                    Step::Page,
                ))
            }
            Op::Renew {} => Ok((self.observation.0.clone(), Step::Renew)),
            Op::SaveRun { run } => {
                let (_, run) = self
                    .saveable
                    .iter()
                    .find(|(handle, _)| handle == run)
                    .filter(|_| self.share.writable)
                    .ok_or(Failure::Review)?;
                Ok((
                    Check::SaveResult {
                        schedule: self.schedule.clone(),
                        run: run.clone(),
                    },
                    Step::Save,
                ))
            }
            _ => Err(Failure::Review),
        }
    }

    pub(super) fn open(action: Check, visit: Visit) -> Result<(Self, Value)> {
        let proof = stamp(&visit.result)?;
        let Checked::Runs {
            schedule,
            rows,
            next,
        } = visit.result
        else {
            return Err(Failure::Changed);
        };
        let mut handles = Vec::new();
        let mut data = Vec::new();
        for row in rows {
            let mut value = serde_json::to_value(&row).map_err(|_| Failure::Invalid)?;
            value["save"] = Value::Null;
            if visit.share.writable && saveable(&row) {
                let handle = token()?;
                value["save"] = json!(handle);
                handles.push((handle, row.work));
            }
            data.push(value);
        }
        let next = match next {
            Some(work) => Some((token()?, work)),
            None => None,
        };
        let data = json!({
            "status":"runs", "schedule":schedule, "rows":data,
            "more":next.as_ref().map(|(handle, _)| handle),
            "valid_ms":visit.valid_ms, "writable":visit.share.writable,
        });
        let state = Self {
            share: visit.share,
            schedule,
            saveable: handles,
            next,
            observation: (action, proof),
        };
        Ok((state, data))
    }

    /// The same page keeps its handles. Any other content retires it.
    pub(super) fn renew(mut self, visit: Visit) -> Result<(Option<Self>, Value)> {
        if stamp(&visit.result)? != self.observation.1 {
            return Ok((None, json!({"status":"changed"})));
        }
        self.share = visit.share;
        let data = json!({
            "status":"renewed", "valid_ms":visit.valid_ms, "writable":self.share.writable,
        });
        Ok((Some(self), data))
    }
}

pub(super) fn saved(result: Checked) -> Result<Value> {
    match result {
        Checked::Saved {
            schedule,
            note,
            revision,
            replay,
            ..
        } => Ok(json!({
            "status":"run_saved", "schedule":schedule, "note":note,
            "revision":revision.to_string(), "replay":replay,
        })),
        Checked::Conflict { id, .. } | Checked::Protected { id } => {
            Ok(json!({"status":"run_refused", "schedule":id}))
        }
        _ => Err(Failure::Unknown),
    }
}

impl Session {
    pub(super) async fn notebook_runs(
        &mut self,
        book: &mut Notebook,
        operation: Op,
        home: &Path,
    ) -> Result<Value> {
        let shown = book.runs.take();
        let (shown, share, action, step) = match operation {
            Op::Runs { schedule } => {
                // Only a page of schedules names the current release.
                let first = match self
                    .runs_call(None, Check::Page { offset: 0 }, home)
                    .await?
                {
                    ControlFlow::Break(data) => return Ok(data),
                    ControlFlow::Continue(visit) => visit,
                };
                let action = Check::Runs {
                    schedule,
                    after: None,
                };
                (None, first.share, action, Step::Page)
            }
            operation => {
                let shown = shown.ok_or(Failure::Page)?;
                let (action, step) = shown.step(&operation)?;
                let share = shown.share.clone();
                (Some(shown), share, action, step)
            }
        };
        if step == Step::Save {
            if self.chat.pending() {
                return Err(Failure::Review);
            }
            let now = Instant::now();
            if self.expires <= now
                || self.grant_until.is_none_or(|until| until <= now)
                || !self.binding.current(home)
            {
                return Err(Failure::Expired);
            }
        }
        let visit = match self.runs_call(Some(&share), action.clone(), home).await? {
            ControlFlow::Break(data) => return Ok(data),
            ControlFlow::Continue(visit) => visit,
        };
        let (state, data) = match (step, shown) {
            (Step::Save, _) => return saved(visit.result),
            (Step::Renew, Some(shown)) => shown.renew(visit)?,
            (Step::Renew, None) => return Err(Failure::Page),
            (Step::Page, _) => {
                let (state, data) = State::open(action, visit)?;
                (Some(state), data)
            }
        };
        if state.is_some() {
            self.notebook = Notebook {
                runs: state,
                ..Notebook::default()
            };
        }
        Ok(data)
    }

    /// A refused read is unavailable and never an empty history. After a
    /// write was sent, everything but its exact answer is uncertain.
    async fn runs_call(
        &mut self,
        held: Option<&Share>,
        action: Check,
        home: &Path,
    ) -> Result<ControlFlow<Value, Visit>> {
        let Some(grant) = &self.permissions else {
            return Ok(ControlFlow::Break(json!({"status":"unavailable"})));
        };
        let request = AssistantAutomationRequest {
            instance: grant.instance.clone(),
            definition: grant.definition.clone(),
            config_revision: grant.config_revision,
            grant_revision: grant.grant_revision,
            sharing_revision: held.map(|share| share.revision),
            action,
        };
        request.validate().map_err(|_| Failure::Invalid)?;
        let writing = request.action.writes();
        let start = Instant::now();
        let reply = self
            .client
            .automation_if_current(
                &self.selection,
                request.grant_revision,
                request.sharing_revision,
                request.action.clone(),
                || {
                    self.source.verify().is_ok()
                        && self.binding.current(home)
                        && self.expires > Instant::now()
                        && self.grant_until.is_some_and(|until| until > Instant::now())
                        && held.is_none_or(|share| share.until > Instant::now())
                },
            )
            .await;
        let reply = match reply {
            Ok(reply) => reply,
            Err(error) => {
                let reason = Failure::from(error);
                let refreshed = if matches!(reason, Failure::Denied | Failure::Unsupported) {
                    self.refresh_permissions().await
                } else {
                    Ok(())
                };
                if writing {
                    return Ok(ControlFlow::Break(json!({"status":"uncertain"})));
                }
                refreshed?;
                return match reason {
                    Failure::Denied | Failure::Unsupported | Failure::Invalid => {
                        Ok(ControlFlow::Break(json!({"status":"unavailable"})))
                    }
                    _ => Err(reason),
                };
            }
        };
        let same = reply.expires_at == grant.expires_at
            && reply.validate_for(&request).is_ok()
            && held.is_none_or(|share| share.writable == reply.access.save_results);
        let deadline = grant_deadline(start, reply.checked_at, reply.expires_at);
        let (true, Ok(deadline), Some(granted)) = (same, deadline, self.grant_until) else {
            if writing {
                return Ok(ControlFlow::Break(json!({"status":"uncertain"})));
            }
            return Err(Failure::Changed);
        };
        self.grant_until = Some(deadline.min(granted));
        let until = deadline.min(self.expires).min(start + LEASE);
        if until <= Instant::now() && !writing {
            return Err(Failure::Page);
        }
        Ok(ControlFlow::Continue(Visit {
            share: Share {
                revision: reply.sharing_revision,
                writable: reply.access.save_results,
                until,
            },
            valid_ms: until.saturating_duration_since(start).as_millis(),
            result: reply.result,
        }))
    }
}
