package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.runtime.staticCompositionLocalOf
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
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
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkKind as WorkKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkList
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkRow
import uniffi.harw_mobile_ffi.MobileWatchChange as WatchChange
import uniffi.harw_mobile_ffi.MobileWatchDecisionKind as DecisionKind
import uniffi.harw_mobile_ffi.MobileWatchDecisionLimits as Limits
import uniffi.harw_mobile_ffi.MobileWatchDecisionMissing as MissingAnswer
import uniffi.harw_mobile_ffi.MobileWatchDecisionOutcome as DecisionOutcome
import uniffi.harw_mobile_ffi.MobileWatchDecisionRow as DecisionRow
import uniffi.harw_mobile_ffi.MobileWatchDecisions as Decisions
import uniffi.harw_mobile_ffi.MobileWatchDecisionsSwitch as DecisionsSwitch
import uniffi.harw_mobile_ffi.MobileWatchDecisionsWait as DecisionsWait
import uniffi.harw_mobile_ffi.MobileWatchEvent as WatchEvent
import uniffi.harw_mobile_ffi.MobileWatchField as WatchField
import uniffi.harw_mobile_ffi.MobileWatchFreshness as Freshness
import uniffi.harw_mobile_ffi.MobileWatchGapReason as GapReason
import uniffi.harw_mobile_ffi.MobileWatchPredicate as WatchPredicate
import uniffi.harw_mobile_ffi.MobileWatchRefusal as WatchRefusal
import uniffi.harw_mobile_ffi.MobileWatchRow as WatchRow
import uniffi.harw_mobile_ffi.MobileWatchSource as WatchSource
import uniffi.harw_mobile_ffi.MobileWatchStatus as WatchStatus
import uniffi.harw_mobile_ffi.MobileWatchesCommand as WatchesCommand
import uniffi.harw_mobile_ffi.MobileWatchesPage
import uniffi.harw_mobile_ffi.MobileWatchesResult as WatchesResult

private const val DaySeconds = 86_400
private const val ScopeBytes = 192
private val WatchDays = listOf(1, 7, 30, 90)
private val WatchIntervals = listOf(60u, 300u, 3_600u, 86_400u)
private val JobId = Regex("[A-Za-z0-9_-]{1,128}")
private val DailyLimits = listOf(1, 2, 4, 8, 12, 24)
/** Four decisions a day, quiet from 22:00 to 08:00. */
private val UsualLimits = Limits(4.toUByte(), 1_320.toUShort(), 480.toUShort())
/** How long a read list stays a choice. */
private const val WatchListFreshMs = 60_000L
/** Pauses before the same request is sent again while another server is asked. */
private val AskPauses = listOf(3_000L, 5_000L, 8_000L, 13_000L)

/** The connection whose lists the form offers. Without it there is no list and the id is typed. */
internal val LocalWatchListConnection = staticCompositionLocalOf<HarwConnection?> { null }

internal val personalUiaWatchesSlot = PersonalUiaSlot(management = { PersonalUiaWatches(it) })

internal enum class WatchKind(@StringRes val label: Int) {
    APPROVALS(R.string.uia_watches_source_approvals),
    WORK(R.string.uia_watches_source_work),
    SESSION(R.string.uia_watches_source_session),
    PROJECT(R.string.uia_watches_source_project),
    JOB(R.string.uia_watches_source_job),
    GOAL(R.string.uia_watches_source_goal),
    NODE(R.string.uia_watches_source_node);

    /** Needs an id, chosen from a list where [listed] and typed otherwise. */
    val typed get() = this != APPROVALS && this != WORK

    /** The app has a list of these. It is typed only if the host offers none. */
    val listed get() = this == SESSION || this == PROJECT || this == JOB

    /** The host watches only these on another server. Project and goal are not offered there. */
    val elsewhere get() = this == SESSION || this == JOB || this == NODE

    /** Only these sources have a state to compare. */
    val comparable get() = this != APPROVALS && this != NODE

    /** The host reads a title only from a session or project. */
    val fields: List<WatchField> get() =
        if (this == SESSION || this == PROJECT) WatchField.entries else listOf(WatchField.STATE)

    /** What the host accepts for this source. */
    val events: List<WatchEvent> get() = when (this) {
        APPROVALS -> listOf(WatchEvent.WAITING)
        NODE -> listOf(WatchEvent.UNREACHABLE, WatchEvent.AVAILABLE)
        else -> WatchEvent.entries.filter { it != WatchEvent.AVAILABLE }
    }
    val usual: Set<WatchEvent> get() = when (this) {
        APPROVALS, NODE -> events.toSet()
        else -> setOf(WatchEvent.WAITING, WatchEvent.COMPLETED, WatchEvent.FAILED)
    }

    fun accepts(id: String) = when (this) {
        APPROVALS, WORK -> false
        JOB -> JobId.matches(id)
        GOAL -> validNoteId(id)
        SESSION, PROJECT, NODE -> validScopeId(id)
    }
}

private fun validScopeId(id: String) = validOwnerText(id, ScopeBytes, multiline = false) && id == id.trim()

/** What the form can offer for the id of the chosen source. */
internal sealed class WatchListing {
    /** There is no list, so the id is typed. */
    object NoList : WatchListing()
    object Loading : WatchListing()
    object Failed : WatchListing()
    object Old : WatchListing()
    /** [node] names the server of a worker profile. */
    class Ready(val rows: List<WatchChoice>, val partial: Boolean, val node: String?) : WatchListing()
}

/** The source of a kind with an id. Null while the entry cannot be valid or its list does not have it. */
internal fun watchSource(kind: WatchKind, id: String, node: String, listing: WatchListing): WatchSource? {
    if (!kind.accepts(id)) return null
    if (kind == WatchKind.NODE) return WatchSource.Node(id)
    // A named other server needs no list, so its id is typed.
    val other = node.takeIf { kind.elsewhere && it.isNotEmpty() }
    val on = other ?: if (!kind.listed) null else when (listing) {
        WatchListing.NoList -> null
        is WatchListing.Ready -> {
            if (listing.rows.none { it.id == id }) return null
            listing.node
        }
        WatchListing.Loading, WatchListing.Failed, WatchListing.Old -> return null
    }
    if (on != null && !validScopeId(on)) return null
    return when (kind) {
        WatchKind.SESSION -> WatchSource.Session(on, id)
        WatchKind.PROJECT -> WatchSource.Project(on, id)
        WatchKind.JOB -> WatchSource.Job(on, id)
        WatchKind.GOAL -> WatchSource.Goal(on, id)
        WatchKind.APPROVALS, WatchKind.WORK, WatchKind.NODE -> null
    }
}

/** One answer with the time before its read. It owns the review of the next step. */
private class WatchesPage(val reply: MobileWatchesPage, private val started: Long, first: Boolean = false) {
    /** Null if the answer is about the decisions. */
    val result: WatchesResult? = reply.result
    val decisions: Decisions? = reply.decisions
    /** The decisions are read once, beside the first page of the list. */
    var reads = first && result is WatchesResult.Watches
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
    fun close() { reply.review?.close() }
}

/** Entries of the activity list to choose from. */
private class WorkChoices(val reply: MobilePersonalUiaWorkList, private val started: Long) {
    /** The host watches only jobs and cycles. */
    val rows = reply.rows.filter { it.kind == WorkKind.JOB || it.kind == WorkKind.CYCLE }
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
}

/** An unsaved choice. It outlives its page and is only checked on a fresh one. */
private class WatchDraft {
    var kind by mutableStateOf(WatchKind.APPROVALS)
        private set
    var id by mutableStateOf("")
    var node by mutableStateOf("")
        private set
    var work by mutableStateOf<MobilePersonalUiaWorkRow?>(null)
    var events by mutableStateOf(kind.usual)
    var polling by mutableStateOf(false)
    var fields by mutableStateOf(setOf(WatchField.STATE))
    var interval by mutableStateOf(300u)
    var days by mutableStateOf(7)
    var once by mutableStateOf(true)
    private val initial = entries()
    val changed get() = entries() != initial

    /** Another source also has other events and another kind of id. */
    fun choose(next: WatchKind) {
        if (kind == next) return
        kind = next
        id = ""
        node = ""
        work = null
        events = next.usual
        polling = false
        fields = setOf(WatchField.STATE)
    }

    /** An id of the list of this coordinator never goes to another server, nor the other way round. */
    fun onServer(value: String) {
        if (node.isEmpty() != value.isEmpty()) id = ""
        node = value
    }

    private fun entries() =
        listOf(kind, id, node, work?.work, events, polling, fields, interval, days, once)

    /** Null while an entry is missing or cannot be valid. */
    fun source(listing: WatchListing): WatchSource? = when (kind) {
        WatchKind.APPROVALS -> WatchSource.Approvals
        WatchKind.WORK -> work?.let { WatchSource.Work(it.work) }
        else -> watchSource(kind, id, node, listing)
    }

    fun predicate(): WatchPredicate? = if (polling && kind.comparable) {
        kind.fields.filter { it in fields }.takeIf { it.isNotEmpty() }?.let { WatchPredicate.Change(it, interval) }
    } else {
        kind.events.filter { it in events }.takeIf { it.isNotEmpty() }?.let { WatchPredicate.Events(it) }
    }

    fun command(listing: WatchListing): WatchesCommand? {
        val source = source(listing) ?: return null
        val predicate = predicate() ?: return null
        val events: UShort? = if (once) 1u.toUShort() else null
        return WatchesCommand.Create(source, predicate, (days * DaySeconds).toUInt(), events)
    }
}

/** Unsaved limits of the decisions. They outlive their page and are only checked on a fresh one. */
private class LimitsDraft(limits: Limits) {
    var perDay by mutableStateOf(limits.perDay.toInt())
    var from by mutableStateOf(quietMinuteLabel(limits.quietFromMinute.toInt()))
    var until by mutableStateOf(quietMinuteLabel(limits.quietUntilMinute.toInt()))
    /** The current value stays a choice, also an unusual one. */
    val choices = (DailyLimits + limits.perDay.toInt()).distinct().sorted()
    private val initial = entries()
    val changed get() = entries() != initial

    private fun entries() = listOf<Any>(perDay, from, until)

    /** Null while a time is not valid or both are the same. */
    fun command(): WatchesCommand? {
        val start = parseQuietMinute(from) ?: return null
        val end = parseQuietMinute(until) ?: return null
        if (start == end) return null
        return WatchesCommand.SwitchDecisionsOn(Limits(perDay.toUByte(), start.toUShort(), end.toUShort()))
    }
}

private class WatchesWindow {
    var page by mutableStateOf<WatchesPage?>(null)
    /** The decisions beside the list. They have an own review. */
    var decisions by mutableStateOf<WatchesPage?>(null)
    /** Reads the decisions while the list stays visible. */
    var reading by mutableStateOf<Job?>(null)
    /** Whether this window already showed the decisions. */
    var decided by mutableStateOf(false)
    /** They were shown before, but the last read of them failed. */
    var unread by mutableStateOf(false)
    var limits by mutableStateOf<LimitsDraft?>(null)
    var choices by mutableStateOf<WorkChoices?>(null)
    /** False after the coordinator refused its activity list. */
    var workOffered by mutableStateOf(true)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    /** The other server is being asked. The same request is sent again. */
    var asking by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    var draft by mutableStateOf<WatchDraft?>(null)
    /** What the owner wants to do although it drops the changed entries. */
    var leaving by mutableStateOf<(() -> Unit)?>(null)

    fun drop() {
        val shown = page
        val beside = decisions
        val reader = reading
        page = null
        decisions = null
        reading = null
        unread = false
        choices = null
        beside?.close()
        // A running read still uses the review of the page and closes it at its end.
        if (reader == null) shown?.close() else reader.cancel()
    }
}

private fun WatchesCommand.changes() = when (this) {
    is WatchesCommand.Create, is WatchesCommand.Remove, WatchesCommand.Confirm,
    WatchesCommand.Repeat, is WatchesCommand.SwitchDecisionsOn, WatchesCommand.SwitchDecisionsOff -> true
    WatchesCommand.Load, WatchesCommand.Next, WatchesCommand.Decisions -> false
}

/** Shows, creates and ends watches and switches the decisions after their
 * events. A watch only reads. No saved state or background refresh. The only
 * repeat is the same request while another server is being asked. */
@Composable
private fun PersonalUiaWatches(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<WatchesWindow?>(null) }
    // An older coordinator is noticed only on the first read.
    var refused by remember(access, entry.slot, entry.reference) { mutableStateOf(false) }
    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.draft = null
        window.limits = null
        window.drop()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = active?.writing == true
                close()
                if (interrupted) latest.onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    // Each step uses the review of `expected` once: of the page or of the
    // decisions beside it. A confirmation is sent once, and a lost answer
    // stays unconfirmed.
    fun step(window: WatchesWindow, command: WatchesCommand, expected: WatchesPage?) {
        val shown = window.page
        val beside = window.decisions
        val known = if (expected == null) shown == null else expected === shown || expected === beside
        if (active !== window || window.running != null || window.reading != null || !known ||
            !latest.current() || !latest.idle()) return
        val listing = command == WatchesCommand.Load
        val writing = command == WatchesCommand.Confirm
        if (command.changes() && !latest.canChange()) return
        if (!listing && (expected?.reply?.review == null || !expected.live())) return
        val review = expected?.reply?.review?.takeIf { !listing }
        window.page = null
        window.decisions = null
        window.unread = false
        window.choices = null
        window.notice = null
        window.writing = writing
        // Nothing can follow the other answer any more.
        val other = if (expected === beside) shown else beside
        other?.close()
        val unread = if (writing) R.string.uia_management_unconfirmed else R.string.uia_management_unavailable
        var sent = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: MobileWatchesPage? = null
            try {
                var reply = access.watches(entry, command, review)
                pending = reply
                ensureActive()
                if (active !== window || (!writing && !latest.current())) return@launch
                // Closing the view cancels the pause and ends the repeats.
                for (pause in AskPauses) {
                    val asked = reply ?: break
                    val held = asked.review
                    if (asked.status != Status.BUSY || held == null ||
                        remainingPersonalUiaGrant(sent, asked.validForMillis, SystemClock.elapsedRealtime()) <= pause
                    ) break
                    window.asking = true
                    // Nothing is on its way during the pause.
                    window.writing = false
                    delay(pause)
                    if (active !== window || !latest.current()) return@launch
                    // The owner is leaving, so nothing more is sent.
                    if (window.leaving != null) break
                    window.writing = writing
                    sent = SystemClock.elapsedRealtime()
                    val again = if (writing) WatchesCommand.Confirm else WatchesCommand.Repeat
                    val next = access.watches(entry, again, held)
                    pending?.review?.close()
                    pending = next
                    reply = next
                    ensureActive()
                    if (active !== window || (!writing && !latest.current())) return@launch
                }
                val answered = reply
                if (answered == null) {
                    window.notice = unread
                    return@launch
                }
                when (val status = answered.status) {
                    Status.READY -> {
                        // A stored answer is final, also after its page ended.
                        val page = WatchesPage(answered, sent, listing)
                            .takeIf { it.result != null || it.decisions != null }
                        when {
                            page == null -> window.notice = unread
                            !page.live() && !writing -> window.notice = R.string.uia_watches_expired
                            else -> {
                                window.page = page
                                pending = null
                                if (page.result is WatchesResult.Created) window.draft = null
                                if (page.decisions is Decisions.Applied) window.limits = null
                            }
                        }
                    }
                    Status.REVOKED -> if (writing) {
                        window.notice = unread
                    } else {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    // This answer came before any effect.
                    Status.REFRESH_REQUIRED -> if (listing) {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    } else {
                        window.notice = R.string.uia_watches_expired
                    }
                    Status.DENIED -> window.notice = R.string.uia_watches_denied
                    Status.UNSUPPORTED -> {
                        refused = true
                        window.draft = null
                        window.limits = null
                        window.notice = R.string.uia_watches_unsupported
                    }
                    Status.BUSY -> window.notice =
                        if (answered.review != null) R.string.uia_watches_asking_gave_up
                        else managementNotice(status, null)
                    Status.UNAVAILABLE -> window.notice = managementNotice(status, null)
                    Status.UNCONFIRMED, Status.APPLIED -> window.notice = unread
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = unread
            } finally {
                pending?.review?.close()
                expected?.close()
                // Whatever may already have taken effect is not offered again.
                if (window.notice == R.string.uia_management_unconfirmed) {
                    window.draft = null
                    window.limits = null
                }
                window.writing = false
                window.asking = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    // One read beside the list. It does not use up the review of the page, and
    // whatever goes wrong with it leaves the list as it is.
    fun readDecisions(window: WatchesWindow, page: WatchesPage) {
        if (!page.reads || active !== window || window.page !== page || window.running != null ||
            window.reading != null || !latest.current() || !latest.idle()) return
        page.reads = false
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: MobileWatchesPage? = null
            try {
                val reply = access.watches(entry, WatchesCommand.Decisions, page.reply.review)
                pending = reply
                ensureActive()
                if (active !== window || window.page !== page || !latest.current()) return@launch
                if (reply == null || reply.status != Status.READY) return@launch
                val answer = WatchesPage(reply, started)
                if (answer.decisions is Decisions.Status && answer.live()) {
                    window.decisions = answer
                    window.decided = true
                    pending = null
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                // Below, the decisions are only unread.
            } finally {
                pending?.review?.close()
                if (window.page === page) {
                    window.unread = window.decided && window.decisions == null
                    window.reading = null
                } else {
                    // The window dropped the page during the read.
                    page.close()
                }
            }
        }
        if (job.isActive) window.reading = job
    }

    // The activity list is an own read. It leaves the page of the watches as it is.
    fun choose(window: WatchesWindow, after: String?) {
        if (active !== window || window.running != null || window.reading != null ||
            !latest.current() || !latest.idle()) return
        window.choices = null
        window.notice = null
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                val reply = access.workList(entry, null, after, background = false)
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                when (val status = reply?.status ?: Status.UNAVAILABLE) {
                    Status.READY -> {
                        val choices = reply?.let { WorkChoices(it, started) }?.takeIf { it.remaining() > 0L }
                        window.choices = choices
                        if (choices == null) window.notice = R.string.uia_watches_expired
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    Status.UNSUPPORTED, Status.DENIED -> {
                        window.workOffered = false
                        window.draft?.takeIf { it.kind == WatchKind.WORK }?.choose(WatchKind.APPROVALS)
                        window.notice = R.string.uia_watches_work_unavailable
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

    if (refused && active == null) return
    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = WatchesWindow()
            active = window
            step(window, WatchesCommand.Load, null)
        }
    }) { Text(stringResource(R.string.uia_watches_title)) }
    val window = active ?: return
    if (!props.current()) return
    val page = window.page
    val beside = window.decisions
    val choices = window.choices
    val idle = props.idle()
    LaunchedEffect(window, page, idle) {
        if (page != null) readDecisions(window, page)
    }
    LaunchedEffect(window, beside) {
        while (beside != null && window.decisions === beside) {
            val remaining = beside.remaining()
            if (remaining == 0L) {
                window.drop()
                window.notice = R.string.uia_watches_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    LaunchedEffect(window, page) {
        // A result without a next step stays readable. Nothing depends on it.
        while (page != null && window.page === page &&
            (page.reply.review != null || page.result is WatchesResult.Watches)) {
            val remaining = page.remaining()
            if (remaining == 0L) {
                window.drop()
                window.notice = R.string.uia_watches_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    LaunchedEffect(window, choices) {
        while (choices != null && window.choices === choices) {
            val remaining = choices.remaining()
            if (remaining == 0L) {
                window.choices = null
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }

    val result = page?.result
    val draft = window.draft
    val limits = window.limits
    val status = beside?.decisions as? Decisions.Status
    val switching = page?.decisions as? Decisions.Review
    val reviewing = result is WatchesResult.Review || switching != null
    val enabled = idle && window.running == null && window.reading == null
    val canChange = enabled && props.canChange() && page?.reply?.review != null
    val canSwitch = enabled && props.canChange() && beside?.reply?.review != null
    fun send(command: WatchesCommand) = step(window, command, page)
    fun switch(command: WatchesCommand) = step(window, command, beside)
    fun leave(action: () -> Unit) {
        val changed = window.draft?.changed == true || window.limits?.changed == true
        if (changed) window.leaving = action else action()
    }
    fun dismiss() {
        if (window.writing) return
        if (window.leaving != null) window.leaving = null else leave(::close)
    }
    val leaving = window.leaving
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        AlertDialog(
            onDismissRequest = ::dismiss,
            properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
            title = {
                Text(stringResource(if (reviewing) R.string.uia_watches_review_title else R.string.uia_watches_title))
            },
            text = {
                // The dialog installs its own registry. No draft may reach it.
                CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                    Column(
                        Modifier.verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Text(props.name, style = MaterialTheme.typography.titleMedium)
                        Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                        if (leaving != null) {
                            Text(stringResource(R.string.uia_notes_discard_prompt))
                            return@Column
                        }
                        if (window.running != null) {
                            Text(stringResource(when {
                                window.asking -> R.string.uia_watches_asking
                                window.writing -> R.string.uia_notes_writing
                                else -> R.string.uia_management_check
                            }))
                            return@Column
                        }
                        window.notice?.let { Text(stringResource(it)) }
                        if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                        val fits = result is WatchesResult.Watches && result.writable
                        if (draft != null && (fits || page == null)) {
                            if (page == null) {
                                Text(stringResource(R.string.uia_watches_draft_waiting))
                                OutlinedButton(enabled = enabled, onClick = { send(WatchesCommand.Load) }) {
                                    Text(stringResource(R.string.uia_watches_reload))
                                }
                            }
                            WatchEditor(
                                draft, props.coordinator, choices, window.workOffered, enabled, canChange && fits,
                                onChoose = { choose(window, it) }, onPreview = ::send,
                            )
                            TextButton(onClick = { leave {
                                window.draft = null
                                window.choices = null
                            } }) { Text(stringResource(R.string.common_back)) }
                            return@Column
                        }
                        if (limits != null && (result is WatchesResult.Watches || page == null)) {
                            if (status?.writable != true && window.reading == null) {
                                Text(stringResource(R.string.uia_watches_draft_waiting))
                                OutlinedButton(enabled = enabled, onClick = { send(WatchesCommand.Load) }) {
                                    Text(stringResource(R.string.uia_watches_reload))
                                }
                            }
                            LimitsEditor(limits, canSwitch, ::switch)
                            TextButton(onClick = { leave { window.limits = null } }) {
                                Text(stringResource(R.string.common_back))
                            }
                            return@Column
                        }
                        when (result) {
                            is WatchesResult.Watches -> {
                                WatchList(result, enabled, canChange, ::send) { window.draft = WatchDraft() }
                                if (status != null) DecisionsBlock(
                                    status, canSwitch, onLimits = { window.limits = LimitsDraft(it) },
                                    onOff = { switch(WatchesCommand.SwitchDecisionsOff) },
                                ) else if (window.unread) Text(stringResource(R.string.uia_watches_decisions_unread))
                            }
                            is WatchesResult.Review -> ChangeView(result)
                            is WatchesResult.Created -> {
                                Text(stringResource(R.string.uia_watches_created))
                                WatchView(result.row)
                            }
                            WatchesResult.Removed -> Text(stringResource(R.string.uia_watches_removed))
                            WatchesResult.LimitReached -> Text(stringResource(R.string.uia_watches_limit))
                            WatchesResult.Conflict -> Text(stringResource(R.string.uia_watches_conflict))
                            WatchesResult.Protected -> Text(stringResource(
                                page?.reply?.refusal?.watchLabel() ?: R.string.uia_watches_protected,
                            ))
                            null -> Unit
                        }
                        when (val decisions = page?.decisions) {
                            is Decisions.Review -> SwitchReview(decisions)
                            is Decisions.Applied -> {
                                val on = decisions.switch
                                Text(stringResource(
                                    if (on == null) R.string.uia_watches_decisions_switched_off
                                    else R.string.uia_watches_decisions_switched_on,
                                ))
                                if (on != null) SwitchFacts(on)
                            }
                            Decisions.Conflict -> Text(stringResource(R.string.uia_watches_decisions_conflict))
                            Decisions.Protected -> Text(stringResource(R.string.uia_watches_decisions_protected))
                            // Only the read beside the list asks for it.
                            is Decisions.Status, null -> Unit
                        }
                        if (!reviewing && result !is WatchesResult.Watches && !refused) {
                            TextButton(enabled = enabled, onClick = { send(WatchesCommand.Load) }) {
                                Text(stringResource(R.string.uia_watches_to_list))
                            }
                        }
                    }
                }
            },
            confirmButton = {
                if (leaving != null) TextButton(onClick = {
                    window.leaving = null
                    window.draft = null
                    window.limits = null
                    leaving()
                }) { Text(stringResource(R.string.uia_notes_discard)) }
                else if (reviewing) TextButton(
                    enabled = canChange, onClick = { send(WatchesCommand.Confirm) },
                ) {
                    Text(stringResource(when {
                        switching == null -> R.string.uia_watches_confirm
                        switching.limits == null -> R.string.uia_watches_decisions_confirm_off
                        else -> R.string.uia_watches_decisions_confirm_on
                    }))
                }
            },
            dismissButton = {
                if (leaving != null) TextButton(onClick = { window.leaving = null }) {
                    Text(stringResource(R.string.common_back))
                } else if (reviewing) TextButton(enabled = enabled, onClick = { send(WatchesCommand.Load) }) {
                    Text(stringResource(R.string.common_back))
                } else TextButton(enabled = !window.writing, onClick = ::dismiss) {
                    Text(stringResource(R.string.review_close))
                }
            },
        )
    }
}

@Composable
private fun WatchList(
    page: WatchesResult.Watches, enabled: Boolean, canChange: Boolean,
    onCommand: (WatchesCommand) -> Unit, onNew: () -> Unit,
) {
    Text(stringResource(R.string.uia_watches_explained))
    if (!page.writable) Text(stringResource(R.string.uia_watches_read_only))
    // An unknown total is left out. It is not zero.
    page.total?.let { Text(stringResource(R.string.uia_watches_total, it.toString())) }
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_watches_empty))
    page.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        WatchView(row)
        if (page.writable) TextButton(enabled = canChange, onClick = {
            onCommand(WatchesCommand.Remove(index.toUInt()))
        }) { Text(stringResource(R.string.uia_watches_remove)) }
    }
    if (page.more) OutlinedButton(enabled = enabled, onClick = { onCommand(WatchesCommand.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
    if (page.writable) OutlinedButton(enabled = canChange, onClick = onNew) {
        Text(stringResource(R.string.uia_watches_new))
    }
}

/** The switch and the last decisions. Without an offer of the host it is not there at all. */
@Composable
private fun DecisionsBlock(
    status: Decisions.Status, canSwitch: Boolean, onLimits: (Limits) -> Unit, onOff: () -> Unit,
) {
    val on = status.switch
    HorizontalDivider()
    Text(stringResource(R.string.uia_watches_decisions_title), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_watches_decisions_effect))
    if (on == null) Text(stringResource(R.string.uia_watches_decisions_off)) else {
        Text(stringResource(R.string.uia_watches_decisions_on))
        SwitchFacts(on)
    }
    if (status.writable) {
        OutlinedButton(enabled = canSwitch, onClick = { onLimits(on?.limits ?: UsualLimits) }) {
            Text(stringResource(
                if (on == null) R.string.uia_watches_decisions_switch_on else R.string.uia_watches_decisions_change,
            ))
        }
        if (on != null) OutlinedButton(enabled = canSwitch, onClick = onOff) {
            Text(stringResource(R.string.uia_watches_decisions_switch_off))
        }
    }
    Text(stringResource(R.string.uia_watches_decisions_recent), style = MaterialTheme.typography.titleSmall)
    if (status.recent.isEmpty()) Text(stringResource(R.string.uia_watches_decisions_none))
    status.recent.forEach { DecisionView(it) }
}

/** An unknown use is said in words. It is not zero. */
@Composable
private fun SwitchFacts(on: DecisionsSwitch) {
    val limit = on.limits.perDay.toString()
    Text(on.usedToday?.let { stringResource(R.string.uia_watches_decisions_used, it.toString(), limit) }
        ?: stringResource(R.string.uia_watches_decisions_used_unknown, limit))
    Text(quietWords(on.limits))
    Text(stringResource(R.string.uia_watches_decisions_zone, on.timeZone))
    on.waitsFor?.let {
        Text(stringResource(R.string.uia_watches_decisions_waits, stringResource(it.watchLabel())))
    }
}

@Composable
private fun quietWords(limits: Limits): String = stringResource(
    R.string.uia_watches_decisions_quiet,
    quietMinuteLabel(limits.quietFromMinute.toInt()), quietMinuteLabel(limits.quietUntilMinute.toInt()),
)

/** The reason is text of a model and only ever shown as text. */
@Composable
private fun DecisionView(row: DecisionRow) {
    val kind = row.kind
    val missing = row.missing
    val reason = row.reason
    Text(personalUiaTimestamp(row.at), style = MaterialTheme.typography.labelMedium)
    // Without a kind the outcome of the request is still open.
    if (kind != null) {
        Text(stringResource(kind.watchLabel()))
        Text(when {
            missing != null -> stringResource(missing.watchLabel())
            reason != null -> stringResource(R.string.uia_watches_decisions_reason, reason)
            else -> stringResource(R.string.uia_watches_decisions_hidden)
        })
    }
    Text(stringResource(R.string.uia_watches_decisions_outcome, stringResource(row.outcome.watchLabel())))
}

@Composable
private fun LimitsEditor(draft: LimitsDraft, canPreview: Boolean, onPreview: (WatchesCommand) -> Unit) {
    Text(stringResource(R.string.uia_watches_decisions_title), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_watches_decisions_draft))
    Text(stringResource(R.string.uia_watches_decisions_per_day_label), style = MaterialTheme.typography.titleSmall)
    Choices(draft.choices, draft.perDay, true, words = { it.toString() }) { draft.perDay = it }
    ClockField(R.string.uia_watches_decisions_from, draft.from) { draft.from = it }
    ClockField(R.string.uia_watches_decisions_until, draft.until) { draft.until = it }
    Text(stringResource(R.string.uia_watches_decisions_effect))
    val command = draft.command()
    if (command == null) Text(stringResource(R.string.uia_watches_decisions_rule))
    OutlinedButton(enabled = canPreview && command != null, onClick = { draft.command()?.let(onPreview) }) {
        Text(stringResource(R.string.uia_watches_decisions_check))
    }
}

@Composable
private fun ClockField(@StringRes label: Int, value: String, onValue: (String) -> Unit) {
    OutlinedTextField(
        value = value, onValueChange = onValue, singleLine = true, label = { Text(stringResource(label)) },
        isError = parseQuietMinute(value) == null, modifier = Modifier.fillMaxWidth(),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
}

/** Everything the owner confirms, from the answer of the core and not from the form. */
@Composable
private fun SwitchReview(review: Decisions.Review) {
    val limits = review.limits
    if (limits == null) {
        Text(stringResource(R.string.uia_watches_decisions_turns_off))
        return
    }
    Text(stringResource(R.string.uia_watches_decisions_turns_on), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_watches_decisions_per_day, limits.perDay.toString()))
    Text(quietWords(limits))
    // The core shows no such review without its time zone and model.
    review.timeZone?.let { Text(stringResource(R.string.uia_watches_decisions_zone, it)) }
    val model = stringResource(
        R.string.uia_watches_decisions_model, review.provider.orEmpty(), review.model.orEmpty(),
    )
    Text(review.effort?.let { "$model · $it" } ?: model)
    Text(stringResource(R.string.uia_watches_decisions_data))
    Text(stringResource(R.string.uia_watches_decisions_lasting))
    Text(stringResource(R.string.uia_watches_decisions_effect))
}

@Composable
private fun WatchView(row: WatchRow) {
    Text(row.label ?: sourceWords(row.source), style = MaterialTheme.typography.titleSmall)
    if (row.label != null) Text(sourceWords(row.source))
    Text(predicateWords(row.predicate))
    if (row.status == WatchStatus.ACCESS_LOST) Text(stringResource(R.string.uia_watches_access_lost))
    else Text(stringResource(R.string.uia_watches_status, stringResource(row.status.watchLabel())))
    Text(stringResource(R.string.uia_watches_freshness, stringResource(row.freshness.watchLabel())))
    Text(row.lastVerifiedAt?.let { stringResource(R.string.uia_watches_last_check, personalUiaTimestamp(it)) }
        ?: stringResource(R.string.uia_watches_never_checked))
    row.gap?.let {
        Text(
            stringResource(R.string.uia_watches_gap, stringResource(it.reason.watchLabel()), personalUiaTimestamp(it.since)),
            color = MaterialTheme.colorScheme.error,
        )
    }
    Text(stringResource(R.string.uia_watches_events, row.events.toString()))
    row.lastEventAt?.let { Text(stringResource(R.string.uia_watches_last_event, personalUiaTimestamp(it))) }
    EndView(row.expiresAt, row.maxEvents)
}

@Composable
private fun EndView(expiresAt: String?, maxEvents: UShort?) {
    if (expiresAt == null && maxEvents == null) Text(stringResource(R.string.uia_watches_endless))
    expiresAt?.let { Text(stringResource(R.string.uia_watches_ends, personalUiaTimestamp(it))) }
    maxEvents?.let {
        Text(if (it.toInt() == 1) stringResource(R.string.uia_watches_once)
            else stringResource(R.string.uia_watches_max_events, it.toString()))
    }
}

/** The whole change in words, from the answer of the core and not from the draft. */
@Composable
private fun ChangeView(review: WatchesResult.Review) {
    when (val change = review.change) {
        is WatchChange.Create -> {
            Text(stringResource(R.string.uia_watches_change_create), style = MaterialTheme.typography.titleSmall)
            review.label?.let { Text(it) }
            Text(sourceWords(change.source))
            Text(predicateWords(change.predicate))
            EndView(change.expiresAt, change.maxEvents)
        }
        is WatchChange.Remove -> {
            Text(stringResource(R.string.uia_watches_change_remove), style = MaterialTheme.typography.titleSmall)
            // The title may have changed or the access may be lost since the list.
            WatchView(change.row.copy(label = review.label))
        }
    }
    Text(stringResource(R.string.uia_watches_explained))
}

/** The source in words. The handle of an activity entry is never shown. */
@Composable
private fun sourceWords(source: WatchSource): String = when (source) {
    WatchSource.Approvals -> stringResource(R.string.uia_watches_source_approvals)
    is WatchSource.Work -> stringResource(R.string.uia_watches_source_work)
    is WatchSource.Session -> namedSource(WatchKind.SESSION, source.session, source.node)
    is WatchSource.Project -> namedSource(WatchKind.PROJECT, source.project, source.node)
    is WatchSource.Job -> namedSource(WatchKind.JOB, source.job, source.node)
    is WatchSource.Goal -> namedSource(WatchKind.GOAL, source.goal, source.node)
    is WatchSource.Node -> namedSource(WatchKind.NODE, source.node, null)
}

@Composable
private fun namedSource(kind: WatchKind, id: String, node: String?): String {
    val name = stringResource(R.string.uia_watches_source_named, stringResource(kind.label), id)
    return if (node == null) name else stringResource(R.string.uia_watches_source_on_node, name, node)
}

@Composable
private fun predicateWords(predicate: WatchPredicate): String = when (predicate) {
    is WatchPredicate.Events ->
        stringResource(R.string.uia_watches_reports, joined(predicate.on.map { it.watchLabel() }))
    is WatchPredicate.Change -> stringResource(
        R.string.uia_watches_reports_change, joined(predicate.fields.map { it.watchLabel() }),
        intervalWords(predicate.pollSeconds),
    )
}

@Composable
private fun joined(labels: List<Int>): String {
    val words = labels.map { stringResource(it) }
    return words.joinToString(", ")
}

@Composable
private fun intervalWords(seconds: UInt): String = when (seconds) {
    60u -> stringResource(R.string.uia_watches_every_minute)
    300u -> stringResource(R.string.uia_watches_every_five_minutes)
    3_600u -> stringResource(R.string.uia_watches_every_hour)
    86_400u -> stringResource(R.string.uia_watches_every_day)
    else -> stringResource(R.string.uia_watches_every_seconds, seconds.toString())
}

@Composable
private fun <T> Choices(values: List<T>, selected: T, enabled: Boolean, words: @Composable (T) -> String, onChoice: (T) -> Unit) {
    values.forEach { value ->
        Row(
            Modifier.fillMaxWidth().selectable(
                selected = value == selected, enabled = enabled, role = Role.RadioButton, onClick = { onChoice(value) },
            ),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            RadioButton(selected = value == selected, enabled = enabled, onClick = null)
            Text(words(value))
        }
    }
}

@Composable
private fun Check(text: String, checked: Boolean, enabled: Boolean, onChecked: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().toggleable(
            value = checked, enabled = enabled, role = Role.Checkbox, onValueChange = onChecked,
        ),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = checked, enabled = enabled, onCheckedChange = null)
        Text(text)
    }
}

@Composable
private fun IdField(@StringRes label: Int, value: String, valid: Boolean, onValue: (String) -> Unit) {
    OutlinedTextField(
        value = value, onValueChange = onValue, singleLine = true, label = { Text(stringResource(label)) },
        isError = !valid && value.isNotEmpty(), modifier = Modifier.fillMaxWidth(),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!valid && value.isNotEmpty()) Text(stringResource(R.string.uia_watches_id_rule))
}

@Composable
private fun WatchEditor(
    draft: WatchDraft, coordinator: String, choices: WorkChoices?, workOffered: Boolean, enabled: Boolean,
    canPreview: Boolean, onChoose: (String?) -> Unit, onPreview: (WatchesCommand) -> Unit,
) {
    val kind = draft.kind
    Text(stringResource(R.string.uia_watches_pick_source), style = MaterialTheme.typography.titleSmall)
    Choices(
        WatchKind.entries.filter { it != WatchKind.WORK || workOffered }, kind, true,
        words = { stringResource(it.label) }, onChoice = draft::choose,
    )
    if (kind == WatchKind.WORK) WorkPicker(draft, choices, enabled, onChoose)
    val (listing, reload) = watchListing(kind, coordinator)
    if (kind.typed) {
        // For a node the id itself names the server.
        val elsewhere = kind.elsewhere && kind != WatchKind.NODE
        if (elsewhere) {
            IdField(R.string.uia_watches_field_node, draft.node, validScopeId(draft.node), draft::onServer)
        }
        val other = elsewhere && draft.node.isNotEmpty()
        if (other || listing == WatchListing.NoList) {
            if (other) Text(stringResource(R.string.uia_watches_other_hint))
            else if (kind.listed) Text(stringResource(R.string.uia_watches_list_none))
            IdField(R.string.uia_watches_field_id, draft.id, kind.accepts(draft.id)) { draft.id = it }
        } else {
            ListedPicker(draft, listing, reload)
        }
    }
    HorizontalDivider()
    Text(stringResource(R.string.uia_watches_pick_events), style = MaterialTheme.typography.titleSmall)
    if (kind.comparable) Choices(
        listOf(false, true), draft.polling, true,
        words = { stringResource(if (it) R.string.uia_watches_mode_change else R.string.uia_watches_mode_events) },
        onChoice = { draft.polling = it },
    )
    if (kind.comparable && draft.polling) {
        kind.fields.forEach { field ->
            Check(stringResource(field.watchLabel()), field in draft.fields, true) {
                draft.fields = if (it) draft.fields + field else draft.fields - field
            }
        }
        Text(stringResource(R.string.uia_watches_pick_interval), style = MaterialTheme.typography.titleSmall)
        Choices(WatchIntervals, draft.interval, true, words = { intervalWords(it) }) { draft.interval = it }
    } else {
        // The approvals have only this one event.
        val open = kind.events.size > 1
        kind.events.forEach { event ->
            Check(stringResource(event.watchLabel()), event in draft.events, open) {
                draft.events = if (it) draft.events + event else draft.events - event
            }
        }
    }
    HorizontalDivider()
    Text(stringResource(R.string.uia_watches_pick_end), style = MaterialTheme.typography.titleSmall)
    Choices(WatchDays, draft.days, true, words = {
        if (it == 1) stringResource(R.string.uia_watches_one_day)
        else stringResource(R.string.uia_watches_days, it.toString())
    }) { draft.days = it }
    Check(stringResource(R.string.uia_watches_once), draft.once, true) { draft.once = it }
    Text(stringResource(R.string.uia_watches_explained))
    val command = draft.command(listing)
    if (command == null) Text(stringResource(R.string.uia_watches_incomplete))
    OutlinedButton(enabled = canPreview && command != null, onClick = { draft.command(listing)?.let(onPreview) }) {
        Text(stringResource(R.string.uia_watches_preview))
    }
}

/** Reads the list of [kind] for the live visit of this coordinator. The second value reads it again. */
@Composable
private fun watchListing(kind: WatchKind, coordinator: String): Pair<WatchListing, () -> Unit> {
    val connection = LocalWatchListConnection.current
    if (!kind.listed || connection == null) return WatchListing.NoList to {}
    val state by connection.state.collectAsState()
    var round by remember { mutableStateOf(0) }
    val reload: () -> Unit = { round++ }
    val visit = state.overviewVisit()
    // A list of another server is never a choice.
    if (visit == null || personalUiaSource(state)?.profile?.serverNodeId != coordinator) {
        return WatchListing.Failed to reload
    }
    // Without a node the coordinator is meant. A worker is named, so the host refuses it instead of guessing.
    val node = coordinator.takeIf { state.workerProfile }
    var listing by remember(connection, visit, kind, round) { mutableStateOf<WatchListing>(WatchListing.Loading) }
    LaunchedEffect(connection, visit, kind, round) {
        val read = when (kind) {
            WatchKind.PROJECT -> connection.readWatchProjects(visit)
            WatchKind.JOB -> connection.readWatchSnapshot(visit, ::watchJobs)
            else -> connection.readWatchSnapshot(visit, ::watchChats)
        }
        listing = when (read) {
            WatchChoiceRead.NoList -> WatchListing.NoList
            WatchChoiceRead.Failed -> WatchListing.Failed
            is WatchChoiceRead.Listed -> WatchListing.Ready(read.rows, read.partial, node)
        }
        if (listing is WatchListing.Ready) {
            delay(WatchListFreshMs)
            listing = WatchListing.Old
        }
    }
    return listing to reload
}

/** The entries in words. Their ids are never shown. */
@Composable
private fun ListedPicker(draft: WatchDraft, listing: WatchListing, onReload: () -> Unit) {
    val kind = draft.kind
    Text(
        stringResource(when (kind) {
            WatchKind.PROJECT -> R.string.uia_watches_pick_project
            WatchKind.JOB -> R.string.uia_watches_pick_job
            else -> R.string.uia_watches_pick_chat
        }),
        style = MaterialTheme.typography.titleSmall,
    )
    when (listing) {
        WatchListing.NoList -> Unit
        WatchListing.Loading -> Text(stringResource(R.string.uia_watches_list_loading))
        WatchListing.Failed, WatchListing.Old -> {
            Text(stringResource(
                if (listing == WatchListing.Old) R.string.uia_watches_list_old else R.string.uia_watches_list_failed,
            ))
            OutlinedButton(onClick = onReload) { Text(stringResource(R.string.uia_watches_reload)) }
        }
        is WatchListing.Ready -> {
            if (listing.rows.isEmpty()) Text(stringResource(R.string.uia_watches_list_empty))
            listing.rows.forEach { row ->
                val open = kind.accepts(row.id)
                Row(
                    Modifier.fillMaxWidth().selectable(
                        selected = draft.id == row.id, enabled = open, role = Role.RadioButton,
                        onClick = { draft.id = row.id },
                    ),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    RadioButton(selected = draft.id == row.id, enabled = open, onClick = null)
                    Column { ChoiceWords(kind, row) }
                }
            }
            if (listing.partial) Text(stringResource(R.string.uia_watches_list_partial))
        }
    }
}

@Composable
private fun ChoiceWords(kind: WatchKind, row: WatchChoice) {
    val untitled = stringResource(R.string.uia_monitor_untitled)
    if (kind == WatchKind.JOB) {
        val state = row.jobState?.let(::jobStateLabel) ?: R.string.uia_monitor_job_state_unknown
        Text(stringResource(R.string.uia_monitor_job, row.jobKind.orEmpty(), stringResource(state)))
        row.title?.let { Text(it) }
    } else {
        Text(row.title ?: untitled)
        row.hint?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        row.state?.let { Text(stringResource(homeStateLabel(it))) }
    }
}

/** Only kind, title and state of an entry are shown, never its handle. */
@Composable
private fun WorkPicker(draft: WatchDraft, choices: WorkChoices?, enabled: Boolean, onChoose: (String?) -> Unit) {
    draft.work?.let {
        Text(stringResource(R.string.uia_watches_work_chosen, it.title ?: stringResource(R.string.uia_work_list_untitled)))
    }
    OutlinedButton(enabled = enabled, onClick = { onChoose(null) }) {
        Text(stringResource(R.string.uia_watches_work_choose))
    }
    if (choices == null) return
    if (choices.rows.isEmpty()) Text(stringResource(R.string.uia_watches_work_empty))
    choices.rows.forEach { row ->
        Row(
            Modifier.fillMaxWidth().selectable(
                selected = draft.work?.work == row.work, enabled = true, role = Role.RadioButton,
                onClick = { draft.work = row },
            ),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            RadioButton(selected = draft.work?.work == row.work, onClick = null)
            Column {
                Text(stringResource(row.kind.workListLabel()), style = MaterialTheme.typography.labelMedium)
                Text(row.title ?: stringResource(R.string.uia_work_list_untitled))
                Text(stringResource(row.state.workListLabel()))
            }
        }
    }
    choices.reply.next?.let { next ->
        OutlinedButton(enabled = enabled, onClick = { onChoose(next) }) {
            Text(stringResource(R.string.uia_notes_next_page))
        }
    }
}

private fun WatchEvent.watchLabel() = when (this) {
    WatchEvent.WAITING -> R.string.uia_watches_event_waiting
    WatchEvent.COMPLETED -> R.string.uia_watches_event_completed
    WatchEvent.FAILED -> R.string.uia_watches_event_failed
    WatchEvent.BLOCKED -> R.string.uia_watches_event_blocked
    WatchEvent.STALE -> R.string.uia_watches_event_stale
    WatchEvent.UNREACHABLE -> R.string.uia_watches_event_unreachable
    WatchEvent.AVAILABLE -> R.string.uia_watches_event_available
}

private fun WatchField.watchLabel() = when (this) {
    WatchField.STATE -> R.string.uia_watches_field_state
    WatchField.TITLE -> R.string.uia_watches_field_title
}

private fun WatchStatus.watchLabel() = when (this) {
    WatchStatus.ACTIVE -> R.string.uia_watches_status_active
    WatchStatus.EXPIRED -> R.string.uia_watches_status_expired
    WatchStatus.FINISHED -> R.string.uia_watches_status_finished
    WatchStatus.ACCESS_LOST -> R.string.uia_watches_access_lost
}

private fun WatchRefusal.watchLabel() = when (this) {
    WatchRefusal.NOT_CONNECTED -> R.string.uia_watches_refused_not_connected
    WatchRefusal.NOT_REACHABLE -> R.string.uia_watches_refused_not_reachable
    WatchRefusal.NO_RIGHT -> R.string.uia_watches_refused_no_right
    WatchRefusal.NOT_OFFERED -> R.string.uia_watches_refused_not_offered
    WatchRefusal.UNKNOWN -> R.string.uia_watches_refused_unknown
}

private fun Freshness.watchLabel() = when (this) {
    Freshness.UNVERIFIED -> R.string.uia_watches_fresh_unverified
    Freshness.FRESH -> R.string.uia_watches_fresh_current
    Freshness.STALE -> R.string.uia_watches_fresh_stale
    Freshness.UNREACHABLE -> R.string.uia_watches_fresh_unreachable
}

private fun GapReason.watchLabel() = when (this) {
    GapReason.CURSOR_LOST -> R.string.uia_watches_gap_lost
    GapReason.CURSOR_RESET -> R.string.uia_watches_gap_reset
    GapReason.SOURCE_UNAVAILABLE -> R.string.uia_watches_gap_unavailable
}

private fun DecisionsWait.watchLabel() = when (this) {
    DecisionsWait.ANOTHER_DEVICE -> R.string.uia_watches_wait_another_device
    DecisionsWait.OWNER_CHANGED -> R.string.uia_watches_wait_owner_changed
    DecisionsWait.HOSTED_ELSEWHERE -> R.string.uia_watches_wait_hosted_elsewhere
    DecisionsWait.PAUSED -> R.string.uia_watches_wait_paused
    DecisionsWait.POLICY -> R.string.uia_watches_wait_policy
    DecisionsWait.QUIET_HOURS -> R.string.uia_watches_wait_quiet
    DecisionsWait.NEW_WORK_PAUSED -> R.string.uia_watches_wait_new_work
    DecisionsWait.ACCESS -> R.string.uia_watches_wait_access
    DecisionsWait.MODEL_CHANGED -> R.string.uia_watches_wait_model
    DecisionsWait.DAILY_LIMIT -> R.string.uia_watches_wait_limit
    DecisionsWait.UNKNOWN -> R.string.uia_watches_wait_unknown
}

private fun DecisionKind.watchLabel() = when (this) {
    DecisionKind.OBSERVE -> R.string.uia_watches_decided_observe
    DecisionKind.ANSWER -> R.string.uia_watches_decided_answer
    DecisionKind.PLAN -> R.string.uia_watches_decided_plan
    DecisionKind.DELEGATE -> R.string.uia_watches_decided_delegate
    DecisionKind.ASK -> R.string.uia_watches_decided_ask
    DecisionKind.WAIT -> R.string.uia_watches_decided_wait
}

private fun MissingAnswer.watchLabel() = when (this) {
    MissingAnswer.NOT_SENT -> R.string.uia_watches_missing_not_sent
    MissingAnswer.TIMEOUT -> R.string.uia_watches_missing_timeout
    MissingAnswer.NO_ANSWER -> R.string.uia_watches_missing_no_answer
    MissingAnswer.INVALID_ANSWER -> R.string.uia_watches_missing_invalid
}

private fun DecisionOutcome.watchLabel() = when (this) {
    DecisionOutcome.ASKING -> R.string.uia_watches_outcome_asking
    DecisionOutcome.INTERRUPTED -> R.string.uia_watches_outcome_interrupted
    DecisionOutcome.PENDING -> R.string.uia_watches_outcome_pending
    DecisionOutcome.NOTHING -> R.string.uia_watches_outcome_nothing
    DecisionOutcome.ENTERED -> R.string.uia_watches_outcome_entered
    DecisionOutcome.PROPOSED -> R.string.uia_watches_outcome_proposed
    DecisionOutcome.LIST_FULL -> R.string.uia_watches_outcome_list_full
    DecisionOutcome.DROPPED -> R.string.uia_watches_outcome_dropped
    DecisionOutcome.NOT_DELIVERED -> R.string.uia_watches_outcome_not_delivered
}
