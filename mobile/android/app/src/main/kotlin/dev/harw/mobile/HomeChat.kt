package dev.harw.mobile

import androidx.compose.animation.AnimatedVisibility
import androidx.compose.animation.ExitTransition
import androidx.compose.animation.expandVertically
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.PaddingValues
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.WindowInsetsSides
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.navigationBars
import androidx.compose.foundation.layout.only
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.width
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.KeyboardArrowDown
import androidx.compose.material.icons.outlined.Bookmarks
import androidx.compose.material.icons.outlined.FolderOpen
import androidx.compose.material.icons.outlined.PersonOutline
import androidx.compose.material.icons.outlined.Timer
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.ButtonDefaults
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.saveable.rememberSaveable
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.layout.onSizeChanged
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalWindowInfo
import androidx.compose.ui.res.painterResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.dp
import java.text.Normalizer
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileLocalMemoryProfile
import uniffi.harw_mobile_ffi.UiaProfile

/** Ordner-/Projektname aus freiem Text: Kleinbuchstaben, Umlaute aufgeloest, Rest als `-`, max. 40 Zeichen. */
internal fun slugify(text: String): String {
    val base = text.trim().lowercase()
        .replace("ä", "ae").replace("ö", "oe").replace("ü", "ue").replace("ß", "ss")
    val plain = Normalizer.normalize(base, Normalizer.Form.NFD).replace(Regex("\\p{M}+"), "")
    return plain.replace(Regex("[^a-z0-9]+"), "-").trim('-').take(40).trim('-')
}

/** Umschalter "Lokal | Cloud" am Kopf der Startliste. */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun BackendSwitch(local: Boolean, enabled: Boolean, onSelect: (Boolean) -> Unit, modifier: Modifier = Modifier) {
    Surface(
        modifier.fillMaxWidth(), shape = RoundedCornerShape(16.dp),
        color = MaterialTheme.colorScheme.surfaceContainerLow,
    ) {
        Row(Modifier.selectableGroup().padding(4.dp), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
            for (here in listOf(true, false)) {
                HarwSegment(
                    stringResource(if (here) R.string.directory_local else R.string.directory_cloud),
                    local == here, Modifier.weight(1f), enabled,
                ) { onSelect(here) }
            }
        }
    }
}

/**
 * Float shortcuts over the full-height directory and its project subviews.
 */
@Composable
internal fun HomeShortcutLayout(
    shortcuts: List<HomeShortcut>,
    onSettings: () -> Unit,
    onNewSession: () -> Unit,
    onPersonalUia: () -> Unit,
    onLocalAssistant: () -> Unit,
    onLibrary: () -> Unit = {},
    onCloudLibrary: () -> Unit = {},
    onCloudFiles: () -> Unit = {},
    onOperatorCommands: () -> Unit = {},
    onRemoteTerminal: () -> Unit = {},
    onTemporaryChat: (() -> Unit)? = null,
    menuExpanded: Boolean,
    onMenuExpandedChange: (Boolean) -> Unit,
    content: @Composable (Modifier) -> Unit,
) {
    val density = LocalDensity.current
    var toolbarBottom by remember(density, shortcuts.isNotEmpty()) { mutableStateOf(24.dp) }
    Box(Modifier.fillMaxSize()) {
        CompositionLocalProvider(LocalHomeListBottom provides toolbarBottom) {
            content(Modifier.fillMaxSize())
        }
        if (shortcuts.isNotEmpty()) {
            HomeShortcutStack(
                shortcuts, onSettings, onNewSession, onPersonalUia, onLocalAssistant,
                onLibrary, onCloudLibrary, onCloudFiles, onOperatorCommands, onRemoteTerminal, onTemporaryChat,
                expanded = menuExpanded,
                onExpandedChange = onMenuExpandedChange,
                modifier = Modifier.align(Alignment.BottomEnd)
                    .onSizeChanged { size ->
                        if (!menuExpanded) toolbarBottom = with(density) { size.height.toDp() } + 12.dp
                    }
                    .windowInsetsPadding(WindowInsets.navigationBars.only(WindowInsetsSides.Bottom))
                    .padding(start = pageInset, end = pageInset, bottom = 12.dp),
            )
        }
    }
}

@Composable
private fun HomeShortcutStack(
    shortcuts: List<HomeShortcut>,
    onSettings: () -> Unit,
    onNewSession: () -> Unit,
    onPersonalUia: () -> Unit,
    onLocalAssistant: () -> Unit,
    onLibrary: () -> Unit,
    onCloudLibrary: () -> Unit,
    onCloudFiles: () -> Unit,
    onOperatorCommands: () -> Unit,
    onRemoteTerminal: () -> Unit,
    onTemporaryChat: (() -> Unit)?,
    expanded: Boolean,
    onExpandedChange: (Boolean) -> Unit,
    modifier: Modifier,
) {
    val menu = HomeShortcutButton(R.drawable.hero_bars_3, stringResource(R.string.home_quick_actions))
    val newSession = HomeShortcutButton(R.drawable.hero_plus, stringResource(R.string.directory_new_session))
    val newSessionShortcut = shortcuts.firstOrNull { it.action == HomeAction.NewSession }
    val menuButtons = shortcuts.mapNotNull { shortcut ->
        val button = when (shortcut.action) {
            HomeAction.LocalAssistant -> HomeShortcutButton(
                R.drawable.hero_sparkles,
                stringResource(R.string.unified_home_private_chats),
                detail = shortcut.mode?.let { stringResource(it.label) },
                onClick = onLocalAssistant,
            )
            HomeAction.PersonalUia -> HomeShortcutButton(
                R.drawable.hero_sparkles,
                shortcut.displayName ?: stringResource(R.string.personal_uia_title),
                detail = listOfNotNull(
                    shortcut.mode?.let { stringResource(it.label) },
                    shortcut.badge?.let { stringResource(R.string.uia_inbox_unread, it.unread.toString()) },
                ).joinToString(" · ").ifEmpty { null },
                badge = shortcut.badge,
                onClick = onPersonalUia,
            )
            HomeAction.Settings -> HomeShortcutButton(
                R.drawable.hero_cog_6_tooth, stringResource(R.string.directory_settings), onClick = onSettings,
            )
            HomeAction.Library -> HomeShortcutButton(
                R.drawable.hero_bookmark_square,
                stringResource(R.string.directory_library),
                stringResource(if (shortcut.enabled) R.string.directory_local_encrypted else R.string.directory_local_profile_only),
                onClick = onLibrary,
            )
            HomeAction.CloudLibrary -> HomeShortcutButton(
                R.drawable.hero_bookmark_square,
                stringResource(R.string.directory_cloud_library),
                cloudShortcutDetail(shortcut, R.string.directory_on_gateway),
                onClick = onCloudLibrary,
            )
            HomeAction.CloudFiles -> HomeShortcutButton(
                R.drawable.hero_folder, stringResource(R.string.cloud_files_shortcut), onClick = onCloudFiles,
            )
            HomeAction.OperatorCommands -> HomeShortcutButton(
                R.drawable.hero_clipboard_document_list,
                stringResource(R.string.operator_commands_shortcut),
                onClick = onOperatorCommands,
            )
            HomeAction.RemoteTerminal -> HomeShortcutButton(
                R.drawable.hero_command_line, stringResource(R.string.remote_terminal_shortcut), onClick = onRemoteTerminal,
            )
            HomeAction.NewSession -> null
        }
        button?.copy(enabled = shortcut.enabled)
    } + listOfNotNull(
        onTemporaryChat?.let {
            HomeShortcutButton(
                R.drawable.hero_sparkles,
                stringResource(R.string.temporary_chat_title),
                stringResource(R.string.temporary_chat_shortcut_detail),
                onClick = it,
            )
        },
    )
    val allButtons = menuButtons + listOf(menu, newSession)
    val menuOpen = expanded && menuButtons.isNotEmpty()
    val typography = MaterialTheme.typography
    val textMeasurer = rememberTextMeasurer(cacheSize = 16)
    val buttonHeight: Dp
    val buttonWidth: Dp
    val collapseWidth = 48.dp
    val buttonSpacing = 8.dp
    with(LocalDensity.current) {
        buttonHeight = maxOf(48.dp, typography.labelLarge.lineHeight.toDp() + typography.labelSmall.lineHeight.toDp() + 8.dp)
        val textWidth = allButtons.maxOf { button ->
            val labelWidth = textMeasurer.measure(button.label, typography.labelLarge, maxLines = 1).size.width
            val detailWidth = button.detail?.let {
                textMeasurer.measure(it, typography.labelSmall, maxLines = 1).size.width
            } ?: 0
            maxOf(labelWidth, detailWidth)
        }.toDp()
        val newSessionWidth = textMeasurer.measure(newSession.label, typography.labelLarge, maxLines = 1).size.width.toDp()
        // Reserve space in both states so the stack's leading edge stays put when the menu opens.
        val rowWidth = newSessionWidth + collapseWidth + buttonSpacing
        buttonWidth = maxOf(textWidth, rowWidth) + HomeShortcutLabelPadding * 2 + HomeShortcutButtonPadding * 2
    }
    Column(
        modifier.width(buttonWidth),
        horizontalAlignment = Alignment.End,
        verticalArrangement = Arrangement.spacedBy(buttonSpacing),
    ) {
        if (menuButtons.isNotEmpty()) {
            Box(Modifier.weight(1f, fill = false), contentAlignment = Alignment.BottomEnd) {
                if (!menuOpen) {
                    HomeAccentShortcut(buttonHeight, { onExpandedChange(true) }, enabled = true) {
                        HomeShortcutLabel(menu.icon, menu.label)
                    }
                }
                this@Column.AnimatedVisibility(
                    visible = menuOpen,
                    enter = expandVertically(expandFrom = Alignment.Bottom),
                    exit = ExitTransition.None,
                ) {
                    HomeShortcutMenu(menuButtons, buttonHeight)
                }
            }
        }
        if (newSessionShortcut != null || menuOpen) {
            Row(
                Modifier.fillMaxWidth(),
                horizontalArrangement = Arrangement.spacedBy(buttonSpacing, Alignment.End),
            ) {
                if (newSessionShortcut != null) {
                    HomeAccentShortcut(buttonHeight, onNewSession, newSessionShortcut.enabled, Modifier.weight(1f)) {
                        HomeShortcutLabel(newSession.icon, newSession.label)
                    }
                }
                if (menuOpen) {
                    HomeAccentShortcut(buttonHeight, { onExpandedChange(false) }, enabled = true, Modifier.width(collapseWidth)) {
                        Icon(
                            Icons.Filled.KeyboardArrowDown,
                            contentDescription = stringResource(R.string.home_collapse_menu),
                            modifier = Modifier.size(HomeShortcutIconSize),
                        )
                    }
                }
            }
        }
    }
}

private data class HomeShortcutButton(
    val icon: Int,
    val label: String,
    val detail: String? = null,
    val enabled: Boolean = true,
    val onClick: () -> Unit = {},
    val badge: PersonalUiaBadge? = null,
)

private val HomeShortcutIconSize = 22.dp
private val HomeShortcutLabelPadding = HomeShortcutIconSize + 6.dp
private val HomeShortcutButtonPadding = 10.dp

@Composable
private fun HomeShortcutMenu(
    buttons: List<HomeShortcutButton>,
    buttonHeight: Dp,
) {
    Column(
        Modifier.fillMaxWidth()
            .verticalScroll(rememberScrollState(), reverseScrolling = true),
        verticalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        for (button in buttons) {
            HomeAccentShortcut(buttonHeight, button.onClick, button.enabled) {
                HomeShortcutLabel(button.icon, button.label, button.detail, button.badge)
            }
        }
    }
}

@Composable
private fun HomeAccentShortcut(
    height: Dp,
    onClick: () -> Unit,
    enabled: Boolean,
    modifier: Modifier = Modifier.fillMaxWidth(),
    content: @Composable RowScope.() -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Button(
        onClick = onClick,
        modifier = modifier.height(height),
        enabled = enabled,
        shape = RoundedCornerShape(18.dp),
        contentPadding = PaddingValues(horizontal = HomeShortcutButtonPadding, vertical = 4.dp),
        colors = ButtonDefaults.buttonColors(
            containerColor = colors.harwAccentButtonContainer(true),
            contentColor = colors.harwAccentButtonContent(true),
            disabledContainerColor = colors.harwAccentButtonContainer(false),
            disabledContentColor = colors.harwAccentButtonContent(false),
        ),
        content = content,
    )
}

@Composable
private fun cloudShortcutDetail(shortcut: HomeShortcut, ready: Int): String = stringResource(
    when (shortcut.cloudState) {
        CloudShortcutState.Disconnected -> R.string.directory_gateway_disconnected
        CloudShortcutState.Unsupported -> R.string.directory_gateway_feature_unavailable
        CloudShortcutState.Available, null -> ready
    },
)

@Composable
private fun HomeShortcutLabel(
    icon: Int,
    label: String,
    detail: String? = null,
    badge: PersonalUiaBadge? = null,
) {
    Box(Modifier.fillMaxWidth(), contentAlignment = Alignment.Center) {
        if (badge != null) PersonalUiaAvatar(badge, Modifier.align(Alignment.CenterStart).size(HomeShortcutIconSize))
        else Icon(
            painterResource(icon),
            contentDescription = null,
            modifier = Modifier.align(Alignment.CenterStart).size(HomeShortcutIconSize),
        )
        Column(
            Modifier.padding(horizontal = HomeShortcutLabelPadding),
            horizontalAlignment = Alignment.CenterHorizontally,
        ) {
            Text(label, style = MaterialTheme.typography.labelLarge, maxLines = 1,
                overflow = TextOverflow.Ellipsis, textAlign = TextAlign.Center)
            detail?.let {
                Text(it, style = MaterialTheme.typography.labelSmall, maxLines = 1,
                    overflow = TextOverflow.Ellipsis, textAlign = TextAlign.Center)
            }
        }
    }
}

/** Entwurf eines noch nicht gesendeten neuen Chats; die Session entsteht erst mit der ersten Nachricht. */
internal data class NewChatDraft(
    val local: Boolean,
    /** `null` = neues Projekt zum Thema der ersten Nachricht. */
    val projectKey: String? = null,
    /** Selected route for this draft only; null inherits the host/profile default. */
    val model: String? = null,
    val uiaId: String? = null,
    val text: String = "",
    val images: List<DraftImage> = emptyList(),
    val error: String? = null,
    val draftId: String = java.util.UUID.randomUUID().toString(),
    val operatorCommandOwner: ChatFileOwner? = null,
    /** Only for a local chat. Stored with the session before its first message. */
    val memoryProfile: MobileLocalMemoryProfile = MobileLocalMemoryProfile.LOCAL_INDEPENDENT,
) {
    fun targets(localBackend: Boolean): Boolean =
        local == localBackend && (uiaId == null || (local && uiaId.isNotBlank()))

    fun uiaReady(profiles: List<UiaProfile>?): Boolean =
        uiaId == null || (local && uiaId.isNotBlank() && profiles?.count { it.id == uiaId } == 1)
}

internal class LocalUiaDraftReview(val uiaId: String, val draft: NewChatDraft)

internal data class DraftUiaOption(val id: String, val name: String, val ordinal: Int?, val effective: Boolean)

/** Match the directory's numbering while keeping the explicit ID ahead of project and profile defaults. */
internal fun draftUiaOptions(
    profiles: List<UiaProfile>,
    explicit: String?,
    inherited: String?,
    unnamed: String,
): List<DraftUiaOption> {
    val choices = localPersonalUiaChoices(profiles)
    val names = choices.map { it.name.ifBlank { unnamed } }
    val ordinals = personalUiaNameOrdinals(names, choices.map { it.id })
    return choices.mapIndexed { index, profile ->
        DraftUiaOption(profile.id, names[index], ordinals[index], profile.id == (explicit ?: inherited))
    }
}

@Composable
internal fun DraftUiaOption.label(): String = personalUiaChoiceLabel(name, ordinal)

/**
 * Neuer Chat: die normale Unterhaltungsansicht als Entwurf. Oben Lokal|Cloud und Modell, in der Mitte die
 * Projektwahl, unten der gewohnte Eingabebereich. Die Session wird erst beim ersten Senden angelegt.
 */
@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun NewChatScreen(
    window: HarwWindowModel,
    fileSlot: ChatFileSlot,
    draft: NewChatDraft,
    targetState: WorkspaceState,
    cloudState: WorkspaceState,
    connection: HarwConnection,
    onBack: () -> Unit,
    onSwitch: (Boolean) -> Unit,
    onProject: (String?) -> Unit,
    onModel: (String?) -> Unit,
    onUia: (String?) -> Unit,
    onEdit: (String) -> Unit,
    onAttach: (DraftImage) -> DraftImageAdd,
    onDetach: (Int) -> Unit,
    onImageError: (String) -> Unit,
    onStartLocal: () -> Unit,
    onSend: () -> Unit,
    onTemporaryChat: () -> Unit = {},
    onMemoryProfile: ((MobileLocalMemoryProfile) -> Unit)? = null,
) {
    var menu by rememberSaveable { mutableStateOf(false) }
    var modelsOpen by rememberSaveable { mutableStateOf(false) }
    var agentsOpen by rememberSaveable { mutableStateOf(false) }
    var memoryOpen by remember(draft.draftId) { mutableStateOf(false) }
    val context = androidx.compose.ui.platform.LocalContext.current
    val busy = targetState.creating
    var refreshUias by remember(draft.draftId) { mutableIntStateOf(0) }
    val modelRevision = chatModelRevision(draft.local)
    val agents by key(draft.draftId, draft.projectKey, draft.uiaId, targetState.generation, refreshUias, modelRevision) {
        produceState<Pair<List<UiaProfile>, String?>?>(null) {
            if (draft.local) value = kotlinx.coroutines.withContext(kotlinx.coroutines.Dispatchers.IO) {
                runCatching {
                    uniffi.harw_mobile_ffi.UiaStore(context.filesDir.path).use { store ->
                        val profiles = store.listUias()
                        val inherited = if (draft.uiaId != null) null else {
                            draft.projectKey?.takeIf { it != NoProjectKey }?.let { store.projectDefaultUia(it)?.id }
                                ?: profiles.firstOrNull { it.active }?.id
                        }
                        profiles to inherited
                    }
                }.getOrElse { emptyList<UiaProfile>() to null }
            }
        }
    }
    // The model that will really answer: the pick for this draft, or the one of its UIA.
    val localLabel = if (draft.local) rememberLocalModelLabel(
        0, pendingSelection = draft.model, newChat = true, uiaId = draft.uiaId ?: agents?.second,
    ).value else ""
    val uiaReady = draft.uiaReady(agents?.first)
    val missingUia = !uiaReady && agents != null
    val real = targetState.projects.filter { it.projectKey != NoProjectKey }
    val choice = draft.projectKey
    val topicMode = choice == null
    val imagesSupported by produceState(false, targetState.online, targetState.generation, draft.local) {
        value = targetState.online && connection.supportsImages()
    }
    val manage = cloudState.manage
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(title = stringResource(R.string.directory_new_chat), onBack = onBack) { ConnectionBadge(targetState) }
        if (modelsOpen) {
            ModalBottomSheet(
                onDismissRequest = { modelsOpen = false },
                sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
            ) {
                if (draft.local) {
                    LocalModelSheet(
                        onChanged = {},
                        canChange = { !connection.state.value.creating && connection.state.value.local },
                        pendingSelection = draft.model,
                        newChat = true,
                        uiaId = draft.uiaId ?: agents?.second,
                        onPick = { onModel(it); modelsOpen = false },
                    )
                } else {
                    ModelSwitchSheet(
                        cloudState, connection, "", true,
                        pending = draft.model,
                        onPick = { onModel(it); modelsOpen = false },
                    )
                }
            }
        }
        Column(
            Modifier.weight(1f).fillMaxWidth().verticalScroll(rememberScrollState())
                .padding(horizontal = pageInset, vertical = 12.dp),
            verticalArrangement = Arrangement.spacedBy(12.dp),
        ) {
            if (draft.operatorCommandOwner == null) {
                BackendSwitch(local = draft.local, enabled = !busy, onSelect = onSwitch)
            } else {
                Text(
                    "${stringResource(R.string.operator_commands_review_target)} · ${draft.operatorCommandOwner.profile?.serverNodeId.orEmpty()}",
                    Modifier.padding(vertical = 6.dp),
                )
            }
            ChatOptionGroup {
                if (draft.local) {
                    ChatChoice(
                        Icons.Outlined.Tune, stringResource(R.string.chat_quick_picker_model), localLabel,
                        enabled = !busy,
                    ) { modelsOpen = true }
                    val unnamed = stringResource(R.string.personal_uia_unnamed_local_definition)
                    val options = remember(agents, draft.uiaId, unnamed) {
                        draftUiaOptions(agents?.first.orEmpty(), draft.uiaId, agents?.second, unnamed)
                    }
                    val selectedAgent = options.firstOrNull { it.effective }
                    Box {
                        ChatChoice(
                            Icons.Outlined.PersonOutline, "UIA",
                            selectedAgent?.label() ?: stringResource(R.string.personal_uia_inherit_default),
                            enabled = !busy && (missingUia || agents?.first?.isNotEmpty() == true),
                        ) { agentsOpen = true }
                        DropdownMenu(expanded = agentsOpen && draft.local, onDismissRequest = { agentsOpen = false }) {
                            if (missingUia) {
                                DropdownMenuItem(text = { Text(stringResource(R.string.unified_home_refresh)) }, onClick = {
                                    agentsOpen = false
                                    refreshUias++
                                })
                            }
                            DropdownMenuItem(text = {
                                val label = stringResource(R.string.personal_uia_inherit_default)
                                Text(if (draft.uiaId == null) "✓ $label" else label)
                            }, onClick = {
                                onUia(null)
                                agentsOpen = false
                            })
                            options.forEach { agent ->
                                DropdownMenuItem(text = {
                                    PersonalUiaChoiceText(agent.name, agent.ordinal, selected = agent.id == draft.uiaId)
                                }, onClick = {
                                    onUia(agent.id)
                                    agentsOpen = false
                                })
                            }
                        }
                    }
                    if (onMemoryProfile != null) {
                        ChatChoice(
                            Icons.Outlined.Bookmarks, stringResource(R.string.device_memory_button),
                            stringResource(if (draft.memoryProfile == MobileLocalMemoryProfile.NO_MEMORY)
                                R.string.uia_memory_profile_choose_none else R.string.uia_memory_profile_local_choice),
                            enabled = !busy,
                        ) { memoryOpen = true }
                        if (memoryOpen) LocalMemoryProfileDialog(
                            current = draft.memoryProfile,
                            target = DeviceMemoryTarget.NewChat(draft.model, draft.uiaId ?: agents?.second),
                            enabled = !busy,
                            onChoose = { profile ->
                                if (profile == MobileLocalMemoryProfile.NO_MEMORY) window.deviceMemory.clear(fileSlot)
                                onMemoryProfile(profile)
                                memoryOpen = false
                            },
                            onTemporary = {
                                memoryOpen = false
                                onTemporaryChat()
                            },
                            onDismiss = { memoryOpen = false },
                        )
                    }
                    if (missingUia) StatusMessage(stringResource(R.string.chat_local_uia_missing), Modifier.padding(horizontal = cardInset), error = true)
                } else {
                    val block = modelChipBlock(manage.support, true)?.let { stringResource(it) }
                    val catalog = manage.modelCatalogFor(null)
                    ChatChoice(
                        Icons.Outlined.Tune, stringResource(R.string.chat_quick_picker_model),
                        draft.model ?: modelChipLabel(null, catalog?.liveModel, catalog?.liveProvider)
                            ?: stringResource(R.string.live_chat_model),
                        enabled = block == null && !busy,
                    ) { modelsOpen = true }
                    block?.let {
                        Text(it, Modifier.padding(horizontal = cardInset), style = MaterialTheme.typography.labelSmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
                    }
                }
                Box {
                    ChatChoice(
                        Icons.Outlined.FolderOpen, stringResource(R.string.directory_project),
                        real.firstOrNull { it.projectKey == choice }?.displayLabel() ?: stringResource(R.string.chat_project_auto),
                        detail = stringResource(if (topicMode) R.string.directory_topic_explain else R.string.directory_chosen_explain),
                        enabled = !busy,
                    ) { menu = true }
                    DropdownMenu(expanded = menu, onDismissRequest = { menu = false }) {
                        DropdownMenuItem(
                            text = { Text(stringResource(R.string.directory_topic_project)) },
                            onClick = { onProject(null); menu = false },
                        )
                        for (project in real) {
                            DropdownMenuItem(
                                text = { Text(project.displayLabel()) },
                                onClick = { onProject(project.projectKey); menu = false },
                            )
                        }
                    }
                }
            }
            if (targetState.projectsLoaded && !targetState.projectsSupported) {
                Text(
                    stringResource(R.string.directory_projects_unsupported),
                    style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                )
            }
            if (!targetState.online) {
                val detail = targetState.detail.takeIf {
                    draft.local && targetState.phase == uniffi.harw_mobile_ffi.ConnectionPhase.FAILED
                }
                StatusMessage(
                    detail ?: stringResource(if (draft.local) R.string.directory_local_offline else R.string.directory_cloud_offline),
                    error = true,
                )
                if (draft.local) {
                    OutlinedButton(enabled = targetState.canStartLocalChatHost(), onClick = onStartLocal) {
                        Text(stringResource(R.string.directory_start_local_host))
                    }
                }
            }
            if (draft.operatorCommandOwner == null && !busy) {
                ChatOptionGroup {
                    ChatChoice(
                        Icons.Outlined.Timer, stringResource(R.string.temporary_chat_title),
                        detail = stringResource(R.string.temporary_chat_entry_detail), onClick = onTemporaryChat,
                    )
                }
            }
        }
        val fileComposer = chatFileComposer(window, connection, targetState, fileSlot) {
            val current = window.newChat
            current?.draftId == draft.draftId && current.local == draft.local && !connection.state.value.creating
        }
        val hasImages = draft.images.isNotEmpty()
        val effectiveUia = draft.uiaId ?: agents?.second
        val windowFocused = LocalWindowInfo.current.isWindowFocused
        val phoneImageTarget by key(draft.draftId, draft.local, modelRevision) {
            produceState<ChatImageTarget?>(null, hasImages, draft.model, effectiveUia, windowFocused) {
                value = if (draft.local && hasImages) {
                    readPhoneImageTarget(context, pending = draft.model, uiaId = effectiveUia)
                } else null
            }
        }
        val imageTarget = when {
            !hasImages -> null
            draft.local -> phoneImageTarget
            else -> newServerChatImageTarget(manage, draft.model)
        }
        val imageScope = rememberCoroutineScope()
        var imageWarning by remember(fileSlot, targetState.generation) { mutableStateOf<ChatImageTarget?>(null) }
        var checkingImages by remember(fileSlot, targetState.generation) { mutableStateOf(false) }
        val canSend = targetState.online && targetState.canCreate && !busy && draft.targets(targetState.local) && uiaReady &&
            (draft.operatorCommandOwner == null || draft.operatorCommandOwner == ChatFileOwner.of(targetState))

        // Checked once here, before the session exists; the queued first message is not checked again.
        fun requestSend() {
            if (checkingImages) return
            if (!hasImages) {
                onSend()
            } else if (!draft.local) {
                val target = newServerChatImageTarget(connection.state.value.manage, draft.model)
                if (target.refusesImages) imageWarning = target else onSend()
            } else {
                val currentFiles = window.chatFiles[fileSlot]
                checkingImages = true
                imageScope.launch {
                    try {
                        val target = readPhoneImageTarget(context, pending = draft.model, uiaId = effectiveUia)
                        if (window.newChat != draft || window.chatFiles[fileSlot] != currentFiles) return@launch
                        if (target.refusesImages) {
                            imageWarning = target
                        } else {
                            onSend()
                        }
                    } finally { checkingImages = false }
                }
            }
        }
        imageWarning?.let { target ->
            val canChooseModel = draft.local || modelChipBlock(manage.support, true) == null
            ChatImageWarningDialog(
                target,
                onChooseModel = if (canChooseModel) ({
                    imageWarning = null
                    modelsOpen = true
                }) else null,
                // A new chat has no settings sheet yet.
                onOpenSettings = null,
                onSendAnyway = if (target.canSendAnyway && canSend) ({
                    imageWarning = null
                    onSend()
                }) else null,
                onCancel = { imageWarning = null },
            )
        }
        PromptComposer(
            files = fileComposer,
            attachmentIdentity = listOf(fileSlot, targetState.generation),
            galleryOwnerCurrent = fileComposer.current,
            draft = SessionDraft(text = draft.text, images = draft.images, error = draft.error, sending = busy),
            enabled = !busy,
            canSend = canSend && !checkingImages,
            busy = busy || checkingImages,
            hint = stringResource(R.string.chat_message_hint),
            onEdit = onEdit,
            onReview = {},
            onSend = ::requestSend,
            onDiscard = {},
            onAttachImage = if (imagesSupported) onAttach else null,
            onDetachImage = onDetach,
            onImageError = onImageError,
            beforeInput = { toolsOpen ->
                if (draft.local && draft.memoryProfile != MobileLocalMemoryProfile.NO_MEMORY) {
                    DeviceMemoryComposerBar(
                        window.deviceMemory, fileSlot, DeviceMemoryTarget.NewChat(draft.model, effectiveUia),
                        enabled = !busy, showPicker = toolsOpen,
                    )
                }
                if (imageTarget != null) ChatImageTargetLine(imageTarget)
            },
        )
    }
}

/** Dialog stringResource(R.string.directory_new_project): fragt einen Namen, legt ihn an oder erklaert, warum der Server das nicht kann. */
@Composable
internal fun NewProjectDialog(
    busy: Boolean,
    onDismiss: () -> Unit,
    onCreate: (String, (String?) -> Unit) -> Unit,
) {
    var name by remember { mutableStateOf("") }
    var error by remember { mutableStateOf<String?>(null) }
    var working by remember { mutableStateOf(false) }
    AlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(R.string.directory_new_project)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                OutlinedTextField(
                    value = name,
                    onValueChange = { name = it; error = null },
                    singleLine = true,
                    label = { Text(stringResource(R.string.directory_project_name)) },
                    supportingText = { Text(stringResource(R.string.directory_project_key, slugify(name).ifBlank { "–" })) },
                    modifier = Modifier.fillMaxWidth(),
                )
                error?.let { Text(it, color = MaterialTheme.colorScheme.error, style = MaterialTheme.typography.bodySmall) }
            }
        },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.directory_cancel)) } },
        confirmButton = {
            Button(
                enabled = !busy && !working && slugify(name).isNotBlank(),
                onClick = {
                    working = true
                    onCreate(name) { failure ->
                        working = false
                        if (failure == null) onDismiss() else error = failure
                    }
                },
            ) { Text(stringResource(R.string.directory_create)) }
        },
    )
}
