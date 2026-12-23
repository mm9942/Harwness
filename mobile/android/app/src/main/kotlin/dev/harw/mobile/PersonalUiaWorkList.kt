package dev.harw.mobile

import android.os.SystemClock
import android.text.format.DateUtils
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilterChip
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
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.math.BigDecimal
import java.text.NumberFormat
import java.util.Currency
import java.util.Locale
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaPresence
import uniffi.harw_mobile_ffi.MobilePersonalUiaPresenceReason as PresenceReason
import uniffi.harw_mobile_ffi.MobilePersonalUiaPresenceState as PresenceState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkAttribution
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkCause as WorkCause
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkDetail
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkFilter as WorkFilter
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkGap as WorkGap
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkKind as WorkKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkList
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkOpen as WorkTarget
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkParty as WorkParty
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkPlanKind as WorkPlanKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkRow
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkState as WorkState
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkUsage
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkWaiting as WorkWaiting

internal val personalUiaWorkListSlot = PersonalUiaSlot(
    header = { PersonalUiaWorkPresenceLabel(it) },
    content = { PersonalUiaWorkActivity(it) },
)

/** One answer with the time before its read. The header and the dialog of a visit share the latest one. */
internal class PersonalUiaWorkPresence(val reply: MobilePersonalUiaWorkList, private val started: Long) {
    fun remaining(now: Long) = remainingPersonalUiaGrant(started, reply.validForMillis, now)
}

private fun PersonalUiaWorkPresence.live() = remaining(SystemClock.elapsedRealtime()) > 0L

/** One background read per visit. It runs beside the foreground reads and never retires the visit. */
@Composable
private fun PersonalUiaWorkPresenceLabel(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var reading by remember(access, entry.slot, entry.reference) { mutableStateOf<Job?>(null) }
    fun clear() {
        reading?.cancel()
        reading = null
        access.workPresence.value = null
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) clear() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            clear()
        }
    }

    fun read() {
        if (reading != null || !latest.current()) return
        val previous = access.workPresence.value
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            val self = coroutineContext.job
            // A foreground answer that arrived in the meantime is newer.
            fun show(answer: PersonalUiaWorkPresence?) {
                if (latest.current() && access.workPresence.value === previous) access.workPresence.value = answer
            }
            try {
                val reply = access.workList(entry, null, null, background = true)
                ensureActive()
                show(reply?.let { PersonalUiaWorkPresence(it, started) })
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (isActive) show(null)
            } finally {
                if (reading === self) reading = null
            }
        }
        if (job.isActive) reading = job
    }
    LaunchedEffect(access, entry.slot, entry.reference) {
        if (access.workPresence.value == null) read()
    }

    val shown = access.workPresence.value
    var expired by remember(shown) { mutableStateOf(shown?.live() != true) }
    LaunchedEffect(shown) {
        while (shown != null && !expired) {
            delay(shown.remaining(SystemClock.elapsedRealtime()))
            expired = !shown.live()
        }
    }
    val status = shown?.reply?.status
    if (status == Status.UNSUPPORTED) return
    val state = shown?.reply?.presence?.state
    val label = when {
        reading != null -> R.string.uia_work_list_presence_checking
        status == Status.DENIED -> R.string.uia_work_list_presence_denied
        status != Status.READY || state == null -> R.string.uia_work_list_presence_unchecked
        expired -> R.string.uia_work_list_presence_stale
        else -> state.workListLabel()
    }
    TextButton(enabled = reading == null, onClick = { read() }, modifier = Modifier.widthIn(max = 160.dp)) {
        Text(stringResource(label), maxLines = 1, overflow = TextOverflow.Ellipsis)
    }
}

private class WorkWindow {
    var page by mutableStateOf<PersonalUiaWorkPresence?>(null)
    var detail by mutableStateOf<PersonalUiaWorkPresence?>(null)
    var running by mutableStateOf<Job?>(null)
    var filter by mutableStateOf<WorkFilter?>(null)
    var status by mutableStateOf<Int?>(null)

    fun drop() {
        page = null
        detail = null
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
        status = null
    }
}

/** No saved state, automatic retry or background refresh. A new page replaces
 * the old one, and expired rows disappear. */
@Composable
private fun PersonalUiaWorkActivity(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<WorkWindow?>(null) }
    fun close() {
        active?.clear()
        active = null
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) close() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    // With `work` one entry, otherwise one page of the current filter.
    fun load(window: WorkWindow, work: String? = null, after: String? = null) {
        if (active !== window || window.running != null || !latest.current() || !latest.idle()) return
        window.status = null
        window.detail = null
        if (work == null) window.page = null
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                val reply = if (work == null) access.workList(entry, window.filter, after, background = false)
                    else access.workDetail(entry, work)
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                when (val status = reply?.status ?: Status.UNAVAILABLE) {
                    Status.READY -> {
                        val answer = reply?.let { PersonalUiaWorkPresence(it, started) }
                        if (answer == null || (work != null) != (answer.reply.detail != null)) {
                            window.status = R.string.uia_management_unavailable
                        } else {
                            // The kept page may have expired during this read.
                            window.status = null
                            if (work == null) window.page = answer else window.detail = answer
                            access.workPresence.value = answer
                        }
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    Status.UNSUPPORTED, Status.DENIED -> {
                        window.drop()
                        // The header must not keep an earlier state after this refusal.
                        access.workPresence.value = reply?.let { PersonalUiaWorkPresence(it, started) }
                        window.status = if (status == Status.DENIED) R.string.uia_work_list_denied
                            else R.string.uia_work_list_unsupported
                    }
                    else -> window.status = managementNotice(status, null)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.status = R.string.uia_management_unavailable
            } finally {
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = WorkWindow()
            active = window
            load(window)
        }
    }) { Text(stringResource(R.string.uia_work_list_title)) }
    val window = active ?: return
    if (!props.current()) return
    LaunchedEffect(window, window.page, window.detail) {
        while (true) {
            val now = SystemClock.elapsedRealtime()
            val shown = window.detail ?: window.page ?: break
            if (window.page?.remaining(now) == 0L) window.page = null
            if (shown.remaining(now) == 0L) {
                window.drop()
                window.status = R.string.uia_work_list_expired
                break
            }
            delay(minOf(1_000L, shown.remaining(now)))
        }
    }
    val detail = window.detail?.takeIf { it.live() }
    val page = window.page?.takeIf { it.live() }
    fun back() {
        window.detail = null
        window.status = null
        if (window.page?.live() != true) load(window)
    }
    AlertDialog(
        onDismissRequest = { if (window.detail != null) back() else close() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_work_list_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(R.string.uia_management_check))
                    return@Column
                }
                val enabled = props.idle()
                if (detail == null) WorkControls(
                    window.filter, enabled,
                    onFilter = {
                        if (window.running == null) {
                            window.filter = it
                            load(window)
                        }
                    },
                    onRefresh = { load(window) },
                )
                window.status?.let { Text(stringResource(it)) }
                (detail ?: page)?.reply?.presence?.let { WorkPresence(it) }
                val opened = detail?.reply?.detail
                when {
                    detail != null && opened != null -> {
                        WorkGaps(detail.reply.gaps)
                        WorkDetail(opened, enabled) { load(window, work = it) }
                        opened.open?.let { target ->
                            WorkOpen(target, props, enabled) { session ->
                                val show = latest.onOpenSession
                                if (show == null || !latest.current() || !latest.idle()) false
                                else show(session).also { if (it) close() }
                            }
                        }
                    }
                    page != null -> WorkPage(
                        page.reply, enabled,
                        onDetail = { load(window, work = it) },
                        onOlder = { load(window, after = it) },
                    )
                }
            }
        },
        confirmButton = {
            if (window.detail != null) TextButton(enabled = window.running == null && props.idle(), onClick = ::back) {
                Text(stringResource(R.string.common_back))
            }
        },
        dismissButton = { TextButton(onClick = ::close) { Text(stringResource(R.string.review_close)) } },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun WorkControls(
    filter: WorkFilter?, enabled: Boolean, onFilter: (WorkFilter?) -> Unit, onRefresh: () -> Unit,
) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in listOf<WorkFilter?>(null) + WorkFilter.entries) {
            FilterChip(
                selected = filter == choice, enabled = enabled, onClick = { onFilter(choice) },
                label = { Text(stringResource(choice.workListLabel())) },
            )
        }
    }
    TextButton(enabled = enabled, onClick = onRefresh) { Text(stringResource(R.string.uia_work_list_refresh)) }
}

@Composable
private fun WorkPresence(presence: MobilePersonalUiaPresence) {
    Text(stringResource(presence.state.workListLabel()), style = MaterialTheme.typography.titleSmall)
    presence.reason?.let { Text(stringResource(it.workListLabel())) }
    presence.since?.let { Text(stringResource(R.string.uia_work_list_presence_since, personalUiaTimestamp(it))) }
}

@Composable
private fun WorkGaps(gaps: List<WorkGap>) {
    gaps.forEach { Text(stringResource(it.workListLabel()), color = MaterialTheme.colorScheme.error) }
}

@Composable
private fun WorkPage(
    page: MobilePersonalUiaWorkList, enabled: Boolean, onDetail: (String) -> Unit, onOlder: (String) -> Unit,
) {
    WorkGaps(page.gaps)
    if (page.rows.isEmpty()) {
        Text(stringResource(if (page.gaps.isEmpty()) R.string.uia_work_list_empty else R.string.uia_work_list_empty_partial))
    }
    page.rows.forEach { row ->
        HorizontalDivider()
        WorkFacts(row)
        TextButton(enabled = enabled, onClick = { onDetail(row.work) }) {
            Text(stringResource(R.string.uia_work_list_details))
        }
    }
    page.next?.let { next ->
        OutlinedButton(enabled = enabled, onClick = { onOlder(next) }) {
            Text(stringResource(R.string.uia_work_list_older))
        }
    }
}

@Composable
private fun WorkFacts(row: MobilePersonalUiaWorkRow) {
    Text(stringResource(row.kind.workListLabel()), style = MaterialTheme.typography.labelMedium)
    Text(row.title ?: stringResource(R.string.uia_work_list_untitled), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(row.state.workListLabel()))
    row.dueAt?.let { Text(stringResource(R.string.uia_work_list_due, personalUiaTimestamp(it))) }
    row.startedAt?.let { Text(stringResource(R.string.uia_work_list_started, personalUiaTimestamp(it))) }
    Text(stringResource(R.string.personal_uia_activity_updated, personalUiaTimestamp(row.updatedAt)))
    row.attempt?.let { Text(stringResource(R.string.personal_uia_activity_work_driver_attempt, it.toString())) }
    row.cause?.let { Text(stringResource(it.workListLabel())) }
    row.waiting?.let { Text(stringResource(it.workListLabel())) }
    val evidence = row.evidenceCount
    Text(when (evidence) {
        null -> stringResource(R.string.uia_work_list_evidence_unknown)
        0u -> stringResource(R.string.uia_work_list_evidence_none)
        else -> stringResource(R.string.uia_work_list_evidence_count, evidence.toString())
    })
}

@Composable
private fun WorkHeading(text: Int) {
    Text(stringResource(text), style = MaterialTheme.typography.titleSmall)
}

@Composable
private fun WorkDetail(detail: MobilePersonalUiaWorkDetail, enabled: Boolean, onDetail: (String) -> Unit) {
    WorkFacts(detail.row)
    detail.plan?.let { plan ->
        val label = when (plan.kind) {
            WorkPlanKind.GOAL -> R.string.uia_work_list_goal
            WorkPlanKind.PLAN -> R.string.uia_work_list_plan
        }
        Text(stringResource(label, plan.title ?: plan.id))
    }
    detail.summary?.let {
        WorkHeading(R.string.uia_work_list_summary)
        Text(it)
    }
    detail.result?.let { result ->
        Text(stringResource(R.string.uia_work_list_result, result.digest, result.revision.toString()))
        if (result.requiresOwnerAcceptance) Text(stringResource(R.string.personal_uia_activity_owner_acceptance))
    }
    if (detail.history.isNotEmpty()) WorkHeading(R.string.uia_work_list_history)
    detail.history.forEach { step ->
        Text(stringResource(step.state.workListLabel()))
        Text(personalUiaTimestamp(step.at), style = MaterialTheme.typography.bodySmall)
        step.attempt?.let {
            Text(stringResource(R.string.personal_uia_activity_work_driver_attempt, it.toString()),
                style = MaterialTheme.typography.bodySmall)
        }
    }
    if (detail.evidence.isNotEmpty()) WorkHeading(R.string.uia_work_list_evidence)
    detail.evidence.forEach { item ->
        Text(item.label)
        item.digest?.let { Text(it, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace) }
        item.recordedAt?.let { Text(personalUiaTimestamp(it), style = MaterialTheme.typography.bodySmall) }
    }
    WorkHeading(R.string.uia_work_list_attribution)
    val attribution = detail.attribution
    if (attribution == null) Text(stringResource(R.string.uia_work_list_unrecorded)) else WorkAttribution(attribution)
    attribution?.parentWork?.let { parent ->
        Text(stringResource(R.string.uia_work_list_parent))
        OutlinedButton(enabled = enabled, onClick = { onDetail(parent) }) {
            Text(stringResource(R.string.uia_work_list_parent_open))
        }
    }
}

@Composable
private fun WorkAttribution(value: MobilePersonalUiaWorkAttribution) {
    val unrecorded = stringResource(R.string.uia_work_list_unrecorded)
    Text(stringResource(R.string.uia_work_list_executor, value.executor?.let { partyName(it) } ?: unrecorded))
    Text(stringResource(R.string.uia_work_list_initiator, value.initiator?.let { partyName(it) } ?: unrecorded))
    Text(stringResource(R.string.uia_work_list_purpose, value.purpose?.let { purposeName(it) } ?: unrecorded))
    WorkHeading(R.string.uia_work_list_budget)
    WorkUsage(value.budget)
    WorkHeading(R.string.uia_work_list_usage)
    WorkUsage(value.usage)
}

/** A word that this version does not know is shown as it is. */
@Composable
private fun purposeName(word: String): String = when (word) {
    "analysis" -> stringResource(R.string.uia_work_list_purpose_analysis)
    "review" -> stringResource(R.string.uia_work_list_purpose_review)
    "verify_artifact" -> stringResource(R.string.uia_work_list_purpose_verify_artifact)
    "text_review" -> stringResource(R.string.uia_work_list_purpose_text_review)
    else -> word
}

@Composable
private fun partyName(party: WorkParty): String = when (party) {
    is WorkParty.Device -> listOfNotNull(stringResource(R.string.uia_work_list_party_device), party.label)
    is WorkParty.Assistant -> listOfNotNull(
        stringResource(R.string.uia_work_list_party_assistant), party.name, party.instance, party.node,
    )
}.joinToString(" · ")

/** Exact to the last recorded digit. A small price must not read as free. */
internal fun personalUiaWorkCost(microUsd: ULong, locale: Locale): String =
    NumberFormat.getCurrencyInstance(locale).apply {
        currency = Currency.getInstance("USD")
        minimumFractionDigits = 0
        maximumFractionDigits = 6
    }.format(BigDecimal(microUsd.toString()).movePointLeft(6))

@Composable
private fun WorkUsage(value: MobilePersonalUiaWorkUsage?) {
    if (value == null) {
        Text(stringResource(R.string.uia_work_list_unrecorded))
        return
    }
    val unknown = stringResource(R.string.uia_work_list_unknown)
    val locale = LocalConfiguration.current.locales[0]
    val duration = value.wallSeconds?.let { DateUtils.formatElapsedTime(it.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()) }
    Text(stringResource(R.string.uia_work_list_tokens, value.tokens?.toString() ?: unknown))
    Text(stringResource(R.string.uia_work_list_cost, value.costMicroUsd?.let { personalUiaWorkCost(it, locale) } ?: unknown))
    Text(stringResource(R.string.uia_work_list_duration, duration ?: unknown))
    Text(stringResource(R.string.uia_work_list_web_requests, value.webRequests?.toString() ?: unknown))
}

/** A target is no grant. The callback checks again that this phone may open the session. */
@Composable
private fun WorkOpen(target: WorkTarget, props: PersonalUiaSlotProps, enabled: Boolean, onOpen: (String) -> Boolean) {
    var failed by remember(target) { mutableStateOf(false) }
    when (target) {
        is WorkTarget.Session -> {
            Text(stringResource(R.string.uia_work_list_session_reference, target.session, target.node))
            if (props.onOpenSession != null && target.node == props.coordinator) {
                OutlinedButton(enabled = enabled, onClick = { failed = !onOpen(target.session) }) {
                    Text(stringResource(R.string.uia_work_list_open_session))
                }
            }
        }
        is WorkTarget.Job -> Text(stringResource(R.string.uia_work_list_job_reference, target.job, target.node))
    }
    if (failed) Text(stringResource(R.string.uia_work_list_open_failed))
}

private fun WorkFilter?.workListLabel(): Int = when (this) {
    null -> R.string.uia_work_list_filter_all
    WorkFilter.RUNNING -> R.string.uia_work_list_filter_running
    WorkFilter.WAITING -> R.string.uia_work_list_filter_waiting
    WorkFilter.FINISHED -> R.string.uia_work_list_filter_finished
}

internal fun WorkKind.workListLabel(): Int = when (this) {
    WorkKind.WAKE -> R.string.uia_work_list_kind_wake
    WorkKind.CYCLE -> R.string.uia_work_list_kind_cycle
    WorkKind.JOB -> R.string.uia_work_list_kind_job
    WorkKind.GOAL -> R.string.uia_work_list_kind_goal
    WorkKind.REQUEST -> R.string.uia_work_list_kind_request
    WorkKind.CONTRIBUTION -> R.string.uia_work_list_kind_contribution
    WorkKind.PEER_WORK -> R.string.uia_work_list_kind_peer_work
}

internal fun WorkState.workListLabel(): Int = when (this) {
    WorkState.SCHEDULED -> R.string.uia_work_list_state_scheduled
    WorkState.PENDING -> R.string.personal_uia_activity_pending
    WorkState.READY -> R.string.personal_uia_activity_ready
    WorkState.RUNNING -> R.string.personal_uia_activity_running
    WorkState.OUTCOME_UNKNOWN -> R.string.personal_uia_activity_outcome_unknown
    WorkState.BLOCKED -> R.string.personal_uia_activity_blocked
    WorkState.COMPLETED -> R.string.personal_uia_activity_completed
    WorkState.FAILED -> R.string.personal_uia_activity_failed
    WorkState.TIMED_OUT -> R.string.personal_uia_activity_timed_out
    WorkState.CANCELLED -> R.string.personal_uia_activity_cancelled
    WorkState.SKIPPED -> R.string.uia_work_list_state_skipped
}

private fun WorkCause.workListLabel(): Int = when (this) {
    WorkCause.OWNER -> R.string.uia_work_list_cause_owner
    WorkCause.MESSAGE -> R.string.uia_work_list_cause_message
    WorkCause.SCHEDULE -> R.string.uia_work_list_cause_schedule
    WorkCause.WATCH -> R.string.uia_work_list_cause_watch
    WorkCause.ASSISTANT -> R.string.uia_work_list_cause_assistant
    WorkCause.PEER -> R.string.uia_work_list_cause_peer
}

private fun WorkWaiting.workListLabel(): Int = when (this) {
    WorkWaiting.QUESTION -> R.string.uia_work_list_waiting_question
    WorkWaiting.APPROVAL -> R.string.uia_work_list_waiting_approval
    WorkWaiting.BUDGET -> R.string.uia_work_list_waiting_budget
    WorkWaiting.OWNER_BUDGET -> R.string.uia_work_list_waiting_owner_budget
    WorkWaiting.CAPACITY -> R.string.uia_work_list_waiting_capacity
    WorkWaiting.PAUSED -> R.string.uia_work_list_waiting_paused
    WorkWaiting.NOT_DUE -> R.string.uia_work_list_waiting_not_due
}

private fun WorkGap.workListLabel(): Int = when (this) {
    WorkGap.SCAN_LIMIT -> R.string.uia_work_list_gap_scan_limit
    WorkGap.SCHEDULES_UNREADABLE -> R.string.uia_work_list_gap_schedules
    WorkGap.JOBS_UNREADABLE -> R.string.uia_work_list_gap_jobs
    WorkGap.PEERS_UNREADABLE -> R.string.uia_work_list_gap_peers
    WorkGap.HISTORY_INCOMPLETE -> R.string.uia_work_list_gap_history
}

internal fun PresenceState.workListLabel(): Int = when (this) {
    PresenceState.IDLE -> R.string.uia_work_list_presence_idle
    PresenceState.SCHEDULED -> R.string.uia_work_list_presence_scheduled
    PresenceState.OBSERVING -> R.string.uia_work_list_presence_observing
    PresenceState.REASONING -> R.string.uia_work_list_presence_reasoning
    PresenceState.WAITING_FOR_APPROVAL -> R.string.uia_work_list_presence_waiting_for_approval
    PresenceState.DELEGATED -> R.string.uia_work_list_presence_delegated
    PresenceState.BLOCKED -> R.string.uia_work_list_presence_blocked
    PresenceState.PAUSED -> R.string.uia_work_list_presence_paused
    PresenceState.DEGRADED -> R.string.uia_work_list_presence_degraded
}

private fun PresenceReason.workListLabel(): Int = when (this) {
    PresenceReason.WORK -> R.string.uia_work_list_reason_work
    PresenceReason.SCHEDULE -> R.string.uia_work_list_reason_schedule
    PresenceReason.QUESTION -> R.string.uia_work_list_reason_question
    PresenceReason.INSTANCE_PAUSED -> R.string.uia_work_list_reason_instance_paused
    PresenceReason.WORK_PAUSED -> R.string.uia_work_list_reason_work_paused
    PresenceReason.POLICY_PAUSED -> R.string.uia_work_list_reason_policy_paused
    PresenceReason.BUDGET_USED -> R.string.uia_work_list_reason_budget_used
    PresenceReason.ROUTE_UNAVAILABLE -> R.string.uia_work_list_reason_route_unavailable
    PresenceReason.RECORDS_UNREADABLE -> R.string.uia_work_list_reason_records_unreadable
}
