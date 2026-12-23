package dev.harw.mobile

import android.app.NotificationManager
import android.app.job.JobInfo
import android.app.job.JobParameters
import android.app.job.JobScheduler
import android.app.job.JobService
import android.content.ComponentName
import android.content.Context
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.ConnectionPhase

private const val AccessJobId = 7412
private const val AccessJobPeriodMs = 30 * 60_000L

/** Well below the time Android gives a job, so that closing always fits in. */
private const val AccessCheckMs = 4 * 60_000L
private const val AccessCloseAttempts = 5
private const val AccessCloseWaitMs = 3_000L

/**
 * Who owns the connection the periodic check opened. As soon as anybody else wants it, the check
 * lets go and never closes it. Main thread only.
 */
internal class AccessCheckLease {
    private var opened = false
    private var adopted = false
    private val mutableClosing = MutableStateFlow(false)

    /** While true, a connect would find the old connection and do nothing. Wait for false first. */
    val closing: StateFlow<Boolean> = mutableClosing.asStateFlow()

    val held: Boolean get() = opened && !adopted

    fun open() {
        opened = true
        adopted = false
    }

    fun adopt() {
        adopted = true
    }

    /** True only for a connection that still belongs to the check. */
    fun beginClose(): Boolean {
        val own = held
        opened = false
        if (own) mutableClosing.value = true
        return own
    }

    fun closed() {
        mutableClosing.value = false
    }
}

internal val accessCheckLease = AccessCheckLease()

/** Every condition alone keeps the check from connecting. */
internal fun accessCheckAllowed(
    auto: Boolean, manualDisconnect: Boolean, wanted: Boolean, routeReady: Boolean, state: WorkspaceState,
): Boolean = auto && !manualDisconnect && wanted && routeReady && state.canSetUp && state.profileReady &&
    !state.hasConnection && !state.stopping && state.phase != ConnectionPhase.REVOKED

/** Outlives one job service, because closing must finish after Android stopped the job. */
private val accessCheckScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)

/**
 * Looks while the phone has no connection: for new device requests on an owner phone, and for news of
 * the assistants whose notices are switched on. Android decides when it runs. Decides nothing.
 */
internal class AccessRequestCheckJob : JobService() {
    private var run: Job? = null

    override fun onStartJob(params: JobParameters): Boolean {
        val app = application as HarwApplication
        run = accessCheckScope.launch {
            try {
                checkAccessRequests(app)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                // The next period tries again.
            }
            // Android already knows about a job that it stopped itself.
            if (isActive) jobFinished(params, false)
        }
        return true
    }

    override fun onStopJob(params: JobParameters): Boolean {
        run?.cancel()
        run = null
        return false
    }

    companion object {
        fun schedule(context: Context) {
            val scheduler = context.getSystemService(JobScheduler::class.java) ?: return
            if (scheduler.getPendingJob(AccessJobId) != null) return
            scheduler.schedule(
                JobInfo.Builder(AccessJobId, ComponentName(context, AccessRequestCheckJob::class.java))
                    .setPeriodic(AccessJobPeriodMs)
                    .setRequiredNetworkType(JobInfo.NETWORK_TYPE_ANY)
                    .setPersisted(true)
                    .build(),
            )
        }

        /** The phone is no owner or was disconnected by hand. The check stays for the notices of an assistant. */
        fun cancel(context: Context) {
            val app = context.applicationContext as HarwApplication
            accessCheckScope.launch {
                // An unreadable list may hold a consent, so only a certain no cancels.
                if (!readManualDisconnect(app) && personalUiaAlertsWanted(app, app.connection) != false) return@launch
                app.getSystemService(JobScheduler::class.java)?.cancel(AccessJobId)
            }
        }
    }
}

private suspend fun checkAccessRequests(app: HarwApplication) {
    val manager = app.getSystemService(NotificationManager::class.java) ?: return
    val connection = app.connection
    // An earlier check that Android stopped can still be closing.
    accessCheckLease.closing.first { !it }
    val loaded = connection.state.first { !it.setupPending }
    val scope = accessScope(loaded) ?: return
    val profile = loaded.profile ?: return
    val visit = loaded.profileVisit() ?: return
    val memory = withContext(Dispatchers.IO) { accessMemoryStore(app).read(scope) }
    if (!readAutoConnect(app) || readManualDisconnect(app)) return
    val alerts = !knownOwner(memory, connection.state.value.deviceNodeId) &&
        personalUiaAlertsWanted(app, connection, load = true) == true
    // From here to connect() nothing suspends, so nobody else can start a connection in between.
    val state = connection.state.value
    if (state.profileVisit() != visit || state.profile != profile) return
    val owner = knownOwner(memory, state.deviceNodeId)
    // Without its protected route connect() would write an error the user sees later.
    val routeReady = !connection.requiresProtectedChat(profile) || HarwVpnService.readyForChat(visit)
    if (!accessCheckAllowed(
            readAutoConnect(app), readManualDisconnect(app), owner || alerts, routeReady, state,
        )
    ) return
    accessCheckLease.open()
    var started = false
    try {
        started = connection.connect(expected = visit)
        if (!started) return
        withTimeoutOrNull(AccessCheckMs) {
            val settled = connection.state.first {
                it.online || it.phase in setOf(ConnectionPhase.FAILED, ConnectionPhase.REVOKED, ConnectionPhase.DISCONNECTED)
            }
            if (settled.phase == ConnectionPhase.REVOKED) {
                endAccessAlerts(app, manager, scope)
                return@withTimeoutOrNull
            }
            val live = accessLive(settled) ?: return@withTimeoutOrNull
            // An adopted connection is watched by the connection service.
            if (accessCheckLease.held && live.visit == visit && live.scope == scope) {
                if (owner) checkAccessPage(app, connection, manager, live, pages = 1)
                // A due renewal of the security reminders uses this connection as well.
                connection.dodWake.settle()
                // Only over the Onion route, like the page of the assistant.
                if (accessCheckLease.held) personalUiaSource(connection.state.value)?.let {
                    checkPersonalUiaAlerts(app, connection, manager, it)
                }
            }
        }
    } finally {
        withContext(NonCancellable) { closeAccessCheck(connection, started) }
    }
}

/**
 * Closes only what the check opened. HarwConnection.disconnect() is for the user: it also ends an
 * older 24 hour consent for security messages. The native close is enough, and the connection's own status reading then
 * reports it. It also runs after a failure, because a new network would otherwise restart the attempt.
 */
private suspend fun closeAccessCheck(connection: HarwConnection, started: Boolean) {
    if (!accessCheckLease.beginClose()) return
    try {
        if (!started) return
        for (attempt in 1..AccessCloseAttempts) {
            try {
                val core = connection.fleetCore()
                withContext(Dispatchers.IO) { core.disconnect() }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                // Connecting can reach the core later than this close.
            }
            val closed = withTimeoutOrNull(AccessCloseWaitMs) { connection.state.first { !it.hasConnection } }
            if (closed != null) return
        }
    } finally {
        accessCheckLease.closed()
    }
}
