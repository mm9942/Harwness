package dev.harw.mobile

import android.content.Context
import android.widget.Toast
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.UiaProfile
import uniffi.harw_mobile_ffi.UiaStore

/** Agent (UIA) pro Chat und pro Projekt: Zuordnung, Anzeige und Auswahl. */
private fun store(context: Context) = UiaStore(context.filesDir.path)

/** Neuer Chat im Projekt: die Standard-UIA des Projekts wird dem Chat zugeordnet (falls eine gesetzt ist). */
internal fun applyProjectAgent(context: Context, projectKey: String, sessionId: String) {
    runCatching {
        store(context).use { uias ->
            uias.projectDefaultUia(projectKey)?.let {
                uias.setSessionUia(sessionId, it.id)
                notifyChatModelChange()
            }
        }
    }
}

/** Name des Agenten dieses Chats (zugeordnete UIA, sonst die aktive); `null` bei Cloud-Chats. */
@Composable
internal fun rememberChatAgentName(sessionId: String, local: Boolean, version: Int): String? {
    val context = LocalContext.current
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
    val name by produceState<String?>(null, sessionId, local, version, chatModelRevision(local)) {
        value = if (!local) null else withContext(Dispatchers.IO) {
            runCatching {
                store(context).use { uias ->
                    (uias.uiaForSession(sessionId) ?: uias.listUias().firstOrNull { it.active })?.name
                }
            }.getOrNull()
        }
    }
    return if (local) name?.ifEmpty { unnamed } else null
}

internal class ChatAgentControl(
    val selectedName: String?,
    val canChoose: Boolean,
    val choices: @Composable (onClose: () -> Unit) -> Unit,
)

/** The quick picker and Settings open the same scoped UIA selection. */
@Composable
internal fun rememberChatAgentControl(
    sessionId: String,
    projectKey: String?,
    version: Int,
    canChange: () -> Boolean,
    onChanged: () -> Unit,
): ChatAgentControl? {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var reload by remember { mutableIntStateOf(0) }
    var saving by remember(sessionId, projectKey) { mutableStateOf(false) }
    val data by produceState<Triple<List<UiaProfile>, Result<Pair<UiaProfile?, Boolean>>, UiaProfile?>?>(
        null, sessionId, projectKey, version, reload, chatModelRevision(),
    ) {
        value = withContext(Dispatchers.IO) {
            runCatching {
                store(context).use { uias ->
                    val all = uias.listUias()
                    // Keep the picker usable to repair an unavailable explicit assignment.
                    val current = runCatching {
                        val assigned = uias.uiaForSession(sessionId)
                        (assigned ?: all.firstOrNull { it.active }) to (assigned != null)
                    }
                    val projectDefault = projectKey?.takeIf { it != NoProjectKey }?.let { uias.projectDefaultUia(it) }
                    Triple(all, current, projectDefault)
                }
            }.getOrNull()
        }
    }
    val (all, selected, projectDefault) = data ?: return null
    val current = selected.getOrNull()?.first
    val explicit = selected.getOrNull()?.second == true
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
    fun save(close: () -> Unit, notifyChat: Boolean, update: (UiaStore) -> Unit) {
        if (saving || !canChange()) return
        saving = true
        close()
        scope.launch {
            try {
                withContext(Dispatchers.IO) {
                    store(context).use(update)
                    notifyChatModelChange()
                }
                if (canChange()) {
                    if (notifyChat) onChanged()
                }
            } catch (error: CancellationException) {
                throw error
            } catch (_: Exception) {
                if (canChange()) {
                    Toast.makeText(context, "UIA-Zuordnung konnte nicht gespeichert werden.", Toast.LENGTH_LONG).show()
                }
            } finally {
                saving = false
            }
        }
    }
    val options = remember(all, current?.id, unnamed) {
        draftUiaOptions(all, current?.id, null, unnamed)
    }
    val active = options.singleOrNull { it.effective }
    val missing = selected.isFailure || (current != null && active == null)
    val label = if (missing) stringResource(R.string.chat_local_uia_missing) else active?.label()
    return ChatAgentControl(label, missing || options.isNotEmpty() || projectDefault != null) { close ->
        if (missing) {
            DropdownMenuItem(text = { Text(stringResource(R.string.unified_home_refresh)) }, onClick = {
                if (canChange()) {
                    close()
                    reload++
                    onChanged()
                }
            })
        }
        DropdownMenuItem(
            text = {
                val label = stringResource(R.string.personal_uia_use_profile)
                Text(if (!missing && !explicit) "✓ $label" else label)
            },
            onClick = {
                save(close, notifyChat = true) { it.setSessionUia(sessionId, null) }
            },
        )
        options.forEach { uia ->
            DropdownMenuItem(
                text = { PersonalUiaChoiceText(uia.name, uia.ordinal, selected = uia.effective && explicit) },
                onClick = {
                    save(close, notifyChat = true) { it.setSessionUia(sessionId, uia.id) }
                },
            )
        }
        val project = projectKey?.takeIf { it != NoProjectKey }
        if (project != null && active != null) {
            HorizontalDivider()
            DropdownMenuItem(
                text = { Text(stringResource(R.string.personal_uia_set_project, active.label())) },
                onClick = {
                    save(close, notifyChat = false) { it.setProjectDefaultUia(project, active.id) }
                },
            )
            if (projectDefault != null) {
                DropdownMenuItem(
                    text = {
                        val default = options.singleOrNull { it.id == projectDefault.id }
                        Text(stringResource(R.string.personal_uia_clear_project, default?.label() ?: projectDefault.displayName(unnamed)))
                    },
                    onClick = {
                        save(close, notifyChat = false) { it.setProjectDefaultUia(project, null) }
                    },
                )
            }
        }
    }
}
