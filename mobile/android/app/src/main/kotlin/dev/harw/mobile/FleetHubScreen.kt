package dev.harw.mobile

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.DisableSelection
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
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
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import org.json.JSONObject
import uniffi.harw_mobile_ffi.MobileFleetHubCandidate
import uniffi.harw_mobile_ffi.MobileFleetHubOrigin
import uniffi.harw_mobile_ffi.MobileFleetHubPhase
import uniffi.harw_mobile_ffi.MobileFleetHubReviewKind
import uniffi.harw_mobile_ffi.MobileFleetHubSavedReceipts
import uniffi.harw_mobile_ffi.MobileFleetHubWorker
import uniffi.harw_mobile_ffi.MobileFleetLocalIdentityException
import uniffi.harw_mobile_ffi.validateFleetHubOrigin

internal fun fleetHubPhaseLabel(phase: MobileFleetHubPhase): String = when (phase) {
    MobileFleetHubPhase.STARTING -> "Starting protected publication"
    MobileFleetHubPhase.AWAITING_OWNER -> "Waiting for fresh Owner verification"
    MobileFleetHubPhase.PUBLISHING -> "Publishing the candidate Onion service"
    MobileFleetHubPhase.AWAITING_EXTERNAL_GRANT -> "Published for the pinned predecessor's candidate probe"
    MobileFleetHubPhase.ENROLLMENT_OUTCOME_UNKNOWN -> "Candidate enrollment outcome unknown · reading the original receipt"
    MobileFleetHubPhase.ELIGIBLE -> "Current candidate grant verified"
    MobileFleetHubPhase.PREPARED -> "Prepared for this verified predecessor"
    MobileFleetHubPhase.TRANSFER_PENDING -> "Handover recorded by the original coordinator"
    MobileFleetHubPhase.OUTCOME_UNKNOWN -> "Outcome unknown · look up the original receipt"
    MobileFleetHubPhase.ADOPTION_PENDING -> "Handover committed · worker adoption pending"
    MobileFleetHubPhase.ACTIVE -> "This device is the confirmed ready Fleet Hub"
    MobileFleetHubPhase.REVOKED -> "The pinned source did not confirm current authority"
    MobileFleetHubPhase.NETWORK_CHANGED -> "The original protected network retired"
    MobileFleetHubPhase.PUBLICATION_STOPPED -> "Fleet publication stopped"
    MobileFleetHubPhase.TEARDOWN_UNCONFIRMED -> "Fleet publication teardown unconfirmed"
    MobileFleetHubPhase.FAILED -> "Protected publication unavailable"
}

@Composable
internal fun FleetHubScreen(
    activity: Activity,
    app: HarwApplication,
    onBack: () -> Unit,
    onSessionSourceSelected: (SessionProfileVisit) -> Unit,
) {
    val context = LocalContext.current
    val store = remember(app) { DeviceStore(app) }
    val service by FleetRoleSession.state.collectAsState()
    var document by remember { mutableStateOf<String?>(null) }
    var origin by remember { mutableStateOf<MobileFleetHubOrigin?>(null) }
    var candidate by remember { mutableStateOf<MobileFleetHubCandidate?>(null) }
    var savedReceipts by remember { mutableStateOf<MobileFleetHubSavedReceipts?>(null) }
    var pinReview by remember { mutableStateOf<Pair<String, MobileFleetHubOrigin>?>(null) }
    var pendingDocument by remember { mutableStateOf<String?>(null) }
    var prepare by remember { mutableStateOf(false) }
    var actionError by remember { mutableStateOf<String?>(null) }
    var importing by remember { mutableStateOf<android.net.Uri?>(null) }
    var localReady by remember { mutableStateOf(false) }
    val chooseOrigin = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) importing = uri
    }

    LaunchedEffect(importing) {
        val uri = importing ?: return@LaunchedEffect
        try {
            pinReview = withContext(Dispatchers.IO) {
                val contents = checkNotNull(app.contentResolver.openInputStream(uri)).use(::readProfileDocument)
                contents to validateFleetHubOrigin(contents)
            }
        } catch (error: CancellationException) {
            throw error
        } catch (error: Exception) {
            actionError = error.message ?: "The Fleet origin document cannot be read."
        }
        importing = null
    }

    LaunchedEffect(pendingDocument) {
        val selected = pendingDocument ?: return@LaunchedEffect
        try {
            withContext(Dispatchers.IO) { store.installFleetOrigin(selected) }
            document = selected
            origin = validateFleetHubOrigin(selected)
        } catch (error: CancellationException) {
            throw error
        } catch (error: Exception) {
            actionError = error.message ?: "The Fleet origin could not be saved."
        }
        pendingDocument = null
    }

    LaunchedEffect(prepare, service.serviceRequested, document) {
        if (service.serviceRequested) return@LaunchedEffect
        var failed = false
        try {
            val pinned = withContext(Dispatchers.IO) { store.readFleetOrigin() }
            document = pinned
            origin = pinned?.let(::validateFleetHubOrigin)
            val core = app.connection.fleetCore()
            withContext(Dispatchers.IO) {
                val keys = core.androidFleetHubKeyCustody(app)
                val saved = if (prepare) keys.prepareLocalFleetHub(app.noBackupFilesDir.path)
                else try {
                    keys.currentLocalFleetHub(app.noBackupFilesDir.path)
                } catch (_: MobileFleetLocalIdentityException.Unprepared) {
                    null
                }
                candidate = saved
                savedReceipts = if (saved != null && pinned != null) {
                    core.savedFleetHubReceipts(keys, app.noBackupFilesDir.path, pinned)
                } else null
            }
        } catch (error: CancellationException) {
            throw error
        } catch (error: Exception) {
            failed = true
            actionError = error.message ?: "The local Fleet role is unavailable."
        }
        localReady = !failed
        if (prepare) prepare = false
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = "Fleet", onBack = onBack) {}
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp)) {
            origin?.let { pinned ->
                Text("Pinned predecessor", style = MaterialTheme.typography.titleMedium)
                FleetPublicDetails(pinned.lines())
            } ?: Button(onClick = { chooseOrigin.launch(arrayOf("application/json", "text/plain")) },
                enabled = localReady && !service.serviceRequested && importing == null && pendingDocument == null) {
                Text("Pin a Fleet origin")
            }
            Text("Hub role on this device", style = MaterialTheme.typography.titleMedium)
            val held = candidate
            if (held == null) {
                Button(onClick = { prepare = true; actionError = null }, enabled = localReady && !prepare && !service.serviceRequested) {
                    Text("Prepare local role keys and Onion identity")
                }
            } else {
                val pin = held.keys.pin
                FleetPublicDetails(listOf(pin.hubNodeId, pin.transportKeyBlake3, held.onion,
                    "Surrender key v${pin.surrenderKeyVersion} · ${pin.surrenderKeyBlake3}",
                    "Phone Owner · ${pin.deviceNodeId}", pin.deviceKeyBlake3))
                TextButton(onClick = {
                    val payload = JSONObject().put("version", 1).put("role", "hub_candidate")
                        .put("node", pin.hubNodeId).put("key_blake3", pin.transportKeyBlake3)
                        .put("onion", held.onion).put("transport_public_key_hex", held.keys.transportPublicKeyHex)
                        .put("surrender_key_version", pin.surrenderKeyVersion.toLong())
                        .put("surrender_public_key_hex", held.keys.surrenderPublicKeyHex)
                        .put("device_node", pin.deviceNodeId).put("device_key_blake3", pin.deviceKeyBlake3)
                    context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(
                        ClipData.newPlainText("Fleet candidate public pins", payload.toString()),
                    )
                }) { Text("Copy public enrollment details") }
            }
            val status = service.status
            val phase = status?.phase ?: service.ended
            phase?.let { Text(fleetHubPhaseLabel(it)) }
            if (service.stopping && phase != MobileFleetHubPhase.TEARDOWN_UNCONFIRMED) {
                Text("Stopping this Fleet publication")
            }
            if (service.serviceRequested && phase == null && !service.stopping) Text("Starting Fleet foreground service")
            if (phase == MobileFleetHubPhase.AWAITING_EXTERNAL_GRANT) {
                Text("The predecessor verified the phone's Fleet manager identity and independently configured candidate pins. Candidate grant and hub handover require separate confirmations.")
            }
            status?.localGeneration?.let { Text("Confirmed local hub generation $it") }
            val receipt = status?.receipt ?: savedReceipts?.handover
            receipt?.let { Text("Original handover receipt"); FleetPublicDetails(listOf(it)) }
            val enrollmentReceipt = status?.enrollmentReceipt ?: savedReceipts?.enrollment
            enrollmentReceipt?.let {
                Text("Original candidate enrollment receipt")
                FleetPublicDetails(listOf(it, status?.enrollmentRecordedRevision?.let { revision -> "Recorded at membership revision $revision" }
                    ?: "The original effect is unconfirmed"))
            }
            if (service.serviceRequested) {
                if (!service.stopping) {
                    TextButton(onClick = { FleetRoleSession.stop() }) { Text("Stop publication") }
                    if (status?.canRequestCandidateGrant == true) {
                        Button(onClick = { FleetRoleSession.prepareEnrollment() }, enabled = !service.busy) { Text("Review candidate enrollment") }
                    }
                    if (phase in setOf(MobileFleetHubPhase.ELIGIBLE, MobileFleetHubPhase.PREPARED) && receipt == null) {
                        Button(onClick = { FleetRoleSession.prepare() }, enabled = !service.busy) { Text("Review use of this device as hub") }
                    }
                    if (receipt != null) {
                        Button(onClick = { FleetRoleSession.recover() }, enabled = !service.busy) { Text("Look up original handover") }
                    }
                }
            } else if (document != null && held != null) {
                Button(onClick = { document?.let { FleetRoleSession.start(activity, it) } }, enabled = localReady) {
                    Text(if (receipt == null && enrollmentReceipt == null) "Start protected candidate publication" else "Start publication for recovery")
                }
            }
            val workers = status?.workers.orEmpty()
            if (workers.isNotEmpty()) {
                Text("Execution workers", style = MaterialTheme.typography.titleMedium)
            }
            FleetSessionProfiles(app.connection, workers, onSessionSourceSelected)
            (service.error ?: actionError)?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        }
    }
    pinReview?.let { (contents, pinned) ->
        FleetReviewDialog("Verify the predecessor pin", listOf(pinned.lines()), "Pin this Fleet origin",
            onDismiss = { pinReview = null }, onConfirm = { pinReview = null; pendingDocument = contents })
    }
    service.review?.let { review ->
        val enrollment = review.kind == MobileFleetHubReviewKind.CANDIDATE_ENROLLMENT
        val pages = listOf(review.origin.lines(), listOf("Phone Owner", review.ownerNode, review.ownerPin,
            "Device ${review.ownerDevice}", "Tenant ${review.ownerTenant}", "Enrollment revision ${review.ownerRevision}"),
            listOf("Local hub candidate", review.candidateNode, review.candidatePin,
                review.candidateOnion, "Surrender key v${review.candidateSurrenderVersion} · ${review.candidateSurrenderPin}",
                "Role hub candidate · no Worker epoch", "Original request", review.id)) + review.workers.map { it.lines() }
        FleetReviewDialog(if (enrollment) "Request candidate enrollment" else "Use this device as hub",
            pages, if (enrollment) "Confirm enrollment request" else "Confirm handover", FleetRoleSession::dismissReview) {
            FleetRoleSession.confirm(review)
        }
    }
}

@Composable
internal fun FleetPublicDetails(lines: List<String>) {
    SelectionContainer {
        Column(verticalArrangement = Arrangement.spacedBy(3.dp)) {
            for (line in lines) Text(line, style = MaterialTheme.typography.bodyMedium)
        }
    }
}

private fun MobileFleetHubOrigin.lines() = listOf(fleet, node, pin, onion,
    "Hub generation $generation · membership revision $revision", "Surrender key v$surrenderVersion · $surrenderPin")

internal fun MobileFleetHubWorker.lines() = listOf(node, pin, onion,
    if (revoked) "Membership revoked" else adoptedGeneration?.let { "Adopted generation $it" } ?: "Adoption unconfirmed")

/** Each exact page must finish drawing before Next or the one-use confirmation. */
@Composable
internal fun FleetReviewDialog(
    title: String, pages: List<List<String>>, confirm: String, onDismiss: () -> Unit,
    privateStatusHub: Boolean = false, onConfirm: () -> Unit,
) {
    var page by remember(pages) { mutableIntStateOf(0) }
    var observed by remember(pages) { mutableStateOf(emptySet<Int>()) }
    key(page) {
        val scroll = rememberScrollState()
        LaunchedEffect(scroll.value, scroll.maxValue, page) {
            if (scroll.maxValue != Int.MAX_VALUE && scroll.value == scroll.maxValue) {
                withFrameNanos { }
                observed = observed + page
            }
        }
        AlertDialog(onDismissRequest = onDismiss, title = { Text(title) }, text = {
            Column(Modifier.heightIn(max = 440.dp).verticalScroll(scroll), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                if (pages.size > 1) Text("Review ${page + 1} of ${pages.size}")
                if (privateStatusHub) {
                    DisableSelection {
                        for (line in pages[page]) Text(line, style = MaterialTheme.typography.bodyMedium)
                    }
                } else FleetPublicDetails(pages[page])
            }
        }, confirmButton = {
            val last = page == pages.lastIndex
            TextButton(enabled = page in observed && (!last || observed.size == pages.size),
                onClick = { if (last) onConfirm() else page++ }) { Text(if (last) confirm else "Next") }
        }, dismissButton = { TextButton(onClick = onDismiss) { Text("Cancel") } },
            properties = DialogProperties(
                securePolicy = if (privateStatusHub) SecureFlagPolicy.SecureOn else SecureFlagPolicy.Inherit,
            ),
        )
    }
}
