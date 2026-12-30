//! Durable, actor-bound, single-consumption approval records.
//!
//! Approval requests are stored separately from high-volume transcript JSONL
//! so a response can use a lock-protected read/check/write transition. A
//! request can be resolved exactly once by the same trusted actor recorded at
//! issuance; duplicate callbacks and a different channel peer are rejected.
//!
//! Sowohl Ausstellung als auch Auflösung einer Anfrage syncen neben der
//! Datei auch ihr Elternverzeichnis: eine verlorene Genehmigung ist
//! ärgerlich, eine verlorene Ablehnung, die den vorherigen Zustand
//! zurückfallen lässt, ist ein Sicherheitsproblem.
//!
//! # C-APPR (W3): Serveruhr, TTL, Leser
//! - [`ApprovalStore::resolve`] nimmt keine Client-Zeit mehr entgegen, sondern
//!   eine [`Clock`] (F-122); `resolved_at` ist immer `clock.now()`.
//! - Jede Anfrage lebt höchstens [`ApprovalStore::ttl`] ab `issued_at`
//!   (Default [`DEFAULT_APPROVAL_TTL`]). Eine abgelaufene Anfrage ist nicht
//!   mehr auflösbar ([`SessionStoreError::ApprovalExpired`]) und erscheint
//!   nicht in [`ApprovalStore::pending_all`].
//! - [`ApprovalStore::resolution`] ist der Leser für pausierte Turns
//!   (TUI-Polling, G-011): fehlend → `None`, defekt → `Err` (fail-closed).
//! - [`ApprovalStore::pending_all`] listet offene Anfragen über alle Sessions;
//!   defekte Einträge werden mit `tracing::warn!` übersprungen.
//!
//! `ApprovalRecord::actor` ist der bei Ausstellung gebundene *Beantworter*,
//! nicht der Anfragende. Eine Selbstgenehmigungsprüfung (Anfragender ==
//! Beantworter) ist ohne neues Feld nicht möglich (Folgearbeit).
//!
//! # Isolierte Teile
//! Anfragen einer an einen Teil gebundenen Session liegen unter
//! `<root>/.isolated/<PartId>/approvals` (siehe [`crate::session_route`]).
//! Zugriffe mit Session-ID finden sie von selbst; [`ApprovalStore::pending_all`]
//! zeigt nur gewöhnliche Sessions, [`ApprovalStore::pending_all_in_part`] nur
//! einen Teil.
//!
//! # Nebenläufigkeit
//! `ApprovalStore` ist zustandslos bis auf Pfad und TTL (`Send + Sync`).
//! `resolve` serialisiert über einen `fs4`-Dateilock je Session;
//! `resolution` und `pending_all` lesen ohne Lock, weil `.resolved.json`
//! ausschließlich per atomarem `persist()` erscheint.
//!
//! # Examples
//! ```rust,no_run
//! use harw_session_store::ApprovalStore;
//! use harw_types::SystemClock;
//!
//! let store = ApprovalStore::new(std::path::Path::new("/tmp/harw-home"));
//! let open = store.pending_all(50, &SystemClock)?;
//! assert!(open.len() <= 50);
//! # Ok::<(), harw_session_store::SessionStoreError>(())
//! ```

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use fs4::FileExt;
#[cfg(unix)]
use harw_fsutil::OpenMode;
use harw_types::{
    APPROVAL_TIMEOUT_REASON, ApprovalActor, Clock, ContentDigest, ItemId, Principal, PrincipalKind,
    ReviewDecision, SessionId, TenantId,
    ToolCallId,
};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use crate::error::{SessionStoreError, SessionStoreResult};
use crate::session_route::{self, PartId, part_sessions_root, shown_path, temp_file_in};

/// Default lifetime of an approval request, measured from `issued_at`.
///
/// # Description
/// 30 Minuten (Orchestrator-Entscheidung C-APPR). Danach ist die Anfrage
/// nicht mehr auflösbar; der pausierte Turn muss neu fragen.
pub const DEFAULT_APPROVAL_TTL: SignedDuration = SignedDuration::from_mins(30);

/// Directory of all approval state below a sessions root or a part.
pub(crate) const APPROVALS_DIR: &str = "approvals";

// Dateinamen-Suffixe für den Scan in `pending_all`; müssen zu den
// `with_extension`-Werten in `pending_path`/`resolved_path` passen.
const PENDING_SUFFIX: &str = ".pending.json";
const RESOLVED_SUFFIX: &str = ".resolved.json";

/// Immutable authorization captured before an approval prompt reaches a
/// channel. `actor` must match byte-for-byte when the response is consumed.
///
/// `tenant` ist der Mandant der auslösenden Sitzung (bzw. des durablen Jobs),
/// falls bekannt. Mandantengebundene Leser filtern damit nach der Regel von
/// `OpContext::tenant_admits` (ein Datensatz ohne Mandant ist für einen
/// Aufrufer mit Scope unsichtbar). Das Feld fehlt in der JSON-Form, solange
/// es `None` ist — Altdatensätze laden unverändert und ein neu geschriebener
/// Datensatz ohne Mandant ist byte-gleich mit dem alten Format.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalRecord {
    pub request: ItemId,
    pub session: SessionId,
    pub call_id: ToolCallId,
    pub actor: ApprovalActor,
    pub issued_at: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<TenantId>,
}

/// Terminal, audit-friendly result of consuming an approval request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovalResolutionRecord {
    pub request: ItemId,
    pub session: SessionId,
    pub call_id: ToolCallId,
    pub actor: ApprovalActor,
    pub decision: ReviewDecision,
    pub comment: Option<String>,
    pub resolved_at: Timestamp,
    /// Mandant der aufgelösten Anfrage, übernommen aus [`ApprovalRecord::tenant`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tenant: Option<TenantId>,
}

impl ApprovalResolutionRecord {
    /// The canonical timeout rejection retains the request's bound actor.
    #[must_use]
    pub fn is_timeout(&self) -> bool {
        self.decision == ReviewDecision::Rejected
            && self.comment.as_deref() == Some(APPROVAL_TIMEOUT_REASON)
    }
}

/// The actor authorized by the host and the exact durable wire payload it reviewed.
pub struct HostedApprovalResponse<'a> {
    pub actor: &'a ApprovalActor,
    pub payload: &'a serde_json::Value,
}

mod patch;
pub use patch::PendingPatch;

enum ResolutionCheck<'a> {
    BoundActor(&'a ApprovalActor),
    AnyActor(&'a ApprovalActor),
    HostedResponse {
        deadline: Timestamp,
        expected: HostedApprovalResponse<'a>,
        human: Option<(&'a Principal, &'a TenantId)>,
        patch: Option<&'a PendingPatch>,
    },
    HostDeadline {
        deadline: Timestamp,
        payload: &'a serde_json::Value,
    },
}

// A transcript, never a deserializable Principal. Stored atomically inside
// the decision so a crash cannot promote a legacy approval with a sidecar.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct HumanWitness {
    human: serde_json::Value,
    expires: Timestamp,
    digest: ContentDigest,
}

impl HumanWitness {
    fn bind(
        human: serde_json::Value, expires: Timestamp, record: &ApprovalRecord,
        resolution: &ApprovalResolutionRecord, payload: &serde_json::Value,
    ) -> SessionStoreResult<Self> {
        let bytes = serde_json::to_vec(&("harw.hosted.human/v1", &human, expires,
            record, resolution, payload))?;
        Ok(Self { human, expires, digest: ContentDigest::of(&bytes) })
    }
}

/// Expected facts supplied by the session owner, never by model arguments.
/// The job owner must separately bind the wire operation to its frozen effect.
pub struct HostedJobReview<'a> {
    pub session: &'a SessionId,
    pub call: &'a ToolCallId,
    pub request: &'a ItemId,
    pub payload: &'a serde_json::Value,
    pub scope: &'a harw_job_core::JobScope,
    pub actor: &'a Principal,
    pub reviewer: &'a ApprovalActor,
    pub reviewer_principal: &'a Principal,
}

/// Per-session file store for approval state.
///
/// # Concurrency
/// `Send + Sync`; see the module docs for the locking model.
#[derive(Debug, Clone)]
pub struct ApprovalStore {
    /// The directory given at construction, against which sessions are routed.
    base: PathBuf,
    /// `<base>/approvals`: the ordinary sessions.
    root: PathBuf,
    ttl: SignedDuration,
}

fn hosted_review_request(payload: &serde_json::Value)
    -> Option<harw_types::hosted_work_review::ReviewPurpose> {
    let kind = &payload["kind"];
    if kind["kind"] != "dynamic_tool" || kind["tool_name"] != "work_driver.enqueue" {
        return None;
    }
    Some(harw_types::hosted_work_review::HostedReview::from_arguments(&kind["arguments"])?.purpose)
}

impl ApprovalStore {
    /// Check the authenticated human witness from the original hosted
    /// response. This authorizes no job or later turn by itself.
    #[must_use]
    pub fn witnessed_history_review(
        &self, response: &ApprovalResolutionRecord, payload: &serde_json::Value, clock: &dyn Clock,
    ) -> bool {
        self.review_witness(response, payload, clock,
            harw_types::hosted_work_review::ReviewPurpose::ReviewCommandHistoryV1).is_some()
    }

    /// The encoding purpose has its own exact human witness check. A
    /// history approval cannot supply this proof even if the digests match.
    #[must_use]
    pub fn witnessed_command_evidence(
        &self, response: &ApprovalResolutionRecord, payload: &serde_json::Value, clock: &dyn Clock,
    ) -> bool {
        self.review_witness(response, payload, clock,
            harw_types::hosted_work_review::ReviewPurpose::EncodeCommandEvidenceV1).is_some()
    }

    /// Distinct original human witnesses for the two local history sources.
    #[must_use]
    pub fn witnessed_goal_history(&self,response:&ApprovalResolutionRecord,payload:&serde_json::Value,clock:&dyn Clock)->bool {
        self.review_witness(response,payload,clock,
            harw_types::hosted_work_review::ReviewPurpose::EncodeGoalHistoryV1).is_some()
    }

    #[must_use]
    pub fn witnessed_plan_history(&self,response:&ApprovalResolutionRecord,payload:&serde_json::Value,clock:&dyn Clock)->bool {
        self.review_witness(response,payload,clock,
            harw_types::hosted_work_review::ReviewPurpose::EncodePlanHistoryV1).is_some()
    }

    fn review_witness(
        &self, response: &ApprovalResolutionRecord, payload: &serde_json::Value, clock: &dyn Clock,
        purpose: harw_types::hosted_work_review::ReviewPurpose,
    ) -> Option<()> {
        let session = &response.session;
        let request = &response.request;
        let ApprovalActor::Operator { id } = &response.actor else { return None };
        if hosted_review_request(payload) != Some(purpose) || response.decision != ReviewDecision::Approved
            || response.tenant.is_none() || id.trim().is_empty()
            || payload["id"].as_str()? != request.as_str()
        { return None; }
        let _lock = self.lock_session(session).ok()?;
        let record = self.pending(session, request).ok()?;
        let bytes = read_pending(&self.resolved_path(session, request).ok()?).ok()?;
        #[derive(Deserialize)]
        struct Decision {
            #[serde(flatten)]
            response: ApprovalResolutionRecord,
            hosted_human_v1: HumanWitness,
        }
        let saved: Decision = serde_json::from_slice(&bytes).ok()?;
        let witness = saved.hosted_human_v1;
        let deadline: Timestamp = serde_json::from_value(payload["timeout_at"].clone()).ok()?;
        let now = clock.now();
        if saved.response != *response || record.session != *session || record.request != *request
            || response.actor != record.actor || response.call_id != record.call_id
            || response.tenant != record.tenant || response.resolved_at < record.issued_at
            || now < response.resolved_at || now >= witness.expires || now >= deadline
            || now >= record.issued_at.checked_add(self.ttl).ok()?
            || witness.human["kind"] != "human" || witness.human["id"].as_str()? != id.as_str()
            || !matches!(witness.human["tier"].as_str()?, "operator" | "maintainer" | "owner")
            || !self.is_hosted_turn(session, request).ok()?
            || self.payload(session, request).ok()?? != *payload
        { return None; }
        let expected = HumanWitness::bind(witness.human, witness.expires, &record, response, payload).ok()?;
        (expected.digest == witness.digest).then_some(())
    }

    /// Creates a store under `<root>/approvals` with [`DEFAULT_APPROVAL_TTL`].
    ///
    /// # Arguments
    /// - `root` (`&Path`): harness home; no file is opened yet.
    #[must_use]
    pub fn new(root: &Path) -> Self {
        Self::with_ttl(root, DEFAULT_APPROVAL_TTL)
    }

    /// Creates a store under `<root>/approvals` with an explicit request TTL.
    ///
    /// # Description
    /// `ttl` wird gegen `issued_at` jeder Anfrage geprüft. Ein TTL `<= 0`
    /// lässt jede Anfrage sofort ablaufen (fail-closed), statt sie ewig
    /// gültig zu machen.
    ///
    /// # Arguments
    /// - `root` (`&Path`): harness home.
    /// - `ttl` (`SignedDuration`): lifetime of a request from `issued_at`.
    ///
    /// # Examples
    /// ```rust,no_run
    /// use harw_session_store::ApprovalStore;
    ///
    /// let store = ApprovalStore::with_ttl(
    ///     std::path::Path::new("/tmp/harw-home"),
    ///     jiff::SignedDuration::from_mins(5),
    /// );
    /// assert_eq!(store.ttl(), jiff::SignedDuration::from_mins(5));
    /// ```
    #[must_use]
    pub fn with_ttl(root: &Path, ttl: SignedDuration) -> Self {
        Self {
            base: root.to_path_buf(),
            root: root.join(APPROVALS_DIR),
            ttl,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Returns the configured request TTL.
    #[must_use]
    pub fn ttl(&self) -> SignedDuration {
        self.ttl
    }

    /// Durably issues a request. Reusing an existing request id is rejected;
    /// callers must create a fresh `ItemId` rather than silently overwriting
    /// authority for an old prompt.
    pub fn issue(&self, record: &ApprovalRecord) -> SessionStoreResult<()> {
        let path = self.pending_path(&record.session, &record.request)?;
        let parent = path.parent().ok_or_else(|| {
            SessionStoreError::Io(std::io::Error::other("approval path has no parent"))
        })?;
        std::fs::create_dir_all(parent)?;
        let bytes = serde_json::to_vec(record)?;
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                return Err(SessionStoreError::ApprovalAlreadyExists {
                    session: record.session.clone(),
                    request: record.request.clone(),
                });
            }
            Err(error) => return Err(SessionStoreError::Io(error)),
        };
        file.write_all(&bytes)?;
        file.sync_all()?;
        // Das Elternverzeichnis wird gesynct, weil `create_new` nur die neue
        // Datei selbst sichert, nicht ihren Verzeichniseintrag. Bliebe dieser
        // Eintrag nach einem Stromausfall im Cache stehen, könnte ein
        // zweiter `issue()`-Aufruf für dieselbe Request-ID unbemerkt eine
        // zweite Autorisierung mit abweichendem Actor anlegen, statt korrekt
        // mit `ApprovalAlreadyExists` abgewiesen zu werden.
        sync_parent_directory(parent)?;
        Ok(())
    }

    /// Atomically consumes a pending request using the server clock.
    ///
    /// # Description
    /// Der Lock deckt ab: Prüfung des Pending-Datensatzes, Actor-Identität,
    /// TTL gegen `clock.now()`, Erkennung einer früheren Entscheidung und das
    /// durable Schreiben der Auflösung. `resolved_at` ist immer
    /// `clock.now()` — nie ein vom Client gelieferter Wert (F-122).
    /// Reihenfolge der Prüfungen: bereits aufgelöst → nicht gefunden →
    /// Actor → TTL, damit ein fremder Actor nichts über den TTL-Zustand
    /// erfährt.
    ///
    /// # Arguments
    /// - `session`, `request`: Schlüssel der Anfrage.
    /// - `decision` (`ReviewDecision`), `comment` (`Option<String>`): Entscheidung.
    /// - `actor` (`&ApprovalActor`): vertrauenswürdig ermittelter Beantworter.
    /// - `clock` (`&dyn Clock`): Serveruhr.
    ///
    /// # Errors
    /// - [`SessionStoreError::ApprovalAlreadyResolved`]: bereits entschieden.
    /// - [`SessionStoreError::ApprovalNotFound`]: keine (vertrauenswürdige) Anfrage.
    /// - [`SessionStoreError::ApprovalActorMismatch`]: anderer Actor als gebunden.
    /// - [`SessionStoreError::ApprovalExpired`]: TTL abgelaufen.
    /// - [`SessionStoreError::LockContended`], `Io`, `Serde`.
    ///
    /// # Concurrency
    /// Nicht-blockierender Dateilock je Session; paralleler Aufruf liefert
    /// `LockContended`.
    pub fn resolve(
        &self,
        session: &SessionId,
        request: &ItemId,
        decision: ReviewDecision,
        comment: Option<String>,
        actor: &ApprovalActor,
        clock: &dyn Clock,
    ) -> SessionStoreResult<ApprovalResolutionRecord> {
        self.resolve_inner(
            session,
            request,
            decision,
            comment,
            clock,
            ResolutionCheck::BoundActor(actor),
        )
    }

    /// Like [`Self::resolve`], but the responding `actor` need not equal the
    /// actor bound at issuance (first writer wins among all authorized
    /// responders; the host authorizes the responder before it gets here).
    ///
    /// The resolution record carries the *responding* actor. Every other
    /// check (already resolved, not found, TTL, lock, atomic persist) is
    /// identical to [`Self::resolve`].
    ///
    /// # Errors
    /// Same as [`Self::resolve`], except [`SessionStoreError::ApprovalActorMismatch`]
    /// is never returned.
    pub fn resolve_any_actor(
        &self,
        session: &SessionId,
        request: &ItemId,
        decision: ReviewDecision,
        comment: Option<String>,
        actor: &ApprovalActor,
        clock: &dyn Clock,
    ) -> SessionStoreResult<ApprovalResolutionRecord> {
        self.resolve_inner(
            session,
            request,
            decision,
            comment,
            clock,
            ResolutionCheck::AnyActor(actor),
        )
    }

    /// Resolve a hosted wire request against its exact payload and inclusive
    /// timeout. The store checks both under the session lock before writing
    /// a decision, using the supplied clock at that point.
    pub fn resolve_hosted_response(
        &self,
        session: &SessionId,
        request: &ItemId,
        decision: ReviewDecision,
        comment: Option<String>,
        expected: HostedApprovalResponse<'_>,
        clock: &dyn Clock,
    ) -> SessionStoreResult<ApprovalResolutionRecord> {
        let deadline = serde_json::from_value(
            expected
                .payload
                .get("timeout_at")
                .cloned()
                .unwrap_or_default(),
        )?;
        self.resolve_inner(
            session,
            request,
            decision,
            comment,
            clock,
            ResolutionCheck::HostedResponse { deadline, expected, human: None, patch: None },
        )
    }

    /// Resolve on a live authenticated human connection. Only this entry can
    /// leave a hosted job witness. An actor label alone never qualifies.
    ///
    /// # Errors
    /// Same conflicts, actor checks and expiry as the hosted response.
    #[allow(clippy::too_many_arguments, reason = "separately authenticated human and session tenant")]
    pub fn resolve_hosted_human(
        &self, session: &SessionId, request: &ItemId, decision: ReviewDecision,
        comment: Option<String>, expected: HostedApprovalResponse<'_>, clock: &dyn Clock,
        principal: &Principal, tenant: &TenantId,
    ) -> SessionStoreResult<ApprovalResolutionRecord> {
        if principal.kind() != PrincipalKind::Human || principal.id().trim().is_empty()
            || !matches!(expected.actor, ApprovalActor::Operator { id } if id == principal.id())
        {
            return Err(SessionStoreError::ApprovalActorMismatch { request: request.clone() });
        }
        let deadline = serde_json::from_value(expected.payload["timeout_at"].clone())?;
        self.resolve_inner(session, request, decision, comment, clock,
            ResolutionCheck::HostedResponse { deadline, expected, human: Some((principal, tenant)), patch: None })
    }

    /// Record a rejection at the stored wire deadline for this exact request.
    /// The caller supplies the wire payload it parked on. The comparison and
    /// terminal write happen under the same lock as ordinary responses.
    pub fn record_host_timeout(
        &self,
        session: &SessionId,
        request: &ItemId,
        payload: &serde_json::Value,
        clock: &dyn Clock,
    ) -> SessionStoreResult<ApprovalResolutionRecord> {
        let deadline =
            serde_json::from_value(payload.get("timeout_at").cloned().unwrap_or_default())?;
        self.resolve_inner(
            session,
            request,
            ReviewDecision::Rejected,
            Some(APPROVAL_TIMEOUT_REASON.to_owned()),
            clock,
            ResolutionCheck::HostDeadline { deadline, payload },
        )
    }

    fn resolve_inner(
        &self,
        session: &SessionId,
        request: &ItemId,
        decision: ReviewDecision,
        comment: Option<String>,
        clock: &dyn Clock,
        check: ResolutionCheck<'_>,
    ) -> SessionStoreResult<ApprovalResolutionRecord> {
        let pending_path = self.pending_path(session, request)?;
        let resolved_path = self.resolved_path(session, request)?;
        let directory = pending_path.parent().ok_or_else(|| {
            SessionStoreError::Io(std::io::Error::other("approval path has no parent"))
        })?;
        std::fs::create_dir_all(directory)?;
        let lock = self.lock_session(session)?;

        let outcome = (|| -> SessionStoreResult<ApprovalResolutionRecord> {
            if path_is_symlink(&resolved_path)? {
                return Err(SessionStoreError::ApprovalNotFound {
                    session: session.clone(),
                    request: request.clone(),
                });
            }
            if resolved_path.exists() {
                return Err(SessionStoreError::ApprovalAlreadyResolved {
                    request: request.clone(),
                });
            }
            let bytes = match read_pending(&pending_path) {
                Ok(bytes) => bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    return Err(SessionStoreError::ApprovalNotFound {
                        session: session.clone(),
                        request: request.clone(),
                    });
                }
                Err(error) => return Err(SessionStoreError::Io(error)),
            };
            let record: ApprovalRecord = serde_json::from_slice(&bytes)?;
            if record.session != *session || record.request != *request {
                return Err(SessionStoreError::ApprovalNotFound {
                    session: session.clone(),
                    request: request.clone(),
                });
            }
            if let ResolutionCheck::HostedResponse { expected, .. } = &check
                && self.payload(session, request)?.as_ref() != Some(expected.payload)
            {
                return Err(SessionStoreError::ApprovalNotFound {
                    session: session.clone(),
                    request: request.clone(),
                });
            }
            if let ResolutionCheck::HostedResponse { expected, patch, .. } = &check
                && patch::is_patch(expected.payload)
                && patch.is_none_or(|p| !p.matches(self, &record, expected.payload))
            {
                return Err(SessionStoreError::ApprovalActorMismatch { request: request.clone() });
            }
            let now = clock.now();
            let proof = match &check {
                ResolutionCheck::HostedResponse {
                    expected, human: Some((principal, tenant)), deadline, ..
                } if (decision == ReviewDecision::ApprovedOnce
                    || (decision == ReviewDecision::Approved && hosted_review_request(expected.payload).is_some()))
                    && expected.actor == &record.actor
                    && record.tenant.as_ref() == Some(*tenant) && now >= record.issued_at
                    && self.is_hosted_turn(session, request)? => {
                    let expires = record.issued_at.checked_add(self.ttl)
                        .map_err(|_| SessionStoreError::ApprovalActorMismatch { request: request.clone() })?;
                    Some((serde_json::to_value(principal)?, expected.payload, expires.min(*deadline)))
                }
                _ => None,
            };
            let actor = match check {
                ResolutionCheck::BoundActor(actor) if &record.actor != actor => {
                    return Err(SessionStoreError::ApprovalActorMismatch {
                        request: request.clone(),
                    });
                }
                ResolutionCheck::BoundActor(actor) | ResolutionCheck::AnyActor(actor) => {
                    if let Some(expires_at) = self.expiry_if_expired(&record, now) {
                        return Err(SessionStoreError::ApprovalExpired {
                            request: request.clone(),
                            issued_at: record.issued_at,
                            expires_at,
                        });
                    }
                    actor.clone()
                }
                ResolutionCheck::HostedResponse { deadline, expected, .. } => {
                    let expires_at = self
                        .expiry_if_expired(&record, now)
                        .into_iter()
                        .chain((now >= deadline).then_some(deadline))
                        .min();
                    if let Some(expires_at) = expires_at {
                        return Err(SessionStoreError::ApprovalExpired {
                            request: request.clone(),
                            issued_at: record.issued_at,
                            expires_at,
                        });
                    }
                    expected.actor.clone()
                }
                ResolutionCheck::HostDeadline { deadline, payload } => {
                    if now < deadline || self.payload(session, request)?.as_ref() != Some(payload) {
                        return Err(SessionStoreError::ApprovalNotFound {
                            session: session.clone(),
                            request: request.clone(),
                        });
                    }
                    record.actor.clone()
                }
            };

            let resolution = ApprovalResolutionRecord {
                request: request.clone(),
                session: session.clone(),
                call_id: record.call_id.clone(),
                actor,
                decision,
                comment,
                resolved_at: now,
                tenant: record.tenant.clone(),
            };
            let witness = match proof {
                Some((human, payload, expires)) => Some(HumanWitness::bind(
                    human, expires, &record, &resolution, payload,
                )?),
                None => None,
            };
            self.persist_resolution(&resolved_path, &resolution, witness)?;
            Ok(resolution)
        })();
        let unlock = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        match (outcome, unlock) {
            (Err(error), _) => Err(error),
            (Ok(_), Err(error)) => Err(error),
            (Ok(resolution), Ok(())) => Ok(resolution),
        }
    }

    /// Issues a request together with an opaque JSON `payload` (the full
    /// wire request a host replays on attach). The payload sits in
    /// `<request>.payload.json` next to the pending record and is written
    /// atomically *before* the pending record, so a crash can leave an
    /// orphan payload (ignored) but never a pending record without payload.
    ///
    /// # Errors
    /// [`SessionStoreError::ApprovalAlreadyExists`] when the request id is
    /// taken (the existing payload is left untouched),
    /// [`SessionStoreError::LockContended`], `Io`, `Serde`.
    pub fn issue_with_payload(
        &self,
        record: &ApprovalRecord,
        payload: &serde_json::Value,
    ) -> SessionStoreResult<()> {
        let pending_path = self.pending_path(&record.session, &record.request)?;
        let payload_path = self.payload_path(&record.session, &record.request)?;
        let directory = pending_path.parent().ok_or_else(|| {
            SessionStoreError::Io(std::io::Error::other("approval path has no parent"))
        })?;
        std::fs::create_dir_all(directory)?;
        let lock = self.lock_session(&record.session)?;
        let outcome = (|| -> SessionStoreResult<()> {
            if std::fs::symlink_metadata(&pending_path).is_ok() {
                return Err(SessionStoreError::ApprovalAlreadyExists {
                    session: record.session.clone(),
                    request: record.request.clone(),
                });
            }
            if path_is_symlink(&payload_path)? {
                return Err(SessionStoreError::UnsafeApprovalPath(
                    shown_path(&payload_path).to_string(),
                ));
            }
            Self::persist_payload(&payload_path, directory, payload)?;
            self.issue(record)
        })();
        let unlock = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        outcome.and(unlock)
    }

    /// Adds the wire payload to a request already issued by the turn loop.
    /// The original actor, call ID and tenant stay bound to the request.
    pub fn bind_pending_payload(
        &self,
        session: &SessionId,
        request: &ItemId,
        payload: &serde_json::Value,
    ) -> SessionStoreResult<()> {
        let path = self.payload_path(session, request)?;
        let directory = path.parent().ok_or_else(|| {
            SessionStoreError::Io(std::io::Error::other("approval path has no parent"))
        })?;
        let lock = self.lock_session(session)?;
        let outcome = (|| {
            self.pending(session, request)?;
            match self.payload(session, request)? {
                Some(existing) if &existing == payload => Ok(()),
                Some(_) => Err(SessionStoreError::ApprovalAlreadyExists {
                    session: session.clone(),
                    request: request.clone(),
                }),
                None => Self::persist_payload(&path, directory, payload),
            }
        })();
        let unlock = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        outcome.and(unlock)
    }

    /// Marks an exact pending request as waiting on an in-process hosted turn.
    /// Call before making its wire payload available for attachment replay.
    pub fn mark_hosted_turn(
        &self,
        session: &SessionId,
        request: &ItemId,
    ) -> SessionStoreResult<()> {
        let path = self.pending_path(session, request)?;
        let directory = path.parent().ok_or_else(|| {
            SessionStoreError::Io(std::io::Error::other("approval path has no parent"))
        })?;
        let lock = self.lock_session(session)?;
        let outcome = (|| {
            self.pending(session, request)?;
            let mut record: serde_json::Value = serde_json::from_slice(&read_pending(&path)?)?;
            let fields =
                record
                    .as_object_mut()
                    .ok_or_else(|| SessionStoreError::ApprovalCorrupt {
                        session: session.clone(),
                        request: request.clone(),
                        detail: "pending approval is not an object".into(),
                    })?;
            if fields.get("hosted_turn") != Some(&serde_json::Value::Bool(true)) {
                fields.insert("hosted_turn".to_owned(), serde_json::Value::Bool(true));
                Self::persist_payload(&path, directory, &record)?;
            }
            Ok(())
        })();
        let unlock = FileExt::unlock(&lock).map_err(SessionStoreError::Io);
        outcome.and(unlock)
    }

    /// Whether this request was issued for a live hosted turn. Legacy rows
    /// have no such marker and retain their existing approval behavior.
    pub fn is_hosted_turn(
        &self,
        session: &SessionId,
        request: &ItemId,
    ) -> SessionStoreResult<bool> {
        #[derive(Deserialize)]
        struct Origin {
            #[serde(default)]
            hosted_turn: bool,
        }

        let path = self.pending_path(session, request)?;
        let origin: Origin = serde_json::from_slice(&read_pending(&path)?)?;
        Ok(origin.hosted_turn)
    }

    fn persist_payload(
        path: &Path,
        directory: &Path,
        payload: &serde_json::Value,
    ) -> SessionStoreResult<()> {
        let mut temp = temp_file_in(directory)?;
        serde_json::to_writer(temp.as_file_mut(), payload)?;
        temp.as_file().sync_all()?;
        temp.persist(path)
            .map_err(|error| SessionStoreError::Io(error.error))?;
        sync_parent_directory(directory)?;
        Ok(())
    }

    /// Reads the payload stored by [`Self::issue_with_payload`] or [`Self::bind_pending_payload`].
    ///
    /// `Ok(None)` only when no payload file exists; a symlink, non-file or
    /// undecodable content is [`SessionStoreError::ApprovalCorrupt`]
    /// (fail-closed).
    pub fn payload(
        &self,
        session: &SessionId,
        request: &ItemId,
    ) -> SessionStoreResult<Option<serde_json::Value>> {
        let path = self.payload_path(session, request)?;
        let corrupt = |detail: String| SessionStoreError::ApprovalCorrupt {
            session: session.clone(),
            request: request.clone(),
            detail,
        };
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(SessionStoreError::Io(error)),
            Ok(_) => {}
        }
        let bytes = read_pending(&path).map_err(|error| {
            corrupt(format!("payload unreadable or not a regular file: {error}"))
        })?;
        serde_json::from_slice(&bytes)
            .map(Some)
            .map_err(|error| corrupt(error.to_string()))
    }

    /// Session that owns `request`, found by scanning the session
    /// directories for its pending record. `Ok(None)` for an unknown or
    /// unsafe id. A request id present under more than one session is
    /// ambiguous and an error (fail-closed).
    ///
    /// This is a lookup by exact key, not a listing, and therefore also covers
    /// the sessions of all isolated parts: the host needs the owner before it
    /// can check access, and without it no approval of an isolated session
    /// could be answered. The caller must do that check before it reveals the
    /// session or acts on it.
    pub fn find_session(&self, request: &ItemId) -> SessionStoreResult<Option<SessionId>> {
        let Ok(stem) = safe_component(request.as_str()) else {
            return Ok(None);
        };
        let mut found = None;
        Self::find_in(&self.root, stem, &mut found)?;
        for part in session_route::parts(&self.base)? {
            if let Some(directory) = part_sessions_root(&self.base, &part)? {
                Self::find_in(&directory.join(APPROVALS_DIR), stem, &mut found)?;
            }
        }
        Ok(found)
    }

    // Searches one approvals directory; a second hit overall is an error.
    fn find_in(
        approvals: &Path,
        stem: &str,
        found: &mut Option<SessionId>,
    ) -> SessionStoreResult<()> {
        let file = format!("{stem}{PENDING_SUFFIX}");
        let sessions = match std::fs::read_dir(approvals) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(SessionStoreError::Io(error)),
        };
        for entry in sessions {
            let entry = entry?;
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if safe_component(&name).is_err() || !entry.file_type()?.is_dir() {
                continue;
            }
            let candidate = entry.path().join(&file);
            let present = match std::fs::symlink_metadata(&candidate) {
                Ok(metadata) => metadata.file_type().is_file(),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
                Err(error) => return Err(SessionStoreError::Io(error)),
            };
            if present {
                if found.is_some() {
                    return Err(SessionStoreError::Io(std::io::Error::other(format!(
                        "approval request '{stem}' exists under more than one session"
                    ))));
                }
                *found = Some(SessionId::from_str(name));
            }
        }
        Ok(())
    }

    /// Strict listing of the open, unexpired requests of one session,
    /// ascending by `issued_at`. Unlike [`Self::pending_all`] a corrupt or
    /// untrusted entry is an error, not skipped: an attach must not silently
    /// hide a pending approval.
    pub fn pending_for_session(
        &self,
        session: &SessionId,
        clock: &dyn Clock,
    ) -> SessionStoreResult<Vec<ApprovalRecord>> {
        let dir = self.session_dir(session)?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(SessionStoreError::Io(error)),
        };
        let now = clock.now();
        let mut open = Vec::new();
        for entry in entries {
            let entry = entry?;
            let Some(stem) = entry
                .file_name()
                .to_str()
                .and_then(|name| name.strip_suffix(PENDING_SUFFIX))
                .map(str::to_owned)
            else {
                continue;
            };
            let request = ItemId::from_str(safe_component(&stem)?);
            let corrupt = |detail: String| SessionStoreError::ApprovalCorrupt {
                session: session.clone(),
                request: request.clone(),
                detail,
            };
            if self.resolution(session, &request)?.is_some() {
                continue;
            }
            let record = self
                .pending(session, &request)
                .map_err(|error| match error {
                    SessionStoreError::Serde(inner) => corrupt(inner.to_string()),
                    other => other,
                })?;
            if record.session != *session || record.request != request {
                return Err(corrupt("record is keyed to another path".to_owned()));
            }
            if self.expiry_if_expired(&record, now).is_none() {
                open.push(record);
            }
        }
        open.sort_by(|left, right| {
            left.issued_at
                .cmp(&right.issued_at)
                .then_with(|| left.request.as_str().cmp(right.request.as_str()))
        });
        Ok(open)
    }

    pub fn pending(
        &self,
        session: &SessionId,
        request: &ItemId,
    ) -> SessionStoreResult<ApprovalRecord> {
        let path = self.pending_path(session, request)?;
        let bytes = read_pending(&path).map_err(|error| {
            if error.kind() == std::io::ErrorKind::NotFound {
                SessionStoreError::ApprovalNotFound {
                    session: session.clone(),
                    request: request.clone(),
                }
            } else {
                SessionStoreError::Io(error)
            }
        })?;
        Ok(serde_json::from_slice(&bytes)?)
    }

    /// Verify a live one-shot human decision. The return value is evidence
    /// only. The caller must fence the exact job attempt under its own lock.
    ///
    /// # Errors
    /// Missing, old, unscoped, self-approved or mismatched decisions fail.
    pub fn verify_hosted_job(
        &self, review: &HostedJobReview<'_>, clock: &dyn Clock,
    ) -> SessionStoreResult<ContentDigest> {
        let _lock = self.lock_session(review.session)?;
        self.verify_hosted_job_locked(review, clock)
    }

    fn verify_hosted_job_locked(
        &self, review: &HostedJobReview<'_>, clock: &dyn Clock,
    ) -> SessionStoreResult<ContentDigest> {
        let session = review.session;
        let request = review.request;
        let denied = || SessionStoreError::ApprovalActorMismatch { request: request.clone() };
        let ApprovalActor::Operator { id } = review.reviewer else { return Err(denied()) };
        if review.actor.kind() != PrincipalKind::Model || review.actor.id().trim().is_empty()
            || review.actor.approval_actor().is_some() || review.actor.id() == id
            || review.scope.submitter() != review.reviewer || id.trim().is_empty()
            || review.reviewer_principal.kind() != PrincipalKind::Human
            || review.reviewer_principal.tier() < harw_types::PermissionTier::Operator
            || review.reviewer_principal.id() != id
            || review.payload["kind"]["kind"].as_str() != Some("dynamic_tool")
            || review.payload["kind"]["arguments"]["actor"] != serde_json::to_value(review.actor)?
            || review.payload["kind"]["arguments"]["reviewer"] != serde_json::to_value(review.reviewer_principal)?
            || review.payload["kind"]["arguments"]["scope"] != serde_json::to_value(review.scope)?
            || review.payload["kind"]["arguments"]["session"] != serde_json::to_value(review.session)?
            || review.payload["kind"]["arguments"]["call"] != serde_json::to_value(review.call)?
        {
            return Err(denied());
        }
        let record = self.pending(session, request)?;
        let response = self.resolution(session, request)?.ok_or_else(denied)?;
        let persisted = read_pending(&self.resolved_path(session, request)?)?;
        #[derive(Deserialize)]
        struct Stamped {
            #[serde(flatten)]
            response: ApprovalResolutionRecord,
            hosted_human_v1: HumanWitness,
        }
        let saved: Stamped = serde_json::from_slice(&persisted)?;
        let witness = saved.hosted_human_v1;
        let now = clock.now();
        let limit = record.issued_at.checked_add(self.ttl).map_err(|_| denied())?;
        if record.session != *session || record.request != *request || &record.call_id != review.call
            || record.tenant.as_ref() != Some(review.scope.tenant()) || &record.actor != review.reviewer
            || saved.response != response || response.call_id != record.call_id
            || response.actor != record.actor || response.tenant != record.tenant
            || response.decision != ReviewDecision::ApprovedOnce
            || response.resolved_at < record.issued_at || response.resolved_at > now
            || now >= witness.expires || now >= limit
            || !self.is_hosted_turn(session, request)?
            || self.payload(session, request)?.as_ref() != Some(review.payload)
            || review.payload["id"].as_str() != Some(request.as_str())
            || witness.human != serde_json::to_value(review.reviewer_principal)?
            || witness.human["id"].as_str() != Some(id.as_str())
            || witness.human["kind"].as_str() != Some("human")
        {
            return Err(denied());
        }
        let bound = HumanWitness::bind(witness.human, witness.expires, &record, &response, review.payload)?;
        if witness.digest != bound.digest {
            return Err(denied());
        }
        Ok(bound.digest)
    }

    /// Reads the terminal resolution of a request, if one exists.
    ///
    /// # Description
    /// Leser für pausierte Turns (TUI-Polling). Liest ohne Lock, symlinkfest
    /// (`O_NOFOLLOW`). Fail-closed: ein Symlink, eine Nicht-Datei, nicht
    /// dekodierbarer Inhalt oder ein Datensatz mit fremdem
    /// Session-/Request-Schlüssel ist ein Fehler, nie `None`.
    ///
    /// # Returns
    /// `Ok(None)` wenn keine `.resolved.json` existiert, sonst den Datensatz.
    ///
    /// # Errors
    /// - [`SessionStoreError::ApprovalCorrupt`]: Datei vorhanden, aber nicht vertrauenswürdig.
    /// - [`SessionStoreError::UnsafeApprovalPath`]: unsichere ID.
    /// - [`SessionStoreError::Io`]: sonstiger Lesefehler.
    ///
    /// # Concurrency
    /// Lock-frei; `.resolved.json` erscheint nur per atomarem Rename.
    pub fn resolution(
        &self,
        session: &SessionId,
        request: &ItemId,
    ) -> SessionStoreResult<Option<ApprovalResolutionRecord>> {
        let path = self.resolved_path(session, request)?;
        let corrupt = |detail: String| SessionStoreError::ApprovalCorrupt {
            session: session.clone(),
            request: request.clone(),
            detail,
        };
        if path_is_symlink(&path)? {
            return Err(corrupt("resolution file is a symlink".to_owned()));
        }
        // Zwei Versuche: `.resolved.json` erscheint per atomarem Rename. Liegt
        // der Rename eines parallelen `resolve` genau zwischen dem fehlschlagenden
        // Lesen und der Metadaten-Prüfung, ist die Datei inzwischen regulär —
        // dann wird einmal neu gelesen statt sie fälschlich als defekt zu melden.
        let mut attempt = 0;
        let bytes = loop {
            attempt += 1;
            match read_pending(&path) {
                Ok(bytes) => break bytes,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // `read_pending` meldet auch Symlink (ELOOP) und Nicht-Datei als
                    // NotFound; nur ein wirklich fehlender Eintrag ist `None`.
                    match std::fs::symlink_metadata(&path) {
                        Err(missing) if missing.kind() == std::io::ErrorKind::NotFound => {
                            return Ok(None);
                        }
                        Err(other) => return Err(SessionStoreError::Io(other)),
                        Ok(meta) if meta.file_type().is_file() && attempt < 2 => continue,
                        Ok(_) => {
                            return Err(corrupt(
                                "resolution entry is not a regular file".to_owned(),
                            ));
                        }
                    }
                }
                Err(error) => return Err(SessionStoreError::Io(error)),
            }
        };
        let record: ApprovalResolutionRecord =
            serde_json::from_slice(&bytes).map_err(|error| corrupt(error.to_string()))?;
        if record.session != *session || record.request != *request {
            return Err(corrupt(format!(
                "resolution is keyed to session '{}' request '{}'",
                record.session, record.request
            )));
        }
        Ok(Some(record))
    }

    /// Lists open, unexpired requests across all ordinary sessions; those of
    /// isolated parts are left out (see [`Self::pending_all_in_part`]).
    ///
    /// # Description
    /// Durchläuft `<root>/approvals/<session>/*.pending.json`. Offen heißt:
    /// keine `.resolved.json` (auch kein Symlink an dieser Stelle) und
    /// `clock.now()` vor Ablauf der TTL. Defekte Einträge (unsichere Namen,
    /// Symlinks, nicht dekodierbar, Schlüssel passt nicht zum Pfad,
    /// Lesefehler einzelner Einträge) werden mit `tracing::warn!`
    /// übersprungen statt die Liste abzubrechen. Ergebnis aufsteigend nach
    /// `issued_at` (Gleichstand: Session, dann Request), auf `limit` gekappt.
    ///
    /// # Arguments
    /// - `limit` (`usize`): Höchstzahl der Einträge; `0` liefert eine leere Liste.
    /// - `clock` (`&dyn Clock`): Serveruhr für die TTL-Prüfung.
    ///
    /// # Errors
    /// - [`SessionStoreError::Io`]: nur wenn das Wurzelverzeichnis selbst nicht
    ///   lesbar ist (ein fehlendes Wurzelverzeichnis liefert eine leere Liste).
    ///
    /// # Concurrency
    /// Lock-freier Schnappschuss; ein parallel aufgelöster Eintrag kann noch
    /// erscheinen — die Autorität bleibt `resolve`.
    pub fn pending_all(
        &self,
        limit: usize,
        clock: &dyn Clock,
    ) -> SessionStoreResult<Vec<ApprovalRecord>> {
        self.pending_in(&self.root, limit, clock)
    }

    /// Like [`Self::pending_all`], for the sessions of exactly one isolated
    /// part. A part without sessions gives an empty list.
    ///
    /// # Errors
    /// As [`Self::pending_all`], and [`SessionStoreError::Io`] if the part
    /// directory cannot be verified.
    pub fn pending_all_in_part(
        &self,
        part: &PartId,
        limit: usize,
        clock: &dyn Clock,
    ) -> SessionStoreResult<Vec<ApprovalRecord>> {
        match part_sessions_root(&self.base, part)? {
            Some(directory) => self.pending_in(&directory.join(APPROVALS_DIR), limit, clock),
            None => Ok(Vec::new()),
        }
    }

    fn pending_in(
        &self,
        approvals: &Path,
        limit: usize,
        clock: &dyn Clock,
    ) -> SessionStoreResult<Vec<ApprovalRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let sessions = match std::fs::read_dir(approvals) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(SessionStoreError::Io(error)),
        };
        let now = clock.now();
        let mut open = Vec::new();
        for entry in sessions {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(
                        root = %shown_path(approvals),
                        error = %error,
                        "approval session entry unreadable; skipped"
                    );
                    continue;
                }
            };
            let dir = entry.path();
            let Some(session) = entry
                .file_name()
                .to_str()
                .and_then(|name| safe_component(name).ok().map(SessionId::from_str))
            else {
                tracing::warn!(
                    path = %shown_path(&dir),
                    "approval session directory name is unsafe; skipped"
                );
                continue;
            };
            match std::fs::symlink_metadata(&dir) {
                Ok(metadata) if metadata.file_type().is_dir() => {}
                Ok(_) => {
                    tracing::warn!(
                        path = %shown_path(&dir),
                        "approval session entry is not a real directory; skipped"
                    );
                    continue;
                }
                Err(error) => {
                    tracing::warn!(
                        path = %shown_path(&dir),
                        error = %error,
                        "approval session directory unreadable; skipped"
                    );
                    continue;
                }
            }
            self.collect_open_in_session(&dir, &session, now, &mut open);
        }
        open.sort_by(|left, right| {
            left.issued_at
                .cmp(&right.issued_at)
                .then_with(|| left.session.as_str().cmp(right.session.as_str()))
                .then_with(|| left.request.as_str().cmp(right.request.as_str()))
        });
        open.truncate(limit);
        Ok(open)
    }

    // Sammelt offene, nicht abgelaufene Anfragen einer Session; alles Defekte
    // wird mit `warn!` übersprungen.
    fn collect_open_in_session(
        &self,
        dir: &Path,
        session: &SessionId,
        now: Timestamp,
        open: &mut Vec<ApprovalRecord>,
    ) {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) => {
                tracing::warn!(
                    path = %shown_path(dir),
                    error = %error,
                    "approval session directory unreadable; skipped"
                );
                return;
            }
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    tracing::warn!(
                        path = %shown_path(dir),
                        error = %error,
                        "approval entry unreadable; skipped"
                    );
                    continue;
                }
            };
            let file_name = entry.file_name();
            let Some(stem) = file_name
                .to_str()
                .and_then(|name| name.strip_suffix(PENDING_SUFFIX))
            else {
                // `.lock`, `.resolved.json`, Tempdateien: kein Pending-Eintrag.
                continue;
            };
            let path = entry.path();
            if safe_component(stem).is_err() {
                tracing::warn!(
                    path = %shown_path(&path),
                    "approval request file name is unsafe; skipped"
                );
                continue;
            }
            let request = ItemId::from_str(stem);
            let resolved = dir.join(format!("{stem}{RESOLVED_SUFFIX}"));
            match std::fs::symlink_metadata(&resolved) {
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Ok(_) => continue,
                Err(error) => {
                    tracing::warn!(
                        path = %shown_path(&resolved),
                        error = %error,
                        "approval resolution state unreadable; skipped"
                    );
                    continue;
                }
            }
            let bytes = match read_pending(&path) {
                Ok(bytes) => bytes,
                Err(error) => {
                    tracing::warn!(
                        path = %shown_path(&path),
                        error = %error,
                        "approval request file unreadable or not a regular file; skipped"
                    );
                    continue;
                }
            };
            let record: ApprovalRecord = match serde_json::from_slice(&bytes) {
                Ok(record) => record,
                Err(error) => {
                    tracing::warn!(
                        path = %shown_path(&path),
                        error = %error,
                        "approval request file is corrupt; skipped"
                    );
                    continue;
                }
            };
            if record.session != *session || record.request != request {
                tracing::warn!(
                    path = %shown_path(&path),
                    record_session = %record.session,
                    record_request = %record.request,
                    "approval request is keyed to another path; skipped"
                );
                continue;
            }
            if self.expiry_if_expired(&record, now).is_some() {
                continue;
            }
            open.push(record);
        }
    }

    // `Some(expires_at)` wenn die Anfrage zu `now` abgelaufen ist. Grenze
    // inklusiv (`now >= expires_at`); Überlauf von `issued_at + ttl` gilt
    // fail-closed als abgelaufen (`Timestamp::MAX`).
    fn expiry_if_expired(&self, record: &ApprovalRecord, now: Timestamp) -> Option<Timestamp> {
        match record.issued_at.checked_add(self.ttl) {
            Ok(expires_at) => (now >= expires_at).then_some(expires_at),
            Err(_overflow) => Some(Timestamp::MAX),
        }
    }

    fn persist_resolution(
        &self,
        path: &Path,
        resolution: &ApprovalResolutionRecord,
        witness: Option<HumanWitness>,
    ) -> SessionStoreResult<()> {
        let parent = path.parent().ok_or_else(|| {
            SessionStoreError::Io(std::io::Error::other("resolution path has no parent"))
        })?;
        if path_is_symlink(path)? {
            return Err(SessionStoreError::ApprovalNotFound {
                session: resolution.session.clone(),
                request: resolution.request.clone(),
            });
        }
        let mut temp = temp_file_in(parent)?;
        #[derive(Serialize)]
        struct Decision<'a> {
            #[serde(flatten)]
            record: &'a ApprovalResolutionRecord,
            #[serde(skip_serializing_if = "Option::is_none")]
            hosted_human_v1: Option<HumanWitness>,
        }
        serde_json::to_writer(temp.as_file_mut(), &Decision {
            record: resolution, hosted_human_v1: witness,
        })?;
        temp.as_file().sync_all()?;
        temp.persist(path)
            .map_err(|error| SessionStoreError::Io(error.error))?;
        // Das Elternverzeichnis wird gesynct, weil der wirksame
        // Zustandswechsel (pending -> resolved) erst mit dem
        // Verzeichniseintrag des `persist()` sichtbar wird, nicht mit dem
        // Dateiinhalt. Fällt dieser Eintrag nach einem Absturz zurück,
        // erscheint die Entscheidung — Zusage oder Ablehnung — nie
        // getroffen; eine verlorene Ablehnung ist hier ein
        // Sicherheitsproblem, kein bloßer Datenverlust.
        sync_parent_directory(parent)?;
        Ok(())
    }

    fn lock_session(&self, session: &SessionId) -> SessionStoreResult<File> {
        let path = self.session_dir(session)?.join(".lock");
        // F-006: `lock_session` folgte zuvor Symlinks vollständig (kein
        // `O_NOFOLLOW`, keine Vorab-Prüfung). Jetzt symlinkfest über
        // `harw_fsutil::open_nofollow`.
        let file = open_lock_file_without_following_symlinks(&path)?;
        FileExt::try_lock(&file).map_err(|error| match error {
            fs4::TryLockError::WouldBlock => SessionStoreError::LockContended {
                session: session.clone(),
            },
            fs4::TryLockError::Error(error) => SessionStoreError::Io(error),
        })?;
        Ok(file)
    }

    fn pending_path(&self, session: &SessionId, request: &ItemId) -> SessionStoreResult<PathBuf> {
        Ok(self
            .session_dir(session)?
            .join(safe_component(request.as_str())?)
            .with_extension("pending.json"))
    }

    fn payload_path(&self, session: &SessionId, request: &ItemId) -> SessionStoreResult<PathBuf> {
        Ok(self
            .session_dir(session)?
            .join(safe_component(request.as_str())?)
            .with_extension("payload.json"))
    }

    fn resolved_path(&self, session: &SessionId, request: &ItemId) -> SessionStoreResult<PathBuf> {
        Ok(self
            .session_dir(session)?
            .join(safe_component(request.as_str())?)
            .with_extension("resolved.json"))
    }

    fn session_dir(&self, session: &SessionId) -> SessionStoreResult<PathBuf> {
        let name = safe_component(session.as_str())?;
        Ok(session_route::session_dir(&self.base, session)?
            .join(APPROVALS_DIR)
            .join(name))
    }
}

/// Synct das Elternverzeichnis einer soeben angelegten oder ersetzten
/// Approval-Datei. Ein `sync_all()` auf der Datei sichert nur ihren Inhalt;
/// der Verzeichniseintrag, der sie überhaupt auffindbar macht, liegt im
/// Verzeichnis-Inode und muss separat gesynct werden — sonst kann eine
/// vollständig geschriebene Datei nach einem Stromausfall trotzdem nicht
/// existieren. Ein Verzeichnis wird zum Lesen geöffnet (`File::open`), nicht
/// zum Schreiben; `sync_all()` erfasst dabei genau den Verzeichniseintrag.
/// Ein Sync-Fehler wird propagiert statt verschluckt, exakt wie in
/// `store.rs::sync_parent_directory`.
// Die eine Fassung liegt in `crate::durability`; sie stand vorher in fünf
// Dateien byte-gleich. Warum ein Eltern-fsync nötig ist, steht dort.
use crate::durability::sync_parent_directory;

fn path_is_symlink(path: &Path) -> SessionStoreResult<bool> {
    match std::fs::symlink_metadata(path) {
        Ok(metadata) => Ok(metadata.file_type().is_symlink()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(SessionStoreError::Io(error)),
    }
}

/// Öffnet den Session-Lock ohne dem letzten Pfadglied als Symlink zu folgen.
///
/// F-006: `lock_session` folgte zuvor Symlinks vollständig — es gab weder
/// eine Vorab-Prüfung noch `O_NOFOLLOW`. Auf Unix läuft das Öffnen jetzt über
/// `harw_fsutil::open_nofollow` (plattformkorrektes `O_NOFOLLOW` über
/// `rustix::fs::OFlags::NOFOLLOW`).
fn open_lock_file_without_following_symlinks(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        harw_fsutil::open_nofollow(
            path,
            OpenMode {
                read: true,
                write: true,
                create: true,
                create_new: false,
                truncate: false,
                append: false,
                mode: 0o666,
            },
        )
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
    }
}

/// Liest eine ausstehende Genehmigung, ohne dem letzten Pfadglied als
/// Symlink zu folgen.
///
/// F-006: das vormals architekturabhängig falsche `O_NOFOLLOW` (nur auf
/// Linux/Android verwendet, andere Unix-Zielsysteme verließen sich allein
/// auf die TOCTOU-anfällige `symlink_metadata`-Prüfung) wurde durch
/// `harw_fsutil::open_nofollow` ersetzt, das auf jedem Unix-Zielsystem die
/// korrekte Konstante verwendet.
#[cfg(unix)]
fn read_pending(path: &Path) -> std::io::Result<Vec<u8>> {
    let file = harw_fsutil::open_nofollow(path, OpenMode::read_only()).map_err(|error| {
        if harw_fsutil::is_symlink_loop(&error) {
            std::io::Error::from(std::io::ErrorKind::NotFound)
        } else {
            error
        }
    })?;
    let metadata = file.metadata()?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    let mut bytes = Vec::new();
    file.take(u64::MAX).read_to_end(&mut bytes)?;
    Ok(bytes)
}

#[cfg(not(unix))]
fn read_pending(path: &Path) -> std::io::Result<Vec<u8>> {
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.file_type().is_file() {
        return Err(std::io::Error::from(std::io::ErrorKind::NotFound));
    }
    std::fs::read(path)
}

fn safe_component(value: &str) -> SessionStoreResult<&str> {
    if value.is_empty()
        || !value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(SessionStoreError::UnsafeApprovalPath(value.to_owned()));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};

    // Feste Serveruhr für deterministische TTL-/Zeitstempel-Tests.
    struct FixedClock(Timestamp);

    impl Clock for FixedClock {
        fn now(&self) -> Timestamp {
            self.0
        }
    }

    // Ausstellungszeitpunkt aller Test-Datensätze.
    const ISSUED: Timestamp = Timestamp::constant(1_700_000_000, 0);

    fn at_offset_mins(mins: i64) -> TestResult<FixedClock> {
        Ok(FixedClock(
            ISSUED
                .checked_add(SignedDuration::from_mins(mins))
                .map_err(ctx("ISSUED + mins offset"))?,
        ))
    }

    fn actor(name: &str) -> ApprovalActor {
        ApprovalActor::Operator {
            id: name.to_owned(),
        }
    }

    fn record() -> ApprovalRecord {
        record_for("session-1", "approval-1", ISSUED)
    }

    fn record_for(session: &str, request: &str, issued_at: Timestamp) -> ApprovalRecord {
        ApprovalRecord {
            request: ItemId::from_str(request),
            session: SessionId::from_str(session),
            call_id: ToolCallId::from_str("call-1"),
            actor: actor("alice"),
            issued_at,
            tenant: None,
        }
    }

    #[test]
    fn hosted_patch_needs_live_continuation_and_can_be_spent_exactly_once() -> TestResult {
        use harw_types::{IngressSurface, PermissionTier, WorkspaceId};
        let root = tempfile::tempdir()?;
        let store = ApprovalStore::new(root.path());
        let tenant = TenantId::from_str("tenant");
        let mut r = record();
        r.actor = actor("uid:5");
        r.tenant = Some(tenant.clone());
        let model = Principal::trusted_ingress(PrincipalKind::Model, "worker",
            IngressSurface::Child, PermissionTier::Observer);
        let user = Principal::trusted_ingress(PrincipalKind::Human, "uid:5",
            IngressSurface::Tui, PermissionTier::Operator);
        let scope = harw_job_core::JobScope::new(tenant.clone(),
            WorkspaceId::from_str("project"), r.actor.clone());
        let clock = at_offset_mins(1)?;
        let payload = serde_json::json!({
            "id": r.request, "requested_at": ISSUED, "timeout_at": at_offset_mins(3)?.now(),
            "work_id": "job", "kind": {"kind":"dynamic_tool", "tool_name":"coding.publish-reviewed.v1",
                "arguments":{"actor":model, "reviewer":user, "scope":scope, "session":r.session,
                    "call":r.call_id, "job":"job", "replacement":"prepared"}}
        });
        let mut review = HostedJobReview {
            session: &r.session, request: &r.request, call: &r.call_id, payload: &payload,
            scope: &scope, actor: &model, reviewer: &r.actor, reviewer_principal: &user,
        };
        let wait = store.issue_hosted_patch(&review)?;
        assert!(store.issue_hosted_patch(&review).is_err());
        assert!(store.resolve_hosted_human(&r.session, &r.request, ReviewDecision::ApprovedOnce,
            None, HostedApprovalResponse { actor: &r.actor, payload: &payload },
            &clock, &user, &tenant).is_err());
        assert!(wait.resolve(&store, &model, &tenant, ReviewDecision::ApprovedOnce, None, &clock).is_err());
        assert!(wait.resolve(&store, &user, &TenantId::from_str("other"),
            ReviewDecision::ApprovedOnce, None, &clock).is_err());
        assert!(wait.resolve(&store, &user, &tenant, ReviewDecision::Approved, None, &clock).is_err());
        assert!(store.verify_hosted_job(&review, &clock).is_err());
        wait.resolve(&store, &user, &tenant, ReviewDecision::ApprovedOnce, None, &clock)?;
        let witness = store.verify_hosted_job(&review, &clock)?;
        assert!(store.spend_hosted_patch(&review, ContentDigest::of(b"wrong"), &clock).is_err());
        let mut altered = payload.clone();
        altered["kind"]["arguments"]["replacement"] = serde_json::json!("unreviewed");
        review.payload = &altered;
        assert!(store.spend_hosted_patch(&review, witness, &clock).is_err());
        review.payload = &payload;
        store.spend_hosted_patch(&review, witness, &clock)?;
        let reopened = ApprovalStore::new(root.path());
        assert_eq!(reopened.verify_hosted_job(&review, &clock)?, witness);
        assert!(reopened.spend_hosted_patch(&review, witness, &clock).is_err());
        assert!(reopened.verify_hosted_job(&review, &at_offset_mins(3)?).is_err());
        Ok(())
    }

    #[test]
    fn history_and_encoding_require_their_exact_live_human_witness() -> TestResult {
        let human = Principal::trusted_ingress(PrincipalKind::Human, "alice",
            harw_types::IngressSurface::Tui, harw_types::PermissionTier::Operator);
        let tenant = TenantId::from_str("tenant");
        let mut r = record();
        r.tenant = Some(tenant.clone());
        let clock = at_offset_mins(1)?;
        let end = at_offset_mins(4)?;
        let asset=ContentDigest::of(b"asset");
        let release=ContentDigest::of(b"release");
        let partition=ContentDigest::of(b"partition");
        for purpose in ["review_command_history_v1","encode_command_evidence_v1",
            "encode_goal_history_v1","encode_plan_history_v1"] {
            let encoding=purpose!="review_command_history_v1";
            let command=purpose=="encode_command_evidence_v1";
            let goal=purpose=="encode_goal_history_v1";
            let plan=purpose=="encode_plan_history_v1";
            let mut review=serde_json::json!({"purpose":purpose,
                "asset":asset,"release":release,"through_revision":3});
            if encoding { review["partition"]=serde_json::json!(partition); }
            let wire = serde_json::json!({"id":r.request.as_str(), "timeout_at":end.now(),
                "kind":{"kind":"dynamic_tool","tool_name":"work_driver.enqueue",
                    "arguments":{"hosted_review":review}}});
            for attested in [true, false] {
                let temp = tempfile::tempdir()?;
                let store = ApprovalStore::new(temp.path());
                store.issue_with_payload(&r, &wire)?;
                store.mark_hosted_turn(&r.session, &r.request)?;
                let expected = HostedApprovalResponse { actor: &r.actor, payload: &wire };
                let decision = if attested {
                    store.resolve_hosted_human(&r.session, &r.request, ReviewDecision::Approved,
                        None, expected, &clock, &human, &tenant)?
                } else {
                    store.resolve_hosted_response(&r.session, &r.request, ReviewDecision::Approved,
                        None, expected, &clock)?
                };
                assert_eq!(store.witnessed_history_review(&decision, &wire, &clock),attested&&!encoding);
                assert_eq!(store.witnessed_command_evidence(&decision, &wire, &clock),attested&&command);
                assert_eq!(store.witnessed_goal_history(&decision,&wire,&clock),attested&&goal);
                assert_eq!(store.witnessed_plan_history(&decision,&wire,&clock),attested&&plan);
                assert!(!store.witnessed_goal_history(&decision,&wire,&end));
                assert!(!store.witnessed_plan_history(&decision,&wire,&end));
                assert!(!store.witnessed_history_review(&decision, &wire, &end));
                assert!(!store.witnessed_command_evidence(&decision, &wire, &end));
                let mut other = wire.clone();
                other["kind"]["arguments"]["hosted_review"]["through_revision"] = serde_json::json!(129);
                assert!(!store.witnessed_history_review(&decision, &other, &clock));
                assert!(!store.witnessed_command_evidence(&decision, &other, &clock));
                assert!(!store.witnessed_goal_history(&decision,&other,&clock));
                assert!(!store.witnessed_plan_history(&decision,&other,&clock));
                let mut cross=wire.clone();
                let changed=&mut cross["kind"]["arguments"]["hosted_review"];
                changed["purpose"]=serde_json::json!(if goal {"encode_plan_history_v1"} else {"encode_goal_history_v1"});
                changed["partition"]=serde_json::json!(partition);
                assert!(!store.witnessed_goal_history(&decision,&cross,&clock));
                assert!(!store.witnessed_plan_history(&decision,&cross,&clock));
                let mut other=wire.clone();
                let changed=&mut other["kind"]["arguments"]["hosted_review"];
                if encoding {
                    changed["partition"]=serde_json::json!(asset);
                    assert!(!store.witnessed_command_evidence(&decision,&other,&clock));
                    let changed=&mut other["kind"]["arguments"]["hosted_review"];
                    changed["purpose"]=serde_json::json!("review_command_history_v1");
                    changed.as_object_mut().unwrap().remove("partition");
                    assert!(!store.witnessed_history_review(&decision,&other,&clock));
                } else {
                    changed["purpose"]=serde_json::json!("encode_command_evidence_v1");
                    changed["partition"]=serde_json::json!(partition);
                    assert!(!store.witnessed_command_evidence(&decision,&other,&clock));
                }
            }
        }
        Ok(())
    }

    #[test]
    fn only_a_current_independent_hosted_human_can_review_a_job() -> TestResult {
        use harw_types::{IngressSurface, PermissionTier, WorkspaceId};
        let human = Principal::trusted_ingress(PrincipalKind::Human, "alice",
            IngressSurface::Tui, PermissionTier::Operator);
        let model = Principal::trusted_ingress(PrincipalKind::Model, "worker",
            IngressSurface::Child, PermissionTier::Observer);
        let tenant = TenantId::from_str("tenant");
        let mut r = record();
        r.tenant = Some(tenant.clone());
        let scope = harw_job_core::JobScope::new(tenant.clone(),
            WorkspaceId::from_str("project"), r.actor.clone());
        let clock = at_offset_mins(1)?;
        let end = at_offset_mins(4)?;
        let payload = serde_json::json!({"id":r.request.as_str(), "timeout_at":end.now(),
            "kind": {"kind":"dynamic_tool", "arguments": {
                "actor": model, "reviewer": human, "scope": scope, "session": r.session,
                "call": r.call_id,
            }}
        });
        for attested in [false, true] {
            let temp = tempfile::tempdir()?;
            let store = ApprovalStore::new(temp.path());
            store.issue_with_payload(&r, &payload)?;
            store.mark_hosted_turn(&r.session, &r.request)?;
            let expected = || HostedApprovalResponse { actor: &r.actor, payload: &payload };
            assert!(store.resolve_hosted_human(&r.session, &r.request, ReviewDecision::ApprovedOnce,
                None, expected(), &clock, &model, &tenant).is_err());
            if attested {
                store.resolve_hosted_human(&r.session, &r.request, ReviewDecision::ApprovedOnce,
                    None, expected(), &clock, &human, &tenant)?;
            } else {
                store.resolve_hosted_response(&r.session, &r.request, ReviewDecision::ApprovedOnce,
                    None, expected(), &clock)?;
            }
            let mut review = HostedJobReview {
                session: &r.session, call: &r.call_id, request: &r.request,
                payload: &payload, scope: &scope, actor: &model, reviewer: &r.actor,
                reviewer_principal: &human,
            };
            assert_eq!(store.verify_hosted_job(&review, &clock).is_ok(), attested);
            assert!(store.verify_hosted_job(&review, &end).is_err());
            review.actor = &human;
            assert!(store.verify_hosted_job(&review, &clock).is_err());
            let swapped = ToolCallId::from_str("different");
            review.actor = &model;
            review.call = &swapped;
            assert!(store.verify_hosted_job(&review, &clock).is_err());
        }
        Ok(())
    }

    #[test]
    fn resolution_is_durable_actor_bound_and_single_use() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        let clock = at_offset_mins(1)?;
        store.issue(&request)?;
        assert_eq!(store.pending(&request.session, &request.request)?, request);

        assert!(matches!(
            store.resolve(
                &request.session,
                &request.request,
                ReviewDecision::Approved,
                None,
                &actor("mallory"),
                &clock,
            ),
            Err(SessionStoreError::ApprovalActorMismatch { .. })
        ));

        let resolution = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::ApprovedOnce,
            Some("bounded exception".to_owned()),
            &request.actor,
            &clock,
        )?;
        assert_eq!(resolution.call_id, request.call_id);
        assert_eq!(resolution.decision, ReviewDecision::ApprovedOnce);

        assert!(matches!(
            store.resolve(
                &request.session,
                &request.request,
                ReviewDecision::Approved,
                None,
                &request.actor,
                &clock,
            ),
            Err(SessionStoreError::ApprovalAlreadyResolved { .. })
        ));
        Ok(())
    }

    #[test]
    fn host_timeout_preserves_bound_actor_and_requires_the_exact_expired_payload() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        let deadline = at_offset_mins(5)?;
        let payload = serde_json::json!({
            "timeout_at": deadline.now(),
            "id": request.request.as_str(),
        });
        store.issue_with_payload(&request, &payload)?;

        let early = at_offset_mins(4)?;
        assert!(matches!(
            store.record_host_timeout(&request.session, &request.request, &payload, &early),
            Err(SessionStoreError::ApprovalNotFound { .. })
        ));
        let mut different = payload.clone();
        different["work_id"] = serde_json::json!("another-work");
        assert!(matches!(
            store.record_host_timeout(&request.session, &request.request, &different, &deadline),
            Err(SessionStoreError::ApprovalNotFound { .. })
        ));
        assert_eq!(store.resolution(&request.session, &request.request)?, None);

        let resolved =
            store.record_host_timeout(&request.session, &request.request, &payload, &deadline)?;
        assert_eq!(resolved.actor, request.actor);
        assert!(resolved.is_timeout());
        let reopened = ApprovalStore::new(temp.path());
        assert_eq!(
            reopened.resolution(&request.session, &request.request)?,
            Some(resolved),
        );
        Ok(())
    }

    /// Altdatensätze ohne `tenant` laden als `tenant: None`, und ein Datensatz
    /// ohne Mandant serialisiert byte-gleich zum alten Format.
    #[test]
    fn test_legacy_record_without_tenant_loads_and_reserializes_byte_identical() -> TestResult {
        // Exakt die Feldfolge des Formats vor Einführung von `tenant`.
        #[derive(Serialize)]
        struct LegacyApprovalRecord {
            request: ItemId,
            session: SessionId,
            call_id: ToolCallId,
            actor: ApprovalActor,
            issued_at: Timestamp,
        }
        let legacy = serde_json::to_vec(&LegacyApprovalRecord {
            request: ItemId::from_str("approval-1"),
            session: SessionId::from_str("session-1"),
            call_id: ToolCallId::from_str("call-1"),
            actor: actor("alice"),
            issued_at: ISSUED,
        })?;
        let loaded: ApprovalRecord = serde_json::from_slice(&legacy)?;
        assert_eq!(loaded, record());
        assert_eq!(loaded.tenant, None);
        assert_eq!(serde_json::to_vec(&loaded)?, legacy);

        // Auch ein über den Speicher ausgestellter Altdatensatz ist lesbar.
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let session_dir = store.session_dir(&loaded.session)?;
        std::fs::create_dir_all(&session_dir)?;
        std::fs::write(session_dir.join("approval-1.pending.json"), &legacy)?;
        assert_eq!(store.pending(&loaded.session, &loaded.request)?, loaded);
        assert_eq!(
            store.pending_all(10, &at_offset_mins(1)?)?,
            vec![loaded.clone()]
        );

        let resolution = store.resolve(
            &loaded.session,
            &loaded.request,
            ReviewDecision::Approved,
            None,
            &loaded.actor,
            &at_offset_mins(1)?,
        )?;
        assert_eq!(resolution.tenant, None);
        let resolution_json = serde_json::to_value(&resolution)?;
        assert!(resolution_json.get("tenant").is_none());
        Ok(())
    }

    /// Ein gesetzter Mandant wird persistiert und in die Auflösung übernommen.
    #[test]
    fn test_tenant_is_persisted_and_carried_into_resolution() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let mut request = record();
        request.tenant = Some(TenantId::from_str("tenant-a"));
        store.issue(&request)?;

        let pending = store.pending(&request.session, &request.request)?;
        assert_eq!(pending.tenant, Some(TenantId::from_str("tenant-a")));
        let resolution = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Approved,
            None,
            &request.actor,
            &at_offset_mins(1)?,
        )?;
        assert_eq!(resolution.tenant, Some(TenantId::from_str("tenant-a")));
        let durable = store
            .resolution(&request.session, &request.request)?
            .ok_or(TestError::Missing("resolution"))?;
        assert_eq!(durable.tenant, Some(TenantId::from_str("tenant-a")));
        Ok(())
    }

    #[test]
    fn test_resolve_uses_server_clock_for_resolved_at() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let clock = at_offset_mins(7)?;

        let resolution = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Rejected,
            None,
            &request.actor,
            &clock,
        )?;

        assert_eq!(resolution.resolved_at, clock.now());
        let durable = store
            .resolution(&request.session, &request.request)?
            .ok_or(TestError::Missing("resolution"))?;
        assert_eq!(durable, resolution);
        assert_eq!(durable.resolved_at, clock.now());
        Ok(())
    }

    #[test]
    fn test_resolve_rejects_expired_request_and_writes_nothing() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;

        // Grenze inklusiv: genau `issued_at + TTL` ist bereits abgelaufen.
        let clock = at_offset_mins(30)?;
        let result = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Approved,
            None,
            &request.actor,
            &clock,
        );
        let Err(error) = result else {
            return Err(TestError::Unexpected(
                "expected resolve to reject the expired request".to_owned(),
            ));
        };

        match error {
            SessionStoreError::ApprovalExpired {
                request: expired,
                issued_at,
                expires_at,
            } => {
                assert_eq!(expired, request.request);
                assert_eq!(issued_at, ISSUED);
                assert_eq!(expires_at, clock.now());
            }
            other => {
                return Err(TestError::Unexpected(format!(
                    "expected ApprovalExpired, got {other:?}"
                )));
            }
        }
        assert_eq!(store.resolution(&request.session, &request.request)?, None);
        Ok(())
    }

    #[test]
    fn test_resolve_accepts_request_just_before_ttl() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let clock = FixedClock(
            ISSUED
                .checked_add(DEFAULT_APPROVAL_TTL - SignedDuration::from_secs(1))
                .map_err(ctx("ISSUED + TTL - 1s"))?,
        );

        let resolution = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Approved,
            None,
            &request.actor,
            &clock,
        )?;
        assert_eq!(resolution.decision, ReviewDecision::Approved);
        Ok(())
    }

    #[test]
    fn test_with_ttl_applies_custom_ttl_and_new_uses_default() -> TestResult {
        let temp = tempfile::tempdir()?;
        assert_eq!(ApprovalStore::new(temp.path()).ttl(), DEFAULT_APPROVAL_TTL);
        assert_eq!(DEFAULT_APPROVAL_TTL, SignedDuration::from_mins(30));

        let store = ApprovalStore::with_ttl(temp.path(), SignedDuration::from_mins(5));
        assert_eq!(store.ttl(), SignedDuration::from_mins(5));
        let request = record();
        store.issue(&request)?;
        assert!(matches!(
            store.resolve(
                &request.session,
                &request.request,
                ReviewDecision::Approved,
                None,
                &request.actor,
                &at_offset_mins(6)?,
            ),
            Err(SessionStoreError::ApprovalExpired { .. })
        ));
        Ok(())
    }

    #[test]
    fn test_resolution_missing_returns_none() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        assert_eq!(store.resolution(&request.session, &request.request)?, None);
        store.issue(&request)?;
        assert_eq!(store.resolution(&request.session, &request.request)?, None);
        Ok(())
    }

    #[test]
    fn test_resolution_corrupt_file_is_error() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let path = store.resolved_path(&request.session, &request.request)?;
        std::fs::write(&path, b"{ not json")?;

        assert!(matches!(
            store.resolution(&request.session, &request.request),
            Err(SessionStoreError::ApprovalCorrupt { .. })
        ));
        Ok(())
    }

    #[test]
    fn test_resolution_record_keyed_to_other_request_is_error() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        let foreign = ApprovalResolutionRecord {
            request: ItemId::from_str("approval-other"),
            session: request.session.clone(),
            call_id: request.call_id.clone(),
            actor: request.actor.clone(),
            decision: ReviewDecision::Approved,
            comment: None,
            resolved_at: ISSUED,
            tenant: None,
        };
        let path = store.resolved_path(&request.session, &request.request)?;
        std::fs::create_dir_all(path.parent().ok_or(TestError::Missing("path parent"))?)?;
        std::fs::write(&path, serde_json::to_vec(&foreign)?)?;

        assert!(matches!(
            store.resolution(&request.session, &request.request),
            Err(SessionStoreError::ApprovalCorrupt { .. })
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_resolution_symlink_is_error_not_none() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let external = temp.path().join("external-resolved.json");
        std::fs::write(&external, b"sentinel")?;
        let path = store.resolved_path(&request.session, &request.request)?;
        symlink(&external, &path)?;

        assert!(matches!(
            store.resolution(&request.session, &request.request),
            Err(SessionStoreError::ApprovalCorrupt { .. })
        ));
        Ok(())
    }

    #[test]
    fn test_resolution_directory_is_error_not_none() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let path = store.resolved_path(&request.session, &request.request)?;
        std::fs::create_dir(&path)?;
        assert!(matches!(
            store.resolution(&request.session, &request.request),
            Err(SessionStoreError::ApprovalCorrupt { .. })
        ));
        assert!(path.is_dir());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_resolution_fifo_is_error_without_a_writer() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let path = store.resolved_path(&request.session, &request.request)?;
        // Like harw-fsutil's FIFO tests, use mkfifo(1) without adding a dependency.
        // No writer is opened; a blocking read must fail the receive deadline.
        let status = std::process::Command::new("mkfifo").arg(&path).status()?;
        assert!(status.success(), "mkfifo failed: {status}");
        let (send, receive) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = store.resolution(&request.session, &request.request);
            let _ = send.send(result);
        });
        let result = receive
            .recv_timeout(std::time::Duration::from_secs(5))
            .map_err(ctx("FIFO reader must not block"))?;
        assert!(matches!(
            result,
            Err(SessionStoreError::Io(_)) | Err(SessionStoreError::ApprovalCorrupt { .. })
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn test_resolution_valid_and_dangling_symlinks_are_not_authority() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let resolution = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Approved,
            None,
            &request.actor,
            &at_offset_mins(1)?,
        )?;
        let path = store.resolved_path(&request.session, &request.request)?;
        let external = temp.path().join("external-resolved.json");
        std::fs::rename(&path, &external)?;
        let original = std::fs::read(&external)?;
        assert_eq!(original, serde_json::to_vec(&resolution)?);
        symlink(&external, &path)?;
        for dangling in [false, true] {
            if dangling {
                std::fs::remove_file(&external)?;
            }
            assert!(matches!(
                store.resolution(&request.session, &request.request),
                Err(SessionStoreError::ApprovalCorrupt { .. })
            ));
            // The retry uses this same no-follow reader; valid JSON at the
            // target must never be read through a symlink.
            assert_eq!(
                read_pending(&path).err().map(|error| error.kind()),
                Some(std::io::ErrorKind::NotFound)
            );
            if !dangling {
                assert_eq!(std::fs::read(&external)?, original);
            }
        }
        Ok(())
    }

    #[test]
    fn test_resolution_rejects_foreign_session() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let mut resolution = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Rejected,
            None,
            &request.actor,
            &at_offset_mins(1)?,
        )?;
        resolution.session = SessionId::from_str("session-other");
        let path = store.resolved_path(&request.session, &request.request)?;
        std::fs::write(&path, serde_json::to_vec(&resolution)?)?;
        assert!(matches!(
            store.resolution(&request.session, &request.request),
            Err(SessionStoreError::ApprovalCorrupt { .. })
        ));
        Ok(())
    }

    #[test]
    fn test_rejected_resolution_survives_reopen_and_cannot_be_approved() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let rejected = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Rejected,
            None,
            &request.actor,
            &at_offset_mins(1)?,
        )?;
        let reopened = ApprovalStore::new(temp.path());
        assert!(matches!(
            reopened.resolve(
                &request.session,
                &request.request,
                ReviewDecision::Approved,
                None,
                &request.actor,
                &at_offset_mins(2)?,
            ),
            Err(SessionStoreError::ApprovalAlreadyResolved { .. })
        ));
        assert_eq!(
            reopened.resolution(&request.session, &request.request)?,
            Some(rejected)
        );
        Ok(())
    }

    #[test]
    fn test_pending_all_sorts_by_issued_at_and_applies_limit() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let t = |mins: i64| -> TestResult<Timestamp> {
            ISSUED
                .checked_add(SignedDuration::from_mins(mins))
                .map_err(ctx("ISSUED + mins offset"))
        };
        let late = record_for("session-b", "approval-late", t(3)?);
        let early = record_for("session-a", "approval-early", t(1)?);
        let middle = record_for("session-b", "approval-middle", t(2)?);
        for item in [&late, &early, &middle] {
            store.issue(item)?;
        }
        let clock = at_offset_mins(4)?;

        let all = store.pending_all(10, &clock)?;
        assert_eq!(all, vec![early.clone(), middle.clone(), late]);

        let limited = store.pending_all(2, &clock)?;
        assert_eq!(limited, vec![early, middle]);

        assert!(store.pending_all(0, &clock)?.is_empty());
        Ok(())
    }

    #[test]
    fn test_pending_all_excludes_resolved_and_expired() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let old = record_for("session-1", "approval-old", ISSUED);
        let fresh_at = ISSUED
            .checked_add(SignedDuration::from_mins(20))
            .map_err(ctx("ISSUED + 20min"))?;
        let resolved = record_for("session-1", "approval-done", fresh_at);
        let open = record_for("session-2", "approval-open", fresh_at);
        for item in [&old, &resolved, &open] {
            store.issue(item)?;
        }
        let clock = at_offset_mins(35)?;
        store.resolve(
            &resolved.session,
            &resolved.request,
            ReviewDecision::Approved,
            None,
            &resolved.actor,
            &clock,
        )?;

        assert_eq!(store.pending_all(10, &clock)?, vec![open]);
        Ok(())
    }

    #[test]
    fn test_pending_all_skips_corrupt_entries() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let good = record_for("session-1", "approval-good", ISSUED);
        store.issue(&good)?;
        let session_dir = store.session_dir(&good.session)?;
        std::fs::write(session_dir.join("approval-broken.pending.json"), b"garbage")?;
        // Datensatz, dessen Inhalt auf einen anderen Request zeigt.
        let misfiled = record_for("session-1", "approval-elsewhere", ISSUED);
        std::fs::write(
            session_dir.join("approval-misfiled.pending.json"),
            serde_json::to_vec(&misfiled)?,
        )?;
        // Unsicherer Session-Verzeichnisname.
        std::fs::create_dir_all(store.root().join("bad.name"))?;

        assert_eq!(store.pending_all(10, &at_offset_mins(1)?)?, vec![good]);
        Ok(())
    }

    #[test]
    fn test_pending_all_without_root_is_empty() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        assert!(store.pending_all(5, &at_offset_mins(1)?)?.is_empty());
        Ok(())
    }

    #[test]
    fn unsafe_ids_cannot_escape_approval_root() -> TestResult {
        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let mut request = record();
        request.request = ItemId::from_str("../escape");
        assert!(matches!(
            store.issue(&request),
            Err(SessionStoreError::UnsafeApprovalPath(_))
        ));
        Ok(())
    }

    #[test]
    fn sync_parent_directory_reports_a_missing_directory_without_panicking() -> TestResult {
        let temp = tempfile::tempdir()?;
        let missing = temp.path().join("does-not-exist");

        assert!(matches!(
            sync_parent_directory(&missing),
            Err(SessionStoreError::Io(_))
        ));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_pending_record_is_not_authority() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        let session_dir = store.session_dir(&request.session)?;
        std::fs::create_dir_all(&session_dir)?;
        let external = temp.path().join("external-pending.json");
        std::fs::write(&external, serde_json::to_vec(&request)?)?;
        symlink(&external, session_dir.join("approval-1.pending.json"))?;

        assert!(matches!(
            store.pending(&request.session, &request.request),
            Err(SessionStoreError::ApprovalNotFound { .. })
        ));
        assert!(matches!(
            store.resolve(
                &request.session,
                &request.request,
                ReviewDecision::Approved,
                None,
                &request.actor,
                &at_offset_mins(1)?,
            ),
            Err(SessionStoreError::ApprovalNotFound { .. })
        ));
        // Ein Symlink ist auch in der Übersicht keine offene Anfrage.
        assert!(store.pending_all(10, &at_offset_mins(1)?)?.is_empty());
        assert_eq!(std::fs::read(&external)?, serde_json::to_vec(&request)?);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_resolved_record_is_not_authority_or_write_target() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let session_dir = store.session_dir(&request.session)?;
        let external = temp.path().join("external-resolved.json");
        std::fs::write(&external, b"sentinel")?;
        symlink(&external, session_dir.join("approval-1.resolved.json"))?;

        assert!(matches!(
            store.resolve(
                &request.session,
                &request.request,
                ReviewDecision::Approved,
                None,
                &request.actor,
                &at_offset_mins(1)?,
            ),
            Err(SessionStoreError::ApprovalNotFound { .. })
        ));
        assert_eq!(std::fs::read(&external)?, b"sentinel");
        Ok(())
    }

    /// F-006 regression: `lock_session` used to open its `.lock` sidecar with
    /// no symlink protection at all (`OpenOptions` without `O_NOFOLLOW`), so a
    /// planted symlink there was opened, created and locked through to
    /// whatever it pointed at. `open_lock_file_without_following_symlinks`
    /// now goes through `harw_fsutil::open_nofollow`, which must refuse the
    /// last path component being a symlink before `resolve` ever gets a lock.
    #[cfg(unix)]
    #[test]
    fn symlinked_session_lock_is_rejected_without_opening_its_target() -> TestResult {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir()?;
        let store = ApprovalStore::new(temp.path());
        let request = record();
        store.issue(&request)?;
        let session_dir = store.session_dir(&request.session)?;
        let lock_path = session_dir.join(".lock");
        let external = temp.path().join("external.lock");
        std::fs::write(&external, b"outside lock target")?;
        symlink(&external, &lock_path)?;

        let result = store.resolve(
            &request.session,
            &request.request,
            ReviewDecision::Approved,
            None,
            &request.actor,
            &at_offset_mins(1)?,
        );

        assert!(
            matches!(result, Err(SessionStoreError::Io(_))),
            "expected a symlink rejection, got {result:?}"
        );
        assert_eq!(
            std::fs::read(&external)?,
            b"outside lock target",
            "the external lock target must not have been opened, let alone written"
        );
        Ok(())
    }
}
