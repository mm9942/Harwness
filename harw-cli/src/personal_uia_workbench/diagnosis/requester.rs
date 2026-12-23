//! The owner's lasting permission for one assistant to investigate fixed
//! sources by itself. Without it the assistant has no diagnostic tool.
//!
//! The permission only narrows. Each source still needs its own current
//! share, and nothing here creates, extends or withdraws one. A recording
//! needs another approval, which is used up before it starts.
//!
//! The file is readable without the notebook key and holds no content. Its
//! lock is held for the last check of a permission and for charging its
//! budget, so a withdrawal comes before an investigation or stops it at its
//! next step. What was charged is never given back.
//!
//! The optional [`alerts`] belong to one permission and end with it.

use std::{
    ffi::OsStr,
    fs::File,
    io::{ErrorKind, Read as _},
    num::NonZeroU64,
    os::{fd::AsFd as _, unix::fs::MetadataExt as _},
};

use harw_fsutil::{
    AtomicWriteOptions, AtomicWriteOutcome, EntryType, OpenMode, ensure_private_regular,
    entry_type_at, open_beneath, same_file_at, write_atomic_at_checked,
};
use harw_protocol::{
    endpoint::{CapturePurpose, DiagnosticRequester, EndpointKind},
    uia::AssistantInstanceId,
};
use harw_session_host::uia_catalog::PersonalUiaRecord;

use super::{
    investigate::{InvestigationRequest, InvestigationState},
    investigator::Refused,
    report::{Investigation, Symptom},
    *,
};
use crate::{
    diagnose::{EndpointPin, InvestigationVisit, random_id},
    personal_uia_defense::CheckLimits,
    personal_uia_provision::{INVALID_CONFIRMATION, open_private},
    personal_uia_workbench::notebook_scope,
};

pub(super) mod alerts;

const VERSION: u8 = 1;
const FILE: &str = "diagnosis-requester.json";
const LOCK: &str = ".diagnosis-requester.lock";
const MAX_BYTES: u64 = 64 * 1024;
const MAX_SOURCES: usize = 4;
const MAX_ALIAS_BYTES: usize = 256;
const DEFAULT_QUERIES: u32 = 20;
const MAX_QUERIES: u32 = 100;
const MIN_CAPTURE_SECS: u16 = 5;
const MAX_CAPTURE_SECS: u16 = 30;
const MAX_RECEIPTS: usize = 16;
const WINDOW: SignedDuration = SignedDuration::from_hours(24);
/// Bounds how long an investigation waits for a short change of the file.
const LOCK_ATTEMPTS: u32 = 5;
const LOCK_PAUSE: Duration = Duration::from_millis(50);

/// One read that the owner allowed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Operation {
    /// First, because it proves which session a server shares.
    Session,
    Status,
    Progress,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GrantedEndpoint {
    pub(super) alias: String,
    pub(super) pin: EndpointPin,
}

/// The approval of exactly one recording. The check of the shared session
/// right before it belongs to this approval, not to the budget of reads.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct CapturePermit {
    pub(super) seconds: u16,
    pub(super) purpose: CapturePurpose,
}

/// What the owner allowed one assistant, and from which enrolled device.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct UiaDiagnosticGrant {
    pub(super) instance: AssistantInstanceId,
    pub(super) binding: Binding,
    pub(super) endpoints: Vec<GrantedEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) session: Option<SessionId>,
    pub(super) operations: Vec<Operation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) capture: Option<CapturePermit>,
    /// Single reads within 24 hours.
    pub(super) max_queries: u32,
    /// Without it the permission lasts until it is withdrawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) expires: Option<Timestamp>,
    pub(super) revision: NonZeroU64,
}

impl UiaDiagnosticGrant {
    /// The reads of one source in their order. A phone shares no session.
    pub(super) fn reads(&self, endpoint: &GrantedEndpoint) -> Vec<Operation> {
        [Operation::Session, Operation::Status, Operation::Progress]
            .into_iter()
            .filter(|operation| {
                self.operations.contains(operation)
                    && (*operation != Operation::Session
                        || endpoint.pin.kind() == EndpointKind::Server)
            })
            .collect()
    }

    /// The reads of one investigation.
    pub(super) fn planned(&self) -> u32 {
        let reads: usize = self.endpoints.iter().map(|row| self.reads(row).len()).sum();
        u32::try_from(reads).unwrap_or(u32::MAX)
    }

    pub(super) fn current(&self, now: Timestamp) -> bool {
        self.expires.is_none_or(|end| now < end)
    }

    pub(super) fn requester(&self) -> DiagnosticRequester {
        DiagnosticRequester {
            instance: self.instance.clone(),
            grant_revision: self.revision.get(),
        }
    }

    fn valid(&self) -> bool {
        (1..=MAX_SOURCES).contains(&self.endpoints.len())
            && self.endpoints.iter().enumerate().all(|(index, row)| {
                !row.alias.is_empty()
                    && row.alias.len() <= MAX_ALIAS_BYTES
                    && row.pin.valid()
                    && !self.reads(row).is_empty()
                    && self.endpoints[..index]
                        .iter()
                        .all(|other| other.pin != row.pin)
            })
            && self
                .operations
                .iter()
                .enumerate()
                .all(|(index, row)| !self.operations[..index].contains(row))
            && self.session.is_some() == self.operations.contains(&Operation::Session)
            && (self.session.is_none()
                || self
                    .endpoints
                    .iter()
                    .any(|row| row.pin.kind() == EndpointKind::Server))
            && self
                .capture
                .is_none_or(|row| (MIN_CAPTURE_SECS..=MAX_CAPTURE_SECS).contains(&row.seconds))
            && (1..=MAX_QUERIES).contains(&self.max_queries)
            && self.planned() <= self.max_queries
    }

    /// Whether the stored permission covers every read of this one. The
    /// permit is left out, because a running investigation has used it up.
    pub(super) fn within(&self, stored: &Self) -> bool {
        self.valid()
            && self.instance == stored.instance
            && self.binding == stored.binding
            && self.revision == stored.revision
            && self
                .endpoints
                .iter()
                .all(|row| stored.endpoints.contains(row))
            && self
                .operations
                .iter()
                .all(|row| stored.operations.contains(row))
            && (self.session.is_none() || self.session == stored.session)
            && self.max_queries <= stored.max_queries
            && match (self.expires, stored.expires) {
                (_, None) => true,
                (Some(end), Some(stored)) => end <= stored,
                (None, Some(_)) => false,
            }
    }

    /// Whether this allows nothing beyond the stored permission.
    pub(super) fn narrows(&self, stored: &Self) -> bool {
        self.within(stored)
            && match (self.capture, stored.capture) {
                (None, _) => true,
                (Some(own), Some(stored)) => {
                    own.seconds <= stored.seconds && own.purpose == stored.purpose
                }
                (Some(_), None) => false,
            }
    }

    /// The part of this stored permission which one check may use. The limit
    /// of 24 hours stays as it is, because it is compared with all reads.
    pub(super) fn narrowed(&self, limits: &CheckLimits) -> std::result::Result<Self, Refused> {
        let wanted = |operation: Operation| match operation {
            Operation::Session => limits.session,
            Operation::Status => limits.status,
            Operation::Progress => limits.progress,
        };
        let complete = [Operation::Session, Operation::Status, Operation::Progress]
            .into_iter()
            .all(|operation| !wanted(operation) || self.operations.contains(&operation));
        if self.revision != limits.permission || !complete {
            return Err(Refused::NotAllowed);
        }
        let narrow = Self {
            endpoints: limits
                .sources
                .iter()
                .map(|index| self.endpoints.get(*index).cloned())
                .collect::<Option<_>>()
                .ok_or(Refused::NotAllowed)?,
            session: self.session.clone().filter(|_| limits.session),
            operations: self
                .operations
                .iter()
                .copied()
                .filter(|operation| wanted(*operation))
                .collect(),
            capture: self.capture.filter(|_| limits.capture),
            ..self.clone()
        };
        if !narrow.valid() {
            return Err(Refused::NotAllowed);
        }
        if narrow.planned() > limits.max_queries {
            return Err(Refused::Budget);
        }
        Ok(narrow)
    }
}

/// The reads of the current 24 hours.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Window {
    started: Option<Timestamp>,
    used: u32,
}

impl Window {
    /// A clock that was set back keeps the window and what it has used.
    fn at(self, now: Timestamp) -> Self {
        match self.started {
            Some(started) if now.duration_since(started) < WINDOW => self,
            _ => Self {
                started: Some(now),
                used: 0,
            },
        }
    }

    fn left(self, limit: u32, now: Timestamp) -> u32 {
        limit.saturating_sub(self.at(now).used)
    }
}

/// What remains of an investigation. It holds no result and no source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    id: ContentDigest,
    started: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    finished: Option<Timestamp>,
    /// [`InvestigationState::Reserved`] after a crash means that the outcome
    /// is unknown.
    state: InvestigationState,
    symptom: Symptom,
    capture: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answered: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    failures: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct State {
    version: u8,
    scope: ContentDigest,
    /// Grows with every change of the owner, also with a withdrawal.
    revision: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    grant: Option<UiaDiagnosticGrant>,
    window: Window,
    receipts: Vec<Receipt>,
    /// Off without an entry. They hold only for the permission they name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    alerts: Option<alerts::Alerts>,
    /// Oldest entry first. It stays when the alerts end, so that switching
    /// them off and on repeats nothing.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    incidents: Vec<alerts::Incident>,
}

impl State {
    fn empty(scope: ContentDigest) -> Self {
        Self {
            version: VERSION,
            scope,
            revision: 0,
            grant: None,
            window: Window::default(),
            receipts: Vec::new(),
            alerts: None,
            incidents: Vec::new(),
        }
    }

    fn valid(&self) -> bool {
        self.version == VERSION
            && self.receipts.len() <= MAX_RECEIPTS
            && self
                .grant
                .as_ref()
                .is_none_or(|grant| grant.valid() && grant.revision.get() <= self.revision)
            && alerts::valid(self)
    }

    fn next(&self) -> Result<NonZeroU64> {
        self.revision
            .checked_add(1)
            .and_then(NonZeroU64::new)
            .ok_or_else(damaged)
    }

    /// Replace or end the permission. Its alerts end with it.
    fn set_grant(&mut self, revision: NonZeroU64, grant: Option<UiaDiagnosticGrant>) {
        self.revision = revision.get();
        self.grant = grant;
        self.alerts = None;
    }

    pub(super) fn granted(&self, now: Timestamp) -> Option<&UiaDiagnosticGrant> {
        self.grant.as_ref().filter(|grant| grant.current(now))
    }

    /// Whether the budget covers one more investigation.
    pub(super) fn affords(&self, grant: &UiaDiagnosticGrant, now: Timestamp) -> bool {
        self.window.left(grant.max_queries, now) >= grant.planned()
    }

    /// Use up the reads and the permit of one investigation. The caller saves
    /// this before anything is sent.
    pub(super) fn begin(
        &mut self,
        grant: &UiaDiagnosticGrant,
        request: &InvestigationRequest,
        now: Timestamp,
    ) -> Result<(ContentDigest, Option<CapturePermit>)> {
        let stored = self.granted(now).ok_or(HostError::Revoked)?;
        if !grant.current(now) || !grant.narrows(stored) {
            return Err(HostError::Revoked);
        }
        if request.capture && grant.capture.is_none() {
            return Err(denied("Für eine Aufzeichnung fehlt die eigene Freigabe."));
        }
        if !self.affords(grant, now) {
            return Err(denied("Die Abfragen dieses Tages sind verbraucht."));
        }
        let nonce = random_id().map_err(|_| unavailable())?;
        let id = digest(&(
            "harw.uia.diagnosis.investigation.v1",
            self.scope,
            grant.revision,
            now,
            nonce,
        ))?;
        let permit = grant.capture.filter(|_| request.capture);
        if permit.is_some()
            && let Some(stored) = &mut self.grant
        {
            stored.capture = None;
        }
        self.window = self.window.at(now);
        self.window.used = self.window.used.saturating_add(grant.planned());
        if self.receipts.len() >= MAX_RECEIPTS {
            self.receipts.remove(0);
        }
        self.receipts.push(Receipt {
            id,
            started: now,
            finished: None,
            state: InvestigationState::Reserved,
            symptom: request.symptom,
            capture: request.capture,
            answered: None,
            failures: None,
        });
        Ok((id, permit))
    }

    /// Whether the investigation under `grant` may go on.
    fn allows(&self, grant: &UiaDiagnosticGrant, now: Timestamp) -> bool {
        grant.current(now) && self.granted(now).is_some_and(|stored| grant.within(stored))
    }

    /// Record the end. Without a result it was withdrawn.
    fn finish(
        &mut self,
        id: ContentDigest,
        result: Option<&Investigation>,
        now: Timestamp,
    ) -> InvestigationState {
        let state = match result {
            None => InvestigationState::Withdrawn,
            Some(result) if result.failures() > 0 => InvestigationState::Partial,
            Some(_) => InvestigationState::Complete,
        };
        if let Some(row) = self
            .receipts
            .iter_mut()
            .find(|row| row.id == id && row.state == InvestigationState::Reserved)
        {
            row.state = state;
            row.finished = Some(now);
            row.answered = result.map(Investigation::answered);
            row.failures = result.map(Investigation::failures);
        }
        state
    }
}

fn damaged() -> HostError {
    HostError::Storage(
        "Die Diagnoseerlaubnis in diagnosis-requester.json ist nicht lesbar. Sie gilt nicht."
            .into(),
    )
}

fn unavailable() -> HostError {
    HostError::Storage("Die Diagnoseerlaubnis kann nicht geändert werden.".into())
}

/// The file as it is. Missing means that nothing was ever allowed.
fn load(directory: &File) -> Result<Option<State>> {
    let fd = directory.as_fd();
    let path = Path::new(FILE);
    match entry_type_at(fd, path)? {
        None => return Ok(None),
        Some(EntryType::File) => {}
        Some(_) => return Err(damaged()),
    }
    let file = open_beneath(fd, path, OpenMode::read_only())?;
    ensure_private_regular(&file)?;
    let meta = file.metadata()?;
    if meta.nlink() != 1 || meta.len() > MAX_BYTES {
        return Err(damaged());
    }
    let mut bytes = Vec::new();
    (&file).take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 != meta.len() {
        return Err(damaged());
    }
    let state: State = serde_json::from_slice(&bytes).map_err(|_| damaged())?;
    state.valid().then_some(state).ok_or_else(damaged).map(Some)
}

/// A permission of another conversation or coordinator does not count. Its
/// revision and what it used stay.
pub(super) fn read(directory: &File, scope: ContentDigest) -> Result<State> {
    Ok(match load(directory)? {
        None => State::empty(scope),
        Some(state) if state.scope == scope => state,
        Some(state) => State {
            revision: state.revision,
            window: state.window,
            ..State::empty(scope)
        },
    })
}

/// What the owner of an assistant may choose for checks of findings. It names
/// neither a pin nor a session, and it changes nothing.
pub(crate) struct PermittedChecks {
    pub(crate) revision: NonZeroU64,
    /// In the order of their positions, which start with 1.
    pub(crate) sources: Vec<(EndpointKind, String)>,
    pub(crate) session: bool,
    pub(crate) status: bool,
    pub(crate) progress: bool,
    /// Whether an unused approval for one recording exists.
    pub(crate) capture: bool,
    pub(crate) expires: Option<Timestamp>,
}

/// The stored permission of this assistant, while exactly the enrollment
/// behind it is still in its notebook. A device grant that changed without a
/// new enrollment is not seen here. Every read still asks for it. An error,
/// also of a notebook in use, is unknown and not an absent permission.
fn standing(directory: &File, record: &PersonalUiaRecord) -> Result<Option<UiaDiagnosticGrant>> {
    let scope = notebook_scope(record)?;
    let State { grant, .. } = read(directory, scope)?;
    let Some(grant) = grant.filter(|grant| grant.instance == record.instance.instance_id) else {
        return Ok(None);
    };
    let enrolled = Session::existing(directory, scope)?
        .is_some_and(|session| session.state.enrolled.contains(&grant.binding));
    Ok(enrolled.then_some(grant))
}

/// Also a permission that has ended, so that the caller can name its end.
pub(crate) fn permitted_checks(
    directory: &File,
    record: &PersonalUiaRecord,
) -> Result<Option<PermittedChecks>> {
    Ok(standing(directory, record)?.map(|grant| PermittedChecks {
        revision: grant.revision,
        sources: grant
            .endpoints
            .iter()
            .map(|row| (row.pin.kind(), row.alias.clone()))
            .collect(),
        session: grant.operations.contains(&Operation::Session),
        status: grant.operations.contains(&Operation::Status),
        progress: grant.operations.contains(&Operation::Progress),
        capture: grant.capture.is_some(),
        expires: grant.expires,
    }))
}

/// Whether these bounds stay inside the stored permission now. Unknown is no.
pub(crate) fn covers_checks(
    directory: &File,
    record: &PersonalUiaRecord,
    now: Timestamp,
    limits: &CheckLimits,
) -> bool {
    standing(directory, record)
        .ok()
        .flatten()
        .is_some_and(|grant| grant.current(now) && grant.narrowed(limits).is_ok())
}

/// Exclusive for every change of the file. Never waits for the notebook.
struct Held<'a> {
    directory: &'a File,
    lock: File,
}

impl<'a> Held<'a> {
    fn open(directory: &'a File) -> Result<Self> {
        let fd = directory.as_fd();
        let path = Path::new(LOCK);
        if entry_type_at(fd, path)?.is_some_and(|kind| kind != EntryType::File) {
            return Err(damaged());
        }
        let mode = OpenMode {
            create: true,
            ..OpenMode::read_write()
        };
        let lock = open_beneath(fd, path, mode)?;
        ensure_private_regular(&lock)?;
        lock.try_lock()
            .map_err(|_| HostError::Busy("Die Diagnoseerlaubnis wird gerade geändert.".into()))?;
        let held = Self { directory, lock };
        held.pinned()?.then_some(held).ok_or_else(damaged)
    }

    /// As [`Self::open`], for a caller that can wait a moment.
    fn open_soon(directory: &'a File) -> Result<Self> {
        for _ in 1..LOCK_ATTEMPTS {
            match Self::open(directory) {
                Err(HostError::Busy(_)) => std::thread::sleep(LOCK_PAUSE),
                result => return result,
            }
        }
        Self::open(directory)
    }

    fn pinned(&self) -> std::io::Result<bool> {
        Ok(self.lock.metadata()?.nlink() == 1
            && same_file_at(self.directory.as_fd(), Path::new(LOCK), &self.lock)?)
    }

    /// `live` is checked again after the temporary file was written.
    fn save(&self, state: &State, live: &dyn Fn() -> bool) -> Result<()> {
        let bytes = serde_json::to_vec(state).map_err(|_| unavailable())?;
        if !state.valid() || bytes.len() as u64 > MAX_BYTES {
            return Err(unavailable());
        }
        let outcome = write_atomic_at_checked(
            self.directory.as_fd(),
            OsStr::new(FILE),
            &bytes,
            AtomicWriteOptions::private(),
            || {
                if !self.pinned()? || !live() {
                    return Err(ErrorKind::PermissionDenied.into());
                }
                Ok(())
            },
        )
        .map_err(|error| match error.kind() {
            ErrorKind::PermissionDenied => HostError::Revoked,
            _ => unavailable(),
        })?;
        match outcome {
            AtomicWriteOutcome::Committed => Ok(()),
            AtomicWriteOutcome::DurabilityUncertain(_) => Err(HostError::Storage(
                "Der Stand der Diagnoseerlaubnis ist unklar. Mit show erneut lesen.".into(),
            )),
        }
    }
}

/// One investigation that has used up its reads and its permit.
pub(super) struct Reservation<'a> {
    directory: &'a File,
    scope: ContentDigest,
    grant: &'a UiaDiagnosticGrant,
    pub(super) id: ContentDigest,
    pub(super) permit: Option<CapturePermit>,
}

impl<'a> Reservation<'a> {
    pub(super) fn open(
        directory: &'a File,
        scope: ContentDigest,
        grant: &'a UiaDiagnosticGrant,
        request: &InvestigationRequest,
    ) -> Result<Self> {
        let held = Held::open_soon(directory)?;
        let mut state = read(directory, scope)?;
        let (id, permit) = state.begin(grant, request, Timestamp::now())?;
        held.save(&state, &|| grant.current(Timestamp::now()))?;
        Ok(Self {
            directory,
            scope,
            grant,
            id,
            permit,
        })
    }

    /// Read again before every step. Anything unreadable stops.
    pub(super) fn live(&self) -> bool {
        read(self.directory, self.scope)
            .is_ok_and(|state| state.allows(self.grant, Timestamp::now()))
    }

    /// The last check before the result is handed on. A withdrawal drops it.
    pub(super) fn close(
        self,
        result: Option<Investigation>,
    ) -> Result<(InvestigationState, Option<Investigation>)> {
        let held = Held::open_soon(self.directory)?;
        let mut state = read(self.directory, self.scope)?;
        let now = Timestamp::now();
        let result = result.filter(|_| state.allows(self.grant, now));
        let outcome = state.finish(self.id, result.as_ref(), now);
        held.save(&state, &|| true)?;
        Ok((outcome, result))
    }
}

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Clone, Debug)]
struct Selected {
    alias: String,
    handle: String,
}

fn selected(value: &str) -> std::result::Result<Selected, String> {
    value
        .rsplit_once('=')
        .filter(|(alias, handle)| !alias.is_empty() && !handle.is_empty())
        .map(|(alias, handle)| Selected {
            alias: alias.to_owned(),
            handle: handle.to_owned(),
        })
        .ok_or_else(|| "Erwartet wird ALIAS=KENNUNG.".into())
}

#[derive(Debug, clap::Args)]
struct Allow {
    /// Gepinnter Onion-Alias und Endpunktkennung aus harw diagnose list. Bis zu viermal.
    ///
    /// Ein Handy braucht eine dauerhafte Freigabe für dieses Gerät.
    #[arg(long = "source", value_name = "ALIAS=KENNUNG", required = true, value_parser = selected)]
    sources: Vec<Selected>,
    /// Genau diese Serversitzung. Gibt der Server eine andere frei, wird dort nichts gelesen.
    #[arg(long, requires = "inspect_session")]
    session: Option<String>,
    /// Alter des letzten Ereignisses lesen.
    #[arg(long)]
    status: bool,
    /// Eine begrenzte Seite mit Fortschrittsmarkern lesen.
    #[arg(long)]
    progress: bool,
    /// Zustand der mit --session genannten Sitzung lesen.
    #[arg(long, requires = "session")]
    inspect_session: bool,
    /// Einzelne Abfragen innerhalb von 24 Stunden.
    #[arg(long, default_value_t = DEFAULT_QUERIES, value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_QUERIES)))]
    max_queries: u32,
    /// Ohne Angabe gilt die Erlaubnis bis zum Widerruf.
    #[arg(long)]
    expires_at: Option<Timestamp>,
    /// Bestätigt genau die angezeigte Erlaubnis.
    #[arg(long)]
    confirm: Option<String>,
}

/// Why the owner approves the recording.
#[derive(Clone, Copy, Debug, ValueEnum)]
enum Purpose {
    Stalled,
    Slow,
    Connection,
    Other,
}

impl From<Purpose> for CapturePurpose {
    fn from(purpose: Purpose) -> Self {
        match purpose {
            Purpose::Stalled => Self::Stalled,
            Purpose::Slow => Self::Slow,
            Purpose::Connection => Self::Connection,
            Purpose::Other => Self::Other,
        }
    }
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Diesem Assistenten eigene, rein lesende Prüfungen fester Quellen erlauben.
    Allow(Allow),
    /// Genau eine Aufzeichnung zusätzlich freigeben.
    ApproveCapture {
        #[arg(long, value_parser = clap::value_parser!(u16).range(i64::from(MIN_CAPTURE_SECS)..=i64::from(MAX_CAPTURE_SECS)))]
        seconds: u16,
        #[arg(long, value_enum)]
        purpose: Purpose,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Bei Stillstand der erlaubten Sitzung von selbst einmal nachsehen und melden. Ohne diese Freigabe aus.
    Alerts {
        #[command(flatten)]
        settings: alerts::Settings,
        /// Bestätigt genau die angezeigten Meldungen.
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Die Meldungen bei Stillstand wieder ausschalten.
    AlertsOff {
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Die Erlaubnis und eine unbenutzte Aufzeichnungsfreigabe zurückziehen.
    Withdraw {
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Erlaubnis, Budget und Belege anzeigen, ohne Verbindung.
    Show,
}

fn confirmed(given: &str, expected: ContentDigest) -> Result<()> {
    if given != expected.to_string() {
        return Err(denied(INVALID_CONFIRMATION));
    }
    Ok(())
}

/// Whether a session belongs to no project with its own memory. What cannot be
/// verified does not count. A session of another server is unknown here and
/// passes.
pub(super) fn ordinary(home: &Path, session: &SessionId) -> bool {
    crate::runtime_entry::profile_sessions_root(home).is_ok_and(|sessions| {
        harw_session_store::session_part(&sessions, session).is_ok_and(|part| part.is_none())
    })
}

async fn allow(home: &Path, target: &Target, args: &Allow) -> Result<Value> {
    let operations: Vec<_> = [
        (args.inspect_session, Operation::Session),
        (args.status, Operation::Status),
        (args.progress, Operation::Progress),
    ]
    .into_iter()
    .filter_map(|(chosen, operation)| chosen.then_some(operation))
    .collect();
    if operations.is_empty() {
        return Err(denied(
            "Mindestens --status, --progress oder --inspect-session angeben.",
        ));
    }
    if args.sources.len() > MAX_SOURCES {
        return Err(denied("Höchstens vier Quellen angeben."));
    }
    let session = args
        .session
        .as_deref()
        .map(SessionId::try_from_str)
        .transpose()
        .map_err(|_| denied("Ungültige Sitzungskennung."))?;
    if session
        .as_ref()
        .is_some_and(|session| !ordinary(home, session))
    {
        return Err(denied(
            "Diese Sitzung gehört zu einem Projekt mit eigenem Gedächtnis oder ihre Zuordnung ist nicht prüfbar.",
        ));
    }
    // The local authority comes first, and no lock is held for the network.
    let (before, revision) = enrolled(home, target, |owner, session| {
        let next = read(owner.dir, owner.scope)?.next()?;
        Ok((owner.enrollment(session)?, next))
    })
    .await?;
    let instance = target.record().instance.instance_id.clone();
    let requester = DiagnosticRequester {
        instance: instance.clone(),
        grant_revision: revision.get(),
    };
    let mut visits: Vec<(&str, InvestigationVisit)> = Vec::new();
    let mut endpoints = Vec::new();
    let mut shown = Vec::new();
    for source in &args.sources {
        let known = visits.iter().position(|(alias, _)| *alias == source.alias);
        let index = match known {
            Some(index) => index,
            None => {
                let visit = InvestigationVisit::open(home, &source.alias, &requester)
                    .await
                    .map_err(|failure| denied(unreachable_text(failure)))?;
                if !visit
                    .viewer()
                    .is_some_and(|viewer| matches_viewer(target, viewer))
                {
                    return Err(HostError::Revoked);
                }
                visits.push((source.alias.as_str(), visit));
                visits.len() - 1
            }
        };
        let (_, visit) = &visits[index];
        let pin = visit
            .pin(&source.handle)
            .map_err(|reason| denied(&reason))?;
        let described = visit.describe(&pin);
        shown.push(json!({
            "host": source.alias, "endpoint": source.handle, "kind": pin.kind(),
            "domain": described.map(|(domain, _)| domain),
            "source_allows_capture": described.map(|(_, capture)| capture),
        }));
        endpoints.push(GrantedEndpoint {
            alias: source.alias.clone(),
            pin,
        });
    }
    drop(visits);
    let grant = UiaDiagnosticGrant {
        instance,
        binding: before,
        endpoints,
        session,
        operations,
        capture: None,
        max_queries: args.max_queries,
        expires: args.expires_at,
        revision,
    };
    if !grant.valid() {
        return Err(denied(
            "Diese Erlaubnis ist nicht möglich. Jede Quelle nur einmal nennen und mindestens einmal lesen, --session nur mit einem Server verwenden und --max-queries nicht kleiner als eine Prüfung wählen.",
        ));
    }
    if !grant.current(Timestamp::now()) {
        return Err(denied("Der Ablaufzeitpunkt liegt nicht in der Zukunft."));
    }
    enrolled(home, target, |owner, session| {
        if owner.enrollment(session)? != grant.binding {
            return Err(HostError::Revoked);
        }
        let held = Held::open_soon(owner.dir)?;
        let mut state = read(owner.dir, owner.scope)?;
        if state.next()? != grant.revision {
            return Err(HostError::Revoked);
        }
        let token = digest(&(
            "harw.uia.diagnosis.requester.allow.v1",
            owner.scope,
            state.revision,
            &grant,
        ))?;
        let Some(confirm) = &args.confirm else {
            return Ok(json!({
                "state":"preview", "confirmation":token, "instance":grant.instance,
                "sources":shown, "session":grant.session, "operations":grant.operations,
                "queries_per_investigation":grant.planned(), "max_queries_per_24_hours":grant.max_queries,
                "expires_at":grant.expires,
                "valid_until":if grant.expires.is_some() {"expiry_or_withdrawal"} else {"withdrawal"},
                "replaces_current_permission":state.grant.is_some(),
                "alerts_end":state.alerts.is_some(),
                "confirmation_per_investigation":false,
                "destination":"closed_results_to_this_assistant_and_its_approved_model_provider",
                "capture":false, "automatic_retry":false, "remote_effects":false,
            }));
        };
        confirmed(confirm, token)?;
        state.set_grant(grant.revision, Some(grant.clone()));
        held.save(&state, &|| {
            grant.current(Timestamp::now()) && owner.require_live(owner.grant.expires_at).is_ok()
        })?;
        Ok(json!({
            "state":"allowed", "instance":grant.instance, "revision":grant.revision,
            "expires_at":grant.expires, "capture":false,
        }))
    })
    .await
}

fn unreachable_text(failure: crate::diagnose::Failure) -> &'static str {
    if failure == crate::diagnose::Failure::Unsupported {
        "Der Host unterstützt eigene Prüfungen eines Assistenten noch nicht. Nichts wurde gelesen."
    } else {
        "Der Diagnose-Host ist nicht erreichbar oder dieses Gerät ist dort nicht zugelassen."
    }
}

async fn approve_capture(
    home: &Path,
    target: &Target,
    permit: CapturePermit,
    confirm: Option<&str>,
) -> Result<Value> {
    enrolled(home, target, |owner, session| {
        let binding = owner.enrollment(session)?;
        let held = Held::open_soon(owner.dir)?;
        let mut state = read(owner.dir, owner.scope)?;
        let next = state.next()?;
        let grant = state
            .granted(Timestamp::now())
            .filter(|grant| grant.binding == binding)
            .ok_or_else(|| {
                denied("Zuerst mit requester allow von diesem Gerät aus Prüfungen erlauben.")
            })?;
        let token = digest(&(
            "harw.uia.diagnosis.requester.capture.v1",
            owner.scope,
            state.revision,
            grant,
            permit,
        ))?;
        let mut grant = grant.clone();
        let Some(confirm) = confirm else {
            return Ok(json!({
                "state":"preview", "confirmation":token, "instance":grant.instance,
                "captures":1, "max_seconds":permit.seconds, "purpose":permit.purpose,
                "replaces_unused_approval":grant.capture.is_some(),
                "source_must_allow_capture":true, "used_up_before_start":true,
                "expires_at":grant.expires,
            }));
        };
        confirmed(confirm, token)?;
        let expires = grant.expires;
        grant.capture = Some(permit);
        state.revision = next.get();
        state.grant = Some(grant);
        held.save(&state, &|| {
            expires.is_none_or(|end| Timestamp::now() < end)
                && owner.require_live(owner.grant.expires_at).is_ok()
        })?;
        Ok(json!({
            "state":"approved", "captures":1, "max_seconds":permit.seconds,
            "purpose":permit.purpose,
        }))
    })
    .await
}

/// Needs neither the enrollment nor a source, so that it always works.
fn withdraw(directory: &File, scope: ContentDigest, confirm: Option<&str>) -> Result<Value> {
    let held = Held::open_soon(directory)?;
    // Also a permission that does not count at the moment.
    let mut state = load(directory)?.unwrap_or_else(|| State::empty(scope));
    let Some(grant) = &state.grant else {
        return Ok(json!({"state":"not_allowed"}));
    };
    let token = digest(&(
        "harw.uia.diagnosis.requester.withdraw.v1",
        state.scope,
        state.revision,
        grant,
    ))?;
    let Some(confirm) = confirm else {
        return Ok(json!({
            "state":"preview", "confirmation":token, "instance":grant.instance,
            "unused_capture_approval":grant.capture.is_some(),
            "alerts_end":state.alerts.is_some(),
            "running_investigation":"stops_at_its_next_step",
        }));
    };
    confirmed(confirm, token)?;
    let next = state.next()?;
    state.set_grant(next, None);
    held.save(&state, &|| true)?;
    Ok(json!({"state":"withdrawn"}))
}

/// A retired assistant keeps no permission. Without a file nothing is written.
pub(super) fn retire(directory: &File) -> Result<()> {
    if load(directory)?.is_none_or(|state| state.grant.is_none()) {
        return Ok(());
    }
    let held = Held::open_soon(directory)?;
    let Some(mut state) = load(directory)?.filter(|state| state.grant.is_some()) else {
        return Ok(());
    };
    let next = state.next()?;
    state.set_grant(next, None);
    held.save(&state, &|| true)
}

fn show(directory: &File, scope: ContentDigest, now: Timestamp) -> Result<Value> {
    let state = read(directory, scope)?;
    let name = match &state.grant {
        None => "not_allowed",
        Some(grant) if grant.current(now) => "allowed",
        Some(_) => "expired",
    };
    Ok(json!({
        "state":name, "permission":state.grant,
        "queries_left":state.grant.as_ref().map(|grant| state.window.left(grant.max_queries, now)),
        "receipts":state.receipts, "reserved_receipt":"outcome_unknown_and_never_repeated",
        "alerts":state.alerts,
        "incidents":state.incidents.iter().map(alerts::Incident::shown).collect::<Vec<_>>(),
    }))
}

pub(super) async fn run(home: &Path, target: &Target, args: &Args) -> Result<Value> {
    match &args.action {
        Action::Allow(request) => allow(home, target, request).await,
        Action::ApproveCapture {
            seconds,
            purpose,
            confirm,
        } => {
            let permit = CapturePermit {
                seconds: *seconds,
                purpose: (*purpose).into(),
            };
            approve_capture(home, target, permit, confirm.as_deref()).await
        }
        Action::Alerts { settings, confirm } => {
            alerts::permit(home, target, *settings, confirm.as_deref()).await
        }
        Action::AlertsOff { confirm } => alerts::end(
            &open_private(&target.instance_dir())?,
            notebook_scope(target.record())?,
            confirm.as_deref(),
        ),
        Action::Withdraw { confirm } => withdraw(
            &open_private(&target.instance_dir())?,
            notebook_scope(target.record())?,
            confirm.as_deref(),
        ),
        Action::Show => show(
            &open_private(&target.instance_dir())?,
            notebook_scope(target.record())?,
            Timestamp::now(),
        ),
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use harw_types::{DeviceId, NodeId};

    use super::*;

    pub(super) type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    pub(super) fn at(second: i64) -> TestResult<Timestamp> {
        Ok(Timestamp::from_second(second)?)
    }

    pub(in super::super) fn grant() -> TestResult<UiaDiagnosticGrant> {
        Ok(UiaDiagnosticGrant {
            instance: AssistantInstanceId::parse("helper")?,
            binding: Binding {
                device: DeviceId::try_from_str("private-laptop")?,
                enrollment: 4,
                grant_revision: NonZeroU64::MIN,
                digest: ContentDigest::of(b"binding"),
            },
            endpoints: vec![
                GrantedEndpoint {
                    alias: "private-studio".into(),
                    pin: EndpointPin::Server {
                        enrollment: ContentDigest::of(b"gateway"),
                        node: NodeId::try_from_str("private-server")?,
                    },
                },
                GrantedEndpoint {
                    alias: "private-studio".into(),
                    pin: EndpointPin::Phone {
                        handle: "0123456789abcdef".repeat(2),
                    },
                },
            ],
            session: Some(SessionId::try_from_str("private-session")?),
            operations: vec![Operation::Session, Operation::Status],
            capture: Some(CapturePermit {
                seconds: 20,
                purpose: CapturePurpose::Stalled,
            }),
            max_queries: 6,
            expires: None,
            revision: NonZeroU64::MIN,
        })
    }

    pub(super) fn state(scope: ContentDigest) -> TestResult<State> {
        Ok(State {
            revision: 1,
            grant: Some(grant()?),
            ..State::empty(scope)
        })
    }

    fn request(capture: bool) -> InvestigationRequest {
        InvestigationRequest {
            symptom: Symptom::NoAnswer,
            capture,
        }
    }

    pub(super) fn directory() -> TestResult<(tempfile::TempDir, File)> {
        let root = tempfile::tempdir()?;
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))?;
        let file = open_private(root.path())?;
        Ok((root, file))
    }

    #[test]
    fn nothing_is_allowed_by_default_or_by_an_unreadable_file() -> TestResult {
        let (root, dir) = directory()?;
        let scope = ContentDigest::of(b"scope");
        assert_eq!(read(&dir, scope)?, State::empty(scope));
        assert!(read(&dir, scope)?.granted(at(1)?).is_none());

        let stored = state(scope)?;
        Held::open(&dir)?.save(&stored, &|| true)?;
        assert_eq!(read(&dir, scope)?, stored);
        // Until revoked means at any later time.
        assert!(stored.granted(at(100_000_000_000)?).is_some());

        // Another conversation has no permission, but revisions go on.
        let foreign = read(&dir, ContentDigest::of(b"other"))?;
        assert!(foreign.grant.is_none() && foreign.revision == 1);

        let path = root.path().join(FILE);
        let text = std::fs::read_to_string(&path)?;
        for damaged in [
            text.replace(r#""version":1"#, r#""version":2"#),
            text.replace(r#""window""#, r#""later":1,"window""#),
            text.replace(r#""max_queries":6"#, r#""max_queries":1000"#),
            text[1..].to_owned(),
        ] {
            assert_ne!(damaged, text);
            std::fs::write(&path, damaged)?;
            assert!(read(&dir, scope).is_err());
        }
        std::fs::write(&path, &text)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644))?;
        assert!(read(&dir, scope).is_err());
        Ok(())
    }

    #[test]
    fn a_withdrawal_needs_only_the_file_and_never_reuses_a_revision() -> TestResult {
        let (_root, dir) = directory()?;
        let scope = ContentDigest::of(b"scope");
        assert_eq!(withdraw(&dir, scope, None)?["state"], "not_allowed");
        Held::open(&dir)?.save(&state(scope)?, &|| true)?;
        // Also after the conversation has changed.
        let other = ContentDigest::of(b"other");
        let preview = withdraw(&dir, other, None)?;
        assert_eq!(preview["state"], "preview");
        assert!(withdraw(&dir, other, Some("wrong")).is_err());
        assert!(read(&dir, scope)?.granted(at(1)?).is_some());
        let token = preview["confirmation"].as_str().ok_or("token")?;
        assert_eq!(withdraw(&dir, other, Some(token))?["state"], "withdrawn");
        let left = read(&dir, scope)?;
        assert!(left.grant.is_none());
        assert_eq!((left.revision, left.next()?.get()), (2, 3));
        Ok(())
    }

    #[test]
    fn one_check_gets_only_its_part_of_the_permission() -> TestResult {
        let stored = grant()?;
        let limits = || CheckLimits {
            permission: stored.revision,
            sources: vec![1],
            session: false,
            status: true,
            progress: false,
            max_queries: 1,
            max_secs: 45,
            capture: false,
        };
        let part = stored.narrowed(&limits()).map_err(|_| "refused")?;
        assert!(part.narrows(&stored));
        assert_eq!(part.endpoints, stored.endpoints[1..]);
        assert_eq!(part.max_queries, stored.max_queries);
        assert!(part.session.is_none() && part.capture.is_none());
        let refused = |limits: CheckLimits| stored.narrowed(&limits).err();
        for beyond in [
            CheckLimits {
                permission: NonZeroU64::MAX,
                ..limits()
            },
            CheckLimits {
                sources: vec![2],
                ..limits()
            },
            CheckLimits {
                progress: true,
                ..limits()
            },
        ] {
            assert_eq!(refused(beyond), Some(Refused::NotAllowed));
        }
        let more = CheckLimits {
            sources: vec![0, 1],
            ..limits()
        };
        assert_eq!(refused(more), Some(Refused::Budget));
        let recording = CheckLimits {
            capture: true,
            ..limits()
        };
        let part = stored.narrowed(&recording).map_err(|_| "refused")?;
        assert!(part.capture.is_some() && part.narrows(&stored));
        Ok(())
    }

    #[test]
    fn reads_are_charged_before_use_and_never_given_back() -> TestResult {
        let scope = ContentDigest::of(b"scope");
        let grant = grant()?;
        // Session and status of the server, status of the phone.
        assert_eq!(grant.planned(), 3);
        let mut state = state(scope)?;
        let day = 24 * 60 * 60;
        let start = 10 * day;
        state.begin(&grant, &request(false), at(start)?)?;
        let (id, _) = state.begin(&grant, &request(false), at(start + 1)?)?;
        assert_eq!(
            state.finish(id, None, at(start + 2)?),
            InvestigationState::Withdrawn
        );
        assert_eq!(state.window.used, 6);
        for now in [start + 3, start - 5 * day, start + day - 1] {
            assert!(!state.affords(&grant, at(now)?));
            assert!(state.begin(&grant, &request(false), at(now)?).is_err());
        }
        assert_eq!(state.receipts.len(), 2);
        // A crash leaves the first one open.
        assert_eq!(state.receipts[0].state, InvestigationState::Reserved);
        state.begin(&grant, &request(false), at(start + day)?)?;
        assert_eq!(state.window.used, 3);
        Ok(())
    }

    #[test]
    fn a_recording_uses_up_its_own_approval() -> TestResult {
        let mut state = state(ContentDigest::of(b"scope"))?;
        let grant = grant()?;
        let (_, none) = state.begin(&grant, &request(false), at(1)?)?;
        assert_eq!(none, None);
        let (_, permit) = state.begin(&grant, &request(true), at(2)?)?;
        assert_eq!(permit, grant.capture);
        let stored = state.grant.clone().ok_or("grant")?;
        assert_eq!(stored.capture, None);
        // The investigation that took the permit goes on.
        assert!(state.allows(&grant, at(3)?));
        state.window = Window::default();
        for (grant, capture) in [(&grant, true), (&stored, true), (&grant, false)] {
            assert!(state.begin(grant, &request(capture), at(4)?).is_err());
        }
        assert!(state.begin(&stored, &request(false), at(4)?).is_ok());
        Ok(())
    }

    #[test]
    fn a_passed_permission_can_only_be_narrower() -> TestResult {
        let mut stored = grant()?;
        stored.expires = Some(at(100)?);
        assert!(stored.narrows(&stored));
        let mut narrower = stored.clone();
        narrower.endpoints.truncate(1);
        narrower.operations = vec![Operation::Status];
        narrower.session = None;
        narrower.capture = None;
        narrower.max_queries = 3;
        narrower.expires = Some(at(50)?);
        assert!(narrower.narrows(&stored) && !stored.narrows(&narrower));

        let changes: [fn(&mut UiaDiagnosticGrant); 8] = [
            |row| row.binding.enrollment += 1,
            |row| row.binding.digest = ContentDigest::of(b"new enrollment"),
            |row| row.endpoints[0].alias = "other".into(),
            |row| {
                row.endpoints[1].pin = EndpointPin::Phone {
                    handle: "f".repeat(32),
                }
            },
            |row| row.operations.push(Operation::Progress),
            |row| row.max_queries += 1,
            |row| row.expires = None,
            |row| {
                row.capture = Some(CapturePermit {
                    seconds: 21,
                    purpose: CapturePurpose::Stalled,
                })
            },
        ];
        for change in changes {
            let mut wider = stored.clone();
            change(&mut wider);
            assert!(!wider.narrows(&stored), "{wider:?}");
        }
        let mut wider = [
            stored.clone(),
            stored.clone(),
            stored.clone(),
            stored.clone(),
        ];
        wider[0].instance = AssistantInstanceId::parse("other")?;
        wider[1].session = Some(SessionId::try_from_str("other")?);
        wider[2].expires = Some(at(101)?);
        wider[3].revision = NonZeroU64::new(2).ok_or("revision")?;
        assert!(wider.iter().all(|row| !row.narrows(&stored)));
        let mut state = State {
            revision: 1,
            grant: Some(stored.clone()),
            ..State::empty(ContentDigest::of(b"scope"))
        };
        let mut wider = stored;
        wider.binding.digest = ContentDigest::of(b"new enrollment");
        assert!(matches!(
            state.begin(&wider, &request(false), at(1)?),
            Err(HostError::Revoked)
        ));
        assert!(state.receipts.is_empty() && !state.allows(&wider, at(1)?));
        Ok(())
    }

    #[test]
    fn a_withdrawal_during_the_run_drops_the_result() -> TestResult {
        let (_root, dir) = directory()?;
        let scope = ContentDigest::of(b"scope");
        Held::open(&dir)?.save(&state(scope)?, &|| true)?;
        let grant = grant()?;
        let running = Reservation::open(&dir, scope, &grant, &request(true))?;
        assert!(running.permit.is_some() && running.live());
        let preview = withdraw(&dir, scope, None)?;
        let token = preview["confirmation"].as_str().ok_or("token")?;
        withdraw(&dir, scope, Some(token))?;
        assert!(!running.live());
        let result = Investigation::new(Symptom::Slow, Vec::new(), Vec::new(), Vec::new());
        let (outcome, result) = running.close(Some(result))?;
        assert!(outcome == InvestigationState::Withdrawn && result.is_none());
        let left = read(&dir, scope)?;
        assert_eq!(left.receipts[0].state, InvestigationState::Withdrawn);
        assert_eq!(left.receipts[0].answered, None);
        Ok(())
    }

    #[test]
    fn a_session_of_a_project_with_its_own_memory_is_no_source() -> TestResult {
        use crate::runtime_entry::memory_fixture::World;

        let world = World::new()?;
        let open = world.folder("open")?;
        let closed = world.isolated("closed")?;
        let plain = world.session(&open, "plain")?;
        let own = world.session(&closed, "own")?;
        let torn = world.session(&closed, "torn")?;
        let route = world.sessions()?.join(".isolated/routes/torn.route.json");
        std::fs::write(route, b"damaged")?;
        assert!(ordinary(&world.home, &plain));
        assert!(!ordinary(&world.home, &own));
        assert!(!ordinary(&world.home, &torn));
        // Another server knows this session. Nothing here can speak about it.
        let elsewhere = SessionId::try_from_str("elsewhere")?;
        assert!(ordinary(&world.home, &elsewhere));
        Ok(())
    }
}
