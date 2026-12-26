package dev.harw.mobile

import android.content.Context
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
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
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.ProviderKind
import uniffi.harw_mobile_ffi.ProviderRoute
import uniffi.harw_mobile_ffi.ProviderStore
import uniffi.harw_mobile_ffi.ProviderValidation
import uniffi.harw_mobile_ffi.ValidationOutcome
import uniffi.harw_mobile_ffi.providerDefaults

private const val MAX_SHOWN_MODELS = 50

internal enum class ProviderValidationAction { Check, Save }

internal data class RouteValidation(
    val route: ProviderRoute,
    val result: ProviderValidation,
    val action: ProviderValidationAction,
) {
    val persisted: Boolean get() = action == ProviderValidationAction.Check || result.saved
    val activatableModels: List<String> get() =
        if (persisted && result.outcome == ValidationOutcome.VALID) result.models else emptyList()
}

/** How the saved profile choice relates to a route; the screen turns this into text. */
internal sealed interface ActiveLabel {
    data object Default : ActiveLabel
    data class InProfile(val model: String) : ActiveLabel
}

// Reordering a provider's catalog does not activate its new first model.
// Show the saved profile choice until the owner explicitly activates another.
internal data class ProviderOverview(
    val routes: List<ProviderRoute> = emptyList(),
    val activeProvider: String? = null,
    val activeModel: String? = null,
) {
    fun activeLabel(route: ProviderRoute): ActiveLabel? {
        if (route.id != activeProvider || activeModel.isNullOrBlank()) return null
        return if (activeModel == route.defaultModel) ActiveLabel.Default else ActiveLabel.InProfile(activeModel)
    }
}

internal enum class ProviderCredentialAction { Enter, Replace }

internal fun providerCredentialAction(hasSecret: Boolean, imported: Boolean): ProviderCredentialAction? = when {
    hasSecret -> ProviderCredentialAction.Replace
    imported -> ProviderCredentialAction.Enter
    else -> null
}

private val KIND_CHOICES = listOf(
    ProviderKind.ANTHROPIC,
    ProviderKind.OPEN_AI,
    ProviderKind.DASH_SCOPE,
    ProviderKind.OPEN_ROUTER,
    ProviderKind.OPEN_AI_COMPATIBLE,
)

@Composable
private fun kindLabel(kind: ProviderKind): String = when (kind) {
    ProviderKind.ANTHROPIC -> "Claude (Anthropic)"
    ProviderKind.OPEN_AI -> "OpenAI"
    ProviderKind.DASH_SCOPE -> "Qwen Cloud (DashScope)"
    ProviderKind.OPEN_ROUTER -> "OpenRouter"
    ProviderKind.OPEN_AI_COMPATIBLE -> stringResource(R.string.provider_screen_kind_custom)
    ProviderKind.LOCAL_GGUF -> stringResource(R.string.provider_screen_on_device)
    else -> kind.name
}

private fun failureText(context: Context, error: Exception): String =
    (error as? MobileException)?.message ?: context.getString(R.string.provider_screen_operation_failed)

@Composable
private fun validationText(v: ProviderValidation): String =
    when (v.outcome) {
        ValidationOutcome.VALID ->
            pluralStringResource(R.plurals.provider_screen_key_works, v.modelCount.toInt(), v.modelCount.toInt())
        ValidationOutcome.DISCOVERY_UNSUPPORTED -> stringResource(R.string.provider_screen_discovery_unsupported)
        ValidationOutcome.REJECTED ->
            stringResource(R.string.provider_screen_rejected, v.httpStatus?.toString() ?: "?")
        ValidationOutcome.UNREACHABLE -> stringResource(R.string.provider_screen_unreachable)
        ValidationOutcome.FAILED -> stringResource(R.string.provider_screen_failed, v.httpStatus?.toString() ?: "?")
        ValidationOutcome.INVALID_ROUTE -> v.detail ?: stringResource(R.string.provider_screen_invalid_route)
        ValidationOutcome.NOT_CHECKED -> stringResource(R.string.provider_screen_not_checked)
    }

@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun ProvidersScreen(
    store: ProviderStore,
    onBack: () -> Unit,
    onOpenConnection: () -> Unit = {},
    onOpenLocalModels: () -> Unit = {},
    tabs: @Composable () -> Unit = {},
    importCard: (@Composable (List<ProviderRoute>, () -> Unit) -> Unit)? = null,
) {
    val context = LocalContext.current
    val scroll = rememberScrollState()
    var imported by remember { mutableStateOf(readImportedRoutes(context)) }
    var mode by rememberSaveable { mutableStateOf(ProviderMode.Api) }
    var presetQuery by remember { mutableStateOf("") }
    var presetGroup by remember { mutableStateOf(ProviderGroup.All) }
    var presetId by remember { mutableStateOf<String?>(null) }
    var modelQuery by remember { mutableStateOf("") }
    val scope = rememberCoroutineScope()
    var overview by remember { mutableStateOf(ProviderOverview()) }
    val routes = overview.routes
    var busy by remember { mutableStateOf(true) }
    var message by remember { mutableStateOf<String?>(null) }
    var result by remember { mutableStateOf<RouteValidation?>(null) }
    var pendingDelete by remember { mutableStateOf<ProviderRoute?>(null) }

    var kind by remember { mutableStateOf(ProviderKind.ANTHROPIC) }
    var id by remember { mutableStateOf("") }
    var baseUrl by remember { mutableStateOf(providerDefaults(ProviderKind.ANTHROPIC).baseUrl) }
    var model by remember { mutableStateOf(providerDefaults(ProviderKind.ANTHROPIC).suggestedModel) }
    var key by remember { mutableStateOf("") }
    var editingModels by remember { mutableStateOf<ProviderRoute?>(null) }
    val defaults = providerDefaults(kind)

    suspend fun reloadRoutes() {
        try {
            overview = withContext(Dispatchers.IO) {
                val catalog = store.routes()
                val profile = store.homeInfo()
                ProviderOverview(catalog, profile.activeProvider, profile.activeModel)
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            if (message == null) message = failureText(context, error)
        }
    }

    // Runs one store call off the main thread and reloads the route list afterwards.
    fun run(invalidateValidation: Boolean = false, block: suspend () -> Unit) {
        if (busy) return
        busy = true
        message = null
        if (invalidateValidation) result = null
        scope.launch {
            try {
                try {
                    block()
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (error: Exception) {
                    message = failureText(context, error)
                }
                reloadRoutes()
                imported = readImportedRoutes(context)
            } finally {
                busy = false
            }
        }
    }

    LaunchedEffect(Unit) {
        busy = true
        try {
            reloadRoutes()
        } finally {
            busy = false
        }
    }

    Surface(modifier = Modifier.fillMaxSize(), color = MaterialTheme.colorScheme.background) {
        Column(
            modifier = Modifier
                .fillMaxSize()
                .verticalScroll(scroll)
                .padding(16.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            Row(verticalAlignment = Alignment.CenterVertically) {
                IconButton(onClick = onBack) {
                    Icon(Icons.AutoMirrored.Outlined.ArrowBack, contentDescription = stringResource(R.string.common_back))
                }
                Text(stringResource(R.string.provider_screen_title), style = MaterialTheme.typography.titleLarge)
            }
            tabs()
            editingModels?.let { target ->
                ModelListDialog(store, target) { saved ->
                    editingModels = null
                    if (saved) run {}
                }
            }
            message?.let { Text(friendlyProviderError(it), color = MaterialTheme.colorScheme.error) }
            Text(
                stringResource(R.string.provider_screen_intro),
                style = MaterialTheme.typography.bodyMedium,
            )
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                ProviderMode.entries.filter { it != ProviderMode.Import || importCard != null }.forEach { m ->
                    FilterChip(selected = mode == m, onClick = { mode = m }, label = { Text(if (m.labelRes != 0) stringResource(m.labelRes) else m.brand) })
                }
            }
            if (mode == ProviderMode.ChatGpt) {
                ChatgptDirectCard(store)
            } else if (mode == ProviderMode.Codex) {
                CodexDirectCard(store, onOpenConnection)
            } else if (mode == ProviderMode.Claude) {
                ClaudeDirectCard(store, onOpenConnection)
            } else if (mode == ProviderMode.Import) {
                importCard?.invoke(routes) { run {} }
            } else if (mode != ProviderMode.Api) {
                ModeInfo(mode, onOpenConnection, onOpenLocalModels)
            }
            if (mode == ProviderMode.Api) {
            if (routes.isEmpty()) {
                Text(stringResource(R.string.provider_screen_none_saved), style = MaterialTheme.typography.bodyMedium)
            }
            routes.forEach { route ->
                Surface(
                    tonalElevation = 2.dp,
                    shape = MaterialTheme.shapes.medium,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(route.id, style = MaterialTheme.typography.titleMedium)
                        Text(kindLabel(route.kind), style = MaterialTheme.typography.bodySmall)
                        Text(route.baseUrl, style = MaterialTheme.typography.bodySmall)
                        if (route.defaultModel.isNotEmpty()) {
                            Text(route.defaultModel, style = MaterialTheme.typography.bodySmall)
                        }
                        val fromCloud = route.id in imported
                        if (fromCloud) {
                            Text(stringResource(R.string.provider_screen_imported_from_cloud), style = MaterialTheme.typography.labelMedium)
                        }
                        val keyMissing = fromCloud && !route.hasSecret
                        if (keyMissing) {
                            Text(stringResource(R.string.provider_screen_key_missing), color = MaterialTheme.colorScheme.error)
                        }
                        val activeLabel = when (val label = overview.activeLabel(route)) {
                            ActiveLabel.Default -> stringResource(R.string.provider_screen_active)
                            is ActiveLabel.InProfile ->
                                stringResource(R.string.provider_screen_active_in_profile, label.model)
                            null -> null
                        }
                        if (activeLabel != null) {
                            Text(activeLabel, color = MaterialTheme.colorScheme.primary)
                        } else if (route.hasSecret) {
                            Text(stringResource(R.string.provider_screen_key_saved), style = MaterialTheme.typography.labelMedium)
                        }
                        FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                            OutlinedButton(
                                enabled = !busy,
                                onClick = {
                                    run(invalidateValidation = true) {
                                        val v = withContext(Dispatchers.IO) { store.validateRoute(route.id) }
                                        result = RouteValidation(route, v, ProviderValidationAction.Check)
                                    }
                                },
                            ) { Text(stringResource(R.string.provider_screen_check)) }
                            providerCredentialAction(route.hasSecret, fromCloud)?.let { action ->
                                OutlinedButton(
                                    enabled = !busy,
                                    onClick = {
                                        kind = route.kind
                                        id = route.id
                                        baseUrl = route.baseUrl
                                        model = route.defaultModel
                                        key = ""
                                        presetId = null
                                        scope.launch { scroll.animateScrollTo(scroll.maxValue) }
                                    },
                                ) {
                                    Text(stringResource(when (action) {
                                        ProviderCredentialAction.Enter -> R.string.provider_key_enter
                                        ProviderCredentialAction.Replace -> R.string.provider_key_replace
                                    }))
                                }
                            }
                            if (keyMissing) {
                                if (route.kind == ProviderKind.OPEN_AI) {
                                    OutlinedButton(onClick = { mode = ProviderMode.ChatGpt }) { Text(stringResource(R.string.provider_screen_chatgpt_direct)) }
                                    OutlinedButton(onClick = { mode = ProviderMode.Codex }) { Text("Codex") }
                                }
                                if (route.kind == ProviderKind.ANTHROPIC) {
                                    OutlinedButton(onClick = { mode = ProviderMode.Claude }) { Text(stringResource(R.string.provider_screen_claude_login)) }
                                }
                            }
                            if (route.defaultModel.isNotEmpty() && !keyMissing) {
                                OutlinedButton(
                                    enabled = !busy,
                                    onClick = {
                                        run {
                                            withContext(Dispatchers.IO) {
                                                store.activateDeviceRoute(route.id, route.defaultModel)
                                            }
                                        }
                                    },
                                ) { Text(stringResource(R.string.provider_screen_activate)) }
                            }
                            OutlinedButton(enabled = !busy, onClick = { editingModels = route }) { Text(stringResource(R.string.provider_screen_models)) }
            TextButton(enabled = !busy, onClick = { pendingDelete = route }) { Text(stringResource(R.string.provider_screen_delete)) }
                        }
                    }
                }
            }

            HorizontalDivider()
            Text(stringResource(R.string.provider_screen_add), style = MaterialTheme.typography.titleMedium)
            OutlinedTextField(
                value = presetQuery,
                onValueChange = { presetQuery = it },
                label = { Text(stringResource(R.string.provider_screen_search_preset)) },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                PROVIDER_GROUPS.forEach { g ->
                    FilterChip(selected = presetGroup == g, onClick = { presetGroup = g }, label = { Text(stringResource(g.label)) })
                }
            }
            val presets = searchPresets(context, presetQuery, presetGroup)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                presets.forEach { p ->
                    FilterChip(
                        selected = presetId == p.id,
                        enabled = !busy,
                        onClick = {
                            presetId = p.id
                            p.kind?.let { kind = it }
                            baseUrl = p.endpoint
                            model = p.model
                            if (id.isBlank() && !p.id.startsWith("custom-")) id = p.id
                        },
                        label = { Text(p.displayLabel(context)) },
                    )
                }
            }
            if (presets.isEmpty()) Text(stringResource(R.string.provider_screen_no_preset), style = MaterialTheme.typography.bodySmall)
            val chosen = presetId?.let(::presetById)
            chosen?.let { p ->
                Text(stringResource(p.description), style = MaterialTheme.typography.bodySmall)
                Text(stringResource(p.endpointHint), style = MaterialTheme.typography.bodySmall)
                Text(stringResource(p.modelHint), style = MaterialTheme.typography.bodySmall)
                p.blocker(context)?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            }
            Text(stringResource(R.string.provider_screen_protocol_family), style = MaterialTheme.typography.labelMedium)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                KIND_CHOICES.forEach { k ->
                    FilterChip(
                        selected = kind == k,
                        enabled = !busy,
                        onClick = {
                            kind = k
                            val d = providerDefaults(k)
                            baseUrl = d.baseUrl
                            model = d.suggestedModel
                        },
                        label = { Text(kindLabel(k)) },
                    )
                }
            }
            OutlinedTextField(
                value = id,
                onValueChange = { id = it },
                label = { Text(stringResource(R.string.provider_screen_field_id)) },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = baseUrl,
                onValueChange = { baseUrl = it },
                label = { Text(stringResource(R.string.provider_screen_field_base_url)) },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = model,
                onValueChange = { model = it },
                label = { Text(stringResource(R.string.provider_screen_field_model)) },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = key,
                onValueChange = { key = it },
                label = {
                    Text(stringResource(chosen?.credentialLabel ?: if (defaults.secretRequired) {
                        R.string.provider_screen_api_key
                    } else {
                        R.string.provider_screen_api_key_optional
                    }))
                },
                singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                keyboardOptions = KeyboardOptions(
                    keyboardType = KeyboardType.Password,
                    autoCorrectEnabled = false,
                ),
                modifier = Modifier.fillMaxWidth(),
            )
            Button(
                enabled = !busy && id.isNotBlank() && chosen?.blocked != true,
                onClick = {
                    val problem = chosen?.let { validatePreset(context, it, baseUrl, model) }
                    if (problem != null) {
                        message = problem
                    } else {
                    val bytes = key.toByteArray(Charsets.UTF_8)
                    key = ""
                    val newRoute = ProviderRoute(
                        id = id.trim(),
                        kind = kind,
                        baseUrl = baseUrl.trim(),
                        defaultModel = model.trim(),
                        hasSecret = false,
                        active = false,
                    )
                    run(invalidateValidation = true) {
                        try {
                            val v = withContext(Dispatchers.IO) {
                                store.saveRoute(newRoute, bytes).also { if (it.saved) notifyRoomModelChange() }
                            }
                            result = RouteValidation(newRoute, v, ProviderValidationAction.Save)
                        } finally {
                            bytes.fill(0)
                        }
                    }
                    }
                },
            ) { Text(stringResource(R.string.provider_screen_check_and_save)) }

            result?.let { validation ->
                val (route, v) = validation
                Surface(
                    tonalElevation = 2.dp,
                    shape = MaterialTheme.shapes.medium,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(friendlyProviderError(validationText(v)))
                        XaiVpnHint(v.outcome, route)
                        Text(
                            stringResource(if (validation.persisted) {
                                R.string.provider_screen_saved_route
                            } else {
                                R.string.provider_screen_not_saved
                            }),
                            style = MaterialTheme.typography.labelMedium,
                        )
                        val models = validation.activatableModels
                        if (models.isNotEmpty()) {
                            Text(stringResource(R.string.provider_screen_tap_model), style = MaterialTheme.typography.labelMedium)
                            OutlinedTextField(
                                value = modelQuery,
                                onValueChange = { modelQuery = it },
                                label = { Text(stringResource(R.string.provider_screen_search_models)) },
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )
                            val shown = models.filter { it.contains(modelQuery.trim(), ignoreCase = true) }
                            Text(
                                pluralStringResource(R.plurals.provider_screen_available_models, shown.size, shown.size),
                                style = MaterialTheme.typography.labelMedium,
                            )
                            shown.take(MAX_SHOWN_MODELS).forEach { m ->
                                TextButton(
                                    enabled = !busy,
                                    onClick = {
                                        run { withContext(Dispatchers.IO) { store.activateDeviceRoute(route.id, m) } }
                                    },
                                ) { Text(m) }
                            }
                        }
                    }
                }
            }
            } // Ende Modus API
        }
    }

    pendingDelete?.let { target ->
        AlertDialog(
            onDismissRequest = { pendingDelete = null },
            title = { Text(stringResource(R.string.provider_screen_delete_title)) },
            text = { Text(stringResource(R.string.provider_screen_delete_body, target.id)) },
            confirmButton = {
                TextButton(onClick = {
                    pendingDelete = null
                    run(invalidateValidation = true) {
                        withContext(Dispatchers.IO) {
                            store.deleteRoute(target.id)
                            notifyRoomModelChange()
                        }
                        removeImportedRoute(context, target.id)
                    }
                }) { Text(stringResource(R.string.provider_screen_delete)) }
            },
            dismissButton = { TextButton(onClick = { pendingDelete = null }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }
}

private enum class ProviderMode(val brand: String = "", @StringRes val labelRes: Int = 0) {
    ChatGpt(labelRes = R.string.provider_screen_chatgpt_direct),
    Api("API"),
    Device(labelRes = R.string.provider_screen_on_device),
    Codex("Codex"),
    Claude("Claude"),
    Import(labelRes = R.string.provider_screen_import_from_cloud),
}

@Composable
private fun ModeInfo(mode: ProviderMode, onOpenConnection: () -> Unit, onOpenLocalModels: () -> Unit) {
    Surface(tonalElevation = 2.dp, shape = MaterialTheme.shapes.medium, modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            when (mode) {
                ProviderMode.ChatGpt -> {
                    Text(stringResource(R.string.provider_screen_chatgpt_direct), style = MaterialTheme.typography.titleMedium)
                    Text(stringResource(R.string.provider_screen_chatgpt_info))
                    Button(onClick = onOpenConnection) { Text(stringResource(R.string.provider_screen_open_connection)) }
                }
                ProviderMode.Device -> {
                    Text(stringResource(R.string.provider_screen_on_device), style = MaterialTheme.typography.titleMedium)
                    Text(stringResource(R.string.provider_screen_device_info))
                    Button(onClick = onOpenLocalModels) { Text(stringResource(R.string.provider_screen_open_local_models)) }
                }
                ProviderMode.Codex, ProviderMode.Claude, ProviderMode.Import -> Unit
                ProviderMode.Api -> Unit
            }
        }
    }
}
