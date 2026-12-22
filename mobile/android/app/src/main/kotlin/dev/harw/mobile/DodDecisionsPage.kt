package dev.harw.mobile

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
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTerminalRow
import uniffi.harw_mobile_ffi.MobileDodVerdictCursor

internal fun LazyListScope.dodDecisionsPage(
    page: DodPageContext, verdictBefore: MobileDodVerdictCursor?, onVerdictPage: (MobileDodVerdictCursor?) -> Unit,
    focused: MobileDodDefenseAuditRow?, dispatch: MobileDodDispatchEvent?, onPage: (MobileDodJournalCursor?) -> Unit,
) {
    val snapshot = page.snapshot
    val audit = page.audit
    val active = audit.history?.rows?.singleOrNull { it == focused }
    if (active != null) item { DodDefenseAuditRow(active) }
    val event = snapshot.inbox?.journal?.rows?.singleOrNull { it == dispatch }
    if (event != null) item(key = "dispatch:" + event.sequence) { DodDispatchCard(event) }
    item { DodCard {
        Text(stringResource(R.string.dod_status_warden, dodStatus(snapshot.warden)))
        Text(stringResource(R.string.dod_status_annotation))
    } }
    val inbox = snapshot.inbox
    inbox?.recentAnswers?.takeIf { it.isNotEmpty() }?.let { receipts ->
        item { DodCard { DodHeading(stringResource(R.string.dod_status_recent_answers)) } }
        items(receipts) { DodReceiptCard(it) }
    }
    inbox?.journal?.let { journal ->
        item { DodCard {
            DodHeading(stringResource(R.string.dod_status_dispatch_history))
            DodJournalPaging(inbox, onPage)
        } }
        items(journal.rows.asReversed().filterNot { it == event }, key = { "dispatch:" + it.sequence }) { DodDispatchCard(it) }
    }
    inbox?.takeIf { it.terminalCommitted != null || it.terminal.isNotEmpty() }?.let { source ->
        item { DodCard {
            DodHeading(stringResource(R.string.dod_status_triage_outcomes))
            source.terminalCommitted?.let { Text(stringResource(R.string.dod_status_committed, it.sequence.toString())) }
        } }
        items(source.terminal.asReversed(), key = { "terminal:${it.position.instance}:${it.position.sequence}" }) {
            DodTerminalCard(it)
        }
    }
    item { DodDefenseAuditSummary(audit.state, audit.history) }
    items(audit.history?.rows.orEmpty().filter { it != active }) { row -> DodDefenseAuditRow(row) }
    verdicts(snapshot, verdictBefore, onVerdictPage)
}

@Composable
private fun DodTerminalCard(row: MobileDodTerminalRow) {
    DodCard {
        DodHeading(dodStatus(row.state))
        Text(stringResource(R.string.dod_status_finding, row.findingId))
        row.recordDigest?.let { Text(stringResource(R.string.dod_status_record, it)) }
        row.representative?.let { Text(stringResource(R.string.dod_status_representative_finding, it)) }
        row.verdictSequence?.let {
            val label = if (row.representative != null) {
                R.string.dod_status_representative_verdict
            } else R.string.dod_status_model_verdict
            Text(stringResource(label, it.toString()))
        }
        row.verdictDigest?.let { Text(stringResource(R.string.dod_status_verdict_digest, it), style = MaterialTheme.typography.bodySmall) }
    }
}

private fun LazyListScope.verdicts(
    snapshot: MobileDodSnapshot, before: MobileDodVerdictCursor?, onPage: (MobileDodVerdictCursor?) -> Unit,
) {
    val page = snapshot.verdicts
    if (page == null) {
        item { DodCard { Text(stringResource(R.string.dod_status_verdict_history_missing)) } }
        return
    }
    if (page.state != "readable") {
        item { DodCard { Text(stringResource(R.string.dod_status_verdict_chain_missing)) } }
        return
    }
    item { DodCard {
        Text(stringResource(R.string.dod_status_verdict_count, page.rows.size, dodValue(page.retainedTotal)))
        if (page.cursorLost) Text(stringResource(R.string.dod_status_verdict_restart))
        if (before != null) TextButton(onClick = { onPage(null) }) { Text(stringResource(R.string.dod_status_recent_verdicts)) }
        page.nextBefore?.let { next ->
            TextButton(onClick = { onPage(next) }) { Text(stringResource(R.string.dod_status_older_verdicts)) }
        }
    } }
    if (page.rows.isEmpty() && !page.cursorLost) item { DodCard { Text(stringResource(R.string.dod_status_no_verdicts)) } }
    items(page.rows.asReversed(), key = { it.sequence.toString() }) { verdict ->
        var expanded by remember(verdict.verdictDigest) { mutableStateOf(false) }
        DodCard {
            DodHeading(stringResource(R.string.dod_status_classification, dodStatus(verdict.classification)))
            Text(stringResource(R.string.dod_status_model_severity, dodStatus(verdict.severity)))
            Text(stringResource(R.string.dod_status_finding, verdict.findingId))
            verdict.suggestedResponse?.let { Text(stringResource(R.string.dod_status_suggestion, dodStatus(it))) }
            Text(dodTime(verdict.createdUnix))
            TextButton(onClick = { expanded = !expanded }) {
                val label = if (expanded) R.string.dod_status_hide_rationale else R.string.dod_status_show_rationale
                DodFindingAction(label, verdict.findingId)
            }
            if (expanded) {
                Text(verdict.model ?: stringResource(R.string.dod_status_model_unknown))
                Text(verdict.rationale)
                Text(stringResource(R.string.dod_status_record, verdict.recordDigest), style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

@Composable
private fun DodDispatchCard(row: MobileDodDispatchEvent) {
    DodCard {
        DodHeading(dodStatus(row.kind))
        row.detail?.let { Text(it) }
        row.severity?.let { Text(stringResource(R.string.dod_status_severity, dodStatus(it))) }
        row.findingId?.let { Text(stringResource(R.string.dod_status_finding, it)) }
        row.jobId?.let { Text(stringResource(R.string.dod_status_job, it.toString())) }
        row.relatedJobId?.let { Text(stringResource(R.string.dod_status_merged_into, it.toString())) }
        row.incidentId?.let { Text(stringResource(R.string.dod_status_incident, it.toString())) }
        Text(dodTime(row.atUnix), style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun DodDefenseAuditSummary(state: MobileDodDefenseAuditState, verified: MobileDodDefenseAudit?) {
    DodCard {
        DodHeading(stringResource(R.string.dod_defense_audit))
        val label = when (state) {
            MobileDodDefenseAuditState.MISSING -> R.string.dod_defense_missing
            MobileDodDefenseAuditState.INVALID -> R.string.dod_defense_invalid
            MobileDodDefenseAuditState.STALE -> R.string.dod_defense_stale
            MobileDodDefenseAuditState.VERIFIED -> R.string.dod_defense_verified
        }
        Text(stringResource(label))
        verified?.let { audit ->
            Text(stringResource(R.string.dod_defense_written, dodTime(audit.writtenUnix)))
            if (audit.truncated) Text(stringResource(R.string.dod_defense_truncated))
            if (audit.rows.isEmpty()) Text(stringResource(R.string.dod_defense_empty))
        }
    }
}
