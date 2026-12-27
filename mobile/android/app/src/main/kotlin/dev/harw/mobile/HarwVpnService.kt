package dev.harw.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import android.content.IntentFilter
import android.content.pm.ServiceInfo
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import android.net.NetworkRequest
import android.net.VpnService
import android.os.Build
import android.os.Handler
import android.os.Looper
import android.os.ParcelFileDescriptor
import android.os.Process
import android.os.SystemClock
import android.system.OsConstants
import androidx.annotation.Keep
import androidx.annotation.RequiresApi
import androidx.core.app.NotificationCompat
import androidx.core.app.ServiceCompat
import androidx.core.content.ContextCompat
import java.io.File
import java.net.InetAddress
import java.net.InetSocketAddress
import java.security.SecureRandom
import java.util.UUID
import java.util.concurrent.atomic.AtomicReference
import java.util.concurrent.atomic.AtomicBoolean
import dev.harw.paired.VpnRouteWire
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.cancel
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.ServerProfile

internal enum class VpnPhase(val text: Int) {
    Off(R.string.vpn_off),
    Waiting(R.string.vpn_wait_network),
    Starting(R.string.vpn_starting),
    TorReady(R.string.vpn_tor_ready),
    Retrying(R.string.vpn_retrying),
    Blocked(R.string.vpn_blocked),
}

internal class TunRetryBudget {
    private var attempts = 0
    var exhausted = false
        private set

    fun reset() {
        attempts = 0
        exhausted = false
    }

    fun afterFailure(readyForMs: Long?): Long? {
        if (readyForMs != null && readyForMs >= 60_000L) reset()
        if (attempts == 3) {
            exhausted = true
            return null
        }
        return (1_000L shl attempts).also { attempts++ }
    }
}

@Keep
@RequiresApi(29)
internal class HarwVpnService : VpnService() {
    private val main = Handler(Looper.getMainLooper())
    private val jobs = CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate)
    private val connectivity by lazy { getSystemService(ConnectivityManager::class.java)!! }
    private val notifications by lazy { getSystemService(NotificationManager::class.java)!! }
    private val store by lazy { VpnSettingsStore(this) }
    private val random = SecureRandom()
    private val networks = linkedMapOf<Network, NetworkCapabilities>()
    private val connection get() = (application as HarwApplication).connection

    private var destroyed = false
    private var foreground = false
    private data class Selection(val key: String, val settings: ResolvedVpnSettings)

    private var desired: Selection? = null
    private var applied: Selection? = null
    private val hubToken = random.nextLong().let { if (it == 0L) 1L else it }
    private var hubClaimed = false
    private var handoff: Job? = null
    private var hubPrepared: String? = null
    private var chatVisit: SessionProfileVisit? = null
    private var tun: ParcelFileDescriptor? = null
    @Volatile private var worker: Long = 0
    private var stoppingWorker = false
    private var tunRecovery: Job? = null
    private val tunRetries = TunRetryBudget()
    private var workerReadyAt: Long? = null
    private val routeObservationGeneration = AtomicReference<String?>()
    private val latestNativeRouteState = AtomicReference<Pair<Long, Int>?>()
    private val routeRevoked = AtomicBoolean()
    private var lastWorkerNetwork: Network? = null
    @Volatile private var relayNetwork: Network? = null

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) {
            main.post {
                if (!destroyed) {
                    networks[network] = capabilities
                    updateNetwork()
                }
            }
        }

        override fun onLost(network: Network) {
            main.post {
                if (!destroyed) {
                    networks.remove(network)
                    updateNetwork()
                }
            }
        }
    }

    private val packagesChanged = object : BroadcastReceiver() {
        override fun onReceive(context: Context?, intent: Intent?) {
            refreshProfile()
        }
    }

    override fun onCreate() {
        super.onCreate()
        notifications.createNotificationChannel(
            NotificationChannel(CHANNEL, harwDisplayContext().getString(R.string.vpn_title), NotificationManager.IMPORTANCE_LOW),
        )
        connectivity.registerNetworkCallback(
            NetworkRequest.Builder().addCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET)
                .addCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN).build(),
            callback,
        )
        ContextCompat.registerReceiver(
            this, packagesChanged,
            IntentFilter().apply {
                addAction(Intent.ACTION_PACKAGE_ADDED)
                addAction(Intent.ACTION_PACKAGE_REMOVED)
                addAction(Intent.ACTION_PACKAGE_REPLACED)
                addDataScheme("package")
            },
            ContextCompat.RECEIVER_NOT_EXPORTED,
        )
        jobs.launch {
            connection.state.map { Triple(it.profile, it.setupPending, it.forgetRequired) }
                .distinctUntilChanged().collect { refreshProfile() }
        }
    }

    override fun onStartCommand(intent: Intent?, flags: Int, startId: Int): Int {
        val type = if (Build.VERSION.SDK_INT >= 34) ServiceInfo.FOREGROUND_SERVICE_TYPE_SPECIAL_USE else 0
        ServiceCompat.startForeground(this, NOTIFICATION, notification(phase.value), type)
        foreground = true
        lockdownEnabled.value = isLockdownEnabled
        if (intent?.action == STOP && !isLockdownEnabled) {
            disableProfile()
            stopSelf()
            return START_NOT_STICKY
        }
        refreshProfile()
        return START_STICKY
    }

    private fun refreshProfile() {
        val state = connection.state.value
        if (!foreground || state.setupPending) return
        val profile = state.profile
        val key = if (state.forgetRequired) null else
            store.policyKey(profile?.takeUnless { it.onion.isNullOrBlank() }?.routePreferenceKey())
        val settings = key?.let(store::read)
        if (key == null || settings?.enabled != true) {
            desired = null
            stopWorker()
            if (isAlwaysOn) publish(VpnPhase.Blocked)
            else if (!connection.state.value.setupPending) stopSelf()
            return
        }
        val resolved = runCatching {
            resolveVpnSettings(settings) { vpnAppIdentity(packageManager, it) }
        }.getOrNull()
        if (resolved == null || !resolved.deviceWide && (resolved.packages.isEmpty() || isLockdownEnabled)) {
            desired = null
            stopWorker()
            publish(VpnPhase.Blocked)
            return
        }
        val selection = Selection(key, resolved)
        if (desired != selection) {
            tunRecovery?.cancel()
            tunRecovery = null
            tunRetries.reset()
        }
        desired = selection
        if (tunRecovery != null || tunRetries.exhausted) return
        if (worker != 0L && applied != desired && !stoppingWorker) restartWorker()
        if ((!hubClaimed && !store.retainPolicy(key)) || !claimHub()) {
            publish(VpnPhase.Blocked)
            return
        }
        if (hubPrepared == key) {
            advance()
        } else {
            prepareHub(key)
        }
    }

    private fun claimHub(): Boolean {
        if (hubClaimed) return true
        return runCatching {
            System.loadLibrary("harw_mobile_ffi")
            val namespace = store.reserveDnsNamespace() ?: return false
            check(nativeSetHubGate(hubToken, true, namespace))
            hubOwner = hubToken
            chatOwner = this
            hubClaimed = true
        }.isSuccess
    }

    private fun prepareHub(key: String) {
        val current = connection.state.value
        if (current.hasConnection && !readManualDisconnect(this)) requestedVisit = current.profileVisit()
        handoff?.cancel()
        handoff = jobs.launch {
            if (!connection.state.value.stopping) connection.disconnect()
            connection.state.first { !it.hasConnection && !it.stopping }
            if (desired?.key == key) {
                hubPrepared = key
                advance()
            }
        }
    }

    private fun releaseHub() {
        invalidateRouteObservation()
        if (!hubClaimed) return
        nativeSetHubGate(hubToken, false, 0)
        if (hubOwner == hubToken) hubOwner = 0
        if (chatOwner === this) chatOwner = null
        hubClaimed = false
    }

    private fun bestNetwork(): Network? = networks.entries.maxByOrNull { (_, capabilities) ->
        (if (capabilities.hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)) 2 else 0) +
            (if (capabilities.hasTransport(NetworkCapabilities.TRANSPORT_WIFI)) 1 else 0)
    }?.key

    private fun updateNetwork() {
        val network = bestNetwork()
        if (network != null && network != lastWorkerNetwork) {
            val exhausted = tunRetries.exhausted
            tunRetries.reset()
            if (exhausted || worker == 0L && phase.value == VpnPhase.Blocked) {
                refreshProfile()
                return
            }
        }
        if (worker != 0L && !stoppingWorker && relayNetwork != network) restartWorker()
        advance()
    }

    private fun restartWorker() {
        hubPrepared = null
        stopWorker()
        desired?.let { prepareHub(it.key) }
    }

    private fun stopWorker() {
        invalidateRouteObservation()
        mutablePublicInternetBlocked.value = false
        relayNetwork = null
        if (worker != 0L && !stoppingWorker) {
            stoppingWorker = true
            nativeStop(worker)
        }
    }

    private fun advance() {
        val current = connection.state.value
        if (destroyed || current.setupPending || worker != 0L || tunRecovery != null || tunRetries.exhausted) return
        val next = desired ?: return
        if (hubPrepared != next.key) return
        if (applied != next) {
            val replacement = runCatching { establishTun(next.settings) }.getOrNull()
            if (replacement == null) {
                publish(VpnPhase.Blocked)
                return
            }
            tun?.close()
            tun = replacement
            applied = next
        }
        val network = bestNetwork()
        if (network == null) {
            setUnderlyingNetworks(emptyArray())
            publish(VpnPhase.Waiting)
            return
        }
        if (!setUnderlyingNetworks(arrayOf(network))) {
            publish(VpnPhase.Blocked)
            return
        }
        relayNetwork = network
        lastWorkerNetwork = network
        workerReadyAt = null
        val configDirectory = File(filesDir, "vpn-arti")
        val descriptor = tun ?: return
        val profile = current.profile?.takeIf {
            current.canSetUp && current.phase != uniffi.harw_mobile_ffi.ConnectionPhase.REVOKED &&
                current.profileVisit() != null && !it.onion.isNullOrBlank()
        }
        chatVisit = current.profileVisit().takeIf { profile != null }
        worker = runCatching {
            System.loadLibrary("harw_mobile_ffi")
            nativeStartWithDns(
                descriptor.fd, configDirectory.absolutePath, next.settings.mode,
                next.settings.nativeRules(), random.nextLong(), hubToken,
                profile?.onion.orEmpty(), profile?.serverNodeId.orEmpty(), profile?.serverPublicKeyHex.orEmpty(),
                next.settings.dnsEndpoint,
            )
        }.getOrDefault(0)
        if (worker == 0L) relayNetwork = null
        publish(if (worker == 0L) VpnPhase.Blocked else VpnPhase.Starting)
    }

    private fun establishTun(settings: ResolvedVpnSettings): ParcelFileDescriptor? {
        val builder = Builder().setSession(harwDisplayContext().getString(R.string.vpn_title)).setMtu(1280).setBlocking(false)
            .addAddress("10.8.0.2", 32).addAddress("fd68:6172:7700::fffc", 128)
            .addRoute("0.0.0.0", 0).addRoute("::", 0)
            .addDnsServer("198.19.255.254").addDnsServer("fd68:6172:7700::fffe")
        if (!settings.deviceWide) settings.packages.forEach(builder::addAllowedApplication)
        if (Build.VERSION.SDK_INT >= 29) builder.setMetered(false)
        return builder.establish()
    }

    @Keep
    private fun protectRelaySocket(fd: Int): Boolean = protectPhysicalRelaySocket(fd, null)

    @Keep
    private fun protectRoleRelaySocket(fd: Int, expectedWorker: Long): Boolean =
        protectPhysicalRelaySocket(fd, expectedWorker)

    private fun protectPhysicalRelaySocket(fd: Int, expectedWorker: Long?): Boolean {
        val network = relayNetwork ?: return false
        if (expectedWorker != null && worker != expectedWorker) return false
        return runCatching {
            if (!protect(fd)) return false
            ParcelFileDescriptor.fromFd(fd).use { socket -> network.bindSocket(socket.fileDescriptor) }
            relayNetwork == network && (expectedWorker == null || worker == expectedWorker)
        }.getOrDefault(false)
    }

    @Keep
    private fun connectionOwnerUid(source: ByteArray, sourcePort: Int, target: ByteArray, targetPort: Int): Int =
        runCatching {
            connectivity.getConnectionOwnerUid(
                OsConstants.IPPROTO_TCP,
                InetSocketAddress(InetAddress.getByAddress(source), sourcePort),
                InetSocketAddress(InetAddress.getByAddress(target), targetPort),
            )
        }.getOrDefault(-1)

    @Keep
    private fun onNativeState(id: Long, code: Int) {
        // Clear a retired/transitioning route before the native event waits
        // for its main-thread state update. Ignore old worker callbacks.
        if (id == worker || worker == 0L) {
            latestNativeRouteState.set(id to code)
            if (code != 2) invalidateRouteObservation()
        }
        main.post {
            if (id != worker) return@post
            if (destroyed) {
                if (code == NATIVE_STOPPED || code == NATIVE_TUN_FAILED || code == NATIVE_TOR_FAILED) releaseHub()
                return@post
            }
            when (code) {
                1 -> if (!stoppingWorker) publish(VpnPhase.Starting)
                2 -> if (!stoppingWorker) {
                    workerReadyAt = SystemClock.elapsedRealtime()
                    publish(VpnPhase.TorReady)
                    val state = connection.state.value
                    val requested = requestedVisit
                    requestedVisit = null
                    if (shouldStartVpnChat(
                            chatVisit, state.profileVisit(), readManualDisconnect(this), readAutoConnect(this),
                            requested, state.phase == uniffi.harw_mobile_ffi.ConnectionPhase.REVOKED,
                        )
                    ) chatVisit?.let { visit ->
                        jobs.launch {
                            // The periodic check may still close its own connection.
                            accessCheckLease.closing.first { !it }
                            if (chatVisit == visit) connection.connect(expected = visit)
                        }
                    }
                    HarwConnectionService.observeVpnHub(this)
                }
                5 -> if (!stoppingWorker) publish(VpnPhase.Retrying)
                NATIVE_STOPPED, NATIVE_TUN_FAILED, NATIVE_TOR_FAILED -> {
                    val restart = stoppingWorker
                    worker = 0
                    chatVisit = null
                    stoppingWorker = false
                    relayNetwork = null
                    if (code == NATIVE_TUN_FAILED) applied = null
                    if (restart) advance()
                    else if (code == NATIVE_TUN_FAILED) recoverTun()
                    else {
                        clearHubConnection()
                        publish(VpnPhase.Blocked)
                    }
                }
            }
        }
    }

    private fun clearHubConnection() {
        hubPrepared = null
        if (!connection.state.value.stopping) connection.disconnect()
    }

    private fun recoverTun() {
        val selection = desired
        clearHubConnection()
        val readyFor = workerReadyAt?.let { SystemClock.elapsedRealtime() - it }
        val backoffMs = selection?.let { tunRetries.afterFailure(readyFor) }
        if (backoffMs == null || selection == null) {
            publish(VpnPhase.Blocked)
            return
        }
        publish(VpnPhase.Retrying)
        tunRecovery = jobs.launch {
            delay(backoffMs)
            tunRecovery = null
            if (desired == selection) prepareHub(selection.key)
        }
    }

    private fun notification(state: VpnPhase) = NotificationCompat.Builder(this, CHANNEL)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(harwDisplayContext().getString(R.string.vpn_title))
        .setContentText(harwDisplayContext().getString(state.text))
        .setContentIntent(PendingIntent.getActivity(
            this, NOTIFICATION, Intent(this, MainActivity::class.java),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
        ))
        .setOngoing(true)
        .build()

    private fun invalidateRouteObservation() {
        routeObservationGeneration.set(null)
        activeRouteObservation.updateAndGet { if (it?.first === this) null else it }
    }

    private fun publish(state: VpnPhase) {
        if (state == VpnPhase.TorReady && !destroyed && !stoppingWorker &&
            tun != null && worker != 0L && desired == applied && chatOwner === this &&
            !routeRevoked.get() && latestNativeRouteState.get() == (worker to 2)) {
            val generation = UUID.randomUUID().toString().replace("-", "")
            routeObservationGeneration.set(generation)
            activeRouteObservation.set(this to generation)
        } else invalidateRouteObservation()
        lockdownEnabled.value = isLockdownEnabled
        mutablePublicInternetBlocked.value = activeVpnBlocksPublicInternetForUid(
            applied = applied?.settings,
            uid = Process.myUid(),
            ready = state == VpnPhase.TorReady && !destroyed && !stoppingWorker && tun != null && worker != 0L,
        )
        mutablePhase.value = state
        notifications.notify(NOTIFICATION, notification(state))
    }

    private fun disableProfile() {
        store.policyKey(connection.state.value.profile?.routePreferenceKey())?.let { key ->
            store.write(key, store.read(key).copy(enabled = false))
        }
    }

    override fun onRevoke() {
        routeRevoked.set(true)
        invalidateRouteObservation()
        main.post {
            disableProfile()
            stopSelf()
        }
    }

    override fun onDestroy() {
        invalidateRouteObservation()
        destroyed = true
        jobs.cancel()
        if (hubClaimed) connection.disconnect()
        stopWorker()
        tun?.close()
        tun = null
        if (worker == 0L) releaseHub()
        connectivity.unregisterNetworkCallback(callback)
        unregisterReceiver(packagesChanged)
        mutablePhase.value = VpnPhase.Off
        super.onDestroy()
    }

    private external fun nativeStartWithDns(
        fd: Int,
        directory: String,
        mode: Int,
        rules: ByteArray,
        seed: Long,
        hubToken: Long,
        onion: String,
        node: String,
        publicKey: String,
        dnsEndpoint: String,
    ): Long
    private external fun nativeChatRouteEpoch(token: Long, worker: Long): Long
    private external fun nativeRetargetChat(
        token: Long, worker: Long, epoch: Long, onion: String, node: String, key: String,
    ): Boolean
    private external fun nativeSetHubGate(token: Long, enabled: Boolean, namespace: Int): Boolean
    private external fun nativeStop(id: Long)

    companion object {
        private const val NATIVE_TUN_FAILED = 4
        private const val NATIVE_STOPPED = 3
        private const val NATIVE_TOR_FAILED = 6
        private const val CHANNEL = "harw_vpn"
        private const val NOTIFICATION = 5421
        private const val STOP = "dev.harw.mobile.VPN_STOP"
        private var hubOwner = 0L
        private var chatOwner: HarwVpnService? = null
        private var requestedVisit: SessionProfileVisit? = null
        private val activeRouteObservation = AtomicReference<Pair<HarwVpnService, String>?>()
        fun observationCurrent(generation: String): Boolean {
            val current = activeRouteObservation.get() ?: return false
            val owner = current.first
            return current.second == generation && !owner.routeRevoked.get() &&
                owner.routeObservationGeneration.get() == generation &&
                owner.latestNativeRouteState.get() == (owner.worker to 2) &&
                owner.worker != 0L && activeRouteObservation.get() === current
        }
        fun ownsHub(): Boolean = hubOwner != 0L

        /** Main-thread observation of a live app-specific VPN route. This is
         * a short-lived diagnostic, not authorization or proof of fail-closed egress. */
        fun observeApprovedCaller(app: HarwApplication, caller: IncomingApp,
                                  reviewedPolicyKey: String): VpnRouteWire.Observation? {
            check(Looper.myLooper() == Looper.getMainLooper())
            val owner = chatOwner ?: return null
            val applied = owner.applied ?: return null
            val generation = owner.routeObservationGeneration.get() ?: return null
            if (owner.application !== app || owner.hubToken != hubOwner || !owner.hubClaimed ||
                owner.destroyed || owner.stoppingWorker || owner.tun == null || owner.worker == 0L ||
                owner.relayNetwork == null || owner.desired != applied ||
                phase.value != VpnPhase.TorReady || !observationCurrent(generation) || applied.key != reviewedPolicyKey ||
                !caller.unchanged(app)) return null
            val state = owner.connection.state.value
            if (state.setupPending || state.forgetRequired) return null
            val profile = state.profile?.takeUnless { it.onion.isNullOrBlank() } ?: return null
            val currentKey = owner.store.policyKey(profile.routePreferenceKey()) ?: return null
            if (currentKey != reviewedPolicyKey) return null
            val policy = owner.store.read(currentKey)
            val observation = approvedVpnCallerRoute(policy, applied.settings, caller.uid,
                listOf(caller.packageName), sharedUid = false, ready = true,
                lockdown = owner.isLockdownEnabled) { vpnAppIdentity(owner.packageManager, it) } ?: return null
            if (observation.signer != caller.signer || !caller.unchanged(app) ||
                !observationCurrent(generation)) return null
            val now = SystemClock.elapsedRealtime()
            return VpnRouteWire.Observation(
                if (observation.route == VpnRoute.OnionOnly) VpnRouteWire.Mode.OnionOnly
                else VpnRouteWire.Mode.InternetAndOnion,
                generation, now, now + VpnRouteWire.MAX_AGE_MS, observation.lockdown,
            )
        }

        fun readyForChat(visit: SessionProfileVisit?): Boolean {
            val owner = chatOwner ?: return false
            return visit != null && owner.hubToken == hubOwner && owner.chatVisit == visit &&
                !owner.destroyed && !owner.stoppingWorker && owner.worker != 0L &&
                phase.value == VpnPhase.TorReady
        }

        /** Only a visible connection request can restart a previously
         * authorized VPN. A sticky service restoration just waits for the gate. */
        fun requestChat(activity: android.app.Activity, expected: SessionProfileVisit) {
            if (readyForChat(expected) || readManualDisconnect(activity)) return
            if (runCatching { VpnService.prepare(activity) == null }.getOrDefault(false)) {
                requestedVisit = expected
                if (!ownsHub() && runCatching { refresh(activity) }.isFailure) requestedVisit = null
            }
        }

        fun needsChatRoute(visit: SessionProfileVisit?): Boolean =
            ownsHub() && (visit == null || chatOwner?.chatVisit != visit)

        fun captureChatRoute(expected: SessionProfileVisit?, destination: ServerProfile?): ChatRouteChange? {
            if (!ownsHub()) return null
            val owner = checkNotNull(chatOwner) { "Harw VPN changed. Review the session source again." }
            check(destination == null || !destination.onion.isNullOrBlank()) { "Harw VPN needs an exact session Onion." }
            val worker = owner.worker
            val epoch = owner.nativeChatRouteEpoch(owner.hubToken, worker)
            check(!owner.destroyed && !owner.stoppingWorker && worker != 0L && epoch > 0L) {
                "Harw VPN is waiting for its protected route. Review the session source again when it is ready."
            }
            return ChatRouteChange(owner, worker, epoch, expected, destination)
        }

        fun withdrawChatRoute(expected: SessionProfileVisit?) {
            val owner = chatOwner ?: return
            if (expected == null || owner.chatVisit != expected || owner.destroyed || owner.stoppingWorker) return
            val worker = owner.worker
            val epoch = owner.nativeChatRouteEpoch(owner.hubToken, worker)
            if (epoch > 0L && owner.nativeRetargetChat(owner.hubToken, worker, epoch, "", "", "")) {
                owner.chatVisit = null
            }
        }

        private val mutablePhase = MutableStateFlow(VpnPhase.Off)
        val phase = mutablePhase.asStateFlow()
        private val mutablePublicInternetBlocked = MutableStateFlow(false)
        val publicInternetBlocked = mutablePublicInternetBlocked.asStateFlow()
        private val lockdownEnabled = MutableStateFlow(false)
        val lockdown = lockdownEnabled.asStateFlow()

        fun refresh(context: Context) {
            ContextCompat.startForegroundService(context, Intent(context, HarwVpnService::class.java))
        }

        fun stop(context: Context) {
            ContextCompat.startForegroundService(context, Intent(context, HarwVpnService::class.java).setAction(STOP))
        }
    }

    class ChatRouteChange internal constructor(
        private val owner: HarwVpnService,
        private val worker: Long,
        private val epoch: Long,
        private val previous: SessionProfileVisit?,
        private val expectedDestination: ServerProfile?,
    ) {
        fun commit(next: SessionProfileVisit?, destination: ServerProfile?): Boolean {
            if (chatOwner !== owner || owner.destroyed || owner.stoppingWorker || owner.worker != worker ||
                owner.connection.state.value.selectedProfileVisit() != previous || destination != expectedDestination ||
                (next == null) != (destination == null)
            ) return false
            if (!owner.nativeRetargetChat(
                    owner.hubToken, worker, epoch, destination?.onion.orEmpty(),
                    destination?.serverNodeId.orEmpty(), destination?.serverPublicKeyHex.orEmpty(),
                )
            ) return false
            owner.chatVisit = next
            return true
        }
    }
}
