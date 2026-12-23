//! A foreground send is attempted once. Only a verified completed pair
//! yields an export. Recovery never prepares a new message or starts work.

use std::{
    fs::File,
    io::{IsTerminal as _, Write as _},
    num::NonZeroU64,
    os::fd::AsFd as _,
    path::{Path, PathBuf},
    pin::pin,
    sync::Arc,
    time::{Duration, Instant},
};

use harw_fsutil::{
    OpenMode, ensure_owned_directory, ensure_private_regular, open_beneath, open_dir_nofollow,
};
use harw_tui::hosted::personal::{
    LiveView, TurnChoice, View, applied_text,
    slots::{
        Domain,
        attachments::{self, LocalFile, Message as FileMessage},
        live::{Action, LiveNotice, LivePhase, LiveReply, LiveUpdate, notice_text},
    },
};
use harw_types::ItemId;
use harwness_sdk::{
    AssistantAttachmentInfo, AssistantAttachmentRef, AssistantAttachmentRefusal,
    AssistantAttachmentSupport, AssistantConversation, AssistantConversationV2,
    AssistantEffectiveTurn, AssistantFiles, AssistantHistoryMessage as Message,
    AssistantHistoryRole, AssistantLiveCursor, AssistantPresentationClient, AssistantProviderError,
    AssistantQueueChoice, AssistantSubmissionError, AssistantSubmitIntent, AssistantSubmitOutcome,
    AssistantSubmitReceipt, AssistantSubmitStatus, AssistantSubmitStop, AssistantSubmitV2Intent,
    AssistantSubmitV2Outcome, AssistantTurnOptions, AssistantUploadFile, AssistantUploadStep,
    PersonalUiaSelection, RemoteConnectErrorKind, RolloverFailure, SdkError, ThreadId,
};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use zeroize::Zeroizing;

use super::{
    CHANGED, Capability, Chat, Command, OptionRow, Reply, Report, UNAVAILABLE, UNCERTAIN, artifact,
    digest, history,
    store::{Pending, Store},
};

const PENDING: &str = "Ein unbestätigter Versand ist offen. Zuerst den Beleg prüfen.";
const EXPORT: &str = "Arbeitsbezug konnte nicht in eine neue private Datei geschrieben werden.";
/// Removing uploads of a cancelled message is best effort. They expire anyway.
const DISCARD_LIMIT: Duration = Duration::from_secs(5);
/// Between two lines of progress on the command line.
const PROGRESS_PAUSE: Duration = Duration::from_secs(1);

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
enum Unsent {
    Stopped,
    Withdrawn,
    QueueFull,
    /// A file was refused and nothing was accepted.
    Refused(AssistantAttachmentRefusal),
    Failed(AssistantProviderError),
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

/// One attempted message with everything its end needs.
struct Delivered {
    sent: Sent,
    receipt: AssistantSubmitReceipt,
    files: Vec<AssistantAttachmentInfo>,
}

/// How the uploads before a message ended. Only `Ready` leads to a send.
enum Uploaded {
    Ready(Vec<AssistantAttachmentInfo>),
    Cancelled,
    /// Nothing was sent, with the reason for the owner.
    Unsent(String),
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
            Ok(AssistantSubmitV2Outcome::AttachmentRefused { reason, .. }) => {
                Self::Ended(Unsent::Refused(reason))
            }
            Ok(AssistantSubmitV2Outcome::Failed { error, .. }) => {
                Self::Ended(Unsent::Failed(error))
            }
            Err(_) => Self::Refused,
        }
    }
}

/// The machine-readable end. A part the provider did not report stays absent.
fn unsent_json(end: &Unsent) -> Value {
    match end {
        Unsent::Stopped => json!({"state": "stopped"}),
        Unsent::Withdrawn => json!({"state": "withdrawn"}),
        Unsent::QueueFull => json!({"state": "queue_full"}),
        Unsent::Refused(reason) => json!({"state": "attachment_refused", "reason": reason}),
        Unsent::Failed(error) => {
            let mut reported = json!({"provider": error.provider});
            if let Some(status) = error.status {
                reported["status"] = json!(status);
            }
            if let Some(message) = &error.message {
                reported["message"] = json!(message);
            }
            json!({"state": "failed", "provider_error": reported})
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

fn turn_options(
    choice: TurnChoice,
    queue: bool,
    files: Vec<AssistantAttachmentRef>,
    thread: Option<ThreadId>,
) -> AssistantTurnOptions {
    AssistantTurnOptions {
        purposes: choice.purpose.into_iter().collect(),
        restriction: choice.restriction,
        queue: if queue {
            AssistantQueueChoice::Queue
        } else {
            AssistantQueueChoice::CurrentHead
        },
        attachments: files,
        thread,
        ..AssistantTurnOptions::default()
    }
}

/// The first conversation version would lose a choice or files without a word.
fn needs_second(choice: TurnChoice, files: usize) -> bool {
    choice != TurnChoice::default() || files > 0
}

impl<'a> Visit<'a> {
    /// `None` means that this server would lose the choice or the files.
    /// Nothing was prepared or sent then.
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
    async fn page(&mut self, thread: Option<&ThreadId>) -> Result<(Vec<Message>, bool), String> {
        let size = history::page_size()?;
        match self {
            Self::First(visit) => {
                if thread.is_some() {
                    return Err(CHANGED.into());
                }
                let page = visit.page(None, size).await.map_err(|_| UNAVAILABLE)?;
                Ok((page.history.messages, page.can_submit))
            }
            Self::Second(visit) => {
                let page = visit
                    .page(thread, None, size)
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
        files: Vec<AssistantAttachmentRef>,
        thread: Option<ThreadId>,
    ) -> Result<(Intent, AssistantSubmitReceipt, String), String> {
        const INVALID: &str = "Nachricht ungültig oder neueste Seite abgelaufen.";
        let (intent, receipt, checkpoint) = match self {
            Self::First(visit) => {
                if thread.is_some() || needs_second(choice, files.len()) {
                    return Err(CHANGED.into());
                }
                let intent = visit.prepare_submit(text).map_err(|_| INVALID)?;
                let checkpoint = visit.encode_submit_checkpoint(&intent);
                let receipt = intent.receipt_handle();
                (Intent::First(intent), receipt, checkpoint)
            }
            Self::Second(visit) => {
                let options = turn_options(choice, queue, files, thread);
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
        self.settle(delivered.ok_or(CHANGED)?, destination).await
    }

    /// The same single send with files of this device. All of them are read
    /// and cleaned before the first network step, and the message leaves only
    /// after the server confirmed every one. Standard output stays the report.
    pub(super) async fn submit_attached(
        &mut self,
        text: &str,
        review: &str,
        export: Option<&Path>,
        paths: &[PathBuf],
    ) -> Result<Report, String> {
        let language = self.language;
        let revision = self.sendable()?;
        let destination = export.map(Destination::new).transpose()?;
        let mut files: Vec<LocalFile> = Vec::new();
        for (index, path) in paths.iter().enumerate() {
            // The path may be private, so only the position is named.
            let refused = |issue| {
                let issue = attachments::issue(language, issue);
                attachments::not_sent(
                    language,
                    &attachments::numbered(language, index + 1, &issue),
                )
            };
            let file = path
                .to_str()
                .ok_or(attachments::LocalIssue::Unavailable)
                .and_then(artifact::attachment)
                .map_err(refused)?;
            attachments::check_total(&files, &file).map_err(refused)?;
            files.push(file);
        }
        self.attachments.dispatched = false;
        let interrupted = async || {
            if tokio::signal::ctrl_c().await.is_err() {
                // Without the signal only the ordinary end remains.
                std::future::pending::<()>().await;
            }
        };
        tokio::select! {
            // The upload reports a lost connection itself.
            _ = self.probe_files() => {}
            () = interrupted() => return Err(attachments::cancelled(language).into()),
        }
        self.announce(&files);
        let mut shown = None;
        let live = std::io::stderr().is_terminal();
        let sizes: Vec<u64> = files.iter().map(LocalFile::size).collect();
        let mut progress = |index: usize, sent: u64| {
            let total = sizes.get(index).copied().unwrap_or(sent);
            let due = shown.is_none_or(|at: Instant| at.elapsed() >= PROGRESS_PAUSE);
            if live && (due || sent == total) {
                shown = Some(Instant::now());
                let line = attachments::progress(language, index + 1, sizes.len(), sent, total);
                eprintln!("{line}");
            }
        };
        let uploaded = self
            .upload_files(&files, interrupted(), &mut progress)
            .await?;
        self.attachments.outgoing = match uploaded {
            Uploaded::Ready(files) => files,
            Uploaded::Cancelled => return Err(attachments::cancelled(language).into()),
            Uploaded::Unsent(status) => return Err(status),
        };
        // The interrupt no longer ends the process by itself. From here on it
        // cannot tell whether the message was accepted.
        tokio::select! {
            report = self.deliver_attached(text, review, revision, destination) => report,
            () = interrupted() => {
                if self.attachments.dispatched {
                    // A certain end removes the receipt before the history is
                    // read. Only an open receipt leaves the send uncertain.
                    let slot = self.store.state().current();
                    return Err(if slot.is_ok_and(|slot| slot.pending.is_none()) {
                        attachments::send_ended(language).into()
                    } else {
                        UNCERTAIN.into()
                    });
                }
                self.clear_pending()?;
                Err(attachments::cancelled(language).into())
            }
        }
    }

    async fn deliver_attached(
        &mut self,
        text: &str,
        review: &str,
        revision: NonZeroU64,
        destination: Option<Destination<'_>>,
    ) -> Result<Report, String> {
        let delivered = self
            .deliver(text, review, TurnChoice::default(), revision, None)
            .await?;
        let delivered = delivered.ok_or_else(|| attachments::older_server(self.language))?;
        let mut report = self.settle(delivered, destination).await?;
        self.note_attachments(&mut report);
        Ok(report)
    }

    /// Who receives which files, before anything leaves this device.
    fn announce(&self, files: &[LocalFile]) {
        let language = self.language;
        let images = files.iter().any(LocalFile::is_image);
        if let Some(offer) = self.file_offer() {
            eprintln!("{}", attachments::recipient(language, &offer));
            if images {
                eprintln!("{}", attachments::support(language, true, offer.images));
            }
            if !files.iter().all(LocalFile::is_image) {
                eprintln!("{}", attachments::support(language, false, offer.documents));
            }
        }
        for (index, file) in files.iter().enumerate() {
            let text = attachments::describe(language, file);
            eprintln!("{}", attachments::numbered(language, index + 1, &text));
        }
        if images {
            eprintln!("{}", attachments::metadata_note(language));
        }
    }

    /// Uploads `files` in order. Nothing is sent to the assistant here, so
    /// `cancel` always wins, even right after the last byte. An `Err` means
    /// that the selection itself can no longer be trusted.
    async fn upload_files(
        &mut self,
        files: &[LocalFile],
        cancel: impl Future<Output = ()>,
        progress: &mut (dyn FnMut(usize, u64) + Send),
    ) -> Result<Uploaded, String> {
        self.verify().await?;
        // Only an upload of exactly this file can be used again.
        let mut ready = std::mem::take(&mut self.attachments.ready);
        ready.retain(|(known, _)| files.iter().any(|file| file.same_content(known)));
        let mut fresh = Vec::new();
        let outcome = tokio::select! {
            biased;
            () = cancel => None,
            outcome = self.transfer(files, &ready, &mut fresh, progress) => Some(outcome),
        };
        let uploaded = match outcome {
            Some(outcome) => {
                ready.append(&mut fresh);
                outcome.map_or_else(Uploaded::Unsent, Uploaded::Ready)
            }
            None => {
                self.discard_files(&fresh).await;
                Uploaded::Cancelled
            }
        };
        self.attachments.ready = ready;
        self.verify().await?;
        Ok(uploaded)
    }

    /// The error is the reason for the owner. Files that arrived before it
    /// stay in `fresh`.
    async fn transfer(
        &self,
        files: &[LocalFile],
        ready: &[(LocalFile, AssistantAttachmentInfo)],
        fresh: &mut Vec<(LocalFile, AssistantAttachmentInfo)>,
        progress: &mut (dyn FnMut(usize, u64) + Send),
    ) -> Result<Vec<AssistantAttachmentInfo>, String> {
        let language = self.language;
        let lost = || attachments::upload_lost(language).to_owned();
        let refused = |index: usize, reason: &str| {
            attachments::not_sent(
                language,
                &attachments::numbered(language, index + 1, reason),
            )
        };
        let mut visit = self.files_visit().await?;
        if visit.can_ask()
            && let Ok(reply) = visit.capability().await
        {
            for (index, file) in files.iter().enumerate() {
                let support = if file.is_image() {
                    reply.images
                } else {
                    reply.documents
                };
                // Unknown is no refusal. The server decides then.
                if support == AssistantAttachmentSupport::Unsupported {
                    let reason = attachments::support(language, file.is_image(), support);
                    return Err(refused(index, reason));
                }
            }
        }
        let mut infos = Vec::with_capacity(files.len());
        for (index, file) in files.iter().enumerate() {
            if let Some((_, info)) = ready.iter().find(|(known, _)| known.same_content(file)) {
                infos.push(info.clone());
                continue;
            }
            let upload = AssistantUploadFile {
                name: file.name(),
                media: file.media(),
                bytes: file.bytes(),
            };
            let mut held = None;
            let mut resumed = false;
            let step = loop {
                let mut sent = |bytes: u64| progress(index, bytes);
                match visit.upload(upload, &mut held, &mut sent).await {
                    Ok(step) => break step,
                    Err(_) if resumed => return Err(lost()),
                    // One new visit continues the same upload. The SDK asks
                    // first what the server has accepted.
                    Err(_) => {
                        resumed = true;
                        drop(visit);
                        visit = self.files_visit().await?;
                    }
                }
            };
            match step {
                AssistantUploadStep::Ready { attachment, .. } => {
                    fresh.push((file.clone(), attachment.clone()));
                    infos.push(attachment);
                }
                AssistantUploadStep::Refused(reason) => {
                    return Err(refused(index, attachments::refusal(language, reason)));
                }
                AssistantUploadStep::Receiving(_) | AssistantUploadStep::Discarded => {
                    return Err(lost());
                }
            }
        }
        Ok(infos)
    }

    /// A visit that may upload, or the reason for the owner.
    async fn files_visit(&self) -> Result<AssistantFiles<'_>, String> {
        match self.client.open_files(&self.selection).await {
            Ok(Some(visit)) if visit.can_send() => Ok(visit),
            Ok(_) => Err(attachments::older_server(self.language).into()),
            Err(_) => Err(attachments::upload_lost(self.language).into()),
        }
    }

    /// Best effort. An upload that stays behind is unused and expires.
    async fn discard_files(&self, files: &[(LocalFile, AssistantAttachmentInfo)]) {
        if files.is_empty() {
            return;
        }
        let _ = tokio::time::timeout(DISCARD_LIMIT, async {
            let visit = self.files_visit().await?;
            for (_, file) in files {
                let _ = visit.discard(file.id).await;
            }
            Ok::<_, String>(())
        })
        .await;
    }

    /// Uploads the files of `message` on display and then sends it like
    /// [`Self::submit_shown`]. While it is certain that nothing was accepted,
    /// every end returns the whole message with its view.
    pub(super) async fn submit_files_shown(
        &mut self,
        mut message: FileMessage,
        commands: &mut mpsc::Receiver<Command>,
        views: &mpsc::Sender<Reply>,
    ) -> Result<View, String> {
        let language = self.language;
        self.preview = None;
        let rows = self.refresh(None).await?;
        if self.selection.selected().is_none() {
            self.retire();
            return Ok(self.chooser(&rows)?.view);
        }
        self.probe_work().await?;
        self.sendable()?;
        self.attachments.dispatched = false;
        self.attachments.refused = false;

        let sizes: Vec<u64> = message.files.iter().map(LocalFile::size).collect();
        let state = |index: usize, sent: u64, can_withdraw: bool| {
            let total = sizes.get(index).copied().unwrap_or(sent);
            let line = attachments::progress(language, index + 1, sizes.len(), sent, total);
            let keys = attachments::cancel_keys(language);
            LiveUpdate {
                text: Arc::new(Zeroizing::new(format!("{line}\n{keys}"))),
                can_withdraw,
                ..LiveUpdate::default()
            }
        };
        let (updates, receiver) = watch::channel(state(0, 0, true));
        let mut view = self
            .report(
                self.label("personal.conversation", "Conversation"),
                json!({}),
            )?
            .view;
        view.rows = std::iter::once(format!(
            "{}  ·  {}",
            self.label("personal.you", "You"),
            message.text.replace('\n', "\n    ")
        ))
        .chain(
            message
                .files
                .iter()
                .map(|file| attachments::describe(language, file)),
        )
        .collect();
        view.live = Some(LiveView {
            updates: receiver,
            sending: true,
        });
        views.send(Ok(view)).await.map_err(|_| CHANGED)?;

        let withdraw =
            |command: &Command| matches!(command, Command::Domain(Domain::Live(Action::Withdraw)));
        let cancel = async {
            // A closed channel has nobody left who could see the send.
            while let Some(command) = commands.recv().await {
                if withdraw(&command) {
                    return;
                }
            }
        };
        let mut progress = |index: usize, sent: u64| {
            updates.send_replace(state(index, sent, true));
        };
        let uploaded = self
            .upload_files(&message.files, cancel, &mut progress)
            .await?;
        updates.send_modify(|update| update.can_withdraw = false);
        // The key may have been pressed right after the last byte.
        let late = match commands.try_recv() {
            Ok(command) => withdraw(&command),
            Err(mpsc::error::TryRecvError::Disconnected) => true,
            Err(mpsc::error::TryRecvError::Empty) => false,
        };
        let files = match uploaded {
            Uploaded::Ready(files) if !late => files,
            Uploaded::Ready(_) => {
                let ready = std::mem::take(&mut self.attachments.ready);
                self.discard_files(&ready).await;
                return self
                    .unsent_view(message, attachments::cancelled(language).into())
                    .await;
            }
            Uploaded::Cancelled => {
                return self
                    .unsent_view(message, attachments::cancelled(language).into())
                    .await;
            }
            Uploaded::Unsent(status) => return self.unsent_view(message, status).await,
        };

        self.attachments.outgoing = files;
        let FileMessage {
            text,
            facts,
            choice,
            review,
            ..
        } = &message;
        let result = if facts.is_empty() {
            Box::pin(self.submit_shown(text, review, *choice, commands, views)).await
        } else {
            Box::pin(self.submit_with_facts(text, facts, review, *choice, commands, views)).await
        };
        // Never for another message, however this one ended.
        let _ = self.attachments.take_outgoing();
        match result {
            Ok(view) if self.attachments.refused => self.unsent_view(message, view.status).await,
            Ok(view) if view.recall_refused => {
                // A partial set would be another message.
                message.facts.clear();
                self.unsent_view(message, view.status).await
            }
            Ok(view) if view.choice_refused => {
                let status = if message.choice == TurnChoice::default() {
                    attachments::older_server(language).into()
                } else {
                    message.facts.clear();
                    view.status
                };
                self.unsent_view(message, status).await
            }
            Err(error) if !self.attachments.dispatched => {
                // `sendable` found no other receipt, and nothing left this
                // device. A receipt held for this attempt means nothing.
                self.clear_pending()?;
                let status = if error == CHANGED {
                    attachments::page_changed(language).into()
                } else {
                    attachments::not_sent(language, self.issue(&error))
                };
                self.unsent_view(message, status).await
            }
            result => result,
        }
    }

    /// The conversation with a message that was certainly not accepted, so
    /// that the composer can offer it again. An error here would retire the
    /// selection and lose it.
    async fn unsent_view(&mut self, message: FileMessage, status: String) -> Result<View, String> {
        self.verify().await?;
        let mut report = match self.history(None, None, None).await {
            Ok(report) => report,
            Err(_) => self.report(
                self.label("personal.conversation", "Conversation"),
                json!({}),
            )?,
        };
        self.load_attachments(&mut report).await;
        self.load_proposals(&mut report, false).await;
        self.decorate(&mut report);
        // An older notice would replace the status below.
        self.live.notice = None;
        report.view.status = status;
        report.view.returned = Some(message);
        self.verify().await?;
        Ok(report.view)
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
        let Some(delivered) = delivered else {
            return self.show_choice_refused().await;
        };
        let mut report = self.settle(delivered, None).await?;
        self.load_attachments(&mut report).await;
        self.load_proposals(&mut report, true).await;
        self.after_remember(text, &mut report).await;
        self.decorate(&mut report);
        self.verify().await?;
        Ok(report.view)
    }

    /// Nothing was sent. An error here would retire the selection and lose
    /// the typed text, so the refusal is an ordinary view.
    async fn show_choice_refused(&mut self) -> Result<View, String> {
        let mut report = self.history(None, None, None).await?;
        self.load_attachments(&mut report).await;
        self.load_proposals(&mut report, false).await;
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

    /// `None` means that the server does not apply `choice` or takes no files.
    /// Nothing was prepared, held or sent then.
    async fn deliver(
        &mut self,
        text: &str,
        review: &str,
        choice: TurnChoice,
        revision: NonZeroU64,
        stage: Option<Stage<'_>>,
    ) -> Result<Option<Delivered>, String> {
        let files = self.attachments.take_outgoing().ok_or(CHANGED)?;
        let thread = self.thread();
        // A named conversation takes no files yet.
        if thread.is_some() && !files.is_empty() {
            return Ok(None);
        }
        self.history = None;
        self.completed = None;
        self.verify().await?;
        // Only a view that can also withdraw lets a message wait.
        let queue = stage.is_some() && self.live.control;
        let chosen = thread.is_some() || needs_second(choice, files.len());
        let Some(mut visit) = Visit::open(&self.client, &self.selection, queue, chosen).await?
        else {
            return Ok(None);
        };
        self.verify().await?;
        let (messages, can_submit) = visit.page(thread.as_ref()).await?;
        if !can_submit || self.page_review(&messages)? != review {
            return Err(CHANGED.into());
        }
        let references = files
            .iter()
            .map(AssistantAttachmentInfo::reference)
            .collect();
        let (intent, receipt, checkpoint) =
            visit.prepare(text, choice, queue, references, thread)?;
        self.verify().await?;
        hold(&mut self.store, revision, checkpoint)?;
        self.verify().await?;
        let sent = match stage {
            None => {
                self.attachments.dispatched = true;
                visit.send(intent).await
            }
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
                self.attachments.dispatched = true;
                let sent = self
                    .send_beside(&mut visit, intent, &mut live, &updates, stage.commands)
                    .await;
                drop(visit);
                self.live = live;
                sent
            }
        };
        self.verify().await?;
        Ok(Some(Delivered {
            sent,
            receipt,
            files,
        }))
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
        delivered: Delivered,
        destination: Option<Destination<'_>>,
    ) -> Result<Report, String> {
        let Delivered {
            sent,
            receipt,
            files,
        } = delivered;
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
                self.record_attachments(&user, &files);
                self.attachments.ready.clear();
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
                // Used, or refused by the server: neither can be named again.
                self.attachments.ready.clear();
                self.attachments.refused = matches!(
                    end,
                    Unsent::Refused(_) | Unsent::Withdrawn | Unsent::QueueFull
                );
                let delivery = unsent_json(&end);
                let status = self.unsent_label(&end);
                match self.history(None, None, None).await {
                    Ok(mut report) => {
                        report.json["delivery"] = delivery;
                        report.view.status = status;
                        Ok(report)
                    }
                    Err(_) => {
                        self.retire();
                        Ok(Report {
                            view: View {
                                title: status,
                                ..View::default()
                            },
                            cli_notes: Vec::new(),
                            json: json!({"version":1,"delivery":delivery,"refresh_required":true}),
                        })
                    }
                }
            }
            Sent::Refused => {
                self.attachments.dispatched = false;
                self.clear_pending()?;
                Err(CHANGED.into())
            }
        }
    }

    fn unsent_label(&self, end: &Unsent) -> String {
        match end {
            Unsent::Stopped => notice_text(self.language, LiveNotice::Stopped).into(),
            Unsent::Withdrawn => notice_text(self.language, LiveNotice::Withdrawn).into(),
            Unsent::QueueFull => self
                .label(
                    "uia_live.queue_full",
                    "The queue is full. The message was not accepted.",
                )
                .into(),
            Unsent::Refused(reason) => {
                attachments::not_sent(self.language, attachments::refusal(self.language, *reason))
            }
            Unsent::Failed(error) => format!(
                "{} {}",
                attachments::provider_error(self.language, error),
                self.label("uia_live.failed", "No reply was saved. Check the history.")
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
        let options = turn_options(choice, false, Vec::new(), None);
        assert_eq!(options.purposes, [AssistantTurnPurpose::Research]);
        assert_eq!(
            options.restriction,
            Some(AssistantTurnRestriction::DiscussOnly)
        );
        assert_eq!(options.queue, AssistantQueueChoice::CurrentHead);

        let options = turn_options(TurnChoice::default(), true, Vec::new(), None);
        assert!(options.purposes.is_empty());
        assert_eq!(options.restriction, None);
        assert_eq!(options.queue, AssistantQueueChoice::Queue);
    }

    #[test]
    fn files_or_a_choice_never_use_the_first_version() {
        let choice = TurnChoice {
            purpose: None,
            restriction: Some(AssistantTurnRestriction::DiscussOnly),
        };
        assert!(!needs_second(TurnChoice::default(), 0));
        assert!(needs_second(TurnChoice::default(), 1));
        assert!(needs_second(choice, 0));
        assert!(needs_second(choice, 1));
    }

    #[test]
    fn the_files_of_a_message_travel_with_its_options() -> Result<(), serde_json::Error> {
        let file: AssistantAttachmentInfo = serde_json::from_value(json!({
            "id": "a1".repeat(32), "name": "photo.png", "media": "png",
            "bytes": 3, "digest": "d4".repeat(32),
        }))?;
        let options = turn_options(TurnChoice::default(), false, vec![file.reference()], None);
        assert!(options.attachments == [file.reference()]);
        assert!(options.thread.is_none());
        Ok(())
    }

    #[test]
    fn a_refused_file_and_a_failed_provider_are_different_certain_ends() {
        type Outcome = Result<AssistantSubmitV2Outcome, AssistantSubmissionError>;
        let refused: Outcome = Ok(AssistantSubmitV2Outcome::AttachmentRefused {
            attachment: None,
            reason: AssistantAttachmentRefusal::UnsupportedByModel,
        });
        let Sent::Ended(refused) = Sent::from(refused) else {
            unreachable!("a refusal is a certain end")
        };
        assert_eq!(
            unsent_json(&refused),
            json!({"state": "attachment_refused", "reason": "unsupported_by_model"})
        );

        let failed: Outcome = Ok(AssistantSubmitV2Outcome::Failed {
            user_message: None,
            error: AssistantProviderError {
                provider: "Example".into(),
                status: None,
                retry_after_secs: None,
                message: Some("too many images".into()),
            },
        });
        let Sent::Ended(failed) = Sent::from(failed) else {
            unreachable!("an error of the provider is a certain end")
        };
        // The unknown status is absent, not zero.
        assert_eq!(
            unsent_json(&failed),
            json!({"state": "failed", "provider_error": {
                "provider": "Example", "message": "too many images",
            }})
        );
    }
}
