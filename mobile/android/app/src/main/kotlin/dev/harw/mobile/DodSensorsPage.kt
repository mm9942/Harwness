package dev.harw.mobile

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileDodSensor

/** Plan order. A family without its own label follows, and a sensor without a reported family comes last. */
private val dodSensorGroupOrder = listOf(
    R.string.dod_detail_family_cpu, R.string.dod_detail_family_memory, R.string.dod_detail_family_thermal,
    R.string.dod_detail_family_gpu, R.string.dod_detail_family_block_io, R.string.dod_detail_family_process_cgroup,
    R.string.dod_detail_family_network, R.string.dod_detail_family_integrity, R.string.dod_detail_family_container,
    R.string.dod_detail_family_advisory, R.string.dod_detail_family_probe, R.string.dod_detail_family_sandbox,
    R.string.dod_health_family_other, R.string.dod_health_family_unknown,
)

/** The host sends "unknown" for a family code it does not know. No family at all means nobody reported one. */
internal fun dodSensorGroupLabel(family: String?): Int = when (family) {
    null -> R.string.dod_health_family_unknown
    "unknown" -> R.string.dod_health_family_other
    else -> dodSensorFamilyLabel(family) ?: R.string.dod_health_family_other
}

internal fun dodSensorGroups(sensors: List<MobileDodSensor>): List<Pair<Int, List<MobileDodSensor>>> =
    sensors.groupBy { dodSensorGroupLabel(it.detail?.family) }.toList()
        .sortedBy { (label, _) -> dodSensorGroupOrder.indexOf(label) }

internal fun LazyListScope.dodSensorsPage(
    page: DodPageContext, focus: DodCoverageTarget?, onFindings: (String) -> Unit,
) {
    val snapshot = page.snapshot
    val selected = focus as? DodCoverageTarget.Sensor
    val active = snapshot.sensors.singleOrNull { it == selected?.row }
    if (active != null) item(key = active.id) {
        DodSensorCard(active, snapshot.healthStale, snapshot.source == "system", onFindings)
    } else if (selected != null && selected.row == null) item {
        DodCard { Text(stringResource(R.string.dod_inventory_missing, selected.id), color = MaterialTheme.colorScheme.error) }
    }
    if (focus is DodCoverageTarget.Drops) snapshot.probes?.let { probes ->
        item { DodCard {
            DodHeading(stringResource(R.string.dod_status_ipc))
            Text(stringResource(R.string.dod_status_events, dodValue(probes.events), dodValue(probes.dropped)))
        } }
    }
    item { DodCard {
        DodHeading(stringResource(R.string.dod_status_coverage))
        val coverage = snapshot.coverage.takeIf { snapshot.healthStale == false }
        Text(stringResource(R.string.dod_status_filesystem, dodStatus(coverage?.filesystem)))
        Text(stringResource(R.string.dod_status_advisory, dodStatus(coverage?.advisoryDb)))
        Text(stringResource(R.string.dod_status_docker, dodStatus(coverage?.dockerCgroupfs)))
        Text(stringResource(R.string.dod_status_listener, dodStatus(coverage?.ipcListener)))
        Text(stringResource(R.string.dod_status_sandbox, dodStatus(coverage?.landlock)))
        if (coverage?.requestedAbi != null || coverage?.effectiveAbi != null) {
            Text(stringResource(
                R.string.dod_status_abi, dodValue(coverage.requestedAbi), dodValue(coverage.effectiveAbi),
            ))
        }
    } }
    if (snapshot.sensorsTruncated) item { DodCard { Text(stringResource(R.string.dod_status_sensor_limit)) } }
    if (snapshot.sensors.isEmpty()) item { DodCard { Text(stringResource(R.string.dod_status_no_sensors, dodStatus(snapshot.health))) } }
    val inventory = dodSensorInventory(
        snapshot.source, snapshot.health, snapshot.healthStale, snapshot.sensorsTruncated,
        snapshot.expectedSensors, snapshot.sensors,
    )
    // The focused missing sensor already has its own card above.
    val missing = inventory?.missing.orEmpty().filterNot { selected?.row == null && it == selected?.id }
    if (inventory == null) item { DodCard { Text(stringResource(R.string.dod_health_expected_unknown)) } }
    else if (missing.isNotEmpty()) item { DodCard {
        missing.forEach { Text(stringResource(R.string.dod_inventory_missing, it), color = MaterialTheme.colorScheme.error) }
    } }
    dodSensorGroups(snapshot.sensors.filterNot { it == active }).forEach { (label, rows) ->
        item { Box(Modifier.padding(horizontal = 16.dp)) { DodHeading(stringResource(label)) } }
        items(rows, key = { it.id }) { sensor ->
            DodSensorCard(sensor, snapshot.healthStale, snapshot.source == "system", onFindings)
        }
    }
}

@Composable
private fun DodSensorCard(sensor: MobileDodSensor, stale: Boolean?, verified: Boolean, onFindings: (String) -> Unit) {
    if (sensor.state == "not_present") {
        val name = dodSensorFamilyLabel(sensor.detail?.family)?.let { stringResource(it) } ?: sensor.id
        val text = if (sensor.reason == "virtual_machine") R.string.dod_sensor_not_present_virtual else R.string.dod_sensor_not_present
        DodCard {
            Text(stringResource(text, name), color = MaterialTheme.colorScheme.onSurfaceVariant)
            if (stale != false) {
                Text(
                    stringResource(if (stale == true) R.string.dod_health_stale else R.string.dod_health_age_unknown),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
        return
    }
    DodCard {
        DodHeading(sensor.id)
        val state = when (stale) {
            true -> stringResource(R.string.dod_health_stale)
            null -> stringResource(R.string.dod_health_age_unknown)
            false -> null
        }
        val status = dodStatus(sensor.state)
        Text(if (state == null) status else stringResource(R.string.dod_status_sensor_age, status, state),
            color = if (stale != false || sensor.state != "bound") MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface)
        Text(stringResource(R.string.dod_status_readings, dodValue(sensor.readings), dodValue(sensor.errors)))
        Text(stringResource(R.string.dod_status_last_reading, dodTime(sensor.lastOkUnix)))
        sensor.reason?.let { Text(it) }
        DodSensorDetail(sensor)
        if (verified) TextButton(onClick = { onFindings(sensor.id) }) {
            Text(stringResource(R.string.dod_sensor_findings, sensor.id))
        }
    }
}
