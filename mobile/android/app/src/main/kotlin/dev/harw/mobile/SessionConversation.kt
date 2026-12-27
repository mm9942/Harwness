package dev.harw.mobile

import android.content.res.Configuration
import android.net.Uri
import android.os.SystemClock
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.PickVisualMediaRequest
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material.icons.outlined.AddPhotoAlternate
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.produceState
import androidx.compose.runtime.rememberCoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.async
import kotlinx.coroutines.awaitAll
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.foundation.clickable
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.awaitLongPressOrCancellation
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyRow
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.CallSplit
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Edit
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowLeft
import androidx.compose.material.icons.automirrored.outlined.KeyboardArrowRight
import androidx.compose.material.icons.outlined.Construction
import androidx.compose.material.icons.outlined.Refresh
import androidx.compose.material.icons.outlined.Security
import androidx.compose.material.icons.filled.Stop
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material3.AssistChip
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.material3.Button
import androidx.compose.material3.Checkbox
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateMapOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.CustomAccessibilityAction
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.customActions
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.time.Instant
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle
import androidx.compose.ui.draw.drawWithContent
import org.json.JSONArray
import org.json.JSONObject
import uniffi.harw_mobile_ffi.ApprovalDecision
import uniffi.harw_mobile_ffi.ApprovalRisk
import uniffi.harw_mobile_ffi.MobileApproval
import uniffi.harw_mobile_ffi.MobileApprovalQuestion
import uniffi.harw_mobile_ffi.MobileHolder
import uniffi.harw_mobile_ffi.MobileHolderKind
import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.MobileSession
import uniffi.harw_mobile_ffi.MobileToolState
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.MobileCloudLibraryCommand
import uniffi.harw_mobile_ffi.MobileCloudLibraryReply
import uniffi.harw_mobile_ffi.MobileCloudLibraryScope
import uniffi.harw_mobile_ffi.ManageSupport
import uniffi.harw_mobile_ffi.ModelFileState
import uniffi.harw_mobile_ffi.ProviderKind
import uniffi.harw_mobile_ffi.ProviderStore
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind

// A draft has no session. A catalog fetched for another conversation can list
// available models, but its live route belongs only to that conversation.
internal fun ManageState.modelCatalogFor(sessionId: String?) =
    catalog?.takeIf { catalogSessionId == sessionId }

internal fun modelChipLabel(sessionModel: String?, liveModel: String?, liveProvider: String? = null): String? =
    when {
        liveModel != null && liveProvider != null -> "$liveProvider/$liveModel"
        else -> liveModel ?: sessionModel
    }

internal fun localModelLabel(context: android.content.Context, provider: String?, model: String?): String = when {
    provider.isNullOrBlank() || model.isNullOrBlank() -> context.getString(R.string.live_chat_model)
    provider == "local-gguf" -> context.getString(R.string.live_chat_device_model, model)
    else -> "$provider/$model"
}

/** Whether the vision projector of the on-device model is on the phone, so it reads images. */
internal fun localModelSeesImages(context: android.content.Context, modelId: String?): Boolean {
    if (modelId.isNullOrBlank()) return false
    if (localVisionFailure(context, modelId) != null) return false
    return try {
        uniffi.harw_mobile_ffi.modelProjector(ModelStore(context.applicationContext).modelsDir().path, modelId)
            ?.compatible == true
    } catch (_: Exception) {
        false
    }
}

/** Ob der Provider beim letzten Laden wirklich Bilder lesen kann (Status der Engine, nicht Dateiexistenz). */
internal fun localVisionLoaded(modelId: String?): Boolean {
    if (modelId.isNullOrBlank()) return false
    val status = try {
        uniffi.harw_mobile_ffi.localVisionStatus()
    } catch (_: Exception) {
        null
    } ?: return false
    return status.modelId == modelId && status.loaded
}

/** Fehlertext, wenn die Projektor-Datei des Modells vorhanden ist, aber beim letzten Laden nicht benutzbar war. */
private fun localVisionFailure(context: android.content.Context, modelId: String?): String? {
    val status = try {
        uniffi.harw_mobile_ffi.localVisionStatus()
    } catch (_: Exception) {
        null
    } ?: return null
    if (status.modelId != modelId || !status.projectorPresent || status.loaded) return null
    return status.error ?: context.getString(R.string.live_vision_unavailable)
}

internal fun modelChipBlock(support: ManageSupport?, active: Boolean): Int? = when {
    !active -> R.string.live_chat_not_active
    support == null || !support.manage -> R.string.live_chat_no_manage
    !support.control -> R.string.live_chat_no_control
    else -> null
}

/** Genau das erste `/` in einem leeren Entwurf oeffnet die Befehlsliste (nicht bei weiterem Text). */
internal fun slashOpensCommands(draft: String, manageSupported: Boolean): Boolean =
    manageSupported && draft == "/" && slashQuery(draft) != null

/** Waehlbare Modelle fuer den Wechsel: ausgemusterte (`retired`) fehlen. */
internal fun <T> switchableModels(models: List<T>, lifecycle: (T) -> String): List<T> =
    models.filter { lifecycle(it) != "retired" }

private class OpenArchiveSheet(val controller: ArchiveForkController, val attachment: ArchiveAttachment? = null)

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun SessionConversation(
    state: WorkspaceState,
    window: HarwWindowModel,
    sessionId: String,
    session: MobileSession?,
    connection: HarwConnection,
    authorizingApproval: Boolean,
    onDecide: ((String, Long, String, ApprovalDecision) -> Unit)? = null,
    onRespond: ((String, Long, ChatApprovalResponse) -> Unit)? = null,
    archiveMenu: ChatArchiveMenuEntry,
    modifier: Modifier = Modifier,
    agentVersion: Int = 0,
    showQuickPickers: Boolean = true,
) {
    val fileSlot = ChatFileSlot(ChatFileOwner.of(state), sessionId)
    val view = state.windows[sessionId]
    val snapshot = view?.snapshot
    val generation = view?.generation?.takeIf { state.online && it == state.generation }
    val active = generation != null && snapshot?.online == true
    val approvals = snapshot?.takeIf { it.sessionId == sessionId }?.approvals.orEmpty()
    val snapshotCanApprove = snapshot?.canApprove == true
    val snapshotCanInterrupt = snapshot?.canInterrupt == true
    // Replay supplies pending requests. Opening a form is a choice for this visit only.
    var reviewed by remember(connection, sessionId, state.sessionResetEpoch, generation, snapshot?.approvalVisit) {
        mutableStateOf<MobileApproval?>(null)
    }
    var approvalListOpen by remember(connection, sessionId, state.sessionResetEpoch, generation, snapshot?.approvalVisit) {
        mutableStateOf(false)
    }
    var transcriptJump by remember(sessionId) { mutableIntStateOf(0) }
    val approval = currentReviewRequest(reviewed, approvals)
    val turnId = snapshot?.runningTurnId
    val currentFailure = latestReplyError(snapshot?.transcript.orEmpty())
    val localReplyFailed = state.local && active && (currentFailure != null || snapshot?.lastFailure != null)
    val replyRunning = conversationReplyRunning(turnId, session?.state, localReplyFailed)
    val preservingReply = view?.preserveAnswerWhileReloading == true
    val attachDetail = snapshot?.detail
    val approvalNotice = chatApprovalNotice(attachDetail)
    val approvalReplayIncomplete = approvalNotice == ChatApprovalNotice.Incomplete
    val reviewStatus = approvalReviewStatus(approvalNotice, active)
    // A replay control is never a reply failure, even while retaining an older answer.
    val ordinaryDetail = attachDetail?.takeIf { approvalNotice == null }
    val replayPending = isAnswerReplayPending(attachDetail)
    val reloading = view?.answerReloadPending == true || preservingReply && replayPending
    val replyStatus = when {
        state.local && (!active || reloading) -> null
        // An incomplete list alone does not mean the agent is waiting for a decision.
        approvalReplayIncomplete || approvalNotice == ChatApprovalNotice.Reloading -> null
        else -> chatReplyStatus(
            attached = active, running = replyRunning, hasReplyText = !snapshot?.liveText.isNullOrBlank(),
            reloading = reloading, approval = approvals.isNotEmpty() ||
                session?.state == MobileSessionState.WAITING_FOR_APPROVAL,
        )
    }
    val approvalPending = SessionAction(sessionId, SessionActionKind.Decide) in state.pendingActions
    val interruptPending = SessionAction(sessionId, SessionActionKind.Interrupt) in state.pendingActions
    val sendPending = SessionAction(sessionId, SessionActionKind.Send) in state.pendingActions
    val holder = blockingHolder(view?.holder, turnRunning = turnId != null)
    val followUpViews by connection.followUps.views.collectAsState()
    val followUpKey = FollowUpKey.of(fileSlot)
    val followUp = followUpKey?.let { followUpViews[it] }
    // A reset drops the view, so the queue is read again when the chat comes back.
    LaunchedEffect(connection, fileSlot, active, followUp?.loaded) {
        if (active && followUp?.loaded != true) connection.followUps.open(fileSlot)
    }
    val queueReady = followUpKey == null || followUp?.loaded == true
    val replyPending = turnId != null || sendPending || followUp?.awaiting != null ||
        followUp?.queue?.items?.isNotEmpty() == true
    val stopping = turnId != null && (view?.stoppingTurnId == turnId || interruptPending)
    val access = conversationAccess(
        active = active,
        canSubmit = snapshot?.canSubmit == true,
        holder = holder,
        turnRunning = turnId != null,
    )
    val manageSupport = state.manage.support
    val manageOn = manageSupport?.manage == true
    var commandsOpen by rememberSaveable(sessionId) { mutableStateOf(false) }
    var managedRead by remember(connection, sessionId, state.generation, state.sessionResetEpoch) { mutableStateOf<ComposerManagedRequest?>(null) }
    val ctx = androidx.compose.ui.platform.LocalContext.current
    val titleFallback = rememberAutomaticChatTitle(
        context = ctx, connection = connection, profile = state.profile, deviceNodeId = state.deviceNodeId,
        generation = generation, sessionId = sessionId,
        committedCursor = snapshot?.head?.durable?.takeIf { active && !reloading && !replyRunning },
        hasTitle = session?.title?.isNotBlank() == true,
    )
    val draftText = window.draft(fileSlot).text
    LaunchedEffect(sessionId, state.online, state.generation) {
        connection.refreshManageSupport()
        if (!state.local) connection.refreshCatalog(sessionId)
    }
    // Nach erfolgreichem Ausfuehren im Blatt wird ein mit `/` begonnener Entwurf geleert.
    var seenCard by remember(sessionId) { mutableStateOf(state.manage.card) }
    LaunchedEffect(state.manage.card) {
        val card = state.manage.card
        if (card != null && card !== seenCard) {
            val effect = card.result.effect
            if (commandsOpen && effect != ManageEffect.REFUSED && effect != ManageEffect.STEPUP_REQUIRED &&
                window.draft(fileSlot).text.startsWith("/")
            ) {
                window.edit(fileSlot, "")
            }
        }
        seenCard = card
    }
    val requestedRead = managedRead
    if (requestedRead != null && generation != null) {
        val expectedProfile = state.profile
        val expectedNode = state.deviceNodeId
        val expectedReset = state.sessionResetEpoch
        DisposableEffect(requestedRead) {
            onDispose { requestedRead.dispose() }
        }
        val currentSession = {
            val now = connection.state.value
            requestedRead.active && managedRead === requestedRead && window.sessionId == sessionId && now.online &&
                now.generation == generation && now.profile == expectedProfile && now.deviceNodeId == expectedNode &&
                now.sessionResetEpoch == expectedReset && now.windows[sessionId]?.let {
                    it.generation == generation && it.snapshot?.online == true && !it.answerReloadPending
                } == true
        }
        val closeRead = {
            requestedRead.dispose()
            managedRead = null
        }
        ModalBottomSheet(
            onDismissRequest = closeRead,
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            HarwDialogGestureBar()
            ComposerManagedCommandSheet(requestedRead, connection, state, sessionId, generation, currentSession, closeRead) {
                if (currentSession() && window.draft(fileSlot).text == requestedRead.draft) window.edit(fileSlot, "")
            }
        }
    } else if (commandsOpen && manageOn) {
        ModalBottomSheet(
            onDismissRequest = { commandsOpen = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            HarwDialogGestureBar()
            CommandsScreen(
                state = state,
                connection = connection,
                sessionId = sessionId,
                initialQuery = slashQuery(draftText) ?: "",
                onBack = { commandsOpen = false },
                onInsert = { line -> window.edit(fileSlot, line) },
            )
        }
    }
    if (approvalListOpen && approvals.isNotEmpty()) {
        HarwAlertDialog(
            onDismissRequest = { approvalListOpen = false },
            title = { Text(stringResource(R.string.chat_requests_pending_count, approvals.size)) },
            text = {
                LazyColumn(Modifier.fillMaxWidth().heightIn(max = 400.dp)) {
                    items(approvals) { request ->
                        TextButton(
                            enabled = currentReviewRequest(request, approvals) != null,
                            onClick = {
                                approvalListOpen = false
                                reviewed = request
                            },
                        ) {
                            Column {
                                Text(stringResource(
                                    if (request.isQuestion) R.string.chat_question_title else R.string.chat_approval_title,
                                ))
                                Text(request.summary, maxLines = 2, overflow = TextOverflow.Ellipsis)
                            }
                        }
                    }
                }
            },
            confirmButton = {},
        )
    }
    if (approval != null) {
        val approvalVisit = snapshot?.approvalVisit
        val canRespond = active && snapshotCanApprove && !approvalReplayIncomplete
        fun respond(decision: ApprovalDecision, reply: String?) {
            val current = connection.state.value
            if (generation == null || !canRespond ||
                current.currentApproval(sessionId, generation, approval.id) != approval ||
                current.windows[sessionId]?.snapshot?.approvalVisit != approvalVisit
            ) return
            if (onRespond != null && approvalVisit != null) {
                onRespond(sessionId, generation, ChatApprovalResponse(approval, approvalVisit, decision, reply))
            } else if (reply == null) {
                onDecide?.invoke(sessionId, generation, approval.id, decision)
            }
        }
        if (approval.isQuestion) {
            QuestionScreen(
                approval = approval,
                approvalVisit = approvalVisit,
                draft = remember(sessionId, approval, approvalVisit) { QuestionDraft() },
                allowed = canRespond && onRespond != null,
                reviewStatus = reviewStatus,
                busy = authorizingApproval || approvalPending,
                failure = view?.error,
                onClose = { reviewed = null },
                onReply = ::respond,
                onSkip = { respond(ApprovalDecision.REJECTED, null) },
            )
        } else {
            ApprovalScreen(
                approval = approval,
                approvalVisit = approvalVisit,
                allowed = canRespond && (onRespond == null || approvalVisit != null),
                reviewStatus = reviewStatus,
                busy = authorizingApproval || approvalPending,
                failure = view?.error,
                allowRejectionReason = onRespond != null,
                onClose = { reviewed = null },
                onDecide = ::respond,
            )
        }
    }
    LaunchedEffect(reviewed, approval, approvals.isEmpty()) {
        if (approval == null) reviewed = null
        if (approvals.isEmpty()) approvalListOpen = false
    }
    val archiveRevision = observedArchiveRevision(
        sessionId, snapshot?.sessionId, active, reloading, snapshot?.head,
    )
    val archiveAttachment by produceState<ArchiveAttachment?>(
        null, connection, sessionId, active, state.generation, state.profile,
    ) {
        value = if (active) connection.archiveAttachment(sessionId) else null
    }
    var archiveSheet by remember(connection, sessionId, window.projectKey) { mutableStateOf<OpenArchiveSheet?>(null) }
    var restoredTimeline by remember(connection, state.profile, state.generation, sessionId, window.projectKey) {
        mutableStateOf<RetainedTimeline?>(null)
    }
    var retainedForkBusy by remember(connection, state.profile, state.generation, sessionId, window.projectKey) {
        mutableStateOf(false)
    }
    val historicalTimeline = restoredTimeline?.takeIf { active && archiveAttachment == it.attachment }
    val reloadProject = window.projectKey
    val canReloadAnswer = active && !state.stopping && !reloading && !replyRunning &&
        historicalTimeline == null && approvals.isEmpty() && !approvalReplayIncomplete &&
        state.pendingActions.none { it.sessionId == sessionId } && !window.draft(fileSlot).sending

    // Reload reattaches the reader. Reserve exact Stop, Send and approval
    // controls by never manually detaching their live attachment mid-action.
    fun reloadCurrentAnswer() {
        val expectedGeneration = generation ?: return
        if (!canReloadAnswer || restoredTimeline != null || window.sessionId != sessionId ||
            window.projectKey != reloadProject || window.draft(fileSlot).sending
        ) return
        val latest = connection.state.value
        if (!latest.online || latest.stopping || latest.generation != expectedGeneration ||
            latest.local != state.local || latest.profile != state.profile ||
            latest.deviceNodeId != state.deviceNodeId ||
            latest.pendingActions.any { it.sessionId == sessionId }
        ) return
        val latestWindow = latest.windows[sessionId] ?: return
        val latestSnapshot = latestWindow.snapshot ?: return
        val latestSummary = latest.sessions.firstOrNull { it.sessionId == sessionId }
            ?.takeIf { latest.sessionSummariesGeneration == expectedGeneration }
        if (latestWindow.generation != expectedGeneration || !latestSnapshot.online ||
            latestSnapshot.runningTurnId != null || latestSnapshot.approvals.isNotEmpty() ||
            latestSnapshot.detail == ApprovalReplayIncompleteNotice ||
            conversationReplyRunning(
                latestSnapshot.runningTurnId, latestSummary?.state,
                latest.local && (latestReplyError(latestSnapshot.transcript) != null || latestSnapshot.lastFailure != null),
            ) ||
            latestWindow.answerReloadPending ||
            latestWindow.preserveAnswerWhileReloading && isAnswerReplayPending(latestSnapshot.detail)
        ) return
        connection.reloadAnswer(sessionId)
    }

    LaunchedEffect(restoredTimeline, historicalTimeline) {
        if (historicalTimeline == null) restoredTimeline = null
    }
    BackHandler(enabled = historicalTimeline != null) { restoredTimeline = null }
    var archiveOpening by remember(connection, sessionId) { mutableStateOf(false) }
    val archiveCoroutine = rememberCoroutineScope()
    val menuAttachment = archiveAttachment?.takeIf {
        active && it.epoch == generation &&
            (archiveRevision != null || archiveSheet != null || it.archiveRetainedRewriteV1)
    }
    SideEffect {
        archiveMenu.publish(
            action = menuAttachment?.let { expected ->
                {
                    if (!archiveOpening) {
                        val project = window.projectKey
                        val profile = state.profile
                        archiveOpening = true
                        archiveCoroutine.launch {
                            try {
                                val controller = connection.archiveAccess(sessionId)
                                val actual = connection.archiveAttachment(sessionId)
                                val current = connection.state.value
                                if (window.sessionId != sessionId || window.projectKey != project ||
                                    current.profile != profile || current.generation != expected.epoch
                                ) return@launch
                                if (controller != null && actual == expected) {
                                    archiveSheet = OpenArchiveSheet(controller, actual)
                                } else {
                                    android.widget.Toast.makeText(ctx, ctx.getString(R.string.chat_fork_unavailable), android.widget.Toast.LENGTH_SHORT).show()
                                }
                            } finally {
                                archiveOpening = false
                            }
                        }
                    }
                }
            },
            opening = archiveOpening,
        )
    }
    DisposableEffect(archiveMenu) {
        onDispose { archiveMenu.publish(null) }
    }
    archiveSheet?.let { sheet ->
        val controller = sheet.controller
        val archiveState by controller.state.collectAsState()
        val attached = (archiveAttachment ?: sheet.attachment)?.takeIf { state.online && it.epoch == state.generation }
        val submitArchiveFork: (ArchiveRowLocator?) -> Unit = { locator ->
            val project = window.projectKey
            archiveCoroutine.launch {
                val currentAttachment = connection.archiveAttachment(sessionId) ?: return@launch
                val route = ArchiveForkRoute(sessionId, project, currentAttachment, sheet)
                if (!route.isStillOpen(window.sessionId, window.projectKey, currentAttachment, archiveSheet)) return@launch
                val child = if (locator == null) controller.retryUnknown() else controller.fork(locator)
                if (child != null) {
                    val current = connection.archiveAttachment(sessionId)
                    if (route.isStillOpen(window.sessionId, window.projectKey, current, archiveSheet)) {
                        archiveSheet = null
                        window.select(child)
                    }
                }
            }
        }
        ModalBottomSheet(
            onDismissRequest = { archiveSheet = null },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            HarwDialogGestureBar()
            Column(Modifier.fillMaxWidth().heightIn(max = 740.dp).padding(horizontal = pageInset, vertical = 8.dp)) {
                if (!archiveState.matches(attached)) {
                    Text(stringResource(R.string.live_chat_archive_off))
                } else {
                    if (archiveRevision != null && !archiveState.outcomeUnknown) {
                        if (archiveState.checkpoint == null) {
                            Text(stringResource(R.string.live_chat_archive_tip))
                        }
                        TextButton(
                            enabled = !archiveState.busy,
                            onClick = { archiveCoroutine.launch { controller.issue(archiveRevision) } },
                        ) { Text(stringResource(R.string.live_chat_archive_save)) }
                    }
                    if (attached?.archiveRetainedRewriteV1 == true && !archiveState.outcomeUnknown) {
                        archiveState.predecessor?.let { prior ->
                            val reason = if (prior.userEdit) stringResource(R.string.live_chat_before_edit) else stringResource(R.string.live_chat_before_replace)
                            Text("$reason · ${prior.recordedAt}", style = MaterialTheme.typography.bodySmall)
                        }
                        TextButton(
                            enabled = !archiveState.busy && !archiveState.noOlderPredecessor,
                            onClick = { archiveCoroutine.launch { controller.openPreviousRevision() } },
                        ) { Text(if (archiveState.predecessor == null) stringResource(R.string.live_chat_previous_saved) else stringResource(R.string.live_chat_even_older)) }
                        TextButton(
                            enabled = !archiveState.busy,
                            onClick = {
                                val expected = attached
                                val project = window.projectKey
                                val profile = state.profile
                                val stillOpen = {
                                    archiveSheet === sheet && window.sessionId == sessionId && window.projectKey == project &&
                                        connection.state.value.profile == profile && connection.state.value.generation == expected.epoch
                                }
                                archiveCoroutine.launch {
                                    val timeline = try {
                                        controller.readRetainedTimeline(expected, stillOpen, selected = archiveState.predecessor)
                                    } catch (cancelled: CancellationException) {
                                        throw cancelled
                                    } catch (_: Exception) {
                                        null
                                    }
                                    if (!stillOpen() || connection.archiveAttachment(sessionId) != expected) return@launch
                                    if (timeline == null) {
                                        android.widget.Toast.makeText(
                                            ctx, ctx.getString(R.string.chat_history_retained_unavailable), android.widget.Toast.LENGTH_LONG,
                                        ).show()
                                    } else {
                                        archiveSheet = null
                                        restoredTimeline = timeline
                                    }
                                }
                            },
                        ) { Text(stringResource(R.string.chat_history_show_retained_in_chat)) }
                    }
                    ArchiveForkPanel(
                        state = archiveState,
                        attachment = attached,
                        fetchMedia = { row, index, mode ->
                            val binding = attached
                            val checkpoint = archiveState.checkpoint
                            if (binding == null || checkpoint == null) {
                                uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
                            } else {
                                connection.archiveMediaPreview(binding, checkpoint.checkpointId, row, index, mode)
                            }
                        },
                        onOlder = { archiveCoroutine.launch { controller.loadOlder() } },
                        onNewest = { archiveCoroutine.launch { controller.loadNewest() } },
                        onFork = submitArchiveFork,
                        onResolveUnknown = { submitArchiveFork(null) },
                        modifier = Modifier.fillMaxWidth(),
                    )
                }
            }
        }
    }

    BoxWithConstraints(modifier.imePadding()) {
        val availableHeight = maxHeight
        Column(Modifier.fillMaxSize()) {
            if (historicalTimeline != null) {
                val expected = historicalTimeline.attachment
                val project = window.projectKey
                val profile = state.profile
                val stillOpen = {
                    restoredTimeline === historicalTimeline && window.sessionId == sessionId &&
                        window.projectKey == project && connection.state.value.profile == profile &&
                        connection.state.value.generation == expected.epoch
                }
                VerifiedRetainedTimelinePane(
                    timeline = historicalTimeline,
                    busy = retainedForkBusy,
                    onBackToCurrent = { restoredTimeline = null },
                    onOpenArchive = {
                        archiveCoroutine.launch {
                            val controller = connection.archiveAccess(sessionId)
                            val opened = try {
                                controller?.openPagedTimeline(historicalTimeline, stillOpen) == true
                            } catch (cancelled: CancellationException) {
                                throw cancelled
                            } catch (_: Exception) {
                                false
                            }
                            if (!stillOpen() || connection.archiveAttachment(sessionId) != expected) return@launch
                            if (controller != null && opened) {
                                archiveSheet = OpenArchiveSheet(controller, expected)
                                restoredTimeline = null
                            } else {
                                android.widget.Toast.makeText(ctx,
                                    ctx.getString(R.string.chat_history_retained_unavailable),
                                    android.widget.Toast.LENGTH_LONG).show()
                            }
                        }
                    },
                    fetchMedia = { row, index, mode ->
                        if (!stillOpen()) uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
                        else connection.archiveMediaPreview(
                            expected, historicalTimeline.checkpoint.checkpointId, row, index, mode,
                        ).takeIf { stillOpen() } ?: uniffi.harw_mobile_ffi.MobileMediaPreview.Offline
                    },
                    onFork = { row ->
                        if (!retainedForkBusy && stillOpen()) {
                            retainedForkBusy = true
                            archiveCoroutine.launch {
                                try {
                                    val controller = connection.archiveAccess(sessionId)
                                    val child = controller?.forkRetainedTimeline(historicalTimeline, row, stillOpen)
                                    if (!stillOpen() || connection.archiveAttachment(sessionId) != expected) return@launch
                                    if (child != null) {
                                        restoredTimeline = null
                                        window.select(child)
                                    } else {
                                        android.widget.Toast.makeText(
                                            ctx, ctx.getString(R.string.chat_history_retained_fork_unconfirmed),
                                            android.widget.Toast.LENGTH_LONG,
                                        ).show()
                                    }
                                } finally {
                                    retainedForkBusy = false
                                }
                            }
                        }
                    },
                    modifier = Modifier.weight(1f).fillMaxWidth(),
                )
                return@Column
            }
            val scope = rememberCoroutineScope()
            if (!state.local) {
                ServerVisibilityNote(
                    Modifier.padding(horizontal = pageInset, vertical = 4.dp),
                    state.manage.modelCatalogFor(sessionId)?.liveProvider,
                )
            }
            HolderBanner(
                access, holder, Modifier.padding(horizontal = pageInset, vertical = 4.dp), state.local,
                onResume = { scope.launch { connection.resumeSession(sessionId) } },
            )
            if (approvals.isNotEmpty()) {
                ApprovalStrip(
                    approvals,
                    canDecide = active && snapshotCanApprove && !approvalReplayIncomplete &&
                        (if (onRespond != null) snapshot?.approvalVisit != null
                        else onDecide != null && approvals.singleOrNull()?.isQuestion == false),
                    onClick = {
                        if (approvals.size == 1) reviewed = approvals.first()
                        else approvalListOpen = true
                    },
                    modifier = Modifier.padding(horizontal = pageInset, vertical = 5.dp),
                )
            }
            // Only the latest failure gets a dismissible notice. A retained partial
            // reply keeps a generic label without exposing older failure details.
            titleFallback?.let { ChatTitleFallbackButton(it, Modifier.padding(horizontal = pageInset)) }
            val detailedFailure = currentFailure?.text?.takeIf { !replyRunning && isIncompleteResponseNotice(it) }
            // The core writes the image notice for server chats too, and even a stale
            // "running" summary must not bring its raw English text to the screen.
            val localNotice = if (state.local && !replyRunning) {
                localFailureLabel(currentFailure?.text, snapshot?.lastFailure)
            } else imageFailureLabel(currentFailure?.text, snapshot?.lastFailure)
            val failure = view?.error ?: detailedFailure ?: localNotice?.let { stringResource(it) }
                ?: snapshot?.lastFailure
                ?: ordinaryDetail?.takeIf { preservingReply && !reloading }
                ?: currentFailure?.text
            var dismissed by remember(sessionId, generation, snapshot?.approvalVisit, approvalNotice) {
                mutableStateOf(false)
            }
            if (approvalNotice != null && !dismissed) {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 4.dp),
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    StatusMessage(stringResource(approvalNotice.message), Modifier.weight(1f))
                    if (approvalNotice == ChatApprovalNotice.Unbound) {
                        IconButton(onClick = { dismissed = true }) {
                            Icon(Icons.Outlined.Close, stringResource(R.string.chat_approval_dismiss_notice))
                        }
                    } else if (approvalReplayIncomplete && generation != null) {
                        TextButton(
                            onClick = {
                                val latest = connection.state.value
                                if (window.sessionId == sessionId && !authorizingApproval &&
                                    !window.draft(fileSlot).sending && latest.local == state.local &&
                                    latest.profile == state.profile && latest.deviceNodeId == state.deviceNodeId &&
                                    latest.sessionResetEpoch == state.sessionResetEpoch &&
                                    latest.canRetryApprovalReplay(sessionId, generation)
                                ) {
                                    connection.reloadAnswer(sessionId)
                                }
                            },
                            enabled = !authorizingApproval && !window.draft(fileSlot).sending &&
                                state.canRetryApprovalReplay(sessionId, generation),
                        ) { Text(stringResource(R.string.chat_approval_reload)) }
                    }
                }
            }
            ordinaryDetail?.takeUnless { it == failure || reloading || replayPending }?.let {
                StatusMessage(it, Modifier.padding(horizontal = pageInset, vertical = 4.dp))
            }
        if (LocalConfiguration.current.orientation == Configuration.ORIENTATION_PORTRAIT && snapshot != null) {
            MissionHeader(
                agents = snapshot.agents,
                jobs = snapshot.jobs,
                reasoning = snapshot.reasoning,
                finished = snapshot.finished,
                availableHeight = availableHeight,
                modifier = Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 4.dp),
            )
        }
            val agentName = rememberChatAgentName(sessionId, state.local, agentVersion) ?: "Harw"
            val versionScope = sessionHomeScope(state)
            var versions by remember(connection, versionScope, sessionId) {
                mutableStateOf<Map<String, List<ChatVersion>>>(emptyMap())
            }
            var versionsLoaded by remember(connection, versionScope, sessionId) { mutableStateOf(false) }
            var viewing by remember(connection, versionScope, sessionId) { mutableStateOf(emptyMap<String, Int>()) }
            var awaitingRewrite by remember(connection, versionScope, sessionId) { mutableStateOf<AwaitingChatRewrite?>(null) }
            var journalLoaded by remember(connection, versionScope, sessionId) { mutableStateOf(false) }
            var journalUnreadable by remember(connection, versionScope, sessionId) { mutableStateOf(false) }
            var journalBusy by remember(connection, versionScope, sessionId) { mutableStateOf(false) }
            val rewriteCoroutine = rememberCoroutineScope()
            LaunchedEffect(connection, versionScope, sessionId, active) {
                val owner = versionScope ?: return@LaunchedEffect
                if (!active || versionsLoaded) return@LaunchedEffect
                val (savedVersions, pending) = withContext(Dispatchers.IO) {
                    ChatVersions.load(ctx, owner, sessionId) to ChatVersions.readPending(ctx, owner, sessionId)
                }
                if (window.sessionId != sessionId || sessionHomeScope(connection.state.value) != owner) return@LaunchedEffect
                versions = savedVersions
                when (pending) {
                    is ChatVersions.Pending.Found -> window.restoreUncertainRewrite(connection, sessionId, pending)
                    ChatVersions.Pending.Unreadable -> journalUnreadable = true
                    ChatVersions.Pending.Missing -> Unit
                }
                journalLoaded = true
                versionsLoaded = true
            }
            LaunchedEffect(awaitingRewrite, snapshot?.head, snapshot?.transcript, active, reloading, versionsLoaded) {
                val owner = versionScope ?: return@LaunchedEffect
                val pending = awaitingRewrite ?: return@LaunchedEffect
                val observed = snapshot ?: return@LaunchedEffect
                val cursor = observed.head ?: return@LaunchedEffect
                if (active && !reloading && versionsLoaded && pending.observedOn(observed.transcript, cursor.durable)) {
                    if (!pending.previous.captureComplete) {
                        withContext(Dispatchers.IO) { ChatVersions.removePending(ctx, owner, sessionId, pending.requestId) }
                        if (window.sessionId != sessionId || sessionHomeScope(connection.state.value) != owner) return@LaunchedEffect
                        awaitingRewrite = null
                        android.widget.Toast.makeText(ctx, ctx.getString(R.string.chat_rewrite_archive_only),
                            android.widget.Toast.LENGTH_LONG).show()
                        return@LaunchedEffect
                    }
                    val saved = withContext(Dispatchers.IO) {
                        ChatVersions.append(ctx, owner, sessionId, versions, pending.anchor, pending.previous).also {
                            if (it.persisted) ChatVersions.removePending(ctx, owner, sessionId, pending.requestId)
                        }
                    }
                    if (window.sessionId != sessionId || sessionHomeScope(connection.state.value) != owner) return@LaunchedEffect
                    versions = saved.variants
                    viewing = emptyMap()
                    awaitingRewrite = null
                    if (!saved.persisted) {
                        android.widget.Toast.makeText(
                            ctx, ctx.getString(R.string.chat_history_variant_temporary), android.widget.Toast.LENGTH_LONG,
                        ).show()
                    }
                }
            }
            var forkPreparing by remember(sessionId) { mutableStateOf(false) }
            val forkError: (String) -> Unit = { message ->
                android.widget.Toast.makeText(ctx, message, android.widget.Toast.LENGTH_LONG).show()
            }
            val uncertainId = window.uncertainRewriteRequestId(connection, sessionId)
            val uncertainRewrite = uncertainId != null
            val canManageRewrite = generation != null && active && !replyRunning && !reloading && !sendPending
            val canResolveRewrite = generation != null && canManageRewrite &&
                connection.exactRewindAvailable(sessionId, generation)
            val canStartRewrite = generation != null && canManageRewrite &&
                connection.exactRewindAvailable(sessionId, generation, requireReceipt = false)
            val rewindAvailable = canStartRewrite && journalLoaded && !journalUnreadable && !journalBusy &&
                !uncertainRewrite && awaitingRewrite == null
            val reportRewrite: (DraftResult, RewriteVersionCandidate) -> Unit = report@{ outcome, candidate ->
                val current = connection.state.value
                if (window.sessionId != sessionId || sessionHomeScope(current) != versionScope ||
                    current.deviceNodeId != state.deviceNodeId || current.profile != state.profile ||
                    current.generation != generation
                ) return@report
                when (outcome) {
                    is DraftResult.ExactAccepted -> {
                        val before = candidate.previous.beforeDurable ?: return@report
                        awaitingRewrite = AwaitingChatRewrite(
                            candidate.anchor, before, candidate.previous, outcome.replacementItemId, candidate.requestId,
                        )
                    }
                    DraftResult.Accepted -> {
                        // Older hosts only acknowledge enqueueing. No invented
                        // replacement item or variant for that receipt.
                        forkError(ctx.getString(R.string.chat_screen_fork_variant_unconfirmed))
                    }
                    is DraftResult.Rejected -> forkError(outcome.error)
                }
            }
            val resend = { entryId: String, replacement: String? ->
                val all = snapshot?.transcript.orEmpty()
                val at = all.withIndex().singleOrNull { it.value.id == entryId }
                    ?.takeIf { it.value.kind == TranscriptKind.USER }?.index
                val currentHead = snapshot?.head
                if (replyRunning || replyPending) {
                    forkError(ctx.getString(R.string.follow_up_rewrite_wait))
                } else if (!rewindAvailable || !isDurableRewriteItemId(entryId) || at == null) {
                    forkError(ctx.getString(R.string.chat_fork_identify))
                } else if (generation != null && currentHead != null) {
                    val anchor = ChatVersions.anchorOf(all, at)
                    val previous = ChatVersion(
                        all.drop(at).map { it.copy(images = it.images.toList()) },
                        currentHead.durable,
                    )
                    val owner = versionScope
                    if (owner != null) {
                        val id = java.util.UUID.randomUUID().toString()
                        val pending = ChatVersions.Pending.Found(
                            DraftAttempt(replacement.orEmpty(), currentHead, id, rewindBefore = entryId),
                            RewriteVersionCandidate(anchor, previous, id),
                        )
                        journalBusy = true
                        rewriteCoroutine.launch {
                            try {
                                val reserved = withContext(Dispatchers.IO) {
                                    ChatVersions.reservePending(ctx, owner, sessionId, pending)
                                }
                                val current = connection.state.value
                                if (window.sessionId != sessionId || sessionHomeScope(current) != owner ||
                                    current.generation != generation || current.deviceNodeId != state.deviceNodeId) return@launch
                                if (!reserved) {
                                    when (val existing = withContext(Dispatchers.IO) {
                                        ChatVersions.readPending(ctx, owner, sessionId)
                                    }) {
                                        is ChatVersions.Pending.Found -> window.restoreUncertainRewrite(connection, sessionId, existing)
                                        ChatVersions.Pending.Unreadable -> journalUnreadable = true
                                        ChatVersions.Pending.Missing -> Unit
                                    }
                                    forkError(ctx.getString(R.string.chat_rewrite_journal_unavailable))
                                    return@launch
                                }
                                val admitted = window.regenerate(connection, sessionId, generation, pending) { outcome, candidate ->
                                    reportRewrite(outcome, candidate)
                                    if (outcome == DraftResult.Accepted &&
                                        window.sessionId == sessionId &&
                                        sessionHomeScope(connection.state.value) == owner &&
                                        connection.state.value.generation == generation
                                    ) {
                                        // Queue-only responses (for example a route compatibility change)
                                        // cannot settle the journal. Show the recovery affordance.
                                        window.restoreUncertainRewrite(connection, sessionId, pending)
                                    }
                                    if (outcome is DraftResult.Rejected && !outcome.ambiguous) {
                                        rewriteCoroutine.launch(Dispatchers.IO) {
                                            ChatVersions.removePending(ctx, owner, sessionId, id)
                                        }
                                    }
                                }
                                if (!admitted) {
                                    window.restoreUncertainRewrite(connection, sessionId, pending)
                                    forkError(ctx.getString(R.string.chat_rewrite_resolve_unavailable))
                                }
                            } finally {
                                journalBusy = false
                            }
                        }
                    }
                }
            }
            var forgetRewrite by remember(connection, versionScope, sessionId) { mutableStateOf(false) }
            var forgetRequestId by remember(connection, versionScope, sessionId) { mutableStateOf<String?>(null) }
            if (journalUnreadable || uncertainRewrite || awaitingRewrite != null) {
                FlowRow(
                    horizontalArrangement = Arrangement.spacedBy(8.dp),
                    modifier = Modifier.padding(horizontal = 12.dp),
                ) {
                    if (uncertainRewrite && !journalUnreadable) {
                        TextButton(
                            enabled = canResolveRewrite && !journalBusy,
                            onClick = {
                                val epoch = generation
                                if (epoch != null && !window.resolveUncertainRewrite(connection, sessionId, epoch, reportRewrite)) {
                                    forkError(ctx.getString(R.string.chat_rewrite_resolve_unavailable))
                                }
                            },
                        ) { Text(stringResource(R.string.chat_rewrite_resolve)) }
                    } else {
                        TextButton(
                            enabled = canReloadAnswer,
                            onClick = ::reloadCurrentAnswer,
                        ) { Text(stringResource(R.string.chat_rewrite_reload)) }
                    }
                    TextButton(
                        enabled = canManageRewrite && !journalBusy,
                        onClick = {
                            forgetRequestId = awaitingRewrite?.requestId ?: uncertainId
                            forgetRewrite = true
                        },
                    ) { Text(stringResource(R.string.chat_rewrite_forget)) }
                }
            }
            if (forgetRewrite) {
                HarwAlertDialog(
                    onDismissRequest = { forgetRewrite = false },
                    title = { Text(stringResource(R.string.chat_rewrite_forget)) },
                    text = { Text(stringResource(R.string.chat_rewrite_forget_explanation)) },
                    confirmButton = {
                        TextButton(
                            enabled = canManageRewrite && !journalBusy,
                            onClick = {
                                val current = connection.state.value
                                val owner = versionScope
                                if (owner != null && window.sessionId == sessionId &&
                                    sessionHomeScope(current) == owner && current.generation == generation &&
                                    current.deviceNodeId == state.deviceNodeId
                                ) {
                                    journalBusy = true
                                    val request = forgetRequestId
                                    rewriteCoroutine.launch {
                                        try {
                                            val cleared = withContext(Dispatchers.IO) {
                                                ChatVersions.removePending(ctx, owner, sessionId, request)
                                            }
                                            val live = connection.state.value
                                            if (window.sessionId != sessionId || sessionHomeScope(live) != owner ||
                                                live.generation != generation || live.deviceNodeId != current.deviceNodeId) return@launch
                                            if (!cleared) {
                                                forkError(ctx.getString(R.string.chat_rewrite_journal_unavailable))
                                                return@launch
                                            }
                                            journalUnreadable = false
                                            window.forgetUncertainRewrite(connection, sessionId, request)
                                            awaitingRewrite = null
                                            reloadCurrentAnswer()
                                        } finally {
                                            journalBusy = false
                                        }
                                    }
                                }
                                forgetRewrite = false
                            },
                        ) { Text(stringResource(R.string.chat_rewrite_forget_confirm)) }
                    },
                    dismissButton = {
                        TextButton(onClick = { forgetRewrite = false }) {
                            Text(stringResource(android.R.string.cancel))
                        }
                    },
                )
            }
            // Only offer Retry for an observed interruption and an exact
            // unique durable prompt. Never turn an unacknowledged send or
            // a policy refusal into a second request.
            val retryPrompt = snapshot?.transcript.orEmpty().let { transcript ->
                val latestUser = transcript.lastOrNull { it.kind == TranscriptKind.USER }
                latestUser?.takeIf { isDurableRewriteItemId(it.id) && transcript.count { row -> row.id == it.id } == 1 }
            }
            val interruptedReply = snapshot?.lastTurnInterrupted == true ||
                currentFailure?.text?.let(::isInterruptedResponseNotice) == true
            val retryMessage = if (interruptedReply && !replyRunning) {
                failure ?: stringResource(R.string.chat_reply_interrupted)
            } else failure
            val composerDraft = window.draft(fileSlot)
            retryMessage?.let {
                val failureId = currentFailure?.id ?: retryPrompt?.id ?: turnId
                val retry: (() -> Unit)? = if (interruptedReply && rewindAvailable && retryPrompt != null) {
                    { resend(retryPrompt.id, null) }
                } else null
                val pickers = archiveMenu.quickPickers
                val chooseModel = localReplyFailed && !replyRunning && !sendPending && view?.error == null &&
                    showQuickPickers && pickers.model.enabled
                // A restored draft already shows this text at the composer.
                if (it != composerDraft.error || retry != null || chooseModel) ChatErrorNotice(
                    window.chatNotices, listOf(connection, state.profile, sessionId, failureId, it),
                    message = it, onRetry = retry, persistent = state.local,
                    onChooseModel = if (chooseModel) pickers::openModel else null,
                )
            }
            // Messages from the queue were sent by the connection, not by this window.
            val sentLedger = if (connection.followUps.sentImages[fileSlot] != null) connection.followUps.sentImages
                else window.sentImages
            val sentImages = sentLedger[fileSlot]
            val sentOutcome = remember(sentImages, snapshot?.transcript, snapshot?.head) {
                sentImages?.let { sentImageOutcome(it, snapshot?.transcript.orEmpty(), snapshot?.head) }
            }
            val sentSettled = active && !reloading && turnId == null
            val refusalText = snapshot?.lastFailure?.takeIf {
                it.isNotBlank() && currentFailure?.text == RejectedImagesNotice
            }
            LaunchedEffect(sentImages, sentOutcome, sentSettled) {
                if (sentImages == null || !sentSettled || window.sessionId != sessionId) return@LaunchedEffect
                when (sentOutcome) {
                    SentImageOutcome.Answered -> sentLedger.forget(fileSlot)
                    SentImageOutcome.Rejected ->
                        window.restoreSentImages(fileSlot, sentImages, refusalText, asked = false, ledger = sentLedger)
                    SentImageOutcome.Waiting, null -> Unit
                }
            }
            // A draft typed meanwhile is never overwritten. Restoring is then the user's choice.
            if (sentImages != null && sentSettled && sentOutcome == SentImageOutcome.Rejected &&
                (composerDraft.text.isNotEmpty() || composerDraft.images.isNotEmpty() ||
                    window.chatFiles[fileSlot].isNotEmpty())
            ) {
                TextButton(
                    enabled = !composerDraft.sending && !composerDraft.uncertain,
                    onClick = {
                        window.restoreSentImages(fileSlot, sentImages, refusalText, asked = true, ledger = sentLedger)
                    },
                    modifier = Modifier.padding(horizontal = 10.dp),
                ) { Text(stringResource(R.string.chat_image_send_restore)) }
            }
            val versionsUi = VersionsUi(
                if (active && versionsLoaded) versions else emptyMap(), viewing,
                onView = { anchor, index -> viewing = if (index == null) viewing - anchor else viewing + (anchor to index) },
                onEdit = { entry, _, text -> resend(entry.id, text) },
            )
            val displayedEntries = remember(snapshot?.transcript) { dedupeUserRuns(snapshot?.transcript.orEmpty()) }
            fun currentChatVisible() = versionsUi.canSendNewMessage(displayedEntries, viewing)
            val viewingHistory = remember(displayedEntries, versionsUi.versions, viewing) { !currentChatVisible() }
            val showCurrentChat: () -> Unit = {
                viewing = emptyMap()
                transcriptJump++
            }
            val exportDocument = rememberChatTranscriptExporter()
            val exportTranscript: () -> Unit = export@{
                fun notice(message: Int) = android.widget.Toast.makeText(ctx, message, android.widget.Toast.LENGTH_LONG).show()
                val cursor = snapshot?.head
                if (!active || generation == null || cursor == null || reloading || replyRunning) {
                    notice(R.string.chat_slash_export_wait)
                    return@export
                }
                // The historical device cache isn't the authority for this peer/profile.
                if (applyViewing(displayedEntries, versionsUi).second != Int.MAX_VALUE) {
                    notice(R.string.chat_slash_export_current_version)
                    return@export
                }
                val expectedProfile = state.profile
                val expectedDevice = state.deviceNodeId
                val expectedProject = window.projectKey
                val authorized = {
                    val current = connection.state.value
                    val currentWindow = current.windows[sessionId]
                    val currentSnapshot = currentWindow?.snapshot
                    window.sessionId == sessionId && window.projectKey == expectedProject &&
                        current.online && !current.stopping && current.profile == expectedProfile &&
                        current.deviceNodeId == expectedDevice && current.generation == generation &&
                        currentWindow?.generation == generation && currentWindow?.answerReloadPending == false &&
                        currentSnapshot?.online == true && currentSnapshot.sessionId == sessionId &&
                        currentSnapshot.runningTurnId == null &&
                        currentSnapshot.head?.hasSameRewriteBoundary(cursor) == true
                }
                if (!authorized()) {
                    notice(R.string.chat_slash_export_changed)
                    return@export
                }
                when (val transcript = renderChatTranscript(
                    displayedEntries, ctx.getString(R.string.chat_slash_export_user),
                    ctx.getString(R.string.chat_slash_export_agent),
                    ctx.getString(R.string.live_chat_notice_label),
                    { count -> ctx.getString(R.string.chat_slash_export_files, count) },
                    { count -> ctx.getString(R.string.chat_slash_export_images, count) },
                    ctx.getString(R.string.uia_sessions_sent_by_assistant),
                )) {
                    is ChatTranscriptText.Ready -> {
                        if (exportDocument(transcript.text, authorized)) window.edit(fileSlot, "")
                        else notice(R.string.chat_slash_export_failed)
                    }
                    ChatTranscriptText.Empty -> notice(R.string.chat_slash_export_empty)
                    ChatTranscriptText.TooLarge -> notice(R.string.chat_slash_export_too_large)
                }
            }
            val mediaProject = window.projectKey
            val saveFile = rememberChatFileSaver(window, connection, fileSlot, generation, snapshot?.head?.generation)
            ConversationFeed(
                agentName = agentName,
                localSession = sessionId.takeIf { state.local },
                entries = displayedEntries,
                mediaScope = listOf(
                    connection, state.profile, state.deviceNodeId, generation, sessionId, mediaProject,
                    snapshot?.head?.generation,
                ),
                onSaveFile = saveFile.takeIf { active && snapshot?.head != null },
                fetchMedia = { itemId, index, media, mode ->
                    connection.sessionMediaPreview(
                        state.profile, state.deviceNodeId, generation, snapshot?.head?.generation,
                        sessionId, itemId, index, media, mode,
                    )
                },
                resolveHistoricalMedia = resolve@{ selection, beforeDurable, imageCount ->
                    val epoch = generation ?: return@resolve null
                    val stillOpen = {
                        val live = connection.state.value
                        window.sessionId == sessionId && window.projectKey == mediaProject &&
                            live.online && live.profile == state.profile && live.deviceNodeId == state.deviceNodeId &&
                            live.generation == epoch && live.windows[sessionId]?.generation == epoch
                    }
                    if (!stillOpen()) return@resolve null
                    val controller = connection.archiveAccess(sessionId) ?: return@resolve null
                    controller.resolveDisplayedArchiveMedia(selection, beforeDurable, imageCount, stillOpen)
                        ?.takeIf { stillOpen() && it.attachment.epoch == epoch }
                },
                fetchHistoricalMedia = { binding, index, mode ->
                    connection.archiveMediaPreview(binding.attachment, binding.checkpoint.checkpointId, binding.row, index, mode)
                },
                onRegenerate = if (rewindAvailable) ({ itemId -> resend(itemId, null) }) else null,
                rewritesAvailable = rewindAvailable,
                onHistoricalMedia = { selection ->
                    if (!forkPreparing) {
                        val project = window.projectKey
                        val expectedProfile = state.profile
                        forkPreparing = true
                        scope.launch {
                            try {
                                val current = connection.archiveAttachment(sessionId)
                                val controller = connection.archiveAccess(sessionId)
                                if (current == null || controller == null) {
                                    forkError(ctx.getString(R.string.chat_fork_images))
                                    return@launch
                                }
                                if (window.sessionId != sessionId || window.projectKey != project ||
                                    connection.state.value.profile != expectedProfile
                                ) return@launch
                                val sheet = OpenArchiveSheet(controller, current)
                                archiveSheet = sheet
                                val route = ArchiveForkRoute(sessionId, project, current, sheet)
                                controller.openDisplayedArchiveMedia(selection) {
                                    route.isStillOpen(window.sessionId, window.projectKey, current, archiveSheet) &&
                                        connection.state.value.generation == current.epoch
                                }
                            } finally { forkPreparing = false }
                        }
                    }
                },
                versionsUi = versionsUi,
                onFork = { rows ->
                    val head = snapshot?.head
                    val epoch = generation
                    if (!active || head == null || epoch == null || reloading || replyRunning) {
                        forkError(ctx.getString(R.string.chat_fork_loading))
                    } else if (!forkPreparing) {
                        val project = window.projectKey
                        val profile = state.profile
                        forkPreparing = true
                        scope.launch {
                            try {
                                val child = connection.forkDisplayedSession(sessionId, epoch, head, rows)
                                if (window.sessionId == sessionId && window.projectKey == project &&
                                    connection.state.value.profile == profile && connection.state.value.generation == epoch
                                ) window.select(child)
                            } catch (cancelled: CancellationException) {
                                throw cancelled
                            } catch (failure: Exception) {
                                if (window.sessionId == sessionId && connection.state.value.profile == profile) {
                                    forkError(ctx.getString(R.string.chat_fork_failed, displayedForkFailure(ctx, failure)))
                                }
                            } finally { forkPreparing = false }
                        }
                    }
                },
                onHistoricalFork = { rows ->
                    val selection = retainedDisplayedSelection(rows)
                    if (selection == null) {
                        forkError(ctx.getString(R.string.chat_fork_read_error))
                    } else if (!forkPreparing) {
                        val project = window.projectKey
                        val profile = state.profile
                        val pickedVersion = viewing
                        forkPreparing = true
                        scope.launch {
                            try {
                                val current = connection.archiveAttachment(sessionId)
                                val controller = connection.archiveAccess(sessionId)
                                val stillSelected: () -> Boolean = {
                                    window.sessionId == sessionId && window.projectKey == project &&
                                        viewing == pickedVersion && connection.state.value.profile == profile &&
                                        connection.state.value.generation == current?.epoch
                                }
                                if (current == null || controller == null) {
                                    if (window.sessionId == sessionId && viewing == pickedVersion) {
                                        forkError(ctx.getString(R.string.chat_fork_mismatch))
                                    }
                                    return@launch
                                }
                                if (!stillSelected()) return@launch
                                val child = controller.forkDisplayed(selection, null, rows, stillSelected)
                                if (!stillSelected() || connection.archiveAttachment(sessionId) != current) return@launch
                                if (child != null) {
                                    window.select(child)
                                } else if (controller.state.value.outcomeUnknown) {
                                    forkError(ctx.getString(R.string.chat_history_retained_fork_unconfirmed))
                                } else {
                                    forkError(ctx.getString(controller.state.value.notice ?: R.string.chat_fork_read_error))
                                }
                            } finally { forkPreparing = false }
                        }
                    }
                },
                liveText = snapshot?.liveText?.takeUnless { it.isEmpty() },
                liveReasoning = snapshot?.liveReasoning?.takeIf { !it.isBlank() },
                showReasoning = readShowReasoningPref(ctx),
                replyStatus = (if (stopping) R.string.follow_up_stopping else replyStatus)?.let { stringResource(it) },
                jumpToLatest = transcriptJump,
                emptyMessage = when {
                    snapshot == null && state.online -> stringResource(R.string.live_chat_opening)
                    !active -> stringResource(R.string.live_chat_waiting)
                    else -> stringResource(R.string.live_chat_empty)
                },
                modifier = Modifier.weight(1f).fillMaxWidth(),
            )
            ChatWaitNotice(
                // A compaction can wait as well, and then no reply is running.
                snapshot?.rateLimitUntilMillis?.takeIf { active && !stopping },
                Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 2.dp),
            )
            val head = snapshot?.head
            // Tippen und Bilder anhaengen gehen immer (ausser echt nur lesend); nur Senden wartet.
            val composerEnabled = access != ConversationAccess.Offline && access != ConversationAccess.ReadOnly
            // Only for the first message of a new chat, which never waits in the queue.
            val sendHead = head?.takeIf {
                access == ConversationAccess.Writable && turnId == null && !sendPending && queueReady
            }
            val sendEnabled = sendHead != null
            val queuedFirst = window.firstMessage(fileSlot)
            LaunchedEffect(fileSlot, queuedFirst, sendEnabled, generation) {
                if (queuedFirst != null && generation != null && sendHead != null && currentChatVisible()) {
                    window.takeFirstMessage(fileSlot) ?: return@LaunchedEffect
                    window.submit(connection, fileSlot, generation, sendHead)
                }
            }
            val imagesSupported by produceState(false, state.online, state.generation) {
                value = state.online && connection.supportsImages()
            }
            val draft = window.draft(fileSlot)
            // A running reply does not block: the message then waits in the queue.
            val canSendNow = head != null && access == ConversationAccess.Writable && queueReady &&
                queuedFirst == null && !draft.sending
            val libraryProfile = state.profile
            val lifecycle = LocalLifecycleOwner.current.lifecycle
            var foreground by remember(lifecycle) { mutableStateOf(lifecycle.currentState == Lifecycle.State.RESUMED) }
            var cloudLibraryItem by remember(connection, sessionId, libraryProfile, generation) {
                mutableStateOf<CloudChatLibraryItem?>(null)
            }
            var cloudLibraryPicker by remember(connection, sessionId, libraryProfile, generation) {
                mutableStateOf<ScopedCloudChatLibraryTarget?>(null)
            }
            var resolvingLibrarySend by remember(connection, sessionId, libraryProfile, generation) { mutableStateOf(false) }
            DisposableEffect(lifecycle, connection, sessionId, libraryProfile, generation) {
                val observer = LifecycleEventObserver { _, _ ->
                    foreground = lifecycle.currentState == Lifecycle.State.RESUMED
                    if (!foreground) {
                        cloudLibraryItem = null
                        cloudLibraryPicker = null
                    }
                }
                lifecycle.addObserver(observer)
                onDispose { lifecycle.removeObserver(observer) }
            }
            val libraryTarget by produceState<ScopedCloudChatLibraryTarget?>(
                null, connection, libraryProfile, generation, sessionId, active, imagesSupported, foreground, state.local,
            ) {
                value = null
                if (foreground && !state.local && active && imagesSupported &&
                    libraryProfile != null && generation != null
                ) {
                    value = try {
                        connection.cloudLibraryScope()?.let {
                            CloudLibraryChatTarget(libraryProfile, it, generation, sessionId)
                        }
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: Exception) {
                        null
                    }
                }
            }

            fun libraryTargetCurrent(target: ScopedCloudChatLibraryTarget, checkedScope: MobileCloudLibraryScope?): Boolean {
                val actual = connection.state.value
                val viewNow = actual.windows[sessionId]
                val liveSnapshot = viewNow?.snapshot
                return target.permits(
                    actual.profile, checkedScope, actual.generation, window.sessionId, actual.local,
                    actual.online && !actual.stopping && viewNow?.generation == target.generation &&
                        liveSnapshot?.online == true && liveSnapshot.canSubmit,
                    lifecycle.currentState == Lifecycle.State.RESUMED,
                )
            }

            // This selector never downloads bytes. The draft keeps only one
            // scope-fenced selection, resolved on the existing manual Send.
            val cloudLibraryReady = libraryTarget?.takeIf { libraryTargetCurrent(it, it.scope) }
            val pickCloudLibrary: (() -> Unit)? = cloudLibraryReady?.takeIf {
                !resolvingLibrarySend && !draft.sending && !draft.uncertain &&
                    queuedFirst == null && draft.rewindBefore == null
            }?.let { target ->
                {
                    val latest = window.draft(fileSlot)
                    if (libraryTargetCurrent(target, target.scope) && !resolvingLibrarySend &&
                        !latest.sending && !latest.uncertain && latest.rewindBefore == null &&
                        window.firstMessage(fileSlot) == null
                    ) cloudLibraryPicker = target
                }
            }
            val attachmentProject = window.projectKey
            val attachmentIdentity = remember(connection, state.profile, state.deviceNodeId, state.local,
                sessionId, generation, attachmentProject) { Any() }
            val galleryCurrent: () -> Boolean = {
                val latest = connection.state.value
                val currentWindow = latest.windows[sessionId]
                val currentSnapshot = currentWindow?.snapshot
                val currentDraft = window.draft(fileSlot)
                generation != null && window.sessionId == sessionId && window.projectKey == attachmentProject &&
                    latest.profile == state.profile && latest.deviceNodeId == state.deviceNodeId &&
                    latest.local == state.local && latest.online && !latest.stopping &&
                    latest.generation == generation && currentWindow?.generation == generation &&
                    currentSnapshot?.online == true && currentSnapshot.canSubmit &&
                    !currentDraft.sending && !currentDraft.uncertain
            }
            val choosing = cloudLibraryPicker
            if (choosing != null && choosing == cloudLibraryReady) {
                CloudLibraryChatPicker(
                    connection, choosing,
                    onPick = { selected ->
                        if (libraryTargetCurrent(selected.target, choosing.scope)) cloudLibraryItem = selected
                        cloudLibraryPicker = null
                    },
                    onClose = { cloudLibraryPicker = null },
                )
            }
            val selectedCloudImage = cloudLibraryItem
            if (selectedCloudImage != null) {
                Row(Modifier.padding(horizontal = 14.dp), verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        stringResource(
                            if (resolvingLibrarySend) R.string.chat_attachment_library_loading
                            else R.string.chat_attachment_library_selected,
                            selectedCloudImage.label,
                        ),
                        Modifier.weight(1f),
                        maxLines = 2, overflow = TextOverflow.Ellipsis,
                    )
                    TextButton(enabled = !resolvingLibrarySend, onClick = { cloudLibraryItem = null }) {
                        Text(stringResource(R.string.chat_attachment_remove))
                    }
                }
            }

            val interrupt = if (active && generation != null && turnId != null &&
                snapshotCanInterrupt && !stopping
            ) {
                val action: () -> Unit = {
                    val latest = connection.state.value
                    val latestWindow = latest.windows[sessionId]
                    val live = latestWindow?.snapshot
                    if (window.sessionId == sessionId && latest.online && !latest.stopping &&
                        latest.profile == state.profile && latest.generation == generation &&
                        latestWindow?.generation == generation && live?.online == true &&
                        live.runningTurnId == turnId && live.canInterrupt &&
                        SessionAction(sessionId, SessionActionKind.Interrupt) !in latest.pendingActions
                    ) {
                        connection.interrupt(sessionId, generation, turnId)
                    }
                }
                action
            } else null
            val fileComposer = chatFileComposer(window, connection, state, fileSlot) {
                galleryCurrent() && !resolvingLibrarySend
            }

            val hasImages = draft.images.isNotEmpty() || selectedCloudImage != null
            val catalogLoaded = state.manage.modelCatalogFor(sessionId) != null
            LaunchedEffect(sessionId, generation, hasImages, catalogLoaded) {
                if (!state.local && generation != null && hasImages && !catalogLoaded) connection.refreshCatalog(sessionId)
            }
            val imagePickers = archiveMenu.quickPickers
            // The settings sheet is a window of its own, so closing it reads the image mode again.
            val windowFocused = LocalWindowInfo.current.isWindowFocused
            val imageModelRevision = chatModelRevision(state.local && hasImages)
            val phoneImageTarget by key(
                attachmentIdentity, imageModelRevision, hasImages, sessionId, agentVersion,
                imagePickers.model.name, windowFocused,
            ) {
                produceState<ChatImageTarget?>(null) {
                    if (state.local && hasImages) {
                        withCurrentChatModelLookup(
                            revision = imageModelRevision,
                            currentRevision = { localChatModelRevision.value },
                            current = { true },
                            lookup = { readPhoneImageTarget(ctx, sessionId) },
                        ) { target -> value = target }
                    }
                }
            }
            val imageTarget = when {
                !hasImages -> null
                state.local -> phoneImageTarget
                else -> serverChatImageTarget(state.manage, sessionId, session?.model)
            }
            var imageWarning by remember(attachmentIdentity) { mutableStateOf<ChatImageTarget?>(null) }
            var imageWarningRevision by remember(attachmentIdentity) { mutableStateOf<Long?>(null) }
            var checkingImages by remember(attachmentIdentity) { mutableStateOf(false) }

            /** Decides on the state at this moment; `true` when the message must not be sent directly. */
            fun queueDraft(): Boolean {
                val now = connection.state.value
                val waiting = followUpKey?.let { connection.followUps.views.value[it] }
                val pending = now.windows[sessionId]?.snapshot?.runningTurnId != null ||
                    SessionAction(sessionId, SessionActionKind.Send) in now.pendingActions ||
                    waiting?.awaiting != null || waiting?.queue?.items?.isNotEmpty() == true
                val refusal = when (composerSend(pending, fileComposer.files.isNotEmpty(), cloudLibraryItem != null)) {
                    ComposerSend.Direct -> return false
                    ComposerSend.FilesWait -> R.string.follow_up_files_wait
                    ComposerSend.LibraryWait -> R.string.follow_up_library_wait
                    ComposerSend.Queue -> when (window.queueFollowUp(connection, fileSlot)) {
                        FollowUpAdd.NoText -> R.string.follow_up_needs_text
                        FollowUpAdd.Full -> R.string.follow_up_full
                        FollowUpAdd.Added, FollowUpAdd.NotReady -> null
                    }
                }
                if (refusal != null) window.failImage(fileSlot, ctx.getString(refusal))
                return true
            }

            fun sendDraft(at: SessionCursor) {
                if (generation != null && currentChatVisible() && !queueDraft()) {
                    val picked = cloudLibraryItem
                    if (picked == null) {
                        if (!resolvingLibrarySend) window.submit(connection, fileSlot, generation, at)
                    } else if (!resolvingLibrarySend && picked.target == cloudLibraryReady &&
                        libraryTargetCurrent(picked.target, picked.target.scope)
                    ) {
                        val originalDraft = window.draft(fileSlot)
                        val originalFiles = fileComposer.files
                        resolvingLibrarySend = true
                        scope.launch {
                            try {
                                val freshScope = connection.cloudLibraryScope()
                                if (!libraryTargetCurrent(picked.target, freshScope)) return@launch
                                val payload = connection.cloudLibrary(
                                    picked.target.scope,
                                    MobileCloudLibraryCommand.Preview(picked.revision, picked.assetId),
                                ) as? MobileCloudLibraryReply.Preview
                                    ?: error("Wrong Cloud Library reply")
                                try {
                                    currentCoroutineContext().ensureActive()
                                    val finalScope = connection.cloudLibraryScope()
                                    val current = connection.state.value.windows[sessionId]?.snapshot?.head
                                    if (!currentChatVisible() || fileComposer.files != originalFiles ||
                                        payload.assetId != picked.assetId ||
                                        !libraryTargetCurrent(picked.target, finalScope) ||
                                        !sameCloudLibrarySend(picked, cloudLibraryItem, originalDraft, window.draft(fileSlot), at, current) ||
                                        !window.submitCloudLibraryImage(connection, picked.target, finalScope, originalDraft, at, payload.jpeg)
                                    ) {
                                        if (libraryTargetCurrent(picked.target, finalScope)) {
                                            window.failImage(fileSlot, ctx.getString(R.string.live_chat_changed))
                                        }
                                        return@launch
                                    }
                                    cloudLibraryItem = null
                                } finally { payload.jpeg.fill(0) }
                            } catch (cancelled: CancellationException) {
                                throw cancelled
                            } catch (_: Exception) {
                                if (libraryTargetCurrent(picked.target, picked.target.scope)) {
                                    cloudLibraryItem = null
                                    window.failImage(fileSlot, ctx.getString(R.string.live_chat_image_changed))
                                }
                            } finally { resolvingLibrarySend = false }
                        }
                    }
                }
            }

            // Look at the model again at the moment of sending, before anything leaves the phone.
            fun requestSend() {
                val at = head ?: return
                if (checkingImages) return
                val current = window.draft(fileSlot)
                if (current.images.isEmpty() && cloudLibraryItem == null) {
                    sendDraft(at)
                } else if (!state.local) {
                    val target = serverChatImageTarget(connection.state.value.manage, sessionId, session?.model)
                    if (target.refusesImages) {
                        imageWarningRevision = null
                        imageWarning = target
                    } else sendDraft(at)
                } else {
                    val currentFiles = window.chatFiles[fileSlot]
                    val revision = localChatModelRevision.value
                    checkingImages = true
                    scope.launch {
                        try {
                            val handled = withCurrentChatModelLookup(
                                revision = revision,
                                currentRevision = { localChatModelRevision.value },
                                current = {
                                    window.draft(fileSlot) == current && window.chatFiles[fileSlot] == currentFiles &&
                                        galleryCurrent()
                                },
                                lookup = { readPhoneImageTarget(ctx, sessionId) },
                            ) { target ->
                                // Keep the head of the tap: a chat that moved on is still refused as stale.
                                if (target.refusesImages) {
                                    imageWarningRevision = revision
                                    imageWarning = target
                                } else sendDraft(at)
                                true
                            }
                            if (handled == null && galleryCurrent() && localChatModelRevision.value != revision) {
                                window.failImage(fileSlot, ctx.getString(R.string.live_chat_changed))
                            }
                        } finally { checkingImages = false }
                    }
                }
            }
            imageWarning?.let { target ->
                val openSettings = imagePickers.openSettings
                ChatImageWarningDialog(
                    target,
                    onChooseModel = if (imagePickers.model.enabled) ({
                        imageWarning = null
                        imagePickers.openModel()
                    }) else null,
                    onOpenSettings = if (openSettings != null) ({
                        imageWarning = null
                        openSettings()
                    }) else null,
                    onSendAnyway = if (target.canSendAnyway) ({
                        imageWarning = null
                        if (head != null && canSendNow && !viewingHistory && currentChatVisible()) {
                            val changed = if (state.local) {
                                imageWarningRevision != localChatModelRevision.value
                            } else {
                                serverChatImageTarget(connection.state.value.manage, sessionId, session?.model) != target
                            }
                            if (changed) requestSend() else sendDraft(head)
                        }
                    }) else null,
                    onCancel = { imageWarning = null },
                )
            }
            if (followUp != null && (followUp.queue.items.isNotEmpty() || followUp.notice != null)) {
                FollowUpList(
                    view = followUp,
                    active = active,
                    onEdit = { id, text -> connection.followUps.edit(fileSlot, id, text) },
                    onRemove = { connection.followUps.remove(fileSlot, it) },
                    onCheck = { connection.followUps.recheck(fileSlot, it) },
                    onContinue = {
                        // The next answer would hide the refusal, so the refused message comes back first.
                        val refused = sentImages?.takeIf { sentOutcome == SentImageOutcome.Rejected }
                        if (refused == null || window.restoreSentImages(
                                fileSlot, refused, refusalText, asked = true, ledger = sentLedger,
                            )
                        ) connection.followUps.resume(fileSlot)
                    },
                    onDismiss = { connection.followUps.dismissNotice(fileSlot) },
                )
            }
            PromptComposer(
                files = fileComposer,
                draft = draft,
                onReload = if (canReloadAnswer) ::reloadCurrentAnswer else null,
                beforeInput = { toolsOpen ->
                    if (toolsOpen && showQuickPickers) ChatQuickPickerRow(archiveMenu.quickPickers, state.local)
                    if (viewingHistory && !draft.uncertain) {
                        TextButton(onClick = showCurrentChat) {
                            Text(stringResource(R.string.chat_history_return_current))
                        }
                    }
                    if (state.local && !viewingHistory) {
                        LocalSessionMemory(sessionId, onWithheld = { window.deviceMemory.clear(fileSlot) }) {
                            DeviceMemoryComposerBar(
                                window.deviceMemory, fileSlot, DeviceMemoryTarget.Session(sessionId),
                                enabled = composerEnabled && !draft.sending && !draft.uncertain,
                                showPicker = toolsOpen,
                                refresh = listOf(generation, turnId, agentVersion, imagePickers.model.name),
                            )
                        }
                    }
                    if (imageTarget != null) ChatImageTargetLine(imageTarget)
                    val uploading = draft.attempt?.id?.takeIf { draft.sending && draft.images.isNotEmpty() }
                        ?: followUp?.queue?.items
                            ?.firstOrNull { it.state == FollowUpState.Sending && it.images.isNotEmpty() }?.id
                    ChatImageUploadProgress(uploading) {
                        connection.promptImageProgress(it)
                    }
                },
                showStop = active && turnId != null,
                stopping = stopping,
                onInterrupt = interrupt,
                onAttachImage = if (imagesSupported) ({ image ->
                    if (galleryCurrent()) window.attachImage(fileSlot, image) else DraftImageAdd.Refused
                }) else null,
                attachmentIdentity = attachmentIdentity,
                galleryOwnerCurrent = galleryCurrent,
                onChooseCloudLibrary = pickCloudLibrary,
                onDetachImage = { index -> window.detachImage(fileSlot, index) },
                onImageError = { message -> window.failImage(fileSlot, message) },
                enabled = composerEnabled,
                canSend = canSendNow && !viewingHistory && !resolvingLibrarySend && !checkingImages &&
                    (selectedCloudImage == null || selectedCloudImage.target == cloudLibraryReady),
                busy = draft.sending || resolvingLibrarySend || checkingImages,
                hasDeferredAttachment = selectedCloudImage != null,
                onEdit = { window.edit(fileSlot, it) },
                onReview = showCurrentChat,
                onDiscard = { window.discardUncertainDraft(fileSlot) },
                onSend = ::requestSend,
                hint = stringResource(composerHint(access, turnId != null)),
                onCommands = when {
                    !manageOn -> null
                    state.local && active -> ({ managedRead = ComposerManagedRequest("/") })
                    state.local -> null
                    else -> ({ commandsOpen = true })
                },
                onExportTranscript = exportTranscript,
                onManagedSlash = if (active && generation != null) ({ text ->
                    managedRead = ComposerManagedRequest(text)
                }) else null,
            )
        }
    }
}

/** A complete retained revision, not a synthetic per-message alternate/current session. */
@Composable
private fun VerifiedRetainedTimelinePane(
    timeline: RetainedTimeline,
    busy: Boolean,
    onBackToCurrent: () -> Unit,
    onOpenArchive: () -> Unit,
    fetchMedia: suspend (ArchiveRowLocator, UInt, uniffi.harw_mobile_ffi.MobileMediaPreviewMode) ->
        uniffi.harw_mobile_ffi.MobileMediaPreview,
    onFork: (ArchiveRowLocator) -> Unit,
    modifier: Modifier = Modifier,
) {
    Column(modifier) {
        Row(Modifier.fillMaxWidth().padding(horizontal = pageInset), verticalAlignment = Alignment.CenterVertically) {
            Text(stringResource(R.string.chat_history_retained_readonly), Modifier.weight(1f),
                style = MaterialTheme.typography.labelMedium)
            IconButton(onClick = onBackToCurrent) {
                Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, stringResource(R.string.chat_history_return_current))
            }
        }
        if (!timeline.complete) {
            Text(stringResource(R.string.chat_history_partial_readonly),
                Modifier.padding(horizontal = pageInset), style = MaterialTheme.typography.bodySmall)
            TextButton(onClick = onOpenArchive, modifier = Modifier.padding(horizontal = 7.dp)) {
                Text(stringResource(R.string.chat_history_open_paged_archive))
            }
        }
        LazyColumn(
            modifier = Modifier.weight(1f).fillMaxWidth(),
            contentPadding = PaddingValues(horizontal = pageInset, vertical = 10.dp),
            verticalArrangement = Arrangement.spacedBy(9.dp),
        ) {
            items(timeline.rows, key = { it.locator.itemId }) { row ->
                val user = row.role == ArchiveRowRole.USER
                val imageCount = row.imageCount.coerceAtMost(Int.MAX_VALUE.toUInt()).toInt()
                val rowText = row.textParts.joinToString("\n")
                MessageBlock(
                    label = if (user) userMessageLabel(rowText, stringResource(R.string.chat_slash_export_user))
                    else stringResource(R.string.chat_slash_export_agent),
                    text = if (user) userMessageText(rowText) else rowText,
                    kind = if (user) TranscriptKind.USER else TranscriptKind.ASSISTANT,
                    imageCount = imageCount,
                    mediaStrip = {
                        SessionMediaPreviewStrip(
                            scope = Triple(timeline.attachment, timeline.checkpoint, row.locator),
                            retainedCount = imageCount,
                            legacyCount = 0,
                            fetch = { index, mode -> fetchMedia(row.locator, index, mode) },
                        )
                    },
                    onFork = if (busy || !timeline.complete) null else ({ onFork(row.locator) }),
                )
            }
        }
    }
}

private val ReplyRunningSessionStates = setOf(
    MobileSessionState.QUEUED, MobileSessionState.RUNNING,
    MobileSessionState.WAITING_FOR_APPROVAL, MobileSessionState.WAITING_FOR_CHILD,
)

internal fun latestReplyError(transcript: List<TranscriptEntry>): TranscriptEntry? =
    transcript.asReversed().takeWhile { it.kind != TranscriptKind.USER }
        .firstOrNull { it.kind == TranscriptKind.ERROR }

/** These transcript notices contain only fixed categories. Never match fragments of provider text. */
internal fun localFailureLabel(notice: String?, liveDiagnostic: String?): Int? = when (notice) {
    "The model returned no visible answer." -> R.string.chat_model_empty
    "The provider rejected the credentials for this request." -> R.string.chat_model_credentials
    "The provider reported that the quota is exhausted." -> R.string.chat_model_quota
    "The provider temporarily limited requests." -> R.string.chat_model_limited
    "The model request timed out." -> R.string.chat_model_timeout
    "The model request failed before a complete reply was available." ->
        if (liveDiagnostic.isNullOrBlank()) R.string.chat_model_failure else null
    else -> imageFailureLabel(notice, liveDiagnostic)
}

internal fun conversationReplyRunning(turnId: String?, summary: MobileSessionState?, failedLocally: Boolean): Boolean =
    turnId != null || !failedLocally && summary?.let(ReplyRunningSessionStates::contains) == true

internal fun isAnswerReplayPending(detail: String?): Boolean = detail == null || detail in setOf(
    "Attaching to session", "Reconnecting to the session stream", "Catching up with the server",
    "Synchronizing the session transcript", ApprovalReplayReloadingNotice,
)

/** Only report observable turn/transport status; never infer or copy reasoning text. */
internal fun chatReplyStatus(
    attached: Boolean,
    running: Boolean,
    hasReplyText: Boolean,
    reloading: Boolean,
    approval: Boolean,
): Int? = when {
    reloading -> R.string.live_chat_reloading
    !running -> null
    !attached -> R.string.live_chat_sync
    approval -> R.string.live_chat_pending
    hasReplyText -> R.string.live_chat_streaming
    else -> R.string.live_chat_generating
}

internal fun isIncompleteResponseNotice(text: String): Boolean =
    text.startsWith("Antwort unvollständig:") || text.equals("model output was truncated", ignoreCase = true)

/** Only a durable stop immediately after this answer can mark it as incomplete. */
internal fun incompleteReplyLabel(entries: List<TranscriptEntry>, index: Int): Int? {
    if (entries.getOrNull(index)?.kind != TranscriptKind.ASSISTANT) return null
    val next = entries.getOrNull(index + 1) ?: return null
    return if (next.kind == TranscriptKind.ERROR && isIncompleteResponseNotice(next.text)) {
        R.string.chat_reply_incomplete
    } else null
}

// Both LiveRing and mobile projection keep the last 1 MiB on a UTF-8 boundary.
// A snapshot cannot distinguish exactly-full text from a clipped tail. Explain
// the window without claiming that the provider stopped or the answer was cut.
internal fun liveReplyPreviewLabel(text: String): Int? {
    val shortestTail = 1024 * 1024 - 3
    if (text.length < (shortestTail + 2) / 3) return null
    var bytes = text.length
    if (bytes >= shortestTail) return R.string.chat_reply_live_window
    for (unit in text) {
        bytes += when {
            unit.code < 0x80 -> 0
            unit.code < 0x800 || unit.isSurrogate() -> 1
            else -> 2
        }
        if (bytes >= shortestTail) return R.string.chat_reply_live_window
    }
    return null
}

private fun isInterruptedResponseNotice(text: String): Boolean =
    text.startsWith("Antwort unvollständig: Der Antwortstream endete vor der Abschlussmeldung") ||
        text.startsWith("Antwort unvollständig: Die Übertragung der Anbieterantwort wurde unterbrochen")

@Composable
private fun ChatErrorNotice(
    ledger: ChatNoticeLedger,
    key: Any,
    message: String,
    onRetry: (() -> Unit)? = null,
    persistent: Boolean = false,
    onChooseModel: (() -> Unit)? = null,
) {
    LaunchedEffect(ledger, key, persistent) {
        ledger.show(key, persistent)?.let { deadline ->
            delay((deadline - SystemClock.elapsedRealtime()).coerceAtLeast(0))
            ledger.dismiss(key)
        }
    }
    if (ledger.isDismissed(key)) return
    Row(
        Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 2.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        StatusMessage(message, Modifier.weight(1f), error = true)
        if (onRetry != null) {
            TextButton(onClick = onRetry) {
                Text(stringResource(R.string.chat_reply_retry))
            }
        }
        IconButton(onClick = { ledger.dismiss(key) }) {
            Icon(Icons.Outlined.Close, contentDescription = stringResource(R.string.live_chat_error_close), Modifier.size(18.dp))
        }
    }
    if (onChooseModel != null) {
        TextButton(onClick = onChooseModel, modifier = Modifier.padding(horizontal = 10.dp)) {
            Text(stringResource(R.string.chat_reply_choose_model))
        }
    }
}

@Composable
private fun ConversationFeed(
    agentName: String,
    entries: List<TranscriptEntry>,
    mediaScope: Any,
    onSaveFile: ((ChatFileDownload) -> Unit)?,
    fetchMedia: suspend (String, UInt, String, uniffi.harw_mobile_ffi.MobileMediaPreviewMode) ->
        uniffi.harw_mobile_ffi.MobileMediaPreview,
    resolveHistoricalMedia: suspend (HistoricalForkSelection, ULong, Int) -> VerifiedHistoricalMedia?,
    fetchHistoricalMedia: suspend (VerifiedHistoricalMedia, UInt, uniffi.harw_mobile_ffi.MobileMediaPreviewMode) ->
        uniffi.harw_mobile_ffi.MobileMediaPreview,
    onRegenerate: ((String) -> Unit)? = null,
    rewritesAvailable: Boolean = false,
    onHistoricalMedia: ((HistoricalForkSelection) -> Unit)? = null,
    onFork: ((List<TranscriptEntry>) -> Unit)? = null,
    onHistoricalFork: ((List<TranscriptEntry>) -> Unit)? = null,
    versionsUi: VersionsUi? = null,
    localSession: String? = null,
    liveText: String?,
    liveReasoning: String?,
    showReasoning: Boolean,
    replyStatus: String?,
    jumpToLatest: Int,
    emptyMessage: String,
    modifier: Modifier,
) {
    // A reversed list keeps the latest line at the bottom during bursty token updates.
    val viewed = remember(entries, versionsUi?.versions, versionsUi?.viewing) {
        if (versionsUi == null) entries to Int.MAX_VALUE else applyViewing(entries, versionsUi)
    }
    val shown = viewed.first
    val readOnlyFrom = viewed.second
    val currentVariant = readOnlyFrom == Int.MAX_VALUE
    val retainedBefore = if (currentVariant || versionsUi == null) null else {
        val anchor = ChatVersions.anchorOf(entries, readOnlyFrom)
        versionsUi.viewing[anchor]?.let { versionsUi.versions[anchor]?.getOrNull(it)?.beforeDurable }
    }
    val ambiguousIds = remember(shown) {
        shown.groupingBy { it.id }.eachCount().filterValues { it > 1 }.keys
    }
    val visibleReasoning = liveReasoning.takeIf { currentVariant && showReasoning }
    val visibleReply = liveText.takeIf { currentVariant }
    val visibleStatus = replyStatus.takeIf { currentVariant }
    if (shown.none { it.kind != TranscriptKind.ERROR && (showReasoning || it.kind != TranscriptKind.REASONING) } &&
        visibleReply == null && visibleStatus == null && visibleReasoning == null
    ) {
        Box(modifier, contentAlignment = Alignment.Center) { DirectoryEmpty(emptyMessage) }
        return
    }
    val reversed = remember(shown, showReasoning) {
        // Keep the original indices for version boundaries and fork locators;
        // the render-only projection never replaces the source list.
        shown.withIndex().filter { (_, entry) ->
            entry.kind != TranscriptKind.ERROR && (showReasoning || entry.kind != TranscriptKind.REASONING)
        }.asReversed()
    }
    val listState = rememberLazyListState()
    var followLatest by rememberSaveable { mutableStateOf(true) }
    LaunchedEffect(listState) {
        snapshotFlow { listState.isScrollInProgress to listState.canScrollBackward }.collect { (scrolling, awayFromLatest) ->
            if (scrolling || !awayFromLatest) followLatest = !awayFromLatest
        }
    }
    LaunchedEffect(visibleReply != null, visibleReasoning != null, visibleStatus != null, shown.lastOrNull()?.id) {
        if (followLatest) listState.requestScrollToItem(0)
    }
    LaunchedEffect(jumpToLatest) {
        if (jumpToLatest > 0) {
            followLatest = true
            listState.requestScrollToItem(0)
        }
    }
    LazyColumn(
        modifier, state = listState, reverseLayout = true,
        contentPadding = pageListPadding(bottom = 8.dp),
        verticalArrangement = Arrangement.spacedBy(14.dp),
    ) {
        if (visibleReply != null) {
            item(key = "live-reply") {
                val preview = remember(visibleReply) { liveReplyPreviewLabel(visibleReply) }
                MessageBlock(stringResource(R.string.chat_fork_stream, agentName), visibleReply, TranscriptKind.ASSISTANT, replyLabel = preview)
            }
        }
        if (visibleStatus != null) {
            item(key = "live-reply-status") { InlineReplyMetadata(visibleStatus) }
        }
        if (visibleReasoning != null) {
            item(key = "live-reasoning") { InlineReasoning(visibleReasoning, live = true) }
        }
        items(reversed, key = { row ->
            if (row.value.id in ambiguousIds) "ambiguous-entry-${row.index}" else "entry-${row.value.id}"
        }) { (index, entry) ->
            if (entry.kind == TranscriptKind.REASONING) {
                InlineReasoning(entry.text, live = false)
                return@items
            }
            val label = when (entry.kind) {
                TranscriptKind.USER -> userMessageLabel(
                    entry.userTextAndImageCount().first, stringResource(R.string.personal_uia_history_you),
                )
                TranscriptKind.ASSISTANT -> agentName
                TranscriptKind.TOOL -> entry.toolState?.let { stringResource(R.string.live_chat_tool) + " · " + stringResource(it.toolLabel()) }
                    ?: stringResource(R.string.live_chat_tool)
                TranscriptKind.ERROR -> stringResource(R.string.live_chat_error_label)
                TranscriptKind.REASONING -> stringResource(R.string.live_chat_reasoning_label)
                TranscriptKind.NOTICE -> stringResource(R.string.live_chat_notice_label)
            }
            val exactRow = entry.id.isNotBlank() && entry.id !in ambiguousIds
            // Only a complete message of the current version. A local chat saves on this device only.
            val localAction: (@Composable () -> Unit)? = if (localSession != null && exactRow && index < readOnlyFrom &&
                (entry.kind == TranscriptKind.USER ||
                    entry.kind == TranscriptKind.ASSISTANT && incompleteReplyLabel(shown, index) == null)
            ) {
                val own = if (entry.kind == TranscriptKind.USER) userMessageText(entry.userTextAndImageCount().first) else entry.text
                ({ LocalRememberAction(localSession, entry.id, own) })
            } else null
            val fork = when {
                !exactRow || entry.kind == TranscriptKind.NOTICE -> null
                index in 0 until readOnlyFrom && onFork != null -> {
                    { onFork(displayedForkPrefix(shown, index)) }
                }
                index >= readOnlyFrom && onHistoricalFork != null -> {
                    { onHistoricalFork(displayedForkPrefix(shown, index)) }
                }
                else -> null
            }
            if (entry.kind == TranscriptKind.USER) {
                val anchor = ChatVersions.anchorOf(shown, index)
                val known = versionsUi?.versions?.get(anchor).orEmpty()
                val viewingIdx = versionsUi?.viewing?.get(anchor)
                val canAct = index in 0 until readOnlyFrom
                val canRewrite = exactRow && canAct && rewritesAvailable && isDurableRewriteItemId(entry.id)
                val nav = if (known.isEmpty() || versionsUi == null || !exactRow) null else {
                    val current = (viewingIdx ?: known.size) + 1
                    VersionNav(
                        current = current,
                        total = known.size + 1,
                        onPrev = if (current > 1) ({ versionsUi.onView(anchor, current - 2) }) else null,
                        onNext = if (current < known.size + 1) ({ versionsUi.onView(anchor, if (current >= known.size) null else current) }) else null,
                    )
                }
                val (shownText, count) = entry.userTextAndImageCount()
                val forkSelection = selectedForkRow(shown, index, readOnlyFrom).takeIf { exactRow }
                MessageBlock(
                    label, if (entry.kind == TranscriptKind.USER) userMessageText(shownText) else shownText, entry.kind,
                    imageCount = count,
                    fileStrip = if (entry.files.isEmpty()) null else ({
                        ChatFileLinks(entry.files, if (onSaveFile != null && canAct && exactRow && isDurableRewriteItemId(entry.id)) {
                            { ordinal, file -> onSaveFile(ChatFileDownload(entry.id, ordinal.toUInt(), file)) }
                        } else null)
                    }),
                    mediaStrip = {
                        if (canAct && exactRow) {
                            SessionMediaPreviewStrip(
                                scope = Triple(mediaScope, entry.id, entry.images),
                                retainedCount = entry.images.size,
                                legacyCount = (count - entry.images.size).coerceAtLeast(0),
                                fetch = { ordinal, mode -> fetchMedia(entry.id, ordinal, entry.images[ordinal.toInt()], mode) },
                            )
                        } else if (!canAct && forkSelection != null && retainedBefore != null && entry.images.isNotEmpty()) {
                            HistoricalSessionMediaStrip(
                                scope = listOf(mediaScope, retainedBefore, forkSelection, entry.images),
                                resolve = { resolveHistoricalMedia(forkSelection, retainedBefore, entry.images.size) },
                                fetch = fetchHistoricalMedia,
                            )
                        } else if (!canAct && forkSelection != null && onHistoricalMedia != null) {
                            TextButton(onClick = { onHistoricalMedia(forkSelection) }) {
                                Text(stringResource(R.string.live_chat_open_archive))
                            }
                        } else {
                            Text(stringResource(R.string.live_chat_unverified_image), style = MaterialTheme.typography.labelSmall)
                        }
                    },
                    onRegenerate = if (canRewrite) onRegenerate?.let { cb -> { cb(entry.id) } } else null,
                    onFork = fork,
                    onEdit = if (canRewrite && versionsUi != null) ({ newText -> versionsUi.onEdit(entry, anchor, newText) }) else null,
                    nav = nav,
                    oldVersion = viewingIdx != null && index >= 0 && !canAct,
                    footer = localAction,
                )
                return@items
            }
            MessageBlock(
                label, entry.text, entry.kind,
                onFork = fork.takeIf { entry.kind == TranscriptKind.ASSISTANT },
                replyLabel = incompleteReplyLabel(shown, index),
                footer = localAction,
            )
        }
    }
}

/** Capture all shown conversational rows through the click, without truncation, search or reread. */
internal fun displayedForkPrefix(displayed: List<TranscriptEntry>, index: Int): List<TranscriptEntry> {
    if (index !in displayed.indices) return emptyList()
    return displayed.subList(0, index + 1).filter {
        it.kind == TranscriptKind.USER || it.kind == TranscriptKind.ASSISTANT
    }.map { it.copy(images = it.images.toList()) }
}

/** Show only the provider-facing display text, never treat it as Markdown or a command. */
@Composable
private fun InlineReasoning(text: String, live: Boolean) {
    val preview = if (live && text.length > 1_200) "…" + text.takeLast(1_200) else text
    SelectionContainer {
        Text(
            preview, Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 4.dp),
            style = MaterialTheme.typography.bodySmall,
            fontStyle = FontStyle.Italic,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

@Composable
private fun InlineReplyMetadata(text: String) {
    Text(
        text, Modifier.fillMaxWidth().padding(horizontal = 8.dp, vertical = 2.dp),
        style = MaterialTheme.typography.labelMedium,
        color = MaterialTheme.colorScheme.onSurfaceVariant,
    )
}

@Composable
internal fun MessageBlock(
    label: String,
    text: String,
    kind: TranscriptKind,
    imageCount: Int = 0,
    mediaStrip: (@Composable () -> Unit)? = null,
    fileStrip: (@Composable () -> Unit)? = null,
    onRegenerate: (() -> Unit)? = null,
    onFork: (() -> Unit)? = null,
    onEdit: ((String) -> Unit)? = null,
    nav: VersionNav? = null,
    oldVersion: Boolean = false,
    replyLabel: Int? = null,
    footer: (@Composable () -> Unit)? = null,
) {
    val colors = MaterialTheme.colorScheme
    val user = kind == TranscriptKind.USER
    val assistant = kind == TranscriptKind.ASSISTANT
    if (!user && !assistant) {
        Surface(
            Modifier.fillMaxWidth(), shape = RoundedCornerShape(14.dp),
            color = if (kind == TranscriptKind.ERROR) colors.errorContainer else colors.surfaceContainer,
            contentColor = if (kind == TranscriptKind.ERROR) colors.onErrorContainer else colors.onSurfaceVariant,
        ) {
            Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                Text(label, style = MaterialTheme.typography.labelMedium, fontWeight = FontWeight.SemiBold)
                SelectionContainer {
                    Text(
                        text, style = MaterialTheme.typography.bodyMedium,
                        fontFamily = if (kind == TranscriptKind.TOOL) FontFamily.Monospace else null,
                    )
                }
            }
        }
        return
    }

    var editing by remember(text) { mutableStateOf(false) }
    var draftText by remember(text) { mutableStateOf(text) }
    val canFork = onFork != null
    val canRegenerate = onRegenerate != null
    val canEdit = onEdit != null
    var showActions by remember(text, oldVersion, canFork, canRegenerate, canEdit) { mutableStateOf(false) }
    val canOpenActions = !editing && (canFork || canRegenerate || canEdit)
    val actionsLabel = stringResource(R.string.conversation_message_actions)
    val actionModifier = if (canOpenActions) {
        Modifier.semantics {
            customActions = listOf(CustomAccessibilityAction(actionsLabel) {
                showActions = true
                true
            })
        }.pointerInput(text, oldVersion, canFork, canRegenerate, canEdit) {
            awaitEachGesture {
                val down = awaitFirstDown()
                // A tap still belongs to the text, link or attachment beneath it.
                val held = awaitLongPressOrCancellation(down.id) ?: return@awaitEachGesture
                held.consume()
                showActions = true
            }
        }
    } else Modifier
    Column(Modifier.fillMaxWidth()) {
        ChatTurn(user, label, actionModifier) {
            if (imageCount > 0) mediaStrip?.invoke()
            fileStrip?.invoke()
            if (text.isNotBlank() || (fileStrip == null && imageCount == 0)) SelectionContainer {
                if (rendersMarkdown(kind)) MarkdownText(text = text, modifier = Modifier.fillMaxWidth())
                else Text(text, style = MaterialTheme.typography.bodyLarge)
            }
            if (replyLabel != null) Text(stringResource(replyLabel), style = MaterialTheme.typography.labelMedium)
            if (oldVersion) Text(stringResource(R.string.live_chat_version_readonly), style = MaterialTheme.typography.labelSmall)
        }
        // Keep a pending edit through a temporary loss of rewrite permission.
        if (editing && onEdit == null) {
            Text(stringResource(R.string.follow_up_rewrite_wait), style = MaterialTheme.typography.labelSmall)
        }
        if (editing && onEdit != null) {
            ChatInput(
                draftText, { draftText = it }, stringResource(R.string.live_chat_edit),
                modifier = Modifier.padding(top = 8.dp), maxLines = 6,
                leading = { IconButton(onClick = { editing = false; draftText = text }) {
                    Icon(Icons.Outlined.Close, stringResource(R.string.common_cancel))
                } },
            ) {
                FilledIconButton(
                    enabled = draftText.isNotBlank(),
                    onClick = { editing = false; onEdit(draftText.trim()) },
                ) { Icon(Icons.AutoMirrored.Outlined.Send, stringResource(R.string.personal_uia_submit_send)) }
            }
        } else if (footer != null || nav != null) {
            androidx.compose.runtime.CompositionLocalProvider(
                androidx.compose.material3.LocalContentColor provides colors.onSurfaceVariant,
            ) {
                FlowRow(
                    Modifier.fillMaxWidth(), itemVerticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = if (user) Arrangement.End else Arrangement.Start,
                ) {
                    if (nav != null) Row(verticalAlignment = Alignment.CenterVertically) {
                        IconButton(onClick = { nav.onPrev?.invoke() }, enabled = nav.onPrev != null) {
                            Icon(Icons.AutoMirrored.Outlined.KeyboardArrowLeft, stringResource(R.string.live_chat_older), Modifier.size(20.dp))
                        }
                        Text("${nav.current}/${nav.total}", style = MaterialTheme.typography.labelMedium)
                        IconButton(onClick = { nav.onNext?.invoke() }, enabled = nav.onNext != null) {
                            Icon(Icons.AutoMirrored.Outlined.KeyboardArrowRight, stringResource(R.string.live_chat_newer), Modifier.size(20.dp))
                        }
                    }
                    footer?.invoke()
                }
            }
        }
    }
    if (showActions && canOpenActions) {
        ConversationMessageActions(
            onDismiss = { showActions = false },
            onFork = onFork,
            onRegenerate = onRegenerate,
            onEdit = if (canEdit) ({ editing = true }) else null,
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ConversationMessageActions(
    onDismiss: () -> Unit,
    onFork: (() -> Unit)?,
    onRegenerate: (() -> Unit)?,
    onEdit: (() -> Unit)?,
) {
    ModalBottomSheet(onDismissRequest = onDismiss) {
        HarwDialogGestureBar()
        Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(bottom = 16.dp)) {
            Text(
                stringResource(R.string.conversation_message_actions),
                Modifier.padding(horizontal = pageInset, vertical = 6.dp),
                style = MaterialTheme.typography.titleMedium,
            )
            if (onFork != null) ChatChoice(Icons.Outlined.CallSplit, stringResource(R.string.live_chat_fork)) {
                onDismiss()
                onFork()
            }
            if (onRegenerate != null) ChatChoice(Icons.Outlined.Refresh, stringResource(R.string.live_chat_regenerate)) {
                onDismiss()
                onRegenerate()
            }
            if (onEdit != null) ChatChoice(Icons.Outlined.Edit, stringResource(R.string.live_chat_edit)) {
                onDismiss()
                onEdit()
            }
        }
    }
}

internal data class VersionNav(val current: Int, val total: Int, val onPrev: (() -> Unit)?, val onNext: (() -> Unit)?)

/**
 * Text für den Fork: der Verlauf vor der gewählten Nachricht als Kontext, dann die Nachricht selbst.
 * Der ursprüngliche Chat bleibt unverändert; der neue Chat bekommt den Text als unversendeten Entwurf.
 */
internal fun forkText(entries: List<TranscriptEntry>, selected: TranscriptEntry, selectedText: String): String {
    val at = entries.indexOfFirst { it.id == selected.id }.let { if (it < 0) entries.size else it }
    val lines = entries.take(at).mapNotNull { entry ->
        val who = when (entry.kind) {
            TranscriptKind.USER -> "Du"
            TranscriptKind.ASSISTANT -> "Harw"
            else -> return@mapNotNull null
        }
        val (clean, _) = if (entry.kind == TranscriptKind.USER) entry.userTextAndImageCount() else entry.text to 0
        clean.trim().takeIf { it.isNotEmpty() }?.let { "$who: $it" }
    }
    var context = lines.joinToString("\n\n")
    val limit = 12_000
    if (context.length > limit) context = "…" + context.takeLast(limit)
    if (context.isEmpty()) return selectedText
    return "[Fortsetzung eines früheren Chats. Der folgende Verlauf ist nur Kontext, beantworte ihn nicht noch einmal.]\n\n" +
        context + "\n\n---\n\n" + selectedText
}

/** A gateway holder without a running turn is a lost release; terminals, jobs and unknown holders block. */
internal fun blockingHolder(holder: MobileHolder?, turnRunning: Boolean): MobileHolder? =
    holder?.takeUnless { it.kind == MobileHolderKind.GATEWAY && !turnRunning }

/** Where a tap on Send leads. Files and Library images can only be sent directly. */
internal enum class ComposerSend { Direct, Queue, FilesWait, LibraryWait }

internal fun composerSend(replyPending: Boolean, hasFiles: Boolean, hasLibraryImage: Boolean): ComposerSend = when {
    !replyPending -> ComposerSend.Direct
    hasFiles -> ComposerSend.FilesWait
    hasLibraryImage -> ComposerSend.LibraryWait
    else -> ComposerSend.Queue
}

/** Was der Nutzer in dieser Unterhaltung gerade darf. */
internal enum class ConversationAccess {
    /** Senden möglich. */
    Writable,
    /** Verbindung fehlt oder ist veraltet. */
    Offline,
    /** Ein anderer Prozess (Terminal, Job, unbekannt) hält die Session. */
    HeldElsewhere,
    /** Ein anderes Gerät lässt gerade einen Turn über das Gateway laufen. */
    RunningOnGateway,
    /** Der Server nimmt keine Eingaben an (Freigabe nur lesend, fehlende Rechte). */
    ReadOnly,
}

internal fun conversationAccess(
    active: Boolean,
    canSubmit: Boolean,
    holder: MobileHolder?,
    turnRunning: Boolean,
): ConversationAccess = when {
    !active -> ConversationAccess.Offline
    holder != null && holder.kind != MobileHolderKind.GATEWAY -> ConversationAccess.HeldElsewhere
    !canSubmit -> ConversationAccess.ReadOnly
    // Eigener Turn läuft: Halter ist das Gateway, Senden bleibt dem Host überlassen (BUSY).
    holder != null && !turnRunning -> ConversationAccess.RunningOnGateway
    else -> ConversationAccess.Writable
}

internal fun composerHint(access: ConversationAccess, turnRunning: Boolean = false): Int = when (access) {
    ConversationAccess.Writable -> if (turnRunning) R.string.live_chat_after_reply else R.string.live_chat_compose
    ConversationAccess.Offline -> R.string.live_chat_offline
    ConversationAccess.HeldElsewhere -> R.string.live_chat_held
    ConversationAccess.RunningOnGateway -> R.string.live_chat_after_reply
    ConversationAccess.ReadOnly -> R.string.live_chat_readonly
}

/** Abzeichen-Text für den aktuellen Halter; `null` = frei. */
internal fun holderBadge(holder: MobileHolder?, local: Boolean = false): Int? = holder?.let {
    when (it.kind) {
        MobileHolderKind.GATEWAY -> if (local) R.string.live_chat_on_device else R.string.live_chat_on_gateway
        MobileHolderKind.TUI -> R.string.live_chat_in_terminal
        MobileHolderKind.JOB -> R.string.live_chat_in_job
        MobileHolderKind.UNKNOWN -> R.string.live_chat_busy
    }
}

internal fun holderBannerText(access: ConversationAccess, holder: MobileHolder?, local: Boolean = false): Int? = when (access) {
    ConversationAccess.HeldElsewhere -> when (holder?.kind) {
        MobileHolderKind.TUI -> R.string.live_chat_terminal_lock
        MobileHolderKind.JOB -> R.string.live_chat_job_lock
        else -> R.string.live_chat_unknown_lock
    }
    ConversationAccess.RunningOnGateway ->
        if (local) R.string.live_chat_local_running else R.string.live_chat_gateway_running
    ConversationAccess.ReadOnly -> R.string.live_chat_readonly_banner
    else -> null
}

/** Nur Antworten des Modells werden als Markdown gesetzt; Nutzer-, Tool- und Fehlertexte bleiben wörtlich. */
internal fun rendersMarkdown(kind: TranscriptKind): Boolean = kind == TranscriptKind.ASSISTANT

@Composable
private fun HolderBanner(access: ConversationAccess, holder: MobileHolder?, modifier: Modifier, local: Boolean, onResume: () -> Unit) {
    // The composer and collapsible monitor already show the ordinary running state.
    if (access == ConversationAccess.RunningOnGateway) return
    val text = stringResource(holderBannerText(access, holder, local) ?: return)
    val badge = holderBadge(holder?.takeUnless { it.kind == MobileHolderKind.GATEWAY }, local)
    Column(modifier, verticalArrangement = Arrangement.spacedBy(4.dp)) {
        if (badge != null) {
            Surface(
                shape = RoundedCornerShape(50),
                color = MaterialTheme.colorScheme.secondaryContainer,
                contentColor = MaterialTheme.colorScheme.onSecondaryContainer,
            ) {
                Text(stringResource(badge), Modifier.padding(horizontal = 10.dp, vertical = 3.dp), style = MaterialTheme.typography.labelMedium)
            }
        }
        StatusMessage(text)
        if (access == ConversationAccess.ReadOnly) {
            OutlinedButton(onClick = onResume) { Text(stringResource(R.string.live_chat_resume)) }
        }
    }
}

private class ComposerGalleryRequest(
    val accepts: () -> Boolean,
    val attach: (DraftImage) -> DraftImageAdd,
    val onError: (String) -> Unit,
)

@Composable
internal fun PromptComposer(
    draft: SessionDraft,
    enabled: Boolean,
    canSend: Boolean = enabled,
    busy: Boolean,
    hint: String,
    onEdit: (String) -> Unit,
    onReview: () -> Unit,
    onSend: () -> Unit,
    onDiscard: () -> Unit,
    onCommands: (() -> Unit)? = null,
    onAttachImage: ((DraftImage) -> DraftImageAdd)? = null,
    attachmentIdentity: Any? = null,
    galleryOwnerCurrent: () -> Boolean = { true },
    onChooseCloudLibrary: (() -> Unit)? = null,
    onDetachImage: (Int) -> Unit = {},
    onImageError: (String) -> Unit = {},
    hasDeferredAttachment: Boolean = false,
    files: ChatFileComposer? = null,
    showStop: Boolean = false,
    stopping: Boolean = false,
    onInterrupt: (() -> Unit)? = null,
    onExportTranscript: (() -> Unit)? = null,
    onManagedSlash: ((String) -> Unit)? = null,
    onReload: (() -> Unit)? = null,
    beforeInput: (@Composable (Boolean) -> Unit)? = null,
) {
    val context = LocalContext.current
    val slashCommand = parseChatSlashCommand(draft.text)
    var slashNotice by remember { mutableStateOf<Int?>(null) }
    slashNotice?.let { message ->
        HarwAlertDialog(
            onDismissRequest = { slashNotice = null },
            title = { Text(stringResource(R.string.chat_slash_title)) },
            text = { Text(stringResource(message)) },
            confirmButton = {
                TextButton(onClick = { slashNotice = null }) { Text(stringResource(R.string.chat_slash_ok)) }
            },
        )
    }
    val preparationScope = rememberCoroutineScope()
    var preparingImages by remember(attachmentIdentity) { mutableIntStateOf(0) }
    var preparedImages by remember(attachmentIdentity) { mutableIntStateOf(0) }
    var galleryRequest by remember(attachmentIdentity) { mutableStateOf<ComposerGalleryRequest?>(null) }
    var chooseImageSource by remember(attachmentIdentity) { mutableStateOf(false) }
    val galleryAllowed by rememberUpdatedState(enabled && onAttachImage != null && !draft.uncertain && !draft.sending)
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.PickMultipleVisualMedia()) { uris: List<Uri> ->
        val request = galleryRequest ?: return@rememberLauncherForActivityResult
        galleryRequest = null
        val existing = draft.images.size
        if (uris.isNotEmpty() && request.accepts() && preparingImages == 0) {
            preparingImages = uris.size
            preparedImages = 0
            preparationScope.launch {
                var added = 0
                var unreadable = 0
                var stopped: DraftImageAdd? = null
                try {
                    for ((batchIndex, batch) in uris.chunked(2).withIndex()) {
                        if (!request.accepts()) break
                        // Cap decoders independently of native inference and preserve picker order.
                        val images = coroutineScope {
                            batch.mapIndexed { offset, uri ->
                                async {
                                    val index = existing + batchIndex * 2 + offset + 1
                                    val image = withContext(Dispatchers.IO) {
                                        prepareImage(context, uri, context.getString(R.string.live_chat_image, index))
                                    }
                                    preparedImages += 1
                                    image
                                }
                            }.awaitAll()
                        }
                        if (!request.accepts()) break
                        for (image in images) {
                            if (image == null) {
                                unreadable += 1
                                continue
                            }
                            val outcome = request.attach(image)
                            if (outcome != DraftImageAdd.Added) {
                                stopped = outcome
                                break
                            }
                            added += 1
                        }
                        if (stopped != null) break
                    }
                    // Report once at the end, because each added image clears the previous error.
                    val problems = listOfNotNull(
                        if (stopped == DraftImageAdd.NoMemory) {
                            context.getString(R.string.chat_image_send_memory_limit, added, uris.size)
                        } else null,
                        if (unreadable > 0) context.getString(R.string.chat_attachment_gallery_decode_failed) else null,
                    )
                    if (problems.isNotEmpty() && request.accepts()) request.onError(problems.joinToString(" "))
                } finally {
                    preparingImages = 0
                    preparedImages = 0
                }
            }
        }
    }
    fun launchGallery() {
        val attach = onAttachImage ?: return
        if (!galleryAllowed || preparingImages != 0 || galleryRequest != null || !galleryOwnerCurrent()) return
        galleryRequest = ComposerGalleryRequest(
            { galleryAllowed && galleryOwnerCurrent() }, attach, onImageError,
        )
        try {
            picker.launch(PickVisualMediaRequest(ActivityResultContracts.PickVisualMedia.ImageOnly))
        } catch (_: Exception) {
            galleryRequest = null
            if (galleryOwnerCurrent()) onImageError(context.getString(R.string.chat_attachment_gallery_open_failed))
        }
    }
    val chooseLibrary = onChooseCloudLibrary
    if (chooseImageSource && chooseLibrary != null && galleryAllowed) {
        HarwAlertDialog(
            onDismissRequest = { chooseImageSource = false },
            title = { Text(stringResource(R.string.chat_attachment_source_title)) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                    Text(stringResource(R.string.chat_attachment_source_disclosure))
                    if (hasDeferredAttachment) Text(
                        stringResource(R.string.chat_attachment_gallery_releases_library),
                        style = MaterialTheme.typography.bodySmall,
                    )
                    TextButton(onClick = { chooseImageSource = false; launchGallery() }) {
                        Text(stringResource(R.string.chat_attachment_gallery))
                    }
                    TextButton(onClick = {
                        chooseImageSource = false
                        if (galleryOwnerCurrent()) chooseLibrary()
                    }) { Text(stringResource(R.string.chat_attachment_library)) }
                }
            },
            confirmButton = { TextButton(onClick = { chooseImageSource = false }) { Text(stringResource(android.R.string.cancel)) } },
        )
    }
    val hasTools = files != null || onAttachImage != null || onCommands != null || beforeInput != null || onReload != null
    var toolsOpen by remember(files?.slot) { mutableStateOf(false) }
    val hasContent = draft.text.isNotBlank() || draft.images.isNotEmpty() || hasDeferredAttachment || files?.files?.isNotEmpty() == true
    BackHandler(enabled = toolsOpen && !chooseImageSource) { toolsOpen = false }
    BoxWithConstraints(Modifier.fillMaxWidth().padding(horizontal = pageInset).chatBottomInset().padding(top = 6.dp)) {
        // Use the space actually left by system bars, the keyboard and any session warnings.
        val compact = maxHeight < 300.dp
        val trayHeight = chatTrayHeight(maxHeight)
        Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            // Keep launchers, consent and progress in the composition even when the tool tray is closed.
            Column(
                Modifier.fillMaxWidth().heightIn(max = trayHeight).verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                draft.error?.let { StatusMessage(it, error = true) }
                if (draft.uncertain) {
                    StatusMessage(stringResource(R.string.live_chat_uncertain), error = true)
                    HarwActions {
                        OutlinedButton(onClick = onReview) { Text(stringResource(R.string.live_chat_review_latest)) }
                        TextButton(enabled = !draft.sending, onClick = onDiscard) { Text(stringResource(R.string.live_chat_discard)) }
                    }
                }
                if (preparingImages > 0) {
                    Text(stringResource(R.string.live_chat_images_ready, preparedImages, preparingImages), style = MaterialTheme.typography.labelSmall)
                }
                if (files != null) ChatFileDraftRows(files, enabled && !busy && !draft.sending && !draft.uncertain)
                if (draft.images.isNotEmpty()) {
                    LazyRow(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                        itemsIndexed(draft.images) { index, image ->
                            DraftThumbnail(image, enabled = preparingImages == 0 && enabled && !draft.uncertain) { onDetachImage(index) }
                        }
                    }
                }
                beforeInput?.invoke(toolsOpen)
                HarwActions {
                    if (toolsOpen && onCommands != null) {
                        IconButton(onClick = onCommands) { Icon(Icons.Outlined.Terminal, stringResource(R.string.live_chat_commands)) }
                    }
                    if (files != null) ChatFilePicker(files, enabled && !busy && !draft.sending && !draft.uncertain, visible = toolsOpen)
                    if (toolsOpen && onAttachImage != null) {
                        IconButton(
                            enabled = preparingImages == 0 && galleryRequest == null && galleryAllowed,
                            onClick = {
                                if (chooseLibrary == null) launchGallery()
                                else if (galleryOwnerCurrent()) chooseImageSource = true
                            },
                        ) { Icon(Icons.Outlined.AddPhotoAlternate, stringResource(R.string.chat_attachment_source_title)) }
                    }
                    if (toolsOpen && onReload != null) {
                        IconButton(onClick = onReload) { Icon(Icons.Outlined.Refresh, stringResource(R.string.chat_reply_reload)) }
                    }
                }
            }
            ChatInput(
                value = draft.text,
                onValueChange = { value ->
                    if (value != draft.text) toolsOpen = false
                    onEdit(value)
                },
                hint = hint, readOnly = !enabled || draft.uncertain,
                maxLines = if (compact) 2 else 4,
                leading = if (hasTools) { {
                    ChatToolsButton(toolsOpen) { toolsOpen = !toolsOpen }
                } } else null,
            ) {
                val actionPalette = MaterialTheme.colorScheme
                val actionColors = IconButtonDefaults.filledIconButtonColors(
                    containerColor = actionPalette.harwAccentButtonContainer(true),
                    contentColor = actionPalette.harwAccentButtonContent(true),
                    disabledContainerColor = actionPalette.harwAccentButtonContainer(false),
                    disabledContentColor = actionPalette.harwAccentButtonContent(false),
                )
                if (showStop) {
                    FilledIconButton(
                        onClick = { onInterrupt?.invoke() },
                        enabled = onInterrupt != null && !stopping,
                        colors = actionColors,
                    ) {
                        if (stopping) {
                            val label = stringResource(R.string.follow_up_stopping)
                            CircularProgressIndicator(
                                Modifier.size(19.dp).semantics { contentDescription = label }, strokeWidth = 2.dp,
                            )
                        } else {
                            Icon(Icons.Filled.Stop, stringResource(
                                if (onInterrupt == null) R.string.chat_reply_waiting_stop else R.string.chat_reply_stop,
                            ))
                        }
                    }
                }
                if (!showStop || hasContent) FilledIconButton(
                    colors = actionColors,
                    onClick = {
                        toolsOpen = false
                        routeChatComposerSend(draft.text, onSend) { command ->
                            when (command) {
                                ChatSlashCommand.Export -> if (onExportTranscript != null) onExportTranscript()
                                    else slashNotice = R.string.chat_slash_export_needs_chat
                                ChatSlashCommand.Help -> if (onManagedSlash != null) onManagedSlash(draft.text)
                                    else slashNotice = R.string.chat_slash_help
                                ChatSlashCommand.Unknown -> if (onManagedSlash != null) onManagedSlash(draft.text)
                                    else slashNotice = if (ComposerManagedRead.parse(draft.text) == null) R.string.chat_slash_unknown
                                        else R.string.chat_slash_host_unavailable
                            }
                        }
                    },
                    enabled = preparingImages == 0 && enabled && !draft.uncertain &&
                        (if (slashCommand != null) !busy else canSend && files?.canSend != false && hasContent),
                ) {
                    if (busy) {
                        CircularProgressIndicator(Modifier.size(19.dp), strokeWidth = 2.dp)
                    } else {
                        Icon(Icons.AutoMirrored.Outlined.Send, stringResource(R.string.personal_uia_submit_send))
                    }
                }
            }
        }
    }
}

/** Messages that wait for the end of the reply, in their fixed order. */
@Composable
private fun FollowUpList(
    view: FollowUpView,
    active: Boolean,
    onEdit: (String, String) -> Boolean,
    onRemove: (String) -> Unit,
    onCheck: (String) -> Unit,
    onContinue: () -> Unit,
    onDismiss: () -> Unit,
) {
    val items = view.queue.items
    var editing by remember { mutableStateOf<FollowUp?>(null) }
    Column(
        Modifier.fillMaxWidth().padding(horizontal = 10.dp, vertical = 4.dp),
        verticalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        view.notice?.let { notice ->
            StatusMessage(
                stringResource(when (notice) {
                    FollowUpNotice.Unreadable -> R.string.follow_up_unreadable
                    FollowUpNotice.NotSaved -> R.string.follow_up_queue_not_saved
                    FollowUpNotice.PreviousRejected -> R.string.follow_up_previous_rejected
                }),
                error = true,
            )
            TextButton(onClick = onDismiss, modifier = Modifier.align(Alignment.End)) {
                Text(stringResource(R.string.follow_up_dismiss))
            }
        }
        if (items.isNotEmpty()) {
            Text(stringResource(R.string.follow_up_title, items.size), style = MaterialTheme.typography.labelMedium)
        }
        if (items.any { it.state == FollowUpState.Paused }) {
            Button(onClick = onContinue) { Text(stringResource(R.string.follow_up_continue)) }
        }
        Column(
            Modifier.fillMaxWidth().heightIn(max = 180.dp).verticalScroll(rememberScrollState()),
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            for (item in items) key(item.id) {
                FollowUpRow(
                    item, active, checking = view.checking,
                    onEdit = { editing = item }, onRemove = { onRemove(item.id) }, onCheck = { onCheck(item.id) },
                )
            }
        }
    }
    editing?.let { item ->
        var text by remember(item.id) { mutableStateOf(item.text) }
        var late by remember(item.id) { mutableStateOf(false) }
        HarwAlertDialog(
            onDismissRequest = { editing = null },
            title = { Text(stringResource(R.string.follow_up_edit)) },
            text = {
                Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    OutlinedTextField(value = text, onValueChange = { text = it }, maxLines = 8)
                    // The text stays here, so it can still be copied.
                    if (late) Text(stringResource(R.string.follow_up_edit_too_late), color = MaterialTheme.colorScheme.error)
                }
            },
            confirmButton = {
                TextButton(
                    enabled = text.isNotBlank(),
                    onClick = { if (onEdit(item.id, text)) editing = null else late = true },
                ) { Text(stringResource(R.string.follow_up_save)) }
            },
            dismissButton = {
                TextButton(onClick = { editing = null }) { Text(stringResource(R.string.common_cancel)) }
            },
        )
    }
}

@Composable
private fun FollowUpRow(
    item: FollowUp,
    active: Boolean,
    checking: String?,
    onEdit: () -> Unit,
    onRemove: () -> Unit,
    onCheck: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(Modifier.fillMaxWidth(), shape = RoundedCornerShape(12.dp), color = colors.surfaceContainer) {
        Column(Modifier.padding(horizontal = 12.dp, vertical = 8.dp)) {
            Text(item.text, maxLines = 2, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.bodyMedium)
            if (item.images.isNotEmpty()) {
                Text(stringResource(R.string.follow_up_images, item.images.size), style = MaterialTheme.typography.labelSmall)
            }
            Text(
                stringResource(when (item.state) {
                    FollowUpState.Waiting -> R.string.follow_up_waiting
                    FollowUpState.Paused -> R.string.follow_up_paused
                    FollowUpState.Sending -> R.string.follow_up_sending
                    FollowUpState.Uncertain -> R.string.follow_up_uncertain
                }),
                style = MaterialTheme.typography.labelSmall,
                color = colors.onSurfaceVariant,
            )
            item.error?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = colors.error) }
            when (item.state) {
                FollowUpState.Waiting, FollowUpState.Paused -> Row {
                    TextButton(onClick = onEdit) { Text(stringResource(R.string.follow_up_edit)) }
                    TextButton(onClick = onRemove) { Text(stringResource(R.string.follow_up_remove)) }
                }
                FollowUpState.Sending -> Unit
                FollowUpState.Uncertain -> {
                    Text(stringResource(R.string.follow_up_check_hint), style = MaterialTheme.typography.bodySmall)
                    FlowRow {
                        TextButton(onClick = onCheck, enabled = active && checking == null) {
                            Text(stringResource(R.string.follow_up_check))
                        }
                        TextButton(onClick = onRemove, enabled = checking != item.id) {
                            Text(stringResource(R.string.follow_up_discard))
                        }
                    }
                }
            }
        }
    }
}

// Exact SessionSnapshot.detail values from the native projection. Never match translated UI text.
internal const val ApprovalReplayIncompleteNotice =
    "Some questions or approval requests could not be loaded. Reopen this chat to try again."
internal const val UnboundApprovalNotice =
    "An earlier approval record has no request details. It remains unchanged and cannot be answered here."
internal const val ApprovalReplayReloadingNotice = "Reloading pending approvals"

internal enum class ChatApprovalNotice(val message: Int) {
    Incomplete(R.string.chat_approval_replay_incomplete),
    Unbound(R.string.chat_approval_unbound),
    Reloading(R.string.chat_approval_reloading),
}

internal fun chatApprovalNotice(detail: String?): ChatApprovalNotice? = when (detail) {
    ApprovalReplayIncompleteNotice -> ChatApprovalNotice.Incomplete
    UnboundApprovalNotice -> ChatApprovalNotice.Unbound
    ApprovalReplayReloadingNotice -> ChatApprovalNotice.Reloading
    else -> null
}

internal fun approvalReviewStatus(notice: ChatApprovalNotice?, active: Boolean): Int? = when {
    notice == ChatApprovalNotice.Reloading -> R.string.chat_approval_reloading
    !active -> R.string.chat_approval_action_checking
    notice == ChatApprovalNotice.Incomplete -> R.string.chat_approval_reload_in_chat
    else -> null
}

internal fun WorkspaceState.canRetryApprovalReplay(sessionId: String, generation: Long): Boolean {
    val view = windows[sessionId] ?: return false
    val snapshot = view.snapshot ?: return false
    return online && !stopping && this.generation == generation && view.generation == generation &&
        snapshot.sessionId == sessionId && snapshot.online && !view.answerReloadPending &&
        snapshot.detail == ApprovalReplayIncompleteNotice &&
        pendingActions.none { it.sessionId == sessionId }
}

internal fun currentReviewRequest(reviewed: MobileApproval?, pending: List<MobileApproval>): MobileApproval? {
    if (reviewed == null) return null
    return pending.singleOrNull { it.id == reviewed.id }?.takeIf { it == reviewed }
}

internal fun approvalStripAction(approvals: List<MobileApproval>, canDecide: Boolean): Int {
    val request = approvals.singleOrNull() ?: return R.string.chat_approval_open_list
    return when {
        !canDecide || request.decisions.isEmpty() -> R.string.chat_approval_action_view
        !request.isQuestion -> R.string.chat_approval_action_review
        request.questionFormReplyDecision() != null -> R.string.chat_question_reply
        ApprovalDecision.REJECTED in request.decisions -> R.string.chat_approval_action_skip_only
        else -> R.string.chat_approval_action_view
    }
}

@Composable
private fun ApprovalStrip(approvals: List<MobileApproval>, canDecide: Boolean, onClick: () -> Unit, modifier: Modifier) {
    val count = approvals.size
    val question = approvals.singleOrNull()?.isQuestion == true
    val colors = MaterialTheme.colorScheme
    Surface(
        onClick = onClick,
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(12.dp),
        color = colors.primaryContainer,
        contentColor = colors.onPrimaryContainer,
    ) {
        Row(
            Modifier.padding(horizontal = 12.dp, vertical = 9.dp),
            horizontalArrangement = Arrangement.spacedBy(9.dp),
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Icon(Icons.Outlined.Security, contentDescription = null, Modifier.size(18.dp))
            Text(
                when {
                    question -> stringResource(R.string.chat_question_title)
                    count == 1 -> stringResource(R.string.chat_approval_title)
                    else -> stringResource(R.string.chat_requests_pending_count, count)
                },
                modifier = Modifier.weight(1f), style = MaterialTheme.typography.labelLarge,
            )
            val action = approvalStripAction(approvals, canDecide)
            Text(stringResource(action), style = MaterialTheme.typography.labelMedium)
        }
    }
}

internal data class ChatApprovalResponse(
    val request: MobileApproval,
    val visit: String,
    val decision: ApprovalDecision,
    val reply: String?,
)

/** Hold the last drawn response for this enabled button and ready visit. */
internal class ApprovalReview<T : Any> {
    private data class Drawn<T>(val visit: String, val response: T)
    private var drawn: Drawn<T>? = null

    fun recordDrawn(visit: String?, response: T?) {
        drawn = if (visit != null && response != null) Drawn(visit, response) else null
    }

    fun confirm(visit: String?, current: T?): T? {
        val reviewed = drawn ?: return null
        val confirmed = current?.takeIf { reviewed.visit == visit && reviewed.response == it } ?: return null
        drawn = null
        return confirmed
    }
}

private const val MaxQuestionOtherChars = 1_000

// Match the hosted ask_user parser's trim and character rules for the text sent in `other`.
private fun String.trimQuestionOther(): String = trim { it in '\t'..'\r' || it == '\u0085' || Character.isSpaceChar(it) }

private fun String.isInvalidQuestionOther(): Boolean = codePointCount(0, length) > MaxQuestionOtherChars || any { char ->
    (char != '\n' && char.isISOControl()) || char in '\u200B'..'\u200F' || char in '\u202A'..'\u202E' ||
        char in '\u2060'..'\u2064' || char in '\u2066'..'\u2069' || char == '\uFEFF' || char == '\u00AD'
}

internal class QuestionDraft {
    val choices = mutableStateMapOf<Int, Set<String>>()
    val other = mutableStateMapOf<Int, String>()
    private val otherSelection = mutableStateMapOf<Int, Boolean>()

    fun selectOption(index: Int, label: String, multiSelect: Boolean) {
        if (multiSelect) {
            val chosen = choices[index].orEmpty()
            choices[index] = if (label in chosen) chosen - label else chosen + label
        } else {
            choices[index] = setOf(label)
            otherSelection[index] = false
        }
    }

    fun selectOther(index: Int) {
        otherSelection[index] = true
        choices.remove(index)
    }

    fun isOtherSelected(index: Int): Boolean =
        otherSelection[index] ?: (other[index]?.trimQuestionOther()?.isNotEmpty() == true)

    fun editOther(index: Int, text: String, multiSelect: Boolean) {
        if (text.codePointCount(0, text.length) > MaxQuestionOtherChars) return
        other[index] = text
        if (!multiSelect && text.trimQuestionOther().isNotEmpty()) selectOther(index)
    }

    fun answersFor(form: List<MobileApprovalQuestion>): List<BoundQuestionAnswer>? {
        if (form.isEmpty()) return null
        return form.mapIndexed { index, question ->
            val chosen = choices[index].orEmpty()
            val selected = question.options.map { it.label }.filter { it in chosen }
            if (selected.size != chosen.size || selected.toSet() != chosen) return null
            val freeText = other[index]?.trimQuestionOther()?.takeIf {
                it.isNotEmpty() && (question.multiSelect || isOtherSelected(index))
            }
            if (freeText?.isInvalidQuestionOther() == true) return null
            val count = selected.size + if (freeText == null) 0 else 1
            if (count == 0 || !question.multiSelect && count != 1) return null
            BoundQuestionAnswer(question.question, selected, freeText)
        }
    }
}

internal data class BoundQuestionAnswer(val question: String, val selected: List<String>, val other: String?)

private fun List<BoundQuestionAnswer>.toQuestionReply(): String {
    val answers = JSONArray()
    for (answer in this) {
        val wire = JSONObject()
            .put("question", answer.question)
            .put("selected", JSONArray(answer.selected))
        answer.other?.let { wire.put("other", it) }
        answers.put(wire)
    }
    return JSONObject().put("answers", answers).toString()
}

@Composable
private fun QuestionScreen(
    approval: MobileApproval,
    approvalVisit: String?,
    draft: QuestionDraft,
    allowed: Boolean,
    reviewStatus: Int?,
    busy: Boolean,
    failure: String?,
    onClose: () -> Unit,
    onReply: (ApprovalDecision, String) -> Unit,
    onSkip: () -> Unit,
) {
    val questions = approval.questions
    val choices = draft.choices
    val other = draft.other
    val now by rememberTicker(true)
    val expired = approvalRemainingMs(approval.timeoutAt, now)?.let { it <= 0L } == true
    val canRespond = allowed && !busy && !expired && approvalVisit != null
    val canSkip = ApprovalDecision.REJECTED in approval.decisions
    val replyDecision = approval.questionFormReplyDecision()
    val editable = canRespond && replyDecision != null
    val candidate = draft.answersFor(questions).takeIf { canRespond }
    val review = remember(approval, draft) { ApprovalReview<List<BoundQuestionAnswer>>() }
    val skipReview = remember(approval, draft) { ApprovalReview<ApprovalDecision>() }

    HarwDialog(
        onDismissRequest = onClose,
        properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
    ) {
        Surface(Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing).imePadding()) {
                HarwHeader(stringResource(R.string.chat_question_title), onBack = onClose) {}
                LazyColumn(
                    Modifier.weight(1f).fillMaxWidth(),
                    contentPadding = PaddingValues(horizontal = pageInset, vertical = 16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    if (expired) item { StatusMessage(stringResource(R.string.chat_question_expired)) }
                    if (reviewStatus != null) {
                        item { StatusMessage(stringResource(reviewStatus)) }
                    } else if (!allowed || (questions.isNotEmpty() && replyDecision == null && !canSkip)) {
                        item { StatusMessage(stringResource(R.string.chat_question_read_only)) }
                    }
                    if (allowed && replyDecision == null && canSkip) {
                        item { StatusMessage(stringResource(R.string.chat_approval_action_skip_only)) }
                    }
                    if (questions.isEmpty()) item { StatusMessage(stringResource(R.string.chat_question_unavailable)) }
                    failure?.let { item { StatusMessage(it, error = true) } }
                    questions.forEachIndexed { index, question ->
                        item {
                            val selectionGroup = if (question.multiSelect) Modifier else Modifier.selectableGroup()
                            Column(selectionGroup, verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                question.header?.let { Text(it, style = MaterialTheme.typography.labelLarge) }
                                Text(question.question, style = MaterialTheme.typography.titleMedium)
                                for (option in question.options) {
                                    val selected = option.label in choices[index].orEmpty()
                                    val change = { draft.selectOption(index, option.label, question.multiSelect) }
                                    val selection = if (question.multiSelect) {
                                        Modifier.toggleable(selected, enabled = editable, role = Role.Checkbox) { change() }
                                    } else {
                                        Modifier.selectable(selected, enabled = editable, role = Role.RadioButton, onClick = change)
                                    }
                                    Surface(
                                        shape = RoundedCornerShape(13.dp),
                                        color = MaterialTheme.colorScheme.surfaceContainer,
                                    ) {
                                        Row(
                                            Modifier.fillMaxWidth().then(selection).padding(horizontal = 12.dp, vertical = 9.dp),
                                            horizontalArrangement = Arrangement.spacedBy(12.dp),
                                            verticalAlignment = Alignment.CenterVertically,
                                        ) {
                                            if (question.multiSelect) Checkbox(selected, null, enabled = editable)
                                            else RadioButton(selected, null, enabled = editable)
                                            Column {
                                                Text(option.label)
                                                option.description?.let {
                                                    Text(it, style = MaterialTheme.typography.bodySmall)
                                                }
                                            }
                                        }
                                    }
                                }
                                val freeText = other[index].orEmpty()
                                val otherSelected = draft.isOtherSelected(index)
                                val invalidFreeText = (question.multiSelect || otherSelected) &&
                                    freeText.trimQuestionOther().isInvalidQuestionOther()
                                val otherLabel = stringResource(R.string.chat_question_other)
                                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                                    if (!question.multiSelect) {
                                        RadioButton(
                                            selected = otherSelected,
                                            onClick = { draft.selectOther(index) },
                                            modifier = Modifier.semantics { contentDescription = otherLabel },
                                            enabled = editable,
                                        )
                                    }
                                    OutlinedTextField(
                                        value = freeText,
                                        onValueChange = { text -> draft.editOther(index, text, question.multiSelect) },
                                        modifier = Modifier.weight(1f),
                                        enabled = editable,
                                        label = { Text(otherLabel) },
                                        isError = invalidFreeText,
                                        supportingText = if (invalidFreeText) ({
                                            Text(stringResource(R.string.chat_question_other_invalid, MaxQuestionOtherChars))
                                        }) else null,
                                    )
                                }
                            }
                        }
                    }
                }
                HarwActions(
                    Modifier.padding(horizontal = pageInset, vertical = 8.dp), alignment = Alignment.End,
                ) {
                    if (canSkip) {
                        TextButton(
                            enabled = canRespond,
                            modifier = Modifier.drawWithContent {
                                drawContent()
                                skipReview.recordDrawn(approvalVisit, ApprovalDecision.REJECTED.takeIf { canRespond })
                            },
                            onClick = {
                                if (skipReview.confirm(approvalVisit, ApprovalDecision.REJECTED) != null) onSkip()
                            },
                        ) {
                            Text(stringResource(R.string.chat_question_skip))
                        }
                    }
                    if (replyDecision != null) {
                        Button(
                            enabled = candidate != null,
                            modifier = Modifier.drawWithContent {
                                drawContent()
                                review.recordDrawn(approvalVisit, candidate)
                            },
                            onClick = {
                                review.confirm(approvalVisit, draft.answersFor(questions))?.let { answers ->
                                    onReply(replyDecision, answers.toQuestionReply())
                                }
                            },
                        ) { Text(stringResource(R.string.chat_question_send)) }
                    }
                }
            }
        }
    }
}

internal fun questionReplyDecision(decisions: List<ApprovalDecision>): ApprovalDecision? = when {
    ApprovalDecision.APPROVED_ONCE in decisions -> ApprovalDecision.APPROVED_ONCE
    ApprovalDecision.APPROVED in decisions -> ApprovalDecision.APPROVED
    else -> null
}

internal fun MobileApproval.questionFormReplyDecision(): ApprovalDecision? =
    questionReplyDecision(decisions).takeIf { questions.isNotEmpty() }

@Composable
private fun ApprovalScreen(
    approval: MobileApproval,
    approvalVisit: String?,
    allowed: Boolean,
    reviewStatus: Int?,
    busy: Boolean,
    failure: String?,
    allowRejectionReason: Boolean,
    onClose: () -> Unit,
    onDecide: (ApprovalDecision, String?) -> Unit,
) {
    var selection by remember(approval, approvalVisit) { mutableStateOf<String?>(null) }
    var rejectionReason by remember(approval, approvalVisit) { mutableStateOf("") }
    val review = remember(approval, approvalVisit) { ApprovalReview<Pair<ApprovalDecision, String?>>() }
    val choice = approval.decisions.firstOrNull { it.name == selection }
    val response = choice?.let { decision ->
        val reason = rejectionReason.trim().takeIf {
            allowRejectionReason && decision == ApprovalDecision.REJECTED && it.isNotEmpty()
        }
        decision to reason
    }
    HarwDialog(
        onDismissRequest = onClose,
        properties = DialogProperties(usePlatformDefaultWidth = false, decorFitsSystemWindows = false),
    ) {
        Surface(Modifier.fillMaxSize()) {
            Column(Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing).imePadding()) {
                HarwHeader(stringResource(R.string.chat_approval_title), onBack = onClose) {}
                val now by rememberTicker(true)
                val remainingMs = approvalRemainingMs(approval.timeoutAt, now)
                val expired = remainingMs != null && remainingMs <= 0L
                LazyColumn(
                    Modifier.weight(1f).fillMaxWidth(),
                    contentPadding = PaddingValues(horizontal = pageInset, vertical = 16.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    item {
                        Text(stringResource(R.string.review_request), style = MaterialTheme.typography.headlineSmall, fontWeight = FontWeight.SemiBold)
                    }
                    item {
                        Text(stringResource(R.string.review_risk, stringResource(approval.risk.reviewLabel())), color = MaterialTheme.colorScheme.primary, style = MaterialTheme.typography.titleSmall)
                    }
                    item {
                        SelectionContainer {
                            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                                Text(approval.summary, style = MaterialTheme.typography.bodyLarge)
                                approval.details?.let { Text(it, style = MaterialTheme.typography.bodyMedium) }
                            }
                        }
                    }
                    remainingMs?.let { ms ->
                        item {
                            if (ms <= 0L) {
                                Text(stringResource(R.string.review_expired), color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall, fontWeight = FontWeight.SemiBold)
                            } else {
                                Text(stringResource(R.string.review_expires, formatRemaining(ms)), style = MaterialTheme.typography.bodySmall)
                            }
                        }
                    }
                    if (reviewStatus != null) {
                        item { StatusMessage(stringResource(reviewStatus)) }
                    } else if (!allowed || approval.decisions.isEmpty()) {
                        item { StatusMessage(stringResource(R.string.chat_approval_read_only)) }
                    }
                    failure?.let { failureText -> item { StatusMessage(failureText, error = true) } }
                    item {
                        Column(Modifier.selectableGroup(), verticalArrangement = Arrangement.spacedBy(7.dp)) {
                            approval.decisions.forEach { decision ->
                                val selected = decision == choice
                                Surface(
                                    Modifier.fillMaxWidth(),
                                    shape = RoundedCornerShape(13.dp),
                                    color = if (selected) MaterialTheme.colorScheme.primaryContainer else MaterialTheme.colorScheme.surfaceContainer,
                                ) {
                                    Row(
                                        Modifier.selectable(selected, enabled = allowed && !busy && !expired, role = Role.RadioButton) {
                                            selection = decision.name
                                        }.padding(horizontal = 11.dp, vertical = 8.dp),
                                        horizontalArrangement = Arrangement.spacedBy(13.dp),
                                        verticalAlignment = Alignment.CenterVertically,
                                    ) {
                                        RadioButton(selected, onClick = null, enabled = allowed && !busy && !expired)
                                        Text(stringResource(decision.reviewLabel()), modifier = Modifier.weight(1f), style = MaterialTheme.typography.bodyLarge)
                                    }
                                }
                            }
                        }
                    }
                    if (allowRejectionReason && choice == ApprovalDecision.REJECTED) item {
                        OutlinedTextField(
                            value = rejectionReason,
                            onValueChange = { rejectionReason = it },
                            modifier = Modifier.fillMaxWidth(),
                            enabled = allowed && !busy && !expired,
                            label = { Text(stringResource(R.string.chat_approval_rejection_reason)) },
                        )
                    }
                }
                HarwActions(
                    Modifier.padding(horizontal = pageInset, vertical = 8.dp), alignment = Alignment.End,
                ) {
                    TextButton(onClick = onClose) { Text(stringResource(R.string.review_close)) }
                    Button(
                        enabled = allowed && !busy && !expired && response != null,
                        modifier = Modifier.drawWithContent {
                            drawContent()
                            review.recordDrawn(approvalVisit, response.takeIf { allowed && !busy && !expired })
                        },
                        onClick = {
                            val confirmed = if (allowRejectionReason) review.confirm(approvalVisit, response) else response
                            confirmed?.let { (decision, reply) -> onDecide(decision, reply) }
                        },
                    ) { Text(stringResource(if (busy) R.string.review_confirming else R.string.review_confirm)) }
                }
            }
        }
    }
}

@Composable
internal fun SessionActivityPanel(state: WorkspaceState, sessionId: String, session: MobileSession?, modifier: Modifier) {
    val view = state.windows[sessionId]
    val snapshot = view?.snapshot
    val tools = snapshot?.transcript.orEmpty().filter { it.kind == TranscriptKind.TOOL }.takeLast(8).asReversed()
    LazyColumn(
        modifier, contentPadding = PaddingValues(13.dp),
        verticalArrangement = Arrangement.spacedBy(9.dp),
    ) {
        item { Text(stringResource(R.string.live_chat_activity), style = MaterialTheme.typography.titleMedium, fontWeight = FontWeight.SemiBold) }
        sessionStatus(state, session, view)?.let { status -> item { StatusMessage(stringResource(status)) } }
        currentTurnContext(state, sessionId)?.let { context ->
            item { SessionContextUsage(context) }
        }
        val planUpdates = currentSessionPlanUpdates(state, sessionId)
        if (planUpdates.isNotEmpty()) item { SessionPlanActivity(planUpdates) }
        snapshot?.lastSyncMillis?.let { millis ->
            item {
                val time = Instant.ofEpochMilli(millis).atZone(ZoneId.systemDefault()).format(ShortTime)
                Text(stringResource(R.string.live_chat_sync_time, time), style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
            }
        }
        items(tools, key = { it.id }) { tool ->
            Row(horizontalArrangement = Arrangement.spacedBy(7.dp)) {
                Icon(Icons.Outlined.Construction, contentDescription = null, Modifier.size(16.dp), tint = MaterialTheme.colorScheme.primary)
                Text(toolSummary(tool), style = MaterialTheme.typography.bodySmall, maxLines = 3, overflow = TextOverflow.Ellipsis)
            }
        }
    }
}

private fun sessionStatus(state: WorkspaceState, session: MobileSession?, view: WindowState?): Int? = when {
    !state.online -> null
    view?.generation == null || view.generation != state.generation || view.snapshot?.online != true ||
        view.answerReloadPending -> null
    view.snapshot.approvals.isNotEmpty() -> R.string.unified_home_approval
    view.snapshot.runningTurnId != null -> R.string.unified_home_running
    else -> session?.state?.let(::homeStateLabel) ?: R.string.unified_home_ready
}

@Composable
private fun toolSummary(entry: TranscriptEntry): String =
    listOfNotNull(entry.toolState?.let { stringResource(it.toolLabel()) }, entry.text.takeIf { it.isNotBlank() })
        .joinToString(" · ")

private fun MobileToolState.toolLabel() = when (this) {
    MobileToolState.RUNNING -> R.string.unified_home_running
    MobileToolState.DONE -> R.string.live_chat_tool_done
    MobileToolState.FAILED -> R.string.unified_home_failed
}

internal fun ApprovalRisk.reviewLabel() = when (this) {
    ApprovalRisk.LOW -> R.string.review_low
    ApprovalRisk.MEDIUM -> R.string.review_medium
    ApprovalRisk.HIGH -> R.string.review_high
    ApprovalRisk.CRITICAL -> R.string.review_critical
}

internal fun ApprovalDecision.reviewLabel() = when (this) {
    ApprovalDecision.APPROVED_ONCE -> R.string.review_allow_once
    ApprovalDecision.APPROVED -> R.string.review_approve
    ApprovalDecision.REJECTED -> R.string.review_reject
}

private val ShortTime = DateTimeFormatter.ofLocalizedTime(FormatStyle.SHORT)

/** Zweistufiger Modellwechsel fuer Cloud-Sessions: erst Provider, dann Modell aus dem Katalog; gilt ab der naechsten Nachricht. */
@Composable
internal fun ModelSwitchSheet(
    state: WorkspaceState,
    connection: HarwConnection,
    sessionId: String,
    active: Boolean,
    pending: String? = null,
    onPick: ((String) -> Unit)? = null,
    canChange: () -> Boolean = { true },
) {
    val manage = state.manage
    val catalog = manage.catalog
    val liveCatalog = manage.modelCatalogFor(sessionId.takeIf { it.isNotEmpty() })
    val models = switchableModels(catalog?.models.orEmpty()) { it.lifecycle }
    val allowed = modelChipBlock(manage.support, active) == null
    var provider by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    var error by remember { mutableStateOf<String?>(null) }
    val providers = models.groupBy { it.provider }
    Column(Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                if (provider == null) stringResource(R.string.live_chat_choose_provider) else stringResource(R.string.live_chat_choose_model),
                style = MaterialTheme.typography.titleMedium,
                modifier = Modifier.weight(1f),
            )
            if (provider != null) TextButton(onClick = { provider = null; error = null }) { Text(stringResource(R.string.common_back)) }
        }
        Text(
            stringResource(
                R.string.live_chat_next_model,
                pending ?: modelChipLabel(null, liveCatalog?.liveModel, liveCatalog?.liveProvider)
                    ?: stringResource(R.string.live_chat_model),
            ),
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        manage.catalogError?.let { StatusMessage(it, error = true) }
        error?.let { StatusMessage(it, error = true) }
        if (models.isEmpty()) {
            StatusMessage(stringResource(R.string.live_chat_catalog_empty))
        } else if (provider == null) {
            LazyColumn(Modifier.fillMaxWidth().heightIn(max = 420.dp)) {
                items(providers.keys.toList(), key = { it }) { name ->
                    val live = (pending?.substringBefore('/') ?: liveCatalog?.liveProvider) == name
                    Row(
                        Modifier.fillMaxWidth()
                            .selectable(selected = live, enabled = allowed && !busy, role = Role.Button) { provider = name }
                            .padding(vertical = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        RadioButton(selected = live, onClick = null)
                        Column(Modifier.weight(1f)) {
                            Text(name, style = MaterialTheme.typography.bodyMedium)
                            Text(
                                stringResource(R.string.live_chat_models_count, providers[name]?.size ?: 0),
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }
            }
        } else {
            val chosen = provider.orEmpty()
            LazyColumn(Modifier.fillMaxWidth().heightIn(max = 420.dp)) {
                items(providers[chosen].orEmpty(), key = { "${it.provider}/${it.id}" }) { model ->
                    val line = modelSwitchLine(model.provider, model.id)
                    val live = if (pending != null) pending == "${model.provider}/${model.id}"
                    else liveCatalog?.liveProvider == model.provider && liveCatalog.liveModel == model.id
                    Row(
                        Modifier.fillMaxWidth()
                            .selectable(selected = live, enabled = allowed && !busy && line != null, role = Role.RadioButton) {
                                if (!canChange()) return@selectable
                                if (onPick != null) {
                                    onPick("${model.provider}/${model.id}")
                                    return@selectable
                                }
                                busy = true
                                error = null
                                connection.setSessionModel(sessionId, "${model.provider}/${model.id}") { failure ->
                                    busy = false
                                    error = failure
                                }
                            }
                            .padding(vertical = 8.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(8.dp),
                    ) {
                        RadioButton(selected = live, onClick = null)
                        Column(Modifier.weight(1f)) {
                            Text(model.name ?: model.id, style = MaterialTheme.typography.bodyMedium)
                            Text(
                                "${model.provider} · ${model.id}",
                                style = MaterialTheme.typography.labelSmall,
                                color = MaterialTheme.colorScheme.onSurfaceVariant,
                            )
                        }
                    }
                }
            }
        }
    }
}


/** Modell-Knopf des On-Device-Hosts: zeigt Provider/Modell, öffnet die Auswahl, Wechsel gilt ab der nächsten Antwort. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun LocalModelChip(hasImages: Boolean = false) {
    var open by rememberSaveable { mutableStateOf(false) }
    var refresh by remember { mutableIntStateOf(0) }
    val label by rememberLocalModelLabel(refresh)
    val hint = rememberLocalVisionHint(hasImages, refresh, onActivated = { refresh++ })
    AssistChip(
        onClick = { open = true },
        label = { Text(label, maxLines = 1, overflow = TextOverflow.Ellipsis) },
    )
    hint()
    if (open) {
        ModalBottomSheet(
            onDismissRequest = { open = false },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            HarwDialogGestureBar()
            LocalModelSheet(onChanged = { refresh++ })
        }
    }
}

private class ModelAssignmentInvalid : IllegalArgumentException("Invalid model assignment")

/** Explicit local chat choice, then the model of the chat's UIA, then the
 * device default. For a [newChat] without [uiaId] the device's UIA counts.
 * Split only once because provider model names can contain slashes. */
internal fun effectiveLocalModel(
    store: ProviderStore,
    sessionId: String? = null,
    pendingSelection: String? = null,
    newChat: Boolean = false,
    uiaId: String? = null,
): Pair<String?, String?> {
    val selection = when {
        sessionId != null -> store.effectiveChatModel(sessionId, null)
        pendingSelection != null -> pendingSelection
        newChat -> store.effectiveChatModel(null, uiaId)
        else -> null
    }
    if (selection != null) {
        val slash = selection.indexOf('/')
        if (!(slash > 0 && slash < selection.lastIndex)) throw ModelAssignmentInvalid()
        return selection.substring(0, slash) to selection.substring(slash + 1)
    }
    val info = store.homeInfo()
    return info.activeProvider to info.activeModel
}

@Composable
internal fun rememberLocalModelLabel(
    refresh: Int,
    sessionId: String? = null,
    pendingSelection: String? = null,
    newChat: Boolean = false,
    uiaId: String? = null,
): androidx.compose.runtime.State<String> {
    val context = LocalContext.current
    val placeholder = stringResource(R.string.live_chat_model)
    val revision = chatModelRevision()
    return key(refresh, sessionId, pendingSelection, newChat, uiaId, revision) {
        produceState(placeholder) {
            withCurrentChatModelLookup(
                revision = revision,
                currentRevision = { localChatModelRevision.value },
                current = { true },
                lookup = {
                    withContext(Dispatchers.IO) {
                        try {
                            val (provider, model) = ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)).use {
                                effectiveLocalModel(it, sessionId, pendingSelection, newChat, uiaId)
                            }
                            val base = localModelLabel(context, provider, model)
                            if (provider == "local-gguf" && localVisionLoaded(model)) {
                                context.getString(R.string.live_chat_vision_tag, base)
                            } else {
                                base
                            }
                        } catch (cancelled: CancellationException) {
                            throw cancelled
                        } catch (_: Exception) {
                            context.getString(R.string.live_chat_model)
                        }
                    }
                },
            ) { label -> value = label }
        }
    }
}

private class VisionOffer(val modelId: String, val addon: uniffi.harw_mobile_ffi.VisionAddon?)

/** Importiertes Modell ohne Projektor: "Projektor wählen" (Dateiauswahl, Prüfung, Neuaktivierung). */
@Composable
private fun rememberImportedProjectorHint(
    modelId: String,
    hasImages: Boolean,
    onActivated: () -> Unit,
): @Composable () -> Unit {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var error by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    val failure = localVisionFailure(context, modelId)
    val picker = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri: Uri? ->
        if (uri == null) return@rememberLauncherForActivityResult
        busy = true
        error = null
        scope.launch {
            try {
                val result = ModelImport(context.applicationContext, ModelStore(context.applicationContext))
                    .attachProjector(modelId, uri) {}
                if (result.info == null) {
                    error = result.message
                } else {
                    // The native chat cache notices projector changes on the next
                    // turn. A late picker result must not change the active route.
                    onActivated()
                }
            } catch (e: Exception) {
                error = e.message ?: context.getString(R.string.live_vision_import)
            } finally {
                busy = false
            }
        }
    }
    return {
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            if (failure != null) {
                Text(
                    stringResource(R.string.live_vision_invalid, failure),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                )
            }
            if (hasImages) {
                Text(
                    stringResource(R.string.live_vision_missing),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.error,
                )
            }
            OutlinedButton(enabled = !busy, onClick = { picker.launch(arrayOf("*/*")) }) { Text(stringResource(R.string.live_vision_choose)) }
            error?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error) }
        }
    }
}

/** Button "Bildverständnis laden" für das aktive On-Device-Modell ohne Projektor; lädt, zeigt Fortschritt, aktiviert neu. */
@Composable
internal fun rememberLocalVisionHint(
    hasImages: Boolean,
    refresh: Int,
    sessionId: String? = null,
    onActivated: () -> Unit,
): @Composable () -> Unit {
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    var tick by remember { mutableIntStateOf(0) }
    var error by remember { mutableStateOf<String?>(null) }
    val download by ModelDownloads.state.collectAsState()
    // Aktives Modell + Add-on; `null` = nichts anzubieten (kein Gerätemodell, kein Add-on, schon geladen).
    val offer by produceState<VisionOffer?>(null, refresh, tick, download, sessionId, chatModelRevision()) {
        value = withContext(Dispatchers.IO) {
            try {
                val (provider, id) = ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)).use {
                    effectiveLocalModel(it, sessionId)
                }
                if (provider != "local-gguf" || id.isNullOrBlank() || localModelSeesImages(context, id)) {
                    null
                } else {
                    val catalogAddon = uniffi.harw_mobile_ffi.visionCatalog().firstOrNull { id in it.modelIds }
                    if (catalogAddon != null || id.startsWith("own-")) VisionOffer(id, catalogAddon) else null
                }
            } catch (_: Exception) {
                null
            }
        }
    }
    val offered = offer ?: return {}
    val current = offered.addon
    if (current == null) {
        return rememberImportedProjectorHint(offered.modelId, hasImages, onActivated)
    }
    val fileId = current.file.id
    var lastFinished by remember { mutableStateOf<ModelDownloadState?>(null) }
    LaunchedEffect(download) {
        val d = download
        if (d is ModelDownloadState.Finished && d.modelId == fileId && d != lastFinished) {
            lastFinished = d
            when (val r = d.result) {
                is DownloadResult.Done -> {
                    // This add-on can be shared by several models. Reload the
                    // status without ever selecting a model for the owner.
                    error = null
                    onActivated()
                }
                is DownloadResult.Failed -> error = r.message
                is DownloadResult.NoSpace -> error = context.getString(R.string.live_vision_space)
                else -> Unit
            }
        }
    }
    fun start() {
        error = null
        when (ModelDownloads.start(context, fileId)) {
            StartResult.Started -> tick++
            StartResult.AlreadyRunning -> error = context.getString(R.string.live_vision_running)
            StartResult.Refused -> error = context.getString(R.string.live_vision_refused)
            StartResult.UnknownModel -> error = context.getString(R.string.live_vision_unknown)
        }
    }
    return {
        Column(verticalArrangement = Arrangement.spacedBy(4.dp)) {
            when {
                download is ModelDownloadState.Running && (download as ModelDownloadState.Running).modelId == fileId -> {
                    val run = download as ModelDownloadState.Running
                    if (run.phase == DownloadPhase.Verifying) {
                        LinearProgressIndicator(Modifier.fillMaxWidth())
                        Text(stringResource(R.string.live_vision_verify), style = MaterialTheme.typography.bodySmall)
                    } else {
                        LinearProgressIndicator(progress = { downloadFraction(run.done, run.total) }, modifier = Modifier.fillMaxWidth())
                        Text(
                            stringResource(R.string.live_vision_progress, downloadPercent(run.done, run.total).toString()),
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
                download is ModelDownloadState.WaitingForNetwork && (download as ModelDownloadState.WaitingForNetwork).modelId == fileId -> {
                    Text(stringResource(R.string.live_vision_wait), style = MaterialTheme.typography.bodySmall)
                    OutlinedButton(onClick = { start() }) { Text(stringResource(R.string.live_chat_resume)) }
                }
                else -> {
                    val failure = current.modelIds.firstNotNullOfOrNull { localVisionFailure(context, it) }
                    if (failure != null) {
                        Text(
                            stringResource(R.string.live_vision_invalid, failure),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                    if (hasImages) {
                        Text(
                            stringResource(R.string.live_vision_required),
                            style = MaterialTheme.typography.bodySmall,
                            color = MaterialTheme.colorScheme.error,
                        )
                    }
                    OutlinedButton(onClick = { start() }) {
                        Text(stringResource(R.string.live_vision_download, gb(current.file.sizeBytes.toLong())))
                    }
                }
            }
            error?.let { Text(it, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error) }
        }
    }
}

/** Zweistufige Auswahl für den On-Device-Host: erst Provider, dann dessen Modelle; gilt ab der nächsten Antwort. */
@Composable
internal fun LocalModelSheet(
    onChanged: () -> Unit,
    canChange: () -> Boolean = { true },
    sessionId: String? = null,
    pendingSelection: String? = null,
    newChat: Boolean = false,
    uiaId: String? = null,
    onPick: ((String?) -> Unit)? = null,
) {
    val scoped = sessionId != null || onPick != null
    val context = LocalContext.current
    val scope = rememberCoroutineScope()
    val files = context.filesDir.path
    var reload by remember { mutableIntStateOf(0) }
    var error by remember { mutableStateOf<String?>(null) }
    var provider by remember { mutableStateOf<String?>(null) }
    var busy by remember { mutableStateOf(false) }
    val localId = "local-gguf"
    class Provider(val id: String, val title: String, val defaultModel: String)
    class Option(val id: String, val title: String)
    val modelRevision = chatModelRevision()
    val overview by produceState<Triple<List<Provider>, String?, String?>?>(
        null, reload, sessionId, pendingSelection, newChat, uiaId, modelRevision,
    ) {
        value = withContext(Dispatchers.IO) {
            try {
                val (selection, cloud) = ProviderStore(files, AndroidPlatformKeystore(context)).use { store ->
                    effectiveLocalModel(store, sessionId, pendingSelection, newChat, uiaId) to
                        store.routes().filter { it.kind != ProviderKind.LOCAL_GGUF }
                            .map { Provider(it.id, it.id, it.defaultModel) }
                }
                val localModels = ModelManager(ModelStore(context.applicationContext)).local()
                    .filter { it.state == ModelFileState.COMPLETE }
                val local = if (localModels.isNotEmpty()) listOf(Provider(localId, context.getString(R.string.live_chat_device), "")) else emptyList()
                Triple(local + cloud, selection.first, selection.second)
            } catch (e: Exception) {
                error = if (e is ModelAssignmentInvalid) context.getString(R.string.chat_screen_model_assignment_invalid)
                    else e.message ?: context.getString(R.string.live_chat_provider_failed)
                Triple(emptyList(), null, null)
            }
        }
    }
    val manager = remember(context) { ModelManager(ModelStore(context.applicationContext)) }
    val activeLocal by produceState<uniffi.harw_mobile_ffi.LocalModel?>(null, overview, reload) {
        val modelId = overview?.takeIf { it.second == localId }?.third
        value = if (modelId == null) null else runCatching {
            manager.local().firstOrNull { it.id == modelId && it.state == ModelFileState.COMPLETE }
        }.getOrNull()
    }
    val projectorDownload by ModelDownloads.state.collectAsState()
    val options by key(provider, reload, modelRevision) {
        produceState<List<Option>?>(null) {
            val chosen = provider
            value = if (chosen == null) null else withContext(Dispatchers.IO) {
                try {
                    if (chosen == localId) {
                        ModelManager(ModelStore(context.applicationContext)).local()
                            .filter { it.state == ModelFileState.COMPLETE }
                            .map { Option(it.id, it.label.ifBlank { it.id }) }
                    } else {
                        ProviderStore(files, AndroidPlatformKeystore(context)).use { store ->
                            val default = store.routes().firstOrNull { it.id == chosen }?.defaultModel.orEmpty()
                            (store.routeModels(chosen) + listOfNotNull(default.takeIf { it.isNotBlank() }))
                                .distinct().map { Option(it, it) }
                        }
                    }
                } catch (e: CancellationException) {
                    throw e
                } catch (e: Exception) {
                    error = e.message ?: context.getString(R.string.live_chat_models_failed)
                    emptyList()
                }
            }
        }
    }
    Column(Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 6.dp), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        if (provider == null || provider == localId) activeLocal?.let { model ->
            ProjectorBlock(
                model, manager, projectorDownload, busy || !canChange(),
                requestDownload = { file -> if (canChange()) ModelDownloads.start(context, file) },
            )
        }

        Row(verticalAlignment = Alignment.CenterVertically) {
            Text(
                if (provider == null) stringResource(R.string.live_chat_choose_provider) else stringResource(R.string.live_chat_choose_model),
                style = MaterialTheme.typography.titleMedium,
                modifier = Modifier.weight(1f),
            )
            if (provider != null) TextButton(onClick = { provider = null; error = null }) { Text(stringResource(R.string.common_back)) }
        }
        Text(
            stringResource(R.string.live_chat_next_reply),
            style = MaterialTheme.typography.labelSmall,
            color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
        error?.let { StatusMessage(it, error = true) }
        if (scoped && provider == null) {
            TextButton(enabled = !busy && canChange(), onClick = {
                if (!canChange()) return@TextButton
                scope.launch {
                    busy = true
                    try {
                        if (sessionId != null) withContext(Dispatchers.IO) {
                            ProviderStore(files, AndroidPlatformKeystore(context)).use { it.setChatModel(sessionId, null) }
                            notifyChatModelChange()
                        }
                        if (canChange()) {
                            onPick?.invoke(null)
                            error = null
                            reload++
                            onChanged()
                        }
                    } catch (e: Exception) {
                        if (e is kotlinx.coroutines.CancellationException) throw e
                        error = e.message ?: context.getString(R.string.live_chat_default_failed)
                    } finally {
                        busy = false
                    }
                }
            }) { Text(stringResource(R.string.live_chat_profile_default)) }
        }
        val (providers, activeProvider, activeModel) = overview ?: Triple(emptyList(), null, null)
        if (provider == null) {
            if (overview == null) {
                CircularProgressIndicator()
            } else if (providers.isEmpty()) {
                StatusMessage(stringResource(R.string.live_chat_no_providers))
            } else {
                LazyColumn(Modifier.fillMaxWidth().heightIn(max = 420.dp)) {
                    items(providers, key = { it.id }) { item ->
                        Row(
                            Modifier.fillMaxWidth().clickable { provider = item.id; error = null }.padding(vertical = 10.dp),
                            verticalAlignment = Alignment.CenterVertically,
                        ) {
                            Column(Modifier.weight(1f)) {
                                Text(item.title, style = MaterialTheme.typography.bodyMedium)
                                if (item.id == activeProvider) {
                                    Text(
                                        stringResource(R.string.live_chat_active_model, activeModel.orEmpty()),
                                        style = MaterialTheme.typography.labelSmall,
                                        color = MaterialTheme.colorScheme.primary,
                                    )
                                }
                            }
                            Text(">")
                        }
                    }
                }
            }
        } else {
            val list = options
            if (list == null || busy) {
                CircularProgressIndicator()
            } else if (list.isEmpty()) {
                val settings = stringResource(R.string.settings_hub_title)
                if (provider == localId) {
                    val models = stringResource(R.string.settings_hub_local_models)
                    StatusMessage(stringResource(R.string.live_chat_missing_local, settings, models))
                } else {
                    val routes = stringResource(R.string.settings_hub_device_providers)
                    StatusMessage(
                        stringResource(R.string.live_chat_missing_api, settings, routes),
                    )
                }
            } else {
                val chosen = provider
                LazyColumn(Modifier.fillMaxWidth().heightIn(max = 420.dp)) {
                    items(list, key = { it.id }) { option ->
                        val active = chosen == activeProvider && option.id == activeModel
                        Row(
                            Modifier.fillMaxWidth()
                                .selectable(selected = active, role = Role.RadioButton) {
                                    if (!canChange()) return@selectable
                                    scope.launch {
                                        busy = true
                                        try {
                                            val selectedRoute = requireNotNull(chosen)
                                            val selection = "$selectedRoute/${option.id}"
                                            withContext(Dispatchers.IO) {
                                                if (scoped) {
                                                    if (selectedRoute == localId) {
                                                        uniffi.harw_mobile_ffi.configureLocalModelsDir(
                                                            files, ModelStore(context.applicationContext).modelsDir().path,
                                                        )
                                                    }
                                                    ProviderStore(files, AndroidPlatformKeystore(context)).use { store ->
                                                        if (sessionId != null) {
                                                            store.setChatModel(sessionId, selection)
                                                            notifyChatModelChange()
                                                        } else store.validateChatModel(selection)
                                                    }
                                                } else if (selectedRoute == localId) {
                                                    ModelManager(ModelStore(context.applicationContext)).useLocal(files, option.id)
                                                } else {
                                                    ProviderStore(files, AndroidPlatformKeystore(context)).use {
                                                        it.activateDeviceRoute(selectedRoute, option.id)
                                                    }
                                                }
                                            }
                                            if (canChange()) {
                                                onPick?.invoke(selection)
                                                error = null
                                                reload++
                                                onChanged()
                                            }
                                        } catch (e: Exception) {
                                            if (e is kotlinx.coroutines.CancellationException) throw e
                                            error = e.message ?: context.getString(R.string.live_chat_model_failed)
                                        } finally {
                                            busy = false
                                        }
                                    }
                                }
                                .padding(vertical = 8.dp),
                            verticalAlignment = Alignment.CenterVertically,
                            horizontalArrangement = Arrangement.spacedBy(8.dp),
                        ) {
                            RadioButton(selected = active, onClick = null)
                            Text(option.title, style = MaterialTheme.typography.bodyMedium, modifier = Modifier.weight(1f))
                        }
                    }
                }
            }
        }
    }
}
