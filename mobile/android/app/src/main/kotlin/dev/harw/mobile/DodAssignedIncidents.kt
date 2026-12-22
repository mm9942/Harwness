package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAssignedIncident
import uniffi.harw_mobile_ffi.MobileDodAssignmentAdvice
import uniffi.harw_mobile_ffi.MobileDodAssignmentDetail
import uniffi.harw_mobile_ffi.MobileDodCandidate
import uniffi.harw_mobile_ffi.MobileDodCandidateOperation
import uniffi.harw_mobile_ffi.MobileDodCandidateProgress
import uniffi.harw_mobile_ffi.MobileDodCandidateState
import uniffi.harw_mobile_ffi.MobileDodConsequence
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodEvidence
import uniffi.harw_mobile_ffi.MobileDodEvidenceSource
import uniffi.harw_mobile_ffi.MobileDodPreference
import uniffi.harw_mobile_ffi.MobileDodPrior
import uniffi.harw_mobile_ffi.MobileDodRequiredApproval
import uniffi.harw_mobile_ffi.MobileDodReversibility
import uniffi.harw_mobile_ffi.MobileDodSnapshot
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
