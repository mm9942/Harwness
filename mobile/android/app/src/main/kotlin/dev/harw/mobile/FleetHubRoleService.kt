package dev.harw.mobile

import android.app.Activity
import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.os.Build
import android.os.IBinder
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleOwner
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.isActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileFleetHubOwner
import uniffi.harw_mobile_ffi.MobileFleetHubPhase
import uniffi.harw_mobile_ffi.MobileFleetHubReview
import uniffi.harw_mobile_ffi.MobileFleetHubReviewKind
import uniffi.harw_mobile_ffi.MobileFleetHubStatus

internal data class FleetRoleUiState(
    val serviceRequested: Boolean = false,
    val stopping: Boolean = false,
    val busy: Boolean = false,
    val review: MobileFleetHubReview? = null,
    val status: MobileFleetHubStatus? = null,
    val ended: MobileFleetHubPhase? = null,
    val error: String? = null,
)

/** Main-thread Android lifecycle owner. No source, action or credential is accepted from an Intent. */
internal object FleetRoleSession {
    private val gate = FleetRoleLaunchGate()
    private val mutable = MutableStateFlow(FleetRoleUiState())
    val state = mutable.asStateFlow()
    private var selected: FleetRoleLaunchGate.Ticket? = null
    private var mounted: Mounted? = null

    private data class Mounted(val ticket: FleetRoleLaunchGate.Ticket, val owner: MobileFleetHubOwner, val scope: CoroutineScope)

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
            finish(ticket, null, "Android denied Fleet foreground service startup.")
        }
    }

    fun claim(id: String?) = gate.claim(id)

    fun active(ticket: FleetRoleLaunchGate.Ticket) = gate.owns(ticket) && !mutable.value.stopping

    fun bind(ticket: FleetRoleLaunchGate.Ticket, owner: MobileFleetHubOwner, scope: CoroutineScope): Boolean {
        if (!active(ticket)) return false
        mounted = Mounted(ticket, owner, scope)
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
        if (id != ticket.id || !gate.owns(ticket)) return
        mutable.value = mutable.value.copy(stopping = true, status = null, review = null)
        mounted?.takeIf { it.ticket === ticket }?.owner?.stopPublication()
    }

    fun finish(ticket: FleetRoleLaunchGate.Ticket, ended: MobileFleetHubPhase?, error: String?) {
        if (!gate.retire(ticket.id)) return
        selected = null
        mounted = null
        mutable.value = FleetRoleUiState(ended = ended, error = error)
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
                if (active(running.ticket)) mutable.value = mutable.value.copy(error = error.message ?: "Fleet request unavailable.")
            } finally {
                if (active(running.ticket)) mutable.value = mutable.value.copy(busy = false)
            }
        }
    }
}

internal class FleetHubRoleService : Service() {
    private val serviceScope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private var ticket: FleetRoleLaunchGate.Ticket? = null
    private var networks: FleetPublisherNetworks? = null
    private val owner = AtomicReference<MobileFleetHubOwner?>()
    private lateinit var notifications: NotificationManager

    override fun onCreate() {
        super.onCreate()
        notifications = checkNotNull(getSystemService(NotificationManager::class.java))
        notifications.createNotificationChannel(NotificationChannel(Channel, "Fleet Hub", NotificationManager.IMPORTANCE_LOW))
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        if (intent?.action == Stop) {
            FleetRoleSession.stop(intent.getStringExtra(Ticket))
            if (ticket == null) stopSelfResult(startId)
            return START_NOT_STICKY
        }
        if (ticket != null) return START_NOT_STICKY
        val accepted = if (intent?.action == Start) FleetRoleSession.claim(intent.getStringExtra(Ticket)) else null
        if (accepted == null || !FleetRoleSession.active(accepted)) {
            accepted?.let { FleetRoleSession.finish(it, MobileFleetHubPhase.PUBLICATION_STOPPED, null) }
            stopSelfResult(startId)
            return START_NOT_STICKY
        }
        ticket = accepted
        try {
            val type = if (Build.VERSION.SDK_INT >= 34) ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE else 0
            ServiceCompat.startForeground(this, NotificationId, notification(accepted, "Starting protected publication"), type)
        } catch (_: Exception) {
            FleetRoleSession.finish(accepted, null, "Android denied Fleet foreground service startup.")
            stopSelf()
            return START_NOT_STICKY
        }
        serviceScope.launch { supervise(accepted) }
        return START_NOT_STICKY
    }

    private suspend fun supervise(accepted: FleetRoleLaunchGate.Ticket) {
        var terminalStage: MobileFleetHubPhase? = null
        var detail: String? = null
        try {
            networks = FleetPublisherNetworks(this).also { it.refresh() }
            val core = (application as HarwApplication).connection.fleetCore()
            if (!FleetRoleSession.active(accepted)) return
            val native = withContext(Dispatchers.IO) {
                core.startFleetHubRole(core.androidFleetHubKeyCustody(this@FleetHubRoleService), noBackupFilesDir.path, accepted.origin)
                    .also {
                        owner.set(it)
                        if (!serviceScope.isActive) owner.getAndSet(null)?.stopPublication()
                    }
            }
            if (!FleetRoleSession.bind(accepted, native, serviceScope)) {
                native.stopPublication()
                return
            }
            val display = serviceScope.launch {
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
                        val detail = status?.let { fleetHubPhaseLabel(it.phase) } ?: "Checking current Fleet authority"
                        notifications.notify(NotificationId, notification(accepted, detail))
                    }
                    delay(1_000L)
                }
            }
            try {
                terminalStage = native.awaitStopped()
            } finally {
                display.cancel()
            }
        } catch (error: CancellationException) {
            throw error
        } catch (error: Exception) {
            detail = error.message ?: "The protected Fleet service is unavailable."
        } finally {
            owner.getAndSet(null)?.stopPublication()
            networks?.close()
            networks = null
            FleetRoleSession.finish(accepted, terminalStage, detail)
            stopSelf()
        }
    }

    override fun onDestroy() {
        owner.getAndSet(null)?.stopPublication()
        networks?.close()
        networks = null
        serviceScope.cancel()
        ticket?.let { FleetRoleSession.finish(it, MobileFleetHubPhase.PUBLICATION_STOPPED, null) }
        super.onDestroy()
    }

    override fun onBind(intent: Intent?): IBinder? = null

    private fun notification(accepted: FleetRoleLaunchGate.Ticket, text: String): Notification {
        val withdraw = PendingIntent.getService(this, 0, Intent(this, FleetHubRoleService::class.java)
            .setAction(Stop).setData(android.net.Uri.parse("harw-fleet://stop/${accepted.id}"))
            .putExtra(Ticket, accepted.id), PendingIntent.FLAG_IMMUTABLE)
        return NotificationCompat.Builder(this, Channel)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle("Fleet Hub").setContentText(text)
            .setOngoing(true).setOnlyAlertOnce(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .addAction(0, "Stop publication", withdraw).build()
    }

    companion object {
        const val Start = "dev.harw.mobile.fleet.START"
        const val Ticket = "fleet-foreground-ticket"
        private const val Stop = "dev.harw.mobile.fleet.STOP"
        private const val Channel = "fleet-protected-role"
        private const val NotificationId = 374
    }
}
