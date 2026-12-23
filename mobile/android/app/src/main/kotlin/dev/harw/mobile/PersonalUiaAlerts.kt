package dev.harw.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.os.SystemClock
import androidx.core.app.NotificationCompat
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.combine
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import uniffi.harw_mobile_ffi.MobilePersonalUiaAlert
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal const val OpenPersonalUiaAction = "dev.harw.mobile.OPEN_PERSONAL_UIA_ALERT"
private const val Channel = "personal-uia-alerts-v1"
private const val Tag = "personal-uia-alert"
private const val NotificationId = 1041
private const val NoticeTag = "personal-uia-notice-alert"
private const val NoticeNotificationId = 1045
private const val AlertRoundMs = 60_000L

/** Every tap link begins like this. The rest is random. */
internal const val PersonalUiaAlertLink = "harw-alert://personal/"

/** The link of a notice. A chat link has the key Unit, so neither replaces the other. */
private object NoticeAlert

internal val personalUiaAlertLinks = AlertNavigation<Any, PersonalUiaAlertVisit>("personal", 2)

/** The notification that belongs to the live binding of this process. Main thread only. */
private var livePersonalUiaAlertTag: String? = null

internal fun String.isAlertDigest() = length == 64 && all { it in '0'..'9' || it in 'a'..'f' }

/** Also true for a link of an earlier process. HarwConnection.openSavedPersonalUiaAlert resolves that one. */
internal fun isPersonalUiaAlertLink(link: String?): Boolean =
    link != null && link.length <= 128 && link.startsWith(PersonalUiaAlertLink)

/** No name, avatar, draft, user prompt or transcript is retained by this observer. */
internal class PersonalUiaAlertWatch(
    val source: PersonalUiaSource,
    val slot: Any,
    val scope: String,
    val baseline: String?,
    private val checked: Long,
    private val validFor: ULong,
) {
    fun remaining(now: Long = SystemClock.elapsedRealtime()) = remainingPersonalUiaGrant(checked, validFor, now)
    fun matches(current: PersonalUiaSource?, selected: Any?) = current == source && selected === slot
    fun current(connection: HarwConnection): Boolean =
        remaining() > 0L && connection.personalUiaAlerts.enabled.value === this && connection.personalUiaSourceCurrent(source) &&
            connection.personalUiaSelections.value.selectedSlot === slot
}

internal data class PersonalUiaAlertVisit(
    val watch: PersonalUiaAlertWatch,
    val event: String,
    /** Opens the notices and not the chat. */
    val notices: Boolean = false,
) {
    fun current(connection: HarwConnection): Boolean {
        val consent = connection.personalUiaAlerts
        return watch.current(connection) && (if (notices) consent.latestNotice else consent.latest) === this
    }
}

/** The live binding of the selected assistant, which allows opening the exact message.
 * It lasts for one authenticated selection and connection and is no consent: that one is
 * saved in PersonalUiaAlertChoices. Returning to the same selection never revives an old link. */
internal class PersonalUiaAlertConsent {
    private val mutable = MutableStateFlow<PersonalUiaAlertWatch?>(null)
    val enabled = mutable.asStateFlow()
    @Volatile
    var latest: PersonalUiaAlertVisit? = null
        private set
    @Volatile
    var latestNotice: PersonalUiaAlertVisit? = null
        private set

    /** An event equal to [baseline] is not reported. Null reports the event of [reply] itself. */
    fun start(
        source: PersonalUiaSource, slot: Any, reply: MobilePersonalUiaAlert, started: Long, now: Long,
        baseline: String? = reply.eventDigest,
    ): Boolean {
        val scope = reply.scopeDigest ?: return false
        if (reply.status != Status.READY || !scope.isAlertDigest() || reply.eventDigest?.isAlertDigest() == false) return false
        if (remainingPersonalUiaGrant(started, reply.validForMillis, now) <= 0L) return false
        return mutable.compareAndSet(
            null, PersonalUiaAlertWatch(source, slot, scope, baseline, started, reply.validForMillis),
        )
    }

    fun stop(watch: PersonalUiaAlertWatch? = enabled.value) {
        if (watch != null && mutable.compareAndSet(watch, null)) {
            clear(watch)
            clearNotice(watch)
        }
    }

    fun clear(watch: PersonalUiaAlertWatch) {
        if (latest?.watch === watch) {
            latest = null
            personalUiaAlertLinks.withdraw(Unit)
        }
    }

    fun clearNotice(watch: PersonalUiaAlertWatch) {
        if (latestNotice?.watch === watch) {
            latestNotice = null
            personalUiaAlertLinks.withdraw(NoticeAlert)
        }
    }

    /** `event` is a new one according to the saved progress. None withdraws the shown one. */
    fun reconcileNotice(watch: PersonalUiaAlertWatch, event: String?): PersonalUiaAlertVisit? {
        if (enabled.value !== watch || event == null) {
            clearNotice(watch)
            return null
        }
        latestNotice?.takeIf { it.watch === watch && it.event == event }?.let { return it }
        clearNotice(watch)
        return PersonalUiaAlertVisit(watch, event, notices = true).also { latestNotice = it }
    }

    fun reconcile(watch: PersonalUiaAlertWatch, reply: MobilePersonalUiaAlert?): PersonalUiaAlertVisit? {
        if (enabled.value !== watch) return null
        if (reply == null) {
            clear(watch)
            return null
        }
        when (reply.status) {
            Status.READY -> if (reply.scopeDigest != watch.scope || reply.validForMillis == 0uL) {
                stop(watch)
                return null
            }
            Status.BUSY, Status.UNAVAILABLE -> {
                clear(watch)
                return null
            }
            else -> {
                stop(watch)
                return null
            }
        }
        val event = reply.eventDigest
        if (event == null || !event.isAlertDigest() || event == watch.baseline) {
            clear(watch)
            return null
        }
        latest?.takeIf { it.event == event }?.let { return it }
        clear(watch)
        return PersonalUiaAlertVisit(watch, event).also { latest = it }
    }
}

internal fun installPersonalUiaChannel(context: Context, manager: NotificationManager) {
    manager.createNotificationChannel(
        NotificationChannel(Channel, context.getString(R.string.uia_alert_channel), NotificationManager.IMPORTANCE_DEFAULT),
    )
}

internal fun personalUiaNotificationsAvailable(manager: NotificationManager) =
    manager.areNotificationsEnabled() && manager.getNotificationChannel(Channel)?.importance?.let {
        it != NotificationManager.IMPORTANCE_NONE
    } == true

internal fun issuePersonalUiaAlertLink(visit: PersonalUiaAlertVisit): String =
    personalUiaAlertLinks.issue(if (visit.notices) NoticeAlert else Unit, visit)

internal fun withdrawPersonalUiaAlertLink(notices: Boolean) =
    personalUiaAlertLinks.withdraw(if (notices) NoticeAlert else Unit)

internal fun livePersonalUiaAlertPosted(tag: String) {
    livePersonalUiaAlertTag = tag
}

/** Forgets the live notification unless it has this [tag]. It stays in the status bar. */
internal fun keepLivePersonalUiaAlert(tag: String?) {
    if (livePersonalUiaAlertTag != tag) livePersonalUiaAlertTag = null
}

/** Cancels only the live notification of this process. One of an earlier process or of the
 * periodic check stays: it was not read yet and is not shown again. */
internal fun cancelPersonalUiaAlert(manager: NotificationManager) {
    personalUiaAlertLinks.withdraw(Unit)
    livePersonalUiaAlertTag?.let { manager.cancel(it, NotificationId) }
    livePersonalUiaAlertTag = null
}

/** One slot per assistant and kind. A digest, because the status bar service sees the tag. */
internal fun personalUiaAlertTag(profileId: String, instanceId: String, notices: Boolean): String =
    (if (notices) NoticeTag else Tag) + ":" + sha256Hex("$profileId\n$instanceId".encodeToByteArray())

/** The notifications of one assistant. */
internal fun cancelPersonalUiaAlerts(manager: NotificationManager, profileId: String, instanceId: String) {
    cancelPersonalUiaAlerts(manager, profileId, instanceId, notices = false)
    cancelPersonalUiaAlerts(manager, profileId, instanceId, notices = true)
}

internal fun cancelPersonalUiaAlerts(
    manager: NotificationManager, profileId: String, instanceId: String, notices: Boolean,
) {
    val tag = personalUiaAlertTag(profileId, instanceId, notices)
    if (livePersonalUiaAlertTag == tag) livePersonalUiaAlertTag = null
    manager.cancel(tag, if (notices) NoticeNotificationId else NotificationId)
}

/** All of them, also those of an earlier process or version. */
internal fun withdrawPersonalUiaAlerts(manager: NotificationManager) {
    withdrawPersonalUiaAlertLink(notices = false)
    withdrawPersonalUiaAlertLink(notices = true)
    livePersonalUiaAlertTag = null
    runCatching {
        for (item in manager.activeNotifications) {
            val tag = item.tag ?: continue
            val prefix = when (item.id) {
                NotificationId -> Tag
                NoticeNotificationId -> NoticeTag
                else -> continue
            }
            if (tag == prefix || tag.startsWith("$prefix:")) manager.cancel(tag, item.id)
        }
    }
}

/** Neither a name nor a text, and hidden on the lock screen. False means that posting failed. */
internal fun postPersonalUiaAlert(
    context: Context, manager: NotificationManager, tag: String, link: String, notices: Boolean,
): Boolean = try {
    val display = context.harwDisplayContext()
    val id = if (notices) NoticeNotificationId else NotificationId
    val tap = PendingIntent.getActivity(
        context, id,
        Intent(context, MainActivity::class.java)
            .setAction(OpenPersonalUiaAction)
            .setData(Uri.parse(link))
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT,
    )
    val notice = NotificationCompat.Builder(context, Channel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(display.getString(if (notices) R.string.uia_notices_alert_title else R.string.uia_alert_title))
        .setContentText(display.getString(if (notices) R.string.uia_notices_alert_text else R.string.uia_alert_text))
        .setContentIntent(tap)
        .setAutoCancel(true)
        .setCategory(NotificationCompat.CATEGORY_MESSAGE)
        .setVisibility(NotificationCompat.VISIBILITY_SECRET)
        .build()
    manager.notify(tag, id, notice)
    true
} catch (_: Exception) {
    false
}

/** The existing connection service owns a single low-rate observer. It starts again with every
 * connection for the saved consents and never selects an assistant or advances read state.
 * AccessRequestCheckJob looks while no connection is open. */
internal suspend fun observePersonalUiaAlerts(
    context: Context, connection: HarwConnection, manager: NotificationManager,
) {
    combine(connection.state.map(::personalUiaSource), personalUiaAlertChanges) { source, changes -> source to changes }
        .distinctUntilChanged()
        .collectLatest { (source, _) ->
            if (source == null) return@collectLatest
            try {
                while (true) {
                    try {
                        val choices = PersonalUiaAlertChoices.of(context, connection.state.value)?.list()
                        if (choices != null && choices.isEmpty()) return@collectLatest
                        AccessRequestCheckJob.schedule(context)
                        checkPersonalUiaAlerts(context, connection, manager, source)
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: Exception) {
                        // The next round tries again.
                    }
                    delay(AlertRoundMs)
                }
            } finally {
                // What is shown stays and opens through its saved link.
                connection.personalUiaAlerts.stop()
                keepLivePersonalUiaAlert(null)
            }
        }
}
