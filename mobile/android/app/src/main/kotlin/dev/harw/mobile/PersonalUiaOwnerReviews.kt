package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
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
import uniffi.harw_mobile_ffi.MobileAutomationView
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileRunNowState
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerPage as Response
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

internal fun Command.writesOwnerState(): Boolean = when (this) {
    is Command.Suggest, Command.Outreach, Command.Scheduling, Command.PreviewWatch, Command.PreviewStop,
    is Command.PreviewQuiet, is Command.PreviewWithdraw, is Command.PreviewPause,
    is Command.PreviewReminder, is Command.ReminderNotes, is Command.PreviewSchedulePause,
    is Command.PreviewScheduleCancel, is Command.PreviewSnooze,
    Command.Learning, Command.Memory, Command.Planning, Command.Next,
    Command.SharedMemory, is Command.OpenShared, is Command.PreviewSharedGrant, Command.MemoryProfile,
    Command.MemoryGrants, is Command.PreviewMemoryGrant,
    Command.MemorySettings, is Command.PreviewMemorySettings,
    Command.PreviewMemoryRescan, Command.MemoryRescanStatus,
    Command.PreviewBroadMemoryRescan, Command.BroadMemoryRescanStatus,
    is Command.Search, is Command.Get, is Command.PreviewGoal, is Command.PreviewTask,
    Command.GoalDraft, is Command.PreviewGoalEdit, is Command.PreviewGoalCreate, Command.PreviewGoalActivate -> false
    is Command.Automation -> step.changesSchedule()
    Command.SaveSuggestion, Command.ConfirmSchedule, Command.ConfirmOutreach, Command.ConfirmPlan, is Command.Decide, is Command.Create, is Command.Update,
    is Command.Forget, is Command.Revoke, is Command.Select,
    is Command.CreateShared, Command.ConfirmSharedGrant, is Command.WithdrawShared,
    is Command.ConfirmMemoryGrant, is Command.WithdrawMemoryGrant, Command.ConfirmMemorySettings,
    is Command.SelectMemoryProfile, Command.RescanMemory,
    Command.BroadRescanMemory, Command.CancelBroadMemoryRescan -> true
}

private fun Command.isBroadCloudMemoryRescan(): Boolean = when (this) {
    Command.PreviewBroadMemoryRescan, Command.BroadRescanMemory,
    Command.BroadMemoryRescanStatus, Command.CancelBroadMemoryRescan -> true
    else -> false
}

internal fun Command.isCloudMemoryRescan(): Boolean =
    this === Command.PreviewMemoryRescan || this === Command.RescanMemory || this === Command.MemoryRescanStatus ||
        isBroadCloudMemoryRescan()

/** Kotlin keeps the visible sequence; Rust retains and checks the actual authority. */
internal fun Command.matchesCloudMemoryPage(result: Outcome?): Boolean = when (this) {
    Command.PreviewMemoryRescan -> (result as? Outcome.Sources)?.cloudRescanTarget() != null
    Command.RescanMemory -> result is Outcome.MemoryRescanPreview
    Command.MemoryRescanStatus -> result === Outcome.MemoryRescanPending
    Command.PreviewBroadMemoryRescan -> (result as? Outcome.Sources)?.broadCloudRescanTarget() != null
    Command.BroadRescanMemory -> result is Outcome.BroadMemoryRescanPreview
    Command.BroadMemoryRescanStatus, Command.CancelBroadMemoryRescan -> result is Outcome.BroadMemoryRescanPending
    else -> true
}

/** A broad proof never continues a quick review or a different kind of owner request. */
internal fun Command.matchesBroadMemoryReply(from: Outcome?, result: Outcome?): Boolean = when (this) {
    Command.PreviewBroadMemoryRescan -> result is Outcome.BroadMemoryRescanPreview &&
        (from as? Outcome.Sources)?.broadCloudRescanTarget()?.space == result.space
    Command.BroadRescanMemory, Command.BroadMemoryRescanStatus, Command.CancelBroadMemoryRescan ->
        result is Outcome.BroadMemoryRescanPending || result is Outcome.BroadMemoryRescanned
    else -> result !is Outcome.BroadMemoryRescanPreview && result !is Outcome.BroadMemoryRescanPending &&
        result !is Outcome.BroadMemoryRescanned
}

/** A pending scan can only be observed, never started again by refreshing. */
internal fun cloudMemoryRefresh(initial: Command, result: Outcome?): Command = when (result) {
    Outcome.MemoryRescanPending -> Command.MemoryRescanStatus
    is Outcome.BroadMemoryRescanPending -> Command.BroadMemoryRescanStatus
    else -> initial
}

internal class OwnerActions(
    val canChange: Boolean,
    val load: (Command) -> Unit,
    val review: (Command, String) -> Unit,
    val changed: (Boolean) -> Unit,
    val goals: GoalForms = GoalForms(),
    val memoryServer: String = "",
    val canReviewWaitingMemories: Boolean = false,
    val waitingMemories: () -> Unit = {},
)

private class ConfirmOwner(val command: Command, val description: String)

private class OwnerPage(val response: Response, private val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, response.validForMillis, SystemClock.elapsedRealtime())
    fun close() { response.review?.close() }
}

private class OwnerWindow(val title: Int, val initial: Command, val thread: String?) {
    var page by mutableStateOf<OwnerPage?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)
    var pending by mutableStateOf<ConfirmOwner?>(null)
    var dirty by mutableStateOf(false)
    var discard by mutableStateOf(false)
    var rescanStarted by mutableStateOf(false)
    // A whole goal takes longer to type than one page lives. This ends only
    // with the window.
    val goals = GoalForms()

    fun clear() {
        pending = null
        dirty = false
        discard = false
        page?.close()
        page = null
    }
}

private val ownerDialog = DialogProperties(
    securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false,
)

/** Expiry cannot establish whether a pending scan or an extra run completed. */
private fun Outcome?.leavesRunOpen(): Boolean =
    this === Outcome.MemoryRescanPending || this is Outcome.BroadMemoryRescanPending ||
        ((this as? Outcome.Automation)?.view as? MobileAutomationView.RunNow)?.state == MobileRunNowState.UNCONFIRMED

@Composable
internal fun PersonalUiaOwnerReviews(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, name: String, coordinator: String,
    current: () -> Boolean, idle: () -> Boolean, canChange: () -> Boolean,
    onProtect: () -> Unit, onRetire: (Int) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<OwnerWindow?>(null) }
    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.clear()
        window.goals.open = null
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = active?.writing == true
                close()
                if (interrupted) onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    fun request(window: OwnerWindow, command: Command, expected: OwnerPage?) {
        if (!idle() || !current() || active !== window || window.running != null ||
            window.page !== expected || window.discard) return
        if (command.isCloudMemoryRescan() && access.thread != window.thread) {
            window.clear()
            window.notice = R.string.uia_notes_expired
            return
        }
        if ((command === Command.PreviewMemoryRescan || command === Command.RescanMemory ||
                command === Command.PreviewBroadMemoryRescan || command === Command.BroadRescanMemory) &&
            MobilePersonalUiaFunction.REMEMBER !in access.offeredFunctions()) {
            window.clear()
            window.notice = R.string.uia_management_unsupported
            return
        }
        if (!command.matchesCloudMemoryPage(expected?.response?.result)) return
        if (command.writesOwnerState() &&
            (!canChange() || window.pending?.command !== command)) return
        val initial = command === window.initial
        if (!initial && (expected == null || expected.response.review == null || expected.remaining() == 0L)) return
        val review = expected?.response?.review.takeUnless { initial }
        window.page = null
        window.clear()
        window.notice = null
        window.writing = command.writesOwnerState()
        if (command === Command.RescanMemory || command === Command.BroadRescanMemory) window.rescanStarted = true
        if (command.changesMemory()) access.memoryPicks.expire()
        if (command is Command.Select || command is Command.SelectMemoryProfile) forgetMemoryProfileLabel(entry.slot)
        val failure = if (window.writing) R.string.uia_management_unconfirmed else R.string.uia_management_unavailable
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: Response? = null
            try {
                pending = access.ownerReview(entry, command, review)
                ensureActive()
                if (active !== window || !current()) return@launch
                val result = pending
                when (val status = result?.status) {
                    Status.READY -> {
                        // Any other answer keeps the typed goal for a new preview.
                        val answer = result?.result
                        if (answer is Outcome.Applied || answer is Outcome.GoalActivated) window.goals.open = null
                        val needsProof = answer is Outcome.BroadMemoryRescanPreview || answer is Outcome.BroadMemoryRescanPending
                        if (result?.result == null || !command.matchesBroadMemoryReply(expected?.response?.result, answer) ||
                            (needsProof && result.review == null)
                        ) window.notice = failure else {
                            val next = OwnerPage(result, started)
                            if (next.remaining() == 0L) {
                                window.notice = if (window.writing) failure else R.string.uia_notes_expired
                            } else {
                                if (answer is Outcome.MemoryRescanned || answer is Outcome.BroadMemoryRescanned) {
                                    window.rescanStarted = false
                                }
                                window.page = next
                                pending = null
                            }
                        }
                    }
                    Status.REFRESH_REQUIRED, Status.REVOKED -> {
                        close()
                        onRetire(managementNotice(status, null))
                    }
                    null -> window.notice = failure
                    else -> window.notice = managementNotice(status, null)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = failure
            } finally {
                pending?.review?.close()
                expected?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    val requested by access.requestedSuggestion
    LaunchedEffect(access, requested) {
        val selector = requested ?: return@LaunchedEffect
        if (access.requestedSuggestion.value != selector) return@LaunchedEffect
        access.requestedSuggestion.value = null
        if (current() && idle() && active == null) {
            onProtect()
            val window = OwnerWindow(R.string.owner_note_from_turn, Command.Suggest(selector), access.thread)
            active = window
            request(window, window.initial, null)
        }
    }

    listOf(
        R.string.owner_learning to Command.Learning,
        R.string.owner_planning to Command.Planning,
        R.string.uia_goals_draft_title to Command.GoalDraft,
        R.string.owner_memory to Command.Memory,
        R.string.owner_outreach to Command.Outreach,
        R.string.owner_scheduling to Command.Scheduling,
    ).forEach { (title, first) ->
        OutlinedButton(enabled = idle() && active == null, onClick = {
            if (idle() && current() && active == null) {
                onProtect()
                val window = OwnerWindow(title, first, access.thread)
                active = window
                request(window, first, null)
            }
        }) { Text(stringResource(title)) }
    }
    PersonalUiaOwnerTeams(
        access, entry, name, coordinator, current,
        idle = { idle() && active == null },
        canChange = canChange, onProtect = onProtect, onRetire = onRetire,
    )
    val window = active ?: return
    if (!current()) return
    val page = window.page
    var remaining by remember(page) { mutableLongStateOf(page?.remaining() ?: 0L) }
    LaunchedEffect(page) {
        if (page == null) return@LaunchedEffect
        while (active === window && window.page === page) {
            remaining = page.remaining()
            if (remaining <= 0L) {
                window.clear()
                window.notice = if (page.response.result.leavesRunOpen()) R.string.uia_management_unconfirmed
                    else R.string.uia_notes_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    fun dismiss() {
        when {
            window.writing -> return
            window.discard -> window.discard = false
            window.pending != null -> window.pending = null
            window.dirty -> window.discard = true
            else -> close()
        }
    }
    val ready = idle() && current() && page != null && remaining > 0L
    val actions = OwnerActions(
        canChange = ready && canChange(),
        load = { if (!it.writesOwnerState() && window.pending == null) request(window, it, page) },
        review = { command, description ->
            if (command.writesOwnerState() && ready && current() && canChange() &&
                active === window && page != null && window.page === page && page.remaining() > 0L) {
                window.pending = ConfirmOwner(command, description)
            }
        },
        changed = { if (window.page === page) window.dirty = it },
        goals = window.goals,
        memoryServer = coordinator,
        canReviewWaitingMemories = ready && access.thread == window.thread &&
            MobilePersonalUiaFunction.REMEMBER in access.offeredFunctions(),
        waitingMemories = {
            if (ready && idle() && current() && active === window && window.page === page &&
                page != null && page.remaining() > 0L && access.thread == window.thread &&
                MobilePersonalUiaFunction.REMEMBER in access.offeredFunctions()) {
                close()
                access.rememberState.requestWaitingList(window.thread)
            }
        },
    )
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        HarwAlertDialog(
            properties = ownerDialog,
            onDismissRequest = ::dismiss,
            title = { Text(stringResource(window.title)) },
            text = {
                // Compose dialogs install their own saveable registry. Disable
                // it inside this window before creating any text editor.
                CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                    key(page) {
                        Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            OwnerHeading(name, coordinator, page, remaining)
                            if (window.running != null) {
                                Text(stringResource(if (window.writing) R.string.uia_notes_writing else R.string.uia_management_check))
                            } else {
                                window.notice?.let { Text(stringResource(it)) }
                                if (window.rescanStarted && page == null && window.notice != null) {
                                    CloudMemoryCheckLater()
                                }
                                // An unconfirmed change offers no reload in this window.
                                if (page == null && window.goals.open != null &&
                                    window.notice != R.string.uia_management_unconfirmed) {
                                    Text(stringResource(R.string.uia_goals_kept))
                                }
                                if (page != null && remaining > 0L && page.remaining() > 0L) {
                                    if (!canChange()) Text(stringResource(R.string.uia_management_pending))
                                    OwnerResults(
                                        page.response.result, actions, access.memoryPicks, page.response.review,
                                        goals = window.initial === Command.Planning || window.initial === Command.GoalDraft,
                                    )
                                }
                            }
                        }
                    }
                }
            },
            confirmButton = {
                if (window.initial !is Command.Suggest && window.running == null && !window.dirty &&
                    window.notice != R.string.uia_management_unconfirmed &&
                    (!window.rescanStarted || page?.response?.result === Outcome.MemoryRescanPending ||
                        page?.response?.result is Outcome.MemoryRescanned ||
                        page?.response?.result is Outcome.BroadMemoryRescanPending ||
                        page?.response?.result is Outcome.BroadMemoryRescanned)) {
                    TextButton(enabled = idle(), onClick = { request(window, cloudMemoryRefresh(window.initial, page?.response?.result), page) }) {
                        Text(stringResource(R.string.owner_refresh))
                    }
                }
            },
            dismissButton = {
                TextButton(enabled = !window.writing, onClick = ::dismiss) { Text(stringResource(R.string.review_close)) }
            },
        )
        val intent = window.pending
        if ((intent != null || window.discard) && page != null && remaining > 0L) {
            HarwAlertDialog(
                properties = ownerDialog,
                onDismissRequest = ::dismiss,
                title = { Text(stringResource(window.title)) },
                text = {
                    Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        OwnerHeading(name, coordinator, page, remaining)
                        Text(intent?.description ?: stringResource(R.string.uia_notes_discard_prompt))
                    }
                },
                confirmButton = {
                    if (intent != null) {
                        Button(enabled = actions.canChange, onClick = {
                            if (window.pending === intent) request(window, intent.command, page)
                        }) { Text(stringResource(R.string.uia_notes_confirm)) }
                    } else {
                        Button(onClick = ::close) { Text(stringResource(R.string.uia_notes_discard)) }
                    }
                },
                dismissButton = {
                    TextButton(onClick = ::dismiss) { Text(stringResource(R.string.common_back)) }
                },
            )
        }
    }
}

@Composable
private fun OwnerHeading(name: String, coordinator: String, page: OwnerPage?, remaining: Long) {
    Text(name, style = MaterialTheme.typography.titleMedium)
    Text(stringResource(R.string.personal_uia_settings_coordinator, coordinator))
    if (page != null && remaining > 0L) {
        val sharing = page.response.sharingRevision
        val grant = page.response.grantRevision.toString()
        Text(
            if (sharing == null) stringResource(R.string.uia_permission_revision, grant)
            else stringResource(R.string.uia_notes_policy, grant, sharing.toString()),
            style = MaterialTheme.typography.bodySmall,
        )
        Text(stringResource(R.string.uia_notes_lifetime, ((remaining + 999L) / 1_000L).toString()),
            style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun OwnerResults(
    result: Outcome?,
    actions: OwnerActions,
    picks: PersonalUiaMemoryPicks,
    review: uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerReview?,
    goals: Boolean,
) {
    when (result) {
        is Outcome.Suggestion -> {
            val label = stringResource(R.string.uia_notes_confirm_new, result.id)
            val summary = label + "\n\n" + result.text
            Text(stringResource(R.string.owner_note_unchanged))
            Text(summary)
            OutlinedButton(enabled = actions.canChange, onClick = {
                actions.review(Command.SaveSuggestion, summary)
            }) { Text(stringResource(R.string.uia_notes_save)) }
        }
        is Outcome.NoteSaved -> {
            Text(stringResource(R.string.uia_notes_saved, result.id, result.revision.toString()))
            if (result.replay) Text(stringResource(R.string.uia_notes_replay))
            if (result.currentRevision != result.revision) {
                Text(stringResource(R.string.uia_notes_later, result.currentRevision.toString()))
            }
        }
        is Outcome.Outreach -> OutreachView(result, actions)
        is Outcome.OutreachReview -> OutreachPreview(result, actions)
        is Outcome.Schedules -> ScheduleControls(result, actions)
        is Outcome.ReminderNotes -> ReminderNotes(result, actions)
        is Outcome.ScheduleReview -> SchedulePreview(result, actions)
        is Outcome.Scheduled -> {
            Text(stringResource(R.string.owner_applied, result.row.revision.toString()))
            ScheduleSummary(result.row)
        }
        is Outcome.Automation -> AutomationView(result.view, actions)
        is Outcome.Proposals -> LearningProposals(result, actions)
        is Outcome.Learned -> LearningDecision(result)
        is Outcome.Plan -> PlanningView(result, actions)
        is Outcome.Preview -> PlanningPreview(result, actions)
        is Outcome.GoalPreview -> GoalPreviewView(result, actions)
        is Outcome.GoalDraft -> GoalDraftView(result, actions)
        is Outcome.GoalActivation -> GoalActivationView(result, actions)
        is Outcome.GoalActivated -> {
            Text(stringResource(R.string.uia_goals_activated_done, result.revision.toString()))
            Text(stringResource(R.string.uia_goals_release_renew))
        }
        is Outcome.Sources -> MemorySources(result, actions)
        is Outcome.Records -> MemoryRecords(result, actions, picks, review)
        is Outcome.Record -> MemoryRecord(result, actions, picks, review)
        is Outcome.SharedMemory -> SharedMemoryView(result, actions)
        is Outcome.SharedSpace -> SharedMemorySpace(result, actions)
        is Outcome.SharedPreview -> SharedMemoryPreview(result, actions)
        is Outcome.MemoryGrants -> MemoryGrantsView(result, actions)
        is Outcome.MemoryGrantPreview -> MemoryGrantPreview(result, actions)
        is Outcome.MemoryRescanPreview -> CloudMemoryRescanPreview(result, actions)
        Outcome.MemoryRescanPending -> CloudMemoryRescanPending(actions)
        is Outcome.MemoryRescanned -> CloudMemoryRescanResult(result, actions)
        is Outcome.BroadMemoryRescanPreview -> BroadCloudMemoryRescanPreview(result, actions)
        is Outcome.BroadMemoryRescanPending -> BroadCloudMemoryRescanPending(result, actions)
        is Outcome.BroadMemoryRescanned -> BroadCloudMemoryRescanResult(result, actions)
        is Outcome.MemorySettings -> MemorySettingsView(result, actions)
        is Outcome.MemorySettingsPreview -> MemorySettingsPreview(result, actions)
        is Outcome.MemoryProfile -> MemoryProfileView(result, actions)
        is Outcome.Applied -> {
            Text(stringResource(R.string.owner_applied, result.revision.toString()))
            if (result.replay) Text(stringResource(R.string.uia_notes_replay))
        }
        is Outcome.Conflict -> {
            Text(stringResource(R.string.owner_conflict))
            result.currentRevision?.let { Text(stringResource(R.string.uia_notes_later, it.toString())) }
            if (goals) Text(stringResource(R.string.uia_goals_release_changed))
        }
        Outcome.Protected -> Text(stringResource(R.string.owner_protected))
        null -> Text(stringResource(R.string.uia_management_unavailable))
    }
}
