package dev.harw.mobile

import android.net.Uri
import android.os.Handler
import android.os.Looper
import android.os.SystemClock
import android.system.Os
import android.system.OsConstants
import android.util.AtomicFile
import androidx.activity.compose.LocalActivityResultRegistryOwner
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContracts
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.io.File
import java.security.SecureRandom
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import java.util.Locale
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.Domain
import uniffi.harw_mobile_ffi.LocalSessionExposure
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileEndpoint
import uniffi.harw_mobile_ffi.MobileEndpointAccess
import uniffi.harw_mobile_ffi.MobileEndpointAccessKind
import uniffi.harw_mobile_ffi.MobileEndpointAccesses
import uniffi.harw_mobile_ffi.MobileEndpointActivity
import uniffi.harw_mobile_ffi.MobileEndpointApprovalKind
import uniffi.harw_mobile_ffi.MobileEndpointCapabilities
import uniffi.harw_mobile_ffi.MobileEndpointCertainty
import uniffi.harw_mobile_ffi.MobileEndpointCompared
import uniffi.harw_mobile_ffi.MobileEndpointComparedEvent
import uniffi.harw_mobile_ffi.MobileEndpointDestination
import uniffi.harw_mobile_ffi.MobileEndpointEvent
import uniffi.harw_mobile_ffi.MobileEndpointFeature
import uniffi.harw_mobile_ffi.MobileEndpointFile
import uniffi.harw_mobile_ffi.MobileEndpointFinding
import uniffi.harw_mobile_ffi.MobileEndpointInspection
import uniffi.harw_mobile_ffi.MobileEndpointLane
import uniffi.harw_mobile_ffi.MobileEndpointMark
import uniffi.harw_mobile_ffi.MobileEndpointOperation as Action
import uniffi.harw_mobile_ffi.MobileEndpointOwner
import uniffi.harw_mobile_ffi.MobileEndpointPresence
import uniffi.harw_mobile_ffi.MobileEndpointProvider
import uniffi.harw_mobile_ffi.MobileEndpointPurpose
import uniffi.harw_mobile_ffi.MobileEndpointReply
import uniffi.harw_mobile_ffi.MobileEndpointReview
import uniffi.harw_mobile_ffi.MobileEndpointSensitivity
import uniffi.harw_mobile_ffi.MobileEndpointSource
import uniffi.harw_mobile_ffi.MobileEndpointSourceState
import uniffi.harw_mobile_ffi.MobileEndpointStage
import uniffi.harw_mobile_ffi.MobileEndpointStatus as Status
import uniffi.harw_mobile_ffi.MobileEndpointVisit
import uniffi.harw_mobile_ffi.MobileEndpointWaitReason
import uniffi.harw_mobile_ffi.MobileEndpointWork
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileRecoveryAction
import uniffi.harw_mobile_ffi.MobileRecoveryVerification
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileStandingDiagnosis
import uniffi.harw_mobile_ffi.MobileStandingEnd
import uniffi.harw_mobile_ffi.MobileStandingGrant
import uniffi.harw_mobile_ffi.MobileStandingPhase
import uniffi.harw_mobile_ffi.MobileStandingShares
import uniffi.harw_mobile_ffi.MobileStandingStatus
import uniffi.harw_mobile_ffi.MobileStandingStore
import uniffi.harw_mobile_ffi.MobileStandingViewers
import uniffi.harw_mobile_ffi.MobileStandingWithdrawal

private const val StandingDocument = "standing-diagnosis-v1.json"
private const val MaxStandingBytes = 64 * 1024L

/** Never throws into Rust. An unreadable document means that there is no grant. */
private class StandingFile(directory: File) : MobileStandingStore {
    private val file = AtomicFile(File(directory, StandingDocument))

    override fun load(): String? = try {
        file.openRead().use { input ->
            if (input.channel.size() > MaxStandingBytes) null
            else input.readBytes().decodeToString(throwOnInvalidSequence = true)
        }
    } catch (_: Exception) {
        null
    }

    /** True only for confirmed bytes. A withdrawn grant must not return after a power loss. */
    override fun save(document: String): Boolean = try {
        val bytes = document.encodeToByteArray()
        val output = file.startWrite()
        try {
            output.write(bytes)
            output.fd.sync()
            file.finishWrite(output)
        } catch (error: Exception) {
            file.failWrite(output)
            throw error
        }
        val directory = Os.open(
            requireNotNull(file.baseFile.parentFile).path,
            OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC, 0,
        )
        try {
            Os.fsync(directory)
        } finally {
            Os.close(directory)
        }
        file.readFully().contentEquals(bytes)
    } catch (_: Exception) {
        false
    }
}

internal data class StandingDiagnosisView(
    val status: MobileStandingStatus,
    val accesses: MobileEndpointAccesses,
)

/** The standing grant of this phone. Unlike a visit it outlives the dialog, a pause and the
 * core, so [EndpointAccess.suspendAll] and [EndpointAccess.stopAll] do not end it. A pause only
 * hides the chat which the grant may name. Rust decides about access. This only orders the
 * calls and mirrors the state. */
internal class StandingDiagnosis(private val scope: CoroutineScope) {
    private val mutableView = MutableStateFlow<StandingDiagnosisView?>(null)
    /** Null without a loaded core. */
    val view = mutableView.asStateFlow()
    private val order = Mutex()
    // The core can be loaded on another thread. All else belongs to the scope's main thread.
    @Volatile private var generation = Any()
    private var native: MobileStandingDiagnosis? = null
    private var watch: Job? = null
    private val sessionOrder = Any()
    @Volatile private var session: LocalSessionExposure? = null

    fun attach(core: MobileCore, directory: File) {
        val visit = Any()
        generation = visit
        scope.launch {
            order.withLock {
                if (generation !== visit || native != null) return@withLock
                val opened = try {
                    withContext(Dispatchers.IO) { core.standingDiagnosis(StandingFile(directory)) }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    return@withLock
                }
                if (generation === visit) {
                    native = opened
                    observe(opened)
                } else {
                    withContext(Dispatchers.IO) { end(opened) }
                }
            }
        }
    }

    /** Before the core goes away. The grant stays stored, and nothing is written after the end. */
    fun detach(): Job {
        generation = Any()
        return scope.launch {
            order.withLock {
                val ended = native ?: return@withLock
                native = null
                watch?.cancel()
                mutableView.value = null
                withContext(Dispatchers.IO) { end(ended) }
            }
        }
    }

    private fun end(standing: MobileStandingDiagnosis) {
        try {
            standing.retire()
        } catch (_: Exception) {
            // Closing below also stops the share and releases the document.
        } finally {
            standing.close()
        }
    }

    suspend fun viewers(): MobileStandingViewers =
        (native ?: throw MobileException.Disconnected()).viewers()

    /** In the scope of the app, because the lock screen can close the dialog meanwhile. */
    fun grant(
        reviewId: ULong, domain: Domain, allowCapture: Boolean, allowSubscribe: Boolean,
        exposure: LocalSessionExposure? = null, onResult: (Boolean) -> Unit,
    ) = act(onResult) { it.grant(reviewId, domain, allowCapture, allowSubscribe, exposure) }

    /** The chat of the grant is readable from here until it is hidden. The calls run on several
     * threads, so each one applies the latest choice and a hidden chat stays hidden. */
    fun attachSession(exposure: LocalSessionExposure?) {
        session = exposure
        act { standing -> synchronized(sessionOrder) { standing.attachSession(session) } }
    }

    fun hideSession() = attachSession(null)

    /** Local access ends at once. A failed save shows as [MobileStandingStatus.unsaved]. */
    fun withdraw() = act { it.withdraw() }

    /** Ends running recordings only. Live views and the grant stay. */
    fun stopCaptures() = act { it.stopCaptures() }

    fun refresh() = act { }

    private fun act(onResult: (Boolean) -> Unit = {}, call: (MobileStandingDiagnosis) -> Unit) {
        scope.launch {
            val current = native
            val done = current != null && try {
                withContext(Dispatchers.IO) { call(current) }
                true
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                false
            }
            if (current != null && native === current) observe(current)
            onResult(done)
        }
    }

    private fun observe(current: MobileStandingDiagnosis) {
        watch?.cancel()
        watch = scope.launch {
            while (native === current) {
                val next = try {
                    withContext(Dispatchers.IO) { StandingDiagnosisView(current.status(), current.accesses()) }
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    break
                }
                if (native !== current) break
                mutableView.value = next
                if (next.status.grant == null && !next.status.unsaved) break
                delay(2_000L)
            }
        }
    }
}

private const val EndpointFileKey = "endpoint-diagnosis-file"
private const val EndpointFileName = "harw-diagnosis.json"

/** A reviewed diagnosis file. Kept only in the memory of this process and never past [expires]. */
private class EndpointFileTicket(val file: MobileEndpointFile, private val expires: Long) {
    fun remaining() = (expires - SystemClock.elapsedRealtime()).coerceAtLeast(0L)
}

/** At most one file. The system save dialog pauses the app, which ends every visit, and the
 * app lock can close the settings meanwhile. Only the reviewed file outlives both. */
private object EndpointFiles {
    var ticket by mutableStateOf<EndpointFileTicket?>(null)
        private set
    /** The system asks for a place, or the chosen place is being written. */
    var choosing by mutableStateOf(false)
        private set
    var notice by mutableStateOf<Int?>(null)
        private set
    private var writing = false
    private val main = Handler(Looper.getMainLooper())
    private var expiry: Runnable? = null

    fun begin(next: EndpointFileTicket) {
        clear()
        ticket = next
        val end = Runnable {
            if (ticket === next) {
                ticket = null
                expiry = null
                notice = R.string.endpoint_file_expired
            }
        }
        expiry = end
        main.postDelayed(end, next.remaining())
    }

    /** False without a file or while the last choice is not settled. */
    fun choose(): Boolean {
        if (choosing || (ticket?.remaining() ?: 0L) == 0L) return false
        notice = null
        choosing = true
        return true
    }

    /** The system dialog was closed without a place. The file stays for another try. */
    fun cancelled() {
        choosing = false
    }

    /** An answer comes before the app resumes. Without one by then, there is none. */
    fun resumed() {
        if (!writing) choosing = false
    }

    fun write() {
        choosing = true
        writing = true
    }

    fun written() {
        writing = false
        choosing = false
    }

    fun failed() {
        notice = R.string.endpoint_file_failed
    }

    fun saved() {
        forget()
        notice = R.string.endpoint_file_saved
    }

    fun clear() {
        forget()
        notice = null
        choosing = false
    }

    private fun forget() {
        expiry?.let { main.removeCallbacks(it) }
        expiry = null
        ticket = null
    }
}

/** The app lock can close the dialog while the system asks for a place. */
internal fun endpointFileWaiting(): Boolean = EndpointFiles.choosing || EndpointFiles.ticket != null

/** An answer that arrives while the dialog is gone waits in the registry until the same
 * key is registered again. */
@Composable
private fun rememberEndpointFileSaver(receive: (Uri?) -> Unit): ActivityResultLauncher<String>? {
    val registry = checkNotNull(LocalActivityResultRegistryOwner.current).activityResultRegistry
    val callback by rememberUpdatedState(receive)
    var launcher by remember(registry) { mutableStateOf<ActivityResultLauncher<String>?>(null) }
    DisposableEffect(registry) {
        val registered = registry.register(
            EndpointFileKey, ActivityResultContracts.CreateDocument("application/json"),
        ) { uri -> callback(uri) }
        launcher = registered
        onDispose { registered.unregister() }
    }
    return launcher
}

/** Shows the complete text that is written, never shortened or formatted again. */
@Composable
private fun EndpointFileReview(
    ticket: EndpointFileTicket?, @StringRes notice: Int?, enabled: Boolean, onSave: () -> Unit, onDiscard: () -> Unit,
) {
    AlertDialog(
        properties = DialogProperties(dismissOnClickOutside = false, securePolicy = SecureFlagPolicy.SecureOn),
        onDismissRequest = onDiscard,
        title = { Text(stringResource(R.string.endpoint_file_title)) },
        text = {
            Column(
                Modifier.heightIn(max = 540.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                notice?.let { Text(stringResource(it)) }
                if (ticket != null) {
                    val file = ticket.file
                    val size = remember(file) { file.text.encodeToByteArray().size }
                    Text(stringResource(R.string.endpoint_file_review))
                    Text(stringResource(R.string.endpoint_file_facts, file.events.toString(), size.toString()))
                    if (file.missing > 0uL) {
                        Text(
                            stringResource(R.string.endpoint_file_missing, file.missing.toString()),
                            color = MaterialTheme.colorScheme.error,
                        )
                    } else if (file.gap) {
                        Text(stringResource(R.string.endpoint_gap), color = MaterialTheme.colorScheme.error)
                    }
                    Text(file.text, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall)
                }
            }
        },
        confirmButton = {
            if (ticket != null) {
                TextButton(enabled = enabled, onClick = onSave) { Text(stringResource(R.string.endpoint_file_save)) }
            }
        },
        dismissButton = {
            TextButton(onClick = onDiscard) {
                Text(stringResource(if (ticket != null) R.string.endpoint_file_discard else R.string.harw_diagnostics_close))
            }
        },
    )
}

@Composable
internal fun EndpointDisclosureBar(access: EndpointAccess) {
    EndpointTimedBar(access)
    EndpointStandingBar(access.standing)
}

/** As long as the grant exists, also while nothing is connected. Ending it takes one tap. */
@Composable
private fun EndpointStandingBar(standing: StandingDiagnosis) {
    val view by standing.view.collectAsState()
    val status = view?.status ?: return
    val grant = status.grant
    if (grant == null && !status.unsaved) return
    Surface(color = MaterialTheme.colorScheme.tertiaryContainer) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) { EndpointStandingFacts(status) }
            if (grant != null) Column(horizontalAlignment = Alignment.End) { EndpointStandingActions(standing, status) }
        }
    }
}

@Composable
private fun EndpointStandingFacts(status: MobileStandingStatus) {
    val small = MaterialTheme.typography.bodySmall
    val locale = LocalConfiguration.current.locales[0]
    status.grant?.let { grant ->
        Text(
            stringResource(
                R.string.endpoint_standing_active, grant.device, stringResource(grant.domain.diagnosticLabel),
                endpointFactTime(grant.sinceMs, locale, ZoneId.systemDefault()),
            ),
            style = small,
        )
        status.phase.endpointLabel?.let { Text(stringResource(it), style = small) }
        status.activity?.let { EndpointRunning(it) }
    }
    if (status.unsaved) {
        Text(stringResource(R.string.endpoint_standing_unsaved), color = MaterialTheme.colorScheme.error, style = small)
    }
}

@Composable
private fun EndpointRunning(activity: MobileEndpointActivity) {
    val small = MaterialTheme.typography.bodySmall
    Text(
        stringResource(R.string.endpoint_counts, activity.captures.toString(), activity.subscriptions.toString()),
        style = small,
    )
    if (activity.purposes.isNotEmpty()) {
        Text(
            stringResource(R.string.endpoint_purposes, endpointNames(activity.purposes.map { it.endpointLabel })),
            style = small,
        )
    }
}

@Composable
private fun EndpointStandingActions(standing: StandingDiagnosis, status: MobileStandingStatus) {
    if ((status.activity?.captures ?: 0u.toUByte()) > 0u) {
        TextButton(onClick = standing::stopCaptures) { Text(stringResource(R.string.endpoint_stop_recordings)) }
    }
    TextButton(onClick = standing::withdraw) { Text(stringResource(R.string.endpoint_revoke)) }
}

@Composable
private fun EndpointTimedBar(access: EndpointAccess) {
    val disclosure by access.disclosure.collectAsState()
    val active = disclosure ?: return
    Surface(color = MaterialTheme.colorScheme.tertiaryContainer) {
        Row(
            Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 4.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Column(Modifier.weight(1f)) {
                Text(
                    stringResource(
                        R.string.endpoint_active, active.node, stringResource(active.domain.diagnosticLabel),
                        active.activity.remainingSecs.toString(), active.activity.captures.toString(),
                        active.activity.subscriptions.toString(),
                    ),
                    style = MaterialTheme.typography.bodySmall,
                )
                if (active.activity.purposes.isNotEmpty()) {
                    Text(
                        stringResource(
                            R.string.endpoint_purposes, endpointNames(active.activity.purposes.map { it.endpointLabel }),
                        ),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
            }
            Column(horizontalAlignment = Alignment.End) {
                if (active.activity.captures > 0u) {
                    TextButton(onClick = access::stopCaptures) { Text(stringResource(R.string.endpoint_stop_recordings)) }
                }
                TextButton(onClick = access::stopSharing) { Text(stringResource(R.string.endpoint_revoke)) }
            }
        }
    }
}

/** Null for anything but an open chat of the host on this phone. */
private suspend fun endpointExposure(
    device: HarwConnection, session: String, authorized: () -> Boolean,
): LocalSessionExposure? {
    val generation = device.state.value.generation ?: return null
    return try {
        val local = device.localAssistantSearchTarget(generation, authorized)?.access ?: return null
        withContext(Dispatchers.IO) {
            try {
                local.sessionExposure(session)
            } finally {
                local.close()
            }
        }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        null
    }
}

/** Lets the chat of the standing grant be read while this app is unlocked, in front and has the
 * chat open. Draws nothing. The app lock removes it, which hides the chat. */
@Composable
internal fun EndpointLocalSession(access: EndpointAccess, device: HarwConnection) {
    val view by access.standing.view.collectAsState()
    val state by device.state.collectAsState()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val phase by lifecycle.currentStateFlow.collectAsState()
    val session = view?.status?.grant?.session ?: return
    val open = phase == Lifecycle.State.RESUMED && state.local && state.online && session in state.windows
    LaunchedEffect(access, device, session, state.generation, open) {
        if (!open) return@LaunchedEffect
        val standing = access.standing
        fun resumed() = lifecycle.currentState == Lifecycle.State.RESUMED
        var attached: LocalSessionExposure? = null
        try {
            while (true) {
                val status = standing.view.value?.status
                // Again if the chat was not ready yet or Rust has lost it.
                val unread = status != null && status.phase == MobileStandingPhase.SHARING && !status.sessionReadable
                if (resumed() && (attached == null || unread)) {
                    val next = endpointExposure(device, session, ::resumed)
                    if (next != null && resumed()) {
                        standing.attachSession(next)
                        attached = next
                    }
                }
                delay(2_000L)
            }
        } finally {
            standing.hideSession()
        }
    }
}

/** [connection] is always the one to the server. [device] runs the chats of this phone. In the
 * [localView] a timed share needs one of them. */
@Composable
internal fun EndpointDialog(
    connection: HarwConnection, authorization: ApprovalAuthorization? = null,
    device: HarwConnection? = null, localView: Boolean = false,
    onOpenSession: ((String) -> Unit)? = null, onOpenWork: (() -> Unit)? = null, onClose: () -> Unit,
) {
    val state by connection.state.collectAsState()
    val source = state.endpointAnchor()
    val access = connection.endpointAccess
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var visit by remember(source) { mutableStateOf<MobileEndpointVisit?>(null) }
    var lookupStarted by remember(source) { mutableStateOf(0L) }
    var invitation by remember(source) { mutableStateOf<ULong?>(null) }
    var endpoints by remember(source) { mutableStateOf<List<MobileEndpoint>?>(null) }
    var truncated by remember(source) { mutableStateOf(false) }
    var selected by remember(source) { mutableStateOf<MobileEndpoint?>(null) }
    var comparing by remember(source) { mutableStateOf<EndpointComparePlan?>(null) }
    // Set while a comparison still has to end its recordings before the view goes.
    var leaving by remember(source) { mutableStateOf<(() -> Unit)?>(null) }
    var failed by remember(source) { mutableStateOf(false) }
    var held by remember(source) { mutableStateOf<MobileStandingShares?>(null) }
    var unconfirmed by remember(source) { mutableStateOf(false) }
    val active by access.disclosure.collectAsState()
    val standing by access.standing.view.collectAsState()
    val scope = rememberCoroutineScope()
    var working by remember(source) { mutableStateOf(false) }
    val confirming = remember { mutableStateOf<LocalUiaDevSession?>(null) }
    val context = LocalContext.current
    fun receive(uri: Uri?) {
        if (uri == null) {
            EndpointFiles.cancelled()
            return
        }
        val ticket = EndpointFiles.ticket?.takeIf { it.remaining() > 0L }
        if (ticket == null || uri.scheme != "content" ||
            !personalDocumentProviderAllowed(uri.authority, context.packageName)
        ) {
            EndpointFiles.cancelled()
            EndpointFiles.failed()
            return
        }
        EndpointFiles.write()
        // Undispatched, so that the end below also runs if the dialog closes at once.
        scope.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                val written = writeWorkReference(
                    ticket.file.text.encodeToByteArray(),
                    { EndpointFiles.ticket === ticket && ticket.remaining() > 0L },
                ) { context.contentResolver.openOutputStream(uri, "wt") }
                if (written) EndpointFiles.saved() else EndpointFiles.failed()
            } catch (cancelled: CancellationException) {
                // Possibly incomplete. The file stays for another try.
                EndpointFiles.failed()
                throw cancelled
            } catch (_: Exception) {
                EndpointFiles.failed()
            } finally {
                EndpointFiles.written()
            }
        }
    }
    val saver = rememberEndpointFileSaver(::receive)
    fun saveFile() {
        if (!EndpointFiles.choose()) return
        try {
            checkNotNull(saver).launch(EndpointFileName)
        } catch (_: Exception) {
            EndpointFiles.cancelled()
            EndpointFiles.failed()
        }
    }
    // After the registration above, which delivers a waiting answer at once.
    DisposableEffect(lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_RESUME) EndpointFiles.resumed()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            if (!EndpointFiles.choosing) EndpointFiles.clear()
        }
    }
    fun resumed() = lifecycle.currentState == Lifecycle.State.RESUMED
    fun current(open: MobileEndpointVisit) = resumed() && source != null && access.current(open, source)

    DisposableEffect(access, source, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_PAUSE -> {
                    access.suspendAll()
                    if (confirming.value?.retainOnlyLockedBiometricPrompt() == true || EndpointFiles.choosing) {
                        // Only the own system prompt of a confirmation or the system save dialog
                        // overlaps. The visit has ended all the same, but the chosen device or
                        // the reviewed file stays until the answer.
                        visit = null
                        endpoints = null
                        selected = null
                        comparing = null
                        leaving = null
                        invitation = null
                        held = null
                        failed = true
                    } else onClose()
                }
                Lifecycle.Event.ON_STOP -> if (!EndpointFiles.choosing) onClose()
                else -> Unit
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            visit?.let(access::closeViewer)
        }
    }
    suspend fun refresh(open: MobileEndpointVisit) {
        working = true
        failed = false
        try {
            lookupStarted = SystemClock.elapsedRealtime()
            val found = open.directory()
            if (current(open)) {
                endpoints = found.endpoints
                truncated = found.truncated
            }
            // After the directory, because a visit carries one request at a time.
            val shares = standingShares(open)
            if (current(open)) held = shares
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            endpoints = null
            failed = true
        } finally {
            working = false
        }
    }
    LaunchedEffect(access, source) {
        if (source != null && resumed()) {
            try {
                val opened = access.open(source)
                if (opened == null || !current(opened)) {
                    opened?.let(access::closeViewer)
                    failed = true
                } else {
                    visit = opened
                    refresh(opened)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                failed = true
            }
        }
    }
    LaunchedEffect(invitation) {
        val issued = invitation ?: return@LaunchedEffect
        delay(120_000L)
        if (invitation == issued) invitation = null
    }
    LaunchedEffect(access) { access.standing.refresh() }
    // A second tap closes without waiting for the end of the recordings.
    fun close() {
        if (comparing == null || leaving != null) onClose() else leaving = onClose
    }
    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
        onDismissRequest = ::close,
        title = { Text(stringResource(R.string.endpoint_title)) },
        text = {
            Column(
                Modifier.heightIn(max = 540.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                val open = visit
                val choice = selected
                val plan = comparing
                val rows = endpoints
                when {
                    source == null -> Text(stringResource(R.string.endpoint_offline))
                    failed -> Text(stringResource(R.string.endpoint_unavailable))
                    open == null || rows == null -> Text(stringResource(R.string.harw_diagnostics_refreshing))
                    choice != null -> key(choice) {
                        EndpointReader(
                            open, choice, state, access.captures, lookupStarted, { current(open) },
                            onFile = { reviewed ->
                                EndpointFiles.begin(reviewed)
                                saveFile()
                            },
                            connection = connection,
                            onOpenSession = onOpenSession?.let { openSession ->
                                { id: String ->
                                    onClose()
                                    openSession(id)
                                }
                            },
                            onOpenWork = onOpenWork?.let { openWork ->
                                {
                                    onClose()
                                    openWork()
                                }
                            },
                        ) {
                            selected = null
                            scope.launch { refresh(open) }
                        }
                    }
                    plan != null -> key(plan) {
                        EndpointComparison(open, plan, access.captures, lookupStarted, leaving, { current(open) }) {
                            leaving = {
                                comparing = null
                                leaving = null
                                scope.launch { refresh(open) }
                            }
                        }
                    }
                    else -> {
                        Text(stringResource(R.string.endpoint_summary))
                        if (rows.isEmpty()) Text(stringResource(R.string.endpoint_empty))
                        for (row in rows) {
                            TextButton(enabled = !working && row.readable, onClick = { if (row.readable) selected = row }) {
                                EndpointLabel(row)
                            }
                            if (!row.readable) {
                                Text(stringResource(R.string.endpoint_status_only), style = MaterialTheme.typography.bodySmall)
                            }
                        }
                        if (truncated) Text(stringResource(R.string.endpoint_truncated))
                        EndpointCompareOffer(rows, lookupStarted, !working) { next ->
                            if (current(open) && !working) comparing = next
                        }
                        TextButton(enabled = !working, onClick = { scope.launch { refresh(open) } }) {
                            Text(stringResource(R.string.harw_diagnostics_refresh))
                        }
                        val code = invitation
                        if (code != null) {
                            Text(stringResource(R.string.endpoint_invitation_code, code.toString()))
                        } else TextButton(enabled = !working, onClick = {
                            if (!current(open) || working) return@TextButton
                            working = true
                            scope.launch {
                                try {
                                    val issued = open.invite()
                                    if (current(open)) invitation = issued
                                } catch (cancelled: CancellationException) {
                                    throw cancelled
                                } catch (_: Exception) {
                                    failed = true
                                } finally {
                                    working = false
                                }
                            }
                        }) { Text(stringResource(R.string.endpoint_invitation_request)) }
                        held?.takeIf { it.shares.isNotEmpty() }?.let { shares ->
                            EndpointHeldShares(shares, unconfirmed, !working) { id ->
                                if (!current(open) || working) return@EndpointHeldShares
                                working = true
                                scope.launch {
                                    unconfirmed = withdrawStanding(open, id) == MobileStandingWithdrawal.UNCONFIRMED
                                    refresh(open)
                                }
                            }
                        }
                        if (active != null) {
                            EndpointTimedBar(access)
                        } else if (standing?.status?.grant == null) {
                            EndpointOffer(access, open, source, device, localView, !working, onClose)
                        }
                    }
                }
                if (choice == null && plan == null) {
                    EndpointStandingSection(
                        access.standing, connected = source != null, sharing = active != null, authorization, confirming,
                        device,
                    )
                }
            }
        },
        confirmButton = { TextButton(onClick = ::close) { Text(stringResource(R.string.harw_diagnostics_close)) } },
    )
    // Saving again needs no visit, because the source has already released this exact file.
    val reviewed = EndpointFiles.ticket
    val notice = EndpointFiles.notice
    if (!EndpointFiles.choosing && (reviewed != null || notice != null)) {
        EndpointFileReview(reviewed, notice, enabled = true, onSave = ::saveFile, onDiscard = {
            EndpointFiles.clear()
            if (visit == null) onClose()
        })
    }
}

/** Null hides the list, also for a server without standing grants. */
private suspend fun standingShares(visit: MobileEndpointVisit): MobileStandingShares? = try {
    visit.standingGrants()
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (_: Exception) {
    null
}

private suspend fun withdrawStanding(visit: MobileEndpointVisit, id: ULong): MobileStandingWithdrawal = try {
    visit.withdrawStanding(id)
} catch (cancelled: CancellationException) {
    throw cancelled
} catch (_: Exception) {
    MobileStandingWithdrawal.UNCONFIRMED
}

/** What other phones share permanently with this device. */
@Composable
private fun EndpointHeldShares(
    held: MobileStandingShares, unconfirmed: Boolean, enabled: Boolean, onEnd: (ULong) -> Unit,
) {
    val locale = LocalConfiguration.current.locales[0]
    Text(stringResource(R.string.endpoint_standing_held), style = MaterialTheme.typography.titleSmall)
    for (share in held.shares) {
        Text(stringResource(
            R.string.endpoint_standing_held_row, share.device, stringResource(share.domain.diagnosticLabel),
            endpointFactTime(share.sinceMs, locale, ZoneId.systemDefault()),
            stringResource(if (share.connected) R.string.endpoint_presence_reachable else R.string.endpoint_presence_offline),
        ))
        TextButton(enabled = enabled, onClick = { onEnd(share.id) }) {
            Text(stringResource(R.string.endpoint_standing_end))
        }
    }
    if (held.truncated) Text(stringResource(R.string.endpoint_truncated))
    if (unconfirmed) {
        Text(stringResource(R.string.endpoint_standing_unconfirmed), color = MaterialTheme.colorScheme.error)
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointStandingSection(
    standing: StandingDiagnosis, connected: Boolean, sharing: Boolean, authorization: ApprovalAuthorization?,
    confirming: MutableState<LocalUiaDevSession?>, device: HarwConnection?,
) {
    val view by standing.view.collectAsState()
    val status = view?.status ?: return
    Text(stringResource(R.string.endpoint_standing_title), style = MaterialTheme.typography.titleSmall)
    val grant = status.grant
    if (grant != null) {
        EndpointStandingFacts(status)
        EndpointStandingGrantDetail(grant, status.sessionReadable, device)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) { EndpointStandingActions(standing, status) }
        Text(stringResource(R.string.endpoint_standing_single))
    } else {
        EndpointStandingFacts(status)
        status.ended?.let { Text(stringResource(it.endpointLabel, status.endedDevice.orEmpty())) }
        Text(stringResource(R.string.endpoint_standing_hint))
        when {
            sharing -> Text(stringResource(R.string.endpoint_standing_single))
            connected -> EndpointStandingOffer(standing, authorization, confirming, device)
        }
    }
    EndpointAccessList(standing)
}

@Composable
private fun EndpointStandingGrantDetail(grant: MobileStandingGrant, readable: Boolean, device: HarwConnection?) {
    Text(stringResource(R.string.endpoint_standing_bound, grant.node, grant.keyFingerprint))
    Text(stringResource(R.string.endpoint_rights, endpointNames(listOfNotNull(
        R.string.endpoint_right_read,
        R.string.endpoint_right_subscribe.takeIf { grant.allowSubscribe },
        R.string.endpoint_right_capture.takeIf { grant.allowCapture },
    ))))
    grant.session?.let { session ->
        Text(stringResource(R.string.endpoint_session_shared, endpointChatName(device, session)))
        Text(stringResource(if (readable) R.string.endpoint_session_readable else R.string.endpoint_session_paused))
    }
}

/** The title is shown on this phone only. Another device never receives it. */
@Composable
private fun endpointChatName(device: HarwConnection?, session: String): String {
    if (device == null) return session
    val state by device.state.collectAsState()
    val chat = state.sessions.takeIf { state.local }.orEmpty().firstOrNull { it.sessionId == session }
    return if (chat == null) session else endpointChatTitle(chat)
}

@Composable
private fun endpointChatTitle(chat: MobileSession): String =
    chat.title?.takeIf(String::isNotBlank) ?: stringResource(R.string.uia_monitor_untitled)

/** One open chat of this phone at most, and none unless the person chooses it. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointSessionChoice(
    device: HarwConnection?, chosen: String?, enabled: Boolean, onChoose: (String?) -> Unit,
) {
    if (device == null) return
    val state by device.state.collectAsState()
    val chats = state.sessions.takeIf { state.local && state.online }.orEmpty().filter { it.sessionId in state.windows }
    Text(stringResource(R.string.endpoint_session_title), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.endpoint_session_hint))
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        FilterChip(
            selected = chosen == null, enabled = enabled, onClick = { onChoose(null) },
            label = { Text(stringResource(R.string.endpoint_session_none)) },
        )
        for (chat in chats) key(chat.sessionId) {
            FilterChip(
                selected = chosen == chat.sessionId, enabled = enabled, onClick = { onChoose(chat.sessionId) },
                label = { Text(endpointChatTitle(chat)) },
            )
        }
    }
    if (chats.isEmpty()) Text(stringResource(R.string.endpoint_session_empty))
}

/** Only devices from the server's list of own devices can be chosen. Every confirmation asks
 * for the app PIN or, without one, for the device lock. Without both nothing is granted.
 * The dialog holds [confirming], because it must outlast the biometric prompt of that session. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointStandingOffer(
    standing: StandingDiagnosis, authorization: ApprovalAuthorization?, confirming: MutableState<LocalUiaDevSession?>,
    device: HarwConnection?,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var found by remember { mutableStateOf<MobileStandingViewers?>(null) }
    var chosen by remember { mutableStateOf<MobileEndpointReview?>(null) }
    var domain by remember { mutableStateOf(Domain.STREAM) }
    var subscribe by remember { mutableStateOf(true) }
    var trace by remember { mutableStateOf(false) }
    var chat by remember { mutableStateOf<String?>(null) }
    // Made before the confirmation, so that exactly the reviewed chat is granted.
    var exposure by remember { mutableStateOf<LocalSessionExposure?>(null) }
    var working by remember { mutableStateOf(false) }
    var failure by remember { mutableStateOf<String?>(null) }
    var auth by confirming
    val title = stringResource(R.string.endpoint_standing_auth)
    val lockRequired = stringResource(R.string.endpoint_standing_lock)
    val unsupported = stringResource(R.string.endpoint_standing_unsupported)
    val unavailable = stringResource(R.string.endpoint_unavailable)
    val exact = chosen
    val category = stringResource(domain.diagnosticLabel)
    val activity = context.findVaultActivity()

    fun grant(reviewer: MobileEndpointReview) {
        standing.grant(
            reviewer.reviewId, domain, allowCapture = trace, allowSubscribe = subscribe, exposure = exposure,
        ) { granted ->
            working = false
            exposure = null
            chat = null
            // A device can be confirmed once. Trying again needs a fresh list.
            found = null
            chosen = null
            failure = unavailable.takeUnless { granted }
        }
    }

    fun confirm(reviewer: MobileEndpointReview) {
        val profile = readAppPinProfile(context)
        if (profile != null) {
            val app = context.applicationContext as? HarwApplication
            val opened = if (app == null || activity == null) null
            else LocalUiaVaultReset.open(app, profile, VaultAccess.AppStart)
            if (opened == null) failure = lockRequired
            else {
                working = true
                auth = opened
            }
        } else if (authorization == null || authorization.busy) {
            failure = lockRequired
        } else {
            working = true
            authorization.confirm(
                "${reviewer.device} · $category", title, onAbandoned = { working = false },
            ) { error ->
                if (error == null) grant(reviewer)
                else {
                    working = false
                    failure = error
                }
            }
        }
    }

    if (exact == null) {
        TextButton(enabled = !working, onClick = {
            working = true
            failure = null
            scope.launch {
                try {
                    found = standing.viewers()
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: MobileException.Denied) {
                    failure = unsupported
                } catch (_: Exception) {
                    failure = unavailable
                } finally {
                    working = false
                }
            }
        }) { Text(stringResource(R.string.endpoint_standing_choose)) }
        found?.let { list ->
            if (list.viewers.isEmpty()) Text(stringResource(R.string.endpoint_standing_no_device))
            for (viewer in list.viewers) {
                TextButton(enabled = !working, onClick = { chosen = viewer }) {
                    Text("${viewer.device}\n${viewer.node}")
                }
            }
            if (list.truncated) Text(stringResource(R.string.endpoint_truncated))
        }
    } else {
        Text(stringResource(
            R.string.endpoint_identity, exact.device, exact.node,
            exact.membershipRevision.toString(), exact.keyFingerprint, exact.tenant,
        ))
        Text(stringResource(R.string.endpoint_standing_consent))
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for (choice in Domain.entries) {
                FilterChip(
                    selected = domain == choice, enabled = !working, onClick = { domain = choice },
                    label = { Text(stringResource(choice.diagnosticLabel)) },
                )
            }
        }
        if (domain == Domain.UI) Text(stringResource(R.string.harw_diagnostics_ui_consent))
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = subscribe, enabled = !working, onCheckedChange = { subscribe = it })
            Text(stringResource(R.string.endpoint_subscribe_consent))
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = trace, enabled = !working, onCheckedChange = { trace = it })
            Text(stringResource(R.string.endpoint_capture_consent))
        }
        EndpointSessionChoice(device, chat, !working) { chat = it }
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            TextButton(enabled = !working, onClick = {
                failure = null
                val session = chat
                if (session == null || device == null) {
                    exposure = null
                    confirm(exact)
                } else {
                    working = true
                    scope.launch {
                        try {
                            exposure = endpointExposure(device, session) { true }
                        } finally {
                            working = false
                        }
                        if (exposure == null) failure = unavailable else confirm(exact)
                    }
                }
            }) { Text(stringResource(R.string.endpoint_standing_confirm)) }
            TextButton(enabled = !working, onClick = {
                chosen = null
                chat = null
            }) {
                Text(stringResource(R.string.endpoint_devices))
            }
        }
    }
    failure?.let { Text(it, color = MaterialTheme.colorScheme.error) }
    val session = auth
    if (session != null && exact != null && activity != null) {
        fun cancel() {
            auth = null
            working = false
        }
        DisposableEffect(session) {
            onDispose {
                session.close()
                if (auth === session) auth = null
            }
        }
        Dialog(
            onDismissRequest = ::cancel,
            properties = DialogProperties(usePlatformDefaultWidth = false, securePolicy = SecureFlagPolicy.SecureOn),
        ) {
            Surface(Modifier.fillMaxSize()) {
                VaultAuthenticationScreen(session, activity, title, ::cancel) {
                    if (auth === session) {
                        auth = null
                        if (readAppPinProfile(context) == session.profile) grant(exact)
                        else {
                            working = false
                            failure = lockRequired
                        }
                    }
                }
            }
        }
    }
}

/** Who read what, over a standing or a timed share. The newest access comes first. */
@Composable
internal fun EndpointAccessList(standing: StandingDiagnosis) {
    val view by standing.view.collectAsState()
    LaunchedEffect(standing) { standing.refresh() }
    val accesses = view?.accesses ?: return
    Text(stringResource(R.string.endpoint_access_title), style = MaterialTheme.typography.titleSmall)
    if (accesses.rows.isEmpty()) Text(stringResource(R.string.endpoint_access_empty))
    for (row in accesses.rows.asReversed()) {
        Text(
            stringResource(
                R.string.endpoint_access_row, endpointAccessTime(row), row.viewer,
                stringResource(row.kind.endpointLabel), row.count.toString(),
            ),
            style = MaterialTheme.typography.bodySmall,
        )
    }
    if (accesses.dropped > 0uL) {
        Text(
            stringResource(R.string.endpoint_access_dropped, accesses.dropped.toString()),
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun endpointAccessTime(row: MobileEndpointAccess): String {
    val locale = LocalConfiguration.current.locales[0]
    fun shown(ms: ULong) = endpointFactTime(ms, locale, ZoneId.systemDefault())
    val first = row.firstMs
    val last = row.lastMs ?: return stringResource(R.string.endpoint_access_time_unknown)
    return if (first == null || first == last) shown(last) else "${shown(first)} – ${shown(last)}"
}

@Composable
private fun EndpointLabel(endpoint: MobileEndpoint) {
    val presence = endpoint.presence
    val observed = endpoint.observedAtMs
    Column {
        Text(stringResource(
            R.string.endpoint_label, endpoint.node,
            stringResource(if (endpoint.android) R.string.endpoint_phone else R.string.endpoint_server),
            stringResource(endpoint.domain.diagnosticLabel), endpoint.runtimeEpoch.toString(),
            endpoint.grantRevision.toString(), endpoint.remainingSecs.toString(),
            endpoint.tenant, endpoint.routeEpoch.toString(),
        ))
        // Both come together from a v2 server. A v1 row shows nothing extra.
        if (presence != null && observed != null) {
            val locale = LocalConfiguration.current.locales[0]
            Text(stringResource(
                R.string.endpoint_detail,
                endpoint.device ?: stringResource(R.string.endpoint_device_server),
                endpoint.owner.orEmpty(), endpoint.issuer.orEmpty(), endpoint.protocol?.toString().orEmpty(),
                endpointNames(endpoint.features.map { it.endpointLabel }),
            ))
            Text(stringResource(
                R.string.endpoint_presence, stringResource(presence.endpointLabel),
                endpointObservedTime(observed, locale, ZoneId.systemDefault()),
            ))
        }
    }
}

@Composable
private fun endpointNames(labels: List<Int>): String =
    if (labels.isEmpty()) stringResource(R.string.endpoint_none)
    else labels.map { stringResource(it) }.joinToString(", ")

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointOffer(
    access: EndpointAccess, visit: MobileEndpointVisit, anchor: PinnedOnionAnchor,
    device: HarwConnection?, localView: Boolean, enabled: Boolean, onShared: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var code by remember { mutableStateOf("") }
    var review by remember { mutableStateOf<MobileEndpointReview?>(null) }
    var domain by remember { mutableStateOf(Domain.STREAM) }
    var subscribe by remember { mutableStateOf(true) }
    var trace by remember { mutableStateOf(false) }
    var export by remember { mutableStateOf(false) }
    var chat by remember { mutableStateOf<String?>(null) }
    var minutes by remember { mutableStateOf(DefaultEndpointShareMinutes) }
    var working by remember { mutableStateOf(false) }
    var failed by remember { mutableStateOf(false) }
    val exact = review
    val ready = !working && enabled
    Text(stringResource(R.string.endpoint_offer), style = MaterialTheme.typography.titleSmall)
    if (exact == null) {
        Text(stringResource(R.string.endpoint_invitation_hint))
        OutlinedTextField(
            value = code, onValueChange = { next ->
                if (next.length <= 16 && next.all { it in '0'..'9' }) code = next
            },
            enabled = ready, singleLine = true,
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.NumberPassword),
            visualTransformation = PasswordVisualTransformation(),
            label = { Text(stringResource(R.string.endpoint_code)) },
        )
        TextButton(enabled = ready && endpointInvitation(code) != null, onClick = {
            val invitation = endpointInvitation(code) ?: return@TextButton
            code = ""
            working = true
            failed = false
            scope.launch {
                try {
                    val candidate = visit.review(invitation)
                    if (access.current(visit, anchor)) review = candidate
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    failed = true
                } finally {
                    working = false
                }
            }
        }) { Text(stringResource(R.string.endpoint_review)) }
    } else {
        Text(stringResource(
            R.string.endpoint_identity, exact.device, exact.node,
            exact.membershipRevision.toString(), exact.keyFingerprint, exact.tenant,
        ))
        Text(stringResource(R.string.endpoint_consent))
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for (choice in Domain.entries) {
                FilterChip(
                    selected = domain == choice, enabled = ready, onClick = { domain = choice },
                    label = { Text(stringResource(choice.diagnosticLabel)) },
                )
            }
        }
        if (domain == Domain.UI) Text(stringResource(R.string.harw_diagnostics_ui_consent))
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = subscribe, enabled = ready, onCheckedChange = { subscribe = it })
            Text(stringResource(R.string.endpoint_subscribe_consent))
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = trace, enabled = ready, onCheckedChange = { trace = it })
            Text(stringResource(R.string.endpoint_capture_consent))
        }
        Row(verticalAlignment = Alignment.CenterVertically) {
            Checkbox(checked = export, enabled = ready, onCheckedChange = { export = it })
            Text(stringResource(R.string.endpoint_file_consent))
        }
        EndpointSessionChoice(device, chat, ready) { chat = it }
        val missing = localView && (chat == null || device == null)
        if (missing) Text(stringResource(R.string.endpoint_session_required))
        Text(stringResource(R.string.endpoint_deadline), style = MaterialTheme.typography.titleSmall)
        FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
            for (choice in EndpointShareMinutes) {
                FilterChip(
                    selected = minutes == choice, enabled = ready, onClick = { minutes = choice },
                    label = { Text(stringResource(R.string.endpoint_deadline_minutes, choice.toString())) },
                )
            }
        }
        EndpointShareEnd(minutes)
        TextButton(enabled = ready && !missing, onClick = {
            if (!access.current(visit, anchor)) return@TextButton
            val session = chat
            working = true
            scope.launch {
                try {
                    val exposure = if (session == null || device == null) null
                    else endpointExposure(device, session) { access.current(visit, anchor) }
                    // The chosen chat is gone. Nothing is shared without it.
                    val shared = if (session != null && exposure == null) false else access.share(
                        visit = visit, anchor = anchor, reviewer = exact, domain = domain,
                        allowSubscribe = subscribe, allowCapture = trace, minutes = minutes,
                        allowExport = export, exposure = exposure,
                    )
                    if (shared) onShared() else failed = true
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (_: Exception) {
                    failed = true
                } finally {
                    working = false
                    review = null
                    subscribe = true
                    trace = false
                    export = false
                    chat = null
                    minutes = DefaultEndpointShareMinutes
                }
            }
        }) { Text(stringResource(R.string.endpoint_confirm, minutes.toString())) }
    }
    if (failed) Text(stringResource(R.string.endpoint_unavailable), color = MaterialTheme.colorScheme.error)
}

/** The lease starts on confirmation, so the shown end moves with the clock. */
@Composable
private fun EndpointShareEnd(minutes: Int) {
    var now by remember { mutableStateOf(System.currentTimeMillis()) }
    LaunchedEffect(Unit) {
        while (true) {
            delay(1_000L)
            now = System.currentTimeMillis()
        }
    }
    val locale = LocalConfiguration.current.locales[0]
    Text(stringResource(
        R.string.endpoint_deadline_end, endpointShareEnd(minutes, now, locale, ZoneId.systemDefault()),
    ))
}

private val EndpointPurposes = listOf(
    MobileEndpointPurpose.STALLED, MobileEndpointPurpose.SLOW,
    MobileEndpointPurpose.CONNECTION, MobileEndpointPurpose.OTHER,
)

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointPurposeChoice(purpose: MobileEndpointPurpose, onChoose: (MobileEndpointPurpose) -> Unit) {
    Text(stringResource(R.string.endpoint_purpose_choice), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in EndpointPurposes) {
            FilterChip(
                selected = purpose == choice, onClick = { onChoose(choice) },
                label = { Text(stringResource(choice.endpointLabel)) },
            )
        }
    }
}

private fun diagnosticId(): ULong = SecureRandom().nextLong().toULong().coerceAtLeast(1uL)

internal fun endpointPage(
    previous: List<MobileEndpointEvent>, page: MobileEndpointReply,
): List<MobileEndpointEvent> {
    val retained = if (page.gap) emptyList() else previous
    return (retained + page.events).takeLast(48)
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointReader(
    visit: MobileEndpointVisit, endpoint: MobileEndpoint, state: WorkspaceState,
    receipts: EndpointCaptureReceipts, lookupStarted: Long,
    current: () -> Boolean, onFile: (EndpointFileTicket) -> Unit, connection: HarwConnection,
    onOpenSession: ((String) -> Unit)?, onOpenWork: (() -> Unit)?, onBack: () -> Unit,
) {
    val scope = rememberCoroutineScope()
    var working by remember { mutableStateOf(false) }
    var cursor by remember { mutableStateOf(0uL) }
    var events by remember { mutableStateOf(emptyList<MobileEndpointEvent>()) }
    var capture by remember { mutableStateOf(receipts.id(endpoint, SystemClock.elapsedRealtime())) }
    var subscription by remember { mutableStateOf<ULong?>(null) }
    var following by remember { mutableStateOf(false) }
    var last by remember { mutableStateOf<MobileEndpointReply?>(null) }
    // Kept apart, because every page of the live view replaces the last reply.
    var inspection by remember { mutableStateOf<MobileEndpointInspection?>(null) }
    var status by remember { mutableStateOf<Status?>(null) }
    var capabilities by remember { mutableStateOf<MobileEndpointCapabilities?>(null) }
    // A recording states its purpose and limits only from protocol 2 on.
    val limited = (endpoint.protocol ?: 1u.toUShort()) >= 2u.toUShort()
    var purpose by remember { mutableStateOf(MobileEndpointPurpose.OTHER) }
    var confirm by remember { mutableStateOf(false) }
    var inspect by remember { mutableStateOf<String?>(null) }
    var coverageGap by remember { mutableStateOf(false) }
    var captureSeconds by remember { mutableStateOf<UShort?>(null) }
    // The file under review. Nothing is saved before the person confirms it.
    var draft by remember { mutableStateOf<EndpointFileTicket?>(null) }
    val sessions = state.sessions.takeIf {
        !endpoint.android && state.profile?.serverNodeId == endpoint.node &&
            state.sessionsLoaded && state.sessionSummariesGeneration == state.generation
    }.orEmpty()
    var duration by remember { mutableStateOf(endpointDuration(endpoint.remainingSecs, lookupStarted, SystemClock.elapsedRealtime())) }
    var approvedDuration by remember { mutableStateOf(0u.toUShort()) }
    LaunchedEffect(endpoint, lookupStarted) {
        while (duration > 0u.toUShort() && current()) {
            delay(1_000L)
            duration = endpointDuration(endpoint.remainingSecs, lookupStarted, SystemClock.elapsedRealtime())
        }
    }
    suspend fun perform(action: Action) {
        if (working || !current()) return
        val fresh = endpointDuration(endpoint.remainingSecs, lookupStarted, SystemClock.elapsedRealtime())
        if ((action == Action.START_CAPTURE || action == Action.SUBSCRIBE) && fresh == 0u.toUShort()) {
            status = Status.UNAVAILABLE
            return
        }
        val limits = capabilities.takeIf { limited && action == Action.START_CAPTURE }
        if (limited && action == Action.START_CAPTURE && limits == null) return
        val id = when (action) {
            Action.SUBSCRIBE -> diagnosticId().also { subscription = it }
            Action.NEXT, Action.UNSUBSCRIBE -> subscription ?: return
            Action.START_CAPTURE -> {
                val key = diagnosticId()
                if (capture != null || !receipts.reserve(endpoint, key, SystemClock.elapsedRealtime())) return
                capture = key
                key
            }
            Action.STOP_CAPTURE, Action.CAPTURE_STATUS -> capture ?: return
            else -> 0uL
        }
        working = true
        try {
            val session = inspect?.takeIf { id -> sessions.any { it.sessionId == id } }
            val seconds = if (action == Action.START_CAPTURE) minOf(fresh, approvedDuration) else fresh
            val answer = if (limits != null) {
                visit.capture(endpoint, id, seconds, purpose, limits.maxEvents, limits.maxBytes)
            } else {
                visit.query(endpoint, action, id, cursor, seconds, session)
            }
            if (!current()) return
            status = answer.status
            answer.capabilities?.let { capabilities = it }
            if (action == Action.INSPECT) inspection = answer.inspection
            if (answer.status == Status.UNAVAILABLE || answer.status == Status.UNCONFIRMED) {
                inspection = null
                events = emptyList()
                following = false
            }
            last = answer
            when (action) {
                Action.SNAPSHOT, Action.SUBSCRIBE, Action.NEXT -> {
                    answer.cursor?.let {
                        coverageGap = coverageGap || answer.gap
                        events = endpointPage(events, answer)
                        cursor = it
                    }
                    if (action != Action.SNAPSHOT) {
                        following = answer.status == Status.READY || (action == Action.NEXT && answer.status == Status.BUSY)
                        if (!following && answer.status != Status.UNCONFIRMED) subscription = null
                    }
                }
                Action.UNSUBSCRIBE -> {
                    following = false
                    if (answer.status == Status.UNSUBSCRIBED || answer.status == Status.UNAVAILABLE) subscription = null
                }
                Action.START_CAPTURE, Action.CAPTURE_STATUS, Action.STOP_CAPTURE -> {
                    if (answer.status == Status.CAPTURING) captureSeconds = answer.remainingSecs
                    if (answer.status in setOf(Status.STOPPED, Status.EXPIRED, Status.EXHAUSTED) ||
                        action == Action.START_CAPTURE && answer.status in setOf(Status.BUSY, Status.CONFLICT, Status.UNAVAILABLE)
                    ) {
                        receipts.resolved(endpoint, id)
                        capture = null
                        captureSeconds = null
                    }
                }
                else -> Unit
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            last = null
            inspection = null
            events = emptyList()
            status = Status.UNCONFIRMED
            following = false
        } finally {
            working = false
        }
    }
    fun run(action: Action) {
        if (!working) scope.launch { perform(action) }
    }
    suspend fun prepareFile() {
        if (working || !current()) return
        val started = SystemClock.elapsedRealtime()
        val seconds = endpointDuration(endpoint.remainingSecs, lookupStarted, started)
        if (seconds == 0u.toUShort()) {
            status = Status.UNAVAILABLE
            return
        }
        working = true
        try {
            val answer = visit.previewFile(endpoint, seconds)
            if (!current()) return
            status = answer.status
            draft = answer.file?.let { EndpointFileTicket(it, started + seconds.toLong() * 1_000L) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            status = Status.UNAVAILABLE
        } finally {
            working = false
        }
    }
    // The source releases exactly the reviewed file before the system asks for a place,
    // because that dialog ends the visit.
    suspend fun releaseFile(reviewed: EndpointFileTicket) {
        if (working || !current()) return
        working = true
        try {
            val answer = visit.exportFile(endpoint, reviewed.file.digest)
            // Discarded, expired or left meanwhile.
            if (!current() || draft !== reviewed) return
            if (answer.file == reviewed.file) onFile(reviewed)
            else status = answer.status.takeUnless { it == Status.READY } ?: Status.UNAVAILABLE
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            status = Status.UNAVAILABLE
        } finally {
            draft = null
            working = false
        }
    }
    LaunchedEffect(draft) {
        val reviewed = draft ?: return@LaunchedEffect
        delay(reviewed.remaining())
        if (draft === reviewed) {
            draft = null
            status = Status.UNAVAILABLE
        }
    }
    LaunchedEffect(endpoint) {
        // Only a v2 server knows this read. The status below stays visible.
        if (endpoint.presence != null) perform(Action.CAPABILITIES)
        perform(if (capture == null) Action.STATUS else Action.CAPTURE_STATUS)
    }
    LaunchedEffect(subscription, following) {
        while (subscription != null && following && current()) {
            delay(1_500)
            if (following && !working && draft == null) perform(Action.NEXT)
        }
    }
    EndpointLabel(endpoint)
    capabilities?.let { granted ->
        val rights = granted.rights
        Text(stringResource(R.string.endpoint_rights, endpointNames(listOfNotNull(
            R.string.endpoint_right_read.takeIf { rights.read },
            R.string.endpoint_right_subscribe.takeIf { rights.subscribe },
            R.string.endpoint_right_capture.takeIf { rights.capture },
            R.string.endpoint_right_export.takeIf { rights.export },
            R.string.endpoint_right_action.takeIf { rights.action },
        ))))
        granted.sensitivity?.let {
            Text(stringResource(R.string.endpoint_data, stringResource(it.endpointLabel)))
        }
        if (granted.destinations.isNotEmpty()) {
            Text(stringResource(
                R.string.endpoint_destinations, endpointNames(granted.destinations.map { it.endpointLabel }),
            ))
        }
        EndpointBudget(granted)
    }
    Text(stringResource(R.string.endpoint_limits))
    status?.let { Text(stringResource(it.endpointLabel)) }
    last?.let { reply ->
        reply.captures?.let {
            Text(stringResource(R.string.endpoint_counts, it.toString(), reply.subscriptions.toString()))
        }
        if (reply.captures != null || reply.session != null || reply.inspection != null) {
            Text(reply.lastEventAgeMs?.let { stringResource(R.string.endpoint_age, it.toString()) }
                ?: stringResource(R.string.endpoint_unknown_age))
        }
        reply.session?.let { Text(stringResource(homeStateLabel(it))) }
        reply.dropped?.let { Text(stringResource(R.string.endpoint_cursor, cursor.toString(), it.toString())) }
    }
    inspection?.let {
        EndpointInspection(it)
        // Only a session of this server can be opened from here.
        val own = sessions.any { session -> session.sessionId == it.session }
        EndpointRecovery(
            it, own, state, connection, working,
            onOpenSession.takeIf { own }, onOpenWork.takeIf { own },
        ) { run(Action.INSPECT) }
    }
    if (coverageGap) Text(stringResource(R.string.endpoint_gap), color = MaterialTheme.colorScheme.error)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        TextButton(enabled = !working, onClick = {
            if (!working) scope.launch {
                if (limited && capabilities == null) perform(Action.CAPABILITIES)
                perform(Action.STATUS)
            }
        }) {
            Text(stringResource(R.string.endpoint_status))
        }
        TextButton(enabled = !working && !following, onClick = { run(Action.SNAPSHOT) }) {
            Text(stringResource(R.string.endpoint_snapshot))
        }
        if (subscription == null) {
            if (endpoint.rights?.subscribe != false) {
                TextButton(enabled = !working && duration > 0u.toUShort(), onClick = { run(Action.SUBSCRIBE) }) {
                    Text(stringResource(R.string.endpoint_follow))
                }
            }
        } else {
            TextButton(enabled = !working, onClick = { run(Action.UNSUBSCRIBE) }) {
                Text(stringResource(R.string.endpoint_unfollow))
            }
        }
    }
    if (endpoint.allowCapture) {
        if (capture == null) {
            TextButton(
                enabled = !working && duration > 0u.toUShort() && (!limited || capabilities != null),
                onClick = { approvedDuration = duration; confirm = true },
            ) {
                Text(stringResource(R.string.endpoint_start_capture))
            }
        } else {
            captureSeconds?.let { Text(stringResource(R.string.endpoint_capture_time, it.toString())) }
            FlowRow {
                TextButton(enabled = !working, onClick = { run(Action.CAPTURE_STATUS) }) {
                    Text(stringResource(R.string.endpoint_capture_status))
                }
                TextButton(enabled = !working, onClick = { run(Action.STOP_CAPTURE) }) {
                    Text(stringResource(R.string.endpoint_stop_capture))
                }
            }
        }
    }
    if (limited && endpoint.rights?.export == true) {
        TextButton(enabled = !working && duration > 0u.toUShort(), onClick = {
            if (!working) scope.launch { prepareFile() }
        }) { Text(stringResource(R.string.endpoint_file_prepare)) }
    }
    // Without a name, because only the phone chooses the chat.
    if (endpoint.android && MobileEndpointFeature.INSPECT in endpoint.features) {
        TextButton(enabled = !working, onClick = { run(Action.INSPECT) }) {
            Text(stringResource(R.string.endpoint_session_inspect))
        }
    }
    if (sessions.isNotEmpty()) {
        Text(stringResource(R.string.endpoint_inspect))
        Column(Modifier.heightIn(max = 124.dp).verticalScroll(rememberScrollState())) {
            for (session in sessions) {
                TextButton(enabled = !working, onClick = {
                    inspect = session.sessionId
                    run(Action.INSPECT)
                }) { Text(session.sessionId) }
            }
        }
    }
    TextButton(enabled = !working && subscription == null && capture == null, onClick = onBack) {
        Text(stringResource(R.string.endpoint_devices))
    }
    for (event in events.asReversed()) {
        Text(stringResource(
            R.string.endpoint_event, event.sequence.toString(), event.elapsedMs.toString(),
            stringResource(event.stage.endpointLabel),
        ), style = MaterialTheme.typography.bodySmall)
    }
    if (confirm) AlertDialog(
        onDismissRequest = { confirm = false },
        title = { Text(stringResource(R.string.endpoint_start_capture)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(
                    R.string.endpoint_trace_review, endpoint.node, stringResource(endpoint.domain.diagnosticLabel),
                    approvedDuration.toString(),
                ))
                if (limited) {
                    EndpointPurposeChoice(purpose) { purpose = it }
                    capabilities?.let { EndpointBudget(it) }
                }
            }
        },
        confirmButton = {
            TextButton(enabled = !working, onClick = {
                confirm = false
                run(Action.START_CAPTURE)
            }) { Text(stringResource(R.string.endpoint_start_capture)) }
        },
        dismissButton = {
            TextButton(onClick = { confirm = false }) { Text(stringResource(R.string.harw_diagnostics_close)) }
        },
    )
    draft?.let { reviewed ->
        EndpointFileReview(reviewed, notice = null, enabled = !working, onSave = {
            if (!working) scope.launch { releaseFile(reviewed) }
        }, onDiscard = { draft = null })
    }
}

/** A reviewed comparison. Both devices record under one number for at most [seconds]. */
private class EndpointComparePlan(
    val phone: MobileEndpoint, val server: MobileEndpoint, val purpose: MobileEndpointPurpose, val seconds: UShort,
)

private val MobileEndpoint.comparable: Boolean
    get() = readable && rights?.capture == true && (protocol ?: 1u.toUShort()) >= 2u.toUShort() &&
        (!android || domain == Domain.UI)

private fun endpointCompareDuration(
    phone: MobileEndpoint, server: MobileEndpoint, lookupStarted: Long,
): UShort {
    val now = SystemClock.elapsedRealtime()
    return minOf(
        endpointDuration(phone.remainingSecs, lookupStarted, now),
        endpointDuration(server.remainingSecs, lookupStarted, now),
    )
}

/** Shows nothing unless a phone shares its display and a server its steps, both with recording. */
@Composable
private fun EndpointCompareOffer(
    rows: List<MobileEndpoint>, lookupStarted: Long, enabled: Boolean, onStart: (EndpointComparePlan) -> Unit,
) {
    val phones = rows.filter { it.comparable && it.android }
    val servers = rows.filter { it.comparable && !it.android }
    if (phones.isEmpty() || servers.isEmpty()) return
    var phone by remember(rows) { mutableStateOf(phones.first()) }
    var server by remember(rows) { mutableStateOf(servers.firstOrNull { it.domain == Domain.STREAM } ?: servers.first()) }
    var purpose by remember(rows) { mutableStateOf(MobileEndpointPurpose.STALLED) }
    // Null while no confirmation is open.
    var seconds by remember(rows) { mutableStateOf<UShort?>(null) }
    TextButton(enabled = enabled, onClick = { seconds = endpointCompareDuration(phone, server, lookupStarted) }) {
        Text(stringResource(R.string.harw_diagnostics_compare_open))
    }
    val shown = seconds ?: return
    AlertDialog(
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
        onDismissRequest = { seconds = null },
        title = { Text(stringResource(R.string.harw_diagnostics_compare_open)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                EndpointCompareChoice(R.string.endpoint_phone, phones, phone) {
                    phone = it
                    seconds = endpointCompareDuration(phone, server, lookupStarted)
                }
                EndpointCompareChoice(R.string.endpoint_server, servers, server) {
                    server = it
                    seconds = endpointCompareDuration(phone, server, lookupStarted)
                }
                Text(stringResource(
                    R.string.harw_diagnostics_compare_review,
                    phone.device ?: phone.node, server.device ?: server.node, shown.toString(),
                ))
                EndpointPurposeChoice(purpose) { purpose = it }
            }
        },
        confirmButton = {
            TextButton(enabled = enabled && shown > 0u.toUShort(), onClick = {
                seconds = null
                onStart(EndpointComparePlan(phone, server, purpose, shown))
            }) { Text(stringResource(R.string.endpoint_start_capture)) }
        },
        dismissButton = {
            TextButton(onClick = { seconds = null }) { Text(stringResource(R.string.harw_diagnostics_close)) }
        },
    )
}

/** A single candidate needs no choice. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointCompareChoice(
    @StringRes title: Int, candidates: List<MobileEndpoint>, chosen: MobileEndpoint,
    onChoose: (MobileEndpoint) -> Unit,
) {
    if (candidates.size < 2) return
    Text(stringResource(title), style = MaterialTheme.typography.titleSmall)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in candidates) {
            FilterChip(
                selected = chosen == choice, onClick = { onChoose(choice) },
                label = { Text("${choice.device ?: choice.node} · ${stringResource(choice.domain.diagnosticLabel)}") },
            )
        }
    }
}

/** Owns the visit while it is shown, because a visit carries one request at a time. A recording
 * whose end is not confirmed keeps its receipt, so the device view can still stop it.
 * [leaving] runs once the recordings were asked to stop, whether that is confirmed or not. */
@Composable
private fun EndpointComparison(
    visit: MobileEndpointVisit, plan: EndpointComparePlan, receipts: EndpointCaptureReceipts, lookupStarted: Long,
    leaving: (() -> Unit)?, current: () -> Boolean, onBack: () -> Unit,
) {
    val going by rememberUpdatedState(leaving)
    var shown by remember { mutableStateOf<MobileEndpointCompared?>(null) }
    var refused by remember { mutableStateOf(false) }
    // Requests a stop until one was sent.
    var stopping by remember { mutableStateOf(false) }
    var unconfirmed by remember { mutableStateOf(false) }
    var finished by remember { mutableStateOf(false) }

    suspend fun run() {
        val id = diagnosticId()
        val now = SystemClock.elapsedRealtime()
        val seconds = minOf(plan.seconds, endpointCompareDuration(plan.phone, plan.server, lookupStarted))
        if (seconds == 0u.toUShort() || !current() || !receipts.reserve(plan.phone, id, now)) {
            refused = true
            return
        }
        if (!receipts.reserve(plan.server, id, now)) {
            receipts.resolved(plan.phone, id)
            refused = true
            return
        }
        val comparison = try {
            visit.compare(plan.phone, plan.server, id, plan.purpose, seconds)
        } catch (_: Exception) {
            // Nothing was sent.
            receipts.resolved(plan.phone, id)
            receipts.resolved(plan.server, id)
            refused = true
            return
        }
        var phoneOpen = true
        var serverOpen = true
        fun settle(phone: Boolean, server: Boolean) {
            if (phone && phoneOpen) {
                receipts.resolved(plan.phone, id)
                phoneOpen = false
            }
            if (server && serverOpen) {
                receipts.resolved(plan.server, id)
                serverOpen = false
            }
        }
        try {
            comparison.start()
            var stop = false
            while (current()) {
                if (stop) {
                    val ended = comparison.stop()
                    settle(ended.phone, ended.server)
                    stopping = false
                    unconfirmed = phoneOpen || serverOpen
                    if (going != null || !current()) return
                }
                val next = comparison.read()
                if (!current()) return
                shown = next
                settle(next.phoneSource.state.ended, next.serverSource.state.ended)
                if (!phoneOpen && !serverOpen) {
                    unconfirmed = false
                    return
                }
                val reading = next.phoneSource.state == MobileEndpointSourceState.READING ||
                    next.serverSource.state == MobileEndpointSourceState.READING
                stop = when {
                    reading -> {
                        withTimeoutOrNull(1_500L) { snapshotFlow { stopping }.first { it } }
                        stopping
                    }
                    // One stop by itself settles a source that was lost or never started.
                    !unconfirmed -> true
                    else -> {
                        snapshotFlow { stopping }.first { it }
                        true
                    }
                }
            }
        } finally {
            comparison.close()
        }
    }
    LaunchedEffect(plan) {
        try {
            run()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            unconfirmed = true
        }
        stopping = false
        finished = true
    }
    LaunchedEffect(leaving, finished) {
        val leave = leaving ?: return@LaunchedEffect
        if (finished) leave() else stopping = true
    }

    EndpointLabel(plan.phone)
    EndpointLabel(plan.server)
    if (refused) Text(stringResource(R.string.endpoint_unavailable), color = MaterialTheme.colorScheme.error)
    val compared = shown
    if (compared != null) EndpointCompared(compared)
    else if (!finished) Text(stringResource(R.string.harw_diagnostics_refreshing))
    if (unconfirmed) {
        Text(stringResource(R.string.harw_diagnostics_compare_unconfirmed), color = MaterialTheme.colorScheme.error)
    }
    if (!finished) {
        TextButton(enabled = !stopping, onClick = { stopping = true }) { Text(stringResource(R.string.endpoint_stop_capture)) }
    }
    TextButton(enabled = leaving == null, onClick = onBack) { Text(stringResource(R.string.endpoint_devices)) }
}

@Composable
private fun EndpointCompared(compared: MobileEndpointCompared) {
    val small = MaterialTheme.typography.bodySmall
    Text(stringResource(compared.finding.endpointLabel), style = MaterialTheme.typography.titleMedium)
    EndpointCompareLane(R.string.harw_diagnostics_domain_ui, compared.ui)
    EndpointCompareLane(R.string.harw_diagnostics_compare_connection, compared.stream)
    EndpointCompareLane(R.string.endpoint_server, compared.server)
    EndpointCompareSource(R.string.endpoint_phone, compared.phoneSource)
    EndpointCompareSource(R.string.endpoint_server, compared.serverSource)
    if (compared.phoneSource.gap || compared.serverSource.gap) {
        Text(stringResource(R.string.endpoint_gap), color = MaterialTheme.colorScheme.error)
    }
    if (compared.sameChat == false) Text(stringResource(R.string.harw_diagnostics_compare_chats))
    Text(stringResource(R.string.harw_diagnostics_compare_clocks), style = small)
    // Already in order. Each device keeps its own, so nothing is sorted here.
    for (event in compared.events.takeLast(48)) Text(endpointComparedEvent(event), style = small)
}

/** An unknown step has no age, which is never shown as zero. */
@Composable
private fun EndpointCompareLane(@StringRes label: Int, lane: MobileEndpointLane) {
    val stage = lane.stage
    val age = lane.ageMs
    val certainty = when (lane.certainty) {
        MobileEndpointCertainty.KNOWN -> R.string.harw_diagnostics_compare_known
        MobileEndpointCertainty.PARTIAL -> R.string.harw_diagnostics_compare_partial
        MobileEndpointCertainty.STALE -> R.string.harw_diagnostics_compare_stale
        MobileEndpointCertainty.UNKNOWN -> null
    }
    Column {
        Text(stringResource(
            R.string.endpoint_fact, stringResource(label),
            stringResource(stage?.endpointLabel ?: R.string.endpoint_value_unknown),
        ))
        if (certainty != null && age != null) {
            Text(stringResource(certainty, (age / 1_000uL).toString()), style = MaterialTheme.typography.bodySmall)
        }
    }
}

@Composable
private fun EndpointCompareSource(@StringRes label: Int, source: MobileEndpointSource) {
    Text(
        stringResource(R.string.endpoint_fact, stringResource(label), stringResource(source.state.endpointLabel)),
        style = MaterialTheme.typography.bodySmall,
    )
}

@Composable
private fun endpointComparedEvent(event: MobileEndpointComparedEvent): String {
    val locale = LocalConfiguration.current.locales[0]
    fun seconds(ms: Long) = String.format(locale, "%.1f", ms / 1_000.0)
    val earliest = event.earliestMs
    val time = if (earliest == null) stringResource(R.string.harw_diagnostics_compare_until, seconds(event.latestMs))
    else stringResource(R.string.harw_diagnostics_compare_range, seconds(earliest), seconds(event.latestMs))
    return stringResource(
        if (event.certain) R.string.harw_diagnostics_compare_event_proven else R.string.harw_diagnostics_compare_event,
        stringResource(if (event.phone) R.string.endpoint_phone else R.string.endpoint_server),
        stringResource(event.stage.endpointLabel), time,
    )
}

/** Read-only. The reason for waiting comes first, and all fields are always shown. */
@Composable
private fun EndpointInspection(inspection: MobileEndpointInspection) {
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(
            stringResource(
                R.string.endpoint_inspected, inspection.session, stringResource(inspection.owner.endpointLabel),
            ),
            style = MaterialTheme.typography.titleSmall,
        )
        val reason = inspection.reason
        EndpointFact(
            R.string.endpoint_fact_reason,
            when {
                // Without this check an unknown state would read as not waiting.
                inspection.state == null -> null
                reason == null -> stringResource(R.string.endpoint_reason_none)
                else -> stringResource(reason.endpointLabel)
            },
            inspection.stateMark,
        )
        val depth = inspection.queueDepth
        EndpointFact(
            R.string.endpoint_fact_state,
            inspection.state?.let { state ->
                val label = stringResource(homeStateLabel(state))
                if (depth == null) label else stringResource(R.string.endpoint_state_queued, label, depth.toString())
            },
            inspection.stateMark,
        )
        val approval = inspection.approval
        EndpointFact(
            R.string.endpoint_fact_approval,
            when {
                // Without this check an unknown request would read as none.
                inspection.approvalMark.certainty == MobileEndpointCertainty.UNKNOWN -> null
                approval == null -> stringResource(R.string.endpoint_approval_none)
                else -> stringResource(
                    R.string.endpoint_approval, stringResource(approval.kind.endpointLabel), approval.id,
                )
            },
            inspection.approvalMark,
        )
        EndpointFact(
            R.string.endpoint_fact_workers, inspection.workers?.let { endpointWork(it) }, inspection.workersMark,
        )
        EndpointFact(R.string.endpoint_fact_jobs, inspection.jobs?.let { endpointWork(it) }, inspection.jobsMark)
        EndpointFact(
            R.string.endpoint_fact_stage,
            inspection.stage?.let { stringResource(it.endpointLabel) }, inspection.stageMark,
        )
        EndpointFact(
            R.string.endpoint_fact_provider_stage,
            inspection.providerStage?.let { stringResource(it.endpointLabel) }, inspection.providerStageMark,
        )
        EndpointFact(
            R.string.endpoint_fact_provider_class,
            inspection.providerClass?.let { stringResource(it.endpointLabel) }, inspection.providerClassMark,
        )
        EndpointFact(
            R.string.endpoint_fact_attached,
            inspection.attached?.let {
                stringResource(if (it) R.string.endpoint_attached_yes else R.string.endpoint_attached_no)
            },
            inspection.attachedMark,
        )
    }
}

/** A suggestion and its later check. Nothing happens without a tap, and a turn is stopped only
 * after a confirmation which names exactly that turn. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun EndpointRecovery(
    inspection: MobileEndpointInspection, own: Boolean, state: WorkspaceState,
    connection: HarwConnection, working: Boolean,
    onOpenSession: ((String) -> Unit)?, onOpenWork: (() -> Unit)?, onCheck: () -> Unit,
) {
    val proposal = inspection.recovery
    val check = inspection.recoveryCheck
    if (proposal == null && check == null) return
    val window = state.windows[inspection.session]
    val snapshot = window?.snapshot
    val turnId = snapshot?.runningTurnId
    val generation = window?.generation
    val stoppable = own && turnId != null && generation != null && state.online && !state.stopping &&
        state.generation == generation && snapshot?.online == true && snapshot.canInterrupt &&
        window?.stoppingTurnId != turnId
    // The generation and the turn which the person was asked about.
    var asked by remember(inspection.session) { mutableStateOf<Pair<Long, String>?>(null) }
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        check?.let { Text(stringResource(it.endpointLabel)) }
        proposal?.let {
            Text(stringResource(R.string.endpoint_recovery_title), style = MaterialTheme.typography.titleSmall)
            Text(stringResource(it.action.adviceLabel))
            Text(stringResource(
                if (it.reversible) R.string.endpoint_recovery_reversible else R.string.endpoint_recovery_final,
            ))
            Text(stringResource(it.action.approvalLabel))
            Text(stringResource(R.string.endpoint_recovery_manual))
        }
        FlowRow(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
            val openSession: @Composable () -> Unit = {
                onOpenSession?.let { go ->
                    TextButton(enabled = !working, onClick = { go(inspection.session) }) {
                        Text(stringResource(R.string.endpoint_recovery_open_session))
                    }
                }
            }
            when (proposal?.action) {
                MobileRecoveryAction.RECONNECT_VIEWER -> openSession()
                MobileRecoveryAction.INTERRUPT_TURN -> if (stoppable) {
                    TextButton(enabled = !working, onClick = { asked = generation!! to turnId!! }) {
                        Text(stringResource(R.string.endpoint_recovery_stop_turn))
                    }
                } else openSession()
                MobileRecoveryAction.CANCEL_JOB -> onOpenWork?.let { openWork ->
                    TextButton(enabled = !working, onClick = openWork) {
                        Text(stringResource(R.string.endpoint_recovery_open_jobs))
                    }
                }
                null -> Unit
            }
            TextButton(enabled = !working, onClick = onCheck) {
                Text(stringResource(R.string.endpoint_recovery_check_again))
            }
        }
    }
    asked?.let { (askedGeneration, askedTurn) ->
        AlertDialog(
            properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
            onDismissRequest = { asked = null },
            text = { Text(stringResource(R.string.endpoint_recovery_stop_confirm)) },
            confirmButton = {
                TextButton(onClick = {
                    asked = null
                    val sessionId = inspection.session
                    val latest = connection.state.value
                    val latestWindow = latest.windows[sessionId]
                    val live = latestWindow?.snapshot
                    if (own && latest.online && !latest.stopping && latest.generation == askedGeneration &&
                        latestWindow?.generation == askedGeneration && live?.online == true &&
                        live.runningTurnId == askedTurn && live.canInterrupt &&
                        latestWindow?.stoppingTurnId != askedTurn &&
                        SessionAction(sessionId, SessionActionKind.Interrupt) !in latest.pendingActions
                    ) {
                        connection.interrupt(sessionId, askedGeneration, askedTurn)
                    }
                }) { Text(stringResource(R.string.endpoint_recovery_stop_turn)) }
            },
            dismissButton = {
                TextButton(onClick = { asked = null }) {
                    Text(stringResource(R.string.endpoint_recovery_stop_cancel))
                }
            },
        )
    }
}

/** A null [value] is unknown, never zero, no or none. */
@Composable
private fun EndpointFact(@StringRes label: Int, value: String?, mark: MobileEndpointMark) {
    val locale = LocalConfiguration.current.locales[0]
    Column {
        Text(stringResource(
            R.string.endpoint_fact, stringResource(label), value ?: stringResource(R.string.endpoint_value_unknown),
        ))
        Text(
            stringResource(
                mark.certainty.endpointLabel, endpointFactTime(mark.observedAtMs, locale, ZoneId.systemDefault()),
            ),
            style = MaterialTheme.typography.bodySmall,
        )
    }
}

@Composable
private fun endpointWork(work: MobileEndpointWork): String = stringResource(
    R.string.endpoint_work, work.running.toString(), work.waiting.toString(),
    work.done.toString(), work.failed.toString(),
)

/** With the date, because an outdated value can be days old. The time is on the
 * source's clock. Never an age against the local clock. */
internal fun endpointFactTime(ms: ULong, locale: Locale, zone: ZoneId): String =
    DateTimeFormatter.ofLocalizedDateTime(FormatStyle.SHORT, FormatStyle.MEDIUM).withLocale(locale).withZone(zone)
        .format(Instant.ofEpochMilli(ms.coerceAtMost(Long.MAX_VALUE.toULong()).toLong()))

/** The budget covers all recordings of the grant. Zero means that none is allowed. */
@Composable
private fun EndpointBudget(granted: MobileEndpointCapabilities) {
    if (granted.maxEvents > 0u) {
        Text(stringResource(R.string.endpoint_budget, granted.maxEvents.toString(), granted.maxBytes.toString()))
    }
}

/** Null without a grant, where nothing is shared. */
private val MobileStandingPhase.endpointLabel: Int?
    get() = when (this) {
        MobileStandingPhase.NONE -> null
        MobileStandingPhase.WAITING -> R.string.endpoint_standing_waiting
        MobileStandingPhase.SHARING -> R.string.endpoint_standing_sharing
        MobileStandingPhase.UNAVAILABLE -> R.string.endpoint_standing_unavailable
    }

private val MobileStandingEnd.endpointLabel: Int
    get() = when (this) {
        MobileStandingEnd.WITHDRAWN -> R.string.endpoint_standing_end_withdrawn
        MobileStandingEnd.DEVICE_REVOKED -> R.string.endpoint_standing_end_revoked
        MobileStandingEnd.NOT_OWNER_DEVICE -> R.string.endpoint_standing_end_owner
    }

private val MobileEndpointWaitReason.endpointLabel: Int
    get() = when (this) {
        MobileEndpointWaitReason.APPROVAL -> R.string.endpoint_reason_approval
        MobileEndpointWaitReason.QUESTION -> R.string.endpoint_reason_question
        MobileEndpointWaitReason.CHILD -> R.string.endpoint_reason_child
        MobileEndpointWaitReason.QUEUE -> R.string.endpoint_reason_queue
        MobileEndpointWaitReason.MODEL_START -> R.string.endpoint_reason_model_start
        MobileEndpointWaitReason.MODEL_OUTPUT -> R.string.endpoint_reason_model_output
        MobileEndpointWaitReason.NO_PROGRESS -> R.string.endpoint_reason_no_progress
        MobileEndpointWaitReason.CONNECTION -> R.string.endpoint_reason_connection
        MobileEndpointWaitReason.INTERRUPTED -> R.string.endpoint_reason_interrupted
        MobileEndpointWaitReason.FAILED -> R.string.endpoint_reason_failed
        MobileEndpointWaitReason.CLOSED -> R.string.endpoint_reason_closed
    }

private val MobileRecoveryAction.adviceLabel: Int
    get() = when (this) {
        MobileRecoveryAction.RECONNECT_VIEWER -> R.string.endpoint_recovery_reconnect
        MobileRecoveryAction.INTERRUPT_TURN -> R.string.endpoint_recovery_interrupt
        MobileRecoveryAction.CANCEL_JOB -> R.string.endpoint_recovery_cancel
    }

private val MobileRecoveryAction.approvalLabel: Int
    get() = when (this) {
        MobileRecoveryAction.RECONNECT_VIEWER -> R.string.endpoint_recovery_by_open
        MobileRecoveryAction.INTERRUPT_TURN -> R.string.endpoint_recovery_by_stop
        MobileRecoveryAction.CANCEL_JOB -> R.string.endpoint_recovery_by_jobs
    }

private val MobileRecoveryVerification.endpointLabel: Int
    get() = when (this) {
        MobileRecoveryVerification.RECOVERED -> R.string.endpoint_recovery_recovered
        MobileRecoveryVerification.NOT_RECOVERED -> R.string.endpoint_recovery_not_recovered
        MobileRecoveryVerification.UNVERIFIED -> R.string.endpoint_recovery_unverified
    }

private val MobileEndpointAccessKind.endpointLabel: Int
    get() = when (this) {
        MobileEndpointAccessKind.STATUS -> R.string.endpoint_access_status
        MobileEndpointAccessKind.EVENTS -> R.string.endpoint_access_events
        MobileEndpointAccessKind.LIVE_VIEW -> R.string.endpoint_access_live
        MobileEndpointAccessKind.RECORDING -> R.string.endpoint_access_recording
        MobileEndpointAccessKind.FILE -> R.string.endpoint_access_file
    }

private val MobileEndpointPurpose.endpointLabel: Int
    get() = when (this) {
        MobileEndpointPurpose.STALLED -> R.string.endpoint_purpose_stalled
        MobileEndpointPurpose.SLOW -> R.string.endpoint_purpose_slow
        MobileEndpointPurpose.CONNECTION -> R.string.endpoint_purpose_connection
        MobileEndpointPurpose.OTHER -> R.string.endpoint_purpose_other
        MobileEndpointPurpose.UNSTATED -> R.string.endpoint_purpose_unstated
    }

private val MobileEndpointDestination.endpointLabel: Int
    get() = when (this) {
        MobileEndpointDestination.VIEWER -> R.string.endpoint_destination_viewer
        MobileEndpointDestination.FILE -> R.string.endpoint_destination_file
    }

private val MobileEndpointSensitivity.endpointLabel: Int
    get() = when (this) {
        MobileEndpointSensitivity.STATUS -> R.string.endpoint_data_status
        MobileEndpointSensitivity.PROGRESS -> R.string.endpoint_data_progress
    }

private val Status.endpointLabel: Int
    get() = when (this) {
        Status.READY -> R.string.endpoint_reply_ready
        Status.UNSUBSCRIBED -> R.string.endpoint_reply_unsubscribed
        Status.CAPTURING -> R.string.endpoint_reply_capturing
        Status.STOPPED -> R.string.endpoint_reply_stopped
        Status.EXPIRED -> R.string.endpoint_reply_expired
        Status.EXHAUSTED -> R.string.endpoint_reply_exhausted
        Status.UNAVAILABLE -> R.string.endpoint_reply_unavailable
        Status.CONFLICT -> R.string.endpoint_reply_conflict
        Status.BUSY -> R.string.endpoint_reply_busy
        Status.UNCONFIRMED -> R.string.endpoint_reply_unconfirmed
    }

private val MobileEndpointPresence.endpointLabel: Int
    get() = when (this) {
        MobileEndpointPresence.REACHABLE -> R.string.endpoint_presence_reachable
        MobileEndpointPresence.STARTING -> R.string.endpoint_presence_starting
        MobileEndpointPresence.SUSPENDED -> R.string.endpoint_presence_suspended
        MobileEndpointPresence.OFFLINE -> R.string.endpoint_presence_offline
        MobileEndpointPresence.UNKNOWN -> R.string.endpoint_presence_unknown
    }

private val MobileEndpointFeature.endpointLabel: Int
    get() = when (this) {
        MobileEndpointFeature.SNAPSHOT -> R.string.endpoint_feature_snapshot
        MobileEndpointFeature.SUBSCRIBE -> R.string.endpoint_feature_subscribe
        MobileEndpointFeature.CAPTURE -> R.string.endpoint_feature_capture
        MobileEndpointFeature.INSPECT -> R.string.endpoint_feature_inspect
        MobileEndpointFeature.PRESENCE -> R.string.endpoint_feature_presence
    }

private val MobileEndpointCertainty.endpointLabel: Int
    get() = when (this) {
        MobileEndpointCertainty.KNOWN -> R.string.endpoint_known
        MobileEndpointCertainty.UNKNOWN -> R.string.endpoint_unknown
        MobileEndpointCertainty.PARTIAL -> R.string.endpoint_partial
        MobileEndpointCertainty.STALE -> R.string.endpoint_stale
    }

private val MobileEndpointOwner.endpointLabel: Int
    get() = when (this) {
        MobileEndpointOwner.SERVER -> R.string.endpoint_owner_server
        MobileEndpointOwner.DEVICE -> R.string.endpoint_owner_device
    }

private val MobileEndpointApprovalKind.endpointLabel: Int
    get() = when (this) {
        MobileEndpointApprovalKind.COMMAND -> R.string.endpoint_approval_command
        MobileEndpointApprovalKind.PATCH -> R.string.endpoint_approval_patch
        MobileEndpointApprovalKind.TOOL -> R.string.endpoint_approval_tool
        MobileEndpointApprovalKind.QUESTION -> R.string.endpoint_approval_question
    }

private val MobileEndpointProvider.endpointLabel: Int
    get() = when (this) {
        MobileEndpointProvider.LOCAL -> R.string.endpoint_provider_local
        MobileEndpointProvider.REMOTE -> R.string.endpoint_provider_remote
    }

/** A place, never a cause. */
private val MobileEndpointFinding.endpointLabel: Int
    get() = when (this) {
        MobileEndpointFinding.PHONE -> R.string.harw_diagnostics_compare_finding_phone
        MobileEndpointFinding.CONNECTION -> R.string.harw_diagnostics_compare_finding_connection
        MobileEndpointFinding.SERVER -> R.string.harw_diagnostics_compare_finding_server
        MobileEndpointFinding.WAITING -> R.string.harw_diagnostics_compare_finding_waiting
        MobileEndpointFinding.MOVING -> R.string.harw_diagnostics_compare_finding_moving
        MobileEndpointFinding.OTHER_CHAT -> R.string.harw_diagnostics_compare_finding_other_chat
        MobileEndpointFinding.UNKNOWN -> R.string.harw_diagnostics_compare_finding_unknown
    }

/** The recording is known to be over. */
private val MobileEndpointSourceState.ended: Boolean
    get() = when (this) {
        MobileEndpointSourceState.STOPPED, MobileEndpointSourceState.EXPIRED,
        MobileEndpointSourceState.EXHAUSTED -> true
        MobileEndpointSourceState.WAITING, MobileEndpointSourceState.READING,
        MobileEndpointSourceState.LOST -> false
    }

private val MobileEndpointSourceState.endpointLabel: Int
    get() = when (this) {
        MobileEndpointSourceState.WAITING -> R.string.harw_diagnostics_compare_source_waiting
        MobileEndpointSourceState.READING -> R.string.endpoint_reply_capturing
        MobileEndpointSourceState.STOPPED -> R.string.endpoint_reply_stopped
        MobileEndpointSourceState.EXPIRED -> R.string.endpoint_reply_expired
        MobileEndpointSourceState.EXHAUSTED -> R.string.endpoint_reply_exhausted
        MobileEndpointSourceState.LOST -> R.string.harw_diagnostics_compare_source_lost
    }

private val MobileEndpointStage.endpointLabel: Int
    get() = when (this) {
        MobileEndpointStage.ATTACHED -> R.string.endpoint_stage_attached
        MobileEndpointStage.DETACHED -> R.string.endpoint_stage_detached
        MobileEndpointStage.TURN_STARTED -> R.string.endpoint_stage_turn_started
        MobileEndpointStage.TURN_COMPLETED -> R.string.endpoint_stage_turn_completed
        MobileEndpointStage.TURN_ABORTED -> R.string.endpoint_stage_turn_aborted
        MobileEndpointStage.TURN_FAILED -> R.string.endpoint_stage_turn_failed
        MobileEndpointStage.ANSWER_PROGRESS -> R.string.endpoint_stage_answer_progress
        MobileEndpointStage.REASONING_PROGRESS -> R.string.endpoint_stage_reasoning_progress
        MobileEndpointStage.REATTACH -> R.string.endpoint_stage_reattach
        MobileEndpointStage.REFRESH -> R.string.endpoint_stage_refresh
        MobileEndpointStage.END_OF_STREAM -> R.string.endpoint_stage_end_of_stream
        MobileEndpointStage.CONNECTION_ERROR -> R.string.endpoint_stage_connection_error
        MobileEndpointStage.PROTOCOL_ERROR -> R.string.endpoint_stage_protocol_error
        MobileEndpointStage.REVOKED -> R.string.endpoint_stage_revoked
        MobileEndpointStage.CONNECTING -> R.string.endpoint_stage_connecting
        MobileEndpointStage.CONNECTED -> R.string.endpoint_stage_connected
        MobileEndpointStage.CANCELLED -> R.string.endpoint_stage_cancelled
        MobileEndpointStage.DISCONNECTED -> R.string.endpoint_stage_disconnected
        MobileEndpointStage.WAITING_FOR_APPROVAL -> R.string.endpoint_stage_waiting_for_approval
        MobileEndpointStage.WAITING_FOR_CHILD -> R.string.endpoint_stage_waiting_for_child
        MobileEndpointStage.QUEUED -> R.string.endpoint_stage_queued
        MobileEndpointStage.IDLE -> R.string.endpoint_stage_idle
        MobileEndpointStage.PROVIDER_REQUEST_STARTED -> R.string.endpoint_stage_provider_request_started
        MobileEndpointStage.PROVIDER_FIRST_BYTE -> R.string.endpoint_stage_provider_first_byte
        MobileEndpointStage.PROVIDER_STREAM_FINISHED -> R.string.endpoint_stage_provider_stream_finished
        MobileEndpointStage.REDUCER_APPLIED -> R.string.harw_diagnostics_stage_applied
        MobileEndpointStage.FRAME_RENDERED -> R.string.harw_diagnostics_stage_rendered
        MobileEndpointStage.UI_STALLED -> R.string.harw_diagnostics_stage_stalled
    }

