//! Optional alerts about the one session that the owner allowed. They are off
//! until the owner confirms them and end with the permission.
//!
//! A pass reads only times and sizes, never a message. Two passes must see the
//! same standstill. It is then stored before anything is sent, starts at most
//! one investigation without a recording and gives one notice. What a pass
//! cannot see is unknown and no standstill.
//!
//! A notice can name a way to help. Nothing here carries it out. A later pass
//! only checks whether the session moves again.

use std::{collections::BTreeMap, sync::Mutex};

use harw_config::UiLanguage;
use harw_protocol::{
    HostedState,
    endpoint::DiagnosticStage,
    uia::{AssistantBackgroundMode, AssistantNoticeKind},
};
use harw_session_host::{
    SessionHost,
    record::{HostedSessionRecord, RecordStore},
    uia_catalog::PersonalUiaRecord,
};
use harw_session_store::{TranscriptStore, store::check_session_file};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{DeviceId, WorkId};
use harwness_sdk::{RecoveryAction, RecoveryProposal, RecoveryVerification};

use super::*;
use crate::{
    personal_uia_outreach::notices::{self, Writer},
    personal_uia_policy,
    personal_uia_workbench::{
        Mount, authorized_owner,
        diagnosis::{
            investigate::run_investigation,
            report::{AlertCause, RecoveryReceipt},
        },
    },
};

const MIN_AFTER: u16 = 5;
const MAX_AFTER: u16 = 240;
const MAX_PER_DAY: u8 = 10;
const MIN_COOLDOWN: u16 = 10;
const MAX_COOLDOWN: u16 = 24 * 60;
/// More than one day can hold, so the daily limit never forgets.
const MAX_INCIDENTS: usize = 16;
/// Passes in a row that must see the same standstill.
const PASSES: u8 = 2;
const RECONNECTS: usize = 3;
const RECONNECT_WINDOW: SignedDuration = SignedDuration::from_mins(10);
/// A notice that could not be entered is retried for this long.
const NOTICE_RETRY: SignedDuration = SignedDuration::from_hours(7 * 24);

#[derive(Clone, Copy, Debug, clap::Args)]
pub(super) struct Settings {
    /// Minuten ohne sichtbaren Fortschritt, ab denen gemeldet wird.
    #[arg(long, default_value_t = 10, value_parser = clap::value_parser!(u16).range(i64::from(MIN_AFTER)..=i64::from(MAX_AFTER)))]
    after_minutes: u16,
    /// Meldungen innerhalb von 24 Stunden.
    #[arg(long, default_value_t = 3, value_parser = clap::value_parser!(u8).range(1..=i64::from(MAX_PER_DAY)))]
    max_per_day: u8,
    /// Mindestabstand zwischen zwei Meldungen in Minuten.
    #[arg(long, default_value_t = 60, value_parser = clap::value_parser!(u16).range(i64::from(MIN_COOLDOWN)..=i64::from(MAX_COOLDOWN)))]
    cooldown_minutes: u16,
}

/// What the owner confirmed. It has no end of its own.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Alerts {
    /// The permission they belong to.
    revision: NonZeroU64,
    after_minutes: u16,
    max_per_day: u8,
    cooldown_minutes: u16,
}

impl Alerts {
    fn new(revision: NonZeroU64, settings: Settings) -> Self {
        Self {
            revision,
            after_minutes: settings.after_minutes,
            max_per_day: settings.max_per_day,
            cooldown_minutes: settings.cooldown_minutes,
        }
    }

    fn valid(&self) -> bool {
        (MIN_AFTER..=MAX_AFTER).contains(&self.after_minutes)
            && (1..=MAX_PER_DAY).contains(&self.max_per_day)
            && (MIN_COOLDOWN..=MAX_COOLDOWN).contains(&self.cooldown_minutes)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    NoProgress,
    TurnFailed,
    Reconnects,
}

impl Kind {
    fn symptom(self) -> Symptom {
        match self {
            Self::NoProgress => Symptom::NoAnswer,
            Self::Reconnects => Symptom::Disconnected,
            Self::TurnFailed => Symptom::Other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum IncidentState {
    /// Stored before anything was sent. After a crash only a missing notice
    /// is entered, and the investigation is never repeated.
    Reserved,
    Reported,
    /// The session went on before a notice was needed.
    MovedOn,
    /// The permission ended while it was looked into.
    Withdrawn,
}

/// One standstill that was looked into. It names no session and no device.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Incident {
    key: ContentDigest,
    /// The permission it was found under. A later one can mean another session.
    revision: NonZeroU64,
    kind: Kind,
    at: Timestamp,
    since: Timestamp,
    /// The stored position of the session at that time.
    marker: ContentDigest,
    state: IncidentState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    recovery: Option<RecoveryReceipt>,
}

impl Incident {
    fn valid(&self) -> bool {
        self.recovery
            .is_none_or(|row| row.proposal == row.proposal.action.proposal())
    }

    /// Whole minutes of the standstill when it was found.
    fn minutes(&self) -> i64 {
        self.at.duration_since(self.since).as_mins().max(0)
    }

    fn id(&self) -> Result<WorkId> {
        WorkId::try_from_str(format!("alert-{}", self.key)).map_err(|_| unavailable())
    }

    pub(super) fn shown(&self) -> Value {
        json!({
            "kind":self.kind, "since":self.since, "at":self.at, "state":self.state,
            "recovery":self.recovery, "operation_receipt":"kept_by_the_operation",
        })
    }
}

/// The alerts of a stored state belong to its permission and its session.
pub(super) fn valid(state: &State) -> bool {
    let incidents = &state.incidents;
    state.alerts.is_none_or(|alerts| {
        alerts.valid()
            && state
                .grant
                .as_ref()
                .is_some_and(|grant| grant.revision == alerts.revision && grant.session.is_some())
    }) && incidents.len() <= MAX_INCIDENTS
        && incidents.iter().enumerate().all(|(index, row)| {
            row.valid() && incidents[..index].iter().all(|other| other.key != row.key)
        })
}

/// Whether this standstill is new and within the limits of the owner. A clock
/// that was set back blocks.
fn admits(incidents: &[Incident], alerts: Alerts, key: ContentDigest, now: Timestamp) -> bool {
    let within = |row: &&Incident, limit: SignedDuration| now.duration_since(row.at) < limit;
    let cooldown = SignedDuration::from_mins(i64::from(alerts.cooldown_minutes));
    let today = incidents.iter().filter(|row| within(row, WINDOW)).count();
    incidents.iter().all(|row| row.key != key)
        && !incidents.iter().any(|row| within(&row, cooldown))
        && today < usize::from(alerts.max_per_day)
}

/// The record of a session that runs on this computer and belongs to the
/// owner. The conversation of the assistant itself is no source, and neither
/// is one of a project with its own memory.
fn hosted(
    target: &Target,
    record: &PersonalUiaRecord,
    session: &SessionId,
) -> Option<HostedSessionRecord> {
    RecordStore::new(&target.remote_dir().join("host"))
        .load(session)
        .ok()
        .flatten()
        .filter(|row| {
            row.tenant.as_ref() == Some(&target.member().tenant)
                && row.session_id != record.canonical_session
                && ordinary(target.home(), &row.session_id)
        })
}

/// Switch the alerts on. Nothing is read or sent now.
pub(super) async fn permit(
    home: &Path,
    target: &Target,
    settings: Settings,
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
            .cloned()
            .ok_or_else(|| {
                denied("Zuerst mit requester allow von diesem Gerät aus Prüfungen erlauben.")
            })?;
        let Some(watched) = &grant.session else {
            return Err(denied(
                "Zuerst mit requester allow --session SITZUNG --inspect-session genau eine Sitzung erlauben.",
            ));
        };
        if hosted(target, owner.record, watched).is_none() {
            return Err(denied(
                "Diese Sitzung läuft nicht auf diesem Rechner oder gehört nicht zu diesem Konto.",
            ));
        }
        let alerts = Alerts::new(grant.revision, settings);
        let token = digest(&(
            "harw.uia.diagnosis.requester.alerts.v1",
            owner.scope,
            state.revision,
            &grant,
            alerts,
        ))?;
        let Some(confirm) = confirm else {
            return Ok(json!({
                "state":"preview", "confirmation":token, "instance":grant.instance,
                "session":grant.session, "after_minutes":alerts.after_minutes,
                "max_per_day":alerts.max_per_day, "cooldown_minutes":alerts.cooldown_minutes,
                "replaces_current_alerts":state.alerts.is_some(),
                "investigations_per_alert":1, "uses_query_budget":true, "capture":false,
                "automatic_recovery":false, "expires_at":grant.expires,
                "valid_until":if grant.expires.is_some() {"expiry_or_withdrawal"} else {"withdrawal"},
                "destination":"notices_of_this_assistant",
            }));
        };
        confirmed(confirm, token)?;
        state.revision = next.get();
        state.alerts = Some(alerts);
        held.save(&state, &|| {
            grant.current(Timestamp::now()) && owner.require_live(owner.grant.expires_at).is_ok()
        })?;
        Ok(json!({
            "state":"alerts_on", "after_minutes":alerts.after_minutes,
            "max_per_day":alerts.max_per_day, "cooldown_minutes":alerts.cooldown_minutes,
        }))
    })
    .await
}

/// Needs neither the enrollment nor the session, so that it always works.
pub(super) fn end(directory: &File, scope: ContentDigest, confirm: Option<&str>) -> Result<Value> {
    let held = Held::open_soon(directory)?;
    let mut state = load(directory)?.unwrap_or_else(|| State::empty(scope));
    let Some(alerts) = state.alerts else {
        return Ok(json!({"state":"not_allowed"}));
    };
    let token = digest(&(
        "harw.uia.diagnosis.requester.alerts-off.v1",
        state.scope,
        state.revision,
        alerts,
    ))?;
    let Some(confirm) = confirm else {
        return Ok(json!({
            "state":"preview", "confirmation":token, "permission_stays":true,
        }));
    };
    confirmed(confirm, token)?;
    state.revision = state.next()?.get();
    state.alerts = None;
    held.save(&state, &|| true)?;
    Ok(json!({"state":"alerts_off"}))
}

/// The device whose permission has alerts now. This opens no notebook and
/// writes nothing.
pub(in crate::personal_uia_workbench) fn armed(
    directory: &File,
    now: Timestamp,
) -> Result<Option<DeviceId>> {
    Ok(load(directory)?
        .filter(|state| state.alerts.is_some())
        .and_then(|state| Some(state.granted(now)?.binding.device.clone())))
}

/// What the running process shows. Only the device that created a session gets
/// this, and a busy session shows nothing.
#[derive(Clone, Copy, Debug)]
struct Live {
    position: u32,
    attached: bool,
    failed: bool,
    /// An answer of the owner is due.
    asks: bool,
}

#[derive(Clone, Debug)]
struct Reading {
    state: HostedState,
    /// Moves only when the state is stored, not with progress.
    updated_at: Timestamp,
    /// Time and size of the transcript. None is unknown.
    written: Option<(Timestamp, u64)>,
    live: Option<Live>,
    marker: ContentDigest,
}

impl Reading {
    fn new(
        state: HostedState,
        updated_at: Timestamp,
        written: Option<(Timestamp, u64)>,
        live: Option<Live>,
    ) -> Result<Self> {
        // The live position starts anew with the process, so it stays out.
        let marker = digest(&(
            "harw.uia.diagnosis.alert.marker.v1",
            updated_at,
            written.map(|(at, _)| at),
            written.map(|(_, size)| size),
        ))?;
        Ok(Self {
            state,
            updated_at,
            written,
            live,
            marker,
        })
    }

    fn works(&self) -> bool {
        matches!(
            self.state,
            HostedState::Running | HostedState::Queued { .. }
        )
    }

    /// Whether the session moved after `before`. A missing value proves nothing.
    fn passed(&self, before: &Self) -> bool {
        let position = |row: &Self| row.live.map(|live| live.position);
        self.updated_at != before.updated_at
            || self
                .written
                .zip(before.written)
                .is_some_and(|(now, then)| now != then)
            || position(self)
                .zip(position(before))
                .is_some_and(|(now, then)| now != then)
    }
}

/// Only the metadata of the transcript. It is never opened.
fn written(home: &Path, target: &Target, session: &SessionId) -> Option<(Timestamp, u64)> {
    let roots = [
        crate::runtime_entry::profile_sessions_root(home).ok(),
        Some(target.remote_dir().join("sessions")),
    ];
    for root in roots.into_iter().flatten() {
        let path = TranscriptStore::new(&root).transcript_path(session).ok()?;
        match path.symlink_metadata() {
            Ok(meta) => {
                check_session_file(&meta).ok()?;
                let at = Timestamp::try_from(meta.modified().ok()?).ok()?;
                return Some((at, meta.len()));
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

/// Something worth looking into, seen in enough passes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Stall {
    kind: Kind,
    since: Timestamp,
}

/// What earlier passes of this process saw. Losing it only takes more passes.
#[derive(Debug)]
struct Track {
    revision: NonZeroU64,
    position: Option<u32>,
    moved_at: Option<Timestamp>,
    attached: Option<bool>,
    reconnects: Vec<Timestamp>,
    candidate: Option<(Kind, ContentDigest, u8)>,
}

static TRACKS: Mutex<BTreeMap<ContentDigest, Track>> = Mutex::new(BTreeMap::new());

impl Track {
    fn new(revision: NonZeroU64) -> Self {
        Self {
            revision,
            position: None,
            moved_at: None,
            attached: None,
            reconnects: Vec::new(),
            candidate: None,
        }
    }

    fn observe(&mut self, reading: &Reading, alerts: Alerts, now: Timestamp) -> Option<Stall> {
        // Shown before and not now, or never anything but the state. That is
        // unknown. It neither confirms nor ends what was seen.
        let blind =
            reading.live.is_none() && (self.position.is_some() || reading.written.is_none());
        if let Some(live) = reading.live {
            if self
                .position
                .replace(live.position)
                .is_some_and(|before| before != live.position)
            {
                self.moved_at = Some(now);
            }
            if self.attached.replace(live.attached) == Some(false) && live.attached {
                self.reconnects.push(now);
            }
        }
        self.reconnects
            .retain(|at| now.duration_since(*at) < RECONNECT_WINDOW);
        if blind {
            return None;
        }
        let Some(stall) = self.stall(reading, alerts, now) else {
            self.candidate = None;
            return None;
        };
        let seen = match self.candidate {
            Some((kind, marker, seen)) if kind == stall.kind && marker == reading.marker => {
                seen.saturating_add(1)
            }
            _ => 1,
        };
        self.candidate = Some((stall.kind, reading.marker, seen));
        (seen >= PASSES).then_some(stall)
    }

    fn stall(&self, reading: &Reading, alerts: Alerts, now: Timestamp) -> Option<Stall> {
        if reading.state == HostedState::Idle && reading.live.is_some_and(|live| live.failed) {
            return Some(Stall {
                kind: Kind::TurnFailed,
                since: reading.updated_at,
            });
        }
        // Waiting for the owner or for other work has a known reason. A queued
        // input hides that reason in the stored state. Without a live view the
        // standstill still counts. The notice then only names what the
        // investigation found and else calls the cause unknown.
        if reading.works() && !reading.live.is_some_and(|live| live.asks) {
            let last = [reading.written.map(|(at, _)| at), self.moved_at]
                .into_iter()
                .flatten()
                .fold(reading.updated_at, Ord::max);
            let after = SignedDuration::from_mins(i64::from(alerts.after_minutes));
            // Negative after the clock was set back, which is no standstill.
            if now.duration_since(last) >= after {
                return Some(Stall {
                    kind: Kind::NoProgress,
                    since: last,
                });
            }
        }
        let first = self.reconnects.first()?;
        (self.reconnects.len() >= RECONNECTS).then_some(Stall {
            kind: Kind::Reconnects,
            since: *first,
        })
    }
}

/// None if the memory of this process cannot be used. Then nothing is reported.
fn follow(look: &Look, reading: &Reading) -> Option<(Option<Stall>, Option<Timestamp>)> {
    let mut tracks = TRACKS.lock().ok()?;
    let revision = look.alerts.revision;
    let track = tracks
        .entry(look.scope)
        .or_insert_with(|| Track::new(revision));
    if track.revision != revision {
        *track = Track::new(revision);
    }
    let stall = track.observe(reading, look.alerts, look.now);
    Some((stall, track.moved_at))
}

/// The way to help that a notice names. An approval that is due is the way on
/// by itself.
fn proposal(
    kind: Kind,
    state: &HostedState,
    finding: Option<&Investigation>,
) -> Option<RecoveryProposal> {
    let asks =
        finding.is_some_and(|finding| finding.causes().contains(&(AlertCause::Approval, true)));
    match kind {
        Kind::Reconnects => Some(RecoveryAction::ReconnectViewer.proposal()),
        Kind::NoProgress if asks => None,
        Kind::NoProgress if *state == HostedState::Running => {
            Some(RecoveryAction::InterruptTurn.proposal())
        }
        Kind::NoProgress => finding.and_then(Investigation::recovery),
        Kind::TurnFailed => None,
    }
}

/// Compare a new reading with the reported standstill. It shows movement and
/// not whether the owner did something.
fn verified(
    action: RecoveryAction,
    incident: &Incident,
    reading: Option<&Reading>,
    moved_at: Option<Timestamp>,
) -> RecoveryVerification {
    use RecoveryVerification::{NotRecovered, Recovered, Unverified};
    let Some(reading) = reading else {
        return Unverified;
    };
    if action == RecoveryAction::ReconnectViewer {
        return match reading.live {
            Some(Live { attached: true, .. }) => Recovered,
            Some(_) => NotRecovered,
            None => Unverified,
        };
    }
    if !reading.works() || moved_at.is_some_and(|at| at > incident.at) {
        Recovered
    } else if reading.written.is_none() {
        // The marker also changes when the transcript cannot be read.
        Unverified
    } else if reading.marker != incident.marker {
        Recovered
    } else {
        NotRecovered
    }
}

/// The same texts as in the terminal view of an inspection.
fn recovery_text(language: UiLanguage, action: RecoveryAction) -> &'static str {
    match action {
        RecoveryAction::ReconnectViewer => tr_for(
            language,
            "personal.recovery_reconnect",
            "Suggestion: open the session again. Nothing is stopped.",
        ),
        RecoveryAction::InterruptTurn => tr_for(
            language,
            "personal.recovery_interrupt",
            "Suggestion: open the session and stop the current turn. The turn does not continue afterwards. You can go on writing in the session.",
        ),
        RecoveryAction::CancelJob => tr_for(
            language,
            "personal.recovery_cancel",
            "Suggestion: stop the job in the list of jobs. You see a preview first. A stopped job cannot continue.",
        ),
    }
}

fn cause_text(language: UiLanguage, cause: AlertCause) -> &'static str {
    match cause {
        AlertCause::Approval => tr_for(
            language,
            "personal.alert_cause_approval",
            "The session is waiting for your approval.",
        ),
        AlertCause::Work => tr_for(
            language,
            "personal.alert_cause_work",
            "The session is waiting for other work.",
        ),
        AlertCause::Connection => tr_for(
            language,
            "personal.alert_cause_connection",
            "The connection was interrupted.",
        ),
        AlertCause::Display => tr_for(
            language,
            "personal.alert_cause_display",
            "The phone does not show new data.",
        ),
        AlertCause::Unreachable => tr_for(
            language,
            "personal.alert_cause_unreachable",
            "A device cannot be reached.",
        ),
    }
}

/// First what is known, then the cause with its certainty, then a way to help.
/// It names no session, title or device.
fn message(
    language: UiLanguage,
    kind: Kind,
    minutes: i64,
    finding: Option<&Investigation>,
    proposal: Option<RecoveryProposal>,
) -> String {
    let mut lines = vec![match kind {
        Kind::NoProgress => tr_args_for(
            language,
            "personal.alert_no_progress",
            "The session I may watch has shown no new step for {minutes} minutes. A single long step can look the same.",
            &[("minutes", &minutes.to_string())],
        ),
        Kind::TurnFailed => tr_for(
            language,
            "personal.alert_turn_failed",
            "The last turn of the session I may watch has failed.",
        )
        .into(),
        Kind::Reconnects => tr_args_for(
            language,
            "personal.alert_reconnects",
            "The connection to the session I may watch was lost and restored at least {count} times within 10 minutes.",
            &[("count", &RECONNECTS.to_string())],
        ),
    }];
    let causes = finding.map(Investigation::causes);
    match causes.as_deref() {
        None => lines.push(
            tr_for(
                language,
                "personal.alert_unchecked",
                "I could not check it further, so the cause is not known.",
            )
            .into(),
        ),
        Some([]) => {
            lines.push(
                tr_for(
                    language,
                    "personal.alert_unknown",
                    "The cause is not known.",
                )
                .into(),
            );
        }
        Some(causes) => lines.extend(causes.iter().map(|(cause, confirmed)| {
            let (key, english) = if *confirmed {
                ("personal.alert_confirmed", "The check confirmed: {cause}")
            } else {
                ("personal.alert_guess", "This is only a guess: {cause}")
            };
            let cause = cause_text(language, *cause);
            tr_args_for(language, key, english, &[("cause", cause)])
        })),
    }
    if let Some(proposal) = proposal {
        lines.push(recovery_text(language, proposal.action).into());
        lines.push(
            tr_for(
                language,
                "personal.recovery_confirm",
                "I do not do this myself. Only you decide.",
            )
            .into(),
        );
    }
    lines.join("\n")
}

/// Everything one pass learned under the authority of the owner.
struct Look {
    scope: ContentDigest,
    alerts: Alerts,
    grant: UiaDiagnosticGrant,
    incidents: Vec<Incident>,
    /// None is unknown.
    reading: Option<Reading>,
    now: Timestamp,
}

impl Look {
    /// Whether the owner has changed neither the alerts nor the permission.
    fn stands(&self, state: &State, now: Timestamp) -> bool {
        state.alerts == Some(self.alerts) && state.allows(&self.grant, now)
    }

    /// Mark an incident that was only reserved when the permission ended. A
    /// pause ends nothing. The flag states whether there is something to save.
    fn lapse(&self, state: &mut State, key: ContentDigest, now: Timestamp) -> bool {
        if self.stands(state, now) {
            return false;
        }
        let row = state
            .incidents
            .iter_mut()
            .find(|row| row.key == key && row.state == IncidentState::Reserved);
        let Some(row) = row else {
            return false;
        };
        row.state = IncidentState::Withdrawn;
        true
    }
}

/// The owner's switches for work that nobody asked for in a turn. A pause or
/// an unreadable policy means no look, no investigation and no notice.
fn may_watch(owner: &Owner<'_>) -> Result<bool> {
    let policy = personal_uia_policy::current(owner.catalog, owner.record);
    Ok(!policy.paused()
        && policy.runs(AssistantBackgroundMode::Observe)
        && !owner.catalog.work_intake(owner.record)?.paused)
}

/// Take a step that can wait for another short change of the same files.
async fn patiently<R>(mut step: impl FnMut() -> Result<R>) -> Result<R> {
    for _ in 0..20 {
        match step() {
            Err(HostError::Busy(_)) => tokio::time::sleep(Duration::from_millis(100)).await,
            result => return result,
        }
    }
    step()
}

/// Change one stored incident and nothing else. The caller holds the owner.
fn revise(owner: &Owner<'_>, key: ContentDigest, change: impl FnOnce(&mut Incident)) -> Result<()> {
    let held = Held::open_soon(owner.dir)?;
    let mut state = read(owner.dir, owner.scope)?;
    let Some(incident) = state.incidents.iter_mut().find(|row| row.key == key) else {
        return Ok(());
    };
    change(incident);
    held.save(&state, &|| true)
}

struct Pass<'a> {
    home: &'a Path,
    target: &'a Target,
    mount: Mount<'a>,
    host: &'a SessionHost,
}

impl Pass<'_> {
    fn look(&self) -> Result<Option<Look>> {
        authorized_owner(self.home, self.target, Some(self.mount), |owner| {
            if !may_watch(owner)? {
                return Ok(None);
            }
            let now = Timestamp::now();
            let state = read(owner.dir, owner.scope)?;
            let (Some(alerts), Some(grant)) = (state.alerts, state.granted(now)) else {
                return Ok(None);
            };
            // An approved recording is never used up from here.
            let grant = UiaDiagnosticGrant {
                capture: None,
                ..grant.clone()
            };
            let Some(session) = &grant.session else {
                return Ok(None);
            };
            // This also keeps an earlier incident from becoming a notice.
            if !ordinary(self.home, session) {
                return Ok(None);
            }
            if grant.instance != owner.record.instance.instance_id {
                return Err(HostError::Revoked);
            }
            let reading = self.reading(owner, session)?;
            Ok(Some(Look {
                scope: owner.scope,
                alerts,
                grant,
                incidents: state.incidents,
                reading,
                now,
            }))
        })
    }

    fn reading(&self, owner: &Owner<'_>, session: &SessionId) -> Result<Option<Reading>> {
        let Some(row) = hosted(self.target, owner.record, session) else {
            return Ok(None);
        };
        let live = self
            .host
            .endpoint_session_sample(self.target.member(), session, true)
            .map(|sample| Live {
                position: sample.live_position,
                attached: sample.attached,
                failed: sample.progress == Some(DiagnosticStage::TurnFailed),
                asks: matches!(sample.detail.approval.value(), Some(Some(_))),
            });
        let written = written(self.home, self.target, session);
        Reading::new(row.state, row.updated_at, written, live).map(Some)
    }

    /// Store the incident before anything is sent. The flag states whether the
    /// budget covers its investigation. None is a known standstill or a limit.
    fn reserve(
        &self,
        look: &Look,
        reading: &Reading,
        stall: Stall,
    ) -> Result<Option<(Incident, bool)>> {
        let key = digest(&(
            "harw.uia.diagnosis.alert.v1",
            look.scope,
            stall.kind,
            reading.marker,
        ))?;
        if !admits(&look.incidents, look.alerts, key, look.now) {
            return Ok(None);
        }
        with_owner(
            self.home,
            self.target,
            Some(self.mount),
            |owner, session| {
                if owner.enrollment(session)? != look.grant.binding {
                    return Err(HostError::Revoked);
                }
                if !may_watch(owner)? {
                    return Ok(None);
                }
                let held = Held::open_soon(owner.dir)?;
                let mut state = read(owner.dir, owner.scope)?;
                let now = Timestamp::now();
                if !look.stands(&state, now) {
                    return Err(HostError::Revoked);
                }
                if !admits(&state.incidents, look.alerts, key, now) {
                    return Ok(None);
                }
                let incident = Incident {
                    key,
                    revision: look.alerts.revision,
                    kind: stall.kind,
                    at: now,
                    since: stall.since,
                    marker: reading.marker,
                    state: IncidentState::Reserved,
                    recovery: None,
                };
                if state.incidents.len() >= MAX_INCIDENTS {
                    state.incidents.remove(0);
                }
                state.incidents.push(incident);
                held.save(&state, &|| {
                    look.grant.current(Timestamp::now())
                        && owner.require_live(owner.grant.expires_at).is_ok()
                })?;
                Ok(Some((incident, state.affords(&look.grant, now))))
            },
        )
    }

    async fn settle(&self, key: ContentDigest, state: IncidentState) -> Result<()> {
        patiently(|| {
            authorized_owner(self.home, self.target, Some(self.mount), |owner| {
                revise(owner, key, |incident| incident.state = state)
            })
        })
        .await
    }

    /// Close a reserved incident whose permission ended meanwhile. During a
    /// pause it stays reserved for a later pass.
    async fn lapse(&self, look: &Look, key: ContentDigest) -> Result<()> {
        patiently(|| {
            authorized_owner(self.home, self.target, Some(self.mount), |owner| {
                let held = Held::open_soon(owner.dir)?;
                let mut state = read(owner.dir, owner.scope)?;
                if look.lapse(&mut state, key, Timestamp::now()) {
                    held.save(&state, &|| true)?;
                }
                Ok(())
            })
        })
        .await
    }

    /// As [`Self::publish`], also when the permission ends right before it.
    async fn enter(
        &self,
        look: &Look,
        incident: &Incident,
        text: &str,
        proposal: Option<RecoveryProposal>,
    ) -> Result<()> {
        match patiently(|| self.publish(look, incident, text, proposal)).await {
            Err(HostError::Revoked) => self.lapse(look, incident.key).await,
            result => result,
        }
    }

    /// Enter the one notice of a reserved incident. The inbox refuses the same
    /// id with another text, so an entry that is already there counts. A
    /// withdrawal comes before this or waits for it.
    fn publish(
        &self,
        look: &Look,
        incident: &Incident,
        text: &str,
        proposal: Option<RecoveryProposal>,
    ) -> Result<()> {
        let id = incident.id()?;
        with_owner(
            self.home,
            self.target,
            Some(self.mount),
            |owner, session| {
                if owner.enrollment(session)? != look.grant.binding {
                    return Err(HostError::Revoked);
                }
                if !may_watch(owner)? {
                    return Ok(());
                }
                let held = Held::open_soon(owner.dir)?;
                let mut state = read(owner.dir, owner.scope)?;
                if !look.stands(&state, Timestamp::now()) {
                    return Err(HostError::Revoked);
                }
                let Some(row) = state
                    .incidents
                    .iter_mut()
                    .find(|row| row.key == incident.key && row.state == IncidentState::Reserved)
                else {
                    return Ok(());
                };
                if !notices::reported(owner.dir, &owner.record.instance, &id)? {
                    let retry_until = incident
                        .at
                        .checked_add(NOTICE_RETRY)
                        .map_err(|_| unavailable())?;
                    notices::enqueue(
                        &Writer {
                            dir: owner.dir,
                            record: owner.record,
                            member: owner.target.member(),
                            grant_revision: owner.grant.revision,
                            due: None,
                            created_at: incident.at,
                            retry_until,
                        },
                        AssistantNoticeKind::Watch,
                        &id,
                        // The source of a watch would open one that does not exist.
                        None,
                        text,
                        None,
                    )?;
                }
                row.state = IncidentState::Reported;
                row.recovery = proposal.map(|proposal| RecoveryReceipt {
                    proposal,
                    verification: RecoveryVerification::Unverified,
                    checked_at: Timestamp::now(),
                });
                held.save(&state, &|| true)
            },
        )
    }

    /// Finish what the newest incident still needs, without a second
    /// investigation and without a second notice.
    async fn resume(
        &self,
        look: &Look,
        language: UiLanguage,
        moved_at: Option<Timestamp>,
    ) -> Result<()> {
        let Some(incident) = look
            .incidents
            .last()
            .filter(|row| row.revision == look.alerts.revision)
        else {
            return Ok(());
        };
        match (incident.state, incident.recovery) {
            // The process ended in between, or the notice could not be entered.
            (IncidentState::Reserved, _) if look.now.duration_since(incident.at) < NOTICE_RETRY => {
                let text = message(language, incident.kind, incident.minutes(), None, None);
                self.enter(look, incident, &text, None).await
            }
            (IncidentState::Reported, Some(receipt))
                if receipt.verification != RecoveryVerification::Recovered =>
            {
                let action = receipt.proposal.action;
                let verification = verified(action, incident, look.reading.as_ref(), moved_at);
                if verification == receipt.verification {
                    return Ok(());
                }
                authorized_owner(self.home, self.target, Some(self.mount), |owner| {
                    revise(owner, incident.key, |row| {
                        row.recovery = Some(RecoveryReceipt {
                            verification,
                            checked_at: look.now,
                            ..receipt
                        });
                    })
                })
            }
            _ => Ok(()),
        }
    }

    /// Look into one new standstill and report it once.
    async fn report(
        &self,
        look: &Look,
        language: UiLanguage,
        reading: &Reading,
        stall: Stall,
    ) -> Result<()> {
        let Some((incident, affords)) = self.reserve(look, reading, stall)? else {
            return Ok(());
        };
        let mut finding = None;
        if affords {
            let request = InvestigationRequest {
                symptom: stall.kind.symptom(),
                capture: false,
            };
            let outcome = run_investigation(self.home, self.target, &look.grant, request).await;
            match outcome {
                Ok(receipt) if receipt.state != InvestigationState::Withdrawn => {
                    finding = receipt.investigation;
                }
                Ok(_) | Err(HostError::Revoked) => {
                    return self.settle(incident.key, IncidentState::Withdrawn).await;
                }
                // The facts still hold. It is not tried again.
                Err(_) => {}
            }
        }
        // The owner can have paused, replaced or ended it meanwhile. A new
        // permission can mean another session, so its reading says nothing.
        let later = patiently(|| self.look()).await?;
        let Some(later) =
            later.filter(|later| later.alerts == look.alerts && later.grant == look.grant)
        else {
            return self.lapse(look, incident.key).await;
        };
        let current = later.reading.as_ref();
        if stall.kind == Kind::NoProgress
            && (current.is_some_and(|current| current.passed(reading))
                || finding.as_ref().is_some_and(Investigation::progresses))
        {
            return self.settle(incident.key, IncidentState::MovedOn).await;
        }
        let finding = finding.as_ref();
        let state = current.map_or(&reading.state, |current| &current.state);
        let proposal = proposal(stall.kind, state, finding);
        let text = message(language, stall.kind, incident.minutes(), finding, proposal);
        self.enter(look, &incident, &text, proposal).await
    }
}

/// One pass over the allowed session. No lock is held while anything is sent.
pub(in crate::personal_uia_workbench) async fn watch(
    home: &Path,
    target: &Target,
    mount: Mount<'_>,
    host: &SessionHost,
) -> Result<()> {
    let pass = Pass {
        home,
        target,
        mount,
        host,
    };
    let Some(look) = pass.look()? else {
        return Ok(());
    };
    let (stall, moved_at) = match &look.reading {
        Some(reading) => match follow(&look, reading) {
            Some(seen) => seen,
            None => return Ok(()),
        },
        None => (None, None),
    };
    let language = crate::onboarding::setup_language(home).unwrap_or(UiLanguage::English);
    pass.resume(&look, language, moved_at).await?;
    match (&look.reading, stall) {
        (Some(reading), Some(stall)) => pass.report(&look, language, reading, stall).await,
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use harw_protocol::endpoint::EndpointKind;

    use super::{
        super::tests::{TestResult, at, directory, grant, state},
        *,
    };
    use crate::{
        diagnose::Failure,
        personal_uia_workbench::diagnosis::report::{Failed, SourceReport, Step},
    };

    const START: i64 = 1_000_000;
    const MINUTE: i64 = 60;

    fn scope() -> ContentDigest {
        ContentDigest::of(b"scope")
    }

    fn alerts() -> Alerts {
        Alerts {
            revision: NonZeroU64::MIN,
            after_minutes: 10,
            max_per_day: 3,
            cooldown_minutes: 60,
        }
    }

    fn incident(name: &[u8], second: i64) -> TestResult<Incident> {
        Ok(Incident {
            key: ContentDigest::of(name),
            revision: NonZeroU64::MIN,
            kind: Kind::NoProgress,
            at: at(second)?,
            since: at(second - 12 * MINUTE)?,
            marker: ContentDigest::of(b"marker"),
            state: IncidentState::Reported,
            recovery: None,
        })
    }

    fn armed_state() -> TestResult<State> {
        Ok(State {
            alerts: Some(alerts()),
            incidents: vec![incident(b"one", START)?],
            ..state(scope())?
        })
    }

    fn live(position: u32, attached: bool) -> Option<Live> {
        Some(Live {
            position,
            attached,
            failed: false,
            asks: false,
        })
    }

    /// The transcript was written at `second`, the state was stored at the start.
    fn reading(state: HostedState, second: Option<i64>, live: Option<Live>) -> TestResult<Reading> {
        let written = match second {
            Some(second) => Some((at(second)?, 100)),
            None => None,
        };
        Ok(Reading::new(state, at(START)?, written, live)?)
    }

    #[test]
    fn alerts_are_off_and_an_older_file_stays_as_it_is() -> TestResult {
        let (_root, dir) = directory()?;
        assert_eq!(armed(&dir, at(START)?)?, None);
        let plain = state(scope())?;
        let old = serde_json::to_string(&plain)?;
        assert!(!old.contains("alerts") && !old.contains("incidents"));
        let loaded: State = serde_json::from_str(&old)?;
        assert!(loaded.valid() && loaded.alerts.is_none());
        assert_eq!(serde_json::to_string(&loaded)?, old);
        Held::open(&dir)?.save(&plain, &|| true)?;
        assert_eq!(armed(&dir, at(START)?)?, None);

        let mut on = armed_state()?;
        Held::open(&dir)?.save(&on, &|| true)?;
        assert_eq!(read(&dir, scope())?, on);
        assert_eq!(armed(&dir, at(START)?)?, Some(grant()?.binding.device));
        // They have no end of their own, only the one of the permission.
        assert!(armed(&dir, at(100_000_000_000)?)?.is_some());
        if let Some(grant) = &mut on.grant {
            grant.expires = Some(at(START)?);
        }
        Held::open(&dir)?.save(&on, &|| true)?;
        assert_eq!(armed(&dir, at(START)?)?, None);
        Ok(())
    }

    #[test]
    fn every_end_of_the_permission_ends_the_alerts_and_keeps_what_was_reported() -> TestResult {
        let (_root, dir) = directory()?;
        let reported = armed_state()?.incidents;
        let check = |dir: &File| -> TestResult {
            let left = read(dir, scope())?;
            assert!(left.alerts.is_none() && left.incidents == reported);
            Ok(())
        };
        Held::open(&dir)?.save(&armed_state()?, &|| true)?;
        let preview = withdraw(&dir, scope(), None)?;
        assert_eq!(preview["alerts_end"], true);
        withdraw(&dir, scope(), preview["confirmation"].as_str())?;
        check(&dir)?;

        Held::open(&dir)?.save(&armed_state()?, &|| true)?;
        retire(&dir)?;
        check(&dir)?;

        let mut replaced = armed_state()?;
        let next = replaced.next()?;
        let mut grant = grant()?;
        grant.revision = next;
        replaced.set_grant(next, Some(grant));
        assert!(replaced.valid());
        Held::open(&dir)?.save(&replaced, &|| true)?;
        check(&dir)?;

        // Switching them off keeps the permission itself.
        Held::open(&dir)?.save(&armed_state()?, &|| true)?;
        assert!(end(&dir, scope(), Some("wrong")).is_err());
        let preview = end(&dir, scope(), None)?;
        end(&dir, scope(), preview["confirmation"].as_str())?;
        check(&dir)?;
        assert!(read(&dir, scope())?.grant.is_some());
        assert_eq!(end(&dir, scope(), None)?["state"], "not_allowed");
        Ok(())
    }

    #[test]
    fn an_incident_left_reserved_ends_with_the_permission_and_not_with_a_pause() -> TestResult {
        let mut state = armed_state()?;
        state.incidents[0].state = IncidentState::Reserved;
        let key = state.incidents[0].key;
        let now = at(START)?;
        let look = Look {
            scope: scope(),
            alerts: alerts(),
            grant: UiaDiagnosticGrant {
                capture: None,
                ..grant()?
            },
            incidents: state.incidents.clone(),
            reading: None,
            now,
        };
        // Nothing of the permission changed, as during a pause.
        let before = state.clone();
        assert!(!look.lapse(&mut state, key, now));
        assert_eq!(state, before);

        let mut off = state.clone();
        off.alerts = None;
        assert!(!look.lapse(&mut off, ContentDigest::of(b"other"), now));
        assert!(look.lapse(&mut off, key, now));
        assert_eq!(off.incidents[0].state, IncidentState::Withdrawn);
        assert!(!look.lapse(&mut off, key, now));

        let next = state.next()?;
        state.set_grant(next, None);
        assert!(look.lapse(&mut state, key, now));
        assert_eq!(state.incidents[0].state, IncidentState::Withdrawn);

        // What was already reported stays reported.
        let mut reported = armed_state()?;
        reported.alerts = None;
        assert!(!look.lapse(&mut reported, key, now));
        assert_eq!(reported.incidents[0].state, IncidentState::Reported);
        Ok(())
    }

    #[test]
    fn alerts_need_one_session_of_the_same_permission() -> TestResult {
        assert!(armed_state()?.valid());
        let mut general = armed_state()?;
        if let Some(grant) = &mut general.grant {
            grant.session = None;
            grant.operations = vec![Operation::Status];
            assert!(grant.valid());
        }
        assert!(!general.valid());
        let mut other = armed_state()?;
        other.alerts = Some(Alerts {
            revision: NonZeroU64::new(2).ok_or("revision")?,
            ..alerts()
        });
        assert!(!other.valid());
        let mut wide = armed_state()?;
        wide.alerts = Some(Alerts {
            max_per_day: MAX_PER_DAY + 1,
            ..alerts()
        });
        assert!(!wide.valid());
        let mut twice = armed_state()?;
        twice.incidents.push(incident(b"one", START)?);
        assert!(!twice.valid());
        Ok(())
    }

    #[test]
    fn the_same_standstill_and_the_limits_block_an_alert() -> TestResult {
        let key = ContentDigest::of(b"new");
        let hour = 60 * MINUTE;
        let rows = [incident(b"one", START)?];
        let later = at(START + hour)?;
        assert!(admits(&rows, alerts(), key, later));
        assert!(!admits(&rows, alerts(), rows[0].key, later));
        assert!(!admits(&rows, alerts(), key, at(START + hour - 1)?));
        // The clock was set back.
        assert!(!admits(&rows, alerts(), key, at(START - hour)?));
        let full = [
            incident(b"one", START)?,
            incident(b"two", START + hour)?,
            incident(b"three", START + 2 * hour)?,
        ];
        assert!(!admits(&full, alerts(), key, at(START + 24 * hour - 1)?));
        assert!(admits(&full, alerts(), key, at(START + 24 * hour)?));
        Ok(())
    }

    #[test]
    fn two_passes_must_see_the_same_standstill() -> TestResult {
        let mut track = Track::new(NonZeroU64::MIN);
        let still = reading(HostedState::Running, Some(START), None)?;
        let early = at(START + 9 * MINUTE)?;
        assert_eq!(track.observe(&still, alerts(), early), None);
        assert_eq!(track.observe(&still, alerts(), early), None);
        let late = at(START + 10 * MINUTE)?;
        assert_eq!(track.observe(&still, alerts(), late), None);
        let stall = track.observe(&still, alerts(), late).ok_or("stall")?;
        assert_eq!((stall.kind, stall.since), (Kind::NoProgress, at(START)?));

        // A later write is another position and starts over.
        let moved = reading(HostedState::Running, Some(START + 5), None)?;
        assert_ne!(moved.marker, still.marker);
        let later = at(START + 11 * MINUTE)?;
        assert_eq!(track.observe(&moved, alerts(), later), None);
        assert!(track.observe(&moved, alerts(), later).is_some());
        assert_eq!(track.observe(&moved, alerts(), at(START - 5)?), None);
        for state in [
            HostedState::Idle,
            HostedState::WaitingForApproval,
            HostedState::WaitingForChild,
            HostedState::Closed,
        ] {
            let mut track = Track::new(NonZeroU64::MIN);
            let reading = reading(state, Some(START), None)?;
            for _ in 0..3 {
                assert_eq!(track.observe(&reading, alerts(), later), None);
            }
        }
        Ok(())
    }

    #[test]
    fn a_long_turn_that_works_and_an_unseen_one_are_no_standstill() -> TestResult {
        let late = START + 60 * MINUTE;
        let mut track = Track::new(NonZeroU64::MIN);
        for step in 0..5 {
            let reading = reading(HostedState::Running, Some(START), live(step, true))?;
            let now = at(late + i64::from(step) * 20)?;
            assert_eq!(track.observe(&reading, alerts(), now), None);
        }
        // Neither the transcript nor the process shows anything.
        let mut blind = Track::new(NonZeroU64::MIN);
        let unknown = reading(HostedState::Running, None, None)?;
        for _ in 0..3 {
            assert_eq!(blind.observe(&unknown, alerts(), at(late)?), None);
        }
        assert_eq!(blind.candidate, None);

        // A busy session keeps what was seen and adds nothing.
        let mut track = Track::new(NonZeroU64::MIN);
        let seen = reading(HostedState::Running, Some(START), live(7, true))?;
        let busy = reading(HostedState::Running, Some(START), None)?;
        assert_eq!(track.observe(&seen, alerts(), at(late)?), None);
        for _ in 0..3 {
            assert_eq!(track.observe(&busy, alerts(), at(late)?), None);
        }
        assert!(track.observe(&seen, alerts(), at(late)?).is_some());

        let mut asks = reading(HostedState::Running, Some(START), live(7, true))?;
        if let Some(live) = &mut asks.live {
            live.asks = true;
        }
        assert_eq!(track.observe(&asks, alerts(), at(late)?), None);
        Ok(())
    }

    #[test]
    fn a_failed_turn_and_repeated_reconnections_are_told_apart() -> TestResult {
        let mut failed = reading(HostedState::Idle, Some(START), live(1, true))?;
        if let Some(live) = &mut failed.live {
            live.failed = true;
        }
        let mut track = Track::new(NonZeroU64::MIN);
        assert_eq!(track.observe(&failed, alerts(), at(START)?), None);
        let stall = track
            .observe(&failed, alerts(), at(START)?)
            .ok_or("failed turn")?;
        assert_eq!((stall.kind, stall.since), (Kind::TurnFailed, at(START)?));

        let mut track = Track::new(NonZeroU64::MIN);
        let mut found = None;
        for step in 0..8 {
            let reading = reading(HostedState::Idle, Some(START), live(1, step % 2 == 1))?;
            found = track.observe(&reading, alerts(), at(START + step * 20)?);
            assert_eq!(found.is_some(), step >= 6, "{step}");
        }
        let stall = found.ok_or("reconnections")?;
        assert_eq!(
            (stall.kind, stall.since),
            (Kind::Reconnects, at(START + 20)?)
        );
        Ok(())
    }

    #[test]
    fn a_later_reading_shows_movement_and_unknown_stays_unverified() -> TestResult {
        use RecoveryVerification::{NotRecovered, Recovered, Unverified};
        let before = reading(HostedState::Running, Some(START), live(1, false))?;
        let mut incident = incident(b"one", START + 10 * MINUTE)?;
        incident.marker = before.marker;
        let stop =
            |reading, moved| verified(RecoveryAction::InterruptTurn, &incident, reading, moved);
        assert_eq!(stop(Some(&before), None), NotRecovered);
        assert_eq!(stop(Some(&before), Some(at(START)?)), NotRecovered);
        assert_eq!(
            stop(Some(&before), Some(at(START + 11 * MINUTE)?)),
            Recovered
        );
        assert_eq!(stop(None, None), Unverified);
        let unread = reading(HostedState::Running, None, None)?;
        assert_eq!(stop(Some(&unread), None), Unverified);
        assert!(!unread.passed(&before) && !before.passed(&before));
        let written = reading(HostedState::Running, Some(START + 5), None)?;
        assert_eq!(stop(Some(&written), None), Recovered);
        assert!(written.passed(&before));
        let idle = reading(HostedState::Idle, None, None)?;
        assert_eq!(stop(Some(&idle), None), Recovered);

        let open = |reading| {
            verified(
                RecoveryAction::ReconnectViewer,
                &incident,
                Some(reading),
                None,
            )
        };
        assert_eq!(open(&before), NotRecovered);
        assert_eq!(open(&unread), Unverified);
        let attached = reading(HostedState::Running, Some(START), live(1, true))?;
        assert_eq!(open(&attached), Recovered);
        Ok(())
    }

    #[test]
    fn a_notice_names_facts_first_and_says_what_is_a_guess() {
        let away = Investigation::new(
            Symptom::NoAnswer,
            vec![SourceReport::new(0, EndpointKind::Android)],
            vec![Failed {
                source: 0,
                step: Step::Connect,
                failure: Failure::Offline,
            }],
            Vec::new(),
        );
        let stop = proposal(Kind::NoProgress, &HostedState::Running, Some(&away));
        assert_eq!(stop, Some(RecoveryAction::InterruptTurn.proposal()));
        let text = message(UiLanguage::English, Kind::NoProgress, 12, Some(&away), stop);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines.len(), 4, "{text}");
        assert!(lines[0].contains("12 minutes"));
        assert!(lines[1].starts_with("This is only a guess: "));
        assert!(lines[2].contains("stop the current turn"));
        assert!(!text.contains("private") && !text.contains('{'));

        let unknown = Investigation::new(Symptom::Other, Vec::new(), Vec::new(), Vec::new());
        let failed = proposal(Kind::TurnFailed, &HostedState::Idle, Some(&unknown));
        assert_eq!(failed, None);
        let known = message(
            UiLanguage::English,
            Kind::TurnFailed,
            0,
            Some(&unknown),
            None,
        );
        let unchecked = message(UiLanguage::English, Kind::TurnFailed, 0, None, None);
        assert_eq!(known.lines().count(), 2);
        assert_ne!(known, unchecked);
        assert!(!known.contains("guess") && !unchecked.contains("guess"));
    }

    #[test]
    fn what_is_shown_of_an_incident_names_no_position() -> TestResult {
        let mut row = incident(b"one", START)?;
        assert_eq!(row.minutes(), 12);
        row.recovery = Some(RecoveryReceipt {
            proposal: RecoveryAction::InterruptTurn.proposal(),
            verification: RecoveryVerification::Unverified,
            checked_at: at(START)?,
        });
        assert!(row.valid());
        let shown = row.shown();
        assert_eq!(shown["operation_receipt"], "kept_by_the_operation");
        assert_eq!(shown["recovery"]["verification"], "unverified");
        for hidden in [row.key, row.marker] {
            assert!(!shown.to_string().contains(&hidden.to_string()));
        }
        if let Some(receipt) = &mut row.recovery {
            receipt.proposal.reversible = true;
        }
        assert!(!row.valid());
        Ok(())
    }
}
