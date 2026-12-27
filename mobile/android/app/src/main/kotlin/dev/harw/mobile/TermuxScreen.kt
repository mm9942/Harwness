package dev.harw.mobile

import android.content.pm.PackageManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.DeviceException
import uniffi.harw_mobile_ffi.ShellRequest

private const val TERMUX_PKG = "com.termux"
private const val TERMUX_RUN_PERMISSION = "com.termux.permission.RUN_COMMAND"
private const val TERMUX_SH = "/data/data/com.termux/files/usr/bin/sh"

@StringRes
private fun termuxFailure(e: Exception): Int = when (e) {
    is DeviceException.Disabled -> R.string.tools_screen_termux_disabled
    is DeviceException.Unavailable -> R.string.tools_screen_termux_unavailable
    is DeviceException.Declined -> R.string.tools_screen_termux_declined
    is DeviceException -> R.string.tools_screen_termux_failed
    else -> R.string.tools_screen_operation_failed
}

/**
 * Termux: Befehle über Termux RUN_COMMAND ausführen (Terminal des Kits, TerminalPane).
 * Der Schalter, die Berechtigung und der sichtbare Befehl sind die Freigabe; der Agent-Pfad
 * nutzt dieselbe Brücke mit eigener Freigabe-Rückfrage.
 */
@Composable
internal fun TermuxScreen(onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    // Der Nutzer tippt den Befehl hier selbst und sieht ihn: keine zweite Rückfrage.
    val bridge = remember { TermuxBridge(context.applicationContext, CommandApprover { _, _ -> true }) }
    var enabled by remember { mutableStateOf(bridge.isEnabled()) }
    var granted by remember {
        mutableStateOf(context.checkSelfPermission(TERMUX_RUN_PERMISSION) == PackageManager.PERMISSION_GRANTED)
    }
    val installed = remember {
        try {
            context.packageManager.getPackageInfo(TERMUX_PKG, 0)
            true
        } catch (_: PackageManager.NameNotFoundException) {
            false
        }
    }
    val permission = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted = it }
    var command by remember { mutableStateOf("") }
    var running by remember { mutableStateOf(false) }
    var output by remember { mutableStateOf<String?>(null) }
    var error by remember { mutableStateOf<Int?>(null) }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = "Termux", onBack = onBack) {}
        Column(
            Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Text(
                stringResource(R.string.tools_screen_termux_intro),
                style = MaterialTheme.typography.bodyMedium,
            )
            Text(
                if (installed) stringResource(R.string.tools_screen_termux_installed) else stringResource(R.string.tools_screen_termux_missing),
                color = if (installed) MaterialTheme.colorScheme.onSurface else MaterialTheme.colorScheme.error,
            )
            Row(verticalAlignment = Alignment.CenterVertically) {
                Text(stringResource(R.string.tools_screen_termux_allow), Modifier.weight(1f))
                Switch(checked = enabled, onCheckedChange = {
                    enabled = it
                    bridge.setEnabled(it)
                })
            }
            if (!granted) {
                Text(
                    stringResource(R.string.tools_screen_termux_permission_missing),
                    color = MaterialTheme.colorScheme.error,
                )
                OutlinedButton(onClick = { permission.launch(TERMUX_RUN_PERMISSION) }) { Text(stringResource(R.string.tools_screen_termux_request_permission)) }
            }
            Text(stringResource(R.string.tools_screen_termux_interactive), style = MaterialTheme.typography.titleSmall)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                listOf(
                    stringResource(R.string.tools_screen_termux_open_terminal) to "exec bash -l",
                    "claude" to "exec claude",
                    "codex" to "exec codex",
                ).forEach { (label, shell) ->
                    OutlinedButton(
                        enabled = installed && granted,
                        onClick = {
                            error = try {
                                bridge.launchInteractive(shell)
                                null
                            } catch (e: Exception) {
                                termuxFailure(e)
                            }
                        },
                    ) { Text(label) }
                }
            }
            Text(
                stringResource(R.string.tools_screen_termux_agents_note),
                style = MaterialTheme.typography.bodySmall,
            )
            OutlinedTextField(
                value = command,
                onValueChange = { command = it },
                label = { Text(stringResource(R.string.tools_screen_termux_command_label)) },
                modifier = Modifier.fillMaxWidth(),
            )
            Button(
                enabled = enabled && installed && granted && !running && command.isNotBlank(),
                onClick = {
                    val text = command
                    running = true
                    error = null
                    output = null
                    scope.launch {
                        try {
                            val result = withContext(Dispatchers.IO) {
                                bridge.run(
                                    ShellRequest(
                                        argv = listOf(TERMUX_SH, "-c", text),
                                        cwd = null,
                                        timeoutMs = SHELL_DEFAULT_TIMEOUT_MS.toULong(),
                                        maxOutputBytes = SHELL_MAX_OUTPUT_BYTES.toUInt(),
                                    ),
                                )
                            }
                            output = buildString {
                                if (result.timedOut) appendLine(context.getString(R.string.tools_screen_termux_timed_out))
                                result.exitCode?.let { appendLine(context.getString(R.string.tools_screen_termux_exit_code, it)) }
                                if (result.stdout.isNotEmpty()) appendLine(result.stdout)
                                if (result.stderr.isNotEmpty()) appendLine(result.stderr)
                                if (result.truncated) appendLine(context.getString(R.string.tools_screen_termux_truncated))
                            }
                        } catch (e: Exception) {
                            error = termuxFailure(e)
                        }
                        running = false
                    }
                },
            ) { Text(if (running) stringResource(R.string.tools_screen_termux_running) else stringResource(R.string.tools_screen_run)) }
            error?.let { StatusMessage(stringResource(it), error = true) }
            output?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        }
    }
}
