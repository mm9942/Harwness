package dev.harw.mobile

import android.net.Uri
import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlin.random.Random
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobilePersonalUiaNotice
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeAnswer
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeKind as NoticeKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeResult as NoticeResult
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoticeSource as NoticeSource
import uniffi.harw_mobile_ffi.MobilePersonalUiaNotices
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaNoticesSlot = PersonalUiaSlot(
    header = { PersonalUiaNoticeCount(it) },
    content = { PersonalUiaNoticeInbox(it) },
)

/** The outcome of one first page. A missing count stays unknown and is never displayed as zero. */
internal class PersonalUiaNoticeBadge(
    val status: Status,
    val unread: UInt?,
    private val started: Long,
    private val validFor: ULong,
) {
    constructor(reply: MobilePersonalUiaNotices, started: Long) :
        this(reply.status, reply.unread, started, reply.validForMillis)

    fun remaining(now: Long) = remainingPersonalUiaGrant(started, validFor, now)
    fun since(time: Long) = started >= time
}

/** A request to open the inbox of one verified entry. In memory only, for one entry and one use. */
internal class PersonalUiaNoticeOpening {
    private var requested by mutableStateOf<Any?>(null)

    fun request(slot: Any) {
        requested = slot
    }

    fun pending(slot: Any): Boolean = requested === slot

    fun take(slot: Any): Boolean {
        if (!pending(slot)) return false
        requested = null
        return true
    }
}

internal val personalUiaNoticeOpening = PersonalUiaNoticeOpening()

private const val MaxNoticeCountRetries = 5

/** One automatic read per visit. It never retires the visit and never touches the unread chat. */
@Composable
private fun PersonalUiaNoticeCount(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    var reading by remember(access, entry.slot, entry.reference) { mutableStateOf(true) }
    // A completed message replaces the entry within the same visit.
    var known by remember(access, entry.slot, entry.reference) { mutableStateOf<PersonalUiaNoticeBadge?>(null) }
    LaunchedEffect(entry, entry.notices) {
        if (entry.notices != null) known = entry.notices else if (known != null) entry.notices = known
    }
    LaunchedEffect(access, entry.slot, entry.reference) {
        val opened = SystemClock.elapsedRealtime()
        // The window may have answered in the meantime.
        fun answered() = latest.entry.notices?.since(opened) == true
        try {
            // The unread chat shares this lane and does not retry, so it goes first.
            withTimeoutOrNull(15_000L) {
                snapshotFlow { answered() || latest.idle() && latest.entry.inbox != null }.first { it }
            }
            for (attempt in 0..MaxNoticeCountRetries) {
                if (attempt > 0) delay(Random.nextLong(1_000L, 3_001L))
                if (answered() || !latest.current()) return@LaunchedEffect
                // A window about to open reads the same page itself.
                if (personalUiaNoticeOpening.pending(entry.slot)) continue
                val started = SystemClock.elapsedRealtime()
                val badge = try {
                    access.notices(latest.entry, true)?.let {
                        it.review?.close()
                        PersonalUiaNoticeBadge(it, started)
                    }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    null
                }
                ensureActive()
                if (badge?.status == Status.BUSY && attempt < MaxNoticeCountRetries) continue
                if (badge != null && latest.current() && !answered()) latest.entry.notices = badge
                return@LaunchedEffect
            }
        } finally {
            reading = false
        }
    }

    val shown = entry.notices ?: known
    var expired by remember(shown) {
        mutableStateOf(shown == null || shown.remaining(SystemClock.elapsedRealtime()) == 0L)
    }
    LaunchedEffect(shown) {
        while (shown != null && !expired) {
            delay(shown.remaining(SystemClock.elapsedRealtime()))
            expired = shown.remaining(SystemClock.elapsedRealtime()) == 0L
        }
    }
    if (shown?.status == Status.UNSUPPORTED) return
    val unread = shown?.unread
    val label = when {
        shown == null && reading -> stringResource(R.string.uia_notices_loading)
        shown == null || shown.status != Status.READY || expired -> stringResource(R.string.uia_notices_unchecked)
        unread == null -> stringResource(R.string.uia_notices_unread_unknown)
        else -> stringResource(R.string.uia_notices_unread_count, unread.toString())
    }
    TextButton(
        enabled = shown != null || !reading,
        onClick = { personalUiaNoticeOpening.request(latest.entry.slot) },
        modifier = Modifier.widthIn(max = 160.dp),
    ) { Text(label, maxLines = 1, overflow = TextOverflow.Ellipsis) }
}

private class NoticePage(
    val reply: MobilePersonalUiaNotices, val unreadOnly: Boolean, val older: Boolean, private val started: Long,
) {
    fun remaining(now: Long) = remainingPersonalUiaGrant(started, reply.validForMillis, now)
}

private class NoticeWindow {
    var page by mutableStateOf<NoticePage?>(null)
    var running by mutableStateOf<Job?>(null)
    var unreadOnly by mutableStateOf(true)
    // The last read and the last acknowledgement. A failed read never replaces the other one.
    var status by mutableStateOf<Int?>(null)
    var outcome by mutableStateOf<Int?>(null)

    /** The caller closes the review of the returned page. */
    fun take(): NoticePage? = page.also { page = null }

    fun drop() {
        take()?.reply?.review?.close()
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
        status = null
        outcome = null
    }
}

/** No saved state and no background refresh. A new page replaces the old one,
 * and expired rows disappear. An acknowledgement is sent once at most. */
@Composable
private fun PersonalUiaNoticeInbox(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<NoticeWindow?>(null) }
    fun close() {
        active?.clear()
        active = null
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        fun leave() {
            personalUiaNoticeOpening.take(entry.slot)
            close()
        }
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) leave() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            leave()
        }
    }

    // Reads the first page, or the one after the shown page. With `acknowledge`
    // that notice is marked first and the list is then read again.
    fun load(window: NoticeWindow, older: Boolean = false, acknowledge: String? = null) {
        if (active !== window || window.running != null || !latest.current() || !latest.idle()) return
        window.status = null
        window.outcome = null
        // From here on this job owns the review of the page, also when it is cancelled.
        val review = window.take()?.reply?.review
        val unreadOnly = window.unreadOnly
        if (review == null && (older || acknowledge != null)) {
            window.status = R.string.uia_notices_out_of_date
            return
        }
        fun showing() = active === window && latest.current()
        fun retire() {
            close()
            latest.onRetire(managementNotice(Status.REVOKED, null))
        }
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                if (acknowledge != null && review != null) {
                    val answer = try {
                        access.acknowledgeNotice(entry, review, acknowledge)
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: Exception) {
                        null
                    }
                    ensureActive()
                    if (!showing()) return@launch
                    if (answer?.status == Status.REVOKED) {
                        retire()
                        return@launch
                    }
                    window.outcome = noticeOutcome(answer)
                }
                val started = SystemClock.elapsedRealtime()
                val reply = if (older && review != null) access.olderNotices(entry, review)
                    else access.notices(entry, unreadOnly)
                var kept = false
                try {
                    ensureActive()
                    if (!showing()) return@launch
                    val status = reply?.status ?: Status.UNAVAILABLE
                    if (reply != null && status == Status.READY) {
                        window.page = NoticePage(reply, unreadOnly, older, started)
                        kept = true
                        if (!older) latest.entry.notices = PersonalUiaNoticeBadge(reply, started)
                    } else if (status == Status.REVOKED) {
                        retire()
                    } else {
                        window.status = noticeFailure(status)
                    }
                } finally {
                    if (!kept) reply?.review?.close()
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.status = R.string.uia_notices_unavailable
            } finally {
                review?.close()
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }
    fun show() {
        if (!latest.idle() || !latest.current() || active != null) return
        latest.onProtect()
        val window = NoticeWindow()
        active = window
        load(window)
    }

    val pending = personalUiaNoticeOpening.pending(entry.slot)
    val idle = props.idle()
    LaunchedEffect(pending, idle, access, entry.slot, entry.reference) {
        if (!pending || !latest.idle()) return@LaunchedEffect
        // The first unread chat count of a new visit needs the same lane.
        withTimeoutOrNull(5_000L) { snapshotFlow { latest.entry.inbox != null }.first { it } }
        if (latest.idle() && latest.current() && personalUiaNoticeOpening.take(entry.slot)) show()
    }
    OutlinedButton(enabled = idle && active == null, onClick = ::show) {
        Text(stringResource(R.string.uia_notices_title))
    }
    val window = active ?: return
    if (!props.current()) return
    LaunchedEffect(window, window.page) {
        val page = window.page ?: return@LaunchedEffect
        while (true) {
            val left = page.remaining(SystemClock.elapsedRealtime())
            if (left == 0L) break
            delay(left.coerceAtMost(1_000L))
        }
        if (window.page === page) {
            window.drop()
            window.status = R.string.uia_notices_out_of_date
        }
    }
    val page = window.page?.takeIf { it.remaining(SystemClock.elapsedRealtime()) > 0L }
    AlertDialog(
        onDismissRequest = ::close,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_notices_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                window.outcome?.let { Text(stringResource(it)) }
                if (window.running != null) {
                    Text(stringResource(R.string.uia_notices_loading))
                    return@Column
                }
                val enabled = props.idle()
                NoticeControls(
                    window.unreadOnly, enabled,
                    onFilter = {
                        if (window.running == null) {
                            window.unreadOnly = it
                            load(window)
                        }
                    },
                    onRefresh = { load(window) },
                )
                window.status?.takeIf { it != window.outcome }?.let { Text(stringResource(it)) }
                if (page != null) NoticeList(
                    page, enabled,
                    onAcknowledge = { load(window, acknowledge = it) },
                    onOlder = { load(window, older = true) },
                )
            }
        },
        confirmButton = {},
        dismissButton = { TextButton(onClick = ::close) { Text(stringResource(R.string.review_close)) } },
    )
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun NoticeControls(
    unreadOnly: Boolean, enabled: Boolean, onFilter: (Boolean) -> Unit, onRefresh: () -> Unit,
) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in listOf(true, false)) {
            FilterChip(
                selected = unreadOnly == choice, enabled = enabled, onClick = { onFilter(choice) },
                label = {
                    Text(stringResource(if (choice) R.string.uia_notices_only_unread else R.string.uia_notices_show_all))
                },
            )
        }
    }
    TextButton(enabled = enabled, onClick = onRefresh) { Text(stringResource(R.string.uia_notices_refresh)) }
}

@Composable
private fun NoticeList(
    page: NoticePage, enabled: Boolean, onAcknowledge: (String) -> Unit, onOlder: () -> Unit,
) {
    val reply = page.reply
    val unread = reply.unread
    Text(
        if (unread == null) stringResource(R.string.uia_notices_unread_unknown)
        else stringResource(R.string.uia_notices_unread_count, unread.toString()),
        style = MaterialTheme.typography.labelMedium,
    )
    if (reply.rows.isEmpty()) {
        Text(stringResource(personalUiaNoticesEmpty(page.unreadOnly, page.older || reply.hasOlder, unread)))
    }
    reply.rows.forEach { row ->
        HorizontalDivider()
        NoticeFacts(row)
        if (!row.protected && row.acknowledgedAt == null) {
            TextButton(enabled = enabled, onClick = { onAcknowledge(row.id) }) {
                Text(stringResource(R.string.uia_notices_acknowledge))
            }
        }
    }
    if (reply.hasOlder) {
        OutlinedButton(enabled = enabled, onClick = onOlder) { Text(stringResource(R.string.uia_notices_older)) }
    }
}

/** Only a complete answer without unread notices may read as an empty list. */
internal fun personalUiaNoticesEmpty(unreadOnly: Boolean, partial: Boolean, unread: UInt?): Int = when {
    partial || unread != 0u -> R.string.uia_notices_incomplete
    unreadOnly -> R.string.uia_notices_no_unread
    else -> R.string.uia_notices_empty
}

@Composable
private fun NoticeFacts(row: MobilePersonalUiaNotice) {
    Text(stringResource(row.kind.noticeLabel()), style = MaterialTheme.typography.labelMedium)
    Text(personalUiaTimestamp(row.createdAt), style = MaterialTheme.typography.bodySmall)
    if (row.protected) {
        Text(stringResource(R.string.uia_notices_protected))
        return
    }
    val read = row.acknowledgedAt
    Text(
        if (read == null) stringResource(R.string.uia_notices_new)
        else stringResource(R.string.uia_notices_read_at, personalUiaTimestamp(read)),
        style = MaterialTheme.typography.bodySmall,
    )
    row.dueAt?.let { Text(stringResource(R.string.uia_notices_due, personalUiaTimestamp(it))) }
    val until = row.expiresAt
    if (row.expired) Text(stringResource(R.string.uia_notices_expired))
    else if (until != null) Text(stringResource(R.string.uia_notices_valid_until, personalUiaTimestamp(until)))
    row.title?.let { Text(it, style = MaterialTheme.typography.titleSmall) }
    row.text?.let { Text(it) }
    row.source?.let { NoticeOrigin(it) }
}

/** A name only, except for a web page, which opens in the browser and never here. */
@Composable
private fun NoticeOrigin(source: NoticeSource) {
    Text(stringResource(source.noticeLabel()), style = MaterialTheme.typography.labelMedium)
    if (source !is NoticeSource.Web) return
    val context = LocalContext.current
    var failed by remember(source) { mutableStateOf(false) }
    Text(source.name)
    Text(source.url, style = MaterialTheme.typography.bodySmall)
    if (personalUiaNoticeLink(source.url)) {
        TextButton(onClick = { failed = !openInBrowser(context, source.url) }) {
            Text(stringResource(R.string.uia_notices_open_link))
        }
    }
    if (failed) Text(stringResource(R.string.uia_notices_link_failed))
}

/** The address is foreign. Only a plain web address without user information may leave the app. */
internal fun personalUiaNoticeLink(url: String): Boolean {
    val address = Uri.parse(url)
    return address.scheme?.lowercase() in setOf("http", "https") &&
        !address.host.isNullOrEmpty() && address.userInfo == null
}

/** Without an answer the host may still have stored the acknowledgement. */
private fun noticeOutcome(answer: MobilePersonalUiaNoticeAnswer?): Int = when (val result = answer?.result) {
    is NoticeResult.Acknowledged ->
        if (result.replay) R.string.uia_notices_already_acknowledged else R.string.uia_notices_acknowledged
    is NoticeResult.Changed -> R.string.uia_notices_conflict
    is NoticeResult.Gone -> R.string.uia_notices_gone
    is NoticeResult.Protected -> R.string.uia_notices_protected
    null -> noticeFailure(answer?.status ?: Status.UNCONFIRMED)
}

private fun noticeFailure(status: Status): Int = when (status) {
    Status.DENIED -> R.string.uia_notices_denied
    Status.UNSUPPORTED -> R.string.uia_notices_unsupported
    Status.BUSY -> R.string.uia_notices_busy
    Status.REFRESH_REQUIRED -> R.string.uia_notices_out_of_date
    Status.UNCONFIRMED -> R.string.uia_notices_unconfirmed
    else -> R.string.uia_notices_unavailable
}

private fun NoticeKind.noticeLabel(): Int = when (this) {
    NoticeKind.REMINDER -> R.string.uia_notices_kind_reminder
    NoticeKind.RESEARCH -> R.string.uia_notices_kind_research
    NoticeKind.OUTREACH -> R.string.uia_notices_kind_outreach
    NoticeKind.WATCH -> R.string.uia_notices_kind_watch
    NoticeKind.BRIEFING -> R.string.uia_notices_kind_briefing
    NoticeKind.PROPOSAL -> R.string.uia_notices_kind_proposal
    NoticeKind.WORK -> R.string.uia_notices_kind_work
    NoticeKind.APPROVAL -> R.string.uia_notices_kind_approval
    NoticeKind.SECURITY -> R.string.uia_notices_kind_security
}

private fun NoticeSource.noticeLabel(): Int = when (this) {
    is NoticeSource.Schedule -> R.string.uia_notices_source_schedule
    is NoticeSource.Watch -> R.string.uia_notices_source_watch
    is NoticeSource.Proposal -> R.string.uia_notices_source_proposal
    is NoticeSource.Incident -> R.string.uia_notices_source_incident
    is NoticeSource.Work -> R.string.uia_notices_source_work
    is NoticeSource.Approval -> R.string.uia_notices_source_approval
    is NoticeSource.Message -> R.string.uia_notices_source_message
    is NoticeSource.Web -> R.string.uia_notices_source_web
}
