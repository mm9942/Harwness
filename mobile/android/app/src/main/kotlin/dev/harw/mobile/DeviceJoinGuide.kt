package dev.harw.mobile

import android.content.Context
import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import org.json.JSONObject
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileQrException
import uniffi.harw_mobile_ffi.ScannedProfile
import uniffi.harw_mobile_ffi.decodePairingText
import uniffi.harw_mobile_ffi.deviceKeyCode
import uniffi.harw_mobile_ffi.scanServerProfileFrame
import uniffi.harw_mobile_ffi.signAdminEnrollment

/** The admin page takes 10 requests in 10 minutes from one address. */
internal const val JoinRepeatMs = 65_000L

/** Two network calls lie between the last check and the server's own clock. */
private const val JoinSendReserveMs = 30_000L

/** An admin request of this phone that is still alive on the server. */
internal class OpenJoinRequest(
    val id: String,
    val base: String,
    val startedAt: Long,
    private val sendUntil: Long,
) {
    /** Later the server would silently create a new request with another ID. */
    fun allows(now: Long): Boolean = now in startedAt until sendUntil
}

internal fun openJoinRequest(req: String?, base: String?, startedAt: Long, deadline: Long): OpenJoinRequest? {
    if (req == null || !AdminRequestPattern.matches(req)) return null
    if (base == null || normalizeAdminUrl(base) != base) return null
    val lifetime = AdminServerTtlSeconds * 1000L
    // The stored deadline contains the grace time of the browser's way back.
    val grace = AdminRequestMaxAgeMs - lifetime
    return OpenJoinRequest(req, base, startedAt, minOf(startedAt + lifetime, deadline - grace) - JoinSendReserveMs)
}

internal sealed interface JoinAnswer {
    data object Waiting : JoinAnswer
    data object NoAnswer : JoinAnswer
    data object Ended : JoinAnswer
    data object Foreign : JoinAnswer
    class Approved(val req: String, val data: String) : JoinAnswer
}

private val JoinLinkPattern = Regex("""harw://profile\?req=([0-9a-f]{32})&data=([A-Za-z0-9_-]{1,20000})""")

/** Only an approval of exactly the [open] request counts. The data stays unread here. */
internal fun joinAnswer(open: String, req: String?, approved: Boolean, link: String?): JoinAnswer {
    if (req != open) return JoinAnswer.Foreign
    if (!approved) return JoinAnswer.Waiting
    val (linked, data) = link?.let(JoinLinkPattern::matchEntire)?.destructured ?: return JoinAnswer.Foreign
    return if (linked == open) JoinAnswer.Approved(open, data) else JoinAnswer.Foreign
}

/** Keeps the distance between two attempts, also when the screen is left and opened again. */
internal class JoinRepeatGate(private val clock: () -> Long) {
    private var last: Long? = null

    @Synchronized
    fun remaining(startedAgo: Long): Long {
        val sinceLast = last?.let { JoinRepeatMs - (clock() - it) } ?: 0L
        return maxOf(sinceLast, JoinRepeatMs - startedAgo).coerceIn(0L, JoinRepeatMs)
    }

    @Synchronized
    fun mark() {
        last = clock()
    }
}

private val JoinGate = JoinRepeatGate { SystemClock.elapsedRealtime() }

/** Repeats until the request is answered or over. Cancelling it sends nothing more. */
internal suspend fun repeatJoinRequest(
    request: OpenJoinRequest,
    now: () -> Long,
    remaining: () -> Long,
    pause: suspend (Long) -> Unit,
    send: suspend () -> JoinAnswer,
    onAnswer: (JoinAnswer) -> Unit,
): JoinAnswer {
    while (request.allows(now())) {
        pause(remaining())
        if (!request.allows(now())) break
        val answer = send()
        onAnswer(answer)
        when (answer) {
            JoinAnswer.Waiting, JoinAnswer.NoAnswer -> Unit
            JoinAnswer.Ended, JoinAnswer.Foreign, is JoinAnswer.Approved -> return answer
        }
    }
    return JoinAnswer.Ended
}

// The names are private in HarwConnection, which writes them in startAdminEnrollment.
private fun readOpenJoinRequest(context: Context): OpenJoinRequest? {
    val prefs = context.getSharedPreferences("harw_admin_enroll", Context.MODE_PRIVATE)
    val startedAt = prefs.getLong("started_at_ms", 0L)
    return openJoinRequest(
        prefs.getString("req", null), prefs.getString("base_url", null), startedAt,
        prefs.getLong("callback_deadline_ms", startedAt + AdminRequestMaxAgeMs),
    )
}

/** Older servers refuse a field they do not know, so the ID is sent only when the nonce answer offered it. */
internal fun joinResume(offered: Any?, id: String): String? = id.takeIf { offered == true }

/** A refusal of a repeat that names its request means that this request no longer waits. */
internal fun joinFailure(error: AdminServiceException, resumed: Boolean): JoinAnswer = when {
    // Too many requests is not a failure of this request.
    error.textRes == R.string.chat_screen_admin_too_many_requests -> JoinAnswer.Waiting
    resumed && error.textRes == R.string.chat_screen_admin_rejected && error.args.singleOrNull() == 400 -> JoinAnswer.Ended
    else -> JoinAnswer.NoAnswer
}

/** The same signed request as HarwConnection.startAdminEnrollment, for the saved identity only. */
private suspend fun sendJoinRequest(context: Context, connection: HarwConnection, request: OpenJoinRequest): JoinAnswer = try {
    // Before anything can fail: a failure must wait as long as an answer.
    JoinGate.mark()
    val core = connection.fleetCore()
    withContext(Dispatchers.IO) {
        // The server accepts only the original label for an open request.
        val enrollment = core.enrollment()
        val offer = adminJsonCall("${request.base}/api/enroll/nonce", null)
        val nonce = offer.getString("nonce")
        val resume = joinResume(offer.opt("resume"), request.id)
        val store = DeviceStore(context.applicationContext)
        val seed = SharedStorageLock.withLock {
            check(store.hasSavedIdentity() && !store.hasPendingReset())
            store.loadOrGenerateIdentity { error("The saved device identity is missing.") }
        }
        val proof = try {
            signAdminEnrollment(seed, enrollment.label, nonce)
        } finally {
            seed.fill(0)
        }
        check(proof.nodeId == enrollment.nodeId)
        val body = JSONObject()
            .put("nonce", nonce)
            .put("node_id", proof.nodeId)
            .put("public_key_hex", proof.publicKeyHex)
            .put("label", proof.label)
            .put("signature_hex", proof.signatureHex)
            .apply { if (resume != null) put("resume", resume) }
            .toString()
        ensureActive()
        if (!request.allows(System.currentTimeMillis())) return@withContext JoinAnswer.Ended
        JoinGate.mark()
        val reply = try {
            adminJsonCall("${request.base}/api/enroll", body)
        } catch (error: AdminServiceException) {
            return@withContext joinFailure(error, resumed = resume != null)
        }
        joinAnswer(request.id, reply.opt("req") as? String, reply.opt("approved") == true, reply.opt("link") as? String)
    }
} catch (error: CancellationException) {
    throw error
} catch (error: AdminServiceException) {
    joinFailure(error, resumed = false)
} catch (_: Exception) {
    JoinAnswer.NoAnswer
}

/** Checked before the core, whose texts are not meant for display. */
internal fun readServerCode(text: String): ScannedProfile {
    val code = text.removeSuffix("\n").removeSuffix("\r")
    if (code.startsWith("HARW:ENROLL:")) throw MobileQrException.EnrollmentCode()
    if (!code.startsWith("HARW:PROFILE:")) throw MobileQrException.UnknownCode()
    return try {
        decodePairingText(code)
    } catch (_: MobileException.InvalidProfile) {
        throw MobileQrException.InvalidServer()
    }
}

private class JoinCode(val text: String, val keyCode: String)

private suspend fun readJoinCode(connection: HarwConnection): JoinCode? = try {
    val core = connection.fleetCore()
    withContext(Dispatchers.IO) {
        val enrollment = core.enrollment()
        check(enrollment.version == 1U)
        JoinCode(
            enrollmentQrText(enrollment.label, enrollment.nodeId, enrollment.publicKeyHex),
            deviceKeyCode(enrollment.publicKeyHex),
        )
    }
} catch (error: CancellationException) {
    throw error
} catch (_: Exception) {
    null
}

/** What must survive moving between the steps. */
private class JoinProgress {
    /** The identity is created once by itself, afterwards only by a tap. */
    var codeAsked by mutableStateOf(false)
    /** An action of this guide ran, so the connection's setup error belongs here. */
    var acted by mutableStateOf(false)
    var answer by mutableStateOf<JoinAnswer?>(null)
    var approved by mutableStateOf<JoinAnswer.Approved?>(null)
    var installed = false
    /** ID of the request that was repeated here. */
    var watched: String? = null
    /** ID of the request that needs no more repeating. */
    var closed: String? = null
}

private const val JoinSteps = 3

private fun WorkspaceState.canImportServer() = canSetUp && !hasConnection && !stopping

/** New phone: show the own code, wait for the owner, scan the server code. Never connects by itself. */
@Composable
internal fun DeviceJoinGuide(
    connection: HarwConnection,
    onClose: () -> Unit,
    onConnect: () -> Unit,
    modifier: Modifier = Modifier,
) {
    val state by connection.state.collectAsState()
    val progress = remember(connection) { JoinProgress() }
    var step by rememberSaveable { mutableIntStateOf(0) }
    var done by rememberSaveable { mutableStateOf(false) }

    Column(modifier.fillMaxSize()) {
        HarwHeader(stringResource(R.string.device_join_guide_title), onBack = onClose) {}
        key(step, done) {
            Column(
                Modifier.weight(1f).fillMaxWidth().verticalScroll(rememberScrollState())
                    .padding(horizontal = 20.dp, vertical = 17.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                if (done) {
                    Text(stringResource(R.string.device_join_done), style = MaterialTheme.typography.headlineSmall)
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        Button(onClick = onConnect) { Text(stringResource(R.string.device_join_connect)) }
                        TextButton(onClick = onClose) { Text(stringResource(R.string.connection_setup_done)) }
                    }
                } else {
                    Text(
                        stringResource(R.string.device_join_step, step + 1, JoinSteps),
                        color = MaterialTheme.colorScheme.primary,
                        style = MaterialTheme.typography.labelLarge,
                    )
                    when (step) {
                        0 -> ShowJoinCode(connection, state, progress)
                        1 -> WaitForOwner(connection, state, progress, onInstalled = { done = true })
                        else -> ScanServerCode(connection, state, progress, onInstalled = { done = true })
                    }
                    if (progress.acted) state.setupError?.let { StatusMessage(it, error = true) }
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
                        if (step > 0) OutlinedButton(onClick = { step-- }, modifier = Modifier.weight(1f)) {
                            Text(stringResource(R.string.connection_setup_back))
                        }
                        if (step < JoinSteps - 1) Button(onClick = { step++ }, modifier = Modifier.weight(1f)) {
                            Text(stringResource(R.string.device_join_next))
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun ShowJoinCode(connection: HarwConnection, state: WorkspaceState, progress: JoinProgress) {
    val node = state.deviceNodeId
    var attempt by remember { mutableIntStateOf(0) }
    var code by remember(node) { mutableStateOf<JoinCode?>(null) }
    var failed by remember(node) { mutableStateOf(false) }
    fun create() {
        progress.codeAsked = true
        progress.acted = true
        connection.showEnrollmentQr {}
    }
    LaunchedEffect(node, state.canSetUp) {
        // A failure leaves the node empty and frees the setup again: never a second try from here.
        if (node == null && state.canSetUp && !progress.codeAsked) create()
    }
    LaunchedEffect(node, attempt) {
        if (node == null) return@LaunchedEffect
        failed = false
        code = readJoinCode(connection)
        failed = code == null
    }

    Text(stringResource(R.string.device_join_step_show), style = MaterialTheme.typography.bodyLarge)
    val current = code
    val createFailed = node == null && progress.codeAsked && state.canSetUp
    when {
        current != null -> {
            HarwCodeImage(current.text, stringResource(R.string.device_join_qr_device))
            CodeTextActions(current.text)
            Text(stringResource(R.string.device_join_step_show_check), style = MaterialTheme.typography.bodyMedium)
            KeyCodeText(current.keyCode)
        }
        failed || createFailed -> {
            StatusMessage(stringResource(R.string.device_join_code_failed), error = true)
            OutlinedButton(onClick = { if (node == null) create() else attempt++ }) {
                Text(stringResource(R.string.connection_setup_retry))
            }
        }
        // The app must finish removing its old setup first.
        node == null && !state.setupPending && !state.canSetUp ->
            StatusMessage(stringResource(R.string.device_join_code_failed), error = true)
        else -> JoinWorking(R.string.device_join_checking)
    }
}

@Composable
private fun WaitForOwner(
    connection: HarwConnection,
    state: WorkspaceState,
    progress: JoinProgress,
    onInstalled: () -> Unit,
) {
    val app = LocalContext.current.applicationContext
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var attempt by remember { mutableIntStateOf(0) }
    // Only while this step is visible.
    LaunchedEffect(connection, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (progress.approved != null) return@repeatOnLifecycle
            val request = withContext(Dispatchers.IO) { readOpenJoinRequest(app) } ?: return@repeatOnLifecycle
            val now: () -> Long = System::currentTimeMillis
            if (progress.closed == request.id) return@repeatOnLifecycle
            // A request that ended long ago is none for this guide.
            if (progress.watched != request.id && !request.allows(now())) return@repeatOnLifecycle
            progress.watched = request.id
            progress.answer = JoinAnswer.Waiting
            val last = repeatJoinRequest(
                request, now,
                remaining = { JoinGate.remaining(now() - request.startedAt) },
                pause = { delay(it) },
                send = { sendJoinRequest(app, connection, request) },
                onAnswer = { progress.answer = it },
            )
            progress.answer = last
            if (last is JoinAnswer.Approved) progress.approved = last else progress.closed = request.id
        }
    }
    val approved = progress.approved
    LaunchedEffect(approved, attempt) {
        if (approved == null) return@LaunchedEffect
        connection.state.first { it.canImportServer() }
        if (progress.installed) return@LaunchedEffect
        progress.acted = true
        // Checks the open request and its original deadline again.
        connection.installAdminProfile(approved.req, approved.data) {
            progress.installed = true
            onInstalled()
        }
    }

    Text(stringResource(R.string.device_join_step_wait), style = MaterialTheme.typography.bodyLarge)
    when (progress.answer) {
        null -> Unit
        JoinAnswer.Waiting -> StatusMessage(stringResource(R.string.device_join_waiting))
        JoinAnswer.NoAnswer -> StatusMessage(stringResource(R.string.device_join_no_answer))
        JoinAnswer.Ended -> StatusMessage(stringResource(R.string.device_join_ended), error = true)
        JoinAnswer.Foreign -> StatusMessage(stringResource(R.string.device_join_foreign), error = true)
        is JoinAnswer.Approved -> when {
            state.hasConnection || state.stopping ->
                StatusMessage(stringResource(R.string.connection_status_disconnect_first), error = true)
            progress.acted && state.canSetUp && state.setupError != null ->
                OutlinedButton(onClick = { attempt++ }) { Text(stringResource(R.string.connection_setup_retry)) }
            else -> JoinWorking(R.string.device_join_checking)
        }
    }
}

@Composable
private fun ScanServerCode(
    connection: HarwConnection,
    state: WorkspaceState,
    progress: JoinProgress,
    onInstalled: () -> Unit,
) {
    var scanned by remember { mutableStateOf<ScannedProfile?>(null) }
    var importing by remember { mutableStateOf<ScannedProfile?>(null) }
    LaunchedEffect(importing) {
        val wanted = importing ?: return@LaunchedEffect
        val settled = connection.state.first { !it.setupPending }
        if (settled.setupError == null && settled.profile == wanted.profile) onInstalled() else importing = null
    }
    val current = scanned
    if (current == null) {
        HarwCodeReader(
            hint = stringResource(R.string.device_join_step_scan),
            scan = ::scanServerProfileFrame,
            decode = ::readServerCode,
            onRead = { scanned = it },
        )
    } else {
        ConfirmServer(
            current, state, busy = importing != null,
            onRescan = { scanned = null },
            onImport = {
                // The import silently does nothing in any other state.
                if (importing == null && connection.state.value.canImportServer()) {
                    progress.acted = true
                    connection.importScannedProfile(current)
                    importing = current
                }
            },
        )
    }
}

/** The same fields as in the pairing dialog of QrScanner.kt. */
@Composable
private fun ConfirmServer(
    scanned: ScannedProfile,
    state: WorkspaceState,
    busy: Boolean,
    onRescan: () -> Unit,
    onImport: () -> Unit,
) {
    val profile = scanned.profile
    Text(stringResource(R.string.fleet_screen_qr_confirm_heading), style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.SemiBold)
    JoinDetail(stringResource(R.string.fleet_screen_qr_label), serverProfileLabel(profile.label))
    if (profile.endpoint.isNotBlank()) JoinDetail(stringResource(R.string.fleet_screen_qr_endpoint), profile.endpoint, mono = true)
    profile.onion?.let { JoinDetail(stringResource(R.string.connection_setup_badge_route_onion), it, mono = true) }
    JoinDetail(stringResource(R.string.fleet_screen_qr_node_id), profile.serverNodeId, mono = true)
    Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
        Text(stringResource(R.string.fleet_screen_qr_fingerprint), color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.titleSmall)
        Text(
            scanned.fingerprint,
            style = MaterialTheme.typography.headlineSmall,
            fontFamily = FontFamily.Monospace,
            fontWeight = FontWeight.SemiBold,
        )
    }
    StatusMessage(stringResource(R.string.fleet_screen_qr_compare))
    if (state.hasConnection || state.stopping) {
        StatusMessage(stringResource(R.string.connection_status_disconnect_first), error = true)
    }
    if (busy) JoinWorking(R.string.device_join_checking)
    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(10.dp)) {
        OutlinedButton(onClick = onRescan, enabled = !busy, modifier = Modifier.weight(1f)) { Text(stringResource(R.string.fleet_screen_qr_rescan)) }
        Button(onClick = onImport, enabled = !busy && state.canImportServer(), modifier = Modifier.weight(1f)) {
            Text(stringResource(R.string.fleet_screen_qr_import))
        }
    }
}
