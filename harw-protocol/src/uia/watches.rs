//! Revocable read-only watches of one assistant on work the owner may already
//! see. Only identifiers, states and times cross. A watch reads no transcript,
//! sends nothing to its source and cannot approve anything.
//!
//! # Contract
//! 1. Right: the device's own `watches` enrollment, which is off by default
//!    and needs its schedule release. `sharing_revision` is the revision of
//!    that release. Without it every request is refused. The device grant must
//!    also hold `ObserveActivity`.
//! 2. A watch belongs to the enrollment of one device. A page lists only the
//!    watches of that device, sorted by ID. `after` and `next` are the last ID
//!    and `total` is known.
//! 3. A watch without an end lasts until it is removed. If the device grant
//!    itself is timed, a `Create` without `expires_at` or with an end after
//!    that grant is `Protected`.
//! 4. `revision` counts changes of the definition, never observations. It
//!    stays 1 and a removal answers 2. Status, events and freshness change
//!    without it.
//! 5. Repeating an identical `Create` returns the same row while the watch is
//!    untouched (active, no event). Otherwise it is a `Conflict`. So are the
//!    removal of a missing watch or of another revision, and a wrong or
//!    expired review. A source which cannot be proven visible is `Protected`,
//!    without a reason if it belongs to this coordinator.
//! 6. `Session`, `Job` and `Node` may name another server. It has to be one to
//!    which this computer already has its own protected connection and where
//!    the same owner has an assistant. That server decides by itself, with the
//!    rights it already gave this computer, what may be read there. No right
//!    is requested. A refused `Create` then carries an
//!    `AssistantWatchRefusal`. `Busy` for a `Preview` or `Apply` means that the
//!    other server is being asked, so the same request is repeated. A watch
//!    asks it every 1 to 5 minutes, and at most every 15 minutes while it does
//!    not answer. A new `Node` needs no answer, because a server may be
//!    watched while it is off. This coordinator as a `Node` is `NotOffered`.
//!    So are `Project` and `Goal` there: the session rows of another server
//!    name no project, and a goal is named only in the detail of each job.
//!    They need an optional project filter of the session list, and an
//!    optional goal ID of a work row which is sent only on request.
//! 7. Source IDs: `Session` is the ID of a hosted session. `Project` is the
//!    `project_key` of a session or project row, only for a trusted folder.
//!    `Job` is the ID of a stored job, on another server only the ID in
//!    `AssistantWorkOpen::Job` for work of the owner's assistant there.
//!    `Goal` is the goal ID of a driven goal.
//!    `Work` is a handle of the work list, only of jobs and cycles. Schedules
//!    and their runs already reach the inbox themselves. `Approvals` is the
//!    work of this assistant which waits for a decision. A session or project
//!    with its own memory is no source: a new watch of it is `Protected` and
//!    an existing one loses its access.
//! 8. Events: `Waiting` needs an input or an approval. `Completed` means that
//!    a job, goal or work was reported finished. For a session it only means
//!    that it stopped working and is ready, never that its turn succeeded.
//!    `Failed` includes a timeout. `Blocked` cannot continue by itself, also a
//!    session interrupted by a restart of the host. `Stale` is an unknown
//!    outcome or a source which was not verified for 10 minutes. `Unreachable`
//!    is a source which could not be read for at least 60 seconds after it had
//!    been read. A `Node` has only this event and `Available`, which follows
//!    an outage of the same length, also one from before the first reading. A
//!    lost connection to another server is never an event of the chat or job
//!    itself. If this computer cannot even start a call to that server, for
//!    example while another client holds its connection, nothing is known
//!    about the source: there is no event, not even `Stale`, and only the
//!    freshness of the watch turns stale. Cancelled work gives no event. The
//!    field `Title` exists only for `Session` and `Project`, otherwise the
//!    watch is `Protected`.
//! 9. A condition which a single source, not a project, already has when it is
//!    first read is reported once.
//! 10. Freshness: `Unverified` was never read. `Stale` was last verified more
//!     than 10 minutes, plus `poll_seconds`, ago. `Unreachable` means that the
//!     last read failed. A gap says that events since then may be missing and
//!     that the state was taken again from the current one: `CursorLost` if the
//!     stored position is gone, `CursorReset` if the source moved in a way the
//!     position cannot explain, `SourceUnavailable` if it could not be read.
//!     The latest gap stays visible.
//! 11. Inbox: one entry per event, also after a restart. Jobs, goals, work and
//!     approvals share the entry of the work notice. Losing the source ends
//!     the watch as `AccessLost` with one entry, which `events` does not count.
//! 12. Decisions: the assistant may decide once per event of a watch. One
//!     switch per assistant allows it, with a daily limit and a quiet window.
//!     It needs the right of rule 1, as every change here, and it has no end:
//!     it stays on until it is switched off. `Off` is allowed for the switch
//!     of another device, and `On` takes that switch over. A switch from a
//!     device decides only while that device keeps its right.
//! 13. A `Review` of decisions is bound to the stored switch, the model, the
//!     time zone and the limits, not to decisions made meanwhile. If one of
//!     them changed it is a `Conflict`. Repeating an applied change answers
//!     the same and changes nothing. `On` without a usable model is
//!     `Protected`. The status is readable while the switch is off.
//! 14. `AssistantWatchesResult::Decisions` answers only the action of the same
//!     name, so a peer that never asked never receives it. An older host
//!     refuses the action and nothing happens. The only other change of a
//!     result is the optional reason of `Protected`, which an older peer
//!     ignores.

use std::{
    collections::HashSet,
    num::{NonZeroU16, NonZeroU64},
};

use harw_types::{NodeId, SessionId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, AssistantModelChoice, DefinitionRef, UiaProtocolError,
    notices::{cursor, label, page, reviewable, token, unique, zone},
    scope_id,
    work_list::work_handle,
    workbench::id_valid,
};

pub const ASSISTANT_WATCHES_PAGE: u8 = 16;
pub const ASSISTANT_MAX_WATCHES: usize = 32;
pub const ASSISTANT_WATCH_MIN_POLL_SECS: u32 = 60;
/// Highest daily limit of the switch for decisions.
pub const ASSISTANT_WATCH_DECISIONS_PER_DAY: u8 = 24;
/// Decisions in one answer, the newest first.
pub const ASSISTANT_WATCH_DECISIONS_SHOWN: usize = 16;
const DAY_MINUTES: u16 = 24 * 60;
const MAX_POLL_SECS: u32 = 86_400;
const HORIZON_HOURS: i64 = 366 * 24;

/// What is watched. Without a node this is the coordinator, see rule 6.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchSource {
    Session {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodeId>,
        session: SessionId,
    },
    Project {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodeId>,
        project: String,
    },
    Job {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodeId>,
        job: WorkId,
    },
    Goal {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        node: Option<NodeId>,
        goal: String,
    },
    /// A handle from the work list, also that of a receipt.
    Work {
        work: String,
    },
    /// The assistant's own pending approvals.
    Approvals,
    Node {
        node: NodeId,
    },
}

impl AssistantWatchSource {
    /// Whether the reference fits the wire. A writer checks it before storing.
    #[must_use]
    pub fn valid(&self) -> bool {
        let known =
            |node: &Option<NodeId>| node.as_ref().is_none_or(|node| scope_id(node.as_str()));
        match self {
            Self::Session { node, session } => known(node) && scope_id(session.as_str()),
            Self::Project { node, project } => known(node) && scope_id(project),
            Self::Job { node, job } => known(node) && work_handle(job.as_str()),
            Self::Goal { node, goal } => known(node) && id_valid(goal),
            Self::Work { work } => work_handle(work),
            Self::Approvals => true,
            Self::Node { node } => scope_id(node.as_str()),
        }
    }

    /// The node this source names. None means this coordinator.
    #[must_use]
    pub fn node(&self) -> Option<&NodeId> {
        match self {
            Self::Session { node, .. }
            | Self::Project { node, .. }
            | Self::Job { node, .. }
            | Self::Goal { node, .. } => node.as_ref(),
            Self::Node { node } => Some(node),
            Self::Work { .. } | Self::Approvals => None,
        }
    }

    /// Whether this kind can be watched on another server of the owner.
    /// Clients hide the others there.
    #[must_use]
    pub const fn elsewhere(&self) -> bool {
        match self {
            Self::Session { .. } | Self::Job { .. } | Self::Node { .. } => true,
            Self::Project { .. } | Self::Goal { .. } | Self::Work { .. } | Self::Approvals => false,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchEvent {
    /// Waiting for an input or an approval.
    Waiting,
    Completed,
    Failed,
    Blocked,
    Stale,
    Unreachable,
    Available,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchField {
    State,
    Title,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchPredicate {
    Events {
        on: Vec<AssistantWatchEvent>,
    },
    /// A poll that reports only a change of the named fields.
    Change {
        fields: Vec<AssistantWatchField>,
        poll_seconds: u32,
    },
}

impl AssistantWatchPredicate {
    /// Whether this source can report it. A writer checks it before storing.
    #[must_use]
    pub fn valid_for(&self, source: &AssistantWatchSource) -> bool {
        use AssistantWatchEvent as E;
        use AssistantWatchSource as S;
        match self {
            Self::Events { on } => {
                (1..=7).contains(&on.len())
                    && unique(on)
                    && on.iter().all(|event| match source {
                        S::Node { .. } => matches!(event, E::Unreachable | E::Available),
                        S::Approvals => *event == E::Waiting,
                        _ => *event != E::Available,
                    })
            }
            Self::Change {
                fields,
                poll_seconds,
            } => {
                !matches!(source, S::Node { .. } | S::Approvals)
                    && (1..=2).contains(&fields.len())
                    && unique(fields)
                    && (ASSISTANT_WATCH_MIN_POLL_SECS..=MAX_POLL_SECS).contains(poll_seconds)
            }
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchFreshness {
    /// The source was never read successfully.
    Unverified,
    Fresh,
    Stale,
    Unreachable,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchGapReason {
    CursorLost,
    CursorReset,
    SourceUnavailable,
}

/// Events since this time may be missing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchGap {
    pub reason: AssistantWatchGapReason,
    pub since: Timestamp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchStatus {
    Active,
    Expired,
    Finished,
    /// The owner may no longer see the source, so the watch stopped.
    AccessLost,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchRow {
    pub id: String,
    pub revision: u64,
    pub source: AssistantWatchSource,
    pub predicate: AssistantWatchPredicate,
    /// Title of the source. Never delivered after the access was lost.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub status: AssistantWatchStatus,
    pub freshness: AssistantWatchFreshness,
    /// None means the source was never verified.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<Timestamp>,
    /// A gap is reported and never reads as "nothing happened".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<AssistantWatchGap>,
    pub events: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_event_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_events: Option<NonZeroU16>,
}

impl AssistantWatchRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        let past = |time: Option<Timestamp>| time.is_none_or(|time| time <= checked_at);
        let status = match self.status {
            AssistantWatchStatus::Active => {
                self.expires_at.is_none_or(|time| time > checked_at)
                    && self
                        .max_events
                        .is_none_or(|max| self.events < u32::from(max.get()))
            }
            AssistantWatchStatus::AccessLost => self.label.is_none(),
            AssistantWatchStatus::Expired | AssistantWatchStatus::Finished => true,
        };
        let verified = match self.freshness {
            AssistantWatchFreshness::Unverified => self.last_verified_at.is_none(),
            AssistantWatchFreshness::Fresh | AssistantWatchFreshness::Stale => {
                self.last_verified_at.is_some()
            }
            AssistantWatchFreshness::Unreachable => true,
        };
        status
            && verified
            && id_valid(&self.id)
            && self.revision > 0
            && self.source.valid()
            && self.predicate.valid_for(&self.source)
            && self.label.as_deref().is_none_or(label)
            && past(self.last_verified_at)
            && past(self.gap.map(|gap| gap.since))
            && past(self.last_event_at)
            && self.last_event_at.is_some() == (self.events > 0)
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchChange {
    /// The client chooses the ID, so a repeated request cannot create a
    /// second watch. Without expires_at and max_events the watch lasts until
    /// it is removed.
    Create {
        id: String,
        source: AssistantWatchSource,
        predicate: AssistantWatchPredicate,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expires_at: Option<Timestamp>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_events: Option<NonZeroU16>,
    },
    Remove {
        id: String,
        expected: u64,
    },
}

impl AssistantWatchChange {
    /// Whether the change fits the wire. The local command checks it as well.
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::Create {
                id,
                source,
                predicate,
                ..
            } => id_valid(id) && source.valid() && predicate.valid_for(source),
            Self::Remove { id, expected } => id_valid(id) && (1..u64::MAX).contains(expected),
        }
    }

    fn created(&self, row: &AssistantWatchRow) -> bool {
        matches!(self, Self::Create { id, source, predicate, expires_at, max_events }
            if row.id == *id
                && row.source == *source
                && row.predicate == *predicate
                && row.expires_at == *expires_at
                && row.max_events == *max_events
                && row.revision == 1
                && row.status == AssistantWatchStatus::Active
                && row.events == 0)
    }
}

/// Local minutes after midnight. The quiet window may span midnight.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchDecisionLimits {
    pub per_day: u8,
    pub quiet_from_minute: u16,
    pub quiet_until_minute: u16,
}

impl AssistantWatchDecisionLimits {
    /// Whether the limits fit the wire.
    #[must_use]
    pub fn valid(&self) -> bool {
        (1..=ASSISTANT_WATCH_DECISIONS_PER_DAY).contains(&self.per_day)
            && self.quiet_from_minute < DAY_MINUTES
            && self.quiet_until_minute < DAY_MINUTES
            && self.quiet_from_minute != self.quiet_until_minute
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchDecisionsChange {
    /// Stays on until it is switched off.
    On {
        limits: AssistantWatchDecisionLimits,
    },
    Off {},
}

impl AssistantWatchDecisionsChange {
    #[must_use]
    pub fn valid(&self) -> bool {
        match self {
            Self::On { limits } => limits.valid(),
            Self::Off {} => true,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchDecisionsAction {
    /// Also answered while the switch is off.
    Status {},
    Preview {
        change: AssistantWatchDecisionsChange,
    },
    Apply {
        change: AssistantWatchDecisionsChange,
        review: String,
        review_until: Timestamp,
    },
}

impl AssistantWatchDecisionsAction {
    fn valid(&self, shared: bool) -> bool {
        match self {
            Self::Status {} => true,
            Self::Preview { change } => shared && change.valid(),
            Self::Apply { change, review, .. } => shared && change.valid() && token(review),
        }
    }
}

/// Why the assistant decides nothing now.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchDecisionsWait {
    /// Another device of the owner switched it on.
    AnotherDevice,
    /// The enrollment or the assistant changed since.
    OwnerChanged,
    HostedElsewhere,
    Paused,
    /// The background policy does not allow it.
    Policy,
    QuietHours,
    NewWorkPaused,
    /// The device lost its right.
    Access,
    ModelChanged,
    DailyLimit,
    /// The host cannot tell now.
    Unknown,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchDecisionsSwitch {
    pub limits: AssistantWatchDecisionLimits,
    pub time_zone: String,
    pub since: Timestamp,
    /// None is unknown, never zero. It may exceed a limit which was lowered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub used_today: Option<u8>,
    /// None means that nothing holds a decision back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waits_for: Option<AssistantWatchDecisionsWait>,
}

impl AssistantWatchDecisionsSwitch {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.limits.valid()
            && zone(&self.time_zone)
            && self.since <= checked_at
            && self
                .used_today
                .is_none_or(|used| used <= ASSISTANT_WATCH_DECISIONS_PER_DAY)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchDecisionKind {
    Observe,
    Answer,
    Plan,
    Delegate,
    Ask,
    Wait,
}

/// Why there was no usable answer. The decision then is to wait.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchDecisionMissing {
    NotSent,
    Timeout,
    NoAnswer,
    InvalidAnswer,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchDecisionOutcome {
    /// The one request is running.
    Asking,
    /// The outcome of the request is unknown. It is never sent again.
    Interrupted,
    /// Decided, but what follows has not happened yet.
    Pending,
    /// Observe and wait: nothing follows.
    Nothing,
    /// The answer or question is in the inbox.
    Entered,
    /// Only a proposal, which the owner has to confirm.
    Proposed,
    /// There were too many open proposals.
    ListFull,
    /// The switch went off before anything followed.
    Dropped,
    NotDelivered,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchDecisionRow {
    /// ID of the watch, which may be gone.
    pub watch: String,
    pub at: Timestamp,
    /// None exactly for `Asking` and `Interrupted`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<AssistantWatchDecisionKind>,
    /// One short untrusted line of the model.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub missing: Option<AssistantWatchDecisionMissing>,
    pub outcome: AssistantWatchDecisionOutcome,
    /// The next decision needs a new event of the same watch and comes no
    /// earlier. None if this watch can give no further event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_not_before: Option<Timestamp>,
}

impl AssistantWatchDecisionRow {
    fn valid(&self, checked_at: Timestamp) -> bool {
        use AssistantWatchDecisionKind as K;
        use AssistantWatchDecisionOutcome as O;
        let decided = !matches!(self.outcome, O::Asking | O::Interrupted);
        id_valid(&self.watch)
            && self.at <= checked_at
            && self.kind.is_some() == decided
            && matches!(self.kind, Some(K::Observe | K::Wait)) == (self.outcome == O::Nothing)
            && self
                .reason
                .as_deref()
                .is_none_or(|text| decided && label(text))
            && (self.missing.is_none() || self.kind == Some(K::Wait) && self.reason.is_none())
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchDecisionsStatus {
    /// None means off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub switch: Option<AssistantWatchDecisionsSwitch>,
    /// Newest first, also while the switch is off.
    pub recent: Vec<AssistantWatchDecisionRow>,
}

impl AssistantWatchDecisionsStatus {
    fn valid(&self, checked_at: Timestamp) -> bool {
        self.switch
            .as_ref()
            .is_none_or(|switch| switch.valid(checked_at))
            && self.recent.len() <= ASSISTANT_WATCH_DECISIONS_SHOWN
            && self.recent.iter().all(|row| row.valid(checked_at))
    }

    fn follows(&self, change: &AssistantWatchDecisionsChange) -> bool {
        match (change, &self.switch) {
            (AssistantWatchDecisionsChange::On { limits }, Some(switch)) => {
                switch.limits == *limits
                    && switch.waits_for != Some(AssistantWatchDecisionsWait::AnotherDevice)
            }
            (AssistantWatchDecisionsChange::Off {}, None) => true,
            _ => false,
        }
    }
}

/// What the owner confirms besides the limits.
#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchDecisionsTerms {
    pub time_zone: String,
    /// The model that receives the state of a watch and recent results.
    pub model: AssistantModelChoice,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchDecisionsResult {
    Status {
        status: AssistantWatchDecisionsStatus,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// Present exactly for `On`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        terms: Option<AssistantWatchDecisionsTerms>,
    },
    Applied {
        status: AssistantWatchDecisionsStatus,
    },
    /// The switch or its terms changed in the meantime. Nothing was changed.
    Conflict {},
    Protected {},
}

impl AssistantWatchDecisionsResult {
    fn answers(
        &self,
        action: &AssistantWatchDecisionsAction,
        checked_at: Timestamp,
        current: impl Fn(Timestamp) -> bool,
    ) -> bool {
        use AssistantWatchDecisionsAction as A;
        match (action, self) {
            (A::Status {}, Self::Status { status }) => status.valid(checked_at),
            (
                A::Preview { change },
                Self::Review {
                    review,
                    review_until,
                    terms,
                },
            ) => {
                current(*review_until)
                    && token(review)
                    && terms.is_some() == matches!(change, AssistantWatchDecisionsChange::On { .. })
                    && terms.as_ref().is_none_or(|terms| {
                        zone(&terms.time_zone) && terms.model.validate().is_ok()
                    })
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                Self::Applied { status },
            ) => current(*review_until) && status.valid(checked_at) && status.follows(change),
            (A::Preview { .. } | A::Apply { .. }, Self::Conflict {} | Self::Protected {}) => true,
            _ => false,
        }
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchesAction {
    Page {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        after: Option<String>,
        limit: u8,
    },
    Preview {
        change: AssistantWatchChange,
    },
    Apply {
        change: AssistantWatchChange,
        review: String,
        review_until: Timestamp,
    },
    /// The switch for decisions after an event. An older host refuses it.
    Decisions {
        action: AssistantWatchDecisionsAction,
    },
}

impl AssistantWatchesAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(
            self,
            Self::Apply { .. }
                | Self::Decisions {
                    action: AssistantWatchDecisionsAction::Apply { .. }
                }
        )
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchesRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtain the local owner's sharing revision on the first page or status,
    /// then bind it to each further page and change.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharing_revision: Option<NonZeroU64>,
    pub action: AssistantWatchesAction,
}

impl AssistantWatchesRequest {
    pub fn validate(&self) -> Result<(), UiaProtocolError> {
        use AssistantWatchesAction::*;
        self.instance.validate()?;
        self.definition.validate()?;
        let shared = self.sharing_revision.is_some();
        let valid = match &self.action {
            Page { after, limit } => {
                (1..=ASSISTANT_WATCHES_PAGE).contains(limit)
                    && after.as_deref().is_none_or(|after| shared && cursor(after))
            }
            Preview { change } => shared && change.valid(),
            Apply { change, review, .. } => shared && change.valid() && token(review),
            Decisions { action } => action.valid(shared),
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

/// Why a source on another server cannot be watched. Never given for a source
/// of this coordinator.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssistantWatchRefusal {
    /// This server has no protected connection of its own to that server.
    NotConnected,
    /// It did not answer or could not be called. Nothing is known about the
    /// source.
    NotReachable,
    /// It lets this assistant see no such source.
    NoRight,
    /// This kind cannot be watched there.
    NotOffered,
    /// A reason of a newer host.
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AssistantWatchesResult {
    Page {
        rows: Vec<AssistantWatchRow>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next: Option<String>,
        /// None means the total is unknown.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        total: Option<u32>,
    },
    Review {
        review: String,
        review_until: Timestamp,
        /// Title of the source as the owner may see it now.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    Applied {
        row: Box<AssistantWatchRow>,
    },
    Removed {
        id: String,
        revision: u64,
    },
    LimitReached,
    /// The watch changed in the meantime. Nothing was changed.
    Conflict,
    // An older peer knows this as a plain unit variant of a tagged enum, which
    // silently ignores the field.
    Protected {
        /// Only for a new watch of a source on another server.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<AssistantWatchRefusal>,
    },
    /// Only the answer to `AssistantWatchesAction::Decisions`.
    Decisions {
        result: Box<AssistantWatchDecisionsResult>,
    },
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchesReply {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    pub sharing_revision: NonZeroU64,
    pub checked_at: Timestamp,
    pub expires_at: Timestamp,
    pub writable: bool,
    pub result: AssistantWatchesResult,
}

impl AssistantWatchesReply {
    pub fn validate_for(&self, request: &AssistantWatchesRequest) -> Result<(), UiaProtocolError> {
        use AssistantWatchChange as C;
        use AssistantWatchesAction as A;
        use AssistantWatchesResult as R;
        request.validate()?;
        if self.instance != request.instance
            || self.definition != request.definition
            || self.config_revision != request.config_revision
            || self.grant_revision != request.grant_revision
            || request
                .sharing_revision
                .is_some_and(|revision| revision != self.sharing_revision)
            || self.checked_at >= self.expires_at
        {
            return Err(UiaProtocolError::Capabilities);
        }
        let current = |until| self.writable && reviewable(until, self.checked_at, self.expires_at);
        let valid = match (&request.action, &self.result) {
            (A::Page { after, limit }, R::Page { rows, next, total }) => {
                let mut ids = HashSet::new();
                page(
                    rows.len(),
                    usize::from(*limit),
                    after.as_deref(),
                    next.as_deref(),
                ) && rows
                    .iter()
                    .all(|row| row.valid(self.checked_at) && ids.insert(row.id.as_str()))
                    && total.is_none_or(|total| {
                        usize::try_from(total).is_ok_and(|total| {
                            (rows.len()..=ASSISTANT_MAX_WATCHES).contains(&total)
                        })
                    })
            }
            (
                A::Preview { change },
                R::Review {
                    review,
                    review_until,
                    label: title,
                },
            ) => {
                current(*review_until)
                    && token(review)
                    && title.as_deref().is_none_or(label)
                    && match change {
                        C::Create {
                            expires_at: Some(end),
                            ..
                        } => {
                            *end > self.checked_at
                                && end.duration_since(self.checked_at)
                                    <= SignedDuration::from_hours(HORIZON_HOURS)
                                && review_until <= end
                        }
                        C::Create { .. } | C::Remove { .. } => true,
                    }
            }
            (
                A::Apply {
                    change,
                    review_until,
                    ..
                },
                R::Applied { row },
            ) => current(*review_until) && row.valid(self.checked_at) && change.created(row),
            (
                A::Apply {
                    change: C::Remove { id, expected },
                    review_until,
                    ..
                },
                R::Removed {
                    id: found,
                    revision,
                },
            ) => current(*review_until) && found == id && *revision == expected + 1,
            (A::Preview { change } | A::Apply { change, .. }, R::LimitReached) => {
                matches!(change, C::Create { .. })
            }
            (A::Preview { .. } | A::Apply { .. }, R::Conflict) => true,
            (A::Preview { change } | A::Apply { change, .. }, R::Protected { reason }) => {
                reason.is_none()
                    || matches!(change, C::Create { source, .. } if source.node().is_some())
            }
            (A::Decisions { action }, R::Decisions { result }) => {
                result.answers(action, self.checked_at, current)
            }
            _ => false,
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::uia::notices::fixture::{
        TestResult, at, bindings, fits, request, round, strict, wide,
    };
    use serde_json::Value;

    fn select(action: AssistantWatchesAction) -> TestResult<AssistantWatchesRequest> {
        Ok(serde_json::from_value(request(Some(7), &action))?)
    }

    fn list() -> AssistantWatchesAction {
        AssistantWatchesAction::Page {
            after: None,
            limit: ASSISTANT_WATCHES_PAGE,
        }
    }

    fn row(id: &str) -> TestResult<AssistantWatchRow> {
        Ok(AssistantWatchRow {
            id: id.into(),
            revision: 1,
            source: AssistantWatchSource::Job {
                node: None,
                job: "job".try_into()?,
            },
            predicate: AssistantWatchPredicate::Events {
                on: vec![AssistantWatchEvent::Completed],
            },
            label: Some("Nightly build".into()),
            status: AssistantWatchStatus::Active,
            freshness: AssistantWatchFreshness::Unverified,
            last_verified_at: None,
            gap: None,
            events: 0,
            last_event_at: None,
            expires_at: Some(at(900)?),
            max_events: None,
        })
    }

    fn create() -> TestResult<AssistantWatchChange> {
        let row = row("build")?;
        Ok(AssistantWatchChange::Create {
            id: row.id,
            source: row.source,
            predicate: row.predicate,
            expires_at: row.expires_at,
            max_events: row.max_events,
        })
    }

    fn apply(change: AssistantWatchChange, until: i64) -> TestResult<AssistantWatchesRequest> {
        select(AssistantWatchesAction::Apply {
            change,
            review: "cd".repeat(32),
            review_until: at(until)?,
        })
    }

    fn reply(
        request: &AssistantWatchesRequest,
        result: AssistantWatchesResult,
    ) -> TestResult<AssistantWatchesReply> {
        Ok(AssistantWatchesReply {
            instance: request.instance.clone(),
            definition: request.definition.clone(),
            config_revision: request.config_revision,
            grant_revision: request.grant_revision,
            sharing_revision: request.sharing_revision.ok_or("revision")?,
            checked_at: at(100)?,
            expires_at: at(1000)?,
            writable: true,
            result,
        })
    }

    #[test]
    fn a_page_reports_gaps_and_hides_a_source_without_access() -> TestResult {
        let request = select(list())?;
        let page_of = |row| -> TestResult<AssistantWatchesReply> {
            reply(
                &request,
                AssistantWatchesResult::Page {
                    rows: vec![row],
                    next: None,
                    total: Some(1),
                },
            )
        };
        let mut seen = row("build")?;
        seen.freshness = AssistantWatchFreshness::Stale;
        seen.last_verified_at = Some(at(40)?);
        seen.gap = Some(AssistantWatchGap {
            reason: AssistantWatchGapReason::CursorLost,
            since: at(30)?,
        });
        seen.events = 1;
        seen.last_event_at = Some(at(35)?);
        let answer = page_of(seen.clone())?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action"])?;
        strict(
            &answer,
            &[
                "",
                "/result",
                "/result/rows/0",
                "/result/rows/0/source",
                "/result/rows/0/predicate",
                "/result/rows/0/gap",
            ],
        )?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantWatchesReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;

        let mut lost = seen.clone();
        lost.status = AssistantWatchStatus::AccessLost;
        assert!(page_of(lost.clone())?.validate_for(&request).is_err());
        lost.label = None;
        page_of(lost)?.validate_for(&request)?;
        let mut endless = seen.clone();
        endless.expires_at = None;
        assert!(endless.max_events.is_none());
        page_of(endless)?.validate_for(&request)?;
        let mut uncounted = seen.clone();
        uncounted.last_event_at = None;
        assert!(page_of(uncounted)?.validate_for(&request).is_err());
        let mut unverified = seen;
        unverified.last_verified_at = None;
        assert!(page_of(unverified)?.validate_for(&request).is_err());
        Ok(())
    }

    #[test]
    fn a_watch_may_last_until_removed_and_needs_a_fitting_predicate() -> TestResult {
        use AssistantWatchEvent::*;
        let events = |on| AssistantWatchPredicate::Events { on };
        let node = || -> TestResult<AssistantWatchSource> {
            Ok(AssistantWatchSource::Node {
                node: "host".try_into()?,
            })
        };
        let poll = |poll_seconds| AssistantWatchPredicate::Change {
            fields: vec![AssistantWatchField::State],
            poll_seconds,
        };
        let work = || AssistantWatchSource::Work { work: "job".into() };
        for (source, predicate, valid) in [
            (work(), poll(59), false),
            (work(), poll(60), true),
            (work(), poll(86_401), false),
            (work(), events(Vec::new()), false),
            (work(), events(vec![Failed, Failed]), false),
            (work(), events(vec![Available]), false),
            (node()?, events(vec![Completed]), false),
            (node()?, events(vec![Unreachable, Available]), true),
            (node()?, poll(60), false),
            (AssistantWatchSource::Approvals, events(vec![Waiting]), true),
            (AssistantWatchSource::Approvals, events(vec![Stale]), false),
        ] {
            let request = select(AssistantWatchesAction::Preview {
                change: AssistantWatchChange::Create {
                    id: "one".into(),
                    source,
                    predicate,
                    expires_at: None,
                    max_events: Some(NonZeroU16::MIN),
                },
            })?;
            assert_eq!(request.validate().is_ok(), valid);
        }
        let mut endless = create()?;
        if let AssistantWatchChange::Create { expires_at, .. } = &mut endless {
            *expires_at = None;
        }
        let endless = apply(endless, 150)?;
        endless.validate()?;
        round(&endless)?;
        let mut lasting = row("build")?;
        lasting.expires_at = None;
        let answer = reply(
            &endless,
            AssistantWatchesResult::Applied {
                row: Box::new(lasting),
            },
        )?;
        answer.validate_for(&endless)?;
        strict(
            &apply(create()?, 150)?,
            &["/action", "/action/change", "/action/change/source"],
        )?;
        let mut unbound = apply(create()?, 150)?;
        unbound.sharing_revision = None;
        assert!(unbound.validate().is_err());
        Ok(())
    }

    #[test]
    fn a_change_needs_a_short_review_and_matches_its_result() -> TestResult {
        let preview = select(AssistantWatchesAction::Preview { change: create()? })?;
        for (until, valid) in [(190, true), (191, false), (100, false)] {
            let answer = reply(
                &preview,
                AssistantWatchesResult::Review {
                    review: "cd".repeat(32),
                    review_until: at(until)?,
                    label: Some("Nightly build".into()),
                },
            )?;
            assert_eq!(answer.validate_for(&preview).is_ok(), valid);
        }

        let created = apply(create()?, 150)?;
        assert!(created.action.writes());
        let applied = |row| AssistantWatchesResult::Applied { row: Box::new(row) };
        let mut answer = reply(&created, applied(row("build")?))?;
        answer.validate_for(&created)?;
        round(&answer)?;
        assert!(answer.validate_for(&preview).is_err());
        assert!(answer.validate_for(&apply(create()?, 191)?).is_err());
        answer.writable = false;
        assert!(answer.validate_for(&created).is_err());
        let other = reply(&created, applied(row("other")?))?;
        assert!(other.validate_for(&created).is_err());

        let removed = apply(
            AssistantWatchChange::Remove {
                id: "build".into(),
                expected: 3,
            },
            150,
        )?;
        for (id, revision, valid) in [("build", 4, true), ("build", 3, false), ("other", 4, false)]
        {
            let result = AssistantWatchesResult::Removed {
                id: id.into(),
                revision,
            };
            let answer = reply(&removed, result)?;
            assert_eq!(answer.validate_for(&removed).is_ok(), valid);
        }
        let full = reply(&removed, AssistantWatchesResult::LimitReached)?;
        assert!(full.validate_for(&removed).is_err());
        reply(&created, AssistantWatchesResult::LimitReached)?.validate_for(&created)?;
        Ok(())
    }

    #[test]
    fn a_full_escaped_page_fits_one_message() -> TestResult {
        use AssistantWatchEvent::*;
        let request: AssistantWatchesRequest =
            serde_json::from_value(wide(request(Some(7), &list())))?;
        let name = "\"".repeat(192);
        let mut rows = Vec::new();
        for index in 0..ASSISTANT_WATCHES_PAGE {
            let mut full = row(&format!("{index:0>80}"))?;
            full.revision = u64::MAX;
            full.source = AssistantWatchSource::Project {
                node: Some(name.as_str().try_into()?),
                project: name.clone(),
            };
            full.predicate = AssistantWatchPredicate::Events {
                on: vec![Waiting, Completed, Failed, Blocked, Stale, Unreachable],
            };
            full.label = Some("\"".repeat(256));
            full.freshness = AssistantWatchFreshness::Unreachable;
            full.last_verified_at = Some(at(20)?);
            full.gap = Some(AssistantWatchGap {
                reason: AssistantWatchGapReason::SourceUnavailable,
                since: at(20)?,
            });
            full.events = 9;
            full.last_event_at = Some(at(20)?);
            full.max_events = Some(NonZeroU16::MAX);
            rows.push(full);
        }
        let answer = reply(
            &request,
            AssistantWatchesResult::Page {
                rows,
                next: Some("n".repeat(256)),
                total: Some(32),
            },
        )?;
        answer.validate_for(&request)?;
        fits(&answer)
    }

    const LIMITS: AssistantWatchDecisionLimits = AssistantWatchDecisionLimits {
        per_day: 4,
        quiet_from_minute: 22 * 60,
        quiet_until_minute: 8 * 60,
    };

    fn ask(action: AssistantWatchDecisionsAction) -> TestResult<AssistantWatchesRequest> {
        select(AssistantWatchesAction::Decisions { action })
    }

    fn told(
        request: &AssistantWatchesRequest,
        result: AssistantWatchDecisionsResult,
    ) -> TestResult<AssistantWatchesReply> {
        reply(
            request,
            AssistantWatchesResult::Decisions {
                result: Box::new(result),
            },
        )
    }

    fn on(limits: AssistantWatchDecisionLimits) -> AssistantWatchDecisionsChange {
        AssistantWatchDecisionsChange::On { limits }
    }

    fn switch(change: AssistantWatchDecisionsChange) -> TestResult<AssistantWatchesRequest> {
        ask(AssistantWatchDecisionsAction::Apply {
            change,
            review: "cd".repeat(32),
            review_until: at(150)?,
        })
    }

    fn decision() -> TestResult<AssistantWatchDecisionRow> {
        Ok(AssistantWatchDecisionRow {
            watch: "build".into(),
            at: at(90)?,
            kind: Some(AssistantWatchDecisionKind::Answer),
            reason: Some("The build failed.".into()),
            missing: None,
            outcome: AssistantWatchDecisionOutcome::Entered,
            next_not_before: Some(at(990)?),
        })
    }

    fn switched() -> TestResult<AssistantWatchDecisionsStatus> {
        Ok(AssistantWatchDecisionsStatus {
            switch: Some(AssistantWatchDecisionsSwitch {
                limits: LIMITS,
                time_zone: "Europe/Berlin".into(),
                since: at(10)?,
                used_today: Some(1),
                waits_for: Some(AssistantWatchDecisionsWait::QuietHours),
            }),
            recent: vec![decision()?],
        })
    }

    #[test]
    fn the_status_of_decisions_is_exact_and_readable_while_off() -> TestResult {
        let request = ask(AssistantWatchDecisionsAction::Status {})?;
        assert!(!request.action.writes());
        let told = |status| told(&request, AssistantWatchDecisionsResult::Status { status });
        let answer = told(switched()?)?;
        round(&request)?;
        round(&answer)?;
        strict(&request, &["", "/action", "/action/action"])?;
        strict(
            &answer,
            &[
                "",
                "/result",
                "/result/result",
                "/result/result/status",
                "/result/result/status/switch",
                "/result/result/status/switch/limits",
                "/result/result/status/recent/0",
            ],
        )?;
        bindings(&answer, |value: Value| {
            serde_json::from_value::<AssistantWatchesReply>(value)
                .is_ok_and(|reply| reply.validate_for(&request).is_ok())
        })?;

        let mut off = switched()?;
        off.switch = None;
        let off = told(off)?;
        off.validate_for(&request)?;
        round(&off)?;
        assert!(serde_json::to_value(&off)?["result"]["result"]["status"]["switch"].is_null());

        // Unknown use stays absent and is not zero.
        let mut unknown = switched()?;
        let mut unused = unknown.clone();
        if let (Some(left), Some(right)) = (&mut unknown.switch, &mut unused.switch) {
            left.used_today = None;
            right.used_today = Some(0);
        }
        assert!(unknown != unused);
        let text = serde_json::to_string(&unknown)?;
        assert!(!text.contains("used_today"));
        assert!(serde_json::to_string(&unused)?.contains("\"used_today\":0"));
        told(unknown)?.validate_for(&request)?;
        Ok(())
    }

    #[test]
    fn a_decision_names_its_kind_and_outcome_together() -> TestResult {
        use AssistantWatchDecisionKind as K;
        use AssistantWatchDecisionMissing as M;
        use AssistantWatchDecisionOutcome as O;
        let request = ask(AssistantWatchDecisionsAction::Status {})?;
        for (kind, reason, missing, outcome, valid) in [
            (None, None, None, O::Asking, true),
            (None, None, None, O::Interrupted, true),
            (None, None, None, O::Entered, false),
            (None, Some("Why"), None, O::Asking, false),
            (Some(K::Ask), None, None, O::Interrupted, false),
            (Some(K::Plan), Some("Why"), None, O::Pending, true),
            (Some(K::Plan), Some("Why"), None, O::Nothing, false),
            (Some(K::Delegate), None, None, O::Proposed, true),
            (Some(K::Observe), Some("Why"), None, O::Nothing, true),
            (Some(K::Wait), Some("Why"), None, O::Dropped, false),
            (Some(K::Wait), None, Some(M::Timeout), O::Nothing, true),
            (
                Some(K::Wait),
                Some("Why"),
                Some(M::Timeout),
                O::Nothing,
                false,
            ),
            (Some(K::Observe), None, Some(M::NoAnswer), O::Nothing, false),
            (Some(K::Ask), Some("a\nb"), None, O::Entered, false),
        ] {
            let mut status = switched()?;
            status.recent = vec![AssistantWatchDecisionRow {
                kind,
                reason: reason.map(str::to_owned),
                missing,
                outcome,
                ..decision()?
            }];
            let answer = told(&request, AssistantWatchDecisionsResult::Status { status })?;
            assert_eq!(answer.validate_for(&request).is_ok(), valid, "{outcome:?}");
        }
        let mut late = switched()?;
        late.recent[0].at = at(101)?;
        let mut long = switched()?;
        long.recent = vec![decision()?; ASSISTANT_WATCH_DECISIONS_SHOWN + 1];
        let mut future = switched()?;
        let mut many = switched()?;
        if let (Some(future), Some(many)) = (&mut future.switch, &mut many.switch) {
            future.since = at(101)?;
            many.used_today = Some(ASSISTANT_WATCH_DECISIONS_PER_DAY + 1);
        }
        for status in [late, long, future, many] {
            let answer = told(&request, AssistantWatchDecisionsResult::Status { status })?;
            assert!(answer.validate_for(&request).is_err());
        }
        Ok(())
    }

    fn sources(node: Option<NodeId>) -> TestResult<Vec<AssistantWatchSource>> {
        Ok(vec![
            AssistantWatchSource::Session {
                node: node.clone(),
                session: "one".try_into()?,
            },
            AssistantWatchSource::Job {
                node: node.clone(),
                job: "job".try_into()?,
            },
            AssistantWatchSource::Project {
                node: node.clone(),
                project: "app".into(),
            },
            AssistantWatchSource::Goal {
                node,
                goal: "goal".into(),
            },
        ])
    }

    #[test]
    fn a_source_tells_its_node_and_whether_it_can_be_elsewhere() -> TestResult {
        let other = NodeId::try_from_str("other")?;
        for node in [None, Some(other.clone())] {
            let found = sources(node.clone())?;
            assert!(found.iter().all(|source| source.node() == node.as_ref()));
            let offered = found.iter().map(AssistantWatchSource::elsewhere);
            assert_eq!(offered.collect::<Vec<_>>(), [true, true, false, false]);
        }
        let node = AssistantWatchSource::Node {
            node: other.clone(),
        };
        assert!(node.node() == Some(&other) && node.elsewhere());
        for source in [
            AssistantWatchSource::Work { work: "job".into() },
            AssistantWatchSource::Approvals,
        ] {
            assert!(source.node().is_none() && !source.elsewhere());
        }
        Ok(())
    }

    #[test]
    fn a_refusal_names_its_reason_without_breaking_an_older_peer() -> TestResult {
        use AssistantWatchRefusal as Why;

        /// The shape before the reason existed.
        #[derive(Deserialize)]
        #[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
        enum Older {
            Protected,
        }

        let plain = "{\"kind\":\"protected\"}";
        let none = AssistantWatchesResult::Protected { reason: None };
        assert!(serde_json::from_str::<AssistantWatchesResult>(plain)? == none);
        assert_eq!(serde_json::to_string(&none)?, plain);
        for (reason, word) in [
            (Why::NotConnected, "not_connected"),
            (Why::NotReachable, "not_reachable"),
            (Why::NoRight, "no_right"),
            (Why::NotOffered, "not_offered"),
        ] {
            let result = AssistantWatchesResult::Protected {
                reason: Some(reason),
            };
            round(&result)?;
            let value = serde_json::to_value(&result)?;
            assert_eq!(value["reason"], word);
            let Older::Protected = serde_json::from_value(value)?;
        }
        let newer = "{\"kind\":\"protected\",\"reason\":\"asleep\"}";
        let unknown = AssistantWatchesResult::Protected {
            reason: Some(Why::Unknown),
        };
        assert!(serde_json::from_str::<AssistantWatchesResult>(newer)? == unknown);
        Ok(())
    }

    #[test]
    fn only_a_new_watch_of_another_server_is_refused_with_a_reason() -> TestResult {
        let created = |source: AssistantWatchSource| -> TestResult<AssistantWatchChange> {
            let mut change = create()?;
            if let AssistantWatchChange::Create { source: old, .. } = &mut change {
                *old = source;
            }
            Ok(change)
        };
        let job = |node: Option<&str>| -> TestResult<AssistantWatchSource> {
            Ok(AssistantWatchSource::Job {
                node: node.map(NodeId::try_from_str).transpose()?,
                job: "job".try_into()?,
            })
        };
        let remove = AssistantWatchChange::Remove {
            id: "build".into(),
            expected: 1,
        };
        for (change, allowed) in [
            (created(job(Some("other"))?)?, true),
            (created(job(None)?)?, false),
            (remove, false),
        ] {
            for request in [
                select(AssistantWatchesAction::Preview {
                    change: change.clone(),
                })?,
                apply(change, 150)?,
            ] {
                let refused = |reason| -> TestResult<bool> {
                    let result = AssistantWatchesResult::Protected { reason };
                    Ok(reply(&request, result)?.validate_for(&request).is_ok())
                };
                assert!(refused(None)?);
                assert_eq!(refused(Some(AssistantWatchRefusal::NoRight))?, allowed);
            }
        }
        Ok(())
    }

    #[test]
    fn decisions_never_meet_a_peer_that_did_not_ask() -> TestResult {
        let page = select(list())?;
        let status = ask(AssistantWatchDecisionsAction::Status {})?;
        let preview = ask(AssistantWatchDecisionsAction::Preview { change: on(LIMITS) })?;
        let answer = AssistantWatchDecisionsResult::Status {
            status: switched()?,
        };
        assert!(told(&page, answer).is_ok_and(|reply| reply.validate_for(&page).is_err()));
        let rows = || -> TestResult<AssistantWatchesResult> {
            Ok(AssistantWatchesResult::Page {
                rows: vec![row("build")?],
                next: None,
                total: Some(1),
            })
        };
        assert!(reply(&status, rows()?)?.validate_for(&status).is_err());
        for outer in [
            AssistantWatchesResult::Conflict,
            AssistantWatchesResult::Protected { reason: None },
            AssistantWatchesResult::LimitReached,
        ] {
            assert!(reply(&preview, outer)?.validate_for(&preview).is_err());
        }
        let refused = told(&status, AssistantWatchDecisionsResult::Conflict {})?;
        assert!(refused.validate_for(&status).is_err());

        // The answers which an older peer knows kept every key.
        let keys = |value: &Value| -> TestResult<Vec<String>> {
            let object = value.as_object().ok_or("object")?;
            Ok(object.keys().cloned().collect())
        };
        let shown = serde_json::to_value(reply(&page, rows()?)?)?;
        let mut found = keys(&shown["result"])?;
        found.sort();
        assert_eq!(found, ["kind", "rows", "total"]);
        let mut found = keys(&shown["result"]["rows"][0])?;
        found.sort();
        assert_eq!(
            found,
            [
                "events",
                "expires_at",
                "freshness",
                "id",
                "label",
                "predicate",
                "revision",
                "source",
                "status"
            ]
        );
        let review = serde_json::to_value(AssistantWatchesResult::Review {
            review: "cd".repeat(32),
            review_until: at(150)?,
            label: None,
        })?;
        let mut found = keys(&review)?;
        found.sort();
        assert_eq!(found, ["kind", "review", "review_until"]);
        Ok(())
    }

    #[test]
    fn a_switch_needs_bounded_limits_and_its_own_review() -> TestResult {
        let daily = |per_day| AssistantWatchDecisionLimits { per_day, ..LIMITS };
        for (limits, valid) in [
            (daily(4), true),
            (daily(0), false),
            (daily(24), true),
            (daily(25), false),
            (
                AssistantWatchDecisionLimits {
                    quiet_until_minute: LIMITS.quiet_from_minute,
                    ..LIMITS
                },
                false,
            ),
            (
                AssistantWatchDecisionLimits {
                    quiet_until_minute: 1440,
                    ..LIMITS
                },
                false,
            ),
        ] {
            let request = ask(AssistantWatchDecisionsAction::Preview { change: on(limits) })?;
            assert_eq!(request.validate().is_ok(), valid);
        }
        let preview = ask(AssistantWatchDecisionsAction::Preview { change: on(LIMITS) })?;
        for (mut request, valid) in [
            (ask(AssistantWatchDecisionsAction::Status {})?, true),
            (preview.clone(), false),
            (switch(AssistantWatchDecisionsChange::Off {})?, false),
        ] {
            request.sharing_revision = None;
            assert_eq!(request.validate().is_ok(), valid);
        }

        let off = ask(AssistantWatchDecisionsAction::Preview {
            change: AssistantWatchDecisionsChange::Off {},
        })?;
        let terms = || AssistantWatchDecisionsTerms {
            time_zone: "UTC".into(),
            model: AssistantModelChoice {
                provider: "provider".into(),
                model: "model".into(),
                effort: None,
            },
        };
        for (request, until, terms, valid) in [
            (&preview, 190, Some(terms()), true),
            (&preview, 191, Some(terms()), false),
            (&preview, 100, Some(terms()), false),
            (&preview, 190, None, false),
            (&off, 190, None, true),
            (&off, 190, Some(terms()), false),
        ] {
            let answer = told(
                request,
                AssistantWatchDecisionsResult::Review {
                    review: "cd".repeat(32),
                    review_until: at(until)?,
                    terms,
                },
            )?;
            round(&answer)?;
            assert_eq!(answer.validate_for(request).is_ok(), valid);
        }
        Ok(())
    }

    #[test]
    fn an_applied_switch_matches_its_change() -> TestResult {
        let applied = |status| AssistantWatchDecisionsResult::Applied { status };
        let set = switch(on(LIMITS))?;
        assert!(set.action.writes());
        strict(
            &set,
            &[
                "/action/action",
                "/action/action/change",
                "/action/action/change/limits",
            ],
        )?;
        let mut answer = told(&set, applied(switched()?))?;
        answer.validate_for(&set)?;
        answer.writable = false;
        assert!(answer.validate_for(&set).is_err());

        let mut off = switched()?;
        off.switch = None;
        let unset = switch(AssistantWatchDecisionsChange::Off {})?;
        for (request, status) in [(&set, off.clone()), (&unset, switched()?)] {
            let answer = told(request, applied(status))?;
            assert!(answer.validate_for(request).is_err());
        }
        let mut other = switched()?;
        let mut foreign = switched()?;
        if let (Some(other), Some(foreign)) = (&mut other.switch, &mut foreign.switch) {
            other.limits.per_day = 5;
            foreign.waits_for = Some(AssistantWatchDecisionsWait::AnotherDevice);
        }
        for wrong in [other, foreign] {
            assert!(told(&set, applied(wrong))?.validate_for(&set).is_err());
        }

        told(&unset, applied(off))?.validate_for(&unset)?;
        for refusal in [
            AssistantWatchDecisionsResult::Conflict {},
            AssistantWatchDecisionsResult::Protected {},
        ] {
            told(&unset, refusal)?.validate_for(&unset)?;
        }
        Ok(())
    }

    #[test]
    fn a_full_status_of_decisions_fits_one_message() -> TestResult {
        let action = AssistantWatchesAction::Decisions {
            action: AssistantWatchDecisionsAction::Status {},
        };
        let request: AssistantWatchesRequest =
            serde_json::from_value(wide(request(Some(7), &action)))?;
        let mut status = switched()?;
        status.recent = vec![
            AssistantWatchDecisionRow {
                watch: "w".repeat(80),
                reason: Some("\"".repeat(256)),
                ..decision()?
            };
            ASSISTANT_WATCH_DECISIONS_SHOWN
        ];
        let answer = told(&request, AssistantWatchDecisionsResult::Status { status })?;
        answer.validate_for(&request)?;
        fits(&answer)
    }
}
