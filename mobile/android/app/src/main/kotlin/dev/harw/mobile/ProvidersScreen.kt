package dev.harw.mobile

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
private const val CHATGPT_DIRECT_LABEL = "ChatGPT direkt"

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

// Reordering a provider's catalog does not activate its new first model.
// Show the saved profile choice until the owner explicitly activates another.
internal data class ProviderOverview(
    val routes: List<ProviderRoute> = emptyList(),
    val activeProvider: String? = null,
    val activeModel: String? = null,
) {
    fun activeLabel(route: ProviderRoute): String? {
        if (route.id != activeProvider || activeModel.isNullOrBlank()) return null
        return if (activeModel == route.defaultModel) "Aktiv" else "Im Profil aktiv · $activeModel"
    }
}

internal enum class ProviderCredentialAction { Enter, Replace }

internal fun providerCredentialAction(hasSecret: Boolean, imported: Boolean): ProviderCredentialAction? = when {
    hasSecret -> ProviderCredentialAction.Replace
    imported -> ProviderCredentialAction.Enter
    else -> null
}

private val KIND_CHOICES = listOf(
    ProviderKind.ANTHROPIC to "Claude (Anthropic)",
    ProviderKind.OPEN_AI to "OpenAI",
    ProviderKind.DASH_SCOPE to "Qwen Cloud (DashScope)",
    ProviderKind.OPEN_ROUTER to "OpenRouter",
    ProviderKind.OPEN_AI_COMPATIBLE to "Custom (OpenAI-compatible)",
)

private fun kindLabel(kind: ProviderKind): String =
    if (kind == ProviderKind.LOCAL_GGUF) "On this device" else KIND_CHOICES.firstOrNull { it.first == kind }?.second ?: kind.name

private fun failureText(error: Exception): String =
    if (error is MobileException) error.message ?: "Der Vorgang ist fehlgeschlagen." else "Der Vorgang ist fehlgeschlagen."

private fun validationText(v: ProviderValidation): String =
    when (v.outcome) {
        ValidationOutcome.VALID -> "Schlüssel funktioniert – ${v.modelCount} Modelle"
        ValidationOutcome.DISCOVERY_UNSUPPORTED -> "Dieser Endpunkt listet keine Modelle"
        ValidationOutcome.REJECTED -> "Der Anbieter hat den Schlüssel abgelehnt (HTTP ${v.httpStatus?.toString() ?: "?"})"
        ValidationOutcome.UNREACHABLE -> "Anbieter nicht erreichbar"
        ValidationOutcome.FAILED -> "Anbieterfehler (HTTP ${v.httpStatus?.toString() ?: "?"})"
        ValidationOutcome.INVALID_ROUTE -> v.detail ?: "Ungültige Anbieter-Route"
        ValidationOutcome.NOT_CHECKED -> "Prüfung in diesem Build nicht verfügbar"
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
    var presetGroup by remember { mutableStateOf("Alle") }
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
            if (message == null) message = failureText(error)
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
                    message = failureText(error)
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
                    Icon(Icons.AutoMirrored.Outlined.ArrowBack, contentDescription = "Zurück")
                }
                Text("Provider", style = MaterialTheme.typography.titleLarge)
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
                "Wähle eine Verbindung. Cloud-Anfragen gehen an den gewählten Anbieter; lokale Modelle verarbeiten Text auf diesem Gerät.",
                style = MaterialTheme.typography.bodyMedium,
            )
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                ProviderMode.entries.filter { it != ProviderMode.Import || importCard != null }.forEach { m ->
                    FilterChip(selected = mode == m, onClick = { mode = m }, label = { Text(m.label) })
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
                Text("Noch keine Provider gespeichert.", style = MaterialTheme.typography.bodyMedium)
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
                            Text("aus Cloud importiert", style = MaterialTheme.typography.labelMedium)
                        }
                        val keyMissing = fromCloud && !route.hasSecret
                        if (keyMissing) {
                            Text("Schlüssel fehlt", color = MaterialTheme.colorScheme.error)
                        }
                        val activeLabel = overview.activeLabel(route)
                        if (activeLabel != null) {
                            Text(activeLabel, color = MaterialTheme.colorScheme.primary)
                        } else if (route.hasSecret) {
                            Text("Schlüssel gespeichert", style = MaterialTheme.typography.labelMedium)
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
                            ) { Text("Prüfen") }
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
                                    OutlinedButton(onClick = { mode = ProviderMode.ChatGpt }) { Text(CHATGPT_DIRECT_LABEL) }
                                    OutlinedButton(onClick = { mode = ProviderMode.Codex }) { Text("Codex") }
                                }
                                if (route.kind == ProviderKind.ANTHROPIC) {
                                    OutlinedButton(onClick = { mode = ProviderMode.Claude }) { Text("Claude-Login") }
                                }
                            }
                            if (route.defaultModel.isNotEmpty() && !keyMissing) {
                                OutlinedButton(
                                    enabled = !busy,
                                    onClick = {
                                        run {
                                            withContext(Dispatchers.IO) {
                                                store.activateRoute(route.id, route.defaultModel)
                                            }
                                        }
                                    },
                                ) { Text("Aktivieren") }
                            }
                            OutlinedButton(enabled = !busy, onClick = { editingModels = route }) { Text("Modelle") }
            TextButton(enabled = !busy, onClick = { pendingDelete = route }) { Text("Löschen") }
                        }
                    }
                }
            }

            HorizontalDivider()
            Text("Provider hinzufügen", style = MaterialTheme.typography.titleMedium)
            OutlinedTextField(
                value = presetQuery,
                onValueChange = { presetQuery = it },
                label = { Text("Anbieter oder Plattform suchen") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                PROVIDER_GROUPS.forEach { g ->
                    FilterChip(selected = presetGroup == g, onClick = { presetGroup = g }, label = { Text(g) })
                }
            }
            val presets = searchPresets(presetQuery, presetGroup)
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
                        label = { Text(p.label) },
                    )
                }
            }
            if (presets.isEmpty()) Text("Keine passende Vorlage.", style = MaterialTheme.typography.bodySmall)
            val chosen = presetId?.let(::presetById)
            chosen?.let { p ->
                Text(p.description, style = MaterialTheme.typography.bodySmall)
                Text(p.endpointHint, style = MaterialTheme.typography.bodySmall)
                Text(p.modelHint, style = MaterialTheme.typography.bodySmall)
                p.blocker?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            }
            Text("Protokollfamilie", style = MaterialTheme.typography.labelMedium)
            FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                KIND_CHOICES.forEach { (k, label) ->
                    FilterChip(
                        selected = kind == k,
                        enabled = !busy,
                        onClick = {
                            kind = k
                            val d = providerDefaults(k)
                            baseUrl = d.baseUrl
                            model = d.suggestedModel
                        },
                        label = { Text(label) },
                    )
                }
            }
            OutlinedTextField(
                value = id,
                onValueChange = { id = it },
                label = { Text("Id (Kleinbuchstaben, Ziffern, Bindestriche)") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = baseUrl,
                onValueChange = { baseUrl = it },
                label = { Text("Basis-URL des API-Endpunkts") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = model,
                onValueChange = { model = it },
                label = { Text("Modell-ID oder Deployment-Name") },
                singleLine = true,
                modifier = Modifier.fillMaxWidth(),
            )
            OutlinedTextField(
                value = key,
                onValueChange = { key = it },
                label = { Text(chosen?.credentialLabel ?: if (defaults.secretRequired) "API-Schlüssel" else "API-Schlüssel (optional)") },
                singleLine = true,
                visualTransformation = PasswordVisualTransformation(),
                keyboardOptions = KeyboardOptions(
                    keyboardType = KeyboardType.Password,
                    autoCorrectEnabled = false,
                ),
                modifier = Modifier.fillMaxWidth(),
            )
            Button(
                enabled = !busy && id.isNotBlank() && chosen?.blocker == null,
                onClick = {
                    val problem = chosen?.let { validatePreset(it, baseUrl, model) }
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
                            val v = withContext(Dispatchers.IO) { store.saveRoute(newRoute, bytes) }
                            result = RouteValidation(newRoute, v, ProviderValidationAction.Save)
                        } finally {
                            bytes.fill(0)
                        }
                    }
                    }
                },
            ) { Text("Prüfen und speichern") }

            result?.let { validation ->
                val (route, v) = validation
                Surface(
                    tonalElevation = 2.dp,
                    shape = MaterialTheme.shapes.medium,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(friendlyProviderError(validationText(v)))
                        XaiVpnHint(v.outcome, route.baseUrl)
                        Text(
                            if (validation.persisted) "Gespeicherte Route" else "Nicht gespeichert",
                            style = MaterialTheme.typography.labelMedium,
                        )
                        val models = validation.activatableModels
                        if (models.isNotEmpty()) {
                            Text("Modell antippen, um es zu aktivieren", style = MaterialTheme.typography.labelMedium)
                            OutlinedTextField(
                                value = modelQuery,
                                onValueChange = { modelQuery = it },
                                label = { Text("Modelle suchen") },
                                singleLine = true,
                                modifier = Modifier.fillMaxWidth(),
                            )
                            val shown = models.filter { it.contains(modelQuery.trim(), ignoreCase = true) }
                            Text("${shown.size} verfügbare Modelle", style = MaterialTheme.typography.labelMedium)
                            shown.take(MAX_SHOWN_MODELS).forEach { m ->
                                TextButton(
                                    enabled = !busy,
                                    onClick = {
                                        run { withContext(Dispatchers.IO) { store.activateRoute(route.id, m) } }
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
            title = { Text("Provider löschen?") },
            text = { Text("${target.id} und den gespeicherten Schlüssel entfernen.") },
            confirmButton = {
                TextButton(onClick = {
                    pendingDelete = null
                    run(invalidateValidation = true) {
                        withContext(Dispatchers.IO) { store.deleteRoute(target.id) }
                        removeImportedRoute(context, target.id)
                    }
                }) { Text("Löschen") }
            },
            dismissButton = { TextButton(onClick = { pendingDelete = null }) { Text("Abbrechen") } },
        )
    }
}

private enum class ProviderMode(val label: String) {
    ChatGpt(CHATGPT_DIRECT_LABEL),
    Api("API"),
    Device("Auf diesem Gerät"),
    Codex("Codex"),
    Claude("Claude"),
    Import("Aus Cloud importieren"),
}

@Composable
private fun ModeInfo(mode: ProviderMode, onOpenConnection: () -> Unit, onOpenLocalModels: () -> Unit) {
    Surface(tonalElevation = 2.dp, shape = MaterialTheme.shapes.medium, modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            when (mode) {
                ProviderMode.ChatGpt -> {
                    Text(CHATGPT_DIRECT_LABEL, style = MaterialTheme.typography.titleMedium)
                    Text(
                        "Verbinde dein ChatGPT-Konto direkt mit harw. Verfügbare Modelle und Nutzung richten sich nach " +
                            "deinem verbundenen Konto und Abo. Die Anmeldung läuft über den verbundenen harw-Server " +
                            "(Karte „ChatGPT-Konto“ unter Verbindung); sie läuft nach fünf Minuten ab.",
                    )
                    Button(onClick = onOpenConnection) { Text("Verbindung öffnen") }
                }
                ProviderMode.Device -> {
                    Text("Auf diesem Gerät", style = MaterialTheme.typography.titleMedium)
                    Text(
                        "Lokale Modelle verarbeiten Text auf diesem Gerät. Lade ein GGUF-Modell herunter oder " +
                            "importiere eine Datei. Die lokale Ausführung folgt in einer späteren Version.",
                    )
                    Button(onClick = onOpenLocalModels) { Text("Lokale Modelle öffnen") }
                }
                ProviderMode.Codex, ProviderMode.Claude, ProviderMode.Import -> Unit
                ProviderMode.Api -> Unit
            }
        }
    }
}
