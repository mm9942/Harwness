package dev.harw.mobile

import android.content.ContentResolver
import android.content.Context
import android.net.Uri
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import java.nio.ByteBuffer
import java.nio.charset.CharacterCodingException
import kotlinx.coroutines.CancellationException
import uniffi.harw_mobile_ffi.DeviceException
import uniffi.harw_mobile_ffi.UiaExport
import uniffi.harw_mobile_ffi.UiaField
import uniffi.harw_mobile_ffi.UiaFieldChange
import uniffi.harw_mobile_ffi.UiaFieldValue
import uniffi.harw_mobile_ffi.UiaImportPreview
import uniffi.harw_mobile_ffi.UiaTransferException

/** Size limit of a persona file (`PersonaDocument::MAX_BYTES`); Rust checks it again. */
private const val MAX_UIA_FILE_BYTES = 28L * 1024

internal fun uiaFieldLabel(field: UiaField): Int = when (field) {
    UiaField.NAME -> R.string.uia_editor_field_name
    UiaField.IDENTITY -> R.string.uia_editor_field_identity
    UiaField.PERSONALITY -> R.string.uia_editor_field_personality
    UiaField.USER_NAME -> R.string.uia_editor_field_user_name
    UiaField.USER_CONTEXT -> R.string.uia_editor_field_context
    UiaField.GENDER -> R.string.uia_persona_gender
    UiaField.PRONOUNS -> R.string.uia_persona_pronouns
    UiaField.FORM_OF_ADDRESS -> R.string.uia_persona_address
    UiaField.AGE -> R.string.uia_persona_age
    UiaField.TRAITS -> R.string.uia_persona_traits
    UiaField.COMMUNICATION_STYLE -> R.string.uia_persona_style
    UiaField.INTERESTS -> R.string.uia_persona_interests
    UiaField.HUMOR -> R.string.uia_persona_humor
    UiaField.RELATIONSHIP_STYLE -> R.string.uia_persona_relationship
    UiaField.LANGUAGE -> R.string.uia_persona_language
    UiaField.LEARNING -> R.string.uia_persona_learning
    UiaField.REFLECTION -> R.string.uia_editor_field_reflection
    UiaField.BY_LANGUAGE -> R.string.uia_editor_field_by_language
    UiaField.INITIATIVE -> R.string.uia_editor_field_initiative
    UiaField.WORKING_STYLE -> R.string.uia_editor_field_working_style
    UiaField.ANNIVERSARY -> R.string.uia_editor_field_anniversary
}

internal fun uiaTransferError(error: UiaTransferException): Int = when (error) {
    is UiaTransferException.Unavailable -> R.string.uia_editor_error_unavailable
    is UiaTransferException.Missing -> R.string.uia_editor_error_missing
    is UiaTransferException.NotExportable -> R.string.uia_editor_error_not_exportable
    is UiaTransferException.TooLarge -> R.string.uia_editor_error_too_large
    is UiaTransferException.Unsupported -> R.string.uia_editor_error_unsupported
    is UiaTransferException.Invalid -> R.string.uia_editor_error_invalid
    is UiaTransferException.InvalidName -> R.string.uia_editor_error_name
    is UiaTransferException.Changed -> R.string.uia_editor_error_changed
    is UiaTransferException.Storage -> R.string.uia_editor_error_storage
}

/** Blocking. The file is data of any origin; only its size and encoding are checked here. */
internal fun readUiaFile(context: Context, uri: Uri): String {
    if (uri.scheme != ContentResolver.SCHEME_CONTENT) throw UiaTransferException.Storage()
    try {
        val stream = context.contentResolver.openInputStream(uri) ?: throw UiaTransferException.Storage()
        val bytes = stream.use { readSafBytes(it, MAX_UIA_FILE_BYTES) }
        return Charsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString()
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: DeviceException.TooLarge) {
        throw UiaTransferException.TooLarge()
    } catch (_: CharacterCodingException) {
        throw UiaTransferException.Unsupported()
    } catch (_: Exception) {
        throw UiaTransferException.Storage()
    }
}

/** Blocking. Replaces the content of the document the user chose or created. */
internal fun writeUiaFile(context: Context, uri: Uri, text: String) {
    if (uri.scheme != ContentResolver.SCHEME_CONTENT) throw UiaTransferException.Storage()
    try {
        val stream = context.contentResolver.openOutputStream(uri, "wt") ?: throw UiaTransferException.Storage()
        stream.use { it.write(text.toByteArray(Charsets.UTF_8)) }
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        throw UiaTransferException.Storage()
    }
}

@Composable
private fun shownUiaValue(field: UiaField, value: String): String = when {
    field == UiaField.LEARNING ->
        stringResource(if (value.isEmpty()) R.string.uia_editor_off else R.string.uia_editor_on)
    value.isEmpty() -> stringResource(R.string.uia_editor_not_stated)
    else -> value
}

/** What an edit changes, one entry below the other. */
@Composable
internal fun UiaChangeRows(changes: List<UiaFieldChange>) {
    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(stringResource(R.string.uia_editor_changes), style = MaterialTheme.typography.titleSmall)
        if (changes.isEmpty()) {
            Text(stringResource(R.string.uia_editor_no_changes), style = MaterialTheme.typography.bodyMedium)
        }
        changes.forEach { change ->
            Column {
                Text(stringResource(uiaFieldLabel(change.field)), style = MaterialTheme.typography.labelLarge)
                Text(
                    stringResource(R.string.uia_editor_before, shownUiaValue(change.field, change.before)),
                    style = MaterialTheme.typography.bodySmall,
                )
                Text(
                    stringResource(R.string.uia_editor_after, shownUiaValue(change.field, change.after)),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
    }
}

/** Entries of a file. One without a value that can be shown has only its label. */
@Composable
internal fun UiaValueRows(values: List<UiaFieldValue>) {
    values.forEach { entry ->
        Column {
            Text(stringResource(uiaFieldLabel(entry.field)), style = MaterialTheme.typography.labelLarge)
            if (entry.value.isNotEmpty()) Text(entry.value, style = MaterialTheme.typography.bodySmall)
        }
    }
}

/** Shows the exact file before the user chooses where to save it. */
@Composable
internal fun UiaExportDialog(export: UiaExport, busy: Boolean, onSave: () -> Unit, onClose: () -> Unit) {
    AlertDialog(
        onDismissRequest = onClose,
        title = { Text(stringResource(R.string.uia_editor_export_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(R.string.uia_editor_export_note), style = MaterialTheme.typography.bodyMedium)
                if (export.omitted.isNotEmpty()) {
                    Text(
                        stringResource(R.string.uia_editor_export_omitted),
                        style = MaterialTheme.typography.titleSmall,
                    )
                    UiaValueRows(export.omitted.map { UiaFieldValue(it, "") })
                }
                Text(export.text, style = MaterialTheme.typography.bodySmall, fontFamily = FontFamily.Monospace)
                Text(
                    stringResource(R.string.uia_editor_digest, export.digest),
                    style = MaterialTheme.typography.labelSmall,
                )
            }
        },
        confirmButton = {
            Button(enabled = !busy, onClick = onSave) { Text(stringResource(R.string.uia_editor_export_save)) }
        },
        dismissButton = { TextButton(onClick = onClose) { Text(stringResource(R.string.uia_editor_close)) } },
    )
}

/** Shows what an import creates and what it leaves out. [onImport] gets the confirmed name. */
@Composable
internal fun UiaImportDialog(
    preview: UiaImportPreview,
    busy: Boolean,
    onImport: (String) -> Unit,
    onClose: () -> Unit,
) {
    var name by rememberSaveable(preview.digest) { mutableStateOf(preview.setup.name) }
    AlertDialog(
        onDismissRequest = onClose,
        title = { Text(stringResource(R.string.uia_editor_import_title)) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(R.string.uia_editor_import_note), style = MaterialTheme.typography.bodyMedium)
                OutlinedTextField(
                    value = name,
                    // Same limit as the form. Rust validates the name.
                    onValueChange = { if (it.length <= 120) name = it },
                    label = { Text(stringResource(R.string.uia_edit_name)) },
                    singleLine = true,
                    modifier = Modifier.fillMaxWidth(),
                )
                // The name has its own field above.
                val values = preview.values.filter { it.field != UiaField.NAME }
                if (values.isNotEmpty()) {
                    Text(
                        stringResource(R.string.uia_editor_import_values),
                        style = MaterialTheme.typography.titleSmall,
                    )
                    UiaValueRows(values)
                }
                if (preview.omitted.isNotEmpty()) {
                    Text(
                        stringResource(R.string.uia_editor_import_omitted),
                        style = MaterialTheme.typography.titleSmall,
                    )
                    UiaValueRows(preview.omitted)
                }
                Text(
                    stringResource(R.string.uia_editor_digest, preview.digest),
                    style = MaterialTheme.typography.labelSmall,
                )
            }
        },
        confirmButton = {
            Button(enabled = !busy && name.isNotBlank(), onClick = { onImport(name) }) {
                Text(stringResource(R.string.uia_editor_import_confirm))
            }
        },
        dismissButton = { TextButton(onClick = onClose) { Text(stringResource(R.string.uia_editor_close)) } },
    )
}
