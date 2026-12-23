//! Optional local, rule-scoped DoD assistance. Only the authenticated owner
//! enters this path. No assistant tool, remote caller, incident text or learned
//! preference can turn it into an operator answer, service change or signature.
//! An owner device reaches the assignment itself only through `remote`. Only a
//! processor chosen by the owner may receive the bounded summary of an incident.

mod analysis;
mod assessment;
mod containment;
mod controls;
mod custody;
mod delegation;
pub(crate) use delegation::{CheckLimits, Checked, Following};
pub(crate) mod ending;
mod preferences;
mod processor;
mod projection;
pub(crate) use projection::{AssignedSource, Reader as AssignedReader};
mod recovery;
mod reflection;
pub(crate) mod remote;
pub(crate) mod reviewer;
mod state;
mod work;
pub(crate) use work::Working;

use std::path::PathBuf;
use std::sync::Arc;

use harw_dod_client::FindingsCursor;
use harw_ops::dod_assignment::{
    CurrentDodReadGrant, DodAssignmentPolicy, DodAssignmentScope, DodAssignmentSource, DodFinding,
    DodIncidentRef, DodReadAssignment, DodReadDuty, valid_rule,
};
use harw_protocol::{
    dod::{self, Snapshot},
    uia::{
        AssistantDefenseContact, AssistantDefensePolicy, AssistantDefenseScope, AssistantQuietHours,
    },
};
use harw_runtime::dod_watch::DodSystemSource;
use harw_session_host::HostError;
use harw_types::{ContentDigest, DeviceId, FindingId, ImpactSeverity};
use serde::Serialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::runtime::Runtime;

use crate::{
    cli::{
        DodAssignmentTerms, DodAssistantAction as Action, DodAssistantArgs, DodCheckAction,
        DodDecisionUse, DodEvidenceAction, DodOccurrence, DodPreferenceAction as Preference,
        DodReview, DodReviewerAction, DodSeverity, DodSharingAccess, GlobalArgs,
    },
    dod_cmd::{EXIT_OK, EXIT_REFUSED, Outcome},
    personal_uia_grant::Target,
};
use assessment::Evidence;
use state::{
    Assignment, Charge, Duty, Grant, Installation, Locked, Reach, State, Terms, expiry, now,
    shown_end, unlimited, with_locked, with_locked_at,
};

/// Runtime limit of the analysis job plus its margin for start and cleanup.
const ANALYSIS_SECS: i64 = 12;

/// Previews and shown hints stay bound to recent data, even if the right
/// behind them has no end.
const WINDOW_SECS: i64 = 12 * 60 * 60;

type Result<T> = std::result::Result<T, HostError>;

fn denied(reason: &str) -> HostError {
    HostError::Denied(reason.into())
}

fn digest(payload: &impl Serialize) -> Result<ContentDigest> {
    serde_json::to_vec(payload)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| denied("DoD-Prüfdaten sind ungültig."))
}

/// End of the next window, 12 to 24 hours after `at`. Equal for every read in
/// one window, because clients compare two consecutive reads exactly.
fn horizon(at: i64) -> i64 {
    at.div_euclid(WINDOW_SECS)
        .saturating_add(2)
        .saturating_mul(WINDOW_SECS)
}

/// A confirmation is accepted in the window of its preview and in the next.
fn confirms(given: &str, at: i64, token: impl Fn(i64) -> Result<ContentDigest>) -> Result<bool> {
    let slot = at.div_euclid(WINDOW_SECS);
    Ok(given == token(slot)?.to_string() || given == token(slot.saturating_sub(1))?.to_string())
}

pub(crate) fn run(global: &GlobalArgs, args: DodAssistantArgs) -> Outcome {
    match Session::open(global, &args).and_then(|session| session.execute()) {
        Ok(value) => {
            let text = serde_json::to_string_pretty(&value)
                .unwrap_or_else(|_| "DoD-Ergebnis nicht darstellbar.".into());
            Outcome::new(EXIT_OK, text, value)
        }
        Err(error) => {
            let message = error.to_string();
            Outcome::new(
                EXIT_REFUSED,
                format!("DoD · {message}"),
                json!({"state": "refused", "reason": message}),
            )
        }
    }
}

/// Commands which only take something back. The owner can always use them,
/// also for a paused, retired or released assistant.
fn withdrawal(action: &Action) -> bool {
    matches!(
        action,
        Action::Forget(_)
            | Action::Unassign(_)
            | Action::Revoke(_)
            | Action::Decision {
                usage: DodDecisionUse::Forget,
                ..
            }
            | Action::Preferences {
                action: Preference::Disable(_) | Preference::Clear(_) | Preference::Remove { .. }
            }
            | Action::Share {
                access: DodSharingAccess::Off,
                ..
            }
            | Action::Evidence {
                action: DodEvidenceAction::Delete { .. }
            }
            | Action::Review {
                action: DodReviewerAction::Revoke { .. }
            }
            | Action::Checks {
                action: DodCheckAction::Withdraw(_)
            }
    )
}

/// Who asks: the owner at the command line, or the gateway for work which a
/// live grant already covers.
enum Origin<'a> {
    Command(&'a GlobalArgs),
    /// Reads a new page of findings. It cannot attest an operator receipt.
    Gateway(&'a dyn Fn() -> Result<Snapshot>),
}

struct Session<'a> {
    origin: Origin<'a>,
    args: &'a DodAssistantArgs,
    home: PathBuf,
    target: Arc<Target>,
    runtime: Runtime,
}

impl<'a> Session<'a> {
    fn open(global: &'a GlobalArgs, args: &'a DodAssistantArgs) -> Result<Self> {
        let sharing = matches!(args.action, Action::Share { .. });
        if !sharing && !valid_rule(&args.rule) {
            return Err(denied("Eine eindeutige Regel ist erforderlich."));
        }
        let home = crate::home::resolve_home(global.home.clone())
            .map_err(|_| denied("Harw-Verzeichnis nicht auflösbar."))?;
        let device = DeviceId::try_from_str(&args.owner_device)
            .map_err(|_| denied("Ungültiges Owner-Gerät."))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let instance = Some(args.instance.as_str());
        let target = if withdrawal(&args.action) {
            runtime.block_on(Target::open_for_lifecycle(&home, &device, instance))
        } else {
            runtime.block_on(Target::open(&home, &device, instance))
        }
        .map_err(HostError::Denied)?;
        let session = Self {
            origin: Origin::Command(global),
            args,
            home,
            target: Arc::new(target),
            runtime,
        };
        if !sharing {
            session.locked(|_| Ok(()))?;
        }
        Ok(session)
    }

    /// The same session inside the gateway, on a target it has already opened.
    /// It must not start inside an entered runtime.
    fn gateway(
        args: &'a DodAssistantArgs,
        home: PathBuf,
        target: Arc<Target>,
        page: &'a dyn Fn() -> Result<Snapshot>,
    ) -> Result<Self> {
        if !valid_rule(&args.rule) {
            return Err(denied("Eine eindeutige Regel ist erforderlich."));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let session = Self {
            origin: Origin::Gateway(page),
            args,
            home,
            target,
            runtime,
        };
        session.locked(|_| Ok(()))?;
        Ok(session)
    }

    /// Without an active assistant hosted here only a withdrawal remains
    /// possible. The profile has to match for every command.
    fn hosted(&self, withdrawal: bool) -> Result<()> {
        let active = harw_home::active_profile_name(&self.home);
        let record = self.target.record();
        let chosen = match &self.origin {
            Origin::Command(global) => global.profile.as_deref(),
            Origin::Gateway(_) => None,
        };
        if self.target.profile_name() != active
            || chosen.is_some_and(|name| name != active)
            || (!withdrawal
                && !(record.is_active()
                    && crate::personal_uia_lifecycle::hosted_here(&self.home, record)))
        {
            return Err(HostError::Revoked);
        }
        Ok(())
    }

    fn locked<T>(&self, check: impl FnOnce(Locked<'_>) -> Result<T>) -> Result<T> {
        let reach = match &self.args.action {
            action if withdrawal(action) => Reach::Withdrawal,
            Action::Show
            | Action::Evidence {
                action: DodEvidenceAction::List,
            }
            | Action::Review {
                action: DodReviewerAction::Show { .. },
            }
            | Action::Checks {
                action: DodCheckAction::Show,
            } => Reach::Stale,
            _ => Reach::Current,
        };
        self.hosted(reach == Reach::Withdrawal)?;
        with_locked_at(&self.target, &self.args.rule, reach, check)
    }

    fn execute(&self) -> Result<Value> {
        match &self.args.action {
            Action::Show => {
                let prior = self.locked(|locked| Ok(locked.current))?;
                let frame = if self.locked(|locked| {
                    let entitled = locked.current == prior
                        && locked.current.current(&locked.principal).is_ok_and(|a| {
                            !a.decisions.is_empty()
                                && a.grant
                                    .as_ref()
                                    .is_some_and(|g| g.learn && g.expires_unix > now())
                        });
                    Ok(entitled)
                })? {
                    self.frame_for_learning(&prior).ok()
                } else {
                    None
                };
                self.locked(|locked| {
                    if prior != locked.current {
                        return Err(HostError::Revoked);
                    }
                    status(self, &locked, frame.as_ref())
                })
            }
            Action::Preferences { action } => preferences::run(self, action),
            Action::Decision {
                receipt,
                usage: DodDecisionUse::Pin | DodDecisionUse::Normal,
                ..
            } => {
                let prior = self.locked(|locked| {
                    let a = locked.current.current(&locked.principal)?;
                    if !a
                        .grant
                        .as_ref()
                        .is_some_and(|grant| grant.learn && now() < grant.expires_unix)
                        || !a
                            .decisions
                            .iter()
                            .any(|d| d.receipt.request.request_id == *receipt)
                    {
                        return Err(HostError::Revoked);
                    }
                    Ok(locked.current)
                })?;
                let frame = self.frame(Some(receipt.clone()))?;
                self.locked(|locked| {
                    if locked.current != prior {
                        return Err(HostError::Revoked);
                    }
                    let a = locked.current.current(&locked.principal)?;
                    frame.revalidate(&a.source)?;
                    if !preferences::retained(a, &frame, now())?
                        .iter()
                        .any(|d| d.receipt.request.request_id == *receipt)
                    {
                        return Err(HostError::Revoked);
                    }
                    change(self, locked, &self.args.action, Some(&frame))
                })
            }
            Action::Assign { .. } | Action::Grant { .. } => {
                let frame = self.frame(None)?;
                self.locked(|locked| change(self, locked, &self.args.action, Some(&frame)))
            }
            Action::Revoke(_)
            | Action::Unassign(_)
            | Action::Forget(_)
            | Action::Decision { .. } => {
                self.locked(|locked| change(self, locked, &self.args.action, None))
            }
            Action::Share { access, review } => remote::manage(self, *access, review),
            Action::Analyze { occurrence, review } => analysis::run(self, occurrence, review),
            Action::Evidence { action } => custody::run(self, action),
            Action::Recovery { action } => recovery::run(self, action),
            Action::Review { action } => reviewer::run(self, action),
            Action::Checks { action } => delegation::run(self, action),
            Action::Incident { id } => self.locked(|locked| assessment::show_incident(&locked, id)),
            Action::Observe(occurrence)
            | Action::Orient(occurrence)
            | Action::Recommend(occurrence)
            | Action::Recover(occurrence)
            | Action::Learn { occurrence, .. } => {
                let (state, frame, evidence) = self.acquire(occurrence)?;
                self.advise(&state, frame, &evidence)
                    .map(|(value, _)| value)
            }
        }
    }

    /// What follows once a finding is acquired, with the model call of an
    /// assessment. The outcome tells whether that call can have left. An error
    /// leaves it open, because it can come after the call.
    fn advise(
        &self,
        state: &State,
        frame: Frame,
        evidence: &Evidence,
    ) -> Result<(Value, Option<processor::Outcome>)> {
        let frame = Arc::new(frame);
        // Outside of every lock, the last check of the request takes them
        // itself. A right revoked meanwhile discards the answer.
        let outcome = matches!(self.args.action, Action::Orient(_))
            .then(|| processor::run(self, state, &frame, evidence));
        let value = self.locked(|locked| {
            let assignment = self.require(&locked, state)?;
            frame.revalidate(&assignment.source)?;
            let mut value = assessment::present(
                &locked,
                &self.args.action,
                &frame,
                evidence,
                outcome.as_ref(),
            )?;
            // The assignment names its leading rule, the finding its own.
            if value.get("rule").is_some() {
                value["rule"] = json!(self.args.rule);
            }
            Ok(value)
        })?;
        Ok((value, outcome))
    }

    fn frame_for_learning(&self, state: &State) -> Result<Frame> {
        // Only ask the trusted operator adapter for an exact, previously
        // attested receipt. The answer connection remains outside this module.
        let receipt = state
            .assignment
            .as_ref()
            .filter(|a| {
                a.grant
                    .as_ref()
                    .is_some_and(|g| g.learn && now() < g.expires_unix)
            })
            .and_then(|a| {
                a.decisions
                    .iter()
                    .rev()
                    .find(|d| d.actor.is_some() && d.expires_unix > now())
            })
            .map(|d| d.receipt.request.request_id.clone());
        self.frame(receipt)
    }

    fn frame(&self, receipt: Option<String>) -> Result<Frame> {
        let source = DodSystemSource::open()
            .map_err(|_| denied("Der installierte DoD-Export ist nicht verifiziert."))?;
        let snapshot = match (&self.origin, receipt) {
            (Origin::Command(global), receipt) => self
                .runtime
                .block_on(crate::dod_operator_cmd::assigned_snapshot(global, receipt))
                .map_err(HostError::Denied)?,
            (Origin::Gateway(page), None) => page()?,
            (Origin::Gateway(_), Some(_)) => {
                return Err(denied("Einen Operator-Beleg prüft nur der Owner-Befehl."));
            }
        };
        let frame = Frame { source, snapshot };
        frame.revalidate(&frame.installation()?)?;
        Ok(frame)
    }

    fn require<'s>(&self, locked: &'s Locked<'_>, expected: &State) -> Result<&'s Assignment> {
        if locked.current != *expected {
            return Err(HostError::Revoked);
        }
        let assignment = locked.current.current(&locked.principal)?;
        custody::entitled(assignment, &locked.principal, &self.args.action, now())?;
        if !assignment.covers_rule(&self.args.rule) {
            return Err(HostError::Revoked);
        }
        Ok(assignment)
    }

    fn acquire(&self, occurrence: &DodOccurrence) -> Result<(State, Frame, Evidence)> {
        let incident = exact_incident(occurrence)?;
        // Fence the owner and grant before contacting the observer at all.
        let (state, policy, leading) = self.locked(|locked| {
            let a = self.require(&locked, &locked.current)?;
            // Stored decisions and the analysis job know only the leading
            // rule. Refuse them for another rule before any reservation.
            let leading = a.principal.rule == self.args.rule;
            if !leading
                && matches!(
                    self.args.action,
                    Action::Analyze { .. }
                        | Action::Learn { .. }
                        | Action::Preferences { .. }
                        | Action::Evidence {
                            action: DodEvidenceAction::Examine { .. }
                        }
                )
            {
                return Err(denied(&format!(
                    "Analyse und Lernen sind nur für die führende Regel {} dieser Zuweisung verfügbar.",
                    a.principal.rule
                )));
            }
            let duty = if matches!(self.args.action, Action::Observe(_)) {
                DodReadDuty::Monitor
            } else {
                DodReadDuty::Orient
            };
            let policy = a.policy_for(duty, &self.args.rule)?;
            Ok((locked.current, policy, leading))
        })?;
        let frame = match &self.args.action {
            Action::Learn { receipt, .. }
            | Action::Preferences {
                action: Preference::Record { receipt, .. },
            } => self.frame(Some(receipt.clone()))?,
            Action::Recommend(_) if leading => self
                .frame_for_learning(&state)
                .or_else(|_| self.frame(None))?,
            _ => self.frame(None)?,
        };
        let observation = policy
            .read_incident(
                incident,
                frame.source.verified_export(),
                OffsetDateTime::now_utc,
                |scope| {
                    self.locked(|locked| {
                        let a = self.require(&locked, &state)?;
                        frame.revalidate(&a.source)?;
                        let grant = a.grant.as_ref().ok_or(HostError::Revoked)?;
                        Ok(CurrentDodReadGrant {
                            scope: scope.clone(),
                            export_identity: a.source.identity,
                            expires_at: OffsetDateTime::from_unix_timestamp(grant.expires_unix)
                                .map_err(|_| HostError::Revoked)?,
                        })
                    })
                    .ok()
                },
            )
            .map_err(|error| HostError::Denied(error.to_string()))?;
        // The sensor is known only now. Check the whole scope before use.
        self.locked(|locked| {
            let a = self.require(&locked, &state)?;
            let finding = DodFinding {
                rule: &observation.rule,
                sensor: observation.sensor.as_deref(),
            };
            let duty = state::required(&self.args.action)?;
            a.authorize_duty(&locked.principal, duty, &finding, now())
                .map(|_| ())
        })?;
        // Only these show it. Every other command stays without this reading.
        let reading = matches!(
            self.args.action,
            Action::Observe(_) | Action::Orient(_) | Action::Recommend(_) | Action::Recover(_)
        )
        .then(|| containment::read(&self.home, &frame, &observation))
        .flatten();
        let mut evidence = Evidence::project(&frame, observation)?;
        evidence.containment = reading;
        Ok((state, frame, evidence))
    }
}

impl Assignment {
    /// The caller has already checked that the assignment covers `rule`.
    fn policy_for(&self, duty: DodReadDuty, rule: &str) -> Result<DodAssignmentPolicy> {
        let grant = self.grant.as_ref().ok_or(HostError::Revoked)?;
        let assistant = &self.principal.assistant;
        let scope = DodAssignmentScope {
            assistant: assistant.clone(),
            source: DodAssignmentSource {
                node: assistant.coordinator.node.clone(),
                key_fingerprint: assistant.coordinator.key_fingerprint,
                epoch: assistant.coordinator.epoch,
                export_host: self.source.host.clone(),
            },
            assignment_revision: self.revision,
            grant_revision: grant.revision,
            duty,
            rule: rule.to_owned(),
        };
        let expires_at = OffsetDateTime::from_unix_timestamp(self.expires_unix)
            .map_err(|_| HostError::Revoked)?;
        Ok(DodAssignmentPolicy::ReadOnly(DodReadAssignment {
            scope,
            expires_at,
        }))
    }
}

fn exact_incident(raw: &DodOccurrence) -> Result<DodIncidentRef> {
    let bad = || denied("Befund benötigt exakte UUIDs, Sequenz und den Original-Record-Digest.");
    if !harw_dod_client::is_uuid_v4(&raw.finding_id)
        || !harw_dod_client::is_uuid_v4(&raw.sentinel)
        || raw.sequence == 0
    {
        return Err(bad());
    }
    let record_digest: ContentDigest = raw.record_digest.parse().map_err(|_| bad())?;
    if record_digest.to_string() != raw.record_digest {
        return Err(bad());
    }
    Ok(DodIncidentRef {
        finding: FindingId::try_from_str(&raw.finding_id).map_err(|_| bad())?,
        cursor: FindingsCursor {
            instance: raw.sentinel.clone(),
            seq: raw.sequence,
        },
        record_digest,
    })
}

struct Frame {
    source: DodSystemSource,
    snapshot: Snapshot,
}

impl Frame {
    fn inbox(&self) -> Result<&dod::InboxPage> {
        self.snapshot
            .inbox
            .as_ref()
            .ok_or_else(|| denied("DoD-Inbox fehlt."))
    }

    fn installation(&self) -> Result<Installation> {
        Ok(Installation {
            host: self.source.export_host().clone(),
            identity: self.source.verified_export().identity(),
            dispatcher: self.inbox()?.owner_epoch.clone(),
        })
    }

    fn revalidate(&self, expected: &Installation) -> Result<()> {
        let snapshot = &self.snapshot;
        let inbox = self.inbox()?;
        let at = now();
        if self.installation()? != *expected
            || snapshot.source != dod::ExportSource::System
            || !snapshot.installed
            || !inbox.source_current
            || snapshot.health != dod::ReadState::Readable
            || snapshot.health_schema_version != Some(1)
            || snapshot.health_stale != Some(false)
            || !snapshot.health_written_unix.is_some_and(|written| {
                written > 0
                    && written <= snapshot.as_of_unix
                    && written.abs_diff(at) <= harw_types::dod_health::MAX_HEALTH_AGE_SECS
            })
            || snapshot.findings_state != dod::ReadState::Readable
            || [snapshot.as_of_unix, inbox.as_of_unix]
                .iter()
                .any(|time| *time > at || time.abs_diff(at) > dod::MAX_CONTAINMENT_AGE_SECS)
            || self.source.verified_export().confirm().is_err()
        {
            return Err(denied(
                "DoD-Quelle, Dispatcher-Epoche oder Aktualität nicht mehr bestätigt.",
            ));
        }
        Ok(())
    }
}

/// Shows the end of a right under `key`, without a date if it has no end.
fn show_end(view: &mut Value, key: &str, end_unix: i64) {
    let end = shown_end(end_unix);
    view[key] = json!(end);
    view["until_revoked"] = json!(end.is_none());
}

fn grant_view(grant: &Grant) -> Value {
    let mut view = json!(grant);
    show_end(&mut view, "expires_unix", grant.expires_unix);
    view
}

fn status(session: &Session<'_>, locked: &Locked<'_>, frame: Option<&Frame>) -> Result<Value> {
    let (home, profile) = (&session.home, session.target.profile_name());
    let Some(a) = &locked.current.assignment else {
        return Ok(json!({
            "state":"disabled", "revision":locked.current.revision,
            "available_processors":processor::offered(home, profile, &[]),
        }));
    };
    if a.principal != locked.principal {
        return Ok(
            json!({"state":"different_primary_or_stale", "revision":locked.current.revision}),
        );
    }
    let at = now();
    let stored = a.processor().map(std::slice::from_ref).unwrap_or_default();
    let grant = a
        .grant
        .as_ref()
        .filter(|g| g.expires_unix > at && a.expires_unix > at);
    let mut view = json!({
        "state": if a.expires_unix <= at { "expired" } else if grant.is_some() {
            "configured_recheck_required"
        } else { "assigned_without_active_grant" },
        "revision": locked.current.revision, "assignment_revision":a.revision,
        "principal": a.principal, "source":a.source,
        "expires_unix": shown_end(a.expires_unix), "until_revoked": a.permanent(),
        "grant":grant.map(grant_view), "destination":processor::destination(a.processor()),
        "processing":a.processor()
            .map(|chosen| processor::described(home, profile, chosen, grant)),
        "available_processors":processor::offered(home, profile, stored),
        "defense_authority":false,
        "learning": grant.filter(|g| g.learn).and_then(|_|frame)
            .and_then(|frame|preferences::retained(a,frame,at).ok())
            .map(|rows| rows.into_iter().map(assessment::Decision::view).collect::<Vec<_>>()),
        "analysis":a.execution,
        "analysis_job":a.execution.as_ref().map(|execution|
            execution.reconcile(session).unwrap_or_else(|_| json!({"state":"unknown", "automatic_retry":false}))),
        "evidence":custody::summary(locked),
        "checks":delegation::status(locked),
    });
    if let Some(terms) = &a.terms {
        let unknown = || json!({"state":"unknown"});
        view["terms"] = json!(terms);
        view["usage"] = locked.usage(at).unwrap_or_else(|_| unknown());
        let optional = Charge::Contact {
            severity: terms.policy.contact.severity_floor,
        };
        view["contact_open"] = match locked.room(&optional, at) {
            Ok(()) => json!(grant.is_some_and(|g| g.has(Duty::Notify))),
            Err(HostError::Storage(_)) => unknown(),
            Err(_) => json!(false),
        };
    }
    Ok(view)
}

fn severity(value: DodSeverity) -> ImpactSeverity {
    match value {
        DodSeverity::Info => ImpactSeverity::Info,
        DodSeverity::Low => ImpactSeverity::Low,
        DodSeverity::Medium => ImpactSeverity::Medium,
        DodSeverity::High => ImpactSeverity::High,
        DodSeverity::Critical => ImpactSeverity::Critical,
    }
}

/// None keeps the assignment at exactly the one requested rule.
fn terms(session: &Session<'_>, args: &DodAssignmentTerms, rule: &str) -> Result<Option<Terms>> {
    if !args.requested() {
        return Ok(None);
    }
    let quiet = match (&args.quiet_zone, args.quiet_from, args.quiet_until) {
        (None, None, None) => None,
        (Some(zone), Some(from_minute), Some(until_minute)) => Some(AssistantQuietHours {
            time_zone: zone.clone(),
            from_minute,
            until_minute,
        }),
        _ => return Err(denied("Ruhezeiten benötigen Zeitzone, Beginn und Ende.")),
    };
    let mut rules = vec![rule.to_owned()];
    rules.extend(args.also_rule.iter().cloned());
    let scope = AssistantDefenseScope {
        rules,
        classes: args.class.clone(),
        sources: args.source.clone(),
    };
    let policy = AssistantDefensePolicy {
        cadence_secs: args.cadence_secs.unwrap_or(3600),
        max_runs: args.max_runs.unwrap_or(24),
        max_tokens: args.max_tokens.unwrap_or(0),
        concurrency: args.concurrency.unwrap_or(1),
        contact: AssistantDefenseContact {
            quiet,
            min_interval_secs: args.min_interval_secs.unwrap_or(3600),
            severity_floor: args.severity_floor.map_or(ImpactSeverity::Medium, severity),
        },
        retain_secs: args.retain_secs,
    };
    let mut terms = Terms::new(scope, policy)?;
    if let Some(name) = &args.processor {
        if terms.policy.max_tokens == 0 {
            return Err(denied(
                "Ein Modell für Sicherheitsbewertungen benötigt --max-tokens über 0.",
            ));
        }
        let profile = session.target.profile_name();
        terms.processor = Some(processor::chosen(&session.home, profile, name)?);
        if !terms.valid() {
            return Err(HostError::Revoked);
        }
    }
    Ok(Some(terms))
}

/// The next state with another use of one stored decision. What was learned
/// from a forgotten or ignored one goes with it.
fn used(locked: &Locked<'_>, receipt: &str, usage: DodDecisionUse, at: i64) -> Result<State> {
    let mut next = locked.current.revised()?;
    let prior = next
        .edit(&locked.principal)?
        .decisions
        .iter()
        .find(|d| d.receipt.request.request_id == receipt)
        .cloned()
        .ok_or(HostError::NotFound)?;
    if matches!(usage, DodDecisionUse::Forget | DodDecisionUse::Ignore) {
        next.preferences
            .withdraw(&prior, usage == DodDecisionUse::Forget)?;
    }
    let a = next.edit(&locked.principal)?;
    assessment::adjust(a, &locked.principal, receipt, usage, at)?;
    Ok(next)
}

fn change(
    session: &Session<'_>,
    locked: Locked<'_>,
    action: &Action,
    frame: Option<&Frame>,
) -> Result<Value> {
    let at = now();
    let current = &locked.current;
    let (next, purpose, review) = match action {
        Action::Assign {
            expires_at,
            terms: limits,
            review,
        } => {
            let frame = frame.ok_or(HostError::Revoked)?;
            let source = frame.installation()?;
            frame.revalidate(&source)?;
            let limits = terms(session, limits, &locked.rule)?;
            let end = expires_at
                .as_deref()
                .map_or_else(|| Ok(unlimited()), |value| expiry(value, at))?;
            let next = current.assigned(&locked.renewed(), source, limits, end)?;
            if let Some(other) = locked.conflict(&next)? {
                return Err(other.occupied());
            }
            (next, "assign", review)
        }
        Action::Grant {
            expires_at,
            orient,
            recommend,
            analyze,
            recover,
            learn,
            notify,
            correlate,
            diagnose,
            chat_evidence,
            custody,
            review,
        } => {
            let assignment = current.current(&locked.principal)?;
            frame
                .ok_or(HostError::Revoked)?
                .revalidate(&assignment.source)?;
            let duties: Vec<Duty> = [
                (*orient, Duty::Orient),
                (*recommend, Duty::Recommend),
                (*analyze, Duty::Analyze),
                (*recover, Duty::Recover),
                (*learn, Duty::Learn),
                (*notify, Duty::Notify),
                (*correlate, Duty::Correlate),
                (*diagnose, Duty::Diagnose),
                (*chat_evidence, Duty::ChatEvidence),
                (*custody, Duty::Custody),
            ]
            .into_iter()
            .filter_map(|(selected, duty)| selected.then_some(duty))
            .collect();
            // Exactly the end of the assignment, so that the preview and its
            // confirmation name the same one.
            let end = expires_at
                .as_deref()
                .map_or(Ok(assignment.expires_unix), |value| expiry(value, at))?;
            let next = current.granted(&locked.principal, &duties, end, at)?;
            (next, "grant_read", review)
        }
        Action::Revoke(review) => (current.revoked(&locked.principal)?, "revoke", review),
        Action::Forget(review) => {
            let mut next = current.revised()?;
            let decisions = std::mem::take(&mut next.edit(&locked.principal)?.decisions);
            for decision in &decisions {
                next.preferences.withdraw(decision, true)?;
            }
            next.preferences.reset();
            (next, "forget", review)
        }
        Action::Decision {
            receipt,
            usage,
            review,
        } => {
            let next = used(&locked, receipt, *usage, at)?;
            return commit(
                &locked,
                next,
                "decision_usage",
                review,
                json!({"request_id":receipt, "usage":usage, "authority_changed":false}),
            );
        }
        Action::Unassign(review) => (current.unassigned(&locked.principal)?, "unassign", review),
        _ => return Err(HostError::Revoked),
    };
    let mut view = json!({
        "primary_already_set":locked.current.assignment.is_some(),
        "assignment_revision": next.assignment.as_ref().map(|a| a.revision),
        "assignment_expires_unix":
            next.assignment.as_ref().and_then(|a| shown_end(a.expires_unix)),
        "assignment_until_revoked": next.assignment.as_ref().map(Assignment::permanent),
        "source":next.assignment.as_ref().map(|a| &a.source),
        "grant":next.assignment.as_ref().and_then(|a| a.grant.as_ref()).map(grant_view),
        "decision_history_cleared":true,
    });
    if let Some(terms) = next.assignment.as_ref().and_then(|a| a.terms.as_ref()) {
        view["terms"] = json!(terms);
    }
    // Part of the confirmation, so that a changed route needs a new preview.
    if matches!(purpose, "assign" | "grant_read")
        && let Some(assignment) = &next.assignment
        && let Some(chosen) = assignment.processor()
    {
        let profile = session.target.profile_name();
        let grant = assignment.grant.as_ref();
        view["processing"] = processor::described(&session.home, profile, chosen, grant);
    }
    commit(&locked, next, purpose, review, view)
}

/// The review token binds the exact before/after state and the current
/// principal. It is not a bearer grant and never enters DoD or its audit. It
/// also ends with its time window, a right until revoked has no other end.
fn commit(
    locked: &Locked<'_>,
    next: State,
    purpose: &str,
    review: &DodReview,
    details: Value,
) -> Result<Value> {
    let at = now();
    let token = |slot: i64| {
        digest(&(
            "harw.dod.owner-review.v2",
            slot,
            purpose,
            &locked.principal,
            &locked.current,
            &next,
            &details,
        ))
    };
    // Only these two decide where a later `orient` may send its summary.
    let chosen = matches!(purpose, "assign" | "grant_read")
        .then(|| next.assignment.as_ref().and_then(Assignment::processor))
        .flatten();
    let mut out = json!({
        "action":purpose, "principal":locked.principal, "revision":next.revision,
        "details":details, "destination":processor::destination(chosen),
        "defense_authority":false,
    });
    // Only the two analyses start work of their own. The counters stay out
    // of the token, a full budget refuses the unchanged preview as well.
    let run = matches!(purpose, "analyze_metadata" | "analyze_evidence").then(|| Charge::Run {
        tokens: 0,
        until: now().saturating_add(ANALYSIS_SECS),
    });
    if let Some(confirm) = &review.confirm {
        if !confirms(confirm, at, token)? {
            return Err(denied("Die DoD-Vorschau ist nicht mehr aktuell."));
        }
        if let Some(run) = &run {
            locked.charge(run, now())?;
        }
        locked.store(&next)?;
        out["state"] = json!("committed");
    } else {
        if let Some(run) = &run {
            locked.room(run, now())?;
        }
        out["state"] = json!("preview");
        out["confirm"] = json!(token(at.div_euclid(WINDOW_SECS))?);
        out["confirm_until_unix"] = json!(horizon(at));
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
