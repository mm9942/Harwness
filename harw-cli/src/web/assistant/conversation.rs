//! A browser receives opaque page, continuation and newest-page handles.
//! None of these is a carrier cursor, submit proof or authenticated receipt.

use std::{
    collections::HashMap,
    num::{NonZeroU16, NonZeroU64},
    path::Path,
    pin::Pin,
    sync::{Arc, Mutex as StateLock, MutexGuard, PoisonError, Weak},
    time::{Duration, Instant},
};

use harw_tui::hosted::personal::slots::live::{LiveEnd, LiveReply};
use harw_web::assistant::AssistantDomain;
use harwness_sdk::{
    AssistantConversationV2, AssistantHistoryCursor, AssistantHistoryMessage,
    AssistantHistoryPartCursor, AssistantHistoryRole, AssistantHistoryVisit, AssistantLiveCursor,
    AssistantLiveEvent, AssistantLiveFrame, AssistantLiveProgress, AssistantLiveQueue,
    AssistantQueueChoice, AssistantStopOutcome, AssistantSubmissionError, AssistantSubmitOutcome,
    AssistantSubmitReceipt, AssistantSubmitStatus, AssistantSubmitStop, AssistantSubmitV2Outcome,
    AssistantTurnOptions, AssistantWithdrawOutcome, LiveTurn,
};
use tokio::{
    sync::{Mutex, mpsc, oneshot, watch},
    time::MissedTickBehavior,
};

use super::pairing::recovery::{Checkpoint, Delivery};
use super::{
    AssistantRequest, BrowserAccess, Client, Command, Connect, Failure, PersonalUiaSelection,
    PinnedSource, Result, RolloverFailure, SdkError, Session, Value, discovery, json, token,
};
use zeroize::Zeroizing;

/// Proof of the newest page. Record times are part of the full digest only,
/// because the second conversation version reports them differently.
struct Head {
    token: String,
    page: blake3::Hash,
    messages: blake3::Hash,
}

/// One message of the page with its choice.
pub(super) struct Outgoing<'a> {
    pub(super) text: &'a str,
    pub(super) options: AssistantTurnOptions,
}

#[derive(Default)]
pub(super) struct Chat {
    page: Option<Page>,
    head: Option<Head>,
    // Position and proof only, never the displayed transcript or a search
    // grant. A suggestion must revisit the identical page before each step.
    page_index: usize,
    displayed: HashMap<String, (usize, blake3::Hash)>,
    latest: Option<harw_types::ItemId>,
    receipt: Option<AssistantSubmitReceipt>,
    checkpoint: Option<Checkpoint>,
    pending: bool,
    /// Owner of the live view. Its reader ends with it.
    follow: Option<Arc<Follow>>,
}

struct Page {
    visit: AssistantHistoryVisit,
    older: Option<(String, AssistantHistoryCursor)>,
    parts: HashMap<String, AssistantHistoryPartCursor>,
}

fn limit() -> NonZeroU16 {
    NonZeroU16::new(harwness_sdk::MAX_ASSISTANT_HISTORY_PAGE_MESSAGES).unwrap_or(NonZeroU16::MIN)
}

fn digest(
    messages: &[AssistantHistoryMessage],
    recorded_at: Option<&[harw_protocol::uia::AssistantHistoryRecordedAt]>,
) -> Result<blake3::Hash> {
    let bytes = serde_json::to_vec(&(messages, recorded_at)).map_err(|_| Failure::Invalid)?;
    Ok(blake3::hash(&bytes))
}

fn submission(error: AssistantSubmissionError) -> Failure {
    match error {
        AssistantSubmissionError::HistoryRequired => Failure::Refresh,
        AssistantSubmissionError::InvalidMessage => Failure::Invalid,
        _ => Failure::Offline,
    }
}

fn page_error(error: harwness_sdk::SdkError) -> Failure {
    match Failure::from(error) {
        Failure::Offline | Failure::Invalid => Failure::Page,
        err => err,
    }
}

impl Chat {
    pub(super) fn completed(&self) -> Result<&AssistantSubmitReceipt> {
        self.receipt
            .as_ref()
            .filter(|r| !self.pending && r.has_owner_work_reference())
            .ok_or(Failure::Invalid)
    }

    pub(super) fn exportable(&self) -> bool {
        self.completed().is_ok()
    }

    pub(super) fn pending(&self) -> bool {
        self.pending
    }

    pub(super) fn restore(&mut self, delivery: Delivery) -> Result<()> {
        self.checkpoint = delivery.restore().map_err(|_| Failure::Recovery)?;
        self.pending = self.checkpoint.is_some();
        Ok(())
    }

    pub(super) fn restored(&self) -> bool {
        self.pending && self.receipt.is_none() && self.checkpoint.is_some()
    }

    fn complete(&mut self) -> Result<()> {
        if let Some(checkpoint) = &self.checkpoint {
            checkpoint.clear().map_err(|_| Failure::Unknown)?;
        }
        self.checkpoint = None;
        self.pending = false;
        Ok(())
    }

    pub(super) fn export_source(&self) -> Result<Value> {
        let reference = self.completed()?.export_owner_work_reference()?;
        let source = reference.encode_document().map_err(|_| Failure::Invalid)?;
        Ok(json!({"document":String::from_utf8(source).map_err(|_| Failure::Invalid)?}))
    }

    pub(super) fn reset_history(&mut self) {
        self.page = None;
        self.head = None;
        self.displayed.clear();
        self.page_index = 0;
        self.latest = None;
    }

    pub(super) fn latest(&self, head: &str) -> Result<&harw_types::ItemId> {
        if self.pending || self.head.as_ref().is_none_or(|row| row.token != head) {
            return Err(Failure::Refresh);
        }
        self.latest.as_ref().ok_or(Failure::Refresh)
    }

    pub(super) async fn history(
        &mut self,
        client: &Client,
        selected: &PersonalUiaSelection,
        before: Option<String>,
    ) -> Result<Value> {
        let (mut page, cursor) = if let Some(handle) = before {
            let page = self.page.as_mut().ok_or(Failure::Page)?;
            if page.older.as_ref().map(|(key, _)| key) != Some(&handle) {
                return Err(Failure::Page);
            }
            let (_, cursor) = page.older.take().ok_or(Failure::Page)?;
            (self.page.take().ok_or(Failure::Page)?, Some(cursor))
        } else {
            self.reset_history();
            let visit = client.open_history_visit(selected).await?;
            (
                Page {
                    visit,
                    older: None,
                    parts: HashMap::new(),
                },
                None,
            )
        };
        let observed = page
            .visit
            .observed_page(selected, cursor.as_ref(), limit())
            .await
            .map_err(page_error)?;
        let row = observed.page;
        let recorded_at = observed.recorded_at.as_deref();
        let version = digest(&row.messages, recorded_at)?;
        if cursor.is_none() {
            self.head = Some(Head {
                token: token()?,
                page: version,
                messages: digest(&row.messages, None)?,
            });
            self.latest = row.messages.last().map(|message| message.id.clone());
        } else {
            self.page_index = self.page_index.checked_add(1).ok_or(Failure::Page)?;
        }
        for item in &row.messages {
            if !item.truncated
                && self
                    .displayed
                    .insert(item.id.as_str().to_owned(), (self.page_index, version))
                    .is_some()
            {
                return Err(Failure::Page);
            }
        }
        // The first history version does not carry the tools of a reply. A
        // server without the second one leaves them unknown.
        let mut tools = HashMap::new();
        if cursor.is_none()
            && let Ok(mut second) = client.open_conversation_v2(selected).await
            && let Ok(newest) = second.page(None, None, limit()).await
        {
            for row in newest.messages {
                if let Some(used) = row.tools {
                    tools.insert(row.id.as_str().to_owned(), used);
                }
            }
        }
        let mut messages = Vec::new();
        page.parts.clear();
        if row.messages.len() != row.continuations.len()
            || recorded_at.is_some_and(|times| times.len() != row.messages.len())
        {
            return Err(Failure::Denied);
        }
        for (index, (msg, part)) in row.messages.into_iter().zip(row.continuations).enumerate() {
            let time = recorded_at
                .and_then(|times| times.get(index))
                .map(ToString::to_string);
            let more = if let Some(part) = part {
                let key = token()?;
                page.parts.insert(key.clone(), part);
                Some(key)
            } else {
                None
            };
            let opening = msg.role == AssistantHistoryRole::Assistant
                && harw_protocol::uia::is_personal_interaction_item_id(&msg.id);
            messages.push(
                json!({"id":msg.id.as_str(), "role":msg.role, "text":msg.text,
                "opening":opening,"recorded_at":time, "truncated":msg.truncated, "more":more, "tools":tools.get(msg.id.as_str())}),
            );
        }
        let older = if let Some(cursor) = row.next {
            let key = token()?;
            page.older = Some((key.clone(), cursor));
            Some(key)
        } else {
            None
        };
        if older.is_some() || !page.parts.is_empty() {
            self.page = Some(page);
        }
        Ok(
            json!({"messages":messages, "older":older, "head":self.head.as_ref().map(|row| &row.token)}),
        )
    }

    /// Replay only the cursor chain already traversed by this browser. A
    /// stale selection, changed position, new head, changed timestamp or
    /// different text invalidates the review. No hidden turn is searched.
    pub(super) async fn displayed_page(
        &self,
        client: &Client,
        selected: &PersonalUiaSelection,
        head: &str,
        turn: &str,
        current: impl Fn() -> bool,
    ) -> Result<harw_protocol::uia::AssistantHistoryPage> {
        let newest = self
            .head
            .as_ref()
            .filter(|row| row.token == head && !self.pending)
            .ok_or(Failure::Refresh)?;
        let (target, version) = self.displayed.get(turn).ok_or(Failure::Page)?;
        let view = selected.presentation().ok_or(Failure::Changed)?;
        let visit = client.open_history_visit(selected).await?;
        let mut cursor = None;
        for index in 0..=*target {
            if !current() {
                return Err(Failure::Review);
            }
            let observed = visit
                .observed_page(selected, cursor.as_ref(), limit())
                .await
                .map_err(page_error)?;
            let page = observed.page;
            let stamp = digest(&page.messages, observed.recorded_at.as_deref())?;
            if index == 0 && stamp != newest.page {
                return Err(Failure::Refresh);
            }
            if index == *target {
                if stamp != *version || !current() {
                    return Err(Failure::Page);
                }
                return Ok(harw_protocol::uia::AssistantHistoryPage {
                    instance: view.instance.clone(),
                    config_revision: view.config_revision,
                    messages: page.messages,
                    next: None,
                    submit_proof: None,
                });
            }
            cursor = Some(page.next.ok_or(Failure::Page)?);
        }
        Err(Failure::Page)
    }

    pub(super) async fn part(
        &mut self,
        selected: &PersonalUiaSelection,
        handle: String,
    ) -> Result<Value> {
        let page = self.page.as_mut().ok_or(Failure::Page)?;
        let cursor = page.parts.remove(&handle).ok_or(Failure::Page)?;
        let part = page
            .visit
            .part(selected, &cursor)
            .await
            .map_err(page_error)?;
        let more = if let Some(next) = part.next {
            let key = token()?;
            page.parts.insert(key.clone(), next);
            Some(key)
        } else {
            None
        };
        Ok(
            json!({"id":part.message.id.as_str(), "text":part.message.text,
            "truncated":part.message.truncated, "more":more}),
        )
    }

    pub(super) async fn send(
        &mut self,
        client: &Client,
        selected: &PersonalUiaSelection,
        mut message: Outgoing<'_>,
        head: &str,
        delivery: Option<Delivery>,
        current: impl Fn() -> bool,
    ) -> Result<Value> {
        if self.pending {
            return Err(Failure::Unknown);
        }
        let seen = self
            .head
            .take()
            .filter(|row| row.token == head)
            .ok_or(Failure::Refresh)?;
        self.page = None;
        let follow = self.follow.clone();
        // Only a page that can also withdraw lets a message wait.
        let queue = follow.as_ref().is_some_and(|follow| follow.queues());
        let files = !message.options.attachments.is_empty();
        let chosen =
            files || !message.options.purposes.is_empty() || message.options.restriction.is_some();
        if queue || chosen {
            match client.open_conversation_v2(selected).await {
                Ok(chat) => {
                    if queue {
                        message.options.queue = AssistantQueueChoice::Queue;
                    }
                    let follow = follow.as_ref();
                    return self
                        .send_queued(chat, follow, message, seen.messages, delivery, current)
                        .await;
                }
                Err(error) if older_server(&error) => {
                    // The first version cannot carry the choice or files.
                    // Nothing was prepared, stored or sent.
                    if files {
                        return Ok(json!({"delivery":"attachments_unsupported"}));
                    }
                    if chosen {
                        return Ok(json!({"delivery":"choice_unsupported"}));
                    }
                }
                Err(error) => return Err(error.into()),
            }
        }
        let mut chat = client.open_conversation(selected).await?;
        let _live = follow.as_ref().map(Lift::new);
        let observed = chat.observed_page(None, limit()).await?;
        if !observed.page.can_submit
            || digest(
                &observed.page.history.messages,
                observed.recorded_at.as_deref(),
            )? != seen.page
        {
            return Err(Failure::Refresh);
        }
        let intent = chat.prepare_submit(message.text).map_err(submission)?;
        if !current() {
            return Err(Failure::Denied);
        }
        if let Some(delivery) = delivery {
            let bytes = Zeroizing::new(chat.encode_submit_checkpoint(&intent)?);
            self.checkpoint = Some(delivery.save(&bytes).map_err(|_| Failure::Recovery)?);
            if !current() {
                let _ = self.complete();
                return Err(Failure::Denied);
            }
        }
        // Keep the handle before the first network write. A dropped browser
        // response must never turn a retry into a second model turn.
        self.receipt = Some(intent.receipt_handle());
        self.pending = true;
        match chat.submit_prepared(intent).await {
            Ok(AssistantSubmitOutcome::Completed {
                assistant_message, ..
            }) => {
                if let Some(follow) = &follow {
                    let saved = LiveEnd::Saved { assistant_message };
                    follow.change(|reading| reading.conclude(saved));
                }
                self.complete()?;
                Ok(json!({"delivery":"completed"}))
            }
            Ok(AssistantSubmitOutcome::RefreshRequired) => Err(self.uncertain()),
            Err(error) => {
                // The SDK reserves Err for pre-dispatch refusal. All
                // ambiguous attempts use RefreshRequired above.
                self.complete()?;
                self.receipt = None;
                Err(submission(error))
            }
        }
    }

    fn uncertain(&self) -> Failure {
        if self
            .receipt
            .as_ref()
            .is_some_and(AssistantSubmitReceipt::is_recoverable)
        {
            Failure::Unknown
        } else {
            Failure::Denied
        }
    }

    /// The same single send on the second conversation version. The message
    /// may wait only with `Queue`. A live view, if the page has one, shows,
    /// stops or withdraws it.
    async fn send_queued(
        &mut self,
        mut chat: AssistantConversationV2<'_>,
        follow: Option<&Arc<Follow>>,
        message: Outgoing<'_>,
        seen: blake3::Hash,
        delivery: Option<Delivery>,
        current: impl Fn() -> bool,
    ) -> Result<Value> {
        let _live = follow.map(Lift::new);
        let page = chat.page(None, None, limit()).await?;
        let can_submit = page.can_submit;
        let messages: Vec<_> = page
            .messages
            .into_iter()
            .map(|message| AssistantHistoryMessage {
                id: message.id,
                role: message.role,
                text: message.text,
                truncated: message.truncated,
            })
            .collect();
        if !can_submit || digest(&messages, None)? != seen {
            return Err(Failure::Refresh);
        }
        let queued = message.options.queue == AssistantQueueChoice::Queue;
        let intent = chat
            .prepare_submit(message.text, message.options)
            .map_err(submission)?;
        if !current() {
            return Err(Failure::Denied);
        }
        if let Some(delivery) = delivery {
            let bytes = Zeroizing::new(chat.encode_submit_checkpoint(&intent)?);
            self.checkpoint = Some(delivery.save(&bytes).map_err(|_| Failure::Recovery)?);
            if !current() {
                let _ = self.complete();
                return Err(Failure::Denied);
            }
        }
        // Any other message never waits and cannot be withdrawn.
        let _own = follow
            .filter(|_| queued)
            .map(|follow| OwnSend::new(follow, intent.request_id()));
        // As in `send`: the handle exists before the first network write.
        self.receipt = Some(intent.receipt_handle());
        self.pending = true;
        // A stop goes through the live view, which answers it.
        let stop = AssistantSubmitStop::new();
        let conclude = |end| {
            if let Some(follow) = follow {
                follow.change(|reading| reading.conclude(end));
            }
        };
        let ended = match chat.submit_prepared(intent, &stop).await {
            Ok(AssistantSubmitV2Outcome::Completed {
                assistant_message,
                turn,
                ..
            }) => {
                conclude(LiveEnd::Saved { assistant_message });
                self.complete()?;
                return Ok(json!({"delivery":"completed", "turn":turn}));
            }
            Ok(AssistantSubmitV2Outcome::RefreshRequired) => return Err(self.uncertain()),
            Ok(AssistantSubmitV2Outcome::Stopped { .. }) => {
                conclude(LiveEnd::Stopped);
                json!({"delivery":"stopped"})
            }
            Ok(AssistantSubmitV2Outcome::Withdrawn) => json!({"delivery":"withdrawn_message"}),
            Ok(AssistantSubmitV2Outcome::QueueFull) => json!({"delivery":"queue_full"}),
            Ok(AssistantSubmitV2Outcome::AttachmentRefused { attachment, reason }) => {
                conclude(LiveEnd::Failed);
                // `settle_files` replaces the id by the handle of the page.
                json!({"delivery":"attachment_refused", "reason":reason, "attachment":attachment})
            }
            Ok(AssistantSubmitV2Outcome::Failed { error, .. }) => {
                conclude(LiveEnd::Failed);
                json!({"delivery":"failed", "provider_error":{
                    "provider":error.provider, "status":error.status, "message":error.message,
                }})
            }
            Err(error) => {
                self.complete()?;
                self.receipt = None;
                return Err(submission(error));
            }
        };
        // Certain ends without a saved reply. Nothing is left to look up.
        self.complete()?;
        self.receipt = None;
        Ok(ended)
    }

    pub(super) async fn receipt(
        &mut self,
        client: &Client,
        selected: &mut PersonalUiaSelection,
        restart: bool,
    ) -> Result<Value> {
        if !self.pending {
            return Err(Failure::Invalid);
        }
        let status = if self.restored() {
            let checkpoint = self.checkpoint.as_ref().ok_or(Failure::Recovery)?;
            let bytes = checkpoint.read().map_err(|_| Failure::Recovery)?;
            client.read_submit_checkpoint(selected, &bytes).await?
        } else {
            let receipt = self
                .receipt
                .as_mut()
                .filter(|r| r.is_recoverable())
                .ok_or(Failure::Denied)?;
            if restart {
                client
                    .recover_submit_after_restart(selected, receipt)
                    .await?
            } else {
                client.lookup_submit_receipt(selected, receipt).await?
            }
        };
        let delivery = match status {
            AssistantSubmitStatus::Unknown => "unknown",
            AssistantSubmitStatus::UserCommitted { .. } => "user_committed",
            AssistantSubmitStatus::Completed { .. } => {
                self.complete()?;
                "completed"
            }
        };
        Ok(json!({"delivery":delivery}))
    }
}

/// Only an answered refusal of the second version opens the first one.
fn older_server(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if matches!(error.kind(), Connect::AuthorityDenied | Connect::UnsupportedRoute)
    )
}

/// Longest wait of one page request for news.
const PAGE_WAIT: Duration = Duration::from_secs(20);
/// Collects frames, so that a fast reply does not cost a request per frame.
const COLLECT: Duration = Duration::from_millis(150);
/// A page that stopped asking keeps no connection.
const UNASKED: Duration = Duration::from_secs(60);
const RECHECK: Duration = Duration::from_secs(10);
const QUEUE_INTERVAL: Duration = Duration::from_secs(5);
const FIRST_PAUSE: Duration = Duration::from_secs(1);
const LONGEST_PAUSE: Duration = Duration::from_secs(30);

/// Handles are strings, because a browser number loses large values.
#[derive(serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum LiveOperation {
    Open {},
    Next { view: String, after: u64 },
    Stop { view: String, turn: String },
    Withdraw { view: String, message: String },
}

fn live_operation(operation: Value) -> Result<LiveOperation> {
    serde_json::from_value(operation).map_err(|_| Failure::Invalid)
}

/// The browser proof under which the view was opened.
#[derive(Clone, Eq, PartialEq)]
struct Viewer {
    cookie: String,
    csrf: String,
    origin: String,
    uid: u32,
    gid: u32,
    principal: String,
    tenant: Option<harw_types::TenantId>,
}

impl Viewer {
    fn of(access: &BrowserAccess) -> Option<Self> {
        Some(Self {
            cookie: access.session.clone()?,
            csrf: access.csrf.clone(),
            origin: access.origin.clone(),
            uid: access.peer.uid,
            gid: access.peer.gid,
            principal: access.principal.clone(),
            tenant: access.tenant.clone(),
        })
    }
}

/// What one live view is bound to.
struct Scope {
    view: String,
    viewer: Viewer,
    selected: String,
    expires: Instant,
    grant_until: Option<Instant>,
}

impl Scope {
    /// `view` is absent only while a page still has to learn it.
    fn check(
        &self,
        viewer: Option<&Viewer>,
        selected: Option<&String>,
        view: Option<&str>,
    ) -> Result<()> {
        let now = Instant::now();
        if viewer != Some(&self.viewer) {
            return Err(Failure::Login);
        }
        if selected != Some(&self.selected) || view.is_some_and(|view| view != self.view) {
            return Err(Failure::Changed);
        }
        if self.expires <= now {
            return Err(Failure::Expired);
        }
        if self.grant_until.is_some_and(|until| until <= now) {
            return Err(Failure::Denied);
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Status {
    Connecting,
    Following,
    Reconnecting,
    Unsupported,
    Ended,
}

impl Status {
    fn name(self) -> &'static str {
        match self {
            Self::Connecting => "connecting",
            Self::Following => "following",
            Self::Reconnecting => "reconnecting",
            Self::Unsupported => "unsupported",
            Self::Ended => "ended",
        }
    }

    fn over(self) -> bool {
        matches!(self, Self::Unsupported | Self::Ended)
    }
}

/// The own message of a running send.
struct Own {
    serial: u64,
    request: Zeroizing<String>,
    started: bool,
    /// `None` is unknown and never the first place.
    position: Option<NonZeroU16>,
}

/// Provisional state for the page. It is never stored, cached or logged and
/// carries no receipt.
struct Reading {
    reply: LiveReply,
    status: Status,
    /// The last connection allowed this device to stop and withdraw.
    control: bool,
    connected: bool,
    own: Option<Own>,
    serial: u64,
    /// Rises whenever the saved history has news.
    reload: u64,
    /// Newest message of the page beside the view, if one was loaded, or the
    /// newest one a frame has reported since.
    known: Option<harw_types::ItemId>,
    asked: Instant,
    checked: Instant,
}

impl Reading {
    fn new(known: Option<harw_types::ItemId>) -> Self {
        Self {
            reply: LiveReply::default(),
            status: Status::Connecting,
            control: false,
            connected: false,
            own: None,
            serial: 0,
            reload: 0,
            known,
            asked: Instant::now(),
            checked: Instant::now(),
        }
    }

    fn adopt(&mut self, events: &[AssistantLiveEvent]) {
        for event in events {
            // The outcome of the own send may have told this end already.
            let ended = self.reply.end().is_some() && self.reply.turn() == event.frame.turn();
            self.reply.apply(&event.frame);
            if let AssistantLiveFrame::Committed {
                assistant_message, ..
            } = &event.frame
            {
                self.known = Some(assistant_message.clone());
            }
            match &event.frame {
                AssistantLiveFrame::Snapshot { head: Some(head) }
                    if self.known.as_ref().is_some_and(|known| known != head) =>
                {
                    self.reload += 1;
                }
                AssistantLiveFrame::Started {
                    request_id: Some(id),
                    ..
                } => {
                    if let Some(own) = &mut self.own
                        && own.request.as_str() == id
                    {
                        own.started = true;
                    }
                }
                AssistantLiveFrame::Committed { .. } | AssistantLiveFrame::Ended { .. }
                    if !ended =>
                {
                    self.reload += 1;
                }
                _ => {}
            }
        }
    }

    /// Ends the shown reply with the certain outcome of the own send, which
    /// usually arrives before the frame. Without this the page would show a
    /// saved reply a second time as unfinished text. The first conversation
    /// version names no message, so there any own reply counts, unless the
    /// frame of this pair was read before.
    fn conclude(&mut self, end: LiveEnd) {
        let known = matches!(&end, LiveEnd::Saved { assistant_message }
            if self.known.as_ref() == Some(assistant_message));
        let own = self.reply.request_id().is_some_and(|id| {
            let own = self.own.as_ref();
            own.is_none_or(|own| own.request.as_str() == id)
        });
        if own && !known && self.reply.running() {
            self.reply.conclude(end);
            self.reload += 1;
        }
    }

    /// The position is gone, and with it the text that belongs to it.
    fn restart(&mut self) {
        self.reply.clear();
        self.reload += 1;
    }

    fn close(&mut self, status: Status) {
        self.reply.clear();
        self.connected = false;
        self.control = false;
        if self.status != Status::Unsupported {
            self.status = status;
        }
    }

    /// The own message whose place in the queue matters now.
    fn waiting(&self) -> Option<&Own> {
        self.own.as_ref().filter(|own| !own.started)
    }

    /// The control on exactly the shown state, or its certain outcome.
    fn stop(&self, turn: &str) -> std::result::Result<Zeroizing<String>, &'static str> {
        let shown = self.reply.turn().filter(|_| self.reply.running());
        self.reply
            .request_id()
            .filter(|_| shown.map(NonZeroU64::get) == turn.parse().ok() && shown.is_some())
            .map(|id| Zeroizing::new(id.to_owned()))
            .ok_or("not_running")
    }

    fn withdraw(&self, message: &str) -> std::result::Result<Zeroizing<String>, &'static str> {
        match &self.own {
            Some(own) if own.serial.to_string() == message => {
                if own.started {
                    Err("already_started")
                } else {
                    Ok(own.request.clone())
                }
            }
            _ => Err("unknown"),
        }
    }

    fn json(&self, view: &str, revision: u64) -> Value {
        let turn = self.reply.turn().map(|turn| {
            let (state, saved) = match self.reply.end() {
                None => ("writing", None),
                Some(LiveEnd::Saved { assistant_message }) => {
                    ("saved", Some(assistant_message.as_str()))
                }
                Some(LiveEnd::Stopped) => ("stopped", None),
                Some(LiveEnd::Failed) => ("failed", None),
                Some(LiveEnd::Refresh) => ("refresh", None),
            };
            json!({"id":turn.to_string(), "own":self.reply.request_id().is_some(),
                "text":self.reply.text(), "gap":self.reply.gap(), "state":state, "saved":saved})
        });
        let waiting = self
            .waiting()
            .map(|own| json!({"message":own.serial.to_string(), "position":own.position}));
        json!({"view":view, "revision":revision, "status":self.status.name(),
            "reload":self.reload, "can_control":self.connected && self.control,
            "turn":turn, "waiting":waiting})
    }
}

enum Asked {
    Stop,
    Withdraw,
}

/// One request of the page. Without an answer its outcome is unknown.
struct Control {
    asked: Asked,
    request: Zeroizing<String>,
    answer: oneshot::Sender<&'static str>,
}

/// The live view of one selection. Only the session owns it; its reader and
/// the waiting page requests hold it for a moment at a time.
struct Follow {
    scope: Scope,
    source: Arc<PinnedSource>,
    envelope: Value,
    reading: StateLock<Reading>,
    revision: watch::Sender<u64>,
    /// Commands that need the second connection of this device now.
    needed: watch::Sender<i32>,
    /// Whether the reader holds or opens a connection.
    open: watch::Sender<bool>,
    controls: mpsc::Sender<Control>,
}

impl Follow {
    fn reading(&self) -> MutexGuard<'_, Reading> {
        self.reading.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn change(&self, change: impl FnOnce(&mut Reading)) {
        change(&mut *self.reading());
        self.revision.send_modify(|revision| *revision += 1);
    }

    fn queues(&self) -> bool {
        let reading = self.reading();
        reading.control && !reading.status.over()
    }

    fn state(&self) -> Value {
        // The older revision only makes the page ask once more.
        let revision = *self.revision.borrow();
        self.reading().json(&self.scope.view, revision)
    }

    /// The ordinary envelope of this selection with current deadlines.
    fn reply(&self, data: Value) -> Value {
        let left = |until: Instant| until.saturating_duration_since(Instant::now());
        let mut value = self.envelope.clone();
        value["expires_in"] = json!(left(self.scope.expires).as_secs());
        if let Some(until) = self.scope.grant_until
            && let Some(grant) = value["view"].get_mut("grant_ms")
        {
            *grant = json!(left(until).as_millis());
        }
        value["data"] = data;
        value
    }
}

/// Keeps the reader away while a command uses both connections.
pub(super) struct Room(Weak<Follow>);

impl Drop for Room {
    fn drop(&mut self) {
        if let Some(follow) = self.0.upgrade() {
            follow.needed.send_modify(|needed| *needed -= 1);
        }
    }
}

/// Readmits the reader beside the one conversation visit of a send.
struct Lift(Weak<Follow>);

impl Lift {
    fn new(follow: &Arc<Follow>) -> Self {
        follow.needed.send_modify(|needed| *needed -= 1);
        Self(Arc::downgrade(follow))
    }
}

impl Drop for Lift {
    fn drop(&mut self) {
        if let Some(follow) = self.0.upgrade() {
            follow.needed.send_modify(|needed| *needed += 1);
        }
    }
}

/// The own message exists for the page only as long as its send runs.
struct OwnSend {
    follow: Weak<Follow>,
    serial: u64,
}

impl OwnSend {
    fn new(follow: &Arc<Follow>, request: &str) -> Self {
        let mut serial = 0;
        follow.change(|reading| {
            reading.serial += 1;
            serial = reading.serial;
            reading.own = Some(Own {
                serial,
                request: Zeroizing::new(request.to_owned()),
                started: false,
                position: None,
            });
        });
        Self {
            follow: Arc::downgrade(follow),
            serial,
        }
    }
}

impl Drop for OwnSend {
    fn drop(&mut self) {
        if let Some(follow) = self.follow.upgrade() {
            follow.change(|reading| {
                let _ = reading.own.take_if(|own| own.serial == self.serial);
            });
        }
    }
}

/// Starts the live view of the selection. Only this operation runs as an
/// ordinary command; [`LiveDoor`] answers the others beside one.
pub(super) fn open_live(session: &mut Session, operation: Value) -> Result<Value> {
    let LiveOperation::Open {} = live_operation(operation)? else {
        return Err(Failure::Invalid);
    };
    let view = session.selection.presentation().ok_or(Failure::Changed)?;
    let mut selection = PersonalUiaSelection::default();
    selection
        .select(view.clone())
        .map_err(|_| Failure::Denied)?;
    let mut envelope = session.envelope(Value::Null);
    envelope["inbox_alert_ms"] = Value::Null;
    if let Some(avatar) = envelope["view"].get_mut("avatar_png") {
        *avatar = Value::Null;
    }
    let (controls, asked) = mpsc::channel(1);
    let (needed, paused) = watch::channel(0);
    let follow = Arc::new(Follow {
        scope: Scope {
            view: token()?,
            viewer: Viewer {
                cookie: session.cookie.clone(),
                csrf: session.csrf.clone(),
                origin: session.binding.origin.clone(),
                uid: session.uid,
                gid: session.gid,
                principal: session.principal.clone(),
                tenant: session.tenant.clone(),
            },
            selected: session.selected.clone().ok_or(Failure::Changed)?,
            expires: session.expires,
            grant_until: session.grant_until,
        },
        source: Arc::clone(&session.source),
        envelope,
        reading: StateLock::new(Reading::new(session.chat.latest.clone())),
        revision: watch::channel(1).0,
        needed,
        open: watch::channel(false).0,
        controls,
    });
    let pump = Pump {
        follow: Arc::downgrade(&follow),
        client: Arc::clone(&session.client),
        selection,
        needed: paused,
        controls: asked,
        cursor: None,
    };
    let until = session
        .grant_until
        .map_or(session.expires, |until| until.min(session.expires));
    tokio::spawn(pump.run(session.alive.subscribe(), until));
    let state = follow.state();
    session.chat.follow = Some(follow);
    Ok(state)
}

/// Answers a waiting page while a command holds the session.
#[derive(Clone, Default)]
pub(super) struct LiveDoor(Arc<StateLock<Weak<Follow>>>);

impl LiveDoor {
    /// Follows the owner after each command. A dropped view is gone at once.
    pub(super) fn publish(&self, chat: &Chat) {
        let next = chat.follow.as_ref().map_or_else(Weak::new, Arc::downgrade);
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = next;
    }

    fn follow(&self) -> Option<Arc<Follow>> {
        let guard = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        guard.upgrade()
    }

    /// A device has two connections to its assistant. The reader closes its
    /// own one until the returned guard is dropped.
    pub(super) async fn make_room(&self) -> Room {
        let Some(follow) = self.follow() else {
            return Room(Weak::new());
        };
        follow.needed.send_modify(|needed| *needed += 1);
        let room = Room(Arc::downgrade(&follow));
        let mut open = follow.open.subscribe();
        drop(follow);
        let closed = async {
            let _ = open.wait_for(|open| !open).await;
        };
        let _ = tokio::time::timeout(Duration::from_secs(1), closed).await;
        room
    }

    /// `None` leaves the request to the ordinary path. A live request never
    /// ends the login: the next ordinary command decides about it.
    pub(super) async fn answer(
        &self,
        session: &Mutex<Option<Session>>,
        home: &Path,
        access: &BrowserAccess,
        request: &AssistantRequest,
    ) -> Option<Result<Value>> {
        let Command::Domain {
            domain: AssistantDomain::Live,
            operation,
        } = &request.command
        else {
            return None;
        };
        let operation = match live_operation(operation.clone()) {
            Ok(operation) => operation,
            Err(error) => return Some(Err(error)),
        };
        let selected = request.selection.as_ref();
        if let LiveOperation::Open {} = operation {
            // Opening again must not reset an open form of this page.
            let follow = self.follow()?;
            if follow.reading().status.over() {
                return None;
            }
            admit(&follow, session, home, access, selected, None)
                .await
                .ok()?;
            return Some(Ok(follow.reply(follow.state())));
        }
        let Some(follow) = self.follow() else {
            return Some(Err(Failure::Changed));
        };
        Some(operate(follow, session, home, access, selected, operation).await)
    }
}

/// Every check of one page request. The pairing store is read only under the
/// session mutex; a running command makes the same check itself.
async fn admit(
    follow: &Follow,
    session: &Mutex<Option<Session>>,
    home: &Path,
    access: &BrowserAccess,
    selected: Option<&String>,
    view: Option<&str>,
) -> Result<()> {
    if access.code.is_some() {
        return Err(Failure::Review);
    }
    let viewer = Viewer::of(access);
    follow.scope.check(viewer.as_ref(), selected, view)?;
    discovery::verify(&follow.source)
        .await
        .map_err(|_| Failure::Expired)?;
    let due = {
        let mut reading = follow.reading();
        reading.asked = Instant::now();
        reading.checked.elapsed() >= RECHECK
    };
    if due && let Ok(guard) = session.try_lock() {
        let current = guard.as_ref().is_some_and(|session| {
            session.matches(access, false)
                && session.selected.as_ref() == Some(&follow.scope.selected)
                && session.binding.current(home)
        });
        if !current {
            return Err(Failure::Expired);
        }
        follow.reading().checked = Instant::now();
    }
    Ok(())
}

async fn operate(
    follow: Arc<Follow>,
    session: &Mutex<Option<Session>>,
    home: &Path,
    access: &BrowserAccess,
    selected: Option<&String>,
    operation: LiveOperation,
) -> Result<Value> {
    let (view, asked) = match operation {
        LiveOperation::Open {} => return Err(Failure::Invalid),
        LiveOperation::Next { view, after } => {
            admit(&follow, session, home, access, selected, Some(&view)).await?;
            let mut revision = follow.revision.subscribe();
            let waiting = Arc::downgrade(&follow);
            // A waiting page must not keep a retired view.
            drop(follow);
            if *revision.borrow() == after {
                let news = async {
                    let _ = revision.wait_for(|revision| *revision != after).await;
                };
                if tokio::time::timeout(PAGE_WAIT, news).await.is_ok() {
                    tokio::time::sleep(COLLECT).await;
                }
            }
            let follow = waiting.upgrade().ok_or(Failure::Changed)?;
            admit(&follow, session, home, access, selected, Some(&view)).await?;
            return Ok(follow.reply(follow.state()));
        }
        LiveOperation::Stop { view, turn } => (view, (Asked::Stop, turn)),
        LiveOperation::Withdraw { view, message } => (view, (Asked::Withdraw, message)),
    };
    admit(&follow, session, home, access, selected, Some(&view)).await?;
    let request = {
        let reading = follow.reading();
        if reading.status.over() || !reading.control {
            return Err(Failure::Changed);
        }
        match &asked.0 {
            Asked::Stop => reading.stop(&asked.1),
            Asked::Withdraw => reading.withdraw(&asked.1),
        }
    };
    let request = match request {
        Ok(request) => request,
        Err(outcome) => return Ok(follow.reply(json!({"outcome":outcome}))),
    };
    let (answer, outcome) = oneshot::channel();
    let control = Control {
        asked: asked.0,
        request,
        answer,
    };
    // One control at a time. A second one is refused, never queued.
    follow
        .controls
        .try_send(control)
        .map_err(|_| Failure::Busy)?;
    let waiting = Arc::downgrade(&follow);
    drop(follow);
    let outcome = match tokio::time::timeout(PAGE_WAIT, outcome).await {
        Ok(Ok(outcome)) => outcome,
        // Dropped or late: it may have taken effect and is never repeated.
        Ok(Err(_)) | Err(_) => "unknown",
    };
    let follow = waiting.upgrade().ok_or(Failure::Changed)?;
    Ok(follow.reply(json!({"outcome":outcome})))
}

enum Answer {
    Queue(u64, harwness_sdk::Result<AssistantLiveQueue>),
    Control,
}

type Call<'a> = Pin<Box<dyn Future<Output = Answer> + Send + 'a>>;

async fn advance(
    turn: &LiveTurn<'_>,
    after: Option<AssistantLiveCursor>,
) -> harwness_sdk::Result<AssistantLiveProgress> {
    turn.next(after.as_ref()).await
}

async fn answered(call: &mut Option<Call<'_>>) -> Answer {
    match call {
        Some(call) => call.as_mut().await,
        None => std::future::pending().await,
    }
}

async fn control(turn: &LiveTurn<'_>, control: Control) -> Answer {
    let outcome = match control.asked {
        Asked::Stop => match turn.stop(&control.request).await {
            Ok(AssistantStopOutcome::StoppedBeforeCommit) => "stopped",
            Ok(AssistantStopOutcome::AlreadyCommitted { .. }) => "already_saved",
            Ok(AssistantStopOutcome::NotRunning) => "not_running",
            Ok(AssistantStopOutcome::Unknown) | Err(_) => "unknown",
        },
        Asked::Withdraw => match turn.withdraw(&control.request).await {
            Ok(AssistantWithdrawOutcome::Withdrawn) => "withdrawn",
            Ok(AssistantWithdrawOutcome::AlreadyStarted) => "already_started",
            Ok(AssistantWithdrawOutcome::Unknown) | Err(_) => "unknown",
        },
    };
    let _ = control.answer.send(outcome);
    Answer::Control
}

/// Returns `false` once the view is gone.
async fn until_needed(mut needed: watch::Receiver<i32>, wanted: bool) -> bool {
    needed
        .wait_for(|needed| (*needed > 0) == wanted)
        .await
        .is_ok()
}

async fn gone(mut needed: watch::Receiver<i32>) {
    while needed.changed().await.is_ok() {}
}

async fn unasked(follow: Weak<Follow>) {
    loop {
        tokio::time::sleep(UNASKED / 6).await;
        let Some(follow) = follow.upgrade() else {
            return;
        };
        if follow.reading().asked.elapsed() >= UNASKED {
            return;
        }
    }
}

enum Left {
    Needed,
    /// Only the connection. `true` after an answered read.
    Lost(bool),
    Unsupported,
    Ended,
}

fn left(error: SdkError, answered: bool) -> Left {
    match Failure::from(error) {
        // `Busy`: the host may still hold the read of the lost connection.
        Failure::Offline | Failure::Busy => Left::Lost(answered),
        Failure::Unsupported => Left::Unsupported,
        _ => Left::Ended,
    }
}

/// Reads the live view for the page. It shares the client, so it ends with
/// the session, and holds the view only while it changes its state.
struct Pump {
    follow: Weak<Follow>,
    client: Arc<Client>,
    selection: PersonalUiaSelection,
    needed: watch::Receiver<i32>,
    controls: mpsc::Receiver<Control>,
    cursor: Option<AssistantLiveCursor>,
}

impl Pump {
    async fn run(mut self, mut alive: watch::Receiver<()>, until: Instant) {
        let follow = self.follow.clone();
        let needed = self.needed.clone();
        let work = Box::pin(self.work());
        tokio::select! {
            biased;
            _ = alive.changed() => {}
            () = gone(needed) => {}
            () = tokio::time::sleep_until(until.into()) => {}
            () = unasked(follow.clone()) => {}
            () = work => {}
        }
        if let Some(follow) = follow.upgrade() {
            follow.change(|reading| reading.close(Status::Ended));
            follow.open.send_replace(false);
        }
    }

    /// Returns `false` once the view is gone.
    fn tell(&self, change: impl FnOnce(&mut Reading)) -> bool {
        let follow = self.follow.upgrade();
        if let Some(follow) = &follow {
            follow.change(change);
        }
        follow.is_some()
    }

    fn occupy(&self, open: bool) {
        if let Some(follow) = self.follow.upgrade() {
            follow.open.send_replace(open);
        }
    }

    async fn work(&mut self) {
        let mut pause = FIRST_PAUSE;
        loop {
            if !until_needed(self.needed.clone(), false).await {
                return;
            }
            self.occupy(true);
            let needed = until_needed(self.needed.clone(), true);
            let left = tokio::select! {
                biased;
                _ = needed => Left::Needed,
                left = self.visit() => left,
            };
            self.occupy(false);
            match left {
                // The text and its position stay for the next connection.
                Left::Needed => {
                    self.tell(|reading| reading.connected = false);
                    pause = FIRST_PAUSE;
                    continue;
                }
                Left::Lost(answered) => {
                    self.tell(|reading| {
                        reading.connected = false;
                        reading.status = Status::Reconnecting;
                        if let Some(own) = &mut reading.own {
                            own.position = None;
                        }
                    });
                    if answered {
                        pause = FIRST_PAUSE;
                    }
                }
                Left::Unsupported => {
                    self.tell(|reading| reading.close(Status::Unsupported));
                    return;
                }
                Left::Ended => return,
            }
            tokio::time::sleep(pause).await;
            pause = (pause * 2).min(LONGEST_PAUSE);
        }
    }

    /// One connection. The waiting read stays open beside a control, because
    /// dropping it would end the connection.
    async fn visit(&mut self) -> Left {
        let turn = match self.client.open_live_turn(&self.selection, None).await {
            Ok(Some(turn)) => turn,
            Ok(None) => return Left::Unsupported,
            Err(error) => return left(error, false),
        };
        let allowed = turn.can_control();
        self.tell(|reading| {
            reading.status = Status::Following;
            reading.connected = true;
            reading.control = allowed;
        });
        let mut answered_once = false;
        let mut poll = Box::pin(advance(&turn, self.cursor.clone()));
        let mut call: Option<Call<'_>> = None;
        let mut placed: Option<Instant> = None;
        let mut tick = tokio::time::interval(FIRST_PAUSE);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let idle = call.is_none();
            tokio::select! {
                read = &mut poll => {
                    match read {
                        Ok(AssistantLiveProgress::Frames { events, cursor }) => {
                            self.cursor = Some(cursor);
                            // An answer without events is no news for a page.
                            if !events.is_empty()
                                && !self.tell(|reading| reading.adopt(&events))
                            {
                                return Left::Ended;
                            }
                        }
                        Ok(AssistantLiveProgress::UseHistory) => {
                            self.cursor = None;
                            self.tell(Reading::restart);
                        }
                        Err(error) => return left(error, answered_once),
                    }
                    answered_once = true;
                    poll.set(advance(&turn, self.cursor.clone()));
                }
                answer = answered(&mut call) => {
                    call = None;
                    if let Answer::Queue(serial, queue) = answer {
                        self.tell(|reading| {
                            let own = reading.own.as_mut().filter(|own| own.serial == serial);
                            if let Some(own) = own {
                                own.position = queue.ok().and_then(|queue| {
                                    let mut rows = queue.waiting.iter();
                                    rows.find(|row| row.request_id == own.request.as_str())
                                        .map(|row| row.position)
                                });
                            }
                        });
                    }
                }
                Some(asked) = self.controls.recv(), if idle => {
                    // Nobody waits any more, and the page was told `unknown`.
                    if !asked.answer.is_closed() {
                        call = Some(Box::pin(control(&turn, asked)));
                    }
                }
                _ = tick.tick(), if idle && allowed => {
                    let waiting = self.follow.upgrade().and_then(|follow| {
                        follow.reading().waiting().map(|own| own.serial)
                    });
                    let turn = &turn;
                    match waiting {
                        Some(serial) if placed.is_none_or(|at| at.elapsed() >= QUEUE_INTERVAL) => {
                            placed = Some(Instant::now());
                            call = Some(Box::pin(async move {
                                Answer::Queue(serial, turn.queue().await)
                            }));
                        }
                        Some(_) => {}
                        None => placed = None,
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIRST: NonZeroU64 = NonZeroU64::MIN;

    fn viewer() -> Viewer {
        Viewer {
            cookie: "cookie".into(),
            csrf: "csrf".into(),
            origin: "https://harw.example".into(),
            uid: 1000,
            gid: 1000,
            principal: "owner".into(),
            tenant: None,
        }
    }

    fn scope() -> Scope {
        Scope {
            view: "view".into(),
            viewer: viewer(),
            selected: "selected".into(),
            expires: Instant::now() + Duration::from_secs(60),
            grant_until: None,
        }
    }

    fn frames(frames: Vec<AssistantLiveFrame>) -> Vec<AssistantLiveEvent> {
        (1..)
            .filter_map(NonZeroU64::new)
            .zip(frames)
            .map(|(sequence, frame)| AssistantLiveEvent { sequence, frame })
            .collect()
    }

    fn own(started: bool) -> Own {
        Own {
            serial: 3,
            request: Zeroizing::new("secret-request".into()),
            started,
            position: None,
        }
    }

    #[test]
    fn operations_are_strict() {
        for valid in [
            json!({"op":"open"}),
            json!({"op":"next","view":"v","after":0}),
            json!({"op":"stop","view":"v","turn":"1"}),
            json!({"op":"withdraw","view":"v","message":"1"}),
        ] {
            assert!(live_operation(valid).is_ok());
        }
        for invalid in [
            json!({"op":"open","view":"v"}),
            json!({"op":"next","view":"v"}),
            json!({"op":"next","view":"v","after":-1}),
            json!({"op":"stop","view":"v","turn":"1","request_id":"x"}),
            json!({"op":"send","view":"v"}),
            Value::Null,
        ] {
            assert!(matches!(live_operation(invalid), Err(Failure::Invalid)));
        }
    }

    #[test]
    fn a_page_reads_only_its_own_current_view() {
        let selected = "selected".to_owned();
        let other = "other".to_owned();
        let proof = viewer();
        let check = |scope: &Scope, viewer: &Viewer, selected: &String, view: &str| {
            scope.check(Some(viewer), Some(selected), Some(view))
        };
        assert!(check(&scope(), &proof, &selected, "view").is_ok());
        for wrong in [
            Viewer {
                cookie: "x".into(),
                ..viewer()
            },
            Viewer {
                csrf: "x".into(),
                ..viewer()
            },
            Viewer { uid: 0, ..viewer() },
        ] {
            assert!(matches!(
                check(&scope(), &wrong, &selected, "view"),
                Err(Failure::Login)
            ));
        }
        assert!(matches!(
            scope().check(None, Some(&selected), Some("view")),
            Err(Failure::Login)
        ));
        for (selected, view) in [(&other, "view"), (&selected, "older")] {
            assert!(matches!(
                check(&scope(), &proof, selected, view),
                Err(Failure::Changed)
            ));
        }
        let ended = Scope {
            grant_until: Some(Instant::now()),
            ..scope()
        };
        assert!(matches!(
            check(&ended, &proof, &selected, "view"),
            Err(Failure::Denied)
        ));
        let expired = Scope {
            expires: Instant::now(),
            ..scope()
        };
        assert!(matches!(
            check(&expired, &proof, &selected, "view"),
            Err(Failure::Expired)
        ));
    }

    #[test]
    fn the_page_never_learns_a_request_identity_or_an_invented_place() {
        let mut reading = Reading::new(None);
        reading.own = Some(own(false));
        let state = reading.json("view", 7);
        assert_eq!(state["waiting"], json!({"message":"3","position":null}));
        assert_eq!(state["can_control"], json!(false));
        reading.adopt(&frames(vec![
            AssistantLiveFrame::Started {
                turn: FIRST,
                request_id: Some("secret-request".into()),
            },
            AssistantLiveFrame::Delta {
                turn: FIRST,
                offset: 0,
                text: "Half".into(),
            },
        ]));
        let state = reading.json("view", 8);
        assert!(state["waiting"].is_null());
        assert_eq!(state["turn"]["text"], json!("Half"));
        assert_eq!(state["turn"]["own"], json!(true));
        assert!(!state.to_string().contains("secret-request"));
    }

    #[test]
    fn a_control_applies_only_to_the_shown_message() {
        let mut reading = Reading::new(None);
        assert_eq!(reading.stop("1").err(), Some("not_running"));
        assert_eq!(reading.withdraw("3").err(), Some("unknown"));
        reading.own = Some(own(false));
        assert!(reading.withdraw("3").is_ok() && reading.withdraw("2").is_err());
        reading.adopt(&frames(vec![AssistantLiveFrame::Started {
            turn: FIRST,
            request_id: Some("secret-request".into()),
        }]));
        assert_eq!(reading.withdraw("3").err(), Some("already_started"));
        assert!(reading.stop("1").is_ok());
        for wrong in ["2", "0", "", "x"] {
            assert_eq!(reading.stop(wrong).err(), Some("not_running"));
        }
        // The reply to a message of another device is only shown.
        reading.adopt(&frames(vec![AssistantLiveFrame::Started {
            turn: FIRST.saturating_add(1),
            request_id: None,
        }]));
        assert_eq!(reading.stop("2").err(), Some("not_running"));
    }

    #[test]
    fn a_known_outcome_ends_the_own_reply_before_its_frame() {
        let started = |turn, id: &str| AssistantLiveFrame::Started {
            turn,
            request_id: Some(id.into()),
        };
        let delta = |offset, text: &str| AssistantLiveFrame::Delta {
            turn: FIRST,
            offset,
            text: text.into(),
        };
        let committed = || AssistantLiveFrame::Committed {
            turn: FIRST,
            user_message: harw_types::ItemId::from_str("question"),
            assistant_message: harw_types::ItemId::from_str("answer"),
        };
        let saved = || LiveEnd::Saved {
            assistant_message: harw_types::ItemId::from_str("answer"),
        };
        let mut reading = Reading::new(None);
        reading.own = Some(own(false));
        reading.adopt(&frames(vec![
            started(FIRST, "secret-request"),
            delta(0, "Half"),
        ]));
        reading.conclude(saved());
        reading.adopt(&frames(vec![delta(4, " more"), committed()]));
        let state = reading.json("view", 1);
        assert_eq!(state["turn"]["state"], json!("saved"));
        assert_eq!(state["turn"]["saved"], json!("answer"));
        assert_eq!(state["turn"]["text"], json!("Half"));
        // The late frame tells the page nothing new.
        assert_eq!(state["reload"], json!(1));

        // Another own message is not ended by this outcome.
        let mut other = Reading::new(None);
        other.own = Some(own(false));
        other.adopt(&frames(vec![started(FIRST, "other-request")]));
        other.conclude(LiveEnd::Stopped);
        assert_eq!(other.json("view", 1)["turn"]["state"], json!("writing"));

        // Without a name, a pair whose frame was read ends no later reply.
        let mut first = Reading::new(None);
        first.adopt(&frames(vec![
            started(FIRST, "first-version"),
            committed(),
            started(FIRST.saturating_add(1), "next"),
        ]));
        first.conclude(saved());
        assert_eq!(first.json("view", 1)["turn"]["state"], json!("writing"));
    }

    #[test]
    fn every_end_and_every_lost_position_asks_for_the_history() {
        let mut reading = Reading::new(Some(harw_types::ItemId::from_str("known")));
        let head = |id: &str| AssistantLiveFrame::Snapshot {
            head: Some(harw_types::ItemId::from_str(id)),
        };
        reading.adopt(&frames(vec![head("known")]));
        assert_eq!(reading.reload, 0);
        reading.adopt(&frames(vec![head("newer")]));
        assert_eq!(reading.reload, 1);
        reading.adopt(&frames(vec![AssistantLiveFrame::Committed {
            turn: FIRST,
            user_message: harw_types::ItemId::from_str("question"),
            assistant_message: harw_types::ItemId::from_str("answer"),
        }]));
        let state = reading.json("view", 1);
        assert_eq!(state["reload"], json!(2));
        assert_eq!(state["turn"]["saved"], json!("answer"));
        reading.restart();
        let state = reading.json("view", 2);
        assert_eq!(state["reload"], json!(3));
        assert!(state["turn"].is_null());
        reading.close(Status::Unsupported);
        reading.close(Status::Ended);
        assert_eq!(reading.json("view", 3)["status"], json!("unsupported"));
    }
}
