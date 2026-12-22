package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.InputChip
import androidx.compose.material3.InputChipDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.personalMemoryMessage

private const val MaxPersonalUiaMessageBytes = 4 * 1024

/** UI latch minted only for a newly confirmed native submit proof in this visit. */
internal class PersonalUiaComposerPermit {
    var used by mutableStateOf(false)
        private set

    var invalidated by mutableStateOf(false)
        private set
    var draft by mutableStateOf("")

    fun invalidate() {
        invalidated = true
    }

    fun acceptDocument(expected: String, preview: String): Boolean {
        if (used || invalidated || draft != expected || !validPersonalUiaMessage(preview)) return false
        draft = preview
        return true
    }

    fun consume(): Boolean {
        if (used || invalidated) return false
        used = true
        return true
    }
}

/** Only unsent text can cross a manual refresh within the same foreground selection. */
internal class PersonalUiaRetainedDraft(private val slot: Any, private val text: String) {
    fun restore(current: Any, fresh: PersonalUiaComposerPermit) {
        if (current === slot && !fresh.used && !fresh.invalidated && fresh.draft.isEmpty()) fresh.draft = text
    }
}

internal enum class PersonalUiaSubmitState { Sending, Confirmed, RefreshRequired, Stopped }

internal enum class PersonalUiaWriting { Hidden, Ready, ReadOnly, Reading, Older, Queue }

/**
 * What the writing area shows for the loaded page. An open message outcome is settled first.
 * While a reply is still running ([replying]) new text only joins the next messages.
 */
internal fun personalUiaWriting(
    loaded: Boolean, outcomeOpen: Boolean, permitted: Boolean, interactive: Boolean, older: Boolean,
    replying: Boolean = false,
): PersonalUiaWriting = when {
    replying -> PersonalUiaWriting.Queue
    !loaded || outcomeOpen -> PersonalUiaWriting.Hidden
    permitted -> PersonalUiaWriting.Ready
    older -> PersonalUiaWriting.Older
    interactive -> PersonalUiaWriting.ReadOnly
    else -> PersonalUiaWriting.Reading
}

internal fun validPersonalUiaMessage(text: String): Boolean {
    if (text.length > MaxPersonalUiaMessageBytes || text.isBlank() ||
        text.any { it.isISOControl() && it !in "\n\r\t" }
    ) return false
    val utf8 = runCatching { text.encodeToByteArray(throwOnInvalidSequence = true) }.getOrNull() ?: return false
    return utf8.size <= MaxPersonalUiaMessageBytes
}

@Composable
internal fun PersonalUiaComposer(
    permit: PersonalUiaComposerPermit,
    label: String,
    sendLabel: String,
    limitLabel: String,
    pausedLabel: String,
    reopenLabel: String,
    canReopen: Boolean,
    onReopen: () -> Unit,
    canSubmitNow: () -> Boolean,
    readingPart: () -> Boolean,
    onSubmit: (String) -> Unit,
    picks: PersonalUiaMemoryPicks? = null,
) {
    if (permit.used) return
    val currentProof by rememberUpdatedState(canSubmitNow)
    var expired by remember(permit) { mutableStateOf(false) }
    // A continuation temporarily borrows the native connection. Keep the draft
    // while the dialog blocks submission, then recheck the original proof.
    val paused by rememberUpdatedState(readingPart)
    if (permit.invalidated || expired || (!paused() && !canSubmitNow())) {
        if (permit.draft.isNotEmpty()) {
            OutlinedTextField(
                value = permit.draft,
                onValueChange = {},
                readOnly = true,
                label = { Text(label) },
                maxLines = 5,
                modifier = Modifier.fillMaxWidth(),
            )
        }
        Text(
            pausedLabel,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
        OutlinedButton(enabled = canReopen, onClick = onReopen) { Text(reopenLabel) }
        return
    }
    LaunchedEffect(permit) {
        // This only reads a local native flag. It never renews authority or contacts the server.
        while (paused() || currentProof()) delay(500)
        expired = true
    }
    LaunchedEffect(picks, picks?.rows?.isEmpty()) {
        // Shows in time that an entry has to be chosen again. It never contacts the server.
        while (picks != null && picks.rows.isNotEmpty()) {
            picks.refresh()
            delay(1_000)
        }
    }
    val valid = validPersonalUiaMessage(permit.draft)
    val fits = picks?.fits(permit.draft) ?: true
    if (picks != null && (picks.rows.isNotEmpty() || picks.refused)) MemoryPickChips(picks)
    val command = picks != null && picks.rows.isNotEmpty() && permit.draft.trimStart().startsWith("/")
    // The names of the entries count toward the same limit.
    val tooLong = valid && !fits && !command && picks?.rows?.all { it.current } == true
    if (command) {
        Text(
            stringResource(R.string.memory_pick_command),
            style = MaterialTheme.typography.bodySmall,
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
    }
    val palette = MaterialTheme.colorScheme
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        OutlinedTextField(
            value = permit.draft,
            onValueChange = { if (!permit.invalidated && it.length <= MaxPersonalUiaMessageBytes) permit.draft = it },
            label = { Text(label) },
            supportingText = { Text(limitLabel) },
            isError = permit.draft.isNotBlank() && (!valid || tooLong),
            minLines = 1,
            maxLines = 4,
            modifier = Modifier.weight(1f),
        )
        FilledIconButton(
            enabled = valid && fits && !paused(),
            colors = IconButtonDefaults.filledIconButtonColors(
                containerColor = palette.harwAccentButtonContainer(true),
                contentColor = palette.harwAccentButtonContent(true),
                disabledContainerColor = palette.harwAccentButtonContainer(false),
                disabledContentColor = palette.harwAccentButtonContent(false),
            ),
            onClick = {
                val text = permit.draft
                // Null keeps the draft and the proof while an entry has to be chosen again.
                val message = if (picks == null) text else picks.compose(text)
                if (message != null && !paused() && validPersonalUiaMessage(message) && canSubmitNow() && permit.consume()) {
                    permit.draft = ""
                    onSubmit(message)
                }
            },
        ) { Icon(Icons.AutoMirrored.Outlined.Send, contentDescription = sendLabel) }
    }
}

/** Entries of the next message. Each one stays until the owner removes it or chooses it again. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun MemoryPickChips(picks: PersonalUiaMemoryPicks) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        picks.rows.forEach { row ->
            val entry = stringResource(R.string.memory_pick_entry, row.space, row.fact, row.revision.toString())
            InputChip(
                selected = row.current,
                onClick = { picks.remove(picks.position(row.space, row.fact)) },
                label = { Text(if (row.current) entry else stringResource(R.string.memory_pick_stale, entry)) },
                trailingIcon = {
                    Icon(
                        Icons.Outlined.Close,
                        contentDescription = stringResource(R.string.memory_pick_detach, entry),
                        modifier = Modifier.size(InputChipDefaults.IconSize),
                    )
                },
            )
        }
    }
    val notices = listOfNotNull(
        R.string.memory_pick_again.takeIf { picks.rows.any { row -> !row.current } },
        R.string.memory_pick_refused.takeIf { picks.refused },
    )
    notices.forEach { notice ->
        Text(
            stringResource(notice),
            style = MaterialTheme.typography.bodySmall,
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
    }
}

/** A visible message. One that named entries shows them as its sources, not as a command. */
@Composable
internal fun PersonalUiaMessageText(role: MobilePersonalUiaMessageRole, text: String) {
    val recalled = remember(role, text) {
        if (role == MobilePersonalUiaMessageRole.USER) personalMemoryMessage(text) else null
    }
    if (recalled != null) {
        Text(
            stringResource(R.string.memory_pick_sources, recalled.entries.joinToString(" · ")),
            style = MaterialTheme.typography.labelSmall,
        )
    }
    Text(recalled?.text ?: text, style = MaterialTheme.typography.bodyMedium)
}

/** Two unsent texts as one, or null if they are too long together. */
internal fun joinPersonalUiaDrafts(first: String, second: String): String? = when {
    first.isBlank() -> second
    second.isBlank() -> first
    else -> "$first\n\n$second".takeIf(::validPersonalUiaMessage)
}

/** Writing while a reply is running. Nothing is sent from here. */
@Composable
internal fun PersonalUiaFollowUpComposer(
    draft: String,
    onDraft: (String) -> Unit,
    label: String,
    addLabel: String,
    limitLabel: String,
    canAdd: Boolean,
    onAdd: (String) -> Unit,
    stop: AssistantStop?,
    stopSupported: Boolean,
    onStop: () -> Unit,
) {
    val valid = validPersonalUiaMessage(draft)
    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
        OutlinedTextField(
            value = draft,
            onValueChange = { if (it.length <= MaxPersonalUiaMessageBytes) onDraft(it) },
            label = { Text(label) },
            supportingText = { Text(limitLabel) },
            isError = draft.isNotBlank() && !valid,
            minLines = 1,
            maxLines = 4,
            modifier = Modifier.fillMaxWidth(),
        )
        Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedButton(
                enabled = canAdd && valid,
                modifier = Modifier.weight(1f, fill = false),
                onClick = { if (validPersonalUiaMessage(draft)) onAdd(draft) },
            ) { Text(addLabel) }
            // The host answers once whether this message can still be stopped.
            if (stop != null) AssistantStopButton(stop, stopSupported, again = false, onStop = onStop)
        }
        if (stop != null) AssistantStopNote(stop, stopSupported)
        if (stop != null && stopSupported) {
            Text(stringResource(R.string.uia_live_stop_scope), style = MaterialTheme.typography.bodySmall)
        }
    }
}

@Composable
internal fun PersonalUiaSubmitNotice(
    state: PersonalUiaSubmitState,
    sending: String,
    confirmed: String,
    refreshRequired: String,
    stopped: String,
) {
    val message = when (state) {
        PersonalUiaSubmitState.Sending -> sending
        PersonalUiaSubmitState.Confirmed -> confirmed
        PersonalUiaSubmitState.RefreshRequired -> refreshRequired
        PersonalUiaSubmitState.Stopped -> stopped
    }
    Text(
        text = message,
        style = MaterialTheme.typography.bodyMedium,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
}
