package dev.harw.mobile

import android.content.BroadcastReceiver
import android.content.Context
import android.content.Intent
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.withLock

internal fun connectionBootAllowed(
    action: String?, auto: Boolean, manualDisconnect: Boolean, hasProfile: Boolean,
): Boolean = (action == Intent.ACTION_BOOT_COMPLETED || action == Intent.ACTION_MY_PACKAGE_REPLACED) &&
    auto && !manualDisconnect && hasProfile

/** Brings back the background connection after a restart of the phone or an update of the app. */
internal class ConnectionBootReceiver : BroadcastReceiver() {
    override fun onReceive(context: Context, intent: Intent) {
        val app = context.applicationContext
        val action = intent.action
        val pending = goAsync()
        CoroutineScope(Dispatchers.IO).launch {
            try {
                val hasProfile = SharedStorageLock.withLock {
                    val store = DeviceStore(app)
                    !store.hasPendingReset() && store.hasSavedIdentity() && store.readSessionProfiles().active != null
                }
                if (connectionBootAllowed(action, readAutoConnect(app), readManualDisconnect(app), hasProfile)) {
                    HarwConnectionService.restoreAfterBoot(app)
                }
            } catch (_: Exception) {
                // Android can refuse the start. The periodic check stays.
            } finally {
                pending.finish()
            }
        }
    }
}
