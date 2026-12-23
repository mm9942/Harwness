package dev.harw.mobile

import androidx.compose.foundation.ScrollState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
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
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalViewConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference

@Composable
internal fun PersonalUiaCycleAction(
    connection: HarwConnection,
    source: PersonalUiaSource,
    entry: PersonalUiaEntry,
    access: PersonalUiaAccess,
    review: PersonalUiaCycle,
    idle: () -> Boolean,
    currentVisit: () -> Boolean,
    onProtect: () -> Unit,
) {
    val receipt = entry.completedReceipt ?: return
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val scope = rememberCoroutineScope()
    fun current(activity: MobilePersonalUiaActivityReference?): Boolean {
        val selected = connection.personalUiaSelections.value.selected ?: return false
        return lifecycle.currentState == Lifecycle.State.RESUMED && currentVisit() &&
            review.owns(selected.completedReceipt) && selected.activity === activity &&
            connection.personalUiaReceipts.value.isEmpty() && connection.personalUiaWorkExportCurrent(source, entry) &&
            access.presentation() != null
    }
    DisposableEffect(connection, source, access, entry.slot, review) {
        onDispose { if (review.busy) review.close() }
    }

    if (review.available && access.canPreviewCycle(receipt.handle)) {
        OutlinedButton(enabled = idle(), onClick = {
            if (idle() && current(entry.activity) && access.canPreviewCycle(receipt.handle)) {
                onProtect()
                scope.launch(start = CoroutineStart.UNDISPATCHED) {
                    review.preview(entry.activity, { current(entry.activity) }) { access.previewCycle(receipt.handle) }
                }
            }
        }) { Text(stringResource(R.string.personal_uia_cycle_preview)) }
    }
    if (review.selected == null || review.selected === entry.activity) {
        review.notice?.let { Text(stringResource(it)) }
    }
    val offer = review.offer ?: return
    val request = review.request ?: return
    val valid = review.reviewing(entry.activity) && current(entry.activity)
    LaunchedEffect(offer, valid) {
        if (valid) delay(offer.remainingMillis())
        review.dismiss(offer, expired = valid)
    }
    if (valid) {
        PersonalUiaCycleDialog(
            request, offer, onDismiss = { review.dismiss(offer) },
            onStart = {
                scope.launch(start = CoroutineStart.UNDISPATCHED) {
                    review.start(
                        offer, ::current,
                        save = { activity, document -> connection.savePersonalUiaCycle(source, entry, activity, document) },
                        confirm = access::startCycle,
                    )
                }
            },
        )
    }
}

@Composable
private fun PersonalUiaCycleDialog(
    request: String,
    offer: PersonalUiaCycleOffer<*>,
    onDismiss: () -> Unit,
    onStart: () -> Unit,
) {
    // A second tap intended for Preview must never be treated as confirmation.
    val doubleTapMillis = LocalViewConfiguration.current.doubleTapTimeoutMillis
    var ready by remember(offer) { mutableStateOf(false) }
    LaunchedEffect(offer) {
        delay(doubleTapMillis)
        ready = true
    }
    val formatter = DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.LONG)
        .withLocale(LocalConfiguration.current.locales[0]).withZone(ZoneId.systemDefault())
    fun time(value: String) = formatter.format(Instant.parse(value))
    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.personal_uia_cycle_title)) },
        text = {
            Column(
                Modifier.verticalScroll(remember(offer) { ScrollState(0) }),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text(stringResource(R.string.personal_uia_cycle_request), style = MaterialTheme.typography.labelLarge)
                Surface(color = MaterialTheme.colorScheme.surfaceVariant, shape = MaterialTheme.shapes.small) {
                    Text(request, Modifier.fillMaxWidth().padding(10.dp), style = MaterialTheme.typography.bodyMedium)
                }
                Text(stringResource(R.string.personal_uia_cycle_scope))
                Text(stringResource(
                    R.string.personal_uia_cycle_limits, offer.readTargets.toString(),
                    offer.checks.toString(), offer.tokenBudget.toString(),
                ))
                Text(stringResource(R.string.personal_uia_cycle_dates, time(offer.dueAt), time(offer.expiresAt)))
                Text(stringResource(R.string.personal_uia_cycle_deadline, time(offer.validUntil)))
                OutlinedButton(enabled = ready, onClick = onStart) { Text(stringResource(R.string.personal_uia_cycle_start)) }
            }
        },
        confirmButton = {
            TextButton(onClick = onDismiss) { Text(stringResource(R.string.personal_uia_cycle_cancel)) }
        },
    )
}
