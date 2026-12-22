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
//!    without a reason.
//! 6. Only this coordinator is served now. A `node` naming another node and
//!    the source `Node` are `Protected` until sessions of other nodes can be
//!    observed and their presence can be read.
//! 7. Source IDs: `Session` is the ID of a hosted session. `Project` is the
//!    `project_key` of a session or project row, only for a trusted folder.
//!    `Job` is the ID of a stored job. `Goal` is the goal ID of a driven goal.
//!    `Work` is a handle of the work list, only of jobs and cycles. Schedules
//!    and their runs already reach the inbox themselves. `Approvals` is the
//!    work of this assistant which waits for a decision.
//! 8. Events: `Waiting` needs an input or an approval. `Completed` means that
//!    a job, goal or work was reported finished. For a session it only means
//!    that it stopped working and is ready, never that its turn succeeded.
//!    `Failed` includes a timeout. `Blocked` cannot continue by itself, also a
//!    session interrupted by a restart of the host. `Stale` is an unknown
//!    outcome or a source which was not verified for 10 minutes. `Unreachable`
//!    is a source which could not be read for at least 60 seconds after it had
//!    been read. Cancelled work gives no event. The field `Title` exists only
//!    for `Session` and `Project`, otherwise the watch is `Protected`.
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

use std::{
    collections::HashSet,
    num::{NonZeroU16, NonZeroU64},
};

use harw_types::{NodeId, SessionId, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
    AssistantInstanceRef, DefinitionRef, UiaProtocolError,
    notices::{cursor, label, page, reviewable, token, unique},
    scope_id,
    work_list::work_handle,
    workbench::id_valid,
};

pub const ASSISTANT_WATCHES_PAGE: u8 = 16;
pub const ASSISTANT_MAX_WATCHES: usize = 32;
pub const ASSISTANT_WATCH_MIN_POLL_SECS: u32 = 60;
const MAX_POLL_SECS: u32 = 86_400;
const HORIZON_HOURS: i64 = 366 * 24;

/// What is watched. Without a node this is the coordinator.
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
}

impl AssistantWatchesAction {
    #[must_use]
    pub fn writes(&self) -> bool {
        matches!(self, Self::Apply { .. })
    }
}

#[derive(Clone, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssistantWatchesRequest {
    pub instance: AssistantInstanceRef,
    pub definition: DefinitionRef,
    pub config_revision: NonZeroU64,
    pub grant_revision: NonZeroU64,
    /// Obtain the local owner's sharing revision on the first page, then bind
    /// it to each further page and change.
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
        };
        valid.then_some(()).ok_or(UiaProtocolError::Capabilities)
    }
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
    Protected,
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
            (A::Preview { .. } | A::Apply { .. }, R::Conflict | R::Protected) => true,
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
}
