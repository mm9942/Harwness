package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.FolderOpen
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobileAssistantProjectRefusal as ProjectRefusal
import uniffi.harw_mobile_ffi.MobileAssistantProjectRow as ProjectRow
import uniffi.harw_mobile_ffi.MobileAssistantProjectsCommand as ProjectsCommand
import uniffi.harw_mobile_ffi.MobileAssistantProjectsPage as ProjectsPage
import uniffi.harw_mobile_ffi.MobileAssistantProjectsResult as ProjectsResult
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileProjectMemorySettings
import uniffi.harw_mobile_ffi.MobileProjectMemoryState as ProjectState

private const val ProjectsReadMillis = 20_000L
private const val ProjectsReadAttempts = 3

/** What the last answer of the host said about the project of a conversation. */
internal class PersonalUiaProject(
    val projectId: String,
    val revision: ULong,
    val state: ProjectState,
    /** Null means not known, never off. */
    val settings: MobileProjectMemorySettings?,
)

@StringRes
private fun ProjectState.label(): Int = when (this) {
    ProjectState.ISOLATED -> R.string.uia_projects_own
    ProjectState.LOCKED -> R.string.uia_projects_locked
    ProjectState.DELETING -> R.string.uia_projects_deleting
    ProjectState.DELETED -> R.string.uia_projects_deleted
    ProjectState.UNAVAILABLE -> R.string.uia_projects_unavailable
    // The list never names a project with normal memory.
    ProjectState.ORDINARY, ProjectState.UNKNOWN -> R.string.uia_projects_unknown
}

/** State first, then what its conversation may read besides its own memory. */
internal fun personalUiaProjectLabels(state: ProjectState, settings: MobileProjectMemorySettings?): List<Int> {
    val reads = settings.takeIf { state == ProjectState.ISOLATED }
    return listOfNotNull(
        state.label(),
        R.string.uia_projects_reads_general.takeIf { reads?.readGeneral == true },
        R.string.uia_projects_reads_projects.takeIf { reads?.readProjects == true },
    )
}

/** A project takes messages only in the one state the host verified for it. */
internal fun personalUiaThreadWritable(thread: PersonalUiaThread?): Boolean =
    !isPersonalUiaProjectThread(thread?.id) || thread?.project?.state == ProjectState.ISOLATED

/** Going from project to project keeps the conversation before the first one. */
internal fun personalUiaProjectBack(current: PersonalUiaThread?): PersonalUiaThread? =
    if (isPersonalUiaProjectThread(current?.id)) current?.back else current

internal fun personalUiaProjectThread(row: ProjectRow, back: PersonalUiaThread?): PersonalUiaThread = PersonalUiaThread(
    row.thread, row.label.takeIf(String::isNotBlank),
    PersonalUiaProject(row.projectId, row.revision, row.state, row.settings), back,
)

/** Only exactly the project that the button named may start again. */
internal fun personalUiaProjectStarts(row: ProjectRow, revision: ULong): Boolean =
    row.state == ProjectState.DELETED && row.revision == revision

@StringRes
private fun ProjectRefusal.label(): Int = when (this) {
    ProjectRefusal.UNKNOWN -> R.string.uia_projects_gone
    ProjectRefusal.LOCKED -> R.string.uia_projects_refused_locked
    ProjectRefusal.DELETING -> R.string.uia_projects_refused_deleting
    ProjectRefusal.DELETED -> R.string.uia_projects_refused_deleted
    ProjectRefusal.UNAVAILABLE -> R.string.uia_projects_refused_unavailable
    ProjectRefusal.TOO_MANY -> R.string.uia_projects_refused_too_many
}

/** What one visit knows about the projects of its assistant. */
internal class PersonalUiaProjectsState {
    /** Null until the host answered a list. */
    var supported by mutableStateOf<Boolean?>(null)
    /** Whether this device may open and change. Null while unknown. */
    var writable by mutableStateOf<Boolean?>(null)
    /** The read without a window that is running. */
    var reading by mutableStateOf<Any?>(null)
    /** The conversation whose project the last list did not name. */
    var gone by mutableStateOf<String?>(null)
    var revision by mutableIntStateOf(0)
        private set
    internal var opener: ((String) -> Boolean)? = null

    /** The state of the shown project may have changed. */
    fun refresh() { revision++ }

    /** Opens a new project. False means that nothing was started. */
    fun request(projectId: String): Boolean = opener?.invoke(projectId) == true
}

private class ProjectsReply(val page: ProjectsPage, val started: Long)

/** Reads the list. It changes nothing and may be repeated. Null leaves everything as it was known. */
private suspend fun readPersonalUiaProjects(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, attempts: Int,
): ProjectsReply? {
    var failed = 0
    while (true) {
        val started = SystemClock.elapsedRealtime()
        val page = try {
            access.assistantProjects(entry, ProjectsCommand.Load)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        // Other panels share this connection.
        val busy = page?.status == Status.BUSY
        if (page != null && !busy && page.status != Status.UNAVAILABLE) return ProjectsReply(page, started)
        if (!busy && ++failed >= attempts) return null
        delay(if (busy) 500L else 2_000L)
    }
}

private class ProjectsList(
    val rows: List<ProjectRow>, val writable: Boolean, private val validForMillis: ULong, private val started: Long,
) {
    fun remaining() = remainingPersonalUiaGrant(started, validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
}

private enum class ProjectsPhase { Reading, Opening, Starting }

private class ProjectsWindow {
    var list by mutableStateOf<ProjectsList?>(null)
    var running by mutableStateOf<Job?>(null)
    var phase by mutableStateOf(ProjectsPhase.Reading)
    var notice by mutableStateOf<Int?>(null)
}

/** What a window does by itself once its first list is there. */
private sealed interface ProjectsGoal {
    class Open(val projectId: String) : ProjectsGoal
    class Start(val projectId: String, val revision: ULong) : ProjectsGoal
}

/**
 * The projects of a server assistant, always visible above the messages. It shows nothing until the host
 * answered a list. Only a tap opens or starts a project, and an unclear start is never sent again.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun PersonalUiaProjectsBar(
    access: PersonalUiaAccess,
    entry: PersonalUiaEntry,
    projects: PersonalUiaProjectsState,
    threads: PersonalUiaThreads,
    memory: PersonalUiaThreadMemory,
    /** The first page of the shown conversation was decided, so a read disturbs nothing. */
    settled: () -> Boolean,
    idle: () -> Boolean,
    current: () -> Boolean,
    canSwitch: () -> Boolean,
    onProtect: () -> Unit,
    onRetire: (Int) -> Unit,
    onOpen: (PersonalUiaThread?) -> Unit,
    /** The shown project takes messages again. */
    onWritable: () -> Unit,
    /** Null when this connection cannot create projects or change their settings. */
    onNew: (() -> Unit)?,
    onSettings: ((projectId: String, label: String) -> Unit)?,
) {
    val nowSettled by rememberUpdatedState(settled)
    val nowIdle by rememberUpdatedState(idle)
    val nowCurrent by rememberUpdatedState(current)
    val maySwitch by rememberUpdatedState(canSwitch)
    val protect by rememberUpdatedState(onProtect)
    val retire by rememberUpdatedState(onRetire)
    val open by rememberUpdatedState(onOpen)
    val writable by rememberUpdatedState(onWritable)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<ProjectsWindow?>(null) }
    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.list = null
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        fun leave() {
            // Its answer is lost with the window.
            if (active?.phase == ProjectsPhase.Starting) memory.storeUnclearStart(entry.slot)
            close()
        }
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) leave() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            projects.opener = null
            leave()
        }
    }

    /** The same conversation with a new state of its project. Its text stays where it is. */
    fun show(thread: PersonalUiaThread) {
        val before = threads.current
        if (before?.id != thread.id) return
        threads.current = thread
        memory.store(entry.slot, thread)
        if (!personalUiaThreadWritable(before) && personalUiaThreadWritable(thread)) writable()
    }

    fun support(on: Boolean) {
        projects.supported = on
        memory.storeProjects(entry.slot, on)
    }

    /** What an answered list says about the host and about the shown project. */
    fun learn(page: ProjectsPage) {
        when (page.status) {
            Status.READY -> {
                support(true)
                projects.writable = page.writable
                val rows = (page.result as? ProjectsResult.View)?.rows ?: return
                val shown = threads.current?.takeIf { isPersonalUiaProjectThread(it.id) } ?: return
                val row = rows.firstOrNull { it.thread == shown.id }
                projects.gone = shown.id.takeIf { row == null }
                show(
                    if (row != null) personalUiaProjectThread(row, shown.back)
                    else PersonalUiaThread(shown.id, shown.name, back = shown.back),
                )
            }
            Status.UNSUPPORTED, Status.DENIED -> support(false)
            else -> Unit
        }
    }

    fun step(window: ProjectsWindow, work: suspend () -> Unit) {
        if (active !== window || window.running != null || !nowCurrent() || !nowIdle()) return
        window.notice = null
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                work()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) {
                    if (window.phase == ProjectsPhase.Starting) {
                        memory.storeUnclearStart(entry.slot)
                        window.list = null
                    }
                    window.notice = when (window.phase) {
                        ProjectsPhase.Reading -> R.string.uia_management_unavailable
                        ProjectsPhase.Opening -> R.string.uia_projects_open_unclear
                        ProjectsPhase.Starting -> R.string.uia_projects_unconfirmed
                    }
                }
            } finally {
                window.phase = ProjectsPhase.Reading
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    suspend fun read(window: ProjectsWindow) {
        window.phase = ProjectsPhase.Reading
        window.list = null
        val reply = withTimeoutOrNull(ProjectsReadMillis) { readPersonalUiaProjects(access, entry, attempts = 1) }
        currentCoroutineContext().ensureActive()
        if (active !== window || !nowCurrent()) return
        if (reply == null) {
            window.notice = R.string.uia_management_unavailable
            return
        }
        val page = reply.page
        learn(page)
        when (val status = page.status) {
            Status.READY -> when (val result = page.result) {
                is ProjectsResult.View -> {
                    val list = ProjectsList(result.rows, page.writable, page.validForMillis, reply.started)
                    if (list.live()) {
                        // The owner now sees what an unclear start led to.
                        memory.clearUnclearStart(entry.slot)
                        window.list = list
                    } else window.notice = R.string.uia_threads_expired
                }
                is ProjectsResult.Refused -> window.notice = result.reason.label()
                else -> window.notice = R.string.uia_management_unavailable
            }
            Status.UNSUPPORTED, Status.DENIED -> close()
            Status.REVOKED, Status.REFRESH_REQUIRED -> {
                close()
                retire(managementNotice(status, null))
            }
            else -> window.notice = managementNotice(status, null)
        }
    }

    /** Says why nothing happened, next to the list as it is now. */
    suspend fun reread(window: ProjectsWindow, @StringRes why: Int) {
        read(window)
        if (active === window) window.notice = why
    }

    fun navigate(window: ProjectsWindow, row: ProjectRow) {
        if (!maySwitch()) {
            window.notice = R.string.uia_threads_busy
            return
        }
        val shown = threads.current
        close()
        projects.gone = null
        // The switch does nothing for the conversation that is already shown.
        if (shown?.id == row.thread) show(personalUiaProjectThread(row, shown.back))
        else open(personalUiaProjectThread(row, personalUiaProjectBack(shown)))
    }

    /** The host allows the same request again, but only a tap repeats it. */
    suspend fun openProject(window: ProjectsWindow, row: ProjectRow) {
        window.phase = ProjectsPhase.Opening
        val page = access.assistantProjects(entry, ProjectsCommand.Open(row.projectId))
        currentCoroutineContext().ensureActive()
        if (active !== window || !nowCurrent()) return
        if (page == null) {
            window.notice = R.string.uia_projects_open_unclear
            return
        }
        when (val status = page.status) {
            Status.READY -> when (val result = page.result) {
                is ProjectsResult.Opened -> navigate(window, result.row)
                is ProjectsResult.Refused -> reread(window, result.reason.label())
                ProjectsResult.Changed -> reread(window, R.string.uia_projects_changed)
                ProjectsResult.Protected -> reread(window, R.string.uia_projects_read_only)
                is ProjectsResult.View, is ProjectsResult.Started, null ->
                    window.notice = R.string.uia_projects_open_unclear
            }
            Status.UNCONFIRMED, Status.APPLIED, Status.UNAVAILABLE ->
                window.notice = R.string.uia_projects_open_unclear
            Status.REFRESH_REQUIRED, Status.REVOKED -> {
                window.list = null
                window.notice = R.string.uia_threads_expired
            }
            else -> window.notice = managementNotice(status, null)
        }
    }

    /** Sent once. Without a clear answer only a new list may follow. */
    suspend fun startEmpty(window: ProjectsWindow, row: ProjectRow) {
        window.phase = ProjectsPhase.Starting
        val page = access.assistantProjects(entry, ProjectsCommand.StartEmpty(row.projectId, row.revision))
        currentCoroutineContext().ensureActive()
        if (active !== window) return
        fun unclear() {
            // The visit often ends together with a lost answer, and then the window goes too.
            memory.storeUnclearStart(entry.slot)
            window.list = null
            window.notice = R.string.uia_projects_unconfirmed
        }
        if (page == null) {
            unclear()
            return
        }
        when (val status = page.status) {
            Status.READY -> when (val result = page.result) {
                is ProjectsResult.Started -> {
                    // Its rows name the revision before the start.
                    window.list = null
                    openProject(window, result.row)
                }
                ProjectsResult.Changed -> reread(window, R.string.uia_projects_changed)
                is ProjectsResult.Refused -> reread(window, result.reason.label())
                ProjectsResult.Protected -> reread(window, R.string.uia_projects_read_only)
                is ProjectsResult.View, is ProjectsResult.Opened, null -> unclear()
            }
            Status.UNCONFIRMED, Status.APPLIED -> unclear()
            // These came before any effect.
            Status.REFRESH_REQUIRED -> {
                window.list = null
                window.notice = R.string.uia_threads_expired
            }
            else -> window.notice = managementNotice(status, null)
        }
    }

    suspend fun pursue(window: ProjectsWindow, goal: ProjectsGoal) {
        val list = window.list ?: return
        when (goal) {
            is ProjectsGoal.Open -> {
                val row = list.rows.firstOrNull { it.projectId == goal.projectId }
                if (row == null) window.notice = R.string.uia_projects_gone
                else if (list.writable && row.state == ProjectState.ISOLATED) openProject(window, row)
            }
            is ProjectsGoal.Start -> {
                val row = list.rows.firstOrNull { it.projectId == goal.projectId }
                if (row == null || !personalUiaProjectStarts(row, goal.revision)) {
                    window.notice = R.string.uia_projects_changed
                } else if (list.writable) startEmpty(window, row)
            }
        }
    }

    /** False means that no window was opened. */
    fun begin(goal: ProjectsGoal?): Boolean {
        if (active != null || !nowCurrent() || !nowIdle()) return false
        protect()
        val window = ProjectsWindow()
        active = window
        step(window) {
            read(window)
            if (goal != null && active === window && nowCurrent()) pursue(window, goal)
        }
        return true
    }

    val offered = MobilePersonalUiaFunction.PROJECTS in access.offeredFunctions()
    val shown = threads.current?.takeIf { isPersonalUiaProjectThread(it.id) }
    val supported = projects.supported ?: memory.projects(entry.slot)
    LaunchedEffect(access, entry.slot, entry.reference, threads.current?.id, projects.revision, offered) {
        val inProject = isPersonalUiaProjectThread(threads.current?.id)
        // Without a project one answer says enough.
        if (!offered || (!inProject && (projects.supported ?: memory.projects(entry.slot)) != null)) return@LaunchedEffect
        awaitState { nowSettled() && active == null }
        if (!nowCurrent()) return@LaunchedEffect
        val mark = Any()
        projects.reading = mark
        val reply = try {
            withTimeoutOrNull(ProjectsReadMillis) { readPersonalUiaProjects(access, entry, ProjectsReadAttempts) }
        } finally {
            if (projects.reading === mark) projects.reading = null
        }
        // Only an opened window tells the owner about a failed read.
        if (reply != null && nowCurrent()) learn(reply.page)
    }
    val ready = offered && supported == true
    SideEffect {
        projects.opener = if (ready) ({ projectId: String -> begin(ProjectsGoal.Open(projectId)) }) else null
    }
    // A project conversation always keeps its way out.
    if (!ready && shown == null) return

    val enabled = idle() && active == null
    Column(
        Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 4.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        val project = shown?.project
        if (ready && memory.startUnclear(entry.slot)) {
            Text(
                stringResource(R.string.uia_projects_unconfirmed),
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
        }
        if (shown != null) {
            val labels = project?.let { personalUiaProjectLabels(it.state, it.settings) }.orEmpty()
            if (labels.isNotEmpty()) {
                Text(labels.map { stringResource(it) }.joinToString(" · "), style = MaterialTheme.typography.labelLarge)
            }
            val note = when (project?.state) {
                ProjectState.ISOLATED, ProjectState.DELETING, ProjectState.UNAVAILABLE -> null
                ProjectState.LOCKED -> R.string.uia_projects_locked_here
                ProjectState.DELETED -> R.string.uia_projects_deleted_read
                null, ProjectState.ORDINARY, ProjectState.UNKNOWN -> when {
                    projects.gone == shown.id -> R.string.uia_projects_gone
                    projects.reading != null -> R.string.uia_management_check
                    else -> R.string.uia_projects_state_unknown
                }
            }
            if (note != null) {
                Text(
                    stringResource(note),
                    style = MaterialTheme.typography.bodyMedium,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                )
            }
        }
        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (ready) OutlinedButton(enabled = enabled, onClick = { begin(null) }) {
                Icon(Icons.Outlined.FolderOpen, contentDescription = null, Modifier.size(18.dp))
                Spacer(Modifier.width(8.dp))
                Text(stringResource(R.string.uia_projects_title))
            }
            if (shown != null) {
                TextButton(enabled = enabled && canSwitch(), onClick = {
                    if (nowCurrent() && maySwitch()) open(shown.back)
                }) { Text(stringResource(R.string.uia_projects_leave)) }
                val state = project?.state
                if (project != null && (state == ProjectState.ISOLATED || state == ProjectState.LOCKED) &&
                    ready && onSettings != null
                ) TextButton(enabled = enabled, onClick = {
                    if (nowCurrent() && nowIdle()) onSettings(project.projectId, shown.name.orEmpty())
                }) { Text(stringResource(R.string.uia_projects_settings)) }
                if (project != null && state == ProjectState.DELETED && ready && projects.writable != false) {
                    TextButton(enabled = enabled && canSwitch(), onClick = {
                        begin(ProjectsGoal.Start(project.projectId, project.revision))
                    }) { Text(stringResource(R.string.uia_projects_start_empty)) }
                }
                val unchecked = state == null || state == ProjectState.ORDINARY ||
                    state == ProjectState.UNAVAILABLE || state == ProjectState.UNKNOWN
                if (offered && unchecked) {
                    TextButton(enabled = enabled && projects.reading == null, onClick = projects::refresh) {
                        Text(stringResource(R.string.uia_threads_reload))
                    }
                }
            }
        }
    }
    HorizontalDivider(color = MaterialTheme.colorScheme.outlineVariant)

    val window = active ?: return
    if (!current()) return
    val list = window.list
    LaunchedEffect(window, list) {
        while (list != null && window.list === list) {
            val remaining = list.remaining()
            // A step in progress reports the end of the list itself.
            if (remaining == 0L && window.running == null) {
                window.list = null
                window.notice = R.string.uia_threads_expired
                break
            }
            delay(remaining.coerceIn(100L, 1_000L))
        }
    }
    fun dismiss() {
        if (window.phase != ProjectsPhase.Starting) close()
    }
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        AlertDialog(
            onDismissRequest = ::dismiss,
            properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
            title = { Text(stringResource(R.string.uia_projects_title)) },
            text = {
                Column(
                    Modifier.verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    if (window.running != null) {
                        Text(stringResource(
                            if (window.phase == ProjectsPhase.Starting) R.string.uia_notes_writing
                            else R.string.uia_management_check,
                        ))
                        return@Column
                    }
                    window.notice?.let { Text(stringResource(it)) }
                    if (list == null) {
                        OutlinedButton(enabled = idle(), onClick = { step(window) { read(window) } }) {
                            Text(stringResource(R.string.uia_threads_reload))
                        }
                        return@Column
                    }
                    ProjectsListView(
                        list, shown?.id, idle(), canSwitch(),
                        onNew = onNew?.let { create ->
                            {
                                if (nowCurrent() && nowIdle()) {
                                    close()
                                    create()
                                }
                            }
                        },
                        onOpen = { row ->
                            if (row.state == ProjectState.DELETED) {
                                // The host opens no deleted project. Its kept chat can only be read.
                                if (nowCurrent() && list.live()) navigate(window, row)
                            } else if (list.live() && maySwitch()) step(window) { openProject(window, row) }
                        },
                        onStart = { row -> if (list.live()) step(window) { startEmpty(window, row) } },
                        onSettings = onSettings?.let { settings ->
                            { row: ProjectRow ->
                                if (nowCurrent() && nowIdle()) {
                                    close()
                                    settings(row.projectId, row.label)
                                }
                            }
                        },
                    )
                }
            },
            confirmButton = {
                TextButton(enabled = window.phase != ProjectsPhase.Starting, onClick = ::dismiss) {
                    Text(stringResource(R.string.review_close))
                }
            },
        )
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ProjectsListView(
    list: ProjectsList,
    shown: String?,
    enabled: Boolean,
    canSwitch: Boolean,
    onNew: (() -> Unit)?,
    onOpen: (ProjectRow) -> Unit,
    onStart: (ProjectRow) -> Unit,
    onSettings: ((ProjectRow) -> Unit)?,
) {
    if (!list.writable) Text(stringResource(R.string.uia_projects_read_only))
    else if (!canSwitch) Text(stringResource(R.string.uia_threads_busy))
    if (onNew != null) OutlinedButton(enabled = enabled, onClick = onNew) {
        Text(stringResource(R.string.uia_projects_new))
    }
    if (list.rows.isEmpty()) Text(stringResource(R.string.uia_projects_empty))
    list.rows.forEach { row ->
        HorizontalDivider()
        val here = row.thread == shown
        val opens = !here && when (row.state) {
            ProjectState.ISOLATED -> list.writable
            ProjectState.DELETED -> true
            else -> false
        }
        Column(
            Modifier.fillMaxWidth().then(
                if (opens) Modifier.clickable(
                    enabled = enabled && canSwitch, onClickLabel = stringResource(R.string.uia_projects_open),
                    role = Role.Button,
                ) { onOpen(row) } else Modifier,
            ),
        ) {
            Text(
                row.label.ifBlank { stringResource(R.string.uia_projects_unnamed) },
                color = if (opens && canSwitch) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface,
                style = MaterialTheme.typography.titleSmall,
            )
            Text(
                personalUiaProjectLabels(row.state, row.settings).map { stringResource(it) }.joinToString(" · "),
                style = MaterialTheme.typography.bodySmall,
            )
            if (here) Text(stringResource(R.string.uia_threads_current), style = MaterialTheme.typography.labelMedium)
        }
        val settings = onSettings.takeIf { row.state == ProjectState.ISOLATED || row.state == ProjectState.LOCKED }
        val starts = row.state == ProjectState.DELETED && list.writable
        if (settings != null || starts) FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (settings != null) TextButton(enabled = enabled, onClick = { settings(row) }) {
                Text(stringResource(R.string.uia_projects_settings))
            }
            if (starts) TextButton(enabled = enabled && canSwitch, onClick = { onStart(row) }) {
                Text(stringResource(R.string.uia_projects_start_empty))
            }
        }
    }
}
