package dev.harw.mobile

import android.app.NotificationManager
import android.content.Intent
import android.provider.Settings
import android.text.format.DateFormat
import androidx.annotation.StringRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Bookmarks
import androidx.compose.material.icons.outlined.EventNote
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.DatePicker
import androidx.compose.material3.DatePickerDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.TimePicker
import androidx.compose.material3.rememberDatePickerState
import androidx.compose.material3.rememberTimePickerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import java.time.Instant
import java.time.ZoneId
import java.time.ZoneOffset
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.util.UUID
import java.util.concurrent.atomic.AtomicReference
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext

// The same limits as the encrypted book, which checks them again.
internal const val MaxBookEntries = 128
private const val MaxBookReminders = 64
private const val MaxBookBytes = 64 * 1024
private const val BookHeaderBytes = 14
private const val BookEntryBytes = 35
internal const val MaxLocalUiaEntryBytes = 4096
internal const val MaxLocalUiaMemoryBytes = 8 * 1024

/** An answer may be taken over whole and is shortened by the user before saving. */
internal const val MaxLocalUiaDraftChars = 16 * 1024

/** Strict UTF-8 length. Null for text that has no UTF-8 form. */
internal fun localUiaBookBytes(text: String): Int? = try {
    text.encodeToByteArray(throwOnInvalidSequence = true).size
} catch (_: CharacterCodingException) {
    null
}

internal fun localUiaMemoryBytes(entries: List<LocalUiaBookEntry>): Int =
    entries.filter { it.kind == LocalUiaBookKind.Memory }.sumOf { it.text.encodeToByteArray().size }

internal fun localUiaBookFits(entries: List<LocalUiaBookEntry>): Boolean {
    if (entries.size > MaxBookEntries) return false
    val ids = mutableSetOf<String>()
    var size = BookHeaderBytes
    var reminders = 0
    for (entry in entries) {
        val bytes = localUiaBookBytes(entry.text) ?: return false
        if (entry.text.isBlank() || bytes > MaxLocalUiaEntryBytes) return false
        if (!isLocalUiaBookEntryId(entry.id) || !ids.add(entry.id)) return false
        entry.remindAtMs?.let { time ->
            if (entry.kind != LocalUiaBookKind.Note || time <= 0L) return false
            reminders += 1
        }
        size += BookEntryBytes + bytes
    }
    return reminders <= MaxBookReminders && size <= MaxBookBytes &&
        localUiaMemoryBytes(entries) <= MaxLocalUiaMemoryBytes
}

/** The date picker answers with UTC midnight of the chosen calendar day. */
internal fun localUiaReminderTime(dateUtcMs: Long, hour: Int, minute: Int, zone: ZoneId): Long =
    Instant.ofEpochMilli(dateUtcMs).atZone(ZoneOffset.UTC).toLocalDate()
        .atTime(hour, minute).atZone(zone).toInstant().toEpochMilli()

/** Private text. Deliberately not a data class, so debug output never includes it. */
internal class LocalUiaBookDraft(
    val id: String,
    val kind: LocalUiaBookKind,
    val text: String,
    val createdAtMs: Long,
    val remindAtMs: Long?,
    val existing: Boolean,
) {
    fun next(text: String = this.text, remindAtMs: Long? = this.remindAtMs) =
        LocalUiaBookDraft(id, kind, text, createdAtMs, remindAtMs, existing)

    /** All other entries stay as they are and in their order. */
    fun placedIn(entries: List<LocalUiaBookEntry>): List<LocalUiaBookEntry> {
        val entry = LocalUiaBookEntry(id, kind, text.trim(), createdAtMs, remindAtMs)
        return if (entries.any { it.id == id }) entries.map { if (it.id == id) entry else it } else entries + entry
    }

    fun isSavedIn(entries: List<LocalUiaBookEntry>): Boolean = entries.any {
        it.id == id && it.kind == kind && it.text == text.trim() && it.remindAtMs == remindAtMs
    }
}

internal enum class LocalUiaBookIssue { Changed, Limit, Locked, Unavailable }

/** Private text. Deliberately not a data class, so debug output never includes it. */
internal class LocalUiaBookView(
    val book: LocalUiaBookResult.Book? = null,
    val draft: LocalUiaBookDraft? = null,
    val issue: LocalUiaBookIssue? = null,
    val busy: Boolean = false,
    /** The outcome of the last write is unknown. Nothing is written before a new read. */
    val needsRead: Boolean = false,
    /** Entries whose reminder has no job and is only shown in the room. */
    val roomOnly: Set<String> = emptySet(),
    /** Another write changed the book under the open draft. Holds until the draft is closed. */
    val conflict: Boolean = false,
) {
    val entries: List<LocalUiaBookEntry> get() = book?.entries.orEmpty()
    val writable: Boolean get() = book != null && !busy && !needsRead

    fun saved(draft: LocalUiaBookDraft): LocalUiaBookEntry? = entries.firstOrNull { it.id == draft.id }

    /** True if closing the draft would lose something the user entered. */
    val draftChanged: Boolean
        get() {
            val open = draft ?: return false
            return if (open.existing) !open.isSavedIn(entries) else open.text.isNotBlank() || open.remindAtMs != null
        }

    fun next(
        book: LocalUiaBookResult.Book? = this.book,
        draft: LocalUiaBookDraft? = this.draft,
        issue: LocalUiaBookIssue? = this.issue,
        busy: Boolean = this.busy,
        needsRead: Boolean = this.needsRead,
        roomOnly: Set<String> = this.roomOnly,
        conflict: Boolean = this.conflict,
    ) = LocalUiaBookView(book, draft, issue, busy, needsRead, roomOnly, conflict)
}

/** One visible editing state of the book. Main thread only. Every write is one
 * explicit user action against the revision that was read, and is never repeated. */
internal class LocalUiaBookEditor(
    private val port: () -> LocalUiaBookPort,
    private val newId: () -> String,
    private val clock: () -> Long,
    private val onBook: suspend (List<LocalUiaBookEntry>) -> Set<String>,
) {
    private val mutable = MutableStateFlow(LocalUiaBookView())
    val view: StateFlow<LocalUiaBookView> = mutable.asStateFlow()

    private inline fun change(transform: (LocalUiaBookView) -> LocalUiaBookView) {
        mutable.value = transform(mutable.value)
    }

    suspend fun load() {
        if (mutable.value.busy) return
        working { read(conflict = false) }
    }

    fun begin(kind: LocalUiaBookKind, text: String = "") {
        val now = mutable.value
        if (now.book == null || now.draft != null || now.busy || text.length > MaxLocalUiaDraftChars) return
        open(LocalUiaBookDraft(newId(), kind, text, clock(), null, existing = false))
    }

    fun edit(entry: LocalUiaBookEntry) {
        val now = mutable.value
        if (now.draft != null || now.busy) return
        val saved = now.entries.firstOrNull { it.id == entry.id } ?: return
        open(LocalUiaBookDraft(saved.id, saved.kind, saved.text, saved.createdAtMs, saved.remindAtMs, existing = true))
    }

    private fun open(draft: LocalUiaBookDraft) =
        change { it.next(draft = draft, issue = it.issue.takeIf { _ -> it.needsRead }, conflict = false) }

    /** A change beyond the limit is refused as a whole, never shortened. */
    fun type(text: String) {
        if (text.length > MaxLocalUiaDraftChars) return
        revise { it.next(text = text) }
    }

    fun remind(at: Long?) = revise { if (it.kind == LocalUiaBookKind.Note) it.next(remindAtMs = at) else it }

    private inline fun revise(transform: (LocalUiaBookDraft) -> LocalUiaBookDraft) {
        val now = mutable.value
        val draft = now.draft ?: return
        if (now.busy) return
        mutable.value = now.next(
            draft = transform(draft),
            issue = now.issue.takeIf { it != LocalUiaBookIssue.Limit },
        )
    }

    fun discard() {
        if (mutable.value.busy) return
        change { it.next(draft = null, issue = it.issue.takeIf { _ -> it.needsRead }, conflict = false) }
    }

    suspend fun save() {
        val now = mutable.value
        val book = now.book ?: return
        val draft = now.draft ?: return
        if (!now.writable) return
        val entries = draft.placedIn(book.entries)
        if (!localUiaBookFits(entries)) {
            change { it.next(issue = LocalUiaBookIssue.Limit) }
            return
        }
        replace(book, entries)
    }

    /** True only if the book confirms the change. */
    suspend fun delete(id: String): Boolean {
        val now = mutable.value
        val book = now.book ?: return false
        if (!now.writable || now.draft != null || book.entries.none { it.id == id }) return false
        return replace(book, book.entries.filter { it.id != id })
    }

    /** Clears exactly the reminder the user saw. A changed one stays. */
    suspend fun done(id: String, remindAtMs: Long): Boolean {
        val now = mutable.value
        val book = now.book ?: return false
        if (!now.writable || now.draft != null) return false
        if (book.entries.none { it.id == id && it.remindAtMs == remindAtMs }) return false
        return replace(
            book,
            book.entries.map {
                if (it.id == id) LocalUiaBookEntry(it.id, it.kind, it.text, it.createdAtMs, null) else it
            },
        )
    }

    /** One explicit selection, committed atomically to the exact book that was reviewed. */
    suspend fun addReviewed(
        book: LocalUiaBookResult.Book, expected: LocalUiaBookPort, texts: List<String>,
    ): Boolean {
        val now = mutable.value
        if (now.book !== book || port() !== expected || !now.writable || now.draft != null || texts.isEmpty()) return false
        val keys = book.entries.filter { it.kind == LocalUiaBookKind.Memory }.map { memoryKey(it.text) }.toMutableSet()
        if (texts.any { !keys.add(memoryKey(it)) }) return false
        val entries = book.entries + texts.map {
            LocalUiaBookEntry(newId(), LocalUiaBookKind.Memory, it, clock(), null)
        }
        if (!localUiaBookFits(entries)) {
            change { it.next(issue = LocalUiaBookIssue.Limit) }
            return false
        }
        if (replace(book, entries, expected)) return true

        // A lost reply can follow a successful replacement. Read once from the same
        // port and verify the exact entries (including our fresh ids). Never write twice.
        val failed = mutable.value
        if (!failed.needsRead || failed.book !== book || port() !== expected) return false
        load()
        val readBack = mutable.value
        return port() === expected && readBack.writable && readBack.book?.revision != book.revision &&
            readBack.entries == entries
    }

    private suspend fun replace(
        book: LocalUiaBookResult.Book, entries: List<LocalUiaBookEntry>, target: LocalUiaBookPort = port(),
    ): Boolean = working {
        // Leaving the room between saving and scheduling would lose the reminder job.
        val result = withContext(NonCancellable) {
            attempt { target.replace(book.revision, entries) }.also { answer ->
                if (answer is LocalUiaBookResult.Book) {
                    change { it.next(book = answer, draft = null, issue = null, needsRead = false, conflict = false) }
                    settle(answer.entries)
                }
            }
        }
        when (result) {
            is LocalUiaBookResult.Book -> Unit
            LocalUiaBookResult.Limit -> change { it.next(issue = LocalUiaBookIssue.Limit) }
            LocalUiaBookResult.Changed -> {
                // Another write won. Show it and leave the decision to the user.
                change { it.next(issue = LocalUiaBookIssue.Changed, needsRead = true) }
                read(conflict = true)
            }
            LocalUiaBookResult.Locked -> unknown(LocalUiaBookIssue.Locked)
            LocalUiaBookResult.Unavailable -> unknown(LocalUiaBookIssue.Unavailable)
        }
        result is LocalUiaBookResult.Book
    }

    private suspend fun read(conflict: Boolean) {
        val before = mutable.value.book?.revision
        when (val result = attempt { port().read() }) {
            is LocalUiaBookResult.Book -> {
                change { now ->
                    // The write may have happened although its answer was lost.
                    val draft = now.draft?.takeUnless { it.isSavedIn(result.entries) }
                    val moved = conflict || draft != null && before != null && before != result.revision
                    val confirmed = now.draft != null && draft == null
                    now.next(
                        book = result, draft = draft, needsRead = false,
                        issue = LocalUiaBookIssue.Changed.takeIf { moved && !confirmed },
                        conflict = draft != null && (moved || now.conflict),
                    )
                }
                settle(result.entries)
            }
            LocalUiaBookResult.Locked -> unknown(LocalUiaBookIssue.Locked)
            else -> unknown(LocalUiaBookIssue.Unavailable)
        }
    }

    private fun unknown(issue: LocalUiaBookIssue) = change { it.next(issue = issue, needsRead = true) }

    private suspend fun settle(entries: List<LocalUiaBookEntry>) {
        val roomOnly = try {
            onBook(entries)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            futureLocalUiaReminders(entries, clock())
        }
        change { it.next(roomOnly = roomOnly) }
    }

    /** A call that did not answer may still have written. */
    private suspend fun attempt(call: suspend () -> LocalUiaBookResult): LocalUiaBookResult = try {
        call()
    } catch (cancelled: CancellationException) {
        unknown(LocalUiaBookIssue.Unavailable)
        throw cancelled
    } catch (_: Exception) {
        LocalUiaBookResult.Unavailable
    } catch (_: LinkageError) {
        LocalUiaBookResult.Unavailable
    }

    private inline fun <T> working(action: () -> T): T {
        change { it.next(busy = true) }
        return try {
            action()
        } finally {
            change { it.next(busy = false) }
        }
    }
}

/** Memory, notes and due reminders of the open UIA room. Text stays in this
 * composition: never in saved state, preferences, clipboard, logs or notifications. */
@Composable
internal fun LocalUiaBookPanel(extras: LocalUiaRoomExtras, tools: PrivateRoomTools) {
    // The host builds new extras after each message. Only another profile or
    // another UIA may reset a draft.
    key(extras.profile, extras.uia.id) { BookPanel(extras, tools) }
}

@Composable
private fun BookPanel(extras: LocalUiaRoomExtras, tools: PrivateRoomTools) {
    val app = LocalContext.current.applicationContext
    val latest by rememberUpdatedState(extras)
    val profile = extras.profile
    val uiaId = extras.uia.id
    // Read once, before the book. A later value could outlive a vault reset
    // and give an erased note a valid job.
    val epoch = remember { AtomicReference<Long?>(null) }
    val shown = remember { AtomicReference(emptyList<LocalUiaBookEntry>()) }
    val editor = remember {
        LocalUiaBookEditor(
            port = { latest.book },
            newId = { UUID.randomUUID().toString().replace("-", "") },
            clock = { System.currentTimeMillis().coerceAtLeast(0L) },
            onBook = { entries ->
                val opened = epoch.get()
                val roomOnly =
                    if (opened == null) futureLocalUiaReminders(entries, System.currentTimeMillis())
                    else LocalUiaReminders.reconcile(app, profile, uiaId, opened, entries)
                // After the reconcile, so that no running job posts one of them again.
                // This also covers an edit and a write that only a later read confirms.
                endedLocalUiaReminders(shown.getAndSet(entries), entries).forEach { LocalUiaReminders.withdraw(app, it) }
                roomOnly
            },
        )
    }
    val view = editor.view.collectAsState().value
    val scope = rememberCoroutineScope()
    val perform: (suspend () -> Unit) -> Unit = { action -> scope.launch { action() } }
    var page by remember { mutableStateOf<LocalUiaBookKind?>(null) }
    var notifications by remember { mutableStateOf<Boolean?>(null) }
    LaunchedEffect(editor) {
        epoch.set(
            withContext(Dispatchers.IO) {
                try {
                    LocalUiaVaultReset.epoch(app, profile)
                } catch (_: Exception) {
                    null
                }
            },
        )
        editor.load()
    }
    LaunchedEffect(page) {
        if (page != LocalUiaBookKind.Note) return@LaunchedEffect
        val manager = app.getSystemService(NotificationManager::class.java) ?: return@LaunchedEffect
        installLocalUiaReminderChannel(app, manager)
        notifications = localUiaRemindersAvailable(manager)
    }
    val now by produceState(System.currentTimeMillis(), view.book) {
        while (true) {
            val time = System.currentTimeMillis()
            value = time
            val next = view.entries.mapNotNull { it.remindAtMs }.filter { it > time }.minOrNull() ?: break
            delay((next - time).coerceIn(1_000L, 60_000L))
        }
    }

    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        PrivateRoomToolbar(tools) {
            IconButton(onClick = { page = LocalUiaBookKind.Memory }, enabled = view.book != null) {
                Icon(Icons.Outlined.Bookmarks, stringResource(R.string.local_uia_book_memory_title))
            }
            IconButton(onClick = { page = LocalUiaBookKind.Note }, enabled = view.book != null) {
                Icon(Icons.Outlined.EventNote, stringResource(R.string.local_uia_book_notes_title))
            }
        }
        Column(Modifier.fillMaxWidth().padding(horizontal = pageInset)) {
            if (page == null) BookStatus(view) { perform { editor.load() } }
            val due = view.entries.mapNotNull { entry -> entry.remindAtMs?.takeIf { it <= now }?.let { entry to it } }
            if (due.isNotEmpty()) Column(
                Modifier.fillMaxWidth().heightIn(max = 160.dp).verticalScroll(rememberScrollState()),
            ) {
                for ((entry, time) in due) key(entry.id) {
                    Row(
                        Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        Column(Modifier.weight(1f)) {
                            Text(entry.text, maxLines = 2, overflow = TextOverflow.Ellipsis)
                            Text(
                                stringResource(R.string.local_uia_book_due, bookTime(time)),
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                        TextButton(
                            enabled = view.writable && view.draft == null,
                            onClick = {
                                perform { if (editor.done(entry.id, time)) LocalUiaReminders.withdraw(app, entry.id) }
                            },
                        ) { Text(stringResource(R.string.local_uia_book_done)) }
                    }
                }
            }
        }
    }
    page?.let { kind ->
        BookDialog(
            kind = kind, extras = extras, view = view, editor = editor, now = now,
            notifications = notifications, perform = perform,
            onDelete = { id -> perform { if (editor.delete(id)) LocalUiaReminders.withdraw(app, id) } },
            onClose = { page = null },
        )
    }
}

@Composable
private fun bookTime(ms: Long): String {
    val locale = LocalConfiguration.current.locales[0]
    return remember(ms, locale) {
        DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.SHORT).withLocale(locale)
            .format(Instant.ofEpochMilli(ms).atZone(ZoneId.systemDefault()))
    }
}

/** What is running or went wrong. A limit is explained next to the text field. */
@Composable
private fun BookStatus(view: LocalUiaBookView, onCheck: () -> Unit) {
    if (view.busy) {
        Text(
            stringResource(
                if (view.book == null || view.needsRead) R.string.local_uia_book_loading
                else R.string.local_uia_book_saving,
            ),
            style = MaterialTheme.typography.bodySmall,
        )
        return
    }
    val message = when (view.issue) {
        LocalUiaBookIssue.Locked -> R.string.local_uia_book_locked
        LocalUiaBookIssue.Unavailable -> R.string.local_uia_book_unavailable
        LocalUiaBookIssue.Changed ->
            if (view.draft == null) R.string.local_uia_book_changed else R.string.local_uia_book_changed_draft
        LocalUiaBookIssue.Limit -> if (view.draft == null) R.string.local_uia_book_limit else null
        null -> null
    }
    if (message != null) Text(
        stringResource(message), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
    if (view.needsRead) {
        val known = view.book != null
        if (known) Text(stringResource(R.string.local_uia_book_unclear), style = MaterialTheme.typography.bodySmall)
        TextButton(onClick = onCheck) {
            Text(stringResource(if (known) R.string.local_uia_book_check_saved else R.string.local_uia_book_check_again))
        }
    }
}

@Composable
private fun BookDialog(
    kind: LocalUiaBookKind, extras: LocalUiaRoomExtras, view: LocalUiaBookView, editor: LocalUiaBookEditor,
    now: Long, notifications: Boolean?, perform: (suspend () -> Unit) -> Unit,
    onDelete: (String) -> Unit, onClose: () -> Unit,
) {
    val answers = extras.turns
    // Keep the reviewed revision until explicit dismissal or a confirmed write.
    // A conflicting write refreshes view.book while the owner is still reviewing.
    var reviewBook by remember(extras.review, extras.book) { mutableStateOf<LocalUiaBookResult.Book?>(null) }
    val reviewed = reviewBook
    var choosing by remember { mutableStateOf(false) }
    var discarding by remember { mutableStateOf(false) }
    var deleting by remember { mutableStateOf<LocalUiaBookEntry?>(null) }
    val draft = view.draft
    fun back() {
        when {
            view.busy -> Unit
            reviewed != null -> reviewBook = null
            draft != null -> if (view.draftChanged) discarding = true else editor.discard()
            choosing -> choosing = false
            else -> onClose()
        }
    }
    Dialog(
        onDismissRequest = ::back,
        properties = DialogProperties(
            usePlatformDefaultWidth = false, decorFitsSystemWindows = false, securePolicy = SecureFlagPolicy.SecureOn,
        ),
    ) {
        // A dialog installs its own registry, so this has to be inside of it.
        CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
            Surface(Modifier.fillMaxSize()) {
                Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing).imePadding()) {
                    HarwHeader(
                        stringResource(
                            if (reviewed != null) R.string.local_review_title
                            else if (kind == LocalUiaBookKind.Memory) R.string.local_uia_book_memory_title
                            else R.string.local_uia_book_notes_title,
                        ),
                        onBack = ::back,
                    ) {}
                    if (reviewed != null) {
                        LocalMemoryReviewPage(extras, reviewed, editor, onClose = { reviewBook = null })
                    } else LazyColumn(
                        Modifier.weight(1f).fillMaxWidth(),
                        contentPadding = pageListPadding(top = 16.dp),
                        verticalArrangement = Arrangement.spacedBy(12.dp),
                    ) {
                        item(key = "notice") {
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                Text(
                                    stringResource(
                                        if (kind == LocalUiaBookKind.Memory) R.string.local_uia_book_memory_notice
                                        else R.string.local_uia_book_notes_notice,
                                    ),
                                )
                                if (kind == LocalUiaBookKind.Memory) {
                                    MemoryUsage(draft?.placedIn(view.entries) ?: view.entries)
                                }
                                BookStatus(view) { perform { editor.load() } }
                            }
                        }
                        when {
                            draft != null -> item(key = draft.id) {
                                BookDraftForm(view, draft, editor, notifications, perform, onCancel = ::back)
                            }
                            choosing -> {
                                item(key = "hint") {
                                    Text(
                                        stringResource(
                                            if (answers.isEmpty()) R.string.local_uia_book_take_empty
                                            else R.string.local_uia_book_take_hint,
                                        ),
                                    )
                                }
                                items(answers.asReversed()) { pair ->
                                    Text(
                                        pair.reply, maxLines = 3, overflow = TextOverflow.Ellipsis,
                                        modifier = Modifier.fillMaxWidth()
                                            .clickable(enabled = view.writable, role = Role.Button) {
                                                editor.begin(LocalUiaBookKind.Memory, pair.reply)
                                                choosing = false
                                            }
                                            .padding(vertical = 8.dp),
                                    )
                                    HorizontalDivider()
                                }
                            }
                            else -> {
                                val entries = view.entries.filter { it.kind == kind }
                                item(key = "actions") {
                                    BookActions(
                                        kind, view, editor, notifications,
                                        onReview = { reviewBook = view.book }, onChoose = { choosing = true },
                                    )
                                }
                                if (entries.isEmpty()) item(key = "empty") {
                                    Text(
                                        stringResource(
                                            if (kind == LocalUiaBookKind.Memory) R.string.local_uia_book_memory_empty
                                            else R.string.local_uia_book_notes_empty,
                                        ),
                                    )
                                }
                                items(entries, key = { it.id }) { entry ->
                                    BookRow(
                                        entry, view, now, notifications,
                                        onEdit = { editor.edit(entry) }, onDelete = { deleting = entry },
                                    )
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    if (discarding) AlertDialog(
        onDismissRequest = { discarding = false },
        text = { Text(stringResource(R.string.local_uia_book_discard_question)) },
        confirmButton = {
            TextButton(onClick = {
                discarding = false
                editor.discard()
            }) { Text(stringResource(R.string.local_uia_book_discard)) }
        },
        dismissButton = {
            TextButton(onClick = { discarding = false }) { Text(stringResource(R.string.common_cancel)) }
        },
    )
    deleting?.let { entry ->
        AlertDialog(
            onDismissRequest = { deleting = null },
            title = { Text(stringResource(R.string.local_uia_book_delete_question)) },
            text = { Text(entry.text, maxLines = 3, overflow = TextOverflow.Ellipsis) },
            confirmButton = {
                TextButton(onClick = {
                    deleting = null
                    onDelete(entry.id)
                }) { Text(stringResource(R.string.local_uia_book_delete)) }
            },
            dismissButton = {
                TextButton(onClick = { deleting = null }) { Text(stringResource(R.string.common_cancel)) }
            },
        )
    }
}

@Composable
private fun MemoryUsage(entries: List<LocalUiaBookEntry>) {
    val used = localUiaMemoryBytes(entries)
    Text(
        stringResource(
            R.string.local_uia_book_usage, used, MaxLocalUiaMemoryBytes, used * 100 / MaxLocalUiaMemoryBytes,
        ),
        style = MaterialTheme.typography.bodySmall,
    )
    LinearProgressIndicator(
        progress = { (used.toFloat() / MaxLocalUiaMemoryBytes).coerceIn(0f, 1f) },
        modifier = Modifier.fillMaxWidth(),
    )
}

@Composable
private fun BookActions(
    kind: LocalUiaBookKind, view: LocalUiaBookView, editor: LocalUiaBookEditor, notifications: Boolean?,
    onReview: () -> Unit, onChoose: () -> Unit,
) {
    val context = LocalContext.current
    Column {
        Button(onClick = { editor.begin(kind) }, enabled = view.writable) {
            Text(stringResource(R.string.local_uia_book_new))
        }
        if (kind == LocalUiaBookKind.Memory) {
            FilledTonalButton(onClick = onReview, enabled = view.writable) {
                Text(stringResource(R.string.local_review_title))
            }
            TextButton(onClick = onChoose, enabled = view.writable) {
                Text(stringResource(R.string.local_uia_book_take))
            }
        }
        // Only here: leaving the app locks the room and would clear a typed text.
        if (kind == LocalUiaBookKind.Note && notifications == false) {
            Text(
                stringResource(R.string.local_uia_book_notifications_off), style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.padding(top = 8.dp),
            )
            TextButton(onClick = {
                runCatching {
                    context.startActivity(
                        Intent(Settings.ACTION_APP_NOTIFICATION_SETTINGS)
                            .putExtra(Settings.EXTRA_APP_PACKAGE, context.packageName),
                    )
                }
            }) { Text(stringResource(R.string.local_uia_book_notification_settings)) }
        }
    }
}

@Composable
private fun BookRow(
    entry: LocalUiaBookEntry, view: LocalUiaBookView, now: Long, notifications: Boolean?,
    onEdit: () -> Unit, onDelete: () -> Unit,
) {
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(entry.text)
        entry.remindAtMs?.let { time ->
            if (time <= now) Text(
                stringResource(R.string.local_uia_book_due, bookTime(time)), style = MaterialTheme.typography.bodySmall,
            ) else ReminderTime(time, notifications, roomOnly = entry.id in view.roomOnly)
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            TextButton(onClick = onEdit, enabled = view.writable) {
                Text(stringResource(R.string.local_uia_book_edit))
            }
            TextButton(onClick = onDelete, enabled = view.writable) {
                Text(stringResource(R.string.local_uia_book_delete))
            }
        }
        HorizontalDivider()
    }
}

@Composable
private fun ReminderTime(time: Long, notifications: Boolean?, roomOnly: Boolean) {
    Text(
        stringResource(R.string.local_uia_book_remind_at, bookTime(time)), style = MaterialTheme.typography.bodySmall,
    )
    Text(
        stringResource(
            when {
                notifications == false -> R.string.local_uia_book_notifications_off
                roomOnly -> R.string.local_uia_book_room_only
                else -> R.string.local_uia_book_late
            },
        ),
        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@StringRes
private fun draftProblem(view: LocalUiaBookView, draft: LocalUiaBookDraft): Int? {
    val bytes = localUiaBookBytes(draft.text.trim()) ?: return R.string.local_uia_book_invalid_text
    return when {
        bytes > MaxLocalUiaEntryBytes -> R.string.local_uia_book_too_long
        draft.kind == LocalUiaBookKind.Memory &&
            localUiaMemoryBytes(draft.placedIn(view.entries)) > MaxLocalUiaMemoryBytes -> R.string.local_uia_book_memory_full
        view.issue == LocalUiaBookIssue.Limit -> R.string.local_uia_book_limit
        else -> null
    }
}

@Composable
private fun BookDraftForm(
    view: LocalUiaBookView, draft: LocalUiaBookDraft, editor: LocalUiaBookEditor, notifications: Boolean?,
    perform: (suspend () -> Unit) -> Unit, onCancel: () -> Unit,
) {
    // The field needs its text back in the same frame. The editor stays the owner.
    var text by remember(draft.id) { mutableStateOf(draft.text) }
    var picking by remember(draft.id) { mutableStateOf(false) }
    var past by remember(draft.id) { mutableStateOf(false) }
    val saved = view.saved(draft)
    val conflict = view.conflict
    val problem = draftProblem(view, draft)
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        if (conflict && saved != null) Surface(
            color = MaterialTheme.colorScheme.surfaceContainerHigh, shape = MaterialTheme.shapes.medium,
        ) {
            Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(stringResource(R.string.local_uia_book_saved_version), style = MaterialTheme.typography.labelMedium)
                Text(saved.text)
                saved.remindAtMs?.let {
                    Text(
                        stringResource(R.string.local_uia_book_remind_at, bookTime(it)),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
        }
        if (conflict && saved == null && draft.existing) Text(stringResource(R.string.local_uia_book_deleted_meanwhile))
        OutlinedTextField(
            value = text,
            onValueChange = { typed ->
                editor.type(typed)
                editor.view.value.draft?.takeIf { it.id == draft.id }?.let { text = it.text }
            },
            enabled = !view.busy,
            label = { Text(stringResource(R.string.local_uia_book_text_label)) },
            isError = problem != null,
            supportingText = {
                Column {
                    localUiaBookBytes(draft.text.trim())?.let {
                        Text(stringResource(R.string.local_uia_book_bytes, it, MaxLocalUiaEntryBytes))
                    }
                    if (problem != null) Text(
                        stringResource(problem), Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                    )
                }
            },
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
            minLines = 4, maxLines = 12,
            modifier = Modifier.fillMaxWidth(),
        )
        if (draft.kind == LocalUiaBookKind.Note) {
            val time = draft.remindAtMs
            // Whether this new time gets a job is only known after saving.
            if (time != null) ReminderTime(
                time, notifications, roomOnly = draft.id in view.roomOnly && saved?.remindAtMs == time,
            )
            if (past) Text(
                stringResource(R.string.local_uia_book_past), color = MaterialTheme.colorScheme.error,
                style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
            TextButton(onClick = { picking = true }, enabled = !view.busy) {
                Text(
                    stringResource(
                        if (time == null) R.string.local_uia_book_remind_set else R.string.local_uia_book_remind_change,
                    ),
                )
            }
            if (time != null) TextButton(
                onClick = {
                    past = false
                    editor.remind(null)
                },
                enabled = !view.busy,
            ) { Text(stringResource(R.string.local_uia_book_remind_remove)) }
        }
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            Button(
                enabled = view.writable && draft.text.isNotBlank(),
                onClick = {
                    val time = draft.remindAtMs
                    // The chosen time can pass while the text is still being written.
                    past = time != null && time != saved?.remindAtMs && time <= System.currentTimeMillis()
                    if (!past) perform { editor.save() }
                },
            ) { Text(stringResource(if (conflict) R.string.local_uia_book_save_mine else R.string.common_save)) }
            TextButton(onClick = onCancel, enabled = !view.busy) { Text(stringResource(R.string.common_cancel)) }
        }
    }
    if (picking) ReminderPicker(
        initial = draft.remindAtMs,
        onPicked = { time ->
            picking = false
            past = time <= System.currentTimeMillis()
            if (!past) editor.remind(time)
        },
        onClose = { picking = false },
    )
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ReminderPicker(initial: Long?, onPicked: (Long) -> Unit, onClose: () -> Unit) {
    val start = remember {
        val zone = ZoneId.systemDefault()
        val now = Instant.now().atZone(zone)
        // The calendar accepts only a limited range of years.
        initial?.let { Instant.ofEpochMilli(it).atZone(zone) }
            ?.takeIf { it.isAfter(now) && it.year <= now.year + 50 } ?: now.plusHours(1L)
    }
    val date = rememberDatePickerState(
        initialSelectedDateMillis = start.toLocalDate().atStartOfDay(ZoneOffset.UTC).toInstant().toEpochMilli(),
    )
    val time = rememberTimePickerState(
        initialHour = start.hour, initialMinute = start.minute,
        is24Hour = DateFormat.is24HourFormat(LocalContext.current),
    )
    var day by remember { mutableStateOf<Long?>(null) }
    val chosen = day
    if (chosen == null) DatePickerDialog(
        onDismissRequest = onClose,
        confirmButton = {
            TextButton(onClick = { day = date.selectedDateMillis }, enabled = date.selectedDateMillis != null) {
                Text(stringResource(R.string.local_uia_book_remind_next))
            }
        },
        dismissButton = { TextButton(onClick = onClose) { Text(stringResource(R.string.common_cancel)) } },
    ) {
        CompositionLocalProvider(LocalSaveableStateRegistry provides null) { DatePicker(state = date) }
    } else AlertDialog(
        onDismissRequest = onClose,
        confirmButton = {
            TextButton(onClick = {
                onPicked(localUiaReminderTime(chosen, time.hour, time.minute, ZoneId.systemDefault()))
            }) { Text(stringResource(R.string.local_uia_book_remind_set)) }
        },
        dismissButton = {
            TextButton(onClick = { day = null }) { Text(stringResource(R.string.common_back)) }
        },
        text = {
            CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                Column(
                    Modifier.fillMaxWidth().verticalScroll(rememberScrollState()),
                    horizontalAlignment = Alignment.CenterHorizontally,
                ) { TimePicker(state = time) }
            }
        },
    )
}
