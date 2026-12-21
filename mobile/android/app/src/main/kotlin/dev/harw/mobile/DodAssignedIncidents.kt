package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileDodAssignedIncident
import uniffi.harw_mobile_ffi.MobileDodAssignmentAdvice
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket

/** Matching uses the assigned producer record, coordinator and both grant
 * revisions. A display name, finding ID or a still-open ticket alone is
 * insufficient to follow an assignment into another authenticated read. */
internal fun MobileDodSnapshot.currentAssignment(
    row: MobileDodAssignedIncident, elapsed: Long,
): Boolean {
    val dispatch = inbox ?: return false
    return source == "system" && installed && health == "readable" && healthStale == false &&
        findingsState == "readable" && dispatch.sourceCurrent &&
        assignments?.singleOrNull { it == row } != null &&
        findings.singleOrNull { it.id == row.findingId && it.rule == row.rule &&
            it.instance == row.sentinel && it.sequence == row.sequence && it.recordDigest == row.recordDigest
        } != null &&
        dodSampleRemaining(maxOf(asOfUnix, dispatch.asOfUnix), minOf(asOfUnix, dispatch.asOfUnix),
            elapsed, plannedEnd = row.expiresUnix) > 0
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

private fun MobileDodAssignmentAdvice.label() = when (this) {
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
    var details by remember(row) { mutableStateOf(false) }
    DodCard {
        Text(stringResource(R.string.dod_assigned_title, row.assistantName), style = MaterialTheme.typography.titleMedium)
        Text(stringResource(R.string.dod_assigned_finding, row.findingId, row.rule))
        Text(stringResource(row.advice.label()))
        Text(stringResource(R.string.dod_assigned_until, dodTime(row.expiresUnix)), style = MaterialTheme.typography.bodySmall)
        if (onOpen != null && ticket != null && expires != null &&
            currentSample(asOf, sample, requestedAt, plannedEnd = expires)
        ) {
            OutlinedButton(onClick = { onOpen(row) }) { Text(stringResource(R.string.dod_assigned_open)) }
        }
        TextButton(onClick = { details = !details }) {
            Text(stringResource(if (details) R.string.dod_assigned_less else R.string.dod_assigned_more))
        }
        if (details) {
            Text(stringResource(R.string.dod_assigned_instance,
                row.assistantInstance, row.assignmentRevision.toString(), row.grantRevision.toString()))
            Text(stringResource(R.string.dod_assigned_source,
                row.source, row.coordinatorEpoch.toString(), row.sentinel, row.sequence.toString()))
            Text(stringResource(R.string.dod_status_producer_digest, row.recordDigest))
            Text(stringResource(R.string.dod_assigned_rights), style = MaterialTheme.typography.bodySmall)
        }
    }
}
