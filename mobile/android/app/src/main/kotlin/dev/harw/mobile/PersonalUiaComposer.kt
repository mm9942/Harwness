package dev.harw.mobile

import androidx.activity.compose.BackHandler
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.size
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Send
import androidx.compose.material.icons.outlined.Close
import androidx.compose.material3.AssistChip
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.FilledIconButton
import androidx.compose.material3.FilterChip
import androidx.compose.material3.FilterChipDefaults
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButtonDefaults
import androidx.compose.material3.InputChip
import androidx.compose.material3.InputChipDefaults
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileChatSettingsPurpose
import uniffi.harw_mobile_ffi.MobileChatSettingsRestriction
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole
import uniffi.harw_mobile_ffi.personalMemoryMessage

private const val MaxPersonalUiaMessageBytes = 4 * 1024

/** Starts a question that the host answers from its own setup checks. */
private const val SetupDirective = "/setup"

/** Null lets the rules of the coordinator choose. The others are never offered for a message. */
internal val PersonalUiaTurnPurposes: List<MobileChatSettingsPurpose?> = listOf(
    null, MobileChatSettingsPurpose.CONVERSE, MobileChatSettingsPurpose.EXPLAIN,
    MobileChatSettingsPurpose.EXPLORE_IDEA, MobileChatSettingsPurpose.DRAFT, MobileChatSettingsPurpose.PLAN,
    MobileChatSettingsPurpose.RESEARCH, MobileChatSettingsPurpose.RECALL, MobileChatSettingsPurpose.EXECUTE,
    MobileChatSettingsPurpose.FOLLOW_UP,
)

private val PersonalUiaTurnRestrictions: List<MobileChatSettingsRestriction?> = listOf(
    null, MobileChatSettingsRestriction.DISCUSS_ONLY, MobileChatSettingsRestriction.NO_TOOLS,
    MobileChatSettingsRestriction.READ_ONLY,
)

/** What the host reported as applied to one reply. Without a report nothing is shown. */
internal class PersonalUiaAppliedTurn(
    val purposes: List<MobileChatSettingsPurpose>,
    val restriction: MobileChatSettingsRestriction?,
)

/**
 * What the owner chose for the messages of one conversation. It stays until the owner changes it
 * or selects another assistant. The host decides what it applies.
 */
internal class PersonalUiaTurnChoice {
    private var slot: Any? = null

    var purpose by mutableStateOf<MobileChatSettingsPurpose?>(null)
    var restriction by mutableStateOf<MobileChatSettingsRestriction?>(null)

    /** Only for the reply just received. */
    var applied by mutableStateOf<PersonalUiaAppliedTurn?>(null)

    val isDefault: Boolean get() = purpose == null && restriction == null

    fun bind(slot: Any) {
        if (this.slot === slot) return
        this.slot = slot
        purpose = null
        restriction = null
        applied = null
    }

    /** A message never leaves without its choice. */
    fun sendable(permit: PersonalUiaComposerPermit): Boolean = isDefault || permit.choiceSupported
}

/** UI latch minted only for a newly confirmed native submit proof in this visit. */
internal class PersonalUiaComposerPermit(
    /** The connection of this proof applies a purpose and a restriction. */
    val choiceSupported: Boolean = false,
) {
    var used by mutableStateOf(false)
        private set

    var invalidated by mutableStateOf(false)
        private set
    private var draftValue by mutableStateOf("")
    var voiceEditRevision = 0L
        private set

    fun voiceSelectionChanged() {
        if (voiceEditRevision == Long.MAX_VALUE) invalidate() else voiceEditRevision++
    }

    var draft: String
        get() = draftValue
        set(value) {
            if (draftValue != value) voiceSelectionChanged()
            draftValue = value
        }

    fun invalidate() {
        invalidated = true
    }

    fun acceptDocument(expected: String, preview: String): Boolean {
        if (used || invalidated || draft != expected || !validPersonalUiaMessage(preview)) return false
        draft = preview
        return true
    }

    /** Puts /setup before the draft. It never drops what the owner wrote and never sends it. */
    fun askSetup(): Boolean {
        if (used || invalidated) return false
        draft = setupQuestionDraft(draft) ?: return false
        return true
    }

    fun consume(): Boolean {
        if (used || invalidated) return false
        used = true
        return true
    }
}

/** Only unsent text can cross a manual refresh within the same foreground selection. */
internal class PersonalUiaRetainedDraft(private val slot: Any, private val text: String) {
    fun restore(current: Any, fresh: PersonalUiaComposerPermit) {
        if (current === slot && !fresh.used && !fresh.invalidated && fresh.draft.isEmpty()) fresh.draft = text
    }
}

internal enum class PersonalUiaSubmitState { Sending, Confirmed, RefreshRequired, Stopped }

internal enum class PersonalUiaWriting { Hidden, Ready, ReadOnly, Reading, Older, Queue }

/**
 * What the writing area shows for the loaded page. An open message outcome is settled first.
 * While a reply is still running ([replying]) new text only joins the next messages.
 */
internal fun personalUiaWriting(
    loaded: Boolean, outcomeOpen: Boolean, permitted: Boolean, interactive: Boolean, older: Boolean,
    replying: Boolean = false,
): PersonalUiaWriting = when {
    replying -> PersonalUiaWriting.Queue
    !loaded || outcomeOpen -> PersonalUiaWriting.Hidden
    permitted -> PersonalUiaWriting.Ready
    older -> PersonalUiaWriting.Older
    interactive -> PersonalUiaWriting.ReadOnly
    else -> PersonalUiaWriting.Reading
}

internal fun validPersonalUiaMessage(text: String): Boolean {
    if (text.length > MaxPersonalUiaMessageBytes || text.isBlank() ||
        text.any { it.isISOControl() && it !in "\n\r\t" }
    ) return false
    val utf8 = runCatching { text.encodeToByteArray(throwOnInvalidSequence = true) }.getOrNull() ?: return false
    return utf8.size <= MaxPersonalUiaMessageBytes
}

/** Like the host, this reads only the first word and removes no blanks before it. */
internal fun isSetupQuestion(text: String): Boolean =
    text.startsWith(SetupDirective) && text.getOrNull(SetupDirective.length)?.isWhitespace() != false

/** /setup without a question after it. */
internal fun emptySetupQuestion(text: String): Boolean =
    isSetupQuestion(text) && text.substring(SetupDirective.length).isBlank()

/** The draft as a setup question, or null if it is another command or gets too long. */
internal fun setupQuestionDraft(draft: String): String? {
    val rest = draft.trimStart()
    val question = when {
        rest == SetupDirective -> "$SetupDirective "
        isSetupQuestion(rest) -> rest
        rest.startsWith("/") -> return null
        else -> "$SetupDirective $rest"
    }
    return question.takeIf(::validPersonalUiaMessage)
}

@Composable
internal fun PersonalUiaComposer(
    permit: PersonalUiaComposerPermit,
    label: String,
    sendLabel: String,
    limitLabel: String,
    pausedLabel: String,
    reopenLabel: String,
    canReopen: Boolean,
    onReopen: () -> Unit,
    canSubmitNow: () -> Boolean,
    readingPart: () -> Boolean,
    onSubmit: (String) -> Unit,
    picks: PersonalUiaMemoryPicks? = null,
    choice: PersonalUiaTurnChoice? = null,
    files: PersonalUiaFileBar? = null,
    /** The approval command for the operator. Null means that the host did not report setup questions. */
    setupApproval: String? = null,
) {
    if (permit.used) return
    // Outside the paused view, so an upload survives the end of the proof.
    val scope = rememberCoroutineScope()
    var tools by remember(permit) { mutableStateOf(false) }
    val hasTools = setupApproval != null || (permit.choiceSupported && (choice != null || files != null))
    val currentProof by rememberUpdatedState(canSubmitNow)
    var expired by remember(permit) { mutableStateOf(false) }
    // A continuation temporarily borrows the native connection. Keep the draft
    // while the dialog blocks submission, then recheck the original proof.
    val paused by rememberUpdatedState(readingPart)
    if (permit.invalidated || expired || (!paused() && !canSubmitNow())) {
        ChatExtras {
            if (choice != null) PersonalUiaTurnChips(choice, permit, expanded = false)
            if (permit.draft.isNotEmpty()) ChatInput(permit.draft, {}, label, readOnly = true, maxLines = 5) {}
            if (files != null) PersonalUiaFileArea(files, permit, writable = false)
        }
        Text(
            pausedLabel,
            style = MaterialTheme.typography.bodyMedium,
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
        OutlinedButton(enabled = canReopen && files?.busy != true, onClick = onReopen) { Text(reopenLabel) }
        return
    }
    LaunchedEffect(permit) {
        // This only reads a local native flag. It never renews authority or contacts the server.
        while (paused() || currentProof()) delay(500)
        expired = true
    }
    if (files != null) {
        LaunchedEffect(files, permit) { if (permit.choiceSupported && files.offer == null) files.ask() }
        LaunchedEffect(files, permit) {
            // Text that an ended visit left with its files returns once, before new text is kept.
            snapshotFlow { Triple(files.draft, files.outgoing(), permit.draft) }.collect {
                files.restore(permit)
                files.keep(permit)
            }
        }
    }
    LaunchedEffect(picks, picks?.rows?.isEmpty()) {
        // Shows in time that an entry has to be chosen again. It never contacts the server.
        while (picks != null && picks.rows.isNotEmpty()) {
            picks.refresh()
            delay(1_000)
        }
    }
    val valid = validPersonalUiaMessage(permit.draft)
    val fits = picks?.fits(permit.draft) ?: true
    val sendable = choice?.sendable(permit) ?: true
    val command = picks != null && picks.rows.isNotEmpty() && permit.draft.trimStart().startsWith("/")
    // The names of the entries count toward the same limit.
    val tooLong = valid && !fits && !command && picks?.rows?.all { it.current } == true
    BackHandler(enabled = hasTools && tools) { tools = false }
    ChatExtras {
        // Keep every selected input, disclosure, warning and in-progress upload visible with tools closed.
        if (choice != null) PersonalUiaTurnChips(choice, permit, expanded = tools)
        if (picks != null && (picks.rows.isNotEmpty() || picks.refused)) MemoryPickChips(picks)
        if (command) {
            Text(
                stringResource(R.string.memory_pick_command),
                style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
        }
        if (files != null) PersonalUiaFileArea(files, permit, writable = true, showPicker = tools)
        if (setupApproval != null && (tools || isSetupQuestion(permit.draft))) {
            SetupQuestionArea(permit, setupApproval, writable = files?.busy != true)
        }
    }
    val unasked = setupApproval != null && emptySetupQuestion(permit.draft)
    fun dispatch() {
        val text = permit.draft
        if (setupApproval != null && emptySetupQuestion(text)) return
        // Null keeps the draft and the proof while an entry has to be chosen again.
        val message = if (picks == null) text else picks.compose(text)
        val allowed = choice?.sendable(permit) ?: true
        if (message != null && allowed && !paused() && validPersonalUiaMessage(message) && canSubmitNow() &&
            permit.consume()
        ) {
            permit.draft = ""
            files?.leave()
            onSubmit(message)
        }
    }
    val palette = MaterialTheme.colorScheme
    var typed by remember(permit) { mutableStateOf(TextFieldValue(permit.draft, TextRange(permit.draft.length))) }
    // A text from elsewhere puts the cursor at its end. The permit stays the only source of the message.
    val field = if (typed.text == permit.draft) typed
    else TextFieldValue(permit.draft, TextRange(permit.draft.length))
    val invalid = permit.draft.isNotBlank() && (!valid || tooLong)
    BoundVoiceInput(
        route = VoiceRoute(VoiceSlot.PERSONAL, permit, {
            !permit.used && !permit.invalidated && !paused() && currentProof() && files?.busy != true
        }, ::validPersonalUiaMessage, allowDirect = permit.draft.isEmpty() && files?.outgoing() == null &&
            files?.sendable(permit) != false && picks?.rows.isNullOrEmpty() && sendable && !unasked,
            personal = PersonalVoiceEditor(permit, { inserted, cursor ->
                typed = TextFieldValue(inserted, TextRange(cursor))
                tools = false
            }, { inserted ->
                if (!permit.used && !permit.invalidated && !paused() && currentProof() &&
                    inserted == permit.draft && validPersonalUiaMessage(inserted) &&
                    !inserted.trimStart().startsWith("/") && !isSetupQuestion(inserted) &&
                    files?.outgoing() == null && files?.sendable(permit) != false &&
                    picks?.rows.isNullOrEmpty() && choice?.sendable(permit) != false
                ) dispatch()
            })),
        value = field,
        onValueChange = {
            if (!permit.invalidated && it.text.length <= MaxPersonalUiaMessageBytes) {
                if (it.text != permit.draft) tools = false
                else if (it.selection != field.selection) permit.voiceSelectionChanged()
                typed = it
                permit.draft = it.text
            }
        },
        readOnly = files?.busy == true, hint = label, validationError = limitLabel.takeIf { invalid },
        leading = if (hasTools) { { ChatToolsButton(tools) { tools = !tools } } } else null,
    ) {
        FilledIconButton(
            enabled = valid && !unasked && fits && sendable && !paused() && files?.sendable(permit) != false,
            colors = IconButtonDefaults.filledIconButtonColors(
                containerColor = palette.harwAccentButtonContainer(true),
                contentColor = palette.harwAccentButtonContent(true),
                disabledContainerColor = palette.harwAccentButtonContainer(false),
                disabledContentColor = palette.harwAccentButtonContent(false),
            ),
            onClick = {
                val text = permit.draft
                if (files?.outgoing() == null) dispatch()
                // The proof can end during the upload. Then nothing is sent and the files stay uploaded.
                else scope.launch { if (files.upload() && permit.draft == text) dispatch() }
            },
        ) { Icon(Icons.AutoMirrored.Outlined.Send, contentDescription = sendLabel) }
    }
    if (invalid || tools || permit.draft.length >= MaxPersonalUiaMessageBytes / 2) Text(
        limitLabel, style = MaterialTheme.typography.bodySmall,
        color = if (invalid) palette.error else palette.onSurfaceVariant,
    )
}

/** Turns the draft into a setup question. The owner still writes and sends it like every message. */
@Composable
private fun SetupQuestionArea(permit: PersonalUiaComposerPermit, approval: String, writable: Boolean) {
    val draft = permit.draft
    if (isSetupQuestion(draft)) {
        if (emptySetupQuestion(draft)) {
            Text(
                stringResource(R.string.uia_setup_ask_empty),
                style = MaterialTheme.typography.bodySmall,
                modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
            )
        }
        SetupApprovalNote(approval)
        return
    }
    val possible = setupQuestionDraft(draft) != null
    AssistChip(
        enabled = writable && possible,
        onClick = { permit.askSetup() },
        label = { Text(stringResource(R.string.uia_setup_ask)) },
    )
    // While /setup is being typed by hand there is nothing to explain.
    if (!possible && !SetupDirective.startsWith(draft.trimStart())) {
        Text(stringResource(R.string.uia_setup_ask_kept), style = MaterialTheme.typography.bodySmall)
    }
}

/** The choice for the next message and what the host applied to the last one. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun PersonalUiaTurnChips(choice: PersonalUiaTurnChoice, permit: PersonalUiaComposerPermit, expanded: Boolean) {
    val applied = choice.applied
    if (applied != null) {
        val purposes = applied.purposes.map { stringResource(it.turnLabel()) }.joinToString(", ")
        val restriction = applied.restriction?.let { stringResource(it.chatSettingsLabel()) }
        Text(
            stringResource(R.string.uia_turn_applied, listOfNotNull(purposes, restriction).joinToString(" · ")),
            style = MaterialTheme.typography.labelSmall,
        )
    }
    val supported = permit.choiceSupported
    if (choice.isDefault && (!supported || !expanded)) return
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        TurnChip(
            title = R.string.uia_turn_purpose,
            value = choice.purpose,
            options = if (supported) PersonalUiaTurnPurposes else listOf(null),
            name = { it.turnLabel() },
            onChoose = { choice.purpose = it },
        )
        TurnChip(
            title = R.string.uia_turn_restriction,
            value = choice.restriction,
            options = if (supported) PersonalUiaTurnRestrictions else listOf(null),
            name = { it.chatSettingsLabel() },
            onChoose = { choice.restriction = it },
        )
    }
    if (!supported) {
        Text(
            stringResource(R.string.uia_turn_unsupported),
            style = MaterialTheme.typography.bodySmall,
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
    }
}

@Composable
private fun <T : Any> TurnChip(title: Int, value: T?, options: List<T?>, name: (T?) -> Int, onChoose: (T?) -> Unit) {
    var open by remember { mutableStateOf(false) }
    Box {
        FilterChip(
            selected = value != null,
            border = null,
            colors = FilterChipDefaults.filterChipColors(containerColor = MaterialTheme.colorScheme.surfaceContainer),
            onClick = { open = true },
            label = { Text(stringResource(title, stringResource(name(value)))) },
        )
        DropdownMenu(expanded = open, onDismissRequest = { open = false }) {
            options.forEach { option ->
                DropdownMenuItem(
                    text = { Text(stringResource(name(option))) },
                    onClick = {
                        open = false
                        onChoose(option)
                    },
                )
            }
        }
    }
}

private fun MobileChatSettingsPurpose?.turnLabel(): Int = when (this) {
    MobileChatSettingsPurpose.RESEARCH -> R.string.uia_turn_purpose_research
    MobileChatSettingsPurpose.RECALL -> R.string.uia_turn_purpose_recall
    MobileChatSettingsPurpose.EXECUTE -> R.string.uia_turn_purpose_execute
    MobileChatSettingsPurpose.FOLLOW_UP -> R.string.uia_turn_purpose_follow_up
    // Only a message that starts with /setup has it, so it is never offered.
    MobileChatSettingsPurpose.SETUP -> R.string.uia_setup_purpose
    else -> chatSettingsLabel()
}

/** Entries of the next message. Each one stays until the owner removes it or chooses it again. */
@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun MemoryPickChips(picks: PersonalUiaMemoryPicks) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        picks.rows.forEach { row ->
            val entry = stringResource(R.string.memory_pick_entry, row.space, row.fact, row.revision.toString())
            InputChip(
                selected = row.current,
                onClick = { picks.remove(picks.position(row.space, row.fact)) },
                label = { Text(if (row.current) entry else stringResource(R.string.memory_pick_stale, entry)) },
                trailingIcon = {
                    Icon(
                        Icons.Outlined.Close,
                        contentDescription = stringResource(R.string.memory_pick_detach, entry),
                        modifier = Modifier.size(InputChipDefaults.IconSize),
                    )
                },
            )
        }
    }
    val notices = listOfNotNull(
        R.string.memory_pick_again.takeIf { picks.rows.any { row -> !row.current } },
        R.string.memory_pick_refused.takeIf { picks.refused },
    )
    notices.forEach { notice ->
        Text(
            stringResource(notice),
            style = MaterialTheme.typography.bodySmall,
            modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
        )
    }
}

/** A visible message. One that named entries shows them as its sources, not as a command. */
@Composable
internal fun PersonalUiaMessageText(role: MobilePersonalUiaMessageRole, text: String) {
    val recalled = remember(role, text) {
        if (role == MobilePersonalUiaMessageRole.USER) personalMemoryMessage(text) else null
    }
    if (recalled != null) {
        Text(
            stringResource(R.string.memory_pick_sources, recalled.entries.joinToString(" · ")),
            style = MaterialTheme.typography.labelSmall,
        )
    }
    Text(recalled?.text ?: text, style = MaterialTheme.typography.bodyLarge)
}

/** Two unsent texts as one, or null if they are too long together. */
internal fun joinPersonalUiaDrafts(first: String, second: String): String? = when {
    first.isBlank() -> second
    second.isBlank() -> first
    else -> "$first\n\n$second".takeIf(::validPersonalUiaMessage)
}

/** Writing while a reply is running. Nothing is sent from here. */
@Composable
internal fun PersonalUiaFollowUpComposer(
    draft: String,
    onDraft: (String) -> Unit,
    label: String,
    addLabel: String,
    limitLabel: String,
    canAdd: Boolean,
    onAdd: (String) -> Unit,
    stop: AssistantStop?,
    stopSupported: Boolean,
    onStop: () -> Unit,
    voiceVisit: Any? = null,
    voiceCurrent: () -> Boolean = { false },
) {
    val valid = validPersonalUiaMessage(draft)
    Column(verticalArrangement = Arrangement.spacedBy(6.dp)) {
        BoundVoiceInput(
            route = VoiceRoute(VoiceSlot.PERSONAL_QUEUE, voiceVisit, voiceCurrent, ::validPersonalUiaMessage),
            value = draft, onValueChange = { if (it.length <= MaxPersonalUiaMessageBytes) onDraft(it) },
            hint = label,
        ) {}
        Text(
            limitLabel, style = MaterialTheme.typography.bodySmall,
            color = if (draft.isNotBlank() && !valid) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurfaceVariant,
        )
        HarwActions {
            OutlinedButton(
                enabled = canAdd && valid,
                onClick = { if (validPersonalUiaMessage(draft)) onAdd(draft) },
            ) { Text(addLabel) }
            // The host answers once whether this message can still be stopped.
            if (stop != null) AssistantStopButton(stop, stopSupported, again = false, onStop = onStop)
        }
        if (stop != null) AssistantStopNote(stop, stopSupported)
        if (stop != null && stopSupported) {
            Text(stringResource(R.string.uia_live_stop_scope), style = MaterialTheme.typography.bodySmall)
        }
    }
}

@Composable
internal fun PersonalUiaSubmitNotice(
    state: PersonalUiaSubmitState,
    sending: String,
    confirmed: String,
    refreshRequired: String,
    stopped: String,
) {
    val message = when (state) {
        PersonalUiaSubmitState.Sending -> sending
        PersonalUiaSubmitState.Confirmed -> confirmed
        PersonalUiaSubmitState.RefreshRequired -> refreshRequired
        PersonalUiaSubmitState.Stopped -> stopped
    }
    Text(
        text = message,
        style = MaterialTheme.typography.bodyMedium,
        modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite },
    )
}
