package dev.harw.mobile

import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileDeviceMemoryApproval
import uniffi.harw_mobile_ffi.MobileDeviceMemoryException
import uniffi.harw_mobile_ffi.MobileDeviceMemoryRow
import uniffi.harw_mobile_ffi.MobileDeviceMemorySpace

/** The limit of the native store. */
private const val MaxDeviceMemoryBytes = 3072

/** One open edit. The typed text lives here only, never in saved instance state. */
private class DeviceMemoryEdit(row: MobileDeviceMemoryRow?) {
    /** The stored revision this edit replaces; null = a new memory. */
    var base by mutableStateOf(row)
        private set
    var space by mutableStateOf(row?.space ?: MobileDeviceMemorySpace.PERSONAL)
        private set
    var text by mutableStateOf(row?.text.orEmpty())
        private set
    /** Kept for repeated saves of the same content, so that they store it once. */
    var mutation = UUID.randomUUID().toString()
        private set
    var busy by mutableStateOf(false)
    var problem by mutableStateOf<Int?>(null)
    var conflict by mutableStateOf(false)
    /** After a conflict was reloaded: what is stored now, beside the typed text. */
    var reloaded by mutableStateOf(false)
        private set

    fun write(value: String) {
        val clean = value.replace("\r\n", "\n").replace('\r', '\n')
        if (clean == text) return
        text = clean
        mutation = UUID.randomUUID().toString()
    }

    fun move(to: MobileDeviceMemorySpace) {
        if (base != null || to == space) return
        space = to
        mutation = UUID.randomUUID().toString()
    }

    fun rebase(row: MobileDeviceMemoryRow?) {
        base = row
        reloaded = row != null
        conflict = false
        problem = null
        mutation = UUID.randomUUID().toString()
    }

    /** The stored memory is gone. The typed text stays and can be saved as a new one. */
    fun detach() {
        rebase(null)
        problem = R.string.device_memory_edit_gone
    }
}

/** Memories stored on this phone and the API models that may receive them. */
@Composable
internal fun DeviceMemorySection() {
    val protect = LocalDeviceMemoryProtection.current
    var query by remember { mutableStateOf("") }
    var reload by remember { mutableIntStateOf(0) }
    val found = rememberDeviceMemoryRows(query, reload)
    var opened by remember { mutableStateOf<String?>(null) }
    var edit by remember { mutableStateOf<DeviceMemoryEdit?>(null) }
    var forgetting by remember { mutableStateOf<MobileDeviceMemoryRow?>(null) }
    var transferring by remember { mutableStateOf<MobileDeviceMemoryRow?>(null) }
    val rows = found.rows
    if (!rows.isNullOrEmpty() || edit != null || forgetting != null || transferring != null) SideEffect { protect() }

    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(stringResource(R.string.device_memory_title), style = MaterialTheme.typography.titleMedium)
        Text(stringResource(R.string.device_memory_detail), style = MaterialTheme.typography.bodyMedium)
        DeviceMemorySearch(query) { query = it }
        when {
            found.problem != null -> {
                StatusMessage(stringResource(found.problem), error = true)
                TextButton(onClick = { reload++ }) { Text(stringResource(R.string.device_memory_retry)) }
            }
            rows == null -> StatusMessage(stringResource(R.string.device_memory_loading))
            else -> {
                OutlinedButton(onClick = {
                    protect()
                    edit = DeviceMemoryEdit(null)
                }) { Text(stringResource(R.string.device_memory_new)) }
                for (space in MobileDeviceMemorySpace.entries) {
                    val inSpace = rows.filter { it.space == space }
                    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                        Text(
                            stringResource(deviceMemorySpaceName(space)),
                            style = MaterialTheme.typography.titleSmall,
                        )
                        Text(
                            stringResource(deviceMemorySpaceDetail(space)),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                    if (inSpace.isEmpty()) {
                        Text(
                            stringResource(
                                if (query.isBlank()) R.string.device_memory_empty else R.string.device_memory_no_match,
                            ),
                            style = MaterialTheme.typography.bodyMedium,
                        )
                    }
                    for (row in inSpace) {
                        val key = "${space.name}/${row.id}"
                        DeviceMemoryRowView(
                            row = row,
                            open = opened == key,
                            onToggle = { opened = if (opened == key) null else key },
                            onEdit = {
                                protect()
                                edit = DeviceMemoryEdit(row)
                            },
                            onForget = {
                                protect()
                                forgetting = row
                            },
                            onTransfer = {
                                protect()
                                transferring = row
                            },
                        )
                    }
                }
            }
        }
        DeviceMemoryApprovals(reload)
        HorizontalDivider()
    }

    edit?.let { current ->
        DeviceMemoryEditDialog(
            edit = current,
            onSaved = {
                edit = null
                reload++
            },
            onReloaded = { reload++ },
            onDismiss = { edit = null },
        )
    }
    forgetting?.let { row ->
        DeviceMemoryForgetDialog(
            row = row,
            onForgotten = {
                forgetting = null
                reload++
            },
            onDismiss = {
                forgetting = null
                // After a refusal the list may be outdated.
                reload++
            },
        )
    }
    transferring?.let { row -> MemoryToServerDialog(row) { transferring = null } }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun DeviceMemoryRowView(
    row: MobileDeviceMemoryRow,
    open: Boolean,
    onToggle: () -> Unit,
    onEdit: () -> Unit,
    onForget: () -> Unit,
    onTransfer: () -> Unit,
) {
    Column(Modifier.fillMaxWidth()) {
        Column(
            Modifier.fillMaxWidth()
                .clickable(
                    onClickLabel = stringResource(
                        if (open) R.string.device_memory_hide else R.string.device_memory_show,
                    ),
                    onClick = onToggle,
                )
                .padding(vertical = 8.dp),
        ) {
            Text(row.name, maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text(
                stringResource(
                    R.string.device_memory_row_detail, deviceMemoryTime(row.updatedAtMs), row.revision.toString(),
                ),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            row.origin?.let {
                Text(
                    stringResource(R.string.device_memory_origin, it.space, it.fact, it.revision.toString()),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
        }
        if (open) {
            SelectionContainer { Text(row.text, style = MaterialTheme.typography.bodyMedium) }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                TextButton(onClick = onEdit) { Text(stringResource(R.string.device_memory_edit)) }
                TextButton(onClick = onForget) { Text(stringResource(R.string.device_memory_forget)) }
                TextButton(onClick = onTransfer) { Text(stringResource(R.string.device_memory_transfer_to_server)) }
            }
        }
    }
}

@Composable
private fun DeviceMemoryEditDialog(
    edit: DeviceMemoryEdit,
    onSaved: () -> Unit,
    onReloaded: () -> Unit,
    onDismiss: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    val base = edit.base
    val bytes = edit.text.encodeToByteArray().size

    fun save() {
        if (edit.busy) return
        edit.busy = true
        edit.problem = null
        val (space, text, mutation) = Triple(edit.space, edit.text, edit.mutation)
        scope.launch {
            try {
                DeviceMemoryNative.use { it.save(space, base?.id, base?.revision ?: 0uL, text, mutation) }
                onSaved()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                if (base != null && error is MobileDeviceMemoryException.NotFound) {
                    edit.detach()
                    onReloaded()
                } else {
                    edit.conflict = error is MobileDeviceMemoryException.Conflict
                    edit.problem = deviceMemoryProblem(error)
                }
            } finally {
                edit.busy = false
            }
        }
    }

    /** Takes the stored revision as the new base. The typed text stays. */
    fun reload() {
        if (edit.busy) return
        edit.busy = true
        scope.launch {
            try {
                edit.rebase(base?.let { row -> DeviceMemoryNative.use { it.get(row.space, row.id) } })
                onReloaded()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: MobileDeviceMemoryException.NotFound) {
                edit.detach()
                onReloaded()
            } catch (error: Exception) {
                edit.problem = deviceMemoryProblem(error)
            } finally {
                edit.busy = false
            }
        }
    }

    AlertDialog(
        // A tap outside must not lose typed text.
        onDismissRequest = { if (!edit.busy && edit.text == base?.text.orEmpty()) onDismiss() },
        title = {
            Text(stringResource(if (base == null) R.string.device_memory_new else R.string.device_memory_edit_title))
        },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (base == null) {
                    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        for (space in MobileDeviceMemorySpace.entries) {
                            FilterChip(
                                selected = edit.space == space,
                                enabled = !edit.busy,
                                onClick = { edit.move(space) },
                                label = { Text(stringResource(deviceMemorySpaceName(space))) },
                            )
                        }
                    }
                }
                Text(
                    stringResource(deviceMemorySpaceDetail(edit.space)),
                    style = MaterialTheme.typography.bodySmall,
                )
                OutlinedTextField(
                    value = edit.text,
                    onValueChange = edit::write,
                    enabled = !edit.busy,
                    isError = bytes > MaxDeviceMemoryBytes,
                    label = { Text(stringResource(R.string.device_memory_text)) },
                    supportingText = {
                        Text(stringResource(R.string.device_memory_size, bytes, MaxDeviceMemoryBytes))
                    },
                    minLines = 3,
                    maxLines = 10,
                    modifier = Modifier.fillMaxWidth(),
                )
                edit.problem?.let { StatusMessage(stringResource(it), error = true) }
                if (edit.conflict) {
                    TextButton(enabled = !edit.busy, onClick = ::reload) {
                        Text(stringResource(R.string.device_memory_reload))
                    }
                }
                if (edit.reloaded && base != null) {
                    Text(
                        stringResource(R.string.device_memory_stored_now, base.revision.toString()),
                        style = MaterialTheme.typography.titleSmall,
                    )
                    SelectionContainer { Text(base.text, style = MaterialTheme.typography.bodySmall) }
                }
            }
        },
        confirmButton = {
            TextButton(
                enabled = !edit.busy && !edit.conflict && edit.text.isNotBlank() && bytes <= MaxDeviceMemoryBytes,
                onClick = ::save,
            ) { Text(stringResource(R.string.device_memory_save)) }
        },
        dismissButton = {
            TextButton(enabled = !edit.busy, onClick = onDismiss) { Text(stringResource(R.string.common_cancel)) }
        },
    )
}

@Composable
private fun DeviceMemoryForgetDialog(row: MobileDeviceMemoryRow, onForgotten: () -> Unit, onDismiss: () -> Unit) {
    val scope = rememberCoroutineScope()
    val mutation = remember(row.space, row.id, row.revision) { UUID.randomUUID().toString() }
    var busy by remember { mutableStateOf(false) }
    var problem by remember { mutableStateOf<Int?>(null) }
    AlertDialog(
        onDismissRequest = { if (!busy) onDismiss() },
        title = { Text(stringResource(R.string.device_memory_forget_title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(row.name)
                Text(stringResource(R.string.device_memory_forget_detail))
                problem?.let { StatusMessage(stringResource(it), error = true) }
            }
        },
        confirmButton = {
            TextButton(enabled = !busy, onClick = {
                busy = true
                problem = null
                scope.launch {
                    try {
                        DeviceMemoryNative.use { it.forget(row.space, row.id, row.revision, mutation) }
                        onForgotten()
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (error: Exception) {
                        problem = deviceMemoryProblem(error)
                    } finally {
                        busy = false
                    }
                }
            }) { Text(stringResource(R.string.device_memory_forget)) }
        },
        dismissButton = {
            TextButton(enabled = !busy, onClick = onDismiss) { Text(stringResource(R.string.common_cancel)) }
        },
    )
}

@Composable
private fun DeviceMemoryApprovals(reload: Int) {
    val scope = rememberCoroutineScope()
    var approvals by remember { mutableStateOf<List<MobileDeviceMemoryApproval>?>(null) }
    var problem by remember { mutableStateOf<Int?>(null) }
    var revoking by remember { mutableStateOf<String?>(null) }
    var attempt by remember { mutableIntStateOf(0) }
    LaunchedEffect(reload, attempt) {
        try {
            approvals = DeviceMemoryNative.use { it.approvals() }
            problem = null
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            // Not an empty list: approvals may still exist.
            approvals = null
            problem = deviceMemoryProblem(error)
        }
    }
    Text(stringResource(R.string.device_memory_approvals), style = MaterialTheme.typography.titleSmall)
    Text(
        stringResource(R.string.device_memory_approvals_detail),
        style = MaterialTheme.typography.bodySmall,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
    problem?.let {
        StatusMessage(stringResource(it), error = true)
        TextButton(onClick = { attempt++ }) { Text(stringResource(R.string.device_memory_retry)) }
    }
    val list = approvals
    if (list == null) {
        if (problem == null) Text(stringResource(R.string.device_memory_loading))
        return
    }
    if (list.isEmpty()) Text(stringResource(R.string.device_memory_approvals_empty))
    for (approval in list) {
        Column(Modifier.fillMaxWidth()) {
            Text(
                stringResource(
                    R.string.device_memory_remote, approval.provider, approval.model, approval.origin,
                ),
            )
            Text(
                stringResource(R.string.device_memory_approved_at, deviceMemoryTime(approval.approvedAtMs)),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
            TextButton(enabled = revoking == null, onClick = {
                revoking = approval.destination
                scope.launch {
                    try {
                        DeviceMemoryNative.use { it.revokeDestination(approval.destination) }
                        attempt++
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (error: Exception) {
                        problem = deviceMemoryProblem(error)
                    } finally {
                        revoking = null
                    }
                }
            }) { Text(stringResource(R.string.device_memory_revoke)) }
        }
    }
}
