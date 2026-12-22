package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobileDodJournal
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSeverityCounts
import uniffi.harw_mobile_ffi.MobileDodSnapshot

/** Match the producer's two-minute publication window. Transit and time
 * spent showing an older page both consume this budget. */
internal fun dodHealthRemaining(asOf: Long, written: Long?, elapsedMillis: Long): Long {
    if (written == null || written !in 1L..asOf || elapsedMillis < 0L) return 0L
    val age = asOf - written
    if (age > 120L) return 0L
    return ((120L - age) * 1_000L + 1L - elapsedMillis).coerceAtLeast(0L)
}

internal fun MobileDodSnapshot.currentHealth(elapsedMillis: Long): Boolean =
    source == "system" && installed && health == "readable" && healthStale == false &&
        dodHealthRemaining(asOfUnix, healthWrittenUnix, elapsedMillis) > 0L

/** Where a sensor belongs on the page. The order is the order of the page. */
internal enum class DodSensorGroup { NeedsAttention, Working, NotConfigured, NotAvailable }

/** Only an explicit statement of the host makes a sensor neutral. An unknown state or a missing detail never does. */
internal fun dodSensorGroup(sensor: MobileDodSensor): DodSensorGroup = when {
    sensor.state == "not_present" -> DodSensorGroup.NotAvailable
    sensor.state == "bound" -> DodSensorGroup.Working
    sensor.detail?.configured == false -> DodSensorGroup.NotConfigured
    else -> DodSensorGroup.NeedsAttention
}

/** Whether a row is a coverage fault for alerts. A working sensor without its counters is not proven to be complete. */
internal fun MobileDodSensor.coverageFault(): Boolean = when (dodSensorGroup(this)) {
    DodSensorGroup.NotAvailable, DodSensorGroup.NotConfigured -> false
    DodSensorGroup.Working -> readings == null || errors == null
    DodSensorGroup.NeedsAttention -> true
}

internal data class DodReportedSensors(
    val bound: Int, val reported: Int, val truncated: Boolean, val notPresent: Int = 0, val notConfigured: Int = 0,
) {
    /** Sensors that can work on this host. */
    val applicable: Int get() = reported - notPresent - notConfigured

    /** A sensor that does not exist or is not set up on the host is not a fault. An unknown state still is. */
    val attention: Int get() = applicable - bound
}

internal fun dodReportedSensors(
    health: String, sensors: List<MobileDodSensor>, truncated: Boolean,
): DodReportedSensors? {
    if (health != "readable" || sensors.isEmpty()) return null
    val groups = sensors.groupingBy(::dodSensorGroup).eachCount()
    return DodReportedSensors(
        groups[DodSensorGroup.Working] ?: 0, sensors.size, truncated,
        notPresent = groups[DodSensorGroup.NotAvailable] ?: 0,
        notConfigured = groups[DodSensorGroup.NotConfigured] ?: 0,
    )
}

internal enum class DodFindingPageScope { Unavailable, VerifiedEmpty, Recent, Partial }

internal data class DodFindingSummary(
    val scope: DodFindingPageScope,
    val counts: Map<String, Int> = emptyMap(),
) {
    val size: Int get() = counts.values.sum()
    operator fun get(severity: String): Int = counts[severity] ?: 0
}

/** A verified empty export is independent of sensor health. All counts describe producer rows on this page. */
internal fun dodFindingSummary(
    source: String, state: String, complete: Boolean, verifiedEmpty: Boolean, severities: List<String>,
): DodFindingSummary {
    if (source == "system" && verifiedEmpty && state != "unreadable" && severities.isEmpty()) {
        return DodFindingSummary(DodFindingPageScope.VerifiedEmpty)
    }
    if (state != "readable") return DodFindingSummary(DodFindingPageScope.Unavailable)
    val counts = severities.groupingBy {
        when (it) {
            "critical", "high", "medium", "low", "info" -> it
            else -> "other"
        }
    }.eachCount()
    return DodFindingSummary(if (complete) DodFindingPageScope.Recent else DodFindingPageScope.Partial, counts)
}

/** The owner reports a distinct count for its whole current triage queue.
 * Page resets affect journal membership and question rows independently. */
internal fun MobileDodSnapshot.openIncidentTotal(inboxCurrent: Boolean): UInt? {
    val owner = inbox ?: return null
    if (source != "system" || !inboxCurrent || !owner.sourceCurrent || owner.coverageGap ||
        owner.ownerEpoch.isBlank()
    ) return null
    return owner.openIncidents
}

/** A recent page can be partial even when the host verified the full export.
 * Subtract from the declared total so unsigned addition cannot wrap to zero. */
internal fun MobileDodSnapshot.retainedSeverity(): MobileDodSeverityCounts? {
    if (source != "system" || findingsState != "readable") return null
    val counts = findingsRetainedSeverity ?: return null
    var remaining = findingsRetainedTotal ?: return null
    for (count in listOf(counts.critical, counts.high, counts.medium, counts.low, counts.info, counts.other)) {
        if (count > remaining) return null
        remaining -= count
    }
    return counts.takeIf { remaining == 0uL }
}

/** Missing history differs from a page without membership events. Grouping provides no open/closed state. */
internal fun dodIncidentMemberships(journal: MobileDodJournal?) =
    journal?.rows?.filter { it.kind == "grouped" && it.incidentId != null }?.groupBy { it.incidentId }

internal data class DodSensorInventory(val expected: Int, val present: Int, val missing: List<String>)

/** Only the trusted producer knows the expected sensors. A presence
 * match is independent of whether the poll succeeded or was degraded. */
internal fun dodSensorInventory(
    source: String, health: String, stale: Boolean?, truncated: Boolean,
    expected: List<String>?, reported: List<MobileDodSensor>,
): DodSensorInventory? {
    if (source != "system" || health != "readable" || stale != false || truncated || expected == null) return null
    if (expected.distinct().size != expected.size || expected.any { it.isBlank() }) return null
    val known = reported.mapTo(hashSetOf()) { it.id }
    if (known.size != reported.size) return null
    val missing = expected.filterNot(known::contains)
    return DodSensorInventory(expected.size, expected.size - missing.size, missing)
}
