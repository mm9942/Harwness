//! Sources the assistant keeps an eye on. A draft is plain data that travels
//! inside the offered commands. It carries no right, and only the driver turns
//! it into a change that the host previews first.

use super::super::Command;
use super::Domain;
use crate::i18n::{tr, tr_for};
use harw_config::UiLanguage;
pub use harw_protocol::uia::AssistantWatchDecisionLimits as Limits;
use harw_protocol::uia::{
    AssistantWatchChange, AssistantWatchDecisionKind as Decided,
    AssistantWatchDecisionMissing as Missing, AssistantWatchDecisionOutcome as Outcome,
    AssistantWatchDecisionsChange as Switch, AssistantWatchDecisionsWait as Wait,
    AssistantWatchEvent as Event, AssistantWatchField as Field,
    AssistantWatchFreshness as Freshness, AssistantWatchGapReason as GapReason,
    AssistantWatchPredicate as Predicate, AssistantWatchRefusal as Refusal,
    AssistantWatchSource as Source, AssistantWatchStatus as Status,
};
use harw_types::{NodeId, SessionId, WorkId};
use jiff::Timestamp;
use std::num::NonZeroU16;
use zeroize::Zeroizing;

const SCOPE_BYTES: usize = 192;
const JOB_BYTES: usize = 128;
const GOAL_BYTES: usize = 80;
/// Two times with a hyphen and a few spaces.
const QUIET_BYTES: usize = 16;
/// Usual pause between two checks for a change.
const POLL_SECONDS: u32 = 300;

/// What the form of the decisions starts with: 4 a day, quiet from 22:00 to
/// 08:00.
pub const USUAL_LIMITS: Limits = Limits {
    per_day: 4,
    quiet_from_minute: 22 * 60,
    quiet_until_minute: 8 * 60,
};

/// Typed inputs of this function. The driver checks each one against its
/// live selection. An empty review reads the current release first.
#[derive(Clone)]
pub enum Action {
    Open,
    Page {
        after: Option<String>,
        review: String,
    },
    /// Local choice of what a new watch looks at.
    New {
        review: String,
    },
    /// Entries of the job list to choose from.
    Jobs {
        after: Option<String>,
        review: String,
    },
    /// A draft stays local.
    Form {
        draft: Box<Draft>,
        review: String,
    },
    Preview {
        wanted: Box<Wanted>,
        /// Words for the source of the change.
        about: Option<String>,
        /// To return to if the host refuses it.
        draft: Option<Box<Draft>>,
        review: String,
    },
    /// Sends exactly the previewed change once.
    Apply {
        change: Box<AssistantWatchChange>,
        draft: Option<Box<Draft>>,
        approval: String,
        until: Timestamp,
        review: String,
    },
    /// Local form for the decisions after an event. Nothing is switched yet.
    Limits {
        limits: Limits,
        review: String,
    },
    /// Asks the host what this switch means.
    PreviewSwitch {
        change: Switch,
        review: String,
    },
    /// Sends exactly the previewed switch once.
    ApplySwitch {
        change: Switch,
        approval: String,
        until: Timestamp,
        review: String,
    },
}

/// Name in the access menu.
#[must_use]
pub fn title(language: UiLanguage) -> &'static str {
    tr_for(language, "uia_watches.title", "Watches")
}

/// Local minutes after midnight as `HH:MM`.
#[must_use]
pub fn clock(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

/// Exactly `HH:MM` before midnight, otherwise None.
#[must_use]
pub fn minute(text: &str) -> Option<u16> {
    let &[hour_tens, hour_ones, b':', tens, ones] = text.as_bytes() else {
        return None;
    };
    let number = |tens: u8, ones: u8| {
        (tens.is_ascii_digit() && ones.is_ascii_digit())
            .then(|| u16::from(tens - b'0') * 10 + u16::from(ones - b'0'))
    };
    let (hour, minute) = (number(hour_tens, hour_ones)?, number(tens, ones)?);
    (hour < 24 && minute < 60).then_some(hour * 60 + minute)
}

/// A change before the driver gives it a name and an exact end.
#[derive(Clone)]
pub enum Wanted {
    Create {
        source: Source,
        predicate: Predicate,
        end: End,
        max_events: Option<NonZeroU16>,
    },
    Remove {
        id: String,
        expected: u64,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum End {
    /// Counts from the clock of the host.
    Days(u16),
    At(Timestamp),
}

/// A new watch that was not checked yet.
#[derive(Clone)]
pub struct Draft {
    pub source: Source,
    /// Title of an entry chosen from the job list.
    pub about: Option<String>,
    pub predicate: Predicate,
    pub days: u16,
    /// Report once, then stop.
    pub once: bool,
}

/// What the host accepts for this source.
#[must_use]
pub const fn events(source: &Source) -> &'static [Event] {
    match source {
        Source::Approvals => &[Event::Waiting],
        Source::Node { .. } => &[Event::Unreachable, Event::Available],
        _ => &[
            Event::Waiting,
            Event::Completed,
            Event::Failed,
            Event::Blocked,
            Event::Stale,
            Event::Unreachable,
        ],
    }
}

/// The host reads a title only from a session or project.
#[must_use]
pub const fn compared(source: &Source) -> &'static [Field] {
    match source {
        Source::Session { .. } | Source::Project { .. } => &[Field::State, Field::Title],
        Source::Job { .. } | Source::Goal { .. } | Source::Work { .. } => &[Field::State],
        Source::Approvals | Source::Node { .. } => &[],
    }
}

/// Only these sources have a state to compare.
#[must_use]
pub const fn comparable(source: &Source) -> bool {
    !matches!(source, Source::Approvals | Source::Node { .. })
}

fn usual(source: &Source) -> Predicate {
    let on = if comparable(source) {
        vec![Event::Waiting, Event::Completed, Event::Failed]
    } else {
        events(source).to_vec()
    };
    Predicate::Events { on }
}

/// Adds or removes one entry in the order of `known`. The last one stays.
fn toggled<T: Copy + PartialEq>(known: &[T], chosen: &[T], item: T) -> Option<Vec<T>> {
    let next: Vec<_> = known
        .iter()
        .copied()
        .filter(|entry| chosen.contains(entry) != (*entry == item))
        .collect();
    (!next.is_empty()).then_some(next)
}

impl Draft {
    #[must_use]
    pub fn new(source: Source, about: Option<String>) -> Self {
        Self {
            predicate: usual(&source),
            source,
            about,
            days: 7,
            once: true,
        }
    }

    #[must_use]
    pub fn with(&self, predicate: Predicate) -> Self {
        Self {
            predicate,
            ..self.clone()
        }
    }

    /// None if this source has no such event or nothing would remain.
    #[must_use]
    pub fn with_event(&self, event: Event) -> Option<Self> {
        let known = events(&self.source);
        match &self.predicate {
            Predicate::Events { on } if known.contains(&event) => {
                toggled(known, on, event).map(|on| self.with(Predicate::Events { on }))
            }
            _ => None,
        }
    }

    #[must_use]
    pub fn with_field(&self, field: Field) -> Option<Self> {
        match &self.predicate {
            Predicate::Change {
                fields,
                poll_seconds,
            } if compared(&self.source).contains(&field) => {
                toggled(compared(&self.source), fields, field).map(|fields| {
                    self.with(Predicate::Change {
                        fields,
                        poll_seconds: *poll_seconds,
                    })
                })
            }
            _ => None,
        }
    }

    /// From events to a regular check for changes, or back.
    #[must_use]
    pub fn switched(&self) -> Option<Self> {
        comparable(&self.source).then(|| {
            self.with(match self.predicate {
                Predicate::Events { .. } => Predicate::Change {
                    fields: vec![Field::State],
                    poll_seconds: POLL_SECONDS,
                },
                Predicate::Change { .. } => usual(&self.source),
            })
        })
    }

    #[must_use]
    pub fn wanted(&self) -> Wanted {
        Wanted::Create {
            source: self.source.clone(),
            predicate: self.predicate.clone(),
            end: End::Days(self.days),
            max_events: self.once.then_some(NonZeroU16::MIN),
        }
    }
}

/// Sources that the owner names by an ID.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Target {
    Session,
    Project,
    Job,
    Goal,
    Node,
}

fn scope(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty() && text.len() <= SCOPE_BYTES && !text.chars().any(char::is_control))
        .then(|| text.to_owned())
}

fn handle(text: &str, bytes: usize) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()
        && text.len() <= bytes
        && text
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')))
    .then(|| text.to_owned())
}

impl Target {
    /// None if the host would not accept this ID. On another node only a
    /// session or job can be watched.
    #[must_use]
    pub fn source(self, node: Option<NodeId>, text: &str) -> Option<Source> {
        if node.is_some() && !matches!(self, Self::Session | Self::Job) {
            return None;
        }
        Some(match self {
            Self::Session => Source::Session {
                node,
                session: SessionId::try_from(scope(text)?).ok()?,
            },
            Self::Project => Source::Project {
                node,
                project: scope(text)?,
            },
            Self::Job => Source::Job {
                node,
                job: WorkId::try_from(handle(text, JOB_BYTES)?).ok()?,
            },
            Self::Goal => Source::Goal {
                node,
                goal: handle(text, GOAL_BYTES)
                    .filter(|goal| goal.starts_with(|ch: char| ch.is_ascii_alphanumeric()))?,
            },
            Self::Node if node.is_none() => Source::Node {
                node: NodeId::try_from(scope(text)?).ok()?,
            },
            Self::Node => return None,
        })
    }

    /// Kind, node and ID of a source that can be on another node.
    #[must_use]
    pub fn split(source: &Source) -> Option<(Self, Option<&NodeId>, &str)> {
        match source {
            Source::Session { node, session } => {
                Some((Self::Session, node.as_ref(), session.as_str()))
            }
            Source::Project { node, project } => {
                Some((Self::Project, node.as_ref(), project.as_str()))
            }
            Source::Job { node, job } => Some((Self::Job, node.as_ref(), job.as_str())),
            Source::Goal { node, goal } => Some((Self::Goal, node.as_ref(), goal.as_str())),
            Source::Work { .. } | Source::Approvals | Source::Node { .. } => None,
        }
    }
}

#[derive(Clone)]
enum Entry {
    Source(Target),
    /// The node of a draft.
    Node(Box<Draft>),
    /// The quiet time of the decisions.
    Quiet(Limits),
}

/// Editor for one ID of a draft or for the quiet time of the decisions.
#[derive(Clone)]
pub struct Input {
    entry: Entry,
    review: String,
}

impl Input {
    #[must_use]
    pub fn source(target: Target, review: String) -> Self {
        Self {
            entry: Entry::Source(target),
            review,
        }
    }

    #[must_use]
    pub fn node(draft: Draft, review: String) -> Self {
        Self {
            entry: Entry::Node(Box::new(draft)),
            review,
        }
    }

    #[must_use]
    pub fn quiet(limits: Limits, review: String) -> Self {
        Self {
            entry: Entry::Quiet(limits),
            review,
        }
    }

    pub(in super::super) fn prompt(&self) -> &'static str {
        tr(
            "uia_watches.input_line",
            "Single line · Enter Keep in the draft",
        )
    }

    pub(in super::super) const fn limit(&self) -> usize {
        match self.entry {
            Entry::Source(Target::Job) => JOB_BYTES,
            Entry::Source(Target::Goal) => GOAL_BYTES,
            Entry::Source(Target::Session | Target::Project | Target::Node) | Entry::Node(_) => {
                SCOPE_BYTES
            }
            Entry::Quiet(_) => QUIET_BYTES,
        }
    }

    pub(in super::super) fn open(&mut self, draft: &mut Zeroizing<String>) -> String {
        let (heading, hint) = match &self.entry {
            Entry::Source(target) => {
                *draft = Zeroizing::new(String::new());
                let (key, english) = target_text(*target);
                (
                    tr(key, english),
                    tr("uia_watches.hint_id", "ID of the source"),
                )
            }
            Entry::Node(form) => {
                let node = Target::split(&form.source).and_then(|(_, node, _)| node);
                let known = node.map_or("", NodeId::as_str);
                *draft = Zeroizing::new(known.to_owned());
                (
                    tr("uia_watches.kind_node", "Node"),
                    tr(
                        "uia_watches.hint_node",
                        "ID of the node. An empty entry means the coordinator.",
                    ),
                )
            }
            Entry::Quiet(limits) => {
                *draft = Zeroizing::new(format!(
                    "{}-{}",
                    clock(limits.quiet_from_minute),
                    clock(limits.quiet_until_minute)
                ));
                (
                    tr("uia_watches.decisions_set_quiet", "Set the quiet time"),
                    tr(
                        "uia_watches.decisions_hint_quiet",
                        "Start and end, for example 22:00-08:00",
                    ),
                )
            }
        };
        format!("{heading}\n{hint}")
    }

    /// None keeps the editor open, so nothing the owner wrote is lost.
    pub(in super::super) fn finish(&self, draft: &str) -> Option<Command> {
        let form = match &self.entry {
            Entry::Source(target) => Draft::new(target.source(None, draft)?, None),
            Entry::Node(form) => {
                let node = if draft.trim().is_empty() {
                    None
                } else {
                    Some(NodeId::try_from(scope(draft)?).ok()?)
                };
                let (target, _, id) = Target::split(&form.source)?;
                Draft {
                    source: target.source(node, id)?,
                    ..(**form).clone()
                }
            }
            Entry::Quiet(limits) => {
                let (from, until) = draft.split_once('-')?;
                let (from, until) = (minute(from.trim())?, minute(until.trim())?);
                let limits = Limits {
                    quiet_from_minute: from,
                    quiet_until_minute: until,
                    ..*limits
                };
                return (from != until).then(|| {
                    Command::Domain(Domain::Watches(Action::Limits {
                        limits,
                        review: self.review.clone(),
                    }))
                });
            }
        };
        Some(Command::Domain(Domain::Watches(Action::Form {
            draft: Box::new(form),
            review: self.review.clone(),
        })))
    }
}

const fn target_text(target: Target) -> (&'static str, &'static str) {
    match target {
        Target::Session => ("uia_watches.kind_session", "Session"),
        Target::Project => ("uia_watches.kind_project", "Project"),
        Target::Job => ("uia_watches.kind_job", "Job"),
        Target::Goal => ("uia_watches.kind_goal", "Goal"),
        Target::Node => ("uia_watches.kind_node", "Node"),
    }
}

#[must_use]
pub fn target(language: UiLanguage, target: Target) -> &'static str {
    let (key, english) = target_text(target);
    tr_for(language, key, english)
}

/// The kind of a source. The handle of a job list entry is never shown.
#[must_use]
pub fn kind(language: UiLanguage, source: &Source) -> &'static str {
    let (key, english) = match source {
        Source::Session { .. } => target_text(Target::Session),
        Source::Project { .. } => target_text(Target::Project),
        Source::Job { .. } => target_text(Target::Job),
        Source::Goal { .. } => target_text(Target::Goal),
        Source::Node { .. } => target_text(Target::Node),
        Source::Work { .. } => ("uia_watches.kind_work", "Entry from the job list"),
        Source::Approvals => (
            "uia_watches.kind_approvals",
            "Pending approvals of this assistant",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn event(language: UiLanguage, event: Event) -> &'static str {
    let (key, english) = match event {
        Event::Waiting => (
            "uia_watches.event_waiting",
            "waiting for an input or approval",
        ),
        Event::Completed => ("uia_watches.event_completed", "completed"),
        Event::Failed => ("uia_watches.event_failed", "failed"),
        Event::Blocked => ("uia_watches.event_blocked", "blocked"),
        Event::Stale => ("uia_watches.event_stale", "no longer current"),
        Event::Unreachable => ("uia_watches.event_unreachable", "unreachable"),
        Event::Available => ("uia_watches.event_available", "reachable again"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn field(language: UiLanguage, field: Field) -> &'static str {
    let (key, english) = match field {
        Field::State => ("uia_watches.field_state", "state"),
        Field::Title => ("uia_watches.field_title", "title"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn status(language: UiLanguage, status: Status) -> &'static str {
    let (key, english) = match status {
        Status::Active => ("uia_watches.status_active", "Active"),
        Status::Expired => ("uia_watches.status_expired", "Expired"),
        Status::Finished => ("uia_watches.status_finished", "Finished"),
        Status::AccessLost => (
            "uia_watches.access_lost",
            "You no longer have access to this source. The watch has stopped.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn freshness(language: UiLanguage, freshness: Freshness) -> &'static str {
    let (key, english) = match freshness {
        Freshness::Unverified => ("uia_watches.fresh_unverified", "not verified yet"),
        Freshness::Fresh => ("uia_watches.fresh_current", "up to date"),
        Freshness::Stale => ("uia_watches.fresh_stale", "out of date"),
        Freshness::Unreachable => ("uia_watches.fresh_unreachable", "source not reachable"),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn gap(language: UiLanguage, reason: GapReason) -> &'static str {
    let (key, english) = match reason {
        GapReason::CursorLost => ("uia_watches.gap_lost", "Position lost"),
        GapReason::CursorReset => ("uia_watches.gap_reset", "Position reset"),
        GapReason::SourceUnavailable => ("uia_watches.gap_unavailable", "Source unavailable"),
    };
    tr_for(language, key, english)
}

/// Why a source on another server was refused.
#[must_use]
pub fn refused(language: UiLanguage, why: Refusal) -> &'static str {
    let (key, english) = match why {
        Refusal::NotConnected => (
            "uia_watches.refused_not_connected",
            "This computer has no protected connection of its own to that server. Nothing was changed.",
        ),
        Refusal::NotReachable => (
            "uia_watches.refused_not_reachable",
            "That server did not answer. Nothing is known about the source. Nothing was changed.",
        ),
        Refusal::NoRight => (
            "uia_watches.refused_no_right",
            "That server does not let this assistant see such a source. Nothing was changed.",
        ),
        Refusal::NotOffered => (
            "uia_watches.refused_not_offered",
            "This kind cannot be watched on that server. Nothing was changed.",
        ),
        Refusal::Unknown => (
            "uia_watches.refused_unknown",
            "That server refused the watch for a reason this version does not know. Nothing was changed.",
        ),
    };
    tr_for(language, key, english)
}

/// Why the assistant decides nothing now.
#[must_use]
pub fn wait(language: UiLanguage, wait: Wait) -> &'static str {
    let (key, english) = match wait {
        Wait::AnotherDevice => (
            "uia_watches.wait_another_device",
            "switched on by another device",
        ),
        Wait::OwnerChanged => (
            "uia_watches.wait_owner_changed",
            "this device or the assistant was set up again",
        ),
        Wait::HostedElsewhere => (
            "uia_watches.wait_hosted_elsewhere",
            "the assistant runs on another server",
        ),
        Wait::Paused => ("uia_watches.wait_paused", "the assistant is paused"),
        Wait::Policy => (
            "uia_watches.wait_policy",
            "the background rules do not allow it",
        ),
        Wait::QuietHours => ("uia_watches.wait_quiet", "it is quiet time"),
        Wait::NewWorkPaused => ("uia_watches.wait_new_work", "new work is paused"),
        Wait::Access => (
            "uia_watches.wait_access",
            "the release for the watches is missing",
        ),
        Wait::ModelChanged => (
            "uia_watches.wait_model",
            "the model has changed, switch it on again",
        ),
        Wait::DailyLimit => ("uia_watches.wait_limit", "the daily limit is reached"),
        Wait::Unknown => (
            "uia_watches.wait_unknown",
            "the reason is not known right now",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn decision(language: UiLanguage, decided: Decided) -> &'static str {
    let (key, english) = match decided {
        Decided::Observe => ("uia_watches.decided_observe", "Keep watching"),
        Decided::Answer => ("uia_watches.decided_answer", "Message to you"),
        Decided::Plan => ("uia_watches.decided_plan", "Suggested plan"),
        Decided::Delegate => ("uia_watches.decided_delegate", "Suggested task"),
        Decided::Ask => ("uia_watches.decided_ask", "Question to you"),
        Decided::Wait => ("uia_watches.decided_wait", "Wait"),
    };
    tr_for(language, key, english)
}

/// Why there was no usable answer of the model.
#[must_use]
pub fn missing(language: UiLanguage, missing: Missing) -> &'static str {
    let (key, english) = match missing {
        Missing::NotSent => ("uia_watches.missing_not_sent", "The request was not sent."),
        Missing::Timeout => (
            "uia_watches.missing_timeout",
            "The model did not answer in time.",
        ),
        Missing::NoAnswer => ("uia_watches.missing_no_answer", "The model gave no answer."),
        Missing::InvalidAnswer => (
            "uia_watches.missing_invalid",
            "The answer could not be used.",
        ),
    };
    tr_for(language, key, english)
}

#[must_use]
pub fn outcome(language: UiLanguage, outcome: Outcome) -> &'static str {
    let (key, english) = match outcome {
        Outcome::Asking => ("uia_watches.outcome_asking", "the model is being asked"),
        Outcome::Interrupted => (
            "uia_watches.outcome_interrupted",
            "unknown, the request is not repeated",
        ),
        Outcome::Pending => (
            "uia_watches.outcome_pending",
            "decided, not delivered to you yet",
        ),
        Outcome::Nothing => ("uia_watches.outcome_nothing", "nothing follows"),
        Outcome::Entered => ("uia_watches.outcome_entered", "in your inbox"),
        Outcome::Proposed => (
            "uia_watches.outcome_proposed",
            "waiting for you as a suggestion",
        ),
        Outcome::ListFull => (
            "uia_watches.outcome_list_full",
            "not suggested, too many suggestions are open",
        ),
        Outcome::Dropped => (
            "uia_watches.outcome_dropped",
            "dropped, the decisions no longer applied",
        ),
        Outcome::NotDelivered => (
            "uia_watches.outcome_not_delivered",
            "could not be delivered",
        ),
    };
    tr_for(language, key, english)
}

#[cfg(test)]
mod tests {
    use super::*;

    type TestResult = Result<(), &'static str>;

    const TARGETS: [Target; 5] = [
        Target::Session,
        Target::Project,
        Target::Job,
        Target::Goal,
        Target::Node,
    ];

    /// A key missing from the catalogs would silently stay English.
    #[test]
    fn every_word_of_the_host_is_translated() {
        let words = |language| {
            let mut words: Vec<&'static str> = Vec::new();
            words.extend(TARGETS.map(|item| target(language, item)));
            words.push(kind(language, &Source::Approvals));
            words.push(kind(
                language,
                &Source::Work {
                    work: "handle".into(),
                },
            ));
            words.extend(
                [
                    Event::Waiting,
                    Event::Completed,
                    Event::Failed,
                    Event::Blocked,
                    Event::Stale,
                    Event::Unreachable,
                    Event::Available,
                ]
                .map(|item| event(language, item)),
            );
            words.extend([Field::State, Field::Title].map(|item| field(language, item)));
            words.extend(
                [
                    Status::Active,
                    Status::Expired,
                    Status::Finished,
                    Status::AccessLost,
                ]
                .map(|item| status(language, item)),
            );
            words.extend(
                [
                    Freshness::Unverified,
                    Freshness::Fresh,
                    Freshness::Stale,
                    Freshness::Unreachable,
                ]
                .map(|item| freshness(language, item)),
            );
            words.extend(
                [
                    GapReason::CursorLost,
                    GapReason::CursorReset,
                    GapReason::SourceUnavailable,
                ]
                .map(|item| gap(language, item)),
            );
            words.extend(
                [
                    Refusal::NotConnected,
                    Refusal::NotReachable,
                    Refusal::NoRight,
                    Refusal::NotOffered,
                    Refusal::Unknown,
                ]
                .map(|item| refused(language, item)),
            );
            words.extend(
                [
                    Wait::AnotherDevice,
                    Wait::OwnerChanged,
                    Wait::HostedElsewhere,
                    Wait::Paused,
                    Wait::Policy,
                    Wait::QuietHours,
                    Wait::NewWorkPaused,
                    Wait::Access,
                    Wait::ModelChanged,
                    Wait::DailyLimit,
                    Wait::Unknown,
                ]
                .map(|item| wait(language, item)),
            );
            words.extend(
                [
                    Decided::Observe,
                    Decided::Answer,
                    Decided::Plan,
                    Decided::Delegate,
                    Decided::Ask,
                    Decided::Wait,
                ]
                .map(|item| decision(language, item)),
            );
            words.extend(
                [
                    Missing::NotSent,
                    Missing::Timeout,
                    Missing::NoAnswer,
                    Missing::InvalidAnswer,
                ]
                .map(|item| missing(language, item)),
            );
            words.extend(
                [
                    Outcome::Asking,
                    Outcome::Interrupted,
                    Outcome::Pending,
                    Outcome::Nothing,
                    Outcome::Entered,
                    Outcome::Proposed,
                    Outcome::ListFull,
                    Outcome::Dropped,
                    Outcome::NotDelivered,
                ]
                .map(|item| outcome(language, item)),
            );
            words
        };
        let english = words(UiLanguage::English);
        for (index, word) in english.iter().enumerate() {
            assert!(!english[..index].contains(word), "{word}");
        }
        for language in [UiLanguage::Japanese, UiLanguage::Hindi] {
            for (known, translated) in english.iter().zip(words(language)) {
                assert_ne!(*known, translated);
            }
        }
    }

    #[test]
    fn only_a_session_or_job_is_named_on_another_node() {
        let node = NodeId::try_from("laptop").ok();
        for target in [Target::Project, Target::Goal, Target::Node] {
            assert!(target.source(node.clone(), "x").is_none(), "{target:?}");
        }
        for target in [Target::Session, Target::Job] {
            assert!(target.source(node.clone(), "x").is_some(), "{target:?}");
        }
    }

    #[test]
    fn a_draft_only_offers_what_its_source_accepts() -> TestResult {
        let approvals = Draft::new(Source::Approvals, None);
        assert!(approvals.with_event(Event::Waiting).is_none());
        assert!(approvals.with_event(Event::Failed).is_none() && approvals.switched().is_none());
        let node = Target::Node.source(None, "laptop").ok_or("node")?;
        let node = Draft::new(node, None);
        assert!(node.switched().is_none() && node.with_event(Event::Completed).is_none());
        let one = node.with_event(Event::Available).ok_or("one event")?;
        assert!(
            matches!(&one.predicate, Predicate::Events { on } if on[..] == [Event::Unreachable])
        );
        assert!(one.with_event(Event::Unreachable).is_none());

        let job = Target::Job.source(None, "nightly").ok_or("job")?;
        let job = Draft::new(job, None);
        assert!(job.with_event(Event::Available).is_none());
        let more = job.with_event(Event::Blocked).ok_or("more")?;
        assert!(matches!(&more.predicate, Predicate::Events { on } if on.len() == 4));
        let polling = job.switched().ok_or("polling")?;
        assert!(polling.with_field(Field::State).is_none());
        assert!(polling.with_field(Field::Title).is_none());
        assert!(polling.switched().ok_or("events")?.predicate == job.predicate);

        let session = Target::Session.source(None, "s1").ok_or("session")?;
        let session = Draft::new(session, None);
        let polling = session.switched().ok_or("polling")?;
        let both = polling.with_field(Field::Title).ok_or("both")?;
        assert!(matches!(
            &both.predicate,
            Predicate::Change { fields, poll_seconds: POLL_SECONDS } if fields.len() == 2
        ));
        let back = both.switched().ok_or("events")?;
        assert!(back.predicate == session.predicate);
        assert!(matches!(
            back.wanted(),
            Wanted::Create { end: End::Days(7), max_events: Some(max), .. } if max.get() == 1
        ));
        Ok(())
    }

    #[test]
    fn an_editor_returns_to_the_draft_and_keeps_a_wrong_id() -> TestResult {
        for (target, wrong) in [
            (Target::Session, "two\nlines"),
            (Target::Project, " "),
            (Target::Job, "two words"),
            (Target::Goal, "-goal"),
            (Target::Node, ""),
        ] {
            let input = Input::source(target, "review".into());
            assert!(input.finish(wrong).is_none(), "{target:?}");
            assert!(input.finish(&"x".repeat(input.limit() + 1)).is_none());
            let Some(Command::Domain(Domain::Watches(Action::Form { draft, review }))) =
                input.finish("one")
            else {
                return Err("no draft");
            };
            assert_eq!(review, "review");
            assert!(
                target
                    .source(None, "one")
                    .is_some_and(|source| source == draft.source)
            );
        }
        let job = Target::Job.source(None, "nightly").ok_or("job")?;
        let mut draft = Draft::new(job, None);
        draft.once = false;
        for (typed, node) in [("laptop", Some("laptop")), (" ", None)] {
            let input = Input::node(draft.clone(), "review".into());
            let Some(Command::Domain(Domain::Watches(Action::Form { draft, .. }))) =
                input.finish(typed)
            else {
                return Err("no draft");
            };
            let (target, found, id) = Target::split(&draft.source).ok_or("no target")?;
            assert_eq!((target, id), (Target::Job, "nightly"));
            assert_eq!(found.map(NodeId::as_str), node);
            assert!(!draft.once);
        }
        assert!(
            Input::node(Draft::new(Source::Approvals, None), String::new())
                .finish("laptop")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn the_quiet_time_is_two_different_times_of_a_day() -> TestResult {
        for known in [0, 5, 8 * 60, 22 * 60, 23 * 60 + 59] {
            assert_eq!(minute(&clock(known)), Some(known));
        }
        assert!(USUAL_LIMITS.valid());
        let limits = Limits {
            per_day: 9,
            ..USUAL_LIMITS
        };
        let mut input = Input::quiet(limits, "review".into());
        let mut draft = Zeroizing::new(String::new());
        input.open(&mut draft);
        assert_eq!(draft.as_str(), "22:00-08:00");
        assert!(draft.len() <= input.limit());
        for (typed, from, until) in [
            (draft.as_str(), 22 * 60, 8 * 60),
            (" 01:05 - 06:30 ", 65, 6 * 60 + 30),
        ] {
            let Some(Command::Domain(Domain::Watches(Action::Limits { limits, review }))) =
                input.finish(typed)
            else {
                return Err("no limits");
            };
            assert_eq!(review, "review");
            assert_eq!(
                (
                    limits.per_day,
                    limits.quiet_from_minute,
                    limits.quiet_until_minute
                ),
                (9, from, until)
            );
        }
        for wrong in [
            "",
            "22:00",
            "22:00-",
            "22:00-24:00",
            "22:00-08:60",
            "22:00-8:00",
            "22:00-22:00",
            "22:00-08:00-09:00",
            "+2:00-08:00",
        ] {
            assert!(input.finish(wrong).is_none(), "{wrong}");
        }
        Ok(())
    }
}
