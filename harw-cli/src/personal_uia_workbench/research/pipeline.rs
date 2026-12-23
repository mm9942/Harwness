//! Research of one approved topic over several sources, one bounded step at a
//! time: plan, search, read, ask the owner, write the findings.
//!
//! [`next_step`] and [`apply`] decide without any effect, so a restart comes to
//! the same step. The scheduler reserves each step before [`Prepared::start`]
//! and stores the outcome of [`Call::run`]. The model only names searches and
//! sums up page text. It has no tools and chooses neither a website nor a
//! budget. A website outside the owner's list is contacted only after the owner
//! allowed exactly this host for this schedule.

use std::{
    collections::BTreeSet,
    future::{Future, ready},
    num::NonZeroU64,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context, Poll, Waker},
    time::Duration,
};

use harw_config::UiLanguage;
use harw_egress::EgressPolicy;
use harw_knowledge::workbench::{assistant::Notebook, topic::ResearchTopic};
use harw_local_host::build_personal_uia_composer;
use harw_memory::{
    facts::redact,
    learning_gate::looks_like_instruction,
    routing::federation::{RecordSelector, WorkRecordRef},
};
use harw_ops::workbench::agenda::{
    Action, Binding, CandidateState, Entry, Gap, MAX_ASKED, MAX_CANDIDATES, MAX_FETCHES,
    MAX_HIT_BYTES, MAX_HITS, Observation, ReadSource, ResearchAnswer, ResearchCandidate,
    ResearchFinding, ResearchProgress, ResearchQuery, ResearchRun, ResearchSource, ResearchState,
    ResearchStep, ResearchUpdate, Reservation, Status, StepKind,
};
use harw_protocol::uia::{
    AssistantBackgroundMode, AssistantInstanceRef, AssistantResearchMode, CoordinatorRef,
};
use harw_registry_defaults::{research_web::researcher_search, researcher_web_network_scope};
use harw_runtime::{ModelSource, SecretResolver};
use harw_session_host::{HostError, uia_catalog::PersonalUiaRecord};
use harw_tool_web::{
    cache::CacheScope,
    error::{WebToolError, WebToolResult},
    fetch::{WebFetchOptions, WebFetcher},
    search::{SearchQuery, SearchResponse},
};
use harw_tui::i18n::{tr_args_for, tr_for};
use harw_types::{ContentDigest, DeviceId, WorkId};
use jiff::Timestamp;

use crate::{
    personal_uia_grant::Target,
    personal_uia_policy::{self, EffectivePolicy},
    personal_uia_recall::ProcessorRoutePolicy,
};

use super::super::{
    Owner, Session, authorized_owner, denied, digest, jobs::Attempt, links, unavailable, wake,
};
use super::{Started, approved_url, trusted_config};

/// The plan and the findings.
const MAX_MODEL_CALLS: u8 = 2;
const SEARCH_TIMEOUT: Duration = Duration::from_secs(20);
const ATTEMPTS: u32 = 3;
/// All entries of one synthesis as JSON, below the request limit.
const MAX_SENT_BYTES: usize = 14 * 1024;
const MAX_TOPIC_BYTES: usize = 600;
const MAX_HYPOTHESES: usize = 6;
const MAX_LINE_BYTES: usize = 240;
/// Text of each source. A smaller size is used only if the larger one does
/// not fit.
const SOURCE_BYTES: [usize; 5] = [1300, 900, 600, 400, 250];
const MAX_MESSAGE_BYTES: usize = 3000;
/// Gaps named in a notice. The history keeps all of them.
const MAX_NAMED_GAPS: usize = 6;

/// What the owner's settings and answers say about one exact host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in super::super) enum Access {
    Listed,
    /// Allowed by an answer of the owner for this schedule.
    Allowed,
    /// By the owner or the operator. Nothing is asked.
    Refused,
    Ask,
}

/// The websites one schedule may read now.
pub(in super::super) struct Reach {
    role: Arc<EgressPolicy>,
    sources: Option<Vec<String>>,
    decisions: Vec<(String, bool)>,
}

/// The source list which an answer about a website refers to.
pub(in super::super) fn sources_digest(
    policy: &EffectivePolicy,
) -> Result<ContentDigest, HostError> {
    let sources = policy
        .stored
        .as_ref()
        .and_then(|policy| policy.settings.sources.as_ref());
    digest(&("harw.personal-uia.notebook.research-sources/v1", sources))
}

impl Reach {
    pub(in super::super) fn read(
        owner: &Owner<'_>,
        session: &Session<'_>,
        policy: &EffectivePolicy,
        id: &WorkId,
    ) -> Result<Self, HostError> {
        let config =
            trusted_config(owner.home, owner.target.profile_name()).map_err(|_| unavailable())?;
        let role = harw_registry_defaults::researcher_web_policy(&config.network)
            .map_err(|_| unavailable())?;
        let state = &session.state;
        Ok(Self {
            role,
            sources: policy
                .stored
                .as_ref()
                .and_then(|policy| policy.settings.sources.clone()),
            decisions: state
                .agenda
                .domain_decisions(id, sources_digest(policy)?)
                // The answer of a device counts only while it holds the research right.
                .filter(|row| {
                    row.remote.is_none_or(|digest| {
                        state.scheduling.iter().any(|grant| {
                            grant.binding.digest == digest
                                && grant.automation_research
                                && grant.covers(owner.record.config_revision)
                        })
                    })
                })
                .map(|row| (row.host.clone(), row.allowed))
                .collect(),
        })
    }

    /// Open web access of the operator is no permission of the owner. It only
    /// decides whether an unlisted host is worth a question.
    pub(in super::super) fn access(&self, host: &str) -> Access {
        if self.role.check_url(&format!("https://{host}/")).is_err() {
            return Access::Refused;
        }
        let list = self.sources.as_deref().unwrap_or(self.role.allow_hosts());
        if list.iter().any(|listed| listed == host) {
            return Access::Listed;
        }
        match self.decisions.iter().rev().find(|(known, _)| known == host) {
            Some((_, true)) => Access::Allowed,
            Some((_, false)) => Access::Refused,
            None => Access::Ask,
        }
    }
}

/// Whether the owner's policy allows a step of this research now.
pub(in super::super) fn allowed(policy: &EffectivePolicy, row: &Entry, notes: &Notebook) -> bool {
    let Action::Survey { topic, .. } = &row.plan.action else {
        return false;
    };
    let Some(topic) = notes.topic_for_run(topic) else {
        return false;
    };
    let note = notes.resolve(&row.plan.source);
    let labels: Vec<&str> = note
        .and_then(|note| note.title.as_deref())
        .into_iter()
        .chain(
            note.into_iter()
                .flat_map(|note| &note.tags)
                .map(String::as_str),
        )
        .chain([topic.title.as_str()])
        .collect();
    policy.runs(AssistantBackgroundMode::Observe)
        && policy
            .stored
            .as_ref()
            .is_none_or(|policy| policy.settings.research == AssistantResearchMode::Authorized)
        && policy.topic(&labels)
}

/// The exact action an owner reviews. It pins the search service, the model
/// route and the released memories of this moment.
pub(in super::super) fn action(
    owner: &Owner<'_>,
    topic: WorkId,
    only_changes: bool,
    records: &[RecordSelector],
) -> Result<Action, HostError> {
    let profile = owner.target.profile_name();
    let config = trusted_config(owner.home, profile).map_err(|_| unavailable())?;
    let search = researcher_search(&config).map_err(|_| unavailable())?;
    Ok(Action::Survey {
        topic,
        search_host: search.host,
        processor: wake::route(owner.home, profile, owner.record)?,
        only_changes,
        records: super::review_records(owner, records)?,
    })
}

/// Record the owner's answer about one website. The caller verified the owner
/// and saves the notebook. `remote` is the binding of the device that answered.
pub(in super::super) fn decide(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &WorkId,
    host: &str,
    allow: bool,
    remote: Option<ContentDigest>,
) -> Result<(), HostError> {
    let policy = personal_uia_policy::current(owner.catalog, owner.record);
    let sources = sources_digest(&policy)?;
    session
        .state
        .agenda
        .decide_domain(id, host, allow, sources, remote, Timestamp::now())
        .map_err(denied)
}

#[derive(Debug, PartialEq, Eq)]
pub(in super::super) enum Next {
    Step(StepKind),
    /// Ask the owner about these hosts.
    Park(Vec<String>),
    Finish,
}

fn host_of(url: &str) -> Option<String> {
    reqwest::Url::parse(url)
        .ok()
        .and_then(|url| url.host_str().map(str::to_owned))
}

/// The next step of a run. It depends only on the stored progress and the
/// owner's settings, never on page text.
pub(in super::super) fn next_step(
    progress: &ResearchProgress,
    access: &dyn Fn(&str) -> Access,
) -> Next {
    if progress.failed.is_some() {
        return Next::Finish;
    }
    if progress.queries.is_empty() {
        return Next::Step(StepKind::Plan);
    }
    if !progress.web_closed {
        if usize::from(progress.searched) < progress.queries.len() {
            return Next::Step(StepKind::Search(progress.searched));
        }
        if usize::from(progress.fetches) < MAX_FETCHES {
            if let Some(index) = next_page(progress, access) {
                return Next::Step(StepKind::Fetch(index));
            }
            let left = MAX_ASKED.saturating_sub(usize::from(progress.asked));
            let mut hosts = undecided(progress, access);
            hosts.truncate(left);
            if !hosts.is_empty() {
                return Next::Park(hosts);
            }
        }
    }
    if progress.answer.is_none()
        && !progress.model_closed
        && progress.model_calls < MAX_MODEL_CALLS
        && progress.sources.iter().any(|row| !row.passages.is_empty())
    {
        return Next::Step(StepKind::Findings);
    }
    Next::Finish
}

/// The first permitted page. Every host gets one page before a second one.
fn next_page(progress: &ResearchProgress, access: &dyn Fn(&str) -> Access) -> Option<u8> {
    let hosts: Vec<Option<String>> = progress
        .candidates
        .iter()
        .map(|row| host_of(&row.url))
        .collect();
    let used = |host: &str| {
        progress
            .candidates
            .iter()
            .zip(&hosts)
            .filter(|(row, other)| {
                row.state == CandidateState::Used && other.as_deref() == Some(host)
            })
            .count()
    };
    progress
        .candidates
        .iter()
        .zip(&hosts)
        .enumerate()
        .filter(|(_, (row, _))| row.state == CandidateState::Open)
        .filter_map(|(index, (_, host))| {
            let host = host.as_deref()?;
            matches!(access(host), Access::Listed | Access::Allowed).then(|| (used(host), index))
        })
        .min()
        .and_then(|(_, index)| u8::try_from(index).ok())
}

/// Hosts of open results which need an answer, in the order of the results.
fn undecided(progress: &ResearchProgress, access: &dyn Fn(&str) -> Access) -> Vec<String> {
    let mut hosts: Vec<String> = Vec::new();
    for row in &progress.candidates {
        if row.state != CandidateState::Open {
            continue;
        }
        if let Some(host) = host_of(&row.url)
            && !hosts.contains(&host)
            && access(&host) == Access::Ask
        {
            hosts.push(host);
        }
    }
    hosts
}

/// Leave out every open page of one host for this run and say why.
pub(in super::super) fn skip_host(progress: &mut ResearchProgress, host: &str, gap: Gap) {
    let mut found = false;
    for row in &mut progress.candidates {
        if row.state == CandidateState::Open && host_of(&row.url).as_deref() == Some(host) {
            row.state = CandidateState::Skipped;
            found = true;
        }
    }
    if found {
        progress.miss(gap, Some(host));
    }
}

/// Record the hosts which the owner or the operator refused.
pub(in super::super) fn screen(progress: &mut ResearchProgress, access: &dyn Fn(&str) -> Access) {
    let hosts: BTreeSet<String> = progress
        .candidates
        .iter()
        .filter(|row| row.state == CandidateState::Open)
        .filter_map(|row| host_of(&row.url))
        .collect();
    for host in hosts {
        if access(&host) == Access::Refused {
            skip_host(progress, &host, Gap::Refused);
        }
    }
}

/// The open question is over. Hosts without an answer stay unread.
pub(in super::super) fn expire(progress: &mut ResearchProgress) {
    let Some(parked) = progress.parked.take() else {
        return;
    };
    for host in &parked.hosts {
        if !parked.decided.contains(host) {
            skip_host(progress, host, Gap::PendingDomain);
        }
    }
}

fn fits(kind: StepKind, step: &ResearchStep) -> bool {
    step.valid()
        && match step {
            ResearchStep::Plan { .. } => kind == StepKind::Plan,
            ResearchStep::Hits { .. } => matches!(kind, StepKind::Search(_)),
            ResearchStep::Source { .. } => matches!(kind, StepKind::Fetch(_)),
            ResearchStep::Findings { .. } => kind == StepKind::Findings,
            ResearchStep::Failed { model, .. } => *model == kind.model(),
        }
}

/// Take over the result of one step. A failed step leaves a gap and is never
/// tried again.
pub(in super::super) fn apply(
    progress: &mut ResearchProgress,
    kind: StepKind,
    step: ResearchStep,
    search_host: &str,
) {
    let step = if fits(kind, &step) {
        step
    } else {
        ResearchStep::Failed {
            model: kind.model(),
            gap: Gap::Untrusted,
            tokens: None,
        }
    };
    if kind.model() {
        let used = match &step {
            ResearchStep::Plan { tokens, .. }
            | ResearchStep::Findings { tokens, .. }
            | ResearchStep::Failed { tokens, .. } => *tokens,
            _ => None,
        };
        progress.model_calls = progress.model_calls.saturating_add(1);
        progress.tokens = progress
            .tokens
            .zip(used)
            .map(|(sum, used)| sum.saturating_add(used));
    }
    match kind {
        StepKind::Plan | StepKind::Findings => {}
        StepKind::Search(index) => progress.searched = index.saturating_add(1),
        StepKind::Fetch(index) => {
            progress.fetches = progress.fetches.saturating_add(1);
            if let Some(row) = progress.candidates.get_mut(usize::from(index)) {
                row.state = CandidateState::Used;
            }
        }
    }
    match (kind, step) {
        (_, ResearchStep::Plan { queries, .. }) => progress.queries = queries,
        (_, ResearchStep::Findings { answer, .. }) => progress.answer = Some(answer),
        (StepKind::Search(query), ResearchStep::Hits { urls }) => {
            for url in urls {
                if progress.candidates.len() < MAX_CANDIDATES
                    && !progress.candidates.iter().any(|row| row.url == url)
                {
                    progress.candidates.push(ResearchCandidate {
                        url,
                        query,
                        state: CandidateState::Open,
                    });
                }
            }
        }
        (
            StepKind::Fetch(index),
            ResearchStep::Source {
                measurement,
                passages,
            },
        ) => {
            let term = term_of(progress, index).unwrap_or_default();
            progress.sources.push(ReadSource {
                term,
                measurement,
                passages,
            });
        }
        // No result may rest on a withdrawn memory, so the run ends here too.
        (StepKind::Plan, ResearchStep::Failed { gap, .. })
        | (
            StepKind::Findings,
            ResearchStep::Failed {
                gap: gap @ Gap::SourceWithdrawn,
                ..
            },
        ) => progress.failed = Some(gap),
        (StepKind::Findings, ResearchStep::Failed { gap, .. }) => {
            progress.model_closed = true;
            progress.miss(gap, None);
        }
        (StepKind::Search(_), ResearchStep::Failed { gap, .. }) => {
            progress.miss(gap, Some(search_host));
        }
        (StepKind::Fetch(index), ResearchStep::Failed { gap, .. }) => {
            let url = progress
                .candidates
                .get(usize::from(index))
                .map(|row| row.url.clone());
            progress.miss(gap, url.as_deref());
        }
        // `fits` admits no other pair.
        _ => {}
    }
}

fn term_of(progress: &ResearchProgress, candidate: u8) -> Option<String> {
    let row = progress.candidates.get(usize::from(candidate))?;
    progress
        .queries
        .get(usize::from(row.query))
        .map(|query| query.term.clone())
}

/// The result of a finished run without its notice. A run which read nothing
/// is partial, and that is not the same as a run without a finding. The caller
/// adds the references to its memories.
pub(in super::super) fn outcome(
    mut progress: ResearchProgress,
    access: &dyn Fn(&str) -> Access,
) -> Result<ResearchRun, Gap> {
    if let Some(gap) = progress.failed {
        return Err(gap);
    }
    // More hosts than one run may ask about. A run that used up its pages or
    // its budget misses no decision, so it does not name them.
    if !progress.web_closed && usize::from(progress.fetches) < MAX_FETCHES {
        for host in undecided(&progress, access) {
            skip_host(&mut progress, &host, Gap::PendingDomain);
        }
    }
    let ResearchAnswer {
        findings,
        updates,
        open,
        next_step,
        uncited,
    } = progress.answer.unwrap_or_default();
    let partial = !progress.gaps.is_empty() || uncited > 0 || progress.sources.is_empty();
    Ok(ResearchRun {
        queries: progress.queries,
        observations: progress
            .sources
            .into_iter()
            .map(|row| ResearchSource {
                term: row.term,
                measurement: row.measurement,
            })
            .collect(),
        findings,
        hypothesis_updates: updates,
        open,
        gaps: progress.gaps,
        uncited,
        next_step,
        message: None,
        tokens: progress.tokens,
        memories: Vec::new(),
        state: if partial {
            ResearchState::Partial
        } else {
            ResearchState::Complete
        },
    })
}

pub(in super::super) fn language(home: &Path) -> UiLanguage {
    crate::onboarding::setup_language(home).unwrap_or_default()
}

fn gap_word(language: UiLanguage, gap: Gap) -> &'static str {
    let (key, english) = match gap {
        Gap::Refused => ("uia_research.gap_refused", "not allowed"),
        Gap::Unreachable => ("uia_research.gap_unreachable", "not reachable"),
        Gap::Timeout => ("uia_research.gap_timeout", "no answer in time"),
        Gap::Redirect => ("uia_research.gap_redirect", "redirected elsewhere"),
        Gap::Gone => ("uia_research.gap_gone", "page no longer exists"),
        Gap::Stale => ("uia_research.gap_stale", "only an old copy"),
        Gap::TooLarge => ("uia_research.gap_too_large", "page too large"),
        Gap::Unsupported => ("uia_research.gap_unsupported", "unreadable format"),
        Gap::Untrusted => ("uia_research.gap_untrusted", "unusable answer"),
        Gap::Interrupted => ("uia_research.gap_interrupted", "interrupted"),
        Gap::BudgetExhausted => ("uia_research.gap_budget", "limit used up"),
        Gap::PendingDomain => ("uia_research.gap_pending", "without your decision"),
        Gap::SourceWithdrawn => ("uia_research.gap_source_withdrawn", "memory withdrawn"),
    };
    tr_for(language, key, english)
}

/// Text of the notice, rendered once with the result. It names hosts, and only
/// the history shows complete addresses.
pub(in super::super) fn message(language: UiLanguage, topic: &str, run: &ResearchRun) -> String {
    let mut lines = vec![tr_args_for(
        language,
        "uia_research.title",
        "Research on {topic}",
        &[("topic", topic)],
    )];
    let pages = run.observations.len().to_string();
    if run.observations.is_empty() {
        lines.push(
            tr_for(
                language,
                "uia_research.nothing_checked",
                "No source could be checked, so there is no statement about the topic.",
            )
            .to_owned(),
        );
    } else if run.findings.is_empty() {
        lines.push(tr_args_for(
            language,
            "uia_research.no_finding",
            "No finding in the checked pages: {count}",
            &[("count", pages.as_str())],
        ));
    }
    for finding in &run.findings {
        let mut hosts: Vec<String> = Vec::new();
        for row in &run.observations {
            if finding.evidence.contains(&row.measurement.response_digest)
                && let Some(host) = host_of(&row.measurement.url)
                && !hosts.contains(&host)
            {
                hosts.push(host);
            }
        }
        lines.push(format!("- {} ({})", finding.text, hosts.join(", ")));
    }
    let updates = run
        .hypothesis_updates
        .iter()
        .filter(|row| !row.refused)
        .count();
    if updates > 0 {
        lines.push(tr_args_for(
            language,
            "uia_research.updates",
            "Suggested changes to hypotheses in the topic: {count}",
            &[("count", updates.to_string().as_str())],
        ));
    }
    if !run.gaps.is_empty() {
        let mut names: Vec<String> = Vec::new();
        for row in &run.gaps {
            let word = gap_word(language, row.gap);
            let host = row
                .subject
                .as_deref()
                .map(|subject| host_of(subject).unwrap_or_else(|| subject.to_owned()));
            let name = host.map_or_else(|| word.to_owned(), |host| format!("{host} ({word})"));
            if !names.contains(&name) {
                names.push(name);
            }
        }
        let more = names.len().saturating_sub(MAX_NAMED_GAPS);
        names.truncate(MAX_NAMED_GAPS);
        let mut names = names.join(", ");
        if more > 0 {
            names.push_str(&format!(" (+{more})"));
        }
        lines.push(tr_args_for(
            language,
            "uia_research.gaps",
            "Not checked: {names}",
            &[("names", names.as_str())],
        ));
    }
    if run.uncited > 0 {
        lines.push(tr_args_for(
            language,
            "uia_research.uncited",
            "Statements left out because no source supports them: {count}",
            &[("count", run.uncited.to_string().as_str())],
        ));
    }
    if !run.open.is_empty() {
        lines.push(tr_args_for(
            language,
            "uia_wakes.open",
            "Open points: {points}",
            &[("points", run.open.join(" | ").as_str())],
        ));
    }
    if let Some(step) = &run.next_step {
        lines.push(tr_args_for(
            language,
            "uia_wakes.next_step",
            "Possible next step: {step}",
            &[("step", step.as_str())],
        ));
    }
    cut(&redact(&lines.join("\n")), MAX_MESSAGE_BYTES).to_owned()
}

/// The question to the owner. It names exactly the hosts and nothing that a
/// page said.
pub(in super::super) fn question(language: UiLanguage, topic: &str, hosts: &[String]) -> String {
    let title = tr_args_for(
        language,
        "uia_research.ask",
        "The research on {topic} found pages on websites outside your list: {hosts}",
        &[("topic", topic), ("hosts", hosts.join(", ").as_str())],
    );
    let how = tr_for(
        language,
        "uia_research.ask_how",
        "Open this research under the automations and allow or refuse each website. Nothing is requested there before. Without an answer the research goes on without these websites.",
    );
    format!("{title}\n{how}")
}

/// One line without credentials, at most `limit` bytes.
fn clip(text: &str, limit: usize) -> String {
    let line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    cut(&redact(&line), limit).to_owned()
}

fn cut(text: &str, limit: usize) -> &str {
    if text.len() <= limit {
        return text;
    }
    let end = (0..=limit)
        .rev()
        .find(|index| text.is_char_boundary(*index))
        .unwrap_or(0);
    text.get(..end).unwrap_or_default()
}

/// Owned copy of everything one model call needs without the notebook lock.
pub(in super::super) struct Material {
    device: DeviceId,
    instance: AssistantInstanceRef,
    record: PersonalUiaRecord,
    id: WorkId,
    binding: Binding,
    approval: ContentDigest,
    processor: ContentDigest,
    question: String,
    topic: Vec<String>,
    /// References only. Both model calls check them, and only the findings
    /// read their text, directly before the request.
    records: Vec<WorkRecordRef>,
    ask: Ask,
}

enum Ask {
    Plan,
    Findings {
        hypotheses: Vec<(WorkId, String)>,
        previous: Vec<String>,
        /// Response digest and text of each page.
        sources: Vec<(ContentDigest, String)>,
    },
}

/// One step with everything it needs, collected before its reservation.
pub(in super::super) enum Prepared {
    Search {
        host: String,
        query: String,
    },
    Fetch {
        url: String,
        term: String,
    },
    Think(Box<Material>),
    /// The website is no longer permitted.
    Refused,
}

/// Collect one step under the notebook lock. The caller authorized the row.
pub(in super::super) fn prepare(
    owner: &Owner<'_>,
    session: &Session<'_>,
    progress: &ResearchProgress,
    kind: StepKind,
    reach: &Reach,
) -> Result<Prepared, HostError> {
    let state = &session.state;
    let row = state
        .agenda
        .find(&progress.schedule)
        .ok_or(HostError::NotFound)?;
    let Action::Survey {
        topic,
        search_host,
        processor,
        records,
        ..
    } = &row.plan.action
    else {
        return Err(HostError::Revoked);
    };
    match kind {
        StepKind::Search(index) => {
            let query = progress
                .queries
                .get(usize::from(index))
                .ok_or_else(unavailable)?;
            return Ok(Prepared::Search {
                host: search_host.clone(),
                query: query.query.clone(),
            });
        }
        StepKind::Fetch(index) => {
            let page = progress
                .candidates
                .get(usize::from(index))
                .ok_or_else(unavailable)?;
            let permitted = host_of(&page.url).is_some_and(|host| {
                matches!(reach.access(&host), Access::Listed | Access::Allowed)
            });
            return Ok(if permitted {
                Prepared::Fetch {
                    url: page.url.clone(),
                    term: term_of(progress, index).ok_or_else(unavailable)?,
                }
            } else {
                Prepared::Refused
            });
        }
        StepKind::Plan | StepKind::Findings => {}
    }
    let topic = state.notes.topic_for_run(topic).ok_or(HostError::Revoked)?;
    let ask = if kind == StepKind::Plan {
        Ask::Plan
    } else {
        findings_ask(row, topic, progress)
    };
    Ok(Prepared::Think(Box::new(Material {
        device: owner.target.member().device.clone(),
        instance: AssistantInstanceRef {
            key: owner.record.instance.clone(),
            coordinator: CoordinatorRef {
                node: owner.record.coordinator_node.clone(),
                key_fingerprint: owner.record.coordinator_key,
                epoch: owner.epoch,
            },
        },
        record: owner.record.clone(),
        id: row.plan.id.clone(),
        binding: row.binding.clone(),
        approval: row.approval,
        processor: *processor,
        question: redact(row.source_text(&state.notes).ok_or(HostError::Revoked)?),
        topic: topic_lines(topic),
        records: records.clone(),
        ask,
    })))
}

fn topic_lines(topic: &ResearchTopic) -> Vec<String> {
    let mut lines = vec![
        format!("Title: {}", topic.title),
        format!("Objective: {}", topic.objective),
    ];
    if !topic.questions.is_empty() {
        lines.push(format!("Questions: {}", topic.questions.join(" | ")));
    }
    if !topic.gaps.is_empty() {
        lines.push(format!("Known gaps: {}", topic.gaps.join(" | ")));
    }
    lines
        .iter()
        .map(|line| clip(line, MAX_TOPIC_BYTES))
        .collect()
}

fn findings_ask(row: &Entry, topic: &ResearchTopic, progress: &ResearchProgress) -> Ask {
    let pages = progress
        .sources
        .iter()
        .filter(|row| !row.passages.is_empty())
        .map(|row| {
            let host = host_of(&row.measurement.url).unwrap_or_default();
            (
                row.measurement.response_digest,
                format!("{host}: {}", row.passages.join(" | ")),
            )
        })
        .collect();
    Ask::Findings {
        hypotheses: topic
            .hypotheses
            .iter()
            .take(MAX_HYPOTHESES)
            .map(|row| (row.id.clone(), clip(&row.statement, MAX_LINE_BYTES)))
            .collect(),
        previous: row
            .last_research()
            .map(|(_, run)| {
                run.findings
                    .iter()
                    .map(|row| clip(&row.text, MAX_LINE_BYTES))
                    .collect()
            })
            .unwrap_or_default(),
        sources: pages,
    }
}

/// Shorten the text of all sources evenly until one request holds them.
fn fit(used: usize, sources: Vec<(ContentDigest, String)>) -> Vec<(ContentDigest, String)> {
    let sent = |text: &str| serde_json::to_string(text).map_or(usize::MAX, |json| json.len());
    let mut fitted = sources;
    for limit in SOURCE_BYTES {
        for (_, text) in &mut fitted {
            *text = cut(text, limit).to_owned();
        }
        // The number and field names around one entry.
        let total = fitted.iter().fold(used, |sum, (_, text)| {
            sum.saturating_add(sent(text)).saturating_add(32)
        });
        if total <= MAX_SENT_BYTES {
            break;
        }
    }
    fitted
}

type SearchFuture = Pin<Box<dyn Future<Output = WebToolResult<SearchResponse>> + Send>>;

/// One started step.
pub(in super::super) enum Call {
    Search(SearchFuture),
    Fetch(Started),
    Think(Box<Material>),
}

/// The outcome of one step. None is unknown use, never zero.
pub(in super::super) struct StepAnswer {
    pub(in super::super) step: ResearchStep,
    pub(in super::super) model_calls: Option<u64>,
    pub(in super::super) tokens: Option<u64>,
}

impl Prepared {
    /// Start a web request under the live owner, source and lease fences. A
    /// model call only starts in [`Call::run`], after its own check.
    pub(in super::super) fn start(self, owner: &Owner<'_>) -> Result<Call, Gap> {
        let profile = owner.target.profile_name();
        match self {
            Self::Refused => Err(Gap::Refused),
            Self::Think(material) => Ok(Call::Think(material)),
            Self::Fetch { url, term } => {
                super::begin(owner.home, profile, &url, &term).map(Call::Fetch)
            }
            Self::Search { host, query } => {
                begin_search(owner.home, profile, &host, query).map(Call::Search)
            }
        }
    }
}

/// Send one query to the approved search service. As in [`super::begin`] the
/// first poll happens here, inside the guards of the caller.
fn begin_search(
    home: &Path,
    profile: &str,
    approved: &str,
    query: String,
) -> Result<SearchFuture, Gap> {
    let config = trusted_config(home, profile)?;
    let search = researcher_search(&config).map_err(|_| Gap::Refused)?;
    if search.host != approved {
        return Err(Gap::Refused);
    }
    let scope = researcher_web_network_scope(&search.policy);
    // A search neither reads nor writes this cache.
    let fetcher = WebFetcher::new(
        search.policy,
        home.join("research-web"),
        WebFetchOptions::default(),
    )
    .map_err(|_| Gap::Unreachable)?
    .scoped(scope, CacheScope::unbound(), None);
    let config = search.config;
    let query = SearchQuery {
        query,
        max_results: u8::try_from(MAX_HITS).unwrap_or(1),
        site: None,
    };
    let mut response: SearchFuture =
        Box::pin(async move { harw_tool_web::search::search(&fetcher, &config, &query).await });
    if let Poll::Ready(result) = response
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        response = Box::pin(ready(result));
    }
    Ok(response)
}

fn search_gap(error: &WebToolError) -> Gap {
    match error {
        WebToolError::EgressDenied { .. }
        | WebToolError::NotConfigured { .. }
        | WebToolError::SchemeNotAllowed { .. }
        | WebToolError::RedirectHostNotAllowed { .. } => Gap::Refused,
        WebToolError::UpstreamTimeout { .. } => Gap::Timeout,
        WebToolError::Http(error) if error.is_timeout() => Gap::Timeout,
        WebToolError::ResponseTooLarge { .. } => Gap::TooLarge,
        _ => Gap::Unreachable,
    }
}

/// Addresses which the owner could read as they are. Titles and descriptions
/// of the search service are no evidence and are dropped here.
fn hits(response: SearchResponse) -> Result<ResearchStep, Gap> {
    let shape = EgressPolicy::new(Vec::new(), false)
        .map_err(|_| Gap::Refused)?
        .with_open_public(true);
    let mut urls: Vec<String> = Vec::new();
    for result in response.results {
        let Ok(url) = approved_url(&shape, &result.url) else {
            continue;
        };
        let url = url.as_url().to_string();
        if url.len() <= MAX_HIT_BYTES && urls.len() < MAX_HITS && !urls.contains(&url) {
            urls.push(url);
        }
    }
    Ok(ResearchStep::Hits { urls })
}

impl Call {
    /// Finish one step without any lock. Nothing is stored or delivered here.
    pub(in super::super) async fn run(self, home: &Path, attempt: &Attempt) -> StepAnswer {
        let web = |step: Result<ResearchStep, Gap>| StepAnswer {
            step: step.unwrap_or_else(|gap| ResearchStep::Failed {
                model: false,
                gap,
                tokens: None,
            }),
            model_calls: None,
            tokens: None,
        };
        match self {
            Self::Search(response) => {
                web(match tokio::time::timeout(SEARCH_TIMEOUT, response).await {
                    Ok(Ok(response)) => hits(response),
                    Ok(Err(error)) => Err(search_gap(&error)),
                    Err(_) => Err(Gap::Timeout),
                })
            }
            Self::Fetch(started) => {
                web(started
                    .observe_with_passages()
                    .await
                    .map(|(measurement, passages)| ResearchStep::Source {
                        measurement,
                        passages,
                    }))
            }
            // A failure before the request costs nothing.
            Self::Think(material) => {
                think(home, *material, attempt)
                    .await
                    .unwrap_or_else(|gap| StepAnswer {
                        step: ResearchStep::Failed {
                            model: true,
                            gap,
                            tokens: Some(0),
                        },
                        model_calls: Some(0),
                        tokens: Some(0),
                    })
            }
        }
    }
}

/// The authority of one running model call. Its check runs around the request.
struct Live {
    home: PathBuf,
    target: Target,
    epoch: NonZeroU64,
    id: WorkId,
    binding: Binding,
    approval: ContentDigest,
    reservation: Reservation,
    processor: ContentDigest,
    records: Vec<WorkRecordRef>,
    /// Set once a check found a memory withdrawn.
    withdrawn: Arc<AtomicBool>,
}

impl Live {
    /// The check around one request.
    fn guard(self) -> Arc<dyn Fn() -> bool + Send + Sync> {
        Arc::new(move || self.current())
    }

    /// The text of the released memories for the request that writes the
    /// findings. None without any memory. A failure names the reason and never
    /// a memory.
    fn released(&self) -> Result<Option<String>, Gap> {
        if self.records.is_empty() {
            return Ok(None);
        }
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            // The outer result is about the owner, the inner one about the
            // memories. Only the inner one can be a withdrawal.
            let opened = authorized_owner(&self.home, &self.target, None, |owner| {
                if owner.epoch != self.epoch {
                    return Err(HostError::Revoked);
                }
                Ok(super::open_records(owner, &self.records))
            });
            match opened {
                Ok(Ok(text)) => return Ok(text),
                Err(HostError::Busy(_)) | Ok(Err(HostError::Busy(_))) => {}
                Ok(Err(error)) if super::lasting(&error) => return Err(Gap::SourceWithdrawn),
                Ok(Err(_)) | Err(_) => return Err(Gap::Unreachable),
            }
        }
        Err(Gap::Unreachable)
    }

    /// Another short notebook change does not end a step.
    fn current(&self) -> bool {
        for attempt in 0..ATTEMPTS {
            if attempt > 0 {
                std::thread::sleep(Duration::from_millis(20));
            }
            match self.check() {
                Err(HostError::Busy(_)) => {}
                result => return result.unwrap_or(false),
            }
        }
        false
    }

    fn check(&self) -> Result<bool, HostError> {
        authorized_owner(&self.home, &self.target, None, |owner| {
            if owner.epoch != self.epoch {
                return Ok(false);
            }
            let mut session =
                Session::existing(owner.dir, owner.scope)?.ok_or(HostError::Revoked)?;
            let binding = owner.enrollment(&session)?;
            links::look(&links::Sight::owner(owner, &binding), &mut session.state);
            let row = session
                .state
                .agenda
                .find(&self.id)
                .ok_or(HostError::NotFound)?;
            if binding != self.binding
                || row.binding != binding
                || row.approval != self.approval
                || owner.approval(&binding, &row.plan)? != self.approval
                || row.status != Status::Scheduled
                || row.reservation != Some(self.reservation)
                || !row.source_live(&session.state.notes)
            {
                return Ok(false);
            }
            owner.require_live(row.plan.expires_at)?;
            let policy = personal_uia_policy::current(owner.catalog, owner.record);
            if !allowed(&policy, row, &session.state.notes) {
                return Ok(false);
            }
            // Before the route, because a memory is released for one model.
            if !super::records_stand(owner, &self.records)? {
                self.withdrawn.store(true, Ordering::Release);
                return Ok(false);
            }
            Ok(
                wake::route(owner.home, owner.target.profile_name(), owner.record)?
                    == self.processor,
            )
        })
    }
}

/// Ask the model once. The caller holds no lock.
async fn think(home: &Path, material: Material, attempt: &Attempt) -> Result<StepAnswer, Gap> {
    let requested = Some(material.instance.key.instance_id.as_str());
    let target = Target::open(home, &material.device, requested)
        .await
        .map_err(|_| Gap::Unreachable)?;
    if target.record() != &material.record {
        return Err(Gap::Stale);
    }
    match wake::route(home, target.profile_name(), target.record()) {
        Ok(current) if current == material.processor => {}
        // The memories were released for the model of the review.
        Ok(_) if !material.records.is_empty() => return Err(Gap::SourceWithdrawn),
        _ => return Err(Gap::Refused),
    }
    let mut composer = composer(home, &target, &material.instance).map_err(|_| Gap::Unreachable)?;
    let processor = composer
        .recall_processor_route()
        .map(str::to_owned)
        .ok_or(Gap::Unreachable)?;
    let withdrawn = Arc::new(AtomicBool::new(false));
    let live = Live {
        home: home.to_owned(),
        target,
        epoch: attempt.epoch,
        id: material.id,
        binding: material.binding,
        approval: material.approval,
        reservation: attempt.reservation,
        processor: material.processor,
        records: material.records,
        withdrawn: Arc::clone(&withdrawn),
    };
    let (question, topic) = (material.question, material.topic);
    let (value, sent, answered, timed_out, tokens) = match material.ask {
        Ask::Plan => {
            let reply = composer
                .compose_personal_research_plan(&processor, &question, &topic, live.guard())
                .await;
            let tokens = reply.tokens;
            let queries = reply.value.map(|plan| {
                plan.queries
                    .into_iter()
                    .map(|row| ResearchQuery {
                        query: row.query,
                        term: row.term,
                    })
                    // A credential never leaves as a search.
                    .filter(|row| clean(&row.query) && clean(&row.term) && row.valid())
                    .collect::<Vec<_>>()
            });
            let step = queries
                .filter(|queries| !queries.is_empty())
                .map(|queries| ResearchStep::Plan { queries, tokens });
            (
                step,
                reply.sent,
                reply.answered,
                reply.timed_out,
                reply.tokens,
            )
        }
        Ask::Findings {
            hypotheses,
            previous,
            sources,
        } => {
            let (ids, statements): (Vec<WorkId>, Vec<String>) = hypotheses.into_iter().unzip();
            let released = live.released()?;
            let mut used = serde_json::to_string(&(&question, &topic, &statements, &previous))
                .map_or(usize::MAX, |json| json.len());
            if let Some(text) = &released {
                let sent = serde_json::to_string(text).map_or(usize::MAX, |json| json.len());
                // The field name around the text.
                used = used.saturating_add(sent).saturating_add(32);
            }
            let (pages, texts): (Vec<ContentDigest>, Vec<String>) =
                fit(used, sources).into_iter().unzip();
            let reply = composer
                .compose_personal_research_findings(
                    &processor,
                    &question,
                    &topic,
                    &statements,
                    &previous,
                    &texts,
                    released.as_deref(),
                    live.guard(),
                )
                .await;
            let tokens = reply.tokens;
            let step = reply.value.map(|value| {
                let mut answer = ResearchAnswer {
                    uncited: value.dropped,
                    open: value.open,
                    next_step: value.next_step,
                    ..ResearchAnswer::default()
                };
                for row in value.findings {
                    keep_finding(&mut answer, row.text, evidence(&pages, &row.sources));
                }
                for row in value.updates {
                    let update = row
                        .hypothesis
                        .checked_sub(1)
                        .and_then(|index| ids.get(index))
                        .map(|id| ResearchUpdate {
                            hypothesis: id.clone(),
                            status: row.status,
                            reason: row.reason,
                            evidence: evidence(&pages, &row.sources),
                            refused: false,
                        });
                    keep_update(&mut answer, update);
                }
                tidy(&mut answer);
                ResearchStep::Findings { answer, tokens }
            });
            (
                step,
                reply.sent,
                reply.answered,
                reply.timed_out,
                reply.tokens,
            )
        }
    };
    // A request which was sent may have been charged without a reported use.
    let tokens = if sent { tokens } else { Some(0) };
    let gap = if withdrawn.load(Ordering::Acquire) {
        Gap::SourceWithdrawn
    } else if sent && timed_out {
        Gap::Timeout
    } else if sent && answered {
        Gap::Untrusted
    } else {
        Gap::Unreachable
    };
    Ok(StepAnswer {
        step: value.unwrap_or(ResearchStep::Failed {
            model: true,
            gap,
            tokens,
        }),
        model_calls: Some(u64::from(sent)),
        tokens,
    })
}

/// Neither credentials nor instructions of a page go any further.
fn clean(text: &str) -> bool {
    redact(text) == text && !looks_like_instruction(text)
}

/// The pages behind the numbers of the model. Equal pages count once.
fn evidence(pages: &[ContentDigest], numbers: &[usize]) -> Vec<ContentDigest> {
    let mut found = Vec::new();
    for page in numbers
        .iter()
        .filter_map(|number| pages.get(number.checked_sub(1)?))
    {
        if !found.contains(page) {
            found.push(*page);
        }
    }
    found
}

fn keep_finding(answer: &mut ResearchAnswer, text: String, evidence: Vec<ContentDigest>) {
    if clean(&text) && !evidence.is_empty() {
        answer.findings.push(ResearchFinding { text, evidence });
    } else {
        answer.uncited = answer.uncited.saturating_add(1);
    }
}

fn keep_update(answer: &mut ResearchAnswer, update: Option<ResearchUpdate>) {
    match update {
        Some(update) if clean(&update.reason) && !update.evidence.is_empty() => {
            answer.updates.push(update);
        }
        _ => answer.uncited = answer.uncited.saturating_add(1),
    }
}

/// The same check for the lines without a source.
fn tidy(answer: &mut ResearchAnswer) {
    let before = answer.open.len() + usize::from(answer.next_step.is_some());
    answer.open.retain(|line| clean(line));
    answer.next_step = answer.next_step.take().filter(|line| clean(line));
    let after = answer.open.len() + usize::from(answer.next_step.is_some());
    answer.uncited = answer
        .uncited
        .saturating_add(u8::try_from(before.saturating_sub(after)).unwrap_or(u8::MAX));
}

/// The private composer of this instance on its configured model.
fn composer(
    home: &Path,
    target: &Target,
    instance: &AssistantInstanceRef,
) -> Result<harw_runtime::PersonalUiaComposer, HostError> {
    let record = target.record();
    let selected = record.model_route.as_ref().ok_or(HostError::Revoked)?;
    let profile = harw_home::profile_dir(home, target.profile_name()).map_err(|_| unavailable())?;
    let policy = ProcessorRoutePolicy::new(home, &profile)?;
    let config = policy.load()?;
    let resolver =
        crate::secret_store::open_personal_uia_secret_resolver(home, &config, &selected.provider)
            .map_err(|_| HostError::Revoked)?
            .map(|resolver| Arc::new(resolver) as Arc<dyn SecretResolver + Send + Sync>);
    build_personal_uia_composer(
        instance,
        record,
        policy.spec().clone(),
        ModelSource::Configured,
        resolver,
    )
    .map_err(|_| HostError::Revoked)
}

/// The final result as the calendar stores it.
pub(in super::super) fn observation(result: Result<ResearchRun, Gap>) -> Observation {
    match result {
        Ok(run) => Observation::Research(Box::new(run)),
        Err(gap) => Observation::Unavailable(gap),
    }
}

#[cfg(test)]
mod memory_tests {
    use super::*;

    /// A run whose only page was read, before its findings.
    fn read() -> Result<ResearchProgress, Gap> {
        let now = Timestamp::UNIX_EPOCH;
        let url = "https://a.example.org/";
        let text = "The price is 5";
        let mut progress = ResearchProgress::new(
            WorkId::from_str("survey"),
            ContentDigest::of(b"approval"),
            now,
            now,
        );
        progress.queries = vec![ResearchQuery {
            query: "heat pump price".into(),
            term: "price".into(),
        }];
        progress.searched = 1;
        progress.model_calls = 1;
        progress.sources = vec![ReadSource {
            term: "price".into(),
            measurement: harw_ops::workbench::agenda::measure(
                url,
                "price",
                now,
                "text/plain",
                None,
                ContentDigest::of(text.as_bytes()),
                text,
            )?,
            passages: vec![text.into()],
        }];
        Ok(progress)
    }

    #[test]
    fn a_withdrawn_memory_ends_the_run_and_another_failure_keeps_its_pages() -> Result<(), Gap> {
        let listed = |_: &str| Access::Listed;
        let ended = |gap| -> Result<ResearchProgress, Gap> {
            let mut progress = read()?;
            assert_eq!(
                next_step(&progress, &listed),
                Next::Step(StepKind::Findings)
            );
            let step = ResearchStep::Failed {
                model: true,
                gap,
                tokens: None,
            };
            apply(
                &mut progress,
                StepKind::Findings,
                step,
                "search.example.org",
            );
            assert_eq!(next_step(&progress, &listed), Next::Finish);
            // The use of the request is unknown, not zero.
            assert_eq!(progress.tokens, None);
            Ok(progress)
        };
        let withdrawn = ended(Gap::SourceWithdrawn)?;
        assert_eq!(
            outcome(withdrawn, &listed).err(),
            Some(Gap::SourceWithdrawn)
        );
        let run = outcome(ended(Gap::Timeout)?, &listed)?;
        assert_eq!(run.state, ResearchState::Partial);
        assert_eq!(run.observations.len(), 1);
        assert_eq!(run.gaps[0].gap, Gap::Timeout);
        assert!(run.memories.is_empty());
        Ok(())
    }

    #[test]
    fn a_withdrawn_memory_before_the_plan_starts_no_search() -> Result<(), Gap> {
        let mut progress = read()?;
        progress.queries.clear();
        let step = ResearchStep::Failed {
            model: true,
            gap: Gap::SourceWithdrawn,
            tokens: Some(0),
        };
        let listed = |_: &str| Access::Listed;
        apply(&mut progress, StepKind::Plan, step, "search.example.org");
        assert_eq!(next_step(&progress, &listed), Next::Finish);
        assert_eq!(outcome(progress, &listed).err(), Some(Gap::SourceWithdrawn));
        Ok(())
    }
}

#[cfg(test)]
mod tests;
