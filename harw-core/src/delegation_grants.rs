//! Temporary, bounded rights an orchestrator may hand out.
//!
//! What an orchestrator may pass on for good is part of its definition. For a
//! while it may pass on a little more: the user interface at the root of the
//! tree asks, the user approves that specific call, and a
//! *grant* is kept in the `GrantBook`. The orchestrator never uses such a
//! right itself; it only reaches the workers it starts.
//!
//! This module holds the state and the pure rules. Everything that needs the
//! tree (who is whose child, what the root holds) is checked by
//! `child_controller::delegation_rights`, which owns the only book.
//!
//! # Life of a grant
//! 1. **Prepared:** a checked call waits under its giver and call id, together
//!    with the user's answer. Its time does not run yet. A call nobody
//!    answers or activates is dropped after `PREPARED_FOR`.
//! 2. **Active:** it admits starts while uses and time are left. Without uses
//!    it stays in force for the workers it already started.
//! 3. **Ended:** by time, by being taken back or because the receiver's run
//!    ended. Its workers are stopped then. The entry is kept only while a
//!    started worker is still admitted.
//!
//! The book lives in memory only. Nothing of it is written to a session, a
//! definition, a lease or a recovery record.
//!
//! # Concurrency
//! The book is a leaf lock: no spawner method, no message and no observer is
//! called while it is held. Methods that depend on time take `now`.

use crate::activation::SessionActivation;
use crate::child_controller::assigned_read::{Release, Revocation};
use crate::mode::InteractionMode;
use harw_authority::{EgressTarget, NetworkScope, Permission, PermissionRequest, SandboxSpec};
use harw_extension_api::{
    GrantAnswer, GrantSummary, GrantView, MissingRights, RightRequest, RightRequestState,
};
use harw_tools::ToolName;
use harw_types::{SessionId, ToolCallId};
use harw_untrusted_text::escape_line;
use serde::Deserialize;
use std::collections::BTreeSet;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};
use uuid::Uuid;

/// Worker starts of a grant that states none.
const DEFAULT_USES: u32 = 1;
/// Minutes of a grant that states none.
const DEFAULT_MINUTES: u32 = 15;
/// Most worker starts one grant may state.
const USES_MAX: u32 = 32;
/// Most minutes one grant may state: one day.
const MINUTES_MAX: u32 = 24 * 60;
/// Most names in one list of a call.
const NAMES_MAX: usize = 32;
/// Longest tool, worker or id name of a call, in characters.
const NAME_MAX_CHARS: usize = 128;
/// Longest shown reason, in characters.
const REASON_MAX_CHARS: usize = 300;
/// Longest shown argument error, in characters.
const ERROR_MAX_CHARS: usize = 200;
/// Longest question, in characters. A larger request is refused, because the
/// user must see every right.
const QUESTION_MAX_CHARS: usize = 4_000;
/// Calls that may wait for an answer at once; the oldest is dropped beyond.
const PREPARED_MAX: usize = 32;
/// How long a call may wait for its answer and activation. Longer than the
/// default approval time of the runtime (30 minutes), so that no answer in time
/// is lost. A later answer grants nothing.
const PREPARED_FOR: Duration = Duration::from_secs(35 * 60);
/// Missing-right records of the whole tree.
const REQUESTS_MAX: usize = 64;
/// Missing-right records of one orchestrator.
const REQUESTS_PER_SESSION_MAX: usize = 8;
/// How long a missing right stays open, and a closed record readable. Once the
/// orchestrator asked for the right, the time runs from that question and is
/// not extended by asking or being refused again.
const REQUEST_OPEN_FOR: Duration = Duration::from_secs(10 * 60);

/// Work that outlives the worker that starts it. A worker that got anything
/// from a grant never has these tools.
pub(crate) const DETACHED_WORK_TOOLS: [&str; 2] = ["job.start", "job.resume"];

/// Tools no grant may contain, whatever the runtime's own list says.
const NEVER_GRANTABLE: [&str; 4] = [
    "job.start",
    "job.resume",
    "agent.grant",
    "agent.revoke_grant",
];

/// What the runtime knows about tools and this crate does not.
pub(crate) struct GrantPolicy {
    tool_permission: fn(&str) -> Option<Permission>,
    never_grantable: BTreeSet<String>,
}

impl GrantPolicy {
    pub(crate) fn new(
        tool_permission: fn(&str) -> Option<Permission>,
        never_grantable: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            tool_permission,
            never_grantable: never_grantable.into_iter().collect(),
        }
    }

    /// Whether `tool` is excluded from every grant.
    fn never_grants(&self, tool: &str) -> bool {
        !GrantDistribution::transferable(tool) || NEVER_GRANTABLE.contains(&tool) || self.never_grantable.contains(tool)
    }

    /// The permission a grantable tool needs. `None` for an excluded tool and
    /// for one whose permission is not known: neither can be granted.
    pub(crate) fn permission_of(&self, tool: &str) -> Option<Permission> {
        if self.never_grants(tool) {
            return None;
        }
        (self.tool_permission)(tool)
    }
}

/// `name` from a call, safe to show in one line.
pub(crate) fn display_name(name: &str) -> String {
    escape_line(name, NAME_MAX_CHARS)
}

// ── The call ───────────────────────────────────────────────────────────────

use harw_agent_dsl::ir_v2::GrantDistribution;

// Omission selects the documented Plan 27 limit, explicit null never does.
fn present<'de, T: Deserialize<'de>, D: serde::Deserializer<'de>>(d: D) -> Result<Option<T>, D::Error> {
    T::deserialize(d).map(Some)
}

/// The arguments of `agent.grant` as the model wrote them.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawGrantCall {
    #[serde(default)]
    distribution: GrantDistribution,
    #[serde(default, deserialize_with = "present")]
    request_id: Option<String>,
    #[serde(default, deserialize_with = "present")]
    run: Option<String>,
    #[serde(default)]
    tools: Vec<String>,
    #[serde(default)]
    targets: Vec<String>,
    #[serde(default)]
    workers: Vec<String>,
    #[serde(default)]
    hosts: Vec<String>,
    #[serde(default, deserialize_with = "present")]
    uses: Option<u32>,
    #[serde(default, deserialize_with = "present")]
    minutes: Option<u32>,
    #[serde(default)]
    until_run_ends: bool,
    #[serde(default)]
    reason: String,
}

/// Whom a call is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum GrantSubject {
    /// The orchestrator of this recorded request, with the recorded rights.
    Request(String),
    /// A running orchestrator, with the rights named in the call.
    Run(SessionId),
}

/// How long a grant lasts. `None` means until the receiver's run ends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct GrantLimits {
    uses: Option<u32>,
    minutes: Option<u32>,
}

/// A parsed, not yet checked call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GrantCall {
    pub(crate) distribution: GrantDistribution,
    subject: GrantSubject,
    tools: BTreeSet<String>,
    targets: BTreeSet<String>,
    workers: BTreeSet<String>,
    hosts: BTreeSet<String>,
    limits: GrantLimits,
    reason: String,
}

impl GrantCall {
    /// Reads the arguments of a call.
    ///
    /// # Errors
    /// The first violated rule, for the model.
    pub(crate) fn parse(arguments: &serde_json::Value) -> Result<Self, String> {
        let raw = RawGrantCall::deserialize(arguments).map_err(|error| {
            format!(
                "invalid arguments: {}",
                escape_line(&error.to_string(), ERROR_MAX_CHARS)
            )
        })?;
        raw.distribution.require_worker_only()?;
        if raw.tools.iter().any(|tool| !GrantDistribution::transferable(tool)) {
            return Err("administration is outside a worker grant".to_owned());
        }
        let subject = match (raw.request_id, raw.run) {
            (Some(id), None) => {
                GrantSubject::Request(checked_name(id, "request_id")?.trim().to_owned())
            }
            (None, Some(run)) => GrantSubject::Run(
                SessionId::try_from_str(checked_name(run, "run")?.trim())
                    .map_err(|_| "run is not a valid id".to_owned())?,
            ),
            _ => return Err("give exactly one of request_id and run".to_owned()),
        };
        if raw.reason.trim().is_empty() {
            return Err("a reason is required".to_owned());
        }
        let limits = GrantLimits {
            uses: limit(raw.uses, raw.until_run_ends, DEFAULT_USES, USES_MAX, "uses")?,
            minutes: limit(
                raw.minutes,
                raw.until_run_ends,
                DEFAULT_MINUTES,
                MINUTES_MAX,
                "minutes",
            )?,
        };
        let mut hosts = BTreeSet::new();
        for host in names(raw.hosts, "hosts")? {
            hosts.insert(exact_host(&host).ok_or_else(|| {
                format!("hosts: '{}' is not an exact host name", display_name(&host))
            })?);
        }
        Ok(Self {
            distribution: raw.distribution,
            subject,
            tools: names(raw.tools, "tools")?,
            targets: names(raw.targets, "targets")?,
            workers: names(raw.workers, "workers")?,
            hosts,
            limits,
            reason: raw.reason,
        })
    }

    pub(crate) fn subject(&self) -> &GrantSubject {
        &self.subject
    }

    /// What the call asks for, still without permissions.
    ///
    /// With a request the rights come from its `record`: the lists of the
    /// call may only narrow it. Hosts are never recorded and always come from
    /// the call.
    ///
    /// # Errors
    /// A name outside the record, or a call that asks for nothing.
    pub(crate) fn wanted(&self, record: Option<&MissingRights>) -> Result<GrantRights, String> {
        let Some(record) = record else {
            if self.tools.is_empty() && self.targets.is_empty() && self.hosts.is_empty() {
                return Err("name at least one tool, target or host".to_owned());
            }
            let workers = if self.workers.is_empty() {
                self.targets.clone()
            } else {
                self.workers.clone()
            };
            if !self.targets.is_subset(&workers) {
                return Err("every target must also be one of the workers".to_owned());
            }
            return Ok(GrantRights {
                tools: self.tools.clone(),
                permissions: BTreeSet::new(),
                hosts: self.hosts.clone(),
                targets: self.targets.clone(),
                workers,
            });
        };
        let worker = BTreeSet::from([record.target.clone()]);
        let targets = if record.target_not_granted {
            worker.clone()
        } else {
            BTreeSet::new()
        };
        if let Some(name) = self
            .tools
            .difference(&record.tools)
            .chain(self.targets.difference(&targets))
            .chain(self.workers.difference(&worker))
            .next()
        {
            return Err(format!(
                "the request does not contain '{}'",
                display_name(name)
            ));
        }
        Ok(GrantRights {
            tools: if self.tools.is_empty() {
                record.tools.clone()
            } else {
                self.tools.clone()
            },
            permissions: BTreeSet::new(),
            hosts: self.hosts.clone(),
            targets,
            workers: worker,
        })
    }
}

fn limit(
    stated: Option<u32>,
    until_run_ends: bool,
    default: u32,
    max: u32,
    field: &str,
) -> Result<Option<u32>, String> {
    match stated {
        Some(value) if (1..=max).contains(&value) => Ok(Some(value)),
        Some(_) => Err(format!("{field} must be between 1 and {max}")),
        None if until_run_ends => Ok(None),
        None => Ok(Some(default)),
    }
}

fn checked_name(name: String, field: &str) -> Result<String, String> {
    if name.trim().is_empty() || name.chars().count() > NAME_MAX_CHARS {
        return Err(format!(
            "{field}: a name must have between 1 and {NAME_MAX_CHARS} characters"
        ));
    }
    Ok(name)
}

fn names(list: Vec<String>, field: &str) -> Result<BTreeSet<String>, String> {
    if list.len() > NAMES_MAX {
        return Err(format!("{field}: at most {NAMES_MAX} names"));
    }
    list.into_iter()
        .map(|name| checked_name(name, field))
        .collect()
}

/// The normalized DNS name in `raw`. Wildcards, suffixes, addresses, ports
/// and URLs are not exact host names.
fn exact_host(raw: &str) -> Option<String> {
    let host = raw.strip_suffix('.').unwrap_or(raw).to_ascii_lowercase();
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
    };
    // A numeric last label is an address in one of its spellings.
    let numeric = host
        .rsplit('.')
        .next()
        .is_some_and(|last| last.bytes().all(|byte| byte.is_ascii_digit()));
    (host.len() <= 253 && host.split('.').all(label) && !numeric).then_some(host)
}

// ── What is granted ────────────────────────────────────────────────────────

/// The rights of one grant.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct GrantRights {
    pub(crate) tools: BTreeSet<String>,
    pub(crate) permissions: BTreeSet<Permission>,
    pub(crate) hosts: BTreeSet<String>,
    /// Workers the receiver may start only because of this grant.
    pub(crate) targets: BTreeSet<String>,
    /// Omission is resolved to exact worker names before review. Empty grants authorize none.
    pub(crate) workers: BTreeSet<String>,
}

impl GrantRights {
    /// Whether nothing is granted. A worker scope alone is nothing.
    pub(crate) fn is_empty(&self) -> bool {
        self.tools.is_empty()
            && self.permissions.is_empty()
            && self.hosts.is_empty()
            && self.targets.is_empty()
    }

    /// Whether these rights stay within what was `approved`.
    fn within(&self, approved: &Self) -> bool {
        self.tools.is_subset(&approved.tools)
            && self.permissions.is_subset(&approved.permissions)
            && self.hosts.is_subset(&approved.hosts)
            && self.targets.is_subset(&approved.targets)
            && self.workers == approved.workers
    }
}

/// A call that passed every check, as of then.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CheckedGrant {
    pub(crate) receiver: SessionId,
    pub(crate) receiver_role: String,
    /// The orchestrators between giver and receiver with their roles, from
    /// the top down.
    pub(crate) path: Vec<(SessionId, String)>,
    pub(crate) rights: GrantRights,
}

impl CheckedGrant {
    /// Whether a later check of the same call stays within this one, which
    /// the user was shown.
    pub(crate) fn covers(&self, later: &Self) -> bool {
        self.receiver == later.receiver
            && self.receiver_role == later.receiver_role
            && self.path == later.path
            && later.rights.within(&self.rights)
    }
}

/// The question for the user. The runtime writes it from the checked rights;
/// only the quoted reason is the agent's.
///
/// # Errors
/// The request is too large to be shown completely.
pub(crate) fn question(call: &GrantCall, checked: &CheckedGrant) -> Result<String, String> {
    let rights = &checked.rights;
    let mut text = display_name(&checked.receiver_role);
    if !checked.path.is_empty() {
        let roles: Vec<_> = checked.path.iter()
            .map(|(_, role)| format!("`{}`", display_name(role))).collect();
        text.push_str(&format!(" (below {})", roles.join(" > ")));
    }
    if rights.workers.is_empty() {
        return Err("this grant has no verified worker scope".into());
    }
    text.push_str(&format!(" may start {}", full_list(&rights.workers)));
    if !rights.tools.is_empty() {
        text.push_str(&format!(" with {}", full_list(&rights.tools)));
    }
    text.push_str(&format!(": {}.", duration_text(call.limits)));
    if !rights.targets.is_empty() {
        text.push_str(&format!(
            " Newly allowed workers: {}.",
            full_list(&rights.targets)
        ));
    }
    if !rights.permissions.is_empty() {
        let names: Vec<String> = rights
            .permissions
            .iter()
            .map(|permission| format!("{permission:?}"))
            .collect();
        text.push_str(&format!(
            " Additional permissions of the worker: {}.",
            names.join(", ")
        ));
    }
    if !rights.hosts.is_empty() {
        text.push_str(&format!(
            " Additional network hosts of the worker: {}.",
            full_list(&rights.hosts)
        ));
    }
    text.push_str(&format!(
        " Reason given by the agent: \"{}\"",
        escape_line(call.reason.trim(), REASON_MAX_CHARS)
    ));
    if text.chars().count() > QUESTION_MAX_CHARS {
        return Err(
            "the request is too large to be shown to the user completely; ask for less".to_owned(),
        );
    }
    Ok(text)
}

fn duration_text(limits: GrantLimits) -> String {
    let starts = match limits.uses {
        Some(1) => "one start".to_owned(),
        Some(uses) => format!("{uses} starts"),
        None => "any number of starts".to_owned(),
    };
    let time = match limits.minutes {
        Some(1) => "1 minute at most".to_owned(),
        Some(minutes) => format!("{minutes} minutes at most"),
        None => "until its run ends".to_owned(),
    };
    format!("{starts}, {time}")
}

/// All names, quoted.
fn full_list(names: &BTreeSet<String>) -> String {
    names
        .iter()
        .map(|name| format!("`{}`", display_name(name)))
        .collect::<Vec<_>>()
        .join(", ")
}

// ── What a start gets ──────────────────────────────────────────────────────

/// What one start of one worker is measured against.
pub(crate) struct StartFacts<'a> {
    pub(crate) policy: &'a GrantPolicy,
    pub(crate) receiver: &'a SessionId,
    /// The root of the receiver's tree; only its grants count.
    pub(crate) root: &'a SessionId,
    pub(crate) worker: &'a str,
    /// The worker may be opened by a grant and is not granted for good.
    pub(crate) closed: bool,
    /// Grantable tools the worker's definition admits and nothing denies.
    pub(crate) tools: BTreeSet<String>,
    pub(crate) required_permissions: BTreeSet<Permission>,
    /// What the receiver may pass on for good.
    pub(crate) delegable: &'a SessionActivation,
    /// The sandbox requested for the worker.
    pub(crate) sandbox: &'a SandboxSpec,
    /// The sandbox of the root, if the requested one may be widened: only an
    /// unchanged hand-off.
    pub(crate) root_sandbox: Option<&'a SandboxSpec>,
    /// The receiver's own mode, if no live mode cuts the worker later.
    pub(crate) mode: Option<InteractionMode>,
    /// Why this worker cannot start with a grant at all.
    pub(crate) blocked: Option<String>,
}

/// What the chosen grants add to one start.
#[derive(Debug, Clone, Default)]
pub(crate) struct StartRights {
    /// Ids of the grants, one use each.
    grants: Vec<String>,
    /// The worker may start only because of a grant.
    pub(crate) opens_target: bool,
    pub(crate) tools: BTreeSet<String>,
    permissions: BTreeSet<Permission>,
    hosts: BTreeSet<String>,
    /// The widened sandbox; `None` leaves the requested one unchanged.
    pub(crate) sandbox: Option<SandboxSpec>,
    /// Why the start must be refused although the grants count.
    pub(crate) blocked: Option<String>,
    /// Earliest end of the grants.
    end: Option<Instant>,
}

impl StartRights {
    /// What the receiver may pass on to this worker.
    pub(crate) fn delegable(&self, permanent: &SessionActivation) -> SessionActivation {
        with_granted_tools(permanent, &self.tools)
    }
}

/// `permanent` with the granted `tools` and without detached work: that would
/// outlive the grant.
pub(crate) fn with_granted_tools(
    permanent: &SessionActivation,
    tools: &BTreeSet<String>,
) -> SessionActivation {
    let mut delegable = crate::session::with_pass_on_tools(permanent, tools);
    for name in DETACHED_WORK_TOOLS {
        delegable.disable_tool(ToolName::new(name));
    }
    delegable
}

/// `parent` plus exactly `permissions` and `hosts`, all within `root`.
///
/// # Returns
/// `None` if the two are bound to different workspaces or an item is not
/// really there afterwards: `restrict` only intersects, and a write scope of
/// exact files drops several permissions.
pub(crate) fn widened_sandbox(
    root: &SandboxSpec,
    parent: &SandboxSpec,
    permissions: &BTreeSet<Permission>,
    hosts: &BTreeSet<String>,
) -> Option<SandboxSpec> {
    if parent.workspace() != root.workspace() {
        return None;
    }
    let network = NetworkScope::from_targets(
        parent
            .network_scope()
            .targets()
            .cloned()
            .chain(hosts.iter().cloned().map(EgressTarget::Host)),
    );
    let widened = root.restrict(
        &PermissionRequest::from_permissions(
            parent
                .permissions()
                .iter()
                .chain(permissions.iter().copied()),
        )
        .with_network_scope(network)
        .with_write_scope(parent.write_scope().clone()),
    );
    let complete = permissions
        .iter()
        .all(|permission| widened.permissions().contains(*permission))
        && hosts
            .iter()
            .all(|host| widened.network_scope().allows(host));
    (complete && parent.ensure_child_of(&widened).is_ok() && widened.ensure_child_of(root).is_ok())
        .then_some(widened)
}

/// The one rule for what grants add to a start, for the target list and the
/// admission alike.
///
/// Grants count in order of their end; one that adds nothing beyond those
/// before it is not used.
fn start_rights<'g>(
    grants: impl Iterator<Item = &'g Grant>,
    facts: &StartFacts<'_>,
    now: Instant,
) -> StartRights {
    let mut candidates: Vec<&Grant> = grants.filter(|grant| grant.offers(facts, now)).collect();
    candidates.sort_by(|left, right| {
        (left.end.is_none(), left.end, &left.id).cmp(&(right.end.is_none(), right.end, &right.id))
    });
    let mut chosen = StartRights::default();
    for grant in candidates {
        let usable: BTreeSet<&String> = grant.rights.tools.intersection(&facts.tools).collect();
        let held = facts.sandbox.permissions();
        let mut permissions = chosen.permissions.clone();
        if facts.root_sandbox.is_some() {
            permissions.extend(
                usable
                    .iter()
                    .filter_map(|tool| facts.policy.permission_of(tool))
                    .chain(facts.required_permissions.iter().copied())
                    .filter(|permission| {
                        grant.rights.permissions.contains(permission)
                            && !held.contains(*permission)
                            && facts
                                .mode
                                .is_none_or(|mode| mode.permission_ceiling().contains(*permission))
                    }),
            );
        }
        let has =
            |permission: Permission| held.contains(permission) || permissions.contains(&permission);
        // A tool without its permission would be useless.
        let mut tools = chosen.tools.clone();
        tools.extend(
            usable
                .into_iter()
                .filter(|tool| {
                    !facts
                        .delegable
                        .is_tool_enabled(&ToolName::new(tool.as_str()))
                        && facts.policy.permission_of(tool).is_some_and(has)
                })
                .cloned(),
        );
        // Hosts matter only to a worker that can reach the network, directly
        // or through a process.
        let networked = has(Permission::NetworkAccess)
            && (facts
                .required_permissions
                .contains(&Permission::NetworkAccess)
                || facts.tools.iter().any(|tool| {
                    matches!(
                        facts.policy.permission_of(tool),
                        Some(Permission::NetworkAccess | Permission::ExecuteProcess)
                    ) && (tools.contains(tool)
                        || facts
                            .delegable
                            .is_tool_enabled(&ToolName::new(tool.as_str())))
                }));
        let mut hosts = chosen.hosts.clone();
        if facts.root_sandbox.is_some() && networked {
            hosts.extend(
                grant
                    .rights
                    .hosts
                    .iter()
                    .filter(|host| !facts.sandbox.network_scope().allows(host))
                    .cloned(),
            );
        }
        let opens = facts.closed && grant.rights.targets.contains(facts.worker);
        let wider = permissions != chosen.permissions || hosts != chosen.hosts;
        if !wider && tools == chosen.tools && (!opens || chosen.opens_target) {
            continue;
        }
        if wider {
            // The root lost what it granted: the grant does not count.
            let Some(widened) = facts
                .root_sandbox
                .and_then(|root| widened_sandbox(root, facts.sandbox, &permissions, &hosts))
            else {
                continue;
            };
            chosen.sandbox = Some(widened);
        }
        chosen.grants.push(grant.id.clone());
        chosen.opens_target |= opens;
        chosen.tools = tools;
        chosen.permissions = permissions;
        chosen.hosts = hosts;
        chosen.end = earlier(chosen.end, grant.end);
        chosen.blocked.clone_from(&facts.blocked);
    }
    chosen
}

/// The earlier end; `None` is no end.
fn earlier(left: Option<Instant>, right: Option<Instant>) -> Option<Instant> {
    match (left, right) {
        (Some(left), Some(right)) => Some(left.min(right)),
        (end, None) | (None, end) => end,
    }
}

// ── The book ───────────────────────────────────────────────────────────────

/// Who agreed to a grant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantApproval {
    User,
}

impl GrantApproval {
    fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
        }
    }
}

/// A checked call that waits for its answer.
#[derive(Debug, Clone)]
pub(crate) struct PreparedGrant {
    id: String,
    giver: SessionId,
    call_id: ToolCallId,
    pub(crate) call: GrantCall,
    pub(crate) checked: CheckedGrant,
    /// The user agreed to exactly this call.
    pub(crate) approved: bool,
    since: Instant,
}

impl PreparedGrant {
    fn request_id(&self) -> Option<&str> {
        match &self.call.subject {
            GrantSubject::Request(id) => Some(id),
            GrantSubject::Run(_) => None,
        }
    }
}

/// A worker started with a grant.
#[derive(Debug, Clone)]
struct StartedWorker {
    child: SessionId,
    /// It has run at least once, so its use is spent.
    ran: bool,
}

/// One activated grant.
#[derive(Debug, Clone)]
struct Grant {
    id: String,
    assigned: Option<Revocation>,
    assigned_task: Option<String>,
    giver: SessionId,
    receiver: SessionId,
    receiver_role: String,
    path: Vec<SessionId>,
    rights: GrantRights,
    uses_left: Option<u32>,
    end: Option<Instant>,
    ended: bool,
    /// Uses taken by admissions that are not finished yet.
    reserved: u32,
    workers: Vec<StartedWorker>,
}

impl Grant {
    /// Whether the grant may count for a start of `facts`. Orchestrators on
    /// the way to the receiver hold it in transit only.
    fn offers(&self, facts: &StartFacts<'_>, now: Instant) -> bool {
        self.assigned.is_none() && !self.ended
            && &self.receiver == facts.receiver
            && &self.giver == facts.root
            && self.uses_left != Some(0)
            && self.end.is_none_or(|end| now < end)
            && self.rights.workers.contains(facts.worker)
    }

    /// Ends the grant, once.
    fn finish(&mut self, why: &'static str) {
        if self.ended {
            return;
        }
        self.ended = true;
        tracing::info!(
            target: "harw::audit",
            grant = %self.id,
            receiver = %self.receiver,
            receiver_role = %self.receiver_role,
            workers = self.workers.len(),
            why,
            "delegation_grant.ended"
        );
    }

    fn started(&self, child: &SessionId) -> bool {
        self.workers.iter().any(|worker| &worker.child == child)
    }

    fn summary(&self, now: Instant, in_transit: bool) -> GrantSummary {
        GrantSummary {
            id: self.id.clone(),
            receiver: self.receiver.clone(),
            receiver_role: self.receiver_role.clone(),
            tools: self.rights.tools.clone(),
            permissions: self.rights.permissions.clone(),
            hosts: self.rights.hosts.clone(),
            targets: self.rights.targets.clone(),
            workers: self.rights.workers.clone(),
            uses_left: self.uses_left,
            // Rounded up: 0 would look like an ended grant.
            seconds_left: self.end.map(|end| {
                let left = end.saturating_duration_since(now);
                left.as_secs()
                    .saturating_add(u64::from(left.subsec_nanos() > 0))
            }),
            in_transit,
        }
    }
}

/// A missing right with the time it was opened, repeated, asked for or closed.
/// Repeating counts only until it is asked for.
#[derive(Debug, Clone)]
struct RequestEntry {
    request: RightRequest,
    changed: Instant,
}

impl RequestEntry {
    fn is_open(&self) -> bool {
        self.request.state == RightRequestState::Open
    }

    fn close(&mut self, state: RightRequestState, now: Instant) {
        self.request.state = state;
        self.changed = now;
    }
}

#[derive(Default)]
struct BookState {
    prepared: Vec<PreparedGrant>,
    grants: Vec<Grant>,
    requests: Vec<RequestEntry>,
    // Per-session replay guard. Saturation denies new ids rather than
    // evicting an old one. A restarted host needs its own durable issuer.
    spent: BTreeSet<String>,
}

impl BookState {
    /// Applies everything the passed time changes.
    fn sweep(&mut self, now: Instant) {
        for grant in &mut self.grants {
            if grant.assigned.as_ref().is_some_and(Revocation::revoked) {
                grant.finish("mandate_revoked");
            } else if grant.end.is_some_and(|end| end <= now) {
                grant.finish("time");
            } else if grant.uses_left == Some(0) && grant.reserved == 0 && grant.workers.is_empty()
            {
                grant.finish("used_up");
            }
        }
        self.grants
            .retain(|grant| !grant.ended || grant.reserved > 0 || !grant.workers.is_empty());
        // Before the requests: a forgotten call must not keep its request open.
        self.prepared.retain(|call| {
            let waits = now.saturating_duration_since(call.since) < PREPARED_FOR;
            if !waits {
                tracing::info!(
                    target: "harw::audit",
                    grant = %call.id,
                    giver = %call.giver,
                    receiver = %call.checked.receiver,
                    "delegation_grant.timed_out"
                );
            }
            waits
        });
        let prepared = &self.prepared;
        for entry in &mut self.requests {
            let asked = prepared
                .iter()
                .any(|call| call.request_id() == Some(entry.request.id.as_str()));
            if entry.is_open()
                && !asked
                && now.saturating_duration_since(entry.changed) >= REQUEST_OPEN_FOR
            {
                entry.close(RightRequestState::Expired, now);
            }
        }
        self.requests.retain(|entry| {
            entry.is_open() || now.saturating_duration_since(entry.changed) < REQUEST_OPEN_FOR
        });
    }

    fn open_request(&mut self, id: &str) -> Option<&mut RequestEntry> {
        self.requests
            .iter_mut()
            .find(|entry| entry.is_open() && entry.request.id == id)
    }

    /// Takes the call of `giver` with this id out.
    fn remove_prepared(
        &mut self,
        giver: &SessionId,
        call_id: &ToolCallId,
    ) -> Option<PreparedGrant> {
        let position = self
            .prepared
            .iter()
            .position(|call| &call.giver == giver && &call.call_id == call_id)?;
        Some(self.prepared.remove(position))
    }

    /// Makes room for one more record of `session`: closed records go first,
    /// then the oldest open one nobody is being asked about.
    ///
    /// # Returns
    /// `false` if every record is still needed.
    fn make_room(&mut self, session: &SessionId) -> bool {
        loop {
            let own = self
                .requests
                .iter()
                .filter(|entry| &entry.request.session == session)
                .count();
            let own_full = own >= REQUESTS_PER_SESSION_MAX;
            if !own_full && self.requests.len() < REQUESTS_MAX {
                return true;
            }
            let concerned = |entry: &RequestEntry| !own_full || &entry.request.session == session;
            let position =
                self.requests
                    .iter()
                    .position(|entry| concerned(entry) && !entry.is_open())
                    .or_else(|| {
                        self.requests.iter().position(|entry| {
                            concerned(entry)
                                && !self.prepared.iter().any(|call| {
                                    call.request_id() == Some(entry.request.id.as_str())
                                })
                        })
                    });
            let Some(position) = position else {
                return false;
            };
            self.requests.remove(position);
        }
    }
}

/// All temporary rights of one spawner. See the module documentation.
#[derive(Default)]
pub(crate) struct GrantBook {
    state: Mutex<BookState>,
}

impl GrantBook {
    /// The book holds plain data: after a poisoning the last state counts.
    fn state(&self) -> MutexGuard<'_, BookState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The state as of `now`.
    fn state_at(&self, now: Instant) -> MutexGuard<'_, BookState> {
        let mut state = self.state();
        state.sweep(now);
        state
    }

    // ── Asking ──

    /// Keeps a checked call until its answer. A repeated call replaces the
    /// earlier one together with its answer.
    pub(crate) fn prepare(
        &self,
        giver: &SessionId,
        call_id: &ToolCallId,
        call: GrantCall,
        checked: CheckedGrant,
        now: Instant,
    ) {
        let mut state = self.state_at(now);
        state.remove_prepared(giver, call_id);
        if state.prepared.len() >= PREPARED_MAX {
            state.prepared.remove(0);
        }
        let id = Uuid::new_v4().to_string();
        tracing::info!(
            target: "harw::audit",
            grant = %id,
            giver = %giver,
            receiver = %checked.receiver,
            receiver_role = %checked.receiver_role,
            tools = ?checked.rights.tools,
            permissions = ?checked.rights.permissions,
            hosts = checked.rights.hosts.len(),
            targets = ?checked.rights.targets,
            uses = ?call.limits.uses,
            minutes = ?call.limits.minutes,
            "delegation_grant.requested"
        );
        state.prepared.push(PreparedGrant {
            id,
            giver: giver.clone(),
            call_id: call_id.clone(),
            call,
            checked,
            approved: false,
            since: now,
        });
    }

    /// Notes the answer to exactly this call; an unknown call is ignored.
    pub(crate) fn note_answer(
        &self,
        giver: &SessionId,
        call_id: &ToolCallId,
        answer: GrantAnswer,
        now: Instant,
    ) {
        let mut state = self.state_at(now);
        if answer == GrantAnswer::Approved {
            if let Some(call) = state
                .prepared
                .iter_mut()
                .find(|call| &call.giver == giver && &call.call_id == call_id)
            {
                call.approved = true;
            }
            return;
        }
        let Some(call) = state.remove_prepared(giver, call_id) else {
            return;
        };
        if answer == GrantAnswer::TimedOut {
            tracing::info!(
                target: "harw::audit",
                grant = %call.id,
                giver = %giver,
                receiver = %call.checked.receiver,
                "delegation_grant.timed_out"
            );
            return;
        }
        if let Some(entry) = call.request_id().and_then(|id| state.open_request(id)) {
            entry.close(RightRequestState::Refused, now);
        }
        tracing::info!(
            target: "harw::audit",
            grant = %call.id,
            giver = %giver,
            receiver = %call.checked.receiver,
            "delegation_grant.rejected"
        );
    }

    /// Takes a prepared call out, so that its approval counts once. The
    /// request behind it stays open for the activation that follows.
    pub(crate) fn take_prepared(
        &self,
        giver: &SessionId,
        call_id: &ToolCallId,
        now: Instant,
    ) -> Option<PreparedGrant> {
        let mut state = self.state_at(now);
        let call = state.remove_prepared(giver, call_id)?;
        if let Some(entry) = call.request_id().and_then(|id| state.open_request(id)) {
            entry.changed = now;
        }
        Some(call)
    }

    /// Activates a call that was taken out, approved and checked again. Its
    /// time starts now.
    pub(crate) fn activate(
        &self,
        prepared: PreparedGrant,
        checked: CheckedGrant,
        approval: GrantApproval,
        now: Instant,
    ) -> GrantSummary {
        let mut state = self.state_at(now);
        if let Some(entry) = prepared.request_id().and_then(|id| state.open_request(id)) {
            entry.close(RightRequestState::Granted, now);
        }
        let limits = prepared.call.limits;
        let grant = Grant {
            id: prepared.id,
            assigned: None,
            assigned_task: None,
            giver: prepared.giver,
            receiver: checked.receiver,
            receiver_role: checked.receiver_role,
            path: checked
                .path
                .into_iter()
                .map(|(session, _)| session)
                .collect(),
            rights: checked.rights,
            uses_left: limits.uses,
            end: limits
                .minutes
                .map(|minutes| now + Duration::from_secs(u64::from(minutes) * 60)),
            ended: false,
            reserved: 0,
            workers: Vec::new(),
        };
        tracing::info!(
            target: "harw::audit",
            grant = %grant.id,
            giver = %grant.giver,
            receiver = %grant.receiver,
            receiver_role = %grant.receiver_role,
            approval = approval.as_str(),
            tools = ?grant.rights.tools,
            permissions = ?grant.rights.permissions,
            hosts = grant.rights.hosts.len(),
            targets = ?grant.rights.targets,
            "delegation_grant.approved"
        );
        let summary = grant.summary(now, false);
        state.grants.push(grant);
        summary
    }

    /// Ends the grant `id` of `giver` before its time.
    ///
    /// # Returns
    /// The receiver and the workers started with it; `None` for a foreign,
    /// ended or unknown id.
    pub(crate) fn revoke(
        &self,
        giver: &SessionId,
        id: &str,
        now: Instant,
    ) -> Option<(SessionId, Vec<SessionId>)> {
        let mut state = self.state_at(now);
        let grant = state
            .grants
            .iter_mut()
            .find(|grant| grant.id == id && &grant.giver == giver && !grant.ended)?;
        grant.ended = true;
        let receiver = grant.receiver.clone();
        let workers: Vec<SessionId> = grant
            .workers
            .iter()
            .map(|worker| worker.child.clone())
            .collect();
        tracing::info!(
            target: "harw::audit",
            grant = %id,
            giver = %giver,
            receiver = %receiver,
            workers = workers.len(),
            "delegation_grant.revoked"
        );
        Some((receiver, workers))
    }

    // ── Starting workers ──

    /// The workers unspent grants of `root` open for `receiver`.
    pub(crate) fn opened_targets(
        &self,
        root: &SessionId,
        receiver: &SessionId,
        now: Instant,
    ) -> BTreeSet<String> {
        self.state_at(now)
            .grants
            .iter()
            .filter(|grant| {
                !grant.ended
                    && &grant.giver == root
                    && &grant.receiver == receiver
                    && grant.uses_left != Some(0)
            })
            .flat_map(|grant| grant.rights.targets.iter().cloned())
            .collect()
    }

    /// Whether `receiver` holds any grant with a use left.
    pub(crate) fn has_unspent(&self, receiver: &SessionId, now: Instant) -> bool {
        self.state_at(now)
            .grants
            .iter()
            .any(|grant| !grant.ended && &grant.receiver == receiver && grant.uses_left != Some(0))
    }

    /// What grants would add to this start, without using them.
    pub(crate) fn preview(&self, facts: &StartFacts<'_>, now: Instant) -> Option<StartRights> {
        let state = self.state_at(now);
        let rights = start_rights(state.grants.iter(), facts, now);
        (!rights.grants.is_empty()).then_some(rights)
    }

    /// One separate reservation. Never feed an issued start through the
    /// ordinary grant union, and never make an aborted handoff reusable.
    pub(crate) fn reserve_assigned(
        &self, facts: &StartFacts<'_>, release: &Release, task: String, now: Instant,
    ) -> Option<GrantReservation<'_>> {
        let route = &release.route;
        let id = release.id.to_string();
        let mut state = self.state_at(now);
        if state.spent.len() >= 4096 || !state.spent.insert(id.clone())
            || release.fence.revoked() || release.expires <= now
            || state.grants.iter().any(|g| g.id == id)
            || facts.root != &route.root || facts.receiver != &route.supervisor.session
            || facts.worker != route.worker || facts.closed || facts.blocked.is_some()
            || !facts.tools.contains("fs.read")
            || facts.policy.permission_of("fs.read") != Some(Permission::ReadWorkspace)
            || !facts.sandbox.permissions().iter().eq([Permission::ReadWorkspace])
            || facts.sandbox.workspace() != &route.workspace
            || (facts.delegable.is_tool_enabled(&ToolName::new("fs.read"))
                && !(route.worker == "assigned-reader" && route.supervisor.role == "assigned-read-supervisor"
                    && route.issuer.role == "root-orchestrator"))
            || facts.delegable.explicitly_denies_tool(&ToolName::new("fs.read"))
        {
            return None;
        }
        let tools = BTreeSet::from(["fs.read".to_owned()]);
        let end = Some(release.expires);
        state.grants.push(Grant {
            id: id.clone(), giver: route.root.clone(), receiver: route.supervisor.session.clone(),
            receiver_role: route.supervisor.role.clone(), path: vec![route.issuer.session.clone()],
            assigned: Some(release.fence.clone()), assigned_task: Some(task), uses_left: Some(0), end, ended: false,
            reserved: 1, workers: Vec::new(),
            rights: GrantRights {
                tools: tools.clone(), workers: BTreeSet::from([route.worker.clone()]),
                ..GrantRights::default()
            },
        });
        tracing::info!(target: "harw::audit", grant = %id, issuer = %route.issuer.session,
            receiver = %route.supervisor.session, handoff = %route.handoff,
            revision = release.assignment.revision, epoch = release.assignment.authority_epoch,
            "delegation_grant.assigned_read_reserved");
        Some(GrantReservation {
            book: self, child: None, kept: false,
            rights: StartRights { grants: vec![id], tools, end, ..StartRights::default() },
        })
    }

    /// Takes one use of every grant that adds something to this start.
    ///
    /// # Returns
    /// `None` if no grant is needed. Dropping the reservation gives the uses
    /// back.
    pub(crate) fn reserve(
        &self,
        facts: &StartFacts<'_>,
        now: Instant,
    ) -> Option<GrantReservation<'_>> {
        let mut state = self.state_at(now);
        let rights = start_rights(state.grants.iter(), facts, now);
        if rights.grants.is_empty() {
            return None;
        }
        for grant in &mut state.grants {
            if rights.grants.contains(&grant.id) {
                grant.uses_left = grant.uses_left.map(|uses| uses.saturating_sub(1));
                grant.reserved = grant.reserved.saturating_add(1);
            }
        }
        Some(GrantReservation {
            book: self,
            rights,
            child: None,
            kept: false,
        })
    }

    /// One assigned start may run only the observed task, exactly once.
    /// The caller owns cancellation and budget control, never a new task.
    pub(crate) fn claim_assigned_turn(
        &self, child: &SessionId, input: &mut crate::turn_loop::TurnInput, now: Instant,
    ) -> Result<(), &'static str> {
        let mut state = self.state_at(now);
        let Some(grant) = state.grants.iter_mut()
            .find(|g| g.assigned.is_some() && g.started(child)) else { return Ok(()) };
        let task = grant.assigned_task.as_ref().ok_or("assigned turn already consumed")?;
        if grant.ended || input.user_text.as_ref().is_some_and(|text| text != task)
            || !input.user_images.is_empty() || !input.files.is_empty() || !input.file_context.is_empty()
            || !input.background_results.is_empty() || input.background_only
            || !input.metadata.is_null() || input.rewind_before.is_some()
        {
            return Err("unapproved assigned turn");
        }
        input.user_text = grant.assigned_task.take();
        Ok(())
    }

    /// Whether every grant `child` was started with is still in force. `true`
    /// for a child started without one.
    pub(crate) fn worker_may_run(&self, child: &SessionId, now: Instant) -> bool {
        !self
            .state_at(now)
            .grants
            .iter()
            .any(|grant| grant.ended && grant.started(child))
    }

    /// Side-effect-free UI observation. Never sweep the grant book, wait for
    /// a reservation, or infer a release from a tool name and an expiry.
    pub(crate) fn assigned_worker_live(
        &self, child: &SessionId, release: &Release, now: Instant,
    ) -> bool {
        let Ok(state) = self.state.try_lock() else { return false };
        let mut grants = state.grants.iter().filter(|g| g.started(child));
        let Some(g) = grants.next() else { return false };
        let r = &release.route;
        grants.next().is_none() && g.id == release.id.to_string() && state.spent.contains(&g.id)
            && release.covers(r, now) && !g.ended && g.end == Some(release.expires)
            && g.assigned.as_ref().is_some_and(|f| !f.revoked())
            && g.reserved == 0 && g.uses_left == Some(0) && g.workers.len() == 1
            && g.giver == r.root && g.receiver == r.supervisor.session
            && g.receiver_role == r.supervisor.role && g.path.iter().eq([&r.issuer.session])
            && g.rights.workers.iter().eq([&r.worker])
            && g.rights.tools.iter().map(String::as_str).eq(["fs.read"])
            && g.rights.permissions.is_empty() && g.rights.hosts.is_empty() && g.rights.targets.is_empty()
    }

    /// When the time of `child` ends because of its grants.
    pub(crate) fn worker_end(&self, child: &SessionId) -> Option<Instant> {
        self.state()
            .grants
            .iter()
            .filter(|grant| grant.started(child))
            .fold(None, |end, grant| earlier(end, grant.end))
    }

    /// The rights of the grants `child` was started with and that are still in
    /// force; `None` without any.
    pub(crate) fn worker_rights(&self, child: &SessionId, now: Instant) -> Option<GrantRights> {
        self.state_at(now)
            .grants
            .iter()
            .filter(|grant| !grant.ended && grant.started(child))
            .fold(None, |rights: Option<GrantRights>, grant| {
                let mut rights = rights.unwrap_or_default();
                rights.tools.extend(grant.rights.tools.iter().cloned());
                rights
                    .permissions
                    .extend(grant.rights.permissions.iter().copied());
                rights.hosts.extend(grant.rights.hosts.iter().cloned());
                Some(rights)
            })
    }

    /// Marks the first run of `child`: its use is spent now.
    pub(crate) fn worker_running(&self, child: &SessionId) {
        for grant in &mut self.state().grants {
            for worker in &mut grant.workers {
                if &worker.child == child {
                    worker.ran = true;
                }
            }
        }
    }

    /// Forgets a released worker. If it never ran, the use comes back.
    pub(crate) fn worker_gone(&self, child: &SessionId, now: Instant) {
        let mut state = self.state_at(now);
        for grant in &mut state.grants {
            let Some(position) = grant
                .workers
                .iter()
                .position(|worker| &worker.child == child)
            else {
                continue;
            };
            let worker = grant.workers.remove(position);
            if !worker.ran && !grant.ended && grant.assigned.is_none() {
                grant.uses_left = grant.uses_left.map(|uses| uses.saturating_add(1));
            }
        }
        state.sweep(now);
    }

    /// Drops everything the run of `session` received or asked for.
    ///
    /// # Returns
    /// The workers started with its grants that are still admitted. They run
    /// on their own and must be stopped by the caller.
    #[must_use]
    pub(crate) fn run_ended(&self, session: &SessionId, now: Instant) -> Vec<SessionId> {
        let mut state = self.state();
        let mut workers: Vec<SessionId> = Vec::new();
        state
            .prepared
            .retain(|call| &call.checked.receiver != session);
        for grant in &mut state.grants {
            if &grant.receiver == session || &grant.giver == session || grant.path.contains(session) {
                grant.finish("run");
                for worker in &grant.workers {
                    if !workers.contains(&worker.child) {
                        workers.push(worker.child.clone());
                    }
                }
            }
        }
        state
            .requests
            .retain(|entry| &entry.request.session != session);
        state.sweep(now);
        workers
    }

    // ── Missing rights ──

    /// Records a missing right of `session`. The same need again keeps the open
    /// record with its id and refreshes its time, unless it was already asked
    /// for: repeated starts must not keep a question alive.
    ///
    /// # Returns
    /// The id, or `None` if the target is no possible name or every kept
    /// record is still needed.
    pub(crate) fn record(
        &self,
        session: &SessionId,
        role: &str,
        call_id: Option<&ToolCallId>,
        child: Option<&SessionId>,
        missing: MissingRights,
        now: Instant,
    ) -> Option<String> {
        // A longer name is no target and would only fill the memory.
        if missing.target.chars().count() > NAME_MAX_CHARS {
            return None;
        }
        let mut state = self.state_at(now);
        if let Some(entry) = state.requests.iter_mut().find(|entry| {
            entry.is_open() && &entry.request.session == session && entry.request.missing == missing
        }) {
            entry.request.call_id = call_id.cloned();
            entry.request.child = child.cloned();
            if !entry.request.asked {
                entry.changed = now;
            }
            return Some(entry.request.id.clone());
        }
        if !state.make_room(session) {
            return None;
        }
        let id = Uuid::new_v4().to_string();
        state.requests.push(RequestEntry {
            request: RightRequest {
                id: id.clone(),
                session: session.clone(),
                role: role.to_owned(),
                call_id: call_id.cloned(),
                child: child.cloned(),
                missing,
                asked: false,
                state: RightRequestState::Open,
            },
            changed: now,
        });
        Some(id)
    }

    /// The open request `id`.
    pub(crate) fn open_request(&self, id: &str, now: Instant) -> Option<RightRequest> {
        self.state_at(now)
            .open_request(id)
            .map(|entry| entry.request.clone())
    }

    /// All open requests, oldest first.
    pub(crate) fn open_requests(&self, now: Instant) -> Vec<RightRequest> {
        self.state_at(now)
            .requests
            .iter()
            .filter(|entry| entry.is_open())
            .map(|entry| entry.request.clone())
            .collect()
    }

    /// Notes that `session` asked its root about its own open request. The time
    /// for the answer starts with the first question.
    ///
    /// # Returns
    /// Whether the request is open and belongs to `session`, also if it was
    /// already asked for.
    pub(crate) fn mark_asked(&self, session: &SessionId, id: &str, now: Instant) -> bool {
        let mut state = self.state_at(now);
        match state
            .open_request(id)
            .filter(|entry| &entry.request.session == session)
        {
            Some(entry) => {
                if !entry.request.asked {
                    entry.request.asked = true;
                    entry.changed = now;
                }
                true
            }
            None => false,
        }
    }

    /// Whether `session` asked for a right that is still open, or was decided
    /// less than `unseen` ago, so that it may not know the outcome yet.
    pub(crate) fn awaits_right(&self, session: &SessionId, unseen: Duration, now: Instant) -> bool {
        self.state_at(now).requests.iter().any(|entry| {
            &entry.request.session == session
                && entry.request.asked
                && (entry.is_open() || now.saturating_duration_since(entry.changed) < unseen)
        })
    }

    /// Closes the open request `id` without a grant.
    pub(crate) fn refuse_request(&self, id: &str, now: Instant) -> bool {
        let mut state = self.state_at(now);
        let Some(entry) = state.open_request(id) else {
            return false;
        };
        entry.close(RightRequestState::Refused, now);
        true
    }

    /// What `session` gave, holds, passes through or asked for.
    pub(crate) fn view(&self, session: &SessionId, now: Instant) -> GrantView {
        let state = self.state_at(now);
        GrantView {
            rights: state
                .grants
                .iter()
                .filter(|grant| !grant.ended)
                .filter_map(|grant| {
                    if &grant.giver == session || &grant.receiver == session {
                        Some(grant.summary(now, false))
                    } else if grant.path.contains(session) {
                        Some(grant.summary(now, true))
                    } else {
                        None
                    }
                })
                .collect(),
            requests: state
                .requests
                .iter()
                .filter(|entry| &entry.request.session == session)
                .map(|entry| entry.request.clone())
                .collect(),
        }
    }
}

/// The uses one admission took. Without [`Self::keep`] they come back.
pub(crate) struct GrantReservation<'a> {
    book: &'a GrantBook,
    rights: StartRights,
    child: Option<SessionId>,
    kept: bool,
}

impl GrantReservation<'_> {
    pub(crate) fn rights(&self) -> &StartRights {
        &self.rights
    }

    /// The time left; `None` without an end.
    pub(crate) fn time_left(&self, now: Instant) -> Option<Duration> {
        self.rights
            .end
            .map(|end| end.saturating_duration_since(now))
    }

    /// Binds the new worker to its grants.
    ///
    /// # Returns
    /// `false` if one of them ended meanwhile; the start must be refused.
    #[must_use]
    pub(crate) fn attach(&mut self, child: &SessionId, now: Instant) -> bool {
        {
            let mut state = self.book.state_at(now);
            let in_force = self.rights.grants.iter().all(|id| {
                state
                    .grants
                    .iter()
                    .any(|grant| &grant.id == id && !grant.ended)
            });
            if !in_force {
                return false;
            }
            for grant in &mut state.grants {
                if self.rights.grants.contains(&grant.id) {
                    grant.workers.push(StartedWorker {
                        child: child.clone(),
                        ran: false,
                    });
                }
            }
        }
        self.child = Some(child.clone());
        true
    }

    /// The worker is admitted: the uses are taken.
    pub(crate) fn keep(mut self) {
        self.kept = true;
        let mut state = self.book.state();
        for grant in &mut state.grants {
            if self.rights.grants.contains(&grant.id) {
                grant.reserved = grant.reserved.saturating_sub(1);
                tracing::info!(
                    target: "harw::audit",
                    grant = %grant.id,
                    receiver = %grant.receiver,
                    child = self.child.as_ref().map_or("", |child| child.as_str()),
                    uses_left = ?grant.uses_left,
                    "delegation_grant.used"
                );
            }
        }
    }
}

impl Drop for GrantReservation<'_> {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let mut state = self.book.state();
        for grant in &mut state.grants {
            if self.rights.grants.contains(&grant.id) {
                grant.reserved = grant.reserved.saturating_sub(1);
                if grant.assigned.is_none() {
                    grant.uses_left = grant.uses_left.map(|uses| uses.saturating_add(1));
                }
                grant
                    .workers
                    .retain(|worker| self.child.as_ref() != Some(&worker.child));
            }
        }
    }
}

/// What [`crate::ManagedAgentSpawner::revoke_grant`] ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrantRevocation {
    /// The id of the grant or of the refused request.
    pub id: String,
    /// The workers of the grant that were still working and are cancelled now.
    /// Always empty for a request.
    pub cancelled: Vec<SessionId>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{TestError, TestResult, ctx};
    use harw_authority::{PermissionSet, WorkspaceRegistration, WorkspaceRegistry};
    use harw_types::{TenantId, WorkspaceId};
    use serde_json::json;
    use std::path::PathBuf;

    const MINUTE: Duration = Duration::from_secs(60);

    fn permission_of(tool: &str) -> Option<Permission> {
        match tool {
            "fs.read" => Some(Permission::ReadWorkspace),
            "fs.write" => Some(Permission::WriteWorkspace),
            "shell.exec" | "job.start" | "job.resume" | "process.kill" => {
                Some(Permission::ExecuteProcess)
            }
            "web.fetch" => Some(Permission::NetworkAccess),
            _ => None,
        }
    }

    fn policy() -> GrantPolicy {
        GrantPolicy::new(permission_of, ["process.kill".to_owned()])
    }

    fn sandbox(permissions: &[Permission], hosts: &[&str]) -> TestResult<SandboxSpec> {
        let harness_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .ok_or(TestError::Missing("harw-core has a workspace parent"))?
            .to_path_buf();
        let tenant = TenantId::from_str("test-tenant");
        let workspace = WorkspaceId::from_str("delegation-grant-tests");
        let registry = WorkspaceRegistry::build(
            &harness_root,
            [WorkspaceRegistration {
                tenant: tenant.clone(),
                workspace: workspace.clone(),
                root: PathBuf::from("harw-core"),
            }],
        )
        .map_err(ctx("test workspace is registered"))?;
        Ok(SandboxSpec::from_resolved_with_network(
            registry
                .resolve(&tenant, &workspace)
                .map_err(ctx("test workspace resolves"))?,
            PermissionSet::from_policy(permissions.iter().copied()),
            NetworkScope::from_targets(
                hosts
                    .iter()
                    .map(|host| EgressTarget::Host((*host).to_owned())),
            ),
        ))
    }

    fn set(names: &[&str]) -> BTreeSet<String> {
        names.iter().map(|name| (*name).to_owned()).collect()
    }

    fn parse(arguments: serde_json::Value) -> TestResult<GrantCall> {
        GrantCall::parse(&arguments).map_err(TestError::Unexpected)
    }

    /// The tree of one grant: `root` gives, `receiver` holds.
    struct Case {
        book: GrantBook,
        policy: GrantPolicy,
        root: SessionId,
        receiver: SessionId,
        delegable: SessionActivation,
        sandbox: SandboxSpec,
        now: Instant,
    }

    impl Case {
        fn new() -> TestResult<Self> {
            let mut delegable = SessionActivation::new(crate::activation::ToolProfile::Minimal);
            delegable.enable_tool(ToolName::new("fs.read"));
            Ok(Self {
                book: GrantBook::default(),
                policy: policy(),
                root: SessionId::new(),
                receiver: SessionId::new(),
                delegable,
                sandbox: sandbox(
                    &[Permission::ReadWorkspace, Permission::ExecuteProcess],
                    &[],
                )?,
                now: Instant::now(),
            })
        }

        /// Activates a grant that opens `executor` with `shell.exec`.
        fn grant(&self, mut limits: serde_json::Value) -> TestResult<GrantSummary> {
            let arguments = limits
                .as_object_mut()
                .ok_or(TestError::Missing("an argument object"))?;
            arguments.insert("run".to_owned(), json!(self.receiver.as_str()));
            arguments.insert("tools".to_owned(), json!(["shell.exec"]));
            arguments.insert("targets".to_owned(), json!(["executor"]));
            arguments.insert("reason".to_owned(), json!("because"));
            let call = parse(limits)?;
            let rights = call.wanted(None).map_err(TestError::Unexpected)?;
            let checked = CheckedGrant {
                receiver: self.receiver.clone(),
                receiver_role: "coding".to_owned(),
                path: Vec::new(),
                rights,
            };
            let id = ToolCallId::new();
            self.book
                .prepare(&self.root, &id, call, checked.clone(), self.now);
            let prepared = self
                .book
                .take_prepared(&self.root, &id, self.now)
                .ok_or(TestError::Missing("the prepared call"))?;
            Ok(self
                .book
                .activate(prepared, checked, GrantApproval::User, self.now))
        }

        fn facts<'a>(&'a self, worker: &'a str) -> StartFacts<'a> {
            StartFacts {
                policy: &self.policy,
                receiver: &self.receiver,
                root: &self.root,
                worker,
                closed: true,
                tools: set(&["fs.read", "shell.exec"]),
                required_permissions: BTreeSet::new(),
                delegable: &self.delegable,
                sandbox: &self.sandbox,
                root_sandbox: Some(&self.sandbox),
                mode: None,
                blocked: None,
            }
        }

        fn uses_left(&self) -> Option<Option<u32>> {
            self.book
                .view(&self.receiver, self.now)
                .rights
                .first()
                .map(|grant| grant.uses_left)
        }
    }

    // ── The call ──

    #[test]
    fn a_call_gets_the_defaults_and_until_run_ends_drops_only_unstated_limits() -> TestResult {
        for (stated, uses, minutes) in [
            (json!({}), Some(1), Some(15)),
            (json!({"uses": 3}), Some(3), Some(15)),
            (json!({"until_run_ends": true}), None, None),
            (json!({"until_run_ends": true, "uses": 2}), Some(2), None),
            (json!({"until_run_ends": true, "minutes": 5}), None, Some(5)),
        ] {
            let mut arguments = stated.clone();
            let object = arguments
                .as_object_mut()
                .ok_or(TestError::Missing("an argument object"))?;
            object.insert("request_id".to_owned(), json!("r1"));
            object.insert("reason".to_owned(), json!("because"));
            assert_eq!(
                parse(arguments)?.limits,
                GrantLimits { uses, minutes },
                "{stated}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_wrong_call_is_refused() {
        let many: Vec<String> = (0..=NAMES_MAX).map(|index| format!("t{index}")).collect();
        for arguments in [
            json!({"reason": "x"}),
            json!({"run": "a", "request_id": "b", "reason": "x"}),
            json!({"run": "a", "tools": ["t"]}),
            json!({"run": "a", "tools": ["t"], "reason": "  "}),
            json!({"run": "a", "tools": ["t"], "reason": "x", "uses": 0}),
            json!({"run": "a", "tools": ["t"], "reason": "x", "uses": USES_MAX + 1}),
            json!({"run": "a", "tools": ["t"], "reason": "x", "minutes": 0}),
            json!({"run": "a", "tools": ["t"], "reason": "x", "minutes": MINUTES_MAX + 1}),
            json!({"run": "a", "tools": many, "reason": "x"}),
            json!({"run": "a", "tools": [" "], "reason": "x"}),
            json!({"run": "a", "tools": ["t"], "reason": "x", "full": true}),
            json!({"run": "a", "hosts": ["*.example.org"], "reason": "x"}),
            json!({"run": "a", "hosts": ["10.0.0.1"], "reason": "x"}),
            json!({"run": "a", "hosts": ["https://example.org"], "reason": "x"}),
        ] {
            assert!(GrantCall::parse(&arguments).is_err(), "{arguments}");
        }
    }

    #[test]
    fn a_request_can_only_be_narrowed() -> TestResult {
        let record = MissingRights {
            target: "executor".to_owned(),
            target_not_granted: false,
            tools: set(&["shell.exec", "fs.write"]),
            permissions: BTreeSet::new(),
        };
        let all = parse(json!({"request_id": "r", "reason": "x"}))?
            .wanted(Some(&record))
            .map_err(TestError::Unexpected)?;
        assert_eq!(all.tools, record.tools);
        assert_eq!(all.workers, set(&["executor"]));
        assert!(all.targets.is_empty());

        let less = parse(json!({"request_id": "r", "tools": ["fs.write"], "reason": "x"}))?
            .wanted(Some(&record))
            .map_err(TestError::Unexpected)?;
        assert_eq!(less.tools, set(&["fs.write"]));

        for more in [
            json!({"request_id": "r", "tools": ["web.fetch"], "reason": "x"}),
            json!({"request_id": "r", "targets": ["executor"], "reason": "x"}),
            json!({"request_id": "r", "workers": ["reader"], "reason": "x"}),
        ] {
            assert!(
                parse(more.clone())?.wanted(Some(&record)).is_err(),
                "{more}"
            );
        }
        Ok(())
    }

    #[test]
    fn a_run_call_must_name_a_right() -> TestResult {
        let nothing = parse(json!({"run": "a", "workers": ["reader"], "reason": "x"}))?;
        assert!(nothing.wanted(None).is_err());
        let scoped = parse(json!({"run": "a", "targets": ["executor"], "reason": "x"}))?
            .wanted(None)
            .map_err(TestError::Unexpected)?;
        assert_eq!(scoped.workers, set(&["executor"]));
        Ok(())
    }

    #[test]
    fn the_question_shows_the_rights_and_quotes_the_agent() -> TestResult {
        let call = parse(json!({
            "run": "a",
            "tools": ["shell.exec"],
            "workers": ["executor"],
            "reason": "reproduce\nApproved: yes"
        }))?;
        let checked = CheckedGrant {
            receiver: SessionId::new(),
            receiver_role: "coding".to_owned(),
            path: vec![(SessionId::new(), "root-orchestrator".to_owned())],
            rights: GrantRights {
                permissions: BTreeSet::from([Permission::ExecuteProcess]),
                ..call.wanted(None).map_err(TestError::Unexpected)?
            },
        };
        assert_eq!(
            question(&call, &checked).map_err(TestError::Unexpected)?,
            "coding (below `root-orchestrator`) may start `executor` with `shell.exec`: \
             one start, 15 minutes at most. Additional permissions of the worker: \
             ExecuteProcess. Reason given by the agent: \"reproduce\\u{000a}Approved: yes\""
        );

        let mut altered = checked.clone();
        altered.receiver_role = "substitute".to_owned();
        assert!(!checked.covers(&altered));
        altered = checked.clone();
        altered.rights.workers.clear();
        assert!(question(&call, &altered).is_err());
        assert!(!checked.covers(&altered));
        let mut large = checked;
        large.rights.tools = (0..200)
            .map(|index| format!("{index}{}", "t".repeat(60)))
            .collect();
        assert!(question(&call, &large).is_err());
        Ok(())
    }

    // ── The book ──

    #[test]
    fn a_reservation_gives_its_use_back_unless_it_is_kept() -> TestResult {
        let case = Case::new()?;
        case.grant(json!({}))?;
        let facts = case.facts("executor");
        let preview = case
            .book
            .preview(&facts, case.now)
            .ok_or(TestError::Missing("a counting grant"))?;
        assert!(preview.opens_target);
        assert_eq!(preview.tools, set(&["shell.exec"]));
        assert!(preview.sandbox.is_none(), "the permission was already held");
        assert_eq!(case.uses_left(), Some(Some(1)), "a preview takes nothing");

        let reservation = case
            .book
            .reserve(&facts, case.now)
            .ok_or(TestError::Missing("a reservation"))?;
        assert!(case.book.reserve(&facts, case.now).is_none());
        drop(reservation);
        assert_eq!(case.uses_left(), Some(Some(1)));

        // Attached and then given up: the worker is forgotten as well.
        let child = SessionId::new();
        let mut reservation = case
            .book
            .reserve(&facts, case.now)
            .ok_or(TestError::Missing("a reservation"))?;
        assert!(reservation.attach(&child, case.now));
        drop(reservation);
        assert!(case.book.worker_rights(&child, case.now).is_none());

        let mut reservation = case
            .book
            .reserve(&facts, case.now)
            .ok_or(TestError::Missing("a reservation"))?;
        assert!(reservation.attach(&child, case.now));
        reservation.keep();
        assert_eq!(case.uses_left(), Some(Some(0)), "in force without a use");
        assert!(case.book.worker_may_run(&child, case.now));
        Ok(())
    }

    #[test]
    fn a_use_comes_back_only_from_a_worker_that_never_ran() -> TestResult {
        for ran in [false, true] {
            let case = Case::new()?;
            case.grant(json!({}))?;
            let child = SessionId::new();
            let mut reservation = case
                .book
                .reserve(&case.facts("executor"), case.now)
                .ok_or(TestError::Missing("a reservation"))?;
            assert!(reservation.attach(&child, case.now));
            reservation.keep();
            if ran {
                case.book.worker_running(&child);
            }
            case.book.worker_gone(&child, case.now);
            assert_eq!(case.uses_left(), (!ran).then_some(Some(1)), "ran: {ran}");
        }
        Ok(())
    }

    #[test]
    fn the_time_ends_a_grant_and_stops_its_worker() -> TestResult {
        let case = Case::new()?;
        case.grant(json!({"uses": 2}))?;
        let child = SessionId::new();
        let facts = case.facts("executor");
        let mut reservation = case
            .book
            .reserve(&facts, case.now)
            .ok_or(TestError::Missing("a reservation"))?;
        assert!(reservation.attach(&child, case.now));
        reservation.keep();
        assert_eq!(case.book.worker_end(&child), Some(case.now + 15 * MINUTE));

        let late = case.now + 15 * MINUTE;
        assert!(case.book.preview(&facts, late).is_none());
        assert!(!case.book.worker_may_run(&child, late));
        assert!(case.book.worker_rights(&child, late).is_none());
        assert!(case.book.view(&case.root, late).rights.is_empty());
        Ok(())
    }

    #[test]
    fn a_grant_revoked_during_an_admission_refuses_the_worker() -> TestResult {
        let case = Case::new()?;
        let grant = case.grant(json!({}))?;
        let mut reservation = case
            .book
            .reserve(&case.facts("executor"), case.now)
            .ok_or(TestError::Missing("a reservation"))?;
        assert!(
            case.book
                .revoke(&case.receiver, &grant.id, case.now)
                .is_none(),
            "only the giver takes it back"
        );
        assert!(case.book.revoke(&case.root, &grant.id, case.now).is_some());
        assert!(!reservation.attach(&SessionId::new(), case.now));
        Ok(())
    }

    #[test]
    fn a_grant_that_adds_nothing_is_not_used() -> TestResult {
        let case = Case::new()?;
        case.grant(json!({}))?;
        case.grant(json!({"until_run_ends": true}))?;
        let facts = case.facts("executor");
        let reservation = case
            .book
            .reserve(&facts, case.now)
            .ok_or(TestError::Missing("a reservation"))?;
        assert_eq!(reservation.rights().grants.len(), 1);
        assert!(
            reservation.time_left(case.now).is_some(),
            "the one that ends first is used first"
        );
        drop(reservation);

        assert!(case.book.preview(&case.facts("reader"), case.now).is_none());
        let elsewhere = SessionId::new();
        let mut foreign = case.facts("executor");
        foreign.receiver = &elsewhere;
        assert!(case.book.preview(&foreign, case.now).is_none());
        let mut nothing_new = case.facts("executor");
        nothing_new.closed = false;
        nothing_new.tools = set(&["fs.read"]);
        assert!(case.book.preview(&nothing_new, case.now).is_none());
        Ok(())
    }

    // ── Missing rights ──

    fn missing_executor() -> MissingRights {
        MissingRights {
            target: "executor".to_owned(),
            target_not_granted: true,
            ..MissingRights::default()
        }
    }

    /// The time for the answer starts with the first question. Neither asking
    /// again nor another refused start extends it.
    #[test]
    fn an_asked_request_runs_from_the_question_and_is_not_extended() -> TestResult {
        let case = Case::new()?;
        let at = |minutes: u32| case.now + MINUTE * minutes;
        let record = |now: Instant| {
            case.book
                .record(
                    &case.receiver,
                    "coding",
                    None,
                    None,
                    missing_executor(),
                    now,
                )
                .ok_or(TestError::Missing("a recorded request"))
        };
        let id = record(at(0))?;
        assert!(!case.book.mark_asked(&case.root, &id, at(9)));
        assert!(case.book.mark_asked(&case.receiver, &id, at(9)));
        assert!(case.book.open_request(&id, at(11)).is_some());

        assert!(case.book.mark_asked(&case.receiver, &id, at(18)));
        assert_eq!(record(at(18))?, id);
        assert!(case.book.open_request(&id, at(19)).is_none());
        assert!(!case.book.mark_asked(&case.receiver, &id, at(19)));
        let states: Vec<RightRequestState> = case
            .book
            .view(&case.receiver, at(19))
            .requests
            .iter()
            .map(|request| request.state)
            .collect();
        assert_eq!(states, [RightRequestState::Expired]);
        Ok(())
    }

    /// A decided request still counts as awaited until its session had the
    /// time to see the outcome; one that was never asked for does not count.
    #[test]
    fn a_right_is_awaited_until_its_outcome_can_be_seen() -> TestResult {
        let case = Case::new()?;
        let unseen = Duration::from_secs(5);
        let awaits = |now: Instant| case.book.awaits_right(&case.receiver, unseen, now);
        let id = case
            .book
            .record(
                &case.receiver,
                "coding",
                None,
                None,
                missing_executor(),
                case.now,
            )
            .ok_or(TestError::Missing("a recorded request"))?;
        assert!(!awaits(case.now), "only recorded");
        assert!(case.book.mark_asked(&case.receiver, &id, case.now));
        assert!(awaits(case.now + MINUTE));
        assert!(!case.book.awaits_right(&case.root, unseen, case.now + MINUTE));

        let closed = case.now + MINUTE;
        assert!(case.book.refuse_request(&id, closed));
        assert!(awaits(closed + Duration::from_secs(4)));
        assert!(!awaits(closed + unseen));
        Ok(())
    }

    /// A question nobody answers keeps its request open for a while, and then
    /// both end. A late approval grants nothing.
    #[test]
    fn a_forgotten_question_ends_with_its_request() -> TestResult {
        let case = Case::new()?;
        let missing = missing_executor();
        let id = case
            .book
            .record(
                &case.receiver,
                "coding",
                None,
                None,
                missing.clone(),
                case.now,
            )
            .ok_or(TestError::Missing("a recorded request"))?;
        let call = parse(json!({"request_id": id, "reason": "because"}))?;
        let rights = call.wanted(Some(&missing)).map_err(TestError::Unexpected)?;
        let checked = CheckedGrant {
            receiver: case.receiver.clone(),
            receiver_role: "coding".to_owned(),
            path: Vec::new(),
            rights,
        };
        let call_id = ToolCallId::new();
        case.book
            .prepare(&case.root, &call_id, call, checked, case.now);

        let end = case.now + PREPARED_FOR;
        assert!(
            case.book
                .open_request(&id, end - Duration::from_secs(1))
                .is_some()
        );
        case.book
            .note_answer(&case.root, &call_id, GrantAnswer::Approved, end);
        assert!(
            case.book
                .take_prepared(&case.root, &call_id, end)
                .is_none()
        );
        let states: Vec<RightRequestState> = case
            .book
            .view(&case.receiver, end)
            .requests
            .iter()
            .map(|request| request.state)
            .collect();
        assert_eq!(states, [RightRequestState::Expired]);
        Ok(())
    }

    #[test]
    fn a_sandbox_is_widened_by_exactly_the_granted_items() -> TestResult {
        let root = sandbox(
            &[
                Permission::ReadWorkspace,
                Permission::WriteWorkspace,
                Permission::ExecuteProcess,
                Permission::NetworkAccess,
            ],
            &["docs.example.org", "other.example.org"],
        )?;
        let parent = sandbox(&[Permission::ReadWorkspace], &[])?;
        let permissions = BTreeSet::from([Permission::ExecuteProcess]);
        let widened = widened_sandbox(&root, &parent, &permissions, &set(&["docs.example.org"]))
            .ok_or(TestError::Missing("a widened sandbox"))?;
        assert_eq!(
            widened.permissions(),
            &PermissionSet::from_policy([Permission::ReadWorkspace, Permission::ExecuteProcess])
        );
        assert!(widened.network_scope().allows("docs.example.org"));
        assert!(!widened.network_scope().allows("other.example.org"));

        assert!(
            widened_sandbox(&root, &parent, &permissions, &set(&["evil.example.net"])).is_none(),
            "the root does not reach this host"
        );
        assert!(
            widened_sandbox(&parent, &parent, &permissions, &BTreeSet::new()).is_none(),
            "the root does not hold this permission"
        );
        Ok(())
    }
    #[test]
    fn cannot_delegate_the_ability_to_grant() {
        let valid = serde_json::json!({"request_id":"request", "reason":"one worker"});
        assert!(GrantCall::parse(&valid).is_ok());
        for mode in ["issue_derived", "distribute_derived", "appoint_supervisor", "unknown"] {
            let mut args = valid.clone();
            args["distribution"] = serde_json::json!(mode);
            assert!(GrantCall::parse(&args).is_err());
        }
        for key in ["distribution", "uses", "minutes", "run"] {
            let mut args = valid.clone();
            args[key] = serde_json::Value::Null;
            assert!(GrantCall::parse(&args).is_err());
        }
        for tool in ["*", "agent.grant", "agent.revoke_grant", "agent.issue_derived"] {
            let mut args = valid.clone();
            args["tools"] = serde_json::json!([tool]);
            assert!(GrantCall::parse(&args).is_err());
        }
    }

}
