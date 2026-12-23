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
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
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
import uniffi.harw_mobile_ffi.MobileOpenWork
import uniffi.harw_mobile_ffi.MobileOpenWorkState
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileProvisioningAssistant
import uniffi.harw_mobile_ffi.MobileProvisioningCommand as Command
import uniffi.harw_mobile_ffi.MobileProvisioningPage
import uniffi.harw_mobile_ffi.MobileProvisioningPolicyDifference
import uniffi.harw_mobile_ffi.MobileProvisioningRefusal
import uniffi.harw_mobile_ffi.MobileProvisioningResult as Outcome
import uniffi.harw_mobile_ffi.MobileRetirementArea
import uniffi.harw_mobile_ffi.MobileRetirementInventory

private const val NameBytes = 256
/** Each check opens its own connection, so it does not run every second. */
private const val PollMillis = 5_000L
private const val MaxPolls = 12

internal val personalUiaProvisioningSlot = PersonalUiaSlot(management = { PersonalUiaProvisioning(it) })

/** The host checks the name again and has the last word. */
internal fun provisioningNameValid(name: String): Boolean =
    name.trim() == name && validOwnerText(name, NameBytes, multiline = false)

/** One page with the time before its read. It owns the review of its reply. */
private class ProvisioningPage(
    val reply: MobileProvisioningPage, val content: Outcome, private val started: Long,
) {
    fun remaining(now: Long) = remainingPersonalUiaGrant(started, reply.validForMillis, now)
    fun live() = remaining(SystemClock.elapsedRealtime()) > 0L
}

private class ProvisioningWindow {
    /** Offers a next step and expires. */
    var page by mutableStateOf<ProvisioningPage?>(null)
    /** Offers no next step and stays readable. */
    var outcome by mutableStateOf<Outcome?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    /** Position of the definition that waits for a name. */
    var chosen by mutableStateOf<Int?>(null)
    var name by mutableStateOf("")
    /** Positions of the open work to end. All other work stays open. */
    var end by mutableStateOf<Set<Int>>(emptySet())
    var polls by mutableIntStateOf(0)

    fun forget() {
        chosen = null
        name = ""
        end = emptySet()
    }

    fun drop() {
        page?.reply?.review?.close()
        page = null
        forget()
    }

    fun clear() {
        running?.cancel()
        running = null
        outcome = null
        drop()
    }
}

/** Adds, updates or retires a UIA. An update can also be about the open one.
 * Every change is previewed and sent once. A lost answer stays unknown: the
 * request ID remains in memory only, and the owner checks it. After a restart
 * the host names the last request itself. */
@Composable
private fun PersonalUiaProvisioning(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<ProvisioningWindow?>(null) }
    // An older coordinator is noticed only on the first read.
    var unsupported by remember(access, entry.slot, entry.reference) { mutableStateOf(false) }
    /** Changes without a final answer, the newest last. Never saved and never logged. */
    var requests by remember(access, entry.slot, entry.reference) { mutableStateOf(emptyList<String>()) }
    /** What a change sent from here becomes, by its request ID. A status names no kind. */
    val sent = remember(access, entry.slot, entry.reference) { mutableMapOf<String, Outcome>() }
    fun pending() = requests.lastOrNull()
    // An older change without an answer stays and is checked after this one.
    fun track(request: String) {
        requests = requests - request + request
    }
    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            // An interrupted change keeps its request ID and offers the check.
            if (event == Lifecycle.Event.ON_PAUSE) close()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    // Each step uses the review of the shown page once. A change is sent once.
    fun step(window: ProvisioningWindow, command: Command, polled: Boolean = false) {
        if (active !== window || window.running != null || !latest.current() || !latest.idle()) return
        val writing = command == Command.Apply || command is Command.Resume
        val changing = writing || command is Command.Create || command is Command.Retire ||
            command is Command.Update
        if (changing && !latest.canChange()) return
        val loading = command == Command.Load
        val unbound = loading || command is Command.Status || command is Command.Resume
        val shown = if (unbound) null else window.page?.takeIf { it.live() } ?: return
        val review = if (shown == null) null else shown.reply.review ?: return
        val request = when (command) {
            Command.Apply -> shown?.reply?.requestId ?: return
            is Command.Resume -> command.requestId
            else -> null
        }
        if (unbound) window.drop() else window.page = null
        window.forget()
        // The job owns the review now and closes it after the call has returned.
        window.notice = null
        window.outcome = null
        window.writing = writing
        if (!polled) window.polls = 0
        if (request != null) track(request)
        if (command == Command.Apply && request != null) {
            shown?.content?.provisioningFinished()?.let { sent[request] = it }
        }
        val unread = if (writing) R.string.uia_provisioning_uncertain else R.string.uia_management_unavailable
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var unused: MobileProvisioningPage? = null
            try {
                val reply = access.provisioning(entry, command, review)
                unused = reply
                ensureActive()
                if (active !== window || (!writing && !latest.current())) return@launch
                if (reply == null) {
                    window.notice = unread
                    return@launch
                }
                val status = reply.status
                // Only an unconfirmed change can have arrived without an answer.
                val unsent = status == Status.REFRESH_REQUIRED || status == Status.DENIED ||
                    status == Status.UNSUPPORTED || status == Status.UNAVAILABLE
                if (command == Command.Apply && request != null && unsent) requests = requests - request
                when (status) {
                    Status.READY -> {
                        val answer = reply.result
                        val known = reply.requestId?.let { sent[it] }
                        val result = if (answer == Outcome.Done && known != null) known else answer
                        // Only a final answer about the open change ends its check. A
                        // refused continuation leaves the stored change open.
                        val settled = result != null && result.provisioningSettled() &&
                            !(command is Command.Resume && result == Outcome.Protected)
                        if (settled) reply.requestId?.let { requests = requests - it }
                        if (result == null) {
                            window.notice = unread
                        } else if (reply.review == null) {
                            window.outcome = result
                        } else {
                            val page = ProvisioningPage(reply, result, started)
                            if (page.live()) {
                                window.page = page
                                unused = null
                            } else {
                                window.notice = R.string.uia_provisioning_expired
                            }
                        }
                    }
                    Status.REVOKED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    // This answer came before any effect.
                    Status.REFRESH_REQUIRED -> {
                        if (loading) {
                            close()
                            latest.onRetire(managementNotice(status, null))
                        } else {
                            window.notice = R.string.uia_provisioning_expired
                        }
                    }
                    Status.DENIED -> window.notice = R.string.uia_provisioning_denied
                    Status.UNSUPPORTED -> {
                        unsupported = true
                        window.notice = R.string.uia_provisioning_not_offered
                    }
                    Status.BUSY, Status.UNAVAILABLE -> window.notice = managementNotice(status, null)
                    Status.UNCONFIRMED, Status.APPLIED -> window.notice = R.string.uia_provisioning_uncertain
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

    val unresolved = pending()
    if (unsupported && active == null && unresolved == null) return
    if (unresolved != null && active == null) Text(stringResource(R.string.uia_provisioning_uncertain))
    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = ProvisioningWindow()
            active = window
            step(window, pending()?.let { Command.Status(it) } ?: Command.Load)
        }
    }) {
        Text(stringResource(
            if (unresolved != null) R.string.uia_provisioning_check_status else R.string.uia_provisioning_title,
        ))
    }
    val window = active ?: return
    if (!props.current()) return
    // A running step has already taken the page out of the window.
    LaunchedEffect(window, window.page) {
        val shown = window.page ?: return@LaunchedEffect
        while (window.page === shown) {
            val remaining = shown.remaining(SystemClock.elapsedRealtime())
            if (remaining == 0L) {
                window.drop()
                window.notice = R.string.uia_provisioning_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val outcome = window.outcome
    // Only reads, only while this window is open, and only a few times.
    LaunchedEffect(window, outcome, window.polls, window.running) {
        val request = pending() ?: return@LaunchedEffect
        if (outcome !is Outcome.InProgress || outcome.interrupted) return@LaunchedEffect
        if (window.running != null || window.polls >= MaxPolls) return@LaunchedEffect
        delay(PollMillis)
        if (window.outcome !== outcome) return@LaunchedEffect
        window.polls += 1
        step(window, Command.Status(request), polled = true)
    }
    val page = window.page?.takeIf { it.live() }
    val content = page?.content
    val reviewed = content is Outcome.ReviewCreate || content is Outcome.ReviewRetire ||
        content is Outcome.ReviewUpdate
    fun dismiss() {
        if (!window.writing) close()
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_provisioning_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(
                        if (window.writing) R.string.uia_provisioning_working else R.string.uia_management_check,
                    ))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                val enabled = props.idle()
                val changes = enabled && props.canChange()
                if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                val last = pending() ?: (content as? Outcome.View)?.lastRequest
                when (content) {
                    is Outcome.View -> ViewRows(
                        window, content, enabled, changes,
                        onStep = { if (window.page === page) step(window, it) },
                    )
                    is Outcome.Inventory -> {
                        AssistantName(content.assistant)
                        LossRows(content.inventory, window.end, changes) { index ->
                            window.end = if (index in window.end) window.end - index else window.end + index
                        }
                        OutlinedButton(enabled = changes, onClick = {
                            val end = window.end.sorted().map { it.toUInt() }
                            if (window.page === page) step(window, Command.Retire(end))
                        }) { Text(stringResource(R.string.uia_provisioning_check)) }
                    }
                    is Outcome.ReviewCreate -> {
                        Text(
                            stringResource(R.string.uia_provisioning_new, content.name),
                            style = MaterialTheme.typography.titleSmall,
                        )
                        Text(stringResource(R.string.uia_provisioning_definition, content.definition))
                        Text(stringResource(
                            if (content.ownStorage) R.string.uia_provisioning_storage_independent
                            else R.string.uia_provisioning_storage_primary,
                        ))
                        Text(stringResource(R.string.uia_provisioning_no_access))
                    }
                    is Outcome.ReviewRetire -> {
                        AssistantName(content.assistant)
                        LossRows(content.inventory, content.end.map { it.toInt() }.toSet())
                    }
                    is Outcome.ReviewUpdate -> UpdateRows(content)
                    else -> window.outcome?.let { OutcomeText(it) }
                }
                val shown = window.outcome
                if (shown is Outcome.InProgress && shown.interrupted && last != null) {
                    OutlinedButton(enabled = changes, onClick = { step(window, Command.Resume(last)) }) {
                        Text(stringResource(R.string.uia_provisioning_resume))
                    }
                }
                if (last != null && !reviewed) {
                    OutlinedButton(enabled = enabled, onClick = {
                        // The host named this request, for example after a restart.
                        track(last)
                        step(window, Command.Status(last))
                    }) {
                        Text(stringResource(
                            if (content is Outcome.View) R.string.uia_provisioning_check_last
                            else R.string.uia_provisioning_check_status,
                        ))
                    }
                }
                OutlinedButton(enabled = enabled, onClick = { step(window, Command.Load) }) {
                    Text(stringResource(R.string.uia_provisioning_reload))
                }
            }
        },
        confirmButton = {
            if (reviewed) TextButton(
                enabled = window.running == null && props.idle() && props.canChange(),
                onClick = { if (window.page === page) step(window, Command.Apply) },
            ) {
                Text(stringResource(
                    when (content) {
                        is Outcome.ReviewCreate -> R.string.uia_provisioning_confirm_create
                        is Outcome.ReviewUpdate -> R.string.uia_provisioning_confirm_update
                        else -> R.string.uia_provisioning_confirm_retire
                    },
                ))
            }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = ::dismiss) {
                Text(stringResource(if (reviewed) R.string.directory_cancel else R.string.review_close))
            }
        },
    )
}

/** Whether nothing remains to check. An unknown request can still arrive. */
private fun Outcome.provisioningSettled(): Boolean = when (this) {
    is Outcome.InProgress, Outcome.Unknown, is Outcome.RightMissing -> false
    else -> true
}

/** The result of a reviewed change once the host has carried it out. */
private fun Outcome.provisioningFinished(): Outcome? = when (this) {
    is Outcome.ReviewCreate -> Outcome.Created
    is Outcome.ReviewRetire -> Outcome.Retired
    is Outcome.ReviewUpdate -> Outcome.Updated
    else -> null
}

/** The host no longer has the old content, so it knows no differences. */
private fun MobileProvisioningPolicyDifference.unknownContent(): Boolean =
    name == "previous_definition" && previous == null && current == "unknown"

@Composable
private fun ViewRows(
    window: ProvisioningWindow, view: Outcome.View, enabled: Boolean, changes: Boolean, onStep: (Command) -> Unit,
) {
    Text(stringResource(R.string.uia_provisioning_no_access))
    if (!view.writable) Text(stringResource(R.string.uia_provisioning_read_only))
    if (view.definitions.isEmpty()) Text(stringResource(R.string.uia_provisioning_no_definitions))
    view.definitions.forEachIndexed { index, row ->
        HorizontalDivider()
        Text(stringResource(R.string.uia_provisioning_identity, row.name, row.id), style = MaterialTheme.typography.titleSmall)
        row.description?.let { Text(it) }
        if (view.writable && window.chosen == index) {
            val valid = provisioningNameValid(window.name)
            OutlinedTextField(
                value = window.name, onValueChange = { window.name = it }, modifier = Modifier.fillMaxWidth(),
                enabled = changes, singleLine = true, isError = !valid,
                label = { Text(stringResource(R.string.uia_provisioning_name)) },
                supportingText = if (valid) null else {
                    { Text(stringResource(R.string.uia_provisioning_name_invalid)) }
                },
            )
            OutlinedButton(enabled = changes && valid, onClick = {
                onStep(Command.Create(index.toUInt(), window.name))
            }) { Text(stringResource(R.string.uia_provisioning_check_create)) }
        } else if (view.writable) {
            TextButton(enabled = changes, onClick = {
                window.chosen = index
                window.name = row.name
            }) { Text(stringResource(R.string.uia_provisioning_add, row.name)) }
        }
    }
    HorizontalDivider()
    if (view.more) OutlinedButton(enabled = enabled, onClick = { onStep(Command.More) }) {
        Text(stringResource(R.string.uia_provisioning_more))
    }
    // A later page can also have the installed definition of a UIA from the first.
    if (view.updates.isNotEmpty()) {
        Text(stringResource(R.string.uia_provisioning_updates), style = MaterialTheme.typography.titleSmall)
        Text(stringResource(R.string.uia_provisioning_update_hint))
        view.updates.forEachIndexed { index, row ->
            AssistantName(row.assistant)
            if (view.writable) {
                TextButton(enabled = changes, onClick = { onStep(Command.Update(index.toUInt())) }) {
                    Text(stringResource(
                        R.string.uia_provisioning_update, row.assistant.name ?: row.assistant.instanceId,
                    ))
                }
            }
        }
        HorizontalDivider()
    }
    // A later page does not list the other UIAs.
    val assistants = view.assistants ?: return
    Text(stringResource(R.string.uia_provisioning_others), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(
        R.string.uia_provisioning_change_hint,
        stringResource(R.string.uia_management_title), stringResource(R.string.uia_persona_editor_title),
    ))
    if (assistants.isEmpty()) Text(stringResource(R.string.uia_provisioning_no_others))
    assistants.forEachIndexed { index, row ->
        AssistantName(row)
        Text(stringResource(
            if (row.paused) R.string.uia_provisioning_paused else R.string.uia_provisioning_active,
        ))
        if (row.paused && view.writable) {
            TextButton(enabled = enabled, onClick = { onStep(Command.Inventory(index.toUInt())) }) {
                Text(stringResource(R.string.uia_provisioning_retire, row.name ?: row.instanceId))
            }
        }
    }
    HorizontalDivider()
}

/** Two UIAs can have the same name, so the exact ID is always shown too. */
@Composable
private fun AssistantName(row: MobileProvisioningAssistant) {
    val name = row.name ?: stringResource(R.string.uia_provisioning_unnamed)
    Text(
        stringResource(R.string.uia_provisioning_identity, name, row.instanceId),
        style = MaterialTheme.typography.titleSmall,
    )
}

/** The exact effect of a move to the installed definition. */
@Composable
private fun UpdateRows(review: Outcome.ReviewUpdate) {
    AssistantName(review.assistant)
    Text(stringResource(
        R.string.uia_provisioning_revision,
        review.definition, review.fromRevision.toString(), review.toRevision.toString(),
    ))
    Text(stringResource(R.string.uia_provisioning_update_keeps))
    Text(stringResource(R.string.uia_provisioning_update_restart))
    val (unknown, policy) = review.policy.partition { it.unknownContent() }
    if (unknown.isNotEmpty()) Text(stringResource(R.string.uia_provisioning_update_unknown))
    if (review.persona.isNotEmpty()) {
        Text(stringResource(R.string.uia_provisioning_update_persona), style = MaterialTheme.typography.titleSmall)
        PersonaChanges(review.persona, emptyList(), R.string.owner_unset)
    }
    if (policy.isNotEmpty()) {
        Text(stringResource(R.string.uia_provisioning_update_policy), style = MaterialTheme.typography.titleSmall)
        val unset = stringResource(R.string.owner_unset)
        policy.forEach { row ->
            Text(row.name, style = MaterialTheme.typography.titleSmall)
            Text(stringResource(R.string.uia_persona_editor_before, row.previous ?: unset))
            Text(stringResource(R.string.uia_persona_editor_after, row.current ?: unset))
        }
    }
    if (review.toolsAdded.isNotEmpty()) {
        Text(stringResource(R.string.uia_provisioning_tools_added, review.toolsAdded.joinToString(", ")))
    }
    if (review.toolsRemoved.isNotEmpty()) {
        Text(stringResource(R.string.uia_provisioning_tools_removed, review.toolsRemoved.joinToString(", ")))
    }
    // Unknown never means unchanged.
    if (unknown.isEmpty() && review.persona.isEmpty() && policy.isEmpty() &&
        review.toolsAdded.isEmpty() && review.toolsRemoved.isEmpty()
    ) {
        Text(stringResource(R.string.uia_provisioning_update_none))
    }
    val disclosures = review.disclosuresEnded.toUInt()
    val grants = review.grantsEnded.toUInt()
    CountRow(R.string.uia_provisioning_disclosures, disclosures)
    CountRow(R.string.uia_provisioning_grants, grants)
    if (disclosures > 0u || grants > 0u) Text(stringResource(R.string.uia_provisioning_approve_again))
    if (review.own) Text(stringResource(R.string.uia_provisioning_update_own))
}

/** Everything that a retirement affects, then what stays. Some affected records
 * stay too, so the counts are not called ended. Unknown is never shown as zero. */
@Composable
private fun LossRows(
    inventory: MobileRetirementInventory, end: Set<Int>, enabled: Boolean = false, onChoose: ((Int) -> Unit)? = null,
) {
    val (stored, affected) = inventory.counts.partition {
        it.area == MobileRetirementArea.EXPORTS || it.area == MobileRetirementArea.RECOVERY
    }
    Text(stringResource(R.string.uia_provisioning_affected), style = MaterialTheme.typography.titleSmall)
    affected.forEach { CountRow(it.area.provisioningLabel(), it.count) }
    CountRow(R.string.uia_provisioning_open_work, inventory.openWorkTotal)
    inventory.openWork.forEachIndexed { index, row ->
        WorkRow(index, row, index in end)
        if (onChoose != null && inventory.complete && !row.keepOnly) {
            TextButton(enabled = enabled, onClick = { onChoose(index) }) {
                Text(stringResource(
                    if (index in end) R.string.uia_provisioning_choose_keep else R.string.uia_provisioning_choose_end,
                    index + 1,
                ))
            }
        }
    }
    val total = inventory.openWorkTotal
    if (total != null && total > inventory.openWork.size.toUInt()) {
        Text(stringResource(R.string.uia_provisioning_partial))
    }
    if (inventory.openWork.isNotEmpty()) Text(stringResource(R.string.uia_provisioning_keep_effect))
    Text(stringResource(R.string.uia_provisioning_ends))
    Text(stringResource(R.string.uia_provisioning_stays), style = MaterialTheme.typography.titleSmall)
    stored.forEach { CountRow(it.area.provisioningLabel(), it.count) }
    Text(stringResource(R.string.uia_provisioning_final), style = MaterialTheme.typography.titleSmall)
    if (!inventory.complete) Text(stringResource(R.string.uia_provisioning_incomplete))
}

@Composable
private fun CountRow(label: Int, count: UInt?) {
    val shown = count?.toString() ?: stringResource(R.string.uia_provisioning_count_unknown)
    Text(stringResource(R.string.uia_provisioning_count, stringResource(label), shown))
}

@Composable
private fun WorkRow(index: Int, row: MobileOpenWork, ends: Boolean) {
    Text(stringResource(R.string.uia_provisioning_work_item, index + 1, stringResource(row.state.provisioningLabel())))
    Text(
        stringResource(
            if (row.keepOnly) R.string.uia_provisioning_keep_only
            else if (ends) R.string.uia_provisioning_end
            else R.string.uia_provisioning_keep,
        ),
        style = MaterialTheme.typography.bodySmall,
    )
}

/** An answer without a next step on its page. */
@Composable
private fun OutcomeText(outcome: Outcome) {
    when (outcome) {
        is Outcome.Inventory -> {
            AssistantName(outcome.assistant)
            LossRows(outcome.inventory, emptySet())
        }
        Outcome.Created -> Text(stringResource(R.string.uia_provisioning_created))
        Outcome.Retired -> Text(stringResource(R.string.uia_provisioning_retired))
        Outcome.Updated -> Text(stringResource(R.string.uia_provisioning_updated))
        Outcome.Done -> Text(stringResource(R.string.uia_provisioning_done))
        is Outcome.InProgress -> Text(stringResource(
            if (outcome.interrupted) R.string.uia_provisioning_interrupted else R.string.uia_provisioning_progress,
        ))
        Outcome.Unknown -> Text(stringResource(R.string.uia_provisioning_unknown))
        is Outcome.Refused -> Text(stringResource(outcome.reason.provisioningLabel()))
        Outcome.Changed -> Text(stringResource(R.string.uia_provisioning_changed))
        Outcome.Protected -> Text(stringResource(R.string.uia_provisioning_protected))
        is Outcome.UpdateProtected -> {
            Text(stringResource(R.string.uia_provisioning_protected))
            Text(stringResource(R.string.uia_provisioning_update_right))
            // Runs on the server only. It is shown and never executed here.
            SelectionContainer { Text(outcome.command, fontFamily = FontFamily.Monospace) }
        }
        is Outcome.RightMissing -> {
            Text(stringResource(R.string.uia_provisioning_no_right))
            // Runs on the server only. It is shown and never executed here.
            SelectionContainer { Text(outcome.command, fontFamily = FontFamily.Monospace) }
            Text(stringResource(R.string.uia_provisioning_right_until))
        }
        // These always come with a review and are shown as a page.
        is Outcome.View, is Outcome.ReviewCreate, is Outcome.ReviewRetire, is Outcome.ReviewUpdate ->
            Text(stringResource(R.string.uia_management_unavailable))
    }
}

internal fun MobileRetirementArea.provisioningLabel(): Int = when (this) {
    MobileRetirementArea.DEVICE_GRANTS -> R.string.uia_provisioning_area_device_grants
    MobileRetirementArea.PEER_GRANTS -> R.string.uia_provisioning_area_peer_grants
    MobileRetirementArea.GROUPS -> R.string.uia_provisioning_area_groups
    MobileRetirementArea.TRIGGERS -> R.string.uia_provisioning_area_triggers
    MobileRetirementArea.OUTREACH -> R.string.uia_provisioning_area_outreach
    MobileRetirementArea.DEFENSE -> R.string.uia_provisioning_area_defense
    MobileRetirementArea.SHARED -> R.string.uia_provisioning_area_shared
    MobileRetirementArea.EXPORTS -> R.string.uia_provisioning_area_exports
    MobileRetirementArea.RECOVERY -> R.string.uia_provisioning_area_recovery
}

internal fun MobileOpenWorkState.provisioningLabel(): Int = when (this) {
    MobileOpenWorkState.QUEUED -> R.string.uia_provisioning_state_queued
    MobileOpenWorkState.RUNNING -> R.string.uia_provisioning_state_running
    MobileOpenWorkState.WAITING -> R.string.uia_provisioning_state_waiting
    MobileOpenWorkState.UNCERTAIN -> R.string.uia_provisioning_state_uncertain
}

internal fun MobileProvisioningRefusal.provisioningLabel(): Int = when (this) {
    MobileProvisioningRefusal.DEFINITION_NOT_INSTALLED -> R.string.uia_provisioning_refused_definition
    MobileProvisioningRefusal.NAME_NOT_ALLOWED -> R.string.uia_provisioning_refused_name
    MobileProvisioningRefusal.MODEL_NOT_OFFERED -> R.string.uia_provisioning_refused_model
    MobileProvisioningRefusal.NOT_PAUSED -> R.string.uia_provisioning_refused_not_paused
    MobileProvisioningRefusal.INVENTORY_INCOMPLETE -> R.string.uia_provisioning_refused_inventory
    MobileProvisioningRefusal.TOO_MANY_INSTANCES -> R.string.uia_provisioning_refused_full
    MobileProvisioningRefusal.NOT_SUPPORTED -> R.string.uia_provisioning_refused_not_supported
}
