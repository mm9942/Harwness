//! Admit, stop, pause, resume or steer one job of the selected assistant. Each
//! right is granted separately and off by default. No tool, workspace path,
//! budget, approval or replay of an uncertain effect can enter this channel.

use std::num::NonZeroU64;

use harw_types::{ContentDigest, ItemId};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    notices::{body, label, reviewable, token},
    opaque_token,
    submit_wire::{valid_item, valid_request_id},
    work_list::{AssistantWorkFilter, AssistantWorkKind, AssistantWorkState, work_handle},
    workbench::id_valid,
};

pub const ASSISTANT_WORK_INSTRUCTION_BYTES: usize = 4096;
const MAX_THREAD_BYTES: usize = 96;
/// Workspaces the host may offer for new work.
const MAX_WORKSPACES: usize = 4;

/// Rights of this device, reported only here and never in the v1 permission
/// reply.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkRights {
    pub admit: bool,
    pub cancel: bool,
    /// Also permits to pause and resume.
    pub steer: bool,
}

impl AssistantWorkRights {
    #[must_use]
    pub const fn permits(self, operation: AssistantWorkOperation) -> bool {
        match operation {
            AssistantWorkOperation::Admit => self.admit,
            AssistantWorkOperation::Cancel => self.cancel,
            AssistantWorkOperation::Steer
            | AssistantWorkOperation::Pause
            | AssistantWorkOperation::Resume => self.steer,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkOperation {
    Admit,
    Cancel,
    Steer,
    Pause,
    Resume,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkChange {
    Admit {
        /// The owner's message that asked for this work.
        source: ItemId,
        source_digest: ContentDigest,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        thread: Option<String>,
        objective: String,
        /// A name issued by the host, never a path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    Cancel {
        work: String,
        expected: u64,
        /// Zero means the job was never claimed.
        lease_epoch: u64,
    },
    /// One instruction at the next safe point. It adds no authority.
    Steer {
        work: String,
        expected: u64,
        lease_epoch: u64,
        text: String,
    },
    /// Hold the job at its next safe point. Its time budget keeps running.
    Pause {
        work: String,
        expected: u64,
        lease_epoch: u64,
    },
    /// Continue a job that the owner paused. It never answers a question of
    /// the job.
    Resume {
        work: String,
        expected: u64,
        lease_epoch: u64,
    },
}

impl AssistantWorkChange {
    #[must_use]
    pub fn operation(&self) -> AssistantWorkOperation {
        match self {
            Self::Admit { .. } => AssistantWorkOperation::Admit,
            Self::Cancel { .. } => AssistantWorkOperation::Cancel,
            Self::Steer { .. } => AssistantWorkOperation::Steer,
            Self::Pause { .. } => AssistantWorkOperation::Pause,
            Self::Resume { .. } => AssistantWorkOperation::Resume,
        }
    }

    /// The existing job of every change except an admission.
    fn work(&self) -> Option<&str> {
        match self {
            Self::Admit { .. } => None,
            Self::Cancel { work, .. }
            | Self::Steer { work, .. }
            | Self::Pause { work, .. }
            | Self::Resume { work, .. } => Some(work),
        }
    }

    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        self.valid()
            .then_some(())
            .ok_or(UiaProtocolError::Capabilities)
    }

    fn valid(&self) -> bool {
        match self {
            Self::Admit {
                source,
                thread,
                objective,
                workspace,
                ..
            } => {
                valid_item(source)
                    && thread
                        .as_deref()
                        .is_none_or(|id| id.len() <= MAX_THREAD_BYTES && opaque_token(id))
                    && body(objective, ASSISTANT_WORK_INSTRUCTION_BYTES)
                    && workspace.as_deref().is_none_or(id_valid)
            }
            Self::Cancel { work, expected, .. }
            | Self::Pause { work, expected, .. }
            | Self::Resume { work, expected, .. } => work_handle(work) && *expected < u64::MAX,
            Self::Steer {
                work,
                expected,
                text,
                ..
            } => {
                work_handle(work)
                    && *expected < u64::MAX
                    && body(text, ASSISTANT_WORK_INSTRUCTION_BYTES)
            }
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkControlTarget {
    pub work: String,
    pub kind: AssistantWorkKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub state: AssistantWorkState,
    /// Zero is the real revision of a fresh job.
    pub revision: u64,
    pub lease_epoch: u64,
    pub can_cancel: bool,
    pub can_steer: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_pause: bool,
    /// Only for a pause of the owner, never for a question of the job.
    #[serde(default, skip_serializing_if = "is_false")]
    pub can_resume: bool,
}

fn is_false(value: &bool) -> bool {
    !*value
}

impl AssistantWorkControlTarget {
    fn valid(&self, rights: AssistantWorkRights) -> bool {
        let open = self.state.filter() != AssistantWorkFilter::Finished;
        work_handle(&self.work)
            && self.title.as_deref().is_none_or(label)
            && (!self.can_cancel || (rights.cancel && open))
            && (!(self.can_steer || self.can_pause || self.can_resume) || (rights.steer && open))
    }

    /// Whether this is still the attempt that the change names. A heartbeat
    /// raises the revision inside one attempt, so only the lease epoch must be
    /// equal. An older revision than the displayed one is never accepted.
    fn matches(&self, change: &AssistantWorkChange) -> bool {
        let (possible, work, expected, lease_epoch) = match change {
            AssistantWorkChange::Admit { .. } => return false,
            AssistantWorkChange::Cancel {
                work,
                expected,
                lease_epoch,
            } => (self.can_cancel, work, expected, lease_epoch),
            AssistantWorkChange::Steer {
                work,
                expected,
                lease_epoch,
                ..
            } => (self.can_steer, work, expected, lease_epoch),
            AssistantWorkChange::Pause {
                work,
                expected,
                lease_epoch,
            } => (self.can_pause, work, expected, lease_epoch),
            AssistantWorkChange::Resume {
                work,
                expected,
                lease_epoch,
            } => (self.can_resume, work, expected, lease_epoch),
        };
        possible
            && self.work == *work
            && self.revision >= *expected
            && self.lease_epoch == *lease_epoch
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkControlAction {
    /// Without a work handle this reads only the rights.
    Inspect {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        work: Option<String>,
    },
    Preview {
        change: AssistantWorkChange,
    },
    /// The same request ID always yields the same receipt and acts once.
    Apply {
        request_id: String,
        change: AssistantWorkChange,
        review: String,
        review_until: Timestamp,
    },
    /// Read the receipt after a lost reply. The change is never sent again.
    Receipt {
        request_id: String,
    },
}

impl AssistantWorkControlAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkControlRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub action: AssistantWorkControlAction,
}

impl AssistantWorkControlRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantWorkControlAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let valid = match &self.action {
            Inspect { work } => work.as_deref().is_none_or(work_handle),
            Preview { change } => change.valid(),
            Apply {
                request_id,
                change,
                review,
                ..
            } => valid_request_id(request_id) && change.valid() && token(review),
            Receipt { request_id } => valid_request_id(request_id),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWorkOutcome {
    Admitted,
    /// Accepted, but not proof of a stop. The client follows the job and
    /// never repeats the request.
    Requested,
    /// Handed to the next step of the job, not proof that it was followed.
    Delivered,
    Cancelled,
    Paused,
    Resumed,
    AlreadyTerminal,
    /// The effect is unknown and must not be repeated.
    Unconfirmed,
}

/// The durable record that the host wrote before acting.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkReceipt {
    pub request_id: String,
    pub operation: AssistantWorkOperation,
    pub work: String,
    pub outcome: AssistantWorkOutcome,
    /// None means the resulting job revision is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u64>,
    pub recorded_at: Timestamp,
    /// An earlier request with this ID created the receipt.
    pub replay: bool,
}

impl AssistantWorkReceipt {
    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantWorkOperation::{Admit, Cancel, Pause, Resume, Steer};
        use AssistantWorkOutcome::*;
        valid_request_id(&self.request_id)
            && work_handle(&self.work)
            && self.recorded_at <= checked_at
            && matches!(
                (self.operation, self.outcome),
                (Admit, Admitted | Unconfirmed)
                    | (
                        Cancel,
                        Requested | Cancelled | AlreadyTerminal | Unconfirmed
                    )
                    | (Steer, Requested | Delivered | AlreadyTerminal | Unconfirmed)
                    | (Pause, Requested | Paused | AlreadyTerminal | Unconfirmed)
                    | (Resume, Requested | Resumed | AlreadyTerminal | Unconfirmed)
            )
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWorkControlResult {
    View {
        /// Present for exactly an inspection that named a job.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Box<AssistantWorkControlTarget>>,
        /// Names of the workspaces for new work. The host issues them, and
        /// only an inspection without a job and with the right to admit
        /// returns them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        workspaces: Vec<String>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        target: Option<Box<AssistantWorkControlTarget>>,
        /// Display name of the workspace of admitted work, never a path.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        workspace: Option<String>,
    },
    Receipt {
        receipt: Box<AssistantWorkReceipt>,
    },
    /// The host writes the receipt before acting, so nothing was done.
    NoReceipt,
    /// The job is no longer the displayed one. Nothing was changed.
    Conflict,
    Protected,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWorkControlReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub rights: AssistantWorkRights,
    pub result: AssistantWorkControlResult,
}

impl AssistantWorkControlReply {
    pub fn validate_for(
        &self,
        request: &AssistantWorkControlRequest,
    ) -> Result<(), UiaProtocolError> {
        use AssistantWorkControlAction as A;
        use AssistantWorkControlResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let current = |until| reviewable(until, self.checked_at, self.expires_at);
        let valid = match (&request.action, &self.result) {
            (A::Inspect { work }, R::View { target, workspaces }) => match (work, target) {
                (None, None) => {
                    workspaces.is_empty()
                        || (self.rights.admit && workspaces_valid(workspaces.as_slice()))
                }
                (Some(work), Some(target)) => {
                    workspaces.is_empty() && target.work == *work && target.valid(self.rights)
                }
                _ => false,
            },
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                    target,
                    workspace,
                },
            ) => {
                self.rights.permits(change.operation())
                    && token(review)
                    && current(*review_until)
                    && match (change, target) {
                        (
                            AssistantWorkChange::Admit {
                                workspace: named, ..
                            },
                            None,
                        ) => match workspace.as_deref() {
                            Some(shown) => label(shown),
                            None => named.is_none(),
                        },
                        (
                            AssistantWorkChange::Cancel { .. }
                            | AssistantWorkChange::Steer { .. }
                            | AssistantWorkChange::Pause { .. }
                            | AssistantWorkChange::Resume { .. },
                            Some(target),
                        ) => {
                            workspace.is_none()
                                && target.valid(self.rights)
                                && target.matches(change)
                        }
                        _ => false,
                    }
            }
            (
                A::Apply {
                    request_id,
                    change,
                    review_until,
                    ..
                },
                R::Receipt { receipt },
            ) => {
                // An earlier act keeps its receipt after the review ended.
                self.rights.permits(change.operation())
                    && (receipt.replay || current(*review_until))
                    && receipt.valid(self.checked_at)
                    && receipt.request_id == *request_id
                    && receipt.operation == change.operation()
                    && change.work().is_none_or(|work| receipt.work == work)
            }
            (A::Receipt { request_id }, R::Receipt { receipt }) => {
                receipt.valid(self.checked_at) && receipt.request_id == *request_id
            }
            (A::Receipt { .. }, R::NoReceipt)
            | (A::Preview { .. } | A::Apply { .. }, R::Conflict)
            | (A::Inspect { .. } | A::Preview { .. } | A::Apply { .. }, R::Protected) => true,
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

fn workspaces_valid(names: &[String]) -> bool {
    names.len() <= MAX_WORKSPACES
        && names
            .iter()
            .enumerate()
            .all(|(index, name)| id_valid(name) && !names[..index].contains(name))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::notices::fixture::{TestResult, at, bindings, request, round, strict};
    use serde_json::{Value, json};

    fn select(action: AssistantWorkControlAction) -> TestResult<AssistantWorkControlRequest> {
        Ok(serde_json::from_value(request(None, &action))?)
    }

    fn admit() -> TestResult<AssistantWorkChange> {
        Ok(AssistantWorkChange::Admit {
            source: "personal-1".try_into()?,
            source_digest: ContentDigest::of(b"message"),
            thread: None,
            objective: "Compare the offers".into(),
            workspace: Some("notes".into()),
        })
    }

    fn cancel() -> AssistantWorkChange {
        AssistantWorkChange::Cancel {
            work: "job".into(),
            expected: 4,
            lease_epoch: 2,
        }
    }

    fn steer() -> AssistantWorkChange {
        AssistantWorkChange::Steer {
            work: "job".into(),
            expected: 4,
            lease_epoch: 2,
            text: "Leave out the travel costs".into(),
        }
    }

    fn pause() -> AssistantWorkChange {
        AssistantWorkChange::Pause {
            work: "job".into(),
            expected: 4,
            lease_epoch: 2,
        }
    }

    fn resume() -> AssistantWorkChange {
        AssistantWorkChange::Resume {
            work: "job".into(),
            expected: 4,
            lease_epoch: 2,
        }
    }

    fn view(
        target: Option<AssistantWorkControlTarget>,
        workspaces: &[&str],
    ) -> AssistantWorkControlResult {
        AssistantWorkControlResult::View {
            target: target.map(Box::new),
            workspaces: workspaces.iter().map(|name| (*name).to_owned()).collect(),
        }
    }

    fn apply(change: AssistantWorkChange) -> TestResult<AssistantWorkControlRequest> {
        select(AssistantWorkControlAction::Apply {
            request_id: "once".into(),
            change,
            review: "cd".repeat(32),
            review_until: at(150)?,
        })
    }

    fn target() -> AssistantWorkControlTarget {
        AssistantWorkControlTarget {
            work: "job".into(),
            kind: AssistantWorkKind::Job,
            title: Some("Compare offers".into()),
            state: AssistantWorkState::Running,
            revision: 4,
            lease_epoch: 2,
            can_cancel: true,
            can_steer: true,
            can_pause: false,
            can_resume: false,
        }
    }

    fn receipt(
        operation: AssistantWorkOperation,
        outcome: AssistantWorkOutcome,
    ) -> TestResult<AssistantWorkReceipt> {
        Ok(AssistantWorkReceipt {
            request_id: "once".into(),
            operation,
            work: "job".into(),
            outcome,
            revision: None,
            recorded_at: at(90)?,
            replay: false,
        })
    }

    fn reply(
        request: &AssistantWorkControlRequest,
        result: AssistantWorkControlResult,
    ) -> TestResult<AssistantWorkControlReply> {
        Ok(AssistantWorkControlReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            checked_at: at(100)?,
            expires_at: at(1000)?,
            rights: AssistantWorkRights {
                admit: true,
                cancel: true,
                steer: true,
            },
            result,
        })
    }

    #[test]
    fn a_review_is_bound_to_the_displayed_job_state() -> TestResult {
        let request = select(AssistantWorkControlAction::Preview { change: cancel() })?;
        let review = |target, seconds: i64| -> TestResult<AssistantWorkControlReply> {
            reply(
                &request,
                AssistantWorkControlResult::Review {
                    review: "cd".repeat(32),
                    review_until: at(100 + seconds)?,
                    target: Some(Box::new(target)),
                    workspace: None,
                },
            )
        };
        let answer = review(target(), 90)?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action", "/action/change"])?;
        strict(&answer, &["", "/rights", "/result", "/result/target"])?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantWorkControlReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;
        assert!(review(target(), 91)?.validate_for(&request).is_err());
        // A heartbeat raised the revision. It is still the same attempt.
        let mut beaten = target();
        beaten.revision = 5;
        review(beaten, 90)?.validate_for(&request)?;
        let mut wrong = target();
        wrong.revision = 3;
        assert!(review(wrong, 90)?.validate_for(&request).is_err());
        let mut wrong = target();
        wrong.lease_epoch = 3;
        assert!(review(wrong, 90)?.validate_for(&request).is_err());
        let mut wrong = target();
        wrong.work = "other".into();
        assert!(review(wrong, 90)?.validate_for(&request).is_err());
        let mut wrong = target();
        wrong.state = AssistantWorkState::Completed;
        assert!(review(wrong, 90)?.validate_for(&request).is_err());
        let mut denied = answer;
        denied.rights.cancel = false;
        assert!(denied.validate_for(&request).is_err());

        let request = select(AssistantWorkControlAction::Preview { change: admit()? })?;
        for (workspace, valid) in [(Some("Notes"), true), (None, false)] {
            let answer = reply(
                &request,
                AssistantWorkControlResult::Review {
                    review: "cd".repeat(32),
                    review_until: at(150)?,
                    target: None,
                    workspace: workspace.map(Into::into),
                },
            )?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn only_possible_outcomes_with_the_same_request_id_are_receipts() -> TestResult {
        use AssistantWorkOperation::{Admit, Cancel, Pause, Resume, Steer};
        use AssistantWorkOutcome::*;
        for (operation, change, allowed) in [
            (Admit, admit()?, vec![Admitted, Unconfirmed]),
            (
                Cancel,
                cancel(),
                vec![Requested, Cancelled, AlreadyTerminal, Unconfirmed],
            ),
            (
                Steer,
                steer(),
                vec![Requested, Delivered, AlreadyTerminal, Unconfirmed],
            ),
            (
                Pause,
                pause(),
                vec![Requested, Paused, AlreadyTerminal, Unconfirmed],
            ),
            (
                Resume,
                resume(),
                vec![Requested, Resumed, AlreadyTerminal, Unconfirmed],
            ),
        ] {
            let request = apply(change)?;
            assert!(request.action.writes());
            for outcome in [
                Admitted,
                Requested,
                Delivered,
                Cancelled,
                Paused,
                Resumed,
                AlreadyTerminal,
                Unconfirmed,
            ] {
                let result = AssistantWorkControlResult::Receipt {
                    receipt: Box::new(receipt(operation, outcome)?),
                };
                let answer = reply(&request, result)?;
                assert_eq!(
                    answer.validate_for(&request).is_ok(),
                    allowed.contains(&outcome),
                    "{operation:?} {outcome:?}"
                );
            }
        }

        let applied = apply(cancel())?;
        let read = select(AssistantWorkControlAction::Receipt {
            request_id: "once".into(),
        })?;
        for request in [&applied, &read] {
            let mut foreign = receipt(Cancel, Requested)?;
            foreign.request_id = "twice".into();
            let result = AssistantWorkControlResult::Receipt {
                receipt: Box::new(foreign),
            };
            assert!(reply(request, result)?.validate_for(request).is_err());
        }
        let mut other = receipt(Cancel, Requested)?;
        other.work = "other".into();
        let result = AssistantWorkControlResult::Receipt {
            receipt: Box::new(other),
        };
        assert!(reply(&applied, result)?.validate_for(&applied).is_err());
        reply(&read, AssistantWorkControlResult::NoReceipt)?.validate_for(&read)?;
        assert!(
            reply(&applied, AssistantWorkControlResult::NoReceipt)?
                .validate_for(&applied)
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn only_a_replayed_receipt_outlives_its_review() -> TestResult {
        let mut request = apply(cancel())?;
        if let AssistantWorkControlAction::Apply { review_until, .. } = &mut request.action {
            *review_until = at(99)?;
        }
        for replay in [false, true] {
            let mut stored = receipt(
                AssistantWorkOperation::Cancel,
                AssistantWorkOutcome::Requested,
            )?;
            stored.replay = replay;
            let result = AssistantWorkControlResult::Receipt {
                receipt: Box::new(stored),
            };
            let answer = reply(&request, result)?;
            assert_eq!(answer.validate_for(&request).is_ok(), replay);
        }
        Ok(())
    }

    #[test]
    fn steering_adds_no_authority() -> TestResult {
        let request = apply(steer())?;
        request.validate()?;
        for (field, value) in [
            ("tools", json!(["shell"])),
            ("budget", json!(5)),
            ("workspace", json!("other")),
            ("approval", json!(true)),
        ] {
            let mut injected = json!(request);
            injected["action"]["change"][field] = value;
            assert!(serde_json::from_value::<AssistantWorkControlRequest>(injected).is_err());
        }
        let mut path = admit()?;
        if let AssistantWorkChange::Admit { workspace, .. } = &mut path {
            *workspace = Some("/srv/notes".into());
        }
        assert!(apply(path)?.validate().is_err());
        Ok(())
    }

    #[test]
    fn rights_can_be_read_without_naming_a_job() -> TestResult {
        let request = select(AssistantWorkControlAction::Inspect { work: None })?;
        reply(&request, view(None, &[]))?.validate_for(&request)?;
        let named = select(AssistantWorkControlAction::Inspect {
            work: Some("job".into()),
        })?;
        for (result, valid) in [
            (view(None, &[]), false),
            (view(Some(target()), &[]), true),
            (view(Some(target()), &["notes"]), false),
            (AssistantWorkControlResult::Protected, true),
            (AssistantWorkControlResult::Conflict, false),
        ] {
            let answer = reply(&named, result)?;
            assert_eq!(answer.validate_for(&named).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn pause_and_resume_need_the_steer_right_and_their_own_flag() -> TestResult {
        for change in [pause(), resume()] {
            let paused = matches!(change, AssistantWorkChange::Pause { .. });
            let request = select(AssistantWorkControlAction::Preview { change })?;
            round(&request)?;
            strict(&request, &["", "/action", "/action/change"])?;
            let review = |can_pause, can_resume| {
                reply(
                    &request,
                    AssistantWorkControlResult::Review {
                        review: "cd".repeat(32),
                        review_until: at(150)?,
                        target: Some(Box::new(AssistantWorkControlTarget {
                            can_pause,
                            can_resume,
                            ..target()
                        })),
                        workspace: None,
                    },
                )
            };
            let answer = review(paused, !paused)?;
            round(&answer)?;
            strict(&answer, &["/result", "/result/target"])?;
            answer.validate_for(&request)?;
            assert!(review(!paused, paused)?.validate_for(&request).is_err());
            let mut denied = answer;
            denied.rights.steer = false;
            assert!(denied.validate_for(&request).is_err());
        }
        Ok(())
    }

    #[test]
    fn workspace_names_belong_to_an_inspection_with_the_right_to_admit() -> TestResult {
        let request = select(AssistantWorkControlAction::Inspect { work: None })?;
        for (names, valid) in [
            (&["notes", "offers"][..], true),
            (&["notes", "notes"], false),
            (&["/srv/notes"], false),
            (&["a", "b", "c", "d"], true),
            (&["a", "b", "c", "d", "e"], false),
        ] {
            let answer = reply(&request, view(None, names))?;
            round(&answer)?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid, "{names:?}");
        }
        let mut denied = reply(&request, view(None, &["notes"]))?;
        strict(&denied, &["/result"])?;
        denied.rights.admit = false;
        assert!(denied.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn a_target_without_the_newer_flags_keeps_its_wire_form() -> TestResult {
        let old = json!({
            "work": "job", "kind": "job", "title": "Compare offers", "state": "running",
            "revision": 4, "lease_epoch": 2, "can_cancel": true, "can_steer": true,
        });
        assert!(serde_json::from_value::<AssistantWorkControlTarget>(old.clone())? == target());
        assert_eq!(serde_json::to_value(target())?, old);
        assert_eq!(
            serde_json::to_value(view(None, &[]))?,
            json!({"kind": "view"})
        );
        Ok(())
    }
}
