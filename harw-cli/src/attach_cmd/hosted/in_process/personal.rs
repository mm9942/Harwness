//! The own personal conversation, opened directly on this server.
//!
//! A running gateway hosts it and serves this client over a private socket.
//! Only without a gateway this process hosts the conversation itself. Exactly
//! one process writes at any time, so every check and both locks come before
//! the host is opened, which would end another host at once.

use std::{
    fs::File,
    io,
    num::{NonZeroU16, NonZeroU64},
    path::{Path, PathBuf},
    time::Duration,
};

use harw_config::UiLanguage;
use harw_fsutil::unlink_at;
use harw_protocol::uia::{
    AssistantAvailability, AssistantInstanceKey, AssistantSubmitV2Outcome,
    MAX_ASSISTANT_SUBMIT_TEXT_BYTES,
};
use harw_session_host::HostError;
use harw_tui::hosted::personal::{Command, DocumentReader, View};
use harw_types::{ContentDigest, ItemId};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::{net::UnixStream, sync::mpsc};
use zeroize::Zeroizing;

use super::super::personal::local::Stores;
use crate::{
    device_access::worker_running,
    output::Printer,
    personal_uia_grant::Target,
    personal_uia_local_access::{
        ClientLease, DIRECTORY, GatewayLease, LocalAccess, LocalReceipt, LocalReply, LocalRequest,
        LocalRole, LocalRow, LocalStatus, Origin, SOCKET, Text, Verified, WIRE_VERSION, Wire,
        gateway_key, own_home, read_private, remote_dir, text, try_claim_client, try_claim_host,
        try_lock, write_private,
    },
    personal_uia_provision::{open_private, private_child},
    session_listener::{STATUS_DIR, STATUS_SOCKET},
    session_serve_remote::personal_uia::LocalConversation,
};

const PENDING: &str = "pending.json";
const PENDING_LOCK: &str = "pending.lock";
const MAX_PENDING_BYTES: u64 = 4 * 1024;
const PAGE: NonZeroU16 = NonZeroU16::new(16).unwrap();
/// Bound of one search for an older message.
const MAX_PAGES: usize = 64;
/// Bound of every answer except the one to a message, which can take long.
const REPLY_WAIT: Duration = Duration::from_secs(30);
const OPEN_WAIT: Duration = Duration::from_secs(3);
const FOLLOW_PAUSE: Duration = Duration::from_secs(2);

/// Everything this client can do. The caller refuses the rest.
pub(in crate::attach_cmd::hosted) enum Operation {
    Interactive(DocumentReader),
    Status,
    History {
        before: Option<String>,
        follow: bool,
    },
    Send {
        review: String,
        text: Zeroizing<String>,
    },
    Receipt,
    Acknowledge {
        review: String,
    },
}

/// The current permission of this user for one conversation. The host checks
/// it again, so this only selects the way and gives clear reasons.
pub(in crate::attach_cmd::hosted) struct Permit {
    home: PathBuf,
    language: UiLanguage,
    access: LocalAccess,
    verified: Verified,
}

impl Permit {
    /// `None` while the conversation is not allowed on this server. A
    /// permission which cannot be read or does not hold is an error.
    pub(in crate::attach_cmd::hosted) fn read(
        home: &Path,
        profile: &str,
        language: UiLanguage,
    ) -> Result<Option<Self>, String> {
        let say = |text: Text| text.show(language).to_owned();
        if !own_home(home) {
            return Err(say(text::USER));
        }
        let failed = |error: HostError| say(unverified(&error));
        let access = LocalAccess::stored(&remote_dir(home, profile)?, profile).map_err(failed)?;
        let Some(access) = access else {
            return Ok(None);
        };
        Ok(access.verified().map_err(failed)?.map(|verified| Self {
            home: home.to_owned(),
            language,
            access,
            verified,
        }))
    }

    pub(in crate::attach_cmd::hosted) fn admits(&self, instance: &str) -> bool {
        self.instance().instance_id.as_str() == instance
    }

    /// The owner device and the assistant that the permission stands on.
    pub(in crate::attach_cmd::hosted) fn local_owner(&self) -> (String, String) {
        (
            self.verified.owner.device.as_str().to_owned(),
            self.instance().instance_id.as_str().to_owned(),
        )
    }

    fn instance(&self) -> &AssistantInstanceKey {
        &self.verified.proof.instance
    }

    fn say(&self, text: Text) -> String {
        text.show(self.language).to_owned()
    }

    /// Why this conversation could not be opened. Only a fact which really
    /// changed ends the permission. Everything else is a passing failure, for
    /// example a key service which does not answer.
    async fn reason(&self) -> Text {
        let access = self.access.clone();
        match tokio::task::spawn_blocking(move || access.verified()).await {
            Ok(Ok(Some(now))) if now == self.verified => {}
            Ok(Ok(Some(_))) => return text::CHANGED,
            Ok(Ok(None)) => return text::OFF,
            Ok(Err(error)) => return unverified(&error),
            Err(_) => return text::UNAVAILABLE,
        }
        // The check above takes the gateway key from the permission itself.
        let scope = &self.instance().scope;
        match gateway_key(&self.home, self.access.profile()).await {
            Some((node, key)) if node != scope.issuer || key != scope.issuer_key_fingerprint => {
                text::CHANGED
            }
            _ => text::UNAVAILABLE,
        }
    }
}

/// The result of reading the permission as a message.
fn unverified(error: &HostError) -> Text {
    match error {
        HostError::Revoked => text::CHANGED,
        HostError::Busy(_) => text::BUSY,
        _ => text::UNREADABLE,
    }
}

pub(in crate::attach_cmd::hosted) fn run(
    printer: &Printer,
    permit: Permit,
    operation: Operation,
) -> Result<(), String> {
    // Works without a host, so an open receipt never blocks for good.
    if let Operation::Acknowledge { review } = &operation {
        return acknowledge(&permit, review)
            .map_err(|text| permit.say(text))
            .and_then(|()| {
                let shown = permit.say(text::RECEIPT_REMOVED);
                printer.value(&shown, report(&permit, None, json!({"removed": true})))
            });
    }
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|_| permit.say(text::UNAVAILABLE))?;
    let result = runtime.block_on(serve(printer, permit, operation));
    // Also waits until a terminal view has restored the screen.
    drop(runtime);
    result
}

async fn serve(printer: &Printer, permit: Permit, operation: Operation) -> Result<(), String> {
    let language = permit.language;
    let say = |text: Text| text.show(language).to_owned();
    let follows = matches!(operation, Operation::History { follow: true, .. });
    let cut = if matches!(operation, Operation::Send { .. }) {
        text::UNCERTAIN_SEND
    } else {
        text::ENDED
    };
    let mut client = Client::open(permit).await.map_err(say)?;
    let replaced = client.replaced();
    let result = tokio::select! {
        biased;
        () = replaced => Err(say(cut)),
        Ok(()) = tokio::signal::ctrl_c() => if follows { Ok(()) } else { Err(say(cut)) },
        result = client.perform(printer, operation) => result,
    };
    client.close().await;
    result
}

/// `NotFound` and a refused connection prove that nobody listens.
fn nobody(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
    )
}

/// The private socket of a running gateway.
async fn gateway(remote_dir: &Path) -> Result<Option<UnixStream>, Text> {
    let stream = match UnixStream::connect(remote_dir.join(DIRECTORY).join(SOCKET)).await {
        Ok(stream) => stream,
        Err(error) if nobody(&error) => return Ok(None),
        // The path is too long for a socket, so no gateway serves one either.
        Err(error) if error.kind() == io::ErrorKind::InvalidInput => return Ok(None),
        Err(_) => return Err(text::UNAVAILABLE),
    };
    let own = rustix::process::geteuid().as_raw();
    if stream.peer_cred().is_ok_and(|peer| peer.uid() == own) {
        Ok(Some(stream))
    } else {
        Err(text::UNAVAILABLE)
    }
}

/// A gateway of an earlier version takes no lease. Whatever is not clearly
/// absent counts as running.
async fn require_no_gateway(remote_dir: &Path) -> Result<(), Text> {
    if !matches!(worker_running(remote_dir), Ok(false)) {
        return Err(text::GATEWAY);
    }
    match UnixStream::connect(remote_dir.join(STATUS_DIR).join(STATUS_SOCKET)).await {
        Err(error) if nobody(&error) => Ok(()),
        _ => Err(text::GATEWAY),
    }
}

/// Everything which has to hold before the host may be opened. Nothing here
/// changes the conversation, so a refusal leaves a running host untouched.
async fn claim(remote_dir: &Path) -> Result<(ClientLease, GatewayLease), Text> {
    match remote_dir.join("private-writer-v1").symlink_metadata() {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        _ => return Err(text::WRITER),
    }
    let client = try_claim_client(remote_dir)
        .map_err(|_| text::UNAVAILABLE)?
        .ok_or(text::BUSY)?;
    let opening = try_claim_host(remote_dir)
        .map_err(|_| text::UNAVAILABLE)?
        .ok_or(text::GATEWAY)?;
    require_no_gateway(remote_dir).await?;
    Ok((client, opening))
}

/// Host the conversation in this process.
async fn host(permit: &Permit) -> Result<(LocalConversation, ClientLease), Text> {
    let remote_dir = permit.access.remote_dir();
    let (client, opening) = claim(remote_dir).await?;
    let (owner, instance) = (&permit.verified.owner, permit.instance());
    // Compares the key of this node with the stored one. A starting gateway
    // waits longer for the lease than this may take.
    let opened = async {
        let id = Some(instance.instance_id.as_str());
        match Target::open(&permit.home, &owner.device, id).await {
            Ok(target) => Ok(target),
            Err(_) => Err(permit.reason().await),
        }
    };
    let target = tokio::time::timeout(OPEN_WAIT, opened)
        .await
        .map_err(|_| text::UNAVAILABLE)??;
    if target.remote_dir() != remote_dir
        || target.member() != owner
        || target.record().instance != *instance
    {
        return Err(text::CHANGED);
    }
    let conversation =
        LocalConversation::open(&target, &opening, &client).map_err(|_| text::UNAVAILABLE)?;
    // A gateway can start again from here on. It then ends this host.
    drop(opening);
    Ok((conversation, client))
}

/// One question and its answer. A failed write is not final, because the host
/// may have answered before it closed the connection.
async fn exchange(
    wire: &Wire,
    request: &LocalRequest,
    wait: Option<Duration>,
) -> io::Result<LocalReply> {
    let answer = async {
        let _ = wire.ask(request).await;
        wire.reply()
            .await?
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    };
    match wait {
        Some(wait) => tokio::time::timeout(wait, answer)
            .await
            .map_err(|_| io::Error::from(io::ErrorKind::TimedOut))?,
        None => answer.await,
    }
}

/// One page with the numbers the host gave out for this connection.
struct Page {
    status: LocalStatus,
    rows: Vec<LocalRow>,
    before: Option<u64>,
    proof: Option<u64>,
}

impl Page {
    /// Covers everything visible, so a message is only sent on this basis.
    fn review(&self, instance: &AssistantInstanceKey) -> Result<String, Text> {
        let seen = self
            .rows
            .iter()
            .map(|row| (row.id.as_str(), row.text.as_str()));
        digest(&(
            "harw.cli.personal-local.page.v1",
            instance,
            self.status.config_revision,
            seen.collect::<Vec<_>>(),
        ))
    }
}

fn digest(value: &impl Serialize) -> Result<String, Text> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| text::UNAVAILABLE)?);
    Ok(ContentDigest::of(&bytes).to_string())
}

/// One message whose end is not known for certain. It contains no text. The
/// instance also names the coordinator.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pending {
    version: u8,
    instance: AssistantInstanceKey,
    config_revision: NonZeroU64,
    request_id: String,
}

impl Pending {
    fn review(&self) -> Result<String, Text> {
        digest(&("harw.cli.personal-local.receipt.v1", self))
    }
}

fn read_pending(dir: &File) -> Result<Option<Pending>, Text> {
    let Some(bytes) =
        read_private(dir, PENDING, MAX_PENDING_BYTES).map_err(|_| text::UNAVAILABLE)?
    else {
        return Ok(None);
    };
    serde_json::from_slice::<Pending>(&bytes)
        .ok()
        .filter(|pending| pending.version == 1)
        .map(Some)
        .ok_or(text::UNAVAILABLE)
}

/// Only for display. Whoever changes the record takes [`Outbox`].
fn is_pending(remote_dir: &Path) -> Result<bool, Text> {
    match open_private(&remote_dir.join(DIRECTORY)) {
        Ok(dir) => Ok(read_pending(&dir)?.is_some()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(_) => Err(text::UNAVAILABLE),
    }
}

/// The record of the open message. One holder at a time, also while a message
/// is on its way.
struct Outbox {
    dir: File,
    _one: File,
}

impl Outbox {
    fn open(remote_dir: &Path) -> Result<Self, Text> {
        let dir = open_private(remote_dir)
            .and_then(|remote| private_child(&remote, DIRECTORY))
            .map_err(|_| text::UNAVAILABLE)?;
        let one = try_lock(&dir, PENDING_LOCK)
            .map_err(|_| text::UNAVAILABLE)?
            .ok_or(text::BUSY)?;
        Ok(Self { dir, _one: one })
    }

    fn read(&self) -> Result<Option<Pending>, Text> {
        read_pending(&self.dir)
    }

    /// Nothing may be sent unless this survives a power loss.
    fn write(&self, pending: &Pending) -> Result<(), Text> {
        match write_private(&self.dir, PENDING, pending) {
            Ok(true) => Ok(()),
            _ => {
                let _ = self.clear();
                Err(text::UNAVAILABLE)
            }
        }
    }

    fn clear(&self) -> Result<(), Text> {
        use std::os::fd::AsFd as _;

        match unlink_at(self.dir.as_fd(), Path::new(PENDING)) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => Err(text::UNAVAILABLE),
            _ => Ok(()),
        }
    }
}

/// Forget the open message without sending anything again.
fn acknowledge(permit: &Permit, review: &str) -> Result<(), Text> {
    let outbox = Outbox::open(permit.access.remote_dir())?;
    let pending = outbox.read()?.ok_or(text::NO_RECEIPT)?;
    if pending.review()? != review {
        return Err(text::VIEW_CHANGED);
    }
    outbox.clear()
}

fn request_id() -> Result<String, Text> {
    let mut id = [0; 16];
    getrandom::fill(&mut id).map_err(|_| text::UNAVAILABLE)?;
    Ok(data_encoding::HEXLOWER.encode(&id))
}

/// The rule of the host, checked before anything is recorded as open.
fn sendable(text: &str) -> bool {
    text.len() <= MAX_ASSISTANT_SUBMIT_TEXT_BYTES
        && !text.trim().is_empty()
        && !text
            .chars()
            .any(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
}

/// Name and message of a certain end. `None` when the end is not certain.
fn certain(outcome: &AssistantSubmitV2Outcome) -> Option<(&'static str, Text)> {
    Some(match outcome {
        AssistantSubmitV2Outcome::Completed { .. } => ("completed", text::COMPLETED),
        AssistantSubmitV2Outcome::Stopped { .. } => ("stopped", text::STOPPED),
        AssistantSubmitV2Outcome::Withdrawn => ("withdrawn", text::WITHDRAWN),
        AssistantSubmitV2Outcome::QueueFull => ("queue_full", text::QUEUE_FULL),
        AssistantSubmitV2Outcome::AttachmentRefused { .. }
        | AssistantSubmitV2Outcome::Failed { .. } => ("failed", text::FAILED),
        AssistantSubmitV2Outcome::RefreshRequired => return None,
    })
}

fn report(permit: &Permit, status: Option<&LocalStatus>, data: Value) -> Value {
    let mut report = json!({
        "version": 1,
        "scope": "personal_local",
        "origin": Origin::LocalDevice,
        "instance_id": permit.instance().instance_id,
        "data": data,
    });
    if let Some(status) = status {
        report["display_name"] = json!(status.display_name);
        report["availability"] = json!(status.availability);
        report["config_revision"] = json!(status.config_revision);
        report["unread_count"] = json!(status.unread_count);
    }
    report
}

struct Client {
    permit: Permit,
    /// Only without a gateway. The lease is held for the whole run.
    own: Option<(LocalConversation, ClientLease)>,
    /// `None` after a failure. The next question opens a new connection.
    wire: Option<Wire>,
}

impl Client {
    async fn open(permit: Permit) -> Result<Self, Text> {
        let running = gateway(permit.access.remote_dir()).await?;
        let own = match running {
            Some(_) => None,
            None => Some(host(&permit).await?),
        };
        let mut client = Self {
            permit,
            own,
            wire: None,
        };
        let opened = match running {
            Some(stream) => client.greet(stream).await,
            None => client.dial().await,
        };
        match opened {
            Ok(wire) => {
                client.wire = Some(wire);
                Ok(client)
            }
            Err(text) => {
                client.close().await;
                Err(text)
            }
        }
    }

    /// Never changes from the gateway to an own host. That needs a new start
    /// with all of its checks.
    async fn dial(&mut self) -> Result<Wire, Text> {
        let stream = match &mut self.own {
            Some((conversation, _)) => conversation.dial().map_err(|_| text::UNAVAILABLE)?,
            None => gateway(self.permit.access.remote_dir())
                .await?
                .ok_or(text::ENDED)?,
        };
        self.greet(stream).await
    }

    async fn greet(&self, stream: UnixStream) -> Result<Wire, Text> {
        let wire = Wire::new(stream);
        let open = LocalRequest::Open {
            version: WIRE_VERSION,
            profile: self.permit.access.profile().to_owned(),
            instance: self.permit.instance().instance_id.clone(),
        };
        match exchange(&wire, &open, Some(REPLY_WAIT)).await {
            Ok(LocalReply::Opened {
                version: WIRE_VERSION,
            }) => Ok(wire),
            Ok(LocalReply::Refused { code }) => Err(match code.text() {
                // Without a gateway a restart would not help.
                text::NOT_MOUNTED if self.own.is_some() => text::UNAVAILABLE,
                text => text,
            }),
            _ => Err(text::UNAVAILABLE),
        }
    }

    /// Resolves when another process took over the conversation hosted here.
    fn replaced(&self) -> impl Future<Output = ()> + use<> {
        let replaced = self
            .own
            .as_ref()
            .map(|(conversation, _)| conversation.replaced());
        async move {
            match replaced {
                Some(replaced) => replaced.await,
                None => std::future::pending().await,
            }
        }
    }

    async fn close(self) {
        // Closing the connection cancels a running turn.
        drop(self.wire);
        if let Some((conversation, _lease)) = self.own {
            conversation.close().await;
        }
    }

    async fn ask(
        &mut self,
        request: &LocalRequest,
        wait: Option<Duration>,
    ) -> Result<LocalReply, Text> {
        let wire = match self.wire.take() {
            Some(wire) => wire,
            None => self.dial().await?,
        };
        let reply = exchange(&wire, request, wait)
            .await
            .map_err(|_| text::ENDED)?;
        self.wire = Some(wire);
        match reply {
            LocalReply::Refused { code } => Err(code.text()),
            reply => Ok(reply),
        }
    }

    async fn status(&mut self) -> Result<LocalStatus, Text> {
        match self.ask(&LocalRequest::Status {}, Some(REPLY_WAIT)).await? {
            LocalReply::Status { status } => Ok(status),
            _ => Err(text::UNAVAILABLE),
        }
    }

    async fn page(&mut self, before: Option<u64>) -> Result<Page, Text> {
        let request = LocalRequest::History {
            before,
            limit: PAGE,
        };
        match self.ask(&request, Some(REPLY_WAIT)).await? {
            LocalReply::History {
                status,
                rows,
                before,
                proof,
            } => Ok(Page {
                status,
                rows,
                before,
                proof,
            }),
            _ => Err(text::UNAVAILABLE),
        }
    }

    /// The messages just before `id`. The numbers of the host end with a
    /// connection, so this walks back from the newest page.
    async fn page_before(&mut self, id: &str) -> Result<Page, Text> {
        let mut page = self.page(None).await?;
        for _ in 0..MAX_PAGES {
            match page.rows.iter().position(|row| row.id.as_str() == id) {
                Some(0) => {
                    let Some(before) = page.before else {
                        page.rows.clear();
                        return Ok(page);
                    };
                    return self.page(Some(before)).await;
                }
                Some(position) => {
                    page.rows.truncate(position);
                    return Ok(page);
                }
                None => {
                    let before = page.before.ok_or(text::VIEW_CHANGED)?;
                    page = self.page(Some(before)).await?;
                }
            }
        }
        Err(text::VIEW_CHANGED)
    }

    /// Everything after `last`, oldest first. Without `last` only one page.
    async fn news(&mut self, last: Option<&ItemId>) -> Result<Page, Text> {
        let mut newest = self.page(None).await?;
        let Some(last) = last else {
            return Ok(newest);
        };
        let mut before = newest.before;
        for _ in 0..MAX_PAGES {
            if let Some(position) = newest.rows.iter().position(|row| row.id == *last) {
                newest.rows.drain(..=position);
                return Ok(newest);
            }
            let Some(number) = before else {
                return Ok(newest);
            };
            let mut older = self.page(Some(number)).await?;
            before = older.before;
            older.rows.append(&mut newest.rows);
            newest.rows = older.rows;
        }
        Err(text::VIEW_CHANGED)
    }

    /// Send once, on the basis of exactly the reviewed page. The record is
    /// durable before the message leaves and stays until the end is certain.
    async fn send(
        &mut self,
        mut message: Zeroizing<String>,
        review: &str,
    ) -> Result<(&'static str, Text), Text> {
        if !sendable(&message) {
            return Err(text::UNSENDABLE);
        }
        let outbox = Outbox::open(self.permit.access.remote_dir())?;
        if outbox.read()?.is_some() {
            return Err(text::PENDING);
        }
        let page = self.page(None).await?;
        if page.review(self.permit.instance())? != review {
            return Err(text::VIEW_CHANGED);
        }
        if page.status.availability != AssistantAvailability::Available {
            return Err(text::UNAVAILABLE);
        }
        let proof = page.proof.ok_or(text::UNAVAILABLE)?;
        let request_id = request_id()?;
        outbox.write(&Pending {
            version: 1,
            instance: self.permit.instance().clone(),
            config_revision: page.status.config_revision,
            request_id: request_id.clone(),
        })?;
        let submit = LocalRequest::Submit {
            proof,
            request_id,
            text: std::mem::take(&mut *message),
        };
        let ended = match self.ask(&submit, None).await {
            Ok(LocalReply::Submitted { outcome }) => certain(&outcome),
            _ => None,
        };
        let ended = ended.ok_or(text::UNCERTAIN_SEND)?;
        // A record which stays by accident only asks for one more check.
        let _ = outbox.clear();
        Ok(ended)
    }

    async fn perform(&mut self, printer: &Printer, operation: Operation) -> Result<(), String> {
        let language = self.permit.language;
        let say = |text: Text| text.show(language).to_owned();
        let (view, json) = match operation {
            Operation::Interactive(reader) => return self.interactive(reader).await,
            Operation::History { follow: true, .. } => return self.follow(printer).await,
            Operation::Status => self.show_status().await,
            Operation::History { before, .. } => self.show_history(before.as_deref()).await,
            Operation::Send { review, text } => self.show_send(text, &review).await,
            Operation::Receipt => self.show_receipt().await,
            Operation::Acknowledge { .. } => Err(text::ONLY),
        }
        .map_err(say)?;
        printer.value(&view.text(), json)
    }

    async fn show_status(&mut self) -> Result<(View, Value), Text> {
        let status = self.status().await?;
        let pending = is_pending(self.permit.access.remote_dir())?;
        let mut view = self.header(&status, None);
        if pending {
            view.status = self.permit.say(text::PENDING);
        }
        let json = report(&self.permit, Some(&status), json!({"pending": pending}));
        Ok((view, json))
    }

    async fn show_history(&mut self, before: Option<&str>) -> Result<(View, Value), Text> {
        let page = match before {
            Some(id) => self.page_before(id).await?,
            None => self.page(None).await?,
        };
        let review = match before {
            Some(_) => None,
            None => Some(page.review(self.permit.instance())?),
        };
        let language = self.permit.language;
        let mut view = self.view(&page);
        // The rest of a page before a message also counts as older.
        let older = page
            .rows
            .first()
            .filter(|_| page.before.is_some())
            .map(|row| row.id.as_str());
        if let Some(id) = older {
            view.rows
                .push(text::HINT_OLDER.with(language, &[("id", id)]));
        }
        if let Some(token) = &review {
            view.rows
                .push(text::HINT_SEND.with(language, &[("token", token)]));
        }
        let data = json!({"messages": page.rows, "before": older, "review": review});
        let json = report(&self.permit, Some(&page.status), data);
        Ok((view, json))
    }

    async fn show_send(
        &mut self,
        message: Zeroizing<String>,
        review: &str,
    ) -> Result<(View, Value), Text> {
        let (delivery, ended) = self.send(message, review).await?;
        // The end is certain, whether or not the page can be read again.
        let page = self.page(None).await.ok();
        let mut view = page
            .as_ref()
            .map_or_else(View::default, |page| self.view(page));
        view.status = self.permit.say(ended);
        let data = json!({
            "delivery": delivery,
            "messages": page.as_ref().map(|page| &page.rows),
        });
        let status = page.as_ref().map(|page| &page.status);
        Ok((view, report(&self.permit, status, data)))
    }

    /// Reads only. A message which was not found may still arrive.
    async fn show_receipt(&mut self) -> Result<(View, Value), Text> {
        let outbox = Outbox::open(self.permit.access.remote_dir())?;
        let status = self.status().await?;
        let mut view = self.header(&status, Some(text::RECEIPT));
        let Some(pending) = outbox.read()? else {
            view.status = self.permit.say(text::NO_RECEIPT);
            let json = report(&self.permit, Some(&status), json!({"receipt": null}));
            return Ok((view, json));
        };
        let found = if pending.instance == *self.permit.instance() {
            let request = LocalRequest::Receipt {
                request_id: pending.request_id.clone(),
                config_revision: status.config_revision,
            };
            match self.ask(&request, Some(REPLY_WAIT)).await {
                Ok(LocalReply::Receipt { status, .. }) => Some(status),
                Ok(_) | Err(text::UNAVAILABLE) => None,
                Err(text) => return Err(text),
            }
        } else {
            None
        };
        let (state, shown) = match found {
            Some(LocalReceipt::Completed) => ("completed", text::COMPLETED),
            Some(LocalReceipt::Stored) => ("stored", text::RECEIPT_PARTIAL),
            Some(LocalReceipt::Unknown) => ("unknown", text::UNCERTAIN_SEND),
            None => ("unavailable", text::RECEIPT_FAILED),
        };
        view.status = self.permit.say(shown);
        let review = if found == Some(LocalReceipt::Completed) {
            outbox.clear()?;
            None
        } else {
            let token = pending.review()?;
            view.rows
                .push(text::HINT_REMOVE.with(self.permit.language, &[("token", &token)]));
            Some(token)
        };
        let data = json!({
            "receipt": {"request_id": pending.request_id, "state": state, "review": review},
        });
        let json = report(&self.permit, Some(&status), data);
        Ok((view, json))
    }

    /// Prints the newest page and then every new message once.
    async fn follow(&mut self, printer: &Printer) -> Result<(), String> {
        let language = self.permit.language;
        let say = |text: Text| text.show(language).to_owned();
        let mut last = None;
        let mut first = true;
        loop {
            match self.news(last.as_ref()).await {
                Ok(page) if first || !page.rows.is_empty() => {
                    let view = if first {
                        self.view(&page)
                    } else {
                        View {
                            rows: self.rows(&page),
                            ..View::default()
                        }
                    };
                    let data = json!({"messages": page.rows});
                    printer.value(&view.text(), report(&self.permit, Some(&page.status), data))?;
                    first = false;
                    last = page.rows.last().map(|row| row.id.clone()).or(last);
                }
                Ok(_) => {}
                // A change in progress. The next read decides.
                Err(text::BUSY) => {}
                Err(text) => return Err(say(text)),
            }
            tokio::time::sleep(FOLLOW_PAUSE).await;
        }
    }

    fn header(&self, status: &LocalStatus, label: Option<Text>) -> View {
        let language = self.permit.language;
        let availability = match status.availability {
            AssistantAvailability::Available => text::AVAILABLE,
            AssistantAvailability::Connecting => text::CONNECTING,
            AssistantAvailability::Offline => text::OFFLINE,
        };
        let unread = status.unread_count.map_or_else(String::new, |count| {
            let count = text::UNREAD.with(language, &[("count", &count.to_string())]);
            format!(" · {count}")
        });
        let label = label.map_or_else(String::new, |label| format!(" · {}", label.show(language)));
        View {
            title: format!("{}{label}", status.display_name),
            subtitle: format!(
                "{} · {} · {} · v{}{unread}",
                self.permit.instance().instance_id.as_str(),
                text::HERE.show(language),
                availability.show(language),
                status.config_revision
            ),
            assistant: Some(status.display_name.clone()),
            ..View::default()
        }
    }

    fn rows(&self, page: &Page) -> Vec<String> {
        let language = self.permit.language;
        page.rows
            .iter()
            .map(|row| {
                let name = match row.role {
                    LocalRole::User => text::YOU.show(language),
                    LocalRole::Assistant => page.status.display_name.as_str(),
                };
                let mut label = format!("{name} · {}", row.recorded_at);
                if row.origin == Some(Origin::LocalDevice) {
                    label = format!("{label} · {}", text::HERE.show(language));
                }
                if row.truncated {
                    label = format!("{label} · {}", text::TRUNCATED.show(language));
                }
                format!("{label}  ·  {}", row.text.replace('\n', "\n    "))
            })
            .collect()
    }

    fn view(&self, page: &Page) -> View {
        let mut view = self.header(&page.status, Some(text::CONVERSATION));
        view.rows = self.rows(page);
        if view.rows.is_empty() {
            view.rows.push(self.permit.say(text::EMPTY));
        }
        view.older = page.before.is_some();
        view
    }

    async fn interactive(&mut self, reader: DocumentReader) -> Result<(), String> {
        let (sender, commands) = mpsc::channel(1);
        let (views, replies) = mpsc::channel(1);
        let language = self.permit.language;
        let local = Stores::beside(self.permit.home.clone(), Some(self.permit.local_owner()));
        let mut terminal = tokio::task::spawn_blocking(move || {
            harw_tui::hosted::personal::run_with_local(language, sender, replies, reader, local)
        });
        tokio::select! {
            result = &mut terminal => result,
            () = self.drive(commands, views) => terminal.await,
        }
        .map_err(|_| text::ENDED.show(language).to_owned())?
    }

    /// Answers every command with one view until a channel closes.
    async fn drive(
        &mut self,
        mut commands: mpsc::Receiver<Command>,
        views: mpsc::Sender<Result<View, String>>,
    ) {
        let language = self.permit.language;
        let mut older = None;
        while let Some(command) = commands.recv().await {
            let shown = match command {
                Command::Open | Command::Latest | Command::Directory | Command::Capabilities => {
                    self.newest(None, &mut older).await
                }
                Command::Older => self.older(&mut older).await,
                Command::Submit { text, review } => {
                    let said = match self.send(text, &review).await {
                        Ok((_, ended)) => ended,
                        Err(text) => text,
                    };
                    self.newest(Some(said), &mut older).await
                }
                _ => self.newest(Some(text::ONLY), &mut older).await,
            };
            let shown = shown.map_err(|text| text.show(language).to_owned());
            if views.send(shown).await.is_err() {
                return;
            }
        }
    }

    async fn newest(&mut self, said: Option<Text>, older: &mut Option<u64>) -> Result<View, Text> {
        let page = self.page(None).await?;
        let pending = is_pending(self.permit.access.remote_dir())?;
        *older = page.before;
        let mut view = self.view(&page);
        view.latest = true;
        if !pending
            && page.proof.is_some()
            && page.status.availability == AssistantAvailability::Available
        {
            view.submit_review = Some(page.review(self.permit.instance())?);
        }
        if let Some(said) = said.or(pending.then_some(text::PENDING)) {
            view.status = self.permit.say(said);
        }
        Ok(view)
    }

    async fn older(&mut self, older: &mut Option<u64>) -> Result<View, Text> {
        let Some(before) = older.take() else {
            return self.newest(None, older).await;
        };
        let page = self.page(Some(before)).await?;
        *older = page.before;
        Ok(self.view(&page))
    }
}

#[cfg(test)]
mod tests {
    use harw_session_host::record::RecordStore;

    use super::*;
    use crate::{
        device_access::take_worker_lock,
        personal_uia_local_access::tests::{Fixture, PROFILE, TestResult},
    };

    fn permit(fixture: &Fixture) -> TestResult<Permit> {
        let verified = fixture.allow()?;
        Ok(Permit {
            home: fixture.dir().to_owned(),
            language: UiLanguage::English,
            access: fixture.access(),
            verified,
        })
    }

    fn pending(permit: &Permit) -> Pending {
        Pending {
            version: 1,
            instance: permit.instance().clone(),
            config_revision: NonZeroU64::MIN,
            request_id: "request".into(),
        }
    }

    fn row(id: &str, text: &str) -> TestResult<LocalRow> {
        Ok(LocalRow {
            id: ItemId::try_from_str(id)?,
            role: LocalRole::User,
            text: text.into(),
            truncated: false,
            recorded_at: jiff::Timestamp::UNIX_EPOCH,
            origin: None,
        })
    }

    #[tokio::test]
    async fn every_other_writer_is_refused_before_the_epoch_changes() -> TestResult {
        let fixture = Fixture::new()?;
        let permit = permit(&fixture)?;
        let remote = fixture.dir();
        let records = RecordStore::new(&remote.join("host"));
        let epoch = records.next_epoch()?;
        let refused = async || -> TestResult<Text> {
            let text = host(&permit).await.err().ok_or("opened")?;
            assert_eq!(records.durable_epoch()?.get(), epoch);
            Ok(text)
        };

        let lease = try_claim_host(remote)?;
        assert_eq!(refused().await?, text::GATEWAY);
        drop(lease);
        let lease = try_claim_client(remote)?;
        assert_eq!(refused().await?, text::BUSY);
        drop(lease);
        // A gateway which knows no lease.
        let worker = take_worker_lock(remote)?;
        assert!(worker.is_some());
        assert_eq!(refused().await?, text::GATEWAY);
        drop(worker);
        let status = remote.join(STATUS_DIR);
        std::fs::create_dir(&status)?;
        let listener = tokio::net::UnixListener::bind(status.join(STATUS_SOCKET))?;
        assert_eq!(refused().await?, text::GATEWAY);
        drop(listener);
        assert!(require_no_gateway(remote).await.is_ok());
        std::fs::create_dir(remote.join("private-writer-v1"))?;
        assert_eq!(refused().await?, text::WRITER);
        std::fs::remove_dir(remote.join("private-writer-v1"))?;

        // This home has no gateway key to compare with. The permission itself
        // still holds, so it is not reported as changed.
        assert_eq!(refused().await?, text::UNAVAILABLE);
        fixture.devices.mark_revoked(&fixture.owner.device)?;
        assert_eq!(refused().await?, text::CHANGED);
        fixture.withdraw()?;
        assert_eq!(refused().await?, text::OFF);
        Ok(())
    }

    #[tokio::test]
    async fn a_free_directory_gives_both_leases_and_a_stale_socket_is_nobody() -> TestResult {
        let fixture = Fixture::new()?;
        assert!(gateway(fixture.dir()).await?.is_none());
        let dir = fixture.dir().join(DIRECTORY);
        private_child(&open_private(fixture.dir())?, DIRECTORY)?;
        drop(tokio::net::UnixListener::bind(dir.join(SOCKET))?);
        assert!(gateway(fixture.dir()).await?.is_none());
        let claimed = claim(fixture.dir()).await?;
        assert_eq!(claim(fixture.dir()).await.err(), Some(text::BUSY));
        drop(claimed);
        assert!(claim(fixture.dir()).await.is_ok());
        Ok(())
    }

    #[test]
    fn an_open_message_has_one_holder_and_only_goes_after_review() -> TestResult {
        let fixture = Fixture::new()?;
        let permit = permit(&fixture)?;
        assert!(!is_pending(fixture.dir())?);
        assert_eq!(acknowledge(&permit, "any"), Err(text::NO_RECEIPT));

        let record = pending(&permit);
        let outbox = Outbox::open(fixture.dir())?;
        outbox.write(&record)?;
        assert!(outbox.read()? == Some(record.clone()) && is_pending(fixture.dir())?);
        assert_eq!(Outbox::open(fixture.dir()).err(), Some(text::BUSY));
        assert_eq!(acknowledge(&permit, "any"), Err(text::BUSY));
        drop(outbox);

        assert_eq!(acknowledge(&permit, "any"), Err(text::VIEW_CHANGED));
        assert!(is_pending(fixture.dir())?);
        acknowledge(&permit, &record.review()?)?;
        assert!(!is_pending(fixture.dir())?);
        // A damaged record blocks a message instead of allowing it.
        std::fs::write(fixture.dir().join(DIRECTORY).join(PENDING), b"{}")?;
        assert_eq!(is_pending(fixture.dir()), Err(text::UNAVAILABLE));
        Ok(())
    }

    #[test]
    fn a_review_covers_ids_texts_and_configuration() -> TestResult {
        let fixture = Fixture::new()?;
        let page = |rows, revision| Page {
            status: LocalStatus {
                display_name: "Example".into(),
                availability: AssistantAvailability::Available,
                config_revision: revision,
                unread_count: None,
            },
            rows,
            before: None,
            proof: Some(1),
        };
        let one = NonZeroU64::MIN;
        let first = page(vec![row("a", "hello")?], one).review(&fixture.instance)?;
        assert_eq!(
            page(vec![row("a", "hello")?], one).review(&fixture.instance)?,
            first
        );
        for other in [
            page(vec![row("b", "hello")?], one),
            page(vec![row("a", "hallo")?], one),
            page(vec![row("a", "hello")?, row("b", "")?], one),
            page(vec![row("a", "hello")?], one.saturating_add(1)),
        ] {
            assert_ne!(other.review(&fixture.instance)?, first);
        }
        Ok(())
    }

    #[test]
    fn only_a_named_end_is_certain() {
        assert!(certain(&AssistantSubmitV2Outcome::RefreshRequired).is_none());
        for (outcome, name) in [
            (AssistantSubmitV2Outcome::Withdrawn, "withdrawn"),
            (AssistantSubmitV2Outcome::QueueFull, "queue_full"),
            (
                AssistantSubmitV2Outcome::Stopped { user_message: None },
                "stopped",
            ),
        ] {
            assert_eq!(certain(&outcome).map(|(name, _)| name), Some(name));
        }
        assert!(sendable("hello\n") && !sendable(" \n") && !sendable("a\u{1b}[2J"));
        assert!(!sendable(&"a".repeat(MAX_ASSISTANT_SUBMIT_TEXT_BYTES + 1)));
    }

    /// Answers like a host which closes the connection after the message.
    #[tokio::test]
    async fn a_lost_answer_keeps_the_record_and_nothing_is_sent_twice() -> TestResult {
        let fixture = Fixture::new()?;
        let permit = permit(&fixture)?;
        let (served, stream) = UnixStream::pair()?;
        let gone = tokio::spawn(async move {
            let host = Wire::new(served);
            let mut messages = 0;
            while let Ok(Some(request)) = host.request().await {
                if matches!(request, LocalRequest::Submit { .. }) {
                    messages += 1;
                    break;
                }
                let page = LocalReply::History {
                    status: LocalStatus {
                        display_name: "Example".into(),
                        availability: AssistantAvailability::Available,
                        config_revision: NonZeroU64::MIN,
                        unread_count: None,
                    },
                    rows: Vec::new(),
                    before: None,
                    proof: Some(1),
                };
                host.answer(&page).await?;
            }
            Ok::<_, io::Error>(messages)
        });
        let mut client = Client {
            permit,
            own: None,
            wire: Some(Wire::new(stream)),
        };
        let page = client.page(None).await?;
        let review = page.review(client.permit.instance())?;
        let stale = client.send(Zeroizing::new("hello".into()), "stale").await;
        assert_eq!(stale.err(), Some(text::VIEW_CHANGED));
        assert!(!is_pending(fixture.dir())?);

        let lost = client.send(Zeroizing::new("hello".into()), &review).await;
        assert_eq!(lost.err(), Some(text::UNCERTAIN_SEND));
        assert!(is_pending(fixture.dir())?);
        assert_eq!(gone.await??, 1);
        let again = client.send(Zeroizing::new("hello".into()), &review).await;
        assert_eq!(again.err(), Some(text::PENDING));
        // No text and nothing about the message is stored.
        let stored = std::fs::read_to_string(fixture.dir().join(DIRECTORY).join(PENDING))?;
        assert!(!stored.contains("hello"));
        Ok(())
    }

    #[test]
    fn a_permission_of_another_profile_or_instance_is_not_used() -> TestResult {
        let fixture = Fixture::new()?;
        let permit = permit(&fixture)?;
        assert!(permit.admits("uia-example") && !permit.admits("uia-other"));
        assert_eq!(permit.access.profile(), PROFILE);
        assert!(own_home(fixture.dir()));
        Ok(())
    }
}
