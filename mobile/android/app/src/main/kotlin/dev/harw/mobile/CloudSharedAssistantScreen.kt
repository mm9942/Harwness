package dev.harw.mobile

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material3.Button
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.util.Locale
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.filterNotNull
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileCloudAssistantSharedDevice
import uniffi.harw_mobile_ffi.MobileCloudAssistantSharedSnapshot
import uniffi.harw_mobile_ffi.MobileCloudAssistantSharedStatus
import uniffi.harw_mobile_ffi.MobileException

internal sealed interface CloudSharedAssistantAction {
    data object Status : CloudSharedAssistantAction
    data object Provision : CloudSharedAssistantAction
    data object RequestJoin : CloudSharedAssistantAction
    data object Revoke : CloudSharedAssistantAction
    data class Approve(val device: MobileCloudAssistantSharedDevice, val fingerprint: String) : CloudSharedAssistantAction
    data class Remove(val device: MobileCloudAssistantSharedDevice) : CloudSharedAssistantAction
    data class Leave(val requestId: String, val expectedStatus: MobileCloudAssistantSharedStatus) : CloudSharedAssistantAction
    class Send(val id: String, val text: String) : CloudSharedAssistantAction
}

internal fun validCloudSharedRequestId(id: String): Boolean =
    id.length == 32 && id.all { it in '0'..'9' || it in 'a'..'f' } && id.any { it != '0' }

internal fun canonicalCloudSharedFingerprint(value: String): String? {
    val trimmed = value.trim().lowercase(Locale.ROOT)
    return trimmed.takeIf { it.length == 64 && it.all { char -> char in '0'..'9' || char in 'a'..'f' } &&
        it.any { char -> char != '0' } }
}

private enum class SharedPage { Status, Conversation }
private const val SharedPromptBytes = 8 * 1024

private fun canReadSharedHistory(status: MobileCloudAssistantSharedStatus?): Boolean =
    status == MobileCloudAssistantSharedStatus.OWNER || status == MobileCloudAssistantSharedStatus.PARTICIPANT

/** Entering this separate route is opt-in. It does not copy any per-device or local data. */
@Composable
internal fun CloudSharedAssistantScreen(
    owner: CloudAssistantTarget,
    connection: HarwConnection,
    onBack: () -> Unit,
) {
    BackHandler(onBack = onBack)
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val followUps = remember(owner) {
        AssistantFollowUps(assistantFollowUpStorage(context, connection, SharedFollowUps)) {
            it.toByteArray(Charsets.UTF_8).size <= SharedPromptBytes
        }
    }
    var management by remember(owner) { mutableStateOf<CloudSharedAssistantAction?>(CloudSharedAssistantAction.Status) }
    var statusRead by remember(owner) { mutableStateOf(false) }
    var sendingId by remember(owner) { mutableStateOf<String?>(null) }
    var sendsEnded by remember(owner) { mutableIntStateOf(0) }
    var stop by remember(owner) { mutableStateOf<AssistantStop?>(null) }
    var stopSupported by remember(owner) { mutableStateOf<Boolean?>(null) }
    var edit by remember(owner) { mutableStateOf<AssistantFollowUpEdit?>(null) }
    var snapshot by remember(owner) { mutableStateOf<MobileCloudAssistantSharedSnapshot?>(null) }
    var page by remember(owner) { mutableStateOf(SharedPage.Status) }
    var toolsOpen by remember(owner) { mutableStateOf(false) }
    BackHandler(enabled = toolsOpen && page == SharedPage.Conversation && canReadSharedHistory(snapshot?.status)) { toolsOpen = false }
    var draft by remember(owner) { mutableStateOf("") }
    var notice by remember(owner) { mutableStateOf<Int?>(null) }
    var confirmation by remember(owner) { mutableStateOf<CloudSharedAssistantAction?>(null) }
    var verifyDevice by remember(owner) { mutableStateOf<MobileCloudAssistantSharedDevice?>(null) }
    LaunchedEffect(owner) {
        stopSupported = try {
            connection.cloudAssistantCancelSupported(owner)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            false
        }
    }

    fun enqueue(action: CloudSharedAssistantAction) {
        // Only what would end or replace this room's access has to wait for a running reply.
        val conflicts = when (action) {
            CloudSharedAssistantAction.Provision, CloudSharedAssistantAction.RequestJoin,
            CloudSharedAssistantAction.Revoke, is CloudSharedAssistantAction.Leave -> true
            CloudSharedAssistantAction.Status, is CloudSharedAssistantAction.Approve,
            is CloudSharedAssistantAction.Remove, is CloudSharedAssistantAction.Send -> false
        }
        if (management != null || (conflicts && sendingId != null)) return
        management = action
    }

    /** Shows confirmed access. A different text under a message's ID is reported, never taken as its delivery. */
    suspend fun show(result: MobileCloudAssistantSharedSnapshot) {
        snapshot = result
        if (!canReadSharedHistory(result.status)) {
            draft = ""
            edit = null
            page = SharedPage.Status
            followUps.clear()
            return
        }
        val texts = result.turns.associate { it.clientMessageId to it.text }
        val foreign = followUps.items.filter { item ->
            item.state == FollowUpState.Uncertain && texts[item.id].let { it != null && it != item.text }
        }
        for (item in foreign) followUps.replace(item.id, R.string.assistant_follow_up_refused)
        followUps.confirmFrom(texts.keys)
        if (foreign.isNotEmpty()) notice = R.string.cloud_shared_assistant_receipt_conflict
        else if (followUps.items.any { followUps.canResend(it.id) }) notice = R.string.cloud_shared_assistant_retry_checked
    }

    suspend fun manage(request: CloudSharedAssistantAction) {
        val ended = sendsEnded
        notice = null
        statusRead = false
        try {
            val result = connection.cloudSharedAssistantCall(owner, request)
            // A read that overlapped the end of a send can be older than its reply.
            if (request != CloudSharedAssistantAction.Status || ended == sendsEnded) show(result)
            statusRead = true
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            // Do not leave old member-only history on screen after denied or uncertain access.
            snapshot = null
            notice = when (error) {
                is MobileException.Disconnected -> R.string.cloud_shared_assistant_link_ended
                is MobileException.Revoked, is MobileException.Denied -> R.string.cloud_shared_assistant_authority_changed
                else -> if (followUps.unresolved) R.string.cloud_shared_assistant_delivery_unknown
                    else R.string.cloud_shared_assistant_refresh_required
            }
        } finally {
            management = null
        }
    }

    /** One confirmed status read, or false. It waits for a running management action and never sends. */
    suspend fun readStatus(): Boolean {
        awaitState { management == null }
        management = CloudSharedAssistantAction.Status
        awaitState { management == null }
        return statusRead
    }

    suspend fun deliver(id: String) {
        val busy = followUps.busyTries(id)
        if (busy > 0 && followUps.onlyBusy(id)) {
            delay(assistantBusyDelay(busy))
            if (followUps.item(id)?.state != FollowUpState.Waiting) return
            if (!readStatus()) {
                followUps.refused(id, R.string.assistant_follow_up_refused)
                return
            }
            awaitState { management == null && edit == null }
        }
        val item = followUps.item(id)?.takeIf { it.state == FollowUpState.Waiting } ?: return
        if (!canReadSharedHistory(snapshot?.status)) return
        val stopping = AssistantStop(id)
        var check = false
        sendingId = id
        try {
            if (!followUps.begin(id)) return
            stop = stopping
            notice = null
            try {
                val result = connection.cloudSharedAssistantCall(owner, CloudSharedAssistantAction.Send(id, item.text))
                sendsEnded++
                val receipt = result.turns.firstOrNull { it.clientMessageId == id }
                when {
                    !canReadSharedHistory(result.status) -> Unit
                    receipt == null && stopping.settle() -> followUps.stopped(id)
                    receipt?.text == item.text -> followUps.confirmed(id)
                    else -> followUps.unclear(id)
                }
                if (canReadSharedHistory(result.status) && receipt == null) {
                    // Only a read after the end can prove that the message is missing.
                    snapshot = result
                    check = followUps.unresolved
                    if (check) notice = R.string.cloud_shared_assistant_delivery_unknown
                } else {
                    show(result)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                sendsEnded++
                // The end of a stopped send can arrive before the answer to the stop.
                val stopped = stopping.settle()
                when (cloudSendEnd(error, stopped, followUps.onlyBusy(id), followUps.busyTries(id) + 1)) {
                    CloudSendEnd.Stopped -> followUps.stopped(id)
                    CloudSendEnd.Retry -> followUps.retryLater(id)
                    CloudSendEnd.Refused -> followUps.refused(id, R.string.assistant_follow_up_refused_busy)
                    CloudSendEnd.Denied, CloudSendEnd.LinkLost, CloudSendEnd.Unclear -> {
                        // Do not leave old member-only history on screen after denied or uncertain access.
                        snapshot = null
                        followUps.unclear(id)
                        followUps.pauseAll()
                        notice = R.string.cloud_shared_assistant_delivery_unknown
                        check = true
                    }
                }
            }
        } finally {
            stop = null
            sendingId = null
        }
        if (check && followUps.takeCheck(foreground = false)) readStatus()
    }

    // Neither effect is keyed on state it changes itself: that would cancel the running call.
    LaunchedEffect(owner) {
        while (true) manage(snapshotFlow { management }.filterNotNull().first())
    }
    LaunchedEffect(owner) {
        followUps.load()
        snapshot?.let { show(it) }
        // Opening the room already reads the status once for restored messages.
        followUps.takeCheck(foreground = false)
        dispatchFollowUps(
            followUps,
            ready = {
                management == null && sendingId == null && edit == null && canReadSharedHistory(snapshot?.status)
            },
            deliver = { deliver(it) },
        )
    }
    AssistantForegroundCheck(lifecycle, owner) { if (followUps.takeCheck(foreground = true)) readStatus() }

    fun requestStop(running: AssistantStop) = running.request(
        scope,
        cancel = { connection.cloudAssistantCancel(owner, running.id, true) },
        onAccepted = { followUps.pauseAll() },
    )

    val idle = management == null
    val sending = sendingId != null
    val current = snapshot
    val canRead = canReadSharedHistory(current?.status)
    val canChange = idle && !sending
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(stringResource(R.string.cloud_shared_assistant_title), onBack) {
            AssistantModeBadge(AssistantMode.Shared)
            if (page != SharedPage.Conversation || !canRead) TextButton(
                enabled = idle, onClick = { enqueue(CloudSharedAssistantAction.Status) },
            ) {
                Text(stringResource(R.string.cloud_shared_assistant_refresh))
            }
        }
        if (canRead && page != SharedPage.Conversation) Row(Modifier.fillMaxWidth().padding(horizontal = 12.dp)) {
            TextButton(
                enabled = page != SharedPage.Status,
                onClick = { page = SharedPage.Status },
            ) { Text(stringResource(R.string.cloud_shared_assistant_status_tab)) }
            TextButton(
                enabled = page != SharedPage.Conversation,
                onClick = { page = SharedPage.Conversation },
            ) { Text(stringResource(R.string.cloud_shared_assistant_conversation_tab)) }
        }
        if (!idle || sending) LinearProgressIndicator(Modifier.fillMaxWidth())
        LazyColumn(
            modifier = Modifier.weight(1f).fillMaxWidth(),
            contentPadding = pageListPadding(),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            if (page == SharedPage.Conversation && canRead && current != null) {
                if (current.turns.isEmpty()) item { Text(stringResource(R.string.cloud_shared_assistant_no_messages)) }
                items(current.turns) { turn ->
                    if (turn.clientMessageId == CloudSummaryId) CloudSummaryTurn(turn.answer)
                    else Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        ChatTurn(true, stringResource(R.string.cloud_shared_assistant_message)) {
                            Text(turn.text, style = MaterialTheme.typography.bodyLarge)
                        }
                        ChatTurn(false, stringResource(R.string.cloud_shared_assistant_answer)) {
                            MarkdownText(turn.answer, confidential = true)
                        }
                    }
                }
            } else {
                item {
                    Text(stringResource(R.string.cloud_shared_assistant_host, serverProfileLabel(owner.profile.label)), style = MaterialTheme.typography.labelLarge)
                    Text(stringResource(R.string.cloud_shared_assistant_disclosure))
                }
                when (val status = current?.status) {
                    MobileCloudAssistantSharedStatus.UNPROVISIONED -> item {
                        Text(stringResource(R.string.cloud_shared_assistant_unprovisioned))
                        Button(enabled = canChange, onClick = { confirmation = CloudSharedAssistantAction.Provision }) {
                            Text(stringResource(R.string.cloud_shared_assistant_provision))
                        }
                    }
                    MobileCloudAssistantSharedStatus.NOT_GRANTED -> item {
                        Text(stringResource(R.string.cloud_shared_assistant_not_granted))
                        val ownFingerprint = owner.sharedDeviceFingerprint?.let(::canonicalCloudSharedFingerprint)
                        if (ownFingerprint != null) SharedOwnFingerprint(ownFingerprint)
                        else Text(stringResource(R.string.cloud_shared_assistant_fingerprint_missing))
                        Button(
                            enabled = canChange && ownFingerprint != null,
                            onClick = { confirmation = CloudSharedAssistantAction.RequestJoin },
                        ) { Text(stringResource(R.string.cloud_shared_assistant_join)) }
                    }
                    MobileCloudAssistantSharedStatus.PENDING, MobileCloudAssistantSharedStatus.PARTICIPANT -> item {
                        val waiting = status == MobileCloudAssistantSharedStatus.PENDING
                        Text(stringResource(if (waiting) R.string.cloud_shared_assistant_pending
                            else R.string.cloud_shared_assistant_participant))
                        if (waiting) owner.sharedDeviceFingerprint?.let(::canonicalCloudSharedFingerprint)?.let { SharedOwnFingerprint(it) }
                        val id = current?.ownRequestId
                        if (id != null && validCloudSharedRequestId(id)) {
                            OutlinedButton(
                                enabled = canChange,
                                onClick = { confirmation = CloudSharedAssistantAction.Leave(id, status) },
                            ) { Text(stringResource(if (waiting) R.string.cloud_shared_assistant_withdraw else R.string.cloud_shared_assistant_leave)) }
                        }
                    }
                    MobileCloudAssistantSharedStatus.OWNER -> {
                        val devices = current?.devices.orEmpty()
                        item {
                            Text(stringResource(R.string.cloud_shared_assistant_owner))
                            Text(stringResource(R.string.cloud_shared_assistant_devices), style = MaterialTheme.typography.titleSmall)
                            if (devices.isEmpty()) Text(stringResource(R.string.cloud_shared_assistant_no_devices))
                        }
                        items(devices) { device ->
                            SharedDeviceRow(
                                device, idle && validCloudSharedRequestId(device.requestId),
                                onApprove = { verifyDevice = device },
                                onRemove = { confirmation = CloudSharedAssistantAction.Remove(device) },
                            )
                        }
                        item {
                            OutlinedButton(enabled = canChange, onClick = { confirmation = CloudSharedAssistantAction.Revoke }) {
                                Text(stringResource(R.string.cloud_shared_assistant_revoke))
                            }
                        }
                    }
                    MobileCloudAssistantSharedStatus.REVOKED -> item { Text(stringResource(R.string.cloud_shared_assistant_revoked)) }
                    null -> if (idle) item {
                        Text(stringResource(R.string.cloud_shared_assistant_no_status))
                        if (!followUps.clearFailed) AssistantQueueAccessNote()
                    }
                }
            }
        }
        notice?.let { id ->
            Text(stringResource(id), Modifier.padding(horizontal = pageInset, vertical = 6.dp), color = MaterialTheme.colorScheme.error)
        }
        ChatExtras(Modifier.padding(horizontal = pageInset)) waiting@{
            if (followUps.clearFailed) AssistantQueueWarning(followUps)
            if (!canRead) return@waiting
            if (toolsOpen && page == SharedPage.Conversation) {
                AssistantComposerTools(listOf(
                    AssistantComposerTool(Icons.Outlined.Info, stringResource(R.string.cloud_shared_assistant_status_tab)) {
                        toolsOpen = false; page = SharedPage.Status
                    },
                    AssistantComposerTool(
                        Icons.Outlined.Refresh, stringResource(R.string.cloud_shared_assistant_refresh), enabled = idle,
                    ) { toolsOpen = false; enqueue(CloudSharedAssistantAction.Status) },
                ))
            }
            if (!followUps.clearFailed) AssistantQueueWarning(followUps) { canReadSharedHistory(snapshot?.status) }
            val writing = page == SharedPage.Conversation
            AssistantStoppedNotice(
                followUps.stoppedText, canUse = draft.isBlank() && writing,
                onUse = { text -> draft = text; followUps.closeStopped() },
                onClose = followUps::closeStopped,
            )
            AssistantFollowUpList(
                items = followUps.items,
                reasons = followUps.reasons,
                edit = edit,
                onEdit = { edit = it },
                accepts = followUps.accepts,
                onSave = followUps::edit,
                onRemove = { id -> scope.launch(start = CoroutineStart.UNDISPATCHED) { followUps.remove(id) } },
                onResume = { scope.launch(start = CoroutineStart.UNDISPATCHED) { followUps.resume() } },
                onUseAsNew = { item ->
                    if (draft.isBlank()) scope.launch(start = CoroutineStart.UNDISPATCHED) {
                        followUps.moveToDraft(item) { text ->
                            if (draft.isNotBlank() || page != SharedPage.Conversation || !canReadSharedHistory(snapshot?.status)) false
                            else { draft = text; true }
                        }
                    }
                },
                canUseAsNew = followUps.canMove && draft.isBlank() && writing,
                onCheck = { enqueue(CloudSharedAssistantAction.Status) },
                canCheck = idle,
                canEdit = followUps::canEdit,
                canResend = followUps::canResend,
                resendLabel = R.string.cloud_shared_assistant_retry,
                onResend = followUps::resend,
                note = R.string.assistant_follow_up_ram_only.takeUnless { followUps.durable },
            )
        }
        if (page == SharedPage.Conversation && canRead) {
            Column(
                Modifier.fillMaxWidth().padding(horizontal = pageInset).chatBottomInset().padding(top = 6.dp),
                verticalArrangement = Arrangement.spacedBy(6.dp),
            ) {
                Text(stringResource(R.string.cloud_shared_assistant_recipient_disclosure), style = MaterialTheme.typography.bodySmall)
                ChatInput(
                    value = draft,
                    readOnly = followUps.adding,
                    onValueChange = {
                        if (it.toByteArray(Charsets.UTF_8).size <= SharedPromptBytes) {
                            draft = it
                            toolsOpen = false
                        }
                    },
                    hint = stringResource(R.string.cloud_shared_assistant_prompt),
                    leading = { ChatToolsButton(toolsOpen) { toolsOpen = !toolsOpen } },
                ) {
                    FilledIconButton(
                        enabled = draft.isNotBlank() && followUps.canAdd,
                        onClick = {
                            val text = draft
                            scope.launch(start = CoroutineStart.UNDISPATCHED) {
                                if (followUps.add(text) && draft == text) draft = ""
                            }
                        },
                    ) {
                        Icon(Icons.AutoMirrored.Outlined.Send, stringResource(
                            if (sending) R.string.assistant_follow_up_add else R.string.cloud_shared_assistant_send,
                        ))
                    }
                }
                stop?.let { AssistantStopButton(it, stopSupported, onStop = { requestStop(it) }) }
                stop?.let { AssistantStopNote(it, stopSupported) }
            }
        }
    }

    verifyDevice?.let { device ->
        SharedVerifyDeviceDialog(device, onDismiss = { verifyDevice = null }) {
            verifyDevice = null
            enqueue(CloudSharedAssistantAction.Approve(device, it))
        }
    }
    confirmation?.let { action ->
        SharedConfirmation(action, onDismiss = { confirmation = null }) {
            confirmation = null
            enqueue(action)
        }
    }
}

@Composable
private fun SharedOwnFingerprint(fingerprint: String) {
    Text(stringResource(R.string.cloud_shared_assistant_own_fingerprint), style = MaterialTheme.typography.labelLarge)
    SelectionContainer { Text(fingerprint) }
}

@Composable
private fun SharedDeviceRow(
    device: MobileCloudAssistantSharedDevice,
    enabled: Boolean,
    onApprove: () -> Unit,
    onRemove: () -> Unit,
) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(device.deviceId, style = MaterialTheme.typography.labelLarge)
        Text(device.nodeId, style = MaterialTheme.typography.bodySmall)
        Text(stringResource(if (device.pending) R.string.cloud_shared_assistant_device_pending else R.string.cloud_shared_assistant_device_approved))
        // Do not make the full pending fingerprint available for self-copy on
        // this device: approval requires the value from the requesting device.
        if (!device.pending) {
            SelectionContainer { Text(device.keyFingerprintHex, style = MaterialTheme.typography.bodySmall) }
        }
        Row(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            if (device.pending) TextButton(
                enabled = enabled && canonicalCloudSharedFingerprint(device.keyFingerprintHex) == device.keyFingerprintHex,
                onClick = onApprove,
            ) { Text(stringResource(R.string.cloud_shared_assistant_verify)) }
            TextButton(enabled = enabled, onClick = onRemove) { Text(stringResource(R.string.cloud_shared_assistant_remove)) }
        }
    }
}

@Composable
private fun SharedVerifyDeviceDialog(
    device: MobileCloudAssistantSharedDevice,
    onDismiss: () -> Unit,
    onApprove: (String) -> Unit,
) {
    var entered by remember(device) { mutableStateOf("") }
    val verified = canonicalCloudSharedFingerprint(entered)?.takeIf { it == device.keyFingerprintHex }
    HarwAlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.cloud_shared_assistant_verify)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(stringResource(R.string.cloud_shared_assistant_verify_explain, device.deviceId))
                OutlinedTextField(
                    value = entered,
                    onValueChange = { if (it.length <= 80) entered = it },
                    label = { Text(stringResource(R.string.cloud_shared_assistant_fingerprint_entry)) },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
            }
        },
        confirmButton = {
            TextButton(enabled = verified != null, onClick = { verified?.let(onApprove) }) {
                Text(stringResource(R.string.cloud_shared_assistant_approve))
            }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cloud_shared_assistant_cancel)) } },
    )
}

@Composable
private fun SharedConfirmation(action: CloudSharedAssistantAction, onDismiss: () -> Unit, onConfirm: () -> Unit) {
    val (title, detail) = when (action) {
        CloudSharedAssistantAction.Provision -> R.string.cloud_shared_assistant_provision to R.string.cloud_shared_assistant_confirm_provision
        CloudSharedAssistantAction.RequestJoin -> R.string.cloud_shared_assistant_join to R.string.cloud_shared_assistant_confirm_join
        CloudSharedAssistantAction.Revoke -> R.string.cloud_shared_assistant_revoke to R.string.cloud_shared_assistant_confirm_revoke
        is CloudSharedAssistantAction.Remove -> R.string.cloud_shared_assistant_remove to R.string.cloud_shared_assistant_confirm_remove
        is CloudSharedAssistantAction.Leave -> {
            if (action.expectedStatus == MobileCloudAssistantSharedStatus.PENDING) {
                R.string.cloud_shared_assistant_withdraw to R.string.cloud_shared_assistant_confirm_withdraw
            } else {
                R.string.cloud_shared_assistant_leave to R.string.cloud_shared_assistant_confirm_leave
            }
        }
        else -> return
    }
    HarwAlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(title)) },
        text = {
            Text(if (action is CloudSharedAssistantAction.Remove) stringResource(detail, action.device.deviceId)
                else stringResource(detail))
        },
        confirmButton = { TextButton(onClick = onConfirm) { Text(stringResource(title)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cloud_shared_assistant_cancel)) } },
    )
}
