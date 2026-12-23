//! What an owner device may change about the checks and about learning. This
//! only translates between the wire and the transitions of the owner commands,
//! names what stands against a change, and builds the views. It stores
//! nothing, asks no model, starts no check and answers no question.

use harw_protocol::{
    dod::{AnswerReceipt, FindingBasis, FindingRow, InboxPage, QuestionTicket},
    endpoint::EndpointKind,
    uia::{
        AssistantDefenseAnswer, AssistantDefenseCheckLimits, AssistantDefenseCheckSource,
        AssistantDefenseChecks, AssistantDefenseChecksState as ChecksState,
        AssistantDefenseConfidence as Confidence, AssistantDefenseControlKind as Kind,
        AssistantDefenseCurrentChecks, AssistantDefenseDecision,
        AssistantDefenseDecisionUse as WireUse, AssistantDefenseField as WireField,
        AssistantDefenseFieldValue as WireValue, AssistantDefenseLearnedField,
        AssistantDefenseLearning, AssistantDefenseLesson, AssistantDefenseLessonKind as WireLesson,
        AssistantDefenseLessonOrigin as WireOrigin, AssistantDefenseLessonSource,
        AssistantDefenseMissing as Missing, AssistantDefenseObservation,
        AssistantDefensePermittedChecks, AssistantDefenseSuggestion,
        AssistantDefenseSuggestionState as SuggestionState, is_safe_display_name,
    },
};
use harw_session_host::{HostError, uia_grants::UNTIL_REVOKED};
use jiff::Timestamp;

use super::{
    Assignment, DodCheckAction, DodDecisionUse, DodReview, Duty, Evidence, Frame, Locked, Result,
    State,
    assessment::{self, Decision},
    delegation::{self, CheckOperation, DiagnosticDelegation, Withdrawal},
    preferences::{self, Suggested},
    reflection::{LearningCandidate, LessonKind, LessonSource, Origin, Support},
    remote::instant,
    state::MAX_DECISIONS,
    used,
};
use crate::{
    cli::{DodPreferenceField as Field, DodPreferenceValue as Choice},
    personal_uia_workbench::PermittedChecks,
};

/// Open and declined suggestions of one reply together.
const SUGGESTIONS: usize = 8;
/// Answers which one reply shows.
const ANSWERS: usize = 16;

/// The diagnostic permission as the workbench reads it. One whose device was
/// enrolled again reads as none. An error is unknown.
pub(super) type Permission = Result<Option<PermittedChecks>>;

pub(super) enum Next {
    State(Box<State>),
    Checks(Box<delegation::Change>),
}

/// A change that is possible now, and what its preview tells about it.
pub(super) struct Proposal {
    pub next: Next,
    /// End of what it would allow. None has no end of its own.
    pub until: Option<Timestamp>,
    pub replaces: bool,
    pub removed: u16,
}

pub(super) enum Prepared {
    Ready(Box<Proposal>),
    Missing(Vec<Missing>),
}

fn note(reasons: &mut Vec<Missing>, reason: Missing) {
    if !reasons.contains(&reason) {
        reasons.push(reason);
    }
}

fn field(value: WireField) -> Field {
    match value {
        WireField::DecisionPattern => Field::DecisionPattern,
        WireField::WorkingStyle => Field::WorkingStyle,
        WireField::ReviewFocus => Field::ReviewFocus,
        WireField::Limitation => Field::Limitation,
        WireField::IncidentLesson => Field::IncidentLesson,
        WireField::PolicyImprovement => Field::PolicyImprovement,
    }
}

fn shown_field(value: Field) -> WireField {
    match value {
        Field::DecisionPattern => WireField::DecisionPattern,
        Field::WorkingStyle => WireField::WorkingStyle,
        Field::ReviewFocus => WireField::ReviewFocus,
        Field::Limitation => WireField::Limitation,
        Field::IncidentLesson => WireField::IncidentLesson,
        Field::PolicyImprovement => WireField::PolicyImprovement,
    }
}

fn choice(value: WireValue) -> Choice {
    match value {
        WireValue::Observed => Choice::Observed,
        WireValue::OneOff => Choice::OneOff,
        WireValue::SummaryFirst => Choice::SummaryFirst,
        WireValue::EvidenceFirst => Choice::EvidenceFirst,
        WireValue::ExplainUncertainty => Choice::ExplainUncertainty,
        WireValue::ExplainImpact => Choice::ExplainImpact,
    }
}

fn shown_choice(value: Choice) -> WireValue {
    match value {
        Choice::Observed => WireValue::Observed,
        Choice::OneOff => WireValue::OneOff,
        Choice::SummaryFirst => WireValue::SummaryFirst,
        Choice::EvidenceFirst => WireValue::EvidenceFirst,
        Choice::ExplainUncertainty => WireValue::ExplainUncertainty,
        Choice::ExplainImpact => WireValue::ExplainImpact,
    }
}

fn usage(value: WireUse) -> DodDecisionUse {
    match value {
        WireUse::Normal => DodDecisionUse::Normal,
        WireUse::Pin => DodDecisionUse::Pin,
        WireUse::Ignore => DodDecisionUse::Ignore,
        WireUse::Forget => DodDecisionUse::Forget,
    }
}

fn shown_usage(value: DodDecisionUse) -> WireUse {
    match value {
        DodDecisionUse::Normal => WireUse::Normal,
        DodDecisionUse::Pin => WireUse::Pin,
        DodDecisionUse::Ignore => WireUse::Ignore,
        DodDecisionUse::Forget => WireUse::Forget,
    }
}

fn shown_kind(kind: LessonKind) -> WireLesson {
    match kind {
        LessonKind::KnownGap { gap } => WireLesson::KnownGap { gap },
        LessonKind::FalseAlarm => WireLesson::FalseAlarm {},
        LessonKind::LateCoverage => WireLesson::LateCoverage {},
        LessonKind::RecoveryHeld => WireLesson::RecoveryHeld {},
        LessonKind::RecoveryReopened => WireLesson::RecoveryReopened {},
        LessonKind::ReviewRule => WireLesson::ReviewRule {},
        LessonKind::ImproveCoverage => WireLesson::ImproveCoverage {},
        LessonKind::CheckRecovery => WireLesson::CheckRecovery {},
    }
}

fn shown_origin(origin: Origin) -> WireOrigin {
    match origin {
        Origin::OperatorDecision => WireOrigin::OperatorDecision,
        Origin::SensorCoverage => WireOrigin::SensorCoverage,
        Origin::Proposal => WireOrigin::Proposal,
        Origin::DefenseReceipt => WireOrigin::DefenseReceipt,
        Origin::Assessment => WireOrigin::Assessment,
        Origin::SecondOpinion => WireOrigin::SecondOpinion,
        Origin::RecoveryPlan => WireOrigin::RecoveryPlan,
    }
}

/// Only the kind and time of each source leave this machine, no digest and no
/// text. `own_text` tells that a wording of the owner exists here.
fn shown_lesson(candidate: &LearningCandidate, own_text: bool) -> AssistantDefenseLesson {
    let sources = |rows: &[LessonSource]| {
        rows.iter()
            .map(|row| AssistantDefenseLessonSource {
                origin: shown_origin(row.origin),
                observed_unix: row.observed_unix,
            })
            .collect()
    };
    AssistantDefenseLesson {
        id: candidate.id.to_string(),
        incident: candidate.incident.to_string(),
        lesson: shown_kind(candidate.kind),
        sources: sources(&candidate.sources),
        conflicts: sources(&candidate.conflicts),
        incomplete: candidate.incomplete,
        confidence: match candidate.support() {
            Support::Conflicting => Confidence::ConflictingEvidence,
            Support::SingleIncident => Confidence::SingleIncident,
            Support::Repeated => Confidence::RepeatedObservation,
        },
        own_text,
    }
}

/// None for a right until revoked, which has no date.
fn shown_end(second: i64) -> Result<Option<Timestamp>> {
    let end = instant(second)?;
    Ok((end != UNTIL_REVOKED).then_some(end))
}

/// The same request as the owner command, without its confirmation.
fn requested(limits: &AssistantDefenseCheckLimits) -> DodCheckAction {
    DodCheckAction::Allow {
        permission: limits.permission,
        sources: limits.sources.clone(),
        inspect_session: limits.session,
        status: limits.status,
        progress: limits.progress,
        max_queries: limits.max_queries,
        max_secs: limits.max_secs,
        budget: limits.budget,
        capture: limits.capture,
        no_escalate: !limits.escalate,
        expires_at: None,
        review: DodReview { confirm: None },
    }
}

fn shown_limits(row: &DiagnosticDelegation) -> AssistantDefenseCheckLimits {
    AssistantDefenseCheckLimits {
        permission: row.target.permission,
        sources: row.target.sources.clone(),
        session: row.reads(CheckOperation::Session),
        status: row.reads(CheckOperation::Status),
        progress: row.reads(CheckOperation::Progress),
        max_queries: row.max_queries,
        max_secs: row.max_secs,
        budget: row.budget,
        capture: row.capture,
        escalate: row.escalate,
    }
}

/// What the wanted checks would need beyond the stored permission. It never
/// changes that permission, and every read asks for it again.
fn beyond(
    limits: &AssistantDefenseCheckLimits,
    permission: &Permission,
    now: Timestamp,
) -> Vec<Missing> {
    let stored = match permission {
        Err(_) => return vec![Missing::StoreUnreadable],
        Ok(None) => return vec![Missing::DiagnosticPermission],
        Ok(Some(stored)) => stored,
    };
    if stored.expires.is_some_and(|end| end <= now) {
        return vec![Missing::PermissionEnded];
    }
    // Its positions name other sources in every other revision.
    if stored.revision != limits.permission {
        return vec![Missing::PermissionChanged];
    }
    let mut reasons = Vec::new();
    let mut planned = 0_u32;
    let mut server = false;
    for position in &limits.sources {
        let source = usize::from(*position)
            .checked_sub(1)
            .and_then(|index| stored.sources.get(index));
        let Some((kind, _)) = source else {
            note(&mut reasons, Missing::SourceNotPermitted);
            continue;
        };
        // A phone shares no session.
        let session = limits.session && *kind == EndpointKind::Server;
        server |= session;
        let reads = [session, limits.status, limits.progress];
        let count = reads.into_iter().map(u32::from).sum::<u32>();
        if count == 0 {
            note(&mut reasons, Missing::ReadNotPermitted);
        }
        planned = planned.saturating_add(count);
    }
    let known = reasons.is_empty();
    if (limits.session && (!stored.session || (known && !server)))
        || (limits.status && !stored.status)
        || (limits.progress && !stored.progress)
    {
        note(&mut reasons, Missing::ReadNotPermitted);
    }
    if limits.capture && !stored.capture {
        note(&mut reasons, Missing::CaptureNotPermitted);
    }
    if planned > limits.max_queries {
        note(&mut reasons, Missing::QueryLimit);
    }
    reasons
}

/// Why this field takes nothing new now.
fn closed(state: &State, field: Field, at: i64) -> Option<Missing> {
    match state.preferences.facts(field, at) {
        Some(facts) if !facts.active => Some(Missing::FieldNotEnabled),
        Some(facts) if facts.pinned => Some(Missing::FieldPinned),
        Some(_) => None,
        None => Some(Missing::FieldNotEnabled),
    }
}

fn single_sensors(a: &Assignment) -> bool {
    a.terms
        .as_ref()
        .is_some_and(|terms| !terms.scope.sources.is_empty())
}

fn stored<'s>(state: &'s State, receipt: &str) -> Option<&'s Decision> {
    state
        .assignment
        .as_ref()?
        .decisions
        .iter()
        .find(|d| d.receipt.request.request_id == receipt)
}

/// What stands against a change before the source of findings is asked. Only
/// a change which takes something back passes for every device of this owner.
pub(super) fn obstacles(
    locked: &Locked<'_>,
    kind: &Kind,
    permission: impl FnOnce() -> Permission,
    at: i64,
) -> Vec<Missing> {
    let state = &locked.current;
    let mut reasons = Vec::new();
    if !kind.shrinks() {
        let Ok(a) = state.current(&locked.principal) else {
            return vec![Missing::OtherDevice];
        };
        if let Kind::AllowChecks { limits } = kind {
            if a.terms.is_none() {
                note(&mut reasons, Missing::Limits);
            }
            if delegation::duty_grant(a, Duty::Diagnose, at).is_none() {
                note(&mut reasons, Missing::DiagnoseDuty);
            }
            let now = Timestamp::from_second(at).unwrap_or(Timestamp::MAX);
            for reason in beyond(limits, &permission(), now) {
                note(&mut reasons, reason);
            }
            return reasons;
        }
        if locked.rule != a.principal.rule {
            note(&mut reasons, Missing::LeadingRuleOnly);
        }
        if delegation::learning(a, at).is_none() {
            note(&mut reasons, Missing::LearnDuty);
        }
        if !reasons.is_empty() {
            return reasons;
        }
        let lesson = matches!(kind, Kind::AcceptLesson { .. } | Kind::DeclineLesson { .. });
        if lesson && single_sensors(a) {
            return vec![Missing::SingleSensors];
        }
    }
    let reason = match kind {
        Kind::EnableField { field: name } => state
            .preferences
            .facts(field(*name), at)
            .map(|_| Missing::FieldAlreadyEnabled),
        Kind::PinField { field: name } | Kind::UnpinField { field: name } => {
            closed(state, field(*name), at).filter(|reason| *reason != Missing::FieldPinned)
        }
        Kind::ClearField { field: name } | Kind::DisableField { field: name } => state
            .preferences
            .facts(field(*name), at)
            .is_none()
            .then_some(Missing::FieldNotEnabled),
        Kind::Observe {
            receipt,
            field: name,
            ..
        } => closed(state, field(*name), at).or_else(|| {
            let Some(decision) = stored(state, receipt) else {
                return Some(Missing::AnswerUnknown);
            };
            let full = state
                .preferences
                .facts(field(*name), at)
                .is_some_and(|facts| facts.full);
            (full
                && !state
                    .preferences
                    .observes(field(*name), decision)
                    .unwrap_or(false))
            .then_some(Missing::FieldFull)
        }),
        Kind::RewordLesson { lesson, .. } => state
            .preferences
            .holding(lesson)
            .and_then(|(field, _)| closed(state, field, at)),
        Kind::RemoveLesson { lesson } => state
            .preferences
            .holding(lesson)
            .is_none()
            .then_some(Missing::Unchanged),
        Kind::UseDecision { receipt, usage } => match stored(state, receipt) {
            Some(_) => None,
            None if *usage == WireUse::Forget => Some(Missing::Unchanged),
            None => Some(Missing::AnswerUnknown),
        },
        Kind::LearnAnswer { receipt } => match stored(state, receipt) {
            Some(_) => Some(Missing::Unchanged),
            None => state
                .assignment
                .as_ref()
                .is_some_and(|a| a.decisions.len() >= MAX_DECISIONS)
                .then_some(Missing::StoreFull),
        },
        // The candidate names its field only once its incident was read.
        Kind::AcceptLesson { .. }
        | Kind::DeclineLesson { .. }
        | Kind::AllowChecks { .. }
        | Kind::WithdrawChecks {} => None,
    };
    reasons.extend(reason);
    reasons
}

/// The receipt which a change names, if it needs a fresh proof that this is
/// an answer of the same person.
pub(super) fn attested(kind: &Kind) -> Option<&str> {
    match kind {
        Kind::Observe { receipt, .. } | Kind::LearnAnswer { receipt } => Some(receipt),
        Kind::UseDecision { receipt, usage } if *usage != WireUse::Forget => Some(receipt),
        Kind::UseDecision { .. }
        | Kind::AllowChecks { .. }
        | Kind::WithdrawChecks {}
        | Kind::EnableField { .. }
        | Kind::DisableField { .. }
        | Kind::PinField { .. }
        | Kind::UnpinField { .. }
        | Kind::ClearField { .. }
        | Kind::AcceptLesson { .. }
        | Kind::DeclineLesson { .. }
        | Kind::RewordLesson { .. }
        | Kind::RemoveLesson { .. } => None,
    }
}

/// Whether the inbox proves exactly this receipt for the asking person.
pub(super) fn proves(inbox: &InboxPage, receipt: &str) -> bool {
    inbox
        .answer_scope
        .as_deref()
        .is_some_and(|scope| !scope.is_empty())
        && inbox
            .receipt
            .as_ref()
            .is_some_and(|row| row.request.request_id == receipt)
}

/// The finding of an answer, while the current page still shows it.
fn asked<'f>(
    findings: &'f [FindingRow],
    ticket: &QuestionTicket,
    leading: &str,
) -> std::result::Result<&'f FindingRow, Missing> {
    let row = findings
        .iter()
        .find(|row| {
            row.id == ticket.finding_id
                && row.record_digest.as_deref() == Some(ticket.record_digest.as_str())
        })
        .ok_or(Missing::AnswerUnknown)?;
    if row.rule != leading {
        return Err(Missing::LeadingRuleOnly);
    }
    Ok(row)
}

/// The verified finding behind the proved receipt, or why there is none.
fn evidence(locked: &Locked<'_>, frame: &Frame) -> Result<std::result::Result<Evidence, Missing>> {
    let inbox = frame.inbox()?;
    let receipt = inbox.receipt.as_ref().ok_or(HostError::Revoked)?;
    let row = match asked(
        &frame.snapshot.findings,
        &receipt.request.ticket,
        &locked.rule,
    ) {
        Ok(row) => row,
        Err(reason) => return Ok(Err(reason)),
    };
    let Some(evidence) = delegation::verified(locked, frame, row, Duty::Learn)? else {
        return Ok(Err(Missing::AnswerUnknown));
    };
    if evidence.gap || !evidence.sensor_bound || evidence.unresolved() {
        return Ok(Err(Missing::ProtectionSource));
    }
    Ok(Ok(evidence))
}

/// Whether an observation can rest on it. A decision itself needs less, but
/// `receipt_context` refuses anything else for an observation.
fn observable(evidence: &Evidence) -> bool {
    !evidence.coverage_incomplete && evidence.basis == Some(FindingBasis::Observed)
}

fn refused(reason: Missing) -> Result<Prepared> {
    Ok(Prepared::Missing(vec![reason]))
}

/// Prepares the change through the transitions of the owner commands. The
/// caller has found no obstacle. An error is refused without a reason.
pub(super) fn prepare(
    locked: &Locked<'_>,
    kind: &Kind,
    frame: Option<&Frame>,
    at: i64,
) -> Result<Prepared> {
    let state = &locked.current;
    let ends = |field: Field| state.preferences.expires(field);
    if let Some(receipt) = attested(kind) {
        let frame = frame.ok_or(HostError::Revoked)?;
        if !proves(frame.inbox()?, receipt) {
            return refused(Missing::AnswerUnknown);
        }
    }
    // The next state, its end, whether it replaces and whether it adds.
    let (next, until, replaces, adds) = match kind {
        Kind::AllowChecks { limits } => {
            if delegation::shown(locked).is_err() {
                return refused(Missing::StoreUnreadable);
            }
            let a = state.current(&locked.principal)?;
            let change = delegation::allowing(locked, &requested(limits))?;
            if change.idle(a, at) {
                return refused(Missing::Unchanged);
            }
            let end = change.allowed().ok_or(HostError::Revoked)?.expires_unix;
            return Ok(Prepared::Ready(Box::new(Proposal {
                until: shown_end(end)?,
                replaces: change.replaced()?.is_some(),
                removed: 0,
                next: Next::Checks(Box::new(change)),
            })));
        }
        Kind::WithdrawChecks {} => {
            return match delegation::withdrawing(locked) {
                Err(_) => refused(Missing::StoreUnreadable),
                Ok(Withdrawal::Foreign) => refused(Missing::OtherDevice),
                Ok(Withdrawal::Nothing) => refused(Missing::Unchanged),
                Ok(Withdrawal::Ready(change)) => Ok(Prepared::Ready(Box::new(Proposal {
                    next: Next::Checks(change),
                    until: None,
                    replaces: false,
                    removed: 0,
                }))),
            };
        }
        Kind::EnableField { field: name } => {
            let a = state.current(&locked.principal)?;
            let (next, _) = preferences::enabled(state, a, field(*name), None)?;
            let end = next.preferences.expires(field(*name));
            (next, end, false, true)
        }
        Kind::PinField { field: name } | Kind::UnpinField { field: name } => {
            let pin = matches!(kind, Kind::PinField { .. });
            let (next, _) = preferences::pinned(state, field(*name), pin)?;
            (next, None, false, false)
        }
        Kind::ClearField { field: name } | Kind::DisableField { field: name } => {
            let disable = matches!(kind, Kind::DisableField { .. });
            let (next, _) = preferences::cleared(locked, field(*name), disable)?;
            (next, None, false, false)
        }
        Kind::Observe {
            receipt,
            field: name,
            value,
            replaces,
        } => {
            let frame = frame.ok_or(HostError::Revoked)?;
            let evidence = match evidence(locked, frame)? {
                Ok(evidence) => evidence,
                Err(reason) => return refused(reason),
            };
            if !observable(&evidence) {
                return refused(Missing::ProtectionSource);
            }
            let chosen = (field(*name), choice(*value));
            let given = replaces.as_deref();
            let (next, _) =
                preferences::observed(locked, frame, &evidence, receipt, chosen, given)?;
            (next, ends(chosen.0), given.is_some(), true)
        }
        Kind::AcceptLesson {
            incident,
            candidate,
            wording,
        } => {
            let a = state.current(&locked.principal)?;
            let found = preferences::suggested(locked, a, incident, candidate)?;
            let field = found.kind.field();
            if let Some(reason) = closed(state, field, at) {
                return refused(reason);
            }
            let held = state.preferences.holding(candidate).is_some();
            let full = state.preferences.facts(field, at);
            if !held && full.is_some_and(|facts| facts.full) {
                return refused(Missing::FieldFull);
            }
            let next = preferences::accepted(state, found, wording.as_deref())?;
            (next, ends(field), held, true)
        }
        Kind::DeclineLesson {
            incident,
            candidate,
        } => {
            let a = state.current(&locked.principal)?;
            let found = preferences::suggested(locked, a, incident, candidate)?;
            if let Some(reason) = closed(state, found.kind.field(), at) {
                return refused(reason);
            }
            let next = preferences::declined(state, &found)?;
            (next, None, false, false)
        }
        Kind::RewordLesson { lesson, wording } => {
            let (_, own_text) = state
                .preferences
                .holding(lesson)
                .ok_or(HostError::NotFound)?;
            let next = preferences::reworded(state, lesson, wording.as_deref())?;
            (next, None, own_text, wording.is_some())
        }
        Kind::RemoveLesson { lesson } => {
            (preferences::removed(locked, lesson)?, None, false, false)
        }
        Kind::UseDecision {
            receipt,
            usage: chosen,
        } => {
            if *chosen != WireUse::Forget {
                let frame = frame.ok_or(HostError::Revoked)?;
                let a = state.current(&locked.principal)?;
                let person = preferences::person(frame.inbox()?)?;
                // A decision of somebody else is not named as such.
                if person.is_none() || stored(state, receipt).is_none_or(|d| d.actor != person) {
                    return refused(Missing::AnswerUnknown);
                }
                if !preferences::retained(a, frame, at)?
                    .iter()
                    .any(|d| d.receipt.request.request_id == *receipt)
                {
                    return refused(Missing::AnswerUnknown);
                }
            }
            let next = used(locked, receipt, usage(*chosen), at)?;
            (next, None, false, false)
        }
        Kind::LearnAnswer { receipt } => {
            let frame = frame.ok_or(HostError::Revoked)?;
            let evidence = match evidence(locked, frame)? {
                Ok(evidence) => evidence,
                Err(reason) => return refused(reason),
            };
            let (next, decision) = assessment::learned(locked, frame, &evidence, receipt)?;
            (next, Some(decision.expires_unix), false, true)
        }
    };
    settled(locked, next, until, replaces, adds)
}

/// Refuses a next state that changes nothing or finds no room.
fn settled(
    locked: &Locked<'_>,
    next: State,
    until: Option<i64>,
    replaces: bool,
    adds: bool,
) -> Result<Prepared> {
    let before = &locked.current;
    if next.preferences == before.preferences && next.assignment == before.assignment {
        return refused(Missing::Unchanged);
    }
    if adds && (preferences::exhausted(&next) || !preferences::fits(locked, &next)) {
        return refused(Missing::StoreFull);
    }
    next.preferences.validate(&next)?;
    let lost = before.preferences.lost(&next.preferences);
    Ok(Prepared::Ready(Box::new(Proposal {
        until: until.map(shown_end).transpose()?.flatten(),
        replaces,
        removed: u16::try_from(lost).unwrap_or(u16::MAX),
        next: Next::State(Box::new(next)),
    })))
}

fn shown_permission(permission: &PermittedChecks) -> AssistantDefensePermittedChecks {
    let sources = (1_u8..)
        .zip(&permission.sources)
        .map(|(position, (kind, alias))| AssistantDefenseCheckSource {
            position,
            kind: *kind,
            display_name: Some(alias.clone()).filter(|name| is_safe_display_name(name)),
        })
        .collect();
    AssistantDefensePermittedChecks {
        revision: permission.revision,
        sources,
        session: permission.session,
        status: permission.status,
        progress: permission.progress,
        capture: permission.capture,
        until: permission.expires,
    }
}

/// The checks of one assignment for its owner's device. No check, result or
/// address is part of it.
pub(super) fn checks(
    locked: &Locked<'_>,
    permission: &Permission,
    at: i64,
) -> Result<AssistantDefenseChecks> {
    let mut missing = Vec::new();
    let own = locked.current.current(&locked.principal).ok();
    if own.is_none() {
        note(&mut missing, Missing::OtherDevice);
    }
    if let Some(a) = own {
        if a.terms.is_none() {
            note(&mut missing, Missing::Limits);
        }
        if delegation::duty_grant(a, Duty::Diagnose, at).is_none() {
            note(&mut missing, Missing::DiagnoseDuty);
        }
    }
    // The entries of another device read as none, which would be wrong here.
    let shown = own.and_then(|_| delegation::shown(locked).ok());
    if own.is_some() && shown.is_none() {
        note(&mut missing, Missing::StoreUnreadable);
    }
    let current = shown
        .as_ref()
        .and_then(|shown| shown.delegation.as_ref())
        .map(|row| {
            Ok::<_, HostError>(AssistantDefenseCurrentChecks {
                limits: shown_limits(row),
                until: shown_end(row.expires_unix)?,
            })
        })
        .transpose()?;
    let state = match &shown {
        None => ChecksState::Unknown,
        Some(_) if current.is_none() => ChecksState::NotAllowed,
        Some(shown) if shown.effective => ChecksState::Allowed,
        Some(_) => ChecksState::Ended,
    };
    let now = Timestamp::from_second(at).map_err(|_| HostError::Revoked)?;
    let permitted = match permission {
        Err(_) => {
            note(&mut missing, Missing::StoreUnreadable);
            None
        }
        Ok(None) => {
            note(&mut missing, Missing::DiagnosticPermission);
            None
        }
        Ok(Some(row)) if row.expires.is_some_and(|end| end <= now) => {
            note(&mut missing, Missing::PermissionEnded);
            None
        }
        Ok(Some(row)) => {
            if current
                .as_ref()
                .is_some_and(|current| current.limits.permission != row.revision)
            {
                note(&mut missing, Missing::PermissionChanged);
            }
            Some(shown_permission(row))
        }
    };
    Ok(AssistantDefenseChecks {
        state,
        current,
        permitted,
        started_24h: shown.map(|shown| u32::try_from(shown.started).unwrap_or(u32::MAX)),
        missing,
    })
}

/// Own answers without a stored decision. A forgotten one stays forgotten.
fn unrecorded<'r>(
    a: &Assignment,
    state: &State,
    answers: &'r [AnswerReceipt],
) -> Vec<&'r AnswerReceipt> {
    answers
        .iter()
        .filter(|row| {
            row.accepted_unix > 0
                && row.request.ticket.owner_epoch == a.source.dispatcher
                && !a.decisions.iter().any(|d| {
                    d.receipt.request.request_id == row.request.request_id
                        || d.receipt.request.ticket == row.request.ticket
                })
                && state.preferences.permits(row, None).is_ok()
        })
        .take(ANSWERS)
        .collect()
}

/// What a device may see of the person behind it. None is not proved.
pub(super) struct Own<'a> {
    pub decisions: Option<Vec<&'a Decision>>,
    pub answers: Option<&'a [AnswerReceipt]>,
}

/// Everything learned under one assignment. `verified` tells whether the
/// source of findings is current, without which no incident is read.
pub(super) fn learning(
    locked: &Locked<'_>,
    own: &Own<'_>,
    verified: bool,
    mut missing: Vec<Missing>,
    at: i64,
) -> Result<AssistantDefenseLearning> {
    let state = &locked.current;
    let a = state.assignment.as_ref().ok_or(HostError::Revoked)?;
    let device = state.current(&locked.principal).is_ok();
    if !device {
        note(&mut missing, Missing::OtherDevice);
    }
    let duty = delegation::learning(a, at).is_some();
    if !duty {
        note(&mut missing, Missing::LearnDuty);
    }
    if single_sensors(a) {
        note(&mut missing, Missing::SingleSensors);
    }
    let found = if device && duty && verified && !single_sensors(a) {
        let found = preferences::suggestions(locked, a, SUGGESTIONS).ok();
        if found.is_none() {
            note(&mut missing, Missing::StoreUnreadable);
        }
        found
    } else {
        None
    };
    let (suggestions, omitted) = found.map_or((None, 0), |(rows, omitted)| {
        let rows = rows
            .iter()
            .map(|(state, candidate)| AssistantDefenseSuggestion {
                state: match state {
                    Suggested::Open => SuggestionState::Open,
                    Suggested::UpdatesAccepted => SuggestionState::UpdatesAccepted,
                    Suggested::Declined => SuggestionState::Declined,
                },
                lesson: shown_lesson(candidate, false),
            })
            .collect();
        (Some(rows), u32::try_from(omitted).unwrap_or(u32::MAX))
    });
    let fields = state
        .preferences
        .seen(own.decisions.as_deref(), at)
        .into_iter()
        .map(|row| {
            Ok(AssistantDefenseLearnedField {
                field: shown_field(row.field),
                active: row.active,
                pinned: row.pinned,
                until: shown_end(row.expires_unix)?,
                observations: row.observations.map(|rows| {
                    rows.into_iter()
                        .map(|row| AssistantDefenseObservation {
                            id: row.id.to_string(),
                            value: shown_choice(row.value),
                            receipt: row.receipt.request.request_id.clone(),
                            decided_unix: row.receipt.accepted_unix,
                        })
                        .collect()
                }),
                lessons: row.lessons.map(|rows| {
                    rows.into_iter()
                        .map(|(candidate, own_text)| shown_lesson(candidate, own_text))
                        .collect()
                }),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let decisions = own.decisions.as_ref().map(|rows| {
        rows.iter()
            .map(|d| AssistantDefenseDecision {
                receipt: d.receipt.request.request_id.clone(),
                answer: d.receipt.request.answer,
                decided_unix: d.receipt.accepted_unix,
                usage: shown_usage(d.usage),
                own_text: d.rationale.is_some(),
            })
            .collect::<Vec<_>>()
    });
    let answers = own.answers.map(|rows| {
        unrecorded(a, state, rows)
            .into_iter()
            .map(|row| AssistantDefenseAnswer {
                receipt: row.request.request_id.clone(),
                answer: row.request.answer,
                decided_unix: row.accepted_unix,
            })
            .collect()
    });
    let visible = decisions.as_ref().map_or(0, Vec::len);
    Ok(AssistantDefenseLearning {
        fields,
        decisions,
        answers,
        suggestions,
        omitted,
        others_hidden: visible < a.decisions.len(),
        missing,
    })
}

#[cfg(test)]
pub(super) mod tests {
    use std::{fs::File, num::NonZeroU64, os::unix::fs::PermissionsExt as _};

    use harw_protocol::dod::TriageAnswer;
    use harw_types::{ContentDigest, DeviceId};
    use tempfile::TempDir;

    use super::*;
    use crate::{
        personal_uia_defense::{
            reflection::tests::decision,
            state::{self, fixture, now, unlimited},
        },
        personal_uia_provision::open_private,
    };

    type TestResult<T = ()> = std::result::Result<T, Box<dyn std::error::Error>>;

    /// An inbox without any answer.
    pub(in crate::personal_uia_defense) fn inbox(owner_epoch: &str) -> InboxPage {
        InboxPage {
            owner_epoch: owner_epoch.into(),
            source_current: true,
            coverage_gap: false,
            skipped_unattributed: 0,
            open_incidents: None,
            queued: 0,
            in_flight: 0,
            pending_total: 0,
            as_of_unix: 100,
            questions: Vec::new(),
            recent_answers: Vec::new(),
            journal: None,
            question_next: None,
            question_gap: false,
            receipt: None,
            answer_scope: None,
            terminal_committed: None,
            terminal: Vec::new(),
        }
    }

    fn remote() -> TestResult<(TempDir, File)> {
        let root = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir()?;
        let directory = open_private(root.path())?;
        Ok((root, directory))
    }

    /// The stored assignment of `assistant-a` with exactly these duties.
    fn assigned<'d>(directory: &'d File, terms: bool, duties: &[Duty]) -> TestResult<Locked<'d>> {
        let principal = fixture::principal("assistant-a", "exec")?;
        let terms = terms.then(|| fixture::terms(&["exec"], &[])).transpose()?;
        let mut current = fixture::put(directory, &principal, terms, unlimited())?;
        let name = principal.slot()?;
        let at = |current| {
            let rule = principal.rule.clone();
            Locked::at(directory, principal.clone(), current, name.clone(), rule)
        };
        if !duties.is_empty() {
            let next = current.granted(&principal, duties, unlimited(), now())?;
            at(current).store(&next)?;
            current = state::read(directory, &name)?;
        }
        Ok(at(current))
    }

    fn permission() -> PermittedChecks {
        PermittedChecks {
            revision: NonZeroU64::MIN,
            sources: vec![
                (EndpointKind::Server, "Server".into()),
                (EndpointKind::Android, "Telefon\u{7}".into()),
            ],
            session: true,
            status: true,
            progress: false,
            capture: false,
            expires: None,
        }
    }

    fn limits(sources: &[u8]) -> AssistantDefenseCheckLimits {
        AssistantDefenseCheckLimits {
            permission: NonZeroU64::MIN,
            sources: sources.to_vec(),
            session: false,
            status: true,
            progress: false,
            max_queries: 4,
            max_secs: 45,
            budget: 3,
            capture: false,
            escalate: true,
        }
    }

    fn allow(limits: AssistantDefenseCheckLimits) -> Kind {
        Kind::AllowChecks { limits }
    }

    fn found(locked: &Locked<'_>, kind: &Kind) -> Vec<Missing> {
        obstacles(locked, kind, || Ok(Some(permission())), now())
    }

    fn ready(prepared: Prepared) -> TestResult<Proposal> {
        match prepared {
            Prepared::Ready(proposal) => Ok(*proposal),
            Prepared::Missing(reasons) => Err(format!("{reasons:?}").into()),
        }
    }

    fn missing(prepared: Prepared) -> Vec<Missing> {
        match prepared {
            Prepared::Ready(_) => Vec::new(),
            Prepared::Missing(reasons) => reasons,
        }
    }

    #[test]
    fn every_choice_has_exactly_one_counterpart() {
        for row in WireField::ALL {
            assert_eq!(shown_field(field(row)), row);
        }
        for row in [
            WireValue::Observed,
            WireValue::OneOff,
            WireValue::SummaryFirst,
            WireValue::EvidenceFirst,
            WireValue::ExplainUncertainty,
            WireValue::ExplainImpact,
        ] {
            assert_eq!(shown_choice(choice(row)), row);
        }
        for row in [
            WireUse::Normal,
            WireUse::Pin,
            WireUse::Ignore,
            WireUse::Forget,
        ] {
            assert_eq!(shown_usage(usage(row)), row);
        }
    }

    #[test]
    fn checks_never_reach_beyond_the_stored_permission() {
        let now = Timestamp::from_second(1_000).unwrap_or(Timestamp::MAX);
        let of =
            |wanted: &AssistantDefenseCheckLimits| beyond(wanted, &Ok(Some(permission())), now);
        assert!(of(&limits(&[2, 1])).is_empty());
        let none = beyond(&limits(&[1]), &Ok(None), now);
        assert_eq!(none, [Missing::DiagnosticPermission]);
        let unread = beyond(&limits(&[1]), &Err(HostError::Revoked), now);
        assert_eq!(unread, [Missing::StoreUnreadable]);
        let mut ended = permission();
        ended.expires = Some(now);
        let ended = beyond(&limits(&[1]), &Ok(Some(ended)), now);
        assert_eq!(ended, [Missing::PermissionEnded]);
        let mut changed = permission();
        changed.revision = NonZeroU64::MAX;
        let changed = beyond(&limits(&[1]), &Ok(Some(changed)), now);
        assert_eq!(changed, [Missing::PermissionChanged]);

        assert_eq!(of(&limits(&[3])), [Missing::SourceNotPermitted]);
        let mut wanted = limits(&[1]);
        wanted.progress = true;
        assert_eq!(of(&wanted), [Missing::ReadNotPermitted]);
        // A phone shares no session, so nothing is left to read there.
        let mut wanted = limits(&[2]);
        (wanted.session, wanted.status) = (true, false);
        assert_eq!(of(&wanted), [Missing::ReadNotPermitted]);
        wanted.status = true;
        assert_eq!(of(&wanted), [Missing::ReadNotPermitted]);
        let mut wanted = limits(&[1]);
        wanted.capture = true;
        assert_eq!(of(&wanted), [Missing::CaptureNotPermitted]);
        let mut wanted = limits(&[1, 2]);
        wanted.session = true;
        wanted.max_queries = 2;
        assert_eq!(of(&wanted), [Missing::QueryLimit]);
        wanted.max_queries = 3;
        assert!(of(&wanted).is_empty());
    }

    #[test]
    fn checks_are_proposed_only_with_limits_duty_and_own_device() -> TestResult {
        let (_root, directory) = remote()?;
        let bare = assigned(&directory, false, &[])?;
        assert_eq!(
            found(&bare, &allow(limits(&[1]))),
            [Missing::Limits, Missing::DiagnoseDuty]
        );
        let (_root, directory) = remote()?;
        let locked = assigned(&directory, true, &[Duty::Diagnose])?;
        let kind = allow(limits(&[1]));
        assert!(found(&locked, &kind).is_empty());
        let proposal = ready(prepare(&locked, &kind, None, now())?)?;
        // The grant has no end of its own, and that is no date.
        assert!(proposal.until.is_none() && !proposal.replaces);
        let Next::Checks(change) = proposal.next else {
            return Err("checks".into());
        };
        delegation::store(&locked, &change, || true)?;
        let again = prepare(&locked, &kind, None, now())?;
        assert_eq!(missing(again), [Missing::Unchanged]);
        let other = ready(prepare(&locked, &allow(limits(&[2])), None, now())?)?;
        assert!(other.replaces);

        let view = checks(&locked, &Ok(Some(permission())), now())?;
        assert_eq!(view.state, ChecksState::Allowed);
        assert_eq!(view.started_24h, Some(0));
        let current = view.current.ok_or("current")?;
        assert!(current.limits == limits(&[1]) && current.until.is_none());
        let sources = view.permitted.ok_or("permitted")?.sources;
        assert_eq!(sources[0].display_name.as_deref(), Some("Server"));
        assert!(sources[1].display_name.is_none());
        assert!(view.missing.is_empty());
        let unread = checks(&locked, &Err(HostError::Revoked), now())?;
        assert!(unread.permitted.is_none());
        assert_eq!(unread.missing, [Missing::StoreUnreadable]);

        let mut foreign = assigned_again(&locked)?;
        foreign.principal.device = DeviceId::try_from_str("another")?;
        assert_eq!(found(&foreign, &kind), [Missing::OtherDevice]);
        let withdrawn = prepare(&foreign, &Kind::WithdrawChecks {}, None, now())?;
        assert_eq!(missing(withdrawn), [Missing::OtherDevice]);
        let view = checks(&foreign, &Ok(None), now())?;
        assert_eq!(view.state, ChecksState::Unknown);
        assert!(view.started_24h.is_none());
        assert_eq!(
            view.missing,
            [Missing::OtherDevice, Missing::DiagnosticPermission]
        );
        Ok(())
    }

    /// The same stored assignment once more.
    fn assigned_again<'d>(locked: &Locked<'d>) -> TestResult<Locked<'d>> {
        let principal = locked.principal.clone();
        let name = principal.slot()?;
        let current = state::read(locked.remote, &name)?;
        let rule = locked.rule.clone();
        Ok(Locked::at(locked.remote, principal, current, name, rule))
    }

    #[test]
    fn checks_can_be_withdrawn_without_a_grant() -> TestResult {
        let (_root, directory) = remote()?;
        let locked = assigned(&directory, true, &[Duty::Diagnose])?;
        let withdraw = Kind::WithdrawChecks {};
        let nothing = prepare(&locked, &withdraw, None, now())?;
        assert_eq!(missing(nothing), [Missing::Unchanged]);
        let proposal = ready(prepare(&locked, &allow(limits(&[1])), None, now())?)?;
        let Next::Checks(change) = proposal.next else {
            return Err("checks".into());
        };
        delegation::store(&locked, &change, || true)?;
        locked.store(&locked.current.revoked(&locked.principal)?)?;
        let ended = assigned_again(&locked)?;
        assert!(found(&ended, &withdraw).is_empty());
        assert_eq!(checks(&ended, &Ok(None), now())?.state, ChecksState::Ended);
        let proposal = ready(prepare(&ended, &withdraw, None, now())?)?;
        assert!(matches!(proposal.next, Next::Checks(_)));
        Ok(())
    }

    /// Prepares a change that needs no source of findings here and applies it.
    fn applied(locked: &mut Locked<'_>, kind: &Kind) -> TestResult<Proposal> {
        let reasons = found(locked, kind);
        if !reasons.is_empty() {
            return Err(format!("{reasons:?}").into());
        }
        let proposal = ready(prepare(locked, kind, None, now())?)?;
        if let Next::State(next) = &proposal.next {
            locked.current = (**next).clone();
        }
        Ok(proposal)
    }

    #[test]
    fn a_field_names_why_it_cannot_change() -> TestResult {
        let (_root, directory) = remote()?;
        let bare = assigned(&directory, false, &[])?;
        let name = WireField::WorkingStyle;
        let enable = Kind::EnableField { field: name };
        assert_eq!(found(&bare, &enable), [Missing::LearnDuty]);

        let (_root, directory) = remote()?;
        let mut locked = assigned(&directory, false, &[Duty::Learn])?;
        let pin = Kind::PinField { field: name };
        let clear = Kind::ClearField { field: name };
        let disable = Kind::DisableField { field: name };
        for kind in [&pin, &clear, &disable] {
            assert_eq!(found(&locked, kind), [Missing::FieldNotEnabled]);
        }
        let enabled = applied(&mut locked, &enable)?;
        assert!(enabled.until.is_none() && enabled.removed == 0);
        assert_eq!(found(&locked, &enable), [Missing::FieldAlreadyEnabled]);
        applied(&mut locked, &pin)?;
        let again = prepare(&locked, &pin, None, now())?;
        assert_eq!(missing(again), [Missing::Unchanged]);
        let observe = Kind::Observe {
            receipt: "01234567-89ab-4cde-afe1-000000000007".into(),
            field: name,
            value: WireValue::SummaryFirst,
            replaces: None,
        };
        assert_eq!(found(&locked, &observe), [Missing::FieldPinned]);
        applied(&mut locked, &Kind::UnpinField { field: name })?;
        assert_eq!(found(&locked, &observe), [Missing::AnswerUnknown]);
        // An empty field has nothing to clear, but it can be disabled.
        let empty = prepare(&locked, &clear, None, now())?;
        assert_eq!(missing(empty), [Missing::Unchanged]);
        locked.rule = "egress-flow".into();
        assert_eq!(found(&locked, &pin), [Missing::LeadingRuleOnly]);
        applied(&mut locked, &disable)?;
        assert!(locked.current.preferences.is_empty());
        Ok(())
    }

    #[test]
    fn an_answer_is_learned_only_with_its_own_proof() -> TestResult {
        let (_root, directory) = remote()?;
        let mut locked = assigned(&directory, false, &[Duty::Learn])?;
        let mut row = decision(7, TriageAnswer::AllowCurrent);
        row.expires_unix = unlimited();
        let receipt = row.receipt.request.request_id.clone();
        let learn = Kind::LearnAnswer {
            receipt: receipt.clone(),
        };
        assert!(found(&locked, &learn).is_empty());
        // Without a frame there is no receipt, and nothing is prepared.
        assert!(prepare(&locked, &learn, None, now()).is_err());

        let mut page = inbox("00000000-0000-4000-8000-000000000003");
        assert!(!proves(&page, &receipt));
        page.receipt = Some(row.receipt.clone());
        assert!(!proves(&page, &receipt));
        page.answer_scope = Some("phone".into());
        assert!(proves(&page, &receipt));
        assert!(!proves(&page, "another"));

        let principal = locked.principal.clone();
        locked.current.edit(&principal)?.decisions = vec![row];
        assert_eq!(found(&locked, &learn), [Missing::Unchanged]);
        let using = |usage| Kind::UseDecision {
            receipt: receipt.clone(),
            usage,
        };
        assert!(prepare(&locked, &using(WireUse::Pin), None, now()).is_err());
        let forgotten = applied(&mut locked, &using(WireUse::Forget))?;
        assert!(forgotten.until.is_none());
        let a = locked.current.current(&principal)?;
        assert!(a.decisions.is_empty());
        assert_eq!(
            found(&locked, &using(WireUse::Forget)),
            [Missing::Unchanged]
        );
        assert_eq!(
            found(&locked, &using(WireUse::Pin)),
            [Missing::AnswerUnknown]
        );
        Ok(())
    }

    #[test]
    fn an_answer_counts_only_for_the_exact_shown_finding() {
        let receipt = decision(7, TriageAnswer::AllowCurrent).receipt;
        let ticket = &receipt.request.ticket;
        let mut row = FindingRow {
            id: ticket.finding_id.clone(),
            rule: "exec".into(),
            severity: "high".into(),
            observed_unix: 50,
            summary: String::new(),
            instance: None,
            sequence: None,
            scope_obfuscated: false,
            basis: None,
            sensor: None,
            record_digest: Some(ticket.record_digest.clone()),
            containment: None,
            attribution: None,
            origin: None,
        };
        let reason =
            |row: &FindingRow, leading| asked(std::slice::from_ref(row), ticket, leading).err();
        assert!(reason(&row, "exec").is_none());
        assert_eq!(reason(&row, "egress-flow"), Some(Missing::LeadingRuleOnly));
        row.record_digest = Some("ab".repeat(32));
        assert_eq!(reason(&row, "exec"), Some(Missing::AnswerUnknown));
        assert_eq!(
            asked(&[], ticket, "exec").err(),
            Some(Missing::AnswerUnknown)
        );
    }

    #[test]
    fn an_observation_needs_a_complete_and_observed_finding() {
        let mut row = assessment::tests::evidence();
        row.coverage_incomplete = false;
        assert!(observable(&row));
        row.coverage_incomplete = true;
        assert!(!observable(&row));
        row.coverage_incomplete = false;
        row.basis = None;
        assert!(!observable(&row));
    }

    #[test]
    fn decisions_of_others_are_named_but_not_shown() -> TestResult {
        let (_root, directory) = remote()?;
        let mut locked = assigned(&directory, false, &[Duty::Learn])?;
        let principal = locked.principal.clone();
        let mut rows = vec![
            decision(7, TriageAnswer::AllowCurrent),
            decision(2, TriageAnswer::AllowCurrent),
        ];
        rows[0].rationale = Some("Geheime Notiz".into());
        rows[1].actor = Some(ContentDigest::of(b"another"));
        for row in &mut rows {
            row.expires_unix = unlimited();
        }
        let later = decision(3, TriageAnswer::TreatNormally).receipt;
        let answers = [rows[0].receipt.clone(), later.clone()];
        locked.current.edit(&principal)?.decisions = rows;
        let a = locked.current.current(&principal)?;
        let own = Own {
            decisions: Some(vec![&a.decisions[0]]),
            answers: Some(&answers),
        };
        let view = learning(&locked, &own, false, Vec::new(), now())?;
        assert!(view.others_hidden && view.missing.is_empty());
        let text = serde_json::to_string(&view)?;
        assert!(!text.contains("Geheime"));
        let shown = view.decisions.ok_or("decisions")?;
        assert!(shown.len() == 1 && shown[0].own_text);
        // Only the answer without a stored decision is left to learn from.
        let open = view.answers.ok_or("answers")?;
        assert_eq!(open.len(), 1);
        assert_eq!(open[0].receipt, later.request.request_id);
        assert!(view.suggestions.is_none());

        let unproved = Own {
            decisions: None,
            answers: None,
        };
        let view = learning(&locked, &unproved, false, Vec::new(), now())?;
        assert!(view.decisions.is_none() && view.others_hidden);
        Ok(())
    }
}
