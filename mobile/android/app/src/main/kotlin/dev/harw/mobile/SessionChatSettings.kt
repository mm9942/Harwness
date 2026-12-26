package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.outlined.Settings
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.AssistChip
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.HorizontalDivider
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
import kotlinx.coroutines.launch
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileSession

/** [Agents] is the UIA page, [ChatAgent] the agent that does the work. */
private enum class ChatSettingsPage { Overview, Agents, ChatAgent, Models }

internal data class ChatQuickChoice(
    val name: String? = null,
    val enabled: Boolean = false,
    val whyDisabled: String? = null,
)

/** Only presentation state and callbacks. Both buttons use the existing picker pages. */
internal class ChatQuickPickers {
    var agent by mutableStateOf(ChatQuickChoice())
        private set
    var model by mutableStateOf(ChatQuickChoice())
        private set
    /** How full the context is; null while unknown. */
    var contextPercent by mutableStateOf<Int?>(null)
    private var showAgent: () -> Unit = {}
    private var showModel: () -> Unit = {}

    fun publish(agent: ChatQuickChoice, model: ChatQuickChoice, onAgent: () -> Unit, onModel: () -> Unit) {
        showAgent = onAgent
        showModel = onModel
        this.agent = agent
        this.model = model
    }

    var openSettings: (() -> Unit)? by mutableStateOf(null)

    /** The agent of the chat, not its UIA. Null while unknown or not supported; the button is then hidden. */
    var chatAgent by mutableStateOf<ChatQuickChoice?>(null)
    var openChatAgent: (() -> Unit)? by mutableStateOf(null)

    fun openAgent() { if (agent.enabled) showAgent() }
    fun openModel() { if (model.enabled) showModel() }
}

@Composable
internal fun ChatQuickPickerRow(pickers: ChatQuickPickers, local: Boolean) {
    val chatAgent = pickers.chatAgent
    val uiaButton: @Composable (Modifier) -> Unit = { modifier ->
        ChatQuickPickerButton("UIA", pickers.agent, pickers::openAgent, modifier)
    }
    val agentButton: @Composable (Modifier) -> Unit = { modifier ->
        ChatQuickPickerButton(
            stringResource(R.string.agent_start_button), chatAgent ?: ChatQuickChoice(),
            { pickers.openChatAgent?.invoke() }, modifier,
        )
    }
    val modelButton: @Composable (Modifier) -> Unit = { modifier ->
        ChatQuickPickerButton(stringResource(R.string.chat_quick_picker_model),
            pickers.model, pickers::openModel, modifier)
    }
    val settingsButton: @Composable (Modifier) -> Unit = { modifier ->
        val open = pickers.openSettings
        ChatQuickPickerButton(
            stringResource(R.string.chat_quick_picker_settings),
            ChatQuickChoice(
                pickers.contextPercent?.let { stringResource(R.string.chat_budget_percent_short, it.toString()) },
                enabled = open != null,
            ),
            { open?.invoke() }, modifier,
        )
    }
    val buttons = listOfNotNull(
        uiaButton.takeIf { local }, agentButton.takeIf { chatAgent != null }, modelButton, settingsButton,
    )
    val scale = LocalConfiguration.current.fontScale.coerceAtLeast(1f)
    val spacing = Arrangement.spacedBy(6.dp)
    BoxWithConstraints(Modifier.fillMaxWidth()) {
        val columns = when {
            maxWidth >= 148.dp * scale * buttons.size -> buttons.size
            maxWidth >= 240.dp * scale -> 2
            else -> 1
        }
        Column(Modifier.fillMaxWidth(), verticalArrangement = spacing) {
            for (line in buttons.chunked(columns)) {
                Row(Modifier.fillMaxWidth(), horizontalArrangement = spacing) {
                    for (button in line) button(Modifier.weight(1f))
                }
            }
        }
    }
}

@Composable
private fun ChatQuickPickerButton(
    title: String,
    choice: ChatQuickChoice,
    onClick: () -> Unit,
    modifier: Modifier,
) {
    val label = choice.name?.takeIf { it.isNotBlank() }?.let { "$title · $it" } ?: title
    val colors = MaterialTheme.colorScheme
    Surface(
        color = colors.surfaceContainer,
        contentColor = if (choice.enabled) colors.onSurface else colors.onSurfaceVariant,
        shape = RoundedCornerShape(14.dp),
        modifier = modifier.heightIn(min = 48.dp)
            .clickable(enabled = choice.enabled, role = Role.Button, onClick = onClick)
            .semantics(mergeDescendants = true) {
                if (!choice.enabled && choice.whyDisabled != null) stateDescription = choice.whyDisabled
            },
    ) {
        Box(Modifier.padding(horizontal = 8.dp, vertical = 5.dp), contentAlignment = Alignment.CenterStart) {
            Text(label, style = MaterialTheme.typography.labelLarge, maxLines = 2, overflow = TextOverflow.Ellipsis)
        }
    }
}

/** Presentation-only bridge; the conversation still performs every exact archive check. */
internal class ChatArchiveMenuEntry {
    val quickPickers = ChatQuickPickers()
    var available by mutableStateOf(false)
        private set
    var enabled by mutableStateOf(false)
        private set
    private var action: (() -> Unit)? = null

    fun publish(action: (() -> Unit)?, opening: Boolean = false) {
        this.action = action
        available = action != null
        enabled = available && !opening
    }

    fun open() {
        if (enabled) action?.invoke()
    }
}

@Composable
internal fun SessionChatSettings(
    state: WorkspaceState,
    window: HarwWindowModel,
    sessionId: String,
    session: MobileSession?,
    connection: HarwConnection,
    agentVersion: Int,
    archiveMenu: ChatArchiveMenuEntry,
    onAppSettings: (() -> Unit)? = null,
    onAgentChanged: () -> Unit,
) {
    // Outside the key: an uncertain result must stay visible after a reconnect.
    val budget = rememberChatBudgetState(connection, sessionId)
    LaunchedEffect(budget, state.online, state.generation) {
        budget.connectionChanged(state.online, state.generation)
    }
    val server = (LocalContext.current.applicationContext as? HarwApplication)?.existingConnection
    val handOff = if (state.local) remember(sessionId) { HandOffDesk.of(sessionId) } else null
    var handOffOpen by remember(sessionId) { mutableStateOf(false) }
    if (handOff != null) {
        DisposableEffect(sessionId) { onDispose { HandOffDesk.release(sessionId) } }
        // No navigation leads from here to a server chat, so the result only names it.
        if (handOffOpen && server != null) {
            HandOffDialog(server, handOff, onOpenChat = null, onDismiss = { handOffOpen = false })
        }
    }
    key(connection, sessionId, sessionHomeScope(state), state.generation) {
        ScopedChatSettings(
            state, window, sessionId, session, connection, budget, agentVersion, archiveMenu,
            server, handOff, onHandOff = { handOffOpen = true },
            onAppSettings = onAppSettings, onAgentChanged = onAgentChanged,
        )
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun ScopedChatSettings(
    state: WorkspaceState,
    window: HarwWindowModel,
    sessionId: String,
    session: MobileSession?,
    connection: HarwConnection,
    budget: ChatBudgetState,
    agentVersion: Int,
    archiveMenu: ChatArchiveMenuEntry,
    server: HarwConnection?,
    handOff: HandOffState?,
    onHandOff: () -> Unit,
    onAppSettings: (() -> Unit)?,
    onAgentChanged: () -> Unit,
) {
    val ctx = LocalContext.current
    val chatWindow = state.windows[sessionId]
    val generation = chatWindow?.generation?.takeIf { state.online && it == state.generation }
    val active = generation != null && chatWindow?.snapshot?.online == true
    val chatVisionScope = sessionHomeScope(state)
    val chatVisionOverrides = remember(ctx) { ChatVisionOverrides(ctx) }
    val chatVisionKey = chatVisionOverrides.key(chatVisionScope, sessionId)
    val chatVisionOverride = rememberChatVisionOverride(chatVisionOverrides, chatVisionKey)
    var visionPolicyOpen by remember(connection, chatVisionKey, state.generation) { mutableStateOf(false) }
    var visionDialog by remember(connection, sessionId, chatVisionScope, state.generation) {
        mutableStateOf<VisionDescriptionMode?>(null)
    }
    var requestedVisionFallback by remember(connection, sessionId, chatVisionScope, state.generation) {
        mutableStateOf<ConfiguredVisionFallbackInvite?>(null)
    }
    val openManualVisionApi: () -> Unit = {
        requestedVisionFallback = null
        visionDialog = VisionDescriptionMode.Api
    }
    val openConfiguredVisionApi: (ConfiguredVisionFallbackInvite) -> Unit = { invite ->
        requestedVisionFallback = invite
        visionDialog = VisionDescriptionMode.Api
    }
    var apiImageEditOpen by remember(connection, sessionId, chatVisionScope, state.generation) {
        mutableStateOf(false)
    }
    val isCurrentImageEditChat = {
        val latest = connection.state.value
        val latestWindow = latest.windows[sessionId]
        active && chatVisionScope != null && generation != null && window.sessionId == sessionId &&
            latest.online && latest.generation == generation && sessionHomeScope(latest) == chatVisionScope &&
            latestWindow?.generation == generation && latestWindow?.snapshot?.online == true
    }
    LaunchedEffect(active) {
        if (!active) apiImageEditOpen = false
    }
    val globalVisionMode = rememberVisionDescriptionMode(ctx)
    val visionMode = chatVisionOverride ?: globalVisionMode
    val deviceVision = remember(ctx) { (ctx.applicationContext as? HarwApplication)?.localConnection }
    val deviceVisionState = deviceVision?.state?.collectAsState()?.value
    val localVisionReady = deviceVisionState?.online == true
    var page by remember { mutableStateOf<ChatSettingsPage?>(null) }
    val ownerStatusTarget = remember(
        connection, sessionId, state.profile, state.deviceNodeId, state.activeRoute,
        state.sessionResetEpoch, generation, active, chatWindow?.snapshot?.sessionId,
        chatWindow?.snapshot?.approvalVisit, page,
    ) {
        if (active && page == ChatSettingsPage.Overview) connection.ownerStatusTarget(sessionId)
        else null
    }
    val openOverview = remember { { page = ChatSettingsPage.Overview } }
    var localModelRefresh by remember { mutableIntStateOf(0) }
    // Both only increase, so the sum changes with either a new model or a new UIA of this chat.
    val localModelKey = localModelRefresh + agentVersion
    val pickerProject = window.projectKey
    val currentPickerTarget = {
        val latest = connection.state.value
        window.sessionId == sessionId && window.projectKey == pickerProject &&
            latest.local == state.local && !latest.stopping &&
            latest.generation == state.generation && latest.profile == state.profile &&
            latest.deviceNodeId == state.deviceNodeId && sessionHomeScope(latest) == chatVisionScope
    }
    val localAgent = if (state.local) {
        rememberChatAgentControl(sessionId, window.projectKey, agentVersion, currentPickerTarget, onAgentChanged)
    } else null
    val localModelLabel = if (state.local) rememberLocalModelLabel(localModelKey, sessionId = sessionId).value else null
    val sessionCatalog = state.manage.catalog?.takeIf { state.manage.catalogSessionId == sessionId }
    val placeholder = stringResource(R.string.live_chat_model)
    val cloudModelLabel = modelChipLabel(session?.model, sessionCatalog?.liveModel, sessionCatalog?.liveProvider)
    val modelBlock = if (state.local) null else modelChipBlock(state.manage.support, active)?.let { stringResource(it) }
    val openAgents = {
        if (currentPickerTarget() && localAgent?.canChoose == true) page = ChatSettingsPage.Agents
    }
    val canChangeModel = {
        val latest = connection.state.value
        val view = latest.windows[sessionId]
        val live = latest.online && latest.generation != null && view?.generation == latest.generation &&
            view?.snapshot?.online == true
        currentPickerTarget() && (latest.local || modelChipBlock(latest.manage.support, live) == null)
    }
    val openModels = { if (canChangeModel()) page = ChatSettingsPage.Models }
    val blockedAgent = stringResource(
        if (state.local) R.string.chat_quick_picker_uia_unavailable else R.string.chat_quick_picker_uia_local_only,
    )
    val blockedModel = stringResource(R.string.chat_quick_picker_model_unavailable)
    val visit = state.overviewVisit()
    val scope = rememberCoroutineScope()
    val agentChoice = rememberAgentChoice(connection, visit, page != null)
    val agentStatus = remember(agentChoice.offer, agentChoice.loadError, sessionId) {
        agentChoiceStatus(agentChoice.offer, agentChoice.loadError, sessionId)
    }
    val chosenAgent = selectedAgent(agentChoice.offer, sessionId)
    val standardAgent = stringResource(R.string.agent_start_standard)
    // Null also hides the button on hosts without a choice.
    val quickAgent = when (agentStatus) {
        is AgentChoiceStatus.Ready -> ChatQuickChoice(agentStatus.selected ?: standardAgent, enabled = true)
        is AgentChoiceStatus.Failed -> ChatQuickChoice(enabled = true)
        else -> null
    }
    val openChatAgent = remember { { page = ChatSettingsPage.ChatAgent } }
    val onDevice = rememberRunsOnDevice(state.local, sessionId, localModelKey)
    val serverState = server?.state?.collectAsState()?.value
    val handOffEntry: @Composable () -> Unit = {
        if (handOff != null) {
            if (onDevice == true) AgentStartNote(stringResource(R.string.agent_start_on_device))
            HandOffButton(serverState, handOff) {
                page = null
                onHandOff()
            }
        }
    }
    SideEffect {
        archiveMenu.quickPickers.openSettings = openOverview
        archiveMenu.quickPickers.chatAgent = quickAgent
        archiveMenu.quickPickers.openChatAgent = openChatAgent.takeIf { quickAgent != null }
        archiveMenu.quickPickers.contextPercent =
            contextFillPercent(currentTurnContext(state, sessionId), budget.data?.windowTokens)
        archiveMenu.quickPickers.publish(
            ChatQuickChoice(localAgent?.selectedName, localAgent?.canChoose == true, blockedAgent),
            ChatQuickChoice((localModelLabel ?: cloudModelLabel).takeUnless { it == placeholder },
                modelBlock == null, modelBlock ?: blockedModel),
            openAgents, openModels,
        )
    }
    DisposableEffect(archiveMenu.quickPickers) {
        onDispose {
            archiveMenu.quickPickers.openSettings = null
            archiveMenu.quickPickers.chatAgent = null
            archiveMenu.quickPickers.openChatAgent = null
            archiveMenu.quickPickers.contextPercent = null
            archiveMenu.quickPickers.publish(ChatQuickChoice(), ChatQuickChoice(), {}, {})
        }
    }
    // Keep launcher and download completion alive when the settings sheet is hidden.
    val localVisionHint = if (state.local) {
        rememberLocalVisionHint(window.draft(ChatFileSlot(ChatFileOwner.of(state), sessionId)).images.isNotEmpty(), localModelKey, sessionId = sessionId) { localModelRefresh++ }
    } else null

    IconButton(onClick = { page = ChatSettingsPage.Overview }) {
        Icon(Icons.Outlined.Tune, contentDescription = stringResource(R.string.chat_screen_settings))
    }
    if (page != null) {
        ModalBottomSheet(
            onDismissRequest = { page = null },
            sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
        ) {
            if (page == ChatSettingsPage.Models) {
                Row(
                    Modifier.fillMaxWidth().padding(horizontal = pageInset),
                    horizontalArrangement = Arrangement.SpaceBetween,
                    verticalAlignment = Alignment.CenterVertically,
                ) {
                    Text(stringResource(R.string.chat_screen_settings), style = MaterialTheme.typography.titleMedium)
                    TextButton(onClick = { page = ChatSettingsPage.Overview }) { Text(stringResource(R.string.chat_screen_overview)) }
                }
                if (state.local) LocalModelSheet(onChanged = { localModelRefresh++ }, canChange = canChangeModel, sessionId = sessionId)
                else ModelSwitchSheet(state, connection, sessionId, active, canChange = canChangeModel)
            } else if (page == ChatSettingsPage.Agents) {
                Column(Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = pageInset)) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text("UIA", Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                        TextButton(onClick = { page = ChatSettingsPage.Overview }) { Text(stringResource(R.string.chat_screen_overview)) }
                    }
                    if (localAgent?.canChoose == true) localAgent.choices { page = null }
                }
            } else if (page == ChatSettingsPage.ChatAgent) {
                Column(
                    Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = pageInset),
                    verticalArrangement = Arrangement.spacedBy(6.dp),
                ) {
                    Row(verticalAlignment = Alignment.CenterVertically) {
                        Text(stringResource(R.string.agent_start_of_chat), Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                        TextButton(onClick = { page = ChatSettingsPage.Overview }) { Text(stringResource(R.string.chat_screen_overview)) }
                    }
                    AgentStartNote(stringResource(R.string.agent_start_of_chat_note))
                    if (onDevice == true) handOffEntry()
                    if (visit == null) {
                        StatusMessage(stringResource(
                            if (state.local) R.string.overview_offline_local else R.string.overview_offline_gateway,
                        ))
                    } else {
                        if (agentChoice.selecting) StatusMessage(stringResource(R.string.agent_start_changing))
                        agentChoice.notice?.let { AgentChoiceNoticeMessage(it) }
                        // The list stays visible, but it may be older than the last choice.
                        if (agentStatus !is AgentChoiceStatus.Failed) agentChoice.loadError?.let {
                            StatusMessage(it, error = true)
                            TextButton(onClick = agentChoice::reload) { Text(stringResource(R.string.agent_start_retry)) }
                        }
                        val canSelect = !agentChoice.selecting && agentStatus != AgentChoiceStatus.Unsupported
                        AgentChoiceList(
                            status = agentStatus,
                            selected = chosenAgent,
                            enabled = canSelect && onDevice != true,
                            // Also with a model of this phone, so that an earlier choice can be taken back.
                            standardEnabled = canSelect,
                            onRetry = agentChoice::reload,
                            onSelect = { if (currentPickerTarget()) agentChoice.select(scope, connection, sessionId, it) },
                        )
                    }
                }
            } else {
                Column(
                    Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 8.dp),
                    verticalArrangement = Arrangement.spacedBy(4.dp),
                ) {
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        Text(
                            stringResource(R.string.chat_screen_settings), Modifier.weight(1f),
                            style = MaterialTheme.typography.titleLarge,
                        )
                        if (onAppSettings != null) IconButton(onClick = {
                            page = null
                            onAppSettings()
                        }) { Icon(Icons.Outlined.Settings, stringResource(R.string.directory_settings)) }
                    }
                    if (state.local) {
                        AssistChip(
                            onClick = openModels,
                            label = { Text(localModelLabel ?: placeholder, maxLines = 1, overflow = TextOverflow.Ellipsis) },
                        )
                        if (localAgent?.canChoose == true) {
                            AssistChip(
                                onClick = openAgents,
                                label = { Text(localAgent.selectedName?.let { "UIA · $it" } ?: "UIA",
                                    maxLines = 1, overflow = TextOverflow.Ellipsis) },
                            )
                        }
                        localVisionHint?.invoke()
                        LocalChatVisionPolicy(sessionId, canChangeModel)
                    } else if (state.manage.support != null) {
                        AssistChip(
                            onClick = openModels,
                            enabled = modelBlock == null,
                            label = {
                                Text(
                                    cloudModelLabel ?: placeholder,
                                    maxLines = 1, overflow = TextOverflow.Ellipsis,
                                )
                            },
                        )
                        modelBlock?.let {
                            Text(it, style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                        }
                    }
                    HorizontalDivider()
                    Text(stringResource(R.string.agent_start_of_chat), style = MaterialTheme.typography.titleSmall)
                    OutlinedButton(
                        onClick = openChatAgent,
                        enabled = visit != null && agentStatus != AgentChoiceStatus.Unsupported,
                    ) {
                        Text(
                            when {
                                visit == null -> stringResource(R.string.agent_start_button)
                                agentStatus == AgentChoiceStatus.Loading -> stringResource(R.string.agent_start_loading)
                                agentStatus is AgentChoiceStatus.Ready || agentStatus == AgentChoiceStatus.Empty ->
                                    chosenAgent ?: standardAgent
                                else -> stringResource(R.string.agent_start_button)
                            },
                            maxLines = 1, overflow = TextOverflow.Ellipsis,
                        )
                    }
                    when {
                        visit == null -> AgentStartNote(stringResource(
                            if (state.local) R.string.overview_offline_local else R.string.overview_offline_gateway,
                        ))
                        agentStatus == AgentChoiceStatus.Unsupported ->
                            AgentStartNote(stringResource(R.string.agent_start_unsupported))
                        agentStatus is AgentChoiceStatus.Failed -> AgentStartNote(agentStatus.text)
                    }
                    AgentStartNote(stringResource(R.string.agent_start_of_chat_note))
                    handOffEntry()
                    HorizontalDivider()
                    ChatContextBudgetPanel(connection, state, sessionId, budget, active) {
                        page == ChatSettingsPage.Overview && currentPickerTarget()
                    }
                    HorizontalDivider()
                    TextButton(onClick = {
                        if (currentPickerTarget()) {
                            page = null
                            requestedVisionFallback = null
                            visionDialog = visionMode
                        }
                    }) { Text(stringResource(R.string.chat_screen_image_description, visionMode.visionDisplayName())) }
                    Text(stringResource(R.string.image_tool_separate_note),
                        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    if (chatVisionKey != null) {
                        TextButton(onClick = {
                            page = null
                            visionPolicyOpen = true
                        }) { Text(stringResource(R.string.chat_screen_image_mode_for_chat)) }
                    }
                    TextButton(
                        enabled = active && chatVisionScope != null,
                        onClick = {
                            page = null
                            if (isCurrentImageEditChat()) apiImageEditOpen = true
                        },
                    ) { Text(stringResource(R.string.chat_screen_edit_image_device_api)) }
                    SessionBoardAction(connection, state, sessionId, pickerProject) {
                        page == ChatSettingsPage.Overview && currentPickerTarget()
                    }
                    if (ownerStatusTarget != null) {
                        HorizontalDivider()
                        key(ownerStatusTarget) {
                            OwnerStatusAction(ownerStatusTarget, connection) {
                                window.sessionId == sessionId && page == ChatSettingsPage.Overview
                            }
                        }
                    }
                    if (archiveMenu.available) {
                        HorizontalDivider()
                        TextButton(enabled = archiveMenu.enabled, onClick = {
                            page = null
                            archiveMenu.open()
                        }) { Text(stringResource(R.string.chat_history_archive)) }
                    }
                }
            }
        }
    }
    if (visionPolicyOpen && chatVisionKey != null) {
        ChatVisionOverrideDialog(
            global = globalVisionMode,
            current = chatVisionOverride,
            onSelect = { mode ->
                if (window.sessionId == sessionId &&
                    sessionHomeScope(connection.state.value) == chatVisionScope &&
                    connection.state.value.generation == state.generation
                ) {
                    chatVisionOverrides.write(chatVisionKey, mode)
                }
                visionPolicyOpen = false
            },
            onClose = { visionPolicyOpen = false },
        )
    }
    when (visionDialog) {
        VisionDescriptionMode.Api -> {
            // Server chats pass null: that model runs on the server and this phone has no route to it.
            val chatModel = rememberChatVisionModel(sessionId, state.local)
            if (chatModel != null) ApiVisionDialog(
                isCurrent = { visionDialog == VisionDescriptionMode.Api && currentPickerTarget() },
                onClose = { visionDialog = null },
                onUseLocal = {
                    requestedVisionFallback = null
                    visionDialog = VisionDescriptionMode.Local
                },
                fallbackInvite = requestedVisionFallback,
                preferred = chatModel.selection,
            )
        }
        VisionDescriptionMode.Local -> {
            if (deviceVision != null && localVisionReady) {
                key(deviceVisionState?.generation) {
                    LocalVisionDialog(
                        deviceVision,
                        onClose = { visionDialog = null },
                        onUseApi = openManualVisionApi,
                        onConfiguredApi = openConfiguredVisionApi,
                    )
                }
            } else {
                AlertDialog(
                    onDismissRequest = { visionDialog = null },
                    title = { Text(stringResource(R.string.chat_screen_local_analysis_unavailable_title)) },
                    text = {
                        Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
                            Text(stringResource(R.string.chat_screen_local_analysis_unavailable_body))
                            LocalVisionApiAlternative(openConfiguredVisionApi, openManualVisionApi)
                        }
                    },
                    confirmButton = { TextButton(onClick = { visionDialog = null }) { Text(stringResource(R.string.chat_screen_close)) } },
                )
            }
        }
        null -> Unit
    }
    if (active && apiImageEditOpen && chatVisionScope != null) {
        ApiImageEditDialog(isCurrentChat = isCurrentImageEditChat, onClose = { apiImageEditOpen = false })
    }
}

/** The actual GGUF chat input mode, not the separate manual description tool. */
@Composable
private fun LocalChatVisionPolicy(sessionId: String, canChange: () -> Boolean) {
    val context = LocalContext.current
    val scope = androidx.compose.runtime.rememberCoroutineScope()
    var reload by remember(sessionId) { mutableIntStateOf(0) }
    var busy by remember(sessionId) { mutableStateOf(false) }
    var error by remember(sessionId) { mutableStateOf<String?>(null) }
    val direct by androidx.compose.runtime.produceState<Boolean?>(null, sessionId, reload) {
        value = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
            try {
                uniffi.harw_mobile_ffi.ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context))
                    .chatDirectVision(sessionId)
            } catch (e: Exception) {
                if (e is kotlinx.coroutines.CancellationException) throw e
                error = e.message ?: context.getString(R.string.chat_screen_image_mode_read_failed)
                null
            }
        }
    }
    Text(stringResource(R.string.chat_screen_gguf_image_input), style = MaterialTheme.typography.titleSmall)
    TextButton(enabled = !busy && direct != null && canChange(), onClick = {
        val next = !(direct ?: return@TextButton)
        if (!canChange()) return@TextButton
        scope.launch {
            busy = true
            try {
                kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                    uniffi.harw_mobile_ffi.ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context))
                        .setChatDirectVision(sessionId, next)
                }
                error = null
                reload++
            } catch (e: Exception) {
                if (e is kotlinx.coroutines.CancellationException) throw e
                error = e.message ?: context.getString(R.string.chat_screen_image_mode_save_failed)
            } finally {
                busy = false
            }
        }
    }) {
        Text(when (direct) {
            true -> stringResource(R.string.chat_screen_direct_multimodal_switch)
            false -> stringResource(R.string.chat_screen_local_description_switch)
            null -> stringResource(R.string.chat_screen_image_mode_reading)
        })
    }
    Text(stringResource(R.string.image_tool_gguf_mode_note),
        style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
    error?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
}

/** The phone chat's own API model for the description tool. No selection for a server chat or a GGUF model. */
private class ChatVisionModel(val selection: Pair<String, String>?)

/** Null while reading, so the dialog never opens with a preselection that changes afterwards. */
@Composable
private fun rememberChatVisionModel(sessionId: String, local: Boolean): ChatVisionModel? {
    val context = LocalContext.current
    val model by androidx.compose.runtime.produceState<ChatVisionModel?>(
        if (local) null else ChatVisionModel(null), sessionId, local,
    ) {
        if (local) {
            value = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                try {
                    val (provider, id) = uniffi.harw_mobile_ffi.ProviderStore(
                        context.filesDir.path, AndroidPlatformKeystore(context),
                    ).use { effectiveLocalModel(it, sessionId) }
                    ChatVisionModel(if (provider != null && id != null && provider != "local-gguf") provider to id else null)
                } catch (e: Exception) {
                    if (e is kotlinx.coroutines.CancellationException) throw e
                    // Without a readable chat model the saved default applies.
                    ChatVisionModel(null)
                }
            }
        }
    }
    return model
}
