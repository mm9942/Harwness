package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.clickable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.ui.Alignment
import androidx.compose.ui.graphics.Color
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.ui.text.input.KeyboardType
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

/** App-owned catalogue references; never OAuth credentials or native route keys. */
public enum class AppProviderRole { CHAT,TRANSLATION,TERMINOLOGY,CONTINUITY,VERIFICATION }
public data class AppExternalProvider(val provider:String,val accountRef:String,val label:String,val models:List<String>,
    val executableRoles:Set<AppProviderRole> = emptySet())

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
    is AppModelChoice.External -> "$provider / $model"
}

/**
 * Shared Android presentation for the native provider store. Embedding apps
 * supply the surrounding screen/theme and never maintain a second model catalogue.
 * Configuring a choice does not grant remote access or establish inference.
 */
@Composable
fun HarwAppProviderSettings(modifier: Modifier = Modifier,externalProviders:List<AppExternalProvider> = emptyList(),
    externalContent:@Composable ColumnScope.()->Unit = {}) {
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
        externalContent()
        val state = snapshot
        if (state == null) {
            OutlinedButton(onClick = { perform { null } }, enabled = !busy) { Text("Neu laden") }
        } else {
            if (state.routes.isEmpty() && externalProviders.isEmpty()) Text("Noch keine lokalen Anbieter eingerichtet.")
            state.routes.filter { it.kind != ProviderKind.LOCAL_GGUF }.forEach { route ->
                val models = state.catalogue.firstOrNull { it.provider == route.id }
                Card(Modifier.fillMaxWidth(), shape = RoundedCornerShape(22.dp), colors = CardDefaults.cardColors(containerColor = MaterialTheme.colorScheme.surfaceContainerLow)) {
                    Column(Modifier.padding(16.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                        Text(route.id, style = MaterialTheme.typography.titleLarge)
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
            Surface(Modifier.fillMaxWidth(), shape = RoundedCornerShape(22.dp),
                color = MaterialTheme.colorScheme.surfaceContainerLow) {
                Column {
                    AppFunction.entries.forEachIndexed { index, role ->
                        val assignment = state.assignments.getValue(role)
                        val external=assignment.selection as? AppModelChoice.External
                        val externalOwner=external?.let { choice -> externalProviders.firstOrNull {it.provider==choice.provider && it.accountRef==choice.account && choice.model in it.models} }
                        val executionAvailable=externalOwner!=null && AppProviderRole.valueOf(role.name) in externalOwner.executableRoles
                        if (index != 0) HorizontalDivider(Modifier.padding(horizontal = 16.dp),
                            color = MaterialTheme.colorScheme.outlineVariant.copy(alpha = .45f))
                        Row(Modifier.fillMaxWidth().clickable(enabled = !busy) { editingRole = role }
                            .heightIn(min = 60.dp).padding(horizontal = 16.dp, vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically) {
                            Column(Modifier.weight(1f)) {
                                Text(role.label(), style = MaterialTheme.typography.titleSmall)
                                Text(if(external!=null) "${externalOwner?.label ?: external.provider} / ${external.model}" else assignment.selection.label(), style = MaterialTheme.typography.bodyMedium,
                                    color = MaterialTheme.colorScheme.onSurfaceVariant, maxLines = 1, overflow = TextOverflow.Ellipsis)
                                if (external!=null && externalOwner!=null && !executionAvailable)
                                    Text("Ausführung für diese Funktion noch nicht verbunden",style=MaterialTheme.typography.labelSmall,color=MaterialTheme.colorScheme.onSurfaceVariant)
                                else if (assignment.unavailable && !executionAvailable) Text("Nicht verfügbar", color = MaterialTheme.colorScheme.error,
                                    style = MaterialTheme.typography.labelSmall)
                            }
                            Text("›", style = MaterialTheme.typography.titleLarge, color = MaterialTheme.colorScheme.primary)
                        }
                    }
                }
            }
            Text("Jede Funktion erhält ihr eigenes Modell. UIA und Hoststandard brauchen eine getrennte Verbindung.",
                style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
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
        ModelChooser(role, catalogue, externalProviders, { editingRole = null }) { choice ->
            editingRole = null
            if(choice is AppModelChoice.External && externalProviders.none {it.provider==choice.provider&&it.accountRef==choice.account&&choice.model in it.models})
                notice="Das Konto oder Modell ist nicht mehr verfügbar."
            else perform { it.setAppModelAssignment(role, choice); "Modellzuordnung gespeichert." }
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
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                FilledTonalButton(onClick = { selectingKind = !selectingKind }, enabled = original == null, modifier = Modifier.fillMaxWidth()) {
                    Text(kind.label(), Modifier.weight(1f)); if(original==null) Text("⌄")
                }
                DropdownMenu(expanded = selectingKind, onDismissRequest = { selectingKind = false }) {
                    ProviderKind.entries.filter { it != ProviderKind.LOCAL_GGUF }.forEach { choice ->
                        DropdownMenuItem(text = { Text(choice.label()) }, onClick = {
                            kind = choice; endpoint = providerDefaults(choice).baseUrl
                            model = providerDefaults(choice).suggestedModel; selectingKind = false
                        })
                    }
                }
                ProviderField("Name", id, { id = it }, "z. B. anthropic", enabled = original == null)
                ProviderField("API-Adresse", endpoint, { endpoint = it }, "https://…", keyboardType = KeyboardType.Uri)
                ProviderField("Standardmodell · optional", model, { model = it }, "Modell-ID")
                ProviderField(if (original?.hasSecret == true) "Neuer Schlüssel · optional" else "API-Schlüssel",
                    key, { key = it }, "Schlüssel eingeben", secret = true, keyboardType = KeyboardType.Password)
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
private fun ProviderField(label: String, value: String, change: (String) -> Unit, placeholder: String,
                          enabled: Boolean = true, secret: Boolean = false, keyboardType: KeyboardType = KeyboardType.Text) {
    val c = MaterialTheme.colorScheme
    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Text(label, style = MaterialTheme.typography.labelMedium, color = c.onSurfaceVariant)
        TextField(value, change, modifier = Modifier.fillMaxWidth(), enabled = enabled, singleLine = true,
            placeholder = { Text(placeholder, maxLines = 1, overflow = TextOverflow.Ellipsis) },
            shape = RoundedCornerShape(18.dp),
            colors = TextFieldDefaults.colors(focusedContainerColor = c.surfaceContainerHighest,
                unfocusedContainerColor = c.surfaceContainerHigh, disabledContainerColor = c.surfaceContainerLow,
                focusedIndicatorColor = Color.Transparent, unfocusedIndicatorColor = Color.Transparent,
                disabledIndicatorColor = Color.Transparent),
            keyboardOptions = KeyboardOptions(keyboardType = keyboardType, autoCorrectEnabled = false),
            visualTransformation = if(secret) PasswordVisualTransformation() else androidx.compose.ui.text.input.VisualTransformation.None)
    }
}

@Composable
private fun ModelChooser(role: AppFunction, catalogue: List<AppModelProvider>, externalProviders:List<AppExternalProvider>, dismiss: () -> Unit,
                         select: (AppModelChoice) -> Unit) {
    var provider by remember { mutableStateOf<AppModelProvider?>(null) }
    var external by remember {mutableStateOf<AppExternalProvider?>(null)}
    var query by remember { mutableStateOf("") }
    AlertDialog(onDismissRequest = dismiss, title = { Text(role.label()) },
        text = {
            Column {
                if (provider == null && external==null) {
                    listOf(AppModelChoice.Disabled, AppModelChoice.HostDefault, AppModelChoice.Uia).forEach { choice ->
                        TextButton(onClick = { select(choice) }) { Text(choice.label()) }
                    }
                    externalProviders.forEach { entry ->
                        TextButton(onClick={external=entry}){Text("${entry.label} · ${entry.models.size}")}
                    }
                    catalogue.filter { it.enabled }.forEach { entry ->
                        TextButton(onClick = { provider = entry }) { Text("${entry.provider} · ${entry.models.size}") }
                    }
                } else {
                    val selectedExternal=external?.let {selected->externalProviders.firstOrNull{it.provider==selected.provider&&it.accountRef==selected.accountRef}}
                    val models=(selectedExternal?.models?:provider?.models.orEmpty()).filter{it.contains(query,ignoreCase=true)}
                    TextButton(onClick = { provider=null;external=null;query="" }) {Text("‹ Anbieter")}
                    ProviderField("Modell suchen",query,{query=it},"Name oder Modell-ID")
                    androidx.compose.foundation.lazy.LazyColumn(Modifier.heightIn(max=300.dp)) {
                        items(models.size){i->val model=models[i];TextButton(onClick={
                            if(selectedExternal!=null)select(AppModelChoice.External(selectedExternal.provider,selectedExternal.accountRef,model))
                            else provider?.let {select(AppModelChoice.Exact(it.provider,model))}
                        }){Text(model)}}
                    }
                }
            }
        }, confirmButton = { TextButton(onClick = dismiss) { Text("Schließen") } })
}
