package dev.harw.paired

import android.content.ComponentName
import android.content.Context
import android.content.Intent
import android.content.ServiceConnection
import android.content.pm.PackageManager
import android.os.Binder
import android.os.IBinder
import android.os.Looper
import android.os.Parcel
import android.os.Process
import android.os.UserHandle
import java.io.Closeable
import java.security.MessageDigest
import java.util.concurrent.atomic.AtomicBoolean
import java.util.concurrent.atomic.AtomicReference

internal data class HarwInstallIdentity(val uid: Int, val installed: Long, val updated: Long)

@Suppress("DEPRECATION")
internal fun trustedHarwInstall(app: Context, expectedSigner: String): HarwInstallIdentity? {
    if (!expectedSigner.isPin()) return null
    return try {
        val pm = app.packageManager
        val info = pm.getPackageInfo("dev.harw.mobile", PackageManager.GET_SIGNING_CERTIFICATES)
        val uid = info.applicationInfo?.uid ?: return null
        if (uid == Process.myUid() || UserHandle.getUserHandleForUid(uid) != Process.myUserHandle() ||
            info.sharedUserId != null || pm.getPackagesForUid(uid)?.singleOrNull() != "dev.harw.mobile"
        ) return null
        val signer = info.signingInfo?.apkContentsSigners?.singleOrNull() ?: return null
        val sha = MessageDigest.getInstance("SHA-256").digest(signer.toByteArray())
            .joinToString("") { "%02x".format(it.toInt() and 255) }
        if (sha == expectedSigner) HarwInstallIdentity(uid, info.firstInstallTime, info.lastUpdateTime) else null
    } catch (_: Exception) { null }
}

// Compile this file and OwnerWire.kt into each client. The app must declare
// package visibility for dev.harw.mobile. expectedSigner is provisioned by
// the app's trusted release configuration, never by the service it validates.
class PairedOwnerClient private constructor(
    private val app: Context,
    private val expectedSigner: String,
    private val ready: (Boolean) -> Unit,
) : Closeable {
    private val token = Binder()
    private val remote = AtomicReference<IBinder?>()
    private val closed = AtomicBoolean()
    private val busy = AtomicBoolean()
    private val target = ComponentName("dev.harw.mobile", "dev.harw.mobile.PairedOwnerService")

    private fun identity() = trustedHarwInstall(app, expectedSigner)

    private val pinned = identity()
    private val connection = object : ServiceConnection {
        override fun onServiceConnected(name: ComponentName, service: IBinder) {
            if (closed.get()) return
            if (name != target || pinned == null || pinned != identity() ||
                !remote.compareAndSet(null, service)
            ) {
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
            if (closed.get()) return
            close()
            ready(false)
        }
    }

    companion object {
        // A bind obtains no job. OPEN requires a pre-existing reviewed offer.
        fun bind(context: Context, expectedSigner: String, ready: (Boolean) -> Unit): PairedOwnerClient? {
            check(Looper.myLooper() == Looper.getMainLooper())
            val client = PairedOwnerClient(context.applicationContext, expectedSigner, ready)
            if (client.pinned == null) return null
            val bound = try {
                client.app.bindService(Intent().setComponent(client.target), client.connection,
                    Context.BIND_AUTO_CREATE)
            } catch (_: SecurityException) { false }
            if (!bound) client.close()
            return client.takeIf { bound }
        }
    }

    // Invoke on IO. Never replay an ambiguous effect. A new separately
    // authorized STATUS can reconcile a timed-out write.
    fun request(call: JobCall): JobReply {
        check(Looper.myLooper() != Looper.getMainLooper())
        val endpoint = remote.get() ?: return JobReply.Unavailable
        if (closed.get() || pinned == null || identity() != pinned || !busy.compareAndSet(false, true))
            return JobReply.Denied
        val data = Parcel.obtain()
        val response = Parcel.obtain()
        try {
            OwnerWire.send(data, token, call)
            if (!endpoint.transact(OwnerWire.TRANSACTION, data, response, 0)) return JobReply.Unavailable
            val value = OwnerWire.read(response, call)
            if (closed.get() || remote.get() !== endpoint || !endpoint.isBinderAlive || identity() != pinned)
                return JobReply.AckUnknown
            return value
        } catch (_: Exception) {
            return JobReply.AckUnknown
        } finally {
            data.recycle()
            response.recycle()
            busy.set(false)
        }
    }

    // Request CLOSE on IO before unbinding if the visit is still reachable.
    override fun close() {
        if (closed.compareAndSet(false, true)) {
            remote.set(null)
            try { app.unbindService(connection) } catch (_: IllegalArgumentException) { }
        }
    }
}
