package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobilePersonalUiaChecklistItem
import uniffi.harw_mobile_ffi.MobilePersonalUiaFullNote
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteChange as NoteChange
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteContent
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteHold as Hold
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteLink
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteLinkKind as LinkKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteLinkState as LinkState
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteRelation
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteSchedule
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteScheduleChoice as ScheduleChoice
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteScheduleKind as LinkedKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteScheduleStatus as LinkedStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbench as Response
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbenchCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbenchResult as Outcome

private val NoteId = Regex("[A-Za-z0-9][A-Za-z0-9_-]{0,79}")
internal fun validNoteId(value: String) = NoteId.matches(value)

internal fun validNoteText(text: String, query: Boolean = false): Boolean {
    return validOwnerText(text, if (query) 256 else 16_384, multiline = !query, allowEmpty = query)
}

internal fun validOwnerText(text: String, limit: Int, multiline: Boolean, allowEmpty: Boolean = false): Boolean {
    if (text.length > limit || (!allowEmpty && text.isBlank())) return false
    if (text.any { c ->
        (c.isISOControl() && (!multiline || c != '\n' && c != '\t')) || c == '\u061c' ||
            c in '\u200e'..'\u200f' || c in '\u2028'..'\u202e' || c in '\u2066'..'\u206f'
    }) return false
    return try { text.encodeToByteArray(throwOnInvalidSequence = true).size <= limit }
    catch (_: java.nio.charset.CharacterCodingException) { false }
}

private const val NoteTags = 16
private const val NoteItems = 64

private fun validNoteTitle(title: String?) = title == null || validOwnerText(title, 256, multiline = false)

private fun validNoteTags(tags: List<String>) = tags.size <= NoteTags && tags.distinct().size == tags.size &&
    tags.all { validOwnerText(it, 64, multiline = false) }

private fun validNoteItems(items: List<MobilePersonalUiaChecklistItem>) = items.size <= NoteItems &&
    items.all { validOwnerText(it.text, 256, multiline = false) }

internal fun validFullNote(content: MobilePersonalUiaNoteContent) = validNoteTitle(content.title) &&
    validNoteText(content.text) && validNoteTags(content.tags) && validNoteItems(content.checklist)

/** Previews of a full note change nothing. Only the reviewed change is a write. */
internal fun Command.writesNote() = this is Command.Create || this is Command.Save || this is Command.Delete ||
    this is Command.ApplyChange || this is Command.SaveRun

/** The page is about a research topic and not about a note. */
private fun Outcome?.concernsTopic(): Boolean = when (this) {
    is Outcome.Targets -> topic != null
    is Outcome.ChangeReview -> change.concernsTopic()
    is Outcome.ChangeHeld -> change.concernsTopic()
    else -> false
}

private fun NoteChange.concernsTopic(): Boolean = when (this) {
    is NoteChange.Link -> topic
    is NoteChange.Unlink -> topic
    else -> false
}

/** The server may have stored this change already. */
private fun Outcome?.unfinished(): Boolean = this is Outcome.ChangeHeld && reason == Hold.UNFINISHED

private fun uncertain(topic: Boolean) =
    if (topic) R.string.uia_note_link_topic_uncertain else R.string.uia_notes_uncertain

private class WorkbenchReview(val reply: Response, val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun close() { reply.review?.close() }
}

private class WorkbenchWindow {
    var page by mutableStateOf<WorkbenchReview?>(null)
    /** The note to which the shown references or targets belong. */
    var opened by mutableStateOf<Outcome.FullNote?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var status by mutableStateOf<Int?>(null)
    var query by mutableStateOf("")
    var archived by mutableStateOf(false)
    /** The last request was about a research topic. */
    var topic by mutableStateOf(false)
    /** False once this server has answered with the first notes version. */
    var full by mutableStateOf(true)

    fun clear() {
        running?.cancel()
        running = null
        page?.close()
        page = null
        opened = null
        query = ""
        archived = false
        topic = false
        status = null
    }
}

private fun listing(window: WorkbenchWindow, query: String, archived: Boolean): Command =
    if (window.full) Command.FullNotes(query, archived) else Command.Notes(query, archived)

private fun NoteChange.noteContent(): MobilePersonalUiaNoteContent? = when (this) {
    is NoteChange.Create -> content
    is NoteChange.Save -> content
    else -> null
}

private fun Outcome?.noteContent(): MobilePersonalUiaNoteContent? = when (this) {
    is Outcome.FullNote -> content
    is Outcome.ChangeReview -> change.noteContent()
    is Outcome.ScheduleChoice -> change.noteContent()
    else -> null
}

/** Unsaved input of one page. Tags are edited one per line because a tag may
 * contain a comma. Untouched input yields exactly the original content. */
private class NoteDraft(initial: MobilePersonalUiaNoteContent?) {
    var title by mutableStateOf(initial?.title.orEmpty())
    var text by mutableStateOf(initial?.text.orEmpty())
    var tags by mutableStateOf(initial?.tags.orEmpty().joinToString("\n"))
    val items = mutableStateListOf<MobilePersonalUiaChecklistItem>().apply { addAll(initial?.checklist.orEmpty()) }

    fun content() = MobilePersonalUiaNoteContent(
        title = title.takeUnless { it.isBlank() },
        text = text,
        tags = tags.split("\n").filterNot { it.isBlank() },
        checklist = items.toList(),
    )

    fun touched() = title.isNotEmpty() || text.isNotEmpty() || tags.isNotEmpty() || items.isNotEmpty()
}

/** No saved state, exports, automatic retry or background refresh. Each new
 * search obtains a fresh grant. Pages and edits consume the reviewed binding. */
@Composable
internal fun PersonalUiaWorkbench(
    access: PersonalUiaAccess, entry: PersonalUiaEntry, name: String, coordinator: String,
    current: () -> Boolean, idle: () -> Boolean, onProtect: () -> Unit, onRetire: (Int) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<WorkbenchWindow?>(null) }
    fun close() {
        active?.clear()
        active = null
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) close() }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    fun request(window: WorkbenchWindow, command: Command, expected: WorkbenchReview?) {
        if (!current() || !idle() || active !== window || window.running != null ||
            window.page !== expected
        ) return
        val first = command is Command.Notes || command is Command.FullNotes || command is Command.Scheduled ||
            command is Command.Runs
        val review = expected?.reply?.review.takeUnless { first }
        if (!first && (expected == null || review == null || expected.remaining() == 0L)) return
        if (command.writesNote() && expected?.reply?.writable != true) return
        when (command) {
            is Command.Notes -> {
                window.query = command.query
                window.archived = command.archived
            }
            is Command.FullNotes -> {
                window.query = command.query
                window.archived = command.archived
            }
            else -> Unit
        }
        val opened = expected?.reply?.result as? Outcome.FullNote ?: window.opened
        val topic = expected?.reply?.result.concernsTopic()
        window.page = null
        window.opened = null
        window.status = null
        window.topic = topic
        window.writing = command.writesNote()
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: Response? = null
            try {
                pending = access.workbench(entry, command, review)
                ensureActive()
                if (active !== window || !current()) return@launch
                val result = pending
                when (val status = result?.status) {
                    Status.READY -> {
                        if (result?.result == null) {
                            window.status = R.string.uia_management_unavailable
                        } else {
                            if (command is Command.FullNotes) window.full = result.result !is Outcome.Notes
                            val shown = result.result
                            if (shown is Outcome.Related || shown is Outcome.Spaces ||
                                shown is Outcome.Targets && shown.topic == null
                            ) window.opened = opened
                            window.page = WorkbenchReview(result, started)
                            pending = null
                        }
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        onRetire(managementNotice(status, null))
                    }
                    Status.UNCONFIRMED -> window.status = uncertain(topic)
                    null -> window.status = if (command.writesNote()) uncertain(topic)
                        else R.string.uia_management_unavailable
                    else -> window.status = managementNotice(status, null)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.status = if (command.writesNote()) uncertain(topic)
                    else R.string.uia_management_unavailable
            } finally {
                pending?.review?.close()
                expected?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    OutlinedButton(enabled = idle() && active == null, onClick = {
        if (idle() && current() && active == null) {
            onProtect()
            val window = WorkbenchWindow()
            active = window
            request(window, Command.FullNotes("", false), null)
        }
    }) { Text(stringResource(R.string.uia_notes_entry)) }
    val window = active ?: return
    if (!current()) return
    val page = window.page
    var remaining by remember(page) { mutableLongStateOf(page?.remaining() ?: 0L) }
    LaunchedEffect(page) {
        if (page == null) return@LaunchedEffect
        while (active === window && window.page === page) {
            remaining = page.remaining()
            if (remaining <= 0L) {
                page.close()
                window.page = null
                window.opened = null
                window.query = ""
                window.archived = false
                window.status = if (page.reply.result.unfinished()) R.string.uia_notes_uncertain
                    else R.string.uia_notes_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val related = page?.reply?.result as? Outcome.Related
    val outcome = if (related == null) page?.reply?.result else window.opened
    var adding by remember(page) { mutableStateOf(false) }
    var id by remember(page) { mutableStateOf("") }
    var text by remember(page) { mutableStateOf((outcome as? Outcome.Note)?.text.orEmpty()) }
    var confirm by remember(page) { mutableStateOf<Command?>(null) }
    var discard by remember(page) { mutableStateOf(false) }
    val draft = remember(page) { NoteDraft(outcome.noteContent()) }
    var editing by remember(page) { mutableStateOf(false) }
    // Compared with the content that the editor started from.
    val edited = if (adding) id.isNotEmpty() || draft.touched() else draft.content() != outcome.noteContent()
    val changed = when {
        outcome is Outcome.FullNotes -> adding && edited
        outcome is Outcome.FullNote -> editing && edited
        // Shown for review only, so its content is not saved yet.
        outcome is Outcome.ChangeReview || outcome is Outcome.ScheduleChoice -> outcome.noteContent() != null
        adding -> id.isNotEmpty() || text.isNotEmpty()
        else -> outcome is Outcome.Note && text != outcome.text
    }
    fun send(command: Command) = request(
        window, if (command is Command.Notes) listing(window, command.query, command.archived) else command, page,
    )
    fun back() = request(window, listing(window, window.query, window.archived), page)
    fun dismiss() {
        when {
            window.writing -> return
            discard -> discard = false
            confirm != null -> confirm = null
            changed -> discard = true
            else -> close()
        }
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.uia_notes_entry)) },
        text = {
            CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
                Column(
                    Modifier.verticalScroll(rememberScrollState()),
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(name, style = MaterialTheme.typography.titleMedium)
                    Text(stringResource(R.string.personal_uia_settings_coordinator, coordinator))
                    if (window.running != null) {
                        Text(stringResource(if (window.writing) R.string.uia_notes_writing else R.string.uia_management_check))
                        return@Column
                    }
                    window.status?.let { Text(stringResource(it)) }
                    if (page != null) {
                        if (remaining <= 0L || page.remaining() <= 0L) return@Column
                        Text(stringResource(R.string.uia_notes_policy,
                            page.reply.grantRevision.toString(), page.reply.sharingRevision.toString()),
                            style = MaterialTheme.typography.bodySmall)
                        if (!window.full) Text(stringResource(R.string.uia_notes_basic))
                        Text(stringResource(when {
                            !page.reply.writable -> R.string.uia_notes_read
                            window.full -> R.string.uia_notes_full_write
                            else -> R.string.uia_notes_write
                        }))
                        Text(stringResource(R.string.uia_notes_lifetime, ((remaining + 999L) / 1_000L).toString()),
                            style = MaterialTheme.typography.bodySmall)
                    }
                    val intent = confirm
                    val note = (outcome as? Outcome.Note)?.note
                    when {
                        discard -> Text(stringResource(R.string.uia_notes_discard_prompt))
                        outcome is Outcome.FullNotes -> if (adding) {
                            NoteIdField(id) { id = it }
                            NoteEditor(
                                draft, edited, valid = validNoteId(id), enabled = idle(), onBack = { adding = false },
                            ) { send(Command.NewNote(id, it)) }
                        } else key(page) {
                            FullNoteList(
                                outcome, window.query, window.archived, page?.reply?.writable == true,
                                enabled = idle(), onCreate = { adding = true }, onCommand = ::send,
                            )
                        }
                        editing && outcome.noteContent() != null -> {
                            Text(stringResource(R.string.uia_notes_id), style = MaterialTheme.typography.labelMedium)
                            Text(when (outcome) {
                                is Outcome.FullNote -> outcome.note.id
                                is Outcome.ChangeReview -> outcome.id
                                is Outcome.ScheduleChoice -> outcome.id
                                else -> ""
                            }, style = MaterialTheme.typography.titleSmall)
                            NoteEditor(draft, edited, valid = true, enabled = idle(), onBack = { editing = false }) {
                                send(Command.EditNote(it))
                            }
                        }
                        outcome is Outcome.FullNote -> FullNoteDetails(
                            outcome, related, page?.reply?.writable == true, enabled = idle(),
                            onEdit = { editing = true }, onBack = ::back, onCommand = ::send,
                        )
                        outcome is Outcome.ChangeReview -> {
                            ChangeDetails(outcome)
                            EditAgainOrBack(outcome.change, idle(), onEdit = { editing = true }, onBack = ::back)
                        }
                        outcome is Outcome.ScheduleChoice -> {
                            ChooseLinkedSchedules(outcome, idle()) { send(Command.ChooseSchedules(it)) }
                            EditAgainOrBack(outcome.change, idle(), onEdit = { editing = true }, onBack = ::back)
                        }
                        outcome is Outcome.Topics -> {
                            NoteTopics(outcome, enabled = idle(), onCommand = ::send)
                            BackToNotes(idle(), ::back)
                        }
                        outcome is Outcome.Targets -> {
                            NoteTargets(outcome, window.opened?.note?.id, enabled = idle(), onCommand = ::send)
                            BackToNotes(idle(), ::back)
                        }
                        outcome is Outcome.Spaces -> {
                            NoteSpaces(outcome, window.opened?.note?.id, enabled = idle(), onCommand = ::send)
                            BackToNotes(idle(), ::back)
                        }
                        outcome is Outcome.ChangeHeld -> {
                            HeldNoteChange(outcome)
                            // Leaving would hide that the outcome is still open.
                            if (!outcome.unfinished()) BackToNotes(idle(), ::back)
                        }
                        intent != null -> {
                            if (intent is Command.Create) {
                                Text(stringResource(R.string.uia_notes_confirm_new, intent.id))
                            } else if (note != null) {
                                Text(stringResource(
                                    if (intent is Command.Save) R.string.uia_notes_confirm_change
                                    else R.string.uia_notes_confirm_delete,
                                    note.id, note.revision.toString(),
                                ))
                            }
                            if (intent !is Command.Delete) NoteText(text, false) {}
                        }
                        note != null || adding -> {
                            val writable = page?.reply?.writable == true && note?.readOnly != true
                            if (note != null) NoteSummary(note, showExcerpt = false)
                            if (adding) NoteIdField(id) { id = it }
                            NoteText(text, writable) { text = it }
                            if (writable) {
                                if (!validNoteText(text)) Text(stringResource(R.string.uia_notes_text_rule))
                                Button(
                                    enabled = idle() && changed && validNoteText(text) && (!adding || validNoteId(id)),
                                    onClick = { confirm = if (adding) Command.Create(id, text) else Command.Save(text) },
                                ) { Text(stringResource(R.string.uia_notes_save)) }
                                if (note != null && !changed) OutlinedButton(
                                    enabled = idle(), onClick = { confirm = Command.Delete },
                                ) { Text(stringResource(R.string.uia_notes_delete)) }
                            }
                            if (!changed) TextButton(onClick = {
                                if (adding) adding = false
                                else back()
                            }) { Text(stringResource(R.string.uia_notes_back)) }
                        }
                        else -> WorkbenchResults(
                            outcome, window.query, window.archived, page?.reply?.writable == true,
                            enabled = idle(), onCreate = { adding = true },
                            onCommand = ::send, topic = window.topic,
                        )
                    }
                }
            }
        },
        confirmButton = {
            when {
                discard -> TextButton(onClick = ::close) { Text(stringResource(R.string.uia_notes_discard)) }
                confirm != null -> Button(
                    enabled = idle() && remaining > 0L,
                    onClick = { confirm?.let { request(window, it, page) } },
                ) { Text(stringResource(R.string.uia_notes_confirm)) }
                outcome is Outcome.ChangeReview && !editing -> Button(
                    enabled = idle() && remaining > 0L,
                    onClick = { send(Command.ApplyChange) },
                ) { Text(stringResource(R.string.uia_notes_confirm)) }
                outcome.unfinished() -> Button(
                    enabled = idle() && remaining > 0L,
                    onClick = { send(Command.ApplyChange) },
                ) { Text(stringResource(R.string.uia_note_link_send_again)) }
            }
        },
        dismissButton = {
            TextButton(enabled = !window.writing, onClick = ::dismiss) {
                Text(stringResource(if (discard || confirm != null) R.string.common_back else R.string.review_close))
            }
        },
    )
}

@Composable
private fun NoteText(text: String, writable: Boolean, change: (String) -> Unit) {
    OutlinedTextField(
        value = text, onValueChange = { if (writable) change(it) }, readOnly = !writable,
        label = { Text(stringResource(R.string.uia_notes_content)) },
        minLines = 4, maxLines = 12, modifier = Modifier.fillMaxWidth(),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
}

@Composable
private fun NoteIdField(id: String, change: (String) -> Unit) {
    OutlinedTextField(
        value = id, onValueChange = change, singleLine = true,
        label = { Text(stringResource(R.string.uia_notes_id)) },
        isError = id.isNotEmpty() && !validNoteId(id),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    Text(stringResource(R.string.uia_notes_id_rule), style = MaterialTheme.typography.bodySmall)
}

/** Search, archive filter and schedules are the same as in the first version. */
@Composable
private fun FullNoteList(
    result: Outcome.FullNotes, query: String, archived: Boolean, writable: Boolean, enabled: Boolean,
    onCreate: () -> Unit, onCommand: (Command) -> Unit,
) {
    WorkbenchResults(null, query, archived, writable, enabled, onCreate, onCommand)
    if (writable) OutlinedButton(enabled = enabled, onClick = onCreate) {
        Text(stringResource(R.string.uia_notes_new))
    }
    if (writable) OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Topics) }) {
        Text(stringResource(R.string.uia_note_link_topics))
    }
    if (result.rows.isEmpty()) Text(stringResource(R.string.uia_notes_empty))
    result.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            FullNoteSummary(row, writable, showExcerpt = true)
            TextButton(enabled = enabled, onClick = { onCommand(Command.Open(index.toUInt())) }) {
                Text(stringResource(R.string.uia_notes_open, row.id))
            }
        }
    }
    if (result.more) OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

@Composable
private fun FullNoteSummary(row: MobilePersonalUiaFullNote, writable: Boolean, showExcerpt: Boolean) {
    Text(stringResource(R.string.uia_notes_revision, row.id, row.revision.toString()),
        style = MaterialTheme.typography.titleSmall)
    row.title?.let { Text(it) }
    Text(stringResource(
        if (row.assistantAuthored) R.string.uia_notes_by_assistant else R.string.uia_notes_by_owner,
        personalUiaTimestamp(row.updatedAt),
    ))
    if (row.archived) Text(stringResource(R.string.uia_notes_archived))
    if (row.pinned) Text(stringResource(R.string.uia_notes_pinned))
    if (row.tags.isNotEmpty()) Text(stringResource(R.string.uia_notes_tags, row.tags.joinToString(" · ")))
    if (row.checklistTotal > 0u) Text(stringResource(R.string.uia_notes_checklist_progress,
        row.checklistDone.toString(), row.checklistTotal.toString()))
    if (row.schedules > 0u) Text(stringResource(R.string.uia_notes_linked, row.schedules.toString()))
    when (row.linkState) {
        LinkState.NEEDS_REVIEW -> Text(stringResource(R.string.uia_note_link_mark_changed))
        LinkState.WITHDRAWN -> Text(stringResource(R.string.uia_note_link_mark_withdrawn))
        LinkState.CURRENT, LinkState.NOT_VISIBLE, null -> Unit
    }
    if (writable && !row.editable) Text(stringResource(R.string.uia_notes_locked))
    if (showExcerpt) Text(row.excerpt)
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun FullNoteDetails(
    result: Outcome.FullNote, related: Outcome.Related?, writable: Boolean, enabled: Boolean,
    onEdit: () -> Unit, onBack: () -> Unit, onCommand: (Command) -> Unit,
) {
    val note = result.note
    val editable = writable && note.editable
    var form by remember(result, related) { mutableStateOf<NoteForm?>(null) }
    FullNoteSummary(note, writable, showExcerpt = false)
    NoteText(result.content.text, false) {}
    if (result.content.checklist.isNotEmpty()) {
        Text(stringResource(R.string.uia_notes_checklist), style = MaterialTheme.typography.titleSmall)
    }
    result.content.checklist.forEachIndexed { index, item ->
        Row(
            Modifier.fillMaxWidth().toggleable(item.done, enabled = enabled && editable, role = Role.Checkbox) {
                onCommand(Command.CheckItem(index.toUInt(), it))
            },
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Checkbox(checked = item.done, onCheckedChange = null, enabled = enabled && editable)
            Text(item.text, Modifier.weight(1f))
        }
    }
    LinkedSchedules(result.schedules)
    NoteLinks(result.links, editable, enabled, onCommand)
    if (related == null) OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Related) }) {
        Text(stringResource(R.string.uia_note_link_related))
    } else NoteRelations(related, editable, enabled, onCommand)
    when (form) {
        NoteForm.LINK -> NoteTargetSearch(enabled) { kind, query -> onCommand(Command.LinkTargets(kind, query)) }
        NoteForm.TASK -> DraftTaskForm(enabled, onCommand)
        null -> Unit
    }
    if (form != null) {
        TextButton(onClick = { form = null }) { Text(stringResource(R.string.common_back)) }
        return
    }
    if (editable) FlowRow(
        horizontalArrangement = Arrangement.spacedBy(6.dp), verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        OutlinedButton(enabled = enabled, onClick = onEdit) { Text(stringResource(R.string.uia_notes_edit)) }
        OutlinedButton(enabled = enabled, onClick = { onCommand(Command.PinNote(!note.pinned)) }) {
            Text(stringResource(if (note.pinned) R.string.uia_notes_unpin else R.string.uia_notes_pin))
        }
        OutlinedButton(enabled = enabled, onClick = { onCommand(Command.ArchiveNote(!note.archived)) }) {
            Text(stringResource(if (note.archived) R.string.uia_notes_unarchive else R.string.uia_notes_archive))
        }
        OutlinedButton(enabled = enabled, onClick = { onCommand(Command.DeleteNote) }) {
            Text(stringResource(R.string.uia_notes_delete))
        }
        OutlinedButton(enabled = enabled, onClick = { form = NoteForm.LINK }) {
            Text(stringResource(R.string.uia_note_link_add))
        }
        if (!note.archived) {
            OutlinedButton(enabled = enabled, onClick = { onCommand(Command.MemorySpaces) }) {
                Text(stringResource(R.string.uia_note_link_remember))
            }
            OutlinedButton(enabled = enabled, onClick = { form = NoteForm.TASK }) {
                Text(stringResource(R.string.uia_note_link_make_task))
            }
        }
    }
    BackToNotes(enabled, onBack)
}

private enum class NoteForm { LINK, TASK }

@Composable
private fun BackToNotes(enabled: Boolean, onBack: () -> Unit) =
    TextButton(enabled = enabled, onClick = onBack) { Text(stringResource(R.string.uia_notes_back)) }

@Composable
private fun NoteEditor(
    draft: NoteDraft, changed: Boolean, valid: Boolean, enabled: Boolean,
    onBack: () -> Unit, onReview: (MobilePersonalUiaNoteContent) -> Unit,
) {
    val content = draft.content()
    OutlinedTextField(
        value = draft.title, onValueChange = { draft.title = it }, singleLine = true,
        label = { Text(stringResource(R.string.uia_notes_title)) }, isError = !validNoteTitle(content.title),
        modifier = Modifier.fillMaxWidth(), keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!validNoteTitle(content.title)) Text(stringResource(R.string.uia_notes_title_rule))
    NoteText(draft.text, true) { draft.text = it }
    if (!validNoteText(content.text)) Text(stringResource(R.string.uia_notes_text_rule))
    OutlinedTextField(
        value = draft.tags, onValueChange = { draft.tags = it }, minLines = 2, maxLines = 6,
        label = { Text(stringResource(R.string.uia_notes_tags_edit)) }, isError = !validNoteTags(content.tags),
        modifier = Modifier.fillMaxWidth(), keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!validNoteTags(content.tags)) Text(stringResource(R.string.uia_notes_tags_rule))
    Text(stringResource(R.string.uia_notes_checklist), style = MaterialTheme.typography.titleSmall)
    draft.items.forEachIndexed { index, item ->
        val number = (index + 1).toString()
        val label = stringResource(R.string.uia_notes_item, number)
        Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
            Checkbox(
                checked = item.done, modifier = Modifier.semantics { contentDescription = label },
                onCheckedChange = { done ->
                    draft.items.getOrNull(index)?.let { draft.items[index] = it.copy(done = done) }
                },
            )
            OutlinedTextField(
                value = item.text, singleLine = true, label = { Text(label) },
                onValueChange = { text ->
                    draft.items.getOrNull(index)?.let { draft.items[index] = it.copy(text = text) }
                },
                isError = !validOwnerText(item.text, 256, multiline = false), modifier = Modifier.weight(1f),
                keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
            )
        }
        // A second tap before the next frame must not remove the following item.
        TextButton(onClick = { if (draft.items.getOrNull(index) === item) draft.items.removeAt(index) }) {
            Text(stringResource(R.string.uia_notes_item_remove, number))
        }
    }
    if (!validNoteItems(content.checklist)) Text(stringResource(R.string.uia_notes_checklist_rule))
    OutlinedButton(
        enabled = draft.items.size < NoteItems,
        onClick = { if (draft.items.size < NoteItems) draft.items.add(MobilePersonalUiaChecklistItem("", false)) },
    ) { Text(stringResource(R.string.uia_notes_item_add)) }
    Button(enabled = enabled && changed && valid && validFullNote(content), onClick = { onReview(draft.content()) }) {
        Text(stringResource(R.string.uia_notes_save))
    }
    if (!changed) TextButton(onClick = onBack) { Text(stringResource(R.string.common_back)) }
}

/** Shows the change that the host reviewed, never the local input. */
@Composable
private fun ChangeDetails(result: Outcome.ChangeReview) {
    val revision = result.revision.toString()
    Text(when (val change = result.change) {
        is NoteChange.Create -> stringResource(R.string.uia_notes_confirm_new, result.id)
        is NoteChange.Save -> stringResource(R.string.uia_notes_confirm_save, result.id, revision)
        is NoteChange.Check -> stringResource(
            if (change.done) R.string.uia_notes_confirm_check else R.string.uia_notes_confirm_uncheck,
            change.item, result.id, revision,
        )
        is NoteChange.Archive -> stringResource(
            if (change.archived) R.string.uia_notes_confirm_archive else R.string.uia_notes_confirm_unarchive,
            result.id, revision,
        )
        is NoteChange.Pin -> stringResource(
            if (change.pinned) R.string.uia_notes_confirm_pin else R.string.uia_notes_confirm_unpin,
            result.id, revision,
        )
        is NoteChange.Delete -> stringResource(R.string.uia_notes_confirm_delete, result.id, revision)
        is NoteChange.Link, is NoteChange.Unlink, is NoteChange.Remember, is NoteChange.Task ->
            linkChangeText(change, result.id, revision)
    })
    result.change.noteContent()?.let { content ->
        content.title?.let { Text(it, style = MaterialTheme.typography.titleSmall) }
        NoteText(content.text, false) {}
        if (content.tags.isNotEmpty()) Text(stringResource(R.string.uia_notes_tags, content.tags.joinToString(" · ")))
        if (content.checklist.isNotEmpty()) {
            Text(stringResource(R.string.uia_notes_checklist), style = MaterialTheme.typography.titleSmall)
        }
        content.checklist.forEach { item ->
            Text(stringResource(
                if (item.done) R.string.uia_notes_checked else R.string.uia_notes_unchecked, item.text,
            ))
        }
    }
    val choice = result.choice
    if (choice != null && result.schedules.isNotEmpty()) {
        Text(stringResource(when (choice) {
            ScheduleChoice.CANCEL -> R.string.uia_notes_will_cancel
            ScheduleChoice.DETACH -> R.string.uia_notes_will_detach
        }))
        LinkedSchedules(result.schedules)
    }
}

/** Neither answer is preselected, and both only lead to another review. */
@Composable
private fun ChooseLinkedSchedules(
    result: Outcome.ScheduleChoice, enabled: Boolean, onChoice: (ScheduleChoice) -> Unit,
) {
    Text(stringResource(R.string.uia_notes_choice, result.id))
    LinkedSchedules(result.schedules)
    Text(stringResource(R.string.uia_notes_choice_rule))
    OutlinedButton(
        enabled = enabled, onClick = { onChoice(ScheduleChoice.CANCEL) }, modifier = Modifier.fillMaxWidth(),
    ) { Text(stringResource(R.string.uia_notes_choice_cancel)) }
    OutlinedButton(
        enabled = enabled, onClick = { onChoice(ScheduleChoice.DETACH) }, modifier = Modifier.fillMaxWidth(),
    ) { Text(stringResource(R.string.uia_notes_choice_detach)) }
}

@Composable
private fun EditAgainOrBack(change: NoteChange, enabled: Boolean, onEdit: () -> Unit, onBack: () -> Unit) {
    if (change.noteContent() != null) TextButton(enabled = enabled, onClick = onEdit) {
        Text(stringResource(R.string.uia_notes_edit_again))
    } else BackToNotes(enabled, onBack)
}

@Composable
private fun LinkedSchedules(rows: List<MobilePersonalUiaNoteSchedule>) {
    rows.forEach { row ->
        HorizontalDivider()
        Text(stringResource(R.string.uia_notes_revision, row.id, row.revision.toString()),
            style = MaterialTheme.typography.titleSmall)
        Text(stringResource(row.kind.linkedLabel()) + " · " + stringResource(row.status.linkedLabel()))
        val due = row.nextDue
        Text(if (due == null) stringResource(R.string.uia_notes_linked_unknown)
            else stringResource(R.string.uia_schedule_next, personalUiaTimestamp(due)))
        if (row.busy) Text(stringResource(R.string.uia_notes_linked_busy))
    }
}

@Composable
private fun NoteLinks(
    rows: List<MobilePersonalUiaNoteLink>, editable: Boolean, enabled: Boolean, onCommand: (Command) -> Unit,
) {
    if (rows.isNotEmpty()) {
        HorizontalDivider()
        Text(stringResource(R.string.uia_note_link_title), style = MaterialTheme.typography.titleSmall)
    }
    rows.forEachIndexed { index, row ->
        val linked = row.revision
        val now = row.currentRevision
        val number = (index + 1).toString()
        Text("$number. " + stringResource(row.kind.linkLabel()) + " · " +
            if (row.state == LinkState.NEEDS_REVIEW && linked != null && now != null) {
                stringResource(R.string.uia_note_link_changed, linked.toString(), now.toString())
            } else stringResource(row.state.linkLabel()))
        if (row.removable) TextButton(enabled = enabled, onClick = { onCommand(Command.RemoveLink(index.toUInt())) }) {
            Text(stringResource(R.string.uia_note_link_remove, number))
        }
    }
    if (editable) Text(stringResource(R.string.uia_note_link_hint), style = MaterialTheme.typography.bodySmall)
}

/** A linked note opens through the ordinary list, which checks access again. */
@Composable
private fun NoteRelations(
    result: Outcome.Related, editable: Boolean, enabled: Boolean, onCommand: (Command) -> Unit,
) {
    if (!result.available) {
        Text(stringResource(R.string.uia_note_link_unsupported))
        return
    }
    if (result.rows.isEmpty() && result.removed.toInt() == 0) Text(stringResource(R.string.uia_note_link_none))
    // The index in the whole list names the row.
    val (incoming, outgoing) = result.rows.withIndex().partition { it.value.incoming }
    RelationRows(R.string.uia_note_link_outgoing, outgoing, enabled, onCommand)
    RelationRows(R.string.uia_note_link_incoming, incoming, enabled, onCommand)
    if (result.removed.toInt() > 0) {
        Text(stringResource(R.string.uia_note_link_removed, result.removed.toString()))
        // With more than one, the server cannot tell which one is meant.
        if (editable && result.removed.toInt() == 1) TextButton(
            enabled = enabled, onClick = { onCommand(Command.RemoveWithdrawnNote) },
        ) { Text(stringResource(R.string.uia_note_link_remove_deleted)) }
    }
    if (result.more) Text(stringResource(R.string.uia_note_link_more))
}

@Composable
private fun RelationRows(
    title: Int, rows: List<IndexedValue<MobilePersonalUiaNoteRelation>>, enabled: Boolean, onCommand: (Command) -> Unit,
) {
    if (rows.isEmpty()) return
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
    rows.forEach { (index, row) ->
        if (row.topic) Text(stringResource(R.string.uia_note_link_topic, row.id))
        else TextButton(enabled = enabled, onClick = { onCommand(Command.Notes(row.id, true)) }) {
            Text(stringResource(R.string.uia_note_link_note, row.id))
        }
        if (row.state == LinkState.NEEDS_REVIEW) Text(stringResource(R.string.uia_note_link_mark_changed))
        if (row.removable) TextButton(
            enabled = enabled, onClick = { onCommand(Command.RemoveRelation(index.toUInt())) },
        ) { Text(stringResource(R.string.uia_note_link_remove_note, row.id)) }
    }
}

private fun LinkKind.linkLabel() = when (this) {
    LinkKind.MEMORY -> R.string.uia_note_link_memory
    LinkKind.JOB -> R.string.uia_note_link_job
    LinkKind.GOAL -> R.string.uia_note_link_goal
    LinkKind.TASK -> R.string.uia_note_link_task
    LinkKind.EVIDENCE -> R.string.uia_note_link_evidence
}

private fun LinkState.linkLabel() = when (this) {
    LinkState.CURRENT -> R.string.uia_note_link_current
    LinkState.NEEDS_REVIEW -> R.string.uia_note_link_mark_changed
    LinkState.WITHDRAWN -> R.string.uia_note_link_withdrawn
    LinkState.NOT_VISIBLE -> R.string.uia_note_link_hidden
}

private fun LinkedKind.linkedLabel() = when (this) {
    LinkedKind.REMINDER -> R.string.uia_schedule_reminder
    LinkedKind.RESEARCH -> R.string.uia_schedule_research
    LinkedKind.SETUP_HEALTH -> R.string.uia_schedule_setup
    LinkedKind.PERSONA_ANNIVERSARY -> R.string.uia_schedule_anniversary
    LinkedKind.BRIEFING -> R.string.uia_notes_kind_briefing
    LinkedKind.REFLECT -> R.string.uia_notes_kind_reflect
    LinkedKind.GOAL_REVISIT -> R.string.uia_notes_kind_goal
    LinkedKind.SURVEY -> R.string.uia_automation_kind_survey
}

private fun LinkedStatus.linkedLabel() = when (this) {
    LinkedStatus.SCHEDULED -> R.string.uia_schedule_planned
    LinkedStatus.PAUSED -> R.string.uia_schedule_paused
    LinkedStatus.CANCELLED -> R.string.uia_schedule_cancelled
    LinkedStatus.FINISHED -> R.string.uia_schedule_finished
    LinkedStatus.EXPIRED -> R.string.uia_schedule_expired
    LinkedStatus.SOURCE_CHANGED -> R.string.uia_schedule_source_changed
    LinkedStatus.SOURCE_FORGOTTEN -> R.string.uia_notes_source_forgotten
    LinkedStatus.REVOKED -> R.string.uia_schedule_revoked
}
