package dev.harw.mobile

import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.util.Locale
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.Domain
import uniffi.harw_mobile_ffi.LocalSessionExposure
import uniffi.harw_mobile_ffi.MobileEndpoint
import uniffi.harw_mobile_ffi.MobileEndpointActivity
import uniffi.harw_mobile_ffi.MobileEndpointPresence
import uniffi.harw_mobile_ffi.MobileEndpointReview
import uniffi.harw_mobile_ffi.MobileEndpointVisit

/** Memory-only. No invitation, viewer, cursor or endpoint survives a pause. */
internal data class EndpointDisclosure(
    val node: String,
    val domain: Domain,
    val capturePermitted: Boolean,
    val activity: MobileEndpointActivity,
)

internal fun endpointInvitation(text: String): ULong? =
    text.takeIf { it.length == 16 && !it.startsWith('0') && it.all { c -> c in '0'..'9' } }?.toULongOrNull()

/** Sharing deadlines in minutes. The longest equals the lease limit that Rust
 * enforces independently (harw_protocol::endpoint::MAX_LEASE_SECS, 600 s). */
internal val EndpointShareMinutes = listOf(1, 2, 5, 10)
internal const val DefaultEndpointShareMinutes = 10

/** Null for anything not offered, so an unexpected value never widens a grant. */
internal fun endpointShareSeconds(minutes: Int): UShort? =
    minutes.takeIf { it in EndpointShareMinutes }?.let { (it * 60).toUShort() }

/** Local end time if sharing started at [nowMs]. Rust times the actual lease. */
internal fun endpointShareEnd(minutes: Int, nowMs: Long, locale: Locale, zone: ZoneId): String =
    DateTimeFormatter.ofLocalizedTime(FormatStyle.MEDIUM).withLocale(locale).withZone(zone)
        .format(Instant.ofEpochMilli(nowMs).plusSeconds(minutes * 60L))

/** Observation time on the server clock. Never an age against the local clock. */
internal fun endpointObservedTime(ms: ULong, locale: Locale, zone: ZoneId): String =
    DateTimeFormatter.ofLocalizedTime(FormatStyle.MEDIUM).withLocale(locale).withZone(zone)
        .format(Instant.ofEpochMilli(ms.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()))

/** A server without presence lists live grants only, so its rows stay usable. */
internal val MobileEndpoint.readable: Boolean
    get() = presence == null || presence == MobileEndpointPresence.REACHABLE

internal fun WorkspaceState.endpointAnchor() = PinnedOnionAnchor.of(this)?.takeUnless { stopping }

/** Main-thread owner. The native visit independently rechecks the exact carrier. */
internal class EndpointAccess(
    private val scope: CoroutineScope,
    private val states: StateFlow<WorkspaceState>,
    private val dial: suspend (PinnedOnionAnchor) -> MobileEndpointVisit?,
) {
    private val mutableDisclosure = MutableStateFlow<EndpointDisclosure?>(null)
    val disclosure = mutableDisclosure.asStateFlow()
    val captures = EndpointCaptureReceipts()
    val standing = StandingDiagnosis(scope)
    private var generation = Any()
    private val visits = mutableSetOf<MobileEndpointVisit>()
    private var sharing: MobileEndpointVisit? = null
    /** The share names a chat of this phone, so it continues in the local view. */
    private var sharingSession = false

    suspend fun open(anchor: PinnedOnionAnchor): MobileEndpointVisit? {
        val epoch = generation
        if (states.value.endpointAnchor() != anchor || visits.size >= 2) return null
        val visit = dial(anchor) ?: return null
        var retained = false
        try {
            currentCoroutineContext().ensureActive()
            if (epoch !== generation || states.value.endpointAnchor() != anchor || visits.size >= 2) return null
            visits.add(visit)
            retained = true
            return visit
        } finally {
            if (!retained) retire(visit)
        }
    }

    fun current(visit: MobileEndpointVisit, anchor: PinnedOnionAnchor) =
        visit in visits && states.value.endpointAnchor() == anchor

    fun closeViewer(visit: MobileEndpointVisit) {
        if (sharing !== visit && visits.remove(visit)) retire(visit)
    }

    fun stopSharing() {
        val active = sharing ?: return
        sharing = null
        sharingSession = false
        mutableDisclosure.value = null
        closeViewer(active)
    }

    /** Ends running recordings only. Live views and the share stay. */
    fun stopCaptures() {
        sharing?.stopCaptures()
    }

    fun stopAll() {
        generation = Any()
        stopSharing()
        visits.toList().forEach(::closeViewer)
    }

    /** The local view takes over. Only a share of a chat on this phone continues. */
    fun enterLocalView() {
        if (sharing != null && !sharingSession) stopSharing()
    }

    /** Leaving the foreground. A share ends as suspended and is not resumable. The chat of the
     * standing grant is hidden, and that grant stays.
     * Safe to repeat, because the dialog and the Activity both observe a pause. */
    fun suspendAll() {
        generation = Any()
        val active = sharing
        sharing = null
        sharingSession = false
        mutableDisclosure.value = null
        standing.hideSession()
        if (active != null && visits.remove(active)) end(active) { it.pause() }
        visits.toList().forEach(::closeViewer)
    }

    private fun retire(visit: MobileEndpointVisit) = end(visit) { it.retire() }

    private inline fun end(visit: MobileEndpointVisit, leave: (MobileEndpointVisit) -> Unit) {
        try {
            leave(visit)
        } finally {
            visit.close()
        }
    }

    suspend fun share(
        visit: MobileEndpointVisit, anchor: PinnedOnionAnchor,
        reviewer: MobileEndpointReview, domain: Domain,
        allowSubscribe: Boolean, allowCapture: Boolean, minutes: Int, allowExport: Boolean = false,
        exposure: LocalSessionExposure? = null,
    ): Boolean {
        val seconds = endpointShareSeconds(minutes) ?: return false
        if (!current(visit, anchor) || sharing != null) return false
        var retained = false
        try {
            visit.share(
                reviewId = reviewer.reviewId, domain = domain, allowCapture = allowCapture,
                durationSecs = seconds, allowSubscribe = allowSubscribe, allowExport = allowExport,
                exposure = exposure,
            )
            currentCoroutineContext().ensureActive()
            if (!current(visit, anchor) || sharing != null) return false
            val first = visit.activity() ?: return false
            sharing = visit
            sharingSession = exposure != null
            retained = true
            mutableDisclosure.value = EndpointDisclosure(reviewer.node, domain, allowCapture, first)
            scope.launch {
                try {
                    while (sharing === visit && current(visit, anchor)) {
                        delay(1_000)
                        if (sharing !== visit || !current(visit, anchor)) break
                        val next = visit.activity() ?: break
                        mutableDisclosure.value = EndpointDisclosure(reviewer.node, domain, allowCapture, next)
                    }
                } finally {
                    if (sharing === visit) stopSharing()
                }
            }
            return true
        } finally {
            if (!retained) closeViewer(visit)
        }
    }
}

/** Volatile correlation only, with no report data, viewer code or reusable
 * command. Changing the authenticated owner, route, runtime or grant cannot
 * resurrect the operation. Only a fresh status query can settle a lost ACK. */
internal class EndpointCaptureReceipts {
    private class Receipt(val endpoint: MobileEndpoint, val id: ULong, val started: Long)
    private val pending = ArrayList<Receipt>()
    // Every refresh moves the remaining and the observation time.
    private fun same(a: MobileEndpoint, b: MobileEndpoint) =
        a.copy(remainingSecs = b.remainingSecs, observedAtMs = b.observedAtMs) == b

    fun id(endpoint: MobileEndpoint, now: Long): ULong? {
        pending.removeAll { now < it.started || now - it.started > 600_000L }
        return pending.firstOrNull { same(it.endpoint, endpoint) }?.id
    }

    fun reserve(endpoint: MobileEndpoint, id: ULong, now: Long): Boolean {
        if (id == 0uL || now < 0L || this.id(endpoint, now) != null || pending.size >= 12) return false
        pending.add(Receipt(endpoint, id, now))
        return true
    }

    fun resolved(endpoint: MobileEndpoint, id: ULong) {
        pending.removeAll { it.id == id && same(it.endpoint, endpoint) }
    }

    fun clear() = pending.clear()
}

internal fun endpointDuration(remaining: UShort, started: Long, now: Long): UShort {
    if (started < 0L || now < started) return 0u
    // Include directory request transit and the time spent reviewing the target.
    val age = (now - started) / 1_000L
    return (remaining.toLong() - age - 3L).coerceIn(0L, 300L).toUShort()
}
