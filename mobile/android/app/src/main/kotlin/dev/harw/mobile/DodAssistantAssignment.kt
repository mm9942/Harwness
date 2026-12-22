package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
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
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.time.DateTimeException
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileDefenseAssignment as Assignment
import uniffi.harw_mobile_ffi.MobileDefenseChange as Change
import uniffi.harw_mobile_ffi.MobileDefenseCommand as Command
import uniffi.harw_mobile_ffi.MobileDefenseDuty as Duty
import uniffi.harw_mobile_ffi.MobileDefenseHumanAction as HumanAction
import uniffi.harw_mobile_ffi.MobileDefenseLimits as Limits
import uniffi.harw_mobile_ffi.MobileDefensePage as Response
import uniffi.harw_mobile_ffi.MobileDefenseProcessor as Processor
import uniffi.harw_mobile_ffi.MobileDefenseQuiet as Quiet
import uniffi.harw_mobile_ffi.MobileDefenseResult as Outcome
import uniffi.harw_mobile_ffi.MobileDefenseReview
import uniffi.harw_mobile_ffi.MobileDefenseScope as Scope
import uniffi.harw_mobile_ffi.MobileDefenseSeverity as Severity
import uniffi.harw_mobile_ffi.MobileDefenseTerms as Terms
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobilePersonalUiaChoice
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

private const val SCOPE_ROWS = 16
private const val MAX_ASSIGNMENTS = 16
private const val MINUTE = 60u
private const val DAY = 86_400u
private const val MAX_DAYS = 3_650u

/** When a change ends. Until revoked is always the first choice, never a preselected date. */
internal enum class DefenseEnd { UntilRevoked, Week, Month, Quarter, Own, Retention }

/** Null seconds last until revoked, or as long as the assignment. */
internal class DefenseLifetime(val seconds: UInt?)

/** Null while the entry is unfinished. */
internal fun defenseEnd(choice: DefenseEnd, ownDays: String, retention: UInt?): DefenseLifetime? = when (choice) {
    DefenseEnd.UntilRevoked -> DefenseLifetime(null)
    DefenseEnd.Week -> DefenseLifetime(7u * DAY)
    DefenseEnd.Month -> DefenseLifetime(30u * DAY)
    DefenseEnd.Quarter -> DefenseLifetime(90u * DAY)
    DefenseEnd.Own -> defenseSeconds(ownDays, DAY, DAY..MAX_DAYS * DAY)?.let { DefenseLifetime(it) }
    DefenseEnd.Retention -> retention?.let { DefenseLifetime(it) }
}

/** A whole number in [unit] seconds within the range the host accepts. */
internal fun defenseSeconds(text: String, unit: UInt, allowed: UIntRange): UInt? {
    val seconds = (text.trim().toUIntOrNull() ?: return null).toULong() * unit.toULong()
    return if (seconds in allowed.first.toULong()..allowed.last.toULong()) seconds.toUInt() else null
}

/** Minutes after midnight for an exact HH:MM. */
internal fun defenseMinute(text: String): UShort? {
    val match = Regex("([01][0-9]|2[0-3]):([0-5][0-9])").matchEntire(text.trim()) ?: return null
    return (match.groupValues[1].toInt() * 60 + match.groupValues[2].toInt()).toUShort()
}

internal fun defenseTermsValid(scope: Scope, limits: Limits): Boolean {
    val names = listOf(scope.rules, scope.classes, scope.sources)
    val quiet = limits.quiet
    return (scope.rules.isNotEmpty() || scope.classes.isNotEmpty()) &&
        names.all { it.size <= SCOPE_ROWS && it.distinct().size == it.size } &&
        limits.cadenceSecs in MINUTE..DAY && limits.maxRuns.toInt() in 1..288 &&
        limits.concurrency.toInt() in 1..4 && limits.minIntervalSecs <= DAY &&
        limits.retainSecs != 0u && (quiet == null || quiet.fromMinute != quiet.untilMinute)
}

/** Learning must end within the agreed retention. A limited assignment is compared on the host. */
internal fun defenseLearnsTooLong(row: Assignment, duties: Set<Duty>, lifetime: UInt?): Boolean {
    val keep = row.limits?.retainSecs?.takeIf { Duty.LEARN in duties } ?: return false
    return if (lifetime == null) row.expiresAt == null else lifetime > keep
}

/** An older assignment without stored limits cannot carry these. */
internal fun defenseNeedsLimits(duty: Duty): Boolean = when (duty) {
    Duty.NOTIFY, Duty.CORRELATE, Duty.DIAGNOSE, Duty.CHAT_EVIDENCE, Duty.CUSTODY -> true
    Duty.ORIENT, Duty.RECOMMEND, Duty.ANALYZE, Duty.RECOVER, Duty.LEARN -> false
}

/** Text for an answer without a page. After a confirmation only a clear refusal counts as one. */
internal fun defenseNotice(status: Status, writing: Boolean): Int = if (writing) {
    when (status) {
        Status.DENIED, Status.UNSUPPORTED -> R.string.uia_defense_refused
        Status.BUSY, Status.REFRESH_REQUIRED -> managementNotice(status, null)
        else -> R.string.uia_management_unconfirmed
    }
} else {
    when (status) {
        Status.DENIED, Status.UNSUPPORTED -> R.string.uia_defense_not_offered
        Status.REVOKED -> R.string.uia_defense_not_shared
        Status.UNCONFIRMED -> R.string.uia_management_unconfirmed
        else -> managementNotice(status, null)
    }
}

internal fun defenseDutyLabel(duty: Duty): Int = when (duty) {
    Duty.ORIENT -> R.string.uia_defense_duty_orient
    Duty.RECOMMEND -> R.string.uia_defense_duty_recommend
    Duty.ANALYZE -> R.string.uia_defense_duty_analyze
    Duty.RECOVER -> R.string.uia_defense_duty_recover
    Duty.LEARN -> R.string.uia_defense_duty_learn
    Duty.NOTIFY -> R.string.uia_defense_duty_notify
    Duty.CORRELATE -> R.string.uia_defense_duty_correlate
    Duty.DIAGNOSE -> R.string.uia_defense_duty_diagnose
    Duty.CHAT_EVIDENCE -> R.string.uia_defense_duty_chat_evidence
    Duty.CUSTODY -> R.string.uia_defense_duty_custody
}

internal fun defenseDutyDetail(duty: Duty): Int = when (duty) {
    Duty.ORIENT -> R.string.uia_defense_duty_orient_detail
    Duty.RECOMMEND -> R.string.uia_defense_duty_recommend_detail
    Duty.ANALYZE -> R.string.uia_defense_duty_analyze_detail
    Duty.RECOVER -> R.string.uia_defense_duty_recover_detail
    Duty.LEARN -> R.string.uia_defense_duty_learn_detail
    Duty.NOTIFY -> R.string.uia_defense_duty_notify_detail
    Duty.CORRELATE -> R.string.uia_defense_duty_correlate_detail
    Duty.DIAGNOSE -> R.string.uia_defense_duty_diagnose_detail
    Duty.CHAT_EVIDENCE -> R.string.uia_defense_duty_chat_evidence_detail
    Duty.CUSTODY -> R.string.uia_defense_duty_custody_detail
}

internal fun defenseSeverityLabel(severity: Severity): Int = when (severity) {
    Severity.INFO -> R.string.uia_defense_severity_info
    Severity.LOW -> R.string.uia_defense_severity_low
    Severity.MEDIUM -> R.string.uia_defense_severity_medium
    Severity.HIGH -> R.string.uia_defense_severity_high
    Severity.CRITICAL -> R.string.uia_defense_severity_critical
}

internal fun defenseHumanLabel(action: HumanAction): Int = when (action) {
    HumanAction.ANSWER_TICKETS -> R.string.uia_defense_human_answer
    HumanAction.ENFORCE -> R.string.uia_defense_human_enforce
    HumanAction.SIGN -> R.string.uia_defense_human_sign
}

private fun clock(minute: UShort): String =
    "%02d:%02d".format(java.util.Locale.ROOT, minute.toInt() / 60, minute.toInt() % 60)

/** The largest unit that keeps a stored value exact. */
private fun unitOf(seconds: UInt, preferred: UInt): UInt = if (seconds % preferred == 0u) preferred else 1u

/** Keeps the local entries of one form. Nothing here reaches the host before a fresh read. */
private class TermsDraft(val row: Assignment?) {
    private val start = row?.limits ?: Limits(
        cadenceSecs = 3_600u, maxRuns = 24u.toUShort(), maxTokens = 0u, concurrency = 1u.toUByte(), quiet = null,
        minIntervalSecs = 3_600u, severityFloor = Severity.MEDIUM, retainSecs = null,
    )
    val cadenceUnit = unitOf(start.cadenceSecs, MINUTE)
    val intervalUnit = unitOf(start.minIntervalSecs, MINUTE)
    val retentionUnit = unitOf(start.retainSecs ?: DAY, DAY)
    val zone: String = start.quiet?.timeZone ?: ZoneId.systemDefault().id

    var rules by mutableStateOf(row?.scope?.rules.orEmpty())
    var classes by mutableStateOf(row?.scope?.classes.orEmpty())
    var sources by mutableStateOf(row?.scope?.sources.orEmpty())
    var cadence by mutableStateOf((start.cadenceSecs / cadenceUnit).toString())
    var runs by mutableStateOf(start.maxRuns.toString())
    var tokens by mutableStateOf(start.maxTokens.toString())
    var parallel by mutableStateOf(start.concurrency.toString())
    var interval by mutableStateOf((start.minIntervalSecs / intervalUnit).toString())
    var severity by mutableStateOf(start.severityFloor)
    var quiet by mutableStateOf(start.quiet != null)
    var quietFrom by mutableStateOf(start.quiet?.let { clock(it.fromMinute) } ?: "22:00")
    var quietUntil by mutableStateOf(start.quiet?.let { clock(it.untilMinute) } ?: "07:00")
    var hostRetention by mutableStateOf(start.retainSecs == null)
    var retention by mutableStateOf(((start.retainSecs ?: (30u * DAY)) / retentionUnit).toString())
    var processor by mutableStateOf(row?.processor)
    var end by mutableStateOf(DefenseEnd.UntilRevoked)
    var ownDays by mutableStateOf("")

    fun scope() = Scope(rules, classes, sources)

    fun retentionSeconds() = defenseSeconds(retention, retentionUnit, 1u..MAX_DAYS * DAY)

    /** Null while any entry is unfinished. */
    fun limits(): Limits? {
        val quietHours = if (!quiet) null else Quiet(
            zone, defenseMinute(quietFrom) ?: return null, defenseMinute(quietUntil) ?: return null,
        )
        return Limits(
            cadenceSecs = defenseSeconds(cadence, cadenceUnit, MINUTE..DAY) ?: return null,
            maxRuns = (defenseSeconds(runs, 1u, 1u..288u) ?: return null).toUShort(),
            maxTokens = tokens.trim().toUIntOrNull() ?: return null,
            concurrency = (defenseSeconds(parallel, 1u, 1u..4u) ?: return null).toUByte(),
            quiet = quietHours,
            minIntervalSecs = defenseSeconds(interval, intervalUnit, 0u..DAY) ?: return null,
            severityFloor = severity,
            retainSecs = if (hostRetention) null else retentionSeconds() ?: return null,
        )
    }

    fun ready(): Boolean = limits()?.let { defenseTermsValid(scope(), it) } == true && defenseEnd(end, ownDays, null) != null

    /** The names and the model must still be offered. Null means that the server has changed. */
    fun command(view: Outcome.View, replace: UInt?): Command? {
        val limits = limits() ?: return null
        val lifetime = defenseEnd(end, ownDays, null) ?: return null
        val scope = scope()
        val kept = row?.scope
        val known = (view.rules + kept?.rules.orEmpty()).containsAll(scope.rules) &&
            (view.classes + kept?.classes.orEmpty()).containsAll(scope.classes) &&
            (view.sources + kept?.sources.orEmpty()).containsAll(scope.sources)
        if (!known) return null
        val chosen = processor?.takeIf { limits.maxTokens > 0u }
        val index = chosen?.let { view.processors.indexOf(it) }
        if (index == -1) return null
        return Command.PreviewAssign(replace, Terms(scope, limits, index?.toUInt(), lifetime.seconds))
    }
}

private class DutiesDraft(val row: Assignment) {
    var duties by mutableStateOf(row.grant?.duties.orEmpty().toSet())
    var end by mutableStateOf(DefenseEnd.UntilRevoked)
    var ownDays by mutableStateOf("")

    val retention get() = row.limits?.retainSecs?.takeIf { Duty.LEARN in duties }

    fun tooLong() = defenseEnd(end, ownDays, retention)?.let { defenseLearnsTooLong(row, duties, it.seconds) } == true

    fun ready() = defenseEnd(end, ownDays, retention) != null && !tooLong()

    fun command(index: UInt): Command? {
        val lifetime = defenseEnd(end, ownDays, retention) ?: return null
        return Command.PreviewGrant(index, Duty.entries.filter { it in duties }, lifetime.seconds)
    }
}

/** Device grant and sharing behind one page. Only compared, never shown. */
private data class DefenseBasis(val grant: ULong, val sharing: ULong)

/** Null if the answer does not name both. Such a page can never carry a change. */
private fun defenseBasis(page: Response?): DefenseBasis? {
    return DefenseBasis(page?.grantRevision ?: return null, page?.sharingRevision ?: return null)
}

/** One preview with its own end. */
private class DefensePreview(val change: Change, val row: Assignment?, private val response: Response, private val started: Long) {
    val review: MobileDefenseReview? get() = response.review
    fun remaining() = remainingPersonalUiaGrant(started, response.validForMillis, SystemClock.elapsedRealtime())
    fun close() { response.review?.close() }
}

/** A visit opened only for this dialog. It never joins the saved selections or recovery. */
private class DefenseVisit(val access: PersonalUiaAccess, val entry: PersonalUiaEntry, val name: String) {
    fun close() {
        try {
            access.retire()
        } finally {
            entry.reference.close()
        }
    }
}

/** Owns the one visit of the dialog, its page and the job that uses them. */
private class DefenseSession {
    var visit by mutableStateOf<DefenseVisit?>(null)
        private set
    var view by mutableStateOf<Outcome.View?>(null)
        private set
    /** What [view] and every draft made from it were read under. */
    private var basis: DefenseBasis? = null
    var terms by mutableStateOf<TermsDraft?>(null)
    var duties by mutableStateOf<DutiesDraft?>(null)
    var preview by mutableStateOf<DefensePreview?>(null)
        private set
    /** Answer of a confirmation, or a refusal without any change. */
    var outcome by mutableStateOf<Outcome?>(null)
        private set
    /** New terms were just saved, so the duties are the next step. */
    var assigned by mutableStateOf<Assignment?>(null)
        private set
    var notice by mutableStateOf<Int?>(null)
    /** Only needed for the command that enables the function on the server. */
    var instance by mutableStateOf<String?>(null)
        private set
    var discard by mutableStateOf(false)
    var writing by mutableStateOf(false)
        private set
    private var running by mutableStateOf<Job?>(null)
    val busy get() = running != null

    fun closePreview() {
        val closing = preview
        preview = null
        closing?.close()
    }

    fun closeForms() {
        terms = null
        duties = null
        discard = false
    }

    /** Back to the list of assistants. */
    fun closeVisit() {
        closePreview()
        closeForms()
        view = null
        basis = null
        outcome = null
        assigned = null
        val closing = visit
        visit = null
        closing?.close()
    }

    fun cancel() {
        val job = running
        running = null
        job?.cancel()
    }

    fun clear() {
        cancel()
        writing = false
        notice = null
        instance = null
        closeVisit()
    }

    /** One action at a time. A cancelled action touches nothing afterwards. */
    fun launch(scope: CoroutineScope, write: Boolean = false, action: suspend () -> Unit) {
        if (busy) return
        notice = null
        writing = write
        scope.launch(start = CoroutineStart.UNDISPATCHED) {
            val own = currentCoroutineContext().job
            running = own
            try {
                action()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (running === own) {
                    notice = if (write) R.string.uia_management_unconfirmed else R.string.uia_management_unavailable
                }
            } finally {
                if (running === own) {
                    running = null
                    writing = false
                }
            }
        }
    }

    suspend fun open(
        connection: HarwConnection, source: PersonalUiaSource, choice: MobilePersonalUiaChoice,
        current: () -> Boolean, listed: () -> Boolean, onProtect: () -> Unit,
    ) {
        val job = currentCoroutineContext().job
        instance = choice.instanceId
        val free = connection.canSelectPersonalUia(source)
        job.ensureActive()
        // The handle of the row is valid only while its list is current.
        if (!current() || !listed()) {
            notice = R.string.uia_management_unavailable
            return
        }
        if (!free) {
            notice = R.string.personal_uia_settings_pending
            return
        }
        onProtect()
        // A cancelled opening reports nothing and only releases what it received.
        fun fail(text: Int) {
            if (job.isActive) notice = text
        }
        val access = try {
            connection.openPersonalUiaVisit(source, choice)
        } catch (_: MobileException.Revoked) {
            return fail(managementNotice(Status.REVOKED, null))
        } catch (_: MobileException.Denied) {
            return fail(managementNotice(Status.DENIED, null))
        } catch (_: MobileException.Busy) {
            return fail(managementNotice(Status.BUSY, null))
        } ?: return fail(R.string.uia_management_unavailable)
        var reference: MobilePersonalUiaSelection? = null
        var kept = false
        try {
            reference = access.reference()
            val scope = connection.state.value.personalUiaReceiptScope()
            if (reference == null || scope == null || !job.isActive || !current()) {
                return fail(R.string.uia_management_unavailable)
            }
            // Held before the next suspension, so every way out can release it.
            visit = DefenseVisit(
                access, PersonalUiaEntry(scope, reference, source = source, verifiedName = choice.displayName),
                choice.displayName,
            )
            kept = true
        } finally {
            if (!kept) {
                access.retire()
                reference?.close()
            }
        }
        refresh()
    }

    /** One exchange. Null if the answer no longer belongs to this visit. */
    private suspend fun call(owner: DefenseVisit, command: Command, review: MobileDefenseReview?): Response? {
        val job = currentCoroutineContext().job
        val reply = owner.access.defense(owner.entry, command, review)
        if (job.isActive && visit === owner) return reply
        reply?.review?.close()
        job.ensureActive()
        return null
    }

    /** Shows the current state. Its review is not kept, because every change reads again. */
    suspend fun refresh() {
        val owner = visit ?: return
        closePreview()
        closeForms()
        view = null
        basis = null
        outcome = null
        assigned = null
        val reply = call(owner, Command.Inspect, null)
        reply?.review?.close()
        val shown = reply?.result as? Outcome.View
        if (reply?.status == Status.READY && shown != null) {
            basis = defenseBasis(reply)
            view = shown
            return
        }
        val status = reply?.status?.takeIf { it != Status.READY } ?: Status.UNAVAILABLE
        closeVisit()
        notice = defenseNotice(status, false)
    }

    /** Fresh read, then the preview of exactly one change against the unchanged row, grant and sharing. */
    suspend fun check(row: Assignment?, command: (Outcome.View, UInt?) -> Command?) {
        val owner = visit ?: return
        closePreview()
        outcome = null
        val fresh = call(owner, Command.Inspect, null)
        val review = fresh?.review
        try {
            val shown = fresh?.result as? Outcome.View
            if (fresh?.status != Status.READY || shown == null) {
                val status = fresh?.status?.takeIf { it != Status.READY } ?: Status.UNAVAILABLE
                notice = defenseNotice(status, false)
                return
            }
            // A grant or sharing replaced since the form was opened is never adopted silently.
            val read = defenseBasis(fresh)
            if (read == null || read != basis) {
                notice = R.string.uia_defense_conflict
                return
            }
            val matches = shown.assignments.withIndex().filter { it.value.reference == row?.reference }
            val same = matches.singleOrNull()?.takeIf { it.value.revision == row?.revision }
            val next = if (row != null && same == null) null else command(shown, same?.index?.toUInt())
            if (next == null || review == null) {
                notice = R.string.uia_defense_conflict
                return
            }
            val started = SystemClock.elapsedRealtime()
            val reply = call(owner, next, review) ?: run {
                notice = R.string.uia_management_unavailable
                return
            }
            val result = reply.result
            if (reply.status == Status.READY && result is Outcome.Review && reply.review != null) {
                val shownNext = DefensePreview(result.change, row, reply, started)
                if (shownNext.remaining() > 0L) {
                    preview = shownNext
                } else {
                    shownNext.close()
                    notice = R.string.uia_defense_expired
                }
                return
            }
            reply.review?.close()
            when {
                reply.status == Status.READY && result != null -> outcome = result
                reply.status == Status.DENIED -> notice = R.string.uia_defense_refused
                else -> notice = defenseNotice(reply.status.takeIf { it != Status.READY } ?: Status.UNAVAILABLE, false)
            }
        } finally {
            review?.close()
        }
    }

    /** Sent once. The review is consumed even if the answer is lost. */
    suspend fun confirm(expected: DefensePreview) {
        val owner = visit ?: return
        val review = expected.review ?: return
        preview = null
        closeForms()
        view = null
        basis = null
        outcome = null
        assigned = null
        try {
            val reply = call(owner, Command.Confirm, review)
            reply?.review?.close()
            val result = reply?.result
            if (reply?.status == Status.READY && result != null) {
                outcome = result
                assigned = (result as? Outcome.Applied)?.assignment?.takeIf { expected.change is Change.Assign }
            } else {
                notice = defenseNotice(reply?.status?.takeIf { it != Status.READY } ?: Status.UNCONFIRMED, true)
            }
        } finally {
            expected.close()
        }
    }
}

private val assignmentDialog = DialogProperties(
    securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false,
)

/** Which assistant accompanies the security findings of the connected server. Opening this neither
 * selects an assistant nor touches an open conversation. */
@Composable
internal fun DodAssistantAssignmentDialog(connection: HarwConnection, onProtect: () -> Unit, onClose: () -> Unit) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val state by connection.state.collectAsState()
    val source = personalUiaSource(state)
    val session = remember(connection, source) { DefenseSession() }
    // Survives a changed source, so that an interrupted confirmation is never lost silently.
    var interrupted by remember(connection) { mutableStateOf(false) }
    var revision by remember(connection, source) { mutableIntStateOf(0) }
    val rows = remember(lifecycle, connection, source, revision) { PersonalUiaDirectoryRows<CloudUiaRows>() }
    if (source != null) LaunchedEffect(rows) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            rows.show({ connection.cloudUiaRows(source)?.let { listOf(it) } }, { it.close() })
        }
    }
    fun current() = source != null && lifecycle.currentState == Lifecycle.State.RESUMED &&
        connection.personalUiaSourceCurrent(source)

    DisposableEffect(session, lifecycle) {
        fun release() {
            if (session.writing) interrupted = true
            session.clear()
        }
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) release() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            release()
        }
    }

    val preview = session.preview
    var remaining by remember(preview) { mutableLongStateOf(preview?.remaining() ?: 0L) }
    LaunchedEffect(preview) {
        if (preview == null) return@LaunchedEffect
        while (session.preview === preview) {
            remaining = preview.remaining()
            if (remaining <= 0L) {
                session.closePreview()
                session.notice = R.string.uia_defense_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }

    fun act(write: Boolean = false, action: suspend () -> Unit) {
        if (session.busy || !current()) return
        interrupted = false
        session.launch(jobs, write, action)
    }

    fun dismiss() {
        when {
            session.writing -> return
            session.busy -> session.cancel()
            session.discard -> session.discard = false
            session.preview != null -> session.closePreview()
            session.terms != null || session.duties != null -> session.discard = true
            session.visit != null -> {
                session.closeVisit()
                session.notice = null
            }
            else -> onClose()
        }
    }

    val terms = session.terms
    val duties = session.duties
    val view = session.view
    val outcome = session.outcome
    // Compose dialogs install their own saveable registry. No entry of this form is ever saved.
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        AlertDialog(
            properties = assignmentDialog,
            onDismissRequest = ::dismiss,
            title = { Text(stringResource(R.string.uia_defense_title)) },
            text = {
                CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                    key(preview, terms, duties, session.visit) {
                        Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            if (interrupted) Text(stringResource(R.string.uia_management_unconfirmed))
                            session.visit?.let {
                                Text(it.name, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleMedium)
                            }
                            session.notice?.let { Text(stringResource(it)) }
                            val instance = session.instance
                            if (session.notice == R.string.uia_defense_not_shared && source != null && instance != null) {
                                Text(stringResource(R.string.uia_defense_not_shared_steps))
                                ShareCommand(source, instance)
                            }
                            when {
                                source == null -> Text(stringResource(R.string.personal_uia_requires_onion))
                                session.busy -> Text(stringResource(
                                    if (session.writing) R.string.uia_notes_writing else R.string.uia_management_check,
                                ))
                                session.discard -> Text(stringResource(R.string.uia_defense_discard))
                                preview != null -> {
                                    Text(stringResource(R.string.uia_defense_preview, session.visit?.name.orEmpty()))
                                    ChangeFacts(preview.change, preview.row)
                                    Text(stringResource(R.string.uia_notes_lifetime, ((remaining + 999L) / 1_000L).toString()))
                                }
                                else -> {
                                    outcome?.let { OutcomeText(it) }
                                    when {
                                        view != null && terms != null -> TermsForm(terms, view)
                                        view != null && duties != null -> DutiesForm(duties)
                                        view != null && outcome == null -> Overview(
                                            view, source, session.instance,
                                            onTerms = { row ->
                                                session.notice = null
                                                session.terms = TermsDraft(row)
                                            },
                                            onDuties = { row ->
                                                session.notice = null
                                                session.duties = DutiesDraft(row)
                                            },
                                            onWithdraw = { row ->
                                                act { session.check(row) { _, index -> index?.let { Command.PreviewRevoke(it) } } }
                                            },
                                            onEnd = { row ->
                                                act { session.check(row) { _, index -> index?.let { Command.PreviewUnassign(it) } } }
                                            },
                                        )
                                        session.visit == null -> AssistantChoices(rows) { list, choice ->
                                            act {
                                                session.open(connection, source, choice, ::current, { rows.contains(list) }, onProtect)
                                            }
                                        }
                                        else -> Unit
                                    }
                                }
                            }
                        }
                    }
                }
            },
            confirmButton = {
                when {
                    source == null || session.busy -> Unit
                    session.discard -> TextButton(onClick = {
                        session.closeForms()
                        session.notice = null
                    }) { Text(stringResource(R.string.uia_notes_discard)) }
                    preview != null -> Button(enabled = remaining > 0L, onClick = {
                        if (session.preview === preview && preview.remaining() > 0L) {
                            act(write = true) { session.confirm(preview) }
                        }
                    }) { Text(stringResource(R.string.uia_defense_confirm)) }
                    terms != null && view != null -> Button(enabled = terms.ready(), onClick = {
                        act { session.check(terms.row) { fresh, index -> terms.command(fresh, index) } }
                    }) { Text(stringResource(R.string.uia_defense_check)) }
                    duties != null && view != null -> Button(enabled = duties.ready(), onClick = {
                        act { session.check(duties.row) { _, index -> index?.let(duties::command) } }
                    }) { Text(stringResource(R.string.uia_defense_check)) }
                    session.visit != null -> {
                        val assigned = session.assigned
                        TextButton(onClick = {
                            act {
                                session.refresh()
                                // Duties always start from a fresh read of the saved terms.
                                val row = session.view?.takeIf { it.writable }?.assignments
                                    ?.singleOrNull { it.reference == assigned?.reference && it.revision == assigned?.revision }
                                if (row != null) session.duties = DutiesDraft(row)
                            }
                        }) {
                            Text(stringResource(if (assigned != null) R.string.uia_defense_choose_duties else R.string.owner_refresh))
                        }
                    }
                    else -> TextButton(enabled = !rows.loading, onClick = {
                        interrupted = false
                        session.notice = null
                        revision++
                    }) { Text(stringResource(R.string.owner_refresh)) }
                }
            },
            dismissButton = {
                val back = session.busy || session.discard || session.visit != null
                TextButton(enabled = !session.writing, onClick = ::dismiss) {
                    Text(stringResource(if (back) R.string.common_back else R.string.review_close))
                }
            },
        )
    }
}

@Composable
private fun AssistantChoices(rows: PersonalUiaDirectoryRows<CloudUiaRows>, onChoose: (CloudUiaRows, MobilePersonalUiaChoice) -> Unit) {
    val list = rows.entries?.firstOrNull()
    when {
        rows.loading -> Text(stringResource(R.string.personal_uia_directory_loading))
        list == null -> Text(stringResource(R.string.personal_uia_directory_server_failed))
        list.choices.isEmpty() -> Text(stringResource(R.string.personal_uia_directory_server_empty))
        else -> {
            Text(stringResource(R.string.uia_defense_choose))
            val ordinals = personalUiaNameOrdinals(list.choices.map { it.displayName }, list.choices.map { it.instanceId })
            list.choices.forEachIndexed { index, choice ->
                OutlinedButton(onClick = { onChoose(list, choice) }, modifier = Modifier.fillMaxWidth()) {
                    Column {
                        PersonalUiaChoiceText(choice.displayName, ordinals[index])
                        if (choice === list.chosen) {
                            Text(stringResource(R.string.uia_defense_chosen_now), style = MaterialTheme.typography.labelMedium)
                        }
                    }
                }
            }
        }
    }
}

/** Runs on the server only. It is shown and never executed here. */
@Composable
private fun ShareCommand(source: PersonalUiaSource, instance: String) {
    SelectionContainer {
        Text(
            stringResource(R.string.uia_defense_command, source.deviceNodeId, instance),
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun Fact(label: Int, value: String) {
    DodFactRow(stringResource(label), value)
}

@Composable
private fun SectionHeading(text: String) {
    Text(text, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleSmall)
}

/** A known rule in plain words. The raw name stays visible, because it is what a choice sends. */
@Composable
private fun ruleText(name: String): String {
    val raw = dodVisibleText(name)
    return dodRuleTitle(name)?.let { stringResource(it) + " ($raw)" } ?: raw
}

@Composable
private fun endText(expiresAt: String?): String {
    if (expiresAt == null) return stringResource(R.string.uia_defense_until_revoked)
    return try {
        Instant.parse(expiresAt).atZone(ZoneId.systemDefault())
            .format(DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.LONG))
    } catch (_: DateTimeException) {
        expiresAt
    }
}

@Composable
private fun spanText(seconds: UInt): String = when {
    seconds != 0u && seconds % DAY == 0u -> stringResource(R.string.uia_defense_days, (seconds / DAY).toString())
    seconds != 0u && seconds % MINUTE == 0u -> stringResource(R.string.uia_defense_minutes, (seconds / MINUTE).toString())
    else -> stringResource(R.string.uia_defense_seconds, seconds.toString())
}

@Composable
private fun processorText(processor: Processor?): String = if (processor == null) {
    stringResource(R.string.uia_defense_processor_local)
} else {
    stringResource(R.string.uia_defense_processor_value, processor.route, processor.model, processor.destination)
}

@Composable
private fun ScopeFacts(scope: Scope) {
    if (scope.rules.isNotEmpty()) Fact(R.string.uia_defense_rules, scope.rules.map { ruleText(it) }.joinToString())
    if (scope.classes.isNotEmpty()) Fact(R.string.uia_defense_classes, scope.classes.joinToString())
    Fact(
        R.string.uia_defense_sources,
        if (scope.sources.isEmpty()) stringResource(R.string.uia_defense_sources_all) else scope.sources.joinToString(),
    )
}

@Composable
private fun LimitFacts(limits: Limits) {
    Fact(R.string.uia_defense_cadence, spanText(limits.cadenceSecs))
    Fact(R.string.uia_defense_runs, limits.maxRuns.toString())
    Fact(
        R.string.uia_defense_tokens,
        if (limits.maxTokens == 0u) stringResource(R.string.uia_defense_tokens_none) else limits.maxTokens.toString(),
    )
    Fact(R.string.uia_defense_parallel, limits.concurrency.toString())
    Fact(R.string.uia_defense_interval, spanText(limits.minIntervalSecs))
    Fact(R.string.uia_defense_severity, stringResource(defenseSeverityLabel(limits.severityFloor)))
    val quiet = limits.quiet
    Fact(
        R.string.uia_defense_quiet,
        if (quiet == null) stringResource(R.string.uia_defense_quiet_none) else {
            stringResource(R.string.uia_defense_quiet_value, clock(quiet.fromMinute), clock(quiet.untilMinute), quiet.timeZone)
        },
    )
    val retention = limits.retainSecs
    Fact(
        R.string.uia_defense_retention,
        if (retention == null) stringResource(R.string.uia_defense_retention_host) else spanText(retention),
    )
}

@Composable
private fun DutyFacts(duties: List<Duty>) {
    if (duties.isEmpty()) Text(stringResource(R.string.uia_defense_observe_only))
    duties.forEach { duty ->
        Fact(defenseDutyLabel(duty), stringResource(defenseDutyDetail(duty)))
    }
}

@Composable
private fun AssignmentFacts(row: Assignment) {
    ScopeFacts(row.scope)
    val limits = row.limits
    if (limits == null) Text(stringResource(R.string.uia_defense_older_terms)) else LimitFacts(limits)
    Fact(R.string.uia_defense_processor, processorText(row.processor))
    Fact(R.string.uia_defense_end, endText(row.expiresAt))
    val grant = row.grant
    if (grant == null) Text(stringResource(R.string.uia_defense_no_grant)) else {
        SectionHeading(stringResource(R.string.uia_defense_effective))
        DutyFacts(grant.duties)
        Fact(R.string.uia_defense_end, endText(grant.expiresAt))
    }
}

@Composable
private fun Overview(
    view: Outcome.View, source: PersonalUiaSource, instance: String?,
    onTerms: (Assignment?) -> Unit, onDuties: (Assignment) -> Unit,
    onWithdraw: (Assignment) -> Unit, onEnd: (Assignment) -> Unit,
) {
    if (view.assignments.isEmpty()) Text(stringResource(R.string.uia_defense_none_assigned))
    view.assignments.forEachIndexed { index, row ->
        SectionHeading(stringResource(R.string.uia_defense_assignment, index + 1))
        AssignmentFacts(row)
        if (view.writable) {
            OutlinedButton(onClick = { onTerms(row) }, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.uia_defense_change_terms))
            }
            OutlinedButton(onClick = { onDuties(row) }, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.uia_defense_change_duties))
            }
            if (row.grant != null) {
                OutlinedButton(onClick = { onWithdraw(row) }, modifier = Modifier.fillMaxWidth()) {
                    Text(stringResource(R.string.uia_defense_withdraw))
                }
            }
            OutlinedButton(onClick = { onEnd(row) }, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.uia_defense_end_assignment))
            }
        }
    }
    if (view.assignments.isNotEmpty()) Text(stringResource(R.string.uia_defense_mandatory))
    SectionHeading(stringResource(R.string.uia_defense_human_only))
    view.humanOnly.forEach { Text("• " + stringResource(defenseHumanLabel(it))) }
    when {
        !view.writable -> {
            Text(stringResource(R.string.uia_defense_read_only))
            if (instance != null) {
                Text(stringResource(R.string.uia_defense_not_shared_steps))
                ShareCommand(source, instance)
            }
        }
        view.rules.isEmpty() && view.classes.isEmpty() -> Text(stringResource(R.string.uia_defense_no_choices))
        view.assignments.size < MAX_ASSIGNMENTS ->
            Button(onClick = { onTerms(null) }, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.uia_defense_new))
            }
    }
}

/** Renders the reviewed change of the host and never the form. */
@Composable
private fun ChangeFacts(change: Change, row: Assignment?) {
    when (change) {
        is Change.Assign -> {
            SectionHeading(
                stringResource(if (change.replaces == null) R.string.uia_defense_new else R.string.uia_defense_change_terms),
            )
            ScopeFacts(change.scope)
            LimitFacts(change.limits)
            Fact(R.string.uia_defense_processor, processorText(change.processor))
            Fact(R.string.uia_defense_end, endText(change.expiresAt))
            Text(stringResource(R.string.uia_defense_mandatory))
            Text(stringResource(R.string.uia_defense_preview_ends_duties))
        }
        is Change.Grant -> {
            SectionHeading(stringResource(R.string.uia_defense_change_duties))
            row?.let { ScopeFacts(it.scope) }
            DutyFacts(change.duties)
            Fact(R.string.uia_defense_end, endText(change.expiresAt))
            Text(stringResource(R.string.uia_defense_preview_replaces_duties))
        }
        is Change.Revoke -> {
            SectionHeading(stringResource(R.string.uia_defense_withdraw))
            row?.let { ScopeFacts(it.scope) }
            Text(stringResource(R.string.uia_defense_preview_withdraw))
        }
        is Change.Unassign -> {
            SectionHeading(stringResource(R.string.uia_defense_end_assignment))
            row?.let { ScopeFacts(it.scope) }
            Text(stringResource(R.string.uia_defense_preview_end))
        }
    }
}

@Composable
private fun OutcomeText(outcome: Outcome) {
    when (outcome) {
        is Outcome.Applied -> {
            Text(stringResource(if (outcome.replay) R.string.uia_defense_applied_before else R.string.uia_defense_applied))
            outcome.assignment?.let { AssignmentFacts(it) }
        }
        is Outcome.Overlap -> Text(stringResource(R.string.uia_defense_overlap, outcome.displayName))
        Outcome.Conflict -> Text(stringResource(R.string.uia_defense_conflict))
        Outcome.Protected -> Text(stringResource(R.string.uia_defense_protected))
        is Outcome.View, is Outcome.Review -> Text(stringResource(R.string.uia_management_unavailable))
    }
}

@Composable
private fun CheckRow(checked: Boolean, text: String, detail: String? = null, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth().toggleable(checked, role = Role.Checkbox, onValueChange = onChange),
        horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = checked, onCheckedChange = null)
        Column {
            Text(text)
            if (detail != null) Text(detail, style = MaterialTheme.typography.bodySmall)
        }
    }
}

@Composable
private fun RadioRow(selected: Boolean, text: String, onSelect: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().selectable(selected, role = Role.RadioButton, onClick = onSelect),
        horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null)
        Text(text)
    }
}

/** [names] may include names that only the replaced assignment still has. [text] is only shown, the raw name is chosen. */
@Composable
private fun NameChoices(
    title: Int, names: List<String>, chosen: List<String>, text: @Composable (String) -> String = { it },
    onChange: (List<String>) -> Unit,
) {
    if (names.isEmpty()) return
    SectionHeading(stringResource(title))
    names.forEach { name ->
        CheckRow(name in chosen, text(name)) { onChange(if (it) chosen + name else chosen - name) }
    }
}

@Composable
private fun NumberField(label: String, text: String, unit: UInt, allowed: UIntRange, onChange: (String) -> Unit) {
    // A stored value outside of whole units is edited in seconds, so the limits follow the unit.
    val least = (allowed.first.toULong() + unit.toULong() - 1uL) / unit.toULong()
    val most = allowed.last.toULong() / unit.toULong()
    val valid = defenseSeconds(text, unit, allowed) != null
    OutlinedTextField(
        value = text, onValueChange = onChange, modifier = Modifier.fillMaxWidth(), singleLine = true,
        label = { Text(label) }, isError = !valid,
        supportingText = {
            if (!valid) Text(stringResource(R.string.uia_defense_error_number, least.toLong(), most.toLong()))
        },
        keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
    )
}

@Composable
private fun unitLabel(label: Int, unit: UInt): String = stringResource(
    when (unit) {
        DAY -> R.string.uia_defense_unit_days
        MINUTE -> R.string.uia_defense_unit_minutes
        else -> R.string.uia_defense_unit_seconds
    },
    stringResource(label),
)

@Composable
private fun EndChoices(
    chosen: DefenseEnd, ownDays: String, unlimited: Int, retention: UInt?,
    onChoose: (DefenseEnd) -> Unit, onOwnDays: (String) -> Unit,
) {
    SectionHeading(stringResource(R.string.uia_defense_end))
    DefenseEnd.entries.forEach { end ->
        val label = when (end) {
            DefenseEnd.UntilRevoked -> stringResource(unlimited)
            DefenseEnd.Week -> spanText(7u * DAY)
            DefenseEnd.Month -> spanText(30u * DAY)
            DefenseEnd.Quarter -> spanText(90u * DAY)
            DefenseEnd.Own -> stringResource(R.string.uia_defense_own_days)
            DefenseEnd.Retention -> {
                if (retention == null) return@forEach
                stringResource(
                    R.string.uia_defense_value, stringResource(R.string.uia_defense_retention_end), spanText(retention),
                )
            }
        }
        RadioRow(chosen == end, label) { onChoose(end) }
    }
    if (chosen == DefenseEnd.Own) {
        NumberField(stringResource(R.string.uia_defense_own_days), ownDays, DAY, DAY..MAX_DAYS * DAY, onOwnDays)
    }
}

@Composable
private fun TermsForm(draft: TermsDraft, view: Outcome.View) {
    val row = draft.row
    SectionHeading(
        stringResource(if (row == null) R.string.uia_defense_new else R.string.uia_defense_change_terms),
    )
    if (row != null && row.limits == null) Text(stringResource(R.string.uia_defense_older_terms))
    Text(stringResource(R.string.uia_defense_preview_ends_duties))
    val kept = row?.scope
    NameChoices(
        R.string.uia_defense_rules, (view.rules + kept?.rules.orEmpty()).distinct(), draft.rules, { ruleText(it) },
    ) { draft.rules = it }
    NameChoices(R.string.uia_defense_classes, (view.classes + kept?.classes.orEmpty()).distinct(), draft.classes) { draft.classes = it }
    NameChoices(R.string.uia_defense_sources, (view.sources + kept?.sources.orEmpty()).distinct(), draft.sources) { draft.sources = it }
    Text(stringResource(R.string.uia_defense_sources_hint))
    if ((draft.rules.isEmpty() && draft.classes.isEmpty()) ||
        listOf(draft.rules, draft.classes, draft.sources).any { it.size > SCOPE_ROWS }
    ) Text(stringResource(R.string.uia_defense_choose_names))

    SectionHeading(stringResource(R.string.uia_defense_limits))
    NumberField(
        unitLabel(R.string.uia_defense_cadence, draft.cadenceUnit), draft.cadence, draft.cadenceUnit, MINUTE..DAY,
    ) { draft.cadence = it }
    NumberField(stringResource(R.string.uia_defense_runs), draft.runs, 1u, 1u..288u) { draft.runs = it }
    NumberField(stringResource(R.string.uia_defense_tokens), draft.tokens, 1u, 0u..UInt.MAX_VALUE) { draft.tokens = it }
    NumberField(stringResource(R.string.uia_defense_parallel), draft.parallel, 1u, 1u..4u) { draft.parallel = it }
    CheckRow(
        draft.hostRetention,
        stringResource(
            R.string.uia_defense_value, stringResource(R.string.uia_defense_retention),
            stringResource(R.string.uia_defense_retention_host),
        ),
    ) { draft.hostRetention = it }
    if (!draft.hostRetention) {
        NumberField(
            unitLabel(R.string.uia_defense_retention, draft.retentionUnit), draft.retention, draft.retentionUnit,
            1u..MAX_DAYS * DAY,
        ) { draft.retention = it }
    }

    NumberField(
        unitLabel(R.string.uia_defense_interval, draft.intervalUnit), draft.interval, draft.intervalUnit, 0u..DAY,
    ) { draft.interval = it }
    Text(stringResource(R.string.uia_defense_severity))
    Severity.entries.forEach { severity ->
        RadioRow(draft.severity == severity, stringResource(defenseSeverityLabel(severity))) { draft.severity = severity }
    }
    CheckRow(draft.quiet, stringResource(R.string.uia_defense_quiet), draft.zone) { draft.quiet = it }
    if (draft.quiet) {
        val from = defenseMinute(draft.quietFrom)
        val until = defenseMinute(draft.quietUntil)
        TimeField(R.string.uia_defense_quiet_from, draft.quietFrom, from != null && from != until) { draft.quietFrom = it }
        TimeField(R.string.uia_defense_quiet_until, draft.quietUntil, until != null && from != until) { draft.quietUntil = it }
    }
    Text(stringResource(R.string.uia_defense_mandatory))

    SectionHeading(stringResource(R.string.uia_defense_processor))
    val models = (draft.tokens.trim().toUIntOrNull() ?: 0u) > 0u
    RadioRow(!models || draft.processor == null, stringResource(R.string.uia_defense_processor_local)) { draft.processor = null }
    when {
        view.processors.isEmpty() -> Text(stringResource(R.string.uia_defense_processor_only_local))
        !models -> Text(stringResource(R.string.uia_defense_processor_tokens))
        else -> view.processors.forEach { processor ->
            RadioRow(draft.processor == processor, processorText(processor)) { draft.processor = processor }
        }
    }
    EndChoices(
        draft.end, draft.ownDays, R.string.uia_defense_until_revoked, null, { draft.end = it }, { draft.ownDays = it },
    )
}

@Composable
private fun TimeField(label: Int, text: String, valid: Boolean, onChange: (String) -> Unit) {
    OutlinedTextField(
        value = text, onValueChange = onChange, modifier = Modifier.fillMaxWidth(), singleLine = true,
        label = { Text(stringResource(label)) }, isError = !valid,
        supportingText = { if (!valid) Text(stringResource(R.string.uia_defense_error_time)) },
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
}

@Composable
private fun DutiesForm(draft: DutiesDraft) {
    val row = draft.row
    SectionHeading(stringResource(R.string.uia_defense_change_duties))
    ScopeFacts(row.scope)
    Fact(R.string.uia_defense_end, endText(row.expiresAt))
    Text(stringResource(R.string.uia_defense_preview_replaces_duties))
    if (row.limits == null) Text(stringResource(R.string.uia_defense_older_duties))
    Duty.entries.filter { row.limits != null || !defenseNeedsLimits(it) }.forEach { duty ->
        CheckRow(duty in draft.duties, stringResource(defenseDutyLabel(duty)), stringResource(defenseDutyDetail(duty))) {
            draft.duties = if (it) draft.duties + duty else draft.duties - duty
            // The retention period is an end only while learning needs it.
            if (draft.retention == null && draft.end == DefenseEnd.Retention) draft.end = DefenseEnd.UntilRevoked
        }
    }
    if (draft.duties.isEmpty()) Text(stringResource(R.string.uia_defense_observe_only))
    EndChoices(
        draft.end, draft.ownDays,
        if (row.expiresAt == null) R.string.uia_defense_until_revoked else R.string.uia_defense_with_assignment,
        draft.retention, { draft.end = it }, { draft.ownDays = it },
    )
    if (draft.tooLong()) Text(stringResource(R.string.uia_defense_learn_retention))
}
