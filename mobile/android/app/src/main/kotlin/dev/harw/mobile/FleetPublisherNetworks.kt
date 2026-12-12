package dev.harw.mobile

import android.content.Context
import android.net.ConnectivityManager
import android.net.Network
import android.net.NetworkCapabilities
import androidx.annotation.Keep

/**
 * Physical-network observation for one native fleet role owner. The role
 * service creates and closes this observer independently of visible chats.
 */
@Keep
internal class FleetPublisherNetworks(context: Context) : AutoCloseable {
    private val connectivity = checkNotNull(
        context.applicationContext.getSystemService(ConnectivityManager::class.java),
    )
    private val lock = Any()
    @Volatile private var owner = 0L
    @Volatile private var selected: Network? = null
    private var offered: Network? = null

    private val callback = object : ConnectivityManager.NetworkCallback() {
        override fun onAvailable(network: Network) = synchronized(lock) {
            if (owner == 0L) return@synchronized
            offered = network
            publish(null)
        }

        override fun onCapabilitiesChanged(network: Network, capabilities: NetworkCapabilities) = synchronized(lock) {
            if (owner == 0L || offered != network) return@synchronized
            publish(network.takeIf { capabilities.isPhysicalInternet() && connectivity.activeNetwork == network })
        }

        override fun onLost(network: Network) = synchronized(lock) {
            if (owner != 0L && offered == network) {
                offered = null
                publish(null)
            }
        }
    }

    init {
        System.loadLibrary("harw_mobile_ffi")
        owner = try {
            nativeClaim()
        } catch (_: UnsatisfiedLinkError) {
            0L
        }
        check(owner != 0L) { "Fleet publisher network observation is unavailable" }
        try {
            connectivity.registerDefaultNetworkCallback(callback)
        } catch (error: Exception) {
            nativeRelease(owner)
            owner = 0L
            throw error
        }
    }

    /** Re-observe the actual default route before an explicit publication retry. */
    fun refresh() = synchronized(lock) {
        if (owner == 0L) return@synchronized
        val network = connectivity.activeNetwork
        offered = network
        publish(network?.takeIf { connectivity.getNetworkCapabilities(it)?.isPhysicalInternet() == true })
    }

    private fun publish(network: Network?) {
        selected = network
        nativeNetworkChanged(owner, network?.networkHandle ?: 0L)
    }

    @Keep
    private fun physicalNetworkCurrent(handle: Long): Boolean {
        val network = selected ?: return false
        return runCatching {
            owner != 0L && handle == network.networkHandle &&
                connectivity.activeNetwork == network &&
                connectivity.getNetworkCapabilities(network)?.isPhysicalInternet() == true &&
                selected == network
        }.getOrDefault(false)
    }

    override fun close() = synchronized(lock) {
        val retiring = owner
        if (retiring == 0L) return@synchronized
        owner = 0L
        offered = null
        selected = null
        nativeRelease(retiring)
        runCatching { connectivity.unregisterNetworkCallback(callback) }
        Unit
    }

    private external fun nativeClaim(): Long
    private external fun nativeNetworkChanged(owner: Long, physicalNetwork: Long)
    private external fun nativeRelease(owner: Long)
}

private fun NetworkCapabilities.isPhysicalInternet() =
    hasCapability(NetworkCapabilities.NET_CAPABILITY_INTERNET) &&
        hasCapability(NetworkCapabilities.NET_CAPABILITY_NOT_VPN) &&
        hasCapability(NetworkCapabilities.NET_CAPABILITY_VALIDATED)
