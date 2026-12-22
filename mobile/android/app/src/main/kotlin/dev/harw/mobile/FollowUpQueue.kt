package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.SessionCursor

/** The order is part of the saved format. */
internal enum class FollowUpState { Waiting, Paused, Sending, Uncertain }

/** One message written while a reply runs. [id] is its client message id for every attempt. */
internal data class FollowUp(
    val id: String,
    val text: String,
    val images: List<DraftImage> = emptyList(),
    val state: FollowUpState = FollowUpState.Waiting,
    /** The head of the attempt whose answer is open or unknown. */
    val attemptHead: SessionCursor? = null,
    val error: String? = null,
    /** Definite refusals so far. Not saved. */
    val tries: Int = 0,
)

internal enum class FollowUpAdd { Added, NoText, Full, NotReady }

internal const val MaxFollowUps = 20
internal const val MaxFollowUpTries = 3

/** Saving needs several copies of the encoded images. */
internal fun followUpImageBudget(): Long = promptImageBudget() / 4

/** Steps that are not allowed return the unchanged queue. Only the first message can be sent. */
internal data class FollowUpQueue(val items: List<FollowUp> = emptyList()) {
    fun check(text: String, images: List<DraftImage>, budget: Long = followUpImageBudget()): FollowUpAdd = when {
        text.isBlank() -> FollowUpAdd.NoText
        items.size >= MaxFollowUps ||
            (items.flatMap { it.images } + images).sumOf { it.image.dataB64.length.toLong() } > budget -> FollowUpAdd.Full
        else -> FollowUpAdd.Added
    }

    fun add(item: FollowUp): FollowUpQueue {
        if (item.text.isBlank() || items.any { it.id == item.id }) return this
        // The order is fixed, so nothing may pass a paused message.
        val paused = items.any { it.state == FollowUpState.Paused }
        return copy(items = items + item.copy(state = if (paused) FollowUpState.Paused else FollowUpState.Waiting))
    }

    /** A direct send with an unknown delivery. It was written before everything in this queue. */
    fun addUncertain(item: FollowUp): FollowUpQueue {
        if (items.size > MaxFollowUps || items.any { it.id == item.id }) return this
        return copy(items = listOf(item.copy(state = FollowUpState.Uncertain)) + items)
    }

    fun edit(id: String, text: String): FollowUpQueue =
        if (text.isBlank()) this
        else change(id, FollowUpState.Waiting, FollowUpState.Paused) { it.copy(text = text, error = null) }

    /** A message in delivery stays, because its answer is still open. */
    fun remove(id: String): FollowUpQueue =
        if (items.none { it.id == id && it.state != FollowUpState.Sending }) this
        else copy(items = items.filterNot { it.id == id })

    /** One rule for the fixed order, a single delivery and the stop at a paused or uncertain message. */
    fun nextToSend(): FollowUp? = items.firstOrNull()?.takeIf { it.state == FollowUpState.Waiting }

    fun markSending(id: String, head: SessionCursor): FollowUpQueue =
        if (nextToSend()?.id != id) this
        else change(id, FollowUpState.Waiting) {
            it.copy(state = FollowUpState.Sending, attemptHead = head, error = null)
        }

    fun accepted(id: String): FollowUpQueue =
        if (items.none { it.id == id && (it.state == FollowUpState.Sending || it.state == FollowUpState.Uncertain) }) this
        else copy(items = items.filterNot { it.id == id })

    /** A definite refusal: the host has not queued this message. */
    fun refused(id: String, reason: String?, again: Boolean): FollowUpQueue = change(id, FollowUpState.Sending) {
        if (again && it.tries + 1 < MaxFollowUpTries) {
            it.copy(state = FollowUpState.Waiting, tries = it.tries + 1, attemptHead = null)
        } else {
            it.copy(state = FollowUpState.Paused, error = reason, tries = 0, attemptHead = null)
        }
    }

    /** The call was never started, so it does not count as an attempt. */
    fun released(id: String): FollowUpQueue = change(id, FollowUpState.Sending) {
        it.copy(state = FollowUpState.Waiting, attemptHead = null)
    }

    fun uncertain(id: String, reason: String?): FollowUpQueue =
        change(id, FollowUpState.Sending, FollowUpState.Uncertain) {
            it.copy(state = FollowUpState.Uncertain, error = reason)
        }

    fun pauseAll(): FollowUpQueue = changeAll(FollowUpState.Waiting) { it.copy(state = FollowUpState.Paused) }

    fun resume(): FollowUpQueue = changeAll(FollowUpState.Paused) {
        it.copy(state = FollowUpState.Waiting, error = null, tries = 0)
    }

    /** After a restart nothing is sent without the user, and an open delivery is unknown. */
    fun restored(): FollowUpQueue = copy(items = items.map {
        it.copy(
            state = when (it.state) {
                FollowUpState.Waiting, FollowUpState.Paused -> FollowUpState.Paused
                FollowUpState.Sending, FollowUpState.Uncertain -> FollowUpState.Uncertain
            },
            tries = 0,
        )
    })

    private fun change(id: String, vararg from: FollowUpState, next: (FollowUp) -> FollowUp): FollowUpQueue =
        if (items.none { it.id == id && it.state in from }) this
        else copy(items = items.map { if (it.id == id) next(it) else it })

    private fun changeAll(from: FollowUpState, next: (FollowUp) -> FollowUp): FollowUpQueue =
        if (items.none { it.state == from }) this
        else copy(items = items.map { if (it.state == from) next(it) else it })
}

private val SettledSessionStates = setOf(
    MobileSessionState.IDLE, MobileSessionState.FAILED, MobileSessionState.INTERRUPTED, MobileSessionState.CLOSED,
)

private fun WorkspaceState.liveSnapshot(sessionId: String) = windows[sessionId]
    ?.takeIf { online && generation != null && it.generation == generation }?.snapshot?.takeIf { it.online }

/** The turn of the last accepted message, until its end is known. */
internal data class AwaitedTurn(
    /** The newest session list requested before the acceptance. Only a later one can prove the end. */
    val request: Long,
    val seen: Boolean = false,
    val images: SentImageMessage? = null,
) {
    /** `null`: the turn has ended. A lost connection never counts as an end. */
    fun observe(state: WorkspaceState, sessionId: String): AwaitedTurn? {
        val snapshot = state.liveSnapshot(sessionId)
        if (snapshot?.runningTurnId != null) return copy(seen = true)
        // Without the transcript a refusal of the images would go unnoticed.
        if (images != null && snapshot == null) return this
        val row = state.sessions.firstOrNull { it.sessionId == sessionId }
        // A turn that fails before it opens sends no end at all, but the host shows the session as
        // busy before it accepts. A missing row counts too: early sending is safe, endless waiting is not.
        val settled = state.online && state.generation != null &&
            state.sessionSummariesGeneration == state.generation && state.sessionSummariesRequest > request &&
            (row == null || row.state in SettledSessionStates)
        val ended = when {
            settled -> true
            images == null -> snapshot != null && seen
            // The refusal can arrive a moment after the end of the turn.
            else -> imageOutcome(state, sessionId) != SentImageOutcome.Waiting
        }
        return if (ended) null else this
    }

    fun imagesRefused(state: WorkspaceState, sessionId: String): Boolean =
        images != null && imageOutcome(state, sessionId) == SentImageOutcome.Rejected

    private fun imageOutcome(state: WorkspaceState, sessionId: String): SentImageOutcome {
        val sent = images ?: return SentImageOutcome.Waiting
        val snapshot = state.liveSnapshot(sessionId) ?: return SentImageOutcome.Waiting
        return sentImageOutcome(sent, snapshot.transcript, snapshot.head)
    }
}

/** Head for the next queued message, or null while the chat cannot take one. */
internal fun WorkspaceState.followUpHead(sessionId: String): SessionCursor? {
    val view = windows[sessionId] ?: return null
    val snapshot = liveSnapshot(sessionId) ?: return null
    if (stopping || view.answerReloadPending || !snapshot.canSubmit || snapshot.runningTurnId != null ||
        snapshot.approvals.isNotEmpty() || blockingHolder(view.holder, turnRunning = false) != null ||
        pendingActions.any { it.sessionId == sessionId }
    ) return null
    return snapshot.head
}
