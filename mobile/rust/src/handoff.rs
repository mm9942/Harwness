//! Hands one job from the phone to a new chat on a server. Only what the
//! request contains is sent: no history, persona, file or key of this phone.
//! No step is ever repeated, an unknown outcome is reported as such, and
//! nothing is logged.

use harw_protocol::Cursor;
use harw_protocol::session_wire::{
    AgentSelectParams, CommandEffect, CommandRunResult, CreateInParams, CreateParams, SubmitParams,
    SubmitResult, features,
};
use harw_types::SessionId;

use crate::manage::check_client_msg_id;
use crate::overview::check_agent_name;
use crate::{MobileCore, MobileError};

/// Like a typed message.
const MAX_JOB_BYTES: usize = 256 * 1024;

/// No `Debug`: it holds the text of the job.
#[derive(Clone, uniffi::Record)]
pub struct HandOffRequest {
    pub title: Option<String>,
    /// Project of the server the chat is created in.
    pub project_key: Option<String>,
    /// A name from `OverviewAgents.startable`; `None` = the server's default.
    pub agent: Option<String>,
    pub text: String,
    pub client_msg_id: String,
}

/// How far a hand-over came.
#[derive(Clone, Copy, Debug, PartialEq, Eq, uniffi::Enum)]
pub enum HandOffStage {
    /// The server accepted the job.
    Submitted,
    /// The chat exists, but the job was not sent or was refused.
    CreatedNotSubmitted,
    /// A request was sent and its outcome is unknown: the chat may exist or
    /// the job may run. Never repeat it without looking.
    Uncertain,
    /// Nothing was created.
    NotStarted,
}

#[derive(Clone, Debug, PartialEq, Eq, uniffi::Record)]
pub struct HandOffReceipt {
    /// The new chat, once its creation is confirmed.
    pub session_id: Option<String>,
    pub stage: HandOffStage,
    /// Why it was refused, if a reason was given.
    pub detail: Option<String>,
}

#[uniffi::export]
impl MobileCore {
    /// Creates a chat on the server behind `expected_link`, selects its agent
    /// and submits the job once. Every call creates a new chat. It blocks
    /// until the last step has answered.
    pub fn hand_off_job_on_link(
        &self,
        request: HandOffRequest,
        expected_link: String,
    ) -> HandOffReceipt {
        let request = normalised(request);
        let mut needed = Vec::new();
        if request.project_key.is_some() {
            needed.push(features::PROJECTS);
        }
        if request.agent.is_some() {
            needed.push(features::AGENT_SELECT_V1);
        }
        let steps = LinkSteps {
            core: self,
            link: &expected_link,
            needed,
        };
        hand_off(&steps, request)
    }
}

/// Outcome of one step and whether its request was started. Only a started
/// request can have an unknown outcome.
type Step<T> = (Result<T, MobileError>, bool);

trait Steps {
    fn create(&self, project_key: Option<String>, title: Option<String>) -> Step<SessionId>;
    fn select(&self, params: AgentSelectParams) -> Step<CommandRunResult>;
    fn submit(&self, params: SubmitParams) -> Step<SubmitResult>;
}

/// Every step checks the visit, the rights and all `needed` features again.
struct LinkSteps<'a> {
    core: &'a MobileCore,
    link: &'a str,
    needed: Vec<&'static str>,
}

impl Steps for LinkSteps<'_> {
    fn create(&self, project_key: Option<String>, title: Option<String>) -> Step<SessionId> {
        let (created, started) = match project_key {
            Some(project_key) => {
                let params = CreateInParams { project_key, title };
                self.core
                    .hand_off_step(self.link, &self.needed, move |port| port.create_in(params))
            }
            None => {
                let params = CreateParams {
                    workspace: None,
                    title,
                    fork_from: None,
                };
                self.core
                    .hand_off_step(self.link, &self.needed, move |port| port.create(params))
            }
        };
        (created.map(|summary| summary.session_id), started)
    }

    fn select(&self, params: AgentSelectParams) -> Step<CommandRunResult> {
        self.core
            .hand_off_step(self.link, &self.needed, move |port| {
                port.agents_select(params)
            })
    }

    fn submit(&self, params: SubmitParams) -> Step<SubmitResult> {
        self.core
            .hand_off_step(self.link, &self.needed, move |port| port.submit(params))
    }
}

/// A blank title is no title, an empty project key is no project.
fn normalised(mut request: HandOffRequest) -> HandOffRequest {
    request.title = request.title.filter(|title| !title.trim().is_empty());
    request.project_key = request.project_key.filter(|key| !key.is_empty());
    request
}

fn check(request: &HandOffRequest) -> Result<(), MobileError> {
    check_client_msg_id(&request.client_msg_id)?;
    if let Some(agent) = request.agent.as_deref() {
        check_agent_name(agent)?;
    }
    if request.text.trim().is_empty() || request.text.len() > MAX_JOB_BYTES {
        return Err(MobileError::Denied {
            detail: "The job must contain text and fit within 256 KiB".to_owned(),
        });
    }
    Ok(())
}

fn hand_off(steps: &impl Steps, request: HandOffRequest) -> HandOffReceipt {
    if let Err(error) = check(&request) {
        return receipt(None, HandOffStage::NotStarted, reason(error));
    }
    let HandOffRequest {
        title,
        project_key,
        agent,
        text,
        client_msg_id,
    } = request;

    let session_id = match steps.create(project_key, title) {
        (Ok(session_id), _) => session_id,
        (Err(error), started) => {
            let stage = if started && !is_refusal(&error) {
                HandOffStage::Uncertain
            } else {
                HandOffStage::NotStarted
            };
            return receipt(None, stage, reason(error));
        }
    };

    if agent.is_some() {
        let (selected, _) = steps.select(AgentSelectParams {
            session_id: session_id.clone(),
            agent,
            client_msg_id: client_msg_id.clone(),
        });
        let failure = match selected {
            Ok(result)
                if result.ok
                    && matches!(
                        result.effect,
                        CommandEffect::Applied | CommandEffect::Staged
                    ) =>
            {
                None
            }
            Ok(result) => Some(Some(result.text).filter(|text| !text.is_empty())),
            Err(error) => Some(reason(error)),
        };
        // Never run the job with another agent than the chosen one.
        if let Some(detail) = failure {
            return receipt(Some(session_id), HandOffStage::CreatedNotSubmitted, detail);
        }
    }

    let submitted = steps.submit(SubmitParams {
        session_id: session_id.clone(),
        text,
        expect_head: Cursor::start(0),
        client_msg_id,
        force: false,
        images: Vec::new(),
        files: Vec::new(),
        rewind_before: None,
    });
    let (stage, detail) = match submitted {
        (Ok(SubmitResult::Accepted { .. }), _) => (HandOffStage::Submitted, None),
        (Ok(SubmitResult::Stale { .. } | SubmitResult::QueueFull), _) => {
            (HandOffStage::CreatedNotSubmitted, None)
        }
        (Ok(SubmitResult::Denied { reason }), _) => {
            (HandOffStage::CreatedNotSubmitted, Some(reason))
        }
        (Err(error), started) => {
            let stage = if started && !is_refusal(&error) {
                HandOffStage::Uncertain
            } else {
                HandOffStage::CreatedNotSubmitted
            };
            (stage, reason(error))
        }
    };
    receipt(Some(session_id), stage, detail)
}

fn receipt(
    session_id: Option<SessionId>,
    stage: HandOffStage,
    detail: Option<String>,
) -> HandOffReceipt {
    HandOffReceipt {
        session_id: session_id.map(|id| id.to_string()),
        stage,
        detail,
    }
}

/// The host answered and did nothing.
fn is_refusal(error: &MobileError) -> bool {
    matches!(error, MobileError::Denied { .. } | MobileError::Busy { .. })
}

/// The text of a refusal; a lost connection has none to show.
fn reason(error: MobileError) -> Option<String> {
    match error {
        MobileError::Denied { detail }
        | MobileError::Busy { detail }
        | MobileError::Session { detail } => Some(detail),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    const CHAT: &str = "sess-new";

    /// Answers each step once and records what was asked.
    struct Fake {
        create: RefCell<Option<Step<SessionId>>>,
        select: RefCell<Option<Step<CommandRunResult>>>,
        submit: RefCell<Option<Step<SubmitResult>>>,
        created: RefCell<Vec<(Option<String>, Option<String>)>>,
        selected: RefCell<Vec<AgentSelectParams>>,
        submitted: RefCell<Vec<SubmitParams>>,
    }

    /// A step the test did not expect.
    fn unexpected<T>() -> Step<T> {
        (Err(MobileError::Disconnected), false)
    }

    impl Steps for Fake {
        fn create(&self, project_key: Option<String>, title: Option<String>) -> Step<SessionId> {
            self.created.borrow_mut().push((project_key, title));
            self.create.take().unwrap_or_else(unexpected)
        }

        fn select(&self, params: AgentSelectParams) -> Step<CommandRunResult> {
            self.selected.borrow_mut().push(params);
            self.select.take().unwrap_or_else(unexpected)
        }

        fn submit(&self, params: SubmitParams) -> Step<SubmitResult> {
            self.submitted.borrow_mut().push(params);
            self.submit.take().unwrap_or_else(unexpected)
        }
    }

    impl Fake {
        /// A server that does everything it is asked.
        fn willing() -> Self {
            Self {
                create: RefCell::new(Some((Ok(SessionId::from_str(CHAT)), true))),
                select: RefCell::new(Some((Ok(answer(true, CommandEffect::Staged)), true))),
                submit: RefCell::new(Some((Ok(SubmitResult::Accepted { position: 0 }), true))),
                created: RefCell::default(),
                selected: RefCell::default(),
                submitted: RefCell::default(),
            }
        }

        fn creating(step: Step<SessionId>) -> Self {
            Self {
                create: RefCell::new(Some(step)),
                ..Self::willing()
            }
        }

        fn selecting(step: Step<CommandRunResult>) -> Self {
            Self {
                select: RefCell::new(Some(step)),
                ..Self::willing()
            }
        }

        fn submitting(step: Step<SubmitResult>) -> Self {
            Self {
                submit: RefCell::new(Some(step)),
                ..Self::willing()
            }
        }

        /// Number of create, select and submit calls.
        fn calls(&self) -> (usize, usize, usize) {
            (
                self.created.borrow().len(),
                self.selected.borrow().len(),
                self.submitted.borrow().len(),
            )
        }
    }

    fn answer(ok: bool, effect: CommandEffect) -> CommandRunResult {
        CommandRunResult {
            ok,
            text: "host text".into(),
            data: None,
            effect,
            reason_code: None,
            stepup: None,
        }
    }

    fn denied() -> MobileError {
        MobileError::Denied {
            detail: "no".into(),
        }
    }

    fn lost() -> MobileError {
        MobileError::Transport {
            detail: "socket 7".into(),
        }
    }

    fn job(text: &str) -> HandOffRequest {
        HandOffRequest {
            title: Some("Title".into()),
            project_key: Some("project-1".into()),
            agent: Some("root-orchestrator".into()),
            text: text.into(),
            client_msg_id: "job-1".into(),
        }
    }

    fn outcome(session: Option<&str>, stage: HandOffStage, detail: Option<&str>) -> HandOffReceipt {
        HandOffReceipt {
            session_id: session.map(str::to_owned),
            stage,
            detail: detail.map(str::to_owned),
        }
    }

    #[test]
    fn a_job_is_created_selected_and_submitted_once_as_requested() {
        let fake = Fake::willing();
        assert_eq!(
            hand_off(&fake, job("Do it")),
            outcome(Some(CHAT), HandOffStage::Submitted, None)
        );
        let session_id = SessionId::from_str(CHAT);
        assert_eq!(
            *fake.created.borrow(),
            [(Some("project-1".to_owned()), Some("Title".to_owned()))]
        );
        assert_eq!(
            *fake.selected.borrow(),
            [AgentSelectParams {
                session_id: session_id.clone(),
                agent: Some("root-orchestrator".into()),
                client_msg_id: "job-1".into(),
            }]
        );
        assert_eq!(
            *fake.submitted.borrow(),
            [SubmitParams {
                session_id,
                text: "Do it".into(),
                expect_head: Cursor::start(0),
                client_msg_id: "job-1".into(),
                force: false,
                images: Vec::new(),
                files: Vec::new(),
                rewind_before: None,
            }]
        );
    }

    #[test]
    fn blank_choices_are_none_and_the_default_agent_needs_no_selection() {
        let request = normalised(HandOffRequest {
            title: Some("  ".into()),
            project_key: Some(String::new()),
            agent: None,
            ..job("Do it")
        });
        let fake = Fake::willing();
        assert_eq!(hand_off(&fake, request).stage, HandOffStage::Submitted);
        assert_eq!(*fake.created.borrow(), [(None::<String>, None::<String>)]);
        assert_eq!(fake.calls(), (1, 0, 1));
    }

    #[test]
    fn an_invalid_job_creates_nothing() {
        let requests = [
            job(" \n"),
            job(&"x".repeat(MAX_JOB_BYTES + 1)),
            HandOffRequest {
                agent: Some(String::new()),
                ..job("Do it")
            },
            HandOffRequest {
                client_msg_id: String::new(),
                ..job("Do it")
            },
        ];
        for request in requests {
            let fake = Fake::willing();
            let receipt = hand_off(&fake, request);
            assert_eq!(receipt.stage, HandOffStage::NotStarted);
            assert!(receipt.session_id.is_none() && receipt.detail.is_some());
            assert_eq!(fake.calls(), (0, 0, 0));
        }
    }

    #[test]
    fn only_a_started_create_without_an_answer_is_uncertain() {
        for (step, stage, detail) in [
            ((Err(denied()), true), HandOffStage::NotStarted, Some("no")),
            (
                (Err(MobileError::Disconnected), false),
                HandOffStage::NotStarted,
                None,
            ),
            (
                (Err(MobileError::Disconnected), true),
                HandOffStage::Uncertain,
                None,
            ),
            ((Err(lost()), true), HandOffStage::Uncertain, None),
        ] {
            let fake = Fake::creating(step);
            assert_eq!(hand_off(&fake, job("Do it")), outcome(None, stage, detail));
            assert_eq!(fake.calls(), (1, 0, 0));
        }
    }

    #[test]
    fn a_failed_selection_never_submits() {
        for (step, detail) in [
            (
                (Ok(answer(false, CommandEffect::Refused)), true),
                Some("host text"),
            ),
            (
                (Ok(answer(true, CommandEffect::StepupRequired)), true),
                Some("host text"),
            ),
            ((Err(denied()), true), Some("no")),
            ((Err(lost()), true), None),
            // The link changed after the chat was created.
            ((Err(MobileError::Disconnected), false), None),
        ] {
            let fake = Fake::selecting(step);
            assert_eq!(
                hand_off(&fake, job("Do it")),
                outcome(Some(CHAT), HandOffStage::CreatedNotSubmitted, detail)
            );
            assert_eq!(fake.calls(), (1, 1, 0));
        }
    }

    #[test]
    fn a_submit_is_never_repeated_and_an_unknown_outcome_stays_unknown() {
        let open = HandOffStage::CreatedNotSubmitted;
        for (step, stage, detail) in [
            (
                (
                    Ok(SubmitResult::Stale {
                        head: Cursor::start(1),
                    }),
                    true,
                ),
                open,
                None,
            ),
            ((Ok(SubmitResult::QueueFull), true), open, None),
            (
                (
                    Ok(SubmitResult::Denied {
                        reason: "closed".into(),
                    }),
                    true,
                ),
                open,
                Some("closed"),
            ),
            ((Err(denied()), true), open, Some("no")),
            // The link changed before the job was sent.
            ((Err(MobileError::Disconnected), false), open, None),
            (
                (Err(MobileError::Disconnected), true),
                HandOffStage::Uncertain,
                None,
            ),
            ((Err(lost()), true), HandOffStage::Uncertain, None),
        ] {
            let fake = Fake::submitting(step);
            assert_eq!(
                hand_off(&fake, job("Do it")),
                outcome(Some(CHAT), stage, detail)
            );
            assert_eq!(fake.calls(), (1, 1, 1));
        }
    }
}
