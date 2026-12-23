//! Teams that work with the assistant. The browser names rows and people by
//! random handles only. Ids, revisions, the sharing revision and the review
//! token stay in this bridge. One section is one host read, and a previewed
//! change is sent once.

use std::{
    num::{NonZeroU32, NonZeroU64},
    path::Path,
    time::{Duration, Instant},
};

use harw_protocol::uia::{
    AssistantContributionResult, AssistantRequestGrant, AssistantRequestMode,
    AssistantResultComparison, AssistantStepEvidence, AssistantStepProposal, AssistantTask,
    AssistantTaskOutcome, AssistantTaskRecipient,
};
use harw_tui::hosted::HostedConnector as _;
use harw_types::{ContentDigest, WorkId};
use harwness_sdk::{
    ASSISTANT_COOPERATION_ROWS, AssistantBlockedReason, AssistantContribution,
    AssistantContributionKind as Kind, AssistantContributionReceipt, AssistantContributionSpec,
    AssistantCooperationAction as Call, AssistantCooperationChange as Change,
    AssistantCooperationGrant as Grant, AssistantCooperationReply as Reply,
    AssistantCooperationRequest, AssistantCooperationResult as Outcome, AssistantGroup as Group,
    AssistantGroupBudget, AssistantGroupContent, AssistantGroupGoal, AssistantGroupMember,
    AssistantGroupRole, AssistantInstanceId, RemoteCallErrorKind, RemoteConnectErrorKind,
    RemoteConnectStage, RolloverFailure, SdkError,
};
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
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

/// Belongs to one selection and ends with it.
#[derive(Default)]
pub(in super::super) struct State {
    refused: Refusal,
    visit: Option<Visit>,
    proposal: Option<Proposal>,
}

/// A refused function explains itself once and is hidden afterwards, until the
/// assistant is selected again.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Refusal {
    #[default]
    No,
    Explained,
    Hidden,
}

impl State {
    /// Another view was opened.
    pub(in super::super) fn withdraw(&mut self) {
        self.visit = None;
        self.proposal = None;
        if self.refused == Refusal::Explained {
            self.refused = Refusal::Hidden;
        }
    }
}

/// The one section on display. A draft may outlive its time, because the host
/// compares every revision again.
struct Visit {
    grant: NonZeroU64,
    share: NonZeroU64,
    writable: bool,
    checked: Timestamp,
    own: AssistantInstanceId,
    people: Vec<Person>,
    /// The rows of the page and after them those of the last comparison.
    rows: Vec<(String, Row)>,
    /// How many of the rows belong to the page.
    listed: usize,
    /// The following page of the same section.
    next: Option<Call>,
}

struct Person {
    handle: String,
    instance: AssistantInstanceId,
    name: String,
}

enum Row {
    Group(Group),
    Grant(Grant),
    Contribution(AssistantContribution),
    Proposal(Box<AssistantStepProposal>),
    Evidence(AssistantStepEvidence),
    Permission(AssistantRequestGrant),
}

/// One host preview. It is sent at most once.
struct Proposal {
    handle: String,
    digest: blake3::Hash,
    change: Change,
    review: String,
    review_until: Timestamp,
    until: Instant,
    grant: NonZeroU64,
    share: NonZeroU64,
    device: bool,
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Operation {
    Open {},
    /// The first page of a section, of one shown team or of all.
    Section {
        section: Section,
        team: Option<String>,
    },
    Next {},
    Receipt {
        row: String,
    },
    /// Every answer to the task of one shown contribution.
    Compare {
        row: String,
    },
    Preview {
        change: Wish,
    },
    Apply {
        review: String,
        change: Wish,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
enum Section {
    Teams,
    Archived,
    Grants,
    Contributions,
    Proposals,
    Evidence,
    /// Permissions to ask, always of all teams.
    Permissions,
}

/// A change in the words of the browser. Counts are decimal strings, because
/// a number of the browser cannot hold every one of them.
#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Wish {
    Create {
        /// Without a name the bridge derives one from the content.
        id: Option<String>,
        form: Form,
    },
    Update {
        row: String,
        form: Form,
    },
    Reassign {
        row: String,
        member: String,
    },
    Archive {
        row: String,
    },
    Propose {
        row: String,
    },
    Link {
        row: String,
    },
    Revoke {
        row: String,
    },
    Cancel {
        row: String,
    },
    Request {
        row: String,
        brief: String,
        criteria: Vec<String>,
        dependencies: Vec<String>,
        artifacts: Vec<String>,
        max_tokens: String,
        wall_secs: u32,
        /// Without a duration as long as the grant.
        lifetime_secs: Option<u32>,
    },
    /// The same task for the assistants of several shown grants.
    Assign {
        rows: Vec<Share>,
        brief: String,
        criteria: Vec<String>,
        dependencies: Vec<String>,
        artifacts: Vec<String>,
        /// Without a duration as long as each grant.
        lifetime_secs: Option<u32>,
    },
    Approve {
        row: String,
    },
    /// Let the selected assistant ask a member of a shown team by itself.
    Allow {
        row: String,
        member: String,
        purpose: Kind,
        mode: AssistantRequestMode,
        max_requests: u32,
        max_tokens: String,
        /// Without a duration it stands until it is withdrawn.
        lifetime_secs: Option<u32>,
    },
    Withdraw {
        row: String,
    },
}

/// One assistant of a task, named by its grant, with its own limits.
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Share {
    row: String,
    max_tokens: String,
    wall_secs: u32,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Form {
    name: String,
    members: Vec<Member>,
    coordinator: String,
    goal: Goal,
    max_tokens: String,
    wall_secs: u32,
    /// Without a duration the stored deadline stays.
    lifetime_secs: Option<u32>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Member {
    person: String,
    role: AssistantGroupRole,
}

#[derive(Deserialize, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Goal {
    Text {
        text: String,
    },
    Plan {
        project: String,
        plan: String,
        revision: String,
    },
}

impl Wish {
    /// Only a change that can add something needs the enrolled device.
    fn needs_device(&self) -> bool {
        match self {
            Self::Create { .. }
            | Self::Update { .. }
            | Self::Reassign { .. }
            | Self::Request { .. }
            | Self::Assign { .. }
            | Self::Approve { .. }
            | Self::Propose { .. }
            | Self::Link { .. }
            | Self::Allow { .. } => true,
            Self::Archive { .. }
            | Self::Revoke { .. }
            | Self::Cancel { .. }
            | Self::Withdraw { .. } => false,
        }
    }
}

/// The host decides about the release, so this is only a candidate.
fn available(session: &Session) -> bool {
    session.teams.refused != Refusal::Hidden
        && session.permissions.as_ref().is_some_and(|grant| {
            [
                Capability::Discover,
                Capability::ReadConversation,
                Capability::SendMessage,
            ]
            .iter()
            .all(|right| grant.capabilities.contains(right))
        })
}

fn needs_device(operation: &Value) -> bool {
    matches!(
        Operation::deserialize(operation),
        Ok(Operation::Apply { change, .. }) if change.needs_device()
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
    // Any further step ends an earlier preview, even an unreadable one.
    let proposal = session.teams.proposal.take();
    let operation: Operation = serde_json::from_value(operation).map_err(|_| Failure::Invalid)?;
    if session.chat.pending() {
        return Err(Failure::Unknown);
    }
    match operation {
        Operation::Open {} => {
            session.teams.visit = None;
            page(session, home, first(Section::Teams, None), None).await
        }
        Operation::Section { section, team } => {
            let visit = session.teams.visit.take();
            let group = match team {
                None => None,
                Some(handle) => {
                    let Some(visit) = visit else {
                        return Ok(changed());
                    };
                    match visit.row(&handle) {
                        Some(Row::Group(group)) => Some(group.id.clone()),
                        _ => return Err(Failure::Invalid),
                    }
                }
            };
            if group.is_some()
                && matches!(
                    section,
                    Section::Teams | Section::Archived | Section::Permissions
                )
            {
                return Err(Failure::Invalid);
            }
            page(session, home, first(section, group), None).await
        }
        Operation::Next {} => {
            let grant = grant_revision(session)?;
            let Some(visit) = session.teams.visit.take().filter(|v| v.grant == grant) else {
                return Ok(changed());
            };
            let next = visit.next.ok_or(Failure::Invalid)?;
            page(session, home, next, Some(visit.share)).await
        }
        Operation::Receipt { row } => receipt(session, home, &row).await,
        Operation::Compare { row } => compare(session, home, &row).await,
        Operation::Preview { change } => preview(session, home, &change).await,
        Operation::Apply { review, change } => {
            let proposal = proposal.ok_or(Failure::Review)?;
            apply(session, home, access, proposal, &review, &change).await
        }
    }
}

fn first(section: Section, group: Option<String>) -> Call {
    let offset = 0;
    match section {
        Section::Teams => Call::Groups {
            archived: false,
            offset,
        },
        Section::Archived => Call::Groups {
            archived: true,
            offset,
        },
        Section::Grants => Call::Grants { group, offset },
        Section::Contributions => Call::Contributions { group, offset },
        Section::Proposals => Call::Proposals { group, offset },
        Section::Evidence => Call::Evidence { group, offset },
        Section::Permissions => Call::Requests { offset },
    }
}

/// The same section from another row on.
fn at(call: &Call, offset: u16) -> Option<Call> {
    Some(match call {
        Call::Groups { archived, .. } => Call::Groups {
            archived: *archived,
            offset,
        },
        Call::Grants { group, .. } => Call::Grants {
            group: group.clone(),
            offset,
        },
        Call::Contributions { group, .. } => Call::Contributions {
            group: group.clone(),
            offset,
        },
        Call::Proposals { group, .. } => Call::Proposals {
            group: group.clone(),
            offset,
        },
        Call::Evidence { group, .. } => Call::Evidence {
            group: group.clone(),
            offset,
        },
        Call::Requests { .. } => Call::Requests { offset },
        Call::Receipt { .. } | Call::Compare { .. } | Call::Preview { .. } | Call::Apply { .. } => {
            return None;
        }
    })
}

enum Answer {
    Reply(Box<Reply>, Instant),
    /// A final display without any further step.
    Status(Value),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Missing {
    /// The function is not installed for this device.
    Function,
    /// The owner has not released it, or only for reading.
    Sharing,
    /// The release of the shown page is no longer the current one.
    Changed,
}

/// `Failure::from` would end the login for these answers. If the call named the
/// release of a page, there may be a newer one, which only a new read can tell.
fn missing(error: &SdkError, bound: bool) -> Option<Missing> {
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
        ) => Some(if bound {
            Missing::Changed
        } else {
            Missing::Sharing
        }),
        _ => None,
    }
}

/// A result of a compared file has no task, and an answer can be gone.
fn incomparable(action: &Call, error: &SdkError) -> bool {
    matches!(
        (action, error),
        (
            Call::Compare { .. },
            SdkError::RemoteCall(RemoteCallErrorKind::NotFound)
        )
    )
}

fn uncertain() -> Value {
    json!({"status":"uncertain"})
}

fn changed() -> Value {
    json!({"status":"changed"})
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
    share: Option<NonZeroU64>,
    action: Call,
    limit: Option<Instant>,
) -> Result<Answer> {
    let grant = grant_revision(session)?;
    let view = session.selection.presentation().ok_or(Failure::Changed)?;
    let request = AssistantCooperationRequest {
        instance: view.instance.clone(),
        definition: view.definition.clone(),
        config_revision: view.config_revision,
        grant_revision: grant,
        sharing_revision: share,
        action,
    };
    request.validate().map_err(|_| Failure::Invalid)?;
    let start = Instant::now();
    let lease = session
        .expires
        .min(session.grant_until.ok_or(Failure::Changed)?)
        .min(start + LEASE);
    let until = limit.map_or(lease, |limit| limit.min(lease));
    let writing = request.action.writes();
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
        .cooperation_if_current(
            &session.selection,
            grant,
            share,
            request.action.clone(),
            current,
        )
        .await;
    let reply = match result {
        Ok(reply) => reply,
        Err(_) if writing => return Ok(Answer::Status(uncertain())),
        Err(error) if incomparable(&request.action, &error) => {
            return Ok(Answer::Status(json!({"status":"no_comparison"})));
        }
        Err(error) => {
            return refused(session, error, share.is_some())
                .await
                .map(Answer::Status);
        }
    };
    if reply.validate_for(&request).is_err() {
        return Ok(Answer::Status(if writing {
            uncertain()
        } else {
            changed()
        }));
    }
    Ok(Answer::Reply(Box::new(reply), start))
}

async fn refused(session: &mut Session, error: SdkError, bound: bool) -> Result<Value> {
    let missing = missing(&error, bound);
    let failure = Failure::from(error);
    // A withdrawn grant still ends the login here.
    if matches!(failure, Failure::Denied | Failure::Unsupported) {
        session.refresh_permissions().await?;
    }
    match missing {
        Some(Missing::Function) => {
            session.teams.refused = Refusal::Explained;
            Ok(json!({"status":"not_offered"}))
        }
        Some(Missing::Sharing) => {
            let view = session.selection.presentation().ok_or(Failure::Changed)?;
            Ok(json!({
                "status":"not_shared",
                "instance":view.instance.key.instance_id.as_str(),
            }))
        }
        Some(Missing::Changed) => Ok(changed()),
        None => match failure {
            Failure::Denied | Failure::Unsupported | Failure::Invalid => {
                Ok(json!({"status":"unavailable"}))
            }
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

/// The assistants that this login may name.
fn people(session: &Session) -> Vec<Person> {
    session
        .directory
        .iter()
        .map(|(handle, view)| Person {
            handle: handle.clone(),
            instance: view.instance.key.instance_id.clone(),
            name: view.display_name.clone(),
        })
        .collect()
}

async fn page(
    session: &mut Session,
    home: &Path,
    call: Call,
    share: Option<NonZeroU64>,
) -> Result<Value> {
    let (reply, start) = match exchange(session, home, share, call.clone(), None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    session.teams.refused = Refusal::No;
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let (section, rows, next) = match reply.result {
        Outcome::Groups { rows, next_offset } => (
            "teams",
            rows.into_iter().map(Row::Group).collect::<Vec<_>>(),
            next_offset,
        ),
        Outcome::Grants { rows, next_offset } => (
            "grants",
            rows.into_iter().map(Row::Grant).collect(),
            next_offset,
        ),
        Outcome::Contributions { rows, next_offset } => (
            "contributions",
            rows.into_iter().map(Row::Contribution).collect(),
            next_offset,
        ),
        Outcome::Proposals { rows, next_offset } => (
            "proposals",
            rows.into_iter()
                .map(|row| Row::Proposal(Box::new(row)))
                .collect(),
            next_offset,
        ),
        Outcome::Evidence { rows, next_offset } => (
            "evidence",
            rows.into_iter().map(Row::Evidence).collect(),
            next_offset,
        ),
        Outcome::Requests { rows, next_offset } => (
            "permissions",
            rows.into_iter().map(Row::Permission).collect(),
            next_offset,
        ),
        _ => return Err(Failure::Changed),
    };
    let own = session
        .selection
        .presentation()
        .ok_or(Failure::Changed)?
        .instance
        .key
        .instance_id
        .clone();
    let (offset, archived, group) = match &call {
        Call::Groups { archived, offset } => (*offset, *archived, None),
        Call::Grants { group, offset }
        | Call::Contributions { group, offset }
        | Call::Proposals { group, offset }
        | Call::Evidence { group, offset } => (*offset, false, group.clone()),
        Call::Requests { offset } => (*offset, false, None),
        Call::Receipt { .. } | Call::Compare { .. } | Call::Preview { .. } | Call::Apply { .. } => {
            return Err(Failure::Changed);
        }
    };
    let mut visit = Visit {
        grant: reply.grant_revision,
        share: reply.sharing_revision,
        writable: reply.writable,
        checked: reply.checked_at,
        own,
        people: people(session),
        rows: Vec::with_capacity(rows.len()),
        listed: rows.len(),
        next: next.and_then(|offset| at(&call, offset)),
    };
    for row in rows {
        // A former assistant of a team stays nameable in its own draft.
        if let Row::Group(group) = &row {
            for member in &group.content.members {
                if visit.person(&member.instance).is_none() {
                    visit.people.push(Person {
                        handle: token()?,
                        instance: member.instance.clone(),
                        name: member.instance.as_str().to_owned(),
                    });
                }
            }
        }
        visit.rows.push((token()?, row));
    }
    let shown: Vec<_> = visit
        .rows
        .iter()
        .map(|(handle, row)| {
            let mut value = visit.show(row);
            value["row"] = json!(handle);
            value
        })
        .collect();
    let limited = visit.next.is_none()
        && usize::from(offset) + visit.rows.len() >= usize::from(ASSISTANT_COOPERATION_ROWS);
    let data = json!({
        "status":"page", "section":section, "archived":archived, "team":group,
        "writable":visit.writable, "valid_ms":millis(until),
        "rows":shown, "more":visit.next.is_some(), "limited":limited,
        "people":visit.people.iter().map(|person| json!({
            "person":person.handle, "name":person.name, "own":person.instance == visit.own,
        })).collect::<Vec<_>>(),
    });
    session.teams.visit = Some(visit);
    Ok(data)
}

/// Shows one result. The section stays the page that rows are named on.
async fn receipt(session: &mut Session, home: &Path, row: &str) -> Result<Value> {
    let grant = grant_revision(session)?;
    let Some(visit) = session.teams.visit.take().filter(|v| v.grant == grant) else {
        return Ok(changed());
    };
    let contribution = match visit.row(row) {
        Some(Row::Contribution(row)) => row.id.clone(),
        Some(Row::Evidence(row)) => row.contribution.clone(),
        _ => return Err(Failure::Invalid),
    };
    let action = Call::Receipt { contribution };
    let (reply, start) = match exchange(session, home, Some(visit.share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::Receipt { receipt } = &reply.result else {
        return Err(Failure::Changed);
    };
    let data = json!({
        "status":"receipt", "valid_ms":millis(until), "receipt":visit.show_receipt(receipt),
    });
    session.teams.visit = Some(visit);
    Ok(data)
}

/// Shows the answers of several assistants next to each other. Their rows and
/// the existing grants for a critique can be named afterwards like the rows of
/// the page.
async fn compare(session: &mut Session, home: &Path, row: &str) -> Result<Value> {
    let grant = grant_revision(session)?;
    let Some(mut visit) = session.teams.visit.take().filter(|v| v.grant == grant) else {
        return Ok(changed());
    };
    let contribution = match visit.row(row) {
        Some(Row::Contribution(row)) if row.kind != Kind::VerifyArtifact => row.id.clone(),
        Some(Row::Evidence(row)) => row.contribution.clone(),
        _ => return Err(Failure::Invalid),
    };
    let action = Call::Compare { contribution };
    let (reply, start) = match exchange(session, home, Some(visit.share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => {
            // Nothing changed, so the page stays usable.
            if status["status"] == "no_comparison" {
                session.teams.visit = Some(visit);
            }
            return Ok(status);
        }
    };
    let until = deadline(session, &reply, reply.expires_at, start)?;
    let Outcome::Comparison { comparison } = reply.result else {
        return Err(Failure::Changed);
    };
    visit.checked = reply.checked_at;
    visit.writable = reply.writable;
    let shown = visit.compared(&comparison)?;
    let data = json!({
        "status":"comparison", "valid_ms":millis(until), "comparison":shown,
    });
    session.teams.visit = Some(visit);
    Ok(data)
}

async fn preview(session: &mut Session, home: &Path, wish: &Wish) -> Result<Value> {
    // Kept only if the form can go on. Otherwise the view opens again.
    let grant = grant_revision(session)?;
    let Some(visit) = session.teams.visit.take().filter(|v| v.grant == grant) else {
        return Ok(changed());
    };
    let change = match visit.change(wish) {
        Ok(change) => change,
        Err(failure) => {
            session.teams.visit = Some(visit);
            return Err(failure);
        }
    };
    let action = Call::Preview {
        change: change.clone(),
    };
    let (reply, start) = match exchange(session, home, Some(visit.share), action, None).await? {
        Answer::Reply(reply, start) => (*reply, start),
        Answer::Status(status) => return Ok(status),
    };
    let (review, review_until, shared, invalidated) = match &reply.result {
        Outcome::Review {
            review,
            review_until,
            shared,
            invalidated,
        } => (review.clone(), *review_until, shared, *invalidated),
        result => {
            let answer = visit.outcome(result);
            if matches!(result, Outcome::Protected {}) {
                session.teams.visit = Some(visit);
            }
            return answer;
        }
    };
    let until = deadline(session, &reply, reply.expires_at.min(review_until), start)?;
    let digest = proof(session, grant, visit.share, wish)?;
    let handle = token()?;
    let device = wish.needs_device();
    if device {
        let label = session.selection.presentation().ok_or(Failure::Changed)?;
        session
            .binding
            .reviews(
                home,
                vec![pairing::Review {
                    id: handle.clone(),
                    summary: format!(
                        "UIA {} · {} · Prüfsumme {}",
                        label.instance.key.instance_id.as_str(),
                        summary(&change),
                        digest.to_hex()
                    ),
                }],
            )
            .map_err(|_| Failure::Review)?;
    }
    let data = json!({
        "status":"review", "review":handle, "device":device,
        "change":visit.show_change(&change),
        "shared":shared.iter().map(|item| json!({
            // Null is an unknown size, which is not zero.
            "digest":item.digest, "bytes":item.bytes,
        })).collect::<Vec<_>>(),
        "invalidated":invalidated, "review_until":review_until.to_string(),
        "fingerprint":digest.to_hex().to_string(), "valid_ms":millis(until),
    });
    session.teams.proposal = Some(Proposal {
        handle,
        digest,
        change,
        review,
        review_until,
        until,
        grant,
        share: visit.share,
        device,
    });
    session.teams.visit = Some(visit);
    Ok(data)
}

impl Proposal {
    /// Exactly the shown change, under the same grant and release.
    fn matches(&self, handle: &str, grant: NonZeroU64, digest: blake3::Hash, device: bool) -> bool {
        self.handle == handle
            && self.grant == grant
            && self.digest == digest
            && self.device == device
    }
}

async fn apply(
    session: &mut Session,
    home: &Path,
    access: &BrowserAccess,
    proposal: Proposal,
    review: &str,
    wish: &Wish,
) -> Result<Value> {
    let mut visit = session.teams.visit.take().ok_or(Failure::Review)?;
    let grant = grant_revision(session)?;
    let digest = proof(session, grant, proposal.share, wish)?;
    if !proposal.matches(review, grant, digest, wish.needs_device()) {
        return Err(Failure::Review);
    }
    if proposal.until <= Instant::now() {
        return Err(Failure::Page);
    }
    if proposal.device {
        session
            .binding
            .authorize(home, review, access.code.as_deref().ok_or(Failure::Review)?)
            .map_err(|_| Failure::Review)?;
    }
    let action = Call::Apply {
        change: proposal.change,
        review: proposal.review,
        review_until: proposal.review_until,
    };
    match exchange(
        session,
        home,
        Some(proposal.share),
        action,
        Some(proposal.until),
    )
    .await?
    {
        Answer::Reply(reply, _) => {
            let mut answer = visit.outcome(&reply.result)?;
            if let Outcome::TaskAssigned { rows, .. } = reply.result {
                visit.assigned(rows, &mut answer);
                session.teams.visit = Some(visit);
            }
            Ok(answer)
        }
        Answer::Status(status) => Ok(status),
    }
}

/// Binds the confirmation to this login, selection, grant, release and change.
fn proof(
    session: &Session,
    grant: NonZeroU64,
    share: NonZeroU64,
    wish: &Wish,
) -> Result<blake3::Hash> {
    hashed(&(
        "web/teams/v1",
        &session.binding,
        &session.selected,
        grant,
        share,
        wish,
    ))
}

fn hashed(value: &impl Serialize) -> Result<blake3::Hash> {
    let bytes = Zeroizing::new(serde_json::to_vec(value).map_err(|_| Failure::Invalid)?);
    Ok(blake3::hash(&bytes))
}

/// Shown on the enrolled device next to the checksum. Names and texts stay in
/// the page.
fn summary(change: &Change) -> String {
    let content = |content: &AssistantGroupContent| {
        format!(
            "Mitglieder {} · Tokens {} · bis {}",
            content.members.len(),
            content.budget.max_tokens,
            content.deadline
        )
    };
    match change {
        Change::CreateGroup { content: new, .. } => format!("Team anlegen: {}", content(new)),
        Change::UpdateGroup { content: new, .. } => format!("Team ändern: {}", content(new)),
        Change::ReassignCoordinator { .. } => "Team, Koordination neu vergeben".to_owned(),
        Change::ArchiveGroup { .. } => "Team archivieren".to_owned(),
        Change::RevokeGrant { .. } => "Team, Freigabe widerrufen".to_owned(),
        Change::CancelContribution { .. } => "Team, Beitrag abbrechen".to_owned(),
        Change::RequestContribution { spec, .. } => format!(
            "Teambeitrag anfordern: geteilte Inhalte {} · Tokens {} · bis {}",
            spec.artifacts.len(),
            spec.max_tokens,
            spec.deadline
        ),
        Change::AssignTask {
            recipients, task, ..
        } => format!(
            "Teamaufgabe an {} Assistenten: geteilte Inhalte {} · Tokens {}{}",
            recipients.len(),
            task.artifacts.len(),
            total(recipients).0,
            recipients
                .iter()
                .map(|to| to.deadline)
                .max()
                .map_or_else(String::new, |until| format!(" · bis {until}"))
        ),
        Change::ProposeSteps { plan_revision, .. } => {
            format!("Team, Schritte der Planrevision {plan_revision} vorschlagen")
        }
        Change::LinkEvidence { plan_revision, .. } => {
            format!("Team, Ergebnisse an Planrevision {plan_revision} anhängen")
        }
        Change::AllowRequests {
            max_requests,
            max_tokens,
            expires_at,
            ..
        } => format!(
            "Team, Anfragen zwischen Assistenten erlauben: höchstens {max_requests} · je {max_tokens} Tokens · bis {}",
            expires_at.map_or_else(|| "zum Zurückziehen".to_owned(), |end| end.to_string())
        ),
        Change::WithdrawRequests { .. } => "Team, Erlaubnis für Anfragen zurückziehen".to_owned(),
    }
}

/// Tokens and seconds of all assistants of a task. The wider type always holds
/// the sum.
fn total(recipients: &[AssistantTaskRecipient]) -> (u128, u128) {
    recipients.iter().fold((0, 0), |sum, to| {
        (
            sum.0 + u128::from(to.max_tokens.get()),
            sum.1 + u128::from(to.wall_secs.get()),
        )
    })
}

/// Limits that stay within those of the grant.
fn allowed(row: &Grant, max_tokens: &str, wall_secs: u32) -> Result<AssistantGroupBudget> {
    let limit = budget(max_tokens, wall_secs)?;
    let over = |limit: Option<u64>, asked: u64| limit.is_some_and(|most| asked > most);
    if over(row.max_tokens, limit.max_tokens.get())
        || over(row.wall_secs, u64::from(limit.wall_secs.get()))
    {
        return Err(Failure::Invalid);
    }
    Ok(limit)
}

fn works(texts: &[String]) -> Result<Vec<WorkId>> {
    texts
        .iter()
        .map(|work| WorkId::try_from_str(work.as_str()).map_err(|_| Failure::Invalid))
        .collect()
}

fn digests(texts: &[String]) -> Result<Vec<ContentDigest>> {
    texts
        .iter()
        .map(|digest| digest.parse().map_err(|_| Failure::Invalid))
        .collect()
}

/// Whether these are exactly the artifacts that the grant lists.
fn covers(row: &Grant, artifacts: &[ContentDigest]) -> bool {
    row.artifacts.len() == artifacts.len()
        && row
            .artifacts
            .iter()
            .all(|item| artifacts.contains(&item.digest))
}

/// Exact decimal text of the browser, without a sign or leading zeros.
fn decimal(text: &str) -> Result<u64> {
    text.parse::<u64>()
        .ok()
        .filter(|number| number.to_string() == text)
        .ok_or(Failure::Invalid)
}

fn budget(max_tokens: &str, wall_secs: u32) -> Result<AssistantGroupBudget> {
    Ok(AssistantGroupBudget {
        max_tokens: NonZeroU64::new(decimal(max_tokens)?).ok_or(Failure::Invalid)?,
        wall_secs: NonZeroU32::new(wall_secs).ok_or(Failure::Invalid)?,
    })
}

/// Whole seconds after the host's own check, never by the local clock.
fn end(checked: Timestamp, lifetime: u32) -> Result<Timestamp> {
    if lifetime == 0 {
        return Err(Failure::Invalid);
    }
    checked
        .as_second()
        .checked_add(i64::from(lifetime))
        .and_then(|second| Timestamp::from_second(second).ok())
        .ok_or(Failure::Invalid)
}

/// The host still checks the coordinating assistant and the whole grant.
fn approvable(row: &AssistantStepProposal, writable: bool) -> bool {
    writable
        && row.contribution.is_none()
        && row.grant.is_some()
        && row.blocked == Some(AssistantBlockedReason::AwaitingApproval)
}

impl Visit {
    fn row(&self, handle: &str) -> Option<&Row> {
        self.rows
            .iter()
            .find(|(token, _)| token == handle)
            .map(|(_, row)| row)
    }

    fn person(&self, instance: &AssistantInstanceId) -> Option<&Person> {
        self.people
            .iter()
            .find(|person| person.instance == *instance)
    }

    /// Only the issuer itself can use a live grant of an existing team.
    fn requestable(&self, row: &Grant) -> bool {
        self.writable
            && row.group.is_some()
            && !row.revoked
            && row.kind != Kind::VerifyArtifact
            && row.issuer == self.own
    }

    /// Plan steps belong to the assistant that coordinates the team.
    fn plan(&self, row: &Group) -> Option<u64> {
        match row.content.goal {
            AssistantGroupGoal::Plan { revision, .. }
                if self.writable
                    && !row.archived
                    && revision > 0
                    && row.content.coordinator == self.own =>
            {
                Some(revision)
            }
            _ => None,
        }
    }

    /// Whether the selected assistant can get a permission to ask in this team,
    /// or the reason why not.
    fn asking(&self, row: &Group) -> &'static str {
        let members = &row.content.members;
        if !self.writable {
            "read_only"
        } else if row.archived {
            "archived"
        } else if row.content.deadline <= self.checked {
            "late"
        } else if !members.iter().any(|member| member.instance == self.own) {
            "not_member"
        } else if members.iter().all(|member| member.instance == self.own) {
            "alone"
        } else {
            "ready"
        }
    }

    /// The host withdraws a permission only over the assistant that may ask.
    fn withdrawable(&self, row: &AssistantRequestGrant) -> bool {
        self.writable && !row.revoked && row.from == self.own
    }

    fn named(&self, handle: &str) -> Result<AssistantInstanceId> {
        self.people
            .iter()
            .find(|person| person.handle == handle)
            .map(|person| person.instance.clone())
            .ok_or(Failure::Invalid)
    }

    fn content(&self, form: &Form, stored: Option<Timestamp>) -> Result<AssistantGroupContent> {
        Ok(AssistantGroupContent {
            name: form.name.clone(),
            members: form
                .members
                .iter()
                .map(|member| {
                    Ok(AssistantGroupMember {
                        instance: self.named(&member.person)?,
                        role: member.role,
                    })
                })
                .collect::<Result<_>>()?,
            coordinator: self.named(&form.coordinator)?,
            goal: match &form.goal {
                Goal::Text { text } => AssistantGroupGoal::Text { text: text.clone() },
                Goal::Plan {
                    project,
                    plan,
                    revision,
                } => AssistantGroupGoal::Plan {
                    project: project.clone(),
                    plan: plan.clone(),
                    revision: decimal(revision)?,
                },
            },
            budget: budget(&form.max_tokens, form.wall_secs)?,
            deadline: match form.lifetime_secs {
                Some(lifetime) => end(self.checked, lifetime)?,
                None => stored.ok_or(Failure::Invalid)?,
            },
        })
    }

    /// The exact host change for a shown row. Its revision comes from the row,
    /// so the host notices every change since then.
    fn change(&self, wish: &Wish) -> Result<Change> {
        if !self.writable {
            return Err(Failure::Invalid);
        }
        let group = |handle: &str| match self.row(handle) {
            Some(Row::Group(row)) if !row.archived => Ok(row),
            _ => Err(Failure::Invalid),
        };
        let change = match wish {
            Wish::Create { id, form } => {
                let content = self.content(form, None)?;
                Change::CreateGroup {
                    id: match id {
                        Some(id) => id.clone(),
                        None => {
                            let name = hashed(&("web/teams/group/v1", &content))?.to_hex();
                            format!("team-{}", &name.as_str()[..32])
                        }
                    },
                    content: Box::new(content),
                }
            }
            Wish::Update { row, form } => {
                let row = group(row)?;
                let content = self.content(form, Some(row.content.deadline))?;
                // Moving the coordination is a separate change.
                if content.coordinator != row.content.coordinator {
                    return Err(Failure::Invalid);
                }
                Change::UpdateGroup {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                    content: Box::new(content),
                }
            }
            Wish::Reassign { row, member } => {
                let row = group(row)?;
                let coordinator = self.named(member)?;
                let members = &row.content.members;
                if coordinator == row.content.coordinator
                    || !members.iter().any(|member| member.instance == coordinator)
                {
                    return Err(Failure::Invalid);
                }
                Change::ReassignCoordinator {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                    coordinator,
                }
            }
            Wish::Archive { row } => {
                let row = group(row)?;
                Change::ArchiveGroup {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                }
            }
            Wish::Propose { row } => {
                let row = group(row)?;
                Change::ProposeSteps {
                    group: row.id.clone(),
                    plan_revision: self.plan(row).ok_or(Failure::Invalid)?,
                }
            }
            Wish::Link { row } => {
                let row = group(row)?;
                Change::LinkEvidence {
                    group: row.id.clone(),
                    plan_revision: self.plan(row).ok_or(Failure::Invalid)?,
                }
            }
            Wish::Revoke { row } => match self.row(row) {
                Some(Row::Grant(row)) if row.can_revoke => Change::RevokeGrant {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                },
                _ => return Err(Failure::Invalid),
            },
            Wish::Cancel { row } => match self.row(row) {
                Some(Row::Contribution(row)) if row.can_cancel => Change::CancelContribution {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                },
                _ => return Err(Failure::Invalid),
            },
            Wish::Approve { row } => match self.row(row) {
                Some(Row::Proposal(row)) if approvable(row, self.writable) => {
                    row.approval().ok_or(Failure::Invalid)?
                }
                _ => return Err(Failure::Invalid),
            },
            Wish::Withdraw { row } => match self.row(row) {
                Some(Row::Permission(row)) if self.withdrawable(row) => Change::WithdrawRequests {
                    id: row.id.clone(),
                    expected: row.revision.get(),
                },
                _ => return Err(Failure::Invalid),
            },
            Wish::Allow {
                row,
                member,
                purpose,
                mode,
                max_requests,
                max_tokens,
                lifetime_secs,
            } => {
                let row = group(row)?;
                let to = self.named(member)?;
                let members = &row.content.members;
                if self.asking(row) != "ready"
                    || to == self.own
                    || !members.iter().any(|member| member.instance == to)
                {
                    return Err(Failure::Invalid);
                }
                let max_requests = NonZeroU32::new(*max_requests).ok_or(Failure::Invalid)?;
                let max_tokens = NonZeroU64::new(decimal(max_tokens)?).ok_or(Failure::Invalid)?;
                let expires_at = lifetime_secs
                    .map(|lifetime| end(self.checked, lifetime))
                    .transpose()?;
                // A name is never used twice, not even after a withdrawal. With
                // the time of its page a later permission gets a new one.
                let name = hashed(&(
                    "web/teams/ask/v1",
                    self.checked,
                    &row.id,
                    &to,
                    purpose,
                    mode,
                    max_requests,
                    max_tokens,
                    expires_at,
                ))?
                .to_hex();
                Change::AllowRequests {
                    id: format!("ask-{}", &name.as_str()[..32]),
                    group: row.id.clone(),
                    to,
                    purpose: *purpose,
                    mode: *mode,
                    max_requests,
                    max_tokens,
                    expires_at,
                    daily: *mode == AssistantRequestMode::Standing,
                }
            }
            Wish::Request {
                row,
                brief,
                criteria,
                dependencies,
                artifacts,
                max_tokens,
                wall_secs,
                lifetime_secs,
            } => {
                let row = match self.row(row) {
                    Some(Row::Grant(row)) if self.requestable(row) => row,
                    _ => return Err(Failure::Invalid),
                };
                let limit = allowed(row, max_tokens, *wall_secs)?;
                let artifacts = digests(artifacts)?;
                // An empty list only means that the host does not name them.
                if !row.artifacts.is_empty() && !covers(row, &artifacts) {
                    return Err(Failure::Invalid);
                }
                let spec = AssistantContributionSpec {
                    brief: brief.clone(),
                    criteria: criteria.clone(),
                    dependencies: works(dependencies)?,
                    artifacts,
                    max_tokens: limit.max_tokens,
                    wall_secs: limit.wall_secs,
                    deadline: self.until(row, *lifetime_secs)?,
                };
                Change::RequestContribution {
                    // The same request always has the same name, so the host
                    // recognizes it.
                    request_id: hashed(&("web/teams/request/v1", &row.id, row.revision, &spec))?
                        .to_hex()
                        .to_string(),
                    group: row.group.clone().ok_or(Failure::Invalid)?,
                    grant: row.id.clone(),
                    grant_revision: row.revision,
                    recipient: row.recipient.clone(),
                    kind: row.kind,
                    spec: Box::new(spec),
                }
            }
            Wish::Assign {
                rows,
                brief,
                criteria,
                dependencies,
                artifacts,
                lifetime_secs,
            } => {
                let artifacts = digests(artifacts)?;
                let mut terms = None;
                let mut recipients = Vec::with_capacity(rows.len());
                for share in rows {
                    let row = match self.row(&share.row) {
                        Some(Row::Grant(row)) if self.requestable(row) => row,
                        _ => return Err(Failure::Invalid),
                    };
                    let (group, kind) = *terms.get_or_insert((&row.group, row.kind));
                    if *group != row.group || kind != row.kind || !covers(row, &artifacts) {
                        return Err(Failure::Invalid);
                    }
                    let limit = allowed(row, &share.max_tokens, share.wall_secs)?;
                    recipients.push(AssistantTaskRecipient {
                        grant: row.id.clone(),
                        grant_revision: row.revision,
                        recipient: row.recipient.clone(),
                        max_tokens: limit.max_tokens,
                        wall_secs: limit.wall_secs,
                        deadline: self.until(row, *lifetime_secs)?,
                    });
                }
                let (group, kind) = terms.ok_or(Failure::Invalid)?;
                let group = group.clone().ok_or(Failure::Invalid)?;
                let task = AssistantTask {
                    brief: brief.clone(),
                    criteria: criteria.clone(),
                    dependencies: works(dependencies)?,
                    artifacts,
                };
                Change::AssignTask {
                    request_id: hashed(&("web/teams/task/v1", &group, kind, &recipients, &task))?
                        .to_hex()
                        .to_string(),
                    group,
                    kind,
                    recipients,
                    task: Box::new(task),
                }
            }
        };
        change.validate().map_err(|_| Failure::Invalid)?;
        Ok(change)
    }

    /// A request never outlives its grant.
    fn until(&self, row: &Grant, lifetime: Option<u32>) -> Result<Timestamp> {
        Ok(match lifetime {
            Some(lifetime) => end(self.checked, lifetime)?.min(row.expires_at),
            None => row.expires_at,
        })
    }

    /// The accepted parts of a task replace the rows of the page, because
    /// their grants are used now. A part without a row cannot be opened here.
    fn assigned(&mut self, rows: Vec<AssistantTaskOutcome>, answer: &mut Value) {
        self.rows.clear();
        self.listed = 0;
        self.next = None;
        for (index, row) in rows.into_iter().enumerate() {
            if let (Some(row), Ok(handle)) = (row.contribution, token()) {
                answer["answers"][index]["row"] = json!(handle);
                self.rows.push((handle, Row::Contribution(row)));
            }
        }
    }

    /// Names the rows and critique grants of a comparison and shows it.
    fn compared(&mut self, found: &AssistantResultComparison) -> Result<Value> {
        self.rows.truncate(self.listed);
        let mut rows = Vec::with_capacity(found.rows.len());
        for row in &found.rows {
            let handle = token()?;
            let answered = row.output.is_some() || row.omitted;
            rows.push(json!({
                "row":handle, "contribution":self.show_contribution(&row.contribution),
                // Only text for a command on the server. It is never read back.
                "critique":answered.then_some(&row.contribution.id),
                "output":row.output.as_ref().map(Self::show_output), "omitted":row.omitted,
                "tokens":count(row.tokens), "wall_secs":count(row.wall_secs),
            }));
            let row = Row::Contribution(row.contribution.clone());
            self.rows.push((handle, row));
        }
        let mut critiques = Vec::with_capacity(found.critiques.len());
        for grant in &found.critiques {
            let row = Row::Grant(grant.clone());
            let handle = token()?;
            let mut value = self.show(&row);
            value["row"] = json!(handle);
            critiques.push(value);
            self.rows.push((handle, row));
        }
        let task = &found.task;
        Ok(json!({
            "team":task.group, "issuer":self.who(&task.issuer), "kind":task.kind,
            "brief":task.brief,
            "criteria":task.criteria.iter().enumerate().map(|(index, criterion)| json!({
                "criterion":criterion,
                "disagreement":found.disagreement(index), "unresolved":found.unresolved(index),
                // Null is an answer without a result, in the order of the rows.
                "outcomes":found.rows.iter()
                    .map(|row| row.outcomes.get(index)).collect::<Vec<_>>(),
            })).collect::<Vec<_>>(),
            "rows":rows, "critiques":critiques, "limited":found.limited,
        }))
    }

    fn who(&self, instance: &AssistantInstanceId) -> Value {
        let person = self.person(instance);
        json!({
            "person":person.map(|person| &person.handle),
            "name":person.map_or(instance.as_str(), |person| &person.name),
            "own":*instance == self.own,
        })
    }

    fn show_content(&self, content: &AssistantGroupContent) -> Value {
        let goal = match &content.goal {
            AssistantGroupGoal::Text { text } => json!({"kind":"text", "text":text}),
            AssistantGroupGoal::Plan {
                project,
                plan,
                revision,
            } => json!({
                "kind":"plan", "project":project, "plan":plan, "revision":revision.to_string(),
            }),
        };
        json!({
            "name":content.name,
            "members":content.members.iter().map(|member| json!({
                "who":self.who(&member.instance), "role":member.role,
            })).collect::<Vec<_>>(),
            "coordinator":self.who(&content.coordinator), "goal":goal,
            "max_tokens":content.budget.max_tokens.to_string(),
            "wall_secs":content.budget.wall_secs,
            "deadline":content.deadline.to_string(),
        })
    }

    fn show_group(&self, row: &Group) -> Value {
        json!({
            "team":row.id, "revision":row.revision.to_string(), "archived":row.archived,
            "content":self.show_content(&row.content),
            "used_tokens":count(row.used_tokens), "used_wall_secs":count(row.used_wall_secs),
            "editable":self.writable && !row.archived, "plannable":self.plan(row).is_some(),
            "ask":self.asking(row),
        })
    }

    /// The id is only shown. A withdrawal names the row.
    fn show_permission(&self, row: &AssistantRequestGrant) -> Value {
        json!({
            "id":row.id, "revision":row.revision.to_string(), "team":row.group,
            "issuer":self.who(&row.from), "recipient":self.who(&row.to), "kind":row.purpose,
            "mode":row.mode, "max_requests":row.max_requests,
            "max_tokens":row.max_tokens.to_string(),
            // Null is unknown, which is not zero.
            "used":row.used,
            "daily":row.daily,
            // Null stands until it is withdrawn.
            "expires_at":row.expires_at.map(|end| end.to_string()),
            "revoked":row.revoked,
            "expired":row.expires_at.is_some_and(|end| end <= self.checked),
            "withdrawable":self.withdrawable(row),
        })
    }

    fn show_contribution(&self, row: &AssistantContribution) -> Value {
        json!({
            "team":row.group, "issuer":self.who(&row.issuer), "recipient":self.who(&row.recipient),
            "kind":row.kind, "step":row.step, "state":row.state, "blocked":row.blocked,
            "stale":row.stale, "updated_at":row.updated_at.map(|at| at.to_string()),
            "cancellable":row.can_cancel,
        })
    }

    fn show_receipt(&self, receipt: &AssistantContributionReceipt) -> Value {
        json!({
            "contribution":self.show_contribution(&receipt.contribution),
            // Null is no text to show, which is not an empty result.
            "output":receipt.output.as_ref().map(Self::show_output),
            "tokens":count(receipt.tokens), "wall_secs":count(receipt.wall_secs),
        })
    }

    fn show_output(output: &AssistantContributionResult) -> Value {
        json!({
            "findings":output.findings, "limitations":output.limitations,
            "open_questions":output.open_questions,
            "checks":output.checks.iter().map(|check| json!({
                "criterion":check.criterion, "outcome":check.outcome, "note":check.note,
            })).collect::<Vec<_>>(),
        })
    }

    fn show_spec(spec: &AssistantContributionSpec) -> Value {
        json!({
            "brief":spec.brief, "criteria":spec.criteria, "dependencies":spec.dependencies,
            "artifacts":spec.artifacts, "max_tokens":spec.max_tokens.to_string(),
            "wall_secs":spec.wall_secs, "deadline":spec.deadline.to_string(),
        })
    }

    fn show(&self, row: &Row) -> Value {
        match row {
            Row::Group(row) => self.show_group(row),
            Row::Grant(row) => json!({
                "team":row.team, "issuer":self.who(&row.issuer),
                "recipient":self.who(&row.recipient), "kind":row.kind,
                "project":row.project, "plan":row.plan,
                "plan_revision":row.plan_revision.to_string(), "step":row.step,
                "max_bytes":count(row.max_bytes), "max_tokens":count(row.max_tokens),
                "wall_secs":count(row.wall_secs), "expires_at":row.expires_at.to_string(),
                // Empty if the host does not name them.
                "artifacts":row.artifacts.iter().map(|item| item.digest).collect::<Vec<_>>(),
                "revoked":row.revoked, "revocable":row.can_revoke,
                "requestable":self.requestable(row),
            }),
            Row::Contribution(row) => self.show_contribution(row),
            Row::Proposal(row) => json!({
                "team":row.group, "recipient":self.who(&row.participant), "kind":row.kind,
                "project":row.project, "plan":row.plan,
                "plan_revision":row.plan_revision.to_string(), "step":row.step,
                "spec":Self::show_spec(&row.spec), "granted":row.grant.is_some(),
                "used":row.contribution.is_some(), "blocked":row.blocked, "stale":row.stale,
                "approvable":approvable(row, self.writable),
            }),
            Row::Evidence(row) => json!({
                "team":row.group, "work":row.work, "project":row.project, "plan":row.plan,
                "plan_revision":row.plan_revision.to_string(), "step":row.step,
                "result":row.result, "linked":row.linked, "stale":row.stale,
            }),
            Row::Permission(row) => self.show_permission(row),
        }
    }

    /// Exactly the previewed change. Grants and contributions are named by
    /// their shown row, because their ids say nothing.
    fn show_change(&self, change: &Change) -> Value {
        match change {
            Change::CreateGroup { id, content } => {
                json!({"kind":"create", "team":id, "content":self.show_content(content)})
            }
            Change::UpdateGroup {
                id,
                expected,
                content,
            } => json!({
                "kind":"update", "team":id, "revision":expected.to_string(),
                "content":self.show_content(content),
            }),
            Change::ReassignCoordinator {
                id,
                expected,
                coordinator,
            } => json!({
                "kind":"reassign", "team":id, "revision":expected.to_string(),
                "member":self.who(coordinator),
            }),
            Change::ArchiveGroup { id, expected } => {
                json!({"kind":"archive", "team":id, "revision":expected.to_string()})
            }
            Change::RevokeGrant { id, expected } => {
                let grant = self.rows.iter().find_map(|(_, row)| match row {
                    Row::Grant(row) if row.id == *id => Some(row),
                    _ => None,
                });
                json!({
                    "kind":"revoke", "revision":expected.to_string(),
                    "team":grant.map(|row| &row.team), "step":grant.map(|row| &row.step),
                    "issuer":grant.map(|row| self.who(&row.issuer)),
                    "recipient":grant.map(|row| self.who(&row.recipient)),
                })
            }
            Change::CancelContribution { id, expected } => {
                let row = self.rows.iter().find_map(|(_, row)| match row {
                    Row::Contribution(row) if row.id == *id => Some(row),
                    _ => None,
                });
                json!({
                    "kind":"cancel", "revision":expected.to_string(),
                    "team":row.and_then(|row| row.group.as_ref()),
                    "step":row.and_then(|row| row.step.as_ref()),
                    "issuer":row.map(|row| self.who(&row.issuer)),
                    "recipient":row.map(|row| self.who(&row.recipient)),
                })
            }
            Change::RequestContribution {
                group,
                grant_revision,
                recipient,
                kind,
                spec,
                ..
            } => json!({
                "kind":"request", "team":group, "revision":grant_revision.to_string(),
                "recipient":self.who(recipient), "work":kind, "spec":Self::show_spec(spec),
            }),
            Change::AssignTask {
                group,
                kind,
                recipients,
                task,
                ..
            } => {
                let (tokens, secs) = total(recipients);
                json!({
                    "kind":"assign", "team":group, "work":kind,
                    "brief":task.brief, "criteria":task.criteria,
                    "dependencies":task.dependencies,
                    "recipients":recipients.iter().map(|to| json!({
                        "recipient":self.who(&to.recipient),
                        "revision":to.grant_revision.to_string(),
                        "max_tokens":to.max_tokens.to_string(), "wall_secs":to.wall_secs,
                        "deadline":to.deadline.to_string(),
                    })).collect::<Vec<_>>(),
                    "total_tokens":tokens.to_string(), "total_secs":secs.to_string(),
                })
            }
            Change::ProposeSteps {
                group,
                plan_revision,
            } => json!({"kind":"propose", "team":group, "revision":plan_revision.to_string()}),
            Change::LinkEvidence {
                group,
                plan_revision,
            } => json!({"kind":"link", "team":group, "revision":plan_revision.to_string()}),
            Change::AllowRequests {
                id,
                group,
                to,
                purpose,
                mode,
                max_requests,
                max_tokens,
                expires_at,
                daily,
                ..
            } => json!({
                "kind":"allow_requests", "id":id, "team":group, "issuer":self.who(&self.own),
                "recipient":self.who(to), "purpose":purpose, "mode":mode,
                "max_requests":max_requests, "max_tokens":max_tokens.to_string(),
                "expires_at":expires_at.map(|end| end.to_string()),
                "daily":daily,
            }),
            Change::WithdrawRequests { id, expected } => {
                let row = self.rows.iter().find_map(|(_, row)| match row {
                    Row::Permission(row) if row.id == *id => Some(row),
                    _ => None,
                });
                json!({
                    "kind":"withdraw_requests", "id":id, "revision":expected.to_string(),
                    "team":row.map(|row| &row.group), "purpose":row.map(|row| row.purpose),
                    "issuer":row.map(|row| self.who(&row.from)),
                    "recipient":row.map(|row| self.who(&row.to)),
                })
            }
        }
    }

    /// Final answers of the host.
    fn outcome(&self, result: &Outcome) -> Result<Value> {
        Ok(match result {
            Outcome::GroupSaved { group, replay } => json!({
                "status":"saved", "what":"team", "replay":replay, "team":self.show_group(group),
            }),
            Outcome::GrantRevoked { replay, .. } => {
                json!({"status":"saved", "what":"grant", "replay":replay})
            }
            Outcome::ContributionSaved {
                contribution,
                replay,
            } => json!({
                "status":"saved", "what":"contribution", "replay":replay,
                "contribution":self.show_contribution(contribution),
            }),
            Outcome::TaskAssigned { rows, replay } => json!({
                "status":"saved", "what":"task", "replay":replay,
                // Null is a part without accepted work, which did not fail.
                "answers":rows.iter().map(|row| json!({
                    "row":null, "recipient":self.who(&row.recipient),
                    "contribution":row.contribution.as_ref()
                        .map(|row| self.show_contribution(row)),
                })).collect::<Vec<_>>(),
            }),
            Outcome::StepsProposed { proposals, .. } => {
                json!({"status":"saved", "what":"steps", "replay":false, "count":proposals})
            }
            Outcome::EvidenceLinked {
                plan_revision,
                linked,
                ..
            } => json!({
                "status":"saved", "what":"evidence", "replay":false, "count":linked,
                "plan_revision":plan_revision.to_string(),
            }),
            Outcome::RequestsSaved { grant, replay } => json!({
                "status":"saved", "what":"requests", "replay":replay,
                "permission":self.show_permission(grant),
            }),
            // Null means that the entry no longer exists.
            Outcome::Conflict { current_revision } => {
                json!({"status":"conflict", "current_revision":count(*current_revision)})
            }
            Outcome::Protected {} => json!({"status":"protected"}),
            Outcome::Groups { .. }
            | Outcome::Grants { .. }
            | Outcome::Contributions { .. }
            | Outcome::Receipt { .. }
            | Outcome::Comparison { .. }
            | Outcome::Proposals { .. }
            | Outcome::Evidence { .. }
            | Outcome::Requests { .. }
            | Outcome::Review { .. } => return Err(Failure::Changed),
        })
    }
}

/// Null is unknown, which is not zero.
fn count(value: Option<u64>) -> Option<String> {
    value.map(|value| value.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const TOKENS: &str = "9007199254740993";

    fn grant() -> TestResult<Grant> {
        Ok(serde_json::from_value(json!({
            "id":"ab".repeat(32), "revision":3, "team":"travel", "group":"travel",
            "issuer":"one", "recipient":"two", "kind":"analysis", "project":"p",
            "plan":"plan", "plan_revision":2, "step":"step", "max_tokens":500,
            "wall_secs":60, "expires_at":Timestamp::from_second(8_000)?,
            "revoked":false, "can_revoke":true,
        }))?)
    }

    fn group() -> TestResult<Group> {
        Ok(serde_json::from_value(json!({
            "id":"travel", "revision":5, "archived":false, "used_wall_secs":0,
            "content":{
                "name":"Travel",
                "members":[
                    {"instance":"one", "role":"contributor"},
                    {"instance":"two", "role":"reviewer"},
                ],
                "coordinator":"one", "goal":{"kind":"text", "text":"Plan the trip"},
                "budget":{"max_tokens":1000, "wall_secs":600},
                "deadline":Timestamp::from_second(9_000)?,
            },
        }))?)
    }

    fn contribution(can_cancel: bool) -> TestResult<AssistantContribution> {
        Ok(serde_json::from_value(json!({
            "id":"cd".repeat(32), "revision":4, "issuer":"one", "recipient":"two",
            "kind":"analysis", "state":"running", "can_cancel":can_cancel,
        }))?)
    }

    fn visit(rows: Vec<(&str, Row)>) -> TestResult<Visit> {
        let person = |handle: &str, id: &str| -> TestResult<Person> {
            Ok(Person {
                handle: handle.into(),
                instance: AssistantInstanceId::parse(id)?,
                name: id.to_uppercase(),
            })
        };
        Ok(Visit {
            listed: rows.len(),
            grant: NonZeroU64::MIN,
            share: NonZeroU64::MIN,
            writable: true,
            // The host clock is deliberately not on a whole second.
            checked: Timestamp::from_millisecond(7_000_900)?,
            own: AssistantInstanceId::parse("one")?,
            people: vec![person("p1", "one")?, person("p2", "two")?],
            rows: rows
                .into_iter()
                .map(|(handle, row)| (handle.to_owned(), row))
                .collect(),
            next: None,
        })
    }

    fn form(coordinator: &str, lifetime: Value) -> Value {
        json!({
            "name":"Travel", "members":[
                {"person":"p1", "role":"contributor"}, {"person":"p2", "role":"reviewer"},
            ],
            "coordinator":coordinator, "goal":{"kind":"text", "text":"Plan the trip"},
            "max_tokens":TOKENS, "wall_secs":600, "lifetime_secs":lifetime,
        })
    }

    fn request(tokens: &str, lifetime: Value) -> Value {
        json!({
            "kind":"request", "row":"g", "brief":"Compare both routes", "criteria":[],
            "dependencies":[], "artifacts":[], "max_tokens":tokens, "wall_secs":60,
            "lifetime_secs":lifetime,
        })
    }

    fn assign(rows: &[(&str, &str)], artifacts: &[&str]) -> Value {
        json!({
            "kind":"assign", "brief":"Compare both routes", "criteria":["Times fit"],
            "dependencies":[], "lifetime_secs":60,
            "artifacts":artifacts.iter().map(|byte| byte.repeat(32)).collect::<Vec<_>>(),
            "rows":rows.iter().map(|(row, tokens)| json!({
                "row":row, "max_tokens":tokens, "wall_secs":60,
            })).collect::<Vec<_>>(),
        })
    }

    /// Unused grant for this assistant that names its content.
    fn listed(id: &str, recipient: &str) -> TestResult<Grant> {
        let mut row = grant()?;
        row.id = id.repeat(32);
        row.recipient = AssistantInstanceId::parse(recipient)?;
        row.artifacts = vec![serde_json::from_value(json!({"digest":"12".repeat(32)}))?];
        Ok(row)
    }

    fn allow(member: &str, mode: &str, count: u32, lifetime: Value) -> Value {
        json!({
            "kind":"allow", "row":"g", "member":member, "purpose":"analysis", "mode":mode,
            "max_requests":count, "max_tokens":"400", "lifetime_secs":lifetime,
        })
    }

    fn permission(from: &str, revoked: bool, used: Option<u32>) -> TestResult<Row> {
        Ok(Row::Permission(serde_json::from_value(json!({
            "id":"reviews", "revision":3, "group":"travel", "from":from, "to":"two",
            "purpose":"review", "mode":"standing", "max_requests":5, "max_tokens":400,
            "revoked":revoked, "used":used,
        }))?))
    }

    fn planned(visit: &Visit, wish: Value) -> TestResult<Option<Change>> {
        Ok(visit.change(&serde_json::from_value(wish)?).ok())
    }

    #[test]
    fn only_confirming_an_addition_needs_the_device() {
        let row = json!({"row":"g"});
        let with = |kind: &str| {
            let mut wish = row.clone();
            wish["kind"] = json!(kind);
            wish
        };
        for (change, device) in [
            (json!({"kind":"create", "form":form("p1", json!(60))}), true),
            (
                json!({"kind":"update", "row":"g", "form":form("p1", Value::Null)}),
                true,
            ),
            (json!({"kind":"reassign", "row":"g", "member":"p2"}), true),
            (request("500", Value::Null), true),
            (assign(&[("g", "500"), ("h", "50")], &["12"]), true),
            (with("approve"), true),
            (with("propose"), true),
            (with("link"), true),
            (with("archive"), false),
            (with("revoke"), false),
            (with("cancel"), false),
            (allow("p2", "standing", 5, Value::Null), true),
            (with("withdraw"), false),
        ] {
            let apply = json!({"op":"apply", "review":"r", "change":change});
            assert!(
                serde_json::from_value::<Operation>(apply.clone()).is_ok(),
                "{apply}"
            );
            assert_eq!(needs_device(&apply), device, "{apply}");
            assert!(!needs_device(&json!({"op":"preview", "change":change})));
            let mut unknown = apply;
            unknown["extra"] = json!(true);
            assert!(!needs_device(&unknown));
        }
        for other in [json!({"op":"open"}), json!({"op":"apply"}), Value::Null] {
            assert!(!needs_device(&other));
        }
    }

    #[test]
    fn host_names_and_unknown_fields_are_refused() {
        for operation in [
            json!({"op":"open", "sharing_revision":"1"}),
            json!({"op":"section", "section":"grants", "group":"travel"}),
            json!({"op":"section", "section":"secrets"}),
            json!({"op":"receipt", "contribution":"cd"}),
            json!({"op":"compare", "contribution":"cd"}),
            json!({"op":"preview", "change":{"kind":"archive", "row":"g", "expected":"5"}}),
            json!({"op":"preview", "change":{"kind":"grant", "row":"g"}}),
            json!({"op":"preview", "change":{"kind":"create", "form":{"name":"x"}}}),
            json!({"op":"preview", "change":{"kind":"withdraw", "row":"g", "expected":"1"}}),
        ] {
            assert!(serde_json::from_value::<Operation>(operation).is_err());
        }
        // The bridge names a permission, never the browser.
        let mut named = allow("p2", "standing", 5, Value::Null);
        assert!(serde_json::from_value::<Wish>(named.clone()).is_ok());
        named["id"] = json!("x");
        assert!(serde_json::from_value::<Wish>(named).is_err());
        let section = json!({"op":"section", "section":"grants", "team":"t"});
        assert!(serde_json::from_value::<Operation>(section).is_ok());
    }

    #[test]
    fn a_team_change_carries_the_shown_revision_and_exact_counts() -> TestResult {
        let visit = visit(vec![("g", Row::Group(group()?))])?;
        let update = json!({"kind":"update", "row":"g", "form":form("p1", Value::Null)});
        let Some(Change::UpdateGroup {
            expected: 5,
            content,
            ..
        }) = planned(&visit, update)?
        else {
            return Err("update".into());
        };
        // Counts above the exact range of the browser arrive unchanged.
        assert_eq!(content.budget.max_tokens.to_string(), TOKENS);
        assert_eq!(content.deadline, Timestamp::from_second(9_000)?);
        let later = json!({"kind":"update", "row":"g", "form":form("p1", json!(60))});
        assert!(matches!(
            planned(&visit, later)?,
            Some(Change::UpdateGroup { content, .. })
                if content.deadline == Timestamp::from_second(7_060)?
        ));
        for refused in [
            json!({"kind":"update", "row":"g", "form":form("p2", Value::Null)}),
            json!({"kind":"update", "row":"other", "form":form("p1", Value::Null)}),
            json!({"kind":"create", "form":form("p1", Value::Null)}),
            json!({"kind":"create", "form":form("p9", json!(60))}),
            json!({"kind":"reassign", "row":"g", "member":"p1"}),
            // The goal is a text, so there are no steps.
            json!({"kind":"propose", "row":"g"}),
        ] {
            assert!(planned(&visit, refused)?.is_none());
        }
        let shown = visit.show_group(&group()?);
        assert_eq!(shown["revision"], json!("5"));
        assert_eq!(shown["used_tokens"], Value::Null);
        assert_eq!(shown["used_wall_secs"], json!("0"));
        for text in ["", "+1", "01", "1.0", "-1"] {
            assert!(decimal(text).is_err());
        }
        Ok(())
    }

    #[test]
    fn a_request_stays_within_its_grant_and_keeps_its_name() -> TestResult {
        let visit = visit(vec![("g", Row::Grant(grant()?))])?;
        let asked = |wish| -> TestResult<(String, Timestamp)> {
            match planned(&visit, wish)? {
                Some(Change::RequestContribution {
                    request_id, spec, ..
                }) => Ok((request_id, spec.deadline)),
                _ => Err("request".into()),
            }
        };
        let (first, deadline) = asked(request("500", json!(60)))?;
        assert_eq!(first.len(), 64);
        assert_eq!(deadline, Timestamp::from_second(7_060)?);
        assert_eq!(first, asked(request("500", json!(60)))?.0);
        assert_ne!(first, asked(request("400", json!(60)))?.0);
        // Never longer than the grant.
        for lifetime in [json!(86_400), Value::Null] {
            let end = asked(request("500", lifetime))?.1;
            assert_eq!(end, Timestamp::from_second(8_000)?);
        }
        assert!(planned(&visit, request("501", Value::Null))?.is_none());
        Ok(())
    }

    #[test]
    fn a_task_names_every_assistant_and_exactly_the_listed_content() -> TestResult {
        let mut other = listed("ae", "two")?;
        other.kind = Kind::Review;
        let mut silent = listed("af", "two")?;
        silent.artifacts.clear();
        let visit = visit(vec![
            ("g", Row::Grant(listed("ab", "two")?)),
            ("h", Row::Grant(listed("ac", "three")?)),
            ("again", Row::Grant(listed("ad", "two")?)),
            ("other", Row::Grant(other)),
            ("silent", Row::Grant(silent)),
        ])?;
        let change =
            planned(&visit, assign(&[("g", "500"), ("h", "50")], &["12"]))?.ok_or("task")?;
        let shown = visit.show_change(&change);
        assert_eq!(shown["kind"], json!("assign"));
        assert_eq!(shown["recipients"][0]["recipient"]["name"], json!("TWO"));
        assert_eq!(shown["recipients"][1]["max_tokens"], json!("50"));
        assert_eq!(shown["total_tokens"], json!("550"));
        assert_eq!(shown["total_secs"], json!("120"));
        assert!(summary(&change).contains("2 Assistenten"));
        let again = planned(&visit, assign(&[("g", "500"), ("h", "50")], &["12"]))?;
        assert!(again.is_some_and(|again| again == change));
        for refused in [
            assign(&[("g", "500")], &["12"]),
            assign(&[("g", "500"), ("h", "501")], &["12"]),
            assign(&[("g", "500"), ("h", "50")], &["34"]),
            assign(&[("g", "500"), ("h", "50")], &[]),
            assign(&[("g", "500"), ("again", "50")], &["12"]),
            assign(&[("h", "500"), ("other", "50")], &["12"]),
            assign(&[("h", "500"), ("silent", "50")], &["12"]),
        ] {
            assert!(planned(&visit, refused.clone())?.is_none(), "{refused}");
        }
        // A single request also keeps to the listed content.
        let mut single = request("500", json!(60));
        assert!(planned(&visit, single.clone())?.is_none());
        single["artifacts"] = json!(["12".repeat(32)]);
        assert!(planned(&visit, single)?.is_some());
        let shown = visit.show(&Row::Grant(listed("ab", "two")?));
        assert_eq!(shown["artifacts"], json!(["12".repeat(32)]));
        Ok(())
    }

    #[test]
    fn an_assigned_task_shows_the_part_without_accepted_work() -> TestResult {
        let mut visit = visit(vec![("g", Row::Grant(grant()?))])?;
        let rows: Vec<AssistantTaskOutcome> = serde_json::from_value(json!([
            {"recipient":"two", "contribution":contribution(false)?},
            {"recipient":"three"},
        ]))?;
        let result = Outcome::TaskAssigned {
            rows: rows.clone(),
            replay: false,
        };
        let mut answer = visit.outcome(&result).map_err(|_| "answer")?;
        visit.assigned(rows, &mut answer);
        assert_eq!(answer["what"], json!("task"));
        assert_eq!(answer["answers"][1]["contribution"], Value::Null);
        assert_eq!(answer["answers"][1]["row"], Value::Null);
        let handle = answer["answers"][0]["row"].as_str().ok_or("row")?;
        assert!(matches!(visit.row(handle), Some(Row::Contribution(_))));
        assert!(visit.row("g").is_none());
        Ok(())
    }

    #[test]
    fn a_comparison_names_its_rows_and_keeps_the_page() -> TestResult {
        let mut visit = visit(vec![("c", Row::Contribution(contribution(false)?))])?;
        let mut critique = listed("ac", "two")?;
        critique.kind = Kind::Review;
        let done = |id: &str, recipient: &str, outcome: &str| {
            json!({
                "contribution":{
                    "id":id.repeat(32), "revision":4, "issuer":"one", "recipient":recipient,
                    "kind":"analysis", "state":"completed", "result":"12".repeat(32),
                    "can_cancel":false,
                },
                "outcomes":[outcome], "omitted":true, "tokens":0,
            })
        };
        let found: AssistantResultComparison = serde_json::from_value(json!({
            "task":{
                "issuer":"one", "kind":"analysis", "brief":"Compare both routes",
                "criteria":["Times fit"],
            },
            "rows":[
                done("d1", "three", "met"),
                {"contribution":contribution(false)?, "omitted":false},
                done("d2", "two", "not_met"),
            ],
            "critiques":[critique], "limited":false,
        }))?;
        let shown = visit.compared(&found).map_err(|_| "comparison")?;
        assert_eq!(
            shown["criteria"][0]["outcomes"],
            json!(["met", null, "not_met"])
        );
        assert_eq!(shown["criteria"][0]["disagreement"], json!(true));
        assert_eq!(shown["rows"][0]["tokens"], json!("0"));
        assert_eq!(shown["rows"][0]["wall_secs"], Value::Null);
        assert_eq!(shown["rows"][1]["critique"], Value::Null);
        let handle = shown["critiques"][0]["row"].as_str().ok_or("critique")?;
        let mut wish = request("500", json!(60));
        wish["row"] = json!(handle);
        wish["artifacts"] = shown["critiques"][0]["artifacts"].clone();
        assert!(planned(&visit, wish)?.is_some());
        // The next comparison replaces only the rows of this one.
        visit.compared(&found).map_err(|_| "comparison")?;
        assert!(visit.row(handle).is_none());
        assert!(visit.row("c").is_some() && visit.rows.len() == 5);
        Ok(())
    }

    #[test]
    fn only_a_missing_comparison_keeps_the_page() {
        let contribution = || "cd".repeat(32);
        let missing = SdkError::RemoteCall(RemoteCallErrorKind::NotFound);
        let compare = Call::Compare {
            contribution: contribution(),
        };
        let receipt = Call::Receipt {
            contribution: contribution(),
        };
        assert!(incomparable(&compare, &missing));
        assert!(!incomparable(&receipt, &missing));
        let lost = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        assert!(!incomparable(&compare, &lost));
    }

    #[test]
    fn only_offered_rows_can_be_changed() -> TestResult {
        let mut free = grant()?;
        free.group = None;
        free.can_revoke = false;
        let mut foreign = grant()?;
        foreign.issuer = AssistantInstanceId::parse("two")?;
        let mut compared = grant()?;
        compared.kind = Kind::VerifyArtifact;
        for row in [free, foreign, compared] {
            let visit = visit(vec![("g", Row::Grant(row))])?;
            assert!(planned(&visit, request("500", Value::Null))?.is_none());
        }
        for can_cancel in [true, false] {
            let row = Row::Contribution(contribution(can_cancel)?);
            let visit = visit(vec![("g", row)])?;
            let cancel = planned(&visit, json!({"kind":"cancel", "row":"g"}))?;
            assert_eq!(cancel.is_some(), can_cancel);
        }
        let mut read_only = visit(vec![("g", Row::Grant(grant()?))])?;
        let revoke = || json!({"kind":"revoke", "row":"g"});
        assert!(matches!(
            planned(&read_only, revoke())?,
            Some(Change::RevokeGrant { expected: 3, .. })
        ));
        read_only.writable = false;
        assert!(planned(&read_only, revoke())?.is_none());
        Ok(())
    }

    #[test]
    fn a_permission_to_ask_keeps_to_the_team_and_its_bounds() -> TestResult {
        let mut page = visit(vec![("g", Row::Group(group()?))])?;
        page.people.push(Person {
            handle: "p3".into(),
            instance: AssistantInstanceId::parse("three")?,
            name: "THREE".into(),
        });
        let wish = || allow("p2", "standing", 5, Value::Null);
        let change = planned(&page, wish())?.ok_or("allow")?;
        let Change::AllowRequests {
            id,
            group: team,
            to,
            expires_at: None,
            daily: true,
            ..
        } = &change
        else {
            return Err("allow".into());
        };
        assert_eq!(
            (id.len(), team.as_str(), to.as_str()),
            (36, "travel", "two")
        );
        assert!(planned(&page, wish())?.is_some_and(|again| again == change));
        let shown = page.show_change(&change);
        assert_eq!(shown["issuer"]["own"], json!(true));
        assert_eq!(shown["recipient"]["name"], json!("TWO"));
        assert_eq!(shown["max_requests"], json!(5));
        assert_eq!(shown["expires_at"], Value::Null);
        assert_eq!(shown["daily"], json!(true));
        assert!(summary(&change).ends_with("bis zum Zurückziehen"));

        let limited = planned(&page, allow("p2", "one_task", 1, json!(60)))?;
        assert!(matches!(
            limited,
            Some(Change::AllowRequests { expires_at: Some(end), daily: false, .. })
                if end == Timestamp::from_second(7_060)?
        ));
        for refused in [
            allow("p1", "standing", 5, Value::Null),
            allow("p3", "standing", 5, Value::Null),
            allow("p9", "standing", 5, Value::Null),
            allow("p2", "one_task", 2, Value::Null),
            allow("p2", "standing", 1, Value::Null),
            allow("p2", "standing", 101, Value::Null),
            allow("p2", "standing", 0, Value::Null),
            allow("p2", "standing", 5, json!(0)),
        ] {
            assert!(planned(&page, refused.clone())?.is_none(), "{refused}");
        }
        let mut file = wish();
        file["purpose"] = json!("verify_artifact");
        assert!(planned(&page, file)?.is_none());

        // The page of a later read names a new permission.
        page.checked = Timestamp::from_second(7_001)?;
        assert!(matches!(
            planned(&page, wish())?,
            Some(Change::AllowRequests { id: later, .. }) if later != *id
        ));
        Ok(())
    }

    #[test]
    fn a_team_names_why_no_permission_is_possible() -> TestResult {
        let open = group()?;
        let mut archived = open.clone();
        archived.archived = true;
        let mut late = open.clone();
        late.content.deadline = Timestamp::from_second(7_000)?;
        let mut foreign = open.clone();
        foreign.content.members.remove(0);
        let mut alone = open.clone();
        alone.content.members.truncate(1);
        for (row, writable, reason) in [
            (open.clone(), true, "ready"),
            (open, false, "read_only"),
            (archived, true, "archived"),
            (late, true, "late"),
            (foreign, true, "not_member"),
            (alone, true, "alone"),
        ] {
            let mut page = visit(vec![("g", Row::Group(row.clone()))])?;
            page.writable = writable;
            assert_eq!(page.show_group(&row)["ask"], json!(reason));
            let allowed = planned(&page, allow("p2", "standing", 5, Value::Null))?;
            assert_eq!(allowed.is_some(), reason == "ready", "{reason}");
        }
        Ok(())
    }

    #[test]
    fn only_an_open_permission_of_the_selected_assistant_is_withdrawn() -> TestResult {
        for (from, revoked, writable, offered) in [
            ("one", false, true, true),
            ("one", true, true, false),
            ("three", false, true, false),
            ("one", false, false, false),
        ] {
            let mut page = visit(vec![("g", permission(from, revoked, None)?)])?;
            page.writable = writable;
            let shown = page.show(&page.rows[0].1);
            assert_eq!(shown["withdrawable"], json!(offered));
            assert_eq!(shown["used"], Value::Null);
            assert_eq!(shown["daily"], json!(false));
            assert_eq!(shown["expires_at"], Value::Null);
            let change = planned(&page, json!({"kind":"withdraw", "row":"g"}))?;
            assert_eq!(change.is_some(), offered);
            let Some(change) = change else { continue };
            assert!(matches!(
                change,
                Change::WithdrawRequests { expected: 3, .. }
            ));
            let shown = page.show_change(&change);
            assert_eq!(shown["team"], json!("travel"));
            assert_eq!(shown["recipient"]["name"], json!("TWO"));
        }
        let page = visit(vec![("g", permission("one", false, Some(0))?)])?;
        assert_eq!(page.show(&page.rows[0].1)["used"], json!(0));
        let mut daily = permission("one", false, None)?;
        if let Row::Permission(row) = &mut daily {
            row.daily = true;
        }
        let shown = visit(vec![("g", daily)])?;
        assert_eq!(shown.show(&shown.rows[0].1)["daily"], json!(true));
        // A permission is no team, and a team is no permission.
        let wrong = allow("p2", "standing", 5, Value::Null);
        assert!(planned(&page, wrong)?.is_none());
        let page = visit(vec![("g", Row::Group(group()?))])?;
        assert!(planned(&page, json!({"kind":"withdraw", "row":"g"}))?.is_none());
        Ok(())
    }

    #[test]
    fn a_proposal_serves_one_exact_confirmation() -> TestResult {
        let (one, two) = (NonZeroU64::MIN, NonZeroU64::MIN.saturating_add(1));
        let (digest, other) = (blake3::hash(b"wish"), blake3::hash(b"other"));
        let mut state = State {
            proposal: Some(Proposal {
                handle: "review".into(),
                digest,
                change: Change::ArchiveGroup {
                    id: "travel".into(),
                    expected: 5,
                },
                review: "ef".repeat(32),
                review_until: Timestamp::UNIX_EPOCH,
                until: Instant::now(),
                grant: one,
                share: one,
                device: false,
            }),
            ..State::default()
        };
        let proposal = state.proposal.take().ok_or("proposal")?;
        assert!(state.proposal.is_none());
        assert!(proposal.matches("review", one, digest, false));
        assert!(!proposal.matches("other", one, digest, false));
        assert!(!proposal.matches("review", two, digest, false));
        assert!(!proposal.matches("review", one, other, false));
        assert!(!proposal.matches("review", one, digest, true));
        Ok(())
    }

    #[test]
    fn a_missing_function_explains_itself_once() {
        let mut state = State::default();
        state.withdraw();
        assert_eq!(state.refused, Refusal::No);
        state.refused = Refusal::Explained;
        state.withdraw();
        assert_eq!(state.refused, Refusal::Hidden);
        for kind in [
            RemoteCallErrorKind::AuthorityDenied,
            RemoteCallErrorKind::AuthorityRevoked,
        ] {
            let error = SdkError::RemoteCall(kind);
            assert_eq!(missing(&error, false), Some(Missing::Sharing));
            // A page was shown before, so its release may only be outdated.
            assert_eq!(missing(&error, true), Some(Missing::Changed));
        }
        let error = SdkError::RemoteCall(RemoteCallErrorKind::Transport);
        assert_eq!(missing(&error, false), None);
        assert_eq!(missing(&error, true), None);
    }
}
