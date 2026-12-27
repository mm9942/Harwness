package dev.harw.mobile

import android.content.Context
import android.os.SystemClock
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
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.text.DateFormat
import java.util.Date
import java.util.concurrent.ConcurrentHashMap
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.DeviceMemoryStore
import uniffi.harw_mobile_ffi.MobileDeviceMemoryDestination
import uniffi.harw_mobile_ffi.MobileDeviceMemoryException
import uniffi.harw_mobile_ffi.MobileDeviceMemoryRow
import uniffi.harw_mobile_ffi.MobileDeviceMemorySelector
import uniffi.harw_mobile_ffi.MobileDeviceMemorySpace
import uniffi.harw_mobile_ffi.MobileDeviceMemoryTurn
import uniffi.harw_mobile_ffi.MobileDeviceMemoryTurnState
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileHostedFactPick
import uniffi.harw_mobile_ffi.MobileMemoryRow
import uniffi.harw_mobile_ffi.MobilePersonalUiaChoice
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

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

    /** For a suspending call that also needs the store. The store stays open. */
    suspend fun opened(): DeviceMemoryStore = use { it }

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
    is MobileDeviceMemoryException.SourceUnavailable -> R.string.device_memory_source_unavailable
    else -> R.string.device_memory_error_storage
}

/** A server entry of a pick. The native handle keeps its connection and has no text. */
internal class DeviceMemoryHosted(val fact: MobileHostedFactPick, val assistant: String, val updated: String)

/** One picked revision. Never the text. */
internal data class DeviceMemoryPick(
    val space: MobileDeviceMemorySpace,
    val id: String,
    val revision: ULong,
    val name: String,
    /** Set for an entry of the server. Its text is asked for only when the message is sent. */
    val hosted: DeviceMemoryHosted? = null,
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

    /** A message takes one entry of the server. Another one replaces it. */
    fun pick(slot: ChatFileSlot, pick: DeviceMemoryPick) {
        val others = picks(slot).filterNot {
            (it.space == pick.space && it.id == pick.id) || (it.hosted != null && pick.hosted != null)
        }
        if (others.size >= MaxDeviceMemoryPicks) {
            pick.hosted?.fact?.close()
            return
        }
        keep(slot, others + pick)
        problems.remove(slot)
    }

    /** The only place that changes a selection. It releases every server entry that is gone. */
    private fun keep(slot: ChatFileSlot, next: List<DeviceMemoryPick>) {
        val gone = picks(slot).mapNotNull { it.hosted }.filter { old -> next.none { it.hosted === old } }
        if (next.isEmpty()) chosen.remove(slot) else chosen[slot] = next
        gone.forEach { it.fact.close() }
    }

    fun unpick(slot: ChatFileSlot, space: MobileDeviceMemorySpace, id: String) {
        keep(slot, picks(slot).filterNot { it.space == space && it.id == id })
        problems.remove(slot)
    }

    /** From a new chat to the session it became. */
    fun move(from: ChatFileSlot, to: ChatFileSlot) {
        require(from.newChat && !to.newChat && from.owner == to.owner)
        chosen.remove(from)?.let { keep(to, it) }
        problems.remove(from)
    }

    fun clear(slot: ChatFileSlot) {
        keep(slot, emptyList())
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
     * their yes to the shown destination grants it. A server entry is asked for last, once and for
     * exactly that destination; without it nothing is armed.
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
            val selectors = picks.filter { it.hosted == null }
                .map { MobileDeviceMemorySelector(it.space, it.id, it.revision) }
            val hosted = picks.firstNotNullOfOrNull { it.hosted }
            if (hosted == null) {
                armed(sessionId) { it.selectForTurn(sessionId, message, selectors, shown.destination) }
                return DeviceMemoryPrepared.Ready
            }
            val ticket = hosted.fact.release(DeviceMemoryNative.opened(), sessionId, shown.destination)
            try {
                if (picks(slot) != picks) return DeviceMemoryPrepared.Failed(R.string.device_memory_not_sent)
                armed(sessionId) {
                    it.selectWithHosted(sessionId, message, selectors, ticket, shown.destination)
                }
            } finally {
                ticket.close()
            }
            DeviceMemoryPrepared.Ready
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            // Everything unexpected around a server entry, also a closed handle, is a missing source.
            val source = error !is MobileDeviceMemoryException && picks.any { it.hosted != null }
            DeviceMemoryPrepared.Failed(
                if (source) R.string.device_memory_source_unavailable else deviceMemoryProblem(error),
            )
        }
    }

    private suspend fun armed(sessionId: String, select: (DeviceMemoryStore) -> MobileDeviceMemoryTurn) {
        DeviceMemoryNative.arm(sessionId)
        var ready = false
        try {
            DeviceMemoryNative.use(select)
            ready = true
        } finally {
            if (!ready) DeviceMemoryNative.release(sessionId)
        }
    }

    private suspend fun confirmed(
        slot: ChatFileSlot, destination: MobileDeviceMemoryDestination, picks: List<DeviceMemoryPick>,
    ): Boolean {
        // One question at a time; an older one was not answered with yes.
        ask?.answer?.complete(false)
        val names = picks.map { pick -> pick.hosted?.let { "${it.assistant}: ${pick.name}" } ?: pick.name }
        val question = DeviceMemoryAsk(slot, destination, names, CompletableDeferred())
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

/** Where a server entry comes from, with its revision and time. */
@Composable
private fun deviceMemorySource(assistant: String, name: String, revision: ULong, updated: String): String =
    stringResource(R.string.device_memory_source, assistant, name, revision.toString(), personalUiaTimestamp(updated))

/**
 * Memory button, picked memories and their destination, above the input of a local chat. A new chat has
 * no session yet that a server entry could be asked for, so [hosted] is for existing ones.
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun DeviceMemoryComposerBar(
    memory: DeviceMemoryTurns,
    slot: ChatFileSlot,
    target: DeviceMemoryTarget,
    enabled: Boolean,
    refresh: Any? = null,
    hosted: Boolean = target is DeviceMemoryTarget.Session,
    showPicker: Boolean = true,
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
    if (!showPicker && !choosing && picks.isEmpty() && lastUse == null && problem == null) return
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(2.dp)) {
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            if (showPicker || picks.isNotEmpty()) AssistChip(
                border = null,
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
                        val source = pick.hosted
                        Text(
                            if (source == null) stringResource(
                                R.string.device_memory_name_revision, pick.name, pick.revision.toString(),
                            ) else deviceMemorySource(source.assistant, pick.name, pick.revision, source.updated),
                            Modifier.padding(vertical = 4.dp),
                            maxLines = if (source == null) 1 else 3,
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
            hosted = hosted,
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
        val source = it.source
        if (source == null) stringResource(R.string.device_memory_name_revision, it.name, it.revision.toString())
        else deviceMemorySource(source.assistant, "${source.space}/${source.fact}", it.revision, source.updated)
    }.joinToString(", ")
    val stopped = turn.state == MobileDeviceMemoryTurnState.REFUSED ||
        turn.state == MobileDeviceMemoryTurnState.SOURCE_UNAVAILABLE
    Text(
        stringResource(
            when (turn.state) {
                MobileDeviceMemoryTurnState.WAITING -> R.string.device_memory_use_waiting
                MobileDeviceMemoryTurnState.SENT -> R.string.device_memory_use_sent
                MobileDeviceMemoryTurnState.REFUSED -> R.string.device_memory_use_refused
                MobileDeviceMemoryTurnState.SOURCE_UNAVAILABLE -> R.string.device_memory_use_source_unavailable
            },
            names,
        ),
        maxLines = 4,
        overflow = TextOverflow.Ellipsis,
        style = MaterialTheme.typography.bodySmall,
        color = if (stopped) MaterialTheme.colorScheme.error
        else MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

/** Servers that do not know this function. Main thread only; a new connection is asked again. */
private val withoutServerMemory = mutableSetOf<PersonalUiaSource>()

/**
 * Reads entries of one assistant on the server for the picker. A request holds only the typed search,
 * never a part of the chat. Main thread only.
 */
private class DeviceMemoryServer(private val connection: HarwConnection, private val source: PersonalUiaSource) {
    private var access: PersonalUiaAccess? = null
    private var entry: PersonalUiaEntry? = null
    private var page: MobilePersonalUiaOwnerPage? = null
    private var started = 0L
    private var running by mutableStateOf<Job?>(null)
    var choices by mutableStateOf(emptyList<MobilePersonalUiaChoice>())
        private set
    var chosen by mutableStateOf<MobilePersonalUiaChoice?>(null)
        private set

    /** Null before the first search. The positions belong to the current page. */
    var found by mutableStateOf<Outcome.Records?>(null)
        private set

    var notice by mutableStateOf<Int?>(null)
        private set
    val busy get() = running != null

    private fun closeVisit() {
        found = null
        chosen = null
        page?.review?.close()
        page = null
        access?.retire()
        access = null
        entry?.reference?.close()
        entry = null
    }

    fun clear() {
        val job = running
        running = null
        job?.cancel()
        closeVisit()
        offer(emptyList())
    }

    private fun offer(listed: List<MobilePersonalUiaChoice>) {
        choices.forEach { it.selection.close() }
        choices = listed
    }

    /** One action at a time. A cancelled action touches nothing afterwards. */
    fun launch(scope: CoroutineScope, action: suspend DeviceMemoryServer.() -> Unit) {
        if (busy) return
        notice = null
        scope.launch(start = CoroutineStart.UNDISPATCHED) {
            val own = currentCoroutineContext().job
            running = own
            try {
                action(this@DeviceMemoryServer)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                if (running === own) notice = when (error) {
                    is MobileException.Revoked -> managementNotice(Status.REVOKED, null)
                    is MobileException.Denied -> managementNotice(Status.DENIED, null)
                    is MobileException.Busy -> managementNotice(Status.BUSY, null)
                    else -> R.string.uia_management_unavailable
                }
            } finally {
                if (running === own) running = null
            }
        }
    }

    suspend fun list() {
        closeVisit()
        val listed = connection.discoverPersonalUias(source)
        if (listed == null) {
            notice = R.string.uia_management_unavailable
            return
        }
        offer(listed)
        if (listed.isEmpty()) notice = R.string.device_memory_server_not_offered
        listed.singleOrNull()?.let { open(it) }
    }

    /** Neither selects the assistant nor touches an open conversation. */
    suspend fun open(choice: MobilePersonalUiaChoice) {
        closeVisit()
        val opened = connection.openPersonalUiaVisit(source, choice)
        if (opened == null) {
            notice = R.string.uia_management_unavailable
            return
        }
        var reference: MobilePersonalUiaSelection? = null
        var kept = false
        try {
            reference = opened.reference()
            val scope = connection.state.value.personalUiaReceiptScope()
            if (reference == null || scope == null) {
                notice = R.string.uia_management_unavailable
                return
            }
            // Held before the next suspension, so every way out can release it.
            access = opened
            entry = PersonalUiaEntry(scope, reference, source = source, verifiedName = choice.displayName)
            kept = true
        } finally {
            if (!kept) {
                opened.retire()
                reference?.close()
            }
        }
        if (overview()) chosen = choice
    }

    /** Sent once. The review of the last page is used up with it. */
    private suspend fun read(command: Command): MobilePersonalUiaOwnerPage? {
        val visit = access ?: return null
        val shown = entry ?: return null
        val last = page
        page = null
        found = null
        val now = SystemClock.elapsedRealtime()
        val reply = try {
            visit.ownerReview(shown, command, if (command == Command.Memory) null else last?.review)
        } finally {
            last?.review?.close()
        }
        if (reply == null || reply.status != Status.READY || reply.result == null) {
            reply?.review?.close()
            val status = reply?.status?.takeIf { it != Status.READY } ?: Status.UNAVAILABLE
            notice = managementNotice(status, null)
            return null
        }
        page = reply
        started = now
        return reply
    }

    private suspend fun overview(): Boolean {
        val rights = (read(Command.Memory)?.result as? Outcome.Sources)?.access ?: return false
        if (rights.release && rights.view) return true
        if (!rights.release) withoutServerMemory.add(source)
        closeVisit()
        notice = R.string.device_memory_server_not_offered
        return false
    }

    /** Only a current overview can start a search. */
    suspend fun search(query: String) {
        val last = page
        val current = last != null && last.result is Outcome.Sources &&
            remainingPersonalUiaGrant(started, last.validForMillis, SystemClock.elapsedRealtime()) > 0L
        if (current || overview()) found = read(Command.Search(query))?.result as? Outcome.Records
    }

    suspend fun next() {
        found = read(Command.Next)?.result as? Outcome.Records
    }

    fun idOf(row: MobileMemoryRow) = "server/${chosen?.instanceId}/${row.space}/${row.fact}"

    /** Only from a tap of the owner. The server is not asked. */
    fun pick(index: Int, row: MobileMemoryRow): DeviceMemoryPick? {
        val assistant = chosen ?: return null
        val fact = try {
            page?.review?.hostedFact(index.toUInt())
        } catch (_: IllegalStateException) {
            // The page closed between the tap and this call.
            null
        }
        if (fact == null) {
            notice = R.string.memory_pick_changed
            return null
        }
        val shown = fact.shown()
        return DeviceMemoryPick(
            MobileDeviceMemorySpace.PERSONAL, idOf(row), shown.revision, "${shown.space}/${shown.fact}",
            DeviceMemoryHosted(fact, assistant.displayName, shown.updated),
        )
    }
}

/** Entries of the connected server, closed until the owner opens them. Hidden without a server. */
@Composable
private fun DeviceMemoryServerSection(
    connection: HarwConnection,
    picks: List<DeviceMemoryPick>,
    open: Boolean,
    onOpen: (Boolean) -> Unit,
    onPick: (DeviceMemoryPick) -> Unit,
    onUnpick: (DeviceMemoryPick) -> Unit,
) {
    val state by connection.state.collectAsState()
    val source = personalUiaSource(state)
    if (source == null) {
        LaunchedEffect(Unit) { onOpen(false) }
        return
    }
    if (!open && source in withoutServerMemory) return
    HorizontalDivider()
    Text(stringResource(R.string.device_memory_server_title), style = MaterialTheme.typography.titleSmall)
    Text(
        stringResource(R.string.device_memory_server_detail),
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    if (!open) {
        TextButton(onClick = { onOpen(true) }) { Text(stringResource(R.string.device_memory_server_open)) }
        return
    }
    key(connection, source) {
        DeviceMemoryServerList(connection, source, picks, { onOpen(false) }, onPick, onUnpick)
    }
}

@Composable
private fun DeviceMemoryServerList(
    connection: HarwConnection,
    source: PersonalUiaSource,
    picks: List<DeviceMemoryPick>,
    onClose: () -> Unit,
    onPick: (DeviceMemoryPick) -> Unit,
    onUnpick: (DeviceMemoryPick) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val server = remember { DeviceMemoryServer(connection, source) }
    var query by remember { mutableStateOf("") }
    DisposableEffect(server, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                server.clear()
                onClose()
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            server.clear()
        }
    }
    LaunchedEffect(server) { server.launch(jobs) { list() } }
    val chosen = server.chosen
    val found = server.found
    if (server.choices.size > 1) {
        Text(stringResource(R.string.device_memory_server_choose), style = MaterialTheme.typography.bodySmall)
        for (choice in server.choices) {
            FilterChip(
                selected = choice === chosen,
                enabled = !server.busy,
                onClick = { server.launch(jobs) { open(choice) } },
                label = { Text(choice.displayName, maxLines = 1, overflow = TextOverflow.Ellipsis) },
            )
        }
    }
    if (chosen != null) {
        OutlinedTextField(
            value = query,
            onValueChange = { query = it },
            singleLine = true,
            isError = !validNoteText(query, query = true),
            label = { Text(stringResource(R.string.device_memory_server_search)) },
            modifier = Modifier.fillMaxWidth(),
        )
        TextButton(
            enabled = !server.busy && validNoteText(query, query = true),
            onClick = { server.launch(jobs) { search(query) } },
        ) { Text(stringResource(R.string.device_memory_server_find)) }
    }
    if (server.busy) Text(stringResource(R.string.device_memory_loading))
    val notice = server.notice
    if (notice != null) {
        StatusMessage(stringResource(notice), error = true)
        // Without an open assistant there is no search that could try again.
        if (chosen == null && !server.busy && notice != R.string.device_memory_server_not_offered) {
            TextButton(onClick = { server.launch(jobs) { list() } }) {
                Text(stringResource(R.string.device_memory_retry))
            }
        }
    }
    if (found == null) return
    if (found.partial) Text(stringResource(R.string.memory_partial), style = MaterialTheme.typography.bodySmall)
    if (found.rows.isEmpty()) Text(stringResource(R.string.device_memory_no_match))
    // An earlier server entry is replaced and needs no free place.
    val free = picks.count { it.hosted == null } < MaxDeviceMemoryPicks
    LazyColumn(Modifier.fillMaxWidth().heightIn(max = 240.dp)) {
        items(found.rows.size) { index ->
            val row = found.rows[index]
            val held = picks.firstOrNull { it.hosted != null && it.id == server.idOf(row) && it.revision == row.revision }
            val allowed = held != null || free
            Row(
                Modifier.fillMaxWidth()
                    .toggleable(held != null, enabled = allowed, role = Role.Checkbox) {
                        if (held != null) onUnpick(held) else server.pick(index, row)?.let(onPick)
                    }
                    .padding(vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
                horizontalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Checkbox(checked = held != null, onCheckedChange = null, enabled = allowed)
                Column {
                    Text("${row.space}/${row.fact}", maxLines = 2, overflow = TextOverflow.Ellipsis)
                    Text(
                        stringResource(
                            R.string.device_memory_row_detail,
                            personalUiaTimestamp(row.updated), row.revision.toString(),
                        ),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                    )
                }
            }
        }
    }
    if (found.more) TextButton(enabled = !server.busy, onClick = { server.launch(jobs) { next() } }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DeviceMemorySheet(
    picks: List<DeviceMemoryPick>,
    route: DeviceMemoryRoute?,
    hosted: Boolean,
    onPick: (DeviceMemoryPick) -> Unit,
    onUnpick: (DeviceMemoryPick) -> Unit,
    onDismiss: () -> Unit,
) {
    var query by remember { mutableStateOf("") }
    var reload by remember { mutableStateOf(0) }
    val found = rememberDeviceMemoryRows(query, reload)
    val onDevice = route?.destination?.onDevice
    // Never creates the connection. Without one there is no server to show.
    val connection = if (hosted) (LocalContext.current.applicationContext as? HarwApplication)?.existingConnection else null
    var serverOpen by remember { mutableStateOf(false) }
    val scroll = rememberScrollState()
    ModalBottomSheet(
        onDismissRequest = onDismiss,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
    ) {
        Column(
            // The open server group can need more height than the screen has.
            Modifier.fillMaxWidth().then(if (serverOpen) Modifier.verticalScroll(scroll) else Modifier)
                .padding(horizontal = 16.dp).navigationBarsPadding(),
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
                else -> LazyColumn(Modifier.fillMaxWidth().heightIn(max = if (serverOpen) 160.dp else 420.dp)) {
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
            if (connection != null) DeviceMemoryServerSection(
                connection, picks, serverOpen, onOpen = { serverOpen = it }, onPick = onPick, onUnpick = onUnpick,
            )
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
