package dev.harw.mobile

import android.content.Context
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Bookmarks
import androidx.compose.material.icons.outlined.Groups
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.CloudAssistantAccess
import uniffi.harw_mobile_ffi.MobileCloudAssistantSnapshot
import uniffi.harw_mobile_ffi.MobileCloudAssistantStatus
import uniffi.harw_mobile_ffi.MobileCloudAssistantTurn
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.ServerProfile

/** Identity object: never reusable for a different profile or link generation. */
internal class CloudAssistantTarget(
    val profile: ServerProfile,
    val generation: Long,
    val access: CloudAssistantAccess,
    val recallSupported: Boolean = false,
    val sharedSupported: Boolean = false,
    val sharedDeviceFingerprint: String? = null,
    val modelsSupported: Boolean = false,
)

internal sealed interface CloudAssistantCommand {
    data object Status : CloudAssistantCommand
    data object Provision : CloudAssistantCommand
    data object Revoke : CloudAssistantCommand
    // Immutable in-memory delivery attempt. Retrying uses the exact same request, not
    // a new read of composer/selection state. The default remains the legacy send.
    class Submit(val id: String, val text: String, recallIds: List<String> = emptyList(), val model: String? = null) : CloudAssistantCommand {
        val recallMessageIds: List<String> = recallIds.toList()
    }
}

private const val AssistantPromptBytes = 8 * 1024
private const val AssistantRecallBytes = 8 * 1024
private const val AssistantRecallTurns = 4

/** Reserved by the server for its summary of older exchanges. It is not a message and cannot be recalled. */
internal const val CloudSummaryId = "summary"

internal const val CloudFollowUps = "assistant:cloud"
internal const val SharedFollowUps = "assistant:cloud-shared"
internal fun personalFollowUps(instanceId: String) = "assistant:personal:$instanceId"

/** Model and recalled exchanges as shown when this message was written. Memory only. */
internal class AssistantSendChoice(val model: String?, recallIds: List<String>) {
    val recallIds: List<String> = recallIds.toList()
}

/** The protected file of one assistant conversation. */
internal interface AssistantFollowUpStorage {
    /** Null if nothing is saved or it cannot be read. */
    suspend fun load(): FollowUpQueue?
    suspend fun save(queue: FollowUpQueue): Boolean
    suspend fun clear()

    /** A revoked room must also lose waiting messages saved by another window. */
    suspend fun purgeQueue(): Boolean {
        clear()
        return true
    }

    /** Waiting lists maintain an independent view of the file in each window. */
    suspend fun readQueue(): FollowUpLoad = load()?.let { FollowUpLoad.Found(it) } ?: FollowUpLoad.Missing
    suspend fun writeQueue(queue: FollowUpQueue, undoUnconfirmed: Boolean = false): QueueWrite {
        if (queue.items.isEmpty()) clear() else if (!save(queue)) return QueueWrite.Rejected
        return QueueWrite.Saved
    }
}

private class SavedFollowUps(
    private val store: DeviceStore,
    private val target: FollowUpKey,
    private val sessions: FollowUps,
) : AssistantFollowUpStorage {
    private val reset = sessions.resets
    private val window by lazy { store.followUps.QueueWindow(target) }

    override suspend fun load(): FollowUpQueue? =
        onDisk(null) { (store.followUps.load(target) as? FollowUpLoad.Found)?.queue }

    override suspend fun save(queue: FollowUpQueue): Boolean = onDisk(false) {
        // A late write must not bring back what a removed profile or setup left behind.
        check(reset == sessions.resets && !store.hasPendingReset())
        store.followUps.save(target, queue)
        true
    }

    override suspend fun clear() = onDisk(Unit) { store.followUps.delete(target) }

    override suspend fun purgeQueue(): Boolean = onDisk(false) {
        check(reset == sessions.resets && !store.hasPendingReset())
        window.purge()
    }

    override suspend fun readQueue(): FollowUpLoad = onDisk<FollowUpLoad>(FollowUpLoad.Unreadable) {
        check(reset == sessions.resets && !store.hasPendingReset())
        window.load()
    }

    override suspend fun writeQueue(queue: FollowUpQueue, undoUnconfirmed: Boolean): QueueWrite = onDisk(QueueWrite.Rejected) {
        check(reset == sessions.resets && !store.hasPendingReset())
        window.save(queue, undoUnconfirmed)
    }

    private suspend fun <T> onDisk(failed: T, use: () -> T): T = withContext(Dispatchers.IO) {
        try {
            SharedStorageLock.withLock { use() }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            failed
        }
    }
}

/** Null while the owner is not completely known. The messages then stay in memory. */
internal fun assistantFollowUpStorage(
    context: Context, connection: HarwConnection, id: String,
): AssistantFollowUpStorage? {
    val target = FollowUpKey.of(ChatFileSlot(ChatFileOwner.of(connection.state.value), id)) ?: return null
    // The files share one lock and one key, so this store is the same as that of the session chats.
    return SavedFollowUps(DeviceStore(context.applicationContext), target, connection.followUps)
}

/**
 * The next messages of one assistant conversation. Only [begin] admits a delivery, and only after it was
 * saved as open. Without [storage] nothing survives this object. Runs on the main thread.
 */
internal class AssistantFollowUps(
    private val storage: AssistantFollowUpStorage?,
    val accepts: (String) -> Boolean,
) {
    private val saving = Mutex()
    private var cleared = Any()
    private var queue by mutableStateOf(FollowUpQueue())
    private var hidden by mutableStateOf(false)
    private val choices = HashMap<String, AssistantSendChoice>()
    private val busy = HashMap<String, Int>()
    // These may have reached the host, so a later Busy proves nothing.
    private val delivered = HashSet<String>()
    private val checked = HashSet<String>()
    private val checkedAgain = HashSet<String>()
    private var missing by mutableStateOf(emptySet<String>())

    val items: List<FollowUp> get() = if (hidden) emptyList() else queue.items
    var loaded by mutableStateOf(false)
        private set
    var adding by mutableStateOf(false)
        private set
    private var moving by mutableStateOf(false)
    private var clearing by mutableStateOf(false)
    var clearFailed by mutableStateOf(false)
        private set
    var storageWarning by mutableStateOf<Int?>(null)
        private set
    // If handing off to the editor AND restoring the file both fail, a reload
    // can remove the last copy. Keep it apart from anything that can be sent.
    var recovery by mutableStateOf<FollowUp?>(null)
        private set
    private var reloading by mutableStateOf(false)
    val canReload get() = storage != null && loaded && !clearing && !clearFailed && !adding && !moving && !hidden && !reloading &&
        storageWarning != null && queue.items.none { it.state == FollowUpState.Sending }
    /** Why a paused message was not sent, as a string resource. */
    var reasons by mutableStateOf(emptyMap<String, Int>())
        private set
    var stoppedText by mutableStateOf<String?>(null)
        private set
    val durable: Boolean get() = storage != null
    val full: Boolean get() = queue.items.size >= MaxFollowUps
    private val canChange: Boolean get() = loaded && !clearing && !clearFailed && !hidden && !adding && !moving && !reloading && storageWarning == null
    val canMove: Boolean get() = canChange && recovery == null
    val canAdd: Boolean get() = canChange && !full
    val unresolved: Boolean get() = queue.items.any { it.state == FollowUpState.Uncertain }

    fun item(id: String): FollowUp? = queue.items.firstOrNull { it.id == id }
    fun choice(id: String): AssistantSendChoice? = choices[id]

    /** Earlier definite refusals of this ID because the assistant was busy. */
    fun busyTries(id: String): Int = busy[id] ?: 0
    fun onlyBusy(id: String): Boolean = id !in delivered

    /** The same ID is offered only with its exact choice, and after a read that did not show it. */
    fun canResend(id: String): Boolean =
        id in missing && id in choices && item(id)?.state == FollowUpState.Uncertain

    /** Its ID may already stand for the present text at the host. */
    fun canEdit(id: String): Boolean =
        !moving && id !in delivered && item(id)?.state.let { it == FollowUpState.Waiting || it == FollowUpState.Paused }

    fun next(): FollowUp? = if (hidden || adding || moving || reloading || storageWarning != null) null else queue.nextToSend()

    suspend fun load() {
        if (loaded) return
        val visit = cleared
        saving.withLock {
            if (loaded) return@withLock
            val stored = storage?.readQueue() ?: FollowUpLoad.Missing
            if (visit === cleared && queue.items.isEmpty()) adopt(stored)
        }
        loaded = true
    }

    /** Explicit recovery after a conflict. The composer lives outside this queue. */
    suspend fun reload() {
        if (!canReload || storage == null) return
        val visit = cleared
        reloading = true
        try {
            // Once the file guard observes a new revision, adopt that same view before
            // another change can be saved, even if the warning leaves composition.
            withContext(NonCancellable) {
                saving.withLock {
                    if (hidden || visit !== cleared) return@withLock
                    val stored = storage.readQueue()
                    if (!hidden && visit === cleared) adopt(stored)
                }
            }
        } finally {
            reloading = false
        }
    }

    private fun adopt(stored: FollowUpLoad) {
        if (stored === FollowUpLoad.Unreadable) {
            storageWarning = R.string.follow_up_unreadable
            return
        }
        val restored = (stored as? FollowUpLoad.Found)?.queue?.restored() ?: FollowUpQueue()
        queue.items.forEach { old ->
            if (restored.items.none { it.id == old.id && it.text == old.text }) forget(old.id)
        }
        queue = restored
        forgetRestoredCopy(restored)
        queue.items.filter { it.state == FollowUpState.Uncertain }.forEach { delivered += it.id }
        storageWarning = null
    }

    private fun forgetRestoredCopy(saved: FollowUpQueue) {
        val copy = recovery ?: return
        if (saved.items.any { it.id == copy.id && it.text == copy.text }) recovery = null
    }

    /** The copy belongs to this visit only. Stale taps cannot read or dismiss a later message. */
    fun copyRecovery(displayed: FollowUp, copy: (String) -> Boolean): Boolean {
        if (hidden || recovery !== displayed) return false
        return copy(displayed.text)
    }

    fun dismissRecovery(displayed: FollowUp) {
        if (recovery === displayed) recovery = null
    }

    suspend fun add(text: String, choice: AssistantSendChoice = AssistantSendChoice(null, emptyList())): Boolean {
        if (!canAdd || text.isBlank() || !accepts(text)) return false
        val item = FollowUp(UUID.randomUUID().toString(), text)
        val visit = cleared
        adding = true
        try {
            return withContext(NonCancellable) {
                saving.withLock {
                    if (hidden || full || visit !== cleared) return@withLock false
                    // Never let the dispatcher see the provisional item. A stale writer or a
                    // failed save leaves the text in the composer, with no second copy to send.
                    val result = persist(queue.add(item))
                    if (visit !== cleared || result == QueueWrite.Rejected) return@withLock false
                    choices[item.id] = choice
                    // An earlier delivery might have settled while the file was being written.
                    // Its own save follows this one and must include the newly admitted item.
                    queue = queue.add(item)
                    // Replacement succeeded, but syncing its directory failed. Keep one paused
                    // copy, require a readback and never release it to the dispatcher here.
                    if (result == QueueWrite.Unconfirmed) queue = queue.with(item.id, FollowUpState.Paused)
                    true
                }
            }
        } finally {
            adding = false
        }
    }

    suspend fun edit(id: String, text: String): Boolean {
        if (!canEdit(id) || text.isBlank() || !accepts(text)) return false
        return withContext(NonCancellable) {
            saving.withLock {
                if (!canEdit(id) || reloading || storageWarning != null) return@withLock false
                if (persist(queue.edit(id, text)) != QueueWrite.Saved || !canEdit(id)) return@withLock false
                queue = queue.edit(id, text)
                reasons = reasons - id
                true
            }
        }
    }

    suspend fun remove(id: String) {
        if (moving || reloading || storageWarning != null) return
        val before = queue
        val after = before.remove(id)
        if (after === before) return
        queue = after
        if (save()) forget(id) else if (queue === after) queue = before
    }

    /** Hand a message to an empty composer only after the file changed. A denied
     * replacement must never leave the same text in both the queue and the editor. */
    suspend fun moveToDraft(displayed: FollowUp, use: (String) -> Boolean) {
        if (!canMove || item(displayed.id) !== displayed) return
        val caller = currentCoroutineContext()
        val visit = cleared
        moving = true
        try {
            withContext(NonCancellable) {
                saving.withLock {
                    if (!caller.isActive || hidden || visit !== cleared || storageWarning != null ||
                        item(displayed.id) !== displayed) return@withLock
                    val remaining = queue.remove(displayed.id)
                    if (remaining === queue) return@withLock
                    val result = persist(remaining)
                    if (result == QueueWrite.Rejected || visit !== cleared || item(displayed.id) !== displayed) return@withLock
                    // A directory sync failure follows a completed replacement. The list
                    // stays blocked until reload, but the removed text must survive once.
                    if (caller.isActive && !hidden && use(displayed.text)) {
                        queue = queue.remove(displayed.id)
                        forget(displayed.id)
                    } else {
                        // The owner typed meanwhile, changed chats or closed this screen.
                        // Keep the original in its place. Never overwrite another writer.
                        val restored = persist(queue, undoUnconfirmed = result == QueueWrite.Unconfirmed)
                        if (restored != QueueWrite.Saved && !hidden && visit === cleared && item(displayed.id) === displayed) {
                            recovery = displayed
                        }
                    }
                }
            }
        } finally {
            moving = false
        }
    }

    suspend fun resume() {
        if (moving || reloading || hidden) return
        reasons = emptyMap()
        queue = queue.resume()
        save()
    }

    fun canResumeCloud(displayed: List<FollowUp>, choice: AssistantSendChoice?): Boolean =
        canChange && displayed == items &&
            displayed.any { it.state == FollowUpState.Paused } &&
            (choice != null || displayed.none { it.state == FollowUpState.Paused && it.id !in choices })

    /** A restored message has no saved choice. Capture the displayed selection at the tap,
     * even if another answer or a delivery check will hold up this batch for a while. */
    suspend fun resumeCloud(displayed: List<FollowUp>, choice: AssistantSendChoice?) {
        if (!canResumeCloud(displayed, choice)) return
        if (choice != null) displayed.forEach { item ->
            if (item.state == FollowUpState.Paused && item.id !in choices) choices[item.id] = choice
        }
        resume()
    }

    suspend fun pauseAll() {
        queue = queue.pauseAll()
        save()
    }

    /** True only after the open delivery was saved. Otherwise nothing may be sent. */
    suspend fun begin(id: String): Boolean {
        if (next()?.id != id) return false
        queue = queue.with(id, FollowUpState.Sending)
        reasons = reasons - id
        if (save()) {
            missing = missing - id
            return item(id)?.state == FollowUpState.Sending
        }
        queue = queue.with(id, unsent(id))
        reasons = reasons + (id to R.string.assistant_follow_up_not_saved)
        return false
    }

    suspend fun confirmed(id: String) = change(id) { it.accepted(id) }

    /** A definite refusal. The messages behind it wait until the user decides. */
    suspend fun refused(id: String, reason: Int) {
        if (item(id) == null) return
        reasons = reasons + (id to reason)
        change(id) { it.with(id, unsent(id)) }
    }

    suspend fun retryLater(id: String) {
        busy[id] = busyTries(id) + 1
        change(id) { it.released(id) }
    }

    /** Nothing was sent, for a reason that says nothing about the message. */
    suspend fun release(id: String) = change(id) { it.released(id) }

    suspend fun unclear(id: String) {
        delivered += id
        change(id) { it.uncertain(id, null) }
    }

    suspend fun stopped(id: String) {
        val text = item(id)?.text ?: return
        change(id) { it.accepted(id) }
        stoppedMessage(text)
    }

    /** Also for a message that was never in this list. */
    suspend fun stoppedMessage(text: String) {
        if (!hidden) stoppedText = text
        pauseAll()
    }

    fun closeStopped() { stoppedText = null }

    /** [ids] come from a history read after the delivery ended. */
    suspend fun confirmFrom(ids: Set<String>) {
        val open = queue.items.filter { it.state == FollowUpState.Uncertain }.map { it.id }
        missing = open.filterTo(HashSet()) { it !in ids }
        val found = open.filter { it in ids }
        if (found.isEmpty()) return
        queue = found.fold(queue) { rest, id -> rest.accepted(id) }
        found.forEach(::forget)
        save()
    }

    /** The ID belongs to another text, so this one stays in its place as a new message. */
    suspend fun replace(id: String, reason: Int) {
        val fresh = UUID.randomUUID().toString()
        choices[fresh] = choices[id] ?: AssistantSendChoice(null, emptyList())
        reasons = reasons + (fresh to reason)
        change(id) { old ->
            old.copy(items = old.items.map { if (it.id == id) FollowUp(fresh, it.text, state = FollowUpState.Paused) else it })
        }
    }

    /** Only on a tap. The saved state stays unclear until [begin] saves it again. */
    fun resend(id: String) {
        if (moving || reloading || storageWarning != null || !canResend(id)) return
        checked -= id
        checkedAgain -= id
        queue = queue.with(id, FollowUpState.Waiting)
    }

    /** One automatic read after an unclear delivery and one at the next foreground. Later only the user asks. */
    fun takeCheck(foreground: Boolean): Boolean {
        val used = if (foreground) checkedAgain else checked
        return queue.items.filter { it.state == FollowUpState.Uncertain }.count { used.add(it.id) } > 0
    }

    /** Called only after confirmed loss of room access or an explicit retry of that cleanup.
     * Hide private data immediately. Normal removal of the final item still compares the file. */
    suspend fun clear() {
        if (clearing) return
        clearing = true
        clearFailed = false
        cleared = Any()
        loaded = true
        storageWarning = null
        queue.items.forEach { forget(it.id) }
        queue = FollowUpQueue()
        stoppedText = null
        recovery = null
        try {
            withContext(NonCancellable) {
                saving.withLock {
                    clearFailed = storage?.purgeQueue() == false
                    storageWarning = if (clearFailed) R.string.assistant_follow_up_clear_failed else null
                }
            }
        } finally {
            clearing = false
        }
    }

    /** Drops what is shown. The outcome of a running delivery can still be saved. */
    fun hide() {
        hidden = true
        stoppedText = null
        recovery = null
        reasons = emptyMap()
    }

    private suspend fun change(id: String, step: (FollowUpQueue) -> FollowUpQueue) {
        if (item(id) == null) return
        queue = step(queue)
        if (item(id) == null) forget(id)
        save()
    }

    private fun forget(id: String) {
        choices -= id
        busy -= id
        delivered -= id
        checked -= id
        checkedAgain -= id
        reasons = reasons - id
        missing = missing - id
    }

    /** A refused resend proves nothing about the first delivery, so that stays unclear. */
    private fun unsent(id: String) = if (id in delivered) FollowUpState.Uncertain else FollowUpState.Paused

    /** Leaving the screen must not drop a change. Each save takes the newest queue. */
    private suspend fun save(): Boolean = withContext(NonCancellable) {
        saving.withLock { !clearing && !clearFailed && persist(queue) == QueueWrite.Saved }
    }

    private suspend fun persist(current: FollowUpQueue, undoUnconfirmed: Boolean = false): QueueWrite {
        if (storage == null) return QueueWrite.Saved
        // An earlier delivery must still count after a restart, also while its resend waits.
        val result = storage.writeQueue(current.copy(items = current.items.map {
            if (it.id in delivered && it.state != FollowUpState.Sending) it.copy(state = FollowUpState.Uncertain) else it
        }), undoUnconfirmed)
        if (result == QueueWrite.Saved) forgetRestoredCopy(current)
        storageWarning = when (result) {
            QueueWrite.Saved -> null
            QueueWrite.Rejected -> R.string.assistant_follow_up_queue_changed
            QueueWrite.Unconfirmed -> R.string.assistant_follow_up_queue_unconfirmed
        }
        return result
    }

    private fun FollowUpQueue.with(id: String, state: FollowUpState): FollowUpQueue =
        copy(items = items.map { if (it.id == id) it.copy(state = state) else it })
}

internal enum class CloudSendEnd { Stopped, Retry, Refused, Unclear, Denied, LinkLost }

/**
 * An accepted stop of this app wins over every error, because the host then saves neither message nor reply.
 * Server text never decides. [onlyBusyBefore]: this ID never got anything but Busy; [tries] counts this one.
 */
internal fun cloudSendEnd(
    error: Exception, stopAccepted: Boolean, onlyBusyBefore: Boolean, tries: Int,
): CloudSendEnd = when {
    stopAccepted -> CloudSendEnd.Stopped
    // The host also answers Busy for an ID it has already recorded.
    error is MobileException.Busy -> when {
        !onlyBusyBefore -> CloudSendEnd.Unclear
        tries < MaxFollowUpTries -> CloudSendEnd.Retry
        else -> CloudSendEnd.Refused
    }
    error is MobileException.Disconnected || error is MobileException.Revoked -> CloudSendEnd.LinkLost
    error is MobileException.Denied -> CloudSendEnd.Denied
    else -> CloudSendEnd.Unclear
}

internal fun assistantBusyDelay(tries: Int): Long = if (tries <= 1) 2_000L else 4_000L

/** The exchanges that can be recalled. Without the summary, so it can neither be chosen nor sent. */
private fun cloudTurnBytes(turns: List<MobileCloudAssistantTurn>): Map<String, Int> =
    turns.filter { it.clientMessageId != CloudSummaryId }.associate {
        it.clientMessageId to (it.text.toByteArray(Charsets.UTF_8).size + it.answer.toByteArray(Charsets.UTF_8).size)
    }

/** A waiting message can outlive its model or its exchanges. */
internal fun cloudChoiceValid(
    choice: AssistantSendChoice, models: List<String>?, turnBytes: Map<String, Int>, supported: Boolean = true,
): Boolean =
    cloudModelConfirmed(choice.model, models, supported) &&
        choice.recallIds.size <= AssistantRecallTurns && choice.recallIds.all(turnBytes::containsKey) &&
        choice.recallIds.sumOf { turnBytes[it] ?: 0 } <= AssistantRecallBytes

/** Null selection means plain chat. An incomplete selection is never silently shortened. */
internal fun cloudComposerChoice(
    model: String?, models: List<String>?, modelsSupported: Boolean,
    selection: Set<String>?, recallSupported: Boolean, turnBytes: Map<String, Int>,
): AssistantSendChoice? {
    if (selection != null && (!recallSupported || selection.isEmpty() || !turnBytes.keys.containsAll(selection))) return null
    val ids = if (selection == null) emptyList() else turnBytes.keys.filter { it in selection }
    return AssistantSendChoice(model, ids).takeIf { cloudChoiceValid(it, models, turnBytes, modelsSupported) }
}

/** The stop request of one running reply. It never ends the send itself, whose real result still counts. */
internal class AssistantStop(val id: String) {
    private var job: Job? = null
    var pending by mutableStateOf(false)
        private set
    var accepted by mutableStateOf(false)
        private set
    var notice by mutableStateOf<Int?>(null)
        private set

    fun request(scope: CoroutineScope, cancel: suspend () -> Boolean, onAccepted: suspend () -> Unit) {
        if (pending || accepted) return
        pending = true
        notice = null
        job = scope.launch {
            try {
                if (cancel()) {
                    accepted = true
                    onAccepted()
                } else {
                    notice = R.string.assistant_follow_up_stop_refused
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                notice = R.string.assistant_follow_up_stop_unconfirmed
            } finally {
                pending = false
            }
        }
    }

    /** Waits for an open request, then tells whether the host accepted the stop. */
    suspend fun settle(): Boolean {
        job?.join()
        return accepted
    }
}

internal suspend fun awaitState(condition: () -> Boolean) {
    while (!condition()) snapshotFlow(condition).first { it }
}

/** One message at a time. [deliver] must not leave a message ready to send again without waiting. */
internal suspend fun dispatchFollowUps(
    followUps: AssistantFollowUps, ready: () -> Boolean, deliver: suspend (String) -> Unit,
) {
    while (true) {
        deliver(snapshotFlow { followUps.next()?.id?.takeIf { ready() } }.filterNotNull().first())
    }
}

/** Runs [check] once each time the app comes back to the foreground. */
@Composable
internal fun AssistantForegroundCheck(lifecycle: Lifecycle, owner: Any, check: suspend () -> Unit) {
    val scope = rememberCoroutineScope()
    val current by rememberUpdatedState(check)
    DisposableEffect(lifecycle, owner) {
        var paused = false
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) paused = true
            else if (event == Lifecycle.Event.ON_RESUME && paused) {
                paused = false
                scope.launch { current() }
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
}

/** The message whose text is being changed. Nothing is sent while it is open. */
internal class AssistantFollowUpEdit(val id: String, text: String) {
    var text by mutableStateOf(text)
        private set
    var saving by mutableStateOf(false)
        private set

    fun update(value: String) {
        if (!saving) text = value
    }

    suspend fun save(write: suspend (String, String) -> Boolean): Boolean {
        if (saving) return false
        val submitted = text
        saving = true
        return try {
            write(id, submitted)
        } finally {
            saving = false
        }
    }
}

@Composable
internal fun AssistantQueueWarning(followUps: AssistantFollowUps, canCopy: () -> Boolean = { false }) {
    followUps.recovery?.let { AssistantMessageRecovery(followUps, it, canCopy) }
    val message = followUps.storageWarning ?: return
    val scope = rememberCoroutineScope()
    if (followUps.recovery == null) Text(
        stringResource(message),
        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
    if (followUps.clearFailed) {
        TextButton(onClick = {
            scope.launch(start = CoroutineStart.UNDISPATCHED) { if (followUps.clearFailed) followUps.clear() }
        }) {
            Text(stringResource(R.string.assistant_follow_up_retry_clear))
        }
    } else {
        TextButton(enabled = followUps.canReload, onClick = { scope.launch { followUps.reload() } }) {
            Text(stringResource(R.string.assistant_follow_up_reload_queue))
        }
    }
}

/** The next messages of any assistant chat, in their order. [details] adds what one chat knows about an item. */
@Composable
internal fun AssistantFollowUpList(
    items: List<FollowUp>,
    reasons: Map<String, Int>,
    edit: AssistantFollowUpEdit?,
    onEdit: (AssistantFollowUpEdit?) -> Unit,
    accepts: (String) -> Boolean,
    onSave: suspend (String, String) -> Boolean,
    onRemove: (String) -> Unit,
    onResume: () -> Unit,
    onUseAsNew: (FollowUp) -> Unit,
    canUseAsNew: Boolean,
    onCheck: (String) -> Unit,
    canCheck: Boolean,
    canResume: Boolean = true,
    canEdit: (String) -> Boolean = { true },
    canResend: (String) -> Boolean = { false },
    resendLabel: Int = R.string.cloud_screen_resend,
    onResend: (String) -> Unit = {},
    note: Int? = null,
    keyboard: KeyboardOptions = KeyboardOptions.Default,
    details: @Composable (FollowUp) -> Unit = {},
) {
    // A message can be settled while its text is being changed.
    if (edit != null && items.none { it.id == edit.id }) LaunchedEffect(edit) { onEdit(null) }
    if (items.isEmpty()) return
    Column(
        Modifier.fillMaxWidth().heightIn(max = 160.dp).verticalScroll(rememberScrollState()),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        Text(stringResource(R.string.assistant_follow_up_title), style = MaterialTheme.typography.labelLarge)
        note?.let { Text(stringResource(it), style = MaterialTheme.typography.bodySmall) }
        if (items.size >= MaxFollowUps) {
            Text(stringResource(R.string.assistant_follow_up_full, MaxFollowUps), style = MaterialTheme.typography.bodySmall)
        }
        if (items.any { it.state == FollowUpState.Paused }) {
            TextButton(enabled = canResume, onClick = onResume) { Text(stringResource(R.string.assistant_follow_up_resume)) }
        }
        items.forEach { item ->
            val reason = reasons[item.id]
            Column {
                Text(item.text, maxLines = 3, overflow = TextOverflow.Ellipsis)
                Text(
                    stringResource(when (item.state) {
                        FollowUpState.Waiting -> R.string.assistant_follow_up_waiting
                        FollowUpState.Paused -> R.string.assistant_follow_up_paused
                        FollowUpState.Sending -> R.string.assistant_follow_up_sending
                        FollowUpState.Uncertain -> R.string.assistant_follow_up_uncertain
                    }),
                    style = MaterialTheme.typography.labelMedium,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                )
                details(item)
                if (reason != null) Text(stringResource(reason), style = MaterialTheme.typography.bodySmall)
                if (item.state == FollowUpState.Uncertain) {
                    Text(stringResource(R.string.assistant_follow_up_uncertain_note), style = MaterialTheme.typography.bodySmall)
                    TextButton(enabled = canCheck, onClick = { onCheck(item.id) }) {
                        Text(stringResource(R.string.assistant_follow_up_check))
                    }
                    if (canResend(item.id)) TextButton(onClick = { onResend(item.id) }) { Text(stringResource(resendLabel)) }
                }
                if (item.state == FollowUpState.Uncertain || reason == R.string.assistant_follow_up_choice_invalid) {
                    TextButton(enabled = canUseAsNew, onClick = { onUseAsNew(item) }) {
                        Text(stringResource(R.string.assistant_follow_up_as_new))
                    }
                }
                if (item.state != FollowUpState.Sending) Row {
                    if (item.state != FollowUpState.Uncertain && canEdit(item.id)) {
                        TextButton(onClick = { onEdit(AssistantFollowUpEdit(item.id, item.text)) }) {
                            Text(stringResource(R.string.assistant_follow_up_edit))
                        }
                    }
                    TextButton(onClick = { onRemove(item.id) }) { Text(stringResource(R.string.assistant_follow_up_remove)) }
                }
            }
        }
    }
    if (edit != null) AssistantFollowUpEditor(edit, accepts, keyboard, onSave, onClose = { onEdit(null) })
}

@Composable
private fun AssistantFollowUpEditor(
    edit: AssistantFollowUpEdit,
    accepts: (String) -> Boolean,
    keyboard: KeyboardOptions,
    onSave: suspend (String, String) -> Boolean,
    onClose: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var refused by remember(edit) { mutableStateOf(false) }
    val valid = edit.text.isBlank() || accepts(edit.text)
    HarwAlertDialog(
        onDismissRequest = { if (!edit.saving) onClose() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.Inherit),
        title = { Text(stringResource(R.string.assistant_follow_up_edit_title)) },
        text = {
            // A dialog brings its own registry. Nothing of a private message goes into Android's saved state.
            CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                OutlinedTextField(
                    value = edit.text,
                    readOnly = edit.saving,
                    onValueChange = { edit.update(it); refused = false },
                    isError = !valid || refused,
                    supportingText = if (valid && !refused) null
                    else ({ Text(stringResource(if (valid) R.string.assistant_follow_up_queue_changed else R.string.assistant_follow_up_invalid)) }),
                    keyboardOptions = keyboard,
                    maxLines = 6,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        },
        confirmButton = {
            TextButton(enabled = !edit.saving && edit.text.isNotBlank() && valid, onClick = {
                if (!edit.saving) scope.launch(start = CoroutineStart.UNDISPATCHED) {
                    if (edit.save(onSave)) onClose() else refused = true
                }
            }) { Text(stringResource(R.string.assistant_follow_up_save)) }
        },
        dismissButton = {
            TextButton(enabled = !edit.saving, onClick = { if (!edit.saving) onClose() }) {
                Text(stringResource(R.string.common_cancel))
            }
        },
    )
}

/** A stopped reply is an ordinary outcome, so this uses no error colour. */
@Composable
internal fun AssistantStoppedNotice(
    text: String?,
    canUse: Boolean,
    onUse: (String) -> Unit,
    onClose: () -> Unit,
    stopped: Boolean = true,
) {
    if (text == null) return
    Column(Modifier.fillMaxWidth().semantics { liveRegion = LiveRegionMode.Polite }) {
        if (stopped) Text(stringResource(R.string.assistant_follow_up_stopped))
        Text(stringResource(R.string.assistant_follow_up_stopped_text), style = MaterialTheme.typography.bodySmall)
        Row {
            TextButton(enabled = canUse, onClick = { onUse(text) }) {
                Text(stringResource(R.string.assistant_follow_up_use_again))
            }
            TextButton(onClick = onClose) { Text(stringResource(R.string.assistant_follow_up_close)) }
        }
    }
}

/** [supported] is null until this connection was asked. Without [again] one unsuccessful stop is the last one. */
@Composable
internal fun AssistantStopButton(stop: AssistantStop, supported: Boolean?, again: Boolean = true, onStop: () -> Unit) {
    val stopping = stop.pending || stop.accepted
    OutlinedButton(enabled = supported == true && !stopping && (again || stop.notice == null), onClick = onStop) {
        Text(stringResource(if (stopping) R.string.assistant_follow_up_stopping else R.string.assistant_follow_up_stop))
    }
}

@Composable
internal fun AssistantStopNote(stop: AssistantStop, supported: Boolean?) {
    val note = if (supported == false) R.string.assistant_follow_up_stop_unsupported else stop.notice
    if (note != null) Text(
        stringResource(note),
        style = MaterialTheme.typography.bodySmall,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
}

/** The server's summary of older exchanges, under a heading of this app instead of the server's text. */
@Composable
internal fun CloudSummaryTurn(summary: String) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(stringResource(R.string.cloud_assistant_summary), style = MaterialTheme.typography.labelLarge)
        MarkdownText(summary, confidential = true)
    }
}

/** A separate route. No session composer, saved input, import, attachment, tool, or local fallback. */
@Composable
internal fun CloudAssistantScreen(
    owner: CloudAssistantTarget,
    connection: HarwConnection,
    cloudState: WorkspaceState,
    onOpenSession: (String) -> Boolean,
    onBack: () -> Unit,
) {
    BackHandler(onBack = onBack)
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val followUps = remember(owner) {
        AssistantFollowUps(assistantFollowUpStorage(context, connection, CloudFollowUps)) {
            it.toByteArray(Charsets.UTF_8).size <= AssistantPromptBytes
        }
    }
    var management by remember(owner) { mutableStateOf<CloudAssistantCommand?>(CloudAssistantCommand.Status) }
    var statusRead by remember(owner) { mutableStateOf(false) }
    var sendingId by remember(owner) { mutableStateOf<String?>(null) }
    var sendsEnded by remember(owner) { mutableIntStateOf(0) }
    var stop by remember(owner) { mutableStateOf<AssistantStop?>(null) }
    var stopSupported by remember(owner) { mutableStateOf<Boolean?>(null) }
    var edit by remember(owner) { mutableStateOf<AssistantFollowUpEdit?>(null) }
    var snapshot by remember(owner) { mutableStateOf<MobileCloudAssistantSnapshot?>(null) }
    var draft by remember(owner) { mutableStateOf("") }
    var notice by remember(owner) { mutableStateOf<Int?>(null) }
    var confirmation by remember(owner) { mutableStateOf<CloudAssistantCommand?>(null) }
    var searching by remember(owner) { mutableStateOf(false) }
    var recallMode by remember(owner) { mutableStateOf(false) }
    var selectedRecall by remember(owner) { mutableStateOf(emptySet<String>()) }
    var openSharedRoom by remember(owner) { mutableStateOf(false) }
    var toolsOpen by remember(owner) { mutableStateOf(false) }
    BackHandler(enabled = toolsOpen && !openSharedRoom && snapshot?.status == MobileCloudAssistantStatus.READY) { toolsOpen = false }
    val modelOwner = remember(owner, cloudState.profileVisit(), cloudState.deviceNodeId) {
        val profileId = cloudState.profileVisit()?.id
        val device = cloudState.deviceNodeId
        if (cloudState.generation != owner.generation || cloudState.profile != owner.profile || profileId.isNullOrBlank() ||
            device.isNullOrBlank() || owner.profile.serverNodeId.isBlank() || owner.profile.serverPublicKeyHex.isBlank()) null
        else CloudAssistantModelOwner(profileId, owner.profile.serverNodeId, owner.profile.serverPublicKeyHex, device)
    }
    val currentModelOwner by rememberUpdatedState(modelOwner)
    val modelRevision = modelOwner?.revision?.collectAsState()?.value
    var loadedModel by remember(owner) { mutableStateOf<CloudAssistantModelSnapshot?>(null) }
    var modelPreferenceError by remember(owner) { mutableStateOf(false) }
    var modelSaving by remember(owner) { mutableStateOf(false) }
    var choosingModel by remember(owner) { mutableStateOf(false) }
    val shownModel = loadedModel?.takeIf { it.revision == modelRevision && it.current(modelOwner) }
    val selectedModel = shownModel?.model
    val modelChoiceLoaded = shownModel != null && !modelSaving
    LaunchedEffect(owner, modelOwner, modelRevision) {
        loadedModel = null
        choosingModel = false
        modelPreferenceError = false
        if (modelOwner == null || modelRevision == null) return@LaunchedEffect
        try {
            val stored = withContext(Dispatchers.IO) {
                SharedStorageLock.withLock {
                    if (modelRevision != modelOwner.revision.value) return@withLock null
                    val model = CloudAssistantModelPreference(context, modelOwner).read()
                    CloudAssistantModelSnapshot(modelOwner, modelRevision, model)
                }
            }
            if (stored?.current(currentModelOwner) == true && modelOwner.matches(connection.state.value, owner)) {
                loadedModel = stored
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            if (currentModelOwner == modelOwner && modelOwner.revision.value == modelRevision) modelPreferenceError = true
        }
    }
    fun chooseModel(model: String?) {
        if (modelOwner == null || modelRevision == null || modelSaving || (!modelChoiceLoaded && !modelPreferenceError)) return
        modelSaving = true
        scope.launch {
            try {
                withContext(Dispatchers.IO) {
                    SharedStorageLock.withLock {
                        check(modelOwner.matches(connection.state.value, owner))
                        CloudAssistantModelPreference(context, modelOwner).write(model, modelRevision)
                    }
                }
                // Every window, including this one, reloads the committed revision.
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (currentModelOwner == modelOwner && modelOwner.revision.value == modelRevision) modelPreferenceError = true
            } finally {
                modelSaving = false
            }
        }
    }
    var availableModels by remember(owner) { mutableStateOf<List<String>?>(null) }
    var modelError by remember(owner) { mutableStateOf<Int?>(null) }
    var modelReload by remember(owner) { mutableStateOf(0) }
    LaunchedEffect(owner, snapshot?.status, modelReload) {
        if (owner.modelsSupported && snapshot?.status == MobileCloudAssistantStatus.READY) {
            try {
                availableModels = cloudModelOptions(connection.cloudAssistantModels(owner))
                modelError = null
            } catch (e: Exception) {
                if (e is CancellationException) throw e
                availableModels = null
                modelError = R.string.cloud_screen_models_load_failed
            }
        }
    }
    LaunchedEffect(owner) {
        stopSupported = try {
            connection.cloudAssistantCancelSupported(owner)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            false
        }
    }

    fun enqueue(next: CloudAssistantCommand) {
        if (management != null || (next != CloudAssistantCommand.Status && sendingId != null)) return
        management = next
    }

    suspend fun show(result: MobileCloudAssistantSnapshot) {
        snapshot = result
        if (result.status == MobileCloudAssistantStatus.READY) {
            followUps.confirmFrom(result.turns.mapTo(HashSet()) { it.clientMessageId })
        } else {
            draft = ""
            edit = null
            recallMode = false
            selectedRecall = emptySet()
            followUps.clear()
        }
    }

    suspend fun manage(request: CloudAssistantCommand) {
        val ended = sendsEnded
        notice = null
        statusRead = false
        try {
            val result = connection.cloudAssistantCall(owner, request)
            // A read that overlapped the end of a send can be older than its reply.
            if (request != CloudAssistantCommand.Status || ended == sendsEnded) {
                show(result)
                if (followUps.items.any { followUps.canResend(it.id) }) {
                    notice = R.string.cloud_screen_delivery_not_in_history
                }
            }
            statusRead = true
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (request != CloudAssistantCommand.Status || error is MobileException.Disconnected ||
                error is MobileException.Revoked || error is MobileException.Denied
            ) snapshot = null
            notice = when (error) {
                is MobileException.Disconnected, is MobileException.Revoked ->
                    R.string.cloud_screen_link_inactive
                is MobileException.Denied ->
                    R.string.cloud_screen_server_denied
                is MobileException.Busy ->
                    R.string.cloud_screen_assistant_busy
                else -> if (followUps.unresolved) {
                    R.string.cloud_screen_delivery_unclear
                } else {
                    R.string.cloud_screen_action_unconfirmed
                }
            }
        } finally {
            management = null
        }
    }

    /** One confirmed status read, or false. It waits for a running management action and never sends. */
    suspend fun readStatus(): Boolean {
        awaitState { management == null }
        management = CloudAssistantCommand.Status
        awaitState { management == null }
        return statusRead
    }

    suspend fun deliver(id: String) {
        val busy = followUps.busyTries(id)
        if (busy > 0 && followUps.onlyBusy(id)) {
            delay(assistantBusyDelay(busy))
            if (followUps.item(id)?.state != FollowUpState.Waiting) return
            if (!readStatus()) {
                followUps.refused(id, R.string.assistant_follow_up_refused)
                return
            }
            awaitState { management == null && edit == null }
        }
        val item = followUps.item(id)?.takeIf { it.state == FollowUpState.Waiting } ?: return
        val current = snapshot?.takeIf { it.status == MobileCloudAssistantStatus.READY } ?: return
        val choice = followUps.choice(id)
        if (choice == null || !cloudChoiceValid(choice, availableModels, cloudTurnBytes(current.turns), owner.modelsSupported)) {
            followUps.refused(id, R.string.assistant_follow_up_choice_invalid)
            return
        }
        val stopping = AssistantStop(id)
        var check = false
        sendingId = id
        try {
            if (!followUps.begin(id)) return
            stop = stopping
            notice = null
            try {
                val result = connection.cloudAssistantCall(
                    owner, CloudAssistantCommand.Submit(id, item.text, choice.recallIds, choice.model),
                )
                sendsEnded++
                if (result.status == MobileCloudAssistantStatus.READY && result.turns.none { it.clientMessageId == id }) {
                    snapshot = result
                    if (stopping.settle()) {
                        followUps.stopped(id)
                    } else {
                        followUps.unclear(id)
                        notice = R.string.cloud_screen_delivery_unconfirmed
                        check = true
                    }
                } else {
                    if (result.status == MobileCloudAssistantStatus.READY) followUps.confirmed(id)
                    show(result)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                sendsEnded++
                // The end of a stopped send can arrive before the answer to the stop.
                val stopped = stopping.settle()
                when (cloudSendEnd(error, stopped, followUps.onlyBusy(id), followUps.busyTries(id) + 1)) {
                    CloudSendEnd.Stopped -> followUps.stopped(id)
                    CloudSendEnd.Retry -> followUps.retryLater(id)
                    CloudSendEnd.Refused -> followUps.refused(id, R.string.assistant_follow_up_refused_busy)
                    CloudSendEnd.Denied -> {
                        snapshot = null
                        followUps.unclear(id)
                        followUps.pauseAll()
                        notice = R.string.cloud_screen_server_denied
                    }
                    CloudSendEnd.LinkLost -> {
                        snapshot = null
                        followUps.unclear(id)
                        notice = R.string.cloud_screen_link_inactive
                    }
                    CloudSendEnd.Unclear -> {
                        followUps.unclear(id)
                        notice = R.string.cloud_screen_delivery_unclear
                        check = true
                    }
                }
            }
        } finally {
            stop = null
            sendingId = null
        }
        if (check && followUps.takeCheck(foreground = false)) readStatus()
    }

    // Neither effect is keyed on state it changes itself: that would cancel the running call.
    LaunchedEffect(owner) {
        while (true) manage(snapshotFlow { management }.filterNotNull().first())
    }
    LaunchedEffect(owner) {
        followUps.load()
        snapshot?.let { show(it) }
        // Opening the screen already reads the status once for restored messages.
        followUps.takeCheck(foreground = false)
        dispatchFollowUps(
            followUps,
            ready = {
                management == null && sendingId == null && edit == null &&
                    loadedModel?.current(currentModelOwner) == true && !modelSaving && !modelPreferenceError &&
                    (loadedModel?.model == null || availableModels != null) &&
                    snapshot?.status == MobileCloudAssistantStatus.READY
            },
            deliver = { deliver(it) },
        )
    }
    AssistantForegroundCheck(lifecycle, owner) { if (followUps.takeCheck(foreground = true)) readStatus() }

    fun requestStop(running: AssistantStop) = running.request(
        scope,
        cancel = { connection.cloudAssistantCancel(owner, running.id, false) },
        onAccepted = { followUps.pauseAll() },
    )

    val result = snapshot
    val turns = result?.turns.orEmpty()
    val idle = management == null
    val sending = sendingId != null
    val recallBytes = remember(result) { cloudTurnBytes(turns) }
    val selectedBytes = selectedRecall.sumOf { recallBytes[it] ?: 0 }
    val visibleRecall = selectedRecall.takeIf { recallMode }
    val displayedChoice = if (modelChoiceLoaded && !modelPreferenceError && result?.status == MobileCloudAssistantStatus.READY) {
        cloudComposerChoice(selectedModel, availableModels, owner.modelsSupported, visibleRecall, owner.recallSupported, recallBytes)
    } else null
    fun admittedChoice(): AssistantSendChoice? = displayedChoice?.takeIf {
        shownModel != null && shownModel === loadedModel && shownModel.current(currentModelOwner) &&
            !modelSaving && !modelPreferenceError && result === snapshot && visibleRecall == selectedRecall.takeIf { recallMode } &&
            cloudChoiceValid(it, availableModels, recallBytes, owner.modelsSupported)
    }
    val canSubmitNew = displayedChoice != null && draft.isNotBlank() && followUps.canAdd
    val modelVisible = owner.modelsSupported || selectedModel != null || !modelChoiceLoaded
    val modelLabel = selectedModel ?: stringResource(
        if (modelChoiceLoaded && !modelPreferenceError) R.string.cloud_screen_model_default
        else R.string.cloud_screen_model_title,
    )
    // Below all effects, so a running send survives the change to the other room.
    if (openSharedRoom && owner.sharedSupported) {
        CloudSharedAssistantScreen(owner, connection, onBack = { openSharedRoom = false })
        return
    }
    if (searching && result?.status == MobileCloudAssistantStatus.READY) {
        CloudAssistantSessionPicker(owner, cloudState, connection, onOpenSession, onBack = { searching = false })
        return
    }
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(title = stringResource(R.string.directory_cloud_assistant), onBack = onBack) {
            AssistantModeBadge(AssistantMode.PrivateCloud)
            if (result?.status != MobileCloudAssistantStatus.READY) TextButton(
                enabled = idle, onClick = { enqueue(CloudAssistantCommand.Status) },
            ) {
                Text(stringResource(R.string.chat_approval_reload))
            }
        }
        val loadingModel = result?.status == MobileCloudAssistantStatus.READY && !modelPreferenceError &&
            (!modelChoiceLoaded || selectedModel != null && owner.modelsSupported && availableModels == null && modelError == null)
        if (!idle || sending || loadingModel) LinearProgressIndicator(Modifier.fillMaxWidth())
        if (choosingModel) {
            HarwAlertDialog(
                onDismissRequest = { choosingModel = false },
                title = { Text(stringResource(R.string.cloud_screen_model_title)) },
                text = {
                    LazyColumn(Modifier.heightIn(max = 420.dp)) {
                        item {
                            Text(stringResource(R.string.cloud_screen_model_notice))
                            TextButton(enabled = !modelSaving, onClick = { chooseModel(null) }) { Text(stringResource(R.string.cloud_screen_model_default)) }
                            if (modelPreferenceError) Text(stringResource(R.string.cloud_screen_model_unconfirmed), color = MaterialTheme.colorScheme.error)
                            modelError?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error) }
                            TextButton(onClick = { modelReload++ }) { Text(stringResource(R.string.cloud_screen_model_refresh)) }
                        }
                        items(availableModels.orEmpty()) { model ->
                            TextButton(enabled = !modelSaving, onClick = { chooseModel(model) }) { Text(model) }
                        }
                    }
                },
                confirmButton = { TextButton(onClick = { choosingModel = false }) { Text(stringResource(R.string.review_close)) } },
            )
        }
        LazyColumn(
            modifier = Modifier.weight(1f).fillMaxWidth(),
            contentPadding = pageListPadding(),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            item {
                Text(
                    stringResource(R.string.cloud_shared_assistant_host, serverProfileLabel(owner.profile.label)),
                    style = MaterialTheme.typography.labelLarge,
                )
                Text(stringResource(R.string.cloud_screen_history_scope))
                ServerVisibilityNote()
                // Shared access is independent of provisioning this private chat.
                if (owner.sharedSupported && result?.status != MobileCloudAssistantStatus.READY) {
                    OutlinedButton(onClick = { openSharedRoom = true }) {
                        Text(stringResource(R.string.cloud_shared_assistant_open))
                    }
                }
            }
            when (result?.status) {
                MobileCloudAssistantStatus.UNPROVISIONED -> item {
                    Text(stringResource(R.string.cloud_screen_unprovisioned))
                    Button(enabled = idle, onClick = { confirmation = CloudAssistantCommand.Provision }) {
                        Text(stringResource(R.string.cloud_screen_provision))
                    }
                }
                MobileCloudAssistantStatus.REVOKED -> item {
                    Text(stringResource(R.string.cloud_screen_revoked))
                }
                MobileCloudAssistantStatus.READY -> {
                    items(turns) { turn ->
                        if (turn.clientMessageId == CloudSummaryId) CloudSummaryTurn(turn.answer)
                        else Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                            ChatTurn(true, stringResource(R.string.personal_uia_history_you)) {
                                Text(turn.text, style = MaterialTheme.typography.bodyLarge)
                            }
                            ChatTurn(false, stringResource(R.string.directory_cloud_assistant)) {
                                MarkdownText(turn.answer, confidential = true)
                            }
                            if (recallMode && owner.recallSupported) {
                                val selected = turn.clientMessageId in selectedRecall
                                val fits = selectedRecall.size < AssistantRecallTurns &&
                                    selectedBytes + (recallBytes[turn.clientMessageId] ?: AssistantRecallBytes + 1) <= AssistantRecallBytes
                                Row(verticalAlignment = Alignment.CenterVertically) {
                                    Checkbox(
                                        checked = selected,
                                        enabled = selected || fits,
                                        onCheckedChange = { include ->
                                            if (!include || fits) {
                                                selectedRecall = if (include) selectedRecall + turn.clientMessageId
                                                    else selectedRecall - turn.clientMessageId
                                            }
                                        },
                                    )
                                    Text(stringResource(R.string.cloud_assistant_recall_include))
                                }
                            }
                        }
                    }
                    item {
                        OutlinedButton(enabled = idle && !sending, onClick = { confirmation = CloudAssistantCommand.Revoke }) {
                            Text(stringResource(R.string.cloud_screen_deactivate))
                        }
                    }
                }
                null -> if (idle) item {
                    Text(stringResource(R.string.cloud_screen_status_unconfirmed))
                    if (!followUps.clearFailed) AssistantQueueAccessNote()
                }
            }
        }
        ChatExtras(Modifier.padding(horizontal = pageInset)) {
            if (followUps.clearFailed) AssistantQueueWarning(followUps)
            notice?.let {
                Text(stringResource(it), Modifier.padding(vertical = 6.dp), color = MaterialTheme.colorScheme.error)
            }
            // Encrypted queues can finish loading before this visit's first status reply.
            if (result?.status != MobileCloudAssistantStatus.READY) return@ChatExtras
            if (toolsOpen) {
                AssistantComposerTools(buildList {
                    if (modelVisible) add(AssistantComposerTool(
                        Icons.Outlined.Tune, stringResource(R.string.cloud_screen_model_title), value = modelLabel,
                        enabled = modelOwner != null && !modelSaving && (modelChoiceLoaded || modelPreferenceError),
                    ) { toolsOpen = false; choosingModel = true })
                    if (selectedModel != null && modelError != null) add(AssistantComposerTool(
                        Icons.Outlined.Refresh, stringResource(R.string.cloud_screen_model_refresh),
                    ) { modelReload++ })
                    add(AssistantComposerTool(Icons.Outlined.Search, stringResource(R.string.cloud_screen_search_sessions)) {
                        toolsOpen = false; searching = true
                    })
                    if (owner.recallSupported && (recallMode || recallBytes.isNotEmpty())) add(AssistantComposerTool(
                        Icons.Outlined.Bookmarks, stringResource(
                            if (recallMode) R.string.cloud_assistant_recall_clear else R.string.cloud_assistant_recall_choose,
                        ),
                    ) {
                        recallMode = !recallMode
                        if (!recallMode) selectedRecall = emptySet()
                        toolsOpen = false
                    })
                    if (owner.sharedSupported) add(AssistantComposerTool(
                        Icons.Outlined.Groups, stringResource(R.string.cloud_shared_assistant_open),
                    ) { toolsOpen = false; openSharedRoom = true })
                    add(AssistantComposerTool(
                        Icons.Outlined.Refresh, stringResource(R.string.chat_approval_reload), enabled = idle,
                    ) { toolsOpen = false; enqueue(CloudAssistantCommand.Status) })
                })
            }
            if (!followUps.clearFailed) AssistantQueueWarning(followUps) {
                snapshot?.status == MobileCloudAssistantStatus.READY
            }
            AssistantStoppedNotice(
                followUps.stoppedText, canUse = draft.isBlank(),
                onUse = { text -> draft = text; followUps.closeStopped() },
                onClose = followUps::closeStopped,
            )
            val displayedQueue = followUps.items
            AssistantFollowUpList(
                items = displayedQueue,
                reasons = followUps.reasons,
                edit = edit,
                onEdit = { edit = it },
                accepts = followUps.accepts,
                onSave = followUps::edit,
                onRemove = { id -> scope.launch(start = CoroutineStart.UNDISPATCHED) { followUps.remove(id) } },
                canResume = followUps.canResumeCloud(displayedQueue, displayedChoice),
                onResume = {
                    scope.launch(start = CoroutineStart.UNDISPATCHED) {
                        followUps.resumeCloud(displayedQueue, admittedChoice())
                    }
                },
                onUseAsNew = { item ->
                    if (draft.isBlank()) scope.launch(start = CoroutineStart.UNDISPATCHED) {
                        followUps.moveToDraft(item) { text ->
                            if (draft.isNotBlank() || snapshot?.status != MobileCloudAssistantStatus.READY) false
                            else { draft = text; true }
                        }
                    }
                },
                canUseAsNew = followUps.canMove && draft.isBlank(),
                onCheck = { enqueue(CloudAssistantCommand.Status) },
                canCheck = idle,
                canEdit = followUps::canEdit,
                canResend = followUps::canResend,
                resendLabel = R.string.cloud_screen_resend,
                onResend = followUps::resend,
                note = R.string.assistant_follow_up_ram_only.takeUnless { followUps.durable },
            ) { item ->
                val choice = followUps.choice(item.id)
                val lines = if (choice == null) listOf(stringResource(R.string.assistant_follow_up_restored))
                else listOfNotNull(
                    choice.model?.let { stringResource(R.string.assistant_follow_up_model, it) }
                        ?: stringResource(R.string.assistant_follow_up_gateway_default),
                    choice.recallIds.size.takeIf { it > 0 }
                        ?.let { stringResource(R.string.assistant_follow_up_recall, it) },
                )
                lines.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
            }
        }
        if (result?.status == MobileCloudAssistantStatus.READY) {
            Column(
                Modifier.fillMaxWidth().padding(horizontal = pageInset).chatBottomInset().padding(top = 6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                if (modelVisible) AssistantComposerModel(modelLabel)
                if (modelPreferenceError || cloudModelMissing(selectedModel, availableModels, owner.modelsSupported)) {
                    Text(stringResource(R.string.cloud_screen_model_unconfirmed), color = MaterialTheme.colorScheme.error,
                        style = MaterialTheme.typography.bodySmall)
                }
                if (recallMode) Text(
                    stringResource(R.string.cloud_assistant_recall_disclosure), style = MaterialTheme.typography.bodySmall,
                )
                if (recallMode) Text(
                    stringResource(R.string.cloud_assistant_recall_count, selectedRecall.size, AssistantRecallTurns),
                    style = MaterialTheme.typography.bodySmall,
                )
                ChatInput(
                    value = draft,
                    readOnly = followUps.adding,
                    onValueChange = {
                        if (it.toByteArray(Charsets.UTF_8).size <= AssistantPromptBytes) {
                            draft = it
                            toolsOpen = false
                        }
                    },
                    hint = stringResource(R.string.cloud_screen_message_label),
                    leading = { ChatToolsButton(toolsOpen) { toolsOpen = !toolsOpen } },
                ) {
                    FilledIconButton(
                        enabled = canSubmitNew,
                        onClick = {
                            val choice = admittedChoice()
                            // Selection mode can never silently send a plain prompt.
                            if (canSubmitNew && choice != null) {
                                val text = draft
                                val recall = selectedRecall
                                val mode = recallMode
                                scope.launch(start = CoroutineStart.UNDISPATCHED) {
                                    if (followUps.add(text, choice) && draft == text) {
                                        draft = ""
                                        if (selectedRecall == recall && recallMode == mode) {
                                            recallMode = false
                                            selectedRecall = emptySet()
                                        }
                                    }
                                }
                            }
                        },
                    ) {
                        Icon(Icons.AutoMirrored.Outlined.Send, stringResource(when {
                            sending -> R.string.assistant_follow_up_add
                            recallMode -> R.string.cloud_assistant_recall_send
                            else -> R.string.cloud_screen_send
                        }))
                    }
                }
                stop?.let { AssistantStopButton(it, stopSupported, onStop = { requestStop(it) }) }
                stop?.let { AssistantStopNote(it, stopSupported) }
            }
        }
    }

    confirmation?.let { action ->
        val provisioning = action == CloudAssistantCommand.Provision
        HarwAlertDialog(
            onDismissRequest = { confirmation = null },
            title = {
                Text(stringResource(
                    if (provisioning) R.string.cloud_screen_provision_title else R.string.cloud_screen_deactivate_title,
                ))
            },
            text = {
                if (provisioning) {
                    Column(
                        Modifier.verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(stringResource(R.string.cloud_screen_provision_body))
                        ServerVisibilityNote()
                    }
                } else {
                    Text(stringResource(R.string.cloud_screen_deactivate_body))
                }
            },
            confirmButton = {
                TextButton(onClick = { confirmation = null; enqueue(action) }) {
                    Text(stringResource(
                        if (provisioning) R.string.cloud_screen_provision_confirm else R.string.cloud_screen_deactivate_confirm,
                    ))
                }
            },
            dismissButton = { TextButton(onClick = { confirmation = null }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }
}
