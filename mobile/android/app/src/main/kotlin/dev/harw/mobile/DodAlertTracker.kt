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
)

internal fun dodAlertFrame(snapshot: MobileDodSnapshot): DodAlertFrame = DodAlertFrame(
    installed = snapshot.installed,
    verified = snapshot.source == "system" && snapshot.findingsState == "readable",
    healthy = snapshot.source == "system" && snapshot.health == "readable" &&
        snapshot.healthStale == false && snapshot.sensors.isNotEmpty() &&
        snapshot.sensors.all { it.state == "bound" },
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
        val notices = mutableSetOf<DodNotice>()
        failures = 0
        observed = observed || frame.installed
        var bad = observed && (!frame.installed || !frame.verified || !frame.healthy)
        var more = false
        if (frame.installed && frame.verified) {
            if (!established) {
                cursor = frame.head
                established = true
                bad = bad || frame.hasUnpositionedHistory
            } else {
                val page = frame.replay
                when {
                    page == null -> bad = true
                    page.gap || (page.count > 0 && page.next == cursor) ||
                        (page.more && page.count == 0) -> {
                        bad = true
                        // Explicit coverage warning, then rebaseline to the
                        // server head. No uncertain row is called a new alert.
                        cursor = frame.head
                    }
                    else -> {
                        if (page.high && page.count > 0) notices += DodNotice.High
                        cursor = page.next
                        more = page.more
                    }
                }
            }
        }
        val dropped = frame.dropped
        val oldDrops = previousDrops
        val newLoss = dropped != null && oldDrops != null && dropped > oldDrops
        if (dropped != null) previousDrops = dropped
        if ((bad && !coverageBad) || newLoss) notices += DodNotice.Coverage
        coverageBad = bad
        return DodAlertUpdate(notices, more)
    }

    /** A transient failure is not a healthy result. Do not lose the cursor. */
    fun unavailable(): DodAlertUpdate {
        failures = (failures + 1).coerceAtMost(2)
        if (!observed || failures < 2 || coverageBad) return DodAlertUpdate(emptySet())
        coverageBad = true
        return DodAlertUpdate(setOf(DodNotice.Coverage))
    }
}
