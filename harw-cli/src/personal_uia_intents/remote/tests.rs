//! The desk on a real store with fake target features. The host tests cover
//! admission and carrier.

use std::{cell::Cell, fs, path::PathBuf};

use harw_protocol::uia::{
    AssistantAutomationAccess, AssistantAutomationAction, AssistantAutomationReply,
    AssistantAutomationResult, AssistantIntentSource, AssistantIntentState as State,
    AssistantIntentTarget, AssistantIntentTargetKind, AssistantLearningControlAction,
    AssistantLearningControlReply, AssistantLearningControlResult, AssistantMemoryAction,
    AssistantMemoryReply, AssistantNotebook2Action, AssistantNotebook2Reply,
    AssistantNotebook2Result, AssistantPersonaEditorAction, AssistantPersonaEditorReply,
    AssistantSchedulingAction, AssistantSchedulingReply, AssistantWatchesAction,
    AssistantWatchesReply, AssistantWorkControlAction, AssistantWorkControlReply,
    AssistantWorkControlResult, AssistantWorkControlTarget, AssistantWorkKind,
    AssistantWorkOperation, AssistantWorkOutcome, AssistantWorkReceipt, AssistantWorkRights,
    AssistantWorkState, CoordinatorRef,
};
use harw_types::{DeviceId, ItemId, NodeId};

use super::{targets::Failure, *};
use crate::{
    personal_uia_intents::Draft,
    personal_uia_policy::tests::{EPOCH, TestResult, instance},
    personal_uia_provision::{STORE, open_private},
};

const KEY: [u8; 32] = [7; 32];
const WORK: &str = "job-1";

/// What the target features do. Only work, notes and reminders exist at first.
struct Fake {
    instance: AssistantInstanceRef,
    record: PersonalUiaRecord,
    now: Timestamp,
    title: Cell<&'static str>,
    /// The answer to a change of work gets lost.
    loses: Cell<bool>,
    /// The work feature can tell its receipt.
    tells: Cell<bool>,
    /// Learning exists and this device may change it.
    learns: Cell<bool>,
    changes: Cell<u32>,
    notes: Cell<u32>,
}

type Asked<T> = Result<T, Failure>;

impl Fake {
    fn soon(&self) -> Timestamp {
        self.now
            .checked_add(SignedDuration::from_secs(60))
            .unwrap_or(self.now)
    }

    fn later(&self) -> Timestamp {
        self.now
            .checked_add(SignedDuration::from_hours(24 * 90))
            .unwrap_or(self.now)
    }

    fn receipt(&self, request_id: String) -> AssistantWorkControlResult {
        AssistantWorkControlResult::Receipt {
            receipt: Box::new(AssistantWorkReceipt {
                request_id,
                operation: AssistantWorkOperation::Cancel,
                work: WORK.into(),
                outcome: AssistantWorkOutcome::Requested,
                revision: Some(5),
                recorded_at: self.now,
                replay: false,
            }),
        }
    }
}

impl Ports for Fake {
    fn persona(&self, _: AssistantPersonaEditorAction) -> Asked<AssistantPersonaEditorReply> {
        Err(Failure::Missing)
    }

    fn learning(
        &self,
        action: AssistantLearningControlAction,
    ) -> Asked<AssistantLearningControlReply> {
        // Only its state is asked. The desk itself keeps a message out.
        if !self.learns.get() || !matches!(action, AssistantLearningControlAction::Status { .. }) {
            return Err(Failure::Missing);
        }
        Ok(AssistantLearningControlReply {
            instance: self.instance.clone(),
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            grant_revision: NonZeroU64::MIN,
            generation: 1,
            persona_revision: 1,
            checked_at: self.now,
            expires_at: self.soon(),
            writable: true,
            result: AssistantLearningControlResult::Status {
                paused: false,
                fields: Vec::new(),
                slots: Vec::new(),
                preferences: Vec::new(),
                pending: 0,
                conversation: None,
            },
        })
    }

    fn memory(
        &self,
        _: Option<NonZeroU64>,
        _: AssistantMemoryAction,
    ) -> Asked<AssistantMemoryReply> {
        Err(Failure::Missing)
    }

    fn notebook(
        &self,
        _: Option<NonZeroU64>,
        action: AssistantNotebook2Action,
    ) -> Asked<AssistantNotebook2Reply> {
        let result = match action {
            AssistantNotebook2Action::Preview { .. } => AssistantNotebook2Result::Review {
                review: "ab".repeat(32),
                review_until: self.soon(),
                schedules: Vec::new(),
            },
            AssistantNotebook2Action::Apply { change, .. } => {
                self.notes.set(self.notes.get() + 1);
                AssistantNotebook2Result::Applied {
                    id: change.id,
                    revision: 1,
                    current_revision: 1,
                    receipt: ContentDigest::of(b"note"),
                    replay: false,
                    deleted: false,
                }
            }
            _ => AssistantNotebook2Result::Notes {
                rows: Vec::new(),
                next_offset: None,
            },
        };
        Ok(AssistantNotebook2Reply {
            instance: self.instance.clone(),
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            grant_revision: NonZeroU64::MIN,
            sharing_revision: NonZeroU64::MIN,
            checked_at: self.now,
            expires_at: self.later(),
            writable: true,
            result,
        })
    }

    /// Reminders are allowed, but this one is refused.
    fn automation(
        &self,
        _: Option<NonZeroU64>,
        action: AssistantAutomationAction,
    ) -> Asked<AssistantAutomationReply> {
        let result = match action {
            AssistantAutomationAction::Page { .. } => AssistantAutomationResult::Schedules {
                rows: Vec::new(),
                next_offset: None,
            },
            _ => AssistantAutomationResult::Protected { id: "one".into() },
        };
        Ok(AssistantAutomationReply {
            instance: self.instance.clone(),
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            grant_revision: NonZeroU64::MIN,
            sharing_revision: NonZeroU64::MIN,
            checked_at: self.now,
            expires_at: self.later(),
            access: AssistantAutomationAccess {
                reminders: true,
                research: false,
                save_results: false,
            },
            result,
        })
    }

    fn scheduling(
        &self,
        _: Option<NonZeroU64>,
        _: AssistantSchedulingAction,
    ) -> Asked<AssistantSchedulingReply> {
        Err(Failure::Missing)
    }

    fn work(&self, action: AssistantWorkControlAction) -> Asked<AssistantWorkControlReply> {
        let target = Some(Box::new(AssistantWorkControlTarget {
            work: WORK.into(),
            kind: AssistantWorkKind::Job,
            title: Some(self.title.get().to_owned()),
            state: AssistantWorkState::Running,
            revision: 4,
            lease_epoch: 1,
            can_cancel: true,
            can_steer: false,
            can_pause: false,
            can_resume: false,
        }));
        let result = match action {
            AssistantWorkControlAction::Inspect { work } => AssistantWorkControlResult::View {
                target: work.and(target),
                workspaces: Vec::new(),
            },
            AssistantWorkControlAction::Preview { .. } => AssistantWorkControlResult::Review {
                review: "cd".repeat(32),
                review_until: self.soon(),
                target,
                workspace: None,
            },
            AssistantWorkControlAction::Apply { request_id, .. } => {
                self.changes.set(self.changes.get() + 1);
                if self.loses.get() {
                    return Err(Failure::Host(HostError::Revoked));
                }
                self.receipt(request_id)
            }
            AssistantWorkControlAction::Receipt { request_id } => {
                if !self.tells.get() {
                    return Err(Failure::Host(HostError::Busy("held".into())));
                }
                self.receipt(request_id)
            }
        };
        Ok(AssistantWorkControlReply {
            instance: self.instance.clone(),
            definition: self.record.definition.clone(),
            config_revision: self.record.config_revision,
            grant_revision: NonZeroU64::MIN,
            checked_at: self.now,
            expires_at: self.soon(),
            rights: AssistantWorkRights {
                admit: false,
                cancel: true,
                steer: false,
            },
            result,
        })
    }

    fn watches(
        &self,
        _: Option<NonZeroU64>,
        _: AssistantWatchesAction,
    ) -> Asked<AssistantWatchesReply> {
        Err(Failure::Missing)
    }

    fn admits_work(&self) -> bool {
        true
    }
}

struct Fixture {
    _root: tempfile::TempDir,
    directory: File,
    path: PathBuf,
    fake: Fake,
    running: Running,
    now: Timestamp,
}

impl Fixture {
    fn new() -> TestResult<Self> {
        let (root, remote, record) = instance()?;
        let now = Timestamp::now();
        let path = remote.join(STORE);
        Ok(Self {
            directory: open_private(&path)?,
            path,
            _root: root,
            fake: Fake {
                instance: AssistantInstanceRef {
                    key: record.instance.clone(),
                    coordinator: CoordinatorRef {
                        epoch: EPOCH,
                        node: record.coordinator_node.clone(),
                        key_fingerprint: record.coordinator_key,
                    },
                },
                record,
                now,
                title: Cell::new("Garden"),
                loses: Cell::new(false),
                tells: Cell::new(false),
                learns: Cell::new(false),
                changes: Cell::new(0),
                notes: Cell::new(0),
            },
            running: Running::default(),
            now,
        })
    }

    fn key(&self) -> &AssistantInstanceKey {
        &self.fake.record.instance
    }

    fn desk(&self, name: &str, writable: bool) -> TestResult<Desk<'_>> {
        let scope = &self.key().scope;
        Ok(Desk {
            directory: &self.directory,
            instance: self.key(),
            ports: &self.fake,
            running: &self.running,
            device: device(&VerifiedUserMembership {
                user_id: scope.user_id.clone(),
                tenant: scope.tenant.clone(),
                device: DeviceId::try_from_str(name)?,
                node: NodeId::try_from_str("phone-node")?,
                key_fingerprint: [3; 32],
                issued_revision: 1,
            })?,
            binding: ContentDigest::of(name.as_bytes()),
            writable,
            key: &KEY,
            now: self.now,
            until: self
                .now
                .checked_add(SignedDuration::from_secs(ASSISTANT_REVIEW_SECS))?,
        })
    }

    /// Every answer must also pass the check that the host and client make.
    fn reply(&self, desk: &Desk<'_>, action: &Action) -> TestResult<Reply> {
        let (result, seen) = desk.run(action, &|| true)?;
        let record = &self.fake.record;
        let request = Request {
            instance: self.fake.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: NonZeroU64::MIN,
            action: action.clone(),
        };
        let reply = Reply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            revision: seen.revision,
            checked_at: desk.now,
            expires_at: desk.until,
            writable: desk.writable,
            result,
        };
        assert!(serde_json::to_vec(&reply)?.len() <= MAX_REPLY_BYTES);
        reply.validate_for(&request).map_err(|_| "invalid reply")?;
        // The reply describes the stored rows.
        assert!(seen.holds(&desk.journal()?));
        Ok(reply)
    }

    fn run(&self, action: &Action) -> TestResult<Outcome> {
        Ok(self.reply(&self.desk("phone", true)?, action)?.result)
    }

    fn journal(&self) -> TestResult<Journal> {
        Ok(storage::read(&self.directory, self.key())?)
    }

    fn change(&self, change: impl FnOnce(&mut Journal) -> TestResult) -> TestResult {
        let writer = Writer::begin(&self.directory, self.key())?;
        let mut journal = writer.read()?;
        change(&mut journal)?;
        Ok(writer.save(&journal, || true)?)
    }

    /// Stores a shown proposal and returns its ID.
    fn proposed(&self, body: Body, created: Timestamp) -> TestResult<String> {
        self.show(Row::new(
            self.key(),
            &ItemId::new(),
            ContentDigest::of(b"message"),
            Draft {
                body,
                question: None,
                candidates: Vec::new(),
            },
            None,
            created,
        )?)
    }

    /// Asks to keep one message out of learning.
    fn kept_out(&self) -> TestResult<String> {
        let draft = Draft {
            body: Body::LearningWish {
                wish: Wish::DoNotGeneralize {},
            },
            question: None,
            candidates: Vec::new(),
        };
        let digest = ContentDigest::of(b"message");
        let row = Row::new(self.key(), &ItemId::new(), digest, draft, None, self.now)?;
        self.show(row.within(self.key(), None, Some(&ItemId::new()))?)
    }

    fn show(&self, mut row: Row) -> TestResult<String> {
        let id = row.id.clone();
        self.change(|journal| {
            journal.add(row.clone());
            row.head = Some(ItemId::new());
            row.phase = Phase::Pending;
            Ok(journal.put(row)?)
        })?;
        Ok(id)
    }

    fn cancel(&self) -> TestResult<String> {
        self.proposed(cancel(), self.now)
    }

    fn reviewed(&self, id: &str, decision: Decision, request: &str) -> TestResult<Action> {
        let expected = self.journal()?.row(id).ok_or("no row")?.revision;
        let preview = Action::Preview {
            id: id.to_owned(),
            expected,
            decision,
        };
        let Outcome::Review {
            review,
            review_until,
            ..
        } = self.run(&preview)?
        else {
            return Err("expected a review".into());
        };
        Ok(Action::Apply {
            id: id.to_owned(),
            expected,
            decision,
            review,
            review_until,
            request_id: request.to_owned(),
        })
    }

    fn applied(&self, action: &Action) -> TestResult<(State, bool)> {
        match self.run(action)? {
            Outcome::Applied { row, replayed } => Ok((row.state, replayed)),
            _ => Err("expected a stored decision".into()),
        }
    }

    fn status(&self, request: &str) -> TestResult<Option<State>> {
        match self.run(&Action::Status {
            request_id: request.to_owned(),
        })? {
            Outcome::Outcome { row } => Ok(row.map(|row| row.state)),
            _ => Err("expected an outcome".into()),
        }
    }

    fn list(&self, include_closed: bool) -> TestResult<Vec<AssistantIntentRow>> {
        match self.run(&page(include_closed, 0, None))? {
            Outcome::Proposals { rows, .. } => Ok(rows),
            _ => Err("expected the list".into()),
        }
    }
}

fn cancel() -> Body {
    Body::Cancel {
        target: Some(AssistantIntentTarget {
            kind: AssistantIntentTargetKind::Work,
            id: WORK.into(),
            revision: Some(4),
            label: "Garden".into(),
        }),
    }
}

fn page(include_closed: bool, offset: u16, expected: Option<u64>) -> Action {
    Action::List {
        thread: None,
        include_closed,
        offset,
        expected,
    }
}

#[test]
fn a_confirmation_acts_once_and_its_request_finds_the_result() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.cancel()?;
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    assert_eq!(fixture.fake.changes.get(), 0);
    assert_eq!(fixture.status("one")?, None);
    assert_eq!(fixture.applied(&apply)?, (State::Applied, false));
    assert_eq!(fixture.applied(&apply)?, (State::Applied, true));
    assert_eq!(fixture.status("one")?, Some(State::Applied));
    assert_eq!(fixture.fake.changes.get(), 1);
    assert!(fixture.list(false)?.is_empty() && fixture.list(true)?.len() == 1);
    // The same request ID cannot name another decision.
    let Action::Apply {
        expected,
        review,
        review_until,
        request_id,
        ..
    } = apply
    else {
        return Err("expected a change".into());
    };
    let other = Action::Apply {
        id,
        expected,
        decision: Decision::Dismiss,
        review,
        review_until,
        request_id,
    };
    assert!(fixture.run(&other).is_err());
    assert_eq!(fixture.fake.changes.get(), 1);
    Ok(())
}

#[test]
fn a_lost_answer_is_unknown_and_only_a_receipt_settles_it() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.cancel()?;
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    fixture.fake.loses.set(true);
    assert_eq!(fixture.applied(&apply)?, (State::Uncertain, false));
    assert_eq!(fixture.applied(&apply)?, (State::Uncertain, true));
    // No other request can start a second attempt.
    let expected = fixture.journal()?.rows[0].revision;
    for decision in [Decision::Confirm, Decision::Dismiss, Decision::Retract] {
        assert!(matches!(
            fixture.run(&Action::Preview {
                id: id.clone(),
                expected,
                decision,
            })?,
            Outcome::Conflict {}
        ));
    }
    assert_eq!(fixture.status("one")?, Some(State::Uncertain));
    fixture.fake.tells.set(true);
    assert_eq!(fixture.status("one")?, Some(State::Applied));
    assert_eq!(fixture.fake.changes.get(), 1);
    Ok(())
}

#[test]
fn a_crash_between_start_and_result_is_never_repeated() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.cancel()?;
    let mark = fixture.desk("phone", true)?.request("one")?;
    fixture.change(|journal| {
        let mut row = journal.row(&id).ok_or("no row")?.clone();
        row.phase = Phase::Started;
        row.effect = Some(Effect {
            request_id: targets::request_id(&row),
            started_at: fixture.now,
            note: None,
        });
        journal.put(row)?;
        journal.mark(Mark {
            id: mark,
            content: ContentDigest::of(b"content"),
            row: id.clone(),
        });
        Ok(())
    })?;
    assert!(fixture.list(false)?[0].state == State::Uncertain);
    assert_eq!(fixture.status("one")?, Some(State::Uncertain));
    // While it runs in this process it is no lost one.
    let attempt = Attempt::begin(&fixture.running, &id);
    fixture.fake.tells.set(true);
    assert_eq!(fixture.status("one")?, Some(State::Started));
    drop(attempt);
    assert_eq!(fixture.status("one")?, Some(State::Applied));
    assert_eq!(fixture.fake.changes.get(), 0);
    Ok(())
}

#[test]
fn a_changed_target_or_another_device_cannot_use_a_review() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.cancel()?;
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    let tablet = fixture.desk("tablet", true)?;
    assert!(matches!(
        fixture.reply(&tablet, &apply)?.result,
        Outcome::Conflict {}
    ));
    fixture.fake.title.set("House");
    assert!(matches!(fixture.run(&apply)?, Outcome::Conflict {}));
    fixture.fake.title.set("Garden");
    // The right ends directly before the start is stored.
    let desk = fixture.desk("phone", true)?;
    assert!(desk.run(&apply, &|| false).is_err());
    assert_eq!(fixture.fake.changes.get(), 0);
    assert!(fixture.journal()?.rows[0].phase == Phase::Pending);
    assert_eq!(fixture.applied(&apply)?, (State::Applied, false));
    Ok(())
}

#[test]
fn a_refused_second_step_keeps_the_note_and_fails() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.proposed(
        Body::Remind {
            text: "Water the garden".into(),
            due_at: Some(
                fixture
                    .fake
                    .now
                    .checked_add(SignedDuration::from_hours(5))?,
            ),
            time_zone: "UTC".into(),
            repeat: None,
        },
        fixture.now,
    )?;
    assert!(fixture.list(false)?[0].block.is_none());
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    assert_eq!(fixture.applied(&apply)?, (State::Failed, false));
    assert_eq!(fixture.applied(&apply)?, (State::Failed, true));
    assert_eq!(fixture.fake.notes.get(), 1);
    let journal = fixture.journal()?;
    let note = journal.rows[0]
        .effect
        .as_ref()
        .and_then(|effect| effect.note.as_ref());
    assert!(note.is_some_and(|note| note.revision == 1));
    Ok(())
}

#[test]
fn a_reminder_whose_time_passed_asks_again() -> TestResult {
    let fixture = Fixture::new()?;
    let hours = |hours| fixture.now.checked_sub(SignedDuration::from_hours(hours));
    let id = fixture.proposed(
        Body::Remind {
            text: "Water the garden".into(),
            due_at: Some(hours(1)?),
            time_zone: "UTC".into(),
            repeat: None,
        },
        hours(2)?,
    )?;
    let preview = Action::Preview {
        id: id.clone(),
        expected: 1,
        decision: Decision::Confirm,
    };
    assert!(matches!(fixture.run(&preview)?, Outcome::Conflict {}));
    let rows = fixture.list(false)?;
    assert!(rows[0].state == State::NeedsAnswer && rows[0].question == Some(Question::Time));
    assert!(matches!(&rows[0].body, Body::Remind { due_at: None, .. }));
    // The question can still be dismissed.
    let dismiss = fixture.reviewed(&id, Decision::Dismiss, "two")?;
    assert_eq!(fixture.applied(&dismiss)?, (State::Dismissed, false));
    assert_eq!(fixture.fake.notes.get(), 0);
    Ok(())
}

#[test]
fn an_expired_or_unsupported_proposal_is_refused() -> TestResult {
    let fixture = Fixture::new()?;
    let old = fixture
        .now
        .checked_sub(SignedDuration::from_hours(31 * 24))?;
    let expired = fixture.proposed(cancel(), old)?;
    let skip = fixture.proposed(
        Body::LearningWish {
            wish: harw_protocol::uia::AssistantIntentWish::SkipConversation {},
        },
        fixture.now,
    )?;
    for (id, reason) in [(expired, Block::Expired), (skip, Block::NotSupported)] {
        let preview = Action::Preview {
            id,
            expected: 1,
            decision: Decision::Confirm,
        };
        assert!(matches!(
            fixture.run(&preview)?,
            Outcome::Refused { reason: refused } if refused == reason
        ));
    }
    let rows = fixture.list(true)?;
    assert!(rows.len() == 1 && rows[0].block == Some(Block::NotSupported));
    Ok(())
}

#[test]
fn a_message_is_kept_out_of_learning_once_with_a_receipt() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.kept_out()?;
    // Without the right for learning there is nothing to confirm.
    assert_eq!(fixture.list(false)?[0].block, Some(Block::NotSupported));
    fixture.fake.learns.set(true);
    assert!(fixture.list(false)?[0].block.is_none());
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    assert_eq!(fixture.applied(&apply)?, (State::Applied, false));
    let rows = fixture.list(true)?;
    let receipt = rows[0].receipt.clone().ok_or("no receipt")?;
    let message = fixture.journal()?.rows[0].about.clone().ok_or("message")?;
    assert!(receipt.target.kind == AssistantIntentTargetKind::Conversation);
    assert_eq!(receipt.target.id, message.as_str());

    // The same request finds this result. Without asking for the right again
    // nothing can act a second time.
    let asked = Cell::new(0);
    let live = || {
        asked.set(asked.get() + 1);
        true
    };
    let (outcome, _) = fixture.desk("phone", true)?.run(&apply, &live)?;
    let Outcome::Applied { row, replayed } = outcome else {
        return Err("expected the stored result".into());
    };
    assert!(replayed && row.state == State::Applied && row.receipt == Some(receipt));
    assert_eq!(asked.get(), 0);
    Ok(())
}

#[test]
fn a_right_withdrawn_before_the_exclusion_ends_it_as_failed() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.fake.learns.set(true);
    let id = fixture.kept_out()?;
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    let asked = Cell::new(0);
    // The start is still stored, and then the right is gone.
    let live = || {
        asked.set(asked.get() + 1);
        asked.get() == 1
    };
    let (outcome, _) = fixture.desk("phone", true)?.run(&apply, &live)?;
    let Outcome::Applied { row, replayed } = outcome else {
        return Err("expected a stored decision".into());
    };
    assert!(!replayed && row.state == State::Failed && row.receipt.is_none());
    assert!(asked.get() > 1);
    // It is not tried again.
    assert_eq!(fixture.applied(&apply)?, (State::Failed, true));
    Ok(())
}

#[test]
fn an_exclusion_that_may_be_stored_stays_uncertain() -> TestResult {
    let fixture = Fixture::new()?;
    fixture.fake.learns.set(true);
    let id = fixture.kept_out()?;
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    let asked = Cell::new(0);
    // The second question comes directly before the write, which then fails.
    let live = || {
        asked.set(asked.get() + 1);
        asked.get() == 1
            || fs::create_dir(fixture.path.join(".personal-conversation-memory.json")).is_ok()
    };
    let (outcome, _) = fixture.desk("phone", true)?.run(&apply, &live)?;
    let Outcome::Applied { row, replayed } = outcome else {
        return Err("expected a stored decision".into());
    };
    assert_eq!(asked.get(), 2);
    assert!(!replayed && row.state == State::Uncertain && row.receipt.is_none());
    // Nothing repeats it, also not when it could be stored again.
    fs::remove_dir(fixture.path.join(".personal-conversation-memory.json"))?;
    assert_eq!(fixture.applied(&apply)?, (State::Uncertain, true));
    assert!(
        !fixture
            .path
            .join(".personal-conversation-memory.json")
            .exists()
    );
    Ok(())
}

#[test]
fn an_open_question_names_the_block_of_its_own_feature() -> TestResult {
    let fixture = Fixture::new()?;
    // Work can be ended here, and the feature for schedules is missing.
    for (question, kind, block) in [
        (Question::Target, AssistantIntentTargetKind::Work, None),
        (
            Question::Schedule,
            AssistantIntentTargetKind::Schedule,
            Some(Block::NotSupported),
        ),
    ] {
        let candidate = |id: &str| AssistantIntentTarget {
            kind,
            id: id.to_owned(),
            revision: Some(1),
            label: "Garden".into(),
        };
        let draft = Draft {
            body: Body::Cancel { target: None },
            question: Some(question),
            candidates: vec![candidate("one"), candidate("two")],
        };
        let digest = ContentDigest::of(b"message");
        let mut row = Row::new(
            fixture.key(),
            &ItemId::new(),
            digest,
            draft,
            None,
            fixture.now,
        )?;
        fixture.change(|journal| {
            journal.add(row.clone());
            row.head = Some(ItemId::new());
            row.phase = Phase::NeedsAnswer;
            Ok(journal.put(row)?)
        })?;
        // The newest one comes first.
        let rows = fixture.list(false)?;
        assert!(rows[0].question == Some(question) && rows[0].block == block);
    }
    Ok(())
}

#[test]
fn a_device_without_the_right_only_reads() -> TestResult {
    let fixture = Fixture::new()?;
    let id = fixture.cancel()?;
    let apply = fixture.reviewed(&id, Decision::Confirm, "one")?;
    let desk = fixture.desk("phone", false)?;
    let preview = Action::Preview {
        id,
        expected: 1,
        decision: Decision::Dismiss,
    };
    for action in [&preview, &apply] {
        assert!(matches!(
            fixture.reply(&desk, action)?.result,
            Outcome::Protected {}
        ));
    }
    let Outcome::Proposals { rows, .. } = fixture.reply(&desk, &page(false, 0, None))?.result
    else {
        return Err("expected the list".into());
    };
    assert!(rows.len() == 1 && fixture.fake.changes.get() == 0);
    Ok(())
}

#[test]
fn pages_need_one_revision_and_hide_what_is_only_noted() -> TestResult {
    let fixture = Fixture::new()?;
    let mut ids = Vec::new();
    for number in 0..ASSISTANT_INTENTS_PAGE + 3 {
        // Long enough that a page also fits its reply.
        let text = format!("{number:02}{}", "\"".repeat(4000));
        ids.push(fixture.proposed(Body::Note { text }, fixture.now)?);
    }
    let desk = fixture.desk("phone", true)?;
    let first = fixture.reply(&desk, &page(false, 0, None))?;
    // The tool notes something between two pages.
    fixture.change(|journal| {
        let draft = Draft {
            body: Body::Note { text: "x".into() },
            question: None,
            candidates: Vec::new(),
        };
        let digest = ContentDigest::of(b"message");
        let row = Row::new(
            fixture.key(),
            &ItemId::new(),
            digest,
            draft,
            None,
            fixture.now,
        )?;
        journal.add(row);
        Ok(())
    })?;
    let revision = first.revision;
    let mut outcome = first.result;
    let mut found = Vec::new();
    loop {
        let Outcome::Proposals { rows, next_offset } = outcome else {
            return Err("expected a page".into());
        };
        found.extend(rows.into_iter().map(|row| {
            let AssistantIntentSource { thread, .. } = row.source;
            assert!(thread.is_none());
            row.id
        }));
        let Some(offset) = next_offset else { break };
        outcome = fixture.run(&page(false, offset, Some(revision)))?;
    }
    ids.reverse();
    assert_eq!(found, ids);
    assert!(matches!(
        fixture.run(&page(false, 0, Some(revision + 1)))?,
        Outcome::Conflict {}
    ));
    Ok(())
}
