package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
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
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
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
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkFilter as WorkFilter
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkKind as WorkKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkList
import uniffi.harw_mobile_ffi.MobileWorkControlCommand as ControlCommand
import uniffi.harw_mobile_ffi.MobileWorkControlJob
import uniffi.harw_mobile_ffi.MobileWorkControlOperation as ControlOperation
import uniffi.harw_mobile_ffi.MobileWorkControlOutcome as ControlOutcome
import uniffi.harw_mobile_ffi.MobileWorkControlPage
import uniffi.harw_mobile_ffi.MobileWorkControlRequest
import uniffi.harw_mobile_ffi.MobileWorkControlResult as ControlResult
import uniffi.harw_mobile_ffi.MobileWorkControlReview
import uniffi.harw_mobile_ffi.MobileWorkControlRights

internal val personalUiaWorkControlSlot = PersonalUiaSlot(
    header = { WorkControlFollow(it) },
    content = { PersonalUiaWorkControl(it) },
    message = { props, row -> WorkControlFromMessage(props, row) },
)

/** What one visit knows about its rights over work. Unknown is not refused. */
internal class PersonalUiaWorkControlState {
    var rights by mutableStateOf<MobileWorkControlRights?>(null)
    /** An older coordinator is noticed only on the first read. */
    var unsupported by mutableStateOf(false)

    fun learn(reply: MobileWorkControlPage) {
        reply.rights?.let { rights = it }
        if (reply.status == Status.UNSUPPORTED) unsupported = true
    }

    /** Refused rights hide the function. */
    fun offered(): Boolean = !unsupported && rights.let { it == null || it.start || it.stop || it.steer }
}

/** One confirmed change and what is known about it. It is never sent again. */
private class ConfirmedWork(val request: MobileWorkControlRequest, val operation: ControlOperation) {
    /** The answer to the confirmation is still expected. */
    var sending by mutableStateOf(true)
    /** A later receipt can still say more. */
    var open by mutableStateOf(true)
    var checking by mutableStateOf(false)
    /** Opaque selector of the job, once the host has named it. */
    var work by mutableStateOf<String?>(null)
    var text by mutableStateOf(R.string.uia_work_control_open_request)

    fun learn(result: ControlResult?) {
        when (result) {
            is ControlResult.Receipt -> {
                work = result.work
                text = result.outcome.controlLabel(result.operation)
                open = result.outcome == ControlOutcome.REQUESTED
            }
            ControlResult.NoReceipt -> {
                text = R.string.uia_work_control_no_receipt
                open = false
            }
            // A failed read says nothing new.
            else -> Unit
        }
    }

    suspend fun check(access: PersonalUiaAccess, entry: PersonalUiaEntry) {
        if (sending || checking || !open) return
        checking = true
        try {
            val reply = access.workControlReceipt(entry, request) ?: return
            // The handle of this record stays the only one.
            reply.request?.takeIf { it !== request }?.close()
            access.workControlState.learn(reply)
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

/** The newest confirmed change, in memory only. It outlives a visit, because a
 * lost answer often ends the visit too. */
private var confirmedWork by mutableStateOf<ConfirmedWork?>(null)

private fun follow(next: ConfirmedWork?) {
    val last = confirmedWork
    confirmedWork = next
    last?.request?.close()
}

@Composable
private fun confirmedWorkOf(access: PersonalUiaAccess): ConfirmedWork? {
    val last = confirmedWork
    return last?.takeIf { access.followsWorkControl(it.request) }
}

private val controlReads = longArrayOf(2_000L, 4_000L, 8_000L, 15_000L, 30_000L)

/** Reads the rights of this device and follows an open request. Both are
 * bounded, run beside the foreground reads and change nothing. */
@Composable
private fun WorkControlFollow(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val state = access.workControlState
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    LaunchedEffect(access, entry.slot, entry.reference, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            for (wait in controlReads) {
                delay(wait)
                if (state.rights != null || state.unsupported) break
                if (!latest.current()) continue
                try {
                    access.workControl(entry, ControlCommand.Load, null)?.let { reply ->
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
    val last = confirmedWorkOf(access)?.takeIf { it.open } ?: return
    LaunchedEffect(access, entry.slot, entry.reference, lifecycle, last, last.sending) {
        if (last.sending) return@LaunchedEffect
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            for (wait in controlReads) {
                delay(wait)
                if (!last.open) break
                if (latest.current()) last.check(access, entry)
            }
        }
    }
    TextButton(
        enabled = !last.sending && !last.checking,
        onClick = { if (latest.current()) jobs.launch { last.check(access, entry) } },
        modifier = Modifier.widthIn(max = 160.dp),
    ) {
        Text(stringResource(R.string.uia_work_control_open_short), maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

/** One answer with the time before its read. It owns the handles of its reply. */
private class ControlPage(
    val result: ControlResult,
    val review: MobileWorkControlReview?,
    val request: MobileWorkControlRequest?,
    val started: Long,
    val validFor: ULong,
) {
    fun live() = remaining() > 0L
    fun remaining() = remainingPersonalUiaGrant(started, validFor, SystemClock.elapsedRealtime())
    fun close() {
        review?.close()
        request?.close()
    }
}

/** With `message` it starts a job from this own message, otherwise it shows the
 * jobs. `thread` is the conversation of the message. Null is the main one. */
private class ControlWindow(val message: String?, val thread: String?) {
    var list by mutableStateOf<PersonalUiaWorkPresence?>(null)
    var page by mutableStateOf<ControlPage?>(null)
    var filter by mutableStateOf(WorkFilter.RUNNING)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    /** The task or the instruction that is being written. Null without one. */
    var text by mutableStateOf<String?>(null)
    var workspace by mutableStateOf<Int?>(null)

    fun drop() {
        list = null
        page?.close()
        page = null
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
        text = null
    }
}

/** At most one window with at most one request. No saved state and no
 * automatic retry. A change is sent once and then only followed. */
private class ControlSession(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val jobs: CoroutineScope,
    private val latest: () -> PersonalUiaSlotProps,
) {
    var active by mutableStateOf<ControlWindow?>(null)
        private set

    fun open(message: String?, thread: String? = null): ControlWindow? {
        if (!latest().idle() || !latest().current() || active != null) return null
        val window = ControlWindow(message, thread)
        if (!here(window)) return null
        latest().onProtect()
        return window.also { active = it }
    }

    /** A message belongs to its conversation. The jobs belong to every one. */
    private fun here(window: ControlWindow) = window.message == null || access.thread == window.thread

    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }

    private fun ready(window: ControlWindow) =
        active === window && window.running == null && here(window) && latest().current() && latest().idle()

    private fun perform(window: ControlWindow, @StringRes failure: Int?, work: suspend CoroutineScope.() -> Unit) {
        window.notice = null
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
        }
        if (job.isActive) window.running = job
    }

    fun list(window: ControlWindow, after: String? = null) {
        if (!ready(window)) return
        window.drop()
        window.text = null
        val started = SystemClock.elapsedRealtime()
        perform(window, R.string.uia_management_unavailable) {
            val reply: MobilePersonalUiaWorkList? = access.workList(entry, window.filter, after, background = false)
            ensureActive()
            if (active !== window || !latest().current()) return@perform
            when (val status = reply?.status ?: Status.UNAVAILABLE) {
                Status.READY -> window.list = reply?.let { PersonalUiaWorkPresence(it, started) }
                Status.REVOKED, Status.REFRESH_REQUIRED -> retire(status)
                Status.DENIED -> window.notice = R.string.uia_work_control_denied
                Status.UNSUPPORTED -> window.notice = R.string.uia_work_control_unsupported
                else -> window.notice = managementNotice(status, null)
            }
        }
    }

    /** `Open` or `Start`. A text that is already written stays. */
    fun look(window: ControlWindow, command: ControlCommand) {
        if (!ready(window)) return
        window.drop()
        val started = SystemClock.elapsedRealtime()
        perform(window, R.string.uia_management_unavailable) {
            val reply = access.workControl(entry, command, null)
            val page = take(window, reply, started, R.string.uia_work_control_refused) ?: return@perform
            val result = page.result as? ControlResult.Start ?: return@perform
            if (window.text.isNullOrBlank()) window.text = result.task.orEmpty()
            window.workspace = if (result.workspaces.size == 1) 0 else null
        }
    }

    /** Changes nothing. The host checks the job or the message again. */
    fun preview(
        window: ControlWindow, page: ControlPage, operation: ControlOperation,
        text: String? = null, workspace: Int? = null,
    ) {
        if (!ready(window) || window.page !== page) return
        val review = page.review ?: return
        window.page = null
        val started = SystemClock.elapsedRealtime()
        perform(window, R.string.uia_management_unavailable) {
            try {
                val reply = access.workControl(
                    entry, ControlCommand.Preview(operation, text, workspace?.toUInt()), review,
                )
                val again = reply?.takeIf { it.status == Status.BUSY }?.review
                if (again != null && active === window && here(window) && latest().current()) {
                    // The host allows the same preview again.
                    window.page = ControlPage(page.result, again, null, page.started, page.validFor)
                    window.notice = R.string.uia_work_control_busy
                    return@perform
                }
                take(window, reply, started, workRefusal(operation, window.thread))
            } finally {
                review.close()
            }
        }
    }

    /** Sends once. The request is kept before that, so that a lost answer
     * leaves only its receipt to read. */
    fun confirm(window: ControlWindow, page: ControlPage) {
        if (!ready(window) || window.page !== page || !page.live()) return
        val shown = page.result as? ControlResult.Review ?: return
        val review = page.review ?: return
        val sent = ConfirmedWork(page.request ?: return, shown.operation)
        window.page = null
        window.text = null
        window.writing = true
        follow(sent)
        perform(window, null) {
            sent.text = R.string.uia_work_control_lost
            try {
                val reply = access.workControl(entry, ControlCommand.Confirm, review)
                reply?.review?.close()
                reply?.request?.close()
                if (reply == null) return@perform
                access.workControlState.learn(reply)
                val result = reply.result
                when {
                    result is ControlResult.Receipt -> sent.learn(result)
                    reply.request != null -> Unit
                    // Every other answer proves that nothing was changed.
                    else -> {
                        if (confirmedWork === sent) follow(null)
                        window.notice = when (result) {
                            ControlResult.Conflict -> R.string.uia_work_control_conflict
                            ControlResult.Protected -> workRefusal(shown.operation, window.thread)
                            else -> R.string.uia_work_control_not_sent
                        }
                    }
                }
            } finally {
                review.close()
                sent.sending = false
            }
        }
    }

    private fun retire(status: Status) {
        close()
        latest().onRetire(managementNotice(status, null))
    }

    private fun take(
        window: ControlWindow, reply: MobileWorkControlPage?, started: Long, @StringRes refused: Int,
    ): ControlPage? {
        val result = reply?.result
        val page = if (reply == null || result == null) null
            else ControlPage(result, reply.review, reply.request, started, reply.validForMillis)
        if (reply != null) access.workControlState.learn(reply)
        if (page == null) {
            reply?.review?.close()
            reply?.request?.close()
        }
        if (active !== window || !here(window) || !latest().current()) {
            page?.close()
            // The answer belongs to a conversation that is no longer shown.
            if (active === window && !here(window)) close()
            return null
        }
        when (val status = reply?.status ?: Status.UNAVAILABLE) {
            Status.READY -> when {
                page == null -> window.notice = R.string.uia_management_unavailable
                result == ControlResult.Conflict -> window.notice = R.string.uia_work_control_conflict
                result == ControlResult.Protected -> window.notice = refused
                !page.live() -> window.notice = R.string.uia_work_control_expired
                else -> {
                    window.page = page
                    return page
                }
            }
            Status.REVOKED -> retire(status)
            Status.REFRESH_REQUIRED -> window.notice = R.string.uia_work_control_expired
            Status.DENIED -> window.notice = R.string.uia_work_control_denied
            Status.UNSUPPORTED -> window.notice = R.string.uia_work_control_unsupported
            Status.BUSY -> window.notice = R.string.uia_work_control_busy
            else -> window.notice = managementNotice(status, null)
        }
        page?.close()
        return null
    }
}

/** Ends with the composition, another selection or a pause of the app. */
@Composable
private fun rememberControlSession(props: PersonalUiaSlotProps): ControlSession {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val session = remember(access, entry.slot, entry.reference) { ControlSession(access, entry, jobs) { latest } }
    DisposableEffect(session, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = session.active?.writing == true
                session.close()
                if (interrupted) latest.onRetire(R.string.uia_work_control_lost)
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

/** What names an own message for a start. In a named conversation this is its
 * commit time. Null if no job can start from it, as always in a project. */
internal fun workStartSelector(row: PersonalUiaHistoryRow, thread: String?): String? {
    if (isPersonalUiaProjectThread(thread)) return null
    if (thread == null) return row.noteSelector()
    val message = row.section.message
    if (row.expired || row.failed || row.section.number != 1 || message.truncated ||
        message.continuation != null || message.text.isBlank()) return null
    return row.recordedAt
}

/** An older server refuses every start from a named conversation. */
@StringRes
internal fun workRefusal(operation: ControlOperation, thread: String?): Int =
    if (operation == ControlOperation.START && thread != null) R.string.uia_work_control_named_refused
    else R.string.uia_work_control_protected

/** Below a complete own message, only after the host has reported the right. */
@Composable
private fun WorkControlFromMessage(props: PersonalUiaSlotProps, row: PersonalUiaHistoryRow) {
    if (row.role != MobilePersonalUiaMessageRole.USER) return
    val thread = props.access.thread
    val selector = workStartSelector(row, thread) ?: return
    val state = props.access.workControlState
    val session = rememberControlSession(props)
    if (session.active == null && (state.unsupported || state.rights?.start != true)) return
    TextButton(enabled = props.idle() && session.active == null, onClick = {
        session.open(selector, thread)?.let { session.look(it, ControlCommand.Start(selector, thread)) }
    }) { Text(stringResource(R.string.uia_work_control_start_message)) }
    session.active?.let { WorkControlDialog(props, session, it) }
}

@Composable
private fun PersonalUiaWorkControl(props: PersonalUiaSlotProps) {
    val session = rememberControlSession(props)
    val last = confirmedWorkOf(props.access)
    if (!props.access.workControlState.offered() && last == null && session.active == null) return
    val latest by rememberUpdatedState(props)
    OutlinedButton(enabled = props.idle() && session.active == null, onClick = {
        session.open(null)?.let { session.list(it) }
    }) { Text(stringResource(R.string.uia_work_control_title)) }
    if (last != null && props.current()) {
        val jobs = rememberCoroutineScope()
        WorkControlOutcome(last, onCheck = {
            if (latest.current()) jobs.launch { last.check(props.access, props.entry) }
        })
        if (!last.open) TextButton(onClick = { if (confirmedWork === last) follow(null) }) {
            Text(stringResource(R.string.review_close))
        }
    }
    session.active?.let { WorkControlDialog(props, session, it) }
}

@Composable
private fun WorkControlOutcome(last: ConfirmedWork, onCheck: () -> Unit) {
    Text(stringResource(last.operation.controlLabel()), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(if (last.sending) R.string.uia_work_control_sending else last.text))
    if (last.open && !last.sending) TextButton(enabled = !last.checking, onClick = onCheck) {
        Text(stringResource(R.string.uia_work_control_check))
    }
}

@Composable
private fun WorkControlDialog(props: PersonalUiaSlotProps, session: ControlSession, window: ControlWindow) {
    if (!props.current()) return
    val latest by rememberUpdatedState(props)
    val jobs = rememberCoroutineScope()
    val shown = window.page
    val writing = window.text
    LaunchedEffect(window, shown, window.list, writing == null) {
        while (window.running == null) {
            val list = window.list
            val remaining = when {
                shown != null -> shown.remaining()
                list != null -> list.remaining(SystemClock.elapsedRealtime())
                else -> break
            }
            if (remaining == 0L) {
                // The host checks a written text again before each preview.
                if (window.text == null || shown?.result is ControlResult.Review) {
                    window.drop()
                    window.notice = R.string.uia_work_control_expired
                }
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val page = shown?.takeIf { it.live() || (writing != null && it.result !is ControlResult.Review) }
    val review = page?.result as? ControlResult.Review
    val enabled = props.idle() && window.running == null
    val last = confirmedWorkOf(props.access)
    fun reload() {
        val message = window.message
        when {
            message != null -> session.look(window, ControlCommand.Start(message, window.thread))
            else -> session.list(window)
        }
    }
    AlertDialog(
        onDismissRequest = { if (!window.writing) session.close() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = {
            Text(stringResource(
                review?.operation?.controlLabel()
                    ?: if (window.message == null || page?.result is ControlResult.Job) R.string.uia_work_control_title
                    else R.string.uia_work_control_start,
            ))
        },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_work_control_sending else R.string.uia_management_check,
                    ))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                if (last != null && review == null && writing == null) {
                    WorkControlOutcome(last, onCheck = {
                        if (latest.current()) jobs.launch { last.check(props.access, props.entry) }
                    })
                    last.work?.let { work ->
                        TextButton(enabled = enabled, onClick = { session.look(window, ControlCommand.Open(work)) }) {
                            Text(stringResource(R.string.uia_work_control_show_job))
                        }
                    }
                    HorizontalDivider()
                }
                if (page != null) when (val result = page.result) {
                    is ControlResult.Job -> if (writing == null) {
                        ControlJob(result.job, enabled && page.review != null) { operation ->
                            if (operation == ControlOperation.INSTRUCT) window.text = ""
                            else session.preview(window, page, operation)
                        }
                    } else {
                        ControlJobFacts(result.job)
                        Text(stringResource(R.string.uia_work_control_instruction_heading))
                        ControlText(writing, R.string.uia_work_control_instruction) { window.text = it }
                        OutlinedButton(
                            enabled = enabled && page.review != null && validControlText(writing),
                            onClick = { session.preview(window, page, ControlOperation.INSTRUCT, text = writing) },
                        ) { Text(stringResource(R.string.uia_work_control_review)) }
                        TextButton(enabled = enabled, onClick = { window.text = null }) {
                            Text(stringResource(R.string.directory_cancel))
                        }
                    }
                    is ControlResult.Start -> ControlStart(result, writing.orEmpty(), window, enabled) { index ->
                        session.preview(window, page, ControlOperation.START, text = writing, workspace = index)
                    }
                    is ControlResult.Review -> ControlReview(result)
                    // The other answers became a notice.
                    else -> Unit
                }
                window.list?.takeIf { page == null && it.remaining(SystemClock.elapsedRealtime()) > 0L }?.let { list ->
                    ControlJobs(
                        list.reply, enabled,
                        startHint = when {
                            props.access.workControlState.rights?.start != true -> null
                            isPersonalUiaProjectThread(props.access.thread) -> R.string.uia_work_control_project
                            else -> R.string.uia_work_control_start_hint
                        },
                        onOpen = { session.look(window, ControlCommand.Open(it)) },
                        onOlder = { session.list(window, after = it) },
                    )
                }
                if (review == null && window.message == null) {
                    for (choice in listOf(WorkFilter.RUNNING, WorkFilter.WAITING)) FilterChip(
                        selected = window.list != null && window.filter == choice, enabled = enabled,
                        onClick = {
                            window.filter = choice
                            session.list(window)
                        },
                        label = { Text(stringResource(
                            if (choice == WorkFilter.RUNNING) R.string.uia_work_control_running
                            else R.string.uia_work_control_waiting,
                        )) },
                    )
                } else if (page == null && (last == null || window.notice != null)) {
                    TextButton(enabled = enabled, onClick = ::reload) {
                        Text(stringResource(R.string.uia_work_control_reload))
                    }
                }
            }
        },
        confirmButton = {
            if (page != null && review != null && page.review != null && page.request != null) TextButton(
                enabled = enabled, onClick = { session.confirm(window, page) },
            ) { Text(stringResource(review.operation.controlConfirm())) }
        },
        dismissButton = {
            if (review != null) TextButton(enabled = enabled, onClick = {
                val job = review.job
                if (job != null) {
                    window.text = null
                    session.look(window, ControlCommand.Open(job.work))
                } else reload()
            }) { Text(stringResource(R.string.common_back)) }
            TextButton(enabled = !window.writing, onClick = session::close) {
                Text(stringResource(R.string.review_close))
            }
        },
    )
}

@Composable
private fun ControlJobs(
    page: MobilePersonalUiaWorkList, enabled: Boolean, @StringRes startHint: Int?,
    onOpen: (String) -> Unit, onOlder: (String) -> Unit,
) {
    val rows = page.rows.filter { it.kind == WorkKind.JOB || it.kind == WorkKind.CYCLE }
    if (page.gaps.isNotEmpty()) Text(stringResource(R.string.uia_work_control_incomplete))
    if (rows.isEmpty()) Text(stringResource(R.string.uia_work_control_empty))
    rows.forEach { row ->
        HorizontalDivider()
        Text(stringResource(row.kind.workListLabel()), style = MaterialTheme.typography.labelMedium)
        Text(row.title ?: stringResource(R.string.uia_work_list_untitled), style = MaterialTheme.typography.titleSmall)
        Text(stringResource(row.state.workListLabel()))
        TextButton(enabled = enabled, onClick = { onOpen(row.work) }) {
            Text(stringResource(R.string.uia_work_control_choose))
        }
    }
    page.next?.let { next ->
        OutlinedButton(enabled = enabled, onClick = { onOlder(next) }) {
            Text(stringResource(R.string.uia_work_list_older))
        }
    }
    startHint?.let { Text(stringResource(it)) }
}

@Composable
private fun ControlJobFacts(job: MobileWorkControlJob) {
    Text(stringResource(job.kind.workListLabel()), style = MaterialTheme.typography.labelMedium)
    Text(job.title ?: stringResource(R.string.uia_work_list_untitled), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(job.state.workListLabel()))
}

/** Only what is possible and permitted right now has a button. */
@Composable
private fun ControlJob(job: MobileWorkControlJob, enabled: Boolean, onChoose: (ControlOperation) -> Unit) {
    ControlJobFacts(job)
    val choices = listOf(
        job.canStop to ControlOperation.STOP,
        job.canPause to ControlOperation.PAUSE,
        job.canResume to ControlOperation.RESUME,
        job.canInstruct to ControlOperation.INSTRUCT,
    ).filter { it.first }
    if (choices.isEmpty()) Text(stringResource(R.string.uia_work_control_nothing))
    choices.forEach { (_, operation) ->
        OutlinedButton(enabled = enabled, onClick = { onChoose(operation) }) {
            Text(stringResource(operation.controlLabel()))
        }
    }
}

@Composable
private fun ControlStart(
    start: ControlResult.Start, text: String, window: ControlWindow, enabled: Boolean, onReview: (Int) -> Unit,
) {
    if (start.workspaces.isEmpty()) {
        Text(stringResource(R.string.uia_work_control_no_workspace))
        return
    }
    Text(stringResource(
        if (start.task == null) R.string.uia_work_control_objective_empty
        else R.string.uia_work_control_objective_heading,
    ))
    ControlText(text, R.string.uia_work_control_objective) { window.text = it }
    start.workspaces.forEachIndexed { index, name ->
        FilterChip(
            selected = window.workspace == index, enabled = enabled, onClick = { window.workspace = index },
            label = { Text(stringResource(R.string.uia_work_control_workspace, name)) },
        )
    }
    val chosen = window.workspace?.takeIf { it in start.workspaces.indices }
    OutlinedButton(
        enabled = enabled && chosen != null && validControlText(text), onClick = { chosen?.let(onReview) },
    ) { Text(stringResource(R.string.uia_work_control_review)) }
}

@Composable
private fun ControlReview(review: ControlResult.Review) {
    review.job?.let { ControlJobFacts(it) }
    review.workspace?.let { Text(stringResource(R.string.uia_work_control_workspace, it)) }
    review.text?.let { Text(it) }
    Text(stringResource(review.operation.controlEffect()))
}

private const val ControlTextBytes = 4_096

private fun validControlText(text: String) = validOwnerText(text, ControlTextBytes, multiline = true)

@Composable
private fun ControlText(value: String, @StringRes label: Int, onValue: (String) -> Unit) {
    val valid = value.isEmpty() || validControlText(value)
    OutlinedTextField(
        value = value, onValueChange = onValue, minLines = 3, maxLines = 10,
        label = { Text(stringResource(label)) }, isError = !valid, modifier = Modifier.fillMaxWidth(),
    )
    if (!valid) Text(stringResource(R.string.uia_work_control_text_invalid))
}

@StringRes
private fun ControlOperation.controlLabel(): Int = when (this) {
    ControlOperation.START -> R.string.uia_work_control_start
    ControlOperation.STOP -> R.string.uia_work_control_stop
    ControlOperation.INSTRUCT -> R.string.uia_work_control_tell
    ControlOperation.PAUSE -> R.string.uia_work_control_pause
    ControlOperation.RESUME -> R.string.uia_work_control_resume
}

@StringRes
private fun ControlOperation.controlConfirm(): Int = when (this) {
    ControlOperation.START -> R.string.uia_work_control_confirm_start
    ControlOperation.STOP -> R.string.uia_work_control_confirm_stop
    ControlOperation.INSTRUCT -> R.string.uia_work_control_confirm_tell
    ControlOperation.PAUSE -> R.string.uia_work_control_confirm_pause
    ControlOperation.RESUME -> R.string.uia_work_control_confirm_resume
}

@StringRes
private fun ControlOperation.controlEffect(): Int = when (this) {
    ControlOperation.START -> R.string.uia_work_control_effect_start
    ControlOperation.STOP -> R.string.uia_work_control_effect_stop
    ControlOperation.INSTRUCT -> R.string.uia_work_control_effect_tell
    ControlOperation.PAUSE -> R.string.uia_work_control_effect_pause
    ControlOperation.RESUME -> R.string.uia_work_control_effect_resume
}

/** A requested change is never shown as a confirmed one. */
@StringRes
private fun ControlOutcome.controlLabel(operation: ControlOperation): Int = when (this) {
    ControlOutcome.STARTED -> R.string.uia_work_control_started
    ControlOutcome.REQUESTED -> when (operation) {
        ControlOperation.STOP -> R.string.uia_work_control_stop_requested
        ControlOperation.PAUSE -> R.string.uia_work_control_pause_requested
        ControlOperation.INSTRUCT -> R.string.uia_work_control_tell_requested
        ControlOperation.START, ControlOperation.RESUME -> R.string.uia_work_control_requested
    }
    ControlOutcome.DELIVERED -> R.string.uia_work_control_delivered
    ControlOutcome.STOPPED -> R.string.uia_work_control_stopped
    ControlOutcome.PAUSED -> R.string.uia_work_control_paused
    ControlOutcome.RESUMED -> R.string.uia_work_control_resumed
    ControlOutcome.ALREADY_ENDED -> R.string.uia_work_control_ended
    ControlOutcome.UNKNOWN -> R.string.uia_work_control_unknown
}
