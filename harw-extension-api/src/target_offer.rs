//! Compact top-k offers of admitted role targets for a reconcile cycle.
//!
//! The planner must not inject every agent definition into context. This
//! module is the pure selection step: from the candidates that the trusted
//! runtime knows about, it keeps only the targets that are admitted, granted
//! and model-ready, ranks them by how many wanted capability tags they carry,
//! and returns at most [`MAX_TARGET_OFFERS`] identifiers.
//!
//! [`select_target`] is the second pure step: it picks the best configured
//! agent for a delegation out of the visible targets of a caller, or says why
//! none is started. [`specialist_instead_of_generic`] tells whether a named
//! generic orchestrator should be sent back for a specialist.
//!
//! The selection never widens authority. `allowed` is the trusted ceiling
//! that corresponds to
//! `CycleAdmission::allowed_children` in `harw-plan-bridge::intent_cycle`;
//! a candidate outside that set is dropped no matter how well it scores.

use crate::capabilities::{DelegationTargetInfo, DelegationTargets};
use std::collections::{BTreeMap, BTreeSet};

/// Hard upper bound on the number of offers returned in one selection.
pub const MAX_TARGET_OFFERS: usize = 8;

/// One possible target for a child delegation, as seen by the trusted runtime.
///
/// `granted` and `model_ready` are runtime facts: `granted` means the exact
/// named grant exists for this cycle, and `model_ready` means the capability
/// snapshot reports a usable model for the role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetCandidate {
    /// Registry identifier of the target, matched against the admitted set.
    pub id: String,
    /// Capability tags the target advertises.
    pub capability_tags: BTreeSet<String>,
    /// Whether the capability snapshot reports this target as model-ready.
    pub model_ready: bool,
    /// Whether the exact named grant for this target exists.
    pub granted: bool,
}

/// Selects up to `k` (and at most [`MAX_TARGET_OFFERS`]) target identifiers.
///
/// Rules, applied in this order:
///
/// 1. A candidate is dropped if its `id` is not in `allowed`, if it is not
///    `granted`, or if it is not `model_ready`.
/// 2. Each remaining candidate scores the number of `wanted_tags` that are
///    present in its `capability_tags`.
/// 3. A candidate that scores 0 is dropped: without a match there is no
///    recommendation.
/// 4. Candidates are sorted by score descending, then by `id` ascending.
/// 5. Duplicate identifiers are removed, keeping the first occurrence in that
///    sorted order. Duplicates do not consume slots.
/// 6. At most `k.min(MAX_TARGET_OFFERS)` identifiers are returned.
///
/// The result is deterministic for a given input, independent of the order
/// of `candidates`, and every returned identifier is contained in `allowed`.
#[must_use]
pub fn offer_targets(
    allowed: &BTreeSet<String>,
    candidates: &[TargetCandidate],
    wanted_tags: &BTreeSet<String>,
    k: usize,
) -> Vec<String> {
    let limit = k.min(MAX_TARGET_OFFERS);

    let mut ranked: Vec<(usize, &TargetCandidate)> = candidates
        .iter()
        .filter(|candidate| {
            candidate.granted && candidate.model_ready && allowed.contains(candidate.id.as_str())
        })
        .map(|candidate| {
            let score = wanted_tags
                .iter()
                .filter(|tag| candidate.capability_tags.contains(*tag))
                .count();
            (score, candidate)
        })
        .filter(|(score, _)| *score > 0)
        .collect();

    ranked.sort_by(|x, y| y.0.cmp(&x.0).then_with(|| x.1.id.cmp(&y.1.id)));

    let mut seen: BTreeSet<&str> = BTreeSet::new();
    let mut offers: Vec<String> = Vec::new();
    for (_, candidate) in ranked {
        if offers.len() >= limit {
            break;
        }
        if seen.insert(candidate.id.as_str()) {
            offers.push(candidate.id.clone());
        }
    }
    offers
}

/// Task kind of a task that spans several fields. The generic definition of
/// the role takes it.
pub const MIXED_TASK_KIND: &str = "mixed";

/// Distinct words of the task a specialist needs without a matching kind.
const MIN_MATCHED_WORDS: usize = 2;

/// Unsuitable targets named in [`SelectionRecord::summary`].
const SUMMARY_UNSUITABLE_MAX: usize = 8;

/// Role words that say nothing about the field when they occur in a name.
const ROLE_WORDS: [&str; 4] = ["orchestrator", "worker", "agent", "uia"];

/// Where a definition comes from, most trusted first.
///
/// The order is the trust order of the ranking. The default is the least
/// trusted value, so an unknown origin never wins by itself.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Default,
    serde::Serialize,
    serde::Deserialize,
)]
#[serde(rename_all = "kebab-case")]
pub enum TargetOrigin {
    /// Home or active profile of the owner.
    Owner,
    /// Built into the binary.
    BuiltIn,
    /// Shipped file, unchanged.
    Bundled,
    /// Repository of the current project.
    Project,
    /// Only for this run, or unknown.
    #[default]
    Run,
}

impl TargetOrigin {
    /// The stable label, equal to the serialized form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owner => "owner",
            Self::BuiltIn => "built-in",
            Self::Bundled => "bundled",
            Self::Project => "project",
            Self::Run => "run",
        }
    }

    /// Whether a definition of this origin may be chosen without being named.
    const fn wins_unnamed(self) -> bool {
        matches!(self, Self::Owner | Self::BuiltIn | Self::Bundled)
    }
}

/// The two groups a caller can ask for without naming an agent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetGroup {
    /// Root and child orchestrators.
    Orchestrator,
    /// Workers and UIA workers.
    Worker,
}

impl TargetGroup {
    /// The group of an organizational role label
    /// ([`DelegationTargetInfo::role`]).
    ///
    /// # Returns
    /// `None` for `agent-steward`, `user-interface` and unknown labels: such
    /// a target is started only by name.
    #[must_use]
    pub fn of_role_label(label: &str) -> Option<Self> {
        match label {
            "root-orchestrator" | "child-orchestrator" => Some(Self::Orchestrator),
            "worker" | "uia-worker" => Some(Self::Worker),
            _ => None,
        }
    }
}

/// A granted target that cannot be started right now.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct UnsuitableTarget {
    /// Exact spawn name.
    pub name: String,
    /// Why it cannot start, e.g. `shell.exec cannot be passed on`.
    pub reason: String,
}

/// How a target was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum SelectionReason {
    /// The caller named it.
    Named,
    /// The ranking chose a specialist.
    Ranked,
    /// The generic definition took it.
    Generic,
    /// It continues an own finished child.
    Continued,
}

impl SelectionReason {
    /// The stable label, equal to the serialized form.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Named => "named",
            Self::Ranked => "ranked",
            Self::Generic => "generic",
            Self::Continued => "continued",
        }
    }
}

/// What the caller asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SelectionRequest<'a> {
    /// The named agent. A blank name counts as none.
    pub agent: Option<&'a str>,
    /// The wanted group; required without a name.
    pub role: Option<TargetGroup>,
    /// The task kind, or [`MIXED_TASK_KIND`].
    pub task_kind: Option<&'a str>,
    /// Whether the user named the agent.
    pub user_named: bool,
    /// The task text. Only its words are compared; it never leaves this step.
    pub task: &'a str,
}

/// How one started agent was chosen.
///
/// The runtime writes it. It holds no task text: `matched_words` and
/// `task_kind` are always taken from the vocabulary of the definitions.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct SelectionRecord {
    /// Exact spawn name of the chosen agent.
    pub agent: String,
    /// Origin of its definition.
    pub origin: TargetOrigin,
    /// How it was chosen.
    pub reason: SelectionReason,
    /// The requested kind, if a visible target declares it or it is
    /// [`MIXED_TASK_KIND`]; any other text is dropped.
    pub task_kind: Option<String>,
    /// Keywords, kinds and name words of the agent found in the task, sorted.
    pub matched_words: Vec<String>,
    /// The agent that would have been next; `None` for a named agent.
    pub next: Option<String>,
    /// Granted targets that could not have been started.
    pub unsuitable: Vec<UnsuitableTarget>,
}

impl SelectionRecord {
    /// The record of a continuation: the role of the finished child is used
    /// again without a ranking.
    #[must_use]
    pub fn continued(target: &DelegationTargetInfo) -> Self {
        Self {
            agent: target.name.clone(),
            origin: target.origin,
            reason: SelectionReason::Continued,
            task_kind: None,
            matched_words: Vec::new(),
            next: None,
            unsuitable: Vec::new(),
        }
    }

    /// One line of language-neutral `key=value` pairs, the most important
    /// first, because event details are cut at the end. Unset parts are left
    /// out; unsuitable targets are named without their reason.
    #[must_use]
    pub fn summary(&self) -> String {
        let mut summary = format!(
            "agent={} origin={} reason={}",
            self.agent,
            self.origin.as_str(),
            self.reason.as_str()
        );
        if let Some(kind) = &self.task_kind {
            summary.push_str(&format!(" task_kind={kind}"));
        }
        if !self.matched_words.is_empty() {
            summary.push_str(&format!(" matched={}", self.matched_words.join(",")));
        }
        if let Some(next) = &self.next {
            summary.push_str(&format!(" next={next}"));
        }
        if !self.unsuitable.is_empty() {
            let mut names: Vec<String> = self
                .unsuitable
                .iter()
                .take(SUMMARY_UNSUITABLE_MAX)
                .map(|target| target.name.clone())
                .collect();
            let more = self.unsuitable.len().saturating_sub(names.len());
            if more > 0 {
                names.push(format!("+{more}"));
            }
            summary.push_str(&format!(" unsuitable={}", names.join(",")));
        }
        summary
    }
}

/// Why nothing was chosen. Candidate lists hold only targets the caller sees;
/// they may name `project` and `run` definitions, which can be started by
/// name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SelectionRefusal {
    /// Neither an agent nor a role was given.
    MissingRole {
        /// Every target the caller may start.
        candidates: Vec<String>,
    },
    /// The named agent is not offered to this caller.
    NotOffered {
        /// The name as given.
        agent: String,
        /// Every target the caller may start.
        candidates: Vec<String>,
    },
    /// Only plan mode holds the named agent back.
    WithheldByPlanMode {
        /// Exact spawn name.
        agent: String,
        /// Every target the caller may start.
        candidates: Vec<String>,
    },
    /// The named agent is granted but cannot start right now.
    Unsuitable {
        /// Exact spawn name.
        agent: String,
        /// Why it cannot start.
        reason: String,
    },
    /// The generic orchestrator was named although a specialist fits.
    PreferSpecialist {
        /// The named generic orchestrator.
        named: String,
        /// The record of the specialist to start instead.
        specialist: SelectionRecord,
    },
    /// Nothing of the requested group fits, and it has no generic definition.
    NoMatch {
        /// The targets of the requested group.
        candidates: Vec<String>,
        /// Granted targets that cannot start right now.
        unsuitable: Vec<UnsuitableTarget>,
    },
}

/// A pool member with the words it shares with the task.
struct Scored<'a> {
    target: &'a DelegationTargetInfo,
    kinds: BTreeSet<String>,
    words: BTreeSet<String>,
}

/// The outcome of the ranking for one group.
struct Ranking<'a> {
    /// Specialists that fit, best first.
    eligible: Vec<Scored<'a>>,
    /// The generic definition of the group.
    generic: Option<&'a DelegationTargetInfo>,
    /// Whether the generic wins even though specialists fit.
    prefer_generic: bool,
}

/// Lowercase alphanumeric runs of `text`. Umlauts are letters and stay.
fn words_of(text: &str) -> Vec<String> {
    text.to_lowercase()
        .split(|character: char| !character.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_owned)
        .collect()
}

/// A kind in its comparable form; blank text is no kind.
fn normalized_kind(kind: &str) -> Option<String> {
    let kind = kind.trim().to_lowercase();
    (!kind.is_empty()).then_some(kind)
}

fn declared_kinds(target: &DelegationTargetInfo) -> BTreeSet<String> {
    target
        .task_kinds
        .iter()
        .filter_map(|kind| normalized_kind(kind))
        .collect()
}

/// The keywords, kinds and name words of `target` found in the task.
///
/// An entry of several words matches when they stand next to each other. An
/// entry that occurs as keyword, kind and name counts once.
fn matched_words(target: &DelegationTargetInfo, task: &[String]) -> BTreeSet<String> {
    let mut name = words_of(&target.name);
    name.retain(|word| !ROLE_WORDS.contains(&word.as_str()));
    target
        .keywords
        .iter()
        .chain(&target.task_kinds)
        .map(|entry| words_of(entry))
        .chain(std::iter::once(name))
        .filter(|entry| {
            !entry.is_empty()
                && task
                    .windows(entry.len())
                    .any(|window| window == entry.as_slice())
        })
        .map(|entry| entry.join(" "))
        .collect()
}

/// Sorted names of the visible targets, of one group or of all.
fn candidate_names(targets: &DelegationTargets, group: Option<TargetGroup>) -> Vec<String> {
    targets
        .targets
        .iter()
        .filter(|target| {
            group.is_none_or(|group| TargetGroup::of_role_label(&target.role) == Some(group))
        })
        .map(|target| target.name.clone())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The requested kind as it may be recorded, see
/// [`SelectionRecord::task_kind`].
fn recorded_kind(targets: &DelegationTargets, requested: Option<&str>) -> Option<String> {
    let kind = requested.and_then(normalized_kind)?;
    (kind == MIXED_TASK_KIND
        || targets
            .targets
            .iter()
            .any(|target| declared_kinds(target).contains(&kind)))
    .then_some(kind)
}

/// Ranks the targets of `group` for `request`.
///
/// 1. The pool holds the visible targets of the group whose origin is owner,
///    built-in or bundled. Of two entries with one name the less trusted one
///    counts.
/// 2. If a specialist declares the exact kind, only such specialists fit, in
///    the order origin, matched words, fewer kinds, name.
/// 3. Otherwise a specialist needs [`MIN_MATCHED_WORDS`]; the order is
///    matched words, origin, fewer kinds, name. If specialists with different
///    kinds share the best place in everything but the name, the generic wins.
/// 4. For [`MIXED_TASK_KIND`] the generic wins.
fn rank<'a>(
    targets: &'a DelegationTargets,
    group: TargetGroup,
    request: &SelectionRequest<'_>,
) -> Ranking<'a> {
    let mut pool: BTreeMap<&str, &DelegationTargetInfo> = BTreeMap::new();
    for target in &targets.targets {
        if TargetGroup::of_role_label(&target.role) != Some(group) {
            continue;
        }
        let entry = pool.entry(target.name.as_str()).or_insert(target);
        let key = |info: &'a DelegationTargetInfo| {
            (info.origin, info.generic, &info.task_kinds, &info.keywords)
        };
        if key(target) > key(*entry) {
            *entry = target;
        }
    }
    pool.retain(|_, target| target.origin.wins_unnamed());

    let generic = pool
        .values()
        .copied()
        .filter(|target| target.generic)
        .min_by(|x, y| x.origin.cmp(&y.origin).then_with(|| x.name.cmp(&y.name)));
    let task = words_of(request.task);
    let mut eligible: Vec<Scored<'a>> = pool
        .values()
        .copied()
        .filter(|target| !target.generic)
        .map(|target| Scored {
            target,
            kinds: declared_kinds(target),
            words: matched_words(target, &task),
        })
        .collect();

    let kind = request.task_kind.and_then(normalized_kind);
    let mixed = kind.as_deref() == Some(MIXED_TASK_KIND);
    if !mixed
        && let Some(kind) = kind.as_ref()
        && eligible.iter().any(|entry| entry.kinds.contains(kind))
    {
        eligible.retain(|entry| entry.kinds.contains(kind));
        eligible.sort_by(|x, y| {
            x.target
                .origin
                .cmp(&y.target.origin)
                .then_with(|| y.words.len().cmp(&x.words.len()))
                .then_with(|| x.kinds.len().cmp(&y.kinds.len()))
                .then_with(|| x.target.name.cmp(&y.target.name))
        });
        return Ranking {
            eligible,
            generic,
            prefer_generic: false,
        };
    }

    eligible.retain(|entry| entry.words.len() >= MIN_MATCHED_WORDS);
    eligible.sort_by(|x, y| {
        y.words
            .len()
            .cmp(&x.words.len())
            .then_with(|| x.target.origin.cmp(&y.target.origin))
            .then_with(|| x.kinds.len().cmp(&y.kinds.len()))
            .then_with(|| x.target.name.cmp(&y.target.name))
    });
    let undecided = eligible.first().is_some_and(|top| {
        eligible.iter().any(|entry| {
            entry.words.len() == top.words.len()
                && entry.target.origin == top.target.origin
                && entry.kinds.len() == top.kinds.len()
                && entry.kinds != top.kinds
        })
    });
    Ranking {
        eligible,
        generic,
        prefer_generic: mixed || undecided,
    }
}

/// The record of the ranked choice, or `None` if nothing fits.
fn ranked_record(
    targets: &DelegationTargets,
    group: TargetGroup,
    request: &SelectionRequest<'_>,
) -> Option<SelectionRecord> {
    let ranking = rank(targets, group, request);
    let task_kind = recorded_kind(targets, request.task_kind);
    let mut specialists = ranking.eligible.into_iter();
    let first = specialists.next();
    if !ranking.prefer_generic
        && let Some(chosen) = first
    {
        let next = specialists
            .next()
            .map(|entry| entry.target)
            .or(ranking.generic);
        return Some(SelectionRecord {
            agent: chosen.target.name.clone(),
            origin: chosen.target.origin,
            reason: SelectionReason::Ranked,
            task_kind,
            matched_words: chosen.words.into_iter().collect(),
            next: next.map(|target| target.name.clone()),
            unsuitable: targets.unsuitable.clone(),
        });
    }
    // Either no specialist fits or the generic wins over the fitting ones; the
    // best of those is then the next choice.
    ranking.generic.map(|generic| SelectionRecord {
        agent: generic.name.clone(),
        origin: generic.origin,
        reason: SelectionReason::Generic,
        task_kind,
        matched_words: matched_words(generic, &words_of(request.task))
            .into_iter()
            .collect(),
        next: first.map(|entry| entry.target.name.clone()),
        unsuitable: targets.unsuitable.clone(),
    })
}

/// Chooses the agent for one delegation.
///
/// A named agent is used if it is offered; it is never replaced silently.
/// Without a name the best suitable agent of the requested group wins: the
/// exact task kind first, then origin and matched words, the generic
/// definition if no specialist fits. `project` and `run` definitions win only
/// by name. The result is deterministic, independent of the order of the
/// targets, and always a member of `targets.targets`.
///
/// A continuation without a named agent is not ranked; the caller records it
/// with [`SelectionRecord::continued`].
///
/// # Errors
/// A [`SelectionRefusal`] that says what the caller has to change.
// The refusal carries the complete record of the specialist by contract, and
// this runs once per delegation: boxing it would only complicate the callers.
#[allow(clippy::result_large_err)]
pub fn select_target(
    targets: &DelegationTargets,
    request: &SelectionRequest<'_>,
) -> Result<SelectionRecord, SelectionRefusal> {
    let named = request
        .agent
        .map(str::trim)
        .filter(|agent| !agent.is_empty());
    if let Some(agent) = named {
        if let Some(target) = targets.get(agent) {
            if let Some(specialist) = specialist_instead_of_generic(targets, request) {
                return Err(SelectionRefusal::PreferSpecialist {
                    named: agent.to_owned(),
                    specialist,
                });
            }
            return Ok(SelectionRecord {
                agent: target.name.clone(),
                origin: target.origin,
                reason: SelectionReason::Named,
                task_kind: recorded_kind(targets, request.task_kind),
                matched_words: matched_words(target, &words_of(request.task))
                    .into_iter()
                    .collect(),
                next: None,
                unsuitable: targets.unsuitable.clone(),
            });
        }
        if let Some(target) = targets
            .unsuitable
            .iter()
            .find(|target| target.name == agent)
        {
            return Err(SelectionRefusal::Unsuitable {
                agent: target.name.clone(),
                reason: target.reason.clone(),
            });
        }
        let agent = agent.to_owned();
        let candidates = candidate_names(targets, None);
        return Err(if targets.is_withheld_by_plan_mode(&agent) {
            SelectionRefusal::WithheldByPlanMode { agent, candidates }
        } else {
            SelectionRefusal::NotOffered { agent, candidates }
        });
    }
    let Some(group) = request.role else {
        return Err(SelectionRefusal::MissingRole {
            candidates: candidate_names(targets, None),
        });
    };
    ranked_record(targets, group, request).ok_or_else(|| SelectionRefusal::NoMatch {
        candidates: candidate_names(targets, Some(group)),
        unsuitable: targets.unsuitable.clone(),
    })
}

/// The specialist to start instead of a named generic orchestrator.
///
/// # Returns
/// `Some` only if the named target is an offered generic orchestrator, the
/// user did not name it, the task is not [`MIXED_TASK_KIND`], and the ranking
/// would choose a specialist. Workers are never sent back.
#[must_use]
pub fn specialist_instead_of_generic(
    targets: &DelegationTargets,
    request: &SelectionRequest<'_>,
) -> Option<SelectionRecord> {
    let target = targets.get(request.agent?.trim())?;
    let mixed = request.task_kind.and_then(normalized_kind).as_deref() == Some(MIXED_TASK_KIND);
    if !target.generic
        || request.user_named
        || mixed
        || TargetGroup::of_role_label(&target.role) != Some(TargetGroup::Orchestrator)
    {
        return None;
    }
    ranked_record(targets, TargetGroup::Orchestrator, request)
        .filter(|record| record.reason == SelectionReason::Ranked)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{MAX_TARGET_OFFERS, TargetCandidate, offer_targets};

    fn set(items: &[&str]) -> BTreeSet<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn ids(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_string()).collect()
    }

    fn cand(id: &str, tags: &[&str], model_ready: bool, granted: bool) -> TargetCandidate {
        TargetCandidate {
            id: id.to_string(),
            capability_tags: set(tags),
            model_ready,
            granted,
        }
    }

    fn ready(id: &str, tags: &[&str]) -> TargetCandidate {
        cand(id, tags, true, true)
    }

    fn numbered(count: usize) -> Vec<TargetCandidate> {
        (0..count)
            .map(|index| ready(&format!("t{index:02}"), &["x"]))
            .collect()
    }

    fn allowed_of(candidates: &[TargetCandidate]) -> BTreeSet<String> {
        candidates.iter().map(|c| c.id.clone()).collect()
    }

    #[test]
    fn ungranted_and_not_ready_candidates_are_dropped() {
        let candidates = [
            ready("a", &["x"]),
            cand("b", &["x"], true, false),
            cand("c", &["x"], false, true),
            cand("d", &["x"], false, false),
        ];
        let allowed = allowed_of(&candidates);

        assert_eq!(
            offer_targets(&allowed, &candidates, &set(&["x"]), MAX_TARGET_OFFERS),
            ids(&["a"])
        );
    }

    #[test]
    fn candidates_outside_allowed_are_never_returned() {
        let candidates = [ready("outside", &["x", "y"]), ready("inside", &["x"])];
        let allowed = set(&["inside"]);

        assert_eq!(
            offer_targets(&allowed, &candidates, &set(&["x", "y"]), MAX_TARGET_OFFERS),
            ids(&["inside"])
        );
    }

    #[test]
    fn empty_allowed_returns_empty() {
        let candidates = [ready("a", &["x"]), ready("b", &["x"])];

        assert!(offer_targets(&set(&[]), &candidates, &set(&["x"]), MAX_TARGET_OFFERS).is_empty());
    }

    #[test]
    fn tag_matches_order_the_result_and_zero_matches_are_dropped() {
        let candidates = [
            ready("a", &["x"]),
            ready("b", &["x", "y"]),
            ready("c", &[]),
            ready("d", &["z"]),
        ];
        let allowed = allowed_of(&candidates);

        assert_eq!(
            offer_targets(&allowed, &candidates, &set(&["x", "y"]), MAX_TARGET_OFFERS),
            ids(&["b", "a"])
        );
    }

    #[test]
    fn zero_one_eight_and_nine_eligible_targets() {
        let none: Vec<TargetCandidate> = Vec::new();
        assert!(offer_targets(&set(&[]), &none, &set(&[]), MAX_TARGET_OFFERS).is_empty());

        let one = numbered(1);
        assert_eq!(
            offer_targets(&allowed_of(&one), &one, &set(&["x"]), MAX_TARGET_OFFERS),
            ids(&["t00"])
        );

        let eight = numbered(8);
        let eight_allowed = allowed_of(&eight);
        assert_eq!(
            offer_targets(&eight_allowed, &eight, &set(&["x"]), MAX_TARGET_OFFERS),
            ids(&["t00", "t01", "t02", "t03", "t04", "t05", "t06", "t07"])
        );

        let nine = numbered(9);
        let nine_allowed = allowed_of(&nine);
        let capped = offer_targets(&nine_allowed, &nine, &set(&["x"]), 9);
        assert_eq!(capped.len(), MAX_TARGET_OFFERS);
        assert_eq!(
            capped,
            ids(&["t00", "t01", "t02", "t03", "t04", "t05", "t06", "t07"])
        );
        assert_eq!(
            offer_targets(&nine_allowed, &nine, &set(&["x"]), usize::MAX).len(),
            MAX_TARGET_OFFERS
        );
    }

    #[test]
    fn k_limits_the_result_below_the_cap() {
        let nine = numbered(9);
        let allowed = allowed_of(&nine);

        assert_eq!(
            offer_targets(&allowed, &nine, &set(&["x"]), 3),
            ids(&["t00", "t01", "t02"])
        );
    }

    #[test]
    fn k_zero_returns_empty() {
        let candidates = [ready("a", &["x"]), ready("b", &["x"])];
        let allowed = allowed_of(&candidates);

        assert!(offer_targets(&allowed, &candidates, &set(&["x"]), 0).is_empty());
    }

    #[test]
    fn deterministic_ties_are_ordered_by_id() {
        let forward = [ready("a", &["x"]), ready("b", &["x"]), ready("c", &["x"])];
        let mut reversed = forward.clone();
        reversed.reverse();
        let allowed = allowed_of(&forward);

        let first = offer_targets(&allowed, &forward, &set(&["x"]), 2);
        let second = offer_targets(&allowed, &reversed, &set(&["x"]), 2);

        assert_eq!(first, ids(&["a", "b"]));
        assert_eq!(first, second);
    }

    #[test]
    fn duplicate_ids_are_returned_once_at_their_best_position() {
        let candidates = [
            ready("a", &["x"]),
            ready("b", &["x"]),
            ready("a", &["x", "y"]),
            ready("c", &[]),
        ];
        let allowed = allowed_of(&candidates);

        // Sorted: a(score 2), b(1), a(1). The second "a" is skipped and does
        // not consume a slot, so k = 2 yields a and b. "c" matches nothing.
        assert_eq!(
            offer_targets(&allowed, &candidates, &set(&["x", "y"]), 2),
            ids(&["a", "b"])
        );
        assert_eq!(
            offer_targets(&allowed, &candidates, &set(&["x", "y"]), MAX_TARGET_OFFERS),
            ids(&["a", "b"])
        );
    }
}

#[cfg(test)]
mod selection_tests {
    use super::{
        MIXED_TASK_KIND, SelectionReason, SelectionRecord, SelectionRefusal, SelectionRequest,
        TargetGroup, TargetOrigin, UnsuitableTarget, select_target, specialist_instead_of_generic,
    };
    use crate::capabilities::{DelegationTargetInfo, DelegationTargets};

    fn owned(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    fn orchestrator(
        name: &str,
        origin: TargetOrigin,
        kinds: &[&str],
        keywords: &[&str],
    ) -> DelegationTargetInfo {
        DelegationTargetInfo {
            name: name.to_owned(),
            role: "child-orchestrator".to_owned(),
            origin,
            task_kinds: owned(kinds),
            keywords: owned(keywords),
            ..DelegationTargetInfo::default()
        }
    }

    fn generic_root() -> DelegationTargetInfo {
        DelegationTargetInfo {
            name: "root-orchestrator".to_owned(),
            role: "root-orchestrator".to_owned(),
            origin: TargetOrigin::BuiltIn,
            generic: true,
            ..DelegationTargetInfo::default()
        }
    }

    fn visible(targets: Vec<DelegationTargetInfo>) -> DelegationTargets {
        DelegationTargets {
            targets,
            ..DelegationTargets::default()
        }
    }

    fn ask<'a>(task_kind: Option<&'a str>, task: &'a str) -> SelectionRequest<'a> {
        SelectionRequest {
            role: Some(TargetGroup::Orchestrator),
            task_kind,
            task,
            ..SelectionRequest::default()
        }
    }

    fn name_it<'a>(
        agent: &'a str,
        task_kind: Option<&'a str>,
        task: &'a str,
    ) -> SelectionRequest<'a> {
        SelectionRequest {
            agent: Some(agent),
            role: None,
            ..ask(task_kind, task)
        }
    }

    fn chosen(
        targets: &DelegationTargets,
        request: &SelectionRequest<'_>,
    ) -> Option<(String, SelectionReason)> {
        select_target(targets, request)
            .ok()
            .map(|record| (record.agent, record.reason))
    }

    fn ranked(name: &str) -> Option<(String, SelectionReason)> {
        Some((name.to_owned(), SelectionReason::Ranked))
    }

    fn generic() -> Option<(String, SelectionReason)> {
        Some(("root-orchestrator".to_owned(), SelectionReason::Generic))
    }

    #[test]
    fn labels_and_groups_are_stable() {
        let labels: Vec<&str> = [
            TargetOrigin::Owner,
            TargetOrigin::BuiltIn,
            TargetOrigin::Bundled,
            TargetOrigin::Project,
            TargetOrigin::Run,
        ]
        .into_iter()
        .map(TargetOrigin::as_str)
        .collect();
        assert_eq!(labels, ["owner", "built-in", "bundled", "project", "run"]);
        assert!(TargetOrigin::Owner < TargetOrigin::Run);
        assert_eq!(TargetOrigin::default(), TargetOrigin::Run);
        for (label, group) in [
            ("root-orchestrator", Some(TargetGroup::Orchestrator)),
            ("child-orchestrator", Some(TargetGroup::Orchestrator)),
            ("worker", Some(TargetGroup::Worker)),
            ("uia-worker", Some(TargetGroup::Worker)),
            ("agent-steward", None),
            ("user-interface", None),
            ("", None),
        ] {
            assert_eq!(TargetGroup::of_role_label(label), group, "{label}");
        }
    }

    /// One row per ranking criterion of the exact kind: the winner differs
    /// from the loser only from this criterion on.
    #[test]
    fn an_exact_kind_ranks_by_origin_words_kinds_and_name() {
        let coding = |name: &str, origin, extra: &[&str], keywords: &[&str]| {
            let mut kinds = vec!["coding"];
            kinds.extend(extra);
            orchestrator(name, origin, &kinds, keywords)
        };
        let task = "bitte das rust modul umbauen";
        let rows = [
            (
                "origin before words",
                coding("z-owner", TargetOrigin::Owner, &["x"], &[]),
                coding("a-built-in", TargetOrigin::BuiltIn, &[], &["rust", "modul"]),
            ),
            (
                "built-in before bundled",
                coding("z-built-in", TargetOrigin::BuiltIn, &[], &[]),
                coding("a-bundled", TargetOrigin::Bundled, &[], &["rust"]),
            ),
            (
                "more words",
                coding("z-words", TargetOrigin::Owner, &["x"], &["rust", "modul"]),
                coding("a-words", TargetOrigin::Owner, &[], &["rust"]),
            ),
            (
                "fewer kinds",
                coding("z-kinds", TargetOrigin::Owner, &[], &["rust"]),
                coding("a-kinds", TargetOrigin::Owner, &["x"], &["rust"]),
            ),
            (
                "name",
                coding("a-name", TargetOrigin::Owner, &[], &[]),
                coding("b-name", TargetOrigin::Owner, &[], &[]),
            ),
        ];
        for (label, winner, loser) in rows {
            let name = winner.name.clone();
            let next = loser.name.clone();
            let mut targets = visible(vec![loser, generic_root(), winner]);
            let request = ask(Some("Coding"), task);
            let forward = select_target(&targets, &request);
            targets.targets.reverse();
            assert_eq!(forward, select_target(&targets, &request), "{label}");
            let record = forward.ok();
            assert_eq!(
                record.as_ref().map(|record| record.agent.as_str()),
                Some(name.as_str()),
                "{label}"
            );
            assert_eq!(record.and_then(|record| record.next), Some(next), "{label}");
        }
    }

    #[test]
    fn project_and_run_definitions_win_only_by_name() {
        let task = "rust modul umbauen und testen";
        let words = ["rust", "modul", "umbauen", "testen"];
        let targets = visible(vec![
            orchestrator("repo-coding", TargetOrigin::Project, &["coding"], &words),
            orchestrator("run-coding", TargetOrigin::Run, &["coding"], &words),
            orchestrator(
                "coding-orchestrator",
                TargetOrigin::BuiltIn,
                &["coding"],
                &[],
            ),
            generic_root(),
        ]);
        assert_eq!(
            chosen(&targets, &ask(Some("coding"), task)),
            ranked("coding-orchestrator")
        );
        assert_eq!(chosen(&targets, &ask(None, task)), generic());
        for name in ["repo-coding", "run-coding"] {
            assert_eq!(
                chosen(&targets, &name_it(name, Some("coding"), task)),
                Some((name.to_owned(), SelectionReason::Named))
            );
        }
    }

    #[test]
    fn a_name_used_twice_counts_with_its_least_trusted_origin() {
        let targets = visible(vec![
            orchestrator("coding", TargetOrigin::Owner, &["coding"], &[]),
            orchestrator("coding", TargetOrigin::Project, &["coding"], &[]),
            generic_root(),
        ]);
        assert_eq!(chosen(&targets, &ask(Some("coding"), "")), generic());
    }

    #[test]
    fn without_a_known_kind_a_specialist_needs_two_words() {
        let targets = visible(vec![
            orchestrator(
                "research-orchestrator",
                TargetOrigin::BuiltIn,
                &["research"],
                &["quellen", "web suche"],
            ),
            generic_root(),
        ]);
        for (task, expected) in [
            ("finde quellen dazu", generic()),
            // "research" is keyword, kind and name at once and counts once.
            ("research bitte", generic()),
            // The words of an entry must stand next to each other.
            ("suche im web nach quellen", generic()),
            ("Quellen per Web-Suche", ranked("research-orchestrator")),
        ] {
            assert_eq!(chosen(&targets, &ask(None, task)), expected, "{task}");
            assert_eq!(
                chosen(&targets, &ask(Some("unheard-of"), task)),
                expected,
                "{task}"
            );
        }
    }

    #[test]
    fn words_rank_before_origin_without_a_kind() {
        let targets = visible(vec![
            orchestrator("mine", TargetOrigin::Owner, &["a"], &["übersicht", "daten"]),
            orchestrator(
                "bundled",
                TargetOrigin::Bundled,
                &["b"],
                &["übersicht", "daten", "trend"],
            ),
            generic_root(),
        ]);
        let record = select_target(&targets, &ask(None, "Trend-Übersicht der Daten")).ok();
        assert_eq!(
            record.as_ref().map(|record| record.agent.as_str()),
            Some("bundled")
        );
        assert_eq!(
            record.map(|record| record.matched_words),
            Some(owned(&["daten", "trend", "übersicht"]))
        );
    }

    #[test]
    fn a_tie_between_different_kinds_goes_to_the_generic() {
        let task = "bericht mit tabelle";
        let words = ["bericht", "tabelle"];
        let tied = vec![
            orchestrator("a-first", TargetOrigin::BuiltIn, &["coding"], &words),
            orchestrator("b-second", TargetOrigin::BuiltIn, &["research"], &words),
        ];
        let mut with_generic = tied.clone();
        with_generic.push(generic_root());
        let record = select_target(&visible(with_generic), &ask(None, task)).ok();
        assert_eq!(
            record.map(|record| (record.agent, record.reason, record.next)),
            Some((
                "root-orchestrator".to_owned(),
                SelectionReason::Generic,
                Some("a-first".to_owned())
            ))
        );
        assert_eq!(
            select_target(&visible(tied), &ask(None, task)),
            Err(SelectionRefusal::NoMatch {
                candidates: owned(&["a-first", "b-second"]),
                unsuitable: Vec::new(),
            })
        );

        // The same kinds: the name decides.
        let same = visible(vec![
            orchestrator("b-second", TargetOrigin::BuiltIn, &["coding"], &words),
            orchestrator("a-first", TargetOrigin::BuiltIn, &["coding"], &words),
            generic_root(),
        ]);
        assert_eq!(chosen(&same, &ask(None, task)), ranked("a-first"));
    }

    #[test]
    fn mixed_work_goes_to_the_generic() {
        let targets = visible(vec![
            orchestrator(
                "coding-orchestrator",
                TargetOrigin::Owner,
                &["coding"],
                &["rust", "modul"],
            ),
            generic_root(),
        ]);
        let record = select_target(&targets, &ask(Some(MIXED_TASK_KIND), "rust modul")).ok();
        assert_eq!(
            record.map(|record| (record.agent, record.task_kind, record.next)),
            Some((
                "root-orchestrator".to_owned(),
                Some(MIXED_TASK_KIND.to_owned()),
                Some("coding-orchestrator".to_owned())
            ))
        );
    }

    #[test]
    fn a_named_generic_orchestrator_is_sent_back_for_a_specialist() {
        let targets = visible(vec![
            orchestrator(
                "coding-orchestrator",
                TargetOrigin::BuiltIn,
                &["coding"],
                &[],
            ),
            generic_root(),
        ]);
        let habit = name_it("root-orchestrator", Some("coding"), "modul umbauen");
        let specialist = specialist_instead_of_generic(&targets, &habit);
        assert_eq!(
            specialist
                .as_ref()
                .map(|record| (record.agent.as_str(), record.reason)),
            Some(("coding-orchestrator", SelectionReason::Ranked))
        );
        assert_eq!(
            select_target(&targets, &habit).err(),
            specialist.map(|specialist| SelectionRefusal::PreferSpecialist {
                named: "root-orchestrator".to_owned(),
                specialist,
            })
        );

        let accepted = Some(("root-orchestrator".to_owned(), SelectionReason::Named));
        let by_user = SelectionRequest {
            user_named: true,
            ..habit
        };
        assert_eq!(chosen(&targets, &by_user), accepted);
        for (kind, task) in [
            (Some(MIXED_TASK_KIND), "modul umbauen"),
            (None, "irgendetwas"),
        ] {
            let request = name_it("root-orchestrator", kind, task);
            assert_eq!(chosen(&targets, &request), accepted, "{kind:?}");
        }
    }

    #[test]
    fn a_named_generic_worker_is_never_sent_back() {
        let worker = |name: &str, generic, kinds: &[&str]| DelegationTargetInfo {
            role: "uia-worker".to_owned(),
            generic,
            ..orchestrator(name, TargetOrigin::BuiltIn, kinds, &[])
        };
        let targets = visible(vec![
            worker("uia-worker", true, &[]),
            worker("uia-writer", false, &["writing"]),
        ]);
        let request = name_it("uia-worker", Some("writing"), "text");
        assert_eq!(specialist_instead_of_generic(&targets, &request), None);
        assert_eq!(
            chosen(&targets, &request),
            Some(("uia-worker".to_owned(), SelectionReason::Named))
        );
        let unnamed = SelectionRequest {
            agent: None,
            role: Some(TargetGroup::Worker),
            ..request
        };
        assert_eq!(chosen(&targets, &unnamed), ranked("uia-writer"));
    }

    #[test]
    fn the_steward_is_started_only_by_name() {
        let steward = DelegationTargetInfo {
            role: "agent-steward".to_owned(),
            ..orchestrator(
                "agent-steward",
                TargetOrigin::BuiltIn,
                &["definitions"],
                &["agent", "definition"],
            )
        };
        let targets = visible(vec![steward]);
        for role in [TargetGroup::Orchestrator, TargetGroup::Worker] {
            let request = SelectionRequest {
                role: Some(role),
                ..ask(Some("definitions"), "agent definition")
            };
            assert_eq!(
                select_target(&targets, &request),
                Err(SelectionRefusal::NoMatch {
                    candidates: Vec::new(),
                    unsuitable: Vec::new(),
                })
            );
        }
        assert_eq!(
            chosen(&targets, &name_it("agent-steward", None, "")),
            Some(("agent-steward".to_owned(), SelectionReason::Named))
        );
    }

    #[test]
    fn refusals_name_only_visible_targets() {
        let blocked = UnsuitableTarget {
            name: "executor".to_owned(),
            reason: "shell.exec cannot be passed on".to_owned(),
        };
        let targets = DelegationTargets {
            targets: vec![
                generic_root(),
                orchestrator("coding", TargetOrigin::Project, &["coding"], &[]),
            ],
            plan_mode: true,
            withheld_by_plan_mode: vec![orchestrator("writer", TargetOrigin::Owner, &[], &[])],
            unsuitable: vec![blocked.clone()],
        };
        let candidates = owned(&["coding", "root-orchestrator"]);
        let refusal = |agent: &str| select_target(&targets, &name_it(agent, None, "")).err();
        assert_eq!(
            refusal("executor"),
            Some(SelectionRefusal::Unsuitable {
                agent: "executor".to_owned(),
                reason: blocked.reason.clone(),
            })
        );
        assert_eq!(
            refusal("writer"),
            Some(SelectionRefusal::WithheldByPlanMode {
                agent: "writer".to_owned(),
                candidates: candidates.clone(),
            })
        );
        assert_eq!(
            refusal("hidden"),
            Some(SelectionRefusal::NotOffered {
                agent: "hidden".to_owned(),
                candidates: candidates.clone(),
            })
        );
        assert_eq!(
            refusal(" "),
            Some(SelectionRefusal::MissingRole { candidates })
        );
    }

    #[test]
    fn the_record_never_repeats_foreign_text() {
        let targets = visible(vec![generic_root()]);
        let record = select_target(&targets, &ask(Some("geheimes projekt"), "geheimer text")).ok();
        assert_eq!(
            record.as_ref().map(|record| record.task_kind.clone()),
            Some(None)
        );
        assert_eq!(
            record.map(|record| record.summary()),
            Some("agent=root-orchestrator origin=built-in reason=generic".to_owned())
        );
    }

    #[test]
    fn the_summary_starts_with_agent_origin_and_reason() {
        let mut record = SelectionRecord {
            agent: "coding".to_owned(),
            origin: TargetOrigin::Owner,
            reason: SelectionReason::Ranked,
            task_kind: Some("coding".to_owned()),
            matched_words: owned(&["modul", "rust"]),
            next: Some("root-orchestrator".to_owned()),
            unsuitable: (0..10)
                .map(|index| UnsuitableTarget {
                    name: format!("t{index}"),
                    reason: "fs.write cannot be passed on".to_owned(),
                })
                .collect(),
        };
        assert_eq!(
            record.summary(),
            "agent=coding origin=owner reason=ranked task_kind=coding matched=modul,rust \
             next=root-orchestrator unsuitable=t0,t1,t2,t3,t4,t5,t6,t7,+2"
        );
        record.unsuitable.clear();
        assert!(!record.summary().contains("unsuitable"));

        let target = orchestrator("coding", TargetOrigin::Bundled, &["coding"], &[]);
        assert_eq!(
            SelectionRecord::continued(&target).summary(),
            "agent=coding origin=bundled reason=continued"
        );
    }
}
