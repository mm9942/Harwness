package dev.harw.mobile

import android.os.Build
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.remember
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.ProviderRoute
import uniffi.harw_mobile_ffi.ValidationOutcome
import uniffi.harw_mobile_ffi.providerIsDirectXai

internal fun showXaiVpnHint(apiLevel: Int, outcome: ValidationOutcome, direct: Boolean, appliedBlock: Boolean) =
    apiLevel >= 29 && outcome == ValidationOutcome.UNREACHABLE && direct && appliedBlock

@Composable
internal fun XaiVpnHint(outcome: ValidationOutcome, route: ProviderRoute) {
    if (Build.VERSION.SDK_INT < 29 || outcome != ValidationOutcome.UNREACHABLE) return
    val direct = remember(route.kind, route.baseUrl) { providerIsDirectXai(route.kind, route.baseUrl) }
    val blocked by HarwVpnService.publicInternetBlocked.collectAsState()
    if (showXaiVpnHint(Build.VERSION.SDK_INT, outcome, direct, blocked)) {
        Text(stringResource(R.string.provider_xai_vpn_onion_only), style = MaterialTheme.typography.bodySmall)
    }
}
