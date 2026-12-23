package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.channels.Channel
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileWatchChange as WatchChange
import uniffi.harw_mobile_ffi.MobileWatchEvent as WatchEvent
import uniffi.harw_mobile_ffi.MobileWatchPredicate as WatchPredicate
import uniffi.harw_mobile_ffi.MobileWatchRow as WatchRow
import uniffi.harw_mobile_ffi.MobileWatchStatus as WatchStatus
import uniffi.harw_mobile_ffi.MobileWatchesCommand as WatchesCommand
import uniffi.harw_mobile_ffi.MobileWatchesPage
import uniffi.harw_mobile_ffi.MobileWatchesResult as WatchesResult
import uniffi.harw_mobile_ffi.MonitorGap
import uniffi.harw_mobile_ffi.MonitorJob
import uniffi.harw_mobile_ffi.MonitorSession

private const val SelectedRefreshMs = 5_000L
private const val OtherRefreshMs = 15_000L

private fun MonitorFilter.label() = when (this) {
    MonitorFilter.All -> R.string.uia_monitor_filter_all
    MonitorFilter.Active -> R.string.uia_monitor_filter_active
    MonitorFilter.Waiting -> R.string.uia_monitor_filter_waiting
    MonitorFilter.Completed -> R.string.uia_monitor_filter_completed
    MonitorFilter.Stale -> R.string.uia_monitor_filter_stale
}

private fun MonitorGap.label() = when (this) {
    MonitorGap.SESSIONS_TRUNCATED -> R.string.uia_monitor_gap_sessions_truncated
    MonitorGap.LEGACY_SESSIONS -> R.string.uia_monitor_gap_legacy_sessions
    MonitorGap.JOBS_UNSUPPORTED -> R.string.uia_monitor_gap_jobs_unsupported
    MonitorGap.JOBS_UNAVAILABLE -> R.string.uia_monitor_gap_jobs_unavailable
    MonitorGap.JOBS_TRUNCATED -> R.string.uia_monitor_gap_jobs_truncated
}

/** The public parts of a saved server. */
private class MonitorServer(val label: String, val node: String, val key: String?)

/** One source as it is shown now. [node] is null for this phone. */
private class MonitorGroup(
    val key: String, val label: String, val node: String?, val server: Boolean,
    val state: MonitorSourceState, entry: MonitorEntry?, live: OverviewVisit?,
) {
    val current = state == MonitorSourceState.Current
    val snapshot = entry.visibleSnapshot(state)
    val rows = snapshot?.let(::monitorRows)
    val looseJobs = snapshot?.let(::monitorLooseJobs).orEmpty()
    /** Set only while the rows still belong to the live connection. */
    val visit = entry?.read?.visit?.takeIf { snapshot != null && it == live }
}

/** Reads one source in sequence, only on the visible page. A slow source never holds up another one. */
@Composable
private fun MonitorRefresh(
    connection: HarwConnection, visit: OverviewVisit?, intervalMs: Long, wake: Channel<Unit>, memory: MonitorMemory,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val interval by rememberUpdatedState(intervalMs)
    LaunchedEffect(connection, visit, memory, lifecycle) {
        if (visit == null) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            while (true) {
                connection.overviewCall(visit) { core, link -> core.monitorSnapshot(link) }
                    .onSuccess { memory.put(MonitorRead(visit, it, SystemClock.elapsedRealtime())) }
                    .onFailure { error -> monitorFailure(error)?.let { memory.put(MonitorFailure(visit, it)) } }
                withTimeoutOrNull(interval) { wake.receive() }
            }
        }
    }
}

/**
 * What runs now on this phone and on the selected server. Other saved servers are not contacted: they show
 * only what was read before. The page reads nothing while it is closed or paused.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun MonitorScreen(
    cloudState: WorkspaceState,
    cloud: HarwConnection,
    localState: WorkspaceState,
    local: HarwConnection,
    activeLocal: Boolean,
    memory: MonitorMemory,
    unlocked: () -> Boolean,
    onStartLocal: () -> Unit,
    onOpenSession: (sessionId: String, visit: OverviewVisit) -> Unit,
    onProtect: () -> Unit,
    onBack: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val entries by memory.entries.collectAsState()
    var filter by rememberSaveable { mutableStateOf(MonitorFilter.All) }
    val phoneVisit = remember(localState) { localState.overviewVisit() }
    val cloudVisit = remember(cloudState) { cloudState.overviewVisit() }
    val phoneInterval = if (activeLocal) SelectedRefreshMs else OtherRefreshMs
    val cloudInterval = if (activeLocal) OtherRefreshMs else SelectedRefreshMs
    val phoneWake = remember { Channel<Unit>(Channel.CONFLATED) }
    val cloudWake = remember { Channel<Unit>(Channel.CONFLATED) }
    val projectsWake = remember { Channel<Unit>(Channel.CONFLATED) }
    MonitorRefresh(local, phoneVisit, phoneInterval, phoneWake, memory)
    MonitorRefresh(cloud, cloudVisit, cloudInterval, cloudWake, memory)
    // Held only in memory and only for the live visit of the selected server.
    var projects by remember(cloudVisit) { mutableStateOf<WatchChoiceRead?>(null) }
    LaunchedEffect(cloud, cloudVisit, lifecycle) {
        val visit = cloudVisit ?: return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            // A list from before a pause is not offered again.
            projects = null
            while (true) {
                projects = cloud.readWatchProjects(visit)
                withTimeoutOrNull(OtherRefreshMs) { projectsWake.receive() }
            }
        }
    }

    var now by remember { mutableLongStateOf(SystemClock.elapsedRealtime()) }
    val phoneEntry = localState.monitorKey()?.let(entries::get)
    val cloudKey = remember(cloudState) { cloudState.monitorKey() }
    val cloudEntry = cloudKey?.let(entries::get)
    val phoneStatus by remember(localState, phoneEntry, phoneInterval) {
        derivedStateOf { monitorSourceState(localState, phoneEntry, now, phoneInterval) }
    }
    val cloudStatus by remember(cloudState, cloudEntry, cloudInterval) {
        derivedStateOf { monitorSourceState(cloudState, cloudEntry, now, cloudInterval) }
    }
    // Only a current answer can grow old.
    val ages = phoneStatus == MonitorSourceState.Current || cloudStatus == MonitorSourceState.Current
    LaunchedEffect(ages, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            now = SystemClock.elapsedRealtime()
            while (ages) {
                delay(1_000L)
                now = SystemClock.elapsedRealtime()
            }
        }
    }

    val catalog = cloudState.profileCatalog
    var saved by remember { mutableStateOf<Map<String, MonitorServer>>(emptyMap()) }
    LaunchedEffect(catalog, cloudState.deviceNodeId) {
        saved = withContext(Dispatchers.IO) {
            catalog.rows.mapNotNull { row ->
                runCatching { parseRememberedProfile(row) }.getOrNull()?.let { profile ->
                    row.id to MonitorServer(
                        serverProfileLabel(profile.label), row.worker?.node ?: profile.serverNodeId,
                        cloudState.monitorKey(row, profile),
                    )
                }
            }.toMap()
        }
    }
    val phoneLabel = stringResource(R.string.uia_monitor_this_phone)
    val savedLabel = stringResource(R.string.work_panel_profile_saved_fallback)
    val phone = remember(phoneStatus, phoneEntry, phoneVisit, phoneLabel) {
        MonitorGroup("phone", phoneLabel, null, server = false, phoneStatus, phoneEntry, phoneVisit)
    }
    val profile = cloudState.profile
    val server = remember(cloudStatus, cloudEntry, cloudVisit, profile, catalog, savedLabel) {
        if (profile == null && catalog.active == null) null
        else MonitorGroup(
            "server", profile?.let { serverProfileLabel(it.label) } ?: savedLabel,
            catalog.active?.worker?.node ?: profile?.serverNodeId, server = true, cloudStatus, cloudEntry, cloudVisit,
        )
    }
    val others = remember(catalog, saved, entries, savedLabel) {
        catalog.rows.filter { it.id != catalog.activeId }.map { row ->
            val known = saved[row.id]
            MonitorGroup(
                "saved:${row.id}", known?.label ?: savedLabel, row.worker?.node ?: known?.node, server = true,
                MonitorSourceState.NotConnected, known?.key?.let(entries::get), null,
            )
        }
    }

    val selections by cloud.personalUiaSelections.collectAsState()
    val receipts by cloud.personalUiaReceipts.collectAsState()
    val source = personalUiaSource(cloudState)
    val assistant = selections.selected
    var watching by remember { mutableStateOf<MonitorWatchTarget?>(null) }
    var watchNotice by remember { mutableStateOf<Int?>(null) }
    // The right is known only after the first check with this assistant.
    var watchRefused by remember(source, assistant?.slot, assistant?.reference) { mutableStateOf(false) }
    val watchHint = when {
        source == null || assistant == null -> R.string.uia_monitor_watch_no_assistant
        receipts.isNotEmpty() -> R.string.uia_management_pending
        watchRefused -> R.string.uia_monitor_watch_no_right
        else -> null
    }
    fun checkWatch(subject: MonitorWatchSubject, visit: OverviewVisit) {
        if (source == null || assistant == null || watchHint != null || watching != null || !unlocked()) return
        val target = MonitorWatchTarget(subject, visit, source, assistant, cloudState.workerProfile)
        if (!target.current(cloud)) return
        onProtect()
        watchNotice = null
        watching = target
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.uia_monitor_title), onBack = onBack) {
            TextButton(enabled = phoneVisit != null || cloudVisit != null, onClick = {
                phoneWake.trySend(Unit)
                cloudWake.trySend(Unit)
                projectsWake.trySend(Unit)
            }) { Text(stringResource(R.string.overview_refresh)) }
        }
        FlowRow(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 6.dp),
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            MonitorFilter.entries.forEach { item ->
                FilterChip(selected = item == filter, onClick = { filter = item }, label = { Text(stringResource(item.label())) })
            }
        }
        LazyColumn(
            Modifier.weight(1f).fillMaxWidth(),
            contentPadding = PaddingValues(12.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            monitorGroup(phone, filter, onOpenSession) {
                if (phone.state == MonitorSourceState.LocalStopped && localState.canStartLocalChatHost()) {
                    OutlinedButton(onClick = onStartLocal) { Text(stringResource(R.string.overview_start_local)) }
                }
            }
            if (server != null) {
                // Project entries are no chats: only the unfiltered current view has them.
                val offered = projects.takeIf {
                    server.visit != null && server.visit == cloudVisit && server.current && filter == MonitorFilter.All
                }
                val hasProjects = (offered as? WatchChoiceRead.Listed)?.rows?.isNotEmpty() == true
                monitorGroup(
                    server, filter, onOpenSession,
                    onWatch = if (watchHint == null) ({ session, visit ->
                        checkWatch(MonitorWatchSubject.Chat(session.sessionId, session.title), visit)
                    }) else null,
                ) {
                    watchNotice?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error) }
                    if (watchHint != null && server.visit != null && (!server.rows.isNullOrEmpty() || hasProjects)) {
                        Text(stringResource(watchHint), style = MaterialTheme.typography.bodySmall)
                    }
                }
                val visit = server.visit
                if (offered != null && visit != null) monitorProjects(
                    server.key, offered,
                    onWatch = if (watchHint == null) ({ checkWatch(it, visit) }) else null,
                )
            }
            others.forEach { monitorGroup(it, filter, onOpenSession) }
        }
    }

    val target = watching ?: return
    if (!target.current(cloud)) {
        LaunchedEffect(target) { if (watching === target) watching = null }
        return
    }
    key(target) {
        MonitorWatchDialog(
            target, cloud, unlocked,
            onRefused = { watchRefused = true },
            onUnconfirmed = { watchNotice = R.string.uia_management_unconfirmed },
            onClose = { if (watching === target) watching = null },
        )
    }
}

private fun LazyListScope.monitorGroup(
    group: MonitorGroup, filter: MonitorFilter,
    onOpenSession: (String, OverviewVisit) -> Unit,
    onWatch: ((MonitorSession, OverviewVisit) -> Unit)? = null,
    actions: @Composable () -> Unit = {},
) {
    val shown = group.rows.orEmpty().filter { filter.shows(it.bucket, group.current) }
    val jobs = group.looseJobs.filter { filter.shows(it.monitorBucket(), group.current) }
    item(key = "group:${group.key}") {
        Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            MonitorGroupHead(group)
            actions()
            // An unknown number of rows is not an empty list.
            if (monitorCount(group.rows, filter, group.current) == 0) {
                if (group.current && group.rows.isNullOrEmpty()) Text(stringResource(R.string.uia_monitor_no_sessions))
                else if (!group.rows.isNullOrEmpty()) Text(stringResource(R.string.uia_monitor_no_match))
            }
        }
    }
    items(shown, key = { "session:${group.key}:${it.session.sessionId}" }) { row ->
        val visit = group.visit
        MonitorRowCard(
            group, row,
            onOpen = visit?.let { { onOpenSession(row.session.sessionId, it) } },
            onWatch = if (visit != null && onWatch != null) ({ onWatch(row.session, visit) }) else null,
        )
    }
    if (jobs.isNotEmpty()) item(key = "jobs:${group.key}") {
        Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(stringResource(R.string.uia_monitor_jobs_without_chat), style = MaterialTheme.typography.titleSmall)
            if (!group.current) Text(stringResource(R.string.uia_monitor_last_known), style = MaterialTheme.typography.bodySmall)
            jobs.forEach { MonitorJobText(it) }
        }
    }
}

/** The projects of the selected server. Without such a list nothing is shown. */
private fun LazyListScope.monitorProjects(
    group: String, read: WatchChoiceRead, onWatch: ((MonitorWatchSubject) -> Unit)?,
) {
    when (read) {
        WatchChoiceRead.NoList -> Unit
        WatchChoiceRead.Failed -> item(key = "projects:$group") {
            Text(stringResource(R.string.uia_monitor_projects_unread), style = MaterialTheme.typography.bodySmall)
        }
        is WatchChoiceRead.Listed -> {
            if (read.rows.isEmpty() && !read.partial) return
            item(key = "projects:$group") {
                Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(2.dp)) {
                    Text(
                        stringResource(R.string.uia_monitor_projects),
                        Modifier.semantics { heading() }, style = MaterialTheme.typography.titleSmall,
                    )
                    if (read.partial) {
                        Text(stringResource(R.string.uia_watches_list_partial), style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
            items(read.rows, key = { "project:$group:${it.id}" }) { project ->
                val label = project.title.orEmpty()
                MonitorProjectCard(
                    label, project,
                    onWatch = onWatch?.let { { it(MonitorWatchSubject.Project(project.id, label)) } },
                )
            }
        }
    }
}

@Composable
private fun MonitorProjectCard(label: String, project: WatchChoice, onWatch: (() -> Unit)?) {
    Surface(
        Modifier.fillMaxWidth(), shape = RoundedCornerShape(12.dp), color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(label, style = MaterialTheme.typography.titleSmall, maxLines = 2, overflow = TextOverflow.Ellipsis)
            project.hint?.let {
                Text(it, style = MaterialTheme.typography.bodySmall, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            val chats = project.chats
            val active = project.active
            if (chats != null && active != null) {
                Text(stringResource(R.string.uia_monitor_project_chats, chats.toString(), active.toString()))
            }
            if (onWatch != null) TextButton(onClick = onWatch) { Text(stringResource(R.string.uia_monitor_watch_check)) }
        }
    }
}

@Composable
private fun monitorStamp(ms: ULong): String = formatStamp(ms.toLong(), LocalConfiguration.current.locales[0])

@Composable
private fun MonitorGroupHead(group: MonitorGroup) {
    val small = MaterialTheme.typography.bodySmall
    val snapshot = group.snapshot
    Text(group.label, Modifier.padding(top = 8.dp).semantics { heading() }, style = MaterialTheme.typography.titleMedium)
    group.node?.let { Text(stringResource(R.string.uia_monitor_node, it), style = small) }
    Text(when (group.state) {
        MonitorSourceState.Loading -> stringResource(R.string.uia_monitor_state_loading)
        MonitorSourceState.Current -> stringResource(R.string.uia_monitor_state_current)
        MonitorSourceState.Stale -> snapshot?.let { stringResource(R.string.uia_monitor_state_stale, monitorStamp(it.checkedMs)) }
            ?: stringResource(R.string.uia_monitor_state_loading)
        MonitorSourceState.Unreachable -> stringResource(R.string.uia_monitor_state_unreachable)
        MonitorSourceState.NotAuthorized -> stringResource(R.string.uia_monitor_state_not_authorized)
        MonitorSourceState.NotConnected -> stringResource(R.string.uia_monitor_state_not_connected)
        MonitorSourceState.LocalStopped -> stringResource(R.string.uia_monitor_state_local_stopped)
    })
    if (snapshot == null) {
        if (group.state != MonitorSourceState.Loading && group.state != MonitorSourceState.NotAuthorized) {
            Text(stringResource(R.string.uia_monitor_never_verified), style = small)
        }
        return
    }
    if (group.state != MonitorSourceState.Stale) {
        Text(stringResource(R.string.uia_monitor_last_verified, monitorStamp(snapshot.checkedMs)), style = small)
    }
    snapshot.gaps.forEach { Text(stringResource(it.label()), style = small) }
    if (snapshot.jobs == null) Text(stringResource(R.string.uia_monitor_jobs_unknown), style = small)
    if (group.visit == null && !group.rows.isNullOrEmpty()) {
        Text(stringResource(R.string.uia_monitor_open_needs_connection), style = small)
    }
}

@Composable
private fun MonitorJobText(job: MonitorJob) {
    val state = stringResource(jobStateLabel(job.state) ?: R.string.uia_monitor_job_state_unknown)
    Text(stringResource(R.string.uia_monitor_job, job.kind, state), style = MaterialTheme.typography.bodySmall)
}

/** Without [onOpen] the row belongs to no live connection and cannot be opened. */
@Composable
private fun MonitorRowCard(group: MonitorGroup, row: MonitorRow, onOpen: (() -> Unit)?, onWatch: (() -> Unit)?) {
    val session = row.session
    val small = MaterialTheme.typography.bodySmall
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    Surface(
        Modifier.fillMaxWidth().then(if (onOpen == null) Modifier else Modifier.clickable(onClick = onOpen)),
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
            Text(
                session.title?.takeIf(String::isNotBlank) ?: stringResource(R.string.uia_monitor_untitled),
                style = MaterialTheme.typography.titleSmall, maxLines = 2, overflow = TextOverflow.Ellipsis,
            )
            if (!group.current) Text(stringResource(R.string.uia_monitor_last_known), style = small, color = quiet)
            Text(stringResource(homeStateLabel(session.state)))
            if (row.needsApproval) {
                Text(stringResource(R.string.uia_monitor_needs_approval), color = MaterialTheme.colorScheme.primary)
            }
            row.jobs.forEach { MonitorJobText(it) }
            Text(
                if (group.server) stringResource(R.string.uia_monitor_profile, group.label) else group.label,
                style = small, color = quiet,
            )
            group.node?.let { Text(stringResource(R.string.uia_monitor_node, it), style = small, color = quiet) }
            session.model?.let { Text(it, style = small, color = quiet) }
            group.snapshot?.let {
                Text(stringResource(R.string.uia_monitor_last_verified, monitorStamp(it.checkedMs)), style = small, color = quiet)
            }
            if (onWatch != null) TextButton(onClick = onWatch) { Text(stringResource(R.string.uia_monitor_watch_check)) }
        }
    }
}

// ---------------------------------------------------------------------------
// Watch of the selected assistant
// ---------------------------------------------------------------------------

private const val MonitorWatchSeconds = 7 * 86_400
/** The host keeps at most 32 watches, 16 on a page. */
private const val MonitorWatchPages = 4

/** One chat or project of the live server and the assistant that was selected at the tap. */
private class MonitorWatchTarget(
    val subject: MonitorWatchSubject, private val visit: OverviewVisit,
    val source: PersonalUiaSource, val entry: PersonalUiaEntry, worker: Boolean,
) {
    // Without a node the coordinator is meant. A worker is named, so the host refuses it instead of guessing.
    private val node = source.profile.serverNodeId.takeIf { worker }

    fun current(cloud: HarwConnection): Boolean {
        val selected = cloud.personalUiaSelections.value.selected
        return cloud.state.value.overviewVisit() == visit && cloud.personalUiaActivityCurrent(source, entry) &&
            selected?.reference === entry.reference && cloud.personalUiaReceipts.value.isEmpty()
    }

    fun watchedBy(row: WatchRow): Boolean =
        row.status == WatchStatus.ACTIVE && subject.isWatched(row.source, source.profile.serverNodeId)

    fun create() = WatchesCommand.Create(
        subject.source(node),
        WatchPredicate.Events(listOf(WatchEvent.WAITING, WatchEvent.COMPLETED, WatchEvent.FAILED)),
        MonitorWatchSeconds.toUInt(), 1u.toUShort(),
    )
}

/** One answer with the time before its read. It owns the review of the next step. */
private class MonitorWatchPage(val reply: MobileWatchesPage, private val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun close() { reply.review?.close() }
}

private sealed class WatchStep(val page: MonitorWatchPage? = null) {
    class Busy(val writing: Boolean) : WatchStep()
    /** The search is complete. Without [index] no watch exists. The index counts only on this page. */
    class Listed(page: MonitorWatchPage, val index: Int?, val writable: Boolean) : WatchStep(page)
    class Review(page: MonitorWatchPage, val result: WatchesResult.Review) : WatchStep(page)
    class Note(@StringRes vararg val text: Int) : WatchStep()
}

private class MonitorWatchWindow {
    var access: PersonalUiaAccess? = null
    var name by mutableStateOf<String?>(null)
    var step by mutableStateOf<WatchStep>(WatchStep.Busy(writing = false))
        private set
    private var ended = false

    fun show(next: WatchStep) {
        if (ended) next.page?.close() else step = next
    }

    /** Takes over the visit, or ends it at once if the dialog is already gone. */
    fun accept(opened: PersonalUiaAccess): Boolean {
        if (ended) opened.retire() else access = opened
        return !ended
    }

    /** True if a sent change has no answer yet. */
    fun end(): Boolean {
        if (ended) return false
        ended = true
        step.page?.close()
        access?.retire()
        access = null
        return (step as? WatchStep.Busy)?.writing == true
    }
}

/** Reads the pages up to the first match. A search that did not finish stays unknown. */
private suspend fun findWatch(access: PersonalUiaAccess, target: MonitorWatchTarget, onRefused: () -> Unit): WatchStep {
    var before: MonitorWatchPage? = null
    try {
        for (round in 0 until MonitorWatchPages) {
            val started = SystemClock.elapsedRealtime()
            val command = if (before == null) WatchesCommand.Load else WatchesCommand.Next
            val reply = access.watches(target.entry, command, before?.reply?.review)
            before?.close()
            before = null
            if (reply == null) break
            val page = MonitorWatchPage(reply, started)
            before = page
            when (reply.status) {
                Status.READY -> Unit
                Status.DENIED -> {
                    onRefused()
                    return WatchStep.Note(R.string.uia_monitor_watch_unknown, R.string.uia_monitor_watch_no_right)
                }
                Status.UNSUPPORTED ->
                    return WatchStep.Note(R.string.uia_monitor_watch_unknown, R.string.uia_watches_unsupported)
                else -> break
            }
            val list = reply.result as? WatchesResult.Watches ?: break
            val index = list.rows.indexOfFirst(target::watchedBy)
            if (index >= 0 || !list.more) {
                before = null
                return WatchStep.Listed(page, index.takeIf { it >= 0 }, list.writable)
            }
        }
        return WatchStep.Note(R.string.uia_monitor_watch_unknown)
    } finally {
        before?.close()
    }
}

/** The step after a change or its preview. Only an answer that rules out an effect says so. */
private fun watchAnswer(reply: MobileWatchesPage?, started: Long, writing: Boolean): WatchStep {
    val unread = WatchStep.Note(
        if (writing) R.string.uia_management_unconfirmed else R.string.uia_management_unavailable,
    )
    if (reply == null) return unread
    return when (reply.status) {
        Status.READY -> when (val result = reply.result) {
            is WatchesResult.Review ->
                if (writing || reply.review == null) unread else WatchStep.Review(MonitorWatchPage(reply, started), result)
            is WatchesResult.Created -> WatchStep.Note(R.string.uia_watches_created)
            WatchesResult.Removed -> WatchStep.Note(R.string.uia_watches_removed)
            WatchesResult.LimitReached -> WatchStep.Note(R.string.uia_watches_limit)
            WatchesResult.Conflict -> WatchStep.Note(R.string.uia_watches_conflict)
            WatchesResult.Protected -> WatchStep.Note(R.string.uia_watches_protected)
            is WatchesResult.Watches, null -> unread
        }
        // These answers come before any effect.
        Status.REFRESH_REQUIRED -> WatchStep.Note(R.string.uia_watches_expired)
        Status.DENIED -> WatchStep.Note(R.string.uia_watches_denied)
        Status.UNSUPPORTED -> WatchStep.Note(R.string.uia_watches_unsupported)
        else -> unread
    }
}

/** Shows, creates or ends the watch of one chat or project. A change is sent once and never repeated. No saved state. */
@Composable
private fun MonitorWatchDialog(
    target: MonitorWatchTarget, cloud: HarwConnection, unlocked: () -> Boolean,
    onRefused: () -> Unit, onUnconfirmed: () -> Unit, onClose: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val window = remember { MonitorWatchWindow() }
    val refused by rememberUpdatedState(onRefused)
    val unconfirmed by rememberUpdatedState(onUnconfirmed)
    val close by rememberUpdatedState(onClose)
    fun live() = lifecycle.currentState == Lifecycle.State.RESUMED && unlocked() && target.current(cloud)

    DisposableEffect(window, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                if (window.end()) unconfirmed()
                close()
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            if (window.end()) unconfirmed()
        }
    }
    LaunchedEffect(window) {
        val unknown = WatchStep.Note(R.string.uia_monitor_watch_unknown)
        try {
            val access = cloud.reopenPersonalUiaVisit(target.source, target.entry)
            if (access == null) {
                window.show(unknown)
                return@LaunchedEffect
            }
            if (!window.accept(access)) return@LaunchedEffect
            val name = access.presentation()?.displayName
            when {
                name == null || !live() -> window.show(unknown)
                MobilePersonalUiaFunction.WATCHES !in access.offeredFunctions() -> {
                    refused()
                    window.show(WatchStep.Note(R.string.uia_monitor_watch_no_right))
                }
                else -> {
                    window.name = name
                    window.show(findWatch(access, target, refused))
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            window.show(unknown)
        }
    }

    val step = window.step
    LaunchedEffect(step) {
        val page = step.page ?: return@LaunchedEffect
        delay(page.remaining())
        if (window.step === step) {
            page.close()
            window.show(WatchStep.Note(R.string.uia_watches_expired))
        }
    }

    // Each step uses the review of the shown page once. The buttons are gone before the call starts.
    fun send(command: WatchesCommand) {
        val access = window.access ?: return
        val page = step.page ?: return
        val review = page.reply.review ?: return
        if (window.step !== step || !live() || page.remaining() == 0L) return
        val writing = command == WatchesCommand.Confirm
        window.show(WatchStep.Busy(writing))
        val started = SystemClock.elapsedRealtime()
        jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: MobileWatchesPage? = null
            try {
                val reply = access.watches(target.entry, command, review)
                pending = reply
                ensureActive()
                val next = watchAnswer(reply, started, writing)
                if (next.page != null) pending = null
                window.show(next)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                window.show(watchAnswer(null, started, writing))
            } finally {
                pending?.review?.close()
                page.close()
            }
        }
    }

    val writing = (step as? WatchStep.Busy)?.writing == true
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        AlertDialog(
            onDismissRequest = { if (!writing) onClose() },
            properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
            title = {
                Text(stringResource(if (step is WatchStep.Review) R.string.uia_watches_review_title else R.string.uia_watches_title))
            },
            text = {
                // The dialog installs its own registry. Nothing of this visit may reach it.
                CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                    Column(
                        Modifier.verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        window.name?.let { Text(it, style = MaterialTheme.typography.titleMedium) }
                        val subject = target.subject
                        Text(when (subject) {
                            is MonitorWatchSubject.Chat ->
                                subject.title?.takeIf(String::isNotBlank) ?: stringResource(R.string.uia_monitor_untitled)
                            is MonitorWatchSubject.Project -> subject.label
                        })
                        when (step) {
                            is WatchStep.Busy ->
                                Text(stringResource(if (step.writing) R.string.uia_notes_writing else R.string.uia_management_check))
                            is WatchStep.Listed -> {
                                val project = subject is MonitorWatchSubject.Project
                                Text(stringResource(when {
                                    step.index != null && project -> R.string.uia_monitor_watch_project_exists
                                    step.index != null -> R.string.uia_monitor_watch_exists
                                    project -> R.string.uia_monitor_watch_project_none
                                    else -> R.string.uia_monitor_watch_none
                                }))
                                Text(stringResource(
                                    if (step.writable) R.string.uia_watches_explained else R.string.uia_watches_read_only,
                                ))
                            }
                            is WatchStep.Review -> MonitorWatchReview(step.result)
                            is WatchStep.Note -> step.text.forEach { Text(stringResource(it)) }
                        }
                    }
                }
            },
            confirmButton = {
                when (step) {
                    is WatchStep.Listed -> if (step.writable) TextButton(onClick = {
                        send(step.index?.let { WatchesCommand.Remove(it.toUInt()) } ?: target.create())
                    }) {
                        Text(stringResource(when {
                            step.index != null -> R.string.uia_monitor_unwatch
                            target.subject is MonitorWatchSubject.Project -> R.string.uia_monitor_watch_project
                            else -> R.string.uia_monitor_watch
                        }))
                    }
                    is WatchStep.Review -> TextButton(onClick = { send(WatchesCommand.Confirm) }) {
                        Text(stringResource(R.string.uia_watches_confirm))
                    }
                    is WatchStep.Busy, is WatchStep.Note -> Unit
                }
            },
            dismissButton = {
                TextButton(enabled = !writing, onClick = onClose) {
                    Text(stringResource(if (step is WatchStep.Review) R.string.common_cancel else R.string.review_close))
                }
            },
        )
    }
}

/** The change in words, from the answer of the core and not from the tap. */
@Composable
private fun MonitorWatchReview(review: WatchesResult.Review) {
    val (title, predicate, end) = when (val change = review.change) {
        is WatchChange.Create ->
            Triple(R.string.uia_watches_change_create, change.predicate, change.expiresAt to change.maxEvents)
        is WatchChange.Remove ->
            Triple(R.string.uia_watches_change_remove, change.row.predicate, change.row.expiresAt to change.row.maxEvents)
    }
    val (expiresAt, maxEvents) = end
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
    review.label?.let { Text(it) }
    when (predicate) {
        is WatchPredicate.Events -> {
            val events = predicate.on.map { stringResource(it.monitorLabel()) }
            Text(stringResource(R.string.uia_watches_reports, events.joinToString(", ")))
        }
        is WatchPredicate.Change -> Text(stringResource(R.string.uia_watches_mode_change))
    }
    expiresAt?.let { Text(stringResource(R.string.uia_watches_ends, personalUiaTimestamp(it))) }
    maxEvents?.let {
        Text(
            if (it.toInt() == 1) stringResource(R.string.uia_watches_once)
            else stringResource(R.string.uia_watches_max_events, it.toString()),
        )
    }
    if (expiresAt == null && maxEvents == null) Text(stringResource(R.string.uia_watches_endless))
}

private fun WatchEvent.monitorLabel() = when (this) {
    WatchEvent.WAITING -> R.string.uia_watches_event_waiting
    WatchEvent.COMPLETED -> R.string.uia_watches_event_completed
    WatchEvent.FAILED -> R.string.uia_watches_event_failed
    WatchEvent.BLOCKED -> R.string.uia_watches_event_blocked
    WatchEvent.STALE -> R.string.uia_watches_event_stale
    WatchEvent.UNREACHABLE -> R.string.uia_watches_event_unreachable
    WatchEvent.AVAILABLE -> R.string.uia_watches_event_available
}
