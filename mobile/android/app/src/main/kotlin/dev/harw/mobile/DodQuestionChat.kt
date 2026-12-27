package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.WindowInsets
import androidx.compose.foundation.layout.fillMaxHeight
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.layout.safeDrawing
import androidx.compose.foundation.layout.widthIn
import androidx.compose.foundation.layout.windowInsetsPadding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material.icons.outlined.Stop
import androidx.compose.material.icons.outlined.Tune
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.ExperimentalMaterial3Api
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.ModalBottomSheet
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.material3.rememberModalBottomSheetState
import androidx.compose.runtime.Composable
import androidx.compose.runtime.CompositionLocalProvider
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.saveable.LocalSaveableStateRegistry
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.Dialog
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import uniffi.harw_mobile_ffi.MobileTemporaryChatDestination

internal fun requestDodChatDismiss(hasContent: Boolean, confirm: () -> Unit, close: () -> Unit) {
    if (hasContent) confirm() else close()
}

/** A separate, tool-free temporary model. There is deliberately no DoD answer callback in this view. */
@Composable
internal fun DodQuestionChat(
    facts: DodHelpFacts,
    current: () -> Boolean,
    startLocal: (() -> Boolean)?,
    onClose: () -> Unit,
) {
    val context = LocalContext.current
    val owner = LocalLifecycleOwner.current
    val jobs = rememberCoroutineScope()
    val latest by rememberUpdatedState(facts)
    val visit = remember {
        TemporaryChatVisit(context, jobs, modelInput = { text -> latest.message(text) { context.getString(it) } })
    }
    var confirmLeaving by remember(visit) { mutableStateOf(false) }
    DisposableEffect(visit, owner) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_STOP) {
                visit.end()
                onClose()
            }
        }
        owner.lifecycle.addObserver(observer)
        visit.prepare()
        onDispose {
            owner.lifecycle.removeObserver(observer)
            visit.end()
        }
    }
    Dialog(
        onDismissRequest = {
            requestDodChatDismiss(visit.hasContent, { confirmLeaving = true }, onClose)
        },
        properties = DialogProperties(
            usePlatformDefaultWidth = false, decorFitsSystemWindows = false,
            securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = !visit.hasContent,
        ),
    ) {
        CompositionLocalProvider(LocalSaveableStateRegistry provides null) {
            Box(
                Modifier.fillMaxSize().windowInsetsPadding(WindowInsets.safeDrawing).padding(horizontal = 12.dp, vertical = 10.dp),
                contentAlignment = Alignment.BottomCenter,
            ) {
                DodChatPanel(
                    visit, facts, current, startLocal, confirmLeaving, { confirmLeaving = it }, onClose,
                )
            }
        }
    }
}

@OptIn(ExperimentalMaterial3Api::class)
@Composable
internal fun DodChatPanel(
    visit: TemporaryChatVisit,
    facts: DodHelpFacts,
    current: () -> Boolean,
    startLocal: (() -> Boolean)?,
    confirmLeaving: Boolean,
    onConfirmLeaving: (Boolean) -> Unit,
    onClose: () -> Unit,
) {
    var models by remember(visit) { mutableStateOf(false) }
    var consent by remember(visit) { mutableStateOf<MobileTemporaryChatDestination?>(null) }
    var approved by remember(visit) { mutableStateOf<String?>(null) }
    val place = visit.destination
    val context = LocalContext.current
    val running = visit.running != null
    val summary = remember(facts, context) { facts.summary { context.getString(it) } }
    val fits = remember(facts, context, visit.draft) { facts.fits(visit.draft) { context.getString(it) } }
    fun send() {
        val selected = visit.destination ?: return
        if (!fits || !visit.canSend || !current() || selected != place) return
        if (selected.onDevice || selected.binding == approved) visit.requestSend() else consent = selected
    }
    Surface(
        modifier = Modifier.widthIn(max = 560.dp).fillMaxWidth().heightIn(max = 700.dp).fillMaxHeight(0.9f),
        shape = RoundedCornerShape(24.dp), color = MaterialTheme.colorScheme.surfaceContainerLow,
    ) {
        BoxWithConstraints(Modifier.fillMaxSize()) {
            val short = maxHeight < 360.dp
            Column(
                Modifier.fillMaxSize().padding(horizontal = cardInset, vertical = if (short) 4.dp else 12.dp),
                verticalArrangement = Arrangement.spacedBy(if (short) 2.dp else 8.dp),
            ) {
                Row(Modifier.fillMaxWidth(), verticalAlignment = Alignment.CenterVertically) {
                    Text(
                        stringResource(R.string.dod_chat_title), Modifier.weight(1f).semantics { heading() },
                        style = MaterialTheme.typography.titleMedium, maxLines = 1, overflow = TextOverflow.Ellipsis,
                    )
                    if (!visit.locked) IconButton(onClick = { models = true }) {
                        Icon(Icons.Outlined.Tune, stringResource(R.string.dod_chat_choose))
                    }
                    IconButton(onClick = onClose) {
                        Icon(Icons.Outlined.Close, stringResource(R.string.dod_chat_end))
                    }
                }
                val scroll = rememberScrollState()
                var end by remember(visit) { androidx.compose.runtime.mutableIntStateOf(0) }
                val nearEnd = with(androidx.compose.ui.platform.LocalDensity.current) { 48.dp.roundToPx() }
                LaunchedEffect(scroll.maxValue, visit.turns.size, visit.problem, fits) {
                    if (scroll.maxValue == Int.MAX_VALUE) return@LaunchedEffect
                    if (!fits || visit.problem != null || (visit.turns.isNotEmpty() && scroll.value >= end - nearEnd)) {
                        scroll.scrollTo(scroll.maxValue)
                    }
                    end = scroll.maxValue
                }
                Column(
                    Modifier.fillMaxWidth().weight(1f).verticalScroll(scroll).padding(vertical = 4.dp),
                    verticalArrangement = Arrangement.spacedBy(12.dp),
                ) {
                    if (place != null) {
                        Text(
                            if (place.onDevice) stringResource(R.string.temporary_chat_target_phone, place.model)
                            else stringResource(R.string.temporary_chat_target_api, place.provider, place.model, place.origin),
                            style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.primary,
                        )
                    } else if (visit.problem == null && visit.closed == null) {
                        Text(stringResource(R.string.temporary_chat_loading))
                    }
                    if (visit.turns.isEmpty()) {
                        Text(stringResource(R.string.dod_chat_description), style = MaterialTheme.typography.bodyMedium)
                        StatusMessage(summary)
                        val suggestion = stringResource(
                            when {
                                facts.specific -> R.string.dod_chat_suggest_response
                                facts.uncertain -> R.string.dod_chat_suggest_delayed
                                else -> R.string.dod_chat_suggest_inbox
                            },
                        )
                        if (visit.draft.isBlank()) TextButton(onClick = { visit.draft = suggestion }) { Text(suggestion) }
                    }
                    for (turn in visit.turns) key(turn.id) { TemporaryTurn(turn) }
                    if (!fits) StatusMessage(stringResource(R.string.temporary_chat_error_too_long), error = true)
                    (visit.closed ?: visit.problem)?.let { issue ->
                        StatusMessage(stringResource(issue), error = issue != R.string.temporary_chat_host_starting)
                        if (issue == R.string.temporary_chat_error_host && startLocal != null) {
                            TextButton(onClick = { if (current() && startLocal()) visit.hostStarting() }) {
                                Text(stringResource(R.string.directory_start_local_host))
                            }
                        }
                        if (place == null && visit.closed == null) {
                            TextButton(onClick = { models = true }) { Text(stringResource(R.string.dod_chat_choose)) }
                            TextButton(onClick = visit::prepare) { Text(stringResource(R.string.temporary_chat_retry)) }
                        }
                    }
                }
                if (visit.closed == null) BoundVoiceInput(
                    VoiceRoute(VoiceSlot.ADVICE, listOf(visit, place, facts),
                        { current() && visit.shown && visit.closed == null && visit.destination == place },
                        { proposed -> facts.fits(proposed) { context.getString(it) } }),
                    visit.draft, { visit.draft = it },
                    stringResource(R.string.dod_chat_hint),
                    duringCapture = {
                        if (running) FilledIconButton(onClick = visit::stop) {
                            Icon(Icons.Outlined.Stop, stringResource(R.string.temporary_chat_stop))
                        }
                    },
                    keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
                ) {
                    if (running) FilledIconButton(onClick = visit::stop) {
                        Icon(Icons.Outlined.Stop, stringResource(R.string.temporary_chat_stop))
                    } else FilledIconButton(enabled = visit.canSend && fits, onClick = ::send) {
                        Icon(Icons.AutoMirrored.Outlined.Send, stringResource(R.string.temporary_chat_send))
                    }
                }
            }
        }
    }
    if (models && !visit.locked) ModalBottomSheet(
        onDismissRequest = { models = false },
        sheetState = rememberModalBottomSheetState(skipPartiallyExpanded = true),
    ) {
        LocalModelSheet(
            onChanged = {}, canChange = { !visit.locked && current() }, newChat = true,
            pendingSelection = place?.selection ?: visit.selection,
            onPick = {
                if (current()) {
                    approved = null
                    visit.chooseModel(it)
                }
                models = false
            },
        )
    }
    if (confirmLeaving) AlertDialog(
        onDismissRequest = { onConfirmLeaving(false) },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
        title = { Text(stringResource(R.string.temporary_chat_end_title)) },
        text = { Text(stringResource(R.string.temporary_chat_end_detail)) },
        confirmButton = {
            TextButton(onClick = onClose) { Text(stringResource(R.string.temporary_chat_end_confirm)) }
        },
        dismissButton = {
            TextButton(onClick = { onConfirmLeaving(false) }) { Text(stringResource(R.string.common_cancel)) }
        },
    )
    consent?.let { destination ->
        AlertDialog(
            onDismissRequest = { consent = null },
            properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn),
            title = { Text(stringResource(R.string.dod_chat_external)) },
            text = {
                Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                    Text(stringResource(R.string.temporary_chat_card_api, destination.provider, destination.model, destination.origin))
                    Text(stringResource(R.string.dod_chat_external_detail))
                    Text(summary)
                    Text(stringResource(R.string.temporary_chat_card_retention), style = MaterialTheme.typography.bodySmall)
                }
            },
            confirmButton = {
                TextButton(onClick = {
                    consent = null
                    if (visit.destination == destination && current() && fits && visit.canSend) {
                        approved = destination.binding
                        visit.requestSend()
                    }
                }) { Text(stringResource(R.string.temporary_chat_send)) }
            },
            dismissButton = { TextButton(onClick = { consent = null }) { Text(stringResource(R.string.common_cancel)) } },
        )
    }
}
