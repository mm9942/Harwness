//! Files and images of a message. Every visit beside a view is optional. A
//! failed one leaves the files unknown, never zero.

use std::{collections::HashMap, time::Duration};

use harw_protocol::uia::MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS;
use harw_tui::hosted::personal::slots::attachments::{self as tui, Action, FileOffer, LocalFile};
use harw_types::{ItemId, ThreadId};
use harwness_sdk::{
    AssistantAttachmentInfo, AssistantAttachmentMedia, AssistantAttachmentSupport,
    AssistantHistoryAttachment, AssistantRecordedFile,
};
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, artifact, history,
};
use super::{Domain, Handled, Slot};

/// All optional visits beside one view together.
const PROBE_LIMIT: Duration = Duration::from_secs(15);
/// One file has at most 8 MiB and may travel through an onion route.
const READ_LIMIT: Duration = Duration::from_secs(120);
const MAX_TRIES: u8 = 3;
/// Pages of the second conversation version read for one view.
const MAX_PAGES: usize = 8;
/// Characters of a recorded text file on display.
const MAX_TEXT: usize = 16 * 1024;

/// Composer and message function, not listed in the access menu. The server
/// may lack it, which is known only after it was asked.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| {
        chat.require(Capability::ReadConversation).is_ok()
            && chat.attachments.offered != Some(false)
    },
    message: message_rows,
    run,
    ..Slot::HIDDEN
};

/// What one selection knows about files. It is kept in memory only and
/// retired together with the selection. Nothing here has `Debug`.
#[derive(Default)]
pub(in super::super) struct State {
    /// Whether the server has the files visit. `None` until it answered.
    offered: Option<bool>,
    tries: u8,
    /// Only after a visit that may also send.
    offer: Option<FileOffer>,
    /// Files of the user messages that were read. A message that is missing
    /// here is unknown.
    recorded: HashMap<String, Recorded>,
    /// Uploaded files of exactly the next send, taken once by `deliver`.
    pub(in super::super) outgoing: Vec<AssistantAttachmentInfo>,
    /// Uploaded and not used by a message yet.
    pub(in super::super) ready: Vec<(LocalFile, AssistantAttachmentInfo)>,
    /// The message of this attempt may have left this device.
    pub(in super::super) dispatched: bool,
    /// The server certainly accepted nothing of this attempt.
    pub(in super::super) refused: bool,
    /// The selection was retired while `outgoing` waited for its send.
    lost: bool,
}

#[derive(Clone)]
struct Recorded {
    id: ItemId,
    count: u16,
    /// The first files of the message. `count` includes the others.
    files: Vec<AssistantHistoryAttachment>,
}

impl State {
    /// Forgets the selection. Files that wait for their send are lost, and
    /// that send must not continue without them.
    pub(in super::super) fn retire(&mut self) {
        *self = Self {
            lost: self.lost || !self.outgoing.is_empty(),
            dispatched: self.dispatched,
            refused: self.refused,
            ..Self::default()
        };
    }

    /// The files of this send, once. `None` if a retired selection lost them.
    pub(in super::super) fn take_outgoing(&mut self) -> Option<Vec<AssistantAttachmentInfo>> {
        let files = std::mem::take(&mut self.outgoing);
        (!std::mem::take(&mut self.lost)).then_some(files)
    }
}

fn is_user(message: &Value) -> bool {
    message["origin"].as_str() == Some("user")
}

fn file_text(language: harw_config::UiLanguage, file: &AssistantHistoryAttachment) -> String {
    let text = tui::describe_info(language, &file.attachment);
    match file.missing {
        Some(reason) => format!("{text} · {}", tui::missing(language, reason)),
        None => text,
    }
}

/// A named conversation has no files, and a file is only read from the main one.
fn listed<'a>(
    recorded: &'a HashMap<String, Recorded>,
    thread: Option<&ThreadId>,
    id: &str,
) -> Option<&'a Recorded> {
    recorded.get(id).filter(|_| thread.is_none())
}

fn message_rows(chat: &Chat, id: &str) -> Vec<OptionRow> {
    let Some(message) = listed(&chat.attachments.recorded, chat.thread().as_ref(), id) else {
        return Vec::new();
    };
    let row = |label: String, index: u16| OptionRow {
        label,
        command: Command::Domain(Domain::Attachments(Action::Show {
            item: id.to_owned(),
            index,
        })),
        confirmation: None,
    };
    let mut rows: Vec<OptionRow> = (0..message.count)
        .zip(&message.files)
        .map(|(index, file)| row(file_text(chat.language, file), index))
        .collect();
    let listed = u16::try_from(rows.len()).unwrap_or(message.count);
    if message.count > listed {
        let more = usize::from(message.count - listed);
        rows.push(row(tui::more(chat.language, more), listed));
    }
    rows
}

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(async move {
        match action {
            Action::Open => chat.file_overview(),
            Action::Show { item, index } => chat.show_file(&item, index).await,
            // Only the driver can show a send while it runs.
            Action::Send(_) => Err(CHANGED.into()),
        }
    })
}

impl Chat {
    /// Where the files of the next message would go, after the server
    /// confirmed it for this device.
    pub(in super::super) fn file_offer(&self) -> Option<FileOffer> {
        self.require(Capability::SendMessage).ok()?;
        self.attachments.offer.clone()
    }

    /// Adds the files of the messages on display and the offer for the next
    /// message. Best effort with one time limit: the view stays usable without
    /// it, and no failure retires the selection.
    pub(in super::super) async fn load_attachments(&mut self, report: &mut Report) {
        // A named conversation has no files.
        if self.thread().is_some() {
            return;
        }
        let users: Option<Vec<String>> = report.json["data"]["messages"].as_array().map(|rows| {
            let users = rows.iter().filter(|message| is_user(message));
            users
                .filter_map(|message| message["id"].as_str().map(str::to_owned))
                .collect()
        });
        let Some(users) = users else {
            return;
        };
        if self.permissions.is_none() || self.require(Capability::ReadConversation).is_err() {
            return;
        }
        let _ = tokio::time::timeout(PROBE_LIMIT, async {
            self.probe_files().await?;
            self.read_recorded(&users).await
        })
        .await;
        self.note_attachments(report);
        if report.view.submit_review.is_some() {
            report.view.file_offer = self.file_offer();
        }
    }

    /// Asks the server once whether it takes files and which model would
    /// receive them.
    pub(in super::super) async fn probe_files(&mut self) -> Result<(), String> {
        if self.attachments.offered.is_some() || self.attachments.tries >= MAX_TRIES {
            return Ok(());
        }
        self.attachments.tries += 1;
        self.verify().await?;
        let files = self
            .client
            .open_files(&self.selection)
            .await
            .map_err(|_| UNAVAILABLE)?;
        let Some(files) = files else {
            self.verify().await?;
            self.attachments.offered = Some(false);
            return Ok(());
        };
        let known = if files.can_ask() {
            files.capability().await.ok()
        } else {
            None
        };
        let may_send = files.can_send();
        // Before the next visit: a device has only two connections.
        drop(files);
        self.verify().await?;
        let (images, documents) = known.as_ref().map_or(
            (
                AssistantAttachmentSupport::Unknown,
                AssistantAttachmentSupport::Unknown,
            ),
            |reply| (reply.images, reply.documents),
        );
        let route = known.and_then(|reply| reply.route);
        self.attachments.offered = Some(true);
        self.attachments.offer = may_send.then(|| FileOffer {
            reader: artifact::attachment,
            host: self.source.alias.clone(),
            provider: route.as_ref().map(|route| route.provider.clone()),
            model: route.map(|route| route.model),
            images,
            documents,
        });
        Ok(())
    }

    /// Reads the files of `users` from the second conversation version. An id
    /// that no page contains stays unknown.
    async fn read_recorded(&mut self, users: &[String]) -> Result<(), String> {
        let mut wanted: Vec<&str> = users
            .iter()
            .map(String::as_str)
            .filter(|id| !self.attachments.recorded.contains_key(*id))
            .collect();
        if self.attachments.offered != Some(true) || wanted.is_empty() {
            return Ok(());
        }
        self.verify().await?;
        let mut found = Vec::new();
        {
            let mut visit = self
                .client
                .open_conversation_v2(&self.selection)
                .await
                .map_err(|_| UNAVAILABLE)?;
            let mut before = None;
            for _ in 0..MAX_PAGES {
                let page = visit
                    .page(None, before.as_ref(), history::page_size()?)
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                for message in page.messages {
                    let Some(at) = wanted.iter().position(|id| *id == message.id.as_str()) else {
                        continue;
                    };
                    wanted.swap_remove(at);
                    found.push(Recorded {
                        id: message.id,
                        count: message.attachment_count,
                        files: message.attachments,
                    });
                }
                before = page.next;
                if wanted.is_empty() || before.is_none() {
                    break;
                }
            }
        }
        self.verify().await?;
        for message in found {
            let id = message.id.as_str().to_owned();
            self.attachments.recorded.insert(id, message);
        }
        Ok(())
    }

    /// Remembers the files of an own completed message. An empty list is a
    /// known zero.
    pub(in super::super) fn record_attachments(
        &mut self,
        id: &ItemId,
        files: &[AssistantAttachmentInfo],
    ) {
        let Ok(count) = u16::try_from(files.len()) else {
            return;
        };
        let listed = files
            .iter()
            .take(MAX_ASSISTANT_HISTORY_MESSAGE_ATTACHMENTS)
            .map(|file| AssistantHistoryAttachment {
                attachment: file.clone(),
                missing: None,
            });
        let message = Recorded {
            id: id.clone(),
            count,
            files: listed.collect(),
        };
        self.attachments
            .recorded
            .insert(id.as_str().to_owned(), message);
    }

    /// Adds what is known without another visit. An unknown message gets no
    /// field, so that it is not read as one without files.
    pub(in super::super) fn note_attachments(&self, report: &mut Report) {
        let Some(messages) = report
            .json
            .pointer_mut("/data/messages")
            .and_then(Value::as_array_mut)
        else {
            return;
        };
        for (index, message) in messages.iter_mut().enumerate() {
            let known = message["id"]
                .as_str()
                .and_then(|id| self.attachments.recorded.get(id));
            let Some(known) = known else {
                continue;
            };
            let files: Vec<Value> = known
                .files
                .iter()
                .map(|file| {
                    json!({
                        "name": file.attachment.name, "media": file.attachment.media,
                        "bytes": file.attachment.bytes, "missing": file.missing,
                    })
                })
                .collect();
            let hidden = usize::from(known.count).saturating_sub(files.len());
            let more = (hidden > 0).then(|| tui::more(self.language, hidden));
            let lines = known
                .files
                .iter()
                .map(|file| file_text(self.language, file));
            for line in lines.chain(more) {
                report.cli_notes.push(self.translated(
                    "uia_attachments.message_file",
                    "Message {message} · {file}",
                    &[("message", &(index + 1).to_string()), ("file", &line)],
                ));
            }
            message["attachment_count"] = json!(known.count);
            message["attachments"] = json!(files);
        }
    }

    fn file_overview(&self) -> Result<Report, String> {
        let offer = self.file_offer();
        let mut report = self.report(
            tui::title(self.language),
            json!({"can_send": offer.is_some()}),
        )?;
        let rows = &mut report.view.rows;
        match &offer {
            Some(offer) => {
                rows.push(tui::recipient(self.language, offer));
                rows.push(tui::support(self.language, true, offer.images).into());
                rows.push(tui::support(self.language, false, offer.documents).into());
                rows.push(tui::metadata_note(self.language).into());
                rows.push(tui::limits(self.language));
            }
            None => rows.push(
                self.label(
                    "uia_attachments.read_only",
                    "This device cannot send files here. Recorded files stay readable.",
                )
                .into(),
            ),
        }
        report.view.status = self.label("personal.back", "F5 Latest messages").into();
        Ok(report)
    }

    /// Reads one file of a message that was on display. A failed read is an
    /// ordinary view, because an error would retire the selection.
    async fn show_file(&mut self, item: &str, index: u16) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        let message = self.attachments.recorded.get(item).cloned();
        let message = message
            .filter(|message| index < message.count)
            .ok_or(CHANGED)?;
        self.verify().await?;
        let read = tokio::time::timeout(READ_LIMIT, async {
            let files = self.client.open_files(&self.selection).await.ok()??;
            files.read(None, &message.id, index).await.ok()
        })
        .await
        .ok()
        .flatten();
        self.verify().await?;
        self.require(Capability::ReadConversation)?;

        let language = self.language;
        let listed = message.files.get(usize::from(index));
        let mut data = json!({"item": item, "index": index, "count": message.count});
        let mut rows = vec![self.translated(
            "uia_attachments.shown",
            "File {index} of {count}",
            &[
                ("index", &(u32::from(index) + 1).to_string()),
                ("count", &message.count.to_string()),
            ],
        )];
        let mut status = self.label("personal.back", "F5 Latest messages").to_owned();
        match read {
            Some(AssistantRecordedFile::File { attachment, bytes }) => {
                let bytes = zeroize::Zeroizing::new(bytes);
                rows.push(tui::describe_info(language, &attachment));
                data["name"] = json!(attachment.name);
                data["media"] = json!(attachment.media);
                data["bytes"] = json!(attachment.bytes);
                if attachment.media == AssistantAttachmentMedia::Text {
                    let content = String::from_utf8_lossy(&bytes);
                    let end = content
                        .char_indices()
                        .nth(MAX_TEXT)
                        .map_or(content.len(), |(at, _)| at);
                    let shown = &content[..end];
                    data["text"] = json!(shown);
                    data["truncated"] = json!(end < content.len());
                    rows.push(shown.to_owned());
                    if end < content.len() {
                        rows.push(
                            self.label(
                                "uia_attachments.cut",
                                "Only the beginning of the text is shown.",
                            )
                            .into(),
                        );
                    }
                }
            }
            Some(AssistantRecordedFile::Missing(reason)) => {
                rows.extend(listed.map(|file| tui::describe_info(language, &file.attachment)));
                rows.push(tui::missing(language, reason).into());
                data["missing"] = json!(reason);
            }
            None => {
                rows.extend(listed.map(|file| tui::describe_info(language, &file.attachment)));
                data["state"] = json!("unavailable");
                status = self
                    .label(
                        "uia_attachments.read_failed",
                        "This file cannot be read now. Try again later.",
                    )
                    .into();
            }
        }
        let mut report = self.report(tui::title(language), data)?;
        report.view.rows = rows;
        report.view.status = status;
        if let Some(next) = index.checked_add(1).filter(|next| *next < message.count) {
            report.view.options.push(OptionRow {
                label: self.label("uia_attachments.next_file", "Next file").into(),
                command: Command::Domain(Domain::Attachments(Action::Show {
                    item: item.to_owned(),
                    index: next,
                })),
                confirmation: None,
            });
        }
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), Box<dyn std::error::Error>>;

    fn info() -> Result<AssistantAttachmentInfo, serde_json::Error> {
        serde_json::from_value(json!({
            "id": "a1".repeat(32), "name": "photo.png", "media": "png",
            "bytes": 3, "digest": "d4".repeat(32),
        }))
    }

    #[test]
    fn a_retired_selection_never_sends_without_its_files() -> TestResult {
        let mut state = State::default();
        state.outgoing.push(info()?);
        assert_eq!(state.take_outgoing().map(|files| files.len()), Some(1));
        assert_eq!(state.take_outgoing().map(|files| files.len()), Some(0));

        state.outgoing.push(info()?);
        state.dispatched = true;
        state.retire();
        assert!(state.dispatched);
        assert!(state.take_outgoing().is_none());
        // The loss belongs to one attempt.
        assert!(state.take_outgoing().is_some());

        state.retire();
        assert!(state.take_outgoing().is_some());
        Ok(())
    }

    #[test]
    fn a_named_conversation_lists_no_files_at_a_message() {
        let message = Recorded {
            id: ItemId("a".into()),
            count: 0,
            files: Vec::new(),
        };
        let recorded = HashMap::from([("a".to_owned(), message)]);
        let house = ThreadId("house".into());
        assert!(listed(&recorded, None, "a").is_some());
        assert!(listed(&recorded, Some(&house), "a").is_none());
        assert!(listed(&recorded, None, "b").is_none());
    }

    #[test]
    fn only_user_messages_can_have_files() {
        assert!(is_user(&json!({"id": "a", "origin": "user"})));
        for origin in ["assistant", "initiative"] {
            assert!(!is_user(&json!({"id": "a", "origin": origin})));
        }
        assert!(!is_user(&json!({"id": "a"})));
    }
}
