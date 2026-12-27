package dev.harw.mobile

import android.content.ClipData
import android.content.ClipboardManager
import android.content.Context
import android.os.Build
import android.os.PersistableBundle
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.annotation.StringRes
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.ContentCopy
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AssistChip
import androidx.compose.material3.Button
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateListOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileDeviceMemorySelector
import uniffi.harw_mobile_ffi.MobileDeviceMemorySpace
import uniffi.harw_mobile_ffi.MobileTemporaryChatDestination
import uniffi.harw_mobile_ffi.MobileTemporaryChatException
import uniffi.harw_mobile_ffi.TemporaryChat
import uniffi.harw_mobile_ffi.TemporaryChatInterface
import uniffi.harw_mobile_ffi.TemporaryChatObserver
import uniffi.harw_mobile_ffi.UiaProfile
import uniffi.harw_mobile_ffi.UiaStore

internal enum class TemporaryTurnState { Running, Done, Stopped, Failed }

/** One question with its answer. Not a data class: its text would contain both. */
internal class TemporaryChatTurn(val id: Int, val question: String) {
    var answer by mutableStateOf("")
    var state by mutableStateOf(TemporaryTurnState.Running)
    var cut by mutableStateOf(false)
    /** Older exchanges were dropped before this one. */
    var forgotten by mutableStateOf(false)
}

/** The question whether an API model may get the picked memories with this one message. */
internal class TemporaryMemoryAsk(
    val destination: MobileTemporaryChatDestination,
    val picks: List<DeviceMemoryPick>,
)

@StringRes
internal fun temporaryChatProblem(error: Exception, onDevice: Boolean): Int = when (error) {
    is MobileTemporaryChatException.NoModel -> R.string.temporary_chat_error_model
    is MobileTemporaryChatException.HostOffline -> R.string.temporary_chat_error_host
    is MobileTemporaryChatException.AssistantMissing -> R.string.temporary_chat_error_persona
    is MobileTemporaryChatException.Invalid -> R.string.temporary_chat_error_invalid
    is MobileTemporaryChatException.TooLong -> R.string.temporary_chat_error_too_long
    is MobileTemporaryChatException.ContextFull -> R.string.temporary_chat_error_context
    is MobileTemporaryChatException.Busy -> R.string.temporary_chat_error_busy
    is MobileTemporaryChatException.Ended -> R.string.temporary_chat_error_ended
    is MobileTemporaryChatException.DestinationChanged -> R.string.temporary_chat_error_changed
    is MobileTemporaryChatException.MemoryRefused -> R.string.temporary_chat_error_memory_refused
    is MobileTemporaryChatException.MemoryUnavailable -> R.string.temporary_chat_error_memory_changed
    else -> if (onDevice) R.string.temporary_chat_error_no_answer_phone else R.string.temporary_chat_error_no_answer_api
}

/** The message was refused on this phone and reached no provider. Its text goes back to the input. */
internal fun temporaryChatNotSent(error: Exception): Boolean = when (error) {
    is MobileTemporaryChatException.NoModel,
    is MobileTemporaryChatException.HostOffline,
    is MobileTemporaryChatException.AssistantMissing,
    is MobileTemporaryChatException.Invalid,
    is MobileTemporaryChatException.TooLong,
    is MobileTemporaryChatException.Busy,
    is MobileTemporaryChatException.MemoryRefused,
    is MobileTemporaryChatException.MemoryUnavailable,
    -> true
    else -> false
}

/** Stops and forgets on the native side, then releases the object. */
private fun TemporaryChatInterface.retire() {
    try {
        end()
    } catch (_: Exception) {
        // Already released.
    }
    (this as? AutoCloseable)?.close()
}

/**
 * One temporary chat of a window. It lives in memory only and belongs to no session, draft or saved
 * state. All calls on the main thread.
 */
internal class TemporaryChatVisit(
    context: Context,
    private val scope: CoroutineScope,
    // The displayed turn and any restored draft always contain only the user's own words.
    private val modelInput: (String) -> String = { it },
    private val openChat: (Context, String?, String?) -> TemporaryChatInterface = { app, model, persona ->
        TemporaryChat.open(app.filesDir.path, AndroidPlatformKeystore(app), model, persona)
    },
) {
    private val app = context.applicationContext
    var shown by mutableStateOf(true)
    var selection by mutableStateOf<String?>(null)
        private set
    var uiaId by mutableStateOf<String?>(null)
        private set
    var destination by mutableStateOf<MobileTemporaryChatDestination?>(null)
        private set
    val turns = mutableStateListOf<TemporaryChatTurn>()
    var draft by mutableStateOf("")
    var running by mutableStateOf<TemporaryChatTurn?>(null)
        private set
    @get:StringRes
    var problem by mutableStateOf<Int?>(null)
        private set
    /** Why the chat cannot go on. Only a new one can. */
    @get:StringRes
    var closed by mutableStateOf<Int?>(null)
        private set
    var ask by mutableStateOf<TemporaryMemoryAsk?>(null)
        private set
    /** Own picks: those of ordinary chats never reach this one. */
    val memory = DeviceMemoryTurns()
    var slot by mutableStateOf(newSlot())
        private set

    private var chat: TemporaryChatInterface? = null
    private var opening = 0
    private var answering: Job? = null
    private var turnIds = 0
    private var forgotten = 0u

    /** Model and persona stay fixed from the first message on. */
    val locked get() = turns.isNotEmpty() || closed != null
    val hasContent get() = turns.isNotEmpty() || draft.isNotBlank()
    val canSend get() = destination != null && running == null && closed == null && draft.isNotBlank()

    private fun newSlot() =
        ChatFileSlot(ChatFileOwner(true, null, null), UUID.randomUUID().toString(), newChat = true)

    fun chooseModel(choice: String?) {
        if (locked) return
        selection = choice
        prepare()
    }

    fun chooseUia(id: String?) {
        if (locked) return
        uiaId = id
        prepare()
    }

    /** Opens the chosen model and persona. A result for an older choice is dropped. */
    fun prepare() {
        if (locked) return
        release()
        val current = ++opening
        val model = selection
        val uia = uiaId
        destination = null
        problem = null
        ask = null
        scope.launch {
            var opened: TemporaryChatInterface? = null
            try {
                val place = withContext(Dispatchers.IO) {
                    val native = openChat(app, model, uia)
                    opened = native
                    native.destination()
                }
                if (opening == current) {
                    chat = opened
                    opened = null
                    destination = place
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                if (opening == current) {
                    problem = if (error is MobileTemporaryChatException) temporaryChatProblem(error, onDevice = true)
                    else R.string.temporary_chat_error_model
                }
            } finally {
                opened?.retire()
            }
        }
    }

    fun requestSend() {
        val place = destination ?: return
        if (!canSend) return
        val picks = memory.picks(slot)
        when {
            place.onDevice || picks.isEmpty() -> send(place, picks, null)
            picks.any { it.space == MobileDeviceMemorySpace.OFFLINE } ->
                memory.fail(slot, R.string.device_memory_offline_refused)
            else -> ask = TemporaryMemoryAsk(place, picks)
        }
    }

    fun answerMemory(question: TemporaryMemoryAsk, yes: Boolean) {
        if (ask !== question) return
        ask = null
        if (yes && canSend && destination == question.destination && memory.picks(slot) == question.picks) {
            send(question.destination, question.picks, question.destination.binding)
        }
    }

    private fun send(place: MobileTemporaryChatDestination, picks: List<DeviceMemoryPick>, confirmed: String?) {
        val native = chat ?: return
        val text = draft.trim()
        val turn = TemporaryChatTurn(++turnIds, text)
        val observer = object : TemporaryChatObserver {
            override fun onText(delta: String) {
                // Posted in order. Text of an older or stopped message is dropped.
                scope.launch(Dispatchers.Main) { if (running === turn) turn.answer += delta }
            }
        }
        problem = null
        draft = ""
        turns += turn
        running = turn
        answering = scope.launch {
            try {
                val reply = native.send(
                    modelInput(text), picks.map { MobileDeviceMemorySelector(it.space, it.id, it.revision) }, confirmed, observer,
                )
                if (running !== turn) return@launch
                turn.answer = reply.text
                turn.cut = reply.cut
                turn.forgotten = reply.forgotten > forgotten
                forgotten = reply.forgotten
                turn.state = TemporaryTurnState.Done
                memory.clear(slot)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                if (running === turn) fail(turn, error, place.onDevice)
            } finally {
                if (running === turn) running = null
            }
        }
    }

    private fun fail(turn: TemporaryChatTurn, error: Exception, onDevice: Boolean) {
        val reason = temporaryChatProblem(error, onDevice)
        when {
            error is MobileTemporaryChatException.DestinationChanged || error is MobileTemporaryChatException.Ended -> {
                end()
                closed = reason
            }
            temporaryChatNotSent(error) -> {
                turns.remove(turn)
                draft = if (draft.isBlank()) turn.question else "${turn.question}\n$draft"
                problem = reason
            }
            // Never sent again by itself: the message may have been processed.
            error is MobileTemporaryChatException.Stopped -> {
                turn.state = TemporaryTurnState.Stopped
                memory.clear(slot)
            }
            else -> {
                turn.state = TemporaryTurnState.Failed
                problem = reason
                memory.clear(slot)
            }
        }
    }

    fun stop() {
        try {
            chat?.stop()
        } catch (_: Exception) {
            // The chat was already released, which stops it too.
        }
    }

    fun hostStarting() {
        if (problem == R.string.temporary_chat_error_host) problem = R.string.temporary_chat_host_starting
    }

    /** Ends this conversation and begins an empty one with the same model and persona. */
    fun startNew() {
        end()
        closed = null
        slot = newSlot()
        prepare()
    }

    /** Forgets everything at once. Safe to repeat; a late answer or delta is ignored. */
    fun end() {
        opening++
        running = null
        release()
        answering?.cancel()
        answering = null
        destination = null
        problem = null
        ask = null
        turns.clear()
        draft = ""
        forgotten = 0u
        memory.clear(slot)
    }

    private fun release() {
        val previous = chat
        chat = null
        previous?.retire()
    }
}

/** A chat without history or memory. It never creates a session. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun TemporaryChatScreen(
    visit: TemporaryChatVisit,
    onClose: () -> Unit,
    onStartLocalHost: () -> Boolean,
) {
    val activity = LocalActivity.current
    DisposableEffect(activity) {
        if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) activity?.setRecentsScreenshotEnabled(false)
        onDispose {
            if (Build.VERSION.SDK_INT >= Build.VERSION_CODES.TIRAMISU) activity?.setRecentsScreenshotEnabled(true)
        }
    }
    // Remembered, never saved: Android may write saved state to disk.
    var modelsOpen by remember(visit) { mutableStateOf(false) }
    var leaving by remember(visit) { mutableStateOf(false) }
    var restarting by remember(visit) { mutableStateOf(false) }
    val destination = visit.destination
    fun leave() {
        if (visit.hasContent) leaving = true else onClose()
    }
    BackHandler { leave() }
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(title = stringResource(R.string.temporary_chat_title), onBack = ::leave) {
            if (visit.locked) {
                TextButton(onClick = { if (visit.hasContent) restarting = true else visit.startNew() }) {
                    Text(stringResource(R.string.temporary_chat_new))
                }
            }
        }
        Text(
            when {
                destination == null && (visit.closed != null || visit.problem != null) -> stringResource(R.string.temporary_chat_no_target)
                destination == null -> stringResource(R.string.temporary_chat_loading)
                destination.onDevice -> stringResource(R.string.temporary_chat_target_phone, destination.model)
                else -> stringResource(
                    R.string.temporary_chat_target_api, destination.provider, destination.model, destination.origin,
                )
            },
            Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 4.dp),
            style = MaterialTheme.typography.bodySmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        val scroll = rememberScrollState()
        var bottom by remember(visit) { mutableIntStateOf(0) }
        LaunchedEffect(scroll.maxValue, visit.turns.size) {
            if (visit.turns.isEmpty() || scroll.maxValue == Int.MAX_VALUE) return@LaunchedEffect
            // Follows the answer until the user scrolls up.
            if (scroll.value >= bottom - 48) scroll.scrollTo(scroll.maxValue)
            bottom = scroll.maxValue
        }
        Column(
            Modifier.weight(1f).fillMaxWidth().verticalScroll(scroll).padding(horizontal = pageInset, vertical = 8.dp),
            verticalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            val closed = visit.closed
            if (closed != null) {
                StatusMessage(stringResource(closed), error = true)
                Button(onClick = visit::startNew) { Text(stringResource(R.string.temporary_chat_new)) }
            } else if (visit.turns.isEmpty()) {
                TemporaryChatChoices(visit, onModels = { modelsOpen = true })
                if (destination != null) TemporaryChatCard(destination)
            }
            for (turn in visit.turns) key(turn.id) { TemporaryTurn(turn) }
        }
        TemporaryChatComposer(visit, onStartLocalHost)
    }
    if (modelsOpen && !visit.locked) {
        ModalBottomSheet(
            onDismissRequest = { modelsOpen = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            LocalModelSheet(
                onChanged = {},
                canChange = { !visit.locked },
                pendingSelection = destination?.selection ?: visit.selection,
                newChat = true,
                uiaId = null,
                onPick = {
                    visit.chooseModel(it)
                    modelsOpen = false
                },
            )
        }
    }
    if (leaving || restarting) {
        AlertDialog(
            onDismissRequest = { leaving = false; restarting = false },
            title = { Text(stringResource(R.string.temporary_chat_end_title)) },
            text = { Text(stringResource(R.string.temporary_chat_end_detail)) },
            confirmButton = {
                TextButton(onClick = {
                    val close = leaving
                    leaving = false
                    restarting = false
                    if (close) onClose() else visit.startNew()
                }) { Text(stringResource(R.string.temporary_chat_end_confirm)) }
            },
            dismissButton = {
                TextButton(onClick = { leaving = false; restarting = false }) {
                    Text(stringResource(R.string.common_cancel))
                }
            },
        )
    }
    visit.ask?.let { question -> TemporaryMemoryDialog(question) { visit.answerMemory(question, it) } }
}

@Composable
private fun TemporaryChatChoices(visit: TemporaryChatVisit, onModels: () -> Unit) {
    val context = LocalContext.current
    val profiles by produceState<List<UiaProfile>>(emptyList()) {
        value = withContext(Dispatchers.IO) {
            try {
                UiaStore(context.filesDir.path).use { it.listUias() }
            } catch (_: Exception) {
                emptyList()
            }
        }
    }
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
    val none = stringResource(R.string.temporary_chat_persona_none)
    val options = remember(profiles, visit.uiaId, unnamed) { draftUiaOptions(profiles, visit.uiaId, null, unnamed) }
    var personasOpen by remember { mutableStateOf(false) }
    val model = visit.destination?.model ?: stringResource(R.string.live_chat_model)
    AssistChip(
        onClick = onModels,
        label = {
            Text(
                stringResource(R.string.temporary_chat_model, model),
                maxLines = 1, overflow = TextOverflow.Ellipsis,
            )
        },
    )
    Box {
        val chosen = options.firstOrNull { it.effective }?.label() ?: none
        AssistChip(
            onClick = { personasOpen = true },
            label = {
                Text(
                    stringResource(R.string.temporary_chat_persona, chosen),
                    maxLines = 1, overflow = TextOverflow.Ellipsis,
                )
            },
        )
        DropdownMenu(expanded = personasOpen, onDismissRequest = { personasOpen = false }) {
            DropdownMenuItem(
                text = { Text(if (visit.uiaId == null) "✓ $none" else none) },
                onClick = {
                    personasOpen = false
                    visit.chooseUia(null)
                },
            )
            options.forEach { option ->
                DropdownMenuItem(
                    text = { PersonalUiaChoiceText(option.name, option.ordinal, selected = option.effective) },
                    onClick = {
                        personasOpen = false
                        visit.chooseUia(option.id)
                    },
                )
            }
        }
    }
}

/** Everything the user has to know before the first message. */
@Composable
private fun TemporaryChatCard(destination: MobileTemporaryChatDestination) {
    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
    Surface(
        Modifier.fillMaxWidth(),
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(8.dp)) {
            Text(stringResource(R.string.temporary_chat_card_title), style = MaterialTheme.typography.titleSmall)
            val lines = buildList {
                if (destination.onDevice) {
                    add(stringResource(R.string.temporary_chat_card_phone, destination.model))
                } else {
                    add(
                        stringResource(
                            R.string.temporary_chat_card_api,
                            destination.provider, destination.model, destination.origin,
                        ),
                    )
                    add(stringResource(R.string.temporary_chat_card_retention))
                }
                destination.persona?.let {
                    add(stringResource(R.string.temporary_chat_card_persona, it.ifBlank { unnamed }))
                }
                add(stringResource(R.string.temporary_chat_card_history))
                add(stringResource(R.string.temporary_chat_card_memory))
                add(stringResource(R.string.temporary_chat_card_end))
                add(stringResource(R.string.temporary_chat_card_pin))
                add(stringResource(R.string.temporary_chat_card_copy))
            }
            for (line in lines) Text(line, style = MaterialTheme.typography.bodySmall)
        }
    }
}

@Composable
internal fun TemporaryTurn(turn: TemporaryChatTurn) {
    val colors = MaterialTheme.colorScheme
    val excluded = turn.state == TemporaryTurnState.Stopped || turn.state == TemporaryTurnState.Failed
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        if (turn.forgotten) StatusMessage(stringResource(R.string.temporary_chat_forgotten))
        ChatTurn(user = true, author = stringResource(R.string.temporary_chat_you)) {
            Text(turn.question, style = MaterialTheme.typography.bodyLarge)
            TemporaryCopyButton(turn.question)
        }
        if (turn.answer.isNotEmpty()) ChatTurn(user = false, author = "Harw") {
            if (turn.state == TemporaryTurnState.Done) MarkdownText(turn.answer, Modifier.fillMaxWidth(), confidential = true)
            else Text(turn.answer, style = MaterialTheme.typography.bodyLarge)
            if (turn.state != TemporaryTurnState.Running) TemporaryCopyButton(turn.answer)
        }
        val note = when {
            turn.state == TemporaryTurnState.Running -> R.string.temporary_chat_running
            turn.state == TemporaryTurnState.Stopped -> R.string.temporary_chat_stopped
            excluded -> R.string.temporary_chat_failed
            turn.cut -> R.string.temporary_chat_cut
            else -> null
        }
        if (note != null) {
            Text(
                stringResource(note),
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                style = MaterialTheme.typography.labelMedium,
                color = colors.onSurfaceVariant,
            )
        }
        if (excluded) {
            Text(
                stringResource(R.string.temporary_chat_excluded),
                style = MaterialTheme.typography.labelMedium,
                color = colors.onSurfaceVariant,
            )
        }
    }
}

@Composable
private fun TemporaryCopyButton(text: String) {
    val context = LocalContext.current
    IconButton(onClick = { copyTemporaryMessage(context, text) }) {
        Icon(Icons.Outlined.ContentCopy, stringResource(R.string.temporary_chat_copy))
    }
}

/** The label names neither the chat nor its content. */
private fun copyTemporaryMessage(context: Context, text: String) {
    val clipboard = context.getSystemService(Context.CLIPBOARD_SERVICE) as? ClipboardManager ?: return
    val clip = ClipData.newPlainText(context.getString(R.string.temporary_chat_clip_label), text)
    clip.description.extras = PersistableBundle().apply { putBoolean("android.content.extra.IS_SENSITIVE", true) }
    clipboard.setPrimaryClip(clip)
}

@Composable
private fun TemporaryChatComposer(visit: TemporaryChatVisit, onStartLocalHost: () -> Boolean) {
    val running = visit.running != null
    val destination = visit.destination
    var tools by remember(visit) { mutableStateOf(false) }
    BackHandler(enabled = tools && destination != null && visit.closed == null) { tools = false }
    Column(
        Modifier.fillMaxWidth().padding(horizontal = pageInset).chatBottomInset().padding(top = 6.dp),
        verticalArrangement = Arrangement.spacedBy(6.dp),
    ) {
        ChatExtras {
            visit.problem?.let { problem ->
                StatusMessage(stringResource(problem), error = problem != R.string.temporary_chat_host_starting)
                if (problem == R.string.temporary_chat_error_host) {
                    OutlinedButton(onClick = { if (onStartLocalHost()) visit.hostStarting() }) {
                        Text(stringResource(R.string.directory_start_local_host))
                    }
                }
                if (destination == null && visit.closed == null) {
                    OutlinedButton(onClick = visit::prepare) { Text(stringResource(R.string.temporary_chat_retry)) }
                }
            }
            if (destination != null && visit.closed == null) {
                DeviceMemoryComposerBar(
                    visit.memory, visit.slot, DeviceMemoryTarget.NewChat(destination.selection, null), enabled = !running, showPicker = tools,
                )
            }
        }
        if (visit.closed != null) return@Column
        BoundVoiceInput(
            route = VoiceRoute(VoiceSlot.TEMPORARY, listOf(visit, visit.slot, destination),
                { visit.shown && visit.closed == null && visit.destination == destination }),
            duringCapture = {
                if (running) IconButton(onClick = visit::stop) {
                    Icon(Icons.Outlined.Stop, stringResource(R.string.temporary_chat_stop))
                }
            },
            value = visit.draft, onValueChange = { visit.draft = it; tools = false },
            hint = stringResource(R.string.temporary_chat_hint),
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
            leading = if (destination != null) { {
                ChatToolsButton(tools) { tools = !tools }
            } } else null,
        ) {
            if (running) FilledIconButton(onClick = visit::stop) {
                Icon(Icons.Outlined.Stop, stringResource(R.string.temporary_chat_stop))
            } else FilledIconButton(enabled = visit.canSend, onClick = visit::requestSend) {
                Icon(Icons.AutoMirrored.Outlined.Send, stringResource(R.string.temporary_chat_send))
            }
        }
    }
}

/** Asked for every such message. It stores no approval. */
@Composable
private fun TemporaryMemoryDialog(question: TemporaryMemoryAsk, onAnswer: (Boolean) -> Unit) {
    val destination = question.destination
    AlertDialog(
        onDismissRequest = { onAnswer(false) },
        title = { Text(stringResource(R.string.temporary_chat_memory_title)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(6.dp)) {
                Text(
                    stringResource(
                        R.string.temporary_chat_memory_detail,
                        destination.provider, destination.model, destination.origin,
                    ),
                )
                for (pick in question.picks) {
                    Text(stringResource(R.string.device_memory_name_revision, pick.name, pick.revision.toString()))
                }
            }
        },
        confirmButton = {
            TextButton(onClick = { onAnswer(true) }) { Text(stringResource(R.string.temporary_chat_memory_send)) }
        },
        dismissButton = {
            TextButton(onClick = { onAnswer(false) }) { Text(stringResource(R.string.common_cancel)) }
        },
    )
}
