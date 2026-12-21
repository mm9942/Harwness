package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileOnionRolloverReview

@Composable
internal fun OnionRolloverReviewDialog(
    review: MobileOnionRolloverReview,
    onDismiss: () -> Unit,
    onApprove: () -> Unit,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.onion_review_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(R.string.onion_review_details))
                Text(stringResource(R.string.onion_review_server, review.node, review.service, review.deployment, review.tenant))
                Text(stringResource(
                    R.string.onion_review_client, review.recipient, review.enrollmentRevision.toString(),
                    review.policyRevision.toString(), review.genesisGeneration.toString(),
                ))
                Text(stringResource(R.string.onion_review_high_water, review.genesisHighWater.toString()))
                Text(review.genesisLocator, fontFamily = FontFamily.Monospace)
                Text(stringResource(R.string.onion_review_authority, review.authorityId, review.authorityVersion.toString()))
                Text(review.authorityFingerprint, style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
            }
        },
        confirmButton = { TextButton(onClick = onApprove) { Text(stringResource(R.string.onion_review_accept)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.common_cancel)) } },
    )
}
