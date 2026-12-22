package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodSnapshot

internal enum class DodNotice { High, Coverage }

internal data class DodReplayObservation(
    val next: MobileDodCursor?,
    val gap: Boolean,
    val more: Boolean,
    val count: Int,
    val high: Boolean,
)

internal data class DodAlertFrame(
    val installed: Boolean,
    val verified: Boolean,
    val healthy: Boolean,
    val head: MobileDodCursor?,
    val hasUnpositionedHistory: Boolean,
    val dropped: ULong?,
    val replay: DodReplayObservation?,
    val verifiedEmpty: Boolean = false,
)

internal fun dodAlertFrame(snapshot: MobileDodSnapshot, elapsedMillis: Long): DodAlertFrame = DodAlertFrame(
    installed = snapshot.installed,
    verified = snapshot.source == "system" && snapshot.findingsState == "readable",
    healthy = snapshot.currentHealth(elapsedMillis) && snapshot.sensors.isNotEmpty() &&
        dodSensorInventory(
            snapshot.source, snapshot.health, snapshot.healthStale, snapshot.sensorsTruncated,
            snapshot.expectedSensors, snapshot.sensors,
        )?.missing?.isEmpty() == true &&
        !snapshot.sensorsTruncated && snapshot.sensors.all {
            it.state == "not_present" || (it.state == "bound" && it.readings != null && it.errors != null)
        },
    head = snapshot.feedHead,
    hasUnpositionedHistory = snapshot.findings.any { it.instance == null || it.sequence == null },
    dropped = snapshot.probes?.dropped,
    replay = snapshot.feed?.let { page ->
        DodReplayObservation(
            page.next, page.gap, page.more, page.rows.size,
            page.rows.any { it.isPriority() },
        )
    },
    verifiedEmpty = snapshot.source == "system" && snapshot.verifiedEmpty,
)

internal data class DodAlertUpdate(val notices: Set<DodNotice>, val more: Boolean = false)

/** One instance per authenticated connection generation.
 * First attach establishes a baseline; reconnects can restore a local checkpoint.
 * A coverage gap is itself visible, and uncertain historical rows do not
 * trigger a notification storm. The durable Sentinel export remains intact.
 */
internal class DodAlertTracker(resume: DodFindingCheckpoint? = null) {
    var established: Boolean = resume != null
        private set
    var cursor: MobileDodCursor? = resume?.position
        private set
    val checkpoint: DodFindingCheckpoint? get() = if (established) DodFindingCheckpoint(cursor) else null
    private var observed = false
    private var coverageBad = false
    private var failures = 0
    private var previousDrops: ULong? = null

    fun update(frame: DodAlertFrame): DodAlertUpdate {
        failures = 0
        observed = observed || frame.installed
        val sourceReadable = frame.verified || frame.verifiedEmpty
        val replay = if (frame.installed && sourceReadable) replay(frame) else Replay()
        val bad = replay.gap || (observed && (!frame.installed || !sourceReadable || !frame.healthy))
        val probeLoss = newProbeLoss(frame.dropped)
        val coverageNotice = (bad && !coverageBad) || probeLoss
        coverageBad = bad
        return DodAlertUpdate(buildSet {
            if (coverageNotice) add(DodNotice.Coverage)
            if (replay.high) add(DodNotice.High)
        }, replay.more)
    }

    private data class Replay(val gap: Boolean = false, val high: Boolean = false, val more: Boolean = false)

    private fun replay(frame: DodAlertFrame): Replay {
        if (!established) {
            cursor = frame.head
            established = true
            return Replay(gap = frame.hasUnpositionedHistory)
        }
        if (frame.verifiedEmpty) {
            val lostPosition = cursor != null
            cursor = null
            return Replay(gap = lostPosition)
        }
        val page = frame.replay ?: return Replay(gap = true)
        if (page.gap || (page.count > 0 && page.next == cursor) || (page.more && page.count == 0)) {
            // Discard uncertain historical rows and explicitly rebaseline.
            cursor = frame.head
            return Replay(gap = true)
        }
        cursor = page.next
        return Replay(high = page.high && page.count > 0, more = page.more)
    }

    private fun newProbeLoss(dropped: ULong?): Boolean {
        val oldDrops = previousDrops
        val newLoss = dropped != null && oldDrops != null && dropped > oldDrops
        if (dropped != null) previousDrops = dropped
        return newLoss
    }

    /** A transient failure is not a healthy result. Do not lose the cursor. */
    fun unavailable(): DodAlertUpdate {
        failures = (failures + 1).coerceAtMost(2)
        if (!observed || failures < 2 || coverageBad) return DodAlertUpdate(emptySet())
        coverageBad = true
        return DodAlertUpdate(setOf(DodNotice.Coverage))
    }
}
