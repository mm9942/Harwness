//! A browser receives opaque page, continuation and newest-page handles.
//! None of these is a carrier cursor, submit proof or authenticated receipt.

use std::{collections::HashMap, num::NonZeroU16};

use harwness_sdk::{
    AssistantHistoryCursor, AssistantHistoryMessage, AssistantHistoryPartCursor,
    AssistantHistoryRole, AssistantHistoryVisit, AssistantSubmissionError, AssistantSubmitOutcome,
    AssistantSubmitReceipt, AssistantSubmitStatus,
};

use super::pairing::recovery::{Checkpoint, Delivery};
use super::{Client, Failure, PersonalUiaSelection, Result, Value, json, token};
use zeroize::Zeroizing;

#[derive(Default)]
pub(super) struct Chat {
    page: Option<Page>,
    head: Option<(String, blake3::Hash)>,
    // Position and proof only, never the displayed transcript or a search
    // grant. A suggestion must revisit the identical page before each step.
    page_index: usize,
    displayed: HashMap<String, (usize, blake3::Hash)>,
    latest: Option<harw_types::ItemId>,
    receipt: Option<AssistantSubmitReceipt>,
    checkpoint: Option<Checkpoint>,
    pending: bool,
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
        if self.pending || self.head.as_ref().is_none_or(|(token, _)| token != head) {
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
            self.head = Some((token()?, version));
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
                "opening":opening,"recorded_at":time, "truncated":msg.truncated, "more":more}),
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
        Ok(json!({"messages":messages, "older":older, "head":self.head.as_ref().map(|(k,_)| k)}))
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
        let (_, newest) = self
            .head
            .as_ref()
            .filter(|(token, _)| token == head && !self.pending)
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
            if index == 0 && stamp != *newest {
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
        text: &str,
        head: &str,
        delivery: Option<Delivery>,
        current: impl Fn() -> bool,
    ) -> Result<Value> {
        if self.pending {
            return Err(Failure::Unknown);
        }
        let (_, seen) = self
            .head
            .take()
            .filter(|(token, _)| token == head)
            .ok_or(Failure::Refresh)?;
        self.page = None;
        let mut chat = client.open_conversation(selected).await?;
        let observed = chat.observed_page(None, limit()).await?;
        if !observed.page.can_submit
            || digest(
                &observed.page.history.messages,
                observed.recorded_at.as_deref(),
            )? != seen
        {
            return Err(Failure::Refresh);
        }
        let intent = chat.prepare_submit(text).map_err(submission)?;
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
            Ok(AssistantSubmitOutcome::Completed { .. }) => {
                self.complete()?;
                Ok(json!({"delivery":"completed"}))
            }
            Ok(AssistantSubmitOutcome::RefreshRequired) => {
                if self
                    .receipt
                    .as_ref()
                    .is_some_and(AssistantSubmitReceipt::is_recoverable)
                {
                    Err(Failure::Unknown)
                } else {
                    Err(Failure::Denied)
                }
            }
            Err(error) => {
                // The SDK reserves Err for pre-dispatch refusal. All
                // ambiguous attempts use RefreshRequired above.
                self.complete()?;
                self.receipt = None;
                Err(submission(error))
            }
        }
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
