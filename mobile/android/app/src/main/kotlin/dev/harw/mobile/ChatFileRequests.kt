package dev.harw.mobile

import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.io.File
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.TranscriptKind

internal data class ChatFileTicket(
    val slot: ChatFileSlot,
    val generation: Long,
    val id: String = UUID.randomUUID().toString(),
)

internal data class ChatFileSaveTarget(
    val ticket: ChatFileTicket,
    val project: String?,
    val revision: UInt,
    val row: ChatFileDownload,
) {
    fun current(window: HarwWindowModel, connection: HarwConnection): Boolean {
        val slot = ticket.slot
        val state = connection.state.value
        val view = state.windows[slot.id] ?: return false
        val snapshot = view.snapshot ?: return false
        return !slot.newChat && window.sessionId == slot.id && window.projectKey == project &&
            state.online && !state.stopping && ChatFileOwner.of(state) == slot.owner &&
            state.generation == ticket.generation && snapshot.sessionId == slot.id &&
            isDurableRewriteItemId(row.itemId) &&
            view.generation == ticket.generation && !view.answerReloadPending && snapshot.online &&
            snapshot.head?.generation == revision &&
            snapshot.transcript.singleOrNull { it.id == row.itemId }?.takeIf { it.kind == TranscriptKind.USER }
                ?.files?.getOrNull(row.index.toInt()) == row.file
    }
}

internal enum class ChatSavePhase { Downloading, Ready, Choosing, Writing }

internal data class ChatSave(val target: ChatFileSaveTarget, val phase: ChatSavePhase)

/** The window owns requests and private bytes across Activity recreation. Only a launch ID enters saved UI state. */
internal class ChatFileRequests(private val scope: CoroutineScope) {
    var pick by mutableStateOf<ChatFileTicket?>(null)
        private set
    var save by mutableStateOf<ChatSave?>(null)
        private set
    private var prepared: File? = null
    private var job: Job? = null

    fun beginPick(slot: ChatFileSlot, generation: Long): ChatFileTicket =
        ChatFileTicket(slot, generation).also { pick = it }

    fun takePick(id: String?, slot: ChatFileSlot, generation: Long?): Boolean {
        val request = pick?.takeIf { it.id == id } ?: return false
        pick = null
        return request.slot == slot && request.generation == generation
    }

    fun prepare(
        target: ChatFileSaveTarget,
        allocate: () -> File,
        download: suspend (File) -> Unit,
        current: () -> Boolean,
        failure: () -> Unit,
    ): Job? {
        if (save != null || !current()) return null
        save = ChatSave(target, ChatSavePhase.Downloading)
        job = scope.launch {
            var temp: File? = null
            try {
                val destination = withContext(Dispatchers.IO) {
                    allocate().also { temp = it }
                }
                download(destination)
                check(destination.isFile && destination.length().toULong() == target.row.file.sizeBytes)
                check(save?.target == target && current())
                prepared = destination
                temp = null
                save = ChatSave(target, ChatSavePhase.Ready)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (save?.target == target) {
                    save = null
                    failure()
                }
            } finally {
                temp?.let(ChatFileCache::discard)
            }
        }
        return job
    }

    fun choose(target: ChatFileSaveTarget): Boolean {
        if (save != ChatSave(target, ChatSavePhase.Ready) || prepared == null) return false
        save = ChatSave(target, ChatSavePhase.Choosing)
        return true
    }

    fun write(
        target: ChatFileSaveTarget,
        current: () -> Boolean,
        copy: suspend (File) -> Unit,
        done: (Boolean) -> Unit,
    ): Job? {
        if (save != ChatSave(target, ChatSavePhase.Choosing)) return null
        val file = prepared ?: return null
        if (!current()) {
            discardSave(target)
            return null
        }
        prepared = null
        save = ChatSave(target, ChatSavePhase.Writing)
        job = scope.launch {
            try {
                check(current())
                copy(file)
                done(true)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                done(false)
            } finally {
                if (save?.target == target) save = null
            }
        }.also { writing -> writing.invokeOnCompletion { ChatFileCache.discard(file) } }
        return job
    }

    fun discardSave(target: ChatFileSaveTarget) {
        if (save?.target != target) return
        save = null
        job?.cancel()
        job = null
        prepared?.let(ChatFileCache::discard)
        prepared = null
    }

    fun discardWhere(matches: (ChatFileSlot) -> Boolean) {
        if (pick?.slot?.let(matches) == true) pick = null
        save?.target?.takeIf { matches(it.ticket.slot) }?.let(::discardSave)
    }
}
