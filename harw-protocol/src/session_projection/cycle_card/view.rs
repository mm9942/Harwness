//! Borrow a single authorized snapshot. Validate the entire visible graph
//! before emission. Filter only after validation and aggregation.
use std::collections::{BTreeMap, BTreeSet};

use crate::session_projection::displayable_id;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum State {
    Next,
    Waiting,
    Eligible,
    SkipPending,
    Skipped,
    Running,
    Paused,
    Done,
    Blocked,
    Failed,
    Cancelled,
}

pub struct Task<'a> {
    pub id: u64,
    pub label: &'a str,
    pub state: State,
    pub role: &'a str,
    pub attempt: Option<u64>,
    pub depends_on: &'a [u64],
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Join {
    All,
    AtLeast(u16),
}

/// Already ordered phase dependencies. No task IDs in this namespace.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Topology<'a> {
    pub after: &'a [u64],
    pub join: Join,
    pub parent: Option<u64>,
}

impl Topology<'_> {
    #[must_use]
    pub const fn root() -> Self {
        Self { after: &[], join: Join::All, parent: None }
    }
}

pub struct Phase<'a> {
    pub topology: Topology<'a>,
    pub id: u64,
    pub label: &'a str,
    pub state: State,
    pub tasks: &'a [Task<'a>],
}

#[derive(Default)]
pub struct Filter<'a> {
    pub state: Option<State>,
    pub role: Option<&'a str>,
}

impl Filter<'_> {
    pub(super) fn matches(&self, task: &Task<'_>) -> bool {
        self.state.is_none_or(|s| s == task.state) && self.role.is_none_or(|r| r == task.role)
    }
}

#[derive(Default)]
pub struct Summary {
    counts: BTreeMap<State, usize>,
    complete: bool,
}

impl Summary {
    #[must_use]
    pub fn observed(&self, state: State) -> usize {
        self.counts.get(&state).copied().unwrap_or_default()
    }

    /// Done means successful. Failed, blocked and cancelled stay separate.
    #[must_use]
    pub fn exact_progress(&self) -> Option<(usize, usize)> {
        self.complete.then(|| (self.observed(State::Done), self.counts.values().sum()))
    }

    /// Successful phases and the full scoped denominator before local filters.
    /// A skipped phase remains distinct from a successful phase.
    pub(super) fn phases(phases: &[Phase<'_>], complete: bool) -> Self {
        let mut summary = Self { complete, ..Self::default() };
        for phase in phases {
            *summary.counts.entry(phase.state).or_default() += 1;
        }
        summary
    }

    fn record(&mut self, task: &Task<'_>) {
        *self.counts.entry(task.state).or_default() += 1;
    }
}

pub enum Node<'a> {
    Cycle(Summary),
    Phase {
        id: u64, label: &'a str, state: State, summary: Summary,
        topology: Topology<'a>,
        filtered_after: Vec<u64>,
    },
    Task { phase: u64, task: &'a Task<'a>, filtered_after: Vec<u64> },
    Role { role: &'a str, summary: Summary },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Invalid {
    Limit,
    Label,
    Duplicate,
    Dependency,
    Loop,
}

/// Validate a draft or an already scoped graph. Omitted nodes must never
/// leave dangling identifiers in visible edges. No recursive traversal.
pub fn validate(phases: &[Phase<'_>]) -> Result<(), Invalid> {
    if phases.len() > 64 {
        return Err(Invalid::Limit);
    }
    let mut ids = BTreeSet::new();
    let mut runs = BTreeSet::new();
    let mut pending = BTreeMap::new();
    for phase in phases {
        let Topology { after, join, parent } = phase.topology;
        if after.len() > 8 {
            return Err(Invalid::Limit);
        }
        let unique: BTreeSet<_> = after.iter().copied().collect();
        if unique.len() != after.len() {
            return Err(Invalid::Duplicate);
        }
        if phase.id == 0 || !unique.is_subset(&ids)
            || parent.is_some_and(|p| !unique.contains(&p))
            || matches!(join, Join::AtLeast(n) if n == 0 || usize::from(n) > after.len())
        {
            return Err(Invalid::Dependency);
        }
        if !ids.insert(phase.id) {
            return Err(Invalid::Duplicate);
        }
        if !displayable_id(phase.label) {
            return Err(Invalid::Label);
        }
        for task in phase.tasks {
            if pending.len() >= 200 || task.depends_on.len() > 32 {
                return Err(Invalid::Limit);
            }
            if !displayable_id(task.label) || !displayable_id(task.role) {
                return Err(Invalid::Label);
            }
            let deps: BTreeSet<_> = task.depends_on.iter().copied().collect();
            if deps.len() != task.depends_on.len()
                || pending.insert(task.id, deps).is_some()
                || task.attempt.is_some_and(|id| !runs.insert(id))
            {
                return Err(Invalid::Duplicate);
            }
        }
    }
    if pending.values().flatten().any(|id| !pending.contains_key(id)) {
        return Err(Invalid::Dependency);
    }
    while !pending.is_empty() {
        let Some(id) = pending.iter().find_map(|(&k, deps)| deps.is_empty().then_some(k)) else {
            return Err(Invalid::Loop);
        };
        pending.remove(&id);
        for deps in pending.values_mut() {
            deps.remove(&id);
        }
    }
    Ok(())
}

pub fn compile<'a>(
    phases: &'a [Phase<'a>],
    complete: bool,
    filter: Filter<'_>,
    emit: impl FnMut(Node<'a>),
) -> Result<(), Invalid> {
    validate(phases)?;
    emit_validated(phases, complete, filter, emit);
    Ok(())
}

pub(super) fn emit_validated<'a>(
    phases: &'a [Phase<'a>],
    complete: bool,
    filter: Filter<'_>,
    mut emit: impl FnMut(Node<'a>),
) {
    let empty = || Summary { complete, ..Summary::default() };
    let mut cycle = empty();
    let mut roles = BTreeMap::new();
    for task in phases.iter().flat_map(|phase| phase.tasks.iter()) {
        cycle.record(task);
        let (summary, visible) = roles.entry(task.role).or_insert_with(|| (empty(), false));
        summary.record(task);
        *visible |= filter.matches(task);
    }
    // These IDs have passed the host's scope check. Keep them distinct
    // from excluded data. A port draws only edges with both endpoints.
    let visible_tasks: BTreeSet<_> = phases.iter().flat_map(|p| p.tasks.iter())
        .filter(|task| filter.matches(task)).map(|task| task.id).collect();
    let visible_phases: BTreeSet<_> = phases.iter().filter(|p| {
        (filter.role.is_none() && filter.state.is_none_or(|s| s == p.state))
            || p.tasks.iter().any(|t| visible_tasks.contains(&t.id))
    }).map(|p| p.id).collect();
    emit(Node::Cycle(cycle));
    for phase in phases {
        let mut summary = empty();
        for task in phase.tasks {
            summary.record(task);
        }
        if visible_phases.contains(&phase.id) {
            emit(Node::Phase { id: phase.id, label: phase.label, state: phase.state,
                summary, topology: phase.topology,
                filtered_after: phase.topology.after.iter().copied()
                    .filter(|p| !visible_phases.contains(p)).collect(),
            });
            for task in phase.tasks.iter().filter(|task| visible_tasks.contains(&task.id)) {
                emit(Node::Task { phase: phase.id, task,
                    filtered_after: task.depends_on.iter().copied()
                        .filter(|id| !visible_tasks.contains(id)).collect(),
                });
            }
        }
    }
    for (role, (summary, visible)) in roles {
        if visible {
            emit(Node::Role { role, summary });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn task(id: u64, state: State, deps: &[u64]) -> Task<'_> {
        Task { id, label: "Check", state, role: "reader", attempt: Some(id), depends_on: deps }
    }

    fn phase<'a>(tasks: &'a [Task<'a>]) -> Phase<'a> {
        Phase { topology: Topology::root(), id: 7, label: "Review", state: State::Running, tasks }
    }

    #[test]
    fn filter_preserves_edges_and_counts_success_only() {
        let tasks = [task(1, State::Done, &[]), task(2, State::Failed, &[]),
            task(3, State::Running, &[1])];
        let mut seen = Vec::new();
        let filter = Filter { state: Some(State::Running), role: Some("reader") };
        let result = compile(&[phase(&tasks)], true, filter, |node| match node {
            Node::Task { task, filtered_after, .. } => {
                assert_eq!(task.depends_on, &[1]);
                assert_eq!(filtered_after, [1]);
                seen.push(task.id);
            }
            Node::Cycle(s) | Node::Phase { summary: s, .. } | Node::Role { summary: s, .. } => {
                assert_eq!(s.exact_progress(), Some((1, 3)));
                seen.push(0);
            }
        });
        assert_eq!(result, Ok(()));
        assert_eq!(seen, [0, 0, 3, 0]);
    }

    #[test]
    fn partial_membership_hides_ratio() {
        let tasks = [task(1, State::Done, &[])];
        let result = compile(&[phase(&tasks)], false, Filter::default(), |node| {
            if let Node::Cycle(s) = node {
                assert_eq!(s.exact_progress(), None);
            }
        });
        assert_eq!(result, Ok(()));
    }

    #[test]
    fn joins_require_prior_phases_even_when_task_ids_match() {
        let tasks = [task(2, State::Skipped, &[])];
        let first = phase(&tasks);
        let second = Phase {
            id: 8,
            topology: Topology { after: &[2], join: Join::All, parent: None },
            ..phase(&[])
        };
        assert_eq!(validate(&[first, second]), Err(Invalid::Dependency));
        let second = Phase {
            id: 8,
            topology: Topology { after: &[7], join: Join::AtLeast(2), parent: None },
            ..phase(&[])
        };
        assert_eq!(validate(&[phase(&tasks), second]), Err(Invalid::Dependency));
        let second = Phase {
            id: 8,
            topology: Topology { after: &[7], join: Join::AtLeast(1), parent: None },
            ..phase(&[])
        };
        let mut progress = None;
        let result = compile(&[phase(&tasks), second], true, Filter::default(), |row| {
            if let Node::Cycle(s) = row {
                progress = s.exact_progress();
            }
        });
        assert_eq!(result, Ok(()));
        assert_eq!(progress, Some((0, 1)));
    }

    #[test]
    fn invalid_graph_emits_nothing() {
        let mut emitted = false;
        for (deps, error) in [(&[1][..], Invalid::Loop), (&[2][..], Invalid::Dependency)] {
            let tasks = [task(1, State::Next, deps)];
            assert_eq!(compile(&[phase(&tasks)], true, Filter::default(), |_| emitted = true),
                Err(error));
        }
        assert!(!emitted);
    }
}
