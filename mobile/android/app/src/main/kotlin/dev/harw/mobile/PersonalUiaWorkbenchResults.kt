package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Checkbox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobilePersonalUiaNote
import uniffi.harw_mobile_ffi.MobilePersonalUiaSchedule
import uniffi.harw_mobile_ffi.MobilePersonalUiaScheduleKind as Kind
import uniffi.harw_mobile_ffi.MobilePersonalUiaScheduleStatus as State
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbenchCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaWorkbenchResult as Outcome

internal fun Kind.scheduleLabel() = when (this) {
    Kind.REMINDER -> R.string.uia_schedule_reminder
    Kind.RESEARCH -> R.string.uia_schedule_research
    Kind.SETUP_HEALTH -> R.string.uia_schedule_setup
    Kind.PERSONA_ANNIVERSARY -> R.string.uia_schedule_anniversary
}

internal fun State.scheduleLabel() = when (this) {
    State.SCHEDULED -> R.string.uia_schedule_planned
    State.PAUSED -> R.string.uia_schedule_paused
    State.CANCELLED -> R.string.uia_schedule_cancelled
    State.FINISHED -> R.string.uia_schedule_finished
    State.EXPIRED -> R.string.uia_schedule_expired
    State.SOURCE_CHANGED -> R.string.uia_schedule_source_changed
    State.REVOKED -> R.string.uia_schedule_revoked
}

@Composable
internal fun NoteSummary(row: MobilePersonalUiaNote, showExcerpt: Boolean) {
    Text(stringResource(R.string.uia_notes_revision, row.id, row.revision.toString()),
        style = MaterialTheme.typography.titleSmall)
    row.title?.let { Text(it) }
    Text(stringResource(
        if (row.assistantAuthored) R.string.uia_notes_by_assistant else R.string.uia_notes_by_owner,
        personalUiaTimestamp(row.updatedAt),
    ))
    if (row.archived) Text(stringResource(R.string.uia_notes_archived))
    if (row.pinned) Text(stringResource(R.string.uia_notes_pinned))
    if (row.readOnly) Text(stringResource(R.string.uia_notes_locked))
    if (showExcerpt) Text(row.excerpt)
}

@Composable
internal fun ScheduleSummary(row: MobilePersonalUiaSchedule) {
    Text(stringResource(R.string.uia_notes_revision, row.id, row.revision.toString()),
        style = MaterialTheme.typography.titleSmall)
    Text(stringResource(row.kind.scheduleLabel()) + " · " + stringResource(row.status.scheduleLabel()))
    Text(stringResource(R.string.uia_schedule_zone, row.timeZone, row.runs.toString()))
    Text(stringResource(R.string.uia_schedule_until, personalUiaTimestamp(row.expiresAt)))
    row.nextDue?.let { Text(stringResource(R.string.uia_schedule_next, personalUiaTimestamp(it))) }
    row.lastRunAt?.let { Text(stringResource(R.string.uia_schedule_previous, personalUiaTimestamp(it))) }
    Text(stringResource(when (row.lastChange) {
        null -> R.string.uia_schedule_unknown
        true -> R.string.uia_schedule_changed
        false -> R.string.uia_schedule_unchanged
    }))
}

@Composable
internal fun WorkbenchResults(
    result: Outcome?, query: String, archived: Boolean, writable: Boolean, enabled: Boolean,
    onCreate: () -> Unit, onCommand: (Command) -> Unit,
) {
    var search by remember(result) { mutableStateOf(query) }
    var includeArchived by remember(result) { mutableStateOf(archived) }
    val valid = validNoteText(search, query = true)
    when (result) {
        is Outcome.Conflict -> {
            val revision = result.currentRevision
            if (revision == null) Text(stringResource(R.string.uia_notes_conflict_unavailable, result.id))
            else Text(stringResource(R.string.uia_notes_conflict, result.id, revision.toString()))
        }
        is Outcome.Saved -> {
            Text(stringResource(
                if (result.deleted) R.string.uia_notes_deleted else R.string.uia_notes_saved,
                result.id, result.revision.toString(),
            ))
            if (result.replay) Text(stringResource(R.string.uia_notes_replay))
            if (result.currentRevision != result.revision) {
                Text(stringResource(R.string.uia_notes_later, result.currentRevision.toString()))
            }
        }
        is Outcome.Protected -> Text(stringResource(R.string.uia_notes_protected, result.id))
        else -> Unit
    }
    OutlinedTextField(
        value = search, onValueChange = { search = it }, singleLine = true, isError = !valid,
        label = { Text(stringResource(R.string.uia_notes_search)) }, modifier = Modifier.fillMaxWidth(),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!valid) Text(stringResource(R.string.uia_notes_search_rule))
    Row(
        Modifier.fillMaxWidth().toggleable(includeArchived, role = Role.Checkbox) { includeArchived = it },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = includeArchived, onCheckedChange = null)
        Text(stringResource(R.string.uia_notes_include_archived))
    }
    OutlinedButton(enabled = enabled && valid, onClick = { onCommand(Command.Notes(search, includeArchived)) }) {
        Text(stringResource(R.string.uia_notes_fetch))
    }
    OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Scheduled) }) {
        Text(stringResource(R.string.uia_schedule_fetch))
    }
    if (result is Outcome.Notes) {
        if (writable) OutlinedButton(enabled = enabled, onClick = onCreate) {
            Text(stringResource(R.string.uia_notes_new))
        }
        if (search != query || archived != includeArchived) {
            Text(stringResource(R.string.uia_notes_filter_pending))
            return
        }
        if (result.rows.isEmpty()) Text(stringResource(R.string.uia_notes_empty))
        result.rows.forEachIndexed { index, note ->
            HorizontalDivider()
            Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
                NoteSummary(note, showExcerpt = true)
                TextButton(enabled = enabled, onClick = { onCommand(Command.Open(index.toUInt())) }) {
                    Text(stringResource(R.string.uia_notes_open, note.id))
                }
            }
        }
    }
    if (result is Outcome.Scheduled) {
        Text(stringResource(R.string.uia_schedule_read_only))
        if (result.rows.isEmpty()) Text(stringResource(R.string.uia_schedule_empty))
        result.rows.forEach { row ->
            HorizontalDivider()
            ScheduleSummary(row)
        }
    }
    if (result is Outcome.Notes && result.more || result is Outcome.Scheduled && result.more) {
        OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Next) }) {
            Text(stringResource(R.string.uia_notes_next_page))
        }
    }
}
