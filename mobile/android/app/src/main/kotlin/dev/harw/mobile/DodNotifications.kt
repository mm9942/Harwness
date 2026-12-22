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
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileDodFeedRequest
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodQuery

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

internal fun dodCheckpointScope(state: WorkspaceState): DodCheckpointScope? {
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
    private var previousDrops: ULong? = null
    private var defense = DodDefenseTracker(saved?.defense)
    private var activeQuestion: DodAlertDestination? = null
    private var questionDeadline = 0L
    private var lastPolicy = -1L
    private var seen = DodDismissals()
    private var lastSeen = -1L
    // Source alerts already handed over, so a refused post or a failing store cannot repeat them on every poll.
    private val offeredSource = mutableSetOf<String>()
    // Categories whose slot shows a source alert. Any other alert there is never cancelled for it.
    private val shownSource = mutableSetOf<DodNotificationKind>()

    private suspend fun refreshPolicy() {
        val revision = dodAlertPolicyRevision.value
        if (revision == lastPolicy) return
        val policy = checkpointScope?.let { key ->
            withContext(Dispatchers.IO) { runCatching { store.readDodPolicy(key) }.getOrNull() }
        }
        if (!current() || revision != dodAlertPolicyRevision.value) return
        notifications.bind(scope, checkpointScope, policy, revision)
        if (policy?.allows(DodNotificationKind.Question) != true) {
            questions.invalidateDelivery()
            activeQuestion = null
        }
        if (policy != null) {
            lastPolicy = revision
            offeredSource.clear()
        }
    }

    /** What the user dismissed on this phone. It only quiets alerts about the source. */
    private suspend fun refreshSeen() {
        val key = checkpointScope ?: return
        val revision = dodDismissalRevision.value
        if (revision == lastSeen) return
        val loaded = withContext(Dispatchers.IO) { store.readDodDismissals(key) }
        if (!current()) return
        seen = loaded
        lastSeen = revision
    }

    suspend fun run() {
        try {
            var catchup = 0
            while (current()) {
                refreshPolicy()
                if (!current()) break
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
            includeAssignedDetails = false,
        )
        val requestedAt = android.os.SystemClock.elapsedRealtime()
        val result = connection.readDod(scope, query)
        if (!current()) return false
        return when (result) {
            is DodReadResult.Ready -> {
                refreshSeen()
                if (!current()) return false
                val transit = android.os.SystemClock.elapsedRealtime() - requestedAt
                val update = if (result.value.feedSupported) findings.update(dodAlertFrame(result.value.snapshot, transit))
                else {
                    findings = DodAlertTracker()
                    previousDrops = null
                    notifications.cancel(scope, DodNotificationKind.High)
                    notifications.cancel(scope, DodNotificationKind.Medium)
                    if (DodNotificationKind.Coverage !in shownSource) notifications.cancel(scope, DodNotificationKind.Coverage)
                    DodAlertUpdate(emptySet())
                }
                val snapshot = result.value.snapshot
                if (result.value.feedSupported) {
                    postFindings(update, snapshot, replay?.after)
                    postMedium(dodMediumFindings(snapshot.feed, replay, findings.cursor), replay?.after)
                }
                val audit = dodDefenseAuditView(
                    snapshot.defenseAuditState, snapshot.defenseAudit, snapshot.asOfUnix,
                    android.os.SystemClock.elapsedRealtime() - requestedAt,
                )
                val changed = defense.update(audit.history.takeIf { snapshot.source == "system" })
                if (changed != null) {
                    notifications.post(scope, DodNotificationKind.Enforcement, DodAlertDestination.Enforcement(changed),
                        key = dodDeliveryKey("enforcement", changed.recordDigest, changed.action.name))
                } else if (defense.active == null) notifications.cancel(scope, DodNotificationKind.Enforcement)
                val inbox = snapshot.inbox
                val remaining = if (inbox != null && snapshot.currentHealth(transit)) {
                    minOf(dodSampleRemaining(maxOf(snapshot.asOfUnix, inbox.asOfUnix),
                        minOf(snapshot.asOfUnix, inbox.asOfUnix), transit),
                        dodHealthRemaining(snapshot.asOfUnix, snapshot.healthWrittenUnix, transit))
                } else 0L
                val now = snapshot.asOfUnix + transit / 1_000L
                val states = dodSourceStates(snapshot, now)
                val hasMore = updateInbox(inbox, remaining = remaining,
                    observed = snapshot.asOfUnix, transit = transit,
                    explained = states.any { it.rank == DodRankAction } || seen.hidesAll(states, now))
                postSource(states, now)
                // This checkpoint records an authenticated observation, not Android delivery.
                // A crash between posting and saving can re-observe the same page.
                val checkpoint = DodReconnectCheckpoint(findings.checkpoint, journal.cursor, defense.checkpoint)
                    .takeIf { it.finding != null || it.journal != null || it.defense != null }
                persistCheckpoint(checkpoint)
                hasMore || update.more
            }
            DodReadResult.Unsupported -> {
                notifications.cancelAll(scope)
                shownSource.clear()
                lastPolicy = -1L
                clearPendingQuestions()
                questions.invalidateDelivery()
                findings = DodAlertTracker()
                previousDrops = null
                journal = DodJournalTracker()
                defense = DodDefenseTracker()
                activeQuestion = null
                persistCheckpoint(null)
                false
            }
            DodReadResult.Busy -> {
                if (android.os.SystemClock.elapsedRealtime() >= questionDeadline) {
                    clearPendingQuestions()
                    notifications.cancel(scope, DodNotificationKind.Question)
                    questions.invalidateDelivery()
                    activeQuestion = null
                }
                false
            }
            DodReadResult.Unavailable -> {
                notifications.cancel(scope, DodNotificationKind.High)
                notifications.cancel(scope, DodNotificationKind.Medium)
                notifications.cancel(scope, DodNotificationKind.Dispatch)
                shownSource -= DodNotificationKind.Dispatch
                notifications.cancel(scope, DodNotificationKind.Enforcement)
                updateInbox(null, authoritative = false)
                postFindings(findings.unavailable())
                false
            }
        }
    }

    /** Independent of the inbox: a stopped check sends none. */
    private suspend fun postSource(states: List<DodSourceState>, now: Long) {
        val posted = seen.unannounced(states, now).filter { state ->
            current() && offeredSource.add(state.key) && notifications.post(scope, state.notification, DodSourceAlert,
                key = dodDeliveryKey("source", state.key), message = R.string.dod_notice_alert_message,
                title = state.title)
        }
        shownSource += posted.map { it.notification }
        for (kind in shownSource.toList()) {
            if (states.any { it.rank == DodRankAction && it.notification == kind && !seen.hides(it, now) }) continue
            notifications.cancel(scope, kind)
            shownSource -= kind
        }
        val key = checkpointScope ?: return
        if (seen.announce(posted, now).prune(states, now) == seen) return
        withContext(Dispatchers.IO) {
            store.saveDodDismissals(key, ::current) { it.announce(posted, now).prune(states, now) }
        }?.let { seen = it }
    }

    private fun postFindings(
        update: DodAlertUpdate,
        snapshot: MobileDodSnapshot? = null,
        after: MobileDodCursor? = null,
    ) {
        val oldDrops = previousDrops
        if (snapshot != null) previousDrops = snapshot.probes?.dropped
        for (notice in update.notices) {
            if (!current()) break
            when (notice) {
                DodNotice.High -> {
                    val page = snapshot?.feed ?: continue
                    for (batch in dodPriorityBatches(page.rows, snapshot.inbox)) {
                        if (!current()) break
                        val finding = batch.finding
                        val cursor = MobileDodCursor(finding.instance ?: continue, finding.sequence ?: continue)
                        notifications.post(scope, DodNotificationKind.High,
                            DodAlertDestination.Finding(cursor, finding.recordDigest, after),
                            key = batch.key, additional = batch.additional)
                    }
                }
                DodNotice.Coverage -> {
                    val target = dodCoverageDestination(snapshot, after, oldDrops)
                    if (notifications.post(scope, DodNotificationKind.Coverage, target,
                            key = dodDeliveryKey("coverage", target.sensorId))) {
                        shownSource -= DodNotificationKind.Coverage
                    }
                }
            }
        }
    }

    /** Runs after the priority alerts of the same page. The policy check in post
     * keeps it off until the user turns it on for this node. */
    private fun postMedium(rows: List<MobileDodFinding>, after: MobileDodCursor?) {
        val newest = rows.lastOrNull() ?: return
        val cursor = MobileDodCursor(newest.instance ?: return, newest.sequence ?: return)
        if (!current()) return
        notifications.post(scope, DodNotificationKind.Medium,
            DodAlertDestination.Finding(cursor, newest.recordDigest, after),
            key = dodDeliveryKey("medium"), additional = rows.size - 1, grouped = rows.size)
    }

    private fun updateInbox(
        inbox: MobileDodInbox?,
        authoritative: Boolean = true,
        remaining: Long = 0L,
        observed: Long = 0L,
        transit: Long = 0L,
        explained: Boolean = false,
    ): Boolean {
        val update = journal.update(inbox?.journalFrame())
        questionDeadline = android.os.SystemClock.elapsedRealtime() + remaining
        if (inbox?.sourceCurrent == true && !inbox.questionGap && remaining > 0L && current()) {
            pendingQuestions.value = DodPendingQuestions(scope, inbox.pendingTotal)
        } else {
            clearPendingQuestions()
        }
        val sourceRecovered = ownerCurrent == false && inbox?.sourceCurrent == true
        // A red source alert says the same with a reason, and a dismissed cause stays quiet.
        val sourceLost = !explained && when (inbox?.sourceCurrent) {
            false -> ownerCurrent != false
            null -> authoritative && ownerCurrent == true
            true -> false
        }
        ownerCurrent = inbox?.sourceCurrent
        if (current() && (update.notices.isNotEmpty() || sourceLost)) {
            val target = dodDispatchDestination(inbox, update.notices, sourceLost)
            val incident = target.row?.incidentId
            val key = if (incident != null) dodDeliveryKey("incident", target.epoch, incident.toString())
                else dodDeliveryKey("dispatch", target.epoch, target.row?.findingId, sourceLost.toString())
            if (notifications.post(scope, DodNotificationKind.Dispatch, target, key,
                    message = dispatchMessage(update.notices, sourceLost))) {
                shownSource -= DodNotificationKind.Dispatch
            }
        } else if (sourceRecovered) {
            notifications.cancel(scope, DodNotificationKind.Dispatch)
        }

        val live = inbox?.takeIf { it.sourceCurrent && !it.questionGap && remaining > 0L && it.pendingTotal > 0u }
        val candidates = live?.questions?.filter {
            dodSampleRemaining(maxOf(observed, live.asOfUnix), minOf(observed, live.asOfUnix),
                transit, plannedEnd = it.expiresUnix) > 0L
        }.orEmpty()
        val page = live?.let {
            DodQuestionFrame(it.ownerEpoch, true, it.pendingTotal, candidates.map { row -> row.ticket.revision }.toSet())
        }
        val active = activeQuestion
        if (active is DodAlertDestination.Question && candidates.none { it.ticket == active.ticket }) {
            notifications.cancel(scope, DodNotificationKind.Question)
            questions.invalidateDelivery()
            activeQuestion = null
        } else if (active is DodPendingPage && active.page != page) {
            notifications.cancel(scope, DodNotificationKind.Question)
            activeQuestion = null
        }
        val question = questions.update(page)
        if (question.cancel) notifications.cancel(scope, DodNotificationKind.Question)
        val next = candidates.maxByOrNull { it.ticket.revision }
        if (next != null && live != null && page != null) {
            val destination = dodQuestionDestination(page, next.ticket, question.post, update.questionOpened)
                ?: return update.more
            // A summary only has the sample's lifetime. A direct link is
            // bounded by its ticket deadline. Opening rechecks either one.
            val seconds = next.expiresUnix - maxOf(observed, live.asOfUnix)
            val timeout = if (destination is DodPendingPage) {
                remaining
            } else minOf(seconds, Long.MAX_VALUE / 1_000L) * 1_000L - transit
            val key = if (destination is DodPendingPage) dodDeliveryKey("pending", page.epoch)
                else dodDeliveryKey("question", page.epoch, next.ticket.recordDigest)
            if (timeout > 0L && current() && notifications.post(scope, DodNotificationKind.Question,
                    destination, key, timeout = timeout)) {
                activeQuestion = destination
            } else {
                notifications.cancel(scope, DodNotificationKind.Question)
                questions.invalidateDelivery()
                activeQuestion = null
            }
        }
        return update.more
    }
}

// Pending questions are sorted oldest first. An opening on another page
// must never focus the last visible ticket. Recheck the summary after unlock.
internal data class DodPendingPage(val page: DodQuestionFrame) : DodAlertDestination {
    override val section = DodSection.Inbox
    override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean {
        val inbox = snapshot.inbox ?: return false
        if (!snapshot.currentHealth(0L) || !inbox.sourceCurrent || inbox.questionGap ||
            inbox.ownerEpoch != page.epoch || inbox.pendingTotal != page.pending) return false
        val observed = maxOf(snapshot.asOfUnix, inbox.asOfUnix)
        val sampled = minOf(snapshot.asOfUnix, inbox.asOfUnix)
        return inbox.questions.size == page.revisions.size &&
            inbox.questions.map { it.ticket.revision }.toSet() == page.revisions &&
            inbox.questions.all {
                it.ticket.ownerEpoch == page.epoch &&
                    dodSampleRemaining(observed, sampled, 0L, plannedEnd = it.expiresUnix) > 0L
            }
    }
}

/** Opens the overview, which shows what is known now. It must also open when the source
 * cannot be confirmed or has recovered, so it does not depend on the snapshot. */
internal data object DodSourceAlert : DodAlertDestination {
    override val section = DodSection.Overview
    override fun available(snapshot: MobileDodSnapshot, audit: DodDefenseAuditView): Boolean = true
}

internal fun dodQuestionDestination(
    page: DodQuestionFrame, ticket: MobileDodTicket, changed: Boolean, opened: Boolean,
): DodAlertDestination? {
    if (!page.current || ticket.ownerEpoch != page.epoch || ticket.revision !in page.revisions ||
        (!changed && !opened)) return null
    val visible = page.revisions.size.toUInt()
    return when {
        page.pending > visible -> DodPendingPage(page)
        page.pending == visible && changed -> DodAlertDestination.Question(ticket)
        else -> null // A delayed journal row alone cannot reopen an unchanged ticket.
    }
}

private fun MobileDodInbox.journalFrame(): DodJournalFrame? = journal?.let { history ->
    DodJournalFrame(ownerEpoch, sourceCurrent, history.headSequence, history.nextSequence,
        history.gap, history.more, history.rows.map {
            DodJournalEvent(it.sequence, it.kind == "starved", it.kind == "source-gap", it.kind == "question-opened")
        })
}

internal fun MobileDodFinding.isPriority(): Boolean =
    severity == "high" || severity == "critical" || scopeObfuscated && severity == "medium"

private fun dispatchMessage(notices: Set<DodJournalNotice>, sourceLost: Boolean): Int = when {
    sourceLost -> R.string.dod_alert_dispatch_lost
    notices.size > 1 -> R.string.dod_alert_dispatch_changed
    DodJournalNotice.SourceGap in notices -> R.string.dod_alert_dispatch_source_gap
    DodJournalNotice.Gap in notices -> R.string.dod_alert_dispatch_gap
    else -> R.string.dod_alert_dispatch_limited
}

internal enum class DodNotificationKind(
    val id: Int,
    val channel: String,
    val channelName: Int,
    val importance: Int,
    val title: Int,
    val message: Int,
    val onByDefault: Boolean = true,
) {
    High(1101, "dod_high", R.string.dod_alert_high_channel, NotificationManager.IMPORTANCE_HIGH,
        R.string.dod_alert_high_title, R.string.dod_alert_high_message),
    Medium(1107, "dod_medium", R.string.dod_medium_channel, NotificationManager.IMPORTANCE_LOW,
        R.string.dod_medium_title, R.string.dod_medium_message, onByDefault = false),
    Coverage(1102, "dod_coverage", R.string.dod_alert_health_channel, NotificationManager.IMPORTANCE_DEFAULT,
        R.string.dod_alert_health_title, R.string.dod_alert_health_message),
    Question(1103, "dod_questions", R.string.dod_alert_questions_channel, NotificationManager.IMPORTANCE_HIGH,
        R.string.dod_alert_questions_title, R.string.dod_alert_questions_message),
    Dispatch(1104, "dod_dispatch", R.string.dod_alert_dispatch_channel, NotificationManager.IMPORTANCE_HIGH,
        R.string.dod_alert_dispatch_title, R.string.dod_alert_dispatch_message),
    Enforcement(1105, "dod_enforcement", R.string.dod_alert_defense_channel, NotificationManager.IMPORTANCE_HIGH,
        R.string.dod_alert_defense_title, R.string.dod_alert_defense_message),
}

internal sealed interface DodNotificationMute {
    data object App : DodNotificationMute
    data class Channels(val count: Int) : DodNotificationMute
}

/** Reads Android's delivery settings without creating channels or requesting permission.
 * A blocked channel that is off by default hides nothing the user expects. */
internal fun readDodNotificationMute(context: Context): DodNotificationMute? {
    val manager = context.getSystemService(NotificationManager::class.java) ?: return null
    if (!manager.areNotificationsEnabled()) return DodNotificationMute.App
    val muted = DodNotificationKind.entries.count { it.onByDefault && manager.blocks(it) }
    return if (muted > 0) DodNotificationMute.Channels(muted) else null
}

internal fun NotificationManager.blocks(kind: DodNotificationKind): Boolean {
    val channel = getNotificationChannel(kind.channel) ?: return false
    return channel.importance == NotificationManager.IMPORTANCE_NONE ||
        channel.group?.let { getNotificationChannelGroup(it)?.isBlocked } == true
}

internal fun installDodChannel(context: Context, manager: NotificationManager, kind: DodNotificationKind) {
    manager.createNotificationChannel(NotificationChannel(kind.channel, context.getString(kind.channelName), kind.importance))
}

private fun cancelDodSlots(manager: NotificationManager, scope: DodAlertScope, kind: DodNotificationKind) {
    for (slot in kind.deliveryIds()) {
        dodAlertLinks.withdraw(scope to slot)
        manager.cancel(scope.tag(), slot)
    }
}

internal fun cancelDodAlert(manager: NotificationManager, scope: DodAlertScope, kind: DodNotificationKind) {
    cancelDodSlots(manager, scope, kind)
    manager.cancel(scope.testTag(), kind.id)
}

private class DodNotificationRenderer(private val service: Service, private val manager: NotificationManager) {
    private var delivery: DodAlertDelivery? = null
    private var binding: DodAlertScope? = null
    private var policy: DodAlertPolicy? = null
    private var policyRevision = -1L
    private var groupedTotal = 0

    fun install(scope: DodAlertScope?) {
        val context = service.harwDisplayContext()
        for (kind in DodNotificationKind.entries) installDodChannel(context, manager, kind)
        for (notice in manager.activeNotifications) {
            val tag = notice.tag
            if (tag?.startsWith(DodTagPrefix) == true && tag != scope?.tag()) manager.cancel(tag, notice.id)
        }
    }

    /** Runs again for every policy revision and unreadable policy. The history and
     * burst state of an unchanged scope must survive that. */
    fun bind(scope: DodAlertScope, checkpoint: DodCheckpointScope?, next: DodAlertPolicy?, revision: Long) {
        if (delivery == null || binding != scope) delivery = startDodAlertDelivery(scope, checkpoint)
        policy = next
        binding = scope
        policyRevision = revision
        for (kind in DodNotificationKind.entries) if (next?.allows(kind) != true) cancel(scope, kind)
    }

    fun cancel(scope: DodAlertScope, kind: DodNotificationKind) = cancelDodSlots(manager, scope, kind)

    fun cancelAll(scope: DodAlertScope) {
        for (kind in DodNotificationKind.entries) cancelDodAlert(manager, scope, kind)
        delivery?.retire()
        delivery = null
        binding = null
        policy = null
        policyRevision = -1L
    }

    fun post(
        scope: DodAlertScope,
        kind: DodNotificationKind,
        destination: DodAlertDestination,
        key: String,
        message: Int = kind.message,
        timeout: Long = 0L,
        additional: Int = 0,
        grouped: Int = 0,
        title: Int = kind.title,
    ): Boolean {
        // A category disabled in the app or a stale binding is no refusal by Android.
        val session = delivery ?: return false
        if (scope != binding || policyRevision != dodAlertPolicyRevision.value || policy?.allows(kind) != true) return false
        val route = DodRoute(scope, kind == DodNotificationKind.Question, destination = destination)
        return session.submit(
            kind, route.visit, key, android.os.SystemClock.elapsedRealtime(),
            System.currentTimeMillis() / 1000L, additional,
        ) { slot, silent ->
            // Check before issuing a link: an older visible notification keeps its own.
            if (!manager.areNotificationsEnabled() || manager.blocks(kind)) {
                false
            } else {
                val context = service.harwDisplayContext()
                installDodChannel(context, manager, kind)
                try {
                    val total = if (grouped > 0) dodGroupedTotal(groupedTotal, grouped, visible(scope, slot)) else 0
                    val builder = NotificationCompat.Builder(service, kind.channel)
                        .setSmallIcon(R.drawable.ic_harw_notification)
                        .setContentTitle(context.getString(title))
                        .setContentText(context.getString(message))
                        .setContentIntent(openIntent(scope, slot, route))
                        .setAutoCancel(true)
                        .setTimeoutAfter(timeout)
                        // Alerting once per slot would also mute a distinct warning that reuses it.
                        .setSilent(silent || grouped > 0)
                        .setCategory(NotificationCompat.CATEGORY_STATUS)
                        .setVisibility(NotificationCompat.VISIBILITY_SECRET)
                    if (grouped > 0) {
                        val count = context.resources.getQuantityString(R.plurals.dod_medium_count, total, total)
                        // Its own group keeps Android from stacking it with silent priority updates.
                        builder.setContentText(count).setNumber(total).setGroup(kind.channel)
                            .setStyle(NotificationCompat.BigTextStyle().bigText("$count\n${context.getString(message)}"))
                    }
                    manager.notify(scope.tag(), slot, builder.build())
                    if (grouped > 0) groupedTotal = total
                    true
                } catch (failure: Exception) {
                    dodAlertLinks.withdraw(scope to slot)
                    throw failure
                }
            }
        }
    }

    private fun visible(scope: DodAlertScope, slot: Int) =
        manager.activeNotifications.any { it.tag == scope.tag() && it.id == slot }

    private fun openIntent(scope: DodAlertScope, slot: Int, route: DodRoute): PendingIntent {
        val uri = Uri.parse(dodAlertLinks.issue(scope to slot, route))
        val intent = Intent(service, MainActivity::class.java)
            .setAction(OpenDodAction)
            .setData(uri)
            .addFlags(Intent.FLAG_ACTIVITY_SINGLE_TOP or Intent.FLAG_ACTIVITY_REORDER_TO_FRONT)
        return PendingIntent.getActivity(service, slot, intent, PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT)
    }
}
