package dev.harw.mobile

import android.content.Context
import android.view.KeyEvent
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp

internal enum class TerminalVolumeAction(val label: Int) {
    SystemVolume(R.string.terminal_volume_system),
    Enter(R.string.terminal_volume_enter),
    Interrupt(R.string.terminal_volume_interrupt),
    Escape(R.string.terminal_volume_escape),
    Tab(R.string.terminal_volume_tab);

    fun bytes(): ByteArray? = when (this) {
        SystemVolume -> null
        Enter -> remoteTerminalInput("\r")
        Interrupt -> remoteTerminalInput("c", ctrl = true)
        Escape -> remoteTerminalInput("\u001b")
        Tab -> remoteTerminalInput("\t")
    }
}

private fun terminalVolumePreference(key: Int): String =
    if (key == KeyEvent.KEYCODE_VOLUME_UP) "terminal_volume_up" else "terminal_volume_down"

internal fun readTerminalVolumeAction(context: Context, key: Int): TerminalVolumeAction {
    val fallback = if (key == KeyEvent.KEYCODE_VOLUME_UP) TerminalVolumeAction.Enter else TerminalVolumeAction.Interrupt
    val saved = context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE)
        .getString(terminalVolumePreference(key), null)
    return TerminalVolumeAction.entries.firstOrNull { it.name == saved } ?: fallback
}

@Composable
internal fun TerminalSettingsScreen(onBack: () -> Unit) {
    Column {
        HarwHeader(title = stringResource(R.string.remote_terminal_title), onBack = onBack) {}
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Text(stringResource(R.string.terminal_volume_settings))
            TerminalVolumeSetting(R.string.terminal_volume_up, KeyEvent.KEYCODE_VOLUME_UP)
            TerminalVolumeSetting(R.string.terminal_volume_down, KeyEvent.KEYCODE_VOLUME_DOWN)
        }
    }
}

@Composable
private fun TerminalVolumeSetting(label: Int, key: Int) {
    val context = LocalContext.current
    var action by remember(key) { mutableStateOf(readTerminalVolumeAction(context, key)) }
    var expanded by remember { mutableStateOf(false) }
    Box {
        OutlinedButton(onClick = { expanded = true }, modifier = Modifier.fillMaxWidth()) {
            Text(stringResource(label) + " · " + stringResource(action.label))
        }
        DropdownMenu(expanded, onDismissRequest = { expanded = false }) {
            for (candidate in TerminalVolumeAction.entries) {
                DropdownMenuItem(
                    text = { Text(stringResource(candidate.label)) },
                    onClick = {
                        action = candidate
                        expanded = false
                        context.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE).edit()
                            .putString(terminalVolumePreference(key), candidate.name).apply()
                    },
                )
            }
        }
    }
}
