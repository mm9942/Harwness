package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material3.DatePicker
import androidx.compose.material3.DatePickerDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberDatePickerState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshots.SnapshotStateList
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import java.time.Instant
import java.time.LocalDate
import java.time.LocalDateTime
import java.time.ZoneId
import java.time.ZoneOffset
import java.time.format.DateTimeFormatter
import java.time.format.ResolverStyle
import java.util.Locale
import uniffi.harw_mobile_ffi.MobileGoalDraftState as DraftState
import uniffi.harw_mobile_ffi.MobileGoalInput
import uniffi.harw_mobile_ffi.MobileGoalPriority
import uniffi.harw_mobile_ffi.MobilePlanningItem
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

private const val GoalTextBytes = 512
private const val GoalCriteria = 16
private const val GoalDependencies = 8
private val goalTime = DateTimeFormatter.ofPattern("uuuu-MM-dd HH:mm", Locale.ROOT)
    .withResolverStyle(ResolverStyle.STRICT)

/** Null for a time that does not exist or exists twice in this zone. The zone
 * comes from the system and can also be an offset such as GMT+01:00. */
internal fun goalInstant(text: String, zone: String): Instant? = runCatching {
    if (text.length != 16) return null
    val date = LocalDateTime.parse(text, goalTime)
    val offset = ZoneId.of(zone).rules.getValidOffsets(date).singleOrNull() ?: return null
    date.toInstant(offset)
}.getOrNull()

/** Every part follows the rule of the host. A part that is still the shown one
 * needs no check: it is not sent, and it can hold a hidden placeholder. */
internal fun validGoalInput(goal: MobileGoalInput, shown: MobileGoalInput?): Boolean {
    fun line(text: String) = validOwnerText(text, GoalTextBytes, multiline = false)
    fun distinct(rows: List<String>, most: Int) = rows.size <= most && rows.distinct().size == rows.size
    return (goal.statement == shown?.statement || line(goal.statement)) &&
        (goal.criteria == shown?.criteria ||
            distinct(goal.criteria, GoalCriteria) && goal.criteria.all(::line)) &&
        (goal.dependsOn == shown?.dependsOn ||
            distinct(goal.dependsOn, GoalDependencies) && goal.dependsOn.all(::validNoteId))
}

/** What the owner typed for one goal. `target` is the exact shown goal, or null
 * for a new draft. */
internal class GoalForm(
    val target: String?, val start: MobileGoalInput, val zone: String = ZoneId.systemDefault().id,
) {
    // Minute precision. Left as it is, it means the stored date and not its
    // rounded form.
    private val shownDue = start.dueAt?.let { stored ->
        runCatching { goalTime.withZone(ZoneId.of(zone)).format(Instant.parse(stored)) }.getOrDefault(stored)
    }.orEmpty()
    var text by mutableStateOf(start.statement)
    var priority by mutableStateOf(start.priority)
    var dueText by mutableStateOf(shownDue)
    val criteria = mutableStateListOf<String>().apply { addAll(start.criteria) }
    val dependencies = mutableStateListOf<String>().apply { addAll(start.dependsOn) }

    val edited: Boolean
        get() = text != start.statement || priority != start.priority || dueText != shownDue ||
            criteria.toList() != start.criteria || dependencies.toList() != start.dependsOn

    fun dueValid() = dueText == shownDue || dueText.isBlank() || goalInstant(dueText, zone) != null

    private fun dueAt(): String? = when {
        dueText == shownDue -> start.dueAt
        dueText.isBlank() -> null
        else -> goalInstant(dueText, zone)?.toString()
    }

    /** The complete goal, or null if a part of it is not valid. */
    fun input(): MobileGoalInput? {
        if (!dueValid()) return null
        val goal = MobileGoalInput(text, priority, dueAt(), criteria.toList(), dependencies.toList())
        return goal.takeIf { validGoalInput(it, start.takeIf { target != null }) }
    }
}

/** Outlives the short pages of one owner window and ends with that window. */
internal class GoalForms {
    var open by mutableStateOf<GoalForm?>(null)
}

private fun MobilePlanningItem.target() = "$alias:$revision"

/** Null if this goal cannot be changed from here. */
internal fun MobilePlanningItem.goalForm(): GoalForm? = details?.takeIf { it.canEdit }?.let {
    GoalForm(target(), MobileGoalInput(text, it.priority, it.dueAt, it.criteria, it.dependsOn))
}

internal fun planningStatus(status: String) = when (status) {
    "draft" -> R.string.owner_status_draft
    "active" -> R.string.owner_status_active
    "blocked" -> R.string.owner_status_blocked
    "achieved" -> R.string.owner_status_achieved
    "abandoned" -> R.string.owner_status_abandoned
    "superseded" -> R.string.owner_status_superseded
    "ready" -> R.string.owner_status_ready
    "in_progress" -> R.string.owner_status_running
    "completed" -> R.string.owner_status_completed
    "invalidated" -> R.string.owner_status_invalid
    else -> R.string.uia_management_unavailable
}

@Composable
private fun planningLabel(item: MobilePlanningItem, goal: Boolean): String {
    val target = stringResource(if (goal) R.string.owner_goal else R.string.owner_task)
    val version = stringResource(R.string.uia_notes_revision, item.alias, item.revision.toString())
    val status = stringResource(planningStatus(item.status))
    return "$target · $version\n$status"
}

@StringRes
private fun priorityLabel(priority: MobileGoalPriority?) = when (priority) {
    null -> R.string.uia_goals_priority_none
    MobileGoalPriority.LOW -> R.string.uia_goals_priority_low
    MobileGoalPriority.NORMAL -> R.string.uia_goals_priority_normal
    MobileGoalPriority.HIGH -> R.string.uia_goals_priority_high
}

@Composable
private fun dueLabel(due: String?): String =
    if (due == null) stringResource(R.string.uia_goals_due_none) else personalUiaTimestamp(due)

private fun List<String>.bullets() = joinToString("\n") { "• $it" }

@Composable
private fun criteriaText(rows: List<String>): String =
    if (rows.isEmpty()) stringResource(R.string.uia_goals_criteria_none)
    else stringResource(R.string.uia_goals_criteria) + "\n" + rows.bullets()

@Composable
private fun dependsText(rows: List<String>): String =
    if (rows.isEmpty()) stringResource(R.string.uia_goals_depends_none)
    else stringResource(R.string.uia_goals_depends) + "\n" + rows.bullets()

@Composable
private fun goalParts(goal: MobileGoalInput): String = listOf(
    stringResource(R.string.uia_goals_priority, stringResource(priorityLabel(goal.priority))),
    stringResource(R.string.uia_goals_due, dueLabel(goal.dueAt)),
    criteriaText(goal.criteria),
    dependsText(goal.dependsOn),
).joinToString("\n")

/** The whole goal, equal in every view and confirmation. Parts that the server
 * did not report are left out and never shown as not set. */
@Composable
private fun goalText(item: MobilePlanningItem): String {
    val head = planningLabel(item, true) + "\n" + item.text
    val details = item.details
    if (details == null) return head
    val rows = mutableListOf(head, goalParts(
        MobileGoalInput(item.text, details.priority, details.dueAt, details.criteria, details.dependsOn),
    ))
    val hidden = details.criteriaTotal.toInt() - details.criteria.size
    if (hidden > 0) rows += stringResource(R.string.uia_goals_more_criteria, hidden.toString())
    if (details.dependsOn.size == GoalDependencies) rows += stringResource(R.string.uia_goals_depends_limit)
    return rows.joinToString("\n")
}

@Composable
private fun GoalList(
    @StringRes title: Int, @StringRes add: Int, @StringRes field: Int,
    rows: SnapshotStateList<String>, limit: Int, writable: Boolean, valid: (String) -> Boolean,
) {
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
    if (!writable) {
        if (rows.isNotEmpty()) Text(rows.bullets())
        Text(stringResource(R.string.uia_goals_list_locked))
        return
    }
    rows.forEachIndexed { index, row ->
        OutlinedTextField(
            value = row, singleLine = true,
            onValueChange = { if (index < rows.size) rows[index] = it },
            label = { Text(stringResource(field)) },
            isError = row.isNotEmpty() && !valid(row), modifier = Modifier.fillMaxWidth(),
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
        )
        // A second tap before the next frame must not remove the following entry.
        TextButton(onClick = { if (rows.getOrNull(index) == row) rows.removeAt(index) }) {
            Text(stringResource(R.string.uia_goals_row_remove))
        }
    }
    OutlinedButton(enabled = rows.size < limit, onClick = { if (rows.size < limit) rows.add("") }) {
        Text(stringResource(add))
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun DueDatePicker(current: Instant?, zone: String, onPicked: (LocalDate) -> Unit, onClose: () -> Unit) {
    val start = remember {
        val today = Instant.now().atZone(ZoneId.of(zone))
        // The calendar accepts only a limited range of years.
        val shown = current?.atZone(ZoneId.of(zone))
            ?.takeIf { it.year in today.year - 50..today.year + 50 } ?: today
        shown.toLocalDate().atStartOfDay(ZoneOffset.UTC).toInstant().toEpochMilli()
    }
    val date = rememberDatePickerState(initialSelectedDateMillis = start)
    DatePickerDialog(
        onDismissRequest = onClose,
        confirmButton = {
            TextButton(enabled = date.selectedDateMillis != null, onClick = {
                date.selectedDateMillis?.let {
                    onPicked(Instant.ofEpochMilli(it).atZone(ZoneOffset.UTC).toLocalDate())
                }
            }) { Text(stringResource(R.string.uia_topics_pick_date)) }
        },
        dismissButton = { TextButton(onClick = onClose) { Text(stringResource(R.string.common_cancel)) } },
    ) {
        CompositionLocalProvider(LocalSaveableStateRegistry provides null) { DatePicker(state = date) }
    }
}

/** `row` is the shown goal that this form changes, or null for a new draft. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun GoalEditor(
    form: GoalForm, row: MobilePlanningItem?, actions: OwnerActions, onPreview: (MobileGoalInput) -> Unit,
) {
    var picking by remember(form) { mutableStateOf(false) }
    val writable = row == null || row.editable
    OutlinedTextField(
        value = form.text, onValueChange = { form.text = it }, singleLine = true, enabled = writable,
        label = { Text(stringResource(R.string.uia_goals_text_field)) }, modifier = Modifier.fillMaxWidth(),
        isError = writable && form.text.isNotEmpty() && !validOwnerText(form.text, GoalTextBytes, multiline = false),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    Text(stringResource(R.string.uia_goals_priority, stringResource(priorityLabel(form.priority))))
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in listOf<MobileGoalPriority?>(null) + MobileGoalPriority.entries) {
            FilterChip(
                selected = form.priority == choice, onClick = { form.priority = choice },
                label = { Text(stringResource(priorityLabel(choice))) },
            )
        }
    }
    OutlinedTextField(
        value = form.dueText, onValueChange = { form.dueText = it }, singleLine = true,
        label = { Text(stringResource(R.string.uia_goals_due_field, form.zone)) },
        modifier = Modifier.fillMaxWidth(), isError = !form.dueValid(),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!form.dueValid()) Text(stringResource(R.string.uia_goals_due_invalid))
    OutlinedButton(onClick = { picking = true }) { Text(stringResource(R.string.uia_topics_pick_date)) }
    if (form.dueText.isNotEmpty()) TextButton(onClick = { form.dueText = "" }) {
        Text(stringResource(R.string.uia_goals_due_clear))
    }
    GoalList(
        R.string.uia_goals_criteria, R.string.uia_goals_criteria_add, R.string.uia_goals_criteria,
        form.criteria, GoalCriteria, row?.details?.canEditCriteria != false,
    ) { validOwnerText(it, GoalTextBytes, multiline = false) }
    GoalList(
        R.string.uia_goals_depends, R.string.uia_goals_depends_add, R.string.uia_goals_depends_field,
        form.dependencies, GoalDependencies, row?.details?.canEditDependencies != false, ::validNoteId,
    )
    Text(stringResource(R.string.uia_goals_form_rule))
    Text(stringResource(R.string.uia_goals_effect))
    val goal = form.input()
    OutlinedButton(enabled = goal != null && goal != form.start && actions.canChange, onClick = {
        form.input()?.let(onPreview)
    }) { Text(stringResource(R.string.owner_preview)) }
    if (picking) DueDatePicker(goalInstant(form.dueText, form.zone), form.zone, onPicked = {
        picking = false
        form.dueText = "$it 23:59"
    }, onClose = { picking = false })
}

/** A form opens only on the exact goal that it was started from. */
@Composable
private fun OpenGoalForm(
    form: GoalForm, row: MobilePlanningItem?, fits: Boolean, actions: OwnerActions,
    onPreview: (MobileGoalInput) -> Unit,
) {
    val edited = form.edited
    // The page can be a new one with the entries of the former page.
    LaunchedEffect(form, edited) { actions.changed(edited) }
    if (fits) {
        row?.let { Text(planningLabel(it, true)) }
        GoalEditor(form, row, actions, onPreview)
    } else {
        Text(stringResource(R.string.uia_goals_form_outdated))
        val due = form.dueText.ifBlank { stringResource(R.string.uia_goals_due_none) }
        val typed = listOf(
            form.text,
            stringResource(R.string.uia_goals_priority, stringResource(priorityLabel(form.priority))),
            stringResource(R.string.uia_goals_due, due),
            criteriaText(form.criteria),
            dependsText(form.dependencies),
        ).joinToString("\n")
        SelectionContainer { Text(typed) }
    }
    TextButton(onClick = {
        actions.goals.open = null
        actions.changed(false)
    }) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
private fun EditGoalButton(row: MobilePlanningItem, actions: OwnerActions) {
    if (row.details?.canEdit != true) return
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.goals.open = row.goalForm()
    }) { Text(stringResource(R.string.uia_goals_edit)) }
}

@StringRes
internal fun goalDraftStatus(state: DraftState) = when (state) {
    DraftState.UNSUPPORTED -> R.string.uia_goals_state_unsupported
    DraftState.NOT_RELEASED -> R.string.uia_goals_state_not_released
    DraftState.EMPTY -> R.string.uia_goals_state_empty
    DraftState.OPEN -> R.string.uia_goals_state_open
    DraftState.ACTIVATED -> R.string.uia_goals_state_activated
    DraftState.UNCLEAR -> R.string.uia_goals_state_unclear
}

@Composable
internal fun GoalDraftView(result: Outcome.GoalDraft, actions: OwnerActions) {
    val draft = result.draft
    val form = actions.goals.open
    if (form != null) {
        val row = draft?.takeIf { it.details?.canEdit == true && it.target() == form.target }
        val fits = if (form.target == null) result.canCreate else row != null
        OpenGoalForm(form, row, fits, actions) {
            actions.load(if (form.target == null) Command.PreviewGoalCreate(it) else Command.PreviewGoalEdit(it))
        }
        return
    }
    Text(stringResource(goalDraftStatus(result.state)))
    if (result.state == DraftState.ACTIVATED) Text(stringResource(R.string.uia_goals_release_renew))
    if (draft != null) {
        Text(goalText(draft))
        EditGoalButton(draft, actions)
    }
    if (result.canActivate) {
        OutlinedButton(enabled = actions.canChange, onClick = { actions.load(Command.PreviewGoalActivate) }) {
            Text(stringResource(R.string.uia_goals_activate))
        }
    } else if (result.state == DraftState.OPEN) {
        Text(stringResource(
            if (result.current == null) R.string.uia_goals_blocked_by_other else R.string.uia_goals_activate_locked,
        ))
    }
    if (result.canCreate) OutlinedButton(enabled = actions.canChange, onClick = {
        actions.goals.open = GoalForm(null, MobileGoalInput("", null, null, emptyList(), emptyList()))
    }) { Text(stringResource(R.string.uia_goals_create)) }
    result.current?.let {
        HorizontalDivider()
        Text(stringResource(R.string.uia_goals_current_title), style = MaterialTheme.typography.titleSmall)
        Text(goalText(it))
    }
    if (result.state != DraftState.UNSUPPORTED) Text(stringResource(R.string.uia_goals_effect))
}

@Composable
private fun ConfirmGoal(summary: String, actions: OwnerActions) {
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.ConfirmPlan, summary)
    }) { Text(stringResource(R.string.owner_review)) }
}

@Composable
internal fun GoalPreviewView(result: Outcome.GoalPreview, actions: OwnerActions) {
    val goal = result.goal
    val former = result.former
    val shown = former?.details
    val rows = mutableListOf<String>()
    if (former == null || shown == null) {
        rows += goal.statement + "\n" + goalParts(goal)
    } else {
        rows += planningLabel(former, true) + "\n" + former.text
        if (goal.statement != former.text) rows += stringResource(R.string.owner_plan_replace, goal.statement)
        if (goal.priority != shown.priority) {
            val old = stringResource(priorityLabel(shown.priority))
            val new = stringResource(priorityLabel(goal.priority))
            rows += stringResource(R.string.uia_goals_priority, stringResource(R.string.uia_goals_change, old, new))
        }
        if (goal.dueAt != shown.dueAt) {
            val old = dueLabel(shown.dueAt)
            val new = dueLabel(goal.dueAt)
            rows += stringResource(R.string.uia_goals_due, stringResource(R.string.uia_goals_change, old, new))
        }
        if (goal.criteria != shown.criteria) rows += stringResource(
            R.string.uia_goals_change, criteriaText(shown.criteria) + "\n", "\n" + criteriaText(goal.criteria),
        )
        if (goal.dependsOn != shown.dependsOn) rows += stringResource(
            R.string.uia_goals_change, dependsText(shown.dependsOn) + "\n", "\n" + dependsText(goal.dependsOn),
        )
        rows += stringResource(R.string.uia_goals_unchanged)
    }
    rows += stringResource(R.string.uia_goals_effect)
    // A change of the draft does not end the release.
    if (result.current) rows += stringResource(R.string.owner_plan_effect)
    ConfirmGoal(rows.joinToString("\n\n"), actions)
}

@Composable
internal fun GoalActivationView(result: Outcome.GoalActivation, actions: OwnerActions) {
    val former = result.replaces
    // The confirmation shows only this text, so it holds both goals in full.
    val rows = listOf(
        stringResource(R.string.uia_goals_becomes_current) + "\n" + goalText(result.goal),
        if (former == null) stringResource(R.string.uia_goals_replaces_none)
        else stringResource(R.string.uia_goals_is_replaced) + "\n" + goalText(former),
        stringResource(R.string.uia_goals_effect),
    )
    ConfirmGoal(rows.joinToString("\n\n"), actions)
}

@Composable
internal fun PlanningView(result: Outcome.Plan, actions: OwnerActions) {
    var editing by remember { mutableStateOf<MobilePlanningItem?>(null) }
    var replacement by remember { mutableStateOf("") }
    val form = actions.goals.open
    if (form != null) {
        val row = result.goal?.takeIf { it.details?.canEdit == true && it.target() == form.target }
        OpenGoalForm(form, row, fits = row != null, actions) { actions.load(Command.PreviewGoalEdit(it)) }
        return
    }
    if (result.goal == null && result.plan == null) Text(stringResource(R.string.owner_plan_empty))
    val draft = editing
    if (draft != null) {
        Text(planningLabel(draft, draft === result.goal))
        Text(draft.text)
        val valid = validOwnerText(replacement, 512, multiline = false)
        OutlinedTextField(
            value = replacement, singleLine = true,
            onValueChange = { replacement = it; actions.changed(it != draft.text) },
            label = { Text(stringResource(R.string.owner_replacement)) },
            modifier = Modifier.fillMaxWidth(), isError = !valid,
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
        )
        if (!valid) Text(stringResource(R.string.owner_plan_limit))
        OutlinedButton(enabled = valid && actions.canChange && replacement != draft.text, onClick = {
            if (draft === result.goal) actions.load(Command.PreviewGoal(replacement))
            else {
                val index = result.tasks.indexOfFirst { it === draft }
                if (index >= 0) actions.load(Command.PreviewTask(index.toUInt(), replacement))
            }
        }) { Text(stringResource(R.string.owner_preview)) }
        TextButton(onClick = {
            replacement = ""
            editing = null
            actions.changed(false)
        }) { Text(stringResource(R.string.uia_notes_discard)) }
        return
    }

    @Composable
    fun item(row: MobilePlanningItem, task: Int?) {
        HorizontalDivider()
        if (task == null) {
            Text(goalText(row))
            Text(stringResource(
                if (row.details == null) R.string.uia_goals_details_unsupported else R.string.uia_goals_effect,
            ))
            EditGoalButton(row, actions)
        } else {
            Text(planningLabel(row, false))
            Text(row.text)
        }
        // Without its details only the text of a goal can change.
        if (row.editable && row.details == null) OutlinedButton(enabled = actions.canChange, onClick = {
            editing = row
            replacement = row.text
        }) { Text(stringResource(R.string.owner_edit)) }
        if (row.blockable) OutlinedButton(enabled = actions.canChange, onClick = {
            actions.load(if (task == null) Command.PreviewGoal(null) else Command.PreviewTask(task.toUInt(), null))
        }) { Text(stringResource(R.string.owner_block_preview)) }
    }
    result.goal?.let { item(it, null) }
    result.plan?.let {
        HorizontalDivider()
        Text(stringResource(R.string.owner_plan, it.alias, it.revision.toString(), it.completed.toString(), it.total.toString()))
        Text(it.statement)
    }
    result.tasks.forEachIndexed { index, task -> item(task, index) }
    if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

@Composable
internal fun PlanningPreview(result: Outcome.Preview, actions: OwnerActions) {
    val label = planningLabel(result.target, result.goal)
    val warning = stringResource(R.string.owner_plan_effect)
    val change = result.replacement?.let { stringResource(R.string.owner_plan_replace, it) }
        ?: stringResource(R.string.owner_plan_block)
    val summary = "$label\n${result.target.text}\n\n$change\n\n$warning"
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.ConfirmPlan, summary)
    }) { Text(stringResource(R.string.owner_review)) }
}
