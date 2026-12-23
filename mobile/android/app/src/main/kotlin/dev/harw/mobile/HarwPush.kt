package dev.harw.mobile

import com.google.firebase.FirebaseApp
import com.google.firebase.messaging.FirebaseMessaging
import com.google.firebase.messaging.FirebaseMessagingService
import com.google.firebase.messaging.RemoteMessage

private const val UpdateTopic = "updates"

/** Abonniert den Update-Kanal; ohne google-services.json oder Play-Dienste bleibt es still bei der Hintergrundprüfung. */
internal fun subscribeUpdatePush() {
    try {
        FirebaseMessaging.getInstance().subscribeToTopic(UpdateTopic)
    } catch (_: Throwable) {
    }
}

/** Updates retain their existing topic. A DoD hint has its own private,
 * device-only path. It cannot start a connection or carry event details.
 * Google never learns of news of an assistant: PersonalUiaAlerts asks the server itself. */
internal class HarwPushService : FirebaseMessagingService() {
    override fun onMessageReceived(message: RemoteMessage) {
        if (message.data["type"] == "dod_wake") {
            val sender = runCatching { FirebaseApp.getInstance().options.gcmSenderId }.getOrNull()
            val hint = dodWakeHint(message.data, message.from, sender, message.notification != null) ?: return
            receiveDodWake(applicationContext, hint)
            return
        }
        if (message.data["type"] != "update") return
        Thread {
            val info = AppUpdates.fetchLatest() ?: return@Thread
            if (info.versionCode > AppUpdates.installedCode(this)) AppUpdates.notify(this, info)
        }.start()
    }

    override fun onNewToken(token: String) {
        subscribeUpdatePush()
        // Never queue a raw token. After authorization, request the SDK's latest
        // value so an out-of-order callback cannot roll the registration back.
        if (markDodWakeRotation(applicationContext)) {
            mainExecutor.execute { (application as HarwApplication).existingConnection?.dodWake?.tokenChanged() }
        }
    }
}
