package dev.harw.mobile

import android.view.KeyEvent as AndroidKeyEvent
import androidx.activity.compose.BackHandler
import androidx.compose.animation.core.animateDpAsState
import androidx.compose.animation.core.tween
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectTapGestures
import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.ime
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.size
import androidx.compose.foundation.layout.wrapContentHeight
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.CustomAccessibilityAction
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.customActions
import androidx.compose.ui.semantics.onClick
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import androidx.compose.ui.viewinterop.AndroidView
import androidx.core.view.doOnLayout
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobileTerminalPhase
import uniffi.harw_mobile_ffi.MobileTerminalStatus

@Composable
internal fun RemoteTerminalScreen(visit: RemoteTerminalVisit, onBack: () -> Unit) {
    val tab = visit.active
    BackHandler(enabled = tab == null, onBack = onBack)
    Column(Modifier.fillMaxSize().imePadding().background(TerminalBackground)) {
        if (tab == null) {
            HarwHeader(title = stringResource(R.string.remote_terminal_title), onBack = onBack) {}
            TerminalTabRow(visit, Modifier.fillMaxWidth().padding(horizontal = 16.dp, vertical = 8.dp))
            TerminalSources(visit, Modifier.weight(1f))
        } else {
            key(tab.key) { TerminalWindow(visit, tab, onBack, Modifier.weight(1f)) }
        }
    }
    visit.plan?.let { plan ->
        val receipt = plan.receipt
        AlertDialog(
            onDismissRequest = visit::dismissOpen,
            title = { Text("Open remote terminal?") },
            text = { Column(verticalArrangement = Arrangement.spacedBy(12.dp)) {
                if (receipt.profile == "owner-root" && receipt.account == "root") {
                    Text(stringResource(R.string.owner_host_terminal_notice), color = MaterialTheme.colorScheme.error)
                }
                Text(
                    "Node: ${receipt.nodeId}\nAccount: ${visibleOperatorCommandArgument(receipt.account)}\n" +
                        "Profile: ${receipt.profile}\nSize: ${receipt.rows} × ${receipt.cols}\nOpen receipt: ${receipt.requestId}",
                )
            } },
            dismissButton = { TextButton(onClick = visit::dismissOpen) { Text("Back") } },
            confirmButton = { Button(onClick = { visit.open(plan) }) { Text("Open on this source") } },
        )
    }
    visit.ending?.let { choice ->
        AlertDialog(
            onDismissRequest = visit::dismissEnd,
            title = { Text("End remote terminal?") },
            text = { TerminalReceipt(choice.status) },
            dismissButton = { TextButton(onClick = visit::dismissEnd) { Text("Back") } },
            confirmButton = { Button(onClick = { visit.end(choice) }) { Text("End this terminal") } },
        )
    }
}

@Composable
private fun TerminalSources(visit: RemoteTerminalVisit, modifier: Modifier) {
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
            .padding(start = 16.dp, end = 16.dp, top = 8.dp, bottom = 16.dp),
        verticalArrangement = Arrangement.spacedBy(10.dp),
    ) {
        Text("Pinned Onion source", style = MaterialTheme.typography.titleMedium)
        for (pin in visit.pins) {
            val label = "${visibleOperatorCommandArgument(serverProfileLabel(pin.label))} · ${pin.serverNodeId}"
            if (visit.selectedPin === pin) Text(label, style = MaterialTheme.typography.titleSmall)
            else OutlinedButton(onClick = { visit.selectSource(pin) }, enabled = !visit.busy) { Text(label) }
        }
        if (visit.selectedPin != null) {
            if (visit.busy) Text("Waiting for the selected terminal source…", style = MaterialTheme.typography.bodyMedium)
            else TextButton(onClick = visit::refresh) { Text("Refresh profiles and receipts") }
        }
        visit.notice?.let { Text(it) }
        visit.observed?.let { TerminalReceipt(it) }
        if (visit.profiles.isNotEmpty()) {
            HorizontalDivider()
            Text("Terminal profiles", style = MaterialTheme.typography.titleMedium)
            for (profile in visit.profiles) {
                OutlinedButton(enabled = !visit.busy && visit.tabs.size < 4, onClick = {
                    visit.requestOpen(profile, 24u, 80u)
                }) { Text("${profile.id} · ${visibleOperatorCommandArgument(profile.account)}") }
            }
        }
        if (currentChoices.isNotEmpty()) {
            HorizontalDivider()
            Text(stringResource(R.string.remote_terminal_current), style = MaterialTheme.typography.titleMedium)
            currentChoices.forEach { TerminalSourceChoice(visit, it) }
        }
        if (historyCount > 0) {
            HorizontalDivider()
            val label = if (historyExpanded) R.string.remote_terminal_hide_history else R.string.remote_terminal_show_history
            OutlinedButton(onClick = { historyExpanded = !historyExpanded }) { Text(stringResource(label, historyCount)) }
            if (historyExpanded) {
                history.forEach { TerminalSourceChoice(visit, it) }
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
        if (visit.tabs.size >= 4) Text("Four terminal tabs are open. Disconnect a tab to open another.")
    }
}

@Composable
private fun TerminalSourceChoice(visit: RemoteTerminalVisit, choice: RemoteTerminalVisit.Choice) {
    Column {
        TerminalReceipt(choice.status)
        Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            val phase = choice.status.phase
            if (phase == MobileTerminalPhase.DETACHED) {
                OutlinedButton(onClick = { visit.attach(choice) }, enabled = !visit.busy && visit.tabs.size < 4) { Text("Attach") }
            }
            OutlinedButton(onClick = { visit.lookup(choice) }, enabled = !visit.busy) { Text("Status") }
            if (phase == MobileTerminalPhase.ATTACHED || phase == MobileTerminalPhase.DETACHED) {
                TextButton(onClick = { visit.requestEnd(choice) }, enabled = !visit.busy) { Text("End terminal") }
            }
        }
    }
}

@Composable
private fun TerminalReceipt(status: MobileTerminalStatus, modifier: Modifier = Modifier) {
    Column(modifier) {
        Text("${status.nodeId} · ${visibleOperatorCommandArgument(status.account)} · ${status.profile}", style = MaterialTheme.typography.titleSmall)
        Text("Open receipt: ${status.requestId}", style = MaterialTheme.typography.bodySmall)
        Text("Terminal: ${status.terminalId}\nWriter epoch: ${status.writerEpoch}", style = MaterialTheme.typography.bodySmall)
        val name = status.phase.name.lowercase().replaceFirstChar { it.uppercase() }
        val exit = status.exitCode?.let { " · exit $it" }.orEmpty()
        val signal = status.signal?.let { " · signal $it" }.orEmpty()
        Text("$name · ${status.rows} × ${status.cols}$exit$signal")
    }
}

@Composable
private fun TerminalTabRow(visit: RemoteTerminalVisit, modifier: Modifier = Modifier) {
    Row(modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        TerminalControl(stringResource(R.string.remote_terminal_sources), selected = visit.active == null, onClick = visit::showSources)
        for (tab in visit.tabs) key(tab.key) {
            TerminalControl("${tab.number} · ${tab.status.nodeId}", selected = visit.active === tab) {
                if (visit.active !== tab) visit.focus(tab)
            }
        }
    }
}

@Composable
private fun TerminalControl(label: String, description: String? = null, selected: Boolean = false, onClick: () -> Unit) {
    Surface(
        onClick = onClick,
        modifier = Modifier.height(48.dp).semantics {
            if (description != null) contentDescription = description
        },
        shape = RoundedCornerShape(12.dp),
        color = if (selected) MaterialTheme.colorScheme.primaryContainer else MaterialTheme.colorScheme.surfaceContainerHigh,
    ) {
        Box(Modifier.padding(horizontal = 10.dp), contentAlignment = Alignment.Center) {
            Text(label, style = MaterialTheme.typography.labelMedium, maxLines = 1)
        }
    }
}

@Composable
private fun TerminalWindow(
    visit: RemoteTerminalVisit,
    tab: RemoteTerminalVisit.Tab,
    onBack: () -> Unit,
    modifier: Modifier,
) {
    val ticket = visit.writer
    val status = tab.status
    var controls by remember { mutableStateOf(false) }
    var info by remember { mutableStateOf(false) }
    var keyboardRequest by remember(ticket) { mutableStateOf(false) }
    val keyboardVisible = WindowInsets.ime.getBottom(LocalDensity.current) > 0
    var ime by remember(ticket) { mutableStateOf<TerminalImeView?>(null) }
    var modifiers by remember(ticket) { mutableStateOf(TerminalModifiers()) }
    var receiptLaidOut by remember(ticket, status.requestId, status.writerEpoch) { mutableStateOf(false) }
    val startGate = ticket != null && !visit.inputReady && status.phase == MobileTerminalPhase.ATTACHED
    val clipboard = LocalClipboardManager.current
    LaunchedEffect(ticket, receiptLaidOut, status.requestId, status.writerEpoch) {
        if (ticket != null && receiptLaidOut && startGate) {
            withFrameNanos {}
            withFrameNanos {}
            visit.displayed(ticket, status)
        }
    }
    LaunchedEffect(keyboardRequest, info) {
        if (keyboardRequest && !info) {
            withFrameNanos {}
            ime?.openKeyboard()
            keyboardRequest = false
        }
    }
    BackHandler {
        when {
            info -> info = false
            controls -> controls = false
            else -> visit.showSources()
        }
    }
    fun toggleControls() {
        controls = !controls
        if (!controls) info = false
    }
    val snapshot = tab.screen
    val applicationCursor = snapshot?.applicationCursor == true
    fun send(bytes: ByteArray?) {
        if (ticket != null && bytes != null) visit.send(ticket, bytes)
    }
    fun sendText(text: String, keys: TerminalModifiers = modifiers) {
        send(terminalTypedText(text, keys))
        modifiers = TerminalModifiers()
    }
    fun sendKey(key: TerminalKey, keys: TerminalModifiers = modifiers) {
        send(terminalSpecialKey(key, applicationCursor, keys))
        modifiers = TerminalModifiers()
    }

    val targetInset = if (controls) 60.dp else 0.dp
    val inset by animateDpAsState(targetInset, tween(durationMillis = 180), label = "terminal-controls")
    Column(modifier.fillMaxWidth().background(TerminalBackground)) {
        if (startGate) {
            TerminalReceipt(status, Modifier.padding(12.dp).onGloballyPositioned {
                val clipped = it.boundsInWindow()
                receiptLaidOut = it.size.height > 0 && it.size.width > 0 &&
                    clipped.height + 0.5f >= it.size.height && clipped.width + 0.5f >= it.size.width
            })
        }
        Box(Modifier.weight(1f).fillMaxWidth().clipToBounds()) {
            TerminalViewport(
                visit, tab, Modifier.fillMaxSize().padding(top = inset),
                geometrySettled = inset == targetInset,
                onTap = ::toggleControls,
                onKeyboard = { ime?.openKeyboard() },
                canType = ticket != null && visit.inputReady,
            )
            if (ticket != null && visit.inputReady && status.phase == MobileTerminalPhase.ATTACHED) {
                key(ticket) {
                    AndroidView(
                        modifier = Modifier.align(Alignment.BottomStart).size(1.dp),
                        factory = { context -> TerminalImeView(context).also { ime = it } },
                        update = { view ->
                            view.onCommit = { sendText(it) }
                            view.onBackspace = { sendKey(TerminalKey.Backspace) }
                            view.onEnter = { sendKey(TerminalKey.Enter) }
                            view.onHardwareKey = hardware@{ event ->
                                val keys = modifiers.with(event)
                                val special = physicalTerminalKey(event.keyCode)
                                if (special != null) {
                                    sendKey(special, keys)
                                    return@hardware true
                                }
                                val cp = event.getUnicodeChar(if (event.isShiftPressed) AndroidKeyEvent.META_SHIFT_ON else 0)
                                if (cp <= 0 || !Character.isValidCodePoint(cp)) return@hardware false
                                sendText(String(Character.toChars(cp)), keys)
                                true
                            }
                        },
                    )
                }
            }
            if (inset > 0.dp) {
                Box(Modifier.fillMaxWidth().height(inset).clipToBounds()) {
                    Row(
                        Modifier.fillMaxWidth().wrapContentHeight(Alignment.Top, unbounded = true).padding(horizontal = 6.dp, vertical = 4.dp),
                        verticalAlignment = Alignment.CenterVertically,
                        horizontalArrangement = Arrangement.spacedBy(4.dp),
                    ) {
                        TerminalControl("←", description = "Leave terminal", onClick = onBack)
                        TerminalTabRow(visit, Modifier.weight(1f))
                        TerminalControl("ⓘ", description = "Terminal connection details", selected = info) { info = !info }
                        Text("Onion", Modifier.padding(horizontal = 3.dp), color = MaterialTheme.colorScheme.tertiary,
                            style = MaterialTheme.typography.labelMedium)
                    }
                }
            }
        }
        if (ticket != null && visit.inputReady && keyboardVisible) {
            TerminalAccessoryBar(
                modifiers, onModifiers = { modifiers = it },
                onKey = { sendKey(it) },
                onPaste = { clipboard.getText()?.text?.let { sendText(it, TerminalModifiers()) } },
            )
        }
    }
    if (info) {
        AlertDialog(
            onDismissRequest = { info = false },
            title = { Text(if (status.phase == MobileTerminalPhase.ATTACHED) "Attached PTY" else "Terminal details") },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState())) {
                    TerminalReceipt(status)
                    tab.notice?.let { Text(it) }
                    val scrollback = snapshot?.scrollback ?: 0u.toUShort()
                    if (scrollback > 0u) Text("Scrollback · ${scrollback} rows above live view")
                    if (ticket != null && visit.inputReady) {
                        TextButton(onClick = { info = false; keyboardRequest = true }) { Text("Keyboard") }
                    }
                    if (status.phase == MobileTerminalPhase.ATTACHED) {
                        TextButton(onClick = { info = false; visit.detach(tab) }) { Text("Detach") }
                    }
                    TextButton(onClick = { info = false; visit.disconnect(tab) }) { Text("Disconnect tab") }
                    if (snapshot != null) {
                        TextButton(onClick = { visit.copyText(tab)?.let { clipboard.setText(AnnotatedString(it)) } }) {
                            Text("Copy screen")
                        }
                    }
                }
            },
            confirmButton = { TextButton(onClick = { info = false }) { Text("Close") } },
        )
    }
}

@Composable
private fun TerminalViewport(
    visit: RemoteTerminalVisit,
    tab: RemoteTerminalVisit.Tab,
    modifier: Modifier,
    geometrySettled: Boolean,
    onTap: () -> Unit,
    onKeyboard: () -> Unit,
    canType: Boolean,
) {
    val ticket = visit.writer
    val snapshot = tab.screen
    val density = LocalDensity.current
    val style = TextStyle(fontFamily = FontFamily.Monospace, fontSize = 13.sp, lineHeight = 17.sp, textDirection = TextDirection.Ltr)
    val glyph = rememberTextMeasurer().measure(AnnotatedString("M"), style = style).size
    val tap by rememberUpdatedState(onTap)
    val keyboard by rememberUpdatedState(onKeyboard)
    var selection by remember(ticket) { mutableStateOf<Pair<String, Offset>?>(null) }
    val canSelect = snapshot != null && ticket != null && visit.inputReady
    val selectLabel = stringResource(R.string.remote_terminal_select_text)
    fun selectAt(point: Offset): Boolean {
        val text = visit.copyText(tab)?.takeUnless { it.isBlank() } ?: return false
        selection = text to point
        return true
    }
    if (!canSelect) LaunchedEffect(ticket, canSelect) { selection = null }
    val selected = selection?.takeIf { canSelect }
    BackHandler(enabled = selected != null) { selection = null }
    BoxWithConstraints(
        modifier.background(TerminalBackground).clipToBounds()
            .semantics {
                contentDescription = "Terminal"
                onClick(label = "Show or hide terminal controls") { tap(); true }
                customActions = buildList {
                    if (canType) add(CustomAccessibilityAction("Show terminal keyboard") { keyboard(); true })
                    if (canSelect) add(CustomAccessibilityAction(selectLabel) { selectAt(Offset.Zero) })
                }
            }
            .pointerInput(canType, canSelect, selected != null) {
                if (selected == null) detectTapGestures(
                    onTap = { tap() },
                    onDoubleTap = if (canType) ({ keyboard() }) else null,
                    onLongPress = if (canSelect) ({ selectAt(it) }) else null,
                )
            },
    ) {
        val rowHeight = with(density) { glyph.height.coerceAtLeast(1).toDp() }
        val cols = with(density) { (maxWidth.toPx() / glyph.width.coerceAtLeast(1)).toInt() }.coerceIn(12, 160).toUShort()
        val rows = with(density) { (maxHeight.toPx() / glyph.height.coerceAtLeast(1)).toInt() }.coerceIn(4, 64).toUShort()
        LaunchedEffect(ticket, canType, geometrySettled, rows, cols) {
            if (ticket != null && canType && geometrySettled) {
                delay(110) // Coalesce the control/IME animation into one settled geometry.
                visit.resize(ticket, rows, cols)
            }
        }
        if (selected != null) {
            AndroidView(
                modifier = Modifier.fillMaxSize(),
                factory = { context ->
                    TerminalSelectableText(context, glyph.height.coerceAtLeast(1)) { visit.canRead(tab) }.apply {
                        text = selected.first
                        onClose = { selection = null }
                        doOnLayout { startSelection(selected.second.x, selected.second.y) }
                    }
                },
                onRelease = TerminalSelectableText::release,
            )
        } else Column(Modifier.fillMaxSize().pointerInput(ticket, rowHeight) {
            var displacement = 0f
            detectVerticalDragGestures(
                onDragStart = { displacement = 0f },
                onVerticalDrag = { _, amount -> displacement += amount },
                onDragEnd = {
                    val lines = (displacement / rowHeight.toPx()).toInt().coerceIn(-200, 200)
                    if (ticket != null && lines != 0) visit.scroll(ticket, lines.toShort())
                },
            )
        }) {
            if (snapshot != null) {
                for (row in snapshot.rows) {
                    Text(styled(row), modifier = Modifier.fillMaxWidth().height(rowHeight), style = style, color = TerminalForeground, softWrap = false, maxLines = 1)
                }
            } else {
                tab.notice?.let { Text(it, Modifier.padding(12.dp), color = TerminalForeground) }
            }
        }
    }
}

private val TerminalBackground = Color(0xff17191c)
private val TerminalForeground = Color(0xffeeeeee)

private fun styled(row: RemoteTerminalVisit.Row): AnnotatedString = buildAnnotatedString {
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
    keys: TerminalModifiers,
    onModifiers: (TerminalModifiers) -> Unit,
    onKey: (TerminalKey) -> Unit,
    onPaste: () -> Unit,
) {
    Row(
        Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(horizontal = 6.dp, vertical = 4.dp),
        horizontalArrangement = Arrangement.spacedBy(4.dp),
    ) {
        TerminalControl("Ctrl", selected = keys.ctrl) { onModifiers(keys.copy(ctrl = !keys.ctrl)) }
        TerminalControl("Alt", selected = keys.alt) { onModifiers(keys.copy(alt = !keys.alt)) }
        TerminalControl("Shift", selected = keys.shift) { onModifiers(keys.copy(shift = !keys.shift)) }
        for ((label, code) in listOf(
            "Del" to TerminalKey.Delete, "←" to TerminalKey.Left, "↑" to TerminalKey.Up,
            "↓" to TerminalKey.Down, "→" to TerminalKey.Right, "Esc" to TerminalKey.Escape,
            "Tab" to TerminalKey.Tab, "Home" to TerminalKey.Home, "End" to TerminalKey.End,
            "PgUp" to TerminalKey.PageUp, "PgDn" to TerminalKey.PageDown, "Enter" to TerminalKey.Enter,
        )) {
            TerminalControl(label) { onKey(code) }
        }
        TerminalControl("Paste", onClick = onPaste)
    }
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
