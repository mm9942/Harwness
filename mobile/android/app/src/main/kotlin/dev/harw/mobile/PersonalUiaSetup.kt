package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetup
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupHealth
import uniffi.harw_mobile_ffi.MobilePersonalUiaSetupProposal

@Composable
internal fun personalUiaTimestamp(value: String): String {
    val formatter = DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.LONG)
        .withLocale(LocalConfiguration.current.locales[0]).withZone(ZoneId.systemDefault())
    return runCatching { formatter.format(Instant.parse(value)) }.getOrDefault(value)
}

internal fun MobilePersonalUiaSetupHealth.observations() = listOf(
    R.string.uia_setup_config to localConfigurationValid,
    R.string.uia_setup_auth to authFilePrivate,
    R.string.uia_setup_storage to localStorageReady,
    R.string.uia_setup_model to configuredModelAvailable,
    R.string.uia_setup_assistant to configuredUiaInstalled,
)

internal fun MobilePersonalUiaSetupProposal.effects() = listOf(
    R.string.uia_setup_proposal_replaces to replacesSelection,
    R.string.uia_setup_proposal_context to personalContextOnNextStart,
)

@Composable
private fun ProfileSelectionProposal(value: MobilePersonalUiaSetupProposal) {
    Text(stringResource(R.string.uia_setup_proposal_title), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.personal_uia_settings_revision, value.configRevision.toString()))
    value.effects().forEach { (label, enabled) ->
        Text(stringResource(if (enabled) R.string.uia_setup_yes else R.string.uia_setup_no, stringResource(label)))
    }
    Text(stringResource(R.string.uia_setup_proposal_operator), style = MaterialTheme.typography.bodySmall)
    // Keep the command template and the two display values separate.
    Text(stringResource(R.string.uia_setup_proposal_plan), fontFamily = FontFamily.Monospace)
    Text(stringResource(R.string.uia_setup_proposal_definition, value.definitionId), fontFamily = FontFamily.Monospace)
    Text(stringResource(R.string.uia_setup_proposal_reference, value.reviewKey), fontFamily = FontFamily.Monospace)
}

/** Foreground single-use view. The enclosing dialog releases the whole
 * projection on pause or selection change. No continuous health assumption. */
@Composable
internal fun PersonalUiaSetup(value: MobilePersonalUiaSetup, requestedAt: Long) {
    val expires = value.expiresAt ?: return
    val checked = value.checkedAt ?: return
    var expired by remember(value) { mutableStateOf(false) }
    fun remaining() = remainingPersonalUiaGrant(requestedAt, value.validForMillis, SystemClock.elapsedRealtime())
    LaunchedEffect(value, requestedAt) {
        delay(remaining())
        expired = true
    }
    if (expired || remaining() <= 0L) {
        Text(stringResource(R.string.uia_grant_expired))
        return
    }
    Text(stringResource(R.string.uia_setup_checked, personalUiaTimestamp(checked)))
    Text(stringResource(R.string.uia_permission_revision, value.grantRevision.toString()))
    Text(
        if (personalUiaGrantPermanent(expires)) stringResource(R.string.uia_grant_permanent)
        else stringResource(R.string.uia_grant_until, personalUiaTimestamp(expires)),
    )
    val handedOff = value.handedOffAt
    if (handedOff == null) {
        Text(stringResource(R.string.uia_setup_empty))
        return
    }
    Text(stringResource(R.string.uia_setup_handoff, personalUiaTimestamp(handedOff)))
    value.proposal?.let { ProfileSelectionProposal(it) }
    val health = value.health
    if (health == null) {
        Text(stringResource(R.string.uia_setup_no_health))
        return
    }
    Text(stringResource(R.string.uia_setup_snapshot, personalUiaTimestamp(health.observedAt)),
        style = MaterialTheme.typography.titleSmall)
    health.observations().forEach { (label, available) ->
        Text(stringResource(if (available) R.string.uia_setup_yes else R.string.uia_setup_no, stringResource(label)))
    }
    Text(stringResource(R.string.uia_setup_boundary), style = MaterialTheme.typography.bodySmall)
}
