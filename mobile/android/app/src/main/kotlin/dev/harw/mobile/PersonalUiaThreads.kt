package dev.harw.mobile

import android.os.SystemClock
import androidx.annotation.StringRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.util.IdentityHashMap
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.collectLatest
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.MobilePersonalUiaFunction
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileThreadChange as ThreadChange
import uniffi.harw_mobile_ffi.MobileThreadRefusal as ThreadRefusal
import uniffi.harw_mobile_ffi.MobileThreadRow as ThreadRow
import uniffi.harw_mobile_ffi.MobileThreadsCommand as ThreadsCommand
import uniffi.harw_mobile_ffi.MobileThreadsPage
import uniffi.harw_mobile_ffi.MobileThreadsResult as ThreadsResult
import uniffi.harw_mobile_ffi.MobileThreadsReview

private const val ThreadSearchMillis = 20_000L
private const val DraftSaveMillis = 600L

/** A named conversation. Null in its place always means the main conversation. */
internal class PersonalUiaThread(
    val id: String,
    val name: String?,
    /** Only for the conversation of a project. Null while its state is unknown. */
    val project: PersonalUiaProject? = null,
    /** The conversation shown before a project. Null is the main one. */
    val back: PersonalUiaThread? = null,
)

private val ProjectThread = Regex("project-[0-9a-f]{64}")

/** The conversation of a project with its own memory. A receipt knows only this ID. */
internal fun isPersonalUiaProjectThread(id: String?): Boolean = id != null && ProjectThread.matches(id)

/** What one visit shows. */
internal class PersonalUiaThreads {
    var current by mutableStateOf<PersonalUiaThread?>(null)
    /** The first conversation of this visit was decided. */
    var resolved by mutableStateOf(false)
    var resolving by mutableStateOf(false)
    /** Null while unknown. */
    var supported by mutableStateOf<Boolean?>(null)
    var notice by mutableStateOf<Int?>(null)
}

/** The conversation to open first. [supported] is null while nothing is known about the server. */
internal class PersonalUiaThreadChoice(
    val thread: PersonalUiaThread?,
    @StringRes val notice: Int? = null,
    val supported: Boolean? = null,
)

/** By entry slot. A pause or an older server never costs a second read of the list. */
internal class PersonalUiaThreadMemory {
    private val chosen = IdentityHashMap<Any, PersonalUiaThreadChoice>()
    private val unsupported = IdentityHashMap<Any, Boolean>()
    private val interrupted = IdentityHashMap<Any, Boolean>()
    private val projects = IdentityHashMap<Any, Boolean>()
    private val unclearStarts = IdentityHashMap<Any, Boolean>()

    fun choice(slot: Any): PersonalUiaThreadChoice? = chosen[slot]
    fun store(slot: Any, thread: PersonalUiaThread?) { chosen[slot] = PersonalUiaThreadChoice(thread) }
    fun unsupported(slot: Any): Boolean = slot in unsupported
    fun refuse(slot: Any) { unsupported[slot] = true }

    /** The app was left while a change had no answer yet. */
    fun interrupt(slot: Any) { interrupted[slot] = true }
    fun takeInterrupted(slot: Any): Boolean = interrupted.remove(slot) == true

    /** Whether the host offers projects. Null until it answered a list. */
    fun projects(slot: Any): Boolean? = projects[slot]
    fun storeProjects(slot: Any, supported: Boolean) { projects[slot] = supported }

    /** Whether an empty memory was started without a clear answer. It stays until the owner sees a new list. */
    fun startUnclear(slot: Any): Boolean = slot in unclearStarts
    fun storeUnclearStart(slot: Any) { unclearStarts[slot] = true }
    fun clearUnclearStart(slot: Any) { unclearStarts.remove(slot) }
}

/**
 * The conversation of an open message goes before the last selection of this device.
 * Null while a later page can still hold it.
 */
internal fun personalUiaThreadChoice(
    rows: List<ThreadRow>, active: String?, more: Boolean, receiptThread: String?,
): PersonalUiaThreadChoice? {
    val target = receiptThread ?: active ?: return PersonalUiaThreadChoice(null, supported = true)
    val row = rows.firstOrNull { it.thread == target }
    return when {
        row != null && (receiptThread != null || !row.archived) ->
            PersonalUiaThreadChoice(PersonalUiaThread(target, row.name), supported = true)
        row == null && more -> null
        receiptThread != null -> PersonalUiaThreadChoice(PersonalUiaThread(target, null), supported = true)
        else -> PersonalUiaThreadChoice(null, R.string.uia_threads_last_unknown, supported = true)
    }
}

/** Reads at most the names of the conversations. It opens and changes nothing. */
internal suspend fun resolvePersonalUiaThread(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, receiptThread: String?, memory: PersonalUiaThreadMemory,
): PersonalUiaThreadChoice {
    val offered = access.offeredFunctions()
    val projects = MobilePersonalUiaFunction.PROJECTS in offered
    memory.choice(entry.slot)?.let { if (projects || !isPersonalUiaProjectThread(it.thread?.id)) return it }
    // The list of conversations never names a project.
    receiptThread?.takeIf { projects && isPersonalUiaProjectThread(it) }?.let { id ->
        val thread = PersonalUiaThread(id, null)
        memory.store(entry.slot, thread)
        return PersonalUiaThreadChoice(thread)
    }
    if (memory.unsupported(entry.slot) || MobilePersonalUiaFunction.THREADS !in offered) {
        return PersonalUiaThreadChoice(null, supported = false)
    }
    val choice = withTimeoutOrNull(ThreadSearchMillis) { findPersonalUiaThread(access, entry, receiptThread) }
        // The conversation of an open message is known even without the list.
        ?: receiptThread?.let { PersonalUiaThreadChoice(PersonalUiaThread(it, null)) }
        ?: PersonalUiaThreadChoice(null, R.string.uia_threads_last_unknown)
    if (choice.supported == false) memory.refuse(entry.slot)
    else if (choice.notice == null) memory.store(entry.slot, choice.thread)
    return choice
}

private suspend fun findPersonalUiaThread(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, receiptThread: String?,
): PersonalUiaThreadChoice? {
    var command: ThreadsCommand = ThreadsCommand.Load(archived = false)
    var review: MobileThreadsReview? = null
    try {
        while (true) {
            val page = access.threads(entry, command, review) ?: return null
            // Other panels share this connection. A read may be repeated.
            if (page.status == Status.BUSY) {
                page.review?.close()
                delay(500)
                continue
            }
            review?.close()
            review = page.review
            if (page.status == Status.UNSUPPORTED) return PersonalUiaThreadChoice(null, supported = false)
            val view = page.result as? ThreadsResult.View ?: return null
            personalUiaThreadChoice(view.rows, view.active, view.more && page.review != null, receiptThread)
                ?.let { return it }
            command = ThreadsCommand.More
        }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        return null
    } finally {
        review?.close()
    }
}

/** Moves only the pointer of this device, so the same choice may be sent again. */
internal suspend fun rememberPersonalUiaThread(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, thread: String?, wanted: () -> Boolean,
): Boolean {
    for (attempt in 0 until 3) {
        if (attempt > 0) delay(1_000)
        // Another choice has replaced this one.
        if (!wanted()) return true
        val status = try {
            access.rememberThread(entry, thread)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            Status.UNAVAILABLE
        }
        if (status != Status.BUSY) return status == Status.APPLIED
    }
    return false
}

/** Storage keys. The one of the main conversation is older than the named ones and must not change. */
internal fun personalUiaThreadFollowUps(instanceId: String, thread: String?): String =
    personalFollowUps(instanceId) + thread?.let { ":thread:$it" }.orEmpty()

internal fun personalUiaThreadDraft(instanceId: String, thread: String?): String =
    personalUiaThreadFollowUps(instanceId, thread) + ":draft"

/**
 * The unsent text of a conversation. Null means unknown and leaves the saved text as it is.
 * [held] is a text on its way to another page or to the server.
 */
internal fun personalUiaDraftText(
    settled: Boolean, held: Boolean, field: String?, followUp: String, replying: Boolean,
): String? = when {
    !settled || held -> null
    field != null -> joinPersonalUiaDrafts(field, followUp) ?: field
    replying -> followUp
    else -> null
}

// One for all drafts: a new object of the same conversation reads only after the last save of the old one.
private val SavedDraftLock = Mutex()

/** The unsent text of one conversation in the protected store of the next messages. */
internal class PersonalUiaSavedDraft(private val storage: AssistantFollowUpStorage?) {
    private var loaded = false
    private var pending: String? = null
    // Null while the content of the file is not certain.
    private var stored: String? = null

    /** The saved text was handed over, so an empty field is really empty. */
    val settled: Boolean get() = loaded && pending == null

    suspend fun load() {
        SavedDraftLock.withLock {
            if (loaded) return
            pending = storage?.load()?.items?.singleOrNull()?.text
            stored = pending
            loaded = true
        }
    }

    /** Once, and only for the field of a new page. */
    fun take(): String? = pending.also { pending = null }

    /** A blank text removes the file. */
    suspend fun save(text: String) {
        SavedDraftLock.withLock {
            if (storage == null || text == stored) return
            stored = null
            val done = if (text.isBlank()) {
                storage.clear()
                true
            } else {
                storage.save(
                    FollowUpQueue(listOf(FollowUp(UUID.randomUUID().toString(), text, state = FollowUpState.Paused))),
                )
            }
            stored = text.takeIf { done }
        }
    }

    suspend fun clear() = save("")

    /** Starts at once, also while [scope] is ending. */
    fun flush(scope: CoroutineScope, text: String?) {
        if (text == null) return
        scope.launch(start = CoroutineStart.UNDISPATCHED) { withContext(NonCancellable) { save(text) } }
    }
}

@Composable
internal fun PersonalUiaSavedDraftEffect(saved: PersonalUiaSavedDraft, text: () -> String?) {
    LaunchedEffect(saved) {
        snapshotFlow(text).collectLatest { shown ->
            if (shown == null) return@collectLatest
            delay(DraftSaveMillis)
            // The text can have left the field since.
            text()?.let { saved.save(it) }
        }
    }
}

@Composable
internal fun personalUiaThreadTitle(assistant: String, thread: PersonalUiaThread?): String =
    if (thread == null) assistant else stringResource(
        R.string.uia_threads_header, assistant, thread.name ?: stringResource(
            if (isPersonalUiaProjectThread(thread.id)) R.string.uia_projects_unnamed else R.string.uia_threads_unnamed,
        ),
    )

@Composable
internal fun PersonalUiaThreadNote() {
    Text(stringResource(R.string.uia_threads_note), style = MaterialTheme.typography.bodySmall)
}

@StringRes
private fun ThreadRefusal.label(): Int = when (this) {
    ThreadRefusal.TOO_MANY -> R.string.uia_threads_too_many
    ThreadRefusal.UNKNOWN -> R.string.uia_threads_missing
    ThreadRefusal.ARCHIVED -> R.string.uia_threads_is_archived
    ThreadRefusal.NAME -> R.string.uia_threads_bad_name
}

@Composable
private fun ThreadRow.title(): String =
    if (thread == null) stringResource(R.string.uia_threads_main)
    else name ?: stringResource(R.string.uia_threads_unnamed)

/** All rows loaded so far, with the time before the last read. It owns the review of the next step. */
private class ThreadsList(
    val reply: MobileThreadsPage, val view: ThreadsResult.View, private val started: Long,
) {
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun live() = remaining() > 0L
}

private sealed interface ThreadsForm {
    data object New : ThreadsForm
    class Rename(val index: Int) : ThreadsForm
    class Archive(val index: Int, val row: ThreadRow) : ThreadsForm
}

/** A change without an answer. Only the identical request may follow. */
private class ThreadsAttempt(val change: ThreadChange, val review: MobileThreadsReview)

private class ThreadsWindow {
    var list by mutableStateOf<ThreadsList?>(null)
    var attempt by mutableStateOf<ThreadsAttempt?>(null)
    var form by mutableStateOf<ThreadsForm?>(null)
    var name by mutableStateOf("")
    var archived by mutableStateOf(false)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var notice by mutableStateOf<Int?>(null)

    fun dropList() {
        list?.reply?.review?.close()
        list = null
        // The others name a row of this list.
        if (form != ThreadsForm.New) form = null
    }

    fun dropAttempt() {
        attempt?.review?.close()
        attempt = null
    }
}

/** Shows, names and archives conversations and switches between them. Nothing here is repeated by itself. */
@Composable
internal fun PersonalUiaThreadsPanel(
    access: PersonalUiaAccess,
    entry: PersonalUiaEntry,
    threads: PersonalUiaThreads,
    memory: PersonalUiaThreadMemory,
    idle: () -> Boolean,
    current: () -> Boolean,
    canSwitch: () -> Boolean,
    onProtect: () -> Unit,
    onRetire: (Int) -> Unit,
    onOpen: (PersonalUiaThread?) -> Unit,
) {
    val nowIdle by rememberUpdatedState(idle)
    val nowCurrent by rememberUpdatedState(current)
    val maySwitch by rememberUpdatedState(canSwitch)
    val protect by rememberUpdatedState(onProtect)
    val retire by rememberUpdatedState(onRetire)
    val open by rememberUpdatedState(onOpen)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<ThreadsWindow?>(null) }
    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.dropList()
        window.dropAttempt()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        fun leave() {
            if (active?.let { it.writing || it.attempt != null } == true) memory.interrupt(entry.slot)
            close()
        }
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) leave() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            leave()
        }
    }

    fun rename(thread: PersonalUiaThread) {
        threads.current = thread
        memory.store(entry.slot, thread)
    }

    fun step(window: ThreadsWindow, work: suspend () -> Unit) {
        if (active !== window || window.running != null || !nowCurrent() || !nowIdle()) return
        window.notice = null
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                work()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) {
                    window.notice = if (window.writing) R.string.uia_threads_unconfirmed
                    else R.string.uia_management_unavailable
                }
            } finally {
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    suspend fun read(window: ThreadsWindow, command: ThreadsCommand, from: ThreadsList?) {
        val started = SystemClock.elapsedRealtime()
        var unused: MobileThreadsPage? = null
        try {
            val reply = access.threads(entry, command, from?.reply?.review)
            unused = reply
            currentCoroutineContext().ensureActive()
            if (active !== window || !nowCurrent()) return
            when (val status = reply?.status ?: Status.UNAVAILABLE) {
                Status.READY -> {
                    val view = reply?.result as? ThreadsResult.View
                    window.dropList()
                    if (reply == null || view == null) {
                        window.notice = if (reply?.result == ThreadsResult.Changed) R.string.uia_threads_changed
                        else R.string.uia_management_unavailable
                        return
                    }
                    val list = ThreadsList(reply, view, started)
                    if (!list.live()) {
                        window.notice = R.string.uia_threads_expired
                        return
                    }
                    window.list = list
                    unused = null
                    threads.supported = true
                    val shown = threads.current ?: return
                    val name = view.rows.firstOrNull { it.thread == shown.id }?.name
                    if (name != null && name != shown.name) rename(PersonalUiaThread(shown.id, name))
                }
                Status.UNSUPPORTED -> {
                    // An older server. Nothing new appears for it.
                    threads.supported = false
                    memory.refuse(entry.slot)
                    close()
                }
                Status.REVOKED, Status.REFRESH_REQUIRED -> if (from == null) {
                    close()
                    retire(managementNotice(status, null))
                } else {
                    window.dropList()
                    window.notice = R.string.uia_threads_expired
                }
                else -> window.notice = managementNotice(status, null)
            }
        } finally {
            unused?.review?.close()
        }
    }

    fun load(window: ThreadsWindow) = step(window) {
        window.dropList()
        read(window, ThreadsCommand.Load(window.archived), null)
    }

    fun more(window: ThreadsWindow) {
        val list = window.list?.takeIf { it.live() && it.view.more } ?: return
        step(window) { read(window, ThreadsCommand.More, list) }
    }

    suspend fun applied(window: ThreadsWindow, change: ThreadChange, row: ThreadRow) {
        window.form = null
        window.name = ""
        val thread = row.thread?.let { PersonalUiaThread(it, row.name) }
        val shown = thread != null && threads.current?.id == thread.id
        val created = change is ThreadChange.Create && thread != null && !row.archived
        val leaves = shown && row.archived
        if ((created || leaves) && maySwitch()) {
            close()
            open(thread.takeIf { created })
            return
        }
        if (shown && thread != null) rename(thread)
        read(window, ThreadsCommand.Load(window.archived), null)
        if ((created || leaves) && window.notice == null) window.notice = R.string.uia_threads_busy
    }

    /** An answer that leaves nothing open. */
    suspend fun settle(window: ThreadsWindow, change: ThreadChange, reply: MobileThreadsPage?, sent: Boolean) {
        val unread = if (sent) R.string.uia_threads_unconfirmed else R.string.uia_management_unavailable
        fun ended(@StringRes notice: Int) {
            window.form = null
            window.dropList()
            window.notice = notice
        }
        if (reply == null) {
            ended(unread)
            return
        }
        when (val status = reply.status) {
            Status.UNCONFIRMED, Status.APPLIED -> ended(unread)
            Status.READY -> when (val result = reply.result) {
                is ThreadsResult.Applied -> applied(window, change, result.row)
                is ThreadsResult.Refused -> when (result.reason) {
                    // The typed name stays for a correction.
                    ThreadRefusal.NAME -> window.notice = result.reason.label()
                    ThreadRefusal.TOO_MANY -> {
                        window.form = null
                        window.notice = result.reason.label()
                    }
                    ThreadRefusal.UNKNOWN, ThreadRefusal.ARCHIVED -> ended(result.reason.label())
                }
                ThreadsResult.Changed -> ended(R.string.uia_threads_changed)
                ThreadsResult.Protected -> ended(R.string.uia_threads_read_only)
                is ThreadsResult.View, ThreadsResult.Review, null -> ended(unread)
            }
            // These came before any effect.
            Status.REFRESH_REQUIRED -> ended(R.string.uia_threads_expired)
            else -> window.notice = managementNotice(status, null)
        }
    }

    suspend fun send(window: ThreadsWindow, change: ThreadChange, command: ThreadsCommand, review: MobileThreadsReview) {
        window.writing = true
        var unused: MobileThreadsPage? = null
        try {
            val reply = access.threads(entry, command, review)
            unused = reply
            currentCoroutineContext().ensureActive()
            if (active !== window) return
            window.writing = false
            window.dropAttempt()
            val again = reply?.review
            if (reply?.status == Status.UNCONFIRMED && again != null) {
                window.form = null
                window.dropList()
                window.attempt = ThreadsAttempt(change, again)
                window.notice = R.string.uia_threads_unconfirmed
                unused = null
            } else {
                settle(window, change, reply, sent = true)
            }
        } finally {
            unused?.review?.close()
        }
    }

    // The button after typing or the question is the confirmation, so the preview is confirmed at once.
    fun change(window: ThreadsWindow, change: ThreadChange) {
        val list = window.list?.takeIf { it.live() && it.view.writable } ?: return
        if (window.attempt != null) return
        step(window) {
            var preview: MobileThreadsPage? = null
            try {
                preview = access.threads(entry, ThreadsCommand.Preview(change), list.reply.review)
                currentCoroutineContext().ensureActive()
                if (active !== window || !nowCurrent()) return@step
                val review = preview?.review
                if (review != null && preview?.result == ThreadsResult.Review) {
                    send(window, change, ThreadsCommand.Confirm, review)
                } else {
                    settle(window, change, preview, sent = false)
                }
            } finally {
                preview?.review?.close()
            }
        }
    }

    fun retry(window: ThreadsWindow) {
        val attempt = window.attempt ?: return
        step(window) { send(window, attempt.change, ThreadsCommand.Retry, attempt.review) }
    }

    if (threads.supported == false || memory.unsupported(entry.slot) ||
        MobilePersonalUiaFunction.THREADS !in access.offeredFunctions()
    ) return
    OutlinedButton(enabled = idle() && active == null, onClick = {
        if (nowIdle() && nowCurrent() && active == null) {
            protect()
            val window = ThreadsWindow()
            active = window
            load(window)
        }
    }) { Text(stringResource(R.string.uia_threads_title)) }
    val window = active ?: return
    if (!current()) return
    val list = window.list
    LaunchedEffect(window, list) {
        while (list != null && window.list === list) {
            val remaining = list.remaining()
            // A step in progress reports the end of the list itself.
            if (remaining == 0L && window.running == null) {
                window.dropList()
                window.notice = R.string.uia_threads_expired
                break
            }
            delay(remaining.coerceIn(100L, 1_000L))
        }
    }
    fun dismiss() {
        if (!window.writing) close()
    }
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        AlertDialog(
            onDismissRequest = ::dismiss,
            properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
            title = { Text(stringResource(R.string.uia_threads_title)) },
            text = {
                // The dialog installs its own registry. No typed name may reach it.
                CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                    Column(
                        Modifier.verticalScroll(rememberScrollState()),
                        verticalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        if (window.running != null) {
                            Text(stringResource(
                                if (window.writing) R.string.uia_notes_writing else R.string.uia_management_check,
                            ))
                            return@Column
                        }
                        window.notice?.let { Text(stringResource(it)) }
                        if (window.attempt != null) {
                            OutlinedButton(enabled = idle(), onClick = { retry(window) }) {
                                Text(stringResource(R.string.uia_threads_retry))
                            }
                            return@Column
                        }
                        if (list == null) {
                            OutlinedButton(enabled = idle(), onClick = { load(window) }) {
                                Text(stringResource(R.string.uia_threads_reload))
                            }
                            return@Column
                        }
                        when (val form = window.form) {
                            null -> ThreadsListView(
                                window, list.view, threads.current?.id, idle(), canSwitch(),
                                onArchived = {
                                    window.archived = it
                                    load(window)
                                },
                                onMore = { more(window) },
                                onOpen = { row ->
                                    if (maySwitch() && nowCurrent() && list.live()) {
                                        val thread = row.thread?.let { PersonalUiaThread(it, row.name) }
                                        close()
                                        open(thread)
                                    }
                                },
                                onRestore = { change(window, ThreadChange.SetArchived(it.toUInt(), false)) },
                            )
                            ThreadsForm.New -> ThreadNameForm(window, R.string.uia_threads_create, idle()) {
                                change(window, ThreadChange.Create(it))
                            }
                            is ThreadsForm.Rename -> ThreadNameForm(window, R.string.common_save, idle()) {
                                change(window, ThreadChange.Rename(form.index.toUInt(), it))
                            }
                            is ThreadsForm.Archive -> {
                                Text(stringResource(R.string.uia_threads_archive_confirm, form.row.title()))
                                Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                    TextButton(enabled = idle(), onClick = {
                                        change(window, ThreadChange.SetArchived(form.index.toUInt(), true))
                                    }) { Text(stringResource(R.string.uia_threads_archive)) }
                                    TextButton(onClick = { window.form = null }) {
                                        Text(stringResource(R.string.common_cancel))
                                    }
                                }
                            }
                        }
                    }
                }
            },
            confirmButton = {
                TextButton(enabled = !window.writing, onClick = ::dismiss) { Text(stringResource(R.string.review_close)) }
            },
        )
    }
}

@Composable
private fun ThreadNameForm(window: ThreadsWindow, @StringRes action: Int, enabled: Boolean, onSend: (String) -> Unit) {
    OutlinedTextField(
        value = window.name,
        onValueChange = { window.name = it },
        label = { Text(stringResource(R.string.uia_threads_name)) },
        singleLine = true,
        modifier = Modifier.fillMaxWidth(),
    )
    Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        TextButton(enabled = enabled && window.name.isNotBlank(), onClick = { onSend(window.name.trim()) }) {
            Text(stringResource(action))
        }
        TextButton(onClick = {
            window.form = null
            window.name = ""
            window.notice = null
        }) { Text(stringResource(R.string.common_back)) }
    }
}

@Composable
private fun ThreadsListView(
    window: ThreadsWindow,
    view: ThreadsResult.View,
    shown: String?,
    enabled: Boolean,
    canSwitch: Boolean,
    onArchived: (Boolean) -> Unit,
    onMore: () -> Unit,
    onOpen: (ThreadRow) -> Unit,
    onRestore: (Int) -> Unit,
) {
    fun edit(form: ThreadsForm, name: String = "") {
        window.notice = null
        window.name = name
        window.form = form
    }
    if (!view.writable) Text(stringResource(R.string.uia_threads_read_only))
    else {
        if (!canSwitch) Text(stringResource(R.string.uia_threads_busy))
        OutlinedButton(enabled = enabled, onClick = { edit(ThreadsForm.New) }) {
            Text(stringResource(R.string.uia_threads_new))
        }
    }
    Row(
        Modifier.fillMaxWidth().toggleable(
            window.archived, enabled = enabled, role = Role.Switch, onValueChange = onArchived,
        ),
        horizontalArrangement = Arrangement.spacedBy(8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Text(stringResource(R.string.uia_threads_show_archived), Modifier.weight(1f))
        Switch(checked = window.archived, onCheckedChange = null, enabled = enabled)
    }
    view.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        val here = row.thread == shown
        val opens = view.writable && !row.archived && !here
        Column(
            Modifier.fillMaxWidth().then(
                if (opens) Modifier.clickable(
                    enabled = canSwitch, onClickLabel = stringResource(R.string.uia_threads_open), role = Role.Button,
                ) { onOpen(row) } else Modifier,
            ),
        ) {
            Text(
                row.title(),
                color = if (opens && canSwitch) MaterialTheme.colorScheme.primary else MaterialTheme.colorScheme.onSurface,
                style = MaterialTheme.typography.titleSmall,
            )
            if (here) Text(stringResource(R.string.uia_threads_current), style = MaterialTheme.typography.labelMedium)
            if (row.archived) {
                Text(stringResource(R.string.uia_threads_archived), style = MaterialTheme.typography.labelMedium)
            }
            // An unknown time is left out.
            row.createdAt?.let {
                Text(
                    stringResource(R.string.uia_threads_created, personalUiaTimestamp(it)),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
        if (view.writable && row.thread != null) Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (row.archived) {
                TextButton(enabled = enabled, onClick = { onRestore(index) }) {
                    Text(stringResource(R.string.uia_threads_restore))
                }
            } else {
                TextButton(enabled = enabled, onClick = { edit(ThreadsForm.Rename(index), row.name.orEmpty()) }) {
                    Text(stringResource(R.string.uia_threads_rename))
                }
                TextButton(enabled = enabled, onClick = { edit(ThreadsForm.Archive(index, row)) }) {
                    Text(stringResource(R.string.uia_threads_archive))
                }
            }
        }
    }
    if (view.more) OutlinedButton(enabled = enabled, onClick = onMore) {
        Text(stringResource(R.string.uia_threads_more))
    }
}
