package dev.harw.mobile

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.text.format.Formatter
import android.widget.Toast
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContract
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.AttachFile
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileChatFile

internal class ChatFileComposer(
    val slot: ChatFileSlot,
    val generation: Long?,
    val drafts: ChatFileDrafts,
    val requests: ChatFileRequests,
    val supported: Boolean?,
    val current: () -> Boolean,
) {
    val files get() = drafts[slot]
    val canSend get() = files.isEmpty() || supported == true && files.readyFor(generation)
}

@Composable
internal fun chatFileComposer(
    window: HarwWindowModel, connection: HarwConnection, state: WorkspaceState, slot: ChatFileSlot,
    current: () -> Boolean,
): ChatFileComposer {
    val supported by produceState<Boolean?>(null, connection, state.online, state.generation) {
        value = if (state.online) connection.supportsChatFiles() else null
    }
    return ChatFileComposer(slot, state.generation, window.chatFiles, window.chatFileRequests, supported) {
        val now = connection.state.value
        now.online && now.generation == state.generation && ChatFileOwner.of(now) == slot.owner && current()
    }
}

@Composable
internal fun ChatFilePicker(binding: ChatFileComposer, enabled: Boolean, visible: Boolean = true) {
    val context = LocalContext.current
    var launchId by rememberSaveable { mutableStateOf<String?>(null) }
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenMultipleDocuments()) { uris ->
        val matched = binding.requests.takePick(launchId, binding.slot, binding.generation)
        launchId = null
        if (uris.isEmpty()) return@rememberLauncherForActivityResult
        if (!matched || !binding.current() || !enabled) {
            Toast.makeText(context, R.string.chat_file_owner_changed, Toast.LENGTH_LONG).show()
            return@rememberLauncherForActivityResult
        }
        val epoch = binding.generation ?: return@rememberLauncherForActivityResult
        if (uris.size > MaxChatFiles - binding.files.size) {
            Toast.makeText(context, R.string.chat_file_count_limit, Toast.LENGTH_LONG).show()
        } else {
            binding.drafts.add(context, binding.slot, epoch, uris)
        }
    }
    if (!visible) return
    IconButton(enabled = enabled && launchId == null && binding.supported != null, onClick = {
        if (binding.supported != true || binding.files.size >= MaxChatFiles) {
            val message = if (binding.supported == true) R.string.chat_file_count_limit else R.string.chat_file_unsupported
            Toast.makeText(context, message, Toast.LENGTH_LONG).show()
        } else if (binding.current()) {
            val epoch = binding.generation ?: return@IconButton
            launchId = binding.requests.beginPick(binding.slot, epoch).id
            try {
                picker.launch(arrayOf("*/*"))
            } catch (_: Exception) {
                binding.requests.takePick(launchId, binding.slot, epoch)
                launchId = null
                Toast.makeText(context, R.string.chat_file_open_failed, Toast.LENGTH_LONG).show()
            }
        }
    }) {
        val label = if (binding.supported == false) R.string.chat_file_unsupported else R.string.chat_file_attach
        Icon(Icons.Outlined.AttachFile, stringResource(label))
    }
}

@Composable
internal fun ChatFileDraftRows(binding: ChatFileComposer, enabled: Boolean) {
    val context = LocalContext.current
    if (binding.files.isEmpty()) return
    Column(Modifier.fillMaxWidth().heightIn(max = 170.dp).verticalScroll(rememberScrollState())) {
        for (file in binding.files) {
            val expired = file.generation != binding.generation
            val retry = file.phase != ChatFilePhase.Reading && (expired || file.phase == ChatFilePhase.Failed)
            Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) {
                    Text(file.name, maxLines = 1, overflow = TextOverflow.Ellipsis)
                    val status = when {
                        expired -> R.string.chat_file_reconnect
                        file.phase == ChatFilePhase.Reading -> R.string.chat_file_reading
                        file.phase == ChatFilePhase.Ready -> R.string.chat_file_ready
                        file.phase == ChatFilePhase.Uploading -> R.string.chat_file_uploading
                        file.phase == ChatFilePhase.Uploaded -> R.string.chat_file_uploaded
                        else -> R.string.chat_file_failed
                    }
                    Text(listOfNotNull(file.size?.let { Formatter.formatFileSize(context, it) },
                        stringResource(status), file.error).joinToString(" · "), style = MaterialTheme.typography.labelSmall)
                }
                if (retry) TextButton(enabled = enabled && binding.supported == true, onClick = {
                    binding.generation?.takeIf { binding.current() }?.let {
                        binding.drafts.retry(context, binding.slot, file, it)
                    }
                }) { Text(stringResource(R.string.chat_file_retry)) }
                TextButton(enabled = enabled, onClick = { if (binding.current()) binding.drafts.remove(binding.slot, file.id) }) {
                    Text(stringResource(R.string.chat_attachment_remove))
                }
            }
        }
    }
}

internal data class ChatFileDownload(val itemId: String, val index: UInt, val file: MobileChatFile)

@Composable
internal fun ChatFileLinks(
    files: List<MobileChatFile>, onSave: ((Int, MobileChatFile) -> Unit)?,
) {
    val context = LocalContext.current
    Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
        files.forEachIndexed { index, file ->
            TextButton(enabled = onSave != null, onClick = { onSave?.invoke(index, file) }) {
                Text(stringResource(R.string.chat_file_save, file.name, Formatter.formatFileSize(context, file.sizeBytes.toLong())))
            }
        }
    }
}

private object CreateChatDocument : ActivityResultContract<MobileChatFile, Uri?>() {
    override fun createIntent(context: Context, input: MobileChatFile): Intent =
        ActivityResultContracts.CreateDocument(input.mime.ifBlank { "application/octet-stream" })
            .createIntent(context, safeChatFileName(input.name, context.getString(R.string.small_screen_file_fallback_name)))

    override fun parseResult(resultCode: Int, intent: Intent?): Uri? =
        ActivityResultContracts.CreateDocument("application/octet-stream").parseResult(resultCode, intent)
}

@Composable
internal fun rememberChatFileSaver(
    window: HarwWindowModel,
    connection: HarwConnection,
    slot: ChatFileSlot,
    generation: Long?,
    revision: UInt?,
): (ChatFileDownload) -> Unit {
    val app = LocalContext.current.applicationContext
    val requests = window.chatFileRequests
    var launchId by rememberSaveable { mutableStateOf<String?>(null) }
    fun notice(id: Int) = Toast.makeText(app, app.harwDisplayContext().getString(id), Toast.LENGTH_LONG).show()

    val picker = rememberLauncherForActivityResult(CreateChatDocument) { uri ->
        val id = launchId
        launchId = null
        val target = requests.save?.target?.takeIf { it.ticket.id == id } ?: return@rememberLauncherForActivityResult
        if (uri == null || uri.scheme != "content" || target.ticket.slot != slot || !target.current(window, connection)) {
            requests.discardSave(target)
            if (uri != null) notice(R.string.chat_file_save_failed)
            return@rememberLauncherForActivityResult
        }
        val current = { target.current(window, connection) }
        val started = requests.write(target, current, copy = { privateFile ->
            withContext(Dispatchers.IO) {
                val task = currentCoroutineContext()
                privateFile.inputStream().use { input ->
                    check(current())
                    val out = app.contentResolver.openOutputStream(uri, "wt") ?: error("Datei nicht beschreibbar.")
                    out.use {
                        val count = copyChatFile(input, it, target.row.file.sizeBytes.toLong()) {
                            task.ensureActive()
                            check(current())
                        }
                        check(count.toULong() == target.row.file.sizeBytes)
                    }
                }
            }
        }, done = { notice(if (it) R.string.chat_file_saved else R.string.chat_file_save_failed) })
        if (started == null) notice(R.string.chat_file_save_failed)
    }

    val pending = requests.save
    LaunchedEffect(pending, slot, generation, revision, launchId) {
        if (launchId != null || pending?.phase != ChatSavePhase.Ready) return@LaunchedEffect
        val target = pending.target
        if (target.ticket.slot != slot || !target.current(window, connection)) {
            requests.discardSave(target)
            return@LaunchedEffect
        }
        if (requests.choose(target)) {
            launchId = target.ticket.id
            try {
                picker.launch(target.row.file)
            } catch (_: Exception) {
                launchId = null
                requests.discardSave(target)
                notice(R.string.chat_file_open_failed)
            }
        }
    }

    return save@{ row ->
        if (generation == null || revision == null) return@save
        if (launchId != null) {
            notice(R.string.chat_file_save_busy)
            return@save
        }
        val target = ChatFileSaveTarget(ChatFileTicket(slot, generation), window.projectKey, revision, row)
        val started = requests.prepare(target, allocate = {
            ChatFileCache.temporary(app).also { check(it.delete()) }
        }, download = { path ->
            connection.saveChatFile(slot, generation, row, path)
        }, current = { target.current(window, connection) }, failure = { notice(R.string.chat_file_save_failed) })
        if (started != null) {
            Toast.makeText(app, app.harwDisplayContext().getString(R.string.chat_file_downloading, row.file.name), Toast.LENGTH_SHORT).show()
        } else {
            notice(if (requests.save != null) R.string.chat_file_save_busy else R.string.chat_file_save_failed)
        }
    }
}
