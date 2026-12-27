package dev.harw.mobile

import android.Manifest
import android.content.pm.PackageManager
import android.view.ViewTreeObserver
import androidx.activity.compose.BackHandler
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.*
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.filled.*
import androidx.compose.material3.*
import androidx.compose.runtime.*
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.graphics.StrokeCap
import androidx.compose.ui.graphics.vector.ImageVector
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalFocusManager
import androidx.compose.ui.platform.LocalView
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.*
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.core.content.ContextCompat
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import java.util.Locale

// Host keeps its existing field, callbacks, policy, no-save registry and bottom insets.
// owner must have reference identity and be replaced on every visit or destination change.
@Composable
internal fun VoiceChatInput(
    owner: VoiceOwner,
    value: TextFieldValue,
    onValueChange: (TextFieldValue) -> Unit,
    hint: String,
    modifier: Modifier = Modifier,
    enabled: Boolean = true,
    readOnly: Boolean = false,
    validationError: String? = null,
    keyboardOptions: KeyboardOptions = KeyboardOptions.Default,
    leading: (@Composable () -> Unit)? = null,
    duringCapture: (@Composable RowScope.() -> Unit)? = null,
    actions: @Composable RowScope.() -> Unit,
) = key(owner) {
    val context = LocalContext.current
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val host = LocalView.current
    val focus = LocalFocusManager.current
    val editable = enabled && !readOnly
    val allowed by rememberUpdatedState(editable)
    fun permitted() = ContextCompat.checkSelfPermission(context, Manifest.permission.RECORD_AUDIO) ==
        PackageManager.PERMISSION_GRANTED
    var voice by remember { mutableStateOf(VoiceView()) }
    var expanded by remember { mutableStateOf(false) }
    val session = remember(host, lifecycle) {
        VoiceController(owner, {
            allowed && host.isAttachedToWindow && host.hasWindowFocus() &&
                lifecycle.currentState == Lifecycle.State.RESUMED && permitted()
        }) { voice = it }
    }
    val ask = rememberLauncherForActivityResult(ActivityResultContracts.RequestPermission()) { granted ->
        // Permission dialogs can retire an entire visit. Never start the recorder here.
        session.notice(if (granted) VoiceNotice.ALLOW else VoiceNotice.DENIED)
    }
    DisposableEffect(session) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE || event == Lifecycle.Event.ON_DESTROY) session.cancel()
        }
        val tree = host.viewTreeObserver
        val window = ViewTreeObserver.OnWindowFocusChangeListener { focused -> if (!focused) session.cancel() }
        lifecycle.addObserver(observer)
        tree.addOnWindowFocusChangeListener(window)
        onDispose {
            lifecycle.removeObserver(observer)
            if (tree.isAlive) tree.removeOnWindowFocusChangeListener(window)
            session.cancel()
        }
    }
    SideEffect { if (voice.active) session.revalidate() }
    BackHandler(voice.active || expanded) {
        if (voice.active) session.cancel() else expanded = false
    }
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier = modifier.fillMaxWidth(),
        shape = RoundedCornerShape(24.dp),
        color = if (validationError == null) colors.surfaceContainerHigh else colors.errorContainer,
        contentColor = if (validationError == null) colors.onSurface else colors.onErrorContainer,
    ) {
        BoxWithConstraints(Modifier.fillMaxWidth().padding(4.dp)) {
            val short = maxHeight < 152.dp
            val tight = maxHeight < 118.dp
            val lines = when {
                short -> 1
                maxHeight < 260.dp -> if (expanded) 4 else 2
                expanded -> 10
                else -> 4
            }
            Column(Modifier.fillMaxWidth()) {
                if (voice.active) {
                    VoiceRecording(voice, session, duringCapture)
                } else {
                    val message = voice.notice
                    if (message != null && !tight) {
                        Text(
                            stringResource(message.label()),
                            Modifier.heightIn(max = 48.dp).padding(horizontal = 12.dp).semantics { liveRegion = LiveRegionMode.Polite },
                            style = MaterialTheme.typography.labelMedium, maxLines = 2,
                            overflow = TextOverflow.Ellipsis,
                        )
                    }
                    val noticeReserve = if (message == null || tight) 0.dp else 48.dp
                    val concise = message?.let { stringResource(it.label()) }
                    BasicTextField(
                        value = value, enabled = enabled, readOnly = readOnly,
                        onValueChange = { session.notice(null); onValueChange(it) },
                        minLines = if (short) 1 else 2, maxLines = lines, keyboardOptions = keyboardOptions,
                        cursorBrush = SolidColor(colors.primary),
                        textStyle = MaterialTheme.typography.bodyLarge.copy(color = LocalContentColor.current),
                        modifier = Modifier.fillMaxWidth().heightIn(
                            min = minOf(44.dp, (maxHeight - 48.dp).coerceAtLeast(0.dp)),
                            max = (maxHeight - 48.dp - noticeReserve).coerceAtLeast(0.dp),
                        ).padding(horizontal = 12.dp, vertical = 6.dp).semantics {
                            contentDescription = hint
                            if (tight && concise != null) {
                                stateDescription = concise
                                liveRegion = LiveRegionMode.Polite
                            }
                            if (validationError != null) error(validationError)
                        },
                        decorationBox = { edit ->
                            Box {
                                if (value.text.isEmpty()) Text(
                                    if (tight && concise != null) concise else hint, maxLines = 1, overflow = TextOverflow.Ellipsis,
                                    color = colors.onSurfaceVariant, style = MaterialTheme.typography.bodyLarge,
                                )
                                edit()
                            }
                        },
                    )
                    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                        Row(Modifier.weight(1f).horizontalScroll(rememberScrollState())) {
                            leading?.invoke()
                            if (!short) VoiceButton(
                                if (expanded) Icons.Filled.UnfoldLess else Icons.Filled.UnfoldMore,
                                if (expanded) R.string.voice_collapse else R.string.voice_expand,
                            ) { expanded = !expanded }
                        }
                        VoiceButton(Icons.Filled.Mic, if (message == VoiceNotice.CONTINUE)
                            R.string.voice_resume else R.string.voice_mic, editable) {
                            if (!owner.current()) session.notice(VoiceNotice.UNAVAILABLE)
                            else if (!permitted()) {
                                try { ask.launch(Manifest.permission.RECORD_AUDIO) }
                                catch (_: RuntimeException) { session.notice(VoiceNotice.DENIED) }
                            } else {
                                focus.clearFocus()
                                session.begin(value)
                            }
                        }
                        actions()
                    }
                }
            }
        }
    }
}

@Composable
private fun VoiceRecording(
    voice: VoiceView, session: VoiceController, duringCapture: (@Composable RowScope.() -> Unit)?,
) {
    val pending = voice.phase == VoicePhase.TRANSCRIBING || voice.phase == VoicePhase.PREPARING_SEND ||
        voice.phase == VoicePhase.SENDING
    Row(Modifier.fillMaxWidth().padding(start = 8.dp), verticalAlignment = Alignment.CenterVertically) {
        Text(
            stringResource(voice.phase.label()),
            Modifier.weight(1f).semantics { liveRegion = LiveRegionMode.Polite },
            maxLines = 1, overflow = TextOverflow.Ellipsis, style = MaterialTheme.typography.labelLarge,
        )
        Text(voiceClock(voice.capturedMs), style = MaterialTheme.typography.labelLarge)
        if (!pending) VoiceButton(Icons.Filled.Pause, R.string.voice_pause, voice.canFinish) {
            session.transcribe(pauseAfter = true)
        }
        duringCapture?.invoke(this)
    }
    if (pending) {
        voice.preview?.let { partial ->
            Text(partial, Modifier.fillMaxWidth().padding(horizontal = 8.dp).heightIn(max = 48.dp),
                style = MaterialTheme.typography.bodyMedium, maxLines = 2, overflow = TextOverflow.Ellipsis)
        }
        val percent = voice.percent
        if (percent == null) LinearProgressIndicator(Modifier.fillMaxWidth())
        else LinearProgressIndicator(progress = { percent / 100f }, modifier = Modifier.fillMaxWidth())
    }
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        VoiceButton(Icons.Filled.Close, if (voice.phase == VoicePhase.SENDING)
            R.string.voice_dismiss else R.string.voice_cancel) { session.cancel() }
        VoiceWave(voice.peaks, 1f, Modifier.weight(1f))
        if (!pending) {
            VoiceButton(Icons.Filled.StopCircle, R.string.voice_transcribe, voice.canFinish) {
                session.transcribe()
            }
            val enabled = voice.canFinish && voice.directAllowed
            val colors = MaterialTheme.colorScheme
            val label = stringResource(if (voice.directAllowed) R.string.voice_send else R.string.voice_disabled)
            VoiceTip(label) {
                FilledIconButton(
                    onClick = session::sendTranscript, enabled = enabled, modifier = Modifier.size(48.dp),
                    colors = IconButtonDefaults.filledIconButtonColors(
                        containerColor = colors.harwAccentButtonContainer(true),
                        contentColor = colors.harwAccentButtonContent(true),
                        disabledContainerColor = colors.harwAccentButtonContainer(false),
                        disabledContentColor = colors.harwAccentButtonContent(false),
                    ),
                ) { Icon(Icons.Filled.ArrowUpward, label) }
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
private fun VoiceTip(label: String, content: @Composable () -> Unit) {
    TooltipBox(
        positionProvider = TooltipDefaults.rememberTooltipPositionProvider(positioning = TooltipAnchorPosition.Above),
        tooltip = { PlainTooltip { Text(label) } }, state = rememberTooltipState(),
    ) { content() }
}

@Composable
private fun VoiceButton(icon: ImageVector, labelId: Int, enabled: Boolean = true, click: () -> Unit) {
    val label = stringResource(labelId)
    VoiceTip(label) {
        IconButton(onClick = click, enabled = enabled, modifier = Modifier.size(48.dp)) { Icon(icon, label) }
    }
}

private fun voiceClock(ms: Long): String {
    val seconds = ms.coerceAtLeast(0) / 1000
    return String.format(Locale.ROOT, "%d:%02d", seconds / 60, seconds % 60)
}

// Only an authorized, committed message can create this projection. No recording URL or raw audio.
@Composable
internal fun VoicePlayback(
    peaks: List<Float>, positionMs: Long, durationMs: Long, playing: Boolean, available: Boolean,
    onToggle: () -> Unit, onStop: () -> Unit,
) {
    val owner = LocalLifecycleOwner.current.lifecycle
    val latestStop by rememberUpdatedState(onStop)
    DisposableEffect(owner) {
        val observer = LifecycleEventObserver { _, event -> if (event == Lifecycle.Event.ON_PAUSE) latestStop() }
        owner.addObserver(observer)
        onDispose { owner.removeObserver(observer); latestStop() }
    }
    if (!available) {
        LaunchedEffect(available) { latestStop() }
        Text(stringResource(R.string.voice_unavailable))
        return
    }
    val progress = if (durationMs <= 0) 0f else (positionMs.toFloat() / durationMs).coerceIn(0f, 1f)
    Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
        VoiceButton(if (playing) Icons.Filled.Pause else Icons.Filled.PlayArrow,
            if (playing) R.string.voice_pause_play else R.string.voice_play, durationMs > 0) { onToggle() }
        VoiceWave(peaks, progress, Modifier.weight(1f).semantics {
            progressBarRangeInfo = ProgressBarRangeInfo(progress, 0f..1f)
        })
        Text(stringResource(R.string.voice_time, voiceClock(positionMs), voiceClock(durationMs)),
            style = MaterialTheme.typography.labelMedium)
    }
}

@Composable
private fun VoiceWave(peaks: List<Float>, progress: Float, modifier: Modifier) {
    val ink = LocalContentColor.current
    Canvas(modifier.height(36.dp)) {
        if (peaks.isEmpty() || size.width <= 0f) return@Canvas
        val count = minOf(peaks.size, 64, (size.width / 4.dp.toPx()).toInt().coerceAtLeast(1))
        val pitch = size.width / count
        repeat(count) { i ->
            val start = i * peaks.size / count
            val end = (i + 1) * peaks.size / count
            var peak = 0f
            for (j in start until end) if (peaks[j].isFinite()) peak = maxOf(peak, peaks[j].coerceIn(0f, 1f))
            val half = (peak * size.height * .44f).coerceAtLeast(0.5.dp.toPx())
            val x = (i + .5f) * pitch
            drawLine(if (x <= size.width * progress) ink else ink.copy(alpha = .35f),
                Offset(x, center.y - half), Offset(x, center.y + half),
                strokeWidth = minOf(2.5.dp.toPx(), pitch * .6f), cap = StrokeCap.Round)
        }
    }
}

private fun VoicePhase.label() = when (this) {
    VoicePhase.EDIT -> R.string.voice_mic
    VoicePhase.STARTING -> R.string.voice_starting
    VoicePhase.LIVE -> R.string.voice_live
    VoicePhase.TRANSCRIBING, VoicePhase.PREPARING_SEND -> R.string.voice_working
    VoicePhase.SENDING -> R.string.voice_sending
}

private fun VoiceNotice.label() = when (this) {
    VoiceNotice.ALLOW -> R.string.voice_allow
    VoiceNotice.DENIED -> R.string.voice_denied
    VoiceNotice.UNAVAILABLE -> R.string.voice_unavailable
    VoiceNotice.INVALID -> R.string.voice_invalid
    VoiceNotice.UNCERTAIN -> R.string.voice_uncertain
    VoiceNotice.INSERTED -> R.string.voice_inserted
    VoiceNotice.SENT -> R.string.voice_sent
    VoiceNotice.SILENT -> R.string.voice_silent
    VoiceNotice.EXPIRED -> R.string.voice_expired
    VoiceNotice.CONTINUE -> R.string.voice_continue
    VoiceNotice.HANDED_OFF -> R.string.voice_handoff
}
