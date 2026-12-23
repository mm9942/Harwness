//! Other chats of the owner, seen, instructed and stopped through the
//! assistant. The host decides about every right and every chat. A change is
//! sent once. The host has no separate read of its receipt: only after it has
//! answered "requested" does the identical request return the later state.
//! Without an answer nothing is sent again, because a request that never
//! arrived would act then. Nothing here answers an approval.

use std::{
    collections::HashMap,
    num::NonZeroU64,
    time::{Duration, Instant},
};

use clap::{Args, Subcommand};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    AssistantApprovalNotice as Notice, AssistantHistoryRole as Role,
    AssistantSessionAction as Wire, AssistantSessionChange as Change,
    AssistantSessionControlState as Done, AssistantSessionEvent as Event,
    AssistantSessionGrant as Grant, AssistantSessionMessage as Message,
    AssistantSessionReply as Reply, AssistantSessionRequest as Request,
    AssistantSessionResult as Outcome, AssistantSessionRight as Right, AssistantSessionRow as Row,
    AssistantSessionScope as Scope, AssistantSessionState as ChatState,
};
use harw_tui::{
    assistant_instruction::{instruction, label as sent_by_assistant},
    hosted::personal::{
        NoteEditor,
        slots::{
            Domain,
            sessions::{Action, Confirmed, Order, TextInput, title},
        },
    },
    i18n::{tr_args_for, tr_for},
};
use harw_types::SessionId;
use harwness_sdk::{RemoteCallErrorKind, SdkError};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::super::{
    CHANGED, Capability, Chat, Command, OptionRow, Report, UNAVAILABLE, digest, optional,
    projection_deadline, selection_review,
};
use super::{Handled, Slot};

/// Growing pauses while a stop is only requested or a chat is followed. A
/// later look is up to the owner.
const WAITS: [Duration; 3] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
];
/// The probe precedes other commands, so it must not hold them up for long.
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_INTERVAL: Duration = Duration::from_secs(300);
/// Second page of the list. A chat is searched on its own page and the first
/// two.
const SECOND_PAGE: u16 = 20;
/// Rights that allow to open one chat. A notice alone does not.
const OPENING: [Right; 5] = [
    Right::ObserveMetadata,
    Right::ReadHistory,
    Right::Follow,
    Right::Steer,
    Right::Cancel,
];

/// Offered only after the host has reported a right. An older host and a
/// device without a right show nothing.
pub(super) const SLOT: Slot<Action> = Slot {
    available: |chat| chat.enrolled_owner_candidate() && !chat.sessions.rights().is_empty(),
    menu: true,
    run,
    ..Slot::HIDDEN
};

fn run<'a>(chat: &'a mut Chat, action: Action) -> Handled<'a> {
    Box::pin(chat.other_chats(action))
}

/// What this session knows about the other chats. All of it ends with the
/// selection.
#[derive(Default)]
pub(in super::super) struct State {
    known: Option<Known>,
    /// Last probe, answered or not.
    asked: Option<Instant>,
    /// Names from the lists that were read. Display only.
    names: HashMap<SessionId, String>,
}

/// From the last answer to the current selection.
struct Known {
    /// Every request except the first one repeats it.
    sharing: NonZeroU64,
    rights: Vec<Grant>,
}

impl State {
    fn rights(&self) -> &[Grant] {
        match &self.known {
            Some(known) => &known.rights,
            None => &[],
        }
    }

    fn learn(&mut self, reply: &Reply) {
        self.known = if matches!(reply.result, Outcome::Unsupported {}) {
            None
        } else {
            Some(Known {
                sharing: reply.sharing_revision,
                rights: reply.rights.clone(),
            })
        };
        if let Outcome::Sessions { rows, .. } = &reply.result {
            for row in rows {
                match &row.name {
                    Some(name) => self.names.insert(row.session.clone(), name.clone()),
                    None => self.names.remove(&row.session),
                };
            }
        }
    }

    /// The name of a chat, or its ID if no name is known.
    fn name<'a>(&'a self, session: &'a SessionId) -> &'a str {
        self.names
            .get(session)
            .map_or(session.as_str(), String::as_str)
    }
}

fn granted(rights: &[Grant], right: Right) -> Option<&Scope> {
    rights
        .iter()
        .find(|grant| grant.right == right)
        .map(|grant| &grant.scope)
}

/// Each right counts only for itself and only inside its own scope.
fn permits(rights: &[Grant], right: Right, session: &SessionId) -> bool {
    granted(rights, right).is_some_and(|scope| scope.covers(session))
}

fn opens(rights: &[Grant], session: &SessionId) -> bool {
    OPENING
        .into_iter()
        .any(|right| permits(rights, right, session))
}

/// The rights for the JSON output. Their reported end is only a rolling window
/// for some of them and never the end of the permission, so it is left out.
fn shared(rights: &[Grant]) -> Value {
    rights
        .iter()
        .map(|grant| json!({"right": grant.right, "scope": grant.scope}))
        .collect()
}

/// A closed or interrupted chat takes no instruction. The host decides about
/// a state that it did not report.
fn takes_instruction(state: Option<ChatState>) -> bool {
    !matches!(state, Some(ChatState::Closed | ChatState::Interrupted))
}

/// The host never stops a chat that waits for an approval, because this would
/// drop the approval.
fn can_stop(state: Option<ChatState>) -> bool {
    match state {
        None
        | Some(
            ChatState::Running
            | ChatState::WaitingForChild
            | ChatState::Queued
            | ChatState::Unknown,
        ) => true,
        Some(
            ChatState::Idle
            | ChatState::WaitingForApproval
            | ChatState::Interrupted
            | ChatState::Failed
            | ChatState::Closed,
        ) => false,
    }
}

/// Zeigt, steuert und stoppt andere Chats über den Assistenten.
#[derive(Debug, Args)]
pub(in super::super) struct Arguments {
    #[command(subcommand)]
    operation: Step,
}

#[derive(Debug, Subcommand)]
enum Step {
    /// Listet die Chats, die dieses Gerät sehen darf.
    List {
        /// Anfang der Seite aus der vorigen Ausgabe.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u16).range(..=512))]
        offset: u16,
    },
    /// Zeigt einen Chat und was dieses Gerät mit ihm tun darf.
    Show {
        #[arg(long, value_name = "ID")]
        session: String,
        /// Seite der Liste, auf der der Chat stand.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u16).range(..=512))]
        offset: u16,
    },
    /// Liest Nachrichten eines Chats mit eigener Freigabe.
    History {
        #[arg(long, value_name = "ID")]
        session: String,
        /// Zeigt nur Nachrichten vor dieser Position.
        #[arg(long, value_parser = clap::value_parser!(u64).range(1..))]
        before: Option<u64>,
    },
    /// Verfolgt einen Chat für einige Sekunden.
    Follow {
        #[arg(long, value_name = "ID")]
        session: String,
        /// Beginnt nach dieser Position. Ohne Angabe zählt nur Neues.
        #[arg(long)]
        after: Option<u64>,
    },
    /// Zeigt, welche Chats auf eine Freigabe warten. Beantwortet keine davon.
    Notices {
        /// Anfang der Seite aus der vorigen Ausgabe.
        #[arg(long, default_value_t = 0, value_parser = clap::value_parser!(u16).range(..=512))]
        offset: u16,
    },
    /// Gibt einem Chat nach Vorschau eine Anweisung.
    Tell {
        #[command(flatten)]
        selected: Selected,
        /// Höchstens 4096 Bytes.
        #[arg(long, allow_hyphen_values = true)]
        text: String,
    },
    /// Stoppt nach Vorschau die laufende Antwort eines Chats.
    Stop(Selected),
}

#[derive(Debug, Args)]
struct Selected {
    #[arg(long, value_name = "ID")]
    session: String,
    /// Revision des gezeigten Chats, falls sie bekannt ist.
    #[arg(long)]
    expected: Option<u64>,
    /// Prüfwert der gezeigten Seite.
    #[arg(long)]
    review: String,
    #[command(flatten)]
    confirmation: Confirmation,
}

// Only all values of the unchanged preview send the change. A doc comment here
// would replace the help of the commands that use it.
#[derive(Debug, Args)]
struct Confirmation {
    /// Freigabe aus der unveränderten Vorschau.
    #[arg(long, requires_all = ["until", "request", "expected"])]
    confirm: Option<String>,
    /// Ende dieser Freigabe.
    #[arg(long, requires = "confirm")]
    until: Option<Timestamp>,
    /// Kennung der Anfrage aus der Vorschau.
    #[arg(long, requires = "confirm")]
    request: Option<String>,
    /// Fragt nur, was aus einer angeforderten Änderung wurde. Allein für den
    /// Befehl, den die Ausgabe „angefordert“ zeigt.
    #[arg(long, requires = "confirm")]
    again: bool,
}

fn chat_id(text: String) -> Result<SessionId, String> {
    SessionId::try_from_str(text).map_err(|_| CHANGED.to_owned())
}

impl Selected {
    fn action(self, order: Order) -> Result<Action, String> {
        let session = chat_id(self.session)?;
        let Confirmation {
            confirm,
            until,
            request,
            again,
        } = self.confirmation;
        let Some(approval) = confirm else {
            return Ok(Action::Preview {
                session,
                expected: self.expected,
                order,
                review: self.review,
            });
        };
        // An incomplete confirmation is never turned into a new preview.
        let (Some(until), Some(request_id), Some(expected)) = (until, request, self.expected)
        else {
            return Err(CHANGED.into());
        };
        let confirmed = Box::new(Confirmed {
            request_id,
            change: order.change(session, expected),
            approval,
            until,
            review: self.review,
        });
        Ok(if again {
            Action::Check(confirmed)
        } else {
            Action::Apply(confirmed)
        })
    }
}

impl Arguments {
    pub(in super::super) fn action(self) -> Result<Action, String> {
        Ok(match self.operation {
            Step::List { offset: 0 } => Action::Open,
            Step::List { offset } => Action::Page { offset },
            Step::Show { session, offset } => Action::Show {
                session: chat_id(session)?,
                offset,
            },
            Step::History { session, before } => Action::History {
                session: chat_id(session)?,
                before,
            },
            Step::Follow { session, after } => Action::Follow {
                session: chat_id(session)?,
                after,
            },
            Step::Notices { offset } => Action::Notices { offset },
            Step::Tell { selected, text } => selected.action(Order::Tell(text))?,
            Step::Stop(selected) => selected.action(Order::Stop)?,
        })
    }
}

/// A new name for one change. It is shown before the change is sent and never
/// replaced for the same confirmation.
fn request_id() -> Result<String, String> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes).map_err(|_| CHANGED)?;
    Ok(format!("chat-{:032x}", u128::from_be_bytes(bytes)))
}

/// Why one answer is missing. Only a busy host has certainly done nothing, and
/// for a change that holds only for its first request.
enum Missing {
    Busy,
    /// The call failed or gave no answer in time.
    Unanswered,
    /// The selection, the rights or the answer no longer hold.
    Failed(String),
}

impl From<String> for Missing {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

impl From<&str> for Missing {
    fn from(reason: &str) -> Self {
        Self::Failed(reason.to_owned())
    }
}

/// Always the same bytes for the same confirmation.
fn wire(order: &Confirmed) -> Wire {
    Wire::Apply {
        change: order.change.clone(),
        request_id: order.request_id.clone(),
        review: order.approval.clone(),
        review_until: order.until,
    }
}

/// The text of an instruction, kept for a new attempt by the owner.
fn draft(change: &Change) -> String {
    match change {
        Change::Steer { text, .. } => text.clone(),
        Change::Cancel { .. } => String::new(),
    }
}

/// A text that was not sent, for a page that offers no input for it.
fn unsent(language: UiLanguage, draft: &str) -> Option<String> {
    (!draft.is_empty()).then(|| {
        format!(
            "{}\n    {}",
            tr_for(language, "uia_sessions.unsent", "This text was not sent:"),
            draft.replace('\n', "\n    ")
        )
    })
}

impl Chat {
    /// Learns the rights of the current selection, at most once per interval. A
    /// host without this function only keeps it hidden.
    pub(in super::super) async fn probe_sessions(&mut self) -> Result<(), String> {
        if !self.enrolled_owner_candidate()
            || self
                .sessions
                .asked
                .is_some_and(|asked| asked.elapsed() < PROBE_INTERVAL)
        {
            return Ok(());
        }
        self.sessions.asked = Some(Instant::now());
        let node = self.selected()?.instance.coordinator.node.clone();
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?.min(start + PROBE_TIMEOUT);
        let call = self.client.session_control_if_current(
            &self.selection,
            grant,
            None,
            node,
            Wire::Inspect {},
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(reply) => optional(reply)?,
            Err(_) => None,
        };
        self.verify().await?;
        match reply {
            Some(reply) => {
                self.require_grant(reply.grant_revision)?;
                self.sessions.learn(&reply);
            }
            None => self.sessions.known = None,
        }
        Ok(())
    }

    async fn session_call(&mut self, action: Wire) -> Result<Reply, Missing> {
        let selected = self.selected()?;
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        // Only an answer to this selection can name the sharing revision.
        let sharing_revision = match &action {
            Wire::Inspect {} => None,
            _ => Some(self.sessions.known.as_ref().ok_or(UNAVAILABLE)?.sharing),
        };
        let request = Request {
            instance: selected.instance.clone(),
            definition: selected.definition.clone(),
            config_revision: selected.config_revision,
            grant_revision: grant,
            sharing_revision,
            node: selected.instance.coordinator.node.clone(),
            action,
        };
        request.validate().map_err(|_| CHANGED)?;
        self.verify().await?;
        let start = Instant::now();
        let deadline = self.valid_until.ok_or(CHANGED)?;
        let call = self.client.session_control_if_current(
            &self.selection,
            grant,
            sharing_revision,
            request.node.clone(),
            request.action.clone(),
            || self.store.check().is_ok() && Instant::now() < deadline,
        );
        let reply = match tokio::time::timeout_at(deadline.into(), call).await {
            Ok(Ok(reply)) => reply,
            Ok(Err(SdkError::RemoteCall(RemoteCallErrorKind::Busy))) => {
                return Err(Missing::Busy);
            }
            _ => return Err(Missing::Unanswered),
        };
        self.verify().await?;
        self.require_grant(reply.grant_revision)?;
        reply.validate_for(&request).map_err(|_| CHANGED)?;
        let until = projection_deadline(start, reply.checked_at, reply.expires_at)?;
        self.valid_until = Some(deadline.min(until));
        self.sessions.learn(&reply);
        Ok(reply)
    }

    /// Binds a page and its options to the exact selection, grant and release.
    fn session_token(&self) -> Result<String, String> {
        let grant = self.permissions.as_ref().ok_or(UNAVAILABLE)?.grant_revision;
        let sharing = self.sessions.known.as_ref().ok_or(UNAVAILABLE)?.sharing;
        digest(&(
            "harw.cli.personal.sessions.v1",
            self.store.binding(),
            selection_review(self.selected()?)?,
            grant,
            sharing,
        ))
    }

    async fn other_chats(&mut self, action: Action) -> Result<Report, String> {
        self.require(Capability::ReadConversation)?;
        if !self.enrolled_owner_candidate() {
            return Err(UNAVAILABLE.into());
        }
        // Only a read may be repeated. After a change this is a new look.
        let again = match &action {
            Action::Apply(order) | Action::Check(order) => Action::Show {
                session: order.change.session().clone(),
                offset: 0,
            },
            read => read.clone(),
        };
        let done = match action {
            Action::Open => self.list_chats(0, Vec::new()).await,
            Action::Page { offset } => self.list_chats(offset, Vec::new()).await,
            Action::Show { session, offset } => {
                self.show_chat(session, offset, Vec::new(), String::new())
                    .await
            }
            Action::History { session, before } => self.chat_history(session, before).await,
            Action::Follow { session, after } => self.follow_chat(session, after).await,
            Action::Notices { offset } => self.chat_notices(offset).await,
            Action::Preview {
                session,
                expected,
                order,
                review,
            } => self.review_chat(session, expected, order, review).await,
            Action::Apply(order) => self.change_chat(&order).await,
            Action::Check(order) => return self.check_chat(&order).await,
        };
        match done {
            Ok(report) => Ok(report),
            Err(Missing::Busy) => {
                let language = self.language;
                let page = Page {
                    text: vec![busy(language).into()],
                    options: vec![offer(
                        tr_for(language, "uia_sessions.try_again", "Try again").into(),
                        again,
                    )],
                    ..Page::default()
                };
                self.chats_report(page.back(language), json!({"busy": true}))
            }
            Err(Missing::Unanswered) => Err(UNAVAILABLE.into()),
            Err(Missing::Failed(reason)) => Err(reason),
        }
    }

    /// One page of the chats. Without the right to see them, only the chosen
    /// ones of the other rights can be named.
    async fn list_chats(&mut self, offset: u16, notes: Vec<String>) -> Result<Report, Missing> {
        let rights = self.sessions.rights();
        let listed = granted(rights, Right::ObserveMetadata).is_some();
        let only_notices = !rights.is_empty()
            && rights
                .iter()
                .all(|grant| grant.right == Right::ApprovalNotices);
        if only_notices && notes.is_empty() {
            return self.chat_notices(0).await;
        }
        let action = if listed {
            Wire::List { offset }
        } else {
            Wire::Inspect {}
        };
        let reply = self.session_call(action).await?;
        let page = list_page(self.language, &reply, offset).after(notes);
        Ok(self.session_page(page, &reply, json!({}))?)
    }

    /// The row of one chat. The host has no read for a single one.
    async fn find_chat(
        &mut self,
        session: &SessionId,
        offset: u16,
    ) -> Result<(Option<Row>, Reply), Missing> {
        let mut offsets = vec![offset, 0, SECOND_PAGE];
        offsets.dedup();
        if offset == SECOND_PAGE {
            offsets.pop();
        }
        let mut last = None;
        for offset in offsets {
            let reply = self.session_call(Wire::List { offset }).await?;
            let (found, more) = match &reply.result {
                Outcome::Sessions { rows, next_offset } => (
                    rows.iter().find(|row| row.session == *session).cloned(),
                    next_offset.is_some(),
                ),
                _ => (None, false),
            };
            // A first page without a successor holds every chat.
            if found.is_some() || (offset == 0 && !more) {
                return Ok((found, reply));
            }
            last = Some(reply);
        }
        Ok((None, last.ok_or(CHANGED)?))
    }

    /// One chat with everything this device may see and do. `notes` say first
    /// what happened before, and `draft` is a text that was not sent.
    async fn show_chat(
        &mut self,
        session: SessionId,
        offset: u16,
        mut notes: Vec<String>,
        draft: String,
    ) -> Result<Report, Missing> {
        let language = self.language;
        if !opens(self.sessions.rights(), &session) {
            if notes.is_empty() {
                notes.push(refused(language).into());
            }
            notes.extend(unsent(language, &draft));
            return self.list_chats(0, notes).await;
        }
        let mut last = None;
        let mut row = None;
        if permits(self.sessions.rights(), Right::ObserveMetadata, &session) {
            let (found, reply) = self.find_chat(&session, offset).await?;
            if found.is_none() {
                notes.push(gone(language).into());
                notes.extend(unsent(language, &draft));
                return self.list_chats(0, notes).await;
            }
            row = found;
            last = Some(reply);
        }
        let mut messages = Messages::Withheld;
        if permits(self.sessions.rights(), Right::ReadHistory, &session) {
            let action = Wire::History {
                session: session.clone(),
                before: None,
            };
            match self.session_call(action).await {
                Ok(reply) => {
                    if let Outcome::History { rows, next, .. } = &reply.result {
                        messages = Messages::Read {
                            rows: rows.clone(),
                            next: *next,
                        };
                    }
                    last = Some(reply);
                }
                // A chat at work must still be shown, or it could not be
                // stopped.
                Err(Missing::Busy | Missing::Unanswered) => messages = Messages::Unread,
                Err(missing) => return Err(missing),
            }
        }
        let reply = match last {
            Some(reply) => reply,
            None => self.session_call(Wire::Inspect {}).await?,
        };
        let review = self.session_token()?;
        let card = Card {
            session: &session,
            row: row.as_ref(),
            offset,
            messages: &messages,
            draft: &draft,
        };
        let page = chat_page(language, &card, &reply.rights, &review)
            .after(notes)
            .back(language);
        Ok(self.session_page(page, &reply, json!({"chat": row}))?)
    }

    async fn chat_history(
        &mut self,
        session: SessionId,
        before: Option<u64>,
    ) -> Result<Report, Missing> {
        let action = Wire::History {
            session: session.clone(),
            before,
        };
        let reply = self.session_call(action).await?;
        let language = self.language;
        let mut page = match &reply.result {
            Outcome::History { rows, next, .. } => {
                let mut page = Page {
                    text: vec![self.sessions.name(&session).to_owned()],
                    ..Page::default()
                };
                page.messages(language, &session, rows, *next);
                page
            }
            Outcome::NotGranted { .. } => Page {
                text: vec![refused(language).into()],
                ..Page::default()
            },
            _ => return Err(CHANGED.into()),
        };
        if opens(&reply.rights, &session) {
            page.show(language, &session);
        }
        Ok(self.session_page(page.back(language), &reply, json!({}))?)
    }

    /// The sequence after which everything is new.
    async fn newest(&mut self, session: &SessionId) -> Result<u64, Missing> {
        if !permits(self.sessions.rights(), Right::ReadHistory, session) {
            return Ok(0);
        }
        let action = Wire::History {
            session: session.clone(),
            before: None,
        };
        let reply = self.session_call(action).await?;
        Ok(match &reply.result {
            Outcome::History { rows, .. } => rows.first().map_or(0, |row| row.sequence),
            _ => 0,
        })
    }

    /// A few reads with growing pauses, up to the first message, another state
    /// or the end of the chat.
    async fn follow_chat(
        &mut self,
        session: SessionId,
        after: Option<u64>,
    ) -> Result<Report, Missing> {
        let mut after = match after {
            Some(after) => after,
            None => self.newest(&session).await?,
        };
        let mut events = Vec::new();
        let mut first = None;
        let mut last: Option<Reply> = None;
        for wait in std::iter::once(None).chain(WAITS.map(Some)) {
            if let Some(wait) = wait {
                if self
                    .valid_until
                    .is_none_or(|until| Instant::now() + wait >= until)
                {
                    break;
                }
                tokio::time::sleep(wait).await;
            }
            let action = Wire::Follow {
                session: session.clone(),
                after,
            };
            let reply = match self.session_call(action).await {
                Ok(reply) => reply,
                // What was read so far is still true.
                Err(Missing::Busy | Missing::Unanswered) if last.is_some() => break,
                Err(missing) => return Err(missing),
            };
            let mut done = true;
            if let Outcome::Followed {
                rows,
                next,
                ended,
                state,
                ..
            } = &reply.result
            {
                after = *next;
                done = *ended
                    || *state != *first.get_or_insert(*state)
                    || rows
                        .iter()
                        .any(|event| matches!(event, Event::Message { .. }));
                events.extend(rows.iter().cloned());
            }
            last = Some(reply);
            if done {
                break;
            }
        }
        let reply = last.ok_or(CHANGED)?;
        let language = self.language;
        let name = self.sessions.name(&session);
        let mut page = match &reply.result {
            Outcome::Followed { .. } => follow_page(language, name, &session, &events, &reply),
            Outcome::NotGranted { .. } => Page {
                text: vec![refused(language).into()],
                ..Page::default()
            },
            _ => return Err(CHANGED.into()),
        };
        if opens(&reply.rights, &session) {
            page.show(language, &session);
        }
        let data = json!({"events": events});
        Ok(self.session_page(page.back(language), &reply, data)?)
    }

    async fn chat_notices(&mut self, offset: u16) -> Result<Report, Missing> {
        let reply = self.session_call(Wire::Notices { offset }).await?;
        let language = self.language;
        let page = match &reply.result {
            Outcome::Notices { rows, next_offset } => {
                notices_page(language, &self.sessions, rows, *next_offset, &reply.rights)
            }
            Outcome::NotGranted { .. } => Page {
                text: vec![refused(language).into()],
                ..Page::default()
            },
            _ => return Err(CHANGED.into()),
        };
        Ok(self.session_page(page.back(language), &reply, json!({}))?)
    }

    /// Shows the chat again after nothing was changed. If it cannot be read,
    /// the page still says so.
    async fn reload_chat(
        &mut self,
        session: SessionId,
        note: &'static str,
        draft: String,
        reply: &Reply,
    ) -> Result<Report, Missing> {
        let notes = vec![note.to_owned()];
        let shown = self
            .show_chat(session.clone(), 0, notes, draft.clone())
            .await;
        match shown {
            Err(Missing::Busy | Missing::Unanswered) => {
                let mut page = Page {
                    text: vec![note.to_owned()],
                    ..Page::default()
                };
                page.text.extend(unsent(self.language, &draft));
                page.show(self.language, &session);
                self.session_page(page.back(self.language), reply, json!({}))
                    .map_err(|_| Missing::Failed(note.to_owned()))
            }
            Err(Missing::Failed(_)) => Err(Missing::Failed(note.to_owned())),
            shown => shown,
        }
    }

    /// The host has refused the change as a whole, so nothing was done.
    async fn unchanged_chat(&mut self, change: &Change, reply: &Reply) -> Result<Report, Missing> {
        let language = self.language;
        let session = change.session().clone();
        match &reply.result {
            Outcome::Conflict {
                current_revision: Some(_),
            } => {
                self.reload_chat(session, conflict(language), draft(change), reply)
                    .await
            }
            Outcome::Conflict {
                current_revision: None,
            } => {
                let mut notes = vec![conflict(language).to_owned(), gone(language).to_owned()];
                notes.extend(unsent(language, &draft(change)));
                match self.list_chats(0, notes.clone()).await {
                    Err(Missing::Busy | Missing::Unanswered) => {
                        let page = Page::default().after(notes).back(language);
                        self.session_page(page, reply, json!({}))
                            .map_err(|_| Missing::Failed(conflict(language).to_owned()))
                    }
                    Err(Missing::Failed(_)) => Err(Missing::Failed(conflict(language).to_owned())),
                    shown => shown,
                }
            }
            Outcome::NotGranted { .. } => {
                self.reload_chat(session, refused(language), draft(change), reply)
                    .await
            }
            // This host does not serve the chats any more.
            Outcome::Unsupported {} => Err(UNAVAILABLE.into()),
            _ => Err(CHANGED.into()),
        }
    }

    async fn review_chat(
        &mut self,
        session: SessionId,
        expected: Option<u64>,
        order: Order,
        review: String,
    ) -> Result<Report, Missing> {
        if self.session_token()? != review {
            return Err(CHANGED.into());
        }
        // The question names the chat, also on the command line.
        if !self.sessions.names.contains_key(&session)
            && permits(self.sessions.rights(), Right::ObserveMetadata, &session)
        {
            self.find_chat(&session, 0).await?;
        }
        // A preview never acts. For an unknown revision the first one only
        // asks for the current one.
        let mut change = order.change(session.clone(), expected.unwrap_or(1));
        let action = Wire::Preview {
            change: change.clone(),
        };
        let mut reply = self.session_call(action).await?;
        if expected.is_none()
            && let Outcome::Conflict {
                current_revision: Some(current),
            } = &reply.result
        {
            change = order.change(session.clone(), *current);
            let action = Wire::Preview {
                change: change.clone(),
            };
            reply = self.session_call(action).await?;
        }
        let Outcome::Review {
            review: approval,
            review_until,
        } = &reply.result
        else {
            return self.unchanged_chat(&change, &reply).await;
        };
        let confirmed = Confirmed {
            request_id: request_id()?,
            change,
            approval: approval.clone(),
            until: *review_until,
            review,
        };
        let data = json!({"request_id": confirmed.request_id});
        let page = preview_page(self.language, self.sessions.name(&session), confirmed);
        Ok(self.session_page(page.back(self.language), &reply, data)?)
    }

    /// Sends the change exactly once. Only an answered request is repeated.
    async fn change_chat(&mut self, order: &Confirmed) -> Result<Report, Missing> {
        if self.session_token()? != order.review {
            return Err(CHANGED.into());
        }
        let language = self.language;
        let nothing_sent = |note: &'static str| {
            let mut page = Page {
                text: vec![note.to_owned()],
                ..Page::default()
            };
            page.show(language, order.change.session());
            page.back(language)
        };
        let data = json!({"request_id": order.request_id, "changed": false});
        if Timestamp::now() >= order.until {
            let note = tr_for(
                language,
                "uia_sessions.review_ended",
                "This review has ended. Nothing was sent.",
            );
            return self
                .chats_report(nothing_sent(note), data)
                .map_err(|_| note.into());
        }
        let first = match self.session_call(wire(order)).await {
            Ok(reply) => reply,
            Err(Missing::Busy) => {
                let note = tr_for(
                    language,
                    "uia_sessions.not_taken",
                    "The chat cannot take this now. Nothing was changed.",
                );
                return self
                    .chats_report(nothing_sent(note), data)
                    .map_err(|_| note.into());
            }
            Err(_) => return Ok(self.unknown_chat(order)?),
        };
        match &first.result {
            Outcome::Applied { .. } => {}
            Outcome::Conflict { .. } | Outcome::NotGranted { .. } | Outcome::Unsupported {} => {
                return self.unchanged_chat(&order.change, &first).await;
            }
            _ => return Ok(self.unknown_chat(order)?),
        }
        let reply = self.settle_chat(order, first).await;
        Ok(self.receipt_report(order, &reply)?)
    }

    /// Asks a few times what became of a requested change. The host has
    /// recorded it, so the identical request only reads its receipt.
    async fn settle_chat(&mut self, order: &Confirmed, first: Reply) -> Reply {
        let mut last = first;
        for wait in WAITS {
            if !requested(&last) {
                break;
            }
            tokio::time::sleep(wait).await;
            if Timestamp::now() >= order.until {
                break;
            }
            match self.session_call(wire(order)).await {
                Ok(reply) if matches!(reply.result, Outcome::Applied { .. }) => last = reply,
                // Nothing else says anything about the change.
                Ok(_) | Err(Missing::Failed(_)) => break,
                Err(Missing::Busy | Missing::Unanswered) => {}
            }
        }
        last
    }

    /// Offered only for a change that the host has recorded as requested.
    async fn check_chat(&mut self, order: &Confirmed) -> Result<Report, String> {
        if self.session_token()? != order.review {
            return Err(CHANGED.into());
        }
        if Timestamp::now() < order.until
            && let Ok(reply) = self.session_call(wire(order)).await
            && matches!(reply.result, Outcome::Applied { .. })
        {
            return self.receipt_report(order, &reply);
        }
        let language = self.language;
        let page = receipt_page(language, order, Done::Requested, None, Timestamp::now());
        let data = json!({"request_id": order.request_id, "answered": false});
        self.chats_report(page.back(language), data)
            .map_err(|_| outcome_text(language, &order.change, Done::Requested).to_owned())
    }

    fn receipt_report(&self, order: &Confirmed, reply: &Reply) -> Result<Report, String> {
        let language = self.language;
        let Outcome::Applied { receipt } = &reply.result else {
            return self.unknown_chat(order);
        };
        let page = receipt_page(
            language,
            order,
            receipt.state,
            Some(receipt.recorded_at),
            Timestamp::now(),
        );
        let data = json!({"request_id": order.request_id});
        // A lost selection still names the outcome.
        self.session_page(page.back(language), reply, data)
            .map_err(|_| outcome_text(language, &order.change, receipt.state).to_owned())
    }

    /// The change may have had its effect, and only the chat can show it.
    fn unknown_chat(&self, order: &Confirmed) -> Result<Report, String> {
        let language = self.language;
        let lost = outcome_text(language, &order.change, Done::OutcomeUnknown);
        let page = unknown_page(language, order.change.session());
        let data = json!({"request_id": order.request_id, "answered": false});
        self.chats_report(page.back(language), data)
            .map_err(|_| lost.to_owned())
    }

    fn session_page(&self, page: Page, reply: &Reply, mut data: Value) -> Result<Report, String> {
        data["review"] = json!(self.session_token().ok());
        data["rights"] = shared(&reply.rights);
        data["checked_at"] = json!(reply.checked_at);
        data["expires_at"] = json!(reply.expires_at);
        data["result"] = json!(reply.result);
        self.chats_report(page, data)
    }

    fn chats_report(&self, page: Page, data: Value) -> Result<Report, String> {
        let mut report = self.report(title(self.language), data)?;
        report.view.rows.extend(page.text);
        report.view.options.extend(page.options);
        report.cli_notes.extend(page.commands);
        Ok(report)
    }
}

fn requested(reply: &Reply) -> bool {
    matches!(&reply.result, Outcome::Applied { receipt } if receipt.state == Done::Requested)
}

fn offer(label: String, action: Action) -> OptionRow {
    OptionRow {
        label,
        command: Command::Domain(Domain::Sessions(action)),
        confirmation: None,
    }
}

fn busy(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_sessions.busy",
        "The host is still busy. Nothing was changed. Try again.",
    )
}

fn refused(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_sessions.refused",
        "This device has no permission for this. Nothing was changed.",
    )
}

fn gone(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_sessions.gone",
        "This chat is no longer visible here, or it is further down in the list.",
    )
}

fn conflict(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_sessions.conflict",
        "Nothing was changed. The chat is no longer as shown.",
    )
}

fn waits_for_approval(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_sessions.approval_only_there",
        "This chat waits for an approval. It can only be answered in the chat itself.",
    )
}

/// An unknown state is neither idle nor closed.
fn state_name(language: UiLanguage, state: ChatState) -> &'static str {
    let (key, english) = match state {
        ChatState::Idle => ("uia_sessions.state_idle", "Idle"),
        ChatState::Running => ("uia_sessions.state_running", "Running"),
        ChatState::WaitingForApproval => ("uia_sessions.state_approval", "Waiting for an approval"),
        ChatState::WaitingForChild => ("uia_sessions.state_child", "Waiting for another agent"),
        ChatState::Queued => ("uia_sessions.state_queued", "Queued"),
        ChatState::Interrupted => ("uia_sessions.state_interrupted", "Interrupted"),
        ChatState::Failed => ("uia_sessions.state_failed", "Failed"),
        ChatState::Closed => ("uia_sessions.state_closed", "Closed"),
        ChatState::Unknown => ("uia_sessions.state_unknown", "State unknown"),
    };
    tr_for(language, key, english)
}

fn changed_at(language: UiLanguage, at: Timestamp) -> String {
    tr_args_for(
        language,
        "uia_sessions.changed_at",
        "Last change {time}",
        &[("time", &at.to_string())],
    )
}

fn row_name(language: UiLanguage, row: &Row) -> &str {
    row.name
        .as_deref()
        .unwrap_or_else(|| tr_for(language, "uia_sessions.unnamed", "Unnamed chat"))
}

/// The marker of an instruction is replaced here only. The JSON output keeps
/// the text as it is stored.
fn message_line(language: UiLanguage, message: &Message) -> String {
    let instructed = match message.role {
        Role::User => instruction(&message.text),
        Role::Assistant => None,
    };
    let (who, text) = match (message.role, instructed) {
        (Role::User, Some(text)) => (sent_by_assistant(language), text),
        (Role::User, None) => (
            tr_for(language, "personal.you", "You"),
            message.text.as_str(),
        ),
        (Role::Assistant, _) => (
            tr_for(language, "uia_sessions.agent", "Agent"),
            message.text.as_str(),
        ),
    };
    let time = message.at.map_or_else(
        || tr_for(language, "uia_sessions.time_unknown", "Time unknown").to_owned(),
        |at| at.to_string(),
    );
    let mut line = format!("{who} · {time}");
    if message.truncated {
        line.push_str(" · ");
        line.push_str(tr_for(language, "personal.truncated", "Truncated"));
    }
    line.push_str("  ·  ");
    line.push_str(&text.replace('\n', "\n    "));
    line
}

/// One answer as text, options and the exact next CLI commands.
#[derive(Default)]
struct Page {
    text: Vec<String>,
    options: Vec<OptionRow>,
    commands: Vec<String>,
}

impl Page {
    /// Says first what happened before.
    fn after(mut self, mut notes: Vec<String>) -> Self {
        notes.append(&mut self.text);
        self.text = notes;
        self
    }

    fn back(mut self, language: UiLanguage) -> Self {
        self.options.push(offer(
            tr_for(language, "uia_sessions.list", "Show the chats").into(),
            Action::Open,
        ));
        self
    }

    fn show(&mut self, language: UiLanguage, session: &SessionId) {
        self.options.push(offer(
            tr_for(language, "uia_sessions.show", "Show this chat").into(),
            Action::Show {
                session: session.clone(),
                offset: 0,
            },
        ));
        self.commands.push(show_command(session, 0));
    }

    /// One page of the history, oldest first.
    fn messages(
        &mut self,
        language: UiLanguage,
        session: &SessionId,
        rows: &[Message],
        next: Option<u64>,
    ) {
        if rows.is_empty() {
            self.text
                .push(tr_for(language, "uia_sessions.no_messages", "No messages.").into());
        }
        let lines = rows.iter().rev().map(|row| message_line(language, row));
        self.text.extend(lines);
        if let Some(before) = next {
            self.options.push(offer(
                tr_for(language, "uia_sessions.older", "Older messages").into(),
                Action::History {
                    session: session.clone(),
                    before: Some(before),
                },
            ));
            self.commands.push(format!(
                "sessions history --session {} --before {before}",
                quoted(session.as_str())
            ));
        }
    }
}

/// The chats that the scopes of the other rights name.
fn chosen(rights: &[Grant]) -> Vec<&SessionId> {
    let mut found = Vec::new();
    for right in OPENING {
        if let Some(Scope::Selected { sessions }) = granted(rights, right) {
            for session in sessions {
                if !found.contains(&session) {
                    found.push(session);
                }
            }
        }
    }
    found
}

fn list_page(language: UiLanguage, reply: &Reply, offset: u16) -> Page {
    let rights = &reply.rights;
    let mut page = Page::default();
    if let Outcome::Sessions { rows, next_offset } = &reply.result {
        if rows.is_empty() {
            page.text
                .push(tr_for(language, "uia_sessions.empty", "No chats.").into());
        }
        for row in rows {
            let label = format!(
                "{} · {} · {}",
                row_name(language, row),
                state_name(language, row.state),
                changed_at(language, row.updated_at)
            );
            page.options.push(offer(
                label,
                Action::Show {
                    session: row.session.clone(),
                    offset,
                },
            ));
            page.commands.push(show_command(&row.session, offset));
        }
        if let Some(offset) = *next_offset {
            page.options
                .push(next_page(language, Action::Page { offset }));
            page.commands
                .push(format!("sessions list --offset {offset}"));
        }
    } else {
        hidden_list(language, rights, &mut page);
    }
    if granted(rights, Right::ApprovalNotices).is_some() {
        page.options.push(offer(
            tr_for(language, "uia_sessions.notices", "Open approvals").into(),
            Action::Notices { offset: 0 },
        ));
        page.commands.push("sessions notices".into());
    }
    page.options.push(offer(
        tr_for(language, "uia_sessions.reload", "Reload").into(),
        if offset == 0 {
            Action::Open
        } else {
            Action::Page { offset }
        },
    ));
    page
}

/// What can be opened without the right to see the list.
fn hidden_list(language: UiLanguage, rights: &[Grant], page: &mut Page) {
    let named = chosen(rights);
    let every = OPENING
        .into_iter()
        .any(|right| matches!(granted(rights, right), Some(Scope::All {})));
    if named.is_empty() && !every {
        // The notices have their own option.
        if granted(rights, Right::ApprovalNotices).is_none() {
            page.text.push(refused(language).into());
        }
        return;
    }
    if every {
        page.text.push(
            tr_for(
                language,
                "uia_sessions.all_hidden",
                "This device may open every chat but not see the list. Open a chat by its ID on the command line.",
            )
            .into(),
        );
    }
    if !named.is_empty() {
        page.text.push(not_shared(language).into());
    }
    for session in named {
        page.options.push(offer(
            session.as_str().to_owned(),
            Action::Show {
                session: session.clone(),
                offset: 0,
            },
        ));
        page.commands.push(show_command(session, 0));
    }
}

fn not_shared(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "uia_sessions.not_shared",
        "Name and state are not shared with this device.",
    )
}

fn next_page(language: UiLanguage, action: Action) -> OptionRow {
    offer(
        tr_for(language, "uia_sessions.next", "Next page").into(),
        action,
    )
}

/// What the history of a chat gave.
enum Messages {
    /// Not shared with this device.
    Withheld,
    /// Shared, but not readable just now.
    Unread,
    /// Newest first.
    Read {
        rows: Vec<Message>,
        next: Option<u64>,
    },
}

/// Everything known about one chat. Without a row its state and revision are
/// unknown.
struct Card<'a> {
    session: &'a SessionId,
    row: Option<&'a Row>,
    offset: u16,
    messages: &'a Messages,
    /// A text that was not sent.
    draft: &'a str,
}

fn chat_page(language: UiLanguage, card: &Card<'_>, rights: &[Grant], review: &str) -> Page {
    let session = card.session;
    let mut page = Page::default();
    let state = card.row.map(|row| row.state);
    if let Some(row) = card.row {
        page.text.push(row_name(language, row).to_owned());
        page.text.push(state_name(language, row.state).into());
        page.text.push(changed_at(language, row.updated_at));
        if let Some(created) = row.created_at {
            page.text.push(tr_args_for(
                language,
                "uia_sessions.created_at",
                "Created {time}",
                &[("time", &created.to_string())],
            ));
        }
        if row.state == ChatState::WaitingForApproval {
            page.text.push(waits_for_approval(language).into());
        }
    } else {
        page.text.push(session.as_str().to_owned());
        page.text.push(not_shared(language).into());
    }
    let mut after = None;
    match card.messages {
        Messages::Withheld => {}
        Messages::Unread => page.text.push(
            tr_for(
                language,
                "uia_sessions.unread",
                "The messages cannot be read right now.",
            )
            .into(),
        ),
        Messages::Read { rows, next } => {
            page.messages(language, session, rows, *next);
            after = Some(rows.first().map_or(0, |row| row.sequence));
        }
    }
    if permits(rights, Right::Follow, session) {
        page.options.push(offer(
            tr_for(language, "uia_sessions.follow", "Follow this chat").into(),
            Action::Follow {
                session: session.clone(),
                after,
            },
        ));
        page.commands.push(follow_command(session, after));
    }
    let expected = card.row.map(|row| row.revision);
    let steers = permits(rights, Right::Steer, session);
    let cancels = permits(rights, Right::Cancel, session);
    let tell = steers && takes_instruction(state);
    let stop = cancels && can_stop(state);
    if tell {
        if !card.draft.is_empty() {
            page.text.push(
                tr_for(
                    language,
                    "uia_sessions.kept",
                    "Your text is kept. Nothing of it was sent.",
                )
                .into(),
            );
        }
        page.options.push(OptionRow {
            label: tell_name(language).into(),
            command: Command::EditNote(NoteEditor::Chat(TextInput {
                session: session.clone(),
                expected,
                draft: card.draft.to_owned(),
                review: review.to_owned(),
            })),
            confirmation: None,
        });
        page.commands
            .push(command(session, expected, review, Some(card.draft)));
    } else {
        page.text.extend(unsent(language, card.draft));
    }
    if stop {
        page.options.push(offer(
            stop_name(language).into(),
            Action::Preview {
                session: session.clone(),
                expected,
                order: Order::Stop,
                review: review.to_owned(),
            },
        ));
        page.commands.push(command(session, expected, review, None));
    }
    if (steers || cancels) && !tell && !stop {
        page.text.push(
            tr_for(
                language,
                "uia_sessions.nothing",
                "This device cannot change anything about this chat right now.",
            )
            .into(),
        );
    }
    page.options.push(offer(
        tr_for(language, "uia_sessions.reload", "Reload").into(),
        Action::Show {
            session: session.clone(),
            offset: card.offset,
        },
    ));
    page
}

fn follow_page(
    language: UiLanguage,
    name: &str,
    session: &SessionId,
    events: &[Event],
    reply: &Reply,
) -> Page {
    let Outcome::Followed {
        next,
        ended,
        state,
        state_at,
        ..
    } = &reply.result
    else {
        return Page::default();
    };
    let state = state.unwrap_or(ChatState::Unknown);
    let mut page = Page {
        text: vec![name.to_owned(), state_name(language, state).into()],
        ..Page::default()
    };
    page.text
        .extend(state_at.map(|at| changed_at(language, at)));
    if state == ChatState::WaitingForApproval {
        page.text.push(waits_for_approval(language).into());
    }
    if events.is_empty() {
        page.text
            .push(tr_for(language, "uia_sessions.nothing_new", "Nothing new yet.").into());
    }
    page.text.extend(events.iter().map(|event| match event {
        Event::State { at, state, .. } => format!("{} · {at}", state_name(language, *state)),
        Event::Message { message } => message_line(language, message),
    }));
    if *ended {
        page.text
            .push(tr_for(language, "uia_sessions.ended", "This chat has ended.").into());
    } else {
        page.options.push(offer(
            tr_for(language, "uia_sessions.keep_following", "Keep following").into(),
            Action::Follow {
                session: session.clone(),
                after: Some(*next),
            },
        ));
        page.commands.push(follow_command(session, Some(*next)));
    }
    page
}

/// Which chats wait. No option here answers an approval.
fn notices_page(
    language: UiLanguage,
    known: &State,
    rows: &[Notice],
    next_offset: Option<u16>,
    rights: &[Grant],
) -> Page {
    let mut page = Page::default();
    if rows.is_empty() {
        page.text.push(
            tr_for(
                language,
                "uia_sessions.no_notices",
                "No chat waits for an approval.",
            )
            .into(),
        );
    }
    let mut offered: Vec<&SessionId> = Vec::new();
    for row in rows {
        let name = known.name(&row.session);
        page.text.push(tr_args_for(
            language,
            "uia_sessions.notice",
            "Chat {chat} has been waiting for an approval since {time}",
            &[("chat", name), ("time", &row.requested_at.to_string())],
        ));
        if !opens(rights, &row.session) || offered.contains(&&row.session) {
            continue;
        }
        offered.push(&row.session);
        page.options.push(offer(
            tr_args_for(
                language,
                "uia_sessions.show_named",
                "Show {chat}",
                &[("chat", name)],
            ),
            Action::Show {
                session: row.session.clone(),
                offset: 0,
            },
        ));
        page.commands.push(show_command(&row.session, 0));
    }
    if !rows.is_empty() {
        page.text.push(waits_for_approval(language).into());
    }
    if let Some(offset) = next_offset {
        page.options
            .push(next_page(language, Action::Notices { offset }));
        page.commands
            .push(format!("sessions notices --offset {offset}"));
    }
    page
}

fn tell_name(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_sessions.tell", "Give an instruction")
}

fn stop_name(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_sessions.stop", "Stop the running reply")
}

fn change_name(language: UiLanguage, change: &Change) -> &'static str {
    match change {
        Change::Steer { .. } => tell_name(language),
        Change::Cancel { .. } => stop_name(language),
    }
}

/// What a confirmed change does and does not do.
fn effect(language: UiLanguage, change: &Change) -> &'static str {
    let (key, english) = match change {
        Change::Steer { .. } => (
            "uia_sessions.effect_tell",
            "The instruction appears in the chat and runs with the rights of that chat. It answers no approval.",
        ),
        Change::Cancel { .. } => (
            "uia_sessions.effect_stop",
            "Only the running reply ends. Waiting messages stay, and no approval is answered.",
        ),
    };
    tr_for(language, key, english)
}

fn preview_page(language: UiLanguage, name: &str, order: Confirmed) -> Page {
    let mut exact = format!("{}\n{name}", change_name(language, &order.change));
    if let Change::Steer { text, .. } = &order.change {
        exact.push_str("\n\n");
        exact.push_str(text);
    }
    exact.push_str("\n\n");
    exact.push_str(effect(language, &order.change));
    let label = match &order.change {
        Change::Steer { .. } => tr_for(
            language,
            "uia_sessions.confirm_tell",
            "Send this instruction now",
        ),
        Change::Cancel { .. } => {
            tr_for(language, "uia_sessions.confirm_stop", "Stop this reply now")
        }
    };
    Page {
        text: vec![exact.clone()],
        commands: vec![confirm_command(&order)],
        options: vec![OptionRow {
            label: label.into(),
            command: Command::Domain(Domain::Sessions(Action::Apply(Box::new(order)))),
            confirmation: Some(exact),
        }],
    }
}

fn outcome_text(language: UiLanguage, change: &Change, state: Done) -> &'static str {
    let (key, english) = match (state, change) {
        (Done::Requested, Change::Cancel { .. }) => (
            "uia_sessions.stop_requested",
            "Stop requested. It is not confirmed yet that the chat has stopped.",
        ),
        (Done::Requested, Change::Steer { .. }) => (
            "uia_sessions.tell_requested",
            "Instruction requested. It is not confirmed yet that the chat has it.",
        ),
        (Done::Accepted, _) => (
            "uia_sessions.accepted",
            "The instruction is in the queue of the chat. This does not show that it was followed.",
        ),
        (Done::Ended, _) => (
            "uia_sessions.stopped",
            "Stopped. The running reply has ended. Waiting messages stay.",
        ),
        (Done::AlreadyEnded, _) => (
            "uia_sessions.already_ended",
            "Nothing was running any more. Nothing was stopped.",
        ),
        (Done::OutcomeUnknown, _) => (
            "uia_sessions.unknown",
            "The outcome is unknown. Nothing is sent again. Look at the chat.",
        ),
    };
    tr_for(language, key, english)
}

/// Only a look at the chat, never a new attempt.
fn unknown_page(language: UiLanguage, session: &SessionId) -> Page {
    let mut page = Page {
        text: vec![
            tr_for(
                language,
                "uia_sessions.unknown",
                "The outcome is unknown. Nothing is sent again. Look at the chat.",
            )
            .into(),
        ],
        ..Page::default()
    };
    page.show(language, session);
    page
}

/// A final outcome offers only a look at the chat. A requested change can be
/// checked while its review lasts.
fn receipt_page(
    language: UiLanguage,
    order: &Confirmed,
    state: Done,
    recorded_at: Option<Timestamp>,
    now: Timestamp,
) -> Page {
    let session = order.change.session();
    if state == Done::OutcomeUnknown {
        return unknown_page(language, session);
    }
    let mut page = Page {
        text: vec![outcome_text(language, &order.change, state).into()],
        ..Page::default()
    };
    if let Some(at) = recorded_at {
        page.text
            .push(format!("{} · {at}", change_name(language, &order.change)));
    }
    if state == Done::Requested {
        if now < order.until {
            page.options.push(offer(
                tr_for(
                    language,
                    "uia_sessions.check",
                    "Check whether it is confirmed",
                )
                .into(),
                Action::Check(Box::new(order.clone())),
            ));
            page.commands
                .push(format!("{} --again", confirm_command(order)));
        } else {
            page.text.push(
                tr_for(
                    language,
                    "uia_sessions.check_ended",
                    "This request can no longer be checked. Look at the state of the chat.",
                )
                .into(),
            );
        }
    }
    page.show(language, session);
    page
}

/// The display would turn a tab into a space, so it is written out.
fn quoted(text: &str) -> String {
    format!(
        "'{}'",
        text.replace('\'', r"'\''").replace('\t', r"'$'\t''")
    )
}

fn show_command(session: &SessionId, offset: u16) -> String {
    let mut line = format!("sessions show --session {}", quoted(session.as_str()));
    if offset > 0 {
        line.push_str(&format!(" --offset {offset}"));
    }
    line
}

fn follow_command(session: &SessionId, after: Option<u64>) -> String {
    let mut line = format!("sessions follow --session {}", quoted(session.as_str()));
    if let Some(after) = after {
        line.push_str(&format!(" --after {after}"));
    }
    line
}

/// `text` belongs to an instruction. An empty one is still to be written.
fn command(session: &SessionId, expected: Option<u64>, review: &str, text: Option<&str>) -> String {
    let name = if text.is_some() { "tell" } else { "stop" };
    let mut line = format!("sessions {name} --session {}", quoted(session.as_str()));
    if let Some(expected) = expected {
        line.push_str(&format!(" --expected {expected}"));
    }
    line.push_str(&format!(" --review {review}"));
    match text {
        Some("") => line.push_str(" --text TEXT"),
        Some(text) => line.push_str(&format!(" --text {}", quoted(text))),
        None => {}
    }
    line
}

fn confirm_command(order: &Confirmed) -> String {
    let (session, expected, text) = match &order.change {
        Change::Steer {
            session,
            expected,
            text,
        } => (session, *expected, Some(text.as_str())),
        Change::Cancel { session, expected } => (session, *expected, None),
    };
    format!(
        "{} --confirm {} --until {} --request {}",
        command(session, Some(expected), &order.review, text),
        order.approval,
        order.until,
        order.request_id
    )
}

#[cfg(test)]
mod tests {
    use clap::Parser as _;
    use harw_tui::assistant_instruction::MARKER;

    use super::*;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    const LANGUAGE: UiLanguage = UiLanguage::English;
    const STATES: [ChatState; 9] = [
        ChatState::Idle,
        ChatState::Running,
        ChatState::WaitingForApproval,
        ChatState::WaitingForChild,
        ChatState::Queued,
        ChatState::Interrupted,
        ChatState::Failed,
        ChatState::Closed,
        ChatState::Unknown,
    ];
    /// The end of a right that a page must never show.
    const RIGHT_END: &str = "2031-02-03";

    #[derive(clap::Parser)]
    struct Shell {
        #[command(flatten)]
        arguments: Arguments,
    }

    fn parsed(line: &str) -> TestResult<Action> {
        // The texts contain no quoted quotes here, so this split is exact.
        let line = line.strip_prefix("sessions ").ok_or("command")?;
        let mut words = vec!["sessions".to_owned()];
        for (index, part) in line.split('\'').enumerate() {
            if index % 2 == 1 {
                words.push(part.to_owned());
            } else {
                words.extend(part.split_whitespace().map(str::to_owned));
            }
        }
        Ok(Shell::try_parse_from(words)?.arguments.action()?)
    }

    fn id(session: &str) -> TestResult<SessionId> {
        Ok(SessionId::try_from_str(session)?)
    }

    fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    fn grant(right: Right, scope: Scope) -> TestResult<Grant> {
        Ok(Grant {
            right,
            revision: NonZeroU64::MIN,
            scope,
            expires_at: format!("{RIGHT_END}T04:05:06Z").parse()?,
        })
    }

    /// Every named right for exactly the chat `s-1`.
    fn rights(rights: &[Right]) -> TestResult<Vec<Grant>> {
        rights
            .iter()
            .map(|right| {
                let sessions = vec![id("s-1")?];
                grant(*right, Scope::Selected { sessions })
            })
            .collect()
    }

    fn row(state: ChatState) -> TestResult<Row> {
        Ok(Row {
            session: id("s-1")?,
            revision: 7,
            name: Some("Build".into()),
            state,
            created_at: None,
            updated_at: at(60)?,
        })
    }

    fn message(sequence: u64, role: Role, text: &str) -> Message {
        Message {
            sequence,
            at: None,
            role,
            text: text.into(),
            truncated: false,
        }
    }

    fn page(row: Option<&Row>, rights: &[Grant], messages: &Messages) -> TestResult<Page> {
        let session = id("s-1")?;
        let card = Card {
            session: &session,
            row,
            offset: 0,
            messages,
            draft: "",
        };
        Ok(chat_page(LANGUAGE, &card, rights, "page"))
    }

    /// Whether a page offers an instruction and a stop.
    fn offers(page: &Page) -> (bool, bool) {
        let tell = page
            .options
            .iter()
            .any(|row| matches!(&row.command, Command::EditNote(NoteEditor::Chat(_))));
        let stop = page.options.iter().any(|row| {
            matches!(
                &row.command,
                Command::Domain(Domain::Sessions(Action::Preview {
                    order: Order::Stop,
                    ..
                }))
            )
        });
        (tell, stop)
    }

    fn acts(page: &Page) -> bool {
        page.commands
            .iter()
            .any(|line| line.contains("--confirm") || line.contains("--again"))
            || page.options.iter().any(|row| {
                !matches!(
                    &row.command,
                    Command::Domain(Domain::Sessions(Action::Show { .. } | Action::Open))
                )
            })
    }

    fn reply(rights: Vec<Grant>, result: Outcome) -> TestResult<Reply> {
        Ok(Reply {
            instance: serde_json::from_value(json!({
                "key": {"scope": {"issuer": "issuer", "issuer_key_fingerprint": vec![1u8; 32],
                    "tenant": "t", "user_id": "owner"}, "instance_id": "one"},
                "coordinator": {"node": "host", "key_fingerprint": vec![2u8; 32], "epoch": 1},
            }))?,
            definition: serde_json::from_value(json!({
                "id": "fixture", "revision": 1, "digest": "ab".repeat(32),
            }))?,
            config_revision: NonZeroU64::MIN,
            grant_revision: NonZeroU64::MIN,
            sharing_revision: NonZeroU64::MIN,
            node: serde_json::from_value(json!("host"))?,
            checked_at: at(100)?,
            expires_at: at(190)?,
            rights,
            result,
        })
    }

    fn confirmed(change: Change) -> TestResult<Confirmed> {
        Ok(Confirmed {
            request_id: "chat-1".into(),
            change,
            approval: "cd".repeat(32),
            until: at(100)?,
            review: "page".into(),
        })
    }

    fn same(left: &Confirmed, right: &Confirmed) -> bool {
        left.request_id == right.request_id
            && left.change == right.change
            && left.approval == right.approval
            && left.until == right.until
            && left.review == right.review
    }

    fn stop() -> TestResult<Change> {
        Ok(Order::Stop.change(id("s-1")?, 7))
    }

    fn tell(text: &str) -> TestResult<Change> {
        Ok(Order::Tell(text.into()).change(id("s-1")?, 7))
    }

    #[test]
    fn the_marker_is_the_one_of_the_host() {
        assert_eq!(
            MARKER,
            harw_session_host::host::session_control::STEER_MARKER
        );
    }

    #[test]
    fn every_right_and_its_scope_decide_alone() -> TestResult {
        let row = row(ChatState::Running)?;
        for (right, expected) in [
            (Right::ObserveMetadata, (false, false)),
            (Right::ReadHistory, (false, false)),
            (Right::Follow, (false, false)),
            (Right::ApprovalNotices, (false, false)),
            (Right::Steer, (true, false)),
            (Right::Cancel, (false, true)),
        ] {
            let page = page(Some(&row), &rights(&[right])?, &Messages::Withheld)?;
            assert_eq!(offers(&page), expected, "{right:?}");
            let follows = page.options.iter().any(|row| {
                matches!(
                    &row.command,
                    Command::Domain(Domain::Sessions(Action::Follow { .. }))
                )
            });
            assert_eq!(follows, right == Right::Follow, "{right:?}");
        }
        // The same right for another chat permits nothing here.
        let other = Scope::Selected {
            sessions: vec![id("s-2")?],
        };
        let foreign = [
            grant(Right::Steer, other.clone())?,
            grant(Right::Cancel, other.clone())?,
            grant(Right::Follow, other)?,
        ];
        let page = page(Some(&row), &foreign, &Messages::Withheld)?;
        assert_eq!(offers(&page), (false, false));
        assert!(!opens(&foreign, &id("s-1")?) && opens(&foreign, &id("s-2")?));
        assert!(!opens(&rights(&[Right::ApprovalNotices])?, &id("s-1")?));
        Ok(())
    }

    #[test]
    fn the_state_limits_what_is_offered() -> TestResult {
        let both = rights(&[Right::Steer, Right::Cancel])?;
        for (state, expected) in [
            (ChatState::Idle, (true, false)),
            (ChatState::Running, (true, true)),
            (ChatState::WaitingForApproval, (true, false)),
            (ChatState::WaitingForChild, (true, true)),
            (ChatState::Queued, (true, true)),
            (ChatState::Interrupted, (false, false)),
            (ChatState::Failed, (true, false)),
            (ChatState::Closed, (false, false)),
            (ChatState::Unknown, (true, true)),
        ] {
            let page = page(Some(&row(state)?), &both, &Messages::Withheld)?;
            assert_eq!(offers(&page), expected, "{state:?}");
            let waits = page
                .text
                .iter()
                .any(|line| line.contains("only be answered in the chat itself"));
            assert_eq!(waits, state == ChatState::WaitingForApproval, "{state:?}");
        }
        // Nothing was reported, so the host decides, and the revision stays
        // unknown.
        let page = page(None, &both, &Messages::Withheld)?;
        assert_eq!(offers(&page), (true, true));
        assert!(page.options.iter().any(|row| matches!(
            &row.command,
            Command::Domain(Domain::Sessions(Action::Preview { expected: None, .. }))
        )));
        assert!(
            page.commands
                .iter()
                .all(|line| !line.contains("--expected"))
        );
        Ok(())
    }

    #[test]
    fn an_unsent_text_is_never_lost() -> TestResult {
        let session = id("s-1")?;
        let both = rights(&[Right::Steer, Right::Cancel])?;
        for (state, granted, offered) in [
            (ChatState::Running, &both[..], true),
            (ChatState::Closed, &both[..], false),
            (ChatState::Interrupted, &both[..], false),
            (ChatState::Running, &both[1..], false),
        ] {
            let row = row(state)?;
            let card = Card {
                session: &session,
                row: Some(&row),
                offset: 0,
                messages: &Messages::Withheld,
                draft: "Run the tests\nthen stop",
            };
            let page = chat_page(LANGUAGE, &card, granted, "page");
            let filled = page.options.iter().any(|row| {
                matches!(
                    &row.command,
                    Command::EditNote(NoteEditor::Chat(input)) if input.draft == card.draft
                )
            });
            let shown = page
                .text
                .iter()
                .any(|line| line == "This text was not sent:\n    Run the tests\n    then stop");
            assert_eq!((filled, shown), (offered, !offered), "{state:?}");
        }
        assert!(unsent(LANGUAGE, "").is_none());
        Ok(())
    }

    #[test]
    fn the_end_of_a_right_is_shown_nowhere() -> TestResult {
        let all = rights(&OPENING)?;
        let shown = shared(&all);
        assert_eq!(
            shown[3],
            json!({"right": "steer", "scope": {"kind": "selected", "sessions": ["s-1"]}})
        );
        assert!(!shown.to_string().contains(RIGHT_END));
        let row = row(ChatState::Running)?;
        let chat = page(Some(&row), &all, &Messages::Withheld)?;
        let list = list_page(
            LANGUAGE,
            &reply(
                all,
                Outcome::Sessions {
                    rows: vec![row],
                    next_offset: None,
                },
            )?,
            0,
        );
        for page in [chat, list] {
            let labels = page.options.iter().map(|row| &row.label);
            for text in page.text.iter().chain(&page.commands).chain(labels) {
                assert!(!text.contains(RIGHT_END), "{text}");
            }
        }
        Ok(())
    }

    #[test]
    fn a_hidden_list_names_only_the_chosen_chats() -> TestResult {
        let chosen = reply(
            rights(&[Right::Steer, Right::Cancel, Right::ApprovalNotices])?,
            Outcome::Rights {},
        )?;
        let page = list_page(LANGUAGE, &chosen, 0);
        assert!(page.text.iter().any(|row| row.contains("not shared")));
        assert_eq!(page.options[0].label, "s-1");
        assert!(matches!(
            &page.options[1].command,
            Command::Domain(Domain::Sessions(Action::Notices { offset: 0 }))
        ));
        assert_eq!(page.options.len(), 3);

        let every = reply(
            vec![grant(Right::ReadHistory, Scope::All {})?],
            Outcome::Rights {},
        )?;
        let page = list_page(LANGUAGE, &every, 0);
        assert!(page.text[0].contains("not see the list"));
        assert_eq!(page.options.len(), 1);
        Ok(())
    }

    #[test]
    fn a_change_is_sent_only_after_its_exact_confirmation() -> TestResult {
        for change in [stop()?, tell("- Run the tests\nthen stop")?] {
            let order = confirmed(change)?;
            let page = preview_page(LANGUAGE, "Build", order.clone());
            assert_eq!(page.options.len(), 1);
            let question = page.options[0].confirmation.as_deref().ok_or("question")?;
            assert!(question.contains("Build"));
            assert!(question.contains(effect(LANGUAGE, &order.change)));
            assert!(question.contains(&draft(&order.change)));
            for command in [
                page.options[0].command.clone(),
                Command::Domain(Domain::Sessions(parsed(&page.commands[0])?)),
            ] {
                let Command::Domain(Domain::Sessions(Action::Apply(sent))) = command else {
                    return Err("apply".into());
                };
                assert!(same(&sent, &order));
            }
            for part in [
                " --request chat-1",
                " --until 1970-01-01T00:01:40Z",
                " --expected 7",
            ] {
                let line = page.commands[0].replace(part, "");
                assert_ne!(line, page.commands[0]);
                assert!(parsed(&line).is_err(), "{part}");
            }
        }
        assert!(
            parsed("sessions stop --session 's-1' --expected 7 --review page --again").is_err()
        );
        assert!(matches!(
            parsed("sessions stop --session 's-1' --review page")?,
            Action::Preview {
                expected: None,
                order: Order::Stop,
                ..
            }
        ));
        Ok(())
    }

    #[test]
    fn a_requested_stop_is_not_shown_as_a_stop() -> TestResult {
        let order = confirmed(stop()?)?;
        let recorded = Some(at(50)?);
        let page = receipt_page(LANGUAGE, &order, Done::Requested, recorded, at(99)?);
        assert!(page.text[0].contains("requested") && page.text[0].contains("not confirmed"));
        assert!(matches!(
            &page.options[0].command,
            Command::Domain(Domain::Sessions(Action::Check(again))) if same(again, &order)
        ));
        assert!(matches!(
            parsed(&page.commands[0])?,
            Action::Check(again) if same(&again, &order)
        ));

        // The request can no longer be repeated, and the page says so.
        let page = receipt_page(LANGUAGE, &order, Done::Requested, recorded, order.until);
        assert!(!acts(&page));
        assert!(
            page.text
                .iter()
                .any(|row| row.contains("no longer be checked"))
        );

        for state in [Done::Ended, Done::AlreadyEnded] {
            let page = receipt_page(LANGUAGE, &order, state, recorded, at(99)?);
            assert!(!acts(&page), "{state:?}");
        }
        Ok(())
    }

    #[test]
    fn an_unknown_outcome_offers_no_new_attempt() -> TestResult {
        for change in [stop()?, tell("Run the tests")?] {
            let order = confirmed(change)?;
            let received = receipt_page(
                LANGUAGE,
                &order,
                Done::OutcomeUnknown,
                Some(at(50)?),
                at(60)?,
            );
            let missing = unknown_page(LANGUAGE, order.change.session());
            for page in [received, missing] {
                let page = page.back(LANGUAGE);
                assert!(page.text[0].contains("unknown") && page.text[0].contains("sent again"));
                assert!(!acts(&page));
                assert_eq!(page.commands, ["sessions show --session 's-1'"]);
            }
        }
        Ok(())
    }

    #[test]
    fn a_notice_offers_only_a_look() -> TestResult {
        let rows = [Notice {
            notice: "ef".repeat(32),
            session: id("s-1")?,
            requested_at: at(50)?,
        }];
        let mut known = State::default();
        let only = rights(&[Right::ApprovalNotices])?;
        let page = notices_page(LANGUAGE, &known, &rows, None, &only);
        assert!(page.options.is_empty() && page.commands.is_empty());
        assert!(page.text[0].contains("s-1"));
        assert!(page.text[1].contains("only be answered in the chat itself"));

        known.names.insert(id("s-1")?, "Build".into());
        let more = rights(&[Right::ApprovalNotices, Right::ReadHistory])?;
        let page = notices_page(LANGUAGE, &known, &rows, Some(20), &more);
        assert!(page.text[0].contains("Build"));
        assert_eq!(page.options.len(), 2);
        assert!(page.options.iter().all(|row| matches!(
            &row.command,
            Command::Domain(Domain::Sessions(
                Action::Show { .. } | Action::Notices { offset: 20 }
            ))
        )));
        Ok(())
    }

    #[test]
    fn history_is_oldest_first_and_names_the_assistant() -> TestResult {
        let marked = format!("{MARKER}Run the tests\nthen stop");
        let messages = Messages::Read {
            rows: vec![
                message(9, Role::Assistant, &marked),
                message(8, Role::User, &marked),
                message(5, Role::User, "Hello"),
            ],
            next: Some(5),
        };
        let all = rights(&[Right::ReadHistory, Right::Follow])?;
        let page = page(None, &all, &messages)?;
        let lines = &page.text[page.text.len() - 3..];
        assert_eq!(lines[0], "You · Time unknown  ·  Hello");
        assert_eq!(
            lines[1],
            "Sent by the assistant · Time unknown  ·  Run the tests\n    then stop"
        );
        // An answer that only quotes the marker keeps it.
        assert!(lines[2].starts_with("Agent · ") && lines[2].contains(MARKER));
        assert!(matches!(
            &page.options[0].command,
            Command::Domain(Domain::Sessions(Action::History {
                before: Some(5),
                ..
            }))
        ));
        assert!(matches!(
            &page.options[1].command,
            Command::Domain(Domain::Sessions(Action::Follow { after: Some(9), .. }))
        ));
        Ok(())
    }

    #[test]
    fn following_ends_with_the_chat() -> TestResult {
        for ended in [false, true] {
            let reply = reply(
                rights(&[Right::Follow])?,
                Outcome::Followed {
                    session: id("s-1")?,
                    rows: Vec::new(),
                    next: 4,
                    ended,
                    state: None,
                    state_at: None,
                },
            )?;
            let page = follow_page(LANGUAGE, "Build", &id("s-1")?, &[], &reply);
            assert!(page.text.iter().any(|row| row == "State unknown"));
            assert_eq!(page.options.is_empty(), ended);
            assert_eq!(page.commands.is_empty(), ended);
        }
        Ok(())
    }

    #[test]
    fn every_request_has_its_own_valid_name() -> Result<(), String> {
        let (first, second) = (request_id()?, request_id()?);
        assert_ne!(first, second);
        assert!(first.len() <= 80 && first.starts_with("chat-"));
        assert!(
            first
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
        );
        Ok(())
    }

    #[test]
    fn a_printed_text_keeps_its_quotes_and_tabs() {
        assert_eq!(quoted("it's"), r"'it'\''s'");
        assert_eq!(quoted("a\tb"), r"'a'$'\t''b'");
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_state_outcome_and_effect_is_translated() -> TestResult {
        let german = UiLanguage::German;
        for state in STATES {
            assert_ne!(state_name(german, state), state_name(LANGUAGE, state));
        }
        for change in [stop()?, tell("Run the tests")?] {
            assert_ne!(change_name(german, &change), change_name(LANGUAGE, &change));
            assert_ne!(effect(german, &change), effect(LANGUAGE, &change));
            for state in [
                Done::Requested,
                Done::Accepted,
                Done::Ended,
                Done::AlreadyEnded,
                Done::OutcomeUnknown,
            ] {
                assert_ne!(
                    outcome_text(german, &change, state),
                    outcome_text(LANGUAGE, &change, state)
                );
            }
        }
        for text in [
            busy,
            refused,
            gone,
            conflict,
            waits_for_approval,
            not_shared,
        ] {
            assert_ne!(text(german), text(LANGUAGE));
        }
        assert_ne!(unsent(german, "text"), unsent(LANGUAGE, "text"));
        Ok(())
    }
}
