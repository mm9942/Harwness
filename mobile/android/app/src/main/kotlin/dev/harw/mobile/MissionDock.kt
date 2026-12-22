package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.clickable
import androidx.compose.foundation.interaction.collectIsDraggedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.isImeVisible
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedCard
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.State
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import kotlinx.coroutines.delay
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.FinishedCategory
import uniffi.harw_mobile_ffi.MobileAgent
import uniffi.harw_mobile_ffi.MobileAgentState
import uniffi.harw_mobile_ffi.MobileJob
import uniffi.harw_mobile_ffi.ReasoningKind
import uniffi.harw_mobile_ffi.ReasoningLine

private const val REASONING_LINES = 8
private val CARD_SHAPE = RoundedCornerShape(12.dp)
private val SPACING = 8.dp
private val STRIP_HEIGHT = 20.dp
private val PANEL_CHROME = 36.dp
private const val TICK_MS = 1_000L

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun MissionHeader(
    agents: List<MobileAgent>,
    jobs: List<MobileJob>,
    reasoning: List<ReasoningLine>,
    finished: List<FinishedCategory>,
    availableHeight: Dp,
    modifier: Modifier = Modifier,
) {
    val panelHeight = with(LocalDensity.current) {
        MaterialTheme.typography.bodySmall.lineHeight.toDp() * REASONING_LINES
    } + PANEL_CHROME
    val imeVisible = WindowInsets.isImeVisible
    val agentCount = activeAgents(agents)
    val jobRows = remember(agents, jobs) { missionJobRows(agents, jobs) }
    val jobCount = activeJobs(jobRows)
    val now = rememberMissionTicker(agentCount > 0, agents.firstOrNull()?.startedMs)
    // An idle first snapshot must not pin the panel closed for the whole session.
    var expansionOverride by rememberSaveable { mutableStateOf<Boolean?>(null) }
    val expanded = expansionOverride ?: (agentCount > 0 || jobCount > 0 || reasoning.isNotEmpty())
    val summary = missionSummary(
        agents = if (agentCount > 0) pluralStringResource(R.plurals.session_work_agents, agentCount, agentCount) else null,
        jobs = if (jobCount > 0) pluralStringResource(R.plurals.session_work_jobs, jobCount, jobCount) else null,
        idle = stringResource(R.string.session_work_idle),
    )
    val expandLabel = stringResource(R.string.session_work_expand)
    val collapseLabel = stringResource(R.string.session_work_collapse)
    if (!expanded) {
        Text(
            "▸ $summary",
            modifier = modifier
                .fillMaxWidth()
                .clickable(onClickLabel = expandLabel) { expansionOverride = true }
                .padding(vertical = 4.dp),
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        return
    }
    Column(
        modifier
            .fillMaxWidth()
            .heightIn(max = missionHeaderMaxHeightDp(availableHeight.value).dp)
            .verticalScroll(rememberScrollState()),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Text(
            "▾ $summary",
            modifier = Modifier.fillMaxWidth().clickable(onClickLabel = collapseLabel) { expansionOverride = false },
            style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
        BoxWithConstraints(Modifier.fillMaxWidth()) {
            val side = (maxWidth - SPACING) / 2
            val cardHeight = missionCardHeightDp(
                side.value,
                availableHeight.value,
                panelHeight.value,
                STRIP_HEIGHT.value,
                imeVisible,
            ).dp
            Row(horizontalArrangement = Arrangement.spacedBy(SPACING)) {
                AgentsCard(agents, now, Modifier.weight(1f).height(cardHeight))
                JobsCard(jobRows, Modifier.weight(1f).height(cardHeight))
            }
        }
        ReasoningPanel(reasoning, activeAgents(agents))
        if (finished.isNotEmpty()) FinishedStrip(finished)
    }
}

/** Wall clock that ticks once a second only while [running]; read it only where the time is shown. */
@Composable
internal fun rememberTicker(running: Boolean): State<Long> {
    val now = remember { mutableLongStateOf(System.currentTimeMillis()) }
    LaunchedEffect(running) {
        while (running) {
            now.longValue = System.currentTimeMillis()
            delay(TICK_MS)
        }
    }
    return now
}

/** Elapsed mission time is independent of snapshots and of subsequent wall-clock changes. */
@Composable
private fun rememberMissionTicker(running: Boolean, startedMs: ULong?): State<Long> {
    val anchor = remember(startedMs) {
        MissionClockAnchor(System.currentTimeMillis(), SystemClock.elapsedRealtime())
    }
    val now = remember(anchor) { mutableLongStateOf(anchor.wallMs) }
    LaunchedEffect(running, anchor) {
        while (running) {
            now.longValue = anchor.wallAt(SystemClock.elapsedRealtime())
            delay(TICK_MS)
        }
    }
    return now
}

@Composable
private fun CardTitle(text: String) {
    Text(
        text,
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
    )
}

@Composable
private fun AgentsCard(agents: List<MobileAgent>, now: State<Long>, modifier: Modifier) {
    OutlinedCard(modifier, shape = CARD_SHAPE) {
        Column(Modifier.padding(SPACING), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            CardTitle(stringResource(R.string.session_work_agents_card, activeAgents(agents)))
            if (agents.isEmpty()) {
                Text(stringResource(R.string.session_work_agents_card_empty), style = MaterialTheme.typography.bodySmall)
            } else {
                LazyColumn(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    items(agents, key = { it.id }) { AgentRow(it, now) }
                }
            }
        }
    }
}

@Composable
private fun AgentRow(agent: MobileAgent, now: State<Long>) {
    val colors = MaterialTheme.colorScheme
    val dim = colors.onSurfaceVariant
    val tint = when (agent.state) {
        MobileAgentState.FAILED -> colors.error
        MobileAgentState.DONE -> dim
        else -> colors.onSurface
    }
    Column {
        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                agent.role,
                modifier = Modifier.weight(1f, fill = false),
                style = MaterialTheme.typography.bodySmall,
                fontWeight = FontWeight.Bold,
                color = tint,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            agent.model?.let {
                Text(
                    it,
                    style = MaterialTheme.typography.labelSmall,
                    color = dim,
                    maxLines = 1,
                    overflow = TextOverflow.Ellipsis,
                )
            }
        }
        val status = agentStatusText(agent)
        val running = agent.state == MobileAgentState.RUNNING || agent.state == MobileAgentState.WAITING
        Text(
            if (running) "$status · ${formatElapsed(agent.startedMs.toLong(), now.value)}" else status,
            style = MaterialTheme.typography.labelSmall,
            color = if (agent.state == MobileAgentState.FAILED) colors.error else dim,
            maxLines = 1,
            overflow = TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun JobsCard(jobs: List<MobileJob>, modifier: Modifier) {
    OutlinedCard(modifier, shape = CARD_SHAPE) {
        Column(Modifier.padding(SPACING), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            CardTitle(stringResource(R.string.session_work_jobs_card, activeJobs(jobs)))
            if (jobs.isEmpty()) {
                Text(stringResource(R.string.session_work_jobs_card_empty), style = MaterialTheme.typography.bodySmall)
            } else {
                LazyColumn(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                    items(jobs, key = { it.workId }) { JobRow(it) }
                }
            }
        }
    }
}

@Composable
private fun JobRow(job: MobileJob) {
    val dim = MaterialTheme.colorScheme.onSurfaceVariant
    Column {
        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                job.kind,
                modifier = Modifier.weight(1f, fill = false),
                style = MaterialTheme.typography.bodySmall,
                fontWeight = FontWeight.Bold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            Text(
                jobStateText(job.state),
                style = MaterialTheme.typography.labelSmall,
                color = dim,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
        job.summary?.let {
            Text(
                it,
                style = MaterialTheme.typography.labelSmall,
                color = dim,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun ReasoningPanel(lines: List<ReasoningLine>, active: Int) {
    val state = rememberLazyListState()
    val dragging by state.interactionSource.collectIsDraggedAsState()
    var follow by remember { mutableStateOf(true) }
    LaunchedEffect(state, dragging) {
        if (dragging) {
            follow = false
        } else {
            snapshotFlow { !state.isScrollInProgress && !state.canScrollForward }.collect { atBottom ->
                if (atBottom) follow = true
            }
        }
    }
    val bodyHeight = with(LocalDensity.current) {
        MaterialTheme.typography.bodySmall.lineHeight.toDp() * REASONING_LINES
    }
    val context = androidx.compose.ui.platform.LocalContext.current
    // Echter Denktext, einklappbar; Startzustand folgt der Einstellung "Denkzusammenfassungen anzeigen".
    var open by rememberSaveable { mutableStateOf(readShowReasoningPref(context)) }
    val latest = lines.lastOrNull()
    LaunchedEffect(open, follow, dragging, latest?.seq, latest?.text) {
        if (open && follow && !dragging && latest != null) {
            state.scrollToItem(lines.lastIndex)
        }
    }
    OutlinedCard(Modifier.fillMaxWidth(), shape = CARD_SHAPE) {
        Column(Modifier.padding(SPACING), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            val toggleLabel = stringResource(if (open) R.string.session_work_collapse else R.string.session_work_expand)
            Text(
                (if (open) "▾ " else "▸ ") + stringResource(R.string.session_work_reasoning, active),
                modifier = Modifier.fillMaxWidth().clickable(onClickLabel = toggleLabel) { open = !open },
                style = MaterialTheme.typography.labelLarge,
            )
            if (open && lines.isEmpty()) {
                Text(
                    stringResource(R.string.session_work_reasoning_empty),
                    modifier = Modifier.height(bodyHeight),
                    style = MaterialTheme.typography.bodySmall,
                )
            } else if (open) {
                LazyColumn(Modifier.height(bodyHeight), state = state) {
                    items(lines, key = { it.seq.toLong() }) { ReasoningRow(it) }
                }
            }
        }
    }
}

@Composable
private fun ReasoningRow(line: ReasoningLine) {
    val colors = MaterialTheme.colorScheme
    val style = MaterialTheme.typography.bodySmall
    val failed = line.ok == false
    val color = if (failed && line.kind != ReasoningKind.THINKING) colors.error else colors.onSurface
    val body = when (line.kind) {
        ReasoningKind.THINKING -> reasoningPreview(line.text)
        ReasoningKind.TOOL_START -> "● " + line.text
        ReasoningKind.TOOL_END -> (if (failed) "✗ " else "✓ ") + line.text
        ReasoningKind.FINISHED ->
            if (failed) "✗ " + stringResource(R.string.session_work_reasoning_failed)
            else "✓ " + stringResource(R.string.session_work_reasoning_done)
    }
    Row {
        Text(
            rolePrefix(line.role),
            style = style,
            fontFamily = FontFamily.Monospace,
            color = colors.onSurfaceVariant,
            maxLines = 1,
        )
        Text(
            body,
            modifier = Modifier.weight(1f),
            style = style,
            fontStyle = if (line.kind == ReasoningKind.THINKING) FontStyle.Italic else null,
            color = if (line.kind == ReasoningKind.THINKING) colors.onSurfaceVariant else color,
            maxLines = 1,
            softWrap = false,
            overflow = if (line.kind == ReasoningKind.THINKING) TextOverflow.StartEllipsis else TextOverflow.Ellipsis,
        )
    }
}

@Composable
private fun FinishedStrip(finished: List<FinishedCategory>) {
    Text(
        stringResource(R.string.session_work_finished) + " · " + finishedSummary(finished),
        modifier = Modifier.fillMaxWidth(),
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        maxLines = 1,
        overflow = TextOverflow.Ellipsis,
    )
}
