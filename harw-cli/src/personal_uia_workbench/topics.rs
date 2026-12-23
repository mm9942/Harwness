//! Research topics of a personal instance, for the shared remote review and
//! for local commands.
//!
//! The `notebook share` release of the device decides about reading and
//! writing. Evidence can only name a measured run from a schedule of the same
//! enrollment, and the host itself reads its source, digest and time. A topic
//! never creates a schedule, wake time, job or network request.

use std::{collections::HashMap, fs::File, io::Read, path::Path, sync::Arc};

use harw_knowledge::workbench::{
    assistant::valid_id,
    topic::{
        Availability, EvidenceRef, Hypothesis, HypothesisStatus, HypothesisText, ObservedSource,
        ResearchTopic, Stance, TopicChange, TopicContent, TopicRefusal, TopicState,
    },
};
use harw_memory::facts::redact;
use harw_ops::workbench::agenda::{Binding, Notification, Observation};
use harw_protocol::uia::{
    ASSISTANT_DOMAIN_REVIEW_SECS, ASSISTANT_TOPIC_EVIDENCE_PAGE, ASSISTANT_TOPICS_PAGE,
    AssistantEvidenceStance, AssistantEvidenceState, AssistantHypothesis, AssistantHypothesisActor,
    AssistantHypothesisProposal, AssistantHypothesisStatus, AssistantHypothesisStep,
    AssistantInstanceRef, AssistantTopic, AssistantTopicChange, AssistantTopicEdit as Edit,
    AssistantTopicEvidence, AssistantTopicRow, AssistantTopicState,
    AssistantTopicsAction as Action, AssistantTopicsReply, AssistantTopicsRequest,
    AssistantTopicsResult as Reply, DefinitionRef,
};
use harw_session_host::{
    AssistantAdmission, AssistantNotebookWitness, AssistantTopicsProvider, HostError, SessionHost,
    uia_catalog::PersonalUiaRecord,
};
use harw_types::{ContentDigest, WorkId};
use jiff::{SignedDuration, Timestamp};
use serde_json::{Value, json};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

use super::{
    Owner, Session, denied,
    setup::{Opened, Source, Witness, identity},
    standing_approval,
    store::{Snapshot, State},
    unavailable,
};

const MAX_INPUT: u64 = 64 * 1024;

type Projection = (AssistantTopicsReply, Box<dyn AssistantNotebookWitness>);

/// Its key exists only in this process, so a restart ends every open review.
struct Topics {
    key: Zeroizing<[u8; 32]>,
    sources: HashMap<AssistantInstanceRef, Source>,
}

impl AssistantTopicsProvider for Topics {
    fn execute(
        &self,
        admission: &AssistantAdmission,
        record: &PersonalUiaRecord,
        request: &AssistantTopicsRequest,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        let source = self
            .sources
            .get(admission.instance())
            .ok_or(HostError::Revoked)?;
        let opened = source.open(
            record,
            admission.member(),
            admission.grant_revision(),
            admission.expires_at(),
        )?;
        source.topics(
            opened,
            record,
            request,
            &self.key,
            admission.expires_at(),
            attached,
        )
    }
}

impl Source {
    pub(crate) fn install_topics(
        host: &SessionHost,
        home: &Path,
        remote: &Path,
        pinned: &File,
        profile: &str,
        instances: impl Iterator<Item = (AssistantInstanceRef, Arc<File>)>,
    ) -> Result<(), HostError> {
        let mut sources = HashMap::new();
        let identity = identity(pinned)?;
        for (instance, directory) in instances {
            let source = Source {
                home: home.to_owned(),
                remote: remote.to_owned(),
                profile: profile.to_owned(),
                identity,
                instance: instance.clone(),
                directory,
            };
            if sources.insert(instance, source).is_some() {
                return Err(HostError::Revoked);
            }
        }
        let mut key = Zeroizing::new([0_u8; 32]);
        getrandom::fill(&mut key[..]).map_err(|_| unavailable())?;
        host.install_persistent_uia_topics(Arc::new(Topics { key, sources }))
    }

    fn topics(
        &self,
        opened: Opened<'_>,
        record: &PersonalUiaRecord,
        request: &AssistantTopicsRequest,
        key: &[u8; 32],
        expires_at: Timestamp,
        attached: &dyn Fn() -> bool,
    ) -> Result<Projection, HostError> {
        request.validate().map_err(|_| HostError::Revoked)?;
        let Opened {
            mut session,
            mut snapshot,
            binding,
            scope,
        } = opened;
        let share = session
            .state
            .sharing
            .iter()
            .find(|share| share.binding == binding)
            .ok_or(HostError::Revoked)?;
        let sharing_revision = share.revision;
        let writable = share.writable;
        let checked_at = Timestamp::now();
        if request.instance != self.instance
            || request.definition != record.definition
            || request.config_revision != record.config_revision
            || request.grant_revision != binding.grant_revision
            || !record.is_active()
            || checked_at >= expires_at
            || request
                .sharing_revision
                .is_some_and(|revision| revision != sharing_revision)
            || (matches!(
                request.action,
                Action::Preview { .. } | Action::Apply { .. }
            ) && !writable)
            || !attached()
        {
            return Err(HostError::Revoked);
        }
        let seal = Seal {
            key,
            scope,
            binding: &binding,
            instance: &request.instance,
            definition: &request.definition,
            config_revision: request.config_revision,
            sharing_revision,
        };
        let (result, until) = match &request.action {
            Action::Page { .. } | Action::Get { .. } | Action::Evidence { .. } => {
                (read(&session.state, &request.action)?, expires_at)
            }
            Action::Preview { change } => decide(
                &mut session.state,
                &seal,
                change,
                None,
                checked_at,
                expires_at,
            )?,
            Action::Apply {
                change,
                review,
                review_until,
            } => decide(
                &mut session.state,
                &seal,
                change,
                Some((review.as_str(), *review_until)),
                checked_at,
                expires_at,
            )?,
        };
        let reply = AssistantTopicsReply {
            instance: self.instance.clone(),
            definition: record.definition.clone(),
            config_revision: record.config_revision,
            grant_revision: binding.grant_revision,
            sharing_revision,
            checked_at,
            expires_at,
            writable,
            result,
        };
        // An answer the peer would refuse must not follow a commit.
        reply
            .validate_for(request)
            .map_err(|_| HostError::Revoked)?;
        if let (Reply::Applied { replay: false, .. }, Action::Apply { review_until, .. }) =
            (&reply.result, &request.action)
        {
            session.save_guarded(*review_until, None, || {
                self.current().is_ok() && snapshot.confirm(&self.directory).is_ok() && attached()
            })?;
            snapshot = Snapshot::capture(&self.directory)?;
        }
        self.current()?;
        snapshot.confirm(&self.directory)?;
        if !attached() || Timestamp::now() >= until {
            return Err(HostError::Revoked);
        }
        Ok((
            reply,
            Box::new(Witness {
                source: self.clone(),
                snapshot,
                until,
            }),
        ))
    }
}

/// Everything a review stays bound to besides the exact change.
struct Seal<'a> {
    key: &'a [u8; 32],
    scope: ContentDigest,
    binding: &'a Binding,
    instance: &'a AssistantInstanceRef,
    definition: &'a DefinitionRef,
    config_revision: std::num::NonZeroU64,
    sharing_revision: std::num::NonZeroU64,
}

impl Seal<'_> {
    fn review(
        &self,
        change: &AssistantTopicChange,
        source: Option<&ObservedSource>,
        until: Timestamp,
    ) -> Result<String, HostError> {
        let reviewed = Zeroizing::new(
            serde_json::to_vec(&(
                "harw.personal-uia.topics.review/v1",
                self.scope,
                self.binding,
                self.instance,
                self.definition,
                self.config_revision,
                self.sharing_revision,
                change,
                source,
                until,
            ))
            .map_err(|_| HostError::Revoked)?,
        );
        Ok(blake3::keyed_hash(self.key, &reviewed).to_hex().to_string())
    }
}

fn status(value: HypothesisStatus) -> AssistantHypothesisStatus {
    match value {
        HypothesisStatus::Open => AssistantHypothesisStatus::Open,
        HypothesisStatus::Supported => AssistantHypothesisStatus::Supported,
        HypothesisStatus::Weakened => AssistantHypothesisStatus::Weakened,
        HypothesisStatus::Rejected => AssistantHypothesisStatus::Rejected,
    }
}

fn count(rows: usize) -> Result<u8, HostError> {
    u8::try_from(rows).map_err(|_| HostError::Revoked)
}

fn row(topic: &ResearchTopic) -> Result<AssistantTopicRow, HostError> {
    Ok(AssistantTopicRow {
        id: topic.id.as_str().to_owned(),
        revision: topic.revision,
        title: topic.title.clone(),
        state: match topic.state {
            TopicState::Active => AssistantTopicState::Active,
            TopicState::Paused => AssistantTopicState::Paused,
            TopicState::Closed => AssistantTopicState::Closed,
        },
        updated_at: topic.updated_at,
        next_review_at: topic.next_review_at,
        questions: count(topic.questions.len())?,
        hypotheses: count(topic.hypotheses.len())?,
        evidence: count(topic.evidence.len())?,
        needs_review: topic.needs_review(),
    })
}

fn hypothesis(topic: &ResearchTopic, row: &Hypothesis) -> Result<AssistantHypothesis, HostError> {
    let related = |wanted: &dyn Fn(&EvidenceRef) -> bool| {
        count(
            topic
                .evidence
                .iter()
                .filter(|reference| reference.hypothesis.as_ref() == Some(&row.id))
                .filter(|reference| wanted(reference))
                .count(),
        )
    };
    let decision = &row.decision;
    Ok(AssistantHypothesis {
        id: row.id.as_str().to_owned(),
        statement: row.statement.clone(),
        status: status(decision.status),
        reason: decision.reason.clone(),
        reviewed_at: decision.reason.is_some().then_some(decision.at),
        supporting: related(&|reference| reference.stance == Some(Stance::For))?,
        opposing: related(&|reference| reference.stance == Some(Stance::Against))?,
        unavailable: related(&|reference| reference.state != Availability::Available)?,
        needs_review: row.needs_review(),
        proposal: row
            .proposal
            .as_ref()
            .map(|proposal| AssistantHypothesisProposal {
                status: status(proposal.status),
                reason: proposal.reason.clone(),
                proposed_at: proposal.at,
            }),
        // A proposal never becomes a decision, so only the owner decides.
        history: row
            .history
            .iter()
            .map(|step| AssistantHypothesisStep {
                status: status(step.status),
                reason: step.reason.clone(),
                at: step.at,
                by: AssistantHypothesisActor::Owner,
            })
            .collect(),
    })
}

fn detail(topic: &ResearchTopic) -> Result<AssistantTopic, HostError> {
    Ok(AssistantTopic {
        row: row(topic)?,
        objective: topic.objective.clone(),
        questions: topic.questions.clone(),
        hypotheses: topic
            .hypotheses
            .iter()
            .map(|row| hypothesis(topic, row))
            .collect::<Result<_, _>>()?,
        baseline: topic.baseline.clone(),
        gaps: topic.gaps.clone(),
        stopping: topic.stopping.clone(),
    })
}

fn evidence(row: &EvidenceRef) -> AssistantTopicEvidence {
    AssistantTopicEvidence {
        hypothesis: row.hypothesis.as_ref().map(|id| id.as_str().to_owned()),
        stance: row.stance.map(|stance| match stance {
            Stance::For => AssistantEvidenceStance::For,
            Stance::Against => AssistantEvidenceStance::Against,
        }),
        schedule: row.schedule.as_str().to_owned(),
        run: row.run.clone(),
        digest: row.digest,
        url: row.url.clone(),
        observed_at: row.observed_at,
        state: match row.state {
            Availability::Available => AssistantEvidenceState::Available,
            Availability::Withdrawn => AssistantEvidenceState::Withdrawn,
            Availability::Expired => AssistantEvidenceState::Expired,
        },
    }
}

/// Latest change first.
fn listed(state: &State, closed: bool) -> Vec<&ResearchTopic> {
    let mut rows = state
        .notes
        .topics()
        .iter()
        .filter(|topic| closed || topic.state != TopicState::Closed)
        .collect::<Vec<_>>();
    rows.sort_by_key(|topic| std::cmp::Reverse(topic.updated_at));
    rows
}

fn find<'a>(state: &'a State, id: &str) -> Result<&'a ResearchTopic, HostError> {
    let key = WorkId::try_from_str(id).map_err(|_| HostError::NotFound)?;
    state.notes.topics().get(&key).ok_or(HostError::NotFound)
}

fn read(state: &State, action: &Action) -> Result<Reply, HostError> {
    match action {
        Action::Page { offset, closed } => {
            let mut visible = listed(state, *closed)
                .into_iter()
                .skip(usize::from(*offset));
            let rows = visible
                .by_ref()
                .take(ASSISTANT_TOPICS_PAGE)
                .map(row)
                .collect::<Result<Vec<_>, _>>()?;
            Ok(Reply::Topics {
                next_offset: visible
                    .next()
                    .is_some()
                    .then_some(*offset + ASSISTANT_TOPICS_PAGE as u16),
                rows,
            })
        }
        Action::Get { id } => Ok(Reply::Topic {
            topic: Box::new(detail(find(state, id)?)?),
        }),
        Action::Evidence { id, offset } => {
            let topic = find(state, id)?;
            let mut visible = topic.evidence.iter().rev().skip(usize::from(*offset));
            let rows = visible
                .by_ref()
                .take(ASSISTANT_TOPIC_EVIDENCE_PAGE)
                .map(evidence)
                .collect();
            Ok(Reply::Evidence {
                id: id.clone(),
                revision: topic.revision,
                next_offset: visible
                    .next()
                    .is_some()
                    .then_some(*offset + ASSISTANT_TOPIC_EVIDENCE_PAGE as u16),
                rows,
            })
        }
        Action::Preview { .. } | Action::Apply { .. } => Err(HostError::Revoked),
    }
}

/// The measurement of one run from a schedule of this enrollment. A foreign,
/// missing, unmeasured or withdrawn run gives the same empty answer.
fn observed(
    state: &State,
    scope: ContentDigest,
    binding: &Binding,
    schedule: &WorkId,
    run: &WorkId,
) -> Result<Option<ObservedSource>, HostError> {
    let Some(entry) = state
        .agenda
        .find(schedule)
        .filter(|entry| &entry.binding == binding)
    else {
        return Ok(None);
    };
    if entry.approval != standing_approval(scope, binding, &entry.plan)? {
        return Err(HostError::Revoked);
    }
    Ok(entry
        .runs
        .iter()
        .find(|row| &row.work_id == run && row.inbox != Notification::Withdrawn)
        .and_then(|row| match &row.observation {
            Observation::Measured(found) => Some(ObservedSource {
                digest: found.matches_digest,
                url: found.url.clone(),
                observed_at: found.observed_at,
            }),
            _ => None,
        }))
}

fn texts(content: &TopicContent) -> impl Iterator<Item = &String> {
    [&content.title, &content.objective]
        .into_iter()
        .chain(&content.questions)
        .chain(content.hypotheses.iter().map(|row| &row.statement))
        .chain(&content.baseline)
        .chain(&content.gaps)
        .chain(&content.stopping)
}

fn secret(text: &str) -> bool {
    redact(text) != text
}

fn credentials(change: &TopicChange) -> bool {
    match change {
        TopicChange::Save { content } => texts(content).any(|text| secret(text)),
        TopicChange::Review { reason, .. } => secret(reason),
        TopicChange::AddEvidence { .. } | TopicChange::SetState { .. } => false,
    }
}

fn topic_change(edit: &Edit, source: Option<ObservedSource>) -> Result<TopicChange, HostError> {
    let key = |id: &str| WorkId::try_from_str(id).map_err(|_| HostError::NotFound);
    Ok(match edit {
        Edit::Save { content } => TopicChange::Save {
            content: TopicContent {
                title: content.title.clone(),
                objective: content.objective.clone(),
                questions: content.questions.clone(),
                hypotheses: content
                    .hypotheses
                    .iter()
                    .map(|row| {
                        Ok(HypothesisText {
                            id: key(&row.id)?,
                            statement: row.statement.clone(),
                        })
                    })
                    .collect::<Result<_, HostError>>()?,
                baseline: content.baseline.clone(),
                gaps: content.gaps.clone(),
                next_review_at: content.next_review_at,
                stopping: content.stopping.clone(),
            },
        },
        Edit::AddEvidence {
            hypothesis,
            stance,
            schedule,
            run,
        } => TopicChange::AddEvidence {
            hypothesis: hypothesis.as_deref().map(key).transpose()?,
            stance: stance.map(|stance| match stance {
                AssistantEvidenceStance::For => Stance::For,
                AssistantEvidenceStance::Against => Stance::Against,
            }),
            schedule: key(schedule)?,
            run: run.clone(),
            source,
        },
        Edit::ReviewHypothesis {
            hypothesis,
            status,
            reason,
        } => TopicChange::Review {
            hypothesis: key(hypothesis)?,
            status: match status {
                AssistantHypothesisStatus::Open => HypothesisStatus::Open,
                AssistantHypothesisStatus::Supported => HypothesisStatus::Supported,
                AssistantHypothesisStatus::Weakened => HypothesisStatus::Weakened,
                AssistantHypothesisStatus::Rejected => HypothesisStatus::Rejected,
            },
            reason: reason.clone(),
        },
        Edit::SetState { state } => TopicChange::SetState {
            state: match state {
                AssistantTopicState::Active => TopicState::Active,
                AssistantTopicState::Paused => TopicState::Paused,
                AssistantTopicState::Closed => TopicState::Closed,
            },
        },
    })
}

/// Stage one change and either review it or accept its confirmation. The
/// second value ends the reply. Only a fresh `Applied` may be saved, after
/// everything else the staged state is dropped.
fn decide(
    state: &mut State,
    seal: &Seal<'_>,
    change: &AssistantTopicChange,
    confirmed: Option<(&str, Timestamp)>,
    now: Timestamp,
    expires_at: Timestamp,
) -> Result<(Reply, Timestamp), HostError> {
    let key = WorkId::try_from_str(&change.id).map_err(|_| HostError::NotFound)?;
    let source = match &change.edit {
        Edit::AddEvidence { schedule, run, .. } => {
            let schedule = WorkId::try_from_str(schedule).map_err(|_| HostError::NotFound)?;
            observed(state, seal.scope, seal.binding, &schedule, run)?
        }
        _ => None,
    };
    let edit = topic_change(&change.edit, source.clone())?;
    let conflict = |current_revision| {
        (
            Reply::Conflict {
                id: change.id.clone(),
                current_revision,
            },
            expires_at,
        )
    };
    let protected = || {
        (
            Reply::Protected {
                id: change.id.clone(),
            },
            expires_at,
        )
    };
    if credentials(&edit) {
        return Ok(protected());
    }
    let current = state.notes.topics().get(&key).map(|topic| topic.revision);
    let receipt = match state.notes.change_topic(&key, change.expected, edit, now) {
        Ok(receipt) => receipt,
        Err(TopicRefusal::Conflict { current }) => return Ok(conflict(current)),
        Err(TopicRefusal::Refused(_)) => return Ok(protected()),
    };
    let latest = now
        .checked_add(SignedDuration::from_secs(ASSISTANT_DOMAIN_REVIEW_SECS))
        .map_err(|_| HostError::Revoked)?
        .min(expires_at);
    let refused = match confirmed {
        // A recorded change has nothing left to review.
        None => receipt.replay,
        // A lost answer is repeated without its expired review.
        Some(_) if receipt.replay => false,
        Some((review, until)) => {
            until <= now
                || until > latest
                || !bool::from(
                    review
                        .as_bytes()
                        .ct_eq(seal.review(change, source.as_ref(), until)?.as_bytes()),
                )
        }
    };
    if refused {
        return Ok(conflict(current));
    }
    if confirmed.is_none() {
        return Ok((
            Reply::Review {
                review: seal.review(change, source.as_ref(), latest)?,
                review_until: latest,
            },
            latest,
        ));
    }
    Ok((
        Reply::Applied {
            id: change.id.clone(),
            revision: receipt.revision,
            current_revision: receipt.current_revision,
            replay: receipt.replay,
        },
        expires_at,
    ))
}

#[derive(Debug, clap::Args)]
pub(super) struct Args {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, clap::Args)]
struct Exact {
    #[arg(long)]
    id: String,
    /// Erwartete Revision aus list oder get.
    #[arg(long)]
    revision: u64,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum Side {
    /// Spricht für die Hypothese.
    For,
    /// Spricht gegen die Hypothese.
    Against,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug)]
enum Conclusion {
    /// Offen.
    Open,
    /// Gestützt.
    Supported,
    /// Geschwächt.
    Weakened,
    /// Verworfen.
    Rejected,
}

#[derive(Debug, clap::Subcommand)]
enum Command {
    /// Legt ein Forschungsthema aus einem vollständigen JSON-Objekt über stdin an.
    ///
    /// Pflichtfelder sind title und objective. Möglich sind questions, hypotheses mit id und
    /// statement, baseline, gaps, next_review_at und stopping. Es wird kein Termin angelegt.
    Create {
        /// Stabile ID (1 bis 80 ASCII-Buchstaben, Ziffern, Bindestrich oder Unterstrich).
        #[arg(long)]
        id: String,
    },
    /// Ersetzt den gesamten Text aus einem vollständigen JSON-Objekt über stdin.
    ///
    /// Der Status geprüfter Hypothesen bleibt erhalten. Eine geprüfte oder belegte Hypothese kann
    /// nicht entfallen.
    Update(Exact),
    /// Zeigt aktive und pausierte Themen, zuletzt geänderte zuerst.
    List {
        /// Auch geschlossene Themen anzeigen.
        #[arg(long)]
        closed: bool,
    },
    /// Zeigt ein Thema mit Hypothesen, Verlauf, Vorschlägen und allen Belegen.
    Get {
        #[arg(long)]
        id: String,
    },
    /// Vermerkt einen gemessenen Lauf eines eigenen Termins als Beleg.
    AddEvidence {
        #[command(flatten)]
        exact: Exact,
        /// Termin-ID der Quellenprüfung.
        #[arg(long)]
        schedule: String,
        /// Arbeits-ID des Laufs aus history.
        #[arg(long)]
        run: String,
        /// Ohne Hypothese gilt der Beleg nur für das Thema.
        #[arg(long, requires = "stance")]
        hypothesis: Option<String>,
        /// Richtung des Belegs für die Hypothese.
        #[arg(long, value_enum, requires = "hypothesis")]
        stance: Option<Side>,
    },
    /// Entscheidet mit Begründung über eine Hypothese und erledigt einen offenen Vorschlag.
    Review {
        #[command(flatten)]
        exact: Exact,
        #[arg(long)]
        hypothesis: String,
        #[arg(long, value_enum)]
        status: Conclusion,
        /// Einzeilige Begründung bis 256 Bytes.
        #[arg(long)]
        reason: String,
    },
    /// Pausiert das Thema.
    Pause(Exact),
    /// Setzt ein pausiertes Thema fort oder öffnet ein geschlossenes wieder.
    Resume(Exact),
    /// Schließt das Thema. Es bleibt lesbar und zählt weiter zur Obergrenze.
    Close(Exact),
}

impl Args {
    /// Whether the command takes the complete topic text from stdin.
    pub(super) fn reads(&self) -> bool {
        matches!(self.command, Command::Create { .. } | Command::Update(_))
    }
}

pub(super) fn read_content(input: impl Read) -> Result<TopicContent, HostError> {
    let mut buffer = Zeroizing::new(Vec::new());
    input.take(MAX_INPUT + 1).read_to_end(&mut buffer)?;
    if buffer.len() as u64 > MAX_INPUT {
        return Err(denied("Das Forschungsthema ist zu groß."));
    }
    let raw = std::str::from_utf8(&buffer).map_err(|_| denied("UTF-8-Text erforderlich."))?;
    let content: TopicContent =
        serde_json::from_str(raw).map_err(|_| denied("Ungültiges JSON des Forschungsthemas."))?;
    if texts(&content).any(|text| secret(text)) {
        return Err(denied("Zugangsdaten gehören nicht ins Notizbuch."));
    }
    Ok(content)
}

fn local_id(value: &str) -> Result<WorkId, HostError> {
    WorkId::try_from_str(value)
        .ok()
        .filter(valid_id)
        .ok_or_else(|| denied("Ungültige ID."))
}

/// The local owner decides directly, like for notes. The expected revision
/// makes a repeated command harmless.
fn commit(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    id: &str,
    expected: u64,
    change: TopicChange,
) -> Result<Value, HostError> {
    let receipt = session
        .state
        .notes
        .change_topic(&local_id(id)?, expected, change, Timestamp::now())
        .map_err(|refusal| denied(&refusal.to_string()))?;
    if !receipt.replay {
        session.save(owner.grant.expires_at)?;
    }
    Ok(json!({"receipt": receipt}))
}

pub(super) fn manage(
    owner: &Owner<'_>,
    session: &mut Session<'_>,
    binding: &Binding,
    args: Args,
    content: Option<TopicContent>,
) -> Result<Value, HostError> {
    let state = |state| TopicChange::SetState { state };
    let (exact, change) = match args.command {
        Command::List { closed } => {
            let rows = listed(&session.state, closed)
                .into_iter()
                .map(row)
                .collect::<Result<Vec<_>, _>>()?;
            return Ok(json!({"topics": rows}));
        }
        Command::Get { id } => {
            let topic = find(&session.state, &id)?;
            let rows = topic
                .evidence
                .iter()
                .rev()
                .map(evidence)
                .collect::<Vec<_>>();
            return Ok(json!({"topic": detail(topic)?, "evidence": rows}));
        }
        Command::Create { id } => (
            Exact { id, revision: 0 },
            TopicChange::Save {
                content: content.ok_or_else(unavailable)?,
            },
        ),
        Command::Update(exact) => {
            // Zero would create a topic.
            if exact.revision == 0 {
                return Err(denied("Zum Anlegen create verwenden."));
            }
            let content = content.ok_or_else(unavailable)?;
            (exact, TopicChange::Save { content })
        }
        Command::AddEvidence {
            exact,
            schedule,
            run,
            hypothesis,
            stance,
        } => {
            let schedule = local_id(&schedule)?;
            let run = WorkId::try_from_str(&run).map_err(|_| denied("Ungültige ID."))?;
            let source = observed(&session.state, owner.scope, binding, &schedule, &run)?;
            (
                exact,
                TopicChange::AddEvidence {
                    hypothesis: hypothesis.as_deref().map(local_id).transpose()?,
                    stance: stance.map(|side| match side {
                        Side::For => Stance::For,
                        Side::Against => Stance::Against,
                    }),
                    schedule,
                    run,
                    source,
                },
            )
        }
        Command::Review {
            exact,
            hypothesis,
            status,
            reason,
        } => {
            if secret(&reason) {
                return Err(denied("Zugangsdaten gehören nicht ins Notizbuch."));
            }
            (
                exact,
                TopicChange::Review {
                    hypothesis: local_id(&hypothesis)?,
                    status: match status {
                        Conclusion::Open => HypothesisStatus::Open,
                        Conclusion::Supported => HypothesisStatus::Supported,
                        Conclusion::Weakened => HypothesisStatus::Weakened,
                        Conclusion::Rejected => HypothesisStatus::Rejected,
                    },
                    reason,
                },
            )
        }
        Command::Pause(exact) => (exact, state(TopicState::Paused)),
        Command::Resume(exact) => (exact, state(TopicState::Active)),
        Command::Close(exact) => (exact, state(TopicState::Closed)),
    };
    commit(owner, session, &exact.id, exact.revision, change)
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use harw_knowledge::workbench::{
        assistant::{AssistantScope, NoteRef, Notebook},
        topic::HypothesisUpdate,
    };
    use harw_ops::workbench::agenda::{
        Action as Work, Agenda, Delta, Entry, Gap, Measurement, Plan, Reservation, Run, Status,
    };
    use harw_protocol::uia::{AssistantTopicContent, AssistantTopicHypothesis};
    use harw_types::DeviceId;
    use std::{
        fs::{self, Permissions},
        num::NonZeroU64,
        os::unix::fs::PermissionsExt as _,
    };

    type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

    struct Fixture {
        state: State,
        scope: ContentDigest,
        binding: Binding,
        instance: AssistantInstanceRef,
        definition: DefinitionRef,
        sharing_revision: NonZeroU64,
        now: Timestamp,
        expires_at: Timestamp,
    }

    fn save(expected: u64, statement: &str) -> AssistantTopicChange {
        change(
            expected,
            Edit::Save {
                content: Box::new(AssistantTopicContent {
                    title: "Rail strike".into(),
                    objective: "Find out\nif trains run".into(),
                    questions: vec!["Which lines?".into()],
                    hypotheses: vec![AssistantTopicHypothesis {
                        id: "h1".into(),
                        statement: statement.into(),
                    }],
                    baseline: Some("Normal timetable".into()),
                    gaps: vec![],
                    next_review_at: None,
                    stopping: vec!["Trip is over".into()],
                }),
            },
        )
    }

    fn change(expected: u64, edit: Edit) -> AssistantTopicChange {
        AssistantTopicChange {
            id: "rail".into(),
            expected,
            edit,
        }
    }

    fn review(expected: u64, status: AssistantHypothesisStatus) -> AssistantTopicChange {
        change(
            expected,
            Edit::ReviewHypothesis {
                hypothesis: "h1".into(),
                status,
                reason: "The operator confirms it".into(),
            },
        )
    }

    fn refer(expected: u64, schedule: &str) -> TestResult<AssistantTopicChange> {
        Ok(change(
            expected,
            Edit::AddEvidence {
                hypothesis: Some("h1".into()),
                stance: Some(AssistantEvidenceStance::For),
                schedule: schedule.into(),
                run: WorkId::try_from_str("work:1")?,
            },
        ))
    }

    fn get() -> Action {
        Action::Get { id: "rail".into() }
    }

    fn page() -> Action {
        Action::Evidence {
            id: "rail".into(),
            offset: 0,
        }
    }

    impl Fixture {
        fn new() -> TestResult<Self> {
            let scope = ContentDigest::of(b"instance");
            let now = Timestamp::now();
            Ok(Self {
                state: State {
                    notes: Notebook::new(AssistantScope::from_catalog_digest(scope)),
                    setup_proposal: None,
                    setup_steps: Vec::new(),
                    agenda: Agenda::default(),
                    enrolled: Vec::new(),
                    sharing: Vec::new(),
                    planning: Vec::new(),
                    scheduling: Vec::new(),
                    diagnosis: Default::default(),
                    watches: Vec::new(),
                },
                scope,
                binding: Binding {
                    device: DeviceId::try_from_str("owner")?,
                    enrollment: 1,
                    grant_revision: NonZeroU64::MIN,
                    digest: ContentDigest::of(b"grant"),
                },
                instance: serde_json::from_value(json!({
                    "key":{"scope":{"issuer":"issuer","issuer_key_fingerprint":vec![1_u8; 32],
                        "tenant":"tenant","user_id":"user"},"instance_id":"assistant"},
                    "coordinator":{"node":"issuer","key_fingerprint":vec![1_u8; 32],"epoch":1}
                }))?,
                definition: serde_json::from_value(
                    json!({"id":"definition","revision":1,"digest":"ab".repeat(32)}),
                )?,
                sharing_revision: NonZeroU64::MIN,
                now,
                expires_at: now.checked_add(SignedDuration::from_secs(3600))?,
            })
        }

        /// Answer on a copy and keep it only like the provider would save it.
        fn call(&mut self, action: Action) -> TestResult<Reply> {
            let mut state: State = serde_json::from_value(serde_json::to_value(&self.state)?)?;
            let seal = Seal {
                key: &[7; 32],
                scope: self.scope,
                binding: &self.binding,
                instance: &self.instance,
                definition: &self.definition,
                config_revision: NonZeroU64::MIN,
                sharing_revision: self.sharing_revision,
            };
            let result = match &action {
                Action::Preview { change } => {
                    decide(&mut state, &seal, change, None, self.now, self.expires_at)?.0
                }
                Action::Apply {
                    change,
                    review,
                    review_until,
                } => {
                    let confirmed = Some((review.as_str(), *review_until));
                    decide(
                        &mut state,
                        &seal,
                        change,
                        confirmed,
                        self.now,
                        self.expires_at,
                    )?
                    .0
                }
                read_only => read(&state, read_only)?,
            };
            let request = AssistantTopicsRequest {
                instance: self.instance.clone(),
                definition: self.definition.clone(),
                config_revision: NonZeroU64::MIN,
                grant_revision: NonZeroU64::MIN,
                sharing_revision: Some(self.sharing_revision),
                action,
            };
            let reply = AssistantTopicsReply {
                instance: self.instance.clone(),
                definition: self.definition.clone(),
                config_revision: NonZeroU64::MIN,
                grant_revision: NonZeroU64::MIN,
                sharing_revision: self.sharing_revision,
                checked_at: self.now,
                expires_at: self.expires_at,
                writable: true,
                result,
            };
            reply.validate_for(&request).map_err(|_| "wire contract")?;
            if matches!(reply.result, Reply::Applied { replay: false, .. }) {
                self.state = state;
            }
            Ok(reply.result)
        }

        fn preview(&mut self, change: &AssistantTopicChange) -> TestResult<(String, Timestamp)> {
            match self.call(Action::Preview {
                change: change.clone(),
            })? {
                Reply::Review {
                    review,
                    review_until,
                } => Ok((review, review_until)),
                _ => Err("no review".into()),
            }
        }

        fn apply(&mut self, change: &AssistantTopicChange) -> TestResult {
            let (review, review_until) = self.preview(change)?;
            match self.call(Action::Apply {
                change: change.clone(),
                review,
                review_until,
            })? {
                Reply::Applied { replay: false, .. } => Ok(()),
                _ => Err("not applied".into()),
            }
        }

        fn created() -> TestResult<Self> {
            let mut fixture = Self::new()?;
            fixture.apply(&save(0, "It is called off"))?;
            Ok(fixture)
        }

        fn topic(&mut self) -> TestResult<AssistantTopic> {
            match self.call(get())? {
                Reply::Topic { topic } => Ok(*topic),
                _ => Err("no topic".into()),
            }
        }

        fn ran(&mut self, id: &str, binding: Binding, observation: Observation) -> TestResult {
            let plan = Plan {
                id: WorkId::try_from_str(id)?,
                source: NoteRef {
                    id: WorkId::try_from_str("note")?,
                    revision: 1,
                    receipt: ContentDigest::of(b"note"),
                },
                action: Work::Research {
                    url: "https://example.org/rail".into(),
                    term: "strike".into(),
                    source_turn: None,
                    interval_seconds: 300,
                    max_runs: 2,
                    notify_changes: false,
                },
                due_at: self.now,
                timezone: "UTC".into(),
                expires_at: self.expires_at,
                recurrence: None,
                quiet_hours: None,
            };
            let approval = standing_approval(self.scope, &binding, &plan)?;
            self.state.agenda.entries.push(Entry {
                plan,
                binding,
                approval,
                approved_at: self.now,
                revision: 1,
                status: Status::Scheduled,
                next_due: None,
                reservation: None,
                runs: vec![Run {
                    work_id: WorkId::try_from_str("work:1")?,
                    reservation: Reservation {
                        due_at: self.now,
                        reserved_at: self.now,
                        revision: 1,
                    },
                    completed_at: self.now,
                    observation,
                    compared_with: None,
                    delta: Some(Delta::Baseline),
                    inbox: Notification::Published,
                    occurrence: None,
                    notice_at: None,
                }],
                anchor: None,
                detached: None,
                requests: Vec::new(),
            });
            Ok(())
        }

        fn measured(&self) -> Observation {
            Observation::Measured(Measurement {
                url: "https://example.org/rail".into(),
                observed_at: self.now,
                media_type: "text/html".into(),
                last_modified_header: None,
                response_digest: ContentDigest::of(b"response"),
                normalized_digest: ContentDigest::of(b"normalized"),
                matches_digest: ContentDigest::of(b"matches"),
                distinct_matches: 1,
                untrusted_excerpt: None,
            })
        }

        fn withdraw(&mut self, id: &str) -> TestResult {
            let id = WorkId::try_from_str(id)?;
            let entry = self.state.agenda.find_mut(&id).ok_or("schedule")?;
            entry.runs.first_mut().ok_or("run")?.inbox = Notification::Withdrawn;
            self.state.settle_topics(self.now);
            Ok(())
        }
    }

    fn conflict(reply: &Reply) -> bool {
        matches!(reply, Reply::Conflict { .. })
    }

    #[test]
    fn a_change_is_previewed_applied_once_and_repeatable() -> TestResult {
        let mut fixture = Fixture::new()?;
        let create = save(0, "It is called off");
        let (review, review_until) = fixture.preview(&create)?;
        assert!(fixture.call(get()).is_err(), "a preview saves nothing");
        let apply = |change: AssistantTopicChange| Action::Apply {
            change,
            review: review.clone(),
            review_until,
        };
        assert!(matches!(
            fixture.call(apply(create.clone()))?,
            Reply::Applied {
                revision: 1,
                replay: false,
                ..
            }
        ));
        fixture.apply(&save(1, "It is postponed"))?;
        // The lost answer is repeated even after its review ended.
        fixture.now = fixture.now.checked_add(SignedDuration::from_secs(600))?;
        assert!(matches!(
            fixture.call(apply(create.clone()))?,
            Reply::Applied {
                revision: 1,
                current_revision: 2,
                replay: true,
                ..
            }
        ));
        assert!(conflict(&fixture.call(Action::Preview { change: create })?));
        assert!(conflict(&fixture.call(apply(save(0, "Another text")))?));
        assert_eq!(fixture.topic()?.hypotheses[0].statement, "It is postponed");
        Ok(())
    }

    #[test]
    fn a_review_covers_the_exact_change_share_and_time() -> TestResult {
        let mut fixture = Fixture::created()?;
        let edit = save(1, "It is postponed");
        let (review, review_until) = fixture.preview(&edit)?;
        let apply = |change: AssistantTopicChange, review_until| Action::Apply {
            change,
            review: review.clone(),
            review_until,
        };
        assert!(conflict(
            &fixture.call(apply(save(1, "Another text"), review_until))?
        ));
        let shorter = review_until.checked_sub(SignedDuration::from_secs(1))?;
        assert!(conflict(&fixture.call(apply(edit.clone(), shorter))?));
        fixture.sharing_revision = NonZeroU64::new(2).ok_or("revision")?;
        assert!(conflict(&fixture.call(apply(edit.clone(), review_until))?));
        fixture.sharing_revision = NonZeroU64::MIN;
        fixture.now = fixture.now.checked_add(SignedDuration::from_secs(91))?;
        assert!(conflict(&fixture.call(apply(edit, review_until))?));
        assert_eq!(fixture.topic()?.row.revision, 1);
        Ok(())
    }

    #[test]
    fn only_measured_runs_of_this_enrollment_become_evidence() -> TestResult {
        let mut fixture = Fixture::created()?;
        let own = fixture.binding.clone();
        let foreign = Binding {
            enrollment: 2,
            ..own.clone()
        };
        let measured = fixture.measured();
        fixture.ran("watch", own.clone(), measured.clone())?;
        fixture.ran("foreign", foreign, measured.clone())?;
        fixture.ran("gap", own.clone(), Observation::Unavailable(Gap::Timeout))?;
        fixture.ran("gone", own, measured)?;
        fixture.withdraw("gone")?;
        for schedule in ["foreign", "gap", "gone", "missing"] {
            assert!(
                matches!(
                    fixture.call(Action::Preview {
                        change: refer(1, schedule)?
                    })?,
                    Reply::Protected { .. }
                ),
                "{schedule}"
            );
        }
        fixture.apply(&refer(1, "watch")?)?;
        assert!(matches!(
            fixture.call(Action::Preview {
                change: refer(2, "watch")?
            })?,
            Reply::Protected { .. }
        ));
        let Reply::Evidence { rows, revision, .. } = fixture.call(page())? else {
            return Err("no evidence".into());
        };
        assert_eq!((rows.len(), revision), (1, 2));
        assert_eq!(rows[0].digest, ContentDigest::of(b"matches"));
        assert_eq!(rows[0].url.as_deref(), Some("https://example.org/rail"));

        // A changed plan is no longer the approved one.
        let id = WorkId::try_from_str("gap")?;
        let entry = fixture.state.agenda.find_mut(&id).ok_or("schedule")?;
        entry.approval = ContentDigest::of(b"other");
        assert!(
            fixture
                .call(Action::Preview {
                    change: refer(2, "gap")?
                })
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn withdrawn_evidence_stays_visible_and_reopens_the_review() -> TestResult {
        let mut fixture = Fixture::created()?;
        let (own, measured) = (fixture.binding.clone(), fixture.measured());
        fixture.ran("watch", own, measured)?;
        let refer = refer(1, "watch")?;
        let (token, review_until) = fixture.preview(&refer)?;
        fixture.apply(&refer)?;
        fixture.apply(&review(2, AssistantHypothesisStatus::Supported))?;
        assert!(!fixture.topic()?.row.needs_review);

        fixture.withdraw("watch")?;
        let Reply::Evidence { rows, revision, .. } = fixture.call(page())? else {
            return Err("no evidence".into());
        };
        assert_eq!((rows.len(), revision), (1, 4));
        assert!(rows[0].state == AssistantEvidenceState::Withdrawn && rows[0].url.is_none());
        let topic = fixture.topic()?;
        let row = &topic.hypotheses[0];
        assert_eq!((row.supporting, row.unavailable), (1, 1));
        assert!(row.needs_review && topic.row.needs_review);
        assert_eq!(row.status, AssistantHypothesisStatus::Supported);
        // The recorded command keeps its answer without the run.
        assert!(matches!(
            fixture.call(Action::Apply {
                change: refer,
                review: token,
                review_until,
            })?,
            Reply::Applied {
                revision: 2,
                current_revision: 4,
                replay: true,
                ..
            }
        ));
        Ok(())
    }

    /// What a new process finds in the encrypted notebook.
    fn stored(
        dir: &File,
        scope: ContentDigest,
    ) -> TestResult<(u64, Vec<(Availability, bool)>, bool)> {
        let session = Session::existing(dir, scope)?.ok_or("notebook")?;
        let topic = find(&session.state, "rail")?;
        let rows = topic.evidence.iter();
        let rows = rows.map(|row| (row.state, row.url.is_some())).collect();
        Ok((topic.revision, rows, topic.needs_review()))
    }

    #[test]
    fn every_save_commits_the_mark_together_with_its_cause() -> TestResult {
        use Availability::{Available, Expired, Withdrawn};
        let root = tempfile::tempdir()?;
        fs::set_permissions(root.path(), Permissions::from_mode(0o700))?;
        let dir = File::open(root.path())?;
        let mut fixture = Fixture::created()?;
        for (id, expected) in [("first", 1), ("second", 2)] {
            let (own, measured) = (fixture.binding.clone(), fixture.measured());
            fixture.ran(id, own, measured)?;
            fixture.apply(&refer(expected, id)?)?;
        }
        fixture.apply(&review(3, AssistantHypothesisStatus::Supported))?;
        let scope = fixture.scope;
        let mut session = Session::open(&dir, scope)?;
        session.state = fixture.state;
        session.save(Timestamp::MAX)?;
        drop(session);
        let intact = vec![(Available, true), (Available, true)];
        assert_eq!(stored(&dir, scope)?, (4, intact, false));

        // Only the calendar changes here, the topic follows in the save.
        let mut session = Session::open(&dir, scope)?;
        let first = WorkId::try_from_str("first")?;
        let entry = session.state.agenda.find_mut(&first).ok_or("schedule")?;
        entry.runs.first_mut().ok_or("run")?.inbox = Notification::Withdrawn;
        session.save(Timestamp::MAX)?;
        drop(session);
        let withdrawn = vec![(Withdrawn, false), (Available, true)];
        assert_eq!(stored(&dir, scope)?, (5, withdrawn, true));

        let mut session = Session::open(&dir, scope)?;
        let entries = &mut session.state.agenda.entries;
        entries.retain(|entry| entry.plan.id == first);
        session.save(Timestamp::MAX)?;
        // A save without a new cause raises nothing.
        session.save(Timestamp::MAX)?;
        drop(session);
        let expired = vec![(Withdrawn, false), (Expired, true)];
        assert_eq!(stored(&dir, scope)?, (6, expired, true));
        Ok(())
    }

    #[test]
    fn a_proposal_is_shown_beside_the_unchanged_status() -> TestResult {
        let mut fixture = Fixture::created()?;
        fixture.state.notes.propose_update(
            &WorkId::try_from_str("rail")?,
            1,
            HypothesisUpdate {
                hypothesis: WorkId::try_from_str("h1")?,
                status: HypothesisStatus::Rejected,
                reason: "The timetable is unchanged".into(),
                source_work: WorkId::try_from_str("work:1")?,
            },
            fixture.now,
        )?;
        let topic = fixture.topic()?;
        let row = &topic.hypotheses[0];
        assert!(row.status == AssistantHypothesisStatus::Open && row.reason.is_none());
        assert!(row.needs_review && row.history.is_empty());
        assert!(
            row.proposal
                .as_ref()
                .is_some_and(|row| row.status == AssistantHypothesisStatus::Rejected)
        );
        fixture.apply(&review(2, AssistantHypothesisStatus::Open))?;
        let topic = fixture.topic()?;
        let row = &topic.hypotheses[0];
        assert!(row.proposal.is_none() && !row.needs_review);
        assert!(row.reason.is_some() && row.reviewed_at == Some(fixture.now));
        assert_eq!(row.history.len(), 1);
        Ok(())
    }

    #[test]
    fn credentials_and_changes_of_a_closed_topic_are_protected() -> TestResult {
        let mut fixture = Fixture::created()?;
        let protected = |reply: Reply| matches!(reply, Reply::Protected { .. });
        let leaked = save(1, "secret = sk-abcdefghijklmnopqrstuvwxyz");
        assert!(protected(fixture.call(Action::Preview { change: leaked })?));
        let state = |state| Edit::SetState { state };
        fixture.apply(&change(1, state(AssistantTopicState::Closed)))?;
        let text = save(2, "It is postponed");
        assert!(protected(fixture.call(Action::Preview { change: text })?));
        for (closed, expected) in [(false, 0), (true, 1)] {
            let page = Action::Page { offset: 0, closed };
            assert!(matches!(
                fixture.call(page)?,
                Reply::Topics { rows, next_offset: None } if rows.len() == expected
            ));
        }
        fixture.apply(&change(2, state(AssistantTopicState::Active)))?;
        let mut missing = save(1, "It is postponed");
        missing.id = "other".into();
        assert!(matches!(
            fixture.call(Action::Preview { change: missing })?,
            Reply::Conflict {
                current_revision: None,
                ..
            }
        ));
        Ok(())
    }

    #[derive(Parser)]
    struct Parse {
        #[command(flatten)]
        args: Args,
    }

    #[test]
    fn local_commands_need_a_revision_and_a_complete_direction() -> TestResult {
        let parse = |tail: &[&str]| Parse::try_parse_from([["topic"].as_slice(), tail].concat());
        let exact = ["--id", "rail", "--revision", "1"];
        let refer = |tail: &[&str]| {
            let run = ["--schedule", "watch", "--run", "work:1"];
            parse(&[["add-evidence"].as_slice(), &exact, &run, tail].concat())
        };
        assert!(refer(&[]).is_ok());
        assert!(refer(&["--hypothesis", "h1"]).is_err());
        assert!(refer(&["--stance", "for"]).is_err());
        assert!(refer(&["--hypothesis", "h1", "--stance", "against"]).is_ok());
        assert!(parse(&["close", "--id", "rail"]).is_err());
        assert!(parse(&["review", "--id", "rail", "--revision", "1"]).is_err());
        assert!(parse(&["create", "--id", "rail"])?.args.reads());
        assert!(!parse(&["list", "--closed"])?.args.reads());
        Ok(())
    }

    #[test]
    fn stdin_takes_one_bounded_topic_without_status_or_credentials() -> TestResult {
        let read = |text: &str| read_content(text.as_bytes());
        let topic = read(
            r#"{"title":"Rail","objective":"Find out","hypotheses":[{"id":"h1","statement":"Yes"}]}"#,
        )?;
        assert_eq!(topic.hypotheses.len(), 1);
        assert!(read(r#"{"title":"Rail"}"#).is_err());
        assert!(read(r#"{"title":"Rail","objective":"Find out","status":"supported"}"#).is_err());
        let leaked = r#"{"title":"Rail","objective":"secret = sk-abcdefghijklmnopqrstuvwxyz"}"#;
        assert!(read(leaked).is_err());
        assert!(read(&" ".repeat(MAX_INPUT as usize + 1)).is_err());
        Ok(())
    }
}
