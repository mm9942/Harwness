package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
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
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileWorkApproval
import uniffi.harw_mobile_ffi.MobileWorkApprovalDecision as Decision
import uniffi.harw_mobile_ffi.MobileWorkApprovalEffect as Effect
import uniffi.harw_mobile_ffi.MobileWorkApprovalKind as Kind
import uniffi.harw_mobile_ffi.MobileWorkApprovalLocalReason as LocalReason
import uniffi.harw_mobile_ffi.MobileWorkApprovalRequest
import uniffi.harw_mobile_ffi.MobileWorkApprovalState as AnswerState
import uniffi.harw_mobile_ffi.MobileWorkApprovalsCommand as Command
import uniffi.harw_mobile_ffi.MobileWorkApprovalsResult as Outcome
import uniffi.harw_mobile_ffi.MobileWorkApprovalsReview

private const val NoteBytes = 4096

internal val personalUiaApprovalsSlot = PersonalUiaSlot(content = { PersonalUiaApprovals(it) })

/** Nobody reads the note of a denial or of a mere recheck. */
internal fun approvalTakesNote(decision: Decision, effect: Effect?): Boolean =
    decision == Decision.APPROVE && effect != Effect.RECHECK_ONLY

/** An empty note is allowed and is not sent. */
internal fun approvalNoteValid(note: String): Boolean =
    if (note.isBlank()) note.length <= NoteBytes else validOwnerText(note, NoteBytes, multiline = true)

/** One page with the time before its read. It owns the review of its reply. */
private class ApprovalPage(
    val content: Outcome.Page, private val canAnswer: Boolean, val review: MobileWorkApprovalsReview?,
    private val started: Long, private val validFor: ULong,
) {
    val readOnly get() = !canAnswer

    fun remaining(now: Long) = remainingPersonalUiaGrant(started, validFor, now)

    /** The host already withholds this time from every row without an answer. */
    fun answerable(row: MobileWorkApproval, now: Long): Boolean =
        canAnswer && review != null && row.approvalId != null && row.localOnly == null &&
            remainingPersonalUiaGrant(started, row.answerableForMillis, now) > 0L
}

/** The second step for one row on the page. Nothing has been sent. */
private class ApprovalChoice(val index: Int, val row: MobileWorkApproval, val decision: Decision)

/** One answer and what is known about it. It is never sent again. */
private class SentApproval(val request: MobileWorkApprovalRequest, val decision: Decision) {
    /** The reply to the answer is still expected. */
    var sending by mutableStateOf(true)
    /** The outcome is not known yet. */
    var open by mutableStateOf(true)
    var text by mutableStateOf(R.string.uia_approvals_uncertain)
    /** The recorded state, for the time of the decision. */
    var state by mutableStateOf<Outcome.State?>(null)

    fun learn(result: Outcome.State) {
        state = result
        text = result.state.approvalLabel()
        open = result.state == AnswerState.UNKNOWN
    }

    fun recorded() {
        text = when (decision) {
            Decision.APPROVE -> R.string.uia_approvals_state_approved
            Decision.DENY -> R.string.uia_approvals_state_denied
        }
        open = false
    }
}

/** The newest answer, in memory only and without any text of its question. It
 * outlives a visit, because a lost reply often ends the visit too. */
private var sentApproval by mutableStateOf<SentApproval?>(null)

private fun follow(next: SentApproval?) {
    val last = sentApproval
    sentApproval = next
    last?.request?.close()
}

@Composable
private fun sentApprovalOf(access: PersonalUiaAccess): SentApproval? {
    val last = sentApproval
    return last?.takeIf { access.followsApproval(it.request) }
}

private class ApprovalWindow {
    var page by mutableStateOf<ApprovalPage?>(null)
    var choice by mutableStateOf<ApprovalChoice?>(null)
    var note by mutableStateOf("")
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)

    fun back() {
        choice = null
        note = ""
    }

    fun drop() {
        back()
        page?.review?.close()
        page = null
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
    }
}

/** At most one window with at most one request. No saved state, no polling and
 * no automatic retry. An answer is sent once and then only its state is read. */
private class ApprovalSession(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val jobs: CoroutineScope,
    private val latest: () -> PersonalUiaSlotProps,
) {
    var active by mutableStateOf<ApprovalWindow?>(null)
        private set
    /** An older coordinator is noticed only on the first read. */
    var unsupported by mutableStateOf(false)
        private set

    fun open() {
        if (!latest().idle() || !latest().current() || active != null) return
        latest().onProtect()
        val window = ApprovalWindow()
        active = window
        load(window, more = false)
    }

    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }

    private fun ready(window: ApprovalWindow) =
        active === window && window.running == null && latest().current() && latest().idle()

    private fun perform(window: ApprovalWindow, @StringRes failure: Int?, work: suspend CoroutineScope.() -> Unit) {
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

    fun load(window: ApprovalWindow, more: Boolean) {
        if (!ready(window)) return
        val review = if (more) {
            window.page?.review ?: return
        } else {
            // A settled answer has been read by now. An open one stays.
            sentApproval?.takeIf { !it.open && !it.sending && access.followsApproval(it.request) }?.let { follow(null) }
            null
        }
        window.back()
        // The job owns the review now and closes it after the call has returned.
        if (more) window.page = null else window.drop()
        val started = SystemClock.elapsedRealtime()
        perform(window, R.string.uia_management_unavailable) {
            var unused: MobileWorkApprovalsReview? = null
            try {
                val reply = access.approvals(entry, if (more) Command.More else Command.Load, review)
                unused = reply?.review
                reply?.request?.close()
                ensureActive()
                if (active !== window || !latest().current()) return@perform
                val content = reply?.result as? Outcome.Page
                when (val status = reply?.status ?: Status.UNAVAILABLE) {
                    Status.READY -> {
                        if (reply == null || content == null) {
                            window.notice = R.string.uia_management_unavailable
                            return@perform
                        }
                        val page = ApprovalPage(content, reply.canAnswer, reply.review, started, reply.validForMillis)
                        if (page.remaining(SystemClock.elapsedRealtime()) > 0L) {
                            window.page = page
                            unused = null
                        } else {
                            window.notice = R.string.uia_approvals_expired
                        }
                    }
                    Status.REVOKED -> retire(status)
                    Status.REFRESH_REQUIRED -> {
                        if (more) { window.notice = R.string.uia_approvals_expired } else { retire(status) }
                    }
                    else -> window.notice = refusal(status)
                }
            } finally {
                review?.close()
                unused?.close()
            }
        }
    }

    /** Opens the second step. Nothing is sent. */
    fun choose(window: ApprovalWindow, page: ApprovalPage, index: Int, decision: Decision) {
        if (!ready(window) || window.page !== page || !latest().canChange()) return
        val row = page.content.rows.getOrNull(index) ?: return
        if (!page.answerable(row, SystemClock.elapsedRealtime())) return
        window.notice = null
        window.note = ""
        window.choice = ApprovalChoice(index, row, decision)
    }

    /** Sends once. The request is kept before that, so that a lost reply leaves
     * only its state to read. */
    fun send(window: ApprovalWindow, choice: ApprovalChoice) {
        if (!ready(window) || window.choice !== choice || !latest().canChange()) return
        val page = window.page ?: return
        val review = page.review ?: return
        val note = window.note.takeIf { approvalTakesNote(choice.decision, choice.row.effect) && it.isNotBlank() }
        if (note != null && !approvalNoteValid(note)) return
        val index = choice.index.toUInt()
        val request = if (page.answerable(choice.row, SystemClock.elapsedRealtime())) {
            access.approvalRequest(review, index)
        } else {
            null
        }
        if (request == null) {
            window.drop()
            window.notice = R.string.uia_approvals_row_expired
            return
        }
        val sent = SentApproval(request, choice.decision)
        window.back()
        window.page = null
        window.writing = true
        follow(sent)
        perform(window, null) {
            try {
                val reply = access.approvals(entry, Command.Answer(index, choice.decision, note), review)
                reply?.review?.close()
                reply?.request?.close()
                // Without a reply nobody knows whether the answer arrived.
                if (reply == null || reply.request != null) return@perform
                val result = reply.result
                val status = reply.status
                val refused = when (result) {
                    is Outcome.Answered -> {
                        sent.recorded()
                        return@perform
                    }
                    Outcome.Conflict -> R.string.uia_approvals_conflict
                    Outcome.Protected -> R.string.uia_approvals_protected
                    is Outcome.Page, is Outcome.State -> return@perform
                    null -> when (status) {
                        Status.READY, Status.APPLIED, Status.UNCONFIRMED -> return@perform
                        Status.DENIED, Status.UNSUPPORTED -> refusal(status)
                        Status.REVOKED, Status.BUSY, Status.UNAVAILABLE, Status.REFRESH_REQUIRED ->
                            R.string.uia_approvals_not_sent
                    }
                }
                // Every other reply proves that nothing was changed.
                if (sentApproval === sent) follow(null)
                if (active !== window) return@perform
                if (status == Status.REVOKED) { retire(status) } else { window.notice = refused }
            } finally {
                review.close()
                sent.sending = false
            }
        }
    }

    /** Reads the state of the answer. It sends nothing again. */
    fun check(window: ApprovalWindow, sent: SentApproval) {
        if (!ready(window) || sent.sending || !sent.open) return
        window.drop()
        perform(window, R.string.uia_management_unavailable) {
            val reply = access.approvalState(entry, sent.request)
            // The handle of this record stays the only one.
            reply?.request?.takeIf { it !== sent.request }?.close()
            reply?.review?.close()
            val state = reply?.result as? Outcome.State
            if (state != null) sent.learn(state)
            if (active !== window || state != null) return@perform
            window.notice = refusal(reply?.status ?: Status.UNAVAILABLE)
        }
    }

    private fun retire(status: Status) {
        close()
        latest().onRetire(managementNotice(status, null))
    }

    @StringRes
    private fun refusal(status: Status): Int = when (status) {
        Status.DENIED -> R.string.uia_approvals_denied
        Status.UNSUPPORTED -> {
            unsupported = true
            R.string.uia_approvals_unsupported
        }
        Status.REFRESH_REQUIRED -> R.string.uia_approvals_expired
        Status.BUSY, Status.UNAVAILABLE, Status.REVOKED -> managementNotice(status, null)
        Status.READY, Status.APPLIED, Status.UNCONFIRMED -> R.string.uia_management_unavailable
    }
}

/** Shows what background work waits for and answers one question at a time. */
@Composable
private fun PersonalUiaApprovals(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val session = remember(access, entry.slot, entry.reference) { ApprovalSession(access, entry, jobs) { latest } }
    DisposableEffect(session, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = session.active?.writing == true
                session.close()
                if (interrupted) latest.onRetire(R.string.uia_approvals_uncertain)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            session.close()
        }
    }
    if (session.unsupported && session.active == null) return
    OutlinedButton(enabled = props.idle() && session.active == null, onClick = { session.open() }) {
        Text(stringResource(R.string.uia_approvals_title))
    }
    val window = session.active ?: return
    if (props.current()) ApprovalDialog(props, session, window)
}

@Composable
private fun ApprovalDialog(props: PersonalUiaSlotProps, session: ApprovalSession, window: ApprovalWindow) {
    var now by remember(window) { mutableLongStateOf(SystemClock.elapsedRealtime()) }
    // A running step has already taken the page out of the window.
    LaunchedEffect(window, window.page, window.choice) {
        val shown = window.page ?: return@LaunchedEffect
        while (window.page === shown) {
            now = SystemClock.elapsedRealtime()
            val choice = window.choice
            val left = shown.remaining(now)
            // The ID commits to the shown question, so a note may take longer
            // than the list. The row still ends at its own time.
            val ended = if (choice == null) left == 0L else !shown.answerable(choice.row, now)
            if (ended) {
                window.drop()
                window.notice = if (choice == null) R.string.uia_approvals_expired else R.string.uia_approvals_row_expired
                break
            }
            delay(if (choice == null) minOf(1_000L, left) else 1_000L)
        }
    }
    val page = window.page
    val choice = window.choice.takeIf { page != null }
    val sent = sentApprovalOf(props.access)
    val enabled = props.idle() && window.running == null
    fun dismiss() {
        when {
            window.writing -> Unit
            choice != null -> window.back()
            else -> session.close()
        }
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_approvals_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_approvals_sending else R.string.uia_management_check,
                    ))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                if (choice != null) {
                    ApprovalReview(choice, window.note, enabled && props.canChange()) { window.note = it }
                    if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    return@Column
                }
                if (sent != null) SentAnswer(sent, enabled) { session.check(window, sent) }
                if (page != null) {
                    ApprovalRows(page, now, enabled && props.canChange()) { index, decision ->
                        session.choose(window, page, index, decision)
                    }
                    if (!page.readOnly && !props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    if (page.content.more && page.review != null) {
                        OutlinedButton(enabled = enabled, onClick = { session.load(window, more = true) }) {
                            Text(stringResource(R.string.uia_approvals_more))
                        }
                    }
                }
                OutlinedButton(enabled = enabled, onClick = { session.load(window, more = false) }) {
                    Text(stringResource(R.string.uia_approvals_reload))
                }
            }
        },
        confirmButton = {
            if (choice != null) TextButton(
                enabled = enabled && props.canChange() && page?.answerable(choice.row, now) == true &&
                    approvalNoteValid(window.note),
                onClick = { session.send(window, choice) },
            ) {
                Text(stringResource(when (choice.decision) {
                    Decision.APPROVE -> R.string.uia_approvals_send_approve
                    Decision.DENY -> R.string.uia_approvals_send_deny
                }))
            }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = ::dismiss) {
                Text(stringResource(if (choice != null) R.string.common_back else R.string.review_close))
            }
        },
    )
}

@Composable
private fun SentAnswer(sent: SentApproval, enabled: Boolean, onCheck: () -> Unit) {
    Text(
        stringResource(when (sent.decision) {
            Decision.APPROVE -> R.string.uia_approvals_sent_approve
            Decision.DENY -> R.string.uia_approvals_sent_deny
        }),
        style = MaterialTheme.typography.titleSmall,
    )
    Text(stringResource(if (sent.sending) R.string.uia_approvals_sending else sent.text))
    val state = sent.state
    if (state != null && (state.state == AnswerState.APPROVED || state.state == AnswerState.DENIED)) {
        val time = state.decidedAt
        Text(
            if (time == null) stringResource(R.string.uia_approvals_decided_unknown)
            else stringResource(R.string.uia_approvals_decided_at, personalUiaTimestamp(time)),
            style = MaterialTheme.typography.bodySmall,
        )
    }
    if (sent.open && !sent.sending) OutlinedButton(enabled = enabled, onClick = onCheck) {
        Text(stringResource(R.string.uia_approvals_check))
    }
}

/** An unknown number is said as such and never looks like an empty list. */
@Composable
private fun ApprovalRows(page: ApprovalPage, now: Long, enabled: Boolean, onChoose: (Int, Decision) -> Unit) {
    val content = page.content
    val pending = content.pending
    if (content.rows.isEmpty()) Text(stringResource(
        if (content.more || (pending != null && pending > 0u)) R.string.uia_approvals_page_empty
        else R.string.uia_approvals_empty,
    ))
    if (pending == null) {
        Text(stringResource(R.string.uia_approvals_count_unknown))
    } else if (pending > 0u) {
        val count = pending.coerceAtMost(Int.MAX_VALUE.toUInt()).toInt()
        Text(pluralStringResource(R.plurals.uia_approvals_pending, count, count))
    }
    if (page.readOnly) Text(stringResource(R.string.uia_approvals_read_only))
    content.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        ApprovalFacts(row)
        val local = row.localOnly
        if (local != null) {
            Text(stringResource(local.approvalLabel()))
            Text(stringResource(R.string.uia_approvals_local_answer))
        } else if (page.answerable(row, now)) {
            OutlinedButton(enabled = enabled, onClick = { onChoose(index, Decision.APPROVE) }) {
                Text(stringResource(R.string.uia_approvals_approve))
            }
            OutlinedButton(enabled = enabled, onClick = { onChoose(index, Decision.DENY) }) {
                Text(stringResource(R.string.uia_approvals_deny))
            }
        } else if (!page.readOnly) {
            Text(stringResource(R.string.uia_approvals_row_expired))
        }
    }
    HorizontalDivider()
}

/** Everything the approval ID commits to. The question is never shortened. */
@Composable
private fun ApprovalFacts(row: MobileWorkApproval, approving: Boolean = true) {
    val small = MaterialTheme.typography.bodySmall
    Text(
        row.title ?: stringResource(R.string.uia_approvals_untitled),
        style = MaterialTheme.typography.titleSmall,
    )
    Text(stringResource(row.kind.approvalLabel()), style = small)
    Text(row.question)
    Text(
        row.workspace?.let { stringResource(R.string.uia_approvals_workspace, it) }
            ?: stringResource(R.string.uia_approvals_workspace_unknown),
    )
    Text(
        row.scope?.let { stringResource(R.string.uia_approvals_scope, it) }
            ?: stringResource(R.string.uia_approvals_scope_unknown),
    )
    // What becomes of a note belongs only to an approval.
    if (approving) Text(stringResource(row.effect.approvalLabel()))
    Text(stringResource(R.string.uia_approvals_created, personalUiaTimestamp(row.createdAt)), style = small)
    val expires = row.expiresAt
    Text(
        if (expires == null) stringResource(R.string.uia_approvals_expires_unknown)
        else stringResource(R.string.uia_approvals_expires, personalUiaTimestamp(expires)),
        style = small,
    )
    row.approvalId?.let {
        Text(stringResource(R.string.uia_approvals_id, it), style = small, fontFamily = FontFamily.Monospace)
    }
}

/** The same question again with the effect of this decision, before its button. */
@Composable
private fun ApprovalReview(choice: ApprovalChoice, note: String, enabled: Boolean, onNote: (String) -> Unit) {
    ApprovalFacts(choice.row, approving = choice.decision == Decision.APPROVE)
    HorizontalDivider()
    Text(
        stringResource(when (choice.decision) {
            Decision.APPROVE -> R.string.uia_approvals_approve_effect
            Decision.DENY -> R.string.uia_approvals_deny_effect
        }),
        style = MaterialTheme.typography.titleSmall,
    )
    if (!approvalTakesNote(choice.decision, choice.row.effect)) return
    val valid = approvalNoteValid(note)
    OutlinedTextField(
        value = note, onValueChange = onNote, modifier = Modifier.fillMaxWidth(), enabled = enabled,
        label = { Text(stringResource(R.string.uia_approvals_note)) },
        isError = !valid, minLines = 2, maxLines = 8,
        supportingText = {
            Text(stringResource(if (valid) R.string.uia_approvals_note_hint else R.string.uia_approvals_note_invalid))
        },
    )
}

private fun Kind.approvalLabel(): Int = when (this) {
    Kind.QUESTION -> R.string.uia_approvals_kind_question
    Kind.APPROVAL -> R.string.uia_approvals_kind_approval
}

private fun Effect?.approvalLabel(): Int = when (this) {
    Effect.NOTE_TO_WORKERS -> R.string.uia_approvals_effect_note
    Effect.RECHECK_ONLY -> R.string.uia_approvals_effect_recheck
    null -> R.string.uia_approvals_effect_unknown
}

private fun LocalReason.approvalLabel(): Int = when (this) {
    LocalReason.QUESTION_INCOMPLETE -> R.string.uia_approvals_local_incomplete
    LocalReason.QUESTION_TOO_LONG -> R.string.uia_approvals_local_too_long
    LocalReason.LAUNCH_UNBOUND -> R.string.uia_approvals_local_unbound
    LocalReason.EXPIRED -> R.string.uia_approvals_local_expired
}

private fun AnswerState.approvalLabel(): Int = when (this) {
    AnswerState.PENDING -> R.string.uia_approvals_state_pending
    AnswerState.APPROVED -> R.string.uia_approvals_state_approved
    AnswerState.DENIED -> R.string.uia_approvals_state_denied
    AnswerState.CLOSED -> R.string.uia_approvals_state_closed
    AnswerState.UNKNOWN -> R.string.uia_approvals_state_unknown
}
