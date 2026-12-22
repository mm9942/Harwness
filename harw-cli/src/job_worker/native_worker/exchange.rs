//! Optional worker messages between the signed recipient and the waiting
//! owner. Both may run in different processes and share only private
//! sidecars of one start slot. The recipient alone writes the body, the
//! progress and the question. The waiting owner alone writes the answer.
//! In the other direction the waiting owner alone writes the messages of the
//! parent agent, and the recipient alone writes their stages.
use std::{
    collections::BTreeSet,
    num::{NonZeroU32, NonZeroU64},
};

use harw_core::{
    child_backend::{ChildAnswerFuture, ChildIo},
    child_comms::{
        MessageState, NO_ANSWER_REPLY, PARENT_INFO_MIN_INTERVAL, PARENT_QUESTION_TIMEOUT,
        RemoteMailbox,
    },
};
use harw_job_store::RecordStore;
use harw_protocol::internal_probe::runtime::{
    ResultBody, Stage, WorkerAsk, WorkerOperation, WorkerText, message_commitment,
};
use harw_types::ContentDigest;
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::json;

use super::write;

const BODY: &str = "worker_body";
const PROGRESS: &str = "worker_progress";
const QUESTION: &str = "worker_question";
const ANSWER: &str = "worker_answer";
// Written by the recipient before the boot, only with the message grant.
const INBOX: &str = "worker_inbox";
const MESSAGES: &str = "worker_messages";
const BOOT: &str = "worker_boot";
// The largest admitted body, fully escaped, stays below this.
const BODY_LIMIT: usize = 2 * 1024 * 1024;
const LIMIT: usize = 32 * 1024;
// All admitted messages, fully escaped, stay below this.
const MESSAGES_LIMIT: usize = 256 * 1024;

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Body {
    lease: ContentDigest,
    nonce: ContentDigest,
    outcome: ContentDigest,
    bytes: NonZeroU32,
    text: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Progress {
    lease: ContentDigest,
    nonce: ContentDigest,
    through: u64,
    at: Timestamp,
    text: WorkerText,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Question {
    lease: ContentDigest,
    nonce: ContentDigest,
    id: NonZeroU32,
    ask: ContentDigest,
    kind: WorkerAsk,
    text: WorkerText,
    deadline: Timestamp,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    lease: ContentDigest,
    ask: ContentDigest,
    stage: Stage,
    reply: Option<String>,
}

/// Shows that this worker takes messages, and what it reported about each.
/// `stages[i]` belongs to the message with the id `i + 1`.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Inbox {
    lease: ContentDigest,
    nonce: ContentDigest,
    stages: Vec<Stage>,
}

/// The parent's messages in order. The list only grows.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Messages {
    lease: ContentDigest,
    nonce: ContentDigest,
    texts: Vec<WorkerText>,
}

fn load<T: DeserializeOwned>(
    store: &RecordStore<()>,
    kind: &str,
    key: &str,
    limit: usize,
) -> Option<Option<T>> {
    let Some(bytes) = store.read_sidecar(kind, key).ok()? else {
        return Some(None);
    };
    if bytes.len() > limit {
        return None;
    }
    Some(Some(serde_json::from_slice(&bytes).ok()?))
}

/// The answer already published for this exact request, if any.
fn answer(
    store: &RecordStore<()>,
    key: &str,
    lease: ContentDigest,
    ask: ContentDigest,
) -> Option<Option<Answer>> {
    Some(
        load::<Answer>(store, ANSWER, key, LIMIT)?
            .filter(|prior| prior.lease == lease && prior.ask == ask),
    )
}

/// Opens the message lookup of one start slot. The recipient calls this
/// before it records the boot, so a boot without it means a worker without
/// the grant.
pub(crate) fn open_inbox(
    store: &RecordStore<()>,
    key: &str,
    lease: ContentDigest,
    nonce: ContentDigest,
    current: &dyn Fn() -> bool,
) -> Option<()> {
    let inbox = Inbox {
        lease,
        nonce,
        stages: Vec::new(),
    };
    write(store, INBOX, key, &inbox, current)
}

/// Order of the stages a worker reports. Zero is no such stage.
const fn rank(stage: Stage) -> u8 {
    match stage {
        Stage::Admitted => 1,
        Stage::Delivered => 2,
        Stage::Consumed => 3,
        _ => 0,
    }
}

/// One admitted worker message. The caller holds the parent job lock, has
/// matched the boot nonce and passes the live owner check as `current`.
/// A repeated message returns the stored state without a second effect.
pub(crate) fn message(
    store: &RecordStore<()>,
    key: &str,
    lease: ContentDigest,
    stop_at: Timestamp,
    op: WorkerOperation,
    current: &dyn Fn() -> bool,
) -> Option<ResultBody> {
    if !current() {
        return None;
    }
    let slot = Slot {
        store,
        key,
        lease,
        nonce: op.nonce(),
        current,
    };
    match op {
        WorkerOperation::Deliver {
            outcome,
            bytes,
            offset,
            text,
            ..
        } => slot.deliver(outcome, bytes, offset, text.as_str()),
        WorkerOperation::Progress { cursor, text, .. } => slot.progress(cursor, text),
        WorkerOperation::Ask {
            id,
            seconds,
            kind,
            text,
            ..
        } => {
            let wait = SignedDuration::from_secs(i64::from(seconds.get()))
                .min(SignedDuration::try_from(PARENT_QUESTION_TIMEOUT).ok()?);
            slot.ask(Question {
                lease,
                nonce: slot.nonce,
                id,
                ask: op.commitment()?,
                kind,
                text,
                deadline: Timestamp::now().checked_add(wait).ok()?.min(stop_at),
            })
        }
        WorkerOperation::Answer { id, ask, .. } => {
            let question = load::<Question>(store, QUESTION, key, LIMIT)??;
            (slot.owns(&question) && question.id == id && question.ask == ask)
                .then(|| slot.state(&question))?
        }
        WorkerOperation::Fetch { after, .. } => slot.fetch(after),
        WorkerOperation::Acknowledge {
            id, message, stage, ..
        } => slot.acknowledge(id, message, stage),
        _ => None,
    }
}

struct Slot<'a> {
    store: &'a RecordStore<()>,
    key: &'a str,
    lease: ContentDigest,
    nonce: ContentDigest,
    current: &'a dyn Fn() -> bool,
}

impl Slot<'_> {
    fn deliver(
        &self,
        outcome: ContentDigest,
        bytes: NonZeroU32,
        offset: u32,
        piece: &str,
    ) -> Option<ResultBody> {
        let mut body = match load::<Body>(self.store, BODY, self.key, BODY_LIMIT)? {
            Some(body)
                if body.lease == self.lease
                    && body.nonce == self.nonce
                    && body.outcome == outcome
                    && body.bytes == bytes =>
            {
                body
            }
            Some(_) => return None,
            None => Body {
                lease: self.lease,
                nonce: self.nonce,
                outcome,
                bytes,
                text: String::new(),
            },
        };
        let total = usize::try_from(bytes.get()).ok()?;
        let offset = usize::try_from(offset).ok()?;
        let end = offset.checked_add(piece.len())?;
        let stored = body.text.len();
        if piece.is_empty() || end > total {
            return None;
        }
        if offset == stored {
            body.text.push_str(piece);
            // A complete text that is not the announced one is never stored.
            if end == total && ContentDigest::of(body.text.as_bytes()) != outcome {
                return None;
            }
            write(self.store, BODY, self.key, &body, self.current)?;
        } else if offset < stored && body.text.as_bytes().get(offset..end) != Some(piece.as_bytes())
        {
            return None;
        }
        // After a gap the unchanged length tells the worker where to resume.
        Some(ResultBody::Cursor {
            through: u64::try_from(body.text.len()).ok()?,
        })
    }

    fn progress(&self, cursor: NonZeroU64, text: WorkerText) -> Option<ResultBody> {
        let now = Timestamp::now();
        if let Some(prior) = load::<Progress>(self.store, PROGRESS, self.key, LIMIT)? {
            if prior.lease != self.lease || prior.nonce != self.nonce {
                return None;
            }
            let pause = SignedDuration::try_from(PARENT_INFO_MIN_INTERVAL).ok()?;
            if cursor.get() <= prior.through || now.duration_since(prior.at) < pause {
                // A reply never names a cursor beyond the one it answers.
                return Some(ResultBody::Cursor {
                    through: prior.through.min(cursor.get()),
                });
            }
        }
        write(
            self.store,
            PROGRESS,
            self.key,
            &Progress {
                lease: self.lease,
                nonce: self.nonce,
                through: cursor.get(),
                at: now,
                text,
            },
            self.current,
        )?;
        Some(ResultBody::Cursor {
            through: cursor.get(),
        })
    }

    fn ask(&self, question: Question) -> Option<ResultBody> {
        match load::<Question>(self.store, QUESTION, self.key, LIMIT)? {
            Some(prior) if !self.owns(&prior) => return None,
            Some(prior) if prior.id == question.id => {
                return (prior.ask == question.ask).then(|| self.state(&prior))?;
            }
            Some(prior) => {
                let open = matches!(
                    self.state(&prior)?,
                    ResultBody::Question {
                        stage: Stage::Delivered,
                        ..
                    }
                );
                if open || prior.id.checked_add(1) != Some(question.id) {
                    return None;
                }
            }
            None if question.id != NonZeroU32::MIN => return None,
            None => {}
        }
        write(self.store, QUESTION, self.key, &question, self.current)?;
        self.state(&question)
    }

    fn owns(&self, question: &Question) -> bool {
        question.lease == self.lease && question.nonce == self.nonce
    }

    fn state(&self, question: &Question) -> Option<ResultBody> {
        let (stage, reply) = match answer(self.store, self.key, self.lease, question.ask)? {
            Some(prior) => (prior.stage, prior.reply),
            None if Timestamp::now() >= question.deadline => (Stage::Expired, None),
            None => (Stage::Delivered, None),
        };
        Some(ResultBody::Question {
            ask: question.ask,
            stage,
            reply,
        })
    }

    fn inbox(&self) -> Option<Inbox> {
        load::<Inbox>(self.store, INBOX, self.key, LIMIT)?
            .filter(|inbox| inbox.lease == self.lease && inbox.nonce == self.nonce)
    }

    fn texts(&self) -> Option<Vec<WorkerText>> {
        match load::<Messages>(self.store, MESSAGES, self.key, MESSAGES_LIMIT)? {
            Some(sent) if sent.lease == self.lease && sent.nonce == self.nonce => Some(sent.texts),
            Some(_) => None,
            None => Some(Vec::new()),
        }
    }

    /// The message after `after`, or the same cursor if none waits. Reading
    /// changes nothing, so a lost reply is simply asked for again.
    fn fetch(&self, after: u32) -> Option<ResultBody> {
        let inbox = self.inbox()?;
        let texts = self.texts()?;
        let index = usize::try_from(after).ok()?;
        if index == texts.len() {
            return Some(ResultBody::Cursor {
                through: u64::from(after),
            });
        }
        let text = texts.get(index)?;
        let id = NonZeroU32::new(after.checked_add(1)?)?;
        Some(ResultBody::Message {
            id,
            message: message_commitment(id, text)?,
            stage: inbox.stages.get(index).copied().unwrap_or(Stage::Queued),
            text: Some(text.as_str().to_owned()),
        })
    }

    /// Records one forward step. A repeated or older stage changes nothing,
    /// a skipped one is refused.
    fn acknowledge(
        &self,
        id: NonZeroU32,
        message: ContentDigest,
        stage: Stage,
    ) -> Option<ResultBody> {
        let mut inbox = self.inbox()?;
        let index = usize::try_from(id.get()).ok()?.checked_sub(1)?;
        if message_commitment(id, self.texts()?.get(index)?)? != message
            || index > inbox.stages.len()
            || rank(stage) == 0
        {
            return None;
        }
        let prior = inbox.stages.get(index).copied();
        let reached = prior.map_or(0, rank);
        if rank(stage) > reached + 1 {
            return None;
        }
        let stored = if rank(stage) > reached {
            match inbox.stages.get_mut(index) {
                Some(place) => *place = stage,
                None => inbox.stages.push(stage),
            }
            write(self.store, INBOX, self.key, &inbox, self.current)?;
            stage
        } else {
            prior?
        };
        Some(ResultBody::Message {
            id,
            message,
            stage: stored,
            text: None,
        })
    }
}

/// The parent's live callbacks for one worker, and the tools the parent
/// itself allows. An approval for any other tool is declined unseen. The
/// messages are plain text for the worker and change none of its rights.
#[cfg_attr(not(feature = "eop-dual-plane"), allow(dead_code))]
#[derive(Clone, Copy)]
pub(crate) struct ChildMailbox<'a> {
    pub io: &'a dyn ChildIo,
    pub tools: &'a BTreeSet<String>,
    pub messages: Option<&'a RemoteMailbox>,
}

enum Reply<'a> {
    Waiting(ChildAnswerFuture<'a>),
    Ready(Stage, Option<String>),
}

struct Pending<'a> {
    ask: ContentDigest,
    approval: bool,
    deadline: Timestamp,
    reply: Reply<'a>,
}

/// Owner side of one waiting worker. Dropping it closes the open question.
pub(super) struct Relay<'a> {
    mailbox: Option<ChildMailbox<'a>>,
    progress: u64,
    closed: Option<ContentDigest>,
    pending: Option<Pending<'a>>,
    sent: usize,
}

/// Only the exact word of the approval path is an approval. The timeout
/// text of the question path is not an answer.
fn settled<'a>(approval: bool, text: String) -> Reply<'a> {
    let fits = !text.is_empty() && WorkerText::new(&text).is_some();
    if approval {
        if text == "approve" {
            Reply::Ready(Stage::Consumed, None)
        } else {
            Reply::Ready(Stage::Declined, fits.then_some(text))
        }
    } else if text.trim().is_empty() || text == NO_ANSWER_REPLY {
        Reply::Ready(Stage::Expired, None)
    } else if fits {
        Reply::Ready(Stage::Consumed, Some(text))
    } else {
        // Never shorten an answer silently.
        Reply::Ready(Stage::Declined, None)
    }
}

impl<'a> Relay<'a> {
    pub(super) fn new(mailbox: Option<ChildMailbox<'a>>) -> Self {
        Self {
            mailbox,
            progress: 0,
            closed: None,
            pending: None,
            sent: 0,
        }
    }

    /// Completes once the open request has its answer. Cancel-safe: the
    /// waiting future stays in place until its text is taken over.
    pub(super) async fn answered(&mut self) {
        if let Some(Pending {
            approval, reply, ..
        }) = &mut self.pending
            && let Reply::Waiting(waiting) = reply
        {
            let text = waiting.as_mut().await;
            *reply = settled(*approval, text);
            return;
        }
        std::future::pending::<()>().await;
    }

    /// One pass over the sidecars. A failed read or write changes nothing
    /// and is tried again on the next pass.
    pub(super) fn pump(
        &mut self,
        store: &RecordStore<()>,
        key: &str,
        lease: ContentDigest,
        current: &dyn Fn() -> bool,
    ) {
        self.forward(store, key, lease);
        self.close(store, key, lease, current);
        self.open(store, key, lease);
        self.close(store, key, lease, current);
        self.instruct(store, key, lease, current);
    }

    /// Publishes the parent's messages and takes over the reported stages.
    /// It never uses `ChildIo`, whose events renew the lease of the child.
    fn instruct(
        &mut self,
        store: &RecordStore<()>,
        key: &str,
        lease: ContentDigest,
        current: &dyn Fn() -> bool,
    ) {
        let Some(messages) = self.mailbox.and_then(|mailbox| mailbox.messages) else {
            return;
        };
        if messages.is_starting() {
            // The boot must be read first. The inbox is written before it, so
            // a boot without an inbox is a worker without the grant.
            if !matches!(store.read_sidecar(BOOT, key), Ok(Some(_))) {
                return;
            }
            let Some(inbox) = load::<Inbox>(store, INBOX, key, LIMIT) else {
                return;
            };
            messages.settle(inbox.is_some_and(|inbox| inbox.lease == lease));
        }
        let texts = messages.outbox();
        if texts.is_empty() {
            return;
        }
        let Some(inbox) = load::<Inbox>(store, INBOX, key, LIMIT)
            .flatten()
            .filter(|inbox| inbox.lease == lease)
        else {
            return;
        };
        if texts.len() > self.sent {
            let record = Messages {
                lease,
                nonce: inbox.nonce,
                texts,
            };
            // The whole list is written again after a failure.
            if write(store, MESSAGES, key, &record, current).is_some() {
                self.sent = record.texts.len();
            }
        }
        for (id, stage) in (1..).zip(&inbox.stages) {
            let state = match stage {
                Stage::Admitted => MessageState::Admitted,
                Stage::Delivered => MessageState::Delivered,
                Stage::Consumed => MessageState::Consumed,
                _ => continue,
            };
            if let Some(id) = NonZeroU32::new(id) {
                messages.note_stage(id, state);
            }
        }
    }

    fn forward(&mut self, store: &RecordStore<()>, key: &str, lease: ContentDigest) {
        let Some(mailbox) = self.mailbox else {
            return;
        };
        let Some(Some(news)) = load::<Progress>(store, PROGRESS, key, LIMIT) else {
            return;
        };
        if news.lease == lease && news.through > self.progress {
            self.progress = news.through;
            mailbox.io.on_event(json!({
                "type": "remote_child",
                "status": "progress",
                "cursor": news.through,
                "assistant_text": news.text.as_str(),
            }));
        }
    }

    fn close(
        &mut self,
        store: &RecordStore<()>,
        key: &str,
        lease: ContentDigest,
        current: &dyn Fn() -> bool,
    ) {
        let Some(pending) = &mut self.pending else {
            return;
        };
        let (ask, deadline) = (pending.ask, pending.deadline);
        let expired = Timestamp::now() >= deadline;
        if matches!(pending.reply, Reply::Waiting(_)) && !expired {
            return;
        }
        // A write may have failed after its rename. The published answer
        // stays the only one.
        let published = matches!(answer(store, key, lease, ask), Some(Some(_)));
        if !published {
            if expired {
                pending.reply = Reply::Ready(Stage::Expired, None);
            }
            let Reply::Ready(stage, reply) = &pending.reply else {
                return;
            };
            let record = Answer {
                lease,
                ask,
                stage: *stage,
                reply: reply.clone(),
            };
            let timely =
                || current() && (record.stage == Stage::Expired || Timestamp::now() < deadline);
            if write(store, ANSWER, key, &record, &timely).is_none() {
                return;
            }
        }
        self.closed = Some(ask);
        self.pending = None;
    }

    fn open(&mut self, store: &RecordStore<()>, key: &str, lease: ContentDigest) {
        if self.pending.is_some() {
            return;
        }
        let Some(Some(question)) = load::<Question>(store, QUESTION, key, LIMIT) else {
            return;
        };
        if question.lease != lease
            || self.closed == Some(question.ask)
            || !matches!(answer(store, key, lease, question.ask), Some(None))
        {
            return;
        }
        let id = format!("remote-{}", question.ask);
        let text = question.text.as_str().to_owned();
        let reply = match (self.mailbox, question.kind) {
            _ if Timestamp::now() >= question.deadline => Reply::Ready(Stage::Expired, None),
            (Some(mailbox), WorkerAsk::Question) => {
                Reply::Waiting(mailbox.io.on_question(id, text))
            }
            (Some(mailbox), WorkerAsk::Approval { tool })
                if mailbox.tools.contains(tool.as_str()) =>
            {
                Reply::Waiting(
                    mailbox
                        .io
                        .on_approval_request(id, tool.as_str().to_owned(), text),
                )
            }
            _ => Reply::Ready(Stage::Declined, None),
        };
        self.pending = Some(Pending {
            ask: question.ask,
            approval: matches!(question.kind, WorkerAsk::Approval { .. }),
            deadline: question.deadline,
            reply,
        });
    }
}

/// The delivered text, only if it is exactly the one in the signed handoff.
/// Without a record only a provably empty answer is known.
#[cfg(any(test, feature = "eop-dual-plane"))]
pub(crate) fn body(
    store: &RecordStore<()>,
    key: &str,
    lease: ContentDigest,
    outcome: ContentDigest,
) -> Option<String> {
    let Some(record) = load::<Body>(store, BODY, key, BODY_LIMIT)? else {
        return (outcome == ContentDigest::of(b"")).then(String::new);
    };
    (record.lease == lease
        && record.outcome == outcome
        && usize::try_from(record.bytes.get()) == Ok(record.text.len())
        && ContentDigest::of(record.text.as_bytes()) == outcome)
        .then_some(record.text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestResult, ctx, some_or};
    use harw_core::child_comms::ChildComms;
    use harw_protocol::internal_probe::runtime::WorkerTool;
    use harw_types::SessionId;
    use serde_json::Value;
    use std::sync::{Arc, Mutex};

    const KEY: &str = "slot";

    /// Records what reached the parent and gives one fixed answer.
    #[derive(Default)]
    struct Parent {
        answer: Option<String>,
        calls: Mutex<Vec<String>>,
    }

    impl Parent {
        fn note(&self, call: String) {
            if let Ok(mut calls) = self.calls.lock() {
                calls.push(call);
            }
        }

        fn calls(&self) -> Vec<String> {
            self.calls
                .lock()
                .map(|calls| calls.clone())
                .unwrap_or_default()
        }

        fn reply(&self) -> ChildAnswerFuture<'_> {
            let answer = self.answer.clone();
            Box::pin(async move {
                match answer {
                    Some(text) => text,
                    None => std::future::pending().await,
                }
            })
        }
    }

    impl ChildIo for Parent {
        fn on_event(&self, event: Value) {
            self.note(format!("event {}", event["cursor"]));
        }
        fn on_question<'a>(&'a self, _: String, text: String) -> ChildAnswerFuture<'a> {
            self.note(format!("question {text}"));
            self.reply()
        }
        fn on_approval_request<'a>(
            &'a self,
            _: String,
            tool: String,
            _: String,
        ) -> ChildAnswerFuture<'a> {
            self.note(format!("approval {tool}"));
            self.reply()
        }
    }

    fn parent(answer: &str) -> Parent {
        Parent {
            answer: Some(answer.into()),
            ..Parent::default()
        }
    }

    fn lease() -> ContentDigest {
        ContentDigest::of(b"lease")
    }

    fn nonce() -> ContentDigest {
        ContentDigest::of(b"boot")
    }

    fn journal() -> TestResult<(tempfile::TempDir, RecordStore<()>)> {
        let home = tempfile::tempdir().map_err(ctx("private owner"))?;
        let store = RecordStore::create_ambient(home.path()).map_err(ctx("journal"))?;
        Ok((home, store))
    }

    fn after(seconds: i64) -> TestResult<Timestamp> {
        Timestamp::now()
            .checked_add(SignedDuration::from_secs(seconds))
            .map_err(ctx("stop time"))
    }

    fn send(store: &RecordStore<()>, op: WorkerOperation) -> TestResult<Option<ResultBody>> {
        Ok(message(store, KEY, lease(), after(60)?, op, &|| true))
    }

    fn piece(whole: &str, offset: u32, text: &str) -> TestResult<WorkerOperation> {
        Ok(WorkerOperation::Deliver {
            nonce: nonce(),
            outcome: ContentDigest::of(whole.as_bytes()),
            bytes: some_or(
                u32::try_from(whole.len()).ok().and_then(NonZeroU32::new),
                "length",
            )?,
            offset,
            text: some_or(WorkerText::new(text), "piece")?,
        })
    }

    fn progress(cursor: u64) -> TestResult<WorkerOperation> {
        Ok(WorkerOperation::Progress {
            nonce: nonce(),
            cursor: some_or(NonZeroU64::new(cursor), "cursor")?,
            text: some_or(WorkerText::new("half done"), "progress")?,
        })
    }

    fn ask(id: u32, kind: WorkerAsk, text: &str) -> TestResult<WorkerOperation> {
        Ok(WorkerOperation::Ask {
            nonce: nonce(),
            id: some_or(NonZeroU32::new(id), "id")?,
            seconds: some_or(NonZeroU32::new(30), "seconds")?,
            kind,
            text: some_or(WorkerText::new(text), "question")?,
        })
    }

    fn approval(tool: &str) -> TestResult<WorkerAsk> {
        Ok(WorkerAsk::Approval {
            tool: some_or(WorkerTool::new(tool), "tool")?,
        })
    }

    fn cursor(through: u64) -> Option<ResultBody> {
        Some(ResultBody::Cursor { through })
    }

    fn state(op: &WorkerOperation, stage: Stage, reply: Option<&str>) -> Option<ResultBody> {
        Some(ResultBody::Question {
            ask: op.commitment()?,
            stage,
            reply: reply.map(str::to_owned),
        })
    }

    /// Submits one request, lets the parent answer it and reads the state.
    async fn relayed(
        parent: Option<&Parent>,
        tools: &BTreeSet<String>,
        op: WorkerOperation,
    ) -> TestResult<Option<ResultBody>> {
        let (_home, store) = journal()?;
        assert_eq!(send(&store, op)?, state(&op, Stage::Delivered, None));
        let mut relay = Relay::new(parent.map(|io| ChildMailbox {
            io,
            tools,
            messages: None,
        }));
        relay.pump(&store, KEY, lease(), &|| true);
        if relay.pending.is_some() {
            relay.answered().await;
            relay.pump(&store, KEY, lease(), &|| true);
        }
        send(&store, op)
    }

    #[test]
    fn body_resumes_after_a_lost_reply_and_must_match_the_digest() -> TestResult {
        let (_home, store) = journal()?;
        let whole = "first second";
        let digest = ContentDigest::of(whole.as_bytes());
        assert_eq!(send(&store, piece(whole, 6, "second")?)?, cursor(0));
        assert_eq!(send(&store, piece(whole, 0, "first ")?)?, cursor(6));
        assert_eq!(send(&store, piece(whole, 0, "first ")?)?, cursor(6));
        assert_eq!(send(&store, piece(whole, 0, "other ")?)?, None);
        assert_eq!(send(&store, piece(whole, 3, "st sec")?)?, None);
        assert_eq!(send(&store, piece("first other!", 6, "other!")?)?, None);
        assert_eq!(body(&store, KEY, lease(), digest), None);
        assert_eq!(send(&store, piece(whole, 6, "secon!")?)?, None);
        assert_eq!(body(&store, KEY, lease(), digest), None);
        assert_eq!(send(&store, piece(whole, 6, "second")?)?, cursor(12));
        assert_eq!(send(&store, piece(whole, 6, "second")?)?, cursor(12));
        assert_eq!(
            body(&store, KEY, lease(), digest).as_deref(),
            Some("first second")
        );
        assert_eq!(
            body(&store, KEY, ContentDigest::of(b"next lease"), digest),
            None
        );
        assert_eq!(body(&store, KEY, lease(), ContentDigest::of(b"")), None);
        Ok(())
    }

    #[test]
    fn missing_body_is_known_only_for_the_empty_answer() -> TestResult {
        let (_home, store) = journal()?;
        assert_eq!(
            body(&store, KEY, lease(), ContentDigest::of(b"")),
            Some(String::new())
        );
        assert_eq!(body(&store, KEY, lease(), ContentDigest::of(b"x")), None);
        let refused = message(
            &store,
            KEY,
            lease(),
            after(60)?,
            piece("x", 0, "x")?,
            &|| false,
        );
        assert_eq!(refused, None);
        assert_eq!(body(&store, KEY, lease(), ContentDigest::of(b"x")), None);
        Ok(())
    }

    #[test]
    fn progress_is_forwarded_once_and_dropped_when_too_frequent() -> TestResult {
        let (_home, store) = journal()?;
        let (io, tools) = (Parent::default(), BTreeSet::new());
        let mut relay = Relay::new(Some(ChildMailbox {
            io: &io,
            tools: &tools,
            messages: None,
        }));
        assert_eq!(send(&store, progress(2)?)?, cursor(2));
        assert_eq!(send(&store, progress(2)?)?, cursor(2));
        assert_eq!(send(&store, progress(1)?)?, cursor(1));
        assert_eq!(send(&store, progress(3)?)?, cursor(2));
        relay.pump(&store, KEY, lease(), &|| true);
        relay.pump(&store, KEY, lease(), &|| true);
        assert_eq!(io.calls(), ["event 2"]);
        let mut old = some_or(
            load::<Progress>(&store, PROGRESS, KEY, LIMIT).flatten(),
            "progress record",
        )?;
        old.at = after(-31)?;
        some_or(write(&store, PROGRESS, KEY, &old, &|| true), "age record")?;
        assert_eq!(send(&store, progress(5)?)?, cursor(5));
        relay.pump(&store, KEY, lease(), &|| true);
        assert_eq!(io.calls(), ["event 2", "event 5"]);
        Ok(())
    }

    #[tokio::test]
    async fn a_question_reaches_the_parent_once_and_keeps_its_answer() -> TestResult {
        let (_home, store) = journal()?;
        let (io, tools) = (parent("table A"), BTreeSet::new());
        let mut relay = Relay::new(Some(ChildMailbox {
            io: &io,
            tools: &tools,
            messages: None,
        }));
        let first = ask(1, WorkerAsk::Question, "Which table?")?;
        let second = ask(2, WorkerAsk::Question, "And then?")?;
        assert_eq!(send(&store, second)?, None);
        assert_eq!(send(&store, first)?, state(&first, Stage::Delivered, None));
        assert_eq!(send(&store, first)?, state(&first, Stage::Delivered, None));
        assert_eq!(send(&store, second)?, None);
        relay.pump(&store, KEY, lease(), &|| true);
        relay.answered().await;
        // A refused write keeps the answer for the next pass.
        relay.pump(&store, KEY, lease(), &|| false);
        assert_eq!(send(&store, first)?, state(&first, Stage::Delivered, None));
        relay.pump(&store, KEY, lease(), &|| true);
        relay.pump(&store, KEY, lease(), &|| true);
        let answered = state(&first, Stage::Consumed, Some("table A"));
        assert_eq!(send(&store, first)?, answered);
        let lookup = |ask: ContentDigest| WorkerOperation::Answer {
            nonce: nonce(),
            id: NonZeroU32::MIN,
            ask,
        };
        let own = some_or(first.commitment(), "commitment")?;
        assert_eq!(send(&store, lookup(own))?, answered);
        assert_eq!(send(&store, lookup(ContentDigest::of(b"other")))?, None);
        let changed = ask(1, WorkerAsk::Question, "Which other table?")?;
        assert_eq!(send(&store, changed)?, None);
        assert_eq!(io.calls(), ["question Which table?"]);
        assert_eq!(
            send(&store, second)?,
            state(&second, Stage::Delivered, None)
        );
        assert_eq!(send(&store, first)?, None);
        Ok(())
    }

    #[tokio::test]
    async fn an_expired_question_closes_without_an_answer() -> TestResult {
        let (_home, store) = journal()?;
        let (io, tools) = (Parent::default(), BTreeSet::new());
        let mut relay = Relay::new(Some(ChildMailbox {
            io: &io,
            tools: &tools,
            messages: None,
        }));
        let op = ask(1, WorkerAsk::Question, "ready?")?;
        assert_eq!(send(&store, op)?, state(&op, Stage::Delivered, None));
        relay.pump(&store, KEY, lease(), &|| true);
        some_or(relay.pending.as_mut(), "open question")?.deadline = after(-1)?;
        relay.pump(&store, KEY, lease(), &|| true);
        assert!(relay.pending.is_none());
        assert_eq!(send(&store, op)?, state(&op, Stage::Expired, None));
        assert_eq!(io.calls(), ["question ready?"]);

        // A question that arrives too late is not shown at all.
        let (_home, store) = journal()?;
        let late = message(&store, KEY, lease(), after(-1)?, op, &|| true);
        assert_eq!(late, state(&op, Stage::Expired, None));
        let mut relay = Relay::new(Some(ChildMailbox {
            io: &io,
            tools: &tools,
            messages: None,
        }));
        relay.pump(&store, KEY, lease(), &|| true);
        assert!(relay.pending.is_none());
        assert_eq!(io.calls().len(), 1);
        Ok(())
    }

    #[tokio::test]
    async fn only_the_exact_approval_of_an_allowed_tool_is_accepted() -> TestResult {
        let tools = BTreeSet::from(["fs.write".to_owned()]);
        let op = ask(1, approval("fs.write")?, "write one file")?;
        let io = parent("approve");
        assert_eq!(
            relayed(Some(&io), &tools, op).await?,
            state(&op, Stage::Consumed, None)
        );
        assert_eq!(io.calls(), ["approval fs.write"]);
        for text in ["yes", "deny: x", "approve "] {
            assert_eq!(
                relayed(Some(&parent(text)), &tools, op).await?,
                state(&op, Stage::Declined, Some(text))
            );
        }
        let other = ask(1, approval("shell.exec")?, "run")?;
        let io = parent("approve");
        assert_eq!(
            relayed(Some(&io), &tools, other).await?,
            state(&other, Stage::Declined, None)
        );
        assert!(io.calls().is_empty());
        assert_eq!(
            relayed(None, &tools, op).await?,
            state(&op, Stage::Declined, None)
        );
        Ok(())
    }

    #[tokio::test]
    async fn timeout_text_and_oversized_answers_are_not_passed_on() -> TestResult {
        let tools = BTreeSet::new();
        let op = ask(1, WorkerAsk::Question, "ready?")?;
        for text in ["", NO_ANSWER_REPLY] {
            assert_eq!(
                relayed(Some(&parent(text)), &tools, op).await?,
                state(&op, Stage::Expired, None)
            );
        }
        let long = "x".repeat(4097);
        assert_eq!(
            relayed(Some(&parent(&long)), &tools, op).await?,
            state(&op, Stage::Declined, None)
        );
        Ok(())
    }

    fn boot(store: &RecordStore<()>) -> TestResult {
        store
            .write_sidecar(BOOT, KEY, b"{}")
            .map_err(ctx("recorded boot"))
    }

    fn admit_messages(store: &RecordStore<()>) -> TestResult {
        some_or(
            open_inbox(store, KEY, lease(), nonce(), &|| true),
            "open inbox",
        )
    }

    fn fetch(after: u32) -> WorkerOperation {
        WorkerOperation::Fetch {
            nonce: nonce(),
            after,
        }
    }

    fn acknowledge(id: u32, text: &str, stage: Stage) -> TestResult<WorkerOperation> {
        let id = some_or(NonZeroU32::new(id), "id")?;
        let text = some_or(WorkerText::new(text), "text")?;
        Ok(WorkerOperation::Acknowledge {
            nonce: nonce(),
            id,
            message: some_or(message_commitment(id, &text), "commitment")?,
            stage,
        })
    }

    fn sent(id: u32, text: &str, stage: Stage, shown: bool) -> TestResult<Option<ResultBody>> {
        let id = some_or(NonZeroU32::new(id), "id")?;
        let body = some_or(WorkerText::new(text), "text")?;
        Ok(Some(ResultBody::Message {
            id,
            message: some_or(message_commitment(id, &body), "commitment")?,
            stage,
            text: shown.then(|| text.to_owned()),
        }))
    }

    fn states(comms: &ChildComms, child: &SessionId) -> Vec<MessageState> {
        comms
            .remote_messages(child)
            .iter()
            .map(|receipt| receipt.state)
            .collect()
    }

    #[test]
    fn only_a_boot_with_an_inbox_takes_parent_messages() -> TestResult {
        let (io, tools) = (Parent::default(), BTreeSet::new());
        for supported in [false, true] {
            let (_home, store) = journal()?;
            let (comms, child) = (Arc::new(ChildComms::default()), SessionId::new());
            let run = RemoteMailbox::open(&child);
            let mut relay = Relay::new(Some(ChildMailbox {
                io: &io,
                tools: &tools,
                messages: Some(run.mailbox()),
            }));
            if supported {
                admit_messages(&store)?;
            }
            relay.pump(&store, KEY, lease(), &|| true);
            assert!(run.mailbox().is_starting());
            boot(&store)?;
            relay.pump(&store, KEY, lease(), &|| true);
            assert!(!run.mailbox().is_starting());
            let result = some_or(
                comms.deliver_to_remote_child(&child, "uia", None, "look again"),
                "remote mailbox",
            )?;
            assert_eq!(result.is_ok(), supported);
            relay.pump(&store, KEY, lease(), &|| true);
            assert_eq!(
                store
                    .read_sidecar(MESSAGES, KEY)
                    .map_err(ctx("messages"))?
                    .is_some(),
                supported
            );
        }
        assert!(io.calls().is_empty());
        Ok(())
    }

    #[test]
    fn a_parent_message_is_fetched_again_but_admitted_once() -> TestResult {
        let (_home, store) = journal()?;
        let (io, tools) = (Parent::default(), BTreeSet::new());
        let (comms, child) = (Arc::new(ChildComms::default()), SessionId::new());
        comms.open_journal(&child, &SessionId::new(), "reviewer", None);
        let run = RemoteMailbox::open(&child);
        let mut relay = Relay::new(Some(ChildMailbox {
            io: &io,
            tools: &tools,
            messages: Some(run.mailbox()),
        }));
        assert_eq!(send(&store, fetch(0))?, None);
        admit_messages(&store)?;
        boot(&store)?;
        relay.pump(&store, KEY, lease(), &|| true);
        assert_eq!(send(&store, fetch(0))?, cursor(0));
        for text in ["first", "second"] {
            let result = comms.deliver_to_remote_child(&child, "uia", None, text);
            assert!(some_or(result, "remote mailbox")?.is_ok());
        }
        // A refused write keeps the messages for the next pass.
        relay.pump(&store, KEY, lease(), &|| false);
        assert_eq!(send(&store, fetch(0))?, cursor(0));
        relay.pump(&store, KEY, lease(), &|| true);
        let first = sent(1, "first", Stage::Queued, true)?;
        assert_eq!(send(&store, fetch(0))?, first);
        assert_eq!(send(&store, fetch(0))?, first);
        assert_eq!(send(&store, fetch(2))?, cursor(2));
        assert_eq!(send(&store, fetch(3))?, None);

        assert_eq!(
            send(&store, acknowledge(2, "second", Stage::Admitted)?)?,
            None
        );
        assert_eq!(
            send(&store, acknowledge(1, "other", Stage::Admitted)?)?,
            None
        );
        assert_eq!(
            send(&store, acknowledge(3, "first", Stage::Admitted)?)?,
            None
        );
        assert_eq!(
            send(&store, acknowledge(1, "first", Stage::Delivered)?)?,
            None
        );
        let admitted = sent(1, "first", Stage::Admitted, false)?;
        for _ in 0..2 {
            assert_eq!(
                send(&store, acknowledge(1, "first", Stage::Admitted)?)?,
                admitted
            );
        }
        assert_eq!(
            send(&store, fetch(0))?,
            sent(1, "first", Stage::Admitted, true)?
        );
        relay.pump(&store, KEY, lease(), &|| true);
        assert_eq!(
            states(&comms, &child),
            [MessageState::Admitted, MessageState::Queued]
        );
        drop(relay);
        drop(run);
        assert_eq!(
            states(&comms, &child),
            [MessageState::NotConsumed, MessageState::NotConsumed]
        );
        assert!(io.calls().is_empty());
        Ok(())
    }

    #[test]
    fn parent_messages_stay_bound_to_one_lease_and_boot() -> TestResult {
        let (_home, store) = journal()?;
        admit_messages(&store)?;
        let texts = vec![some_or(WorkerText::new("first"), "text")?];
        let record = Messages {
            lease: lease(),
            nonce: nonce(),
            texts,
        };
        some_or(
            write(&store, MESSAGES, KEY, &record, &|| true),
            "messages record",
        )?;
        let other = ContentDigest::of(b"other");
        assert_eq!(
            message(&store, KEY, other, after(60)?, fetch(0), &|| true),
            None
        );
        let foreign = WorkerOperation::Fetch {
            nonce: other,
            after: 0,
        };
        assert_eq!(send(&store, foreign)?, None);
        assert_eq!(
            send(&store, fetch(0))?,
            sent(1, "first", Stage::Queued, true)?
        );
        // The record of another boot is never served to this one.
        let stale = Messages {
            nonce: other,
            ..record
        };
        some_or(
            write(&store, MESSAGES, KEY, &stale, &|| true),
            "stale record",
        )?;
        assert_eq!(send(&store, fetch(0))?, None);
        Ok(())
    }
}
