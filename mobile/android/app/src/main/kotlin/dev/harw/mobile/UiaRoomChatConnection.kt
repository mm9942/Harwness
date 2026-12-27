package dev.harw.mobile

import android.app.Activity
import java.nio.ByteBuffer
import java.nio.ByteOrder
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

/** The authenticated PIN session, never selectable by raw vault identity or handle. */
internal interface UiaRoomChatSession : VaultPinSession {
    /** Worker-only and only before [chat], which starts reading at once. 1 means selected. */
    fun selectUia(uiaId: String): Long = -2L
    fun chat(): UiaRoomChatConnection?
    /** Memory and notes of the selected UIA; null in the anonymous room. */
    fun book(): LocalUiaBookPort? = null
    fun memory(): UiaManualMemoryPort? = null
    fun cloudWork(profile: String): ManualCloudWorkPort? = null
}

internal sealed interface UiaRoomEntry {
    class Opened(val chat: UiaRoomChatConnection) : UiaRoomEntry
    class Refused(val code: Long) : UiaRoomEntry
    data object Missing : UiaRoomEntry
}

/** Selects before anything is read. A refusal never falls back to the anonymous room. */
internal fun enterUiaRoom(session: VaultPinSession?, access: VaultAccess, uiaId: String?): UiaRoomEntry {
    if (access != VaultAccess.Vault) return UiaRoomEntry.Missing
    val room = session as? UiaRoomChatSession ?: return UiaRoomEntry.Missing
    if (uiaId != null) {
        val selected = try {
            room.selectUia(uiaId)
        } catch (_: LinkageError) {
            -2L
        } catch (_: Exception) {
            -2L
        }
        if (selected != 1L) return UiaRoomEntry.Refused(selected)
    }
    return room.chat()?.let { UiaRoomEntry.Opened(it) } ?: UiaRoomEntry.Missing
}

internal enum class UiaPriorAttempt { None, Interrupted, Unknown }

internal sealed interface UiaNativeRead {
    class Snapshot(
        val id: UiaRoomId, val revision: Long, val pairs: List<UiaCommittedPair>,
        val priorAttempt: UiaPriorAttempt = UiaPriorAttempt.None,
    ) : UiaNativeRead
    class Failure(val code: Long) : UiaNativeRead
}

/** Native bindings retain all opaque tokens privately. No methods select a scope/identity. */
internal interface UiaNativeChat {
    fun snapshot(): UiaNativeRead
    fun reserve(attempt: Long): Boolean
    fun run(attempt: Long, revision: Long, text: String): Long
    // Older/test ports may not support vision. Never fall back to a text-only send.
    fun runSelected(
        attempt: Long, revision: Long, text: String, image: PrivateLibraryAssistantImage?, modelId: String,
    ): Long = -4L
    fun runPhoto(attempt: Long, revision: Long, text: String, image: PrivateLibraryAssistantImage): Long = -10L
    /** True only if this exact attempt was still running and will stop. */
    fun cancel(attempt: Long): Boolean
    fun supportsParking(photo: Boolean): Boolean = false
    fun park(attempt: Long): Boolean = false
    /** Current conversation part of a UIA room, or a negative code. */
    fun segment(): Long = -2L
    fun readSegment(segment: Int): UiaNativeRead = UiaNativeRead.Failure(-2L)
    /** The new part, or a negative code. Never repeat it after an unclear result. */
    fun continueRoom(expectedSegment: Int): Long = -2L
}

/** Per-authenticated-lease projection of durable data. No saveable or global state. */
internal class UiaRoomChatConnection(
    private val port: UiaNativeChat,
    private val work: CoroutineScope = CoroutineScope(SupervisorJob() + Dispatchers.IO),
    private val vaultScope: VaultPinScope? = null,
    private val uiaRoom: Boolean = false,
) {
    private val guard = Any()
    private val state = MutableStateFlow<UiaRoomState>(UiaRoomState.Opening)
    val states: StateFlow<UiaRoomState> = state.asStateFlow()
    private var closed = false
    private var lease: UiaRoomUnlockLease? = null
    // Belongs to the lease. Stays null in the anonymous room.
    private var segment: Int? = null
    private var sequence = 0L
    /** What a stop found. The ticket reports nothing back, so its callback records it here. */
    private class Stop {
        var reserved = false
        var accepted = false
    }
    private class Flight(
        val marker: UiaRoomAttempt, val serial: Long, val ticket: PrivateAssistantAttemptAdmission.Ticket?,
        val stop: Stop, val followUp: String?,
    )
    private var active: Flight? = null
    private var pendingRead: Any? = null
    private var lastRevision = -1L

    // Private text for the current unlock only. Never saved, logged or shown after a lock.
    private var queue = FollowUpQueue()
        set(value) {
            field = value
            shownQueue.value = value.items
        }
    private val shownQueue = MutableStateFlow<List<FollowUp>>(emptyList())
    val followUps: StateFlow<List<FollowUp>> = shownQueue.asStateFlow()
    /** The unclear delivery of a queued message, until a later read settles it. */
    private class Unclear(val id: String, val lease: UiaRoomUnlockLease, val revision: Long, val text: String)
    private var unclear: Unclear? = null

    init { reload() }

    fun reload() = synchronized(guard) {
        if (closed || active != null || (state.value as? UiaRoomState.Open)?.work === UiaRoomWork.Continuing) {
            return@synchronized
        }
        val known = segment
        val version = Any()
        pendingRead = version
        state.value = UiaRoomState.Opening
        work.launch {
            val room = safeRead()
            val part = if (uiaRoom && known == null && room is UiaNativeRead.Snapshot) safeSegment() else null
            val read = if (part == null || part in 0L..Int.MAX_VALUE.toLong()) room else UiaNativeRead.Failure(part)
            synchronized(guard) {
                if (!closed && active == null && pendingRead === version) {
                    pendingRead = null
                    publish(read, part = part?.toInt() ?: known)
                }
            }
        }
        Unit
    }

    /** [followUp] is the queued message that [request] was built from, see [nextFollowUp]. */
    fun submit(
        request: UiaRoomSend, activity: Activity? = null, profile: LocalUiaProfile? = null, modelId: String? = null,
        followUp: String? = null,
    ): Boolean = synchronized(guard) {
        val current = state.value
        if (followUp != null && queue.nextToSend()?.id != followUp) return@synchronized false
        if (closed || active != null || !request.isFor(current) || current !is UiaRoomState.Open || sequence == Long.MAX_VALUE) {
            return@synchronized false
        }
        val serial = ++sequence
        val stop = Stop()
        val keepRunning = activity != null && profile != null && vaultScope != null &&
            safely(false) { port.supportsParking(photo = request.image != null) }
        val ticket = if (keepRunning && activity != null && profile != null && vaultScope != null) {
            PrivateAssistantAttemptAdmission.request(activity, profile, vaultScope) {
                // Cancellation before native reservation merely withdraws the
                // foreground ticket; after detach only exact native Stop exists.
                synchronized(guard) { stop.accepted = safely(false) { port.cancel(serial) } }
            } ?: run {
                state.value = UiaRoomState.Open(current.snapshot, UiaRoomWork.Failed(UiaRoomRetryable.ForegroundDenied))
                queue = queue.pauseAll()
                return@synchronized false
            }
        } else null
        if (ticket == null && !safely(false) { port.reserve(serial) }) {
            queue = queue.pauseAll()
            return@synchronized false
        }
        if (ticket == null) stop.reserved = true
        val flight = Flight(UiaRoomAttempt(), serial, ticket, stop, followUp)
        active = flight
        if (followUp != null) queue = queue.with(followUp, FollowUpState.Sending)
        state.value = UiaRoomState.Open(current.snapshot, UiaRoomWork.Processing(flight.marker))
        work.launch {
            val disposition = if (ticket == null) 1L else if (!ticket.awaitForeground()) -13L else
                synchronized(guard) {
                    when {
                        closed || active !== flight || !ticket.isForeground() -> -13L
                        !safely(false) { port.reserve(serial) } -> -3L
                        else -> {
                            stop.reserved = true
                            1L
                        }
                    }
                }
            val result = if (disposition != 1L) disposition else safely(-8L) {
                val photo = request.image
                if (modelId != null) {
                    port.runSelected(serial, request.expectedRevision, request.text, photo?.selection, modelId)
                } else if (photo == null) port.run(serial, request.expectedRevision, request.text)
                else port.runPhoto(serial, request.expectedRevision, request.text, photo.selection)
            }
            val read = if (result == 1L && synchronized(guard) { !closed && active === flight }) safeRead() else null
            // The next message needs the only foreground slot as soon as Idle is published.
            ticket?.finish()
            synchronized(guard) finish@{
                if (closed || active !== flight) return@finish
                val visible = (state.value as? UiaRoomState.Open)?.snapshot ?: return@finish
                active = null
                if (read != null) {
                    publish(read, visible.revision + 1)
                    val shown = (state.value as? UiaRoomState.Open)?.snapshot
                    if (shown != null && shown.revision == visible.revision + 1 &&
                        shown.pairs.lastOrNull()?.user == request.text
                    ) {
                        if (followUp != null) queue = queue.accepted(followUp)
                    } else {
                        settleFailed(flight, request, visible, definite = false)
                    }
                } else {
                    val unsent = if (!uiaRoom) null else when (result) {
                        -4L, -15L -> UiaRoomRetryable.ModelChoice
                        -14L -> UiaRoomRetryable.UiaMissing
                        -16L -> UiaRoomRetryable.PartFull
                        else -> null
                    }
                    // Nothing was sent: leaving Open would clear the draft.
                    settleFailed(flight, request, visible, definite = result in -7L..-3L || result in -16L..-10L)
                    if (result == -1L) eraseFollowUps()
                    state.value = if (unsent != null) UiaRoomState.Open(visible, UiaRoomWork.Failed(unsent)) else when (result) {
                        -1L -> UiaRoomState.Locked
                        -2L -> UiaRoomState.Unavailable(UiaRoomIssue.Vault)
                        -4L -> UiaRoomState.Unavailable(UiaRoomIssue.LocalModel)
                        -5L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.Cancelled))
                        -6L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.Incomplete))
                        -3L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.Busy))
                        -7L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.Inference))
                        -10L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.PhotoModel))
                        -11L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.PhotoChanged))
                        -12L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.PhotoInvalid))
                        -13L -> UiaRoomState.Open(visible, UiaRoomWork.Failed(UiaRoomRetryable.ForegroundDenied))
                        else -> UiaRoomState.Unavailable(UiaRoomIssue.Reconciliation)
                    }
                }
            }
        }.invokeOnCompletion {
            // Also runs when hard relock cancels a queued coroutine before its
            // body begins. A running native call retains the single FGS slot.
            ticket?.finish()
        }
        true
    }

    /**
     * Opens the next part of a UIA room. True means accepted. This is the only
     * place where the room id may change, and it changes the lease with it.
     */
    fun continueRoom(expectedSegment: Int): Boolean = synchronized(guard) {
        val current = state.value
        if (!uiaRoom || closed || active != null || pendingRead != null || current !is UiaRoomState.Open ||
            !current.permitsSend || segment != expectedSegment || expectedSegment == Int.MAX_VALUE
        ) return@synchronized false
        val old = current.snapshot
        val next = expectedSegment + 1
        state.value = UiaRoomState.Open(old, UiaRoomWork.Continuing)
        work.launch {
            // An earlier unclear attempt may already have continued the room.
            val before = safeSegment()
            val result = if (before == expectedSegment.toLong()) {
                safely(-2L) { port.continueRoom(expectedSegment) }
            } else before
            // Settle an unclear result by reading, never by continuing again.
            val reached = if (result == next.toLong()) result else safeSegment()
            val read = if (reached == next.toLong()) safeRead() else null
            synchronized(guard) finish@{
                if (closed) return@finish
                if (result == -1L || reached == -1L || (read as? UiaNativeRead.Failure)?.code == -1L) {
                    eraseFollowUps()
                    state.value = UiaRoomState.Locked
                } else if (read is UiaNativeRead.Snapshot && read.id != old.lease.roomId) {
                    lease = UiaRoomUnlockLease(read.id, old.lease.unlock)
                    segment = next
                    lastRevision = read.revision
                    publish(read)
                } else {
                    val issue = if (reached == expectedSegment.toLong()) UiaRoomRetryable.ContinueFailed
                        else UiaRoomRetryable.ContinueUnknown
                    state.value = UiaRoomState.Open(old, UiaRoomWork.Failed(issue))
                }
            }
        }
        true
    }

    /** Read-only turns of an earlier part, or null. Photos stay a marker. */
    suspend fun earlierPart(expected: UiaRoomUnlockLease, segment: Int): List<UiaCommittedPair>? =
        withContext(Dispatchers.IO) {
            fun current(): Boolean = synchronized(guard) {
                val showing = (state.value as? UiaRoomState.Open)?.snapshot
                uiaRoom && !closed && showing != null && showing.lease === expected && segment in 0 until showing.segment
            }
            if (!current()) return@withContext null
            val read = safely<UiaNativeRead>(UiaNativeRead.Failure(-2L)) { port.readSegment(segment) }
                as? UiaNativeRead.Snapshot ?: return@withContext null
            if (read.id == expected.roomId) return@withContext null
            val part = UiaRoomSnapshot.fromCore(UiaRoomUnlockLease(read.id), read.revision, read.pairs, segment)
            if (part == null || !current()) null
            else part.pairs.map { UiaCommittedPair(it.user, it.reply, it.hasLibraryImage) }
        }

    /** True if the attempt will stop. Its result still arrives through [states]. */
    fun cancel(request: UiaRoomCancel): Boolean = synchronized(guard) {
        val flight = active ?: return@synchronized false
        if (closed || !request.isFor(state.value)) return@synchronized false
        val accepted = if (flight.ticket == null) safely(false) { port.cancel(flight.serial) } else {
            flight.ticket.stop()
            // Before the reservation the withdrawn ticket alone keeps the message from being sent.
            flight.stop.accepted || !flight.stop.reserved
        }
        if (accepted) queue = queue.pauseAll()
        accepted
    }

    /** Text only. A photo needs the user at the moment it is sent. */
    fun enqueueFollowUp(text: String): Boolean = synchronized(guard) {
        if (closed || state.value !is UiaRoomState.Open || !uiaRoomAcceptsDraft(text) ||
            queue.items.size >= MaxFollowUps
        ) return@synchronized false
        queue = queue.add(FollowUp(UUID.randomUUID().toString(), text))
        true
    }

    fun editFollowUp(id: String, text: String): Boolean = synchronized(guard) {
        if (closed || !uiaRoomAcceptsDraft(text) || queue.items.none {
                it.id == id && (it.state == FollowUpState.Waiting || it.state == FollowUpState.Paused)
            }
        ) return@synchronized false
        queue = queue.edit(id, text)
        true
    }

    fun removeFollowUp(id: String) = synchronized(guard) { queue = queue.remove(id) }

    fun resumeFollowUps() = synchronized(guard) { queue = queue.resume() }

    fun pauseFollowUps() = synchronized(guard) { queue = queue.pauseAll() }

    /** The next queued message for the revision and part shown now. The caller applies the checks of a manual send. */
    fun nextFollowUp(): Pair<String, UiaRoomSend>? = synchronized(guard) {
        val current = state.value as? UiaRoomState.Open
        if (closed || active != null || pendingRead != null || current == null || current.work !== UiaRoomWork.Idle ||
            (uiaRoom && current.snapshot.needsNextPart)
        ) return@synchronized null
        val item = queue.nextToSend() ?: return@synchronized null
        prepareUiaRoomSend(current, item.text)?.let { item.id to it }
    }

    /** Any failure, also of a direct message, holds back what was written for after it. */
    private fun settleFailed(flight: Flight, request: UiaRoomSend, before: UiaRoomSnapshot, definite: Boolean) {
        val id = flight.followUp
        if (id != null && definite) {
            queue = queue.with(id, FollowUpState.Paused)
        } else if (id != null) {
            queue = queue.uncertain(id, null)
            unclear = Unclear(id, before.lease, before.revision, request.text)
        }
        queue = queue.pauseAll()
    }

    private fun settleUnclear(shown: UiaRoomSnapshot, prior: UiaPriorAttempt) {
        val open = unclear ?: return
        if (queue.items.none { it.id == open.id && it.state == FollowUpState.Uncertain }) {
            unclear = null
        } else if (shown.lease === open.lease && shown.revision == open.revision + 1 &&
            shown.pairs.lastOrNull()?.user == open.text
        ) {
            unclear = null
            queue = queue.accepted(open.id)
        } else if (shown.lease === open.lease && shown.revision == open.revision && prior != UiaPriorAttempt.Unknown) {
            unclear = null
            queue = queue.with(open.id, FollowUpState.Paused)
        }
    }

    private fun eraseFollowUps() {
        unclear = null
        queue = FollowUpQueue()
    }

    private fun FollowUpQueue.with(id: String, state: FollowUpState): FollowUpQueue =
        copy(items = items.map { if (it.id == id) it.copy(state = state) else it })

    /**
     * Called only by Activity hiding, not explicit UI lock. Native proves the
     * exact attempt (including an eligible local photo) has crossed admission and drops reader/Library authority.
     * A queued, unsupported, or failed transition is never a retained reader.
     */
    fun parkForActivity(): Boolean = synchronized(guard) {
        val work = active ?: return@synchronized false
        val ticket = work.ticket ?: return@synchronized false
        if (closed || !ticket.isForeground() || !safely(false) { port.park(work.serial) }) return@synchronized false
        // Native now owns only the write permit. If Android locked during
        // the handoff, revoke it immediately, never reopen the read lease.
        if (!ticket.isForeground()) ticket.stop() else ticket.markParked()
        true
    }

    fun dismissIssue(expected: UiaRoomUnlockLease, issue: UiaRoomWork.Failed) = synchronized(guard) {
        val showing = state.value as? UiaRoomState.Open
        if (!closed && showing?.snapshot?.lease === expected && showing.work === issue) {
            state.value = UiaRoomState.Open(showing.snapshot, UiaRoomWork.Idle)
        }
    }

    /** Synchronous presentation fence. Native owner separately cancels/revokes. */
    fun onRevoked(parked: Boolean = false) {
        synchronized(guard) {
            closed = true
            if (!parked) active?.ticket?.stop()
            active = null
            pendingRead = null
            lease = null
            segment = null
            lastRevision = -1L
            eraseFollowUps()
            state.value = UiaRoomState.Locked
        }
        if (!parked) work.cancel()
    }

    private fun safeRead(): UiaNativeRead = safely(UiaNativeRead.Failure(-2L)) { port.snapshot() }

    private fun safeSegment(): Long = safely(-2L) { port.segment() }

    private fun publish(read: UiaNativeRead, requiredRevision: Long = lastRevision, part: Int? = segment) {
        if ((read as? UiaNativeRead.Failure)?.code == -1L) eraseFollowUps()
        state.value = when (read) {
            is UiaNativeRead.Failure -> when (read.code) {
                -1L -> UiaRoomState.Locked
                -8L -> UiaRoomState.Unavailable(UiaRoomIssue.Reconciliation)
                else -> UiaRoomState.Unavailable(UiaRoomIssue.Vault)
            }
            is UiaNativeRead.Snapshot -> {
                val bound = lease
                if (read.revision < requiredRevision || (bound != null && bound.roomId != read.id)) {
                    UiaRoomState.Unavailable(UiaRoomIssue.Vault)
                } else {
                    val selected = bound ?: UiaRoomUnlockLease(read.id)
                    val snapshot = UiaRoomSnapshot.fromCore(selected, read.revision, read.pairs, part ?: 0)
                    if (snapshot == null) UiaRoomState.Unavailable(UiaRoomIssue.Vault)
                    else {
                        lease = selected
                        segment = part
                        lastRevision = read.revision
                        settleUnclear(snapshot, read.priorAttempt)
                        val previous = when (read.priorAttempt) {
                            UiaPriorAttempt.None -> UiaRoomWork.Idle
                            UiaPriorAttempt.Interrupted -> UiaRoomWork.Failed(UiaRoomRetryable.Interrupted)
                            UiaPriorAttempt.Unknown -> UiaRoomWork.Failed(UiaRoomRetryable.AttemptUnknown)
                        }
                        UiaRoomState.Open(snapshot, previous)
                    }
                }
            }
        }
    }

    private inline fun <T> safely(fallback: T, block: () -> T): T = try {
        block()
    } catch (_: LinkageError) {
        fallback
    } catch (_: Exception) {
        fallback
    }
}

/** What an open UIA room offers to its memory and notes. Private text, no toString. */
internal class LocalUiaRoomExtras(
    val profile: String,
    val uia: LocalPersonalUiaChoice,
    val turns: List<UiaCommittedPair>,
    val book: LocalUiaBookPort,
    val review: LocalMemorySource? = null,
)

/** The encrypted book of the UIA selected in the current unlock. */
internal interface LocalUiaBookPort {
    suspend fun read(): LocalUiaBookResult
    /** Replaces all entries if [expectedRevision] is still current. */
    suspend fun replace(expectedRevision: Long, entries: List<LocalUiaBookEntry>): LocalUiaBookResult
}

internal enum class LocalUiaBookKind { Memory, Note }

/** [id] is 32 lowercase hex characters and not all zero. [createdAtMs] is never negative.
 * Only a note can have a reminder. */
internal class LocalUiaBookEntry(
    val id: String,
    val kind: LocalUiaBookKind,
    val text: String,
    val createdAtMs: Long,
    val remindAtMs: Long?,
) {
    override fun equals(other: Any?): Boolean = other is LocalUiaBookEntry && id == other.id &&
        kind == other.kind && text == other.text && createdAtMs == other.createdAtMs && remindAtMs == other.remindAtMs

    override fun hashCode(): Int {
        var hash = id.hashCode()
        hash = 31 * hash + kind.hashCode()
        hash = 31 * hash + text.hashCode()
        hash = 31 * hash + createdAtMs.hashCode()
        return 31 * hash + remindAtMs.hashCode()
    }

    override fun toString(): String = "LocalUiaBookEntry($kind)"
}

internal sealed interface LocalUiaBookResult {
    class Book(val revision: Long, val entries: List<LocalUiaBookEntry>) : LocalUiaBookResult {
        override fun toString(): String = "Book(${entries.size})"
    }
    data object Changed : LocalUiaBookResult
    data object Limit : LocalUiaBookResult
    data object Locked : LocalUiaBookResult
    data object Unavailable : LocalUiaBookResult
}

private const val BookBytes = 65536
private const val BookHeaderBytes = 8 + 4 + 2
private const val BookEntryBytes = 16 + 1 + 8 + 8 + 2 // Without its text.
private const val BookEntries = 128
private const val BookEntryText = 4096
private const val BookMemoryText = 8192 // All memory texts together.
private const val BookReminders = 64
internal const val LocalUiaBookFrameBytes = BookBytes + 64

/** The limits of the native book, counted entry by entry. */
private class LocalUiaBookLimits {
    private val ids = HashSet<String>()
    private var memory = 0
    private var reminders = 0
    private var size = BookHeaderBytes

    fun admit(id: String, kind: LocalUiaBookKind, textBytes: Int, createdAtMs: Long, remindAtMs: Long?): Boolean {
        if (id.length != 32 || id.any { it !in '0'..'9' && it !in 'a'..'f' } || id.all { it == '0' } ||
            !ids.add(id) || ids.size > BookEntries || textBytes !in 1..BookEntryText ||
            createdAtMs < 0
        ) return false
        if (kind == LocalUiaBookKind.Memory) memory += textBytes
        if (remindAtMs != null) {
            // Zero encodes "no reminder".
            if (kind != LocalUiaBookKind.Note || remindAtMs <= 0) return false
            reminders += 1
        }
        size += BookEntryBytes + textBytes
        return memory <= BookMemoryText && reminders <= BookReminders && size <= BookBytes
    }
}

/** Bytes written, or null if a limit is broken. The caller wipes the frame. */
internal fun encodeLocalUiaBook(
    frame: ByteBuffer, revision: Long, segments: Int, entries: List<LocalUiaBookEntry>,
): Int? {
    if (revision <= 0 || segments <= 0 || entries.size > BookEntries || frame.capacity() < BookBytes) return null
    frame.clear()
    frame.order(ByteOrder.BIG_ENDIAN)
    frame.putLong(revision).putInt(segments).putShort(entries.size.toShort())
    val limits = LocalUiaBookLimits()
    for (entry in entries) {
        val bytes = try {
            entry.text.encodeToByteArray(throwOnInvalidSequence = true)
        } catch (_: CharacterCodingException) {
            return null
        }
        try {
            if (!limits.admit(entry.id, entry.kind, bytes.size, entry.createdAtMs, entry.remindAtMs)) return null
            repeat(16) { index -> frame.put(entry.id.substring(index * 2, index * 2 + 2).toInt(16).toByte()) }
            frame.put(if (entry.kind == LocalUiaBookKind.Memory) 1.toByte() else 2.toByte())
            frame.putLong(entry.createdAtMs).putLong(entry.remindAtMs ?: 0L)
            frame.putShort(bytes.size.toShort()).put(bytes)
        } finally {
            bytes.fill(0)
        }
    }
    return frame.position()
}

/** Null for anything but one complete, valid book of exactly [length] bytes. */
internal fun decodeLocalUiaBook(frame: ByteBuffer, length: Int): LocalUiaBookResult.Book? {
    if (length !in BookHeaderBytes..BookBytes || length > frame.capacity()) return null
    frame.clear()
    frame.order(ByteOrder.BIG_ENDIAN)
    frame.limit(length)
    val revision = frame.long
    val segments = frame.int
    val count = frame.short.toInt() and 0xffff
    if (revision <= 0 || segments == 0 || count > BookEntries) return null
    val limits = LocalUiaBookLimits()
    val entries = ArrayList<LocalUiaBookEntry>(count)
    repeat(count) {
        if (frame.remaining() < BookEntryBytes) return null
        val id = buildString(32) {
            repeat(16) { append((frame.get().toInt() and 0xff).toString(16).padStart(2, '0')) }
        }
        val kind = when (frame.get().toInt()) {
            1 -> LocalUiaBookKind.Memory
            2 -> LocalUiaBookKind.Note
            else -> return null
        }
        val created = frame.long
        val remind = frame.long.takeIf { it != 0L }
        val size = frame.short.toInt() and 0xffff
        if (size > frame.remaining() || !limits.admit(id, kind, size, created, remind)) return null
        val bytes = ByteArray(size)
        val text = try {
            frame.get(bytes)
            bytes.decodeToString(throwOnInvalidSequence = true)
        } catch (_: CharacterCodingException) {
            return null
        } finally {
            bytes.fill(0)
        }
        entries.add(LocalUiaBookEntry(id, kind, text, created, remind))
    }
    return if (frame.hasRemaining()) null else LocalUiaBookResult.Book(revision, entries)
}

internal class CreatedWorkSession<S>(val session: S, val assigned: Boolean)

/** One creation. A failed assignment is reported, never repaired by creating again. */
internal inline fun <S> createWorkSessionOnce(create: () -> S, assign: (S) -> Unit): CreatedWorkSession<S> {
    val session = create()
    val assigned = try {
        assign(session)
        true
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: LinkageError) {
        false
    } catch (_: Exception) {
        false
    }
    return CreatedWorkSession(session, assigned)
}
