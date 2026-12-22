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
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.DatePicker
import androidx.compose.material3.DatePickerDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberDatePickerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshots.SnapshotStateList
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
import java.time.Instant
import java.time.ZoneId
import java.time.ZoneOffset
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileEvidenceStance as Stance
import uniffi.harw_mobile_ffi.MobileEvidenceState as EvidenceState
import uniffi.harw_mobile_ffi.MobileHypothesis as Hypothesis
import uniffi.harw_mobile_ffi.MobileHypothesisActor as Actor
import uniffi.harw_mobile_ffi.MobileHypothesisStatus as Verdict
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileTopicChange as TopicChange
import uniffi.harw_mobile_ffi.MobileTopicContent as TopicContent
import uniffi.harw_mobile_ffi.MobileTopicDetail as TopicDetail
import uniffi.harw_mobile_ffi.MobileTopicEvidence as TopicEvidence
import uniffi.harw_mobile_ffi.MobileTopicHypothesisDraft as HypothesisDraft
import uniffi.harw_mobile_ffi.MobileTopicRow as TopicRow
import uniffi.harw_mobile_ffi.MobileTopicState as TopicState
import uniffi.harw_mobile_ffi.MobileTopicTarget as TopicTarget
import uniffi.harw_mobile_ffi.MobileTopicsCommand as TopicsCommand
import uniffi.harw_mobile_ffi.MobileTopicsPage
import uniffi.harw_mobile_ffi.MobileTopicsResult as TopicsResult

private const val TitleBytes = 256
private const val BodyBytes = 2048
private const val LineBytes = 512
private const val ReasonBytes = 256
/** Questions, hypotheses, gaps and stopping rules each. */
private const val TopicEntries = 8

internal val personalUiaTopicsSlot = PersonalUiaSlot(management = { PersonalUiaTopics(it) })

/** Midnight of the picked day at the owner. The calendar reports the day in UTC. */
internal fun topicReviewStart(selectedUtcMillis: Long, zone: ZoneId): String =
    Instant.ofEpochMilli(selectedUtcMillis).atZone(ZoneOffset.UTC).toLocalDate()
        .atStartOfDay(zone).toInstant().toString()

/** Only an untouched hypothesis may leave the text. The host refuses any other removal. */
internal fun Hypothesis.removable() = status == Verdict.OPEN && reason == null && history.isEmpty() &&
    proposal == null && supporting.toInt() + opposing.toInt() == 0

internal fun validTopicContent(content: TopicContent): Boolean {
    val lines = listOf(content.questions, content.gaps, content.stopping, content.hypotheses.map { it.statement })
    return validOwnerText(content.title, TitleBytes, multiline = false) &&
        validOwnerText(content.objective, BodyBytes, multiline = true) &&
        content.baseline?.let { validOwnerText(it, BodyBytes, multiline = true) } != false &&
        lines.all { rows -> rows.size <= TopicEntries && rows.all { validOwnerText(it, LineBytes, multiline = false) } }
}

/** One answer with the time before its read. It owns the review of the next step. */
private class TopicsPage(val reply: MobileTopicsPage, val result: TopicsResult, private val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
    fun close() { reply.review?.close() }
}

/** Unsaved text. It stays readable after its page expired, but it can only be
 * checked on a fresh page of exactly the revision it was started from. */
private sealed interface TopicEdit {
    /** Null for a new topic. */
    val base: TopicDetail?
    /** Topic that this text changes. */
    val id: String
    val changed: Boolean
}

/** One list entry. The object, not its text, identifies it. */
private class TopicLine(initial: String, val id: String = "", val added: Boolean = true, val fixed: Boolean = false) {
    var text by mutableStateOf(initial)
}

private class TopicDraft(override val base: TopicDetail?) : TopicEdit {
    /** A new topic keeps its random name until it is saved. */
    override val id = base?.row?.id ?: ("topic-" + UUID.randomUUID())
    var title by mutableStateOf(base?.row?.title.orEmpty())
    var objective by mutableStateOf(base?.objective.orEmpty())
    var baseline by mutableStateOf(base?.baseline.orEmpty())
    /** Exact instant of the host until the owner picks or removes a date. */
    var nextReview by mutableStateOf(base?.row?.nextReviewAt)
    val questions = lines(base?.questions)
    val gaps = lines(base?.gaps)
    val stopping = lines(base?.stopping)
    val hypotheses: SnapshotStateList<TopicLine> = mutableStateListOf<TopicLine>().apply {
        base?.hypotheses?.forEach { add(TopicLine(it.statement, it.id, added = false, fixed = !it.removable())) }
    }
    private val initial = content()
    override val changed get() = content() != initial

    fun addHypothesis() {
        hypotheses.add(TopicLine("", "h-" + UUID.randomUUID()))
    }

    fun content() = TopicContent(
        title = title, objective = objective, questions = questions.map { it.text },
        hypotheses = hypotheses.map { HypothesisDraft(id = it.id, statement = it.text, added = it.added) },
        baseline = baseline.takeUnless { it.isBlank() }, gaps = gaps.map { it.text },
        nextReviewAt = nextReview, stopping = stopping.map { it.text },
    )

    private fun lines(texts: List<String>?) = mutableStateListOf<TopicLine>().apply {
        texts?.forEach { add(TopicLine(it)) }
    }
}

/** The owner's own conclusion about one hypothesis. */
private class VerdictDraft(
    override val base: TopicDetail, val hypothesis: Hypothesis, private val initial: Verdict,
) : TopicEdit {
    override val id get() = base.row.id
    var status by mutableStateOf(initial)
    var reason by mutableStateOf("")
    override val changed get() = status != initial || reason.isNotEmpty()
}

/** Whether this page is a current one of the revision the text belongs to. */
private fun TopicEdit.fits(result: TopicsResult?): Boolean = when (val from = base) {
    null -> result is TopicsResult.Topics && result.writable
    else -> result is TopicsResult.Topic && result.writable && result.topic.row.id == from.row.id &&
        result.topic.row.revision == from.row.revision
}

private class TopicsWindow {
    var page by mutableStateOf<TopicsPage?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    var closed by mutableStateOf(false)
    /** Last opened topic. Only its words are used while its evidence is chosen. */
    var topic by mutableStateOf<TopicDetail?>(null)
    var draft by mutableStateOf<TopicEdit?>(null)
    /** What the owner wants to do although it drops the changed text. */
    var leaving by mutableStateOf<(() -> Unit)?>(null)
    /** Topic to open again after a new list. */
    var returnTo by mutableStateOf<String?>(null)

    fun drop() {
        page?.close()
        page = null
    }
}

private fun TopicsCommand.changes() = when (this) {
    is TopicsCommand.Create, is TopicsCommand.Save, is TopicsCommand.ReviewHypothesis,
    is TopicsCommand.SetState, is TopicsCommand.AddEvidence, TopicsCommand.Confirm -> true
    is TopicsCommand.List, TopicsCommand.Next, is TopicsCommand.Open, TopicsCommand.Reload,
    TopicsCommand.Evidence, TopicsCommand.Checks, is TopicsCommand.Runs -> false
}

/** Shows and keeps research topics. It starts no check and grants no network
 * access. No saved state, automatic retry or background refresh. */
@Composable
private fun PersonalUiaTopics(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<TopicsWindow?>(null) }
    // An older coordinator is noticed only on the first read.
    var refused by remember(access, entry.slot, entry.reference) { mutableStateOf(false) }
    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.draft = null
        window.topic = null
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

    // Each step uses the review of `expected` once. A confirmation is sent
    // once, and a lost answer stays unconfirmed.
    fun step(window: TopicsWindow, command: TopicsCommand, expected: TopicsPage?) {
        if (active !== window || window.running != null || window.page !== expected ||
            !latest.current() || !latest.idle()) return
        val listing = command is TopicsCommand.List
        val writing = command == TopicsCommand.Confirm
        if (command.changes() && !latest.canChange()) return
        if (!listing && (expected?.reply?.review == null || !expected.live())) return
        val review = expected?.reply?.review?.takeIf { !listing }
        window.page = null
        window.notice = null
        window.writing = writing
        val unread = if (writing) R.string.uia_management_unconfirmed else R.string.uia_management_unavailable
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: MobileTopicsPage? = null
            try {
                val reply = access.topics(entry, command, review)
                pending = reply
                ensureActive()
                if (active !== window || (!writing && !latest.current())) return@launch
                if (reply == null) {
                    window.notice = unread
                    return@launch
                }
                when (val status = reply.status) {
                    Status.READY -> {
                        val result = reply.result
                        // A stored answer is final, also after its page ended.
                        val page = result?.let { TopicsPage(reply, it, started) }
                        when {
                            page == null -> window.notice = unread
                            !page.live() && !writing -> window.notice = R.string.uia_topics_expired
                            else -> {
                                window.page = page
                                pending = null
                                when (result) {
                                    is TopicsResult.Topics -> window.closed = result.closed
                                    is TopicsResult.Topic -> window.topic = result.topic
                                    // A waiting text of another topic stays.
                                    is TopicsResult.Applied -> {
                                        val saved = (expected?.result as? TopicsResult.Review)?.id
                                        if (window.draft?.id == saved) window.draft = null
                                    }
                                    else -> Unit
                                }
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
                        window.notice = R.string.uia_topics_expired
                    }
                    Status.DENIED -> window.notice = R.string.uia_topics_denied
                    Status.UNSUPPORTED -> {
                        refused = true
                        window.notice = R.string.uia_topics_unsupported
                    }
                    Status.BUSY, Status.UNAVAILABLE -> window.notice = managementNotice(status, null)
                    Status.UNCONFIRMED, Status.APPLIED -> window.notice = unread
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = unread
            } finally {
                pending?.review?.close()
                expected?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    if (refused && active == null) return
    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = TopicsWindow()
            active = window
            step(window, TopicsCommand.List(closed = false), null)
        }
    }) { Text(stringResource(R.string.uia_topics_title)) }
    val window = active ?: return
    if (!props.current()) return
    val page = window.page
    LaunchedEffect(window, page) {
        // A result without a next step stays readable. Nothing depends on it.
        while (page?.reply?.review != null && window.page === page) {
            val remaining = page.remaining()
            if (remaining == 0L) {
                window.drop()
                window.notice = R.string.uia_topics_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    LaunchedEffect(window, page, window.running) {
        val topic = window.returnTo
        if (topic == null || page == null || window.running != null) return@LaunchedEffect
        window.returnTo = null
        val rows = (page.result as? TopicsResult.Topics)?.rows ?: return@LaunchedEffect
        val index = rows.indexOfFirst { it.id == topic }
        if (index >= 0) step(window, TopicsCommand.Open(index.toUInt()), page)
    }

    val result = page?.result
    val draft = window.draft
    val review = result as? TopicsResult.Review
    val enabled = props.idle() && window.running == null
    val canChange = enabled && props.canChange() && page?.reply?.review != null
    fun send(command: TopicsCommand) = step(window, command, page)
    fun list(closed: Boolean, topic: String? = null) {
        window.returnTo = topic
        send(TopicsCommand.List(closed))
    }
    // Loads the topic of the text again. It is never sent without that.
    fun reload() {
        val topic = window.draft?.base?.row?.id
        list(closed = topic != null || window.closed, topic)
    }
    fun leave(action: () -> Unit) {
        if (window.draft?.changed == true) window.leaving = action else action()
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
                Text(stringResource(if (review == null) R.string.uia_topics_title else R.string.uia_topics_review_title))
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
                            Text(stringResource(
                                if (window.writing) R.string.uia_notes_writing else R.string.uia_management_check,
                            ))
                            return@Column
                        }
                        window.notice?.let { Text(stringResource(it)) }
                        if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                        val fits = draft?.fits(result) == true
                        // Another topic may be opened while the text waits.
                        val own = result is TopicsResult.Topic && draft?.base?.row?.id == result.topic.row.id
                        val editing = draft != null && (fits || page == null || own)
                        if (draft != null && editing) {
                            if (page == null) {
                                Text(stringResource(R.string.uia_topics_draft_expired))
                                OutlinedButton(enabled = enabled, onClick = ::reload) {
                                    Text(stringResource(R.string.uia_topics_reload))
                                }
                            } else if (!fits) {
                                Text(stringResource(R.string.uia_topics_draft_changed))
                            }
                            val writable = page == null || fits
                            when (draft) {
                                is TopicDraft -> TopicEditor(draft, writable, canChange && fits) { content ->
                                    send(if (draft.base == null) TopicsCommand.Create(draft.id, content)
                                        else TopicsCommand.Save(content))
                                }
                                is VerdictDraft -> VerdictEditor(draft, writable, canChange && fits) { status, reason ->
                                    send(TopicsCommand.ReviewHypothesis(draft.hypothesis.id, status, reason))
                                }
                            }
                            TextButton(onClick = { leave { window.draft = null } }) {
                                Text(stringResource(R.string.common_back))
                            }
                            return@Column
                        }
                        if (draft != null && review == null) Text(stringResource(R.string.uia_topics_draft_waiting))
                        when (result) {
                            is TopicsResult.Topics -> TopicList(result, enabled, canChange, { list(it) }, ::send) {
                                leave { window.draft = TopicDraft(null) }
                            }
                            is TopicsResult.Topic -> TopicView(result, enabled, canChange, ::send) { next ->
                                leave { window.draft = next }
                            }
                            is TopicsResult.Evidence -> {
                                Text(result.title, style = MaterialTheme.typography.titleSmall)
                                if (result.rows.isEmpty()) Text(stringResource(R.string.uia_topics_evidence_empty))
                                result.rows.forEach { EvidenceView(it) }
                                MoreAndBack(result.more, enabled, ::send)
                            }
                            is TopicsResult.Checks -> {
                                Text(stringResource(R.string.uia_topics_checks_explained))
                                if (result.rows.isEmpty()) Text(stringResource(R.string.uia_topics_checks_empty))
                                result.rows.forEachIndexed { index, check ->
                                    HorizontalDivider()
                                    Text(check.url ?: stringResource(R.string.uia_topics_no_source))
                                    check.term?.let { Text(stringResource(R.string.uia_topics_check_term, it)) }
                                    Text(check.lastRunAt?.let {
                                        stringResource(R.string.uia_topics_last_run, personalUiaTimestamp(it))
                                    } ?: stringResource(R.string.uia_topics_no_run))
                                    TextButton(enabled = enabled, onClick = {
                                        send(TopicsCommand.Runs(index.toUInt()))
                                    }) { Text(stringResource(R.string.uia_topics_show_runs)) }
                                }
                                MoreAndBack(result.more, enabled, ::send)
                            }
                            is TopicsResult.Runs -> RunList(result, window.topic, enabled, canChange, ::send)
                            TopicsResult.ChecksUnavailable -> {
                                Text(stringResource(R.string.uia_topics_checks_unavailable))
                                MoreAndBack(false, enabled, ::send)
                            }
                            is TopicsResult.Review -> ChangeView(result, window.topic)
                            is TopicsResult.Applied -> {
                                Text(stringResource(
                                    if (result.replay) R.string.uia_topics_applied_before else R.string.uia_topics_applied,
                                ))
                                if (result.newer) Text(stringResource(R.string.uia_topics_applied_newer))
                            }
                            is TopicsResult.Conflict -> Text(result.currentRevision?.let {
                                stringResource(R.string.uia_topics_conflict, it.toString())
                            } ?: stringResource(R.string.uia_topics_conflict_gone))
                            TopicsResult.Protected -> Text(stringResource(R.string.uia_topics_protected))
                            null -> Unit
                        }
                        if (review == null && result !is TopicsResult.Topics && !refused) {
                            TextButton(enabled = enabled, onClick = { list(window.closed) }) {
                                Text(stringResource(R.string.uia_topics_to_list))
                            }
                        }
                    }
                }
            },
            confirmButton = {
                if (leaving != null) TextButton(onClick = {
                    window.leaving = null
                    window.draft = null
                    leaving()
                }) { Text(stringResource(R.string.uia_notes_discard)) }
                else if (review != null) TextButton(
                    enabled = canChange, onClick = { send(TopicsCommand.Confirm) },
                ) { Text(stringResource(R.string.uia_topics_confirm)) }
            },
            dismissButton = {
                if (leaving != null) TextButton(onClick = { window.leaving = null }) {
                    Text(stringResource(R.string.common_back))
                } else if (review != null) TextButton(enabled = enabled, onClick = {
                    if (review.revision == 0uL) list(window.closed) else send(TopicsCommand.Reload)
                }) { Text(stringResource(R.string.common_back)) }
                else TextButton(enabled = !window.writing, onClick = ::dismiss) {
                    Text(stringResource(R.string.review_close))
                }
            },
        )
    }
}

@Composable
private fun MoreAndBack(more: Boolean, enabled: Boolean, onCommand: (TopicsCommand) -> Unit) {
    if (more) OutlinedButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
    TextButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Reload) }) {
        Text(stringResource(R.string.uia_topics_to_topic))
    }
}

@Composable
private fun TopicList(
    page: TopicsResult.Topics, enabled: Boolean, canChange: Boolean,
    onList: (Boolean) -> Unit, onCommand: (TopicsCommand) -> Unit, onNew: () -> Unit,
) {
    Text(stringResource(R.string.uia_topics_explained))
    if (!page.writable) Text(stringResource(R.string.uia_topics_read_only))
    Row(
        Modifier.fillMaxWidth().toggleable(
            value = page.closed, enabled = enabled, role = Role.Checkbox, onValueChange = onList,
        ),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = page.closed, enabled = enabled, onCheckedChange = null)
        Text(stringResource(R.string.uia_topics_show_closed))
    }
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_topics_empty))
    page.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        TopicHead(row)
        TextButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Open(index.toUInt())) }) {
            Text(stringResource(R.string.uia_topics_open))
        }
    }
    if (page.more) OutlinedButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
    if (page.writable) OutlinedButton(enabled = canChange, onClick = onNew) {
        Text(stringResource(R.string.uia_topics_new))
    }
}

@Composable
private fun TopicHead(row: TopicRow) {
    Text(row.title, style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_topics_state, stringResource(row.state.topicLabel())))
    if (row.needsReview) Text(stringResource(R.string.uia_topics_needs_review))
    Text(stringResource(R.string.uia_topics_updated, personalUiaTimestamp(row.updatedAt)))
    row.nextReviewAt?.let { Text(stringResource(R.string.uia_topics_next_review, personalUiaTimestamp(it))) }
    Text(stringResource(
        R.string.uia_topics_counts, row.questions.toString(), row.hypotheses.toString(), row.evidence.toString(),
    ))
}

@Composable
private fun Entries(@StringRes label: Int, values: List<String>) {
    Text(stringResource(label), style = MaterialTheme.typography.titleSmall)
    if (values.isEmpty()) Text(stringResource(R.string.uia_topics_none))
    values.forEach { Text("• $it") }
}

@Composable
private fun Body(@StringRes label: Int, value: String?) {
    Text(stringResource(label), style = MaterialTheme.typography.titleSmall)
    Text(value ?: stringResource(R.string.uia_topics_none))
}

@Composable
private fun TopicView(
    page: TopicsResult.Topic, enabled: Boolean, canChange: Boolean,
    onCommand: (TopicsCommand) -> Unit, onEdit: (TopicEdit) -> Unit,
) {
    val topic = page.topic
    val state = topic.row.state
    // A closed topic only accepts being reopened.
    val editable = page.writable && state != TopicState.CLOSED
    if (!page.writable) Text(stringResource(R.string.uia_topics_read_only))
    TopicHead(topic.row)
    if (topic.row.nextReviewAt == null) Text(stringResource(R.string.uia_topics_no_next_review))
    Body(R.string.uia_topics_objective, topic.objective)
    Entries(R.string.uia_topics_questions, topic.questions)
    Text(stringResource(R.string.uia_topics_hypotheses), style = MaterialTheme.typography.titleSmall)
    if (topic.hypotheses.isEmpty()) Text(stringResource(R.string.uia_topics_none))
    topic.hypotheses.forEach { hypothesis ->
        HorizontalDivider()
        HypothesisView(hypothesis)
        if (editable) {
            hypothesis.proposal?.let { proposal ->
                TextButton(enabled = canChange, onClick = {
                    onEdit(VerdictDraft(topic, hypothesis, proposal.status))
                }) { Text(stringResource(R.string.uia_topics_accept_proposal)) }
            }
            TextButton(enabled = canChange, onClick = {
                onEdit(VerdictDraft(topic, hypothesis, hypothesis.status))
            }) { Text(stringResource(R.string.uia_topics_review_hypothesis)) }
        }
    }
    HorizontalDivider()
    Body(R.string.uia_topics_baseline, topic.baseline)
    Entries(R.string.uia_topics_gaps, topic.gaps)
    Entries(R.string.uia_topics_stopping, topic.stopping)
    OutlinedButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Evidence) }) {
        Text(stringResource(R.string.uia_topics_show_evidence))
    }
    if (editable) {
        OutlinedButton(enabled = canChange, onClick = { onCommand(TopicsCommand.Checks) }) {
            Text(stringResource(R.string.uia_topics_add_evidence))
        }
        OutlinedButton(enabled = canChange, onClick = { onEdit(TopicDraft(topic)) }) {
            Text(stringResource(R.string.uia_topics_edit))
        }
    }
    if (page.writable) TopicState.entries.filter { it != state }.forEach { next ->
        // A closed topic is only reopened, never paused directly.
        if (state != TopicState.CLOSED || next == TopicState.ACTIVE) {
            OutlinedButton(enabled = canChange, onClick = { onCommand(TopicsCommand.SetState(next)) }) {
                Text(stringResource(when (next) {
                    TopicState.ACTIVE ->
                        if (state == TopicState.CLOSED) R.string.uia_topics_reopen else R.string.uia_topics_resume
                    TopicState.PAUSED -> R.string.uia_topics_pause
                    TopicState.CLOSED -> R.string.uia_topics_close
                }))
            }
        }
    }
    Text(stringResource(R.string.uia_topics_explained))
}

@Composable
private fun HypothesisView(hypothesis: Hypothesis) {
    Text(hypothesis.statement)
    Text(stringResource(R.string.uia_topics_status, stringResource(hypothesis.status.verdictLabel())))
    hypothesis.reason?.let { Text(stringResource(R.string.uia_topics_reason, it)) }
    hypothesis.reviewedAt?.let { Text(stringResource(R.string.uia_topics_decided_at, personalUiaTimestamp(it))) }
    if (hypothesis.needsReview) Text(stringResource(R.string.uia_topics_needs_review))
    Text(stringResource(
        R.string.uia_topics_evidence_counts, hypothesis.supporting.toString(), hypothesis.opposing.toString(),
    ))
    if (hypothesis.unavailable > 0u) Text(stringResource(
        R.string.uia_topics_evidence_lost, hypothesis.unavailable.toString(),
    ))
    hypothesis.proposal?.let { proposal ->
        Text(
            stringResource(R.string.uia_topics_proposal, stringResource(proposal.status.verdictLabel())),
            style = MaterialTheme.typography.titleSmall,
        )
        Text(stringResource(R.string.uia_topics_reason, proposal.reason))
        Text(stringResource(R.string.uia_topics_proposed_at, personalUiaTimestamp(proposal.proposedAt)))
    }
    if (hypothesis.history.isNotEmpty()) {
        Text(stringResource(R.string.uia_topics_history), style = MaterialTheme.typography.titleSmall)
        hypothesis.history.forEach { earlier ->
            Text(stringResource(
                R.string.uia_topics_history_step, stringResource(earlier.status.verdictLabel()),
                personalUiaTimestamp(earlier.at), stringResource(earlier.by.actorLabel()),
            ))
            Text(earlier.reason?.let { stringResource(R.string.uia_topics_reason, it) }
                ?: stringResource(R.string.uia_topics_initial_status))
        }
    }
}

@Composable
private fun EvidenceView(evidence: TopicEvidence) {
    HorizontalDivider()
    // Foreign text. It can be copied, but it never opens by itself.
    SelectionContainer { Text(evidence.url ?: stringResource(R.string.uia_topics_no_source)) }
    Text(stringResource(R.string.uia_topics_observed, personalUiaTimestamp(evidence.observedAt)))
    Text(evidenceSide(evidence.statement, evidence.stance, known = evidence.hypothesis == null || evidence.statement != null))
    Text(stringResource(when (evidence.state) {
        EvidenceState.AVAILABLE -> R.string.uia_topics_evidence_available
        EvidenceState.WITHDRAWN -> R.string.uia_topics_evidence_withdrawn
        EvidenceState.EXPIRED -> R.string.uia_topics_evidence_expired
    }))
}

@Composable
private fun evidenceSide(statement: String?, stance: Stance?, known: Boolean = true): String {
    val named = if (known) statement else stringResource(R.string.uia_topics_hypothesis_gone)
    return when {
        stance == null || named == null -> stringResource(R.string.uia_topics_side_none)
        stance == Stance.FOR -> stringResource(R.string.uia_topics_side_for, named)
        else -> stringResource(R.string.uia_topics_side_against, named)
    }
}

@Composable
private fun RunList(
    page: TopicsResult.Runs, topic: TopicDetail?, enabled: Boolean, canChange: Boolean,
    onCommand: (TopicsCommand) -> Unit,
) {
    var chosen by remember(page) { mutableStateOf<Int?>(null) }
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_topics_runs_empty))
    page.rows.forEachIndexed { index, run ->
        if (chosen == null || chosen == index) {
            HorizontalDivider()
            SelectionContainer { Text(run.url) }
            Text(stringResource(R.string.uia_topics_observed, personalUiaTimestamp(run.observedAt)))
            run.excerpt?.let {
                Text(stringResource(R.string.uia_topics_excerpt), style = MaterialTheme.typography.titleSmall)
                Text(it)
            }
            if (chosen == null) {
                TextButton(enabled = canChange, onClick = { chosen = index }) {
                    Text(stringResource(R.string.uia_topics_use_run))
                }
            } else {
                fun add(target: TopicTarget?) = onCommand(TopicsCommand.AddEvidence(index.toUInt(), target))
                Text(stringResource(R.string.uia_topics_choose_side), style = MaterialTheme.typography.titleSmall)
                OutlinedButton(enabled = canChange, onClick = { add(null) }) {
                    Text(stringResource(R.string.uia_topics_side_none))
                }
                topic?.hypotheses.orEmpty().forEach { hypothesis ->
                    Stance.entries.forEach { stance ->
                        OutlinedButton(enabled = canChange, onClick = { add(TopicTarget(hypothesis.id, stance)) }) {
                            Text(evidenceSide(hypothesis.statement, stance))
                        }
                    }
                }
                TextButton(onClick = { chosen = null }) { Text(stringResource(R.string.common_back)) }
            }
        }
    }
    if (page.more) OutlinedButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
    TextButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Checks) }) {
        Text(stringResource(R.string.uia_topics_other_check))
    }
    TextButton(enabled = enabled, onClick = { onCommand(TopicsCommand.Reload) }) {
        Text(stringResource(R.string.uia_topics_to_topic))
    }
}

/** The whole change in words, from the answer of the core and not from the draft. */
@Composable
private fun ChangeView(review: TopicsResult.Review, topic: TopicDetail?) {
    // The topic is only named if it is the one this change belongs to.
    topic?.takeIf { it.row.id == review.id }?.let {
        Text(stringResource(R.string.uia_topics_change_of, it.row.title), style = MaterialTheme.typography.titleSmall)
    }
    when (val change = review.change) {
        is TopicChange.Create -> {
            Text(stringResource(R.string.uia_topics_change_create), style = MaterialTheme.typography.titleSmall)
            ContentView(change.content)
        }
        is TopicChange.Save -> {
            Text(stringResource(R.string.uia_topics_change_save), style = MaterialTheme.typography.titleSmall)
            ContentView(change.content)
            if (change.removed.isNotEmpty()) Entries(R.string.uia_topics_removed, change.removed)
        }
        is TopicChange.ReviewHypothesis -> {
            Text(change.statement)
            Text(stringResource(R.string.uia_topics_new_status, stringResource(change.status.verdictLabel())))
            Text(stringResource(R.string.uia_topics_reason, change.reason))
        }
        is TopicChange.SetState ->
            Text(stringResource(R.string.uia_topics_new_state, stringResource(change.state.topicLabel())))
        is TopicChange.AddEvidence -> {
            Text(stringResource(R.string.uia_topics_add_evidence), style = MaterialTheme.typography.titleSmall)
            Text(change.url)
            Text(stringResource(R.string.uia_topics_observed, personalUiaTimestamp(change.observedAt)))
            Text(evidenceSide(change.statement, change.stance))
        }
    }
    Text(stringResource(R.string.uia_topics_explained))
}

@Composable
private fun ContentView(content: TopicContent) {
    Body(R.string.uia_topics_field_title, content.title)
    Body(R.string.uia_topics_objective, content.objective)
    Entries(R.string.uia_topics_questions, content.questions)
    Entries(R.string.uia_topics_hypotheses, content.hypotheses.map { it.statement })
    Body(R.string.uia_topics_baseline, content.baseline)
    Entries(R.string.uia_topics_gaps, content.gaps)
    Text(content.nextReviewAt?.let { stringResource(R.string.uia_topics_next_review, personalUiaTimestamp(it)) }
        ?: stringResource(R.string.uia_topics_no_next_review))
    Entries(R.string.uia_topics_stopping, content.stopping)
    Text(stringResource(R.string.uia_topics_save_explained))
}

@Composable
private fun TopicField(
    @StringRes label: Int, value: String, limit: Int, multiline: Boolean, writable: Boolean,
    optional: Boolean = false, onValue: (String) -> Unit,
) {
    val valid = (optional && value.isBlank()) || validOwnerText(value, limit, multiline)
    OutlinedTextField(
        value = value, onValueChange = onValue, readOnly = !writable, singleLine = !multiline,
        minLines = if (multiline) 3 else 1, maxLines = if (multiline) 10 else 1,
        label = { Text(stringResource(label)) }, isError = !valid && value.isNotEmpty(),
        modifier = Modifier.fillMaxWidth(), keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!valid && value.isNotEmpty()) Text(stringResource(R.string.uia_topics_text_rule, limit.toString()))
}

@Composable
private fun TopicLines(
    @StringRes label: Int, @StringRes add: Int, lines: SnapshotStateList<TopicLine>, writable: Boolean,
    onAdd: () -> Unit = { lines.add(TopicLine("")) },
) {
    Text(stringResource(label), style = MaterialTheme.typography.titleSmall)
    lines.forEachIndexed { index, line ->
        TopicField(label, line.text, LineBytes, multiline = false, writable) { line.text = it }
        if (line.fixed) Text(stringResource(R.string.uia_topics_hypothesis_fixed))
        // A second tap before the next frame must not remove the following entry.
        else if (writable) TextButton(onClick = { if (lines.getOrNull(index) === line) lines.removeAt(index) }) {
            Text(stringResource(R.string.uia_topics_remove_entry, (index + 1).toString()))
        }
    }
    if (writable) OutlinedButton(
        enabled = lines.size < TopicEntries, onClick = { if (lines.size < TopicEntries) onAdd() },
    ) { Text(stringResource(add)) }
}

@Composable
private fun TopicEditor(
    draft: TopicDraft, writable: Boolean, canPreview: Boolean, onPreview: (TopicContent) -> Unit,
) {
    var picking by remember(draft) { mutableStateOf(false) }
    TopicField(R.string.uia_topics_field_title, draft.title, TitleBytes, false, writable) { draft.title = it }
    TopicField(R.string.uia_topics_objective, draft.objective, BodyBytes, true, writable) { draft.objective = it }
    TopicLines(R.string.uia_topics_questions, R.string.uia_topics_add_question, draft.questions, writable)
    TopicLines(
        R.string.uia_topics_hypotheses, R.string.uia_topics_add_hypothesis, draft.hypotheses, writable,
        onAdd = draft::addHypothesis,
    )
    Text(stringResource(R.string.uia_topics_hypothesis_rule))
    TopicField(R.string.uia_topics_baseline, draft.baseline, BodyBytes, true, writable, optional = true) {
        draft.baseline = it
    }
    TopicLines(R.string.uia_topics_gaps, R.string.uia_topics_add_gap, draft.gaps, writable)
    TopicLines(R.string.uia_topics_stopping, R.string.uia_topics_add_stopping, draft.stopping, writable)
    Text(draft.nextReview?.let { stringResource(R.string.uia_topics_next_review, personalUiaTimestamp(it)) }
        ?: stringResource(R.string.uia_topics_no_next_review))
    if (writable) {
        OutlinedButton(onClick = { picking = true }) { Text(stringResource(R.string.uia_topics_pick_date)) }
        if (draft.nextReview != null) TextButton(onClick = { draft.nextReview = null }) {
            Text(stringResource(R.string.uia_topics_remove_date))
        }
    }
    Text(stringResource(R.string.uia_topics_explained))
    Text(stringResource(R.string.uia_topics_save_explained))
    val content = draft.content()
    val valid = validTopicContent(content)
    if (!valid) Text(stringResource(R.string.uia_topics_incomplete))
    OutlinedButton(enabled = canPreview && draft.changed && valid, onClick = { onPreview(draft.content()) }) {
        Text(stringResource(R.string.uia_topics_preview))
    }
    if (picking) ReviewDatePicker(draft.nextReview, onPicked = {
        picking = false
        draft.nextReview = it
    }, onClose = { picking = false })
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ReviewDatePicker(current: String?, onPicked: (String) -> Unit, onClose: () -> Unit) {
    val start = remember {
        val zone = ZoneId.systemDefault()
        val today = Instant.now().atZone(zone)
        // The calendar accepts only a limited range of years.
        val shown = current?.let { runCatching { Instant.parse(it).atZone(zone) }.getOrNull() }
            ?.takeIf { it.year in today.year - 50..today.year + 50 } ?: today
        shown.toLocalDate().atStartOfDay(ZoneOffset.UTC).toInstant().toEpochMilli()
    }
    val date = rememberDatePickerState(initialSelectedDateMillis = start)
    DatePickerDialog(
        onDismissRequest = onClose,
        confirmButton = {
            TextButton(enabled = date.selectedDateMillis != null, onClick = {
                date.selectedDateMillis?.let { onPicked(topicReviewStart(it, ZoneId.systemDefault())) }
            }) { Text(stringResource(R.string.uia_topics_pick_date)) }
        },
        dismissButton = { TextButton(onClick = onClose) { Text(stringResource(R.string.common_cancel)) } },
    ) {
        CompositionLocalProvider(LocalSaveableStateRegistry provides null) { DatePicker(state = date) }
    }
}

@Composable
private fun VerdictEditor(
    draft: VerdictDraft, writable: Boolean, canPreview: Boolean, onPreview: (Verdict, String) -> Unit,
) {
    HypothesisView(draft.hypothesis)
    HorizontalDivider()
    Verdict.entries.forEach { status ->
        Row(
            Modifier.fillMaxWidth().selectable(
                selected = draft.status == status, enabled = writable, role = Role.RadioButton,
                onClick = { draft.status = status },
            ),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            RadioButton(selected = draft.status == status, enabled = writable, onClick = null)
            Text(stringResource(status.verdictLabel()))
        }
    }
    TopicField(R.string.uia_topics_own_reason, draft.reason, ReasonBytes, false, writable) { draft.reason = it }
    Text(stringResource(R.string.uia_topics_own_reason_rule))
    OutlinedButton(
        enabled = canPreview && validOwnerText(draft.reason, ReasonBytes, multiline = false),
        onClick = { onPreview(draft.status, draft.reason) },
    ) { Text(stringResource(R.string.uia_topics_preview)) }
}

private fun TopicState.topicLabel() = when (this) {
    TopicState.ACTIVE -> R.string.uia_topics_state_active
    TopicState.PAUSED -> R.string.uia_topics_state_paused
    TopicState.CLOSED -> R.string.uia_topics_state_closed
}

private fun Verdict.verdictLabel() = when (this) {
    Verdict.OPEN -> R.string.uia_topics_status_open
    Verdict.SUPPORTED -> R.string.uia_topics_status_supported
    Verdict.WEAKENED -> R.string.uia_topics_status_weakened
    Verdict.REJECTED -> R.string.uia_topics_status_rejected
}

private fun Actor.actorLabel() = when (this) {
    Actor.OWNER -> R.string.uia_topics_actor_owner
    Actor.ASSISTANT -> R.string.uia_topics_actor_assistant
}
