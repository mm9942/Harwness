package dev.harw.mobile

import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSnapshot

/** Plan order. A family without its own label follows, and a sensor without a reported family comes last. */
private val dodSensorFamilyOrder = listOf(
    R.string.dod_detail_family_cpu, R.string.dod_detail_family_memory, R.string.dod_detail_family_thermal,
    R.string.dod_detail_family_gpu, R.string.dod_detail_family_block_io, R.string.dod_detail_family_process_cgroup,
    R.string.dod_detail_family_network, R.string.dod_detail_family_integrity, R.string.dod_detail_family_container,
    R.string.dod_detail_family_advisory, R.string.dod_detail_family_probe, R.string.dod_detail_family_sandbox,
    R.string.dod_health_family_other, R.string.dod_health_family_unknown,
)

/** The host sends "unknown" for a family code it does not know. No family at all means nobody reported one. */
internal fun dodSensorFamilyTitle(family: String?): Int = when (family) {
    null -> R.string.dod_health_family_unknown
    "unknown" -> R.string.dod_health_family_other
    else -> dodSensorFamilyLabel(family) ?: R.string.dod_health_family_other
}

/** Groups without a sensor are left out. The order of the report is kept inside a family. */
internal fun dodSensorSections(sensors: List<MobileDodSensor>): List<Pair<DodSensorGroup, List<MobileDodSensor>>> =
    DodSensorGroup.entries.map { group ->
        group to sensors.filter { dodSensorGroup(it) == group }
            .sortedBy { dodSensorFamilyOrder.indexOf(dodSensorFamilyTitle(it.detail?.family)) }
    }.filter { (_, rows) -> rows.isNotEmpty() }

/** Red needs a current report and a sensor that is known to be expected here. Everything less certain is amber. */
internal fun dodSensorTone(sensor: MobileDodSensor, stale: Boolean?, expected: Set<String>): DodTone =
    when (dodSensorGroup(sensor)) {
        DodSensorGroup.NotAvailable, DodSensorGroup.NotConfigured -> DodTone.Neutral
        DodSensorGroup.Working -> if (stale == false) DodTone.Good else DodTone.Neutral
        DodSensorGroup.NeedsAttention -> {
            val required = sensor.detail?.configured == true || sensor.id in expected
            if (stale == false && sensor.state == "degraded" && required) DodTone.Action else DodTone.Attention
        }
    }

internal fun dodSensorStateText(sensor: MobileDodSensor): Int = when (dodSensorGroup(sensor)) {
    DodSensorGroup.NotAvailable -> R.string.dod_sensors_group_not_available
    DodSensorGroup.NotConfigured -> R.string.dod_sensors_group_not_configured
    DodSensorGroup.Working -> R.string.dod_look_tone_good
    DodSensorGroup.NeedsAttention -> when (sensor.state) {
        "retrying" -> R.string.dod_sensors_state_retrying
        "degraded" -> R.string.dod_sensors_state_degraded
        else -> R.string.dod_sensors_state_unknown
    }
}

/** Why the sensor is in this state. A reason code this app does not know stays visible in the technical details. */
internal fun dodSensorExplanation(sensor: MobileDodSensor): Int? = when (dodSensorGroup(sensor)) {
    DodSensorGroup.NotAvailable ->
        if (sensor.reason == "virtual_machine") R.string.dod_look_reason_virtual_machine else R.string.dod_sensors_absent
    DodSensorGroup.NotConfigured -> R.string.dod_sensors_not_configured
    DodSensorGroup.Working -> if (sensor.coverageFault()) R.string.dod_sensors_counts_missing else null
    DodSensorGroup.NeedsAttention -> dodReasonText(sensor.reason) ?: when {
        sensor.state == "retrying" -> R.string.dod_sensors_retrying
        sensor.reason.isNullOrBlank() -> R.string.dod_sensors_reason_missing
        else -> R.string.dod_sensors_reason_unknown
    }
}

/** Plain name and purpose. Only with [exact] the name alone identifies one sensor. */
internal data class DodSensorText(val name: Int, val watches: Int, val exact: Boolean)

/** The fixed ids of the Sentinel come first, then the family. Null for a sensor this app does not know. */
internal fun dodSensorText(id: String, family: String?): DodSensorText? = when (id) {
    "cpu-0" -> DodSensorText(R.string.dod_detail_family_cpu, R.string.dod_sensors_watches_cpu, true)
    "memory-0" -> DodSensorText(R.string.dod_detail_family_memory, R.string.dod_sensors_watches_memory, true)
    "thermal-0" -> DodSensorText(R.string.dod_detail_family_thermal, R.string.dod_sensors_watches_thermal, true)
    "gpu-0" -> DodSensorText(R.string.dod_detail_family_gpu, R.string.dod_sensors_watches_gpu, true)
    "blockio-0" -> DodSensorText(R.string.dod_sensors_name_drives, R.string.dod_sensors_watches_drives, true)
    "cgroup-0" -> DodSensorText(R.string.dod_sensors_name_programs, R.string.dod_sensors_watches_programs, true)
    "listener-0" -> DodSensorText(R.string.dod_sensors_name_ports, R.string.dod_sensors_watches_ports, true)
    "netcounters-0" -> DodSensorText(R.string.dod_sensors_name_traffic, R.string.dod_sensors_watches_traffic, true)
    "workspace-drift-0" -> DodSensorText(R.string.dod_sensors_name_project, R.string.dod_sensors_watches_project, true)
    "scanreport-0" -> DodSensorText(R.string.dod_sensors_name_scans, R.string.dod_sensors_watches_scans, true)
    "advisory-0" -> DodSensorText(R.string.dod_detail_family_advisory, R.string.dod_sensors_watches_advisory, true)
    "audit-auth-ipc" -> DodSensorText(R.string.dod_sensors_name_logins, R.string.dod_sensors_watches_logins, true)
    else -> dodSensorFamilyText(family)
}

private fun dodSensorFamilyText(family: String?): DodSensorText? = when (family) {
    "cpu" -> DodSensorText(R.string.dod_detail_family_cpu, R.string.dod_sensors_watches_cpu, false)
    "memory" -> DodSensorText(R.string.dod_detail_family_memory, R.string.dod_sensors_watches_memory, false)
    "thermal" -> DodSensorText(R.string.dod_detail_family_thermal, R.string.dod_sensors_watches_thermal, false)
    "gpu" -> DodSensorText(R.string.dod_detail_family_gpu, R.string.dod_sensors_watches_gpu, false)
    "block_io" -> DodSensorText(R.string.dod_sensors_name_drives, R.string.dod_sensors_watches_drives, false)
    "process_cgroup" -> DodSensorText(R.string.dod_sensors_name_programs, R.string.dod_sensors_watches_programs, false)
    "network" -> DodSensorText(R.string.dod_detail_family_network, R.string.dod_sensors_watches_network, false)
    "integrity" -> DodSensorText(R.string.dod_sensors_name_changes, R.string.dod_sensors_watches_changes, false)
    "container" -> DodSensorText(R.string.dod_detail_family_container, R.string.dod_sensors_watches_containers, false)
    "advisory" -> DodSensorText(R.string.dod_detail_family_advisory, R.string.dod_sensors_watches_advisory, false)
    "probe" -> DodSensorText(R.string.dod_sensors_name_probe, R.string.dod_sensors_watches_probe, false)
    "sandbox" -> DodSensorText(R.string.dod_sensors_name_sandbox, R.string.dod_sensors_watches_sandbox, false)
    else -> null
}

@Composable
internal fun dodSensorName(id: String, family: String?): String {
    val text = dodSensorText(id, family) ?: return id
    val name = stringResource(text.name)
    return if (text.exact) name else stringResource(R.string.dod_sensors_name_with_id, name, id)
}

/** A report that is old or of unknown age only tells what was last known. */
@Composable
private fun dodLastKnown(text: String, stale: Boolean?): String =
    if (stale == false) text else stringResource(R.string.dod_sensors_last_known, text)

internal fun LazyListScope.dodSensorsPage(
    page: DodPageContext, focus: DodCoverageTarget?, onFindings: (String) -> Unit,
) {
    val snapshot = page.snapshot
    val stale = snapshot.healthStale
    val selected = focus as? DodCoverageTarget.Sensor
    val active = snapshot.sensors.singleOrNull { it == selected?.row }
    val lost = selected?.takeIf { it.row == null }?.id
    if (active != null) item(key = "dod-sensor:" + active.id) { DodSensorCard(page, active, onFindings) }
    else if (lost != null) item(key = "dod-sensor-missing:$lost") { DodMissingSensorCard(lost, stale) }
    if (focus is DodCoverageTarget.Drops) snapshot.probes?.let { probes ->
        item(key = "dod-sensor-lost") {
            DodNoticeCard(
                stringResource(R.string.dod_sensors_lost_title),
                stringResource(R.string.dod_sensors_lost_text, dodValue(probes.dropped)),
                DodTone.Attention,
            )
        }
    }
    if (stale != false && snapshot.sensors.isNotEmpty()) item(key = "dod-sensor-stale") {
        DodStatusLine(stringResource(R.string.dod_sensors_stale_note), DodTone.Neutral)
    }
    if (snapshot.sensorsTruncated) item(key = "dod-sensor-cut") {
        DodStatusLine(stringResource(R.string.dod_sensors_cut), DodTone.Attention)
    }
    val inventory = dodSensorInventory(
        snapshot.source, snapshot.health, stale, snapshot.sensorsTruncated, snapshot.expectedSensors, snapshot.sensors,
    )
    // The focused missing sensor already has its own card above.
    val missing = inventory?.missing.orEmpty().filterNot { it == lost }
    if (snapshot.sensors.isEmpty() && missing.isEmpty() && lost == null) item(key = "dod-sensor-empty") {
        val text = if (snapshot.installed) R.string.dod_sensors_empty_text else R.string.dod_status_not_installed
        DodEmptyState(stringResource(R.string.dod_sensors_empty_title), text = stringResource(text))
    }
    val sections = dodSensorSections(snapshot.sensors.filterNot { it == active }).toMap()
    DodSensorGroup.entries.forEach { group ->
        val rows = sections[group].orEmpty()
        val unreported = if (group == DodSensorGroup.NeedsAttention) missing else emptyList()
        if (rows.isNotEmpty() || unreported.isNotEmpty()) {
            item(key = "dod-sensor-group:" + group.name) {
                DodSectionTitle(dodLastKnown(stringResource(dodSensorGroupTitle(group)), stale))
            }
            items(unreported, key = { "dod-sensor-missing:$it" }) { DodMissingSensorCard(it, stale) }
            items(rows, key = { "dod-sensor:" + it.id }) { DodSensorCard(page, it, onFindings) }
        }
    }
    // Without the list of expected sensors a missing one is unknown, not zero.
    if (inventory == null && stale == false && !snapshot.sensorsTruncated && snapshot.sensors.isNotEmpty()) {
        item(key = "dod-sensor-roster") {
            DodStatusLine(stringResource(R.string.dod_sensors_roster_unknown), DodTone.Neutral)
        }
    }
    item(key = "dod-sensor-coverage") { DodCoverageCard(snapshot) }
}

private fun dodSensorGroupTitle(group: DodSensorGroup): Int = when (group) {
    DodSensorGroup.NeedsAttention -> R.string.dod_sensors_group_attention
    DodSensorGroup.Working -> R.string.dod_look_tone_good
    DodSensorGroup.NotConfigured -> R.string.dod_sensors_group_not_configured
    DodSensorGroup.NotAvailable -> R.string.dod_sensors_group_not_available
}

@Composable
private fun DodMissingSensorCard(id: String, stale: Boolean?) {
    DodNoticeCard(
        dodSensorName(id, null), stringResource(R.string.dod_sensors_missing),
        if (stale == false) DodTone.Action else DodTone.Attention,
    )
}

@Composable
private fun DodCoverageCard(snapshot: MobileDodSnapshot) {
    DodCard {
        DodHeading(stringResource(R.string.dod_sensors_coverage_title))
        DodTechnicalDetails("sensor-coverage") {
            Text(stringResource(R.string.dod_status_health_export, dodStatus(snapshot.health)))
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
        }
    }
}

@Composable
private fun DodSensorCard(page: DodPageContext, sensor: MobileDodSensor, onFindings: (String) -> Unit) {
    val snapshot = page.snapshot
    val group = dodSensorGroup(sensor)
    val family = sensor.detail?.family
    val name = dodSensorName(sensor.id, family)
    val quiet = MaterialTheme.colorScheme.onSurfaceVariant
    DodCard {
        DodHeading(name)
        Text(
            stringResource(dodSensorText(sensor.id, family)?.watches ?: R.string.dod_sensors_watches_unknown),
            style = MaterialTheme.typography.bodyMedium, color = quiet,
        )
        val state = dodLastKnown(stringResource(dodSensorStateText(sensor)), snapshot.healthStale)
        val tone = dodSensorTone(sensor, snapshot.healthStale, snapshot.expectedSensors.orEmpty().toSet())
        if (tone == DodTone.Neutral) Text(state, color = quiet) else DodStatusLine(state, tone)
        dodSensorExplanation(sensor)?.let { Text(stringResource(it), style = MaterialTheme.typography.bodyMedium) }
        if (group == DodSensorGroup.Working || group == DodSensorGroup.NeedsAttention) {
            Text(
                when {
                    sensor.lastOkUnix != null ->
                        stringResource(R.string.dod_sensors_last_reading, dodWhenText(sensor.lastOkUnix, page.nowUnix))
                    sensor.readings == 0uL -> stringResource(R.string.dod_sensors_no_reading)
                    else -> stringResource(R.string.dod_sensors_last_reading, dodValue(null))
                },
                style = MaterialTheme.typography.bodyMedium,
            )
        }
        DodSensorDetail(sensor)
        // The findings page filters by the id of the server, never by the plain name.
        if (snapshot.source == "system" && group != DodSensorGroup.NotAvailable) {
            TextButton(onClick = { onFindings(sensor.id) }) { Text(stringResource(R.string.dod_sensor_findings, name)) }
        }
    }
}
