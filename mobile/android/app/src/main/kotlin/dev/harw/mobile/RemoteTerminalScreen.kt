package dev.harw.mobile

import android.os.SystemClock
import android.view.KeyEvent as AndroidKeyEvent
import androidx.activity.compose.BackHandler
import androidx.activity.compose.LocalActivity
import androidx.compose.animation.core.AnimationState
import androidx.compose.animation.core.animateDecay
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.exponentialDecay
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.clickable
import androidx.compose.foundation.combinedClickable
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.awaitEachGesture
import androidx.compose.foundation.gestures.awaitFirstDown
import androidx.compose.foundation.gestures.calculateZoom
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.interaction.MutableInteractionSource
import androidx.compose.foundation.interaction.PressInteraction
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.RowScope
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.imeAnimationTarget
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.relocation.BringIntoViewRequester
import androidx.compose.foundation.relocation.bringIntoViewRequester
import androidx.compose.foundation.shape.CircleShape
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.ArrowBack
import androidx.compose.material.icons.outlined.Add
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Dns
import androidx.compose.material.icons.outlined.Keyboard
import androidx.compose.material.icons.outlined.KeyboardHide
import androidx.compose.material.icons.outlined.Lock
import androidx.compose.material.icons.outlined.Terminal
import androidx.compose.material.icons.outlined.Warning
import androidx.compose.material3.Button
import androidx.compose.material3.CircularProgressIndicator
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.Icon
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.contentColorFor
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.SideEffect
import androidx.compose.runtime.derivedStateOf
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.structuralEqualityPolicy
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.graphics.TransformOrigin
import androidx.compose.ui.graphics.graphicsLayer
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.input.pointer.PointerEventPass
import androidx.compose.ui.input.pointer.PointerEventType
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.input.pointer.positionChange
import androidx.compose.ui.input.pointer.util.VelocityTracker
import androidx.compose.ui.input.pointer.util.addPointerInputChange
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.platform.LocalLayoutDirection
import androidx.compose.ui.platform.LocalViewConfiguration
import androidx.compose.ui.platform.ViewConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.CustomAccessibilityAction
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.customActions
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.semantics.selected
import androidx.compose.ui.semantics.stateDescription
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextLayoutResult
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.Dp
import androidx.compose.ui.unit.LayoutDirection
import androidx.compose.ui.unit.Velocity
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.ViewCompat
import androidx.core.view.WindowCompat
import androidx.core.view.WindowInsetsCompat
import androidx.core.view.WindowInsetsControllerCompat
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileTerminalCursorKey
import uniffi.harw_mobile_ffi.MobileTerminalPhase
import uniffi.harw_mobile_ffi.MobileTerminalProfile
import uniffi.harw_mobile_ffi.MobileTerminalRow
import uniffi.harw_mobile_ffi.MobileTerminalStatus
import uniffi.harw_mobile_ffi.ServerProfile

@Composable
internal fun RemoteTerminalScreen(
    visit: RemoteTerminalVisit,
    presenter: Any,
    volumeAction: (Int) -> TerminalVolumeAction,
    onVolumeHandler: (((Int) -> Boolean)?) -> Unit,
    onBack: () -> Unit,
    /** Opens Files on the host of a tab. A null folder is unknown. */
    onOpenFiles: ((sourceId: String, startDirectory: String?) -> Unit)? = null,
) {
    val current = remember(visit, presenter) { { visit.isPresentedBy(presenter) } }
    if (!current()) return
    val tab = visit.active
    // Keep the intended writer visible without covering the first line. Reserve
    // this same strip on the Open receipt and after the writer is attached.
    val targetBand = with(LocalDensity.current) { maxOf(16.dp, 16.sp.toDp()) + 8.dp }
    // Measure the opening grid in the same window geometry as an attached PTY.
    TerminalSystemBars()
    BackHandler(enabled = tab == null, onBack = onBack)
    val background = if (tab == null) MaterialTheme.colorScheme.background else TerminalBackground
    Column(Modifier.fillMaxSize().imePadding().background(background)) {
        if (tab == null) {
            BoxWithConstraints(Modifier.weight(1f).fillMaxWidth()) {
                val glyph = rememberTextMeasurer().measure(TerminalGlyphSample, style = terminalTextStyle(TerminalDefaultZoom))
                val bandPixels = with(LocalDensity.current) { targetBand.roundToPx() }
                val openingGrid = terminalGridForViewport(
                    constraints.maxWidth, (constraints.maxHeight - bandPixels).coerceAtLeast(0), glyph,
                )
                Column(Modifier.fillMaxSize()) {
                    HarwHeader(title = stringResource(R.string.remote_terminal_title), onBack = onBack) {}
                    TerminalTabRow(
                        visit, current,
                        Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 8.dp),
                    )
                    TerminalSources(visit, current, openingGrid, Modifier.weight(1f))
                }
                visit.plan?.let { plan -> TerminalOpenDialog(visit, current, plan, openingGrid) }
                TerminalLaunchStart(visit, current, tab = null, openingGrid)
            }
            visit.tabMenu?.let { menuTab ->
                TerminalTabMenu(visit, current, menuTab, active = false, onOpenFiles = onOpenFiles, onKeyboard = {})
            }
        } else {
            key(tab) {
                TerminalWindow(
                    visit, current, tab, volumeAction, onVolumeHandler, onBack, onOpenFiles, targetBand, Modifier.weight(1f),
                )
            }
            TerminalLaunchStart(visit, current, tab, openingGrid = null)
        }
    }
    visit.ending?.let { choice ->
        HarwAlertDialog(
            onDismissRequest = { if (current()) visit.dismissEnd() },
            title = { Text(stringResource(R.string.shell_end_confirm)) },
            text = { TerminalReceipt(choice.status) },
            dismissButton = { TextButton(onClick = { if (current()) visit.dismissEnd() }) { Text(stringResource(R.string.common_back)) } },
            confirmButton = { Button(onClick = { if (current()) visit.end(choice) }) { Text(stringResource(R.string.shell_end_this)) } },
        )
    }
    // A dialog takes the window focus, which can remove the tab row. So these belong here and not to a tab control.
    visit.endingTab?.let { ending ->
        HarwAlertDialog(
            onDismissRequest = { if (current()) visit.dismissTabEnd() },
            title = { Text(stringResource(R.string.shell_end_confirm)) },
            text = { TerminalReceipt(ending.status) },
            dismissButton = { TextButton(onClick = { if (current()) visit.dismissTabEnd() }) { Text(stringResource(R.string.common_back)) } },
            confirmButton = { Button(onClick = { if (current()) visit.endTab(ending) }) { Text(stringResource(R.string.shell_end_this)) } },
        )
    }
    visit.launch?.let { launch ->
        if (launch.failure != null || launch.detail || launch.choosesProfile || visit.choosesLaunchHost) {
            TerminalLaunchDialog(visit, current, launch)
        }
    }
}

/** Starts a resolved launch once its size is known. Beside an open terminal it takes that size and then adapts like any tab. */
@Composable
private fun TerminalLaunchStart(
    visit: RemoteTerminalVisit,
    current: () -> Boolean,
    tab: RemoteTerminalVisit.Tab?,
    openingGrid: TerminalGrid?,
) {
    val ready = visit.launchToStart ?: return
    LaunchedEffect(ready, tab, openingGrid) {
        delay(TerminalViewportSettleMillis)
        // Read the status only here. In the composition it would redraw the screen on every output.
        val grid = if (tab != null) TerminalGrid(tab.status.rows, tab.status.cols) else openingGrid
        if (grid != null && current()) visit.startLaunch(ready, grid)
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun TerminalTabMenu(
    visit: RemoteTerminalVisit,
    current: () -> Boolean,
    tab: RemoteTerminalVisit.Tab,
    active: Boolean,
    onOpenFiles: ((String, String?) -> Unit)?,
    onKeyboard: () -> Unit,
) {
    val clipboard = LocalClipboardManager.current
    val close = { if (current()) visit.dismissTabMenu() }
    ModalBottomSheet(
        onDismissRequest = close,
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
    ) {
        HarwDialogGestureBar()
        TerminalTabMenuBody(
            title = terminalTabLabel(tab),
            target = tab.receiptTarget,
            attached = active && tab.status.phase == MobileTerminalPhase.ATTACHED && tab.end == null,
            copyAllowed = active && tab.screen != null && visit.canRead(tab),
            filesAvailable = onOpenFiles != null,
            onClose = close,
            onAction = action@{ action ->
                if (!current() || visit.tabMenu !== tab) return@action
                visit.dismissTabMenu()
                when (action) {
                    TerminalMenuAction.Keyboard -> onKeyboard()
                    TerminalMenuAction.Detach -> visit.detach(tab)
                    TerminalMenuAction.Copy -> visit.copyText(tab)?.let { clipboard.setText(AnnotatedString(it)) }
                    TerminalMenuAction.Duplicate -> visit.duplicate(tab)
                    TerminalMenuAction.Files -> onOpenFiles?.invoke(tab.source.pin.serverNodeId, tab.status.startDirectory)
                    TerminalMenuAction.Disconnect -> visit.disconnect(tab)
                    TerminalMenuAction.End -> visit.requestTabEnd(tab)
                }
            },
        ) {
            TerminalReceipt(tab.status)
            tab.screen?.let { screen ->
                if (screen.scrollback > 0u) Text(stringResource(R.string.shell_scrollback, screen.scrollback.toString()))
            }
            if (tab.status.outputStart > 0uL) {
                Text(stringResource(R.string.remote_terminal_output_truncated, tab.status.outputStart.toString()))
            }
            displayedTerminalNotice(tab)?.let { Text(it, color = MaterialTheme.colorScheme.error) }
            val folder = tab.status.startDirectory
            Text(
                if (folder != null) stringResource(R.string.terminal_tab_folder, visibleOperatorCommandArgument(folder))
                else stringResource(R.string.terminal_tab_folder_unknown),
                style = MaterialTheme.typography.bodySmall,
            )
        }
    }
}

@Composable
private fun TerminalLaunchDialog(visit: RemoteTerminalVisit, current: () -> Boolean, launch: RemoteTerminalVisit.Launch) {
    val failure = launch.failure
    HarwAlertDialog(
        onDismissRequest = { if (current()) visit.dismissLaunch(launch) },
        title = { Text(stringResource(R.string.terminal_tab_new)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                launch.directory?.let {
                    Text(stringResource(R.string.terminal_tab_folder, visibleOperatorCommandArgument(it)))
                }
                if (failure != null) Text(stringResource(failure), color = MaterialTheme.colorScheme.error)
                else TerminalLaunchChoices(
                    launch, visit.pins, visit.choosesLaunchHost,
                    onHost = { if (current()) visit.chooseHost(launch, it, fromPicker = true) },
                    onProfile = { if (current()) visit.chooseProfile(launch, it) },
                )
            }
        },
        confirmButton = {
            TextButton(onClick = { if (current()) visit.dismissLaunch(launch) }) {
                Text(stringResource(if (failure != null || launch.starting) R.string.review_close else R.string.common_cancel))
            }
        },
    )
}

@Composable
internal fun TerminalLaunchChoices(
    launch: RemoteTerminalVisit.Launch,
    pins: List<ServerProfile>,
    choosingHost: Boolean,
    onHost: (ServerProfile) -> Unit,
    onProfile: (MobileTerminalProfile) -> Unit,
) {
    // Keep progress on the exact row that was tapped. A stale/replaced pin
    // can never inherit a launch, even when it has the same display label.
    when {
        launch.profiles.size > 1 -> {
            Text(stringResource(R.string.shell_profiles), style = MaterialTheme.typography.titleSmall)
            for (profile in launch.profiles) {
                TerminalProfileButton(profile, enabled = launch.choosesProfile, connecting = launch.profile === profile) {
                    onProfile(profile)
                }
            }
        }
        choosingHost || (launch.sourceId == null && launch.wanted == null &&
            pins.size > 1 && pins.any { it === launch.pin }) -> {
            Text(stringResource(R.string.terminal_tab_choose_host), style = MaterialTheme.typography.titleSmall)
            for (pin in pins) {
                TerminalTargetButton(terminalPinLabel(pin), Icons.Outlined.Dns, choosingHost, launch.pin === pin) {
                    onHost(pin)
                }
            }
        }
        else -> launch.connectionLabel()?.let { TerminalConnectingProfile(it) }
            ?: TerminalProgress(stringResource(R.string.terminal_tab_opening))
    }
}

@Composable
private fun TerminalProgress(label: String) {
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(12.dp)) {
        CircularProgressIndicator(modifier = Modifier.size(20.dp), strokeWidth = 2.dp)
        Text(label)
    }
}

private fun terminalPinLabel(pin: ServerProfile) =
    "${visibleOperatorCommandArgument(serverProfileLabel(pin.label))} · ${pin.serverNodeId}"

private fun RemoteTerminalVisit.Launch.connectionLabel(): String? {
    if (failure != null || choosesProfile) return null
    return profile?.let { "${it.id} · ${visibleOperatorCommandArgument(it.account)}" }
        ?: pin?.let(::terminalPinLabel)
}

@Composable
private fun terminalTabLabel(tab: RemoteTerminalVisit.Tab): String {
    val node = visibleOperatorCommandArgument(tab.key.node)
    val target = if (tab.receiptTarget.account == "root" && tab.receiptTarget.profile == "owner-root") {
        stringResource(R.string.terminal_tab_root_target, node)
    } else node
    return "${tab.number} · $target"
}

@Composable
private fun TerminalOpenDialog(visit: RemoteTerminalVisit, current: () -> Boolean, plan: RemoteTerminalVisit.Plan, viewport: TerminalGrid?) {
    val receipt = plan.receipt
    val ready = plan.grid.matchesOpenViewport(viewport)
    val currentViewport by rememberUpdatedState(viewport)
    LaunchedEffect(plan, viewport) {
        if (viewport != null && !ready) {
            delay(TerminalViewportSettleMillis)
            if (current() && currentViewport == viewport) visit.updateOpenViewport(plan, viewport)
        }
    }
    HarwAlertDialog(
        onDismissRequest = { if (current()) visit.dismissOpen(plan) },
        title = { Text(stringResource(R.string.shell_open_confirm)) },
        text = { Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(12.dp)) {
            if (receipt.profile == "owner-root" && receipt.account == "root") {
                Text(stringResource(R.string.owner_host_terminal_notice), color = MaterialTheme.colorScheme.error)
            }
            Text(stringResource(
                R.string.shell_open_detail, receipt.nodeId, visibleOperatorCommandArgument(receipt.account),
                receipt.profile, plan.grid.rows.toString(), plan.grid.cols.toString(), receipt.requestId,
            ))
            receipt.startDirectory?.let {
                Text(stringResource(R.string.terminal_tab_folder, visibleOperatorCommandArgument(it)))
            }
            if (!ready) Text(stringResource(R.string.remote_terminal_measuring_size))
        } },
        dismissButton = { TextButton(onClick = { if (current()) visit.dismissOpen(plan) }) { Text(stringResource(R.string.common_back)) } },
        confirmButton = {
            Button(enabled = ready, onClick = { if (current()) visit.open(plan, currentViewport) }) { Text(stringResource(R.string.shell_open)) }
        },
    )
}

@Composable
private fun TerminalSystemBars() {
    val activity = LocalActivity.current ?: return
    val configuration = LocalConfiguration.current
    val singleWindow = remember(activity, configuration) { !activity.isInMultiWindowMode }
    if (!singleWindow) return

    DisposableEffect(activity.window) {
        val window = activity.window
        val decor = window.decorView
        val controller = WindowCompat.getInsetsController(window, decor)
        val previousBehavior = controller.systemBarsBehavior
        val status = WindowInsetsCompat.Type.statusBars()
        val navigation = WindowInsetsCompat.Type.navigationBars()
        val priorInsets = ViewCompat.getRootWindowInsets(decor)
        val statusWasVisible = priorInsets?.isVisible(status) ?: true
        val navigationWasVisible = priorInsets?.isVisible(navigation) ?: true

        controller.systemBarsBehavior = WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE
        controller.hide(status or navigation)

        onDispose {
            controller.systemBarsBehavior = previousBehavior
            if (statusWasVisible) controller.show(status) else controller.hide(status)
            if (navigationWasVisible) controller.show(navigation) else controller.hide(navigation)
        }
    }
}

@Composable
private fun TerminalSources(visit: RemoteTerminalVisit, current: () -> Boolean, openingGrid: TerminalGrid?, modifier: Modifier) {
    var historyExpanded by remember(visit.selectedPin) { mutableStateOf(false) }
    val (currentChoices, history) = visit.choices.partition { choice ->
        when (choice.status.phase) {
            MobileTerminalPhase.ATTACHED, MobileTerminalPhase.DETACHED, MobileTerminalPhase.CLOSING -> true
            else -> false
        }
    }
    val knownReceipts = visit.choices.mapTo(mutableSetOf()) { it.status.requestId to it.status.profile }
    val unresolved = visit.receipts.filterNot { (it.requestId to it.profile) in knownReceipts }
    val historyCount = history.size + unresolved.size
    Column(
        modifier.fillMaxWidth().verticalScroll(rememberScrollState())
            .padding(start = pageInset, end = pageInset, top = 8.dp, bottom = 16.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text(stringResource(R.string.shell_source), style = MaterialTheme.typography.titleMedium)
        for (pin in visit.pins) {
            val label = terminalPinLabel(pin)
            if (visit.selectedPin === pin && !visit.connectingSource) Text(label, style = MaterialTheme.typography.titleSmall)
            else TerminalTargetButton(label, Icons.Outlined.Dns, enabled = !visit.busy, connecting = visit.selectedPin === pin) {
                if (current()) visit.selectSource(pin)
            }
        }
        if (visit.selectedPin != null) {
            if (!visit.connectingSource) TextButton(
                enabled = !visit.busy, onClick = { if (current()) visit.refresh() },
            ) { Text(stringResource(R.string.shell_refresh)) }
            if (visit.busy && !visit.connectingSource && visit.openingProfile == null) {
                Text(stringResource(R.string.shell_wait), style = MaterialTheme.typography.bodyMedium)
            }
        }
        visit.notice?.let { Text(stringResource(it)) }
        visit.resumeIssue?.let { issue ->
            val message = when (issue) {
                RemoteTerminalVisit.ResumeIssue.Missing -> R.string.remote_terminal_resume_missing
                RemoteTerminalVisit.ResumeIssue.WriterChanged -> R.string.remote_terminal_resume_writer_changed
                RemoteTerminalVisit.ResumeIssue.InputRegressed -> R.string.remote_terminal_resume_input_regressed
                RemoteTerminalVisit.ResumeIssue.AttachUnconfirmed -> R.string.remote_terminal_attach_unconfirmed
            }
            Text(stringResource(message), color = MaterialTheme.colorScheme.error)
        }
        visit.observed?.let { TerminalReceipt(it) }
        if (visit.profiles.isNotEmpty()) {
            HorizontalDivider()
            Text(stringResource(R.string.shell_profiles), style = MaterialTheme.typography.titleMedium)
            for (profile in visit.profiles) {
                TerminalProfileButton(
                    profile = profile, connecting = visit.openingProfile === profile,
                    enabled = !visit.busy && visit.hasTabRoom && openingGrid != null,
                ) {
                    if (current()) openingGrid?.let { visit.requestOpen(profile, it) }
                }
            }
        }
        if (currentChoices.isNotEmpty()) {
            HorizontalDivider()
            Text(stringResource(R.string.remote_terminal_current), style = MaterialTheme.typography.titleMedium)
            currentChoices.forEach { TerminalSourceChoice(visit, current, it) }
        }
        if (historyCount > 0) {
            HorizontalDivider()
            val label = if (historyExpanded) R.string.remote_terminal_hide_history else R.string.remote_terminal_show_history
            OutlinedButton(onClick = { historyExpanded = !historyExpanded }) { Text(stringResource(label, historyCount)) }
            if (historyExpanded) {
                history.forEach { TerminalSourceChoice(visit, current, it) }
                if (unresolved.isNotEmpty()) {
                    Text(stringResource(R.string.remote_terminal_unresolved_receipts), style = MaterialTheme.typography.bodyMedium)
                    for (receipt in unresolved) {
                        Text(
                            "${receipt.nodeId} · ${receipt.profile} · ${visibleOperatorCommandArgument(receipt.account)}\n${receipt.requestId}",
                            style = MaterialTheme.typography.bodySmall,
                        )
                    }
                }
            }
        }
        if (visit.tabs.size >= TerminalMaxTabs) Text(stringResource(R.string.shell_limit))
    }
}

@Composable
internal fun TerminalProfileButton(
    profile: MobileTerminalProfile, enabled: Boolean, connecting: Boolean, onClick: () -> Unit,
) {
    val target = "${profile.id} · ${visibleOperatorCommandArgument(profile.account)}"
    TerminalTargetButton(target, Icons.Outlined.Terminal, enabled, connecting, onClick)
}

@Composable
private fun TerminalTargetButton(
    target: String, icon: ImageVector, enabled: Boolean, connecting: Boolean, onClick: () -> Unit,
) {
    val width = Modifier.fillMaxWidth()
    if (connecting) {
        TerminalConnectingProfile(target, width)
        return
    }
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier = width, onClick = onClick, enabled = enabled, shape = RoundedCornerShape(12.dp),
        color = colors.harwAccentButtonContainer(enabled), contentColor = colors.harwAccentButtonContent(enabled),
    ) {
        Row(
            Modifier.heightIn(min = 48.dp).padding(horizontal = 14.dp, vertical = 9.dp),
            verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            Icon(icon, contentDescription = null, modifier = Modifier.size(18.dp))
            Text(target, style = MaterialTheme.typography.labelLarge)
        }
    }
}

@Composable
internal fun TerminalConnectingProfile(
    target: String, modifier: Modifier = Modifier.fillMaxWidth(), compact: Boolean = false,
) {
    Surface(
        // Keep the entire former button as the announced status, including
        // the space around its label. There is no second start action here.
        modifier = modifier.semantics(mergeDescendants = true) { liveRegion = LiveRegionMode.Polite },
        shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.harwAccentButtonContainer(true),
        contentColor = MaterialTheme.colorScheme.harwAccentButtonContent(true),
    ) {
        Row(
            (if (compact) Modifier.height(TerminalButtonHeight) else Modifier.heightIn(min = 48.dp))
                .padding(horizontal = 14.dp, vertical = if (compact) 0.dp else 9.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(10.dp),
        ) {
            CircularProgressIndicator(
                modifier = Modifier.size(18.dp), strokeWidth = 2.dp,
                color = MaterialTheme.colorScheme.harwAccentButtonContent(true),
            )
            Text(
                stringResource(R.string.terminal_tab_connecting) + " · " + target,
                style = MaterialTheme.typography.labelLarge,
                maxLines = if (compact) 1 else Int.MAX_VALUE,
                overflow = TextOverflow.Ellipsis,
            )
        }
    }
}

@Composable
private fun TerminalSourceChoice(visit: RemoteTerminalVisit, current: () -> Boolean, choice: RemoteTerminalVisit.Choice) {
    Column {
        TerminalReceipt(choice.status)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            val phase = choice.status.phase
            if (phase == MobileTerminalPhase.DETACHED) {
                OutlinedButton(onClick = { if (current()) visit.attach(choice) }, enabled = !visit.busy && visit.hasTabRoom) { Text(stringResource(R.string.shell_attach)) }
            }
            OutlinedButton(onClick = { if (current()) visit.lookup(choice) }, enabled = !visit.busy) { Text(stringResource(R.string.shell_status)) }
            if (phase == MobileTerminalPhase.ATTACHED || phase == MobileTerminalPhase.DETACHED) {
                TextButton(onClick = { if (current()) visit.requestEnd(choice) }, enabled = !visit.busy) { Text(stringResource(R.string.shell_end)) }
            }
        }
    }
}

@Composable
private fun TerminalReceipt(
    status: MobileTerminalStatus,
    modifier: Modifier = Modifier,
    onFieldLayout: (TerminalReceiptField, TextLayoutResult) -> Unit = { _, _ -> },
) {
    Column(modifier) {
        Text(
            "${status.nodeId} · ${visibleOperatorCommandArgument(status.account)} · ${status.profile}",
            style = MaterialTheme.typography.titleSmall,
            onTextLayout = { onFieldLayout(TerminalReceiptField.Target, it) },
        )
        Text(
            stringResource(R.string.shell_receipt, status.requestId), style = MaterialTheme.typography.bodySmall,
            onTextLayout = { onFieldLayout(TerminalReceiptField.Request, it) },
        )
        Text(
            stringResource(R.string.shell_writer, status.terminalId, status.writerEpoch.toString()),
            style = MaterialTheme.typography.bodySmall,
            onTextLayout = { onFieldLayout(TerminalReceiptField.Writer, it) },
        )
        val name = stringResource(when (status.phase) {
            MobileTerminalPhase.ATTACHED -> R.string.shell_attached
            MobileTerminalPhase.DETACHED -> R.string.shell_detached
            MobileTerminalPhase.CLOSING -> R.string.shell_closing
            MobileTerminalPhase.EXITED -> R.string.shell_exited
            MobileTerminalPhase.REVOKED -> R.string.shell_revoked
            MobileTerminalPhase.LOST -> R.string.shell_lost
            MobileTerminalPhase.UNKNOWN -> R.string.shell_unknown
        })
        val exit = status.exitCode?.let { " · " + stringResource(R.string.shell_exit, it.toString()) }.orEmpty()
        val signal = status.signal?.let { " · " + stringResource(R.string.shell_signal, it.toString()) }.orEmpty()
        Text(
            "$name · ${status.rows} × ${status.cols}$exit$signal",
            onTextLayout = { onFieldLayout(TerminalReceiptField.Size, it) },
        )
    }
}

@Composable
private fun TerminalTabRow(
    visit: RemoteTerminalVisit,
    current: () -> Boolean,
    modifier: Modifier = Modifier,
) {
    val launch = visit.launch?.takeIf { it.failure == null }
    val starting = launch?.connectionLabel()
    TerminalTabStrip(
        modifier = modifier, showingSources = visit.active == null, opening = launch != null, starting = starting,
        onSources = { if (current()) visit.showSources() }, onNew = { if (current()) visit.requestNew() },
    ) { tabWidth ->
        for (tab in visit.tabs) key(tab) {
            TerminalTabControl(visit, current, tab, tabWidth)
        }
    }
}

@Composable
internal fun TerminalTabStrip(
    modifier: Modifier, showingSources: Boolean, opening: Boolean, starting: String?,
    onSources: () -> Unit, onNew: () -> Unit, tabs: @Composable (Dp) -> Unit,
) {
    BoxWithConstraints(modifier) {
        // Keep both 48 dp controls and two 6 dp gaps outside the scrolling tabs.
        // A narrow split window or a connecting host needs the entire strip.
        val available = maxWidth - 108.dp
        val tabWidth = available.coerceIn(88.dp, 215.dp)
        val stripWidth = maxWidth
        val pinActions = !showingSources && starting == null && constraints.hasBoundedWidth && available >= 88.dp
        val stripScroll = rememberScrollState()
        val sessionScroll = rememberScrollState()
        val spacing = Arrangement.spacedBy(6.dp)
        val strip = when {
            pinActions -> Modifier.fillMaxWidth()
            constraints.hasBoundedWidth -> Modifier.horizontalScroll(stripScroll)
            else -> Modifier
        }
        Row(strip, horizontalArrangement = spacing) {
            val sources = stringResource(R.string.remote_terminal_sources)
            TerminalControl(
                sources, description = sources, selected = showingSources,
                icon = if (showingSources) null else Icons.Outlined.Dns, onClick = onSources,
            )
            if (showingSources) {
                tabs(tabWidth)
            } else {
                val sessions = if (pinActions) Modifier.weight(1f).horizontalScroll(sessionScroll) else Modifier
                Row(sessions, horizontalArrangement = spacing) { tabs(tabWidth) }
            }
            if (starting != null) {
                val reveal = remember { BringIntoViewRequester() }
                LaunchedEffect(starting) {
                    withFrameNanos { }
                    reveal.bringIntoView()
                }
                TerminalConnectingProfile(
                    starting,
                    Modifier.widthIn(max = stripWidth).bringIntoViewRequester(reveal)
                        .clickable(onClick = onNew, role = Role.Button),
                    compact = true,
                )
            } else TerminalControl(
                if (opening) "…" else "+",
                description = stringResource(if (opening) R.string.terminal_tab_opening else R.string.terminal_tab_new),
                icon = if (opening) null else Icons.Outlined.Add,
                onClick = onNew,
            )
        }
    }
}

private val TerminalButtonHeight = 40.dp
private val TerminalRowPadding = 3.dp

/** One tab. Its label opens the tab, or its menu on a long press. The open tab also has the button that ends its session. */
@Composable
private fun TerminalTabControl(
    visit: RemoteTerminalVisit,
    current: () -> Boolean,
    tab: RemoteTerminalVisit.Tab,
    tabWidth: Dp,
) {
    val selected = visit.active === tab
    val selectedLabel = stringResource(if (selected) R.string.shell_selected else R.string.shell_unselected)
    val menuLabel = stringResource(R.string.terminal_tab_menu)
    TerminalTabChip(
        label = terminalTabLabel(tab),
        tabWidth = tabWidth,
        selected = selected,
        ending = tab.end === TerminalEnd.Running,
        menuLabel = menuLabel,
        selectedLabel = selectedLabel,
        onClick = { if (current() && visit.active !== tab) visit.focus(tab) },
        onEnd = { if (current()) visit.requestTabEnd(tab) },
        onMenu = { if (current()) visit.showTabMenu(tab) },
    )
}

@Composable
internal fun TerminalTabChip(
    label: String,
    selected: Boolean,
    ending: Boolean,
    menuLabel: String,
    selectedLabel: String,
    onClick: () -> Unit,
    onEnd: () -> Unit,
    onMenu: () -> Unit,
    tabWidth: Dp = 215.dp,
) {
    val colors = MaterialTheme.colorScheme
    // Keep New reachable on a narrow phone. Ending a session is always
    // available through the tab's long-press and accessibility menu.
    val showEnd = selected && (ending || tabWidth >= 139.dp)
    val labelWidth = (tabWidth - if (showEnd) 55.dp else 22.dp).coerceIn(32.dp, 160.dp)
    val reveal = remember { BringIntoViewRequester() }
    LaunchedEffect(selected, tabWidth, showEnd) {
        if (selected) {
            withFrameNanos { }
            reveal.bringIntoView()
        }
    }
    Surface(
        modifier = Modifier.height(TerminalButtonHeight).bringIntoViewRequester(reveal),
        shape = RoundedCornerShape(12.dp),
        color = if (selected) colors.harwAccentButtonContainer(true) else colors.surfaceContainerHigh,
        contentColor = if (selected) colors.harwAccentButtonContent(true) else colors.onSurface,
    ) {
        Row(verticalAlignment = Alignment.CenterVertically) {
            Box(
                Modifier.height(TerminalButtonHeight).widthIn(min = 48.dp).combinedClickable(
                    role = Role.Tab,
                    onLongClickLabel = menuLabel,
                    onLongClick = onMenu,
                    onClick = onClick,
                ).semantics(mergeDescendants = true) {
                    this.selected = selected
                    stateDescription = selectedLabel
                    customActions = listOf(CustomAccessibilityAction(menuLabel) { onMenu(); true })
                }.padding(start = 11.dp, end = if (showEnd) 4.dp else 11.dp),
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    label, Modifier.widthIn(max = labelWidth), style = MaterialTheme.typography.labelLarge,
                    fontWeight = if (selected) FontWeight.SemiBold else FontWeight.Medium,
                    maxLines = 1, overflow = TextOverflow.MiddleEllipsis,
                )
            }
            if (showEnd) {
                val endLabel = stringResource(if (ending) R.string.terminal_tab_ending else R.string.shell_end)
                Surface(
                    onClick = onEnd,
                    enabled = !ending,
                    modifier = Modifier.size(TerminalButtonHeight).semantics {
                        contentDescription = endLabel
                    },
                    color = Color.Transparent,
                    contentColor = colors.harwAccentButtonContent(true),
                ) {
                    Box(contentAlignment = Alignment.Center) {
                        if (ending) CircularProgressIndicator(modifier = Modifier.size(17.dp), strokeWidth = 2.dp,
                            color = colors.harwAccentButtonContent(true))
                        else Icon(Icons.Outlined.Close, contentDescription = null, modifier = Modifier.size(17.dp))
                    }
                }
            }
        }
    }
}

@Composable
internal fun TerminalControl(
    label: String,
    description: String? = null,
    selected: Boolean? = null,
    interactionSource: MutableInteractionSource? = null,
    icon: ImageVector? = null,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val selectedLabel = selected?.let { stringResource(if (it) R.string.shell_selected else R.string.shell_unselected) }
    Surface(
        onClick = onClick,
        modifier = Modifier.height(TerminalButtonHeight).widthIn(min = 48.dp).semantics {
            if (description != null) contentDescription = description
            if (selectedLabel != null) stateDescription = selectedLabel
        },
        shape = RoundedCornerShape(12.dp),
        color = if (selected == true) colors.harwAccentButtonContainer(true) else colors.surfaceContainerHigh,
        contentColor = if (selected == true) colors.harwAccentButtonContent(true) else colors.primary,
        interactionSource = interactionSource,
    ) {
        Box(Modifier.padding(horizontal = 10.dp), contentAlignment = Alignment.Center) {
            if (icon != null) Icon(icon, contentDescription = null, modifier = Modifier.size(20.dp))
            else Text(label, style = MaterialTheme.typography.labelMedium, maxLines = 1, overflow = TextOverflow.Ellipsis)
        }
    }
}

@Composable
private fun TerminalWindow(
    visit: RemoteTerminalVisit,
    current: () -> Boolean,
    tab: RemoteTerminalVisit.Tab,
    volumeAction: (Int) -> TerminalVolumeAction,
    onVolumeHandler: (((Int) -> Boolean)?) -> Unit,
    onBack: () -> Unit,
    onOpenFiles: ((String, String?) -> Unit)?,
    targetBand: Dp,
    modifier: Modifier,
) {
    val ticket = visit.writer.takeIf { current() }
    val attached by remember(tab) {
        derivedStateOf(structuralEqualityPolicy()) { tab.status.phase == MobileTerminalPhase.ATTACHED }
    }
    var controls by remember { mutableStateOf(false) }
    var pendingKeyboard by remember { mutableStateOf(false) }
    val keyboardInsets = WindowInsets.ime
    val density = LocalDensity.current
    val keyboardVisible by remember(keyboardInsets, density) {
        derivedStateOf(structuralEqualityPolicy()) { keyboardInsets.getBottom(density) > 0 }
    }
    // A planned renewal binds a new writer. The keyboard stays open across it.
    val keyboardAtBind = remember(ticket) { keyboardVisible }
    var boundEpoch by remember { mutableStateOf<ULong?>(null) }
    LaunchedEffect(ticket) {
        if (ticket != null) {
            if (boundEpoch?.let { ticket.epoch > it } == true && keyboardAtBind) pendingKeyboard = true
            boundEpoch = ticket.epoch
        }
    }
    var ime by remember(ticket) { mutableStateOf<TerminalImeView?>(null) }
    var latch by remember { mutableStateOf(TerminalModifierLatch()) }
    // A lock survives a planned renewal. A pending modifier belongs to the old writer's next key.
    LaunchedEffect(ticket) { latch = latch.consumed() }
    val selection = remember(ticket) { TerminalSelectionHost() }
    fun accepted() {
        latch = latch.consumed()
        selection.clear()
    }
    val clipboard = LocalClipboardManager.current
    val systemConfiguration = LocalViewConfiguration.current
    val tapConfiguration = remember(systemConfiguration) { TerminalTapConfiguration(systemConfiguration) }
    fun writerCanFocus(): Boolean =
        current() && ticket != null && visit.writer === ticket && visit.inputReady
    fun openTerminalKeyboard(): Boolean = ime?.openKeyboard(::writerCanFocus) == true
    LaunchedEffect(pendingKeyboard, ticket, visit.inputReady, ime) {
        if (pendingKeyboard && openTerminalKeyboard()) pendingKeyboard = false
    }
    BackHandler {
        when {
            controls -> controls = false
            else -> {
                ime?.closeKeyboard()
                onBack()
            }
        }
    }
    fun toggleControls() {
        controls = !controls
    }
    fun send(bytes: ByteArray?): Boolean {
        if (bytes == null) return false
        if (current() && ticket != null) return visit.send(ticket, bytes)
        bytes.fill(0)
        return false
    }
    fun sendText(text: String, keys: TerminalModifiers = latch.keys): Boolean =
        send(terminalTypedText(text, keys)).also { if (it) accepted() }
    fun sendKey(key: TerminalKey, keys: TerminalModifiers = latch.keys): Boolean {
        val cursor = if (!keys.ctrl && !keys.alt && !keys.shift) key.nativeCursorKey() else null
        val sent = if (current() && ticket != null && cursor != null) {
            visit.sendCursorKey(ticket, cursor)
        } else {
            send(terminalSpecialKey(key, applicationCursor = false, keys = keys))
        }
        if (sent) accepted()
        return sent
    }

    val handleVolume by rememberUpdatedState<(Int) -> Boolean> { keyCode ->
        val bytes = volumeAction(keyCode).bytes()
        if (bytes == null) false
        else if (!current() || ticket == null || !visit.inputReady) {
            bytes.fill(0)
            false
        }
        else {
            // A volume action neither uses nor consumes the accessory modifiers.
            if (visit.send(ticket, bytes)) selection.clear()
            true
        }
    }
    DisposableEffect(ticket, visit.inputReady) {
        if (ticket != null && visit.inputReady) onVolumeHandler { handleVolume(it) }
        onDispose { onVolumeHandler(null) }
    }

    val actions: @Composable RowScope.() -> Unit = {
        TerminalControl("", description = stringResource(R.string.shell_leave), icon = Icons.AutoMirrored.Outlined.ArrowBack) {
            ime?.closeKeyboard()
            onBack()
        }
        TerminalTabRow(visit, current, Modifier.weight(1f))
        if (ticket != null && visit.inputReady && !keyboardVisible) {
            TerminalControl("", description = stringResource(R.string.shell_show_keyboard), icon = Icons.Outlined.Keyboard) {
                openTerminalKeyboard()
            }
        }
    }
    val compactActions: @Composable (Modifier, Boolean) -> Unit = { row, offerHideKeyboard ->
        Row(
            row.padding(horizontal = 6.dp),
            verticalAlignment = Alignment.CenterVertically,
            horizontalArrangement = Arrangement.spacedBy(6.dp),
        ) {
            if (offerHideKeyboard) {
                TerminalControl("", description = stringResource(R.string.remote_terminal_hide_keyboard),
                    icon = Icons.Outlined.KeyboardHide) {
                    if (writerCanFocus()) ime?.closeKeyboard()
                }
            }
            actions()
        }
    }
    BoxWithConstraints(modifier.fillMaxWidth().background(TerminalBackground)) {
        val hasKeys = ticket != null && visit.inputReady && keyboardVisible
        val button = with(density) { TerminalButtonHeight.roundToPx() }
        val pad = with(density) { TerminalRowPadding.roundToPx() }
        val layout = terminalControlsLayout(
            constraints.maxHeight, with(density) { targetBand.roundToPx() }, button, pad, hasKeys,
        )
        // With no IME row to share, put the controls beside the entire PTY.
        val beside = (controls || layout.needsRoom) && layout.placement == TerminalControlsPlacement.Beside
        val withKeys = (controls || layout.needsRoom) && layout.placement == TerminalControlsPlacement.WithKeys
        val sideWidth = if (beside) with(density) { (constraints.maxWidth / 2).toDp() } else 0.dp
        val pivotX = terminalControlsPivotX(beside, LocalLayoutDirection.current == LayoutDirection.Rtl)
        val keys = with(density) { layout.keyHeight.toDp() }
        Box(Modifier.fillMaxSize().padding(bottom = keys).clipToBounds()) {
            val limit = minOf(60.dp, with(density) { layout.insetLimit.toDp() })
            val animated by animateDpAsState(
                if (controls) limit else 0.dp, tween(durationMillis = 180), label = "terminal-controls",
            )
            val inset = animated.coerceIn(0.dp, limit)
            // Move the entire interactive surface, including selection and
            // pointer input, together. The PTY always measures the same grid.
            CompositionLocalProvider(LocalViewConfiguration provides tapConfiguration) {
                TerminalViewport(
                    visit, current, tab,
                    Modifier.fillMaxSize().padding(top = targetBand).graphicsLayer {
                        val top = inset.toPx()
                        val fit = terminalControlsScale(size.height, top, beside)
                        transformOrigin = TransformOrigin(pivotX, if (beside) 0.5f else 0f)
                        translationY = top
                        scaleX = fit
                        scaleY = fit
                    },
                    selection = selection,
                    onTap = ::toggleControls,
                    onDoubleTap = { sendKey(TerminalKey.Tab) },
                    onKeyboard = ::openTerminalKeyboard,
                    onCopy = { clipboard.setText(AnnotatedString(it)) },
                    canType = ticket != null && visit.inputReady,
                )
            }
            if (ticket != null && !visit.inputReady && attached) {
                Column(
                    Modifier.align(Alignment.TopStart).padding(start = sideWidth, top = inset)
                        .fillMaxWidth().background(TerminalBackground),
                ) {
                    TerminalAttachReceipt(visit, current, ticket)
                }
            }
            if (visit.canReconnect(tab)) {
                OutlinedButton(
                    onClick = { if (current()) visit.reconnect(tab) },
                    modifier = Modifier.align(Alignment.Center).padding(start = sideWidth),
                ) {
                    Text(stringResource(R.string.remote_terminal_reconnect))
                }
            }
            tab.end?.let { end ->
                TerminalEndPanel(visit, current, tab, end, Modifier.align(Alignment.Center).padding(start = sideWidth))
            }
            if (ticket != null && visit.inputReady && attached) {
                val target by remember(ticket) {
                    derivedStateOf(structuralEqualityPolicy()) { visit.displayedTarget(ticket) }
                }
                val retained by remember(tab) { derivedStateOf(structuralEqualityPolicy()) { tab.status.outputStart } }
                target?.let {
                    TerminalWriterLine(
                        it, retained,
                        Modifier.align(Alignment.TopStart).padding(start = sideWidth, top = inset)
                            .fillMaxWidth().height(targetBand),
                    )
                }
            }
            if (ticket != null && visit.inputReady && attached) {
                val compositionRejected = R.string.remote_terminal_ime_composition_rejected
                key(ticket) {
                    AndroidView(
                        modifier = Modifier.align(Alignment.BottomStart).size(1.dp),
                        factory = { context -> TerminalImeView(context, ::writerCanFocus).also { ime = it } },
                        onRelease = TerminalImeView::closeKeyboard,
                        update = { view ->
                            view.onCompositionRejected = {
                                if (current()) visit.reportImeCompositionRejected(ticket, compositionRejected)
                            }
                            view.onCommit = { sendText(it) }
                            view.onDelete = { before, after ->
                                val edit = terminalImeDeletion(before, after, latch.keys, held = latch.consumed().keys)
                                if (edit == null) true else send(edit).also { if (it) accepted() }
                            }
                            view.onEnter = { composing ->
                                send(terminalImeEnter(composing, latch.keys, held = latch.consumed().keys))
                                    .also { if (it) accepted() }
                            }
                            view.onHardwareKey = hardware@{ event ->
                                val special = physicalTerminalKey(event.keyCode)
                                if (special != null) {
                                    val keys = latch.keys.with(event)
                                    val hadAccent = view.cancelHardwareAccent(event.deviceId)
                                    if (hadAccent && special == TerminalKey.Backspace && !keys.ctrl && !keys.alt) {
                                        return@hardware true
                                    }
                                    sendKey(special, keys)
                                    return@hardware true
                                }
                                val input = view.hardwareText(event, latch.keys) ?: return@hardware false
                                if (input.text.isNotEmpty()) sendText(input.text, input.modifiers)
                                true
                            }
                        },
                    )
                }
            }
            // Never expose a cropped action or hit target during the reveal.
            val insetPixels = with(density) { inset.roundToPx() }
            if (beside) {
                compactActions(Modifier.align(Alignment.CenterStart).widthIn(max = sideWidth), false)
            } else if (insetPixels >= button) {
                val padding = with(density) { terminalControlPadding(insetPixels, button, pad).toDp() }
                Row(
                    Modifier.fillMaxWidth().heightIn(max = inset).padding(horizontal = 6.dp, vertical = padding),
                    verticalAlignment = Alignment.CenterVertically,
                    horizontalArrangement = Arrangement.spacedBy(4.dp),
                ) { actions() }
            }
        }
        if (ticket != null && hasKeys) {
            val padding = with(density) { terminalControlPadding(layout.keyHeight, button, pad).toDp() }
            // Independent scrollers keep special keys reachable even with many tabs.
            Row(Modifier.align(Alignment.BottomCenter).fillMaxWidth().height(keys).padding(vertical = padding)) {
                if (withKeys) key(layout.needsRoom) {
                    compactActions(Modifier.weight(1f), layout.needsRoom)
                }
                TerminalAccessoryBar(
                    modifier = Modifier.weight(1f),
                    latch = latch,
                    onTapModifier = { latch = latch.tapped(it, SystemClock.uptimeMillis()) },
                    onLockModifier = { latch = latch.locked(it) },
                    onKey = { key, held -> sendKey(key, held) },
                    onPaste = {
                        clipboard.getText()?.text?.let { text ->
                            if (current() && visit.paste(ticket, text)) accepted()
                        }
                    },
                )
            }
        }
    }
    visit.tabMenu?.let { menuTab ->
        TerminalTabMenu(
            visit, current, menuTab, active = menuTab === tab, onOpenFiles = onOpenFiles,
            // The dialog temporarily owns window focus. Open only when the
            // freshly bound writer for this same tab has regained it.
            onKeyboard = { if (menuTab === tab && current()) pendingKeyboard = true },
        )
    }

}

/** The live writer keeps its own reserved line, even with the controls folded. */
@Composable
internal fun TerminalWriterLine(
    target: RemoteTerminalVisit.TerminalTarget, retained: ULong, modifier: Modifier = Modifier,
) {
    val account = visibleOperatorCommandArgument(target.account)
    val host = visibleOperatorCommandArgument(target.node)
    val profile = visibleOperatorCommandArgument(target.profile)
    val terminal = visibleOperatorCommandArgument(target.terminal)
    val notice = if (retained > 0uL) stringResource(R.string.remote_terminal_output_truncated, retained.toString()) else null
    val identity = "$account · $host · $profile · $terminal"
    Row(
        modifier.padding(horizontal = 10.dp).clearAndSetSemantics {
            contentDescription = if (notice == null) identity else "$identity. $notice"
            if (notice != null) liveRegion = LiveRegionMode.Polite
        },
        verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp),
    ) {
        val style = MaterialTheme.typography.labelSmall.copy(fontFamily = FontFamily.Monospace)
        Text(
            "$account@$host", Modifier.weight(1f), color = TerminalForeground, style = style,
            maxLines = 1, overflow = TextOverflow.MiddleEllipsis,
        )
        if (notice != null) {
            Icon(Icons.Outlined.Warning, contentDescription = null, modifier = Modifier.size(14.dp),
                tint = MaterialTheme.colorScheme.harwAccentButtonContainer(true))
        }
        Text("#${terminal.takeLast(8)}", color = TerminalForeground.copy(alpha = 0.72f), style = style, maxLines = 1)
    }
}

/** Lies over the terminal, so its size stays the same. */
@Composable
private fun TerminalEndPanel(
    visit: RemoteTerminalVisit,
    current: () -> Boolean,
    tab: RemoteTerminalVisit.Tab,
    end: TerminalEnd,
    modifier: Modifier,
) {
    Surface(
        modifier.widthIn(max = 480.dp), shape = RoundedCornerShape(12.dp),
        color = MaterialTheme.colorScheme.surfaceContainerHigh,
    ) {
        Column(
            Modifier.verticalScroll(rememberScrollState()).padding(cardInset),
            verticalArrangement = Arrangement.spacedBy(8.dp),
        ) {
            Column(
                Modifier.semantics { liveRegion = LiveRegionMode.Polite },
                verticalArrangement = Arrangement.spacedBy(4.dp),
            ) {
                when (end) {
                    TerminalEnd.Running -> TerminalProgress(stringResource(R.string.terminal_tab_ending))
                    is TerminalEnd.Unconfirmed -> {
                        Text(stringResource(R.string.terminal_tab_end_unconfirmed))
                        if (end.reason != R.string.terminal_tab_end_unconfirmed) Text(stringResource(end.reason))
                    }
                    is TerminalEnd.NotEnded -> {
                        Text(stringResource(R.string.terminal_tab_not_ended))
                        Text(stringResource(end.reason))
                    }
                }
            }
            if (end !== TerminalEnd.Running) {
                TerminalReceipt(tab.status)
                Button(onClick = { if (current()) visit.retryTabEnd(tab) }) { Text(stringResource(R.string.terminal_tab_retry)) }
                TextButton(onClick = { if (current()) visit.closeTabView(tab) }) { Text(stringResource(R.string.terminal_tab_close_view)) }
            }
        }
    }
}

@Composable
private fun TerminalAttachReceipt(visit: RemoteTerminalVisit, current: () -> Boolean, ticket: RemoteTerminalInputGate.Ticket<RemoteTerminalVisit.Tab>) {
    val tab = ticket.window
    val status = tab.status
    BoxWithConstraints(Modifier.fillMaxWidth()) {
        // A new writer, grid or viewport needs fresh layout results. Live
        // output can continue while the receipt is on screen.
        key(ticket, status.requestId, status.writerEpoch, status.rows, status.cols, constraints, LocalDensity.current) {
            var boundsVisible by remember { mutableStateOf<Boolean?>(null) }
            var fields by remember { mutableStateOf(emptyMap<TerminalReceiptField, Boolean>()) }
            fun receiptReady() = terminalReceiptVisible(boundsVisible, fields)
            fun replayReady() = terminalReplayReady(
                tab.screen?.rows?.size, status.rows, status.outputEnd, tab.replayThrough,
            )
            val ready = receiptReady() && replayReady()
            LaunchedEffect(ready) {
                if (!ready) return@LaunchedEffect
                withFrameNanos {}
                withFrameNanos {}
                if (current() && receiptReady() && replayReady() &&
                    tab.status.rows == status.rows && tab.status.cols == status.cols
                ) visit.displayed(ticket, status)
            }
            Column {
                TerminalReceipt(status, Modifier.padding(12.dp).onGloballyPositioned {
                    val clipped = it.boundsInWindow()
                    boundsVisible = it.size.height > 0 && it.size.width > 0 &&
                        clipped.height + 0.5f >= it.size.height && clipped.width + 0.5f >= it.size.width
                }) { field, result ->
                    // A constrained Column can fit while one of its Text children is entirely clipped.
                    val visible = result.size.width > 0 && result.size.height > 0 && !result.hasVisualOverflow
                    if (fields[field] != visible) fields = fields + (field to visible)
                }
                if (!replayReady()) {
                    Text(
                        stringResource(R.string.shell_restore),
                        Modifier.padding(horizontal = 12.dp, vertical = 4.dp),
                        color = TerminalForeground,
                        style = MaterialTheme.typography.labelSmall,
                    )
                }
            }
            if (boundsVisible != null && !receiptReady()) {
                Text(
                    stringResource(R.string.remote_terminal_receipt_needs_room),
                    Modifier.matchParentSize().background(TerminalBackground).padding(6.dp)
                        .semantics { liveRegion = LiveRegionMode.Polite },
                    color = TerminalForeground,
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TerminalViewport(
    visit: RemoteTerminalVisit,
    current: () -> Boolean,
    tab: RemoteTerminalVisit.Tab,
    modifier: Modifier,
    selection: TerminalSelectionHost,
    onTap: () -> Unit,
    onDoubleTap: () -> Unit,
    onKeyboard: () -> Boolean,
    onCopy: (String) -> Unit,
    canType: Boolean,
) {
    val ticket = visit.writer.takeIf { current() }
    val hasScreen by remember(tab) {
        derivedStateOf(structuralEqualityPolicy()) { tab.screen != null }
    }
    val density = LocalDensity.current
    val ime = WindowInsets.ime
    val imeTarget = WindowInsets.imeAnimationTarget
    val layoutSettled by remember(ime, imeTarget, density) {
        derivedStateOf(structuralEqualityPolicy()) { ime.getBottom(density) == imeTarget.getBottom(density) }
    }
    val currentLayoutSettled by rememberUpdatedState(layoutSettled)
    val measurer = rememberTextMeasurer()
    val scope = rememberCoroutineScope()
    val tap by rememberUpdatedState(onTap)
    val doubleTap by rememberUpdatedState(onDoubleTap)
    val keyboard by rememberUpdatedState(onKeyboard)
    var zoomPreview by remember(tab, ticket) { mutableStateOf<Int?>(null) }
    var pinching by remember(tab, ticket) { mutableStateOf(false) }
    var pinchCommit by remember(tab, ticket) { mutableStateOf<TerminalPinchCommit?>(null) }
    var zoomAttempt by remember(tab, ticket) { mutableStateOf(Any()) }
    var awaitingResizeAdmission by remember(tab, ticket) { mutableStateOf<TerminalResize?>(null) }
    var fling by remember(tab, ticket) { mutableStateOf<Job?>(null) }
    val displayedGrid by remember(tab) {
        derivedStateOf(structuralEqualityPolicy()) { TerminalGrid(tab.status.rows, tab.status.cols) }
    }
    val displayedZoom = tab.displayedZoomPercent
    val zoomDescription = stringResource(R.string.remote_terminal_zoom_displayed, displayedZoom)
    val displayEpoch by remember(tab) {
        derivedStateOf(structuralEqualityPolicy()) { tab.screen?.displayEpoch }
    }
    val canSelect = hasScreen && ticket != null && visit.inputReady
    val selectLabel = stringResource(R.string.remote_terminal_select_text)
    fun selectAt(point: Offset): Boolean {
        val frame = tab.screen?.takeIf { visit.canSelectText(ticket) } ?: return false
        selection.request = TerminalSelectionRequest(frame, point)
        return true
    }
    if (!canSelect) LaunchedEffect(ticket, canSelect) { selection.clear() }
    val selecting = selection.active && canSelect
    val canAdjustZoom = canType && hasScreen && layoutSettled && !selecting && !pinching && tab.pendingResize == null
    val zoomIn = terminalZoomStep(displayedZoom, increase = true)
    val zoomOut = terminalZoomStep(displayedZoom, increase = false)
    val zoomInLabel = stringResource(R.string.remote_terminal_zoom_in)
    val zoomOutLabel = stringResource(R.string.remote_terminal_zoom_out)
    val zoomResetLabel = stringResource(R.string.remote_terminal_zoom_reset)
    val zoomRetryLabel = stringResource(R.string.remote_terminal_zoom_retry)
    fun commitZoom(percent: Int, gesture: TerminalPinchCommit? = null) {
        pinchCommit = gesture
        zoomPreview = percent
        tab.rejectedResize = null
        tab.zoomPercent = percent
        zoomAttempt = Any()
    }
    fun requestZoom(percent: Int?): Boolean {
        if (percent == null || !terminalZoomRequestAllowed(percent, tab.zoomPercent, tab.rejectedResize) ||
            !currentLayoutSettled || ticket == null || selection.active ||
            pinching || tab.pendingResize != null || tab.screen == null || visit.displayedTarget(ticket) == null
        ) return false
        commitZoom(percent)
        return true
    }
    val showControls = stringResource(R.string.shell_toggle)
    val showKeyboard = stringResource(R.string.shell_show_keyboard)
    val terminalTitle = stringResource(R.string.remote_terminal_title)
    BackHandler(enabled = selecting) { selection.clear() }
    BoxWithConstraints(
        modifier.background(TerminalBackground).clipToBounds()
            .semantics {
                contentDescription = terminalTitle
                stateDescription = zoomDescription
                onClick(label = showControls) { tap(); true }
                customActions = buildList {
                    if (canType) add(CustomAccessibilityAction(showKeyboard) { keyboard() })
                    if (canSelect) add(CustomAccessibilityAction(selectLabel) { selectAt(Offset.Zero) })
                    if (canAdjustZoom) {
                        if (tab.zoomPercent != displayedZoom && tab.rejectedResize?.zoomPercent == tab.zoomPercent) {
                            add(CustomAccessibilityAction(zoomRetryLabel) { requestZoom(tab.zoomPercent) })
                        }
                        if (zoomIn != null && zoomIn != tab.zoomPercent) {
                            add(CustomAccessibilityAction(zoomInLabel) {
                                requestZoom(terminalZoomStep(tab.displayedZoomPercent, increase = true))
                            })
                        }
                        if (zoomOut != null && zoomOut != tab.zoomPercent) {
                            add(CustomAccessibilityAction(zoomOutLabel) {
                                requestZoom(terminalZoomStep(tab.displayedZoomPercent, increase = false))
                            })
                        }
                        if (tab.zoomPercent != TerminalDefaultZoom) {
                            add(CustomAccessibilityAction(zoomResetLabel) { requestZoom(TerminalDefaultZoom) })
                        }
                    }
                }
            }
            .pointerInput(ticket, canType, canSelect, selecting) {
                if (!selecting) detectTapGestures(
                    onTap = { tap() },
                    onDoubleTap = if (canType) ({ doubleTap() }) else null,
                    onLongPress = if (canSelect) ({ selectAt(it) }) else null,
                )
            },
    ) {
        val targetZoom = tab.zoomPercent
        val targetStyle = terminalTextStyle(targetZoom)
        val targetGlyph = measurer.measure(TerminalGlyphSample, style = targetStyle)
        val requestedGrid = terminalGridForViewport(constraints.maxWidth, constraints.maxHeight, targetGlyph)
        val resize = requestedGrid?.let { TerminalResize(it, targetZoom, constraints.maxWidth, constraints.maxHeight) }
        val currentResize by rememberUpdatedState(resize)
        val viewportStable = layoutSettled && !pinching && tab.pendingResize == null
        val zoom = resize?.displayedZoom(displayedGrid, displayedZoom, viewportStable) ?: displayedZoom
        val currentZoom by rememberUpdatedState(zoom)
        SideEffect {
            tab.displayedZoomPercent = zoom
            if (!layoutSettled || requestedGrid == displayedGrid || pinchCommit?.matches(resize) != true) pinchCommit = null
        }
        val style = if (zoom == targetZoom) targetStyle else terminalTextStyle(zoom)
        val glyph = if (zoom == targetZoom) targetGlyph else measurer.measure(TerminalGlyphSample, style = style)
        val rowPixels = glyph.size.height.coerceAtLeast(1)
        val rowHeight = with(density) { rowPixels.toDp() }
        val viewport = displayEpoch?.let {
            TerminalScrollViewport(
                it, displayedGrid, constraints.maxWidth, constraints.maxHeight,
                rowPixels, terminalColumnWidth(glyph).coerceAtLeast(1f),
            )
        }
        val scrollViewport by rememberUpdatedState(viewport)
        val firstVisibleRow = viewport?.firstVisibleRow ?: 0
        val currentStyle by rememberUpdatedState(style)
        val request = selection.request
        LaunchedEffect(ticket, request) {
            if (ticket == null || request == null) return@LaunchedEffect
            val touched = scrollViewport?.rowAt(request.point.y)?.toInt() ?: 0
            val top = scrollViewport?.firstVisibleRow ?: 0
            val text = visit.readText(ticket)
            // A newer long press or the end of the selection wins over this result.
            if (selection.request !== request) return@LaunchedEffect
            if (text == null || !current()) {
                selection.clear()
                visit.reportSelectionUnavailable(ticket)
                return@LaunchedEffect
            }
            val origin = text.firstVisibleRow - text.anchorShift(request.screen.rows, touched)
            val pressed = (origin + touched).coerceIn(text.rows.indices)
            val layout = measurer.measure(
                styled(text.rows[pressed].row), style = currentStyle, softWrap = false, maxLines = 1,
            )
            selection.session = text.wordAt(pressed, layout.terminalCharacterAt(request.point.x))?.let {
                TerminalSelectionSession(text, it, (origin + top).coerceIn(text.rows.indices), pressed)
            }
            selection.request = null
        }
        fun pinchViewport(width: Int, height: Int): TerminalScrollViewport? = scrollViewport?.takeIf {
            currentLayoutSettled && it.displayEpoch == tab.screen?.displayEpoch &&
                it.width == width && it.height == height
        }
        // The grid follows after the selection, so the remote program does not redraw under it.
        val canUpdateGrid = canType && viewportStable && !selection.active &&
            resize?.needsUpdate(displayedGrid, tab.rejectedResize) == true
        val attempt = zoomAttempt
        LaunchedEffect(ticket, canUpdateGrid, resize, attempt) {
            if (ticket != null && canUpdateGrid && resize != null) {
                awaitingResizeAdmission = resize
                try {
                    // A completed pinch with the same viewport has already settled.
                    if (pinchCommit?.matches(resize) != true) delay(TerminalViewportSettleMillis)
                    if (pinching || selection.active || !currentLayoutSettled || tab.zoomPercent != resize.zoomPercent || zoomAttempt !== attempt) {
                        return@LaunchedEffect
                    }
                    if (pinchCommit?.matches(resize) == true) pinchCommit = null
                    visit.resize(ticket, resize) {
                        current() && currentResize == resize && !pinching && !selection.active && currentLayoutSettled &&
                            tab.zoomPercent == resize.zoomPercent && zoomAttempt === attempt
                    }
                } finally {
                    if (awaitingResizeAdmission === resize) awaitingResizeAdmission = null
                }
            }
        }
        // Carries on only inside the scrollback. At the live end a scroll can become remote input.
        fun startFling(scroll: TerminalScrollDrag, velocity: Float, at: Offset) {
            val origin = scrollViewport ?: return
            if (ticket == null) return
            fun flinging() = current() && visit.writer === ticket && !selection.active && !pinching &&
                scrollViewport == origin && (tab.screen?.scrollback ?: 0u.toUShort()) > 0u
            if (!flinging()) return
            // Below this speed less than half a row is left, so the next touch is a tap again.
            val decay = exponentialDecay<Float>(absVelocityThreshold = 2f * origin.rowPixels)
            fling = scope.launch {
                var travelled = 0f
                AnimationState(initialValue = 0f, initialVelocity = velocity).animateDecay(decay) {
                    if (!flinging()) {
                        cancelAnimation()
                        return@animateDecay
                    }
                    val lines = scroll.move(origin, value - travelled, touchSlop = 0f)
                    travelled = value
                    if (lines != 0) {
                        visit.scroll(
                            ticket, origin.displayEpoch, lines.toShort(), origin.rowAt(at.y), origin.colAt(at.x),
                        )
                    }
                }
            }
        }
        val viewportGestures = Modifier.fillMaxSize().pointerInput(ticket, canType, selecting) {
            if (ticket == null || !canType || selecting) return@pointerInput
            awaitEachGesture {
                val down = awaitFirstDown(requireUnconsumed = false)
                if (fling?.isActive == true) {
                    // This touch stops the text. It is not a tap.
                    fling?.cancel()
                    down.consume()
                }
                val scroll = TerminalScrollDrag(scrollViewport)
                val pinch = TerminalPinchGesture()
                val velocity = VelocityTracker().apply { addPointerInputChange(down) }
                var lifted: Offset? = null
                try {
                    do {
                        val event = awaitPointerEvent(PointerEventPass.Initial)
                        if (event.type == PointerEventType.Scroll) continue
                        val pressed = event.changes.filter { it.pressed }
                        if (pressed.size >= 2) {
                            val percent = pinch.update(
                                event.calculateZoom(), currentZoom,
                                pinchViewport(size.width, size.height), tab.pendingResize != null,
                                pointerCount = pressed.size,
                            )
                            if (percent != null) {
                                if (!pinching) {
                                    pinchCommit = null
                                    pinching = true
                                }
                                zoomPreview = percent
                            } else if (pinching) {
                                zoomPreview = null
                                pinching = false
                            }
                            event.changes.forEach { it.consume() }
                        } else if (!pinch.sawMultiplePointers) {
                            val change = pressed.singleOrNull() ?: event.changes.singleOrNull { it.previousPressed }
                            if (change != null) {
                                velocity.addPointerInputChange(change)
                                // A cancelled gesture arrives as an already consumed lift.
                                if (!change.pressed && !change.isConsumed) lifted = change.position
                                val viewport = scrollViewport
                                val movement = change.positionChange()
                                val lines = scroll.move(viewport, movement.y, viewConfiguration.touchSlop, movement.x)
                                if (scroll.dragging) change.consume()
                                if (current() && lines != 0 && viewport != null) {
                                    visit.scroll(
                                        ticket, viewport.displayEpoch, lines.toShort(),
                                        viewport.rowAt(change.position.y), viewport.colAt(change.position.x),
                                    )
                                }
                            }
                        } else {
                            event.changes.forEach { it.consume() }
                            // Lift either finger to commit. Consume the remaining touch until it ends.
                            if (pinching) {
                                val viewport = pinchViewport(size.width, size.height)
                                val completed = pinch.finish(viewport, tab.pendingResize != null)
                                if (current() && viewport != null && completed != null && visit.displayedTarget(ticket) != null) {
                                    val changed = completed.changedPercent
                                    if (changed != null && terminalZoomRequestAllowed(changed, tab.zoomPercent, tab.rejectedResize)) {
                                        commitZoom(changed, TerminalPinchCommit(changed, viewport.width, viewport.height))
                                    } else {
                                        zoomPreview = currentZoom
                                    }
                                } else {
                                    zoomPreview = null
                                }
                                pinching = false
                            }
                        }
                    } while (event.changes.any { it.pressed })
                    val at = lifted
                    if (at != null && scroll.verticalDrag && !pinch.sawMultiplePointers) {
                        val limit = viewConfiguration.maximumFlingVelocity
                        startFling(scroll, velocity.calculateVelocity(Velocity(limit, limit)).y, at)
                    }
                } finally {
                    if (pinching) zoomPreview = null
                    pinching = false
                }
            }
        }.pointerInput(ticket, canType, selecting) {
            if (ticket == null || !canType || selecting) return@pointerInput
            val wheel = TerminalScrollWheel()
            awaitPointerEventScope {
                while (true) {
                    val event = awaitPointerEvent()
                    if (event.type != PointerEventType.Scroll || pinching) continue
                    val change = event.changes.firstOrNull { !it.isConsumed && it.scrollDelta.y != 0f } ?: continue
                    val viewport = scrollViewport
                    val lines = wheel.move(viewport, change.scrollDelta.y)
                    if (viewport == null) continue
                    change.consume()
                    if (current() && lines.toInt() != 0) {
                        visit.scroll(
                            ticket, viewport.displayEpoch, lines,
                            viewport.rowAt(change.position.y), viewport.colAt(change.position.x),
                        )
                    }
                }
            }
        }
        fun zoomBadge(): TerminalZoomBadge? = zoomPreview?.let {
            terminalZoomBadge(it, zoom, pinching, resize?.matchesRejectedGrid(tab.rejectedResize) == true)
        }
        val notice = displayedTerminalNotice(tab)
        val session = selection.session?.takeIf { canSelect }
        if (session == null) {
            // Scale inside the pointer input. Outside, the pinch would measure its own result.
            TerminalRows(tab, firstVisibleRow, rowHeight, style, viewportGestures.graphicsLayer {
                val preview = terminalPreviewScale(zoomBadge(), zoom)
                transformOrigin = TransformOrigin(0f, 1f)
                scaleX = preview
                scaleY = preview
            })
            if (notice != null) {
                TerminalNotice(notice, Modifier.align(if (hasScreen) Alignment.BottomStart else Alignment.TopStart))
            }
        } else {
            Column(Modifier.fillMaxSize()) {
                TerminalSelectionView(
                    session, rowPixels, rowHeight, style,
                    allowed = { current() && visit.canSelectText(ticket) },
                    onCopy = onCopy,
                    onClose = selection::clear,
                    modifier = Modifier.weight(1f).fillMaxWidth(),
                )
                // The notice must not cover the selection controls.
                if (notice != null) TerminalNotice(notice, Modifier)
            }
        }
        zoomBadge()?.let { badge ->
            val percent = badge.percent
            val dismissAfter = badge.dismissAfterMillis(
                waitingForResize = tab.pendingResize?.intent?.zoomPercent == percent ||
                    awaitingResizeAdmission?.let { it == resize && it.zoomPercent == percent } == true,
            )
            if (dismissAfter != null) {
                LaunchedEffect(badge, dismissAfter) {
                    delay(dismissAfter)
                    zoomPreview = null
                }
            }
            val label = when (badge.phase) {
                TerminalZoomBadge.Phase.Preview -> R.string.remote_terminal_zoom_preview
                TerminalZoomBadge.Phase.Requested -> R.string.remote_terminal_zoom_requested
                TerminalZoomBadge.Phase.Displayed -> R.string.remote_terminal_zoom_displayed
                TerminalZoomBadge.Phase.Retained -> R.string.remote_terminal_zoom_retained
            }
            val description = stringResource(label, badge.percent)
            val labelText = "${badge.percent}%"
            val labelStyle = MaterialTheme.typography.titleLarge
            val size = measurer.measure(AnnotatedString(labelText), style = labelStyle).size
            val diameter = maxOf(76.dp, with(density) { (size.width + size.height).toDp() })
                .coerceAtMost(minOf(maxWidth, maxHeight))
            Box(
                Modifier.align(Alignment.Center).size(diameter).background(Color.Black.copy(alpha = 0.9f), CircleShape)
                    .clearAndSetSemantics {
                        contentDescription = description
                        if (badge.phase == TerminalZoomBadge.Phase.Displayed || badge.phase == TerminalZoomBadge.Phase.Retained) {
                            liveRegion = LiveRegionMode.Polite
                        }
                    },
                contentAlignment = Alignment.Center,
            ) {
                Text(
                    labelText,
                    color = Color.White,
                    style = labelStyle,
                    softWrap = false,
                    maxLines = 1,
                )
                if (badge.phase == TerminalZoomBadge.Phase.Requested) {
                    Text(
                        "…", Modifier.align(Alignment.BottomCenter).padding(bottom = 6.dp),
                        color = Color.White, style = MaterialTheme.typography.labelSmall,
                    )
                }
            }
        }
    }
}

@Composable
private fun TerminalNotice(message: String, modifier: Modifier) {
    Text(
        message,
        modifier.background(TerminalBackground)
            .padding(horizontal = 12.dp, vertical = 6.dp)
            .semantics { liveRegion = LiveRegionMode.Polite },
        color = TerminalForeground,
    )
}

@Composable
private fun displayedTerminalNotice(tab: RemoteTerminalVisit.Tab): String? {
    tab.notice?.let { return stringResource(it) }
    val current = tab.partialInput
    val receipt = current ?: tab.previousPartialInput ?: return tab.displayedNotice?.let { stringResource(it) }
    val message = when {
        current == null -> R.string.remote_terminal_input_previous_unconfirmed
        receipt.laterInputUnconfirmed -> R.string.remote_terminal_input_partial_unconfirmed
        else -> R.string.remote_terminal_input_partial
    }
    return stringResource(message, receipt.consumedBytes.toInt(), receipt.requestedBytes.toInt())
}

@Composable
private fun TerminalRows(
    tab: RemoteTerminalVisit.Tab,
    firstVisibleRow: Int,
    rowHeight: Dp,
    style: TextStyle,
    modifier: Modifier,
) {
    // Read each live screen here so echoed text does not invalidate the viewport layout.
    val screen = tab.screen
    Column(modifier) {
        if (screen != null) {
            for (index in firstVisibleRow until screen.rows.size) {
                // Scrolled output moves its rows instead of laying out every index again.
                key(screen.rowIds[index]) { TerminalRow(screen.rows[index], rowHeight, style) }
            }
        }
    }
}

@Composable
internal fun TerminalRow(
    row: MobileTerminalRow,
    height: Dp,
    style: TextStyle,
    modifier: Modifier = Modifier,
    onLayout: (TextLayoutResult) -> Unit = {},
) {
    // Echo deltas preserve the other row instances, so their text work can be skipped.
    val text = remember(row) { styled(row) }
    Text(text, modifier = modifier.fillMaxWidth().height(height), style = style,
        color = TerminalForeground, softWrap = false, maxLines = 1, onTextLayout = onLayout)
}

private const val TerminalViewportSettleMillis = 110L
private const val TerminalDoubleTapMillis = 220L

/** A single tap waits for a possible second one. Shorten only this wait. */
private class TerminalTapConfiguration(system: ViewConfiguration) : ViewConfiguration by system {
    override val doubleTapTimeoutMillis: Long = minOf(system.doubleTapTimeoutMillis, TerminalDoubleTapMillis)
}

private val TerminalGlyphSample = AnnotatedString("MMMMMMMM")

private fun terminalTextStyle(zoom: Int): TextStyle {
    val fontSize = terminalFontSize(zoom)
    return TextStyle(
        fontFamily = FontFamily.Monospace, fontSize = fontSize.sp,
        lineHeight = (fontSize * 17f / 13f).sp, textDirection = TextDirection.Ltr,
    )
}

private fun terminalColumnWidth(glyph: TextLayoutResult): Float =
    glyph.getHorizontalPosition(TerminalGlyphSample.length, usePrimaryDirection = true) / TerminalGlyphSample.length

private fun terminalGridForViewport(width: Int, height: Int, glyph: TextLayoutResult): TerminalGrid? =
    TerminalGrid.fit(width, height, terminalColumnWidth(glyph), glyph.size.height)

internal val TerminalBackground = Color(0xff17191c)
internal val TerminalForeground = Color(0xffeeeeee)

private fun styled(row: MobileTerminalRow): AnnotatedString = buildAnnotatedString {
    append(row.text)
    for (run in row.styles) {
        val start = run.start.toInt()
        val end = run.end.toInt()
        if (start !in 0 until end || end > row.text.length) continue
        val fg = run.foreground?.let { Color(0xff000000.toInt() or it.toInt()) } ?: TerminalForeground
        val bg = run.background?.let { Color(0xff000000.toInt() or it.toInt()) } ?: TerminalBackground
        addStyle(SpanStyle(
            color = if (run.inverse) bg else fg,
            background = if (run.inverse) fg else bg,
            fontWeight = if (run.bold) FontWeight.Bold else FontWeight.Normal,
            fontStyle = if (run.italic) FontStyle.Italic else FontStyle.Normal,
            textDecoration = if (run.underline) TextDecoration.Underline else TextDecoration.None,
        ), start, end)
    }
}

@Composable
private fun TerminalAccessoryBar(
    modifier: Modifier,
    latch: TerminalModifierLatch,
    onTapModifier: (TerminalModifier) -> Unit,
    onLockModifier: (TerminalModifier) -> Unit,
    onKey: (TerminalKey, TerminalModifiers) -> Boolean,
    onPaste: () -> Unit,
) {
    Row(
        modifier.horizontalScroll(rememberScrollState()).padding(horizontal = 6.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        for ((label, description, modifierKey) in listOf(
            Triple("Ctrl", R.string.shell_key_control, TerminalModifier.Ctrl),
            Triple("Alt", R.string.shell_key_alt, TerminalModifier.Alt),
            Triple("Shift", R.string.shell_key_shift, TerminalModifier.Shift),
        )) {
            TerminalModifierControl(
                label, stringResource(description), latch.state(modifierKey),
                onTap = { onTapModifier(modifierKey) }, onLock = { onLockModifier(modifierKey) },
            )
        }
        for ((label, code) in listOf(
            "⌫" to TerminalKey.Backspace, "Del" to TerminalKey.Delete, "←" to TerminalKey.Left, "↑" to TerminalKey.Up,
            "↓" to TerminalKey.Down, "→" to TerminalKey.Right, "Esc" to TerminalKey.Escape,
            "Tab" to TerminalKey.Tab, "Home" to TerminalKey.Home, "End" to TerminalKey.End,
            "PgUp" to TerminalKey.PageUp, "PgDn" to TerminalKey.PageDown, "Enter" to TerminalKey.Enter,
        )) {
            val description = stringResource(code.terminalKeyDescription())
            if (code.repeats) TerminalRepeatControl(label, description, latch.keys) { onKey(code, it) }
            else TerminalControl(label, description = description) { onKey(code, latch.keys) }
        }
        TerminalControl(stringResource(R.string.shell_key_paste), onClick = onPaste)
    }
}

@Composable
private fun TerminalModifierControl(
    label: String,
    description: String,
    state: TerminalModifierState,
    onTap: () -> Unit,
    onLock: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    val locked = state == TerminalModifierState.Locked
    val spokenState = stringResource(when (state) {
        TerminalModifierState.Off -> R.string.terminal_modifier_off
        TerminalModifierState.Once -> R.string.terminal_modifier_once
        TerminalModifierState.Locked -> R.string.terminal_modifier_locked
    })
    val lockLabel = stringResource(R.string.terminal_modifier_lock)
    val color = when (state) {
        TerminalModifierState.Off -> colors.surfaceContainerHigh
        TerminalModifierState.Once -> colors.primaryContainer
        TerminalModifierState.Locked -> colors.primary
    }
    Surface(
        onClick = onTap,
        modifier = Modifier.height(TerminalButtonHeight).widthIn(min = 48.dp).semantics {
            contentDescription = description
            stateDescription = spokenState
            // A quick second tap is not practical with a screen reader.
            if (!locked) customActions = listOf(CustomAccessibilityAction(lockLabel) { onLock(); true })
        },
        border = if (state == TerminalModifierState.Once) androidx.compose.foundation.BorderStroke(
            2.dp, colors.onPrimaryContainer,
        ) else null,
        shape = RoundedCornerShape(12.dp),
        color = color,
        contentColor = if (locked) colors.onPrimary else contentColorFor(color),
    ) {
        Box(Modifier.padding(horizontal = 10.dp), contentAlignment = Alignment.Center) {
            Text(label, style = MaterialTheme.typography.labelMedium, maxLines = 1)
            if (locked) {
                Icon(Icons.Outlined.Lock, contentDescription = null,
                    modifier = Modifier.align(Alignment.BottomCenter).padding(bottom = 3.dp).size(11.dp))
            }
        }
    }
}

private const val TerminalRepeatDelayMillis = 350L
private const val TerminalRepeatIntervalMillis = 60L

/** Repeats while held. The key keeps the writer and the modifiers from the start of the press. */
@Composable
private fun TerminalRepeatControl(
    label: String,
    description: String,
    keys: TerminalModifiers,
    onKey: (TerminalModifiers) -> Boolean,
) {
    val interactions = remember { MutableInteractionSource() }
    val currentKeys by rememberUpdatedState(keys)
    val currentOnKey by rememberUpdatedState(onKey)
    var repeated by remember { mutableStateOf(false) }
    var hold by remember { mutableStateOf<Job?>(null) }
    LaunchedEffect(interactions) {
        interactions.interactions.collect { interaction ->
            when (interaction) {
                is PressInteraction.Press -> {
                    val pressedKeys = currentKeys
                    val send = currentOnKey
                    repeated = false
                    hold?.cancel()
                    hold = launch {
                        delay(TerminalRepeatDelayMillis)
                        // The lift must not send again, even after a refused first repeat.
                        repeated = true
                        while (send(pressedKeys)) delay(TerminalRepeatIntervalMillis)
                    }
                }
                is PressInteraction.Release -> hold?.cancel()
                is PressInteraction.Cancel -> {
                    hold?.cancel()
                    repeated = false
                }
            }
        }
    }
    TerminalControl(label, description = description, interactionSource = interactions) {
        hold?.cancel()
        val sent = repeated
        repeated = false
        if (!sent) onKey(keys)
    }
}

internal fun TerminalKey.terminalKeyDescription() = when (this) {
    TerminalKey.Up -> R.string.shell_key_up
    TerminalKey.Down -> R.string.shell_key_down
    TerminalKey.Right -> R.string.shell_key_right
    TerminalKey.Left -> R.string.shell_key_left
    TerminalKey.Home -> R.string.shell_key_home
    TerminalKey.End -> R.string.shell_key_end
    TerminalKey.Escape -> R.string.shell_key_escape
    TerminalKey.Tab -> R.string.shell_key_tab
    TerminalKey.Enter -> R.string.shell_key_enter
    TerminalKey.Backspace -> R.string.shell_key_backspace
    TerminalKey.Delete -> R.string.shell_key_delete
    TerminalKey.PageUp -> R.string.shell_key_page_up
    TerminalKey.PageDown -> R.string.shell_key_page_down
}

private fun TerminalKey.nativeCursorKey(): MobileTerminalCursorKey? = when (this) {
    TerminalKey.Up -> MobileTerminalCursorKey.UP
    TerminalKey.Down -> MobileTerminalCursorKey.DOWN
    TerminalKey.Right -> MobileTerminalCursorKey.RIGHT
    TerminalKey.Left -> MobileTerminalCursorKey.LEFT
    TerminalKey.Home -> MobileTerminalCursorKey.HOME
    TerminalKey.End -> MobileTerminalCursorKey.END
    else -> null
}

private fun physicalTerminalKey(keyCode: Int): TerminalKey? = when (keyCode) {
    AndroidKeyEvent.KEYCODE_ESCAPE -> TerminalKey.Escape
    AndroidKeyEvent.KEYCODE_TAB -> TerminalKey.Tab
    AndroidKeyEvent.KEYCODE_ENTER, AndroidKeyEvent.KEYCODE_NUMPAD_ENTER -> TerminalKey.Enter
    AndroidKeyEvent.KEYCODE_DEL -> TerminalKey.Backspace
    AndroidKeyEvent.KEYCODE_DPAD_UP -> TerminalKey.Up
    AndroidKeyEvent.KEYCODE_DPAD_DOWN -> TerminalKey.Down
    AndroidKeyEvent.KEYCODE_DPAD_LEFT -> TerminalKey.Left
    AndroidKeyEvent.KEYCODE_DPAD_RIGHT -> TerminalKey.Right
    AndroidKeyEvent.KEYCODE_MOVE_HOME -> TerminalKey.Home
    AndroidKeyEvent.KEYCODE_MOVE_END -> TerminalKey.End
    AndroidKeyEvent.KEYCODE_FORWARD_DEL -> TerminalKey.Delete
    AndroidKeyEvent.KEYCODE_PAGE_UP -> TerminalKey.PageUp
    AndroidKeyEvent.KEYCODE_PAGE_DOWN -> TerminalKey.PageDown
    else -> null
}
