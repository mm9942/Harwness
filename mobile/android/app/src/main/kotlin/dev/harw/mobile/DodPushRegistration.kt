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
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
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

/** Main-owned state. A separate lock serializes registration changes without
 * holding the shared device storage lock during either provider or node IO. */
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

    init {
        jobs.launch {
            var selected: SavedSessionProfile? = null
            states.map { it.profileCatalog.active to DodWakeVisit.of(it) }.distinctUntilChanged().collect { (row, visit) ->
                // Removing the final profile offline does not pass through
                // disconnect(). Fence old reads even when both visits are null.
                if (selected != null && selected != row) {
                    ++epoch
                    expiry?.cancel()
                    cancelDodWake(context)
                    mutable.value = DodWakeStatus()
                }
                selected = row
                if (row == null) return@collect
                reconcile(visit, inspect = false)
            }
        }
    }

    private suspend fun <T> disk(action: DeviceStore.() -> T): T = withContext(Dispatchers.IO) {
        SharedStorageLock.withLock { store.action() }
    }

    private fun current(visit: DodWakeVisit?, ticket: Long) =
        ticket == epoch && visit == DodWakeVisit.of(states.value) && !readManualDisconnect(context)

    private fun scheduleExpiry(grant: DodWakeGrant?) {
        expiry?.cancel()
        if (grant == null || !grant.current(dodWakeNow())) return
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

    private fun reconcile(visit: DodWakeVisit?, inspect: Boolean) {
        val ticket = epoch
        jobs.launch {
            changes.withLock {
                if (!current(visit, ticket)) return@withLock
                mutable.value = mutable.value.copy(visit = visit, busy = true, offer = null)
                try {
                    val saved = disk { readDodWake() }
                    if (!current(visit, ticket)) return@withLock
                    val grant = saved?.grant
                    val expired = grant != null && !grant.current(dodWakeNow())
                    val active = grant?.takeUnless { expired }
                    mutable.value = DodWakeStatus(visit, active, rotating = saved?.rotate == true, busy = true,
                        error = R.string.dod_wake_expired.takeIf { expired })
                    scheduleExpiry(active)
                    if (visit == null || (active == null && !inspect)) return@withLock
                    val native = core() ?: return@withLock
                    val remote = withContext(Dispatchers.IO) { native.dodWakeInspect(visit.scope.link) }
                    if (!current(visit, ticket) || core() !== native) return@withLock
                    if (active != null && !active.matches(visit.key.key(), remote, dodWakeNow())) {
                        disk { clearDodWake() }
                        if (current(visit, ticket)) mutable.value = DodWakeStatus(visit, offer = remote,
                            error = R.string.dod_wake_changed)
                        return@withLock
                    }
                    mutable.value = mutable.value.copy(offer = remote)
                    if (active != null && saved?.rotate == true && dodWakeDeliveryAllowed(context)) {
                        register(visit, native, ticket, remote, active)
                    }
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    if (current(visit, ticket)) {
                        if (mutable.value.grant != null &&
                            (error is MobileException.Denied || error is MobileException.Revoked)) {
                            retire()
                        }
                        mutable.value = mutable.value.copy(offer = null, error = R.string.dod_wake_unavailable)
                    }
                } finally {
                    if (ticket == epoch) mutable.value = mutable.value.copy(busy = false)
                }
            }
        }
    }

    fun enable(visit: DodWakeVisit, expected: DodWakeStatus) {
        val ticket = epoch
        val native = core() ?: return
        val offer = expected.offer ?: return
        if (expected !== mutable.value || expected.visit != visit || expected.busy ||
            expected.grant != null || !current(visit, ticket)
        ) return
        jobs.launch {
            changes.withLock {
                if (expected !== mutable.value || !current(visit, ticket) || core() !== native) return@withLock
                mutable.value = expected.copy(busy = true, error = null)
                try {
                    register(visit, native, ticket, offer, null)
                } catch (error: Exception) {
                    if (error is CancellationException) throw error
                    if (current(visit, ticket)) mutable.value = mutable.value.copy(
                        offer = null, error = R.string.dod_wake_failed,
                    )
                } finally {
                    if (ticket == epoch) mutable.value = mutable.value.copy(busy = false)
                }
            }
        }
    }

    private suspend fun register(
        visit: DodWakeVisit, native: MobileCore, ticket: Long, offer: MobileDodWakeState, previous: DodWakeGrant?,
    ) {
        fun bound() = current(visit, ticket) && native === core() && dodWakeDeliveryAllowed(context)
        val key = visit.key.key()
        fun DeviceStore.admitted(): Boolean {
            if (!bound() || hasPendingReset() || !hasSavedIdentity() ||
                readSessionProfiles().active != states.value.profileCatalog.active
            ) return false
            val row = readDodWake()
            return if (previous == null) row == null || !row.grant.current(dodWakeNow())
            else row != null && row.grant == previous && row.rotate && previous.matches(key, offer, dodWakeNow())
        }

        check(disk { admitted() })
        val tokenEpoch = dodWakeTokenEpoch.get()
        val result = withContext(Dispatchers.IO) {
            // Before any provider access, recheck the grant shown to the user.
            check(bound() && native.dodWakeInspect(visit.scope.link) == offer && bound())
            val token = Tasks.await(FirebaseMessaging.getInstance().token, 12, TimeUnit.SECONDS)
            check(validDodWakeToken(token) && disk { admitted() } && bound())
            native.dodWakeRegister(visit.scope.link, offer.revision, offer.authority, token)
        }
        var accepted: DodWakeConsent? = null
        try {
            val grant = checkNotNull(DodWakeGrant.accepted(key, offer, result, dodWakeNow(), previous))
            accepted = disk {
                if (!admitted()) return@disk null
                val rotate = dodWakeTokenEpoch.get() != tokenEpoch
                val next = if (previous == null) DodWakeConsent(grant, rotate = rotate)
                else checkNotNull(readDodWake()).copy(grant = grant, rotate = rotate, notice = null)
                writeDodWake(next)
                if (!bound()) {
                    clearDodWake()
                    return@disk null
                }
                next
            }
            if (accepted != null && current(visit, ticket)) {
                dodWakeSuppressed = false
                mutable.value = DodWakeStatus(visit, grant, result, rotating = accepted.rotate)
                scheduleExpiry(grant)
                if (accepted.rotate) reconcile(visit, inspect = false)
            }
        } finally {
            // A late response cannot resurrect a disabled or replaced enrollment.
            if (accepted == null && result.authority == offer.authority && result.revision > offer.revision) {
                withdraw(native, visit.scope.link, result.revision, result.authority)
            }
        }
    }

    /** Invalidate pending token requests before any suspension. Local deletion
     * is independent of the best-effort, exact-revision withdrawal on the old link. */
    fun retire(): Job {
        val ticket = ++epoch
        dodWakeSuppressed = true
        expiry?.cancel()
        val native = core()
        val link = states.value.dodLinkGeneration
        val previous = mutable.value.grant
        mutable.value = DodWakeStatus(busy = true)
        cancelDodWake(context)
        return jobs.launch {
            var issue: Int? = null
            val grant = try {
                disk {
                    val saved = runCatching { readDodWake()?.grant }.getOrNull()
                    clearDodWake()
                    saved ?: previous
                }
            } catch (_: Exception) {
                issue = R.string.dod_alert_save_failed
                previous
            }
            if (grant != null && grant.current(dodWakeNow())) {
                if (native == null || link == null || !withdraw(native, link, grant.revision, grant.authority)) {
                    if (issue == null) issue = R.string.dod_wake_unconfirmed
                }
            }
            if (ticket == epoch) mutable.value = DodWakeStatus(
                grant = previous.takeIf { issue == R.string.dod_alert_save_failed }, error = issue,
            )
        }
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
        return try {
            val grant = disk {
                val next = readDodWake()?.consume(link, dodWakeNow()) ?: return@disk null
                if (!current(visit, ticket) || next.grant.scopeKey != visit.key.key()) return@disk null
                writeDodWake(next)
                next.grant
            } ?: return null
            if (!current(visit, ticket) || core() !== native) return null
            val remote = withContext(Dispatchers.IO) { native.dodWakeInspect(visit.scope.link) }
            if (!current(visit, ticket) || core() !== native) return null
            if (grant.matches(visit.key.key(), remote, dodWakeNow())) grant else {
                retire()
                null
            }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            if (current(visit, ticket) && (error is MobileException.Denied || error is MobileException.Revoked)) retire()
            null
        }
    }
}
