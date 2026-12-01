package dev.harw.mobile

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileCommandCatalog
import uniffi.harw_mobile_ffi.MobileCommandException
import uniffi.harw_mobile_ffi.MobileCommandProfile
import uniffi.harw_mobile_ffi.MobileCommandReceipt
import uniffi.harw_mobile_ffi.MobileCommandSource
import uniffi.harw_mobile_ffi.MobileCommandState
import uniffi.harw_mobile_ffi.MobileCommandStatus
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.ServerProfile

/** Owns the anchor's network and enrolled identity. Chat permissions are irrelevant here. */
internal data class OperatorCommandAnchor(
    val profile: ServerProfile, val device: String, val generation: Long, val reset: Long,
) {
    companion object {
        fun of(state: WorkspaceState): OperatorCommandAnchor? {
            if (state.local || !state.online || state.activeRoute != ConnectionRoute.ONION ||
                state.setupPending || state.forgetRequired || state.forgetting) return null
            return OperatorCommandAnchor(
                state.profile?.takeIf { it.onion != null } ?: return null,
                state.deviceNodeId ?: return null,
                state.generation ?: return null,
                state.sessionResetEpoch,
            )
        }
    }
}

/** A read-only view of reviewed pins, under the exact existing cloud core and enrolled bearer. */
internal class OperatorCommandAccess(
    val anchor: OperatorCommandAnchor,
    val states: StateFlow<WorkspaceState>,
    private val pins: CloudFilePins,
    private val privateDirectory: String,
    private val core: MobileCore,
    private val sameCore: () -> Boolean,
) {
    private val owner = anchor.device + "/" + anchor.profile.chatgptGatewayScope()
    val pinChanges = pins.changes

    fun current(): Boolean = sameCore() && OperatorCommandAnchor.of(states.value) == anchor

    fun current(pin: ServerProfile): Boolean = current() &&
        (pin === anchor.profile || pins.hasCurrentPin(owner, pin))

    suspend fun sources(): List<ServerProfile> = withContext(Dispatchers.IO) {
        listOf(anchor.profile) + pins.all(owner).values
            .filter { it.onion != null && it.serverNodeId != anchor.profile.serverNodeId }
    }

    fun open(pin: ServerProfile): MobileCommandSource? {
        if (!current(pin)) return null
        return core.operatorCommandSource(anchor.profile, pin, privateDirectory)
    }

    fun lease(pin: ServerProfile, source: MobileCommandSource): AutoCloseable? =
        if (pin === anchor.profile) AutoCloseable {} else pins.leasePin(owner, pin, source::retire)
}

/** One foreground visit. Every coroutine retains the selected pin and native source it began on. */
internal class OperatorCommandsVisit(
    parent: CoroutineScope,
    private val access: OperatorCommandAccess,
    private val foreground: () -> Boolean,
    private val exit: () -> Unit,
) {
    private val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
    private val approvals = OperatorCommandApprovals<MobileCommandCatalog>()
    private var selection by mutableStateOf<Selection?>(null)
    private var closed = false
    var sources by mutableStateOf<List<ServerProfile>>(emptyList())
        private set
    var sourceNotice by mutableStateOf<String?>(null)
        private set

    private class Selection(val pin: ServerProfile, parent: CoroutineScope) {
        val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
        var source: MobileCommandSource? = null
        var catalog: MobileCommandCatalog? = null
        var pinLease: AutoCloseable? = null
        var outputAllowed = true
    }

    class RunApproval internal constructor(
        val pin: ServerProfile,
        val profile: MobileCommandProfile,
        internal val approval: OperatorCommandApprovals.Approval<MobileCommandCatalog>,
    )

    class CancelApproval internal constructor(
        val pin: ServerProfile,
        val receipt: MobileCommandReceipt,
        internal val source: MobileCommandSource,
    )

    // No generated representation of this data contains command output.
    class Display(val stdout: String, val stderr: String, val stdoutTruncated: Boolean, val stderrTruncated: Boolean)

    val selected: ServerProfile? get() = selection?.pin
    val chatNode: String get() = access.anchor.profile.serverNodeId
    var profiles by mutableStateOf<List<MobileCommandProfile>>(emptyList())
        private set
    var receipts by mutableStateOf<List<MobileCommandReceipt>>(emptyList())
        private set
    var runApproval by mutableStateOf<RunApproval?>(null)
        private set
    var cancelApproval by mutableStateOf<CancelApproval?>(null)
        private set
    var runReceipt by mutableStateOf<MobileCommandReceipt?>(null)
        private set
    var runStatus by mutableStateOf<MobileCommandStatus?>(null)
        private set
    var receiptStatus by mutableStateOf<MobileCommandStatus?>(null)
        private set
    var display by mutableStateOf<Display?>(null)
        private set
    var catalogBusy by mutableStateOf(false)
        private set
    var runBusy by mutableStateOf(false)
        private set
    var receiptBusy by mutableStateOf(false)
        private set
    var catalogNotice by mutableStateOf<String?>(null)
        private set
    var runNotice by mutableStateOf<String?>(null)
        private set
    var receiptNotice by mutableStateOf<String?>(null)
        private set

    init {
        scope.launch {
            access.states.collect { if (!access.current() && !closed) exit() }
        }
        scope.launch {
            access.pinChanges.collect {
                val before = selection
                if (before != null && !access.current(before.pin)) {
                    clearSelection()
                    sourceNotice = "The selected source pin changed. Select a current pin."
                }
                refreshSources()
            }
        }
    }

    private suspend fun refreshSources() {
        try {
            val pinned = access.sources()
            if (visible()) sources = pinned
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (visible()) sourceNotice = "Could not read the pinned command sources."
        }
    }

    private fun visible() = !closed && foreground() && access.current()

    private fun current(expected: Selection): Boolean = visible() && selection === expected &&
        access.current(expected.pin) && expected.source?.isCurrent() == true

    fun select(pin: ServerProfile) {
        if (!visible() || !access.current(pin) || sources.none { it === pin }) return
        clearSelection()
        sourceNotice = null
        val next = Selection(pin, scope)
        selection = next
        try {
            next.source = access.open(pin)
            next.pinLease = next.source?.let { access.lease(pin, it) }
        } catch (error: Exception) {
            clearSelection()
            sourceNotice = commandError(error)
            return
        }
        val source = next.source
        if (source == null || next.pinLease == null || !current(next)) {
            clearSelection()
            sourceNotice = "The selected command source is unavailable."
            return
        }
        next.scope.launch {
            source.awaitRetired()
            if (selection === next && !closed) {
                clearSelection()
                sourceNotice = "The command route changed. Select a source to recover saved receipts."
            }
        }
        next.scope.launch { refreshReceipts(next, source) }
        loadCatalog()
    }

    fun loadCatalog() {
        val expected = selection ?: return
        val source = expected.source ?: return
        if (!current(expected) || catalogBusy || runBusy) return
        clearRunApproval()
        expected.catalog?.close()
        expected.catalog = null
        profiles = emptyList()
        catalogNotice = null
        catalogBusy = true
        expected.scope.launch {
            try {
                val catalog = source.catalog()
                if (!current(expected)) {
                    catalog.close()
                    return@launch
                }
                expected.catalog = catalog
                profiles = catalog.profiles()
                if (profiles.isEmpty()) catalogNotice = "No fixed execution profiles are granted. Saved receipts are still available."
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (current(expected)) {
                    withdrawOutputIfDenied(error)
                    catalogNotice = commandError(error)
                }
            } finally {
                if (current(expected)) catalogBusy = false
            }
        }
    }

    fun requestRun(profile: MobileCommandProfile) {
        val expected = selection ?: return
        val catalog = expected.catalog ?: return
        if (!current(expected) || runBusy || catalogBusy || profiles.none { it === profile }) return
        runApproval = RunApproval(expected.pin, profile, approvals.offer(expected, catalog, profile.id))
    }

    fun clearRunApproval() {
        approvals.clear()
        runApproval = null
    }

    fun run(approval: RunApproval) {
        val expected = selection ?: return
        val catalog = expected.catalog ?: return
        val source = expected.source ?: return
        if (!current(expected) || runApproval !== approval || runBusy) return
        val profileId = approvals.consume(approval.approval, expected, catalog) ?: return
        clearRunApproval()
        runBusy = true
        runNotice = null
        runReceipt = null
        runStatus = null
        display = null
        expected.outputAllowed = true
        profiles = emptyList()
        expected.catalog = null
        expected.scope.launch {
            try {
                val run = try { catalog.prepare(profileId) } finally { catalog.close() }
                run.use {
                    val submitted = try {
                        run.submit()
                    } finally {
                        if (current(expected)) runReceipt = run.receipt()
                    }
                    if (!current(expected)) return@launch
                    runStatus = submitted
                    if (submitted.state == MobileCommandState.REVOKED) {
                        withdrawOutput()
                        return@launch
                    }
                    while (current(expected) && expected.outputAllowed && run.isStreaming()) {
                        val update = run.nextUpdate()
                        update.output.use { output ->
                            if (!current(expected) || !expected.outputAllowed) return@launch
                            if (output == null) withdrawOutput()
                            else display = Display(output.stdout(), output.stderr(), output.stdoutTruncated(), output.stderrTruncated())
                            update.finished?.let { runStatus = it }
                        }
                    }
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (current(expected)) {
                    withdrawOutput()
                    runStatus = runStatus?.copy(state = MobileCommandState.OUTCOME_UNKNOWN)
                    runNotice = commandError(error)
                }
            } finally {
                if (current(expected)) {
                    runBusy = false
                    refreshReceipts(expected, source)
                }
            }
        }
    }

    fun receiptStatus(receipt: MobileCommandReceipt) = receiptOperation(receipt)

    fun requestCancel(receipt: MobileCommandReceipt) {
        val expected = selection ?: return
        val source = expected.source ?: return
        if (!current(expected) || receiptBusy || !hasReceipt(receipt)) return
        cancelApproval = CancelApproval(expected.pin, receipt, source)
    }

    fun clearCancelApproval() { cancelApproval = null }

    fun cancel(approval: CancelApproval) {
        if (cancelApproval !== approval) return
        clearCancelApproval()
        receiptOperation(approval.receipt, approval.source)
    }

    private fun hasReceipt(receipt: MobileCommandReceipt): Boolean =
        receipts.any { it.id == receipt.id } || runReceipt?.id == receipt.id

    private fun receiptOperation(receipt: MobileCommandReceipt, cancellationSource: MobileCommandSource? = null) {
        val expected = selection ?: return
        val source = expected.source ?: return
        if (!current(expected) || receiptBusy || !hasReceipt(receipt) ||
            (cancellationSource != null && cancellationSource !== source)) return
        receiptStatus = null
        receiptNotice = null
        receiptBusy = true
        expected.scope.launch {
            try {
                val status = if (cancellationSource == null) source.status(receipt.id) else source.cancel(receipt.id)
                if (current(expected) && status.receipt.id == receipt.id) {
                    receiptStatus = status
                    if (status.state == MobileCommandState.REVOKED && runReceipt?.id == receipt.id) withdrawOutput()
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (current(expected)) {
                    withdrawOutputIfDenied(error)
                    receiptNotice = commandError(error)
                }
            } finally {
                if (current(expected)) receiptBusy = false
            }
        }
    }

    private suspend fun refreshReceipts(expected: Selection, source: MobileCommandSource) {
        try {
            val saved = source.savedReceipts()
            if (current(expected)) receipts = saved
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (current(expected)) receiptNotice = commandError(error)
        }
    }

    private fun withdrawOutputIfDenied(error: Exception) {
        if (error is MobileCommandException.Denied || error is MobileCommandException.Revoked ||
            error is MobileCommandException.ForeignSource) withdrawOutput()
    }

    private fun withdrawOutput() {
        display = null
        selection?.outputAllowed = false
        selection?.catalog?.close()
        selection?.catalog = null
        profiles = emptyList()
        clearRunApproval()
    }

    fun share(createDraft: (String) -> Unit) {
        val expected = selection ?: return
        val receipt = runReceipt ?: return
        val output = display ?: return
        val confirmed = when (runStatus?.state) {
            MobileCommandState.EXITED, MobileCommandState.CANCELLED, MobileCommandState.TIMED_OUT,
            MobileCommandState.REFUSED -> true
            else -> false
        }
        if (runBusy || !confirmed || !current(expected) || (output.stdout.isEmpty() && output.stderr.isEmpty())) return
        createDraft(operatorCommandReviewDraft(
            expected.pin.serverNodeId, receipt.profile, output.stdout, output.stderr,
            output.stdoutTruncated, output.stderrTruncated,
        ))
    }

    private fun clearSelection() {
        val retired = selection
        selection = null
        retired?.source?.retire()
        retired?.pinLease?.close()
        retired?.scope?.cancel()
        retired?.catalog?.close()
        retired?.source?.close()
        clearRunApproval()
        clearCancelApproval()
        profiles = emptyList()
        receipts = emptyList()
        display = null
        runReceipt = null
        runStatus = null
        receiptStatus = null
        catalogNotice = null
        runNotice = null
        receiptNotice = null
        catalogBusy = false
        runBusy = false
        receiptBusy = false
    }

    fun close() {
        if (closed) return
        closed = true
        clearSelection()
        scope.cancel()
        sources = emptyList()
    }
}

private fun commandError(error: Exception): String = when (error) {
    is MobileCommandException.OnionRequired -> "Select a pinned source while the phone's Onion connection is active."
    is MobileCommandException.ForeignSource -> "The pinned command source or enrolled identity changed."
    is MobileCommandException.SourceChanged -> "The selected source changed."
    is MobileCommandException.Denied -> "This source did not grant the command operation."
    is MobileCommandException.Revoked -> "The source withdrew command access."
    is MobileCommandException.StreamDenied -> "The source withdrew stream access. Use the saved receipt to check the outcome."
    is MobileCommandException.Busy -> "The command service is busy."
    is MobileCommandException.Invalid -> "The selected command profile or operation is no longer available."
    is MobileCommandException.ProfileChanged -> "The reviewed profile changed. Refresh profiles and review the current command."
    is MobileCommandException.Storage -> "The command receipt could not be saved or read."
    is MobileCommandException.Unresolved -> "The original outcome is still unresolved. Keep its saved receipt."
    is MobileCommandException.OutcomeUnknown -> "Outcome unknown. Use the saved receipt at the original pinned source."
    is MobileCommandException.Protocol -> "The command service returned an invalid response."
    else -> "The command service is unavailable."
}

@Composable
internal fun OperatorCommandsScreen(visit: OperatorCommandsVisit, onBack: () -> Unit, createDraft: (String) -> Unit) {
    BackHandler(onBack = onBack)
    Column {
        HarwHeader(title = stringResource(R.string.operator_commands_title), onBack = onBack) {}
        Column(
            Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text("Pinned Onion source", style = MaterialTheme.typography.titleMedium)
            for (pin in visit.sources) {
                val label = "${visibleOperatorCommandArgument(serverProfileLabel(pin.label))} · ${pin.serverNodeId}"
                if (pin === visit.selected) Text(label, style = MaterialTheme.typography.titleSmall)
                else OutlinedButton(onClick = { visit.select(pin) }) { Text(label) }
            }
            visit.sourceNotice?.let { Text(it) }
            if (visit.selected == null) return@Column

            HorizontalDivider()
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text("Fixed profiles", style = MaterialTheme.typography.titleMedium)
                TextButton(onClick = visit::loadCatalog, enabled = !visit.catalogBusy && !visit.runBusy) { Text("Refresh") }
            }
            if (visit.catalogBusy) Text("Loading profiles…")
            visit.catalogNotice?.let { Text(it) }
            for (profile in visit.profiles) {
                Text(profile.id, style = MaterialTheme.typography.titleSmall)
                ProfileDetails(profile)
                Button(onClick = { visit.requestRun(profile) }, enabled = !visit.runBusy) { Text("Review run") }
            }

            val active = visit.runReceipt
            if (active != null || visit.runNotice != null || visit.runBusy) {
                HorizontalDivider()
                Text("Run", style = MaterialTheme.typography.titleMedium)
                if (active != null) {
                    Text("${active.profile} · ${active.id.take(16)}")
                    visit.runStatus?.let { CommandStatus(it) }
                    if (visit.runStatus != null) ReceiptButtons(active, visit)
                }
                if (visit.runBusy && visit.runStatus == null) Text("Checking the reviewed profile and requesting execution…")
                visit.runNotice?.let { Text(it) }
            }
            visit.display?.let { output ->
                CommandOutput("stdout", output.stdout, output.stdoutTruncated)
                CommandOutput("stderr", output.stderr, output.stderrTruncated)
                if (output.stdout.isNotEmpty() || output.stderr.isNotEmpty()) {
                    OutlinedButton(onClick = { visit.share(createDraft) }, enabled = !visit.runBusy) {
                        Text("Review in new chat · ${visit.chatNode}")
                    }
                }
            }

            HorizontalDivider()
            Text("Saved receipts", style = MaterialTheme.typography.titleMedium)
            visit.receiptNotice?.let { Text(it) }
            visit.receiptStatus?.let { CommandStatus(it) }
            if (visit.receipts.isEmpty()) Text("No saved receipts for this source.")
            for (receipt in visit.receipts) {
                Text("${receipt.profile} · ${receipt.cwd} · ${receipt.id.take(16)}")
                ReceiptButtons(receipt, visit)
            }
        }
    }
    visit.runApproval?.let { approval ->
        AlertDialog(
            onDismissRequest = visit::clearRunApproval,
            title = { Text("Run ${approval.profile.id}?") },
            text = { Column(Modifier.heightIn(max = 360.dp).verticalScroll(rememberScrollState())) {
                Text("Source: ${approval.pin.serverNodeId}")
                ProfileDetails(approval.profile)
            } },
            dismissButton = { TextButton(onClick = visit::clearRunApproval) { Text("Back") } },
            confirmButton = { Button(onClick = { visit.run(approval) }) { Text("Run on this source") } },
        )
    }
    visit.cancelApproval?.let { approval ->
        AlertDialog(
            onDismissRequest = visit::clearCancelApproval,
            title = { Text("Request cancellation?") },
            text = { Text("${approval.receipt.profile} · ${approval.receipt.id.take(16)}\n${approval.pin.serverNodeId}") },
            dismissButton = { TextButton(onClick = visit::clearCancelApproval) { Text("Back") } },
            confirmButton = { Button(onClick = { visit.cancel(approval) }) { Text("Cancel this run") } },
        )
    }
}

@Composable
private fun ProfileDetails(profile: MobileCommandProfile) {
    Text("Account: ${profile.account}\nWorkspace: ${profile.cwd}")
    Text("Exact arguments", style = MaterialTheme.typography.labelLarge)
    profile.argv.forEach { arg -> Text("\"${visibleOperatorCommandArgument(arg)}\"", fontFamily = FontFamily.Monospace) }
}

@Composable
private fun ReceiptButtons(receipt: MobileCommandReceipt, visit: OperatorCommandsVisit) {
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedButton(onClick = { visit.receiptStatus(receipt) }, enabled = !visit.receiptBusy) { Text("Status") }
        OutlinedButton(onClick = { visit.requestCancel(receipt) }, enabled = !visit.receiptBusy) { Text("Cancel run") }
    }
}

@Composable
private fun CommandStatus(status: MobileCommandStatus) {
    val state = status.state.name.lowercase().replace('_', ' ').replaceFirstChar { it.uppercase() }
    val exit = status.exitCode?.let { " · exit $it" }.orEmpty()
    val signal = status.signal?.let { " · signal $it" }.orEmpty()
    Text("${status.receipt.profile} · ${status.receipt.id.take(16)} · $state$exit$signal")
    if (status.stdoutTruncated || status.stderrTruncated) {
        val channels = listOfNotNull("stdout".takeIf { status.stdoutTruncated }, "stderr".takeIf { status.stderrTruncated })
        Text("Truncated at source · ${channels.joinToString()}")
    }
}

@Composable
private fun CommandOutput(channel: String, text: String, truncated: Boolean) {
    if (text.isEmpty() && !truncated) return
    Text(if (truncated) "$channel (truncated)" else channel, style = MaterialTheme.typography.titleSmall)
    Text(
        text, fontFamily = FontFamily.Monospace,
        modifier = Modifier.fillMaxWidth().heightIn(max = 280.dp).verticalScroll(rememberScrollState()),
    )
}
