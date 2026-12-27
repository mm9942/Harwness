package dev.harw.mobile

import android.content.Context
import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowForward
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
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
import androidx.compose.ui.semantics.error
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileAssistantSessionChange as SessionsChange
import uniffi.harw_mobile_ffi.MobileAssistantSessionChat
import uniffi.harw_mobile_ffi.MobileAssistantSessionMessage
import uniffi.harw_mobile_ffi.MobileAssistantSessionOperation as SessionsOperation
import uniffi.harw_mobile_ffi.MobileAssistantSessionOutcome as SessionsOutcome
import uniffi.harw_mobile_ffi.MobileAssistantSessionRequest
import uniffi.harw_mobile_ffi.MobileAssistantSessionRights
import uniffi.harw_mobile_ffi.MobileAssistantSessionRow
import uniffi.harw_mobile_ffi.MobileAssistantSessionState as SessionsChatState
import uniffi.harw_mobile_ffi.MobileAssistantSessionsCommand as SessionsCommand
import uniffi.harw_mobile_ffi.MobileAssistantSessionsPage
import uniffi.harw_mobile_ffi.MobileAssistantSessionsResult as SessionsResult
import uniffi.harw_mobile_ffi.MobileAssistantSessionsReview
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaSessionsSlot = PersonalUiaSlot(
    header = { SessionsEffects(it) },
    content = { PersonalUiaSessions(it) },
)

/** What one visit knows about its rights over other chats. */
internal class PersonalUiaSessionsState {
    var rights by mutableStateOf<MobileAssistantSessionRights?>(null)
    /** An older coordinator is noticed only on the first read. */
    var unsupported by mutableStateOf(false)
    /** It is known whether an earlier run of the app has left a request. */
    var restored by mutableStateOf(false)

    fun learn(reply: MobileAssistantSessionsPage) {
        reply.rights?.let { rights = it }
        if (reply.status == Status.UNSUPPORTED && rights == null) unsupported = true
    }

    /** Unknown rights show nothing, so a server without the function looks as before. */
    fun offered(): Boolean = !unsupported && rights?.let {
        it.list || it.history || it.follow || it.notices || it.instruct || it.stop
    } == true
}

private const val SavedSessionRequest = "session-request"

/** The protected file of one request. Writing is the same as for any other waiting message. */
private class SessionStorage(
    private val context: Context,
    private val target: FollowUpKey,
    private val file: AssistantFollowUpStorage,
) {
    /** Unlike the shared read this keeps an unreadable file apart from a missing one. */
    suspend fun read(): FollowUpLoad = withContext(Dispatchers.IO) {
        try {
            SharedStorageLock.withLock { DeviceStore(context).followUps.load(target) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            FollowUpLoad.Unreadable
        }
    }

    suspend fun save(queue: FollowUpQueue): Boolean = file.save(queue)
    suspend fun clear() = file.clear()
}

/** Null while the assistant or the owner of this device is not completely known. */
private fun sessionStorage(context: Context, access: PersonalUiaAccess): SessionStorage? {
    val owner = access.conversationOwner() ?: return null
    val app = context.applicationContext as HarwApplication
    val id = "${personalFollowUps(owner)}:$SavedSessionRequest"
    // The same key as in assistantFollowUpStorage.
    val target = FollowUpKey.of(ChatFileSlot(ChatFileOwner.of(app.connection.state.value), id)) ?: return null
    val file = assistantFollowUpStorage(app, app.connection, id) ?: return null
    return SessionStorage(app, target, file)
}

/** One confirmed change and what is known about it. It is never sent again, only looked up. */
private class SentSession(
    val request: MobileAssistantSessionRequest,
    private val storage: SessionStorage,
    sending: Boolean,
) {
    val operation: SessionsOperation = request.operation()
    val chat: String? = request.chatName()
    /** The answer to the confirmation is still expected. */
    var sending by mutableStateOf(sending)
    /** A later receipt can still say more. */
    var open by mutableStateOf(true)
    /** The saved copy still exists. Nothing new may replace it. */
    var saved by mutableStateOf(true)
    var checking by mutableStateOf(false)
    var text by mutableStateOf(R.string.uia_sessions_open_request)
    /** How long the host still has to wait before a look is safe. */
    var waitMillis = 0L

    suspend fun learn(result: SessionsResult?) {
        waitMillis = 0L
        when (result) {
            is SessionsResult.Receipt -> withContext(NonCancellable) {
                val requested = result.outcome == SessionsOutcome.REQUESTED
                // An unknown outcome stays saved until the owner closes it.
                if (!requested && result.outcome != SessionsOutcome.UNKNOWN) forget()
                text = result.outcome.sessionLabel(result.operation)
                open = requested
            }
            is SessionsResult.Waiting -> {
                waitMillis = result.waitMillis.coerceAtMost(MaxSessionWaitMillis.toULong()).toLong() + 1_000L
            }
            // A failed read says nothing new.
            else -> Unit
        }
    }

    suspend fun forget() {
        withContext(NonCancellable) {
            storage.clear()
            saved = false
        }
    }

    suspend fun check(access: PersonalUiaAccess, entry: PersonalUiaEntry) {
        if (sending || checking || !open) return
        checking = true
        try {
            val reply = access.assistantSessionReceipt(entry, request) ?: return
            reply.review?.close()
            // The handle of this record stays the only one.
            reply.request?.takeIf { it !== request }?.close()
            access.sessionsState.learn(reply)
            learn(reply.result)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // The state shown before stays true.
        } finally {
            checking = false
        }
    }
}

/** The newest confirmed change. It outlives a visit and a rotation, and its saved copy the app. */
private var sentSession by mutableStateOf<SentSession?>(null)

private fun followSent(next: SentSession?) {
    val last = sentSession
    sentSession = next
    last?.request?.close()
}

private fun sentSessionOf(access: PersonalUiaAccess): SentSession? =
    sentSession?.takeIf { access.followsAssistantSession(it.request) }

private suspend fun closeSent(last: SentSession) {
    withContext(NonCancellable) {
        last.forget()
        if (sentSession === last) followSent(null)
    }
}

/** Looks once for a request that an earlier run of the app has left. */
private suspend fun restoreSession(context: Context, access: PersonalUiaAccess, current: () -> Boolean) {
    if (sentSessionOf(access) == null) {
        val storage = sessionStorage(context, access) ?: return
        val document = when (val saved = storage.read()) {
            FollowUpLoad.Missing -> null
            // It may hold an open request, so nothing new is sent until it can be read.
            FollowUpLoad.Unreadable -> return
            is FollowUpLoad.Found -> saved.queue.items.singleOrNull()?.text ?: return
        }
        if (!current()) return
        if (document != null && sentSessionOf(access) == null) {
            val request = access.restoreAssistantSession(document)
            when {
                request != null -> followSent(SentSession(request, storage, sending = false))
                access.conversationOwner() == null -> return
                // Nobody can look it up any more, and it is never sent again.
                else -> storage.clear()
            }
        }
    }
    access.sessionsState.restored = true
}

private const val MaxSessionWaitMillis = 120_000L
private val sessionReads = longArrayOf(2_000L, 4_000L, 8_000L, 15_000L, 30_000L)

/** Reads the rights of this device, finds a saved request and follows an open one. All of it is
 * bounded, runs beside the foreground reads and changes nothing. */
@Composable
private fun SessionsEffects(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val state = access.sessionsState
    val context = LocalContext.current.applicationContext
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(access, entry.slot, entry.reference, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            for (wait in sessionReads) {
                try {
                    if (!state.restored && latest.current()) restoreSession(context, access) { latest.current() }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    // Without this check nothing new can be sent.
                }
                if (state.restored) break
                delay(wait)
            }
        }
    }
    LaunchedEffect(access, entry.slot, entry.reference, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            for (wait in sessionReads) {
                delay(wait)
                if (state.rights != null || state.unsupported) break
                if (!latest.current()) continue
                try {
                    access.assistantSessions(entry, SessionsCommand.Load, null)?.let { reply ->
                        reply.review?.close()
                        reply.request?.close()
                        state.learn(reply)
                    }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    // The rights stay unknown.
                }
            }
        }
    }
    val last = sentSessionOf(access)?.takeIf { it.open } ?: return
    LaunchedEffect(access, entry.slot, entry.reference, lifecycle, last, last.sending) {
        if (last.sending) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            for (wait in sessionReads) {
                delay(if (last.waitMillis > 0L) last.waitMillis else wait)
                if (!last.open) break
                if (latest.current()) last.check(access, entry)
            }
        }
    }
}

/** One answer with the time before its read. It owns the handles of its reply. */
private class SessionsPage(
    val result: SessionsResult,
    val review: MobileAssistantSessionsReview?,
    val request: MobileAssistantSessionRequest?,
    private val started: Long,
    private val validFor: ULong,
) {
    /** Its time is over. The content must not be shown any more. */
    var expired by mutableStateOf(false)
    private var closed = false

    fun live() = !expired && remaining() > 0L
    fun remaining() = remainingPersonalUiaGrant(started, validFor, SystemClock.elapsedRealtime())
    fun close() {
        if (closed) return
        closed = true
        review?.close()
        request?.close()
    }
}

private class SessionsWindow {
    var list by mutableStateOf<SessionsPage?>(null)
    var chat by mutableStateOf<SessionsPage?>(null)
    var review by mutableStateOf<SessionsPage?>(null)
    var running by mutableStateOf<Job?>(null)
    var following by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    /** The instruction being written. It stays when a page expires, but only for its own chat. */
    var text by mutableStateOf("")
    /** The chat that [text] was written for. */
    private var textChat: MobileAssistantSessionRow? = null

    fun show(next: SessionsPage) {
        val last = chat
        chat = next
        textChat = (next.result as? SessionsResult.Chat)?.chat?.row
        last?.close()
    }

    /** A chat opened from the list. A text written for another one must not appear in it. */
    fun showOpened(next: SessionsPage) {
        val row = (next.result as? SessionsResult.Chat)?.chat?.row
        if (row == null || textChat?.isSameChat(row) != true) text = ""
        show(next)
    }

    fun showList(next: SessionsPage) {
        val last = list
        list = next
        last?.close()
    }

    fun stopFollowing() {
        following?.cancel()
        following = null
    }

    fun closeReview() {
        review?.close()
        review = null
    }

    fun closeChat() {
        stopFollowing()
        closeReview()
        chat?.close()
        chat = null
    }

    fun drop() {
        closeChat()
        list?.close()
        list = null
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
        text = ""
        textChat = null
    }
}

/** The app gets no chat ID. Without a name and a creation time two chats never count as the same. */
private fun MobileAssistantSessionRow.isSameChat(other: MobileAssistantSessionRow) =
    name != null && createdAt != null && name == other.name && createdAt == other.createdAt

private const val QuickSessionReads = 12
private const val AllSessionReads = 32

/** At most one window with at most one foreground request. A change is sent once and then only looked up. */
private class SessionsRun(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val context: Context,
    private val jobs: CoroutineScope,
    private val latest: () -> PersonalUiaSlotProps,
) {
    var active by mutableStateOf<SessionsWindow?>(null)
        private set

    fun open() {
        if (!latest().idle() || !latest().current() || active != null) return
        latest().onProtect()
        list(SessionsWindow().also { active = it })
    }

    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }

    private fun live(window: SessionsWindow) = active === window && latest().current()

    private fun ready(window: SessionsWindow) = window.running == null && live(window) && latest().idle()

    private fun perform(window: SessionsWindow, @StringRes failure: Int, work: suspend CoroutineScope.() -> Unit) {
        window.notice = null
        // Only one read of a chat at a time.
        window.stopFollowing()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                work()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = failure
            } finally {
                window.writing = false
                window.running = null
            }
            if (window.review == null) follow(window)
        }
        if (job.isActive) window.running = job
    }

    fun list(window: SessionsWindow) {
        if (!ready(window)) return
        window.drop()
        perform(window, R.string.uia_management_unavailable) { readList(window) }
    }

    private suspend fun readList(window: SessionsWindow) {
        val page = ask(window, SessionsCommand.List, null) ?: return
        if (page.result !is SessionsResult.Chats) return unexpected(window, page)
        window.showList(page)
        if (access.sessionsState.rights?.notices != true) return
        val noticed = ask(window, SessionsCommand.Notices, page) ?: return
        if (noticed.result !is SessionsResult.Chats) return unexpected(window, noticed)
        window.showList(noticed)
    }

    fun more(window: SessionsWindow) {
        val list = window.list ?: return
        if (!ready(window) || !list.live()) return
        perform(window, R.string.uia_management_unavailable) {
            val page = ask(window, SessionsCommand.More, list) ?: return@perform
            if (page.result is SessionsResult.Chats) window.showList(page) else unexpected(window, page)
        }
    }

    fun openChat(window: SessionsWindow, index: Int) {
        val list = window.list ?: return
        if (!ready(window) || !list.live()) return
        perform(window, R.string.uia_management_unavailable) {
            val page = ask(window, SessionsCommand.Open(index.toUInt()), list) ?: return@perform
            if (page.result is SessionsResult.Chat) window.showOpened(page) else unexpected(window, page)
        }
    }

    fun older(window: SessionsWindow) {
        val chat = window.chat ?: return
        if (!ready(window) || !chat.live()) return
        perform(window, R.string.uia_management_unavailable) {
            val page = ask(window, SessionsCommand.Older, chat) ?: return@perform
            if (page.result is SessionsResult.Chat) window.show(page) else unexpected(window, page)
        }
    }

    /** A written text stays. Without an opened chat this is a new list. */
    fun reload(window: SessionsWindow) {
        if (!ready(window)) return
        if (window.chat == null) return list(window)
        perform(window, R.string.uia_management_unavailable) { reread(window) }
    }

    fun back(window: SessionsWindow) {
        if (window.running != null) return
        window.notice = null
        if (window.review != null) {
            window.closeReview()
            follow(window)
            return
        }
        window.closeChat()
        window.text = ""
        if (window.list?.live() != true) list(window)
    }

    /** The opened chat as the host has it now, with the messages already shown. */
    private suspend fun reread(window: SessionsWindow) {
        val chat = window.chat ?: return
        val page = ask(window, SessionsCommand.Refresh, chat) ?: return
        when (page.result) {
            is SessionsResult.Chat -> window.show(page)
            SessionsResult.Gone -> {
                page.close()
                window.drop()
                readList(window)
                if (active === window && window.list != null) window.notice = R.string.uia_sessions_gone
            }
            else -> unexpected(window, page)
        }
    }

    /** Changes nothing. The host checks the chat again. */
    fun preview(window: SessionsWindow, change: SessionsChange) {
        val chat = window.chat ?: return
        if (!ready(window) || !chat.live() || window.review != null) return
        blocked()?.let {
            window.notice = it
            return
        }
        perform(window, R.string.uia_management_unavailable) {
            val page = ask(window, SessionsCommand.Preview(change), chat) ?: return@perform
            when (page.result) {
                is SessionsResult.Review -> window.review = page
                SessionsResult.Conflict -> {
                    page.close()
                    window.notice = R.string.uia_sessions_conflict
                    reread(window)
                }
                else -> unexpected(window, page)
            }
        }
    }

    /** Why nothing new can be sent. An unresolved request must never be replaced. */
    @StringRes
    private fun blocked(): Int? = when {
        sentSessionOf(access)?.saved == true -> R.string.uia_sessions_request_first
        // Nobody knows yet whether an earlier request is still open.
        !access.sessionsState.restored -> R.string.uia_sessions_not_saved
        else -> null
    }

    /** Sends once. The request is saved before that, so that a lost answer leaves only its receipt to look up. */
    fun confirm(window: SessionsWindow) {
        val page = window.review ?: return
        if (!ready(window) || !page.live() || page.result !is SessionsResult.Review) return
        val review = page.review ?: return
        val request = page.request ?: return
        blocked()?.let {
            window.notice = it
            return
        }
        val storage = sessionStorage(context, access)
        val document = request.document()
        if (storage == null || document == null) {
            window.closeReview()
            window.notice = R.string.uia_sessions_not_saved
            return
        }
        // From here on this job owns both handles.
        window.review = null
        window.writing = true
        perform(window, R.string.uia_management_unavailable) {
            var sent: SentSession? = null
            var mine = false
            try {
                when (storage.read()) {
                    FollowUpLoad.Missing -> Unit
                    // A request of an earlier visit is found again by the next one.
                    is FollowUpLoad.Found -> {
                        window.notice = R.string.uia_sessions_request_first
                        return@perform
                    }
                    // It may hold an open request, so it is not replaced.
                    FollowUpLoad.Unreadable -> {
                        window.notice = R.string.uia_sessions_not_saved
                        return@perform
                    }
                }
                mine = true
                val item = FollowUp(SavedSessionRequest, document, state = FollowUpState.Uncertain)
                if (!storage.save(FollowUpQueue(listOf(item)))) {
                    window.notice = R.string.uia_sessions_not_saved
                    return@perform
                }
                ensureActive()
                if (!live(window) || !page.live()) {
                    window.notice = R.string.uia_sessions_not_sent
                    return@perform
                }
                sent = SentSession(request, storage, sending = true)
                sent.text = R.string.uia_sessions_lost
                followSent(sent)
                send(window, sent, review)
            } finally {
                review.close()
                if (sent != null) {
                    sent.sending = false
                } else {
                    // Nothing was sent, so nothing may be looked up later.
                    request.close()
                    if (mine) withContext(NonCancellable) { storage.clear() }
                }
            }
        }
    }

    private suspend fun send(window: SessionsWindow, sent: SentSession, review: MobileAssistantSessionsReview) {
        val reply = try {
            access.assistantSessions(entry, SessionsCommand.Confirm, review)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        reply?.review?.close()
        reply?.request?.close()
        reply?.let(access.sessionsState::learn)
        val result = reply?.result
        when {
            result is SessionsResult.Receipt -> {
                window.text = ""
                sent.learn(result)
            }
            result == SessionsResult.Conflict || result == SessionsResult.Refused || reply?.status.provesUnsent() -> {
                closeSent(sent)
                if (active !== window) return
                when (result) {
                    SessionsResult.Conflict -> {
                        window.notice = R.string.uia_sessions_conflict
                        window.writing = false
                        reread(window)
                    }
                    SessionsResult.Refused -> {
                        window.drop()
                        window.notice = R.string.uia_sessions_refused
                    }
                    else -> window.notice = R.string.uia_sessions_not_sent
                }
            }
            // The request stays open. It is only looked up from now on.
            else -> window.text = ""
        }
    }

    /** Bounded looks at the opened chat. Leaving the chat, the window or the app ends them. */
    fun follow(window: SessionsWindow) {
        if (window.following != null || window.running != null || !live(window) || !followable(window.chat)) return
        val job = jobs.launch(start = CoroutineStart.LAZY) {
            for (read in 0 until AllSessionReads) {
                val chat = window.chat?.takeIf { followable(it) } ?: break
                val behind = (chat.result as? SessionsResult.Chat)?.chat?.behind == true
                delay(if (behind) 500L else if (read < QuickSessionReads) 5_000L else 15_000L)
                if (!live(window) || window.chat !== chat || !followOnce(window, chat)) break
            }
            // Another job may already have taken over.
            if (isActive) window.following = null
        }
        window.following = job
        job.start()
    }

    private fun followable(page: SessionsPage?): Boolean {
        val chat = (page?.result as? SessionsResult.Chat)?.chat ?: return false
        return page.live() && page.review != null && chat.row.canFollow && !chat.ended
    }

    /** False ends the following. */
    private suspend fun CoroutineScope.followOnce(window: SessionsWindow, from: SessionsPage): Boolean {
        val started = SystemClock.elapsedRealtime()
        val reply = try {
            access.assistantSessions(entry, SessionsCommand.Follow, from.review)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        if (reply == null || !isActive || window.chat !== from ||
            reply.status == Status.BUSY || reply.status == Status.UNAVAILABLE
        ) {
            // No answer says nothing about the chat.
            reply?.review?.close()
            reply?.request?.close()
            return isActive && window.chat === from
        }
        val page = take(window, reply, started) ?: return false
        if (page.result !is SessionsResult.Chat) {
            unexpected(window, page)
            return false
        }
        window.show(page)
        return true
    }

    /** The time of a shown page is over. A written text waits for a reload of its chat. */
    fun lapse(window: SessionsWindow, page: SessionsPage) {
        page.expired = true
        // The running read decides what comes next.
        if (window.running != null) return
        when {
            window.review === page -> window.closeReview()
            window.chat === page && window.text.isNotBlank() -> {
                window.stopFollowing()
                if (window.notice == null) window.notice = R.string.uia_sessions_expired
                return
            }
            window.chat === page || window.list === page -> window.drop()
            else -> return
        }
        window.notice = R.string.uia_sessions_expired
    }

    private suspend fun ask(window: SessionsWindow, command: SessionsCommand, from: SessionsPage?): SessionsPage? {
        val started = SystemClock.elapsedRealtime()
        return take(window, access.assistantSessions(entry, command, from?.review), started)
    }

    private fun unexpected(window: SessionsWindow, page: SessionsPage) {
        page.close()
        window.notice = R.string.uia_management_unavailable
    }

    private fun retire(status: Status) {
        close()
        latest().onRetire(managementNotice(status, null))
    }

    /** The page of a usable answer. Otherwise the reason is shown. A written text always stays. */
    private fun take(window: SessionsWindow, reply: MobileAssistantSessionsPage?, started: Long): SessionsPage? {
        val result = reply?.result
        val page = if (reply == null || result == null) null
            else SessionsPage(result, reply.review, reply.request, started, reply.validForMillis)
        if (reply != null) access.sessionsState.learn(reply)
        if (page == null) {
            reply?.review?.close()
            reply?.request?.close()
        }
        if (!live(window)) {
            page?.close()
            return null
        }
        when (val status = reply?.status ?: Status.UNAVAILABLE) {
            Status.READY -> when {
                page == null -> window.notice = R.string.uia_management_unavailable
                result == SessionsResult.Refused -> ended(window, R.string.uia_sessions_refused)
                !page.live() -> window.notice = R.string.uia_sessions_expired
                else -> return page
            }
            Status.REVOKED -> retire(status)
            Status.REFRESH_REQUIRED -> ended(window, R.string.uia_sessions_expired)
            Status.DENIED -> ended(window, R.string.uia_sessions_denied)
            Status.UNSUPPORTED -> ended(window, R.string.uia_management_unsupported)
            Status.BUSY -> window.notice = R.string.uia_sessions_busy
            else -> window.notice = managementNotice(status, null)
        }
        page?.close()
        return null
    }

    /** What is shown was read with rights that no longer count. */
    private fun ended(window: SessionsWindow, @StringRes notice: Int) {
        window.drop()
        window.notice = notice
    }
}

/** The connection failed or the review was over before the change was sent. */
private fun Status?.provesUnsent(): Boolean =
    this == Status.UNAVAILABLE || this == Status.REFRESH_REQUIRED || this == Status.UNSUPPORTED

/** Ends with the composition, another selection or a pause of the app. A sent request goes on in its record. */
@Composable
private fun rememberSessionsRun(props: PersonalUiaSlotProps): SessionsRun {
    val access = props.access
    val entry = props.entry
    val context = LocalContext.current.applicationContext
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val run = remember(access, entry.slot, entry.reference) { SessionsRun(access, entry, context, jobs) { latest } }
    DisposableEffect(run, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) run.close()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            run.close()
        }
    }
    return run
}

@Composable
private fun PersonalUiaSessions(props: PersonalUiaSlotProps) {
    val run = rememberSessionsRun(props)
    val last = sentSessionOf(props.access)
    if (props.access.sessionsState.offered() || run.active != null) {
        OutlinedButton(enabled = props.idle() && run.active == null, onClick = run::open) {
            Text(stringResource(R.string.uia_sessions_title))
        }
    }
    if (last != null && run.active == null && props.current()) SentSessionOutcome(props, last)
    run.active?.let { SessionsDialog(props, run, it) }
}

@Composable
private fun SentSessionOutcome(props: PersonalUiaSlotProps, last: SentSession) {
    val latest by rememberUpdatedState(props)
    val jobs = rememberCoroutineScope()
    Text(stringResource(last.operation.sessionLabel()), style = MaterialTheme.typography.titleSmall)
    Text(last.chat ?: stringResource(R.string.uia_sessions_unnamed))
    Text(stringResource(if (last.sending) R.string.uia_sessions_sending else last.text))
    if (last.sending) return
    if (last.open) TextButton(enabled = !last.checking, onClick = {
        if (latest.current()) jobs.launch { last.check(props.access, props.entry) }
    }) { Text(stringResource(R.string.uia_sessions_check)) }
    TextButton(enabled = !last.checking, onClick = { jobs.launch { closeSent(last) } }) {
        Text(stringResource(R.string.review_close))
    }
}

@Composable
private fun SessionsDialog(props: PersonalUiaSlotProps, run: SessionsRun, window: SessionsWindow) {
    if (!props.current()) return
    val review = window.review
    val chat = window.chat
    val shown = review ?: chat ?: window.list
    LaunchedEffect(window, shown, window.running == null) {
        val page = shown ?: return@LaunchedEffect
        while (page.remaining() > 0L) delay(minOf(1_000L, page.remaining()))
        run.lapse(window, page)
    }
    val reviewed = review?.result as? SessionsResult.Review
    val enabled = props.idle() && window.running == null
    val last = sentSessionOf(props.access)
    HarwAlertDialog(
        onDismissRequest = { if (!window.writing) run.close() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(reviewed?.operation?.sessionReview() ?: R.string.uia_sessions_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.writing) {
                    Text(stringResource(R.string.uia_sessions_sending))
                    return@Column
                }
                if (window.running != null) Text(stringResource(R.string.uia_management_check))
                window.notice?.let { Text(stringResource(it)) }
                if (review != null && reviewed != null) {
                    if (review.live()) SessionsReview(reviewed)
                    return@Column
                }
                if (last != null) {
                    SentSessionOutcome(props, last)
                    HorizontalDivider()
                }
                val opened = (chat?.result as? SessionsResult.Chat)?.chat
                val rows = window.list?.takeIf { it.live() }?.result as? SessionsResult.Chats
                when {
                    chat != null && opened != null -> {
                        if (chat.live()) {
                            SessionsChat(
                                opened, enabled, following = window.following != null || window.running != null,
                                onOlder = { run.older(window) }, onFollow = { run.follow(window) },
                            )
                        } else Text(opened.row.title(), style = MaterialTheme.typography.titleSmall)
                        SessionsActions(opened.row, window, enabled && chat.live() && last?.saved != true) {
                            run.preview(window, it)
                        }
                        if (last?.saved == true) Text(stringResource(R.string.uia_sessions_request_first))
                    }
                    rows != null -> SessionsList(
                        rows, props.access.sessionsState.rights, enabled, reading = window.running != null,
                        onOpen = { run.openChat(window, it) }, onMore = { run.more(window) },
                    )
                }
                if (chat == null || !chat.live()) TextButton(enabled = enabled, onClick = { run.reload(window) }) {
                    Text(stringResource(R.string.uia_sessions_reload))
                }
            }
        },
        confirmButton = {
            if (review != null && reviewed != null && review.review != null && review.request != null) TextButton(
                enabled = enabled && review.live(), onClick = { run.confirm(window) },
            ) { Text(stringResource(reviewed.operation.sessionConfirm())) }
        },
        dismissButton = {
            if (review != null || chat != null) TextButton(enabled = enabled, onClick = { run.back(window) }) {
                Text(stringResource(R.string.common_back))
            }
            TextButton(enabled = !window.writing, onClick = run::close) { Text(stringResource(R.string.review_close)) }
        },
    )
}

@Composable
private fun SessionsList(
    page: SessionsResult.Chats, rights: MobileAssistantSessionRights?, enabled: Boolean, reading: Boolean,
    onOpen: (Int) -> Unit, onMore: () -> Unit,
) {
    if (rights?.list != true) Text(stringResource(R.string.uia_sessions_no_list))
    else if (page.rows.isEmpty()) Text(stringResource(R.string.uia_sessions_empty))
    page.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        SessionsFacts(row)
        TextButton(enabled = enabled, onClick = { onOpen(index) }) { Text(stringResource(R.string.uia_sessions_open)) }
    }
    if (page.more) OutlinedButton(enabled = enabled, onClick = onMore) { Text(stringResource(R.string.uia_sessions_more)) }
    // Not known is never shown as none.
    val others = page.otherApprovals?.coerceAtMost(Int.MAX_VALUE.toUInt())?.toInt()
    if (others != null && others > 0) {
        Text(pluralStringResource(R.plurals.uia_sessions_other_approvals, others, others))
        Text(stringResource(R.string.uia_sessions_approval_hint))
    }
    if (page.approvalsIncomplete) Text(stringResource(R.string.uia_sessions_approvals_incomplete))
    if (others == null && rights?.notices == true && !reading) Text(stringResource(R.string.uia_sessions_approvals_unknown))
}

@Composable
private fun MobileAssistantSessionRow.title(): String = name ?: stringResource(R.string.uia_sessions_unnamed)

/** An open approval is only shown. Nothing here can answer it. */
@Composable
private fun SessionsFacts(row: MobileAssistantSessionRow) {
    val small = MaterialTheme.typography.bodySmall
    Text(row.title(), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(row.state.sessionLabel()))
    Text(stringResource(R.string.uia_sessions_changed, personalUiaTimestamp(row.updatedAt)), style = small)
    row.createdAt?.let { Text(stringResource(R.string.uia_sessions_created, personalUiaTimestamp(it)), style = small) }
    val since = row.approvalSince
    if (since != null) Text(stringResource(R.string.uia_sessions_approval_open, personalUiaTimestamp(since)))
    if (since != null || row.state == SessionsChatState.WAITING_FOR_APPROVAL) {
        Text(stringResource(R.string.uia_sessions_approval_hint))
    }
}

@Composable
private fun SessionsChat(
    chat: MobileAssistantSessionChat, enabled: Boolean, following: Boolean, onOlder: () -> Unit, onFollow: () -> Unit,
) {
    SessionsFacts(chat.row)
    HorizontalDivider()
    if (chat.older) OutlinedButton(enabled = enabled, onClick = onOlder) {
        Text(stringResource(R.string.uia_sessions_older))
    }
    val messages = chat.messages
    if (messages == null) Text(stringResource(R.string.uia_sessions_no_history))
    else if (messages.isEmpty()) Text(stringResource(R.string.uia_sessions_no_messages))
    messages?.forEach { SessionsMessage(it) }
    when {
        chat.ended -> Text(stringResource(R.string.uia_sessions_ended))
        !chat.row.canFollow -> Unit
        following -> if (messages != null) Text(stringResource(R.string.uia_sessions_following))
        else -> OutlinedButton(enabled = enabled, onClick = onFollow) {
            Text(stringResource(R.string.uia_sessions_follow_again))
        }
    }
}

/** The text of a chat is not trusted, so it stays plain: no Markdown and no links. */
@Composable
internal fun SessionsMessage(message: MobileAssistantSessionMessage) {
    val label = if (message.fromUser) userMessageLabel(message.text, stringResource(R.string.personal_uia_history_you))
        else stringResource(R.string.uia_sessions_reply)
    val time = message.at?.let { personalUiaTimestamp(it) } ?: stringResource(R.string.uia_sessions_time_unknown)
    ChatTurn(message.fromUser, label) {
        Text(time, style = MaterialTheme.typography.labelSmall)
        Text(if (message.fromUser) userMessageText(message.text) else message.text, style = MaterialTheme.typography.bodyLarge)
        if (message.truncated) Text(stringResource(R.string.uia_sessions_truncated), style = MaterialTheme.typography.bodySmall)
    }
}

/** Only what is permitted and possible right now has a field or a button. */
@Composable
private fun SessionsActions(
    row: MobileAssistantSessionRow, window: SessionsWindow, enabled: Boolean, onPreview: (SessionsChange) -> Unit,
) {
    if (row.canInstruct) {
        SessionsInstructionInput(window.text, enabled, { window.text = it }) { text ->
            onPreview(SessionsChange.Instruct(text))
        }
    }
    if (row.canStop) OutlinedButton(enabled = enabled, onClick = { onPreview(SessionsChange.Stop) }) {
        Text(stringResource(R.string.uia_sessions_stop))
    }
}

/** This action opens review; the instruction is not sent by the arrow. */
@Composable
internal fun SessionsInstructionInput(
    text: String, enabled: Boolean, onTextChange: (String) -> Unit, onReview: (String) -> Unit,
) {
    val valid = validSessionInstruction(text)
    val invalid = text.isNotEmpty() && !valid
    val invalidMessage = stringResource(R.string.uia_sessions_instruction_invalid)
    ChatInput(
        value = text, onValueChange = onTextChange, hint = stringResource(R.string.uia_sessions_instruction),
        maxLines = 8, modifier = Modifier.semantics { if (invalid) error(invalidMessage) },
    ) {
        FilledIconButton(enabled = enabled && valid, onClick = { onReview(text) }) {
            Icon(Icons.AutoMirrored.Outlined.ArrowForward, stringResource(R.string.uia_sessions_review))
        }
    }
    if (invalid) Text(invalidMessage, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error)
    else Text(
        stringResource(R.string.uia_sessions_review), style = MaterialTheme.typography.labelSmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
private fun SessionsReview(review: SessionsResult.Review) {
    SessionsFacts(review.row)
    HorizontalDivider()
    review.text?.let { Text(it) }
    Text(stringResource(review.operation.sessionEffect()))
}

private const val SessionInstructionBytes = 4_096

private fun validSessionInstruction(text: String) = validOwnerText(text, SessionInstructionBytes, multiline = true)

@StringRes
private fun SessionsChatState.sessionLabel(): Int = when (this) {
    SessionsChatState.IDLE -> R.string.uia_sessions_state_idle
    SessionsChatState.RUNNING -> R.string.uia_sessions_state_running
    SessionsChatState.WAITING_FOR_APPROVAL -> R.string.uia_sessions_state_waiting_approval
    SessionsChatState.WAITING_FOR_CHILD -> R.string.uia_sessions_state_waiting_child
    SessionsChatState.QUEUED -> R.string.uia_sessions_state_queued
    SessionsChatState.INTERRUPTED -> R.string.uia_sessions_state_interrupted
    SessionsChatState.FAILED -> R.string.uia_sessions_state_failed
    SessionsChatState.CLOSED -> R.string.uia_sessions_state_closed
    SessionsChatState.UNKNOWN -> R.string.uia_sessions_state_unknown
}

@StringRes
private fun SessionsOperation.sessionLabel(): Int = when (this) {
    SessionsOperation.INSTRUCT -> R.string.uia_sessions_instruction
    SessionsOperation.STOP -> R.string.uia_sessions_stop
}

@StringRes
private fun SessionsOperation.sessionReview(): Int = when (this) {
    SessionsOperation.INSTRUCT -> R.string.uia_sessions_review_instruct
    SessionsOperation.STOP -> R.string.uia_sessions_review_stop
}

@StringRes
private fun SessionsOperation.sessionConfirm(): Int = when (this) {
    SessionsOperation.INSTRUCT -> R.string.uia_sessions_confirm_instruct
    SessionsOperation.STOP -> R.string.uia_sessions_confirm_stop
}

@StringRes
private fun SessionsOperation.sessionEffect(): Int = when (this) {
    SessionsOperation.INSTRUCT -> R.string.uia_sessions_effect_instruct
    SessionsOperation.STOP -> R.string.uia_sessions_effect_stop
}

/** A requested stop is never shown as a confirmed one. */
@StringRes
private fun SessionsOutcome.sessionLabel(operation: SessionsOperation): Int = when (this) {
    SessionsOutcome.REQUESTED -> when (operation) {
        SessionsOperation.STOP -> R.string.uia_sessions_stop_requested
        SessionsOperation.INSTRUCT -> R.string.uia_sessions_open_request
    }
    SessionsOutcome.ACCEPTED -> R.string.uia_sessions_accepted
    SessionsOutcome.STOPPED -> R.string.uia_sessions_stopped
    SessionsOutcome.ALREADY_ENDED -> R.string.uia_sessions_already_ended
    SessionsOutcome.UNKNOWN -> R.string.uia_sessions_outcome_unknown
}
