//! Optional, explicit owner-mediated diagnostics. With `inspect` the owner
//! performs one confirmed, authorized read. Only a reviewed closed projection
//! enters the selected assistant's encrypted compartment.
//!
//! The separate `requester` role is off by default. It lets one assistant
//! start bounded reads of fixed sources by itself. The viewer stays the
//! owner's own enrolled device, and no diagnostic viewer is delegated. Its
//! optional alerts are off as well. They look at the one allowed session and
//! report a standstill once.

mod history;
mod investigate;
mod investigator;
mod report;
mod requester;
pub(super) use history::History;
pub(crate) use investigate::InvestigationRequest;
pub(crate) use investigator::{InvestigationOffer, Investigator, Refused};
pub(crate) use report::Symptom;
pub(super) use requester::alerts::{armed, watch};
pub(crate) use requester::{PermittedChecks, covers_checks, permitted_checks};

use super::{Binding, HostError, Owner, Session, Target, denied, digest, with_owner};
use crate::diagnose::{AuthorizedEndpoint, OwnerRead, ReviewVisit};
use clap::{Subcommand, ValueEnum};
use harw_protocol::endpoint::{DiagnosticViewer, MAX_LEASE_SECS, MAX_PAGE_EVENTS};
use harw_types::{ContentDigest, SessionId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    path::Path,
    time::{Duration, Instant},
};

use history::{Delivery, Ticket};
use report::Summary;

type Result<T> = std::result::Result<T, HostError>;

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, clap::Args)]
struct Source {
    /// Gepinnter Onion-Alias der freigegebenen Diagnosequelle.
    #[arg(long)]
    host: String,
    /// Aktuelle Endpunktkennung aus harw diagnose list.
    #[arg(long)]
    endpoint: String,
    /// Eine begrenzte Seite mit Fortschrittsmarkern statt einer Statusabfrage.
    #[arg(long, conflicts_with = "session")]
    progress: bool,
    /// Genau diese zusätzlich freigegebene Serversitzung prüfen.
    #[arg(long)]
    session: Option<String>,
}

impl Source {
    fn read(&self) -> Result<OwnerRead> {
        match (&self.session, self.progress) {
            (Some(id), false) => Ok(OwnerRead::Session {
                session: SessionId::try_from_str(id).map_err(|_| HostError::Revoked)?,
            }),
            (None, true) => Ok(OwnerRead::Progress),
            (None, false) => Ok(OwnerRead::Status),
            _ => Err(HostError::Revoked),
        }
    }
}

#[derive(Debug, clap::Args)]
struct Inspect {
    #[command(flatten)]
    source: Source,
    /// Absolute, kurze Frist innerhalb der aktuellen Diagnose- und Gerätefreigaben.
    #[arg(long)]
    expires_at: String,
    /// Nur bei einem konkreten Signal einmalig eine Einordnung erstellen.
    #[arg(long)]
    on_alert: bool,
    /// Minimalen Bericht nur bis zur Freigabegrenze im Diagnosefach behalten.
    #[arg(long)]
    retain: bool,
    /// Getrennte, vom Owner zu bestätigende Erfahrungen für denselben Kontext zulassen.
    #[arg(long, requires = "retain")]
    allow_lessons: bool,
    /// Bestätigt genau eine Diagnose und die angezeigte begrenzte Datenweitergabe.
    #[arg(long)]
    confirm: Option<String>,
}

#[derive(Debug, Clone, Copy, Eq, PartialEq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Lesson {
    Helpful,
    Inconclusive,
    NeedsIndependentCheck,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Vorschau oder einmalige Prüfung mit eigener Bestätigung.
    Inspect(Inspect),
    /// Historischen Diagnosebeleg bei aktueller Quellfreigabe abrufen.
    Show {
        #[command(flatten)]
        source: Source,
        #[arg(long)]
        receipt: String,
    },
    /// Eigene Einschätzung der Hilfestellung. Keine Bestätigung einer Reparatur.
    Lesson {
        #[command(flatten)]
        source: Source,
        #[arg(long)]
        receipt: String,
        #[arg(long, value_enum)]
        outcome: Lesson,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Einen lokalen Diagnosebeleg einschließlich seiner Einschätzung entfernen.
    Forget {
        #[arg(long)]
        receipt: String,
        #[arg(long)]
        confirm: Option<String>,
    },
    /// Eigene, rein lesende Prüfungen dieses Assistenten. Ohne Erlaubnis aus.
    Requester(requester::Args),
}

/// As [`with_owner`], for a caller that can wait for another short change of
/// the notebook.
async fn enrolled<R>(
    home: &Path,
    target: &Target,
    mut operation: impl FnMut(&Owner<'_>, &mut Session<'_>) -> Result<R>,
) -> Result<R> {
    for _ in 0..20 {
        match with_owner(home, target, None, &mut operation) {
            Err(HostError::Busy(_)) => tokio::time::sleep(Duration::from_millis(100)).await,
            result => return result,
        }
    }
    with_owner(home, target, None, operation)
}

fn matches_viewer(target: &Target, viewer: &DiagnosticViewer) -> bool {
    let member = target.member();
    viewer.valid()
        && viewer.tenant == member.tenant
        && viewer.device == member.device
        && viewer.node == member.node
        && viewer.key_fingerprint == member.key_fingerprint
        && viewer.membership_revision == member.issued_revision
        && target.record().instance.scope.tenant == member.tenant
        && target.record().instance.scope.user_id == member.user_id
}

fn scope(
    owner: &Owner<'_>,
    binding: &Binding,
    endpoint: &AuthorizedEndpoint,
) -> Result<ContentDigest> {
    if !matches_viewer(owner.target, &endpoint.viewer) {
        return Err(HostError::Revoked);
    }
    digest(&(
        "harw.uia.notebook.endpoint.v1",
        owner.scope,
        binding,
        owner.epoch,
        owner.record,
        endpoint,
    ))
}

fn require_live(owner: &Owner<'_>, expires: Timestamp, until: Instant) -> Result<()> {
    owner.require_live(expires)?;
    if expires > owner.grant.expires_at || Instant::now() >= until {
        return Err(HostError::Revoked);
    }
    Ok(())
}

fn deadline(value: &str, until: Instant) -> Result<Timestamp> {
    let end = value
        .parse::<Timestamp>()
        .map_err(|_| denied("Die Diagnose benötigt einen absoluten RFC-3339-Zeitpunkt."))?;
    let now = Timestamp::now();
    let remaining = until
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(u64::from(MAX_LEASE_SECS)));
    if end <= now
        || end
            > now
                .checked_add(SignedDuration::from_secs(remaining.as_secs() as i64))
                .map_err(|_| HostError::Revoked)?
    {
        return Err(denied(
            "Die Diagnosefrist muss innerhalb der verbleibenden Endpunktfreigabe liegen.",
        ));
    }
    Ok(end)
}

async fn checked_visit(home: &Path, target: &Target, source: &Source) -> Result<ReviewVisit> {
    // Authorize the local destination before even looking up the caller's
    // endpoint directory. No socket is held under an Owner transaction.
    let before = with_owner(home, target, None, |owner, session| {
        Ok((owner.epoch, owner.enrollment(session)?))
    })?;
    let visit = ReviewVisit::open(home, &source.host, &source.endpoint, source.read()?)
        .await
        .map_err(|_| {
            denied("Der genaue Diagnose-Endpunkt ist nicht freigegeben oder nicht erreichbar.")
        })?;
    with_owner(home, target, None, |owner, session| {
        if (owner.epoch, owner.enrollment(session)?) != before
            || !matches_viewer(target, &visit.scope.viewer)
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    })?;
    Ok(visit)
}

enum Plan {
    Preview(Value),
    Reserved(Ticket),
}

fn review(home: &Path, target: &Target, args: &Inspect, visit: &ReviewVisit) -> Result<Plan> {
    let expires = deadline(&args.expires_at, visit.until)?;
    let fields = match visit.scope.read {
        OwnerRead::Status if args.on_alert => {
            return Err(denied(
                "Eine reine Altersangabe ist kein Alarm. --progress oder --session wählen.",
            ));
        }
        OwnerRead::Status => "last_event_age_bucket",
        OwnerRead::Progress => "last_returned_stage_cursor_and_gap_flags",
        OwnerRead::Session { .. } => "session_state_and_last_event_age_bucket",
    };
    with_owner(home, target, None, |owner, session| {
        require_live(owner, expires, visit.until)?;
        let binding = owner.enrollment(session)?;
        let scope = scope(owner, &binding, &visit.scope)?;
        let id = digest(&(
            "harw.uia.notebook.diagnosis.v1",
            scope,
            session.next_revision()?,
            expires,
            fields,
            MAX_PAGE_EVENTS,
            args.on_alert,
            args.retain,
            args.allow_lessons,
        ))?;
        let ticket = Ticket {
            id,
            binding,
            scope,
            expires,
            retain: args.retain,
            lessons: args.allow_lessons,
            only_alerts: args.on_alert,
        };
        let Some(confirm) = &args.confirm else {
            return Ok(Plan::Preview(json!({
                "state":"preview","confirmation":id,"assignment":"one_owner_requested_local_diagnosis",
                "source":args.source.endpoint,"kind":visit.scope.kind,"domain":visit.scope.domain,
                "grant_revision":visit.scope.target.grant_revision,"runtime_epoch":visit.scope.target.runtime_epoch,
                "route_epoch":visit.scope.target.route_epoch,"coordinator_epoch":owner.epoch,
                "session_ref":args.source.session.as_ref().map(|session|ContentDigest::of(session.as_bytes())),
                "data":fields,"queries":1,"progress_limit":args.source.progress.then_some(MAX_PAGE_EVENTS),
                "scope":scope,"expires_at":expires,"on_alert":args.on_alert,"retain":args.retain,"allow_lessons":args.allow_lessons,
                "destination":"this_notebook_enrollment_only","capture":false,"remote_effects":false,
                "model_access":false,"automatic_retry":false,"raw_events_retained":false,
            })));
        };
        if *confirm != id.to_string() {
            return Err(HostError::Revoked);
        }
        session
            .state
            .diagnosis
            .reserve(ticket.clone(), Timestamp::now())?;
        session.save_checked(expires, Some(visit.until))?;
        require_live(owner, expires, visit.until)?;
        Ok(Plan::Reserved(ticket))
    })
}

async fn inspect(home: &Path, target: &Target, args: &Inspect) -> Result<Value> {
    let visit = checked_visit(home, target, &args.source).await?;
    let ticket = match review(home, target, args, &visit)? {
        Plan::Preview(value) => return Ok(value),
        Plan::Reserved(ticket) => ticket,
    };
    let (endpoint, until, reply) = visit.read_once().await.map_err(|_| {
        denied(
            "Diagnose unbestätigt. Der Beleg bleibt reserviert. Keine automatische Wiederholung.",
        )
    })?;
    let report = Summary::read(reply)?;
    with_owner(home, target, None, |owner, session| {
        require_live(owner, ticket.expires, until)?;
        let binding = owner.enrollment(session)?;
        if binding != ticket.binding || scope(owner, &binding, &endpoint)? != ticket.scope {
            return Err(HostError::Revoked);
        }
        let now = Timestamp::now();
        let data = &mut session.state.diagnosis;
        let prior = data.previous(&ticket, report, now);
        let entry = data.get_mut(ticket.id, &binding, now)?;
        if entry.ticket != ticket || entry.result != Delivery::Reserved {
            return Err(HostError::Revoked);
        }
        let show = !ticket.only_alerts || report.observation().actionable();
        entry.result = if !show {
            Delivery::NoAlert
        } else if ticket.retain {
            Delivery::Retained {
                summary: report,
                lesson: None,
                observed_at: now,
            }
        } else {
            Delivery::Delivered
        };
        session.save_checked(ticket.expires, Some(until))?;
        require_live(owner, ticket.expires, until)?;
        Ok(
            json!({"state":if show {"reviewed"}else{"no_observed_alert"},"receipt":ticket.id,
            "observed_at":now,"expires_at":ticket.expires,"retained":show && ticket.retain,
            "diagnosis":show.then(||report.project(prior))}),
        )
    })
}

async fn historical(
    home: &Path,
    target: &Target,
    source: &Source,
    receipt: &str,
    update: Option<(Lesson, Option<&str>)>,
) -> Result<Value> {
    let id = receipt
        .parse::<ContentDigest>()
        .map_err(|_| HostError::NotFound)?;
    let mut visit = checked_visit(home, target, source).await?;
    visit.refresh().await.map_err(|_| HostError::Revoked)?;
    with_owner(home, target, None, |owner, session| {
        let binding = owner.enrollment(session)?;
        let context = scope(owner, &binding, &visit.scope)?;
        let next = session.next_revision()?;
        let entry = session
            .state
            .diagnosis
            .get_mut(id, &binding, Timestamp::now())?;
        let expires = entry.ticket.expires;
        if entry.ticket.scope != context {
            return Err(HostError::Revoked);
        }
        require_live(owner, expires, visit.until)?;
        let Some((outcome, confirm)) = update else {
            return Ok(
                json!({"state":"historical","receipt":id,"expires_at":expires,"report":entry.result,"automatic_retry":false}),
            );
        };
        if !entry.ticket.lessons {
            return Err(HostError::Revoked);
        }
        let token = digest(&(
            "harw.uia.notebook.diagnosis.lesson.v1",
            &*entry,
            next,
            outcome,
        ))?;
        let Delivery::Retained { lesson, .. } = &mut entry.result else {
            return Err(HostError::Revoked);
        };
        let Some(confirm) = confirm else {
            return Ok(
                json!({"state":"preview","receipt":id,"confirmation":token,"previous":lesson,
                "proposed":outcome,"scope":"same_endpoint_grant_and_observation_only","recovery_verified":false,"expires_at":expires}),
            );
        };
        if confirm != token.to_string() {
            return Err(HostError::Revoked);
        }
        if *lesson != Some(outcome) {
            *lesson = Some(outcome);
            session.save_checked(expires, Some(visit.until))?;
        }
        require_live(owner, expires, visit.until)?;
        Ok(json!({"state":"recorded","receipt":id,"lesson":outcome,"recovery_verified":false}))
    })
}

pub(super) async fn run(home: &Path, target: &Target, args: &Args) -> Result<Value> {
    match &args.action {
        Action::Requester(request) => requester::run(home, target, request).await,
        Action::Inspect(request) => inspect(home, target, request).await,
        Action::Show { source, receipt } => historical(home, target, source, receipt, None).await,
        Action::Lesson {
            source,
            receipt,
            outcome,
            confirm,
        } => {
            historical(
                home,
                target,
                source,
                receipt,
                Some((*outcome, confirm.as_deref())),
            )
            .await
        }
        Action::Forget { receipt, confirm } => with_owner(home, target, None, |owner, session| {
            let binding = owner.enrollment(session)?;
            let id = receipt
                .parse::<ContentDigest>()
                .map_err(|_| HostError::NotFound)?;
            let token = digest(&(
                "harw.uia.notebook.diagnosis.forget.v1",
                &binding,
                id,
                session.next_revision()?,
            ))?;
            session.state.diagnosis.forget(id, &binding)?;
            let Some(confirm) = confirm else {
                return Ok(json!({"state":"preview","receipt":id,"confirmation":token}));
            };
            if *confirm != token.to_string() {
                return Err(HostError::Revoked);
            }
            session.save(owner.grant.expires_at)?;
            Ok(json!({"state":"forgotten","receipt":id}))
        }),
    }
}

/// Withdraws the permission to investigate when the assistant is retired.
pub(super) fn retire(directory: &std::fs::File) -> Result<()> {
    requester::retire(directory)
}

#[cfg(test)]
mod tests;
