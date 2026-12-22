package dev.harw.mobile

import androidx.compose.foundation.layout.size

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalViewConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobilePersonalUiaPendingSend
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceiptStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaSubmitResult
import uniffi.harw_mobile_ffi.ServerProfile

internal data class PersonalUiaSource(
    val profile: ServerProfile,
    val profileVisit: SessionProfileVisit,
    val generation: Long,
    val deviceNodeId: String,
)

internal fun personalUiaSource(state: WorkspaceState): PersonalUiaSource? {
    if (state.local || !state.canSetUp || state.forgetting || state.stopping || !state.online || state.activeRoute != ConnectionRoute.ONION) return null
    return PersonalUiaSource(
        state.profile ?: return null,
        state.profileVisit() ?: return null,
        state.generation ?: return null,
        state.deviceNodeId ?: return null,
    )
}

private class PersonalUiaRead(
    val source: PersonalUiaSource,
    val alert: PersonalUiaAlertVisit? = null,
    val load: suspend () -> PersonalUiaAccess?,
)
private class PersonalUiaHistoryRead(
    val access: PersonalUiaAccess,
    val older: Boolean,
    val interactive: Boolean,
    val slot: Any,
    val alert: PersonalUiaAlertVisit? = null,
)
private class PersonalUiaSend(
    val access: PersonalUiaAccess,
    val attempt: MobilePersonalUiaPendingSend,
    val receipt: PersonalUiaReceiptEntry,
    val unsent: PersonalUiaRetainedDraft,
)

private class PersonalUiaStatusRead(val source: PersonalUiaSource, val receipt: PersonalUiaReceiptEntry) {
    var check: Job? = null
}

internal fun personalUiaReceiptNotice(status: MobilePersonalUiaReceiptStatus, canExportWork: Boolean): Int = when (status) {
    MobilePersonalUiaReceiptStatus.UNKNOWN -> R.string.personal_uia_receipt_unknown
    MobilePersonalUiaReceiptStatus.USER_COMMITTED -> R.string.personal_uia_receipt_committed
    MobilePersonalUiaReceiptStatus.COMPLETED -> if (canExportWork) {
        R.string.personal_uia_receipt_completed
    } else R.string.personal_uia_receipt_completed_without_export
}

internal fun personalUiaHistoryUnavailable(interactive: Boolean): Int = if (interactive) {
    R.string.personal_uia_writing_unavailable
} else R.string.personal_uia_history_unavailable

internal fun personalUiaHistoryNotice(message: MobilePersonalUiaMessage, hasOlder: Boolean): Int? = when {
    !message.truncated -> null
    message.hasNextPart() -> R.string.personal_uia_history_more_available
    hasOlder -> R.string.personal_uia_history_partial_with_older
    else -> R.string.personal_uia_history_partial
}

private class PersonalUiaScreenRequests {
    var deleting by mutableStateOf(false)
    var recoveryRevision by mutableIntStateOf(0)
    var read by mutableStateOf<PersonalUiaRead?>(null)
}

private class PersonalUiaScreenSelection {
    var access by mutableStateOf<PersonalUiaAccess?>(null)
    var alert by mutableStateOf<PersonalUiaAlertVisit?>(null)
    var receiptRead by mutableStateOf<PersonalUiaStatusRead?>(null)
    var receiptNotice by mutableStateOf<Int?>(null)
    var settingsNotice by mutableStateOf<Int?>(null)
    var unavailable by mutableStateOf(false)
    var unavailableHistory by mutableStateOf<Int?>(null)
}

private class PersonalUiaScreenConversation {
    var retainedDraft: PersonalUiaRetainedDraft? = null
    var historyRead by mutableStateOf<PersonalUiaHistoryRead?>(null)
    var history by mutableStateOf<PersonalUiaHistoryView?>(null)
    var send by mutableStateOf<PersonalUiaSend?>(null)
    var cycle by mutableStateOf<PersonalUiaCycle?>(null)
    var submitStatus by mutableStateOf<PersonalUiaSubmitState?>(null)
}

/** References to the existing state at each lifetime, without a second copy of any field. */
private class PersonalUiaScreenState(
    val requests: PersonalUiaScreenRequests,
    val selection: PersonalUiaScreenSelection,
    val conversation: PersonalUiaScreenConversation,
    val scope: CoroutineScope,
) {
    fun selectionIdle(): Boolean = !requests.deleting && requests.read == null &&
        conversation.send == null && selection.receiptRead == null && conversation.history?.opened == null &&
        conversation.cycle?.busy != true

    fun conversationIdle(): Boolean = selectionIdle() && conversation.historyRead == null
}

// Returning from the job document picker retires the chat visit. Discovery
// shares the single native Activity reader with the pending import.
internal fun personalUiaDirectoryVisible(hasVisit: Boolean, workOpen: Boolean, hasWorkOwner: Boolean): Boolean =
    !hasVisit && !(workOpen && hasWorkOwner)

internal fun personalUiaSavedChoiceAllowed(
    slot: Any,
    selectedSlot: Any?,
    hasVisit: Boolean,
    pendingSlots: Set<Any>,
): Boolean = (slot !== selectedSlot || !hasVisit) &&
    pendingSlots.all { it === slot && it === selectedSlot }

@Composable
internal fun PersonalUiaScreen(
    connection: HarwConnection,
    alert: PersonalUiaAlertVisit?,
    consumeAlert: (PersonalUiaAlertVisit) -> Unit,
    source: PersonalUiaSource?,
    localConnection: HarwConnection,
    onOpenLocalUia: (String) -> Unit,
    viewingLocal: Boolean,
    privateChatAvailable: Boolean,
    onOpenPrivate: () -> Unit,
    onProtectHistory: () -> Unit,
    workExport: PersonalUiaWorkPicker,
    chooseWorkFile: () -> Unit,
    jobImport: PersonalUiaJobPicker,
    chooseJobFile: () -> Unit,
    documentPicker: PersonalDocumentPicker,
    chooseDocument: (Array<String>) -> Unit,
    workUnlocked: () -> Boolean,
    onBack: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val requests = remember { PersonalUiaScreenRequests() }
    val selection = remember(source) { PersonalUiaScreenSelection() }
    val selections by connection.personalUiaSelections.collectAsState()
    val openVisit = selection.access
    val selected = openVisit?.takeIf { it.presents(source, selections.selected) }
    // A second Activity can switch to a different instance with exactly
    // the same name. Hide the old conversation in this very composition.
    LaunchedEffect(openVisit, selections.selected) {
        if (openVisit != null && selection.access === openVisit &&
            !openVisit.presents(source, connection.personalUiaSelections.value.selected)
        ) {
            openVisit.retire()
            selection.access = null
            selection.alert = null
            selection.settingsNotice = R.string.personal_uia_settings_stale
        }
    }
    val conversation = remember(selected) { PersonalUiaScreenConversation() }
    val state = PersonalUiaScreenState(requests, selection, conversation, rememberCoroutineScope())
    val receipts by connection.personalUiaReceipts.collectAsState()
    val outstanding = selections.selectedSlot?.let(receipts::get)
    val recovery = rememberRecoveryState(connection, source, selections.entries.isEmpty(), requests.recoveryRevision)
    val workOwner = selections.selected.takeIf { source != null }
    val export = workExport.request
    val jobFile = jobImport.request
    val returning = export?.document != null && export.matches(source, workOwner?.slot, workOwner?.completedReceipt) ||
        jobFile?.document != null && jobFile.matches(source, workOwner?.slot, workOwner?.activity)
    var showWork by remember(source, selections.selectedSlot) { mutableStateOf(returning) }
    LaunchedEffect(export, jobFile, returning) {
        if (returning) showWork = true
    }

    LaunchedEffect(alert) {
        if (alert == null) return@LaunchedEffect
        lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
        consumeAlert(alert)
        val owner = workOwner
        if (source == null || owner == null || returning || !workUnlocked() || !alert.current(connection) ||
            !state.conversationIdle() || conversation.retainedDraft != null ||
            !conversation.history?.permit?.draft.isNullOrEmpty() || connection.personalUiaSelections.value.selected !== owner
        ) {
            selection.settingsNotice = R.string.uia_alert_stale
            return@LaunchedEffect
        }
        onProtectHistory()
        showWork = false
        requests.read = PersonalUiaRead(source, alert) {
            if (!alert.current(connection)) return@PersonalUiaRead null
            val access = connection.reopenPersonalUiaVisit(source, owner) ?: return@PersonalUiaRead null
            if (alert.current(connection) && access.reference()?.use { it.sameReference(owner.reference) } == true) {
                access
            } else {
                access.retire()
                null
            }
        }
    }
    LaunchedEffect(selected) {
        val destination = selection.alert ?: return@LaunchedEffect
        selection.alert = null
        if (selected == null || !destination.current(connection) || !workUnlocked() ||
            lifecycle.currentState != Lifecycle.State.RESUMED || !state.conversationIdle()
        ) return@LaunchedEffect
        onProtectHistory()
        conversation.historyRead = PersonalUiaHistoryRead(
            selected, older = false, interactive = false, slot = destination.watch.slot, alert = destination,
        )
    }

    // Only the named selection explicitly opened in this foreground session
    // may be rechecked automatically. A sealed cold start still requires review.
    LaunchedEffect(Unit) {
        if (alert != null) return@LaunchedEffect
        val owner = workOwner ?: return@LaunchedEffect
        if (source != null && !returning && owner.nameFor(source) != null && selected == null &&
            state.selectionIdle() && workUnlocked() && lifecycle.currentState == Lifecycle.State.RESUMED &&
            connection.personalUiaSourceCurrent(source) && connection.personalUiaSelections.value.selected === owner
        ) {
            requests.read = PersonalUiaRead(source) { connection.reopenPersonalUiaVisit(source, owner) }
        }
    }

    PersonalUiaVisitLifecycle(connection, source, lifecycle, state, selected)
    PersonalUiaSelectionEffect(connection, source, lifecycle, state)
    PersonalUiaHistoryEffect(connection, source, lifecycle, state, selected)
    PersonalUiaSendEffect(connection, source, lifecycle, state, selected)
    PersonalUiaReceiptEffect(connection, source, lifecycle, state)

    val presentation = selected?.presentation()
    val scroll = rememberScrollState()
    LaunchedEffect(selected) { scroll.scrollTo(0) }
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(presentation?.displayName ?: stringResource(R.string.personal_uia_title), onBack) {
            if (presentation != null && workOwner != null && workOwner.nameFor(source) == presentation.displayName) {
                visiblePersonalUiaBadge(workOwner.inbox)?.let { badge ->
                    PersonalUiaAvatar(badge, Modifier.size(32.dp))
                }
            }
        }
        Column(
            Modifier.verticalScroll(scroll).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (presentation != null || requests.read != null || selection.unavailable || selection.unavailableHistory != null) {
                Text(
                    stringResource(personalUiaScreenStatus(
                        presentation?.availability, requests.read != null, selection.unavailable,
                        selection.unavailableHistory, source != null,
                    )),
                    style = MaterialTheme.typography.bodyMedium,
                )
            }
            PendingPersonalDocument(documentPicker)
            if (personalUiaDirectoryVisible(selected != null, showWork, workOwner != null)) {
                PersonalUiaDirectory(
                    localConnection = localConnection,
                    connection = connection,
                    source = source,
                    idle = state.selectionIdle(),
                    opening = requests.read != null,
                    allowServerSelection = recovery.allowsSelection && receipts.isEmpty(),
                    onOpenLocal = { if (state.selectionIdle()) onOpenLocalUia(it) },
                    onOpenServer = { expected, choice ->
                        if (state.selectionIdle() && recovery.allowsSelection && connection.personalUiaReceipts.value.isEmpty()) {
                            selection.receiptNotice = null
                            requests.read = PersonalUiaRead(expected) { connection.openPersonalUiaVisit(expected, choice) }
                        }
                    },
                )
            } else {
                TextButton(enabled = state.conversationIdle(), onClick = {
                    if (state.conversationIdle() && selection.access === selected) {
                        showWork = false
                        selected?.retire()
                        selection.access = null
                        selection.receiptNotice = null
                        selection.unavailableHistory = null
                    }
                }) { Text(stringResource(R.string.personal_uia_directory_switch)) }
            }
            PersonalUiaSelectionControls(connection, source, lifecycle, state, selections, recovery.saved, outstanding)
            PersonalUiaReceiptControls(
                connection, source, lifecycle, state, outstanding, selections.selected?.cycleDocument != null, onProtectHistory,
            )
            selection.settingsNotice?.let { Text(stringResource(it)) }
            if (source != null && selected != null && presentation != null && workOwner != null) {
                PersonalUiaInbox(
                    connection, source, workOwner, selected, presentation.displayName,
                    page = conversation.history,
                    loadingPage = selection.alert != null || conversation.historyRead != null || conversation.send != null,
                    idle = state::conversationIdle,
                    currentVisit = { selection.access === selected && workUnlocked() },
                    onRetire = { notice ->
                        if (selection.access === selected) {
                            conversation.cycle?.close()
                            conversation.history = null
                            selected.retire()
                            selection.access = null
                            selection.settingsNotice = notice
                            connection.retirePersonalUiaProjection(workOwner.slot)
                        }
                    },
                )
                PersonalUiaModelSettings(
                    connection, source, workOwner, selected, presentation.displayName,
                    idle = state::conversationIdle,
                    currentVisit = { selection.access === selected && workUnlocked() },
                    canChange = {
                        connection.personalUiaReceipts.value.isEmpty() &&
                            conversation.history?.permit?.draft.isNullOrEmpty() &&
                            conversation.retainedDraft == null && conversation.cycle?.busy != true
                    },
                    onProtect = onProtectHistory,
                    onRetire = { notice ->
                        if (selection.access === selected) {
                            conversation.cycle?.close()
                            conversation.history = null
                            selected.retire()
                            selection.access = null
                            selection.settingsNotice = notice
                            connection.retirePersonalUiaProjection(workOwner.slot)
                        }
                    },
                )
            }
            if (presentation != null) {
                PersonalUiaConversationControls(
                    connection, source, lifecycle, state, outstanding, onProtectHistory,
                    documentPicker, chooseDocument, workUnlocked,
                )
            }
            // A picker can return after the visit retired. Only a live visit can check the persona.
            if (source != null && workOwner != null && (presentation != null || showWork)) {
                if (workOwner.cycleDocument != null && conversation.cycle?.selected !== workOwner.activity) {
                    Text(stringResource(R.string.personal_uia_cycle_saved))
                }
                TextButton(enabled = state.conversationIdle(), onClick = {
                    if (state.conversationIdle()) showWork = !showWork
                }) {
                    val label = if (presentation != null) R.string.personal_uia_directory_details
                    else R.string.personal_uia_directory_work
                    Text(stringResource(label))
                }
                if (showWork) {
                    if (selected != null && workUnlocked() &&
                        presentation?.availability == MobilePersonalUiaAvailability.AVAILABLE
                    ) {
                        PersonalUiaPersonaAction(
                            connection, source, workOwner, selected, state::conversationIdle,
                            currentVisit = {
                                showWork && selection.access === selected && requests.read == null && workUnlocked()
                            },
                            onProtect = onProtectHistory,
                        )
                    }
                    val cycle = conversation.cycle
                    if (selected != null && cycle != null && outstanding == null && cycle.owns(workOwner.completedReceipt)) {
                        PersonalUiaCycleAction(
                            connection, source, workOwner, selected, cycle, state::conversationIdle,
                            currentVisit = { selection.access === selected && conversation.cycle === cycle },
                            onProtect = onProtectHistory,
                        )
                    }
                    PersonalUiaWorkExport(
                        connection, source, workOwner, state.conversationIdle() && receipts.isEmpty() && jobFile == null,
                        workExport, chooseWorkFile, workUnlocked,
                    )
                    PersonalUiaActivityPanel(
                        connection, source, workOwner,
                        enabled = state.conversationIdle() && export == null,
                        picker = jobImport,
                        chooseFile = chooseJobFile,
                        unlocked = workUnlocked,
                        onProtectActivity = onProtectHistory,
                    )
                }
            }
            if (privateChatAvailable) OutlinedButton(onClick = onOpenPrivate, enabled = state.conversationIdle()) {
                Text(stringResource(if (viewingLocal) R.string.personal_uia_private_local else R.string.personal_uia_private_cloud))
            }
        }
    }
}

internal fun personalUiaScreenStatus(
    availability: MobilePersonalUiaAvailability?, checking: Boolean, failed: Boolean,
    historyFailure: Int?, sourceAvailable: Boolean,
): Int = when {
    availability != null -> when (availability) {
        MobilePersonalUiaAvailability.AVAILABLE -> R.string.personal_uia_presentation_available
        MobilePersonalUiaAvailability.CONNECTING -> R.string.personal_uia_presentation_connecting
        MobilePersonalUiaAvailability.OFFLINE -> R.string.personal_uia_presentation_offline
    }
    checking -> R.string.personal_uia_checking
    failed -> R.string.personal_uia_check_failed
    historyFailure != null -> historyFailure
    !sourceAvailable -> R.string.personal_uia_requires_onion
    else -> R.string.personal_uia_unavailable
}

private fun discardUnstarted(connection: HarwConnection, pending: PersonalUiaSend) {
    if (pending.attempt.discardBeforeDispatch()) connection.forgetPersonalUiaReceipt(pending.receipt)
}

@Composable
private fun PersonalUiaVisitLifecycle(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess?,
) {
    DisposableEffect(state.conversation.send) {
        val pending = state.conversation.send
        onDispose { pending?.let { discardUnstarted(connection, it) } }
    }
    DisposableEffect(lifecycle, source, selected) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                // Receipt lookup owns a separate reader. Cancel it before
                // releasing a history slot, even if composition is suspended.
                state.requests.read = null
                state.selection.alert = null
                state.selection.receiptRead?.check?.cancel()
                state.selection.receiptRead = null
                // A verified visit can arrive before Compose installs its next observer.
                state.conversation.cycle?.close()
                state.conversation.cycle = null
                state.selection.access?.retire()
                state.selection.access = null
                state.conversation.historyRead = null
                state.conversation.history = null
                state.conversation.retainedDraft = null
                state.conversation.send?.let { discardUnstarted(connection, it) }
                state.conversation.send = null
                state.selection.receiptNotice = null
                state.conversation.submitStatus = null
                state.selection.unavailable = false
                state.selection.settingsNotice = null
                state.selection.unavailableHistory = null
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            state.conversation.cycle?.close()
            selected?.retire()
        }
    }
}

@Composable
private fun PersonalUiaSelectionEffect(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
) {
    LaunchedEffect(lifecycle, connection, source, state.requests.read) {
        val pending = state.requests.read ?: return@LaunchedEffect
        if (pending.source != source || !connection.personalUiaSourceCurrent(pending.source)) {
            if (state.requests.read === pending) state.requests.read = null
            return@LaunchedEffect
        }
        var started = false
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (started || state.requests.read !== pending) return@repeatOnLifecycle
            started = true
            state.selection.access?.retire()
            state.selection.access = null
            state.selection.unavailable = false
            state.selection.settingsNotice = null
            state.selection.unavailableHistory = null
            fun current() = state.requests.read === pending && connection.personalUiaSourceCurrent(pending.source) &&
                pending.alert?.current(connection) != false && lifecycle.currentState == Lifecycle.State.RESUMED
            var opened: PersonalUiaAccess? = null
            try {
                val result = pending.load()
                opened = result
                if (!current()) return@repeatOnLifecycle
                val accepted = result != null && connection.rememberPersonalUiaVisit(pending.source, result)
                if (!current()) return@repeatOnLifecycle
                if (accepted) {
                    state.selection.alert = pending.alert
                    state.selection.access = result
                    opened = null
                } else {
                    connection.clearPersonalUiaNames()
                    state.selection.unavailable = true
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (current()) {
                    connection.clearPersonalUiaNames()
                    state.selection.unavailable = true
                }
            } finally {
                opened?.retire()
                if (state.requests.read === pending) state.requests.read = null
            }
        }
    }
}

@Composable
private fun PersonalUiaHistoryEffect(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess?,
) {
    LaunchedEffect(lifecycle, source, selected, state.conversation.historyRead) {
        val pending = state.conversation.historyRead ?: return@LaunchedEffect
        if (pending.slot !== connection.personalUiaSelections.value.selectedSlot ||
            selected !== pending.access || lifecycle.currentState != Lifecycle.State.RESUMED
        ) {
            if (state.conversation.historyRead === pending) state.conversation.historyRead = null
            return@LaunchedEffect
        }
        fun ownsRead() = state.selection.access === pending.access && state.conversation.historyRead === pending
        fun abandonRead() {
            if (!ownsRead()) return
            state.conversation.history = null
            state.conversation.send = null
            state.conversation.submitStatus = null
            state.selection.access = null
            if (source != null && lifecycle.currentState == Lifecycle.State.RESUMED &&
                connection.personalUiaSourceCurrent(source)
            ) {
                state.selection.unavailableHistory = personalUiaHistoryUnavailable(pending.interactive)
                connection.clearPersonalUiaNames()
            }
        }
        try {
            val result = if (pending.alert?.current(connection) != false) {
                pending.access.history(pending.older, pending.interactive, pending.slot, pending.alert?.event)
            } else null
            if (result == null || pending.alert?.current(connection) == false) {
                pending.access.retire()
                abandonRead()
            }
            else if (ownsRead() && result.selected(connection.personalUiaSelections.value.selectedSlot) &&
                lifecycle.currentState == Lifecycle.State.RESUMED &&
                pending.access.presentation() != null
            ) {
                result.permit?.let { fresh ->
                    state.conversation.retainedDraft?.restore(pending.slot, fresh)
                    state.conversation.retainedDraft = null
                }
                state.conversation.history = result
                val owner = connection.personalUiaSelections.value.selected
                if (source != null && owner != null && !pending.older &&
                    connection.personalUiaWorkExportCurrent(source, owner) &&
                    connection.personalUiaReceipts.value.isEmpty()
                ) {
                    pending.access.reopenCycle(owner, result)?.let { reopened ->
                        state.conversation.cycle?.close()
                        state.conversation.cycle = reopened
                    }
                }
                state.selection.unavailableHistory = null
                state.conversation.submitStatus = null
            } else {
                pending.access.retire()
                abandonRead()
            }
        } catch (cancelled: CancellationException) {
            abandonRead()
            throw cancelled
        } catch (_: Exception) {
            abandonRead()
        } finally {
            if (state.conversation.historyRead === pending) state.conversation.historyRead = null
        }
    }
}

@Composable
private fun PersonalUiaSendEffect(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess?,
) {
    LaunchedEffect(lifecycle, source, selected, state.conversation.send) {
        val pending = state.conversation.send ?: return@LaunchedEffect
        fun current() = state.selection.access === pending.access && state.conversation.send === pending &&
            lifecycle.currentState == Lifecycle.State.RESUMED && pending.access.presentation() != null
        try {
            if (source == null || !current()) return@LaunchedEffect
            val ready = connection.persistPendingPersonalUiaReceipt(source, pending.receipt)
            if (!current()) return@LaunchedEffect
            if (!ready || !connection.personalUiaReceiptCurrent(source, pending.receipt)) {
                state.conversation.retainedDraft = pending.unsent
                state.selection.receiptNotice = if (ready) R.string.personal_uia_submit_not_started
                    else R.string.personal_uia_unsent_recovery
                state.conversation.submitStatus = null
                return@LaunchedEffect
            }
            val result = pending.attempt.submit()
            if (result == MobilePersonalUiaSubmitResult.CONFIRMED) {
                connection.completePersonalUiaReceipt(source, pending.receipt)
            } else if (!pending.receipt.handle.isRecoverable()) {
                connection.forgetPersonalUiaReceipt(pending.receipt)
            }
            if (current()) {
                state.conversation.submitStatus = if (result == MobilePersonalUiaSubmitResult.CONFIRMED) {
                    // A confirmed send consumes its proof. Fetch only the latest
                    // authorized page. No retry on an uncertain or retired visit.
                    if (connection.personalUiaSelections.value.selectedSlot === pending.receipt.selection &&
                        connection.personalUiaReceipts.value.isEmpty() && connection.personalUiaSourceCurrent(source)
                    ) {
                        state.conversation.historyRead = PersonalUiaHistoryRead(
                            pending.access, older = false, interactive = true, slot = pending.receipt.selection,
                        )
                    }
                    PersonalUiaSubmitState.Confirmed
                } else PersonalUiaSubmitState.RefreshRequired
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // Native preparation may take the send lane before a local failure
            // such as Busy. An unsent receipt must not block a fresh attempt.
            if (!pending.receipt.handle.isRecoverable()) {
                connection.forgetPersonalUiaReceipt(pending.receipt)
            }
            if (current()) state.conversation.submitStatus = PersonalUiaSubmitState.RefreshRequired
        } finally {
            discardUnstarted(connection, pending)
            if (state.conversation.send === pending) state.conversation.send = null
        }
    }
}

@Composable
private fun PersonalUiaReceiptEffect(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
) {
    LaunchedEffect(lifecycle, connection, source, state.selection.receiptRead) {
        val pending = state.selection.receiptRead ?: return@LaunchedEffect
        fun current() = state.selection.receiptRead === pending &&
            connection.personalUiaReceipts.value[pending.receipt.selection] === pending.receipt &&
            connection.personalUiaSelections.value.selectedSlot === pending.receipt.selection &&
            lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(pending.source)
        try {
            if (!current()) return@LaunchedEffect
            pending.check = coroutineContext[Job]
            // UniFFI frees the Rust future in finally. Let cancellation on
            // the main thread reach that cleanup without waiting for a frame.
            val status = withContext(Dispatchers.Main.immediate) {
                connection.readPersonalUiaReceipt(pending.source, pending.receipt)
            }
            if (current() && status != null) {
                state.selection.receiptNotice = personalUiaReceiptNotice(status, pending.receipt.handle.hasOwnerWorkReference())
                state.conversation.submitStatus = null
                if (status == MobilePersonalUiaReceiptStatus.COMPLETED) {
                    connection.completePersonalUiaReceipt(pending.source, pending.receipt)
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            if (current()) {
                state.selection.receiptNotice = R.string.personal_uia_receipt_failed
                if (!pending.receipt.handle.isRecoverable()) connection.forgetPersonalUiaReceipt(pending.receipt)
            }
        } finally {
            pending.check = null
            if (state.selection.receiptRead === pending) state.selection.receiptRead = null
        }
    }
}

@Composable
private fun PersonalUiaSelectionControls(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selections: PersonalUiaSelections,
    canRestore: Boolean,
    outstanding: PersonalUiaReceiptEntry?,
) {
    var manageSaved by remember(source) { mutableStateOf(false) }
    PersonalUiaRestoreControls(connection, source, lifecycle, state, canRestore && selections.entries.isEmpty())
    if (outstanding != null) Text(stringResource(R.string.personal_uia_receipt_selection_held))
    if (outstanding == null && selections.entries.isNotEmpty()) {
        TextButton(enabled = state.selectionIdle(), onClick = { manageSaved = !manageSaved }) {
            Text(stringResource(R.string.personal_uia_directory_saved))
        }
    }
    if (manageSaved || outstanding != null) {
        PersonalUiaSavedSelections(connection, source, lifecycle, state, selections, outstanding)
    }
}

private enum class RecoveryState(val saved: Boolean, val allowsSelection: Boolean) {
    Checking(false, false),
    Empty(false, true),
    Selection(true, true),
    Protected(true, false),
}

@Composable
private fun rememberRecoveryState(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    noEntries: Boolean,
    revision: Int,
): RecoveryState {
    if (source == null || !noEntries) return RecoveryState.Empty
    var state by remember(connection, source, revision) { mutableStateOf(RecoveryState.Checking) }
    LaunchedEffect(connection, source, revision) {
        state = when {
            !connection.personalUiaRecoveryAvailable() -> RecoveryState.Empty
            connection.canSelectPersonalUia(source) -> RecoveryState.Selection
            else -> RecoveryState.Protected
        }
    }
    return state
}

@Composable
private fun PersonalUiaRestoreControls(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    canRestore: Boolean,
) {
    if (!canRestore || source == null) return
    val ready = state.selectionIdle() && lifecycle.currentState == Lifecycle.State.RESUMED
    Text(stringResource(R.string.personal_uia_saved_recovery_available))
    OutlinedButton(
        enabled = ready,
        onClick = {
            if (state.selectionIdle() && lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(source)) {
                state.requests.read = PersonalUiaRead(source) { connection.restorePersonalUiaVisit(source) }
            }
        },
    ) { Text(stringResource(R.string.personal_uia_verify_again)) }
    TextButton(enabled = ready, onClick = {
        if (state.selectionIdle() && lifecycle.currentState == Lifecycle.State.RESUMED) {
            state.requests.deleting = true
            state.scope.launch {
                try {
                    if (connection.discardUnopenedPersonalUiaRecovery(source)) {
                        state.requests.recoveryRevision++
                        state.selection.unavailable = false
                    } else {
                        state.selection.unavailable = true
                    }
                } finally {
                    state.requests.deleting = false
                }
            }
        }
    }) { Text(stringResource(R.string.personal_uia_discard_saved_recovery)) }
    if (state.selection.unavailable) {
        Text(stringResource(R.string.personal_uia_reauthorize_selection_note))
        OutlinedButton(
            enabled = ready && !state.requests.deleting,
            onClick = {
                if (state.selectionIdle() && lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(source)) {
                    state.requests.read = PersonalUiaRead(source) {
                        connection.restorePersonalUiaVisit(source, reauthorizeSelectionOnly = true)
                    }
                }
            },
        ) { Text(stringResource(R.string.personal_uia_reauthorize_selection_action)) }
    }
}

@Composable
private fun PersonalUiaSavedSelections(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selections: PersonalUiaSelections,
    outstanding: PersonalUiaReceiptEntry?,
) {
    val nameCounts = selections.entries.mapNotNull { it.nameFor(source) }.groupingBy(::personalUiaNameKey).eachCount()
    selections.entries.forEachIndexed { index, entry ->
        val name = entry.nameFor(source)
        val idle = state.conversationIdle()
        val awaitingReceipt = outstanding?.selection === entry.slot
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedButton(
                modifier = Modifier.weight(1f),
                enabled = source != null && idle && (outstanding == null || awaitingReceipt) &&
                    (entry.slot !== selections.selectedSlot || state.selection.access == null),
                onClick = {
                    val current = connection.personalUiaSelections.value
                    if (source != null && state.conversationIdle() && connection.personalUiaSourceCurrent(source) &&
                        lifecycle.currentState == Lifecycle.State.RESUMED && current.selectedSlot === selections.selectedSlot &&
                        current.entries.any { it === entry } && personalUiaSavedChoiceAllowed(
                            entry.slot, current.selectedSlot, state.selection.access != null, connection.personalUiaReceipts.value.keys,
                        )
                    ) {
                        state.selection.receiptNotice = null
                        state.requests.read = PersonalUiaRead(source) { connection.reopenPersonalUiaVisit(source, entry) }
                    }
                },
            ) {
                Text(when {
                    name == null -> stringResource(R.string.personal_uia_verify_saved, index + 1)
                    nameCounts.getValue(personalUiaNameKey(name)) > 1 ->
                        stringResource(R.string.personal_uia_distinct_saved, name, index + 1)
                    else -> name
                })
            }
            TextButton(enabled = idle && !awaitingReceipt, onClick = {
                val current = connection.personalUiaSelections.value
                if (state.conversationIdle() && lifecycle.currentState == Lifecycle.State.RESUMED &&
                    current.selectedSlot === selections.selectedSlot && current.entries.any { it === entry }
                ) removeSavedPersonalUiaSelection(connection, state, entry, selections.selectedSlot)
            }) { Text(stringResource(R.string.personal_uia_remove_selection)) }
        }
    }
}

private fun removeSavedPersonalUiaSelection(
    connection: HarwConnection,
    state: PersonalUiaScreenState,
    entry: PersonalUiaEntry,
    selectedSlot: Any?,
) {
    if (state.requests.deleting) return
    state.requests.deleting = true
    state.scope.launch {
        try {
            if (!connection.removePersonalUiaSelection(entry)) {
                state.selection.unavailable = true
            } else if (entry.slot === selectedSlot) {
                state.conversation.cycle?.close()
                state.conversation.cycle = null
                state.selection.access?.retire()
                state.selection.access = null
                state.conversation.history = null
                state.conversation.historyRead = null
                state.selection.receiptNotice = null
            }
        } finally {
            state.requests.deleting = false
        }
    }
}

@Composable
private fun PersonalUiaReceiptControls(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    outstanding: PersonalUiaReceiptEntry?,
    hasSavedCycle: Boolean,
    onProtectHistory: () -> Unit,
) {
    if (outstanding != null && state.conversation.send == null) {
        OutlinedButton(
            enabled = !state.requests.deleting && source != null && state.selection.receiptRead == null &&
                state.conversation.historyRead == null && state.requests.read == null && outstanding.handle.isRecoverable(),
            onClick = {
                if (source != null && state.conversationIdle() && connection.personalUiaReceiptCurrent(source, outstanding) &&
                    outstanding.handle.isRecoverable() && lifecycle.currentState == Lifecycle.State.RESUMED
                ) {
                    onProtectHistory()
                    state.selection.receiptNotice = null
                    state.selection.receiptRead = PersonalUiaStatusRead(source, outstanding)
                }
            },
        ) { Text(stringResource(R.string.personal_uia_receipt_check)) }
        OutlinedButton(
            enabled = state.selection.receiptRead == null && !state.requests.deleting && (!hasSavedCycle || source != null),
            onClick = {
                if (!state.requests.deleting) {
                    state.requests.deleting = true
                    state.scope.launch {
                        try {
                            if (connection.discardPersonalUiaReceipt(outstanding)) {
                                state.selection.receiptNotice = null
                                state.conversation.submitStatus = null
                            } else state.selection.receiptNotice = R.string.personal_uia_receipt_failed
                        } finally {
                            state.requests.deleting = false
                        }
                    }
                }
            },
        ) { Text(stringResource(R.string.personal_uia_receipt_forget)) }
    }
    if (state.selection.receiptRead != null) Text(stringResource(R.string.personal_uia_receipt_checking))
    state.selection.receiptNotice?.let { Text(stringResource(it)) }
}

@Composable
private fun PersonalUiaConversationControls(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    outstanding: PersonalUiaReceiptEntry?,
    onProtectHistory: () -> Unit,
    documentPicker: PersonalDocumentPicker,
    chooseDocument: (Array<String>) -> Unit,
    unlocked: () -> Boolean,
) {
    val selected = state.selection.access ?: return
    state.conversation.submitStatus?.let { status ->
        PersonalUiaSubmitNotice(
            state = status,
            sending = stringResource(R.string.personal_uia_submit_sending),
            confirmed = stringResource(R.string.personal_uia_submit_confirmed),
            refreshRequired = stringResource(R.string.personal_uia_submit_refresh_required),
        )
    }
    val view = state.conversation.history
    fun current() = source != null && view != null && state.conversation.history === view &&
        state.selection.access === selected && view.selected(connection.personalUiaSelections.value.selectedSlot) &&
        lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(source) &&
        selected.presentation() != null
    if (view != null && !view.selected(connection.personalUiaSelections.value.selectedSlot)) {
        LaunchedEffect(view) {
            if (state.conversation.history === view && state.selection.access === selected) {
                selected.retire()
                state.conversation.history = null
                state.selection.access = null
            }
        }
        return
    }
    val doubleTapMillis = LocalViewConfiguration.current.doubleTapTimeoutMillis
    val read = view?.pending
    if (view != null && read != null) {
        LaunchedEffect(lifecycle, connection, source, selected, view, read) {
            view.load(read, ::current, selected::historyPart)
        }
    }
    PersonalUiaHistory(
        view = view,
        loading = state.conversation.historyRead != null,
        enabled = state.conversationIdle(),
        onReopen = { row, section ->
            if (view != null && current() && state.conversationIdle()) {
                onProtectHistory()
                view.openLatest(row, section, SystemClock.uptimeMillis())
            }
        },
        onPart = { row, section ->
            if (view != null && current() && (state.conversationIdle() || view.opened === row) &&
                view.request(row, section, SystemClock.uptimeMillis(), doubleTapMillis)
            ) onProtectHistory()
        },
        canSuggest = outstanding == null,
        onSuggest = { row ->
            if (view != null && current() && unlocked() && state.conversationIdle() &&
                !view.expired && row in view.rows && outstanding == null
            ) {
                row.noteSelector()?.let { selector ->
                    onProtectHistory()
                    selected.requestedSuggestion.value = selector
                }
            }
        },
        onRead = { older, interactive ->
            if (state.conversation.history === view) {
                requestPersonalUiaHistory(connection, lifecycle, state, onProtectHistory, older, interactive)
            }
        },
    )
    state.conversation.history?.permit?.takeIf { outstanding == null }?.let { permit ->
        if (source != null && !permit.invalidated && !permit.used) {
            PersonalDocumentControls(
                documentPicker, connection, source, selected, permit,
                active = {
                    current() && unlocked() && state.conversationIdle() && selected.canSubmitNow() &&
                        connection.personalUiaSelections.value.selectedSlot?.let { it in connection.personalUiaReceipts.value } == false
                },
                protect = onProtectHistory, launchPicker = chooseDocument,
            )
        }
        PersonalUiaComposer(
            permit = permit,
            readingPart = { state.conversation.history?.opened != null || state.conversation.cycle?.busy == true },
            label = stringResource(R.string.personal_uia_submit_message),
            sendLabel = stringResource(R.string.personal_uia_submit_send),
            limitLabel = stringResource(R.string.personal_uia_submit_limit),
            canSubmitNow = {
                state.conversationIdle() && state.selection.access === selected &&
                    connection.personalUiaSelections.value.selectedSlot?.let { it in connection.personalUiaReceipts.value } == false &&
                    lifecycle.currentState == Lifecycle.State.RESUMED && selected.canSubmitNow()
            },
            onSubmit = { submitPersonalUiaMessage(connection, source, lifecycle, state, selected, onProtectHistory, it) },
        )
    }
}

private fun requestPersonalUiaHistory(
    connection: HarwConnection,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    onProtectHistory: () -> Unit,
    older: Boolean,
    interactive: Boolean,
) {
    val expected = state.selection.access ?: return
    val slot = connection.personalUiaSelections.value.selectedSlot ?: return
    val previous = state.conversation.history
    if (!state.conversationIdle() || (older && previous?.hasOlder != true) ||
        (previous != null && !previous.selected(slot)) || expected.presentation() == null ||
        lifecycle.currentState != Lifecycle.State.RESUMED
    ) return
    onProtectHistory()
    previous?.draftForReload(slot)?.let { state.conversation.retainedDraft = it }
    state.conversation.history = null
    state.selection.unavailableHistory = null
    state.conversation.historyRead = PersonalUiaHistoryRead(expected, older, interactive, slot)
}

private fun submitPersonalUiaMessage(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    expected: PersonalUiaAccess,
    onProtectHistory: () -> Unit,
    text: String,
) {
    val route = source ?: return
    val selectedEntry = connection.personalUiaSelections.value.selected ?: return
    if (!state.conversationIdle() || state.selection.access !== expected ||
        connection.personalUiaReceipts.value[selectedEntry.slot] != null || !connection.personalUiaSourceCurrent(route) ||
        lifecycle.currentState != Lifecycle.State.RESUMED
    ) return
    state.conversation.history = null
    val attempt = try {
        expected.prepareSubmit(text)
    } catch (_: Exception) {
        null
    }
    if (attempt == null) {
        state.conversation.submitStatus = PersonalUiaSubmitState.RefreshRequired
        return
    }
    val receipt = PersonalUiaReceiptEntry(
        PersonalUiaReceiptScope(route.profile, route.profileVisit, route.deviceNodeId), selectedEntry.slot, attempt.receipt(),
    )
    if (!connection.retainPersonalUiaReceipt(route, receipt)) {
        attempt.discardBeforeDispatch()
        receipt.handle.purge()
        return
    }
    onProtectHistory()
    state.selection.receiptNotice = null
    state.conversation.submitStatus = PersonalUiaSubmitState.Sending
    state.conversation.cycle?.close()
    state.conversation.cycle = PersonalUiaCycle(receipt, text, expected::discardCycle)
    state.conversation.send = PersonalUiaSend(expected, attempt, receipt, PersonalUiaRetainedDraft(selectedEntry.slot, text))
}

@Composable
private fun PersonalUiaHistory(
    view: PersonalUiaHistoryView?,
    loading: Boolean,
    enabled: Boolean,
    onReopen: (PersonalUiaHistoryRow, PersonalUiaHistoryRow.Section) -> Unit,
    onPart: (PersonalUiaHistoryRow, PersonalUiaHistoryRow.Section) -> Unit,
    canSuggest: Boolean,
    onSuggest: (PersonalUiaHistoryRow) -> Unit,
    onRead: (older: Boolean, interactive: Boolean) -> Unit,
) {
    OutlinedButton(enabled = enabled, onClick = { onRead(false, false) }) {
        Text(stringResource(R.string.personal_uia_history_recent))
    }
    OutlinedButton(enabled = enabled, onClick = { onRead(false, true) }) {
        Text(stringResource(R.string.personal_uia_submit_open))
    }
    if (loading) Text(stringResource(R.string.personal_uia_history_loading))
    val shown = view ?: return
    if (shown.expired) Text(stringResource(R.string.personal_uia_history_expired))
    if (shown.rows.isEmpty()) Text(stringResource(R.string.personal_uia_history_empty))
    if (shown.hasOlder) {
        OutlinedButton(enabled = enabled, onClick = { onRead(true, shown.interactive) }) {
            Text(stringResource(R.string.personal_uia_history_older))
        }
    }
    for (message in shown.rows) {
        Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium, tonalElevation = 1.dp) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                val label = when (message.role) {
                    MobilePersonalUiaMessageRole.USER -> R.string.personal_uia_history_you
                    MobilePersonalUiaMessageRole.ASSISTANT -> R.string.personal_uia_history_assistant
                }
                Text(stringResource(label), style = MaterialTheme.typography.labelLarge)
                message.recordedAt?.let {
                    Text(personalUiaTimestamp(it), style = MaterialTheme.typography.labelSmall)
                }
                if (message.linkedAlert) {
                    Text(stringResource(R.string.uia_alert_linked), style = MaterialTheme.typography.labelLarge)
                }
                if (message.assistantInitiated) {
                    Text(stringResource(R.string.personal_uia_history_outreach), style = MaterialTheme.typography.labelSmall)
                }
                val section = message.section
                val notice = if (message.failed) R.string.personal_uia_history_part_failed else message.notice
                if (notice != null) {
                    Text(
                        stringResource(notice),
                        style = MaterialTheme.typography.labelLarge,
                        color = MaterialTheme.colorScheme.primary,
                    )
                }
                Text(message.text, style = MaterialTheme.typography.bodyMedium)
                if (!shown.expired && message.noteSelector() != null) {
                    TextButton(enabled = enabled && canSuggest, onClick = { onSuggest(message) }) {
                        Text(stringResource(R.string.owner_note_from_turn))
                    }
                }
                if (section.number > 1) {
                    OutlinedButton(enabled = enabled, onClick = { onReopen(message, section) }) {
                        Text(stringResource(R.string.personal_uia_history_reopen_part))
                    }
                } else if (section.message.hasNextPart()) {
                    OutlinedButton(enabled = enabled, onClick = { onPart(message, section) }) {
                        Text(stringResource(R.string.personal_uia_history_read_more))
                    }
                } else if (notice != null) {
                    Text(stringResource(R.string.personal_uia_history_excerpt), style = MaterialTheme.typography.labelSmall)
                }
                if (message.expired) {
                    OutlinedButton(enabled = enabled, onClick = { onRead(false, shown.interactive) }) {
                        val action = if (shown.interactive) R.string.personal_uia_submit_open
                        else R.string.personal_uia_history_recent
                        Text(stringResource(action))
                    }
                }
                if (shown.opened === message) {
                    PersonalUiaPartDialog(
                        role = stringResource(label),
                        row = message,
                        loading = shown.pending != null,
                        onMore = { onPart(message, section) },
                        onClose = shown::close,
                    )
                }
            }
        }
    }
}
