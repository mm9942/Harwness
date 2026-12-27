package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilledTonalButton
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import uniffi.harw_mobile_ffi.MobileMemoryAccess
import uniffi.harw_mobile_ffi.MobileMemoryGrantRight as GrantRight
import uniffi.harw_mobile_ffi.MobileMemoryGrantRow
import uniffi.harw_mobile_ffi.MobileMemoryGrantState as GrantState
import uniffi.harw_mobile_ffi.MobileMemoryHeldRight
import uniffi.harw_mobile_ffi.MobileMemoryLearning as Learning
import uniffi.harw_mobile_ffi.MobileMemoryPick
import uniffi.harw_mobile_ffi.MobileMemoryPickStatus
import uniffi.harw_mobile_ffi.MobileMemoryPicks
import uniffi.harw_mobile_ffi.MobileMemoryReleaseProcessor as Processor
import uniffi.harw_mobile_ffi.MobileMemoryReleases
import uniffi.harw_mobile_ffi.MobileMemoryRight as Right
import uniffi.harw_mobile_ffi.MobileMemoryRow
import uniffi.harw_mobile_ffi.MobileMemorySettingsRow
import uniffi.harw_mobile_ffi.MobileMemorySource
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerReview
import uniffi.harw_mobile_ffi.MobileSharedMemoryGrant
import uniffi.harw_mobile_ffi.MobileSharedMemoryPurpose as SharedPurpose
import uniffi.harw_mobile_ffi.MobileSharedMemoryRecipient
import uniffi.harw_mobile_ffi.MobileSharedMemoryRecord
import uniffi.harw_mobile_ffi.MobileSharedMemoryRight as SharedRight
import uniffi.harw_mobile_ffi.MobileSharedMemoryState as SharedState

private val factId = Regex("[a-z0-9][a-z0-9-]{0,59}")
internal fun validMemoryId(value: String) = factId.matches(value)

internal fun List<MobileMemorySource>.selectedReads() = indices
    .filter { this[it].readPosition != null }.sortedBy { this[it].readPosition }.map { it.toUInt() }

internal fun List<UInt>.toggleRead(source: UInt): List<UInt> = when {
    source in this -> this - source
    size >= 8 -> this
    else -> this + source
}

/** Most entries for one message. Rust checks it again. */
private const val MaxMemoryPicks = 8

/** Whether the command can change an entry or a right that an attached entry relies on. */
internal fun Command.changesMemory(): Boolean = when (this) {
    is Command.Create, is Command.Update, is Command.Forget, is Command.Revoke, is Command.Select,
    is Command.CreateShared, Command.ConfirmSharedGrant, is Command.WithdrawShared,
    is Command.SelectMemoryProfile, is Command.ConfirmMemoryGrant, is Command.WithdrawMemoryGrant,
    Command.ConfirmMemorySettings, Command.RescanMemory,
    Command.BroadRescanMemory, Command.CancelBroadMemoryRescan -> true
    else -> false
}

/**
 * Entries the owner attached to the next message of one visit. Rust keeps the names and their end.
 * Main thread only. Without an entry nothing here touches Rust or changes a message.
 */
internal class PersonalUiaMemoryPicks(open: () -> MobileMemoryPicks?) {
    private val held by lazy(LazyThreadSafetyMode.NONE, open)

    var rows by mutableStateOf(emptyList<MobileMemoryPick>())
        private set

    /** The host did not confirm the last message with entries. */
    var refused by mutableStateOf(false)
        private set

    // The exact message with its entries, and the text the owner typed.
    private var sent: Pair<String, String>? = null

    fun position(space: String, fact: String): Int = rows.indexOfFirst { it.space == space && it.fact == fact }

    /** Only from a tap of the owner. [index] is the row on the page of [review]. */
    fun pick(review: MobilePersonalUiaOwnerReview, index: UInt): MobileMemoryPickStatus {
        val picks = held ?: return MobileMemoryPickStatus.REFRESH_REQUIRED
        val status = try {
            review.pickMemory(picks, index)
        } catch (_: IllegalStateException) {
            // The page closed between the tap and this call.
            MobileMemoryPickStatus.REFRESH_REQUIRED
        }
        if (status == MobileMemoryPickStatus.ADDED) refused = false
        rows = picks.rows()
        return status
    }

    /** Compares the attached entries with a freshly loaded page. */
    fun check(review: MobilePersonalUiaOwnerReview) {
        if (rows.isEmpty()) return
        try {
            held?.let(review::checkMemory)
        } catch (_: IllegalStateException) {
            // A closed page says nothing. The host still checks every entry.
        }
        refresh()
    }

    fun remove(index: Int) {
        if (index !in rows.indices) return
        held?.remove(index.toUInt())
        refresh()
        if (rows.isEmpty()) refused = false
    }

    fun refresh() {
        if (rows.isNotEmpty()) rows = held?.rows().orEmpty()
    }

    /** The owner has to choose every entry again. They stay visible until then. */
    fun expire() {
        if (rows.isEmpty()) return
        held?.expire()
        refresh()
    }

    /** The exact message to send, or null while one entry has to be chosen again. */
    fun compose(text: String): String? {
        if (rows.isEmpty()) return text
        val message = held?.compose(text)
        if (message == null) {
            refresh()
            return null
        }
        sent = message to text
        return message
    }

    fun fits(text: String): Boolean = rows.isEmpty() || held?.compose(text) != null

    /** What the owner typed. A message without entries is its own text. */
    fun typed(message: String): String = sent?.takeIf { it.first == message }?.second ?: message

    /** The message left this device. Its entries belong to no other one, even while its outcome is open. */
    fun settle(message: String) {
        if (sent?.first == message) clear()
    }

    /** The typed text of a refused message with entries, or null for any other message. */
    fun refuse(message: String): String? {
        val text = sent?.takeIf { it.first == message }?.second ?: return null
        sent = null
        expire()
        refused = true
        return text
    }

    fun clear() {
        if (rows.isNotEmpty()) held?.clear()
        rows = emptyList()
        refused = false
        sent = null
    }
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

/** Whether this device can write a new entry there now. Rust checks it again. */
private fun MobileMemorySource.takesEntries(access: MobileMemoryAccess) =
    !project && selectedWrite && writable && access.save

/** Exactly one existing host-selected personal destination; the bridge verifies it again. */
internal fun Outcome.Sources.cloudRescanTarget(): MobileMemorySource? {
    if (partial || !access.save || !access.share || !access.rescan || revision == 0uL) return null
    return sources.filter { it.selectedWrite }.singleOrNull()?.takeIf {
        !it.project && !it.shared && it.online && it.writable
    }
}

internal fun Outcome.Sources.broadCloudRescanTarget(): MobileMemorySource? =
    if (access.broadRescan) cloudRescanTarget() else null

internal fun Outcome.Sources.canPreviewCloudRescan(canReviewWaiting: Boolean): Boolean =
    canReviewWaiting && cloudRescanTarget() != null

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
    var copying by remember { mutableStateOf<Int?>(null) }
    val receiver = copying
    if (receiver != null) {
        val source = result.sources[receiver]
        MemoryFromPhone(
            source.space, source.shared, null, false, actions,
            { name, text -> Command.Create(receiver.toUInt(), name, text) },
        ) {
            actions.changed(false)
            copying = null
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
    if (result.access.share) OutlinedButton(enabled = !changed, onClick = {
        actions.load(Command.SharedMemory)
    }) { Text(stringResource(R.string.shared_memory_title)) }
    if (result.access.share) OutlinedButton(enabled = !changed, onClick = {
        actions.load(Command.MemoryGrants)
    }) { Text(stringResource(R.string.uia_memory_grant_title)) }
    if (result.access.save && actions.canReviewWaitingMemories) {
        val available = result.canPreviewCloudRescan(actions.canReviewWaitingMemories)
        FilledTonalButton(
            enabled = available && actions.canChange && !changed,
            onClick = { actions.load(Command.PreviewMemoryRescan) },
        ) { Text(stringResource(R.string.memory_rescan_cloud_title)) }
        if (result.broadCloudRescanTarget() != null) OutlinedButton(
            enabled = actions.canChange && !changed,
            onClick = { actions.load(Command.PreviewBroadMemoryRescan) },
        ) { Text(stringResource(R.string.broad_memory_review_title)) }
        // A server-side review can outlive this secure dialog. Load the waiting
        // list with a fresh grant without retaining the old proof or resubmitting.
        if (result.access.rescan) OutlinedButton(
            enabled = !changed, onClick = actions.waitingMemories,
        ) { Text(stringResource(R.string.memory_rescan_cloud_review)) }
        if (!available && !result.partial) Text(
            stringResource(
                if (!result.access.rescan) R.string.memory_rescan_cloud_older else R.string.memory_rescan_cloud_needs_target,
            ),
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
    if (result.access.settings) OutlinedButton(enabled = !changed, onClick = {
        actions.load(Command.MemorySettings)
    }) { Text(stringResource(R.string.uia_memory_settings_title)) }
    if (result.access.share) OutlinedButton(enabled = !changed, onClick = {
        actions.load(Command.MemoryProfile)
    }) { Text(stringResource(R.string.uia_memory_profile_title)) }
    else Text(stringResource(R.string.uia_memory_profile_older))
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
    if (MemoryTransferDesk.wanted != null) {
        Text(stringResource(R.string.device_memory_transfer_chosen))
        if (result.sources.none { it.takesEntries(result.access) }) {
            Text(stringResource(R.string.device_memory_transfer_no_target))
        }
    }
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
        if (source.takesEntries(result.access)) {
            OutlinedButton(
                enabled = actions.canChange && !changed, onClick = { adding = index },
            ) { Text(stringResource(R.string.memory_add, source.space)) }
            OutlinedButton(
                enabled = actions.canChange && !changed, onClick = { copying = index },
            ) { Text(stringResource(R.string.device_memory_transfer_from_phone)) }
        }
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
internal fun MemoryRecords(
    result: Outcome.Records, actions: OwnerActions,
    picks: PersonalUiaMemoryPicks? = null, review: MobilePersonalUiaOwnerReview? = null,
) {
    LaunchedEffect(review) { if (picks != null && review != null) picks.check(review) }
    if (result.partial) Text(stringResource(R.string.memory_partial))
    Text(memoryRights(result.access))
    MemoryPickNote(result.rows, picks, review)
    if (!result.partial && result.rows.isEmpty()) Text(stringResource(R.string.memory_empty))
    var selected by remember { mutableStateOf<Int?>(null) }
    val index = selected
    if (index != null) {
        MemoryDetails(result.rows[index], index.toUInt(), null, result.access, actions, picks, review) {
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
        MemoryPick(row, position.toUInt(), picks, review)
    }
    if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

private fun MobileMemoryRow.approvedForAssistant() = inference && !project

@Composable
private fun MemoryPickNote(
    rows: List<MobileMemoryRow>, picks: PersonalUiaMemoryPicks?, review: MobilePersonalUiaOwnerReview?,
) {
    if (picks == null || review == null || rows.none { it.approvedForAssistant() }) return
    Text(stringResource(R.string.memory_pick_note), style = MaterialTheme.typography.bodySmall)
}

/** Attaches one entry to the next message. Nothing is preselected, and a changed entry is offered again. */
@Composable
private fun MemoryPick(
    row: MobileMemoryRow, index: UInt, picks: PersonalUiaMemoryPicks?, review: MobilePersonalUiaOwnerReview?,
) {
    if (picks == null || review == null) return
    var changed by remember(review) { mutableStateOf(false) }
    val held = picks.rows.getOrNull(picks.position(row.space, row.fact))
    val attached = held != null && held.current && held.revision == row.revision
    val approved = row.approvedForAssistant()
    val full = held == null && picks.rows.size >= MaxMemoryPicks
    OutlinedButton(enabled = attached || (approved && !full), onClick = {
        if (attached) picks.remove(picks.position(row.space, row.fact))
        else changed = picks.pick(review, index) == MobileMemoryPickStatus.REFRESH_REQUIRED
    }) { Text(stringResource(if (attached) R.string.memory_pick_remove else R.string.memory_pick_add)) }
    when {
        !approved -> Text(stringResource(R.string.memory_pick_not_approved))
        full -> Text(stringResource(R.string.memory_pick_full))
        changed -> Text(stringResource(R.string.memory_pick_changed))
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
internal fun MemoryRecord(
    result: Outcome.Record, actions: OwnerActions,
    picks: PersonalUiaMemoryPicks? = null, review: MobilePersonalUiaOwnerReview? = null,
) {
    LaunchedEffect(review) { if (picks != null && review != null) picks.check(review) }
    Text(memoryRights(result.access))
    MemoryPickNote(listOf(result.row), picks, review)
    MemoryDetails(result.row, 0u, result.text, result.access, actions, picks, review, null)
}

@Composable
private fun MemoryDetails(
    row: MobileMemoryRow, index: UInt, text: String?, access: MobileMemoryAccess, actions: OwnerActions,
    picks: PersonalUiaMemoryPicks?, review: MobilePersonalUiaOwnerReview?, back: (() -> Unit)?,
) {
    val summary = memorySummary(row)
    Text(summary)
    var copying by remember { mutableStateOf(false) }
    if (copying) {
        MemoryFromPhone(
            "${row.space}/${row.fact}", null, row, text == null, actions,
            { _, replacement -> Command.Update(index, replacement) },
        ) {
            actions.changed(false)
            copying = false
        }
        return
    }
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
    if (!row.project && access.save && row.canSave) OutlinedButton(
        enabled = actions.canChange, onClick = { copying = true },
    ) { Text(stringResource(R.string.device_memory_transfer_replace)) }
    if (text != null && !row.project && review != null) {
        var keeping by remember { mutableStateOf(false) }
        OutlinedButton(onClick = { keeping = true }) {
            Text(stringResource(R.string.device_memory_transfer_to_phone))
        }
        if (keeping) MemoryToPhoneDialog(row, text, review) { keeping = false }
    }
    MemoryPick(row, index, picks, review)
    listOf(
        Triple(Right.READ, R.string.memory_read, row.readRevision),
        Triple(Right.INFERENCE, R.string.memory_inference, row.inferenceRevision),
        Triple(Right.OUTREACH, R.string.memory_outreach, row.outreachRevision),
    ).forEach { (right, title, revision) ->
        val label = stringResource(title)
        val status = when {
            revision == null -> stringResource(R.string.memory_inactive)
            right == Right.INFERENCE && !row.inference || right == Right.OUTREACH && !row.outreach ->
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
    // An entry of a project is not on the page with the rights, so its use here is allowed from the entry.
    if (row.project && access.release && access.view) {
        HorizontalDivider()
        Text(stringResource(R.string.device_memory_release_right), style = MaterialTheme.typography.titleSmall)
        // This page does not say whether the server lets this device approve it.
        Text(stringResource(R.string.device_memory_release_server_decides), style = MaterialTheme.typography.bodySmall)
        val processors = rememberPhoneProcessors()
        PhoneReleaseOptions(processors, emptyList(), actions) { processor ->
            actions.load(Command.PreviewMemoryGrant(index, GrantRight.DEVICE_INFERENCE, null, null, processor))
        }
        PhoneReleaseHint(processors)
    }
    if (!row.project && access.forget) {
        val forget = stringResource(R.string.memory_forget_confirm)
        OutlinedButton(enabled = actions.canChange, onClick = {
            actions.review(Command.Forget(index), "$forget\n$summary")
        }) { Text(stringResource(R.string.memory_forget)) }
    }
    if (back != null) TextButton(onClick = back) { Text(stringResource(R.string.common_back)) }
}

private val sharedDays = listOf(1, 7, 30, 90)

private fun sharedRightLabel(right: SharedRight) = when (right) {
    SharedRight.READ -> R.string.shared_memory_read
    SharedRight.WRITE -> R.string.shared_memory_write
}

/** Neither right implies the other. State the limit wherever one is chosen. */
private fun sharedRightHint(right: SharedRight) = when (right) {
    SharedRight.READ -> R.string.shared_memory_read_only_hint
    SharedRight.WRITE -> R.string.shared_memory_write_only_hint
}

private fun sharedPurposeLabel(purpose: SharedPurpose) = when (purpose) {
    SharedPurpose.CONVERSATION -> R.string.shared_memory_purpose_conversation
    SharedPurpose.LESSONS -> R.string.shared_memory_purpose_lessons
}

private fun sharedStateLabel(state: SharedState) = when (state) {
    SharedState.ACTIVE -> R.string.shared_memory_active
    SharedState.EXPIRED -> R.string.shared_memory_expired
    SharedState.PAUSED -> R.string.shared_memory_paused
    SharedState.UNAVAILABLE -> R.string.shared_memory_unavailable
    SharedState.MODEL_CHANGED -> R.string.shared_memory_model_changed
}

@Composable
private fun sharedTerms(
    instance: String, right: SharedRight, purpose: SharedPurpose, expiresAt: String?,
    provider: String?, model: String?,
): String {
    val lines = mutableListOf(
        stringResource(R.string.shared_memory_recipient, instance),
        stringResource(sharedRightLabel(right)),
        stringResource(R.string.shared_memory_purpose, stringResource(sharedPurposeLabel(purpose))),
    )
    if (right == SharedRight.READ) lines.add(
        if (provider == null || model == null) stringResource(R.string.shared_memory_route_unknown)
        else stringResource(R.string.shared_memory_route, provider, model),
    )
    lines.add(
        if (expiresAt == null) stringResource(R.string.shared_memory_no_end)
        else stringResource(R.string.shared_memory_expires, personalUiaTimestamp(expiresAt)),
    )
    return lines.joinToString("\n")
}

@Composable
private fun sharedRecords(records: List<MobileSharedMemoryRecord>): String {
    if (records.isEmpty()) return stringResource(R.string.shared_memory_records_none)
    val lines = records.map { row ->
        stringResource(R.string.shared_memory_record, row.fact, row.revision.toString()) + "\n" +
            stringResource(R.string.shared_memory_author, row.author,
                stringResource(sharedPurposeLabel(row.purpose)), personalUiaTimestamp(row.updated))
    }
    return lines.joinToString("\n")
}

@Composable
private fun SharedChoice(label: String, selected: Boolean, enabled: Boolean, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth()
            .selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onClick)
            .padding(vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null, enabled = enabled)
        Text(label)
    }
}

/** Nothing is preselected. The host resolves the recipient and the end again. */
@Composable
private fun ShareEditor(
    space: String, index: UInt, recipients: List<MobileSharedMemoryRecipient>, actions: OwnerActions,
    back: () -> Unit,
) {
    var recipient by remember { mutableStateOf<Int?>(null) }
    var right by remember { mutableStateOf<SharedRight?>(null) }
    var use by remember { mutableStateOf<SharedPurpose?>(null) }
    var days by remember { mutableStateOf<Int?>(null) }
    var unlimited by remember { mutableStateOf(false) }
    Text(stringResource(R.string.shared_memory_grant, space), style = MaterialTheme.typography.titleSmall)
    recipients.forEachIndexed { position, row ->
        val label = if (row.active) row.instance else stringResource(R.string.shared_memory_recipient_inactive, row.instance)
        SharedChoice(label, recipient == position, actions.canChange && row.active) {
            recipient = position
            actions.changed(true)
        }
    }
    HorizontalDivider()
    val target = recipient
    // A read right names the exact model that processes the entries.
    val unrouted = target != null && recipients[target].let { it.provider == null || it.model == null }
    if (unrouted) Text(stringResource(R.string.shared_memory_route_unknown))
    SharedRight.entries.forEach { item ->
        val label = stringResource(sharedRightLabel(item)) + "\n" + stringResource(sharedRightHint(item))
        SharedChoice(label, right == item, actions.canChange && (item == SharedRight.WRITE || !unrouted)) {
            right = item
            actions.changed(true)
        }
    }
    // Reading always serves conversation. Only writing has a second purpose.
    if (right == SharedRight.READ) {
        Text(stringResource(R.string.shared_memory_purpose, stringResource(R.string.shared_memory_purpose_conversation)))
    }
    if (right == SharedRight.WRITE) SharedPurpose.entries.forEach { item ->
        val label = stringResource(R.string.shared_memory_purpose, stringResource(sharedPurposeLabel(item)))
        SharedChoice(label, use == item, actions.canChange) {
            use = item
            actions.changed(true)
        }
    }
    HorizontalDivider()
    sharedDays.forEach { count ->
        SharedChoice(stringResource(R.string.shared_memory_days, count.toString()), days == count, actions.canChange) {
            days = count
            unlimited = false
            actions.changed(true)
        }
    }
    SharedChoice(stringResource(R.string.shared_memory_no_end), unlimited, actions.canChange) {
        days = null
        unlimited = true
        actions.changed(true)
    }
    val chosen = right
    val purpose = if (chosen == SharedRight.READ) SharedPurpose.CONVERSATION else use
    val duration = days
    val complete = (unlimited || duration != null) && (chosen == SharedRight.WRITE || !unrouted)
    OutlinedButton(
        enabled = actions.canChange && complete && target != null && chosen != null && purpose != null,
        onClick = {
            if (complete && target != null && chosen != null && purpose != null) {
                actions.load(Command.PreviewSharedGrant(index, target.toUInt(), chosen, purpose, duration?.toUShort()))
            }
        },
    ) { Text(stringResource(R.string.owner_preview)) }
    TextButton(onClick = back) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
internal fun SharedMemoryView(result: Outcome.SharedMemory, actions: OwnerActions) {
    var sharing by remember { mutableStateOf<Int?>(null) }
    var id by remember { mutableStateOf("") }
    val target = sharing
    if (target != null) {
        ShareEditor(result.spaces[target].space, target.toUInt(), result.recipients, actions) {
            actions.changed(false)
            sharing = null
        }
        return
    }
    Text(stringResource(R.string.shared_memory_title), style = MaterialTheme.typography.titleMedium)
    Text(stringResource(R.string.shared_memory_intro))
    if (result.spaces.isEmpty()) Text(stringResource(R.string.shared_memory_empty))
    else if (result.recipients.isEmpty()) Text(stringResource(R.string.shared_memory_no_recipients))
    result.spaces.forEachIndexed { position, row ->
        HorizontalDivider()
        Text(row.space, style = MaterialTheme.typography.titleSmall)
        Text(stringResource(R.string.shared_memory_counts, row.records.toString(), row.readers.toString(),
            row.writers.toString()))
        OutlinedButton(enabled = id.isEmpty(), onClick = { actions.load(Command.OpenShared(position.toUInt())) }) {
            Text(stringResource(R.string.shared_memory_open))
        }
        if (result.recipients.isNotEmpty()) {
            OutlinedButton(enabled = actions.canChange && id.isEmpty(), onClick = { sharing = position }) {
                Text(stringResource(R.string.shared_memory_grant, row.space))
            }
        }
    }
    HorizontalDivider()
    val taken = result.spaces.any { it.space == id }
    Text(stringResource(R.string.shared_memory_new), style = MaterialTheme.typography.titleSmall)
    OutlinedTextField(
        value = id, onValueChange = { id = it; actions.changed(it.isNotEmpty()) },
        modifier = Modifier.fillMaxWidth(), singleLine = true,
        label = { Text(stringResource(R.string.shared_memory_id)) },
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
        isError = id.isNotEmpty() && (taken || !validMemoryId(id)),
    )
    Text(stringResource(if (taken) R.string.shared_memory_exists else R.string.memory_id_rule))
    val summary = stringResource(R.string.shared_memory_create_confirm, id)
    OutlinedButton(enabled = actions.canChange && !taken && validMemoryId(id), onClick = {
        actions.review(Command.CreateShared(id), summary)
    }) { Text(stringResource(R.string.owner_review)) }
}

@Composable
private fun sharedGrantSummary(row: MobileSharedMemoryGrant): String {
    val terms = sharedTerms(row.instance, row.right, row.purpose, row.expiresAt, row.provider, row.model)
    val state = stringResource(sharedStateLabel(row.state))
    return terms + "\n" + stringResource(R.string.shared_memory_state, state, row.revision.toString())
}

@Composable
internal fun SharedMemorySpace(result: Outcome.SharedSpace, actions: OwnerActions) {
    Text(result.space.space, style = MaterialTheme.typography.titleMedium)
    if (result.grants.isEmpty()) Text(stringResource(R.string.shared_memory_no_grants))
    val confirm = stringResource(R.string.shared_memory_withdraw_confirm)
    result.grants.forEachIndexed { position, row ->
        HorizontalDivider()
        val summary = sharedGrantSummary(row)
        Text(summary)
        OutlinedButton(enabled = actions.canChange, onClick = {
            actions.review(Command.WithdrawShared(position.toUInt()), "$confirm\n\n${result.space.space}\n$summary")
        }) { Text(stringResource(R.string.shared_memory_withdraw)) }
    }
    HorizontalDivider()
    Text(stringResource(R.string.shared_memory_entries), style = MaterialTheme.typography.titleSmall)
    Text(sharedRecords(result.records))
    TextButton(onClick = { actions.load(Command.SharedMemory) }) { Text(stringResource(R.string.shared_memory_overview)) }
}

/** Shows only the effect the host returned. The dialog repeats the same text. */
@Composable
internal fun SharedMemoryPreview(result: Outcome.SharedPreview, actions: OwnerActions) {
    val replaced = result.replaces
    val lines = mutableListOf(
        stringResource(R.string.shared_memory_grant, result.space),
        sharedTerms(result.instance, result.right, result.purpose, result.expiresAt, result.provider, result.model),
        stringResource(sharedRightHint(result.right)),
    )
    if (replaced != null) lines.add(stringResource(R.string.shared_memory_replaces, replaced.toString()))
    lines.add("\n" + stringResource(
        if (result.right == SharedRight.READ) R.string.shared_memory_records_read else R.string.shared_memory_records_write,
    ))
    lines.add(sharedRecords(result.records))
    val summary = lines.joinToString("\n")
    Text(stringResource(R.string.shared_memory_preview), style = MaterialTheme.typography.titleMedium)
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.ConfirmSharedGrant, summary)
    }) { Text(stringResource(R.string.owner_review)) }
    TextButton(onClick = { actions.load(Command.SharedMemory) }) { Text(stringResource(R.string.shared_memory_overview)) }
}

private fun grantRightLabel(right: GrantRight) = when (right) {
    GrantRight.READ -> R.string.memory_read
    GrantRight.INFERENCE -> R.string.memory_inference
    GrantRight.OUTREACH -> R.string.memory_outreach
    GrantRight.WRITE -> R.string.shared_memory_write
    GrantRight.DEVICE_INFERENCE -> R.string.device_memory_release_right
}

private fun grantStateLabel(state: GrantState) = when (state) {
    GrantState.ACTIVE -> R.string.shared_memory_active
    GrantState.EXPIRED -> R.string.shared_memory_expired
    GrantState.ENDED -> R.string.uia_memory_grant_ended
    GrantState.MODEL_CHANGED -> R.string.shared_memory_model_changed
}

/** The text goes to a model, so the owner has to agree to that. */
internal fun GrantRight.disclosesText() = this == GrantRight.INFERENCE || this == GrantRight.OUTREACH

/** Another device can also get a right that this one already has. */
internal fun grantableRights(row: MobileMemoryGrantRow): List<GrantRight> =
    (row.available + row.held.filter { it.state == GrantState.ACTIVE }.map { it.right }).distinct()

private fun grantTarget(space: String, fact: String?) = if (fact == null) space else "$space/$fact"

@Composable
private fun grantEnd(expiresAt: String?) = if (expiresAt == null) stringResource(R.string.shared_memory_no_end)
    else stringResource(R.string.shared_memory_expires, personalUiaTimestamp(expiresAt))

@Composable
private fun processorName(processor: Processor): String = when (processor) {
    is Processor.OnDevice -> stringResource(R.string.device_memory_release_on_phone)
    is Processor.Remote ->
        stringResource(R.string.device_memory_remote, processor.provider, processor.model, processor.origin)
}

/** The models of the chats on this phone. An API model is one of them only after its approval in a chat. */
@Composable
private fun rememberPhoneProcessors(): List<Processor> {
    var found by remember { mutableStateOf(listOf<Processor>(Processor.OnDevice)) }
    LaunchedEffect(Unit) {
        val approvals = try {
            DeviceMemoryNative.use { it.approvals() }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // Without the list only the models on this phone are offered.
            return@LaunchedEffect
        }
        found = listOf<Processor>(Processor.OnDevice) +
            approvals.map { Processor.Remote(it.provider, it.model, it.origin, it.destination) }
    }
    return found
}

/** Every button only asks the server for a preview for exactly one model. */
@Composable
private fun PhoneReleaseOptions(
    processors: List<Processor>, held: List<Processor>, actions: OwnerActions, preview: (Processor) -> Unit,
) {
    processors.filterNot { it in held }.forEach { processor ->
        OutlinedButton(enabled = actions.canChange, onClick = { preview(processor) }) {
            Text(stringResource(R.string.device_memory_release_allow, processorName(processor)))
        }
    }
}

/** Once per page, not once per entry. */
@Composable
private fun PhoneReleaseHint(processors: List<Processor>) {
    if (processors.none { it is Processor.Remote }) {
        Text(stringResource(R.string.device_memory_release_approve_first), style = MaterialTheme.typography.bodySmall)
    }
}

/** Every use in chats on this phone that the owner allowed, also an ended one. */
@Composable
private fun PhoneReleases(releases: MobileMemoryReleases, revoke: Boolean, actions: OwnerActions) {
    HorizontalDivider()
    Text(stringResource(R.string.device_memory_release_right), style = MaterialTheme.typography.titleMedium)
    if (!releases.loaded) {
        Text(stringResource(R.string.device_memory_release_unknown))
        return
    }
    if (releases.rows.isEmpty()) Text(stringResource(R.string.uia_memory_grant_none))
    val withdraw = stringResource(R.string.memory_withdraw, stringResource(R.string.device_memory_release_right))
    releases.rows.forEachIndexed { position, row ->
        val summary = listOf(
            stringResource(R.string.uia_notes_revision, grantTarget(row.space, row.fact), row.entryRevision.toString()),
            processorName(row.processor),
            stringResource(R.string.shared_memory_state, stringResource(grantStateLabel(row.state)), row.revision.toString()),
            grantEnd(row.expiresAt),
        ).joinToString("\n")
        HorizontalDivider()
        Text(summary)
        if (revoke) OutlinedButton(enabled = actions.canChange, onClick = {
            actions.review(
                Command.WithdrawMemoryGrant(position.toUInt(), GrantRight.DEVICE_INFERENCE), "$withdraw\n$summary",
            )
        }) { Text(withdraw) }
    }
}

@Composable
private fun heldRight(held: MobileMemoryHeldRight): String {
    val provider = held.provider
    val model = held.model
    val lines = mutableListOf(
        stringResource(grantRightLabel(held.right)),
        stringResource(R.string.shared_memory_state, stringResource(grantStateLabel(held.state)), held.revision.toString()),
        grantEnd(held.expiresAt),
    )
    if (provider != null && model != null) lines.add(stringResource(R.string.shared_memory_route, provider, model))
    return lines.joinToString("\n")
}

/** Nothing is preselected. The other device gets only a proposal for the host. */
@Composable
private fun GrantEditor(
    row: MobileMemoryGrantRow, index: UInt, devices: List<String>, actions: OwnerActions, back: () -> Unit,
) {
    var device by remember { mutableStateOf<Int?>(null) }
    var right by remember { mutableStateOf<GrantRight?>(null) }
    var days by remember { mutableStateOf<Int?>(null) }
    var unlimited by remember { mutableStateOf(false) }
    Text(grantTarget(row.space, row.fact), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_memory_grant_proposal))
    devices.forEachIndexed { position, name ->
        SharedChoice(stringResource(R.string.uia_memory_grant_for_device, name), device == position, actions.canChange) {
            device = position
            actions.changed(true)
        }
    }
    HorizontalDivider()
    grantableRights(row).forEach { item ->
        SharedChoice(stringResource(grantRightLabel(item)), right == item, actions.canChange) {
            right = item
            actions.changed(true)
        }
    }
    HorizontalDivider()
    sharedDays.forEach { count ->
        SharedChoice(stringResource(R.string.shared_memory_days, count.toString()), days == count, actions.canChange) {
            days = count
            unlimited = false
            actions.changed(true)
        }
    }
    SharedChoice(stringResource(R.string.shared_memory_no_end), unlimited, actions.canChange) {
        days = null
        unlimited = true
        actions.changed(true)
    }
    val target = device
    val chosen = right
    val duration = days
    val complete = unlimited || duration != null
    OutlinedButton(enabled = actions.canChange && complete && target != null && chosen != null, onClick = {
        if (complete && target != null && chosen != null) {
            actions.load(Command.PreviewMemoryGrant(index, chosen, target.toUInt(), duration?.toUShort()))
        }
    }) { Text(stringResource(R.string.owner_preview)) }
    TextButton(onClick = back) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
internal fun MemoryGrantsView(result: Outcome.MemoryGrants, actions: OwnerActions) {
    var proposing by remember { mutableStateOf<Int?>(null) }
    val target = proposing
    if (target != null) {
        GrantEditor(result.rows[target], target.toUInt(), result.devices, actions) {
            actions.changed(false)
            proposing = null
        }
        return
    }
    Text(stringResource(R.string.uia_memory_grant_title), style = MaterialTheme.typography.titleMedium)
    Text(stringResource(R.string.uia_memory_grant_intro))
    if (!result.canGrant) Text(stringResource(R.string.uia_memory_grant_only_host))
    result.proposals.forEach { row ->
        HorizontalDivider()
        Text(listOf(
            grantTarget(row.space, row.fact), stringResource(grantRightLabel(row.right)),
            stringResource(R.string.uia_memory_grant_for_device, row.device), grantEnd(row.expiresAt),
            stringResource(R.string.uia_memory_grant_waiting, personalUiaTimestamp(row.validUntil)),
        ).joinToString("\n"))
    }
    val releases = result.releases
    val processors = if (releases?.canRelease == true) rememberPhoneProcessors() else emptyList()
    if (releases?.canRelease == true && result.rows.any { it.fact != null }) PhoneReleaseHint(processors)
    if (result.rows.isEmpty() && releases?.rows.isNullOrEmpty()) Text(stringResource(R.string.memory_empty))
    result.rows.forEachIndexed { position, row ->
        val index = position.toUInt()
        val name = grantTarget(row.space, row.fact)
        HorizontalDivider()
        Text(name, style = MaterialTheme.typography.titleSmall)
        if (row.held.isEmpty()) Text(stringResource(R.string.uia_memory_grant_none))
        row.held.forEach { held ->
            val summary = heldRight(held)
            Text(summary)
            val withdraw = stringResource(R.string.memory_withdraw, stringResource(grantRightLabel(held.right)))
            val also = if (held.right == GrantRight.READ) "\n\n" + stringResource(R.string.uia_memory_grant_withdraw_read) else ""
            if (result.access.revoke) OutlinedButton(enabled = actions.canChange, onClick = {
                actions.review(Command.WithdrawMemoryGrant(index, held.right), "$withdraw\n$name\n$summary$also")
            }) { Text(withdraw) }
        }
        if (!row.selected && row.held.any { it.state == GrantState.ACTIVE }) {
            Text(stringResource(R.string.uia_memory_grant_not_selected))
        }
        row.available.forEach { right ->
            val label = stringResource(
                if (right in row.renew) R.string.uia_memory_grant_allow_again else R.string.uia_memory_grant_allow,
                stringResource(grantRightLabel(right)),
            )
            OutlinedButton(enabled = actions.canChange, onClick = {
                actions.load(Command.PreviewMemoryGrant(index, right, null, null))
            }) { Text(label) }
        }
        if (releases?.canRelease == true && row.fact != null) {
            val held = releases.rows.filter {
                it.state == GrantState.ACTIVE && it.space == row.space && it.fact == row.fact &&
                    it.entryRevision == row.revision
            }.map { it.processor }
            Text(stringResource(R.string.device_memory_release_right))
            PhoneReleaseOptions(processors, held, actions) { processor ->
                actions.load(Command.PreviewMemoryGrant(index, GrantRight.DEVICE_INFERENCE, null, null, processor))
            }
        }
        if (result.devices.isNotEmpty() && grantableRights(row).isNotEmpty()) {
            TextButton(enabled = actions.canChange, onClick = { proposing = position }) {
                Text(stringResource(R.string.uia_memory_grant_other_device))
            }
        }
    }
    // An earlier page already showed the whole list.
    if (releases != null && !releases.continued) PhoneReleases(releases, result.access.revoke, actions)
    if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

/** Shows only the terms the host returned. The dialog repeats the same text. */
@Composable
internal fun MemoryGrantPreview(result: Outcome.MemoryGrantPreview, actions: OwnerActions) {
    var agreed by remember { mutableStateOf(false) }
    val device = result.device
    val provider = result.provider
    val model = result.model
    val replaced = result.replaces
    val processor = result.processor
    val release = result.right == GrantRight.DEVICE_INFERENCE
    val discloses = result.right.disclosesText() || processor is Processor.Remote
    val lines = mutableListOf(
        grantTarget(result.space, result.fact),
        stringResource(grantRightLabel(result.right)),
        if (device == null) stringResource(R.string.uia_memory_grant_this_device)
        else stringResource(R.string.uia_memory_grant_for_device, device),
        grantEnd(result.expiresAt),
    )
    if (result.shared) lines.add(stringResource(R.string.uia_memory_grant_shared))
    if (discloses && provider != null && model != null) {
        lines.add(stringResource(R.string.uia_memory_grant_inference_effect, provider, model))
    }
    when (processor) {
        null -> Unit
        is Processor.OnDevice -> lines.add(stringResource(R.string.device_memory_release_effect_phone))
        is Processor.Remote -> lines.add(stringResource(
            R.string.device_memory_release_effect_remote, processor.provider, processor.model, processor.origin,
        ))
    }
    if (result.right == GrantRight.OUTREACH) lines.add(stringResource(R.string.uia_memory_grant_outreach_effect))
    if (device != null) lines.add(stringResource(R.string.uia_memory_grant_proposal))
    if (replaced != null) {
        lines.add(stringResource(R.string.uia_memory_grant_replaces, replaced.toString()))
        if (device == null && result.right == GrantRight.READ) lines.add(stringResource(R.string.uia_memory_grant_withdraw_read))
    }
    val summary = lines.joinToString("\n")
    Text(stringResource(R.string.uia_memory_grant_title), style = MaterialTheme.typography.titleMedium)
    Text(summary)
    // Without the model the owner cannot know where the text goes.
    val complete = if (release) processor != null else !discloses || (provider != null && model != null)
    if (discloses && complete) Row(
        Modifier.fillMaxWidth()
            .toggleable(agreed, enabled = actions.canChange, role = Role.Checkbox) { agreed = it }
            .padding(vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp), verticalAlignment = Alignment.CenterVertically,
    ) {
        Checkbox(checked = agreed, onCheckedChange = null, enabled = actions.canChange)
        Text(stringResource(R.string.uia_memory_grant_agree))
    }
    OutlinedButton(enabled = actions.canChange && complete && (agreed || !discloses), onClick = {
        actions.review(Command.ConfirmMemoryGrant(agreed), summary)
    }) { Text(stringResource(R.string.owner_review)) }
    TextButton(onClick = { actions.load(Command.MemoryGrants) }) { Text(stringResource(R.string.common_back)) }
}

/** Highest number of days. Rust and the host check it again. */
private const val MaxMemoryDays = 3650

/** An empty field is the choice without an end. Everything but whole days is no choice. */
internal fun validMemoryDays(text: String): Boolean =
    text.isEmpty() || (text.length <= 4 && text.all { it in '0'..'9' } && text.toInt() in 1..MaxMemoryDays)

internal fun memoryDays(text: String): UShort? = if (text.isEmpty()) null else text.toUShortOrNull()

/** Entries could end earlier than now, which needs the right to delete. */
internal fun endsEarlier(current: UShort?, next: UShort?): Boolean =
    next != null && (current == null || next < current)

private fun spaceLearningLabel(learning: Learning) = when (learning) {
    Learning.OFF -> R.string.uia_memory_settings_learning_off
    Learning.MANUAL -> R.string.uia_memory_settings_learning_manual
    Learning.APPROVED_AUTOMATIC -> R.string.uia_memory_settings_learning_automatic
}

@Composable
private fun spaceTerms(learning: Learning, retainDays: UShort?, reviewDays: UShort?): List<String> = listOf(
    stringResource(spaceLearningLabel(learning)),
    if (retainDays == null) stringResource(R.string.uia_memory_settings_kept)
    else stringResource(R.string.uia_memory_settings_retain, retainDays.toString()),
    if (reviewDays == null) stringResource(R.string.uia_memory_settings_no_reminder)
    else stringResource(R.string.uia_memory_settings_reminder, reviewDays.toString()),
)

@Composable
private fun DaysField(value: String, label: String, hint: String, enabled: Boolean, onChange: (String) -> Unit) {
    OutlinedTextField(
        value = value, onValueChange = onChange, modifier = Modifier.fillMaxWidth(), singleLine = true,
        enabled = enabled, label = { Text(label) }, isError = !validMemoryDays(value),
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, keyboardType = KeyboardType.Number),
    )
    Text(hint, style = MaterialTheme.typography.bodySmall)
}

/** Starts with the current settings. Nothing changes before the host's preview is confirmed. */
@Composable
private fun SettingsEditor(
    row: MobileMemorySettingsRow, index: UInt, mayForget: Boolean, actions: OwnerActions, back: () -> Unit,
) {
    var learning by remember { mutableStateOf(row.learning) }
    var retain by remember { mutableStateOf(row.retainDays?.toString().orEmpty()) }
    var review by remember { mutableStateOf(row.reviewDays?.toString().orEmpty()) }
    Text(row.space, style = MaterialTheme.typography.titleSmall)
    Learning.entries.forEach { item ->
        SharedChoice(stringResource(spaceLearningLabel(item)), learning == item, actions.canChange) {
            learning = item
            actions.changed(true)
        }
    }
    HorizontalDivider()
    DaysField(
        retain, stringResource(R.string.uia_memory_settings_retain_label),
        stringResource(R.string.uia_memory_settings_retain_hint), actions.canChange,
    ) {
        retain = it
        actions.changed(true)
    }
    DaysField(
        review, stringResource(R.string.uia_memory_settings_review_label),
        stringResource(R.string.uia_memory_settings_review_hint), actions.canChange,
    ) {
        review = it
        actions.changed(true)
    }
    val valid = validMemoryDays(retain) && validMemoryDays(review)
    if (!valid) Text(stringResource(R.string.uia_memory_settings_days_rule, MaxMemoryDays.toString()))
    val denied = valid && !mayForget && endsEarlier(row.retainDays, memoryDays(retain))
    if (denied) Text(stringResource(R.string.uia_memory_settings_needs_forget))
    val changed = valid && (learning != row.learning || memoryDays(retain) != row.retainDays ||
        memoryDays(review) != row.reviewDays)
    OutlinedButton(enabled = actions.canChange && changed && !denied, onClick = {
        actions.load(Command.PreviewMemorySettings(index, learning, memoryDays(retain), memoryDays(review)))
    }) { Text(stringResource(R.string.owner_preview)) }
    TextButton(onClick = back) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
internal fun MemorySettingsView(result: Outcome.MemorySettings, actions: OwnerActions) {
    var editing by remember { mutableStateOf<Int?>(null) }
    val target = editing
    if (target != null) {
        SettingsEditor(result.rows[target], target.toUInt(), result.access.forget, actions) {
            actions.changed(false)
            editing = null
        }
        return
    }
    Text(stringResource(R.string.uia_memory_settings_title), style = MaterialTheme.typography.titleMedium)
    if (result.rows.isEmpty()) Text(stringResource(R.string.memory_empty))
    result.rows.forEachIndexed { position, row ->
        HorizontalDivider()
        Text(row.space, style = MaterialTheme.typography.titleSmall)
        if (row.shared) Text(stringResource(R.string.memory_shared))
        Text(spaceTerms(row.learning, row.retainDays, row.reviewDays).joinToString("\n"))
        if (row.reviewDue > 0u) {
            val due = stringResource(R.string.uia_memory_settings_due, row.reviewDue.toString())
            // Entries that this device may not read are only counted.
            Text((listOf(due) + row.review).joinToString("\n"))
        }
        if (result.access.settings) OutlinedButton(enabled = actions.canChange, onClick = { editing = position }) {
            Text(stringResource(R.string.uia_memory_settings_change))
        }
    }
}

/** Shows only what the host returned. The dialog repeats the same text. */
@Composable
internal fun MemorySettingsPreview(result: Outcome.MemorySettingsPreview, actions: OwnerActions) {
    val lines = mutableListOf(result.space)
    lines.addAll(spaceTerms(result.learning, result.retainDays, result.reviewDays))
    lines.add(stringResource(R.string.uia_memory_settings_removes, result.removes.toString()))
    if (result.removes > 0u) lines.add(stringResource(R.string.uia_memory_settings_removes_derived))
    val summary = lines.joinToString("\n")
    Text(stringResource(R.string.uia_memory_settings_title), style = MaterialTheme.typography.titleMedium)
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.ConfirmMemorySettings, summary)
    }) { Text(stringResource(R.string.owner_review)) }
    TextButton(onClick = { actions.load(Command.MemorySettings) }) { Text(stringResource(R.string.common_back)) }
}

@Composable
internal fun CloudMemoryRescanPreview(result: Outcome.MemoryRescanPreview, actions: OwnerActions) {
    val destination = stringResource(R.string.memory_rescan_cloud_space, result.space)
    val model = stringResource(R.string.memory_rescan_cloud_model, result.provider, result.model)
    val server = stringResource(R.string.memory_rescan_cloud_server, actions.memoryServer)
    val origin = result.origin?.let { stringResource(R.string.memory_rescan_cloud_origin, it) }
        ?: stringResource(R.string.memory_rescan_cloud_origin_host)
    val scope = stringResource(R.string.memory_rescan_cloud_scope)
    val consent = stringResource(R.string.memory_rescan_cloud_consent)
    Surface(
        shape = MaterialTheme.shapes.medium, color = MaterialTheme.colorScheme.surfaceContainerHigh,
    ) {
        Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(destination, style = MaterialTheme.typography.titleSmall)
            Text(model, color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.titleSmall)
            Text(origin, style = MaterialTheme.typography.bodyMedium)
            Text(server, style = MaterialTheme.typography.bodyMedium)
        }
    }
    Text(scope)
    Text(consent)
    val summary = listOf(destination, model, origin, server, scope, consent).joinToString("\n\n")
    FilledTonalButton(enabled = actions.canChange && actions.canReviewWaitingMemories, onClick = {
        actions.review(Command.RescanMemory, summary)
    }) { Text(stringResource(R.string.memory_rescan_cloud_confirm)) }
}

@Composable
internal fun CloudMemoryRescanPending(actions: OwnerActions) {
    Text(stringResource(R.string.memory_rescan_cloud_pending))
    OutlinedButton(onClick = { actions.load(Command.MemoryRescanStatus) }) {
        Text(stringResource(R.string.memory_rescan_cloud_status))
    }
    CloudMemoryCheckLater()
}

@Composable
internal fun CloudMemoryCheckLater() {
    Text(
        stringResource(
            R.string.memory_rescan_cloud_check_later, stringResource(R.string.owner_memory),
            stringResource(R.string.memory_rescan_cloud_review),
        ),
        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
internal fun CloudMemoryRescanResult(result: Outcome.MemoryRescanned, actions: OwnerActions) {
    Text(stringResource(R.string.memory_rescan_cloud_counts,
        result.scanned.toString(), result.skipped.toString(), result.added.toString(), result.existing.toString()))
    if (result.limited) Text(stringResource(R.string.memory_rescan_cloud_limited))
    Text(stringResource(if (result.added == 0u) R.string.local_review_empty else R.string.memory_rescan_cloud_waiting))
    OutlinedButton(enabled = actions.canReviewWaitingMemories, onClick = actions.waitingMemories) {
        Text(stringResource(R.string.memory_rescan_cloud_review))
    }
}

@Composable
internal fun BroadCloudMemoryRescanPreview(result: Outcome.BroadMemoryRescanPreview, actions: OwnerActions) {
    val title = stringResource(R.string.broad_memory_review_title)
    val destination = stringResource(R.string.memory_rescan_cloud_space, result.space)
    val model = stringResource(R.string.memory_rescan_cloud_model, result.provider, result.model)
    val server = stringResource(R.string.memory_rescan_cloud_server, actions.memoryServer)
    val origin = result.origin?.let { stringResource(R.string.memory_rescan_cloud_origin, it) }
        ?: stringResource(R.string.memory_rescan_cloud_origin_host)
    val scope = stringResource(R.string.broad_memory_review_scope)
    val excerpts = stringResource(R.string.broad_memory_review_excerpts)
    val consent = stringResource(R.string.broad_memory_review_consent)
    val expiry = stringResource(R.string.broad_memory_review_expiry)
    Text(title, style = MaterialTheme.typography.titleMedium)
    Surface(shape = MaterialTheme.shapes.medium, color = MaterialTheme.colorScheme.surfaceContainerHigh) {
        Column(Modifier.fillMaxWidth().padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(destination, style = MaterialTheme.typography.titleSmall)
            Text(model, color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.titleSmall)
            Text(origin, style = MaterialTheme.typography.bodyMedium)
            Text(server, style = MaterialTheme.typography.bodyMedium)
        }
    }
    Text(scope)
    Text(excerpts)
    Text(consent)
    Text(expiry)
    val summary = listOf(title, destination, model, origin, server, scope, excerpts, consent, expiry).joinToString("\n\n")
    FilledTonalButton(enabled = actions.canChange && actions.canReviewWaitingMemories, onClick = {
        actions.review(Command.BroadRescanMemory, summary)
    }) { Text(stringResource(R.string.memory_rescan_cloud_confirm)) }
}

@Composable
private fun BroadCloudMemoryProgress(completed: UInt, pages: UInt) {
    Text(
        if (pages == 0u) stringResource(R.string.broad_memory_review_scanning)
        else stringResource(R.string.broad_memory_review_progress, completed.toString(), pages.toString()),
    )
}

@Composable
internal fun BroadCloudMemoryRescanPending(result: Outcome.BroadMemoryRescanPending, actions: OwnerActions) {
    BroadCloudMemoryProgress(result.completed, result.pages)
    OutlinedButton(onClick = { actions.load(Command.BroadMemoryRescanStatus) }) {
        Text(stringResource(R.string.memory_rescan_cloud_status))
    }
    val stop = stringResource(R.string.broad_memory_review_stop_warning)
    TextButton(enabled = actions.canChange, onClick = {
        actions.review(Command.CancelBroadMemoryRescan, stop)
    }) { Text(stringResource(R.string.broad_memory_review_stop)) }
    Text(stringResource(R.string.broad_memory_review_expiry))
    CloudMemoryCheckLater()
}

@Composable
internal fun BroadCloudMemoryRescanResult(result: Outcome.BroadMemoryRescanned, actions: OwnerActions) {
    if (result.pages > 0u) BroadCloudMemoryProgress(result.completed, result.pages)
    if (result.cancelled && result.added == 0u) {
        Text(stringResource(R.string.broad_memory_review_cancelled))
        return
    }
    Text(stringResource(R.string.memory_rescan_cloud_counts,
        result.scanned.toString(), result.skipped.toString(), result.added.toString(), result.existing.toString()))
    if (result.limited) Text(stringResource(R.string.memory_rescan_cloud_limited))
    Text(stringResource(if (result.added == 0u) R.string.local_review_empty else R.string.memory_rescan_cloud_waiting))
    OutlinedButton(enabled = actions.canReviewWaitingMemories, onClick = actions.waitingMemories) {
        Text(stringResource(R.string.memory_rescan_cloud_review))
    }
}
