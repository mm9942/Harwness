package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.TextButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileJob

internal fun jobRows(jobs: List<MobileJob>): List<MobileJob> =
    jobs.sortedWith(compareByDescending<MobileJob> { it.updatedMs }.thenBy { it.workId })

/** Unknown and nonterminal states remain visible; clearing is presentation-only. */
internal fun jobInClearableHistory(state: String): Boolean =
    state in setOf("succeeded", "failed", "stopped", "cancelled", "timed_out")

/** Nur Jobs, die noch nicht beendet sind (`state_code` des Hosts), lassen sich abbrechen. */
internal fun jobCancellable(job: MobileJob): Boolean =
    job.state == "queued" || job.state == "running" || job.state == "suspended"

@Composable
internal fun jobStateText(state: String): String =
    jobStateLabelResource(state)?.let { stringResource(it) } ?: state

@Composable
internal fun JobsScreen(
    state: WorkspaceState,
    sessionId: String,
    onBack: () -> Unit,
    connection: HarwConnection? = null,
) {
    val snapshot = state.windows[sessionId]?.snapshot
    val support = state.manage.support
    val canCancel = connection != null && state.online && snapshot?.online == true &&
        support?.manage == true && support.steer
    androidx.compose.runtime.LaunchedEffect(sessionId, state.online) { connection?.refreshManageSupport() }
    var confirming by remember(sessionId) { mutableStateOf<MobileJob?>(null) }
    var pending by remember(sessionId) { mutableStateOf<Set<String>>(emptySet()) }
    var failure by remember(sessionId) { mutableStateOf<String?>(null) }
    var historyExpanded by remember(state.profile, state.deviceNodeId, state.sessionResetEpoch, sessionId) { mutableStateOf(false) }
    // Include the observation in the identity so a later job revision is never accidentally hidden.
    var hiddenHistory by remember(state.profile, state.deviceNodeId, state.sessionResetEpoch, sessionId) {
        mutableStateOf<Set<Pair<String, ULong>>>(emptySet())
    }
    confirming?.let { job ->
        AlertDialog(
            onDismissRequest = { confirming = null },
            title = { Text(stringResource(R.string.session_work_job_cancel_title)) },
            text = { Text(stringResource(R.string.session_work_job_cancel_text, job.kind)) },
            dismissButton = {
                TextButton(onClick = { confirming = null }) { Text(stringResource(R.string.session_work_job_cancel_dismiss)) }
            },
            confirmButton = {
                TextButton(onClick = {
                    confirming = null
                    pending = pending + job.workId
                    failure = null
                    connection?.cancelJob(sessionId, job.workId) { error ->
                        pending = pending - job.workId
                        failure = error
                    }
                }) { Text(stringResource(R.string.session_work_job_cancel)) }
            },
        )
    }
    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.session_work_jobs_title), onBack = onBack) {}
        failure?.let {
            StatusMessage(
                stringResource(R.string.session_work_job_cancel_failed, it),
                Modifier.padding(horizontal = pageInset, vertical = 4.dp),
                error = true,
            )
        }
        if (snapshot == null) {
            StatusMessage(stringResource(R.string.session_work_disconnected), Modifier.padding(horizontal = pageInset, vertical = 12.dp))
        } else if (snapshot.jobs.isEmpty()) {
            StatusMessage(stringResource(R.string.session_work_jobs_empty), Modifier.padding(horizontal = pageInset, vertical = 12.dp))
        } else {
            val rows = remember(snapshot.jobs) { jobRows(snapshot.jobs) }
            val active = rows.filterNot { jobInClearableHistory(it.state) }
            val terminal = rows.filter { jobInClearableHistory(it.state) }
            val hidden = terminal.filter { (it.workId to it.updatedMs) in hiddenHistory }
            val history = terminal.filterNot { (it.workId to it.updatedMs) in hiddenHistory }
            val visible = if (historyExpanded) active + history else active
            val now = System.currentTimeMillis()
            LazyColumn(
                contentPadding = pageListPadding(),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (active.isEmpty()) item(key = "active-empty") {
                    Text(stringResource(R.string.mission_no_active_jobs), style = MaterialTheme.typography.bodySmall)
                }
                if (terminal.isNotEmpty()) item(key = "history-controls") {
                    Column {
                        TextButton(onClick = { historyExpanded = !historyExpanded }) {
                            Text((if (historyExpanded) "▾ " else "▸ ") + stringResource(R.string.mission_history_count, history.size))
                        }
                        if (historyExpanded && history.isNotEmpty()) TextButton(onClick = {
                            // Local view only. The host job record and audit trail are never mutated.
                            hiddenHistory = hiddenHistory + history.map { it.workId to it.updatedMs }
                        }) { Text(stringResource(R.string.mission_hide_completed)) }
                        if (hidden.isNotEmpty()) TextButton(onClick = { hiddenHistory = emptySet() }) {
                            Text(stringResource(R.string.mission_restore_hidden, hidden.size))
                        }
                    }
                }
                items(visible, key = { it.workId }) { job ->
                    Surface(
                        Modifier.fillMaxWidth(),
                        shape = RoundedCornerShape(12.dp),
                        color = MaterialTheme.colorScheme.surfaceContainer,
                    ) {
                        Column(Modifier.padding(cardInset), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                            Text(job.kind, style = MaterialTheme.typography.titleSmall)
                            Text(jobStateText(job.state), style = MaterialTheme.typography.bodyMedium)
                            job.summary?.let {
                                Text(it, style = MaterialTheme.typography.bodySmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
                            }
                            Text(
                                listOfNotNull(
                                    job.updatedMs.toLong().takeIf { it > 0 }?.let {
                                        java.text.DateFormat.getDateTimeInstance(java.text.DateFormat.MEDIUM, java.text.DateFormat.MEDIUM)
                                            .format(java.util.Date(it))
                                    },
                                    stringResource(R.string.session_work_updated_ago, formatElapsed(job.updatedMs.toLong(), now)),
                                ).joinToString(" · "),
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                            if (canCancel && jobCancellable(job)) {
                                TextButton(onClick = { confirming = job }, enabled = job.workId !in pending) {
                                    Text(
                                        stringResource(
                                            if (job.workId in pending) R.string.session_work_job_cancelling
                                            else R.string.session_work_job_cancel,
                                        ),
                                        color = MaterialTheme.colorScheme.error,
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}
