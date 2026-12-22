package dev.harw.mobile

import android.net.Uri
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.DisableSelection
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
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
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.currentStateAsState
import java.io.InputStream
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileWorkspaceAgent
import uniffi.harw_mobile_ffi.MobileWorkspaceException
import uniffi.harw_mobile_ffi.MobileWorkspacePin
import uniffi.harw_mobile_ffi.MobileWorkspaceRead
import uniffi.harw_mobile_ffi.MobileWorkspaceSource
import uniffi.harw_mobile_ffi.MobileWorkspaceTarget
import uniffi.harw_mobile_ffi.MobileWorkspaceTools
import uniffi.harw_mobile_ffi.MobileWorkspaceVisit
import uniffi.harw_mobile_ffi.localAgentWorkspace
import uniffi.harw_mobile_ffi.stopLocalAgentWorkspace

internal enum class WorkspaceDocument { Target, PublicPin }

/** The system picker may take the Activity through the startup PIN. Carry
 * just the requested purpose, exact owner and public fingerprint in memory. */
internal class WorkspaceDocumentPick {
    data class Pick(
        val owner: PinnedOnionAnchor,
        val kind: WorkspaceDocument,
        val fingerprint: String,
        val uri: Uri? = null,
    )

    private var pending: Pick? = null
    var selected by mutableStateOf<Pick?>(null)
        private set

    fun begin(owner: PinnedOnionAnchor, kind: WorkspaceDocument, pin: MobileWorkspacePin): Boolean {
        if (pending != null || selected != null) return false
        pending = Pick(owner, kind, pin.agentFingerprintHex)
        return true
    }

    fun finish(state: WorkspaceState, kind: WorkspaceDocument, uri: Uri?) {
        val pick = pending ?: return
        if (pick.kind != kind) return
        pending = null
        if (state.endpointAnchor() == pick.owner && uri?.scheme == "content") {
            selected = pick.copy(uri = uri)
        }
    }

    fun clear() {
        pending = null
        selected = null
    }
}

internal fun readWorkspaceTarget(input: InputStream): ByteArray {
    val bytes = ByteArray(12 * 1024 + 1)
    var count = 0
    while (count < bytes.size) {
        val read = input.read(bytes, count, bytes.size - count)
        if (read < 0) break
        require(read > 0)
        count += read
    }
    require(count in 1 until bytes.size)
    return bytes.copyOf(count)
}

internal fun workspacePublicPin(pin: MobileWorkspacePin): String {
    require(pin.agentNode.matches(Regex("[a-zA-Z0-9._-]{1,128}")))
    require(pin.agentFingerprintHex.matches(Regex("[a-f0-9]{64}")))
    require(pin.agentPublicKeyHex.matches(Regex("[a-f0-9]{3904}")))
    return """
        # agent_fingerprint_hex = "${pin.agentFingerprintHex}"
        agent_node = "${pin.agentNode}"
        agent_public_key_hex = "${pin.agentPublicKeyHex}"
    """.trimIndent() + "\n"
}

internal fun workspaceFailure(error: Exception): Int = when (error) {
    is MobileWorkspaceException.SourceChanged -> R.string.workspace_reader_changed
    is MobileWorkspaceException.InvalidTarget -> R.string.workspace_reader_invalid
    is MobileWorkspaceException.WrongAgent -> R.string.workspace_reader_agent
    is MobileWorkspaceException.Denied -> R.string.workspace_reader_denied
    is MobileWorkspaceException.InvalidPath -> R.string.workspace_reader_invalid_path
    is MobileWorkspaceException.Failed -> R.string.workspace_reader_failed
    else -> R.string.workspace_reader_unavailable
}

@Composable
internal fun WorkspaceReaderDialog(
    connection: HarwConnection,
    picker: WorkspaceDocumentPick,
    choose: (WorkspaceDocument) -> Unit,
    onClose: () -> Unit,
) {
    val state by connection.state.collectAsState()
    val anchor = remember(connection) { connection.state.value.endpointAnchor() }
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val phase by lifecycle.currentStateAsState()
    val resolver = LocalContext.current.applicationContext.contentResolver
    val scope = rememberCoroutineScope()
    var agent by remember { mutableStateOf<MobileWorkspaceAgent?>(null) }
    var pin by remember { mutableStateOf<MobileWorkspacePin?>(null) }
    var target by remember { mutableStateOf<MobileWorkspaceTarget?>(null) }
    var source by remember { mutableStateOf<MobileWorkspaceSource?>(null) }
    var visit by remember { mutableStateOf<MobileWorkspaceVisit?>(null) }
    var tools by remember { mutableStateOf<MobileWorkspaceTools?>(null) }
    var result by remember { mutableStateOf<MobileWorkspaceRead?>(null) }
    var path by remember { mutableStateOf("") }
    var working by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<Int?>(null) }
    var saved by remember { mutableStateOf(false) }
    var retired by remember { mutableStateOf(false) }
    // Belongs to the on-device assistant, not to this view: closing keeps it.
    var inUse by remember { mutableStateOf(localAgentWorkspace()) }

    fun active() = !retired && lifecycle.currentState == Lifecycle.State.RESUMED &&
        anchor != null && connection.state.value.endpointAnchor() == anchor
    fun retire() {
        if (retired) return
        retired = true
        agent?.retire()
        visit?.close()
        target?.close()
        agent?.close()
        agent = null
        visit = null
        target = null
        path = ""
        result = null
        source = null
        pin = null
        tools = null
    }
    fun close() {
        retire()
        onClose()
    }
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) close()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            retire()
        }
    }

    LaunchedEffect(state.endpointAnchor()) {
        if (anchor != state.endpointAnchor()) {
            picker.clear()
            close()
        }
    }
    LaunchedEffect(phase, anchor) {
        if (!active() || anchor == null || agent != null) return@LaunchedEffect
        val pick = picker.selected
        if (pick != null) picker.clear()
        working = true
        try {
            val identity = connection.workspaceAgent(anchor)
            if (!active()) {
                identity.close()
                return@LaunchedEffect
            }
            agent = identity
            val public = identity.pin()
            pin = public
            val uri = pick?.uri ?: return@LaunchedEffect
            if (pick.owner != anchor || pick.fingerprint != public.agentFingerprintHex) {
                error = R.string.workspace_reader_changed
                return@LaunchedEffect
            }
            when (pick.kind) {
                WorkspaceDocument.PublicPin -> {
                    val bytes = workspacePublicPin(public).encodeToByteArray()
                    withContext(Dispatchers.IO) {
                        requireNotNull(resolver.openOutputStream(uri, "wt")).use { stream ->
                            currentCoroutineContext().ensureActive()
                            check(anchor == connection.state.value.endpointAnchor() && identity.isCurrent())
                            stream.write(bytes)
                        }
                    }
                    saved = active()
                }
                WorkspaceDocument.Target -> {
                    val bytes = withContext(Dispatchers.IO) {
                        requireNotNull(resolver.openInputStream(uri)).use(::readWorkspaceTarget)
                    }
                    if (!active()) return@LaunchedEffect
                    val reviewed = try { identity.review(bytes) } finally { bytes.fill(0) }
                    target = reviewed
                    source = reviewed.source()
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (failure: Exception) {
            error = if (failure is MobileWorkspaceException) workspaceFailure(failure)
                else R.string.workspace_reader_storage
        } finally {
            working = false
        }
    }

    fun select(kind: WorkspaceDocument) {
        if (!active() || working || anchor == null) return
        val public = pin ?: return
        if (!picker.begin(anchor, kind, public)) return
        try {
            choose(kind)
        } catch (_: Exception) {
            picker.clear()
            error = R.string.workspace_reader_storage
        }
    }

    fun read(directory: Boolean) {
        val one = visit ?: return
        if (!active() || working) return
        val requested = path
        working = true
        error = null
        result = null
        tools = null
        scope.launch {
            try {
                val received = one.read(requested, directory)
                if (active() && visit === one && agent?.isCurrent() == true) result = received
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                error = workspaceFailure(failure)
            } finally {
                if (visit === one) {
                    visit = null
                    one.close()
                }
                inUse = localAgentWorkspace()
                working = false
            }
        }
    }

    fun connect() {
        val exact = target ?: return
        if (!active() || working || visit != null) return
        working = true
        error = null
        result = null
        scope.launch {
            var opened: MobileWorkspaceVisit? = null
            try {
                val candidate = exact.connect()
                opened = candidate
                if (active() && target === exact && agent?.isCurrent() == true) {
                    tools = candidate.tools()
                    visit = candidate
                    opened = null
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                error = workspaceFailure(failure)
            } finally {
                opened?.close()
                inUse = localAgentWorkspace()
                working = false
            }
        }
    }

    fun useForAgent() {
        val exact = target ?: return
        if (!active() || working || visit != null) return
        working = true
        error = null
        result = null
        scope.launch {
            try {
                exact.useForLocalAgent()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                error = workspaceFailure(failure)
            } finally {
                inUse = localAgentWorkspace()
                working = false
            }
        }
    }

    fun stopAgentUse() {
        stopLocalAgentWorkspace()
        inUse = localAgentWorkspace()
    }

    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
        onDismissRequest = ::close,
        title = { Text(stringResource(R.string.workspace_reader_title)) },
        confirmButton = {
            TextButton(onClick = ::close) { Text(stringResource(R.string.workspace_reader_close)) }
        },
        text = {
            Column(
                Modifier.fillMaxWidth().heightIn(max = 540.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                inUse?.let {
                    val label = if (it.current) R.string.workspace_reader_agent_active
                        else R.string.workspace_reader_source
                    Text(stringResource(label, it.source.gatewayNode, it.source.gatewayFingerprintHex, it.source.session),
                        style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                    if (!it.current) Text(stringResource(R.string.workspace_reader_agent_ended))
                    OutlinedButton(onClick = ::stopAgentUse) {
                        Text(stringResource(R.string.workspace_reader_agent_stop))
                    }
                }
                if (anchor == null) Text(stringResource(R.string.workspace_reader_onion))
                else Text(stringResource(R.string.workspace_reader_enrollment))
                pin?.let {
                    Text(stringResource(R.string.workspace_reader_pin, it.agentNode, it.agentFingerprintHex),
                        style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                    if (source == null) {
                        OutlinedButton(enabled = !working, onClick = { select(WorkspaceDocument.PublicPin) }) {
                            Text(stringResource(R.string.workspace_reader_export))
                        }
                    }
                    OutlinedButton(enabled = !working, onClick = { select(WorkspaceDocument.Target) }) {
                        Text(stringResource(R.string.workspace_reader_select))
                    }
                }
                if (saved) Text(stringResource(R.string.workspace_reader_saved))
                source?.let {
                    Text(stringResource(R.string.workspace_reader_source, it.gatewayNode, it.gatewayFingerprintHex, it.session),
                        style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                    if (visit == null) {
                        Text(stringResource(R.string.workspace_reader_check))
                        OutlinedButton(enabled = !working, onClick = ::connect) {
                            Text(stringResource(R.string.workspace_reader_connect))
                        }
                        Text(stringResource(R.string.workspace_reader_agent_hint))
                        OutlinedButton(enabled = !working, onClick = ::useForAgent) {
                            Text(stringResource(R.string.workspace_reader_agent_use))
                        }
                    }
                }
                tools?.let {
                    if (!it.read && !it.listDirectory) Text(stringResource(R.string.workspace_reader_denied))
                    else {
                        Text(stringResource(R.string.workspace_reader_once))
                        OutlinedTextField(
                            value = path,
                            onValueChange = { value -> if (value.length <= 4096) path = value },
                            singleLine = true,
                            label = { Text(stringResource(R.string.workspace_reader_path)) },
                        )
                        if (it.read) OutlinedButton(enabled = path.isNotBlank(), onClick = { read(false) }) {
                            Text(stringResource(R.string.workspace_reader_read))
                        }
                        if (it.listDirectory) OutlinedButton(enabled = path.isNotBlank(), onClick = { read(true) }) {
                            Text(stringResource(R.string.workspace_reader_list))
                        }
                    }
                }
                if (working) Text(stringResource(R.string.workspace_reader_wait))
                error?.let { Text(stringResource(it), color = MaterialTheme.colorScheme.error) }
                result?.let { response ->
                    Text(stringResource(R.string.workspace_reader_untrusted), color = MaterialTheme.colorScheme.error)
                    if (response.truncated) Text(stringResource(R.string.workspace_reader_truncated))
                    DisableSelection {
                        Text(response.text, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                    }
                }
            }
        },
    )
}
