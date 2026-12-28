package dev.harw.mobile

import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import kotlinx.coroutines.launch

/** This display has no serialized consent, launch intent or account selector. */
@Composable
internal fun SeriesReadDialog(activity: MainActivity) {
    // The scope must survive removal of this question while the owner
    // rechecks the foreground connection on the main dispatcher.
    val scope = rememberCoroutineScope()
    val pending by OwnerWindow.seriesQuestion.collectAsState()
    val question = pending ?: return
    if (!question.owner.presentTo(activity)) return
    fun answer(requested: Boolean) {
        scope.launch {
            question.answer(requested && !activity.isFinishing &&
                activity.lifecycle.currentState == Lifecycle.State.RESUMED)
        }
    }
    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
        onDismissRequest = { answer(false) },
        title = { Text("Seriengedächtnis für diese Übersetzung?") },
        text = { Text(question.message) },
        confirmButton = { TextButton(onClick = { answer(true) }) { Text("Einmal erlauben") } },
        dismissButton = { TextButton(onClick = { answer(false) }) { Text("Nicht erlauben") } },
    )
}
