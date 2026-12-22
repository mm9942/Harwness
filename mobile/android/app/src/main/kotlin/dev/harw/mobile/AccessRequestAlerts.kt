package dev.harw.mobile

import android.annotation.SuppressLint
import android.app.NotificationChannel
import android.app.NotificationManager
import android.app.PendingIntent
import android.content.Context
import android.content.Intent
import android.net.Uri
import androidx.core.app.NotificationCompat
import java.security.MessageDigest
import java.util.Base64
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.flow.distinctUntilChanged
import kotlinx.coroutines.flow.map
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileDeviceAccessEnd
import uniffi.harw_mobile_ffi.MobileDeviceAccessException
import uniffi.harw_mobile_ffi.MobileDeviceAccessPage
import uniffi.harw_mobile_ffi.MobileDeviceAccessRequest
import uniffi.harw_mobile_ffi.MobileDeviceAccessState
import uniffi.harw_mobile_ffi.ServerProfile

private const val AccessChannel = "device-access-v1"
private const val AccessNotificationId = 1051
private const val AccessTagPrefix = "device-access:"
private const val AccessPrefs = "harw_device_access"
private const val MaxAlertedRequests = 512
private const val OwnerReadMs = 60_000L
private const val OtherReadMs = 30 * 60_000L

/** Pages of 20 rows. The server allows 64 open requests and lists them first. */
private const val MaxAlertPages = 4

private fun accessHash(vararg parts: String): String = Base64.getUrlEncoder().withoutPadding().encodeToString(
    MessageDigest.getInstance("SHA-256").digest(parts.joinToString("\n").encodeToByteArray()),
)

/** The saved server as one opaque key. The own node is unknown before the core is loaded, so it is not part of it. */
internal fun accessScope(state: WorkspaceState): String? {
    if (state.local) return null
    return state.sessionSourceKey()?.let { accessHash("harw-device-access-v1", it) }
}

/** What the last read said about this phone. [roleEnd] in Unix seconds, null = no known end. */
internal data class AccessMemory(
    val node: String,
    val owner: Boolean,
    val roleEnd: Long?,
    /** Hashes of the requests that were already announced. */
    val alerted: Set<String> = emptySet(),
)

internal interface AccessMemoryStore {
    fun read(scope: String): AccessMemory?
    fun write(scope: String, value: AccessMemory?): Boolean
}

internal fun encodeAccessMemory(memory: AccessMemory): String =
    (listOf("1", memory.node, if (memory.owner) "1" else "0", memory.roleEnd?.toString() ?: "-") + memory.alerted)
        .joinToString("\n")

/** Anything unreadable counts as never saved. */
internal fun decodeAccessMemory(text: String?): AccessMemory? {
    val lines = text?.split('\n') ?: return null
    if (lines.size < 4 || lines[0] != "1" || lines[1].isBlank()) return null
    val owner = when (lines[2]) {
        "1" -> true
        "0" -> false
        else -> return null
    }
    val end = if (lines[3] == "-") null else lines[3].toLongOrNull() ?: return null
    return AccessMemory(lines[1], owner, end, lines.drop(4).toSet())
}

/** Reads and writes block. */
private class AccessPreferences(context: Context) : AccessMemoryStore {
    private val prefs = context.getSharedPreferences(AccessPrefs, Context.MODE_PRIVATE)

    override fun read(scope: String): AccessMemory? = try {
        decodeAccessMemory(prefs.getString(scope, null))
    } catch (_: RuntimeException) {
        null
    }

    @SuppressLint("ApplySharedPref") // The result matters: an announced request must stay announced.
    override fun write(scope: String, value: AccessMemory?): Boolean = try {
        prefs.edit().apply { if (value == null) remove(scope) else putString(scope, encodeAccessMemory(value)) }.commit()
    } catch (_: RuntimeException) {
        false
    }
}

internal fun accessMemoryStore(context: Context): AccessMemoryStore = AccessPreferences(context.applicationContext)

/** For a forgotten setup. Also withdraws notices that no profile could resolve any more. */
internal fun clearAccessMemory(context: Context) {
    context.getSystemService(NotificationManager::class.java)?.let { manager ->
        shownAccessTags(manager).forEach { withdrawAccessNotice(manager, it) }
    }
    context.getSharedPreferences(AccessPrefs, Context.MODE_PRIVATE).edit().clear().apply()
}

/** An owner marker needs no loaded core, but never counts for another device identity. */
internal fun knownOwner(memory: AccessMemory?, node: String?): Boolean =
    memory != null && memory.owner && (node == null || node == memory.node)

/** The end of the own role, only if it is certain and has passed. */
internal fun endedRole(memory: AccessMemory?, node: String?, now: Long): Long? =
    memory?.takeIf { it.node == node }?.roleEnd?.takeIf { it in 1..now }

/** Blocks. Not null only after the server refused the connection and the saved role had ended. */
internal fun knownAccessEnd(context: Context, state: WorkspaceState): Long? {
    if (state.phase != ConnectionPhase.REVOKED) return null
    val scope = accessScope(state) ?: return null
    return endedRole(accessMemoryStore(context).read(scope), state.deviceNodeId, System.currentTimeMillis() / 1000L)
}

internal data class AccessRequestVisit(val scope: String, val id: String, val revision: ULong)

/** One-use links, by notification tag. After a process restart a tap opens the list. */
internal val accessRequestLinks = AlertNavigation<String, AccessRequestVisit>("access", 64)

internal fun accessAlertHash(visit: AccessRequestVisit): String =
    accessHash("harw-device-access-alert-v1", visit.scope, visit.id, visit.revision.toString())

private fun accessScopeTag(scope: String) = "$AccessTagPrefix$scope:"

/** One slot per request, so that a new revision replaces the old notice. */
internal fun accessNoticeTag(scope: String, id: String): String =
    accessScopeTag(scope) + accessHash("harw-device-access-tag-v1", scope, id)

/** [alerted] is what stays remembered. A posted request is added only after its notice was accepted. */
internal data class AccessAlertPlan(
    val post: List<AccessRequestVisit>,
    val withdraw: Set<String>,
    val alerted: Set<String>,
)

/** The server lists open requests first, so any other row proves that all of them were read. */
internal fun MobileDeviceAccessPage.holdsAllOpen(): Boolean = more == null || requests.any {
    it.state != MobileDeviceAccessState.OPEN && it.state != MobileDeviceAccessState.APPLYING
}

internal fun accessAlertPlan(
    scope: String,
    page: MobileDeviceAccessPage,
    ownNode: String,
    alerted: Set<String>,
    shown: Set<String>,
): AccessAlertPlan {
    if (!page.owner) return AccessAlertPlan(emptyList(), shown, alerted)
    // A device can never decide about itself.
    val open = page.requests.filter { it.state == MobileDeviceAccessState.OPEN && it.node != ownNode }
        .map { AccessRequestVisit(scope, it.id, it.revision) }
    val post = open.filter { accessAlertHash(it) !in alerted }
    val (mine, foreign) = shown.partition { it.startsWith(accessScopeTag(scope)) }
    if (!page.holdsAllOpen()) return AccessAlertPlan(post, foreign.toSet(), alerted)
    val tags = open.mapTo(mutableSetOf()) { accessNoticeTag(scope, it.id) }
    val hashes = open.mapTo(mutableSetOf(), ::accessAlertHash)
    return AccessAlertPlan(post, (foreign + mine.filter { it !in tags }).toSet(), alerted intersect hashes)
}

internal fun installAccessRequestChannel(context: Context, manager: NotificationManager) {
    manager.createNotificationChannel(
        NotificationChannel(AccessChannel, context.getString(R.string.device_access_channel), NotificationManager.IMPORTANCE_HIGH),
    )
}

internal fun accessNotificationsAvailable(manager: NotificationManager): Boolean =
    manager.areNotificationsEnabled() && manager.getNotificationChannel(AccessChannel)?.importance?.let {
        it != NotificationManager.IMPORTANCE_NONE
    } == true

private fun shownAccessTags(manager: NotificationManager): Set<String> = runCatching {
    manager.activeNotifications.mapNotNull { item ->
        item.tag?.takeIf { item.id == AccessNotificationId && it.startsWith(AccessTagPrefix) }
    }.toSet()
}.getOrDefault(emptySet())

private fun withdrawAccessNotice(manager: NotificationManager, tag: String) {
    accessRequestLinks.withdraw(tag)
    manager.cancel(tag, AccessNotificationId)
}

/** No name, role or ID, and no action: a decision needs the review and the unlocked phone. */
private fun postAccessNotice(context: Context, manager: NotificationManager, visit: AccessRequestVisit): Boolean {
    val tag = accessNoticeTag(visit.scope, visit.id)
    return try {
        val display = context.harwDisplayContext()
        val tap = PendingIntent.getActivity(
            context, AccessNotificationId,
            Intent(context, AccessRequestsActivity::class.java)
                .setAction(OpenAccessRequestAction)
                .setData(Uri.parse(accessRequestLinks.issue(tag, visit)))
                .addFlags(
                    Intent.FLAG_ACTIVITY_NEW_TASK or Intent.FLAG_ACTIVITY_CLEAR_TOP or Intent.FLAG_ACTIVITY_SINGLE_TOP,
                ),
            PendingIntent.FLAG_IMMUTABLE or PendingIntent.FLAG_ONE_SHOT,
        )
        val notice = NotificationCompat.Builder(context, AccessChannel)
            .setSmallIcon(R.drawable.ic_harw_notification)
            .setContentTitle(display.getString(R.string.device_access_alert_title))
            .setContentText(display.getString(R.string.device_access_alert_text))
            .setContentIntent(tap)
            .setAutoCancel(true)
            .setCategory(NotificationCompat.CATEGORY_MESSAGE)
            .setPriority(NotificationCompat.PRIORITY_HIGH)
            .setVisibility(NotificationCompat.VISIBILITY_SECRET)
            .build()
        manager.notify(tag, AccessNotificationId, notice)
        true
    } catch (_: Exception) {
        accessRequestLinks.withdraw(tag)
        false
    }
}

/** Observer, periodic check and screen never decide at the same time what is new. */
private val accessAlertLock = Mutex()

/**
 * Takes over one read page: remembers the own role, announces new requests and withdraws old notices.
 * [current] is asked again after waiting, because the server can have changed meanwhile.
 */
internal suspend fun applyAccessPage(
    context: Context,
    manager: NotificationManager,
    scope: String,
    node: String,
    page: MobileDeviceAccessPage,
    post: Boolean,
    current: () -> Boolean,
): Unit = accessAlertLock.withLock {
    val store = accessMemoryStore(context)
    val known = withContext(Dispatchers.IO) { store.read(scope) }?.takeIf { it.node == node }
    if (!current()) return@withLock
    val plan = accessAlertPlan(scope, page, node, known?.alerted.orEmpty(), shownAccessTags(manager))
    plan.withdraw.forEach { withdrawAccessNotice(manager, it) }
    val alerted = plan.alerted.toMutableSet()
    if (post && accessNotificationsAvailable(manager)) {
        for (visit in plan.post) if (postAccessNotice(context, manager, visit)) alerted += accessAlertHash(visit)
    }
    val next = AccessMemory(
        node, page.owner, (page.ownRoleEnd as? MobileDeviceAccessEnd.At)?.unix,
        alerted.toList().takeLast(MaxAlertedRequests).toSet(),
    )
    // A notice is out: a cancelled caller must not make it appear a second time.
    if (next != known) withContext(NonCancellable + Dispatchers.IO) { store.write(scope, next) }
}

/** The owner role is gone or unknown to this server. The known end stays: it explains a refusal later. */
internal suspend fun endAccessAlerts(context: Context, manager: NotificationManager, scope: String?): Unit =
    accessAlertLock.withLock {
        shownAccessTags(manager).forEach { withdrawAccessNotice(manager, it) }
        if (scope != null) withContext(NonCancellable + Dispatchers.IO) {
            val store = accessMemoryStore(context)
            store.read(scope)?.takeIf { it.owner }?.let { store.write(scope, it.copy(owner = false)) }
        }
    }

/** Everything one read is bound to. */
internal data class AccessLive(
    val scope: String,
    val profile: ServerProfile,
    val visit: SessionProfileVisit,
    val generation: Long,
    val node: String,
)

internal fun accessLive(state: WorkspaceState): AccessLive? {
    if (!state.online || !state.canSetUp || !state.profileReady) return null
    return AccessLive(
        accessScope(state) ?: return null, state.profile ?: return null, state.profileVisit() ?: return null,
        state.generation ?: return null, state.deviceNodeId ?: return null,
    )
}

/** The first page, or for an owner device as many as it takes to know every open request. */
private suspend fun readAccessPages(connection: HarwConnection, profile: ServerProfile, limit: Int): MobileDeviceAccessPage {
    val core = connection.fleetCore()
    var page = withContext(Dispatchers.IO) { core.deviceAccessPage(profile, null) }
    val requests = LinkedHashMap<String, MobileDeviceAccessRequest>()
    page.requests.associateByTo(requests) { it.id }
    var left = limit - 1
    while (left-- > 0) {
        val after = page.more ?: break
        if (!page.owner || page.holdsAllOpen()) break
        page = try {
            withContext(Dispatchers.IO) { core.deviceAccessPage(profile, after) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // What was read stays usable, but it is not everything.
            break
        }
        page.requests.associateByTo(requests) { it.id }
    }
    return page.copy(requests = requests.values.toList())
}

internal enum class AccessReadResult { Owner, NotOwner, Unsupported, Failed, Stale }

/** Reads once for the notices. Every failure except a missing request list changes nothing. */
internal suspend fun checkAccessPage(
    context: Context,
    connection: HarwConnection,
    manager: NotificationManager,
    live: AccessLive,
    pages: Int,
): AccessReadResult {
    fun current() = accessLive(connection.state.value) == live
    val page = try {
        readAccessPages(connection, live.profile, pages)
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: MobileDeviceAccessException.Unsupported) {
        if (!current()) return AccessReadResult.Stale
        endAccessAlerts(context, manager, live.scope)
        return AccessReadResult.Unsupported
    } catch (_: Exception) {
        return AccessReadResult.Failed
    }
    if (!current()) return AccessReadResult.Stale
    applyAccessPage(context, manager, live.scope, live.node, page, post = true, current = ::current)
    return if (page.owner) AccessReadResult.Owner else AccessReadResult.NotOwner
}

private data class AccessWatch(val scope: String?, val settled: Boolean, val revoked: Boolean, val live: AccessLive?)

/** Runs in the connection service. [onOwner] says whether the periodic check without a connection is useful. */
internal suspend fun observeAccessRequests(
    context: Context,
    connection: HarwConnection,
    manager: NotificationManager,
    onOwner: (Boolean) -> Unit,
) {
    connection.state.map { state ->
        AccessWatch(accessScope(state), state.canSetUp, state.phase == ConnectionPhase.REVOKED, accessLive(state))
    }.distinctUntilChanged().collectLatest { watch ->
        if (watch.revoked) {
            endAccessAlerts(context, manager, watch.scope)
            onOwner(false)
            return@collectLatest
        }
        // While the setup loads, a missing profile says nothing about the notices of an earlier process.
        if (watch.settled) accessAlertLock.withLock {
            shownAccessTags(manager).filter { watch.scope == null || !it.startsWith(accessScopeTag(watch.scope)) }
                .forEach { withdrawAccessNotice(manager, it) }
        }
        val live = watch.live ?: return@collectLatest
        while (true) {
            when (checkAccessPage(context, connection, manager, live, MaxAlertPages)) {
                AccessReadResult.Owner -> {
                    onOwner(true)
                    delay(OwnerReadMs)
                }
                AccessReadResult.NotOwner -> {
                    onOwner(false)
                    // A renewed end must become known, or a later revocation would look like an ended role.
                    delay(OtherReadMs)
                }
                AccessReadResult.Unsupported -> {
                    onOwner(false)
                    return@collectLatest
                }
                AccessReadResult.Failed, AccessReadResult.Stale -> delay(OwnerReadMs)
            }
        }
    }
}
