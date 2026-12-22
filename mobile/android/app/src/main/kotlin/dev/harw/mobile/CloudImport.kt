package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.CloudCatalog
import uniffi.harw_mobile_ffi.CloudProvider
import uniffi.harw_mobile_ffi.ProviderKind
import uniffi.harw_mobile_ffi.ProviderRoute
import uniffi.harw_mobile_ffi.ProviderStore

private const val IMPORTED_PREFS = "harw_imported_routes"
private const val IMPORTED_KEY = "ids"
private const val MAX_ID = 32

/** Ids lokaler Routen, die aus dem Cloud-Katalog kopiert wurden (Marker nur in der UI). */
internal fun readImportedRoutes(context: Context): Set<String> = try {
    context.getSharedPreferences(IMPORTED_PREFS, Context.MODE_PRIVATE)
        .getStringSet(IMPORTED_KEY, emptySet())?.toSet().orEmpty()
} catch (_: RuntimeException) {
    emptySet()
}

private fun writeImported(context: Context, ids: Set<String>) {
    try {
        context.getSharedPreferences(IMPORTED_PREFS, Context.MODE_PRIVATE).edit().putStringSet(IMPORTED_KEY, ids).apply()
    } catch (_: RuntimeException) {
    }
}

internal fun addImportedRoute(context: Context, id: String) = writeImported(context, readImportedRoutes(context) + id)

internal fun removeImportedRoute(context: Context, id: String) = writeImported(context, readImportedRoutes(context) - id)

/** Katalog-api -> lokale Protokollfamilie; `null` = nicht unterstuetzt. */
internal fun kindForCatalogApi(api: String): ProviderKind? = when (api) {
    "anthropic-messages" -> ProviderKind.ANTHROPIC
    "openai-responses" -> ProviderKind.OPEN_AI
    "openai-chat" -> ProviderKind.OPEN_AI_COMPATIBLE
    else -> null
}

/** Lokale Route-Id aus dem Cloud-Namen; bei Kollision Suffix `-cloud`, `-cloud-2`, ... */
internal fun freeRouteId(name: String, taken: Set<String>): String {
    val base = name.lowercase().map { if (it in 'a'..'z' || it in '0'..'9') it else '-' }
        .joinToString("").trim('-').ifEmpty { "cloud" }.take(MAX_ID).trim('-').ifEmpty { "cloud" }
    if (base !in taken) return base
    var n = 1
    while (true) {
        val suffix = if (n == 1) "-cloud" else "-cloud-$n"
        val candidate = base.take(MAX_ID - suffix.length).trim('-') + suffix
        if (candidate !in taken) return candidate
        n++
    }
}

private fun usableModel(id: String): Boolean = id.isNotEmpty() && id.length <= 256 && id.none { it.isWhitespace() || it.isISOControl() }

/** Modelle des Providers; Standard zuerst (Live-Modell oder Rollenzuordnung, sonst erstes). */
internal fun importModels(catalog: CloudCatalog, provider: CloudProvider): List<String> {
    val all = (provider.models + catalog.models.filter { it.provider == provider.name }.map { it.id })
        .filter(::usableModel).distinct()
    val preferred = listOfNotNull(
        catalog.liveModel.takeIf { catalog.liveProvider == provider.name },
        *catalog.roles.filter { it.provider == provider.name }.map { it.model }.toTypedArray(),
    ).firstOrNull { it in all }
    return if (preferred == null) all else listOf(preferred) + (all - preferred)
}

@Composable
private fun importBlocker(provider: CloudProvider): String? = when {
    kindForCatalogApi(provider.api) == null -> stringResource(R.string.library_screen_cloud_protocol_unsupported, provider.api)
    provider.baseUrl.isBlank() -> stringResource(R.string.library_screen_cloud_no_base_url)
    else -> null
}

@Composable
internal fun CloudImportCard(
    state: WorkspaceState,
    connection: HarwConnection,
    sessionId: String?,
    store: ProviderStore,
    existing: List<ProviderRoute>,
    onImported: () -> Unit,
) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    LaunchedEffect(state.online, state.generation) {
        connection.refreshManageSupport()
        connection.refreshCatalog(sessionId)
    }
    val catalog = state.manage.catalog
    var selected by remember { mutableStateOf(setOf<String>()) }
    var busy by remember { mutableStateOf(false) }
    var report by remember { mutableStateOf<List<String>>(emptyList()) }
    val taken = existing.map { it.id }.toSet()

    Surface(tonalElevation = 2.dp, shape = MaterialTheme.shapes.medium, modifier = Modifier.fillMaxWidth()) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(stringResource(R.string.provider_screen_import_from_cloud), style = MaterialTheme.typography.titleMedium)
            Text(stringResource(R.string.library_screen_cloud_intro), style = MaterialTheme.typography.bodySmall)
            state.manage.catalogError?.let { StatusMessage(it, error = true) }
            if (catalog == null) {
                if (state.manage.catalogError == null) StatusMessage(stringResource(R.string.library_screen_cloud_catalog_loading))
            } else {
                if (catalog.providers.isEmpty()) StatusMessage(stringResource(R.string.library_screen_cloud_no_providers))
                catalog.providers.forEach { provider ->
                    CloudImportProviderRow(
                        catalog, provider, taken, checked = provider.name in selected, busy = busy,
                        onCheckedChange = { on -> selected = if (on) selected + provider.name else selected - provider.name },
                    )
                }
                Button(
                    enabled = !busy && selected.isNotEmpty(),
                    onClick = {
                        val picks = catalog.providers.filter { it.name in selected }
                        busy = true
                        scope.launch {
                            report = importSelectedRoutes(context, store, catalog, picks, taken)
                            selected = emptySet()
                            busy = false
                            onImported()
                        }
                    },
                ) { Text(stringResource(R.string.library_screen_cloud_import_selected)) }
            }
            report.forEach { Text(it, style = MaterialTheme.typography.bodySmall) }
        }
    }
}

@Composable
private fun CloudImportProviderRow(
    catalog: CloudCatalog,
    provider: CloudProvider,
    taken: Set<String>,
    checked: Boolean,
    busy: Boolean,
    onCheckedChange: (Boolean) -> Unit,
) {
    val blocker = importBlocker(provider)
    val target = freeRouteId(provider.name, taken)
    val models = importModels(catalog, provider)
    Row(verticalAlignment = Alignment.CenterVertically) {
        Checkbox(checked = checked, enabled = blocker == null && !busy, onCheckedChange = onCheckedChange)
        Column(Modifier.weight(1f)) {
            Text(provider.name, style = MaterialTheme.typography.titleSmall)
            val noUrl = stringResource(R.string.library_screen_cloud_no_url)
            Text("${provider.api} · ${provider.baseUrl.ifBlank { noUrl }}", style = MaterialTheme.typography.bodySmall)
            Text(
                if (models.isEmpty()) {
                    stringResource(R.string.library_screen_cloud_no_models)
                } else {
                    pluralStringResource(
                        R.plurals.library_screen_cloud_model_summary, models.size, models.size, models.first(),
                    )
                },
                style = MaterialTheme.typography.bodySmall,
            )
            if (blocker != null) {
                Text(blocker, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error)
            } else if (target != provider.name) {
                Text(stringResource(R.string.library_screen_cloud_name_taken, target), style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

private suspend fun importSelectedRoutes(
    context: Context,
    store: ProviderStore,
    catalog: CloudCatalog,
    providers: List<CloudProvider>,
    taken: Set<String>,
): List<String> {
    val used = taken.toMutableSet()
    val lines = mutableListOf<String>()
    for (provider in providers) {
        val kind = kindForCatalogApi(provider.api) ?: continue
        val id = freeRouteId(provider.name, used)
        val models = importModels(catalog, provider)
        val route = ProviderRoute(
            id = id,
            kind = kind,
            baseUrl = provider.baseUrl,
            defaultModel = models.firstOrNull().orEmpty(),
            hasSecret = false,
            active = false,
        )
        try {
            withContext(Dispatchers.IO) { store.importRoute(route, models) }
            addImportedRoute(context, id)
            used += id
            lines += context.getString(R.string.library_screen_cloud_imported, provider.name, id)
        } catch (e: Exception) {
            val message = (e as? uniffi.harw_mobile_ffi.MobileException)?.message
                ?: context.getString(R.string.library_screen_cloud_error)
            lines += context.getString(
                R.string.library_screen_cloud_import_failed, provider.name, friendlyProviderError(context, message),
            )
        }
    }
    return lines
}
