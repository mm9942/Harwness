package dev.harw.mobile

import android.app.KeyguardManager
import android.content.Context
import java.security.MessageDigest
import java.util.Base64
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodFeedPage
import uniffi.harw_mobile_ffi.MobileDodFeedRequest
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodInbox

private const val HistoryLimit = 32
private const val IncidentLimit = 8
private const val WindowMillis = 60_000L
private const val SignalsPerWindow = 3
private const val HighPerPage = 2

internal enum class DodDeliveryStatus { Submitted, Coalesced, Blocked, Failed }

internal data class DodDeliveryEntry(
    val kind: DodNotificationKind,
    val atUnix: Long,
    val status: DodDeliveryStatus,
    val openedAtUnix: Long? = null,
    val repetitions: Int = 0,
)

/** Only the active link and selected catalog row can expose this in-memory history. */
internal class DodDeliveryWindow(
    private val link: String? = null,
    private val profile: String? = null,
    private val entries: List<DodDeliveryEntry> = emptyList(),
) {
    fun forScope(scope: DodAlertScope, checkpoint: DodCheckpointScope): List<DodDeliveryEntry> =
        if (scope.source == checkpoint.source && link == scope.token() && profile == checkpoint.key()) entries
        else emptyList()
}

private val history = MutableStateFlow(DodDeliveryWindow())
internal val dodAlertDelivery = history.asStateFlow()
private var activeDelivery: DodAlertDelivery? = null

// The service and unlocked screen run on Main. No network or disk operation
// occurs here. The visit UUID is independent of the URI's one-shot token.
internal fun startDodAlertDelivery(scope: DodAlertScope, checkpoint: DodCheckpointScope?): DodAlertDelivery {
    activeDelivery?.retire()
    val session = DodAlertDelivery(scope, checkpoint)
    activeDelivery = session
    history.value = session.window()
    return session
}

internal fun recordDodAlertOpened(context: Context, scope: DodAlertScope, route: DodRoute) {
    if (route.scope != scope || route.destination == null) return
    val unlocked = runCatching {
        val lock = context.getSystemService(KeyguardManager::class.java)
        lock != null && !lock.isDeviceLocked && !lock.isKeyguardLocked
    }.getOrDefault(false)
    activeDelivery?.opened(scope, route.visit, unlocked, System.currentTimeMillis() / 1000L)
}

/** Fixed IDs hold eight High targets plus one per other category within the
 * 16-link navigation registry. Android gets neither an incident ID nor a digest. */
internal fun DodNotificationKind.deliveryIds(): List<Int> =
    if (this == DodNotificationKind.High) listOf(id) + (1111..1117) else listOf(id)

private val groupSalt = UUID.randomUUID().toString()

/** Process-local grouping only. Never publish a grouping key or use it to route a tap. */
internal fun dodDeliveryKey(vararg parts: String?): String {
    val hash = MessageDigest.getInstance("SHA-256")
    hash.update(groupSalt.encodeToByteArray())
    for (part in parts) {
        val bytes = part?.encodeToByteArray()
        hash.update("${bytes?.size ?: -1}:".encodeToByteArray())
        if (bytes != null) hash.update(bytes)
    }
    return Base64.getUrlEncoder().withoutPadding().encodeToString(hash.digest())
}

internal class DodPriorityBatch(
    val key: String, val finding: MobileDodFinding, var additional: Int = 0,
)

/** Only explicit, unambiguous owner memberships count. The newest most urgent
 * producer row is the tap target. No verdict or model field participates. */
internal fun dodPriorityBatches(rows: List<MobileDodFinding>, inbox: MobileDodInbox?): List<DodPriorityBatch> {
    val owner = inbox?.takeIf {
        it.sourceCurrent && !it.coverageGap && it.ownerEpoch.isNotBlank() && it.journal?.gap == false
    }
    val groups = owner?.journal?.rows.orEmpty().filter { it.incidentId != null }.groupBy { it.findingId }
    val unique = rows.groupingBy { it.id }.eachCount()
    val batches = linkedMapOf<String, DodPriorityBatch>()
    val urgent = rows.asReversed().filter { it.isPriority() && it.instance != null && it.sequence != null }
        .sortedByDescending {
            when (it.severity) {
                "critical" -> 2
                "high" -> 1
                else -> 0
            }
        }
    for (finding in urgent) {
        val membership = groups[finding.id].orEmpty()
        val incident = membership.mapNotNull { it.incidentId }.distinct().singleOrNull()
            ?.takeIf { unique[finding.id] == 1 && membership.any { it.kind == "grouped" } }
        val key = if (incident != null) dodDeliveryKey("incident", owner?.ownerEpoch, incident.toString())
            else dodDeliveryKey("finding", finding.instance, finding.sequence.toString())
        val batch = batches[key]
        if (batch == null) batches[key] = DodPriorityBatch(key, finding)
        else batch.additional++
    }
    val chosen = batches.values.take(HighPerPage)
    // Keep catch-up bounded even when every finding names a different incident.
    // The full page stays available behind its exact highest-priority target.
    if (batches.size > chosen.size) {
        chosen.first().additional += batches.values.drop(chosen.size).sumOf { 1 + it.additional }
    }
    return chosen
}

/** Medium rows of a replayed page, oldest first. Only a page the tracker accepted
 * as its new position counts, so a baseline or uncertain history adds nothing.
 * An obfuscated Medium finding already raises a priority alert. */
internal fun dodMediumFindings(
    page: MobileDodFeedPage?, request: MobileDodFeedRequest?, accepted: MobileDodCursor?,
): List<MobileDodFinding> {
    if (page == null || request == null || page.gap || accepted == null ||
        page.next != accepted || accepted == request.after) return emptyList()
    return page.rows.filter {
        it.severity == "medium" && !it.isPriority() && it.instance != null && it.sequence != null
    }
}

/** The count grows while its notification is still shown and restarts once it was opened or dismissed. */
internal fun dodGroupedTotal(shown: Int, added: Int, visible: Boolean): Int =
    ((if (visible) shown else 0).toLong() + added).coerceAtMost(Int.MAX_VALUE.toLong()).toInt()

internal class DodAlertDelivery(scope: DodAlertScope, checkpoint: DodCheckpointScope?) {
    private val link = scope.token()
    private val profile = checkpoint?.takeIf { it.source == scope.source }?.key()
    private val entries = ArrayDeque<Row>()
    private val channels = mutableMapOf<DodNotificationKind, Channel>()
    private var retired = false

    private class Row(val visit: UUID?, val refusedKey: String?, val entry: DodDeliveryEntry)
    private class Burst(val slot: Int, val started: Long, val repetitions: Int)
    private class Channel {
        val incidents = linkedMapOf<String, Burst>()
        val signals = ArrayDeque<Long>()
        var overflow = 0
    }

    fun window() = DodDeliveryWindow(link, profile, entries.map { it.entry })

    private fun publish() {
        if (activeDelivery === this) history.value = window()
    }

    fun retire() {
        retired = true
        entries.clear()
        channels.clear()
        if (activeDelivery === this) {
            activeDelivery = null
            history.value = DodDeliveryWindow()
        }
    }

    fun opened(scope: DodAlertScope, visit: UUID, unlocked: Boolean, atUnix: Long) {
        if (retired || !unlocked || scope.token() != link || profile == null) return
        val index = entries.indexOfFirst { it.visit == visit }
        if (index < 0) return
        entries[index] = Row(null, null, entries[index].entry.copy(openedAtUnix = atUnix))
        publish()
    }

    /** Only successful Android handoffs consume a signal. A muted channel, missing
     * permission or posting failure can never quiet the next successful warning. */
    fun submit(
        kind: DodNotificationKind, visit: UUID, key: String, elapsed: Long, atUnix: Long,
        additional: Int = 0, handoff: (slot: Int, silent: Boolean) -> Boolean,
    ): Boolean {
        if (retired || profile == null) return false
        val channel = channels.getOrPut(kind) { Channel() }
        val signals = channel.signals
        while (signals.isNotEmpty() && elapsed - signals.first() !in 0L until WindowMillis) signals.removeFirst()
        if (signals.size < SignalsPerWindow) channel.overflow = 0
        val incidents = channel.incidents
        val previous = incidents[key]
        val recent = previous?.takeIf { elapsed - it.started in 0L until WindowMillis }
        val silent = recent != null || signals.size >= SignalsPerWindow
        val slot = previous?.slot ?: kind.deliveryIds().firstOrNull { id -> incidents.values.none { it.slot == id } }
            ?: incidents.values.first().slot
        val status = try {
            when {
                !handoff(slot, silent) -> DodDeliveryStatus.Blocked
                silent -> DodDeliveryStatus.Coalesced
                else -> DodDeliveryStatus.Submitted
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: SecurityException) {
            DodDeliveryStatus.Blocked
        } catch (_: Exception) {
            DodDeliveryStatus.Failed
        }
        val submitted = status == DodDeliveryStatus.Submitted || status == DodDeliveryStatus.Coalesced
        val repetitions = if (submitted && silent) {
            val count = (recent?.repetitions ?: channel.overflow).toLong() + 1L + additional
            count.coerceAtMost(Int.MAX_VALUE.toLong()).toInt()
        } else additional
        if (submitted) {
            if (!silent) signals.addLast(elapsed)
            else if (recent == null) channel.overflow = repetitions
            incidents.remove(key)
            if (incidents.size == IncidentLimit) incidents.remove(incidents.keys.first())
            incidents[key] = Burst(slot, recent?.started ?: elapsed, repetitions)
        }
        // Only a refused question is retried on every poll; other refusals are distinct events.
        val refusedKey = key.takeIf { !submitted && kind == DodNotificationKind.Question }
        if (refusedKey != null) entries.removeAll { it.refusedKey == refusedKey && it.entry.status == status }
        entries.addFirst(Row(visit.takeIf { submitted }, refusedKey,
            DodDeliveryEntry(kind, atUnix, status, repetitions = repetitions)))
        if (entries.size > HistoryLimit) {
            // Medium can update on every poll. Its rows never displace another alert.
            val medium = entries.indexOfLast { it.entry.kind == DodNotificationKind.Medium }
            entries.removeAt(if (medium >= 0) medium else entries.lastIndex)
        }
        publish()
        return submitted
    }
}
