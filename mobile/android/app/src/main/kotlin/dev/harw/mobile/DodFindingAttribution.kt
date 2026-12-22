package dev.harw.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodFindingAttribution

/** A missing field is unknown. A uid of zero is root and is shown as 0. */
internal fun dodAttributionRows(known: MobileDodFindingAttribution): List<DodDetailRow> = listOf(
    DodDetailRow(R.string.dod_attribution_uid, known.uid?.toString()),
    DodDetailRow(R.string.dod_attribution_pid, known.pid?.toString()),
    DodDetailRow(R.string.dod_attribution_start, known.startBoottimeNs?.toString()),
    DodDetailRow(R.string.dod_attribution_command, known.command?.takeUnless(String::isBlank)),
    DodDetailRow(R.string.dod_status_cgroup, known.cgroupKid?.toString()),
    DodDetailRow(R.string.dod_attribution_cgroup_digest, known.cgroupDigest),
)

/** No record means the host did not check. That differs from a checked record with unknown fields. */
@Composable
internal fun DodFindingAttribution(finding: MobileDodFinding) {
    val known = finding.attribution
    if (known == null) {
        Text(stringResource(R.string.dod_attribution_missing), style = MaterialTheme.typography.bodySmall)
        return
    }
    // The finding rows have no list key. The identity keeps an open state from moving to another finding.
    var expanded by remember(finding.instance, finding.sequence, finding.id, finding.recordDigest) {
        mutableStateOf(false)
    }
    TextButton(onClick = { expanded = !expanded }) {
        DodFindingAction(if (expanded) R.string.dod_attribution_hide else R.string.dod_attribution_show, finding.id)
    }
    if (!expanded) return
    dodAttributionRows(known).forEach { DodDetailText(it) }
    Text(stringResource(R.string.dod_attribution_note), style = MaterialTheme.typography.bodySmall)
}
