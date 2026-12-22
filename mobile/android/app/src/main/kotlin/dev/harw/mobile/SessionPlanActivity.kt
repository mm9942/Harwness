package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileSessionPlanUpdate

/** This is the attached session's observed activity, independent of personal plan reviews. */
internal fun currentSessionPlanUpdates(state: WorkspaceState, sessionId: String): List<MobileSessionPlanUpdate> {
    val generation = state.generation ?: return emptyList()
    if (!state.online || state.stopping) return emptyList()
    val window = state.windows[sessionId] ?: return emptyList()
    if (window.generation != generation || window.answerReloadPending || window.preserveAnswerWhileReloading) {
        return emptyList()
    }
    val snapshot = window.snapshot ?: return emptyList()
    val head = snapshot.head ?: return emptyList()
    if (!snapshot.online || snapshot.sessionId != sessionId) return emptyList()
    return snapshot.planUpdates.filter { update ->
        val cursor = update.cursor
        update.sessionId == sessionId && cursor.generation == head.generation &&
            (cursor.durable < head.durable || (cursor.durable == head.durable && cursor.live <= head.live))
    }
}

@Composable
internal fun SessionPlanActivity(updates: List<MobileSessionPlanUpdate>) {
    if (updates.isEmpty()) return
    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Text(stringResource(R.string.session_plan_updates), style = MaterialTheme.typography.titleSmall)
        Text(
            stringResource(R.string.session_plan_observations),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        updates.forEach { update ->
            val source = update.agent?.let { stringResource(R.string.session_plan_agent, it) }
                ?: stringResource(R.string.session_plan_root)
            Column {
                Text(source, style = MaterialTheme.typography.labelMedium)
                Text(
                    stringResource(R.string.session_plan_revision, update.planId, update.revision.toString()),
                    style = MaterialTheme.typography.bodyMedium,
                )
                Text(update.summary, style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}
