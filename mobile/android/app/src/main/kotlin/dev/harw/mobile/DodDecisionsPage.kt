package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTerminalRow
import uniffi.harw_mobile_ffi.MobileDodVerdict
import uniffi.harw_mobile_ffi.MobileDodVerdictCursor

/** What became of an answer. It proves neither an automatic check nor a protection action. */
@StringRes
internal fun dodDispositionEffect(disposition: MobileDodDisposition): Int = when (disposition) {
    MobileDodDisposition.SKIPPED_CURRENT_TRIAGE -> R.string.dod_decision_disposition_skipped
    MobileDodDisposition.TRIAGE_QUEUED -> R.string.dod_decision_disposition_queued
    MobileDodDisposition.TRIAGE_NOT_QUEUED -> R.string.dod_decision_disposition_not_queued
}

@StringRes
internal fun dodProtectionAction(action: MobileDodDefenseAction): Int = when (action) {
    MobileDodDefenseAction.FREEZE -> R.string.dod_decision_action_freeze
    MobileDodDefenseAction.THAW -> R.string.dod_decision_action_thaw
    MobileDodDefenseAction.ISOLATE_NETWORK -> R.string.dod_decision_action_isolate
    MobileDodDefenseAction.LIFT_ISOLATION -> R.string.dod_decision_action_lift
    MobileDodDefenseAction.KILL_PROCESS_TREE -> R.string.dod_decision_action_end
}

/** An unknown result, a failure, no effect and an unobserved execution stay different things. */
@StringRes
internal fun dodProtectionOutcome(outcome: MobileDodDefenseOutcome): Int = when (outcome) {
    MobileDodDefenseOutcome.DENIED -> R.string.dod_decision_outcome_denied
    MobileDodDefenseOutcome.OBSERVED_FROZEN -> R.string.dod_decision_outcome_frozen
    MobileDodDefenseOutcome.OBSERVED_THAWED -> R.string.dod_decision_outcome_thawed
    MobileDodDefenseOutcome.RECORDED_EXECUTION -> R.string.dod_decision_outcome_unobserved
    MobileDodDefenseOutcome.RECORDED_FAILURE -> R.string.dod_decision_outcome_failure
    MobileDodDefenseOutcome.NO_EFFECT -> R.string.dod_decision_outcome_no_effect
    MobileDodDefenseOutcome.UNRESOLVED -> R.string.dod_decision_outcome_unresolved
    MobileDodDefenseOutcome.RETIRED_UNRESOLVED -> R.string.dod_decision_outcome_retired
    MobileDodDefenseOutcome.OBSERVED_ISOLATED -> R.string.dod_decision_outcome_isolated
    MobileDodDefenseOutcome.OBSERVED_ISOLATION_LIFTED -> R.string.dod_decision_outcome_lifted
    MobileDodDefenseOutcome.OBSERVED_PROCESSES_GONE -> R.string.dod_decision_outcome_ended
}

/** Null for a value this app does not know: the caller shows the raw value. */
@StringRes
internal fun dodVerdictText(classification: String): Int? = when (classification) {
    "benign" -> R.string.dod_decision_rating_benign
    "suspicious" -> R.string.dod_decision_rating_suspicious
    "confirmed" -> R.string.dod_decision_rating_confirmed
    "unknown" -> R.string.dod_decision_rating_unknown
    else -> null
}

/** Null for a value this app does not know: the caller shows the raw value. */
@StringRes
internal fun dodVerdictResponse(value: String): Int? = when (value) {
    "monitor" -> R.string.dod_decision_step_monitor
    "escalate" -> R.string.dod_decision_step_escalate
    "contain" -> R.string.dod_decision_step_contain
    else -> null
}

/** What a history row says. A "notice" also records the start and the end of an automatic check, so
 * only one without a detail or with a rule is a plain report. Null for an unknown kind. */
@StringRes
internal fun dodEventText(kind: String, detail: String?): Int? = when {
    kind != "notice" -> dodOutcomeText(kind)
    detail == null || dodRuleTitle(detail) != null -> dodOutcomeText(kind)
    detail == "triage-running" -> R.string.dod_decision_event_started
    detail == "triage-verdict" || detail == "triage-verdict-recovered" -> R.string.dod_look_outcome_verdict
    detail == "triage-failed" || detail == "triage-unbound" || detail == "triage-invalid" ||
        detail == "triage-egress-unavailable" -> R.string.dod_look_outcome_failed
    detail == "legacy-attempt-unresolved" -> R.string.dod_decision_event_interrupted
    detail.startsWith("normal-treatment-after-") -> R.string.dod_decision_event_normal
    else -> R.string.dod_decision_event_recorded
}

internal fun LazyListScope.dodDecisionsPage(
    page: DodPageContext, verdictBefore: MobileDodVerdictCursor?, onVerdictPage: (MobileDodVerdictCursor?) -> Unit,
    focused: MobileDodDefenseAuditRow?, dispatch: MobileDodDispatchEvent?, onPage: (MobileDodJournalCursor?) -> Unit,
) {
    val snapshot = page.snapshot
    val inbox = snapshot.inbox
    val now = page.nowUnix
    val history = page.audit.history
    val active = history?.rows?.singleOrNull { it == focused }
    if (active != null) item { DodProtectionCard(active, now) }
    val event = inbox?.journal?.rows?.singleOrNull { it == dispatch }
    if (event != null) item(key = "dispatch:" + event.sequence) { DodEventCard(event, now) }

    item { DodNotedSection(R.string.dod_decision_answers_section, R.string.dod_decision_answers_note) }
    if (inbox == null || inbox.recentAnswers.isEmpty()) {
        val text = if (inbox == null) R.string.dod_decision_answers_missing else R.string.dod_decision_answers_none
        item { DodCard { Text(stringResource(text)) } }
    } else items(inbox.recentAnswers) { DodAnswerCard(it, now) }

    item { DodSectionTitle(stringResource(R.string.dod_decision_actions_section)) }
    item { DodProtectionSummary(page.audit.state, history, now) }
    items(history?.rows.orEmpty().filter { it != active }) { row -> DodProtectionCard(row, now) }

    suggestions(snapshot, now, verdictBefore, onVerdictPage)
    events(inbox, event, now, onPage)
    inbox?.takeIf { it.terminalCommitted != null || it.terminal.isNotEmpty() }?.let { closedChecks(it) }

    item { DodCard { DodTechnicalDetails("warden") {
        val small = MaterialTheme.typography.bodySmall
        Text(stringResource(R.string.dod_status_warden, dodVisibleText(dodStatus(snapshot.warden))), style = small)
        Text(stringResource(R.string.dod_status_annotation), style = small)
    } } }
}

/** The server lists only answers given with the access of this phone, so nobody else is named. */
@Composable
internal fun DodAnswerCard(receipt: MobileDodAnswerReceipt, nowUnix: Long) {
    DodCard {
        DodHeading(stringResource(dodAnswerLabel(receipt.request.answer)))
        DodFactRow(stringResource(R.string.dod_decision_by), stringResource(R.string.dod_decision_by_this_phone))
        DodFactRow(stringResource(R.string.dod_decision_when), dodWhenText(receipt.acceptedUnix, nowUnix))
        DodFactRow(stringResource(R.string.dod_decision_effect), stringResource(dodDispositionEffect(receipt.disposition)))
        DodTechnicalDetails("answer:" + receipt.request.requestId) {
            val small = MaterialTheme.typography.bodySmall
            Text(stringResource(R.string.dod_status_request, receipt.request.requestId), style = small)
            Text(stringResource(R.string.dod_status_finding, receipt.request.ticket.findingId), style = small)
            Text(stringResource(R.string.dod_status_record, receipt.request.ticket.recordDigest), style = small)
            Text(dodTime(receipt.acceptedUnix), style = small)
        }
    }
}

@Composable
private fun DodProtectionSummary(state: MobileDodDefenseAuditState, history: MobileDodDefenseAudit?, nowUnix: Long) {
    when (state) {
        MobileDodDefenseAuditState.MISSING -> DodCard { Text(stringResource(R.string.dod_decision_actions_missing)) }
        MobileDodDefenseAuditState.INVALID -> DodCard { Text(stringResource(R.string.dod_decision_actions_invalid)) }
        MobileDodDefenseAuditState.STALE ->
            DodStatusLine(stringResource(R.string.dod_decision_actions_stale), DodTone.Attention)
        MobileDodDefenseAuditState.VERIFIED -> DodCard {
            history?.let { record ->
                DodFactRow(stringResource(R.string.dod_decision_actions_written), dodWhenText(record.writtenUnix, nowUnix))
                if (record.truncated) Text(stringResource(R.string.dod_decision_actions_truncated))
                if (record.rows.isEmpty()) Text(stringResource(R.string.dod_decision_actions_empty))
            }
            Text(stringResource(R.string.dod_decision_actions_state), style = MaterialTheme.typography.bodySmall)
        }
    }
}

@Composable
private fun DodProtectionCard(row: MobileDodDefenseAuditRow, nowUnix: Long) {
    DodCard {
        DodHeading(stringResource(dodProtectionAction(row.action)))
        DodFactRow(stringResource(R.string.dod_decision_result), stringResource(dodProtectionOutcome(row.outcome)))
        DodFactRow(stringResource(R.string.dod_decision_when), dodWhenText(row.issuedUnix, nowUnix))
        Text(stringResource(R.string.dod_decision_actions_nobody), style = MaterialTheme.typography.bodySmall)
        DodTechnicalDetails("audit:" + row.recordDigest + ":" + row.action) {
            val small = MaterialTheme.typography.bodySmall
            Text(stringResource(R.string.dod_defense_record, row.recordDigest), style = small)
            Text(dodTime(row.issuedUnix), style = small)
        }
    }
}

private fun LazyListScope.suggestions(
    snapshot: MobileDodSnapshot, now: Long, before: MobileDodVerdictCursor?, onPage: (MobileDodVerdictCursor?) -> Unit,
) {
    item { DodSectionTitle(stringResource(R.string.dod_decision_suggestions_section)) }
    val page = snapshot.verdicts
    if (page == null) {
        item { DodCard { Text(stringResource(R.string.dod_decision_suggestions_missing)) } }
        return
    }
    if (page.state != "readable") {
        item { DodCard { Text(stringResource(R.string.dod_decision_suggestions_invalid)) } }
        return
    }
    item { DodCard {
        Text(stringResource(R.string.dod_decision_suggestions_count, page.rows.size, dodValue(page.retainedTotal)))
        if (page.cursorLost) Text(stringResource(R.string.dod_decision_suggestions_changed))
        if (before != null) TextButton(onClick = { onPage(null) }) {
            Text(stringResource(R.string.dod_decision_suggestions_newest))
        }
        page.nextBefore?.let { next ->
            TextButton(onClick = { onPage(next) }) { Text(stringResource(R.string.dod_decision_suggestions_older)) }
        }
    } }
    if (page.rows.isEmpty() && !page.cursorLost) {
        item { DodCard { Text(stringResource(R.string.dod_decision_suggestions_none)) } }
    }
    items(page.rows.asReversed(), key = { it.sequence.toString() }) { DodSuggestionCard(it, now) }
}

/** The text of the model is not trusted. It is shown as it is and starts nothing. */
@Composable
private fun DodSuggestionCard(verdict: MobileDodVerdict, nowUnix: Long) {
    var expanded by remember(verdict.verdictDigest) { mutableStateOf(false) }
    DodCard {
        DodHeading(
            dodVerdictText(verdict.classification)?.let { stringResource(it) } ?: dodVisibleText(verdict.classification),
        )
        Text(stringResource(R.string.dod_decision_suggestion_only))
        DodFactRow(stringResource(R.string.dod_question_severity), dodVisibleText(dodStatus(verdict.severity)))
        val step = verdict.suggestedResponse
        DodFactRow(
            stringResource(R.string.dod_decision_step),
            if (step == null) stringResource(R.string.dod_decision_step_none)
            else dodVerdictResponse(step)?.let { stringResource(it) } ?: dodVisibleText(step),
        )
        DodFactRow(
            stringResource(R.string.dod_decision_model),
            verdict.model?.let(::dodVisibleText) ?: stringResource(R.string.dod_status_model_unknown),
        )
        DodFactRow(stringResource(R.string.dod_decision_when), dodWhenText(verdict.createdUnix, nowUnix))
        TextButton(onClick = { expanded = !expanded }) {
            val label = if (expanded) R.string.dod_status_hide_rationale else R.string.dod_status_show_rationale
            DodFindingAction(label, verdict.findingId)
        }
        if (expanded) Text(verdict.rationale.lines().joinToString("\n") { dodVisibleText(it) })
        DodTechnicalDetails("verdict:" + verdict.verdictDigest) {
            val small = MaterialTheme.typography.bodySmall
            Text(stringResource(R.string.dod_status_model_verdict, verdict.sequence.toString()), style = small)
            Text(stringResource(R.string.dod_status_finding, verdict.findingId), style = small)
            Text(stringResource(R.string.dod_status_record, verdict.recordDigest), style = small)
            Text(stringResource(R.string.dod_status_verdict_digest, verdict.verdictDigest), style = small)
            Text(dodTime(verdict.createdUnix), style = small)
        }
    }
}

private fun LazyListScope.events(
    inbox: MobileDodInbox?, shown: MobileDodDispatchEvent?, now: Long, onPage: (MobileDodJournalCursor?) -> Unit,
) {
    item { DodSectionTitle(stringResource(R.string.dod_decision_events_section)) }
    val journal = inbox?.journal
    if (inbox == null || journal == null) {
        item { DodCard { Text(stringResource(R.string.dod_decision_events_missing)) } }
        return
    }
    item { DodCard {
        if (journal.rows.isEmpty()) Text(stringResource(R.string.dod_decision_events_none))
        DodJournalPaging(inbox, onPage)
    } }
    items(journal.rows.asReversed().filterNot { it == shown }, key = { "dispatch:" + it.sequence }) { DodEventCard(it, now) }
}

@Composable
private fun DodEventCard(row: MobileDodDispatchEvent, nowUnix: Long) {
    DodCard {
        DodHeading(dodEventText(row.kind, row.detail)?.let { stringResource(it) } ?: dodVisibleText(row.kind))
        val more = if (row.kind == "source-gap") dodReasonText(row.detail) else dodRuleTitle(row.detail)
        more?.let { Text(stringResource(it)) }
        row.severity?.let { DodFactRow(stringResource(R.string.dod_question_severity), dodVisibleText(dodStatus(it))) }
        DodFactRow(stringResource(R.string.dod_decision_when), dodWhenText(row.atUnix, nowUnix))
        DodTechnicalDetails("event:" + row.sequence) {
            val small = MaterialTheme.typography.bodySmall
            val raw = listOfNotNull(row.sequence.toString(), row.kind, row.detail)
            Text(raw.joinToString(" · ") { dodVisibleText(it) }, style = small)
            row.findingId?.let { Text(stringResource(R.string.dod_status_finding, it), style = small) }
            row.jobId?.let { Text(stringResource(R.string.dod_status_job, it.toString()), style = small) }
            row.relatedJobId?.let { Text(stringResource(R.string.dod_status_merged_into, it.toString()), style = small) }
            row.incidentId?.let { Text(stringResource(R.string.dod_status_incident, it.toString()), style = small) }
            Text(dodTime(row.atUnix), style = small)
        }
    }
}

private fun LazyListScope.closedChecks(source: MobileDodInbox) {
    item { DodSectionTitle(stringResource(R.string.dod_decision_closed_section)) }
    items(source.terminal.asReversed(), key = { "terminal:${it.position.instance}:${it.position.sequence}" }) {
        DodTerminalCard(it)
    }
    source.terminalCommitted?.let { position ->
        item { DodCard { DodTechnicalDetails("terminal-committed") {
            Text(
                stringResource(R.string.dod_status_committed, position.sequence.toString()),
                style = MaterialTheme.typography.bodySmall,
            )
        } } }
    }
}

@Composable
private fun DodTerminalCard(row: MobileDodTerminalRow) {
    DodCard {
        // Unlike a history row, "notice" is a final state here.
        DodHeading(dodOutcomeText(row.state)?.let { stringResource(it) } ?: dodVisibleText(row.state))
        if (row.representative != null) Text(stringResource(R.string.dod_decision_closed_similar))
        DodTechnicalDetails("terminal:" + row.position.instance + ":" + row.position.sequence) {
            val small = MaterialTheme.typography.bodySmall
            Text(row.position.instance + " · " + row.position.sequence, style = small)
            Text(stringResource(R.string.dod_status_finding, row.findingId), style = small)
            row.recordDigest?.let { Text(stringResource(R.string.dod_status_record, it), style = small) }
            row.representative?.let { Text(stringResource(R.string.dod_status_representative_finding, it), style = small) }
            row.verdictSequence?.let {
                val label = if (row.representative != null) {
                    R.string.dod_status_representative_verdict
                } else R.string.dod_status_model_verdict
                Text(stringResource(label, it.toString()), style = small)
            }
            row.verdictDigest?.let { Text(stringResource(R.string.dod_status_verdict_digest, it), style = small) }
        }
    }
}
