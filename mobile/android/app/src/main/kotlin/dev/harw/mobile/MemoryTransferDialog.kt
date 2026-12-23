package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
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
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileDeviceMemoryException
import uniffi.harw_mobile_ffi.MobileDeviceMemoryRow
import uniffi.harw_mobile_ffi.MobileDeviceMemorySelector
import uniffi.harw_mobile_ffi.MobileDeviceMemorySpace
import uniffi.harw_mobile_ffi.MobileMemoryRow
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerReview

/** The limit of the native store and of a hosted entry. */
private const val MaxTransferBytes = 3072

private val transferDialog = DialogProperties(
    securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false,
)

/** What the owner is about to copy. Main thread and memory only, and never a text. */
internal object MemoryTransferDesk {
    /** The memory chosen in the list of this phone, until it is reviewed, dropped or gone. */
    var wanted by mutableStateOf<MobileDeviceMemorySelector?>(null)

    private val attempts = mutableMapOf<String, String>()

    /** The same ID until the outcome is known, so that a repeated tap finds the first copy. */
    fun attempt(key: String): String = attempts.getOrPut(key) { UUID.randomUUID().toString() }

    fun settle(key: String) {
        attempts.remove(key)
    }
}

/** From the list of this phone. It only chooses; the assistant's own window reviews and sends. */
@Composable
internal fun MemoryToServerDialog(row: MobileDeviceMemoryRow, onDismiss: () -> Unit) {
    val personal = row.space == MobileDeviceMemorySpace.PERSONAL
    AlertDialog(
        properties = transferDialog,
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.device_memory_transfer_to_server)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (personal) {
                    Text(phoneOrigin(row))
                    Text(stringResource(R.string.device_memory_transfer_target_later))
                    Text(stringResource(R.string.device_memory_transfer_readers))
                    Text(stringResource(R.string.device_memory_transfer_stays))
                    Text(
                        stringResource(
                            R.string.device_memory_transfer_next,
                            stringResource(R.string.owner_memory),
                            stringResource(R.string.device_memory_transfer_from_phone),
                        ),
                    )
                    HorizontalDivider()
                    Text(row.text)
                } else {
                    Text(stringResource(R.string.device_memory_transfer_offline))
                }
            }
        },
        confirmButton = {
            if (personal) TextButton(onClick = {
                MemoryTransferDesk.wanted = MobileDeviceMemorySelector(row.space, row.id, row.revision)
                onDismiss()
            }) { Text(stringResource(R.string.device_memory_transfer_choose)) }
        },
        dismissButton = {
            TextButton(onClick = onDismiss) { Text(stringResource(R.string.review_close)) }
        },
    )
}

@Composable
private fun phoneOrigin(row: MobileDeviceMemoryRow): String = stringResource(
    R.string.device_memory_transfer_from, stringResource(deviceMemorySpaceName(row.space)), row.revision.toString(),
)

/**
 * Inside the owner window. [target] is a space for a new entry, or the full name of the entry that is
 * replaced. Rust checks the chosen revision; the window's own review shows the text and sends it once.
 */
@Composable
internal fun MemoryFromPhone(
    target: String, shared: Boolean?, replaces: MobileMemoryRow?, hidden: Boolean, actions: OwnerActions,
    command: (name: String, text: String) -> Command, onBack: () -> Unit,
) {
    var query by remember { mutableStateOf("") }
    var name by remember { mutableStateOf("") }
    var checking by remember { mutableStateOf(MemoryTransferDesk.wanted) }
    var chosen by remember { mutableStateOf<MobileDeviceMemoryRow?>(null) }
    var problem by remember { mutableStateOf<Int?>(null) }
    LaunchedEffect(checking) {
        val selector = checking ?: return@LaunchedEffect
        try {
            chosen = DeviceMemoryNative.use { it.transferSource(selector) }
            problem = null
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            MemoryTransferDesk.wanted = null
            problem = if (error is MobileDeviceMemoryException.DestinationDenied) {
                R.string.device_memory_transfer_offline
            } else {
                deviceMemoryProblem(error)
            }
        }
        checking = null
    }
    Text(
        stringResource(
            if (replaces == null) R.string.device_memory_transfer_from_phone
            else R.string.device_memory_transfer_replace,
        ),
        style = MaterialTheme.typography.titleSmall,
    )
    Text(stringResource(R.string.device_memory_transfer_target, target))
    problem?.let { StatusMessage(stringResource(it), error = true) }
    val row = chosen
    if (row == null) {
        if (checking != null) StatusMessage(stringResource(R.string.device_memory_loading))
        else PhoneMemories(query, { query = it }) { checking = it }
        TextButton(onClick = onBack) { Text(stringResource(R.string.common_back)) }
        return
    }

    val origin = phoneOrigin(row)
    Text(origin)
    Text(row.text)
    val validText = validOwnerText(row.text, MaxTransferBytes, multiline = true)
    if (!validText) StatusMessage(stringResource(R.string.device_memory_error_invalid), error = true)
    if (replaces == null) {
        // Never prefilled: a name is visible without the right to read the text.
        OutlinedTextField(
            value = name,
            onValueChange = {
                name = it
                actions.changed(it.isNotEmpty())
            },
            modifier = Modifier.fillMaxWidth(), singleLine = true,
            label = { Text(stringResource(R.string.memory_id)) },
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
            isError = name.isNotEmpty() && !validMemoryId(name),
        )
        Text(stringResource(R.string.memory_id_rule))
    }
    val terms = listOfNotNull(
        stringResource(R.string.device_memory_transfer_question),
        origin,
        stringResource(R.string.device_memory_transfer_target, if (replaces == null) "$target/$name" else target),
        // Whether the space is shared is only known where the sources are shown.
        if (shared == null) null
        else stringResource(if (shared) R.string.memory_shared else R.string.memory_personal),
        if (replaces == null) stringResource(R.string.memory_create, target, name)
        else stringResource(R.string.device_memory_transfer_target_replaces, replaces.revision.toString()),
        if (replaces == null) null
        else stringResource(if (hidden) R.string.memory_replace_hidden else R.string.memory_replace),
        stringResource(R.string.device_memory_transfer_readers),
        if (shared == true) stringResource(R.string.device_memory_transfer_readers_shared) else null,
        stringResource(R.string.device_memory_transfer_stays),
        stringResource(R.string.device_memory_transfer_independent),
        stringResource(R.string.device_memory_transfer_unknown, stringResource(R.string.uia_memory_grant_title)),
    ).joinToString("\n")
    OutlinedButton(
        enabled = actions.canChange && validText && (replaces != null || validMemoryId(name)),
        onClick = {
            // An unconfirmed copy must not be offered again by itself.
            MemoryTransferDesk.wanted = null
            actions.review(command(name, row.text), "$terms\n\n${row.text}")
        },
    ) { Text(stringResource(R.string.owner_review)) }
    TextButton(onClick = {
        MemoryTransferDesk.wanted = null
        chosen = null
    }) { Text(stringResource(R.string.common_back)) }
}

/** The personal memories of this phone. Offline ones are only named as a rule, never offered. */
@Composable
private fun PhoneMemories(
    query: String, onQuery: (String) -> Unit, onChoose: (MobileDeviceMemorySelector) -> Unit,
) {
    var reload by remember { mutableIntStateOf(0) }
    val found = rememberDeviceMemoryRows(query, reload)
    DeviceMemorySearch(query, onQuery)
    if (found.problem != null) {
        StatusMessage(stringResource(found.problem), error = true)
        TextButton(onClick = { reload++ }) { Text(stringResource(R.string.device_memory_retry)) }
        return
    }
    val rows = found.rows
    if (rows == null) {
        StatusMessage(stringResource(R.string.device_memory_loading))
        return
    }
    val (personal, offline) = rows.partition { it.space == MobileDeviceMemorySpace.PERSONAL }
    if (personal.isEmpty()) Text(
        stringResource(if (query.isBlank()) R.string.device_memory_empty else R.string.device_memory_no_match),
    )
    for (row in personal) {
        HorizontalDivider()
        Text(row.name, maxLines = 2, overflow = TextOverflow.Ellipsis)
        Text(
            stringResource(
                R.string.device_memory_row_detail, deviceMemoryTime(row.updatedAtMs), row.revision.toString(),
            ),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        OutlinedButton(onClick = {
            onChoose(MobileDeviceMemorySelector(row.space, row.id, row.revision))
        }) { Text(stringResource(R.string.device_memory_transfer_choose)) }
    }
    if (offline.isNotEmpty()) {
        HorizontalDivider()
        Text(stringResource(R.string.device_memory_transfer_offline), style = MaterialTheme.typography.bodySmall)
    }
}

/** Copies the opened entry of [review] to this phone. Rust takes the text from the page itself. */
@Composable
internal fun MemoryToPhoneDialog(
    row: MobileMemoryRow, text: String, review: MobilePersonalUiaOwnerReview, onDismiss: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var space by remember { mutableStateOf(MobileDeviceMemorySpace.PERSONAL) }
    var busy by remember { mutableStateOf(false) }
    var done by remember { mutableStateOf(false) }
    var ended by remember { mutableStateOf(false) }
    var problem by remember { mutableStateOf<Int?>(null) }

    fun copy() {
        if (busy || done || ended) return
        busy = true
        problem = null
        val target = space
        val key = "${row.space}/${row.fact}/${row.revision}/${target.name}"
        val mutation = MemoryTransferDesk.attempt(key)
        scope.launch {
            try {
                DeviceMemoryNative.use { review.keepOnDevice(it, target, mutation) }
                MemoryTransferDesk.settle(key)
                done = true
            } catch (cancelled: CancellationException) {
                // The outcome is unknown. The kept ID lets a later tap find the same copy.
                throw cancelled
            } catch (_: MobileDeviceMemoryException.NotReviewed) {
                MemoryTransferDesk.settle(key)
                ended = true
            } catch (_: IllegalStateException) {
                // The page closed between the tap and this call.
                MemoryTransferDesk.settle(key)
                ended = true
            } catch (error: Exception) {
                val definite = error is MobileDeviceMemoryException && error !is MobileDeviceMemoryException.Storage
                if (definite) MemoryTransferDesk.settle(key)
                problem = deviceMemoryProblem(error)
            } finally {
                busy = false
            }
        }
    }

    AlertDialog(
        properties = transferDialog,
        onDismissRequest = { if (!busy) onDismiss() },
        title = { Text(stringResource(R.string.device_memory_transfer_phone_question)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                when {
                    done -> StatusMessage(stringResource(R.string.device_memory_transfer_done))
                    ended -> StatusMessage(stringResource(R.string.device_memory_transfer_ended), error = true)
                }
                problem?.let { StatusMessage(stringResource(it), error = true) }
                Text(
                    stringResource(
                        R.string.device_memory_transfer_from_server, row.space, row.fact, row.revision.toString(),
                    ),
                )
                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    for (option in MobileDeviceMemorySpace.entries) {
                        FilterChip(
                            selected = space == option,
                            enabled = !busy && !done && !ended,
                            onClick = { space = option },
                            label = { Text(stringResource(deviceMemorySpaceName(option))) },
                        )
                    }
                }
                Text(stringResource(deviceMemorySpaceDetail(space)))
                Text(stringResource(R.string.device_memory_transfer_stays))
                Text(stringResource(R.string.device_memory_transfer_independent))
                HorizontalDivider()
                Text(text)
            }
        },
        confirmButton = {
            if (!done && !ended) TextButton(enabled = !busy, onClick = ::copy) {
                Text(stringResource(R.string.device_memory_transfer_to_phone))
            }
        },
        dismissButton = {
            TextButton(enabled = !busy, onClick = onDismiss) { Text(stringResource(R.string.review_close)) }
        },
    )
}
