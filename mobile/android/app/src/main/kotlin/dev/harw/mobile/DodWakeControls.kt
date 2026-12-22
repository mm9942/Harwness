package dev.harw.mobile

import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.selection.toggleable
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle

/** The only enable entry is the live node's notification settings. The
 * connection screen also allows local withdrawal when the node is offline. */
@Composable
internal fun DodWakeControls(connection: HarwConnection, scope: DodAlertScope? = null) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val state by connection.state.collectAsState()
    val registration = connection.dodWake
    val status by registration.status.collectAsState()
    val visit = DodWakeVisit.of(state)?.takeIf { it.scope == scope }
    if (scope == null && status.grant == null && status.error == null) return
    var prompt by remember(visit) { mutableStateOf<DodWakeStatus?>(null) }
    var allowed by remember { mutableStateOf(false) }
    LaunchedEffect(lifecycle, visit) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            allowed = dodWakeDeliveryAllowed(context)
            if (visit != null) registration.inspect(visit)
        }
    }

    val enabled = status.grant?.current(dodWakeNow()) == true
    val canChange = enabled || (!status.busy && allowed && visit != null && visit == status.visit && status.offer != null)
    fun resumed() = lifecycle.currentState == Lifecycle.State.RESUMED && registration.status.value === status
    Row(
        Modifier.fillMaxWidth().toggleable(enabled, enabled = canChange, role = Role.Switch) { next ->
            if (resumed()) {
                if (!next) registration.retire()
                else if (visit != null && visit == DodWakeVisit.of(connection.state.value)) prompt = status
            }
        },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.dod_overview_wake_label))
            val text = when {
                status.busy -> stringResource(R.string.dod_status_loading)
                !enabled -> stringResource(R.string.dod_wake_disabled)
                status.rotating -> stringResource(R.string.dod_overview_wake_rotating)
                status.grant?.standing == true -> stringResource(R.string.dod_wake_permanent_on)
                // An end time is absolute: dodWhenText would call the last minute before it "just now".
                else -> stringResource(
                    R.string.dod_wake_until, dodValue(status.grant?.let { dodNoticeTime(it.expires) }),
                )
            }
            Text(text, style = MaterialTheme.typography.bodySmall)
        }
        Switch(checked = enabled, enabled = canChange, onCheckedChange = null)
    }
    if (scope != null && visit == null) Text(stringResource(R.string.dod_overview_wake_unavailable))
    if (enabled && DodWakeVisit.of(state) == null) Text(stringResource(R.string.dod_overview_wake_offline))
    if (!allowed) Text(stringResource(R.string.dod_alert_muted_os), color = MaterialTheme.colorScheme.onSurfaceVariant)
    status.error?.let {
        Text(stringResource(it), Modifier.semantics { liveRegion = LiveRegionMode.Polite })
    }
    val upgrade = enabled && status.grant?.standing == false && status.offer?.standing == true
    if (upgrade || (status.offer?.standing == true && status.error == R.string.dod_wake_expired)) {
        Text(stringResource(R.string.dod_wake_permanent_once))
    }
    if (upgrade && allowed && !status.busy && visit != null && visit == status.visit) {
        TextButton(onClick = {
            if (resumed() && visit == DodWakeVisit.of(connection.state.value)) prompt = status
        }) { Text(stringResource(R.string.dod_wake_permanent_keep)) }
    }
    if (!status.busy && visit != null && (status.offer == null || status.rotating)) {
        TextButton(onClick = { if (resumed()) registration.inspect(visit) }) {
            Text(stringResource(R.string.dod_wake_check))
        }
    }
    val expected = prompt
    if (expected != null && expected === status && visit != null && canChange) {
        AlertDialog(
            onDismissRequest = { prompt = null },
            title = { Text(stringResource(R.string.dod_overview_wake_label)) },
            text = {
                val consent = if (expected.offer?.standing == true) R.string.dod_wake_permanent_consent
                else R.string.dod_wake_consent
                Text(stringResource(consent, state.profile?.serverNodeId.orEmpty()))
            },
            dismissButton = {
                TextButton(onClick = { prompt = null }) { Text(stringResource(android.R.string.cancel)) }
            },
            confirmButton = {
                TextButton(onClick = {
                    prompt = null
                    if (resumed() && visit == DodWakeVisit.of(connection.state.value) && dodWakeDeliveryAllowed(context)) {
                        registration.enable(visit, expected)
                    }
                }) { Text(stringResource(R.string.dod_wake_enable)) }
            },
        )
    }
}
