package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.BookmarkAdd
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DatePicker
import androidx.compose.material3.DatePickerDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberDatePickerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.LocalPinnableContainer
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.time.Instant
import java.time.ZoneId
import java.time.ZoneOffset
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileDeviceMemoryException
import uniffi.harw_mobile_ffi.MobileDeviceMemorySpace
import uniffi.harw_mobile_ffi.MobileLocalMemoryProfile
import uniffi.harw_mobile_ffi.MobileMemoryLearning as Learning
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileRememberCommand as RememberCommand
import uniffi.harw_mobile_ffi.MobileRememberDraft
import uniffi.harw_mobile_ffi.MobileRememberOutcome as RememberOutcome
import uniffi.harw_mobile_ffi.MobileRememberPage
import uniffi.harw_mobile_ffi.MobileRememberReason as RememberReason
import uniffi.harw_mobile_ffi.MobileRememberReceipt
import uniffi.harw_mobile_ffi.MobileRememberReview
import uniffi.harw_mobile_ffi.MobileRememberRow
import uniffi.harw_mobile_ffi.MobileRememberTargetState as TargetState
import uniffi.harw_mobile_ffi.MobileRememberView
import uniffi.harw_mobile_ffi.MobileSensitivity as Sensitivity
import uniffi.harw_mobile_ffi.UiaStore

internal val personalUiaRememberSlot = PersonalUiaSlot(
    header = { RememberOffer(it) },
    content = { PersonalUiaRemember(it) },
    message = { props, row -> RememberFromMessage(props, row) },
)

/** The limits of the host and of the store on this phone. */
private const val RememberTextBytes = 3_072
/** Longer messages of a local chat are explained and never cut. */
private const val LocalMessageBytes = 16_384
private const val RememberDirective = "/remember"
private val RememberName = Regex("[a-z0-9][a-z0-9-]{0,59}")

/** Like the host: exactly at the start, then white space and a text. */
internal fun isRememberCommand(text: String): Boolean {
    if (!text.startsWith(RememberDirective)) return false
    val rest = text.substring(RememberDirective.length)
    return rest.firstOrNull()?.isWhitespace() == true && rest.isNotBlank()
}

/** The end of the picked local day. The calendar reports the day in UTC. */
internal fun rememberEndOfDay(selectedUtcMillis: Long, zone: ZoneId): String =
    Instant.ofEpochMilli(selectedUtcMillis).atZone(ZoneOffset.UTC).toLocalDate().plusDays(1)
        .atStartOfDay(zone).toInstant().toString()

private fun inFuture(end: String): Boolean =
    runCatching { Instant.parse(end).isAfter(Instant.now()) }.getOrDefault(false)

/** One explicit navigation request; its identity prevents replay after replacement. */
internal class RememberWaitingListRequest(val thread: String?)

/** What one visit knows about keeping memories. Unknown is not refused. */
internal class PersonalUiaRememberState {
    var offered by mutableStateOf<Boolean?>(null)
        private set

    /** The message a row asked for. The dialog is not part of the row, because a refresh replaces rows. */
    var wanted by mutableStateOf<String?>(null)

    /** One explicit request from Memory or its Cloud rescan receipt to review waiting entries. */
    var waitingListRequest by mutableStateOf<RememberWaitingListRequest?>(null)
        private set

    fun requestWaitingList(thread: String?) { waitingListRequest = RememberWaitingListRequest(thread) }
    // Drop a stale navigation request even when this visit later regains the grant.
    fun takeWaitingListRequest(request: RememberWaitingListRequest, thread: String?, permitted: Boolean): Boolean {
        if (waitingListRequest !== request) return false
        waitingListRequest = null
        return permitted && request.thread == thread
    }

    /** The newest sent message, if it was a `/remember`. In memory only. */
    private var command by mutableStateOf<String?>(null)

    /** Kept here, because every refresh replaces the rows. The map is only replaced, never emptied. */
    private var followed by mutableStateOf<MutableMap<String, RememberFollowed>>(HashMap())

    /** Takes only a message to the main conversation. Any other text ends the look at the list. */
    fun sent(text: String) {
        command = text.takeIf(::isRememberCommand)
        recheck()
    }

    fun follows(text: String): Boolean = command == text

    /** The look for one message. [message] must stay the same over a refresh. */
    fun followed(message: String): RememberFollowed = followed.getOrPut(message) { RememberFollowed() }

    /** What was found before can be out of date. */
    fun recheck() {
        followed = HashMap()
    }

    fun learn(reply: MobileRememberPage) {
        reply.offered?.let { offered = it }
        if (reply.status == Status.UNSUPPORTED) offered = false
    }

    fun clear() {
        waitingListRequest = null
        wanted = null
        command = null
        recheck()
    }
}

private val offerReads = longArrayOf(3_000L, 6_000L, 12_000L, 20_000L, 40_000L)
/** The host stores a `/remember` shortly after the reply. */
private val followReads = longArrayOf(1_500L, 4_000L, 8_000L)

/** Asks whether this device may save here. Bounded, beside the foreground reads. It draws nothing. */
@Composable
private fun RememberOffer(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val state = access.rememberState
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(access, entry.slot, entry.reference, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            for (wait in offerReads) {
                if (state.offered != null) break
                delay(wait)
                if (state.offered != null) break
                if (!latest.current()) continue
                try {
                    access.rememberFacts(entry, RememberCommand.Load, null)?.let { reply ->
                        reply.review?.close()
                        state.learn(reply)
                    }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    // It stays unknown.
                }
            }
        }
    }
}

/** What the list of the host says about one sent `/remember`. The reply of the assistant is never asked. */
internal sealed interface RememberFound {
    class Saved(val receipt: MobileRememberReceipt) : RememberFound
    class Waiting(val reason: RememberReason) : RememberFound

    /** [settled] means that a later read cannot find more. */
    class Missing(@StringRes val text: Int, val settled: Boolean) : RememberFound
}

/** The bounded look for one sent `/remember`. */
internal class RememberFollowed {
    var found by mutableStateOf<RememberFound?>(null)
    var done by mutableStateOf(false)

    /** Started reads, also those that a refresh ended. */
    var reads = 0
}

private fun rememberFound(view: MobileRememberView): RememberFound {
    val receipt = view.savedReceipt()
    val row = view.subject?.waiting?.let { view.rows.getOrNull(it.toInt()) }
    return when {
        receipt != null -> RememberFound.Saved(receipt)
        row != null -> RememberFound.Waiting(row.reason)
        !view.remembers -> RememberFound.Missing(R.string.uia_remember_excluded, settled = true)
        view.target?.learning == Learning.OFF -> RememberFound.Missing(R.string.uia_remember_learning_off, settled = true)
        view.target == null -> RememberFound.Missing(R.string.uia_remember_no_target, settled = false)
        else -> RememberFound.Missing(R.string.uia_remember_follow_nothing, settled = false)
    }
}

private fun MobileRememberView.savedReceipt(): MobileRememberReceipt? =
    subject?.saved?.let { saved.getOrNull(it.toInt()) }

/** Below a complete message of the main conversation, only after the host has reported the right. */
@Composable
private fun RememberFromMessage(props: PersonalUiaSlotProps, row: PersonalUiaHistoryRow) {
    val access = props.access
    val state = access.rememberState
    if (state.offered != true || access.thread != null) return
    val selector = row.noteSelector() ?: return
    val latest by rememberUpdatedState(props)
    fun ask() {
        if (latest.current() && latest.idle() && state.wanted == null) state.wanted = selector
    }
    TextButton(enabled = props.idle() && state.wanted == null, onClick = ::ask) {
        Text(stringResource(R.string.uia_remember_action))
    }
    if (row.role == MobilePersonalUiaMessageRole.USER && state.follows(row.text)) {
        // The selector is new after each refresh, the time of the message is not.
        RememberFollow(props, selector, state.followed(row.recordedAt ?: selector), onOpen = ::ask)
    }
}

@Composable
private fun RememberFollow(
    props: PersonalUiaSlotProps, selector: String, follow: RememberFollowed, onOpen: () -> Unit,
) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    LaunchedEffect(access, selector, follow, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (follow.done) return@repeatOnLifecycle
            while (follow.reads < followReads.size) {
                delay(followReads[follow.reads])
                follow.reads++
                if (!latest.current()) continue
                try {
                    val reply = access.rememberFacts(entry, RememberCommand.Follow(selector), null) ?: continue
                    reply.review?.close()
                    access.rememberState.learn(reply)
                    reply.view?.let { follow.found = rememberFound(it) }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    // What was found before stays true.
                }
                val last = follow.found
                if (last != null && (last !is RememberFound.Missing || last.settled)) break
            }
            follow.done = true
        }
    }
    val result = follow.found
    val done = follow.done
    when {
        result is RememberFound.Saved -> RememberReceiptText(result.receipt)
        result is RememberFound.Waiting -> {
            Text(stringResource(R.string.uia_remember_follow_waiting))
            Text(stringResource(result.reason.rememberLabel()))
        }
        result is RememberFound.Missing && (done || result.settled) -> Text(stringResource(result.text))
        done -> Text(stringResource(R.string.uia_remember_follow_failed))
        else -> Text(stringResource(R.string.uia_remember_follow_check))
    }
    if (done || (result != null && result !is RememberFound.Missing)) {
        TextButton(enabled = props.idle() && access.rememberState.wanted == null, onClick = onOpen) {
            Text(stringResource(R.string.uia_remember_show))
        }
    }
}

/** One list with the time before its read. It owns the review of its reply. */
private class RememberList(
    val view: MobileRememberView,
    val review: MobileRememberReview?,
    private val started: Long,
    private val validFor: ULong,
) {
    fun remaining() = remainingPersonalUiaGrant(started, validFor, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
}

/** An unknown outcome. Without a review its request can no longer be repeated. */
private class RememberUnknown(val review: MobileRememberReview?)

/** One draft that is being written. [key] names its waiting entry, null means the opened message. */
private class RememberForm(val key: String?, draft: MobileRememberDraft) {
    var fact by mutableStateOf(draft.fact)
    var text by mutableStateOf(draft.text)
        private set
    var sensitivity by mutableStateOf(draft.sensitivity)
    var validUntil by mutableStateOf(draft.validUntil)

    fun write(value: String) {
        text = value.replace("\r\n", "\n").replace('\r', '\n')
    }

    fun draft() = MobileRememberDraft(fact, text, sensitivity, validUntil)

    fun nameValid() = RememberName.matches(fact)
    fun textValid() = validOwnerText(text, RememberTextBytes, multiline = true)
    fun endValid() = validUntil?.let(::inFuture) != false
    fun valid() = nameValid() && textValid() && endValid()

    /** Null if the entry or the message is no longer open for a change. */
    fun place(view: MobileRememberView): RememberPlace? {
        if (key != null) {
            val index = view.rows.indexOfFirst { it.key == key }
            return if (index < 0) null else RememberPlace(index.toUInt())
        }
        val subject = view.subject ?: return null
        if (subject.saved != null || subject.draft == null) return null
        return RememberPlace(subject.waiting)
    }

    fun saved(view: MobileRememberView): Boolean =
        if (key != null) view.saved.any { it.key == key } else view.subject?.saved != null
}

/** Position of a waiting entry on the newest list. Null is the opened message. */
private class RememberPlace(val waiting: UInt?)

private class RememberQuestion(val undo: Boolean, val key: String, val fact: String)

private class RememberWindow(var message: String?) {
    var list by mutableStateOf<RememberList?>(null)
        private set
    var form by mutableStateOf<RememberForm?>(null)
    var unknown by mutableStateOf<RememberUnknown?>(null)
        private set

    /** Whether the last change was a save. Only a save is refused for what its text says. */
    var saving by mutableStateOf(false)
    var asked by mutableStateOf<RememberQuestion?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)

    fun show(next: RememberList?) {
        val last = list
        list = next
        if (last !== next) last?.review?.close()
        if (next != null) doubt(null)
    }

    fun doubt(next: RememberUnknown?) {
        val last = unknown
        unknown = next
        if (last !== next) last?.review?.close()
    }

    /** The caller owns the review from now on. */
    fun takeList(): RememberList? = list.also { list = null }

    fun clear() {
        running?.cancel()
        running = null
        show(null)
        doubt(null)
        form = null
        asked = null
    }
}

/** Learning is on and the conversation is not excluded, so a text can at least wait. */
private fun MobileRememberView.admits() = remembers && target?.learning != Learning.OFF

private fun MobileRememberView.ready() = admits() && target?.state == TargetState.READY

/** At most one window with at most one request. No saved state and no automatic
 * retry. A change is sent once, and only the owner can ask to repeat it. */
private class RememberSession(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val jobs: CoroutineScope,
    private val latest: () -> PersonalUiaSlotProps,
) {
    var active by mutableStateOf<RememberWindow?>(null)
        private set

    fun open(message: String?) {
        if (!latest().idle() || !latest().current() || active != null) return
        latest().onProtect()
        val window = RememberWindow(message)
        active = window
        load(window)
    }

    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }

    private fun ready(window: RememberWindow) =
        active === window && window.running == null && latest().current() && latest().idle()

    private fun perform(window: RememberWindow, work: suspend CoroutineScope.() -> Unit) {
        window.notice = null
        window.asked = null
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                work()
            } finally {
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    /** Reads the list again. Typed text stays, and a success ends an unknown outcome. */
    fun load(window: RememberWindow) {
        if (!ready(window)) return
        window.show(null)
        perform(window) {
            try {
                var started = SystemClock.elapsedRealtime()
                val message = window.message
                var reply = access.rememberFacts(
                    entry, if (message != null) RememberCommand.Open(message) else RememberCommand.Show, null,
                )
                val replaced = message != null && reply?.status == Status.REFRESH_REQUIRED
                if (replaced && active === window && latest().current()) {
                    // The page with this message was replaced. The list is still readable.
                    reply?.review?.close()
                    window.message = null
                    started = SystemClock.elapsedRealtime()
                    reply = access.rememberFacts(entry, RememberCommand.Show, null)
                }
                val view = take(window, reply, started, sent = false) ?: return@perform
                val form = window.form
                when {
                    form != null -> if (form.saved(view)) {
                        window.form = null
                        window.notice = R.string.uia_remember_already
                    }
                    replaced -> window.notice = R.string.uia_remember_message_gone
                    message != null -> start(window, view)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = R.string.uia_management_unavailable
            }
        }
    }

    private fun start(window: RememberWindow, view: MobileRememberView) {
        val subject = view.subject ?: return
        val draft = subject.draft
        when {
            subject.saved != null -> window.notice = R.string.uia_remember_already
            !view.admits() -> Unit
            draft == null -> window.notice = R.string.uia_remember_unusable
            else -> window.form = RememberForm(null, draft)
        }
    }

    fun more(window: RememberWindow) {
        if (!ready(window)) return
        val list = window.takeList() ?: return
        val review = list.review
        val started = SystemClock.elapsedRealtime()
        perform(window) {
            try {
                take(window, access.rememberFacts(entry, RememberCommand.More, review), started, sent = false)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = R.string.uia_management_unavailable
            } finally {
                review?.close()
            }
        }
    }

    /** Sends one decision about the shown list. */
    fun decide(window: RememberWindow, command: RememberCommand) {
        if (!ready(window) || window.unknown != null) return
        if (window.list?.let { it.review != null && (it.live() || window.form != null) } != true) return
        send(window, command, window.takeList()?.review ?: return)
    }

    /** Sends exactly the stored request again, only after a tap. */
    fun repeat(window: RememberWindow) {
        if (!ready(window)) return
        send(window, RememberCommand.Repeat, window.unknown?.review ?: return)
    }

    private fun send(window: RememberWindow, command: RememberCommand, review: MobileRememberReview) {
        window.writing = true
        if (command != RememberCommand.Repeat) window.saving = command is RememberCommand.Save
        val started = SystemClock.elapsedRealtime()
        perform(window) {
            try {
                val reply = access.rememberFacts(entry, command, review)
                val done = when (reply?.outcome) {
                    is RememberOutcome.Saved, is RememberOutcome.Waiting,
                    is RememberOutcome.Discarded, is RememberOutcome.Undone -> true
                    else -> false
                }
                take(window, reply, started, sent = true)
                if (done && active === window) window.form = null
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.doubt(RememberUnknown(null))
            } finally {
                review.close()
                access.rememberState.recheck()
            }
        }
    }

    /** Shows the answer. Null without a current list. */
    private fun take(
        window: RememberWindow, reply: MobileRememberPage?, started: Long, sent: Boolean,
    ): MobileRememberView? {
        if (reply != null) access.rememberState.learn(reply)
        if (active !== window || !latest().current()) {
            reply?.review?.close()
            return null
        }
        if (reply == null) {
            if (sent) window.doubt(RememberUnknown(null))
            else window.notice = R.string.uia_management_unavailable
            return null
        }
        val status = reply.status
        if (status == Status.REVOKED) {
            reply.review?.close()
            close()
            latest().onRetire(managementNotice(status, null))
            return null
        }
        // The visit stays, or the repeat would be lost.
        if (status == Status.UNCONFIRMED) {
            window.doubt(RememberUnknown(reply.review))
            return null
        }
        val outcome = reply.outcome
        val view = reply.view
        if (view != null) {
            window.show(RememberList(view, reply.review, started, reply.validForMillis))
        } else {
            reply.review?.close()
            if (outcome != null) window.doubt(null)
        }
        window.notice = when {
            outcome != null -> outcome.rememberLabel()
            status == Status.READY && view != null -> null
            status == Status.READY -> managementNotice(Status.UNSUPPORTED, null)
            status == Status.REFRESH_REQUIRED -> R.string.uia_remember_expired
            status == Status.UNAVAILABLE && sent -> R.string.uia_remember_not_sent
            else -> managementNotice(status, null)
        }
        return view
    }
}

/** Ends with the composition, another selection or a pause of the app. */
@Composable
private fun rememberRememberSession(props: PersonalUiaSlotProps): RememberSession {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val session = remember(access, entry.slot, entry.reference, access.thread) {
        RememberSession(access, entry, jobs) { latest }
    }
    DisposableEffect(session, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = session.active?.writing == true
                session.close()
                if (interrupted) latest.onRetire(R.string.uia_remember_interrupted)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            session.close()
        }
    }
    return session
}

@Composable
private fun PersonalUiaRemember(props: PersonalUiaSlotProps) {
    val state = props.access.rememberState
    val session = rememberRememberSession(props)
    val waitingListRequest = state.waitingListRequest
    LaunchedEffect(session, waitingListRequest, props.access.thread) {
        if (waitingListRequest != null) {
            val permitted = props.current() && props.idle() &&
                MobilePersonalUiaFunction.REMEMBER in props.access.offeredFunctions()
            if (state.takeWaitingListRequest(waitingListRequest, props.access.thread, permitted)) session.open(null)
        }
    }
    val wanted = state.wanted
    LaunchedEffect(session, wanted) {
        if (wanted != null) {
            state.wanted = null
            session.open(wanted)
        }
    }
    // Named conversations use the explicit Memory action. An open dialog stays until closed.
    if (session.active == null && (state.offered != true || props.access.thread != null)) return
    OutlinedButton(enabled = props.idle() && session.active == null, onClick = { session.open(null) }) {
        Text(stringResource(R.string.uia_remember_list))
    }
    session.active?.let { RememberDialog(props, session, it) }
}

@Composable
private fun RememberDialog(props: PersonalUiaSlotProps, session: RememberSession, window: RememberWindow) {
    if (!props.current()) return
    val shown = window.list
    val form = window.form
    LaunchedEffect(window, shown, form == null, window.running == null) {
        if (shown == null) return@LaunchedEffect
        while (window.running == null && window.list === shown) {
            val remaining = shown.remaining()
            if (remaining == 0L) {
                // The host checks an edited draft again, so its review lasts longer.
                if (window.form == null) {
                    window.show(null)
                    window.asked = null
                    window.notice = R.string.uia_remember_expired
                }
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val list = shown?.takeIf { it.live() || form != null }
    val view = list?.view
    val enabled = props.idle() && window.running == null
    val unknown = window.unknown
    val asked = window.asked
    val place = if (view != null && form != null) form.place(view) else null
    // Nothing else can be decided while an outcome is unknown.
    val editing = form != null && unknown == null && window.running == null
    AlertDialog(
        onDismissRequest = { if (!window.writing) session.close() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(if (form == null) R.string.uia_remember_list else R.string.uia_remember_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_remember_sending else R.string.uia_management_check,
                    ))
                    return@Column
                }
                if (unknown != null) {
                    Text(stringResource(R.string.uia_remember_unknown))
                    window.notice?.let { Text(stringResource(it)) }
                    Text(stringResource(R.string.uia_remember_unknown_hint))
                    if (window.saving) Text(stringResource(R.string.uia_remember_unknown_order))
                    OutlinedButton(enabled = enabled, onClick = { session.load(window) }) {
                        Text(stringResource(R.string.uia_remember_check_list))
                    }
                    if (unknown.review != null) {
                        TextButton(enabled = enabled, onClick = { session.repeat(window) }) {
                            Text(stringResource(R.string.uia_remember_repeat))
                        }
                    }
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                if (asked != null) {
                    Text(stringResource(
                        if (asked.undo) R.string.uia_remember_undo_question else R.string.uia_remember_discard_question,
                        asked.fact,
                    ))
                    return@Column
                }
                if (view != null) RememberTarget(view)
                if (form != null) {
                    RememberEditor(form, view, place, enabled)
                } else if (view != null) {
                    RememberEntries(
                        view, enabled && list?.review != null,
                        onEdit = {
                            window.notice = null
                            window.form = RememberForm(it.key, it.draft)
                        },
                        onSave = { index, row -> session.decide(window, RememberCommand.Save(index.toUInt(), row.draft)) },
                        onDiscard = { window.asked = RememberQuestion(undo = false, it.key, it.draft.fact) },
                        onUndo = { window.asked = RememberQuestion(undo = true, it.key, it.fact) },
                        onMore = { session.more(window) },
                    )
                }
                if (view == null) {
                    OutlinedButton(enabled = enabled, onClick = { session.load(window) }) {
                        Text(stringResource(R.string.uia_remember_check_list))
                    }
                }
            }
        },
        confirmButton = {
            if (unknown == null && window.running == null) when {
                asked != null -> TextButton(enabled = enabled && view != null, onClick = {
                    // The rows can have moved, so the position is looked up only now.
                    val index = if (view == null) -1
                        else if (asked.undo) view.saved.indexOfFirst { it.key == asked.key }
                        else view.rows.indexOfFirst { it.key == asked.key }
                    if (index < 0) window.asked = null
                    else session.decide(
                        window,
                        if (asked.undo) RememberCommand.Undo(index.toUInt()) else RememberCommand.Discard(index.toUInt()),
                    )
                }) { Text(stringResource(if (asked.undo) R.string.uia_remember_undo else R.string.uia_remember_discard)) }
                form != null -> {
                    val row = place?.waiting?.let { view?.rows?.getOrNull(it.toInt()) }
                    val order = row != null && row.reason == RememberReason.INSTRUCTION && row.draft.text == form.text
                    TextButton(
                        enabled = enabled && place != null && view?.ready() == true && form.valid() && !order,
                        onClick = { if (place != null) session.decide(window, RememberCommand.Save(place.waiting, form.draft())) },
                    ) { Text(stringResource(R.string.uia_remember_save)) }
                }
            }
        },
        dismissButton = {
            if (asked != null && window.running == null) TextButton(onClick = { window.asked = null }) {
                Text(stringResource(R.string.common_cancel))
            } else if (editing && form != null) {
                TextButton(
                    enabled = enabled && place != null && view?.admits() == true && form.valid(),
                    onClick = { if (place != null) session.decide(window, RememberCommand.Later(place.waiting, form.draft())) },
                ) { Text(stringResource(R.string.uia_remember_later)) }
                TextButton(enabled = enabled, onClick = {
                    window.form = null
                    window.notice = null
                }) { Text(stringResource(R.string.common_back)) }
            }
            TextButton(enabled = !window.writing, onClick = session::close) {
                Text(stringResource(R.string.review_close))
            }
        },
    )
}

/** Where a memory goes, or why it cannot go there now. */
@Composable
private fun RememberTarget(view: MobileRememberView) {
    if (!view.remembers) {
        Text(stringResource(R.string.uia_remember_excluded))
        return
    }
    val target = view.target
    if (target == null) {
        Text(stringResource(R.string.uia_remember_no_target))
        return
    }
    Text(stringResource(R.string.uia_remember_target, target.space))
    if (target.shared) Text(stringResource(R.string.uia_memory_grant_shared))
    if (target.learning == Learning.OFF) {
        Text(stringResource(R.string.uia_remember_learning_off))
        return
    }
    Text(
        stringResource(
            if (target.learning == Learning.MANUAL) R.string.uia_memory_settings_learning_manual
            else R.string.uia_memory_settings_learning_automatic,
        ),
        style = MaterialTheme.typography.bodySmall,
    )
    when (target.state) {
        TargetState.READY -> Text(stringResource(R.string.uia_remember_read_right))
        TargetState.OFFLINE -> Text(stringResource(R.string.uia_remember_target_offline))
        TargetState.NO_RIGHT -> Text(stringResource(R.string.uia_remember_target_no_right))
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun RememberEditor(form: RememberForm, view: MobileRememberView?, place: RememberPlace?, enabled: Boolean) {
    var picking by remember(form) { mutableStateOf(false) }
    val row = place?.waiting?.let { view?.rows?.getOrNull(it.toInt()) }
    if (view != null && place == null) Text(stringResource(R.string.uia_remember_entry_gone))
    if (row != null) Text(stringResource(row.reason.rememberLabel()))
    OutlinedTextField(
        value = form.fact, onValueChange = { form.fact = it }, enabled = enabled, singleLine = true,
        label = { Text(stringResource(R.string.uia_remember_name)) }, isError = !form.nameValid(),
        supportingText = { Text(stringResource(R.string.uia_remember_name_rule)) },
        modifier = Modifier.fillMaxWidth(),
    )
    OutlinedTextField(
        value = form.text, onValueChange = form::write, enabled = enabled, minLines = 3, maxLines = 10,
        label = { Text(stringResource(R.string.device_memory_text)) }, isError = !form.textValid(),
        supportingText = { RememberTextSize(form.text) },
        modifier = Modifier.fillMaxWidth(),
    )
    if (!form.textValid()) Text(stringResource(R.string.uia_remember_text_rule))
    Text(stringResource(R.string.uia_learning_control_sensitivity, stringResource(form.sensitivity.rememberLabel())))
    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        for (choice in Sensitivity.entries) FilterChip(
            selected = form.sensitivity == choice, enabled = enabled, onClick = { form.sensitivity = choice },
            label = { Text(stringResource(choice.rememberLabel())) },
        )
    }
    val end = form.validUntil
    Text(if (end == null) stringResource(R.string.uia_remember_no_end)
        else stringResource(R.string.uia_remember_end, personalUiaTimestamp(end)))
    if (!form.endValid()) Text(stringResource(R.string.uia_remember_end_past))
    OutlinedButton(enabled = enabled, onClick = { picking = true }) {
        Text(stringResource(R.string.uia_topics_pick_date))
    }
    if (end != null) TextButton(enabled = enabled, onClick = { form.validUntil = null }) {
        Text(stringResource(R.string.uia_topics_remove_date))
    }
    if (view?.ready() != true && view?.admits() == true) Text(stringResource(R.string.uia_remember_only_later))
    if (picking) RememberEndPicker(onPicked = {
        picking = false
        form.validUntil = it
    }, onClose = { picking = false })
}

@Composable
private fun RememberTextSize(text: String) =
    Text(stringResource(R.string.device_memory_size, text.encodeToByteArray().size, RememberTextBytes))

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun RememberEndPicker(onPicked: (String) -> Unit, onClose: () -> Unit) {
    val zone = ZoneId.systemDefault()
    val start = remember {
        Instant.now().atZone(zone).toLocalDate().plusDays(1).atStartOfDay(ZoneOffset.UTC).toInstant().toEpochMilli()
    }
    val date = rememberDatePickerState(initialSelectedDateMillis = start)
    val end = date.selectedDateMillis?.let { rememberEndOfDay(it, zone) }?.takeIf(::inFuture)
    DatePickerDialog(
        onDismissRequest = onClose,
        confirmButton = {
            TextButton(enabled = end != null, onClick = { end?.let(onPicked) }) {
                Text(stringResource(R.string.uia_topics_pick_date))
            }
        },
        dismissButton = { TextButton(onClick = onClose) { Text(stringResource(R.string.common_cancel)) } },
    ) {
        CompositionLocalProvider(LocalSaveableStateRegistry provides null) { DatePicker(state = date) }
    }
}

@Composable
private fun RememberEntries(
    view: MobileRememberView, enabled: Boolean, onEdit: (MobileRememberRow) -> Unit,
    onSave: (Int, MobileRememberRow) -> Unit, onDiscard: (MobileRememberRow) -> Unit,
    onUndo: (MobileRememberReceipt) -> Unit, onMore: () -> Unit,
) {
    val ready = view.ready()
    HorizontalDivider()
    Text(stringResource(R.string.uia_remember_waiting), style = MaterialTheme.typography.titleSmall)
    if (view.rows.isEmpty()) Text(stringResource(R.string.uia_remember_waiting_empty))
    view.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        Text(row.draft.fact, style = MaterialTheme.typography.titleSmall)
        Text(row.draft.text)
        Text(stringResource(row.reason.rememberLabel()))
        Text(
            stringResource(R.string.uia_learning_control_sensitivity, stringResource(row.draft.sensitivity.rememberLabel())),
            style = MaterialTheme.typography.bodySmall,
        )
        row.draft.validUntil?.let {
            Text(stringResource(R.string.uia_remember_end, personalUiaTimestamp(it)), style = MaterialTheme.typography.bodySmall)
        }
        Text(
            stringResource(
                R.string.uia_remember_waits_until, personalUiaTimestamp(row.created), personalUiaTimestamp(row.expiresAt),
            ),
            style = MaterialTheme.typography.bodySmall,
        )
        if (view.admits()) {
            TextButton(enabled = enabled, onClick = { onEdit(row) }) { Text(stringResource(R.string.uia_remember_edit)) }
            // A text that reads like an order can only be saved after an edit.
            if (ready && row.reason != RememberReason.INSTRUCTION && row.draft.validUntil?.let(::inFuture) != false) {
                TextButton(enabled = enabled, onClick = { onSave(index, row) }) {
                    Text(stringResource(R.string.uia_remember_save))
                }
            }
        }
        TextButton(enabled = enabled, onClick = { onDiscard(row) }) { Text(stringResource(R.string.uia_remember_discard)) }
    }
    if (view.more) OutlinedButton(enabled = enabled, onClick = onMore) { Text(stringResource(R.string.uia_remember_more)) }
    if (view.saved.isEmpty()) return
    HorizontalDivider()
    Text(stringResource(R.string.uia_remember_saved_list), style = MaterialTheme.typography.titleSmall)
    view.saved.forEach { receipt ->
        HorizontalDivider()
        RememberReceiptText(receipt)
        if (receipt.undo) TextButton(enabled = enabled, onClick = { onUndo(receipt) }) {
            Text(stringResource(R.string.uia_remember_undo))
        }
    }
}

@Composable
private fun RememberReceiptText(receipt: MobileRememberReceipt) {
    Text(stringResource(R.string.uia_remember_receipt, receipt.fact, receipt.space))
    Text(
        stringResource(
            if (receipt.automatic) R.string.uia_remember_receipt_automatic else R.string.uia_remember_receipt_confirmed,
            personalUiaTimestamp(receipt.at),
        ),
        style = MaterialTheme.typography.bodySmall,
    )
}

@StringRes
private fun RememberReason.rememberLabel(): Int = when (this) {
    RememberReason.REVIEW -> R.string.uia_remember_reason_review
    RememberReason.NO_TARGET -> R.string.uia_remember_reason_no_target
    RememberReason.OFFLINE -> R.string.uia_remember_reason_offline
    RememberReason.NO_RIGHT -> R.string.uia_remember_reason_no_right
    RememberReason.QUOTED -> R.string.uia_remember_reason_quoted
    RememberReason.INSTRUCTION -> R.string.uia_remember_reason_instruction
    RememberReason.SENSITIVE -> R.string.uia_remember_reason_sensitive
    RememberReason.LOOK_BACK -> R.string.uia_remember_reason_look_back
    RememberReason.NO_ROOM -> R.string.uia_remember_reason_no_room
}

@StringRes
private fun Sensitivity.rememberLabel(): Int = when (this) {
    Sensitivity.UNSPECIFIED -> R.string.uia_learning_control_sensitivity_unknown
    Sensitivity.NORMAL -> R.string.uia_learning_control_sensitivity_normal
    Sensitivity.SENSITIVE -> R.string.uia_learning_control_sensitivity_sensitive
}

@StringRes
private fun RememberOutcome.rememberLabel(): Int = when (this) {
    is RememberOutcome.Saved -> if (replay) R.string.uia_remember_already else R.string.uia_remember_saved
    is RememberOutcome.Waiting -> R.string.uia_remember_kept
    is RememberOutcome.Discarded -> R.string.uia_remember_discarded
    is RememberOutcome.Undone -> R.string.uia_remember_undone
    RememberOutcome.NameTaken -> R.string.uia_remember_name_taken
    RememberOutcome.Conflict -> R.string.uia_remember_conflict
    RememberOutcome.Invalid -> R.string.uia_remember_invalid
}

private enum class LocalRememberUse { Loading, Allowed, Excluded, Unreadable }

/** Whether this chat may use the memories on this phone. Anything unreadable refuses. */
private suspend fun localRememberUse(filesDir: String, sessionId: String): LocalRememberUse = try {
    when (withContext(Dispatchers.IO) { UiaStore(filesDir).use { it.memoryProfileForSession(sessionId) } }) {
        MobileLocalMemoryProfile.LOCAL_INDEPENDENT -> LocalRememberUse.Allowed
        MobileLocalMemoryProfile.NO_MEMORY -> LocalRememberUse.Excluded
    }
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (_: Exception) {
    LocalRememberUse.Unreadable
}

/** The same text of the same message is stored once. */
internal fun localRememberMutation(
    sessionId: String, messageId: String, space: MobileDeviceMemorySpace, text: String,
): String = UUID.nameUUIDFromBytes(
    listOf(sessionId, messageId, space.name, text).joinToString("\u0000").encodeToByteArray(),
).toString()

/**
 * For one complete message of a private chat on this phone. It saves to the memory of this
 * phone only and asks no server. That store has neither names nor sensitivity nor an end date.
 */
@Composable
internal fun LocalRememberAction(sessionId: String, messageId: String, text: String) {
    if (sessionId.isBlank() || messageId.isBlank() || text.isBlank()) return
    val protect = LocalDeviceMemoryProtection.current
    var open by remember(sessionId, messageId) { mutableStateOf(false) }
    IconButton(onClick = {
        protect()
        open = true
    }) {
        Icon(Icons.Outlined.BookmarkAdd, stringResource(R.string.uia_remember_action), Modifier.size(20.dp))
    }
    if (!open) return
    // The list of the chat must not drop the row under an open dialog.
    val container = LocalPinnableContainer.current
    DisposableEffect(container) {
        val pin = container?.pin()
        onDispose { pin?.release() }
    }
    LocalRememberDialog(sessionId, messageId, text) { open = false }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun LocalRememberDialog(sessionId: String, messageId: String, text: String, onClose: () -> Unit) {
    val filesDir = LocalContext.current.filesDir.path
    val jobs = rememberCoroutineScope()
    val version = LocalMemoryProfiles.version
    // The opened text stays, also if the row under the dialog changes.
    val original = remember { text.replace("\r\n", "\n").replace('\r', '\n') }
    val usable = remember { validOwnerText(original, LocalMessageBytes, multiline = true) }
    var use by remember { mutableStateOf(LocalRememberUse.Loading) }
    var draft by remember { mutableStateOf(original) }
    var space by remember { mutableStateOf(MobileDeviceMemorySpace.PERSONAL) }
    /** Set after a conflict. It names a new entry until text or space change. */
    var another by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    var saved by remember { mutableStateOf(false) }
    var problem by remember { mutableStateOf<Int?>(null) }
    LaunchedEffect(sessionId, version) { use = localRememberUse(filesDir, sessionId) }
    val valid = validOwnerText(draft, RememberTextBytes, multiline = true)

    fun save() {
        if (busy || saved || !valid || use != LocalRememberUse.Allowed) return
        busy = true
        problem = null
        val target = space
        val content = draft
        val mutation = another ?: localRememberMutation(sessionId, messageId, target, content)
        jobs.launch {
            try {
                // The choice for this chat can have changed since the dialog opened.
                use = localRememberUse(filesDir, sessionId)
                if (use != LocalRememberUse.Allowed) return@launch
                DeviceMemoryNative.use { it.save(target, null, 0uL, content, mutation) }
                saved = true
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: MobileDeviceMemoryException.Conflict) {
                another = UUID.randomUUID().toString()
                problem = R.string.uia_remember_local_conflict
            } catch (error: Exception) {
                problem = deviceMemoryProblem(error)
            } finally {
                busy = false
            }
        }
    }

    AlertDialog(
        onDismissRequest = { if (!busy) onClose() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_remember_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                when {
                    saved -> {
                        Text(stringResource(R.string.uia_remember_local_saved, stringResource(deviceMemorySpaceName(space))))
                        return@Column
                    }
                    use == LocalRememberUse.Loading -> {
                        Text(stringResource(R.string.device_memory_loading))
                        return@Column
                    }
                    use == LocalRememberUse.Excluded -> {
                        Text(stringResource(R.string.uia_remember_local_excluded))
                        return@Column
                    }
                    use == LocalRememberUse.Unreadable -> {
                        Text(stringResource(R.string.uia_remember_local_unreadable))
                        return@Column
                    }
                    !usable -> {
                        Text(stringResource(R.string.uia_remember_unusable))
                        return@Column
                    }
                }
                Text(stringResource(R.string.uia_remember_local_detail))
                FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (choice in MobileDeviceMemorySpace.entries) FilterChip(
                        selected = space == choice, enabled = !busy,
                        onClick = {
                            if (space != choice) another = null
                            space = choice
                        },
                        label = { Text(stringResource(deviceMemorySpaceName(choice))) },
                    )
                }
                Text(stringResource(deviceMemorySpaceDetail(space)), style = MaterialTheme.typography.bodySmall)
                OutlinedTextField(
                    value = draft,
                    onValueChange = {
                        val clean = it.replace("\r\n", "\n").replace('\r', '\n')
                        if (clean != draft) another = null
                        draft = clean
                    },
                    enabled = !busy, isError = !valid, minLines = 3, maxLines = 10,
                    label = { Text(stringResource(R.string.device_memory_text)) },
                    supportingText = { RememberTextSize(draft) },
                    modifier = Modifier.fillMaxWidth(),
                )
                if (!valid) Text(stringResource(R.string.uia_remember_text_rule))
                problem?.let { StatusMessage(stringResource(it), error = true) }
            }
        },
        confirmButton = {
            if (!saved && usable && use == LocalRememberUse.Allowed) TextButton(enabled = !busy && valid, onClick = ::save) {
                Text(stringResource(R.string.uia_remember_save))
            }
        },
        dismissButton = {
            TextButton(enabled = !busy, onClick = onClose) { Text(stringResource(R.string.review_close)) }
        },
    )
}
