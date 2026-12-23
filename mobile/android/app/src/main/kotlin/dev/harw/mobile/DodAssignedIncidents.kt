package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.Warning
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileDodAnalysis
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAssessmentQuestion
import uniffi.harw_mobile_ffi.MobileDodAssessmentState
import uniffi.harw_mobile_ffi.MobileDodAssignedIncident
import uniffi.harw_mobile_ffi.MobileDodAssignedWork
import uniffi.harw_mobile_ffi.MobileDodAssignmentAdvice
import uniffi.harw_mobile_ffi.MobileDodAssignmentDetail
import uniffi.harw_mobile_ffi.MobileDodCandidate
import uniffi.harw_mobile_ffi.MobileDodCandidateOperation
import uniffi.harw_mobile_ffi.MobileDodCandidateProgress
import uniffi.harw_mobile_ffi.MobileDodCandidateState
import uniffi.harw_mobile_ffi.MobileDodCheckState
import uniffi.harw_mobile_ffi.MobileDodChecks
import uniffi.harw_mobile_ffi.MobileDodConsequence
import uniffi.harw_mobile_ffi.MobileDodContainmentPlan
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodEvidence
import uniffi.harw_mobile_ffi.MobileDodEvidenceSource
import uniffi.harw_mobile_ffi.MobileDodHypothesisKind
import uniffi.harw_mobile_ffi.MobileDodLeaning
import uniffi.harw_mobile_ffi.MobileDodLink
import uniffi.harw_mobile_ffi.MobileDodLinkEvent
import uniffi.harw_mobile_ffi.MobileDodLinkKind
import uniffi.harw_mobile_ffi.MobileDodLinks
import uniffi.harw_mobile_ffi.MobileDodPlanStepState
import uniffi.harw_mobile_ffi.MobileDodPreference
import uniffi.harw_mobile_ffi.MobileDodPreserved
import uniffi.harw_mobile_ffi.MobileDodPrior
import uniffi.harw_mobile_ffi.MobileDodProtectedTarget
import uniffi.harw_mobile_ffi.MobileDodProtectionKind
import uniffi.harw_mobile_ffi.MobileDodProtectionState
import uniffi.harw_mobile_ffi.MobileDodRecovery
import uniffi.harw_mobile_ffi.MobileDodRecoveryPlan
import uniffi.harw_mobile_ffi.MobileDodRequiredApproval
import uniffi.harw_mobile_ffi.MobileDodReversibility
import uniffi.harw_mobile_ffi.MobileDodReview
import uniffi.harw_mobile_ffi.MobileDodReviewOutcome
import uniffi.harw_mobile_ffi.MobileDodReviewReading
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodStepBlock
import uniffi.harw_mobile_ffi.MobileDodStoredAssessment
import uniffi.harw_mobile_ffi.MobileDodTargetClass
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileDodUncertainty

/** Matching uses the assigned producer record, coordinator and both grant
 * revisions. A display name, finding ID or a still-open ticket alone is
 * insufficient to follow an assignment into another authenticated read. */
internal fun MobileDodSnapshot.currentAssignment(
    row: MobileDodAssignedIncident, elapsed: Long,
): Boolean {
    val dispatch = inbox ?: return false
    return currentHealth(elapsed) &&
        findingsState == "readable" && dispatch.sourceCurrent &&
        assignments?.singleOrNull { it == row } != null &&
        findings.singleOrNull { it.id == row.findingId && it.rule == row.rule &&
            it.instance == row.sentinel && it.sequence == row.sequence && it.recordDigest == row.recordDigest
        } != null &&
        dodSampleRemaining(maxOf(asOfUnix, dispatch.asOfUnix), minOf(asOfUnix, dispatch.asOfUnix),
            elapsed, plannedEnd = row.expiresUnix) > 0
}

/** Null without a detail that belongs to exactly this current row and read. */
internal fun MobileDodSnapshot.assignmentDetail(
    row: MobileDodAssignedIncident, elapsed: Long,
): MobileDodAssignmentDetail? {
    if (!currentAssignment(row, elapsed)) return null
    return assignmentDetails?.singleOrNull {
        it.sentinel == row.sentinel && it.sequence == row.sequence && it.observedUnix == asOfUnix
    }
}

internal fun MobileDodSnapshot.assignedTicket(
    row: MobileDodAssignedIncident, elapsed: Long,
): MobileDodTicket? {
    if (!currentAssignment(row, elapsed)) return null
    val dispatch = inbox ?: return null
    val ticket = row.ticket ?: return null
    if (dispatch.questionGap || dispatch.coverageGap || row.advice != MobileDodAssignmentAdvice.AWAITING_OWNER ||
        ticket.ownerEpoch != dispatch.ownerEpoch || ticket.findingId != row.findingId ||
        ticket.recordDigest != row.recordDigest
    ) return null
    val question = dispatch.questions.singleOrNull { it.ticket == ticket } ?: return null
    return ticket.takeIf {
        dodSampleRemaining(maxOf(asOfUnix, dispatch.asOfUnix), minOf(asOfUnix, dispatch.asOfUnix),
            elapsed, plannedEnd = question.expiresUnix) > 0
    }
}

internal fun MobileDodAssignmentAdvice.dodAdviceLabel() = when (this) {
    MobileDodAssignmentAdvice.MONITOR_ONLY -> R.string.dod_assigned_monitor
    MobileDodAssignmentAdvice.REVIEW_COVERAGE -> R.string.dod_assigned_coverage
    MobileDodAssignmentAdvice.INSPECT_CONTROLS -> R.string.dod_assigned_controls
    MobileDodAssignmentAdvice.AWAITING_OWNER -> R.string.dod_assigned_owner
}

@Composable
internal fun DodAssignedIncident(
    snapshot: MobileDodSnapshot,
    row: MobileDodAssignedIncident,
    requestedAt: Long,
    onOpen: ((MobileDodAssignedIncident) -> Unit)?,
    onAsk: ((MobileDodAssignedIncident) -> Unit)? = null,
) {
    val dispatch = snapshot.inbox ?: return
    val asOf = maxOf(snapshot.asOfUnix, dispatch.asOfUnix)
    val sample = minOf(snapshot.asOfUnix, dispatch.asOfUnix)
    val elapsed = SystemClock.elapsedRealtime() - requestedAt
    if (!snapshot.currentAssignment(row, elapsed) ||
        !currentSample(asOf, sample, requestedAt, plannedEnd = row.expiresUnix)
    ) return
    val ticket = snapshot.assignedTicket(row, elapsed)
    val expires = dispatch.questions.singleOrNull { it.ticket == ticket }?.expiresUnix
    val now = snapshot.asOfUnix + elapsed / 1_000L
    val finding = dodRecordedFinding(snapshot, row.findingId, row.recordDigest)
    DodCard {
        Text(stringResource(R.string.dod_assigned_title, row.assistantName), style = MaterialTheme.typography.titleMedium)
        Text(dodRuleTitle(row.rule)?.let { stringResource(it) } ?: dodVisibleText(row.rule))
        finding?.let {
            DodFactRow(stringResource(R.string.dod_question_source), dodOriginLine(it.origin, it.attribution))
        }
        Text(stringResource(row.advice.dodAdviceLabel()))
        DodFactRow(stringResource(R.string.dod_question_valid_until), dodUntilText(row.expiresUnix, now))
        // An older server offers no details. That is not the same as none for this incident.
        if (snapshot.assignmentDetails != null) {
            DodAssessment(snapshot.assignmentDetail(row, elapsed), now)
        }
        if (onOpen != null && ticket != null && expires != null &&
            currentSample(asOf, sample, requestedAt, plannedEnd = expires)
        ) {
            OutlinedButton(onClick = { onOpen(row) }) { Text(stringResource(R.string.dod_assigned_open)) }
        }
        if (onAsk != null) {
            OutlinedButton(onClick = { onAsk(row) }) { Text(stringResource(R.string.uia_defense_work_open)) }
        }
        Text(stringResource(R.string.dod_assigned_rights), style = MaterialTheme.typography.bodySmall)
        DodTechnicalDetails("assignment:" + row.sentinel + ":" + row.sequence) {
            val small = MaterialTheme.typography.bodySmall
            Text(stringResource(R.string.dod_assigned_finding, row.findingId, dodVisibleText(row.rule)), style = small)
            Text(stringResource(R.string.dod_assigned_instance,
                row.assistantInstance, row.assignmentRevision.toString(), row.grantRevision.toString()), style = small)
            Text(stringResource(R.string.dod_assigned_source,
                row.source, row.coordinatorEpoch.toString(), row.sentinel, row.sequence.toString()), style = small)
            Text(stringResource(R.string.dod_status_producer_digest, row.recordDigest), style = small)
            Text(stringResource(R.string.dod_assigned_until, dodTime(row.expiresUnix)), style = small)
        }
    }
}

/** Context for the reader only: it answers nothing and suggests no answer. */
@Composable
private fun DodAssessment(detail: MobileDodAssignmentDetail?, nowUnix: Long) {
    Text(
        stringResource(R.string.dod_case_title), Modifier.semantics { heading() },
        style = MaterialTheme.typography.titleSmall,
    )
    if (detail == null) {
        Text(stringResource(R.string.dod_case_missing))
        return
    }
    val recommendation = stringResource(R.string.dod_case_recommendation)
    when (val state = detail.candidate) {
        MobileDodCandidateState.NotGranted ->
            DodFactRow(recommendation, stringResource(R.string.dod_case_rec_not_granted))
        MobileDodCandidateState.Unreadable ->
            DodFactRow(recommendation, stringResource(R.string.dod_case_rec_unreadable))
        MobileDodCandidateState.NoneStored -> DodFactRow(recommendation, stringResource(R.string.dod_case_rec_none))
        is MobileDodCandidateState.Stored -> DodRecommendation(recommendation, state.candidate, nowUnix)
    }
    detail.containment?.let { DodProtection(it, nowUnix) }
    if (detail.reviews.isNotEmpty()) DodSecondOpinions(detail.reviews, nowUnix)
    DodEvidenceRow(R.string.dod_case_supporting, detail.supporting, detail.answersWithheld, nowUnix)
    DodEvidenceRow(R.string.dod_case_contradicting, detail.contradicting, detail.answersWithheld, nowUnix)
    DodFactRow(
        stringResource(R.string.dod_case_gaps),
        if (detail.coverage.isEmpty()) stringResource(R.string.dod_case_gaps_none)
        else detail.coverage.map { stringResource(it.label()) }.joinToString(", "),
    )
    val past = stringResource(R.string.dod_case_prior)
    when (val prior = detail.prior) {
        MobileDodPrior.NotGranted -> DodFactRow(past, stringResource(R.string.dod_case_prior_not_granted))
        MobileDodPrior.NotComparable -> DodFactRow(past, stringResource(R.string.dod_case_prior_not_comparable))
        is MobileDodPrior.Compared -> DodPastDecisions(past, prior, nowUnix)
    }
    DodStoredWork(detail.work, detail.answersWithheld, nowUnix)
}

@Composable
private fun DodRecommendation(label: String, candidate: MobileDodCandidate, nowUnix: Long) {
    val outdated = candidate.stale || nowUnix >= candidate.deadlineUnix
    DodFactRow(
        label, dodOperationText(candidate.operation),
        note = if (outdated) stringResource(R.string.dod_case_stale) else null,
    )
    DodFactRow(
        stringResource(R.string.dod_case_effect), stringResource(candidate.consequence.label()),
        note = stringResource(candidate.reversibility.label()),
    )
    DodFactRow(stringResource(R.string.dod_case_approval), stringResource(candidate.approval.label()))
    DodFactRow(
        stringResource(R.string.dod_case_deadline), dodWhenText(candidate.deadlineUnix, nowUnix),
        note = stringResource(R.string.dod_case_created, dodWhenText(candidate.createdUnix, nowUnix)),
    )
    DodFactRow(stringResource(R.string.dod_case_progress), stringResource(candidate.progress.label()))
    if (candidate.uncertainty.isNotEmpty()) {
        DodFactRow(
            stringResource(R.string.dod_case_uncertain),
            candidate.uncertainty.map { stringResource(it.label()) }.joinToString(", "),
        )
    }
}

@Composable
private fun dodOperationText(operation: MobileDodCandidateOperation): String = when (operation) {
    MobileDodCandidateOperation.VerifyEvidence -> stringResource(R.string.dod_case_op_verify)
    is MobileDodCandidateOperation.ReconcileReceipt ->
        stringResource(R.string.dod_case_op_reconcile, stringResource(operation.action.label()))
    MobileDodCandidateOperation.Classification -> stringResource(R.string.dod_case_op_classify)
    MobileDodCandidateOperation.HumanQuestion -> stringResource(R.string.dod_case_op_question)
    is MobileDodCandidateOperation.EnforcementProposal ->
        stringResource(R.string.dod_case_op_enforce, stringResource(operation.action.label()))
}

/** What the last readback shows for the target. It offers no action, and unknown is never shown as good. */
@Composable
private fun DodProtection(plan: MobileDodContainmentPlan, nowUnix: Long) {
    val current = nowUnix < plan.deadlineUnix
    val good = if (current) DodTone.Good else DodTone.Neutral
    val body = MaterialTheme.typography.bodyMedium
    val unknown = stringResource(R.string.dod_plan_unknown)
    Text(
        stringResource(R.string.dod_plan_heading), Modifier.semantics { heading() },
        style = MaterialTheme.typography.titleSmall,
    )
    if (!current) Text(stringResource(R.string.dod_case_stale), style = body)
    Text(
        stringResource(
            R.string.dod_plan_target,
            plan.targetClass?.let { stringResource(it.label()) } ?: unknown,
            plan.tasks?.toString() ?: unknown,
        ),
        style = body,
    )
    // An empty list says "none" only while the kind of target is known.
    if (plan.protectedTargets.isNotEmpty()) {
        val list = plan.protectedTargets.map { stringResource(it.label()) }.joinToString(", ")
        DodMarkedText(stringResource(R.string.dod_plan_protected, list), DodTone.Attention)
    } else {
        val none = if (plan.targetClass == null) unknown else stringResource(R.string.dod_plan_protected_none)
        Text(stringResource(R.string.dod_plan_protected, none), style = body)
    }

    val applied = dodProtectionNames(plan, MobileDodProtectionState.APPLIED)
    DodMarkedText(
        stringResource(R.string.dod_plan_applied, applied ?: stringResource(R.string.dod_plan_applied_none)),
        if (applied == null) DodTone.Neutral else good,
    )
    dodProtectionNames(plan, MobileDodProtectionState.NOT_APPLIED)?.let {
        DodMarkedText(stringResource(R.string.dod_plan_not_applied, it), DodTone.Attention)
    }
    dodProtectionNames(plan, MobileDodProtectionState.UNKNOWN)?.let {
        DodMarkedText(stringResource(R.string.dod_plan_not_known, it), DodTone.Neutral)
    }
    val known = plan.protections.filter { it.state != MobileDodProtectionState.UNKNOWN }
    if (known.isNotEmpty()) {
        // The oldest reading counts. One without a time leaves the time unknown.
        val times = known.mapNotNull { it.observedUnix }
        val read = if (times.size < known.size) stringResource(R.string.dod_case_time_unknown)
        else dodWhenText(times.min(), nowUnix)
        Text(stringResource(R.string.dod_plan_checked, read), style = body)
    }

    plan.steps.forEachIndexed { index, step ->
        val (text, tone) = when (val state = step.state) {
            MobileDodPlanStepState.Applied -> stringResource(step.action.doneLabel()) to good
            MobileDodPlanStepState.AwaitingApproval ->
                stringResource(R.string.dod_plan_step_ready) to DodTone.Attention
            MobileDodPlanStepState.Waiting -> stringResource(R.string.dod_plan_step_waiting) to DodTone.Neutral
            MobileDodPlanStepState.Uncertain ->
                stringResource(R.string.dod_plan_step_uncertain) to DodTone.Attention
            is MobileDodPlanStepState.Blocked ->
                stringResource(R.string.dod_plan_step_blocked, stringResource(state.reason.label())) to
                    DodTone.Attention
        }
        DodMarkedText(
            stringResource(
                R.string.dod_plan_step, (index + 1).toString(), stringResource(step.action.label()), text,
            ),
            tone,
        )
    }
}

/** Null without a protection in [state]. A partly applied one says so. */
@Composable
private fun dodProtectionNames(plan: MobileDodContainmentPlan, state: MobileDodProtectionState): String? =
    plan.protections.filter { it.state == state }.map { row ->
        val name = stringResource(row.kind.label())
        if (row.partial) stringResource(R.string.dod_plan_partly, name) else name
    }.takeIf { it.isNotEmpty() }?.joinToString(", ")

/** Who gave a second opinion and whether it agrees. The free texts stay out. */
@Composable
private fun DodSecondOpinions(reviews: List<MobileDodReview>, nowUnix: Long) {
    Text(
        stringResource(R.string.dod_opinion_heading), Modifier.semantics { heading() },
        style = MaterialTheme.typography.titleSmall,
    )
    reviews.forEach { review ->
        val line = listOfNotNull(
            stringResource(
                R.string.dod_opinion_row, dodVisibleText(review.author), stringResource(review.outcome.label()),
                stringResource(review.reading.label()), dodWhenText(review.createdUnix, nowUnix),
            ),
            if (review.conclusionIncluded) stringResource(R.string.dod_opinion_informed) else null,
            if (review.stale) stringResource(R.string.dod_case_mark_stale) else null,
        ).joinToString(" · ")
        val tone = when (review.outcome) {
            MobileDodReviewOutcome.AGREES -> DodTone.Good
            MobileDodReviewOutcome.DISAGREES -> DodTone.Attention
            MobileDodReviewOutcome.UNRESOLVED, MobileDodReviewOutcome.NOT_COMPARED -> DodTone.Neutral
        }
        DodMarkedText(line, if (review.stale) DodTone.Neutral else tone)
    }
}

/** One line with a small mark. The colour only repeats the words, so the mark stays silent. */
@Composable
private fun DodMarkedText(text: String, tone: DodTone) {
    val colors = MaterialTheme.colorScheme
    val (icon, container, content) = when (tone) {
        DodTone.Good -> Triple(Icons.Outlined.CheckCircle, colors.tertiaryContainer, colors.onTertiaryContainer)
        DodTone.Attention ->
            Triple(Icons.Outlined.Warning, colors.harwAttentionContainer, colors.harwOnAttentionContainer)
        else -> Triple(Icons.Outlined.Info, colors.surfaceContainerHighest, colors.onSurface)
    }
    Row(
        Modifier.fillMaxWidth().semantics(mergeDescendants = true) {},
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Surface(shape = CircleShape, color = container, contentColor = content) {
            Box(Modifier.size(20.dp), contentAlignment = Alignment.Center) {
                Icon(icon, contentDescription = null, modifier = Modifier.size(14.dp))
            }
        }
        Text(text, Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
    }
}

/** With withheld answers an empty list is unknown, so its value stays null. */
@Composable
private fun DodEvidenceRow(@StringRes label: Int, rows: List<MobileDodEvidence>, withheld: Boolean, nowUnix: Long) {
    val lines = rows.map { row ->
        listOfNotNull(
            stringResource(row.source.label()),
            if (row.observedUnix == null) stringResource(R.string.dod_case_time_unknown)
            else dodWhenText(row.observedUnix, nowUnix),
            if (row.incomplete) stringResource(R.string.dod_case_mark_incomplete) else null,
            if (row.stale) stringResource(R.string.dod_case_mark_stale) else null,
        ).joinToString(" · ")
    }
    val value = when {
        lines.isNotEmpty() -> lines.joinToString("\n")
        withheld -> null
        else -> stringResource(R.string.dod_case_evidence_none)
    }
    DodFactRow(
        stringResource(label), value,
        note = if (withheld) stringResource(R.string.dod_case_answers_withheld) else null,
    )
}

@Composable
private fun DodPastDecisions(label: String, prior: MobileDodPrior.Compared, nowUnix: Long) {
    val decisions = prior.decisions.map { row ->
        listOfNotNull(
            stringResource(row.answer.label()),
            dodWhenText(row.decidedUnix, nowUnix),
            if (row.pinned) stringResource(R.string.dod_case_pinned) else null,
        ).joinToString(" · ")
    }
    val more = if (prior.omitted > 0u) stringResource(R.string.dod_case_prior_more, prior.omitted.toString()) else null
    val lines = decisions + listOfNotNull(more)
    DodFactRow(
        label,
        if (lines.isEmpty()) stringResource(R.string.dod_case_prior_none) else lines.joinToString("\n"),
        note = stringResource(R.string.dod_case_context),
    )
    if (prior.preferences.isNotEmpty()) {
        DodFactRow(
            stringResource(R.string.dod_case_preferences),
            prior.preferences.map { stringResource(it.label()) }.joinToString(", "),
        )
    }
}

/** What the assistant has stored. Not released, unreadable and empty differ in every part, and nothing here is a verdict. */
@Composable
private fun DodStoredWork(work: MobileDodAssignedWork?, withheld: Boolean, nowUnix: Long) {
    Text(
        stringResource(R.string.uia_defense_work_stored), Modifier.semantics { heading() },
        style = MaterialTheme.typography.titleSmall,
    )
    if (work == null) {
        Text(stringResource(R.string.uia_defense_work_unknown))
        return
    }
    val notGranted = stringResource(R.string.dod_case_rec_not_granted)
    val unreadable = stringResource(R.string.dod_case_rec_unreadable)
    val none = stringResource(R.string.dod_case_rec_none)

    val assessed = stringResource(R.string.uia_defense_work_assessment)
    when (val state = work.assessment) {
        MobileDodAssessmentState.NotGranted -> DodFactRow(assessed, notGranted)
        MobileDodAssessmentState.Unreadable -> DodFactRow(assessed, unreadable)
        MobileDodAssessmentState.NoneStored -> DodFactRow(assessed, none)
        is MobileDodAssessmentState.Stored -> DodModelAssessment(assessed, state.assessment, withheld, nowUnix)
    }

    val linked = stringResource(R.string.uia_defense_work_links)
    when (val state = work.links) {
        MobileDodLinks.NotGranted -> DodFactRow(linked, notGranted)
        MobileDodLinks.Unreadable -> DodFactRow(linked, unreadable)
        MobileDodLinks.NoneObserved -> DodFactRow(linked, stringResource(R.string.uia_defense_work_links_none))
        is MobileDodLinks.Linked -> DodWorkRows(linked, state.rows.map { dodLinkText(it, nowUnix) }, state.omitted)
    }

    val checked = stringResource(R.string.uia_defense_work_checks)
    when (val state = work.checks) {
        MobileDodChecks.NotGranted -> DodFactRow(checked, notGranted)
        MobileDodChecks.Unreadable -> DodFactRow(checked, unreadable)
        MobileDodChecks.NoneStored -> DodFactRow(checked, none)
        is MobileDodChecks.Stored -> DodWorkRows(
            checked,
            state.rows.map { row ->
                listOfNotNull(
                    stringResource(row.state.label()),
                    stringResource(R.string.uia_defense_work_check_started, dodWhenText(row.startedUnix, nowUnix)),
                    stringResource(R.string.uia_defense_work_check_observed, dodObservedText(row.observedUnix, nowUnix)),
                    if (row.recordingProposed) stringResource(R.string.uia_defense_work_check_recording) else null,
                ).joinToString(" · ")
            },
            state.omitted,
        )
    }

    val preserved = stringResource(R.string.uia_defense_work_evidence)
    when (val state = work.evidence) {
        MobileDodPreserved.NotGranted -> DodFactRow(preserved, notGranted)
        MobileDodPreserved.Unreadable -> DodFactRow(preserved, unreadable)
        MobileDodPreserved.NoneStored -> DodFactRow(preserved, none)
        is MobileDodPreserved.Stored -> DodWorkRows(
            preserved,
            state.rows.map { row ->
                listOfNotNull(
                    dodObservedText(row.observedUnix, nowUnix),
                    if (row.incomplete) stringResource(R.string.dod_case_mark_incomplete) else null,
                ).joinToString(" · ")
            },
            state.omitted,
        )
    }

    val analyzed = stringResource(R.string.uia_defense_work_analysis)
    when (val state = work.analysis) {
        MobileDodAnalysis.NotGranted -> DodFactRow(analyzed, notGranted)
        MobileDodAnalysis.Unreadable -> DodFactRow(analyzed, unreadable)
        MobileDodAnalysis.NoneStored -> DodFactRow(analyzed, none)
        MobileDodAnalysis.Reserved ->
            DodFactRow(analyzed, stringResource(R.string.uia_defense_work_analysis_reserved))
        MobileDodAnalysis.Submitted ->
            DodFactRow(analyzed, stringResource(R.string.uia_defense_work_analysis_submitted))
        is MobileDodAnalysis.Finished -> DodFactRow(
            analyzed,
            stringResource(
                when (state.succeeded) {
                    true -> R.string.uia_defense_work_analysis_report
                    false -> R.string.uia_defense_work_analysis_failed
                    null -> R.string.uia_defense_work_analysis_unknown
                },
            ),
            note = state.reference?.let { row ->
                listOfNotNull(
                    dodObservedText(row.observedUnix, nowUnix),
                    if (row.incomplete) stringResource(R.string.dod_case_mark_incomplete) else null,
                ).joinToString(" · ")
            },
        )
    }

    val planned = stringResource(R.string.uia_defense_work_recovery)
    when (val state = work.recovery) {
        MobileDodRecovery.NotGranted -> DodFactRow(planned, notGranted)
        MobileDodRecovery.Unreadable -> DodFactRow(planned, unreadable)
        MobileDodRecovery.NoPlan -> DodFactRow(planned, stringResource(R.string.uia_defense_work_recovery_none))
        is MobileDodRecovery.Planned ->
            DodRecoveryPlan(planned, R.string.uia_defense_work_recovery_planned, state.plan)
        is MobileDodRecovery.Recovered ->
            DodRecoveryPlan(planned, R.string.uia_defense_work_recovery_recovered, state.plan)
        is MobileDodRecovery.Reopened ->
            DodRecoveryPlan(planned, R.string.uia_defense_work_recovery_reopened, state.plan)
    }
}

/** The unconfirmed answer of one model. */
@Composable
private fun DodModelAssessment(label: String, stored: MobileDodStoredAssessment, withheld: Boolean, nowUnix: Long) {
    DodFactRow(
        label, stringResource(stored.leaning.label()),
        note = listOfNotNull(
            stringResource(
                R.string.uia_defense_work_opinion, dodVisibleText(stored.model), dodWhenText(stored.createdUnix, nowUnix),
            ),
            if (stored.stale) stringResource(R.string.uia_defense_work_opinion_stale) else null,
        ).joinToString("\n"),
    )
    stored.hypotheses.forEach { row ->
        DodFactRow(
            stringResource(row.kind.label()),
            stringResource(
                R.string.uia_defense_work_hypothesis,
                dodSourcesText(row.supporting, withheld), dodSourcesText(row.contradicting, withheld),
            ),
        )
    }
    DodFactRow(
        stringResource(R.string.uia_defense_work_counterevidence), dodSourcesText(stored.counterevidence, withheld),
        note = if (withheld) stringResource(R.string.dod_case_answers_withheld) else null,
    )
    if (stored.uncertainty.isNotEmpty()) {
        DodFactRow(
            stringResource(R.string.dod_case_uncertain),
            stored.uncertainty.map { stringResource(it.label()) }.joinToString(", "),
        )
    }
    if (stored.questions.isNotEmpty()) {
        DodFactRow(
            stringResource(R.string.uia_defense_work_questions),
            stored.questions.map { stringResource(it.label()) }.joinToString("\n"),
        )
    }
}

/** With withheld answers an empty list is unknown. */
@Composable
private fun dodSourcesText(sources: List<MobileDodEvidenceSource>, withheld: Boolean): String = when {
    sources.isNotEmpty() -> sources.map { stringResource(it.label()) }.joinToString(", ")
    withheld -> dodValue(null)
    else -> stringResource(R.string.dod_case_evidence_none)
}

@Composable
private fun dodObservedText(unix: Long?, nowUnix: Long): String =
    if (unix == null) stringResource(R.string.dod_case_time_unknown) else dodWhenText(unix, nowUnix)

@Composable
private fun dodLinkText(link: MobileDodLink, nowUnix: Long): String = listOfNotNull(
    stringResource(link.kind.label(), dodVisibleText(link.reference)),
    stringResource(link.event.label()),
    dodWhenText(link.observedUnix, nowUnix),
    if (link.certain) null else stringResource(R.string.uia_defense_work_link_uncertain),
    if (link.incomplete) stringResource(R.string.uia_defense_work_link_incomplete) else null,
    if (link.current) null else stringResource(R.string.uia_defense_work_link_earlier),
).joinToString(" · ")

@Composable
private fun DodWorkRows(label: String, rows: List<String>, omitted: UInt) {
    val more = if (omitted > 0u) stringResource(R.string.dod_case_prior_more, omitted.toString()) else null
    DodFactRow(label, (rows + listOfNotNull(more)).joinToString("\n"))
}

/** Only the stored state of the plan. It approves no step. */
@Composable
private fun DodRecoveryPlan(label: String, @StringRes state: Int, plan: MobileDodRecoveryPlan) {
    DodFactRow(
        label,
        listOfNotNull(
            stringResource(state),
            stringResource(R.string.uia_defense_work_recovery_steps, plan.done.toString(), plan.steps.toString()),
            if (plan.blockers > 0u) {
                stringResource(R.string.uia_defense_work_recovery_blockers, plan.blockers.toString())
            } else null,
        ).joinToString(" · "),
        note = stringResource(R.string.uia_defense_work_recovery_note),
    )
}

private fun MobileDodLeaning.label(): Int = when (this) {
    MobileDodLeaning.LIKELY_HARMFUL -> R.string.uia_defense_work_leaning_harmful
    MobileDodLeaning.LIKELY_LEGITIMATE -> R.string.uia_defense_work_leaning_legitimate
    MobileDodLeaning.INCONCLUSIVE -> R.string.uia_defense_work_leaning_open
}

private fun MobileDodHypothesisKind.label(): Int = when (this) {
    MobileDodHypothesisKind.HARMFUL_ACTIVITY -> R.string.uia_defense_work_why_harmful
    MobileDodHypothesisKind.LEGITIMATE_ACTIVITY -> R.string.uia_defense_work_why_legitimate
    MobileDodHypothesisKind.INCOMPLETE_OBSERVATION -> R.string.uia_defense_work_why_incomplete
}

private fun MobileDodAssessmentQuestion.label(): Int = when (this) {
    MobileDodAssessmentQuestion.ACTIVITY_EXPECTED -> R.string.uia_defense_work_ask_expected
    MobileDodAssessmentQuestion.RECENT_CHANGE_APPROVED -> R.string.uia_defense_work_ask_change
    MobileDodAssessmentQuestion.TARGET_OWNER_KNOWN -> R.string.uia_defense_work_ask_target
    MobileDodAssessmentQuestion.SENSOR_COVERAGE_RESTORED -> R.string.uia_defense_work_ask_sensors
    MobileDodAssessmentQuestion.RECEIPT_RECONCILED -> R.string.uia_defense_work_ask_receipt
    MobileDodAssessmentQuestion.SIMILAR_FINDINGS_ELSEWHERE -> R.string.uia_defense_work_ask_similar
}

/** Each text takes the short alias. */
private fun MobileDodLinkKind.label(): Int = when (this) {
    MobileDodLinkKind.SESSION -> R.string.uia_defense_work_link_chat
    MobileDodLinkKind.TERMINAL -> R.string.uia_defense_work_link_terminal
    MobileDodLinkKind.WORK -> R.string.uia_defense_work_link_task
}

private fun MobileDodLinkEvent.label(): Int = when (this) {
    MobileDodLinkEvent.DEVICE_ADMITTED -> R.string.uia_defense_work_event_device_admitted
    MobileDodLinkEvent.DEVICE_REFUSED -> R.string.uia_defense_work_event_device_refused
    MobileDodLinkEvent.DEVICE_REVOKED, MobileDodLinkEvent.DEVICE_POLICY_INVALIDATED ->
        R.string.uia_defense_work_event_device_revoked
    MobileDodLinkEvent.TERMINAL_OPENED, MobileDodLinkEvent.TERMINAL_OPEN_REPLAYED ->
        R.string.uia_defense_work_event_terminal_opened
    MobileDodLinkEvent.TERMINAL_ATTACHED -> R.string.uia_defense_work_event_terminal_attached
    MobileDodLinkEvent.TERMINAL_DETACHED, MobileDodLinkEvent.TERMINAL_CHANNEL_ENDED ->
        R.string.uia_defense_work_event_terminal_detached
    MobileDodLinkEvent.TERMINAL_CLOSE_ACCEPTED -> R.string.uia_defense_work_event_terminal_closing
    MobileDodLinkEvent.TERMINAL_EXITED -> R.string.uia_defense_work_event_terminal_exited
    MobileDodLinkEvent.TERMINAL_REVOKED -> R.string.uia_defense_work_event_terminal_revoked
    MobileDodLinkEvent.TERMINAL_LOST -> R.string.uia_defense_work_event_terminal_lost
    MobileDodLinkEvent.TERMINAL_CONTROL_REFUSED -> R.string.uia_defense_work_event_terminal_refused
    MobileDodLinkEvent.COMMAND_ADMITTED -> R.string.uia_defense_work_event_command_admitted
    MobileDodLinkEvent.COMMAND_REFUSED, MobileDodLinkEvent.COMMAND_UNAVAILABLE ->
        R.string.uia_defense_work_event_command_refused
    MobileDodLinkEvent.COMMAND_RECEIPT_ONLY -> R.string.uia_defense_work_event_command_receipt
    MobileDodLinkEvent.TOOL_ADMITTED -> R.string.uia_defense_work_event_tool_admitted
    MobileDodLinkEvent.TOOL_REFUSED -> R.string.uia_defense_work_event_tool_refused
    MobileDodLinkEvent.TOOL_RESULT_WITHHELD -> R.string.uia_defense_work_event_tool_withheld
    MobileDodLinkEvent.SANDBOX_REFUSED -> R.string.uia_defense_work_event_sandbox_refused
}

private fun MobileDodCheckState.label(): Int = when (this) {
    MobileDodCheckState.RUNNING -> R.string.uia_defense_work_check_running
    MobileDodCheckState.COMPLETE -> R.string.uia_defense_work_check_complete
    MobileDodCheckState.PARTIAL -> R.string.uia_defense_work_check_partial
    MobileDodCheckState.NOT_ALLOWED -> R.string.uia_defense_work_check_not_allowed
    MobileDodCheckState.BUDGET_USED -> R.string.uia_defense_work_check_budget
    MobileDodCheckState.PERMISSION_BUSY -> R.string.uia_defense_work_check_busy
    MobileDodCheckState.WITHDRAWN -> R.string.uia_defense_work_check_withdrawn
    MobileDodCheckState.OUTCOME_UNKNOWN -> R.string.uia_defense_work_check_unknown
}

private fun MobileDodDefenseAction.label(): Int = when (this) {
    MobileDodDefenseAction.FREEZE -> R.string.dod_defense_freeze
    MobileDodDefenseAction.THAW -> R.string.dod_defense_thaw
    MobileDodDefenseAction.ISOLATE_NETWORK -> R.string.dod_defense_isolate
    MobileDodDefenseAction.LIFT_ISOLATION -> R.string.dod_defense_lift
    MobileDodDefenseAction.KILL_PROCESS_TREE -> R.string.dod_defense_kill
}

private fun MobileDodConsequence.label(): Int = when (this) {
    MobileDodConsequence.NO_TARGET_CHANGE -> R.string.dod_case_effect_none
    MobileDodConsequence.TRIAGE_ROUTING_ONLY -> R.string.dod_case_effect_routing
    MobileDodConsequence.PAUSES_PROCESSES -> R.string.dod_case_effect_pause
    MobileDodConsequence.RESUMES_PROCESSES -> R.string.dod_case_effect_resume
    MobileDodConsequence.BLOCKS_NETWORK -> R.string.dod_case_effect_block
    MobileDodConsequence.RESTORES_NETWORK -> R.string.dod_case_effect_restore
    MobileDodConsequence.ENDS_PROCESSES -> R.string.dod_case_effect_end
}

private fun MobileDodReversibility.label(): Int = when (this) {
    MobileDodReversibility.NOT_APPLICABLE -> R.string.dod_case_undo_na
    MobileDodReversibility.REVERSIBLE -> R.string.dod_case_undo_yes
    MobileDodReversibility.IRREVERSIBLE -> R.string.dod_case_undo_no
}

private fun MobileDodRequiredApproval.label(): Int = when (this) {
    MobileDodRequiredApproval.OWNER_REVIEW -> R.string.dod_case_approval_owner
    MobileDodRequiredApproval.OPERATOR_ANSWER -> R.string.dod_case_approval_answer
    MobileDodRequiredApproval.SIGNED_OPERATOR_ACTION -> R.string.dod_case_approval_signed
}

private fun MobileDodCandidateProgress.label(): Int = when (this) {
    MobileDodCandidateProgress.OPEN -> R.string.dod_case_progress_open
    MobileDodCandidateProgress.UNDERWAY -> R.string.dod_case_progress_underway
    MobileDodCandidateProgress.COMPLETED -> R.string.dod_case_progress_completed
    MobileDodCandidateProgress.VERIFIED -> R.string.dod_case_progress_verified
    MobileDodCandidateProgress.FAILED -> R.string.dod_case_progress_failed
    MobileDodCandidateProgress.UNCERTAIN -> R.string.dod_case_progress_uncertain
}

private fun MobileDodUncertainty.label(): Int = when (this) {
    MobileDodUncertainty.SOURCE_GAP -> R.string.dod_case_un_gap
    MobileDodUncertainty.SENSOR_UNBOUND -> R.string.dod_case_un_sensor
    MobileDodUncertainty.COVERAGE_INCOMPLETE -> R.string.dod_case_un_coverage
    MobileDodUncertainty.INDIRECT_BASIS -> R.string.dod_case_un_basis
    MobileDodUncertainty.TARGET_UNKNOWN -> R.string.dod_case_un_target
    MobileDodUncertainty.RECEIPT_UNRESOLVED -> R.string.dod_case_un_receipt
}

private fun MobileDodEvidenceSource.label(): Int = when (this) {
    MobileDodEvidenceSource.FINDING_RECORD -> R.string.dod_case_src_finding
    MobileDodEvidenceSource.SENSOR_COVERAGE -> R.string.dod_case_src_coverage
    MobileDodEvidenceSource.LIVE_CONTAINMENT -> R.string.dod_case_src_live
    MobileDodEvidenceSource.DEFENSE_RECEIPT -> R.string.dod_case_src_receipt
    MobileDodEvidenceSource.TRIAGE_VERDICT -> R.string.dod_case_src_verdict
    MobileDodEvidenceSource.OPERATOR_ANSWER -> R.string.dod_case_src_answer
    MobileDodEvidenceSource.PRESERVED_SNAPSHOT -> R.string.dod_case_src_snapshot
    MobileDodEvidenceSource.ISOLATED_ANALYSIS -> R.string.dod_case_src_analysis
}

// Worded as a past fact, unlike the answer buttons.
private fun MobileDodAnswer.label(): Int = when (this) {
    MobileDodAnswer.ALLOW_CURRENT -> R.string.dod_case_ans_allow
    MobileDodAnswer.TREAT_AS_LOW -> R.string.dod_case_ans_low
    MobileDodAnswer.TREAT_NORMALLY -> R.string.dod_case_ans_normal
}

private fun MobileDodPreference.label(): Int = when (this) {
    MobileDodPreference.EVIDENCE_FIRST -> R.string.dod_case_pref_evidence
    MobileDodPreference.SUMMARY_FIRST -> R.string.dod_case_pref_summary
    MobileDodPreference.EXPLAIN_IMPACT -> R.string.dod_case_pref_impact
    MobileDodPreference.EXPLAIN_UNCERTAINTY -> R.string.dod_case_pref_uncertainty
}

private fun MobileDodTargetClass.label(): Int = when (this) {
    MobileDodTargetClass.JOB_CGROUP -> R.string.dod_plan_class_job
    MobileDodTargetClass.SERVICE_GROUP -> R.string.dod_plan_class_service
    MobileDodTargetClass.SHARED_GROUP -> R.string.dod_plan_class_shared
    MobileDodTargetClass.UNSUPPORTED -> R.string.dod_plan_class_unsupported
}

private fun MobileDodProtectedTarget.label(): Int = when (this) {
    MobileDodProtectedTarget.DEFENSE_SERVICE -> R.string.dod_plan_protected_defense
    MobileDodProtectedTarget.SYSTEM_SERVICE -> R.string.dod_plan_protected_system
    MobileDodProtectedTarget.INIT -> R.string.dod_plan_protected_init
    MobileDodProtectedTarget.USER_MANAGER -> R.string.dod_plan_protected_manager
    MobileDodProtectedTarget.USER_SESSION -> R.string.dod_plan_protected_session
}

private fun MobileDodProtectionKind.label(): Int = when (this) {
    MobileDodProtectionKind.FREEZE_REQUESTED -> R.string.dod_plan_limit_request
    MobileDodProtectionKind.KERNEL_FROZEN -> R.string.dod_plan_limit_frozen
    MobileDodProtectionKind.WARDEN_MARKER -> R.string.dod_plan_limit_marker
    MobileDodProtectionKind.NETWORK_INGRESS -> R.string.dod_plan_limit_ingress
    MobileDodProtectionKind.NETWORK_EGRESS -> R.string.dod_plan_limit_egress
    MobileDodProtectionKind.FILESYSTEM -> R.string.dod_plan_limit_files
    MobileDodProtectionKind.IPC -> R.string.dod_plan_limit_ipc
    MobileDodProtectionKind.DEVICES -> R.string.dod_plan_limit_devices
    MobileDodProtectionKind.INHERITED_HANDLES -> R.string.dod_plan_limit_handles
    MobileDodProtectionKind.PRIOR_SIDE_EFFECTS -> R.string.dod_plan_limit_earlier
}

/** Only a step seen in the readback is done, and the text says what was seen. */
private fun MobileDodDefenseAction.doneLabel(): Int = when (this) {
    MobileDodDefenseAction.FREEZE -> R.string.dod_plan_done_freeze
    MobileDodDefenseAction.ISOLATE_NETWORK -> R.string.dod_plan_done_isolate
    MobileDodDefenseAction.THAW, MobileDodDefenseAction.LIFT_ISOLATION, MobileDodDefenseAction.KILL_PROCESS_TREE ->
        R.string.dod_plan_done_other
}

private fun MobileDodStepBlock.label(): Int = when (this) {
    MobileDodStepBlock.TARGET_UNKNOWN -> R.string.dod_plan_block_target
    MobileDodStepBlock.UNSUPPORTED_TARGET -> R.string.dod_plan_block_kind
    MobileDodStepBlock.SHARED_TARGET -> R.string.dod_plan_block_shared
    MobileDodStepBlock.PROTECTED_TARGET -> R.string.dod_plan_block_protected
    MobileDodStepBlock.EVIDENCE_INCOMPLETE -> R.string.dod_plan_block_evidence
    MobileDodStepBlock.CONTROL_UNKNOWN -> R.string.dod_plan_block_control
}

private fun MobileDodReviewOutcome.label(): Int = when (this) {
    MobileDodReviewOutcome.AGREES -> R.string.dod_opinion_agrees
    MobileDodReviewOutcome.DISAGREES -> R.string.dod_opinion_disagrees
    MobileDodReviewOutcome.UNRESOLVED -> R.string.dod_opinion_unresolved
    MobileDodReviewOutcome.NOT_COMPARED -> R.string.dod_opinion_not_compared
}

private fun MobileDodReviewReading.label(): Int = when (this) {
    MobileDodReviewReading.HARMFUL -> R.string.dod_opinion_harmful
    MobileDodReviewReading.NOT_HARMFUL -> R.string.dod_opinion_harmless
    MobileDodReviewReading.UNRESOLVED -> R.string.dod_opinion_unsure
}
