package dev.harw.mobile

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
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
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.io.InputStream
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaHistoryPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobilePersonalUiaPendingSend
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceipt
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceiptStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaSubmitResult
import uniffi.harw_mobile_ffi.MobilePersonalUiaVisit
import uniffi.harw_mobile_ffi.ServerProfile

private const val MaxPersonalUiaSelectionBytes = 4096

internal data class PersonalUiaSource(
    val profile: ServerProfile,
    val profileVisit: SessionProfileVisit,
    val generation: Long,
    val deviceNodeId: String,
)

internal fun personalUiaSource(state: WorkspaceState): PersonalUiaSource? {
    if (state.local || !state.canSetUp || state.forgetting || !state.online || state.activeRoute != ConnectionRoute.ONION) return null
    return PersonalUiaSource(
        state.profile ?: return null,
        state.profileVisit() ?: return null,
        state.generation ?: return null,
        state.deviceNodeId ?: return null,
    )
}

internal fun readPersonalUiaSelection(input: InputStream): ByteArray {
    val bytes = ByteArray(MaxPersonalUiaSelectionBytes + 1)
    var size = 0
    while (size < bytes.size) {
        val count = input.read(bytes, size, bytes.size - size)
        if (count < 0) break
        require(count > 0) { "Empty read from selection document" }
        size += count
    }
    require(size in 1..MaxPersonalUiaSelectionBytes) { "Invalid selection document size" }
    return bytes.copyOf(size)
}

internal class PersonalUiaAccess(
    private val visit: MobilePersonalUiaVisit,
    private val current: () -> Boolean,
    val recoveredReceipt: MobilePersonalUiaReceipt? = null,
) {
    fun presentation() = if (current()) visit.presentation() else null

    fun reference() = if (current()) visit.selection() else null

    fun importActivity(document: ByteArray) = if (current()) visit.importActivity(document) else null

    suspend fun activity(reference: MobilePersonalUiaActivityReference) =
        if (current()) visit.readActivity(reference).takeIf { current() } else null

    suspend fun history(older: Boolean, interactive: Boolean): PersonalUiaHistoryView? {
        var succeeded = false
        try {
            if (!current()) return null
            if (!interactive) {
                val page = visit.history(older)
                if (!current() || visit.presentation() == null) return null
                succeeded = true
                return PersonalUiaHistoryView(page, interactive, null)
            }
            val page = visit.conversation(older)
            if (!current() || visit.presentation() == null) return null
            val permit = if (!older && page.canSubmit && canSubmitNow()) PersonalUiaComposerPermit() else null
            succeeded = true
            return PersonalUiaHistoryView(page.history, interactive, permit)
        } finally {
            if (!succeeded) retire()
        }
    }

    fun canSubmitNow(): Boolean = current() && visit.canSubmit()

    fun prepareSubmit(text: String): MobilePersonalUiaPendingSend? =
        if (canSubmitNow()) visit.prepareSubmit(text) else null

    fun retire() = visit.retire()
}

internal class PersonalUiaHistoryView(
    val page: MobilePersonalUiaHistoryPage,
    val interactive: Boolean,
    val permit: PersonalUiaComposerPermit?,
)

private class PersonalUiaRead(val source: PersonalUiaSource, val load: suspend () -> PersonalUiaAccess?)
private data class PersonalUiaHistoryRead(val access: PersonalUiaAccess, val older: Boolean, val interactive: Boolean)
private class PersonalUiaSend(
    val access: PersonalUiaAccess,
    val attempt: MobilePersonalUiaPendingSend,
    val receipt: PersonalUiaReceiptEntry,
)

private class PersonalUiaStatusRead(val source: PersonalUiaSource, val receipt: PersonalUiaReceiptEntry)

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


@Composable
internal fun PersonalUiaScreen(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    viewingLocal: Boolean,
    privateChatAvailable: Boolean,
    onOpenPrivate: () -> Unit,
    onProtectHistory: () -> Unit,
    onBack: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val scope = rememberCoroutineScope()
    var deleting by remember { mutableStateOf(false) }
    val selections by connection.personalUiaSelections.collectAsState()
    val receipts by connection.personalUiaReceipts.collectAsState()
    val retainedReceipt = selections.selectedSlot?.let(receipts::get)
    val canRestore by produceState(false, connection, source, selections.entries.isEmpty()) {
        value = source != null && selections.entries.isEmpty() && connection.personalUiaRecoveryAvailable()
    }
    var receiptRead by remember(source) { mutableStateOf<PersonalUiaStatusRead?>(null) }
    var receiptNotice by remember(source) { mutableStateOf<Int?>(null) }
    var pickerSource by remember { mutableStateOf<PersonalUiaSource?>(null) }
    var read by remember { mutableStateOf<PersonalUiaRead?>(null) }
    var access by remember(source) { mutableStateOf<PersonalUiaAccess?>(null) }
    var unavailable by remember(source) { mutableStateOf(false) }
    var unavailableHistory by remember(source) { mutableStateOf<Int?>(null) }
    var historyRead by remember(access) { mutableStateOf<PersonalUiaHistoryRead?>(null) }
    var history by remember(access) { mutableStateOf<PersonalUiaHistoryView?>(null) }
    var send by remember(access) { mutableStateOf<PersonalUiaSend?>(null) }
    var submitStatus by remember(access) { mutableStateOf<PersonalUiaSubmitState?>(null) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val expected = pickerSource
        pickerSource = null
        if (uri != null && expected != null && expected == source && connection.personalUiaSourceCurrent(expected)) {
            receiptNotice = null
            read = PersonalUiaRead(expected) { connection.openPersonalUiaVisit(expected, uri) }
        }
    }
    fun discardUnstarted(pending: PersonalUiaSend) {
        if (pending.attempt.discardBeforeDispatch()) connection.forgetPersonalUiaReceipt(pending.receipt)
    }
    DisposableEffect(send) {
        val pending = send
        onDispose { pending?.let(::discardUnstarted) }
    }
    val selected = access
    DisposableEffect(lifecycle, source, selected) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE && access === selected) {
                selected?.retire()
                access = null
                historyRead = null
                history = null
                send?.let(::discardUnstarted)
                send = null
                receiptRead = null
                receiptNotice = null
                submitStatus = null
                unavailable = false
                unavailableHistory = null
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            selected?.retire()
        }
    }
    LaunchedEffect(lifecycle, connection, source, read) {
        val pending = read ?: return@LaunchedEffect
        if (pending.source != source || !connection.personalUiaSourceCurrent(pending.source)) {
            if (read === pending) read = null
            return@LaunchedEffect
        }
        var started = false
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (started || read !== pending) return@repeatOnLifecycle
            started = true
            access?.retire()
            access = null
            unavailable = false
            unavailableHistory = null
            try {
                val result = pending.load()
                if (read === pending && connection.personalUiaSourceCurrent(pending.source) &&
                    lifecycle.currentState == Lifecycle.State.RESUMED
                ) {
                    if (result != null && connection.rememberPersonalUiaVisit(pending.source, result)) {
                        access = result
                    } else {
                        result?.retire()
                        unavailable = true
                    }
                } else {
                    result?.retire()
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (read === pending && connection.personalUiaSourceCurrent(pending.source) &&
                    lifecycle.currentState == Lifecycle.State.RESUMED
                ) {
                    connection.clearPersonalUiaNames()
                    unavailable = true
                }
            } finally {
                if (read === pending) read = null
            }
        }
    }
    LaunchedEffect(lifecycle, source, selected, historyRead) {
        val pending = historyRead ?: return@LaunchedEffect
        if (selected !== pending.access || lifecycle.currentState != Lifecycle.State.RESUMED) {
            if (historyRead === pending) historyRead = null
            return@LaunchedEffect
        }
        fun ownsRead() = access === pending.access && historyRead === pending
        fun abandonRead() {
            if (!ownsRead()) return
            history = null
            send = null
            submitStatus = null
            access = null
            if (source != null && lifecycle.currentState == Lifecycle.State.RESUMED &&
                connection.personalUiaSourceCurrent(source)
            ) {
                unavailableHistory = personalUiaHistoryUnavailable(pending.interactive)
                connection.clearPersonalUiaNames()
            }
        }
        try {
            val result = pending.access.history(pending.older, pending.interactive)
            if (result == null) abandonRead()
            else if (ownsRead() && lifecycle.currentState == Lifecycle.State.RESUMED &&
                pending.access.presentation() != null
            ) {
                history = result
                unavailableHistory = null
                submitStatus = null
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
            if (historyRead === pending) historyRead = null
        }
    }
    LaunchedEffect(lifecycle, source, selected, send) {
        val pending = send ?: return@LaunchedEffect
        fun current() = access === pending.access && send === pending &&
            lifecycle.currentState == Lifecycle.State.RESUMED && pending.access.presentation() != null
        try {
            if (!current()) return@LaunchedEffect
            if (source != null) connection.persistPendingPersonalUiaReceipt(source, pending.receipt)
            if (!current()) return@LaunchedEffect
            val result = pending.attempt.submit()
            if (result == MobilePersonalUiaSubmitResult.CONFIRMED && source != null) {
                connection.completePersonalUiaReceipt(source, pending.receipt)
            } else if (!pending.receipt.handle.isRecoverable()) {
                connection.forgetPersonalUiaReceipt(pending.receipt)
            }
            if (current()) {
                submitStatus = if (result == MobilePersonalUiaSubmitResult.CONFIRMED) {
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
            if (current()) submitStatus = PersonalUiaSubmitState.RefreshRequired
        } finally {
            discardUnstarted(pending)
            if (send === pending) send = null
        }
    }
    LaunchedEffect(lifecycle, connection, source, receiptRead) {
        val pending = receiptRead ?: return@LaunchedEffect
        fun current() = receiptRead === pending && connection.personalUiaReceipts.value[pending.receipt.selection] === pending.receipt &&
            connection.personalUiaSelections.value.selectedSlot === pending.receipt.selection &&
            lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(pending.source)
        try {
            if (!current()) return@LaunchedEffect
            val status = connection.readPersonalUiaReceipt(pending.source, pending.receipt)
            if (current() && status != null) {
                receiptNotice = personalUiaReceiptNotice(status, pending.receipt.handle.hasOwnerWorkReference())
                submitStatus = null
                if (status == MobilePersonalUiaReceiptStatus.COMPLETED) {
                    connection.completePersonalUiaReceipt(pending.source, pending.receipt)
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            if (current()) {
                receiptNotice = R.string.personal_uia_receipt_failed
                if (!pending.receipt.handle.isRecoverable()) connection.forgetPersonalUiaReceipt(pending.receipt)
            }
        } finally {
            if (receiptRead === pending) receiptRead = null
        }
    }
    fun readHistory(older: Boolean, interactive: Boolean) {
        val expected = access ?: return
        if (deleting || read != null || pickerSource != null || historyRead != null || send != null || receiptRead != null ||
            expected.presentation() == null ||
            lifecycle.currentState != Lifecycle.State.RESUMED
        ) return
        onProtectHistory()
        history = null
        unavailableHistory = null
        historyRead = PersonalUiaHistoryRead(expected, older, interactive)
    }
    fun submitFrom(expected: PersonalUiaAccess, text: String) {
        val route = source ?: return
        val selectedEntry = connection.personalUiaSelections.value.selected ?: return
        if (deleting || access !== expected || read != null || pickerSource != null || send != null || historyRead != null || receiptRead != null ||
            connection.personalUiaReceipts.value[selectedEntry.slot] != null || !connection.personalUiaSourceCurrent(route) ||
            lifecycle.currentState != Lifecycle.State.RESUMED
        ) return
        history = null
        val attempt = try {
            expected.prepareSubmit(text)
        } catch (_: Exception) {
            null
        }
        if (attempt == null) {
            submitStatus = PersonalUiaSubmitState.RefreshRequired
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
        receiptNotice = null
        submitStatus = PersonalUiaSubmitState.Sending
        send = PersonalUiaSend(expected, attempt, receipt)
    }
    val current = selected?.presentation()
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(current?.displayName ?: stringResource(R.string.personal_uia_title), onBack) {}
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            val status = when {
                current != null -> when (current.availability) {
                    MobilePersonalUiaAvailability.AVAILABLE -> R.string.personal_uia_presentation_available
                    MobilePersonalUiaAvailability.CONNECTING -> R.string.personal_uia_presentation_connecting
                    MobilePersonalUiaAvailability.OFFLINE -> R.string.personal_uia_presentation_offline
                }
                read != null -> R.string.personal_uia_checking
                unavailable -> R.string.personal_uia_check_failed
                unavailableHistory != null -> unavailableHistory ?: R.string.personal_uia_history_unavailable
                source == null -> R.string.personal_uia_requires_onion
                else -> R.string.personal_uia_unavailable
            }
            Text(stringResource(status), style = MaterialTheme.typography.bodyMedium)
            OutlinedButton(
                enabled = !deleting && source != null && pickerSource == null && read == null && send == null && receiptRead == null,
                onClick = {
                    if (source != null && connection.personalUiaSourceCurrent(source)) {
                        access?.retire()
                        access = null
                        historyRead = null
                        history = null
                        submitStatus = null
                        unavailableHistory = null
                        pickerSource = source
                        picker.launch(arrayOf("application/json", "text/plain", "application/octet-stream"))
                    }
                },
            ) { Text(stringResource(R.string.personal_uia_import_selection)) }
            if (canRestore && source != null && selections.entries.isEmpty()) {
                OutlinedButton(
                    enabled = read == null && pickerSource == null && lifecycle.currentState == Lifecycle.State.RESUMED,
                    onClick = {
                        if (connection.personalUiaSourceCurrent(source)) {
                            read = PersonalUiaRead(source) { connection.restorePersonalUiaVisit(source) }
                        }
                    },
                ) { Text(stringResource(R.string.personal_uia_verify_again)) }
            }
            if (canRestore && unavailable && source != null && selections.entries.isEmpty()) {
                Text(stringResource(R.string.personal_uia_reauthorize_selection_note))
                OutlinedButton(
                    enabled = read == null && pickerSource == null && !deleting && lifecycle.currentState == Lifecycle.State.RESUMED,
                    onClick = {
                        if (connection.personalUiaSourceCurrent(source)) {
                            read = PersonalUiaRead(source) {
                                connection.restorePersonalUiaVisit(source, reauthorizeSelectionOnly = true)
                            }
                        }
                    },
                ) { Text(stringResource(R.string.personal_uia_reauthorize_selection_action)) }
            }
            selections.entries.forEachIndexed { index, entry ->
                val name = entry.nameFor(source)
                val idle = !deleting && read == null && pickerSource == null && send == null && receiptRead == null
                Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedButton(
                        modifier = Modifier.weight(1f),
                        enabled = source != null && idle && (entry.slot !== selections.selectedSlot || access == null),
                        onClick = {
                            if (source != null && connection.personalUiaSourceCurrent(source) &&
                                lifecycle.currentState == Lifecycle.State.RESUMED
                            ) {
                                receiptNotice = null
                                read = PersonalUiaRead(source) { connection.reopenPersonalUiaVisit(source, entry) }
                            }
                        },
                    ) {
                        val sharesName = name != null && selections.entries.count { it.nameFor(source) == name } > 1
                        Text(when {
                            name == null -> stringResource(R.string.personal_uia_verify_saved, index + 1)
                            sharesName -> stringResource(R.string.personal_uia_distinct_saved, name, index + 1)
                            else -> name
                        })
                    }
                    TextButton(enabled = idle, onClick = {
                        if (deleting) return@TextButton
                        deleting = true
                        scope.launch {
                            try {
                                val selected = entry.slot === selections.selectedSlot
                                if (connection.removePersonalUiaSelection(entry)) {
                                    if (selected) {
                                        access?.retire()
                                        access = null
                                        history = null
                                        historyRead = null
                                        receiptNotice = null
                                    }
                                } else unavailable = true
                            } finally {
                                deleting = false
                            }
                        }
                    }) { Text(stringResource(R.string.personal_uia_remove_selection)) }
                }
            }
            val outstanding = retainedReceipt.takeUnless { viewingLocal }
            if (outstanding != null && send == null) {
                OutlinedButton(
                    enabled = !deleting && source != null && receiptRead == null && historyRead == null && read == null &&
                        outstanding.handle.isRecoverable(),
                    onClick = {
                        if (source != null && connection.personalUiaSourceCurrent(source) &&
                            lifecycle.currentState == Lifecycle.State.RESUMED
                        ) {
                            onProtectHistory()
                            receiptNotice = null
                            receiptRead = PersonalUiaStatusRead(source, outstanding)
                        }
                    },
                ) { Text(stringResource(R.string.personal_uia_receipt_check)) }
                OutlinedButton(
                    enabled = receiptRead == null && !deleting,
                    onClick = {
                        if (!deleting) {
                            deleting = true
                            scope.launch {
                                try {
                                    if (connection.discardPersonalUiaReceipt(outstanding)) {
                                        receiptNotice = null
                                        submitStatus = null
                                    } else receiptNotice = R.string.personal_uia_receipt_failed
                                } finally {
                                    deleting = false
                                }
                            }
                        }
                    },
                ) { Text(stringResource(R.string.personal_uia_receipt_forget)) }
            }
            if (receiptRead != null) Text(stringResource(R.string.personal_uia_receipt_checking))
            receiptNotice?.let { Text(stringResource(it)) }
            if (current != null && selected != null) {
                submitStatus?.let { status ->
                    PersonalUiaSubmitNotice(
                        state = status,
                        sending = stringResource(R.string.personal_uia_submit_sending),
                        confirmed = stringResource(R.string.personal_uia_submit_confirmed),
                        refreshRequired = stringResource(R.string.personal_uia_submit_refresh_required),
                    )
                }
                PersonalUiaHistory(
                    view = history,
                    loading = historyRead != null,
                    sending = send != null,
                    onRead = ::readHistory,
                )
                history?.permit?.takeIf { outstanding == null }?.let { permit ->
                    PersonalUiaComposer(
                        permit = permit,
                        label = stringResource(R.string.personal_uia_submit_message),
                        sendLabel = stringResource(R.string.personal_uia_submit_send),
                        limitLabel = stringResource(R.string.personal_uia_submit_limit),
                        canSubmitNow = {
                            !deleting && access === selected && read == null && pickerSource == null && historyRead == null &&
                                send == null && receiptRead == null &&
                                connection.personalUiaSelections.value.selectedSlot?.let { it in connection.personalUiaReceipts.value } == false &&
                                lifecycle.currentState == Lifecycle.State.RESUMED && selected.canSubmitNow()
                        },
                        onSubmit = { submitFrom(selected, it) },
                    )
                }
            }
            PersonalUiaWorkExport(
                connection = connection,
                source = source,
                entry = selections.selected.takeUnless { viewingLocal },
                enabled = !deleting && !viewingLocal && read == null && historyRead == null && send == null && receiptRead == null,
            )
            PersonalUiaActivityPanel(
                connection = connection,
                source = source,
                entry = selections.selected.takeUnless { viewingLocal },
                enabled = !deleting && !viewingLocal && read == null,
                onProtectActivity = onProtectHistory,
            )
            OutlinedButton(onClick = onOpenPrivate, enabled = privateChatAvailable && send == null) {
                Text(stringResource(if (viewingLocal) R.string.personal_uia_private_local else R.string.personal_uia_private_cloud))
            }
        }
    }
}

@Composable
private fun PersonalUiaHistory(
    view: PersonalUiaHistoryView?,
    loading: Boolean,
    sending: Boolean,
    onRead: (older: Boolean, interactive: Boolean) -> Unit,
) {
    val enabled = !loading && !sending
    OutlinedButton(enabled = enabled, onClick = { onRead(false, false) }) {
        Text(stringResource(R.string.personal_uia_history_recent))
    }
    OutlinedButton(enabled = enabled, onClick = { onRead(false, true) }) {
        Text(stringResource(R.string.personal_uia_submit_open))
    }
    if (loading) Text(stringResource(R.string.personal_uia_history_loading))
    val shown = view ?: return
    val page = shown.page
    if (page.messages.isEmpty()) Text(stringResource(R.string.personal_uia_history_empty))
    if (page.hasOlder) {
        OutlinedButton(enabled = enabled, onClick = { onRead(true, shown.interactive) }) {
            Text(stringResource(R.string.personal_uia_history_older))
        }
    }
    for (message in page.messages) {
        Surface(Modifier.fillMaxWidth(), shape = MaterialTheme.shapes.medium, tonalElevation = 1.dp) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                val label = when (message.role) {
                    MobilePersonalUiaMessageRole.USER -> R.string.personal_uia_history_you
                    MobilePersonalUiaMessageRole.ASSISTANT -> R.string.personal_uia_history_assistant
                }
                Text(stringResource(label), style = MaterialTheme.typography.labelLarge)
                Text(message.text, style = MaterialTheme.typography.bodyMedium)
                if (message.truncated) {
                    Text(stringResource(R.string.personal_uia_history_excerpt), style = MaterialTheme.typography.labelSmall)
                }
            }
        }
    }
}
