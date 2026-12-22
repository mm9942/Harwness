package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.AccountTree
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.OverviewAgent
import uniffi.harw_mobile_ffi.OverviewAgentGraph
import uniffi.harw_mobile_ffi.OverviewGraphAgent
import uniffi.harw_mobile_ffi.OverviewJob

/** Agenten und Jobs eines Chats. Die Ansicht zeigt nur; sie stoppt und wiederholt nichts. */

private const val TREE_REFRESH_MS = 5_000L

/** Tiefere Ebenen werden nicht weiter eingerueckt. */
private const val TREE_MAX_INDENT = 6

private sealed interface AgentTreeContent {
    data object Loading : AgentTreeContent
    data object Unsupported : AgentTreeContent
    data class Refused(val detail: String?) : AgentTreeContent
    data class Graph(val graph: OverviewAgentGraph) : AgentTreeContent

    /** Aelterer Host ohne `agent_graph_v1`: die Agenten ohne Beziehungen. */
    data class Flat(val agents: List<OverviewAgent>) : AgentTreeContent
}

/** `null` = [next] passt nicht zum Gezeigten; dann wird ohne Revision neu gelesen. */
internal fun mergeAgentGraph(shown: OverviewAgentGraph?, next: OverviewAgentGraph): OverviewAgentGraph? = when {
    !next.unchanged -> next
    shown != null && shown.revision == next.revision -> shown.copy(checkedMs = next.checkedMs)
    else -> null
}

@Composable
internal fun AgentTreeButton(connection: HarwConnection, state: WorkspaceState, sessionId: String) {
    val visit = state.overviewVisit() ?: return
    var open by remember(visit, sessionId) { mutableStateOf(false) }
    IconButton(onClick = { open = true }) {
        Icon(Icons.Outlined.AccountTree, stringResource(R.string.agent_tree_title))
    }
    if (open) AgentTreeDialog(connection, visit, sessionId) { open = false }
}

@Composable
internal fun AgentTreeDialog(
    connection: HarwConnection,
    visit: OverviewVisit,
    sessionId: String,
    onClose: () -> Unit,
) {
    var content by remember(visit, sessionId) { mutableStateOf<AgentTreeContent>(AgentTreeContent.Loading) }
    var stale by remember(visit, sessionId) { mutableStateOf(false) }
    var loadError by remember(visit, sessionId) { mutableStateOf<String?>(null) }
    var nowMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    val lifecycle = LocalLifecycleOwner.current.lifecycle

    LaunchedEffect(visit, sessionId, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.STARTED) {
            while (true) {
                val shown = (content as? AgentTreeContent.Graph)?.graph
                connection.overviewCall<AgentTreeContent>(visit) { core, link ->
                    when {
                        core.agentGraphSupported() ->
                            AgentTreeContent.Graph(core.agentGraphOnLink(sessionId, shown?.revision, link))
                        core.overviewSupport() -> AgentTreeContent.Flat(
                            core.overviewAgentsOnLink(link).running.filter { it.sessionId == sessionId },
                        )
                        else -> AgentTreeContent.Unsupported
                    }
                }.onSuccess { next ->
                    content = if (next is AgentTreeContent.Graph) {
                        mergeAgentGraph(shown, next.graph)?.let { AgentTreeContent.Graph(it) }
                            ?: AgentTreeContent.Loading
                    } else {
                        next
                    }
                    stale = false
                    loadError = null
                }.onFailure { error ->
                    val cause = error.cause
                    // A hidden or gone chat answers `Session`: its rows must not stay.
                    if (cause is MobileException.Denied || cause is MobileException.Revoked ||
                        cause is MobileException.Session
                    ) {
                        content = AgentTreeContent.Refused(error.message)
                        stale = false
                        loadError = null
                    } else {
                        stale = true
                        loadError = error.message
                    }
                }
                nowMs = System.currentTimeMillis()
                delay(TREE_REFRESH_MS)
            }
        }
    }

    Dialog(onDismissRequest = onClose, properties = DialogProperties(usePlatformDefaultWidth = false)) {
        Surface(Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize()) {
                HarwHeader(title = stringResource(R.string.agent_tree_title), onBack = onClose) {}
                LazyColumn(
                    contentPadding = PaddingValues(12.dp),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (stale && content != AgentTreeContent.Loading) {
                        item { StatusMessage(stringResource(R.string.agent_tree_stale)) }
                    }
                    when (val current = content) {
                        AgentTreeContent.Loading -> {
                            item { StatusMessage(stringResource(R.string.agent_tree_loading)) }
                            loadError?.let { item { StatusMessage(it, error = true) } }
                        }
                        AgentTreeContent.Unsupported ->
                            item { StatusMessage(stringResource(R.string.agent_tree_unsupported)) }
                        is AgentTreeContent.Refused -> {
                            item { StatusMessage(stringResource(R.string.agent_tree_refused), error = true) }
                            current.detail?.let { item { StatusMessage(it, error = true) } }
                        }
                        is AgentTreeContent.Graph -> agentTreeGraph(current.graph)
                        is AgentTreeContent.Flat -> agentTreeFlat(current.agents, nowMs)
                    }
                }
            }
        }
    }
}

private fun LazyListScope.agentTreeGraph(graph: OverviewAgentGraph) {
    val checkedMs = graph.checkedMs.toLong()
    items(graph.agents, key = { "agent:" + it.agentId }) { agent ->
        AgentTreeNodeRow(agent, checkedMs, parentUnknown = false)
    }
    items(graph.orphans, key = { "agent:" + it.agentId }) { agent ->
        // Nur der oberste Knoten hat keinen bekannten Elternteil.
        AgentTreeNodeRow(agent, checkedMs, parentUnknown = agent.depth == 0u)
    }
    if (graph.omitted > 0uL) {
        item { StatusMessage(stringResource(R.string.agent_tree_truncated, graph.omitted.toString())) }
    }
    item { AgentTreeJobsHeading() }
    val jobs = graph.jobs
    when {
        // Unbekannt ist nicht dasselbe wie keine.
        jobs == null -> item { StatusMessage(stringResource(R.string.agent_tree_jobs_unknown)) }
        jobs.isEmpty() -> item { StatusMessage(stringResource(R.string.agent_tree_jobs_empty)) }
        else -> items(jobs, key = { "job:" + it.workId }) { AgentTreeJobRow(it) }
    }
    if (graph.jobsTruncated) {
        item { StatusMessage(stringResource(R.string.agent_tree_jobs_truncated)) }
    }
}

private fun LazyListScope.agentTreeFlat(agents: List<OverviewAgent>, nowMs: Long) {
    item { StatusMessage(stringResource(R.string.agent_tree_flat)) }
    item { StatusMessage(stringResource(R.string.agent_tree_jobs_unknown)) }
    if (agents.isEmpty()) {
        item { StatusMessage(stringResource(R.string.agent_tree_flat_empty)) }
    }
    items(agents, key = { "agent:" + it.agentId }) { agent ->
        AgentTreeRow(
            depth = 0,
            role = agent.role,
            task = null,
            model = agent.model,
            state = agent.state,
            currentTool = agent.currentTool,
            startedMs = agent.startedMs.toLong(),
            nowMs = nowMs,
            toolCalls = agent.toolCalls,
            tokens = null,
            parentUnknown = false,
        )
    }
}

@Composable
private fun AgentTreeNodeRow(agent: OverviewGraphAgent, checkedMs: Long, parentUnknown: Boolean) {
    AgentTreeRow(
        depth = agent.depth.coerceAtMost(TREE_MAX_INDENT.toUInt()).toInt(),
        role = agent.role,
        task = agent.task,
        model = agent.model,
        state = agent.state,
        currentTool = agent.currentTool,
        startedMs = agent.startedMs?.toLong(),
        nowMs = checkedMs,
        toolCalls = agent.toolCalls,
        tokens = agent.tokens,
        parentUnknown = parentUnknown,
    )
}

/** Ein Agent; `null` bei Werkzeugaufrufen und Tokens heisst unbekannt und wird nicht gezeigt. */
@Composable
private fun AgentTreeRow(
    depth: Int,
    role: String,
    task: String?,
    model: String?,
    state: String,
    currentTool: String?,
    startedMs: Long?,
    nowMs: Long,
    toolCalls: UInt?,
    tokens: ULong?,
    parentUnknown: Boolean,
) {
    val colors = MaterialTheme.colorScheme
    val stateText = agentStateLabel(state)?.let { stringResource(it) } ?: state
    val active = state == "running" || state == "waiting"
    val elapsed = startedMs?.takeIf { active }?.let { formatElapsed(it, nowMs) }
    val status = listOfNotNull(stateText, currentTool, elapsed).joinToString(" · ")
    val calls = toolCalls?.let { pluralStringResource(R.plurals.overview_tool_calls, it.toInt(), it.toInt()) }
    val used = tokens?.let { stringResource(R.string.agent_tree_tokens, it.toString()) }
    val usage = listOfNotNull(calls, used).joinToString(" · ")
    Surface(
        Modifier.fillMaxWidth().padding(start = (depth * 16).dp),
        shape = MaterialTheme.shapes.medium,
        color = colors.surfaceVariant,
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(role, style = MaterialTheme.typography.titleSmall, color = colors.onSurface)
            task?.let {
                Text(it, style = MaterialTheme.typography.bodySmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
            }
            model?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant) }
            Text(
                status,
                style = MaterialTheme.typography.bodyMedium,
                color = when (state) {
                    "failed" -> colors.error
                    "running" -> colors.primary
                    else -> colors.onSurfaceVariant
                },
            )
            if (usage.isNotEmpty()) {
                Text(usage, style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant)
            }
            if (parentUnknown) {
                Text(
                    stringResource(R.string.agent_tree_orphan),
                    style = MaterialTheme.typography.labelSmall,
                    color = colors.onSurfaceVariant,
                )
            }
        }
    }
}

@Composable
private fun AgentTreeJobsHeading() {
    Text(
        stringResource(R.string.agent_tree_jobs_heading),
        style = MaterialTheme.typography.titleSmall,
        color = MaterialTheme.colorScheme.primary,
    )
}

@Composable
private fun AgentTreeJobRow(job: OverviewJob) {
    val colors = MaterialTheme.colorScheme
    Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium, color = colors.surfaceContainer) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(job.title, style = MaterialTheme.typography.titleSmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text(
                jobStateLabel(job.state)?.let { stringResource(it) } ?: job.state,
                style = MaterialTheme.typography.bodyMedium,
                color = colors.onSurfaceVariant,
            )
            Text(job.kind, style = MaterialTheme.typography.labelSmall, color = colors.onSurfaceVariant)
        }
    }
}
