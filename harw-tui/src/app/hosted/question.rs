//! Structured hosted questions use the same local multi-choice renderer.
//! Only the answer object goes to the current approval transport. Neither
//! room history nor the foreground composer receives an answer summary.

use super::{
    Action, ApprovalRequest, ApprovalRespondParams, ChatApp, Driver, Instant, KeyCode,
    ReviewDecision, TuiEvent, View,
};
use crate::{ask_user_dialog::ASK_ARMING_DELAY, plan_dialog::PlanDialogAction};
use harw_tool_plan::{
    ask_user::{self, AskUserArgs},
    prompt::{AskUserAnswer, AskUserPrompt, PlanUiRequest},
};
use tokio::sync::oneshot;

pub(super) enum Question {
    Prompt(oneshot::Receiver<AskUserAnswer>),
    Unavailable,
}

enum Step {
    Wait(bool),
    Invalid,
    Answer(ApprovalRespondParams),
}

impl Question {
    pub(super) fn open(app: &mut ChatApp, request: &ApprovalRequest) -> Option<Self> {
        let arguments = request.kind.question_arguments()?;
        let validated = serde_json::from_value::<AskUserArgs>(arguments.clone())
            .ok()
            .filter(|args| ask_user::validate(args).is_ok())
            .filter(|_| request.decisions.contains(&ReviewDecision::Approved));
        let Some(args) = validated else {
            View::notice(app, "Question unavailable. Press Esc to skip this request.");
            return Some(Self::Unavailable);
        };
        let (prompt, receiver) = AskUserPrompt::new(args.questions);
        app.session_ui.plan_ui.accept_with_work_driver(
            PlanUiRequest::AskUser(prompt),
            Instant::now(),
            None,
        );
        Some(Self::Prompt(receiver))
    }

    fn input(
        &mut self,
        app: &mut ChatApp,
        request: &ApprovalRequest,
        event: TuiEvent,
        now: Instant,
    ) -> Step {
        if request.is_expired(jiff::Timestamp::now()) {
            return Step::Wait(false);
        }
        let rejected = || {
            Step::Answer(ApprovalRespondParams {
                request_id: request.id.clone(),
                decision: ReviewDecision::Rejected,
                reason: None,
            })
        };
        let Self::Prompt(receiver) = self else {
            return if matches!(event,TuiEvent::Key(key) if key.code==KeyCode::Esc) {
                rejected()
            } else {
                Step::Wait(false)
            };
        };
        let outcome = app.session_ui.plan_ui.handle_event(event, now);
        match outcome.action {
            None => Step::Wait(outcome.redraw),
            Some(PlanDialogAction::Closed) => rejected(),
            Some(PlanDialogAction::Answered(_)) => {
                let Some(answer) = receiver
                    .try_recv()
                    .ok()
                    .and_then(|answer| serde_json::to_string(&answer).ok())
                else {
                    return Step::Invalid;
                };
                if !request.kind.question_arguments().is_some_and(|arguments| {
                    ask_user::parse_hosted_answer(arguments, &answer).is_ok()
                }) {
                    return Step::Invalid;
                }
                Step::Answer(ApprovalRespondParams {
                    request_id: request.id.clone(),
                    decision: ReviewDecision::Approved,
                    reason: Some(answer),
                })
            }
            _ => Step::Invalid,
        }
    }
}

impl View {
    pub(super) fn close_question(&mut self, app: &mut ChatApp) {
        if self.question.take().is_some() {
            app.session_ui.plan_ui.close_all();
        }
    }

    pub(super) fn question_event(
        &mut self,
        app: &mut ChatApp,
        event: TuiEvent,
        captured: Option<Instant>,
        driver: &Driver,
    ) -> bool {
        if self.deciding.is_some() || !self.caps.approve || self.connection != "connected" {
            return false;
        }
        let (Some(shown), Some(read)) = (self.approval_shown, captured) else {
            return false;
        };
        // A key queued before this exact dialog was visible (including
        // repeated Enter while sending a message) cannot answer a question.
        if read.saturating_duration_since(shown) < ASK_ARMING_DELAY
            || matches!(&event,TuiEvent::Key(key) if key.kind!=crossterm::event::KeyEventKind::Press)
        {
            return false;
        }
        let (Some(target), Some(request), Some(question)) = (
            self.target.clone(),
            self.approvals.front(),
            self.question.as_mut(),
        ) else {
            return false;
        };
        let action = match question.input(app, request, event, read) {
            Step::Wait(redraw) => return redraw,
            Step::Invalid => None,
            Step::Answer(params) => Action::reviewed_response(target, request, params),
        };
        let id = request.id.clone();
        if let Some(action) = action
            && self.send(app, driver, action)
        {
            self.deciding = Some(id);
        } else {
            Self::notice(app, "Question unanswered. Review the current options.");
            self.show_approval(app);
        }
        true
    }
}

#[cfg(test)]
mod tests;
