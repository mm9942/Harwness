package dev.harw.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSensorDetail
import uniffi.harw_mobile_ffi.MobileDodSensorTransition

/** One labelled value. Without a value or a translation it is shown as unknown. */
internal data class DodDetailRow(val label: Int, val value: String? = null, val valueLabel: Int? = null)

@Composable
internal fun DodDetailText(row: DodDetailRow) {
    Text(
        stringResource(row.label, row.valueLabel?.let { stringResource(it) } ?: dodValue(row.value)),
        style = MaterialTheme.typography.bodySmall,
    )
}

/** A key from a newer host has no translation and stays visible as its raw text. */
internal fun dodSensorFamilyLabel(key: String?): Int? = when (key) {
    "cpu" -> R.string.dod_detail_family_cpu
    "memory" -> R.string.dod_detail_family_memory
    "thermal" -> R.string.dod_detail_family_thermal
    "gpu" -> R.string.dod_detail_family_gpu
    "block_io" -> R.string.dod_detail_family_block_io
    "process_cgroup" -> R.string.dod_detail_family_process_cgroup
    "network" -> R.string.dod_detail_family_network
    "integrity" -> R.string.dod_detail_family_integrity
    "container" -> R.string.dod_detail_family_container
    "advisory" -> R.string.dod_detail_family_advisory
    "probe" -> R.string.dod_detail_family_probe
    "sandbox" -> R.string.dod_detail_family_sandbox
    "unknown" -> R.string.dod_health_family_other
    else -> null
}

internal fun dodSensorProvenanceLabel(key: String?): Int? = when (key) {
    "procfs" -> R.string.dod_detail_source_procfs
    "sysfs" -> R.string.dod_detail_source_sysfs
    "cgroupfs" -> R.string.dod_detail_source_cgroupfs
    "local_files" -> R.string.dod_detail_source_local_files
    "probe_ipc" -> R.string.dod_detail_source_probe_ipc
    "unknown" -> R.string.dod_status_unknown
    else -> null
}

/** The Sentinel omits a drop count it cannot assign to one sensor. That stays unknown, never zero. */
internal fun dodSensorDetailRows(detail: MobileDodSensorDetail): List<DodDetailRow> = listOf(
    DodDetailRow(R.string.dod_detail_family, detail.family, dodSensorFamilyLabel(detail.family)),
    DodDetailRow(R.string.dod_detail_capability, detail.capability?.takeUnless(String::isBlank)),
    DodDetailRow(R.string.dod_detail_configured, valueLabel = when (detail.configured) {
        true -> R.string.dod_live_yes
        false -> R.string.dod_live_no
        null -> R.string.dod_status_unknown
    }),
    DodDetailRow(R.string.dod_detail_provenance, detail.provenance, dodSensorProvenanceLabel(detail.provenance)),
    DodDetailRow(R.string.dod_detail_last_poll, dodInstant(detail.lastPollUnix)),
    DodDetailRow(R.string.dod_detail_dropped, detail.dropped?.toString()),
)

/** The host sends the oldest change first. The newest is shown first. */
internal fun dodSensorHistory(detail: MobileDodSensorDetail): List<MobileDodSensorTransition>? =
    detail.history?.asReversed()

/** Everything the card says in plain words, as the server reported it. */
@Composable
internal fun DodSensorDetail(sensor: MobileDodSensor) {
    DodTechnicalDetails("sensor:" + sensor.id) {
        DodDetailText(DodDetailRow(R.string.dod_sensors_id, sensor.id))
        DodDetailText(DodDetailRow(R.string.dod_sensors_raw_state, sensor.state))
        sensor.reason?.takeUnless(String::isBlank)?.let { DodDetailText(DodDetailRow(R.string.dod_sensors_raw_reason, it)) }
        Text(
            stringResource(R.string.dod_status_readings, dodValue(sensor.readings), dodValue(sensor.errors)),
            style = MaterialTheme.typography.bodySmall,
        )
        Text(
            stringResource(R.string.dod_status_last_reading, dodTime(sensor.lastOkUnix)),
            style = MaterialTheme.typography.bodySmall,
        )
        val detail = sensor.detail
        if (detail == null) {
            Text(stringResource(R.string.dod_detail_missing), style = MaterialTheme.typography.bodySmall)
        } else {
            dodSensorDetailRows(detail).forEach { DodDetailText(it) }
            DodSensorHistory(dodSensorHistory(detail))
        }
    }
}

@Composable
private fun DodSensorHistory(history: List<MobileDodSensorTransition>?) {
    if (history.isNullOrEmpty()) {
        val label = if (history == null) R.string.dod_detail_history_unknown else R.string.dod_detail_history_empty
        Text(stringResource(label), style = MaterialTheme.typography.bodySmall)
    } else {
        Text(stringResource(R.string.dod_detail_history), style = MaterialTheme.typography.titleSmall)
        history.forEach { row ->
            Text(
                stringResource(R.string.dod_status_sensor_age, dodTime(row.atUnix), dodStatus(row.state)),
                style = MaterialTheme.typography.bodySmall,
            )
            row.reason?.takeUnless { row.state == "not_present" }?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        }
    }
}
