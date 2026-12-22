package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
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
import androidx.compose.runtime.mutableLongStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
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

internal fun Command.writesNote() = this is Command.Create || this is Command.Save || this is Command.Delete

private class WorkbenchReview(val reply: Response, val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun close() { reply.review?.close() }
}

private class WorkbenchWindow {
    var page by mutableStateOf<WorkbenchReview?>(null)
    var running by mutableStateOf<Job?>(null)
    var writing by mutableStateOf(false)
    var status by mutableStateOf<Int?>(null)
    var query by mutableStateOf("")
    var archived by mutableStateOf(false)

    fun clear() {
        running?.cancel()
        running = null
        page?.close()
        page = null
        query = ""
        archived = false
        status = null
    }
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
        val first = command is Command.Notes || command is Command.Scheduled
        val review = expected?.reply?.review.takeUnless { first }
        if (!first && (expected == null || review == null || expected.remaining() == 0L)) return
        if (command.writesNote() && expected?.reply?.writable != true) return
        if (command is Command.Notes) {
            window.query = command.query
            window.archived = command.archived
        }
        window.page = null
        window.status = null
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
                            window.page = WorkbenchReview(result, started)
                            pending = null
                        }
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        onRetire(managementNotice(status, null))
                    }
                    Status.UNCONFIRMED -> window.status = R.string.uia_notes_uncertain
                    null -> window.status = if (command.writesNote()) R.string.uia_notes_uncertain
                        else R.string.uia_management_unavailable
                    else -> window.status = managementNotice(status, null)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.status = if (command.writesNote()) R.string.uia_notes_uncertain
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
            request(window, Command.Notes("", false), null)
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
                window.query = ""
                window.archived = false
                window.status = R.string.uia_notes_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val outcome = page?.reply?.result
    var adding by remember(page) { mutableStateOf(false) }
    var id by remember(page) { mutableStateOf("") }
    var text by remember(page) { mutableStateOf((outcome as? Outcome.Note)?.text.orEmpty()) }
    var confirm by remember(page) { mutableStateOf<Command?>(null) }
    var discard by remember(page) { mutableStateOf(false) }
    val changed = if (adding) id.isNotEmpty() || text.isNotEmpty() else outcome is Outcome.Note && text != outcome.text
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
                        Text(stringResource(if (page.reply.writable) R.string.uia_notes_write else R.string.uia_notes_read))
                        Text(stringResource(R.string.uia_notes_lifetime, ((remaining + 999L) / 1_000L).toString()),
                            style = MaterialTheme.typography.bodySmall)
                    }
                    val intent = confirm
                    val note = (outcome as? Outcome.Note)?.note
                    when {
                        discard -> Text(stringResource(R.string.uia_notes_discard_prompt))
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
                            if (adding) OutlinedTextField(
                                value = id, onValueChange = { id = it }, singleLine = true,
                                label = { Text(stringResource(R.string.uia_notes_id)) },
                                isError = id.isNotEmpty() && !validNoteId(id),
                                keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
                            )
                            if (adding) Text(stringResource(R.string.uia_notes_id_rule), style = MaterialTheme.typography.bodySmall)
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
                                else request(window, Command.Notes(window.query, window.archived), page)
                            }) { Text(stringResource(R.string.uia_notes_back)) }
                        }
                        else -> WorkbenchResults(
                            outcome, window.query, window.archived, page?.reply?.writable == true,
                            enabled = idle(), onCreate = { adding = true },
                            onCommand = { request(window, it, page) },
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
