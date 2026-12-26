package dev.harw.mobile

import androidx.compose.foundation.Image
import androidx.compose.foundation.background
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.DisableSelection
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.Dns
import androidx.compose.material.icons.outlined.Key
import androidx.compose.material.icons.outlined.AccountCircle
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.graphics.FilterQuality
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.RoutePreference
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.TorBootstrap

internal enum class AccessEntry(val text: Int, val page: AccessPage) {
    Devices(R.string.device_access_entry_devices, AccessPage.Requests),
    Join(R.string.device_access_entry_join, AccessPage.Join),
}

/** Both ways are always visible. The flag says whether one can be used now. */
internal fun connectionAccessEntries(state: WorkspaceState): List<Pair<AccessEntry, Boolean>> = listOf(
    AccessEntry.Devices to (state.profile != null),
    AccessEntry.Join to (state.canSetUp && !state.hasConnection && !state.stopping),
)

@Composable
internal fun ConnectionScreen(
    state: WorkspaceState,
    localState: WorkspaceState,
    notificationDenied: Boolean,
    canGoBack: Boolean,
    onBack: () -> Unit,
    onImport: () -> Unit,
    onRolloverImport: () -> Unit,
    onRolloverRecovery: () -> Unit,
    onExport: () -> Unit,
    onShowEnrollmentQr: () -> Unit,
    scanning: Boolean,
    adminUrlSuggestion: String,
    onAdminSetup: (String) -> Unit,
    onScanProfile: () -> Unit,
    onConnect: () -> Unit,
    onConnectLocal: () -> Unit,
    onDisconnect: () -> Unit,
    onStopFailedCloud: (WorkspaceState) -> Unit,
    onSelectRoute: (ServerProfile, RoutePreference) -> Unit,
    onForgetSetup: () -> Unit,
    onRetryCleanup: () -> Unit,
    onCheckChatgpt: () -> Unit,
    onChatgptSignIn: (ChatgptTarget) -> Unit,
    onChatgptUnlink: (ChatgptTarget) -> Unit,
    onChatgptCancel: () -> Unit,
    onDismissPlanNotice: () -> Unit,
    onManageChatgpt: () -> Unit,
    onOpenPersonalUia: (() -> Unit)? = null,
    statusHubActions: @Composable () -> Unit = {},
    wakeControls: @Composable () -> Unit = {},
) {
    val context = LocalContext.current
    LaunchedEffect(state.canSetUp, state.hasSavedSetup) {
        // Notices of a forgotten setup have no profile left that could resolve them.
        if (state.canSetUp && !state.hasSavedSetup) {
            clearOnionRotationNotices(context)
            clearAccessMemory(context)
        }
    }
    var routeConsent by remember(state.profile) { mutableStateOf<RoutePreference?>(null) }
    val routeProfile = state.profile
    val requestedRoute = routeConsent
    if (requestedRoute != null && routeProfile != null) {
        AlertDialog(
            onDismissRequest = { routeConsent = null },
            title = { Text(stringResource(R.string.harw_route_consent_title)) },
            text = {
                Text(stringResource(
                    if (requestedRoute == RoutePreference.DIRECT) R.string.harw_route_consent_direct
                    else R.string.harw_route_consent_auto,
                    routeProfile.label,
                ))
            },
            confirmButton = {
                TextButton(
                    enabled = state.canSetUp && !state.hasConnection && !state.stopping &&
                        routeChoiceEnabled(requestedRoute, routeProfile),
                    onClick = { routeConsent = null; onSelectRoute(routeProfile, requestedRoute) },
                ) { Text(stringResource(R.string.harw_route_consent_confirm)) }
            },
            dismissButton = {
                TextButton(onClick = { routeConsent = null }) { Text(stringResource(android.R.string.cancel)) }
            },
        )
    }
    var confirmForget by rememberSaveable { mutableStateOf(false) }
    var adminDialog by rememberSaveable { mutableStateOf(false) }
    var adminUrl by rememberSaveable(adminUrlSuggestion) { mutableStateOf(adminUrlSuggestion) }
    if (adminDialog) {
        val valid = normalizeAdminUrl(adminUrl) != null
        AlertDialog(
            onDismissRequest = { adminDialog = false },
            title = { Text(stringResource(R.string.connection_setup_admin_title)) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(
                        stringResource(R.string.connection_setup_admin_body),
                        style = MaterialTheme.typography.bodyMedium,
                    )
                    OutlinedTextField(
                        value = adminUrl,
                        onValueChange = { adminUrl = it },
                        label = { Text(stringResource(R.string.connection_setup_admin_address)) },
                        placeholder = { Text("https://admin.example.com") },
                        singleLine = true,
                        isError = adminUrl.isNotBlank() && !valid,
                        modifier = Modifier.fillMaxWidth(),
                    )
                    if (adminUrlSuggestion.isBlank()) {
                        Text(
                            stringResource(R.string.connection_setup_admin_address_unknown),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
            },
            dismissButton = { TextButton(onClick = { adminDialog = false }) { Text(stringResource(android.R.string.cancel)) } },
            confirmButton = {
                Button(
                    enabled = valid,
                    onClick = {
                        adminDialog = false
                        onAdminSetup(adminUrl)
                    },
                ) { Text(stringResource(R.string.connection_setup_admin_continue)) }
            },
        )
    }
    if (confirmForget) {
        AlertDialog(
            onDismissRequest = { confirmForget = false },
            title = { Text(stringResource(R.string.connection_setup_forget_title)) },
            text = { Text(stringResource(R.string.connection_setup_forget_body)) },
            dismissButton = { TextButton(onClick = { confirmForget = false }) { Text(stringResource(android.R.string.cancel)) } },
            confirmButton = {
                Button(
                    enabled = state.canForget,
                    onClick = {
                        confirmForget = false
                        onForgetSetup()
                    },
                ) { Text(stringResource(R.string.connection_setup_forget_confirm)) }
            },
        )
    }
    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.connection_setup_title), onBack = onBack.takeIf { canGoBack }) {
            ConnectionBadge(state)
        }
        BoxWithConstraints(Modifier.fillMaxSize(), contentAlignment = Alignment.TopCenter) {
            val wide = maxWidth >= 690.dp
            Column(
                Modifier.widthIn(max = 870.dp).fillMaxWidth().verticalScroll(rememberScrollState())
                    .padding(horizontal = if (wide) 28.dp else 20.dp, vertical = 24.dp),
                verticalArrangement = Arrangement.spacedBy(16.dp),
            ) {
                if (state.profile == null && state.canSetUp) {
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        Text(stringResource(R.string.connection_setup_pair_title), style = MaterialTheme.typography.headlineMedium, fontWeight = FontWeight.SemiBold)
                        Text(
                            stringResource(R.string.connection_setup_pair_body),
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                    }
                }
                val device: @Composable () -> Unit = {
                    val node = state.deviceNodeId
                    SetupCard(Icons.Outlined.Key, stringResource(R.string.connection_setup_device_title)) {
                        Text(
                            if (node == null) stringResource(R.string.connection_setup_device_create)
                            else stringResource(R.string.connection_setup_device_key, node.take(16)),
                            style = MaterialTheme.typography.bodyMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(enabled = state.canSetUp, onClick = onShowEnrollmentQr) {
                                Text(stringResource(R.string.connection_setup_show_qr))
                            }
                            OutlinedButton(enabled = state.canSetUp, onClick = onExport) {
                                Text(stringResource(R.string.connection_setup_export))
                            }
                        }
                    }
                }
                val profile: @Composable () -> Unit = {
                    val saved = state.profile
                    SetupCard(Icons.Outlined.Dns, saved?.label?.let(::serverProfileLabel) ?: stringResource(R.string.connection_setup_server_title)) {
                        Text(
                            stringResource(R.string.harw_app_version, BuildConfig.VERSION_NAME, BuildConfig.VERSION_CODE),
                            style = MaterialTheme.typography.labelMedium,
                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                        )
                        if (saved == null) {
                            Text(
                                stringResource(R.string.connection_setup_server_import_hint),
                                style = MaterialTheme.typography.bodyMedium,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        } else {
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                if (saved.endpoint.isNotBlank()) {
                                    Text(
                                        stringResource(R.string.harw_route_direct_address, saved.endpoint),
                                        style = MaterialTheme.typography.bodyMedium,
                                        fontFamily = FontFamily.Monospace,
                                        color = MaterialTheme.colorScheme.onSurfaceVariant,
                                    )
                                }
                                saved.onion?.let { chatOnion ->
                                    StoredOnionAddress(R.string.harw_route_onion_address, chatOnion)
                                    val statusHub = saved.ownerStatusHub
                                    if (statusHub == null) {
                                        Text(
                                            stringResource(R.string.harw_route_status_hub_unconfigured),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                        if (!state.workerProfile) statusHubActions()
                                    } else {
                                        val hubStatus = if (state.ownerStatusHubVerification?.currentFor(state) == true) {
                                            R.string.harw_route_status_hub_verified
                                        } else R.string.harw_route_status_hub_unverified
                                        StoredOnionAddress(
                                            R.string.harw_route_status_hub_address,
                                            statusHub.onion,
                                            detail = stringResource(hubStatus),
                                        )
                                        Text(
                                            stringResource(ownerStatusHubInstruction(state)),
                                            style = MaterialTheme.typography.bodySmall,
                                            color = MaterialTheme.colorScheme.onSurfaceVariant,
                                        )
                                    }
                                    if (!state.workerProfile) OnionRotationStatus(state, saved)
                                }
                            }
                            Text(
                                stringResource(routeHintResource(saved, state.routePreference)),
                                style = MaterialTheme.typography.bodySmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                for ((choice, label) in ROUTE_CHOICES) {
                                    val enabled = !state.workerProfile && routeChoiceEnabled(choice, saved) &&
                                        state.canSetUp && !state.hasConnection && !state.stopping
                                    val select: () -> Unit = {
                                        if (choice != state.routePreference) {
                                            if (choice == RoutePreference.ONION) onSelectRoute(saved, choice)
                                            else routeConsent = choice
                                        }
                                    }
                                    if (state.routePreference == choice) {
                                        Button(enabled = enabled, onClick = select) { Text(stringResource(label)) }
                                    } else {
                                        OutlinedButton(enabled = enabled, onClick = select) { Text(stringResource(label)) }
                                    }
                                }
                            }
                            if (state.workerProfile && !state.profileReady) {
                                Text(stringResource(R.string.connection_setup_worker_check))
                            }
                        }
                        run {
                            val ctx = androidx.compose.ui.platform.LocalContext.current
                            var auto by remember { mutableStateOf(readAutoConnect(ctx)) }
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Text(stringResource(R.string.connection_setup_auto_connect), Modifier.weight(1f), style = MaterialTheme.typography.bodyMedium)
                                androidx.compose.material3.Switch(
                                    checked = auto,
                                    onCheckedChange = { auto = it; writeAutoConnect(ctx, it) },
                                )
                            }
                        }
                        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(
                                enabled = state.canSetUp && !state.hasConnection && !state.stopping && !scanning,
                                onClick = onScanProfile,
                            ) { Text(stringResource(R.string.connection_setup_scan_server)) }
                            OutlinedButton(
                                enabled = state.canSetUp && !state.hasConnection && !state.stopping,
                                onClick = onImport,
                            ) {
                                Icon(Icons.Outlined.Description, contentDescription = null, Modifier.size(17.dp))
                                Text(
                                    stringResource(
                                        if (saved == null) R.string.connection_setup_import_profile
                                        else R.string.connection_setup_replace_profile,
                                    ),
                                    Modifier.padding(start = 7.dp),
                                )
                            }
                            if (saved?.onion != null && state.profileReady && !state.workerProfile && !state.hasConnection && !state.stopping) {
                                OutlinedButton(enabled = state.canSetUp, onClick = onRolloverImport) {
                                    Text(stringResource(R.string.harw_onion_role_import))
                                }
                                OutlinedButton(enabled = state.canSetUp, onClick = onRolloverRecovery) {
                                    Text(stringResource(R.string.harw_onion_recovery_action))
                                }
                                OnionRecoveryActions(state, saved)
                            }
                            if (state.hasConnection || state.stopping) {
                                Button(onClick = onDisconnect, enabled = !state.stopping) { Text(stringResource(R.string.connection_setup_disconnect)) }
                            } else {
                                if (state.canStopFailedCloud()) {
                                    OutlinedButton(onClick = { onStopFailedCloud(state) }) {
                                        Text(stringResource(R.string.harw_route_stop_failed))
                                    }
                                }
                                Button(
                                    onClick = onConnect,
                                    enabled = state.canSetUp && state.profileReady && routeChoiceEnabled(state.routePreference, saved),
                                ) {
                                    Text(stringResource(when (state.phase) {
                                        ConnectionPhase.FAILED -> R.string.connection_setup_retry
                                        ConnectionPhase.REVOKED -> R.string.connection_setup_reconnect
                                        else -> R.string.connection_setup_connect
                                    }))
                                }
                            }
                        }
                    }
                }
                Button(
                    enabled = state.canSetUp && !state.hasConnection && !state.stopping,
                    onClick = { adminDialog = true },
                ) { Text(stringResource(R.string.connection_setup_admin_title)) }
                for ((entry, enabled) in connectionAccessEntries(state)) {
                    OutlinedButton(
                        enabled = enabled,
                        onClick = { context.startActivity(AccessRequestsActivity.intent(context, entry.page)) },
                    ) { Text(stringResource(entry.text)) }
                }
                wakeControls()
                val localStarting = localState.phase == ConnectionPhase.CONNECTING ||
                    localState.phase == ConnectionPhase.RECONNECTING
                OutlinedButton(
                    enabled = localState.online || (localState.canSetUp && !localState.stopping && !localStarting),
                    onClick = onConnectLocal,
                ) {
                    Text(stringResource(when {
                        localState.online -> R.string.connection_setup_local_open
                        localStarting -> R.string.connection_setup_local_starting
                        else -> R.string.connection_setup_local_start
                    }))
                }
                if (localState.phase == ConnectionPhase.FAILED) {
                    Text(
                        stringResource(R.string.connection_setup_local_failed),
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                if (onOpenPersonalUia != null) {
                    OutlinedButton(onClick = onOpenPersonalUia) {
                        Text(stringResource(R.string.personal_uia_title))
                    }
                }
                if (wide) {
                    Row(horizontalArrangement = Arrangement.spacedBy(12.dp)) {
                        Box(Modifier.weight(1f)) { device() }
                        Box(Modifier.weight(1.25f)) { profile() }
                    }
                } else {
                    device()
                    profile()
                }
                if (state.profile != null) {
                    ChatgptAccountCard(
                        state, onCheckChatgpt, onChatgptSignIn, onChatgptUnlink,
                        onChatgptCancel, onDismissPlanNotice, onManageChatgpt,
                    )
                }
                if (state.setupPending) {
                    Row(horizontalArrangement = Arrangement.spacedBy(12.dp), verticalAlignment = Alignment.CenterVertically) {
                        CircularProgressIndicator(Modifier.size(18.dp), strokeWidth = 2.dp)
                        Text(stringResource(R.string.connection_setup_pending), style = MaterialTheme.typography.bodyMedium)
                    }
                }
                state.setupNotice?.let { StatusMessage(it) }
                state.setupError?.let { StatusMessage(it, error = true) }
                torProgress(state.tor, state.phase, state.activeRoute)?.let {
                    StatusMessage(stringResource(it.text, *it.arguments.toTypedArray()))
                }
                val accessEnd = rememberAccessEnd(state)
                if (accessEnd != null) {
                    StatusMessage(stringResource(R.string.device_access_ended, accessTime(accessEnd)), error = true)
                } else state.detail?.let {
                    StatusMessage(it, error = state.phase in setOf(ConnectionPhase.FAILED, ConnectionPhase.REVOKED))
                }
                state.cleanupError?.let {
                    StatusMessage(it, error = true)
                    OutlinedButton(enabled = !state.setupPending, onClick = onRetryCleanup) {
                        Text(stringResource(
                            if (state.forgetRequired) R.string.connection_setup_retry_cleanup
                            else R.string.connection_setup_retry_check,
                        ))
                    }
                }
                if (state.canForget) {
                    OutlinedButton(onClick = { confirmForget = true }) { Text(stringResource(R.string.connection_setup_forget_action)) }
                }
                if (notificationDenied) {
                    StatusMessage(stringResource(R.string.connection_setup_notifications_off))
                }
            }
        }
    }
}

@Composable
internal fun EnrollmentQrDialog(bitmap: android.graphics.Bitmap, onClose: () -> Unit) {
    Dialog(onDismissRequest = onClose) {
        Surface(shape = RoundedCornerShape(23.dp)) {
            BoxWithConstraints(Modifier.fillMaxWidth().padding(14.dp)) {
                val imageSize = minOf(maxWidth, maxHeight - 96.dp).coerceAtLeast(72.dp)
                Column(
                    Modifier.fillMaxWidth(),
                    horizontalAlignment = Alignment.CenterHorizontally,
                    verticalArrangement = Arrangement.spacedBy(8.dp),
                ) {
                    Text(stringResource(R.string.connection_setup_qr_title), style = MaterialTheme.typography.titleMedium)
                    Image(
                        bitmap.asImageBitmap(), contentDescription = stringResource(R.string.connection_setup_qr_description),
                        modifier = Modifier.size(imageSize), filterQuality = FilterQuality.None,
                    )
                    TextButton(onClick = onClose) { Text(stringResource(R.string.connection_setup_done)) }
                }
            }
        }
    }
}

@Composable
private fun ChatgptAccountCard(
    state: WorkspaceState,
    onCheck: () -> Unit,
    onSignIn: (ChatgptTarget) -> Unit,
    onUnlink: (ChatgptTarget) -> Unit,
    onCancel: () -> Unit,
    onDismissNotice: () -> Unit,
    onManage: () -> Unit,
) {
    val profile = state.profile ?: return
    val target = remember(profile, state.generation, state.online) {
        state.generation?.takeIf { state.online }?.let { ChatgptTarget(profile, it) }
    }
    val account = state.chatgpt
    var consent by remember { mutableStateOf<ChatgptTarget?>(null) }
    var unlink by remember { mutableStateOf<ChatgptTarget?>(null) }
    LaunchedEffect(target) { if (target != null) onCheck() }

    consent?.let { selected ->
        AlertDialog(
            onDismissRequest = { consent = null },
            title = { Text(stringResource(R.string.connection_setup_chatgpt_consent_title, serverProfileLabel(selected.label))) },
            text = {
                Text(stringResource(
                    R.string.connection_setup_chatgpt_consent_body,
                    serverProfileLabel(selected.label),
                    selected.endpoint.ifBlank { selected.onion.orEmpty() },
                ))
            },
            dismissButton = { TextButton(onClick = { consent = null }) { Text(stringResource(android.R.string.cancel)) } },
            confirmButton = {
                ContinueWithChatgpt(target == selected && account.operation == null) {
                    consent = null
                    onSignIn(selected)
                }
            },
        )
    }
    unlink?.let { selected ->
        AlertDialog(
            onDismissRequest = { unlink = null },
            title = { Text(stringResource(R.string.connection_setup_chatgpt_unlink_title, serverProfileLabel(selected.label))) },
            text = { Text(stringResource(R.string.connection_setup_chatgpt_unlink_body)) },
            dismissButton = { TextButton(onClick = { unlink = null }) { Text(stringResource(android.R.string.cancel)) } },
            confirmButton = {
                Button(
                    enabled = target == selected && account.operation == null,
                    onClick = {
                        unlink = null
                        onUnlink(selected)
                    },
                ) { Text(stringResource(R.string.connection_setup_chatgpt_unlink)) }
            },
        )
    }
    if (account.showPlanNotice) {
        AlertDialog(
            onDismissRequest = onDismissNotice,
            title = { Text(stringResource(R.string.connection_setup_chatgpt_plan_title)) },
            text = {
                Text(stringResource(R.string.connection_setup_chatgpt_plan_body, serverProfileLabel(profile.label)))
            },
            confirmButton = { Button(onClick = onDismissNotice) { Text(stringResource(R.string.connection_setup_chatgpt_plan_acknowledge)) } },
        )
    }

    SetupCard(Icons.Outlined.AccountCircle, stringResource(R.string.connection_setup_chatgpt_account)) {
        val unavailable = account.unavailable
        val status = when (account.operation) {
            ChatgptOperation.Checking -> stringResource(R.string.connection_setup_chatgpt_checking, serverProfileLabel(profile.label))
            ChatgptOperation.Browser -> stringResource(R.string.connection_setup_chatgpt_browser)
            ChatgptOperation.Validating -> stringResource(R.string.connection_setup_chatgpt_validating)
            ChatgptOperation.Linking -> stringResource(R.string.connection_setup_chatgpt_linking, serverProfileLabel(profile.label))
            ChatgptOperation.Unlinking -> stringResource(R.string.connection_setup_chatgpt_unlinking, serverProfileLabel(profile.label))
            null -> when {
                target == null -> stringResource(R.string.connection_setup_chatgpt_offline, serverProfileLabel(profile.label))
                unavailable != null -> unavailable
                account.linked == true -> stringResource(R.string.connection_setup_chatgpt_linked, serverProfileLabel(profile.label))
                account.linked == false -> stringResource(R.string.connection_setup_chatgpt_not_linked, serverProfileLabel(profile.label))
                else -> stringResource(R.string.connection_setup_chatgpt_unknown, serverProfileLabel(profile.label))
            }
        }
        Text(status, style = MaterialTheme.typography.bodyMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
        account.error?.let { StatusMessage(it, error = true) }
        if (account.operation in setOf(ChatgptOperation.Browser, ChatgptOperation.Validating)) {
            OutlinedButton(onClick = onCancel) { Text(stringResource(R.string.connection_setup_chatgpt_cancel_sign_in)) }
        } else if (target != null && account.operation == null) {
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                if (account.canStartSignIn()) {
                    ContinueWithChatgpt { consent = target }
                } else if (account.linked == true) {
                    OutlinedButton(onClick = { unlink = target }) { Text(stringResource(R.string.connection_setup_chatgpt_unlink)) }
                    TextButton(onClick = onManage) { Text(stringResource(R.string.connection_setup_chatgpt_manage_usage)) }
                }
                if (account.linked != false || account.error != null || unavailable != null) {
                    TextButton(onClick = onCheck) { Text(stringResource(R.string.connection_setup_chatgpt_check_account)) }
                }
            }
        }
    }
}

@Composable
private fun ContinueWithChatgpt(enabled: Boolean = true, onClick: () -> Unit) {
    val colors = MaterialTheme.colorScheme
    Button(
        onClick = onClick,
        enabled = enabled,
        colors = ButtonDefaults.buttonColors(containerColor = colors.onSurface, contentColor = colors.surface),
    ) {
        Text(stringResource(R.string.connection_setup_chatgpt_continue))
    }
}

@Composable
internal fun HarwHeader(
    title: String,
    onBack: (() -> Unit)? = null,
    subtitle: String? = null,
    actions: @Composable RowScope.() -> Unit,
) {
    HarwTitleBar(
        modifier = Modifier.padding(start = if (onBack == null) pageInset else 4.dp, end = pageInset),
        leading = {
            if (onBack != null) {
                IconButton(onClick = onBack) {
                    Icon(Icons.AutoMirrored.Outlined.ArrowBack, stringResource(R.string.connection_setup_back))
                }
            } else {
                Surface(shape = RoundedCornerShape(11.dp), color = MaterialTheme.colorScheme.surfaceContainerHigh) {
                    Image(painterResource(R.drawable.harw_mark), contentDescription = null, Modifier.padding(6.dp).size(27.dp))
                }
            }
        },
        title = {
            Column {
                Text(title, style = MaterialTheme.typography.titleMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
                if (!subtitle.isNullOrBlank()) {
                    Text(
                        subtitle, style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant,
                        maxLines = 1, overflow = TextOverflow.Ellipsis,
                    )
                }
            }
        },
        actions = actions,
    )
}

/** Shared, non-modal header for the Local, Cloud and DoD workspace tabs. */
@Composable
internal fun HarwWorkspaceHeader(title: String, actions: @Composable RowScope.() -> Unit) {
    val colors = MaterialTheme.colorScheme
    HarwTitleBar(
        modifier = Modifier.padding(horizontal = pageInset),
        leading = {
            Surface(shape = RoundedCornerShape(13.dp), color = colors.surfaceContainerHigh) {
                Image(painterResource(R.drawable.harw_mark), contentDescription = null, Modifier.padding(7.dp).size(27.dp))
            }
        },
        title = {
            Column {
                Text("harw", style = MaterialTheme.typography.titleLarge, fontWeight = FontWeight.Bold,
                    maxLines = 1, overflow = TextOverflow.Ellipsis)
                Text(title, style = MaterialTheme.typography.labelMedium, color = colors.onSurfaceVariant,
                    maxLines = 1, overflow = TextOverflow.Ellipsis)
            }
        },
        actions = actions,
    )
}

@Composable
internal fun ConnectionBadge(state: WorkspaceState) {
    val label = connectionBadgeLabels(state.phase, state.stopping, state.activeRoute)
        .map { stringResource(it) }
        .joinToString(" · ")
    val colors = MaterialTheme.colorScheme
    val (background, foreground) = when {
        state.online -> colors.tertiaryContainer to colors.onTertiaryContainer
        state.phase in setOf(ConnectionPhase.FAILED, ConnectionPhase.REVOKED) -> colors.errorContainer to colors.onErrorContainer
        else -> colors.secondaryContainer to colors.onSecondaryContainer
    }
    Surface(shape = CircleShape, color = background, contentColor = foreground) {
        Row(
            Modifier.padding(horizontal = 10.dp, vertical = 5.dp),
            horizontalArrangement = Arrangement.spacedBy(6.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Box(Modifier.size(6.dp).background(foreground, CircleShape))
            Text(label, style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
    }
}

/** The chat header identifies the established host transport, not the model provider or chosen route. */
@Composable
internal fun ChatRouteBadge(state: WorkspaceState) {
    if (state.local || !state.online || state.stopping) return
    val label = when (state.activeRoute) {
        ConnectionRoute.ONION -> stringResource(R.string.connection_setup_badge_route_onion)
        ConnectionRoute.DIRECT -> stringResource(R.string.directory_cloud)
        else -> return
    }
    val colors = MaterialTheme.colorScheme
    Surface(shape = CircleShape, color = colors.tertiaryContainer, contentColor = colors.onTertiaryContainer) {
        Text(
            label,
            modifier = Modifier.padding(horizontal = 10.dp, vertical = 5.dp),
            style = MaterialTheme.typography.labelMedium,
            maxLines = 1,
        )
    }
}

@Composable
internal fun StatusMessage(text: String, modifier: Modifier = Modifier, error: Boolean = false) {
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier.fillMaxWidth(),
        shape = RoundedCornerShape(12.dp),
        color = if (error) colors.errorContainer else colors.surfaceContainer,
        contentColor = if (error) colors.onErrorContainer else colors.onSurfaceVariant,
    ) {
        Text(text, Modifier.padding(horizontal = 12.dp, vertical = 9.dp), style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun SetupCard(icon: ImageVector, title: String, content: @Composable () -> Unit) {
    Surface(
        Modifier.fillMaxWidth(), shape = RoundedCornerShape(22.dp),
        color = MaterialTheme.colorScheme.surfaceContainerLowest,
        border = androidx.compose.foundation.BorderStroke(1.dp, MaterialTheme.colorScheme.outlineVariant),
    ) {
        Column(Modifier.padding(18.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
            Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(9.dp)) {
                Icon(icon, contentDescription = null, tint = MaterialTheme.colorScheme.primary, modifier = Modifier.size(21.dp))
                Text(title, style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold)
            }
            content()
        }
    }
}

@Composable
private fun StoredOnionAddress(label: Int, address: String, detail: String? = null) {
    Column {
        Text(stringResource(label), style = MaterialTheme.typography.labelLarge)
        DisableSelection {
            Text(
                address,
                style = MaterialTheme.typography.bodyMedium,
                fontFamily = FontFamily.Monospace,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        if (detail != null) {
            Text(detail, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}

/** Local rotation state of the saved chat address. Reading it never dials. */
@Composable
private fun OnionRotationStatus(state: WorkspaceState, profile: ServerProfile) {
    val app = LocalContext.current.applicationContext as? HarwApplication ?: return
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var rotation by remember(profile) { mutableStateOf<OnionRotation?>(null) }
    var checked by remember(profile) { mutableStateOf(false) }
    // The keys also cover the end of an import, a recovery and a connection attempt.
    LaunchedEffect(lifecycle, profile, state.canSetUp, state.profileReady, state.phase, state.stopping) {
        if (!state.canSetUp || !state.profileReady || state.stopping || state.phase == ConnectionPhase.CONNECTING) {
            return@LaunchedEffect
        }
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            val found = readOnionRotation(app, profile)
            rotation = found
            checked = true
            if (found != null) updateOnionRotationNotice(app, found)
        }
    }
    val found = rotation
    val problem = found?.phase == OnionRotationPhase.Expired || found?.phase == OnionRotationPhase.RecoveryNeeded
    Column {
        Text(stringResource(R.string.harw_onion_rotation_title), style = MaterialTheme.typography.labelLarge)
        if (found != null && found.phase != OnionRotationPhase.NotManaged) {
            val generation = found.generation
            Text(
                if (generation == null) stringResource(R.string.harw_onion_rotation_generation_unknown)
                else stringResource(R.string.harw_onion_rotation_generation, generation.toString()),
                style = MaterialTheme.typography.bodyMedium,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
        Text(
            stringResource(when (found?.phase) {
                null -> if (checked) R.string.harw_onion_rotation_unknown else R.string.harw_onion_rotation_checking
                OnionRotationPhase.NotManaged -> R.string.harw_onion_rotation_unmanaged
                OnionRotationPhase.Current -> R.string.harw_onion_rotation_current
                OnionRotationPhase.Pending -> R.string.harw_onion_rotation_pending
                OnionRotationPhase.Expired -> R.string.harw_onion_rotation_expired
                OnionRotationPhase.Committed -> R.string.harw_onion_rotation_committed
                OnionRotationPhase.RecoveryNeeded -> R.string.harw_onion_rotation_recovery
            }),
            style = MaterialTheme.typography.bodySmall,
            color = if (problem) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

private val ROUTE_CHOICES = listOf(
    RoutePreference.ONION to R.string.harw_route_onion,
    RoutePreference.DIRECT to R.string.harw_route_direct,
    RoutePreference.AUTO to R.string.harw_route_auto,
)

internal fun ownerStatusHubInstruction(state: WorkspaceState): Int =
    if (!state.local && state.online && state.activeRoute == ConnectionRoute.ONION) {
        R.string.harw_route_status_hub_check_chat
    } else {
        R.string.harw_route_status_hub_needs_onion
    }

internal fun routeHintResource(profile: ServerProfile, preference: RoutePreference): Int = when {
    profile.endpoint.isBlank() -> R.string.harw_route_hint_onion_only
    profile.onion.isNullOrBlank() && preference != RoutePreference.DIRECT -> R.string.harw_route_hint_no_onion
    preference == RoutePreference.AUTO -> R.string.harw_route_hint_auto
    preference == RoutePreference.DIRECT -> R.string.harw_route_hint_direct
    else -> R.string.harw_route_hint_onion
}

/** Available routes in order. Only normalized profiles from the native parser reach the screen. */
internal fun profileRoutes(profile: ServerProfile?): List<ConnectionRoute> = buildList {
    if (routeChoiceEnabled(RoutePreference.ONION, profile)) add(ConnectionRoute.ONION)
    if (routeChoiceEnabled(RoutePreference.DIRECT, profile)) add(ConnectionRoute.DIRECT)
}

/** Badge label resources for the connection phase, with the active route while a link is being made or live. */
internal fun connectionBadgeLabels(phase: ConnectionPhase, stopping: Boolean, route: ConnectionRoute?): List<Int> {
    if (stopping) return listOf(R.string.connection_setup_badge_stopping)
    val base = when (phase) {
        ConnectionPhase.DISCONNECTED -> R.string.connection_setup_badge_disconnected
        ConnectionPhase.CONNECTING -> R.string.connection_setup_badge_connecting
        ConnectionPhase.CONNECTED -> R.string.connection_setup_badge_connected
        ConnectionPhase.RECONNECTING -> R.string.connection_setup_badge_reconnecting
        ConnectionPhase.FAILED -> R.string.connection_setup_badge_failed
        ConnectionPhase.REVOKED -> R.string.connection_setup_badge_revoked
    }
    val routed = phase == ConnectionPhase.CONNECTING || phase == ConnectionPhase.CONNECTED ||
        phase == ConnectionPhase.RECONNECTING
    if (!routed || route == null) return listOf(base)
    return listOf(
        base,
        when (route) {
            ConnectionRoute.ONION -> R.string.connection_setup_badge_route_onion
            ConnectionRoute.DIRECT -> R.string.connection_setup_badge_route_direct
        },
    )
}

/** A Tor bootstrap status line: a string resource and its format arguments. */
internal data class TorProgress(val text: Int, val arguments: List<Any> = emptyList())

/** Tor bootstrap status, or null when there is nothing to show. */
internal fun torProgress(tor: TorBootstrap?, phase: ConnectionPhase, route: ConnectionRoute?): TorProgress? {
    if (tor == null) return null
    tor.blocked?.let { return TorProgress(R.string.connection_setup_tor_blocked, listOf(it)) }
    if (!tor.ready) {
        return TorProgress(R.string.connection_setup_tor_starting, listOf(tor.percent.toInt(), tor.summary))
    }
    val dialing = phase == ConnectionPhase.CONNECTING || phase == ConnectionPhase.RECONNECTING
    return if (route == ConnectionRoute.ONION && dialing) TorProgress(R.string.connection_setup_tor_ready) else null
}
