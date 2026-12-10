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
        title = { Text("Onion-Rotationsschlüssel bestätigen") },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text("Vergleiche den Fingerabdruck mit einer unabhängig erhaltenen Angabe deines Server-Betreibers. Nach der Bestätigung verwendet dieses Profil ausschließlich Onion-Verbindungen.")
                Text("Server ${review.node}\nDienst ${review.service}\nInstallation ${review.deployment}\nMandant ${review.tenant}")
                Text("Gerät ${review.recipient}\nAnmeldestand ${review.enrollmentRevision}\nRegelstand ${review.policyRevision}")
                Text(review.genesisLocator, fontFamily = FontFamily.Monospace)
                Text("Schlüssel ${review.authorityId}, Version ${review.authorityVersion}")
                Text(review.authorityFingerprint, style = MaterialTheme.typography.bodyMedium, fontFamily = FontFamily.Monospace)
            }
        },
        confirmButton = { TextButton(onClick = onApprove) { Text("Schlüssel bestätigen") } },
        dismissButton = { TextButton(onClick = onDismiss) { Text("Abbrechen") } },
    )
}
