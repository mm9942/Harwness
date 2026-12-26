package dev.harw.mobile

import androidx.compose.foundation.BorderStroke
import androidx.compose.foundation.ExperimentalFoundationApi
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Forum
import androidx.compose.material.icons.outlined.OpenInNew
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.VerticalDivider
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveableStateHolder
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileHolderKind
import uniffi.harw_mobile_ffi.MobileLastOrigin
import uniffi.harw_mobile_ffi.MobileProject
import uniffi.harw_mobile_ffi.MobileProjectMemoryBadge
import uniffi.harw_mobile_ffi.MobileReadOnlyReason
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileSessionRow
import uniffi.harw_mobile_ffi.MobileShareInfo
import uniffi.harw_mobile_ffi.MobileShareMode
import uniffi.harw_mobile_ffi.MobileTier

// The chat of the header is searched in at most this many pages of the session list.
private const val ChatRowPages = 4

@Composable
internal fun WorkspaceScreen(
    state: WorkspaceState,
    window: HarwWindowModel,
    connection: HarwConnection,
    authorizingApproval: Boolean,
    onRespond: (String, Long, ChatApprovalResponse) -> Unit,
    onOpenSettings: () -> Unit,
    onNewWindow: (String) -> Unit,
    projectView: ProjectSessionsState? = null,
    projectActions: ProjectSessionsActions? = null,
    onSwitchBackend: (Boolean) -> Unit = {},
    modifier: Modifier = Modifier,
) {
    val sessionId = window.sessionId
    val session = state.sessions.firstOrNull { it.sessionId == sessionId }
    var agentVersion by remember(connection, state.profile, sessionId) { mutableIntStateOf(0) }
    val archiveMenu = remember(connection, state.profile, sessionId) { ChatArchiveMenuEntry() }
    val conversationState = rememberSaveableStateHolder()
    var creating by rememberSaveable { mutableStateOf(false) }
    if (creating) {
        NewSessionDialog(
            onDismiss = { creating = false },
            enabled = state.online && state.canCreate && !state.creating,
            onCreate = {
                creating = false
                connection.createSession(it, window::select)
            },
        )
    }

    BoxWithConstraints(modifier.fillMaxSize()) {
        val split = maxWidth >= 650.dp
        val separateActivity = maxWidth >= 820.dp && sessionId != null
        val roomy = maxWidth >= 985.dp
        Column(Modifier.fillMaxSize()) {
            HarwHeader(
                title = session?.displayName() ?: sessionId?.let { stringResource(R.string.small_screen_session_fallback, it.take(8)) } ?: stringResource(R.string.workspace_title),
                onBack = if (sessionId != null && !split) ({ window.select(null) }) else null,
                subtitle = archiveMenu.quickPickers.model.name.takeIf { sessionId != null },
            ) {
                if (sessionId == null) {
                    ConnectionBadge(state)
                } else {
                    ChatRouteBadge(state)
                    if (state.local) LocalMemoryProfileBadge(sessionId, enabled = true)
                    AgentTreeButton(connection, state, sessionId)
                    SessionChatSettings(
                        state, window, sessionId, session, connection, agentVersion, archiveMenu,
                        onAppSettings = onOpenSettings,
                    ) { agentVersion++ }
                }
            }
            if (sessionId != null) ChatProjectLine(state, connection, sessionId, projectView)
            Row(Modifier.fillMaxSize()) {
                if ((split || sessionId == null) && projectView != null && projectActions != null) {
                    ProjectSessionList(
                        view = projectView,
                        actions = projectActions,
                        selected = sessionId,
                        online = state.online,
                        showNew = split,
                        onSelect = window::select,
                        modifier = when {
                            split -> Modifier.width(if (roomy) 245.dp else 205.dp)
                            else -> Modifier.weight(1f)
                        },
                    )
                } else if (split || sessionId == null) {
                    SessionDirectory(
                        state = state,
                        selected = sessionId,
                        narrow = split,
                        onSwitchBackend = onSwitchBackend,
                        onNew = { creating = true },
                        onRefresh = connection::refreshSessions,
                        onSelect = window::select,
                        onNewWindow = onNewWindow,
                        modifier = when {
                            split -> Modifier.width(if (roomy) 245.dp else 205.dp)
                            else -> Modifier.weight(1f)
                        },
                    )
                }
                if (split) VerticalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                if (sessionId != null) {
                    val alertScope = window.alertTarget?.scope
                    val conversationKey = if (alertScope == null) {
                        "chat:${state.windowOwnerKey()}:${state.sessionResetEpoch}:$sessionId"
                    } else "alert:${alertScope.backend.name}:${alertScope.profileId}:$sessionId"
                    conversationState.SaveableStateProvider(conversationKey) {
                        SessionConversation(
                            state = state,
                            window = window,
                            sessionId = sessionId,
                            session = session,
                            connection = connection,
                            authorizingApproval = authorizingApproval,
                            onRespond = onRespond,
                            archiveMenu = archiveMenu,
                            agentVersion = agentVersion,
                            modifier = Modifier.weight(1f).fillMaxHeight(),
                        )
                    }
                    if (separateActivity) {
                        VerticalDivider(color = MaterialTheme.colorScheme.outlineVariant)
                        SessionActivityPanel(
                            state, sessionId, session,
                            Modifier.width(if (roomy) 210.dp else 170.dp).fillMaxHeight(),
                        )
                    }
                } else if (split) {
                    Box(Modifier.weight(1f).fillMaxHeight(), contentAlignment = Alignment.Center) {
                        DirectoryEmpty(stringResource(R.string.small_screen_select_session))
                    }
                }
            }
        }
    }
}

/** The project of the open chat. [label] is null when the list does not name it, [memory] without a statement. */
internal data class ChatProject(val key: String, val label: String?, val memory: MobileProjectMemoryBadge?)

/**
 * A known [row] decides, also when it names no project; otherwise [windowProject] does. The host states a locked
 * folder only on the project, so its badge is used where the row has none.
 */
internal fun chatProject(row: MobileSessionRow?, windowProject: String?, projects: List<MobileProject>): ChatProject? {
    val key = (if (row != null) row.projectKey else windowProject)?.takeIf(String::isNotBlank) ?: NoProjectKey
    if (key == NoProjectKey) return row?.memory?.let { ChatProject(key, null, it) }
    val project = projects.firstOrNull { it.projectKey == key }
    return ChatProject(key, project?.displayLabel(), row?.memory ?: project?.memory)
}

/** The row of [sessionId]: from the open project, else read again on a new connection, memory state or chat state. */
@Composable
private fun rememberChatRow(
    state: WorkspaceState,
    connection: HarwConnection,
    sessionId: String,
    view: ProjectSessionsState?,
): MobileSessionRow? {
    val shown = view?.rows?.firstOrNull { it.sessionId == sessionId }
    val scope = remember(state.local, state.profile, state.profileCatalog, state.deviceNodeId) { sessionHomeScope(state) }
    val generation = state.generation
    val badges = remember(state.projects) { state.projects.associate { it.projectKey to it.memory } }
    // A new chat gets its row only after the host lists it. A turn can change what its row says about memory.
    val listed = state.sessions.firstOrNull { it.sessionId == sessionId }?.state
    var row by remember(connection, scope, generation, sessionId) { mutableStateOf<MobileSessionRow?>(null) }
    LaunchedEffect(connection, scope, generation, sessionId, badges, state.online, listed, shown == null) {
        if (shown != null || scope == null || generation == null || !state.online) return@LaunchedEffect
        row = try {
            connection.findChatRow(scope, generation, sessionId)
        } catch (failure: CancellationException) {
            throw failure
        } catch (_: Exception) {
            row // A failed read does not clear what is already known about this chat.
        }
    }
    return shown ?: row
}

/** Null when the chat was not found or the host names no projects on its rows. */
private suspend fun HarwConnection.findChatRow(
    scope: SessionHomeScope,
    generation: Long,
    sessionId: String,
): MobileSessionRow? {
    var cursor: String? = null
    repeat(ChatRowPages) {
        val page = sessionHomePage(scope, generation, cursor) ?: return null
        if (page.legacy) return null
        page.sessions.firstOrNull { it.sessionId == sessionId }?.let { return it }
        val next = page.nextCursor
        if (next == null || next == cursor) return null
        cursor = next
    }
    return null
}

/** Project and memory state of the open chat, as far as the host states them. */
@Composable
private fun ChatProjectLine(
    state: WorkspaceState,
    connection: HarwConnection,
    sessionId: String,
    view: ProjectSessionsState?,
) {
    val row = rememberChatRow(state, connection, sessionId, view)
    val project = chatProject(row, view?.projectKey, state.projects) ?: return
    val context = LocalContext.current
    val owner = state.projectPreferenceScope()
    val names = remember(context, owner, state.projects) { owner?.let { readProjectNames(context, it) }.orEmpty() }
    val name = names[project.key]?.takeUnless(String::isBlank) ?: project.label
        ?: stringResource(R.string.unified_home_unnamed)
    val learnedIn = projectMemoryLearnedIn(project.memory)
    val parts = listOf(
        stringResource(R.string.project_memory_value, stringResource(R.string.directory_project), name),
    ) + projectMemoryHeaderParts(project.memory).map { stringResource(it) } +
        listOfNotNull(learnedIn?.let { stringResource(R.string.project_memory_learned_in, it) })
    Text(
        parts.joinToString(" · "),
        modifier = Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 4.dp),
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
        maxLines = if (learnedIn == null) 2 else 3,
        overflow = TextOverflow.Ellipsis,
    )
}

@Composable
private fun SessionDirectory(
    state: WorkspaceState,
    selected: String?,
    narrow: Boolean,
    onSwitchBackend: (Boolean) -> Unit,
    onNew: () -> Unit,
    onRefresh: () -> Unit,
    onSelect: (String) -> Unit,
    onNewWindow: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val inset = if (narrow) 12.dp else pageInset
    Column(modifier.fillMaxHeight().padding(top = 9.dp)) {
        if (!narrow) BackendSwitch(
            local = state.local, enabled = !state.stopping, onSelect = onSwitchBackend,
            modifier = Modifier.padding(horizontal = inset),
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = inset),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Text(
                if (narrow) stringResource(R.string.workspace_title) else if (state.local) stringResource(R.string.directory_local) else state.profile?.label ?: stringResource(R.string.workspace_title),
                modifier = Modifier.weight(1f),
                style = MaterialTheme.typography.titleMedium,
                fontWeight = FontWeight.SemiBold,
                maxLines = 1,
                overflow = TextOverflow.Ellipsis,
            )
            IconButton(onClick = onRefresh, enabled = state.online) { Icon(Icons.Outlined.Refresh, stringResource(R.string.workspace_refresh_sessions)) }
            val canCreate = state.online && state.canCreate && !state.creating
            val newIcon: @Composable () -> Unit = {
                if (state.creating) {
                    CircularProgressIndicator(strokeWidth = 2.dp, modifier = Modifier.size(16.dp))
                } else {
                    Icon(Icons.Outlined.Add, contentDescription = if (narrow) stringResource(R.string.directory_new_session) else null, Modifier.size(18.dp))
                }
            }
            if (narrow) FilledIconButton(onClick = onNew, enabled = canCreate, content = newIcon)
        }
        if (state.sessions.isEmpty()) {
            EmptySessionDirectory(state, inset, onRefresh)
        } else {
            LazyColumn(
                contentPadding = PaddingValues(start = inset, end = inset, top = 12.dp, bottom = LocalHomeListBottom.current),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (!state.online) {
                    item { StatusMessage(offlineMessage(state, hasSessions = true), error = state.phase.isFailure()) }
                }
                state.listError?.let { message ->
                    item { StatusMessage(stringResource(R.string.workspace_session_refresh_error, message), error = true) }
                }
                if (state.online && !state.canCreate) {
                    item { StatusMessage(stringResource(R.string.directory_create_denied)) }
                }
                items(state.sessions, key = { it.sessionId }) { session ->
                    SessionRow(
                        session = session,
                        selected = session.sessionId == selected,
                        onSelect = { onSelect(session.sessionId) },
                        onNewWindow = if (narrow) null else ({ onNewWindow(session.sessionId) }),
                    )
                }
            }
        }
    }
}

@Composable
private fun EmptySessionDirectory(state: WorkspaceState, inset: Dp, onRefresh: () -> Unit) {
    Box(Modifier.fillMaxSize().padding(inset), contentAlignment = Alignment.Center) {
        when {
            state.online && !state.sessionsLoaded && state.listError == null -> Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                CircularProgressIndicator(strokeWidth = 2.dp, modifier = Modifier.size(22.dp))
                Text(
                    stringResource(R.string.workspace_session_loading),
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
            state.listError != null -> Column(
                horizontalAlignment = Alignment.CenterHorizontally,
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                StatusMessage(stringResource(R.string.workspace_session_load_error, state.listError.orEmpty()), error = true)
                if (state.online) TextButton(onClick = onRefresh) { Text(stringResource(R.string.directory_retry)) }
            }
            !state.online -> DirectoryEmpty(offlineMessage(state, hasSessions = false))
            state.canCreate -> DirectoryEmpty(stringResource(R.string.workspace_sessions_empty))
            else -> DirectoryEmpty(stringResource(R.string.workspace_no_sessions_visible))
        }
    }
}

@Composable
private fun SessionRow(
    session: MobileSession,
    selected: Boolean,
    onSelect: () -> Unit,
    onNewWindow: (() -> Unit)?,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        shape = RoundedCornerShape(15.dp),
        border = BorderStroke(1.dp, if (selected) colors.primary else colors.outlineVariant),
        color = if (selected) colors.primaryContainer else colors.surfaceContainerLowest,
    ) {
        Row(
            Modifier.fillMaxWidth().clickable(onClick = onSelect).padding(start = 13.dp, end = 4.dp, top = 10.dp, bottom = 10.dp),
            horizontalArrangement = Arrangement.spacedBy(9.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(Icons.Outlined.Forum, contentDescription = null, Modifier.size(18.dp), tint = colors.primary)
            Column(Modifier.weight(1f), verticalArrangement = Arrangement.spacedBy(3.dp)) {
                Text(
                    session.displayName(), style = MaterialTheme.typography.titleSmall,
                    maxLines = 1, overflow = TextOverflow.Ellipsis,
                )
                val detail = listOfNotNull(stringResource(homeStateLabel(session.state)), session.model?.takeUnless { it.isBlank() })
                    .joinToString(" · ")
                Text(detail, style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
            if (onNewWindow != null) {
                IconButton(onClick = onNewWindow) {
                    Icon(Icons.Outlined.OpenInNew, stringResource(R.string.workspace_open_session_window, session.displayName()), Modifier.size(19.dp))
                }
            }
        }
    }
}

@Composable
internal fun DirectoryEmpty(message: String) {
    Column(
        Modifier.padding(12.dp),
        horizontalAlignment = Alignment.CenterHorizontally,
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Icon(Icons.Outlined.Forum, contentDescription = null, tint = MaterialTheme.colorScheme.primary)
        Text(message, color = MaterialTheme.colorScheme.onSurfaceVariant, style = MaterialTheme.typography.bodyMedium)
    }
}

@Composable
private fun NewSessionDialog(enabled: Boolean, onDismiss: () -> Unit, onCreate: (String?) -> Unit) {
    var title by rememberSaveable { mutableStateOf("") }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.directory_new_session)) },
        text = {
            OutlinedTextField(
                value = title, onValueChange = { title = it },
                label = { Text(stringResource(R.string.workspace_optional_title)) },
                modifier = Modifier.fillMaxWidth(),
                singleLine = true,
            )
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.directory_cancel)) } },
        confirmButton = {
            Button(onClick = { onCreate(title.trim().ifBlank { null }) }, enabled = enabled) { Text(stringResource(R.string.directory_create)) }
        },
    )
}

private fun ConnectionPhase.isFailure(): Boolean =
    this == ConnectionPhase.FAILED || this == ConnectionPhase.REVOKED

@Composable
private fun offlineMessage(state: WorkspaceState, hasSessions: Boolean): String {
    val base = if (state.stopping) R.string.workspace_disconnecting else when (state.phase) {
        ConnectionPhase.CONNECTING -> R.string.workspace_connecting
        ConnectionPhase.RECONNECTING -> R.string.workspace_reconnecting
        ConnectionPhase.FAILED -> R.string.workspace_connection_failed
        ConnectionPhase.REVOKED -> R.string.workspace_connection_revoked
        ConnectionPhase.DISCONNECTED, ConnectionPhase.CONNECTED -> R.string.workspace_connection_offline
    }
    val detail = state.detail?.takeUnless { it.isBlank() }
    val tail = if (hasSessions) R.string.workspace_sessions_cached else R.string.workspace_connect_to_load
    val context = LocalContext.current
    val ended = remember(state.phase, state.stopping, state.deviceNodeId) {
        if (state.stopping) null else knownAccessEnd(context, state)
    }
    if (ended != null) {
        return listOf(stringResource(R.string.device_access_ended, accessTime(ended)), stringResource(tail)).joinToString(" ")
    }
    return listOfNotNull(stringResource(base), detail, stringResource(tail)).joinToString(" ")
}

@Composable
internal fun MobileSession.displayName(): String =
    title?.takeUnless { it.isBlank() } ?: stringResource(R.string.small_screen_session_fallback, sessionId.take(8))

// ---- Projektansicht (Paket A4) ----

/** Zustand der Sessions eines Projekts; wird von HarwConnection (A5) befuellt. */
internal data class ProjectSessionsState(
    val project: MobileProject?,
    val rows: List<MobileSessionRow> = emptyList(),
    val hasMore: Boolean = false,
    val loading: Boolean = false,
    val error: String? = null,
    val legacy: Boolean = false,
    val share: MobileShareInfo? = null,
    /** Ziele fuer "Projekt zuweisen". */
    val projects: List<MobileProject> = emptyList(),
    val query: String = "",
    /** Schluessel der offenen Ansicht; "" = "Ohne Projekt". */
    val projectKey: String = NoProjectKey,
)

internal data class ProjectSessionSection(val heading: String?, val rows: List<MobileSessionRow>)

internal fun projectSessionSections(
    view: ProjectSessionsState,
    monthTitle: (String?) -> String = ::monthHeading,
): List<ProjectSessionSection> = when {
    view.rows.isEmpty() -> emptyList()
    view.projectKey == NoProjectKey ->
        groupByMonth(view.rows, { it.updatedAt }).map { (key, rows) -> ProjectSessionSection(monthTitle(key), rows) }
    else -> listOf(ProjectSessionSection(null, view.rows))
}

internal class ProjectSessionsActions(
    val onNew: () -> Unit,
    val onRefresh: () -> Unit,
    val onLoadMore: () -> Unit,
    val onRename: (sessionId: String, title: String) -> Unit,
    val onArchive: (sessionId: String) -> Unit,
    val onAssign: (sessionId: String, projectKey: String) -> Unit,
)

internal enum class OwnerMark { RUNNING_ON_GATEWAY, HELD_BY_TERMINAL, HELD_BY_JOB, HELD, LAST_PHONE, LAST_TERMINAL }

/** Besitz-Marke: aktueller Halter hat Vorrang vor der zuletzt schreibenden Seite. */
internal fun MobileSessionRow.ownerMark(): OwnerMark? {
    holder?.let {
        return when (it.kind) {
            MobileHolderKind.GATEWAY -> OwnerMark.RUNNING_ON_GATEWAY
            MobileHolderKind.TUI -> OwnerMark.HELD_BY_TERMINAL
            MobileHolderKind.JOB -> OwnerMark.HELD_BY_JOB
            MobileHolderKind.UNKNOWN -> OwnerMark.HELD
        }
    }
    return when (lastOrigin) {
        MobileLastOrigin.GATEWAY -> OwnerMark.LAST_PHONE
        MobileLastOrigin.TUI -> OwnerMark.LAST_TERMINAL
        else -> null
    }
}

private fun OwnerMark.workspaceLabel(): Int = when (this) {
    OwnerMark.RUNNING_ON_GATEWAY -> R.string.workspace_gateway_running
    OwnerMark.HELD_BY_TERMINAL -> R.string.workspace_terminal_held
    OwnerMark.HELD_BY_JOB -> R.string.workspace_job_held
    OwnerMark.HELD -> R.string.workspace_held
    OwnerMark.LAST_PHONE -> R.string.workspace_last_phone
    OwnerMark.LAST_TERMINAL -> R.string.workspace_last_terminal
}

internal fun MobileTier.workspaceLabel(): Int = when (this) {
    MobileTier.OBSERVER -> R.string.workspace_observer
    MobileTier.OPERATOR -> R.string.workspace_operator
    MobileTier.MAINTAINER -> R.string.workspace_maintainer
    MobileTier.OWNER -> R.string.workspace_owner
}

private fun MobileReadOnlyReason.workspaceLabel(): Int = when (this) {
    MobileReadOnlyReason.SHARE_READ_ONLY -> R.string.workspace_share_read_only
    MobileReadOnlyReason.FOREIGN_ORIGIN -> R.string.workspace_foreign_origin
    MobileReadOnlyReason.NO_WORKDIR -> R.string.workspace_no_workdir
    MobileReadOnlyReason.NO_STEER -> R.string.workspace_no_write_permission
    MobileReadOnlyReason.CLOSED -> R.string.workspace_closed
    MobileReadOnlyReason.UNKNOWN -> R.string.workspace_read_only
}

internal fun MobileSessionRow.displayTitle(fallback: String = "Session ${sessionId.take(8)}"): String =
    title?.takeUnless { it.isBlank() } ?: fallback

/** Text-Ressource samt optionalem Platzhalterwert. */
internal data class ProjectEmptyText(val text: Int, val substitute: String? = null)

/** Leer-Text der Projektansicht; null, wenn Zeilen vorhanden sind. */
internal fun projectEmptyText(view: ProjectSessionsState, canCreate: Boolean): ProjectEmptyText? {
    if (view.rows.isNotEmpty()) return null
    return when {
        view.query.isNotBlank() -> ProjectEmptyText(R.string.workspace_project_search_empty, view.query.trim())
        view.share?.mode == MobileShareMode.OFF && !view.legacy -> ProjectEmptyText(R.string.workspace_project_share_off)
        view.legacy -> ProjectEmptyText(R.string.workspace_project_legacy)
        canCreate -> ProjectEmptyText(R.string.workspace_project_sessions_empty)
        else -> ProjectEmptyText(R.string.workspace_project_none_visible)
    }
}

@Composable
private fun ProjectSessionList(
    view: ProjectSessionsState,
    actions: ProjectSessionsActions,
    selected: String?,
    online: Boolean,
    showNew: Boolean,
    onSelect: (String) -> Unit,
    modifier: Modifier = Modifier,
) {
    val canWrite = online && view.share?.tier?.let { it != MobileTier.OBSERVER } != false
    var menuFor by remember(actions) { mutableStateOf<String?>(null) }
    var renaming by remember(actions) { mutableStateOf<MobileSessionRow?>(null) }
    var assigning by remember(actions) { mutableStateOf<MobileSessionRow?>(null) }
    renaming?.let { row ->
        RenameDialog(
            initial = row.title.orEmpty(),
            onDismiss = { renaming = null },
            onConfirm = { actions.onRename(row.sessionId, it); renaming = null },
        )
    }
    assigning?.let { row ->
        AssignDialog(
            projects = view.projects.filter { it.projectKey != row.projectKey.orEmpty() },
            onDismiss = { assigning = null },
            onPick = { actions.onAssign(row.sessionId, it); assigning = null },
        )
    }
    Column(modifier.fillMaxHeight().padding(top = 9.dp)) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 14.dp),
            horizontalArrangement = Arrangement.spacedBy(4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    view.project?.label ?: stringResource(R.string.workspace_title),
                    style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold,
                    maxLines = 1, overflow = TextOverflow.Ellipsis,
                )
                view.share?.let { share ->
                    Text(stringResource(share.tier.workspaceLabel()), style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                }
            }
            IconButton(onClick = actions.onRefresh, enabled = online) { Icon(Icons.Outlined.Refresh, stringResource(R.string.workspace_refresh_sessions)) }
            if (showNew) FilledIconButton(onClick = actions.onNew, enabled = canWrite) { Icon(Icons.Outlined.Add, stringResource(R.string.directory_new_session), Modifier.size(18.dp)) }
        }
        val context = LocalContext.current
        val empty = projectEmptyText(view, canWrite)?.let {
            if (it.substitute == null) stringResource(it.text) else stringResource(it.text, it.substitute)
        }
        when {
            view.loading && view.rows.isEmpty() -> Box(Modifier.fillMaxSize(), contentAlignment = Alignment.Center) {
                CircularProgressIndicator(strokeWidth = 2.dp, modifier = Modifier.size(22.dp))
            }
            view.error != null && view.rows.isEmpty() -> Box(Modifier.fillMaxSize().padding(horizontal = pageInset, vertical = 14.dp), contentAlignment = Alignment.Center) {
                Column(horizontalAlignment = Alignment.CenterHorizontally) {
                    StatusMessage(stringResource(R.string.workspace_session_load_error, view.error.orEmpty()), error = true)
                    TextButton(onClick = actions.onRefresh, enabled = online) { Text(stringResource(R.string.directory_retry)) }
                }
            }
            empty != null && !view.hasMore -> Box(Modifier.fillMaxSize().padding(horizontal = pageInset, vertical = 14.dp), contentAlignment = Alignment.Center) { DirectoryEmpty(empty) }
            else -> LazyColumn(
                contentPadding = pageListPadding(),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                view.error?.let { item { StatusMessage(stringResource(R.string.workspace_session_refresh_error, it), error = true) } }
                val locale = context.resources.configuration.locales[0] ?: java.util.Locale.ENGLISH
                val monthFormatter = java.time.format.DateTimeFormatter.ofPattern("LLLL yyyy", locale)
                val sections = projectSessionSections(view) { key ->
                    if (key == null) context.getString(R.string.workspace_month_unknown)
                    else try {
                        java.time.YearMonth.parse(key).format(monthFormatter)
                    } catch (_: java.time.DateTimeException) {
                        context.getString(R.string.workspace_month_unknown)
                    }
                }
                for (section in sections) {
                    section.heading?.let { heading ->
                        item(key = "month-$heading") {
                            Text(heading, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                    items(section.rows, key = { it.sessionId }) { row ->
                        Box {
                            ProjectSessionRow(
                                row = row,
                                selected = row.sessionId == selected,
                                onClick = { onSelect(row.sessionId) },
                                onLongClick = { if (!view.legacy) menuFor = row.sessionId },
                            )
                            DropdownMenu(expanded = menuFor == row.sessionId, onDismissRequest = { menuFor = null }) {
                                DropdownMenuItem(text = { Text(stringResource(R.string.workspace_rename)) }, enabled = canWrite, onClick = { menuFor = null; renaming = row })
                                DropdownMenuItem(text = { Text(stringResource(R.string.workspace_assign_project)) }, enabled = canWrite, onClick = { menuFor = null; assigning = row })
                                DropdownMenuItem(text = { Text(stringResource(R.string.workspace_archive)) }, enabled = canWrite, onClick = { menuFor = null; actions.onArchive(row.sessionId) })
                            }
                        }
                    }
                }
                if (view.hasMore) {
                    item {
                        TextButton(onClick = actions.onLoadMore, enabled = online && !view.loading, modifier = Modifier.fillMaxWidth()) {
                            Text(stringResource(if (view.loading) R.string.workspace_loading else R.string.workspace_load_more))
                        }
                    }
                }
            }
        }
    }
}

@OptIn(ExperimentalFoundationApi::class)
@Composable
private fun ProjectSessionRow(row: MobileSessionRow, selected: Boolean, onClick: () -> Unit, onLongClick: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    Surface(
        shape = RoundedCornerShape(15.dp),
        border = BorderStroke(1.dp, if (selected) colors.primary else colors.outlineVariant),
        color = if (selected) colors.primaryContainer else colors.surfaceContainerLowest,
    ) {
        Column(
            Modifier.fillMaxWidth().combinedClickable(onClick = onClick, onLongClick = onLongClick).padding(13.dp, 10.dp),
            verticalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            Text(row.displayTitle(stringResource(R.string.small_screen_session_fallback, row.sessionId.take(8))), style = MaterialTheme.typography.titleSmall, maxLines = 1, overflow = TextOverflow.Ellipsis)
            val detail = listOfNotNull(
                stringResource(homeStateLabel(row.state)),
                row.model?.takeUnless { it.isBlank() },
                row.turns?.let { stringResource(R.string.workspace_session_turns, it.toString()) },
            ).joinToString(" · ")
            Text(detail, style = MaterialTheme.typography.bodySmall, color = colors.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
            val marks = listOfNotNull(
                row.ownerMark()?.let { stringResource(it.workspaceLabel()) },
                if (!row.continuable) stringResource((row.reason ?: MobileReadOnlyReason.UNKNOWN).workspaceLabel()) else null,
            )
            if (marks.isNotEmpty()) {
                Text(marks.joinToString(" · "), style = MaterialTheme.typography.labelSmall, color = colors.primary, maxLines = 2, overflow = TextOverflow.Ellipsis)
            }
        }
    }
}

@Composable
private fun RenameDialog(initial: String, onDismiss: () -> Unit, onConfirm: (String) -> Unit) {
    var title by rememberSaveable { mutableStateOf(initial) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.workspace_rename)) },
        text = { OutlinedTextField(value = title, onValueChange = { title = it }, label = { Text(stringResource(R.string.workspace_title_field)) }, modifier = Modifier.fillMaxWidth(), singleLine = true) },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.directory_cancel)) } },
        confirmButton = { Button(onClick = { onConfirm(title.trim()) }, enabled = title.isNotBlank()) { Text(stringResource(R.string.directory_save)) } },
    )
}

@Composable
private fun AssignDialog(projects: List<MobileProject>, onDismiss: () -> Unit, onPick: (String) -> Unit) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.workspace_assign_project)) },
        text = {
            LazyColumn {
                items(projects, key = { it.projectKey }) { project ->
                    val name = project.label.ifBlank { stringResource(R.string.directory_no_project) }
                    Text(
                        listOfNotNull(name, project.pathHint).joinToString("  "),
                        Modifier.fillMaxWidth().clickable { onPick(project.projectKey) }.padding(vertical = 12.dp),
                        style = MaterialTheme.typography.bodyLarge, maxLines = 2, overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.directory_cancel)) } },
    )
}
