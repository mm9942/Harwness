//! The CLI never accepts raw routing information from an operator. A handle
//! identifies a single entry in a newly authenticated, pinned directory.

pub(crate) mod review;

use std::{io::Write, os::unix::fs::MetadataExt, path::Path, sync::Arc, time::Duration};

use harw_config::UiLanguage;
use harw_fsutil::{OpenMode, open_nofollow};
use harw_protocol::endpoint::{
    CapturePurpose, CaptureState, CorrelationId, DiagnosticDomain, DiagnosticOperation as Op,
    DiagnosticResult as Reply, DiagnosticStage, DiagnosticViewer, EndpointDescriptor as Endpoint,
    EndpointDescriptorV2 as Detail, EndpointFeature, EndpointKind, EndpointPresence,
    INVITATION_SECS, MAX_STANDING_ROWS, Observed, StandingRow,
};
use harw_tui::{
    endpoint::{inspect_lines, observed_time, presence_label, stage_text},
    i18n::{tr_args_for, tr_for},
};
use harw_types::SessionId;
use harwness_sdk::{
    Comparison, EndpointVisit, Finding, RecoveryAction, RemoteCallErrorKind as Call,
    RemoteConnectErrorKind as Connect, RolloverFailure, SdkError, SourceState, SourceView,
    merge_sources, propose_recovery,
};
use serde_json::json;
use tokio::time::{Instant, sleep, sleep_until};

use super::{
    Action, CaptureOptions, DISABLED, budget_text, confirm, console, invitation, no_capture,
    no_subscribe, purpose_text, random_id, rights_text, terms_text,
};
use crate::{
    attach_cmd::hosted::{PinnedSource, discovery},
    output::Printer,
};

const LOST: &str = "Der Endpunkt ist nicht erreichbar. Erneut auflisten und Freigabe prüfen.";
const CHANGED: &str = "Die Diagnosefreigabe fehlt oder hat sich geändert. Bitte erneut auflisten.";
const UNSUPPORTED: &str =
    "Der Host unterstützt diesen Diagnosezugang nicht oder die Antwort ist ungültig.";
const INVALID: &str = "Diese Aktion ist für die Freigabe oder Restdauer ungültig.";
const NO_CHAT: &str =
    "Das Handy hat gerade keinen Chat zur Diagnose freigegeben, oder die App ist nicht geöffnet.";
const SESSION_NEEDED: &str = "Für einen Server ist --session mit der Sitzungs-ID nötig.";
/// A phone renews the lease of a standing grant with every poll. An action
/// for the whole lease would be refused if the last poll is seconds ago.
const LEASE_SLACK_SECS: u16 = 20;
/// The listed time has run on when a request arrives over the onion route.
const BUNDLE_SLACK_SECS: u16 = 5;

fn message(error: SdkError) -> String {
    match error {
        SdkError::RemoteConnect(e) | SdkError::Rollover(RolloverFailure::Connect(e)) => {
            match e.kind() {
                Connect::UnsupportedRoute | Connect::Protocol => UNSUPPORTED,
                Connect::Unavailable | Connect::Timeout | Connect::Cancelled => LOST,
                _ => DISABLED,
            }
        }
        SdkError::RemoteCall(Call::Transport) | SdkError::Rollover(RolloverFailure::Probe) => LOST,
        SdkError::RemoteCall(Call::Busy) => {
            "Der Endpunkt ist ausgelastet. Bitte später erneut versuchen."
        }
        SdkError::RemoteCall(Call::Protocol) | SdkError::Rollover(RolloverFailure::Unsupported) => {
            UNSUPPORTED
        }
        SdkError::InvalidInput { .. } => INVALID,
        _ => CHANGED,
    }
    .into()
}

fn handle(binding: &str, viewer: &DiagnosticViewer, endpoint: &Endpoint) -> Result<String, String> {
    let identity = serde_json::to_vec(&(
        "harw.diagnostics.v1",
        binding,
        viewer,
        &endpoint.target,
        endpoint.kind,
        endpoint.domain,
        endpoint.allow_capture,
    ))
    .map_err(|_| DISABLED)?;
    Ok(blake3::hash(&identity).to_hex()[..32].to_owned())
}

/// Names a standing grant itself. Its target is left out, because it changes
/// whenever the phone reconnects.
fn standing_handle(
    binding: &str,
    viewer: &DiagnosticViewer,
    grant: &StandingRow,
) -> Result<String, String> {
    let identity = serde_json::to_vec(&(
        "harw.diagnostics.standing.v1",
        binding,
        viewer,
        grant.id,
        &grant.node,
        &grant.device,
        grant.domain,
        grant.terms.rights.capture,
    ))
    .map_err(|_| DISABLED)?;
    Ok(blake3::hash(&identity).to_hex()[..32].to_owned())
}

/// Only the exact target proves that a row belongs to a standing grant.
fn held(grant: &StandingRow, endpoint: &Endpoint) -> bool {
    grant.target.as_ref() == Some(&endpoint.target)
        && endpoint.kind == EndpointKind::Android
        && endpoint.domain == grant.domain
        && endpoint.allow_capture == grant.terms.rights.capture
}

/// Whether a handle once named this grant. The rights of a status row are
/// empty, so the previously offered capture right is not known any more.
fn refers(binding: &str, viewer: &DiagnosticViewer, endpoint: &Endpoint, key: &str) -> bool {
    [false, true].into_iter().any(|allow_capture| {
        let offered = Endpoint {
            allow_capture,
            ..endpoint.clone()
        };
        handle(binding, viewer, &offered).is_ok_and(|id| id == key)
    })
}

struct Row {
    /// Missing for a status only. Such a row accepts no action.
    handle: Option<String>,
    endpoint: Endpoint,
    /// Missing if the host does not report it.
    detail: Option<Detail>,
    /// The standing grant behind this row, if there is one.
    standing: Option<StandingRow>,
}

impl Row {
    /// The duration for one action. The lease of a standing grant is renewed
    /// anyway, so a longer wish is cut. A timed grant refuses it as before.
    fn fitting(&self, wanted: u16) -> u16 {
        if self.standing.is_none() {
            return wanted;
        }
        let lease = self.endpoint.remaining_secs;
        wanted.min(lease.saturating_sub(LEASE_SLACK_SECS).max(1))
    }
}

/// A standing grant whose phone cannot be read now.
struct Waiting {
    handle: String,
    grant: StandingRow,
    /// The last observation of this phone, never a promise.
    seen: Option<Detail>,
}

/// Everything this viewer may see at one time.
struct Listing {
    rows: Vec<Row>,
    waiting: Vec<Waiting>,
    truncated: bool,
    /// The host has named all standing grants. Only then may a missing one be
    /// interpreted.
    standing_known: bool,
}

impl Listing {
    fn holds(&self, id: u64) -> bool {
        self.rows
            .iter()
            .filter_map(|row| row.standing.as_ref())
            .chain(self.waiting.iter().map(|waiting| &waiting.grant))
            .any(|grant| grant.id == id)
    }
}

/// Assign the directory to the standing grants. `None` for the grants means
/// that the host does not offer any.
fn merge(
    binding: &str,
    viewer: &DiagnosticViewer,
    grants: Option<Vec<StandingRow>>,
    found: Vec<(Endpoint, Option<Detail>)>,
    truncated: bool,
) -> Result<Listing, String> {
    // A full answer may lack further grants.
    let standing_known = grants
        .as_ref()
        .is_some_and(|grants| grants.len() < MAX_STANDING_ROWS);
    let mut open = grants
        .unwrap_or_default()
        .into_iter()
        .map(|grant| {
            let waiting = Waiting {
                handle: standing_handle(binding, viewer, &grant)?,
                grant,
                seen: None,
            };
            Ok((waiting, false))
        })
        .collect::<Result<Vec<_>, String>>()?;
    let mut rows = Vec::new();
    for (endpoint, detail) in found {
        let status = detail
            .as_ref()
            .filter(|detail| detail.presence != EndpointPresence::Reachable);
        let (handle, standing) = if let Some(status) = status {
            // An unreachable phone is shown with its grant, not once more.
            let mut known = false;
            for (waiting, _) in &mut open {
                if waiting.grant.node != endpoint.target.node
                    || status.device.as_ref() != Some(&waiting.grant.device)
                {
                    continue;
                }
                known = true;
                if waiting
                    .seen
                    .as_ref()
                    .is_none_or(|seen| seen.observed_at < status.observed_at)
                {
                    waiting.seen = Some(status.clone());
                }
            }
            if known {
                continue;
            }
            (None, None)
        } else if let Some((waiting, connected)) = open
            .iter_mut()
            .find(|(waiting, _)| held(&waiting.grant, &endpoint))
        {
            *connected = true;
            (Some(waiting.handle.clone()), Some(waiting.grant.clone()))
        } else {
            (Some(handle(binding, viewer, &endpoint)?), None)
        };
        rows.push(Row {
            handle,
            endpoint,
            detail,
            standing,
        });
    }
    let waiting = open
        .into_iter()
        .filter_map(|(waiting, connected)| (!connected).then_some(waiting))
        .collect();
    Ok(Listing {
        rows,
        waiting,
        truncated,
        standing_known,
    })
}

fn asleep_text(language: UiLanguage) -> &'static str {
    tr_for(
        language,
        "personal.standing_asleep",
        "The phone does not answer. The app is probably asleep. The standing grant still applies. Open the app there and try again.",
    )
}

/// Why a standing grant cannot be used now.
fn waiting_text(language: UiLanguage, waiting: &Waiting) -> &'static str {
    let seen = waiting.seen.as_ref().map(|detail| detail.presence);
    match (seen, waiting.grant.target.is_some()) {
        (Some(EndpointPresence::Offline), _) => tr_for(
            language,
            "personal.standing_offline",
            "The phone is offline. The standing grant still applies. Open the app there and try again.",
        ),
        (Some(EndpointPresence::Suspended | EndpointPresence::Unknown), _) => asleep_text(language),
        (Some(EndpointPresence::Starting | EndpointPresence::Reachable), _) | (None, true) => {
            tr_for(
                language,
                "personal.standing_starting",
                "The phone is just connecting. Try again in a few seconds.",
            )
        }
        (None, false) => tr_for(
            language,
            "personal.standing_absent",
            "The phone is not connected. It is offline or the app is asleep. The standing grant still applies. Open the app there and try again.",
        ),
    }
}

fn waiting_reason(language: UiLanguage, waiting: &Waiting) -> String {
    let reason = waiting_text(language, waiting);
    waiting.seen.as_ref().map_or_else(
        || reason.into(),
        |detail| format!("{reason}\n{}", observed(language, detail)),
    )
}

/// Why the operation on `key` failed, as far as a new directory shows it.
/// `prior` is the row which this same visit has used, `changed` tells that the
/// host did not know the grant any more.
fn explanation(
    language: UiLanguage,
    binding: &str,
    viewer: &DiagnosticViewer,
    key: &str,
    prior: Option<&Row>,
    changed: bool,
    listing: &Listing,
) -> Option<String> {
    if let Some(waiting) = listing.waiting.iter().find(|row| row.handle == key) {
        return Some(waiting_reason(language, waiting));
    }
    if let Some(row) = listing
        .rows
        .iter()
        .find(|row| row.standing.is_some() && row.handle.as_deref() == Some(key))
    {
        // A silent phone stays listed until its heartbeat lapses.
        let silent = prior.is_some_and(|prior| prior.endpoint.target == row.endpoint.target);
        return Some(if silent {
            asleep_text(language).into()
        } else {
            tr_for(
                language,
                "personal.standing_reconnected",
                "The phone has reconnected. The interrupted action was not repeated. Run the command again.",
            )
            .into()
        });
    }
    // The host forgets the list only when it restarts, which ends the visit.
    if listing.standing_known
        && prior
            .and_then(|prior| prior.standing.as_ref())
            .is_some_and(|grant| !listing.holds(grant.id))
    {
        return Some(
            tr_for(
                language,
                "personal.standing_ended",
                "The standing grant has ended. It was withdrawn, or the device no longer has access.",
            )
            .into(),
        );
    }
    if let Some(detail) = listing
        .rows
        .iter()
        .filter(|row| row.handle.is_none())
        .find(|row| refers(binding, viewer, &row.endpoint, key))
        .and_then(|row| row.detail.as_ref())
    {
        return Some(observed(language, detail));
    }
    (changed && prior.is_none() && listing.standing_known).then(|| {
        tr_for(
            language,
            "personal.standing_missing",
            "There is no grant with this ID. A standing grant keeps its ID. If it is missing, it was withdrawn or the phone has not connected since the server was restarted.",
        )
        .into()
    })
}

/// What a capture is for and what it may record at most.
#[derive(Clone, Copy)]
pub(super) struct Limits {
    purpose: CapturePurpose,
    max_events: u16,
    max_bytes: u32,
}

impl Limits {
    pub(super) fn text(self, language: UiLanguage) -> String {
        format!(
            "{} {} · {}",
            tr_for(language, "personal.endpoint_purpose", "Purpose"),
            purpose_text(language, Some(self.purpose)),
            budget_text(language, self.max_events, self.max_bytes)
        )
    }
}

/// An older host or endpoint accepts a capture without limits only.
pub(super) fn start(id: u64, duration_secs: u16, limits: Option<Limits>) -> Op {
    match limits {
        Some(limits) => Op::StartCaptureV2 {
            id,
            purpose: limits.purpose,
            duration_secs,
            max_events: limits.max_events,
            max_bytes: limits.max_bytes,
        },
        None => Op::StartCapture { id, duration_secs },
    }
}

/// Everything about the session, or the short state from an older host.
pub(super) fn inspect(detail: Option<&Detail>, session: SessionId) -> Op {
    if detail.is_some_and(|detail| detail.protocol >= 2) {
        Op::InspectV2 { session }
    } else {
        Op::Inspect { session }
    }
}

/// Whether a current diagnostic grant of this device covers each session, in
/// the order given. `None` means unknown.
pub(crate) async fn session_coverage(
    home: &Path,
    alias: &str,
    sessions: &[SessionId],
) -> Vec<Option<bool>> {
    if sessions.is_empty() {
        return Vec::new();
    }
    let unknown = || vec![None; sessions.len()];
    let Ok(client) = Client::connect(home, alias).await else {
        return unknown();
    };
    let Ok(directory) = client.directory().await else {
        return unknown();
    };
    let mut marks = vec![Some(false); sessions.len()];
    // The directory does not name sessions, so each one is asked for. The
    // content of an answer is discarded.
    for (_, endpoint) in directory
        .iter()
        .filter(|(_, endpoint)| endpoint.kind == EndpointKind::Server)
    {
        let mut matched = false;
        for (mark, session) in marks.iter_mut().zip(sessions) {
            let operation = Op::Inspect {
                session: session.clone(),
            };
            match client.query(endpoint, operation).await {
                // One server grant covers exactly one session.
                Ok(Reply::Inspection { .. }) => {
                    *mark = Some(true);
                    matched = true;
                    break;
                }
                // Refused: an uncovered session is rejected before the rate limit.
                Err(error) if error == CHANGED => {}
                _ if *mark != Some(true) => *mark = None,
                _ => {}
            }
        }
        // The session of this grant could not be identified.
        if !matched {
            for mark in marks.iter_mut().filter(|mark| **mark != Some(true)) {
                *mark = None;
            }
        }
    }
    marks
}

/// One of two compared sources.
struct Compared<'a> {
    key: &'a str,
    row: &'a Row,
    detail: &'a Detail,
    view: SourceView,
}

/// The row behind a handle, if it can take part in a comparison.
fn comparable<'a>(
    language: UiLanguage,
    listing: &'a Listing,
    key: &str,
    kind: EndpointKind,
) -> Result<(&'a Row, &'a Detail), String> {
    if let Some(waiting) = listing.waiting.iter().find(|row| row.handle == key) {
        return Err(waiting_reason(language, waiting));
    }
    let row = listing
        .rows
        .iter()
        .find(|row| row.handle.as_deref() == Some(key))
        .ok_or(CHANGED)?;
    let server = kind == EndpointKind::Server;
    let fits = row.endpoint.kind == kind
        && row.endpoint.allow_capture
        && (server || row.endpoint.domain == DiagnosticDomain::Ui);
    match &row.detail {
        Some(detail) if fits => Ok((row, detail)),
        _ if server => Err(tr_for(
            language,
            "personal.compare_needs_server",
            "The value for --server must name a server entry that allows recordings.",
        )
        .into()),
        _ => Err(tr_for(
            language,
            "personal.compare_needs_phone",
            "The value for --phone must name a phone that shares its display and allows recordings. Choose both on the phone when you share it.",
        )
        .into()),
    }
}

pub(super) struct Client {
    source: Arc<PinnedSource>,
    binding: String,
    visit: EndpointVisit,
    pub(super) language: UiLanguage,
}

impl Client {
    async fn connect(home: &Path, alias: &str) -> Result<Self, String> {
        let (source, binding) = discovery::web_source(home, alias).await?;
        let client = discovery::client(&source).await.map_err(|_| LOST)?;
        let visit = client.open_endpoint_diagnostics().await.map_err(message)?;
        discovery::verify(&source).await?;
        Ok(Self {
            source,
            binding,
            visit,
            language: crate::onboarding::setup_language(home).unwrap_or_default(),
        })
    }

    /// The stated session, or the one chat which the phone shares.
    async fn session(
        &self,
        row: &Row,
        session: Option<String>,
    ) -> Result<Option<SessionId>, String> {
        let shared = row.detail.as_ref().filter(|detail| {
            detail.kind == EndpointKind::Android
                && detail.features.contains(&EndpointFeature::Inspect)
        });
        if let Some(session) = session {
            if row.endpoint.kind != EndpointKind::Server && shared.is_none() {
                return Err(INVALID.into());
            }
            return SessionId::try_from_str(session)
                .map(Some)
                .map_err(|_| DISABLED.into());
        }
        match shared {
            Some(detail) => self.visit.shared_session(detail).await.map_err(message),
            None => Ok(None),
        }
    }

    /// The standing grants this viewer holds. `None` means that the host does
    /// not offer any.
    async fn standing(&self) -> Result<Option<Vec<StandingRow>>, String> {
        discovery::verify(&self.source).await?;
        let grants = match self.visit.standing_grants().await {
            Ok(grants) => Some(grants),
            Err(SdkError::RemoteCall(Call::NotFound)) => None,
            Err(error) => return Err(message(error)),
        };
        discovery::verify(&self.source).await?;
        Ok(grants)
    }

    /// The directory with verified details and all standing grants.
    async fn rows(&self) -> Result<Listing, String> {
        let grants = self.standing().await?;
        let listing = self.visit.listing().await.map_err(message)?;
        discovery::verify(&self.source).await?;
        let viewer = self.visit.viewer().ok_or(DISABLED)?;
        merge(
            &self.binding,
            viewer,
            grants,
            listing.rows,
            listing.truncated,
        )
    }

    /// After a lost or missing grant, look once whether the host still knows
    /// its status. The failed operation itself is never repeated.
    async fn explain(&self, key: &str, prior: Option<&Row>, error: String) -> String {
        if error != CHANGED && error != LOST {
            return error;
        }
        let Ok(listing) = self.rows().await else {
            return error;
        };
        let Some(viewer) = self.visit.viewer() else {
            return error;
        };
        explanation(
            self.language,
            &self.binding,
            viewer,
            key,
            prior,
            error == CHANGED,
            &listing,
        )
        .unwrap_or(error)
    }

    /// End a standing grant from this device. Never repeated automatically.
    async fn withdraw(&self, id: u64, printer: Printer) -> Result<(), String> {
        if self.standing().await?.is_none() {
            return Err(tr_for(
                self.language,
                "personal.standing_unsupported",
                "This server does not offer standing grants.",
            )
            .into());
        }
        let number = id.to_string();
        let say = |key, english| tr_args_for(self.language, key, english, &[("id", &number)]);
        let unclear = || {
            say(
                "personal.standing_unclear",
                "It is unclear whether standing grant {id} has ended. Repeat the command.",
            )
        };
        let confirmed = match self.visit.withdraw_standing(id).await {
            Ok(confirmed) => confirmed,
            Err(SdkError::RemoteCall(Call::NotFound)) => {
                return Err(say(
                    "personal.standing_unknown_id",
                    "The server does not know standing grant {id}. It has already ended, or the phone has not connected since the server was restarted.",
                ));
            }
            Err(SdkError::RemoteCall(
                Call::Transport | Call::Protocol | Call::AuthorityRevoked,
            )) => return Err(unclear()),
            Err(error) => return Err(message(error)),
        };
        discovery::verify(&self.source)
            .await
            .map_err(|_| unclear())?;
        let text = if confirmed {
            say(
                "personal.standing_withdrawn",
                "Standing grant {id} has ended. The phone has confirmed this.",
            )
        } else {
            say(
                "personal.standing_unconfirmed",
                "Access through standing grant {id} has ended here. The phone has not stored this yet. Repeat the command while the phone is connected.",
            )
        };
        printer.value(
            &text,
            json!({"grant":id, "ended":true, "confirmed":confirmed}),
        )
    }

    /// The exact rights as the host states them. An older host reports none.
    async fn rights(&self, row: &Row) -> Result<Option<Reply>, String> {
        let Some(detail) = &row.detail else {
            return Ok(None);
        };
        discovery::verify(&self.source).await?;
        let rights = self.visit.capabilities(detail).await.map_err(message)?;
        discovery::verify(&self.source).await?;
        Ok(Some(rights))
    }

    /// The limits for a capture, never above those of the grant. `None` means
    /// that this host or endpoint cannot state any.
    async fn limits(&self, row: &Row, options: CaptureOptions) -> Result<Option<Limits>, String> {
        // Without this, a missing right would look like a changed grant.
        if row
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.rights.capture)
        {
            return Err(no_capture(self.language).into());
        }
        if row.detail.as_ref().is_none_or(|detail| detail.protocol < 2) {
            return if options.stated() {
                Err(UNSUPPORTED.into())
            } else {
                Ok(None)
            };
        }
        let terms = match self.rights(row).await? {
            Some(Reply::Capabilities { terms, .. }) if terms.rights.capture => terms,
            Some(Reply::Busy) => return Err(text(&Reply::Busy, self.language)),
            _ => return Err(CHANGED.into()),
        };
        Ok(Some(Limits {
            purpose: options.purpose.map_or(CapturePurpose::Other, Into::into),
            max_events: options
                .max_events
                .map_or(terms.max_events, |wanted| wanted.min(terms.max_events)),
            max_bytes: options
                .max_bytes
                .map_or(terms.max_bytes, |wanted| wanted.min(terms.max_bytes)),
        }))
    }

    async fn status(&self, key: &str, row: &Row, printer: Printer) -> Result<(), String> {
        let status = self.query(&row.endpoint, Op::Status).await?;
        // The status is complete and verified. Losing the additional read
        // must not discard it, so the reason goes to its own stream.
        let rights = match self.rights(row).await {
            Ok(rights) => rights,
            Err(error) => {
                let reason = self.explain(key, Some(row), error).await;
                eprintln!(
                    "{}: {reason}",
                    tr_for(self.language, "personal.endpoint_rights", "Rights")
                );
                None
            }
        };
        let mut lines = text(&status, self.language);
        if let Some(rights) = &rights {
            lines.push('\n');
            lines.push_str(&text(rights, self.language));
        }
        let mut value = serde_json::to_value(&status).map_err(|_| DISABLED)?;
        value["capabilities"] = json!(rights);
        printer.value(&lines, value)
    }

    /// The names are those of `rows`, so both accept the same handle.
    async fn directory(&self) -> Result<Vec<(String, Endpoint)>, String> {
        let grants = self.standing().await?.unwrap_or_default();
        let rows = self.visit.directory().await.map_err(message)?;
        discovery::verify(&self.source).await?;
        let viewer = self.visit.viewer().ok_or(DISABLED)?;
        rows.into_iter()
            .map(|endpoint| {
                let name = match grants.iter().find(|grant| held(grant, &endpoint)) {
                    Some(grant) => standing_handle(&self.binding, viewer, grant)?,
                    None => handle(&self.binding, viewer, &endpoint)?,
                };
                Ok((name, endpoint))
            })
            .collect()
    }

    pub(super) async fn query(&self, endpoint: &Endpoint, operation: Op) -> Result<Reply, String> {
        self.ask(endpoint, None, operation).await
    }

    /// Like `query`. A capture with limits and a full inspection need the
    /// verified details.
    pub(super) async fn ask(
        &self,
        endpoint: &Endpoint,
        detail: Option<&Detail>,
        operation: Op,
    ) -> Result<Reply, String> {
        let detailed = matches!(operation, Op::StartCaptureV2 { .. } | Op::InspectV2 { .. });
        discovery::verify(&self.source).await?;
        let response = match detail.filter(|_| detailed) {
            Some(detail) => self.visit.query_v2(detail, operation).await,
            None => self.visit.query(endpoint, operation).await,
        }
        .map_err(message)?;
        discovery::verify(&self.source).await?;
        Ok(response)
    }

    async fn invite(&self, prior: &[Row], printer: Printer) -> Result<(), String> {
        let code = invitation()?;
        discovery::verify(&self.source).await?;
        self.visit.invite(code).await.map_err(message)?;
        discovery::verify(&self.source).await?;
        println!("Auf Android die Diagnose öffnen, {code} eingeben und das Gerät prüfen.");
        println!("Der Code gilt höchstens zwei Minuten. Strg+C bricht ab.");
        let deadline = Instant::now() + Duration::from_secs(INVITATION_SECS);
        loop {
            let listing = tokio::select! {
                _ = tokio::signal::ctrl_c() => return Ok(()),
                _ = sleep_until(deadline) => return Err("Die Einladung ist abgelaufen.".into()),
                rows = async {
                    sleep(Duration::from_secs(2)).await;
                    self.rows().await
                } => rows?,
            };
            // A phone which reconnects under its standing grant has not
            // accepted this invitation.
            if listing.rows.iter().any(|row| {
                row.endpoint.kind == EndpointKind::Android
                    && row.handle.is_some()
                    && row.standing.is_none()
                    && !listing
                        .waiting
                        .iter()
                        .any(|waiting| waiting.grant.node == row.endpoint.target.node)
                    && !prior
                        .iter()
                        .any(|old| old.endpoint.target == row.endpoint.target)
            }) {
                return list(&listing, self.language, printer);
            }
        }
    }

    async fn follow(
        &self,
        row: &Row,
        from: u64,
        duration_secs: u16,
        printer: Printer,
    ) -> Result<(), String> {
        if row
            .detail
            .as_ref()
            .is_some_and(|detail| !detail.rights.subscribe)
        {
            return Err(no_subscribe(self.language).into());
        }
        let endpoint = &row.endpoint;
        let id = random_id()?;
        let deadline = Instant::now() + Duration::from_secs(u64::from(duration_secs));
        let result = async {
            let mut page = self
                .query(
                    endpoint,
                    Op::Subscribe {
                        id,
                        after: from,
                        duration_secs,
                    },
                )
                .await?;
            loop {
                show(&page, self.language, printer)?;
                let Reply::Events { cursor, .. } = page else {
                    return Ok(());
                };
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => return Ok(()),
                    _ = sleep_until(deadline) => return Ok(()),
                    _ = sleep(Duration::from_secs(1)) => {},
                }
                page = self.query(endpoint, Op::Next { id, after: cursor }).await?;
            }
        }
        .await;
        // This unsubscribe acts on the subscription only. Closing the visit
        // retires outstanding leases even if the acknowledgement is lost.
        let _ = self.query(endpoint, Op::Unsubscribe { id }).await;
        result
    }

    async fn trace(
        &self,
        key: &str,
        row: &Row,
        duration_secs: u16,
        options: CaptureOptions,
        printer: Printer,
    ) -> Result<(), String> {
        let endpoint = &row.endpoint;
        let limits = self.limits(row, options).await?;
        let id = random_id()?;
        let operation = start(id, duration_secs, limits);
        let allowed = match &row.detail {
            Some(detail) => detail.allows(&operation),
            None => endpoint.allows(&operation),
        };
        if !allowed {
            return Err(CHANGED.into());
        }
        let scope = limits.map_or_else(String::new, |limits| {
            format!("\n{}", limits.text(self.language))
        });
        confirm(&format!(
            "Endpunkt {key} · {} · {:?} · {:?}{scope}\nFortschrittsereignisse für höchstens {duration_secs} Sekunden erfassen?",
            endpoint.target.node.as_str().escape_default(),
            endpoint.kind,
            endpoint.domain,
        ))?;
        println!(
            "Erfassung {id}. Bei unklarer Antwort mit „capture-status --device {key} --capture {id}“ prüfen."
        );
        let mut reply = match self.ask(endpoint, row.detail.as_ref(), operation).await {
            Ok(reply) => reply,
            Err(error) => {
                // A failed call is not a negative acknowledgement. Never
                // repeat a write, even if its status is also unavailable.
                self.query(endpoint, Op::CaptureStatus { id })
                    .await
                    .map_err(|_| error)?
            }
        };
        println!("Strg+C beendet diese Erfassung.");
        loop {
            show(&reply, self.language, printer)?;
            let Reply::Capture {
                remaining_secs,
                state: CaptureState::Active,
                ..
            } = reply
            else {
                return Ok(());
            };
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    let stopped = self.query(endpoint, Op::StopCapture { id }).await?;
                    return show(&stopped, self.language, printer);
                }
                _ = sleep(Duration::from_secs(u64::from(remaining_secs.min(3)))) => {}
            }
            reply = self.query(endpoint, Op::CaptureStatus { id }).await?;
        }
    }

    /// Record on a phone and a server at the same time and say where the chat
    /// stands still. One failed source leaves its values unknown.
    async fn compare(
        &self,
        listing: &Listing,
        phone_key: &str,
        server_key: &str,
        wanted: u16,
        purpose: CapturePurpose,
        printer: Printer,
    ) -> Result<(), String> {
        let language = self.language;
        if !self.visit.correlates() {
            return Err(tr_for(
                language,
                "personal.compare_unsupported",
                "This server cannot compare a phone and a server yet.",
            )
            .into());
        }
        let (phone, phone_detail) =
            comparable(language, listing, phone_key, EndpointKind::Android)?;
        let (server, server_detail) =
            comparable(language, listing, server_key, EndpointKind::Server)?;
        let seconds = phone.fitting(wanted).min(server.fitting(wanted));
        let name = |row: &Row| {
            row.endpoint
                .target
                .node
                .as_str()
                .escape_default()
                .to_string()
        };
        confirm(&tr_args_for(
            language,
            "personal.compare_confirm",
            "Compare phone {phone} and server {server}\nRecord on both for at most {seconds} seconds? Only steps and times are recorded, no content.",
            &[
                ("phone", &name(phone)),
                ("server", &name(server)),
                ("seconds", &seconds.to_string()),
            ],
        ))?;
        let id = CorrelationId::new(random_id()?).ok_or(DISABLED)?;
        let origin = std::time::Instant::now();
        let deadline = Instant::now() + Duration::from_secs(u64::from(seconds));
        let mut sources = [
            Compared {
                key: server_key,
                row: server,
                detail: server_detail,
                view: SourceView::new(EndpointKind::Server, id),
            },
            Compared {
                key: phone_key,
                row: phone,
                detail: phone_detail,
                view: SourceView::new(EndpointKind::Android, id),
            },
        ];
        let mut failures = Vec::new();
        for source in &mut sources {
            if let Err(error) = self.start_compared(source, purpose, seconds).await {
                failures.push(self.failure(source, error).await);
            }
        }
        let running = |source: &Compared<'_>| source.view.state() == SourceState::Reading;
        let ended = |source: &Compared<'_>| matches!(source.view.state(), SourceState::Ended(_));
        let started = sources
            .iter()
            .any(|source| running(source) || ended(source));
        if started {
            for failure in &failures {
                eprintln!("{failure}");
            }
        }
        let mut shown = None;
        // Kept over all rounds, so a request which is under way ends first.
        let interrupt = tokio::signal::ctrl_c();
        tokio::pin!(interrupt);
        while sources.iter().any(running) && !sources.iter().any(ended) {
            for source in sources.iter_mut().filter(|source| running(source)) {
                if let Err(error) = self.read_compared(source, origin).await {
                    eprintln!("{}", self.failure(source, error).await);
                }
            }
            let finding = merge_sources(&sources[0].view, &sources[1].view).finding;
            if shown != Some(finding) {
                eprintln!("{}", finding_text(language, finding));
                shown = Some(finding);
            }
            if Instant::now() >= deadline {
                break;
            }
            tokio::select! {
                _ = &mut interrupt => break,
                _ = sleep_until(deadline) => break,
                _ = sleep(Duration::from_secs(2)) => {}
            }
        }
        let merged = merge_sources(&sources[0].view, &sources[1].view);
        // Also after a start whose answer was lost. Closing the visit ends the
        // captures even if these requests fail.
        for source in &sources {
            if source.view.state() != SourceState::Waiting {
                let stop = Op::StopCapture { id: id.get() };
                let _ = self.query(&source.row.endpoint, stop).await;
            }
        }
        if !started {
            return Err(failures.join("\n"));
        }
        let views = [&sources[1].view, &sources[0].view];
        printer.value(
            &comparison_text(language, &merged, views),
            comparison_value(&merged, views),
        )
    }

    /// Show one frozen bundle completely and save exactly that after a
    /// confirmation. Neither request is ever repeated.
    async fn bundle(
        &self,
        key: &str,
        row: &Row,
        output: &Path,
        captures: Vec<u64>,
        wanted: u16,
        printer: Printer,
    ) -> Result<(), String> {
        let language = self.language;
        let detail = row
            .detail
            .as_ref()
            .filter(|detail| detail.protocol >= 2)
            .ok_or(UNSUPPORTED)?;
        if !detail.rights.export {
            return Err(tr_for(
                language,
                "personal.bundle_not_allowed",
                "This grant does not allow saving a diagnosis file. The other side must allow the export.",
            )
            .into());
        }
        if output.symlink_metadata().is_ok() {
            return Err(bundle_exists(language));
        }
        let seconds = wanted.min(detail.remaining_secs.saturating_sub(BUNDLE_SLACK_SECS));
        if seconds == 0 {
            return Err(INVALID.into());
        }
        discovery::verify(&self.source).await?;
        let chosen = !captures.is_empty();
        let preview = self.visit.preview_bundle(detail, captures, seconds).await;
        let (digest, reviewed) = match preview {
            Ok(preview) => preview,
            // The source does not say whether the grant or a capture is unknown.
            Err(SdkError::RemoteCall(Call::NotFound)) if chosen => {
                let error = self.explain(key, Some(row), CHANGED.into()).await;
                return Err(if error == CHANGED {
                    tr_for(
                        language,
                        "personal.bundle_capture_unknown",
                        "The source does not know one of the captures given with --capture, or the grant has changed. Check the IDs, or leave out --capture to include all readable events.",
                    )
                    .into()
                } else {
                    error
                });
            }
            Err(error) => return Err(message(error)),
        };
        discovery::verify(&self.source).await?;
        let document = reviewed.document().ok_or(UNSUPPORTED)?;
        println!(
            "{}",
            tr_args_for(
                language,
                "personal.bundle_source",
                "Source (not in the file): {node} · Issuer {issuer}",
                &[
                    (
                        "node",
                        &detail.target.node.as_str().escape_default().to_string(),
                    ),
                    (
                        "issuer",
                        &detail.issuer.as_str().escape_default().to_string(),
                    ),
                ],
            )
        );
        let manifest = &reviewed.manifest;
        if manifest.dropped > 0 || manifest.omitted > 0 {
            println!(
                "{}",
                tr_args_for(
                    language,
                    "personal.bundle_missing",
                    "Events are missing: {dropped} were no longer available at the source, {omitted} were left out because of the size limit.",
                    &[
                        ("dropped", &manifest.dropped.to_string()),
                        ("omitted", &manifest.omitted.to_string()),
                    ],
                )
            );
        }
        print!("{document}");
        let bytes = document.len().to_string();
        confirm(&tr_args_for(
            language,
            "personal.bundle_confirm",
            "This is the complete content of the file ({bytes} bytes). It can be saved for {seconds} seconds after it was read. Save exactly this content?",
            &[("bytes", &bytes), ("seconds", &seconds.to_string())],
        ))?;
        let expired = || {
            tr_for(
                language,
                "personal.bundle_expired",
                "The shown content is no longer available. Nothing was saved. Run the command again.",
            )
            .to_owned()
        };
        discovery::verify(&self.source).await?;
        let exported = match self.visit.export_bundle(detail, digest).await {
            Ok(bundle) => bundle,
            Err(SdkError::RemoteCall(Call::NotFound)) => return Err(expired()),
            Err(error) => return Err(message(error)),
        };
        discovery::verify(&self.source).await?;
        if exported.document().as_ref() != Some(&document) {
            return Err(expired());
        }
        save_new(output, &document).map_err(|error| {
            if error.kind() == std::io::ErrorKind::AlreadyExists {
                bundle_exists(language)
            } else {
                tr_for(
                    language,
                    "personal.bundle_failed",
                    "The file could not be saved.",
                )
                .into()
            }
        })?;
        let name = digest.to_string();
        printer.value(
            &tr_args_for(
                language,
                "personal.bundle_saved",
                "Diagnosis file saved ({bytes} bytes). Checksum {digest}",
                &[("bytes", &bytes), ("digest", &name)],
            ),
            json!({"saved":true, "bytes":document.len(), "digest":name}),
        )
    }

    async fn start_compared(
        &self,
        source: &mut Compared<'_>,
        purpose: CapturePurpose,
        seconds: u16,
    ) -> Result<(), String> {
        discovery::verify(&self.source).await?;
        self.visit
            .start_correlated(source.detail, &mut source.view, purpose, seconds)
            .await
            .map_err(message)?;
        discovery::verify(&self.source)
            .await
            .inspect_err(|_| source.view.lose())
    }

    async fn read_compared(
        &self,
        source: &mut Compared<'_>,
        origin: std::time::Instant,
    ) -> Result<(), String> {
        let read = async {
            discovery::verify(&self.source).await?;
            self.visit
                .read_correlated(source.detail, &mut source.view, origin)
                .await
                .map_err(message)?;
            discovery::verify(&self.source).await
        }
        .await;
        if read.is_err() {
            source.view.lose();
        }
        read
    }

    /// Which source failed and why.
    async fn failure(&self, source: &Compared<'_>, error: String) -> String {
        let reason = self.explain(source.key, Some(source.row), error).await;
        let name = source_text(self.language, source.view.kind());
        format!("{name}: {reason}")
    }
}

fn bundle_exists(language: UiLanguage) -> String {
    tr_for(
        language,
        "personal.bundle_exists",
        "The output path already exists. Nothing was overwritten. Choose another path.",
    )
    .into()
}

/// Only a new, private file. After a failed write nothing but this file is
/// removed.
fn save_new(path: &Path, text: &str) -> std::io::Result<()> {
    let mut file = open_nofollow(path, OpenMode::write_create_new(0o600))?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all());
    if written.is_err()
        && let (Ok(own), Ok(found)) = (file.metadata(), path.symlink_metadata())
        && (own.dev(), own.ino()) == (found.dev(), found.ino())
    {
        let _ = std::fs::remove_file(path);
    }
    written
}

fn source_text(language: UiLanguage, kind: EndpointKind) -> &'static str {
    match kind {
        EndpointKind::Android => tr_for(language, "personal.compare_phone", "Phone"),
        EndpointKind::Server => tr_for(language, "personal.compare_server", "Server"),
    }
}

fn finding_text(language: UiLanguage, finding: Finding) -> &'static str {
    match finding {
        Finding::Phone => tr_for(
            language,
            "personal.compare_finding_phone",
            "Stuck on the phone. It received data but does not show it.",
        ),
        Finding::Connection => tr_for(
            language,
            "personal.compare_finding_connection",
            "Stuck on the connection. The phone's stream is interrupted, or steps of the server do not arrive.",
        ),
        Finding::Server => tr_for(
            language,
            "personal.compare_finding_server",
            "The server has reported no new step for at least 10 seconds.",
        ),
        Finding::Waiting => tr_for(
            language,
            "personal.compare_finding_waiting",
            "The server is not working on an answer. It is waiting or has finished.",
        ),
        Finding::Moving => tr_for(
            language,
            "personal.compare_finding_moving",
            "Nothing is stuck. New steps arrive and the phone shows them.",
        ),
        Finding::OtherChat => tr_for(
            language,
            "personal.compare_finding_other",
            "The phone shows another chat than the one the server shares.",
        ),
        Finding::Unknown => tr_for(
            language,
            "personal.compare_finding_unknown",
            "The measurements do not show whether or where it is stuck.",
        ),
    }
}

/// A stage with its age. Without a measurement it is only named unknown.
fn lane_text(language: UiLanguage, lane: &Observed<DiagnosticStage>) -> String {
    let Some(stage) = lane.value() else {
        return tr_for(language, "personal.presence_unknown", "Unknown").into();
    };
    let mut text = stage_text(language, *stage);
    if matches!(lane, Observed::Stale { .. }) {
        let outdated = tr_for(language, "personal.inspect_stale", "outdated");
        text.push_str(&format!(" ({outdated})"));
    }
    if let Some(age_ms) = lane.age_ms() {
        let seconds = (age_ms / 1000).to_string();
        let age = tr_args_for(
            language,
            "personal.inspect_age",
            "{seconds} s ago",
            &[("seconds", &seconds)],
        );
        text.push_str(&format!(" · {age}"));
    }
    text
}

/// The result names neither a device nor a grant, chat, turn or capture.
fn comparison_text(language: UiLanguage, merged: &Comparison, views: [&SourceView; 2]) -> String {
    let mut lines = vec![finding_text(language, merged.finding).to_owned()];
    for (label, lane) in [
        (
            tr_for(language, "personal.compare_ui", "Display"),
            &merged.ui,
        ),
        (
            tr_for(language, "personal.compare_stream", "Received on the phone"),
            &merged.stream,
        ),
        (source_text(language, EndpointKind::Server), &merged.server),
    ] {
        lines.push(format!("{label}: {}", lane_text(language, lane)));
    }
    if merged.same_chat.is_none() {
        lines.push(
            tr_for(
                language,
                "personal.compare_same_unknown",
                "It is not proven that both mean the same chat.",
            )
            .into(),
        );
    }
    for view in views {
        let source = [("source", source_text(language, view.kind()))];
        match view.state() {
            SourceState::Lost => lines.push(tr_args_for(
                language,
                "personal.compare_lost",
                "{source}: could not be read to the end.",
                &source,
            )),
            SourceState::Ended(_) => lines.push(tr_args_for(
                language,
                "personal.compare_ended",
                "{source}: the recording ended early.",
                &source,
            )),
            SourceState::Waiting | SourceState::Reading => {}
        }
        if view.gap() {
            lines.push(tr_args_for(
                language,
                "personal.compare_gap",
                "{source}: events are missing.",
                &source,
            ));
        }
    }
    let seconds = |ms: i64| format!("{:.1}", ms as f64 / 1000.0);
    for event in &merged.events {
        let mark = if event.certain { ' ' } else { '≈' };
        let from = event.earliest_ms.map_or_else(|| "?".into(), seconds);
        let round = event
            .round
            .map_or_else(String::new, |round| format!("[{round}] "));
        lines.push(format!(
            "{mark} {}  {from}–{} s  {round}{}",
            source_text(language, event.source),
            seconds(event.latest_ms),
            stage_text(language, event.stage),
        ));
    }
    if !merged.events.is_empty() {
        lines.push(
            tr_for(
                language,
                "personal.compare_order",
                "Times are ranges since the start of the comparison. ≈ means that the order against the other source is not proven. Equal numbers in brackets mean the same chat or turn.",
            )
            .into(),
        );
    }
    lines.join("\n")
}

/// What is not known is `null` or named unknown, never 0.
fn comparison_value(merged: &Comparison, views: [&SourceView; 2]) -> serde_json::Value {
    json!({
        "finding":merged.finding.name(), "same_chat":merged.same_chat,
        "lanes":{"ui":merged.ui, "stream":merged.stream, "server":merged.server},
        "sources":views.map(|view| json!({
            "kind":view.kind(), "state":view.state().name(), "gap":view.gap(),
        })),
        "events":merged.events.iter().map(|event| json!({
            "source":event.source, "stage":event.stage,
            "from_ms":event.earliest_ms, "to_ms":event.latest_ms,
            "certain":event.certain, "round":event.round, "wall_time":event.wall_time,
        })).collect::<Vec<_>>(),
    })
}

fn support_text(language: UiLanguage, protocol: u16, features: &[EndpointFeature]) -> String {
    let names: Vec<_> = features
        .iter()
        .map(|feature| format!("{feature:?}"))
        .collect();
    format!(
        "{} {protocol} ({})",
        tr_for(language, "personal.endpoint_protocol", "Protocol"),
        names.join(", ")
    )
}

/// An observation with its time. It says nothing about the present.
fn observed(language: UiLanguage, detail: &Detail) -> String {
    format!(
        "{} · {} {}",
        presence_label(language, detail.presence),
        tr_for(language, "personal.endpoint_verified", "Last verified"),
        observed_time(detail.observed_at)
    )
}

fn identity(language: UiLanguage, detail: &Detail) -> String {
    let device = detail.device.as_ref().map_or_else(
        || "—".into(),
        |device| device.as_str().escape_default().to_string(),
    );
    format!(
        "{} {device} · {} {} · {} {} · {} {} · {}",
        tr_for(language, "personal.endpoint_device", "Device"),
        tr_for(language, "personal.endpoint_tenant", "Tenant"),
        detail.tenant.as_str().escape_default(),
        tr_for(language, "personal.endpoint_issuer", "Issuer"),
        detail.issuer.as_str().escape_default(),
        tr_for(language, "personal.endpoint_owner", "Owner"),
        detail.owner.escape_default(),
        support_text(language, detail.protocol, &detail.features),
    )
}

fn standing_text(language: UiLanguage, grant: &StandingRow) -> String {
    tr_args_for(
        language,
        "personal.standing_grant",
        "Standing grant {id} since {time}",
        &[
            ("id", &grant.id.to_string()),
            ("time", &observed_time(grant.since)),
        ],
    )
}

fn standing_value(grant: &StandingRow) -> serde_json::Value {
    json!({
        "id":grant.id, "since":grant.since, "terms":grant.terms,
        "connected":grant.target.is_some(),
    })
}

/// The directory as text lines and as one flat JSON entry per grant.
fn entries(listing: &Listing, language: UiLanguage) -> (Vec<String>, Vec<serde_json::Value>) {
    let mut text = Vec::new();
    let mut json = Vec::new();
    for row in &listing.rows {
        let (endpoint, detail) = (&row.endpoint, row.detail.as_ref());
        let capture = match (&row.handle, endpoint.allow_capture) {
            (None, _) => "",
            (Some(_), true) => " · Erfassung möglich",
            (Some(_), false) => " · Erfassung gesperrt",
        };
        text.push(format!(
            "{}  {} · {:?} · {:?} · {} s{capture}",
            row.handle.as_deref().unwrap_or("—"),
            endpoint.target.node.as_str().escape_default(),
            endpoint.kind,
            endpoint.domain,
            endpoint.remaining_secs
        ));
        if let Some(detail) = detail {
            text.push(format!("    {}", observed(language, detail)));
            text.push(format!("    {}", identity(language, detail)));
            if row.handle.is_some() {
                text.push(format!("    {}", rights_text(language, detail.rights)));
            }
        }
        if let Some(grant) = &row.standing {
            text.push(format!("    {}", standing_text(language, grant)));
        }
        // A missing value means that the host does not report it.
        json.push(json!({
            "device":row.handle, "node":endpoint.target.node, "kind":endpoint.kind,
            "domain":endpoint.domain, "remaining_secs":endpoint.remaining_secs,
            "allow_capture":endpoint.allow_capture,
            "presence":detail.map(|d| d.presence), "observed_at":detail.map(|d| d.observed_at),
            "tenant":detail.map(|d| &d.tenant), "issuer":detail.map(|d| &d.issuer),
            "owner":detail.map(|d| &d.owner), "device_id":detail.and_then(|d| d.device.as_ref()),
            "protocol":detail.map(|d| d.protocol), "features":detail.map(|d| &d.features),
            "rights":detail.map(|d| d.rights),
            "standing":row.standing.as_ref().map(standing_value),
        }));
    }
    for waiting in &listing.waiting {
        let (grant, seen) = (&waiting.grant, waiting.seen.as_ref());
        text.push(format!(
            "{}  {} · {:?} · {:?}",
            waiting.handle,
            grant.node.as_str().escape_default(),
            EndpointKind::Android,
            grant.domain
        ));
        text.push(format!("    {}", standing_text(language, grant)));
        text.push(format!("    {}", waiting_text(language, waiting)));
        if let Some(seen) = seen {
            text.push(format!("    {}", observed(language, seen)));
            text.push(format!("    {}", identity(language, seen)));
        }
        text.push(format!("    {}", terms_text(language, &grant.terms, false)));
        // No right can be used now. The terms are those of the grant.
        json.push(json!({
            "device":waiting.handle, "node":grant.node, "kind":EndpointKind::Android,
            "domain":grant.domain, "remaining_secs":null, "allow_capture":false,
            "presence":seen.map(|d| d.presence), "observed_at":seen.map(|d| d.observed_at),
            "tenant":seen.map(|d| &d.tenant), "issuer":seen.map(|d| &d.issuer),
            "owner":seen.map(|d| &d.owner), "device_id":grant.device,
            "protocol":seen.map(|d| d.protocol), "features":seen.map(|d| &d.features),
            "rights":null, "standing":standing_value(grant),
        }));
    }
    (text, json)
}

fn list(listing: &Listing, language: UiLanguage, printer: Printer) -> Result<(), String> {
    let (mut text, json) = entries(listing, language);
    if text.is_empty() {
        text.push("Keine aktiven Diagnosefreigaben.".into());
    }
    if listing.truncated {
        // The JSON form is a plain list, so the notice has its own stream.
        eprintln!(
            "{}",
            tr_for(
                language,
                "personal.endpoint_truncated",
                "There are more entries than can be shown.",
            )
        );
    }
    printer.value(&text.join("\n"), serde_json::Value::Array(json))
}

/// How the owner can help. Nothing here carries it out.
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

pub(super) fn text(reply: &Reply, language: UiLanguage) -> String {
    let age =
        |age: &Option<u64>| age.map_or_else(|| "unbekannt".into(), |ms| format!("vor {ms} ms"));
    match reply {
        Reply::Status {
            last_event_age_ms,
            active_captures,
            subscriptions,
        } => format!(
            "Letztes Ereignis {} · {active_captures} Erfassungen · {subscriptions} Abonnements",
            age(last_event_age_ms)
        ),
        Reply::Events {
            cursor,
            dropped,
            gap,
            events,
            remaining_secs,
        } => {
            let mut lines: Vec<_> = events
                .iter()
                .map(|event| {
                    format!(
                        "#{}  +{} ms  {:?}",
                        event.sequence, event.elapsed_ms, event.stage
                    )
                })
                .collect();
            let gap = if *gap { "Lücke · " } else { "" };
            let remaining =
                remaining_secs.map_or_else(String::new, |s| format!(" · Abo noch {s} s"));
            lines.push(format!(
                "{gap}Cursor {cursor} · {dropped} verworfen{remaining}"
            ));
            lines.join("\n")
        }
        Reply::Correlated { page } => {
            let gap = if page.gap { "Lücke · " } else { "" };
            format!("{gap}Cursor {}", page.cursor)
        }
        Reply::Unsubscribed { id } => format!("Abonnement {id} beendet."),
        Reply::Capture {
            id,
            remaining_secs,
            state,
        } => format!("Erfassung {id} · {state:?} · {remaining_secs} s"),
        Reply::Inspection {
            session,
            state,
            last_event_age_ms,
        } => format!(
            "Sitzung {} · {state:?} · Letztes Ereignis {}",
            session.as_str().escape_default(),
            age(last_event_age_ms)
        ),
        Reply::InspectionV2 {
            last_event_age_ms,
            inspect,
        } => {
            let mut lines = inspect_lines(language, inspect, *last_event_age_ms);
            if let Some(proposal) = propose_recovery(inspect, *last_event_age_ms) {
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
        Reply::Bundle { bundle, .. } => bundle.document().unwrap_or_else(|| UNSUPPORTED.into()),
        Reply::Capabilities {
            protocol,
            features,
            terms,
            remaining_secs,
        } => format!(
            "{} · {} · {remaining_secs} s",
            terms_text(
                language,
                terms,
                features.contains(&EndpointFeature::Inspect),
            ),
            support_text(language, *protocol, features)
        ),
        Reply::Unavailable => "Die Diagnose ist nicht mehr verfügbar.".into(),
        Reply::Busy => "Der Endpunkt ist ausgelastet.".into(),
        Reply::Conflict => "Die Kennung bezeichnet bereits eine andere Aktion.".into(),
    }
}

/// A full inspection keeps the keys of the short one for existing scripts.
fn value(reply: &Reply) -> Result<serde_json::Value, String> {
    match reply {
        Reply::InspectionV2 {
            last_event_age_ms,
            inspect,
        } => Ok(json!({
            "result":"inspection", "session":inspect.session, "state":inspect.state.value(),
            "last_event_age_ms":last_event_age_ms, "inspect":inspect,
            "reason":inspect.wait_reason(*last_event_age_ms),
            "recovery":propose_recovery(inspect, *last_event_age_ms),
        })),
        _ => serde_json::to_value(reply).map_err(|_| DISABLED.into()),
    }
}

fn show(reply: &Reply, language: UiLanguage, printer: Printer) -> Result<(), String> {
    printer.value(&text(reply, language), value(reply)?)
}

pub(super) async fn run(
    home: &Path,
    alias: &str,
    action: Action,
    printer: Printer,
) -> Result<(), String> {
    let client = Client::connect(home, alias).await?;
    // By its number, because an unconfirmed withdrawal is not listed any more.
    if let Action::Withdraw { grant } = action {
        return client.withdraw(grant, printer).await;
    }
    let listing = client.rows().await?;
    if let Action::Compare {
        phone,
        server,
        seconds,
        purpose,
    } = &action
    {
        let purpose = purpose.map_or(CapturePurpose::Stalled, Into::into);
        return client
            .compare(&listing, phone, server, *seconds, purpose, printer)
            .await;
    }
    let key = match &action {
        Action::List => return list(&listing, client.language, printer),
        Action::Invite => return client.invite(&listing.rows, printer).await,
        Action::Allow { .. } | Action::Withdraw { .. } | Action::Compare { .. } => {
            return Err(DISABLED.into());
        }
        Action::Status(target)
        | Action::Logs { target, .. }
        | Action::Trace { target, .. }
        | Action::CaptureStatus { target, .. }
        | Action::Stop { target, .. }
        | Action::Session { target, .. }
        | Action::Tui { target, .. }
        | Action::Bundle { target, .. } => target.device.clone(),
    };
    let selected = listing
        .rows
        .iter()
        .find(|row| row.handle.as_ref() == Some(&key));
    let result = match selected {
        Some(row) => operate(&client, action, &key, row, printer).await,
        None => {
            if let Some(waiting) = listing.waiting.iter().find(|row| row.handle == key) {
                return Err(waiting_reason(client.language, waiting));
            }
            Err(CHANGED.into())
        }
    };
    match result {
        Err(error) => Err(client.explain(&key, selected, error).await),
        done => done,
    }
}

async fn operate(
    client: &Client,
    action: Action,
    key: &str,
    row: &Row,
    printer: Printer,
) -> Result<(), String> {
    let endpoint = &row.endpoint;
    let op = match action {
        Action::Status(_) => return client.status(key, row, printer).await,
        Action::Logs {
            after,
            follow: false,
            ..
        } => Op::Snapshot { after },
        Action::Logs {
            after,
            follow: true,
            seconds,
            ..
        } => {
            let duration =
                seconds.unwrap_or_else(|| endpoint.remaining_secs.saturating_sub(1).clamp(1, 60));
            return client
                .follow(row, after, row.fitting(duration), printer)
                .await;
        }
        Action::Trace {
            seconds, options, ..
        } => {
            return client
                .trace(key, row, row.fitting(seconds), options, printer)
                .await;
        }
        Action::Bundle {
            output,
            capture,
            seconds,
            ..
        } => {
            return client
                .bundle(key, row, &output, capture, seconds, printer)
                .await;
        }
        Action::CaptureStatus { capture, .. } => Op::CaptureStatus { id: capture },
        Action::Stop { capture, .. } => Op::StopCapture { id: capture },
        Action::Session { session, .. } => {
            let missing = if endpoint.kind == EndpointKind::Server {
                SESSION_NEEDED
            } else {
                NO_CHAT
            };
            let session = client.session(row, session).await?.ok_or(missing)?;
            inspect(row.detail.as_ref(), session)
        }
        Action::Tui {
            seconds,
            options,
            session,
            ..
        } => {
            let session = client.session(row, session).await?;
            // Without the capture right the view still reads and follows.
            let limits = if endpoint.allow_capture || options.stated() {
                client.limits(row, options).await?
            } else {
                None
            };
            let detail = row.detail.as_ref();
            let seconds = row.fitting(seconds);
            return console::run(client, key, endpoint, detail, seconds, limits, session).await;
        }
        Action::List
        | Action::Invite
        | Action::Allow { .. }
        | Action::Withdraw { .. }
        | Action::Compare { .. } => {
            return Err(DISABLED.into());
        }
    };
    let reply = client.ask(endpoint, row.detail.as_ref(), op).await?;
    show(&reply, client.language, printer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::{
        HostedState,
        endpoint::{
            BUNDLE_FORMAT, BundleManifest, CorrelatedPage, DiagnosticBundle, DiagnosticDestination,
            DiagnosticEventV2, DiagnosticRights, EndpointRef, LastProgress, SessionInspect,
            SessionOwner, StandingGrant,
        },
    };
    use harw_types::{DeviceId, NodeId};

    const ENGLISH: UiLanguage = UiLanguage::English;

    fn viewer() -> Result<DiagnosticViewer, String> {
        Ok(DiagnosticViewer {
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            device: DeviceId::try_from_str("laptop").map_err(|_| DISABLED)?,
            node: NodeId::try_from_str("laptop-node").map_err(|_| DISABLED)?,
            key_fingerprint: [1; 32],
            membership_revision: 3,
        })
    }

    /// The phone's lease after its connection number `epoch`.
    fn target(epoch: u64) -> Result<EndpointRef, String> {
        Ok(EndpointRef {
            node: NodeId::try_from_str("phone").map_err(|_| DISABLED)?,
            runtime_epoch: epoch,
            grant_revision: 1,
            route_epoch: 3,
        })
    }

    fn standing(id: u64, epoch: Option<u64>) -> Result<StandingRow, String> {
        Ok(StandingRow {
            id,
            node: NodeId::try_from_str("phone").map_err(|_| DISABLED)?,
            device: DeviceId::try_from_str("phone-device").map_err(|_| DISABLED)?,
            domain: DiagnosticDomain::Stream,
            terms: StandingGrant::terms(true, true),
            since: 5,
            target: epoch.map(target).transpose()?,
        })
    }

    fn phone(epoch: u64, presence: EndpointPresence) -> Result<Detail, String> {
        let rights = if presence == EndpointPresence::Reachable {
            StandingGrant::terms(true, true).rights
        } else {
            DiagnosticRights::default()
        };
        Ok(Detail {
            target: target(epoch)?,
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            issuer: NodeId::try_from_str("server").map_err(|_| DISABLED)?,
            owner: "owner".into(),
            device: Some(DeviceId::try_from_str("phone-device").map_err(|_| DISABLED)?),
            protocol: 2,
            features: vec![EndpointFeature::Presence],
            presence,
            observed_at: epoch,
            remaining_secs: 600,
            rights,
        })
    }

    fn merged(
        grants: Option<Vec<StandingRow>>,
        details: Vec<Detail>,
        truncated: bool,
    ) -> Result<Listing, String> {
        let found = details
            .into_iter()
            .map(|detail| (detail.to_v1(), Some(detail)))
            .collect();
        merge("source", &viewer()?, grants, found, truncated)
    }

    #[test]
    fn a_standing_handle_survives_every_reconnect() -> Result<(), String> {
        let mut other = viewer()?;
        let name = standing_handle("source", &other, &standing(7, Some(1))?)?;
        for epoch in [None, Some(2)] {
            assert_eq!(
                standing_handle("source", &other, &standing(7, epoch)?)?,
                name
            );
        }
        assert_ne!(
            standing_handle("source", &other, &standing(8, Some(1))?)?,
            name
        );
        assert_ne!(
            standing_handle("other", &other, &standing(7, Some(1))?)?,
            name
        );
        other.membership_revision += 1;
        assert_ne!(
            standing_handle("source", &other, &standing(7, Some(1))?)?,
            name
        );
        Ok(())
    }

    #[test]
    fn only_the_exact_target_joins_a_row_with_its_standing_grant() -> Result<(), String> {
        use EndpointPresence::{Offline, Reachable, Unknown};
        let grant = standing(7, Some(2))?;
        let name = standing_handle("source", &viewer()?, &grant)?;
        let row = phone(2, Reachable)?;

        // The status of an earlier connection is not listed separately.
        let listing = merged(
            Some(vec![grant.clone()]),
            vec![row.clone(), phone(1, Offline)?],
            false,
        )?;
        assert_eq!(listing.rows.len(), 1);
        assert_eq!(listing.rows[0].handle.as_ref(), Some(&name));
        assert_eq!(listing.rows[0].standing.as_ref(), Some(&grant));
        assert!(listing.waiting.is_empty() && listing.standing_known && listing.holds(7));

        // Another target or another right is a grant of its own.
        let timed = handle("source", &viewer()?, &row.to_v1())?;
        let mut narrower = grant.clone();
        narrower.terms = StandingGrant::terms(false, true);
        for other in [standing(7, Some(3))?, standing(7, None)?, narrower] {
            let listing = merged(Some(vec![other]), vec![row.clone()], false)?;
            assert_eq!(listing.rows[0].handle.as_ref(), Some(&timed));
            assert!(listing.rows[0].standing.is_none());
            assert_eq!(listing.waiting.len(), 1);
        }
        let older = merged(None, vec![row.clone()], false)?;
        assert_eq!(older.rows[0].handle.as_ref(), Some(&timed));
        assert!(!older.standing_known && older.waiting.is_empty());

        // The latest status explains the grant. Others stay in the list.
        let mut stranger = phone(1, Offline)?;
        stranger.device = Some(DeviceId::try_from_str("tablet").map_err(|_| DISABLED)?);
        let listing = merged(
            Some(vec![standing(7, None)?]),
            vec![phone(2, Unknown)?, phone(1, Offline)?, stranger],
            true,
        )?;
        assert!(listing.truncated);
        assert_eq!(listing.rows.len(), 1);
        assert!(listing.rows[0].handle.is_none());
        assert_eq!(listing.waiting[0].handle, name);
        assert_eq!(
            listing.waiting[0].seen.as_ref().map(|seen| seen.presence),
            Some(Unknown)
        );

        // A cut directory still names the grant. A full list may lack one.
        let cut = merged(Some(vec![grant]), Vec::new(), true)?;
        assert_eq!(cut.waiting.len(), 1);
        let full = (1..=MAX_STANDING_ROWS as u64)
            .map(|id| standing(id, None))
            .collect::<Result<Vec<_>, _>>()?;
        assert!(!merged(Some(full), Vec::new(), false)?.standing_known);
        Ok(())
    }

    #[test]
    fn a_waiting_grant_says_why() -> Result<(), String> {
        use EndpointPresence::{Offline, Starting, Suspended, Unknown};
        for (presence, connected, expected) in [
            (Some(Offline), None, "is offline."),
            (Some(Suspended), None, "probably asleep"),
            (Some(Unknown), Some(1), "probably asleep"),
            (Some(Starting), Some(1), "just connecting"),
            (None, Some(1), "just connecting"),
            (None, None, "not connected"),
        ] {
            let seen = presence.map(|presence| phone(1, presence)).transpose()?;
            let listing = merged(
                Some(vec![standing(7, connected)?]),
                seen.into_iter().collect(),
                false,
            )?;
            let text = waiting_text(ENGLISH, &listing.waiting[0]);
            assert!(text.contains(expected), "{presence:?}: {text}");
            let reason = waiting_reason(ENGLISH, &listing.waiting[0]);
            assert_eq!(reason.lines().count(), 1 + usize::from(presence.is_some()));
        }
        Ok(())
    }

    #[test]
    fn a_failed_operation_names_the_state_of_its_standing_grant() -> Result<(), String> {
        use EndpointPresence::{Offline, Reachable};
        let viewer = viewer()?;
        let key = standing_handle("source", &viewer, &standing(7, None)?)?;
        let connected = |epoch| {
            merged(
                Some(vec![standing(7, Some(epoch))?]),
                vec![phone(epoch, Reachable)?],
                false,
            )
        };
        let why = |prior: Option<&Row>, changed, listing: &Listing| {
            explanation(ENGLISH, "source", &viewer, &key, prior, changed, listing)
        };
        let before = connected(1)?;
        let prior = before.rows.first();
        let expect = |text: Option<String>, part: &str| {
            let text = text.ok_or("no explanation")?;
            assert!(text.contains(part), "{text}");
            Ok::<_, String>(())
        };

        let lost = merged(
            Some(vec![standing(7, None)?]),
            vec![phone(1, Offline)?],
            false,
        )?;
        expect(why(prior, false, &lost), "is offline.")?;
        expect(why(prior, true, &before), "probably asleep")?;
        expect(why(prior, true, &connected(2)?), "has reconnected")?;
        expect(why(None, true, &connected(2)?), "has reconnected")?;

        // Only a visit which has seen the grant can tell that it ended.
        let empty = merged(Some(Vec::new()), Vec::new(), false)?;
        expect(why(prior, true, &empty), "has ended")?;
        expect(why(None, true, &empty), "no grant with this ID")?;
        assert_eq!(why(None, false, &empty), None);
        let older = merged(None, Vec::new(), false)?;
        assert_eq!(why(None, true, &older), None);
        assert_eq!(why(prior, true, &older), None);
        Ok(())
    }

    #[test]
    fn a_standing_grant_cuts_a_long_action_to_its_lease() -> Result<(), String> {
        let mut listing = merged(
            Some(vec![standing(7, Some(1))?]),
            vec![phone(1, EndpointPresence::Reachable)?],
            false,
        )?;
        let row = listing.rows.first_mut().ok_or(DISABLED)?;
        assert_eq!((row.fitting(600), row.fitting(60)), (580, 60));
        row.endpoint.remaining_secs = 5;
        assert_eq!(row.fitting(60), 1);
        row.standing = None;
        assert_eq!(row.fitting(600), 600);
        Ok(())
    }

    #[test]
    fn connected_and_waiting_grants_have_the_same_keys() -> Result<(), String> {
        let keys = |value: &serde_json::Value| {
            value
                .as_object()
                .map(|entry| entry.keys().cloned().collect::<Vec<_>>())
        };
        let connected = merged(
            Some(vec![standing(7, Some(1))?]),
            vec![phone(1, EndpointPresence::Reachable)?],
            false,
        )?;
        let (lines, reachable) = entries(&connected, ENGLISH);
        assert!(lines.iter().any(|line| line.contains("Standing grant 7")));
        assert_eq!(reachable[0]["standing"]["connected"], json!(true));
        assert_eq!(reachable[0]["remaining_secs"], json!(600));

        let waiting = merged(Some(vec![standing(7, None)?]), Vec::new(), false)?;
        let (lines, absent) = entries(&waiting, ENGLISH);
        assert!(lines.iter().any(|line| line.contains("not connected")));
        assert_eq!(absent[0]["device"], reachable[0]["device"]);
        assert_eq!(absent[0]["remaining_secs"], json!(null));
        assert_eq!(absent[0]["allow_capture"], json!(false));
        assert_eq!(absent[0]["standing"]["id"], json!(7));
        assert_eq!(absent[0]["standing"]["connected"], json!(false));
        assert_eq!(keys(&absent[0]), keys(&reachable[0]));

        let timed = merged(None, vec![phone(1, EndpointPresence::Reachable)?], false)?;
        assert_eq!(entries(&timed, ENGLISH).1[0]["standing"], json!(null));
        Ok(())
    }

    #[test]
    fn only_a_detailed_host_gets_the_full_inspection() -> Result<(), String> {
        let node = NodeId::try_from_str("server").map_err(|_| DISABLED)?;
        let session = SessionId::try_from_str("session").map_err(|_| DISABLED)?;
        let mut detail = Detail {
            target: EndpointRef {
                node: node.clone(),
                runtime_epoch: 2,
                grant_revision: 1,
                route_epoch: 3,
            },
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            issuer: node,
            owner: "owner".into(),
            device: None,
            protocol: 2,
            features: vec![EndpointFeature::Inspect],
            presence: EndpointPresence::Reachable,
            observed_at: 1,
            remaining_secs: 60,
            rights: DiagnosticRights {
                read: true,
                ..DiagnosticRights::default()
            },
        };
        let full = inspect(Some(&detail), session.clone());
        assert!(matches!(full, Op::InspectV2 { .. }) && detail.allows(&full));
        detail.protocol = 1;
        for older in [
            inspect(Some(&detail), session.clone()),
            inspect(None, session),
        ] {
            assert!(matches!(older, Op::Inspect { .. }));
        }
        Ok(())
    }

    #[test]
    fn a_full_inspection_keeps_the_script_keys() -> Result<(), String> {
        let mut inspect = SessionInspect {
            session: SessionId::try_from_str("session").map_err(|_| DISABLED)?,
            owner: SessionOwner::Server,
            observed_at: 1,
            attached: Observed::Unknown,
            state: Observed::Known {
                value: HostedState::Idle,
                age_ms: 0,
            },
            stage: Observed::Unknown,
            approval: Observed::Unknown,
            workers: Observed::Unknown,
            jobs: Observed::Unknown,
            provider_class: Observed::Unknown,
            provider_stage: Observed::Unknown,
        };
        let shown = |inspect: &SessionInspect| {
            value(&Reply::InspectionV2 {
                last_event_age_ms: Some(7),
                inspect: Box::new(inspect.clone()),
            })
        };
        let full = shown(&inspect)?;
        assert_eq!(full["result"], json!("inspection"));
        assert_eq!(full["session"], json!("session"));
        assert_eq!(full["state"], json!({"state":"idle"}));
        assert_eq!(full["last_event_age_ms"], json!(7));
        assert_eq!(full["inspect"]["workers"], json!({"certainty":"unknown"}));
        assert_eq!(full.get("recovery"), Some(&json!(null)));
        inspect.attached = Observed::Known {
            value: false,
            age_ms: 0,
        };
        inspect.state = Observed::Known {
            value: HostedState::Running,
            age_ms: 0,
        };
        let detached = shown(&inspect)?;
        assert_eq!(detached["recovery"]["action"], json!("reconnect_viewer"));
        assert_eq!(detached["recovery"]["reversible"], json!(true));
        inspect.state = Observed::Unknown;
        assert_eq!(shown(&inspect)?["state"], json!(null));
        Ok(())
    }

    #[test]
    fn limits_select_the_start_operation_and_are_named() {
        assert_eq!(
            start(4, 20, None),
            Op::StartCapture {
                id: 4,
                duration_secs: 20
            }
        );
        let limits = Limits {
            purpose: CapturePurpose::Slow,
            max_events: 12,
            max_bytes: 3456,
        };
        let operation = start(4, 20, Some(limits));
        assert!(operation.valid());
        assert_eq!(
            operation,
            Op::StartCaptureV2 {
                id: 4,
                purpose: CapturePurpose::Slow,
                duration_secs: 20,
                max_events: 12,
                max_bytes: 3456,
            }
        );
        let text = limits.text(UiLanguage::default());
        assert!(text.contains("12") && text.contains("3456"));
    }

    #[test]
    fn a_status_row_is_found_by_the_handle_of_either_capture_right() -> Result<(), String> {
        let viewer = DiagnosticViewer {
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            device: DeviceId::try_from_str("device").map_err(|_| DISABLED)?,
            node: NodeId::try_from_str("client").map_err(|_| DISABLED)?,
            key_fingerprint: [1; 32],
            membership_revision: 3,
        };
        let status = Endpoint {
            target: EndpointRef {
                node: NodeId::try_from_str("phone").map_err(|_| DISABLED)?,
                runtime_epoch: 2,
                grant_revision: 1,
                route_epoch: 3,
            },
            kind: EndpointKind::Android,
            domain: DiagnosticDomain::Stream,
            allow_capture: false,
            remaining_secs: 20,
        };
        for allow_capture in [false, true] {
            let reachable = Endpoint {
                allow_capture,
                remaining_secs: 60,
                ..status.clone()
            };
            let key = handle("source", &viewer, &reachable)?;
            assert!(refers("source", &viewer, &status, &key));
            assert!(!refers("other", &viewer, &status, &key));
            let mut replaced = status.clone();
            replaced.target.grant_revision += 1;
            assert!(!refers("source", &viewer, &replaced, &key));
        }
        Ok(())
    }

    #[test]
    fn selector_tracks_exact_scope_and_viewer_across_countdown() -> Result<(), String> {
        let mut viewer = DiagnosticViewer {
            tenant: harw_types::TenantId::try_from_str("tenant").map_err(|_| DISABLED)?,
            device: DeviceId::try_from_str("device").map_err(|_| DISABLED)?,
            node: NodeId::try_from_str("client").map_err(|_| DISABLED)?,
            key_fingerprint: [1; 32],
            membership_revision: 3,
        };
        let mut row = Endpoint {
            target: EndpointRef {
                node: NodeId::try_from_str("server").map_err(|_| DISABLED)?,
                runtime_epoch: 2,
                grant_revision: 1,
                route_epoch: 3,
            },
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            allow_capture: false,
            remaining_secs: 60,
        };
        let initial = handle("source", &viewer, &row)?;
        row.remaining_secs -= 1;
        assert_eq!(handle("source", &viewer, &row)?, initial);
        assert_ne!(handle("alias", &viewer, &row)?, initial);
        row.allow_capture = true;
        assert_ne!(handle("source", &viewer, &row)?, initial);
        row.allow_capture = false;
        row.target.route_epoch += 1;
        assert_ne!(handle("source", &viewer, &row)?, initial);
        row.target.route_epoch -= 1;
        viewer.membership_revision += 1;
        assert_ne!(handle("source", &viewer, &row)?, initial);
        Ok(())
    }

    #[test]
    fn a_comparison_needs_a_ui_phone_and_a_recordable_server() -> Result<(), String> {
        use EndpointKind::{Android, Server};
        let handle_of = |listing: &Listing| {
            listing.rows[0]
                .handle
                .clone()
                .ok_or_else(|| DISABLED.to_owned())
        };
        let refusal = |listing: &Listing, key: &str, kind| {
            comparable(ENGLISH, listing, key, kind)
                .err()
                .unwrap_or_default()
        };
        let stream = phone(1, EndpointPresence::Reachable)?;
        let listing = merged(None, vec![stream.clone()], false)?;
        let key = handle_of(&listing)?;
        assert!(refusal(&listing, &key, Android).contains("--phone"));
        assert!(refusal(&listing, &key, Server).contains("--server"));
        assert_eq!(refusal(&listing, "other", Android), CHANGED);

        let ui = Detail {
            domain: DiagnosticDomain::Ui,
            ..stream
        };
        let listing = merged(None, vec![ui.clone()], false)?;
        let key = handle_of(&listing)?;
        assert!(comparable(ENGLISH, &listing, &key, Android).is_ok());
        assert!(refusal(&listing, &key, Server).contains("--server"));

        let mut silent = ui;
        silent.rights.capture = false;
        let listing = merged(None, vec![silent], false)?;
        let key = handle_of(&listing)?;
        assert!(refusal(&listing, &key, Android).contains("--phone"));

        // An older host reports no details.
        let older = merge(
            "source",
            &viewer()?,
            None,
            vec![(phone(1, EndpointPresence::Reachable)?.to_v1(), None)],
            false,
        )?;
        let key = handle_of(&older)?;
        assert!(refusal(&older, &key, Android).contains("--phone"));

        let waiting = merged(Some(vec![standing(7, None)?]), Vec::new(), false)?;
        let reason = refusal(&waiting, &waiting.waiting[0].handle, Android);
        assert!(reason.contains("not connected"));
        Ok(())
    }

    #[test]
    fn a_comparison_names_no_device_chat_or_alias() -> Result<(), String> {
        let id = CorrelationId::new(7).ok_or(DISABLED)?;
        let chat = SessionId::try_from_str("private-chat").map_err(|_| DISABLED)?;
        let alias = id.alias(&chat, None);
        let mut phone = SourceView::new(EndpointKind::Android, id);
        phone.apply(
            1_000,
            1_100,
            Reply::Correlated {
                page: Box::new(CorrelatedPage {
                    id,
                    source_epoch: 987_654_321,
                    elapsed_ms: 1_000,
                    session: Some(alias),
                    last: LastProgress {
                        ui: Observed::Stale {
                            value: DiagnosticStage::FrameRendered,
                            age_ms: 4_000,
                        },
                        stream: Observed::Unknown,
                        server: Observed::Unknown,
                    },
                    cursor: 1,
                    gap: true,
                    remaining_secs: 10,
                    events: vec![DiagnosticEventV2 {
                        source_epoch: 987_654_321,
                        sequence: 1,
                        elapsed_ms: 500,
                        wall_time: None,
                        uncertainty_ms: None,
                        alias: Some(alias),
                        stage: DiagnosticStage::AnswerProgress,
                    }],
                }),
            },
        );
        let mut server = SourceView::new(EndpointKind::Server, id);
        server.lose();
        let merged = merge_sources(&phone, &server);
        let text = comparison_text(ENGLISH, &merged, [&phone, &server]);
        let value = comparison_value(&merged, [&phone, &server]);
        for private in [
            "private-chat".to_owned(),
            alias.get().to_string(),
            "987654321".to_owned(),
        ] {
            assert!(!text.contains(&private) && !value.to_string().contains(&private));
        }
        assert!(text.contains("(outdated) · 4 s ago"));
        assert!(text.contains("Server: Unknown"));
        assert!(text.contains("?–0.6 s  [1]"));
        assert!(text.contains("Phone: events are missing."));
        assert!(text.contains("Server: could not be read"));
        assert_eq!(value["finding"], json!("unknown"));
        assert_eq!(value["same_chat"], json!(null));
        assert_eq!(value["lanes"]["server"], json!({"certainty":"unknown"}));
        assert_eq!(value["events"][0]["from_ms"], json!(null));
        assert_eq!(value["events"][0]["wall_time"], json!(null));
        assert_eq!(value["events"][0]["to_ms"], json!(601));
        assert_eq!(value["sources"][1]["state"], json!("lost"));
        Ok(())
    }

    #[test]
    fn a_silent_server_is_reported_without_a_cause() {
        let text = finding_text(ENGLISH, Finding::Server);
        assert!(text.contains("no new step for at least 10 seconds"));
        assert_eq!(harwness_sdk::STILL_MS, 10_000);
    }

    #[test]
    fn a_new_private_file_holds_exactly_the_shown_text() -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        let manifest = BundleManifest {
            format: BUNDLE_FORMAT,
            kind: EndpointKind::Server,
            domain: DiagnosticDomain::Chat,
            runtime_epoch: 3,
            grant_revision: 4,
            created_at: None,
            elapsed_ms: 5,
            destination: DiagnosticDestination::File,
            retention_secs: 30,
            captures: Vec::new(),
            dropped: 0,
            omitted: 0,
            gap: false,
        };
        let bundle = DiagnosticBundle::fit(manifest, None, Vec::new()).ok_or("bundle")?;
        let document = bundle.document().ok_or("document")?;
        let reply = Reply::Bundle {
            digest: bundle.digest().ok_or("digest")?,
            bundle: Box::new(bundle),
        };
        assert_eq!(text(&reply, ENGLISH), document);

        let root = tempfile::tempdir()?;
        let path = root.path().join("report.json");
        save_new(&path, &document)?;
        assert_eq!(std::fs::read_to_string(&path)?, document);
        assert_eq!(path.metadata()?.permissions().mode() & 0o777, 0o600);
        let kind = |path: &Path| save_new(path, "other").map_err(|error| error.kind());
        assert_eq!(kind(&path), Err(std::io::ErrorKind::AlreadyExists));
        assert_eq!(std::fs::read_to_string(&path)?, document);

        let missing = root.path().join("missing");
        for target in [&path, &missing] {
            let link = root.path().join("link");
            std::os::unix::fs::symlink(target, &link)?;
            assert!(kind(&link).is_err());
            assert!(link.symlink_metadata()?.file_type().is_symlink());
            std::fs::remove_file(&link)?;
        }
        assert!(!missing.exists());
        assert_eq!(std::fs::read_to_string(&path)?, document);
        Ok(())
    }
}
