package dev.harw.mobile

import android.app.NotificationManager
import android.graphics.BitmapFactory
import android.os.SystemClock
import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import uniffi.harw_mobile_ffi.MobilePersonalUiaInboxReview
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

/** Foreground projection kept only on its verified entry. Expiry never
 * causes a new read, and a missing count is never displayed as zero. */
internal class PersonalUiaBadge(
    val unread: UInt,
    val initials: String,
    val avatarPng: ByteArray?,
    val checked: Long,
    private val validForMillis: ULong = 60_000uL,
) {
    fun remaining(now: Long): Long {
        return remainingPersonalUiaGrant(checked, validForMillis.coerceAtMost(60_000uL), now)
    }
}

@Composable
internal fun visiblePersonalUiaBadge(value: PersonalUiaBadge?): PersonalUiaBadge? {
    if (value == null) return null
    var fresh by remember(value) { mutableStateOf(value.remaining(SystemClock.elapsedRealtime()) > 0) }
    LaunchedEffect(value) {
        delay(value.remaining(SystemClock.elapsedRealtime()))
        fresh = false
    }
    return value.takeIf { fresh && it.remaining(SystemClock.elapsedRealtime()) > 0 }
}

@Composable
internal fun PersonalUiaAvatar(badge: PersonalUiaBadge, modifier: Modifier) {
    val bitmap = remember(badge) {
        val png = badge.avatarPng
        if (png == null || png.size !in 58..65536) null
        else runCatching {
            val size = BitmapFactory.Options().apply { inJustDecodeBounds = true }
            BitmapFactory.decodeByteArray(png, 0, png.size, size)
            if (size.outWidth !in 1..128 || size.outHeight !in 1..128 || size.outMimeType != "image/png") null
            else BitmapFactory.decodeByteArray(png, 0, png.size)?.asImageBitmap()
        }.getOrNull()
    }
    if (bitmap != null) Image(bitmap, contentDescription = null, modifier = modifier.clip(CircleShape))
    else Box(
        modifier.clip(CircleShape).background(MaterialTheme.colorScheme.secondaryContainer),
        contentAlignment = Alignment.Center,
    ) {
        Text(badge.initials, style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSecondaryContainer, maxLines = 1)
    }
}

/** DENIED covers the inbox only. Without the conversation right its own reads close the visit. */
internal fun personalUiaInboxCloses(status: Status): Boolean =
    status == Status.REVOKED || status == Status.REFRESH_REQUIRED

private class InboxRequest(val mark: MobilePersonalUiaInboxReview? = null)

@Composable
internal fun PersonalUiaInbox(
    connection: HarwConnection,
    source: PersonalUiaSource,
    entry: PersonalUiaEntry,
    access: PersonalUiaAccess,
    name: String,
    page: PersonalUiaHistoryView?,
    loadingPage: Boolean,
    idle: () -> Boolean,
    currentVisit: () -> Boolean,
    onRetire: (Int) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val context = LocalContext.current
    val alerts = connection.personalUiaAlerts
    var alert by remember(access, entry, page) { mutableStateOf<uniffi.harw_mobile_ffi.MobilePersonalUiaAlert?>(null) }
    fun current() = lifecycle.currentState == Lifecycle.State.RESUMED && currentVisit() &&
        connection.personalUiaActivityCurrent(source, entry) &&
        connection.personalUiaSelections.value.selected === entry && access.presentation()?.displayName == name
    var request by remember(access, entry, page, loadingPage) {
        mutableStateOf<InboxRequest?>(if (!loadingPage) InboxRequest() else null)
    }
    var review by remember(access, entry, page) { mutableStateOf<MobilePersonalUiaInboxReview?>(null) }
    var status by remember(access, entry, page) { mutableStateOf<Status?>(null) }
    var confirming by remember(access, entry, page) { mutableStateOf(false) }
    DisposableEffect(access, entry, page) {
        onDispose {
            review?.close()
            review = null
        }
    }

    LaunchedEffect(request, entry, access, page, loadingPage) {
        val action = request ?: return@LaunchedEffect
        val started = SystemClock.elapsedRealtime()
        try {
            if (!current() || loadingPage) return@LaunchedEffect
            entry.inbox = null
            alert = null
            status = null
            val reply = access.inbox(entry, action.mark)
            var retained = false
            try {
                ensureActive()
                if (!current() || action !== request) return@LaunchedEffect
                review?.close()
                review = null
                val result = reply?.status ?: if (action.mark != null) Status.UNCONFIRMED else Status.UNAVAILABLE
                status = result
                alert = reply?.alert
                alerts.enabled.value?.takeIf { it.current(connection) }?.let { watch ->
                    val before = alerts.latest
                    if (reply != null) alerts.reconcile(watch, reply.alert)
                    if (before != null && before !== alerts.latest) {
                        context.getSystemService(NotificationManager::class.java)?.let(::cancelPersonalUiaAlert)
                    }
                }
                val unread = reply?.unreadCount
                val initials = reply?.initials
                if (reply != null && unread != null && initials != null && result in setOf(Status.READY, Status.APPLIED)) {
                    if (remainingPersonalUiaGrant(started, reply.alert.validForMillis, SystemClock.elapsedRealtime()) == 0L) {
                        onRetire(R.string.uia_grant_expired)
                        return@LaunchedEffect
                    }
                    connection.observePersonalUiaGrant(entry.slot, started, reply.alert.validForMillis)
                    entry.inbox = PersonalUiaBadge(unread, initials, reply.avatarPng, started, reply.alert.validForMillis)
                    if (page != null && page.selected(entry.slot)) {
                        review = reply.review
                        retained = true
                    }
                } else if (personalUiaInboxCloses(result)) {
                    onRetire(personalSettingsNotice(result))
                }
            } finally {
                if (!retained) reply?.review?.close()
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            if (current()) status = if (action.mark != null) Status.UNCONFIRMED else Status.UNAVAILABLE
        } finally {
            if (request === action) request = null
        }
    }

    if (!current() || loadingPage) return
    val badge = visiblePersonalUiaBadge(entry.inbox)
    val mark = review
    when {
        badge != null -> Text(stringResource(R.string.uia_inbox_unread, badge.unread.toString()))
        status == Status.UNCONFIRMED -> Text(stringResource(R.string.uia_inbox_unconfirmed))
        status == Status.DENIED -> Text(stringResource(R.string.uia_inbox_denied))
        status == Status.UNSUPPORTED -> Text(stringResource(R.string.uia_inbox_unsupported))
        status != null -> Text(stringResource(R.string.uia_inbox_unknown))
    }
    TextButton(enabled = request == null && idle(), onClick = {
        if (current() && request == null && idle()) request = InboxRequest()
    }) { Text(stringResource(if (request == null) R.string.uia_inbox_refresh else R.string.uia_inbox_loading)) }
    PersonalUiaAlertControls(connection, source, entry, name, alert, badge?.checked) {
        current() && request == null && idle() && badge != null && badge.remaining(SystemClock.elapsedRealtime()) > 0
    }
    if (badge == null || badge.unread == 0u || mark == null || page == null || !page.selected(entry.slot)) return
    TextButton(enabled = request == null && idle(), onClick = {
        if (current() && idle() && request == null) confirming = true
    }) { Text(stringResource(R.string.uia_inbox_mark)) }
    if (confirming) AlertDialog(
        onDismissRequest = { confirming = false },
        title = { Text(stringResource(R.string.uia_inbox_mark)) },
        text = { Text(stringResource(R.string.uia_inbox_confirm, name, source.profile.serverNodeId)) },
        confirmButton = {
            TextButton(onClick = {
                confirming = false
                if (current() && request == null && review === mark && idle() &&
                    badge.remaining(SystemClock.elapsedRealtime()) > 0 && page.selected(entry.slot)
                ) request = InboxRequest(mark)
            }) { Text(stringResource(R.string.uia_inbox_mark)) }
        },
        dismissButton = {
            TextButton(onClick = { confirming = false }) { Text(stringResource(R.string.common_cancel)) }
        },
    )
}
