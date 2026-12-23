package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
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
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileAgent
import uniffi.harw_mobile_ffi.MobileAgentState

internal data class AgentRow(val agent: MobileAgent, val depth: Int)

internal fun agentRows(agents: List<MobileAgent>): List<AgentRow> {
    val ids = agents.map { it.id }.toSet()
    val children = agents.filter { it.parent != null && it.parent in ids }.groupBy { it.parent }
    val visited = HashSet<String>()
    val rows = ArrayList<AgentRow>(agents.size)

    fun walk(agent: MobileAgent, depth: Int) {
        if (!visited.add(agent.id)) return
        rows.add(AgentRow(agent, depth))
        children[agent.id].orEmpty().forEach { walk(it, depth + 1) }
    }

    agents.filter { it.parent == null || it.parent !in ids }.forEach { walk(it, 0) }
    agents.forEach { walk(it, 0) }
    return rows
}

/** Nur laufende oder wartende Agenten lassen sich stoppen. */
internal fun agentStoppable(agent: MobileAgent): Boolean =
    agent.state == MobileAgentState.RUNNING || agent.state == MobileAgentState.WAITING

@Composable
internal fun agentStatusText(agent: MobileAgent): String =
    agent.currentTool ?: stringResource(agentStateLabelResource(agent.state))

@Composable
internal fun AgentsScreen(
    state: WorkspaceState,
    sessionId: String,
    onBack: () -> Unit,
    connection: HarwConnection? = null,
) {
    val snapshot = state.windows[sessionId]?.snapshot
    val support = state.manage.support
    val canStop = connection != null && state.online && snapshot?.online == true &&
        support?.manage == true && support.steer
    androidx.compose.runtime.LaunchedEffect(sessionId, state.online) { connection?.refreshManageSupport() }
    var confirming by remember(sessionId) { mutableStateOf<MobileAgent?>(null) }
    var pending by remember(sessionId) { mutableStateOf<Set<String>>(emptySet()) }
    var failure by remember(sessionId) { mutableStateOf<String?>(null) }
    confirming?.let { agent ->
        AlertDialog(
            onDismissRequest = { confirming = null },
            title = { Text(stringResource(R.string.session_work_agent_stop_title)) },
            text = { Text(stringResource(R.string.session_work_agent_stop_text, agent.role)) },
            dismissButton = {
                TextButton(onClick = { confirming = null }) { Text(stringResource(android.R.string.cancel)) }
            },
            confirmButton = {
                TextButton(onClick = {
                    confirming = null
                    pending = pending + agent.id
                    failure = null
                    connection?.stopAgent(sessionId, agent.id) { error ->
                        pending = pending - agent.id
                        failure = error
                    }
                }) { Text(stringResource(R.string.session_work_agent_stop_confirm)) }
            },
        )
    }
    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.session_work_agents_title), onBack = onBack) {}
        failure?.let {
            StatusMessage(
                stringResource(R.string.session_work_agent_stop_failed, it),
                Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                error = true,
            )
        }
        when {
            snapshot == null -> StatusMessage(stringResource(R.string.session_work_disconnected))
            snapshot.agents.isEmpty() -> StatusMessage(stringResource(R.string.session_work_agents_empty))
            else -> {
                val rows = remember(snapshot.agents) { agentRows(snapshot.agents) }
                val nowMs = System.currentTimeMillis()
                LazyColumn(
                    contentPadding = PaddingValues(12.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    items(rows, key = { it.agent.id }) { row ->
                        AgentCard(
                            row,
                            nowMs,
                            onStop = if (canStop && agentStoppable(row.agent)) ({ confirming = row.agent }) else null,
                            stopping = row.agent.id in pending,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun AgentCard(row: AgentRow, nowMs: Long, onStop: (() -> Unit)?, stopping: Boolean) {
    val agent = row.agent
    val colors = MaterialTheme.colorScheme
    val stateColor = when (agent.state) {
        MobileAgentState.FAILED -> colors.error
        MobileAgentState.RUNNING -> colors.primary
        else -> colors.onSurfaceVariant
    }
    Surface(
        Modifier
            .fillMaxWidth()
            .padding(start = (row.depth.coerceAtMost(6) * 16).dp),
        shape = MaterialTheme.shapes.medium,
        color = colors.surfaceVariant,
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(agent.role, style = MaterialTheme.typography.titleSmall, color = colors.onSurface)
            Text(agent.model ?: stringResource(R.string.session_work_default_model), style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant)
            Text(agentStatusText(agent), style = MaterialTheme.typography.bodyMedium, color = stateColor)
            val toolCalls = agent.toolCalls.toInt()
            val toolCallText = pluralStringResource(R.plurals.session_work_tool_calls, toolCalls, toolCalls)
            Text(
                "${formatElapsed(agent.startedMs.toLong(), nowMs)} - $toolCallText",
                style = MaterialTheme.typography.bodySmall,
                color = colors.onSurfaceVariant,
            )
            if (onStop != null) {
                TextButton(onClick = onStop, enabled = !stopping) {
                    Text(
                        stringResource(if (stopping) R.string.session_work_agent_stopping else R.string.session_work_agent_stop),
                        color = colors.error,
                    )
                }
            }
        }
    }
}
