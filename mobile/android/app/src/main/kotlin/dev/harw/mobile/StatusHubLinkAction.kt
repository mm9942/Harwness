package dev.harw.mobile

import android.net.Uri
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.DisableSelection
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.launch

// Android can remove the workspace while the document picker is in front
// of the startup PIN. Keep the pending visit in this window only, never on disk.
internal class StatusHubFilePick<T : Any> {
    var source by mutableStateOf<WorkspaceState?>(null)
        private set
    var item by mutableStateOf<T?>(null)
        private set

    fun begin(state: WorkspaceState): Boolean {
        if (source != null || !state.canLinkStatusHub()) return false
        source = state
        return true
    }

    fun finish(state: WorkspaceState, selected: T?) {
        if (item != null) return
        if (state !== source || selected == null) {
            clear()
        } else item = selected
    }

    fun clear() {
        source = null
        item = null
    }
}

@Composable
internal fun StatusHubLinkAction(
    connection: HarwConnection,
    state: WorkspaceState,
    files: StatusHubFilePick<Uri>,
    chooseFile: () -> Unit,
) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val scope = rememberCoroutineScope()
    var cameraSource by remember { mutableStateOf<WorkspaceState?>(null) }
    var review by remember { mutableStateOf<StatusHubLink?>(null) }
    var reading by remember { mutableStateOf(false) }
    var failure by remember(state.profileVisit(), state.deviceNodeId) { mutableStateOf<Int?>(null) }

    fun read(source: WorkspaceState, document: () -> String) {
        if (reading || review != null) return
        reading = true
        failure = null
        scope.launch {
            try {
                review = connection.reviewStatusHub(source, document)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: StatusHubIdentityMissing) {
                failure = R.string.harw_link_hub_identity_missing
            } catch (_: StatusHubCheckpointPresent) {
                failure = R.string.harw_link_hub_checkpoint
            } catch (_: Exception) {
                failure = R.string.harw_link_hub_invalid
            } finally {
                reading = false
            }
        }
    }

    LaunchedEffect(files.item) {
        val uri = files.item ?: return@LaunchedEffect
        val source = files.source
        files.clear()
        if (source === state) read(state) {
            requireNotNull(context.contentResolver.openInputStream(uri)).use(::readProfileDocument)
        }
    }
    val enabled = state.canLinkStatusHub() && !reading && review == null && files.source == null && cameraSource == null
    if (!state.canLinkStatusHub()) Text(stringResource(R.string.harw_link_hub_requires_onion))
    OutlinedButton(enabled = enabled, onClick = {
        if (files.begin(state)) try {
            chooseFile()
        } catch (_: Exception) {
            files.clear()
            failure = R.string.harw_link_hub_invalid
        }
    }) { Text(stringResource(R.string.harw_link_hub_file)) }
    OutlinedButton(enabled = enabled, onClick = {
        cameraSource = state
    }) { Text(stringResource(R.string.harw_link_hub_scan)) }
    failure?.let { StatusMessage(stringResource(it), error = true) }

    cameraSource?.let { source ->
        StatusHubQrScanner(
            onDecoded = { json ->
                if (cameraSource === source) {
                    cameraSource = null
                    read(source) { json }
                }
            },
            onDismiss = { cameraSource = null },
        )
    }

    review?.let { pending ->
        AlertDialog(
            onDismissRequest = { review = null },
            properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
            title = { Text(stringResource(R.string.harw_link_hub_review)) },
            text = {
                DisableSelection {
                    Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(stringResource(R.string.harw_link_hub_compare))
                        Text(stringResource(R.string.harw_route_onion_address))
                        Text(requireNotNull(pending.profile.onion), fontFamily = FontFamily.Monospace)
                        Text(stringResource(R.string.harw_link_hub_address))
                        Text(pending.hub.onion, fontFamily = FontFamily.Monospace)
                        Text(stringResource(R.string.harw_link_hub_node))
                        Text(pending.hub.nodeId, fontFamily = FontFamily.Monospace)
                        Text(stringResource(R.string.harw_link_hub_fingerprint))
                        Text(pending.hubFingerprint, fontFamily = FontFamily.Monospace)
                    }
                }
            },
            confirmButton = {
                TextButton(enabled = state === pending.source, onClick = {
                    if (review !== pending || lifecycle.currentState != Lifecycle.State.RESUMED) return@TextButton
                    review = null
                    connection.confirmStatusHub(pending)
                }) { Text(stringResource(R.string.harw_link_hub_confirm)) }
            },
            dismissButton = {
                TextButton(onClick = { review = null }) { Text(stringResource(android.R.string.cancel)) }
            },
        )
    }
}
