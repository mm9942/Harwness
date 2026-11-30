package dev.harw.mobile

import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.OpenableColumns
import android.provider.DocumentsContract
import android.text.format.Formatter
import androidx.activity.compose.LocalActivityResultRegistryOwner
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.compose.BackHandler
import androidx.activity.result.contract.ActivityResultContract
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.Folder
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.currentStateAsState
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext

private object SaveCloudDocument : ActivityResultContract<String, Uri?>() {
    override fun createIntent(context: Context, input: String): Intent =
        ActivityResultContracts.CreateDocument(cloudViewerMime(input) ?: "application/octet-stream").createIntent(context, input)
    override fun parseResult(resultCode: Int, intent: Intent?): Uri? =
        ActivityResultContracts.CreateDocument("application/octet-stream").parseResult(resultCode, intent)
}

private val CloudFileIssue.message: Int get() = when (this) {
    CloudFileIssue.Offline -> R.string.cloud_files_offline
    CloudFileIssue.OnionRequired -> R.string.cloud_files_onion
    CloudFileIssue.IdentityChanged -> R.string.cloud_files_identity
    CloudFileIssue.Unsupported -> R.string.cloud_files_unsupported
    CloudFileIssue.NotShared -> R.string.cloud_files_not_shared
    CloudFileIssue.Revoked -> R.string.cloud_files_revoked
    CloudFileIssue.Changed -> R.string.cloud_files_changed
    CloudFileIssue.TooLarge -> R.string.cloud_files_large
    CloudFileIssue.TransferFailed -> R.string.cloud_files_failed
    CloudFileIssue.Storage -> R.string.cloud_files_storage
    CloudFileIssue.NoViewer -> R.string.cloud_files_no_viewer
    CloudFileIssue.InvalidProfile -> R.string.cloud_files_invalid_profile
    CloudFileIssue.Cancelled -> R.string.cloud_files_cancelled
}

/** The Activity registry can deliver immediately on registration, including after the PIN gate.
 * The key identifies one in-memory visit across configuration changes. */
@Composable
private fun <I> rememberFilePicker(key: String, contract: ActivityResultContract<I, Uri?>, receive: (Uri?) -> Unit): ActivityResultLauncher<I>? {
    val registry = checkNotNull(LocalActivityResultRegistryOwner.current).activityResultRegistry
    val callback by rememberUpdatedState(receive)
    var picker by remember(key, registry) { mutableStateOf<ActivityResultLauncher<I>?>(null) }
    DisposableEffect(key, registry) {
        val launcher = registry.register(key, contract) { uri -> callback(uri) }
        picker = launcher
        onDispose { launcher.unregister() }
    }
    return picker
}

@Composable
internal fun CloudFilesScreen(browser: CloudFileBrowser, onBack: () -> Unit) {
    val context = LocalContext.current
    val app = context.applicationContext
    val ownerCurrent = browser.ownerCurrent
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val lifecycleState by lifecycle.currentStateAsState()
    var saved by remember { mutableStateOf(false) }
    val back = { browser.back(onBack) }
    BackHandler(onBack = back)
    DisposableEffect(browser, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_PAUSE -> browser.cancel()
                Lifecycle.Event.ON_RESUME -> {
                    if (browser.saveRequest == null && !browser.awaitingProfile && browser.profileDocument == null && !browser.busy) {
                        browser.refresh()
                    }
                }
                else -> Unit
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer); browser.cancel() }
    }
    val add = rememberFilePicker(browser.pickerKey + "-profile", remember { ActivityResultContracts.OpenDocument() }, browser::receiveProfile)
    val profileUri = browser.profileDocument
    LaunchedEffect(browser, profileUri, lifecycleState) {
        val uri = profileUri ?: return@LaunchedEffect
        if (lifecycleState != Lifecycle.State.RESUMED || !browser.takeProfile(uri)) return@LaunchedEffect
        browser.add {
            withContext(Dispatchers.IO) {
                try {
                    app.contentResolver.openInputStream(uri)?.use(::readProfileDocument)
                        ?: throw IllegalArgumentException()
                } catch (_: Exception) {
                    throw CloudFileException(CloudFileIssue.InvalidProfile)
                }
            }
        }
    }
    val save = rememberFilePicker(browser.pickerKey, SaveCloudDocument) { uri ->
        browser.receiveDestination(uri?.takeIf { it.scheme == "content" && DocumentsContract.isDocumentUri(app, it) })
    }
    val request = browser.saveRequest
    LaunchedEffect(browser, request, lifecycleState) {
        val selection = request ?: return@LaunchedEffect
        val uri = selection.destination ?: return@LaunchedEffect
        if (lifecycleState != Lifecycle.State.RESUMED || !browser.takeSave(selection)) return@LaunchedEffect
        var targetWasEmpty: Boolean? = null
        browser.transfer(selection.entry, onFailure = { discardNewCloudDocument(app, uri, targetWasEmpty) }) { local ->
            withContext(Dispatchers.IO) {
                targetWasEmpty = cloudDocumentEmpty(app, uri)
                val task = currentCoroutineContext()
                local.ready.inputStream().use { input ->
                    val output = app.contentResolver.openOutputStream(uri, "wt") ?: throw java.io.IOException()
                    output.use { out ->
                        val written = copyChatFile(input, out, local.size) {
                            task.ensureActive()
                            if (!ownerCurrent() || !CloudFileHandoff.current(local)) throw CloudFileException(CloudFileIssue.Revoked)
                        }
                        if (written != local.size) throw java.io.IOException()
                    }
                }
            }
            saved = true
        }
    }

    Column(Modifier.fillMaxSize()) {
        HarwHeader(title = stringResource(R.string.cloud_files_title), onBack = back) {}
        val folder = browser.folder
        if (folder == null) {
            if (browser.device == null) {
                Row(Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 12.dp)) {
                    CloudFilesTab.entries.forEach { tab ->
                        FilterChip(
                            selected = browser.tab == tab, onClick = { browser.tab = tab },
                            label = { Text(stringResource(when (tab) {
                                CloudFilesTab.Devices -> R.string.cloud_files_devices
                                CloudFilesTab.Folders -> R.string.cloud_files_folders
                                CloudFilesTab.Profiles -> R.string.cloud_files_profiles
                            })) },
                            modifier = Modifier.padding(end = 6.dp),
                        )
                    }
                }
            }
        } else {
            Text("${cloudDisplayName(folder.source.label)} · ${cloudDisplayName(folder.export.label)}",
                Modifier.padding(horizontal = 16.dp), style = MaterialTheme.typography.titleMedium)
            Row(Modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 8.dp)) {
                folder.crumbs.forEachIndexed { index, crumb ->
                    TextButton(onClick = { browser.breadcrumb(index) }, enabled = index != folder.crumbs.lastIndex) {
                        Text(crumb.label)
                    }
                }
            }
            Row(Modifier.padding(horizontal = 16.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(stringResource(R.string.cloud_files_hidden), Modifier.weight(1f))
                Switch(checked = browser.hidden, onCheckedChange = browser::toggleHidden)
            }
        }
        Row(Modifier.padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = { saved = false; browser.refresh() }, enabled = !browser.busy) {
                Text(stringResource(R.string.cloud_files_refresh))
            }
            if (browser.busy) {
                TextButton(onClick = { browser.cancel(); browser.issue = CloudFileIssue.Cancelled }) {
                    Text(stringResource(R.string.cloud_files_cancel))
                }
            }
            if (folder == null && browser.tab == CloudFilesTab.Profiles) {
                TextButton(enabled = !browser.busy && add != null && !browser.awaitingProfile, onClick = {
                    try {
                        browser.awaitingProfile = true
                        add?.launch(arrayOf("application/json", "application/octet-stream", "text/plain"))
                    } catch (_: android.content.ActivityNotFoundException) {
                        browser.receiveProfile(null)
                        browser.issue = CloudFileIssue.InvalidProfile
                    }
                }) { Text(stringResource(R.string.cloud_files_add)) }
            }
        }
        if (browser.busy) {
            val progress = browser.progress
            if (progress == null) LinearProgressIndicator(Modifier.fillMaxWidth()) else {
                LinearProgressIndicator(progress = { if (progress.second == 0L) 0f else progress.first.toFloat() / progress.second },
                    modifier = Modifier.fillMaxWidth())
                Text("${Formatter.formatFileSize(context, progress.first)} / ${Formatter.formatFileSize(context, progress.second)}",
                    Modifier.padding(horizontal = 16.dp), style = MaterialTheme.typography.bodySmall)
            }
        }
        browser.issue?.let { Text(stringResource(it.message), Modifier.padding(horizontal = 16.dp)) }
        if (saved) Text(stringResource(R.string.cloud_files_saved), Modifier.padding(horizontal = 16.dp))
        if (folder == null) {
            CloudFilesCatalog(browser, Modifier.weight(1f))
        } else {
            val listing = browser.page
            LazyColumn(Modifier.weight(1f).fillMaxWidth()) {
                item {
                    TextButton(onClick = { browser.breadcrumb(folder.crumbs.lastIndex - 1) },
                        enabled = folder.crumbs.size > 1) { Text("..") }
                }
                if (listing != null) {
                    if (listing.entries.isEmpty()) item {
                        Text(stringResource(R.string.cloud_files_empty_folder), Modifier.padding(16.dp))
                    }
                    items(listing.entries, key = { it.reference }) { entry ->
                        val name = cloudDisplayName(entry.label)
                        val open = {
                            saved = false
                            if (entry.isDirectory) browser.descend(entry)
                            else if (cloudViewerMime(name) == null) browser.issue = CloudFileIssue.NoViewer
                            else browser.transfer(entry) { local ->
                                if (lifecycle.currentState != Lifecycle.State.RESUMED) throw CloudFileException(CloudFileIssue.Cancelled)
                                CloudFileHandoff.view(context, local, name, folder.source.id, folder.export.id, ownerCurrent)
                            }
                        }
                        Row(Modifier.fillMaxWidth().clickable(enabled = !browser.busy, onClick = open)
                            .padding(horizontal = 16.dp, vertical = 6.dp), verticalAlignment = Alignment.CenterVertically) {
                            Icon(if (entry.isDirectory) Icons.Outlined.Folder else Icons.Outlined.Description, null)
                            Column(Modifier.weight(1f).padding(horizontal = 8.dp)) {
                                Text(name, maxLines = 2, overflow = TextOverflow.Ellipsis)
                                entry.size?.let { Text(Formatter.formatFileSize(context, it), style = MaterialTheme.typography.labelSmall) }
                            }
                            if (!entry.isDirectory) TextButton(enabled = !browser.busy && save != null && request == null, onClick = {
                                val launcher = save
                                if (launcher != null && browser.beginSave(entry)) {
                                    try {
                                        saved = false
                                        launcher.launch(name)
                                    } catch (_: android.content.ActivityNotFoundException) {
                                        browser.receiveDestination(null)
                                        browser.issue = CloudFileIssue.Storage
                                    }
                                }
                            }) { Text(stringResource(R.string.cloud_files_save)) }
                        }
                    }
                    item {
                        Row {
                            if (browser.hasPrevious) TextButton(onClick = browser::previousPage) { Text(stringResource(R.string.cloud_files_previous)) }
                            if (listing.nextCursor != null) TextButton(onClick = browser::nextPage) { Text(stringResource(R.string.cloud_files_next)) }
                        }
                    }
                }
            }
            Text(stringResource(R.string.cloud_files_copy_notice), Modifier.padding(horizontal = 16.dp, vertical = 6.dp),
                style = MaterialTheme.typography.bodySmall)
        }
    }
}

private fun cloudDocumentEmpty(app: Context, uri: Uri): Boolean = try {
    app.contentResolver.query(uri, arrayOf(OpenableColumns.SIZE), null, null, null)?.use { cursor ->
        cursor.moveToFirst() && !cursor.isNull(0) && cursor.getLong(0) == 0L
    } == true
} catch (_: Exception) { false }

private suspend fun discardNewCloudDocument(app: Context, uri: Uri, emptyBeforeWrite: Boolean?) {
    withContext(kotlinx.coroutines.NonCancellable + Dispatchers.IO) {
        // A document provider can return an existing replacement target or omit its size.
        if (emptyBeforeWrite ?: cloudDocumentEmpty(app, uri)) {
            try { DocumentsContract.deleteDocument(app.contentResolver, uri) } catch (_: Exception) { }
        }
    }
}

@Composable
private fun CloudFilesCatalog(browser: CloudFileBrowser, modifier: Modifier) {
    val device = browser.device
    var forget by remember { mutableStateOf<CloudFileSource?>(null) }
    forget?.let { source ->
        AlertDialog(onDismissRequest = { forget = null }, title = { Text(stringResource(R.string.cloud_files_forget, cloudDisplayName(source.label))) },
            confirmButton = { TextButton(onClick = { forget = null; browser.forget(source) }) { Text(stringResource(R.string.cloud_files_remove)) } },
            dismissButton = { TextButton(onClick = { forget = null }) { Text(stringResource(R.string.cloud_files_cancel)) } })
    }
    val profiles = browser.tab == CloudFilesTab.Profiles
    val rows = if (profiles) browser.catalog else browser.devices.filter { device == null || it.source.id == device.id }
    LazyColumn(modifier.fillMaxWidth().padding(horizontal = 16.dp)) {
        if (device != null) item { Text(cloudDisplayName(device.label), style = MaterialTheme.typography.titleMedium) }
        if (!browser.busy && rows.isEmpty()) item {
            val failure = browser.catalog.firstNotNullOfOrNull { it.issue }
            Text(stringResource(if (profiles) R.string.cloud_files_no_profiles else failure?.message ?: R.string.cloud_files_no_shares))
        }
        for (row in rows) {
            val label = cloudDisplayName(row.source.label)
            val sourceName = if (browser.catalog.count { it.source.label == row.source.label } > 1)
                "$label · ${row.source.id.takeLast(12)}" else label
            val availability = row.issue?.message ?: if (row.exports.isEmpty()) R.string.cloud_files_not_shared else R.string.cloud_files_available
            if (profiles || (browser.tab == CloudFilesTab.Devices && device == null)) item(key = row.source.id) {
                Row(Modifier.fillMaxWidth().clickable(enabled = !profiles && row.exports.isNotEmpty()) { browser.device = row.source }
                    .padding(vertical = 10.dp), verticalAlignment = Alignment.CenterVertically) {
                    Column(Modifier.weight(1f)) {
                        Text(sourceName, style = MaterialTheme.typography.titleMedium)
                        Text(stringResource(availability), style = MaterialTheme.typography.bodySmall)
                    }
                    if (profiles && row.source.removable) TextButton(onClick = { forget = row.source }) {
                        Text(stringResource(R.string.cloud_files_remove))
                    }
                }
            } else if (row.issue != null) item {
                Text("$sourceName · ${stringResource(availability)}", Modifier.padding(vertical = 8.dp))
            } else items(row.exports) { export ->
                Row(Modifier.fillMaxWidth().clickable { browser.enter(row.source, export) }.padding(vertical = 10.dp),
                    verticalAlignment = Alignment.CenterVertically) {
                    Icon(Icons.Outlined.Folder, null)
                    Column(Modifier.padding(start = 12.dp)) {
                        Text(cloudDisplayName(export.label))
                        Text("$sourceName · ${stringResource(availability)}", style = MaterialTheme.typography.bodySmall)
                    }
                }
            }
        }
    }
}
