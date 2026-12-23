package dev.harw.mobile

import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileProject
import uniffi.harw_mobile_ffi.MobileProjectMemoryState
import uniffi.harw_mobile_ffi.MobileProjectPage
import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.MobileWatchSource as WatchSource
import uniffi.harw_mobile_ffi.MonitorGap
import uniffi.harw_mobile_ffi.MonitorJob
import uniffi.harw_mobile_ffi.MonitorSession
import uniffi.harw_mobile_ffi.MonitorSnapshot
import uniffi.harw_mobile_ffi.ServerProfile

internal enum class MonitorFilter { All, Active, Waiting, Completed, Stale }

internal enum class MonitorSourceState { Loading, Current, Stale, Unreachable, NotAuthorized, NotConnected, LocalStopped }

internal enum class MonitorFailureKind { Unreachable, NotAuthorized }

/** One successful read. [elapsed] is the monotonic time of this phone, so a changed clock never makes it fresh. */
internal data class MonitorRead(val visit: OverviewVisit, val snapshot: MonitorSnapshot, val elapsed: Long)

internal data class MonitorFailure(val visit: OverviewVisit, val kind: MonitorFailureKind)

/** The last good read of one source and what went wrong since. Without a read its sessions are unknown. */
internal data class MonitorEntry(val read: MonitorRead? = null, val failure: MonitorFailure? = null) {
    val profileId: String? get() = (failure?.visit ?: read?.visit)?.profile?.id
}

private const val LocalMonitorKey = "local"

private fun OverviewVisit.monitorKey() = if (local) LocalMonitorKey else owner

internal fun WorkspaceState.monitorKey(): String? = if (local) LocalMonitorKey else windowOwnerKey()

/** The key of a saved server that is not selected. [profile] is the parsed document of [row]. */
internal fun WorkspaceState.monitorKey(row: SavedSessionProfile, profile: ServerProfile): String? =
    copy(profile = profile, profileCatalog = profileCatalog.copy(activeId = row.id)).monitorKey()

/** Holds one entry per source until the process ends. Nothing is written to disk. */
internal class MonitorMemory {
    private val mutableEntries = MutableStateFlow<Map<String, MonitorEntry>>(emptyMap())
    val entries = mutableEntries.asStateFlow()

    operator fun get(key: String?): MonitorEntry? = key?.let(entries.value::get)

    fun put(read: MonitorRead) = store(read.visit, MonitorEntry(read))

    fun put(failure: MonitorFailure) {
        // A withdrawn right also withdraws the rows it allowed.
        val kept = if (failure.kind == MonitorFailureKind.NotAuthorized) null else get(failure.visit.monitorKey())?.read
        store(failure.visit, MonitorEntry(kept, failure))
    }

    /** Keeps the phone and the saved servers. A [revoked] selected server keeps nothing. */
    fun retain(catalog: SessionProfileCatalog, revoked: Boolean) {
        val kept = catalog.rows.map { it.id }.filterNot { revoked && it == catalog.activeId }
        mutableEntries.value = entries.value.filter { (key, entry) -> key == LocalMonitorKey || entry.profileId in kept }
    }

    // A server whose route or device identity changed has a new key. Its old entry goes.
    private fun store(visit: OverviewVisit, entry: MonitorEntry) {
        val key = visit.monitorKey()
        mutableEntries.value = entries.value.filter { (other, old) ->
            other == LocalMonitorKey || old.profileId != entry.profileId
        } + (key to entry)
    }
}

/** Null if the answer belongs to a replaced connection. It then says nothing about the source. */
internal fun monitorFailure(error: Throwable): MonitorFailureKind? = when (error.cause) {
    null -> null
    is MobileException.Revoked, is MobileException.Denied -> MonitorFailureKind.NotAuthorized
    else -> MonitorFailureKind.Unreachable
}

/** [now] is monotonic like [MonitorRead.elapsed]. Only a recent answer of the live connection is current. */
internal fun monitorSourceState(
    source: WorkspaceState, entry: MonitorEntry?, now: Long, intervalMs: Long,
): MonitorSourceState {
    if (source.phase == ConnectionPhase.REVOKED) return MonitorSourceState.NotAuthorized
    val visit = source.overviewVisit() ?: return when {
        !source.local -> MonitorSourceState.NotConnected
        source.setupPending || source.hasConnection -> MonitorSourceState.Loading
        else -> MonitorSourceState.LocalStopped
    }
    val failure = entry?.failure?.takeIf { it.visit == visit }
    val read = entry?.read
    return when {
        failure?.kind == MonitorFailureKind.NotAuthorized -> MonitorSourceState.NotAuthorized
        failure != null -> MonitorSourceState.Unreachable
        read == null -> MonitorSourceState.Loading
        read.visit == visit && now - read.elapsed <= 3 * intervalMs -> MonitorSourceState.Current
        else -> MonitorSourceState.Stale
    }
}

/** What to show of the entry. Without a right nothing of the source is shown. */
internal fun MonitorEntry?.visibleSnapshot(state: MonitorSourceState): MonitorSnapshot? =
    this?.read?.snapshot.takeIf { state != MonitorSourceState.NotAuthorized }

internal enum class MonitorBucket { Active, Waiting, Completed }

internal data class MonitorRow(
    val session: MonitorSession, val jobs: List<MonitorJob>, val bucket: MonitorBucket, val needsApproval: Boolean,
)

/** Null for a job that is neither running nor waiting. */
internal fun MonitorJob.monitorBucket(): MonitorBucket? = when (state) {
    "running" -> MonitorBucket.Active
    "queued", "blocked" -> MonitorBucket.Waiting
    else -> null
}

private fun monitorRow(session: MonitorSession, jobs: List<MonitorJob>): MonitorRow {
    val approval = session.state == MobileSessionState.WAITING_FOR_APPROVAL || jobs.any { it.state == "blocked" }
    val work = jobs.mapNotNull { it.monitorBucket() }
    val own = when (session.state) {
        MobileSessionState.RUNNING -> MonitorBucket.Active
        MobileSessionState.WAITING_FOR_APPROVAL, MobileSessionState.WAITING_FOR_CHILD, MobileSessionState.QUEUED ->
            MonitorBucket.Waiting
        MobileSessionState.IDLE, MobileSessionState.CLOSED, MobileSessionState.INTERRUPTED, MobileSessionState.FAILED ->
            MonitorBucket.Completed
    }
    // Without an open approval the first bucket is the most urgent one.
    val bucket = if (approval) MonitorBucket.Waiting else (work + own).minOf { it }
    return MonitorRow(session, jobs, bucket, approval)
}

private val monitorOrder = compareByDescending<MonitorRow> { it.needsApproval }
    .thenBy { it.bucket }
    // An unknown time comes last.
    .thenBy { it.session.updatedMs == null }
    .thenByDescending { it.session.updatedMs }
    .thenBy { it.session.sessionId }

/** The sessions of one source with its own jobs. Jobs of another source never link, not even for the same session id. */
internal fun monitorRows(snapshot: MonitorSnapshot): List<MonitorRow> {
    val jobs = snapshot.jobs.orEmpty().groupBy { it.sessionId }
    return snapshot.sessions.map { monitorRow(it, jobs[it.sessionId].orEmpty()) }.sortedWith(monitorOrder)
}

/** Jobs whose chat is not listed, or that name none. */
internal fun monitorLooseJobs(snapshot: MonitorSnapshot): List<MonitorJob> {
    val listed = snapshot.sessions.mapTo(hashSetOf()) { it.sessionId }
    return snapshot.jobs.orEmpty().filter { it.sessionId !in listed }
}

/** Rows that are only last known never count as active, waiting or completed. */
internal fun MonitorFilter.shows(bucket: MonitorBucket?, current: Boolean): Boolean = when (this) {
    MonitorFilter.All -> true
    MonitorFilter.Stale -> !current
    MonitorFilter.Active -> current && bucket == MonitorBucket.Active
    MonitorFilter.Waiting -> current && bucket == MonitorBucket.Waiting
    MonitorFilter.Completed -> current && bucket == MonitorBucket.Completed
}

/** Null means unknown. A source without a snapshot has no rows to count and is never zero. */
internal fun monitorCount(rows: List<MonitorRow>?, filter: MonitorFilter, current: Boolean): Int? =
    rows?.count { filter.shows(it.bucket, current) }

// ---------------------------------------------------------------------------
// Lists to choose the subject of a watch from
// ---------------------------------------------------------------------------

private const val WatchProjectPages = 8

/** One chat, project or background job to choose. [id] is never shown. A job has the title of its chat. */
internal class WatchChoice(
    val id: String, val title: String?, val state: MobileSessionState? = null,
    val jobKind: String? = null, val jobState: String? = null,
    val chats: UInt? = null, val active: UInt? = null,
    /** Tells apart projects with the same label. */
    val hint: String? = null,
)

/** One read of a list. A failed read is not an empty list, and only [NoList] lets the owner type an id. */
internal sealed class WatchChoiceRead {
    /** The host offers no such list. */
    object NoList : WatchChoiceRead()
    object Failed : WatchChoiceRead()
    class Listed(val rows: List<WatchChoice>, val partial: Boolean) : WatchChoiceRead()
}

internal fun watchChats(snapshot: MonitorSnapshot): WatchChoiceRead = WatchChoiceRead.Listed(
    snapshot.sessions.map { WatchChoice(it.sessionId, it.title?.takeIf(String::isNotBlank), it.state) },
    MonitorGap.SESSIONS_TRUNCATED in snapshot.gaps || MonitorGap.LEGACY_SESSIONS in snapshot.gaps,
)

internal fun watchJobs(snapshot: MonitorSnapshot): WatchChoiceRead {
    val jobs = snapshot.jobs
        ?: return if (MonitorGap.JOBS_UNSUPPORTED in snapshot.gaps) WatchChoiceRead.NoList else WatchChoiceRead.Failed
    val titles = snapshot.sessions.associate { it.sessionId to it.title?.takeIf(String::isNotBlank) }
    return WatchChoiceRead.Listed(
        jobs.map { WatchChoice(it.workId, it.sessionId?.let(titles::get), jobKind = it.kind, jobState = it.state) },
        MonitorGap.JOBS_TRUNCATED in snapshot.gaps,
    )
}

/** Without the pseudo project and without those whose memory is not ordinary, which the host refuses. */
internal fun watchProjects(projects: List<MobileProject>): List<WatchChoice> = projects.filter {
    val memory = it.memory
    it.projectKey != NoProjectKey && (memory == null || memory.state == MobileProjectMemoryState.ORDINARY)
}.distinctBy { it.projectKey }.map {
    WatchChoice(
        it.projectKey, it.displayLabel(), chats = it.sessionCount, active = it.activeCount,
        hint = it.pathHint?.takeIf(String::isNotBlank),
    )
}

/** Reads a bounded number of pages. A list built from chats by an older host is none. */
internal fun watchProjectPages(read: (cursor: String?) -> MobileProjectPage): WatchChoiceRead {
    val projects = mutableListOf<MobileProject>()
    val seen = hashSetOf<String>()
    var cursor: String? = null
    for (round in 0 until WatchProjectPages) {
        val page = read(cursor)
        if (page.legacy) return WatchChoiceRead.NoList
        projects += page.projects
        cursor = page.nextCursor
        if (cursor == null || !seen.add(cursor)) break
    }
    return WatchChoiceRead.Listed(watchProjects(projects), cursor != null)
}

/** A fresh read of the projects of exactly this visit. */
internal suspend fun HarwConnection.readWatchProjects(visit: OverviewVisit): WatchChoiceRead =
    overviewCall(visit) { core, _ ->
        if (!core.projectsSupported()) WatchChoiceRead.NoList
        else watchProjectPages { core.listProjects(null, it, null) }
    }.getOrElse { WatchChoiceRead.Failed }

/** A fresh read of the chats or background jobs of exactly this visit. */
internal suspend fun HarwConnection.readWatchSnapshot(
    visit: OverviewVisit, choices: (MonitorSnapshot) -> WatchChoiceRead,
): WatchChoiceRead = overviewCall(visit) { core, link -> core.monitorSnapshot(link) }
    .map(choices).getOrElse { WatchChoiceRead.Failed }

/** What the monitor offers to watch. */
internal sealed class MonitorWatchSubject {
    abstract val id: String

    class Chat(override val id: String, val title: String?) : MonitorWatchSubject()
    class Project(override val id: String, val label: String) : MonitorWatchSubject()

    fun source(node: String?): WatchSource = when (this) {
        is Chat -> WatchSource.Session(node, id)
        is Project -> WatchSource.Project(node, id)
    }

    /** True if [watched] is this subject on the server itself, named or not. */
    fun isWatched(watched: WatchSource, serverNodeId: String): Boolean {
        val (key, node) = when (this) {
            is Chat -> (watched as? WatchSource.Session)?.let { it.session to it.node }
            is Project -> (watched as? WatchSource.Project)?.let { it.project to it.node }
        } ?: return false
        return key == id && (node == null || node == serverNodeId)
    }
}
