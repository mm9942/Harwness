package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalViewConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import uniffi.harw_mobile_ffi.MobileCore

/** One shell command waiting for the person's decision. */
internal class DeviceApproval(val argv: List<String>, val cwd: String?, val answer: CompletableDeferred<Boolean>)

/**
 * Shared platform implementations of the agent's device tools: the SAF-backed [SafStore] and the
 * [TermuxBridge]. [register] hands them to the Rust core before the on-device host starts.
 * Shell commands wait for an in-app approval dialog ([DeviceApprovalHost]); the bridge itself
 * adds a 60 s timeout that counts as declined.
 */
internal object DeviceTools {
    private val pendingState = MutableStateFlow<DeviceApproval?>(null)
    private val gate = Mutex()

    @Volatile private var saf: SafStore? = null
    @Volatile private var termux: TermuxBridge? = null

    val pending: StateFlow<DeviceApproval?> get() = pendingState

    fun files(context: Context): SafStore =
        saf ?: synchronized(this) { saf ?: SafStore(context.applicationContext).also { saf = it } }

    fun shell(context: Context): TermuxBridge =
        termux ?: synchronized(this) {
            termux ?: TermuxBridge(context.applicationContext, CommandApprover { argv, cwd -> askPerson(argv, cwd) }).also { termux = it }
        }

    private suspend fun askPerson(argv: List<String>, cwd: String?): Boolean =
        gate.withLock {
            val request = DeviceApproval(argv, cwd, CompletableDeferred())
            pendingState.value = request
            try {
                request.answer.await()
            } finally {
                if (pendingState.value === request) pendingState.value = null
            }
        }

    /** Registers shell and file access with the core; call before `connectLocal`. */
    fun register(context: Context, core: MobileCore) {
        core.setDeviceTools(shell(context), files(context))
    }
}

/** One quoted line per argument, so boundaries, control and bidi characters are visible. Never shortened. */
internal fun deviceApprovalLines(argv: List<String>): List<String> = argv.map(::quotedDeviceArgument)

private fun quotedDeviceArgument(value: String): String = "\"" + visibleOperatorCommandArgument(value) + "\""

/** Approval dialog for agent shell commands; place it once above all screens. */
@Composable
internal fun DeviceApprovalHost() {
    val request by DeviceTools.pending.collectAsState()
    val current = request ?: return
    // Scroll position and button state belong to exactly one request.
    key(current) { DeviceApprovalDialog(current) }
}

@Composable
private fun DeviceApprovalDialog(current: DeviceApproval) {
    // A second tap intended for the previous request must never approve this one.
    val doubleTapMillis = LocalViewConfiguration.current.doubleTapTimeoutMillis
    var ready by remember(current) { mutableStateOf(false) }
    LaunchedEffect(current) {
        delay(doubleTapMillis)
        ready = true
    }
    val lines = remember(current) { deviceApprovalLines(current.argv) }
    AlertDialog(
        onDismissRequest = { current.answer.complete(false) },
        properties = DialogProperties(dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.consent_device_title)) },
        text = {
            Column(
                Modifier.fillMaxWidth().heightIn(max = 360.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(R.string.consent_device_intro))
                lines.forEach { line -> Text(line, fontFamily = FontFamily.Monospace) }
                current.cwd?.let { cwd ->
                    Text(stringResource(R.string.consent_device_folder))
                    Text(quotedDeviceArgument(cwd), fontFamily = FontFamily.Monospace)
                }
            }
        },
        confirmButton = {
            TextButton(
                enabled = ready,
                onClick = { if (ready && DeviceTools.pending.value === current) current.answer.complete(true) },
            ) { Text(stringResource(R.string.consent_device_allow)) }
        },
        dismissButton = {
            TextButton(onClick = { current.answer.complete(false) }) { Text(stringResource(R.string.consent_device_deny)) }
        },
    )
}
