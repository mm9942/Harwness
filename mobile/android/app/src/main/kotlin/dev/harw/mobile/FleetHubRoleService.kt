package dev.harw.mobile

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileFleetHubCustody
import uniffi.harw_mobile_ffi.MobileFleetHubOwner
import uniffi.harw_mobile_ffi.MobileFleetHubOwnerException
import uniffi.harw_mobile_ffi.MobileFleetHubPhase
import uniffi.harw_mobile_ffi.MobileFleetHubReview
import uniffi.harw_mobile_ffi.MobileFleetHubReviewKind
import uniffi.harw_mobile_ffi.MobileFleetHubStart
import uniffi.harw_mobile_ffi.MobileFleetHubStatus
import uniffi.harw_mobile_ffi.MobileFleetHubWorker
import uniffi.harw_mobile_ffi.MobileFleetWorkerProof
import uniffi.harw_mobile_ffi.ServerProfile

internal data class FleetRoleUiState(
    val serviceRequested: Boolean = false,
    val stopping: Boolean = false,
    val busy: Boolean = false,
    val review: MobileFleetHubReview? = null,
    val status: MobileFleetHubStatus? = null,
    val ended: MobileFleetHubPhase? = null,
    val error: String? = null,
)

internal data class FleetWorkerReview(val ticket: FleetRoleLaunchGate.Ticket, val proof: MobileFleetWorkerProof) {
    val binding: FleetWorkerBinding get() = with(proof) {
        FleetWorkerBinding(origin.fleet, origin.node, origin.pin, origin.onion, origin.generation,
            worker.node, worker.pin, worker.onion)
    }
}

/** Main-thread Android lifecycle owner. No source, action or credential is accepted from an Intent. */
internal object FleetRoleSession {
    private val gate = FleetRoleLaunchGate()
    // Own the role through native cleanup even if Android destroys its Service.
    private val publicationScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val mutable = MutableStateFlow(FleetRoleUiState())
    val state = mutable.asStateFlow()
    private var selected: FleetRoleLaunchGate.Ticket? = null
    private var mounted: Mounted? = null
    private var startControl: MobileFleetHubStart? = null

    private data class Mounted(val ticket: FleetRoleLaunchGate.Ticket, val owner: MobileFleetHubOwner, val scope: CoroutineScope,
        val app: Context)

    fun start(activity: Activity, origin: String) {
        val lifecycle = (activity as? LifecycleOwner)?.lifecycle ?: return
        if (activity.isFinishing || lifecycle.currentState != Lifecycle.State.RESUMED) return
        val ticket = gate.offer(origin) ?: return
        selected = ticket
        mutable.value = FleetRoleUiState(serviceRequested = true)
        try {
            ContextCompat.startForegroundService(activity, Intent(activity, FleetHubRoleService::class.java)
                .setAction(FleetHubRoleService.Start).putExtra(FleetHubRoleService.Ticket, ticket.id))
        } catch (_: Exception) {
            finish(ticket, null, activity.harwDisplayContext().getString(R.string.small_screen_fleet_start_denied))
        }
    }

    fun claim(id: String?) = gate.claim(id)

    fun active(ticket: FleetRoleLaunchGate.Ticket) = gate.active(ticket)

    fun ownPublication(work: suspend () -> Unit) {
        publicationScope.launch { work() }
    }

    fun beginNativeStart(ticket: FleetRoleLaunchGate.Ticket, control: MobileFleetHubStart): Boolean {
        if (!gate.beginNativeStart(ticket)) return false
        startControl = control
        return true
    }

    fun nativeStartReturned(ticket: FleetRoleLaunchGate.Ticket, owner: Boolean) {
        check(gate.nativeStartReturned(ticket, owner))
    }

    suspend fun reviewWorker(
        context: Context, worker: MobileFleetHubWorker, profile: ServerProfile,
    ): FleetWorkerReview {
        val running = checkNotNull(mounted) {
            context.harwDisplayContext().getString(R.string.small_screen_fleet_publication_required)
        }
        check(active(running.ticket))
        val proof = withContext(Dispatchers.IO) { running.owner.reviewWorkerSession(worker, profile) }
        check(mounted === running && active(running.ticket)) {
            context.harwDisplayContext().getString(R.string.small_screen_fleet_role_changed)
        }
        return FleetWorkerReview(running.ticket, proof)
    }

    fun bind(
        ticket: FleetRoleLaunchGate.Ticket, owner: MobileFleetHubOwner, scope: CoroutineScope, context: Context,
    ): Boolean {
        if (!active(ticket)) return false
        mounted = Mounted(ticket, owner, scope, context.applicationContext)
        return true
    }

    fun update(ticket: FleetRoleLaunchGate.Ticket, status: MobileFleetHubStatus) {
        if (!active(ticket)) return
        val old = mutable.value
        val retainedReview = old.review?.takeIf {
            status.origin == it.origin && when (it.kind) {
                MobileFleetHubReviewKind.HANDOVER -> status.phase == MobileFleetHubPhase.PREPARED
                MobileFleetHubReviewKind.CANDIDATE_ENROLLMENT -> status.canRequestCandidateGrant
            }
        }
        mutable.value = old.copy(status = status, review = retainedReview)
    }

    fun clearStatus(ticket: FleetRoleLaunchGate.Ticket) {
        if (active(ticket)) mutable.value = mutable.value.copy(status = null, review = null)
    }

    fun stop(id: String? = selected?.id) {
        val ticket = selected ?: return
        if (id != ticket.id || !gate.requestStop(ticket)) return
        mutable.value = mutable.value.copy(stopping = true, busy = false, status = null, review = null)
        startControl?.cancel()
    }

    fun finish(
        ticket: FleetRoleLaunchGate.Ticket,
        ended: MobileFleetHubPhase?,
        error: String?,
        completion: FleetRoleLaunchGate.Completion = FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER,
    ) {
        if (!gate.finish(ticket, completion)) return
        releasePublicationReferences()
        selected = null
        mutable.value = FleetRoleUiState(ended = ended, error = error)
    }

    fun teardownUnconfirmed(ticket: FleetRoleLaunchGate.Ticket) {
        if (!gate.markUnconfirmed(ticket)) return
        startControl?.cancel()
        releasePublicationReferences()
        mutable.value = FleetRoleUiState(
            serviceRequested = true,
            stopping = true,
            ended = MobileFleetHubPhase.TEARDOWN_UNCONFIRMED,
        )
    }

    private fun releasePublicationReferences() {
        mounted = null
        startControl?.destroy()
        startControl = null
    }

    fun dismissReview() { mutable.value = mutable.value.copy(review = null) }

    fun prepare() = action { owner -> owner.prepareHandover() }

    fun prepareEnrollment() = action { owner -> owner.prepareCandidateEnrollment() }

    fun confirm(review: MobileFleetHubReview) {
        if (mutable.value.review != review) return
        dismissReview()
        action { owner ->
            when (review.kind) {
                MobileFleetHubReviewKind.HANDOVER -> owner.confirmHandover(review.id)
                MobileFleetHubReviewKind.CANDIDATE_ENROLLMENT -> owner.confirmCandidateEnrollment(review.id)
            }
            null
        }
    }

    fun recover() = action { owner ->
        owner.recoverHandover()
        null
    }

    fun prepareAddressChange() = action { owner -> owner.prepareAddressChange(); null }

    fun commitAddressChange(id: String) = action { owner -> owner.commitAddressChange(id); null }

    fun abortAddressChange(id: String) = action { owner -> owner.abortAddressChange(id); null }

    private fun action(work: suspend (MobileFleetHubOwner) -> MobileFleetHubReview?) {
        val running = mounted ?: return
        if (!active(running.ticket) || mutable.value.busy) return
        mutable.value = mutable.value.copy(busy = true, error = null)
        running.scope.launch {
            try {
                val value = work(running.owner)
                if (active(running.ticket) && value != null) {
                    mutable.value = mutable.value.copy(review = value)
                }
            } catch (error: CancellationException) {
                throw error
            } catch (error: Exception) {
                if (active(running.ticket)) {
                    mutable.value = mutable.value.copy(error = error.message
                        ?: running.app.harwDisplayContext().getString(R.string.small_screen_fleet_request_unavailable))
                }
            } finally {
                if (active(running.ticket)) mutable.value = mutable.value.copy(busy = false)
            }
        }
    }
}

internal class FleetHubRoleService : Service() {
    private var ticket: FleetRoleLaunchGate.Ticket? = null
    private var serviceScope: CoroutineScope? = null
    private var destroyed = false
    private var foreground = false
    private var latestStart = 0
    private lateinit var notifications: NotificationManager

    override fun onCreate() {
        super.onCreate()
        notifications = checkNotNull(getSystemService(NotificationManager::class.java))
        notifications.createNotificationChannel(NotificationChannel(
            Channel, harwDisplayContext().getString(R.string.small_screen_fleet_hub), NotificationManager.IMPORTANCE_LOW))
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        latestStart = startId
        if (intent?.action == Stop) {
            FleetRoleSession.stop(intent.getStringExtra(Ticket))
            if (ticket == null) stopSelfResult(startId)
            return START_NOT_STICKY
        }
        if (ticket != null) return START_NOT_STICKY
        val accepted = if (intent?.action == Start) FleetRoleSession.claim(intent.getStringExtra(Ticket)) else null
        if (accepted == null || !FleetRoleSession.active(accepted)) {
            accepted?.let { FleetRoleSession.finish(it, null, null) }
            stopSelfResult(startId)
            return START_NOT_STICKY
        }
        ticket = accepted
        try {
            val type = if (Build.VERSION.SDK_INT >= 34) ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE else 0
            ServiceCompat.startForeground(this, NotificationId, notification(accepted, harwDisplayContext().getString(R.string.fleet_screen_phase_starting)), type)
            foreground = true
        } catch (_: Exception) {
            FleetRoleSession.finish(accepted, null, harwDisplayContext().getString(R.string.small_screen_fleet_start_denied))
            closeForeground(accepted)
            return START_NOT_STICKY
        }
        val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
        serviceScope = scope
        FleetRoleSession.ownPublication { supervise(accepted, scope) }
        return START_NOT_STICKY
    }

    private suspend fun supervise(accepted: FleetRoleLaunchGate.Ticket, scope: CoroutineScope) {
        var networks: FleetPublisherNetworks? = null
        var custody: MobileFleetHubCustody? = null
        var native: MobileFleetHubOwner? = null
        var nativeAttempted = false
        var terminalStage: MobileFleetHubPhase? = null
        var detail: String? = null
        try {
            val app = application as HarwApplication
            val core = app.connection.fleetCore()
            if (!FleetRoleSession.active(accepted)) return
            val keys = withContext(Dispatchers.IO) { core.androidFleetHubKeyCustody(app) }
            custody = keys
            if (!FleetRoleSession.active(accepted)) return
            networks = FleetPublisherNetworks(app)
            networks.refresh()
            val control = MobileFleetHubStart()
            if (!FleetRoleSession.beginNativeStart(accepted, control)) {
                control.destroy()
                return
            }
            nativeAttempted = true
            val owner = try {
                // The JNI call may block. Do not lose its returned owner on
                // dispatcher handoff after a withdrawal or destruction.
                withContext(NonCancellable) {
                    withContext(Dispatchers.IO) {
                        core.startFleetHubRole(
                            keys, app.noBackupFilesDir.path, accepted.origin, control,
                        )
                    }
                }
            } catch (error: MobileFleetHubOwnerException) {
                FleetRoleSession.nativeStartReturned(accepted, owner = false)
                nativeAttempted = false
                throw error
            }
            native = owner
            FleetRoleSession.nativeStartReturned(accepted, owner = true)
            if (FleetRoleSession.bind(accepted, owner, scope, applicationContext)) {
                observe(accepted, owner, scope)
            } else {
                owner.stopPublication()
            }
            terminalStage = owner.awaitStopped()
        } catch (error: CancellationException) {
            FleetRoleSession.stop(accepted.id)
            throw error
        } catch (error: Exception) {
            if (FleetRoleSession.active(accepted)) {
                detail = error.message
                    ?: harwDisplayContext().getString(R.string.small_screen_fleet_service_unavailable)
            }
        } finally {
            scope.cancel()
            val held = native
            if (held != null && terminalStage == null) {
                held.stopPublication()
                terminalStage = withContext(NonCancellable) {
                    try {
                        held.awaitStopped()
                    } catch (_: Exception) {
                        null
                    }
                }
            }
            networks?.close()
            held?.destroy()
            custody?.destroy()
            closeForeground(accepted)
            when {
                !nativeAttempted -> FleetRoleSession.finish(accepted, null, detail)
                terminalStage == null || terminalStage == MobileFleetHubPhase.TEARDOWN_UNCONFIRMED ->
                    FleetRoleSession.teardownUnconfirmed(accepted)
                else -> FleetRoleSession.finish(
                    accepted, terminalStage, detail, FleetRoleLaunchGate.Completion.NATIVE_JOINED,
                )
            }
        }
    }

    private fun observe(
        accepted: FleetRoleLaunchGate.Ticket,
        native: MobileFleetHubOwner,
        scope: CoroutineScope,
    ) {
        scope.launch {
            while (isActive) {
                val status = try {
                    withContext(Dispatchers.IO) { native.status() }
                } catch (error: CancellationException) {
                    throw error
                } catch (_: Exception) {
                    null
                }
                if (FleetRoleSession.active(accepted)) {
                    if (status == null) FleetRoleSession.clearStatus(accepted) else FleetRoleSession.update(accepted, status)
                    val detail = status?.let { fleetHubPhaseLabel(it.phase) }
                        ?: harwDisplayContext().getString(R.string.small_screen_fleet_checking_authority)
                    notifications.notify(NotificationId, notification(accepted, detail))
                }
                delay(1_000L)
            }
        }
    }

    private fun closeForeground(accepted: FleetRoleLaunchGate.Ticket) {
        if (ticket !== accepted) return
        ticket = null
        serviceScope = null
        if (destroyed) return
        if (foreground) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            foreground = false
        }
        stopSelfResult(latestStart)
    }

    override fun onDestroy() {
        destroyed = true
        ticket?.let { FleetRoleSession.stop(it.id) }
        serviceScope?.cancel()
        if (foreground) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            foreground = false
        }
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun notification(accepted: FleetRoleLaunchGate.Ticket, text: String): Notification {
        val withdraw = PendingIntent.getService(this, 0, Intent(this, FleetHubRoleService::class.java)
            .setAction(Stop).setData(android.net.Uri.parse("harw-fleet://stop/${accepted.id}"))
            .putExtra(Ticket, accepted.id), PendingIntent.FLAG_IMMUTABLE)
        val display = harwDisplayContext()
        return NotificationCompat.Builder(this, Channel)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle(display.getString(R.string.small_screen_fleet_hub)).setContentText(text)
            .setOngoing(true).setOnlyAlertOnce(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .addAction(0, display.getString(R.string.fleet_screen_stop_publication), withdraw).build()
    }

    companion object {
        const val Start = "dev.harw.mobile.fleet.START"
        const val Ticket = "fleet-foreground-ticket"
        private const val Stop = "dev.harw.mobile.fleet.STOP"
        private const val Channel = "fleet-protected-role"
        private const val NotificationId = 374
    }
}
