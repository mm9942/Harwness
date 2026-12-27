package dev.harw.mobile

import android.content.ActivityNotFoundException
import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.content.Intent
import android.net.Uri
import android.provider.DocumentsContract
import android.provider.OpenableColumns
import android.text.format.Formatter
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivityResultRegistryOwner
import androidx.activity.result.ActivityResultLauncher
import androidx.activity.result.contract.ActivityResultContract
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.CheckCircle
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Description
import androidx.compose.material.icons.outlined.Folder
import androidx.compose.material.icons.outlined.MoreVert
import androidx.compose.material.icons.outlined.Search
import androidx.compose.material.icons.outlined.SwapVert
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.compose.currentStateAsState
import java.text.DateFormat
import java.util.Date
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileTransfer
import uniffi.harw_mobile_ffi.MobileTransferFailure
import uniffi.harw_mobile_ffi.MobileTransferFile
import uniffi.harw_mobile_ffi.MobileTransferKind
import uniffi.harw_mobile_ffi.MobileTransferState
import uniffi.harw_mobile_ffi.MobileTrashEntry

private object SaveCloudDocument : ActivityResultContract<String, Uri?>() {
    override fun createIntent(context: Context, input: String): Intent =
        ActivityResultContracts.CreateDocument(cloudViewerMime(input) ?: "application/octet-stream").createIntent(context, input)
    override fun parseResult(resultCode: Int, intent: Intent?): Uri? =
        ActivityResultContracts.CreateDocument("application/octet-stream").parseResult(resultCode, intent)
}

internal val CloudFileIssue.message: Int get() = when (this) {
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
    CloudFileIssue.Busy -> R.string.cloud_edit_issue_busy
    CloudFileIssue.NotWritable -> R.string.cloud_edit_issue_not_writable
    CloudFileIssue.Exists -> R.string.cloud_edit_issue_exists
    CloudFileIssue.NotEmpty -> R.string.cloud_edit_issue_not_empty
    CloudFileIssue.NoSpace -> R.string.cloud_edit_issue_no_space
    CloudFileIssue.PatchMismatch -> R.string.cloud_edit_issue_patch
    CloudFileIssue.CannotKeepAttributes -> R.string.cloud_edit_issue_attributes
    CloudFileIssue.HoldsPrivatePath -> R.string.cloud_edit_issue_private
    CloudFileIssue.HiddenContent -> R.string.cloud_edit_issue_hidden
    CloudFileIssue.NoTrash -> R.string.cloud_edit_issue_no_trash
    CloudFileIssue.OutcomeUnknown -> R.string.cloud_edit_outcome_unknown
    CloudFileIssue.Conflict -> R.string.cloud_edit_issue_conflict
    CloudFileIssue.Unavailable -> R.string.cloud_edit_issue_unavailable
    CloudFileIssue.Unanswered -> R.string.cloud_edit_unanswered
    CloudFileIssue.Locked -> R.string.cloud_edit_issue_locked
    CloudFileIssue.VisitRefused -> R.string.cloud_edit_issue_visit
    CloudFileIssue.Invalid -> R.string.cloud_edit_issue_invalid
    CloudFileIssue.Reload -> R.string.cloud_edit_issue_reload
    CloudFileIssue.NotAllowedHere -> R.string.cloud_edit_issue_not_allowed
    CloudFileIssue.NotText -> R.string.cloud_edit_issue_not_text
    CloudFileIssue.PlaceGone -> R.string.cloud_transfer_place_gone
    CloudFileIssue.HostsUnknown -> R.string.cloud_edit_issue_hosts
    CloudFileIssue.TransferStore -> R.string.cloud_transfer_storage
    CloudFileIssue.TooMany -> R.string.cloud_edit_issue_too_many
    CloudFileIssue.NotPossible -> R.string.cloud_edit_issue_not_possible
}

internal val MobileTransferFailure.text: Int get() = when (this) {
    MobileTransferFailure.SOURCE_CHANGED -> R.string.cloud_edit_failure_source_changed
    MobileTransferFailure.TARGET_CHANGED -> R.string.cloud_edit_failure_target_changed
    MobileTransferFailure.EXISTS -> R.string.cloud_edit_issue_exists
    MobileTransferFailure.NOT_SHARED -> R.string.cloud_edit_failure_not_shared
    MobileTransferFailure.NOT_WRITABLE -> R.string.cloud_edit_issue_not_writable
    MobileTransferFailure.INTEGRITY -> R.string.cloud_edit_failure_integrity
    MobileTransferFailure.DAMAGED -> R.string.cloud_edit_failure_damaged
    MobileTransferFailure.NEWER_STORE -> R.string.cloud_edit_failure_newer_store
    MobileTransferFailure.KEY_LOST -> R.string.cloud_edit_failure_key_lost
    MobileTransferFailure.NO_SPACE -> R.string.cloud_edit_failure_no_space
    MobileTransferFailure.HOST_NO_SPACE -> R.string.cloud_edit_issue_no_space
    MobileTransferFailure.TOO_LARGE -> R.string.cloud_files_large
    MobileTransferFailure.PLACE_GONE -> R.string.cloud_transfer_place_gone
    MobileTransferFailure.LOCAL_FILE -> R.string.cloud_edit_failure_local_file
    MobileTransferFailure.HOST_GONE -> R.string.cloud_edit_failure_host_gone
    MobileTransferFailure.IDENTITY_CHANGED -> R.string.cloud_files_identity
    MobileTransferFailure.VISIT_REFUSED -> R.string.cloud_edit_issue_visit
    MobileTransferFailure.UNSUPPORTED -> R.string.cloud_edit_failure_unsupported
    MobileTransferFailure.CONFLICT -> R.string.cloud_edit_issue_conflict
    MobileTransferFailure.OUTCOME_UNKNOWN -> R.string.cloud_edit_outcome_unknown
    MobileTransferFailure.HOST_REFUSED -> R.string.cloud_edit_failure_host_refused
    MobileTransferFailure.PROTOCOL -> R.string.cloud_edit_failure_protocol
}

private val CloudTransferWait.text: Int get() = when (this) {
    CloudTransferWait.Network -> R.string.cloud_transfer_wait_network
    CloudTransferWait.Wifi -> R.string.cloud_transfer_wait_wifi
    CloudTransferWait.Unlock -> R.string.cloud_transfer_wait_unlock
    CloudTransferWait.Background -> R.string.cloud_transfer_wait_background
    CloudTransferWait.Hosts -> R.string.cloud_transfer_hosts
    CloudTransferWait.Storage -> R.string.cloud_transfer_storage
}

private val CloudFileAction.text: Int get() = when (this) {
    CloudFileAction.Open -> R.string.cloud_edit_open
    CloudFileAction.Edit -> R.string.cloud_edit_edit
    CloudFileAction.Rename -> R.string.cloud_edit_rename
    CloudFileAction.Move -> R.string.cloud_edit_move
    CloudFileAction.Copy -> R.string.cloud_edit_copy
    CloudFileAction.Download -> R.string.cloud_files_download
    CloudFileAction.SaveAs -> R.string.cloud_files_save
    CloudFileAction.CopyPath -> R.string.cloud_files_copy_path
    CloudFileAction.CopyText -> R.string.cloud_files_copy_text
    CloudFileAction.Delete -> R.string.cloud_edit_delete
}

/** The Activity registry can deliver immediately on registration, including after the PIN gate.
 * The key identifies one in-memory visit across configuration changes. */
@Composable
private fun <I, O> rememberFilePicker(key: String, contract: ActivityResultContract<I, O>, receive: (O) -> Unit): ActivityResultLauncher<I>? {
    val registry = checkNotNull(LocalActivityResultRegistryOwner.current).activityResultRegistry
    val callback by rememberUpdatedState(receive)
    var picker by remember(key, registry) { mutableStateOf<ActivityResultLauncher<I>?>(null) }
    DisposableEffect(key, registry) {
        val launcher = registry.register(key, contract) { result -> callback(result) }
        picker = launcher
        onDispose { launcher.unregister() }
    }
    return picker
}

/** False: this phone has no app for it. */
private fun <I> ActivityResultLauncher<I>.start(input: I): Boolean = try {
    launch(input)
    true
} catch (_: ActivityNotFoundException) {
    false
}

private fun copyToClipboard(context: Context, label: Int, text: String) {
    context.getSystemService(ClipboardManager::class.java)?.setPrimaryClip(ClipData.newPlainText(context.getString(label), text))
}

/** What the person started on this screen and did not confirm yet. */
private sealed interface CloudPrompt {
    data object Add : CloudPrompt
    data object NewFile : CloudPrompt
    data object NewFolder : CloudPrompt
    data class Actions(val entries: List<CloudFileEntry>) : CloudPrompt
    data class Rename(val entry: CloudFileEntry) : CloudPrompt
    data class Delete(val entries: List<CloudFileEntry>) : CloudPrompt
    data class Purge(val entry: MobileTrashEntry) : CloudPrompt
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun CloudFilesScreen(
    browser: CloudFileBrowser, authorization: ApprovalAuthorization, terminal: CloudFolderTerminal? = null,
    onBack: () -> Unit,
) {
    val context = LocalContext.current
    val app = context.applicationContext
    val ownerCurrent = browser.ownerCurrent
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val lifecycleState by lifecycle.currentStateAsState()
    val transfers by browser.transferStatus.collectAsState()
    var prompt by remember { mutableStateOf<CloudPrompt?>(null) }
    val back = { browser.back(onBack) }
    BackHandler(onBack = back)
    DisposableEffect(browser, lifecycle) {
        var firstResume = true
        val observer = LifecycleEventObserver { _, event ->
            when (event) {
                Lifecycle.Event.ON_PAUSE -> browser.pause()
                Lifecycle.Event.ON_RESUME -> {
                    if (!browser.waiting) {
                        if (firstResume) browser.prepare() else browser.refresh()
                    }
                    firstResume = false
                }
                else -> Unit
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer); browser.pause() }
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
    fun created(uri: Uri?): Uri? = uri?.takeIf { it.scheme == "content" && DocumentsContract.isDocumentUri(app, it) }
    val save = rememberFilePicker(browser.pickerKey, SaveCloudDocument) { uri -> browser.receiveDestination(created(uri)) }
    val download = rememberFilePicker(browser.pickerKey + "-tree", remember { ActivityResultContracts.OpenDocumentTree() }, browser::receiveTree)
    val treeRequest = browser.treeRequest
    LaunchedEffect(browser, treeRequest, lifecycleState) {
        if (treeRequest?.target != null && lifecycleState == Lifecycle.State.RESUMED) browser.download(treeRequest)
    }
    val request = browser.saveRequest
    LaunchedEffect(browser, request, lifecycleState) {
        val selection = request ?: return@LaunchedEffect
        val uri = selection.destination ?: return@LaunchedEffect
        if (lifecycleState != Lifecycle.State.RESUMED || !browser.takeSave(selection)) return@LaunchedEffect
        if (selection.folder.export.sealed) {
            browser.save(selection) { discardNewCloudDocument(app, uri, null) }
            return@LaunchedEffect
        }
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
            browser.fileSaved()
        }
    }
    val uploadFiles = rememberFilePicker(browser.pickerKey + "-upload", remember { ActivityResultContracts.OpenMultipleDocuments() }) { uris ->
        browser.receiveUpload(uris)
    }
    val uploadFolder = rememberFilePicker(browser.pickerKey + "-upload-tree", remember { ActivityResultContracts.OpenDocumentTree() }) { uri ->
        browser.receiveUpload(listOfNotNull(uri))
    }
    val uploadRequest = browser.uploadRequest
    LaunchedEffect(browser, uploadRequest, lifecycleState) {
        if (uploadRequest?.uris != null && lifecycleState == Lifecycle.State.RESUMED) browser.upload(uploadRequest)
    }
    val placeNew = rememberFilePicker(browser.pickerKey + "-place-new", SaveCloudDocument) { uri -> browser.receivePlace(created(uri)) }
    val placeOpen = rememberFilePicker(browser.pickerKey + "-place-open", remember { ActivityResultContracts.OpenDocument() }, browser::receivePlace)
    val placeTree = rememberFilePicker(browser.pickerKey + "-place-tree", remember { ActivityResultContracts.OpenDocumentTree() }, browser::receivePlace)
    val placeRequest = browser.placeRequest
    LaunchedEffect(browser, placeRequest, placeNew, placeOpen, placeTree) {
        val wanted = placeRequest?.takeIf { !it.launched } ?: return@LaunchedEffect
        if (placeNew == null || placeOpen == null || placeTree == null) return@LaunchedEffect
        browser.placeLaunched(wanted)
        val opened = when {
            wanted.asFolder -> placeTree.start(null)
            wanted.kind == MobileTransferKind.DOWNLOAD -> placeNew.start(wanted.name)
            else -> placeOpen.start(arrayOf("*/*"))
        }
        if (!opened) {
            browser.receivePlace(null)
            browser.issue = CloudFileIssue.Storage
        }
    }

    val open: (CloudFileEntry) -> Unit = open@{ entry ->
        val folder = browser.folder ?: return@open
        val name = cloudDisplayName(entry.label)
        when {
            !entry.addressable -> prompt = CloudPrompt.Actions(listOf(entry))
            entry.isDirectory -> browser.descend(entry)
            cloudViewerMime(name) != null -> browser.transfer(entry) { local ->
                if (lifecycle.currentState != Lifecycle.State.RESUMED) throw CloudFileException(CloudFileIssue.Cancelled)
                CloudFileHandoff.view(context, local, name, folder.source.id, folder.export.id, ownerCurrent)
            }
            folder.export.access == CloudFileAccess.Writable && entry.canEdit() -> browser.edit(entry)
            else -> browser.issue = CloudFileIssue.NoViewer
        }
    }
    val act: (CloudFileAction, List<CloudFileEntry>) -> Unit = act@{ action, entries ->
        prompt = null
        val entry = entries.firstOrNull() ?: return@act
        if (!ownerCurrent()) return@act
        when (action) {
            CloudFileAction.Open -> open(entry)
            CloudFileAction.Edit -> browser.edit(entry)
            CloudFileAction.Rename -> prompt = CloudPrompt.Rename(entry)
            CloudFileAction.Move -> browser.beginMove(entries)
            CloudFileAction.Copy -> browser.beginCopy(entries)
            CloudFileAction.Delete -> prompt = CloudPrompt.Delete(entries)
            CloudFileAction.Download -> if (download != null && browser.beginDownload(entries) && !download.start(null)) {
                browser.receiveTree(null)
                browser.issue = CloudFileIssue.Storage
            }
            CloudFileAction.SaveAs -> if (save != null && browser.beginSave(entry) && !save.start(cloudDisplayName(entry.label))) {
                browser.receiveDestination(null)
                browser.issue = CloudFileIssue.Storage
            }
            CloudFileAction.CopyPath -> browser.copyPath(entry)?.let {
                copyToClipboard(context, R.string.cloud_files_copy_path, it)
                browser.clearSelection()
            }
            CloudFileAction.CopyText -> browser.copyText(entry) { text ->
                if (ownerCurrent()) {
                    copyToClipboard(context, R.string.cloud_files_copy_text, text)
                    browser.clearSelection()
                }
            }
        }
    }
    val upload: (Boolean) -> Unit = upload@{ tree ->
        prompt = null
        if (uploadFiles == null || uploadFolder == null || !browser.beginUpload(tree)) return@upload
        if (!(if (tree) uploadFolder.start(null) else uploadFiles.start(arrayOf("*/*")))) {
            browser.receiveUpload(emptyList())
            browser.issue = CloudFileIssue.Storage
        }
    }

    val editor = browser.editor
    if (editor != null) CloudFileEditorPane(editor, back) else Column(Modifier.fillMaxSize().imePadding()) {
        val folder = browser.folder
        val pane = browser.pane
        HarwHeader(title = stringResource(when (pane) {
            CloudPane.Files -> R.string.cloud_files_title
            is CloudPane.Search -> R.string.cloud_edit_search
            is CloudPane.Trash -> R.string.cloud_edit_trash
            CloudPane.Transfers -> R.string.cloud_edit_transfers
            is CloudPane.Pick -> if (pane.copy) R.string.cloud_edit_copy_to else R.string.cloud_edit_move_to
        }), onBack = back) {
            if (pane == CloudPane.Files) {
                if (folder?.export?.sealed == true) IconButton(onClick = browser::openSearch) {
                    Icon(Icons.Outlined.Search, stringResource(R.string.cloud_edit_search))
                }
                val active = transfers.active().size
                IconButton(onClick = browser::openTransfers) {
                    BadgedBox(badge = { if (active > 0) Badge { Text(active.toString()) } }) {
                        Icon(Icons.Outlined.SwapVert, stringResource(R.string.cloud_edit_transfers))
                    }
                }
                if (folder != null && terminal != null) CloudTerminalButton(browser, terminal, folder)
            }
        }
        if (pane == CloudPane.Files) ServerVisibilityNote(Modifier.padding(horizontal = pageInset, vertical = 4.dp))
        if (pane != CloudPane.Transfers) CloudTransferHint(transfers, browser::openTransfers)
        if (pane == CloudPane.Files) CloudFilesTop(browser, folder, add) {
            prompt = CloudPrompt.Actions(browser.selectedEntries)
        }
        CloudFilesMessages(browser)
        when (pane) {
            CloudPane.Files -> if (folder == null) CloudFilesCatalog(browser, Modifier.weight(1f))
            else CloudFolderList(browser, folder, Modifier.weight(1f), open, { prompt = CloudPrompt.Actions(listOf(it)) }) {
                when (folder.export.access) {
                    CloudFileAccess.Writable -> prompt = CloudPrompt.Add
                    CloudFileAccess.MayAllow -> browser.requestWriting()
                    else -> browser.showWritingHelp()
                }
            }
            is CloudPane.Search -> CloudSearchList(browser, pane, Modifier.weight(1f), open) { prompt = CloudPrompt.Actions(listOf(it)) }
            is CloudPane.Trash -> CloudTrashList(browser, pane, Modifier.weight(1f)) { prompt = CloudPrompt.Purge(it) }
            CloudPane.Transfers -> CloudTransferList(browser, transfers, Modifier.weight(1f))
            is CloudPane.Pick -> CloudFolderPicker(browser, pane, Modifier.weight(1f), back)
        }
    }

    when (val shown = prompt) {
        null -> Unit
        CloudPrompt.Add -> ModalBottomSheet(
            onDismissRequest = { prompt = null }, sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            HarwDialogGestureBar()
            CloudSheetRow(R.string.cloud_edit_new_file) { prompt = CloudPrompt.NewFile }
            CloudSheetRow(R.string.cloud_edit_new_folder) { prompt = CloudPrompt.NewFolder }
            CloudSheetRow(R.string.cloud_edit_upload_files) { upload(false) }
            CloudSheetRow(R.string.cloud_edit_upload_folder) { upload(true) }
            Spacer(Modifier.height(24.dp))
        }
        is CloudPrompt.Actions -> ModalBottomSheet(
            onDismissRequest = { prompt = null }, sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            HarwDialogGestureBar()
            val export = browser.folder?.export
            val single = shown.entries.singleOrNull()
            Column(Modifier.verticalScroll(rememberScrollState())) {
                Text(
                    single?.let { cloudDisplayName(it.label) } ?: stringResource(R.string.cloud_files_selected, shown.entries.size),
                    Modifier.padding(horizontal = 24.dp, vertical = 8.dp), style = MaterialTheme.typography.titleMedium,
                )
                if (shown.entries.any { !it.addressable }) {
                    Text(stringResource(R.string.cloud_edit_only_shown), Modifier.padding(horizontal = 24.dp, vertical = 8.dp))
                }
                if (export != null) {
                    val possible = cloudFileActions(export, shown.entries, browser.otherHosts)
                    CloudFileAction.entries.filter { it in possible }.forEach { action ->
                        CloudSheetRow(action.text) { act(action, shown.entries) }
                    }
                }
                if (single != null && browser.pane is CloudPane.Search) CloudSheetRow(R.string.cloud_edit_show_in_folder) {
                    prompt = null
                    browser.showInFolder(single)
                }
                Spacer(Modifier.height(24.dp))
            }
        }
        CloudPrompt.NewFile -> CloudNameDialog(R.string.cloud_edit_new_file, R.string.cloud_edit_create, "", null, { prompt = null }) {
            prompt = null
            browser.createFile(it)
        }
        CloudPrompt.NewFolder -> CloudNameDialog(R.string.cloud_edit_new_folder, R.string.cloud_edit_create, "", null, { prompt = null }) {
            prompt = null
            browser.createFolder(it)
        }
        is CloudPrompt.Rename -> CloudNameDialog(
            R.string.cloud_edit_rename, R.string.cloud_edit_rename, shown.entry.label, null, { prompt = null },
        ) {
            prompt = null
            browser.rename(shown.entry, it)
        }
        is CloudPrompt.Delete -> {
            val single = shown.entries.singleOrNull()
            CloudConfirm(
                R.string.cloud_edit_delete,
                if (single != null) stringResource(R.string.cloud_edit_delete_one, cloudDisplayName(single.label))
                else pluralStringResource(R.plurals.cloud_edit_delete_many, shown.entries.size, shown.entries.size),
                R.string.cloud_edit_delete, { prompt = null },
            ) {
                prompt = null
                browser.delete(shown.entries)
            }
        }
        is CloudPrompt.Purge -> CloudConfirm(
            R.string.cloud_edit_purge,
            stringResource(R.string.cloud_edit_purge_body, cloudDisplayName(shown.entry.origin.path.substringAfterLast('/'))),
            R.string.cloud_edit_purge, { prompt = null },
        ) {
            prompt = null
            browser.purge(shown.entry)
        }
    }
    CloudFileQuestions(browser, authorization)
}

/** Always enabled, so that a tap can say why no terminal can be opened here. */
@Composable
private fun CloudTerminalButton(browser: CloudFileBrowser, terminal: CloudFolderTerminal, folder: CloudFolder) {
    var retry by remember { mutableIntStateOf(0) }
    var block by remember(browser, folder.source.id) { mutableStateOf<CloudTerminalBlock?>(CloudTerminalBlock.Checking) }
    LaunchedEffect(browser, folder.source.id, retry) { block = terminal.probe(folder.source.id) }
    var explained by remember(folder) { mutableStateOf<CloudTerminalBlock?>(null) }
    val path = cloudTerminalFolder(folder)
    val reason = if (path == null) CloudTerminalBlock.NoPath else block
    val state = reason?.let { stringResource(it.message) }
    IconButton(
        onClick = {
            if (reason != null) {
                explained = reason
                if (reason == CloudTerminalBlock.Unavailable) retry++
            } else if (path != null && browser.ownerCurrent()) terminal.open(folder.source.id, path)
        },
        modifier = Modifier.semantics { if (state != null) stateDescription = state },
    ) {
        Icon(
            Icons.Outlined.Terminal, stringResource(R.string.cloud_terminal_open),
            tint = LocalContentColor.current.copy(alpha = if (reason == null) 1f else 0.38f),
        )
    }
    explained?.let { shown ->
        HarwAlertDialog(
            onDismissRequest = { explained = null }, title = { Text(stringResource(R.string.cloud_terminal_title)) },
            text = { Text(stringResource(shown.message)) },
            confirmButton = { TextButton(onClick = { explained = null }) { Text(stringResource(R.string.cloud_edit_close)) } },
        )
    }
}

@Composable
private fun CloudSheetRow(text: Int, onClick: () -> Unit) {
    Text(
        stringResource(text),
        Modifier.fillMaxWidth().clickable(role = Role.Button, onClick = onClick).heightIn(min = 52.dp).padding(horizontal = 24.dp, vertical = 14.dp),
    )
}

@Composable
private fun CloudConfirm(
    title: Int, body: String, action: Int, onDismiss: () -> Unit, dismiss: Int = R.string.cloud_files_cancel, onConfirm: () -> Unit,
) {
    HarwAlertDialog(
        onDismissRequest = onDismiss, title = { Text(stringResource(title)) },
        text = { Text(body, Modifier.verticalScroll(rememberScrollState())) },
        confirmButton = { TextButton(onClick = onConfirm) { Text(stringResource(action)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(dismiss)) } },
    )
}

/** Questions that the browser holds, so that a pause of the screen does not answer them. */
@Composable
private fun CloudFileQuestions(browser: CloudFileBrowser, authorization: ApprovalAuthorization) {
    when (val asked = browser.question) {
        null -> Unit
        is CloudQuestion.Hidden -> {
            val count = asked.count.coerceIn(0, Int.MAX_VALUE.toLong()).toInt()
            CloudConfirm(
                R.string.cloud_edit_delete,
                asked.batch.name + "\n\n" + pluralStringResource(R.plurals.cloud_edit_hidden_content, count, count),
                R.string.cloud_edit_delete_all, browser::dismissQuestion,
            ) { browser.answer(asked) }
        }
        is CloudQuestion.Permanent -> CloudConfirm(
            R.string.cloud_edit_purge, asked.batch.name + "\n\n" + stringResource(R.string.cloud_edit_no_trash),
            R.string.cloud_edit_purge, browser::dismissQuestion,
        ) { browser.answer(asked) }
        is CloudQuestion.Again -> {
            val reason = if (asked.reason == CloudFileIssue.Unanswered) "" else "\n\n" + stringResource(asked.reason.message)
            val name = if (asked.send.act is CloudAct.EmptyTrash) stringResource(R.string.cloud_edit_trash) else asked.batch.name
            CloudConfirm(
                R.string.cloud_edit_unanswered_title,
                name + "\n\n" + stringResource(R.string.cloud_edit_unanswered) + reason,
                R.string.cloud_edit_check_again, browser::dismissQuestion, dismiss = R.string.cloud_edit_leave_it,
            ) { browser.answer(asked) }
        }
        is CloudQuestion.RestoreAs -> CloudConfirm(
            R.string.cloud_edit_restore,
            stringResource(R.string.cloud_edit_restore_as, asked.batch.name, cloudDisplayName(asked.to.substringAfterLast('/'))),
            R.string.cloud_edit_restore, browser::dismissQuestion,
        ) { browser.answer(asked) }
        is CloudQuestion.EmptyTrash -> CloudConfirm(
            R.string.cloud_edit_empty_trash,
            cloudDisplayName(asked.export.label) + "\n\n" +
                pluralStringResource(R.plurals.cloud_edit_empty_trash_body, asked.count, asked.count),
            R.string.cloud_edit_empty_trash, browser::dismissQuestion,
        ) { browser.answer(asked) }
    }
    browser.uploadReview?.let { review ->
        CloudConfirm(
            R.string.cloud_edit_upload_files,
            pluralStringResource(R.plurals.cloud_edit_upload_unusable, review.unusable, review.unusable),
            R.string.cloud_edit_upload_rest, { browser.answerUpload(review, start = false) },
        ) { browser.answerUpload(review, start = true) }
    }
    browser.writingQuestion?.let { CloudAllowDialog(browser, it, authorization) }
    browser.writingHelp?.let { CloudAllowHelp(browser, it) }
}

@Composable
private fun CloudAllowDialog(browser: CloudFileBrowser, asked: CloudWritingQuestion, authorization: ApprovalAuthorization) {
    val host = cloudDisplayName(asked.source.label)
    val title = stringResource(R.string.cloud_edit_allow_title, host)
    var problem by remember(asked) { mutableStateOf<String?>(null) }
    val confirming = remember(asked) { mutableStateOf(false) }
    DisposableEffect(asked) {
        onDispose { if (confirming.value) authorization.cancel() }
    }
    HarwAlertDialog(
        onDismissRequest = browser::dismissWriting, title = { Text(title) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                val shares = asked.exports.joinToString(", ") { export ->
                    cloudDisplayName(export.label) + (export.absolutePath?.let { " ($it)" }.orEmpty())
                }
                Text(stringResource(R.string.cloud_edit_allow_body, asked.device.id, shares))
                if (asked.exports.any(::cloudWritingIsStrong)) {
                    Text(stringResource(R.string.cloud_edit_allow_strong), color = MaterialTheme.colorScheme.error)
                }
                problem?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            }
        },
        confirmButton = {
            TextButton(enabled = !confirming.value, onClick = {
                problem = null
                confirming.value = true
                authorization.confirm(decisionLabel = host, title = title, onAbandoned = { confirming.value = false }) { error ->
                    confirming.value = false
                    if (error == null) browser.allowWriting(asked) else problem = error
                }
            }) { Text(stringResource(R.string.cloud_edit_allow)) }
        },
        dismissButton = { TextButton(onClick = browser::dismissWriting) { Text(stringResource(R.string.cloud_files_cancel)) } },
    )
}

@Composable
private fun CloudAllowHelp(browser: CloudFileBrowser, help: CloudWritingHelp) {
    val context = LocalContext.current
    val command = cloudAllowCommand(help.export, help.device)
    HarwAlertDialog(
        onDismissRequest = browser::dismissWriting, title = { Text(stringResource(R.string.cloud_edit_how_to_allow)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
                Text(stringResource(R.string.cloud_edit_help_body))
                SelectionContainer { Text(command, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall) }
                Text(stringResource(R.string.cloud_edit_help_values), style = MaterialTheme.typography.bodySmall)
            }
        },
        confirmButton = {
            TextButton(onClick = { copyToClipboard(context, R.string.cloud_edit_how_to_allow, command) }) {
                Text(stringResource(R.string.cloud_edit_copy_command))
            }
        },
        dismissButton = { TextButton(onClick = browser::dismissWriting) { Text(stringResource(R.string.cloud_edit_close)) } },
    )
}

/** One line as long as a transfer works, waits or needs the person. */
@Composable
private fun CloudTransferHint(status: CloudTransferStatus, onOpen: () -> Unit) {
    val active = status.active().size
    val failed = status.transfers.count { it.state is MobileTransferState.Failed }
    val text = when {
        failed > 0 -> pluralStringResource(R.plurals.cloud_edit_transfers_failed, failed, failed)
        active > 0 && status.wait != null -> stringResource(status.wait.text)
        active > 0 -> pluralStringResource(R.plurals.cloud_transfer_active, active, active)
        status.keyLost > 0 -> pluralStringResource(R.plurals.cloud_transfer_key_lost, status.keyLost, status.keyLost)
        status.mayExist > 0 -> pluralStringResource(R.plurals.cloud_transfer_may_exist, status.mayExist, status.mayExist)
        else -> return
    }
    Text(
        text, Modifier.fillMaxWidth().clickable(role = Role.Button, onClick = onOpen).heightIn(min = 48.dp).padding(horizontal = pageInset, vertical = 12.dp),
        color = if (failed > 0) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.primary,
        style = MaterialTheme.typography.bodyMedium,
    )
}

@Composable
private fun CloudFilesTop(
    browser: CloudFileBrowser, folder: CloudFolder?, add: ActivityResultLauncher<Array<String>>?, onActions: () -> Unit,
) {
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
        Row(Modifier.padding(horizontal = 8.dp), verticalAlignment = Alignment.CenterVertically) {
            TextButton(onClick = browser::refresh, enabled = !browser.busy) { Text(stringResource(R.string.cloud_files_refresh)) }
            if (browser.tab == CloudFilesTab.Profiles) {
                TextButton(enabled = !browser.busy && add != null && !browser.awaitingProfile, onClick = {
                    browser.awaitingProfile = true
                    if (add?.start(arrayOf("application/json", "application/octet-stream", "text/plain")) != true) {
                        browser.receiveProfile(null)
                        browser.issue = CloudFileIssue.InvalidProfile
                    }
                }) { Text(stringResource(R.string.cloud_files_add)) }
            }
        }
        return
    }
    if (browser.selection.isNotEmpty()) {
        Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
            Text(stringResource(R.string.cloud_files_selected, browser.selection.size), Modifier.weight(1f))
            TextButton(onClick = browser::clearSelection) { Text(stringResource(R.string.cloud_files_cancel)) }
            TextButton(onClick = onActions, enabled = !browser.busy) { Text(stringResource(R.string.cloud_files_actions)) }
        }
        return
    }
    var menu by remember { mutableStateOf(false) }
    Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 8.dp, top = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            Text(
                "${cloudDisplayName(folder.source.label)} · ${cloudDisplayName(folder.export.label)}",
                style = MaterialTheme.typography.labelMedium,
            )
            Text(folder.displayPath, style = MaterialTheme.typography.titleMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
        }
        Box {
            IconButton(onClick = { menu = true }) { Icon(Icons.Outlined.MoreVert, stringResource(R.string.cloud_edit_folder_menu)) }
            DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.cloud_files_refresh)) }, enabled = !browser.busy,
                    onClick = { menu = false; browser.refresh() },
                )
                DropdownMenuItem(
                    text = { Text(stringResource(R.string.cloud_files_hidden)) }, enabled = !browser.busy,
                    trailingIcon = { Checkbox(checked = browser.hidden, onCheckedChange = null) },
                    onClick = { menu = false; browser.toggleHidden(!browser.hidden) },
                )
                if (folder.export.access == CloudFileAccess.Writable) DropdownMenuItem(
                    text = { Text(stringResource(R.string.cloud_edit_trash)) }, enabled = !browser.busy,
                    onClick = { menu = false; browser.openTrash() },
                )
            }
        }
    }
    CloudAccessLine(browser, folder.export.access)
}

@Composable
private fun CloudAccessLine(browser: CloudFileBrowser, access: CloudFileAccess) {
    val text = when (access) {
        CloudFileAccess.Writable -> return
        CloudFileAccess.OldHost -> R.string.cloud_edit_access_old
        CloudFileAccess.Limited -> R.string.cloud_edit_access_limited
        CloudFileAccess.ReadOnly -> R.string.cloud_edit_access_read
        CloudFileAccess.MayAllow -> R.string.cloud_edit_access_may_allow
    }
    Column(Modifier.fillMaxWidth().padding(horizontal = pageInset)) {
        Text(stringResource(text), style = MaterialTheme.typography.bodySmall)
        if (access == CloudFileAccess.MayAllow) TextButton(onClick = browser::requestWriting, enabled = !browser.busy) {
            Text(stringResource(R.string.cloud_edit_allow))
        } else if (access == CloudFileAccess.ReadOnly) TextButton(onClick = browser::showWritingHelp, enabled = !browser.busy) {
            Text(stringResource(R.string.cloud_edit_how_to_allow))
        }
    }
}

/** What works, what went wrong and what was done. */
@Composable
private fun CloudFilesMessages(browser: CloudFileBrowser) {
    val context = LocalContext.current
    if (browser.busy) {
        val progress = browser.progress
        val opening = browser.opening
        if (opening != null) CloudTransferLines(opening, Modifier.padding(horizontal = pageInset), browser.transferStatus.collectAsState().value.wait)
        else if (progress == null) LinearProgressIndicator(Modifier.fillMaxWidth()) else {
            LinearProgressIndicator(progress = { if (progress.second == 0L) 0f else progress.first.toFloat() / progress.second },
                modifier = Modifier.fillMaxWidth())
            Text("${Formatter.formatFileSize(context, progress.first)} / ${Formatter.formatFileSize(context, progress.second)}",
                Modifier.padding(horizontal = pageInset), style = MaterialTheme.typography.bodySmall)
        }
        if (browser.canStop) TextButton(onClick = browser::stop, modifier = Modifier.padding(horizontal = 8.dp)) {
            Text(stringResource(R.string.cloud_files_cancel))
        }
    }
    browser.issue?.let { Text(stringResource(it.message), Modifier.padding(horizontal = pageInset, vertical = 4.dp)) }
    val notices = browser.notices
    if (notices.isNotEmpty()) Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
        Column(Modifier.weight(1f)) {
            for (notice in notices) {
                val arguments = notice.arguments.toTypedArray()
                val quantity = notice.quantity
                Text(if (quantity == null) stringResource(notice.text, *arguments) else pluralStringResource(notice.text, quantity, *arguments))
            }
        }
        if (notices.any { it.toTransfers }) TextButton(onClick = browser::openTransfers) { Text(stringResource(R.string.cloud_edit_show)) }
        IconButton(onClick = browser::dismissNotices) { Icon(Icons.Outlined.Close, stringResource(R.string.cloud_edit_close)) }
    }
}

@Composable
private fun CloudFolderList(
    browser: CloudFileBrowser, folder: CloudFolder, modifier: Modifier,
    onOpen: (CloudFileEntry) -> Unit, onMore: (CloudFileEntry) -> Unit, onAdd: () -> Unit,
) {
    val listing = browser.page
    val adding = folder.export.sealed && browser.selection.isEmpty()
    Box(modifier.fillMaxWidth()) {
        LazyColumn(
            Modifier.fillMaxSize(), state = browser.folderScroll,
            contentPadding = PaddingValues(bottom = if (adding) 88.dp else 8.dp),
        ) {
            if (browser.hasParent && browser.selection.isEmpty()) item(key = "up") {
                TextButton(onClick = browser::up, modifier = Modifier.padding(start = 8.dp).heightIn(min = 48.dp)) { Text("..") }
            }
            if (listing != null) {
                if (listing.leftOut) item(key = "left-out") {
                    Text(
                        stringResource(R.string.cloud_edit_left_out), Modifier.padding(horizontal = pageInset, vertical = 8.dp),
                        style = MaterialTheme.typography.bodySmall,
                    )
                }
                if (listing.entries.isEmpty() && listing.nextCursor == null) {
                    if (listing.concealed) item(key = "empty") {
                        Text(stringResource(R.string.cloud_edit_only_hidden), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                    } else if (!listing.leftOut) item(key = "empty") {
                        Text(stringResource(R.string.cloud_files_empty_folder), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                    }
                }
                items(listing.entries, key = { "entry:${it.reference}" }) { entry ->
                    CloudEntryRow(
                        entry, selected = entry.reference in browser.selection, enabled = !browser.busy,
                        onClick = { if (browser.selection.isEmpty()) onOpen(entry) else browser.toggleSelection(entry) },
                        onLongClick = { browser.toggleSelection(entry) },
                        onMore = if (browser.selection.isEmpty()) ({ onMore(entry) }) else null,
                    )
                }
                val next = listing.nextCursor
                if (next != null) item(key = "next-page") {
                    if (browser.pageFailed) CloudNextPage(browser.busy, browser::retryNextPage)
                    else LaunchedEffect(folder, next, browser.busy) { browser.loadNextPage() }
                }
            }
            item(key = "copy-notice") {
                Text(
                    stringResource(R.string.cloud_files_copy_notice), Modifier.padding(horizontal = pageInset, vertical = 6.dp),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
        if (adding) ExtendedFloatingActionButton(
            onClick = { if (!browser.busy) onAdd() }, modifier = Modifier.align(Alignment.BottomEnd).padding(horizontal = pageInset, vertical = 16.dp),
            icon = { Icon(Icons.Outlined.Add, null) }, text = { Text(stringResource(R.string.cloud_edit_add)) },
        )
    }
}

@Composable
private fun CloudNextPage(busy: Boolean, onClick: () -> Unit) {
    TextButton(onClick = onClick, enabled = !busy, modifier = Modifier.padding(horizontal = 8.dp).heightIn(min = 48.dp)) {
        Text(stringResource(R.string.cloud_files_next))
    }
}

@Composable
private fun CloudEntryRow(
    entry: CloudFileEntry, selected: Boolean, enabled: Boolean, onClick: () -> Unit, onLongClick: (() -> Unit)?,
    onMore: (() -> Unit)?, detail: String? = null,
) {
    val context = LocalContext.current
    Row(
        Modifier.fillMaxWidth().combinedClickable(
            enabled = enabled, onClick = onClick,
            onLongClickLabel = if (onLongClick == null) null else stringResource(R.string.cloud_files_select), onLongClick = onLongClick,
        ).semantics { this.selected = selected }.heightIn(min = 56.dp).padding(start = 16.dp, end = 4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(if (selected) Icons.Outlined.CheckCircle else if (entry.isDirectory) Icons.Outlined.Folder else Icons.Outlined.Description, null)
        Column(Modifier.weight(1f).padding(horizontal = 12.dp, vertical = 6.dp)) {
            Text(cloudDisplayName(entry.label), maxLines = 2, overflow = TextOverflow.Ellipsis)
            detail?.let { Text(it, maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall) }
            entry.size?.let { Text(Formatter.formatFileSize(context, it), style = MaterialTheme.typography.labelSmall) }
            if (!entry.addressable) Text(stringResource(R.string.cloud_edit_only_shown), style = MaterialTheme.typography.labelSmall)
        }
        if (onMore != null) IconButton(onClick = onMore, enabled = enabled, modifier = Modifier.size(48.dp)) {
            Icon(Icons.Outlined.MoreVert, stringResource(R.string.cloud_edit_actions_for, cloudDisplayName(entry.label)))
        }
    }
}

@Composable
private fun CloudSearchList(
    browser: CloudFileBrowser, pane: CloudPane.Search, modifier: Modifier,
    onOpen: (CloudFileEntry) -> Unit, onMore: (CloudFileEntry) -> Unit,
) {
    var query by remember { mutableStateOf(pane.query) }
    var names by remember { mutableStateOf(pane.names) }
    var contents by remember { mutableStateOf(pane.contents) }
    val ready = !browser.busy && query.isNotBlank() && (names || contents)
    val search = { if (ready) browser.search(query, names, contents) }
    Column(modifier.fillMaxWidth()) {
        Text(
            stringResource(R.string.cloud_edit_search_in, pane.folder.displayPath), Modifier.padding(horizontal = pageInset),
            maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall,
        )
        OutlinedTextField(
            value = query, onValueChange = { query = it }, singleLine = true, label = { Text(stringResource(R.string.cloud_edit_search_words)) },
            modifier = Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 4.dp),
            keyboardOptions = KeyboardOptions(imeAction = ImeAction.Search), keyboardActions = KeyboardActions(onSearch = { search() }),
        )
        Row(
            Modifier.fillMaxWidth().padding(horizontal = pageInset), verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            FilterChip(selected = names, onClick = { names = !names }, label = { Text(stringResource(R.string.cloud_edit_search_names)) })
            FilterChip(selected = contents, onClick = { contents = !contents }, label = { Text(stringResource(R.string.cloud_edit_search_contents)) })
            Spacer(Modifier.weight(1f))
            Button(onClick = search, enabled = ready) { Text(stringResource(R.string.cloud_edit_search)) }
        }
        val found = pane.found ?: return@Column
        LazyColumn(Modifier.weight(1f).fillMaxWidth(), contentPadding = PaddingValues(vertical = 8.dp)) {
            if (!found.complete) item(key = "incomplete") {
                Text(stringResource(R.string.cloud_edit_search_incomplete), Modifier.padding(horizontal = pageInset, vertical = 4.dp))
            }
            if (found.leftOut) item(key = "left-out") {
                Text(stringResource(R.string.cloud_edit_left_out), Modifier.padding(horizontal = pageInset, vertical = 4.dp))
            }
            if (found.matches.isEmpty()) item(key = "none") {
                Text(stringResource(R.string.cloud_edit_search_none), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
            }
            items(found.matches, key = { "match:${it.path}" }) { match ->
                val entry = match.entry()
                val place = cloudParentPath(match.path)?.split('/')?.joinToString("/") { cloudDisplayName(it) }
                val excerpt = match.excerpt?.let { cloudPlainLine(it) }
                val line = match.line?.toLong()
                CloudEntryRow(
                    entry, selected = false, enabled = !browser.busy, onClick = { onOpen(entry) }, onLongClick = null, onMore = { onMore(entry) },
                    detail = listOfNotNull(
                        place, if (line != null && excerpt != null) stringResource(R.string.cloud_edit_search_line, line, excerpt) else excerpt,
                    ).joinToString("\n").ifEmpty { null },
                )
            }
        }
    }
}

/** An excerpt keeps its slashes, but nothing that could change how the rest is shown. */
private fun cloudPlainLine(text: String): String =
    text.filterNot { it.isISOControl() || Character.getType(it) == Character.FORMAT.toInt() }.trim()

@Composable
private fun CloudTrashList(browser: CloudFileBrowser, pane: CloudPane.Trash, modifier: Modifier, onPurge: (MobileTrashEntry) -> Unit) {
    val context = LocalContext.current
    LazyColumn(modifier.fillMaxWidth(), contentPadding = PaddingValues(bottom = 16.dp)) {
        item(key = "about") {
            Column(Modifier.padding(horizontal = pageInset)) {
                Text(cloudDisplayName(pane.export.label), style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.cloud_edit_trash_about), style = MaterialTheme.typography.bodySmall)
                if (browser.canEmptyTrash(pane)) TextButton(
                    onClick = browser::askEmptyTrash, enabled = !browser.busy, modifier = Modifier.align(Alignment.End),
                    colors = ButtonDefaults.textButtonColors(contentColor = MaterialTheme.colorScheme.error),
                ) { Text(stringResource(R.string.cloud_edit_empty_trash)) }
            }
        }
        val entries = pane.entries
        if (entries == null) {
            if (!browser.busy) item(key = "again") {
                TextButton(onClick = { browser.loadTrash() }, modifier = Modifier.padding(horizontal = 8.dp)) {
                    Text(stringResource(R.string.cloud_files_refresh))
                }
            }
            return@LazyColumn
        }
        if (entries.isEmpty() && pane.next == null) item(key = "empty") {
            Text(stringResource(R.string.cloud_edit_trash_empty), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
        }
        items(entries, key = { "trash:${it.trashId}" }) { entry ->
            Column(Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 8.dp)) {
                Row(verticalAlignment = Alignment.CenterVertically) {
                    Icon(if (entry.directory) Icons.Outlined.Folder else Icons.Outlined.Description, null)
                    Column(Modifier.weight(1f).padding(start = 12.dp)) {
                        Text(cloudDisplayName(entry.origin.path.substringAfterLast('/')), maxLines = 2, overflow = TextOverflow.Ellipsis)
                        Text(
                            entry.origin.path.split('/').joinToString("/") { cloudDisplayName(it) },
                            maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodySmall,
                        )
                        val deleted = DateFormat.getDateTimeInstance(DateFormat.MEDIUM, DateFormat.SHORT).format(Date(entry.deletedAtMs.toLong()))
                        val size = entry.size?.let { Formatter.formatFileSize(context, it.toLong()) }
                        Text(listOfNotNull(deleted, size).joinToString(" · "), style = MaterialTheme.typography.labelSmall)
                    }
                }
                Row(Modifier.align(Alignment.End)) {
                    TextButton(onClick = { onPurge(entry) }, enabled = !browser.busy) { Text(stringResource(R.string.cloud_edit_purge)) }
                    TextButton(onClick = { browser.restore(entry) }, enabled = !browser.busy) { Text(stringResource(R.string.cloud_edit_restore)) }
                }
            }
        }
        if (pane.next != null) item(key = "next") { CloudNextPage(browser.busy, browser::loadMoreTrash) }
    }
}

@Composable
private fun CloudFolderPicker(browser: CloudFileBrowser, pane: CloudPane.Pick, modifier: Modifier, onUp: () -> Unit) {
    val at = pane.folder
    Column(modifier.fillMaxWidth()) {
        Text(
            if (at == null) stringResource(R.string.cloud_edit_pick_device)
            else "${cloudDisplayName(at.source.label)} · ${cloudDisplayName(at.export.label)}\n${at.displayPath}",
            Modifier.padding(horizontal = pageInset, vertical = 4.dp), style = MaterialTheme.typography.titleMedium,
        )
        LazyColumn(Modifier.weight(1f).fillMaxWidth()) {
            if (at == null) {
                val targets = browser.copyTargets
                if (targets.isEmpty()) item(key = "none") {
                    Text(stringResource(R.string.cloud_edit_pick_none), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
                }
                for (row in targets) items(row.exports, key = { "${row.source.id}/${it.id}" }) { export ->
                    CloudPickRow(cloudDisplayName(export.label), cloudDisplayName(row.source.label), !browser.busy) { browser.pick(row.source, export) }
                }
                return@LazyColumn
            }
            if (pane.copy || at.crumbs.size > 1) item(key = "up") {
                TextButton(onClick = onUp, modifier = Modifier.padding(start = 8.dp).heightIn(min = 48.dp)) { Text("..") }
            }
            val listing = pane.page
            if (listing == null) {
                if (!browser.busy) item(key = "again") {
                    TextButton(onClick = browser::pickAgain, modifier = Modifier.padding(horizontal = 8.dp)) {
                        Text(stringResource(R.string.cloud_files_refresh))
                    }
                }
                return@LazyColumn
            }
            items(pane.folders, key = { "folder:${it.reference}" }) { entry ->
                CloudPickRow(cloudDisplayName(entry.label), null, !browser.busy) { browser.pick(entry) }
            }
            if (pane.folders.isEmpty() && listing.nextCursor == null) item(key = "no-folders") {
                Text(stringResource(R.string.cloud_edit_pick_no_folders), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
            }
            if (listing.nextCursor != null) item(key = "next") { CloudNextPage(browser.busy, browser::pickMore) }
        }
        if (at != null && pane.page != null) {
            val fits = browser.pickFits(pane)
            if (!fits) Text(stringResource(R.string.cloud_edit_pick_unfit), Modifier.padding(horizontal = pageInset))
            Button(
                onClick = browser::finishPick, enabled = fits && !browser.busy,
                modifier = Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 8.dp).heightIn(min = 48.dp),
            ) { Text(stringResource(if (pane.copy) R.string.cloud_edit_copy_here else R.string.cloud_edit_move_here)) }
        }
    }
}

@Composable
private fun CloudPickRow(name: String, detail: String?, enabled: Boolean, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth().clickable(enabled = enabled, onClick = onClick).heightIn(min = 52.dp).padding(horizontal = pageInset, vertical = 6.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        Icon(Icons.Outlined.Folder, null)
        Column(Modifier.padding(start = 12.dp)) {
            Text(name, maxLines = 2, overflow = TextOverflow.Ellipsis)
            detail?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        }
    }
}

// ---- transfers ----

/** State, progress and speed. What is not known is left out. */
@Composable
internal fun CloudTransferLines(transfer: MobileTransfer, modifier: Modifier = Modifier, wait: CloudTransferWait? = null) {
    val context = LocalContext.current
    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(2.dp)) {
        val state = transfer.state
        Text(
            stringResource(when (state) {
                MobileTransferState.Queued -> wait?.text ?: R.string.cloud_edit_state_queued
                MobileTransferState.Running -> R.string.cloud_edit_state_running
                MobileTransferState.WaitingNetwork -> if (wait == CloudTransferWait.Wifi) R.string.cloud_transfer_wait_wifi else R.string.cloud_transfer_wait_network
                MobileTransferState.WaitingUnlock -> R.string.cloud_transfer_wait_unlock
                MobileTransferState.Paused -> R.string.cloud_transfer_paused
                MobileTransferState.Checking -> R.string.cloud_transfer_checking
                MobileTransferState.Saving -> R.string.cloud_transfer_saving
                MobileTransferState.Done -> R.string.cloud_edit_state_done
                is MobileTransferState.Failed -> state.reason.text
            }),
            style = MaterialTheme.typography.bodyMedium,
            color = if (state is MobileTransferState.Failed) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface,
        )
        val done = transfer.bytesDone?.toLong()
        val total = transfer.bytesTotal?.toLong()
        if (!transfer.ended()) {
            if (done != null && total != null && total > 0) {
                LinearProgressIndicator(progress = { (done.toFloat() / total).coerceIn(0f, 1f) }, modifier = Modifier.fillMaxWidth())
            } else if (transfer.isActive()) LinearProgressIndicator(Modifier.fillMaxWidth())
        }
        val bytes = when {
            done != null && total != null -> "${Formatter.formatFileSize(context, done)} / ${Formatter.formatFileSize(context, total)}"
            else -> done?.let { Formatter.formatFileSize(context, it) }
        }
        val speed = transfer.bytesPerSecond?.takeIf { state == MobileTransferState.Running }
            ?.let { stringResource(R.string.cloud_transfer_speed, Formatter.formatFileSize(context, it.toLong())) }
        val filesDone = transfer.filesDone?.toLong()
        val filesTotal = transfer.filesTotal?.toLong()
        val files = if (filesDone != null && filesTotal != null) stringResource(R.string.cloud_transfer_files, filesDone, filesTotal) else null
        val line = listOfNotNull(bytes, speed, files)
        if (line.isNotEmpty()) Text(line.joinToString(" · "), style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun CloudTransferList(browser: CloudFileBrowser, status: CloudTransferStatus, modifier: Modifier) {
    val wifiOnly by browser.wifiOnly.collectAsState()
    var cancel by remember { mutableStateOf<MobileTransfer?>(null) }
    LazyColumn(modifier.fillMaxWidth(), contentPadding = PaddingValues(bottom = 16.dp)) {
        item(key = "wifi") {
            Row(
                Modifier.fillMaxWidth().clickable(role = Role.Switch) { browser.setWifiOnly(!wifiOnly) }.padding(horizontal = pageInset, vertical = 8.dp),
                verticalAlignment = Alignment.CenterVertically,
            ) {
                Column(Modifier.weight(1f)) {
                    Text(stringResource(R.string.cloud_transfer_wifi_only))
                    Text(stringResource(R.string.cloud_transfer_wifi_only_summary), style = MaterialTheme.typography.bodySmall)
                }
                Switch(checked = wifiOnly, onCheckedChange = null)
            }
        }
        status.wait?.let { wait ->
            item(key = "wait") { Text(stringResource(wait.text), Modifier.padding(horizontal = pageInset, vertical = 4.dp)) }
        }
        if (status.keyLost > 0 || status.mayExist > 0) item(key = "notices") {
            Row(Modifier.fillMaxWidth().padding(start = 16.dp, end = 4.dp), verticalAlignment = Alignment.CenterVertically) {
                Column(Modifier.weight(1f)) {
                    if (status.keyLost > 0) Text(pluralStringResource(R.plurals.cloud_transfer_key_lost, status.keyLost, status.keyLost))
                    if (status.mayExist > 0) Text(pluralStringResource(R.plurals.cloud_transfer_may_exist, status.mayExist, status.mayExist))
                }
                IconButton(onClick = { browser.control { it.clearNotices() } }) {
                    Icon(Icons.Outlined.Close, stringResource(R.string.cloud_edit_close))
                }
            }
        }
        if (!status.loaded) {
            item(key = "unknown") {
                Text(stringResource(R.string.cloud_edit_transfers_unknown), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
            }
            return@LazyColumn
        }
        if (status.transfers.isEmpty()) item(key = "empty") {
            Text(stringResource(R.string.cloud_edit_transfers_none), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
        }
        if (status.transfers.any { it.ended() }) item(key = "clear") {
            TextButton(onClick = { browser.control { it.clearFinished() } }, modifier = Modifier.padding(horizontal = 8.dp)) {
                Text(stringResource(R.string.cloud_edit_remove_finished))
            }
        }
        items(status.transfers, key = { "transfer:${it.id}" }) { transfer ->
            CloudTransferRow(browser, transfer, status.wait) { cancel = transfer }
        }
    }
    cancel?.let { transfer ->
        CloudConfirm(
            R.string.cloud_edit_cancel_title, stringResource(R.string.cloud_edit_cancel_body), R.string.cloud_edit_cancel_now,
            { cancel = null }, dismiss = R.string.cloud_edit_close,
        ) {
            cancel = null
            browser.cancelTransfer(transfer.id)
        }
    }
}

@Composable
private fun CloudTransferRow(browser: CloudFileBrowser, transfer: MobileTransfer, wait: CloudTransferWait?, onCancel: () -> Unit) {
    val unknown = stringResource(R.string.cloud_edit_unknown_device)
    fun host(id: String?): String =
        id?.let { wanted -> browser.catalog.firstOrNull { it.source.id == wanted }?.source?.label }?.let(::cloudDisplayName) ?: unknown
    var expanded by remember(transfer.id) { mutableStateOf(false) }
    val state = transfer.state
    val failed = state as? MobileTransferState.Failed
    Column(Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(2.dp)) {
        Text(
            transfer.name?.let(::cloudDisplayName) ?: stringResource(R.string.cloud_edit_transfer_locked),
            style = MaterialTheme.typography.titleMedium, maxLines = 2, overflow = TextOverflow.Ellipsis,
        )
        when (transfer.kind) {
            MobileTransferKind.DOWNLOAD -> stringResource(R.string.cloud_edit_kind_download, host(transfer.host))
            MobileTransferKind.UPLOAD -> stringResource(R.string.cloud_edit_kind_upload, host(transfer.host))
            MobileTransferKind.COPY -> stringResource(R.string.cloud_edit_kind_copy, host(transfer.host), host(transfer.to))
            null -> null
        }?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        CloudTransferLines(transfer, wait = wait)
        val trouble = listOfNotNull(transfer.filesFailed, transfer.foldersFailed).fold(0uL) { sum, count -> sum + count }
        if (trouble > 0uL) {
            val count = trouble.coerceAtMost(Int.MAX_VALUE.toULong()).toInt()
            Text(pluralStringResource(R.plurals.cloud_edit_items_failed, count, count), style = MaterialTheme.typography.bodySmall)
            TextButton(onClick = { expanded = !expanded }) {
                Text(stringResource(if (expanded) R.string.cloud_edit_hide_details else R.string.cloud_edit_details))
            }
        }
        if (expanded) CloudFailedFiles(browser, transfer)
        Row(Modifier.align(Alignment.End).horizontalScroll(rememberScrollState())) {
            if (transfer.isActive()) TextButton(onClick = { browser.control { it.pause(transfer.id) } }) {
                Text(stringResource(R.string.cloud_transfer_pause))
            }
            if (state == MobileTransferState.Paused) TextButton(onClick = { browser.control { it.resume(transfer.id) } }) {
                Text(stringResource(R.string.cloud_transfer_continue))
            }
            if (failed?.reason == MobileTransferFailure.PLACE_GONE && transfer.kind != MobileTransferKind.COPY) {
                TextButton(onClick = { browser.repairPlace(transfer) }, enabled = browser.placeRequest == null) {
                    Text(stringResource(R.string.cloud_edit_choose_place))
                }
            } else if (failed?.canResume == true) TextButton(onClick = { browser.control { it.resume(transfer.id) } }) {
                Text(stringResource(R.string.cloud_edit_retry))
            }
            if (transfer.ended()) TextButton(onClick = { browser.cancelTransfer(transfer.id) }) {
                Text(stringResource(R.string.cloud_edit_remove))
            } else TextButton(onClick = onCancel) { Text(stringResource(R.string.cloud_transfer_cancel)) }
        }
    }
    HorizontalDivider()
}

private const val ShownFailedFiles = 100

@Composable
private fun CloudFailedFiles(browser: CloudFileBrowser, transfer: MobileTransfer) {
    var known by remember(transfer.id) { mutableStateOf<List<MobileTransferFile>?>(null) }
    var asked by remember(transfer.id) { mutableStateOf(false) }
    LaunchedEffect(transfer.id, transfer.filesFailed) {
        known = browser.transferFiles(transfer.id)
        asked = true
    }
    val failed = known?.filter { it.state is MobileTransferState.Failed }
    Column(Modifier.fillMaxWidth().padding(start = 12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        if (failed == null) {
            if (asked) Text(stringResource(R.string.cloud_edit_details_unknown), style = MaterialTheme.typography.bodySmall)
            return@Column
        }
        for (file in failed.take(ShownFailedFiles)) {
            val reason = (file.state as? MobileTransferState.Failed)?.reason ?: continue
            val name = file.name?.split('/')?.joinToString("/") { cloudDisplayName(it) } ?: stringResource(R.string.cloud_edit_transfer_locked)
            Text(name, style = MaterialTheme.typography.bodySmall)
            Text(stringResource(reason.text), style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.error)
        }
        val more = failed.size - ShownFailedFiles
        if (more > 0) Text(pluralStringResource(R.plurals.cloud_edit_more_files, more, more), style = MaterialTheme.typography.bodySmall)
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
        HarwAlertDialog(onDismissRequest = { forget = null }, title = { Text(stringResource(R.string.cloud_files_forget, cloudDisplayName(source.label))) },
            confirmButton = { TextButton(onClick = { forget = null; browser.forget(source) }) { Text(stringResource(R.string.cloud_files_remove)) } },
            dismissButton = { TextButton(onClick = { forget = null }) { Text(stringResource(R.string.cloud_files_cancel)) } })
    }
    val profiles = browser.tab == CloudFilesTab.Profiles
    val rows = if (profiles) browser.catalog else browser.devices.filter { device == null || it.source.id == device.id }
    LazyColumn(modifier.fillMaxWidth().padding(horizontal = pageInset), state = browser.catalogScroll) {
        if (!profiles && device == null) cloudDrafts(browser)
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
                Row(Modifier.fillMaxWidth().clickable(enabled = !profiles && row.exports.isNotEmpty()) { browser.openSource(row) }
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
                Row(Modifier.fillMaxWidth().clickable { browser.enter(row.source, export) }.heightIn(min = 52.dp).padding(vertical = 10.dp),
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

/** Texts that only this phone has. They are found here even if their device is offline. */
private fun LazyListScope.cloudDrafts(browser: CloudFileBrowser) {
    if (browser.draftsUnread) item(key = "drafts-unread") { Text(stringResource(R.string.cloud_edit_drafts_unread)) }
    val drafts = browser.drafts.orEmpty()
    if (drafts.isEmpty()) return
    item(key = "drafts") { Text(stringResource(R.string.cloud_edit_drafts), style = MaterialTheme.typography.titleMedium) }
    items(drafts, key = { "draft:${it.file.path}" }) { draft -> CloudDraftRow(browser, draft) }
}

@Composable
private fun CloudDraftRow(browser: CloudFileBrowser, draft: CloudDraftItem) {
    var discard by remember { mutableStateOf(false) }
    val head = draft.head
    Column(Modifier.fillMaxWidth().padding(vertical = 6.dp)) {
        if (head == null) Text(stringResource(R.string.cloud_edit_draft_unreadable)) else {
            Text(cloudDisplayName(head.key.path.substringAfterLast('/')), maxLines = 2, overflow = TextOverflow.Ellipsis)
            Text(cloudDisplayName(head.sourceLabel), style = MaterialTheme.typography.bodySmall)
            if (head.pending) Text(stringResource(R.string.cloud_edit_draft_pending), style = MaterialTheme.typography.bodySmall)
        }
        Row(Modifier.align(Alignment.End)) {
            TextButton(onClick = { discard = true }) { Text(stringResource(R.string.cloud_edit_discard)) }
            if (head != null) TextButton(onClick = { browser.continueDraft(draft) }) { Text(stringResource(R.string.cloud_transfer_continue)) }
        }
    }
    if (discard) CloudConfirm(
        R.string.cloud_edit_discard_title,
        stringResource(if (head?.pending == true) R.string.cloud_edit_discard_open else R.string.cloud_edit_discard_body),
        R.string.cloud_edit_discard, { discard = false },
    ) {
        discard = false
        browser.discardDraft(draft)
    }
}
