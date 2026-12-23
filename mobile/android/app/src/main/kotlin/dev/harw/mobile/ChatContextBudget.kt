package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.Canvas
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.height
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Button
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Slider
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.runtime.snapshotFlow
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.draw.clip
import androidx.compose.ui.geometry.Offset
import androidx.compose.ui.geometry.Size
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import kotlin.math.roundToInt
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import uniffi.harw_mobile_ffi.ManageCommand
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.MobileContextCompaction
import uniffi.harw_mobile_ffi.MobileTurnContext

internal const val ChatBudgetShowLine = "/budget show"
internal const val ChatBudgetResetLine = "/budget reset"
internal const val ChatCompactLine = "/compact"

private const val DefaultCompactPercentMin = 30L
private const val DefaultCompactPercentMax = 70L

/** The host ends a compaction after ten and a half minutes; the panel waits eleven. */
private const val ChatBudgetPollMillis = 4_000L
private const val ChatBudgetPolls = 165

/** The settings of `/budget set`, in the order they are sent. */
internal enum class ChatBudgetKey(val wire: String, val min: Long, val max: Long? = null) {
    Rounds("rounds", 1),
    Tokens("tokens", 10_000),
    Minutes("minutes", 1),
    Agents("agents", 10_000, 100_000_000),
    Compact("compact", 30, 70),
}

internal data class ChatBudgetCompaction(
    val tokensBefore: Long?,
    val tokensAfter: Long?,
    val summarized: Boolean?,
)

/** Answer of `/budget`. A null or missing entry is unknown, never zero. */
internal data class ChatBudgetData(
    val windowTokens: Long? = null,
    val thresholdTokens: Long? = null,
    val defaultThresholdTokens: Long? = null,
    val reserveTokens: Long? = null,
    val compactPercentMin: Long = DefaultCompactPercentMin,
    val compactPercentMax: Long = DefaultCompactPercentMax,
    /** Own limits only; a missing key means the default. */
    val limits: Map<ChatBudgetKey, Long> = emptyMap(),
    val ceilings: Map<ChatBudgetKey, Long> = emptyMap(),
    val usedRounds: Long? = null,
    val usedTokens: Long? = null,
    val usedSeconds: Long? = null,
    val usedAgentsTokens: Long? = null,
    val lastCompaction: ChatBudgetCompaction? = null,
    val compacting: Boolean? = null,
    val running: Boolean? = null,
    /** Null while the host has not loaded the session: its ceilings are unknown then. */
    val delegation: Boolean? = null,
)

private fun JsonObject.part(name: String): JsonObject? = get(name)?.takeIf { it.isJsonObject }?.asJsonObject

private fun JsonElement?.count(): Long? {
    val number = this?.takeIf { it.isJsonPrimitive }?.asJsonPrimitive?.takeIf { it.isNumber } ?: return null
    return try {
        number.asBigDecimal.longValueExact().takeIf { it >= 0 }
    } catch (_: ArithmeticException) {
        null
    } catch (_: NumberFormatException) {
        null
    }
}

private fun JsonElement?.flag(): Boolean? =
    this?.takeIf { it.isJsonPrimitive }?.asJsonPrimitive?.takeIf { it.isBoolean }?.asBoolean

internal fun parseChatBudget(json: String?): ChatBudgetData? {
    if (json == null) return null
    val root = try {
        JsonParser.parseString(json).takeIf { it.isJsonObject }?.asJsonObject
    } catch (_: RuntimeException) {
        null
    } ?: return null
    if (root.get("v").count() != 1L) return null
    val limits = root.part("limits")
    val ceilings = root.part("ceilings")
    val used = root.part("used")
    val min = root.get("compact_percent_min").count()
    val max = root.get("compact_percent_max").count()
    val bounds = if (min != null && max != null && min < max && max <= 100) min to max
        else DefaultCompactPercentMin to DefaultCompactPercentMax
    fun values(vararg entries: Pair<ChatBudgetKey, Long?>): Map<ChatBudgetKey, Long> =
        entries.mapNotNull { (key, value) -> value?.let { key to it } }.toMap()
    return ChatBudgetData(
        windowTokens = root.get("window_tokens").count(),
        thresholdTokens = root.get("threshold_tokens").count(),
        defaultThresholdTokens = root.get("default_threshold_tokens").count(),
        reserveTokens = root.get("reserve_tokens").count(),
        compactPercentMin = bounds.first,
        compactPercentMax = bounds.second,
        limits = values(
            ChatBudgetKey.Rounds to limits?.get("turn_rounds").count(),
            ChatBudgetKey.Tokens to limits?.get("turn_tokens").count(),
            ChatBudgetKey.Minutes to limits?.get("turn_minutes").count(),
            ChatBudgetKey.Agents to limits?.get("agents_tokens").count(),
            ChatBudgetKey.Compact to limits?.get("compact_percent").count(),
        ),
        ceilings = values(
            ChatBudgetKey.Rounds to ceilings?.get("turn_rounds").count(),
            ChatBudgetKey.Tokens to ceilings?.get("turn_tokens").count(),
            ChatBudgetKey.Minutes to ceilings?.get("turn_minutes").count(),
        ),
        usedRounds = used?.get("turn_rounds").count(),
        usedTokens = used?.get("turn_tokens").count(),
        usedSeconds = used?.get("turn_seconds").count(),
        usedAgentsTokens = used?.get("agents_tokens").count(),
        lastCompaction = root.part("last_compaction")?.let {
            ChatBudgetCompaction(
                it.get("tokens_before").count(), it.get("tokens_after").count(), it.get("summarized").flag(),
            )
        },
        compacting = root.get("compacting").flag(),
        running = root.get("running").flag(),
        delegation = root.get("delegation").flag(),
    )
}

/** Null when nothing changes. A null value returns that setting to its default. */
internal fun chatBudgetSetLine(changes: Map<ChatBudgetKey, Long?>): String? {
    if (changes.isEmpty()) return null
    return ChatBudgetKey.entries.filter { it in changes }
        .joinToString(" ", prefix = "/budget set ") { "${it.wire}=${changes[it] ?: "default"}" }
}

internal data class ChatBudgetAccess(val compact: Boolean, val show: Boolean, val change: Boolean)

/** Only commands this chat may send now; the host lists what the connection is allowed to use. */
internal fun chatBudgetAccess(commands: List<ManageCommand>): ChatBudgetAccess {
    val usable = commands.filter { it.remote && it.available }
    val budget = usable.firstOrNull { it.name == "budget" }
    return ChatBudgetAccess(
        compact = usable.any { it.name == "compact" },
        show = budget != null,
        change = budget != null && budget.usage.trim() != ChatBudgetShowLine,
    )
}

/** Tokens in the context now: the last request, or what is left of it after a later compaction. */
internal fun contextUsedTokens(context: MobileTurnContext?): ULong? {
    val round = context?.round ?: return null
    val used = round.usedTokens ?: round.estimatedNextTokens ?: return null
    val compaction = context.compaction?.takeIf { it.latest } ?: return used
    val before = compaction.tokensBefore ?: return null
    val after = compaction.tokensAfter ?: return null
    // The request also carries instructions and tools, which a compaction keeps.
    val kept = if (used > before) used - before else 0uL
    return if (after > ULong.MAX_VALUE - kept) ULong.MAX_VALUE else after + kept
}

internal fun contextFillPercent(context: MobileTurnContext?, window: Long? = null): Int? {
    val used = contextUsedTokens(context) ?: return null
    val size = contextWindowTokens(context, window) ?: return null
    return tokenPercent(used, size)
}

private fun contextWindowTokens(context: MobileTurnContext?, window: Long?): ULong? =
    (context?.round?.windowTokens ?: window?.takeIf { it > 0 }?.toULong())?.takeIf { it > 0uL }

private fun tokenPercent(tokens: ULong, window: ULong): Int = when {
    tokens >= window -> 100
    window <= ULong.MAX_VALUE / 100uL -> (tokens * 100uL / window).toInt()
    else -> (tokens / (window / 100uL)).toInt().coerceIn(0, 100)
}

internal sealed interface ChatBudgetInput {
    data object Default : ChatBudgetInput
    data class Value(val number: Long) : ChatBudgetInput
    data object Invalid : ChatBudgetInput
}

/** Checks the fixed range and a known ceiling only. The host decides. */
internal fun chatBudgetInput(key: ChatBudgetKey, text: String, data: ChatBudgetData?): ChatBudgetInput {
    if (text.isBlank()) return ChatBudgetInput.Default
    val number = text.trim().toLongOrNull() ?: return ChatBudgetInput.Invalid
    val most = chatBudgetHighest(key, data)
    return if (number < key.lowest(data) || most != null && number > most) ChatBudgetInput.Invalid
        else ChatBudgetInput.Value(number)
}

private fun ChatBudgetKey.lowest(data: ChatBudgetData?): Long =
    if (this == ChatBudgetKey.Compact && data != null) data.compactPercentMin else min

private fun chatBudgetHighest(key: ChatBudgetKey, data: ChatBudgetData?): Long? = when {
    key == ChatBudgetKey.Compact && data != null -> data.compactPercentMax
    else -> listOfNotNull(key.max, data?.ceilings?.get(key)).minOrNull()
}

/** The edited settings that differ from the stored ones, or null when an entry is invalid. */
internal fun chatBudgetChanges(edits: Map<ChatBudgetKey, String>, data: ChatBudgetData): Map<ChatBudgetKey, Long?>? {
    val changes = mutableMapOf<ChatBudgetKey, Long?>()
    for ((key, text) in edits) {
        val stored = data.limits[key]
        when (val input = chatBudgetInput(key, text, data)) {
            ChatBudgetInput.Default -> if (stored != null) changes[key] = null
            is ChatBudgetInput.Value -> if (input.number != stored) changes[key] = input.number
            ChatBudgetInput.Invalid -> if (text.trim() != stored?.toString()) return null
        }
    }
    return changes
}

internal fun chatBudgetUsed(key: ChatBudgetKey, data: ChatBudgetData): Long? = when (key) {
    ChatBudgetKey.Rounds -> data.usedRounds
    ChatBudgetKey.Tokens -> data.usedTokens
    ChatBudgetKey.Minutes -> data.usedSeconds?.let { it / 60 + if (it % 60 > 0) 1 else 0 }
    ChatBudgetKey.Agents -> data.usedAgentsTokens
    ChatBudgetKey.Compact -> null
}

/** What use is measured against. The token ceiling counts output only, so it never bounds [ChatBudgetData.usedTokens]. */
internal fun chatBudgetBound(key: ChatBudgetKey, data: ChatBudgetData): Long? = when (key) {
    ChatBudgetKey.Rounds, ChatBudgetKey.Minutes -> listOfNotNull(data.limits[key], data.ceilings[key]).minOrNull()
    ChatBudgetKey.Tokens, ChatBudgetKey.Agents -> data.limits[key]
    ChatBudgetKey.Compact -> null
}

internal enum class ChatBudgetRunKind { Show, Compact, Change }

/** What was known when a command was sent. */
internal data class ChatBudgetBaseline(
    val loaded: Boolean,
    val last: ChatBudgetCompaction?,
    val event: MobileContextCompaction?,
    val failure: String?,
)

/** One sent command. Compared by identity, so a late answer never settles a newer one. */
internal class ChatBudgetRun(
    val kind: ChatBudgetRunKind,
    val sessionId: String,
    val generation: Long,
    val baseline: ChatBudgetBaseline,
)

internal sealed interface ChatBudgetNotice {
    /** The host may or may not have acted; nothing is sent again. */
    data object Unknown : ChatBudgetNotice
    data object NotSent : ChatBudgetNotice
    data object AppliesNext : ChatBudgetNotice
    data class Refused(val text: String) : ChatBudgetNotice
    data class Compacted(val before: String?, val after: String?) : ChatBudgetNotice
    data class NoCompaction(val failure: String?) : ChatBudgetNotice
}

/** [text] is the host's own refusal, if it sent one. */
internal data class ChatBudgetLoadFailure(val text: String?)

/** Commands and answers of one chat. Outlives a reconnect, so an uncertain result stays visible. */
internal class ChatBudgetState {
    var data by mutableStateOf<ChatBudgetData?>(null)
        private set
    var pending by mutableStateOf<ChatBudgetRun?>(null)
        private set
    /** Accepted compaction whose end has not been seen yet. */
    var compaction by mutableStateOf<ChatBudgetRun?>(null)
        private set
    var notice by mutableStateOf<ChatBudgetNotice?>(null)
        private set
    var loadFailure by mutableStateOf<ChatBudgetLoadFailure?>(null)
        private set
    /** Increases whenever the shown data may be outdated. */
    var reload by mutableIntStateOf(0)
        private set
    /** Unsaved input; an empty text means the default. */
    var edits by mutableStateOf<Map<ChatBudgetKey, String>>(emptyMap())
        private set

    private var event: MobileContextCompaction? = null
    private var failure: String? = null

    val compacting: Boolean get() = compaction != null || data?.compacting == true

    fun edit(key: ChatBudgetKey, text: String) {
        edits = edits + (key to text)
    }

    fun requestReload() {
        loadFailure = null
        reload++
    }

    fun begin(
        kind: ChatBudgetRunKind,
        sessionId: String,
        generation: Long,
        event: MobileContextCompaction? = null,
        failure: String? = null,
    ): ChatBudgetRun? {
        if (pending != null || (kind != ChatBudgetRunKind.Show && compaction != null)) return null
        val run = ChatBudgetRun(
            kind, sessionId, generation, ChatBudgetBaseline(data != null, data?.lastCompaction, event, failure),
        )
        pending = run
        if (kind != ChatBudgetRunKind.Show) notice = null
        return run
    }

    /** The command never left the phone. */
    fun notSent(run: ChatBudgetRun?) {
        if (run != null && pending === run) pending = null
        if (run?.kind != ChatBudgetRunKind.Show) notice = ChatBudgetNotice.NotSent
    }

    fun finish(run: ChatBudgetRun, currentGeneration: Long?, result: ManageRunResult?) {
        if (pending !== run || run.generation != currentGeneration) return
        pending = null
        val accepted = result?.takeIf { it.ok && it.stepup == null }
        when (run.kind) {
            ChatBudgetRunKind.Show -> {
                val loaded = accepted?.let { parseChatBudget(it.dataJson) }
                if (loaded == null) {
                    loadFailure = ChatBudgetLoadFailure(result?.takeIf { accepted == null }?.text?.takeIf { it.isNotBlank() })
                } else {
                    data = loaded
                    loadFailure = null
                    val open = compaction
                    if (open != null && loaded.compacting == false) endCompaction(open)
                }
            }
            ChatBudgetRunKind.Compact -> {
                if (result == null) uncertain()
                else if (accepted == null) notice = ChatBudgetNotice.Refused(result.text)
                // The host has only started it.
                else compaction = run
            }
            ChatBudgetRunKind.Change -> {
                if (result == null) {
                    uncertain()
                } else if (accepted == null) {
                    notice = ChatBudgetNotice.Refused(result.text)
                } else {
                    edits = emptyMap()
                    notice = ChatBudgetNotice.AppliesNext
                    val changed = parseChatBudget(accepted.dataJson)
                    if (changed == null) {
                        requestReload()
                    } else {
                        data = changed
                        loadFailure = null
                    }
                }
            }
        }
    }

    /** Latest compaction and error of the chat itself. Without `/budget show` an error is the only sign of a failed run. */
    fun observe(event: MobileContextCompaction?, failure: String?, canShow: Boolean = true) {
        this.event = event
        this.failure = failure
        val open = compaction ?: return
        if (newEvent(open) != null || (!canShow && newFailure(open) != null)) endCompaction(open)
    }

    /** Drops commands of a lost link. Their answers can no longer arrive. */
    fun connectionChanged(online: Boolean, generation: Long?) {
        fun lost(run: ChatBudgetRun?) = run != null && (!online || run.generation != generation)
        val command = pending.takeIf { lost(it) }
        val open = compaction.takeIf { lost(it) }
        if (command != null) pending = null
        if (open != null) compaction = null
        if (open != null || (command != null && command.kind != ChatBudgetRunKind.Show)) uncertain()
    }

    /** The host did not report the end in time. */
    fun giveUp() {
        compaction = null
        uncertain()
    }

    private fun uncertain() {
        notice = ChatBudgetNotice.Unknown
        requestReload()
    }

    // Later rounds only clear `latest`; that is not another compaction.
    private fun newEvent(run: ChatBudgetRun): MobileContextCompaction? =
        event?.takeIf { it.copy(latest = true) != run.baseline.event?.copy(latest = true) }

    private fun newFailure(run: ChatBudgetRun): String? = failure?.takeIf { it != run.baseline.failure }

    private fun endCompaction(run: ChatBudgetRun) {
        compaction = null
        val reported = data?.lastCompaction
        val last = reported?.takeIf { run.baseline.loaded && it != run.baseline.last }
        val seen = newEvent(run)
        val error = newFailure(run)
        notice = when {
            last != null -> ChatBudgetNotice.Compacted(last.tokensBefore?.toString(), last.tokensAfter?.toString())
            seen != null -> ChatBudgetNotice.Compacted(seen.tokensBefore?.toString(), seen.tokensAfter?.toString())
            // Without earlier data the reported compaction may be an old one.
            reported != null && !run.baseline.loaded && error == null -> ChatBudgetNotice.Unknown
            else -> ChatBudgetNotice.NoCompaction(error)
        }
    }
}

/** Create this outside every key that contains the connection generation. */
@Composable
internal fun rememberChatBudgetState(connection: HarwConnection, sessionId: String): ChatBudgetState =
    remember(connection, sessionId) { ChatBudgetState() }

private fun observeBudget(connection: HarwConnection, sessionId: String, budget: ChatBudgetState, canShow: Boolean) {
    val snapshot = connection.state.value.windows[sessionId]?.snapshot ?: return
    budget.observe(snapshot.turnContext?.compaction, snapshot.lastFailure, canShow)
}

private fun budgetLinkReady(connection: HarwConnection, sessionId: String, generation: Long, current: () -> Boolean): Boolean {
    val now = connection.state.value
    return now.online && now.generation == generation && now.windows[sessionId]?.generation == generation && current()
}

/** Sends one line after a last check of the link. False means nothing was sent. Never repeats a line itself. */
private fun sendBudgetLine(
    connection: HarwConnection,
    sessionId: String,
    generation: Long,
    budget: ChatBudgetState,
    kind: ChatBudgetRunKind,
    line: String,
    current: () -> Boolean,
): Boolean {
    val now = connection.state.value
    if (!budgetLinkReady(connection, sessionId, generation, current) ||
        now.manage.running != null || now.manage.stepUp != null
    ) {
        if (kind != ChatBudgetRunKind.Show) budget.notSent(null)
        return false
    }
    val snapshot = now.windows[sessionId]?.snapshot
    val run = budget.begin(kind, sessionId, generation, snapshot?.turnContext?.compaction, snapshot?.lastFailure)
        ?: return false
    connection.runCommand(sessionId, line, publishCard = false) { result ->
        observeBudget(connection, sessionId, budget, canShow = true)
        budget.finish(run, connection.state.value.generation, result)
    }
    // Without a link the call returns silently and never calls back.
    if (budget.pending === run && connection.state.value.manage.running != line) {
        budget.notSent(run)
        return false
    }
    return true
}

/** Reads the current values as soon as no other command is open. Only this line may be repeated. */
private suspend fun loadBudget(
    connection: HarwConnection,
    sessionId: String,
    generation: Long,
    budget: ChatBudgetState,
    current: () -> Boolean,
) {
    while (budgetLinkReady(connection, sessionId, generation, current)) {
        snapshotFlow { budget.pending == null }.first { it }
        connection.state.first { it.manage.running == null && it.manage.stepUp == null }
        if (sendBudgetLine(connection, sessionId, generation, budget, ChatBudgetRunKind.Show, ChatBudgetShowLine, current)) return
        delay(250)
    }
}

private sealed interface ChatBudgetCatalog {
    data object Loading : ChatBudgetCatalog
    data object Failed : ChatBudgetCatalog
    data class Ready(val access: ChatBudgetAccess) : ChatBudgetCatalog
}

/** Context display, manual compaction and limits of one chat. */
@Composable
internal fun ChatContextBudgetPanel(
    connection: HarwConnection,
    state: WorkspaceState,
    sessionId: String,
    budget: ChatBudgetState,
    active: Boolean,
    current: () -> Boolean,
) {
    val generation = state.generation
    val snapshot = state.windows[sessionId]?.snapshot
    val context = currentTurnContext(state, sessionId)
    val data = budget.data
    val runningTurn = snapshot?.runningTurnId
    val event = snapshot?.turnContext?.compaction
    val foreignBusy = state.manage.running != null && state.manage.running != ChatBudgetShowLine
    var catalogRetry by remember { mutableIntStateOf(0) }
    val loadedCatalog by produceState<ChatBudgetCatalog>(
        ChatBudgetCatalog.Loading, connection, sessionId, generation, active, catalogRetry,
    ) {
        value = ChatBudgetCatalog.Loading
        if (!active || generation == null) return@produceState
        value = try {
            val commands = connection.composerCommandCatalog(sessionId, generation)
            // An empty list is also what a lost link returns.
            if (budgetLinkReady(connection, sessionId, generation) { true }) {
                ChatBudgetCatalog.Ready(chatBudgetAccess(commands))
            } else ChatBudgetCatalog.Loading
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            ChatBudgetCatalog.Failed
        }
    }
    val catalog = loadedCatalog
    val access = (catalog as? ChatBudgetCatalog.Ready)?.access
    val canShow = access?.show == true

    LaunchedEffect(budget, event, snapshot?.lastFailure, budget.compaction, access) {
        if (access != null) observeBudget(connection, sessionId, budget, access.show)
    }
    LaunchedEffect(budget, generation, active, canShow, runningTurn, event, budget.reload, foreignBusy) {
        if (active && canShow && generation != null && !foreignBusy) {
            loadBudget(connection, sessionId, generation, budget, current)
        }
    }
    val compacting = budget.compacting
    // The host can still report the last answer as running just after it ended.
    val settling = data?.running == true && runningTurn == null
    LaunchedEffect(budget, generation, active, canShow, compacting, settling) {
        if (!active || generation == null || !(compacting || (settling && canShow))) return@LaunchedEffect
        repeat(ChatBudgetPolls) {
            delay(ChatBudgetPollMillis)
            if (canShow) loadBudget(connection, sessionId, generation, budget, current)
        }
        if (compacting) budget.giveUp()
    }

    fun send(kind: ChatBudgetRunKind, line: String) {
        if (generation == null) budget.notSent(null)
        else sendBudgetLine(connection, sessionId, generation, budget, kind, line, current)
    }

    val ownCommand = budget.pending?.takeIf { it.kind != ChatBudgetRunKind.Show }
    val linkBlock: Int? = when {
        !active || !state.online -> R.string.chat_budget_block_offline
        state.manage.stepUp != null -> R.string.chat_budget_block_confirmation
        else -> null
    }
    val commandBlock: Int? = linkBlock ?: when {
        ownCommand != null || foreignBusy -> R.string.chat_budget_block_command
        budget.pending != null -> R.string.chat_budget_loading
        else -> null
    }
    val compactBlock: Int? = linkBlock ?: when {
        compacting || ownCommand?.kind == ChatBudgetRunKind.Compact -> R.string.chat_budget_block_compacting
        runningTurn != null || data?.running == true -> R.string.chat_budget_block_running
        else -> commandBlock
    }

    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(6.dp)) {
        Text(stringResource(R.string.chat_budget_title), style = MaterialTheme.typography.titleSmall)
        ContextFill(context, data)
        when (catalog) {
            ChatBudgetCatalog.Loading ->
                BudgetLine(stringResource(if (active) R.string.chat_budget_loading else R.string.chat_budget_block_offline))
            ChatBudgetCatalog.Failed -> BudgetRetry(null) { catalogRetry++ }
            is ChatBudgetCatalog.Ready -> {
                if (!catalog.access.compact && !catalog.access.show) {
                    BudgetLine(stringResource(R.string.chat_budget_unsupported))
                }
            }
        }
        if (access?.compact == true) {
            Button(enabled = compactBlock == null, onClick = { send(ChatBudgetRunKind.Compact, ChatCompactLine) }) {
                Text(stringResource(R.string.chat_budget_compact_now))
            }
            BudgetLine(stringResource(R.string.chat_budget_compact_hint))
            compactBlock?.let { BudgetLine(stringResource(it)) }
        }
        if (compacting || ownCommand?.kind == ChatBudgetRunKind.Compact) {
            BudgetLine(stringResource(R.string.chat_budget_compact_running))
            LinearProgressIndicator(Modifier.fillMaxWidth())
        }
        budget.notice?.let { BudgetNotice(it) }
        if (access?.show == true) {
            val failed = budget.loadFailure
            if (failed != null) BudgetRetry(failed.text) { budget.requestReload() }
            else if (data == null) BudgetLine(stringResource(R.string.chat_budget_loading))
            if (data != null) {
                BudgetSettings(
                    data, budget, access.change, commandBlock,
                    onSave = { line -> send(ChatBudgetRunKind.Change, line) },
                    onReset = { send(ChatBudgetRunKind.Change, ChatBudgetResetLine) },
                )
            }
        }
    }
}

@Composable
private fun ContextFill(context: MobileTurnContext?, data: ChatBudgetData?) {
    val unknown = stringResource(R.string.chat_budget_unknown)
    val percent = contextFillPercent(context, data?.windowTokens)
    val window = contextWindowTokens(context, data?.windowTokens)
    val threshold = data?.thresholdTokens?.toULong() ?: context?.round?.thresholdTokens
    val mark = if (threshold != null && window != null) tokenPercent(threshold, window) else null
    Text(
        percent?.let { stringResource(R.string.chat_budget_percent, it.toString()) }
            ?: stringResource(R.string.chat_budget_fill_unknown),
        style = MaterialTheme.typography.bodyLarge,
    )
    val filled = percent?.let { stringResource(R.string.chat_budget_percent_short, it.toString()) } ?: unknown
    val description = if (mark == null) stringResource(R.string.chat_budget_bar, filled)
        else stringResource(R.string.chat_budget_bar_threshold, filled,
            stringResource(R.string.chat_budget_percent_short, mark.toString()))
    val colors = MaterialTheme.colorScheme
    Canvas(
        Modifier.fillMaxWidth().height(10.dp).clip(RoundedCornerShape(5.dp))
            .semantics { contentDescription = description },
    ) {
        drawRect(colors.surfaceVariant)
        if (percent != null) drawRect(colors.primary, size = Size(size.width * percent / 100f, size.height))
        if (mark != null) {
            val width = 3.dp.toPx()
            val left = (size.width * mark / 100f - width / 2).coerceIn(0f, maxOf(0f, size.width - width))
            drawRect(colors.error, topLeft = Offset(left, 0f), size = Size(width, size.height))
        }
    }
    BudgetLine(stringResource(
        R.string.chat_budget_numbers,
        contextCounter(contextUsedTokens(context), unknown),
        contextCounter(window, unknown),
        contextCounter(threshold, unknown),
    ))
}

@Composable
private fun BudgetSettings(
    data: ChatBudgetData,
    budget: ChatBudgetState,
    canChange: Boolean,
    block: Int?,
    onSave: (String) -> Unit,
    onReset: () -> Unit,
) {
    val editable = canChange && budget.pending?.kind != ChatBudgetRunKind.Change
    CompactThreshold(data, budget, canChange, editable)
    for (key in listOf(ChatBudgetKey.Rounds, ChatBudgetKey.Tokens, ChatBudgetKey.Minutes, ChatBudgetKey.Agents)) {
        if (key != ChatBudgetKey.Agents || data.delegation == true) BudgetRow(key, data, budget, canChange, editable)
    }
    if (!canChange) return
    val changes = chatBudgetChanges(budget.edits, data)
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Button(
            enabled = block == null && !changes.isNullOrEmpty(),
            onClick = { changes?.let(::chatBudgetSetLine)?.let(onSave) },
        ) { Text(stringResource(R.string.chat_budget_save)) }
        TextButton(enabled = block == null, onClick = onReset) { Text(stringResource(R.string.chat_budget_reset)) }
    }
    block?.let { BudgetLine(stringResource(it)) }
}

@Composable
private fun CompactThreshold(data: ChatBudgetData, budget: ChatBudgetState, canChange: Boolean, editable: Boolean) {
    val key = ChatBudgetKey.Compact
    val chosen = (budget.edits[key] ?: data.limits[key]?.toString().orEmpty()).toLongOrNull()
    val shown = chosen?.let { stringResource(R.string.chat_budget_percent_short, it.toString()) }
        ?: stringResource(R.string.chat_budget_default)
    Text(stringResource(R.string.chat_budget_threshold, shown), style = MaterialTheme.typography.titleSmall)
    if (!canChange) return
    val low = data.compactPercentMin
    val high = data.compactPercentMax
    val window = data.windowTokens?.takeIf { it > 0 }
    val standard = data.defaultThresholdTokens
    val start = chosen
        ?: if (window != null && standard != null) tokenPercent(standard.toULong(), window.toULong()).toLong() else high
    Row(verticalAlignment = Alignment.CenterVertically, horizontalArrangement = Arrangement.spacedBy(8.dp)) {
        Slider(
            value = start.coerceIn(low, high).toFloat(),
            onValueChange = { budget.edit(key, it.roundToInt().toString()) },
            modifier = Modifier.weight(1f),
            enabled = editable,
            valueRange = low.toFloat()..high.toFloat(),
            steps = (high - low - 1).toInt().coerceAtLeast(0),
        )
        TextButton(enabled = editable && chosen != null, onClick = { budget.edit(key, "") }) {
            Text(stringResource(R.string.chat_budget_default))
        }
    }
    BudgetLine(stringResource(R.string.chat_budget_threshold_hint))
}

@Composable
private fun BudgetRow(
    key: ChatBudgetKey,
    data: ChatBudgetData,
    budget: ChatBudgetState,
    canChange: Boolean,
    editable: Boolean,
) {
    val unknown = stringResource(R.string.chat_budget_unknown)
    val standard = stringResource(R.string.chat_budget_default)
    val label = stringResource(key.label())
    val stored = data.limits[key]?.toString()
    val text = budget.edits[key] ?: stored.orEmpty()
    if (canChange) {
        val invalid = text != stored.orEmpty() && chatBudgetInput(key, text, data) == ChatBudgetInput.Invalid
        val most = chatBudgetHighest(key, data)
        OutlinedTextField(
            value = text,
            onValueChange = { value -> budget.edit(key, value.filter { it in '0'..'9' }.take(18)) },
            enabled = editable,
            singleLine = true,
            isError = invalid,
            label = { Text(label) },
            placeholder = { Text(standard) },
            supportingText = if (invalid) ({
                Text(
                    if (most == null) stringResource(R.string.chat_budget_invalid_min, key.min.toString())
                    else stringResource(R.string.chat_budget_invalid_range, key.min.toString(), most.toString()),
                )
            }) else null,
            keyboardOptions = KeyboardOptions(keyboardType = KeyboardType.Number),
            modifier = Modifier.fillMaxWidth(),
        )
    } else {
        Text(label, style = MaterialTheme.typography.titleSmall)
    }
    // Without a loaded session the host's ceilings are unknown, not absent.
    val highest = data.ceilings[key]?.toString()
        ?: if (data.delegation == null) unknown else stringResource(R.string.chat_budget_none)
    val used = chatBudgetUsed(key, data)
    val bound = chatBudgetBound(key, data)
    BudgetLine(stringResource(R.string.chat_budget_row, stored ?: standard, highest, used?.toString() ?: unknown))
    if (bound != null) {
        val left = used?.let { if (it >= bound) 0L else bound - it }
        BudgetLine(stringResource(R.string.chat_budget_remaining, left?.toString() ?: unknown))
    }
    if (key == ChatBudgetKey.Tokens) BudgetLine(stringResource(R.string.chat_budget_output_only))
}

@StringRes
private fun ChatBudgetKey.label(): Int = when (this) {
    ChatBudgetKey.Rounds -> R.string.chat_budget_rounds
    ChatBudgetKey.Tokens -> R.string.chat_budget_tokens
    ChatBudgetKey.Minutes -> R.string.chat_budget_minutes
    ChatBudgetKey.Agents -> R.string.chat_budget_agents
    ChatBudgetKey.Compact -> R.string.chat_budget_threshold
}

@Composable
private fun BudgetNotice(notice: ChatBudgetNotice) {
    val unknown = stringResource(R.string.chat_budget_unknown)
    when (notice) {
        ChatBudgetNotice.Unknown -> BudgetProblem(stringResource(R.string.chat_budget_result_unknown))
        ChatBudgetNotice.NotSent -> BudgetProblem(stringResource(R.string.chat_budget_not_sent))
        ChatBudgetNotice.AppliesNext -> BudgetLine(stringResource(R.string.chat_budget_applies_next))
        is ChatBudgetNotice.Refused -> BudgetProblem(notice.text)
        is ChatBudgetNotice.Compacted -> BudgetLine(stringResource(
            R.string.chat_budget_compact_result, notice.before ?: unknown, notice.after ?: unknown,
        ))
        is ChatBudgetNotice.NoCompaction -> {
            BudgetLine(stringResource(R.string.chat_budget_compact_no_result))
            notice.failure?.let { BudgetLine(it) }
        }
    }
}

@Composable
private fun BudgetRetry(text: String?, onRetry: () -> Unit) {
    BudgetProblem(text ?: stringResource(R.string.chat_budget_load_failed))
    TextButton(onClick = onRetry) { Text(stringResource(R.string.chat_budget_retry)) }
}

@Composable
private fun BudgetLine(text: String) {
    Text(text, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
}

@Composable
private fun BudgetProblem(text: String) {
    Text(text, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.error)
}
