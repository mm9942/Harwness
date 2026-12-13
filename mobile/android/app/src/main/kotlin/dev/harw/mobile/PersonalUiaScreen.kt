package dev.harw.mobile

import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.io.InputStream
import kotlinx.coroutines.CancellationException
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaPresentation
import uniffi.harw_mobile_ffi.ServerProfile

private const val MaxPersonalUiaSelectionBytes = 4096

internal data class PersonalUiaSource(
    val profile: ServerProfile,
    val profileVisit: SessionProfileVisit,
    val generation: Long,
    val deviceNodeId: String,
)

internal fun personalUiaSource(state: WorkspaceState): PersonalUiaSource? {
    if (state.local || !state.canSetUp || state.forgetting || !state.online || state.activeRoute != ConnectionRoute.ONION) return null
    return PersonalUiaSource(
        state.profile ?: return null,
        state.profileVisit() ?: return null,
        state.generation ?: return null,
        state.deviceNodeId ?: return null,
    )
}

internal fun readPersonalUiaSelection(input: InputStream): ByteArray {
    val bytes = ByteArray(MaxPersonalUiaSelectionBytes + 1)
    var size = 0
    while (size < bytes.size) {
        val count = input.read(bytes, size, bytes.size - size)
        if (count < 0) break
        require(count > 0) { "Empty read from selection document" }
        size += count
    }
    require(size in 1..MaxPersonalUiaSelectionBytes) { "Invalid selection document size" }
    return bytes.copyOf(size)
}

private data class PersonalUiaRead(val source: PersonalUiaSource, val uri: Uri)

@Composable
internal fun PersonalUiaScreen(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    viewingLocal: Boolean,
    privateChatAvailable: Boolean,
    onOpenPrivate: () -> Unit,
    onBack: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var pickerSource by remember { mutableStateOf<PersonalUiaSource?>(null) }
    var read by remember { mutableStateOf<PersonalUiaRead?>(null) }
    var presentation by remember(source) { mutableStateOf<MobilePersonalUiaPresentation?>(null) }
    var unavailable by remember(source) { mutableStateOf(false) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val expected = pickerSource
        pickerSource = null
        if (uri != null && expected != null && expected == source && connection.personalUiaSourceCurrent(expected)) {
            read = PersonalUiaRead(expected, uri)
        }
    }
    DisposableEffect(lifecycle, source) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                presentation = null
                unavailable = false
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    LaunchedEffect(lifecycle, connection, source, read) {
        val pending = read ?: return@LaunchedEffect
        if (pending.source != source || !connection.personalUiaSourceCurrent(pending.source)) {
            if (read === pending) read = null
            return@LaunchedEffect
        }
        var started = false
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (started || read !== pending) return@repeatOnLifecycle
            started = true
            presentation = null
            unavailable = false
            try {
                val result = connection.readPersonalUiaPresentation(pending.source, pending.uri)
                if (read === pending && connection.personalUiaSourceCurrent(pending.source) &&
                    lifecycle.currentState == Lifecycle.State.RESUMED
                ) {
                    presentation = result
                    unavailable = result == null
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (read === pending && connection.personalUiaSourceCurrent(pending.source) &&
                    lifecycle.currentState == Lifecycle.State.RESUMED
                ) unavailable = true
            } finally {
                if (read === pending) read = null
            }
        }
    }
    val current = presentation.takeIf { source != null && connection.personalUiaSourceCurrent(source) }
    Column(Modifier.fillMaxSize()) {
        HarwHeader(current?.displayName ?: stringResource(R.string.personal_uia_title), onBack) {}
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            val status = when {
                current != null -> when (current.availability) {
                    MobilePersonalUiaAvailability.AVAILABLE -> R.string.personal_uia_presentation_available
                    MobilePersonalUiaAvailability.CONNECTING -> R.string.personal_uia_presentation_connecting
                    MobilePersonalUiaAvailability.OFFLINE -> R.string.personal_uia_presentation_offline
                }
                read != null -> R.string.personal_uia_checking
                unavailable -> R.string.personal_uia_check_failed
                source == null -> R.string.personal_uia_requires_onion
                else -> R.string.personal_uia_unavailable
            }
            Text(stringResource(status), style = MaterialTheme.typography.bodyMedium)
            OutlinedButton(
                enabled = source != null && pickerSource == null && read == null,
                onClick = {
                    if (source != null && connection.personalUiaSourceCurrent(source)) {
                        pickerSource = source
                        picker.launch(arrayOf("application/json", "text/plain", "application/octet-stream"))
                    }
                },
            ) { Text(stringResource(R.string.personal_uia_import_selection)) }
            OutlinedButton(onClick = onOpenPrivate, enabled = privateChatAvailable) {
                Text(stringResource(if (viewingLocal) R.string.personal_uia_private_local else R.string.personal_uia_private_cloud))
            }
        }
    }
}
