package dev.harw.mobile

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import java.time.Duration
import java.time.Instant
import java.time.LocalDateTime
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.ResolverStyle
import java.util.Locale
import uniffi.harw_mobile_ffi.MobilePersonalUiaSchedule
import uniffi.harw_mobile_ffi.MobileScheduleChange as Change
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

private val ownerTime = DateTimeFormatter.ofPattern("uuuu-MM-dd HH:mm", Locale.ROOT)
    .withResolverStyle(ResolverStyle.STRICT)
private val zoneName = Regex("[a-zA-Z0-9_+/-]{1,80}")

/** Never let atZone silently shift an alarm across a DST gap or pick an
 * arbitrary offset in a fold. The human can choose UTC explicitly. */
internal fun ownerInstant(text: String, zone: String): Instant? = runCatching {
    if (!zoneName.matches(zone) || text.length != 16) return null
    val date = LocalDateTime.parse(text, ownerTime)
    val offset = ZoneId.of(zone).rules.getValidOffsets(date).singleOrNull() ?: return null
    date.toInstant(offset)
}.getOrNull()

internal fun validReminderTimes(due: Instant?, expiry: Instant?, checked: String, until: String): Boolean {
    if (due == null || expiry == null) return false
    return runCatching {
        val now = Instant.parse(checked)
        due > now && due < expiry && expiry <= Instant.parse(until) &&
            Duration.between(now, expiry) <= Duration.ofDays(366)
    }.getOrDefault(false)
}

internal fun validSnooze(due: Instant?, previous: String?, checked: String, expiry: String): Boolean {
    if (due == null || previous == null) return false
    return runCatching {
        due > Instant.parse(previous) && due > Instant.parse(checked) && due < Instant.parse(expiry)
    }.getOrDefault(false)
}

private fun exactScheduleTime(time: String, zone: String): String = runCatching {
    val local = ownerTime.withZone(ZoneId.of(zone)).format(Instant.parse(time))
    "$local · $zone\n$time"
}.getOrDefault(time)

@Composable
private fun ScheduleField(value: String, title: Int, valid: Boolean = true, change: (String) -> Unit) {
    OutlinedTextField(
        value = value, onValueChange = change, singleLine = true,
        label = { Text(stringResource(title)) },
        modifier = Modifier.fillMaxWidth(), isError = value.isNotEmpty() && !valid,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
}

@Composable
internal fun ScheduleControls(result: Outcome.Schedules, actions: OwnerActions) {
    var selected by remember { mutableStateOf<Int?>(null) }
    var query by remember { mutableStateOf("") }
    val index = selected
    if (index != null) {
        val row = result.rows[index].row
        var text by remember { mutableStateOf("") }
        val due = ownerInstant(text, row.timeZone)
        val valid = validSnooze(due, row.nextDue, result.checkedAt, row.expiresAt)
        ScheduleSummary(row)
        Text(stringResource(R.string.schedule_snooze_rule, row.timeZone))
        ScheduleField(text, R.string.schedule_when, valid) {
            text = it
            actions.changed(it.isNotEmpty())
        }
        OutlinedButton(enabled = valid && actions.canChange, onClick = {
            if (due != null && valid) actions.load(Command.PreviewSnooze(index.toUInt(), due.toString()))
        }) { Text(stringResource(R.string.owner_preview)) }
        TextButton(onClick = {
            actions.changed(false)
            selected = null
        }) { Text(stringResource(R.string.uia_notes_discard)) }
        return
    }

    Text(stringResource(R.string.schedule_grant_end, personalUiaTimestamp(result.expiresAt)))
    if (result.writable) {
        val valid = validNoteText(query, query = true)
        Text(stringResource(R.string.schedule_new_hint))
        ScheduleField(query, R.string.uia_notes_search, valid) { query = it }
        if (!valid) Text(stringResource(R.string.uia_notes_search_rule))
        OutlinedButton(enabled = valid && actions.canChange, onClick = {
            actions.load(Command.ReminderNotes(query))
        }) { Text(stringResource(R.string.schedule_pick_note)) }
    }
    if (result.rows.isEmpty()) Text(stringResource(R.string.uia_schedule_empty))
    result.rows.forEachIndexed { position, control ->
        HorizontalDivider()
        ScheduleSummary(control.row)
        if (control.busy) Text(stringResource(R.string.schedule_busy))
        if (control.canPause) OutlinedButton(enabled = actions.canChange, onClick = {
            actions.load(Command.PreviewSchedulePause(position.toUInt()))
        }) { Text(stringResource(R.string.schedule_pause)) }
        if (control.canCancel) OutlinedButton(enabled = actions.canChange, onClick = {
            actions.load(Command.PreviewScheduleCancel(position.toUInt()))
        }) { Text(stringResource(R.string.schedule_cancel)) }
        if (control.canSnooze) OutlinedButton(enabled = actions.canChange, onClick = {
            selected = position
        }) { Text(stringResource(R.string.schedule_snooze)) }
    }
    if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

@Composable
internal fun ReminderNotes(result: Outcome.ReminderNotes, actions: OwnerActions) {
    var selected by remember { mutableStateOf<Int?>(null) }
    val index = selected
    Text(stringResource(R.string.schedule_notebook, result.notebookRevision.toString()))
    if (index == null) {
        if (result.notes.isEmpty()) Text(stringResource(R.string.schedule_no_notes))
        result.notes.forEachIndexed { position, note ->
            HorizontalDivider()
            NoteSummary(note, showExcerpt = true)
            TextButton(enabled = actions.canChange, onClick = { selected = position }) {
                Text(stringResource(R.string.schedule_use, note.id))
            }
        }
        if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
            Text(stringResource(R.string.uia_notes_next_page))
        }
        return
    }

    var id by remember { mutableStateOf("") }
    var zone by remember { mutableStateOf(ZoneId.systemDefault().id) }
    var dueText by remember { mutableStateOf("") }
    var expiryText by remember { mutableStateOf("") }
    val due = ownerInstant(dueText, zone)
    val expiry = ownerInstant(expiryText, zone)
    val valid = validNoteId(id) && validReminderTimes(due, expiry, result.checkedAt, result.expiresAt)
    NoteSummary(result.notes[index], showExcerpt = true)
    Text(stringResource(R.string.schedule_times_hint, personalUiaTimestamp(result.expiresAt)))
    ScheduleField(id, R.string.schedule_id, validNoteId(id)) {
        id = it
        actions.changed(true)
    }
    if (!validNoteId(id)) Text(stringResource(R.string.uia_notes_id_rule))
    ScheduleField(zone, R.string.schedule_zone, zoneName.matches(zone) && runCatching { ZoneId.of(zone) }.isSuccess) {
        zone = it
        actions.changed(true)
    }
    ScheduleField(dueText, R.string.schedule_when, due != null) {
        dueText = it
        actions.changed(true)
    }
    ScheduleField(expiryText, R.string.schedule_expiry, expiry != null) {
        expiryText = it
        actions.changed(true)
    }
    if (!valid) Text(stringResource(R.string.schedule_time_rule))
    OutlinedButton(enabled = valid && actions.canChange, onClick = {
        if (valid && due != null && expiry != null) {
            actions.load(Command.PreviewReminder(index.toUInt(), id, due.toString(), zone, expiry.toString()))
        }
    }) { Text(stringResource(R.string.owner_preview)) }
    TextButton(onClick = {
        actions.changed(false)
        selected = null
    }) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
private fun scheduleIdentity(row: MobilePersonalUiaSchedule): String {
    val label = stringResource(R.string.uia_notes_revision, row.id, row.revision.toString())
    val kind = stringResource(row.kind.scheduleLabel())
    val status = stringResource(row.status.scheduleLabel())
    val prior = row.nextDue?.let { exactScheduleTime(it, row.timeZone) }.orEmpty()
    return "$label · $kind · $status\n$prior"
}

@Composable
internal fun SchedulePreview(result: Outcome.ScheduleReview, actions: OwnerActions) {
    val summary = when (val change = result.change) {
        is Change.Remind -> {
            val label = stringResource(R.string.schedule_create, change.id)
            val note = stringResource(R.string.uia_notes_revision, change.note, change.noteRevision.toString())
            val due = stringResource(R.string.uia_schedule_next, exactScheduleTime(change.dueAt, change.timeZone))
            val expires = stringResource(R.string.uia_schedule_until, exactScheduleTime(change.expiresAt, change.timeZone))
            val message = stringResource(R.string.schedule_message)
            "$label\n$note\n$due\n$expires\n\n$message\n${change.message}"
        }
        is Change.Snooze -> {
            val due = exactScheduleTime(change.dueAt, change.row.timeZone)
            scheduleIdentity(change.row) + "\n" + stringResource(R.string.schedule_move, due)
        }
        is Change.Pause -> scheduleIdentity(change.row) + "\n" + stringResource(R.string.schedule_pause_confirm)
        is Change.Cancel -> scheduleIdentity(change.row) + "\n" + stringResource(R.string.schedule_cancel_confirm)
    }
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.ConfirmSchedule, summary)
    }) { Text(stringResource(R.string.owner_review)) }
}
