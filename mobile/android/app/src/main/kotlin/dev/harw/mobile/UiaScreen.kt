package dev.harw.mobile

import android.content.Context
import android.net.Uri
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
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
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Switch
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.listSaver
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import java.time.ZoneId
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.UiaEditException
import uniffi.harw_mobile_ffi.UiaExport
import uniffi.harw_mobile_ffi.UiaFieldChange
import uniffi.harw_mobile_ffi.UiaImportPreview
import uniffi.harw_mobile_ffi.UiaPersonaProblem
import uniffi.harw_mobile_ffi.UiaPersonaSetup
import uniffi.harw_mobile_ffi.UiaProfile
import uniffi.harw_mobile_ffi.UiaSetup
import uniffi.harw_mobile_ffi.UiaStore
import uniffi.harw_mobile_ffi.UiaTransferException

/** Rust exports an empty name for legacy definitions whose display name cannot be used. */
internal fun UiaProfile.displayName(unnamed: String): String = name.ifEmpty { unnamed }

private fun uiaFailure(context: Context, error: Exception): String = when (error) {
    is UiaEditException.Missing -> context.getString(R.string.uia_edit_error_missing)
    is UiaEditException.NotEditable -> context.getString(R.string.uia_edit_error_not_editable)
    is UiaEditException.Changed -> context.getString(R.string.uia_edit_error_changed)
    is UiaEditException.Invalid -> context.getString(R.string.uia_edit_error_invalid)
    is UiaEditException.Storage -> context.getString(R.string.uia_edit_error_storage)
    is UiaTransferException -> context.getString(uiaTransferError(error))
    is MobileException.Session -> error.detail
    is MobileException -> error.message ?: context.getString(R.string.uia_edit_failed)
    else -> context.getString(R.string.uia_edit_failed)
}

private fun emptyUiaSetup() = UiaSetup("", "", "", "", "")

private val UiaSetupSaver = listSaver<UiaSetup, String>(
    save = { listOf(it.name, it.identity, it.personality, it.userName, it.userContext) + it.persona.saved() },
    restore = { UiaSetup(it[0], it[1], it[2], it[3], it[4], restoredPersona(it.drop(5))) },
)

/** The first entry tells an untouched persona (null) from one whose fields are all empty. */
private fun UiaPersonaSetup?.saved(): List<String> = if (this == null) {
    listOf("none")
} else {
    listOf(
        "stated", gender, pronouns, formOfAddress, age, timezone, traits, communicationStyle, interests, humor,
        relationshipStyle, language, proposeLearning.toString(),
    )
}

private fun restoredPersona(saved: List<String>): UiaPersonaSetup? = if (saved.firstOrNull() != "stated") {
    null
} else {
    UiaPersonaSetup(
        gender = saved[1],
        pronouns = saved[2],
        formOfAddress = saved[3],
        age = saved[4],
        timezone = saved[5],
        traits = saved[6],
        communicationStyle = saved[7],
        interests = saved[8],
        humor = saved[9],
        relationshipStyle = saved[10],
        language = saved[11],
        proposeLearning = saved[12].toBoolean(),
    )
}

/** A birth date follows the calendar of this device unless the definition already names a timezone. */
private fun UiaSetup.withBirthdayTimezone(): UiaSetup {
    val stated = persona ?: return this
    if ('-' !in stated.age || stated.timezone.isNotBlank()) return this
    return copy(persona = stated.copy(timezone = ZoneId.systemDefault().id))
}

private fun personaProblem(context: Context, problem: UiaPersonaProblem): String {
    val field = when (problem) {
        UiaPersonaProblem.UNAVAILABLE -> return context.getString(R.string.uia_persona_unavailable)
        UiaPersonaProblem.SIZE -> return context.getString(R.string.uia_persona_too_large)
        UiaPersonaProblem.GENDER -> R.string.uia_persona_gender
        UiaPersonaProblem.PRONOUNS -> R.string.uia_persona_pronouns
        UiaPersonaProblem.FORM_OF_ADDRESS -> R.string.uia_persona_address
        UiaPersonaProblem.AGE -> R.string.uia_persona_age
        UiaPersonaProblem.TRAITS -> R.string.uia_persona_traits
        UiaPersonaProblem.COMMUNICATION_STYLE -> R.string.uia_persona_style
        UiaPersonaProblem.INTERESTS -> R.string.uia_persona_interests
        UiaPersonaProblem.HUMOR -> R.string.uia_persona_humor
        UiaPersonaProblem.RELATIONSHIP_STYLE -> R.string.uia_persona_relationship
        UiaPersonaProblem.LANGUAGE -> R.string.uia_persona_language
    }
    return context.getString(R.string.uia_persona_invalid, context.getString(field))
}

/** Rust counts characters, not UTF-16 units; never split a surrogate pair. */
private fun String.takeCodePoints(limit: Int): String =
    if (codePointCount(0, length) <= limit) this else substring(0, offsetByCodePoints(0, limit))

/** The exact request the dialog confirms. Without [id] it creates a new UIA and has no [changes]. */
private class UiaPreview(
    val text: String,
    val changes: List<UiaFieldChange>?,
    val setup: UiaSetup,
    val id: String?,
    val revision: String,
)

/** The exported file as shown, with the UIA it belongs to. */
private class UiaExportRequest(val id: String, val export: UiaExport)

/** The exact file text that the shown preview belongs to. */
private class UiaImportRequest(val text: String, val preview: UiaImportPreview)

/**
 * Agenten-Profile (UIA) im Standalone-Modus: vorhandene UIAs bearbeiten, exportieren oder löschen und neue anlegen
 * (Name, Selbstbeschreibung, Persönlichkeit, Anrede, Kontext, typisierte Persona-Angaben) oder aus einer Datei
 * importieren, jeweils mit Vorschau. Welche UIA das Gerät nutzt, wählt [LocalAssistantSettingsScreen].
 */
@OptIn(ExperimentalLayoutApi::class)
@Composable
internal fun UiaScreen(store: UiaStore, onBack: () -> Unit) {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
    var profiles by remember { mutableStateOf<List<UiaProfile>>(emptyList()) }
    val ordinals = remember(profiles, unnamed) {
        personalUiaNameOrdinals(profiles.map { it.displayName(unnamed) }, profiles.map { it.id })
    }
    var busy by remember { mutableStateOf(false) }
    var message by remember { mutableStateOf<String?>(null) }
    var notice by remember { mutableStateOf<String?>(null) }
    var pendingDelete by remember { mutableStateOf<UiaProfile?>(null) }
    var preview by remember { mutableStateOf<UiaPreview?>(null) }
    var exporting by remember { mutableStateOf<UiaExportRequest?>(null) }
    var importing by remember { mutableStateOf<UiaImportRequest?>(null) }

    var draft by rememberSaveable(stateSaver = UiaSetupSaver) { mutableStateOf(emptyUiaSetup()) }
    // Separate from the draft, so an edit never overwrites a half-written new UIA.
    var edited by rememberSaveable(stateSaver = UiaSetupSaver) { mutableStateOf(emptyUiaSetup()) }
    var editId by rememberSaveable { mutableStateOf<String?>(null) }
    var editRevision by rememberSaveable { mutableStateOf("") }
    var editStale by rememberSaveable { mutableStateOf(false) }
    var personaEditable by rememberSaveable { mutableStateOf(true) }
    // The activity can be recreated while a file picker is open.
    var exportId by rememberSaveable { mutableStateOf<String?>(null) }
    var exportDigest by rememberSaveable { mutableStateOf("") }
    var exportUri by rememberSaveable { mutableStateOf<Uri?>(null) }
    var importUri by rememberSaveable { mutableStateOf<Uri?>(null) }

    // Führt einen Store-Aufruf abseits des Main-Threads aus und lädt danach die Liste neu.
    fun run(block: suspend () -> Unit) {
        if (busy) return
        busy = true
        message = null
        notice = null
        scope.launch {
            try {
                block()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (e: Exception) {
                // The entries stay. Only an explicit reload replaces them with the newer version.
                if (e is UiaEditException.Changed) editStale = true
                message = uiaFailure(context, e)
            }
            try {
                profiles = withContext(Dispatchers.IO) { store.listUias() }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (e: Exception) {
                message = uiaFailure(context, e)
            }
            busy = false
        }
    }

    fun loadEdit(id: String) = run {
        val saved = withContext(Dispatchers.IO) { store.savedUiaSetup(id) }
        edited = saved.setup
        editRevision = saved.revision
        personaEditable = saved.personaEditable
        editStale = false
        editId = saved.id
    }

    fun leaveEdit() {
        editId = null
        edited = emptyUiaSetup()
        editRevision = ""
        personaEditable = true
        editStale = false
    }

    fun cancelEdit() {
        if (busy) return
        leaveEdit()
        message = null
    }

    fun showPreview(entered: UiaSetup, id: String?, revision: String) = run {
        // The preview keeps exactly the setup that is sent on confirmation.
        val setup = entered.withBirthdayTimezone()
        val problem = setup.persona?.let { withContext(Dispatchers.IO) { store.checkUiaPersona(it) } }
        if (problem != null) {
            message = personaProblem(context, problem)
            return@run
        }
        preview = withContext(Dispatchers.IO) {
            val changes = id?.let { store.previewUiaChanges(it, revision, setup) }
            val text = if (id == null) store.previewUia(setup) else store.previewUiaEdit(id, revision, setup)
            UiaPreview(text, changes, setup, id, revision)
        }
    }

    // [run] drops a call while another one is active. A picker result must wait for its turn instead.
    suspend fun awaitIdle() {
        while (busy) snapshotFlow { busy }.first { !it }
    }

    val exportPicker = rememberLauncherForActivityResult(
        // With text/plain the picker would append .txt to the name.
        ActivityResultContracts.CreateDocument("application/octet-stream"),
    ) { uri -> if (uri == null) exportId = null else exportUri = uri }
    val importPicker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        if (uri != null) importUri = uri
    }

    LaunchedEffect(Unit) { run { } }
    LaunchedEffect(exportUri) {
        val uri = exportUri ?: return@LaunchedEffect
        awaitIdle()
        val id = exportId
        val digest = exportDigest
        exportUri = null
        exportId = null
        run {
            withContext(Dispatchers.IO) {
                // Only the text that was shown is written.
                val current = store.exportUia(id ?: throw UiaTransferException.Changed())
                if (current.digest != digest) throw UiaTransferException.Changed()
                writeUiaFile(context, uri, current.text)
            }
            notice = context.getString(R.string.uia_editor_export_saved)
        }
    }
    LaunchedEffect(importUri) {
        val uri = importUri ?: return@LaunchedEffect
        awaitIdle()
        importUri = null
        run {
            importing = withContext(Dispatchers.IO) {
                val text = readUiaFile(context, uri)
                UiaImportRequest(text, store.previewUiaImport(text))
            }
        }
    }
    BackHandler(enabled = editId != null) { cancelEdit() }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(
            title = stringResource(R.string.personal_uia_local_definitions),
            onBack = { if (editId == null) onBack() else cancelEdit() },
        ) { AssistantModeBadge(AssistantMode.PrivateLocal) }
        // Each mode has its own scroll position.
        key(editId) {
            Column(
                Modifier.fillMaxSize().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
                verticalArrangement = Arrangement.spacedBy(12.dp),
            ) {
                val editing = editId
                if (editing != null) {
                    Text(stringResource(R.string.uia_edit_title), style = MaterialTheme.typography.titleMedium)
                    Text(stringResource(R.string.uia_edit_hint), style = MaterialTheme.typography.bodyMedium)
                    UiaSetupFields(edited, personaEditable) { edited = it }
                    // Next to the buttons, because the form is longer than the screen.
                    message?.let { StatusMessage(it, error = true) }
                    if (editStale) {
                        Text(stringResource(R.string.uia_edit_reload_hint), style = MaterialTheme.typography.bodyMedium)
                    }
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedButton(
                            enabled = !busy && !editStale && edited.name.isNotBlank(),
                            onClick = { showPreview(edited, editing, editRevision) },
                        ) { Text(stringResource(R.string.uia_edit_preview)) }
                        if (editStale) {
                            OutlinedButton(enabled = !busy, onClick = { loadEdit(editing) }) {
                                Text(stringResource(R.string.uia_edit_reload))
                            }
                        }
                        TextButton(enabled = !busy, onClick = ::cancelEdit) {
                            Text(stringResource(R.string.uia_edit_cancel))
                        }
                    }
                } else {
                    message?.let { StatusMessage(it, error = true) }
                    notice?.let { StatusMessage(it) }
                    Text(stringResource(R.string.uia_edit_intro), style = MaterialTheme.typography.bodyMedium)

                    Text(stringResource(R.string.uia_edit_existing), style = MaterialTheme.typography.titleMedium)
                    if (profiles.isEmpty()) {
                        Text(stringResource(R.string.uia_edit_empty), style = MaterialTheme.typography.bodyMedium)
                    }
                    profiles.forEachIndexed { index, profile ->
                        val original = profile.displayName(unnamed)
                        Surface(
                            tonalElevation = 2.dp,
                            shape = MaterialTheme.shapes.medium,
                            modifier = Modifier.fillMaxWidth(),
                        ) {
                            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                                PersonalUiaChoiceText(original, ordinals[index], style = MaterialTheme.typography.titleMedium)
                                Text(
                                    stringResource(if (profile.active) R.string.uia_edit_active else R.string.uia_edit_available),
                                    style = MaterialTheme.typography.labelMedium,
                                    color = if (profile.active) MaterialTheme.colorScheme.primary
                                    else MaterialTheme.colorScheme.onSurfaceVariant,
                                )
                                if (profile.id != BUILTIN_UIA_ID) {
                                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                                        TextButton(enabled = !busy, onClick = { loadEdit(profile.id) }) {
                                            Text(stringResource(R.string.uia_edit_edit))
                                        }
                                        TextButton(
                                            enabled = !busy,
                                            onClick = {
                                                run {
                                                    val export = withContext(Dispatchers.IO) { store.exportUia(profile.id) }
                                                    exporting = UiaExportRequest(profile.id, export)
                                                }
                                            },
                                        ) { Text(stringResource(R.string.uia_editor_export)) }
                                        TextButton(enabled = !busy, onClick = { pendingDelete = profile }) {
                                            Text(stringResource(R.string.uia_edit_delete))
                                        }
                                    }
                                }
                            }
                        }
                    }

                    OutlinedButton(
                        enabled = !busy,
                        onClick = {
                            try {
                                importPicker.launch(arrayOf("*/*"))
                            } catch (_: Exception) {
                                // No app on this device can choose a file.
                                message = context.getString(R.string.uia_edit_failed)
                            }
                        },
                    ) { Text(stringResource(R.string.uia_editor_import)) }

                    Text(stringResource(R.string.uia_edit_new_title), style = MaterialTheme.typography.titleMedium)
                    UiaSetupFields(draft, personaEditable = true) { draft = it }
                    FlowRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        OutlinedButton(
                            enabled = !busy && draft.name.isNotBlank(),
                            onClick = { showPreview(draft, null, "") },
                        ) { Text(stringResource(R.string.uia_edit_preview)) }
                    }
                }
            }
        }
    }

    preview?.let { request ->
        val creating = request.id == null
        AlertDialog(
            onDismissRequest = { preview = null },
            title = { Text(stringResource(R.string.uia_edit_preview_title)) },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState())) {
                    request.changes?.let {
                        UiaChangeRows(it)
                        Text(
                            stringResource(R.string.uia_editor_full_text),
                            style = MaterialTheme.typography.titleSmall,
                            modifier = Modifier.padding(top = 16.dp, bottom = 4.dp),
                        )
                    }
                    Text(request.text, style = MaterialTheme.typography.bodySmall)
                    Text(
                        stringResource(
                            if (creating) R.string.uia_edit_preview_create else R.string.uia_edit_preview_save,
                        ),
                        style = MaterialTheme.typography.labelMedium,
                        modifier = Modifier.padding(top = 8.dp),
                    )
                }
            },
            confirmButton = {
                Button(
                    enabled = !busy,
                    onClick = {
                        preview = null
                        run {
                            val id = request.id
                            if (id == null) {
                                val created = withContext(Dispatchers.IO) {
                                    store.createUia(request.setup).also { notifyRoomModelChange() }
                                }
                                draft = emptyUiaSetup()
                                notice = context.getString(R.string.uia_edit_created, created.displayName(unnamed))
                            } else {
                                val saved = withContext(Dispatchers.IO) {
                                    store.updateUia(id, request.revision, request.setup).also { notifyRoomModelChange() }
                                }
                                leaveEdit()
                                notice = context.getString(R.string.uia_edit_saved, saved.displayName(unnamed))
                            }
                        }
                    },
                ) {
                    Text(
                        stringResource(
                            if (creating) R.string.uia_edit_confirm_create else R.string.uia_edit_confirm_save,
                        ),
                    )
                }
            },
            dismissButton = {
                TextButton(onClick = { preview = null }) { Text(stringResource(R.string.uia_edit_preview_close)) }
            },
        )
    }

    exporting?.let { request ->
        UiaExportDialog(
            export = request.export,
            busy = busy,
            onSave = {
                exporting = null
                exportId = request.id
                exportDigest = request.export.digest
                try {
                    exportPicker.launch(request.export.fileName)
                } catch (_: Exception) {
                    exportId = null
                    message = context.getString(R.string.uia_edit_failed)
                }
            },
            onClose = { exporting = null },
        )
    }

    importing?.let { request ->
        UiaImportDialog(
            preview = request.preview,
            busy = busy,
            onImport = { name ->
                importing = null
                run {
                    val created = withContext(Dispatchers.IO) {
                        store.importUia(request.text, request.preview.digest, name).also { notifyRoomModelChange() }
                    }
                    notice = context.getString(R.string.uia_edit_created, created.displayName(unnamed))
                }
            },
            onClose = { importing = null },
        )
    }

    pendingDelete?.let { profile ->
        val ordinal = ordinals.getOrNull(profiles.indexOfFirst { it.id == profile.id })
        val displayName = personalUiaChoiceLabel(profile.displayName(unnamed), ordinal)
        AlertDialog(
            onDismissRequest = { pendingDelete = null },
            title = { Text(stringResource(R.string.uia_edit_delete_title)) },
            text = { Text(stringResource(R.string.uia_edit_delete_text, displayName)) },
            confirmButton = {
                TextButton(
                    onClick = {
                        pendingDelete = null
                        run {
                            withContext(Dispatchers.IO) {
                                store.deleteUia(profile.id)
                                notifyRoomModelChange()
                            }
                            notice = context.getString(R.string.uia_edit_deleted, displayName)
                        }
                    },
                ) { Text(stringResource(R.string.uia_edit_delete)) }
            },
            dismissButton = {
                TextButton(onClick = { pendingDelete = null }) { Text(stringResource(R.string.uia_edit_cancel)) }
            },
        )
    }
}

/** The setup fields, shared by the forms for a new and an existing UIA. */
@Composable
private fun UiaSetupFields(setup: UiaSetup, personaEditable: Boolean, onChange: (UiaSetup) -> Unit) {
    OutlinedTextField(
        value = setup.name,
        // Keep supplementary Unicode characters intact. Rust validates the name.
        onValueChange = { if (it.length <= 120) onChange(setup.copy(name = it)) },
        label = { Text(stringResource(R.string.uia_edit_name)) },
        singleLine = true,
        modifier = Modifier.fillMaxWidth(),
    )
    OutlinedTextField(
        value = setup.identity,
        onValueChange = { onChange(setup.copy(identity = it.takeCodePoints(500))) },
        label = { Text(stringResource(R.string.uia_edit_identity)) },
        supportingText = { Text(stringResource(R.string.uia_edit_identity_hint)) },
        minLines = 2,
        modifier = Modifier.fillMaxWidth(),
    )
    OutlinedTextField(
        value = setup.personality,
        onValueChange = { onChange(setup.copy(personality = it.takeCodePoints(2000))) },
        label = { Text(stringResource(R.string.uia_edit_personality)) },
        supportingText = { Text(stringResource(R.string.uia_edit_personality_hint)) },
        minLines = 2,
        modifier = Modifier.fillMaxWidth(),
    )
    OutlinedTextField(
        value = setup.userName,
        onValueChange = { onChange(setup.copy(userName = it.takeCodePoints(80))) },
        label = { Text(stringResource(R.string.uia_edit_user_name)) },
        singleLine = true,
        modifier = Modifier.fillMaxWidth(),
    )
    OutlinedTextField(
        value = setup.userContext,
        onValueChange = { onChange(setup.copy(userContext = it.takeCodePoints(2000))) },
        label = { Text(stringResource(R.string.uia_edit_context)) },
        minLines = 3,
        modifier = Modifier.fillMaxWidth(),
    )
    if (personaEditable) {
        // Stays null until an entry changes, so that untouched definitions keep their exact content.
        UiaPersonaFields(setup.persona ?: UiaPersonaSetup()) { onChange(setup.copy(persona = it)) }
    } else {
        Text(stringResource(R.string.uia_persona_locked), style = MaterialTheme.typography.bodyMedium)
    }
    StatusMessage(stringResource(R.string.uia_edit_secrets))
}

/** Limits of the Rust compiler: one label, and a list of 16 labels with separators. */
private const val PERSONA_LABEL_CHARS = 96
private const val PERSONA_LIST_CHARS = 1600

@Composable
private fun UiaPersonaFields(persona: UiaPersonaSetup, onChange: (UiaPersonaSetup) -> Unit) {
    var expanded by rememberSaveable { mutableStateOf(false) }
    Text(stringResource(R.string.uia_persona_title), style = MaterialTheme.typography.titleSmall)
    Text(stringResource(R.string.uia_persona_hint), style = MaterialTheme.typography.bodyMedium)
    TextButton(onClick = { expanded = !expanded }) {
        Text(stringResource(if (expanded) R.string.uia_persona_hide else R.string.uia_persona_show))
    }
    if (!expanded) return
    val listHint = stringResource(R.string.uia_persona_list_hint)
    PersonaField(persona.gender, R.string.uia_persona_gender) { onChange(persona.copy(gender = it)) }
    PersonaField(persona.pronouns, R.string.uia_persona_pronouns, listHint, PERSONA_LIST_CHARS) {
        onChange(persona.copy(pronouns = it))
    }
    PersonaField(persona.formOfAddress, R.string.uia_persona_address) { onChange(persona.copy(formOfAddress = it)) }
    PersonaField(persona.age, R.string.uia_persona_age, stringResource(R.string.uia_persona_age_hint)) {
        // The timezone belongs to the birth date and is not shown here.
        onChange(persona.copy(age = it, timezone = if (it.isBlank()) "" else persona.timezone))
    }
    PersonaField(persona.traits, R.string.uia_persona_traits, listHint, PERSONA_LIST_CHARS) {
        onChange(persona.copy(traits = it))
    }
    PersonaField(persona.communicationStyle, R.string.uia_persona_style) {
        onChange(persona.copy(communicationStyle = it))
    }
    PersonaField(persona.interests, R.string.uia_persona_interests, listHint, PERSONA_LIST_CHARS) {
        onChange(persona.copy(interests = it))
    }
    PersonaField(persona.humor, R.string.uia_persona_humor) { onChange(persona.copy(humor = it)) }
    PersonaField(persona.relationshipStyle, R.string.uia_persona_relationship) {
        onChange(persona.copy(relationshipStyle = it))
    }
    PersonaField(persona.language, R.string.uia_persona_language, stringResource(R.string.uia_persona_language_hint)) {
        onChange(persona.copy(language = it))
    }
    Row(
        Modifier.fillMaxWidth(),
        horizontalArrangement = Arrangement.spacedBy(12.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Column(Modifier.weight(1f)) {
            Text(stringResource(R.string.uia_persona_learning))
            Text(stringResource(R.string.uia_persona_learning_hint), style = MaterialTheme.typography.bodySmall)
        }
        Switch(
            checked = persona.proposeLearning,
            onCheckedChange = { onChange(persona.copy(proposeLearning = it)) },
        )
    }
}

@Composable
private fun PersonaField(
    value: String,
    label: Int,
    hint: String? = null,
    limit: Int = PERSONA_LABEL_CHARS,
    onChange: (String) -> Unit,
) {
    OutlinedTextField(
        value = value,
        onValueChange = { onChange(it.takeCodePoints(limit)) },
        label = { Text(stringResource(label)) },
        supportingText = hint?.let { { Text(it) } },
        singleLine = true,
        modifier = Modifier.fillMaxWidth(),
    )
}

/** Id der eingebauten Telefon-UIA (`PHONE_UIA_ID` im Rust-Kern); sie ist weder bearbeitbar noch löschbar. */
private const val BUILTIN_UIA_ID = "harwness.agent.phone-uia@1"
