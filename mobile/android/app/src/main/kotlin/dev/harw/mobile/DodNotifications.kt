package dev.harw.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Intent
import android.net.Uri
import androidx.core.app.NotificationCompat
import java.security.MessageDigest
import java.util.Base64
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import uniffi.harw_mobile_ffi.MobileDodFeedRequest
import uniffi.harw_mobile_ffi.MobileDodJournalCursor

internal const val ExtraDodScope = "dev.harw.mobile.DOD_SCOPE"
private const val HighChannel = "dod_high"
private const val CoverageChannel = "dod_coverage"
private const val HighId = 1101
private const val CoverageId = 1102
private const val QuestionChannel = "dod_questions"
private const val QuestionId = 1103
private const val DispatchChannel = "dod_dispatch"
private const val DispatchId = 1104

internal data class DodAlertScope(val profile: String, val device: String, val generation: Long) {
    fun token(): String {
        val digest = MessageDigest.getInstance("SHA-256")
            .digest("harw-dod-alert-v1\n$profile\n$device\n$generation".encodeToByteArray())
        return Base64.getUrlEncoder().withoutPadding().encodeToString(digest)
    }
    fun tag() = "dod-alert:${token()}"
}

internal fun dodAlertScope(state: WorkspaceState): DodAlertScope? {
    if (!state.online || state.local || state.setupPending || state.forgetRequired || state.forgetting) return null
    val profile = state.profile?.windowKey() ?: return null
    val device = state.deviceNodeId ?: return null
    val generation = state.generation ?: return null
    return DodAlertScope(profile, device, generation)
}

/** Live-only delivery over the already held connection. No new connection,
 * no Firebase registration, no raw security evidence in notification text.
 */
internal suspend fun observeDodAlerts(service: Service, connection: HarwConnection, manager: NotificationManager) {
    manager.createNotificationChannel(NotificationChannel(HighChannel, "DoD high priority", NotificationManager.IMPORTANCE_HIGH))
    manager.createNotificationChannel(NotificationChannel(CoverageChannel, "DoD sensor and coverage health", NotificationManager.IMPORTANCE_DEFAULT))
    manager.createNotificationChannel(NotificationChannel(QuestionChannel, "DoD operator questions", NotificationManager.IMPORTANCE_HIGH))
    manager.createNotificationChannel(NotificationChannel(DispatchChannel, "DoD dispatcher coverage", NotificationManager.IMPORTANCE_HIGH))
    connection.state.map(::dodAlertScope).distinctUntilChanged().collectLatest { scope ->
        if (scope == null) return@collectLatest
        val tracker = DodAlertTracker()
        val questions = DodQuestionTracker()
        val journal = DodJournalTracker()
        try {
            var catchup = 0
            while (dodAlertScope(connection.state.value) == scope) {
                val request = if (tracker.established) MobileDodFeedRequest(tracker.cursor) else null
                val journalAfter = journal.cursor?.let { MobileDodJournalCursor(it.epoch, it.sequence) }
                val result = connection.readDod(scope.generation, feed = request, includeInbox = true, journalAfter = journalAfter)
                if (dodAlertScope(connection.state.value) != scope) break
                val update = when (result) {
                    is DodReadResult.Ready -> if (result.feedSupported) {
                        tracker.update(dodAlertFrame(result.snapshot))
                    } else {
                        manager.cancel(scope.tag(), HighId)
                        manager.cancel(scope.tag(), CoverageId)
                        DodAlertUpdate(emptySet())
                    }
                    DodReadResult.Unsupported -> {
                        manager.cancel(scope.tag(), HighId)
                        manager.cancel(scope.tag(), CoverageId)
                        DodAlertUpdate(emptySet())
                    }
                    DodReadResult.Unavailable -> {
                        manager.cancel(scope.tag(), HighId)
                        tracker.unavailable()
                    }
                }
                val inbox = (result as? DodReadResult.Ready)?.snapshot?.inbox
                val journalUpdate = journal.update(inbox?.let { page ->
                    page.journal?.let { history ->
                        DodJournalFrame(page.ownerEpoch, page.sourceCurrent, history.headSequence,
                            history.nextSequence, history.gap, history.more,
                            history.rows.map { DodJournalEvent(it.sequence, it.kind == "starved") })
                    }
                })
                if (journalUpdate.notice != null && manager.areNotificationsEnabled() &&
                    dodAlertScope(connection.state.value) == scope) {
                    runCatching { postDodDispatchNotice(service, manager, scope, journalUpdate.notice) }
                }
                val questionUpdate = questions.update(inbox?.let {
                    DodQuestionFrame(it.ownerEpoch, it.sourceCurrent, it.pendingTotal,
                        it.questions.map { question -> question.ticket.revision }.toSet())
                })
                if (questionUpdate.cancel) manager.cancel(scope.tag(), QuestionId)
                if (manager.areNotificationsEnabled() && questionUpdate.post &&
                    dodAlertScope(connection.state.value) == scope) {
                    runCatching { postDodQuestion(service, manager, scope) }
                        .onFailure { manager.cancel(scope.tag(), QuestionId); questions.invalidateDelivery() }
                } else if (questionUpdate.post) {
                    // Permission may be granted while the same question remains open.
                    manager.cancel(scope.tag(), QuestionId)
                    questions.invalidateDelivery()
                }
                if (manager.areNotificationsEnabled()) {
                    for (notice in update.notices) {
                        if (dodAlertScope(connection.state.value) != scope) break
                        runCatching { postDodNotice(service, manager, scope, notice) }
                    }
                }
                // Do not monopolize the server when catching up; leave time
                // for normal session, files and foreground DoD requests.
                if ((update.more || journalUpdate.more) && catchup < 3) {
                    catchup++
                    delay(1_000)
                } else {
                    catchup = 0
                    delay(15_000)
                }
            }
        } finally {
            manager.cancel(scope.tag(), HighId)
            manager.cancel(scope.tag(), CoverageId)
            manager.cancel(scope.tag(), QuestionId)
            manager.cancel(scope.tag(), DispatchId)
        }
    }
}

private fun postDodNotice(service: Service, manager: NotificationManager, scope: DodAlertScope, notice: DodNotice) {
    val high = notice == DodNotice.High
    val id = if (high) HighId else CoverageId
    val open = PendingIntent.getActivity(
        service, id,
        Intent(service, MainActivity::class.java)
            .setAction(OpenDodAction)
            .setData(Uri.Builder().scheme("harw-alert").authority("dod").appendPath(scope.token()).appendPath(id.toString()).build())
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            .putExtra(ExtraDodScope, scope.token()),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
    val notification = NotificationCompat.Builder(service, if (high) HighChannel else CoverageChannel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle(if (high) "Harw security alert" else "Harw security coverage")
        .setContentText(if (high) "New high-priority security finding. Open DoD." else "Security monitoring coverage changed. Check DoD.")
        .setContentIntent(open)
        .setAutoCancel(true)
        .setOnlyAlertOnce(true)
        .setCategory(NotificationCompat.CATEGORY_STATUS)
        .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
        .build()
    manager.notify(scope.tag(), id, notification)
}

private fun postDodQuestion(service: Service, manager: NotificationManager, scope: DodAlertScope) {
    val open = PendingIntent.getActivity(
        service, QuestionId,
        Intent(service, MainActivity::class.java)
            .setAction(OpenDodAction)
            .setData(Uri.Builder().scheme("harw-alert").authority("dod").appendPath(scope.token()).appendPath(QuestionId.toString()).build())
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            .putExtra(ExtraDodScope, scope.token())
            .putExtra(ExtraDodInbox, true),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
    val notification = NotificationCompat.Builder(service, QuestionChannel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle("Harw operator question")
        .setContentText("A security question is waiting. Open the DoD inbox.")
        .setContentIntent(open)
        .setAutoCancel(true)
        .setCategory(NotificationCompat.CATEGORY_STATUS)
        .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
        .build()
    manager.notify(scope.tag(), QuestionId, notification)
}

private fun postDodDispatchNotice(service: Service, manager: NotificationManager, scope: DodAlertScope, notice: DodJournalNotice) {
    val open = PendingIntent.getActivity(
        service, DispatchId,
        Intent(service, MainActivity::class.java)
            .setAction(OpenDodAction)
            .setData(Uri.Builder().scheme("harw-alert").authority("dod").appendPath(scope.token()).appendPath(DispatchId.toString()).build())
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_CLEAR_TOP)
            .putExtra(ExtraDodScope, scope.token()),
        PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT,
    )
    val notification = NotificationCompat.Builder(service, DispatchChannel)
        .setSmallIcon(R.drawable.ic_harw_notification)
        .setContentTitle("Harw dispatcher coverage")
        .setContentText(if (notice == DodJournalNotice.Starved)
            "Triage capacity is limited. Check DoD decisions."
            else "Dispatcher history has a gap. Check DoD coverage.")
        .setContentIntent(open)
        .setAutoCancel(true)
        .setCategory(NotificationCompat.CATEGORY_STATUS)
        .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
        .build()
    manager.notify(scope.tag(), DispatchId, notification)
}
