package dev.harw.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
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
internal fun DodFindingAttribution(known: MobileDodFindingAttribution?) {
    if (known == null) {
        Text(stringResource(R.string.dod_attribution_missing), style = MaterialTheme.typography.bodySmall)
        return
    }
    dodAttributionRows(known.copy(command = known.visibleCommand())).forEach { DodDetailText(it) }
    Text(stringResource(R.string.dod_attribution_note), style = MaterialTheme.typography.bodySmall)
}
