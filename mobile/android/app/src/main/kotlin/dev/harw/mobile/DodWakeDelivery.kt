package dev.harw.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.core.app.NotificationCompat
import java.util.concurrent.atomic.AtomicLong
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withTimeoutOrNull

private const val WakeChannel = "dod_wake"
private const val WakeNotification = 1106

/** Close the short gap between a UI opt-out and durable local erasure. */
@Volatile internal var dodWakeSuppressed = false
// A callback may race both the initial SDK token request and a rotation. Count
// changes in process without retaining a token or a fingerprint of a token.
internal val dodWakeTokenEpoch = AtomicLong()

internal fun cancelDodWake(context: Context) {
    runCatching { context.getSystemService(NotificationManager::class.java)?.cancel(WakeNotification) }
}

internal fun dodWakeDeliveryAllowed(context: Context): Boolean = runCatching {
    val manager = context.getSystemService(NotificationManager::class.java) ?: return false
    val channel = manager.getNotificationChannel(WakeChannel)
    manager.areNotificationsEnabled() && channel?.importance != NotificationManager.IMPORTANCE_NONE &&
        channel?.group?.let { manager.getNotificationChannelGroup(it)?.isBlocked } != true
}.getOrDefault(false)

// Both Firebase callbacks run on its worker thread. Finish only the bounded
// local transaction here. Do not initialize a connection, dial or wait for Tor.
private fun updateDodWake(context: Context, operation: DeviceStore.(DodWakeConsent, Long) -> Boolean): Boolean =
    runCatching {
        runBlocking {
            withTimeoutOrNull(2_000L) {
                SharedStorageLock.withLock {
                    if (dodWakeSuppressed || readManualDisconnect(context)) return@withLock false
                    val store = DeviceStore(context)
                    val saved = store.readDodWake() ?: return@withLock false
                    val now = dodWakeNow()
                    if (saved.withdrawn || !saved.grant.current(now)) return@withLock false
                    store.operation(saved, now)
                }
            } == true
        }
    }.getOrDefault(false)

internal fun markDodWakeRotation(context: Context): Boolean {
    dodWakeTokenEpoch.incrementAndGet()
    return updateDodWake(context) { saved, _ ->
        cancelDodWake(context)
        writeDodWake(saved.copy(rotate = true, notice = null))
        true
    }
}

internal fun receiveDodWake(context: Context, hint: String) {
    if (!dodWakeDeliveryAllowed(context)) return
    updateDodWake(context) { saved, now ->
        val next = saved.receive(hint, now) ?: return@updateDodWake false
        val manager = context.getSystemService(NotificationManager::class.java) ?: return@updateDodWake false
        val display = context.harwDisplayContext()
        manager.createNotificationChannel(NotificationChannel(
            WakeChannel, display.getString(R.string.dod_wake_channel), NotificationManager.IMPORTANCE_HIGH,
        ))
        if (!dodWakeDeliveryAllowed(context)) return@updateDodWake false
        // Mint a local one-shot URI unrelated to the untrusted hint. Its only
        // possible destination is the private, unlock-gated DoD inbox.
        val intent = Intent(context, DodWakeActivity::class.java)
            .setData(Uri.parse(dodWakeLink(checkNotNull(next.notice))))
        val pending = PendingIntent.getActivity(context, WakeNotification, intent,
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT)
        val public = NotificationCompat.Builder(context, WakeChannel)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle(display.getString(R.string.app_name))
            .setContentText(display.getString(R.string.dod_wake_public))
            .build()
        val notification = NotificationCompat.Builder(context, WakeChannel)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle(display.getString(R.string.app_name))
            .setContentText(display.getString(R.string.dod_wake_public))
            .setPublicVersion(public)
            .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
            .setCategory(NotificationCompat.CATEGORY_STATUS)
            .setOnlyAlertOnce(true)
            .setAutoCancel(true)
            .setTimeoutAfter(next.grant.noticeMillis(now))
            .setContentIntent(pending)
            .build()
        writeDodWake(next)
        if (dodWakeSuppressed || readManualDisconnect(context)) return@updateDodWake false
        manager.notify(WakeNotification, notification)
        true
    }
}
