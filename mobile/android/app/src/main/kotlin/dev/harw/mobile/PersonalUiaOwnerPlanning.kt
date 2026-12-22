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
import uniffi.harw_mobile_ffi.MobilePlanningItem
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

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

@Composable
internal fun PlanningView(result: Outcome.Plan, actions: OwnerActions) {
    var editing by remember { mutableStateOf<MobilePlanningItem?>(null) }
    var replacement by remember { mutableStateOf("") }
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
        Text(planningLabel(row, task == null))
        Text(row.text)
        if (row.editable) OutlinedButton(enabled = actions.canChange, onClick = {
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
