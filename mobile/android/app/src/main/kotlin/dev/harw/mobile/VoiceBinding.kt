package dev.harw.mobile

import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalView
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.core.content.ContextCompat
import android.Manifest
import android.content.pm.PackageManager
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue

internal enum class VoiceSlot {
    NEW, SESSION, PERSONAL, PERSONAL_QUEUE, CLOUD, SHARED, ROOM, TEMPORARY, ADVICE,
    REWRITE, QUEUE_EDIT, ASSISTANT_EDIT, INSTRUCTION, BROWSER_UIA,
}

// Provide only at the authenticated destination subtree. A slot never grants authority.
// current() must check the real epoch and destination even before recomposition.
// open() must atomically bind the owner, slot and exact draft revision. Its ingress
// becomes stale on any revision change (including ABA), logout, lock or invalidation.
internal interface VoiceScope {
    fun current(slot: VoiceSlot): Boolean
    fun open(slot: VoiceSlot, selection: TextRange): VoiceIngress?
    // Pure lookup from the current authorized snapshot. No I/O during composition.
    fun playback(messageId: String): VoiceMessage? = null
}

internal val LocalVoiceScope = staticCompositionLocalOf<VoiceScope?> { null }

internal class VoiceRoute(
    val slot: VoiceSlot,
    val anchor: Any?,
    val current: () -> Boolean,
    val accepts: (String) -> Boolean = { it.isNotBlank() },
    val allowDirect: Boolean = false,
    val personal: PersonalVoiceEditor? = null,
)

@Composable
internal fun BoundVoiceInput(
    route: VoiceRoute, value: String, onValueChange: (String) -> Unit, hint: String,
    modifier: Modifier = Modifier, enabled: Boolean = true, readOnly: Boolean = false,
    keyboardOptions: KeyboardOptions = KeyboardOptions.Default,
    leading: (@Composable () -> Unit)? = null,
    duringCapture: (@Composable RowScope.() -> Unit)? = null,
    actions: @Composable RowScope.() -> Unit,
) {
    val endpoint = LocalVoiceScope.current
    var typed by remember(endpoint, route.slot, route.anchor) {
        mutableStateOf(TextFieldValue(value, TextRange(value.length)))
    }
    val field = if (typed.text == value) typed else TextFieldValue(value, TextRange(value.length))
    SideEffect { if (typed.text != value) typed = field }
    BoundVoiceInput(route, field, {
        typed = it
        if (value != it.text) onValueChange(it.text)
    }, hint, modifier, enabled, readOnly, null, keyboardOptions, leading, duringCapture, actions)
}

@Composable
internal fun BoundVoiceInput(
    route: VoiceRoute, value: TextFieldValue, onValueChange: (TextFieldValue) -> Unit, hint: String,
    modifier: Modifier = Modifier, enabled: Boolean = true, readOnly: Boolean = false,
    validationError: String? = null, keyboardOptions: KeyboardOptions = KeyboardOptions.Default,
    leading: (@Composable () -> Unit)? = null,
    duringCapture: (@Composable RowScope.() -> Unit)? = null,
    actions: @Composable RowScope.() -> Unit,
) {
    val endpoint = LocalVoiceScope.current
    val window = LocalView.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val policy by rememberUpdatedState(route)
    val field by rememberUpdatedState(value)
    val edit by rememberUpdatedState(onValueChange)
    val editable by rememberUpdatedState(enabled && !readOnly)
    val owner = remember(endpoint, route.slot, route.anchor, window, lifecycle) {
        object : VoiceOwner {
            override fun current() = editable && policy.current() && endpoint?.current(policy.slot) == true

            override fun open(draft: TextFieldValue, report: (VoiceSignal) -> Unit): VoiceTake? {
                if (!current() || field != draft) return null
                val ingress = endpoint?.open(policy.slot, draft.selection) ?: return null
                val same = {
                    current() && field.text == draft.text && field.selection == draft.selection &&
                        lifecycle.currentState == Lifecycle.State.RESUMED && window.hasWindowFocus() &&
                        ContextCompat.checkSelfPermission(window.context, Manifest.permission.RECORD_AUDIO) ==
                            PackageManager.PERMISSION_GRANTED
                }
                val personal = if (policy.slot == VoiceSlot.PERSONAL) {
                    val editor = policy.personal
                    val link = try {
                        val grant = ingress.personalGrant
                        if (editor == null || grant == null) null
                        else PersonalSpeechLink.open(draft, grant, editor, same)
                    } catch (_: RuntimeException) { null }
                    if (link == null) {
                        ingress.revokeAndClose()
                        return null
                    }
                    link
                } else null
                return try {
                    AndroidVoiceTake(window.context, ingress, same, { candidate ->
                        if (same() && policy.accepts(candidate.text)) {
                            edit(candidate)
                            true
                        } else false
                    }, report, { draft.text.isEmpty() && policy.allowDirect }, { policy.accepts(it) }, personal)
                } catch (_: RuntimeException) {
                    personal?.close()
                    ingress.revokeAndClose()
                    null
                }
            }
        }
    }
    VoiceChatInput(owner, value, onValueChange, hint, modifier, enabled, readOnly, validationError,
        keyboardOptions, leading, duringCapture, actions)
}

internal interface VoiceMessage {
    val identity: Any
    val peaks: List<Float> // bounded approved projection of this exact message only
    val positionMs: Long
    val durationMs: Long
    val playing: Boolean
    val available: Boolean
    fun toggle()
    fun stop()
}
