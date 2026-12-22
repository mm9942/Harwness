package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaLive
import uniffi.harw_mobile_ffi.MobilePersonalUiaLiveEvent as LiveEvent
import uniffi.harw_mobile_ffi.MobilePersonalUiaLiveStatus as LiveStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaLiveStop as LiveStop
import uniffi.harw_mobile_ffi.MobilePersonalUiaLiveUpdate
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole

private const val MaxLiveChars = 64 * 1024

/**
 * One reply while it is written. The text is provisional and exists only here: it is
 * never saved, exported, copied to notes or announced.
 */
internal class PersonalUiaLiveTurn(
    val number: ULong,
    val own: Boolean,
    /** The send of this screen, whose own result is shown elsewhere. */
    val sentHere: Boolean,
    private val pageBefore: PersonalUiaHistoryView?,
) {
    val stop = AssistantStop("")
    var text by mutableStateOf("")
        private set
    var gap by mutableStateOf(false)
        private set
    var finished by mutableStateOf(false)
        private set

    fun append(more: String) {
        val all = text + more
        if (all.length <= MaxLiveChars) {
            text = all
            return
        }
        val rest = all.takeLast(MaxLiveChars)
        text = if (rest.first().isLowSurrogate()) rest.drop(1) else rest
        gap = true
    }

    fun skip() {
        gap = true
        if (text.isNotEmpty()) append("\n…\n")
    }

    fun finish() {
        finished = true
    }

    /**
     * The host stores the message before it asks the model. A page loaded since the start
     * that ends with an assistant message therefore already contains this reply.
     */
    fun visible(page: PersonalUiaHistoryView?): Boolean =
        page == null || page === pageBefore || page.rows.lastOrNull()?.role != MobilePersonalUiaMessageRole.ASSISTANT
}

/** How the last reply ended without a saved message. [detail] is the provider's own answer. */
internal class PersonalUiaLiveNotice(val text: Int, val detail: String = "")

/** What the live view shows. It settles no receipt, next message, badge or notice. */
internal class PersonalUiaLiveState {
    var turn by mutableStateOf<PersonalUiaLiveTurn?>(null)
        private set
    var notice by mutableStateOf<PersonalUiaLiveNotice?>(null)
        private set
    var connected by mutableStateOf(false)
        private set
    var canStop by mutableStateOf(false)
        private set
    /** The shown page may lack a newer message. */
    var checkHistory by mutableStateOf(false)

    fun adopt(update: MobilePersonalUiaLiveUpdate, page: PersonalUiaHistoryView?, sending: Boolean) {
        when (update.status) {
            LiveStatus.FOLLOWING -> {
                connected = true
                canStop = update.canStop
                update.events.forEach { adopt(it, page, sending) }
                if (update.checkHistory) checkHistory = true
            }
            LiveStatus.USE_HISTORY -> turn = null
            LiveStatus.WAITING, LiveStatus.LOST -> connected = false
            LiveStatus.UNSUPPORTED, LiveStatus.ENDED -> clear()
        }
    }

    private fun adopt(event: LiveEvent, page: PersonalUiaHistoryView?, sending: Boolean) {
        when (event) {
            is LiveEvent.Started -> {
                turn = PersonalUiaLiveTurn(event.turn, event.own, sentHere = event.own && sending, pageBefore = page)
                notice = null
            }
            is LiveEvent.Text -> turn?.append(event.text)
            is LiveEvent.Gap -> turn?.skip()
            is LiveEvent.Committed -> turn?.finish()
            is LiveEvent.Stopped -> end(R.string.assistant_follow_up_stopped, sending)
            is LiveEvent.Unclear -> end(R.string.uia_live_unclear, sending)
            is LiveEvent.Failed -> {
                turn = null
                notice = PersonalUiaLiveNotice(
                    R.string.uia_live_failed,
                    listOfNotNull(event.provider, event.status?.toString(), event.message).joinToString(" · "),
                )
            }
        }
    }

    /** The result of a send on this screen already says how it ended. */
    private fun end(text: Int, sending: Boolean) {
        val said = turn?.let { it.own && (it.sentHere || sending) } == true
        turn = null
        if (!said) notice = PersonalUiaLiveNotice(text)
    }

    /** The shown page now has the finished reply. */
    fun settleFinished() {
        if (turn?.finished == true) turn = null
    }

    fun clear() {
        turn = null
        notice = null
        connected = false
        canStop = false
        checkHistory = false
    }
}

/** Pause before the next try. A view that gave way comes back sooner while a reply is due. */
internal fun personalUiaLiveDelay(status: LiveStatus, failures: Int, sending: Boolean): Long = when (status) {
    LiveStatus.WAITING -> if (sending) 2_000L else 20_000L
    else -> (2_000L shl (failures - 1).coerceIn(0, 5)).coerceAtMost(60_000L)
}

private suspend fun followPersonalUiaReply(
    live: MobilePersonalUiaLive,
    state: PersonalUiaLiveState,
    page: () -> PersonalUiaHistoryView?,
    sending: () -> Boolean,
) {
    var failures = 0
    var following = 0
    while (true) {
        val update = live.next()
        state.adopt(update, page(), sending())
        when (update.status) {
            LiveStatus.FOLLOWING -> {
                // The first answer only opened the view.
                if (++following > 1) failures = 0
                if (update.events.isEmpty()) delay(250)
            }
            LiveStatus.USE_HISTORY -> delay(1_000)
            LiveStatus.WAITING, LiveStatus.LOST -> {
                following = 0
                if (update.status == LiveStatus.LOST) failures++
                // A new send has a reply to show at once.
                val wasSending = sending()
                withTimeoutOrNull(personalUiaLiveDelay(update.status, failures, wasSending)) {
                    awaitState { sending() && !wasSending }
                }
            }
            LiveStatus.UNSUPPORTED, LiveStatus.ENDED -> return
        }
    }
}

/** Loads the newest page at most once for each newly saved message it lacks. */
private suspend fun refreshPersonalUiaPage(
    state: PersonalUiaLiveState,
    page: () -> PersonalUiaHistoryView?,
    missing: () -> Boolean,
    idle: () -> Boolean,
    mayRefresh: () -> Boolean,
    onRefresh: () -> Unit,
) {
    while (true) {
        awaitState { state.checkHistory && idle() && page() != null }
        val shown = page()
        if (!missing()) {
            state.checkHistory = false
            state.settleFinished()
            continue
        }
        if (!mayRefresh()) {
            awaitState { mayRefresh() || page() !== shown }
            continue
        }
        // Before the read, so that a message saved meanwhile is not lost.
        state.checkHistory = false
        onRefresh()
        awaitState { page() != null && page() !== shown }
        state.settleFinished()
    }
}

/**
 * The running reply below the messages. Without a live view on the server it stays empty and
 * the chat works as before. [idle] and [mayRefresh] guard the only automatic page read.
 */
@Composable
internal fun PersonalUiaLiveReply(
    access: PersonalUiaAccess,
    name: String,
    page: PersonalUiaHistoryView?,
    sending: Boolean,
    idle: () -> Boolean,
    mayRefresh: () -> Boolean,
    onRefresh: () -> Unit,
    onStopped: suspend () -> Unit,
) {
    val currentPage by rememberUpdatedState(page)
    val currentSending by rememberUpdatedState(sending)
    val currentIdle by rememberUpdatedState(idle)
    val currentMayRefresh by rememberUpdatedState(mayRefresh)
    val refresh by rememberUpdatedState(onRefresh)
    val stopped by rememberUpdatedState(onStopped)
    val scope = rememberCoroutineScope()
    val state = remember(access) { PersonalUiaLiveState() }
    var live by remember(access) { mutableStateOf<MobilePersonalUiaLive?>(null) }
    LaunchedEffect(access) {
        if (MobilePersonalUiaFunction.LIVE !in access.offeredFunctions()) return@LaunchedEffect
        // Only then the page is protected against screenshots.
        awaitState { currentPage != null || currentSending }
        val opened = access.liveReply() ?: return@LaunchedEffect
        live = opened
        try {
            coroutineScope {
                val history = launch {
                    refreshPersonalUiaPage(
                        state, { currentPage }, { access.liveReplyMissing(opened) },
                        { currentIdle() }, { currentMayRefresh() }, { refresh() },
                    )
                }
                followPersonalUiaReply(opened, state, { currentPage }, { currentSending })
                history.cancel()
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // Only the live view ends. The visit and sending do not depend on it.
        } finally {
            live = null
            state.clear()
            opened.close()
        }
    }

    val turn = state.turn
    if (turn != null && turn.visible(page)) {
        Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium, tonalElevation = 1.dp) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(name, style = MaterialTheme.typography.labelLarge)
                if (!turn.own) {
                    Text(stringResource(R.string.uia_live_other_device), style = MaterialTheme.typography.labelSmall)
                }
                Text(
                    stringResource(when {
                        turn.finished -> R.string.uia_live_finished
                        !state.connected -> R.string.uia_live_interrupted
                        else -> R.string.uia_live_writing
                    }),
                    style = MaterialTheme.typography.labelSmall,
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                )
                if (turn.gap) Text(stringResource(R.string.uia_live_gap), style = MaterialTheme.typography.labelSmall)
                if (turn.text.isNotEmpty()) Text(turn.text, style = MaterialTheme.typography.bodyMedium)
                // While a send runs on this screen, the writing area has the only stop button.
                if (turn.own && !sending && state.connected && state.canStop && !turn.finished) {
                    AssistantStopButton(turn.stop, supported = true, again = false) {
                        turn.stop.request(
                            scope,
                            cancel = {
                                when (live?.stop(turn.number)) {
                                    LiveStop.STOPPED -> true
                                    LiveStop.UNKNOWN -> error("Stop not confirmed")
                                    LiveStop.ALREADY_FINISHED, LiveStop.NOT_RUNNING, LiveStop.REFUSED, null -> false
                                }
                            },
                            onAccepted = { stopped() },
                        )
                    }
                    Text(stringResource(R.string.uia_live_stop_scope), style = MaterialTheme.typography.bodySmall)
                }
                AssistantStopNote(turn.stop, supported = true)
            }
        }
    }
    state.notice?.let { notice ->
        Text(
            stringResource(notice.text),
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
        if (notice.detail.isNotEmpty()) Text(notice.detail, style = MaterialTheme.typography.bodySmall)
    }
}
