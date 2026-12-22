package dev.harw.mobile

import android.content.Context
import com.google.android.gms.tasks.Tasks
import com.google.firebase.messaging.FirebaseMessaging
import java.util.concurrent.TimeUnit
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileDodWakeState
import uniffi.harw_mobile_ffi.MobileException

internal data class DodWakeVisit(
    val scope: DodAlertScope, val key: DodCheckpointScope, val selection: SessionProfileVisit,
) {
    companion object {
        fun of(state: WorkspaceState): DodWakeVisit? {
            if (!state.canSetUp || PinnedOnionAnchor.of(state) == null) return null
            return DodWakeVisit(dodAlertScope(state) ?: return null, dodCheckpointScope(state) ?: return null,
                state.profileVisit() ?: return null)
        }
    }
}

internal data class DodWakeStatus(
    val visit: DodWakeVisit? = null,
    val grant: DodWakeGrant? = null,
    val offer: MobileDodWakeState? = null,
    val rotating: Boolean = false,
    val busy: Boolean = false,
    val error: Int? = null,
)

/** Waits before a standing consent is checked again. The last one repeats. */
private val RetryMinutes = listOf(1L, 5L, 30L)

/** Main-owned state. A separate lock serializes registration changes without
 * holding the shared device storage lock during either provider or node IO.
 *
 * A standing consent ends only by a withdrawal here or at the node. A lost
 * connection, a refusal or a restart pauses it, and its registration is renewed
 * without a question. */
internal class DodPushRegistration(
    private val context: Context,
    private val jobs: CoroutineScope,
    private val states: StateFlow<WorkspaceState>,
    private val core: () -> MobileCore?,
) {
    private val changes = Mutex()
    private val store = DeviceStore(context)
    private val mutable = MutableStateFlow(DodWakeStatus())
    val status = mutable.asStateFlow()
    @Volatile private var epoch = 0L
    private var expiry: Job? = null
    private var retry: Job? = null
    private var retries = 0

    init {
        jobs.launch {
            var selected: SavedSessionProfile? = null
            states.map { it.profileCatalog.active to DodWakeVisit.of(it) }.distinctUntilChanged().collect { (row, visit) ->
                // Removing the final profile offline does not pass through
                // disconnect(). Fence old reads even when both visits are null.
                if (selected != null && selected != row) {
                    fence()
                    cancelDodWake(context)
                    mutable.value = DodWakeStatus()
                }
                selected = row
                if (row == null) return@collect
                reconcile(visit, inspect = false)
            }
        }
    }

    /** Every pending check, renewal and late response belongs to an earlier epoch from now on. */
    private fun fence(): Long {
        expiry?.cancel()
        settled()
        return ++epoch
    }

    private suspend fun <T> disk(action: DeviceStore.() -> T): T = withContext(Dispatchers.IO) {
        SharedStorageLock.withLock { store.action() }
    }

    private fun current(visit: DodWakeVisit?, ticket: Long) =
        ticket == epoch && visit == DodWakeVisit.of(states.value) && !readManualDisconnect(context)

    /** The node has answered. A later failure starts with the shortest wait again. */
    private fun settled() {
        retry?.cancel()
        retry = null
        retries = 0
    }

    /** Only for a standing consent or its pending withdrawal. */
    private fun retryLater(visit: DodWakeVisit?, ticket: Long) {
        if (visit == null || !current(visit, ticket)) return
        retry?.cancel()
        val wait = RetryMinutes[retries.coerceAtMost(RetryMinutes.lastIndex)]
        ++retries
        retry = jobs.launch {
            delay(wait * 60_000L)
            if (current(visit, ticket)) reconcile(visit, inspect = false)
        }
    }

    /** Let a due renewal finish before a short connection in the background closes. Starts nothing. */
    suspend fun settle() {
        withTimeoutOrNull(30_000L) { status.first { !it.busy } }
    }

    private fun scheduleExpiry(grant: DodWakeGrant?) {
        expiry?.cancel()
        if (grant == null || grant.standing || !grant.current(dodWakeNow())) return
        expiry = jobs.launch {
            delay((grant.expires - dodWakeNow()).coerceAtLeast(0L) * 1000L)
            if (mutable.value.grant == grant) {
                dodWakeSuppressed = true
                cancelDodWake(context)
                mutable.value = mutable.value.copy(grant = null, offer = null, error = R.string.dod_wake_expired)
            }
        }
    }

    /** Settings may inspect the authenticated grant without requesting a Google token. */
    fun inspect(visit: DodWakeVisit) = reconcile(visit, inspect = true)

    fun tokenChanged() = reconcile(DodWakeVisit.of(states.value), inspect = false)

    private suspend fun inspected(native: MobileCore, visit: DodWakeVisit): MobileDodWakeState =
        withContext(Dispatchers.IO) { native.dodWakeInspect(visit.scope.link) }

    /** Erase this row, but never one that a newer consent or withdrawal has replaced it with. */
    private suspend fun forget(row: DodWakeConsent): Unit = disk {
        val now = readDodWake()
        if (now != null && now.grant == row.grant && now.withdrawn == row.withdrawn) clearDodWake()
    }

    private fun reconcile(visit: DodWakeVisit?, inspect: Boolean) {
        val ticket = epoch
        jobs.launch {
            changes.withLock {
                if (!current(visit, ticket)) return@withLock
                mutable.value = mutable.value.copy(visit = visit, busy = true, offer = null)
                var row: DodWakeConsent? = null
                try {
                    val saved = disk { readDodWake() }
                    row = saved
                    if (!current(visit, ticket)) return@withLock
                    if (saved?.withdrawn == true) {
                        deliverWithdrawal(visit, ticket, saved)
                        return@withLock
                    }
                    val grant = saved?.grant
                    val expired = grant != null && !grant.current(dodWakeNow())
                    val active = grant?.takeUnless { expired }
                    mutable.value = DodWakeStatus(visit, active, rotating = saved?.rotate == true, busy = true,
                        error = R.string.dod_wake_expired.takeIf { expired })
                    scheduleExpiry(active)
                    if (visit == null || (active == null && !inspect)) return@withLock
                    val native = core() ?: return@withLock
                    val remote = inspected(native, visit)
                    if (!current(visit, ticket) || core() !== native) return@withLock
                    if (saved != null && active?.standing == true) {
                        renew(visit, native, ticket, remote, saved)
                        return@withLock
                    }
                    if (saved != null && active != null && !active.matches(visit.key.key(), remote, dodWakeNow())) {
                        forget(saved)
                        if (!current(visit, ticket)) return@withLock
                        mutable.value = DodWakeStatus(visit, busy = true, error = R.string.dod_wake_changed)
                        val offer = withoutOrphan(visit, native, ticket, remote) ?: return@withLock
                        mutable.value = mutable.value.copy(offer = offer)
                        return@withLock
                    }
                    val offer = if (active != null) remote
                    else withoutOrphan(visit, native, ticket, remote) ?: return@withLock
                    settled()
                    mutable.value = mutable.value.copy(offer = offer)
                    if (active != null && saved?.rotate == true && dodWakeDeliveryAllowed(context)) {
                        register(visit, native, ticket, offer, active, standing = false)
                    }
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    if (current(visit, ticket)) failed(visit, ticket, row, error)
                } finally {
                    if (ticket == epoch) mutable.value = mutable.value.copy(busy = false)
                }
            }
        }
    }

    private fun failed(visit: DodWakeVisit?, ticket: Long, row: DodWakeConsent?, error: Exception) {
        val grant = mutable.value.grant
        if (row?.withdrawn == true) {
            mutable.value = mutable.value.copy(offer = null, error = R.string.dod_wake_permanent_pending)
            retryLater(visit, ticket)
            return
        }
        if (grant?.standing == true && error is MobileException.Denied) {
            pause()
            return
        }
        if (grant != null && (error is MobileException.Denied || error is MobileException.Revoked)) retire()
        mutable.value = mutable.value.copy(offer = null, error = R.string.dod_wake_unavailable)
        if (grant?.standing == true) retryLater(visit, ticket)
    }

    /** Deliver a remembered withdrawal. Nothing is offered before the node has confirmed it. */
    private suspend fun deliverWithdrawal(visit: DodWakeVisit?, ticket: Long, row: DodWakeConsent) {
        mutable.value = DodWakeStatus(visit, busy = true, error = R.string.dod_wake_permanent_pending)
        if (visit == null) {
            // The node itself has ended every registration of a revoked device.
            if (states.value.phase != ConnectionPhase.REVOKED) return
            forget(row)
            if (ticket == epoch) mutable.value = DodWakeStatus(busy = true)
            return
        }
        val native = core()
        if (native == null) {
            retryLater(visit, ticket)
            return
        }
        // Another profile or device identity never had this registration.
        if (row.grant.scopeKey == visit.key.key()) {
            val remote = inspected(native, visit)
            if (!current(visit, ticket) || core() !== native) return
            if (remote.expiresUnix != null &&
                !withdraw(native, visit.scope.link, remote.revision, remote.authority)
            ) {
                retryLater(visit, ticket)
                return
            }
            if (!current(visit, ticket) || core() !== native) return
        }
        forget(row)
        val offer = inspected(native, visit)
        if (!current(visit, ticket) || core() !== native) return
        settled()
        mutable.value = DodWakeStatus(visit, offer = offer, busy = true)
    }

    /** A standing registration without a consent here comes from an unconfirmed
     * write. It is only ever removed. Null if that is not confirmed. */
    private suspend fun withoutOrphan(
        visit: DodWakeVisit, native: MobileCore, ticket: Long, remote: MobileDodWakeState,
    ): MobileDodWakeState? {
        if (!remote.standing || remote.expiresUnix == null) return remote
        val removed = withdraw(native, visit.scope.link, remote.revision, remote.authority)
        if (!current(visit, ticket) || core() !== native) return null
        if (!removed) {
            mutable.value = mutable.value.copy(error = R.string.dod_wake_unavailable)
            return null
        }
        return inspected(native, visit).takeIf { current(visit, ticket) && core() === native }
    }

    /** Keep the registration of a standing consent up to date, without a question. */
    private suspend fun renew(
        visit: DodWakeVisit, native: MobileCore, ticket: Long, remote: MobileDodWakeState, saved: DodWakeConsent,
    ) {
        val grant = saved.grant
        if (!remote.standing) {
            // An older node cannot answer for this consent. That is not its end.
            pause()
            return
        }
        if (!grant.held(visit.key.key(), remote)) {
            forget(saved)
            if (!current(visit, ticket)) return
            settled()
            mutable.value = DodWakeStatus(visit, offer = remote, busy = true, error = R.string.dod_wake_permanent_ended)
            return
        }
        dodWakeSuppressed = false
        mutable.value = mutable.value.copy(visit = visit, offer = remote, error = null)
        val due = saved.rotate || remote.authority != grant.authority || remote.revision != grant.revision
        if (due && dodWakeDeliveryAllowed(context)) register(visit, native, ticket, remote, grant, standing = true)
        else settled()
    }

    /** The node refuses this device right now. Only a consent with an end is over then.
     * A repeated refusal never replaces a check of the same pause that is already due. */
    fun refused() {
        val live = mutable.value
        val grant = live.grant ?: return
        if (!grant.standing) retire()
        else if (retry?.isActive != true || live.error != R.string.dod_wake_permanent_refused) pause()
    }

    private fun pause() {
        dodWakeSuppressed = true
        cancelDodWake(context)
        mutable.value = mutable.value.copy(offer = null, error = R.string.dod_wake_permanent_refused)
        retryLater(DodWakeVisit.of(states.value), epoch)
    }

    /** Also turns a consent with an end into a standing one. Both need the confirmed dialog. */
    fun enable(visit: DodWakeVisit, expected: DodWakeStatus) {
        val ticket = epoch
        val native = core() ?: return
        val offer = expected.offer ?: return
        val previous = expected.grant
        if (expected !== mutable.value || expected.visit != visit || expected.busy ||
            (previous != null && (previous.standing || !offer.standing)) || !current(visit, ticket)
        ) return
        jobs.launch {
            changes.withLock {
                if (expected !== mutable.value || !current(visit, ticket) || core() !== native) return@withLock
                mutable.value = expected.copy(busy = true, error = null)
                try {
                    register(visit, native, ticket, offer, previous, offer.standing)
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    val unconfirmed = previous == null && offer.standing && rememberUnconfirmed(visit, offer)
                    if (current(visit, ticket)) {
                        mutable.value = mutable.value.copy(offer = null, error = R.string.dod_wake_failed)
                        if (unconfirmed) retryLater(visit, ticket)
                    }
                } finally {
                    if (ticket == epoch) mutable.value = mutable.value.copy(busy = false)
                }
            }
        }
    }

    /** The node may hold a new standing registration that this phone never
     * confirmed. Remember to remove it. This is never taken for a consent. */
    private suspend fun rememberUnconfirmed(visit: DodWakeVisit, offer: MobileDodWakeState): Boolean = try {
        disk {
            val now = dodWakeNow()
            if (readDodWake()?.grant?.current(now) == true) return@disk false
            val grant = DodWakeGrant(visit.key.key(), offer.authority, offer.revision, now, now + 1, standing = true)
            writeDodWake(DodWakeConsent(grant, withdrawn = true))
            true
        }
    } catch (error: Exception) {
        if (error is CancellationException) throw error
        false
    }

    private suspend fun register(
        visit: DodWakeVisit, native: MobileCore, ticket: Long, offer: MobileDodWakeState, previous: DodWakeGrant?,
        standing: Boolean,
    ) {
        fun bound() = current(visit, ticket) && native === core() && dodWakeDeliveryAllowed(context)
        val key = visit.key.key()
        val renewing = previous?.standing == true
        fun DeviceStore.admitted(): Boolean {
            if (!bound() || hasPendingReset() || !hasSavedIdentity() ||
                readSessionProfiles().active != states.value.profileCatalog.active
            ) return false
            val row = readDodWake()
            // A pending withdrawal never ends by time, so it blocks a new consent.
            if (previous == null) return row == null || !row.grant.current(dodWakeNow())
            if (row == null || row.withdrawn || row.grant != previous) return false
            if (previous.standing) return previous.held(key, offer)
            return (standing || row.rotate) && previous.matches(key, offer, dodWakeNow())
        }

        check(disk { admitted() })
        val tokenEpoch = dodWakeTokenEpoch.get()
        val result = withContext(Dispatchers.IO) {
            // Before any provider access, recheck the grant shown to the user.
            check(bound() && native.dodWakeInspect(visit.scope.link) == offer && bound())
            val token = Tasks.await(FirebaseMessaging.getInstance().token, 12, TimeUnit.SECONDS)
            check(validDodWakeToken(token) && disk { admitted() } && bound())
            if (standing) native.dodWakeRegisterStanding(visit.scope.link, offer.revision, offer.authority, token)
            else native.dodWakeRegister(visit.scope.link, offer.revision, offer.authority, token)
        }
        var accepted: DodWakeConsent? = null
        try {
            val grant = checkNotNull(DodWakeGrant.accepted(key, offer, result, dodWakeNow(), previous, standing))
            accepted = disk {
                if (!admitted()) return@disk null
                val rotate = dodWakeTokenEpoch.get() != tokenEpoch
                val next = if (previous == null) DodWakeConsent(grant, rotate = rotate)
                else {
                    // A tap on a shown reminder must survive a silent renewal.
                    val row = checkNotNull(readDodWake())
                    row.copy(grant = grant, rotate = rotate, notice = row.notice.takeIf { renewing && !rotate })
                }
                writeDodWake(next)
                // A lost connection does not end a consent that already stood.
                if (!bound() && !renewing) {
                    clearDodWake()
                    return@disk null
                }
                next
            }
            if (accepted != null && current(visit, ticket)) {
                dodWakeSuppressed = false
                settled()
                // The write itself does not report what the node supports.
                mutable.value = DodWakeStatus(visit, grant, result.copy(standing = offer.standing),
                    rotating = accepted.rotate)
                scheduleExpiry(grant)
                if (accepted.rotate) reconcile(visit, inspect = false)
            }
        } finally {
            // A late response cannot resurrect a disabled or replaced enrollment.
            if (accepted == null && result.authority == offer.authority && result.revision > offer.revision &&
                !stillStanding(previous)
            ) {
                withdraw(native, visit.scope.link, result.revision, result.authority)
            }
        }
    }

    /** The next check repairs the registration of a standing consent that is still saved. */
    private suspend fun stillStanding(previous: DodWakeGrant?): Boolean {
        if (previous?.standing != true) return false
        return try {
            disk { readDodWake()?.let { !it.withdrawn && previous.sameConsent(it.grant) } == true }
        } catch (_: Exception) { false }
    }

    /** The user withdraws the consent, or its enrollment is over. Invalidates
     * pending token requests before any suspension. Local silence is independent
     * of the exact-revision withdrawal on the old link. A standing consent leaves
     * a tombstone until the node has confirmed its end. */
    fun retire(): Job = close(ending = true)

    /** The connection ends, not a standing consent. */
    fun disconnected(): Job = close(ending = false)

    private fun close(ending: Boolean): Job {
        val ticket = fence()
        dodWakeSuppressed = true
        val native = core()
        val visit = DodWakeVisit.of(states.value)
        val link = states.value.dodLinkGeneration
        val previous = mutable.value.grant
        mutable.value = DodWakeStatus(busy = true)
        if (ending || readManualDisconnect(context)) cancelDodWake(context)
        return jobs.launch {
            if (!ending && keep(previous, ticket)) return@launch
            var issue: Int? = null
            var tombstone: DodWakeConsent? = null
            val grant = try {
                disk {
                    val saved = runCatching { readDodWake() }.getOrNull()
                    if (saved?.grant?.standing == true) {
                        val row = saved.copy(rotate = false, notice = null, withdrawn = true)
                        if (runCatching { writeDodWake(row) }.isSuccess) tombstone = row
                    }
                    if (tombstone == null) clearDodWake()
                    saved?.grant ?: previous
                }
            } catch (_: Exception) {
                issue = R.string.dod_alert_save_failed
                previous
            }
            if (grant != null && grant.current(dodWakeNow())) {
                val confirmed = native != null && link != null &&
                    withdraw(native, link, grant.revision, grant.authority)
                // The node itself has ended every registration of a revoked device.
                val over = confirmed || (grant.standing && states.value.phase == ConnectionPhase.REVOKED)
                if (over) {
                    // If this fails, the next check finds nothing to withdraw and erases it.
                    tombstone?.let { row -> runCatching { forget(row) } }
                } else if (issue == null) {
                    issue = if (grant.standing) R.string.dod_wake_permanent_pending else R.string.dod_wake_unconfirmed
                    if (tombstone != null) retryLater(visit, ticket)
                }
            }
            if (ticket == epoch) mutable.value = DodWakeStatus(
                grant = previous.takeIf { issue == R.string.dod_alert_save_failed }, error = issue,
            )
        }
    }

    /** Publish a saved standing consent again after the connection has ended. Only
     * a consent that is known to have an end may be over. An unreadable file proves nothing. */
    private suspend fun keep(previous: DodWakeGrant?, ticket: Long): Boolean {
        val row = try {
            disk { readDodWake() }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (previous?.standing == false) return false
            if (previous == null) {
                if (ticket == epoch) mutable.value = DodWakeStatus()
                return true
            }
            DodWakeConsent(previous)
        }
        if (row?.grant?.standing != true) return false
        if (ticket != epoch) return true
        if (!row.withdrawn) dodWakeSuppressed = false
        mutable.value = DodWakeStatus(
            grant = row.grant.takeUnless { row.withdrawn }, rotating = row.rotate,
            error = R.string.dod_wake_permanent_pending.takeIf { row.withdrawn },
        )
        return true
    }

    private suspend fun withdraw(native: MobileCore, link: ULong, revision: ULong, authority: String) =
        withContext(Dispatchers.IO) {
            try {
                val result = native.dodWakeWithdraw(link, revision, authority)
                result.authority == authority && result.expiresUnix == null
            } catch (_: Exception) { false }
        }

    /** Only the private, unlocked activity can consume a locally minted nonce. */
    suspend fun open(link: String?, visit: DodWakeVisit): DodWakeGrant? = changes.withLock {
        openCurrent(link, visit)
    }

    private suspend fun openCurrent(link: String?, visit: DodWakeVisit): DodWakeGrant? {
        val native = core() ?: return null
        val ticket = epoch
        if (!current(visit, ticket) || dodWakeSuppressed) return null
        var standing = false
        return try {
            val grant = disk {
                val next = readDodWake()?.consume(link, dodWakeNow()) ?: return@disk null
                if (!current(visit, ticket) || next.grant.scopeKey != visit.key.key()) return@disk null
                writeDodWake(next)
                next.grant
            } ?: return null
            standing = grant.standing
            if (!current(visit, ticket) || core() !== native) return null
            val remote = inspected(native, visit)
            if (!current(visit, ticket) || core() !== native) return null
            if (standing) {
                if (grant.held(visit.key.key(), remote)) return grant
                reconcile(visit, inspect = false)
                return null
            }
            if (grant.matches(visit.key.key(), remote, dodWakeNow())) grant else {
                retire()
                null
            }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (current(visit, ticket)) {
                if (standing && error is MobileException.Denied) pause()
                else if (error is MobileException.Denied || error is MobileException.Revoked) retire()
            }
            null
        }
    }
}
