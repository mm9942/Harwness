package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilterChip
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
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileEvidenceState
import uniffi.harw_mobile_ffi.MobilePersonalUiaNote
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteChange as NoteChange
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteHold as Hold
import uniffi.harw_mobile_ffi.MobilePersonalUiaNoteTargetKind as TargetKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaRun
import uniffi.harw_mobile_ffi.MobilePersonalUiaRunChange as RunChange
import uniffi.harw_mobile_ffi.MobilePersonalUiaRunGap as RunGap
import uniffi.harw_mobile_ffi.MobilePersonalUiaRunOutcome as RunOutcome
import uniffi.harw_mobile_ffi.MobilePersonalUiaRunReport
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

private fun RunChange.runLabel() = when (this) {
    RunChange.BASELINE -> R.string.uia_research_change_baseline
    RunChange.NO_MATCH -> R.string.uia_research_change_no_match
    RunChange.UNCHANGED -> R.string.uia_research_change_unchanged
    RunChange.APPEARED -> R.string.uia_research_change_appeared
    RunChange.REMOVED -> R.string.uia_research_change_removed
    RunChange.CHANGED -> R.string.uia_research_change_changed
}

private fun RunGap.runLabel() = when (this) {
    RunGap.REFUSED -> R.string.uia_research_gap_refused
    RunGap.REDIRECT -> R.string.uia_research_gap_redirect
    RunGap.GONE -> R.string.uia_research_gap_gone
    RunGap.UNREACHABLE -> R.string.uia_research_gap_unreachable
    RunGap.TIMEOUT -> R.string.uia_research_gap_timeout
    RunGap.UNSUPPORTED -> R.string.uia_research_gap_unsupported
    RunGap.TOO_LARGE -> R.string.uia_research_gap_too_large
    RunGap.STALE -> R.string.uia_research_gap_stale
    RunGap.UNTRUSTED -> R.string.uia_research_gap_untrusted
    RunGap.INTERRUPTED -> R.string.uia_research_gap_interrupted
    RunGap.BUDGET_EXHAUSTED -> R.string.uia_research_gap_budget
    RunGap.PENDING_DOMAIN -> R.string.uia_research_gap_domain
}

private fun MobileEvidenceState.runLabel() = when (this) {
    MobileEvidenceState.AVAILABLE -> R.string.uia_research_evidence_available
    MobileEvidenceState.WITHDRAWN -> R.string.uia_research_evidence_withdrawn
    MobileEvidenceState.EXPIRED -> R.string.uia_research_evidence_expired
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

/** What was not checked never carries a word about a change. */
@Composable
private fun UncheckedRun(gap: RunGap) = Text(
    stringResource(R.string.uia_research_unchecked, stringResource(gap.runLabel())),
    color = MaterialTheme.colorScheme.error,
)

@Composable
private fun RunResult(outcome: RunOutcome) {
    when (outcome) {
        is RunOutcome.Delivered -> Text(stringResource(R.string.uia_research_delivered))
        is RunOutcome.Unavailable -> UncheckedRun(outcome.gap)
        is RunOutcome.Checked -> {
            Text(stringResource(outcome.change.runLabel()))
            Text(stringResource(R.string.uia_research_observed, personalUiaTimestamp(outcome.observedAt)))
        }
        is RunOutcome.Measured -> {
            Text(stringResource(outcome.change.runLabel()))
            SelectionContainer { Text(outcome.url) }
            Text(stringResource(R.string.uia_research_observed, personalUiaTimestamp(outcome.observedAt)))
            val earlier = outcome.comparedWith
            Text(if (earlier == null) stringResource(R.string.uia_research_no_earlier)
                else stringResource(R.string.uia_research_compared, earlier))
            Text(stringResource(R.string.uia_research_digest, outcome.digest),
                style = MaterialTheme.typography.bodySmall)
            Text(stringResource(outcome.evidence.runLabel()))
            val excerpt = outcome.excerpt
            if (excerpt == null) Text(stringResource(R.string.uia_research_no_excerpt))
            else {
                Text(stringResource(R.string.uia_research_excerpt), style = MaterialTheme.typography.titleSmall)
                Text(excerpt, modifier = Modifier.padding(start = 12.dp), fontStyle = FontStyle.Italic)
            }
        }
    }
}

@Composable
private fun RunReport(report: MobilePersonalUiaRunReport) {
    Text(stringResource(
        if (report.partial) R.string.uia_research_report_partial else R.string.uia_research_report,
    ), style = MaterialTheme.typography.titleSmall)
    report.findings.forEach { Text(it) }
    report.gaps.forEach { UncheckedRun(it) }
    report.nextStep?.let {
        Text(stringResource(R.string.uia_research_next_step), style = MaterialTheme.typography.titleSmall)
        Text(it)
    }
}

@Composable
private fun RunSummary(row: MobilePersonalUiaRun) {
    Text(stringResource(R.string.uia_research_completed, personalUiaTimestamp(row.completedAt)),
        style = MaterialTheme.typography.titleSmall)
    if (row.dueAt != row.completedAt) {
        Text(stringResource(R.string.uia_research_due, personalUiaTimestamp(row.dueAt)))
    }
    RunResult(row.outcome)
    row.report?.let { RunReport(it) }
}

/** Saving a result needs a second tap on the row that it names. */
@Composable
private fun RunHistory(result: Outcome.Runs, writable: Boolean, enabled: Boolean, onCommand: (Command) -> Unit) {
    var asked by remember(result) { mutableStateOf<Int?>(null) }
    Text(stringResource(R.string.uia_research_title, result.schedule), style = MaterialTheme.typography.titleMedium)
    if (result.rows.isEmpty()) Text(stringResource(R.string.uia_research_empty))
    result.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            RunSummary(row)
            row.savedNote?.let { note ->
                Text(stringResource(R.string.uia_research_note, note))
                TextButton(enabled = enabled, onClick = { onCommand(Command.Notes(note, true)) }) {
                    Text(stringResource(R.string.uia_research_open_note, note))
                }
            }
            val measured = row.outcome as? RunOutcome.Measured
            if (writable && row.canSave && measured != null) {
                if (asked == index) {
                    Text(stringResource(R.string.uia_research_save_question,
                        result.schedule, personalUiaTimestamp(row.completedAt), measured.url))
                    OutlinedButton(enabled = enabled, onClick = { onCommand(Command.SaveRun(index.toUInt())) }) {
                        Text(stringResource(R.string.uia_research_save_confirm))
                    }
                    TextButton(onClick = { asked = null }) {
                        Text(stringResource(R.string.uia_research_save_cancel))
                    }
                } else {
                    TextButton(enabled = enabled, onClick = { asked = index }) {
                        Text(stringResource(R.string.uia_research_save))
                    }
                }
            }
        }
    }
}

private fun TargetKind.noteTargetLabel() = when (this) {
    TargetKind.NOTE -> R.string.uia_note_link_kind_note
    TargetKind.MEMORY -> R.string.uia_note_link_memory
    TargetKind.GOAL -> R.string.uia_note_link_goal
    TargetKind.TASK -> R.string.uia_note_link_task
    TargetKind.RUN -> R.string.uia_note_link_evidence
}

/** Only these can be named as the source of a text. */
private fun TargetKind.canBeSource() = when (this) {
    TargetKind.NOTE, TargetKind.MEMORY, TargetKind.RUN -> true
    TargetKind.GOAL, TargetKind.TASK -> false
}

/** Leads to a list of what this device sees. No name of a target is typed. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun NoteTargetSearch(enabled: Boolean, onSearch: (TargetKind, String) -> Unit) {
    var kind by remember { mutableStateOf(TargetKind.NOTE) }
    var query by remember { mutableStateOf("") }
    val searches = kind == TargetKind.NOTE || kind == TargetKind.MEMORY
    val valid = validNoteText(query, query = true)
    Text(stringResource(R.string.uia_note_link_choose))
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in TargetKind.entries) FilterChip(
            selected = kind == choice, onClick = { kind = choice },
            label = { Text(stringResource(choice.noteTargetLabel())) },
        )
    }
    if (searches) {
        OutlinedTextField(
            value = query, onValueChange = { query = it }, singleLine = true, isError = !valid,
            label = { Text(stringResource(R.string.uia_note_link_search)) }, modifier = Modifier.fillMaxWidth(),
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
        )
        if (!valid) Text(stringResource(R.string.uia_notes_search_rule))
    }
    OutlinedButton(
        enabled = enabled && (!searches || valid), onClick = { onSearch(kind, if (searches) query else "") },
    ) { Text(stringResource(R.string.uia_note_link_show)) }
}

@Composable
internal fun NoteTopics(result: Outcome.Topics, enabled: Boolean, onCommand: (Command) -> Unit) {
    var chosen by remember(result) { mutableStateOf<Int?>(null) }
    Text(stringResource(R.string.uia_note_link_topics), style = MaterialTheme.typography.titleMedium)
    if (!result.available) {
        Text(stringResource(R.string.uia_note_link_topics_unavailable))
        return
    }
    if (result.rows.isEmpty()) Text(stringResource(R.string.uia_note_link_topics_empty))
    result.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        Text(stringResource(R.string.uia_notes_revision, row.title, row.revision.toString()),
            style = MaterialTheme.typography.titleSmall)
        if (row.closed) Text(stringResource(R.string.uia_note_link_topic_closed))
        else if (chosen == index) NoteTargetSearch(enabled) { kind, query ->
            onCommand(Command.TopicTargets(index.toUInt(), kind, query))
        } else TextButton(enabled = enabled, onClick = { chosen = index }) {
            Text(stringResource(R.string.uia_note_link_topic_change))
        }
    }
    if (result.more) OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

/** Every button only asks for a review of the change. */
@Composable
internal fun NoteTargets(result: Outcome.Targets, note: String?, enabled: Boolean, onCommand: (Command) -> Unit) {
    var source by remember(result) { mutableStateOf(false) }
    val topic = result.topic
    if (topic != null) {
        Text(stringResource(R.string.uia_note_link_topic, topic), style = MaterialTheme.typography.titleMedium)
        Text(stringResource(R.string.uia_note_link_topic_rule))
    } else if (note != null) {
        Text(stringResource(R.string.uia_note_link_note, note), style = MaterialTheme.typography.titleMedium)
    }
    Text(stringResource(result.kind.noteTargetLabel()), style = MaterialTheme.typography.titleSmall)
    if (!result.available) Text(stringResource(R.string.uia_note_link_targets_unavailable))
    else if (result.rows.isEmpty()) Text(stringResource(R.string.uia_note_link_targets_empty))
    if (topic == null && result.kind.canBeSource() && result.rows.any { !it.opens }) Row(
        Modifier.fillMaxWidth().toggleable(source, role = Role.Checkbox) { source = it },
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = source, onCheckedChange = null)
        Text(stringResource(R.string.uia_note_link_source), Modifier.weight(1f))
    }
    result.rows.forEachIndexed { index, row ->
        HorizontalDivider()
        Text(row.label, style = MaterialTheme.typography.titleSmall)
        row.detail?.let { Text(if (result.kind == TargetKind.RUN) personalUiaTimestamp(it) else it) }
        if (row.opens) {
            TextButton(enabled = enabled, onClick = { onCommand(Command.OpenTarget(index.toUInt())) }) {
                Text(stringResource(R.string.uia_note_link_runs))
            }
        } else {
            TextButton(enabled = enabled, onClick = { onCommand(Command.LinkTarget(index.toUInt(), source)) }) {
                Text(stringResource(R.string.uia_note_link_use))
            }
            if (topic != null) TextButton(
                enabled = enabled, onClick = { onCommand(Command.UnlinkTarget(index.toUInt())) },
            ) { Text(stringResource(R.string.uia_note_link_unlink)) }
        }
    }
    if (result.more) OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
    HorizontalDivider()
    NoteTargetSearch(enabled) { kind, query -> onCommand(Command.LinkTargets(kind, query)) }
}

/** Mirrors the names that the server accepts for a memory fact. */
private val NoteFactName = Regex("[a-z0-9][a-z0-9-]{0,59}")
internal fun validNoteFactName(value: String) = NoteFactName.matches(value)

@Composable
internal fun NoteSpaces(result: Outcome.Spaces, note: String?, enabled: Boolean, onCommand: (Command) -> Unit) {
    var fact by remember(result) { mutableStateOf("") }
    Text(stringResource(R.string.uia_note_link_remember), style = MaterialTheme.typography.titleMedium)
    if (note != null) Text(stringResource(R.string.uia_note_link_note, note))
    if (!result.available || result.rows.isEmpty()) {
        Text(stringResource(
            if (result.available) R.string.uia_note_link_spaces_empty else R.string.uia_note_link_spaces_unavailable,
        ))
        return
    }
    Text(stringResource(R.string.uia_note_link_remember_needs))
    val valid = validNoteFactName(fact)
    OutlinedTextField(
        value = fact, onValueChange = { fact = it }, singleLine = true, isError = fact.isNotEmpty() && !valid,
        label = { Text(stringResource(R.string.uia_note_link_fact)) }, modifier = Modifier.fillMaxWidth(),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    Text(stringResource(R.string.uia_note_link_fact_rule), style = MaterialTheme.typography.bodySmall)
    result.rows.forEachIndexed { index, space ->
        OutlinedButton(
            enabled = enabled && valid, onClick = { onCommand(Command.RememberNote(index.toUInt(), fact)) },
        ) { Text(stringResource(R.string.uia_note_link_remember_in, space)) }
    }
}

@Composable
internal fun DraftTaskForm(enabled: Boolean, onCommand: (Command) -> Unit) {
    var objective by remember { mutableStateOf("") }
    val valid = objective.isEmpty() || validOwnerText(objective, 512, multiline = false)
    Text(stringResource(R.string.uia_note_link_task_needs))
    OutlinedTextField(
        value = objective, onValueChange = { objective = it }, singleLine = true, isError = !valid,
        label = { Text(stringResource(R.string.uia_note_link_objective)) }, modifier = Modifier.fillMaxWidth(),
    )
    Text(stringResource(R.string.uia_note_link_objective_rule), style = MaterialTheme.typography.bodySmall)
    OutlinedButton(
        enabled = enabled && valid, onClick = { onCommand(Command.MakeTask(objective.takeIf { it.isNotEmpty() })) },
    ) { Text(stringResource(R.string.owner_preview)) }
}

/** The whole change in words, for its review and after a refusal. Any other
 * change is described by the review of notes and has no text here. */
@Composable
internal fun linkChangeText(change: NoteChange, id: String, revision: String): String {
    val lines = mutableListOf<String>()
    val topic = change is NoteChange.Link && change.topic || change is NoteChange.Unlink && change.topic
    val subject = stringResource(if (topic) R.string.uia_note_link_topic else R.string.uia_note_link_note, id)
    val named = stringResource(R.string.uia_notes_revision, subject, revision)
    when (change) {
        is NoteChange.Link -> {
            lines += stringResource(R.string.uia_note_link_add)
            lines += named
            lines += stringResource(R.string.uia_note_link_target,
                stringResource(change.kind.noteTargetLabel()), change.label)
            if (change.source) lines += stringResource(R.string.uia_note_link_source)
        }
        is NoteChange.Unlink -> {
            val label = change.label
            val kind = change.kind?.noteTargetLabel() ?: R.string.uia_note_link_job
            lines += stringResource(R.string.uia_note_link_unlink)
            lines += named
            lines += when {
                label == null -> stringResource(R.string.uia_note_link_deleted)
                change.listed -> stringResource(R.string.uia_note_link_listed, label, stringResource(kind))
                else -> stringResource(R.string.uia_note_link_target, stringResource(kind), label)
            }
        }
        is NoteChange.Remember -> {
            lines += stringResource(R.string.uia_note_link_remember)
            lines += named
            lines += stringResource(R.string.uia_note_link_fact_in, change.fact, change.space)
            lines += stringResource(R.string.uia_note_link_remember_needs)
        }
        is NoteChange.Task -> {
            val objective = change.objective
            lines += stringResource(R.string.uia_note_link_make_task)
            lines += named
            lines += objective ?: stringResource(R.string.uia_note_link_objective_rule)
            lines += stringResource(R.string.uia_note_link_task_needs)
        }
        else -> lines += named
    }
    return lines.joinToString("\n")
}

@Composable
internal fun HeldNoteChange(result: Outcome.ChangeHeld) {
    Text(linkChangeText(result.change, result.id, result.revision.toString()))
    Text(stringResource(when (result.reason) {
        Hold.PROTECTED -> R.string.uia_note_link_held_protected
        Hold.UNAVAILABLE -> R.string.uia_note_link_held_unavailable
        Hold.UNFINISHED -> R.string.uia_note_link_held_unfinished
    }), color = MaterialTheme.colorScheme.error)
}

/** [topic]: a saved change or a conflict belongs to a research topic. */
@Composable
internal fun WorkbenchResults(
    result: Outcome?, query: String, archived: Boolean, writable: Boolean, enabled: Boolean,
    onCreate: () -> Unit, onCommand: (Command) -> Unit, topic: Boolean = false,
) {
    var search by remember(result) { mutableStateOf(query) }
    var includeArchived by remember(result) { mutableStateOf(archived) }
    val valid = validNoteText(search, query = true)
    when (result) {
        is Outcome.Conflict -> {
            val revision = result.currentRevision
            if (topic) Text(stringResource(R.string.owner_conflict))
            else if (revision == null) Text(stringResource(R.string.uia_notes_conflict_unavailable, result.id))
            else Text(stringResource(R.string.uia_notes_conflict, result.id, revision.toString()))
        }
        is Outcome.Saved -> {
            if (topic) Text(stringResource(R.string.uia_note_link_topic_saved, result.revision.toString()))
            else Text(stringResource(
                if (result.deleted) R.string.uia_notes_deleted else R.string.uia_notes_saved,
                result.id, result.revision.toString(),
            ))
            if (result.replay) Text(stringResource(R.string.uia_notes_replay))
            if (result.currentRevision != result.revision) {
                Text(stringResource(R.string.uia_notes_later, result.currentRevision.toString()))
            }
        }
        is Outcome.Protected -> Text(stringResource(R.string.uia_notes_protected, result.id))
        is Outcome.RunSaved -> {
            Text(stringResource(R.string.uia_research_saved, result.note, result.revision.toString()))
            if (result.replay) Text(stringResource(R.string.uia_research_replayed))
            TextButton(enabled = enabled, onClick = { onCommand(Command.Notes(result.note, true)) }) {
                Text(stringResource(R.string.uia_research_open_note, result.note))
            }
        }
        is Outcome.RunRefused -> Text(stringResource(R.string.uia_research_refused, result.schedule))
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
        result.rows.forEachIndexed { index, row ->
            HorizontalDivider()
            ScheduleSummary(row)
            if (row.runs.toInt() > 0) {
                TextButton(enabled = enabled, onClick = { onCommand(Command.Open(index.toUInt())) }) {
                    Text(stringResource(R.string.uia_research_open, row.id))
                }
            }
        }
    }
    if (result is Outcome.Runs) RunHistory(result, writable, enabled, onCommand)
    if (result is Outcome.Notes && result.more || result is Outcome.Scheduled && result.more ||
        result is Outcome.Runs && result.more
    ) {
        OutlinedButton(enabled = enabled, onClick = { onCommand(Command.Next) }) {
            Text(stringResource(R.string.uia_notes_next_page))
        }
    }
}
