package dev.harw.mobile

import android.app.NotificationManager
import android.content.Context
import android.os.SystemClock
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.update
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobilePersonalUiaAlert
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

/** The list of assistants is kept with the waiting messages, like the one of the offline copies. */
private const val AlertList = "assistant:alerts"
internal const val MaxPersonalUiaAlertChoices = 16
private const val ProgressFormat = "1"
private const val NoValue = "-"
private const val AlertReadMs = 60_000L

/** Raised after a consent began or ended, never for the progress of a check. */
internal val personalUiaAlertChanges = MutableStateFlow(0L)

/**
 * Surrounds "read the row, decide, save, notify" and "end the consent, cancel the notice", so that a
 * late check never shows anything after the end. Always taken before SharedStorageLock and never
 * held during a network read.
 */
private val personalUiaAlertLock = Mutex()

/** What the checks of one assistant have seen. No name, text or identifier of a message. */
internal data class PersonalUiaAlertProgress(
    /** Null means never observed. */
    val chatScope: String? = null,
    /** Null means nothing was unread at the last check. */
    val chatEvent: String? = null,
    /** Null means never observed, 0 no notice so far. */
    val noticeMillis: Long? = null,
    /** The tap link of the shown notification, or null. */
    val chatLink: String? = null,
    val noticeLink: String? = null,
)

/**
 * The event digest contains the scope, and the scope changes with a restart of the gateway or a
 * changed release. The same unread message then has another digest. If something was unread already,
 * another scope is only a new baseline. If nothing was, the event is certainly new.
 */
internal fun PersonalUiaAlertProgress.newChat(scope: String, event: String?): Boolean =
    chatScope != null && event != null && event != chatEvent && (scope == chatScope || chatEvent == null)

/** The creation time stays the same across scopes. */
internal fun PersonalUiaAlertProgress.newNotice(millis: Long?): Boolean =
    noticeMillis != null && millis != null && millis > noticeMillis

internal fun encodePersonalUiaAlertProgress(progress: PersonalUiaAlertProgress): String = listOf(
    ProgressFormat, progress.chatScope, progress.chatEvent, progress.noticeMillis?.toString(),
    progress.chatLink, progress.noticeLink,
).joinToString("\n") { it ?: NoValue }

/** Null for anything that this app has not written. */
internal fun decodePersonalUiaAlertProgress(text: String): PersonalUiaAlertProgress? {
    val lines = text.split('\n')
    if (lines.size != 6 || lines[0] != ProgressFormat) return null
    val (scope, event, millis, chat, notice) = lines.drop(1).map { line -> line.takeUnless { it == NoValue } }
    val newest = millis?.toLongOrNull()
    val valid = scope?.isAlertDigest() != false && event?.isAlertDigest() != false &&
        (scope != null || event == null) && newest?.toString() == millis && (newest == null || newest >= 0L) &&
        listOfNotNull(chat, notice).all(::isPersonalUiaAlertLink)
    return if (valid) PersonalUiaAlertProgress(scope, event, newest, chat, notice) else null
}

internal class PersonalUiaAlertChoice(val instanceId: String, val progress: PersonalUiaAlertProgress)

/** Where a tapped notification leads. */
internal class PersonalUiaAlertTarget(
    val instanceId: String,
    /** Opens the notices and not the chat. */
    val notices: Boolean,
)

/**
 * The assistants whose notices the owner switched on for this device, encrypted and bound to one
 * profile, server and device. No entry means off. The list survives a reconnect and a restart, and
 * leaves with its profile.
 */
internal class PersonalUiaAlertChoices private constructor(
    private val context: Context,
    val profileId: String,
    private val listKey: FollowUpKey,
) {
    companion object {
        /** Null while the profile or this device is not completely known, and after a revocation. */
        fun of(context: Context, state: WorkspaceState): PersonalUiaAlertChoices? {
            val scope = state.personalUiaReceiptScope() ?: return null
            val list = FollowUpKey.of(ChatFileSlot(ChatFileOwner.of(state), AlertList)) ?: return null
            return PersonalUiaAlertChoices(context.applicationContext, scope.visit.id, list)
        }
    }

    /** Null means that this could not be read now. */
    suspend fun list(): List<PersonalUiaAlertChoice>? = onDisk(null) { store ->
        if (store.selected()) store.choices() else null
    }

    suspend fun enabled(instanceId: String): Boolean? = list()?.any { it.instanceId == instanceId }

    /** [event] is what the owner sees as unread right now. Only something later is announced. */
    suspend fun enable(instanceId: String, scope: String, event: String?): Boolean = changing(false) { store ->
        if (instanceId.isBlank() || !scope.isAlertDigest() || event?.isAlertDigest() == false || !store.selected()) {
            return@changing false
        }
        val others = store.choices().filter { it.instanceId != instanceId }
        if (others.size >= MaxPersonalUiaAlertChoices) return@changing false
        store.save(others + PersonalUiaAlertChoice(instanceId, PersonalUiaAlertProgress(scope, event)))
        true
    }

    suspend fun disable(instanceId: String): Boolean = changing(false) { store ->
        if (!store.selected()) return@changing false
        store.save(store.choices().filter { it.instanceId != instanceId })
        true
    }

    /** False if the consent has ended or [change] gives null. A late check never adds an entry. */
    suspend fun update(
        instanceId: String, change: (PersonalUiaAlertProgress) -> PersonalUiaAlertProgress?,
    ): Boolean = onDisk(false) { store ->
        if (!store.selected()) return@onDisk false
        val rows = store.choices()
        val row = rows.firstOrNull { it.instanceId == instanceId } ?: return@onDisk false
        val next = change(row.progress) ?: return@onDisk false
        if (next != row.progress) store.save(rows.map { if (it === row) PersonalUiaAlertChoice(instanceId, next) else it })
        true
    }

    /** After a complete list of the assistants this device may still use. Returns the ended ones. */
    suspend fun retain(listed: Set<String>): Set<String> = lasting<Set<String>>(emptySet()) { store ->
        if (!store.selected()) return@lasting emptySet()
        val (kept, ended) = store.choices().partition { it.instanceId in listed }
        if (ended.isNotEmpty()) {
            store.save(kept)
            personalUiaAlertChanges.update { it + 1 }
        }
        ended.map { it.instanceId }.toSet()
    }

    /** Also right while another profile is selected, because the key names this one. */
    suspend fun clear(): Unit = changing(Unit) { store -> store.followUps.delete(listKey) }

    /** The destination of one shown notification, once. */
    suspend fun take(link: String): PersonalUiaAlertTarget? = lasting<PersonalUiaAlertTarget?>(null) { store ->
        if (!isPersonalUiaAlertLink(link) || !store.selected()) return@lasting null
        val rows = store.choices()
        val row = rows.firstOrNull { it.progress.chatLink == link || it.progress.noticeLink == link }
            ?: return@lasting null
        val notices = row.progress.noticeLink == link
        val used = if (notices) row.progress.copy(noticeLink = null) else row.progress.copy(chatLink = null)
        store.save(rows.map { if (it === row) PersonalUiaAlertChoice(row.instanceId, used) else it })
        PersonalUiaAlertTarget(row.instanceId, notices)
    }

    private fun DeviceStore.selected(): Boolean =
        !hasPendingReset() && readSessionProfiles().activeId == profileId

    private fun DeviceStore.save(rows: List<PersonalUiaAlertChoice>) = followUps.save(
        listKey, FollowUpQueue(rows.map { FollowUp(it.instanceId, encodePersonalUiaAlertProgress(it.progress)) }),
    )

    /** A damaged list switches everything off. */
    private fun DeviceStore.choices(): List<PersonalUiaAlertChoice> {
        val items = when (val saved = followUps.load(listKey)) {
            FollowUpLoad.Missing -> return emptyList()
            FollowUpLoad.Unreadable -> null
            is FollowUpLoad.Found -> saved.queue.items
        }
        val rows = items.orEmpty().mapNotNull { item ->
            decodePersonalUiaAlertProgress(item.text)?.takeIf { item.id.isNotBlank() && item.images.isEmpty() }
                ?.let { PersonalUiaAlertChoice(item.id, it) }
        }
        if (items != null && rows.size == items.size && rows.size <= MaxPersonalUiaAlertChoices) return rows
        followUps.delete(listKey)
        return emptyList()
    }

    /** Also after a failure, so that the page shows the saved state again. */
    private suspend fun <T> changing(failed: T, use: (DeviceStore) -> T): T = withContext(NonCancellable) {
        onDisk(failed, use).also { personalUiaAlertChanges.update { it + 1 } }
    }

    /** Finishes also when the page is left. */
    private suspend fun <T> lasting(failed: T, use: (DeviceStore) -> T): T =
        withContext(NonCancellable) { onDisk(failed, use) }

    private suspend fun <T> onDisk(failed: T, use: (DeviceStore) -> T): T = withContext(Dispatchers.IO) {
        try {
            SharedStorageLock.withLock { use(DeviceStore(context)) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            failed
        }
    }
}

/**
 * Whether a check without an open connection is useful. Null means that the saved consents could not
 * be read now. [load] reads the saved identity of this phone if necessary. It creates none and opens
 * no connection.
 */
internal suspend fun personalUiaAlertsWanted(
    context: Context, connection: HarwConnection, load: Boolean = false,
): Boolean? {
    if (load && connection.state.value.deviceNodeId == null) {
        try {
            connection.fleetCore()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            return false
        }
    }
    val choices = PersonalUiaAlertChoices.of(context, connection.state.value) ?: return false
    return choices.list()?.isNotEmpty()
}

/** The owner switches the notices off, or the access has certainly ended. False: it is not saved. */
internal suspend fun endPersonalUiaAlert(
    context: Context, connection: HarwConnection, manager: NotificationManager, instanceId: String,
): Boolean {
    val choices = PersonalUiaAlertChoices.of(context, connection.state.value) ?: return false
    return withContext(NonCancellable) {
        personalUiaAlertLock.withLock {
            val ended = choices.disable(instanceId)
            if (ended) {
                val consent = connection.personalUiaAlerts
                consent.enabled.value?.takeIf { connection.personalUiaInstance(it.slot) == instanceId }
                    ?.let(consent::stop)
                cancelPersonalUiaAlerts(manager, choices.profileId, instanceId)
            }
            ended
        }
    }
}

/** [listed] is a complete directory for [state]. An assistant that is missing there is no longer released. */
internal suspend fun endMissingPersonalUiaAlerts(context: Context, state: WorkspaceState, listed: Set<String>) {
    val choices = PersonalUiaAlertChoices.of(context, state) ?: return
    withContext(NonCancellable) {
        personalUiaAlertLock.withLock {
            val ended = choices.retain(listed)
            val manager = context.getSystemService(NotificationManager::class.java) ?: return@withLock
            ended.forEach { cancelPersonalUiaAlerts(manager, choices.profileId, it) }
        }
    }
}

/** For [state] before the server ended the authorization of this device. */
internal suspend fun clearPersonalUiaAlerts(context: Context, state: WorkspaceState) {
    val choices = PersonalUiaAlertChoices.of(context, state) ?: return
    withContext(NonCancellable) {
        personalUiaAlertLock.withLock {
            choices.clear()
            context.getSystemService(NotificationManager::class.java)?.let(::withdrawPersonalUiaAlerts)
        }
    }
}

internal enum class AlertRead {
    Known,
    Unknown,
    /** This phone could not use the selection, also when the link was just lost. No answer of the host. */
    Stale,
    /** The host denied or revoked it. */
    Refused,
}

/**
 * One check of all assistants with a consent, for the open connection and for the periodic check.
 * It reads only: no read mark, no message, no chosen assistant and no open chat changes. Main thread.
 */
internal suspend fun checkPersonalUiaAlerts(
    context: Context, connection: HarwConnection, manager: NotificationManager, source: PersonalUiaSource,
) {
    val choices = PersonalUiaAlertChoices.of(context, connection.state.value) ?: return
    val rows = choices.list()
    if (rows.isNullOrEmpty()) return
    // The periodic check can run in a process that never started the service.
    installPersonalUiaChannel(context.harwDisplayContext(), manager)
    // What cannot be shown must not count as seen.
    if (!personalUiaNotificationsAvailable(manager)) return
    val check = PersonalUiaAlertCheck(context, connection, manager, source, choices)
    personalUiaAlertRound(
        rows.map { it.instanceId },
        current = { connection.personalUiaSourceCurrent(source) },
        saved = { connection.personalUiaAlertReference(source, it) },
        read = { instanceId, reference -> check.read(instanceId, reference) },
        refresh = { open ->
            val directory = connection.refreshPersonalUiaAlertReferences(source, open)
            if (directory == null || !connection.personalUiaSourceCurrent(source)) {
                null
            } else {
                endMissingPersonalUiaAlerts(context, connection.state.value, directory.listed)
                directory.references
            }
        },
        end = { endPersonalUiaAlert(context, connection, manager, it) },
    )
}

/** The order of one check. [refresh] verifies the selections of the given assistants, null if it could not. */
internal suspend fun <R : Any> personalUiaAlertRound(
    instanceIds: List<String>,
    current: () -> Boolean,
    saved: (String) -> R?,
    read: suspend (String, R) -> AlertRead,
    refresh: suspend (Set<String>) -> Map<String, R>?,
    end: suspend (String) -> Unit,
) {
    val open = mutableSetOf<String>()
    for (instanceId in instanceIds) {
        if (!current()) return
        val answer = saved(instanceId)?.let { read(instanceId, it) }
        if (answer == null || answer == AlertRead.Stale || answer == AlertRead.Refused) open += instanceId
    }
    if (open.isEmpty()) return
    val verified = refresh(open) ?: return
    for ((instanceId, reference) in verified) {
        // The host refuses also after a restart, after a changed configuration and while a read mark
        // is set. Only a selection verified just now that the host refuses twice proves an ended release.
        // A stale one proves nothing and waits for the next round.
        if (read(instanceId, reference) != AlertRead.Refused) continue
        // The second answer counts only after the first refusal.
        if (read(instanceId, reference) != AlertRead.Refused) continue
        if (!current()) return
        end(instanceId)
    }
}

private class PersonalUiaAlertCheck(
    private val context: Context,
    private val connection: HarwConnection,
    private val manager: NotificationManager,
    private val source: PersonalUiaSource,
    private val choices: PersonalUiaAlertChoices,
) {
    private fun current() = connection.personalUiaSourceCurrent(source)

    /** A new network path keeps the authorization. Another profile or a revocation ends it. */
    private fun authorized() = connection.state.value.personalUiaReceiptScope() ==
        PersonalUiaReceiptScope(source.profile, source.profileVisit, source.deviceNodeId)

    suspend fun read(instanceId: String, reference: PersonalUiaAlertReference): AlertRead {
        val started = SystemClock.elapsedRealtime()
        val reply = bounded { connection.readPersonalUiaAlert(source, reference) }
        if (reply == null || !current()) return AlertRead.Unknown
        when (reply.status) {
            Status.READY -> Unit
            Status.DENIED, Status.REVOKED, Status.REFRESH_REQUIRED -> {
                reference.slot?.let(connection::retirePersonalUiaProjection)
                return if (reply.status == Status.REFRESH_REQUIRED) AlertRead.Stale else AlertRead.Refused
            }
            else -> return AlertRead.Unknown
        }
        val scope = reply.scopeDigest
        if (scope == null || !scope.isAlertDigest() || reply.eventDigest?.isAlertDigest() == false ||
            remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime()) <= 0L
        ) return AlertRead.Unknown
        applyChat(instanceId, reference, reply, scope, started)
        if (!reference.noticesRefused && current()) readNotices(instanceId, reference)
        return AlertRead.Known
    }

    private suspend fun readNotices(instanceId: String, reference: PersonalUiaAlertReference) {
        val started = SystemClock.elapsedRealtime()
        val reply = bounded { connection.readPersonalUiaNoticeAlert(source, reference) }
        if (reply == null || !current()) return
        if (reply.status == Status.DENIED || reply.status == Status.UNSUPPORTED) {
            // The notices are not shared with this device. That says nothing about the chat.
            reference.noticesRefused = true
            return
        }
        val event = reply.eventDigest
        val millis = reply.eventMillis
        if (reply.status != Status.READY || reply.scopeDigest?.isAlertDigest() != true ||
            event != null && (!event.isAlertDigest() || millis == null) ||
            remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime()) <= 0L
        ) return
        applyNotice(instanceId, reference, event, millis.takeIf { event != null })
    }

    private suspend fun applyChat(
        instanceId: String, reference: PersonalUiaAlertReference, reply: MobilePersonalUiaAlert, scope: String,
        started: Long,
    ) = applying(instanceId) { progress ->
        val event = reply.eventDigest
        val fresh = progress.newChat(scope, event)
        val next = progress.copy(chatScope = scope, chatEvent = event)
        // A notice that is still shown stays the live one, so reading its message withdraws it at once.
        val baseline = event.takeUnless { fresh || progress.chatLink != null }
        val visit = liveWatch(instanceId, reference, reply, scope, started, baseline)
            ?.let { connection.personalUiaAlerts.reconcile(it, reply) }
        when {
            fresh -> announce(instanceId, progress, visit, notices = false) { next.copy(chatLink = it) }
            event == null && progress.chatLink != null -> {
                // Read elsewhere.
                cancelPersonalUiaAlerts(manager, choices.profileId, instanceId, notices = false)
                save(instanceId, progress, next.copy(chatLink = null))
            }
            else -> save(instanceId, progress, next)
        }
    }

    private suspend fun applyNotice(
        instanceId: String, reference: PersonalUiaAlertReference, event: String?, millis: Long?,
    ) = applying(instanceId) { progress ->
        val consent = connection.personalUiaAlerts
        val watch = consent.enabled.value?.takeIf { it.slot === reference.slot && it.current(connection) }
        when {
            progress.newNotice(millis) -> {
                val visit = watch?.let { consent.reconcileNotice(it, event) }
                announce(instanceId, progress, visit, notices = true) { progress.copy(noticeMillis = millis, noticeLink = it) }
            }
            // The first answer only says where new notices begin.
            progress.noticeMillis == null ->
                save(instanceId, progress, progress.copy(noticeMillis = (millis ?: 0L).coerceAtLeast(0L)))
            // Once the shown notice is read, the answer names an older one or none.
            progress.noticeLink != null && millis != progress.noticeMillis -> {
                watch?.let { consent.reconcileNotice(it, null) }
                cancelPersonalUiaAlerts(manager, choices.profileId, instanceId, notices = true)
                save(instanceId, progress, progress.copy(noticeLink = null))
            }
        }
    }

    /** [apply] gets the saved progress, and only while the consent and the source of the answer remain. */
    private suspend fun applying(instanceId: String, apply: suspend (PersonalUiaAlertProgress) -> Unit) {
        withContext(NonCancellable) {
            personalUiaAlertLock.withLock {
                val row = choices.list()?.firstOrNull { it.instanceId == instanceId }
                if (row != null && current() && personalUiaNotificationsAvailable(manager)) apply(row.progress)
            }
        }
    }

    private suspend fun save(
        instanceId: String, before: PersonalUiaAlertProgress, next: PersonalUiaAlertProgress,
    ): Boolean = choices.update(instanceId) { saved -> next.takeIf { saved == before } }

    /**
     * Saved first, shown afterwards: a stopped process can lose a notice, but never show it twice.
     * A failed notification is not repeated.
     */
    private suspend fun announce(
        instanceId: String, before: PersonalUiaAlertProgress, visit: PersonalUiaAlertVisit?, notices: Boolean,
        saved: (String) -> PersonalUiaAlertProgress,
    ) {
        val link = if (visit != null) issuePersonalUiaAlertLink(visit) else PersonalUiaAlertLink + UUID.randomUUID()
        val stored = save(instanceId, before, saved(link))
        val tag = personalUiaAlertTag(choices.profileId, instanceId, notices)
        if (stored && authorized() && postPersonalUiaAlert(context, manager, tag, link, notices)) {
            if (visit != null && !notices) livePersonalUiaAlertPosted(tag)
            return
        }
        if (visit != null) withdrawPersonalUiaAlertLink(notices)
        if (stored) choices.update(instanceId) {
            if (notices) it.copy(noticeLink = null) else it.copy(chatLink = null)
        }
    }

    /** Only the selected assistant has a live binding, which can open the exact message. */
    private fun liveWatch(
        instanceId: String, reference: PersonalUiaAlertReference, reply: MobilePersonalUiaAlert, scope: String,
        started: Long, baseline: String?,
    ): PersonalUiaAlertWatch? {
        val slot = reference.slot ?: return null
        if (connection.personalUiaSelections.value.selectedSlot !== slot) return null
        val consent = connection.personalUiaAlerts
        val active = consent.enabled.value
        if (active != null && active.matches(source, slot)) {
            if (active.scope != scope) connection.retirePersonalUiaProjection(slot)
            else if (active.current(connection)) return active
        }
        consent.stop()
        keepLivePersonalUiaAlert(personalUiaAlertTag(choices.profileId, instanceId, notices = false))
        if (!consent.start(source, slot, reply, started, SystemClock.elapsedRealtime(), baseline)) return null
        return consent.enabled.value
    }

    /** Null also for a failed or a too slow read. */
    private suspend fun <T : Any> bounded(read: suspend () -> T?): T? = try {
        withTimeoutOrNull(AlertReadMs) { read() }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        null
    }
}
