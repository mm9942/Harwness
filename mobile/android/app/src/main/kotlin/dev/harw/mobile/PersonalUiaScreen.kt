package dev.harw.mobile

import androidx.compose.foundation.layout.size

import android.os.SystemClock
import androidx.activity.ComponentActivity
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Dns
import androidx.compose.material.icons.outlined.ExpandLess
import androidx.compose.material.icons.outlined.ExpandMore
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.Layout
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalViewConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.ViewModelProvider
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.withContext
import java.util.IdentityHashMap
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileException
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
    // Known only for a choice of the directory.
    val instanceId: String? = null,
    val load: suspend () -> PersonalUiaAccess?,
)
private class PersonalUiaHistoryRead(
    val access: PersonalUiaAccess,
    val older: Boolean,
    val interactive: Boolean,
    val slot: Any,
    val alert: PersonalUiaAlertVisit? = null,
    // The page after a reply. New text still joins the next messages while it loads.
    val afterReply: Boolean = false,
    // What the host applied to that reply. Every other read clears the line.
    val applied: PersonalUiaAppliedTurn? = null,
)
private class PersonalUiaSend(
    val access: PersonalUiaAccess,
    val attempt: MobilePersonalUiaPendingSend,
    val receipt: PersonalUiaReceiptEntry,
    val text: String,
    // The next message this send delivers, or null for one sent directly.
    val followUp: String?,
    /** Kept only after a definite outcome without a reply. */
    val files: PersonalUiaFileDraft? = null,
) {
    val stop = AssistantStop(followUp.orEmpty())
    val stopSupported = attempt.stopSupported()
    // Read before the submit. A finished message no longer names its conversation.
    val thread: String? = receipt.handle.thread()
    // Until then the saved draft still holds a direct message.
    var left = false
}

/** An open outcome and the next message it belongs to. Outlives a visit, but not this screen. */
private class PersonalUiaFollowUpCheck(val receipt: PersonalUiaReceiptEntry, val item: String?, due: Boolean) {
    var status by mutableStateOf<MobilePersonalUiaReceiptStatus?>(null)
    // The app was left since, so its return may check once more.
    var due by mutableStateOf(due)
    var repeated = false
    val thread: String? = receipt.handle.thread()
}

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
    var check by mutableStateOf<PersonalUiaFollowUpCheck?>(null)
    // Instance IDs by entry slot. Reopening an entry does not name its instance.
    val instances = IdentityHashMap<Any, String>()
    // Outlives a visit, so a pause never resets the choice unseen. Another assistant does.
    private val turnChoices = HashMap<String?, PersonalUiaTurnChoice>()
    val threads = PersonalUiaThreadMemory()

    /** Each conversation has its own choice. */
    fun turnChoice(thread: String?): PersonalUiaTurnChoice = turnChoices.getOrPut(thread) { PersonalUiaTurnChoice() }
}

private class PersonalUiaScreenSelection {
    var access by mutableStateOf<PersonalUiaAccess?>(null)
    var alert by mutableStateOf<PersonalUiaAlertVisit?>(null)
    var receiptRead by mutableStateOf<PersonalUiaStatusRead?>(null)
    var receiptNotice by mutableStateOf<Int?>(null)
    var settingsNotice by mutableStateOf<Int?>(null)
    var unavailable by mutableStateOf(false)
    var unavailableHistory by mutableStateOf<Int?>(null)
    // One automatic open per visit. A visit retired on screen never reopens by itself.
    var autoOpened by mutableStateOf(false)
    // Opening for writing failed on this source, so the next automatic read asks for reading only.
    var writingRefused by mutableStateOf(false)
}

private class PersonalUiaScreenConversation(
    val followUps: AssistantFollowUps,
    val savedDraft: PersonalUiaSavedDraft,
    /** The named conversation, or null for the main one. */
    val thread: String?,
) {
    var followUpDraft by mutableStateOf("")
    var edit by mutableStateOf<AssistantFollowUpEdit?>(null)
    var retainedDraft: PersonalUiaRetainedDraft? = null
    var historyRead by mutableStateOf<PersonalUiaHistoryRead?>(null)
    var history by mutableStateOf<PersonalUiaHistoryView?>(null)
    var send by mutableStateOf<PersonalUiaSend?>(null)
    var cycle by mutableStateOf<PersonalUiaCycle?>(null)
    var submitStatus by mutableStateOf<PersonalUiaSubmitState?>(null)
    // The automatic first read of this visit was decided.
    var opened by mutableStateOf(false)
    // The shown page is an older one.
    var older by mutableStateOf(false)

    fun draftText(): String? = personalUiaDraftText(
        settled = savedDraft.settled,
        held = retainedDraft != null || send?.let { it.followUp == null && !it.left } == true,
        field = history?.permit?.takeIf { !it.used }?.draft,
        followUp = followUpDraft,
        replying = send != null || historyRead?.afterReply == true,
    )

    /** A text that returns to the field joins what was written meanwhile. */
    suspend fun saveReturned(text: String) = savedDraft.save(joinPersonalUiaDrafts(text, followUpDraft) ?: text)
}

/** References to the existing state at each lifetime, without a second copy of any field. */
private class PersonalUiaScreenState(
    val requests: PersonalUiaScreenRequests,
    val selection: PersonalUiaScreenSelection,
    val conversation: PersonalUiaScreenConversation,
    val threads: PersonalUiaThreads,
    val scope: CoroutineScope,
) {
    fun selectionIdle(): Boolean = !requests.deleting && requests.read == null && !threads.resolving &&
        conversation.send == null && selection.receiptRead == null && conversation.history?.opened == null &&
        conversation.cycle?.busy != true

    fun conversationIdle(): Boolean = selectionIdle() && conversation.historyRead == null

    /** False in a project whose own memory is not certainly usable. Such a conversation can only be read. */
    fun writable(): Boolean = personalUiaThreadWritable(threads.current)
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
    openLocal: Boolean,
    localConnection: HarwConnection,
    localOpening: LocalUiaOpening,
    onOpenLocalUia: (LocalPersonalUiaChoice) -> Unit,
    onNewLocalUiaWork: (String) -> Unit,
    onCancelLocalUia: () -> Unit,
    onOpenSettings: () -> Unit,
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
    onOpenSession: (String) -> Boolean,
    onBack: () -> Unit,
    onOpenMonitor: (() -> Unit)? = null,
) {
    if (openLocal) {
        LocalPersonalUiaScreen(
            localConnection, localOpening, onOpenLocalUia, onNewLocalUiaWork, onCancelLocalUia, onOpenSettings,
            viewingLocal, privateChatAvailable, onOpenPrivate, onBack, onOpenMonitor,
        )
        return
    }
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
    val context = LocalContext.current
    val threads = remember(selected) { PersonalUiaThreads() }
    val projects = remember(selected) { PersonalUiaProjectsState() }
    val conversation = remember(selected, threads.current?.id) {
        val thread = threads.current?.id
        val instance = selected?.let { access ->
            connection.personalUiaSelections.value.selectedSlot?.let { requests.instances[it] } ?: access.conversationOwner()
        }
        fun storage(key: (String, String?) -> String) =
            instance?.let { assistantFollowUpStorage(context, connection, key(it, thread)) }
        PersonalUiaScreenConversation(
            AssistantFollowUps(storage(::personalUiaThreadFollowUps), ::validPersonalUiaMessage),
            PersonalUiaSavedDraft(storage(::personalUiaThreadDraft)),
            thread,
        )
    }
    val state = PersonalUiaScreenState(requests, selection, conversation, threads, rememberCoroutineScope())
    PersonalUiaSavedDraftEffect(conversation.savedDraft, conversation::draftText)
    val filePickers = rememberPersonalUiaFilePickers()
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
        // Also for a stale alert: opening the configured UIA would hide its notice.
        selection.autoOpened = true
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
    LaunchedEffect(selected, conversation) {
        val destination = selection.alert
        selection.alert = null
        if (selected == null) return@LaunchedEffect
        fun ready() = destination?.current(connection) != false && workUnlocked() &&
            lifecycle.currentState == Lifecycle.State.RESUMED && state.conversationIdle()
        // An alert always belongs to the main conversation and leaves the last choice as it is.
        if (destination != null) {
            threads.resolved = true
        } else if (!threads.resolved && ready() &&
            openLastPersonalUiaThread(connection, state, selected)
        ) {
            // The named conversation starts this effect again.
            return@LaunchedEffect
        }
        conversation.savedDraft.load()
        // One read per verified visit and conversation. A stale alert reads nothing.
        if (ready()) {
            if (destination?.notices == true) personalUiaNoticeOpening.request(destination.watch.slot)
            if (destination != null && !destination.notices) {
                onProtectHistory()
                conversation.historyRead = PersonalUiaHistoryRead(
                    selected, older = false, interactive = false, slot = destination.watch.slot, alert = destination,
                )
            } else {
                requestPersonalUiaHistory(
                    connection, lifecycle, state, onProtectHistory,
                    older = false, interactive = destination == null && !selection.writingRefused,
                )
            }
        }
        conversation.opened = true
    }

    // Only an entry with a message whose outcome is open, or with a document just
    // picked for it, is checked again here. Otherwise the device setting decides.
    // A sealed cold start still requires review.
    LaunchedEffect(documentPicker.ticket?.uri, PersonalUiaFileDrafts.returning) {
        if (alert != null) return@LaunchedEffect
        // The picker delivers its result before the Activity resumes.
        lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
        val owner = workOwner ?: return@LaunchedEffect
        val ticket = documentPicker.ticket
        val resumes = connection.personalUiaReceipts.value[owner.slot] != null ||
            (ticket?.uri != null && ticket.current(connection)) ||
            PersonalUiaFileDrafts.returns(owner.reference)
        if (resumes && source != null && !returning && owner.nameFor(source) != null && selection.access == null &&
            state.selectionIdle() && workUnlocked() &&
            connection.personalUiaSourceCurrent(source) && connection.personalUiaSelections.value.selected === owner
        ) {
            selection.autoOpened = true
            requests.read = PersonalUiaRead(source) { connection.reopenPersonalUiaVisit(source, owner) }
        }
    }

    PersonalUiaVisitLifecycle(connection, source, lifecycle, state, selected)
    PersonalUiaSelectionEffect(connection, source, lifecycle, state)
    PersonalUiaHistoryEffect(connection, source, lifecycle, state, selected)
    PersonalUiaSendEffect(connection, source, lifecycle, state, selected)
    PersonalUiaReceiptEffect(connection, source, lifecycle, state)
    PersonalUiaFollowUpEffect(connection, source, lifecycle, state, selected, onProtectHistory)
    PersonalUiaOfflineCopyEffect(connection, selected, conversation.history, conversation.older, threads.current)

    val workspace by connection.state.collectAsState()
    val projectVisit = workspace.overviewVisit()
    val instance = remember(selected) { selected?.conversationOwner() }
    val projectModel = rememberAssistantProjectModel()
    if (projectModel != null) AssistantProjectPages(connection, projectModel, projectVisit, instance, projects)
    PersonalUiaProjectRefreshEffect(state, projects)

    val presentation = selected?.presentation()
    val slots = if (source != null && selected != null && presentation != null && workOwner != null) {
        personalUiaScreenSlots(
            connection, source, lifecycle, state, selected, workOwner, presentation.displayName,
            workUnlocked, onProtectHistory, onOpenSession,
        )
    } else null
    var privateToolsExpanded by remember(selected) { mutableStateOf(returning) }
    LaunchedEffect(returning) {
        if (returning) privateToolsExpanded = true
    }
    val scroll = rememberScrollState()
    LaunchedEffect(selected, conversation) { scroll.scrollTo(0) }
    // Stay at the newest message until the owner scrolls away.
    LaunchedEffect(conversation.history, conversation.send != null, privateToolsExpanded) {
        if (privateToolsExpanded || (conversation.history == null && conversation.send == null)) return@LaunchedEffect
        var placed = scroll.value
        snapshotFlow { scroll.maxValue }.collect { end ->
            if (scroll.value == minOf(placed, end)) {
                scroll.scrollTo(end)
                placed = scroll.value
            }
        }
    }
    fun openThread(thread: PersonalUiaThread?) =
        openPersonalUiaThread(connection, lifecycle, state, selected, thread, onProtectHistory)
    @Composable
    fun VisitControls() {
        PersonalUiaSelectionControls(connection, source, lifecycle, state, selections, recovery.saved, outstanding)
        PersonalUiaReceiptControls(
            connection, source, lifecycle, state, outstanding, selections.selected?.cycleDocument != null, onProtectHistory,
            onOpenThread = { id ->
                openThread(id?.let {
                    PersonalUiaThread(
                        it, null,
                        back = if (isPersonalUiaProjectThread(it)) personalUiaProjectBack(threads.current) else null,
                    )
                })
            },
        )
    }
    @Composable
    fun DirectoryControls() {
        if (personalUiaDirectoryVisible(selected != null, showWork, workOwner != null)) {
            CloudPersonalUiaDirectory(
                connection = connection,
                source = source,
                enabled = state.selectionIdle() && recovery.allowsSelection && receipts.isEmpty(),
                opening = requests.read != null,
                autoOpen = cloudUiaAutoOpen(
                    autoOpened = selection.autoOpened,
                    alertPending = alert != null,
                    returning = returning,
                    documentPicked = documentPicker.ticket?.uri != null || PersonalUiaFileDrafts.returning,
                    receiptPending = receipts.isNotEmpty(),
                ) && workUnlocked(),
                onAutoOpen = { selection.autoOpened = true },
                onOpen = { expected, choice ->
                    if (state.selectionIdle() && recovery.allowsSelection && connection.personalUiaReceipts.value.isEmpty()) {
                        selection.autoOpened = true
                        selection.receiptNotice = null
                        requests.read = PersonalUiaRead(expected, instanceId = choice.instanceId) {
                            connection.openPersonalUiaVisit(expected, choice)
                        }
                    }
                },
                onOpenSettings = onOpenSettings,
            )
        } else {
            // Leaving the page retires the visit.
            TextButton(enabled = state.conversationIdle(), onClick = {
                if (state.conversationIdle()) onOpenSettings()
            }) { Text(stringResource(R.string.assistant_settings_open_cloud)) }
        }
    }
    @Composable
    fun InboxAndSettings() {
        if (source != null && selected != null && presentation != null && workOwner != null) {
            PersonalUiaInbox(
                connection, source, workOwner, selected, presentation.displayName,
                // The inbox belongs to the main conversation.
                page = conversation.history.takeIf { threads.current == null },
                loadingPage = selection.alert != null || !conversation.opened ||
                    conversation.historyRead != null || conversation.send != null,
                idle = state::conversationIdle,
                currentVisit = { selection.access === selected && workUnlocked() },
                onRetire = { notice ->
                    retirePersonalUiaVisit(connection, state, selected, workOwner, notice)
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
                    retirePersonalUiaVisit(connection, state, selected, workOwner, notice)
                },
                onAskSetup = if (threads.current == null) ({ conversation.history?.permit?.askSetup() == true }) else null,
            )
            slots?.Content()
        }
    }
    @Composable
    fun WorkControls() {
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
    }
    @Composable
    fun ThreadControls() {
        if (selected != null && workOwner != null) {
            PersonalUiaThreadsPanel(
                selected, workOwner, threads, requests.threads,
                idle = state::conversationIdle,
                current = {
                    selection.access === selected && workUnlocked() &&
                        lifecycle.currentState == Lifecycle.State.RESUMED && selected.presentation() != null
                },
                canSwitch = state::conversationIdle,
                onProtect = onProtectHistory,
                onRetire = { notice -> retirePersonalUiaVisit(connection, state, selected, workOwner, notice) },
                onOpen = ::openThread,
            )
        }
    }
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(
            presentation?.let { personalUiaThreadTitle(it.displayName, threads.current) }
                ?: stringResource(R.string.personal_uia_title),
            onBack,
        ) {
            MonitorAction(onOpenMonitor)
            if (presentation != null && workOwner != null && workOwner.nameFor(source) == presentation.displayName) {
                visiblePersonalUiaBadge(workOwner.inbox)?.let { badge ->
                    PersonalUiaAvatar(badge, Modifier.size(32.dp))
                }
            }
            if (presentation != null) AssistantModeBadge(AssistantMode.Persistent)
            slots?.Header()
        }
        if (presentation != null && selected != null && workOwner != null && source != null) {
            PersonalUiaPrimaryModel(
                selected, workOwner, refreshPending = { conversation.historyRead?.afterReply == false },
                currentVisit = {
                    lifecycle.currentState == Lifecycle.State.RESUMED && selection.access === selected && workUnlocked() &&
                        connection.personalUiaActivityCurrent(source, workOwner) &&
                        connection.personalUiaSelections.value.selected?.reference === workOwner.reference &&
                        selected.presentation()?.displayName == presentation.displayName
                },
                modifier = Modifier.padding(horizontal = pageInset, vertical = 2.dp),
            )
        }
        if (presentation != null && selected != null && workOwner != null) {
            val manager = projectModel?.takeIf { instance != null && it.supported(projectVisit) }
            PersonalUiaProjectsBar(
                selected, workOwner, projects, threads, requests.threads,
                settled = { conversation.opened && state.conversationIdle() },
                idle = state::conversationIdle,
                current = {
                    selection.access === selected && workUnlocked() &&
                        lifecycle.currentState == Lifecycle.State.RESUMED && selected.presentation() != null
                },
                canSwitch = state::conversationIdle,
                onProtect = onProtectHistory,
                onRetire = { notice -> retirePersonalUiaVisit(connection, state, selected, workOwner, notice) },
                onOpen = ::openThread,
                onWritable = {
                    // The shown page was read while nothing could be sent.
                    if (conversation.history?.permit == null && !conversation.older) {
                        requestPersonalUiaHistory(
                            connection, lifecycle, state, onProtectHistory, older = false, interactive = true,
                        )
                    }
                },
                onNew = if (manager != null && instance != null) ({
                    // Without the function nothing opens, also not the older dialog for projects.
                    manager.startCreate(connection, projectVisit, instance) {}
                }) else null,
                onSettings = if (manager != null && instance != null) ({ projectId: String, label: String ->
                    manager.openAssistantProject(connection, projectVisit, instance, projectId, label)
                }) else null,
            )
        }
        Column(
            Modifier.weight(1f).verticalScroll(scroll).padding(horizontal = pageInset, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            ServerVisibilityNote()
            val toolsAvailable = presentation != null && selected != null && workOwner != null && source != null
            if (presentation != null || requests.read != null || selection.unavailable || selection.unavailableHistory != null) {
                val status = personalUiaScreenStatus(
                    presentation?.availability, requests.read != null, selection.unavailable,
                    selection.unavailableHistory, source != null,
                )
                if (status != R.string.personal_uia_presentation_available || !toolsAvailable) {
                    Text(stringResource(status), style = MaterialTheme.typography.labelMedium)
                }
                selection.unavailableHistory?.takeIf { it != status }?.let {
                    Text(stringResource(it), style = MaterialTheme.typography.bodySmall)
                }
            }
            PendingPersonalDocument(documentPicker)
            if (!toolsAvailable) DirectoryControls()
            if (presentation == null) VisitControls()
            // Without a connection only the saved copy can be read.
            if (source == null) PersonalUiaOfflineCopyPanel(connection, workUnlocked, onProtectHistory)
            selection.settingsNotice?.let { Text(stringResource(it)) }
            if (toolsAvailable) {
                PersonalUiaConversationTools(privateToolsExpanded, { privateToolsExpanded = !privateToolsExpanded }) {
                    if (presentation?.availability == MobilePersonalUiaAvailability.AVAILABLE) {
                        Text(
                            stringResource(R.string.personal_uia_presentation_available),
                            style = MaterialTheme.typography.labelMedium,
                        )
                    }
                    DirectoryControls()
                    InboxAndSettings()
                    WorkControls()
                    ThreadControls()
                    if (threads.current != null && !isPersonalUiaProjectThread(threads.current?.id)) {
                        PersonalUiaThreadNote()
                    }
                }
            } else {
                WorkControls()
                if (presentation != null) {
                    ThreadControls()
                    if (threads.current != null && !isPersonalUiaProjectThread(threads.current?.id)) {
                        PersonalUiaThreadNote()
                    }
                }
            }
            if (privateChatAvailable) {
                PersonalUiaPrivateChatButton(viewingLocal, enabled = state.conversationIdle(), onOpenPrivate)
            }
            if (presentation != null) {
                threads.notice?.let { Text(stringResource(it)) }
                if (isPersonalUiaProjectThread(threads.current?.id)) {
                    Text(stringResource(R.string.uia_projects_limits), style = MaterialTheme.typography.bodySmall)
                }
                PersonalUiaConversationControls(
                    connection, source, lifecycle, state, presentation.displayName, outstanding, onProtectHistory,
                    documentPicker, chooseDocument, workUnlocked, slots,
                )
                // An open message outcome is settled where the composer would be.
                VisitControls()
            }
        }
        if (source != null && selected != null && presentation != null) {
            PersonalUiaWritingArea(
                connection, source, lifecycle, state, selected, outstanding, onProtectHistory, filePickers, workUnlocked,
            )
        }
    }
}

/** Keep inbox reads and in-flight owner actions attached to the visit when the tools are folded. */
@Composable
internal fun PersonalUiaConversationTools(
    expanded: Boolean,
    onToggle: () -> Unit,
    content: @Composable () -> Unit,
) {
    val state = stringResource(
        if (expanded) R.string.conversation_tools_expanded else R.string.conversation_tools_collapsed,
    )
    Column {
        TextButton(onClick = onToggle, modifier = Modifier.semantics { stateDescription = state }) {
            Text(stringResource(R.string.conversation_optional_tools))
            Icon(if (expanded) Icons.Outlined.ExpandLess else Icons.Outlined.ExpandMore, null)
        }
        Layout(content = {
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) { content() }
        }) { nodes, constraints ->
            if (expanded) {
                val panel = nodes.single().measure(constraints)
                layout(panel.width, panel.height) { panel.placeRelative(0, 0) }
            } else {
                // Unplaced controls have no focus or hit targets. Disposing them
                // here would cancel reviews and clear the inbox's live witness.
                layout(constraints.minWidth, constraints.minHeight) {}
            }
        }
    }
}

/** Apart from the page of the viewed connection, which can be the phone. It survives a rotation. */
@Composable
private fun rememberAssistantProjectModel(): ProjectMemoryModel? {
    val activity = LocalContext.current.findVaultActivity() as? ComponentActivity
    return remember(activity) {
        activity?.let { ViewModelProvider(it)["assistant.projects", ProjectMemoryModel::class.java] }
    }
}

/**
 * New projects and memory settings of the server assistant [instance]. They stay open through a pause, so
 * a running change keeps its one answer.
 */
@Composable
private fun AssistantProjectPages(
    connection: HarwConnection,
    model: ProjectMemoryModel,
    visit: OverviewVisit?,
    instance: String?,
    projects: PersonalUiaProjectsState,
) {
    val managed = model.instance
    // A missing visit closes nothing. The page of another assistant must not stay.
    LaunchedEffect(model, model.page != null, managed, instance, model.busy) {
        if (instance != null && model.page != null && managed != instance && !model.busy) model.close()
    }
    var opened by remember(model) { mutableStateOf(false) }
    LaunchedEffect(model, model.page != null) {
        if (model.page != null) opened = true
        else if (opened) {
            opened = false
            projects.refresh()
        }
    }
    ProjectMemoryHost(
        model = model,
        connection = connection,
        visit = visit,
        // A server assistant never opens a chat of the host.
        onOpenChat = { _, _ -> false },
        onOpenProject = { key -> if (managed != null) model.openProject(connection, visit, key, managed) },
        onOpenAssistantProject = { id -> managed != null && managed == instance && projects.request(id) },
    )
}

/** The host can lock or delete a project while a message is under way. Its state is read again without a reply. */
@Composable
private fun PersonalUiaProjectRefreshEffect(state: PersonalUiaScreenState, projects: PersonalUiaProjectsState) {
    LaunchedEffect(state.conversation, projects) {
        val conversation = state.conversation
        if (!isPersonalUiaProjectThread(conversation.thread)) return@LaunchedEffect
        var sending = false
        snapshotFlow { (conversation.send != null) to conversation.submitStatus }.collect { (now, status) ->
            if (!now && (status == PersonalUiaSubmitState.RefreshRequired || (sending && status == null))) {
                projects.refresh()
            }
            sending = now
        }
    }
}

/** Mount points of this visit. Each callback rechecks the live state like the panels around it. */
private fun personalUiaScreenSlots(
    connection: HarwConnection,
    source: PersonalUiaSource,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess,
    entry: PersonalUiaEntry,
    name: String,
    unlocked: () -> Boolean,
    onProtectHistory: () -> Unit,
    onOpenSession: (String) -> Boolean,
) = PersonalUiaSlots(
    PersonalUiaSlotProps(
        access = selected,
        entry = entry,
        name = name,
        coordinator = source.profile.serverNodeId,
        current = {
            lifecycle.currentState == Lifecycle.State.RESUMED &&
                state.selection.access === selected && unlocked() &&
                connection.personalUiaActivityCurrent(source, entry) &&
                connection.personalUiaSelections.value.selected?.reference === entry.reference &&
                selected.presentation()?.displayName == name
        },
        idle = state::conversationIdle,
        canChange = {
            connection.personalUiaReceipts.value.isEmpty() &&
                state.conversation.history?.permit?.draft.isNullOrEmpty() &&
                state.conversation.retainedDraft == null && state.conversation.cycle?.busy != true
        },
        onProtect = onProtectHistory,
        onRetire = { notice -> retirePersonalUiaVisit(connection, state, selected, entry, notice) },
        onOpenSession = onOpenSession,
        onDraft = { text ->
            state.conversation.retainedDraft == null &&
                state.conversation.history?.permit?.acceptDocument("", text) == true
        },
    ),
)

private fun retirePersonalUiaVisit(
    connection: HarwConnection,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess,
    entry: PersonalUiaEntry,
    notice: Int,
) {
    if (state.selection.access === selected) {
        state.conversation.cycle?.close()
        state.conversation.history = null
        selected.retire()
        state.selection.access = null
        state.selection.settingsNotice = notice
        connection.retirePersonalUiaProjection(entry.slot)
    }
}

/** The phone page. It shows no server state and touches no saved server selection. */
@Composable
private fun MonitorAction(onOpen: (() -> Unit)?) {
    onOpen?.let { open ->
        IconButton(onClick = open) {
            Icon(Icons.Outlined.Dns, contentDescription = stringResource(R.string.uia_monitor_open))
        }
    }
}

@Composable
private fun LocalPersonalUiaScreen(
    localConnection: HarwConnection,
    opening: LocalUiaOpening,
    onOpenUia: (LocalPersonalUiaChoice) -> Unit,
    onNewWork: (String) -> Unit,
    onCancel: () -> Unit,
    onOpenSettings: () -> Unit,
    viewingLocal: Boolean,
    privateChatAvailable: Boolean,
    onOpenPrivate: () -> Unit,
    onBack: () -> Unit,
    onOpenMonitor: (() -> Unit)? = null,
) {
    Column(Modifier.fillMaxSize()) {
        HarwHeader(stringResource(R.string.personal_uia_title), onBack) {
            MonitorAction(onOpenMonitor)
            AssistantModeBadge(AssistantMode.PrivateLocal)
        }
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            LocalPersonalUiaDirectory(localConnection, opening, onOpenUia, onNewWork, onCancel, onOpenSettings)
            if (privateChatAvailable) {
                PersonalUiaPrivateChatButton(viewingLocal, enabled = opening.pending == null, onOpenPrivate)
            }
        }
    }
}

@Composable
private fun PersonalUiaPrivateChatButton(viewingLocal: Boolean, enabled: Boolean, onOpen: () -> Unit) {
    OutlinedButton(onClick = onOpen, enabled = enabled) {
        Text(stringResource(if (viewingLocal) R.string.personal_uia_private_local else R.string.personal_uia_private_cloud))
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

/** True once a named conversation was chosen for this visit. Its own object then makes the first read. */
private suspend fun openLastPersonalUiaThread(
    connection: HarwConnection,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess,
): Boolean {
    val entry = connection.personalUiaSelections.value.selected ?: return false
    val threads = state.threads
    threads.resolving = true
    val choice = try {
        resolvePersonalUiaThread(
            selected, entry, connection.personalUiaReceipts.value[entry.slot]?.handle?.thread(), state.requests.threads,
        )
    } finally {
        threads.resolving = false
        threads.resolved = true
    }
    if (state.selection.access !== selected) return false
    threads.supported = choice.supported
    threads.notice = if (state.requests.threads.takeInterrupted(entry.slot)) R.string.uia_threads_unconfirmed
        else choice.notice
    val thread = choice.thread ?: return false
    selected.thread = thread.id
    threads.current = thread
    return true
}

/** The only way to another conversation. Text, waiting messages and an open outcome stay with their own one. */
private fun openPersonalUiaThread(
    connection: HarwConnection,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess?,
    thread: PersonalUiaThread?,
    onProtectHistory: () -> Unit,
) {
    val entry = connection.personalUiaSelections.value.selected ?: return
    if (selected == null || !state.conversationIdle() || state.selection.access !== selected ||
        selected.presentation() == null || lifecycle.currentState != Lifecycle.State.RESUMED ||
        selected.thread == thread?.id
    ) return
    onProtectHistory()
    val threads = state.threads
    val left = state.conversation
    left.savedDraft.flush(state.scope, left.draftText())
    left.cycle?.close()
    left.cycle = null
    state.selection.receiptNotice = null
    state.selection.settingsNotice = null
    threads.notice = null
    threads.resolved = true
    selected.thread = thread?.id
    threads.current = thread
    state.requests.threads.store(entry.slot, thread)
    // The host keeps no pointer to a project. It stays at the conversation before.
    if (isPersonalUiaProjectThread(thread?.id)) return
    state.scope.launch {
        fun wanted() = state.selection.access === selected && selected.thread == thread?.id
        // A failure never undoes the switch.
        if (!rememberPersonalUiaThread(selected, entry, thread?.id, ::wanted) && wanted()) {
            threads.notice = R.string.uia_threads_not_remembered
        }
    }
}

@Composable
private fun PersonalUiaVisitLifecycle(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess?,
) {
    // A pause can come long after the observer was installed for another conversation.
    val latest by rememberUpdatedState(state)
    DisposableEffect(state.conversation) {
        val shown = state.conversation
        val scope = state.scope
        onDispose {
            shown.savedDraft.flush(scope, shown.draftText())
            shown.cycle?.close()
        }
    }
    DisposableEffect(state.conversation.send) {
        val pending = state.conversation.send
        onDispose { pending?.let { discardUnstarted(connection, it) } }
    }
    DisposableEffect(lifecycle, source, selected) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                // Receipt lookup owns a separate reader. Cancel it before
                // releasing a history slot, even if composition is suspended.
                latest.requests.read = null
                latest.selection.alert = null
                latest.selection.receiptRead?.check?.cancel()
                latest.selection.receiptRead = null
                latest.conversation.savedDraft.flush(latest.scope, latest.conversation.draftText())
                // A verified visit can arrive before Compose installs its next observer.
                latest.conversation.cycle?.close()
                latest.conversation.cycle = null
                latest.selection.access?.retire()
                latest.selection.access = null
                latest.conversation.historyRead = null
                latest.conversation.history = null
                latest.conversation.retainedDraft = null
                latest.conversation.followUps.hide()
                latest.conversation.followUpDraft = ""
                latest.conversation.edit = null
                latest.requests.check?.due = true
                latest.conversation.send?.let { discardUnstarted(connection, it) }
                latest.conversation.send = null
                latest.selection.receiptNotice = null
                latest.conversation.submitStatus = null
                latest.selection.unavailable = false
                latest.selection.settingsNotice = null
                latest.selection.unavailableHistory = null
                // The pause ended this visit. Coming back may open the configured UIA once.
                latest.selection.autoOpened = false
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
                    val slot = connection.personalUiaSelections.value.selectedSlot
                    if (slot != null && pending.instanceId != null) state.requests.instances[slot] = pending.instanceId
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
                if (state.conversation.thread != null) {
                    // Says nothing about the main conversation, which opens next.
                    if (!pending.older) {
                        val project = isPersonalUiaProjectThread(state.conversation.thread)
                        state.requests.threads.store(pending.slot, state.threads.current?.back?.takeIf { project })
                        state.selection.settingsNotice = if (project) R.string.uia_projects_open_failed
                            else R.string.uia_threads_open_failed
                    }
                } else if (pending.interactive && !pending.older) state.selection.writingRefused = true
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
                    state.conversation.savedDraft.take()?.let { saved ->
                        PersonalUiaRetainedDraft(pending.slot, saved).restore(pending.slot, fresh)
                    }
                    if (!state.conversation.followUps.adding) {
                        joinPersonalUiaDrafts(fresh.draft, state.conversation.followUpDraft)?.let { joined ->
                            fresh.draft = joined
                            state.conversation.followUpDraft = ""
                        }
                    }
                }
                state.requests.turnChoice(state.conversation.thread).bind(pending.slot)
                state.requests.turnChoice(state.conversation.thread).applied = pending.applied
                state.conversation.history = result
                state.conversation.older = pending.older
                if (pending.interactive) state.selection.writingRefused = false
                val owner = connection.personalUiaSelections.value.selected
                if (source != null && owner != null && !pending.older && state.conversation.thread == null &&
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
        val followUps = state.conversation.followUps
        val item = pending.followUp
        fun current() = state.selection.access === pending.access && state.conversation.send === pending &&
            lifecycle.currentState == Lifecycle.State.RESUMED && pending.access.presentation() != null
        fun readLatest(applied: PersonalUiaAppliedTurn? = null) {
            if (source != null && connection.personalUiaSelections.value.selectedSlot === pending.receipt.selection &&
                connection.personalUiaReceipts.value.isEmpty() && connection.personalUiaSourceCurrent(source)
            ) {
                state.conversation.historyRead = PersonalUiaHistoryRead(
                    pending.access, older = false, interactive = true, slot = pending.receipt.selection, afterReply = true,
                    applied = applied,
                )
            }
        }
        var submitted = false
        var keepFiles = false
        try {
            if (source == null || !current()) return@LaunchedEffect
            val ready = connection.persistPendingPersonalUiaReceipt(source, pending.receipt)
            if (!current()) return@LaunchedEffect
            if (!ready || !connection.personalUiaReceiptCurrent(source, pending.receipt)) {
                // A queued message stays in its list.
                if (item == null) {
                    val typed = pending.access.memoryPicks.typed(pending.text)
                    state.conversation.retainedDraft = PersonalUiaRetainedDraft(pending.receipt.selection, typed)
                    state.conversation.saveReturned(typed)
                }
                state.selection.receiptNotice = if (ready) R.string.personal_uia_submit_not_started
                    else R.string.personal_uia_unsent_recovery
                state.conversation.submitStatus = null
                return@LaunchedEffect
            }
            // A message under way must not come back as unsent text, also not after the process ended.
            if (item == null && !withContext(NonCancellable) {
                    val conversation = state.conversation
                    pending.left = true
                    conversation.savedDraft.save(conversation.followUpDraft)
                    current().also {
                        if (!it) conversation.saveReturned(pending.access.memoryPicks.typed(pending.text))
                    }
                }
            ) return@LaunchedEffect
            submitted = true
            var unanswered = false
            val result = try {
                pending.attempt.submit()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                // Only Busy is certain to come before the dispatch.
                unanswered = error !is MobileException.Busy
                null
            }
            if (result == MobilePersonalUiaSubmitResult.CONFIRMED) {
                // Only the main conversation has completed work to keep.
                if (pending.thread != null) connection.forgetPersonalUiaReceipt(pending.receipt)
                else connection.completePersonalUiaReceipt(source, pending.receipt)
                if (item != null) followUps.confirmed(item)
                if (current()) {
                    // A confirmed send consumes its proof. Fetch only the latest
                    // authorized page. No retry on an uncertain or retired visit.
                    readLatest(pending.attempt.appliedTurn()?.let { PersonalUiaAppliedTurn(it.purposes, it.restriction) })
                    state.conversation.submitStatus = PersonalUiaSubmitState.Confirmed
                }
                return@LaunchedEffect
            }
            // The end of a stopped send can arrive before the answer to the stop.
            if (pending.stop.settle()) {
                keepFiles = true
                if (pending.receipt.handle.isRecoverable()) connection.discardPersonalUiaReceipt(pending.receipt)
                else connection.forgetPersonalUiaReceipt(pending.receipt)
                if (item != null) followUps.stopped(item)
                else followUps.stoppedMessage(pending.access.memoryPicks.typed(pending.text))
                if (current()) {
                    readLatest()
                    state.conversation.submitStatus = PersonalUiaSubmitState.Stopped
                }
                return@LaunchedEffect
            }
            if (unanswered && pending.thread != null && !pending.receipt.handle.isRecoverable()) {
                // A reply in a named conversation also ends its receipt, so the message may have arrived.
                if (connection.personalUiaSelections.value.selectedSlot === pending.receipt.selection) {
                    state.selection.receiptNotice = R.string.uia_threads_sent_unclear
                }
                if (current()) state.conversation.submitStatus = null
                if (item != null) followUps.unclear(item)
                return@LaunchedEffect
            }
            if (!pending.receipt.handle.isRecoverable()) {
                keepFiles = true
                val problem = pending.files?.let { pending.attempt.problem() }
                // Native preparation may take the send lane before a local failure
                // such as Busy. An unsent receipt must not block a fresh attempt.
                connection.forgetPersonalUiaReceipt(pending.receipt)
                // The text returns to the field. Nothing is sent by itself, and a next message stays in its list.
                val unsent = pending.access.memoryPicks.refuse(pending.text) ?: pending.text.takeIf { item == null }
                unsent?.let { typed ->
                    state.conversation.retainedDraft = PersonalUiaRetainedDraft(pending.receipt.selection, typed)
                    state.conversation.saveReturned(typed)
                }
                if (item != null) followUps.refused(item, R.string.assistant_follow_up_refused)
                if (problem != null) pending.files?.failed(problem)
                if (current()) {
                    if (problem != null) readLatest()
                    state.conversation.submitStatus = if (problem != null) null else PersonalUiaSubmitState.RefreshRequired
                }
                return@LaunchedEffect
            }
            if (item != null) followUps.unclear(item)
            if (pending.thread != null) {
                // The server cannot answer for a named conversation. The note at the receipt says so.
                if (current()) state.conversation.submitStatus = null
                return@LaunchedEffect
            }
            state.requests.check = PersonalUiaFollowUpCheck(pending.receipt, item, due = !current())
            if (current()) {
                state.conversation.submitStatus = PersonalUiaSubmitState.RefreshRequired
                // One read of the outcome. It never sends the message again.
                if (state.selection.receiptRead == null) {
                    state.selection.receiptRead = PersonalUiaStatusRead(source, pending.receipt)
                }
            }
        } catch (cancelled: CancellationException) {
            // The visit ended while the message was under way. The saved item comes back as unclear.
            if (submitted && pending.thread == null && state.requests.check?.receipt !== pending.receipt &&
                pending.receipt.handle.isRecoverable()
            ) {
                state.requests.check = PersonalUiaFollowUpCheck(pending.receipt, item, due = true)
            }
            throw cancelled
        } catch (_: Exception) {
            if (!pending.receipt.handle.isRecoverable()) connection.forgetPersonalUiaReceipt(pending.receipt)
            if (submitted && item != null) followUps.unclear(item)
            if (current()) state.conversation.submitStatus = PersonalUiaSubmitState.RefreshRequired
        } finally {
            if (submitted && !keepFiles) pending.files?.sent()
            if (submitted) pending.access.memoryPicks.settle(pending.text)
            discardUnstarted(connection, pending)
            if (submitted && pending.thread != null && !pending.receipt.handle.isRecoverable()) {
                // An ended receipt cannot be saved again and would refuse the next visit.
                connection.forgetPersonalUiaReceipt(pending.receipt, persistSelection = false)
            }
            if (!submitted) {
                connection.forgetPersonalUiaReceipt(pending.receipt)
                if (item != null) followUps.refused(item, R.string.assistant_follow_up_refused)
            }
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
    val latest by rememberUpdatedState(state)
    LaunchedEffect(lifecycle, connection, source, state.selection.receiptRead) {
        val pending = state.selection.receiptRead ?: return@LaunchedEffect
        fun current() = state.selection.receiptRead === pending &&
            connection.personalUiaReceipts.value[pending.receipt.selection] === pending.receipt &&
            connection.personalUiaSelections.value.selectedSlot === pending.receipt.selection &&
            lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(pending.source)
        try {
            if (!current()) return@LaunchedEffect
            val thread = pending.receipt.handle.thread()
            pending.check = coroutineContext[Job]
            // UniFFI frees the Rust future in finally. Let cancellation on
            // the main thread reach that cleanup without waiting for a frame.
            val status = withContext(Dispatchers.Main.immediate) {
                connection.readPersonalUiaReceipt(pending.source, pending.receipt)
            }
            if (current() && status != null) {
                state.selection.receiptNotice = personalUiaReceiptNotice(status, pending.receipt.handle.hasOwnerWorkReference())
                latest.conversation.submitStatus = null
                state.requests.check?.takeIf { it.receipt === pending.receipt }?.status = status
                if (status == MobilePersonalUiaReceiptStatus.COMPLETED) {
                    connection.completePersonalUiaReceipt(pending.source, pending.receipt)
                    // Sending took the page away. Show the reply that has arrived since.
                    val access = latest.selection.access
                    val shown = latest.conversation
                    if (shown.thread == thread && access?.presentation() != null && shown.history == null &&
                        shown.historyRead == null && shown.send == null && connection.personalUiaReceipts.value.isEmpty()
                    ) {
                        shown.historyRead = PersonalUiaHistoryRead(
                            access, older = false, interactive = true, slot = pending.receipt.selection, afterReply = true,
                        )
                    }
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

/** Settles and sends the next messages of this visit, one at a time and each behind its own receipt. */
@Composable
private fun PersonalUiaFollowUpEffect(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess?,
    onProtectHistory: () -> Unit,
) {
    val latest by rememberUpdatedState(state)
    val protect by rememberUpdatedState(onProtectHistory)
    val check = state.requests.check
    // One more read of an open outcome when the app comes back. It needs no visit.
    LaunchedEffect(lifecycle, source, check, check?.due) {
        if (source == null || check == null || !check.due || check.repeated) return@LaunchedEffect
        lifecycle.currentStateFlow.first { it == Lifecycle.State.RESUMED }
        // A new visit first makes its own automatic read.
        awaitState {
            latest.selectionIdle() && latest.conversation.historyRead == null &&
                (latest.selection.access == null || latest.conversation.opened)
        }
        if (latest.requests.check !== check || !check.receipt.handle.isRecoverable() ||
            !connection.personalUiaReceiptCurrent(source, check.receipt) || lifecycle.currentState != Lifecycle.State.RESUMED
        ) return@LaunchedEffect
        check.repeated = true
        latest.selection.receiptRead = PersonalUiaStatusRead(source, check.receipt)
    }
    // Not keyed on the messages: a change made here must not cancel its own save.
    LaunchedEffect(lifecycle, source, selected, state.conversation) {
        if (source == null || selected == null) return@LaunchedEffect
        val conversation = state.conversation
        val followUps = conversation.followUps
        val reference = connection.personalUiaSelections.value.selected?.reference
        val slot = connection.personalUiaSelections.value.selectedSlot
        followUps.load()
        launch {
            while (true) {
                val settled = snapshotFlow {
                    // An outcome of another entry or conversation waits until that one is shown.
                    state.requests.check?.takeIf {
                        it.status != null && it.receipt.selection === slot && it.thread == conversation.thread &&
                            (it.item == null || followUps.item(it.item) != null)
                    }
                }.filterNotNull().first()
                val status = settled.status
                settled.status = null
                if (status != MobilePersonalUiaReceiptStatus.UNKNOWN) {
                    if (state.requests.check === settled) state.requests.check = null
                    // The message arrived, but its reply is still open.
                    if (status == MobilePersonalUiaReceiptStatus.USER_COMMITTED) followUps.pauseAll()
                    settled.item?.let { followUps.confirmed(it) }
                }
            }
        }
        var refreshed: String? = null
        while (true) {
            val id = snapshotFlow {
                followUps.next()?.id?.takeIf {
                    state.conversationIdle() && conversation.edit == null && state.selection.access === selected &&
                        state.writable()
                }
            }.filterNotNull().first()
            val entry = connection.personalUiaSelections.value.selected
            if (entry == null || entry.reference !== reference) {
                followUps.pauseAll()
                continue
            }
            fun mayAct() = state.conversationIdle() && conversation.edit == null && state.selection.access === selected &&
                selected.thread == conversation.thread && state.writable() &&
                lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(source) &&
                connection.personalUiaReceipts.value.isEmpty()
            val view = conversation.history
            // These are not observable, and an older page is left alone.
            if (!mayAct() || (view != null && (conversation.older || !view.interactive))) {
                delay(500)
                continue
            }
            fun ready() = mayAct() && view != null && conversation.history === view &&
                view.selected(entry.slot) && view.permit?.let { !it.used && !it.invalidated } == true && selected.canSubmitNow()
            if (!ready()) {
                // Only the proof of the page is used up. One new page per message, never a loop.
                if (refreshed == id) {
                    followUps.refused(id, R.string.assistant_follow_up_refused)
                } else {
                    refreshed = id
                    requestPersonalUiaHistory(
                        connection, lifecycle, state, protect, older = false, interactive = true, afterReply = true,
                    )
                }
                continue
            }
            val text = followUps.item(id)?.text ?: continue
            if (!followUps.begin(id)) continue
            val permit = view?.permit
            if (permit == null || !ready()) {
                followUps.release(id)
                continue
            }
            val draft = joinPersonalUiaDrafts(permit.draft, conversation.followUpDraft)
            // A next message uses the same choice. Without support it stays in its list.
            if (draft == null || !state.requests.turnChoice(conversation.thread).sendable(permit) || !permit.consume()) {
                followUps.refused(id, R.string.assistant_follow_up_refused)
                continue
            }
            conversation.followUpDraft = draft
            permit.draft = ""
            submitPersonalUiaMessage(connection, source, lifecycle, state, selected, protect, text, id)
            if (conversation.send?.followUp != id) followUps.refused(id, R.string.assistant_follow_up_refused)
        }
    }
}

private fun checkPersonalUiaReceipt(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    outstanding: PersonalUiaReceiptEntry,
    onProtectHistory: () -> Unit,
) {
    // The server never knows the outcome in a named conversation.
    if (outstanding.handle.thread() != null) return
    if (source != null && state.conversationIdle() && connection.personalUiaReceiptCurrent(source, outstanding) &&
        outstanding.handle.isRecoverable() && lifecycle.currentState == Lifecycle.State.RESUMED
    ) {
        onProtectHistory()
        state.selection.receiptNotice = null
        state.selection.receiptRead = PersonalUiaStatusRead(source, outstanding)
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
    PersonalUiaRestoreControls(connection, source, lifecycle, state, canRestore && selections.entries.isEmpty())
    // The saved entries are needed only to settle a message whose outcome is open.
    if (outstanding != null) {
        Text(stringResource(R.string.personal_uia_receipt_selection_held))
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
    onOpenThread: (String?) -> Unit,
) {
    if (outstanding != null && state.conversation.send == null) {
        val thread = outstanding.handle.thread()
        if (state.selection.access != null && !state.threads.resolving && thread != state.conversation.thread) {
            Text(stringResource(R.string.uia_threads_receipt_elsewhere))
            OutlinedButton(enabled = state.conversationIdle(), onClick = { onOpenThread(thread) }) {
                Text(stringResource(R.string.uia_threads_receipt_open))
            }
        }
        if (thread != null) Text(stringResource(R.string.uia_threads_receipt_unknown))
        else OutlinedButton(
            enabled = !state.requests.deleting && source != null && state.selection.receiptRead == null &&
                state.conversation.historyRead == null && state.requests.read == null && outstanding.handle.isRecoverable(),
            onClick = { checkPersonalUiaReceipt(connection, source, lifecycle, state, outstanding, onProtectHistory) },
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
    name: String,
    outstanding: PersonalUiaReceiptEntry?,
    onProtectHistory: () -> Unit,
    documentPicker: PersonalDocumentPicker,
    chooseDocument: (Array<String>) -> Unit,
    unlocked: () -> Boolean,
    slots: PersonalUiaSlots?,
) {
    val selected = state.selection.access ?: return
    state.conversation.submitStatus?.let { status ->
        PersonalUiaSubmitNotice(
            state = status,
            sending = stringResource(R.string.personal_uia_submit_sending),
            confirmed = stringResource(R.string.personal_uia_submit_confirmed),
            refreshRequired = stringResource(R.string.personal_uia_submit_refresh_required),
            stopped = stringResource(R.string.assistant_follow_up_stopped),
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
    // The host refuses everything the panels below a message could start from a project.
    val project = isPersonalUiaProjectThread(state.conversation.thread)
    PersonalUiaHistory(
        view = view,
        name = name,
        loading = state.conversation.historyRead != null || state.threads.resolving,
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
        slots = slots.takeUnless { project },
    )
    key(state.threads.current?.id) {
        PersonalUiaLiveReply(
            access = selected,
            name = name,
            page = view,
            sending = state.conversation.send != null,
            idle = state::conversationIdle,
            // Only the newest page, and never while the owner is writing.
            mayRefresh = {
                current() && unlocked() && !state.conversation.older && state.conversation.edit == null &&
                    state.conversation.retainedDraft == null && view?.permit?.draft.isNullOrEmpty()
            },
            onRefresh = {
                val interactive = view?.interactive ?: !state.selection.writingRefused
                requestPersonalUiaHistory(
                    connection, lifecycle, state, onProtectHistory,
                    older = false, interactive = interactive, afterReply = interactive,
                )
            },
            onStopped = { state.conversation.followUps.pauseAll() },
        )
    }
    OutlinedButton(enabled = state.conversationIdle(), onClick = {
        if (state.conversation.history === view) {
            // Keep the mode of the shown page.
            requestPersonalUiaHistory(
                connection, lifecycle, state, onProtectHistory,
                older = false, interactive = view?.interactive ?: !state.selection.writingRefused,
            )
        }
    }) { Text(stringResource(R.string.personal_uia_history_recent)) }
    state.conversation.history?.permit?.takeIf { outstanding == null && state.conversation.thread == null }?.let { permit ->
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
    }
}

/** Fixed below the messages. It says why writing is not possible instead of vanishing. */
@Composable
private fun PersonalUiaWritingArea(
    connection: HarwConnection,
    source: PersonalUiaSource,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    selected: PersonalUiaAccess,
    outstanding: PersonalUiaReceiptEntry?,
    onProtectHistory: () -> Unit,
    filePickers: PersonalUiaFilePickers,
    unlocked: () -> Boolean,
) {
    val view = state.conversation.history?.takeIf { it.selected(connection.personalUiaSelections.value.selectedSlot) }
    val permit = view?.permit
    val project = isPersonalUiaProjectThread(state.conversation.thread)
    val writing = if (!state.writable()) PersonalUiaWriting.Hidden else personalUiaWriting(
        loaded = view != null,
        outcomeOpen = outstanding != null,
        permitted = permit != null,
        interactive = view?.interactive == true,
        older = state.conversation.older,
        replying = state.conversation.send != null || state.conversation.historyRead?.afterReply == true ||
            state.conversation.followUps.adding,
    )
    val conversation = state.conversation
    val followUps = conversation.followUps
    // The question from System setup only fills an empty field. It is taken once and never sent by itself.
    val setupQuestion = LocalAssistantSetupQuestion.current
    // A project refuses it, so there it waits for another conversation.
    if (permit != null && writing == PersonalUiaWriting.Ready && !project) LaunchedEffect(permit) {
        val text = setupQuestion?.take(local = false)
        if (text != null && permit.draft.isEmpty() && !permit.used && !permit.invalidated) permit.draft = text
    }
    // A named conversation takes no files yet. Files already chosen wait for the main one.
    val files = if (state.conversation.thread != null) null else rememberPersonalUiaFileBar(
        selected, selected.presentation()?.displayName.orEmpty(), source.profile.serverNodeId, filePickers,
        current = {
            state.selection.access === selected && unlocked() && lifecycle.currentState == Lifecycle.State.RESUMED
        },
        onProtect = onProtectHistory,
    )
    if (writing == PersonalUiaWriting.Hidden && followUps.items.isEmpty() && followUps.stoppedText == null) return
    // Keeps an unsent draft for the new page.
    fun reopen() = requestPersonalUiaHistory(
        connection, lifecycle, state, onProtectHistory, older = false, interactive = true,
    )
    Column(
        Modifier.fillMaxWidth().padding(horizontal = pageInset).chatBottomInset().padding(top = 6.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        PersonalUiaFollowUps(connection, source, lifecycle, state, writing, permit, outstanding, onProtectHistory, ::reopen)
        if (writing == PersonalUiaWriting.Hidden) return@Column
        if (followUps.storageWarning != null || followUps.recovery != null) ChatExtras {
            AssistantQueueWarning(followUps) {
                state.selection.access === selected && state.conversation === conversation && state.writable() && unlocked()
            }
        }
        if (writing == PersonalUiaWriting.Queue) {
            val send = conversation.send
            PersonalUiaFollowUpComposer(
                draft = conversation.followUpDraft,
                onDraft = { if (!followUps.adding) conversation.followUpDraft = it },
                label = stringResource(R.string.personal_uia_submit_message),
                addLabel = stringResource(R.string.assistant_follow_up_add),
                limitLabel = stringResource(R.string.personal_uia_submit_limit),
                canAdd = followUps.canAdd,
                onAdd = { text ->
                    state.scope.launch(start = CoroutineStart.UNDISPATCHED) {
                        if (followUps.add(text)) {
                            if (conversation.followUpDraft == text) conversation.followUpDraft = ""
                        } else if (conversation.send == null && conversation.historyRead == null) {
                            // History can reopen the regular editor while the local save is in flight.
                            conversation.history?.permit?.takeUnless { it.used || it.invalidated }?.let { field ->
                                joinPersonalUiaDrafts(field.draft, conversation.followUpDraft)?.let { joined ->
                                    field.draft = joined
                                    conversation.followUpDraft = ""
                                }
                            }
                        }
                    }
                },
                stop = send?.stop,
                stopSupported = send?.stopSupported == true,
                onStop = {
                    send?.let { running ->
                        running.stop.request(
                            state.scope, cancel = { running.attempt.stop() }, onAccepted = { followUps.pauseAll() },
                        )
                    }
                },
            )
            return@Column
        }
        val notice = when (writing) {
            PersonalUiaWriting.Hidden, PersonalUiaWriting.Ready, PersonalUiaWriting.Queue -> null
            PersonalUiaWriting.ReadOnly -> R.string.uia_chat_home_read_only
            PersonalUiaWriting.Reading -> R.string.uia_chat_home_reading
            PersonalUiaWriting.Older -> R.string.uia_chat_home_older
        }
        if (notice != null) {
            Text(
                stringResource(notice),
                style = MaterialTheme.typography.bodyMedium,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
            if (writing != PersonalUiaWriting.ReadOnly) {
                OutlinedButton(enabled = state.conversationIdle(), onClick = ::reopen) {
                    Text(stringResource(R.string.personal_uia_submit_open))
                }
            }
        } else if (permit != null) {
            PersonalUiaComposer(
                permit = permit,
                readingPart = { state.conversation.history?.opened != null || state.conversation.cycle?.busy == true },
                label = stringResource(R.string.personal_uia_submit_message),
                sendLabel = stringResource(R.string.personal_uia_submit_send),
                limitLabel = stringResource(R.string.personal_uia_submit_limit),
                pausedLabel = stringResource(R.string.uia_chat_home_paused),
                reopenLabel = stringResource(R.string.personal_uia_submit_open),
                canReopen = state.conversationIdle(),
                onReopen = ::reopen,
                canSubmitNow = {
                    state.conversationIdle() && state.selection.access === selected &&
                        connection.personalUiaSelections.value.selectedSlot?.let { it in connection.personalUiaReceipts.value } == false &&
                        lifecycle.currentState == Lifecycle.State.RESUMED && selected.canSubmitNow()
                },
                onSubmit = {
                    submitPersonalUiaMessage(
                        connection, source, lifecycle, state, selected, onProtectHistory, text = it, files = files?.outgoing(),
                    )
                },
                files = files,
                // A project never reads entries of the assistant's own memory by name.
                picks = selected.memoryPicks.takeUnless { project },
                choice = state.requests.turnChoice(conversation.thread),
                setupApproval = if (conversation.thread == null) {
                    LocalSharedSetupSteps.current?.visible(source, SystemClock.elapsedRealtime())?.questionApproval
                } else null,
            )
        }
    }
}

/** The next messages and a stopped text. They stay visible while an outcome is open. */
@Composable
private fun PersonalUiaFollowUps(
    connection: HarwConnection,
    source: PersonalUiaSource,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    writing: PersonalUiaWriting,
    permit: PersonalUiaComposerPermit?,
    outstanding: PersonalUiaReceiptEntry?,
    onProtectHistory: () -> Unit,
    onOpenWriting: () -> Unit,
) {
    val conversation = state.conversation
    val followUps = conversation.followUps
    val field = permit?.takeIf { writing == PersonalUiaWriting.Ready && !it.used && !it.invalidated }
    val access = state.selection.access
    val slot = connection.personalUiaSelections.value.selectedSlot
    // Only a field that is shown and empty takes a text back.
    val canUse = if (writing == PersonalUiaWriting.Queue) conversation.followUpDraft.isBlank() else field?.draft?.isBlank() == true
    fun use(text: String): Boolean {
        if (!canUse) return false
        if (field != null) {
            if (field.used || field.invalidated || field.draft.isNotBlank() || conversation.history?.permit !== field) return false
            field.draft = text
        } else {
            if (conversation.followUpDraft.isNotBlank() ||
                (conversation.send == null && conversation.historyRead?.afterReply != true && !followUps.adding)) return false
            conversation.followUpDraft = text
        }
        return true
    }
    PersonalUiaFollowUpTray(
        notice = followUps.stoppedText?.let { stopped -> {
            AssistantStoppedNotice(
                stopped, canUse,
                onUse = { if (use(it)) followUps.closeStopped() },
                onClose = followUps::closeStopped,
            )
        } },
        queue = {
            AssistantFollowUpList(
                items = followUps.items,
                reasons = followUps.reasons,
                edit = conversation.edit,
                onEdit = { conversation.edit = it },
                accepts = followUps.accepts,
                onSave = followUps::edit,
                onRemove = { id -> state.scope.launch(start = CoroutineStart.UNDISPATCHED) { followUps.remove(id) } },
                onResume = {
                    state.scope.launch(start = CoroutineStart.UNDISPATCHED) { followUps.resume() }
                    // Sending needs the newest page, opened for writing.
                    if (outstanding == null && (writing == PersonalUiaWriting.Hidden || writing == PersonalUiaWriting.Reading ||
                            writing == PersonalUiaWriting.Older)
                    ) onOpenWriting()
                },
                onUseAsNew = { item ->
                    if (canUse) state.scope.launch(start = CoroutineStart.UNDISPATCHED) {
                        followUps.moveToDraft(item) { text ->
                            lifecycle.currentState == Lifecycle.State.RESUMED && access != null && state.selection.access === access &&
                                connection.personalUiaSelections.value.selectedSlot === slot && access.thread == conversation.thread &&
                                state.threads.current?.id == conversation.thread && state.writable() && use(text)
                        }
                    }
                },
                canUseAsNew = canUse && followUps.canMove,
                onCheck = {
                    if (outstanding != null) {
                        checkPersonalUiaReceipt(connection, source, lifecycle, state, outstanding, onProtectHistory)
                    }
                },
                canCheck = outstanding?.handle?.let { it.isRecoverable() && it.thread() == null } == true && state.conversationIdle(),
                note = R.string.assistant_follow_up_ram_only.takeUnless { followUps.durable },
            )
        },
    )
}

/** The notice and queue scroll independently while leaving room for the editor. */
@Composable
internal fun PersonalUiaFollowUpTray(
    notice: (@Composable () -> Unit)?,
    queue: @Composable () -> Unit,
) {
    val editorReserve = 200.dp * LocalConfiguration.current.fontScale.coerceAtLeast(1f)
    BoxWithConstraints(Modifier.fillMaxWidth()) {
        val trayHeight = minOf(chatTrayHeight(maxHeight), (maxHeight - editorReserve).coerceAtLeast(0.dp))
        Column(Modifier.fillMaxWidth().heightIn(max = trayHeight)) {
            if (notice != null) {
                Box(Modifier.weight(1f, fill = false).verticalScroll(rememberScrollState())) { notice() }
            }
            Box(Modifier.weight(1f, fill = false)) { queue() }
        }
    }
}

private fun requestPersonalUiaHistory(
    connection: HarwConnection,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    onProtectHistory: () -> Unit,
    older: Boolean,
    interactive: Boolean,
    afterReply: Boolean = false,
) {
    val expected = state.selection.access ?: return
    val slot = connection.personalUiaSelections.value.selectedSlot ?: return
    val previous = state.conversation.history
    if (!state.conversationIdle() || (older && previous?.hasOlder != true) ||
        (previous != null && !previous.selected(slot)) || expected.presentation() == null ||
        expected.thread != state.conversation.thread ||
        lifecycle.currentState != Lifecycle.State.RESUMED
    ) return
    onProtectHistory()
    previous?.draftForReload(slot)?.let { state.conversation.retainedDraft = it }
    state.conversation.history = null
    state.selection.unavailableHistory = null
    state.conversation.historyRead = PersonalUiaHistoryRead(
        // A named conversation has no read-only page.
        expected, older, interactive || state.conversation.thread != null, slot, afterReply = afterReply,
    )
}

private fun submitPersonalUiaMessage(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    lifecycle: Lifecycle,
    state: PersonalUiaScreenState,
    expected: PersonalUiaAccess,
    onProtectHistory: () -> Unit,
    text: String,
    followUp: String? = null,
    files: PersonalUiaFileDraft? = null,
) {
    val route = source ?: return
    val selectedEntry = connection.personalUiaSelections.value.selected ?: return
    if (!state.conversationIdle() || !state.writable() || state.selection.access !== expected ||
        connection.personalUiaReceipts.value[selectedEntry.slot] != null || !connection.personalUiaSourceCurrent(route) ||
        lifecycle.currentState != Lifecycle.State.RESUMED
    ) return
    state.conversation.history = null
    val choice = state.requests.turnChoice(state.conversation.thread)
    choice.applied = null
    val attempt = try {
        expected.prepareSubmit(text, choice, files?.handles().orEmpty())
    } catch (_: Exception) {
        null
    }
    if (attempt == null) {
        // The files stay in their list, so the text has to return as well.
        if (files != null) {
            state.conversation.retainedDraft = PersonalUiaRetainedDraft(selectedEntry.slot, expected.memoryPicks.typed(text))
        }
        state.conversation.submitStatus = PersonalUiaSubmitState.RefreshRequired
        return
    }
    val receipt = PersonalUiaReceiptEntry(
        PersonalUiaReceiptScope(route.profile, route.profileVisit, route.deviceNodeId), selectedEntry.slot, attempt.receipt(),
    )
    val thread = receipt.handle.thread()
    // Never into another conversation than the shown one.
    if (thread != state.conversation.thread || !connection.retainPersonalUiaReceipt(route, receipt)) {
        attempt.discardBeforeDispatch()
        receipt.handle.purge()
        return
    }
    onProtectHistory()
    state.selection.receiptNotice = null
    state.conversation.submitStatus = PersonalUiaSubmitState.Sending
    state.conversation.cycle?.close()
    state.conversation.cycle = if (thread == null) PersonalUiaCycle(receipt, text, expected::discardCycle) else null
    state.conversation.send = PersonalUiaSend(expected, attempt, receipt, text, followUp, files)
    if (thread == null) expected.rememberState.sent(text)
}

@Composable
private fun PersonalUiaHistory(
    view: PersonalUiaHistoryView?,
    name: String,
    loading: Boolean,
    enabled: Boolean,
    onReopen: (PersonalUiaHistoryRow, PersonalUiaHistoryRow.Section) -> Unit,
    onPart: (PersonalUiaHistoryRow, PersonalUiaHistoryRow.Section) -> Unit,
    canSuggest: Boolean,
    onSuggest: (PersonalUiaHistoryRow) -> Unit,
    onRead: (older: Boolean, interactive: Boolean) -> Unit,
    slots: PersonalUiaSlots?,
) {
    if (loading) {
        Text(
            stringResource(R.string.personal_uia_history_loading),
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
    }
    val shown = view ?: return
    if (shown.expired) Text(stringResource(R.string.personal_uia_history_expired))
    if (shown.rows.isEmpty()) Text(stringResource(R.string.personal_uia_history_empty))
    if (shown.hasOlder) {
        OutlinedButton(enabled = enabled, onClick = { onRead(true, shown.interactive) }) {
            Text(stringResource(R.string.personal_uia_history_older))
        }
    }
    for (message in shown.rows) {
        val user = message.role == MobilePersonalUiaMessageRole.USER
        val label = if (user) stringResource(R.string.personal_uia_history_you) else name
        ChatTurn(user, label) {
            message.recordedAt?.let {
                Text(personalUiaTimestamp(it), style = MaterialTheme.typography.labelSmall)
            }
            message.tools?.let { used ->
                Text(personalUiaUsedTools(used), style = MaterialTheme.typography.labelSmall)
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
            PersonalUiaMessageText(message.role, message.text)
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
                    Text(stringResource(R.string.personal_uia_history_recent))
                }
            }
            if (!shown.expired) slots?.Message(message)
            if (shown.opened === message) {
                PersonalUiaPartDialog(
                    role = label,
                    row = message,
                    loading = shown.pending != null,
                    onMore = { onPart(message, section) },
                    onClose = shown::close,
                )
            }
        }
    }
}
