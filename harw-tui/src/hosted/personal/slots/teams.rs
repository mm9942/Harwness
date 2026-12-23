//! Teams that work with the assistant. A draft is plain data that travels
//! inside the offered commands. It carries no right, and only the driver turns
//! it into a change that the host previews first.

use std::{
    num::{NonZeroU32, NonZeroU64},
    time::Instant,
};

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_for};
use harw_config::UiLanguage;
use harw_protocol::uia::{
    ASSISTANT_BRIEF_BYTES, ASSISTANT_CONTRIBUTION_ARTIFACTS, ASSISTANT_CONTRIBUTION_CRITERIA,
    ASSISTANT_CONTRIBUTION_DEPENDENCIES, ASSISTANT_GROUP_MEMBERS, ASSISTANT_REQUESTS_MAX,
    ASSISTANT_TASK_RECIPIENTS, AssistantBlockedReason, AssistantCheckOutcome,
    AssistantContribution, AssistantContributionKind, AssistantContributionSpec,
    AssistantContributionState, AssistantCooperationAction, AssistantCooperationGrant,
    AssistantGroup, AssistantGroupBudget, AssistantGroupContent, AssistantGroupGoal,
    AssistantGroupMember, AssistantGroupRole, AssistantInstanceId, AssistantRequestMode,
    AssistantTask, AssistantTaskRecipient, AssistantWishState, AssistantWorkGrant,
};
use harw_types::{ContentDigest, WorkId};
use jiff::Timestamp;
use zeroize::Zeroizing;

const HOUR: u32 = 3_600;
const DAY: u32 = 24 * HOUR;
/// Offered durations of a team, counted from the check of the host.
const TEAM_SPANS: [u32; 5] = [DAY, 7 * DAY, 30 * DAY, 90 * DAY, 365 * DAY];
const REQUEST_SPANS: [u32; 5] = [HOUR, 6 * HOUR, DAY, 7 * DAY, 30 * DAY];
const CRITERION_BYTES: usize = 256;
const WORK_BYTES: usize = 192;
const DIGEST_CHARS: usize = 64;
/// How many assistants one task has.
const TASK_RECIPIENTS: std::ops::RangeInclusive<usize> = 2..=ASSISTANT_TASK_RECIPIENTS;
/// How many requests a permission for several of them has.
const STANDING_REQUESTS: std::ops::RangeInclusive<u32> = 2..=ASSISTANT_REQUESTS_MAX;
/// Most tokens that the protocol allows for one request of an assistant.
const REQUEST_TOKENS: u64 = 1_000_000;
/// Longest working time that the protocol allows for one new grant.
const WORK_SECS: u64 = 3_600;
/// How many results one new grant can share. Its text is the first content.
pub const GRANT_RESULTS: usize = ASSISTANT_CONTRIBUTION_ARTIFACTS - 1;

/// Typed inputs of this function. The driver checks each one against its
/// live selection.
#[derive(Clone)]
pub enum Action {
    /// First page of the current teams.
    Open,
    /// One host read, one preview or exactly one reviewed change.
    Call {
        action: Box<AssistantCooperationAction>,
        /// Comes from the page before. Only a first page needs none.
        review: Option<String>,
        /// The shown entry that a preview or change refers to.
        about: Option<String>,
        /// End of the preview on this device.
        until: Option<Instant>,
    },
    /// One team of the page before with everything that can be done with it.
    Show {
        team: Box<AssistantGroup>,
        writable: bool,
        /// Time of that page, on the clock of the host.
        checked: Timestamp,
        review: String,
    },
    /// One step of a local draft. With `check` the driver asks the host for a
    /// preview. No step of a draft ever changes anything on the host.
    Form {
        form: Box<Form>,
        review: String,
        check: bool,
    },
}

/// Plain draft values without any authority.
#[derive(Clone)]
pub enum Form {
    Group(GroupForm),
    Coordinator(CoordinatorForm),
    Request(RequestForm),
    Task(TaskForm),
    Ask(AskForm),
    Grant(GrantForm),
}

#[derive(Clone)]
pub struct GroupForm {
    /// Exact revision of a stored team. None for a new one.
    pub expected: Option<u64>,
    /// Empty if the driver shall derive an ID for a new team.
    pub id: String,
    pub name: String,
    pub members: Vec<AssistantGroupMember>,
    pub coordinator: Option<AssistantInstanceId>,
    pub goal: AssistantGroupGoal,
    /// The other kind of goal keeps its entries here.
    spare: AssistantGroupGoal,
    pub tokens: Option<NonZeroU64>,
    pub wall_secs: Option<NonZeroU32>,
    /// None keeps the stored deadline.
    pub lifetime: Option<u32>,
    stored: Option<Timestamp>,
    /// Time of the page that opened this draft, on the clock of the host.
    checked: Timestamp,
    /// The list of further members is open.
    pub adding: bool,
}

/// Choice of another coordinator among the members of a stored team.
#[derive(Clone)]
pub struct CoordinatorForm {
    pub id: String,
    pub expected: u64,
    pub name: String,
    pub members: Vec<AssistantInstanceId>,
    pub current: AssistantInstanceId,
}

#[derive(Clone)]
pub struct RequestForm {
    pub group: String,
    pub grant: String,
    pub grant_revision: NonZeroU64,
    pub issuer: AssistantInstanceId,
    pub recipient: AssistantInstanceId,
    pub kind: AssistantContributionKind,
    pub brief: String,
    pub criteria: Vec<String>,
    pub dependencies: Vec<WorkId>,
    /// The approved content of the grant. The owner types it only if the host
    /// does not list it.
    pub artifacts: Vec<ContentDigest>,
    /// The grant names its content, so the list cannot be changed.
    pub listed: bool,
    pub tokens: Option<NonZeroU64>,
    pub wall_secs: Option<NonZeroU32>,
    /// Limits of the grant. None if it states none.
    pub token_limit: Option<u64>,
    pub wall_limit: Option<u64>,
    /// None is as long as the grant.
    pub lifetime: Option<u32>,
    grant_end: Timestamp,
    checked: Timestamp,
}

/// One task for several assistants. Every one of them has its own grant with
/// the same kind and content.
#[derive(Clone)]
pub struct TaskForm {
    pub group: String,
    pub kind: AssistantContributionKind,
    pub brief: String,
    pub criteria: Vec<String>,
    pub dependencies: Vec<WorkId>,
    /// Exactly the content that each of the grants approves.
    pub artifacts: Vec<ContentDigest>,
    /// Every assistant that can be chosen, at most one page of grants.
    pub parts: Vec<TaskPart>,
    /// None is as long as each grant.
    pub lifetime: Option<u32>,
    checked: Timestamp,
}

#[derive(Clone)]
pub struct TaskPart {
    pub grant: String,
    pub grant_revision: NonZeroU64,
    pub recipient: AssistantInstanceId,
    pub chosen: bool,
    pub tokens: Option<NonZeroU64>,
    pub wall_secs: Option<NonZeroU32>,
    /// Limits of the grant. None if it states none.
    pub token_limit: Option<u64>,
    pub wall_limit: Option<u64>,
    grant_end: Timestamp,
}

/// The owner's permission for this assistant to ask another one by itself.
#[derive(Clone)]
pub struct AskForm {
    pub group: String,
    /// The other members of the team, never empty.
    pub others: Vec<AssistantInstanceId>,
    at: usize,
    pub purpose: AssistantContributionKind,
    pub mode: AssistantRequestMode,
    /// Each request only becomes a proposal. Never for one single request.
    pub ask_first: bool,
    /// Only for a standing permission.
    pub count: Option<NonZeroU32>,
    /// Limit of each request.
    pub tokens: Option<NonZeroU64>,
    /// None stands until it is withdrawn.
    pub lifetime: Option<u32>,
    checked: Timestamp,
}

/// A new grant for one piece of work. It is used once and starts nothing.
#[derive(Clone)]
pub struct GrantForm {
    group: String,
    /// The other members of the team, never empty.
    others: Vec<AssistantInstanceId>,
    at: usize,
    pub kind: AssistantContributionKind,
    pub brief: String,
    /// The goal of the team is a plan, so the work can belong to a step.
    pub planned: bool,
    /// Empty for work without a step.
    pub step: String,
    /// Finished results of the team that the recipient may read too.
    pub results: Vec<GrantResult>,
    pub tokens: Option<NonZeroU64>,
    pub wall_secs: Option<NonZeroU32>,
    /// None is as long as the team.
    pub lifetime: Option<u32>,
    team_end: Timestamp,
    checked: Timestamp,
    /// The list of further results is open at this row.
    pub picking: Option<u16>,
}

/// One chosen result of a finished contribution.
#[derive(Clone)]
pub struct GrantResult {
    pub id: String,
    /// The assistant that did the work.
    pub author: AssistantInstanceId,
    pub kind: AssistantContributionKind,
    /// None if the time was not recorded.
    pub updated_at: Option<Timestamp>,
}

/// Why neither a permission to ask nor a grant can be drafted for a team.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AskRefusal {
    Archived,
    /// The deadline of the team has passed.
    Late,
    NotMember,
    /// The team has no other member.
    Alone,
}

/// The end of a permission to ask.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AskEnd {
    Withdrawn,
    At(Timestamp),
}

/// Whole seconds after the check of the host. The local clock never counts.
fn end(checked: Timestamp, lifetime: u32) -> Option<Timestamp> {
    Timestamp::from_second(checked.as_second().checked_add(i64::from(lifetime))?).ok()
}

/// The next offered value. A value outside of them moves to the first.
fn next<T: Copy + PartialEq>(value: T, offered: &[T]) -> T {
    offered
        .iter()
        .position(|item| *item == value)
        .and_then(|at| offered.get(at + 1))
        .or_else(|| offered.first())
        .copied()
        .unwrap_or(value)
}

/// The place after this one, and the first after the last.
const fn following(at: usize, count: usize) -> usize {
    if at + 1 < count { at + 1 } else { 0 }
}

/// The other members of a team that still takes something new from this
/// assistant.
fn partners(
    row: &AssistantGroup,
    own: &AssistantInstanceId,
    checked: Timestamp,
) -> Result<Vec<AssistantInstanceId>, AskRefusal> {
    let content = &row.content;
    if row.archived {
        return Err(AskRefusal::Archived);
    }
    if content.deadline <= checked {
        return Err(AskRefusal::Late);
    }
    if !content.members.iter().any(|member| member.instance == *own) {
        return Err(AskRefusal::NotMember);
    }
    let others: Vec<_> = content
        .members
        .iter()
        .filter(|member| member.instance != *own)
        .map(|member| member.instance.clone())
        .collect();
    if others.is_empty() {
        return Err(AskRefusal::Alone);
    }
    Ok(others)
}

/// One entry per line. None if one is unreadable, too long or repeated, or if
/// there are too many.
fn lines<T: PartialEq>(
    draft: &str,
    most: usize,
    bytes: usize,
    read: impl Fn(&str) -> Option<T>,
) -> Option<Vec<T>> {
    let mut rows = Vec::new();
    for line in draft.lines().map(str::trim).filter(|line| !line.is_empty()) {
        if rows.len() == most || line.len() > bytes || line.contains('\t') {
            return None;
        }
        let row = read(line)?;
        if rows.contains(&row) {
            return None;
        }
        rows.push(row);
    }
    Some(rows)
}

fn joined<T: ToString>(rows: &[T]) -> String {
    let rows: Vec<_> = rows.iter().map(ToString::to_string).collect();
    rows.join("\n")
}

/// Team and project names as the host stores them.
fn name_valid(value: &str) -> bool {
    (1..=96).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

impl GroupForm {
    /// The selected assistant starts as the only member and coordinator.
    #[must_use]
    pub fn new(own: AssistantInstanceId, checked: Timestamp) -> Self {
        Self {
            expected: None,
            id: String::new(),
            name: String::new(),
            members: vec![AssistantGroupMember {
                instance: own.clone(),
                role: AssistantGroupRole::Contributor,
            }],
            coordinator: Some(own),
            goal: AssistantGroupGoal::Text {
                text: String::new(),
            },
            spare: empty_plan(),
            tokens: None,
            wall_secs: None,
            lifetime: Some(30 * DAY),
            stored: None,
            checked,
            adding: false,
        }
    }

    #[must_use]
    pub fn edit(row: &AssistantGroup, checked: Timestamp) -> Self {
        let content = &row.content;
        Self {
            expected: Some(row.revision.get()),
            id: row.id.clone(),
            name: content.name.clone(),
            members: content.members.clone(),
            coordinator: Some(content.coordinator.clone()),
            goal: content.goal.clone(),
            spare: match content.goal {
                AssistantGroupGoal::Text { .. } => empty_plan(),
                AssistantGroupGoal::Plan { .. } => AssistantGroupGoal::Text {
                    text: String::new(),
                },
            },
            tokens: Some(content.budget.max_tokens),
            wall_secs: Some(content.budget.wall_secs),
            lifetime: None,
            stored: Some(content.deadline),
            checked,
            adding: false,
        }
    }

    /// The host moves the coordination of a stored team only in a separate
    /// change, so its coordinator has to stay a member.
    #[must_use]
    pub fn may_remove(&self, at: usize) -> bool {
        self.members.len() > 1
            && self.members.get(at).is_some_and(|member| {
                self.expected.is_none() || self.coordinator.as_ref() != Some(&member.instance)
            })
    }

    #[must_use]
    pub fn may_add(&self) -> bool {
        self.members.len() < ASSISTANT_GROUP_MEMBERS
    }

    #[must_use]
    pub fn add(mut self, instance: AssistantInstanceId) -> Self {
        self.adding = false;
        if self.may_add()
            && !self
                .members
                .iter()
                .any(|member| member.instance == instance)
        {
            self.members.push(AssistantGroupMember {
                instance,
                role: AssistantGroupRole::Contributor,
            });
        }
        self
    }

    #[must_use]
    pub fn remove(mut self, at: usize) -> Self {
        if self.may_remove(at) {
            let member = self.members.remove(at);
            if self.coordinator.as_ref() == Some(&member.instance) {
                self.coordinator = self.members.first().map(|member| member.instance.clone());
            }
        }
        self
    }

    #[must_use]
    pub fn turn_role(mut self, at: usize) -> Self {
        if let Some(member) = self.members.get_mut(at) {
            member.role = match member.role {
                AssistantGroupRole::Contributor => AssistantGroupRole::Reviewer,
                AssistantGroupRole::Reviewer => AssistantGroupRole::Contributor,
            };
        }
        self
    }

    /// Only for a new team.
    #[must_use]
    pub fn turn_coordinator(mut self) -> Self {
        if self.expected.is_none() {
            let at = self
                .members
                .iter()
                .position(|member| Some(&member.instance) == self.coordinator.as_ref())
                .map_or(0, |at| at + 1);
            self.coordinator = self
                .members
                .get(at)
                .or_else(|| self.members.first())
                .map(|member| member.instance.clone());
        }
        self
    }

    #[must_use]
    pub fn turn_goal(mut self) -> Self {
        std::mem::swap(&mut self.goal, &mut self.spare);
        self
    }

    #[must_use]
    pub fn turn_deadline(mut self) -> Self {
        let mut offered: Vec<_> = TEAM_SPANS.map(Some).to_vec();
        if self.stored.is_some() {
            offered.insert(0, None);
        }
        self.lifetime = next(self.lifetime, &offered);
        self
    }

    #[must_use]
    pub fn deadline(&self) -> Option<Timestamp> {
        match self.lifetime {
            Some(lifetime) => end(self.checked, lifetime),
            None => self.stored,
        }
    }

    /// None while a required value is missing. The driver validates the rest.
    #[must_use]
    pub fn content(&self) -> Option<AssistantGroupContent> {
        Some(AssistantGroupContent {
            name: self.name.clone(),
            members: self.members.clone(),
            coordinator: self.coordinator.clone()?,
            goal: self.goal.clone(),
            budget: AssistantGroupBudget {
                max_tokens: self.tokens?,
                wall_secs: self.wall_secs?,
            },
            deadline: self.deadline()?,
        })
    }
}

fn empty_plan() -> AssistantGroupGoal {
    AssistantGroupGoal::Plan {
        project: String::new(),
        plan: String::new(),
        revision: 0,
    }
}

fn approved(row: &AssistantCooperationGrant) -> Vec<ContentDigest> {
    row.artifacts.iter().map(|item| item.digest).collect()
}

fn whole_wall(row: &AssistantCooperationGrant) -> Option<NonZeroU32> {
    let secs = row.wall_secs?;
    u32::try_from(secs).ok().and_then(NonZeroU32::new)
}

/// A typed limit that stays within the one of the grant.
fn tokens_within(line: &str, limit: Option<u64>) -> Option<NonZeroU64> {
    let tokens: NonZeroU64 = line.parse().ok()?;
    limit
        .is_none_or(|limit| tokens.get() <= limit)
        .then_some(tokens)
}

fn wall_within(line: &str, limit: Option<u64>) -> Option<NonZeroU32> {
    let secs: NonZeroU32 = line.parse().ok()?;
    limit
        .is_none_or(|limit| u64::from(secs.get()) <= limit)
        .then_some(secs)
}

impl RequestForm {
    /// None if the grant belongs to no existing team.
    #[must_use]
    pub fn new(row: &AssistantCooperationGrant, checked: Timestamp) -> Option<Self> {
        Some(Self {
            group: row.group.clone()?,
            grant: row.id.clone(),
            grant_revision: row.revision,
            issuer: row.issuer.clone(),
            recipient: row.recipient.clone(),
            kind: row.kind,
            brief: String::new(),
            criteria: Vec::new(),
            dependencies: Vec::new(),
            artifacts: approved(row),
            listed: !row.artifacts.is_empty(),
            tokens: row.max_tokens.and_then(NonZeroU64::new),
            wall_secs: whole_wall(row),
            token_limit: row.max_tokens,
            wall_limit: row.wall_secs,
            lifetime: Some(DAY),
            grant_end: row.expires_at,
            checked,
        })
    }

    #[must_use]
    pub fn turn_deadline(mut self) -> Self {
        let mut offered: Vec<_> = REQUEST_SPANS.map(Some).to_vec();
        offered.push(None);
        self.lifetime = next(self.lifetime, &offered);
        self
    }

    /// Never later than the end of the grant.
    #[must_use]
    pub fn deadline(&self) -> Option<Timestamp> {
        match self.lifetime {
            Some(lifetime) => Some(end(self.checked, lifetime)?.min(self.grant_end)),
            None => Some(self.grant_end),
        }
    }

    /// None while a required value is missing or above the limits of the
    /// grant. The driver validates the rest.
    #[must_use]
    pub fn spec(&self) -> Option<AssistantContributionSpec> {
        let max_tokens = self
            .tokens
            .filter(|tokens| self.token_limit.is_none_or(|limit| tokens.get() <= limit))?;
        let wall_secs = self.wall_secs.filter(|secs| {
            self.wall_limit
                .is_none_or(|limit| u64::from(secs.get()) <= limit)
        })?;
        Some(AssistantContributionSpec {
            brief: self.brief.clone(),
            criteria: self.criteria.clone(),
            dependencies: self.dependencies.clone(),
            artifacts: self.artifacts.clone(),
            max_tokens,
            wall_secs,
            deadline: self.deadline()?,
        })
    }
}

impl TaskForm {
    /// One draft for every kind and content that two or more assistants of
    /// these grants can work on.
    #[must_use]
    pub fn offers(grants: &[&AssistantCooperationGrant], checked: Timestamp) -> Vec<Self> {
        let mut open = grants.to_vec();
        let mut found = Vec::new();
        while let Some(first) = open.first().copied() {
            found.extend(Self::new(&open, checked));
            // A grant without a team fits no other one, not even itself.
            open.remove(0);
            open.retain(|row| !same_terms(first, row));
        }
        found
    }

    /// All assistants that the first grant and the others could give the same
    /// task to. None if there are fewer than two of them, or if the host does
    /// not list the approved content.
    #[must_use]
    pub fn new(grants: &[&AssistantCooperationGrant], checked: Timestamp) -> Option<Self> {
        let first = *grants.first()?;
        let rows: Vec<_> = grants
            .iter()
            .filter(|row| same_terms(first, row))
            .take(ASSISTANT_TASK_RECIPIENTS)
            .collect();
        if first.artifacts.is_empty() || !rows.iter().any(|row| row.recipient != first.recipient) {
            return None;
        }
        Some(Self {
            group: first.group.clone()?,
            kind: first.kind,
            brief: String::new(),
            criteria: Vec::new(),
            dependencies: Vec::new(),
            artifacts: approved(first),
            parts: rows
                .into_iter()
                .map(|row| TaskPart {
                    grant: row.id.clone(),
                    grant_revision: row.revision,
                    recipient: row.recipient.clone(),
                    chosen: false,
                    tokens: row.max_tokens.and_then(NonZeroU64::new),
                    wall_secs: whole_wall(row),
                    token_limit: row.max_tokens,
                    wall_limit: row.wall_secs,
                    grant_end: row.expires_at,
                })
                .collect(),
            lifetime: Some(DAY),
            checked,
        })
    }

    /// Take an assistant in or out. It has only one part in a task, so another
    /// grant for it is given up.
    #[must_use]
    pub fn turn(mut self, at: usize) -> Self {
        if let Some((recipient, chosen)) = self
            .parts
            .get(at)
            .map(|part| (part.recipient.clone(), !part.chosen))
        {
            for (index, part) in self.parts.iter_mut().enumerate() {
                if index == at {
                    part.chosen = chosen;
                } else if part.recipient == recipient {
                    part.chosen = false;
                }
            }
        }
        self
    }

    #[must_use]
    pub fn turn_deadline(mut self) -> Self {
        let mut offered: Vec<_> = REQUEST_SPANS.map(Some).to_vec();
        offered.push(None);
        self.lifetime = next(self.lifetime, &offered);
        self
    }

    /// Never later than the end of the grant for this assistant.
    #[must_use]
    pub fn deadline(&self, part: &TaskPart) -> Option<Timestamp> {
        match self.lifetime {
            Some(lifetime) => Some(end(self.checked, lifetime)?.min(part.grant_end)),
            None => Some(part.grant_end),
        }
    }

    pub fn chosen(&self) -> impl Iterator<Item = &TaskPart> {
        self.parts.iter().filter(|part| part.chosen)
    }

    /// Tokens and seconds of all chosen assistants. None if a value is missing
    /// or the sum is too large.
    #[must_use]
    pub fn total(&self) -> Option<(u64, u64)> {
        self.chosen().try_fold((0_u64, 0_u64), |sum, part| {
            Some((
                sum.0.checked_add(part.tokens?.get())?,
                sum.1.checked_add(u64::from(part.wall_secs?.get()))?,
            ))
        })
    }

    /// None while a value is missing or fewer than two assistants are chosen.
    /// The driver validates the rest.
    #[must_use]
    pub fn task(&self) -> Option<(Vec<AssistantTaskRecipient>, AssistantTask)> {
        let recipients = self
            .chosen()
            .map(|part| {
                Some(AssistantTaskRecipient {
                    grant: part.grant.clone(),
                    grant_revision: part.grant_revision,
                    recipient: part.recipient.clone(),
                    max_tokens: part.tokens?,
                    wall_secs: part.wall_secs?,
                    deadline: self.deadline(part)?,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        TASK_RECIPIENTS.contains(&recipients.len()).then(|| {
            let task = AssistantTask {
                brief: self.brief.clone(),
                criteria: self.criteria.clone(),
                dependencies: self.dependencies.clone(),
                artifacts: self.artifacts.clone(),
            };
            (recipients, task)
        })
    }
}

impl AskForm {
    /// `own` is always the assistant that may ask.
    pub fn new(
        row: &AssistantGroup,
        own: &AssistantInstanceId,
        checked: Timestamp,
    ) -> Result<Self, AskRefusal> {
        Ok(Self {
            group: row.id.clone(),
            others: partners(row, own, checked)?,
            at: 0,
            purpose: AssistantContributionKind::Analysis,
            mode: AssistantRequestMode::Standing,
            ask_first: false,
            count: None,
            tokens: None,
            lifetime: None,
            checked,
        })
    }

    #[must_use]
    pub fn recipient(&self) -> Option<&AssistantInstanceId> {
        self.others.get(self.at)
    }

    #[must_use]
    pub fn turn_recipient(mut self) -> Self {
        self.at = following(self.at, self.others.len());
        self
    }

    /// Comparing a file is no work that an assistant can ask for.
    #[must_use]
    pub fn turn_purpose(mut self) -> Self {
        use AssistantContributionKind as Kind;
        self.purpose = next(self.purpose, &[Kind::Analysis, Kind::Review]);
        self
    }

    /// Several requests, one single request, then each one only as a proposal.
    #[must_use]
    pub fn turn_mode(mut self) -> Self {
        use AssistantRequestMode as Mode;
        (self.mode, self.ask_first) = match (self.mode, self.ask_first) {
            (Mode::Standing, false) => (Mode::OneTask, false),
            (Mode::OneTask, _) => (Mode::Standing, true),
            (Mode::Standing, true) => (Mode::Standing, false),
        };
        self
    }

    #[must_use]
    pub fn turn_end(mut self) -> Self {
        let mut offered = vec![None];
        offered.extend(TEAM_SPANS.map(Some));
        self.lifetime = next(self.lifetime, &offered);
        self
    }

    /// None while the number of a standing permission is missing.
    #[must_use]
    pub fn requests(&self) -> Option<NonZeroU32> {
        match self.mode {
            AssistantRequestMode::OneTask => Some(NonZeroU32::MIN),
            AssistantRequestMode::Standing => self.count,
        }
    }

    /// None if the chosen end cannot be stated. That is never the same as a
    /// permission without an end.
    #[must_use]
    pub fn end(&self) -> Option<AskEnd> {
        match self.lifetime {
            None => Some(AskEnd::Withdrawn),
            Some(lifetime) => end(self.checked, lifetime).map(AskEnd::At),
        }
    }

    /// Time of the page that opened this draft, on the clock of the host.
    #[must_use]
    pub const fn checked(&self) -> Timestamp {
        self.checked
    }
}

impl GrantForm {
    /// `own` is always the assistant that gives the work.
    pub fn new(
        row: &AssistantGroup,
        own: &AssistantInstanceId,
        checked: Timestamp,
    ) -> Result<Self, AskRefusal> {
        Ok(Self {
            group: row.id.clone(),
            others: partners(row, own, checked)?,
            at: 0,
            kind: AssistantContributionKind::Analysis,
            brief: String::new(),
            planned: matches!(row.content.goal, AssistantGroupGoal::Plan { .. }),
            step: String::new(),
            results: Vec::new(),
            tokens: None,
            wall_secs: None,
            lifetime: Some(DAY),
            team_end: row.content.deadline,
            checked,
            picking: None,
        })
    }

    #[must_use]
    pub fn group(&self) -> &str {
        &self.group
    }

    /// Time of the page that opened this draft, on the clock of the host.
    #[must_use]
    pub const fn checked(&self) -> Timestamp {
        self.checked
    }

    #[must_use]
    pub fn recipient(&self) -> Option<&AssistantInstanceId> {
        self.others.get(self.at)
    }

    /// Whether there is another assistant to choose.
    #[must_use]
    pub fn may_turn(&self) -> bool {
        self.others.len() > 1
    }

    #[must_use]
    pub fn turn_recipient(mut self) -> Self {
        self.at = following(self.at, self.others.len());
        self
    }

    /// Comparing a file needs no text and no model, so it is no choice here.
    #[must_use]
    pub fn turn_kind(mut self) -> Self {
        use AssistantContributionKind as Kind;
        self.kind = next(self.kind, &[Kind::Analysis, Kind::Review]);
        self
    }

    #[must_use]
    pub fn turn_end(mut self) -> Self {
        let mut offered: Vec<_> = REQUEST_SPANS.map(Some).to_vec();
        offered.push(None);
        self.lifetime = next(self.lifetime, &offered);
        self
    }

    /// Never later than the deadline of the team. None if no time is left.
    #[must_use]
    pub fn end(&self) -> Option<Timestamp> {
        let limit = match self.lifetime {
            Some(lifetime) => end(self.checked, lifetime)?.min(self.team_end),
            None => self.team_end,
        };
        (limit > self.checked).then_some(limit)
    }

    /// Whether this grant could share the result of a listed contribution. The
    /// recipient of a contribution is the author of its result.
    #[must_use]
    pub fn accepts(&self, row: &AssistantContribution) -> bool {
        use AssistantContributionKind as Kind;
        self.results.len() < GRANT_RESULTS
            && row.group.as_ref() == Some(&self.group)
            && row.state == AssistantContributionState::Completed
            && row.result.is_some()
            && row.kind != Kind::VerifyArtifact
            && !self.results.iter().any(|result| result.id == row.id)
            && (self.kind != Kind::Review || self.recipient() != Some(&row.recipient))
    }

    /// Back in the draft, with this result if it fits.
    #[must_use]
    pub fn share(mut self, row: &AssistantContribution) -> Self {
        if self.accepts(row) {
            self.results.push(GrantResult {
                id: row.id.clone(),
                author: row.recipient.clone(),
                kind: row.kind,
                updated_at: row.updated_at,
            });
        }
        self.picking = None;
        self
    }

    #[must_use]
    pub fn leave_out(mut self, at: usize) -> Self {
        if at < self.results.len() {
            self.results.remove(at);
        }
        self
    }

    /// Nobody checks an own result. The draft keeps it and stays incomplete.
    #[must_use]
    pub fn own_result(&self) -> bool {
        self.kind == AssistantContributionKind::Review
            && self
                .results
                .iter()
                .any(|result| Some(&result.author) == self.recipient())
    }

    /// None while a value is missing or does not fit. The driver validates the
    /// rest.
    #[must_use]
    pub fn terms(&self, request_id: String) -> Option<AssistantWorkGrant> {
        let fits = !self.brief.trim().is_empty()
            && self.brief.len() <= ASSISTANT_BRIEF_BYTES
            && (self.planned || self.step.is_empty())
            && !self.own_result();
        if !fits {
            return None;
        }
        Some(AssistantWorkGrant {
            request_id,
            group: self.group.clone(),
            recipient: self.recipient()?.clone(),
            kind: self.kind,
            brief: self.brief.clone(),
            step: (!self.step.is_empty()).then(|| self.step.clone()),
            results: self
                .results
                .iter()
                .map(|result| result.id.clone())
                .collect(),
            max_tokens: self.tokens?,
            wall_secs: self.wall_secs?,
            expires_at: self.end()?,
        })
    }
}

/// Whether two grants allow the same task: one team, one issuer, one kind and
/// exactly the same content.
fn same_terms(a: &AssistantCooperationGrant, b: &AssistantCooperationGrant) -> bool {
    a.group.is_some()
        && a.group == b.group
        && a.issuer == b.issuer
        && a.kind == b.kind
        && a.artifacts.len() == b.artifacts.len()
        && a.artifacts
            .iter()
            .all(|item| b.artifacts.iter().any(|other| other.digest == item.digest))
}

/// One typed value of a draft.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Field {
    Id,
    Name,
    Goal,
    /// Project, plan and revision on three lines.
    Plan,
    Tokens,
    Time,
    Brief,
    Criteria,
    Dependencies,
    Artifacts,
    /// Limits of one assistant of a task, by its place in the draft.
    TokensOf(u8),
    TimeOf(u8),
    /// Number and token limit of the requests of a permission to ask.
    Requests,
    TokensEach,
    /// Text, plan step and limits of a new grant.
    WorkText,
    Step,
    WorkTokens,
    WorkTime,
}

impl Field {
    const fn multiline(self) -> bool {
        matches!(
            self,
            Self::Goal
                | Self::Plan
                | Self::Brief
                | Self::Criteria
                | Self::Dependencies
                | Self::Artifacts
                | Self::WorkText
        )
    }
}

impl Form {
    fn part(&self, field: Field) -> Option<&TaskPart> {
        match (self, field) {
            (Self::Task(form), Field::TokensOf(at) | Field::TimeOf(at)) => {
                form.parts.get(usize::from(at))
            }
            _ => None,
        }
    }

    /// The assistant that this entry belongs to, if it is not for all.
    #[must_use]
    pub fn recipient(&self, field: Field) -> Option<&AssistantInstanceId> {
        self.part(field).map(|part| &part.recipient)
    }

    /// The present entry as it opens in the editor.
    #[must_use]
    pub fn value(&self, field: Field) -> String {
        match (self, field) {
            (Self::Group(form), Field::Id) => form.id.clone(),
            (Self::Group(form), Field::Name) => form.name.clone(),
            (Self::Group(form), Field::Goal | Field::Plan) => match &form.goal {
                AssistantGroupGoal::Text { text } => text.clone(),
                AssistantGroupGoal::Plan {
                    project,
                    plan,
                    revision,
                } if !project.is_empty() => format!("{project}\n{plan}\n{revision}"),
                AssistantGroupGoal::Plan { .. } => String::new(),
            },
            (Self::Group(GroupForm { tokens, .. }), Field::Tokens)
            | (Self::Request(RequestForm { tokens, .. }), Field::Tokens) => {
                tokens.map_or_else(String::new, |tokens| tokens.to_string())
            }
            (Self::Group(GroupForm { wall_secs, .. }), Field::Time)
            | (Self::Request(RequestForm { wall_secs, .. }), Field::Time) => {
                wall_secs.map_or_else(String::new, |secs| secs.to_string())
            }
            (Self::Request(RequestForm { brief, .. }), Field::Brief)
            | (Self::Task(TaskForm { brief, .. }), Field::Brief) => brief.clone(),
            (Self::Request(RequestForm { criteria, .. }), Field::Criteria)
            | (Self::Task(TaskForm { criteria, .. }), Field::Criteria) => criteria.join("\n"),
            (Self::Request(RequestForm { dependencies, .. }), Field::Dependencies)
            | (Self::Task(TaskForm { dependencies, .. }), Field::Dependencies) => {
                joined(dependencies)
            }
            (Self::Request(RequestForm { artifacts, .. }), Field::Artifacts)
            | (Self::Task(TaskForm { artifacts, .. }), Field::Artifacts) => joined(artifacts),
            (Self::Task(_), Field::TokensOf(_)) => self
                .part(field)
                .and_then(|part| part.tokens)
                .map_or_else(String::new, |tokens| tokens.to_string()),
            (Self::Task(_), Field::TimeOf(_)) => self
                .part(field)
                .and_then(|part| part.wall_secs)
                .map_or_else(String::new, |secs| secs.to_string()),
            (Self::Ask(form), Field::Requests) => form
                .count
                .map_or_else(String::new, |count| count.to_string()),
            (Self::Ask(form), Field::TokensEach) => form
                .tokens
                .map_or_else(String::new, |tokens| tokens.to_string()),
            (Self::Grant(form), Field::WorkText) => form.brief.clone(),
            (Self::Grant(form), Field::Step) => form.step.clone(),
            (Self::Grant(form), Field::WorkTokens) => form
                .tokens
                .map_or_else(String::new, |tokens| tokens.to_string()),
            (Self::Grant(form), Field::WorkTime) => form
                .wall_secs
                .map_or_else(String::new, |secs| secs.to_string()),
            _ => String::new(),
        }
    }

    /// The draft with one changed entry. None if the entry does not fit.
    #[must_use]
    pub fn with(&self, field: Field, draft: &str) -> Option<Self> {
        let line = draft.trim();
        if !field.multiline() && line.chars().any(char::is_control) {
            return None;
        }
        let mut form = self.clone();
        match (&mut form, field) {
            (Self::Group(form), Field::Id) => {
                if form.expected.is_some() || !(line.is_empty() || name_valid(line)) {
                    return None;
                }
                line.clone_into(&mut form.id);
            }
            (Self::Group(form), Field::Name) => {
                if line.is_empty() || line.chars().count() > 80 {
                    return None;
                }
                line.clone_into(&mut form.name);
            }
            (Self::Group(form), Field::Goal) => {
                if line.is_empty() || !matches!(form.goal, AssistantGroupGoal::Text { .. }) {
                    return None;
                }
                form.goal = AssistantGroupGoal::Text { text: line.into() };
            }
            (Self::Group(form), Field::Plan) => {
                let mut rows = line.lines().map(str::trim);
                let (project, plan) = (rows.next()?, rows.next()?);
                let revision = rows.next()?.parse().ok()?;
                if rows.next().is_some()
                    || !name_valid(project)
                    || plan.is_empty()
                    || plan.contains('\t')
                    || !matches!(form.goal, AssistantGroupGoal::Plan { .. })
                {
                    return None;
                }
                form.goal = AssistantGroupGoal::Plan {
                    project: project.into(),
                    plan: plan.into(),
                    revision,
                };
            }
            (Self::Group(GroupForm { tokens, .. }), Field::Tokens) => {
                *tokens = Some(line.parse().ok()?);
            }
            (Self::Group(GroupForm { wall_secs, .. }), Field::Time) => {
                *wall_secs = Some(line.parse().ok()?);
            }
            (Self::Request(form), Field::Tokens) => {
                form.tokens = Some(tokens_within(line, form.token_limit)?);
            }
            (Self::Request(form), Field::Time) => {
                form.wall_secs = Some(wall_within(line, form.wall_limit)?);
            }
            (Self::Task(form), Field::TokensOf(at)) => {
                let part = form.parts.get_mut(usize::from(at))?;
                part.tokens = Some(tokens_within(line, part.token_limit)?);
            }
            (Self::Task(form), Field::TimeOf(at)) => {
                let part = form.parts.get_mut(usize::from(at))?;
                part.wall_secs = Some(wall_within(line, part.wall_limit)?);
            }
            (Self::Ask(form), Field::Requests) if form.mode == AssistantRequestMode::Standing => {
                let count: NonZeroU32 = line.parse().ok()?;
                if !STANDING_REQUESTS.contains(&count.get()) {
                    return None;
                }
                form.count = Some(count);
            }
            (Self::Ask(form), Field::TokensEach) => {
                form.tokens = Some(tokens_within(line, Some(REQUEST_TOKENS))?);
            }
            (Self::Grant(form), Field::WorkText) => {
                if line.is_empty() || line.len() > ASSISTANT_BRIEF_BYTES {
                    return None;
                }
                line.clone_into(&mut form.brief);
            }
            (Self::Grant(form), Field::Step) if form.planned => {
                if !(line.is_empty() || name_valid(line)) {
                    return None;
                }
                line.clone_into(&mut form.step);
            }
            (Self::Grant(form), Field::WorkTokens) => {
                form.tokens = Some(tokens_within(line, Some(REQUEST_TOKENS))?);
            }
            (Self::Grant(form), Field::WorkTime) => {
                form.wall_secs = Some(wall_within(line, Some(WORK_SECS))?);
            }
            (Self::Request(RequestForm { brief, .. }), Field::Brief)
            | (Self::Task(TaskForm { brief, .. }), Field::Brief) => {
                if line.is_empty() {
                    return None;
                }
                line.clone_into(brief);
            }
            (Self::Request(RequestForm { criteria, .. }), Field::Criteria)
            | (Self::Task(TaskForm { criteria, .. }), Field::Criteria) => {
                *criteria = lines(
                    draft,
                    ASSISTANT_CONTRIBUTION_CRITERIA,
                    CRITERION_BYTES,
                    |line| Some(line.to_owned()),
                )?;
            }
            (Self::Request(RequestForm { dependencies, .. }), Field::Dependencies)
            | (Self::Task(TaskForm { dependencies, .. }), Field::Dependencies) => {
                *dependencies = lines(
                    draft,
                    ASSISTANT_CONTRIBUTION_DEPENDENCIES,
                    WORK_BYTES,
                    |line| WorkId::try_from_str(line).ok(),
                )?;
            }
            (Self::Request(form), Field::Artifacts) if !form.listed => {
                form.artifacts = lines(
                    draft,
                    ASSISTANT_CONTRIBUTION_ARTIFACTS,
                    DIGEST_CHARS,
                    |line| line.parse().ok(),
                )?;
            }
            _ => return None,
        }
        Some(form)
    }
}

/// Local editor for one entry. It only ever returns to the draft.
#[derive(Clone)]
pub struct Input {
    form: Box<Form>,
    field: Field,
    review: String,
}

impl Input {
    #[must_use]
    pub fn new(form: Form, field: Field, review: String) -> Self {
        Self {
            form: Box::new(form),
            field,
            review,
        }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        if self.field.multiline() {
            tr(
                "uia_teams.input_lines",
                "Enter Keep in the draft · Ctrl+J New line",
            )
        } else {
            tr(
                "uia_teams.input_line",
                "Single line · Enter Keep in the draft",
            )
        }
    }

    pub(in super::super) const fn limit(&self) -> usize {
        match self.field {
            Field::Id | Field::Step => 96,
            Field::Name => 320,
            Field::Goal => 1_024,
            Field::Plan => 96 + WORK_BYTES + 32,
            Field::Tokens
            | Field::Time
            | Field::TokensOf(_)
            | Field::TimeOf(_)
            | Field::Requests
            | Field::TokensEach
            | Field::WorkTokens
            | Field::WorkTime => 24,
            Field::Brief | Field::WorkText => ASSISTANT_BRIEF_BYTES,
            Field::Criteria => ASSISTANT_CONTRIBUTION_CRITERIA * (CRITERION_BYTES + 1),
            Field::Dependencies => ASSISTANT_CONTRIBUTION_DEPENDENCIES * (WORK_BYTES + 1),
            Field::Artifacts => ASSISTANT_CONTRIBUTION_ARTIFACTS * (DIGEST_CHARS + 1),
        }
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        *draft = Zeroizing::new(self.form.value(self.field));
        let name = tr_field(self.field);
        let hint = hint(self.field);
        match self.form.recipient(self.field) {
            Some(recipient) => format!("{name} · {}\n{hint}", recipient.as_str()),
            None => format!("{name}\n{hint}"),
        }
    }

    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let form = self.form.with(self.field, draft)?;
        Some(Command::Domain(Domain::Teams(Action::Form {
            form: Box::new(form),
            review: self.review.clone(),
            check: false,
        })))
    }
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_teams.title", "Teams")
}

/// Name of an entry of a draft.
#[must_use]
pub fn field(language: UiLanguage, field: Field) -> &'static str {
    let (key, english) = field_text(field);
    tr_for(language, key, english)
}

fn tr_field(field: Field) -> &'static str {
    let (key, english) = field_text(field);
    tr(key, english)
}

const fn field_text(field: Field) -> (&'static str, &'static str) {
    match field {
        Field::Id => ("uia_teams.field_id", "Team ID"),
        Field::Name => ("uia_teams.field_name", "Name"),
        Field::Goal => ("uia_teams.field_goal", "Goal"),
        Field::Plan => ("uia_teams.field_plan", "Plan as goal"),
        Field::Tokens | Field::TokensOf(_) | Field::WorkTokens => {
            ("uia_teams.field_tokens", "Token limit")
        }
        Field::Time | Field::TimeOf(_) | Field::WorkTime => {
            ("uia_teams.field_time", "Working time limit in seconds")
        }
        Field::Brief | Field::WorkText => ("uia_teams.field_brief", "Task"),
        Field::Step => ("uia_teams.field_step", "Plan step"),
        Field::Criteria => ("uia_teams.field_criteria", "Criteria"),
        Field::Dependencies => (
            "uia_teams.field_dependencies",
            "Work that must finish first",
        ),
        Field::Artifacts => ("uia_teams.field_artifacts", "Shared content"),
        Field::Requests => ("uia_teams.field_requests", "Number of requests"),
        Field::TokensEach => ("uia_teams.field_each", "Tokens for each request"),
    }
}

fn hint(field: Field) -> &'static str {
    let (key, english) = match field {
        Field::Id => (
            "uia_teams.hint_id",
            "1–96 letters A–Z, digits, dots, - or _. Grants name the team by this ID. An empty entry creates an ID.",
        ),
        Field::Name => ("uia_teams.hint_name", "1–80 characters"),
        Field::Goal => ("uia_teams.hint_goal", "Text of up to 1,024 bytes"),
        Field::Plan => (
            "uia_teams.hint_plan",
            "Three lines: project, plan ID, plan revision",
        ),
        Field::Tokens | Field::TokensOf(_) => ("uia_teams.hint_tokens", "Whole number from 1"),
        Field::Time | Field::TimeOf(_) => (
            "uia_teams.hint_time",
            "Whole seconds from 1. 3600 is one hour.",
        ),
        Field::Brief => (
            "uia_teams.hint_brief",
            "Describe the task. The recipient sees this text, the criteria and the shared content.",
        ),
        Field::Criteria => (
            "uia_teams.hint_criteria",
            "One criterion per line, up to 8, each with up to 256 bytes",
        ),
        Field::Dependencies => (
            "uia_teams.hint_dependencies",
            "One work ID per line, up to 8. Leave empty if nothing has to finish first.",
        ),
        Field::Artifacts => (
            "uia_teams.hint_artifacts",
            "One digest with 64 hex digits per line. List exactly the content that the grant approves. The server does not show the digests here.",
        ),
        Field::Requests => ("uia_teams.hint_requests", "Whole number from 2 to 100"),
        Field::TokensEach | Field::WorkTokens => {
            ("uia_teams.hint_each", "Whole number from 1 to 1000000")
        }
        Field::WorkText => (
            "uia_teams.hint_work_text",
            "Describe the work in up to 4,096 bytes. The recipient sees exactly this text and the results you choose.",
        ),
        Field::Step => (
            "uia_teams.hint_step",
            "Name of one step of the team's plan. Leave empty for work without a step.",
        ),
        Field::WorkTime => ("uia_teams.hint_work_time", "Whole seconds from 1 to 3600"),
    };
    tr(key, english)
}

/// The role describes intended work and gives no right.
#[must_use]
pub fn role(language: UiLanguage, role: AssistantGroupRole) -> &'static str {
    let (key, english) = match role {
        AssistantGroupRole::Contributor => ("uia_teams.role_contributor", "Contributes"),
        AssistantGroupRole::Reviewer => ("uia_teams.role_reviewer", "Reviews"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn kind(language: UiLanguage, kind: AssistantContributionKind) -> &'static str {
    use AssistantContributionKind as Kind;
    let (key, english) = match kind {
        Kind::VerifyArtifact => ("uia_teams.kind_verify", "Compare a file"),
        Kind::Analysis => ("uia_teams.kind_analysis", "Analyze"),
        Kind::Review => ("uia_teams.kind_review", "Check a result"),
    };
    tr_for(language, key, english)
}

/// How often an assistant can ask under one permission.
#[must_use]
pub fn request_mode(language: UiLanguage, mode: AssistantRequestMode) -> &'static str {
    let (key, english) = match mode {
        AssistantRequestMode::Standing => ("uia_teams.mode_standing", "Several requests"),
        AssistantRequestMode::OneTask => ("uia_teams.mode_one", "One single request"),
    };
    tr_for(language, key, english)
}

/// What a permission allows: its mode, or that each request is only proposed.
#[must_use]
pub fn scope(language: UiLanguage, mode: AssistantRequestMode, ask_first: bool) -> &'static str {
    if ask_first {
        tr_for(language, "uia_teams.mode_ask_first", "Ask me each time")
    } else {
        request_mode(language, mode)
    }
}

/// State of work that an assistant proposed. Only an open one can be answered.
#[must_use]
pub fn wish_state(language: UiLanguage, state: AssistantWishState) -> &'static str {
    let (key, english) = match state {
        AssistantWishState::Open => ("uia_teams.wish_open", "Waits for you"),
        AssistantWishState::Accepted => ("uia_teams.wish_accepted", "Accepted"),
        AssistantWishState::Declined => ("uia_teams.wish_declined_state", "Declined"),
        AssistantWishState::Ended => ("uia_teams.wish_ended", "Expired or withdrawn"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn ask_refusal(language: UiLanguage, reason: AskRefusal) -> &'static str {
    let (key, english) = match reason {
        AskRefusal::Archived => (
            "uia_teams.asks_archived",
            "No new permission is possible, because this team is archived.",
        ),
        AskRefusal::Late => (
            "uia_teams.asks_late",
            "No new permission is possible, because the deadline of this team has passed.",
        ),
        AskRefusal::NotMember => (
            "uia_teams.asks_not_member",
            "No new permission is possible, because this assistant is not a member of this team.",
        ),
        AskRefusal::Alone => (
            "uia_teams.asks_alone",
            "No new permission is possible, because this team has no other member.",
        ),
    };
    tr_for(language, key, english)
}

/// An unknown outcome is neither finished nor failed.
#[must_use]
pub fn state(language: UiLanguage, state: AssistantContributionState) -> &'static str {
    use AssistantContributionState as State;
    let (key, english) = match state {
        State::Blocked => ("uia_teams.state_blocked", "Blocked"),
        State::Admitted => ("uia_teams.state_admitted", "Accepted, not started"),
        State::Running => ("uia_teams.state_running", "Running"),
        State::OutcomeUnknown => (
            "uia_teams.state_unknown",
            "Outcome unknown, will not be repeated",
        ),
        State::Completed => ("uia_teams.state_completed", "Completed"),
        State::Failed => ("uia_teams.state_failed", "Failed"),
        State::Cancelled => ("uia_teams.state_cancelled", "Cancelled"),
        State::CancelledBeforeStart => (
            "uia_teams.state_cancelled_early",
            "Cancelled before the start",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn blocked(language: UiLanguage, reason: AssistantBlockedReason) -> &'static str {
    use AssistantBlockedReason as Reason;
    let (key, english) = match reason {
        Reason::DependencyOpen => (
            "uia_teams.blocked_dependency",
            "Other work has to finish first",
        ),
        Reason::GrantMissing => ("uia_teams.blocked_grant_missing", "The grant is missing"),
        Reason::GrantExpired => ("uia_teams.blocked_grant_expired", "The grant has expired"),
        Reason::GrantRevoked => ("uia_teams.blocked_grant_revoked", "The grant was revoked"),
        Reason::BudgetExhausted => ("uia_teams.blocked_budget", "The budget is used up"),
        Reason::DeadlinePassed => ("uia_teams.blocked_deadline", "The deadline has passed"),
        Reason::PlanChanged => ("uia_teams.blocked_plan", "The plan has changed"),
        Reason::MemberUnavailable => ("uia_teams.blocked_member", "An assistant is not available"),
        Reason::WorkPaused => ("uia_teams.blocked_paused", "New work is paused"),
        Reason::AwaitingApproval => ("uia_teams.blocked_approval", "Waiting for an approval"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn outcome(language: UiLanguage, outcome: AssistantCheckOutcome) -> &'static str {
    let (key, english) = match outcome {
        AssistantCheckOutcome::Met => ("uia_teams.check_met", "Met"),
        AssistantCheckOutcome::NotMet => ("uia_teams.check_not_met", "Not met"),
        AssistantCheckOutcome::Unresolved => ("uia_teams.check_unresolved", "Undecided"),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;
    use harw_protocol::uia::AssistantSharedItem;

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    fn grant() -> TestResult<AssistantCooperationGrant> {
        Ok(AssistantCooperationGrant {
            id: "ab".repeat(32),
            revision: NonZeroU64::MIN,
            team: "travel".into(),
            group: Some("travel".into()),
            issuer: AssistantInstanceId::parse("one")?,
            recipient: AssistantInstanceId::parse("two")?,
            kind: AssistantContributionKind::Analysis,
            project: "p".into(),
            plan: "plan".into(),
            plan_revision: 1,
            step: "step".into(),
            max_bytes: None,
            max_tokens: Some(500),
            wall_secs: Some(60),
            artifacts: Vec::new(),
            expires_at: Timestamp::from_second(10_000)?,
            revoked: false,
            can_revoke: true,
        })
    }

    fn request() -> TestResult<Form> {
        let form = RequestForm::new(&grant()?, Timestamp::from_second(100)?);
        Ok(Form::Request(form.ok_or("no team")?))
    }

    fn group() -> TestResult<GroupForm> {
        Ok(GroupForm::new(
            AssistantInstanceId::parse("one")?,
            Timestamp::from_millisecond(100_900)?,
        ))
    }

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_word_of_the_host_is_translated() {
        use AssistantBlockedReason as Reason;
        use AssistantContributionKind as Kind;
        use AssistantContributionState as State;
        let words = |language| {
            let mut words: Vec<&'static str> = Vec::new();
            words.extend(
                [
                    State::Blocked,
                    State::Admitted,
                    State::Running,
                    State::OutcomeUnknown,
                    State::Completed,
                    State::Failed,
                    State::Cancelled,
                    State::CancelledBeforeStart,
                ]
                .map(|item| state(language, item)),
            );
            words.extend(
                [
                    Reason::DependencyOpen,
                    Reason::GrantMissing,
                    Reason::GrantExpired,
                    Reason::GrantRevoked,
                    Reason::BudgetExhausted,
                    Reason::DeadlinePassed,
                    Reason::PlanChanged,
                    Reason::MemberUnavailable,
                    Reason::WorkPaused,
                    Reason::AwaitingApproval,
                ]
                .map(|item| blocked(language, item)),
            );
            words.extend(
                [Kind::VerifyArtifact, Kind::Analysis, Kind::Review]
                    .map(|item| kind(language, item)),
            );
            words.extend(
                [
                    AssistantGroupRole::Contributor,
                    AssistantGroupRole::Reviewer,
                ]
                .map(|item| role(language, item)),
            );
            words.extend(
                [
                    AssistantCheckOutcome::Met,
                    AssistantCheckOutcome::NotMet,
                    AssistantCheckOutcome::Unresolved,
                ]
                .map(|item| outcome(language, item)),
            );
            words.extend(
                [
                    AssistantRequestMode::Standing,
                    AssistantRequestMode::OneTask,
                ]
                .map(|item| request_mode(language, item)),
            );
            words.push(scope(language, AssistantRequestMode::Standing, true));
            words.extend(
                [
                    AssistantWishState::Open,
                    AssistantWishState::Accepted,
                    AssistantWishState::Declined,
                    AssistantWishState::Ended,
                ]
                .map(|item| wish_state(language, item)),
            );
            words.extend(
                [
                    AskRefusal::Archived,
                    AskRefusal::Late,
                    AskRefusal::NotMember,
                    AskRefusal::Alone,
                ]
                .map(|item| ask_refusal(language, item)),
            );
            words
        };
        let english = words(UiLanguage::English);
        for (index, word) in english.iter().enumerate() {
            assert!(!english[..index].contains(word), "{word}");
        }
        for language in [UiLanguage::German, UiLanguage::Japanese] {
            for (known, translated) in english.iter().zip(words(language)) {
                assert_ne!(*known, translated);
            }
        }
    }

    #[test]
    fn lists_refuse_too_many_repeated_and_unreadable_lines() -> TestResult {
        let form = request()?;
        let nine: Vec<_> = (0..9).map(|index| format!("criterion {index}")).collect();
        assert!(form.with(Field::Criteria, &nine.join("\n")).is_none());
        let eight = form
            .with(Field::Criteria, &nine[..8].join("\n"))
            .ok_or("eight")?;
        assert_eq!(eight.value(Field::Criteria), nine[..8].join("\n"));
        assert!(form.with(Field::Criteria, "same\nsame").is_none());
        assert!(form.with(Field::Criteria, &"x".repeat(257)).is_none());
        assert!(form.with(Field::Dependencies, "work:1\nwork:1").is_none());
        let digest = ContentDigest::of(b"content").to_string();
        assert!(form.with(Field::Artifacts, "not a digest").is_none());
        assert!(
            form.with(Field::Artifacts, &format!("{digest}\n{digest}"))
                .is_none()
        );
        let shared = form
            .with(Field::Artifacts, &format!("\n {digest} \n"))
            .ok_or("digest")?;
        assert_eq!(shared.value(Field::Artifacts), digest);
        // An emptied list is allowed, so nothing stays shared by accident.
        let emptied = shared.with(Field::Artifacts, "").ok_or("empty")?;
        assert!(matches!(emptied, Form::Request(form) if form.artifacts.is_empty()));
        Ok(())
    }

    #[test]
    fn an_editor_only_returns_to_the_draft() -> TestResult {
        let plan = Form::Group(group()?.turn_goal());
        for (form, field, draft) in [
            (request()?, Field::Brief, "Compare both routes"),
            (request()?, Field::Tokens, "500"),
            (Form::Group(group()?), Field::Name, "Travel"),
            (plan, Field::Plan, "project\nplan\n3"),
        ] {
            let input = Input::new(form, field, "review".into());
            assert!(draft.len() <= input.limit());
            assert!(matches!(
                input.finish(draft),
                Some(Command::Domain(Domain::Teams(Action::Form {
                    form,
                    review,
                    check: false,
                }))) if review == "review" && form.value(field) == draft
            ));
        }
        let limited = Input::new(request()?, Field::Tokens, "review".into());
        for refused in ["501", "0", "-1", "", "many"] {
            assert!(limited.finish(refused).is_none(), "{refused}");
        }
        let named = Input::new(Form::Group(group()?), Field::Name, "review".into());
        assert!(named.finish("two\nlines").is_none());
        // The wrong kind of draft has no such entry.
        assert!(request()?.with(Field::Name, "Travel").is_none());
        assert!(Form::Group(group()?).with(Field::Brief, "Text").is_none());
        Ok(())
    }

    /// A grant for this assistant that names its content.
    fn listed(recipient: &str, content: &[u8]) -> TestResult<AssistantCooperationGrant> {
        Ok(AssistantCooperationGrant {
            id: ContentDigest::of(recipient.as_bytes()).to_string(),
            recipient: AssistantInstanceId::parse(recipient)?,
            artifacts: vec![AssistantSharedItem {
                digest: ContentDigest::of(content),
                bytes: None,
            }],
            ..grant()?
        })
    }

    #[test]
    fn the_content_of_a_grant_is_taken_over_and_kept() -> TestResult {
        let checked = Timestamp::from_second(100)?;
        let row = listed("two", b"content")?;
        let form = RequestForm::new(&row, checked).ok_or("grant")?;
        assert_eq!(form.artifacts, [row.artifacts[0].digest]);
        let form = Form::Request(form);
        let other = ContentDigest::of(b"other").to_string();
        assert!(form.with(Field::Artifacts, &other).is_none());
        assert!(form.with(Field::Artifacts, "").is_none());
        // Only a host that does not list it leaves it to the owner.
        assert!(request()?.with(Field::Artifacts, &other).is_some());
        Ok(())
    }

    #[test]
    fn a_task_needs_two_assistants_with_the_same_content() -> TestResult {
        let checked = Timestamp::from_second(100)?;
        let (two, three) = (listed("two", b"content")?, listed("three", b"content")?);
        let other = listed("four", b"other")?;
        let silent = grant()?;
        assert!(TaskForm::new(&[&two, &other], checked).is_none());
        assert!(TaskForm::new(&[&two, &two], checked).is_none());
        assert!(TaskForm::new(&[&silent, &silent], checked).is_none());

        let mut again = listed("two", b"content")?;
        again.id = "cd".repeat(32);
        again.expires_at = Timestamp::from_second(200)?;
        let rows = [&two, &other, &three, &again];
        let form = TaskForm::new(&rows, checked).ok_or("task")?;
        assert_eq!(form.parts.len(), 3);
        let one = form.turn(0);
        assert!(one.task().is_none());
        // One assistant has only one part.
        let both = one.turn(2).turn(1);
        let chosen: Vec<_> = both.parts.iter().map(|part| part.chosen).collect();
        assert_eq!(chosen, [false, true, true]);
        assert_eq!(both.total(), Some((1_000, 120)));

        let form = Form::Task(both);
        assert!(form.with(Field::TokensOf(1), "501").is_none());
        assert!(form.with(Field::TimeOf(1), "61").is_none());
        assert!(form.with(Field::TokensOf(3), "5").is_none());
        assert!(form.with(Field::Tokens, "5").is_none());
        assert!(form.with(Field::Artifacts, "").is_none());
        assert_eq!(
            form.recipient(Field::TokensOf(1)),
            Some(&AssistantInstanceId::parse("three")?)
        );
        let form = form
            .with(Field::TokensOf(1), "50")
            .and_then(|form| form.with(Field::Brief, "Compare both routes"))
            .ok_or("entries")?;
        let Form::Task(form) = form else {
            return Err("task".into());
        };
        let (recipients, task) = form.task().ok_or("complete")?;
        let limits: Vec<_> = recipients
            .iter()
            .map(|to| (to.recipient.as_str(), to.max_tokens.get(), to.deadline))
            .collect();
        assert_eq!(
            limits,
            [
                ("three", 50, Timestamp::from_second(10_000)?),
                ("two", 500, Timestamp::from_second(200)?),
            ]
        );
        assert_eq!(task.brief, "Compare both routes");
        assert_eq!(task.artifacts, [ContentDigest::of(b"content")]);
        Ok(())
    }

    #[test]
    fn deadlines_follow_the_host_and_end_with_the_grant() -> TestResult {
        let team = group()?;
        assert_eq!(
            team.deadline(),
            Some(Timestamp::from_second(100 + i64::from(30 * DAY))?)
        );
        let Form::Request(mut asked) = request()? else {
            return Err("request".into());
        };
        assert_eq!(asked.deadline(), Some(Timestamp::from_second(10_000)?));
        asked.lifetime = Some(HOUR);
        assert_eq!(asked.deadline(), Some(Timestamp::from_second(3_700)?));
        Ok(())
    }

    #[test]
    fn a_stored_team_keeps_its_deadline_and_coordinator() -> TestResult {
        let deadline = Timestamp::from_second(9_000)?;
        let mut form = group()?.add(AssistantInstanceId::parse("two")?);
        form.name = "Travel".into();
        form.goal = AssistantGroupGoal::Text {
            text: "Plan".into(),
        };
        form.tokens = NonZeroU64::new(5);
        form.wall_secs = NonZeroU32::new(5);
        // A new team moves the coordination with its member.
        let moved = form.clone().remove(0);
        assert_eq!(moved.coordinator, Some(AssistantInstanceId::parse("two")?));
        let mut content = form.content().ok_or("content")?;
        content.deadline = deadline;
        let stored = GroupForm::edit(
            &AssistantGroup {
                id: "travel".into(),
                revision: NonZeroU64::new(4).ok_or("revision")?,
                content,
                archived: false,
                used_tokens: None,
                used_wall_secs: None,
            },
            Timestamp::from_second(100)?,
        );
        assert_eq!(stored.expected, Some(4));
        assert_eq!(stored.deadline(), Some(deadline));
        assert!(!stored.may_remove(0) && stored.may_remove(1));
        let kept = stored.clone().remove(0).turn_coordinator();
        assert_eq!(kept.members.len(), 2);
        assert_eq!(kept.coordinator, stored.coordinator);
        assert!(
            Form::Group(stored.clone())
                .with(Field::Id, "other")
                .is_none()
        );
        assert_ne!(stored.turn_deadline().deadline(), Some(deadline));
        Ok(())
    }

    /// A stored team of the first and further assistants.
    fn team(others: &[&str]) -> TestResult<AssistantGroup> {
        let mut form = group()?;
        for other in others {
            form = form.add(AssistantInstanceId::parse(other)?);
        }
        form.tokens = NonZeroU64::new(5);
        form.wall_secs = NonZeroU32::new(5);
        Ok(AssistantGroup {
            id: "travel".into(),
            revision: NonZeroU64::MIN,
            content: form.content().ok_or("content")?,
            archived: false,
            used_tokens: None,
            used_wall_secs: None,
        })
    }

    #[test]
    fn a_permission_to_ask_keeps_to_its_bounds() -> TestResult {
        let own = AssistantInstanceId::parse("one")?;
        let checked = Timestamp::from_second(100)?;
        let open = AskForm::new(&team(&["two", "three"])?, &own, checked)
            .map_err(|_| "a permission is possible")?;
        assert_eq!(open.others.len(), 2);
        assert_eq!(open.requests(), None);
        // Without a chosen end it stands until it is withdrawn.
        assert_eq!(open.end(), Some(AskEnd::Withdrawn));
        assert_eq!(
            open.clone().turn_end().end(),
            Some(AskEnd::At(Timestamp::from_second(100 + i64::from(DAY))?))
        );
        let mut last = open.clone().turn_end();
        last.checked = Timestamp::MAX;
        assert_eq!(last.end(), None);

        let form = Form::Ask(open.clone());
        for (field, fits, refused) in [
            (Field::Requests, ["2", "100"], ["1", "101", "0", ""]),
            (
                Field::TokensEach,
                ["1", "1000000"],
                ["0", "1000001", "-1", "many"],
            ),
        ] {
            for draft in fits {
                let kept = form.with(field, draft).ok_or("fits")?;
                assert_eq!(kept.value(field), draft);
            }
            for draft in refused {
                assert!(form.with(field, draft).is_none(), "{draft}");
            }
            // Another kind of draft has no such entry.
            assert!(request()?.with(field, "2").is_none());
        }
        let once = open.clone().turn_mode();
        assert_eq!(once.requests(), Some(NonZeroU32::MIN));
        assert!(Form::Ask(once.clone()).with(Field::Requests, "2").is_none());
        // Only a standing permission can ask first, and the cycle closes.
        assert!(!open.ask_first && !once.ask_first);
        let first = once.turn_mode();
        assert_eq!(
            (first.mode, first.ask_first),
            (AssistantRequestMode::Standing, true)
        );
        assert_ne!(
            scope(UiLanguage::English, first.mode, true),
            scope(UiLanguage::English, first.mode, false)
        );
        let again = first.turn_mode();
        assert_eq!(
            (again.mode, again.ask_first),
            (AssistantRequestMode::Standing, false)
        );

        let name = |form: &AskForm| form.recipient().map(|to| to.as_str().to_owned());
        assert_eq!(name(&open).as_deref(), Some("two"));
        let turned = open.clone().turn_recipient();
        assert_eq!(name(&turned).as_deref(), Some("three"));
        assert_eq!(name(&turned.turn_recipient()), name(&open));
        let review = open.turn_purpose();
        assert_eq!(review.purpose, AssistantContributionKind::Review);
        assert_eq!(
            review.turn_purpose().purpose,
            AssistantContributionKind::Analysis
        );
        Ok(())
    }

    #[test]
    fn a_missing_permission_to_ask_names_its_reason() -> TestResult {
        let own = AssistantInstanceId::parse("one")?;
        let stranger = AssistantInstanceId::parse("four")?;
        let checked = Timestamp::from_second(100)?;
        let open = team(&["two"])?;
        let mut archived = open.clone();
        archived.archived = true;
        for (row, own, checked, reason) in [
            (&archived, &own, checked, AskRefusal::Archived),
            (&open, &own, open.content.deadline, AskRefusal::Late),
            (&open, &stranger, checked, AskRefusal::NotMember),
            (&team(&[])?, &own, checked, AskRefusal::Alone),
        ] {
            assert_eq!(AskForm::new(row, own, checked).err(), Some(reason));
        }
        Ok(())
    }

    /// A finished contribution by this assistant in the test team.
    fn finished(id: &str, author: &str) -> TestResult<AssistantContribution> {
        let issuer = if author == "one" { "two" } else { "one" };
        Ok(AssistantContribution {
            id: id.repeat(32),
            revision: NonZeroU64::MIN,
            work: None,
            group: Some("travel".into()),
            issuer: AssistantInstanceId::parse(issuer)?,
            recipient: AssistantInstanceId::parse(author)?,
            kind: AssistantContributionKind::Analysis,
            step: None,
            state: AssistantContributionState::Completed,
            blocked: None,
            stale: None,
            result: Some(ContentDigest::of(id.as_bytes())),
            updated_at: None,
            can_cancel: false,
        })
    }

    fn work(others: &[&str]) -> TestResult<GrantForm> {
        let own = AssistantInstanceId::parse("one")?;
        let checked = Timestamp::from_second(100)?;
        Ok(GrantForm::new(&team(others)?, &own, checked).map_err(|_| "a grant is possible")?)
    }

    fn grant_of(form: Form) -> TestResult<GrantForm> {
        match form {
            Form::Grant(form) => Ok(form),
            _ => Err("grant".into()),
        }
    }

    #[test]
    fn a_new_grant_keeps_to_its_bounds() -> TestResult {
        let form = Form::Grant(work(&["two"])?);
        for (field, fits, refused) in [
            (Field::WorkTokens, ["1", "1000000"], ["0", "1000001", ""]),
            (Field::WorkTime, ["1", "3600"], ["0", "3601", "many"]),
        ] {
            for draft in fits {
                let kept = form.with(field, draft).ok_or("fits")?;
                assert_eq!(kept.value(field), draft);
            }
            for draft in refused {
                assert!(form.with(field, draft).is_none(), "{draft}");
            }
        }
        let longest = "x".repeat(ASSISTANT_BRIEF_BYTES);
        assert!(form.with(Field::WorkText, &longest).is_some());
        assert!(form.with(Field::WorkText, &format!("{longest}x")).is_none());
        assert!(form.with(Field::WorkText, " \n ").is_none());
        // Without a plan there is no step to name.
        assert!(form.with(Field::Step, "routes").is_none());
        let mut planned = grant_of(form)?;
        planned.planned = true;
        let planned = Form::Grant(planned);
        assert!(planned.with(Field::Step, "two words").is_none());
        let named = planned.with(Field::Step, "routes").ok_or("step")?;
        assert_eq!(named.value(Field::Step), "routes");
        let emptied = named.with(Field::Step, "").ok_or("no step")?;
        assert_eq!(emptied.value(Field::Step), "");
        Ok(())
    }

    #[test]
    fn a_new_grant_is_complete_only_with_every_limit() -> TestResult {
        let filled = Form::Grant(work(&["two"])?)
            .with(Field::WorkText, "Compare both routes")
            .and_then(|form| form.with(Field::WorkTokens, "400"))
            .ok_or("entries")?;
        assert!(grant_of(filled.clone())?.terms("id".into()).is_none());
        let mut form = grant_of(filled.with(Field::WorkTime, "60").ok_or("time")?)?;
        let terms = form.terms("id".into()).ok_or("complete")?;
        assert_eq!(terms.recipient.as_str(), "two");
        assert_eq!(terms.step, None);
        assert_eq!(
            terms.expires_at,
            Timestamp::from_second(100 + i64::from(DAY))?
        );
        // A step of no plan is never sent.
        form.step = "routes".into();
        assert!(form.terms("id".into()).is_none());
        Ok(())
    }

    #[test]
    fn a_new_grant_never_outlives_its_team() -> TestResult {
        let mut form = work(&["two"])?;
        form.team_end = Timestamp::from_second(200)?;
        assert_eq!(form.end(), Some(form.team_end));
        form.lifetime = None;
        assert_eq!(form.end(), Some(form.team_end));
        form.team_end = form.checked;
        assert_eq!(form.end(), None);
        form.lifetime = Some(HOUR);
        assert_eq!(form.end(), None);
        Ok(())
    }

    #[test]
    fn only_finished_results_of_the_team_are_shared() -> TestResult {
        let form = work(&["two", "three"])?;
        let row = finished("aa", "two")?;
        assert!(form.accepts(&row));
        let mut refused = vec![row.clone(), row.clone(), row.clone(), row.clone()];
        refused[0].group = Some("other".into());
        refused[1].state = AssistantContributionState::Failed;
        refused[2].result = None;
        refused[3].kind = AssistantContributionKind::VerifyArtifact;
        for other in &refused {
            assert!(!form.accepts(other));
        }
        let mut full = form.clone().share(&row).share(&row);
        assert_eq!(full.results.len(), 1);
        assert_eq!(full.results[0].author, row.recipient);
        for id in ["a1", "a2", "a3", "a4", "a5", "a6", "a7"] {
            full = full.share(&finished(id, "three")?);
        }
        assert_eq!(full.results.len(), GRANT_RESULTS);
        assert!(!full.accepts(&finished("a8", "three")?));
        assert_eq!(full.leave_out(0).results.len(), GRANT_RESULTS - 1);

        // Nobody checks an own result, and none is dropped silently.
        let mut check = form.share(&row).turn_kind();
        check.brief = "Check the route".into();
        check.tokens = NonZeroU64::new(400);
        check.wall_secs = NonZeroU32::new(60);
        assert!(!check.accepts(&finished("ab", "two")?));
        assert!(check.own_result());
        assert_eq!(check.results.len(), 1);
        assert!(check.terms("id".into()).is_none());
        let other = check.turn_recipient();
        assert!(!other.own_result());
        assert!(other.terms("id".into()).is_some());
        Ok(())
    }
}
