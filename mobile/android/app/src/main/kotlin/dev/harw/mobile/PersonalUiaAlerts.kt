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
import kotlinx.coroutines.withTimeoutOrNull
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import uniffi.harw_mobile_ffi.MobilePersonalUiaAlert
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeAlert
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal const val OpenPersonalUiaAction = "dev.harw.mobile.OPEN_PERSONAL_UIA_ALERT"
private const val Channel = "personal-uia-alerts-v1"
private const val Tag = "personal-uia-alert"
private const val NotificationId = 1041
private const val NoticeTag = "personal-uia-notice-alert"
private const val NoticeNotificationId = 1045

/** The link of a notice. A chat link has the key Unit, so neither replaces the other. */
private object NoticeAlert

internal val personalUiaAlertLinks = AlertNavigation<Any, PersonalUiaAlertVisit>("personal", 2)

private fun String.isAlertDigest() = length == 64 && all { it in '0'..'9' || it in 'a'..'f' }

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

/** What one watch has seen of the notices. Opening the app or marking a notice
 * as read must not alert for one that was already there. */
internal class PersonalUiaNoticeBaseline {
    private var scope: String? = null
    private var newest = Long.MIN_VALUE
    private var event: String? = null

    /** The event to show. The first answer of a scope only sets the baseline.
     * Later only a newer notice counts: once the newest one is read, the
     * answer names an older unread notice. */
    fun observe(reply: MobilePersonalUiaNoticeAlert): String? {
        val current = reply.scopeDigest?.takeIf { it.isAlertDigest() } ?: return null
        val found = reply.eventDigest?.takeIf { it.isAlertDigest() }
        val millis = reply.eventMillis
        if (current != scope) {
            scope = current
            newest = millis ?: Long.MIN_VALUE
            event = null
        } else if (found == null || millis == null) {
            event = null
        } else if (found != event) {
            event = found.takeIf { millis > newest }
            newest = maxOf(newest, millis)
        }
        return event
    }
}

/** Explicit consent lasts at most one authenticated selection and connection.
 * Even returning to the same selection later must not revive an old link. */
internal class PersonalUiaAlertConsent {
    private val mutable = MutableStateFlow<PersonalUiaAlertWatch?>(null)
    val enabled = mutable.asStateFlow()
    @Volatile
    var latest: PersonalUiaAlertVisit? = null
        private set
    @Volatile
    var latestNotice: PersonalUiaAlertVisit? = null
        private set

    fun start(
        source: PersonalUiaSource, slot: Any, reply: MobilePersonalUiaAlert, started: Long, now: Long,
    ): Boolean {
        val scope = reply.scopeDigest ?: return false
        if (reply.status != Status.READY || !scope.isAlertDigest() || reply.eventDigest?.isAlertDigest() == false) return false
        if (remainingPersonalUiaGrant(started, reply.validForMillis, now) <= 0L) return false
        return mutable.compareAndSet(
            null, PersonalUiaAlertWatch(source, slot, scope, reply.eventDigest, started, reply.validForMillis),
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

    /** `event` comes from the baseline of this watch. None withdraws the shown one. */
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

internal fun cancelPersonalUiaAlert(manager: NotificationManager) {
    personalUiaAlertLinks.withdraw(Unit)
    manager.cancel(Tag, NotificationId)
}

private fun cancelPersonalUiaNoticeAlert(manager: NotificationManager) {
    personalUiaAlertLinks.withdraw(NoticeAlert)
    manager.cancel(NoticeTag, NoticeNotificationId)
}

private fun postPersonalUiaAlert(context: Context, manager: NotificationManager, visit: PersonalUiaAlertVisit) {
    val notices = visit.notices
    val id = if (notices) NoticeNotificationId else NotificationId
    val tap = PendingIntent.getActivity(
        context, id,
        Intent(context, MainActivity::class.java)
            .setAction(OpenPersonalUiaAction)
            .setData(Uri.parse(personalUiaAlertLinks.issue(if (notices) NoticeAlert else Unit, visit)))
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT,
    )
    val notice = NotificationCompat.Builder(context, Channel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(context.getString(if (notices) R.string.uia_notices_alert_title else R.string.uia_alert_title))
        .setContentText(context.getString(if (notices) R.string.uia_notices_alert_text else R.string.uia_alert_text))
        .setContentIntent(tap)
        .setAutoCancel(true)
        .setCategory(NotificationCompat.CATEGORY_MESSAGE)
        .setVisibility(NotificationCompat.VISIBILITY_SECRET)
        .setTimeoutAfter(visit.watch.remaining().coerceIn(1L, 120_000L))
        .build()
    manager.notify(if (notices) NoticeTag else Tag, id, notice)
}

/** Submits each event of one kind at most once per watch. */
private class PersonalUiaAlertSubmission(
    private val context: Context, private val connection: HarwConnection, private val manager: NotificationManager,
) {
    private var attempted: String? = null

    /** False means that posting failed. The caller withdraws the alert. */
    suspend fun submit(visit: PersonalUiaAlertVisit): Boolean {
        if (attempted == visit.event) return true
        if (connection.personalUiaAlertSubmitted(visit, record = false) != false ||
            !visit.current(connection) || !personalUiaNotificationsAvailable(manager)
        ) return true
        try {
            postPersonalUiaAlert(context.harwDisplayContext(), manager, visit)
            attempted = visit.event
            // A submission receipt is distinct from display, opening and reading.
            connection.personalUiaAlertSubmitted(visit, record = true)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            return false
        }
        return true
    }
}

/** The notices of one watch. A refusal ends only these checks: the chat read
 * alone decides about the selection. */
private class PersonalUiaNoticeWatch(
    context: Context, private val connection: HarwConnection, private val manager: NotificationManager,
    private val watch: PersonalUiaAlertWatch,
) {
    private val baseline = PersonalUiaNoticeBaseline()
    private val submission = PersonalUiaAlertSubmission(context, connection, manager)
    private var stopped = false

    suspend fun check() {
        if (stopped || !watch.current(connection) || !personalUiaNotificationsAvailable(manager)) return
        val observation = try {
            withTimeoutOrNull(watch.remaining()) { connection.readPersonalUiaNoticeAlert(watch) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        if (!watch.current(connection)) return
        stopped = observation != null && observation.status !in setOf(Status.READY, Status.BUSY, Status.UNAVAILABLE)
        val event = observation?.takeIf { it.status == Status.READY && it.validForMillis > 0uL }
            ?.let(baseline::observe)
        val consent = connection.personalUiaAlerts
        val previous = consent.latestNotice
        val visit = consent.reconcileNotice(watch, event)
        if (previous !== visit) cancelPersonalUiaNoticeAlert(manager)
        if (visit != null && !submission.submit(visit)) {
            stopped = true
            consent.clearNotice(watch)
            cancelPersonalUiaNoticeAlert(manager)
        }
    }
}

/** The existing connection service owns a single low-rate observer. A poll
 * never restores an enrollment, selects an assistant or advances read state. */
internal suspend fun observePersonalUiaAlerts(
    context: Context, connection: HarwConnection, manager: NotificationManager,
) {
    val consent = connection.personalUiaAlerts
    // A killed process leaves its notification behind, but never its link.
    cancelPersonalUiaNoticeAlert(manager)
    consent.enabled.collectLatest { watch ->
        if (watch == null) return@collectLatest
        val submission = PersonalUiaAlertSubmission(context, connection, manager)
        val notices = PersonalUiaNoticeWatch(context, connection, manager, watch)
        try {
            notices.check()
            while (watch.current(connection) && personalUiaNotificationsAvailable(manager)) {
                delay(watch.remaining().coerceAtMost(60_000L))
                if (!watch.current(connection) || !personalUiaNotificationsAvailable(manager)) break
                val observation = try {
                    withTimeoutOrNull(watch.remaining()) { connection.readPersonalUiaAlert(watch) }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    null
                }
                if (!watch.current(connection)) break
                val previous = consent.latest
                if (observation?.status in setOf(Status.DENIED, Status.REVOKED, Status.REFRESH_REQUIRED) ||
                    observation?.status == Status.READY && observation.scopeDigest != watch.scope
                ) {
                    connection.retirePersonalUiaProjection(watch.slot)
                    break
                }
                val visit = consent.reconcile(watch, observation)
                if (previous !== visit) cancelPersonalUiaAlert(manager)
                if (visit != null && !submission.submit(visit)) break
                notices.check()
            }
        } finally {
            consent.stop(watch)
            cancelPersonalUiaAlert(manager)
            cancelPersonalUiaNoticeAlert(manager)
        }
    }
}
