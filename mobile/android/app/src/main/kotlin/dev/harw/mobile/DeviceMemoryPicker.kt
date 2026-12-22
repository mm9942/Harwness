package dev.harw.mobile

import android.content.Context
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.navigationBarsPadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Checkbox
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import java.text.DateFormat
import java.util.Date
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.DeviceMemoryStore
import uniffi.harw_mobile_ffi.MobileDeviceMemoryDestination
import uniffi.harw_mobile_ffi.MobileDeviceMemoryException
import uniffi.harw_mobile_ffi.MobileDeviceMemoryRow
import uniffi.harw_mobile_ffi.MobileDeviceMemorySelector
import uniffi.harw_mobile_ffi.MobileDeviceMemorySpace
import uniffi.harw_mobile_ffi.MobileDeviceMemoryTurn
import uniffi.harw_mobile_ffi.MobileDeviceMemoryTurnState

internal const val MaxDeviceMemoryPicks = 8
private const val MaxDeviceMemoryQueryBytes = 256

/** Turns the window's screenshot protection on. Called before a memory name or text is shown. */
internal val LocalDeviceMemoryProtection = staticCompositionLocalOf<() -> Unit> { {} }

/** The one native store of this process, opened with the first real use. */
internal object DeviceMemoryNative {
    @Volatile private var appContext: Context? = null
    @Volatile private var store: DeviceMemoryStore? = null
    private val opening = Any()
    private val armed = ConcurrentHashMap.newKeySet<String>()
    private val used = ConcurrentHashMap.newKeySet<String>()

    fun install(context: Context) {
        appContext = context.applicationContext
    }

    suspend fun <T> use(block: (DeviceMemoryStore) -> T): T = withContext(Dispatchers.IO) { block(open()) }

    private fun open(): DeviceMemoryStore = store ?: synchronized(opening) {
        store ?: run {
            val app = checkNotNull(appContext)
            DeviceMemoryStore(app.filesDir.path, AndroidPlatformKeystore(app)).also { store = it }
        }
    }

    /** Before the native call, so that a cancelled one can still be released. */
    fun arm(sessionId: String) {
        armed.add(sessionId)
        used.add(sessionId)
    }

    /** Memory only, no storage. Does nothing for a chat without picked memories. */
    fun release(sessionId: String) {
        if (armed.remove(sessionId)) store?.clearTurn(sessionId)
    }

    /** The native side remembers uses for this process only, so other chats have none. */
    fun hasUse(sessionId: String): Boolean = sessionId in used
}

@StringRes
internal fun deviceMemoryProblem(error: Exception): Int = when (error) {
    is MobileDeviceMemoryException.Locked -> R.string.device_memory_error_locked
    is MobileDeviceMemoryException.Conflict -> R.string.device_memory_error_conflict
    is MobileDeviceMemoryException.NotFound -> R.string.device_memory_error_not_found
    is MobileDeviceMemoryException.Full -> R.string.device_memory_error_full
    is MobileDeviceMemoryException.DestinationDenied -> R.string.device_memory_error_destination
    is MobileDeviceMemoryException.Invalid -> R.string.device_memory_error_invalid
    else -> R.string.device_memory_error_storage
}

/** One picked revision. Never the text. */
internal data class DeviceMemoryPick(
    val space: MobileDeviceMemorySpace,
    val id: String,
    val revision: ULong,
    val name: String,
)

/** The question whether an API model may receive the picked memories. */
internal class DeviceMemoryAsk(
    val slot: ChatFileSlot,
    val destination: MobileDeviceMemoryDestination,
    val names: List<String>,
    val answer: CompletableDeferred<Boolean>,
)

internal sealed interface DeviceMemoryPrepared {
    data object Ready : DeviceMemoryPrepared
    data object Cancelled : DeviceMemoryPrepared
    data class Failed(@StringRes val problem: Int) : DeviceMemoryPrepared
}

/** Picked memories of unsent messages. In memory only; all calls on the main thread. */
internal class DeviceMemoryTurns {
    private val chosen = mutableStateMapOf<ChatFileSlot, List<DeviceMemoryPick>>()
    private val problems = mutableStateMapOf<ChatFileSlot, Int>()
    var ask by mutableStateOf<DeviceMemoryAsk?>(null)
        private set

    fun picks(slot: ChatFileSlot): List<DeviceMemoryPick> = chosen[slot].orEmpty()

    @StringRes
    fun problem(slot: ChatFileSlot): Int? = problems[slot]

    fun pick(slot: ChatFileSlot, pick: DeviceMemoryPick) {
        val others = picks(slot).filterNot { it.space == pick.space && it.id == pick.id }
        if (others.size >= MaxDeviceMemoryPicks) return
        chosen[slot] = others + pick
        problems.remove(slot)
    }

    fun unpick(slot: ChatFileSlot, space: MobileDeviceMemorySpace, id: String) {
        val left = picks(slot).filterNot { it.space == space && it.id == id }
        if (left.isEmpty()) chosen.remove(slot) else chosen[slot] = left
        problems.remove(slot)
    }

    /** From a new chat to the session it became. */
    fun move(from: ChatFileSlot, to: ChatFileSlot) {
        require(from.newChat && !to.newChat && from.owner == to.owner)
        chosen.remove(from)?.let { chosen[to] = it }
        problems.remove(from)
    }

    fun clear(slot: ChatFileSlot) {
        chosen.remove(slot)
        problems.remove(slot)
    }

    fun clearNew(id: String) {
        (chosen.keys + problems.keys).filter { it.newChat && it.id == id }.forEach(::clear)
    }

    fun fail(slot: ChatFileSlot, @StringRes problem: Int) {
        problems[slot] = problem
    }

    /**
     * Arms the picks for exactly [message]. An API model without approval asks the owner first; only
     * their yes to the shown destination grants it.
     */
    suspend fun prepare(slot: ChatFileSlot, sessionId: String, message: String): DeviceMemoryPrepared {
        val picks = picks(slot)
        problems.remove(slot)
        return try {
            val shown = DeviceMemoryNative.use { it.destinationForSession(sessionId) }
            if (!shown.onDevice && picks.any { it.space == MobileDeviceMemorySpace.OFFLINE }) {
                return DeviceMemoryPrepared.Failed(R.string.device_memory_offline_refused)
            }
            if (!shown.approved) {
                if (!confirmed(slot, shown, picks)) return DeviceMemoryPrepared.Cancelled
                DeviceMemoryNative.use { it.approveDestination(sessionId, shown.destination) }
            }
            if (picks.isEmpty() || picks(slot) != picks) {
                return DeviceMemoryPrepared.Failed(R.string.device_memory_not_sent)
            }
            val selectors = picks.map { MobileDeviceMemorySelector(it.space, it.id, it.revision) }
            DeviceMemoryNative.arm(sessionId)
            var ready = false
            try {
                DeviceMemoryNative.use { it.selectForTurn(sessionId, message, selectors, shown.destination) }
                ready = true
            } finally {
                if (!ready) DeviceMemoryNative.release(sessionId)
            }
            DeviceMemoryPrepared.Ready
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            DeviceMemoryPrepared.Failed(deviceMemoryProblem(error))
        }
    }

    private suspend fun confirmed(
        slot: ChatFileSlot, destination: MobileDeviceMemoryDestination, picks: List<DeviceMemoryPick>,
    ): Boolean {
        // One question at a time; an older one was not answered with yes.
        ask?.answer?.complete(false)
        val question = DeviceMemoryAsk(slot, destination, picks.map { it.name }, CompletableDeferred())
        ask = question
        return try {
            question.answer.await()
        } finally {
            if (ask === question) ask = null
        }
    }
}

/** The chat whose next message is written. */
internal sealed interface DeviceMemoryTarget {
    data class NewChat(val model: String?, val uiaId: String?) : DeviceMemoryTarget
    data class Session(val id: String) : DeviceMemoryTarget
}

/** Not a data class: its text would contain the memories. */
internal class DeviceMemoryRows(val rows: List<MobileDeviceMemoryRow>?, @StringRes val problem: Int? = null)

/** `rows` and `problem` are both null while loading. A blank query finds everything. */
@Composable
internal fun rememberDeviceMemoryRows(query: String, reload: Any?): DeviceMemoryRows {
    var state by remember { mutableStateOf(DeviceMemoryRows(null)) }
    LaunchedEffect(query, reload) {
        if (query.isNotBlank()) delay(200)
        state = try {
            DeviceMemoryRows(DeviceMemoryNative.use { it.search(query) })
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            DeviceMemoryRows(null, deviceMemoryProblem(error))
        }
    }
    return state
}

@Composable
internal fun DeviceMemorySearch(query: String, onQuery: (String) -> Unit) {
    OutlinedTextField(
        value = query,
        onValueChange = { if (it.encodeToByteArray().size <= MaxDeviceMemoryQueryBytes) onQuery(it) },
        singleLine = true,
        label = { Text(stringResource(R.string.device_memory_search)) },
        modifier = Modifier.fillMaxWidth(),
    )
}

internal fun deviceMemoryTime(ms: Long): String =
    DateFormat.getDateTimeInstance(DateFormat.SHORT, DateFormat.SHORT).format(Date(ms))

@StringRes
internal fun deviceMemorySpaceName(space: MobileDeviceMemorySpace): Int = when (space) {
    MobileDeviceMemorySpace.PERSONAL -> R.string.device_memory_space_personal
    MobileDeviceMemorySpace.OFFLINE -> R.string.device_memory_space_offline
}

@StringRes
internal fun deviceMemorySpaceDetail(space: MobileDeviceMemorySpace): Int = when (space) {
    MobileDeviceMemorySpace.PERSONAL -> R.string.device_memory_space_personal_detail
    MobileDeviceMemorySpace.OFFLINE -> R.string.device_memory_space_offline_detail
}

private class DeviceMemoryRoute(val destination: MobileDeviceMemoryDestination?, @StringRes val problem: Int? = null)

/** Memory button, picked memories and their destination, above the input of a local chat. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun DeviceMemoryComposerBar(
    memory: DeviceMemoryTurns,
    slot: ChatFileSlot,
    target: DeviceMemoryTarget,
    enabled: Boolean,
    refresh: Any? = null,
) {
    val protect = LocalDeviceMemoryProtection.current
    val picks = memory.picks(slot)
    val problem = memory.problem(slot)
    var choosing by remember(slot) { mutableStateOf(false) }
    val needsRoute = choosing || picks.isNotEmpty()
    var route by remember(target) { mutableStateOf<DeviceMemoryRoute?>(null) }
    LaunchedEffect(target, refresh, needsRoute, picks, problem, enabled) {
        if (!needsRoute) return@LaunchedEffect
        route = try {
            DeviceMemoryRoute(DeviceMemoryNative.use {
                when (target) {
                    is DeviceMemoryTarget.NewChat -> it.destinationForNewChat(target.model, target.uiaId)
                    is DeviceMemoryTarget.Session -> it.destinationForSession(target.id)
                }
            })
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            DeviceMemoryRoute(null, deviceMemoryProblem(error))
        }
    }
    var lastUse by remember(target) { mutableStateOf<MobileDeviceMemoryTurn?>(null) }
    LaunchedEffect(target, refresh, picks, enabled) {
        lastUse = if (target is DeviceMemoryTarget.Session && DeviceMemoryNative.hasUse(target.id)) {
            try {
                DeviceMemoryNative.use { it.turnUse(target.id) }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                null
            }
        } else null
    }
    if (picks.isNotEmpty() || lastUse != null) SideEffect { protect() }
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(2.dp)) {
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            AssistChip(
                onClick = {
                    // Before the sheet: its window copies the protection when it opens.
                    protect()
                    choosing = true
                },
                enabled = enabled,
                label = { Text(stringResource(R.string.device_memory_button)) },
            )
            for (pick in picks) {
                FilterChip(
                    selected = true,
                    enabled = enabled,
                    onClick = { memory.unpick(slot, pick.space, pick.id) },
                    label = {
                        Text(
                            stringResource(R.string.device_memory_name_revision, pick.name, pick.revision.toString()),
                            Modifier.padding(vertical = 4.dp),
                            maxLines = 1,
                            overflow = TextOverflow.Ellipsis,
                        )
                    },
                    trailingIcon = {
                        Icon(
                            Icons.Outlined.Close,
                            contentDescription = stringResource(R.string.device_memory_unpick),
                            Modifier.size(14.dp),
                        )
                    },
                )
            }
        }
        if (picks.isNotEmpty()) DeviceMemoryRouteLine(route)
        if (problem != null) StatusMessage(stringResource(problem), error = true)
        lastUse?.let { DeviceMemoryLastUse(it) }
    }
    if (choosing) {
        DeviceMemorySheet(
            picks = picks,
            route = route,
            onPick = { memory.pick(slot, it) },
            onUnpick = { memory.unpick(slot, it.space, it.id) },
            onDismiss = { choosing = false },
        )
    }
}

@Composable
private fun DeviceMemoryRouteLine(route: DeviceMemoryRoute?) {
    val destination = route?.destination
    val text = when {
        route == null -> stringResource(R.string.device_memory_loading)
        destination == null -> stringResource(route.problem ?: R.string.device_memory_error_storage)
        destination.onDevice -> stringResource(R.string.device_memory_on_device, destination.model)
        destination.approved -> stringResource(
            R.string.device_memory_remote, destination.provider, destination.model, destination.origin,
        )
        else -> stringResource(
            R.string.device_memory_remote_unapproved, destination.provider, destination.model, destination.origin,
        )
    }
    Text(
        text,
        style = MaterialTheme.typography.bodySmall,
        color = if (route != null && destination == null) MaterialTheme.colorScheme.error
        else MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
private fun DeviceMemoryLastUse(turn: MobileDeviceMemoryTurn) {
    val names = turn.records.map {
        stringResource(R.string.device_memory_name_revision, it.name, it.revision.toString())
    }.joinToString(", ")
    Text(
        stringResource(
            when (turn.state) {
                MobileDeviceMemoryTurnState.WAITING -> R.string.device_memory_use_waiting
                MobileDeviceMemoryTurnState.SENT -> R.string.device_memory_use_sent
                MobileDeviceMemoryTurnState.REFUSED -> R.string.device_memory_use_refused
            },
            names,
        ),
        maxLines = 3,
        overflow = TextOverflow.Ellipsis,
        style = MaterialTheme.typography.bodySmall,
        color = if (turn.state == MobileDeviceMemoryTurnState.REFUSED) MaterialTheme.colorScheme.error
        else MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DeviceMemorySheet(
    picks: List<DeviceMemoryPick>,
    route: DeviceMemoryRoute?,
    onPick: (DeviceMemoryPick) -> Unit,
    onUnpick: (DeviceMemoryPick) -> Unit,
    onDismiss: () -> Unit,
) {
    var query by remember { mutableStateOf("") }
    var reload by remember { mutableStateOf(0) }
    val found = rememberDeviceMemoryRows(query, reload)
    val onDevice = route?.destination?.onDevice
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
    ) {
        Column(
            Modifier.fillMaxWidth().padding(horizontal = 16.dp).navigationBarsPadding(),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Text(stringResource(R.string.device_memory_pick_title), style = MaterialTheme.typography.titleMedium)
            Text(
                stringResource(R.string.device_memory_pick_detail, MaxDeviceMemoryPicks),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            DeviceMemoryRouteLine(route)
            DeviceMemorySearch(query) { query = it }
            val rows = found.rows
            when {
                found.problem != null -> {
                    StatusMessage(stringResource(found.problem), error = true)
                    TextButton(onClick = { reload++ }) { Text(stringResource(R.string.device_memory_retry)) }
                }
                rows == null -> Text(stringResource(R.string.device_memory_loading))
                rows.isEmpty() -> Text(
                    stringResource(
                        if (query.isBlank()) R.string.device_memory_pick_empty else R.string.device_memory_no_match,
                    ),
                )
                else -> LazyColumn(Modifier.fillMaxWidth().heightIn(max = 420.dp)) {
                    for (space in MobileDeviceMemorySpace.entries) {
                        val inSpace = rows.filter { it.space == space }
                        if (inSpace.isEmpty()) continue
                        val offline = space == MobileDeviceMemorySpace.OFFLINE
                        item(key = space.name) {
                            Column(Modifier.padding(top = 8.dp)) {
                                Text(
                                    stringResource(deviceMemorySpaceName(space)),
                                    style = MaterialTheme.typography.titleSmall,
                                )
                                if (offline && onDevice == false) {
                                    Text(
                                        stringResource(R.string.device_memory_offline_refused),
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.error,
                                    )
                                }
                            }
                        }
                        items(inSpace, key = { "${space.name}/${it.id}" }) { row ->
                            val pick = DeviceMemoryPick(row.space, row.id, row.revision, row.name)
                            val checked = pick in picks
                            // An outdated pick of the same memory is replaced and needs no free place.
                            val free = picks.count { it.space != row.space || it.id != row.id } < MaxDeviceMemoryPicks
                            val allowed = checked || (free && (!offline || onDevice == true))
                            Row(
                                Modifier.fillMaxWidth()
                                    .toggleable(checked, enabled = allowed, role = Role.Checkbox) {
                                        if (it) onPick(pick) else onUnpick(pick)
                                    }
                                    .padding(vertical = 8.dp),
                                verticalAlignment = Alignment.CenterVertically,
                                horizontalArrangement = Arrangement.spacedBy(8.dp),
                            ) {
                                Checkbox(checked = checked, onCheckedChange = null, enabled = allowed)
                                Column {
                                    Text(row.name, maxLines = 2, overflow = TextOverflow.Ellipsis)
                                    Text(
                                        stringResource(
                                            R.string.device_memory_row_detail,
                                            deviceMemoryTime(row.updatedAtMs), row.revision.toString(),
                                        ),
                                        style = MaterialTheme.typography.bodySmall,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                            }
                        }
                    }
                }
            }
            TextButton(onClick = onDismiss, Modifier.align(Alignment.End)) {
                Text(stringResource(R.string.device_memory_done))
            }
        }
    }
}

/** Asks the owner before picked memories leave this phone. Everything but the yes button is a no. */
@Composable
internal fun DeviceMemoryApprovalHost(memory: DeviceMemoryTurns) {
    val protect = LocalDeviceMemoryProtection.current
    val question = memory.ask
    var shown by remember { mutableStateOf<DeviceMemoryAsk?>(null) }
    // The dialog's window copies the protection when it opens, so it has to be on before.
    LaunchedEffect(question) {
        if (question != null) protect()
        shown = question
    }
    if (question == null || shown !== question) return
    val destination = question.destination
    AlertDialog(
        onDismissRequest = { question.answer.complete(false) },
        title = { Text(stringResource(R.string.device_memory_approve_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(
                    stringResource(
                        R.string.device_memory_approve_target,
                        destination.provider, destination.model, destination.origin,
                    ),
                )
                Text(stringResource(R.string.device_memory_approve_records, question.names.joinToString("\n")))
                Text(
                    stringResource(R.string.device_memory_approve_detail),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        },
        confirmButton = {
            TextButton(onClick = { question.answer.complete(true) }) {
                Text(stringResource(R.string.device_memory_approve))
            }
        },
        dismissButton = {
            TextButton(onClick = { question.answer.complete(false) }) {
                Text(stringResource(R.string.common_cancel))
            }
        },
    )
}
