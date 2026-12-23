package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalViewConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import java.io.File
import java.lang.ref.WeakReference
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.StateFlow
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import kotlinx.coroutines.sync.withLock
import kotlinx.coroutines.withContext
import kotlinx.coroutines.withTimeout
import kotlinx.coroutines.withTimeoutOrNull
import uniffi.harw_mobile_ffi.ApprovalDecision
import uniffi.harw_mobile_ffi.HostSourceException
import uniffi.harw_mobile_ffi.HostSources
import uniffi.harw_mobile_ffi.MobileApproval
import uniffi.harw_mobile_ffi.MobileAssistantHost
import uniffi.harw_mobile_ffi.MobileCopy
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileDownload
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobileFileSource
import uniffi.harw_mobile_ffi.MobileHostAction
import uniffi.harw_mobile_ffi.MobileHostLine
import uniffi.harw_mobile_ffi.MobileHostLineAnswer
import uniffi.harw_mobile_ffi.MobileHostPlace
import uniffi.harw_mobile_ffi.MobileHostPlaceKind
import uniffi.harw_mobile_ffi.MobileHostQuestion
import uniffi.harw_mobile_ffi.MobileHostReview
import uniffi.harw_mobile_ffi.MobileHostToolsMode
import uniffi.harw_mobile_ffi.MobileTransfer
import uniffi.harw_mobile_ffi.MobileTransferException
import uniffi.harw_mobile_ffi.MobileUpload
import uniffi.harw_mobile_ffi.SessionSnapshot
import uniffi.harw_mobile_ffi.hostToolsMode
import uniffi.harw_mobile_ffi.setHostToolsMode

private const val HostAnswerMillis = 30_000L
private const val HostLineMillis = 5 * 60_000L
private const val HostReviewAgainMillis = 15_000L
private const val WithdrawnLineLimit = 32

/** One free shell line that waits for a person. */
internal class HostLineRequest(val line: MobileHostLine) {
    val answer = CompletableDeferred<MobileHostLineAnswer>()
}

/**
 * Gives the on-device assistant the hosts of the cloud connection. The on-device core gets only
 * [AndroidHostSources] and never a profile, a pin or a key.
 */
internal object HostTools {
    private val lock = Any()
    private var app: Context? = null
    private var local: WeakReference<MobileCore>? = null

    private val gate = Mutex()
    private val lines = mutableMapOf<String, HostLineRequest>()
    /** Withdrawn before the question arrived here. */
    private val withdrawn = LinkedHashSet<String>()
    private val pendingState = MutableStateFlow<HostLineRequest?>(null)
    val pending: StateFlow<HostLineRequest?> get() = pendingState
    private var windows = 0

    /** [core] is the core of the on-device host; call before `connectLocal`. */
    fun register(context: Context, core: MobileCore) {
        synchronized(lock) {
            app = context.applicationContext
            local = WeakReference(core)
        }
        changed()
    }

    /** Profiles, pins or the identity may have changed. Everything open to a host ends. */
    fun changed() {
        val app = synchronized(lock) { app } ?: return
        give(app, AndroidHostSources(app))
    }

    /** Takes the hosts away until [changed]. */
    fun withdraw() {
        val app = synchronized(lock) { app } ?: return
        give(app, null)
    }

    private fun give(app: Context, sources: HostSources?) {
        val core = synchronized(lock) { local?.get() } ?: return
        try {
            core.setHostSources(sources, File(app.noBackupFilesDir, "cloud-files").path)
        } catch (_: IllegalStateException) {
            // This core was destroyed; the next one registers itself.
        }
    }

    // ---- free shell lines ----

    fun windowOpened() = synchronized(lock) { windows += 1 }

    fun windowClosed() = synchronized(lock) { windows -= 1 }

    /** Only a tap in the dialog confirms. Without a window there is nobody to ask. */
    suspend fun askPerson(line: MobileHostLine): MobileHostLineAnswer {
        val request = HostLineRequest(line)
        synchronized(lock) {
            if (windows <= 0 || withdrawn.remove(line.id)) return MobileHostLineAnswer.NO_PERSON
            lines[line.id] = request
        }
        try {
            return withTimeoutOrNull(HostLineMillis) {
                gate.withLock {
                    if (!request.answer.isCompleted) pendingState.value = request
                    try {
                        request.answer.await()
                    } finally {
                        if (pendingState.value === request) pendingState.value = null
                    }
                }
            } ?: MobileHostLineAnswer.NO_PERSON
        } finally {
            synchronized(lock) { lines.remove(line.id) }
        }
    }

    fun withdrawLine(id: String) {
        val request = synchronized(lock) {
            lines[id] ?: run {
                withdrawn += id
                if (withdrawn.size > WithdrawnLineLimit) withdrawn.remove(withdrawn.first())
                null
            }
        }
        request?.answer?.complete(MobileHostLineAnswer.NO_PERSON)
    }
}

/** [storing]: the call stores a transfer, so an unclear end must not look like "nothing happened". */
internal fun hostSourceFailure(error: Exception, storing: Boolean): HostSourceException {
    val unclear = if (storing) HostSourceException.Unanswered() else HostSourceException.Unavailable()
    return when (error) {
        is HostSourceException -> error
        is MobileTransferException -> when (error) {
            is MobileTransferException.HostUnknown -> HostSourceException.HostUnknown()
            is MobileTransferException.HostsMissing -> HostSourceException.HostsMissing()
            is MobileTransferException.Locked -> HostSourceException.Locked()
            is MobileTransferException.NoSpace -> HostSourceException.NoSpace()
            is MobileTransferException.TooMany -> HostSourceException.TooMany()
            is MobileTransferException.PlaceGone -> HostSourceException.PlaceGone()
            // These can also come from reading the list after the transfer was stored.
            is MobileTransferException.Storage, is MobileTransferException.Closed -> unclear
            is MobileTransferException.InUse, is MobileTransferException.AlreadyRunning,
            is MobileTransferException.Unknown, is MobileTransferException.Invalid,
            is MobileTransferException.NotPossible, is MobileTransferException.KeyLost,
            is MobileTransferException.LocalFile -> HostSourceException.Unavailable()
        }
        is CloudFileException ->
            if (error.issue == CloudFileIssue.IdentityChanged) HostSourceException.Unverified() else unclear
        else -> unclear
    }
}

/**
 * The hosts of the cloud connection. The native core calls this from its worker threads, never
 * from Main. Nothing here is logged.
 */
internal class AndroidHostSources(private val app: Context) : HostSources {
    /** The connection is looked up in every call, because it may not exist yet. */
    private fun <T> ask(work: suspend (HarwConnection) -> T): T = guarded(storing = false) {
        withTimeout(HostAnswerMillis) { work((app as HarwApplication).connection) }
    }

    /** Without a limit: a transfer that is being stored is not given up half way. */
    private fun store(work: suspend (CloudTransfers) -> String): String = guarded(storing = true) {
        work((app as HarwApplication).connection.cloudTransfers)
    }

    private fun <T> guarded(storing: Boolean, work: suspend () -> T): T = try {
        runBlocking(Dispatchers.Main.immediate) { work() }
    } catch (error: Exception) {
        throw hostSourceFailure(error, storing)
    }

    override fun hosts(): List<MobileAssistantHost> = ask { connection ->
        val set = connection.assistantHosts() ?: return@ask emptyList()
        set.hosts.map { host ->
            val id = host.target.serverNodeId
            MobileAssistantHost(
                nodeId = id, name = host.target.label.ifBlank { id }, unverified = id in set.unverified,
            )
        }
    }

    /** The native side ends the source, so it is not closed here. */
    override fun source(nodeId: String): MobileFileSource = ask { connection ->
        val set = connection.assistantHosts() ?: throw HostSourceException.HostUnknown()
        val host = set.hosts.firstOrNull { it.target.serverNodeId == nodeId }
            ?: throw HostSourceException.HostUnknown()
        if (nodeId in set.unverified) throw HostSourceException.Unverified()
        connection.cloudTransfers.source(host.anchor, host.target)
    }

    override fun download(download: MobileDownload): String = store { it.download(download) }

    override fun upload(upload: MobileUpload): String = store { it.upload(upload) }

    override fun copy(copy: MobileCopy): String = store { it.copy(copy) }

    override fun transfers(): List<MobileTransfer>? = ask { connection ->
        connection.cloudTransfers.status.value.takeIf { it.loaded }?.transfers
    }

    override fun confirmLine(line: MobileHostLine): MobileHostLineAnswer = try {
        runBlocking(Dispatchers.Main.immediate) { HostTools.askPerson(line) }
    } catch (_: Exception) {
        MobileHostLineAnswer.NO_PERSON
    }

    override fun withdrawLine(id: String) = HostTools.withdrawLine(id)
}

// ---- the question for a free shell line ----

/** Dialog for the assistant's shell lines on a host; place it once above all screens. */
@Composable
internal fun HostLineApprovalHost() {
    DisposableEffect(Unit) {
        HostTools.windowOpened()
        onDispose { HostTools.windowClosed() }
    }
    val request by HostTools.pending.collectAsState()
    val current = request ?: return
    // Scroll position and button state belong to exactly one request.
    key(current) { HostLineDialog(current) }
}

/** The complete line, one row for each of its lines, with visible control and bidi characters. */
internal fun hostLineRows(line: String): List<String> = line.split('\n').map(::visibleOperatorCommandArgument)

@Composable
private fun HostLineDialog(current: HostLineRequest) {
    // A second tap intended for the previous request must never approve this one.
    val doubleTapMillis = LocalViewConfiguration.current.doubleTapTimeoutMillis
    var ready by remember(current) { mutableStateOf(false) }
    LaunchedEffect(current) {
        delay(doubleTapMillis)
        ready = true
    }
    val line = current.line
    val rows = remember(current) { hostLineRows(line.line) }
    val decline = { current.answer.complete(MobileHostLineAnswer.DECLINED) }
    AlertDialog(
        onDismissRequest = { decline() },
        properties = DialogProperties(dismissOnClickOutside = false),
        title = { Text(stringResource(R.string.host_tools_line_title)) },
        text = {
            Column(
                Modifier.fillMaxWidth().heightIn(max = 360.dp).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(stringResource(R.string.host_tools_line_intro))
                Text(
                    stringResource(
                        R.string.host_tools_review_host,
                        visibleOperatorCommandArgument(line.hostName), visibleOperatorCommandArgument(line.hostId),
                    ),
                )
                Text(stringResource(R.string.host_tools_review_account, visibleOperatorCommandArgument(line.account)))
                Text(stringResource(R.string.host_tools_review_profile, visibleOperatorCommandArgument(line.profile)))
                Text(stringResource(R.string.host_tools_review_folder, visibleOperatorCommandArgument(line.folder)))
                Text(stringResource(R.string.host_tools_line_command))
                rows.forEach { row -> Text(row, fontFamily = FontFamily.Monospace) }
            }
        },
        confirmButton = {
            TextButton(
                enabled = ready,
                onClick = {
                    if (ready && HostTools.pending.value === current) {
                        current.answer.complete(MobileHostLineAnswer.CONFIRMED)
                    }
                },
            ) { Text(stringResource(R.string.host_tools_line_run)) }
        },
        dismissButton = {
            TextButton(onClick = { decline() }) { Text(stringResource(R.string.host_tools_line_deny)) }
        },
    )
}

// ---- the text of an approval ----

/** Keeps line breaks and tabs; every other control, format or bidi character becomes visible. */
internal fun visibleHostText(value: String): String = buildString {
    var index = 0
    while (index < value.length) {
        val codePoint = value.codePointAt(index)
        val hidden = codePoint != '\n'.code && codePoint != '\t'.code &&
            (Character.isISOControl(codePoint) || Character.getType(codePoint) == Character.FORMAT.toInt() ||
                codePoint in 0x2028..0x2029 || codePoint in 0xe0000..0xe007f)
        if (hidden) append("\\u{").append(codePoint.toString(16)).append('}') else appendCodePoint(codePoint)
        index += Character.charCount(codePoint)
    }
}

private fun hostActionLabel(action: MobileHostAction): Int = when (action) {
    MobileHostAction.EDIT_FILE -> R.string.host_tools_action_edit
    MobileHostAction.CREATE_FILE -> R.string.host_tools_action_create_file
    MobileHostAction.CREATE_FOLDER -> R.string.host_tools_action_create_folder
    MobileHostAction.RENAME -> R.string.host_tools_action_rename
    MobileHostAction.MOVE -> R.string.host_tools_action_move
    MobileHostAction.DELETE -> R.string.host_tools_action_delete
    MobileHostAction.RESTORE -> R.string.host_tools_action_restore
    MobileHostAction.PURGE -> R.string.host_tools_action_purge
    MobileHostAction.COPY -> R.string.host_tools_action_copy
    MobileHostAction.RUN -> R.string.host_tools_action_run
}

private fun hostPlaceText(context: Context, place: MobileHostPlace): String = when (val kind = place.kind) {
    is MobileHostPlaceKind.Host ->
        context.getString(R.string.host_tools_place_host, kind.name, kind.id, kind.export, place.path)
    is MobileHostPlaceKind.Workspace -> context.getString(R.string.host_tools_place_workspace, place.path)
    is MobileHostPlaceKind.Attachment -> context.getString(R.string.host_tools_place_attachment, place.path)
}

/** [originalDetails] are the complete arguments of the call, shown when the difference is shortened. */
internal fun hostReviewText(context: Context, question: MobileHostQuestion, originalDetails: String?): String {
    val rows = mutableListOf<String>()
    fun row(id: Int, value: String?) {
        if (value != null) rows += context.getString(id, value)
    }
    row(R.string.host_tools_review_action, context.getString(hostActionLabel(question.action)))
    val id = question.hostId
    if (id != null) {
        rows += context.getString(R.string.host_tools_review_host, question.host ?: id, id)
    }
    row(R.string.host_tools_review_path, question.path?.let { hostPlaceText(context, it) })
    row(R.string.host_tools_review_target, question.target?.let { hostPlaceText(context, it) })
    row(R.string.host_tools_review_account, question.account)
    row(R.string.host_tools_review_profile, question.profile)
    row(R.string.host_tools_review_folder, question.folder)
    row(R.string.host_tools_review_command, question.command)
    if (question.replaces) rows += context.getString(R.string.host_tools_review_replaces)
    if (question.includeHidden) rows += context.getString(R.string.host_tools_review_hidden)
    if (question.permanent) rows += context.getString(R.string.host_tools_review_permanent)
    question.changes?.let { changes ->
        rows += context.getString(
            R.string.host_tools_review_changes, changes.added.toString(), changes.removed.toString(),
        )
        rows += visibleHostText(changes.diff)
        if (changes.shortened) {
            rows += context.getString(R.string.host_tools_review_shortened)
            if (originalDetails != null) rows += originalDetails
        }
    }
    return rows.joinToString("\n")
}

/**
 * Adds to the approvals about hosts what the call would really do. Until that is known, or when
 * the call would fail, only refusing is offered. A decision is never added.
 */
internal class HostReviews(
    private val context: Context,
    private val scope: CoroutineScope,
    /** Asks for a new snapshot. */
    private val changed: () -> Unit,
) {
    private sealed interface Result {
        data object Checking : Result
        /** Not a question about a change on a host. */
        data object Plain : Result
        data class Ready(val question: MobileHostQuestion) : Result
        data class Refused(val detail: String) : Result
    }

    private class Entry {
        var result: Result = Result.Checking
        var loading = false
        var checkedAt = 0L
    }

    private val entries = mutableMapOf<Pair<String, String>, Entry>()

    fun clear() = synchronized(entries) { entries.clear() }

    /** Calls the native core; only on IO. */
    fun decorate(core: MobileCore, sessionId: String, snapshot: SessionSnapshot): SessionSnapshot {
        val ids = snapshot.approvals.map { it.id }.toSet()
        synchronized(entries) { entries.keys.removeAll { it.first == sessionId && it.second !in ids } }
        if (ids.isEmpty()) return snapshot
        val approvals = snapshot.approvals.map { approval ->
            if (core.isHostApproval(sessionId, approval.id)) decorated(core, sessionId, approval) else approval
        }
        return if (approvals == snapshot.approvals) snapshot else snapshot.copy(approvals = approvals)
    }

    private fun decorated(core: MobileCore, sessionId: String, approval: MobileApproval): MobileApproval {
        val key = sessionId to approval.id
        val now = System.nanoTime() / 1_000_000
        val (result, due) = synchronized(entries) {
            val entry = entries.getOrPut(key) { Entry() }
            val again = entry.result is Result.Checking ||
                (entry.result is Result.Refused && now - entry.checkedAt >= HostReviewAgainMillis)
            val due = entry.takeIf { again && !it.loading }
            due?.loading = true
            entry.result to due
        }
        if (due != null) load(core, key, due)
        val text = context.harwDisplayContext()
        return when (result) {
            Result.Plain -> approval
            Result.Checking -> approval.onlyRefusable(text.getString(R.string.host_tools_review_checking))
            is Result.Refused -> approval.onlyRefusable(
                listOf(text.getString(R.string.host_tools_review_refused), visibleHostText(result.detail))
                    .filter { it.isNotBlank() }.joinToString("\n"),
            )
            is Result.Ready -> approval.copy(details = hostReviewText(text, result.question, approval.details))
        }
    }

    private fun MobileApproval.onlyRefusable(details: String): MobileApproval =
        copy(details = details, decisions = decisions.filter { it == ApprovalDecision.REJECTED })

    private fun load(core: MobileCore, key: Pair<String, String>, entry: Entry) {
        scope.launch(Dispatchers.IO) {
            val result = try {
                when (val review = core.hostQuestion(key.first, key.second)) {
                    null -> Result.Plain
                    is MobileHostReview.Ready -> Result.Ready(review.question)
                    is MobileHostReview.Refused -> Result.Refused(review.detail)
                }
            } catch (_: MobileException) {
                Result.Refused("")
            } catch (_: IllegalStateException) {
                // The core was destroyed.
                Result.Refused("")
            }
            val news = synchronized(entries) {
                entry.loading = false
                entry.checkedAt = System.nanoTime() / 1_000_000
                val differs = entry.result != result
                if (differs) entry.result = result
                differs && entries[key] === entry
            }
            if (news) changed()
        }
    }
}

// ---- the setting ----

/** What the assistant of this device may do on the owner's hosts. */
@Composable
internal fun HostToolsChoice() {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val home = context.filesDir.path
    var mode by remember { mutableStateOf<MobileHostToolsMode?>(null) }
    var busy by remember { mutableStateOf(true) }
    var problem by remember { mutableStateOf<Int?>(null) }

    suspend fun load() {
        mode = try {
            withContext(Dispatchers.IO) { hostToolsMode(home) }
        } catch (error: Exception) {
            if (error is CancellationException) throw error
            problem = R.string.host_tools_load_failed
            null
        }
    }

    LaunchedEffect(Unit) {
        load()
        busy = false
    }

    fun choose(choice: MobileHostToolsMode) {
        if (busy || choice == mode) return
        val before = mode
        busy = true
        problem = null
        scope.launch {
            try {
                withContext(Dispatchers.IO) {
                    setHostToolsMode(home, choice)
                    // Also ends what is open to a host right now.
                    if (before == null || choice < before) HostTools.changed()
                }
            } catch (error: Exception) {
                if (error is CancellationException) throw error
                problem = R.string.host_tools_save_failed
            }
            load()
            busy = false
        }
    }

    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        Text(stringResource(R.string.host_tools_title), style = MaterialTheme.typography.titleMedium)
        Text(stringResource(R.string.host_tools_scope), style = MaterialTheme.typography.bodyMedium)
        Column(Modifier.selectableGroup()) {
            HostToolsRow(
                stringResource(R.string.host_tools_off), stringResource(R.string.host_tools_off_detail),
                selected = mode == MobileHostToolsMode.OFF, enabled = !busy,
            ) { choose(MobileHostToolsMode.OFF) }
            HostToolsRow(
                stringResource(R.string.host_tools_read), stringResource(R.string.host_tools_read_detail),
                selected = mode == MobileHostToolsMode.READ, enabled = !busy,
            ) { choose(MobileHostToolsMode.READ) }
            HostToolsRow(
                stringResource(R.string.host_tools_change), stringResource(R.string.host_tools_change_detail),
                selected = mode == MobileHostToolsMode.READ_AND_CHANGE, enabled = !busy,
            ) { choose(MobileHostToolsMode.READ_AND_CHANGE) }
        }
        problem?.let { StatusMessage(stringResource(it), error = true) }
        for (note in listOf(
            R.string.host_tools_note_right, R.string.host_tools_note_line,
            R.string.host_tools_note_chats, R.string.host_tools_note_provider,
        )) {
            Text(
                stringResource(note),
                style = MaterialTheme.typography.bodySmall,
                color = MaterialTheme.colorScheme.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun HostToolsRow(name: String, detail: String, selected: Boolean, enabled: Boolean, onClick: () -> Unit) {
    Row(
        Modifier.fillMaxWidth()
            .selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onClick)
            .padding(vertical = 10.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null, enabled = enabled)
        Column(Modifier.padding(start = 12.dp)) {
            Text(name, style = MaterialTheme.typography.bodyLarge)
            Text(detail, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
        }
    }
}
