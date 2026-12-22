//! Adding or retiring an assistant of the same owner. The browser only sees
//! random handles. Request ids, revisions and the review token stay in this
//! bridge. A change is previewed, confirmed on the enrolled device and sent
//! once. Its outcome is only ever asked for, never sent again.

use std::{
    num::NonZeroU64,
    path::Path,
    time::{Duration, Instant},
};

use harw_tui::hosted::HostedConnector as _;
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
    /// Requests without a final outcome, the newest last.
    requests: Vec<String>,
}

impl State {
    /// Another view was opened.
    pub(in super::super) fn withdraw(&mut self) {
        self.visit = None;
        self.proposal = None;
    }

    /// Makes this the next request to check. An earlier one stays.
    fn track(&mut self, request_id: &str) {
        self.settle(request_id);
        self.requests.push(request_id.to_owned());
    }

    fn settle(&mut self, request_id: &str) {
        self.requests.retain(|known| known != request_id);
    }
}

/// The rows on display, with the handles that the browser knows.
struct Visit {
    grant: NonZeroU64,
    right: NonZeroU64,
    definitions: Vec<(String, Definition)>,
    /// The last field is exactly what the browser shows.
    assistants: Vec<(String, Subject, Value)>,
    next: Option<(String, u16)>,
    /// The inventory which was read last, for exactly one shown assistant.
    inventory: Option<(String, Vec<OpenWork>)>,
}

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
    Resume,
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
    let assistants = match shown {
        Some(shown) => shown.assistants,
        None => {
            if session.provisioning.requests.is_empty() {
                session.provisioning.requests.extend(last_request);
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
    let next = next_offset
        .map(|offset| token().map(|handle| (handle, offset)))
        .transpose()?;
    let listed: Vec<_> = assistants.iter().map(|(_, _, shown)| shown).collect();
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
        next,
        inventory: None,
    });
    Ok(data)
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
        return outcome(&reply.result);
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
        _ => return Err(Failure::Changed),
    };
    let text = summary(&change);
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
        Step::Resume => None,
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
    session.provisioning.track(&request_id);
    let resumed = matches!(proposal.step, Step::Resume);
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
        Step::Resume => Call::Resume {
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
    outcome(&reply.result)
}

/// Only asks. It never sends or continues a change.
async fn status(session: &mut Session, home: &Path) -> Result<Value> {
    let Some(request_id) = session.provisioning.requests.last().cloned() else {
        return Ok(plain("unknown"));
    };
    let action = Call::Status {
        request_id: request_id.clone(),
    };
    let (reply, start) = match exchange(session, home, None, action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    if finished(&reply.result) {
        session.provisioning.settle(&request_id);
    }
    if !matches!(reply.result, Outcome::InProgress { interrupted: true }) {
        return outcome(&reply.result);
    }
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let (handle, fingerprint) = propose(
        session,
        home,
        Step::Resume,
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

fn outcome(result: &Outcome) -> Result<Value> {
    Ok(match result {
        Outcome::Applied {
            instance,
            config_revision,
            ..
        } => json!({
            "status":"applied", "instance":instance.key.instance_id.as_str(),
            // A new assistant starts with its first configuration.
            "created":*config_revision == NonZeroU64::MIN,
        }),
        Outcome::InProgress { interrupted: false } => plain("in_progress"),
        // The status offers the review to continue.
        Outcome::InProgress { interrupted: true } => plain("stopped"),
        Outcome::Unknown {} => plain("unknown"),
        Outcome::Refused { reason } => json!({"status":"refused", "reason":reason}),
        Outcome::Conflict {} => plain("changed"),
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

/// Shown on the enrolled device next to the checksum.
fn summary(change: &Change) -> String {
    match change {
        Change::Create {
            definition, name, ..
        } => format!(
            "Neue UIA anlegen: {name} · Definition {} · ohne Modell und ohne Gerätezugriff",
            definition.id
        ),
        Change::Retire { subject, open_work } => {
            let ended = open_work.iter().filter(|row| !row.keep).count();
            format!(
                "UIA {} endgültig stilllegen · offene Arbeit beenden: {ended}, offen lassen: {}",
                subject.instance.key.instance_id.as_str(),
                open_work.len() - ended
            )
        }
        Change::Migrate { subject, .. } => format!(
            "UIA {} umstellen",
            subject.instance.key.instance_id.as_str()
        ),
    }
}

impl Visit {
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

    type TestResult = std::result::Result<(), Box<dyn std::error::Error>>;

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

    fn shown() -> std::result::Result<Visit, Box<dyn std::error::Error>> {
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
        let status = |result: Outcome| outcome(&result).map_err(|_| "no display");
        assert_eq!(status(Outcome::Unknown {})?, plain("unknown"));
        assert_eq!(status(Outcome::Conflict {})?, plain("changed"));
        Ok(())
    }

    #[test]
    fn another_view_keeps_the_request_with_an_unknown_outcome() -> TestResult {
        let mut state = State {
            visit: Some(shown()?),
            proposal: None,
            requests: vec!["request-1".into()],
        };
        state.withdraw();
        assert!(state.visit.is_none());
        assert_eq!(state.requests, ["request-1"]);
        Ok(())
    }

    #[test]
    fn a_settled_request_leaves_an_earlier_unknown_one() {
        let mut state = State::default();
        for request in ["request-1", "request-2", "request-1"] {
            state.track(request);
        }
        assert_eq!(state.requests, ["request-2", "request-1"]);
        state.settle("request-1");
        assert_eq!(state.requests, ["request-2"]);
    }
}
