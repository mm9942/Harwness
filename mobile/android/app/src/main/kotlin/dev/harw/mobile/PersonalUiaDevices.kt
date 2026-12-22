package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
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
import uniffi.harw_mobile_ffi.MobilePersonalUiaDevice
import uniffi.harw_mobile_ffi.MobilePersonalUiaDeviceRight as DeviceRight
import uniffi.harw_mobile_ffi.MobilePersonalUiaDeviceState as DeviceState
import uniffi.harw_mobile_ffi.MobilePersonalUiaDevices
import uniffi.harw_mobile_ffi.MobilePersonalUiaDevicesResult as DevicesResult
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaDevicesSlot = PersonalUiaSlot(management = { PersonalUiaDevices(it) })

/** One page with the time before its read. It owns the review of its reply. */
private class DevicesPage(
    val reply: MobilePersonalUiaDevices, val content: DevicesResult.Page, private val started: Long,
) {
    fun remaining(now: Long) = remainingPersonalUiaGrant(started, reply.validForMillis, now)
    fun live() = remaining(SystemClock.elapsedRealtime()) > 0L
}

private class DevicesWindow {
    var page by mutableStateOf<DevicesPage?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    /** Position of the row that waits for a confirmation. */
    var confirm by mutableStateOf<Int?>(null)
    var notice by mutableStateOf<Int?>(null)
    /** Name for the text of a confirmed revocation. */
    var revoked by mutableStateOf<String?>(null)

    fun show(text: Int?, device: String? = null) {
        notice = text
        revoked = device
    }

    fun drop() {
        page?.reply?.review?.close()
        page = null
        confirm = null
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
    }
}

/** Shows and ends access. It never gives any. No saved state, automatic retry
 * or background refresh: after each revocation the owner reloads the list. */
@Composable
private fun PersonalUiaDevices(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<DevicesWindow?>(null) }
    // An older coordinator is noticed only on the first read.
    var unsupported by remember(access, entry.slot, entry.reference) { mutableStateOf(false) }
    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = active?.writing == true
                close()
                if (interrupted) latest.onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    fun load(window: DevicesWindow, after: String? = null) {
        if (active !== window || window.running != null || !latest.current() || !latest.idle()) return
        window.drop()
        window.show(null)
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var unused: MobilePersonalUiaDevices? = null
            try {
                val reply = access.devices(entry, after)
                unused = reply
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                if (reply == null) {
                    window.show(R.string.uia_management_unavailable)
                    return@launch
                }
                when (val status = reply.status) {
                    Status.READY -> when (val result = reply.result) {
                        is DevicesResult.Page -> {
                            val page = DevicesPage(reply, result, started)
                            if (page.live()) {
                                window.page = page
                                unused = null
                            } else {
                                window.show(R.string.uia_devices_expired)
                            }
                        }
                        DevicesResult.Changed -> window.show(R.string.uia_devices_conflict)
                        is DevicesResult.Revoked, DevicesResult.Protected, null ->
                            window.show(R.string.uia_management_unavailable)
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    Status.DENIED -> window.show(R.string.uia_devices_denied)
                    Status.UNSUPPORTED -> {
                        unsupported = true
                        window.show(R.string.uia_devices_unsupported)
                    }
                    else -> window.show(managementNotice(status, null))
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.show(R.string.uia_management_unavailable)
            } finally {
                unused?.review?.close()
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    // Sends once. Every answer ends the list, and only the owner reloads it.
    fun revoke(window: DevicesWindow, index: Int) {
        if (active !== window || window.running != null || window.confirm != index ||
            !latest.current() || !latest.idle() || !latest.canChange()) return
        val page = window.page?.takeIf { it.live() } ?: return
        val review = page.reply.review ?: return
        val row = page.content.rows.getOrNull(index)?.takeIf { it.canRevoke && !it.current } ?: return
        val name = row.devicesName()
        // The job owns the review now and closes it after the call has returned.
        window.confirm = null
        window.page = null
        window.show(null)
        window.writing = true
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var reply: MobilePersonalUiaDevices? = null
            try {
                reply = access.revokeDevice(entry, review, index.toUInt())
                ensureActive()
                if (active !== window) return@launch
                val result = reply?.result
                when (val status = reply?.status) {
                    Status.READY -> when (result) {
                        is DevicesResult.Revoked -> window.show(R.string.uia_devices_revoked, name)
                        DevicesResult.Changed -> window.show(R.string.uia_devices_conflict)
                        DevicesResult.Protected -> window.show(R.string.uia_devices_protected)
                        is DevicesResult.Page, null -> window.show(R.string.uia_devices_uncertain)
                    }
                    // These answers came before any effect.
                    Status.REFRESH_REQUIRED -> window.show(R.string.uia_devices_expired)
                    Status.DENIED -> window.show(R.string.uia_devices_denied)
                    Status.UNSUPPORTED -> {
                        unsupported = true
                        window.show(R.string.uia_devices_unsupported)
                    }
                    Status.BUSY, Status.UNAVAILABLE -> window.show(managementNotice(status, null))
                    Status.UNCONFIRMED, Status.REVOKED, Status.APPLIED, null ->
                        window.show(R.string.uia_devices_uncertain)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.show(R.string.uia_devices_uncertain)
            } finally {
                review.close()
                reply?.review?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    if (unsupported && active == null) return
    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = DevicesWindow()
            active = window
            load(window)
        }
    }) { Text(stringResource(R.string.uia_devices_title)) }
    val window = active ?: return
    if (!props.current()) return
    // A running revocation has already taken the page out of the window.
    LaunchedEffect(window, window.page) {
        val shown = window.page ?: return@LaunchedEffect
        while (window.page === shown) {
            val remaining = shown.remaining(SystemClock.elapsedRealtime())
            if (remaining == 0L) {
                window.drop()
                window.show(R.string.uia_devices_expired)
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val page = window.page?.takeIf { it.live() }
    val selected = window.confirm
    val asked = selected?.let { page?.content?.rows?.getOrNull(it) }
    fun dismiss() {
        when {
            window.writing -> Unit
            window.confirm != null -> window.confirm = null
            else -> close()
        }
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_devices_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(if (window.writing) R.string.uia_devices_working else R.string.uia_management_check))
                    return@Column
                }
                if (asked != null) {
                    Text(stringResource(
                        R.string.uia_devices_revoke_confirm, asked.devicesName(), asked.node, asked.fingerprint,
                    ))
                    if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    return@Column
                }
                window.notice?.let { notice ->
                    val device = window.revoked
                    Text(if (device == null) stringResource(notice) else stringResource(notice, device))
                }
                val enabled = props.idle()
                if (page != null) DeviceRows(
                    page, enabled,
                    onRevoke = { if (window.running == null && window.page === page) window.confirm = it },
                    onMore = { load(window, after = it) },
                )
                OutlinedButton(enabled = enabled, onClick = { load(window) }) {
                    Text(stringResource(R.string.uia_devices_reload))
                }
            }
        },
        confirmButton = {
            if (selected != null && asked != null) TextButton(
                enabled = window.running == null && props.idle() && props.canChange(),
                onClick = { revoke(window, selected) },
            ) { Text(stringResource(R.string.uia_devices_revoke_now)) }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = ::dismiss) {
                Text(stringResource(if (asked != null) R.string.directory_cancel else R.string.review_close))
            }
        },
    )
}

@Composable
private fun DeviceRows(page: DevicesPage, enabled: Boolean, onRevoke: (Int) -> Unit, onMore: (String) -> Unit) {
    Text(stringResource(R.string.uia_devices_separate))
    if (!page.content.canManage) Text(stringResource(R.string.uia_devices_read_only))
    if (page.content.rows.isEmpty()) Text(stringResource(R.string.uia_devices_empty))
    page.content.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        DeviceFacts(row)
        if (row.canRevoke && !row.current && page.reply.review != null) {
            TextButton(enabled = enabled, onClick = { onRevoke(index) }) {
                Text(stringResource(R.string.uia_devices_revoke))
            }
        }
    }
    HorizontalDivider()
    page.content.next?.let { next ->
        OutlinedButton(enabled = enabled, onClick = { onMore(next) }) {
            Text(stringResource(R.string.uia_devices_more))
        }
    }
}

/** The label is chosen freely, so the exact device ID is always shown too. */
@Composable
private fun DeviceFacts(row: MobilePersonalUiaDevice) {
    val small = MaterialTheme.typography.bodySmall
    Text(row.label ?: row.device, style = MaterialTheme.typography.titleSmall)
    if (row.current) Text(stringResource(R.string.uia_devices_current), style = MaterialTheme.typography.labelMedium)
    Text(stringResource(row.state.devicesLabel()))
    val end = row.expiresAt
    if (row.untilRevoked) {
        Text(stringResource(R.string.uia_devices_until_revoked))
    } else if (end != null && (row.state == DeviceState.ACTIVE || row.state == DeviceState.EXPIRED)) {
        Text(stringResource(R.string.uia_devices_until, personalUiaTimestamp(end)))
    }
    Text(stringResource(R.string.uia_devices_id, row.device), style = small)
    Text(stringResource(R.string.uia_devices_node, row.node), style = small)
    Text(stringResource(R.string.uia_devices_key, row.fingerprint), style = small, fontFamily = FontFamily.Monospace)
    if (row.rights.isNotEmpty()) {
        Text(stringResource(R.string.uia_devices_rights), style = MaterialTheme.typography.titleSmall)
        row.rights.forEach { Text(stringResource(it.devicesLabel())) }
    }
    val changed = row.changedAt
    Text(
        if (changed == null) stringResource(R.string.uia_devices_changed_unknown)
        else stringResource(R.string.uia_devices_changed, personalUiaTimestamp(changed)),
        style = small,
    )
}

private fun MobilePersonalUiaDevice.devicesName(): String = label?.let { "$it ($device)" } ?: device

internal fun DeviceState.devicesLabel(): Int = when (this) {
    DeviceState.MISSING -> R.string.uia_devices_state_missing
    DeviceState.ACTIVE -> R.string.uia_devices_state_active
    DeviceState.EXPIRED -> R.string.uia_devices_state_expired
    DeviceState.REVOKED -> R.string.uia_devices_state_revoked
    DeviceState.STALE -> R.string.uia_devices_state_stale
    DeviceState.DORMANT -> R.string.uia_devices_state_dormant
}

internal fun DeviceRight.devicesLabel(): Int = when (this) {
    DeviceRight.DISCOVER -> R.string.uia_cap_discover
    DeviceRight.READ_CONVERSATION -> R.string.uia_cap_read
    DeviceRight.SEND_MESSAGE -> R.string.uia_cap_send
    DeviceRight.CONFIGURE -> R.string.uia_cap_configure
    DeviceRight.OBSERVE_ACTIVITY -> R.string.uia_cap_activity
    DeviceRight.DELEGATE_TASKS -> R.string.uia_cap_delegate
    DeviceRight.READ_PERSONA_REVISION -> R.string.uia_cap_persona
    DeviceRight.MANAGE_LIFECYCLE -> R.string.uia_cap_lifecycle
    DeviceRight.CANCEL_TASKS -> R.string.uia_devices_right_cancel
    DeviceRight.STEER_TASKS -> R.string.uia_devices_right_steer
    DeviceRight.ANSWER_APPROVALS -> R.string.uia_devices_right_approvals
    DeviceRight.MANAGE_DEVICES -> R.string.uia_devices_right_manage
}
