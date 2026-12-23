//! History and text continuations are connection-local. Reopening an item
//! walks a bounded, freshly authorized snapshot by exact message ID.

use std::{
    collections::{HashMap, HashSet},
    num::NonZeroU16,
};

use harw_tui::hosted::personal::used_tools_text;
use harwness_sdk::{
    AssistantHistoryMessage as Message, AssistantHistoryObservation,
    AssistantHistoryPageWithParts as Page, AssistantHistoryRole, AssistantHistoryVisit,
    AssistantUsedTool, MAX_ASSISTANT_HISTORY_PAGE_MESSAGES,
};
use serde_json::json;

use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest, selection_review,
};

const GAP: &str =
    "Die Nachricht liegt außerhalb des sichtbaren Rückblicks. Neueste Seite erneut laden.";
const MAX_PAGES: usize = 64;

pub(super) fn page_size() -> Result<NonZeroU16, String> {
    NonZeroU16::new(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES).ok_or_else(|| CHANGED.into())
}

pub(super) struct Visit {
    reader: AssistantHistoryVisit,
    page: Page,
    seen: HashSet<String>,
    parts: Vec<u16>,
    recorded: HashMap<String, String>,
    /// Only for the newest page. A missing entry is unknown.
    tools: HashMap<String, Vec<AssistantUsedTool>>,
}

// The visit may later select one item or display further parts. Key each
// observation once by immutable message ID before changing page positions.
pub(super) fn record_times(
    messages: &[Message],
    times: Option<Vec<jiff::Timestamp>>,
) -> Result<HashMap<String, String>, String> {
    let Some(times) = times else {
        return Ok(HashMap::new());
    };
    if times.len() != messages.len() {
        return Err(CHANGED.into());
    }
    Ok(messages
        .iter()
        .zip(times)
        .map(|(message, time)| (message.id.as_str().to_owned(), time.to_string()))
        .collect())
}

impl Visit {
    pub(super) fn complete_item(&self) -> bool {
        self.parts.as_slice() == [1]
            && matches!(self.page.continuations.as_slice(), [None])
            && self.page.messages.len() == 1
    }

    pub(super) fn latest(&self) -> &[Message] {
        &self.page.messages
    }

    fn record(&mut self, observation: AssistantHistoryObservation) -> Result<(), String> {
        let AssistantHistoryObservation { page, recorded_at } = observation;
        if page.messages.len() != page.continuations.len()
            || self.seen.len() + page.messages.len()
                > MAX_PAGES * usize::from(MAX_ASSISTANT_HISTORY_PAGE_MESSAGES)
            || page
                .messages
                .iter()
                .any(|message| !self.seen.insert(message.id.as_str().to_owned()))
        {
            return Err(GAP.into());
        }
        self.recorded = record_times(&page.messages, recorded_at)?;
        self.parts = vec![1; page.messages.len()];
        self.page = page;
        Ok(())
    }

    async fn back(&mut self, chat: &Chat) -> Result<(), String> {
        let cursor = self.page.next.as_ref().ok_or(GAP)?;
        chat.verify().await?;
        let page = self
            .reader
            .observed_page(&chat.selection, Some(cursor), page_size()?)
            .await
            .map_err(|_| UNAVAILABLE)?;
        chat.verify().await?;
        self.record(page)
    }

    async fn continue_item(&mut self, chat: &Chat, index: usize) -> Result<(), String> {
        let cursor = self
            .page
            .continuations
            .get(index)
            .and_then(Option::as_ref)
            .ok_or(GAP)?;
        chat.verify().await?;
        let part = self
            .reader
            .part(&chat.selection, cursor)
            .await
            .map_err(|_| UNAVAILABLE)?;
        chat.verify().await?;
        let previous = self.page.messages.get(index).ok_or(GAP)?;
        if previous.id != part.message.id || previous.role != part.message.role {
            return Err(CHANGED.into());
        }
        self.page.messages[index] = part.message;
        self.page.continuations[index] = part.next;
        self.parts[index] = self.parts[index].checked_add(1).ok_or(GAP)?;
        Ok(())
    }

    async fn find(&mut self, chat: &Chat, id: &str, before: bool) -> Result<(), String> {
        for _ in 0..MAX_PAGES {
            if let Some(position) = self
                .page
                .messages
                .iter()
                .position(|row| row.id.as_str() == id)
            {
                if before {
                    if position == 0 {
                        return self.back(chat).await;
                    }
                    self.page.messages.truncate(position);
                    self.page.continuations.truncate(position);
                    self.parts.truncate(position);
                } else {
                    self.page.messages = vec![self.page.messages.remove(position)];
                    self.page.continuations = vec![self.page.continuations.remove(position)];
                    self.parts = vec![1];
                    self.page.next = None;
                }
                return Ok(());
            }
            self.back(chat).await?;
        }
        Err(GAP.into())
    }
}

fn origin(message: &Message) -> &'static str {
    match message.role {
        AssistantHistoryRole::User => "user",
        AssistantHistoryRole::Assistant
            if harw_protocol::uia::is_personal_interaction_item_id(&message.id) =>
        {
            "initiative"
        }
        AssistantHistoryRole::Assistant => "assistant",
    }
}

pub(super) fn continuity(messages: &[Message], previous: Option<&str>) -> &'static str {
    let Some(previous) = previous else {
        return "initial";
    };
    match messages
        .iter()
        .position(|message| message.id.as_str() == previous)
    {
        Some(index) if index + 1 == messages.len() => "unchanged",
        Some(_) => "advanced",
        None => "gap",
    }
}

impl Chat {
    pub(super) fn page_review(&self, messages: &[Message]) -> Result<String, String> {
        let review = (
            "harw.cli.personal.latest.v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            self.permissions.as_ref().map(|p| p.grant_revision),
            messages,
        );
        match self.thread() {
            // The digest of the main conversation stays as it is.
            None => digest(&review),
            Some(thread) => digest(&(review, thread)),
        }
    }

    pub(super) async fn history(
        &mut self,
        before: Option<&str>,
        item: Option<&str>,
        part: Option<u16>,
    ) -> Result<Report, String> {
        // The first history version knows only the main conversation.
        if before.is_none() && item.is_none() && part.is_none() && self.thread().is_some() {
            return Box::pin(self.thread_latest()).await;
        }
        self.require(Capability::ReadConversation)?;
        self.history = None;
        self.inbox_snapshot = None;
        self.verify().await?;
        let reader = self
            .client
            .open_history_visit(&self.selection)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let first = reader
            .observed_page(&self.selection, None, page_size()?)
            .await
            .map_err(|_| UNAVAILABLE)?;
        self.verify().await?;
        let mut visit = Visit {
            reader,
            page: Page {
                messages: Vec::new(),
                continuations: Vec::new(),
                next: None,
            },
            seen: HashSet::new(),
            parts: Vec::new(),
            recorded: HashMap::new(),
            tools: if before.is_none() && item.is_none() {
                self.used_tools().await
            } else {
                HashMap::new()
            },
        };
        self.verify().await?;
        visit.record(first)?;
        if let Some(id) = before.or(item) {
            visit.find(self, id, before.is_some()).await?;
        }
        if let Some(part) = part {
            for _ in 1..part {
                visit.continue_item(self, 0).await?;
            }
        }
        let latest = before.is_none() && item.is_none();
        let mut writable = latest
            && self.require(Capability::SendMessage).is_ok()
            && self.store.state().current()?.pending.is_none();
        if writable && self.permissions.is_none() {
            // Older peers have no permission projection. Only offer the
            // composer after a separate carrier grants a newest-page proof.
            let check = self.client.open_conversation(&self.selection).await;
            writable = if let Ok(mut check) = check {
                self.verify().await?;
                let page = check
                    .page(None, page_size()?)
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                self.verify().await?;
                page.can_submit && page.history.messages == visit.page.messages
            } else {
                false
            };
        }
        let inbox = if latest { self.unread().await? } else { None };
        let mut report = self.display(visit, latest, writable, None)?;
        if latest && let Some(visit) = &self.history {
            let newest = super::slots::copied(
                &visit.page.messages,
                &visit.page.continuations,
                &visit.recorded,
            );
            self.keep_copy(&mut report, newest);
        }
        if let Some(inbox) = inbox {
            self.badge(&mut report, &inbox)?;
            self.inbox_snapshot = Some(inbox);
        }
        Ok(report)
    }

    pub(super) async fn older(&mut self) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let mut visit = self.history.take().ok_or(GAP)?;
        visit.back(self).await?;
        self.display(visit, false, false, None)
    }

    pub(super) async fn more(&mut self, index: usize) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let mut visit = self.history.take().ok_or(GAP)?;
        visit.continue_item(self, index).await?;
        self.display(visit, false, false, Some(index))
    }

    /// The first history version does not carry the tools. A server without
    /// the second one leaves them unknown.
    async fn used_tools(&self) -> HashMap<String, Vec<AssistantUsedTool>> {
        let Ok(limit) = page_size() else {
            return HashMap::new();
        };
        let Ok(mut second) = self.client.open_conversation_v2(&self.selection).await else {
            return HashMap::new();
        };
        let Ok(page) = second.page(None, None, limit).await else {
            return HashMap::new();
        };
        page.messages
            .into_iter()
            .filter_map(|row| Some((row.id.as_str().to_owned(), row.tools?)))
            .collect()
    }

    fn display(
        &mut self,
        visit: Visit,
        latest: bool,
        writable: bool,
        fragment: Option<usize>,
    ) -> Result<Report, String> {
        let messages = &visit.page.messages;
        let slot = self.store.state().current()?;
        let continuity = if latest {
            continuity(messages, slot.anchor.as_deref())
        } else {
            "replay"
        };
        let review = if writable {
            Some(self.page_review(messages)?)
        } else {
            None
        };
        let next = if visit.page.next.is_some() {
            messages.first().map(|message| message.id.as_str())
        } else {
            None
        };
        let mut details = vec![];
        let mut data = Vec::new();
        let mut report = self.report(
            self.label("personal.conversation", "Conversation"),
            json!({}),
        )?;
        let view = &mut report.view;
        view.latest = latest;
        view.submit_review = review.clone();
        view.older = next.is_some();
        if continuity == "gap" {
            view.rows.push(
                self.label(
                    "personal.gap",
                    "Your previous position is outside this page. F6 loads older messages.",
                )
                .into(),
            );
        }
        if messages.is_empty() {
            view.rows.push(
                self.label("personal.empty", "No visible messages yet.")
                    .into(),
            );
        }
        for (index, message) in messages.iter().enumerate() {
            if fragment.is_some_and(|wanted| wanted != index) {
                continue;
            }
            let role = origin(message);
            let name = match role {
                "user" => self.label("personal.you", "You").into(),
                "initiative" => self.translated(
                    "personal.initiative",
                    "{name} · Reached out",
                    &[("name", &slot.snapshot.display_name)],
                ),
                _ => slot.snapshot.display_name.clone(),
            };
            let recorded_at = visit.recorded.get(message.id.as_str());
            let name = match recorded_at {
                Some(time) => format!("{name} · {time}"),
                None => name,
            };
            let tools = visit.tools.get(message.id.as_str());
            let name = match tools {
                Some(used) => format!("{name} · {}", used_tools_text(self.language, used)),
                None => name,
            };
            let part = visit.parts[index];
            let has_more = visit.page.continuations[index].is_some();
            let marker = if has_more {
                self.label("personal.more", "More parts")
            } else if message.truncated {
                self.label("personal.truncated", "Truncated")
            } else {
                ""
            };
            let marker = if marker.is_empty() {
                String::new()
            } else {
                format!(" · {marker}")
            };
            let label = if part == 1 {
                name
            } else {
                self.translated(
                    "personal.part",
                    "{name} · Part {part}",
                    &[("name", &name), ("part", &part.to_string())],
                )
            };
            let body = if role == "user" {
                self.with_sources(&message.text).replace('\n', "\n    ")
            } else {
                message.text.replace('\n', "\n    ")
            };
            view.rows.push(format!("{label}{marker}  ·  {body}"));
            if role == "initiative" && (fragment.is_some() || index + 1 == messages.len()) {
                view.rows.push(
                    self.label(
                        "outreach.controls",
                        "No reply needed. On the gateway, use harw uia outreach --help to check the reason, pause or mute a topic.",
                    ).into(),
                );
            }
            if has_more {
                details.push(format!(
                    "Weitere Zeichen mit --item {} --part {}",
                    message.id.as_str(),
                    part + 1
                ));
                view.options.push(OptionRow {
                    label: self.translated(
                        "personal.open_part",
                        "Message {item} · Open part {part}",
                        &[
                            ("item", &(index + 1).to_string()),
                            ("part", &(part + 1).to_string()),
                        ],
                    ),
                    command: Command::Continue(index),
                    confirmation: None,
                });
            }
            let note_review = if part == 1 && !has_more && !message.truncated {
                self.note_pick(message).ok()
            } else {
                None
            };
            if let Some(token) = &note_review {
                let excerpt = message
                    .text
                    .chars()
                    .take(72)
                    .collect::<String>()
                    .replace(['\n', '\t'], " ");
                view.note_choices.push(OptionRow {
                    label: format!("{} · {label} · {excerpt}", index + 1),
                    command: Command::SuggestNote {
                        item: message.id.as_str().to_owned(),
                        review: token.clone(),
                        confirm: None,
                    },
                    confirmation: None,
                });
                if messages.len() == 1 {
                    details.push(format!(
                        "Notiz prüfen · suggest-note --item {} --review {token}",
                        message.id.as_str()
                    ));
                } else {
                    details.push(format!(
                        "Nachricht {} · Notizvorschau über history --item {}",
                        index + 1,
                        message.id.as_str()
                    ));
                }
            }
            data.push(json!({
                "id": message.id.as_str(), "origin": role, "text": message.text, "part": part,
                "note_review":note_review,
                "truncated": message.truncated, "has_more": has_more, "recorded_at": recorded_at,
                "tools": tools,
            }));
        }
        if view.submit_review.is_none() && view.status.is_empty() {
            view.status = if latest {
                self.label(
                    "personal.readonly",
                    "You can read this conversation on this device.",
                )
                .into()
            } else {
                self.label("personal.back", "F5 Latest messages").into()
            };
        }
        if !view.note_choices.is_empty() && view.status.is_empty() {
            view.status = self
                .label(
                    "personal.suggestion_pick",
                    "Ctrl+S Choose one message for a note",
                )
                .into();
        }
        if let Some(id) = next {
            details.push(format!("Ältere Beiträge mit --before {id}"));
        }
        if let Some(token) = &review {
            details.push(format!("Zum Senden --review {token}"));
        }
        report.json["data"] = json!({
            "messages": data, "before": next, "review": review, "continuity": continuity,
        });
        if !details.is_empty() {
            report.cli_notes = details;
        }
        if latest && let Some(message) = messages.last() {
            let id = message.id.as_str().to_owned();
            self.store.edit(|state| {
                state.current_mut()?.anchor = Some(id);
                Ok(())
            })?;
        }
        self.history = Some(visit);
        Ok(report)
    }
}
