//! Adding, updating or retiring an assistant of the same owner. The browser
//! only sees random handles. Request ids, revisions of a right and the review
//! token stay in this bridge. A change is previewed, confirmed on the enrolled
//! device and sent once. Its outcome is only ever asked for, never sent again.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::{HostedConnector as _, personal::slots::provisioning::Kind};
use harwness_sdk::{
    AssistantDefinitionChoice as Definition, AssistantOpenWorkDecision,
    AssistantProvisioningAction as Call, AssistantProvisioningChange as Change,
    AssistantProvisioningPreview as Preview, AssistantProvisioningReply as Reply,
    AssistantProvisioningResult as Outcome, AssistantProvisioningSubject as Subject,
    AssistantRetirementInventory as Inventory, CoordinatorRef, RemoteCallErrorKind,
    RemoteConnectErrorKind, RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde::Deserialize;
use serde_json::{Value, json};
use zeroize::Zeroizing;

use super::super::{
    BrowserAccess, Capability, Failure, Result, Session, grant_deadline, pairing, token,
};
use super::{Handled, Slot};

pub(super) const SLOT: Slot = Slot {
    available,
    needs_device,
    run,
};

const LEASE: Duration = Duration::from_secs(90);

/// Belongs to one login. Requests with an unknown outcome outlive a change of
/// the view, so that they can still be checked.
#[derive(Default)]
pub(in super::super) struct State {
    visit: Option<Visit>,
    proposal: Option<Proposal>,
    /// Requests without a final outcome, the newest last. No answer names the
    /// kind of a change, and the kind of an older one is not known.
    requests: Vec<(String, Option<Kind>)>,
}

impl State {
    /// Another view was opened.
    pub(in super::super) fn withdraw(&mut self) {
        self.visit = None;
        self.proposal = None;
    }

    /// Makes this the next request to check. An earlier one stays.
    fn track(&mut self, request_id: &str, kind: Option<Kind>) {
        self.settle(request_id);
        self.requests.push((request_id.to_owned(), kind));
    }

    fn settle(&mut self, request_id: &str) {
        self.requests.retain(|(known, _)| known != request_id);
    }
}

/// The rows on display, with the handles that the browser knows.
struct Visit {
    grant: NonZeroU64,
    right: NonZeroU64,
    definitions: Vec<(String, Definition)>,
    assistants: Vec<Assistant>,
    /// The speaking assistant while it can be updated. It cannot be retired
    /// here, so it is not one of the others.
    speaking: Option<Assistant>,
    next: Option<(String, u16)>,
    /// The inventory which was read last, for exactly one shown assistant.
    inventory: Option<(String, Vec<OpenWork>)>,
}

/// The handle, the exact target and what the browser shows of it.
type Assistant = (String, Subject, Value);

/// One item of open work: its handle, its id and whether it can only stay.
struct OpenWork {
    handle: String,
    work: String,
    keep_only: bool,
}

enum Step {
    Change {
        change: Change,
        review: String,
        review_until: Timestamp,
    },
    Resume {
        kind: Option<Kind>,
    },
}

/// One review for the enrolled device. It is sent at most once.
struct Proposal {
    handle: String,
    step: Step,
    request_id: String,
    until: Instant,
    grant: NonZeroU64,
    right: NonZeroU64,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Open {},
    Page { page: String },
    Inventory { assistant: String },
    Preview { change: Wish },
    Apply { review: String },
    Status {},
    Resume { review: String },
}

/// A change in the words of the browser.
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wish {
    Create {
        definition: String,
        name: String,
    },
    /// The move to the installed content of the same definition.
    Update {
        assistant: String,
        definition: String,
    },
    /// Work which is not named here stays open.
    Retire {
        assistant: String,
        end: Vec<String>,
    },
}

/// The host decides about the local right, so this is only a candidate.
fn available(session: &Session) -> bool {
    session.permissions.as_ref().is_some_and(|grant| {
        [Capability::Discover, Capability::ReadConversation]
            .iter()
            .all(|right| grant.capabilities.contains(right))
    })
}

fn needs_device(operation: &Value) -> bool {
    matches!(
        Operation::deserialize(operation),
        Ok(Operation::Apply { .. } | Operation::Resume { .. })
    )
}

fn run<'a>(
    session: &'a mut Session,
    home: &'a Path,
    access: &'a BrowserAccess,
    operation: Value,
) -> Handled<'a> {
    Box::pin(handle(session, home, access, operation))
}

async fn handle(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    operation: Value,
) -> Result<Value> {
    // Any further step ends an earlier review, even an unreadable one.
    let proposal = session.provisioning.proposal.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    if session.chat.pending() {
        return Err(Failure::Unknown);
    }
    match operation {
        Operation::Open {} => open(session, home, None).await,
        Operation::Page { page } => {
            let next = session
                .provisioning
                .visit
                .as_ref()
                .and_then(|visit| Some((visit.right, visit.next.as_ref()?)))
                .filter(|(_, (handle, _))| *handle == page)
                .map(|(right, (_, offset))| (right, *offset))
                .ok_or(Failure::Invalid)?;
            open(session, home, Some(next)).await
        }
        Operation::Inventory { assistant } => inventory(session, home, &assistant).await,
        Operation::Preview { change } => preview(session, home, &change).await,
        Operation::Apply { review } | Operation::Resume { review } => {
            let proposal = proposal
                .filter(|proposal| proposal.handle == review)
                .ok_or(Failure::Review)?;
            confirm(session, home, access, proposal).await
        }
        Operation::Status {} => status(session, home).await,
    }
}

enum Answer {
    Reply(Box<Reply>, Instant),
    /// A display without any further step.
    Status(Value),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Missing {
    /// The function is not installed on the host.
    Function,
    /// The owner has not given this device the local right.
    Right,
}

/// `Failure::from` would end the login for both of these answers.
fn missing(error: &SdkError) -> Option<Missing> {
    match error {
        SdkError::RemoteConnect(error) | SdkError::Rollover(RolloverFailure::Connect(error))
            if error.stage() == RemoteConnectStage::SessionHello
                && matches!(
                    error.kind(),
                    RemoteConnectErrorKind::AuthorityDenied
                        | RemoteConnectErrorKind::UnsupportedRoute
                        | RemoteConnectErrorKind::Protocol
                ) =>
        {
            Some(Missing::Function)
        }
        SdkError::RemoteCall(
            RemoteCallErrorKind::AuthorityRevoked | RemoteCallErrorKind::AuthorityDenied,
        ) => Some(Missing::Right),
        _ => None,
    }
}

fn plain(status: &str) -> Value {
    json!({"status":status})
}

fn grant_revision(session: &Session) -> Result<NonZeroU64> {
    session
        .permissions
        .as_ref()
        .map(|grant| grant.grant_revision)
        .ok_or(Failure::Unsupported)
}

/// One exchange. After a sent confirmation every failure is uncertain.
async fn exchange(
    session: &mut Session,
    home: &Path,
    right: Option<NonZeroU64>,
    action: Call,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let start = Instant::now();
    let lease = session
        .expires
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let until = limit.map_or(lease, |limit| limit.min(lease));
    let writing = action.writes();
    let current = || {
        session.source.verify().is_ok()
            && session.binding.current(home)
            && session
                .grant_until
                .is_some_and(|until| until > Instant::now())
            && session.expires > Instant::now()
            && until > Instant::now()
    };
    if !current() {
        return Err(Failure::Expired);
    }
    let result = session
        .client
        .provisioning_if_current(&session.selection, grant, right, action, current)
        .await;
    let reply = match result {
        Ok(reply) => reply,
        Err(_) if writing => return Ok(Answer::Status(plain("uncertain"))),
        Err(error) => {
            return refused(session, error, right.is_some())
                .await
                .map(Answer::Status);
        }
    };
    if reply.grant_revision != grant
        || right.is_some_and(|right| right != reply.provisioning_revision)
    {
        return Ok(Answer::Status(plain(if writing {
            "uncertain"
        } else {
            "changed"
        })));
    }
    Ok(Answer::Reply(Box::new(reply), start))
}

/// `bound` names a request under a known revision of the local right. The
/// owner may have given the right again since, so only a new view can tell.
async fn refused(session: &mut Session, error: SdkError, bound: bool) -> Result<Value> {
    let missing = missing(&error);
    let failure = Failure::from(error);
    // A withdrawn device grant looks the same. It still ends the login here.
    if matches!(failure, Failure::Denied | Failure::Unsupported) {
        session.refresh_permissions().await?;
    }
    match missing {
        Some(Missing::Function) => Ok(plain("not_offered")),
        Some(Missing::Right) => {
            session.provisioning.withdraw();
            Ok(plain(if bound { "changed" } else { "no_right" }))
        }
        None => match failure {
            Failure::Denied | Failure::Unsupported | Failure::Invalid => Ok(plain("unavailable")),
            failure => Err(failure),
        },
    }
}

/// End of the answer on this device.
fn deadline(
    session: &Session,
    reply: &Reply,
    expires: Timestamp,
    start: Instant,
) -> Result<Instant> {
    // A late answer closes this page only, never the login.
    let until = grant_deadline(start, reply.checked_at, expires)
        .map_err(|_| Failure::Page)?
        .min(session.expires)
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    if until <= Instant::now() {
        return Err(Failure::Page);
    }
    Ok(until)
}

fn millis(until: Instant) -> u128 {
    until.saturating_duration_since(Instant::now()).as_millis()
}

async fn open(
    session: &mut Session,
    home: &Path,
    next: Option<(NonZeroU64, u16)>,
) -> Result<Value> {
    // A further page keeps the assistants, which only the first one lists.
    let shown = session.provisioning.visit.take().filter(|_| next.is_some());
    let action = Call::Inspect {
        offset: next.map_or(0, |(_, offset)| offset),
    };
    let right = next.map(|(right, _)| right);
    let (reply, start) = match exchange(session, home, right, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::View {
        definitions: found,
        next_offset,
        assistants: others,
        last_request,
        ..
    } = reply.result
    else {
        return Err(Failure::Changed);
    };
    let mut definitions = Vec::with_capacity(found.len());
    let mut offered = Vec::with_capacity(found.len());
    for row in found {
        let handle = token()?;
        offered.push(json!({
            "definition":handle, "name":row.name, "description":row.description,
            "id":row.definition.id,
        }));
        definitions.push((handle, row.definition));
    }
    let mut assistants = match shown {
        Some(shown) => shown.assistants,
        None => {
            if session.provisioning.requests.is_empty() {
                let last = last_request.map(|request_id| (request_id, None));
                session.provisioning.requests.extend(last);
            }
            let mut rows = Vec::with_capacity(others.len());
            for row in others {
                let handle = token()?;
                let shown = json!({
                    "assistant":handle, "name":row.name, "paused":row.paused,
                    "instance":row.subject.instance.key.instance_id.as_str(),
                });
                rows.push((handle, row.subject, shown));
            }
            rows
        }
    };
    // An update needs its definition on this page.
    for (_, subject, shown) in &mut assistants {
        shown["update"] = json!(successor(&definitions, subject));
    }
    let speaking = match session.selection.presentation() {
        Some(current) => {
            let subject = Subject {
                instance: current.instance.clone(),
                definition: current.definition.clone(),
                config_revision: current.config_revision,
            };
            speaking_row(&definitions, subject, &current.display_name)?
        }
        None => None,
    };
    let next = next_offset
        .map(|offset| token().map(|handle| (handle, offset)))
        .transpose()?;
    let listed: Vec<_> = speaking
        .iter()
        .chain(&assistants)
        .map(|(_, _, shown)| shown)
        .collect();
    let data = json!({
        "status":"view", "valid_ms":millis(until), "definitions":offered,
        "next":next.as_ref().map(|(handle, _)| handle), "assistants":listed,
        "pending":!session.provisioning.requests.is_empty(),
    });
    session.provisioning.visit = Some(Visit {
        grant: reply.grant_revision,
        right: reply.provisioning_revision,
        definitions,
        assistants,
        speaking,
        next,
        inventory: None,
    });
    Ok(data)
}

/// The shown definition with the same id and another content.
fn successor<'a>(definitions: &'a [(String, Definition)], subject: &Subject) -> Option<&'a str> {
    definitions
        .iter()
        .find(|(_, definition)| updates(definition, subject))
        .map(|(handle, _)| handle.as_str())
}

fn updates(definition: &Definition, subject: &Subject) -> bool {
    definition.id == subject.definition.id && definition.digest != subject.definition.digest
}

/// The host never lists the speaking assistant. It only gets a row for its
/// own update.
fn speaking_row(
    definitions: &[(String, Definition)],
    subject: Subject,
    name: &str,
) -> Result<Option<Assistant>> {
    let Some(update) = successor(definitions, &subject) else {
        return Ok(None);
    };
    let handle = token()?;
    let shown = json!({
        "assistant":handle, "name":name, "paused":false, "current":true, "update":update,
        "instance":subject.instance.key.instance_id.as_str(),
    });
    Ok(Some((handle, subject, shown)))
}

/// The rows on display, unless the grant has changed since.
fn visit(session: &mut Session, grant: NonZeroU64) -> Option<Visit> {
    session
        .provisioning
        .visit
        .take()
        .filter(|visit| visit.grant == grant)
}

async fn inventory(session: &mut Session, home: &Path, assistant: &str) -> Result<Value> {
    let grant = grant_revision(session)?;
    let Some(mut visit) = visit(session, grant) else {
        return Ok(plain("changed"));
    };
    let subject = visit.assistant(assistant).ok_or(Failure::Invalid)?.clone();
    let action = Call::Inventory { subject };
    let (reply, start) = match exchange(session, home, Some(visit.right), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let shown = match &reply.result {
        Outcome::Inventory { inventory } => inventory,
        Outcome::Conflict {} => return Ok(plain("changed")),
        _ => return Err(Failure::Changed),
    };
    let work = open_work(shown)?;
    let mut data = show_inventory(shown, &work);
    data["status"] = json!("inventory");
    data["assistant"] = json!(assistant);
    data["valid_ms"] = json!(millis(until));
    visit.inventory = Some((assistant.to_owned(), work));
    session.provisioning.visit = Some(visit);
    Ok(data)
}

async fn preview(session: &mut Session, home: &Path, wish: &Wish) -> Result<Value> {
    let grant = grant_revision(session)?;
    let Some(visit) = visit(session, grant) else {
        return Ok(plain("changed"));
    };
    let coordinator = session
        .selection
        .presentation()
        .ok_or(Failure::Changed)?
        .instance
        .coordinator
        .clone();
    let change = visit.change(wish, coordinator).ok_or(Failure::Invalid)?;
    let action = Call::Preview {
        change: change.clone(),
    };
    let (reply, start) = match exchange(session, home, Some(visit.right), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let Outcome::Review {
        review,
        review_until,
        preview,
    } = &reply.result
    else {
        // The form can go on after a refusal.
        session.provisioning.visit = Some(visit);
        return outcome(&reply.result, Some(Kind::of(&change)));
    };
    let until = deadline(session, &reply, reply.expires_at.min(*review_until), start)?;
    let shown = match (preview.as_ref(), wish) {
        (Preview::Create { name, storage, .. }, Wish::Create { definition, .. }) => json!({
            "kind":"create", "definition":definition, "name":name, "storage":storage,
        }),
        (Preview::Retire { inventory }, Wish::Retire { assistant, end }) => {
            // The handles of the form name the same work as before.
            let work = visit
                .inventory
                .as_ref()
                .map(|(_, work)| work.as_slice())
                .unwrap_or_default();
            let mut shown = show_inventory(inventory, work);
            shown["kind"] = json!("retire");
            shown["assistant"] = json!(assistant);
            shown["end"] = json!(end);
            shown
        }
        (Preview::Migrate { .. }, Wish::Update { assistant, .. }) => {
            let mut shown = show_update(preview).ok_or(Failure::Changed)?;
            shown["assistant"] = json!(assistant);
            shown
        }
        _ => return Err(Failure::Changed),
    };
    let text = summary(&change, preview).ok_or(Failure::Changed)?;
    let request_id = token()?;
    let step = Step::Change {
        change,
        review: review.clone(),
        review_until: *review_until,
    };
    let right = visit.right;
    let (handle, fingerprint) = propose(session, home, step, request_id, right, until, &text)?;
    session.provisioning.visit = Some(visit);
    Ok(json!({
        "status":"review", "review":handle, "change":shown, "fingerprint":fingerprint,
        "valid_ms":millis(until),
    }))
}

/// Register one exact step for the enrolled device.
fn propose(
    session: &mut Session,
    home: &Path,
    step: Step,
    request_id: String,
    right: NonZeroU64,
    until: Instant,
    text: &str,
) -> Result<(String, String)> {
    let grant = grant_revision(session)?;
    let handle = token()?;
    let change = match &step {
        Step::Change { change, review, .. } => Some((change, review)),
        Step::Resume { .. } => None,
    };
    let bytes = serde_json::to_vec(&(
        "web/provisioning/v1",
        &session.binding,
        &session.selected,
        grant,
        right,
        &request_id,
        change,
    ))
    .map_err(|_| Failure::Invalid)?;
    let fingerprint = blake3::hash(&Zeroizing::new(bytes)).to_hex().to_string();
    session
        .binding
        .reviews(
            home,
            vec![pairing::Review {
                id: handle.clone(),
                summary: format!("{text} · Prüfsumme {fingerprint}"),
            }],
        )
        .map_err(|_| Failure::Review)?;
    session.provisioning.proposal = Some(Proposal {
        handle: handle.clone(),
        step,
        request_id,
        until,
        grant,
        right,
    });
    Ok((handle, fingerprint))
}

/// The proposal was already taken out, so this sends it at most once.
async fn confirm(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    proposal: Proposal,
) -> Result<Value> {
    session.provisioning.visit = None;
    if proposal.grant != grant_revision(session)? {
        return Err(Failure::Review);
    }
    if proposal.until <= Instant::now() {
        return Err(Failure::Page);
    }
    session
        .binding
        .authorize(
            home,
            &proposal.handle,
            access.code.as_deref().ok_or(Failure::Review)?,
        )
        .map_err(|_| Failure::Review)?;
    // Known before anything is sent, so that a lost answer can be checked.
    let request_id = proposal.request_id.clone();
    let resumed = matches!(proposal.step, Step::Resume { .. });
    let kind = match &proposal.step {
        Step::Change { change, .. } => Some(Kind::of(change)),
        Step::Resume { kind } => *kind,
    };
    session.provisioning.track(&request_id, kind);
    let action = match proposal.step {
        Step::Change {
            change,
            review,
            review_until,
        } => Call::Apply {
            change,
            review,
            review_until,
            request_id: proposal.request_id,
        },
        Step::Resume { .. } => Call::Resume {
            request_id: proposal.request_id,
        },
    };
    let answer = exchange(
        session,
        home,
        Some(proposal.right),
        action,
        Some(proposal.until),
    )
    .await;
    let answer = match answer {
        Ok(answer) => answer,
        Err(failure) => {
            // Nothing was sent, so a new request has nothing to check.
            if !resumed {
                session.provisioning.settle(&request_id);
            }
            return Err(failure);
        }
    };
    let reply = match answer {
        Answer::Reply(reply, _) => reply,
        Answer::Status(status) => return Ok(status),
    };
    if finished(&reply.result) {
        session.provisioning.settle(&request_id);
    }
    outcome(&reply.result, kind)
}

/// Only asks. It never sends or continues a change.
async fn status(session: &mut Session, home: &Path) -> Result<Value> {
    let Some((request_id, kind)) = session.provisioning.requests.last().cloned() else {
        return Ok(plain("unknown"));
    };
    let action = Call::Status {
        request_id: request_id.clone(),
    };
    let (reply, start) = match exchange(session, home, None, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        // The running gateway refuses an updated assistant until its next
        // start. That says nothing about the change.
        Answer::Status(_) if kind == Some(Kind::Update) => return Ok(plain("uncertain")),
        Answer::Status(status) => return Ok(status),
    };
    if finished(&reply.result) {
        session.provisioning.settle(&request_id);
    }
    if !matches!(reply.result, Outcome::InProgress { interrupted: true }) {
        return outcome(&reply.result, kind);
    }
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let (handle, fingerprint) = propose(
        session,
        home,
        Step::Resume { kind },
        request_id,
        reply.provisioning_revision,
        until,
        "Unterbrochene Änderung an deinen UIAs fortsetzen",
    )?;
    Ok(json!({
        "status":"interrupted", "review":handle, "fingerprint":fingerprint,
        "valid_ms":millis(until),
    }))
}

/// Whether the host has reported a final outcome of a request.
fn finished(result: &Outcome) -> bool {
    matches!(
        result,
        Outcome::Applied { .. } | Outcome::Refused { .. } | Outcome::Conflict {}
    )
}

fn outcome(result: &Outcome, kind: Option<Kind>) -> Result<Value> {
    Ok(match result {
        Outcome::Applied {
            instance,
            config_revision,
            ..
        } => json!({
            "status":"applied", "instance":instance.key.instance_id.as_str(),
            "effect":match kind {
                // Only a new assistant has its first configuration.
                _ if *config_revision == NonZeroU64::MIN => "created",
                Some(Kind::Create) => "created",
                Some(Kind::Update) => "updated",
                Some(Kind::Retire) => "retired",
                None => "changed",
            },
        }),
        Outcome::InProgress { interrupted: false } => plain("in_progress"),
        // The status offers the review to continue.
        Outcome::InProgress { interrupted: true } => plain("stopped"),
        Outcome::Unknown {} => plain("unknown"),
        Outcome::Refused { reason } => json!({"status":"refused", "reason":reason}),
        Outcome::Conflict {} => plain("changed"),
        // The right of this device is older than updates.
        Outcome::Protected {} if kind == Some(Kind::Update) => plain("update_right"),
        Outcome::Protected {} => plain("protected"),
        Outcome::View { .. } | Outcome::Inventory { .. } | Outcome::Review { .. } => {
            return Err(Failure::Changed);
        }
    })
}

fn open_work(inventory: &Inventory) -> Result<Vec<OpenWork>> {
    inventory
        .open_work
        .iter()
        .map(|row| {
            Ok(OpenWork {
                handle: token()?,
                work: row.work.clone(),
                keep_only: row.keep_only,
            })
        })
        .collect()
}

/// An unknown number stays null. It is never shown as zero.
fn show_inventory(inventory: &Inventory, work: &[OpenWork]) -> Value {
    let rows: Vec<_> = inventory
        .open_work
        .iter()
        .map(|row| {
            let handle = work
                .iter()
                .find(|known| known.work == row.work)
                .map(|known| &known.handle);
            json!({"work":handle, "state":row.state, "keep_only":row.keep_only})
        })
        .collect();
    let areas: Vec<_> = inventory
        .counts
        .iter()
        .map(|row| json!({"area":row.area, "count":row.count}))
        .collect();
    json!({
        "open_work":rows, "open_work_total":inventory.open_work_total, "areas":areas,
        "complete":inventory.complete(),
    })
}

/// A side without a value stays null. The host names an unknown one itself.
fn show_update(preview: &Preview) -> Option<Value> {
    let Preview::Migrate {
        from,
        to,
        persona,
        policy,
        tools_added,
        tools_removed,
        disclosures_ended,
        grants_ended,
    } = preview
    else {
        return None;
    };
    let persona: Vec<_> = persona
        .iter()
        .map(|row| {
            json!({
                "field":row.field, "language":row.language,
                "previous":row.previous, "current":row.current,
            })
        })
        .collect();
    let policy: Vec<_> = policy
        .iter()
        .map(|row| json!({"name":row.name, "previous":row.previous, "current":row.current}))
        .collect();
    Some(json!({
        // JavaScript would round a large revision.
        "kind":"update", "from":from.revision.to_string(), "to":to.revision.to_string(),
        "persona":persona, "policy":policy,
        "tools_added":tools_added, "tools_removed":tools_removed,
        "disclosures_ended":disclosures_ended, "grants_ended":grants_ended,
    }))
}

/// Shown on the enrolled device next to the checksum. None if the preview
/// belongs to another kind of change.
fn summary(change: &Change, preview: &Preview) -> Option<String> {
    Some(match change {
        Change::Create {
            definition, name, ..
        } => format!(
            "Neue UIA anlegen: {name} · Definition {} · ohne Modell und ohne Gerätezugriff · erscheint nach dem nächsten Start des Gateways",
            definition.id
        ),
        Change::Retire { subject, open_work } => {
            let ended = open_work.iter().filter(|row| !row.keep).count();
            format!(
                "UIA {} endgültig stilllegen · offene Arbeit beenden: {ended}, offen lassen: {} · gespeicherte Daten bleiben auf dem Server",
                subject.instance.key.instance_id.as_str(),
                open_work.len() - ended
            )
        }
        Change::Migrate { subject, .. } => {
            let Preview::Migrate {
                from,
                to,
                disclosures_ended,
                grants_ended,
                ..
            } = preview
            else {
                return None;
            };
            format!(
                "UIA {} auf die neue Fassung ihrer Definition umstellen · Definition {}, Fassung {} auf {} · mindestens {} Freigaben enden · wirksam nach dem nächsten Start des Gateways",
                subject.instance.key.instance_id.as_str(),
                to.id,
                from.revision,
                to.revision,
                u32::from(*disclosures_ended) + u32::from(*grants_ended)
            )
        }
    })
}

impl Visit {
    /// Never the speaking assistant.
    fn assistant(&self, handle: &str) -> Option<&Subject> {
        self.assistants
            .iter()
            .find(|(known, ..)| known == handle)
            .map(|(_, subject, _)| subject)
    }

    /// None if the browser names something that is not on display.
    fn change(&self, wish: &Wish, coordinator: CoordinatorRef) -> Option<Change> {
        match wish {
            Wish::Create { definition, name } => Some(Change::Create {
                definition: self
                    .definitions
                    .iter()
                    .find(|(known, _)| known == definition)
                    .map(|(_, definition)| definition.clone())?,
                name: name.clone(),
                model: None,
                coordinator,
            }),
            Wish::Update {
                assistant,
                definition,
            } => {
                let (_, subject, _) = self
                    .assistants
                    .iter()
                    .chain(&self.speaking)
                    .find(|(known, ..)| known == assistant)?;
                let (_, target) = self
                    .definitions
                    .iter()
                    .find(|(known, _)| known == definition)?;
                updates(target, subject).then(|| Change::Migrate {
                    subject: subject.clone(),
                    target: target.clone(),
                })
            }
            Wish::Retire { assistant, end } => {
                let (read, work) = self.inventory.as_ref()?;
                let known = |handle: &String| work.iter().any(|row| row.handle == *handle);
                if read != assistant || !end.iter().all(known) {
                    return None;
                }
                let open_work = work
                    .iter()
                    .map(|row| {
                        let keep = !end.contains(&row.handle);
                        (keep || !row.keep_only).then(|| AssistantOpenWorkDecision {
                            work: row.work.clone(),
                            keep,
                        })
                    })
                    .collect::<Option<_>>()?;
                Some(Change::Retire {
                    subject: self.assistant(assistant)?.clone(),
                    open_work,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    fn subject(id: &str) -> serde_json::Result<Subject> {
        serde_json::from_value(json!({
            "instance":{
                "key":{
                    "scope":{
                        "issuer":"host", "issuer_key_fingerprint":vec![1u8; 32],
                        "tenant":"tenant", "user_id":"owner",
                    },
                    "instance_id":id,
                },
                "coordinator":{"node":"host", "key_fingerprint":vec![1u8; 32], "epoch":1},
            },
            "definition":{"id":"personal", "revision":1, "digest":"ab".repeat(32)},
            "config_revision":2,
        }))
    }

    fn stored() -> serde_json::Result<Inventory> {
        serde_json::from_value(json!({
            "open_work":[
                {"work":"work-1", "state":"running"},
                {"work":"work-2", "state":"uncertain", "keep_only":true},
            ],
            "open_work_total":2,
            "counts":[{"area":"groups", "count":0}, {"area":"shared"}],
        }))
    }

    fn shown() -> TestResult<Visit> {
        let row = |handle: &str, work: &str, keep_only| OpenWork {
            handle: handle.into(),
            work: work.into(),
            keep_only,
        };
        Ok(Visit {
            grant: NonZeroU64::MIN,
            right: NonZeroU64::MIN,
            definitions: vec![(
                "definition".into(),
                serde_json::from_value(json!({"id":"personal", "digest":"ab".repeat(32)}))?,
            )],
            assistants: vec![
                ("old".into(), subject("old-1")?, json!({"assistant":"old"})),
                (
                    "other".into(),
                    subject("old-2")?,
                    json!({"assistant":"other"}),
                ),
            ],
            speaking: None,
            next: None,
            inventory: Some((
                "old".into(),
                vec![row("a", "work-1", false), row("b", "work-2", true)],
            )),
        })
    }

    #[test]
    fn only_a_confirmation_needs_the_device() {
        for (operation, device) in [
            (json!({"op":"open"}), false),
            (json!({"op":"page", "page":"p"}), false),
            (json!({"op":"inventory", "assistant":"a"}), false),
            (
                json!({"op":"preview", "change":{"kind":"retire", "assistant":"a", "end":[]}}),
                false,
            ),
            (
                json!({"op":"preview", "change":{
                    "kind":"update", "assistant":"a", "definition":"d",
                }}),
                false,
            ),
            (json!({"op":"apply", "review":"r"}), true),
            (json!({"op":"status"}), false),
            (json!({"op":"resume", "review":"r"}), true),
            (json!({"op":"resume"}), false),
            (Value::Null, false),
        ] {
            assert_eq!(needs_device(&operation), device, "{operation}");
        }
    }

    #[test]
    fn unknown_operations_and_fields_are_refused() {
        for operation in [
            json!({"op":"retire"}),
            json!({"op":"open", "provisioning_revision":1}),
            json!({"op":"status", "request_id":"r"}),
            json!({"op":"apply", "review":"r", "change":{}}),
            json!({"op":"preview", "change":{"kind":"migrate", "assistant":"a"}}),
            json!({"op":"preview", "change":{"kind":"update", "assistant":"a"}}),
            json!({"op":"preview", "change":{
                "kind":"create", "definition":"d", "name":"Mira", "model":"m",
            }}),
        ] {
            assert!(serde_json::from_value::<Operation>(operation).is_err());
        }
    }

    #[test]
    fn a_change_names_only_what_is_on_display() -> TestResult {
        let visit = shown()?;
        let coordinator = subject("old-1")?.instance.coordinator;
        let change = |wish: Value| -> serde_json::Result<Option<Change>> {
            Ok(visit.change(&serde_json::from_value(wish)?, coordinator.clone()))
        };
        assert!(matches!(
            change(json!({"kind":"create", "definition":"definition", "name":"Nora"}))?,
            Some(Change::Create { model: None, .. })
        ));
        let Some(Change::Retire { open_work, .. }) =
            change(json!({"kind":"retire", "assistant":"old", "end":["a"]}))?
        else {
            return Err("no retirement".into());
        };
        // Work without a choice stays open.
        assert!(!open_work[0].keep && open_work[1].keep);
        for refused in [
            json!({"kind":"create", "definition":"other", "name":"Nora"}),
            json!({"kind":"retire", "assistant":"old", "end":["b"]}),
            json!({"kind":"retire", "assistant":"old", "end":["c"]}),
            // Its inventory was not read.
            json!({"kind":"retire", "assistant":"other", "end":[]}),
        ] {
            assert!(change(refused)?.is_none());
        }
        Ok(())
    }

    fn definition(id: &str, digest: &str) -> serde_json::Result<Definition> {
        serde_json::from_value(json!({"id":id, "digest":digest.repeat(32)}))
    }

    #[test]
    fn an_update_names_other_content_of_the_same_definition() -> TestResult {
        let mut visit = shown()?;
        visit.definitions = vec![
            ("same".into(), definition("personal", "ab")?),
            ("foreign".into(), definition("other", "cd")?),
            ("new".into(), definition("personal", "cd")?),
        ];
        visit.speaking =
            speaking_row(&visit.definitions, subject("self")?, "Mira").map_err(|_| "no row")?;
        let (speaking, _, row) = visit.speaking.as_ref().ok_or("not offered")?;
        let speaking = speaking.clone();
        assert_eq!(row["update"], json!("new"));
        assert_eq!(row["current"], json!(true));

        let coordinator = subject("old-1")?.instance.coordinator;
        let change = |assistant: &str, definition: &str| {
            let wish = Wish::Update {
                assistant: assistant.into(),
                definition: definition.into(),
            };
            visit.change(&wish, coordinator.clone())
        };
        for assistant in ["old", speaking.as_str()] {
            assert!(matches!(
                change(assistant, "new"),
                Some(Change::Migrate { target, .. }) if target == visit.definitions[2].1
            ));
        }
        for (assistant, definition) in [
            ("old", "same"),
            ("old", "foreign"),
            ("old", "unknown"),
            ("unknown", "new"),
        ] {
            assert!(change(assistant, definition).is_none());
        }
        // Its open work is never read, so it cannot be retired either.
        assert!(visit.assistant(&speaking).is_none());
        // Without new content it has no row.
        assert!(
            speaking_row(&visit.definitions[..2], subject("self")?, "Mira")
                .map_err(|_| "no row")?
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn the_browser_and_the_device_see_what_an_update_does() -> TestResult {
        let preview: Preview = serde_json::from_value(json!({
            "kind":"migrate",
            "from":{"id":"personal", "revision":1, "digest":"ab".repeat(32)},
            "to":{"id":"personal", "revision":2, "digest":"cd".repeat(32)},
            "persona":[{"field":"humor", "current":{"kind":"text", "text":"dry"}}],
            "policy":[{"name":"previous_definition", "current":"unknown"}],
            "tools_added":["send"], "tools_removed":[],
            "disclosures_ended":3, "grants_ended":4,
        }))?;
        let data = show_update(&preview).ok_or("no display")?;
        assert_eq!(data["from"], json!("1"));
        assert_eq!(data["to"], json!("2"));
        assert_eq!(
            data["persona"][0],
            json!({
                "field":"humor", "language":null, "previous":null,
                "current":{"kind":"text", "text":"dry"},
            })
        );
        assert_eq!(
            data["policy"][0],
            json!({"name":"previous_definition", "previous":null, "current":"unknown"})
        );
        assert_eq!(data["tools_added"], json!(["send"]));

        let change = Change::Migrate {
            subject: subject("old-1")?,
            target: definition("personal", "cd")?,
        };
        let text = summary(&change, &preview).ok_or("no summary")?;
        for part in [
            "UIA old-1",
            "Fassung 1 auf 2",
            "mindestens 7 Freigaben enden",
            "nach dem nächsten Start des Gateways",
        ] {
            assert!(text.contains(part), "{part}: {text}");
        }
        let other = Preview::Retire {
            inventory: stored()?,
        };
        assert!(summary(&change, &other).is_none());
        assert!(show_update(&other).is_none());
        Ok(())
    }

    #[test]
    fn a_result_names_only_a_known_kind() -> TestResult {
        let effect = |revision: u64, kind| -> TestResult<Value> {
            let subject = subject("old-1")?;
            let result: Outcome = serde_json::from_value(json!({
                "kind":"applied", "instance":subject.instance, "definition":subject.definition,
                "config_revision":revision, "receipt":"cd".repeat(32), "replayed":false,
            }))?;
            let shown = outcome(&result, kind).map_err(|_| "no display")?;
            Ok(shown["effect"].clone())
        };
        assert_eq!(effect(1, None)?, "created");
        assert_eq!(effect(3, Some(Kind::Update))?, "updated");
        assert_eq!(effect(3, Some(Kind::Retire))?, "retired");
        assert_eq!(effect(3, None)?, "changed");
        let protected = |kind| outcome(&Outcome::Protected {}, kind).map_err(|_| "no display");
        assert_eq!(protected(Some(Kind::Update))?, plain("update_right"));
        assert_eq!(protected(Some(Kind::Retire))?, plain("protected"));
        assert_eq!(protected(None)?, plain("protected"));
        Ok(())
    }

    #[test]
    fn an_unknown_number_stays_null() -> TestResult {
        let mut inventory = stored()?;
        let data = show_inventory(&inventory, &[]);
        assert_eq!(data["areas"][0], json!({"area":"groups", "count":0}));
        assert_eq!(data["areas"][1], json!({"area":"shared", "count":null}));
        assert_eq!(data["complete"], json!(false));
        // No work id reaches the browser.
        assert!(!data.to_string().contains("work-1"));
        inventory.open_work_total = None;
        assert!(show_inventory(&inventory, &[])["open_work_total"].is_null());
        Ok(())
    }

    #[test]
    fn a_missing_right_does_not_look_like_a_lost_function() {
        assert_eq!(
            missing(&SdkError::RemoteCall(RemoteCallErrorKind::AuthorityRevoked)),
            Some(Missing::Right)
        );
        assert_eq!(
            missing(&SdkError::RemoteCall(RemoteCallErrorKind::Transport)),
            None
        );
    }

    #[test]
    fn only_a_final_outcome_ends_the_check() -> TestResult {
        assert!(finished(&Outcome::Conflict {}));
        for open in [
            Outcome::Unknown {},
            Outcome::InProgress { interrupted: true },
            Outcome::InProgress { interrupted: false },
            Outcome::Protected {},
        ] {
            assert!(!finished(&open));
        }
        let status = |result: Outcome| outcome(&result, None).map_err(|_| "no display");
        assert_eq!(status(Outcome::Unknown {})?, plain("unknown"));
        assert_eq!(status(Outcome::Conflict {})?, plain("changed"));
        Ok(())
    }

    #[test]
    fn another_view_keeps_the_request_with_an_unknown_outcome() -> TestResult {
        let mut state = State {
            visit: Some(shown()?),
            proposal: None,
            requests: vec![("request-1".into(), Some(Kind::Update))],
        };
        state.withdraw();
        assert!(state.visit.is_none());
        assert_eq!(
            state.requests,
            [("request-1".to_owned(), Some(Kind::Update))]
        );
        Ok(())
    }

    #[test]
    fn a_settled_request_leaves_an_earlier_unknown_one() {
        let mut state = State::default();
        for request in ["request-1", "request-2", "request-1"] {
            state.track(request, Some(Kind::Create));
        }
        let known = |state: &State| -> Vec<String> {
            state.requests.iter().map(|(known, _)| known.clone()).collect()
        };
        assert_eq!(known(&state), ["request-2", "request-1"]);
        state.settle("request-1");
        assert_eq!(known(&state), ["request-2"]);
    }
}
