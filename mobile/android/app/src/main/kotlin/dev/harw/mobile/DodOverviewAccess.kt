package dev.harw.mobile

import android.os.SystemClock
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileDodAssignmentAdvice
import uniffi.harw_mobile_ffi.MobileDodOverview
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.ServerProfile

internal const val DodSourceLimit = 3

internal class DodOverviewSource(val profile: ServerProfile, val pin: Boolean = false) {
    val key = profile.dodSourceKey()
    val node = profile.serverNodeId
    val fingerprint = reviewedPublicKeyFingerprint(profile.serverPublicKeyHex.lowercase())
    val label = serverProfileLabel(profile.label)
}

internal fun distinctDodSources(selected: List<DodOverviewSource>): Boolean {
    if (selected.size !in 1..DodSourceLimit || selected.any {
        it.profile.onion.isNullOrBlank() || it.node.isBlank() || it.fingerprint.isBlank()
    }) return false
    return selected.distinctBy { it.node }.size == selected.size &&
        selected.distinctBy { it.fingerprint.lowercase() }.size == selected.size &&
        selected.distinctBy { it.profile.onion?.lowercase() }.size == selected.size
}

internal class DodOverviewRequest(
    val selected: List<DodOverviewSource>,
    val assignmentsOnly: Boolean,
) {
    init { require(distinctDodSources(selected)) }
}

internal enum class DodOverviewIssue {
    Loading, Offline, Denied, NotEnrolled, Busy, NoAssignment, Stale, Unverified,
}

internal class DodAssignmentLabel(
    val name: String, val rule: String, val source: String, val instance: String,
    val sentinel: String, val sequence: ULong, val revision: ULong, val grantRevision: ULong,
    val advice: MobileDodAssignmentAdvice, val expires: Long, val severity: String, val observed: Long,
)

internal class DodOverviewLease(
    private val current: () -> Boolean,
    private val release: () -> Unit,
) : AutoCloseable {
    private var closed = false
    fun valid() = !closed && runCatching { current() }.getOrDefault(false)
    override fun close() {
        if (closed) return
        closed = true
        runCatching { release() }
    }
}

internal sealed interface DodOverviewRow : AutoCloseable {
    override fun close() = Unit
    class Problem(val issue: DodOverviewIssue) : DodOverviewRow
    /** Positive display allowlist. No question selector, actor, receipt or
     * submission object survives this projection, even for the active host. */
    class Admitted(
        val scope: String, val epoch: ULong, val asOf: Long, val until: Long,
        val sensors: DodReportedSensors?, val inventory: DodSensorInventory?,
        val retained: ULong?, val pending: UInt?, val assignments: List<DodAssignmentLabel>,
        val lease: DodOverviewLease,
    ) : DodOverviewRow {
        override fun close() = lease.close()
    }
}

private fun problem(issue: DodOverviewIssue) = DodOverviewRow.Problem(issue)

internal fun dodOverviewBudget(
    reported: ULong, elapsed: ULong, currentHealth: Long, arrival: Long,
): Long? {
    if (arrival < 0L || reported == 0uL || elapsed >= 30_000uL || currentHealth <= 0L) return null
    val budget = minOf(reported, 30_000uL)
    if (elapsed >= budget) return null
    val remaining = minOf((budget - elapsed).toLong(), currentHealth)
    return (arrival + remaining).takeIf { it > arrival }
}

internal fun MobileDodOverview.summarize(
    owner: PinnedOnionAnchor, source: DodOverviewSource, request: DodOverviewRequest, arrival: Long, lease: DodOverviewLease,
): DodOverviewRow {
    if (!lease.valid() || source !in request.selected || deviceNodeId != owner.device || serverNodeId != source.node ||
        assignmentsOnly != request.assignmentsOnly || membershipScope.isBlank() || coordinatorEpoch == 0uL ||
        snapshot.inbox?.answerScope != null || snapshot.inbox?.receipt != null
    ) return problem(DodOverviewIssue.Unverified)
    if (assignmentsOnly && snapshot.assignments.isNullOrEmpty()) return problem(DodOverviewIssue.NoAssignment)
    if (snapshot.source != "system" || !snapshot.installed || snapshot.healthWrittenUnix == null) {
        return problem(DodOverviewIssue.Unverified)
    }
    val elapsed = elapsedMillis.toLong()
    if (!snapshot.currentHealth(elapsed)) return problem(DodOverviewIssue.Stale)
    val healthBudget = dodHealthRemaining(snapshot.asOfUnix, snapshot.healthWrittenUnix, elapsed)
    var until = dodOverviewBudget(validForMillis, elapsedMillis, healthBudget, arrival)
        ?: return problem(DodOverviewIssue.Stale)
    val inbox = snapshot.inbox
    val asOf = snapshot.asOfUnix
    if (inbox != null) {
        val budget = dodSampleRemaining(maxOf(asOf, inbox.asOfUnix), minOf(asOf, inbox.asOfUnix), elapsed)
        if (!inbox.sourceCurrent || budget <= 0L) return problem(DodOverviewIssue.Stale)
        until = minOf(until, arrival + budget)
    }
    val assignments = snapshot.assignments.orEmpty().map { row ->
        if (row.ticket != null || row.coordinatorEpoch != coordinatorEpoch || !snapshot.currentAssignment(row, elapsed)) {
            return problem(DodOverviewIssue.Unverified)
        }
        val finding = snapshot.findings.singleOrNull { it.id == row.findingId && it.rule == row.rule &&
            it.instance == row.sentinel && it.sequence == row.sequence && it.recordDigest == row.recordDigest
        } ?: return problem(DodOverviewIssue.Unverified)
        val dispatch = inbox ?: return problem(DodOverviewIssue.Unverified)
        val remaining = dodSampleRemaining(maxOf(asOf, dispatch.asOfUnix), minOf(asOf, dispatch.asOfUnix),
            elapsed, plannedEnd = row.expiresUnix)
        if (remaining <= 0L) return problem(DodOverviewIssue.Stale)
        until = minOf(until, arrival + remaining)
        DodAssignmentLabel(
            row.assistantName, row.rule, row.source, row.assistantInstance, row.sentinel, row.sequence,
            row.assignmentRevision, row.grantRevision, row.advice, row.expiresUnix, finding.severity, finding.observedUnix,
        )
    }
    val sensors = if (assignmentsOnly) null else dodReportedSensors(
        snapshot.health, snapshot.sensors, snapshot.sensorsTruncated,
    )
    val inventory = if (assignmentsOnly) null else dodSensorInventory(
        snapshot.source, snapshot.health, snapshot.healthStale, snapshot.sensorsTruncated,
        snapshot.expectedSensors, snapshot.sensors,
    )
    val pending = inbox?.pendingTotal?.takeIf { !assignmentsOnly && !inbox.questionGap && !inbox.coverageGap }
    val retained = snapshot.findingsRetainedTotal?.takeIf {
        !assignmentsOnly && (snapshot.findingsState == "readable" || snapshot.verifiedEmpty)
    }
    return DodOverviewRow.Admitted(membershipScope, coordinatorEpoch, asOf, until, sensors, inventory,
        retained, pending, assignments, lease)
}

internal class DodOverviewAccess(
    val anchor: PinnedOnionAnchor, private val catalog: SessionProfileCatalog, private val pins: CloudFilePins,
    private val native: MobileCore, private val currentOwner: () -> Boolean,
    private val mount: suspend (ServerProfile) -> Boolean,
) {
    private val owner = anchor.device + "/" + anchor.profile.chatgptGatewayScope()
    private val revision = pins.changes.value
    private var available = emptyList<DodOverviewSource>()
    var skipped = false
        private set

    fun current() = currentOwner() && revision == pins.changes.value
    private fun current(source: DodOverviewSource) = current() && source in available &&
        (!source.pin || pins.hasCurrentPin(owner, source.profile))

    /** Enumerate local direct pins only. No fleet/hub discovery or network
     * operation is performed until the owner selects the exact sources. */
    suspend fun sources(): List<DodOverviewSource> {
        if (!current()) return emptyList()
        val sources = withContext(Dispatchers.IO) {
            val active = DodOverviewSource(anchor.profile)
            val candidates = mutableListOf(active)
            var incomplete = false
            fun add(profile: ServerProfile?, pin: Boolean = false) {
                if (profile == null) {
                    incomplete = true
                    return
                }
                if (profile.onion.isNullOrBlank()) return
                val source = runCatching { DodOverviewSource(profile, pin) }.getOrNull()
                if (source == null) incomplete = true
                else if (candidates.none { it.key == source.key }) {
                    if (distinctDodSources(listOf(active, source))) candidates.add(source)
                    else incomplete = true
                }
            }
            for (row in catalog.rows) {
                if (row.worker == null && row.id != catalog.activeId) {
                    add(runCatching { parseRememberedProfile(row) }.getOrNull())
                }
            }
            runCatching { pins.all(owner) }.onSuccess { saved ->
                saved.values.forEach { add(it, pin = true) }
            }.onFailure { incomplete = true }
            candidates.toList() to incomplete
        }
        if (!current()) return emptyList()
        available = sources.first
        skipped = sources.second
        return available
    }

    suspend fun read(request: DodOverviewRequest, source: DodOverviewSource): DodOverviewRow {
        if (source !in request.selected || !current(source)) return problem(DodOverviewIssue.Unverified)
        var pending: DodOverviewLease? = null
        return try {
            if (!mount(source.profile)) return problem(DodOverviewIssue.NotEnrolled)
            currentCoroutineContext().ensureActive()
            if (!current(source)) return problem(DodOverviewIssue.Unverified)
            val snapshot = withTimeoutOrNull(105_000L) {
                native.readDodOverview(source.profile, request.assignmentsOnly)
            } ?: return problem(DodOverviewIssue.Offline)
            val arrival = SystemClock.elapsedRealtime()
            val id = snapshot.leaseId
            val lease = DodOverviewLease(
                current = { current(source) && native.dodOverviewCurrent(id) },
                release = { native.closeDodOverview(id) },
            )
            pending = lease
            currentCoroutineContext().ensureActive()
            val row = snapshot.summarize(anchor, source, request, arrival, lease)
            if (row is DodOverviewRow.Admitted) pending = null
            row
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: MobileException.Revoked) {
            problem(DodOverviewIssue.Denied)
        } catch (_: MobileException.Denied) {
            problem(DodOverviewIssue.Denied)
        } catch (_: MobileException.Busy) {
            problem(DodOverviewIssue.Busy)
        } catch (_: MobileException.Transport) {
            problem(DodOverviewIssue.Offline)
        } catch (_: MobileException.Disconnected) {
            problem(DodOverviewIssue.Offline)
        } catch (_: Exception) {
            problem(DodOverviewIssue.Unverified)
        } finally {
            pending?.close()
        }
    }
}

/** Fail closed if authenticated account/issuer/tenant keys disagree. A
 * later timeout or retry cannot make the contaminated batch usable again. */
internal class DodOverviewBatch(val request: DodOverviewRequest) {
    private val rows = androidx.compose.runtime.mutableStateMapOf<DodOverviewSource, DodOverviewRow>()
    private var scope: String? = null
    private var conflict = false

    operator fun get(source: DodOverviewSource): DodOverviewRow =
        rows[source] ?: problem(DodOverviewIssue.Loading)

    fun accept(source: DodOverviewSource, row: DodOverviewRow, now: Long) {
        if (source !in request.selected || source in rows) return row.close()
        if (row is DodOverviewRow.Admitted) {
            if (!row.lease.valid()) {
                row.close()
                rows[source] = problem(DodOverviewIssue.Unverified)
                return
            }
            if (row.until <= now || now < 0L) {
                row.close()
                rows[source] = problem(DodOverviewIssue.Stale)
                return
            }
            if (row.scope.isBlank() || scope != null && scope != row.scope) conflict = true
            if (conflict) {
                row.close()
                for (other in request.selected) {
                    if (rows[other] is DodOverviewRow.Admitted) {
                        rows[other]?.close()
                        rows[other] = problem(DodOverviewIssue.Unverified)
                    }
                }
                rows[source] = problem(DodOverviewIssue.Unverified)
                return
            }
            scope = row.scope
        }
        rows[source] = row
    }

    fun age(now: Long): Long {
        var next = 1_000L
        for (source in request.selected) {
            val row = rows[source] as? DodOverviewRow.Admitted ?: continue
            if (now < 0L || now >= row.until) {
                row.close()
                rows[source] = problem(DodOverviewIssue.Stale)
            } else if (!row.lease.valid()) {
                row.close()
                rows[source] = problem(DodOverviewIssue.Unverified)
            } else next = minOf(next, row.until - now)
        }
        return next.coerceAtLeast(1L)
    }

    fun clear() {
        rows.values.forEach { it.close() }
        rows.clear()
    }
    val complete get() = rows.size == request.selected.size
    val currentCount get() = rows.values.count { it is DodOverviewRow.Admitted }
}
