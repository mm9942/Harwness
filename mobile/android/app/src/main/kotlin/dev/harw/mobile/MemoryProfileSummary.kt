package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.BookmarkBorder
import androidx.compose.material.icons.outlined.Bookmarks
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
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
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobileDeviceMemoryDestination
import uniffi.harw_mobile_ffi.MobileLocalMemoryProfile
import uniffi.harw_mobile_ffi.MobileMemoryDisclosure as Disclosure
import uniffi.harw_mobile_ffi.MobileMemoryPreset as Preset
import uniffi.harw_mobile_ffi.MobileMemoryProcessor
import uniffi.harw_mobile_ffi.MobileMemoryProfile
import uniffi.harw_mobile_ffi.MobileMemoryProfileChoice as Choice
import uniffi.harw_mobile_ffi.MobileMemoryProfileScope as Scope
import uniffi.harw_mobile_ffi.MobileMemoryProfileSource
import uniffi.harw_mobile_ffi.MobileMemoryRetention as Retention
import uniffi.harw_mobile_ffi.MobileMemorySourceKind as SourceKind
import uniffi.harw_mobile_ffi.MobileMemorySourceResidence as Residence
import uniffi.harw_mobile_ffi.MobileMemoryTranscriptResidence as TranscriptResidence
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerPage as Response
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.UiaStore

internal val personalUiaMemoryProfileSlot = PersonalUiaSlot(
    header = { MemoryProfileHeader(it) },
    management = { MemoryProfilePane(it) },
)

/** From the header to the pane of the same visit. */
private val memoryProfileOpening = PersonalUiaNoticeOpening()

// ---- One hosted conversation: what it uses, and a smaller choice ----

@StringRes
private fun Scope.rule(): Int = when (this) {
    Scope.FOLLOWS_DEVICE -> R.string.uia_memory_profile_follow
    Scope.NARROWED -> R.string.uia_memory_profile_only
    Scope.NO_MEMORY -> R.string.uia_memory_profile_none
}

@StringRes
private fun Preset.memoryLabel(): Int = when (this) {
    Preset.CLOUD_PERSONAL -> R.string.uia_memory_profile_preset_cloud
    Preset.LOCAL_SHARED -> R.string.uia_memory_profile_preset_shared
    Preset.LOCAL_INDEPENDENT -> R.string.uia_memory_profile_preset_independent
    Preset.STRICT_OFFLINE -> R.string.uia_memory_profile_preset_offline
    Preset.TEMPORARY -> R.string.uia_memory_profile_preset_temporary
}

@Composable
private fun onOff(value: Boolean?): String = stringResource(when (value) {
    true -> R.string.uia_memory_profile_on
    false -> R.string.uia_memory_profile_off
    null -> R.string.uia_memory_profile_unknown
})

@Composable
private fun processorText(processor: MobileMemoryProcessor?): String {
    if (processor == null) return stringResource(R.string.uia_memory_profile_unknown)
    val place = stringResource(when (processor.remote) {
        true -> R.string.uia_memory_profile_model_remote
        false -> R.string.uia_memory_profile_model_local
        null -> R.string.uia_memory_profile_model_place_unknown
    })
    return "${processor.provider} / ${processor.model} · $place"
}

@Composable
private fun transcriptText(profile: MobileMemoryProfile): String {
    val place = stringResource(when (profile.transcript) {
        TranscriptResidence.HOST -> R.string.uia_memory_profile_at_host
        TranscriptResidence.DEVICE -> R.string.uia_memory_profile_at_device
        TranscriptResidence.TRANSIENT -> R.string.uia_memory_profile_history_transient
    })
    val synced = stringResource(
        if (profile.transcriptSynced) R.string.uia_memory_profile_synced else R.string.uia_memory_profile_not_synced,
    )
    return "$place · $synced"
}

@Composable
private fun sourceFacts(row: MobileMemoryProfileSource): String {
    val facts = mutableListOf(
        stringResource(when (row.kind) {
            SourceKind.PERSONAL -> R.string.uia_memory_profile_kind_personal
            SourceKind.SHARED -> R.string.uia_memory_profile_kind_shared
            SourceKind.PROJECT -> R.string.uia_memory_profile_kind_project
        }),
        stringResource(when (row.residence) {
            Residence.HOST -> R.string.uia_memory_profile_at_host
            Residence.DEVICE -> R.string.uia_memory_profile_at_device
            Residence.REMOTE -> R.string.uia_memory_profile_at_remote
        }),
        stringResource(if (row.online) R.string.uia_memory_profile_online else R.string.uia_memory_profile_offline),
        stringResource(when (row.locked) {
            true -> R.string.uia_memory_profile_locked
            false -> R.string.uia_memory_profile_unlocked
            null -> R.string.uia_memory_profile_lock_unknown
        }),
    )
    if (row.read) facts.add(stringResource(R.string.uia_memory_profile_mark_read))
    if (row.write) facts.add(stringResource(R.string.uia_memory_profile_mark_write))
    if (!row.read && !row.write) facts.add(stringResource(R.string.uia_memory_profile_mark_unused))
    val checked = row.verifiedAt
    facts.add(
        if (checked == null) stringResource(R.string.uia_memory_profile_checked_unknown)
        else stringResource(R.string.uia_memory_profile_checked, personalUiaTimestamp(checked)),
    )
    return facts.joinToString(" · ")
}

@Composable
private fun MemoryProfileFacts(profile: MobileMemoryProfile) {
    val nothing = stringResource(R.string.uia_memory_profile_nothing)
    Text(stringResource(profile.scope.rule()), style = MaterialTheme.typography.titleSmall)
    if (profile.partial) Text(stringResource(R.string.uia_memory_profile_partial))
    Text(stringResource(profile.preset.memoryLabel()))
    Text(stringResource(R.string.uia_memory_profile_host, profile.runtimeNode))
    Text(stringResource(R.string.uia_memory_profile_model, processorText(profile.processor)))
    Text(stringResource(
        R.string.uia_memory_profile_reads,
        profile.sources.filter { it.read }.joinToString(", ") { it.space }.ifEmpty { nothing },
    ))
    Text(stringResource(
        R.string.uia_memory_profile_writes, profile.sources.firstOrNull { it.write }?.space ?: nothing,
    ))
    HorizontalDivider()
    Text(stringResource(R.string.uia_memory_profile_sources), style = MaterialTheme.typography.titleSmall)
    if (profile.sources.isEmpty()) Text(nothing)
    profile.sources.forEach { row ->
        Text(row.space, style = MaterialTheme.typography.labelLarge)
        Text(sourceFacts(row), style = MaterialTheme.typography.bodySmall)
    }
    HorizontalDivider()
    Text(stringResource(R.string.uia_memory_profile_history, transcriptText(profile)))
    Text(stringResource(when (profile.disclosure) {
        Disclosure.NONE -> R.string.uia_memory_profile_disclosure_none
        Disclosure.PER_APPROVAL -> R.string.uia_memory_profile_disclosure_approval
    }))
    Text(when (val retention = profile.retention) {
        Retention.Unknown -> stringResource(R.string.uia_memory_profile_keep_unknown)
        Retention.UntilDeleted -> stringResource(R.string.uia_memory_profile_keep_until)
        is Retention.Days -> stringResource(R.string.uia_memory_profile_keep_days, retention.days.toString())
    })
    Text(stringResource(R.string.uia_memory_profile_learns, onOff(profile.capture)))
    Text(stringResource(
        R.string.uia_memory_profile_recall,
        if (profile.automaticRecallAvailable) onOff(profile.automaticRecall)
        else stringResource(R.string.uia_memory_profile_off_unavailable),
    ))
    Text(stringResource(R.string.uia_memory_profile_shared_limit))
    Text(profileVersion(profile), style = MaterialTheme.typography.bodySmall)
}

@Composable
private fun profileVersion(profile: MobileMemoryProfile): String = stringResource(
    R.string.uia_memory_profile_version, profile.revision.toString(), profile.selectionRevision.toString(),
)

/** The profile of the current conversation. Rust binds the revision and the names. */
@Composable
internal fun MemoryProfileView(result: Outcome.MemoryProfile, actions: OwnerActions) {
    val profile = result.profile
    MemoryProfileFacts(profile)
    HorizontalDivider()
    if (profile.canChange) MemoryProfilePicker(profile, actions)
    else Text(stringResource(R.string.uia_memory_profile_read_only))
}

/** Offers only what makes the profile smaller, and following the device's selection again. */
@Composable
private fun MemoryProfilePicker(profile: MobileMemoryProfile, actions: OwnerActions) {
    val used = remember(profile) { profile.sources.indices.filter { profile.sources[it].read } }
    val target = remember(profile) { profile.sources.firstOrNull { it.write } }
    var read by remember(profile) { mutableStateOf(used) }
    var write by remember(profile) { mutableStateOf(target != null) }
    val changed = read.size != used.size || write != (target != null)
    fun update(nextRead: List<Int>, nextWrite: Boolean) {
        read = nextRead
        write = nextWrite
        actions.changed(nextRead.size != used.size || nextWrite != (target != null))
    }

    val nothing = stringResource(R.string.uia_memory_profile_nothing)
    val again = stringResource(R.string.uia_memory_profile_add_again)
    val limits = stringResource(R.string.uia_memory_profile_limits)
    val shared = stringResource(R.string.uia_memory_profile_shared_limit)
    val version = profileVersion(profile)

    // The confirmation repeats the choice, its names, the shown version and its limits.
    @Composable
    fun Offer(@StringRes title: Int, names: List<String>, enabled: Boolean, choice: () -> Choice) {
        val label = stringResource(title)
        val summary = (listOf(label) + names + version + limits + shared).joinToString("\n")
        OutlinedButton(enabled = actions.canChange && enabled, onClick = {
            actions.review(Command.SelectMemoryProfile(choice()), summary)
        }) { Text(label) }
    }

    Text(stringResource(R.string.uia_memory_profile_change), style = MaterialTheme.typography.titleSmall)
    if (profile.scope != Scope.FOLLOWS_DEVICE) {
        Text(again)
        Offer(
            R.string.uia_memory_profile_choose_follow,
            listOf(stringResource(R.string.uia_memory_profile_follow)), enabled = !changed,
        ) { Choice.FollowSelection }
    }
    if (used.size + (if (target == null) 0 else 1) > 1) {
        used.forEach { index ->
            MemoryCheck(
                stringResource(R.string.uia_memory_profile_pick_read, profile.sources[index].space),
                checked = index in read, enabled = actions.canChange,
            ) { keep -> update(if (keep) used.filter { it == index || it in read } else read - index, write) }
        }
        if (target != null) MemoryCheck(
            stringResource(R.string.uia_memory_profile_pick_write, target.space),
            checked = write, enabled = actions.canChange,
        ) { update(read, it) }
        val names = read.joinToString(", ") { profile.sources[it].space }.ifEmpty { nothing }
        Offer(
            R.string.uia_memory_profile_choose_only,
            listOf(
                stringResource(R.string.uia_memory_profile_reads, names),
                stringResource(R.string.uia_memory_profile_writes, target?.space?.takeIf { write } ?: nothing),
                again,
            ),
            enabled = changed && (read.isNotEmpty() || write),
        ) { Choice.Only(read.map { it.toUInt() }, write) }
    }
    if (profile.scope != Scope.NO_MEMORY) Offer(
        R.string.uia_memory_profile_choose_none,
        listOf(stringResource(R.string.uia_memory_profile_none), again), enabled = !changed,
    ) { Choice.NoMemory }
    Text(limits, style = MaterialTheme.typography.bodySmall)
}

@Composable
private fun MemoryCheck(label: String, checked: Boolean, enabled: Boolean, onChange: (Boolean) -> Unit) {
    Row(
        Modifier.fillMaxWidth()
            .toggleable(value = checked, enabled = enabled, role = Role.Checkbox, onValueChange = onChange)
            .padding(vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        Checkbox(checked = checked, onCheckedChange = null, enabled = enabled)
        Text(label)
    }
}

// ---- Header and own window of the hosted conversation ----

/** The last page and the time before its request. The caller closes the review of [reply]. */
private class MemoryProfileRead(val reply: Response?, val started: Long) {
    val sources get() = reply?.result as? Outcome.Sources
    val profile get() = (reply?.result as? Outcome.MemoryProfile)?.profile
    /** Only the acknowledged extension of this visit proves an older server. */
    val older get() = reply?.status == Status.READY && sources?.access?.share == false
}

/** The overview first, because only it shows whether this server knows profiles. */
private suspend fun readMemoryProfile(access: PersonalUiaAccess, entry: PersonalUiaEntry): MemoryProfileRead {
    var held: Response? = null
    try {
        var started = SystemClock.elapsedRealtime()
        held = access.ownerReview(entry, Command.Memory, null)
        currentCoroutineContext().ensureActive()
        val overview = MemoryProfileRead(held, started)
        val review = held?.review
        if (held?.status == Status.READY && overview.sources?.access?.share == true && review != null) {
            started = SystemClock.elapsedRealtime()
            val next = access.ownerReview(entry, Command.MemoryProfile, review)
            review.close()
            held = next
            currentCoroutineContext().ensureActive()
        }
        val result = MemoryProfileRead(held, started)
        held = null
        return result
    } finally {
        held?.review?.close()
    }
}

/** Short label of one visit. It holds no names and is gone with the process. */
private class MemoryProfileLabel(
    val slot: Any, val status: Status?, val older: Boolean,
    val scope: Scope?, val partial: Boolean, val count: Int,
    private val started: Long, private val validFor: ULong,
) {
    constructor(slot: Any, read: MemoryProfileRead) : this(
        slot, read.reply?.status, read.older, read.profile?.scope, read.profile?.partial == true,
        read.profile?.sources?.count { it.read || it.write } ?: 0,
        read.started, read.reply?.validForMillis ?: 0uL,
    )

    fun remaining(now: Long) = remainingPersonalUiaGrant(started, validFor, now)
    fun since(time: Long) = started >= time
}

private object MemoryProfileLabels {
    private var last by mutableStateOf<MemoryProfileLabel?>(null)

    fun of(slot: Any): MemoryProfileLabel? = last?.takeIf { it.slot === slot }

    fun show(label: MemoryProfileLabel) {
        last = label
    }

    fun forget(slot: Any) {
        if (last?.slot === slot) last = null
    }
}

/** For a change of the profile or of the device's selection that another window sends. */
internal fun forgetMemoryProfileLabel(slot: Any) = MemoryProfileLabels.forget(slot)

private const val MaxMemoryProfileRetries = 3

/** One automatic read per visit. It never retires the visit; a tap opens the pane. */
@Composable
private fun MemoryProfileHeader(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    LaunchedEffect(access, entry.slot, entry.reference) {
        val opened = SystemClock.elapsedRealtime()
        // The pane may have answered in the meantime.
        fun answered() = MemoryProfileLabels.of(entry.slot)?.since(opened) == true
        // The unread chat shares this lane and does not retry, so it goes first.
        withTimeoutOrNull(15_000L) {
            snapshotFlow { answered() || latest.idle() && latest.entry.inbox != null }.first { it }
        }
        for (attempt in 0..MaxMemoryProfileRetries) {
            if (attempt > 0) delay(Random.nextLong(1_000L, 3_001L))
            if (answered() || !latest.current()) return@LaunchedEffect
            // A pane about to open reads the same page itself.
            if (memoryProfileOpening.pending(entry.slot) || !latest.idle()) continue
            val read = try {
                readMemoryProfile(access, latest.entry)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                return@LaunchedEffect
            }
            // Read only. The page itself belongs to the pane.
            read.reply?.review?.close()
            if (read.reply?.status == Status.BUSY && attempt < MaxMemoryProfileRetries) continue
            if (latest.current() && !answered()) MemoryProfileLabels.show(MemoryProfileLabel(entry.slot, read))
            return@LaunchedEffect
        }
    }

    val shown = MemoryProfileLabels.of(entry.slot)
    var expired by remember(shown) {
        mutableStateOf(shown == null || shown.remaining(SystemClock.elapsedRealtime()) == 0L)
    }
    LaunchedEffect(shown) {
        while (shown != null && !expired) {
            delay(shown.remaining(SystemClock.elapsedRealtime()))
            expired = shown.remaining(SystemClock.elapsedRealtime()) == 0L
        }
    }
    if (shown != null && (shown.older || shown.status == Status.DENIED || shown.status == Status.UNSUPPORTED)) return
    val scope = if (shown != null && shown.status == Status.READY && !expired) shown.scope else null
    val label = when {
        shown == null || scope == null -> stringResource(R.string.uia_memory_profile_unchecked)
        shown.partial -> stringResource(R.string.uia_memory_profile_head_partial)
        scope == Scope.FOLLOWS_DEVICE -> stringResource(R.string.uia_memory_profile_head_follow)
        scope == Scope.NO_MEMORY -> stringResource(R.string.uia_memory_profile_head_none)
        else -> stringResource(R.string.uia_memory_profile_head_count, shown.count.toString())
    }
    TextButton(
        onClick = { memoryProfileOpening.request(latest.entry.slot) },
        modifier = Modifier.widthIn(max = 160.dp),
    ) { Text(label, maxLines = 1, overflow = TextOverflow.Ellipsis) }
}

/** One page of the pane. It owns the review of its reply. */
private class MemoryProfilePage(val read: MemoryProfileRead, val reply: Response) {
    fun remaining(now: Long) = remainingPersonalUiaGrant(read.started, reply.validForMillis, now)
    fun live() = remaining(SystemClock.elapsedRealtime()) > 0L
}

private class MemoryProfileAsk(val command: Command, val description: String)

private class MemoryProfileWindow {
    var page by mutableStateOf<MemoryProfilePage?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var ask by mutableStateOf<MemoryProfileAsk?>(null)
    var notice by mutableStateOf<Int?>(null)

    fun drop() {
        page?.reply?.review?.close()
        page = null
        ask = null
    }

    fun clear() {
        running?.cancel()
        running = null
        drop()
    }
}

/** No saved state, automatic retry or background refresh. A choice is sent once at most. */
@Composable
private fun MemoryProfilePane(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<MemoryProfileWindow?>(null) }
    fun close() {
        val window = active ?: return
        active = null
        window.clear()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        fun leave() {
            memoryProfileOpening.take(entry.slot)
            close()
        }
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = active?.writing == true
                leave()
                if (interrupted) latest.onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            leave()
            MemoryProfileLabels.forget(entry.slot)
        }
    }

    fun load(window: MemoryProfileWindow) {
        if (active !== window || window.running != null || !latest.current() || !latest.idle()) return
        window.drop()
        window.notice = null
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var unused: Response? = null
            try {
                val read = readMemoryProfile(access, entry)
                val reply = read.reply
                unused = reply
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                if (reply == null) {
                    window.notice = R.string.uia_management_unavailable
                    return@launch
                }
                MemoryProfileLabels.show(MemoryProfileLabel(entry.slot, read))
                when (val status = reply.status) {
                    Status.READY -> {
                        val page = MemoryProfilePage(read, reply)
                        if (read.profile == null && !read.older) {
                            window.notice = R.string.uia_management_unavailable
                        } else if (page.live()) {
                            window.page = page
                            unused = null
                        } else {
                            window.notice = R.string.uia_notes_expired
                        }
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    else -> window.notice = managementNotice(status, null)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = R.string.uia_management_unavailable
            } finally {
                unused?.review?.close()
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    // Sends once. Every answer ends the page, and only the owner reloads it.
    fun select(window: MemoryProfileWindow, asked: MemoryProfileAsk) {
        if (active !== window || window.running != null || window.ask !== asked ||
            !latest.current() || !latest.idle() || !latest.canChange()) return
        val review = window.page?.takeIf { it.live() }?.reply?.review ?: return
        // The job owns the review now and closes it after the call has returned.
        window.page = null
        window.ask = null
        window.notice = null
        window.writing = true
        MemoryProfileLabels.forget(entry.slot)
        // An attached entry may come from a source that this conversation loses.
        access.memoryPicks.expire()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var reply: Response? = null
            try {
                reply = access.ownerReview(entry, asked.command, review)
                ensureActive()
                if (active !== window) return@launch
                window.notice = when (val status = reply?.status) {
                    Status.READY -> when (reply?.result) {
                        is Outcome.Applied -> R.string.uia_memory_profile_saved
                        is Outcome.Conflict -> R.string.uia_memory_profile_conflict
                        Outcome.Protected -> R.string.owner_protected
                        else -> R.string.uia_memory_profile_uncertain
                    }
                    // These answers came before any effect.
                    Status.REFRESH_REQUIRED -> R.string.uia_notes_expired
                    Status.UNSUPPORTED, Status.BUSY, Status.UNAVAILABLE -> managementNotice(status, null)
                    // The server can still refuse the answer after it stored the change.
                    Status.DENIED, Status.UNCONFIRMED, Status.REVOKED, Status.APPLIED, null ->
                        R.string.uia_memory_profile_uncertain
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.notice = R.string.uia_memory_profile_uncertain
            } finally {
                review.close()
                reply?.review?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    fun show() {
        if (!latest.idle() || !latest.current() || active != null) return
        latest.onProtect()
        val window = MemoryProfileWindow()
        active = window
        load(window)
    }

    val pending = memoryProfileOpening.pending(entry.slot)
    val idle = props.idle()
    LaunchedEffect(pending, idle, access, entry.slot, entry.reference) {
        if (!pending || !latest.idle()) return@LaunchedEffect
        // The first unread chat count of a new visit needs the same lane.
        withTimeoutOrNull(5_000L) { snapshotFlow { latest.entry.inbox != null }.first { it } }
        if (latest.idle() && latest.current() && memoryProfileOpening.take(entry.slot)) show()
    }
    OutlinedButton(enabled = idle && active == null, onClick = ::show) {
        Text(stringResource(R.string.uia_memory_profile_title))
    }
    val window = active ?: return
    if (!props.current()) return
    // A running change has already taken the page out of the window.
    LaunchedEffect(window, window.page) {
        val shown = window.page ?: return@LaunchedEffect
        while (window.page === shown) {
            val remaining = shown.remaining(SystemClock.elapsedRealtime())
            if (remaining == 0L) {
                window.drop()
                window.notice = R.string.uia_notes_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val page = window.page?.takeIf { it.live() }
    val asked = window.ask?.takeIf { page != null }
    fun dismiss() {
        when {
            window.writing -> Unit
            window.ask != null -> window.ask = null
            else -> close()
        }
    }
    val actions = OwnerActions(
        canChange = page != null && window.running == null && idle && props.canChange(),
        load = {},
        review = { command, description ->
            if (command is Command.SelectMemoryProfile && page != null && window.page === page && page.live()) {
                window.ask = MemoryProfileAsk(command, description)
            }
        },
        // The unsent choice belongs to the page and ends with it.
        changed = {},
    )
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_memory_profile_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(if (window.writing) R.string.uia_notes_writing else R.string.uia_management_check))
                    return@Column
                }
                if (asked != null) {
                    Text(asked.description)
                    if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    return@Column
                }
                window.notice?.let { Text(stringResource(it)) }
                if (page != null) key(page) {
                    if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                    when (val result = page.reply.result) {
                        is Outcome.MemoryProfile -> MemoryProfileView(result, actions)
                        is Outcome.Sources -> OlderMemorySources(result)
                        else -> Text(stringResource(R.string.uia_management_unavailable))
                    }
                }
                OutlinedButton(enabled = props.idle(), onClick = { load(window) }) {
                    Text(stringResource(R.string.uia_memory_profile_reload))
                }
            }
        },
        confirmButton = {
            if (asked != null) TextButton(enabled = actions.canChange, onClick = { select(window, asked) }) {
                Text(stringResource(R.string.uia_notes_confirm))
            }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = ::dismiss) {
                Text(stringResource(if (asked != null) R.string.common_back else R.string.review_close))
            }
        },
    )
}

/** The device's selection, which an older server applies to every conversation. */
@Composable
private fun OlderMemorySources(result: Outcome.Sources) {
    Text(stringResource(R.string.uia_memory_profile_older))
    if (result.partial) Text(stringResource(R.string.memory_partial))
    result.sources.forEach { source ->
        val kind = stringResource(when {
            source.project -> R.string.memory_project
            source.shared -> R.string.memory_shared
            else -> R.string.memory_personal
        })
        val state = stringResource(if (source.online) R.string.memory_online else R.string.memory_offline)
        Text("${source.space} · $kind · $state")
        if (source.readPosition != null) Text(
            stringResource(R.string.uia_memory_profile_mark_read), style = MaterialTheme.typography.bodySmall,
        )
        if (source.selectedWrite) Text(
            stringResource(R.string.uia_memory_profile_mark_write), style = MaterialTheme.typography.bodySmall,
        )
    }
}

// ---- Ordinary chats on this phone ----

/** Raised after a stored change, so that every view of the chat reads it again. Main thread only. */
internal object LocalMemoryProfiles {
    var version by mutableIntStateOf(0)
        private set

    fun changed() {
        version++
    }
}

private sealed interface LocalMemoryPin {
    data object Loading : LocalMemoryPin
    data object Unreadable : LocalMemoryPin
    data class Known(val profile: MobileLocalMemoryProfile) : LocalMemoryPin
}

@Composable
private fun rememberLocalMemoryPin(sessionId: String): LocalMemoryPin {
    val context = LocalContext.current
    val version = LocalMemoryProfiles.version
    var pin by remember(sessionId) { mutableStateOf<LocalMemoryPin>(LocalMemoryPin.Loading) }
    LaunchedEffect(sessionId, version) {
        pin = try {
            LocalMemoryPin.Known(withContext(Dispatchers.IO) {
                UiaStore(context.filesDir.path).use { it.memoryProfileForSession(sessionId) }
            })
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            LocalMemoryPin.Unreadable
        }
    }
    return pin
}

@Composable
internal fun localMemoryProfileLabel(profile: MobileLocalMemoryProfile): String = stringResource(when (profile) {
    MobileLocalMemoryProfile.LOCAL_INDEPENDENT -> R.string.uia_memory_profile_local_head
    MobileLocalMemoryProfile.NO_MEMORY -> R.string.uia_memory_profile_head_none
})

/**
 * What a chat on this phone may use. [current] is null while the stored choice is not readable.
 * [onTemporary] is only for a chat that does not exist yet.
 */
@Composable
internal fun LocalMemoryProfileDialog(
    current: MobileLocalMemoryProfile?,
    target: DeviceMemoryTarget,
    enabled: Boolean,
    onChoose: (MobileLocalMemoryProfile) -> Unit,
    onTemporary: (() -> Unit)?,
    onDismiss: () -> Unit,
    @StringRes problem: Int? = null,
) {
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.uia_memory_profile_local_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (problem != null) StatusMessage(stringResource(problem), error = true)
                LocalMemoryOption(
                    R.string.uia_memory_profile_local_choice, R.string.uia_memory_profile_local_choice_detail,
                    selected = current == MobileLocalMemoryProfile.LOCAL_INDEPENDENT, enabled = enabled,
                ) { onChoose(MobileLocalMemoryProfile.LOCAL_INDEPENDENT) }
                LocalMemoryOption(
                    R.string.uia_memory_profile_choose_none, R.string.uia_memory_profile_local_none_detail,
                    selected = current == MobileLocalMemoryProfile.NO_MEMORY, enabled = enabled,
                ) { onChoose(MobileLocalMemoryProfile.NO_MEMORY) }
                if (onTemporary != null) {
                    OutlinedButton(enabled = enabled, onClick = onTemporary) {
                        Text(stringResource(R.string.temporary_chat_title))
                    }
                    Text(
                        stringResource(R.string.temporary_chat_entry_detail),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
                HorizontalDivider()
                Text(stringResource(R.string.uia_memory_profile_local_no_server))
                Text(stringResource(R.string.uia_memory_profile_local_runs))
                LocalMemoryDestination(target)
                Text(stringResource(R.string.uia_memory_profile_local_history))
                Text(stringResource(R.string.uia_memory_profile_local_no_capture))
            }
        },
        confirmButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.review_close)) } },
    )
}

@Composable
private fun LocalMemoryOption(
    @StringRes title: Int, @StringRes detail: Int, selected: Boolean, enabled: Boolean, onSelect: () -> Unit,
) {
    Row(
        Modifier.fillMaxWidth()
            .selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onSelect)
            .padding(vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
        horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        RadioButton(selected = selected, onClick = null, enabled = enabled)
        Column(Modifier.weight(1f)) {
            Text(stringResource(title), style = MaterialTheme.typography.bodyLarge)
            Text(stringResource(detail), style = MaterialTheme.typography.bodySmall)
        }
    }
}

/** Where the next message goes. Null for a destination means it is unknown, never "on this phone". */
@Composable
private fun LocalMemoryDestination(target: DeviceMemoryTarget) {
    var loading by remember(target) { mutableStateOf(true) }
    var destination by remember(target) { mutableStateOf<MobileDeviceMemoryDestination?>(null) }
    LaunchedEffect(target) {
        destination = try {
            DeviceMemoryNative.use {
                when (target) {
                    is DeviceMemoryTarget.NewChat -> it.destinationForNewChat(target.model, target.uiaId)
                    is DeviceMemoryTarget.Session -> it.destinationForSession(target.id)
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        loading = false
    }
    val place = destination
    when {
        loading -> Text(stringResource(R.string.device_memory_loading))
        place == null -> Text(stringResource(
            R.string.uia_memory_profile_model, stringResource(R.string.uia_memory_profile_unknown),
        ))
        place.onDevice -> Text(stringResource(R.string.uia_memory_profile_local_model, place.model))
        else -> {
            Text(stringResource(
                R.string.uia_memory_profile_local_model_remote, place.provider, place.model, place.origin,
            ))
            Text(stringResource(R.string.uia_memory_profile_local_remote_detail))
        }
    }
}

/** Shows and changes the profile of one stored chat on this phone. */
@Composable
internal fun LocalMemoryProfileBadge(sessionId: String, enabled: Boolean) {
    val context = LocalContext.current
    val jobs = rememberCoroutineScope()
    val pin = rememberLocalMemoryPin(sessionId)
    val profile = (pin as? LocalMemoryPin.Known)?.profile
    var open by remember(sessionId) { mutableStateOf(false) }
    var saving by remember(sessionId) { mutableStateOf(false) }
    var failed by remember(sessionId) { mutableStateOf(false) }
    IconButton(
        enabled = pin != LocalMemoryPin.Loading, onClick = { failed = false; open = true },
    ) {
        Icon(
            if (profile == MobileLocalMemoryProfile.NO_MEMORY) Icons.Outlined.BookmarkBorder else Icons.Outlined.Bookmarks,
            if (profile == null) stringResource(R.string.uia_memory_profile_unchecked) else localMemoryProfileLabel(profile),
        )
    }
    if (!open) return
    LocalMemoryProfileDialog(
        current = profile,
        target = DeviceMemoryTarget.Session(sessionId),
        enabled = enabled && !saving,
        onChoose = { choice ->
            if (!saving && choice != profile) {
                saving = true
                failed = false
                jobs.launch {
                    try {
                        withContext(Dispatchers.IO) {
                            UiaStore(context.filesDir.path).use { it.setSessionMemoryProfile(sessionId, choice) }
                        }
                        open = false
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: Exception) {
                        failed = true
                    } finally {
                        // Also after a failure: only the file says what applies now.
                        LocalMemoryProfiles.changed()
                        saving = false
                    }
                }
            }
        },
        onTemporary = null,
        onDismiss = { if (!saving) open = false },
        problem = when {
            failed -> R.string.uia_memory_profile_local_failed
            pin == LocalMemoryPin.Unreadable -> R.string.uia_memory_profile_local_unreadable
            else -> null
        },
    )
}

/**
 * Shows [content] only for a chat that may use memories of this phone. [onWithheld] drops memories
 * that are already picked, because the message could not be sent with them.
 */
@Composable
internal fun LocalSessionMemory(sessionId: String, onWithheld: () -> Unit = {}, content: @Composable () -> Unit) {
    val pin = rememberLocalMemoryPin(sessionId)
    val withheld = pin == LocalMemoryPin.Unreadable ||
        (pin as? LocalMemoryPin.Known)?.profile == MobileLocalMemoryProfile.NO_MEMORY
    val drop by rememberUpdatedState(onWithheld)
    LaunchedEffect(sessionId, withheld) { if (withheld) drop() }
    when (pin) {
        LocalMemoryPin.Loading -> Unit
        LocalMemoryPin.Unreadable ->
            StatusMessage(stringResource(R.string.uia_memory_profile_local_unreadable), error = true)
        is LocalMemoryPin.Known -> when (pin.profile) {
            MobileLocalMemoryProfile.LOCAL_INDEPENDENT -> content()
            MobileLocalMemoryProfile.NO_MEMORY -> Text(
                stringResource(R.string.uia_memory_profile_local_none_detail),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}
