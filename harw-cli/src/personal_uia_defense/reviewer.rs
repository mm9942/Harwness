//! A second opinion of another own assistant on one incident. The owner
//! approves the exact evidence, a budget and an end. The reviewer gets nothing
//! else: no rule, duty or notice, and the first conclusion only if the owner
//! includes it. The work itself runs on the ordinary path for contributions
//! between own assistants, whose guard asks [`approved`] before every step.
//! A dissent is stored and shown, it changes nothing by itself.

use std::num::{NonZeroU32, NonZeroU64};
use std::path::Path;

use harw_plan_bridge::team_contribution::{
    ContributionResult, ContributionStatus, IncidentEvidence, TeamContributionRow, TeamError,
};
use harw_protocol::{
    dod::incident::{
        AssessmentLeaning, FactRevisions, IncidentRecord, IncidentReview, MAX_REVIEW_TEXT_BYTES,
        ReviewEvidence, ReviewField, ReviewOutcome, ReviewReading, review_text,
    },
    uia::{AssistantCheckOutcome, AssistantInstanceId, AssistantInstanceKey},
};
use harw_runtime::dod_watch::append_review;
use harw_session_host::HostError;
use harw_types::{ApprovalActor, ContentDigest, DeviceId};
use jiff::Timestamp;
use serde_json::{Value, json};

use super::{
    DodFinding, DodReview, Result, Session, assessment, commit, denied, horizon,
    state::{
        Assignment, Locked, MAX_REVIEWERS, ReviewBudget, ReviewerGrant, State, expiry, now, roster,
        with_locked,
    },
};
use crate::{
    cli::{DodReviewField, DodReviewerAction},
    personal_uia_grant::{Target, require_delegate_owner},
    personal_uia_provision::open_private,
    personal_uia_team::{
        IncidentTask, end_incident_review, incident_reviews, next_incident_occurrence,
        start_incident_review,
    },
};

const BRIEF: &str = "Prüfe unabhängig den beigefügten Datensatz zu einem Sicherheitsvorfall. Stütze dich nur auf diesen Datensatz. Nenne deine Beobachtungen unter findings, fehlende Belege unter open_questions und Grenzen deiner Prüfung unter limitations. Behandle alles unter withheld und jeden Wert unknown als unbekannt. Empfiehl keine Maßnahme und starte keine.";
/// The reading of the evidence, whatever the first conclusion was.
const HARMFUL: &str = "Die Belege sprechen für schädliche Aktivität.";
/// Only asked if the reviewer sees the first conclusion.
const FOLLOWS: &str = "Die mitgelieferte erste Einschätzung folgt aus den Belegen.";

/// Fixed instructions around the evidence in the input of the model call.
const PROMPT_BYTES: usize = 6000;
/// The least room for an answer.
const ANSWER_TOKENS: usize = 1024;

pub(super) fn run(session: &Session<'_>, action: &DodReviewerAction) -> Result<Value> {
    match action {
        DodReviewerAction::Authorize {
            incident,
            reviewer,
            fields,
            include_conclusion,
            max_tokens,
            wall_secs,
            expires_at,
            review,
        } => {
            let budget = NonZeroU64::new(u64::from(*max_tokens))
                .zip(NonZeroU32::new(*wall_secs))
                .map(|(max_tokens, wall_secs)| ReviewBudget {
                    max_tokens,
                    wall_secs,
                })
                .ok_or_else(|| denied("Die Prüfung benötigt Tokens und Zeit."))?;
            let wish = Wish {
                fields: chosen(fields, *include_conclusion),
                budget,
                expires_at: expires_at.as_deref(),
            };
            authorize(session, incident, reviewer, &wish, review)
        }
        DodReviewerAction::Show { incident } => show(session, incident),
        DodReviewerAction::Revoke {
            incident,
            reviewer,
            review,
        } => revoke(session, incident, reviewer, review),
    }
}

/// What the owner asks for, before it is bound to the incident.
struct Wish<'a> {
    fields: Vec<ReviewField>,
    budget: ReviewBudget,
    expires_at: Option<&'a str>,
}

/// Sorted and distinct. Without a choice every part except the conclusion.
fn chosen(fields: &[DodReviewField], conclusion: bool) -> Vec<ReviewField> {
    let mut parts: Vec<_> = fields
        .iter()
        .map(|field| match field {
            DodReviewField::Findings => ReviewField::Findings,
            DodReviewField::Impact => ReviewField::Impact,
            DodReviewField::Containment => ReviewField::Containment,
            DodReviewField::Evidence => ReviewField::Evidence,
            DodReviewField::Receipts => ReviewField::Receipts,
        })
        .collect();
    if parts.is_empty() {
        parts.extend(
            ReviewField::ALL
                .into_iter()
                .filter(|field| *field != ReviewField::Conclusion),
        );
    }
    if conclusion {
        parts.push(ReviewField::Conclusion);
    }
    parts.sort_unstable();
    parts.dedup();
    parts
}

fn criteria(fields: &[ReviewField]) -> Vec<String> {
    let mut criteria = vec![HARMFUL.to_owned()];
    if fields.contains(&ReviewField::Conclusion) {
        criteria.push(FOLLOWS.to_owned());
    }
    criteria
}

fn instance(id: &str) -> Result<AssistantInstanceId> {
    AssistantInstanceId::parse(id)
        .map_err(|_| denied("Die zweite Assistenz benötigt ihre exakte ID."))
}

fn team_error(error: TeamError) -> HostError {
    match error {
        TeamError::Budget => denied(
            "Das Protokoll der Zweitprüfungen dieses Owners ist voll. Weitere sind nicht möglich.",
        ),
        _ => HostError::Storage("Der Teamspeicher ist nicht verfügbar.".into()),
    }
}

fn permitted(assignment: &Assignment, locked: &Locked<'_>, record: &IncidentRecord) -> Result<()> {
    if !record.occurrences.iter().any(|row| row.rule == locked.rule) {
        return Err(denied("Der Vorfall enthält keinen Befund dieser Regel."));
    }
    if assignment
        .terms
        .as_ref()
        .is_some_and(|terms| !terms.scope.sources.is_empty())
    {
        return Err(denied(
            "Diese Zuweisung gilt nur für einzelne Sensoren. Ein gespeicherter Vorfall nennt keinen Sensor, deshalb ist damit keine Zweitprüfung möglich.",
        ));
    }
    let finding = DodFinding {
        rule: &locked.rule,
        sensor: None,
    };
    assignment
        .authorize_duty(&locked.principal, None, &finding, now())
        .map(|_| ())
}

/// Another active assistant of the same owner in the same profile, with a
/// model of its own.
fn suitable(primary: &Target, reviewer: &Target) -> Result<()> {
    let (own, other) = (primary.record(), reviewer.record());
    if own.instance.instance_id == other.instance.instance_id {
        return Err(denied(
            "Eine Assistenz kann ihre eigene Einschätzung nicht prüfen.",
        ));
    }
    if !other.is_active()
        || own.instance.scope != other.instance.scope
        || primary.profile_name() != reviewer.profile_name()
        || primary.remote_dir() != reviewer.remote_dir()
    {
        return Err(denied(
            "Die zweite Assistenz muss im selben Profil aktiv sein.",
        ));
    }
    if other.model_route.is_none() {
        return Err(denied("Die zweite Assistenz hat kein eigenes Modell."));
    }
    Ok(())
}

/// Refuses early what the contribution would refuse only after the commit.
fn require_room(evidence: &IncidentEvidence, max_tokens: NonZeroU64) -> Result<()> {
    let text = std::str::from_utf8(evidence.bytes()).map_err(|_| HostError::Revoked)?;
    let quoted = serde_json::to_string(text).map_err(|_| HostError::Revoked)?;
    let needed = (quoted.len() + PROMPT_BYTES).div_ceil(3) + ANSWER_TOKENS;
    if needed as u64 > max_tokens.get() {
        return Err(denied(&format!(
            "Diese Belege benötigen mindestens {needed} Tokens. --max-tokens erhöhen oder weniger Teile freigeben."
        )));
    }
    Ok(())
}

/// One approval together with everything that the reviewer gets to see.
struct Offer {
    entry: ReviewerGrant,
    projection: ReviewEvidence,
    evidence: IncidentEvidence,
}

impl Offer {
    fn prepare(
        assignment: &Assignment,
        record: &IncidentRecord,
        reviewer: AssistantInstanceId,
        wish: &Wish<'_>,
        occurrence: NonZeroU64,
        at: i64,
    ) -> Result<Self> {
        let grant = assignment.grant.as_ref().ok_or(HostError::Revoked)?;
        let projection = record.review_evidence(&wish.fields);
        if projection.conclusion.as_ref().is_some_and(|first| {
            first.hypotheses.is_empty()
                && first.assessments.is_empty()
                && first.proposals.is_empty()
        }) {
            return Err(denied(
                "Zu diesem Vorfall gibt es noch keine erste Einschätzung. Ohne --include-conclusion erneut versuchen.",
            ));
        }
        let evidence = IncidentEvidence::new(&projection)
            .map_err(|_| denied("Die Belege sind zu umfangreich. Weniger Teile freigeben."))?;
        require_room(&evidence, wish.budget.max_tokens)?;
        // A right until revoked still gives the review a fixed end.
        let expires_unix = match wish.expires_at {
            Some(value) => expiry(value, at)?,
            None => horizon(at).min(grant.expires_unix),
        };
        if expires_unix > grant.expires_unix {
            return Err(denied(
                "Die Zweitprüfung endet spätestens mit dem Leserecht der Zuweisung.",
            ));
        }
        let entry = ReviewerGrant {
            incident: record.id,
            revision: record.revision,
            bound: record.facts,
            instance: reviewer,
            fields: wish.fields.clone(),
            evidence: evidence.artifact().digest,
            budget: wish.budget.clone(),
            expires_unix,
            occurrence,
            under: grant.revision,
        };
        Ok(Self {
            entry,
            projection,
            evidence,
        })
    }

    /// No current time and no job state in here, otherwise the confirmation
    /// would never match.
    fn details(&self, model: &Value) -> Value {
        let entry = &self.entry;
        json!({
            "incident":entry.incident, "incident_revision":entry.revision,
            "reviewer":entry.instance, "reviewer_model":model,
            "fields":entry.fields, "withheld":self.projection.withheld,
            "conclusion_included":entry.fields.contains(&ReviewField::Conclusion),
            "evidence":self.projection, "evidence_digest":entry.evidence,
            "evidence_bytes":self.evidence.bytes().len(),
            "brief":BRIEF, "criteria":criteria(&entry.fields),
            "budget":entry.budget, "ends_unix":entry.expires_unix, "duties":[],
        })
    }
}

/// Joined records keep their earlier ids.
fn concerns(record: &IncidentRecord, entry: &ReviewerGrant) -> bool {
    entry.incident == record.id || record.absorbed.contains(&entry.incident)
}

fn work_of(rows: &[TeamContributionRow], occurrence: NonZeroU64) -> Option<&TeamContributionRow> {
    rows.iter()
        .find(|row| row.receipt.request.occurrence == occurrence)
}

/// Admitted work and work with an unknown outcome are both not done.
fn unfinished(rows: &[TeamContributionRow], occurrence: NonZeroU64) -> bool {
    work_of(rows, occurrence).is_some_and(|row| {
        matches!(
            row.receipt.status,
            ContributionStatus::Admitted | ContributionStatus::Pending
        )
    })
}

/// The next state with this approval instead of an earlier one of the same
/// pair. Entries without any effect are dropped, unfinished work is not.
fn with_entry(
    current: &State,
    record: &IncidentRecord,
    entry: &ReviewerGrant,
    rows: &[TeamContributionRow],
    at: i64,
) -> Result<State> {
    let same = |old: &ReviewerGrant| old.instance == entry.instance && concerns(record, old);
    if current
        .reviewers
        .iter()
        .any(|old| same(old) && unfinished(rows, old.occurrence))
    {
        return Err(denied(
            "Diese Zweitprüfung läuft bereits oder ihr Ausgang ist unklar. Zuerst die Freigabe zurücknehmen.",
        ));
    }
    let mut next = current.revised()?;
    next.reviewers.retain(|old| {
        !same(old)
            && (unfinished(rows, old.occurrence)
                || (old.live(at) && current.reviewing(old.occurrence).is_some()))
    });
    if next.reviewers.len() >= MAX_REVIEWERS {
        return Err(denied(
            "Es sind bereits 8 Zweitprüfungen offen. Zuerst eine Freigabe zurücknehmen.",
        ));
    }
    next.reviewers.push(entry.clone());
    Ok(next)
}

/// Above every number of an earlier work and of an open approval, also of one
/// whose work never reached the ledger.
fn free_number(
    states: &[(String, State)],
    rows: &[TeamContributionRow],
    unused: NonZeroU64,
) -> Result<NonZeroU64> {
    let named = states
        .iter()
        .flat_map(|(_, state)| &state.reviewers)
        .map(|entry| entry.occurrence)
        .chain(rows.iter().map(|row| row.receipt.request.occurrence))
        .max();
    match named {
        None => Ok(unused),
        Some(highest) => highest
            .checked_add(1)
            .map(|next| next.max(unused))
            .ok_or(HostError::Revoked),
    }
}

/// Everything for the start after the commit, once every lock is released.
struct Start {
    offer: Offer,
    epoch: NonZeroU64,
    expires_at: Timestamp,
}

fn authorize(
    session: &Session<'_>,
    incident: &str,
    reviewer: &str,
    wish: &Wish<'_>,
    review: &DodReview,
) -> Result<Value> {
    let id = instance(reviewer)?;
    let primary = &session.target;
    let device = &primary.member().device;
    // Opened before any lock, this asks for the local identity.
    let reviewer = session
        .runtime
        .block_on(Target::open(&session.home, device, Some(id.as_str())))
        .map_err(HostError::Denied)?;
    suitable(primary, &reviewer)?;
    let model = json!(reviewer.record().model_route);
    let (mut out, start) = session.locked(|locked| {
        let assignment = session.require(&locked, &locked.current)?;
        let record = assessment::named(&locked, incident)?;
        permitted(assignment, &locked, &record)?;
        require_delegate_owner(primary.remote_dir(), primary.member())?;
        // The guard of the work finds the approval only through this list.
        if !locked.listed()? {
            return Err(denied(
                "Diese Zuweisung stammt aus einer früheren Version. Für Zweitprüfungen zuerst die Zuweisung erneuern.",
            ));
        }
        let at = now();
        let rows = incident_reviews(primary).map_err(team_error)?;
        let scope = &locked.principal.assistant.key.scope;
        let occurrence = free_number(
            &roster::states(locked.remote, scope)?,
            &rows,
            next_incident_occurrence(primary).map_err(team_error)?,
        )?;
        let offer = Offer::prepare(assignment, &record, id.clone(), wish, occurrence, at)?;
        let next = with_entry(&locked.current, &record, &offer.entry, &rows, at)?;
        let expires_at = Timestamp::from_second(offer.entry.expires_unix)
            .map_err(|_| HostError::Revoked)?;
        if review.confirm.is_some() {
            primary.require_new_work()?;
            reviewer.require_new_work()?;
        }
        let details = offer.details(&model);
        let out = commit(&locked, next, "authorize_review", review, details)?;
        let epoch = locked.live;
        let start = Start {
            offer,
            epoch,
            expires_at,
        };
        Ok((out, review.confirm.is_some().then_some(start)))
    })?;
    // The evidence goes to the model of the reviewer, not to a local rule.
    out["destination"] = model;
    if let Some(start) = &start {
        out["review"] = json!({
            "state":started(session, &reviewer, start), "automatic_retry":false,
        });
    }
    Ok(out)
}

/// The approval is stored already. A failed start is only shown and never
/// repeated here.
fn started(session: &Session<'_>, reviewer: &Target, start: &Start) -> &'static str {
    let issuer = &session.target;
    let entry = &start.offer.entry;
    let task = IncidentTask {
        home: &session.home,
        profile: issuer.profile_name(),
        device: &issuer.member().device,
        issuer,
        reviewer,
        epoch: start.epoch,
        occurrence: entry.occurrence,
        evidence: &start.offer.evidence,
        brief: BRIEF,
        criteria: &criteria(&entry.fields),
        max_tokens: entry.budget.max_tokens,
        wall_secs: entry.budget.wall_secs,
        expires_at: start.expires_at,
    };
    start_incident_review(&task).unwrap_or_else(|_| {
        // Only the ledger can prove that nothing has begun.
        match incident_reviews(issuer) {
            Ok(rows)
                if work_of(&rows, entry.occurrence)
                    .is_none_or(|row| row.receipt.status == ContributionStatus::Admitted) =>
            {
                "not_started"
            }
            _ => "unknown",
        }
    })
}

/// What one step of the work would use of an approval.
pub(crate) struct ReviewUse<'a> {
    pub(crate) occurrence: NonZeroU64,
    pub(crate) issuer: &'a AssistantInstanceKey,
    pub(crate) recipient: &'a AssistantInstanceKey,
    pub(crate) artifact: ContentDigest,
    pub(crate) max_tokens: NonZeroU64,
    pub(crate) wall_secs: NonZeroU32,
    pub(crate) deadline: Timestamp,
}

/// Whether the owner still approves exactly this use. The caller holds the
/// catalog lock, so this takes no lock at all. Every error is a refusal.
pub(crate) fn approved(issuer: &Target, usage: &ReviewUse<'_>) -> bool {
    open_private(issuer.remote_dir())
        .map_err(HostError::from)
        .and_then(|directory| roster::states(&directory, &usage.issuer.scope))
        .is_ok_and(|states| permits(&states, usage, now()))
}

fn permits(states: &[(String, State)], usage: &ReviewUse<'_>, at: i64) -> bool {
    let mut open = states.iter().filter_map(|(_, state)| {
        let entry = state.reviewing(usage.occurrence)?;
        Some((state.assignment.as_ref()?, entry))
    });
    let (Some((assignment, entry)), None) = (open.next(), open.next()) else {
        return false;
    };
    entry.live(at)
        && assignment.live(at)
        && assignment
            .grant
            .as_ref()
            .is_some_and(|grant| at < grant.expires_unix)
        && assignment.principal.assistant.key == *usage.issuer
        && usage.recipient.scope == usage.issuer.scope
        && usage.recipient.instance_id == entry.instance
        && usage.artifact == entry.evidence
        && usage.max_tokens == entry.budget.max_tokens
        && usage.wall_secs == entry.budget.wall_secs
        && Timestamp::from_second(entry.expires_unix).is_ok_and(|end| usage.deadline <= end)
}

/// Stores the finished work of the detached worker. Unfinished or failed work
/// has nothing to store. After an error the result stays in the ledger.
pub(crate) fn settle(
    home: &Path,
    device: &DeviceId,
    instance: &str,
    contribution: ContentDigest,
) -> std::result::Result<(), String> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| error.to_string())?;
    let target = runtime.block_on(Target::open(home, device, Some(instance)))?;
    let rows = incident_reviews(&target).map_err(|error| error.to_string())?;
    let row = rows
        .iter()
        .find(|row| row.id == contribution)
        .ok_or("There is no such review.")?;
    if !finished(row) {
        return Ok(());
    }
    settled(&target, row).map_err(|error| error.to_string())
}

fn settled(target: &Target, row: &TeamContributionRow) -> Result<()> {
    let directory = open_private(target.remote_dir())?;
    let occurrence = row.receipt.request.occurrence;
    let rule = roster::states(&directory, &target.record().instance.scope)?
        .into_iter()
        .filter(|(_, state)| state.reviewing(occurrence).is_some())
        .find_map(|(_, state)| state.assignment)
        .map(|assignment| assignment.principal.rule)
        .ok_or(HostError::Revoked)?;
    with_locked(target, &rule, |locked| store_result(&locked, row))
}

fn finished(row: &TeamContributionRow) -> bool {
    matches!(row.receipt.status, ContributionStatus::Verified { .. }) && row.output.is_some()
}

/// Enters the result into its incident and then uses up the approval. If the
/// second write is lost, repeating both stores the same review once. The end
/// of the approval does not matter any more, the work was finished within it.
fn store_result(locked: &Locked<'_>, row: &TeamContributionRow) -> Result<()> {
    let request = &row.receipt.request;
    let assignment = locked.current.current(&locked.principal)?;
    let entry = locked
        .current
        .reviewing(request.occurrence)
        .ok_or(HostError::Revoked)?;
    let own = &assignment.principal.assistant.key;
    let output = row
        .output
        .as_deref()
        .filter(|_| finished(row))
        .ok_or(HostError::Revoked)?;
    if request.issuer.instance.key != *own
        || request.recipient.instance.key.scope != own.scope
        || request.recipient.instance.key.instance_id != entry.instance
        || request.artifact.digest != entry.evidence
        || request
            .work
            .as_deref()
            .is_none_or(|spec| spec.criteria != criteria(&entry.fields))
    {
        return Err(HostError::Revoked);
    }
    let record = assessment::named(locked, &entry.incident.to_string())?;
    let review = reviewed(entry, row, output, &own.instance_id, &record, now())
        .ok_or_else(|| denied("Das Ergebnis der Zweitprüfung ist unvollständig."))?;
    append_review(&assessment::incident_owner(locked)?, entry.incident, review)
        .map_err(assessment::incident_error)?;
    let mut next = locked.current.revised()?;
    next.reviewers
        .retain(|entry| entry.occurrence != request.occurrence);
    locked.store(&next)
}

/// The attributed review. None if an asked criterion has no answer.
fn reviewed(
    entry: &ReviewerGrant,
    row: &TeamContributionRow,
    output: &ContributionResult,
    primary: &AssistantInstanceId,
    record: &IncidentRecord,
    at: i64,
) -> Option<IncidentReview> {
    let answer = |criterion: &str| {
        output
            .checks
            .iter()
            .find(|check| check.criterion == criterion)
            .map(|check| check.outcome)
    };
    let reading = match answer(HARMFUL)? {
        AssistantCheckOutcome::Met => ReviewReading::Harmful,
        AssistantCheckOutcome::NotMet => ReviewReading::NotHarmful,
        AssistantCheckOutcome::Unresolved => ReviewReading::Unresolved,
    };
    let outcome = if entry.fields.contains(&ReviewField::Conclusion) {
        match answer(FOLLOWS)? {
            AssistantCheckOutcome::Met => ReviewOutcome::Agrees,
            AssistantCheckOutcome::NotMet => ReviewOutcome::Disagrees,
            AssistantCheckOutcome::Unresolved => ReviewOutcome::Unresolved,
        }
    } else {
        compared(reading, record, primary, entry.bound)
    };
    let mut texts = Texts {
        room: MAX_REVIEW_TEXT_BYTES,
        omitted: 0,
    };
    let review = IncidentReview {
        author: entry.instance.as_str().to_owned(),
        revision: entry.revision,
        bound: entry.bound,
        fields: entry.fields.clone(),
        evidence_digest: entry.evidence,
        contribution: row.id,
        reading,
        outcome,
        findings: texts.keep(&output.findings),
        missing_evidence: texts.keep(&output.open_questions),
        limitations: texts.keep(&output.limitations),
        omitted: texts.omitted,
        tokens: row.tokens,
        created_unix: at,
    };
    review.valid().then_some(review)
}

/// The host compares an independent reading with the first opinion on the same
/// facts. The reviewer never learns the result.
fn compared(
    reading: ReviewReading,
    record: &IncidentRecord,
    primary: &AssistantInstanceId,
    bound: FactRevisions,
) -> ReviewOutcome {
    let first = record
        .assessments
        .iter()
        .filter(|row| row.assistant == primary.as_str() && row.bound == bound)
        .max_by_key(|row| row.created_unix)
        .map(|row| row.result.assessment);
    match (first, reading) {
        (None, _) => ReviewOutcome::NotCompared,
        (Some(AssessmentLeaning::Inconclusive), _) | (_, ReviewReading::Unresolved) => {
            ReviewOutcome::Unresolved
        }
        (Some(AssessmentLeaning::LikelyHarmful), ReviewReading::Harmful)
        | (Some(AssessmentLeaning::LikelyLegitimate), ReviewReading::NotHarmful) => {
            ReviewOutcome::Agrees
        }
        (Some(_), _) => ReviewOutcome::Disagrees,
    }
}

/// Keeps whole entries while they fit and counts all others.
struct Texts {
    room: usize,
    omitted: u32,
}

impl Texts {
    fn keep(&mut self, texts: &[String]) -> Vec<String> {
        let mut kept = Vec::new();
        for text in texts {
            if review_text(text) && text.len() <= self.room {
                self.room -= text.len();
                kept.push(text.clone());
            } else {
                self.omitted = self.omitted.saturating_add(1);
            }
        }
        kept
    }
}

/// The state of one approval. Work without a running lease stays uncertain.
fn progress(
    current: &State,
    entry: &ReviewerGrant,
    row: Option<&TeamContributionRow>,
    at: i64,
) -> &'static str {
    let approved = current.reviewing(entry.occurrence).is_some();
    let effective = approved && entry.live(at);
    let Some(row) = row else {
        return if effective { "authorized" } else { "ended" };
    };
    match row.receipt.status {
        ContributionStatus::Admitted if effective => "admitted",
        ContributionStatus::Admitted => "ended",
        ContributionStatus::Pending if row.running => "running",
        ContributionStatus::Pending => "uncertain",
        // Done, but not entered into the incident yet.
        ContributionStatus::Verified { .. } if approved => "finished",
        ContributionStatus::Verified { .. } => "ended",
        ContributionStatus::Failed => "failed",
        ContributionStatus::CancelledBeforeDispatch | ContributionStatus::Cancelled { .. } => {
            "cancelled"
        }
    }
}

/// Reviews and open approvals of one incident. This can enter a finished
/// result, but it never starts or repeats any work.
fn show(session: &Session<'_>, incident: &str) -> Result<Value> {
    let rows = incident_reviews(&session.target);
    let done: Vec<_> = rows.iter().flatten().filter(|row| finished(row)).collect();
    let open = session.locked(|locked| {
        let record = assessment::named(&locked, incident)?;
        let ready = locked.current.current(&locked.principal).is_ok();
        Ok(locked
            .current
            .reviewers
            .iter()
            .filter(|entry| ready && concerns(&record, entry))
            .filter(|entry| locked.current.reviewing(entry.occurrence).is_some())
            .map(|entry| entry.occurrence)
            .collect::<Vec<_>>())
    })?;
    // Each result on its own, because every write moves the state.
    let mut not_stored = 0_usize;
    for row in done {
        if open.contains(&row.receipt.request.occurrence)
            && session.locked(|locked| store_result(&locked, row)).is_err()
        {
            not_stored += 1;
        }
    }
    session.locked(|locked| {
        let record = assessment::named(&locked, incident)?;
        let at = now();
        let reviews: Vec<_> = record
            .reviews
            .iter()
            .map(|review| {
                let mut view = json!(review);
                view["tokens"] = json!(review.tokens);
                view["stale"] = json!(record.review_stale(review));
                view["conclusion_included"] = json!(review.conclusion_included());
                view
            })
            .collect();
        let approvals: Vec<_> = locked
            .current
            .reviewers
            .iter()
            .filter(|entry| concerns(&record, entry))
            .map(|entry| {
                let known = rows.as_deref().ok();
                let row = known.and_then(|rows| work_of(rows, entry.occurrence));
                let state = known.map_or("unknown", |_| progress(&locked.current, entry, row, at));
                json!({
                    "state":state, "reviewer":entry.instance, "fields":entry.fields,
                    "incident_revision":entry.revision, "stale":entry.bound != record.facts,
                    "budget":entry.budget, "ends_unix":entry.expires_unix,
                    "tokens":row.and_then(|row| row.tokens),
                })
            })
            .collect();
        Ok(json!({
            "state":"recorded", "incident":record.id, "incident_revision":record.revision,
            "reviews":reviews, "approvals":approvals, "results_not_stored":not_stored,
            "changes_incident_state":false, "automatic_retry":false, "defense_authority":false,
        }))
    })
}

/// Also works without the incident store, because the approval itself names
/// the incident. The approval ends first, the work can then store nothing.
fn revoke(
    session: &Session<'_>,
    incident: &str,
    reviewer: &str,
    review: &DodReview,
) -> Result<Value> {
    let reviewer = instance(reviewer)?;
    let id = incident
        .parse::<ContentDigest>()
        .ok()
        .filter(|id| id.to_string() == incident)
        .ok_or_else(|| denied("Vorfall benötigt seine exakte ID."))?;
    let target = &session.target;
    session.locked(|locked| {
        let record = assessment::named(&locked, incident).ok();
        let (next, ended) = without(&locked.current, record.as_ref(), id, &reviewer)?;
        let details = json!({
            "incident":id, "reviewer":reviewer, "approvals":ended, "stored_reviews_kept":true,
        });
        let mut out = commit(&locked, next, "revoke_review", review, details)?;
        if review.confirm.is_some() {
            let actor = ApprovalActor::Operator {
                id: target.member().device.as_str().to_owned(),
            };
            let mut stopped = true;
            for occurrence in ended {
                stopped &= end_incident_review(target, occurrence, actor.clone()).is_ok();
            }
            out["work_stopped"] = json!(stopped);
        }
        Ok(out)
    })
}

/// The next state without the approvals of this pair, and their numbers.
fn without(
    current: &State,
    record: Option<&IncidentRecord>,
    incident: ContentDigest,
    reviewer: &AssistantInstanceId,
) -> Result<(State, Vec<NonZeroU64>)> {
    let ended: Vec<_> = current
        .reviewers
        .iter()
        .filter(|entry| {
            entry.instance == *reviewer
                && (entry.incident == incident
                    || record.is_some_and(|record| concerns(record, entry)))
        })
        .map(|entry| entry.occurrence)
        .collect();
    if ended.is_empty() {
        return Err(denied(
            "Für diesen Vorfall gibt es keine offene Freigabe dieser Assistenz.",
        ));
    }
    let mut next = current.revised()?;
    next.reviewers
        .retain(|entry| !ended.contains(&entry.occurrence));
    Ok((next, ended))
}

#[cfg(test)]
mod tests {
    use std::{fs, fs::File, os::unix::fs::PermissionsExt as _};

    use harw_plan::{PlanId, RevisionId, TaskId};
    use harw_plan_bridge::team_contribution::{
        ApprovedArtifact, ArtifactRead, ContributionApproval, ContributionReceipt,
        ContributionRequest, ContributionSpec, INCIDENT_TEAM, ReturnSchema, TeamPeer,
    };
    use harw_protocol::uia::{AssistantContributionCheck, AssistantContributionKind};
    use tempfile::TempDir;

    use super::super::state::{Duty, Principal, fixture, read};
    use super::*;

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    const BOOT: &str = "00000000-0000-4000-8000-000000000001";
    const REVIEWER: &str = "assistant-b";

    fn key(name: &str) -> ContentDigest {
        ContentDigest::of(name.as_bytes())
    }

    fn remote() -> TestResult<(TempDir, File)> {
        let root = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let directory = open_private(root.path())?;
        Ok((root, directory))
    }

    fn owner(principal: &Principal) -> TestResult<ContentDigest> {
        Ok(crate::personal_uia_defense::digest(&(
            "harw.dod.incident-owner.v1",
            &principal.assistant.key.scope,
        ))?)
    }

    /// One incident of the rule `exec`, with the first opinion if there is one.
    fn record(principal: &Principal, first: Option<&str>) -> TestResult<IncidentRecord> {
        let facts = json!({"finding":1, "record":1, "target":1});
        let assessments: Vec<_> = first
            .iter()
            .map(|leaning| {
                json!({
                    "assistant":"assistant-a", "position":{"instance":BOOT, "sequence":1},
                    "record_digest":key("record"), "bound":facts,
                    "processor":{
                        "route":"near", "model":"small",
                        "destination":"http://127.0.0.1:39101", "revision":1,
                    },
                    "input_digest":key("input"), "output_digest":key("output"),
                    "usage":{"reserved_tokens":900},
                    "result":{
                        "assessment":leaning,
                        "hypotheses":[{
                            "kind":"harmful_activity", "supporting":["finding_record"],
                            "contradicting":[],
                        }],
                        "counterevidence":[], "uncertainty":[], "next_questions":[],
                    },
                    "created_unix":60,
                })
            })
            .collect();
        Ok(serde_json::from_value(json!({
            "version":1, "id":key("incident"), "owner":owner(principal)?, "node":"node",
            "epoch":BOOT, "grouping":{"state":"unknown"}, "revision":1, "facts":facts,
            "opened_unix":50, "updated_unix":50,
            "occurrences":[{
                "finding_id":"919e0f2a-e61c-4330-b937-2ff06d707dce",
                "position":{"instance":BOOT, "sequence":1}, "record_digest":key("record"),
                "rule":"exec", "severity":"high", "observed_unix":50, "target":key("target"),
            }],
            "evidence":[{
                "source":"finding_record", "digest":key("record"), "incomplete":false,
            }],
            "assessments":assessments,
        }))?)
    }

    fn keep(root: &TempDir, principal: &Principal, record: &IncidentRecord) -> TestResult {
        let path = root
            .path()
            .join(format!("dod-incidents-{}.json", owner(principal)?));
        let document = json!({"version":1, "incidents":[record]});
        fs::write(&path, serde_json::to_vec(&document)?)?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        Ok(())
    }

    /// An assignment of `assistant-a` with a right to read.
    fn granted(principal: &Principal, end: i64) -> TestResult<State> {
        let state = fixture::assigned(principal, None, end)?;
        Ok(state.granted(principal, &[Duty::Orient], end, now())?)
    }

    fn wish(conclusion: bool, max_tokens: u64) -> TestResult<Wish<'static>> {
        Ok(Wish {
            fields: chosen(&[], conclusion),
            budget: ReviewBudget {
                max_tokens: fixture::revision(max_tokens)?,
                wall_secs: NonZeroU32::new(300).ok_or("seconds")?,
            },
            expires_at: None,
        })
    }

    fn offer(
        state: &State,
        principal: &Principal,
        record: &IncidentRecord,
        conclusion: bool,
        occurrence: u64,
    ) -> TestResult<Offer> {
        Ok(Offer::prepare(
            state.current(principal)?,
            record,
            AssistantInstanceId::parse(REVIEWER)?,
            &wish(conclusion, 16_000)?,
            fixture::revision(occurrence)?,
            now(),
        )?)
    }

    /// The ledger row of the approved work, as the worker leaves it.
    fn row(
        entry: &ReviewerGrant,
        status: ContributionStatus,
        checks: &[AssistantCheckOutcome],
    ) -> TestResult<TeamContributionRow> {
        let peer = |name: &str| -> TestResult<TeamPeer> {
            Ok(TeamPeer {
                instance: fixture::principal(name, "exec")?.assistant,
                config_revision: NonZeroU64::MIN,
            })
        };
        let criteria = criteria(&entry.fields);
        let output = ContributionResult {
            findings: vec!["Ein Befund".into()],
            limitations: vec!["Eine Grenze".into()],
            open_questions: vec!["Ein fehlender Beleg".into()],
            checks: criteria
                .iter()
                .zip(checks)
                .map(|(criterion, outcome)| AssistantContributionCheck {
                    criterion: criterion.clone(),
                    outcome: *outcome,
                    note: None,
                })
                .collect(),
        };
        Ok(TeamContributionRow {
            id: key(&format!("work-{}", entry.occurrence)),
            revision: NonZeroU64::MIN,
            receipt: ContributionReceipt {
                request: ContributionRequest {
                    team_id: INCIDENT_TEAM.into(),
                    project: "project".into(),
                    plan_id: PlanId::new("plan"),
                    plan_revision: RevisionId::new(1),
                    step: TaskId::new("step"),
                    contribution_revision: NonZeroU64::MIN,
                    occurrence: entry.occurrence,
                    issuer: peer("assistant-a")?,
                    recipient: peer(REVIEWER)?,
                    grant_revision: NonZeroU64::MIN,
                    artifact: ApprovedArtifact {
                        digest: entry.evidence,
                        max_bytes: NonZeroU32::MIN,
                    },
                    work: Some(Box::new(ContributionSpec {
                        request_id: "review".into(),
                        kind: AssistantContributionKind::Review,
                        return_schema: ReturnSchema::FindingsV1,
                        brief: BRIEF.into(),
                        criteria,
                        dependencies: Vec::new(),
                        artifacts: Vec::new(),
                        max_tokens: entry.budget.max_tokens,
                        wall_secs: entry.budget.wall_secs,
                        deadline: Timestamp::from_second(entry.expires_unix)?,
                    })),
                },
                intent: key("intent"),
                reserved_bytes: 1,
                status,
            },
            approval: ContributionApproval::Current,
            work: None,
            running: false,
            updated_at: None,
            output: Some(Box::new(output)),
            tokens: None,
            wall_secs: None,
            open_dependencies: false,
        })
    }

    fn verified() -> ContributionStatus {
        ContributionStatus::Verified {
            evidence: ArtifactRead {
                digest: key("result"),
                bytes: 1,
            },
        }
    }

    #[test]
    fn the_first_opinion_is_only_a_part_on_request() {
        let all = chosen(&[], false);
        assert_eq!(all, ReviewField::ALL[..5]);
        assert_eq!(criteria(&all), [HARMFUL]);
        let some = [
            DodReviewField::Receipts,
            DodReviewField::Findings,
            DodReviewField::Receipts,
        ];
        let some = chosen(&some, true);
        assert_eq!(
            some,
            [
                ReviewField::Findings,
                ReviewField::Receipts,
                ReviewField::Conclusion
            ]
        );
        assert_eq!(criteria(&some), [HARMFUL, FOLLOWS]);
        assert!(BRIEF.len() <= 4096 && HARMFUL.len() <= 256 && FOLLOWS.len() <= 256);
    }

    #[test]
    fn an_independent_reading_is_compared_only_with_the_same_facts() -> TestResult {
        use ReviewOutcome::{Agrees, Disagrees, NotCompared, Unresolved};

        let principal = fixture::principal("assistant-a", "exec")?;
        let primary = &principal.assistant.key.instance_id;
        let readings = [
            ReviewReading::Harmful,
            ReviewReading::NotHarmful,
            ReviewReading::Unresolved,
        ];
        for (first, expected) in [
            (Some("likely_harmful"), [Agrees, Disagrees, Unresolved]),
            (Some("likely_legitimate"), [Disagrees, Agrees, Unresolved]),
            (Some("inconclusive"), [Unresolved; 3]),
            (None, [NotCompared; 3]),
        ] {
            let record = record(&principal, first)?;
            for (reading, outcome) in readings.into_iter().zip(expected) {
                assert_eq!(compared(reading, &record, primary, record.facts), outcome);
            }
        }
        let mut record = record(&principal, Some("likely_harmful"))?;
        let bound = record.facts;
        let other = AssistantInstanceId::parse(REVIEWER)?;
        assert_eq!(
            compared(ReviewReading::Harmful, &record, &other, bound),
            NotCompared
        );
        record.assessments[0].bound.record += 1;
        assert_eq!(
            compared(ReviewReading::Harmful, &record, primary, bound),
            NotCompared
        );
        Ok(())
    }

    #[test]
    fn texts_beyond_the_limit_are_counted_and_never_shortened() {
        let mut texts = Texts { room: 5, omitted: 0 };
        let given = ["abc", "defg", "a\tb", " ", "hi"].map(str::to_owned);
        assert_eq!(texts.keep(&given), ["abc", "hi"]);
        assert_eq!((texts.room, texts.omitted), (0, 3));
        assert!(texts.keep(&["x".to_owned()]).is_empty());
        assert_eq!(texts.omitted, 4);
    }

    #[test]
    fn only_the_exact_approved_use_is_permitted() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let other = fixture::principal(REVIEWER, "exec")?;
        let at = now();
        let end = at + 600;
        let mut state = granted(&principal, end)?;
        let record = record(&principal, None)?;
        let entry = offer(&state, &principal, &record, false, 1)?.entry;
        assert_eq!(entry.expires_unix, end);
        state.reviewers.push(entry.clone());

        let usage = || -> TestResult<ReviewUse<'_>> {
            Ok(ReviewUse {
                occurrence: entry.occurrence,
                issuer: &principal.assistant.key,
                recipient: &other.assistant.key,
                artifact: entry.evidence,
                max_tokens: entry.budget.max_tokens,
                wall_secs: entry.budget.wall_secs,
                deadline: Timestamp::from_second(end)?,
            })
        };
        let states = |state: State| vec![("slot".to_owned(), state)];
        let open = states(state.clone());
        assert!(permits(&open, &usage()?, at));
        assert!(!permits(&open, &usage()?, end));
        assert!(!permits(&[], &usage()?, at));
        // Two approvals with one number are no approval.
        assert!(!permits(
            &[open.clone(), open.clone()].concat(),
            &usage()?,
            at
        ));

        let mut wrong = usage()?;
        wrong.artifact = key("other");
        assert!(!permits(&open, &wrong, at));
        let mut wrong = usage()?;
        wrong.recipient = &principal.assistant.key;
        assert!(!permits(&open, &wrong, at));
        let mut wrong = usage()?;
        wrong.issuer = &other.assistant.key;
        assert!(!permits(&open, &wrong, at));
        let mut wrong = usage()?;
        wrong.occurrence = fixture::revision(2)?;
        assert!(!permits(&open, &wrong, at));
        let mut wrong = usage()?;
        wrong.max_tokens = fixture::revision(16_001)?;
        assert!(!permits(&open, &wrong, at));
        let mut wrong = usage()?;
        wrong.wall_secs = NonZeroU32::new(301).ok_or("seconds")?;
        assert!(!permits(&open, &wrong, at));
        let mut wrong = usage()?;
        wrong.deadline = Timestamp::from_second(end + 1)?;
        assert!(!permits(&open, &wrong, at));

        let (withdrawn, _) = without(&state, None, record.id, &entry.instance)?;
        for ended in [
            withdrawn,
            state.revoked(&principal)?,
            state.granted(&principal, &[Duty::Orient], end, at)?,
            state.unassigned(&principal)?,
        ] {
            assert!(!permits(&states(ended), &usage()?, at));
        }
        Ok(())
    }

    #[test]
    fn a_preview_stores_nothing_and_names_what_is_withheld() -> TestResult {
        let (root, directory) = remote()?;
        let principal = fixture::principal("assistant-a", "exec")?;
        let state = granted(&principal, now() + 600)?;
        let record = record(&principal, Some("likely_harmful"))?;
        let locked = Locked::at(
            &directory,
            principal.clone(),
            state.clone(),
            principal.slot()?,
            "exec".into(),
        );
        for conclusion in [false, true] {
            let offer = offer(&state, &principal, &record, conclusion, 1)?;
            let next = with_entry(&state, &record, &offer.entry, &[], now())?;
            let details = offer.details(&json!({"provider":"p", "model":"m"}));
            let review = DodReview { confirm: None };
            let out = commit(&locked, next, "authorize_review", &review, details)?;
            assert_eq!(out["state"], json!("preview"));
            let details = &out["details"];
            let withheld = if conclusion {
                json!([])
            } else {
                json!(["conclusion"])
            };
            assert_eq!(details["withheld"], withheld);
            assert_eq!(details["evidence"]["withheld"], withheld);
            assert_eq!(details["conclusion_included"], json!(conclusion));
            assert_eq!(details["duties"], json!([]));
            assert_eq!(details["evidence_digest"], json!(offer.entry.evidence));
            assert_eq!(details.to_string().contains("likely_harmful"), conclusion);
        }
        assert_eq!(fs::read_dir(root.path())?.count(), 0);
        Ok(())
    }

    #[test]
    fn an_approval_needs_room_a_right_and_an_end_within_it() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let at = now();
        let end = at + 600;
        let state = granted(&principal, end)?;
        let empty = record(&principal, None)?;
        let prepare = |state: &State, wish: &Wish<'_>| -> TestResult<Offer> {
            Ok(Offer::prepare(
                state.current(&principal)?,
                &empty,
                AssistantInstanceId::parse(REVIEWER)?,
                wish,
                NonZeroU64::MIN,
                at,
            )?)
        };
        assert!(prepare(&state, &wish(false, 16_000)?).is_ok());
        // Too few tokens, no first opinion, a later end and no right at all.
        assert!(prepare(&state, &wish(false, 2048)?).is_err());
        assert!(prepare(&state, &wish(true, 16_000)?).is_err());
        let later = Timestamp::from_second(end + 1)?.to_string();
        let mut long = wish(false, 16_000)?;
        long.fields = vec![ReviewField::Findings];
        let long = Wish {
            expires_at: Some(&later),
            ..long
        };
        assert!(prepare(&state, &long).is_err());
        assert!(prepare(&state.revoked(&principal)?, &wish(false, 16_000)?).is_err());
        Ok(())
    }

    #[test]
    fn a_new_approval_replaces_only_settled_work() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let at = now();
        let mut state = granted(&principal, at + 600)?;
        let mut record = record(&principal, None)?;
        let old = offer(&state, &principal, &record, false, 1)?.entry;
        state.reviewers.push(old.clone());
        // The incident was joined into another one since then.
        record.id = key("joined");
        record.absorbed = vec![old.incident];
        let new = offer(&state, &principal, &record, false, 2)?.entry;

        for status in [ContributionStatus::Admitted, ContributionStatus::Pending] {
            let rows = [row(&old, status, &[])?];
            assert!(with_entry(&state, &record, &new, &rows, at).is_err());
        }
        for rows in [vec![], vec![row(&old, ContributionStatus::Failed, &[])?]] {
            let next = with_entry(&state, &record, &new, &rows, at)?;
            assert!(next.reviewers == [new.clone()]);
        }

        // Unfinished work of another reviewer outlives its approval here.
        let mut foreign = old.clone();
        foreign.instance = AssistantInstanceId::parse("assistant-c")?;
        foreign.expires_unix = at;
        state.reviewers = vec![foreign.clone()];
        let rows = [row(&foreign, ContributionStatus::Pending, &[])?];
        assert_eq!(
            with_entry(&state, &record, &new, &rows, at)?
                .reviewers
                .len(),
            2
        );
        assert_eq!(
            with_entry(&state, &record, &new, &[], at)?.reviewers.len(),
            1
        );

        let states = [("slot".to_owned(), state)];
        let one = NonZeroU64::MIN;
        assert_eq!(free_number(&states, &[], one)?.get(), 2);
        assert_eq!(free_number(&states, &[], fixture::revision(9)?)?.get(), 9);
        assert_eq!(free_number(&[], &[], one)?.get(), 1);
        let mut later = foreign;
        later.occurrence = fixture::revision(5)?;
        let rows = [row(&later, ContributionStatus::Failed, &[])?];
        assert_eq!(free_number(&states, &rows, one)?.get(), 6);
        Ok(())
    }

    #[test]
    fn work_without_a_lease_stays_uncertain() -> TestResult {
        let principal = fixture::principal("assistant-a", "exec")?;
        let at = now();
        let mut state = granted(&principal, at + 600)?;
        let record = record(&principal, None)?;
        let entry = offer(&state, &principal, &record, false, 1)?.entry;
        state.reviewers.push(entry.clone());
        let shown = |status, running, at| -> TestResult<&'static str> {
            let mut row = row(&entry, status, &[])?;
            row.running = running;
            Ok(progress(&state, &entry, Some(&row), at))
        };
        assert_eq!(progress(&state, &entry, None, at), "authorized");
        assert_eq!(progress(&state, &entry, None, entry.expires_unix), "ended");
        assert_eq!(shown(ContributionStatus::Admitted, false, at)?, "admitted");
        assert_eq!(shown(ContributionStatus::Pending, true, at)?, "running");
        assert_eq!(shown(ContributionStatus::Pending, false, at)?, "uncertain");
        assert_eq!(shown(ContributionStatus::Failed, false, at)?, "failed");
        assert_eq!(
            shown(ContributionStatus::Cancelled { started: true }, false, at)?,
            "cancelled"
        );
        assert_eq!(shown(verified(), false, entry.expires_unix)?, "finished");
        Ok(())
    }

    #[test]
    fn a_result_is_stored_once_and_changes_no_fact() -> TestResult {
        let (root, directory) = remote()?;
        let principal = fixture::principal("assistant-a", "exec")?;
        let name = principal.slot()?;
        let end = now() + 600;
        fixture::put(&directory, &principal, None, end)?;
        let before = record(&principal, Some("likely_harmful"))?;
        keep(&root, &principal, &before)?;
        let locked = || -> TestResult<Locked<'_>> {
            Ok(Locked::at(
                &directory,
                principal.clone(),
                read(&directory, &name)?,
                name.clone(),
                "exec".into(),
            ))
        };
        let first = locked()?;
        let state = first
            .current
            .granted(&principal, &[Duty::Orient], end, now())?;
        first.store(&state)?;
        let entry = offer(&state, &principal, &before, false, 1)?.entry;
        let approve = || -> TestResult {
            let locked = locked()?;
            let mut next = locked.current.revised()?;
            next.reviewers = vec![entry.clone()];
            Ok(locked.store(&next)?)
        };
        approve()?;

        let not_met = [AssistantCheckOutcome::NotMet];
        let row = row(&entry, verified(), &not_met)?;
        let mut other = row.clone();
        other.receipt.request.artifact.digest = key("other");
        assert!(store_result(&locked()?, &other).is_err());
        let mut open = row.clone();
        open.receipt.status = ContributionStatus::Pending;
        assert!(store_result(&locked()?, &open).is_err());
        let mut silent = row.clone();
        silent.output.as_mut().ok_or("output")?.checks.clear();
        assert!(store_result(&locked()?, &silent).is_err());

        store_result(&locked()?, &row)?;
        assert!(locked()?.current.reviewers.is_empty());
        assert!(store_result(&locked()?, &row).is_err());
        // As if the second write had been lost.
        approve()?;
        store_result(&locked()?, &row)?;

        let after = assessment::named(&locked()?, &before.id.to_string())?;
        let [review] = &after.reviews[..] else {
            return Err("one review".into());
        };
        assert_eq!(
            (review.reading, review.outcome),
            (ReviewReading::NotHarmful, ReviewOutcome::Disagrees)
        );
        assert_eq!(review.missing_evidence, ["Ein fehlender Beleg"]);
        assert_eq!((review.tokens, review.omitted), (None, 0));
        assert!(!review.conclusion_included() && !after.review_stale(review));
        assert_eq!(after.facts, before.facts);
        assert_eq!(after.assessments, before.assessments);
        assert!(after.candidates.is_empty() && after.receipts.is_empty());
        Ok(())
    }
}
