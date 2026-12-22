package dev.harw.mobile

import android.app.Notification
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.content.pm.ServiceInfo
import android.net.Uri
import android.os.Build
import android.os.IBinder
import android.os.PowerManager
import android.provider.Settings
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import java.security.MessageDigest
import java.util.Base64
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.Job
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileSessionState

// attempt == 0u -> null (Basistext verwenden); sonst die Versuchszahl als Int für %1$d.
internal fun reconnectAttemptArg(attempt: UInt): Int? =
    if (attempt == 0u) null else attempt.toInt()

internal enum class SessionAlertKind { Approval, TurnEnd }

internal data class SessionAlert(val sessionId: String, val kind: SessionAlertKind)

// Erkennt Zustandswechsel zwischen zwei Session-Listen. Die erste Liste nach einem Reset
// ist nur Basis und löst nichts aus; sonst würde jede Wiederverbindung alte Sessions melden.
internal class SessionAlertTracker {
    private var known: Map<String, MobileSessionState>? = null

    fun reset() {
        known = null
    }

    /** Liefert neue Hinweise und die Sessions, deren Freigabe-Hinweis zurückgenommen werden soll. */
    fun update(sessions: List<MobileSession>): Pair<List<SessionAlert>, List<String>> {
        val next = sessions.associate { it.sessionId to it.state }
        val before = known
        known = next
        if (before == null) return emptyList<SessionAlert>() to emptyList()
        val alerts = mutableListOf<SessionAlert>()
        val cleared = mutableListOf<String>()
        for ((id, state) in next) {
            val old = before[id] ?: continue
            if (old == state) continue
            if (old == MobileSessionState.WAITING_FOR_APPROVAL) cleared += id
            alertForTransition(old, state)?.let { alerts += SessionAlert(id, it) }
        }
        for (id in before.keys) if (id !in next) cleared += id
        return alerts to cleared
    }

    private fun alertForTransition(from: MobileSessionState, to: MobileSessionState): SessionAlertKind? = when {
        to == MobileSessionState.WAITING_FOR_APPROVAL -> SessionAlertKind.Approval
        to == MobileSessionState.IDLE && from in busyStates -> SessionAlertKind.TurnEnd
        else -> null
    }

    private companion object {
        val busyStates = setOf(
            MobileSessionState.RUNNING,
            MobileSessionState.WAITING_FOR_APPROVAL,
            MobileSessionState.WAITING_FOR_CHILD,
            MobileSessionState.QUEUED,
        )
    }
}

/** Snapshot from an authenticated backend's actual directory, never a cached list from a prior link. */
internal data class SessionAlertDirectory(
    val scope: SessionHomeScope,
    val generation: Long,
    val sessions: List<MobileSession>,
) {
    fun authorizes(target: SessionHomeId): Boolean =
        scope == target.scope && sessions.count { it.sessionId == target.sessionId } == 1
}

internal fun sessionAlertDirectory(state: WorkspaceState): SessionAlertDirectory? {
    val generation = state.generation ?: return null
    if (!state.online || state.stopping || !state.sessionsLoaded || state.sessionSummariesGeneration != generation ||
        state.setupPending || state.forgetRequired || state.forgetting
    ) return null
    val scope = sessionHomeScope(state) ?: return null
    return SessionAlertDirectory(scope, generation, state.sessions)
}

internal data class SessionAlertTarget(val id: SessionHomeId, val kind: SessionAlertKind) {
    // Use a stable, opaque notification tag for replacing and withdrawing an
    // alert. The separate one-use navigation token rotates on every revision.
    fun notificationTag(): String {
        val identity = "harw-session-alert-v1\n${id.scope.backend.name}\n${id.scope.profileId}\n${id.sessionId}\n${kind.name}"
        val digest = MessageDigest.getInstance("SHA-256").digest(identity.encodeToByteArray())
        return "session-alert:" + Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
    }
}

private const val ScopedAlertNotificationId = 1000

/** Keep existing app-owned work alive, without submitting or replaying any turn. */
internal fun holdWorkspaceConnection(cloud: WorkspaceState, local: WorkspaceState): Boolean =
    cloud.hasConnection || local.hasConnection || cloud.stopping || local.stopping || cloud.forgetting

internal class HarwConnectionService : Service() {
    private val connection get() = (application as HarwApplication).connection
    private val localConnection get() = (application as HarwApplication).localConnection
    private val scope = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val terminalOwner = RemoteTerminalServiceOwner(scope)
    private lateinit var notifications: NotificationManager
    private var foreground = false
    private var latestStart = 0
    private var observation: Job? = null
    private var alertObservation: Job? = null
    private var restoration: Job? = null
    private val alertTracker = SessionAlertTracker()
    private val localAlertTracker = SessionAlertTracker()

    override fun onCreate() {
        super.onCreate()
        notifications = checkNotNull(getSystemService(NotificationManager::class.java))
        installPersonalUiaChannel(harwDisplayContext(), notifications)
        cancelPersonalUiaAlert(notifications)
        installAccessRequestChannel(harwDisplayContext(), notifications)
        // A killed process leaves notifications behind but no route authority.
        activeSessionTags().forEach { notifications.cancel(it, ScopedAlertNotificationId) }
        notifications.createNotificationChannel(
            NotificationChannel(ChannelId, harwDisplayContext().getString(R.string.connection_channel), NotificationManager.IMPORTANCE_LOW),
        )
        notifications.createNotificationChannel(
            NotificationChannel(AlertChannelId, harwDisplayContext().getString(R.string.notification_channel_sessions), NotificationManager.IMPORTANCE_HIGH),
        )
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        latestStart = startId
        val action = intent?.action
        // From here the periodic check must not close a connection it opened.
        if (action != DisconnectAction) accessCheckLease.adopt()
        if (action == null || action == RestoreAction || action == DisconnectAction ||
            action == ConnectAction || action == ConnectSelectedAction
        ) {
            restoration?.cancel()
        }
        when (action) {
            null, RestoreAction -> {
                if (action == null && !canRestoreCloud()) {
                    finishForeground(startId)
                    return START_NOT_STICKY
                }
                try {
                    // Android ends the app if a requested foreground start does not become one.
                    ensureForeground()
                    if (!canRestoreCloud()) {
                        if (!holdWorkspaceConnection(connection.state.value, localConnection.state.value)) {
                            finishForeground(startId)
                        }
                        return START_NOT_STICKY
                    }
                    connectWhenReady {
                        val current = connection.state.value
                        canRestoreCloud() && current.profileReady &&
                            current.phase != ConnectionPhase.REVOKED && connection.connect()
                    }
                } catch (error: Exception) {
                    connection.reportServiceError(error)
                    finishForeground(startId)
                    return START_NOT_STICKY
                }
                return START_STICKY
            }
            DisconnectAction -> {
                // This notification action is an explicit stop, unlike removing
                // an Activity/task or Android reclaiming the service.
                writeManualDisconnect(this, true)
                AccessRequestCheckJob.cancel(this)
                PrivateAssistantAttemptAdmission.cancelOnProfileChange(null)
                (application as HarwApplication).localAutostart.suppress()
                terminalOwner.retireVisits()
                connection.disconnect()
                localConnection.disconnect()
                if (!foreground) stopSelfResult(startId)
            }
            ConnectAction, ConnectSelectedAction, ConnectLocalAction, HoldExistingAction -> {
                try {
                    // Promote even if a session ended between enqueueing this
                    // startForegroundService call and receiving it here.
                    ensureForeground()
                    when (action) {
                        ConnectAction -> {
                            intent?.profileVisit()?.let(::connectSelected)
                            localConnection.connectLocal()
                        }
                        ConnectSelectedAction -> {
                            intent?.profileVisit()?.let(::connectSelected)
                        }
                        ConnectLocalAction -> {
                            if (localConnection.connectLocal()) {
                                (application as HarwApplication).localAutostart.resume()
                            }
                        }
                        // The Local autostart/other window already owns this
                        // connection. Adoption must not reconnect or resend.
                        HoldExistingAction -> Unit
                    }
                    if (holdWorkspaceConnection(connection.state.value, localConnection.state.value)) {
                        startObservation()
                    } else if (restoration?.isActive != true) {
                        finishForeground(startId)
                    }
                } catch (error: Exception) {
                    if (action == ConnectLocalAction) localConnection.reportServiceError(error)
                    else connection.reportServiceError(error)
                    finishForeground(startId)
                }
            }
            else -> if (!foreground) stopSelfResult(startId)
        }
        return if (connection.state.value.hasConnection && canRestoreCloud()) START_STICKY else START_NOT_STICKY
    }

    private fun canRestoreCloud(): Boolean = readAutoConnect(this) && !readManualDisconnect(this)

    /** While the periodic check closes its connection, a connect would find the old one and do nothing. */
    private fun connectSelected(expected: SessionProfileVisit) {
        if (accessCheckLease.closing.value) connectWhenReady { connection.connect(expected = expected) }
        else connection.connect(expected = expected)
    }

    /** Keeps the foreground service alive while [connect] has to wait and until its first run settles. */
    private fun connectWhenReady(connect: () -> Boolean) {
        restoration = scope.launch {
            try {
                connection.state.first { !it.setupPending }
                accessCheckLease.closing.first { !it }
                if (!connect()) return@launch
                startObservation()
                // The native connection driver owns bounded Onion retries,
                // for both ordinary connects and sticky service restoration.
                // Keep the foreground service alive until that initial run settles.
                connection.state.first { it.phase != ConnectionPhase.CONNECTING }
            } finally {
                if (kotlin.coroutines.coroutineContext[kotlinx.coroutines.Job]?.isCancelled != true &&
                    !holdWorkspaceConnection(connection.state.value, localConnection.state.value)
                ) {
                    finishForeground(latestStart)
                }
            }
        }
    }

    private fun startObservation() {
        if (observation?.isActive != true) observeConnection()
        if (alertObservation?.isActive != true) observeAlerts()
    }

    private fun ensureForeground() {
        if (foreground) return
        val type = if (Build.VERSION.SDK_INT >= 34) ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE else 0
        ServiceCompat.startForeground(this, NotificationId, notification(R.string.notification_connecting), type)
        foreground = true
        (application as HarwApplication).exposeTerminalService(terminalOwner)
    }

    private fun finishForeground(startId: Int) {
        if (stopSelfResult(startId) && foreground) {
            stopForeground(STOP_FOREGROUND_REMOVE)
            foreground = false
        }
    }

    override fun onBind(intent: Intent?): IBinder? = null

    override fun onDestroy() {
        // Runtime and commands are owned by HarwApplication, not this listener.
        // Only the explicit DisconnectAction should cancel their work.
        (application as HarwApplication).removeTerminalService(terminalOwner)
        terminalOwner.close()
        scope.cancel()
        super.onDestroy()
    }

    private data class Observed(
        val phase: ConnectionPhase,
        val stopping: Boolean,
        val forgetting: Boolean,
        val attempt: UInt,
    )

    private fun observeConnection() {
        observation = scope.launch {
            combine(connection.state, localConnection.state) { cloud, local -> observedConnection(cloud, local) }
                .distinctUntilChanged()
                .collect { applyObservedConnection(it) }
        }
    }

    private fun observedConnection(cloud: WorkspaceState, local: WorkspaceState): Observed {
        val active = setOf(ConnectionPhase.CONNECTING, ConnectionPhase.CONNECTED, ConnectionPhase.RECONNECTING)
        val primary = if (cloud.phase !in active && local.phase in active) local else cloud
        return Observed(primary.phase, cloud.stopping || local.stopping, cloud.forgetting, primary.attempt)
    }

    private fun observedConnectionText(observed: Observed): String? {
        if (observed.forgetting) return harwDisplayContext().getString(R.string.notification_forgetting)
        if (observed.stopping) return harwDisplayContext().getString(R.string.notification_disconnecting)
        return when (observed.phase) {
            ConnectionPhase.CONNECTING -> harwDisplayContext().getString(R.string.notification_connecting)
            ConnectionPhase.CONNECTED -> harwDisplayContext().getString(R.string.notification_connected)
            ConnectionPhase.RECONNECTING -> reconnectAttemptArg(observed.attempt)
                ?.let { harwDisplayContext().getString(R.string.notification_reconnecting_attempt, it) }
                ?: harwDisplayContext().getString(R.string.notification_reconnecting)
            else -> null
        }
    }

    private fun applyObservedConnection(observed: Observed) {
        val (phase, stopping, forgetting) = observed
        val text = observedConnectionText(observed)
        if (text == null) {
            // Drop an obsolete inactive emission if a new start became active
            // before the combined collector reached it.
            if (restoration?.isActive != true && !holdWorkspaceConnection(connection.state.value, localConnection.state.value)) {
                finishForeground(latestStart)
            }
            return
        }
        if (!foreground) return
        val reconnecting = !forgetting && !stopping && phase == ConnectionPhase.RECONNECTING
        val power = getSystemService(PowerManager::class.java)
        val battery = reconnecting && power != null && !power.isIgnoringBatteryOptimizations(packageName)
        notifications.notify(
            NotificationId,
            notification(text, stopAction = !forgetting && !stopping, batteryAction = battery),
        )
    }

    private fun observeAlerts() {
        alertObservation = scope.launch {
            kotlinx.coroutines.supervisorScope {
                launch { observeAlerts(connection, alertTracker) }
                launch { observeAlerts(localConnection, localAlertTracker) }
                launch {
                    try {
                        observePersonalUiaAlerts(this@HarwConnectionService, connection, notifications)
                    } catch (cancelled: kotlinx.coroutines.CancellationException) {
                        throw cancelled
                    } catch (_: Exception) {
                        connection.personalUiaAlerts.stop()
                        cancelPersonalUiaAlert(notifications)
                    }
                }
                launch {
                    try {
                        observeDodAlerts(this@HarwConnectionService, connection, notifications)
                    } catch (error: Exception) {
                        if (error is kotlinx.coroutines.CancellationException) throw error
                        android.util.Log.w("HarwDoD", "DoD notification observer stopped.")
                    }
                }
                launch {
                    val service = this@HarwConnectionService
                    try {
                        observeAccessRequests(service, connection, notifications) { owner ->
                            if (owner) AccessRequestCheckJob.schedule(service) else AccessRequestCheckJob.cancel(service)
                        }
                    } catch (error: Exception) {
                        if (error is kotlinx.coroutines.CancellationException) throw error
                        android.util.Log.w("HarwAccess", "Device request observer stopped.")
                    }
                }
            }
        }
    }

    private fun activeSessionTags(): Set<String> = runCatching {
        notifications.activeNotifications.mapNotNull { item ->
            item.tag?.takeIf { item.id == ScopedAlertNotificationId && it.startsWith("session-alert:") }
        }.toSet()
    }.getOrDefault(emptySet())

    private suspend fun observeAlerts(source: HarwConnection, tracker: SessionAlertTracker) {
        var previous: SessionAlertDirectory? = null
        val posted = mutableMapOf<SessionAlertTarget, SessionAlertVisit>()
        fun cancelAlert(target: SessionAlertTarget) {
            sessionAlertLinks.withdraw(target)
            notifications.cancel(target.notificationTag(), ScopedAlertNotificationId)
            posted.remove(target)
        }
        try {
            source.state.map(::sessionAlertDirectory).distinctUntilChanged().collect { directory ->
                if (directory?.scope != previous?.scope || directory?.generation != previous?.generation) {
                    posted.keys.toList().forEach(::cancelAlert)
                    tracker.reset()
                }
                previous = directory
                directory ?: return@collect
                val (alerts, cleared) = tracker.update(directory.sessions)
                val stale = posted.filterValues { !it.current(directory) }
                val visible by lazy { activeSessionTags() }
                for ((target, old) in stale) {
                    // The same pending session may acquire a new revision. Renew
                    // only a still-visible notification without re-alerting or
                    // reviving a dismissed or already consumed destination.
                    val replacement = old.replacement(directory)
                    if (replacement != null && target.notificationTag() in visible &&
                        sessionAlertLinks.owns(target, old) && notifications.areNotificationsEnabled() &&
                        replacement.current(sessionAlertDirectory(source.state.value)) &&
                        runCatching { postAlert(replacement) }.isSuccess
                    ) {
                        posted[target] = replacement
                    } else cancelAlert(target)
                }
                for (id in cleared) {
                    cancelAlert(SessionAlertTarget(SessionHomeId(directory.scope, id), SessionAlertKind.Approval))
                }
                if (notifications.areNotificationsEnabled()) {
                    alerts.forEach { alert ->
                        val target = SessionAlertTarget(SessionHomeId(directory.scope, alert.sessionId), alert.kind)
                        val visit = directory.visit(target)
                        if (visit != null && visit.current(sessionAlertDirectory(source.state.value))) {
                            if (runCatching { postAlert(visit) }.isSuccess) posted[target] = visit
                            else sessionAlertLinks.withdraw(target)
                        }
                    }
                }
            }
        } finally {
            posted.keys.toList().forEach(::cancelAlert)
            tracker.reset()
        }
    }

    // Kein Titel und kein Projektname: die Meldung erscheint auch auf dem gesperrten Bildschirm.
    private fun postAlert(visit: SessionAlertVisit) {
        val alert = visit.target
        val open = PendingIntent.getActivity(
            this,
            ScopedAlertNotificationId,
            Intent(this, MainActivity::class.java)
                .setAction(OpenSessionAlertAction)
                .setData(Uri.parse(sessionAlertLinks.issue(alert, visit)))
                .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT,
        )
        val approval = alert.kind == SessionAlertKind.Approval
        val notification = NotificationCompat.Builder(this, AlertChannelId)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle(harwDisplayContext().getString(if (approval) R.string.notification_approval_title else R.string.notification_turn_done_title))
            .setContentText(harwDisplayContext().getString(if (approval) R.string.notification_approval_text else R.string.notification_turn_done_text))
            .setContentIntent(open)
            .setAutoCancel(true)
            .setOnlyAlertOnce(true)
            .setCategory(if (approval) NotificationCompat.CATEGORY_MESSAGE else NotificationCompat.CATEGORY_STATUS)
            .setPriority(if (approval) NotificationCompat.PRIORITY_HIGH else NotificationCompat.PRIORITY_DEFAULT)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .build()
        notifications.notify(alert.notificationTag(), ScopedAlertNotificationId, notification)
    }

    private fun notification(text: Int): Notification =
        notification(harwDisplayContext().getString(text), stopAction = true, batteryAction = false)

    private fun notification(text: String, stopAction: Boolean, batteryAction: Boolean): Notification {
        val open = PendingIntent.getActivity(
            this, 1, Intent(this, MainActivity::class.java).addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val stop = PendingIntent.getService(
            this, 2, Intent(this, HarwConnectionService::class.java).setAction(DisconnectAction),
            PendingIntent.FLAG_IMMUTABLE,
        )
        val builder = NotificationCompat.Builder(this, ChannelId)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle(harwDisplayContext().getString(R.string.notification_title))
            .setContentText(text)
            .setContentIntent(open)
            .setOnlyAlertOnce(true)
            .setOngoing(true)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
        if (stopAction) {
            builder.addAction(0, harwDisplayContext().getString(R.string.notification_stop), stop)
        }
        if (batteryAction) {
            val battery = PendingIntent.getActivity(
                this, 3, Intent(Settings.ACTION_IGNORE_BATTERY_OPTIMIZATION_SETTINGS),
                PendingIntent.FLAG_IMMUTABLE,
            )
            builder.addAction(0, harwDisplayContext().getString(R.string.notification_battery), battery)
        }
        return builder.build()
    }

    companion object {
        private const val ChannelId = "connection"
        private const val NotificationId = 1
        private const val AlertChannelId = "alerts"

        const val OpenSessionAlertAction = "dev.harw.mobile.OPEN_SESSION_ALERT"
        const val ExtraOpenSession = "dev.harw.mobile.OPEN_SESSION"
        private const val ConnectAction = "dev.harw.mobile.CONNECT"
        private const val ConnectSelectedAction = "dev.harw.mobile.CONNECT_SELECTED"
        private const val ExtraProfileId = "dev.harw.mobile.SESSION_PROFILE_ID"
        private const val ExtraProfileEpoch = "dev.harw.mobile.SESSION_PROFILE_EPOCH"
        private const val ConnectLocalAction = "dev.harw.mobile.CONNECT_LOCAL"
        private const val HoldExistingAction = "dev.harw.mobile.HOLD_WORKSPACE"
        private const val DisconnectAction = "dev.harw.mobile.DISCONNECT"
        private const val RestoreAction = "dev.harw.mobile.RESTORE"

        // Only an Activity may request a new foreground service here. The
        // Local autostart job never tries to bypass Android's background limit.
        fun startFrom(activity: android.app.Activity) = startFrom(
            activity, ConnectAction, (activity.application as HarwApplication).connection.state.value.profileVisit(),
        )
        fun startSelectedFrom(activity: android.app.Activity, expected: SessionProfileVisit) =
            startFrom(activity, ConnectSelectedAction, expected)
        fun startLocalFrom(activity: android.app.Activity) = startFrom(activity, ConnectLocalAction)
        fun holdFrom(activity: android.app.Activity) = startFrom(activity, HoldExistingAction)

        /** After a restart of the phone. The service checks again whether it may connect. */
        fun restoreAfterBoot(context: android.content.Context) {
            ContextCompat.startForegroundService(
                context, Intent(context, HarwConnectionService::class.java).setAction(RestoreAction),
            )
        }

        fun observeVpnHub(context: android.content.Context) {
            accessCheckLease.adopt()
            runCatching {
                ContextCompat.startForegroundService(
                    context,
                    Intent(context, HarwConnectionService::class.java).setAction(HoldExistingAction),
                )
            }
        }


        private fun Intent.profileVisit(): SessionProfileVisit? {
            val id = getStringExtra(ExtraProfileId) ?: return null
            val epoch = getLongExtra(ExtraProfileEpoch, -1L)
            return epoch.takeIf { it >= 0L }?.let { SessionProfileVisit(id, it) }
        }

        private fun startFrom(activity: android.app.Activity, action: String, expected: SessionProfileVisit? = null) {
            // Before the intent arrives the periodic check could otherwise still close the connection.
            accessCheckLease.adopt()
            if (expected != null && Build.VERSION.SDK_INT >= 29) {
                val connection = (activity.application as HarwApplication).connection
                val current = connection.state.value
                if (current.profileVisit() == expected && current.profile != null &&
                    connection.requiresProtectedChat(current.profile)
                ) HarwVpnService.requestChat(activity, expected)
            }
            val intent = Intent(activity, HarwConnectionService::class.java).setAction(action)
            if (expected != null) {
                intent.putExtra(ExtraProfileId, expected.id)
                intent.putExtra(ExtraProfileEpoch, expected.epoch)
            }
            ContextCompat.startForegroundService(activity, intent)
        }
    }
}
