package dev.harw.mobile

import android.graphics.Bitmap
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.Image
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Lock
import androidx.compose.material.icons.outlined.Info
import androidx.compose.material.icons.outlined.PhotoLibrary
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.Button
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.rememberCoroutineScope
import kotlinx.coroutines.launch
import androidx.compose.runtime.MutableState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.graphics.asImageBitmap
import androidx.compose.ui.layout.ContentScale
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException

/**
 * Local assistant view only. The owner supplies the sealed snapshot and commands that enforce
 * native access. No network, coding tools, routing, or storage from this composable.
 *
 * With an [answerer] this is the room of one phone UIA: every text names who answers and where.
 *
 * onSubmit must synchronously latch an accepted request or return false. True means admitted,
 * never committed. Do not add transcript text until native returns a durable snapshot.
 *
 * onRequestCancel tells whether the running reply will stop. [followUps] are the messages the owner
 * sends one by one after it; [followUpEdit] is held by the owner, who sends nothing while it is open.
 */
@Composable
internal fun UiaRoomPanel(
    state: UiaRoomState,
    onRequestUnlock: () -> Unit,
    onRetryOpen: () -> Unit,
    onSubmit: (UiaRoomSend) -> Boolean,
    onRequestCancel: (UiaRoomCancel) -> Boolean,
    onDismissIssue: (UiaRoomUnlockLease, UiaRoomWork.Failed) -> Unit,
    modifier: Modifier = Modifier,
    draftState: MutableState<String>? = null,
    imageDraftState: MutableState<UiaRoomImageDraft?>? = null,
    submittedDraftState: MutableState<SubmittedRoomDraft?>? = null,
    loadRoomPhoto: (suspend (UiaRoomPhotoPreviewRequest) -> Bitmap?)? = null,
    roomPhotoAllowed: (UiaRoomPhotoPreviewRequest) -> Boolean = { false },
    transcriptPosition: LazyListState? = null,
    linkedWorkCard: @Composable () -> Unit = {},
    memoryPort: UiaManualMemoryPort? = null,
    memoryAllowed: () -> Boolean = { false },
    answerer: UiaRoomAnswerer? = null,
    onContinue: (Int) -> Boolean = { false },
    loadEarlier: (suspend (Int) -> List<UiaCommittedPair>?)? = null,
    followUps: List<FollowUp> = emptyList(),
    followUpEdit: AssistantFollowUpEdit? = null,
    onFollowUpEdit: (AssistantFollowUpEdit?) -> Unit = {},
    onEnqueue: (String) -> Boolean = { false },
    onSaveFollowUp: (String, String) -> Boolean = { _, _ -> false },
    onRemoveFollowUp: (String) -> Unit = {},
    onResumeFollowUps: () -> Unit = {},
    tools: PrivateRoomTools? = null,
) {
    val latestState by rememberUpdatedState(state)
    // No subtree widget or editable state can register a Bundle saver with Home/Activity.
    // The owner still must obscure screenshots and clear active state when the vault relocks.
    CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
        Column(
            modifier = modifier.fillMaxSize().imePadding().padding(horizontal = pageInset).chatBottomInset().padding(top = 4.dp),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            // The provider stays fully readable even when its label needs more than one line.
            if (state is UiaRoomState.Open) Column(verticalArrangement = Arrangement.spacedBy(2.dp)) {
                Text(
                    answerer?.destination?.label() ?: stringResource(R.string.local_uia_room_on_device_subtitle),
                    style = MaterialTheme.typography.labelMedium,
                    color = MaterialTheme.colorScheme.primary,
                )
                when (answerer?.persona) {
                    UiaRoomPersonaNotice.Empty -> R.string.local_uia_room_persona_empty
                    UiaRoomPersonaNotice.Shortened -> R.string.local_uia_room_persona_shortened
                    UiaRoomPersonaNotice.None, null -> null
                }?.let { Text(stringResource(it), style = MaterialTheme.typography.bodySmall) }
            }
            when (state) {
                UiaRoomState.Locked -> RoomNotice(
                    title = stringResource(R.string.local_uia_room_locked_title),
                    body = stringResource(R.string.local_uia_room_locked_body),
                    action = stringResource(R.string.local_uia_room_unlock),
                    onAction = onRequestUnlock,
                    modifier = Modifier.weight(1f),
                    showLock = true,
                )
                UiaRoomState.Opening -> RoomNotice(
                    title = stringResource(R.string.local_uia_room_opening),
                    body = null,
                    modifier = Modifier.weight(1f),
                    showProgress = true,
                )
                is UiaRoomState.Unavailable -> RoomNotice(
                    title = if (answerer == null) stringResource(R.string.local_uia_room_unavailable_title)
                        else stringResource(R.string.local_uia_room_uia_unavailable_title, answerer.name),
                    body = state.issue.label(),
                    action = stringResource(R.string.local_uia_room_check_again),
                    onAction = onRetryOpen,
                    modifier = Modifier.weight(1f),
                )
                is UiaRoomState.Open -> key(state.snapshot.lease) {
                    RoomConversation(
                        state = state,
                        send = { draft, image ->
                            val request = prepareUiaRoomSend(state, draft, image)
                            request != null && request.isFor(latestState) && onSubmit(request)
                        },
                        cancel = {
                            val request = prepareUiaRoomCancel(state)
                            request != null && request.isFor(latestState) && onRequestCancel(request)
                        },
                        dismissIssue = {
                            val latest = latestState
                            if (latest is UiaRoomState.Open &&
                                latest.work === state.work && latest.work is UiaRoomWork.Failed &&
                                latest.snapshot.lease === state.snapshot.lease
                            ) onDismissIssue(state.snapshot.lease, latest.work)
                        },
                        modifier = Modifier.weight(1f),
                        draftState = draftState,
                        imageDraftState = imageDraftState,
                        submittedDraftState = submittedDraftState,
                        loadRoomPhoto = loadRoomPhoto,
                        roomPhotoAllowed = roomPhotoAllowed,
                        transcriptPosition = transcriptPosition,
                        linkedWorkCard = linkedWorkCard,
                        memoryPort = memoryPort,
                        memoryAllowed = memoryAllowed,
                        answerer = answerer,
                        onContinue = onContinue,
                        loadEarlier = loadEarlier,
                        followUps = followUps,
                        followUpEdit = followUpEdit,
                        onFollowUpEdit = onFollowUpEdit,
                        onEnqueue = onEnqueue,
                        onSaveFollowUp = onSaveFollowUp,
                        onRemoveFollowUp = onRemoveFollowUp,
                        onResumeFollowUps = onResumeFollowUps,
                        onCheckDelivery = onRetryOpen,
                        tools = tools,
                    )
                }
            }
        }
    }
}

@Composable
private fun RoomNotice(
    title: String,
    body: String?,
    modifier: Modifier = Modifier,
    action: String? = null,
    onAction: () -> Unit = {},
    showLock: Boolean = false,
    showProgress: Boolean = false,
) {
    Box(modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
        Column(
            verticalArrangement = Arrangement.spacedBy(10.dp),
            horizontalAlignment = Alignment.CenterHorizontally,
            modifier = Modifier.verticalScroll(rememberScrollState()).semantics { liveRegion = LiveRegionMode.Polite },
        ) {
            if (showLock) Icon(Icons.Outlined.Lock, contentDescription = null)
            Text(title, style = MaterialTheme.typography.titleMedium)
            body?.let { Text(it, color = MaterialTheme.colorScheme.onSurfaceVariant) }
            if (showProgress) LinearProgressIndicator(Modifier.fillMaxWidth())
            if (action != null) Button(onClick = onAction) { Text(action) }
        }
    }
}

/** Volatile per-unlock submission marker, not a retry queue or saved draft. */
internal class SubmittedRoomDraft(
    snapshot: UiaRoomSnapshot,
    val text: String,
    val image: UiaRoomImageDraft?,
    /** Work shown when this was sent. A failure from before says nothing about this message. */
    private val before: UiaRoomWork = UiaRoomWork.Idle,
    /** An older text that is still offered for use. */
    val earlier: SubmittedRoomDraft? = null,
) {
    val lease = snapshot.lease
    val revision = snapshot.revision
    /** The reply was seen running, or the room was shown again since. */
    var seen = false
    /** Not in the history, and the field already held other text. */
    var unsent by mutableStateOf(false)

    fun isOver(state: UiaRoomState.Open): Boolean =
        state.snapshot.lease !== lease || state.snapshot.revision != revision ||
            (state.permitsSend && (seen || state.work !== before))

    fun wasCommitted(next: UiaRoomSnapshot): Boolean =
        next.lease === lease && next.revision == revision + 1 &&
            next.pairs.lastOrNull()?.let {
                it.user == text.trim() && it.hasLibraryImage == (image != null)
            } == true
}

@Composable
private fun RoomConversation(
    state: UiaRoomState.Open,
    send: (String, UiaRoomImageDraft?) -> Boolean,
    cancel: () -> Boolean,
    dismissIssue: () -> Unit,
    modifier: Modifier,
    draftState: MutableState<String>?,
    imageDraftState: MutableState<UiaRoomImageDraft?>?,
    submittedDraftState: MutableState<SubmittedRoomDraft?>?,
    loadRoomPhoto: (suspend (UiaRoomPhotoPreviewRequest) -> Bitmap?)?,
    roomPhotoAllowed: (UiaRoomPhotoPreviewRequest) -> Boolean,
    transcriptPosition: LazyListState?,
    linkedWorkCard: @Composable () -> Unit,
    memoryPort: UiaManualMemoryPort?,
    memoryAllowed: () -> Boolean,
    answerer: UiaRoomAnswerer?,
    onContinue: (Int) -> Boolean,
    loadEarlier: (suspend (Int) -> List<UiaCommittedPair>?)?,
    followUps: List<FollowUp>,
    followUpEdit: AssistantFollowUpEdit?,
    onFollowUpEdit: (AssistantFollowUpEdit?) -> Unit,
    onEnqueue: (String) -> Boolean,
    onSaveFollowUp: (String, String) -> Boolean,
    onRemoveFollowUp: (String) -> Unit,
    onResumeFollowUps: () -> Unit,
    onCheckDelivery: () -> Unit,
    tools: PrivateRoomTools?,
) {
    // Nested under a per-unlock key and no SaveableStateRegistry. Never save this
    // draft to Android state, preferences, clipboard, files, diagnostics, or a ViewModel.
    val privateDraft = remember { mutableStateOf<String>("") }
    val activeDraft: MutableState<String> = draftState ?: privateDraft
    var draft by activeDraft
    val image = imageDraftState?.value
    val privateSubmission = remember { mutableStateOf<SubmittedRoomDraft?>(null) }
    var submitted by (submittedDraftState ?: privateSubmission)
    var photoPreview by remember { mutableStateOf<UiaRoomPhotoPreviewRequest?>(null) }
    var toolsOpen by remember { mutableStateOf(false) }
    BackHandler(enabled = toolsOpen) { toolsOpen = false }
    // Photos in a UIA room may have gone to a provider, so its marker names no place.
    val photoMarker = stringResource(
        if (answerer == null) R.string.private_library_assistant_photo_in_turn else R.string.local_uia_room_photo_marker,
    )
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val showingState by rememberUpdatedState(state)
    val photoGate by rememberUpdatedState(roomPhotoAllowed)
    val loadPhoto by rememberUpdatedState(loadRoomPhoto)
    DisposableEffect(lifecycle, state.snapshot.lease) {
        val observer = LifecycleEventObserver { _, _ ->
            if (lifecycle.currentState != Lifecycle.State.RESUMED) {
                photoPreview = null
                toolsOpen = false
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    fun photoStillAllowed(expected: UiaRoomPhotoPreviewRequest): Boolean =
        photoPreview === expected && lifecycle.currentState == Lifecycle.State.RESUMED &&
            expected.isFor(showingState) && photoGate(expected)

    photoPreview?.let { expected ->
        if (expected.isFor(state) && roomPhotoAllowed(expected)) {
            key(expected) {
                RoomPhotoDialog(
                    description = photoMarker,
                    load = { if (photoStillAllowed(expected)) loadPhoto?.invoke(expected) else null },
                    stillAllowed = { photoStillAllowed(expected) },
                    onClose = { if (photoPreview === expected) photoPreview = null },
                )
            }
        } else LaunchedEffect(expected) { if (photoPreview === expected) photoPreview = null }
    }
    // Queue admission can precede Android's foreground grant. Give the text back
    // on denial, Stop or model failure, with no automatic retry.
    val settledCommit = submitted?.let { !it.unsent && it.wasCommitted(state.snapshot) } == true
    LaunchedEffect(Unit) { submitted?.seen = true }
    LaunchedEffect(state.snapshot, state.work, submitted) {
        val previous = submitted?.takeIf { !it.unsent } ?: return@LaunchedEffect
        if (state.work is UiaRoomWork.Processing) previous.seen = true
        if (previous.wasCommitted(state.snapshot)) {
            imageDraftState?.let { holder ->
                if (previous.image != null && holder.value === previous.image) holder.value = null
            }
            submitted = previous.earlier
        } else if (previous.isOver(state)) {
            if (draft.isBlank()) {
                draft = previous.text
                submitted = previous.earlier
            } else {
                previous.unsent = true
            }
        }
    }
    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        val pairs = state.snapshot.pairs
        var savedOnly by remember { mutableStateOf(false) }
        var selections by remember(memoryPort) { mutableStateOf<UiaMemorySelections?>(null) }
        var memoryIssue by remember(memoryPort) { mutableStateOf(false) }
        var pending by remember(memoryPort) { mutableStateOf(false) }
        var reload by remember(memoryPort) { mutableStateOf(0) }
        val memoryScope = rememberCoroutineScope()
        val latestSnapshot by rememberUpdatedState(state.snapshot)
        val allowed by rememberUpdatedState(memoryAllowed)
        LaunchedEffect(memoryPort, state.snapshot.revision, reload) {
            if (memoryPort == null || !allowed()) return@LaunchedEffect
            val result = memoryPort.read(state.snapshot.revision)
            if (!allowed()) return@LaunchedEffect
            selections = (result as? UiaMemoryResult.Current)?.selections
            memoryIssue = result !is UiaMemoryResult.Current
        }
        if (memoryPort != null) {
            HarwActions {
                TextButton(onClick = { savedOnly = !savedOnly }, enabled = selections != null) {
                    Text(
                        stringResource(
                            if (savedOnly) R.string.local_uia_room_all_messages else R.string.local_uia_room_bookmarks,
                        ),
                    )
                }
                if (memoryIssue) TextButton(onClick = { reload += 1 }) {
                    Text(stringResource(R.string.local_uia_room_bookmarks_reload))
                }
            }
        }
        // Read-only and in RAM for this lease only, the newest earlier part first.
        var earlier by remember { mutableStateOf<List<List<UiaCommittedPair>>>(emptyList()) }
        var earlierLoading by remember { mutableStateOf(false) }
        var earlierFailed by remember { mutableStateOf(false) }
        val replyAuthor = answerer?.name ?: stringResource(R.string.local_uia_room_reply_author)
        val visiblePairs = pairs.asReversed().mapIndexedNotNull { index, pair ->
            val ordinal = pairs.size - index
            if (!savedOnly || ordinal in selections?.marked.orEmpty()) ordinal to pair else null
        }
        if (savedOnly && selections != null && visiblePairs.isEmpty()) {
            RoomNotice(
                stringResource(R.string.local_uia_room_bookmarks_empty_title),
                stringResource(R.string.local_uia_room_bookmarks_empty_body),
                Modifier.weight(1f),
            )
        } else if (pairs.isEmpty() && state.snapshot.segment == 0) {
            RoomNotice(
                title = stringResource(R.string.local_uia_room_empty_title),
                body = if (answerer == null) stringResource(R.string.local_uia_room_empty_body)
                    else stringResource(R.string.local_uia_room_uia_empty_body, answerer.name),
                modifier = Modifier.weight(1f),
            )
        } else {
            LazyColumn(
                modifier = Modifier.fillMaxWidth().weight(1f),
                reverseLayout = true,
                state = transcriptPosition ?: rememberLazyListState(),
                verticalArrangement = Arrangement.spacedBy(14.dp),
            ) {
                itemsIndexed(visiblePairs, key = { _, entry -> "${state.snapshot.segment}/${entry.first}" }) { _, (ordinal, pair) ->
                    Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                        RoomBubble(
                            stringResource(R.string.local_uia_room_you), pair.user, fromUser = true,
                            photoMarker = photoMarker.takeIf { pair.hasLibraryImage },
                            onOpenPhoto = if (pair.canPreviewLibraryImage && loadRoomPhoto != null) ({
                                val expected = UiaRoomPhotoPreviewRequest(
                                    state.snapshot.lease, state.snapshot.revision, ordinal,
                                )
                                if (lifecycle.currentState == Lifecycle.State.RESUMED &&
                                    expected.isFor(showingState) && photoGate(expected)
                                ) photoPreview = expected
                            }) else null,
                        )
                        RoomBubble(replyAuthor, pair.reply, fromUser = false)
                        selections?.let { current ->
                            if (memoryPort != null) {
                                val marked = ordinal in current.marked
                                TextButton(
                                    enabled = !pending,
                                    onClick = {
                                        if (pending || !allowed() || latestSnapshot !== state.snapshot) return@TextButton
                                        pending = true
                                        memoryScope.launch {
                                            try {
                                                val result = memoryPort.set(state.snapshot.revision, current, ordinal, !marked)
                                                if (!allowed() || latestSnapshot !== state.snapshot) return@launch
                                                when (result) {
                                                    is UiaMemoryResult.Current -> {
                                                        selections = result.selections
                                                        memoryIssue = false
                                                    }
                                                    UiaMemoryResult.Changed -> reload += 1
                                                    UiaMemoryResult.Unavailable -> memoryIssue = true
                                                }
                                            } finally { pending = false }
                                        }
                                    },
                                ) {
                                    Text(
                                        stringResource(
                                            if (marked) R.string.local_uia_room_bookmark_remove
                                            else R.string.local_uia_room_bookmark_add,
                                        ),
                                    )
                                }
                            }
                        }
                    }
                }
                earlier.forEachIndexed { index, part ->
                    val number = state.snapshot.segment - 1 - index
                    itemsIndexed(part.asReversed(), key = { place, _ -> "$number/${part.size - place}" }) { _, pair ->
                        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                            RoomBubble(
                                stringResource(R.string.local_uia_room_you), pair.user, fromUser = true,
                                photoMarker = photoMarker.takeIf { pair.hasLibraryImage },
                            )
                            RoomBubble(replyAuthor, pair.reply, fromUser = false)
                        }
                    }
                }
                val older = state.snapshot.segment - 1 - earlier.size
                if (older >= 0 && loadEarlier != null) item(key = "older") {
                    Column {
                        TextButton(
                            enabled = !earlierLoading,
                            onClick = {
                                if (earlierLoading) return@TextButton
                                earlierLoading = true
                                earlierFailed = false
                                memoryScope.launch {
                                    try {
                                        val part = loadEarlier(older)
                                        if (part == null) {
                                            earlierFailed = true
                                        } else {
                                            earlier = earlier + listOf(part)
                                        }
                                    } finally { earlierLoading = false }
                                }
                            },
                        ) {
                            Text(
                                stringResource(
                                    if (earlierLoading) R.string.local_uia_room_older_loading
                                    else R.string.local_uia_room_older,
                                ),
                            )
                        }
                        if (earlierFailed) Text(
                            stringResource(R.string.local_uia_room_older_failed),
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }
        }
        val partFull = answerer != null && state.snapshot.needsNextPart
        // A waiting message keeps its place in front of a new one.
        val queueing = state.work is UiaRoomWork.Processing || followUps.firstOrNull()?.state == FollowUpState.Waiting
        // The running message brought its own photo. Another one is sent only by hand.
        val photoWaits = queueing && image != null && image !== submitted?.image
        ChatExtras(spacing = 8.dp) {
            if (toolsOpen && tools != null) {
                AssistantComposerTools(buildList {
                    add(AssistantComposerTool(
                        Icons.Outlined.Tune, stringResource(R.string.cloud_screen_model_title), value = tools.model,
                        enabled = tools.modelEnabled,
                    ) { toolsOpen = false; tools.onModel() })
                    add(AssistantComposerTool(Icons.Outlined.PhotoLibrary, stringResource(R.string.local_uia_room_library)) {
                        toolsOpen = false; tools.onLibrary()
                    })
                    tools.onWork?.let { onWork -> add(AssistantComposerTool(
                        Icons.Outlined.Info, stringResource(
                            if (tools.workOpen) R.string.local_uia_room_work_hide else R.string.local_uia_room_work_show,
                        ),
                    ) { toolsOpen = false; onWork() }) }
                })
            }
            when (val work = state.work) {
                UiaRoomWork.Idle -> Unit
                UiaRoomWork.Continuing -> Column(
                    verticalArrangement = Arrangement.spacedBy(3.dp),
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                ) {
                    Text(stringResource(R.string.local_uia_room_continuing), style = MaterialTheme.typography.labelMedium)
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                }
                is UiaRoomWork.Processing -> Column(
                    verticalArrangement = Arrangement.spacedBy(3.dp),
                    modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                ) {
                    // Null until the user asked to stop exactly this reply.
                    var stopping by remember(work.attempt) { mutableStateOf<Boolean?>(null) }
                    Row(
                        modifier = Modifier.fillMaxWidth(),
                        verticalAlignment = Alignment.CenterVertically,
                    ) {
                        Text(
                            if (answerer == null) stringResource(R.string.local_uia_room_working)
                            else stringResource(R.string.local_uia_room_uia_working, answerer.name),
                            modifier = Modifier.weight(1f),
                            style = MaterialTheme.typography.labelMedium,
                        )
                        TextButton(enabled = stopping != true, onClick = { stopping = cancel() }) {
                            Text(
                                stringResource(
                                    if (stopping == true) R.string.assistant_follow_up_stopping
                                    else R.string.assistant_follow_up_stop,
                                ),
                            )
                        }
                    }
                    if (stopping == false) Text(
                        stringResource(R.string.assistant_follow_up_stop_refused),
                        style = MaterialTheme.typography.bodySmall,
                    )
                    LinearProgressIndicator(Modifier.fillMaxWidth())
                }
                is UiaRoomWork.Failed -> Surface(
                    shape = RoundedCornerShape(14.dp),
                    color = MaterialTheme.colorScheme.errorContainer,
                    contentColor = MaterialTheme.colorScheme.onErrorContainer,
                    modifier = Modifier.fillMaxWidth().semantics { liveRegion = LiveRegionMode.Polite },
                ) {
                    Row(
                        verticalAlignment = Alignment.CenterVertically,
                        modifier = Modifier.padding(horizontal = 8.dp),
                    ) {
                        Text(
                            if (answerer == null) work.issue.label() else work.issue.uiaLabel(answerer),
                            modifier = Modifier.weight(1f),
                        )
                        TextButton(onClick = dismissIssue) { Text(stringResource(R.string.local_uia_room_close)) }
                    }
                }
            }
            if (answerer != null && (partFull || when ((state.work as? UiaRoomWork.Failed)?.issue) {
                    UiaRoomRetryable.PartFull, UiaRoomRetryable.ContinueFailed, UiaRoomRetryable.ContinueUnknown -> true
                    else -> state.work === UiaRoomWork.Continuing
                })
            ) {
                Surface(
                    shape = RoundedCornerShape(14.dp),
                    color = MaterialTheme.colorScheme.secondaryContainer,
                    contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
                    modifier = Modifier.fillMaxWidth(),
                ) {
                    Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                        Text(stringResource(R.string.local_uia_room_continue_body))
                        Button(enabled = state.permitsSend, onClick = { onContinue(state.snapshot.segment) }) {
                            Text(stringResource(R.string.local_uia_room_continue))
                        }
                    }
                }
            }

            linkedWorkCard()
            if (image != null) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        if (image.isFor(state)) stringResource(R.string.private_library_assistant_photo_draft, image.selection.name)
                        else stringResource(R.string.private_library_assistant_photo_changed),
                        modifier = Modifier.weight(1f),
                        style = MaterialTheme.typography.labelMedium,
                        maxLines = 2,
                        overflow = TextOverflow.Ellipsis,
                    )
                    TextButton(enabled = state.permitsSend && !settledCommit, onClick = {
                        if (!settledCommit && imageDraftState?.value === image) imageDraftState?.value = null
                    }) { Text(stringResource(R.string.private_library_assistant_remove_photo)) }
                }
            }
            val unsent = submitted?.takeIf { it.unsent }
            AssistantStoppedNotice(
                unsent?.text,
                canUse = draft.isBlank() && state.work !== UiaRoomWork.Continuing,
                onUse = { text ->
                    if (draft.isBlank() && submitted === unsent) {
                        draft = text
                        submitted = unsent?.earlier
                    }
                },
                onClose = { if (submitted === unsent) submitted = unsent?.earlier },
                // The room already names why there is no reply.
                stopped = false,
            )
            AssistantFollowUpList(
                items = followUps,
                reasons = emptyMap(),
                edit = followUpEdit,
                onEdit = onFollowUpEdit,
                accepts = ::uiaRoomAcceptsDraft,
                onSave = { id, text -> onSaveFollowUp(id, text) },
                onRemove = onRemoveFollowUp,
                onResume = onResumeFollowUps,
                onUseAsNew = { item ->
                    if (draft.isBlank()) {
                        draft = item.text
                        onRemoveFollowUp(item.id)
                    }
                },
                canUseAsNew = draft.isBlank(),
                onCheck = { onCheckDelivery() },
                canCheck = state.permitsSend,
                note = R.string.assistant_follow_up_private_note,
                keyboard = KeyboardOptions(autoCorrectEnabled = false),
            )
            if (photoWaits) Text(
                stringResource(R.string.assistant_follow_up_photo_wait),
                style = MaterialTheme.typography.bodySmall,
            )
        }
        if (tools != null) AssistantComposerModel(tools.model)
        ChatInput(
            value = draft, onValueChange = {
                if (it.length <= 8 * 1024) {
                    draft = it
                    toolsOpen = false
                }
            },
            // Stays enabled at the end of a reply, so the keyboard does not close while typing.
            enabled = state.work !== UiaRoomWork.Continuing,
            hint = if (answerer == null) stringResource(R.string.local_uia_room_message_label)
                else stringResource(R.string.local_uia_room_uia_message_label, answerer.name),
            keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
            leading = if (tools != null) { { ChatToolsButton(toolsOpen) { toolsOpen = !toolsOpen } } } else null,
        ) {
            FilledIconButton(
                onClick = {
                    val typed = draft
                    if (queueing) {
                        if (!photoWaits && onEnqueue(typed)) draft = ""
                    } else if (!settledCommit && send(typed, image)) {
                        submitted = SubmittedRoomDraft(
                            state.snapshot, typed, image, state.work, submitted?.takeIf { it.unsent },
                        )
                        draft = ""
                    }
                },
                enabled = uiaRoomAcceptsDraft(draft) && state.work !== UiaRoomWork.Continuing &&
                    if (queueing) !photoWaits && followUps.size < MaxFollowUps
                    else !partFull && !settledCommit && (image == null || image.isFor(state)),
            ) {
                Icon(
                    Icons.AutoMirrored.Outlined.Send,
                    contentDescription = stringResource(
                        if (queueing) R.string.assistant_follow_up_add else R.string.local_uia_room_send,
                    ),
                )
            }
        }
    }
}

@Composable
private fun RoomPhotoDialog(
    description: String,
    load: suspend () -> Bitmap?,
    stillAllowed: () -> Boolean,
    onClose: () -> Unit,
) {
    var image by remember { mutableStateOf<Bitmap?>(null) }
    var loaded by remember { mutableStateOf(false) }
    val allowed by rememberUpdatedState(stillAllowed)
    LaunchedEffect(Unit) {
        if (!allowed()) return@LaunchedEffect
        val preview = try {
            load()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: PrivateLibraryException) {
            null
        } catch (_: IllegalStateException) {
            null
        }
        if (!allowed()) {
            preview?.recycle()
            return@LaunchedEffect
        }
        image = preview
        loaded = true
    }
    HarwAlertDialog(
        onDismissRequest = onClose,
        properties = DialogProperties(securePolicy = SecureFlagPolicy.Inherit),
        title = { Text(stringResource(R.string.private_library_assistant_open_photo)) },
        text = {
            val bitmap = image
            when {
                bitmap != null -> Image(
                    bitmap.asImageBitmap(),
                    description,
                    Modifier.fillMaxWidth().heightIn(max = 320.dp),
                    contentScale = ContentScale.Fit,
                )
                !loaded -> LinearProgressIndicator(Modifier.fillMaxWidth())
                else -> Text(stringResource(R.string.private_library_assistant_photo_unavailable))
            }
        },
        confirmButton = {
            TextButton(onClick = onClose) { Text(stringResource(R.string.private_library_assistant_close_photo)) }
        },
    )
}

@Composable
private fun RoomBubble(
    author: String,
    text: String,
    fromUser: Boolean,
    photoMarker: String? = null,
    onOpenPhoto: (() -> Unit)? = null,
) {
    ChatTurn(fromUser, author) {
        if (photoMarker != null) Text(photoMarker, style = MaterialTheme.typography.labelMedium)
        if (fromUser) Text(text, style = MaterialTheme.typography.bodyLarge)
        else MarkdownText(text, confidential = true)
        if (onOpenPhoto != null) TextButton(onClick = onOpenPhoto) {
            Text(stringResource(R.string.private_library_assistant_open_photo))
        }
    }
}

@Composable
private fun UiaRoomIssue.label(): String = stringResource(
    when (this) {
        UiaRoomIssue.Vault -> R.string.local_uia_room_issue_vault
        UiaRoomIssue.LocalModel -> R.string.local_uia_room_issue_local_model
        UiaRoomIssue.Reopen -> R.string.local_uia_room_issue_reopen
        UiaRoomIssue.Reconciliation -> R.string.local_uia_room_issue_reconciliation
    },
)

@Composable
private fun UiaRoomDestination.label(): String = when (this) {
    UiaRoomDestination.Unknown -> stringResource(R.string.local_uia_room_destination_unknown)
    UiaRoomDestination.NotChosen -> stringResource(R.string.local_uia_room_destination_none)
    UiaRoomDestination.OnDevice -> stringResource(R.string.live_chat_device)
    is UiaRoomDestination.Provider -> stringResource(R.string.local_uia_room_destination_provider, name)
}

@Composable
private fun UiaRoomRetryable.label(): String = when (this) {
    UiaRoomRetryable.Incomplete -> stringResource(R.string.local_uia_room_failed_incomplete)
    UiaRoomRetryable.Inference -> stringResource(R.string.local_uia_room_failed_inference)
    UiaRoomRetryable.Busy -> stringResource(R.string.local_uia_room_failed_busy)
    UiaRoomRetryable.Cancelled -> stringResource(R.string.local_uia_room_failed_cancelled)
    UiaRoomRetryable.PhotoModel -> stringResource(R.string.private_library_assistant_photo_model_required)
    UiaRoomRetryable.PhotoChanged -> stringResource(R.string.private_library_assistant_photo_changed)
    UiaRoomRetryable.PhotoInvalid -> stringResource(R.string.private_library_assistant_photo_invalid)
    UiaRoomRetryable.Interrupted -> stringResource(R.string.private_library_assistant_turn_interrupted)
    UiaRoomRetryable.ForegroundDenied -> stringResource(R.string.private_assistant_attempt_not_sent)
    UiaRoomRetryable.AttemptUnknown -> stringResource(R.string.private_library_assistant_turn_attempt_unknown)
    UiaRoomRetryable.UiaMissing -> stringResource(R.string.local_uia_room_failed_uia_missing)
    UiaRoomRetryable.ModelChoice -> stringResource(R.string.local_uia_room_failed_model_choice)
    UiaRoomRetryable.PartFull -> stringResource(R.string.local_uia_room_failed_part_full)
    UiaRoomRetryable.ContinueFailed -> stringResource(R.string.local_uia_room_failed_continue)
    UiaRoomRetryable.ContinueUnknown -> stringResource(R.string.local_uia_room_failed_continue_unknown)
}

/** The model of a UIA can be on the device or at a provider, so nothing here claims a local one. */
@Composable
private fun UiaRoomRetryable.uiaLabel(answerer: UiaRoomAnswerer): String {
    val text = when (this) {
        UiaRoomRetryable.Inference -> stringResource(R.string.local_uia_room_uia_failed_inference)
        UiaRoomRetryable.Busy -> stringResource(R.string.local_uia_room_uia_failed_busy)
        UiaRoomRetryable.PhotoModel -> stringResource(R.string.local_uia_room_uia_failed_photo_model)
        UiaRoomRetryable.PhotoInvalid -> stringResource(R.string.local_uia_room_uia_failed_photo_invalid)
        else -> label()
    }
    val onDevice = answerer.destination === UiaRoomDestination.OnDevice
    val note = when (this) {
        UiaRoomRetryable.Interrupted, UiaRoomRetryable.AttemptUnknown, UiaRoomRetryable.Cancelled,
        UiaRoomRetryable.Incomplete, UiaRoomRetryable.Inference ->
            if (!onDevice) stringResource(R.string.local_uia_room_provider_may_have_received)
            else if (this == UiaRoomRetryable.Inference) stringResource(R.string.local_uia_room_device_hint)
            else null
        else -> null
    }
    return if (note == null) text else "$text $note"
}
