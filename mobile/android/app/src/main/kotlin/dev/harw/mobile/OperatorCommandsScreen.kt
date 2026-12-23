package dev.harw.mobile

import android.content.SharedPreferences
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import java.nio.charset.CharacterCodingException
import java.security.MessageDigest
import org.json.JSONArray
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileCommandCatalog
import uniffi.harw_mobile_ffi.MobileCommandException
import uniffi.harw_mobile_ffi.MobileCommandExpressionProfile
import uniffi.harw_mobile_ffi.MobileCommandProfile
import uniffi.harw_mobile_ffi.MobileCommandReceipt
import uniffi.harw_mobile_ffi.MobileCommandSource
import uniffi.harw_mobile_ffi.MobileCommandState
import uniffi.harw_mobile_ffi.MobileCommandStatus
import uniffi.harw_mobile_ffi.ServerProfile

/** One foreground visit. Every coroutine retains the selected pin and native source it began on. */
internal class OperatorCommandsVisit(
    parent: CoroutineScope,
    private val access: PinnedOnionAccess,
    private val foreground: () -> Boolean,
    private val saved: SharedPreferences,
    private val exit: () -> Unit,
) {
    private val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
    private val approvals = OperatorCommandApprovals<MobileCommandCatalog>()
    private var selection by mutableStateOf<Selection?>(null)
    private var closed = false
    private var presenting = false
    private var savedKeys by mutableStateOf(saved.getStringSet("profiles", null).orEmpty().toSet())
    var sources by mutableStateOf<List<ServerProfile>>(emptyList())
        private set
    var sourceNotice by mutableStateOf<Int?>(null)
        private set

    private class Selection(val pin: ServerProfile, parent: CoroutineScope) {
        val scope = CoroutineScope(parent.coroutineContext + SupervisorJob(parent.coroutineContext[Job]))
        var source: MobileCommandSource? = null
        var catalog: MobileCommandCatalog? = null
        var pinLease: AutoCloseable? = null
        var outputAllowed = true
    }

    /** What the dialog shows. An expression keeps the exact text and folder that will be sent. */
    sealed interface RunRequest {
        class Fixed(val profile: MobileCommandProfile) : RunRequest
        class Expression(val profile: MobileCommandExpressionProfile, val cwd: String, val text: String) : RunRequest
    }

    class RunApproval internal constructor(
        val pin: ServerProfile,
        val request: RunRequest,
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
    var expressionProfiles by mutableStateOf<List<MobileCommandExpressionProfile>>(emptyList())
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
    var catalogNotice by mutableStateOf<Int?>(null)
        private set
    var runNotice by mutableStateOf<Int?>(null)
        private set
    var receiptNotice by mutableStateOf<Int?>(null)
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
                    sourceNotice = R.string.fleet_screen_source_pin_changed
                }
                refreshSources()
            }
        }
    }

    private suspend fun refreshSources() {
        try {
            val pinned = access.sources()
            if (authorized()) {
                sources = pinned
                if (selection == null) pinned.firstOrNull()?.let(::select)
            }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (authorized()) sourceNotice = R.string.fleet_screen_sources_unreadable
        }
    }

    private fun authorized() = !closed && foreground() && access.current()

    private fun selectedCurrent(expected: Selection): Boolean = authorized() && selection === expected &&
        access.current(expected.pin) && expected.source?.isCurrent() == true

    private fun current(expected: Selection) = presenting && selectedCurrent(expected)

    fun matches(anchor: PinnedOnionAnchor) = authorized() && access.anchor == anchor

    fun present(): Boolean {
        if (!authorized()) return false
        savedKeys = saved.getStringSet("profiles", null).orEmpty().toSet()
        presenting = true
        return true
    }

    fun hide() {
        presenting = false
        clearRunApproval()
        clearCancelApproval()
        display = null
        val pin = selected
        if (runBusy || receiptBusy) {
            clearSelection()
            pin?.let(::select)
        } else {
            runReceipt = null
            runStatus = null
            receiptStatus = null
            runNotice = null
            if (selection?.catalog == null) loadCatalog()
        }
    }

    private fun templateKey(profile: MobileCommandProfile): String? {
        val pin = selected ?: return null
        val data = JSONArray(listOf(access.anchor.device, pin.chatgptGatewayScope(), profile.id,
            profile.account, profile.cwd, JSONArray(profile.argv))).toString()
        return MessageDigest.getInstance("SHA-256").digest(data.toByteArray()).joinToString("") { "%02x".format(it) }
    }

    fun isSaved(profile: MobileCommandProfile) = templateKey(profile)?.let(savedKeys::contains) == true

    fun toggleSaved(profile: MobileCommandProfile) {
        val expected = selection ?: return
        if (!current(expected) || profiles.none { it === profile }) return
        val key = templateKey(profile) ?: return
        val currentKeys = saved.getStringSet("profiles", null).orEmpty()
        savedKeys = if (key in currentKeys) currentKeys - key else currentKeys + key
        saved.edit().putStringSet("profiles", savedKeys).apply()
    }

    fun select(pin: ServerProfile) {
        if (!authorized() || !access.current(pin) || sources.none { it === pin }) return
        clearSelection()
        sourceNotice = null
        val next = Selection(pin, scope)
        selection = next
        next.scope.launch {
            val source = try {
                access.openCommands(pin)
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (selection === next && !closed) {
                    clearSelection()
                    sourceNotice = commandError(error)
                }
                return@launch
            }
            if (selection !== next || closed) {
                source?.retire()
                source?.close()
                return@launch
            }
            next.source = source
            try {
                next.pinLease = source?.let { access.lease(pin, it::retire) }
            } catch (error: Exception) {
                clearSelection()
                sourceNotice = commandError(error)
                return@launch
            }
            if (source == null || next.pinLease == null || !selectedCurrent(next)) {
                clearSelection()
                sourceNotice = R.string.fleet_screen_source_unavailable
                return@launch
            }
            next.scope.launch {
                source.awaitRetired()
                if (selection === next && !closed) {
                    clearSelection()
                    sourceNotice = R.string.fleet_screen_route_changed
                }
            }
            next.scope.launch { refreshReceipts(next, source) }
            loadCatalog()
        }
    }

    fun loadCatalog() {
        val expected = selection ?: return
        val source = expected.source ?: return
        if (!selectedCurrent(expected) || catalogBusy || runBusy) return
        clearRunApproval()
        expected.catalog?.close()
        expected.catalog = null
        profiles = emptyList()
        expressionProfiles = emptyList()
        catalogNotice = null
        catalogBusy = true
        expected.scope.launch {
            try {
                val catalog = source.catalog()
                if (!selectedCurrent(expected)) {
                    catalog.close()
                    return@launch
                }
                expected.catalog = catalog
                profiles = catalog.profiles()
                expressionProfiles = catalog.expressionProfiles()
                if (profiles.isEmpty() && expressionProfiles.isEmpty()) catalogNotice = R.string.fleet_screen_no_profiles
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                if (selectedCurrent(expected)) {
                    withdrawOutputIfDenied(error)
                    catalogNotice = commandError(error)
                }
            } finally {
                if (selectedCurrent(expected)) catalogBusy = false
            }
        }
    }

    fun requestRun(profile: MobileCommandProfile) {
        val expected = selection ?: return
        val catalog = expected.catalog ?: return
        if (!current(expected) || runBusy || catalogBusy || profiles.none { it === profile }) return
        runApproval = RunApproval(expected.pin, RunRequest.Fixed(profile), approvals.offer(expected, catalog, profile.id))
    }

    fun requestExpression(profile: MobileCommandExpressionProfile, cwd: String, text: String) {
        val expected = selection ?: return
        val catalog = expected.catalog ?: return
        if (!current(expected) || runBusy || catalogBusy || expressionProfiles.none { it === profile } ||
            cwd !in profile.cwds || !acceptsExpression(text)) return
        runApproval = RunApproval(expected.pin, RunRequest.Expression(profile, cwd, text),
            approvals.offer(expected, catalog, profile.id))
    }

    /** Text without an exact UTF-8 form is refused instead of being changed. */
    fun acceptsExpression(text: String): Boolean = try {
        selection?.catalog?.acceptsExpression(text) == true
    } catch (_: CharacterCodingException) {
        false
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
        expressionProfiles = emptyList()
        expected.catalog = null
        expected.scope.launch {
            try {
                val run = try {
                    when (val request = approval.request) {
                        is RunRequest.Fixed -> catalog.prepare(profileId)
                        is RunRequest.Expression -> catalog.prepareExpression(profileId, request.cwd, request.text)
                    }
                } finally {
                    catalog.close()
                }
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
                    if (current(expected) && expected.outputAllowed) loadCatalog()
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
            if (selectedCurrent(expected)) receipts = saved
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (selectedCurrent(expected)) receiptNotice = commandError(error)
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
        expressionProfiles = emptyList()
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
        expressionProfiles = emptyList()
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

private fun commandError(error: Exception): Int = when (error) {
    is MobileCommandException.OnionRequired -> R.string.fleet_screen_error_onion_required
    is MobileCommandException.ForeignSource -> R.string.fleet_screen_error_foreign_source
    is MobileCommandException.SourceChanged -> R.string.shell_selection_changed
    is MobileCommandException.Denied -> R.string.fleet_screen_error_denied
    is MobileCommandException.Revoked -> R.string.fleet_screen_error_revoked
    is MobileCommandException.StreamDenied -> R.string.fleet_screen_error_stream_denied
    is MobileCommandException.Busy -> R.string.fleet_screen_error_busy
    is MobileCommandException.Invalid -> R.string.fleet_screen_error_invalid
    is MobileCommandException.ProfileChanged -> R.string.fleet_screen_error_profile_changed
    is MobileCommandException.Storage -> R.string.fleet_screen_error_storage
    is MobileCommandException.Unresolved -> R.string.fleet_screen_error_unresolved
    is MobileCommandException.OutcomeUnknown -> R.string.fleet_screen_error_outcome_unknown
    is MobileCommandException.Protocol -> R.string.fleet_screen_error_protocol
    else -> R.string.fleet_screen_error_unavailable
}

private val CommandWord = Regex("[A-Za-z0-9_@%+=:,./-]+")

private fun MobileCommandProfile.commandLine(short: Boolean = false): String =
    argv.mapIndexed { index, argument ->
        val word = if (index == 0 && short) argument.substringAfterLast('/') else argument
        if (CommandWord.matches(word)) word else "'" + word.replace("'", "'\\''") + "'"
    }.joinToString(" ")

@Composable
internal fun OperatorCommandsScreen(visit: OperatorCommandsVisit, onBack: () -> Unit, createDraft: (String) -> Unit) {
    BackHandler(onBack = onBack)
    Column {
        HarwHeader(title = stringResource(R.string.operator_commands_title), onBack = onBack) {}
        Column(
            Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.shell_source), style = MaterialTheme.typography.titleMedium)
            for (pin in visit.sources) {
                val label = "${visibleOperatorCommandArgument(serverProfileLabel(pin.label))} · ${pin.serverNodeId}"
                if (pin === visit.selected) Text(label, style = MaterialTheme.typography.titleSmall)
                else OutlinedButton(onClick = { visit.select(pin) }) { Text(label) }
            }
            visit.sourceNotice?.let { Text(stringResource(it)) }
            if (visit.selected == null) return@Column

            HorizontalDivider()
            var command by remember(visit.selected) { mutableStateOf("") }
            val entered = command.trim()
            val selectedProfile = visit.profiles.firstOrNull { entered == it.id }
                ?: visit.profiles.singleOrNull { entered == it.commandLine() || entered == it.commandLine(short = true) }
            OutlinedTextField(
                value = command,
                onValueChange = { command = it },
                label = { Text(stringResource(R.string.operator_command_input)) },
                singleLine = true,
                keyboardOptions = KeyboardOptions(imeAction = ImeAction.Go),
                keyboardActions = KeyboardActions(onGo = { selectedProfile?.let(visit::requestRun) }),
                modifier = Modifier.fillMaxWidth(),
            )
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Button(onClick = { selectedProfile?.let(visit::requestRun) },
                    enabled = selectedProfile != null && !visit.runBusy && !visit.catalogBusy) {
                    Text(stringResource(R.string.operator_command_review))
                }
                if (selectedProfile != null) {
                    TextButton(onClick = { visit.toggleSaved(selectedProfile) }) {
                        Text(stringResource(if (visit.isSaved(selectedProfile)) R.string.operator_command_unsave
                            else R.string.operator_command_save))
                    }
                }
            }
            if (entered.isNotEmpty() && selectedProfile == null && !visit.catalogBusy && !visit.runBusy) {
                Text(stringResource(R.string.operator_command_match))
            }
            val savedProfiles = visit.profiles.filter(visit::isSaved)
            if (savedProfiles.isNotEmpty()) {
                Text(stringResource(R.string.operator_command_saved), style = MaterialTheme.typography.titleMedium)
                for (profile in savedProfiles) {
                    OutlinedButton(onClick = { command = profile.id }) { Text(visibleOperatorCommandArgument(profile.commandLine())) }
                }
            }
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(stringResource(R.string.fleet_screen_fixed_profiles), style = MaterialTheme.typography.titleMedium)
                TextButton(onClick = visit::loadCatalog, enabled = !visit.catalogBusy && !visit.runBusy) { Text(stringResource(R.string.overview_refresh)) }
            }
            if (visit.catalogBusy) Text(stringResource(R.string.fleet_screen_loading_profiles))
            visit.catalogNotice?.let { Text(stringResource(it)) }
            for (profile in visit.profiles) {
                OutlinedButton(onClick = { command = profile.id }) { Text(visibleOperatorCommandArgument(profile.commandLine())) }
            }
            // The text stays in this visit only. It is never saved, also not as a template.
            var expression by remember(visit.selected) { mutableStateOf("") }
            if (visit.expressionProfiles.isNotEmpty()) {
                ExpressionInput(visit, expression) { expression = it }
            }

            val active = visit.runReceipt
            if (active != null || visit.runNotice != null || visit.runBusy) {
                HorizontalDivider()
                Text(stringResource(R.string.fleet_screen_run), style = MaterialTheme.typography.titleMedium)
                if (active != null) {
                    Text("${active.profile} · ${active.id.take(16)}")
                    visit.runStatus?.let { CommandStatus(it) }
                    if (visit.runStatus != null) ReceiptButtons(active, visit)
                }
                if (visit.runBusy && visit.runStatus == null) Text(stringResource(R.string.fleet_screen_checking_run))
                visit.runNotice?.let { Text(stringResource(it)) }
            }
            visit.display?.let { output ->
                CommandOutput("stdout", output.stdout, output.stdoutTruncated)
                CommandOutput("stderr", output.stderr, output.stderrTruncated)
                if (output.stdout.isNotEmpty() || output.stderr.isNotEmpty()) {
                    OutlinedButton(onClick = { visit.share(createDraft) }, enabled = !visit.runBusy) {
                        Text(stringResource(R.string.fleet_screen_review_in_chat, visit.chatNode))
                    }
                }
            }

            HorizontalDivider()
            Text(stringResource(R.string.fleet_screen_saved_receipts), style = MaterialTheme.typography.titleMedium)
            visit.receiptNotice?.let { Text(stringResource(it)) }
            visit.receiptStatus?.let { CommandStatus(it) }
            if (visit.receipts.isEmpty()) Text(stringResource(R.string.fleet_screen_no_receipts))
            for (receipt in visit.receipts) {
                Text("${receipt.profile} · ${receipt.cwd} · ${receipt.id.take(16)}")
                ReceiptButtons(receipt, visit)
            }
        }
    }
    visit.runApproval?.let { approval ->
        AlertDialog(
            onDismissRequest = visit::clearRunApproval,
            title = { Text(when (val request = approval.request) {
                is OperatorCommandsVisit.RunRequest.Fixed -> stringResource(R.string.fleet_screen_run_title, request.profile.id)
                is OperatorCommandsVisit.RunRequest.Expression -> stringResource(R.string.operator_expression_title)
            }) },
            text = { Column(Modifier.heightIn(max = 360.dp).verticalScroll(rememberScrollState())) {
                Text(stringResource(R.string.fleet_screen_source, approval.pin.serverNodeId))
                when (val request = approval.request) {
                    is OperatorCommandsVisit.RunRequest.Fixed -> ProfileDetails(request.profile)
                    is OperatorCommandsVisit.RunRequest.Expression -> ExpressionDetails(request)
                }
            } },
            dismissButton = { TextButton(onClick = visit::clearRunApproval) { Text(stringResource(R.string.common_back)) } },
            confirmButton = { Button(onClick = { visit.run(approval) }) { Text(stringResource(R.string.fleet_screen_run_confirm)) } },
        )
    }
    visit.cancelApproval?.let { approval ->
        AlertDialog(
            onDismissRequest = visit::clearCancelApproval,
            title = { Text(stringResource(R.string.fleet_screen_cancel_title)) },
            text = { Text("${approval.receipt.profile} · ${approval.receipt.id.take(16)}\n${approval.pin.serverNodeId}") },
            dismissButton = { TextButton(onClick = visit::clearCancelApproval) { Text(stringResource(R.string.common_back)) } },
            confirmButton = { Button(onClick = { visit.cancel(approval) }) { Text(stringResource(R.string.fleet_screen_cancel_confirm)) } },
        )
    }
}

@Composable
private fun ExpressionInput(visit: OperatorCommandsVisit, text: String, onText: (String) -> Unit) {
    var profileId by remember(visit.selected) { mutableStateOf<String?>(null) }
    var folder by remember(visit.selected) { mutableStateOf<String?>(null) }
    val profile = visit.expressionProfiles.firstOrNull { it.id == profileId }
        ?: visit.expressionProfiles.firstOrNull() ?: return
    val cwd = folder?.takeIf(profile.cwds::contains) ?: profile.cwds.firstOrNull() ?: return
    val accepted = visit.acceptsExpression(text)
    val idle = !visit.runBusy && !visit.catalogBusy
    HorizontalDivider()
    Text(stringResource(R.string.operator_expression_title), style = MaterialTheme.typography.titleMedium)
    Text(stringResource(R.string.operator_expression_note))
    if (visit.expressionProfiles.size > 1) {
        ChoiceChips(stringResource(R.string.operator_expression_profile),
            visit.expressionProfiles.map { it.id }, profile.id) { profileId = it }
    }
    if (profile.cwds.size > 1) {
        ChoiceChips(stringResource(R.string.operator_expression_folder), profile.cwds, cwd) { folder = it }
    }
    OutlinedTextField(
        value = text,
        onValueChange = onText,
        label = { Text(stringResource(R.string.operator_expression_input)) },
        textStyle = MaterialTheme.typography.bodyMedium.copy(fontFamily = FontFamily.Monospace),
        minLines = 3,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
        modifier = Modifier.fillMaxWidth(),
    )
    Button(onClick = { visit.requestExpression(profile, cwd, text) }, enabled = accepted && idle) {
        Text(stringResource(R.string.operator_expression_review))
    }
    if (text.isNotEmpty() && !accepted && idle) Text(stringResource(R.string.operator_expression_invalid))
}

@Composable
private fun ChoiceChips(label: String, choices: List<String>, selected: String, onSelect: (String) -> Unit) {
    Text(label, style = MaterialTheme.typography.labelLarge)
    Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        for (choice in choices) {
            FilterChip(selected = choice == selected, onClick = { onSelect(choice) }, label = { Text(choice) })
        }
    }
}

@Composable
private fun ExpressionDetails(request: OperatorCommandsVisit.RunRequest.Expression) {
    val profile = request.profile
    val shown = visibleOperatorExpression(request.text)
    if (profile.account == "root") {
        Text(stringResource(R.string.operator_expression_root), color = MaterialTheme.colorScheme.error)
    }
    Text(stringResource(R.string.operator_expression_warning))
    Text(stringResource(R.string.operator_expression_profile_named, profile.id))
    Text(stringResource(R.string.fleet_screen_account_workspace, profile.account, request.cwd))
    Text(stringResource(R.string.operator_expression_interpreter,
        profile.interpreter.joinToString(" ", transform = ::visibleOperatorCommandArgument)))
    Text(stringResource(R.string.operator_expression_full_text), style = MaterialTheme.typography.labelLarge)
    Text(shown, fontFamily = FontFamily.Monospace)
    if (shown != request.text) Text(stringResource(R.string.operator_expression_hidden))
}

/** The reviewed text as it runs. Only characters without a visible form become codes. */
private fun visibleOperatorExpression(text: String): String = buildString {
    var index = 0
    while (index < text.length) {
        val codePoint = text.codePointAt(index)
        if (codePoint != '\n'.code && isHiddenExpressionCharacter(codePoint)) {
            append("\\u{").append(codePoint.toString(16)).append('}')
        } else appendCodePoint(codePoint)
        index += Character.charCount(codePoint)
    }
}

/** Besides controls and format characters, every code point that Unicode lets a display ignore. */
private fun isHiddenExpressionCharacter(codePoint: Int): Boolean =
    Character.isISOControl(codePoint) || Character.getType(codePoint) == Character.FORMAT.toInt() ||
        when (codePoint) {
            0x034f, in 0x115f..0x1160, in 0x17b4..0x17b5, in 0x180b..0x180f, in 0x2028..0x2029, 0x2065,
            0x3164, in 0xfe00..0xfe0f, 0xffa0, in 0xfff0..0xfffb, in 0xe0000..0xe0fff -> true
            else -> false
        }

@Composable
private fun ProfileDetails(profile: MobileCommandProfile) {
    if (profile.account == "root" && profile.cwd == "/root" &&
        (profile.id == "owner-root" || profile.id.startsWith("owner-root-"))) {
        Text(stringResource(R.string.owner_host_command_notice), color = MaterialTheme.colorScheme.error)
    }
    Text(stringResource(R.string.fleet_screen_account_workspace, profile.account, profile.cwd))
    Text(stringResource(R.string.fleet_screen_exact_arguments), style = MaterialTheme.typography.labelLarge)
    profile.argv.forEach { arg -> Text("\"${visibleOperatorCommandArgument(arg)}\"", fontFamily = FontFamily.Monospace) }
}

@Composable
private fun ReceiptButtons(receipt: MobileCommandReceipt, visit: OperatorCommandsVisit) {
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedButton(onClick = { visit.receiptStatus(receipt) }, enabled = !visit.receiptBusy) { Text(stringResource(R.string.shell_status)) }
        OutlinedButton(onClick = { visit.requestCancel(receipt) }, enabled = !visit.receiptBusy) { Text(stringResource(R.string.fleet_screen_cancel_run)) }
    }
}

@Composable
private fun CommandStatus(status: MobileCommandStatus) {
    val state = stringResource(when (status.state) {
        MobileCommandState.PENDING -> R.string.fleet_screen_state_pending
        MobileCommandState.RUNNING -> R.string.fleet_screen_state_running
        MobileCommandState.CANCELLING -> R.string.fleet_screen_state_cancelling
        MobileCommandState.EXITED -> R.string.fleet_screen_state_exited
        MobileCommandState.CANCELLED -> R.string.fleet_screen_state_cancelled
        MobileCommandState.REVOKED -> R.string.fleet_screen_state_revoked
        MobileCommandState.TIMED_OUT -> R.string.fleet_screen_state_timed_out
        MobileCommandState.REFUSED -> R.string.fleet_screen_state_refused
        MobileCommandState.OUTCOME_UNKNOWN -> R.string.fleet_screen_state_outcome_unknown
    })
    val exit = status.exitCode?.let { " · " + stringResource(R.string.fleet_screen_command_exit, it.toString()) }.orEmpty()
    val signal = status.signal?.let { " · " + stringResource(R.string.fleet_screen_command_signal, it.toString()) }.orEmpty()
    val sealed = if (status.sealed) " · " + stringResource(R.string.fleet_screen_command_sealed) else ""
    Text("${status.receipt.profile} · ${status.receipt.id.take(16)} · $state$exit$signal$sealed")
    if (status.stdoutTruncated || status.stderrTruncated) {
        val channels = listOfNotNull("stdout".takeIf { status.stdoutTruncated }, "stderr".takeIf { status.stderrTruncated })
        Text(stringResource(R.string.fleet_screen_truncated_source, channels.joinToString()))
    }
}

@Composable
private fun CommandOutput(channel: String, text: String, truncated: Boolean) {
    if (text.isEmpty() && !truncated) return
    Text(if (truncated) stringResource(R.string.fleet_screen_output_truncated, channel) else channel, style = MaterialTheme.typography.titleSmall)
    Text(
        text, fontFamily = FontFamily.Monospace,
        modifier = Modifier.fillMaxWidth().heightIn(max = 280.dp).verticalScroll(rememberScrollState()),
    )
}
