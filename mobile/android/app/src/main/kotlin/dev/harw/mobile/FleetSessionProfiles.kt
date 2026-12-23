package dev.harw.mobile

import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileFleetHubWorker
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.validateFleetWorkerSessionProfile

private data class WorkerImport(val catalog: SessionProfileCatalog, val worker: MobileFleetHubWorker)
private data class SavedReviewRequest(val catalog: SessionProfileCatalog, val row: SavedSessionProfile)

// Describe only the pin saved on this row. Verification belongs to a live connection.
internal fun savedProfileHubLabel(profile: ServerProfile?, worker: Boolean, label: (Int) -> String): String? {
    if (worker || profile?.onion == null) return null
    val hub = profile.ownerStatusHub ?: return label(R.string.harw_route_status_hub_unconfigured)
    return label(R.string.harw_route_status_hub_saved) + " · " + hub.nodeId
}

@Composable
internal fun FleetSessionProfiles(
    connection: HarwConnection,
    workers: List<MobileFleetHubWorker>,
    onSelected: (SessionProfileVisit) -> Unit,
) {
    val context = LocalContext.current
    fun hubLabel(row: SavedSessionProfile, profile: ServerProfile?) =
        savedProfileHubLabel(profile, row.worker != null) { context.getString(it) }
    fun hubReview(row: SavedSessionProfile, profile: ServerProfile?) =
        savedStatusHubReview(profile, row.worker != null) { context.getString(it) }
    val state by connection.state.collectAsState()
    val catalog = state.profileCatalog
    var pendingImport by remember { mutableStateOf<WorkerImport?>(null) }
    var selectedFile by remember { mutableStateOf<Pair<WorkerImport, Uri>?>(null) }
    var savedRequest by remember { mutableStateOf<SavedReviewRequest?>(null) }
    var review by remember { mutableStateOf<SessionProfileReview?>(null) }
    var forget by remember { mutableStateOf<SavedReviewRequest?>(null) }
    var profiles by remember { mutableStateOf<Map<SavedSessionProfile, ServerProfile?>>(emptyMap()) }
    var error by remember { mutableStateOf<String?>(null) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val pending = pendingImport
        pendingImport = null
        if (uri != null && pending != null) selectedFile = pending to uri
    }

    LaunchedEffect(catalog.rows) {
        profiles = withContext(Dispatchers.IO) {
            catalog.rows.associateWith { row -> runCatching { parseRememberedProfile(row) }.getOrNull() }
        }
    }
    LaunchedEffect(selectedFile) {
        val (request, uri) = selectedFile ?: return@LaunchedEffect
        try {
            val (document, parsed) = withContext(Dispatchers.IO) {
                val document = checkNotNull(context.contentResolver.openInputStream(uri)) {
                    context.getString(R.string.work_panel_profile_unavailable)
                }.use(::readProfileDocument)
                document to validateFleetWorkerSessionProfile(document, request.worker)
            }
            val fleet = FleetRoleSession.reviewWorker(context, request.worker, parsed)
            check(connection.state.value.profileCatalog == request.catalog) {
                context.getString(R.string.work_panel_profile_changed_worker)
            }
            val binding = fleet.binding
            val row = request.catalog.rows.firstOrNull { it.document == document && it.worker == binding }
                ?: SavedSessionProfile(UUID.randomUUID().toString(), document, binding)
            review = SessionProfileReview(request.catalog, row, parsed, fleet)
        } catch (failure: Exception) {
            if (failure is CancellationException) throw failure
            error = failure.message ?: context.getString(R.string.work_panel_profile_worker_unverified)
        } finally {
            selectedFile = null
        }
    }
    LaunchedEffect(savedRequest) {
        val request = savedRequest ?: return@LaunchedEffect
        try {
            val parsed = withContext(Dispatchers.IO) { parseRememberedProfile(request.row) }
            val fleet = request.row.worker?.let { worker ->
                val target = MobileFleetHubWorker(worker.node, worker.pin, worker.controlOnion, false, null)
                FleetRoleSession.reviewWorker(context, target, parsed).also {
                    check(it.binding == worker) { context.getString(R.string.work_panel_profile_other_origin) }
                }
            }
            check(connection.state.value.profileCatalog == request.catalog) {
                context.getString(R.string.work_panel_profile_changed)
            }
            review = SessionProfileReview(request.catalog, request.row, parsed, fleet)
        } catch (failure: Exception) {
            if (failure is CancellationException) throw failure
            error = failure.message ?: context.getString(R.string.work_panel_profile_source_unverified)
        } finally {
            savedRequest = null
        }
    }

    val busy = !state.canSetUp || state.stopping || pendingImport != null ||
        selectedFile != null || savedRequest != null || review != null || forget != null
    for (worker in workers) {
        FleetPublicDetails(worker.lines())
        if (!worker.revoked) {
            TextButton(
                enabled = !busy && worker.adoptedGeneration != null,
                onClick = {
                    error = null
                    pendingImport = WorkerImport(catalog, worker)
                    picker.launch(arrayOf("application/json", "text/plain", "application/octet-stream"))
                },
            ) { Text(stringResource(R.string.work_panel_profile_import)) }
        }
    }
    if (catalog.rows.isNotEmpty()) {
        Text(stringResource(R.string.work_panel_profile_saved_heading), style = MaterialTheme.typography.titleMedium)
        for (row in catalog.rows) {
            val profile = profiles[row]
            val label = profile?.let { serverProfileLabel(it.label) } ?: stringResource(R.string.work_panel_profile_saved_fallback)
            val selected = row.id == catalog.activeId
            Text(if (selected) stringResource(R.string.work_panel_profile_selected, label) else label)
            (row.worker?.node ?: profile?.serverNodeId)?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
            hubLabel(row, profile)?.let {
                Text(it, style = MaterialTheme.typography.bodySmall)
            }
            TextButton(enabled = !busy && profile != null, onClick = {
                error = null
                savedRequest = SavedReviewRequest(catalog, row)
            }) { Text(stringResource(R.string.work_panel_profile_review_connect)) }
            TextButton(enabled = !busy && row in profiles, onClick = { forget = SavedReviewRequest(catalog, row) }) {
                Text(stringResource(R.string.work_panel_profile_forget_saved))
            }
        }
    }
    (error ?: state.setupError)?.let { Text(it, color = MaterialTheme.colorScheme.error) }

    forget?.let { request ->
        val selected = request.row.id == request.catalog.activeId
        val profile = profiles[request.row]
        val hub = hubReview(request.row, profile)
        val message = if (selected) stringResource(R.string.work_panel_profile_forget_selected_message)
        else stringResource(R.string.work_panel_profile_forget_message)
        val remove = {
            forget = null
            connection.forgetSessionProfile(request.catalog, request.row)
        }
        if (hub != null) {
            FleetReviewDialog(
                stringResource(R.string.work_panel_profile_forget_title), listOf(listOf(message) + hub), stringResource(R.string.work_panel_profile_forget),
                onDismiss = { forget = null }, privateStatusHub = true, onConfirm = remove,
            )
        } else {
            AlertDialog(
                onDismissRequest = { forget = null },
                title = { Text(stringResource(R.string.work_panel_profile_forget_title)) },
                text = { Text(listOfNotNull(message, hubLabel(request.row, profile)).joinToString("\n")) },
                confirmButton = { TextButton(onClick = remove) { Text(stringResource(R.string.work_panel_profile_forget)) } },
                dismissButton = { TextButton(onClick = { forget = null }) { Text(stringResource(R.string.common_cancel)) } },
            )
        }
    }
    review?.let { candidate ->
        val profile = candidate.profile
        val proof = candidate.fleet?.proof
        val route = listOfNotNull(
            serverProfileLabel(profile.label), stringResource(R.string.work_panel_profile_session_node), profile.serverNodeId,
            profile.onion?.let { stringResource(R.string.work_panel_profile_session_onion, it) },
            hubLabel(candidate.row, profile),
            profile.endpoint.takeIf { it.isNotBlank() }?.let {
                if (proof != null) stringResource(R.string.work_panel_profile_direct_unused, it)
                else stringResource(R.string.work_panel_profile_direct, it)
            },
            stringResource(R.string.work_panel_profile_public_key), profile.serverPublicKeyHex,
        )
        val hub = hubReview(candidate.row, profile)
        val pages = if (proof != null) listOf(
            route,
            listOf(
                stringResource(R.string.work_panel_profile_fleet, proof.origin.fleet.toString()),
                stringResource(R.string.work_panel_profile_coordinator), proof.coordinatorNode,
                proof.coordinatorPin, proof.coordinatorOnion,
                stringResource(
                    R.string.work_panel_profile_generation,
                    proof.coordinatorGeneration.toString(), proof.membershipRevision.toString(),
                ),
                stringResource(R.string.work_panel_profile_worker_control), proof.worker.node, proof.worker.pin, proof.worker.onion,
                stringResource(
                    R.string.work_panel_profile_adopted,
                    proof.worker.adoptedGeneration.toString(), proof.workerEpoch.toString(),
                ),
                stringResource(R.string.work_panel_profile_enrollment),
            ),
        ) else listOfNotNull(route, hub)
        FleetReviewDialog(stringResource(R.string.work_panel_profile_verify_title), pages, stringResource(R.string.work_panel_profile_connect),
            onDismiss = { review = null }, privateStatusHub = hub != null, onConfirm = {
                review = null
                if (!connection.selectSessionProfile(candidate, onSelected)) {
                    error = context.getString(R.string.work_panel_profile_changed)
                }
            })
    }
}
