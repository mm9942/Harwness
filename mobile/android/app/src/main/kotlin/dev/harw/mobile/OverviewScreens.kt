package dev.harw.mobile

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Tab
import androidx.compose.material3.TabRow
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.util.Locale
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.OverviewAgent
import uniffi.harw_mobile_ffi.OverviewAgentDef
import uniffi.harw_mobile_ffi.OverviewAgents
import uniffi.harw_mobile_ffi.OverviewJob
import uniffi.harw_mobile_ffi.OverviewJobDetail
import uniffi.harw_mobile_ffi.OverviewJobs

/** Globale Jobs- und Agenten-Ansichten: Lokal = On-Device-Host, Cloud = Gateway. */
internal enum class OverviewTarget(val label: Int) {
    Local(R.string.overview_target_local),
    Cloud(R.string.overview_target_cloud),
}

private const val REFRESH_MS = 5_000L

/** Keys and approvals for a row never outlive the host that listed it. */
internal data class OverviewVisit(
    val local: Boolean,
    val owner: String,
    val profile: SessionProfileVisit?,
    val resetEpoch: Long,
    val generation: Long,
    val link: String,
)

internal fun WorkspaceState.overviewVisit(): OverviewVisit? {
    if (!online || !canSetUp || forgetting || (!local && !profileReady)) return null
    return OverviewVisit(
        local, windowOwnerKey() ?: return null, profileVisit(), sessionResetEpoch,
        generation ?: return null, overviewLink?.takeIf(String::isNotBlank) ?: return null,
    )
}

internal fun OverviewAgent.sameRunningAgent(other: OverviewAgent): Boolean =
    canStop && other.canStop && state in setOf("running", "waiting") && other.state == state &&
        sessionId == other.sessionId && agentId == other.agentId && startedMs == other.startedMs &&
        role == other.role && parent == other.parent && model == other.model

// ---------------------------------------------------------------------------
// Reine Funktionen (testbar)
// ---------------------------------------------------------------------------

internal data class JobFilter(val label: Int, val states: List<String>)

internal val JOB_FILTERS = listOf(
    JobFilter(R.string.overview_filter_all, emptyList()),
    JobFilter(R.string.overview_filter_running, listOf("running")),
    JobFilter(R.string.overview_filter_waiting, listOf("queued", "blocked")),
    JobFilter(R.string.overview_filter_succeeded, listOf("succeeded")),
    JobFilter(R.string.overview_filter_failed, listOf("failed", "timed_out")),
    JobFilter(R.string.overview_filter_cancelled, listOf("cancelled")),
)

/** `null` = unbekannter Code; die Oberflaeche zeigt ihn dann roh. */
internal fun jobStateLabel(state: String): Int? = when (state) {
    "queued" -> R.string.overview_job_queued
    "running" -> R.string.overview_job_running
    "blocked" -> R.string.overview_job_blocked
    "succeeded" -> R.string.overview_job_succeeded
    "failed" -> R.string.overview_job_failed
    "timed_out" -> R.string.overview_job_timed_out
    "cancelled" -> R.string.overview_job_cancelled
    else -> null
}

internal fun agentStateLabel(state: String): Int? = when (state) {
    "running" -> R.string.overview_agent_running
    "waiting" -> R.string.overview_agent_waiting
    "done" -> R.string.overview_agent_done
    "failed" -> R.string.overview_agent_failed
    "cancelled" -> R.string.agent_tree_state_cancelled
    else -> null
}

internal fun jobEventLabel(event: String): Int? = when (event) {
    "submitted" -> R.string.overview_event_submitted
    "claimed" -> R.string.overview_event_claimed
    "heartbeat" -> R.string.overview_event_heartbeat
    "cancelled" -> R.string.overview_event_cancelled
    "succeeded" -> R.string.overview_event_succeeded
    "failed" -> R.string.overview_event_failed
    "blocked" -> R.string.overview_event_blocked
    else -> null
}

@Composable
private fun codeText(resource: Int?, raw: String): String = if (resource == null) raw else stringResource(resource)

internal fun formatDuration(ms: Long): String = formatElapsed(0L, ms)

internal fun formatStamp(ms: Long, locale: Locale, zone: ZoneId = ZoneId.systemDefault()): String =
    DateTimeFormatter.ofLocalizedDateTime(FormatStyle.SHORT, FormatStyle.MEDIUM)
        .withLocale(locale).withZone(zone).format(Instant.ofEpochMilli(ms))

internal fun resultFailure(result: ManageRunResult, fallback: String): String? =
    if (result.ok && result.effect != ManageEffect.REFUSED) null
    else result.text.ifBlank { fallback }

/**
 * Text fuer eine gescheiterte schreibende Aktion. Nur `Denied` und `Busy` belegen, dass der Host sie abgelehnt hat;
 * bei jedem anderen Fehler kann sie schon gewirkt haben, deshalb folgt dem Hosttext der Hinweis `unconfirmed`.
 */
internal fun actionFailure(error: Throwable, unconfirmed: String): String {
    val text = error.message?.takeIf(String::isNotBlank) ?: return unconfirmed
    val refused = error.cause is MobileException.Denied || error.cause is MobileException.Busy
    return if (refused) text else "$text\n$unconfirmed"
}

// ---------------------------------------------------------------------------
// Gemeinsames Geruest: Kopf, Lokal|Cloud-Umschalter
// ---------------------------------------------------------------------------

@Composable
private fun TargetTabs(target: OverviewTarget, onSelect: (OverviewTarget) -> Unit) {
    TabRow(selectedTabIndex = target.ordinal) {
        OverviewTarget.entries.forEach { t ->
            Tab(selected = target == t, onClick = { onSelect(t) }, text = { Text(stringResource(t.label)) })
        }
    }
}

private fun targetConnection(
    target: OverviewTarget,
    cloud: HarwConnection,
    local: HarwConnection,
): HarwConnection = if (target == OverviewTarget.Cloud) cloud else local

private fun targetState(target: OverviewTarget, cloudState: WorkspaceState, localState: WorkspaceState): WorkspaceState =
    if (target == OverviewTarget.Cloud) cloudState else localState

/** Warum die Ansicht nicht laden kann, sonst `null`. */
private fun offlineReason(target: OverviewTarget, state: WorkspaceState): Int? = when {
    state.overviewVisit() != null -> null
    target == OverviewTarget.Cloud && state.profile == null -> R.string.overview_offline_no_profile
    target == OverviewTarget.Cloud -> R.string.overview_offline_gateway
    else -> R.string.overview_offline_local
}

@Composable
private fun OfflineNotice(reason: Int, target: OverviewTarget, state: WorkspaceState, local: HarwConnection) {
    StatusMessage(stringResource(reason), Modifier.padding(12.dp))
    if (target == OverviewTarget.Local && state.phase != ConnectionPhase.CONNECTING) {
        TextButton(onClick = { local.connectLocal() }, modifier = Modifier.padding(horizontal = 8.dp)) {
            Text(stringResource(R.string.overview_start_local))
        }
    }
}

// ---------------------------------------------------------------------------
// Jobs
// ---------------------------------------------------------------------------

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun JobsOverviewScreen(
    cloudState: WorkspaceState,
    cloud: HarwConnection,
    localState: WorkspaceState,
    local: HarwConnection,
    initialTarget: OverviewTarget,
    onBack: () -> Unit,
    onOpenSession: (sessionId: String, visit: OverviewVisit) -> Unit,
) {
    var target by rememberSaveable { mutableStateOf(initialTarget) }
    var filterIndex by rememberSaveable { mutableIntStateOf(0) }
    var refreshKey by remember { mutableIntStateOf(0) }
    val connection = targetConnection(target, cloud, local)
    val state = targetState(target, cloudState, localState)
    val visit = state.overviewVisit()
    var selected by remember(visit) { mutableStateOf<String?>(null) }
    val filter = JOB_FILTERS[filterIndex.coerceIn(0, JOB_FILTERS.lastIndex)]
    var jobs by remember(visit) { mutableStateOf<OverviewJobs?>(null) }
    var loadError by remember(visit) { mutableStateOf<String?>(null) }
    val offline = offlineReason(target, state)
    val loadFailed = stringResource(R.string.overview_jobs_load_failed)

    LaunchedEffect(visit, filterIndex, refreshKey) {
        if (visit == null) return@LaunchedEffect
        while (true) {
            val result = connection.overviewCall(visit) { core, link -> core.overviewJobsOnLink(filter.states, 200u, link) }
            result.onSuccess {
                jobs = it
                loadError = null
            }.onFailure { loadError = it.message ?: loadFailed }
            delay(REFRESH_MS)
        }
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(
            title = stringResource(R.string.overview_jobs_title),
            onBack = if (selected != null) ({ selected = null }) else onBack,
        ) {
            TextButton(onClick = { refreshKey++ }, enabled = state.online) {
                Text(stringResource(R.string.overview_refresh))
            }
        }
        TargetTabs(target) {
            target = it
            selected = null
        }
        val picked = selected
        when {
            offline != null -> OfflineNotice(offline, target, state, local)
            picked != null && visit != null -> key(visit, picked) {
                JobDetailView(
                    connection = connection,
                    workId = picked,
                    visit = visit,
                    onChanged = { refreshKey++ },
                    onOpenSession = onOpenSession,
                )
            }
            else -> {
                FlowRow(
                    Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    JOB_FILTERS.forEachIndexed { index, item ->
                        FilterChip(
                            selected = index == filterIndex,
                            onClick = { filterIndex = index },
                            label = { Text(stringResource(item.label)) },
                        )
                    }
                }
                loadError?.let { StatusMessage(it, Modifier.padding(horizontal = 12.dp, vertical = 4.dp), error = true) }
                val data = jobs
                if (data?.projectsUnread == true) StatusMessage(
                    stringResource(R.string.overview_jobs_projects_unread),
                    Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                )
                when {
                    data == null && loadError == null -> StatusMessage(
                        stringResource(R.string.overview_jobs_loading),
                        Modifier.padding(12.dp),
                    )
                    data == null -> Unit
                    data.jobs.isEmpty() -> StatusMessage(
                        stringResource(
                            if (filter.states.isEmpty()) R.string.overview_jobs_empty
                            else R.string.overview_jobs_empty_filtered,
                        ),
                        Modifier.padding(12.dp),
                    )
                    else -> {
                        val nowMs = System.currentTimeMillis()
                        LazyColumn(
                            contentPadding = PaddingValues(12.dp),
                            verticalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            items(data.jobs, key = { it.workId }) { job ->
                                JobCard(job, nowMs, onClick = { selected = job.workId })
                            }
                            if (data.truncated) {
                                item { StatusMessage(stringResource(R.string.overview_jobs_truncated)) }
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun StateText(state: String, label: String) {
    val colors = MaterialTheme.colorScheme
    val color = when (state) {
        "failed", "timed_out" -> colors.error
        "running" -> colors.primary
        else -> colors.onSurfaceVariant
    }
    Text(label, style = MaterialTheme.typography.bodyMedium, color = color)
}

@Composable
private fun JobCard(job: OverviewJob, nowMs: Long, onClick: () -> Unit) {
    val locale = LocalConfiguration.current.locales[0]
    Surface(
        Modifier.fillMaxWidth().clickable(onClick = onClick),
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(job.title, style = MaterialTheme.typography.titleSmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text(job.kind, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
            StateText(job.state, codeText(jobStateLabel(job.state), job.state))
            job.summary?.let {
                Text(it, style = MaterialTheme.typography.bodySmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
            }
            val submitted = stringResource(
                R.string.overview_card_submitted,
                formatStamp(job.submittedMs.toLong(), locale),
                formatElapsed(job.submittedMs.toLong(), nowMs),
            )
            val duration = job.durationMs?.let {
                " · " + stringResource(R.string.overview_card_duration, formatDuration(it.toLong()))
            }.orEmpty()
            Text(
                submitted + duration,
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

private class PendingJobControl(val retry: Boolean, detail: OverviewJobDetail) {
    val selection = detail.controlObservation
    private val job = detail.job

    fun current(detail: OverviewJobDetail?): Boolean {
        val next = detail?.job ?: return false
        return selection == detail.controlObservation && next.workId == job.workId && next.sessionId == job.sessionId &&
            next.kind == job.kind && next.state == job.state && next.attempts == job.attempts &&
            next.submittedMs == job.submittedMs && next.startedMs == job.startedMs &&
            next.finishedMs == job.finishedMs && (if (retry) next.canRetry else next.canCancel)
    }
}

@Composable
private fun JobDetailView(
    connection: HarwConnection,
    workId: String,
    visit: OverviewVisit,
    onChanged: () -> Unit,
    onOpenSession: (String, OverviewVisit) -> Unit,
) {
    var detail by remember(workId) { mutableStateOf<OverviewJobDetail?>(null) }
    var error by remember(workId) { mutableStateOf<String?>(null) }
    var decisionError by remember(workId) { mutableStateOf<String?>(null) }
    var notice by remember(workId) { mutableStateOf<String?>(null) }
    var busy by remember(workId) { mutableStateOf(false) }
    var reload by remember(workId) { mutableIntStateOf(0) }
    var confirm by remember(workId) { mutableStateOf<PendingJobControl?>(null) }
    var observedGap by remember(workId) { mutableStateOf(false) }
    val scope = androidx.compose.runtime.rememberCoroutineScope()
    val locale = LocalConfiguration.current.locales[0]
    val loadFailed = stringResource(R.string.overview_job_load_failed)
    val refused = stringResource(R.string.overview_refused)
    val unconfirmed = stringResource(R.string.overview_unconfirmed)

    LaunchedEffect(workId, reload) {
        while (true) {
            connection.overviewCall(visit) { core, link -> core.overviewJobOnLink(workId, link) }
                .onSuccess {
                    if (it.observedGap) observedGap = true
                    detail = it
                    error = null
                }
                .onFailure { error = it.message ?: loadFailed }
            delay(REFRESH_MS)
        }
    }

    fun act(choice: PendingJobControl) {
        busy = true
        notice = null
        decisionError = null
        scope.launch {
            val msg = connection.overviewMsgId()
            val result = connection.overviewCall(visit) { core, link ->
                core.overviewJobDecideOnLink(workId, msg, choice.retry, choice.selection, link)
            }
            busy = false
            result.onSuccess { run ->
                val failure = resultFailure(run, refused)
                if (failure == null) notice = run.text else decisionError = failure
            }.onFailure { decisionError = actionFailure(it, unconfirmed) }
            reload++
            onChanged()
        }
    }

    confirm?.let { choice ->
        val retry = choice.retry
        val changed = error != null || !choice.current(detail)
        AlertDialog(
            onDismissRequest = { confirm = null },
            title = {
                Text(stringResource(if (retry) R.string.overview_retry_title else R.string.overview_cancel_title))
            },
            text = {
                Text(
                    stringResource(
                        if (changed) R.string.overview_job_changed
                        else if (retry) R.string.overview_retry_text
                        else R.string.overview_cancel_text,
                    ),
                )
            },
            dismissButton = { TextButton(onClick = { confirm = null }) { Text(stringResource(R.string.overview_back)) } },
            confirmButton = {
                TextButton(enabled = !changed && !busy, onClick = {
                    if (busy || confirm !== choice || error != null || !choice.current(detail) ||
                        connection.state.value.overviewVisit() != visit
                    ) return@TextButton
                    confirm = null
                    act(choice)
                }) {
                    Text(stringResource(if (retry) R.string.overview_retry else R.string.overview_cancel_job))
                }
            },
        )
    }

    val d = detail
    Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(12.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
        error?.let { StatusMessage(it, error = true) }
        decisionError?.let { StatusMessage(it, error = true) }
        notice?.let { StatusMessage(it) }
        if (d == null) {
            if (error == null) StatusMessage(stringResource(R.string.overview_job_loading))
            return@Column
        }
        val job = d.job
        Text(job.title, style = MaterialTheme.typography.titleMedium)
        Text(job.workId, style = MaterialTheme.typography.labelSmall, fontFamily = FontFamily.Monospace)
        StateText(job.state, "${codeText(jobStateLabel(job.state), job.state)} · ${job.kind}")
        if (observedGap) {
            StatusMessage(stringResource(R.string.overview_observed_gap))
        }
        val nowMs = System.currentTimeMillis()
        Text(
            stringResource(R.string.overview_detail_submitted, formatStamp(job.submittedMs.toLong(), locale)),
            style = MaterialTheme.typography.bodySmall,
        )
        job.startedMs?.let {
            Text(
                stringResource(R.string.overview_detail_started, formatStamp(it.toLong(), locale)),
                style = MaterialTheme.typography.bodySmall,
            )
        }
        job.finishedMs?.let {
            Text(
                stringResource(R.string.overview_detail_finished, formatStamp(it.toLong(), locale)),
                style = MaterialTheme.typography.bodySmall,
            )
        }
        job.durationMs?.let {
            Text(
                stringResource(R.string.overview_detail_duration, formatDuration(it.toLong())),
                style = MaterialTheme.typography.bodySmall,
            )
        }
        Text(
            stringResource(R.string.overview_detail_attempts, job.attempts.toString()),
            style = MaterialTheme.typography.bodySmall,
        )
        d.holder?.let {
            Text(stringResource(R.string.overview_detail_holder, it), style = MaterialTheme.typography.bodySmall)
        }
        job.sessionId?.let { sid ->
            OutlinedButton(onClick = { onOpenSession(sid, visit) }) {
                Text(stringResource(R.string.overview_open_session))
            }
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (job.canCancel) {
                OutlinedButton(onClick = { confirm = PendingJobControl(false, d) }, enabled = !busy) {
                    Text(
                        stringResource(if (busy) R.string.overview_please_wait else R.string.overview_cancel_job),
                        color = MaterialTheme.colorScheme.error,
                    )
                }
            }
            if (job.canRetry) {
                OutlinedButton(onClick = { confirm = PendingJobControl(true, d) }, enabled = !busy) {
                    Text(stringResource(R.string.overview_retry))
                }
            }
        }
        if (d.specSummary.isNotBlank()) {
            Text(stringResource(R.string.overview_spec), style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
            SelectionContainer {
                Text(d.specSummary, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
            }
        }
        Text(stringResource(R.string.overview_history), style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
        d.history.forEach { entry ->
            Column {
                Text(
                    "${formatStamp(entry.atMs.toLong(), locale)} · ${codeText(jobEventLabel(entry.event), entry.event)}",
                    style = MaterialTheme.typography.bodySmall,
                )
                entry.detail?.let {
                    Text(it, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
        }
        d.outputTail?.let { tail ->
            Text(stringResource(R.string.overview_output), style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
            SelectionContainer {
                Text(tail, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
            }
        }
        if (job.state == "running") {
            Text(
                stringResource(
                    R.string.overview_running_since,
                    formatElapsed(job.startedMs?.toLong() ?: job.submittedMs.toLong(), nowMs),
                ),
                style = MaterialTheme.typography.labelSmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

// ---------------------------------------------------------------------------
// Agenten
// ---------------------------------------------------------------------------

@Composable
internal fun AgentsOverviewScreen(
    cloudState: WorkspaceState,
    cloud: HarwConnection,
    localState: WorkspaceState,
    local: HarwConnection,
    initialTarget: OverviewTarget,
    onBack: () -> Unit,
    onOpenSession: (sessionId: String, visit: OverviewVisit) -> Unit,
    onOpenUias: () -> Unit,
) {
    var target by rememberSaveable { mutableStateOf(initialTarget) }
    var refreshKey by remember { mutableIntStateOf(0) }
    val connection = targetConnection(target, cloud, local)
    val state = targetState(target, cloudState, localState)
    val visit = state.overviewVisit()
    var data by remember(visit) { mutableStateOf<OverviewAgents?>(null) }
    // Null until the host has answered.
    var selectable by remember(visit) { mutableStateOf<Boolean?>(null) }
    // Not bound to the current visit: if the connection drops meanwhile, the result must still be shown.
    var starting by remember { mutableStateOf<Pair<OverviewVisit, OverviewAgentDef>?>(null) }
    var treeOf by remember(visit) { mutableStateOf<String?>(null) }
    val handOff = remember { HandOffDesk.of(HandOffDesk.Overview) }
    var handOffOpen by remember { mutableStateOf(false) }
    var loadError by remember(visit) { mutableStateOf<String?>(null) }
    var failure by remember(visit) { mutableStateOf<String?>(null) }
    var confirming by remember(visit) { mutableStateOf<OverviewAgent?>(null) }
    var pending by remember(visit) { mutableStateOf<Set<Pair<String, String>>>(emptySet()) }
    var nowMs by remember { mutableLongStateOf(System.currentTimeMillis()) }
    val scope = androidx.compose.runtime.rememberCoroutineScope()
    val offline = offlineReason(target, state)
    val loadFailed = stringResource(R.string.overview_agents_load_failed)
    val refused = stringResource(R.string.overview_refused)
    val unconfirmed = stringResource(R.string.overview_unconfirmed)

    LaunchedEffect(visit, refreshKey) {
        if (visit == null) return@LaunchedEffect
        while (true) {
            connection.overviewCall(visit) { core, link -> core.agentSelectionSupported() to core.overviewAgentsOnLink(link) }
                .onSuccess { (supported, agents) ->
                    selectable = supported
                    data = agents
                    loadError = null
                }
                .onFailure { loadError = it.message ?: loadFailed }
            nowMs = System.currentTimeMillis()
            delay(REFRESH_MS)
        }
    }

    DisposableEffect(handOff) { onDispose { HandOffDesk.release(HandOffDesk.Overview) } }
    if (handOffOpen) {
        HandOffDialog(
            server = cloud,
            handOff = handOff,
            onOpenChat = { id, serverVisit ->
                handOffOpen = false
                onOpenSession(id, serverVisit)
            },
            onDismiss = { handOffOpen = false },
        )
    }
    starting?.let { (startVisit, agent) ->
        StartAgentDialog(
            agent = agent,
            connection = connection,
            state = state,
            visit = startVisit,
            onOpen = { id ->
                starting = null
                onOpenSession(id, startVisit)
            },
            onDismiss = { starting = null },
        )
    }
    treeOf?.let { id ->
        if (visit != null) AgentTreeDialog(connection, visit, id) { treeOf = null }
    }

    confirming?.takeIf { visit != null }?.let { agent ->
        val changed = loadError != null || data?.running?.singleOrNull(agent::sameRunningAgent) == null
        AlertDialog(
            onDismissRequest = { confirming = null },
            title = { Text(stringResource(R.string.overview_stop_title)) },
            text = {
                Text(
                    if (changed) stringResource(R.string.overview_agent_changed)
                    else stringResource(R.string.overview_stop_text, agent.role),
                )
            },
            dismissButton = {
                TextButton(onClick = { confirming = null }) { Text(stringResource(android.R.string.cancel)) }
            },
            confirmButton = {
                TextButton(enabled = !changed, onClick = {
                    if (visit == null || connection.state.value.overviewVisit() != visit ||
                        loadError != null || data?.running?.singleOrNull(agent::sameRunningAgent) == null
                    ) return@TextButton
                    confirming = null
                    val identifier = agent.sessionId to agent.agentId
                    pending = pending + identifier
                    failure = null
                    scope.launch {
                        val msg = connection.overviewMsgId()
                        val result = connection.overviewCall(visit) { core, link ->
                            core.overviewAgentStopOnLink(agent.sessionId, agent.agentId, msg, link)
                        }
                        pending = pending - identifier
                        result.onSuccess { run -> failure = resultFailure(run, refused) }
                            .onFailure { failure = actionFailure(it, unconfirmed) }
                        refreshKey++
                    }
                }) { Text(stringResource(R.string.overview_stop)) }
            },
        )
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.overview_agents_title), onBack = onBack) {
            TextButton(onClick = { refreshKey++ }, enabled = state.online) {
                Text(stringResource(R.string.overview_refresh))
            }
        }
        TargetTabs(target) { target = it }
        if (offline != null) {
            OfflineNotice(offline, target, state, local)
            // The server may be reachable without this tab's host, and a result stays readable without either.
            if (handOffBlock(cloudState) == null || handOff.running || handOff.outcome != null) {
                HandOffButton(cloudState, handOff, Modifier.padding(12.dp)) { handOffOpen = true }
            }
            return@Column
        }
        loadError?.let { StatusMessage(it, Modifier.padding(horizontal = 12.dp, vertical = 4.dp), error = true) }
        failure?.let {
            StatusMessage(
                stringResource(R.string.overview_stop_failed, it),
                Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                error = true,
            )
        }
        val agents = data
        if (agents == null) {
            if (loadError == null) StatusMessage(
                stringResource(R.string.overview_agents_loading),
                Modifier.padding(12.dp),
            )
            HandOffButton(cloudState, handOff, Modifier.padding(12.dp)) { handOffOpen = true }
            return@Column
        }
        LazyColumn(
            contentPadding = PaddingValues(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            item { HandOffButton(cloudState, handOff) { handOffOpen = true } }
            item {
                val active = agents.running.count { it.state == "running" || it.state == "waiting" }
                OverviewSection(stringResource(R.string.overview_running_agents, active))
            }
            if (agents.running.isEmpty()) {
                item { StatusMessage(stringResource(R.string.overview_running_empty)) }
            }
            items(agents.running, key = { it.sessionId + "/" + it.agentId }) { agent ->
                RunningAgentCard(
                    agent = agent,
                    nowMs = nowMs,
                    stopping = (agent.sessionId to agent.agentId) in pending,
                    onStop = if (agent.canStop && (agent.state == "running" || agent.state == "waiting")) {
                        { confirming = agent }
                    } else {
                        null
                    },
                    onOpenSession = { if (visit != null) onOpenSession(agent.sessionId, visit) },
                    onOpenTree = { treeOf = agent.sessionId },
                )
            }
            item { OverviewSection(stringResource(R.string.overview_library, agents.library.size)) }
            if (target == OverviewTarget.Local) {
                item { OutlinedButton(onClick = onOpenUias) { Text(stringResource(R.string.overview_manage_uias)) } }
            } else if (selectable == false) {
                item { StatusMessage(stringResource(R.string.overview_activate_on_gateway)) }
            }
            if (agents.library.isEmpty()) {
                item { StatusMessage(stringResource(R.string.overview_library_empty)) }
            }
            items(libraryStartableFirst(agents.library, agents.startable), key = { it.source + "/" + it.name }) { def ->
                AgentDefCard(
                    def,
                    onStart = if (visit != null && def.name in agents.startable) ({ starting = visit to def }) else null,
                )
            }
        }
    }
}

@Composable
private fun OverviewSection(text: String) {
    Text(text, style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary)
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun RunningAgentCard(
    agent: OverviewAgent,
    nowMs: Long,
    stopping: Boolean,
    onStop: (() -> Unit)?,
    onOpenSession: () -> Unit,
    onOpenTree: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium, color = colors.surfaceVariant) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(agent.role, style = MaterialTheme.typography.titleSmall, color = colors.onSurface)
            Text(agent.model ?: stringResource(R.string.overview_default_model), style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant)
            val status = codeText(agentStateLabel(agent.state), agent.state) + (agent.currentTool?.let { " · $it" } ?: "")
            Text(
                status,
                style = MaterialTheme.typography.bodyMedium,
                color = when (agent.state) {
                    "failed" -> colors.error
                    "running" -> colors.primary
                    else -> colors.onSurfaceVariant
                },
            )
            Text(
                formatElapsed(agent.startedMs.toLong(), nowMs) + " · " + pluralStringResource(
                    R.plurals.overview_tool_calls,
                    agent.toolCalls.toInt(),
                    agent.toolCalls.toInt(),
                ),
                style = MaterialTheme.typography.bodySmall,
                color = colors.onSurfaceVariant,
            )
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = onOpenSession) { Text(stringResource(R.string.overview_open_session)) }
                TextButton(onClick = onOpenTree) { Text(stringResource(R.string.agent_tree_title)) }
                if (onStop != null) {
                    TextButton(onClick = onStop, enabled = !stopping) {
                        Text(
                            stringResource(if (stopping) R.string.overview_stopping else R.string.overview_stop_agent),
                            color = colors.error,
                        )
                    }
                }
            }
        }
    }
}

@Composable
private fun AgentDefCard(def: OverviewAgentDef, onStart: (() -> Unit)?) {
    val colors = MaterialTheme.colorScheme
    Surface(Modifier.fillMaxWidth(), shape = RoundedCornerShape(12.dp), color = colors.surfaceContainer) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                if (def.active) stringResource(R.string.overview_def_active, def.name) else def.name,
                style = MaterialTheme.typography.titleSmall,
                color = if (def.active) colors.primary else colors.onSurface,
            )
            val source = stringResource(
                if (def.source == "custom") R.string.overview_def_custom else R.string.overview_def_builtin,
            )
            val access = stringResource(
                if (def.readOnly) R.string.overview_def_read_only else R.string.overview_def_writes,
            )
            Text(
                "${def.role} · $source · $access",
                style = MaterialTheme.typography.labelSmall,
                color = colors.onSurfaceVariant,
            )
            def.model?.let {
                Text(stringResource(R.string.overview_def_model, it), style = MaterialTheme.typography.bodySmall)
            }
            def.description?.let {
                Text(it, style = MaterialTheme.typography.bodySmall, maxLines = 3, overflow = TextOverflow.Ellipsis)
            }
            if (onStart != null) {
                Button(onClick = onStart, modifier = Modifier.padding(top = 4.dp)) {
                    Text(stringResource(R.string.agent_start_chat))
                }
            }
        }
    }
}
