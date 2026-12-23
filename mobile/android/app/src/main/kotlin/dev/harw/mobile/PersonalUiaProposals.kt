package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.time.DayOfWeek
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.time.format.TextStyle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobilePersonaField
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileProposal
import uniffi.harw_mobile_ffi.MobileProposalAnswer
import uniffi.harw_mobile_ffi.MobileProposalBlock as ProposalBlock
import uniffi.harw_mobile_ffi.MobileProposalBody as ProposalBody
import uniffi.harw_mobile_ffi.MobileProposalCondition as ProposalCondition
import uniffi.harw_mobile_ffi.MobileProposalDecision as ProposalDecision
import uniffi.harw_mobile_ffi.MobileProposalEnd as ProposalEnd
import uniffi.harw_mobile_ffi.MobileProposalList
import uniffi.harw_mobile_ffi.MobileProposalQuestion as ProposalQuestion
import uniffi.harw_mobile_ffi.MobileProposalRepeat
import uniffi.harw_mobile_ffi.MobileProposalRequest
import uniffi.harw_mobile_ffi.MobileProposalResult as ProposalResult
import uniffi.harw_mobile_ffi.MobileProposalReview
import uniffi.harw_mobile_ffi.MobileProposalRule as ProposalRule
import uniffi.harw_mobile_ffi.MobileProposalState as ProposalState
import uniffi.harw_mobile_ffi.MobileProposalTarget
import uniffi.harw_mobile_ffi.MobileProposalTargetKind as ProposalTargetKind

internal val personalUiaProposalsSlot = PersonalUiaSlot(
    header = { ProposalHost(it) },
    content = { ProposalsElsewhere(it) },
    message = { props, row -> ProposalsBelow(props, row) },
)

/** One read of the list. A closed list must not be used, so rows and list always come from the same page. */
internal class PersonalUiaProposalPage(
    val list: MobileProposalList,
    val writable: Boolean,
    val complete: Boolean,
    rows: List<MobileProposal>,
    /** Before the read. */
    val started: Long,
    /** The named conversation of the rows. Null is the main one. */
    val thread: String?,
    /** False if an older server cannot name every kind. */
    val allKinds: Boolean,
) {
    var rows by mutableStateOf(rows)
        private set

    fun put(row: MobileProposal) {
        rows = rows.map { if (it.id == row.id) row else it }
    }
}

/** What the server would do now, with the time before that read. It owns its handles. */
internal class PersonalUiaProposalPreview(
    val row: MobileProposal,
    val review: MobileProposalReview,
    val request: MobileProposalRequest,
    private val started: Long,
    private val validFor: ULong,
) {
    fun remaining() = remainingPersonalUiaGrant(started, validFor, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L

    fun close() {
        review.close()
        request.close()
    }
}

/** One proposal for one decision. Without a decision it explains how to change the proposal. */
internal class PersonalUiaProposalWindow(val id: String, val decision: ProposalDecision?) {
    var preview by mutableStateOf<PersonalUiaProposalPreview?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    var refused by mutableStateOf<ProposalBlock?>(null)
    /** Whether another preview of the same proposal can help. */
    var again by mutableStateOf(true)

    fun drop() {
        preview?.close()
        preview = null
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
    }
}

/** What one visit knows about the proposals of the shown conversation. Nothing
 * is saved, so every new visit and every switch loads them from the server again. */
internal class PersonalUiaProposalsState {
    var page by mutableStateOf<PersonalUiaProposalPage?>(null)
        private set
    /** An older coordinator is noticed only on the first read. */
    var unsupported by mutableStateOf(false)
        private set
    private var answered = false
    /** The server has named every kind once on this visit. */
    var allKinds = false
        private set
    /** The last read brought no list. The shown cards are older. */
    var failed by mutableStateOf(false)
    var loading by mutableStateOf(false)
    /** Raised whenever the list can be out of date. */
    var wanted by mutableIntStateOf(0)
    /** The list stays the same while a window is open. */
    var window by mutableStateOf<PersonalUiaProposalWindow?>(null)
    /** Proposals that have a card below a visible message. */
    private val below = mutableStateMapOf<String, Int>()

    /** Never the page of another conversation. */
    fun pageOf(thread: String?) = page?.takeIf { it.thread == thread }

    fun show(next: PersonalUiaProposalPage) {
        val last = page
        page = next
        answered = true
        if (next.allKinds) allKinds = true
        failed = false
        last?.list?.close()
    }

    /** A server that has answered once has the function. */
    fun refuse() {
        if (answered) failed = true else unsupported = true
    }

    fun clear() {
        val last = page
        page = null
        loading = false
        failed = false
        last?.list?.close()
    }

    fun place(ids: List<String>) = ids.forEach { below[it] = (below[it] ?: 0) + 1 }

    fun lift(ids: List<String>) = ids.forEach {
        val left = (below[it] ?: 0) - 1
        if (left > 0) below[it] = left else below.remove(it)
    }

    fun placed(id: String) = id in below
}

/** One decision and its request. It is never sent again, only looked up. */
private class SentProposal(
    val id: String,
    /** The named conversation of the proposal. Null is the main one. */
    val thread: String?,
    /** Whether the server named every kind then. */
    val allKinds: Boolean,
    val request: MobileProposalRequest,
) {
    /** The answer to the decision is still expected. */
    var sending by mutableStateOf(true)
    var checking by mutableStateOf(false)
    /** When the server had no record of it. Only a newer list shows what is true. */
    var noRecord by mutableStateOf<Long?>(null)

    fun learn(state: PersonalUiaProposalsState, result: ProposalResult?) {
        if (this !in sentProposals) return
        when (result) {
            is ProposalResult.Decided -> {
                state.page?.put(result.row)
                if (result.row.state in finalStates) {
                    forget(this)
                    state.wanted++
                }
            }
            ProposalResult.NoRecord -> {
                noRecord = SystemClock.elapsedRealtime()
                state.wanted++
            }
            // A failed read says nothing new.
            else -> Unit
        }
    }

    suspend fun check(access: PersonalUiaAccess, entry: PersonalUiaEntry) {
        if (sending || checking || noRecord != null) return
        checking = true
        try {
            val reply = access.proposalStatus(entry, request) ?: return
            reply.review?.close()
            // The handle of this record stays the only one.
            reply.request?.takeIf { it !== request }?.close()
            learn(access.proposalsState, reply.result)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // The state shown before stays true.
        } finally {
            checking = false
        }
    }
}

/** The decisions without a final answer, in memory only. They outlive a visit,
 * because a lost answer often ends the visit too. */
private val sentProposals = mutableStateListOf<SentProposal>()

private fun forget(sent: SentProposal) {
    if (sentProposals.remove(sent)) sent.request.close()
}

private fun sentProposalsOf(access: PersonalUiaAccess): List<SentProposal> =
    sentProposals.filter { access.followsProposal(it.request) }

private val finalStates = setOf(
    ProposalState.APPLIED, ProposalState.FAILED, ProposalState.DISMISSED,
    ProposalState.RETRACTED, ProposalState.EXPIRED,
)
private val openStates = setOf(
    ProposalState.PENDING, ProposalState.NEEDS_ANSWER, ProposalState.CONFIRMED,
    ProposalState.STARTED, ProposalState.UNCERTAIN,
)

/** What a new list settles. A proposal that merely looks undecided settles
 * nothing, and neither does a list in which the proposal cannot appear. */
private fun settleSent(access: PersonalUiaAccess, page: PersonalUiaProposalPage) {
    for (sent in sentProposalsOf(access)) {
        if (sent.sending || sent.thread != page.thread) continue
        val row = page.rows.firstOrNull { it.id == sent.id }
        val known = row != null || (page.complete && (page.allKinds || !sent.allKinds))
        val ended = known && (row == null || row.state in finalStates)
        val looked = sent.noRecord?.let { page.started > it } == true
        if (ended || (known && looked)) forget(sent)
    }
}

private val proposalLoads = longArrayOf(0L, 2_000L, 4_000L, 8_000L, 15_000L, 30_000L)
private val proposalReads = longArrayOf(2_000L, 4_000L, 8_000L, 15_000L, 30_000L)

/** True if another attempt would bring nothing new. */
private suspend fun loadProposals(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, current: () -> Boolean,
): Boolean {
    val state = access.proposalsState
    snapshotFlow { state.window == null }.first { it }
    if (!current()) return false
    val thread = access.thread
    val started = SystemClock.elapsedRealtime()
    var list: MobileProposalList? = null
    try {
        val reply = access.proposals(entry)
        list = reply?.list
        currentCoroutineContext().ensureActive()
        // An open window still uses the shown list.
        snapshotFlow { state.window == null }.first { it }
        if (!current()) return false
        val status = reply?.status ?: Status.UNAVAILABLE
        val next = list
        if (reply != null && next != null && status == Status.READY) {
            // After a lost answer a newer server can look like an older one.
            if (reply.thread != thread || (state.allKinds && !reply.allKinds)) return false
            val page = PersonalUiaProposalPage(
                next, reply.writable, reply.complete, reply.rows, started, reply.thread, reply.allKinds,
            )
            list = null
            state.show(page)
            settleSent(access, page)
            return true
        }
        if (status == Status.BUSY || status == Status.UNAVAILABLE) return false
        if (status == Status.UNSUPPORTED) state.refuse() else state.failed = true
        return true
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        return false
    } finally {
        list?.close()
    }
}

/** At most one window with at most one request. A decision is sent once, only
 * from a live preview, and then only looked up. */
private class ProposalSession(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val thread: String?,
    private val jobs: CoroutineScope,
    private val latest: () -> PersonalUiaSlotProps,
) {
    private val state = access.proposalsState

    fun close() {
        val window = state.window ?: return
        state.window = null
        window.clear()
    }

    private fun showing(window: PersonalUiaProposalWindow) =
        state.window === window && latest().current() && latest().access.thread == thread

    private fun ready(window: PersonalUiaProposalWindow) =
        window.running == null && showing(window) && latest().idle()

    private fun perform(
        window: PersonalUiaProposalWindow, @StringRes failure: Int?, work: suspend CoroutineScope.() -> Unit,
    ) {
        window.notice = null
        window.refused = null
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                work()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (state.window === window) window.notice = failure
            } finally {
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    /** Changes nothing. The server checks the proposal and its target again. */
    fun preview(window: PersonalUiaProposalWindow) {
        val decision = window.decision ?: return
        if (!ready(window) || !window.again) return
        val list = state.pageOf(thread)?.list
        if (list == null) {
            window.notice = R.string.uia_proposals_changed
            return
        }
        window.drop()
        val started = SystemClock.elapsedRealtime()
        perform(window, R.string.uia_management_unavailable) {
            take(window, access.previewProposal(entry, list, window.id, decision), started)
        }
    }

    private fun take(window: PersonalUiaProposalWindow, reply: MobileProposalAnswer?, started: Long) {
        val result = reply?.result
        val review = reply?.review
        val request = reply?.request
        val preview = if (reply != null && result is ProposalResult.Review && review != null && request != null) {
            PersonalUiaProposalPreview(result.row, review, request, started, reply.validForMillis)
        } else {
            review?.close()
            request?.close()
            null
        }
        var kept = false
        try {
            if (!showing(window)) return
            when (val status = reply?.status ?: Status.UNAVAILABLE) {
                Status.READY -> when {
                    preview != null && preview.live() -> {
                        window.preview = preview
                        kept = true
                    }
                    preview != null -> window.notice = R.string.uia_proposals_out_of_date
                    else -> unchanged(window, result)
                }
                Status.BUSY -> window.notice = R.string.uia_proposals_busy
                Status.REFRESH_REQUIRED -> window.notice = R.string.uia_proposals_out_of_date
                Status.REVOKED -> {
                    close()
                    latest().onRetire(managementNotice(status, null))
                }
                else -> {
                    window.notice = managementNotice(status, null)
                    state.wanted++
                }
            }
        } finally {
            if (!kept) preview?.close()
        }
    }

    /** Each of these answers proves that nothing was changed. */
    private fun unchanged(window: PersonalUiaProposalWindow, result: ProposalResult?) {
        // Without a result nothing was sent, and another preview is harmless.
        window.again = result == null
        when (result) {
            is ProposalResult.Refused -> window.refused = result.reason
            ProposalResult.Conflict -> window.notice = R.string.uia_proposals_changed
            ProposalResult.Protected -> window.notice = R.string.uia_proposals_protected
            else -> window.notice = R.string.uia_proposals_not_sent
        }
        state.wanted++
    }

    /** Sends once. The request is kept before that, so that a lost answer
     * leaves only its status to read. */
    fun decide(window: PersonalUiaProposalWindow, preview: PersonalUiaProposalPreview) {
        if (!ready(window) || window.preview !== preview || !preview.live()) return
        if (sentProposalsOf(access).any { it.id == window.id }) return
        val sent = SentProposal(window.id, thread, state.allKinds, preview.request)
        window.preview = null
        window.writing = true
        sentProposals += sent
        perform(window, null) {
            // Without a clear answer the card follows the request.
            var clear = false
            try {
                val reply = access.decideProposal(entry, preview.review) ?: return@perform
                val open = reply.request != null
                reply.review?.close()
                reply.request?.close()
                val result = reply.result
                when {
                    result is ProposalResult.Decided -> sent.learn(state, result)
                    open -> Unit
                    else -> {
                        clear = true
                        forget(sent)
                        unchanged(window, result)
                    }
                }
            } finally {
                preview.review.close()
                sent.sending = false
                state.wanted++
                if (!clear && state.window === window) state.window = null
            }
        }
    }
}

/** Loads the cards, follows sent decisions and holds the one window. Only the
 * window draws something. */
@Composable
private fun ProposalHost(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val thread = access.thread
    val state = access.proposalsState
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val session = remember(access, entry.slot, entry.reference, thread) {
        ProposalSession(access, entry, thread, jobs) { latest }
    }
    DisposableEffect(session, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = state.window?.writing == true
                session.close()
                if (interrupted) latest.onRetire(R.string.uia_proposals_lost)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            session.close()
            state.clear()
        }
    }
    LaunchedEffect(access, entry.slot, entry.reference, thread, lifecycle, state.wanted) {
        // The conversation of a project has no proposals.
        if (state.wanted == 0 || state.unsupported || isPersonalUiaProjectThread(thread)) return@LaunchedEffect
        var done = false
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (done) return@repeatOnLifecycle
            state.loading = true
            try {
                // All messages of one page ask together.
                delay(300L)
                // The unread chat shares this lane and does not retry, so it goes first.
                withTimeoutOrNull(15_000L) { snapshotFlow { latest.entry.inbox != null }.first { it } }
                for (wait in proposalLoads) {
                    delay(wait)
                    done = loadProposals(access, entry) { latest.current() && latest.access.thread == thread }
                    if (done) break
                }
                if (!done) state.failed = true
                done = true
            } finally {
                state.loading = false
            }
        }
    }
    for (sent in sentProposalsOf(access)) key(sent) {
        LaunchedEffect(access, entry.slot, entry.reference, lifecycle, sent.sending) {
            if (sent.sending) return@LaunchedEffect
            lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
                for (wait in proposalReads) {
                    delay(wait)
                    if (sent.noRecord != null) break
                    if (latest.current()) sent.check(access, entry)
                }
            }
        }
    }
    val window = state.window ?: return
    LaunchedEffect(window) { session.preview(window) }
    ProposalDialog(props, session, window)
}

/** Opens the window only. The decision still needs its preview and the button there. */
private fun openProposal(props: PersonalUiaSlotProps, id: String, decision: ProposalDecision?) {
    val state = props.access.proposalsState
    if (!props.idle() || !props.current() || state.window != null) return
    props.onProtect()
    state.window = PersonalUiaProposalWindow(id, decision)
}

/** A message of a named conversation has no selector. Its commit time names it. */
@Composable
private fun ProposalsBelow(props: PersonalUiaSlotProps, row: PersonalUiaHistoryRow) {
    val access = props.access
    val thread = access.thread
    if (isPersonalUiaProjectThread(thread)) return
    val message = if (thread == null) row.noteSelector() ?: return else row.recordedAt
    val state = access.proposalsState
    // Also without a time, because the list is shown above the messages too.
    LaunchedEffect(row) { state.wanted++ }
    val page = state.pageOf(thread) ?: return
    val ids = remember(page, row) { message?.let { access.proposalsBelow(page.list, it) }.orEmpty() }
    DisposableEffect(state, ids) {
        state.place(ids)
        onDispose { state.lift(ids) }
    }
    ids.forEach { id ->
        page.rows.firstOrNull { it.id == id }?.let { proposal ->
            key(id) { ProposalCard(props, page, proposal) }
        }
    }
}

/** A proposal lives for up to 30 days, so its message can be on an older page. */
@Composable
private fun ProposalsElsewhere(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val thread = access.thread
    val state = access.proposalsState
    if (state.unsupported || isPersonalUiaProjectThread(thread)) return
    var expanded by remember(access, entry.slot, entry.reference, thread) { mutableStateOf(false) }
    val page = state.pageOf(thread)
    val rows = page?.rows.orEmpty().filter { it.state in openStates && !state.placed(it.id) }
    if (page != null && rows.isNotEmpty()) {
        OutlinedButton(onClick = { expanded = !expanded }) {
            Text(pluralStringResource(R.plurals.uia_proposals_elsewhere, rows.size, rows.size))
        }
        if (expanded) rows.forEach { proposal ->
            key(proposal.id) { ProposalCard(props, page, proposal) }
        }
    }
    if (state.failed || page?.complete == false) {
        Text(stringResource(if (state.failed) R.string.uia_proposals_failed else R.string.uia_proposals_incomplete))
        TextButton(enabled = !state.loading, onClick = { state.wanted++ }) {
            Text(stringResource(R.string.uia_proposals_reload))
        }
    }
}

@Composable
private fun ProposalCard(props: PersonalUiaSlotProps, page: PersonalUiaProposalPage, row: MobileProposal) {
    val sent = sentProposalsOf(props.access).firstOrNull { it.id == row.id }
    Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.small, tonalElevation = 3.dp) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            ProposalFacts(row, effect = row.state == ProposalState.PENDING || row.state == ProposalState.NEEDS_ANSWER)
            when {
                sent != null -> ProposalFollow(props, row, sent)
                row.state == ProposalState.STARTED || row.state == ProposalState.UNCERTAIN ->
                    ProposalReload(props.access.proposalsState)
                row.state in finalStates -> Unit
                !page.writable -> Text(stringResource(R.string.uia_proposals_read_only))
                else -> ProposalChoices(props, row)
            }
        }
    }
}

/** Without a final answer there is no second decision, only the status of the first one. */
@Composable
private fun ProposalFollow(props: PersonalUiaSlotProps, row: MobileProposal, sent: SentProposal) {
    val latest by rememberUpdatedState(props)
    val jobs = rememberCoroutineScope()
    when {
        sent.sending -> Text(stringResource(R.string.uia_proposals_sending))
        sent.noRecord != null -> {
            Text(stringResource(R.string.uia_proposals_no_record))
            ProposalReload(props.access.proposalsState)
        }
        else -> {
            if (row.state != ProposalState.STARTED && row.state != ProposalState.UNCERTAIN) {
                Text(stringResource(R.string.uia_proposals_lost))
            }
            TextButton(enabled = !sent.checking, onClick = {
                if (latest.current()) jobs.launch { sent.check(latest.access, latest.entry) }
            }) { Text(stringResource(R.string.uia_proposals_check)) }
        }
    }
}

@Composable
private fun ProposalReload(state: PersonalUiaProposalsState) {
    TextButton(enabled = !state.loading, onClick = { state.wanted++ }) {
        Text(stringResource(R.string.uia_proposals_reload))
    }
}

/** Each button only opens the window. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ProposalChoices(props: PersonalUiaSlotProps, row: MobileProposal) {
    val latest by rememberUpdatedState(props)
    val enabled = props.idle() && props.access.proposalsState.window == null
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        if (row.canConfirm) {
            OutlinedButton(enabled = enabled, onClick = { openProposal(latest, row.id, ProposalDecision.CONFIRM) }) {
                Text(stringResource(R.string.uia_proposals_confirm))
            }
        }
        if (row.state == ProposalState.PENDING || row.state == ProposalState.NEEDS_ANSWER) {
            TextButton(enabled = enabled, onClick = { openProposal(latest, row.id, null) }) {
                Text(stringResource(R.string.uia_proposals_change))
            }
        }
        if (row.canDismiss) {
            TextButton(enabled = enabled, onClick = { openProposal(latest, row.id, ProposalDecision.DISMISS) }) {
                Text(stringResource(R.string.uia_proposals_dismiss))
            }
        }
        if (row.canWithdraw) {
            TextButton(enabled = enabled, onClick = { openProposal(latest, row.id, ProposalDecision.WITHDRAW) }) {
                Text(stringResource(R.string.uia_proposals_withdraw))
            }
        }
    }
}

@Composable
private fun ProposalDialog(
    props: PersonalUiaSlotProps, session: ProposalSession, window: PersonalUiaProposalWindow,
) {
    if (!props.current()) return
    val shown = window.preview
    LaunchedEffect(window, shown) {
        if (shown == null) return@LaunchedEffect
        while (shown.live()) delay(minOf(1_000L, shown.remaining()))
        if (window.preview === shown) {
            window.drop()
            window.notice = R.string.uia_proposals_out_of_date
        }
    }
    val preview = shown?.takeIf { it.live() }
    val decision = window.decision
    val enabled = props.idle() && window.running == null
    AlertDialog(
        onDismissRequest = { if (!window.writing) session.close() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(decision.windowTitle())) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_proposals_sending else R.string.uia_management_check,
                    ))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                window.refused?.let { ProposalBlocked(it) }
                if (decision == null) {
                    ProposalChange(props, session, window)
                } else if (preview != null) {
                    when (decision) {
                        ProposalDecision.CONFIRM -> Unit
                        ProposalDecision.DISMISS -> Text(stringResource(R.string.uia_proposals_dismiss_effect))
                        ProposalDecision.WITHDRAW -> Text(stringResource(R.string.uia_proposals_withdraw_effect))
                    }
                    ProposalFacts(preview.row, effect = decision == ProposalDecision.CONFIRM)
                } else if (window.again) {
                    OutlinedButton(enabled = enabled, onClick = { session.preview(window) }) {
                        Text(stringResource(R.string.uia_proposals_again))
                    }
                }
            }
        },
        confirmButton = {
            if (decision != null && preview != null) TextButton(
                enabled = enabled, onClick = { session.decide(window, preview) },
            ) { Text(stringResource(decision.confirmLabel())) }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = session::close) {
                Text(stringResource(R.string.review_close))
            }
        },
    )
}

/** Only a new message changes a proposal. Nothing here sends one. */
@Composable
private fun ProposalChange(
    props: PersonalUiaSlotProps, session: ProposalSession, window: PersonalUiaProposalWindow,
) {
    val latest by rememberUpdatedState(props)
    Text(stringResource(R.string.uia_proposals_change_hint))
    val source = remember(window) {
        val access = props.access
        access.proposalsState.pageOf(access.thread)?.let { access.proposalSource(it.list, window.id) }
    } ?: return
    if (props.onDraft == null) return
    Text(source)
    OutlinedButton(enabled = props.idle(), onClick = {
        if (latest.current() && latest.idle()) {
            if (latest.onDraft?.invoke(source) == true) session.close()
            else window.notice = R.string.uia_proposals_draft_taken
        }
    }) { Text(stringResource(R.string.uia_proposals_draft)) }
}

/** The exact change and its state. It shows no ID and no revision. */
@Composable
private fun ProposalFacts(row: MobileProposal, effect: Boolean) {
    Text(
        stringResource(R.string.uia_proposals_heading, stringResource(row.body.kindLabel())),
        style = MaterialTheme.typography.titleSmall,
    )
    ProposalContent(row.body)
    if (effect) Text(stringResource(row.body.effectLabel()))
    Text(stringResource(row.state.stateLabel()), style = MaterialTheme.typography.labelLarge)
    if (row.state == ProposalState.FAILED && row.body.storesNoteFirst()) {
        Text(stringResource(R.string.uia_proposals_failed_note))
    }
    row.receipt?.let { receipt ->
        Text(stringResource(R.string.uia_proposals_recorded, personalUiaTimestamp(receipt.recordedAt)))
        Text(proposalTarget(receipt.target))
    }
    row.question?.let { question ->
        Text(stringResource(question.questionLabel()))
        row.candidates.forEach { Text("• ${proposalTarget(it)}") }
        Text(stringResource(R.string.uia_proposals_answer_hint))
    }
    row.block?.let { ProposalBlocked(it) }
    if (row.state == ProposalState.PENDING || row.state == ProposalState.NEEDS_ANSWER) {
        Text(
            stringResource(R.string.uia_proposals_open_until, personalUiaTimestamp(row.expiresAt)),
            style = MaterialTheme.typography.labelSmall,
        )
    }
}

/** The server stores the note before the entry in the calendar. */
private fun ProposalBody.storesNoteFirst() = this is ProposalBody.Remind || this is ProposalBody.Research ||
    this is ProposalBody.Reflect || this is ProposalBody.Briefing || this is ProposalBody.Survey

/** The owner runs this on the server. The app shows it and never runs it. */
private const val ProposalRightsCommand = "harw uia capabilities"

@Composable
private fun ProposalBlocked(block: ProposalBlock) {
    Text(when (block) {
        ProposalBlock.NOT_SUPPORTED -> stringResource(R.string.uia_proposals_block_unsupported)
        ProposalBlock.NOT_ENROLLED -> stringResource(R.string.uia_proposals_block_rights, ProposalRightsCommand)
        ProposalBlock.PAUSED -> stringResource(R.string.uia_proposals_block_paused)
        ProposalBlock.EXPIRED -> stringResource(R.string.uia_proposals_block_expired)
    })
}

@Composable
private fun ProposalContent(body: ProposalBody) {
    when (body) {
        is ProposalBody.Note -> Text(body.text)
        is ProposalBody.Checklist -> {
            body.title?.let { Text(it) }
            body.items.forEach { Text("• $it") }
        }
        is ProposalBody.Remind -> {
            Text(body.text)
            ProposalTiming(body.dueAt, body.timeZone, body.repeat)
        }
        is ProposalBody.Research -> {
            Text(body.topic)
            Text(
                body.url?.let { stringResource(R.string.uia_proposals_address, it) }
                    ?: stringResource(R.string.uia_proposals_address_missing),
            )
            ProposalTiming(body.dueAt, body.timeZone, body.repeat)
        }
        is ProposalBody.Watch -> {
            ProposalAim(body.target)
            Text(stringResource(body.condition.conditionLabel()))
            Text(
                body.expiresAt?.let { stringResource(R.string.uia_proposals_watch_until, personalUiaTimestamp(it)) }
                    ?: stringResource(R.string.uia_proposals_watch_open),
            )
        }
        is ProposalBody.Plan -> Text(body.objective)
        is ProposalBody.Execute -> {
            Text(body.objective)
            Text(
                body.workspace?.let { stringResource(R.string.uia_proposals_workspace, it) }
                    ?: stringResource(R.string.uia_proposals_workspace_only),
            )
        }
        is ProposalBody.Correct -> {
            ProposalAim(body.target)
            Text(stringResource(R.string.uia_proposals_new_text, body.text))
        }
        is ProposalBody.Cancel -> ProposalAim(body.target)
        is ProposalBody.Persona -> body.fields.forEach { edit ->
            val value = edit.value
            val text = if (value == null) stringResource(R.string.uia_proposals_installed) else personaText(value)
            Text("${personaName(edit.field, null)} · $text")
            if (edit.field == MobilePersonaField.NAME) Text(stringResource(R.string.uia_persona_editor_name_visible))
        }
        is ProposalBody.Remember -> {
            Text(body.text)
            body.scope?.let { Text(stringResource(R.string.uia_proposals_scope, stringResource(scopeLabel(it)))) }
            body.context?.let { Text(stringResource(R.string.uia_proposals_context, it)) }
        }
        is ProposalBody.Reflect -> {
            Text(body.text)
            ProposalTiming(body.dueAt, body.timeZone, body.repeat)
        }
        is ProposalBody.Briefing -> {
            Text(body.text)
            ProposalTiming(body.dueAt, body.timeZone, body.repeat)
        }
        is ProposalBody.Survey -> {
            ProposalAim(body.target)
            Text(body.text)
            ProposalTiming(body.dueAt, body.timeZone, body.repeat)
        }
        // The kind and the effect say everything.
        ProposalBody.SkipConversation, ProposalBody.DoNotGeneralize -> Unit
    }
}

@Composable
private fun ProposalAim(target: MobileProposalTarget?) {
    Text(
        target?.let { stringResource(R.string.uia_proposals_target, proposalTarget(it)) }
            ?: stringResource(R.string.uia_proposals_target_missing),
    )
}

/** The label of the assistant or of its conversation is an ID and no name. */
@Composable
private fun proposalTarget(target: MobileProposalTarget): String {
    val kind = stringResource(target.kind.targetLabel())
    return when (target.kind) {
        ProposalTargetKind.PERSONA, ProposalTargetKind.CONVERSATION -> kind
        else -> "$kind · ${target.label}"
    }
}

@Composable
private fun ProposalTiming(dueAt: String?, zone: String, repeat: MobileProposalRepeat?) {
    Text(
        dueAt?.let { stringResource(R.string.uia_proposals_due, proposalTime(it, zone)) }
            ?: stringResource(R.string.uia_proposals_due_missing, zone),
    )
    if (repeat == null) return
    Text(when (val rule = repeat.rule) {
        ProposalRule.Daily -> stringResource(R.string.uia_proposals_daily)
        is ProposalRule.Weekdays -> {
            val locale = LocalConfiguration.current.locales[0]
            val days = rule.days.sortedBy { it.ordinal }.joinToString(", ") {
                DayOfWeek.of(it.ordinal + 1).getDisplayName(TextStyle.FULL_STANDALONE, locale)
            }
            stringResource(R.string.uia_proposals_weekly, days)
        }
        is ProposalRule.MonthDay -> stringResource(R.string.uia_proposals_monthly, rule.day.toString())
    })
    when (val end = repeat.end) {
        is ProposalEnd.Until -> Text(stringResource(R.string.uia_proposals_repeat_until, proposalTime(end.at, zone)))
        is ProposalEnd.Count -> Text(stringResource(R.string.uia_proposals_repeat_count, end.runs.toString()))
        null -> Unit
    }
    Text(stringResource(R.string.uia_proposals_repeat_limit))
}

/** In the zone of the proposal. The offset tells the two hours of a clock change apart. */
@Composable
private fun proposalTime(time: String, zone: String): String {
    val formatter = DateTimeFormatter.ofLocalizedDateTime(FormatStyle.FULL, FormatStyle.SHORT)
        .withLocale(LocalConfiguration.current.locales[0])
    return runCatching {
        val local = Instant.parse(time).atZone(ZoneId.of(zone))
        "${formatter.format(local)} · $zone (${local.offset})"
    }.getOrDefault("$time · $zone")
}

@StringRes
private fun ProposalDecision?.windowTitle(): Int = when (this) {
    ProposalDecision.CONFIRM -> R.string.uia_proposals_confirm
    ProposalDecision.DISMISS -> R.string.uia_proposals_dismiss
    ProposalDecision.WITHDRAW -> R.string.uia_proposals_withdraw
    null -> R.string.uia_proposals_change
}

@StringRes
private fun ProposalDecision.confirmLabel(): Int = when (this) {
    ProposalDecision.CONFIRM -> R.string.uia_proposals_confirm_now
    ProposalDecision.DISMISS -> R.string.uia_proposals_dismiss_now
    ProposalDecision.WITHDRAW -> R.string.uia_proposals_withdraw_now
}

@StringRes
private fun ProposalBody.kindLabel(): Int = when (this) {
    is ProposalBody.Note -> R.string.uia_proposals_kind_note
    is ProposalBody.Checklist -> R.string.uia_proposals_kind_checklist
    is ProposalBody.Remind -> R.string.uia_proposals_kind_remind
    is ProposalBody.Research -> R.string.uia_proposals_kind_research
    is ProposalBody.Watch -> R.string.uia_proposals_kind_watch
    is ProposalBody.Plan -> R.string.uia_proposals_kind_plan
    is ProposalBody.Execute -> R.string.uia_proposals_kind_execute
    is ProposalBody.Correct -> R.string.uia_proposals_kind_correct
    is ProposalBody.Cancel -> R.string.uia_proposals_kind_cancel
    is ProposalBody.Persona -> R.string.uia_proposals_kind_persona
    is ProposalBody.Remember -> R.string.uia_proposals_kind_remember
    ProposalBody.SkipConversation -> R.string.uia_proposals_kind_skip
    ProposalBody.DoNotGeneralize -> R.string.uia_proposals_kind_exception
    is ProposalBody.Reflect -> R.string.uia_proposals_kind_reflect
    is ProposalBody.Briefing -> R.string.uia_proposals_kind_briefing
    is ProposalBody.Survey -> R.string.uia_proposals_kind_survey
}

@StringRes
private fun ProposalBody.effectLabel(): Int = when (this) {
    is ProposalBody.Note -> R.string.uia_proposals_effect_note
    is ProposalBody.Checklist -> R.string.uia_proposals_effect_checklist
    is ProposalBody.Remind -> R.string.uia_proposals_effect_remind
    is ProposalBody.Research -> R.string.uia_proposals_effect_research
    is ProposalBody.Watch -> R.string.uia_proposals_effect_watch
    is ProposalBody.Plan -> R.string.uia_proposals_effect_plan
    is ProposalBody.Execute -> R.string.uia_proposals_effect_execute
    is ProposalBody.Correct -> R.string.uia_proposals_effect_correct
    is ProposalBody.Cancel -> when (target?.kind) {
        ProposalTargetKind.SCHEDULE -> R.string.uia_proposals_effect_cancel_schedule
        ProposalTargetKind.WORK -> R.string.uia_proposals_effect_cancel_work
        ProposalTargetKind.WATCH -> R.string.uia_proposals_effect_cancel_watch
        else -> R.string.uia_proposals_effect_cancel
    }
    is ProposalBody.Persona -> R.string.uia_proposals_effect_persona
    is ProposalBody.Remember -> R.string.uia_proposals_effect_remember
    ProposalBody.SkipConversation -> R.string.uia_proposals_effect_skip
    ProposalBody.DoNotGeneralize -> R.string.uia_proposals_effect_exception
    is ProposalBody.Reflect -> R.string.uia_proposals_effect_reflect
    is ProposalBody.Briefing -> R.string.uia_proposals_effect_briefing
    is ProposalBody.Survey -> R.string.uia_proposals_effect_survey
}

@StringRes
private fun ProposalState.stateLabel(): Int = when (this) {
    ProposalState.PENDING -> R.string.uia_proposals_state_pending
    ProposalState.NEEDS_ANSWER -> R.string.uia_proposals_state_question
    ProposalState.CONFIRMED -> R.string.uia_proposals_state_confirmed
    ProposalState.STARTED -> R.string.uia_proposals_state_started
    ProposalState.APPLIED -> R.string.uia_proposals_state_applied
    ProposalState.FAILED -> R.string.uia_proposals_state_failed
    ProposalState.UNCERTAIN -> R.string.uia_proposals_state_uncertain
    ProposalState.DISMISSED -> R.string.uia_proposals_state_dismissed
    ProposalState.RETRACTED -> R.string.uia_proposals_state_withdrawn
    ProposalState.EXPIRED -> R.string.uia_proposals_block_expired
}

@StringRes
private fun ProposalQuestion.questionLabel(): Int = when (this) {
    ProposalQuestion.TIME -> R.string.uia_proposals_question_time
    ProposalQuestion.SOURCE -> R.string.uia_proposals_question_source
    ProposalQuestion.SCHEDULE -> R.string.uia_proposals_question_schedule
    ProposalQuestion.TARGET -> R.string.uia_proposals_question_target
}

@StringRes
private fun ProposalCondition.conditionLabel(): Int = when (this) {
    ProposalCondition.NEEDS_INPUT -> R.string.uia_proposals_when_input
    ProposalCondition.COMPLETED -> R.string.uia_proposals_when_completed
    ProposalCondition.FAILED -> R.string.uia_proposals_when_failed
    ProposalCondition.STALE -> R.string.uia_proposals_when_stale
    ProposalCondition.CHANGED -> R.string.uia_proposals_when_changed
}

@StringRes
private fun ProposalTargetKind.targetLabel(): Int = when (this) {
    ProposalTargetKind.SCHEDULE -> R.string.uia_proposals_target_schedule
    ProposalTargetKind.WORK -> R.string.uia_proposals_target_work
    ProposalTargetKind.SESSION -> R.string.uia_proposals_target_session
    ProposalTargetKind.GOAL -> R.string.uia_proposals_target_goal
    ProposalTargetKind.PROJECT -> R.string.uia_proposals_target_project
    ProposalTargetKind.MEMORY -> R.string.uia_proposals_target_memory
    ProposalTargetKind.NOTE -> R.string.uia_proposals_target_note
    ProposalTargetKind.PERSONA -> R.string.uia_proposals_target_persona
    ProposalTargetKind.CONVERSATION -> R.string.uia_proposals_target_conversation
    ProposalTargetKind.WATCH -> R.string.uia_proposals_target_watch
    ProposalTargetKind.TOPIC -> R.string.uia_proposals_target_topic
}
