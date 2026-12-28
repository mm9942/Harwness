package dev.harw.mobile

import android.content.pm.PackageManager
import android.os.Binder
import android.os.Looper
import android.os.SystemClock
import android.os.Process
import android.os.UserHandle
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.LifecycleOwner
import androidx.lifecycle.lifecycleScope
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.collect
import kotlinx.coroutines.launch
import java.io.Closeable
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileAppOwnerVisit
import uniffi.harw_mobile_ffi.MobileJobRegistration

// Both values must come from a reviewed owner record, never from the intent.
internal data class InstalledAppPin(val packageName: String, val currentSigner: String)

// Current signer, never a historical signing ancestor. Reject shared UIDs even
// if package visibility would hide another member from getPackagesForUid.
internal fun matchesAppCaller(
    uid: Int,
    names: List<String>,
    sharedUid: Boolean,
    installedUid: Int,
    signer: String,
    expectedSigner: String,
    expectedPackage: String,
): Boolean = uid > 0 && uid == installedUid && !sharedUid &&
    expectedPackage.isNotBlank() && names.singleOrNull() == expectedPackage &&
    Regex("[0-9a-f]{64}").matches(expectedSigner) &&
    expectedSigner.any { it != '0' } && signer == expectedSigner

// Capture on the synchronous incoming Binder stack, before clearing calling
// identity or posting to another thread. No UID, package, pin or token from IPC.
internal class IncomingApp private constructor(
    internal val uid: Int,
    internal val packageName: String,
    internal val signer: String,
    private val installedAt: Long,
    private val updatedAt: Long,
) {
    private val claimed = AtomicBoolean()
    internal val observation = InstalledAppObservation(uid, packageName, signer, installedAt, updatedAt)

    companion object {
        // The expected digest must come from owner-controlled installation policy.
        // No configured signer means no caller. Never learn it on first contact.
        fun capture(app: HarwApplication, owner: InstalledAppPin): IncomingApp? {
            val uid = Binder.getCallingUid()
            if (uid == Process.myUid() || UserHandle.getUserHandleForUid(uid) != Process.myUserHandle()) return null
            return inspect(app.packageManager, uid, owner)
        }

        // A foreground owner can pin the installed package before it receives
        // a Binder call. This observation is deliberately not a claimable caller.
        @Suppress("DEPRECATION")
        fun observeReviewedInstall(app: HarwApplication, owner: InstalledAppPin): InstalledAppObservation? {
            val pm = app.packageManager
            val uid = try { pm.getPackageInfo(owner.packageName, 0).applicationInfo?.uid }
                catch (_: Exception) { null } ?: return null
            if (uid == Process.myUid() || UserHandle.getUserHandleForUid(uid) != Process.myUserHandle()) return null
            return inspect(pm, uid, owner)?.observation
        }

        @Suppress("DEPRECATION")
        private fun inspect(pm: PackageManager, uid: Int, owner: InstalledAppPin): IncomingApp? {
            val packageName = owner.packageName
            val pin = owner.currentSigner
            if (packageName.isBlank()) return null
            return try {
                val names = pm.getPackagesForUid(uid)?.toList() ?: return null
                if (names.singleOrNull() != packageName) return null
                // Use one PackageInfo snapshot for signer, UID and install epoch.
                val info = pm.getPackageInfo(packageName, PackageManager.GET_SIGNING_CERTIFICATES)
                val installedUid = info.applicationInfo?.uid ?: return null
                val signers = info.signingInfo?.apkContentsSigners ?: return null
                val current = signers.map { signer ->
                    MessageDigest.getInstance("SHA-256").digest(signer.toByteArray()).joinToString("") { "%02x".format(it) }
                }.sorted().joinToString(",")
                if (!matchesAppCaller(uid, names, info.sharedUserId != null, installedUid, current, pin, packageName) ||
                    info.firstInstallTime <= 0L || info.lastUpdateTime < info.firstInstallTime ||
                    pm.getPackagesForUid(uid)?.toList() != names) return null
                IncomingApp(uid, packageName, pin, info.firstInstallTime, info.lastUpdateTime)
            } catch (_: PackageManager.NameNotFoundException) {
                null
            } catch (_: RuntimeException) {
                null
            }
        }
    }

    internal fun claim(): Boolean = claimed.compareAndSet(false, true)

    internal fun sameInstall(other: IncomingApp): Boolean =
        observation == other.observation

    internal fun unchanged(app: HarwApplication): Boolean {
        val now = inspect(app.packageManager, uid, InstalledAppPin(packageName, signer)) ?: return false
        return installedAt == now.installedAt && updatedAt == now.updatedAt
    }
}

internal fun WorkspaceState.appOwnerScope(): OverviewVisit? {
    if (local || !online || activeRoute != ConnectionRoute.ONION || deviceNodeId.isNullOrBlank()) return null
    val visit = overviewVisit() ?: return null
    return visit.takeIf { it.profile != null && it.owner.isNotBlank() }
}

// Owner-side prerequisite only. Never expose the visit, core, identity or
// callbacks to the requesting app. Membership, user decision, exact session,
// operation and native issuer evidence remain independent requirements.
internal class AndroidAppOwnerVisit private constructor(
    private val app: HarwApplication,
    private val lifecycle: Lifecycle,
    private val caller: IncomingApp,
    private val connection: HarwConnection,
    private val scope: OverviewVisit,
    private val pin: MobileAppOwnerVisit,
) : LifecycleEventObserver, Closeable {
    private var closed = false
    private var monitor: Job? = null

    private fun watch(owner: LifecycleOwner) {
        if (monitor != null || closed) return
        monitor = owner.lifecycleScope.launch(start = kotlinx.coroutines.CoroutineStart.LAZY) {
            connection.state.collect { state ->
                if (state.appOwnerScope() != scope) close()
            }
        }
        monitor?.start()
    }

    companion object {
        // Called on Main by the foreground owner after the local approval UI
        // captured the exact visit. A profile document alone cannot open it.
        suspend fun open(
            app: HarwApplication,
            lifecycle: Lifecycle,
            caller: IncomingApp,
            reviewed: OverviewVisit,
        ): AndroidAppOwnerVisit? {
            check(Looper.myLooper() == Looper.getMainLooper())
            if (!caller.claim() || lifecycle.currentState != Lifecycle.State.RESUMED) return null
            val connection = app.existingConnection ?: return null
            val state = connection.state.value
            if (state.appOwnerScope() != reviewed) return null
            val profile = state.profile ?: return null
            val device = state.deviceNodeId ?: return null
            val profileId = reviewed.profile?.id ?: return null
            val acquired = AtomicReference<MobileAppOwnerVisit?>()
            var transferred = false
            var interrupted = false
            val fence = LifecycleEventObserver { _, event ->
                if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_DESTROY) interrupted = true
            }
            lifecycle.addObserver(fence)
            try {
                val ok = connection.overviewCall(reviewed) { native, link ->
                    if (!caller.unchanged(app)) return@overviewCall false
                    val visit = native.pinAppOwnerVisit(
                        link, device, profile.serverNodeId, profile.serverPublicKeyHex,
                        caller.uid.toUInt(), caller.packageName, caller.signer, profileId,
                    ) ?: return@overviewCall false
                    acquired.set(visit)
                    native.appOwnerVisitCurrent(visit, caller.uid.toUInt(), caller.packageName, caller.signer, profileId)
                }.getOrNull() == true
                val pin = acquired.get() ?: return null
                if (!ok || interrupted || lifecycle.currentState != Lifecycle.State.RESUMED ||
                    app.existingConnection !== connection || connection.state.value.appOwnerScope() != reviewed
                ) return null
                val visit = AndroidAppOwnerVisit(app, lifecycle, caller, connection, reviewed, pin)
                lifecycle.addObserver(visit)
                transferred = true
                if (visit.closed) return null
                if (!pin.markForeground()) {
                    visit.close()
                    return null
                }
                return visit
            } finally {
                lifecycle.removeObserver(fence)
                if (!transferred) acquired.get()?.let { release(it) }
            }
        }

        private fun release(pin: MobileAppOwnerVisit) {
            try { pin.retire() } finally { pin.destroy() }
        }
    }

    private fun foreground(): Boolean = !closed && lifecycle.currentState == Lifecycle.State.RESUMED &&
        app.existingConnection === connection && connection.state.value.appOwnerScope() == scope

    // Run admission and sealed intent lookup on the existing connection's IO
    // path. The native owner rechecks the actual link, app and job itself.
    internal suspend fun attachJob(expected: OverviewVisit, handle: MobileJobRegistration): Boolean {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (expected != scope || !stillCurrent() || !foreground()) return false
        val installed = connection.overviewCall(scope) { native, _ ->
            caller.unchanged(app) && native.attachReviewedJob(pin, handle) && caller.unchanged(app)
        }.getOrNull() == true
        return installed && stillCurrent()
    }

    // A veto on an independently approved, current installation and job.
    // No Binder argument selects the work, the reference or the destination.
    internal fun seriesPrompt(): String? {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (!foreground() || !caller.unchanged(app)) return null
        return pin.seriesReadPrompt()
    }

    internal suspend fun answerSeries(accept: Boolean): Boolean {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (closed) return false
        if (!accept) return pin.answerSeriesRead(false)
        if (!stillCurrent() || closed || !caller.unchanged(app)) return false
        return pin.answerSeriesRead(true)
    }

    // Invoke synchronously on each incoming Binder transaction before dispatch
    // to Main. This one-shot observation is only an additional deny fence.
    // The owner must associate it with the immutable typed action under review.
    internal fun incomingAction(): IncomingAction? = IncomingAction.capture(this)

    internal class IncomingAction private constructor(
        private val visit: AndroidAppOwnerVisit,
        private val captured: IncomingApp,
        private val started: Long,
    ) {
        companion object {
            internal fun capture(visit: AndroidAppOwnerVisit): IncomingAction? {
                val caller = visit.caller
                val fresh = IncomingApp.capture(
                    visit.app, InstalledAppPin(caller.packageName, caller.signer),
                ) ?: return null
                if (!fresh.sameInstall(caller)) return null
                return IncomingAction(visit, fresh, SystemClock.elapsedRealtime())
            }
        }

        // The signer also requires an independent, exact owner decision.
        suspend fun consumeForReview(): Boolean {
            check(Looper.myLooper() == Looper.getMainLooper())
            if (!captured.claim() || !captured.sameInstall(visit.caller) ||
                SystemClock.elapsedRealtime() - started !in 0L until 30_000L ||
                !captured.unchanged(visit.app) || !visit.stillCurrent()
            ) return false
            return SystemClock.elapsedRealtime() - started in 0L until 30_000L &&
                captured.unchanged(visit.app) && visit.foreground()
        }
    }

    // Call at review and delivery. A positive response is a point-in-time
    // observation. Native dispatch must still validate its own lease and grant.
    suspend fun stillCurrent(): Boolean {
        check(Looper.myLooper() == Looper.getMainLooper())
        var valid = false
        try {
            if (!foreground()) return false
            valid = connection.overviewCall(scope) { native, _ ->
                caller.unchanged(app) && native.appOwnerVisitCurrent(
                    pin, caller.uid.toUInt(), caller.packageName, caller.signer, scope.profile?.id ?: return@overviewCall false,
                )
            }.getOrNull() == true && foreground()
            return valid
        } finally {
            if (!valid) close()
        }
    }

    override fun onStateChanged(source: LifecycleOwner, event: Lifecycle.Event) {
        if (event == Lifecycle.Event.ON_RESUME) watch(source)
        if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_DESTROY) close()
    }

    override fun close() {
        check(Looper.myLooper() == Looper.getMainLooper())
        if (closed) return
        closed = true
        monitor?.cancel()
        lifecycle.removeObserver(this)
        release(pin)
    }
}
