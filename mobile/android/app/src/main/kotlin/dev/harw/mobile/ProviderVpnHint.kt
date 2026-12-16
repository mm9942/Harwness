package dev.harw.mobile

import android.os.Build
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.ui.res.stringResource
import java.net.URI
import uniffi.harw_mobile_ffi.ValidationOutcome

internal fun isPublicXaiEndpoint(baseUrl: String): Boolean {
    val uri = runCatching { URI(baseUrl.trim()) }.getOrNull() ?: return false
    return uri.scheme.equals("https", ignoreCase = true) &&
        uri.host.equals("api.x.ai", ignoreCase = true) &&
        (uri.port == -1 || uri.port == 443) &&
        uri.rawPath?.trimEnd('/') == "/v1" &&
        uri.rawUserInfo == null && uri.rawQuery == null && uri.rawFragment == null
}

@Composable
internal fun XaiVpnHint(outcome: ValidationOutcome, baseUrl: String) {
    if (Build.VERSION.SDK_INT < 29) return
    if (outcome != ValidationOutcome.UNREACHABLE || !isPublicXaiEndpoint(baseUrl)) return
    val blocked by HarwVpnService.publicInternetBlocked.collectAsState()
    if (blocked) {
        Text(stringResource(R.string.provider_xai_vpn_onion_only), style = MaterialTheme.typography.bodySmall)
    }
}
