//! A foreground send is attempted once. Only a verified completed pair
//! yields an export. Recovery never prepares a new message or starts work.

use std::{fs::File, io::Write as _, num::NonZeroU64, os::fd::AsFd as _, path::Path, pin::pin};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_tui::hosted::personal::{
    LiveView, TurnChoice, View, applied_text,
    slots::{
        Domain,
        live::{Action, LiveNotice, LivePhase, LiveReply, LiveUpdate, notice_text},
    },
};
use harw_types::ItemId;
use harwness_sdk::{
    AssistantConversation, AssistantConversationV2, AssistantEffectiveTurn,
    AssistantHistoryMessage as Message, AssistantHistoryRole, AssistantLiveCursor,
    AssistantPresentationClient, AssistantQueueChoice, AssistantSubmissionError,
    AssistantSubmitIntent, AssistantSubmitOutcome, AssistantSubmitReceipt, AssistantSubmitStatus,
    AssistantSubmitStop, AssistantSubmitV2Intent, AssistantSubmitV2Outcome, AssistantTurnOptions,
    PersonalUiaSelection, RemoteConnectErrorKind, RolloverFailure, SdkError,
};
use serde_json::json;
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Reply, Report, UNAVAILABLE, UNCERTAIN, digest,
    history,
    store::{Pending, Store},
};

const PENDING: &str = "Ein unbestätigter Versand ist offen. Zuerst den Beleg prüfen.";
const EXPORT: &str = "Arbeitsbezug konnte nicht in eine neue private Datei geschrieben werden.";

struct Destination<'a> {
    parent: File,
    name: &'a Path,
}

impl<'a> Destination<'a> {
    fn new(path: &'a Path) -> Result<Self, String> {
        let name = Path::new(path.file_name().ok_or(EXPORT)?);
        let dir = path
            .parent()
            .filter(|dir| !dir.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = File::from(open_dir_nofollow(dir).map_err(|_| EXPORT)?);
        ensure_owned_directory(&parent).map_err(|_| EXPORT)?;
        if !open_beneath(parent.as_fd(), name, OpenMode::read_only())
            .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
        {
            return Err(EXPORT.into());
        }
        Ok(Self { parent, name })
    }

    fn write(self, bytes: &[u8]) -> Result<(), String> {
        let mut file = open_beneath(
            self.parent.as_fd(),
            self.name,
            OpenMode::write_create_new(0o600),
        )
        .map_err(|_| EXPORT)?;
        ensure_private_regular(&file).map_err(|_| EXPORT)?;
        file.write_all(bytes).map_err(|_| EXPORT)?;
        file.sync_all().map_err(|_| EXPORT)?;
        self.parent.sync_all().map_err(|_| EXPORT.into())
    }
}

/// Live view of the selected conversation between two of its connections. It
/// is kept in memory only and retired together with the selection.
#[derive(Default)]
pub(super) struct Live {
    /// Whether the server has a live view. `None` until it was asked.
    pub(super) offered: Option<bool>,
    /// The last view allowed this device to stop and withdraw.
    pub(super) control: bool,
    pub(super) cursor: Option<AssistantLiveCursor>,
    pub(super) reply: LiveReply,
    /// Outcome of a control that no view has shown yet.
    pub(super) notice: Option<LiveNotice>,
}

impl Live {
    /// The cursor belongs to the text and goes with it.
    pub(super) fn forget_text(&mut self) {
        self.reply.clear();
        self.cursor = None;
    }
}

/// What a live view is opened for.
#[derive(Clone, Copy)]
pub(super) enum Purpose<'a> {
    /// Beside the newest page of the conversation.
    Watch,
    /// Beside an own send. Without `own` its place in the queue is unknown.
    Send { own: Option<&'a str> },
    /// Until the saved history has more than `last`.
    History { last: Option<&'a str> },
}

/// Why a live view is over.
pub(super) enum Ending {
    History,
    Unsupported,
    Revoked,
}

/// One conversation visit. The second version knows the queue and names the
/// message for the live view.
enum Visit<'a> {
    First(AssistantConversation<'a>),
    Second(AssistantConversationV2<'a>),
}

enum Intent {
    First(AssistantSubmitIntent),
    Second(AssistantSubmitV2Intent),
}

/// The certain ends without a saved reply.
#[derive(Clone, Copy)]
enum Unsent {
    Stopped,
    Withdrawn,
    QueueFull,
    Failed,
}

enum Sent {
    Completed {
        user: ItemId,
        assistant: ItemId,
        /// What the host applied. The first version does not report it.
        turn: Option<AssistantEffectiveTurn>,
    },
    Uncertain,
    Ended(Unsent),
    /// Refused before dispatch.
    Refused,
}

impl From<Result<AssistantSubmitOutcome, AssistantSubmissionError>> for Sent {
    fn from(outcome: Result<AssistantSubmitOutcome, AssistantSubmissionError>) -> Self {
        match outcome {
            Ok(AssistantSubmitOutcome::Completed {
                user_message,
                assistant_message,
            }) => Self::Completed {
                user: user_message,
                assistant: assistant_message,
                turn: None,
            },
            Ok(AssistantSubmitOutcome::RefreshRequired) => Self::Uncertain,
            // SDK errors are pre-dispatch refusals. Once attempted, even
            // a transport failure is reported as RefreshRequired.
            Err(_) => Self::Refused,
        }
    }
}

impl From<Result<AssistantSubmitV2Outcome, AssistantSubmissionError>> for Sent {
    fn from(outcome: Result<AssistantSubmitV2Outcome, AssistantSubmissionError>) -> Self {
        match outcome {
            Ok(AssistantSubmitV2Outcome::Completed {
                user_message,
                assistant_message,
                turn,
            }) => Self::Completed {
                user: user_message,
                assistant: assistant_message,
                turn: Some(turn),
            },
            Ok(AssistantSubmitV2Outcome::RefreshRequired) => Self::Uncertain,
            Ok(AssistantSubmitV2Outcome::Stopped { .. }) => Self::Ended(Unsent::Stopped),
            Ok(AssistantSubmitV2Outcome::Withdrawn) => Self::Ended(Unsent::Withdrawn),
            Ok(AssistantSubmitV2Outcome::QueueFull) => Self::Ended(Unsent::QueueFull),
            Ok(
                AssistantSubmitV2Outcome::AttachmentRefused { .. }
                | AssistantSubmitV2Outcome::Failed { .. },
            ) => Self::Ended(Unsent::Failed),
            Err(_) => Self::Refused,
        }
    }
}

/// Only an answered refusal of the second version opens the first one.
fn older_server(error: &SdkError) -> bool {
    matches!(
        error,
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if matches!(
                error.kind(),
                RemoteConnectErrorKind::AuthorityDenied | RemoteConnectErrorKind::UnsupportedRoute
            )
    )
}

fn turn_options(choice: TurnChoice, queue: bool) -> AssistantTurnOptions {
    AssistantTurnOptions {
        purposes: choice.purpose.into_iter().collect(),
        restriction: choice.restriction,
        queue: if queue {
            AssistantQueueChoice::Queue
        } else {
            AssistantQueueChoice::CurrentHead
        },
        ..AssistantTurnOptions::default()
    }
}

impl<'a> Visit<'a> {
    /// `None` means that this server would lose the choice. Nothing was
    /// prepared or sent then.
    async fn open(
        client: &AssistantPresentationClient,
        selection: &'a PersonalUiaSelection,
        queue: bool,
        chosen: bool,
    ) -> Result<Option<Self>, String> {
        if queue || chosen {
            match client.open_conversation_v2(selection).await {
                Ok(visit) => return Ok(Some(Self::Second(visit))),
                Err(error) if older_server(&error) => {
                    if chosen {
                        return Ok(None);
                    }
                }
                Err(_) => return Err(UNAVAILABLE.into()),
            }
        }
        let visit = client.open_conversation(selection).await;
        visit
            .map(|visit| Some(Self::First(visit)))
            .map_err(|_| UNAVAILABLE.into())
    }

    /// Newest messages and whether they permit one send.
    async fn page(&mut self) -> Result<(Vec<Message>, bool), String> {
        let size = history::page_size()?;
        match self {
            Self::First(visit) => {
                let page = visit.page(None, size).await.map_err(|_| UNAVAILABLE)?;
                Ok((page.history.messages, page.can_submit))
            }
            Self::Second(visit) => {
                let page = visit
                    .page(None, None, size)
                    .await
                    .map_err(|_| UNAVAILABLE)?;
                let messages = page.messages.into_iter().map(|message| Message {
                    id: message.id,
                    role: message.role,
                    text: message.text,
                    truncated: message.truncated,
                });
                Ok((messages.collect(), page.can_submit))
            }
        }
    }

    /// The message with its receipt and its lookup-only checkpoint.
    fn prepare(
        &self,
        text: &str,
        choice: TurnChoice,
        queue: bool,
    ) -> Result<(Intent, AssistantSubmitReceipt, String), String> {
        const INVALID: &str = "Nachricht ungültig oder neueste Seite abgelaufen.";
        let (intent, receipt, checkpoint) = match self {
            Self::First(visit) => {
                // The first version cannot carry a choice.
                if choice != TurnChoice::default() {
                    return Err(CHANGED.into());
                }
                let intent = visit.prepare_submit(text).map_err(|_| INVALID)?;
                let checkpoint = visit.encode_submit_checkpoint(&intent);
                let receipt = intent.receipt_handle();
                (Intent::First(intent), receipt, checkpoint)
            }
            Self::Second(visit) => {
                let options = turn_options(choice, queue);
                let intent = visit.prepare_submit(text, options).map_err(|_| INVALID)?;
                let checkpoint = visit.encode_submit_checkpoint(&intent);
                let receipt = intent.receipt_handle();
                (Intent::Second(intent), receipt, checkpoint)
            }
        };
        let checkpoint = checkpoint.map_err(|_| UNAVAILABLE)?;
        let checkpoint = String::from_utf8(checkpoint).map_err(|_| UNAVAILABLE)?;
        Ok((intent, receipt, checkpoint))
    }

    /// Sends the prepared message once.
    async fn send(&mut self, intent: Intent) -> Sent {
        match (self, intent) {
            (Self::First(visit), Intent::First(intent)) => {
                visit.submit_prepared(intent).await.into()
            }
            (Self::Second(visit), Intent::Second(intent)) => {
                // A stop goes through the live view, which answers it.
                let stop = AssistantSubmitStop::new();
                visit.submit_prepared(intent, &stop).await.into()
            }
            _ => Sent::Refused,
        }
    }
}

/// Written before dispatch. A crash from here on must retain an inconclusive,
/// read-only lookup.
fn hold(store: &mut Store, revision: NonZeroU64, checkpoint: String) -> Result<(), String> {
    store.edit(|state| {
        let slot = state.current_mut()?;
        if slot.pending.is_some() || slot.snapshot.config_revision != revision {
            return Err(CHANGED.into());
        }
        slot.pending = Some(Pending {
            revision,
            checkpoint,
        });
        Ok(())
    })
}

/// Channels of the terminal during one send.
struct Stage<'a> {
    commands: &'a mut mpsc::Receiver<Command>,
    views: &'a mpsc::Sender<Reply>,
}

impl Chat {
    pub(super) async fn submit(
        &mut self,
        text: &str,
        review: &str,
        export: Option<&Path>,
    ) -> Result<Report, String> {
        let revision = self.sendable()?;
        let destination = export.map(Destination::new).transpose()?;
        let delivered = self
            .deliver(text, review, TurnChoice::default(), revision, None)
            .await?;
        let (sent, receipt) = delivered.ok_or(CHANGED)?;
        self.settle(sent, receipt, destination).await
    }

    /// The same single send with its reply on display while it is written.
    /// The next view after the intermediate one reports the outcome. A server
    /// that does not apply `choice` receives nothing.
    pub(super) async fn submit_shown(
        &mut self,
        text: &str,
        review: &str,
        choice: TurnChoice,
        commands: &mut mpsc::Receiver<Command>,
        views: &mpsc::Sender<Reply>,
    ) -> Result<View, String> {
        self.preview = None;
        let rows = self.refresh(None).await?;
        if self.selection.selected().is_none() {
            self.retire();
            return Ok(self.chooser(&rows)?.view);
        }
        self.probe_work().await?;
        let revision = self.sendable()?;
        let stage = Stage { commands, views };
        let delivered = self
            .deliver(text, review, choice, revision, Some(stage))
            .await?;
        let Some((sent, receipt)) = delivered else {
            return self.show_choice_refused().await;
        };
        let mut report = self.settle(sent, receipt, None).await?;
        self.decorate(&mut report);
        self.verify().await?;
        Ok(report.view)
    }

    /// Nothing was sent. An error here would retire the selection and lose
    /// the typed text, so the refusal is an ordinary view.
    async fn show_choice_refused(&mut self) -> Result<View, String> {
        let mut report = self.history(None, None, None).await?;
        self.decorate(&mut report);
        // An older notice would replace the status below.
        self.live.notice = None;
        report.view.choice_refused = true;
        report.view.status = self
            .label(
                "personal.turn_refused",
                "Nothing was sent. This server does not apply a purpose or restriction. Set both back to send, and choose any memories again.",
            )
            .into();
        self.verify().await?;
        Ok(report.view)
    }

    fn sendable(&self) -> Result<NonZeroU64, String> {
        self.require(Capability::ReadConversation)?;
        let revision = self.require(Capability::SendMessage)?.config_revision;
        if self.store.state().current()?.pending.is_some() {
            return Err(PENDING.into());
        }
        Ok(revision)
    }

    /// `None` means that the server does not apply `choice`. Nothing was
    /// prepared, held or sent then.
    async fn deliver(
        &mut self,
        text: &str,
        review: &str,
        choice: TurnChoice,
        revision: NonZeroU64,
        stage: Option<Stage<'_>>,
    ) -> Result<Option<(Sent, AssistantSubmitReceipt)>, String> {
        self.history = None;
        self.completed = None;
        self.verify().await?;
        // Only a view that can also withdraw lets a message wait.
        let queue = stage.is_some() && self.live.control;
        let chosen = choice != TurnChoice::default();
        let Some(mut visit) =
            Visit::open(&self.client, &self.selection, queue, chosen).await?
        else {
            return Ok(None);
        };
        self.verify().await?;
        let (messages, can_submit) = visit.page().await?;
        if !can_submit || self.page_review(&messages)? != review {
            return Err(CHANGED.into());
        }
        let (intent, receipt, checkpoint) = visit.prepare(text, choice, queue)?;
        self.verify().await?;
        hold(&mut self.store, revision, checkpoint)?;
        self.verify().await?;
        let sent = match stage {
            None => visit.send(intent).await,
            Some(stage) => {
                let (updates, receiver) = watch::channel(LiveUpdate {
                    phase: LivePhase::Connecting,
                    ..LiveUpdate::default()
                });
                let shown = self.sending_view(text, &messages, receiver);
                let shown = match shown {
                    Ok(view) => stage.views.send(Ok(view)).await.map_err(|_| CHANGED.into()),
                    Err(error) => Err(error),
                };
                if let Err(error) = shown {
                    // Nothing was dispatched, so no receipt can matter.
                    drop(visit);
                    self.store.edit(|state| {
                        state.current_mut()?.pending = None;
                        Ok(())
                    })?;
                    return Err(error);
                }
                let mut live = std::mem::take(&mut self.live);
                live.notice = None;
                let sent = self
                    .send_beside(&mut visit, intent, &mut live, &updates, stage.commands)
                    .await;
                drop(visit);
                self.live = live;
                sent
            }
        };
        self.verify().await?;
        Ok(Some((sent, receipt)))
    }

    /// The conversation with the own message, before any reply.
    fn sending_view(
        &self,
        text: &str,
        messages: &[Message],
        updates: watch::Receiver<LiveUpdate>,
    ) -> Result<View, String> {
        let mut view = self
            .report(
                self.label("personal.conversation", "Conversation"),
                json!({}),
            )?
            .view;
        let you = self.label("personal.you", "You");
        let assistant = &self.selected()?.display_name;
        let row = |name: &str, body: &str| format!("{name}  ·  {}", body.replace('\n', "\n    "));
        view.rows = messages
            .iter()
            .map(|message| match message.role {
                AssistantHistoryRole::User => row(you, &self.with_sources(&message.text)),
                AssistantHistoryRole::Assistant => row(assistant, &message.text),
            })
            .chain([row(you, &self.with_sources(text))])
            .collect();
        // The receipt is open only because this send runs.
        view.status.clear();
        view.live = Some(LiveView {
            updates,
            sending: true,
        });
        Ok(view)
    }

    /// Awaits the one send. The live view and the terminal can only add text,
    /// a stop or a withdraw; neither ends or repeats the send.
    async fn send_beside(
        &self,
        visit: &mut Visit<'_>,
        intent: Intent,
        live: &mut Live,
        updates: &watch::Sender<LiveUpdate>,
        commands: &mut mpsc::Receiver<Command>,
    ) -> Sent {
        let own = match &intent {
            // Only a queued message can wait or be withdrawn. `deliver` queues
            // it by the same `control`.
            Intent::Second(intent) if live.control => {
                Some(Zeroizing::new(intent.request_id().to_owned()))
            }
            _ => None,
        };
        let purpose = Purpose::Send {
            own: own.as_ref().map(|own| own.as_str()),
        };
        let (sender, mut controls) = mpsc::channel(1);
        let mut send = pin!(visit.send(intent));
        let mut read = pin!(self.read_live(live, updates, purpose, &mut controls));
        let (mut reading, mut listening) = (true, true);
        loop {
            tokio::select! {
                biased;
                sent = &mut send => return sent,
                _ = &mut read, if reading => {
                    reading = false;
                    updates.send_replace(LiveUpdate {
                        phase: LivePhase::Unavailable,
                        ..LiveUpdate::default()
                    });
                }
                command = commands.recv(), if listening => match command {
                    Some(Command::Domain(Domain::Live(
                        action @ (Action::Stop { .. } | Action::Withdraw),
                    ))) => {
                        let _ = sender.try_send(action);
                    }
                    // Any other command would leave the send unobserved. The
                    // next view answers it.
                    Some(_) => {}
                    None => listening = false,
                },
            }
        }
    }

    async fn settle(
        &mut self,
        sent: Sent,
        receipt: AssistantSubmitReceipt,
        destination: Option<Destination<'_>>,
    ) -> Result<Report, String> {
        match sent {
            Sent::Completed {
                user,
                assistant,
                turn,
            } => {
                let exported = destination.map(|file| {
                    let bytes = receipt
                        .export_owner_work_reference()
                        .map_err(|_| EXPORT)?
                        .encode_document()
                        .map_err(|_| EXPORT)?;
                    file.write(&bytes)
                });
                self.completed = Some(receipt);
                self.live.forget_text();
                self.clear_pending()?;
                let exported = exported.map(|result| result.is_ok());
                let mut report = match self.history(None, None, None).await {
                    Ok(report) => report,
                    Err(_) => {
                        // Commit is known, but redisclosure of the prior selection
                        // or message IDs would require a current history grant.
                        self.retire();
                        return Ok(Report {
                            view: View {
                                title: self
                                    .label(
                                        "personal.committed",
                                        "Delivery confirmed. Reopen the selection.",
                                    )
                                    .into(),
                                status: self.completed_label(exported, turn.as_ref()),
                                ..View::default()
                            },
                            cli_notes: Vec::new(),
                            json: json!({"version":1,"delivery":{"state":"completed","work_reference_exported":exported},"refresh_required":true}),
                        });
                    }
                };
                report.json["delivery"] = json!({
                    "state": "completed", "user_message": user, "assistant_message": assistant,
                    "work_reference_exported": exported,
                });
                if let Some(turn) = &turn {
                    report.json["delivery"]["turn"] = json!(turn);
                }
                report.view.status = self.completed_label(exported, turn.as_ref());
                Ok(report)
            }
            Sent::Uncertain => {
                self.retire();
                Ok(Report {
                    view: View {
                        title: self
                            .label("personal.open_receipt", "Pending receipt")
                            .into(),
                        rows: vec![self.issue(UNCERTAIN).into()],
                        ..View::default()
                    },
                    cli_notes: Vec::new(),
                    json: json!({"version":1, "pending":true, "data":{"state":"unknown"},"refresh_required":true}),
                })
            }
            Sent::Ended(end) => {
                self.clear_pending()?;
                // The outcome of the send also answers the control. The next
                // view starts after this end, which would otherwise reload
                // the page and remove the status below.
                self.live.forget_text();
                self.live.notice = None;
                let (state, status) = self.unsent_label(end);
                match self.history(None, None, None).await {
                    Ok(mut report) => {
                        report.json["delivery"] = json!({ "state": state });
                        report.view.status = status.into();
                        Ok(report)
                    }
                    Err(_) => {
                        self.retire();
                        Ok(Report {
                            view: View {
                                title: status.into(),
                                ..View::default()
                            },
                            cli_notes: Vec::new(),
                            json: json!({"version":1,"delivery":{"state":state},"refresh_required":true}),
                        })
                    }
                }
            }
            Sent::Refused => {
                self.clear_pending()?;
                Err(CHANGED.into())
            }
        }
    }

    fn unsent_label(&self, end: Unsent) -> (&'static str, &'static str) {
        match end {
            Unsent::Stopped => ("stopped", notice_text(self.language, LiveNotice::Stopped)),
            Unsent::Withdrawn => (
                "withdrawn",
                notice_text(self.language, LiveNotice::Withdrawn),
            ),
            Unsent::QueueFull => (
                "queue_full",
                self.label(
                    "uia_live.queue_full",
                    "The queue is full. The message was not accepted.",
                ),
            ),
            Unsent::Failed => (
                "failed",
                self.label("uia_live.failed", "No reply was saved. Check the history."),
            ),
        }
    }

    fn delivery_label(&self, exported: Option<bool>) -> String {
        match exported {
            Some(false) => format!("Gesendet. {EXPORT}"),
            Some(true) => "Gesendet · Arbeitsbezug privat gespeichert.".into(),
            None => self
                .label("personal.delivered", "Sent · Message pair confirmed.")
                .into(),
        }
    }

    /// The delivery with what the host reported as applied, if it did.
    fn completed_label(
        &self,
        exported: Option<bool>,
        turn: Option<&AssistantEffectiveTurn>,
    ) -> String {
        let mut label = self.delivery_label(exported);
        if let Some(turn) = turn {
            label.push_str(" · ");
            label.push_str(&applied_text(self.language, turn));
        }
        label
    }

    fn clear_pending(&mut self) -> Result<(), String> {
        self.store.edit(|state| {
            state.current_mut()?.pending = None;
            Ok(())
        })
    }

    fn pending_review(&self) -> Result<String, String> {
        let slot = self.store.state().current()?;
        let pending = slot.pending.as_ref().ok_or(CHANGED)?;
        digest(&(
            "harw.cli.personal.ack.v1",
            self.store.binding(),
            &slot.snapshot.instance,
            slot.snapshot.config_revision,
            pending,
        ))
    }

    pub(super) fn acknowledge(&mut self, review: &str) -> Result<Report, String> {
        if review != self.pending_review()? {
            return Err(CHANGED.into());
        }
        self.clear_pending()?;
        let mut report = self.report(
            self.label("personal.receipt_removed", "Receipt removed locally."),
            json!({"state": "acknowledged_locally"}),
        )?;
        report.view.rows.push(
            self.label(
                "personal.uncertain",
                "Delivery unconfirmed. Check the receipt and history. No automatic retry.",
            )
            .into(),
        );
        Ok(report)
    }

    pub(super) async fn lookup(&mut self) -> Result<Report, String> {
        let Some(pending) = &self.store.state().current()?.pending else {
            let mut report = self.report(
                self.label("personal.receipt", "Delivery receipt"),
                json!({"state": "none"}),
            )?;
            report.view.rows.push(
                self.label("personal.no_receipt", "No pending delivery on this device.")
                    .into(),
            );
            return Ok(report);
        };
        let row = self.require(Capability::ReadConversation)?;
        let review = self.pending_review()?;
        let status = if row.config_revision == pending.revision {
            self.verify().await?;
            let result = self
                .client
                .read_submit_checkpoint(&self.selection, pending.checkpoint.as_bytes())
                .await;
            self.verify().await?;
            super::optional(result)?
        } else {
            None
        };
        let (body, message) = match status {
            Some(AssistantSubmitStatus::Completed {
                user_message,
                assistant_message,
            }) => {
                self.clear_pending()?;
                let mut report = self.report(self.label("personal.receipt","Delivery receipt"), json!({
                    "state": "completed", "user_message": user_message, "assistant_message": assistant_message,
                }))?;
                report.view.rows.push(
                    self.label("personal.delivered", "Sent · Message pair confirmed.")
                        .into(),
                );
                return Ok(report);
            }
            Some(AssistantSubmitStatus::UserCommitted { user_message }) => (
                json!({"state": "user_committed", "user_message": user_message}),
                self.label(
                    "personal.partial_receipt",
                    "Message saved. The reply is still unconfirmed.",
                ),
            ),
            Some(AssistantSubmitStatus::Unknown) => {
                (json!({"state": "unknown"}), self.issue(UNCERTAIN))
            }
            None => (
                json!({"state": "unavailable"}),
                self.label(
                    "personal.receipt_failed",
                    "Receipt unavailable. Delivery is uncertain.",
                ),
            ),
        };
        let mut report =
            self.report(self.label("personal.open_receipt", "Pending receipt"), body)?;
        report.json["data"]["review"] = json!(review);
        report.view.rows.push(message.into());
        report.view.options.push(OptionRow {
            label: self
                .label(
                    "personal.discard_receipt",
                    "Remove the receipt locally after checking the history",
                )
                .into(),
            command: Command::Acknowledge {
                review: review.clone(),
            },
            confirmation: Some(
                self.label(
                    "personal.receipt_confirm",
                    "Permanently remove this receipt? The original message might still arrive.",
                )
                .into(),
            ),
        });
        report.cli_notes.push(format!(
            "Nach Prüfung lokal entfernen mit acknowledge --review {review}"
        ));
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use harwness_sdk::{AssistantTurnPurpose, AssistantTurnRestriction};

    use super::*;

    #[test]
    fn a_choice_travels_whole_and_waits_only_with_a_queue() {
        let choice = TurnChoice {
            purpose: Some(AssistantTurnPurpose::Research),
            restriction: Some(AssistantTurnRestriction::DiscussOnly),
        };
        let options = turn_options(choice, false);
        assert_eq!(options.purposes, [AssistantTurnPurpose::Research]);
        assert_eq!(
            options.restriction,
            Some(AssistantTurnRestriction::DiscussOnly)
        );
        assert_eq!(options.queue, AssistantQueueChoice::CurrentHead);

        let options = turn_options(TurnChoice::default(), true);
        assert!(options.purposes.is_empty());
        assert_eq!(options.restriction, None);
        assert_eq!(options.queue, AssistantQueueChoice::Queue);
    }
}
