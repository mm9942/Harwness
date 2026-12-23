package dev.harw.mobile

import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource

/** The same text as STEER_MARKER in harw-session-host/src/host/session_control.rs. */
private const val AssistantInstructionMarker = "[harw-assistant] "

/** Only for the label of a user message. Anyone can write this text, so it proves nothing. */
internal fun isAssistantInstruction(text: String): Boolean = text.startsWith(AssistantInstructionMarker)

/** The text without the marker. Any other text is unchanged. Only for display, never for a comparison or a copy. */
internal fun userMessageText(text: String): String = text.removePrefix(AssistantInstructionMarker)

@Composable
internal fun userMessageLabel(text: String, own: String): String =
    if (isAssistantInstruction(text)) stringResource(R.string.uia_sessions_sent_by_assistant) else own
