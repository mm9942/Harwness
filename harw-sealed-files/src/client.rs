//! The client's end of Cloud Files v2 for one host.
//!
//! The platform supplies connections through [`FrameCarrier`]; this module runs
//! the sealed visit on each of them and carries requests. Browsing and
//! transfers use separate connections, so that a transfer never holds up a
//! folder list.
//!
//! What may have reached the host is never reported as failed. A lost answer is
//! [`HostError::Unanswered`]: reading is repeated, a change is asked about with
//! the identical request, and a command is only asked for its status.

use std::collections::{HashSet, VecDeque};
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use harw_protocol::cloud_files::EntryKind;
use harw_protocol::cloud_files_v2::{
    Change, ChangeResult, FileOrigin, FileRow, FileWireError, FrameBody, HostExport, HostRefusal,
    HostReply, HostRequest, RunCommand, RunProfile, SealedFileFrame, SearchMatch, TrashEntry,
    valid_path,
};
use harw_protocol::e2ee::credential::MESSAGE_PUBLIC_KEY_BYTES;
use harw_protocol::operator_command::{CommandStatus, Receipt};
use harw_types::ContentDigest;
use tokio::time::{sleep, timeout};
use zeroize::Zeroizing;

use crate::keys::{Arrival, FileEnd, FileKeys, FileRoute};
use crate::visit::{ClientStep, ClientVisit, VisitError};
use crate::{lock, now_ms};

pub type CarrierFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<T, CarrierError>> + Send + 'a>>;

/// Connections that all transfers with one host share.
pub const TRANSFER_LANES: u8 = 3;
const LANES: usize = TRANSFER_LANES as usize + 1;

/// Limit of each frame that opens a visit.
const OPENING_TIME: Duration = Duration::from_secs(60);
/// Limit of one request. A part on a slow circuit needs most of it.
const ANSWER_TIME: Duration = Duration::from_secs(90);
/// Pauses before asking again about a change or command without an answer.
const ASK_AGAIN: [Duration; 4] = [
    Duration::from_secs(1),
    Duration::from_secs(2),
    Duration::from_secs(4),
    Duration::from_secs(8),
];

const MAX_FOLDER_ENTRIES: usize = 10_000;
const MAX_FOLDER_DEPTH: usize = 64;

/// One connection of its own to the host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Lane {
    Browse,
    /// Below [`TRANSFER_LANES`].
    Transfer(u8),
}

impl Lane {
    fn index(self) -> Option<usize> {
        match self {
            Self::Browse => Some(0),
            Self::Transfer(lane) if lane < TRANSFER_LANES => Some(usize::from(lane) + 1),
            Self::Transfer(_) => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CarrierError {
    /// Too much is under way. The frame was certainly not processed.
    #[error("connection is busy")]
    Busy,
    /// No connection. From [`FrameLane::frame`] it means that the outcome is
    /// unknown.
    #[error("host cannot be reached")]
    Offline,
    /// The host allows no further connection. Normal for an extra lane.
    #[error("no further connection allowed")]
    LaneRefused,
    /// The host does not offer Cloud Files v2.
    #[error("host does not support this")]
    Unsupported,
    #[error("access was withdrawn")]
    Revoked,
    #[error("host identity has changed")]
    IdentityChanged,
    /// Keys of this device cannot be used before it is unlocked.
    #[error("keys are locked")]
    Locked,
}

/// Connections to one host, supplied by the platform.
pub trait FrameCarrier: Send + Sync + 'static {
    /// Open a new connection for this lane. The platform limits the time.
    fn lane(&self, lane: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>>;
    /// Tenant and pinned issuer key of the host after an opened visit. The
    /// platform stores them with the host entry and passes them as
    /// [`KnownHost`] next time.
    fn learned(&self, tenant: &str, issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES]);
    /// End all connections and attempts to connect.
    fn retire(&self);
}

/// One connection. Up to eight frames are under way at once.
pub trait FrameLane: Send + Sync + 'static {
    /// The mutually authenticated peer of a direct connection. `None`: the
    /// frames pass through something that only forwards them.
    fn peer(&self) -> Option<FileEnd>;
    /// Send one frame and await its answer, without a second attempt.
    /// [`CarrierError::Busy`] is reported only if the frame was certainly not
    /// processed. After any other error the outcome is unknown.
    fn frame(&self, frame: SealedFileFrame) -> CarrierFuture<'_, SealedFileFrame>;
    fn retire(&self);
}

/// The stored, pinned entry of a host. The route never comes from a connection:
/// comparing a connection with itself would check nothing.
#[derive(Clone)]
pub struct KnownHost {
    pub route: FileRoute,
    pub issuer: Option<[u8; MESSAGE_PUBLIC_KEY_BYTES]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HostError {
    /// Nothing was sent.
    #[error("connection is busy")]
    Busy,
    /// Nothing was sent, or something was only read and gave no answer.
    #[error("host cannot be reached")]
    Offline,
    /// The request may have reached the host. Never report this as failed.
    #[error("host did not answer; the outcome is unknown")]
    Unanswered,
    #[error("no further connection allowed")]
    LaneRefused,
    #[error("host does not support this")]
    Unsupported,
    #[error("access was withdrawn")]
    Revoked,
    #[error("host identity has changed")]
    IdentityChanged,
    #[error("keys are locked")]
    Locked,
    #[error("sealed visit refused")]
    VisitRefused,
    /// The own request is invalid. Nothing was sent.
    #[error("invalid request")]
    Invalid,
    /// The answer does not fit the request.
    #[error("unexpected answer of the host")]
    Protocol,
    #[error("host refused the request")]
    Refused(HostRefusal),
}

impl From<CarrierError> for HostError {
    /// For a connection that is still being opened: no request was sent.
    fn from(error: CarrierError) -> Self {
        match error {
            CarrierError::Busy => Self::Busy,
            CarrierError::Offline => Self::Offline,
            CarrierError::LaneRefused => Self::LaneRefused,
            CarrierError::Unsupported => Self::Unsupported,
            CarrierError::Revoked => Self::Revoked,
            CarrierError::IdentityChanged => Self::IdentityChanged,
            CarrierError::Locked => Self::Locked,
        }
    }
}

/// One page of a folder.
#[derive(Clone)]
pub struct Listing {
    pub entries: Vec<FileRow>,
    pub next: Option<String>,
    /// Names were withheld by the host.
    pub left_out: bool,
}

/// A piece of a text. `digest` and `size` belong to the whole text.
#[derive(Clone)]
pub struct TextPiece {
    pub revision: String,
    pub digest: [u8; 32],
    pub size: u64,
    pub offset: u64,
    pub text: String,
}

#[derive(Clone)]
pub struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub complete: bool,
    pub left_out: bool,
}

#[derive(Clone)]
pub struct TrashPage {
    pub entries: Vec<TrashEntry>,
    pub next: Option<String>,
}

/// State of a command and its output from the requested offsets on.
#[derive(Clone)]
pub struct RunOutput {
    pub status: CommandStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// A file below a listed folder.
#[derive(Clone)]
pub struct FolderFile {
    /// Relative to the export, like the path of the listed folder.
    pub path: String,
    pub size: Option<u64>,
    pub revision: String,
}

/// Everything below a folder. All paths are relative to the export.
#[derive(Clone, Default)]
pub struct FolderListing {
    /// Parents come before their children. The listed folder is not included.
    pub folders: Vec<String>,
    pub files: Vec<FolderFile>,
    pub left_out: bool,
    /// Entries whose names cannot be part of a path.
    pub unreachable: u64,
}

struct OpenLane {
    lane: Arc<dyn FrameLane>,
    visit: Mutex<ClientVisit>,
    /// Set once. The next request opens a new connection.
    ended: AtomicBool,
}

impl OpenLane {
    /// Ends exactly this connection, never a newer one of the same lane.
    fn retire(&self) {
        self.ended.store(true, Ordering::Release);
        self.lane.retire();
    }
}

/// Ends a new connection unless its visit was opened, also when the caller
/// gives up waiting.
struct Opening<'a> {
    lane: &'a dyn FrameLane,
    opened: bool,
}

impl Drop for Opening<'_> {
    fn drop(&mut self) {
        if !self.opened {
            self.lane.retire();
        }
    }
}

/// Requests to one host.
pub struct HostClient {
    carrier: Arc<dyn FrameCarrier>,
    keys: Arc<FileKeys>,
    known: Mutex<KnownHost>,
    lanes: [tokio::sync::Mutex<Option<Arc<OpenLane>>>; LANES],
}

hide_content!(
    KnownHost,
    HostClient,
    Listing,
    TextPiece,
    SearchResult,
    TrashPage,
    RunOutput,
    FolderFile,
    FolderListing,
);

async fn exchange(lane: &dyn FrameLane, body: FrameBody) -> Result<FrameBody, HostError> {
    let frame = body.into_frame().map_err(|_| HostError::VisitRefused)?;
    // The frames of an opening have no effect on the host.
    let answer = timeout(OPENING_TIME, lane.frame(frame))
        .await
        .map_err(|_| HostError::Offline)??;
    FrameBody::from_frame(&answer).map_err(|_| HostError::Protocol)
}

/// Refusals that say nothing about an earlier request whose answer was lost.
/// Rights are checked before the host looks into its journal.
fn leaves_open(refusal: HostRefusal) -> bool {
    matches!(
        refusal,
        HostRefusal::Busy
            | HostRefusal::Unavailable
            | HostRefusal::Reload
            | HostRefusal::NotShared
            | HostRefusal::Revoked
            | HostRefusal::NotWritable
    )
}

impl HostClient {
    #[must_use]
    pub fn new(carrier: Arc<dyn FrameCarrier>, keys: Arc<FileKeys>, known: KnownHost) -> Self {
        Self {
            carrier,
            keys,
            known: Mutex::new(known),
            lanes: std::array::from_fn(|_| tokio::sync::Mutex::new(None)),
        }
    }

    /// Open the connection for browsing now instead of with the first request.
    pub async fn open(&self) -> Result<(), HostError> {
        self.opened(Lane::Browse).await.map(|_| ())
    }

    /// End all connections. Requests under way are [`HostError::Unanswered`].
    pub async fn retire(&self) {
        self.carrier.retire();
        for slot in &self.lanes {
            if let Some(open) = slot.lock().await.take() {
                open.retire();
            }
        }
    }

    pub async fn exports(&self) -> Result<Vec<HostExport>, HostError> {
        match self.read(HostRequest::Exports).await? {
            HostReply::Exports { exports } => Ok(exports),
            _ => Err(HostError::Protocol),
        }
    }

    /// One page of a folder. No path means the root of the export.
    pub async fn list(
        &self,
        export: &str,
        path: Option<&str>,
        after: Option<&str>,
    ) -> Result<Listing, HostError> {
        let request = HostRequest::List {
            export: export.to_owned(),
            path: path.map(str::to_owned),
            after: after.map(str::to_owned),
        };
        match self.read(request).await? {
            HostReply::List {
                entries,
                next,
                left_out,
            } => Ok(Listing {
                entries,
                next,
                left_out,
            }),
            _ => Err(HostError::Protocol),
        }
    }

    pub async fn stat(&self, origin: &FileOrigin) -> Result<FileRow, HostError> {
        let request = HostRequest::Stat {
            origin: origin.clone(),
        };
        match self.read(request).await? {
            HostReply::Stat { entry } => Ok(entry),
            _ => Err(HostError::Protocol),
        }
    }

    /// A text that arrives whole is checked against its digest. A caller that
    /// joins several pieces checks revision and digest itself.
    pub async fn read_text(
        &self,
        origin: &FileOrigin,
        offset: u64,
    ) -> Result<TextPiece, HostError> {
        let request = HostRequest::ReadText {
            origin: origin.clone(),
            offset,
        };
        let HostReply::Text {
            revision,
            digest,
            size,
            offset: from,
            text,
        } = self.read(request).await?
        else {
            return Err(HostError::Protocol);
        };
        let whole = from == 0 && text.len() as u64 == size;
        if from != offset
            || (whole && *ContentDigest::of(text.as_bytes()).as_bytes() != digest)
        {
            return Err(HostError::Protocol);
        }
        Ok(TextPiece {
            revision,
            digest,
            size,
            offset,
            text,
        })
    }

    /// Search names, text or both within an export or one of its folders.
    pub async fn search(
        &self,
        export: &str,
        path: Option<&str>,
        name: Option<&str>,
        text: Option<&str>,
    ) -> Result<SearchResult, HostError> {
        let request = HostRequest::Search {
            export: export.to_owned(),
            path: path.map(str::to_owned),
            name: name.map(str::to_owned),
            text: text.map(str::to_owned),
        };
        match self.read(request).await? {
            HostReply::Search {
                matches,
                complete,
                left_out,
            } => Ok(SearchResult {
                matches,
                complete,
                left_out,
            }),
            _ => Err(HostError::Protocol),
        }
    }

    pub async fn trash(&self, export: &str, after: Option<&str>) -> Result<TrashPage, HostError> {
        let request = HostRequest::ListTrash {
            export: export.to_owned(),
            after: after.map(str::to_owned),
        };
        match self.read(request).await? {
            HostReply::Trash { entries, next } => Ok(TrashPage { entries, next }),
            _ => Err(HostError::Protocol),
        }
    }

    /// Everything below a folder, for a folder transfer. More than 10 000
    /// entries or 64 levels are [`HostRefusal::TooLarge`].
    pub async fn folder_files(&self, origin: &FileOrigin) -> Result<FolderListing, HostError> {
        const TOO_LARGE: HostError = HostError::Refused(HostRefusal::TooLarge);
        let mut listing = FolderListing::default();
        let mut waiting = VecDeque::from([(origin.path.clone(), 0_usize)]);
        let mut entries = 0_usize;
        while let Some((folder, depth)) = waiting.pop_front() {
            let mut cursors = HashSet::new();
            let mut after = None;
            loop {
                let page = self
                    .list(&origin.export, Some(&folder), after.as_deref())
                    .await?;
                entries += page.entries.len();
                if entries > MAX_FOLDER_ENTRIES {
                    return Err(TOO_LARGE);
                }
                listing.left_out |= page.left_out;
                for row in page.entries {
                    if !row.addressable {
                        listing.unreachable += 1;
                        continue;
                    }
                    let path = format!("{folder}/{}", row.name);
                    if !valid_path(&path) {
                        return Err(TOO_LARGE);
                    }
                    match row.kind {
                        EntryKind::File => listing.files.push(FolderFile {
                            path,
                            size: row.size,
                            revision: row.revision,
                        }),
                        EntryKind::Directory if depth < MAX_FOLDER_DEPTH => {
                            listing.folders.push(path.clone());
                            waiting.push_back((path, depth + 1));
                        }
                        EntryKind::Directory => return Err(TOO_LARGE),
                    }
                }
                let Some(next) = page.next else {
                    break;
                };
                if cursors.len() >= MAX_FOLDER_ENTRIES || !cursors.insert(next.clone()) {
                    return Err(HostError::Protocol);
                }
                after = Some(next);
            }
        }
        Ok(listing)
    }

    /// Make one change.
    ///
    /// Without an answer the identical change is sent again; the host answers
    /// it from its journal and never makes it twice. After
    /// [`HostError::Unanswered`] the outcome is unknown, and the caller may
    /// only ask again with the identical value, including its `change_id`.
    /// [`HostRefusal::OutcomeUnknown`] is final: the caller may only read the
    /// current state.
    pub async fn change(&self, change: &Change) -> Result<ChangeResult, HostError> {
        match self.change_once(change).await {
            Err(HostError::Unanswered | HostError::Protocol) => {}
            outcome => return outcome,
        }
        for pause in ASK_AGAIN {
            sleep(pause).await;
            match self.change_once(change).await {
                Ok(result) => return Ok(result),
                Err(HostError::Refused(refusal)) if !leaves_open(refusal) => {
                    return Err(HostError::Refused(refusal));
                }
                // None of these says what became of the first request.
                Err(_) => {}
            }
        }
        Err(HostError::Unanswered)
    }

    async fn change_once(&self, change: &Change) -> Result<ChangeResult, HostError> {
        let request = HostRequest::Change(change.clone());
        match self.ask(Lane::Browse, request).await? {
            HostReply::Changed { result } if result.change_id == change.change_id => Ok(result),
            _ => Err(HostError::Protocol),
        }
    }

    /// Allow writing in an export. Only for a person's own decision in the user
    /// interface, never for a tool. It is sent once: after
    /// [`HostError::Unanswered`] the caller reads [`Self::exports`].
    pub async fn allow_writing(&self, export: &str) -> Result<(), HostError> {
        let request = HostRequest::AllowWriting {
            export: export.to_owned(),
        };
        match self.ask(Lane::Browse, request).await {
            Ok(HostReply::WritingAllowed) => Ok(()),
            Ok(_) | Err(HostError::Protocol) => Err(HostError::Unanswered),
            Err(error) => Err(error),
        }
    }

    pub async fn run_profiles(&self) -> Result<Vec<RunProfile>, HostError> {
        match self.read(HostRequest::RunProfiles).await? {
            HostReply::RunProfiles { profiles } => Ok(profiles),
            _ => Err(HostError::Protocol),
        }
    }

    /// Start a command. The caller stores the receipt with
    /// [`TransferStore::put_command`](crate::store::TransferStore::put_command)
    /// first.
    ///
    /// The start is sent exactly once. Without an answer only the status of the
    /// same receipt is asked. [`HostError::Unanswered`] and
    /// [`HostRefusal::OutcomeUnknown`] both mean that the command may have run;
    /// it must never be started again, not even with a new receipt.
    pub async fn run_start(
        &self,
        receipt: &Receipt,
        profile: &str,
        folder: &str,
        command: RunCommand,
    ) -> Result<RunOutput, HostError> {
        let request = HostRequest::RunStart {
            receipt: receipt.clone(),
            profile: profile.to_owned(),
            folder: folder.to_owned(),
            command,
        };
        let answer = self.ask(Lane::Browse, request).await;
        match answer.and_then(|reply| run_output(reply, receipt, 0, 0)) {
            Err(HostError::Unanswered | HostError::Protocol) => {}
            outcome => return outcome,
        }
        for pause in ASK_AGAIN {
            sleep(pause).await;
            let answer = self.ask(Lane::Browse, run_status(receipt, 0, 0)).await;
            match answer.and_then(|reply| run_output(reply, receipt, 0, 0)) {
                Ok(output) => return Ok(output),
                Err(HostError::Refused(
                    HostRefusal::Busy | HostRefusal::Unavailable | HostRefusal::Reload,
                )) => {}
                // The start may still be under way or be recorded elsewhere, so
                // this does not mean that the command did not run.
                Err(HostError::Refused(_)) => {
                    return Err(HostError::Refused(HostRefusal::OutcomeUnknown));
                }
                Err(_) => {}
            }
        }
        Err(HostError::Unanswered)
    }

    pub async fn run_status(
        &self,
        receipt: &Receipt,
        stdout_from: u64,
        stderr_from: u64,
    ) -> Result<RunOutput, HostError> {
        let reply = self
            .read(run_status(receipt, stdout_from, stderr_from))
            .await?;
        run_output(reply, receipt, stdout_from, stderr_from)
    }

    /// Ask the host to end a command. It is sent once; what happened is only
    /// known from the following [`Self::run_status`].
    pub async fn run_cancel(&self, receipt: &Receipt) -> Result<(), HostError> {
        let request = HostRequest::RunCancel {
            receipt: receipt.clone(),
        };
        match self.ask(Lane::Browse, request).await? {
            HostReply::Cancelled => Ok(()),
            HostReply::Run { status, .. } if status.receipt == *receipt => Ok(()),
            _ => Err(HostError::Protocol),
        }
    }

    /// One attempt for the transfer engine, which decides what is repeated.
    pub(crate) async fn transfer(
        &self,
        lane: Lane,
        request: HostRequest,
    ) -> Result<HostReply, HostError> {
        self.ask(lane, request).await
    }

    /// A request that changes nothing on the host.
    async fn read(&self, request: HostRequest) -> Result<HostReply, HostError> {
        match self.ask(Lane::Browse, request.clone()).await {
            Err(HostError::Unanswered) => {}
            outcome => return outcome,
        }
        match self.ask(Lane::Browse, request).await {
            Err(HostError::Unanswered) => Err(HostError::Offline),
            outcome => outcome,
        }
    }

    /// Seals and sends one request at most once.
    async fn ask(&self, lane: Lane, request: HostRequest) -> Result<HostReply, HostError> {
        let clear = Zeroizing::new(request.encode().map_err(|error| match error {
            FileWireError::TooBig => HostError::Refused(HostRefusal::TooLarge),
            FileWireError::Invalid => HostError::Invalid,
        })?);
        let mut reopened = false;
        let (open, number, record) = loop {
            let open = self.opened(lane).await?;
            let sealed = lock(&open.visit).seal_record(&clear);
            match sealed {
                Ok((number, record)) => break (open, number, record),
                Err(VisitError::TooBig) => {
                    return Err(HostError::Refused(HostRefusal::TooLarge));
                }
                Err(error) => {
                    open.retire();
                    // Nothing was sent yet, so a new visit repeats nothing.
                    if error != VisitError::Ended || reopened {
                        return Err(HostError::VisitRefused);
                    }
                    reopened = true;
                }
            }
        };
        drop(clear);
        let frame = FrameBody::Record(record)
            .into_frame()
            .map_err(|_| HostError::Refused(HostRefusal::TooLarge))?;
        let answer = match timeout(ANSWER_TIME, open.lane.frame(frame)).await {
            Ok(Err(CarrierError::Busy)) => return Err(HostError::Busy),
            Ok(Ok(frame)) => FrameBody::from_frame(&frame).ok(),
            // The next opening tells the reason, if there is a lasting one.
            Ok(Err(_)) | Err(_) => None,
        };
        let clear = match answer {
            Some(FrameBody::Record(record)) => {
                lock(&open.visit).open_record(number, &record).ok()
            }
            _ => None,
        };
        let Some(clear) = clear else {
            open.retire();
            return Err(HostError::Unanswered);
        };
        match HostReply::decode(&clear) {
            Ok(HostReply::Refused { refusal }) => Err(HostError::Refused(refusal)),
            Ok(reply) => Ok(reply),
            Err(_) => Err(HostError::Protocol),
        }
    }

    /// The open connection of a lane, or a new one.
    async fn opened(&self, lane: Lane) -> Result<Arc<OpenLane>, HostError> {
        let slot = lane
            .index()
            .and_then(|index| self.lanes.get(index))
            .ok_or(HostError::Invalid)?;
        let mut slot = slot.lock().await;
        if let Some(open) = slot
            .as_ref()
            .filter(|open| !open.ended.load(Ordering::Acquire))
        {
            return Ok(Arc::clone(open));
        }
        *slot = None;
        let connection = self.carrier.lane(lane).await?;
        let mut opening = Opening {
            lane: &*connection,
            opened: false,
        };
        let visit = self.open_visit(&*connection).await?;
        opening.opened = true;
        drop(opening);
        let open = Arc::new(OpenLane {
            lane: connection,
            visit: Mutex::new(visit),
            ended: AtomicBool::new(false),
        });
        *slot = Some(Arc::clone(&open));
        Ok(open)
    }

    async fn open_visit(&self, lane: &dyn FrameLane) -> Result<ClientVisit, HostError> {
        let refused = |_: VisitError| HostError::VisitRefused;
        let KnownHost { route, issuer } = lock(&self.known).clone();
        let peer = lane.peer();
        if peer.as_ref().is_some_and(|peer| *peer != route.host) {
            return Err(HostError::IdentityChanged);
        }
        let (mut visit, mut hello) =
            ClientVisit::start(Arc::clone(&self.keys), route, issuer, now_ms())
                .map_err(refused)?;
        let mut greeted_again = false;
        let open = loop {
            let context = match exchange(lane, FrameBody::Hello(hello)).await? {
                FrameBody::Context(context) => context,
                FrameBody::Refused => return Err(HostError::VisitRefused),
                _ => return Err(HostError::Protocol),
            };
            let arrival = match &peer {
                Some(peer) => Arrival::Direct {
                    node: &peer.node,
                    fingerprint: &peer.fingerprint,
                },
                None => Arrival::Relayed,
            };
            match visit.answer(&context, arrival).map_err(refused)? {
                ClientStep::Open(open) => break open,
                ClientStep::HelloAgain(again) if !greeted_again => {
                    greeted_again = true;
                    hello = again;
                }
                ClientStep::HelloAgain(_) => return Err(HostError::VisitRefused),
            }
        };
        match exchange(lane, FrameBody::Open(open)).await? {
            FrameBody::Record(record) => visit.opened(&record).map_err(refused)?,
            FrameBody::Refused => return Err(HostError::VisitRefused),
            _ => return Err(HostError::Protocol),
        }
        self.learn(&visit);
        Ok(visit)
    }

    /// Only after the host has proved that it holds the keys of its card.
    fn learn(&self, visit: &ClientVisit) {
        let (Some(tenant), Some(issuer)) = (visit.tenant(), visit.issuer_key()) else {
            return;
        };
        {
            let mut known = lock(&self.known);
            if known.route.tenant.as_deref() == Some(tenant)
                && known.issuer.as_ref() == Some(issuer)
            {
                return;
            }
            known.route.tenant = Some(tenant.to_owned());
            known.issuer = Some(*issuer);
        }
        self.carrier.learned(tenant, issuer);
    }
}

fn run_status(receipt: &Receipt, stdout_from: u64, stderr_from: u64) -> HostRequest {
    HostRequest::RunStatus {
        receipt: receipt.clone(),
        stdout_from,
        stderr_from,
    }
}

fn run_output(
    reply: HostReply,
    receipt: &Receipt,
    stdout_from: u64,
    stderr_from: u64,
) -> Result<RunOutput, HostError> {
    let within = |from: u64, piece: &[u8], total: u64| {
        piece.is_empty()
            || from
                .checked_add(piece.len() as u64)
                .is_some_and(|end| end <= total)
    };
    match reply {
        HostReply::Run {
            status,
            stdout,
            stderr,
        } if status.receipt == *receipt
            && within(stdout_from, &stdout, status.stdout_bytes)
            && within(stderr_from, &stderr, status.stderr_bytes) =>
        {
            Ok(RunOutput {
                status,
                stdout,
                stderr,
            })
        }
        _ => Err(HostError::Protocol),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use harw_protocol::cloud_files_v2::{ChangeOp, Expected};
    use harw_protocol::operator_command::CommandState;

    use super::*;
    pub(crate) use crate::keys::tests::TestResult;
    use crate::keys::tests::{NOW, direct, keys, route};
    use crate::visit::HostVisit;

    /// What the fake host does with one request.
    pub(crate) enum Answer {
        Reply(HostReply),
        /// The connection breaks. Whether the host acted is up to the test.
        Lost,
        /// The uniform refusal outside the seal.
        RefusedFrame,
        /// The connection takes no frame now.
        Busy,
        /// The answer takes this long.
        Late(Duration, HostReply),
    }

    type Handler = dyn Fn(Lane, HostRequest) -> Answer + Send + Sync;

    /// Connections to a host in memory, with the real host end of the visit.
    pub(crate) struct FakeCarrier {
        keys: Arc<FileKeys>,
        /// As the host sees it, with the tenant.
        route: FileRoute,
        peer: Mutex<Option<FileEnd>>,
        handler: Box<Handler>,
        /// Lanes in the order in which they were opened.
        pub(crate) opened: Mutex<Vec<Lane>>,
        pub(crate) refuse: Mutex<Option<(Lane, CarrierError)>>,
        pub(crate) offline: AtomicBool,
        pub(crate) retired: Mutex<Vec<Lane>>,
        pub(crate) learned: Mutex<Vec<String>>,
    }

    impl FakeCarrier {
        pub(crate) fn new(
            seed: u8,
            handler: impl Fn(Lane, HostRequest) -> Answer + Send + Sync + 'static,
        ) -> TestResult<Arc<Self>> {
            let route = route(Some("tenant"))?;
            Ok(Arc::new(Self {
                keys: Arc::new(keys(seed)?),
                peer: Mutex::new(Some(route.host.clone())),
                route,
                handler: Box::new(handler),
                opened: Mutex::default(),
                refuse: Mutex::default(),
                offline: AtomicBool::new(false),
                retired: Mutex::default(),
                learned: Mutex::default(),
            }))
        }

        pub(crate) fn client(self: &Arc<Self>) -> TestResult<Arc<HostClient>> {
            Ok(Arc::new(HostClient::new(
                Arc::new(FakeHost(Arc::clone(self))),
                Arc::new(keys(40)?),
                KnownHost {
                    route: route(None)?,
                    issuer: None,
                },
            )))
        }
    }

    /// The carrier has to hand itself to its lanes.
    struct FakeHost(Arc<FakeCarrier>);

    struct FakeLane {
        carrier: Arc<FakeCarrier>,
        lane: Lane,
        visit: Mutex<HostVisit>,
        ended: AtomicBool,
    }

    impl FrameCarrier for FakeHost {
        fn lane(&self, lane: Lane) -> CarrierFuture<'_, Arc<dyn FrameLane>> {
            let carrier = Arc::clone(&self.0);
            Box::pin(async move {
                if carrier.offline.load(Ordering::SeqCst) {
                    return Err(CarrierError::Offline);
                }
                let refuse = *lock(&carrier.refuse);
                if let Some((refused, error)) = refuse
                    && refused == lane
                {
                    return Err(error);
                }
                let visit = HostVisit::new(Arc::clone(&carrier.keys), carrier.route.clone(), None)
                    .map_err(|_| CarrierError::Unsupported)?;
                lock(&carrier.opened).push(lane);
                let lane: Arc<dyn FrameLane> = Arc::new(FakeLane {
                    carrier,
                    lane,
                    visit: Mutex::new(visit),
                    ended: AtomicBool::new(false),
                });
                Ok(lane)
            })
        }

        fn learned(&self, tenant: &str, _issuer: &[u8; MESSAGE_PUBLIC_KEY_BYTES]) {
            lock(&self.0.learned).push(tenant.to_owned());
        }

        fn retire(&self) {}
    }

    impl FakeLane {
        async fn answer(&self, body: FrameBody) -> Result<FrameBody, CarrierError> {
            let route = &self.carrier.route;
            let record = match body {
                FrameBody::Hello(hello) => {
                    let context = lock(&self.visit).hello(&hello, direct(&route.client), NOW);
                    return Ok(context.map_or(FrameBody::Refused, FrameBody::Context));
                }
                FrameBody::Open(open) => {
                    let opened = lock(&self.visit).open(&open, NOW, || true);
                    return Ok(opened.map_or(FrameBody::Refused, FrameBody::Record));
                }
                FrameBody::Record(record) => record,
                _ => return Ok(FrameBody::Refused),
            };
            let opened = lock(&self.visit).open_record(&record, NOW);
            let Ok((number, clear)) = opened else {
                return Ok(FrameBody::Refused);
            };
            let Ok(request) = HostRequest::decode(&clear) else {
                return Ok(FrameBody::Refused);
            };
            let reply = match (self.carrier.handler)(self.lane, request) {
                Answer::Reply(reply) => reply,
                Answer::Late(time, reply) => {
                    sleep(time).await;
                    reply
                }
                Answer::Lost => return Err(CarrierError::Offline),
                Answer::RefusedFrame => return Ok(FrameBody::Refused),
                Answer::Busy => return Err(CarrierError::Busy),
            };
            let Ok(clear) = reply.encode() else {
                return Ok(FrameBody::Refused);
            };
            let sealed = lock(&self.visit).seal_record(number, &clear, NOW);
            Ok(sealed.map_or(FrameBody::Refused, FrameBody::Record))
        }
    }

    impl FrameLane for FakeLane {
        fn peer(&self) -> Option<FileEnd> {
            lock(&self.carrier.peer).clone()
        }

        fn frame(&self, frame: SealedFileFrame) -> CarrierFuture<'_, SealedFileFrame> {
            Box::pin(async move {
                if self.ended.load(Ordering::SeqCst) || self.carrier.offline.load(Ordering::SeqCst)
                {
                    return Err(CarrierError::Offline);
                }
                let body = FrameBody::from_frame(&frame).map_err(|_| CarrierError::Offline)?;
                let answer = self.answer(body).await?;
                if self.carrier.offline.load(Ordering::SeqCst) {
                    return Err(CarrierError::Offline);
                }
                answer.into_frame().map_err(|_| CarrierError::Offline)
            })
        }

        fn retire(&self) {
            if !self.ended.swap(true, Ordering::SeqCst) {
                lock(&self.carrier.retired).push(self.lane);
            }
        }
    }

    fn origin(path: &str) -> FileOrigin {
        FileOrigin {
            export: "home".into(),
            path: path.into(),
        }
    }

    fn new_folder(id: &str) -> Change {
        Change {
            change_id: id.into(),
            origin: origin("docs/new"),
            expected: Expected::Absent,
            op: ChangeOp::CreateFolder,
        }
    }

    fn changed(change: &Change) -> HostReply {
        HostReply::Changed {
            result: ChangeResult {
                change_id: change.change_id.clone(),
                origin: Some(change.origin.clone()),
                revision: Some("r-1".into()),
                digest: None,
                trash_id: None,
            },
        }
    }

    fn receipt() -> Receipt {
        Receipt {
            request_id: "a".repeat(32),
            digest: [3; 32],
        }
    }

    fn running(receipt: Receipt) -> HostReply {
        HostReply::Run {
            status: CommandStatus {
                receipt,
                profile: "tools".into(),
                cwd: "work".into(),
                state: CommandState::Running,
                exit_code: None,
                signal: None,
                stdout_bytes: 0,
                stderr_bytes: 0,
                stdout_truncated: false,
                stderr_truncated: false,
            },
            stdout: Vec::new(),
            stderr: Vec::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn the_first_visit_learns_and_reports_the_tenant() -> TestResult {
        let host = FakeCarrier::new(1, |_, _| {
            Answer::Reply(HostReply::Exports {
                exports: Vec::new(),
            })
        })?;
        let client = host.client()?;
        client.open().await?;
        assert!(client.exports().await?.is_empty());
        assert_eq!(*lock(&host.learned), ["tenant"]);
        assert_eq!(*lock(&host.opened), [Lane::Browse]);
        // A new connection of the same host has nothing new to report.
        client.retire().await;
        client.exports().await?;
        assert_eq!(lock(&host.learned).len(), 1);
        assert_eq!(lock(&host.opened).len(), 2);
        assert_eq!(format!("{client:?}"), "HostClient(..)");
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_foreign_peer_is_refused_before_anything_is_sent() -> TestResult {
        let host = FakeCarrier::new(1, |_, _| Answer::RefusedFrame)?;
        let client = host.client()?;
        *lock(&host.peer) = Some(route(None)?.client);
        assert_eq!(client.open().await, Err(HostError::IdentityChanged));
        assert_eq!(*lock(&host.retired), [Lane::Browse]);
        // Without a pinned key a relayed first card is refused as well.
        *lock(&host.peer) = None;
        assert_eq!(client.open().await, Err(HostError::VisitRefused));
        assert!(lock(&host.learned).is_empty());
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn reading_is_repeated_once_on_a_new_connection() -> TestResult {
        let asked = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&asked);
        let host = FakeCarrier::new(1, move |_, _| {
            *lock(&counter) += 1;
            Answer::RefusedFrame
        })?;
        let client = host.client()?;
        assert_eq!(client.exports().await.err(), Some(HostError::Offline));
        assert_eq!(*lock(&asked), 2);
        assert_eq!(*lock(&host.retired), [Lane::Browse, Lane::Browse]);
        assert_eq!(
            client.list("no/id", None, None).await.err(),
            Some(HostError::Invalid)
        );
        assert_eq!(*lock(&asked), 2);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_lost_change_is_asked_with_the_same_id_and_made_once() -> TestResult {
        let journal = Arc::new(Mutex::new(Vec::<Change>::new()));
        let asked = Arc::new(Mutex::new(0));
        let (seen, counter) = (Arc::clone(&journal), Arc::clone(&asked));
        let host = FakeCarrier::new(1, move |_, request| {
            let HostRequest::Change(change) = request else {
                return Answer::RefusedFrame;
            };
            *lock(&counter) += 1;
            let mut journal = lock(&seen);
            match journal.iter().find(|known| known.change_id == change.change_id) {
                Some(known) if *known != change => Answer::Reply(HostRefusal::Conflict.into()),
                Some(known) if *lock(&counter) == 3 => Answer::Reply(changed(known)),
                Some(_) => Answer::Reply(HostRefusal::Revoked.into()),
                None => {
                    journal.push(change);
                    Answer::Lost
                }
            }
        })?;
        let client = host.client()?;
        let result = client.change(&new_folder("c-1")).await?;
        assert_eq!(result.change_id, "c-1");
        assert_eq!(*lock(&asked), 3);
        assert_eq!(lock(&journal).len(), 1);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_change_is_never_reported_as_failed() -> TestResult {
        let host = FakeCarrier::new(1, |_, _| Answer::Lost)?;
        let client = host.client()?;
        assert_eq!(
            client.change(&new_folder("c-1")).await.err(),
            Some(HostError::Unanswered)
        );
        assert_eq!(lock(&host.opened).len(), 5);
        // Nothing was sent at all.
        host.offline.store(true, Ordering::SeqCst);
        assert_eq!(
            client.change(&new_folder("c-2")).await.err(),
            Some(HostError::Offline)
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn an_outcome_that_the_host_cannot_tell_is_final() -> TestResult {
        let asked = Arc::new(Mutex::new(0));
        let counter = Arc::clone(&asked);
        let host = FakeCarrier::new(1, move |_, _| {
            *lock(&counter) += 1;
            Answer::Reply(HostRefusal::OutcomeUnknown.into())
        })?;
        assert_eq!(
            host.client()?.change(&new_folder("c-1")).await.err(),
            Some(HostError::Refused(HostRefusal::OutcomeUnknown))
        );
        assert_eq!(*lock(&asked), 1);
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_command_is_started_once_and_then_only_asked_for() -> TestResult {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&requests);
        let host = FakeCarrier::new(1, move |_, request| {
            let mut seen = lock(&seen);
            seen.push(format!("{request:?}"));
            match request {
                HostRequest::RunStart { .. } => Answer::Lost,
                HostRequest::RunStatus { .. } if seen.len() == 2 => Answer::Lost,
                HostRequest::RunStatus { receipt, .. } => Answer::Reply(running(receipt)),
                _ => Answer::RefusedFrame,
            }
        })?;
        let command = RunCommand::Argv {
            argv: vec!["/usr/bin/id".into()],
        };
        let output = host
            .client()?
            .run_start(&receipt(), "tools", "work", command)
            .await?;
        assert_eq!(output.status.state, CommandState::Running);
        assert_eq!(
            *lock(&requests),
            [
                "HostRequest(run_start)",
                "HostRequest(run_status)",
                "HostRequest(run_status)"
            ]
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_refused_status_does_not_mean_that_nothing_ran() -> TestResult {
        let host = FakeCarrier::new(1, |_, request| match request {
            HostRequest::RunStart { .. } => Answer::Lost,
            _ => Answer::Reply(HostRefusal::Unsupported.into()),
        })?;
        let command = RunCommand::Shell { line: "id".into() };
        assert_eq!(
            host.client()?
                .run_start(&receipt(), "tools", "work", command)
                .await
                .err(),
            Some(HostError::Refused(HostRefusal::OutcomeUnknown))
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_whole_text_must_match_its_digest() -> TestResult {
        let host = FakeCarrier::new(1, |_, _| {
            Answer::Reply(HostReply::Text {
                revision: "r-1".into(),
                digest: *ContentDigest::of(b"right").as_bytes(),
                size: 5,
                offset: 0,
                text: "wrong".into(),
            })
        })?;
        let client = host.client()?;
        for offset in [0, 1] {
            assert_eq!(
                client.read_text(&origin("a"), offset).await.err(),
                Some(HostError::Protocol)
            );
        }
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_folder_is_listed_with_parents_first() -> TestResult {
        let row = |name: &str, kind, addressable| FileRow {
            name: name.into(),
            addressable,
            kind,
            size: Some(3),
            revision: "r-1".into(),
        };
        let host = FakeCarrier::new(1, move |_, request| {
            let HostRequest::List { path, after, .. } = request else {
                return Answer::RefusedFrame;
            };
            let (entries, next) = match (path.as_deref(), after.as_deref()) {
                (Some("a"), None) => (
                    vec![
                        row("sub", EntryKind::Directory, true),
                        row("bad/name", EntryKind::File, false),
                    ],
                    Some("next"),
                ),
                (Some("a"), Some(_)) => (vec![row("one", EntryKind::File, true)], None),
                (Some("a/sub"), None) => (vec![row("two", EntryKind::File, true)], None),
                (Some("loop"), _) => (Vec::new(), Some("again")),
                _ => return Answer::RefusedFrame,
            };
            Answer::Reply(HostReply::List {
                entries,
                next: next.map(str::to_owned),
                left_out: path.as_deref() == Some("a/sub"),
            })
        })?;
        let client = host.client()?;
        let listing = client.folder_files(&origin("a")).await?;
        assert_eq!(listing.folders, ["a/sub"]);
        let files: Vec<_> = listing.files.iter().map(|file| file.path.as_str()).collect();
        assert_eq!(files, ["a/one", "a/sub/two"]);
        assert!(listing.left_out);
        assert_eq!(listing.unreachable, 1);
        assert_eq!(
            client.folder_files(&origin("loop")).await.err(),
            Some(HostError::Protocol)
        );
        Ok(())
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_or_busy_frame_is_told_apart() -> TestResult {
        let host = FakeCarrier::new(1, |lane, _| match lane {
            Lane::Transfer(0) => Answer::Busy,
            _ => Answer::Late(ANSWER_TIME * 2, HostReply::Cancelled),
        })?;
        let client = host.client()?;
        let cancel = || HostRequest::CancelTransfer {
            transfer_id: "t-1".into(),
        };
        assert_eq!(
            client.transfer(Lane::Transfer(0), cancel()).await.err(),
            Some(HostError::Busy)
        );
        assert!(lock(&host.retired).is_empty());
        assert_eq!(
            client.transfer(Lane::Transfer(1), cancel()).await.err(),
            Some(HostError::Unanswered)
        );
        assert_eq!(*lock(&host.retired), [Lane::Transfer(1)]);
        assert_eq!(
            client.transfer(Lane::Transfer(3), cancel()).await.err(),
            Some(HostError::Invalid)
        );
        Ok(())
    }
}
