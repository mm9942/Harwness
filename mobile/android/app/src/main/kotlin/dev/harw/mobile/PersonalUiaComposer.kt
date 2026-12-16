package dev.harw.mobile

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import kotlinx.coroutines.delay

private const val MaxPersonalUiaMessageBytes = 4 * 1024

/** UI latch minted only for a newly confirmed native submit proof in this visit. */
internal class PersonalUiaComposerPermit {
    var used by mutableStateOf(false)
        private set

    fun consume(): Boolean {
        if (used) return false
        used = true
        return true
    }
}

internal enum class PersonalUiaSubmitState { Sending, Confirmed, RefreshRequired }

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
    canSubmitNow: () -> Boolean,
    readingPart: () -> Boolean,
    onSubmit: (String) -> Unit,
) {
    val currentProof by rememberUpdatedState(canSubmitNow)
    var expired by remember(permit) { mutableStateOf(false) }
    // A continuation temporarily borrows the native connection. Keep the draft
    // while the dialog blocks submission, then recheck the original proof.
    val paused by rememberUpdatedState(readingPart)
    if (permit.used || expired || (!paused() && !canSubmitNow())) return
    LaunchedEffect(permit) {
        // This only reads a local native flag. It never renews authority or contacts the server.
        while (paused() || currentProof()) delay(500)
        expired = true
    }
    // Drafts belong to this proof and this composition. Android never saves them.
    var draft by remember(permit) { mutableStateOf("") }
    val valid = validPersonalUiaMessage(draft)
    OutlinedTextField(
        value = draft,
        onValueChange = { if (it.length <= MaxPersonalUiaMessageBytes) draft = it },
        label = { Text(label) },
        supportingText = { Text(limitLabel) },
        isError = draft.isNotBlank() && !valid,
        minLines = 2,
        maxLines = 5,
        modifier = Modifier.fillMaxWidth(),
    )
    Button(
        enabled = valid && !paused(),
        onClick = {
            val text = draft
            if (!paused() && validPersonalUiaMessage(text) && canSubmitNow() && permit.consume()) {
                draft = ""
                onSubmit(text)
            }
        },
    ) { Text(sendLabel) }
}

@Composable
internal fun PersonalUiaSubmitNotice(
    state: PersonalUiaSubmitState,
    sending: String,
    confirmed: String,
    refreshRequired: String,
) {
    val message = when (state) {
        PersonalUiaSubmitState.Sending -> sending
        PersonalUiaSubmitState.Confirmed -> confirmed
        PersonalUiaSubmitState.RefreshRequired -> refreshRequired
    }
    Text(
        text = message,
        style = MaterialTheme.typography.bodyMedium,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
}
