package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobileSessionBoard
import uniffi.harw_mobile_ffi.SessionCursor

/** Local selection guard. Only the server chooses the authorized stores. */
internal data class SessionBoardTarget(
    val session: String,
    val link: String,
    val generation: Long,
    val visit: String,
    val head: SessionCursor,
    private val source: SessionHomeScope,
    private val reset: Long,
    private val project: String?,
    private val observedProject: String?,
) {
    override fun toString() = "SessionBoardTarget"

    fun current(state: WorkspaceState): Boolean = this == capture(state, session, project)

    companion object {
        fun capture(state: WorkspaceState, session: String, project: String?): SessionBoardTarget? {
            val generation = state.generation ?: return null
            val window = state.windows[session] ?: return null
            val snapshot = window.snapshot ?: return null
            if (!state.online || window.generation != generation || !snapshot.online ||
                snapshot.sessionId != session || window.answerReloadPending || window.preserveAnswerWhileReloading
            ) return null
            val rows = state.projectView?.rows.orEmpty().filter { it.sessionId == session }
            if (rows.size > 1 || (rows.isNotEmpty() && project != null &&
                    rows.single().projectKey.orEmpty() != project)
            ) return null
            return SessionBoardTarget(
                session, state.overviewLink ?: return null, generation, snapshot.approvalVisit ?: return null,
                snapshot.head?.copy() ?: return null, sessionHomeScope(state) ?: return null,
                state.sessionResetEpoch, project, rows.singleOrNull()?.projectKey,
            )
        }
    }
}

/** Cap the wall-clock expiry with elapsed time measured from the user's request. */
internal fun sessionBoardLifetime(checked: Long, expires: Long, now: Long, elapsed: Long): Long {
    if (checked <= 0L || now < checked || expires <= now || elapsed !in 0L until 60_000L ||
        expires - checked > 60_000L
    ) return 0L
    return minOf(expires - now, 60_000L - elapsed)
}

@Composable
internal fun SessionBoardAction(
    connection: HarwConnection,
    state: WorkspaceState,
    session: String,
    project: String?,
    selected: () -> Boolean,
) {
    val target = SessionBoardTarget.capture(state, session, project) ?: return
    if (!connection.canReadSessionBoard(target)) return
    key(connection, target) {
        var open by remember { mutableStateOf(false) }
        TextButton(onClick = {
            if (selected() && connection.canReadSessionBoard(target)) open = true
        }) { Text(stringResource(R.string.session_board_action)) }
        if (open) SessionBoardDialog(connection, target, selected) { open = false }
    }
}

@Composable
private fun SessionBoardDialog(
    connection: HarwConnection,
    target: SessionBoardTarget,
    selected: () -> Boolean,
    close: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val currentSelection by rememberUpdatedState(selected)
    var reading by remember { mutableStateOf(true) }
    var board by remember { mutableStateOf<MobileSessionBoard?>(null) }
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                board = null
                close()
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            board = null
        }
    }
    // The effect exists only for this explicit tap. A new selection disposes it.
    LaunchedEffect(Unit) {
        val started = SystemClock.elapsedRealtime()
        val result = connection.readSessionBoard(target) {
            lifecycle.currentState == Lifecycle.State.RESUMED && currentSelection()
        }
        val remaining = result?.let {
            sessionBoardLifetime(it.checkedAtMs, it.expiresAtMs, System.currentTimeMillis(),
                SystemClock.elapsedRealtime() - started)
        } ?: 0L
        reading = false
        if (remaining > 0) {
            board = result
            delay(remaining)
            board = null
            close()
        }
    }
    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
        onDismissRequest = close,
        title = { Text(stringResource(R.string.session_board_title)) },
        confirmButton = { TextButton(onClick = close) { Text(stringResource(R.string.review_close)) } },
        text = {
            val visible = board
            when {
                reading -> Text(stringResource(R.string.session_board_reading))
                visible == null -> Text(stringResource(R.string.session_board_unavailable))
                else -> SessionBoardContent(visible)
            }
        },
    )
}

@Composable
private fun SessionBoardContent(board: MobileSessionBoard) {
    Column(
        modifier = Modifier.heightIn(max = 440.dp).verticalScroll(rememberScrollState()),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Text(stringResource(R.string.session_board_scope), style = MaterialTheme.typography.bodySmall)
        board.goal?.let { goal ->
            Text(stringResource(R.string.session_board_goal, goal.id, goal.revision.toString()),
                style = MaterialTheme.typography.titleSmall)
            Text(stringResource(when (goal.status) {
                "draft" -> R.string.session_board_draft
                "active" -> R.string.session_board_active
                "blocked" -> R.string.session_board_blocked
                "achieved" -> R.string.session_board_achieved
                "abandoned" -> R.string.session_board_abandoned
                "superseded" -> R.string.session_board_superseded
                else -> R.string.session_board_unavailable
            }))
        }
        board.plan?.let { plan ->
            Text(stringResource(R.string.session_board_plan, plan.id, plan.revision.toString()),
                style = MaterialTheme.typography.titleSmall)
            Text(stringResource(R.string.session_board_counts, plan.total.toString(),
                plan.completed.toString(), plan.blocked.toString()))
        }
        board.kanban?.let { kanban ->
            Text(stringResource(R.string.session_board_kanban, kanban.id, kanban.revision),
                style = MaterialTheme.typography.titleSmall)
            val completed = kanban.completed
            val blocked = kanban.blocked
            if (completed != null && blocked != null) {
                Text(stringResource(R.string.session_board_counts, kanban.total.toString(),
                    completed.toString(), blocked.toString()))
            } else {
                Text(stringResource(R.string.session_board_total_only, kanban.total.toString()))
            }
        }
    }
}
