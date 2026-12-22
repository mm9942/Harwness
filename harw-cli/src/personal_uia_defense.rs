//! Optional local, rule-scoped DoD assistance. Only the authenticated owner
//! enters this path. No assistant tool, remote caller, incident text or learned
//! preference can turn it into an operator answer, service change or signature.

mod analysis;
mod assessment;
mod preferences;
mod projection;
pub(crate) use projection::{AssignedSource, Reader as AssignedReader};
mod state;

use std::path::PathBuf;
use std::sync::Arc;

use harw_dod_client::FindingsCursor;
use harw_ops::dod_assignment::{
    CurrentDodReadGrant, DodAssignmentPolicy, DodAssignmentScope, DodAssignmentSource,
    DodIncidentRef, DodReadAssignment, DodReadDuty, valid_rule,
};
use harw_protocol::dod::{self, Snapshot};
use harw_runtime::dod_watch::DodSystemSource;
use harw_session_host::HostError;
use harw_types::{ContentDigest, DeviceId, FindingId};
use serde::Serialize;
use serde_json::{Value, json};
use time::OffsetDateTime;
use tokio::runtime::Runtime;

use crate::{
    cli::{
        DodAssistantAction as Action, DodAssistantArgs, DodDecisionUse, DodOccurrence,
        DodPreferenceAction as Preference, DodReview, GlobalArgs,
    },
    dod_cmd::{EXIT_OK, EXIT_REFUSED, Outcome},
    personal_uia_grant::Target,
};
use assessment::Evidence;
use state::{Assignment, Grant, Installation, Locked, State, expiry, now, with_locked};

type Result<T> = std::result::Result<T, HostError>;

fn denied(reason: &str) -> HostError {
    HostError::Denied(reason.into())
}

fn digest(payload: &impl Serialize) -> Result<ContentDigest> {
    serde_json::to_vec(payload)
        .map(|bytes| ContentDigest::of(&bytes))
        .map_err(|_| denied("DoD-Prüfdaten sind ungültig."))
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

struct Session<'a> {
    global: &'a GlobalArgs,
    args: &'a DodAssistantArgs,
    home: PathBuf,
    target: Arc<Target>,
    runtime: Runtime,
}

impl<'a> Session<'a> {
    fn open(global: &'a GlobalArgs, args: &'a DodAssistantArgs) -> Result<Self> {
        if !valid_rule(&args.rule) {
            return Err(denied("Eine eindeutige Regel ist erforderlich."));
        }
        let home = crate::home::resolve_home(global.home.clone())
            .map_err(|_| denied("Harw-Verzeichnis nicht auflösbar."))?;
        let device = DeviceId::try_from_str(&args.owner_device)
            .map_err(|_| denied("Ungültiges Owner-Gerät."))?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let target = runtime
            .block_on(Target::open(&home, &device, Some(&args.instance)))
            .map_err(HostError::Denied)?;
        let session = Self {
            global,
            args,
            home,
            target: Arc::new(target),
            runtime,
        };
        session.locked(|_| Ok(()))?;
        Ok(session)
    }

    fn locked<T>(&self, check: impl FnOnce(Locked<'_>) -> Result<T>) -> Result<T> {
        let active = harw_home::active_profile_name(&self.home);
        let withdrawal = matches!(
            &self.args.action,
            Action::Forget(_)
                | Action::Unassign(_)
                | Action::Revoke(_)
                | Action::Decision {
                    usage: DodDecisionUse::Forget,
                    ..
                }
                | Action::Preferences {
                    action: Preference::Disable(_) | Preference::Clear(_)
                }
        );
        if (!withdrawal && !self.target.record().is_active())
            || self.target.profile_name() != active
            || self
                .global
                .profile
                .as_deref()
                .is_some_and(|name| name != active)
            || !crate::personal_uia_lifecycle::hosted_here(&self.home, self.target.record())
        {
            return Err(HostError::Revoked);
        }
        with_locked(&self.target, &self.args.rule, check)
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
                    change(locked, &self.args.action, Some(&frame))
                })
            }
            Action::Assign { .. } | Action::Grant { .. } => {
                let frame = self.frame(None)?;
                self.locked(|locked| change(locked, &self.args.action, Some(&frame)))
            }
            Action::Revoke(_)
            | Action::Unassign(_)
            | Action::Forget(_)
            | Action::Decision { .. } => {
                self.locked(|locked| change(locked, &self.args.action, None))
            }
            Action::Analyze { occurrence, review } => analysis::run(self, occurrence, review),
            Action::Observe(occurrence)
            | Action::Orient(occurrence)
            | Action::Recommend(occurrence)
            | Action::Recover(occurrence)
            | Action::Learn { occurrence, .. } => {
                let (state, frame, evidence) = self.acquire(occurrence)?;
                self.locked(|locked| {
                    let assignment = self.require(&locked, &state)?;
                    frame.revalidate(&assignment.source)?;
                    assessment::present(&locked, &self.args.action, &frame, &evidence)
                })
            }
        }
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
        let snapshot = self
            .runtime
            .block_on(crate::dod_operator_cmd::assigned_snapshot(
                self.global,
                receipt,
            ))
            .map_err(HostError::Denied)?;
        let frame = Frame { source, snapshot };
        frame.revalidate(&frame.installation()?)?;
        Ok(frame)
    }

    fn require<'s>(&self, locked: &'s Locked<'_>, expected: &State) -> Result<&'s Assignment> {
        if locked.current != *expected {
            return Err(HostError::Revoked);
        }
        let assignment = locked.current.current(&locked.principal)?;
        assignment.authorize(&locked.principal, &self.args.action, now())?;
        Ok(assignment)
    }

    fn acquire(&self, occurrence: &DodOccurrence) -> Result<(State, Frame, Evidence)> {
        let incident = exact_incident(occurrence)?;
        // Fence the owner and grant before contacting the observer at all.
        let (state, policy) = self.locked(|locked| {
            let a = self.require(&locked, &locked.current)?;
            let duty = if matches!(self.args.action, Action::Observe(_)) {
                DodReadDuty::Monitor
            } else {
                DodReadDuty::Orient
            };
            let policy = a.policy(duty)?;
            Ok((locked.current, policy))
        })?;
        let frame = match &self.args.action {
            Action::Learn { receipt, .. }
            | Action::Preferences {
                action: Preference::Record { receipt, .. },
            } => self.frame(Some(receipt.clone()))?,
            Action::Recommend(_) => self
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
        let evidence = Evidence::project(&frame, observation)?;
        Ok((state, frame, evidence))
    }
}

impl Assignment {
    fn policy(&self, duty: DodReadDuty) -> Result<DodAssignmentPolicy> {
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
            rule: self.principal.rule.clone(),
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

fn status(session: &Session<'_>, locked: &Locked<'_>, frame: Option<&Frame>) -> Result<Value> {
    let Some(a) = &locked.current.assignment else {
        return Ok(json!({"state":"disabled", "revision":locked.current.revision}));
    };
    if a.principal != locked.principal {
        return Ok(
            json!({"state":"different_primary_or_stale", "revision":locked.current.revision}),
        );
    }
    let at = now();
    let grant = a
        .grant
        .as_ref()
        .filter(|g| g.expires_unix > at && a.expires_unix > at);
    Ok(json!({
        "state": if a.expires_unix <= at { "expired" } else if grant.is_some() {
            "configured_recheck_required"
        } else { "assigned_without_active_grant" },
        "revision": locked.current.revision, "assignment_revision":a.revision,
        "principal": a.principal, "source":a.source, "expires_unix": a.expires_unix,
        "grant":grant, "destination":"local_only", "defense_authority":false,
        "learning": grant.filter(|g| g.learn).and_then(|_|frame).and_then(|frame|preferences::retained(a,frame,at).ok()),
        "analysis":a.execution,
        "analysis_job":a.execution.as_ref().map(|execution|
            execution.reconcile(session).unwrap_or_else(|_| json!({"state":"unknown", "automatic_retry":false}))),
    }))
}

fn change(locked: Locked<'_>, action: &Action, frame: Option<&Frame>) -> Result<Value> {
    let at = now();
    let revision = locked.current.next_revision()?;
    let mut next = locked.current.clone();
    next.revision = revision.get();
    let (purpose, review) = match action {
        Action::Assign { expires_at, review } => {
            let frame = frame.ok_or(HostError::Revoked)?;
            let source = frame.installation()?;
            frame.revalidate(&source)?;
            next.preferences.reset();
            next.assignment = Some(Assignment {
                principal: locked.principal.clone(),
                source,
                revision,
                expires_unix: expiry(expires_at, at)?,
                grant: None,
                decisions: Vec::new(),
                execution: None,
            });
            ("assign", review)
        }
        Action::Grant {
            expires_at,
            orient,
            recommend,
            analyze,
            recover,
            learn,
            review,
        } => {
            let current = locked.current.current(&locked.principal)?;
            frame
                .ok_or(HostError::Revoked)?
                .revalidate(&current.source)?;
            let expires_unix = expiry(expires_at, at)?;
            if expires_unix > current.expires_unix {
                return Err(HostError::Revoked);
            }
            next.preferences.reset();
            let a = next.edit(&locked.principal)?;
            a.grant = Some(Grant {
                revision,
                expires_unix,
                orient: *orient,
                recommend: *recommend,
                analyze: *analyze,
                recover: *recover,
                learn: *learn,
            });
            // A new retention grant must never silently renew previous lessons.
            a.decisions.clear();
            ("grant_read", review)
        }
        Action::Revoke(review) => {
            next.preferences.reset();
            let a = next.edit(&locked.principal)?;
            a.grant = None;
            a.decisions.clear();
            ("revoke", review)
        }
        Action::Forget(review) => {
            let decisions = std::mem::take(&mut next.edit(&locked.principal)?.decisions);
            for decision in &decisions {
                next.preferences.withdraw(decision, true)?;
            }
            next.preferences.reset();
            ("forget", review)
        }
        Action::Decision {
            receipt,
            usage,
            review,
        } => {
            let prior = next
                .edit(&locked.principal)?
                .decisions
                .iter()
                .find(|d| d.receipt.request.request_id == *receipt)
                .cloned()
                .ok_or(HostError::NotFound)?;
            if matches!(usage, DodDecisionUse::Forget | DodDecisionUse::Ignore) {
                next.preferences
                    .withdraw(&prior, *usage == DodDecisionUse::Forget)?;
            }
            let a = next.edit(&locked.principal)?;
            assessment::adjust(a, &locked.principal, receipt, *usage, at)?;
            return commit(
                &locked,
                next,
                "decision_usage",
                review,
                json!({"request_id":receipt, "usage":usage, "authority_changed":false}),
            );
        }
        Action::Unassign(review) => {
            next.edit(&locked.principal)?;
            next.preferences.reset();
            next.assignment = None;
            ("unassign", review)
        }
        _ => return Err(HostError::Revoked),
    };
    let view = json!({
        "primary_already_set":locked.current.assignment.is_some(),
        "assignment_revision": next.assignment.as_ref().map(|a| a.revision),
        "assignment_expires_unix": next.assignment.as_ref().map(|a| a.expires_unix),
        "source":next.assignment.as_ref().map(|a| &a.source),
        "grant":next.assignment.as_ref().and_then(|a| a.grant.as_ref()),
        "decision_history_cleared":true,
    });
    commit(&locked, next, purpose, review, view)
}

/// The review token binds the exact before/after state and the current
/// principal. It is not a bearer grant and never enters DoD or its audit.
fn commit(
    locked: &Locked<'_>,
    next: State,
    purpose: &str,
    review: &DodReview,
    details: Value,
) -> Result<Value> {
    let token = digest(&(
        "harw.dod.owner-review.v1",
        purpose,
        &locked.principal,
        &locked.current,
        &next,
        &details,
    ))?;
    let mut out = json!({
        "action":purpose, "principal":locked.principal, "revision":next.revision,
        "details":details, "destination":"local_only", "defense_authority":false,
    });
    if let Some(confirm) = &review.confirm {
        if confirm != &token.to_string() {
            return Err(denied("Die DoD-Vorschau ist nicht mehr aktuell."));
        }
        locked.store(&next)?;
        out["state"] = json!("committed");
    } else {
        out["state"] = json!("preview");
        out["confirm"] = json!(token);
    }
    Ok(out)
}

#[cfg(test)]
mod tests;
