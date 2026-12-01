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

internal fun dodAlertFrame(snapshot: MobileDodSnapshot): DodAlertFrame = DodAlertFrame(
    installed = snapshot.installed,
    verified = snapshot.source == "system" && snapshot.findingsState == "readable",
    healthy = snapshot.source == "system" && snapshot.health == "readable" &&
        snapshot.healthStale == false && snapshot.sensors.isNotEmpty() &&
        !snapshot.sensorsTruncated && snapshot.sensors.all { it.state == "bound" && it.readings != null && it.errors != null },
    head = snapshot.feedHead,
    hasUnpositionedHistory = snapshot.findings.any { it.instance == null || it.sequence == null },
    dropped = snapshot.probes?.dropped,
    replay = snapshot.feed?.let { page ->
        DodReplayObservation(
            page.next, page.gap, page.more, page.rows.size,
            page.rows.any {
                it.severity in setOf("high", "critical") ||
                    (it.scopeObfuscated && it.severity == "medium")
            },
        )
    },
    verifiedEmpty = snapshot.source == "system" && snapshot.verifiedEmpty,
)

internal data class DodAlertUpdate(val notices: Set<DodNotice>, val more: Boolean = false)

/** One instance per authenticated connection generation. Not a delivery journal.
 * First attach establishes a baseline; only the server replay advances it.
 * A coverage gap is itself visible, and uncertain historical rows do not
 * trigger a notification storm. The durable Sentinel export remains intact.
 */
internal class DodAlertTracker {
    var established: Boolean = false
        private set
    var cursor: MobileDodCursor? = null
        private set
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
        if (frame.verifiedEmpty) return Replay(gap = cursor != null)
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
