package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.text.input.PasswordVisualTransformation
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.*

private data class AppProviderSnapshot(
    val routes: List<ProviderRoute>,
    val catalogue: List<AppModelProvider>,
    val assignments: Map<AppFunction, AppModelAssignment>,
)

private suspend fun <T> providerOperation(context: Context, operation: (ProviderStore) -> T): T =
    withContext(Dispatchers.IO) {
        ProviderStore(context.filesDir.absolutePath, AndroidPlatformKeystore(context)).use(operation)
    }

private fun ProviderStore.snapshot() = AppProviderSnapshot(
    routes(), appModelCatalog(),
    AppFunction.entries.associateWith { appModelAssignment(it) },
)

private fun AppFunction.label() = when (this) {
    AppFunction.CHAT -> "Chat"
    AppFunction.TRANSLATION -> "Übersetzung"
    AppFunction.TERMINOLOGY -> "Begriffe und Namen"
    AppFunction.CONTINUITY -> "Zusammenhänge"
    AppFunction.VERIFICATION -> "Überprüfung"
}

private fun ProviderKind.label() = when (this) {
    ProviderKind.ANTHROPIC -> "Anthropic"
    ProviderKind.OPEN_AI -> "OpenAI"
    ProviderKind.OPEN_AI_COMPATIBLE -> "OpenAI-kompatibel"
    ProviderKind.DASH_SCOPE -> "DashScope"
    ProviderKind.OPEN_ROUTER -> "OpenRouter"
    ProviderKind.LOCAL_GGUF -> "Lokales GGUF"
}

private fun AppModelChoice.label() = when (this) {
    AppModelChoice.Disabled -> "Aus"
    AppModelChoice.HostDefault -> "Harwness-Standard"
    AppModelChoice.Uia -> "UIA"
    is AppModelChoice.Exact -> "$provider / $model"
}

/**
 * Shared Android presentation for the native provider store. Embedding apps
 * supply the surrounding screen/theme and never maintain a second model catalogue.
 * Configuring a choice does not grant remote access or establish inference.
 */
@Composable
fun HarwAppProviderSettings(modifier: Modifier = Modifier) {
    val context = LocalContext.current.applicationContext
    val scope = rememberCoroutineScope()
    var snapshot by remember { mutableStateOf<AppProviderSnapshot?>(null) }
    var busy by remember { mutableStateOf(false) }
    var notice by remember { mutableStateOf<String?>(null) }
    var editing by remember { mutableStateOf(false) }
    var selectedRoute by remember { mutableStateOf<ProviderRoute?>(null) }
    var editingRole by remember { mutableStateOf<AppFunction?>(null) }
    var deleting by remember { mutableStateOf<ProviderRoute?>(null) }

    fun perform(cleanup: () -> Unit = {}, operation: (ProviderStore) -> String?) {
        if (busy) { cleanup(); return }
        busy = true
        notice = null
        scope.launch(start = CoroutineStart.UNDISPATCHED) {
            try {
                val (message, state) = providerOperation(context) { store ->
                    operation(store) to store.snapshot()
                }
                snapshot = state
                notice = message
            } catch (e: CancellationException) {
                throw e
            } catch (_: Exception) {
                notice = "Harwness konnte den Vorgang nicht abschließen. Aktualisiere die Einstellungen."
                // Do not display exception bodies; they can contain endpoint details.
            } finally { cleanup(); busy = false }
        }
    }

    LaunchedEffect(context) { perform { null } }
    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(12.dp)) {
        Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.SpaceBetween) {
            Text("Anbieter", style = MaterialTheme.typography.titleLarge)
            TextButton(onClick = { selectedRoute = null; editing = true }, enabled = !busy) {
                Text("+ Hinzufügen")
            }
        }
        if (busy) LinearProgressIndicator(Modifier.fillMaxWidth())
        notice?.let { Text(it, color = MaterialTheme.colorScheme.onSurfaceVariant) }
        val state = snapshot
        if (state == null) {
            OutlinedButton(onClick = { perform { null } }, enabled = !busy) { Text("Neu laden") }
        } else {
            if (state.routes.isEmpty()) Text("Noch keine lokalen Anbieter eingerichtet.")
            state.routes.filter { it.kind != ProviderKind.LOCAL_GGUF }.forEach { route ->
                val models = state.catalogue.firstOrNull { it.provider == route.id }
                Card(Modifier.fillMaxWidth()) {
                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(route.id, style = MaterialTheme.typography.titleMedium)
                        Text("${route.kind.label()} · ${models?.models?.size ?: 0} Modelle" +
                            if (models?.enabled == false) " · deaktiviert" else "")
                        Text(if (route.hasSecret) "Schlüssel im Gerätespeicher" else "Kein API-Schlüssel",
                            style = MaterialTheme.typography.bodySmall)
                        Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                            TextButton(enabled = !busy, onClick = {
                                perform { store ->
                                    val result = store.refreshRouteCatalog(route.id)
                                    if (result.saved) "Modellliste aktualisiert."
                                    else "Modellliste konnte nicht aktualisiert werden: ${result.outcome.name}."
                                }
                            }) { Text("Modelle laden") }
                            TextButton(enabled = !busy, onClick = {
                                selectedRoute = route; editing = true
                            }) { Text("Ändern") }
                            TextButton(enabled = !busy, onClick = { deleting = route }) { Text("Entfernen") }
                        }
                    }
                }
            }
            HorizontalDivider()
            Text("Modell je Funktion", style = MaterialTheme.typography.titleLarge)
            AppFunction.entries.forEach { role ->
                val assignment = state.assignments.getValue(role)
                OutlinedButton(
                    modifier = Modifier.fillMaxWidth(), enabled = !busy,
                    onClick = { editingRole = role },
                ) {
                    Column(Modifier.weight(1f)) {
                        Text(role.label(), style = MaterialTheme.typography.labelLarge)
                        Text(assignment.selection.label(), maxLines = 1, overflow = TextOverflow.Ellipsis)
                        if (assignment.unavailable) Text("Nicht verfügbar", color = MaterialTheme.colorScheme.error)
                    }
                }
            }
            Text("Lokale Modellkonfiguration. Remote-Zugang und Ausführung benötigen eine eigene Harwness-Verbindung.",
                style = MaterialTheme.typography.bodySmall)
        }
    }
    if (editing) ProviderEditor(selectedRoute, { editing = false }) { route, secret ->
        val creating = selectedRoute == null
        editing = false
        perform(cleanup = { secret.fill(0) }) { store ->
            try {
                if (creating && store.routes().any { it.id == route.id }) return@perform "Dieser Anbietername ist bereits vergeben."
                val result = store.saveRoute(route, secret)
                if (result.saved) "Anbieter gespeichert · ${result.modelCount} Modelle gefunden."
                else "Anbieter nicht gespeichert: ${result.outcome.name}."
            } finally { secret.fill(0) }
        }
    }
    deleting?.let { route ->
        AlertDialog(onDismissRequest = { deleting = null },
            title = { Text("Anbieter entfernen?") },
            text = { Text("${route.id} und dessen Schlüssel werden entfernt. Betroffene Modellzuordnungen bleiben ohne Ersatz.") },
            confirmButton = { TextButton(onClick = {
                deleting = null; perform { it.deleteRoute(route.id); "Anbieter entfernt." }
            }) { Text("Entfernen") } },
            dismissButton = { TextButton(onClick = { deleting = null }) { Text("Abbrechen") } })
    }
    editingRole?.let { role ->
        val catalogue = snapshot?.catalogue.orEmpty()
        ModelChooser(role, catalogue, { editingRole = null }) { choice ->
            editingRole = null
            perform { it.setAppModelAssignment(role, choice); "Modellzuordnung gespeichert." }
        }
    }
}

@Composable
private fun ProviderEditor(original: ProviderRoute?, dismiss: () -> Unit,
                           save: (ProviderRoute, ByteArray) -> Unit) {
    var kind by remember { mutableStateOf(original?.kind ?: ProviderKind.OPEN_AI) }
    var id by remember { mutableStateOf(original?.id.orEmpty()) }
    var endpoint by remember { mutableStateOf(original?.baseUrl ?: providerDefaults(kind).baseUrl) }
    var model by remember { mutableStateOf(original?.defaultModel.orEmpty()) }
    var key by remember { mutableStateOf("") }
    var selectingKind by remember { mutableStateOf(false) }
    AlertDialog(
        onDismissRequest = { key = ""; dismiss() },
        title = { Text(if (original == null) "Neuer Anbieter" else "Anbieter ändern") },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedButton(onClick = { selectingKind = !selectingKind }, enabled = original == null) {
                    Text(kind.label())
                }
                DropdownMenu(expanded = selectingKind, onDismissRequest = { selectingKind = false }) {
                    ProviderKind.entries.filter { it != ProviderKind.LOCAL_GGUF }.forEach { choice ->
                        DropdownMenuItem(text = { Text(choice.label()) }, onClick = {
                            kind = choice; endpoint = providerDefaults(choice).baseUrl
                            model = providerDefaults(choice).suggestedModel; selectingKind = false
                        })
                    }
                }
                OutlinedTextField(id, { id = it }, singleLine = true, enabled = original == null,
                    label = { Text("Name (a-z, Zahlen, -)") })
                OutlinedTextField(endpoint, { endpoint = it }, singleLine = true, label = { Text("API-Adresse") })
                OutlinedTextField(model, { model = it }, singleLine = true, label = { Text("Standardmodell (optional)") })
                OutlinedTextField(key, { key = it }, singleLine = true,
                    visualTransformation = PasswordVisualTransformation(),
                    label = { Text(if (original?.hasSecret == true) "Neuer Schlüssel (optional)" else "API-Schlüssel") })
                Text("Speichern lädt die Modelle vom eingegebenen Anbieter.", style = MaterialTheme.typography.bodySmall)
            }
        },
        confirmButton = {
            TextButton(enabled = id.matches(Regex("[a-z0-9][a-z0-9-]{0,63}")) && endpoint.isNotBlank(),
                onClick = {
                    val bytes = key.encodeToByteArray(); key = ""
                    save(ProviderRoute(id, kind, endpoint.trim(), model.trim(), original?.hasSecret ?: false, false), bytes)
                }) { Text("Speichern & laden") }
        },
        dismissButton = { TextButton(onClick = { key = ""; dismiss() }) { Text("Abbrechen") } }
    )
}

@Composable
private fun ModelChooser(role: AppFunction, catalogue: List<AppModelProvider>, dismiss: () -> Unit,
                         select: (AppModelChoice) -> Unit) {
    var provider by remember { mutableStateOf<AppModelProvider?>(null) }
    var query by remember { mutableStateOf("") }
    AlertDialog(onDismissRequest = dismiss, title = { Text(role.label()) },
        text = {
            Column {
                if (provider == null) {
                    listOf(AppModelChoice.Disabled, AppModelChoice.HostDefault, AppModelChoice.Uia).forEach { choice ->
                        TextButton(onClick = { select(choice) }) { Text(choice.label()) }
                    }
                    catalogue.filter { it.enabled }.forEach { entry ->
                        TextButton(onClick = { provider = entry }) { Text("${entry.provider} · ${entry.models.size}") }
                    }
                } else {
                    val entry = requireNotNull(provider)
                    TextButton(onClick = { provider = null; query = "" }) { Text("‹ Anbieter") }
                    OutlinedTextField(query, { query = it }, singleLine = true, label = { Text("Modell suchen") })
                    androidx.compose.foundation.lazy.LazyColumn(Modifier.heightIn(max = 300.dp)) {
                        val models = entry.models.filter { it.contains(query, ignoreCase = true) }
                        items(models.size) { i ->
                            val model = models[i]
                            TextButton(onClick = { select(AppModelChoice.Exact(entry.provider, model)) }) {
                                Text(model)
                            }
                        }
                    }
                }
            }
        }, confirmButton = { TextButton(onClick = dismiss) { Text("Schließen") } })
}
