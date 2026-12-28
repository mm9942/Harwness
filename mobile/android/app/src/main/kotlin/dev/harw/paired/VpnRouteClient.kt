package dev.harw.paired

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.os.IBinder
import android.os.Looper
import android.os.Parcel
import android.os.SystemClock
import java.io.Closeable
import java.util.UUID
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

/**
 * Read-only query of a pinned Harw install, using the same current-signature
 * and OS-user checks as the paired job client. Never learns a pin or changes
 * VPN configuration. The returned observation is not a network route grant.
 */
internal class VpnRouteClient private constructor(
    private val app: Context,
    private val expectedSigner: String,
    private val ready: (Boolean) -> Unit,
) : Closeable {
    private val target = ComponentName("dev.harw.mobile", VpnRouteWire.SERVICE)
    private val pinned = trustedHarwInstall(app, expectedSigner)
    private val remote = AtomicReference<IBinder?>()
    private val busy = AtomicBoolean()
    private val closed = AtomicBoolean()

    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, service: IBinder) {
            if (closed.get()) return
            if (name != target || pinned == null || trustedHarwInstall(app, expectedSigner) != pinned ||
                !remote.compareAndSet(null, service)) {
                close()
                ready(false)
                return
            }
            ready(true)
        }
        override fun onServiceDisconnected(name: ComponentName) = failed()
        override fun onBindingDied(name: ComponentName) = failed()
        override fun onNullBinding(name: ComponentName) = failed()
        private fun failed() {
            if (!closed.get()) {
                close()
                ready(false)
            }
        }
    }

    companion object {
        fun bind(context: Context, expectedSigner: String, ready: (Boolean) -> Unit): VpnRouteClient? {
            check(Looper.myLooper() == Looper.getMainLooper())
            val client = VpnRouteClient(context.applicationContext, expectedSigner, ready)
            if (client.pinned == null) return null
            val bound = try {
                client.app.bindService(Intent().setComponent(client.target), client.connection, Context.BIND_AUTO_CREATE)
            } catch (_: Exception) { false }
            if (!bound) client.close()
            return client.takeIf { bound }
        }
    }

    /** IO only. No automatic retries. Null means no current verified evidence. */
    fun observe(): VpnRouteWire.Observation? {
        check(Looper.myLooper() != Looper.getMainLooper())
        val endpoint = remote.get() ?: return null
        if (closed.get() || pinned == null || trustedHarwInstall(app, expectedSigner) != pinned ||
            !busy.compareAndSet(false, true)) return null
        val data = Parcel.obtain()
        val response = Parcel.obtain()
        try {
            if (endpoint.interfaceDescriptor != VpnRouteWire.NAME) return null
            val nonce = UUID.randomUUID().toString().replace("-", "")
            VpnRouteWire.send(data, nonce)
            if (!endpoint.transact(VpnRouteWire.TRANSACTION, data, response, 0)) return null
            val value = VpnRouteWire.read(response, nonce, SystemClock.elapsedRealtime()) ?: return null
            if (closed.get() || remote.get() !== endpoint || !endpoint.isBinderAlive ||
                trustedHarwInstall(app, expectedSigner) != pinned || !value.fresh(SystemClock.elapsedRealtime()))
                return null
            return value
        } catch (_: Exception) {
            return null
        } finally {
            data.recycle()
            response.recycle()
            busy.set(false)
        }
    }

    override fun close() {
        if (closed.compareAndSet(false, true)) {
            remote.set(null)
            try { app.unbindService(connection) } catch (_: IllegalArgumentException) { }
        }
    }
}
