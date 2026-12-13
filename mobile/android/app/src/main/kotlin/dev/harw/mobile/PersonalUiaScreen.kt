package dev.harw.mobile

import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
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
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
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
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaHistoryPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.MobilePersonalUiaPendingSend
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
    val verifySelection: suspend () -> PersonalUiaAccess?,
) {
    fun presentation() = if (current()) visit.presentation() else null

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
    val retainedReceipt by connection.personalUiaReceipt.collectAsState()
    var receiptRead by remember(source) { mutableStateOf<PersonalUiaStatusRead?>(null) }
    var receiptNotice by remember(source) { mutableStateOf<Int?>(null) }
    var pickerSource by remember { mutableStateOf<PersonalUiaSource?>(null) }
    var read by remember { mutableStateOf<PersonalUiaRead?>(null) }
    var access by remember(source) { mutableStateOf<PersonalUiaAccess?>(null) }
    var unavailable by remember(source) { mutableStateOf(false) }
    var reopen by remember(source) { mutableStateOf<(suspend () -> PersonalUiaAccess?)?>(null) }
    var unavailableHistory by remember(source) { mutableStateOf(false) }
    var historyRead by remember(access) { mutableStateOf<PersonalUiaHistoryRead?>(null) }
    var history by remember(access) { mutableStateOf<PersonalUiaHistoryView?>(null) }
    var send by remember(access) { mutableStateOf<PersonalUiaSend?>(null) }
    var submitStatus by remember(access) { mutableStateOf<PersonalUiaSubmitState?>(null) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val expected = pickerSource
        pickerSource = null
        if (uri != null && expected != null && expected == source && connection.personalUiaSourceCurrent(expected)) {
            retainedReceipt?.let(connection::forgetPersonalUiaReceipt)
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
                unavailableHistory = false
                reopen = null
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
            unavailableHistory = false
            try {
                val result = pending.load()
                if (read === pending && connection.personalUiaSourceCurrent(pending.source) &&
                    lifecycle.currentState == Lifecycle.State.RESUMED
                ) {
                    access = result
                    unavailable = result == null
                    if (result != null) reopen = null
                } else {
                    result?.retire()
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (read === pending && connection.personalUiaSourceCurrent(pending.source) &&
                    lifecycle.currentState == Lifecycle.State.RESUMED
                ) unavailable = true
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
                unavailableHistory = true
                reopen = pending.access.verifySelection
            }
        }
        try {
            val result = pending.access.history(pending.older, pending.interactive)
            if (result == null) abandonRead()
            else if (ownsRead() && lifecycle.currentState == Lifecycle.State.RESUMED &&
                pending.access.presentation() != null
            ) {
                history = result
                unavailableHistory = false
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
            val result = pending.attempt.submit()
            if (result == MobilePersonalUiaSubmitResult.CONFIRMED || !pending.receipt.handle.isRecoverable()) {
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
            if (current()) submitStatus = PersonalUiaSubmitState.RefreshRequired
        } finally {
            discardUnstarted(pending)
            if (send === pending) send = null
        }
    }
    LaunchedEffect(lifecycle, connection, source, receiptRead) {
        val pending = receiptRead ?: return@LaunchedEffect
        fun current() = receiptRead === pending && connection.personalUiaReceipt.value === pending.receipt &&
            lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(pending.source)
        try {
            if (!current()) return@LaunchedEffect
            val status = connection.readPersonalUiaReceipt(pending.source, pending.receipt)
            if (current() && status != null) {
                receiptNotice = when (status) {
                    MobilePersonalUiaReceiptStatus.UNKNOWN -> R.string.personal_uia_receipt_unknown
                    MobilePersonalUiaReceiptStatus.USER_COMMITTED -> R.string.personal_uia_receipt_committed
                    MobilePersonalUiaReceiptStatus.COMPLETED -> R.string.personal_uia_receipt_completed
                }
                submitStatus = null
                if (status == MobilePersonalUiaReceiptStatus.COMPLETED) connection.forgetPersonalUiaReceipt(pending.receipt)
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
        if (historyRead != null || send != null || receiptRead != null || expected.presentation() == null ||
            lifecycle.currentState != Lifecycle.State.RESUMED
        ) return
        onProtectHistory()
        history = null
        unavailableHistory = false
        historyRead = PersonalUiaHistoryRead(expected, older, interactive)
    }
    fun submitFrom(expected: PersonalUiaAccess, text: String) {
        val route = source ?: return
        if (access !== expected || send != null || historyRead != null || receiptRead != null ||
            connection.personalUiaReceipt.value != null || !connection.personalUiaSourceCurrent(route) ||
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
            PersonalUiaReceiptScope(route.profile, route.profileVisit, route.deviceNodeId), attempt.receipt(),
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
                unavailableHistory -> R.string.personal_uia_history_unavailable
                source == null -> R.string.personal_uia_requires_onion
                else -> R.string.personal_uia_unavailable
            }
            Text(stringResource(status), style = MaterialTheme.typography.bodyMedium)
            OutlinedButton(
                enabled = source != null && pickerSource == null && read == null && send == null && receiptRead == null,
                onClick = {
                    if (source != null && connection.personalUiaSourceCurrent(source)) {
                        access?.retire()
                        access = null
                        historyRead = null
                        history = null
                        submitStatus = null
                        unavailableHistory = false
                        reopen = null
                        pickerSource = source
                        picker.launch(arrayOf("application/json", "text/plain", "application/octet-stream"))
                    }
                },
            ) { Text(stringResource(R.string.personal_uia_import_selection)) }
            val verifyAgain = reopen
            if (verifyAgain != null && source != null) {
                OutlinedButton(
                    enabled = read == null && pickerSource == null,
                    onClick = {
                        if (read == null && connection.personalUiaSourceCurrent(source)) {
                            read = PersonalUiaRead(source, verifyAgain)
                        }
                    },
                ) { Text(stringResource(R.string.personal_uia_verify_again)) }
            }
            val outstanding = retainedReceipt.takeUnless { viewingLocal }
            if (outstanding != null && send == null) {
                OutlinedButton(
                    enabled = source != null && receiptRead == null && historyRead == null && read == null &&
                        outstanding.handle.isRecoverable(),
                    onClick = {
                        if (source != null && connection.personalUiaSourceCurrent(source) &&
                            lifecycle.currentState == Lifecycle.State.RESUMED
                        ) {
                            receiptNotice = null
                            receiptRead = PersonalUiaStatusRead(source, outstanding)
                        }
                    },
                ) { Text(stringResource(R.string.personal_uia_receipt_check)) }
                OutlinedButton(
                    enabled = receiptRead == null,
                    onClick = {
                        connection.forgetPersonalUiaReceipt(outstanding)
                        receiptNotice = null
                        submitStatus = null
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
                            access === selected && historyRead == null && send == null && receiptRead == null &&
                                connection.personalUiaReceipt.value == null && lifecycle.currentState == Lifecycle.State.RESUMED && selected.canSubmitNow()
                        },
                        onSubmit = { submitFrom(selected, it) },
                    )
                }
            }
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
