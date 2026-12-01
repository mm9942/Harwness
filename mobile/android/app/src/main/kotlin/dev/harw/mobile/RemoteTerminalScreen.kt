package dev.harw.mobile

import android.view.KeyEvent as AndroidKeyEvent
import androidx.activity.compose.BackHandler
import androidx.compose.foundation.background
import androidx.compose.foundation.gestures.detectVerticalDragGestures
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.KeyboardActions
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.Button
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.withFrameNanos
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clipToBounds
import androidx.compose.ui.focus.onFocusChanged
import androidx.compose.ui.graphics.Color
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.input.pointer.pointerInput
import androidx.compose.ui.layout.boundsInWindow
import androidx.compose.ui.layout.onGloballyPositioned
import androidx.compose.ui.platform.LocalClipboardManager
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.text.AnnotatedString
import androidx.compose.ui.text.SpanStyle
import androidx.compose.ui.text.TextStyle
import androidx.compose.ui.text.buildAnnotatedString
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.font.FontStyle
import androidx.compose.ui.text.font.FontWeight
import androidx.compose.ui.text.input.ImeAction
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.rememberTextMeasurer
import androidx.compose.ui.text.style.TextDecoration
import androidx.compose.ui.text.style.TextDirection
import androidx.compose.ui.unit.dp
import androidx.compose.ui.unit.sp
import uniffi.harw_mobile_ffi.MobileTerminalPhase
import uniffi.harw_mobile_ffi.MobileTerminalStatus

@Composable
internal fun RemoteTerminalScreen(visit: RemoteTerminalVisit, onBack: () -> Unit) {
    BackHandler {
        if (visit.active != null) visit.showSources() else onBack()
    }
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(title = stringResource(R.string.remote_terminal_title), onBack = onBack) {}
        Row(Modifier.fillMaxWidth().horizontalScroll(rememberScrollState()).padding(horizontal = 12.dp), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            OutlinedButton(onClick = visit::showSources) { Text("Sources") }
            for (tab in visit.tabs) key(tab.key) {
                val label = "${tab.number} · ${tab.status.nodeId}"
                if (visit.active === tab) Button(onClick = {}, enabled = false) { Text(label) }
                else OutlinedButton(onClick = { visit.focus(tab) }) { Text(label) }
            }
        }
        val tab = visit.active
        if (tab == null) {
            TerminalSources(visit, Modifier.weight(1f))
        } else {
            key(tab.key) { TerminalWindow(visit, tab, Modifier.weight(1f)) }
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
    Column(modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(16.dp), verticalArrangement = Arrangement.spacedBy(10.dp)) {
        Text("Pinned Onion source", style = MaterialTheme.typography.titleMedium)
        for (pin in visit.pins) {
            val label = "${visibleOperatorCommandArgument(serverProfileLabel(pin.label))} · ${pin.serverNodeId}"
            if (visit.selectedPin === pin) Text(label, style = MaterialTheme.typography.titleSmall)
            else OutlinedButton(onClick = { visit.selectSource(pin) }, enabled = !visit.busy) { Text(label) }
        }
        if (visit.selectedPin != null) {
            TextButton(onClick = visit::refresh, enabled = !visit.busy) { Text("Refresh profiles and receipts") }
        }
        if (visit.busy) Text("Waiting for the selected terminal source…")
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
        if (visit.choices.isNotEmpty() || visit.receipts.isNotEmpty()) {
            HorizontalDivider()
            Text("Open receipts", style = MaterialTheme.typography.titleMedium)
        }
        for (choice in visit.choices) {
            TerminalReceipt(choice.status)
            Row(horizontalArrangement = Arrangement.spacedBy(8.dp)) {
                if (choice.status.phase == MobileTerminalPhase.DETACHED) {
                    OutlinedButton(onClick = { visit.attach(choice) }, enabled = !visit.busy && visit.tabs.size < 4) { Text("Attach") }
                }
                OutlinedButton(onClick = { visit.lookup(choice) }, enabled = !visit.busy) { Text("Status") }
                if (choice.status.phase in listOf(MobileTerminalPhase.ATTACHED, MobileTerminalPhase.DETACHED)) {
                    TextButton(onClick = { visit.requestEnd(choice) }, enabled = !visit.busy) { Text("End terminal") }
                }
            }
        }
        for (receipt in visit.receipts.filter { saved ->
            visit.choices.none { it.status.requestId == saved.requestId && it.status.profile == saved.profile }
        }) {
            Text("${receipt.nodeId} · ${receipt.profile} · ${visibleOperatorCommandArgument(receipt.account)}\n" +
                "${receipt.requestId}\nUnresolved. A missing receipt on the original source is inconclusive.")
        }
        if (visit.tabs.size >= 4) Text("Four terminal tabs are open. Disconnect a tab to open another.")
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
private fun TerminalWindow(visit: RemoteTerminalVisit, tab: RemoteTerminalVisit.Tab, modifier: Modifier) {
    val ticket = visit.writer
    val status = tab.status
    var receiptLaidOut by remember(ticket) { mutableStateOf(false) }
    LaunchedEffect(ticket, receiptLaidOut) {
        if (ticket != null && receiptLaidOut) {
            withFrameNanos {}
            withFrameNanos {}
            visit.displayed(ticket, status)
        }
    }
    val density = LocalDensity.current
    val style = TextStyle(fontFamily = FontFamily.Monospace, fontSize = 13.sp, lineHeight = 17.sp, textDirection = TextDirection.Ltr)
    val measurer = rememberTextMeasurer()
    val glyph = measurer.measure(AnnotatedString("M"), style = style).size
    val clipboard = LocalClipboardManager.current
    Column(modifier.fillMaxWidth().padding(horizontal = 12.dp)) {
        TerminalReceipt(status, Modifier.onGloballyPositioned {
            val clipped = it.boundsInWindow()
            receiptLaidOut = it.size.height > 0 && it.size.width > 0 &&
                clipped.height + 0.5f >= it.size.height && clipped.width + 0.5f >= it.size.width
        })
        tab.notice?.let { Text(it, style = MaterialTheme.typography.bodySmall) }
        Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(8.dp)) {
            if (status.phase == MobileTerminalPhase.ATTACHED) {
                TextButton(onClick = { visit.detach(tab) }) { Text("Detach") }
            }
            TextButton(onClick = { visit.disconnect(tab) }) { Text("Disconnect tab") }
            if (tab.screen != null) {
                TextButton(onClick = { visit.copyText(tab)?.let { clipboard.setText(AnnotatedString(it)) } }) { Text("Copy screen") }
            }
        }
        val snapshot = tab.screen
        if (snapshot != null) {
            BoxWithConstraints(Modifier.weight(1f).fillMaxWidth().clipToBounds().background(TerminalBackground)) {
                val rowHeight = with(density) { glyph.height.coerceAtLeast(1).toDp() }
                val cols = with(density) { (maxWidth.toPx() / glyph.width.coerceAtLeast(1)).toInt() }.coerceIn(12, 160).toUShort()
                val rows = with(density) { (maxHeight.toPx() / glyph.height.coerceAtLeast(1)).toInt() }.coerceIn(4, 64).toUShort()
                LaunchedEffect(ticket, visit.inputReady, rows, cols) {
                    if (ticket != null && visit.inputReady) visit.resize(ticket, rows, cols)
                }
                Column(Modifier.fillMaxSize().pointerInput(ticket, rowHeight) {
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
                    for (row in snapshot.rows) {
                        Text(styled(row), modifier = Modifier.fillMaxWidth().height(rowHeight), style = style, softWrap = false, maxLines = 1)
                    }
                }
            }
            if (snapshot.scrollback > 0u) Text("Scrollback · ${snapshot.scrollback} rows above live view", style = MaterialTheme.typography.bodySmall)
        }
        if (ticket != null && visit.inputReady && status.phase == MobileTerminalPhase.ATTACHED) {
            key(ticket) { TerminalKeyboard(visit, ticket, snapshot?.applicationCursor == true) }
        } else if (status.phase == MobileTerminalPhase.ATTACHED) {
            Text("Waiting for the terminal receipt and writer epoch to be displayed.")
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
private fun TerminalKeyboard(visit: RemoteTerminalVisit, ticket: RemoteTerminalInputGate.Ticket<RemoteTerminalVisit.Tab>, applicationCursor: Boolean) {
    val clipboard = LocalClipboardManager.current
    var ime by remember { mutableStateOf(TextFieldValue()) }
    var ctrl by remember { mutableStateOf(false) }
    var alt by remember { mutableStateOf(false) }
    fun send(text: String, control: Boolean = ctrl, alternate: Boolean = alt) {
        ime = TextFieldValue()
        ctrl = false
        alt = false
        val bytes = remoteTerminalInput(text, control, alternate) ?: return
        visit.send(ticket, bytes)
    }
    fun key(key: TerminalKey) { send(remoteTerminalKey(key, applicationCursor), control = false) }
    Row(Modifier.horizontalScroll(rememberScrollState()), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
        TextButton(onClick = { ctrl = !ctrl }) { Text(if (ctrl) "Ctrl on" else "Ctrl") }
        TextButton(onClick = { alt = !alt }) { Text(if (alt) "Alt on" else "Alt") }
        TextButton(onClick = { clipboard.getText()?.text?.let { send(it, control = false, alternate = false) } }) { Text("Paste") }
        for ((label, code) in listOf("Esc" to TerminalKey.Escape, "Tab" to TerminalKey.Tab, "Enter" to TerminalKey.Enter,
            "Backspace" to TerminalKey.Backspace, "↑" to TerminalKey.Up, "↓" to TerminalKey.Down,
            "←" to TerminalKey.Left, "→" to TerminalKey.Right)) {
            TextButton(onClick = { key(code) }) { Text(label) }
        }
    }
    OutlinedTextField(
        value = ime,
        onValueChange = { changed ->
            ime = changed
            if (changed.composition == null && changed.text.isNotEmpty()) send(changed.text)
        },
        modifier = Modifier.fillMaxWidth().onFocusChanged { if (!it.isFocused) ime = TextFieldValue() }.onPreviewKeyEvent { event ->
            if (event.type != KeyEventType.KeyDown) return@onPreviewKeyEvent false
            val native = event.nativeKeyEvent
            val special = physicalTerminalKey(native.keyCode)
            if (special != null) {
                send(remoteTerminalKey(special, applicationCursor), control = false, alternate = native.isAltPressed || alt)
                return@onPreviewKeyEvent true
            }
            if (!native.isCtrlPressed && !native.isAltPressed) return@onPreviewKeyEvent false
            val codePoint = native.getUnicodeChar(if (native.isShiftPressed) AndroidKeyEvent.META_SHIFT_ON else 0)
            if (!Character.isValidCodePoint(codePoint) || codePoint <= 0) return@onPreviewKeyEvent false
            send(String(Character.toChars(codePoint)), control = native.isCtrlPressed || ctrl, alternate = native.isAltPressed || alt)
            true
        },
        label = { Text("Terminal input") },
        singleLine = true,
        keyboardOptions = KeyboardOptions(imeAction = ImeAction.Done, autoCorrectEnabled = false),
        keyboardActions = KeyboardActions(onDone = { key(TerminalKey.Enter) }),
    )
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
