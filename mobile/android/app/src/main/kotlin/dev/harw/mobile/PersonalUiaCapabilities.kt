package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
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
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileAssistantToolAccess as ToolAccess
import uniffi.harw_mobile_ffi.MobileAssistantToolCoverage
import uniffi.harw_mobile_ffi.MobileAssistantToolGroup as ToolGroup
import uniffi.harw_mobile_ffi.MobileAssistantToolReason as ToolReason
import uniffi.harw_mobile_ffi.MobileAssistantToolRow
import uniffi.harw_mobile_ffi.MobileAssistantToolSurface as ToolSurface
import uniffi.harw_mobile_ffi.MobileAssistantToolsNext
import uniffi.harw_mobile_ffi.MobileAssistantToolsResult as ToolsResult
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaCapabilitiesSlot = PersonalUiaSlot(management = { PersonalUiaCapabilities(it) })

/** One page with the time before its read. */
private class CapabilitiesPage(
    val content: ToolsResult.View, private val validFor: ULong, private val started: Long,
) {
    fun remaining(now: Long) = remainingPersonalUiaGrant(started, validFor, now)
    fun live() = remaining(SystemClock.elapsedRealtime()) > 0L
}

private class CapabilitiesWindow {
    var page by mutableStateOf<CapabilitiesPage?>(null)
    var running by mutableStateOf<Job?>(null)
    var notice by mutableStateOf<Int?>(null)
    var surface by mutableStateOf(ToolSurface.CONVERSATION)

    fun clear() {
        running?.cancel()
        running = null
        page = null
    }
}

/** Why tools are missing or unchecked, with the exact target if the server named one. */
private data class CapabilitiesGap(val reason: ToolReason, val node: String?, val feature: String?)

/** Shows what the server reports. It switches nothing on or off and promises
 * nothing. No saved state, automatic retry or background refresh. */
@Composable
private fun PersonalUiaCapabilities(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<CapabilitiesWindow?>(null) }
    // An older coordinator is noticed only on the first read.
    var unsupported by remember(access, entry.slot, entry.reference) { mutableStateOf(false) }
    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) close() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    fun load(window: CapabilitiesWindow, next: MobileAssistantToolsNext? = null) {
        if (active !== window || window.running != null || !latest.current() || !latest.idle()) return
        window.page = null
        window.notice = null
        val surface = window.surface
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                val reply = access.toolInventory(entry, surface, next)
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                if (reply == null) {
                    window.notice = R.string.uia_management_unavailable
                    return@launch
                }
                when (val status = reply.status) {
                    Status.READY -> when (val result = reply.result) {
                        is ToolsResult.View -> {
                            val page = CapabilitiesPage(result, reply.validForMillis, started)
                            when {
                                result.surface != surface -> window.notice = R.string.uia_management_unavailable
                                page.live() -> window.page = page
                                else -> window.notice = R.string.uia_capabilities_expired
                            }
                        }
                        ToolsResult.Changed -> window.notice = R.string.uia_capabilities_changed
                        null -> window.notice = R.string.uia_management_unavailable
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    Status.DENIED -> window.notice = R.string.uia_capabilities_denied
                    Status.UNSUPPORTED -> {
                        unsupported = true
                        window.notice = R.string.uia_capabilities_unsupported
                    }
                    else -> window.notice = managementNotice(status, null)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = R.string.uia_management_unavailable
            } finally {
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    fun choose(window: CapabilitiesWindow, surface: ToolSurface) {
        if (active !== window || window.running != null || window.surface == surface ||
            !latest.current() || !latest.idle()) return
        window.surface = surface
        load(window)
    }

    if (unsupported && active == null) return
    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = CapabilitiesWindow()
            active = window
            load(window)
        }
    }) { Text(stringResource(R.string.uia_capabilities_title)) }
    val window = active ?: return
    if (!props.current()) return
    LaunchedEffect(window, window.page) {
        val shown = window.page ?: return@LaunchedEffect
        while (window.page === shown) {
            val remaining = shown.remaining(SystemClock.elapsedRealtime())
            if (remaining == 0L) {
                window.page = null
                window.notice = R.string.uia_capabilities_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val page = window.page?.takeIf { it.live() }
    AlertDialog(
        onDismissRequest = ::close,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_capabilities_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(R.string.uia_management_check))
                    return@Column
                }
                val enabled = props.idle()
                CapabilitiesSurfaces(window.surface, enabled) { choose(window, it) }
                window.notice?.let { Text(stringResource(it)) }
                if (page != null) CapabilitiesRows(page.content, enabled) { load(window, it) }
                OutlinedButton(enabled = enabled, onClick = { load(window) }) {
                    Text(stringResource(R.string.uia_capabilities_reload))
                }
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = ::close) { Text(stringResource(R.string.review_close)) } },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun CapabilitiesSurfaces(surface: ToolSurface, enabled: Boolean, onSurface: (ToolSurface) -> Unit) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in ToolSurface.entries) {
            FilterChip(
                selected = surface == choice, enabled = enabled, onClick = { onSurface(choice) },
                label = { Text(stringResource(choice.capabilitiesLabel())) },
            )
        }
    }
}

@Composable
private fun CapabilitiesRows(
    view: ToolsResult.View, enabled: Boolean, onMore: (MobileAssistantToolsNext) -> Unit,
) {
    val rows = view.rows
    val coverage = view.coverage
    Text(stringResource(R.string.uia_capabilities_note))
    CapabilitiesCoverage(coverage)

    CapabilitiesSection(R.string.uia_capabilities_direct)
    val direct = rows.filter { it.access is ToolAccess.Direct }
    if (direct.isEmpty()) Text(stringResource(R.string.uia_capabilities_direct_empty)) else CapabilitiesTools(direct)

    val delegated = rows.mapNotNull { row -> (row.access as? ToolAccess.Delegated)?.let { it.roles to row } }
        .groupBy({ it.first }, { it.second })
    if (delegated.isNotEmpty()) {
        CapabilitiesSection(R.string.uia_capabilities_delegated)
        delegated.forEach { (roles, tools) ->
            Text(stringResource(R.string.uia_capabilities_roles, roles.joinToString(", ")))
            CapabilitiesTools(tools)
        }
    }

    val ownerOnly = rows.filter { it.access is ToolAccess.OperatorOnly }
    if (ownerOnly.isNotEmpty()) {
        CapabilitiesSection(R.string.uia_capabilities_operator)
        CapabilitiesTools(ownerOnly)
    }

    val missing = rows.mapNotNull { row ->
        (row.access as? ToolAccess.Missing)?.let { CapabilitiesGap(it.reason, it.node, it.feature) to row }
    }.groupBy({ it.first }, { it.second })
    if (missing.isNotEmpty()) {
        CapabilitiesSection(R.string.uia_capabilities_missing)
        CapabilitiesGaps(missing)
    }

    CapabilitiesSection(R.string.uia_capabilities_unchecked)
    CapabilitiesGaps(rows.mapNotNull { row ->
        (row.access as? ToolAccess.NotChecked)?.let { CapabilitiesGap(it.reason, it.node, it.feature) to row }
    }.groupBy({ it.first }, { it.second }))
    Text(stringResource(R.string.uia_capabilities_unchecked_calls))
    if (coverage != null) Text(stringResource(R.string.uia_capabilities_unchecked_config))

    HorizontalDivider()
    view.next?.let { next ->
        Text(stringResource(R.string.uia_capabilities_partial))
        OutlinedButton(enabled = enabled, onClick = { onMore(next) }) {
            Text(stringResource(R.string.uia_capabilities_more))
        }
    }
}

/** An unknown number is said to be unknown and never shown as zero. */
@Composable
private fun CapabilitiesCoverage(coverage: MobileAssistantToolCoverage?) {
    val available = coverage?.available
    Text(
        when {
            coverage == null -> stringResource(R.string.uia_capabilities_coverage_none)
            available == null ->
                stringResource(R.string.uia_capabilities_coverage_unknown, coverage.compared.toInt())
            else -> stringResource(
                R.string.uia_capabilities_coverage, available.toInt(), coverage.compared.toInt(),
            )
        },
    )
}

@Composable
private fun CapabilitiesSection(title: Int) {
    HorizontalDivider()
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
}

@Composable
private fun CapabilitiesGaps(gaps: Map<CapabilitiesGap, List<MobileAssistantToolRow>>) {
    gaps.forEach { (gap, tools) ->
        Text(stringResource(gap.reason.capabilitiesLabel()))
        gap.node?.let { Text(stringResource(R.string.uia_capabilities_node, it)) }
        gap.feature?.let { Text(stringResource(R.string.uia_capabilities_feature, it)) }
        CapabilitiesTools(tools)
    }
}

/** The group is only this app's reading, so the technical names are always shown too. */
@Composable
private fun CapabilitiesTools(tools: List<MobileAssistantToolRow>) {
    val groups = tools.groupBy { it.group }
    ToolGroup.entries.forEach { group ->
        groups[group]?.let { rows ->
            Text(
                stringResource(
                    R.string.uia_capabilities_group_line,
                    stringResource(group.capabilitiesLabel()), rows.joinToString(", ") { it.name },
                ),
                style = MaterialTheme.typography.bodySmall,
            )
        }
    }
}

internal fun ToolSurface.capabilitiesLabel(): Int = when (this) {
    ToolSurface.CONVERSATION -> R.string.uia_capabilities_surface_conversation
    ToolSurface.WORK -> R.string.uia_capabilities_surface_work
}

internal fun ToolReason.capabilitiesLabel(): Int = when (this) {
    ToolReason.WORK_SESSION_UNAVAILABLE -> R.string.uia_capabilities_reason_work_session
    ToolReason.EXECUTION_SCOPE_UNAVAILABLE -> R.string.uia_capabilities_reason_scope
    ToolReason.TURN_DOES_NOT_ALLOW_TOOLS -> R.string.uia_capabilities_reason_turn
    ToolReason.TOOL_NOT_ADMITTED -> R.string.uia_capabilities_reason_not_admitted
    ToolReason.OPERATOR_COMMAND_NOT_ADMITTED -> R.string.uia_capabilities_reason_operator
    ToolReason.NODE_UNREACHABLE -> R.string.uia_capabilities_reason_node
    ToolReason.FEATURE_NOT_OFFERED -> R.string.uia_capabilities_reason_feature
    ToolReason.NOT_CONFIGURED -> R.string.uia_capabilities_reason_not_configured
    ToolReason.NOT_GRANTED -> R.string.uia_capabilities_reason_not_granted
}

internal fun ToolGroup.capabilitiesLabel(): Int = when (this) {
    ToolGroup.FILES -> R.string.uia_capabilities_group_files
    ToolGroup.COMMANDS -> R.string.uia_capabilities_group_commands
    ToolGroup.SYSTEM -> R.string.uia_capabilities_group_system
    ToolGroup.GIT -> R.string.uia_capabilities_group_git
    ToolGroup.NOTES -> R.string.uia_capabilities_group_notes
    ToolGroup.WEB -> R.string.uia_capabilities_group_web
    ToolGroup.HOSTS -> R.string.uia_capabilities_group_hosts
    ToolGroup.SESSIONS -> R.string.uia_capabilities_group_sessions
    ToolGroup.WORK -> R.string.uia_capabilities_group_work
    ToolGroup.PROPOSALS -> R.string.uia_capabilities_group_proposals
    ToolGroup.ASSISTANTS -> R.string.uia_capabilities_group_assistants
    ToolGroup.OTHER -> R.string.uia_capabilities_group_other
}
