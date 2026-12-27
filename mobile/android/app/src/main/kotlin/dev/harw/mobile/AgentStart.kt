package dev.harw.mobile

import android.content.Context
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.DropdownMenu
import androidx.compose.material3.DropdownMenuItem
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.RadioButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableIntStateOf
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.produceState
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.HandOffReceipt
import uniffi.harw_mobile_ffi.HandOffRequest
import uniffi.harw_mobile_ffi.HandOffStage
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.OverviewAgentDef
import uniffi.harw_mobile_ffi.OverviewAgents
import uniffi.harw_mobile_ffi.ProviderStore

// ---------------------------------------------------------------------------
// Which agents can be chosen
// ---------------------------------------------------------------------------

/** The chat runs on the GGUF model of this phone, which cannot run agents. */
internal const val OnDeviceModelReason = "on_device_model"

private const val HandOffTitleLimit = 60

/** Only for grouping and for the sentence about orchestrators, never to offer an agent. */
private val OrchestratorRoles = setOf("root-orchestrator", "child-orchestrator")

/** [role] and [description] are null when the library does not describe the agent. */
internal data class StartableAgent(val name: String, val role: String?, val description: String?)

internal data class StartableAgents(val orchestrators: List<StartableAgent>, val more: List<StartableAgent>) {
    /** Display order. Null is the standard agent. */
    val choices: List<String?> = listOf<String?>(null) + orchestrators.map { it.name } + more.map { it.name }
}

/** Exactly the names the host offers, in its order. The library only adds role and description. */
internal fun startableAgents(startable: List<String>, library: List<OverviewAgentDef>): StartableAgents {
    val (orchestrators, more) = startable.distinct().map { name ->
        val def = library.firstOrNull { it.name == name }
        StartableAgent(name, def?.role, def?.description?.takeIf(String::isNotBlank))
    }.partition { it.role in OrchestratorRoles }
    return StartableAgents(orchestrators, more)
}

/** Every entry exactly once: startable ones in the host's order, then the others in their old order. */
internal fun libraryStartableFirst(library: List<OverviewAgentDef>, startable: List<String>): List<OverviewAgentDef> {
    val order = startable.distinct().withIndex().associate { it.value to it.index }
    return library.sortedBy { order[it.name] ?: Int.MAX_VALUE }
}

/** [agents] is null when the host does not support the choice. */
internal data class AgentOffer(val supported: Boolean, val agents: OverviewAgents?)

/** The support flag is not bound to a link; the list call right after it is. */
internal fun readAgentOffer(core: MobileCore, link: String): AgentOffer =
    if (core.agentSelectionSupported()) AgentOffer(true, core.overviewAgentsOnLink(link)) else AgentOffer(false, null)

internal sealed interface AgentChoiceStatus {
    data object Loading : AgentChoiceStatus
    data object Unsupported : AgentChoiceStatus
    data object Empty : AgentChoiceStatus
    data class Failed(val text: String) : AgentChoiceStatus
    data class Ready(val agents: StartableAgents, val selected: String?) : AgentChoiceStatus
}

/** The agent chosen for this chat. Null while unknown and for the standard agent. */
internal fun selectedAgent(offer: AgentOffer?, sessionId: String?): String? =
    if (sessionId == null) null else offer?.agents?.selected?.firstOrNull { it.sessionId == sessionId }?.agent

internal fun agentChoiceStatus(offer: AgentOffer?, loadError: String?, sessionId: String?): AgentChoiceStatus {
    if (offer == null) {
        return if (loadError == null) AgentChoiceStatus.Loading else AgentChoiceStatus.Failed(loadError)
    }
    val agents = offer.agents
    return when {
        !offer.supported || agents == null -> AgentChoiceStatus.Unsupported
        agents.startable.isEmpty() -> AgentChoiceStatus.Empty
        else -> AgentChoiceStatus.Ready(
            startableAgents(agents.startable, agents.library), selectedAgent(offer, sessionId),
        )
    }
}

// ---------------------------------------------------------------------------
// Choose an agent for a chat
// ---------------------------------------------------------------------------

internal enum class AgentSelectStage { Chosen, OnDevice, Refused, Unconfirmed }

internal fun agentSelectStage(result: ManageRunResult): AgentSelectStage = when {
    result.ok && result.effect in setOf(ManageEffect.APPLIED, ManageEffect.STAGED) -> AgentSelectStage.Chosen
    result.reasonCode == OnDeviceModelReason -> AgentSelectStage.OnDevice
    result.effect == ManageEffect.UNKNOWN -> AgentSelectStage.Unconfirmed
    result.ok && result.effect != ManageEffect.REFUSED -> AgentSelectStage.Unconfirmed
    else -> AgentSelectStage.Refused
}

/** `overviewCall` wraps the error of the core; inside its lambda the error is still bare. */
private fun hostRefusal(error: Throwable): Throwable? =
    listOf(error, error.cause).firstOrNull { it is MobileException.Denied || it is MobileException.Busy }

/** Only these two errors prove that nothing happened. After any other the action may have worked. */
internal fun refusedByHost(error: Throwable): Boolean = hostRefusal(error) != null

private fun refusalText(error: Throwable): String? = when (val refusal = hostRefusal(error)) {
    is MobileException.Denied -> refusal.detail
    is MobileException.Busy -> refusal.detail
    else -> null
}?.takeIf(String::isNotBlank)

/** [detail] is the text of the host. */
internal data class AgentChoiceNotice(val stage: AgentSelectStage, val detail: String?)

/** Agent list and choice of one visit. Results for any other visit are ignored. */
internal class AgentChoiceState(val visit: OverviewVisit?) {
    var offer by mutableStateOf<AgentOffer?>(null)
        private set
    var loadError by mutableStateOf<String?>(null)
        private set
    var selecting by mutableStateOf(false)
        private set
    var notice by mutableStateOf<AgentChoiceNotice?>(null)
        private set
    var reloads by mutableIntStateOf(0)
        private set

    fun loaded(now: OverviewVisit?, result: Result<AgentOffer>, fallback: String) {
        if (visit == null || now != visit) return
        result.onSuccess {
            offer = it
            loadError = null
        }.onFailure { loadError = it.message?.takeIf(String::isNotBlank) ?: fallback }
    }

    fun reload() {
        loadError = null
        reloads++
    }

    /** One call per tap, never repeated. A null [agent] is the standard agent. */
    fun select(scope: CoroutineScope, connection: HarwConnection, sessionId: String, agent: String?) {
        val target = visit ?: return
        if (selecting || connection.state.value.overviewVisit() != target) return
        selecting = true
        notice = null
        scope.launch {
            try {
                val msg = connection.overviewMsgId()
                val result = connection.overviewCall(target) { core, link ->
                    core.agentsSelectOnLink(sessionId, agent, msg, link)
                }
                if (connection.state.value.overviewVisit() != target) return@launch
                notice = result.fold(
                    onSuccess = { AgentChoiceNotice(agentSelectStage(it), it.text) },
                    onFailure = {
                        val stage = if (refusedByHost(it)) AgentSelectStage.Refused else AgentSelectStage.Unconfirmed
                        AgentChoiceNotice(stage, it.message)
                    },
                )
                reload()
            } finally {
                selecting = false
            }
        }
    }
}

/** Loads once per visit, [refresh] value and reload. */
@Composable
internal fun rememberAgentChoice(connection: HarwConnection, visit: OverviewVisit?, refresh: Any?): AgentChoiceState {
    val choice = remember(connection, visit) { AgentChoiceState(visit) }
    val fallback = stringResource(R.string.agent_start_load_failed)
    LaunchedEffect(choice, choice.reloads, refresh) {
        val target = choice.visit ?: return@LaunchedEffect
        val result = connection.overviewCall(target) { core, link -> readAgentOffer(core, link) }
        choice.loaded(connection.state.value.overviewVisit(), result, fallback)
    }
    return choice
}

@Composable
internal fun AgentChoiceNoticeMessage(notice: AgentChoiceNotice) {
    val text = when (notice.stage) {
        AgentSelectStage.Chosen -> stringResource(R.string.agent_start_next_message)
        AgentSelectStage.OnDevice -> stringResource(R.string.agent_start_on_device)
        AgentSelectStage.Refused -> stringResource(
            R.string.agent_start_refused,
            notice.detail?.takeIf(String::isNotBlank) ?: stringResource(R.string.overview_refused),
        )
        AgentSelectStage.Unconfirmed -> stringResource(R.string.agent_start_unconfirmed)
    }
    StatusMessage(text, error = notice.stage != AgentSelectStage.Chosen)
}

/** [selected] and the argument of [onSelect] are null for the standard agent. */
@Composable
internal fun AgentChoiceList(
    status: AgentChoiceStatus,
    selected: String?,
    enabled: Boolean,
    standardEnabled: Boolean,
    onRetry: () -> Unit,
    onSelect: (String?) -> Unit,
) {
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        // Until the list is known nothing is shown as the current choice.
        if (status == AgentChoiceStatus.Loading) {
            StatusMessage(stringResource(R.string.agent_start_loading))
            return@Column
        }
        if (status is AgentChoiceStatus.Failed) {
            StatusMessage(status.text, error = true)
            TextButton(onClick = onRetry) { Text(stringResource(R.string.agent_start_retry)) }
            return@Column
        }
        if (status == AgentChoiceStatus.Unsupported) StatusMessage(stringResource(R.string.agent_start_unsupported))
        if (status == AgentChoiceStatus.Empty) StatusMessage(stringResource(R.string.agent_start_empty))
        val agents = (status as? AgentChoiceStatus.Ready)?.agents ?: StartableAgents(emptyList(), emptyList())
        if (selected !in agents.choices) {
            StatusMessage(stringResource(R.string.agent_start_gone, selected.orEmpty()), error = true)
        }
        AgentChoiceRow(
            stringResource(R.string.agent_start_standard), stringResource(R.string.agent_start_standard_note),
            selected == null, standardEnabled,
        ) { onSelect(null) }
        if (agents.orchestrators.isNotEmpty()) {
            AgentChoiceHeading(stringResource(R.string.agent_start_orchestrators))
            AgentStartNote(stringResource(R.string.agent_start_orchestrators_note))
        }
        for (agent in agents.orchestrators) {
            AgentChoiceRow(agent.name, agent.description, selected == agent.name, enabled) { onSelect(agent.name) }
        }
        if (agents.more.isNotEmpty()) AgentChoiceHeading(stringResource(R.string.agent_start_more))
        for (agent in agents.more) {
            AgentChoiceRow(agent.name, agent.description, selected == agent.name, enabled) { onSelect(agent.name) }
        }
    }
}

@Composable
private fun AgentChoiceHeading(text: String) {
    Text(
        text, Modifier.padding(top = 8.dp),
        style = MaterialTheme.typography.titleSmall, color = MaterialTheme.colorScheme.primary,
    )
}

@Composable
internal fun AgentStartNote(text: String) {
    Text(text, style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant)
}

@Composable
private fun AgentChoiceRow(
    name: String,
    description: String?,
    selected: Boolean,
    enabled: Boolean,
    onClick: () -> Unit,
) {
    Row(
        Modifier.fillMaxWidth()
            .selectable(selected = selected, enabled = enabled, role = Role.RadioButton, onClick = onClick)
            .padding(vertical = 8.dp),
        verticalAlignment = Alignment.CenterVertically,
    ) {
        RadioButton(selected = selected, onClick = null, enabled = enabled)
        Column(Modifier.padding(start = 12.dp)) {
            Text(name, style = MaterialTheme.typography.bodyLarge)
            if (description != null) {
                Text(
                    description, style = MaterialTheme.typography.bodySmall,
                    color = MaterialTheme.colorScheme.onSurfaceVariant,
                    maxLines = 3, overflow = TextOverflow.Ellipsis,
                )
            }
        }
    }
}

/** A new chat or model starts with no device warning. The host checks the route on use. */
@Composable
internal fun rememberRunsOnDevice(
    local: Boolean, sessionId: String?, refresh: Int,
    lookup: suspend (Context, String?) -> Boolean? = ::readRunsOnDevice,
): Boolean? {
    if (!local) return false
    val context = LocalContext.current
    // Key the state itself. Restarting only the producer would expose the
    // previous chat's value until the new producer gets its first turn.
    return key(context, sessionId, refresh, chatModelRevision()) {
        produceState<Boolean?>(null) { value = lookup(context, sessionId) }.value
    }
}

private suspend fun readRunsOnDevice(context: Context, sessionId: String?): Boolean? = withContext(Dispatchers.IO) {
    try {
        ProviderStore(context.filesDir.path, AndroidPlatformKeystore(context)).use {
            effectiveLocalModel(it, sessionId, newChat = sessionId == null)
        }.first == "local-gguf"
    } catch (error: Exception) {
        if (error is CancellationException) throw error
        null
    }
}

// ---------------------------------------------------------------------------
// Start a chat with an agent
// ---------------------------------------------------------------------------

internal sealed interface StartAgentOutcome {
    data class Started(val sessionId: String) : StartAgentOutcome
    data class RunsStandard(val sessionId: String, val onDevice: Boolean, val reason: String?) : StartAgentOutcome
    data class AgentUnknown(val sessionId: String) : StartAgentOutcome
    data class NotCreated(val reason: String?) : StartAgentOutcome
    data object CreateUnknown : StartAgentOutcome
}

/** Creates one chat, then selects its agent. No step is ever repeated. */
internal fun startAgentChat(create: () -> String, select: (String) -> ManageRunResult): StartAgentOutcome {
    val sessionId = try {
        create()
    } catch (error: Exception) {
        if (error is CancellationException) throw error
        return if (refusedByHost(error)) StartAgentOutcome.NotCreated(refusalText(error))
        else StartAgentOutcome.CreateUnknown
    }
    val result = try {
        select(sessionId)
    } catch (error: Exception) {
        if (error is CancellationException) throw error
        return if (refusedByHost(error)) StartAgentOutcome.RunsStandard(sessionId, false, refusalText(error))
        else StartAgentOutcome.AgentUnknown(sessionId)
    }
    return when (agentSelectStage(result)) {
        AgentSelectStage.Chosen -> StartAgentOutcome.Started(sessionId)
        AgentSelectStage.OnDevice -> StartAgentOutcome.RunsStandard(sessionId, true, null)
        AgentSelectStage.Refused ->
            StartAgentOutcome.RunsStandard(sessionId, false, result.text.takeIf(String::isNotBlank))
        AgentSelectStage.Unconfirmed -> StartAgentOutcome.AgentUnknown(sessionId)
    }
}

/** [visit] is the one the agent was picked on. The dialog outlives it, so that an uncertain result is still shown. */
@Composable
internal fun StartAgentDialog(
    agent: OverviewAgentDef,
    connection: HarwConnection,
    state: WorkspaceState,
    visit: OverviewVisit,
    onOpen: (String) -> Unit,
    onDismiss: () -> Unit,
) {
    var running by remember(connection, visit, agent.name) { mutableStateOf(false) }
    var outcome by remember(connection, visit, agent.name) { mutableStateOf<StartAgentOutcome?>(null) }
    val scope = rememberCoroutineScope()
    val onDevice = rememberRunsOnDevice(state.local, null, 0)
    // Once a chat exists there is no way back to a second one.
    val created = when (val done = outcome) {
        is StartAgentOutcome.RunsStandard -> done.sessionId
        is StartAgentOutcome.AgentUnknown -> done.sessionId
        else -> null
    }
    val current = state.overviewVisit() == visit
    // The chat can only be opened on the connection that created it.
    val openable = created.takeIf { current }
    LaunchedEffect(current, running, outcome) {
        if (!current && !running && outcome == null) onDismiss()
    }
    fun start() {
        val now = connection.state.value
        if (running || !now.canCreate || now.overviewVisit() != visit) return
        running = true
        outcome = null
        scope.launch {
            try {
                val msg = connection.overviewMsgId()
                var ran = false
                // Both steps in one call: leaving the screen cannot stop between them.
                val result = connection.overviewCall(visit) { core, link ->
                    ran = true
                    startAgentChat(
                        create = { core.createSessionOnLink(null, link).sessionId },
                        select = { id -> core.agentsSelectOnLink(id, agent.name, msg, link) },
                    )
                }
                val done = result.getOrElse {
                    if (ran) StartAgentOutcome.CreateUnknown else StartAgentOutcome.NotCreated(it.message)
                }
                outcome = done
                if (done is StartAgentOutcome.Started) onOpen(done.sessionId)
            } finally {
                running = false
            }
        }
    }
    AlertDialog(
        onDismissRequest = {
            when {
                running -> Unit
                openable != null -> onOpen(openable)
                else -> onDismiss()
            }
        },
        title = { Text(stringResource(R.string.agent_start_chat_title, agent.name)) },
        text = {
            Column(Modifier.verticalScroll(rememberScrollState()), verticalArrangement = Arrangement.spacedBy(8.dp)) {
                val refused = stringResource(R.string.overview_refused)
                when (val done = outcome) {
                    is StartAgentOutcome.RunsStandard -> StatusMessage(
                        stringResource(
                            R.string.agent_start_runs_standard,
                            if (done.onDevice) stringResource(R.string.agent_start_on_device) else done.reason ?: refused,
                        ),
                        error = true,
                    )
                    is StartAgentOutcome.AgentUnknown ->
                        StatusMessage(stringResource(R.string.agent_start_agent_unknown), error = true)
                    is StartAgentOutcome.NotCreated ->
                        StatusMessage(stringResource(R.string.agent_start_not_created, done.reason ?: refused), error = true)
                    StartAgentOutcome.CreateUnknown ->
                        StatusMessage(stringResource(R.string.agent_start_create_unknown), error = true)
                    is StartAgentOutcome.Started, null -> Unit
                }
                if (created == null && outcome != StartAgentOutcome.CreateUnknown) {
                    agent.description?.takeIf(String::isNotBlank)?.let { Text(it) }
                    if (agent.role in OrchestratorRoles) {
                        Text(stringResource(R.string.agent_start_orchestrators_note))
                    }
                    Text(stringResource(R.string.agent_start_chat_body))
                    if (current && !state.canCreate) StatusMessage(stringResource(R.string.agent_start_no_right), error = true)
                    if (onDevice == true) StatusMessage(stringResource(R.string.agent_start_on_device), error = true)
                    if (running) StatusMessage(stringResource(R.string.agent_start_starting))
                }
            }
        },
        dismissButton = {
            if (created == null && outcome != StartAgentOutcome.CreateUnknown) {
                TextButton(enabled = !running, onClick = onDismiss) { Text(stringResource(android.R.string.cancel)) }
            }
        },
        confirmButton = {
            when {
                openable != null ->
                    TextButton(onClick = { onOpen(openable) }) { Text(stringResource(R.string.agent_start_open_chat)) }
                created != null || outcome == StartAgentOutcome.CreateUnknown ->
                    TextButton(onClick = onDismiss) { Text(stringResource(R.string.chat_screen_close)) }
                else -> TextButton(
                    enabled = !running && current && state.canCreate && onDevice != true,
                    onClick = ::start,
                ) { Text(stringResource(R.string.agent_start_chat)) }
            }
        },
    )
}

// ---------------------------------------------------------------------------
// Hand a job to a server
// ---------------------------------------------------------------------------

/** Title of the new chat: the first line with visible text. */
internal fun handOffTitle(text: String): String? {
    val line = text.lineSequence()
        .map { raw -> raw.filterNot(Char::isISOControl).trim() }
        .firstOrNull(String::isNotEmpty) ?: return null
    if (line.codePointCount(0, line.length) <= HandOffTitleLimit) return line
    return line.substring(0, line.offsetByCodePoints(0, HandOffTitleLimit)).trim()
}

/** Why no job can be handed to [server] now, otherwise null. */
internal fun handOffBlock(server: WorkspaceState?): Int? = when {
    server == null || server.profile == null -> R.string.overview_offline_no_profile
    server.overviewVisit() == null -> R.string.overview_offline_gateway
    !server.canCreate -> R.string.agent_start_no_right
    else -> null
}

/** Without a receipt a started call may have had an effect. */
internal fun handOffStage(receipt: HandOffReceipt?, started: Boolean): HandOffStage =
    receipt?.stage ?: if (started) HandOffStage.UNCERTAIN else HandOffStage.NOT_STARTED

/** Every text takes the chat title and the server name. */
internal fun handOffText(stage: HandOffStage): Int = when (stage) {
    HandOffStage.SUBMITTED -> R.string.agent_start_hand_off_submitted
    HandOffStage.CREATED_NOT_SUBMITTED -> R.string.agent_start_hand_off_not_sent
    HandOffStage.UNCERTAIN -> R.string.agent_start_hand_off_uncertain
    HandOffStage.NOT_STARTED -> R.string.agent_start_hand_off_not_started
}

/** In every other stage the user first has to return to the form. */
internal fun handOffMaySendDirectly(stage: HandOffStage?): Boolean =
    stage == null || stage == HandOffStage.NOT_STARTED

/** [visit] is the server visit the job was sent on. */
internal data class HandOffOutcome(
    val stage: HandOffStage,
    val sessionId: String?,
    val title: String,
    val server: String,
    val visit: OverviewVisit,
    val detail: String?,
)

/** Outlives screens, so a running job is finished and its result is kept. */
private val HandOffScope by lazy { CoroutineScope(SupervisorJob() + Dispatchers.Main.immediate) }

/** One job that is written, sent or needs attention. The text is private: memory only, never saved or logged. */
internal class HandOffState {
    var text by mutableStateOf("")
    var projectKey by mutableStateOf<String?>(null)
        private set
    var agent by mutableStateOf<String?>(null)
        private set
    var running by mutableStateOf(false)
        private set
    var outcome by mutableStateOf<HandOffOutcome?>(null)
        private set
    /** Project and agent were reset because the connection changed. */
    var choiceReset by mutableStateOf(false)
        private set
    /** The visit whose lists project and agent come from. */
    private var choiceVisit: OverviewVisit? = null

    private fun choicesFit(visit: OverviewVisit) = projectKey == null && agent == null || choiceVisit == visit

    fun chooseProject(visit: OverviewVisit, key: String?) {
        follow(visit)
        projectKey = key
        chosen(visit)
    }

    fun chooseAgent(visit: OverviewVisit, name: String?) {
        follow(visit)
        agent = name
        chosen(visit)
    }

    private fun chosen(visit: OverviewVisit) {
        choiceVisit = visit
        choiceReset = false
    }

    /** Another connection may mean other projects and agents, so nothing is carried over. */
    fun follow(visit: OverviewVisit?) {
        if (visit == null || choicesFit(visit)) return
        projectKey = null
        agent = null
        choiceReset = true
    }

    /** Only returns to the form. */
    fun clearOutcome() {
        outcome = null
    }

    /** One call per tap, never repeated. [visit] is the one shown to the user. */
    fun send(server: HarwConnection, visit: OverviewVisit, fallbackTitle: String) {
        val state = server.state.value
        if (running || text.isBlank() || !handOffMaySendDirectly(outcome?.stage) || handOffBlock(state) != null ||
            state.overviewVisit() != visit || !choicesFit(visit)
        ) return
        val title = handOffTitle(text) ?: fallbackTitle
        val serverName = serverProfileLabel(state.profile?.label.orEmpty())
        val request = HandOffRequest(title, projectKey, agent, text, server.overviewMsgId())
        running = true
        outcome = null
        choiceReset = false
        HandOffScope.launch {
            var started = false
            var receipt: HandOffReceipt? = null
            var failure: String? = null
            try {
                // A failure does not prove that nothing was sent: it is also reported when the visit has changed.
                server.overviewCall(visit) { core, link ->
                    started = true
                    core.handOffJobOnLink(request, link).also { receipt = it }
                }.onFailure { failure = it.message }
            } finally {
                val stage = handOffStage(receipt, started)
                val detail = if (receipt == null) failure else receipt?.detail
                outcome = HandOffOutcome(
                    stage, receipt?.sessionId, title, serverName, visit, detail?.takeIf(String::isNotBlank),
                )
                if (stage == HandOffStage.SUBMITTED) {
                    text = ""
                    projectKey = null
                    agent = null
                    // The next job starts with an empty form, whatever happened to the connection meanwhile.
                    choiceReset = false
                }
                running = false
            }
            if (outcome?.stage == HandOffStage.SUBMITTED && server.state.value.overviewVisit() == visit) {
                server.refreshSessions()
            }
        }
    }
}

/**
 * Jobs of this process by phone chat, or [Overview] for the agents page. The settings are rebuilt on every reconnect
 * and rotation, which must not lose a text or an uncertain result. Two windows may show the same entry, so every [of]
 * is paired with one [release]. Main thread only.
 */
internal object HandOffDesk {
    const val Overview = "overview"
    private val entries = mutableMapOf<String, Entry>()

    private class Entry(val handOff: HandOffState) {
        var users = 0
    }

    fun of(key: String): HandOffState {
        val entry = entries.getOrPut(key) { Entry(HandOffState()) }
        entry.users++
        return entry.handOff
    }

    fun release(key: String) {
        val entry = entries[key] ?: return
        if (entry.users > 0) entry.users--
        val handOff = entry.handOff
        if (entry.users == 0 && !handOff.running && handOff.text.isBlank() && handOff.outcome == null) {
            entries.remove(key)
        }
    }
}

/** Opens the hand-over. It stays enabled while a job is running or its result can be read. */
@Composable
internal fun HandOffButton(
    server: WorkspaceState?,
    handOff: HandOffState,
    modifier: Modifier = Modifier,
    onClick: () -> Unit,
) {
    val block = handOffBlock(server)
    val outcome = handOff.outcome
    Column(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
        OutlinedButton(onClick = onClick, enabled = block == null || handOff.running || outcome != null) {
            Text(stringResource(R.string.agent_start_hand_off))
        }
        when {
            handOff.running -> AgentStartNote(stringResource(R.string.agent_start_hand_off_sending))
            outcome != null && outcome.stage != HandOffStage.SUBMITTED ->
                StatusMessage(stringResource(R.string.agent_start_hand_off_open_result), error = true)
            block != null -> AgentStartNote(stringResource(block))
        }
    }
}

/** [onOpenChat] is null where no existing navigation leads to a server chat. */
@Composable
internal fun HandOffDialog(
    server: HarwConnection,
    handOff: HandOffState,
    onOpenChat: ((String, OverviewVisit) -> Unit)?,
    onDismiss: () -> Unit,
) {
    val state by server.state.collectAsState()
    val visit = state.overviewVisit()
    LaunchedEffect(handOff, visit) { handOff.follow(visit) }
    val outcome = handOff.outcome
    if (outcome == null || outcome.stage == HandOffStage.NOT_STARTED) {
        HandOffForm(server, state, visit, handOff, outcome, onDismiss)
    } else {
        HandOffResult(outcome, handOff, onOpenChat.takeIf { visit == outcome.visit }, onDismiss)
    }
}

/** [failed] is an earlier attempt that created nothing. */
@Composable
private fun HandOffForm(
    server: HarwConnection,
    state: WorkspaceState,
    visit: OverviewVisit?,
    handOff: HandOffState,
    failed: HandOffOutcome?,
    onDismiss: () -> Unit,
) {
    val block = handOffBlock(state)
    val editable = !handOff.running
    val projectsCurrent = state.projectSummariesGeneration != null && state.projectSummariesGeneration == state.generation
    LaunchedEffect(server, visit) {
        if (visit != null && !projectsCurrent) server.refreshProjects()
    }
    val choice = rememberAgentChoice(server, visit, null)
    val status = remember(choice.offer, choice.loadError) { agentChoiceStatus(choice.offer, choice.loadError, null) }
    val agent = handOff.agent
    // The server would create the chat and then refuse the agent.
    val agentGone = status is AgentChoiceStatus.Ready && agent !in status.agents.choices
    val fallbackTitle = stringResource(R.string.agent_start_hand_off)
    fun close() {
        // Nothing was created and the text stays, so there is nothing left to check.
        if (failed != null) handOff.clearOutcome()
        onDismiss()
    }
    AlertDialog(
        onDismissRequest = ::close,
        title = { Text(stringResource(R.string.agent_start_hand_off)) },
        text = {
            Column(
                Modifier.fillMaxWidth().verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                if (failed != null) {
                    StatusMessage(stringResource(handOffText(failed.stage), failed.title, failed.server), error = true)
                    failed.detail?.let { AgentStartNote(stringResource(R.string.agent_start_reason, it)) }
                }
                state.profile?.let {
                    Text(stringResource(R.string.agent_start_hand_off_server, serverProfileLabel(it.label)))
                }
                if (block != null) StatusMessage(stringResource(block), error = true)
                OutlinedTextField(
                    value = handOff.text,
                    onValueChange = { handOff.text = it },
                    modifier = Modifier.fillMaxWidth(),
                    enabled = editable,
                    label = { Text(stringResource(R.string.agent_start_hand_off_job)) },
                    minLines = 4,
                    maxLines = 12,
                )
                AgentStartNote(stringResource(R.string.agent_start_hand_off_note))
                if (handOff.choiceReset) {
                    StatusMessage(stringResource(R.string.agent_start_hand_off_changed), error = true)
                }
                if (visit != null) {
                    if (projectsCurrent && state.projectsSupported && !state.projectsLegacy) {
                        HandOffProjectChoice(state, handOff.projectKey, editable) { handOff.chooseProject(visit, it) }
                    }
                    // Also names the choice while the list is loading or could not be loaded.
                    AgentChoiceHeading(
                        stringResource(R.string.agent_start_button) + " · " +
                            (agent ?: stringResource(R.string.agent_start_standard)),
                    )
                    AgentChoiceList(
                        status = status,
                        selected = agent,
                        enabled = editable,
                        standardEnabled = editable,
                        onRetry = choice::reload,
                        onSelect = { handOff.chooseAgent(visit, it) },
                    )
                }
                if (handOff.running) StatusMessage(stringResource(R.string.agent_start_hand_off_sending))
            }
        },
        dismissButton = {
            // A running job continues without this dialog.
            TextButton(onClick = ::close) {
                Text(stringResource(if (handOff.running) R.string.chat_screen_close else android.R.string.cancel))
            }
        },
        confirmButton = {
            TextButton(
                enabled = editable && handOff.text.isNotBlank() && block == null && visit != null && !agentGone,
                onClick = { if (visit != null) handOff.send(server, visit, fallbackTitle) },
            ) { Text(stringResource(R.string.agent_start_hand_off_send)) }
        },
    )
}

@Composable
private fun HandOffProjectChoice(
    state: WorkspaceState,
    selected: String?,
    enabled: Boolean,
    onSelect: (String?) -> Unit,
) {
    var open by remember { mutableStateOf(false) }
    val none = stringResource(R.string.directory_no_project)
    val projects = state.projects.filter { it.projectKey != NoProjectKey }
    val label = if (selected == null) none
    else projects.firstOrNull { it.projectKey == selected }?.let { projectDisplayLabel(it) } ?: selected
    Box {
        OutlinedButton(onClick = { open = true }, enabled = enabled) {
            Text(
                stringResource(R.string.agent_start_hand_off_project) + " · " + label,
                maxLines = 1, overflow = TextOverflow.Ellipsis,
            )
        }
        DropdownMenu(expanded = open && enabled, onDismissRequest = { open = false }) {
            DropdownMenuItem(text = { Text(none) }, onClick = {
                open = false
                onSelect(null)
            })
            for (project in projects) {
                DropdownMenuItem(text = { Text(projectDisplayLabel(project)) }, onClick = {
                    open = false
                    onSelect(project.projectKey)
                })
            }
        }
    }
}

@Composable
private fun HandOffResult(
    outcome: HandOffOutcome,
    handOff: HandOffState,
    onOpenChat: ((String, OverviewVisit) -> Unit)?,
    onDismiss: () -> Unit,
) {
    val submitted = outcome.stage == HandOffStage.SUBMITTED
    val sessionId = outcome.sessionId
    fun close() {
        if (submitted) handOff.clearOutcome()
        onDismiss()
    }
    AlertDialog(
        onDismissRequest = ::close,
        title = { Text(stringResource(R.string.agent_start_hand_off)) },
        text = {
            Column(
                Modifier.fillMaxWidth().verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                StatusMessage(
                    stringResource(handOffText(outcome.stage), outcome.title, outcome.server), error = !submitted,
                )
                outcome.detail?.let { AgentStartNote(stringResource(R.string.agent_start_reason, it)) }
                if (!submitted) {
                    AgentChoiceHeading(stringResource(R.string.agent_start_hand_off_job))
                    SelectionContainer { Text(handOff.text) }
                }
            }
        },
        dismissButton = {
            if (!submitted) {
                TextButton(onClick = handOff::clearOutcome) {
                    Text(
                        stringResource(
                            if (outcome.stage == HandOffStage.UNCERTAIN) R.string.agent_start_hand_off_checked
                            else R.string.agent_start_hand_off_edit,
                        ),
                    )
                }
            }
            if (onOpenChat != null && sessionId != null) {
                TextButton(onClick = {
                    if (submitted) handOff.clearOutcome()
                    onOpenChat(sessionId, outcome.visit)
                }) { Text(stringResource(R.string.agent_start_open_chat)) }
            }
        },
        confirmButton = { TextButton(onClick = ::close) { Text(stringResource(R.string.chat_screen_close)) } },
    )
}
