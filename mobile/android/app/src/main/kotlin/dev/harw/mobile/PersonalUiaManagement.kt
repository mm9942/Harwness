package dev.harw.mobile

import android.os.SystemClock

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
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
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobilePersonalUiaCapability as Capability
import uniffi.harw_mobile_ffi.MobilePersonalUiaLifecycle
import uniffi.harw_mobile_ffi.MobilePersonalUiaPermissions
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetup
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal fun managementNotice(status: Status, pause: Boolean?): Int = when (status) {
    Status.APPLIED -> when (pause) {
        true -> R.string.uia_paused_confirmed
        false -> R.string.uia_resumed_confirmed
        null -> R.string.uia_management_unconfirmed
    }
    Status.UNAVAILABLE -> R.string.uia_management_unavailable
    Status.UNCONFIRMED -> R.string.uia_management_unconfirmed
    Status.UNSUPPORTED -> R.string.uia_management_unsupported
    Status.DENIED -> R.string.uia_management_denied
    Status.READY -> R.string.uia_management_title
    else -> personalSettingsNotice(status)
}

internal fun permissionLabel(capability: Capability) = when (capability) {
    Capability.DISCOVER -> R.string.uia_cap_discover
    Capability.READ_CONVERSATION -> R.string.uia_cap_read
    Capability.SEND_MESSAGE -> R.string.uia_cap_send
    Capability.CONFIGURE -> R.string.uia_cap_configure
    Capability.OBSERVE_ACTIVITY -> R.string.uia_cap_activity
    Capability.DELEGATE_TASKS -> R.string.uia_cap_delegate
    Capability.READ_PERSONA_REVISION -> R.string.uia_cap_persona
    Capability.MANAGE_LIFECYCLE -> R.string.uia_cap_lifecycle
}

private enum class ManagementPage { Permissions, Lifecycle, Setup }

private class ManagementRead(val page: ManagementPage) {
    val started = SystemClock.elapsedRealtime()
    var running by mutableStateOf<Job?>(null)
    var permissions by mutableStateOf<MobilePersonalUiaPermissions?>(null)
    var control by mutableStateOf<MobilePersonalUiaLifecycle?>(null)
    var setup by mutableStateOf<MobilePersonalUiaSetup?>(null)
    var status by mutableStateOf<Status?>(null)
    fun release() {
        control?.review?.close()
        control = null
        permissions = null
        setup = null
    }
    fun close() {
        running?.cancel()
        running = null
        release()
    }
}

/** Permissions describe what was effective at read time. A lifecycle change
 * always obtains a separate live owner review, even for an offline UIA. */
@Composable
internal fun PersonalUiaManagement(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, name: String, coordinator: String,
    current: () -> Boolean, idle: () -> Boolean, canChange: () -> Boolean,
    onProtect: () -> Unit, onRetire: (Int) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var reading by remember(access, entry.slot, entry.reference) { mutableStateOf<ManagementRead?>(null) }
    fun close() {
        reading?.close()
        reading = null
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) close()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    fun open(page: ManagementPage) {
        if (reading != null || !idle() || !current()) return
        onProtect()
        val pending = ManagementRead(page)
        reading = pending
        pending.running = jobs.launch(start = CoroutineStart.LAZY) {
            var review: MobilePersonalUiaLifecycle? = null
            try {
                val grants = if (page == ManagementPage.Permissions) access.permissions(entry) else null
                if (page == ManagementPage.Lifecycle) review = access.lifecycle(entry)
                val setup = if (page == ManagementPage.Setup) access.setup(entry) else null
                ensureActive()
                if (reading !== pending || !current()) return@launch
                val result = review?.status ?: grants?.status ?: setup?.status ?: Status.UNAVAILABLE
                if (personalSettingsRetire(result)) {
                    onRetire(managementNotice(result, null))
                    return@launch
                }
                if (result == Status.READY) {
                    val complete = when (page) {
                        ManagementPage.Lifecycle -> review?.review != null && review.paused != null && review.grantRevision != null
                        ManagementPage.Permissions -> grants?.grantRevision != null && grants.capabilities.isNotEmpty()
                        ManagementPage.Setup -> setup?.grantRevision != null && setup.checkedAt != null && setup.expiresAt != null
                    }
                    if (!complete) {
                        pending.status = Status.UNAVAILABLE
                        return@launch
                    }
                    pending.setup = setup
                    pending.permissions = grants
                    pending.control = review
                    review = null
                }
                pending.status = result
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                pending.status = Status.UNAVAILABLE
            } finally {
                review?.review?.close()
                pending.running = null
            }
        }
        pending.running?.start()
    }
    OutlinedButton(enabled = idle() && reading == null, onClick = { open(ManagementPage.Permissions) }) {
        Text(stringResource(R.string.uia_permissions))
    }
    OutlinedButton(enabled = idle() && reading == null, onClick = { open(ManagementPage.Lifecycle) }) {
        Text(stringResource(R.string.uia_management_title))
    }
    OutlinedButton(enabled = idle() && reading == null, onClick = { open(ManagementPage.Setup) }) {
        Text(stringResource(R.string.uia_setup))
    }
    val pending = reading ?: return
    if (!current()) return
    val control = pending.control
    val pause = control?.paused?.not()
    val review = control?.review
    val writing = control != null && pending.running != null
    AlertDialog(
        onDismissRequest = { if (!writing) close() },
        title = { Text(name) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(R.string.personal_uia_settings_coordinator, coordinator))
                val status = pending.status
                when {
                    status == null -> Text(stringResource(R.string.uia_management_check))
                    status != Status.READY -> Text(stringResource(managementNotice(status, pause)))
                    pending.page == ManagementPage.Setup -> pending.setup?.let { PersonalUiaSetup(it, pending.started) }
                    pending.page == ManagementPage.Lifecycle && control != null && pause != null -> {
                        Text(stringResource(R.string.uia_permission_revision, control.grantRevision.toString()))
                        Text(stringResource(R.string.personal_uia_settings_revision, control.configRevision.toString()))
                        Text(stringResource(if (pause) R.string.uia_review_pause else R.string.uia_review_resume))
                        if (!canChange()) Text(stringResource(R.string.uia_management_pending))
                    }
                    else -> pending.permissions?.let { grants ->
                        Text(stringResource(R.string.uia_permission_revision, grants.grantRevision.toString()))
                        Text(stringResource(R.string.uia_permissions_detail), style = MaterialTheme.typography.bodySmall)
                        val expires = grants.expiresAt
                        val now = SystemClock.elapsedRealtime()
                        val remaining = remainingPersonalUiaGrant(pending.started, grants.validForMillis, now)
                        var elapsed by remember(grants) { mutableStateOf(false) }
                        LaunchedEffect(grants) {
                            delay(remainingPersonalUiaGrant(pending.started, grants.validForMillis, SystemClock.elapsedRealtime()))
                            elapsed = true
                        }
                        if (remaining <= 0L || elapsed || expires == null) {
                            Text(stringResource(R.string.uia_grant_expired))
                        } else {
                            Text(stringResource(R.string.uia_grant_until, personalUiaTimestamp(expires)))
                            grants.capabilities.forEach { Text(stringResource(permissionLabel(it))) }
                        }
                    }
                }
            }
        },
        confirmButton = {
            if (review != null && pause != null) TextButton(
                enabled = !writing && canChange() && idle(),
                onClick = {
                    if (reading === pending && pending.running == null && pending.control === control &&
                        idle() && canChange() && current()
                    ) {
                        pending.running = jobs.launch(start = CoroutineStart.LAZY) {
                            val result = try {
                                access.applyLifecycle(entry, review, pause)
                            } catch (cancelled: CancellationException) {
                                throw cancelled
                            } catch (_: Exception) {
                                Status.UNCONFIRMED
                            } finally {
                                pending.release()
                                pending.running = null
                            }
                            ensureActive()
                            if (reading === pending && current()) {
                                pending.status = result
                                if (personalSettingsRetire(result)) onRetire(managementNotice(result, pause))
                            }
                        }
                        pending.running?.start()
                    }
                },
            ) { Text(stringResource(if (pause) R.string.uia_pause else R.string.uia_resume)) }
        },
        dismissButton = {
            TextButton(enabled = !writing, onClick = ::close) { Text(stringResource(R.string.directory_cancel)) }
        },
    )
}
