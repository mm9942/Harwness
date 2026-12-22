package dev.harw.mobile

import android.app.Activity
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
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
import androidx.compose.ui.res.stringResource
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

internal fun fleetHubPhaseResource(phase: MobileFleetHubPhase): Int = when (phase) {
    MobileFleetHubPhase.STARTING -> R.string.fleet_screen_phase_starting
    MobileFleetHubPhase.AWAITING_OWNER -> R.string.fleet_screen_phase_awaiting_owner
    MobileFleetHubPhase.PUBLISHING -> R.string.fleet_screen_phase_publishing
    MobileFleetHubPhase.AWAITING_EXTERNAL_GRANT -> R.string.fleet_screen_phase_awaiting_grant
    MobileFleetHubPhase.ENROLLMENT_OUTCOME_UNKNOWN -> R.string.fleet_screen_phase_enrollment_unknown
    MobileFleetHubPhase.ELIGIBLE -> R.string.fleet_screen_phase_eligible
    MobileFleetHubPhase.PREPARED -> R.string.fleet_screen_phase_prepared
    MobileFleetHubPhase.TRANSFER_PENDING -> R.string.fleet_screen_phase_transfer_pending
    MobileFleetHubPhase.OUTCOME_UNKNOWN -> R.string.fleet_screen_phase_outcome_unknown
    MobileFleetHubPhase.ADOPTION_PENDING -> R.string.fleet_screen_phase_adoption_pending
    MobileFleetHubPhase.ACTIVE -> R.string.fleet_screen_phase_active
    MobileFleetHubPhase.REVOKED -> R.string.fleet_screen_phase_revoked
    MobileFleetHubPhase.NETWORK_CHANGED -> R.string.fleet_screen_phase_network_changed
    MobileFleetHubPhase.PUBLICATION_STOPPED -> R.string.fleet_screen_phase_stopped
    MobileFleetHubPhase.TEARDOWN_UNCONFIRMED -> R.string.fleet_screen_phase_teardown_unconfirmed
    MobileFleetHubPhase.FAILED -> R.string.fleet_screen_phase_failed
}

/** The service notification reads the same phase text in the explicit app language. */
internal fun Context.fleetHubPhaseLabel(phase: MobileFleetHubPhase): String =
    harwDisplayContext().getString(fleetHubPhaseResource(phase))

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
            actionError = error.message ?: context.getString(R.string.fleet_screen_error_origin_read)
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
            actionError = error.message ?: context.getString(R.string.fleet_screen_error_origin_save)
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
            actionError = error.message ?: context.getString(R.string.fleet_screen_error_role)
        }
        localReady = !failed
        if (prepare) prepare = false
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.fleet_screen_title), onBack = onBack) {}
        Column(Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp)) {
            origin?.let { pinned ->
                Text(stringResource(R.string.fleet_screen_pinned_predecessor), style = MaterialTheme.typography.titleMedium)
                FleetPublicDetails(pinned.lines())
            } ?: Button(onClick = { chooseOrigin.launch(arrayOf("application/json", "text/plain")) },
                enabled = localReady && !service.serviceRequested && importing == null && pendingDocument == null) {
                Text(stringResource(R.string.fleet_screen_pin_origin))
            }
            Text(stringResource(R.string.fleet_screen_hub_role), style = MaterialTheme.typography.titleMedium)
            val held = candidate
            if (held == null) {
                Button(onClick = { prepare = true; actionError = null }, enabled = localReady && !prepare && !service.serviceRequested) {
                    Text(stringResource(R.string.fleet_screen_prepare_keys))
                }
            } else {
                val pin = held.keys.pin
                FleetPublicDetails(listOf(pin.hubNodeId, pin.transportKeyBlake3, held.onion,
                    stringResource(R.string.fleet_screen_surrender_key, pin.surrenderKeyVersion.toString(), pin.surrenderKeyBlake3),
                    stringResource(R.string.fleet_screen_phone_owner_node, pin.deviceNodeId), pin.deviceKeyBlake3))
                val clipLabel = stringResource(R.string.fleet_screen_clip_label)
                TextButton(onClick = {
                    val payload = JSONObject().put("version", 1).put("role", "hub_candidate")
                        .put("node", pin.hubNodeId).put("key_blake3", pin.transportKeyBlake3)
                        .put("onion", held.onion).put("transport_public_key_hex", held.keys.transportPublicKeyHex)
                        .put("surrender_key_version", pin.surrenderKeyVersion.toLong())
                        .put("surrender_public_key_hex", held.keys.surrenderPublicKeyHex)
                        .put("device_node", pin.deviceNodeId).put("device_key_blake3", pin.deviceKeyBlake3)
                    context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(
                        ClipData.newPlainText(clipLabel, payload.toString()),
                    )
                }) { Text(stringResource(R.string.fleet_screen_copy_details)) }
            }
            val status = service.status
            val phase = status?.phase ?: service.ended
            phase?.let { Text(stringResource(fleetHubPhaseResource(it))) }
            if (service.stopping && phase != MobileFleetHubPhase.TEARDOWN_UNCONFIRMED) {
                Text(stringResource(R.string.fleet_screen_stopping))
            }
            if (service.serviceRequested && phase == null && !service.stopping) Text(stringResource(R.string.fleet_screen_starting_service))
            if (phase == MobileFleetHubPhase.AWAITING_EXTERNAL_GRANT) {
                Text(stringResource(R.string.fleet_screen_grant_explain))
            }
            status?.localGeneration?.let { Text(stringResource(R.string.fleet_screen_local_generation, it.toString())) }
            val receipt = status?.receipt ?: savedReceipts?.handover
            receipt?.let { Text(stringResource(R.string.fleet_screen_handover_receipt)); FleetPublicDetails(listOf(it)) }
            val enrollmentReceipt = status?.enrollmentReceipt ?: savedReceipts?.enrollment
            enrollmentReceipt?.let {
                Text(stringResource(R.string.fleet_screen_enrollment_receipt))
                FleetPublicDetails(listOf(it, status?.enrollmentRecordedRevision?.let { revision ->
                    stringResource(R.string.fleet_screen_recorded_revision, revision.toString())
                } ?: stringResource(R.string.fleet_screen_effect_unconfirmed)))
            }
            if (service.serviceRequested) {
                if (!service.stopping) {
                    TextButton(onClick = { FleetRoleSession.stop() }) { Text(stringResource(R.string.fleet_screen_stop_publication)) }
                    if (status?.canRequestCandidateGrant == true) {
                        Button(onClick = { FleetRoleSession.prepareEnrollment() }, enabled = !service.busy) { Text(stringResource(R.string.fleet_screen_review_enrollment)) }
                    }
                    if (phase in setOf(MobileFleetHubPhase.ELIGIBLE, MobileFleetHubPhase.PREPARED) && receipt == null) {
                        Button(onClick = { FleetRoleSession.prepare() }, enabled = !service.busy) { Text(stringResource(R.string.fleet_screen_review_use_hub)) }
                    }
                    if (receipt != null) {
                        Button(onClick = { FleetRoleSession.recover() }, enabled = !service.busy) { Text(stringResource(R.string.fleet_screen_lookup_handover)) }
                    }
                }
            } else if (document != null && held != null) {
                Button(onClick = { document?.let { FleetRoleSession.start(activity, it) } }, enabled = localReady) {
                    Text(stringResource(if (receipt == null && enrollmentReceipt == null) R.string.fleet_screen_start_candidate
                        else R.string.fleet_screen_start_recovery))
                }
            }
            val workers = status?.workers.orEmpty()
            if (workers.isNotEmpty()) {
                Text(stringResource(R.string.fleet_screen_workers), style = MaterialTheme.typography.titleMedium)
            }
            FleetSessionProfiles(app.connection, workers, onSessionSourceSelected)
            (service.error ?: actionError)?.let { Text(it, color = MaterialTheme.colorScheme.error) }
        }
    }
    pinReview?.let { (contents, pinned) ->
        FleetReviewDialog(stringResource(R.string.fleet_screen_verify_predecessor), listOf(pinned.lines()),
            stringResource(R.string.fleet_screen_confirm_pin_origin),
            onDismiss = { pinReview = null }, onConfirm = { pinReview = null; pendingDocument = contents })
    }
    service.review?.let { review ->
        val enrollment = review.kind == MobileFleetHubReviewKind.CANDIDATE_ENROLLMENT
        val pages = listOf(review.origin.lines(), listOf(stringResource(R.string.fleet_screen_phone_owner), review.ownerNode, review.ownerPin,
            stringResource(R.string.fleet_screen_device, review.ownerDevice.toString()),
            stringResource(R.string.fleet_screen_tenant, review.ownerTenant.toString()),
            stringResource(R.string.fleet_screen_enrollment_revision, review.ownerRevision.toString())),
            listOf(stringResource(R.string.fleet_screen_local_candidate), review.candidateNode, review.candidatePin,
                review.candidateOnion, stringResource(R.string.fleet_screen_surrender_key,
                    review.candidateSurrenderVersion.toString(), review.candidateSurrenderPin),
                stringResource(R.string.fleet_screen_candidate_role), stringResource(R.string.fleet_screen_original_request),
                review.id)) + review.workers.map { it.lines() }
        FleetReviewDialog(
            stringResource(if (enrollment) R.string.fleet_screen_request_enrollment else R.string.fleet_screen_use_as_hub),
            pages,
            stringResource(if (enrollment) R.string.fleet_screen_confirm_enrollment else R.string.fleet_screen_confirm_handover),
            FleetRoleSession::dismissReview,
        ) {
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

@Composable
private fun MobileFleetHubOrigin.lines() = listOf(fleet, node, pin, onion,
    stringResource(R.string.fleet_screen_hub_generation, generation.toString(), revision.toString()),
    stringResource(R.string.fleet_screen_surrender_key, surrenderVersion.toString(), surrenderPin))

@Composable
internal fun MobileFleetHubWorker.lines() = listOf(node, pin, onion,
    if (revoked) stringResource(R.string.fleet_screen_membership_revoked)
    else adoptedGeneration?.let { stringResource(R.string.fleet_screen_adopted_generation, it.toString()) }
        ?: stringResource(R.string.fleet_screen_adoption_unconfirmed))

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
                if (pages.size > 1) Text(stringResource(R.string.fleet_screen_review_page, (page + 1).toString(), pages.size.toString()))
                if (privateStatusHub) {
                    DisableSelection {
                        for (line in pages[page]) Text(line, style = MaterialTheme.typography.bodyMedium)
                    }
                } else FleetPublicDetails(pages[page])
            }
        }, confirmButton = {
            val last = page == pages.lastIndex
            TextButton(enabled = page in observed && (!last || observed.size == pages.size),
                onClick = { if (last) onConfirm() else page++ }) { Text(if (last) confirm else stringResource(R.string.fleet_screen_next)) }
        }, dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.common_cancel)) } },
            properties = DialogProperties(
                securePolicy = if (privateStatusHub) SecureFlagPolicy.SecureOn else SecureFlagPolicy.Inherit,
            ),
        )
    }
}
