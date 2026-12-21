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
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal const val OpenPersonalUiaAction = "dev.harw.mobile.OPEN_PERSONAL_UIA_ALERT"
private const val Channel = "personal-uia-alerts-v1"
private const val Tag = "personal-uia-alert"
private const val NotificationId = 1041

internal val personalUiaAlertLinks = AlertNavigation<Unit, PersonalUiaAlertVisit>("personal", 1)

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

internal data class PersonalUiaAlertVisit(val watch: PersonalUiaAlertWatch, val event: String) {
    fun current(connection: HarwConnection) = watch.current(connection) &&
        connection.personalUiaAlerts.latest === this
}

/** Explicit consent lasts at most one authenticated selection and connection.
 * Even returning to the same selection later must not revive an old link. */
internal class PersonalUiaAlertConsent {
    private val mutable = MutableStateFlow<PersonalUiaAlertWatch?>(null)
    val enabled = mutable.asStateFlow()
    @Volatile
    var latest: PersonalUiaAlertVisit? = null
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
        if (watch != null && mutable.compareAndSet(watch, null)) clear(watch)
    }

    fun clear(watch: PersonalUiaAlertWatch) {
        if (latest?.watch === watch) {
            latest = null
            personalUiaAlertLinks.withdraw(Unit)
        }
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

private fun postPersonalUiaAlert(context: Context, manager: NotificationManager, visit: PersonalUiaAlertVisit) {
    val tap = PendingIntent.getActivity(
        context, NotificationId,
        Intent(context, MainActivity::class.java)
            .setAction(OpenPersonalUiaAction)
            .setData(Uri.parse(personalUiaAlertLinks.issue(Unit, visit)))
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT,
    )
    val notice = NotificationCompat.Builder(context, Channel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(context.getString(R.string.uia_alert_title))
        .setContentText(context.getString(R.string.uia_alert_text))
        .setContentIntent(tap)
        .setAutoCancel(true)
        .setCategory(NotificationCompat.CATEGORY_MESSAGE)
        .setVisibility(NotificationCompat.VISIBILITY_SECRET)
        .setTimeoutAfter(visit.watch.remaining().coerceIn(1L, 120_000L))
        .build()
    manager.notify(Tag, NotificationId, notice)
}

/** The existing connection service owns a single low-rate observer. A poll
 * never restores an enrollment, selects an assistant or advances read state. */
internal suspend fun observePersonalUiaAlerts(
    context: Context, connection: HarwConnection, manager: NotificationManager,
) {
    val consent = connection.personalUiaAlerts
    consent.enabled.collectLatest { watch ->
        if (watch == null) return@collectLatest
        var attempted: String? = null
        try {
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
                if (visit == null || attempted == visit.event) continue
                if (connection.personalUiaAlertSubmitted(visit, record = false) != false ||
                    !visit.current(connection) || !personalUiaNotificationsAvailable(manager)
                ) continue
                try {
                    postPersonalUiaAlert(context.harwDisplayContext(), manager, visit)
                    attempted = visit.event
                    // A submission receipt is distinct from display, opening and reading.
                    connection.personalUiaAlertSubmitted(visit, record = true)
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    cancelPersonalUiaAlert(manager)
                    break
                }
            }
        } finally {
            consent.stop(watch)
            cancelPersonalUiaAlert(manager)
        }
    }
}
