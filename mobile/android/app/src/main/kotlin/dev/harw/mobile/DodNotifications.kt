package dev.harw.mobile

import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.app.Service
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.core.app.NotificationCompat
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileDodFeedRequest
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodQuery

private const val AlertScheme = "harw-alert"
private const val DodTagPrefix = "dod-alert:"

private fun dodSourceScope(state: WorkspaceState): DodSourceScope? {
    if (state.local || state.setupPending || state.forgetRequired || state.forgetting) return null
    val profile = if (state.workerProfile) state.sessionSourceKey() else state.profile?.dodSourceKey()
    if (profile == null) return null
    val device = state.deviceNodeId ?: return null
    return DodSourceScope(profile, device)
}

internal fun dodAlertScope(state: WorkspaceState): DodAlertScope? {
    if (!state.online) return null
    val source = dodSourceScope(state) ?: return null
    val generation = state.generation ?: return null
    val link = state.dodLinkGeneration ?: return null
    return DodAlertScope(source, generation, link)
}

private fun dodCheckpointScope(state: WorkspaceState): DodCheckpointScope? {
    val profileId = state.profileCatalog.activeId ?: return null
    return DodCheckpointScope(profileId, dodSourceScope(state) ?: return null)
}

internal data class DodPendingQuestions(val scope: DodAlertScope, val count: UInt)

private val pendingQuestions = MutableStateFlow<DodPendingQuestions?>(null)
internal val dodPendingQuestions = pendingQuestions.asStateFlow()

private data class DodAlertSubscription(
    val live: DodAlertScope?, val checkpoint: DodCheckpointScope?, val revoked: Boolean,
)

/** Connected delivery with bounded replay from a previously verified local position. */
internal suspend fun observeDodAlerts(service: Service, connection: HarwConnection, manager: NotificationManager) {
    val notifications = DodNotificationRenderer(service, manager)
    val store = DeviceStore(service.applicationContext)
    notifications.install(dodAlertScope(connection.state.value))
    connection.state.map { state ->
        DodAlertSubscription(dodAlertScope(state), dodCheckpointScope(state), state.phase == ConnectionPhase.REVOKED)
    }.distinctUntilChanged().collectLatest { subscription ->
        val checkpoint = subscription.checkpoint
        if (subscription.revoked && checkpoint != null) {
            withContext(Dispatchers.IO) {
                runCatching {
                    store.writeDodCheckpoint(checkpoint, null) {
                        connection.state.value.let { it.phase == ConnectionPhase.REVOKED && dodCheckpointScope(it) == checkpoint }
                    }
                }
            }
        }
        val live = subscription.live ?: return@collectLatest
        val saved = checkpoint?.let {
            withContext(Dispatchers.IO) { runCatching { store.readDodCheckpoint(it) }.getOrNull() }
        }
        DodAlertObservation(connection, notifications, live, store, checkpoint, saved).run()
    }
}

private class DodAlertObservation(
    private val connection: HarwConnection,
    private val notifications: DodNotificationRenderer,
    private val scope: DodAlertScope,
    private val store: DeviceStore,
    private val checkpointScope: DodCheckpointScope?,
    private var saved: DodReconnectCheckpoint?,
) {
    private var findings = DodAlertTracker(saved?.finding)
    private val questions = DodQuestionTracker()
    private var journal = DodJournalTracker(saved?.journal)
    private var ownerCurrent: Boolean? = null

    suspend fun run() {
        try {
            var catchup = 0
            while (current()) {
                val more = poll()
                catchup = if (more && catchup < 3) catchup + 1 else 0
                delay(if (catchup > 0) 1_000 else 15_000)
            }
        } finally {
            notifications.cancelAll(scope)
            clearPendingQuestions()
        }
    }

    private fun current() = connection.state.value.let {
        dodAlertScope(it) == scope && dodCheckpointScope(it) == checkpointScope
    }

    private fun clearPendingQuestions() {
        val previous = pendingQuestions.value
        if (previous?.scope == scope) pendingQuestions.compareAndSet(previous, null)
    }

    private suspend fun persistCheckpoint(checkpoint: DodReconnectCheckpoint?) {
        val key = checkpointScope ?: return
        if (checkpoint == saved || !current()) return
        val written = withContext(Dispatchers.IO) {
            runCatching { store.writeDodCheckpoint(key, checkpoint, ::current) }.getOrDefault(false)
        }
        if (written) saved = checkpoint
    }

    private suspend fun poll(): Boolean {
        val replay = if (findings.established) MobileDodFeedRequest(findings.cursor) else null
        val journalAfter = journal.cursor?.let { MobileDodJournalCursor(it.epoch, it.sequence) }
        val query = MobileDodQuery(
            includeVerdicts = false,
            feed = replay,
            includeInbox = true,
            journalAfter = journalAfter,
            questionAfter = null,
            receiptRequestId = null,
        )
        val result = connection.readDod(scope, query)
        if (!current()) return false
        return when (result) {
            is DodReadResult.Ready -> {
                val update = if (result.value.feedSupported) findings.update(dodAlertFrame(result.value.snapshot))
                else {
                    findings = DodAlertTracker()
                    notifications.cancel(scope, DodNotificationKind.High)
                    notifications.cancel(scope, DodNotificationKind.Coverage)
                    DodAlertUpdate(emptySet())
                }
                postFindings(update)
                val hasMore = updateInbox(result.value.snapshot.inbox)
                // This checkpoint records an authenticated observation, not Android delivery.
                // A crash between posting and saving can re-observe the same page.
                val checkpoint = DodReconnectCheckpoint(findings.checkpoint, journal.cursor)
                    .takeIf { it.finding != null || it.journal != null }
                persistCheckpoint(checkpoint)
                hasMore || update.more
            }
            DodReadResult.Unsupported -> {
                notifications.cancelAll(scope)
                clearPendingQuestions()
                questions.invalidateDelivery()
                findings = DodAlertTracker()
                journal = DodJournalTracker()
                persistCheckpoint(null)
                false
            }
            DodReadResult.Busy -> false
            DodReadResult.Unavailable -> {
                notifications.cancel(scope, DodNotificationKind.High)
                notifications.cancel(scope, DodNotificationKind.Dispatch)
                updateInbox(null, authoritative = false)
                postFindings(findings.unavailable())
                false
            }
        }
    }

    private fun postFindings(update: DodAlertUpdate) {
        for (notice in update.notices) {
            if (!current()) break
            notifications.post(scope, when (notice) {
                DodNotice.High -> DodNotificationKind.High
                DodNotice.Coverage -> DodNotificationKind.Coverage
            })
        }
    }

    private fun updateInbox(inbox: MobileDodInbox?, authoritative: Boolean = true): Boolean {
        val update = journal.update(inbox?.journalFrame())
        if (inbox?.sourceCurrent == true && current()) {
            pendingQuestions.value = DodPendingQuestions(scope, inbox.pendingTotal)
        } else {
            clearPendingQuestions()
        }
        val sourceRecovered = ownerCurrent == false && inbox?.sourceCurrent == true
        val sourceLost = when (inbox?.sourceCurrent) {
            false -> ownerCurrent != false
            null -> authoritative && ownerCurrent == true
            true -> false
        }
        ownerCurrent = inbox?.sourceCurrent
        if (current() && (update.notices.isNotEmpty() || sourceLost)) {
            notifications.post(scope, DodNotificationKind.Dispatch, dispatchMessage(update.notices, sourceLost))
        } else if (sourceRecovered) {
            notifications.cancel(scope, DodNotificationKind.Dispatch)
        }

        val question = questions.update(inbox?.let {
            DodQuestionFrame(it.ownerEpoch, it.sourceCurrent, it.pendingTotal,
                it.questions.map { question -> question.ticket.revision }.toSet())
        })
        if (question.cancel) notifications.cancel(scope, DodNotificationKind.Question)
        val openedBeyondPage = update.questionOpened && inbox != null && inbox.sourceCurrent && inbox.pendingTotal > 0u
        if ((question.post || openedBeyondPage) && (!current() || !notifications.post(scope, DodNotificationKind.Question))) {
            notifications.cancel(scope, DodNotificationKind.Question)
            questions.invalidateDelivery()
        }
        return update.more
    }
}

private fun MobileDodInbox.journalFrame(): DodJournalFrame? = journal?.let { history ->
    DodJournalFrame(ownerEpoch, sourceCurrent, history.headSequence, history.nextSequence,
        history.gap, history.more, history.rows.map {
            DodJournalEvent(it.sequence, it.kind == "starved", it.kind == "source-gap", it.kind == "question-opened")
        })
}

private fun dispatchMessage(notices: Set<DodJournalNotice>, sourceLost: Boolean): String = when {
    sourceLost -> "Dispatcher source is unavailable. Check DoD coverage."
    notices.size > 1 -> "Dispatcher coverage or triage capacity changed. Check DoD."
    DodJournalNotice.SourceGap in notices -> "A security source lost history. Check DoD coverage."
    DodJournalNotice.Gap in notices -> "Dispatcher history has a gap. Check DoD coverage."
    else -> "Triage capacity is limited. Check DoD decisions."
}

private enum class DodNotificationKind(
    val id: Int,
    val channel: String,
    val channelName: String,
    val importance: Int,
    val title: String,
    val message: String,
) {
    High(1101, "dod_high", "DoD high priority", NotificationManager.IMPORTANCE_HIGH,
        "Harw security alert", "New high-priority security finding. Open DoD."),
    Coverage(1102, "dod_coverage", "DoD sensor and coverage health", NotificationManager.IMPORTANCE_DEFAULT,
        "Harw security coverage", "Security monitoring coverage changed. Check DoD."),
    Question(1103, "dod_questions", "DoD operator questions", NotificationManager.IMPORTANCE_HIGH,
        "Harw operator question", "A security question is waiting. Open the DoD inbox."),
    Dispatch(1104, "dod_dispatch", "DoD dispatcher coverage", NotificationManager.IMPORTANCE_HIGH,
        "Harw dispatcher coverage", "Dispatcher coverage changed. Check DoD."),
}

internal sealed interface DodNotificationMute {
    data object App : DodNotificationMute
    data class Channels(val count: Int) : DodNotificationMute
}

/** Reads Android's delivery settings without creating channels or requesting permission. */
internal fun readDodNotificationMute(context: Context): DodNotificationMute? {
    val manager = context.getSystemService(NotificationManager::class.java) ?: return null
    if (!manager.areNotificationsEnabled()) return DodNotificationMute.App
    val muted = DodNotificationKind.entries.count { manager.blocks(it) }
    return if (muted > 0) DodNotificationMute.Channels(muted) else null
}

private fun NotificationManager.blocks(kind: DodNotificationKind): Boolean {
    val channel = getNotificationChannel(kind.channel) ?: return false
    return channel.importance == NotificationManager.IMPORTANCE_NONE ||
        channel.group?.let { getNotificationChannelGroup(it)?.isBlocked } == true
}

private class DodNotificationRenderer(private val service: Service, private val manager: NotificationManager) {
    fun install(scope: DodAlertScope?) {
        for (kind in DodNotificationKind.entries) {
            manager.createNotificationChannel(NotificationChannel(kind.channel, kind.channelName, kind.importance))
        }
        for (notice in manager.activeNotifications) {
            val tag = notice.tag
            if (tag?.startsWith(DodTagPrefix) == true && tag != scope?.tag()) manager.cancel(tag, notice.id)
        }
    }

    fun cancel(scope: DodAlertScope, kind: DodNotificationKind) = manager.cancel(scope.tag(), kind.id)

    fun cancelAll(scope: DodAlertScope) {
        for (kind in DodNotificationKind.entries) cancel(scope, kind)
    }

    fun post(scope: DodAlertScope, kind: DodNotificationKind, message: String = kind.message): Boolean {
        if (!manager.areNotificationsEnabled() || manager.blocks(kind)) return false
        return runCatching {
            val notification = NotificationCompat.Builder(service, kind.channel)
                .setSmallIcon(R.drawable.ic_harw_notification)
                .setContentTitle(kind.title)
                .setContentText(message)
                .setContentIntent(openIntent(scope, kind))
                .setAutoCancel(true)
                .setOnlyAlertOnce(kind == DodNotificationKind.High || kind == DodNotificationKind.Coverage)
                .setCategory(NotificationCompat.CATEGORY_STATUS)
                .setVisibility(NotificationCompat.VISIBILITY_PRIVATE)
                .build()
            manager.notify(scope.tag(), kind.id, notification)
        }.isSuccess
    }

    private fun openIntent(scope: DodAlertScope, kind: DodNotificationKind): PendingIntent {
        val token = scope.token()
        val uri = Uri.Builder().scheme(AlertScheme).authority("dod")
            .appendPath(token).appendPath(kind.id.toString()).build()
        val intent = Intent(service, MainActivity::class.java)
            .setAction(OpenDodAction)
            .setData(uri)
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_REORDER_TO_FRONT)
            .putExtra(ExtraDodScope, token)
            .putExtra(ExtraDodInbox, kind == DodNotificationKind.Question)
        return PendingIntent.getActivity(service, kind.id, intent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_UPDATE_CURRENT)
    }
}
