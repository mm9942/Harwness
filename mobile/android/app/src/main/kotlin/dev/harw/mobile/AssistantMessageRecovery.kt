package dev.harw.mobile

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.PersistableBundle
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner

/** Deliberately independent of the queue, even its size, until access is confirmed. */
@Composable
internal fun AssistantQueueAccessNote() {
    Text(stringResource(R.string.assistant_follow_up_access_pending), style = MaterialTheme.typography.bodySmall)
}

/** An explicit tap is the only way this message leaves the app. No text in saved state. */
@Composable
internal fun AssistantMessageRecovery(followUps: AssistantFollowUps, displayed: FollowUp, canCopy: () -> Boolean) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var status by remember(followUps, displayed) { mutableStateOf<Int?>(null) }
    Text(
        stringResource(status ?: R.string.assistant_follow_up_recover),
        style = MaterialTheme.typography.bodySmall,
        color = if (status == R.string.markdown_copied) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.error,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
    Row(Modifier.fillMaxWidth()) {
        TextButton(
            modifier = Modifier.weight(1f),
            onClick = {
                if (lifecycle.currentState == Lifecycle.State.RESUMED && canCopy()) {
                    status = if (followUps.copyRecovery(displayed) { copyRecoveredMessage(context, it) }) {
                        R.string.markdown_copied
                    } else {
                        R.string.assistant_follow_up_copy_failed
                    }
                }
            },
        ) { Text(stringResource(R.string.assistant_follow_up_copy)) }
        TextButton(modifier = Modifier.weight(1f), onClick = { followUps.dismissRecovery(displayed) }) {
            Text(stringResource(R.string.assistant_follow_up_discard_copy))
        }
    }
}

internal fun copyRecoveredMessage(context: Context, text: String): Boolean {
    return try {
        val clipboard = context.getSystemService(ClipboardManager::class.java) ?: return false
        val clip = ClipData.newPlainText(context.getString(R.string.temporary_chat_clip_label), text)
        clip.description.extras = PersistableBundle().apply { putBoolean("android.content.extra.IS_SENSITIVE", true) }
        clipboard.setPrimaryClip(clip)
        true
    } catch (_: RuntimeException) {
        false
    }
}
