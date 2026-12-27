package dev.harw.mobile

import android.app.Service
import android.content.Intent
import android.os.Binder
import android.os.Build
import android.os.IBinder
import android.os.Looper
import android.os.Parcel
import dev.harw.paired.VpnRouteWire
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout

/**
 * Separate read-only service. Binding does not start the VPN or grant any
 * protected operations. Every query is limited to the caller's own explicit
 * signer-pinned rule in the current Harw VPN policy.
 */
internal class HarwVpnRouteService : Service() {
    private val endpoint = object : Binder() {
        init { attachInterface(null, VpnRouteWire.NAME) }

        override fun onTransact(code: Int, data: Parcel, reply: Parcel?, flags: Int): Boolean {
            if (code == IBinder.INTERFACE_TRANSACTION) return super.onTransact(code, data, reply, flags)
            if (code != VpnRouteWire.TRANSACTION || reply == null ||
                (flags and IBinder.FLAG_ONEWAY) != 0 || Looper.myLooper() == Looper.getMainLooper()) return false
            val nonce = try { VpnRouteWire.receive(data) } catch (_: Exception) { return false }
            val result = try { observe() } catch (_: Exception) { null }
            VpnRouteWire.write(reply, nonce, result)
            return true
        }
    }

    private fun observe(): VpnRouteWire.Observation? {
        if (Build.VERSION.SDK_INT < 29) return null
        val app = application as? HarwApplication ?: return null
        // Determine the caller package on the *incoming* Binder stack. The
        // expected signer is taken from the saved user-reviewed VPN rule,
        // never from the wire or from a newly observed installed certificate.
        val uid = Binder.getCallingUid()
        val packageName = packageManager.getPackagesForUid(uid)?.singleOrNull() ?: return null
        val state = app.existingConnection?.state?.value ?: return null
        if (state.setupPending || state.forgetRequired) return null
        val profile = state.profile?.takeUnless { it.onion.isNullOrBlank() } ?: return null
        val store = VpnSettingsStore(this)
        val key = store.policyKey(profile.routePreferenceKey()) ?: return null
        val policy = store.read(key)
        if (!policy.enabled) return null
        val rule = policy.rules.singleOrNull { it.packageName == packageName } ?: return null
        val caller = IncomingApp.capture(app, InstalledAppPin(rule.packageName, rule.signer)) ?: return null

        // Re-evaluate the *actual* owner/TUN/worker and freshly resolved rule
        // on the main-thread owner. Captured OS evidence remains independent
        // of the current native route and is rechecked before delivery.
        return runBlocking {
            withTimeout(2000L) {
                withContext(Dispatchers.Main.immediate) {
                    HarwVpnService.observeApprovedCaller(app, caller, key)
                }
            }
        }?.takeIf { caller.unchanged(app) && HarwVpnService.observationCurrent(it.generation) &&
            it.fresh(android.os.SystemClock.elapsedRealtime()) }
    }

    override fun onBind(intent: Intent): IBinder? =
        if (intent.component?.className == HarwVpnRouteService::class.java.name) endpoint else null
}
