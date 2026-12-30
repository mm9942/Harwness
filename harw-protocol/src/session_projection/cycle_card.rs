//! Read-only projection of an already authorized intent-cycle job.
//! The caller owns the session binding, visit and expiry checks. Clear the
//! view on refusal. Never expose the observation or cursor to the renderer.

pub mod activity;
pub mod view;

use crate::channel::{JobCursor, JobObservation, JobProgress};

/// Job outcome only. Succeeded does not attest owner acceptance.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CycleJobState {
    Queued,
    Running,
    Blocked,
    Succeeded,
    Failed,
    TimedOut,
    Cancelled,
    Unknown,
}

/// An immutable sample for one host-bound card. No client command or text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CycleJobSample {
    pub state: CycleJobState,
    pub duration_ms: Option<u64>,
    pub progress: JobProgress,
}

impl CycleJobSample {
    /// Use the exact cursor from the selected table row or preceding read
    /// as JobEvents.after. A fresh visit must select again. A gap requires
    /// reloading detail. Attempt changes also invalidate the old graph.
    #[must_use]
    pub fn from_observation(after: &JobCursor, read: &JobObservation) -> Option<Self> {
        let current = &read.cursor;
        let progress = read.progress;
        let row = &read.detail.job;
        if current.progress(Some(after))? != progress
            || current.work_id.as_str() != row.work_id.as_str()
            || current.attempt != row.attempts
            || row.kind != "intent_cycle"
        {
            return None;
        }
        let state = match row.state.as_str() {
            "queued" => CycleJobState::Queued,
            "running" => CycleJobState::Running,
            "blocked" => CycleJobState::Blocked,
            "succeeded" => CycleJobState::Succeeded,
            "failed" => CycleJobState::Failed,
            "timed_out" => CycleJobState::TimedOut,
            "cancelled" => CycleJobState::Cancelled,
            _ => CycleJobState::Unknown,
        };
        Some(Self {
            state,
            duration_ms: row.duration_ms,
            progress,
        })
    }
}


/// One disposable visit. The host chooses visit IDs, authenticates the
/// session link and discards this object on revocation or history rewrite.
pub struct Card {
    visit: u128,
    after: JobCursor,
    tracker: activity::Tracker,
    revision: Option<u64>,
    can_request_cancel: bool,
    complete_job: Option<CycleJobState>,
    selection_generation: Option<u64>,
}

/// A trusted host joins these fields after scoping and before presentation.
/// Revision advances on each change to the authorized detail snapshot.
pub struct Detail<'a> {
    pub visit: u128,
    pub cursor: &'a JobCursor,
    pub revision: u64,
    /// One visible task per unique agent attempt. Supply None for an
    /// unknown association. Never infer an agent ID from a task ID.
    pub phases: &'a [view::Phase<'a>],
    pub complete: bool,
    pub receipts: Option<&'a [activity::Receipt]>,
    /// Exact, disjoint, authorized accounting supplied by the host.
    pub exact_tokens: Option<u64>,
}

pub enum Display<'a> {
    Job(CycleJobSample),
    Detail { phases: view::Summary, filtered: bool,
             agents_running: Option<usize>, exact_tokens: Option<u64>,
             activity: Option<activity::Activity>,
             links: Vec<activity::Receipt> },
    Row(view::Node<'a>),
}

/// Local intent only. Never deserialize from a model response or wire data.
/// The controller must recheck the owner, DoD and expected job at dispatch.
pub struct CancelSelection {
    visit: u128,
    expected: JobCursor,
    generation: u64,
}

impl Card {
    #[must_use]
    pub fn selected(visit: u128, after: JobCursor) -> Self {
        Self {
            visit,
            after,
            tracker: activity::Tracker::default(),
            revision: None,
            can_request_cancel: false,
            complete_job: None,
            selection_generation: Some(0),
        }
    }

    fn advance_selection(&mut self) -> Option<u64> {
        self.selection_generation = self.selection_generation.and_then(|n| n.checked_add(1));
        self.selection_generation
    }

    fn invalidate(&mut self) {
        let _ = self.advance_selection();
        self.complete_job = None;
        self.can_request_cancel = false;
        self.tracker.clear();
    }

    /// The caller replaces the old UI batch even on refusal. On a foreign
    /// or reversed observation discard the visit and require fresh selection.
    pub fn project<'a>(
        &mut self,
        visit: u128,
        read: &JobObservation,
        detail: Option<Detail<'a>>,
        filter: view::Filter<'_>,
        mut emit: impl FnMut(Display<'a>),
    ) -> bool {
        let sample = CycleJobSample::from_observation(&self.after, read);
        let Some(job) = sample.filter(|_| visit == self.visit) else {
            self.invalidate();
            return false;
        };
        if self.after != read.cursor {
            let _ = self.advance_selection();
        }
        if matches!(job.progress, JobProgress::AttemptChanged | JobProgress::AttemptChangedWithGap) {
            self.revision = None;
        }
        self.after = read.cursor.clone();
        emit(Display::Job(job));
        if !matches!(job.progress, JobProgress::Next | JobProgress::Unchanged)
            || job.state == CycleJobState::Unknown
        {
            self.invalidate();
            return true;
        }
        let Some(detail) = detail else {
            self.invalidate();
            return true;
        };
        if detail.visit != visit || detail.cursor != &self.after
            || self.revision.is_some_and(|r| r > detail.revision)
            || view::validate(detail.phases).is_err()
        {
            self.invalidate();
            return true;
        }
        let mut attempts = Vec::new();
        let mut running = Some(0_usize);
        for task in detail.phases.iter().flat_map(|phase| phase.tasks.iter()) {
            if let Some(id) = task.attempt {
                attempts.push(id);
            }
            if task.state == view::State::Running {
                running = running.and_then(|n| task.attempt.map(|_| n + 1));
            }
        }
        let activity = self.tracker.observe(visit, detail.revision, &attempts,
            detail.receipts.filter(|_| detail.complete));
        if detail.complete && detail.receipts.is_some() && activity.is_none() {
            self.invalidate();
            return true;
        }
        let cancellable = detail.complete && read.detail.job.can_cancel
            && matches!(job.state, CycleJobState::Running | CycleJobState::Queued);
        if self.revision != Some(detail.revision) || self.complete_job != Some(job.state)
            || !detail.complete || self.can_request_cancel != cancellable
        {
            let _ = self.advance_selection();
        }
        self.revision = Some(detail.revision);
        self.complete_job = detail.complete.then_some(job.state);
        self.can_request_cancel = cancellable;
        // The global count stays stable under a local filter. A link needs
        // two currently visible endpoints, even after the host scope check.
        let shown: std::collections::BTreeSet<_> = detail.phases.iter()
            .flat_map(|phase| phase.tasks.iter())
            .filter(|task| filter.matches(task))
            .filter_map(|task| task.attempt)
            .collect();
        let links = self.tracker.links().filter(|edge| {
            shown.contains(&edge.source) && shown.contains(&edge.target)
        }).collect();
        emit(Display::Detail {
            links,
            phases: view::Summary::phases(detail.phases, detail.complete),
            filtered: filter.role.is_some() || filter.state.is_some(),
            agents_running: running.filter(|_| detail.complete),
            exact_tokens: detail.exact_tokens,
            activity,
        });
        view::emit_validated(detail.phases, detail.complete, filter, |row| emit(Display::Row(row)));
        true
    }

    pub fn seen(&mut self, visit: u128, revision: u64) {
        self.tracker.seen(visit, revision);
    }

    /// Invalidate a pending dialog when the surface disappears or changes.
    pub fn dismiss(&mut self) {
        let _ = self.advance_selection();
    }

    /// UI availability is a display hint. The host holds the actual rights.
    #[must_use]
    pub fn request_cancel(&mut self, owner_controls: bool) -> Option<CancelSelection> {
        let generation = self.advance_selection()?;
        (owner_controls && self.can_request_cancel).then(|| CancelSelection {
            generation,
            visit: self.visit,
            expected: self.after.clone(),
        })
    }

    /// Consume the selection once. The result identifies the displayed job
    /// to the trusted controller. No call is issued by this projection.
    #[must_use]
    pub fn confirm_cancel(
        &mut self,
        selection: CancelSelection,
        owner_controls: bool,
    ) -> Option<JobCursor> {
        if selection.visit != self.visit || self.selection_generation != Some(selection.generation) {
            return None;
        }
        let current = owner_controls && self.can_request_cancel && selection.expected == self.after;
        let _ = self.advance_selection();
        self.can_request_cancel = false;
        current.then_some(selection.expected)
    }
}

/// Disposable local expansion state. Keep only within one authorized
/// selection. Never persist or migrate between chats, attempts or scopes.
#[derive(Default)]
pub struct Disclosure {
    expanded: bool,
    open: std::collections::BTreeSet<u64>,
}

/// Borrowed sections of one already validated compiler batch. No command
/// bytes or identifiers from the job namespace reach the native port.
pub enum Part<'a> {
    Job(CycleJobSample),
    Header {
        phases: &'a view::Summary,
        agents_running: Option<usize>,
        exact_tokens: Option<u64>,
        activity: Option<activity::Activity>,
    },
    Row(&'a view::Node<'a>),
    TaskDependency { from: u64, to: u64 },
    Link(activity::Receipt),
}

impl Disclosure {
    pub fn expand(&mut self) {
        self.expanded = true;
    }

    pub fn collapse(&mut self) {
        *self = Self::default();
    }

    /// Use only a phase emitted by the current host-selected batch.
    pub fn toggle_phase(&mut self, batch: &[Display<'_>], phase: u64) -> bool {
        if !self.expanded || !batch.iter().any(|item| {
            matches!(item, Display::Row(view::Node::Phase { id, .. }) if *id == phase)
        }) {
            return false;
        }
        if !self.open.remove(&phase) {
            if self.open.len() >= 64 {
                return false;
            }
            self.open.insert(phase);
        }
        true
    }

    /// Apply inside replace_cycle. Never project the same observation twice.
    /// True requires an unfiltered, fully emitted activity list.
    /// Actual visibility requires the native paint callback and fresh sample.
    #[must_use]
    pub fn present<'a>(
        &mut self, batch: &'a [Display<'a>], mut emit: impl FnMut(Part<'a>),
    ) -> bool {
        use std::collections::BTreeSet;
        use view::Node;
        let Some(Display::Job(job)) = batch.first() else {
            self.collapse();
            return false;
        };
        emit(Part::Job(*job));
        let Some(Display::Detail { phases, filtered, agents_running, exact_tokens, activity, links })
            = batch.get(1) else {
                self.collapse();
                return false;
            };
        emit(Part::Header {
            phases, agents_running: *agents_running, exact_tokens: *exact_tokens,
            activity: *activity,
        });
        if !self.expanded {
            return false;
        }
        // A local filter can omit a phase without retiring it. Only a full
        // unfiltered batch can establish removal within the same visit.
        if !*filtered && phases.exact_progress().is_some() {
            let retained: BTreeSet<_> = batch.iter().filter_map(|item| match item {
                Display::Row(Node::Phase { id, .. }) => Some(*id),
                _ => None,
            }).collect();
            self.open.retain(|id| retained.contains(id));
        }
        let mut tasks = BTreeSet::new();
        let mut attempts = BTreeSet::new();
        for item in batch {
            let Display::Row(row) = item else { continue };
            if let Node::Task { phase, task, .. } = row {
                if !self.open.contains(phase) {
                    continue;
                }
                tasks.insert(task.id);
                attempts.extend(task.attempt);
            }
            emit(Part::Row(row));
        }
        for item in batch {
            if let Display::Row(Node::Task { task, .. }) = item
                && tasks.contains(&task.id)
            {
                for &from in task.depends_on {
                    if tasks.contains(&from) {
                        emit(Part::TaskDependency { from, to: task.id });
                    }
                }
            }
        }
        let mut emitted = 0;
        for &link in links {
            if attempts.contains(&link.source) && attempts.contains(&link.target) {
                emit(Part::Link(link));
                emitted += 1;
            }
        }
        !*filtered && activity.is_some_and(|a| {
            a.total.interactions.checked_add(a.total.accepted_handoffs) == Some(emitted)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_wire::{JobDetail, JobRow};
    use harw_types::{ContentDigest, WorkId};

    fn sample() -> JobObservation {
        JobObservation {
            cursor: JobCursor {
                work_id: WorkId::from_str("job-1"),
                source: ContentDigest::of(b"visit-a"),
                attempt: 1,
                lease_epoch: 2,
                revision: 4,
            },
            progress: JobProgress::Unchanged,
            detail: JobDetail {
                job: JobRow {
                    work_id: "job-1".into(),
                    kind: "intent_cycle".into(),
                    state: "running".into(),
                    title: "succeeded".into(),
                    summary: Some("99 agents".into()),
                    session_id: None,
                    submitted_ms: 0,
                    started_ms: Some(5),
                    finished_ms: None,
                    duration_ms: None,
                    attempts: 1,
                    can_cancel: true,
                    lease: None,
                    can_retry: false,
                },
                spec_summary: String::new(),
                history: vec![],
                holder: None,
                output_tail: None,
            },
        }
    }

    #[test]
    fn replay_ignores_labels_and_preserves_unknown_duration() {
        let read = sample();
        let project = || CycleJobSample::from_observation(&read.cursor, &read);
        let expected = Some(CycleJobSample {
            state: CycleJobState::Running,
            duration_ms: None,
            progress: JobProgress::Unchanged,
        });
        assert_eq!(project(), expected);
        assert_eq!(project(), expected);
    }

    #[test]
    fn refuses_foreign_source_reversal_and_mixed_rows() {
        let mut read = sample();
        let after = read.cursor.clone();
        let refused = |r: &JobObservation| CycleJobSample::from_observation(&after, r).is_none();
        read.cursor.source = ContentDigest::of(b"visit-b");
        assert!(refused(&read));
        read.cursor = after.clone();
        read.cursor.revision -= 1;
        assert!(refused(&read));
        read.cursor = after.clone();
        read.detail.job.work_id = "job-2".into();
        assert!(refused(&read));
        read.detail.job.work_id = "job-1".into();
        read.detail.job.attempts = 2;
        assert!(refused(&read));
        read.detail.job.attempts = 1;
        read.detail.job.kind = "agent".into();
        assert!(refused(&read));
    }

    #[test]
    fn exact_zero_and_job_success_stay_distinct_from_unknown() {
        let mut read = sample();
        let after = read.cursor.clone();
        read.cursor.revision += 1;
        read.progress = JobProgress::Next;
        read.detail.job.state = "succeeded".into();
        read.detail.job.finished_ms = Some(5);
        read.detail.job.duration_ms = Some(0);
        assert_eq!(
            CycleJobSample::from_observation(&after, &read),
            Some(CycleJobSample {
                state: CycleJobState::Succeeded,
                duration_ms: Some(0),
                progress: JobProgress::Next,
            })
        );
    }

    fn render(card: &mut Card, read: &JobObservation, visit: u128) -> bool {
        let detail = Detail {
            visit,
            cursor: &read.cursor,
            revision: 1,
            phases: &[],
            complete: true,
            receipts: Some(&[]),
            exact_tokens: None,
        };
        card.project(visit, read, Some(detail), view::Filter::default(), |_| {})
    }

    #[test]
    fn expansion_never_links_to_a_folded_task() {
        use activity::{Activity, Counts, Kind, Receipt};
        use view::{Node, State, Summary, Task, Topology};
        let a = Task { id: 1, label: "Read", role: "r", state: State::Done,
            attempt: Some(41), depends_on: &[] };
        let b = Task { id: 2, label: "Review", role: "r", state: State::Running,
            attempt: Some(42), depends_on: &[1] };
        let phase = |id| Display::Row(Node::Phase {
            id, label: "Phase", state: State::Running, topology: Topology::root(),
            summary: Summary::default(), filtered_after: vec![],
        });
        let meta = |id, state| view::Phase {
            id, label: "Phase", state, tasks: &[], topology: Topology::root(),
        };
        let all = [meta(1, State::Done), meta(2, State::Running)];
        let batch = [
            Display::Job(CycleJobSample { state: CycleJobState::Running, duration_ms: None,
                progress: JobProgress::Unchanged }),
            Display::Detail {
                phases: Summary::phases(&all, true), filtered: false,
                agents_running: Some(1), exact_tokens: None,
                activity: Some(Activity {
                    total: Counts { interactions: 0, accepted_handoffs: 1 }, unseen: None,
                }),
                links: vec![Receipt { id: 7, source: 41, target: 42, kind: Kind::AcceptedHandoff }],
            },
            phase(1),
            Display::Row(Node::Task { phase: 1, task: &a, filtered_after: vec![] }),
            phase(2),
            Display::Row(Node::Task { phase: 2, task: &b, filtered_after: vec![] }),
        ];
        let mut panel = Disclosure::default();
        let paint = |p: &mut Disclosure| {
            let mut rows = Vec::new();
            let all = p.present(&batch, |part| match part {
                Part::Job(_) => rows.push("job"),
                Part::Header { .. } => rows.push("card"),
                Part::Row(Node::Phase { .. }) => rows.push("phase"),
                Part::Row(Node::Task { .. }) => rows.push("task"),
                Part::TaskDependency { from: 1, to: 2 } => rows.push("dependency"),
                Part::Link(_) => rows.push("link"),
                _ => rows.push("unexpected"),
            });
            (all, rows)
        };
        assert_eq!(paint(&mut panel), (false, vec!["job", "card"]));
        panel.expand();
        assert!(!panel.toggle_phase(&batch, 8));
        assert!(panel.toggle_phase(&batch, 2));
        assert_eq!(paint(&mut panel), (false, vec!["job", "card", "phase", "phase", "task"]));
        assert!(panel.toggle_phase(&batch, 1));
        assert_eq!(paint(&mut panel), (true,
            vec!["job", "card", "phase", "task", "phase", "task", "dependency", "link"]));
        let filtered = [
            Display::Job(CycleJobSample { state: CycleJobState::Running, duration_ms: None,
                progress: JobProgress::Unchanged }),
            Display::Detail {
                phases: Summary::phases(&all, true), filtered: true,
                agents_running: Some(1), exact_tokens: None,
                activity: Some(Activity { total: Counts::default(), unseen: None }),
                links: vec![],
            },
            phase(2),
        ];
        assert!(!panel.present(&filtered, |_| {}));
        assert_eq!(paint(&mut panel), (true,
            vec!["job", "card", "phase", "task", "phase", "task", "dependency", "link"]));
        let reduced = [
            Display::Job(CycleJobSample { state: CycleJobState::Running, duration_ms: None,
                progress: JobProgress::Unchanged }),
            Display::Detail {
                phases: Summary::phases(&[meta(2, State::Running)], true), filtered: false,
                agents_running: Some(1), exact_tokens: None, activity: None, links: vec![],
            },
            phase(2),
        ];
        assert!(!panel.present(&reduced, |_| {}));
        assert_eq!(paint(&mut panel), (false, vec!["job", "card", "phase", "phase", "task"]));
        assert!(!panel.present(&[], |_| {}));
        assert_eq!(paint(&mut panel), (false, vec!["job", "card"]));
    }

    #[test]
    fn compact_phase_counts_survive_task_filters_and_unknown_coverage() {
        use view::{Filter, Node, Phase, State, Topology};
        let read = sample();
        let mut card = Card::selected(7, read.cursor.clone());
        let phase = |id, state| Phase {
            topology: Topology::root(), id, state, label: "Review", tasks: &[],
        };
        let all = [phase(1, State::Done), phase(2, State::Running),
            phase(3, State::Skipped), phase(4, State::Failed)];
        for (revision, complete) in [(1, true), (2, false)] {
            let detail = Detail {
                visit: 7, cursor: &read.cursor, revision, phases: &all, complete,
                receipts: None, exact_tokens: None,
            };
            let mut header = None;
            let mut rows = Vec::new();
            let filter = Filter { role: None, state: Some(State::Running) };
            assert!(card.project(7, &read, Some(detail), filter, |display| match display {
                Display::Detail { phases, .. } => {
                    assert_eq!(phases.observed(State::Running), 1);
                    assert_eq!(phases.observed(State::Skipped), 1);
                    assert_eq!(phases.observed(State::Failed), 1);
                    header = Some(phases.exact_progress());
                }
                Display::Row(Node::Phase { id, .. }) => rows.push(id),
                _ => {}
            }));
            assert_eq!(header, Some(complete.then_some((1, 4))));
            assert_eq!(rows, [2]);
        }
    }

    #[test]
    fn stale_confirmation_and_revoked_owner_fail_closed() {
        let mut read = sample();
        let mut card = Card::selected(7, read.cursor.clone());
        assert!(render(&mut card, &read, 7));
        assert!(card.request_cancel(false).is_none());
        let selection = card.request_cancel(true);
        assert!(selection.is_some());
        read.cursor.revision += 1;
        read.progress = JobProgress::Next;
        assert!(render(&mut card, &read, 7));
        assert_eq!(selection.and_then(|s| card.confirm_cancel(s, true)), None);
        read.progress = JobProgress::Unchanged;
        assert!(render(&mut card, &read, 7));
        let current = card.request_cancel(true);
        assert!(current.is_some());
        assert_eq!(current.and_then(|s| card.confirm_cancel(s, false)), None);
        assert!(!render(&mut card, &read, 8));
        assert!(card.request_cancel(true).is_none());
    }

    #[test]
    fn a_clock_refresh_keeps_the_same_selection() {
        let mut read = sample();
        let mut card = Card::selected(7, read.cursor.clone());
        assert!(render(&mut card, &read, 7));
        let pin = card.request_cancel(true);
        read.detail.job.duration_ms = Some(25);
        assert!(render(&mut card, &read, 7));
        assert_eq!(pin.and_then(|p| card.confirm_cancel(p, true)), Some(read.cursor));
    }

    #[test]
    fn missing_detail_and_reopening_never_revive_old_confirmation() {
        let read = sample();
        let mut card = Card::selected(7, read.cursor.clone());
        assert!(render(&mut card, &read, 7));
        let first = card.request_cancel(true);
        assert!(first.is_some());
        assert!(card.project(7, &read, None, view::Filter::default(), |_| {}));
        assert!(render(&mut card, &read, 7));
        assert_eq!(first.and_then(|s| card.confirm_cancel(s, true)), None);
        assert!(render(&mut card, &read, 7));
        let old = card.request_cancel(true);
        assert!(old.is_some());
        assert!(card.request_cancel(true).is_some());
        assert_eq!(old.and_then(|s| card.confirm_cancel(s, true)), None);
    }

    #[test]
    fn generation_exhaustion_cannot_reopen_controls() {
        let read = sample();
        let mut card = Card::selected(7, read.cursor.clone());
        assert!(render(&mut card, &read, 7));
        card.selection_generation = Some(u64::MAX);
        assert!(card.request_cancel(true).is_none());
        assert!(render(&mut card, &read, 7));
        assert!(card.request_cancel(true).is_none());
    }

    #[test]
    fn gap_emits_only_job_and_invalidates_controls() {
        let mut read = sample();
        let mut card = Card::selected(7, read.cursor.clone());
        read.cursor.revision += 2;
        read.progress = JobProgress::Gap;
        let mut rows = Vec::new();
        assert!(card.project(7, &read, None, view::Filter::default(),
            |node| rows.push(matches!(node, Display::Job(_)))));
        assert_eq!(rows, [true]);
        assert!(card.request_cancel(true).is_none());
    }

    #[test]
    fn attempt_gap_must_be_disclosed_and_future_states_are_neutral() {
        let mut read = sample();
        let after = read.cursor.clone();
        read.cursor.revision += 2;
        read.cursor.lease_epoch += 1;
        read.detail.job.state = "future".into();
        assert_eq!(CycleJobSample::from_observation(&after, &read), None);
        read.progress = JobProgress::AttemptChangedWithGap;
        assert_eq!(
            CycleJobSample::from_observation(&after, &read),
            Some(CycleJobSample {
                state: CycleJobState::Unknown,
                duration_ms: None,
                progress: JobProgress::AttemptChangedWithGap,
            })
        );
    }
}
