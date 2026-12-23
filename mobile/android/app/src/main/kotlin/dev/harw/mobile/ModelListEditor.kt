package dev.harw.mobile

import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.collectIsPressedAsState
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.Add
import androidx.compose.material.icons.filled.Delete
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Checkbox
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.Switch
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.ProviderRoute
import uniffi.harw_mobile_ffi.ProviderStore
import uniffi.harw_mobile_ffi.ProviderValidation
import uniffi.harw_mobile_ffi.ValidationOutcome

/** Eintraege der Probe-Liste, die auf einmal angezeigt werden. */
private const val ProbeListLimit = 60

internal sealed interface ContextWindowInput {
    /** Nichts festgelegt: es gelten die bekannten Grenzen des Modells. */
    data object Automatic : ContextWindowInput
    data class Tokens(val value: ULong) : ContextWindowInput
    data object Invalid : ContextWindowInput
}

private const val ContextWindowMin = 4_096uL
private const val ContextWindowMax = 2_000_000uL

internal fun contextWindowInput(text: String): ContextWindowInput {
    if (text.isBlank()) return ContextWindowInput.Automatic
    val tokens = text.trim().toULongOrNull() ?: return ContextWindowInput.Invalid
    return if (tokens in ContextWindowMin..ContextWindowMax) ContextWindowInput.Tokens(tokens)
        else ContextWindowInput.Invalid
}

/**
 * Bearbeitet die Modellliste eines Providers: Eingabefeld je Modell mit Mülleimer,
 * "+" für ein weiteres Feld und "Beim Anbieter abrufen" (Probe mit dem gespeicherten Schlüssel).
 * Gewählte Probe-Modelle landen direkt in der Liste; das erste Modell ist der Standard.
 */
@Composable
internal fun ModelListDialog(store: ProviderStore, route: ProviderRoute, onDone: (saved: Boolean) -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var models by remember { mutableStateOf(listOf<String>()) }
    var probe by remember { mutableStateOf<ProviderValidation?>(null) }
    var probing by remember { mutableStateOf(false) }
    var saving by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    var filter by remember { mutableStateOf("") }
    var contextWindow by remember { mutableStateOf("") }
    var loadedWindow by remember { mutableStateOf<ULong?>(null) }
    var windowLoaded by remember { mutableStateOf(false) }
    var windowFailed by remember { mutableStateOf(false) }
    var synchronous by remember { mutableStateOf(false) }
    var modeLoaded by remember { mutableStateOf(false) }

    LaunchedEffect(route.id) {
        val stored = withContext(Dispatchers.IO) { runCatching { store.routeModels(route.id) }.getOrDefault(emptyList()) }
        models = stored.ifEmpty { listOf(route.defaultModel).filter { it.isNotEmpty() } }.ifEmpty { listOf("") }
        withContext(Dispatchers.IO) { runCatching { store.routeSynchronous(route.id) }.getOrNull() }?.let {
            synchronous = it
            modeLoaded = true
        }
        withContext(Dispatchers.IO) { runCatching { store.routeContextWindow(route.id) } }
            .onSuccess {
                loadedWindow = it
                contextWindow = it?.toString().orEmpty()
                windowLoaded = true
            }
            .onFailure { windowFailed = true }
    }
    val window = contextWindowInput(contextWindow)
    // Ein unveraenderter Wert wird nie geschrieben: importierte Modelle koennen eigene Fenster haben.
    val windowChanged = windowLoaded && contextWindow != loadedWindow?.toString().orEmpty()
    val windowInvalid = windowChanged && window == ContextWindowInput.Invalid

    AlertDialog(
        onDismissRequest = { if (!saving) onDone(false) },
        title = { Text(stringResource(R.string.models_screen_dialog_title, route.id)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                Text(
                    stringResource(R.string.models_screen_list_intro),
                    style = MaterialTheme.typography.bodySmall,
                )
                models.forEachIndexed { index, name ->
                    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                        OutlinedTextField(
                            value = name,
                            onValueChange = { value -> models = models.toMutableList().also { it[index] = value } },
                            label = {
                                Text(
                                    if (index == 0) {
                                        stringResource(R.string.models_screen_list_default)
                                    } else {
                                        stringResource(R.string.models_screen_list_numbered, index + 1)
                                    },
                                )
                            },
                            singleLine = true,
                            modifier = Modifier.weight(1f),
                        )
                        val source = remember { MutableInteractionSource() }
                        val pressed by source.collectIsPressedAsState()
                        IconButton(
                            onClick = { models = models.filterIndexed { i, _ -> i != index }.ifEmpty { listOf("") } },
                            interactionSource = source,
                            colors = IconButtonDefaults.iconButtonColors(
                                contentColor = if (pressed) Color(0xFFE53935) else MaterialTheme.colorScheme.onSurfaceVariant,
                            ),
                        ) {
                            Icon(Icons.Filled.Delete, contentDescription = stringResource(R.string.models_screen_list_remove))
                        }
                    }
                }
                OutlinedButton(onClick = { models = models + "" }) {
                    Icon(Icons.Filled.Add, contentDescription = null)
                    Text("  " + stringResource(R.string.models_screen_list_add))
                }
                OutlinedTextField(
                    value = contextWindow,
                    onValueChange = { contextWindow = it.filter { c -> c.isDigit() }.take(8) },
                    singleLine = true,
                    enabled = windowLoaded && !saving,
                    isError = windowInvalid || windowFailed,
                    label = { Text(stringResource(R.string.models_screen_context_override)) },
                    supportingText = {
                        Text(
                            when {
                                windowFailed -> stringResource(R.string.chat_budget_window_load_failed)
                                windowInvalid -> stringResource(
                                    R.string.chat_budget_invalid_range,
                                    ContextWindowMin.toString(), ContextWindowMax.toString(),
                                )
                                else -> stringResource(R.string.chat_budget_window_hint)
                            },
                        )
                    },
                    modifier = Modifier.fillMaxWidth(),
                )
                Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                    Column(Modifier.weight(1f)) {
                        Text(stringResource(R.string.models_screen_sync_title))
                        Text(stringResource(R.string.models_screen_sync_hint), style = MaterialTheme.typography.bodySmall)
                    }
                    Switch(checked = synchronous, onCheckedChange = { synchronous = it }, enabled = modeLoaded && !saving)
                }
                HorizontalDivider()
                OutlinedButton(
                    enabled = !probing && route.hasSecret,
                    onClick = {
                        probing = true
                        error = null
                        scope.launch {
                            try {
                                probe = withContext(Dispatchers.IO) { store.validateRoute(route.id) }
                            } catch (e: Exception) {
                                error = e.message ?: context.getString(R.string.models_screen_fetch_failed)
                            }
                            probing = false
                        }
                    },
                ) { Text(if (probing) stringResource(R.string.models_screen_fetching) else stringResource(R.string.models_screen_fetch)) }
                if (!route.hasSecret) {
                    Text(
                        stringResource(R.string.models_screen_key_missing),
                        style = MaterialTheme.typography.bodySmall,
                        color = MaterialTheme.colorScheme.error,
                    )
                }
                probe?.let { result ->
                    if (result.outcome == ValidationOutcome.VALID || result.models.isNotEmpty()) {
                        Text(
                            pluralStringResource(R.plurals.models_screen_found, result.modelCount.toInt(), result.modelCount.toInt()),
                            style = MaterialTheme.typography.labelMedium,
                        )
                        OutlinedTextField(
                            value = filter,
                            onValueChange = { filter = it },
                            label = { Text(stringResource(R.string.models_screen_filter)) },
                            singleLine = true,
                            modifier = Modifier.fillMaxWidth(),
                        )
                        val shown = result.models.filter { filter.isBlank() || it.contains(filter, ignoreCase = true) }
                        Row {
                            TextButton(onClick = {
                                models = (models.filter { it.isNotBlank() } + shown).distinct()
                            }) {
                                val visible = minOf(shown.size, ProbeListLimit)
                                Text(pluralStringResource(R.plurals.models_screen_add_visible, visible, visible))
                            }
                        }
                        shown.take(ProbeListLimit).forEach { id ->
                            Row(verticalAlignment = Alignment.CenterVertically) {
                                Checkbox(
                                    checked = id in models,
                                    onCheckedChange = { on ->
                                        models = if (on) (models.filter { it.isNotBlank() } + id).distinct() else models.filter { it != id }.ifEmpty { listOf("") }
                                    },
                                )
                                Text(id, style = MaterialTheme.typography.bodySmall)
                            }
                        }
                        if (shown.size > ProbeListLimit) {
                            val hidden = shown.size - ProbeListLimit
                            Text(
                                pluralStringResource(R.plurals.models_screen_more, hidden, hidden),
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                    } else {
                        Text(
                            friendlyProviderError(result.detail ?: stringResource(R.string.models_screen_no_model_list)),
                            color = MaterialTheme.colorScheme.error,
                            style = MaterialTheme.typography.bodySmall,
                        )
                        XaiVpnHint(result.outcome, route)
                        Text(
                            stringResource(R.string.models_screen_manual_hint),
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
                error?.let { Text(friendlyProviderError(it), color = MaterialTheme.colorScheme.error) }
            }
        },
        confirmButton = {
            TextButton(
                enabled = !saving && !windowInvalid && models.any { it.isNotBlank() },
                onClick = {
                    saving = true
                    error = null
                    scope.launch {
                        try {
                            withContext(Dispatchers.IO) {
                                store.setRouteModels(route.id, models.map { it.trim() }.filter { it.isNotEmpty() })
                                if (windowChanged) when (window) {
                                    ContextWindowInput.Automatic -> store.clearRouteContextWindow(route.id)
                                    is ContextWindowInput.Tokens ->
                                        if (window.value != loadedWindow) store.setRouteContextWindow(route.id, window.value)
                                    ContextWindowInput.Invalid -> Unit
                                }
                                if (modeLoaded) store.setRouteSynchronous(route.id, synchronous)
                            }
                            onDone(true)
                        } catch (e: Exception) {
                            error = e.message ?: context.getString(R.string.models_screen_save_failed)
                            saving = false
                        }
                    }
                },
            ) { Text(if (saving) stringResource(R.string.models_screen_saving) else stringResource(R.string.common_save)) }
        },
        dismissButton = { TextButton(enabled = !saving, onClick = { onDone(false) }) { Text(stringResource(R.string.common_cancel)) } },
    )
}
