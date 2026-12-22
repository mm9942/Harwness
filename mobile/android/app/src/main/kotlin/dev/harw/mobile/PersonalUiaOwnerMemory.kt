package dev.harw.mobile

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.text.KeyboardOptions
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
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileMemoryAccess
import uniffi.harw_mobile_ffi.MobileMemoryRight as Right
import uniffi.harw_mobile_ffi.MobileMemoryRow
import uniffi.harw_mobile_ffi.MobileMemorySource
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome

private val factId = Regex("[a-z0-9][a-z0-9-]{0,59}")
internal fun validMemoryId(value: String) = factId.matches(value)

internal fun List<MobileMemorySource>.selectedReads() = indices
    .filter { this[it].readPosition != null }.sortedBy { this[it].readPosition }.map { it.toUInt() }

internal fun List<UInt>.toggleRead(source: UInt): List<UInt> = when {
    source in this -> this - source
    size >= 8 -> this
    else -> this + source
}

@Composable
private fun memoryRights(access: MobileMemoryAccess): String {
    val rights = mutableListOf<String>()
    if (access.view) rights.add(stringResource(R.string.memory_view))
    if (access.save) rights.add(stringResource(R.string.memory_edit))
    if (access.forget) rights.add(stringResource(R.string.memory_forget))
    if (access.select) rights.add(stringResource(R.string.memory_select))
    if (access.revoke) rights.add(stringResource(R.string.memory_revoke))
    return if (rights.isEmpty()) stringResource(R.string.memory_metadata)
        else stringResource(R.string.memory_rights, rights.joinToString(" · "))
}

@Composable
private fun MemoryText(text: String, onChange: (String) -> Unit) {
    val valid = validOwnerText(text, 3072, multiline = true)
    OutlinedTextField(
        value = text, onValueChange = onChange, modifier = Modifier.fillMaxWidth(),
        minLines = 3, maxLines = 8, label = { Text(stringResource(R.string.memory_body)) },
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false), isError = !valid && text.isNotEmpty(),
    )
    if (!valid) Text(stringResource(R.string.memory_limit))
}

@Composable
private fun CreateMemory(
    source: MobileMemorySource, index: UInt, actions: OwnerActions, onBack: () -> Unit,
) {
    var id by remember { mutableStateOf("") }
    var body by remember { mutableStateOf("") }
    Text(stringResource(R.string.memory_add, source.space))
    OutlinedTextField(
        value = id, onValueChange = { id = it; actions.changed(body.isNotEmpty() || it.isNotEmpty()) },
        modifier = Modifier.fillMaxWidth(), singleLine = true,
        label = { Text(stringResource(R.string.memory_id)) },
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
        isError = id.isNotEmpty() && !validMemoryId(id),
    )
    Text(stringResource(R.string.memory_id_rule))
    MemoryText(body) {
        body = it
        actions.changed(id.isNotEmpty() || it.isNotEmpty())
    }
    val summary = stringResource(R.string.memory_create, source.space, id)
    OutlinedButton(
        enabled = actions.canChange && validMemoryId(id) && validOwnerText(body, 3072, multiline = true),
        onClick = { actions.review(Command.Create(index, id, body), "$summary\n\n$body") },
    ) { Text(stringResource(R.string.owner_review)) }
    TextButton(onClick = onBack) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
internal fun MemorySources(result: Outcome.Sources, actions: OwnerActions) {
    if (result.partial) Text(stringResource(R.string.memory_partial))
    var adding by remember { mutableStateOf<Int?>(null) }
    val target = adding
    if (target != null) {
        CreateMemory(result.sources[target], target.toUInt(), actions) {
            actions.changed(false)
            adding = null
        }
        return
    }
    val initialRead = remember { result.sources.selectedReads() }
    val initialWrite = remember { result.sources.indexOfFirst { it.selectedWrite }.takeIf { it >= 0 }?.toUInt() }
    var read by remember { mutableStateOf(initialRead) }
    var write by remember { mutableStateOf(initialWrite) }
    var query by remember { mutableStateOf("") }
    val changed = read != initialRead || write != initialWrite
    fun update(nextRead: List<UInt>, nextWrite: UInt?) {
        read = nextRead
        write = nextWrite
        actions.changed(nextRead != initialRead || nextWrite != initialWrite)
    }
    Text(memoryRights(result.access))
    if (!result.access.view) Text(stringResource(R.string.memory_text_hidden))
    OutlinedTextField(
        value = query, onValueChange = { query = it }, singleLine = true,
        modifier = Modifier.fillMaxWidth(), enabled = !changed,
        label = { Text(stringResource(R.string.memory_search)) },
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    if (!validNoteText(query, query = true)) Text(stringResource(R.string.uia_notes_search_rule))
    OutlinedButton(enabled = !changed && validNoteText(query, query = true), onClick = {
        actions.load(Command.Search(query))
    }) { Text(stringResource(R.string.memory_list)) }
    val none = stringResource(R.string.owner_unset)
    val version = stringResource(R.string.memory_profile, result.revision.toString())
    val ordered = read.joinToString(" → ") { result.sources[it.toInt()].space }.ifEmpty { none }
    val destination = write?.let { result.sources[it.toInt()].space } ?: none
    val summary = stringResource(R.string.memory_selection, ordered, destination)
    Text(version)
    Text(summary)
    if (result.access.select) Text(stringResource(R.string.memory_selection_hint))
    result.sources.forEachIndexed { index, source ->
        val position = index.toUInt()
        val order = read.indexOf(position)
        val kind = stringResource(when {
            source.project -> R.string.memory_project
            source.shared -> R.string.memory_shared
            else -> R.string.memory_personal
        })
        val state = stringResource(if (source.online) R.string.memory_online else R.string.memory_offline)
        HorizontalDivider()
        Text("${source.space} · $kind · $state", style = MaterialTheme.typography.titleSmall)
        if (result.access.select && !source.project) {
            TextButton(
                enabled = actions.canChange && (order >= 0 || read.size < 8),
                onClick = { update(read.toggleRead(position), write) },
            ) {
                Text(if (order < 0) stringResource(R.string.memory_add_read)
                    else stringResource(R.string.memory_remove_read, (order + 1).toString()))
            }
            if (source.writable || position == write) {
                TextButton(enabled = actions.canChange, onClick = {
                    update(read, if (position == write) null else position)
                }) { Text(stringResource(if (position == write) R.string.memory_clear_write else R.string.memory_set_write)) }
            }
        }
        if (!source.project && source.selectedWrite && source.writable && result.access.save) OutlinedButton(
            enabled = actions.canChange && !changed, onClick = { adding = index },
        ) { Text(stringResource(R.string.memory_add, source.space)) }
    }
    if (changed) {
        HorizontalDivider()
        Text(summary)
        val confirm = stringResource(R.string.memory_select_confirm)
        OutlinedButton(enabled = actions.canChange, onClick = {
            actions.review(Command.Select(read, write), "$confirm\n$version\n$summary")
        }) { Text(stringResource(R.string.owner_review)) }
        TextButton(onClick = { update(initialRead, initialWrite) }) { Text(stringResource(R.string.uia_notes_discard)) }
    }
}

@Composable
internal fun MemoryRecords(result: Outcome.Records, actions: OwnerActions) {
    if (result.partial) Text(stringResource(R.string.memory_partial))
    Text(memoryRights(result.access))
    if (!result.partial && result.rows.isEmpty()) Text(stringResource(R.string.memory_empty))
    var selected by remember { mutableStateOf<Int?>(null) }
    val index = selected
    if (index != null) {
        MemoryDetails(result.rows[index], index.toUInt(), null, result.access, actions) {
            selected = null
            actions.changed(false)
        }
        return
    }
    result.rows.forEachIndexed { position, row ->
        HorizontalDivider()
        Text(memorySummary(row))
        OutlinedButton(onClick = {
            if (result.access.view) actions.load(Command.Get(position.toUInt())) else selected = position
        }) { Text(stringResource(if (result.access.view) R.string.memory_open else R.string.memory_metadata)) }
    }
    if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

@Composable
private fun memorySummary(row: MobileMemoryRow): String {
    val id = "${row.space}/${row.fact}"
    val label = stringResource(R.string.uia_notes_revision, id, row.revision.toString())
    val stamp = personalUiaTimestamp(row.updated)
    val kind = if (row.project) stringResource(R.string.memory_project) + "\n" else ""
    return "$kind$label\n$stamp"
}

@Composable
internal fun MemoryRecord(result: Outcome.Record, actions: OwnerActions) {
    Text(memoryRights(result.access))
    MemoryDetails(result.row, 0u, result.text, result.access, actions, null)
}

@Composable
private fun MemoryDetails(
    row: MobileMemoryRow, index: UInt, text: String?, access: MobileMemoryAccess, actions: OwnerActions,
    back: (() -> Unit)?,
) {
    val summary = memorySummary(row)
    Text(summary)
    if (text == null) Text(stringResource(R.string.memory_text_hidden))
    var replacement by remember { mutableStateOf(text.orEmpty()) }
    val edited = replacement != text.orEmpty()
    if (!row.project && access.save && row.canSave) {
        MemoryText(replacement) {
            replacement = it
            actions.changed(it != text.orEmpty())
        }
        val replace = stringResource(if (text == null) R.string.memory_replace_hidden else R.string.memory_replace)
        OutlinedButton(
            enabled = actions.canChange && edited && validOwnerText(replacement, 3072, multiline = true),
            onClick = { actions.review(Command.Update(index, replacement), "$replace\n$summary\n\n$replacement") },
        ) { Text(stringResource(R.string.owner_review)) }
    } else if (text != null) Text(text)
    if (edited) {
        TextButton(onClick = {
            replacement = text.orEmpty()
            actions.changed(false)
        }) { Text(stringResource(R.string.uia_notes_discard)) }
        return
    }
    listOf(
        Triple(Right.Read, R.string.memory_read, row.readRevision),
        Triple(Right.Inference, R.string.memory_inference, row.inferenceRevision),
        Triple(Right.Outreach, R.string.memory_outreach, row.outreachRevision),
    ).forEach { (right, title, revision) ->
        val label = stringResource(title)
        val status = when {
            revision == null -> stringResource(R.string.memory_inactive)
            right == Right.Inference && !row.inference || right == Right.Outreach && !row.outreach ->
                stringResource(R.string.memory_inactive_revision, revision.toString())
            else -> stringResource(R.string.uia_permission_revision, revision.toString())
        }
        Text("$label · $status")
        if (!row.project && access.revoke && revision != null) {
            val withdraw = stringResource(R.string.memory_withdraw, label)
            OutlinedButton(enabled = actions.canChange, onClick = {
                actions.review(Command.Revoke(index, right), "$withdraw\n$summary\n$status")
            }) { Text(withdraw) }
        }
    }
    if (!row.project && access.forget) {
        val forget = stringResource(R.string.memory_forget_confirm)
        OutlinedButton(enabled = actions.canChange, onClick = {
            actions.review(Command.Forget(index), "$forget\n$summary")
        }) { Text(stringResource(R.string.memory_forget)) }
    }
    if (back != null) TextButton(onClick = back) { Text(stringResource(R.string.common_back)) }
}
