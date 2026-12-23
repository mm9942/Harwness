package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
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
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileResultDecisionAnswer
import uniffi.harw_mobile_ffi.MobileResultDecisionCommand as Command
import uniffi.harw_mobile_ffi.MobileResultDecisionContent as Content
import uniffi.harw_mobile_ffi.MobileResultDecisionGap as Gap
import uniffi.harw_mobile_ffi.MobileResultDecisionKind as Decision
import uniffi.harw_mobile_ffi.MobileResultDecisionOutcome as CheckOutcome
import uniffi.harw_mobile_ffi.MobileResultDecisionOutput
import uniffi.harw_mobile_ffi.MobileResultDecisionPage
import uniffi.harw_mobile_ffi.MobileResultDecisionRecord
import uniffi.harw_mobile_ffi.MobileResultDecisionResult as Outcome

private const val NoteBytes = 1024

internal val personalUiaResultDecisionSlot = PersonalUiaSlot(content = { PersonalUiaResultDecision(it) })

/** An empty note is allowed, except for a question. */
internal fun resultDecisionNoteValid(decision: Decision, note: String): Boolean =
    if (note.isBlank()) decision != Decision.CLARIFICATION_REQUESTED && note.length <= NoteBytes
    else validOwnerText(note, NoteBytes, multiline = true)

/** One page with the time before its read. It owns the review of its reply. */
private class DecisionPage(
    val reply: MobileResultDecisionPage, val content: Outcome, private val started: Long,
) {
    fun remaining(now: Long) = remainingPersonalUiaGrant(started, reply.validForMillis, now)
    fun live() = remaining(SystemClock.elapsedRealtime()) > 0L
}

private class DecisionWindow {
    var page by mutableStateOf<DecisionPage?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var note by mutableStateOf("")
    var notice by mutableStateOf<Int?>(null)
    /** The stored decision. It stays readable after its page expired. */
    var saved by mutableStateOf<Outcome.Applied?>(null)
    /** The chat did not take the message, so the owner can copy it. */
    var copy by mutableStateOf(false)

    fun drop() {
        page?.reply?.review?.close()
        page = null
    }

    fun clear() {
        running?.cancel()
        running = null
        note = ""
        saved = null
        drop()
    }
}

/** Shows and compares finished results and stores decisions. It never sends a
 * message, and no decision changes or informs another server. No saved state,
 * automatic retry or background refresh: after each decision the owner reloads
 * the list. */
@Composable
private fun PersonalUiaResultDecision(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<DecisionWindow?>(null) }
    // An older coordinator is noticed only on the first read.
    var unsupported by remember(access, entry.slot, entry.reference) { mutableStateOf(false) }
    fun close() {
        val window = active ?: return
        active = null
        window.clear()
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

    // Each step uses the review of the shown page once. A confirmation is sent
    // once, and a lost answer stays uncertain.
    fun step(window: DecisionWindow, command: Command) {
        if (active !== window || window.running != null || !latest.current() || !latest.idle()) return
        val writing = command == Command.Confirm
        if ((writing || command is Command.Preview) && !latest.canChange()) return
        val loading = command == Command.Load
        val review = if (loading) null else {
            window.page?.takeIf { it.live() }?.reply?.review ?: return
        }
        if (loading) window.drop() else window.page = null
        if (loading || command is Command.Open) window.note = ""
        // The job owns the review now and closes it after the call has returned.
        window.notice = null
        window.saved = null
        window.copy = false
        window.writing = writing
        val unread = if (writing) R.string.uia_result_decision_uncertain else R.string.uia_management_unavailable
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var unused: MobileResultDecisionPage? = null
            try {
                val reply = access.resultDecision(entry, command, review)
                unused = reply
                ensureActive()
                if (active !== window || (!writing && !latest.current())) return@launch
                if (reply == null) {
                    window.notice = unread
                    return@launch
                }
                when (val status = reply.status) {
                    Status.READY -> {
                        val result = reply.result
                        val page = if (result == null || writing) null else DecisionPage(reply, result, started)
                        when (result) {
                            Outcome.Missing -> window.notice = R.string.uia_result_decision_missing
                            is Outcome.Unavailable -> window.notice = result.gap.resultDecisionLabel()
                            Outcome.Incomparable -> window.notice = R.string.uia_result_decision_incomparable
                            is Outcome.Conflict -> window.notice =
                                if (result.gone) R.string.uia_result_decision_gone else R.string.uia_result_decision_conflict
                            Outcome.Protected -> window.notice = R.string.uia_result_decision_protected
                            is Outcome.Applied -> {
                                if (writing) { window.saved = result } else { window.notice = unread }
                            }
                            is Outcome.Results, is Outcome.View, is Outcome.Comparison,
                            is Outcome.Review, null -> {
                                if (page == null) {
                                    window.notice = unread
                                } else if (page.live()) {
                                    window.page = page
                                    unused = null
                                } else {
                                    window.notice = R.string.uia_result_decision_expired
                                }
                            }
                        }
                    }
                    Status.REVOKED -> {
                        if (writing) {
                            window.notice = unread
                        } else {
                            close()
                            latest.onRetire(managementNotice(status, null))
                        }
                    }
                    // This answer came before any effect.
                    Status.REFRESH_REQUIRED -> {
                        if (loading) {
                            close()
                            latest.onRetire(managementNotice(status, null))
                        } else {
                            window.notice = R.string.uia_result_decision_expired
                        }
                    }
                    Status.DENIED -> window.notice = R.string.uia_result_decision_denied
                    Status.UNSUPPORTED -> {
                        unsupported = true
                        window.notice = R.string.uia_result_decision_unsupported
                    }
                    Status.BUSY, Status.UNAVAILABLE -> window.notice = managementNotice(status, null)
                    Status.UNCONFIRMED, Status.APPLIED -> window.notice = unread
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = unread
            } finally {
                review?.close()
                unused?.review?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    if (unsupported && active == null) return
    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = DecisionWindow()
            active = window
            step(window, Command.Load)
        }
    }) { Text(stringResource(R.string.uia_result_decision_title)) }
    val window = active ?: return
    if (!props.current()) return
    // A running step has already taken the page out of the window.
    LaunchedEffect(window, window.page) {
        val shown = window.page ?: return@LaunchedEffect
        while (window.page === shown) {
            val remaining = shown.remaining(SystemClock.elapsedRealtime())
            if (remaining == 0L) {
                window.drop()
                window.notice = R.string.uia_result_decision_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val page = window.page?.takeIf { it.live() }
    val reviewed = page?.content is Outcome.Review
    fun dismiss() {
        if (!window.writing) close()
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_result_decision_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_result_decision_working else R.string.uia_management_check,
                    ))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                val enabled = props.idle()
                val changes = enabled && props.canChange()
                window.saved?.let { saved ->
                    SavedDecision(saved, window.copy) { message ->
                        // Only a draft. The owner sends it or does not.
                        if (latest.current() && latest.onDraft?.invoke(message) == true) {
                            close()
                        } else {
                            window.copy = true
                        }
                    }
                }
                when (val content = page?.content) {
                    is Outcome.Results -> ResultRows(content, enabled) {
                        if (window.page === page) step(window, Command.Open(it.toUInt()))
                    }
                    is Outcome.View -> {
                        ResultView(content)
                        if (page?.reply?.review == null) {
                            Text(stringResource(R.string.uia_result_decision_read_only))
                        } else {
                            if (content.comparable) {
                                OutlinedButton(enabled = enabled, onClick = {
                                    if (window.page === page) step(window, Command.Compare)
                                }) { Text(stringResource(R.string.uia_teams_compare)) }
                            }
                            if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                            DecisionInput(
                                window.note, changes, elsewhere = content.server != null,
                                onNote = { window.note = it },
                            ) { decision ->
                                val note = window.note.takeUnless { it.isBlank() }
                                if (window.page === page && resultDecisionNoteValid(decision, window.note)) {
                                    step(window, Command.Preview(decision, note))
                                }
                            }
                        }
                    }
                    is Outcome.Comparison -> ComparisonFacts(content, enabled) {
                        if (window.page === page) step(window, Command.Open(it.toUInt()))
                    }
                    is Outcome.Review -> {
                        content.server?.let { Text(stringResource(R.string.uia_result_decision_server, it)) }
                        Text(
                            stringResource(content.decision.resultDecisionLabel()),
                            style = MaterialTheme.typography.titleSmall,
                        )
                        Text(content.note ?: stringResource(R.string.uia_result_decision_no_note))
                        DecisionEffect(elsewhere = content.server != null)
                        if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    }
                    else -> Unit
                }
                OutlinedButton(enabled = enabled, onClick = { step(window, Command.Load) }) {
                    Text(stringResource(
                        if (page?.content is Outcome.Results || page == null && window.saved == null) {
                            R.string.uia_result_decision_reload
                        } else {
                            R.string.uia_result_decision_list
                        },
                    ))
                }
            }
        },
        confirmButton = {
            if (reviewed) TextButton(
                enabled = window.running == null && props.idle() && props.canChange(),
                onClick = { if (window.page === page) step(window, Command.Confirm) },
            ) { Text(stringResource(R.string.uia_result_decision_save)) }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = ::dismiss) {
                Text(stringResource(if (reviewed) R.string.directory_cancel else R.string.review_close))
            }
        },
    )
}

@Composable
private fun ResultRows(page: Outcome.Results, enabled: Boolean, onOpen: (Int) -> Unit) {
    if (page.ownOnly) Text(stringResource(R.string.uia_result_decision_own_only))
    if (page.restricted) Text(stringResource(R.string.uia_result_decision_restricted))
    if (page.partial) Text(stringResource(R.string.uia_result_decision_partial))
    else if (page.rows.isEmpty()) Text(stringResource(
        if (page.ownOnly) R.string.uia_result_decision_empty_own else R.string.uia_result_decision_empty,
    ))
    val servers = page.rows.any { it.server != null }
    page.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        val from = row.from
        Text(
            row.title ?: if (from == null) stringResource(R.string.uia_result_decision_untitled)
            else stringResource(R.string.uia_result_decision_from, from),
            style = MaterialTheme.typography.titleSmall,
        )
        if (servers) ServerLine(row.server)
        Text(stringResource(
            if (row.decided) R.string.uia_result_decision_decided else R.string.uia_result_decision_undecided,
        ))
        Text(personalUiaTimestamp(row.updatedAt), style = MaterialTheme.typography.bodySmall)
        if (row.canOpen) TextButton(enabled = enabled, onClick = { onOpen(index) }) {
            Text(stringResource(R.string.uia_result_decision_open))
        }
    }
    HorizontalDivider()
}

/** Assistants on two servers can have the same name. */
@Composable
private fun ServerLine(server: String?) {
    Text(
        if (server == null) stringResource(R.string.uia_result_decision_here)
        else stringResource(R.string.uia_result_decision_server, server),
        style = MaterialTheme.typography.bodySmall,
    )
}

@Composable
private fun ResultView(view: Outcome.View) {
    // Also shown if the host left the content out.
    view.server?.let { Text(stringResource(R.string.uia_result_decision_server, it)) }
    when (val content = view.content) {
        null -> Text(stringResource(R.string.uia_result_decision_no_content))
        is Content.Cycle -> {
            Text(stringResource(R.string.uia_result_decision_goal), style = MaterialTheme.typography.titleSmall)
            Text(content.objective)
            // The host counts far below this limit.
            val count = content.verifiedCriteria.coerceAtMost(Int.MAX_VALUE.toUInt()).toInt()
            Text(pluralStringResource(R.plurals.uia_result_decision_checks, count, count))
            content.criteria.forEach { Text("• $it", style = MaterialTheme.typography.bodySmall) }
        }
        is Content.Contribution -> {
            Text(
                stringResource(R.string.uia_result_decision_from, content.from),
                style = MaterialTheme.typography.titleSmall,
            )
            val output = content.output
            if (output == null) Text(stringResource(R.string.uia_result_decision_artifact)) else ForeignText(output)
        }
        is Content.Peer -> {
            val small = MaterialTheme.typography.bodySmall
            Text(stringResource(R.string.uia_result_decision_evidence), style = MaterialTheme.typography.labelMedium)
            Text(
                stringResource(R.string.uia_result_decision_from, content.from),
                style = MaterialTheme.typography.titleSmall,
            )
            Text(stringResource(teamKindLabel(content.kind)), style = small)
            Text(
                stringResource(R.string.uia_result_decision_state, stringResource(content.state.workListLabel())),
                style = small,
            )
            Text(
                stringResource(R.string.uia_result_decision_receipt, content.receipt),
                style = small, fontFamily = FontFamily.Monospace,
            )
            val output = content.output
            if (output == null) Text(stringResource(R.string.uia_result_decision_no_content)) else ForeignText(output)
        }
    }
    HorizontalDivider()
    val current = view.current
    if (current == null) {
        Text(stringResource(R.string.uia_result_decision_undecided), style = MaterialTheme.typography.titleSmall)
    } else {
        Text(stringResource(R.string.uia_result_decision_current), style = MaterialTheme.typography.titleSmall)
        DecisionFacts(current)
    }
    if (view.history.isNotEmpty()) {
        Text(stringResource(R.string.uia_result_decision_history), style = MaterialTheme.typography.titleSmall)
        view.history.forEach { DecisionFacts(it) }
    }
    HorizontalDivider()
}

/** Every answer to one task next to each other. No answer is preferred, and one without a result says why. */
@Composable
private fun ComparisonFacts(found: Outcome.Comparison, enabled: Boolean, onOpen: (Int) -> Unit) {
    Text(stringResource(R.string.uia_teams_comparison), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_teams_compare_hint))
    if (found.partial) Text(stringResource(R.string.uia_result_decision_partial))
    else if (found.rows.size == 1) Text(stringResource(R.string.uia_teams_compare_single))
    found.criteria.forEachIndexed { index, criterion ->
        Text("• $criterion")
        if (index.toUInt() in found.disagreements) {
            Text(stringResource(R.string.uia_teams_mark_disagreement), style = MaterialTheme.typography.labelMedium)
        }
    }
    found.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        AnswerFacts(found.criteria, row)
        if (row.canOpen) TextButton(enabled = enabled, onClick = { onOpen(index) }) {
            Text(stringResource(R.string.uia_result_decision_open))
        }
    }
    HorizontalDivider()
}

@Composable
private fun AnswerFacts(criteria: List<String>, row: MobileResultDecisionAnswer) {
    Text(
        stringResource(R.string.uia_result_decision_from, row.from),
        style = MaterialTheme.typography.titleSmall,
    )
    ServerLine(row.server)
    if (row.asked) Text(stringResource(R.string.uia_result_decision_asked))
    val gap = row.gap
    val output = row.output
    when {
        gap != null -> Text(stringResource(gap.resultDecisionLabel()))
        // Its checks already hold every outcome.
        output != null -> ForeignText(output)
        else -> {
            criteria.zip(row.outcomes).forEach { (criterion, outcome) ->
                Text("$criterion: ${stringResource(outcome.resultDecisionLabel())}")
            }
            Text(stringResource(R.string.uia_teams_compare_omitted))
        }
    }
}

/** Untrusted text of another assistant: plain, and always with its label. */
@Composable
private fun ForeignText(output: MobileResultDecisionOutput) {
    Text(stringResource(R.string.uia_result_decision_foreign), style = MaterialTheme.typography.labelMedium)
    TextRows(R.string.uia_result_decision_findings, output.findings)
    TextRows(R.string.uia_result_decision_limitations, output.limitations)
    TextRows(R.string.uia_result_decision_questions, output.openQuestions)
    if (output.checks.isEmpty()) return
    Text(stringResource(R.string.uia_result_decision_assessment), style = MaterialTheme.typography.titleSmall)
    output.checks.forEach { check ->
        Text("${check.criterion}: ${stringResource(check.outcome.resultDecisionLabel())}")
        check.note?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
    }
}

@Composable
private fun TextRows(label: Int, rows: List<String>) {
    if (rows.isEmpty()) return
    Text(stringResource(label), style = MaterialTheme.typography.titleSmall)
    rows.forEach { Text("• $it") }
}

@Composable
private fun DecisionFacts(record: MobileResultDecisionRecord) {
    val small = MaterialTheme.typography.bodySmall
    Text(stringResource(record.decision.resultDecisionLabel()))
    record.note?.let { Text(it) }
    Text(personalUiaTimestamp(record.decidedAt), style = small)
    Text(
        stringResource(R.string.uia_result_decision_receipt, record.receipt),
        style = small, fontFamily = FontFamily.Monospace,
    )
}

@Composable
private fun DecisionEffect(elsewhere: Boolean) {
    Text(stringResource(R.string.uia_result_decision_effect))
    if (elsewhere) Text(stringResource(R.string.uia_result_decision_effect_elsewhere))
}

@Composable
private fun DecisionInput(
    note: String, enabled: Boolean, elsewhere: Boolean, onNote: (String) -> Unit, onPreview: (Decision) -> Unit,
) {
    val blank = note.isBlank()
    val valid = resultDecisionNoteValid(Decision.ACCEPTED, note)
    DecisionEffect(elsewhere)
    OutlinedTextField(
        value = note, onValueChange = onNote, modifier = Modifier.fillMaxWidth(), enabled = enabled,
        label = { Text(stringResource(R.string.uia_result_decision_note)) },
        isError = !valid, minLines = 2, maxLines = 6,
        supportingText = {
            Text(stringResource(
                if (valid) R.string.uia_result_decision_note_hint else R.string.uia_result_decision_note_invalid,
            ))
        },
    )
    OutlinedButton(enabled = enabled && valid, onClick = { onPreview(Decision.ACCEPTED) }) {
        Text(stringResource(R.string.uia_result_decision_accept))
    }
    OutlinedButton(enabled = enabled && valid, onClick = { onPreview(Decision.REJECTED) }) {
        Text(stringResource(R.string.uia_result_decision_reject))
    }
    OutlinedButton(enabled = enabled && valid && !blank, onClick = { onPreview(Decision.CLARIFICATION_REQUESTED) }) {
        Text(stringResource(R.string.uia_result_decision_ask))
    }
}

@Composable
private fun SavedDecision(saved: Outcome.Applied, copy: Boolean, onDraft: (String) -> Unit) {
    Text(stringResource(
        if (saved.replay) R.string.uia_result_decision_replayed else R.string.uia_result_decision_saved,
    ))
    val server = saved.server
    if (server != null) Text(stringResource(R.string.uia_result_decision_server, server))
    DecisionFacts(saved.record)
    val note = saved.record.note
    if (saved.record.decision != Decision.CLARIFICATION_REQUESTED || note == null) return
    val message = if (server == null) stringResource(R.string.uia_result_decision_message, note)
        else stringResource(R.string.uia_result_decision_message_elsewhere, server, note)
    if (copy) {
        Text(stringResource(R.string.uia_result_decision_copy))
        SelectionContainer { Text(message) }
    } else {
        Text(stringResource(
            if (server == null) R.string.uia_result_decision_unsent else R.string.uia_result_decision_unsent_elsewhere,
        ))
        OutlinedButton(onClick = { onDraft(message) }) {
            Text(stringResource(R.string.uia_result_decision_draft))
        }
    }
}

internal fun Decision.resultDecisionLabel(): Int = when (this) {
    Decision.ACCEPTED -> R.string.uia_result_decision_accepted
    Decision.REJECTED -> R.string.uia_result_decision_rejected
    Decision.CLARIFICATION_REQUESTED -> R.string.uia_result_decision_clarification
}

/** Work without a readable result. None of these is an empty result. */
internal fun Gap.resultDecisionLabel(): Int = when (this) {
    Gap.MISSING -> R.string.uia_result_decision_gap_missing
    Gap.DAMAGED -> R.string.uia_result_decision_gap_damaged
    Gap.UNCONFIRMED -> R.string.uia_result_decision_gap_unconfirmed
    Gap.OPEN -> R.string.uia_result_decision_gap_open
    Gap.FAILED -> R.string.uia_result_decision_gap_failed
    Gap.CANCELLED -> R.string.uia_result_decision_gap_cancelled
}

internal fun CheckOutcome.resultDecisionLabel(): Int = when (this) {
    CheckOutcome.MET -> R.string.uia_result_decision_met
    CheckOutcome.NOT_MET -> R.string.uia_result_decision_not_met
    CheckOutcome.UNRESOLVED -> R.string.uia_result_decision_unresolved
}
