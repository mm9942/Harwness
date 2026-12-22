package dev.harw.mobile

import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.BoxWithConstraints
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.selection.selectable
import androidx.compose.foundation.selection.selectableGroup
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Surface
import androidx.compose.ui.Alignment
import androidx.compose.ui.semantics.Role
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Badge
import androidx.compose.material3.FilterChip
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.platform.LocalDensity
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.clearAndSetSemantics
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.heading
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextAlign
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodFeedRequest
import uniffi.harw_mobile_ffi.MobileDodAssignedIncident
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodQuery
import uniffi.harw_mobile_ffi.MobileDodQuestionCursor
import uniffi.harw_mobile_ffi.MobileDodRead
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileDodVerdictCursor
import uniffi.harw_mobile_ffi.MobileDodTerminalRow

internal enum class HomeDestination { Local, Cloud, Dod }

internal sealed interface DodReadResult {
    data class Ready(
        val value: MobileDodRead,
        val observedAt: Long = android.os.SystemClock.elapsedRealtime(),
    ) : DodReadResult
    data object Unsupported : DodReadResult
    data object Unavailable : DodReadResult
    data object Busy : DodReadResult
}

@Composable
internal fun HomeDestinationSwitch(
    selected: HomeDestination, enabled: Boolean, pendingDodQuestions: UInt?, onSelect: (HomeDestination) -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier = Modifier.fillMaxWidth().padding(horizontal = 12.dp, vertical = 5.dp),
        shape = RoundedCornerShape(15.dp),
        color = colors.surfaceContainer,
    ) {
        Row(
            Modifier.selectableGroup().padding(4.dp),
            horizontalArrangement = Arrangement.spacedBy(3.dp),
        ) {
            HomeDestination.entries.forEach { destination ->
                val label = when (destination) {
                    HomeDestination.Local -> stringResource(R.string.directory_local)
                    HomeDestination.Cloud -> stringResource(R.string.directory_cloud)
                    HomeDestination.Dod -> stringResource(R.string.dod_status_tab)
                }
                DodSegment(
                    label, selected == destination, Modifier.weight(1f), enabled,
                    pendingQuestions = pendingDodQuestions.takeIf { destination == HomeDestination.Dod },
                ) { onSelect(destination) }
            }
        }
    }
}

@Composable
private fun DodSegment(
    label: String,
    selected: Boolean,
    modifier: Modifier,
    enabled: Boolean = true,
    pendingQuestions: UInt? = null,
    onClick: () -> Unit,
) {
    val colors = MaterialTheme.colorScheme
    Surface(
        modifier = modifier,
        shape = RoundedCornerShape(11.dp),
        color = if (selected) colors.primaryContainer else colors.surfaceContainer,
        contentColor = if (selected) colors.onPrimaryContainer else colors.onSurfaceVariant,
    ) {
        Box(
            Modifier.selectable(selected, enabled = enabled, role = Role.Tab, onClick = onClick)
                .heightIn(min = 48.dp).padding(horizontal = 3.dp, vertical = 4.dp),
            contentAlignment = Alignment.Center,
        ) {
            Row(horizontalArrangement = Arrangement.spacedBy(4.dp), verticalAlignment = Alignment.CenterVertically) {
                Text(
                    label, Modifier.weight(1f, fill = false),
                    textAlign = TextAlign.Center, style = MaterialTheme.typography.labelLarge,
                )
                if (pendingQuestions != null && pendingQuestions > 0u) {
                    val description = pluralStringResource(
                        R.plurals.dod_pending_question_count,
                        pendingQuestions.coerceAtMost(Int.MAX_VALUE.toUInt()).toInt(),
                        pendingQuestions.toString(),
                    )
                    Badge(Modifier.clearAndSetSemantics { contentDescription = description }) {
                        Text(if (pendingQuestions > 99u) stringResource(R.string.dod_pending_question_overflow) else pendingQuestions.toString())
                    }
                }
            }
        }
    }
}

internal enum class DodSection(val label: Int) {
    Overview(R.string.dod_status_overview),
    Sensors(R.string.dod_status_sensors),
    Findings(R.string.dod_status_findings),
    Incidents(R.string.dod_status_incidents),
    Decisions(R.string.dod_status_decisions),
    Inbox(R.string.dod_status_inbox),
}

private enum class DodInboxFilter(val label: Int) {
    All(R.string.dod_inbox_filter_all),
    Open(R.string.dod_inbox_filter_open),
    Unconfirmed(R.string.dod_inbox_filter_unconfirmed),
    Answered(R.string.dod_inbox_filter_answered),
}

/** Same severity classes as the page summary. A value without its own class stays reachable under Other. */
internal enum class DodSeverityFilter(val severity: String?, val label: Int) {
    All(null, R.string.dod_inbox_filter_all),
    Critical("critical", R.string.dod_status_critical),
    High("high", R.string.dod_status_high),
    Medium("medium", R.string.dod_status_medium),
    Low("low", R.string.dod_status_low),
    Info("info", R.string.dod_status_info),
    Other(null, R.string.dod_findings_severity_other);

    fun accepts(value: String): Boolean = when (this) {
        All -> true
        Other -> entries.none { it.severity == value }
        else -> severity == value
    }
}

internal data class DodFindingFilter(
    val search: String = "", val severity: DodSeverityFilter = DodSeverityFilter.All,
) {
    val active: Boolean get() = severity != DodSeverityFilter.All || search.isNotBlank()
}

private fun dodSearchTerms(search: String): List<String> = search.split(' ', '\t', '\n').filter(String::isNotBlank)

private fun dodTermsMatch(terms: List<String>, vararg fields: String?): Boolean =
    terms.all { term -> fields.any { field -> field?.contains(term, ignoreCase = true) == true } }

/** Narrows only the rows of the loaded page. It never asks the host for more findings. */
internal fun dodVisibleFindings(
    rows: List<MobileDodFinding>, sensor: String?, filter: DodFindingFilter, label: (Int) -> String,
): List<MobileDodFinding> {
    val terms = dodSearchTerms(filter.search)
    return rows.filter {
        (sensor == null || it.sensor == sensor) && filter.severity.accepts(it.severity) &&
            dodTermsMatch(terms, it.id, it.rule, it.summary, it.severity, dodStatusLabel(it.severity)?.let(label),
                it.basis, dodStatusLabel(it.basis)?.let(label), it.sensor, it.recordDigest)
    }
}

@Composable
internal fun DodScreen(
    connection: HarwConnection, state: WorkspaceState, authorization: ApprovalAuthorization,
    route: DodRoute, modifier: Modifier = Modifier, routeCurrent: () -> Boolean,
) {
    val scope = dodAlertScope(state)
    val destination = route.destination
    val linkedFinding = destination as? DodAlertDestination.Finding
    val linkedDispatch = destination as? DodAlertDestination.Dispatch
    val linkedGap = (destination as? DodAlertDestination.Coverage)?.target as? DodCoverageTarget.Gap
    var linkedTicket by remember(scope, route.visit) {
        mutableStateOf((destination as? DodAlertDestination.Question)?.ticket)
    }
    var handoff by remember(scope, route.visit) { mutableStateOf<MobileDodAssignedIncident?>(null) }
    var entered by remember(scope, route.visit) { mutableStateOf(destination == null) }
    var section by remember(route.visit) {
        mutableStateOf(destination?.section ?: if (route.inbox) DodSection.Inbox else DodSection.Overview)
    }
    var sensorFilter by remember(scope, route.visit) { mutableStateOf<String?>(null) }
    var findingFilter by remember(scope, route.visit) { mutableStateOf(DodFindingFilter()) }
    var inboxSearch by remember(scope, route.visit) { mutableStateOf("") }
    var inboxFilter by remember(scope, route.visit) {
        mutableStateOf(if (linkedTicket != null) DodInboxFilter.Open else DodInboxFilter.All)
    }
    var questionAfter by remember(scope, route.visit) { mutableStateOf<MobileDodQuestionCursor?>(null) }
    var journalAfter by remember(scope, route.visit) { mutableStateOf(linkedDispatch?.after) }
    var verdictBefore by remember(scope, route.visit) { mutableStateOf<MobileDodVerdictCursor?>(null) }
    var history by remember(scope, route.visit) { mutableStateOf(linkedFinding != null || linkedGap != null) }
    var findingAfter by remember(scope, route.visit) { mutableStateOf(linkedFinding?.after ?: linkedGap?.after) }
    var preferredReceipt by remember(scope, route.visit) { mutableStateOf<String?>(null) }
    var refresh by remember(route.visit) { mutableStateOf(0) }
    val fence = remember(scope, route.visit, section, findingAfter, history, journalAfter, questionAfter, verdictBefore, refresh) {
        DodReadFence(scope)
    }
    val currentFence by rememberUpdatedState(fence)
    val currentRoute by rememberUpdatedState(routeCurrent)
    var read by remember(fence) { mutableStateOf<DodReadResult>(DodReadResult.Unavailable) }
    var auditRequestedAt by remember(fence) { mutableStateOf(0L) }
    var loading by remember(fence) { mutableStateOf(false) }
    var confirmationError by remember(fence) { mutableStateOf<String?>(null) }
    var checkingAnswer by remember(fence) { mutableStateOf(false) }
    val confirmationJobs = rememberCoroutineScope()
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val context = LocalContext.current
    val keyguard = remember(context) { context.getSystemService(android.app.KeyguardManager::class.java) }
    fun unlocked() = lifecycle.currentState == Lifecycle.State.RESUMED &&
        keyguard?.isDeviceLocked == false && !keyguard.isKeyguardLocked
    var notificationMute by remember(context) { mutableStateOf<DodNotificationMute?>(null) }
    LaunchedEffect(context, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            notificationMute = readDodNotificationMute(context)
        }
    }
    val ready = (read as? DodReadResult.Ready)?.takeIf { scope != null && dodAlertScope(connection.state.value) == scope }
    val snapshot = if (ready != null) ready.value.snapshot.agedHealth(ready.observedAt) else null
    val audit = if ((section == DodSection.Decisions || section == DodSection.Incidents) && snapshot != null) {
        rememberDefenseAudit(snapshot, auditRequestedAt)
    } else DodDefenseAuditView(MobileDodDefenseAuditState.MISSING)
    val inbox = snapshot?.inbox
    val inboxCurrent = if (ready != null && inbox != null && snapshot != null) {
        currentSample(maxOf(snapshot.asOfUnix, inbox.asOfUnix), minOf(snapshot.asOfUnix, inbox.asOfUnix),
            ready.observedAt)
    } else false
    val actor = inbox?.answerScope
    val rawAnswerState by connection.dodAnswers.state.collectAsState()
    val answer = rawAnswerState.takeIf { it.scope == scope && it.recipient == actor && actor != null } ?: DodAnswerStatus()
    val needsInbox = section in setOf(DodSection.Inbox, DodSection.Decisions, DodSection.Overview, DodSection.Incidents)
    val lookup = answer.receiptRequest(actor, preferredReceipt).takeIf { section == DodSection.Inbox }
    var receiptNotice by remember(fence, actor, lookup) { mutableStateOf<Int?>(null) }
    val selectedSection = section
    val selectedQuestion = questionAfter
    val selectedFinding = findingAfter
    val selectedJournal = journalAfter
    val selectedVerdict = verdictBefore
    val selectedHistory = history
    val selectedRefresh = refresh
    fun current() = fence.accepts(currentFence, dodAlertScope(connection.state.value), currentRoute()) &&
        section == selectedSection && questionAfter == selectedQuestion && findingAfter == selectedFinding &&
        journalAfter == selectedJournal && verdictBefore == selectedVerdict && history == selectedHistory && refresh == selectedRefresh

    LaunchedEffect(fence) {
        if (scope == null) return@LaunchedEffect
        val query = MobileDodQuery(
            includeVerdicts = section == DodSection.Decisions || section == DodSection.Incidents,
            feed = if (section == DodSection.Findings && history) MobileDodFeedRequest(findingAfter) else null,
            includeInbox = needsInbox,
            journalAfter = journalAfter.takeIf { section == DodSection.Decisions || section == DodSection.Incidents },
            questionAfter = questionAfter.takeIf { section == DodSection.Inbox },
            verdictBefore = selectedVerdict.takeIf { selectedSection == DodSection.Decisions },
        )
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (destination != null && !entered) read = DodReadResult.Unavailable
            while (current()) {
                if (destination != null && !entered && !unlocked()) {
                    read = DodReadResult.Unavailable
                    delay(1_000)
                    continue
                }
                loading = true
                val requestedAt = android.os.SystemClock.elapsedRealtime()
                val result = try { connection.readDod(scope, query) } finally { loading = false }
                if (!current()) break
                if (result != DodReadResult.Busy) {
                    // Include the round trip in the audit age. A busy read
                    // must not give an older snapshot a new starting time.
                    auditRequestedAt = requestedAt
                    read = result
                }
                delay(if (result == DodReadResult.Busy) 1_000 else 15_000)
            }
        }
    }

    val notificationTicket = linkedTicket
    fun matchesAlert(): Boolean = destination != null && scope != null && scope == route.scope &&
        snapshot != null && ready != null && read === ready && current() &&
        destination.availableAt(snapshot, audit, android.os.SystemClock.elapsedRealtime() - ready.observedAt)
    if (!entered && destination != null) {
        val accepted = unlocked() && matchesAlert()
        LaunchedEffect(fence, ready, accepted) {
            if (accepted && scope != null && unlocked() && matchesAlert()) {
                entered = true
                recordDodAlertOpened(context, scope, route)
            }
        }
        val text = if (loading || accepted) R.string.dod_status_loading else R.string.dod_alert_expired
        DodCard { Text(stringResource(text)) }
        return
    }

    // Every handoff waits for a new inbox read on this exact profile and link.
    // A changed grant or ticket never opens a replacement by finding ID.
    val pendingHandoff = handoff
    if (pendingHandoff != null) {
        val ticket = if (ready != null && current()) ready.value.snapshot.assignedTicket(
            pendingHandoff, android.os.SystemClock.elapsedRealtime() - ready.observedAt,
        ) else null
        LaunchedEffect(fence, ready, ticket) {
            if (ticket != null && ready != null && current() && handoff == pendingHandoff &&
                ready.value.snapshot.assignedTicket(
                    pendingHandoff, android.os.SystemClock.elapsedRealtime() - ready.observedAt,
                ) == ticket
            ) {
                linkedTicket = ticket
                handoff = null
            }
        }
        DodCard {
            Text(stringResource(if (loading || ticket != null) R.string.dod_status_loading else R.string.dod_assigned_stale))
            TextButton(onClick = {
                handoff = null
                linkedTicket = null
                section = DodSection.Overview
            }) { Text(stringResource(R.string.common_back)) }
        }
        return
    }

    LaunchedEffect(fence, inbox, actor) {
        if (scope == null || !current() || inbox == null) return@LaunchedEffect
        connection.dodAnswers.bindRecipient(scope, actor)
    }

    // Reading the ordinary inbox cannot resolve or resubmit a stored decision.
    // Ask for the complete original request on a separate action visit. Keep
    // normal polling independent if that optional carrier is unavailable.
    LaunchedEffect(fence, ready?.observedAt, actor, lookup, rawAnswerState.binding) {
        if (scope == null || actor == null || lookup == null || ready == null ||
            !current() || !ready.value.answerSupported || inbox?.sourceCurrent != true
        ) return@LaunchedEffect
        fun sameRequest() = current() && read === ready &&
            connection.dodAnswers.recipientCurrent(scope, actor, answer.binding) &&
            connection.dodAnswers.state.value.receiptRequest(actor, lookup.requestId) == lookup
        if (!sameRequest()) return@LaunchedEffect
        val result = connection.dodAnswers.checkReceipt(scope, actor, lookup) { binding ->
            connection.readDodReceipt(scope, actor, binding, lookup)
        }
        if (!sameRequest()) return@LaunchedEffect
        when (result) {
            is DodAnswerResult.Accepted -> {
                val receipt = answer.exactReceipt(actor, listOf(result.receipt))
                if (receipt?.request == lookup) {
                    preferredReceipt = null
                    connection.dodAnswers.reconcile(scope, actor, receipt)
                }
            }
            DodAnswerResult.Unavailable -> receiptNotice = R.string.dod_receipt_unavailable
            DodAnswerResult.Unknown -> receiptNotice = R.string.dod_status_receipt_missing
        }
    }

    fun answerLabel(choice: MobileDodAnswer) = context.getString(dodAnswerLabel(choice))

    fun submit(question: MobileDodQuestion, choice: MobileDodAnswer) {
        if (scope == null || actor == null || !current() || !questionCurrent(ready, question.ticket) ||
            !answer.mayAnswer(question.ticket) || checkingAnswer || authorization.busy) return
        val node = state.profile?.serverNodeId ?: return
        val request = MobileDodAnswerRequest(java.util.UUID.randomUUID().toString(), question.ticket, choice)
        confirmationError = null
        authorization.confirm(
            "$node · ${answerLabel(choice)} · ${question.ticket.findingId}",
            title = context.getString(dodAnswerConfirmationTitle(choice)),
        ) { error ->
            if (!current()) return@confirm
            if (error != null) {
                confirmationError = error
                return@confirm
            }
            checkingAnswer = true
            confirmationJobs.launch {
                try {
                    val refreshed = connection.readDod(scope, MobileDodQuery(
                        includeVerdicts = false, feed = null, includeInbox = true,
                        journalAfter = null, questionAfter = questionAfter,
                    )) as? DodReadResult.Ready
                    if (!current()) return@launch
                    if (!questionCurrent(refreshed, request.ticket) || refreshed?.value?.snapshot?.inbox?.answerScope != actor) {
                        confirmationError = context.getString(R.string.dod_status_revalidate_failed)
                    } else connection.dodAnswers.submit(scope, actor, request) {
                        current() && questionCurrent(ready, request.ticket) && questionCurrent(refreshed, request.ticket)
                    }
                } finally {
                    if (current()) checkingAnswer = false
                }
            }
        }
    }

    val allowOverview = route.scope == null && section == DodSection.Overview
    var overviewAccess by remember(route.visit, allowOverview, state.profileCatalog, state.generation,
        state.sessionResetEpoch, state.deviceNodeId) { mutableStateOf<DodOverviewAccess?>(null) }
    var overviewUnavailable by remember(route.visit, allowOverview, state.profileCatalog, state.generation,
        state.sessionResetEpoch, state.deviceNodeId) { mutableStateOf(false) }
    if (allowOverview) overviewAccess?.let { access ->
        DodMultiNodeOverview(access, currentRoute) {
            if (overviewAccess === access) overviewAccess = null
        }
    }
    var assignmentOpen by remember(route.visit, allowOverview) { mutableStateOf(false) }
    if (allowOverview && assignmentOpen) {
        DodAssistantAssignmentDialog(connection, onProtect = {}) { assignmentOpen = false }
    }

    LazyColumn(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item { DodSectionSwitcher(state, section, loading, onRefresh = { refresh++ }) { section = it } }
        if (allowOverview) item(key = "dod-multi-node") {
            DodCard {
                val eligible = PinnedOnionAnchor.of(state) != null && !state.workerProfile && state.profileReady
                OutlinedButton(enabled = eligible && overviewAccess == null, onClick = {
                    if (currentRoute() && overviewAccess == null) {
                        overviewAccess = connection.dodOverviewAccess()
                        overviewUnavailable = overviewAccess == null
                    }
                }) { Text(stringResource(R.string.dod_multi_open)) }
                if (!eligible) Text(stringResource(R.string.dod_multi_required))
                else if (overviewUnavailable) Text(stringResource(R.string.dod_multi_unverified))
            }
        }
        if (allowOverview) item(key = "dod-assistant-assignment") {
            DodCard {
                Text(stringResource(R.string.uia_defense_title))
                Text(stringResource(R.string.uia_defense_summary))
                OutlinedButton(enabled = !state.local, onClick = { if (currentRoute()) assignmentOpen = true }) {
                    Text(stringResource(R.string.uia_defense_open))
                }
            }
        }
        notificationMute?.let { muted -> item(key = "dod-notification-mute") { DodNotificationMuteNotice(muted) } }
        if (snapshot == null || ready == null) {
            item { DodUnavailable(state, read, loading) }
            if (allowOverview && scope == null) item { DodWakeControls(connection) }
        } else {
            val focus = destination?.takeIf { matchesAlert() }
            val reportedSensors = dodReportedSensors(snapshot.health, snapshot.sensors, snapshot.sensorsTruncated)
                .takeIf { snapshot.healthStale == false }
            item { DodSourceCard(snapshot, state.profile?.serverNodeId, reportedSensors) }
            if (snapshot.healthStale != false || snapshot.inbox?.sourceCurrent == false || snapshot.inbox?.coverageGap == true) {
                item { DodSourceNotice(snapshot) }
            }
            if (section == DodSection.Overview || section == DodSection.Incidents) {
                items(snapshot.assignments.orEmpty()) { assignment ->
                    DodAssignedIncident(snapshot, assignment, ready.observedAt) { selected ->
                        if (current() && read === ready && snapshot.assignedTicket(
                                selected, android.os.SystemClock.elapsedRealtime() - ready.observedAt,
                            ) != null
                        ) {
                            linkedTicket = null
                            inboxFilter = DodInboxFilter.Open
                            inboxSearch = ""
                            questionAfter = null
                            preferredReceipt = null
                            handoff = selected
                            section = DodSection.Inbox
                        }
                    }
                }
            } else if (section == DodSection.Inbox && notificationTicket != null) {
                items(snapshot.assignments.orEmpty().filter {
                    snapshot.assignedTicket(it, android.os.SystemClock.elapsedRealtime() - ready.observedAt) == notificationTicket
                }) { assignment ->
                    DodAssignedIncident(snapshot, assignment, ready.observedAt, onOpen = null)
                }
            }
            when (section) {
                DodSection.Overview -> {
                    val key = dodCheckpointScope(state)
                    if (key != null && scope != null) item(key = "dod-alert-controls") {
                        DodCard { DodAlertControls(connection, scope, key) }
                    }
                    overview(snapshot, reportedSensors, inboxCurrent)
                }
                DodSection.Sensors -> sensors(snapshot, (focus as? DodAlertDestination.Coverage)?.target) { id ->
                    if (current()) {
                        sensorFilter = id
                        history = false
                        findingAfter = null
                        section = DodSection.Findings
                    }
                }
                DodSection.Findings -> findings(
                    snapshot, ready.value.feedSupported, history, findingAfter, sensorFilter,
                    (focus as? DodAlertDestination.Finding)?.cursor, auditRequestedAt, { sensorFilter = null },
                    filter = findingFilter,
                    onFilter = { findingFilter = it },
                    label = { context.getString(it) },
                ) { replay, after ->
                    history = replay
                    findingAfter = after
                }
                DodSection.Incidents -> incidents(snapshot, audit, inboxCurrent) { journalAfter = it }
                DodSection.Decisions -> decisions(snapshot, audit, verdictBefore, { verdictBefore = it },
                    (focus as? DodAlertDestination.Enforcement)?.row,
                    (focus as? DodAlertDestination.Dispatch)?.row) { journalAfter = it }
                DodSection.Inbox -> operatorInbox(
                    inbox, ready.value.pagingSupported,
                    ready.value.answerSupported && inbox?.answerScope != null, answer,
                    confirmationError, lookup?.requestId, receiptNotice, !loading && !checkingAnswer && !authorization.busy && scope != null && snapshot.healthStale == false &&
                        snapshot.source == "system" && inboxCurrent, questionAfter, { questionAfter = it },
                    focused = linkedTicket?.takeIf { dodQuestionStillOpen(ready, it) },
                    search = inboxSearch,
                    onSearch = { inboxSearch = it.take(160) },
                    filter = inboxFilter,
                    onFilter = { inboxFilter = it },
                    onCheck = { requestId -> preferredReceipt = requestId; refresh++ },
                    label = { context.getString(it) },
                    onAnswer = ::submit,
                )
            }
        }
    }
}

@Composable
private fun DodNotificationMuteNotice(muted: DodNotificationMute) {
    val message = when (muted) {
        DodNotificationMute.App -> stringResource(R.string.dod_notifications_app_muted)
        is DodNotificationMute.Channels -> pluralStringResource(R.plurals.dod_notifications_channels_muted, muted.count, muted.count)
    }
    DodCard {
        Text(message, modifier = Modifier.semantics { liveRegion = LiveRegionMode.Polite }, color = MaterialTheme.colorScheme.error)
    }
}

private fun questionCurrent(read: DodReadResult.Ready?, expected: MobileDodTicket): Boolean {
    val ready = read ?: return false
    val snapshot = ready.value.snapshot
    val inbox = snapshot.inbox ?: return false
    if (!ready.value.answerSupported || inbox.answerScope == null || !inbox.sourceCurrent || snapshot.healthStale != false ||
        snapshot.source != "system") return false
    return dodQuestionStillOpen(ready, expected)
}

private fun dodQuestionStillOpen(ready: DodReadResult.Ready, expected: MobileDodTicket): Boolean {
    val snapshot = ready.value.snapshot
    val inbox = snapshot.inbox ?: return false
    val age = android.os.SystemClock.elapsedRealtime() - ready.observedAt
    if (!snapshot.currentHealth(age) || inbox.questionGap || !inbox.sourceCurrent ||
        inbox.ownerEpoch != expected.ownerEpoch) return false
    return inbox.questions.singleOrNull { it.ticket == expected }?.let {
        dodSampleRemaining(maxOf(snapshot.asOfUnix, inbox.asOfUnix), minOf(snapshot.asOfUnix, inbox.asOfUnix),
            age, plannedEnd = it.expiresUnix) > 0L
    } == true
}

@Composable
private fun DodSectionSwitcher(
    state: WorkspaceState, section: DodSection, loading: Boolean,
    onRefresh: () -> Unit, onSelection: (DodSection) -> Unit,
) {
    Column(Modifier.padding(horizontal = 12.dp)) {
        Row(Modifier.fillMaxWidth()) {
            val node = state.profile?.serverNodeId
            Text(
                if (state.online && node != null) node else stringResource(R.string.dod_status_disconnected),
                Modifier.weight(1f), style = MaterialTheme.typography.titleMedium,
            )
            TextButton(onClick = onRefresh, enabled = state.online && !loading) {
                Text(stringResource(R.string.unified_home_refresh))
            }
        }
        BoxWithConstraints(Modifier.fillMaxWidth()) {
            val scale = LocalDensity.current.fontScale.coerceAtLeast(1f)
            val columns = when {
                maxWidth >= 312.dp * scale -> 3
                maxWidth >= 208.dp * scale -> 2
                else -> 1
            }
            Column(Modifier.selectableGroup(), verticalArrangement = Arrangement.spacedBy(4.dp)) {
                DodSection.entries.chunked(columns).forEach { group ->
                    Row(Modifier.fillMaxWidth(), horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                        group.forEach { tab ->
                            DodSegment(stringResource(tab.label), section == tab, Modifier.weight(1f)) {
                                onSelection(tab)
                            }
                        }
                    }
                }
            }
        }
    }
}

@Composable
private fun DodUnavailable(state: WorkspaceState, read: DodReadResult, loading: Boolean) {
    DodCard {
        val label = when {
            loading -> R.string.dod_status_loading
            !state.online -> R.string.dod_status_connect
            read is DodReadResult.Unsupported || state.dodLinkGeneration == null -> R.string.dod_status_unsupported
            else -> R.string.dod_status_unavailable
        }
        Text(stringResource(label), Modifier.semantics { heading() })
    }
}

@Composable
private fun DodSourceCard(snapshot: MobileDodSnapshot, node: String?, sensors: DodReportedSensors?) {
    DodCard {
        Text(stringResource(R.string.dod_status_node, dodValue(node)), style = MaterialTheme.typography.labelMedium,
            color = MaterialTheme.colorScheme.onSurfaceVariant)
        Text(
            stringResource(if (snapshot.source == "system") R.string.dod_status_verified else R.string.dod_status_unverified),
            Modifier.semantics { heading() },
            style = MaterialTheme.typography.titleLarge,
        )
        Text(stringResource(R.string.dod_status_snapshot, dodTime(snapshot.asOfUnix)), style = MaterialTheme.typography.bodyMedium)
        snapshot.healthWrittenUnix?.let {
            Text(stringResource(R.string.dod_status_health_time, dodTime(it)), style = MaterialTheme.typography.bodyMedium)
        }
        snapshot.ownerStatus?.let {
            Text(stringResource(R.string.dod_status_dispatcher, dodStatus(it)), style = MaterialTheme.typography.bodyMedium)
        }
        if (sensors != null) {
            val label = if (sensors.truncated) R.string.dod_health_bound_partial else R.string.dod_health_bound
            Text(stringResource(label, sensors.bound, sensors.reported - sensors.notPresent), style = MaterialTheme.typography.labelLarge)
        } else if (snapshot.health == "readable" && snapshot.healthStale == false) {
            Text(stringResource(R.string.dod_health_no_rows))
        }
        snapshot.inbox?.let {
            Text(
                stringResource(R.string.dod_status_questions, it.pendingTotal.toString(), it.queued.toString()),
                style = MaterialTheme.typography.labelLarge,
            )
        }
    }
}

@Composable
private fun DodSourceNotice(snapshot: MobileDodSnapshot) {
    val colors = MaterialTheme.colorScheme
    Surface(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp),
        shape = RoundedCornerShape(14.dp),
        color = colors.errorContainer,
        contentColor = colors.onErrorContainer,
    ) {
        Column(
            Modifier.padding(14.dp).semantics(mergeDescendants = true) { liveRegion = LiveRegionMode.Polite },
            verticalArrangement = Arrangement.spacedBy(4.dp),
        ) {
            when (snapshot.healthStale) {
                true -> Text(stringResource(R.string.dod_health_stale))
                null -> Text(stringResource(R.string.dod_health_age_unknown))
                false -> Unit
            }
            if (snapshot.inbox?.sourceCurrent == false) Text(stringResource(R.string.dod_health_dispatch_stale))
            if (snapshot.inbox?.coverageGap == true) Text(stringResource(R.string.dod_health_dispatch_gap))
        }
    }
}

private fun LazyListScope.overview(
    snapshot: MobileDodSnapshot, sensors: DodReportedSensors?, inboxCurrent: Boolean,
) {
    item {
        DodCard {
            Text(stringResource(if (snapshot.installed) R.string.dod_status_installed else R.string.dod_status_not_installed))
            Text(stringResource(R.string.dod_status_warden, dodStatus(snapshot.warden)))
            Text(stringResource(R.string.dod_status_health_export, dodStatus(snapshot.health)))
            val healthSchema = snapshot.healthSchemaVersion
            Text(
                when {
                    healthSchema == null -> stringResource(R.string.dod_health_schema_unknown)
                    snapshot.health == "readable" -> stringResource(R.string.dod_health_schema, healthSchema.toString())
                    else -> stringResource(R.string.dod_health_schema_unsupported, healthSchema.toString())
                },
            )
            if (sensors != null) {
                val label = if (sensors.truncated) R.string.dod_health_attention_partial else R.string.dod_health_attention
                Text(stringResource(label, sensors.attention))
            }
            val inventory = dodSensorInventory(
                snapshot.source, snapshot.health, snapshot.healthStale, snapshot.sensorsTruncated,
                snapshot.expectedSensors, snapshot.sensors,
            )
            if (inventory == null) Text(stringResource(R.string.dod_health_expected_unknown))
            else {
                Text(stringResource(R.string.dod_inventory_count, inventory.present, inventory.expected))
                for (id in inventory.missing) {
                    Text(stringResource(R.string.dod_inventory_missing, id), color = MaterialTheme.colorScheme.error)
                }
            }
        }
    }
    item {
        DodCard {
            Text(stringResource(R.string.dod_status_findings_export, dodStatus(snapshot.findingsState)))
            DodRecentFindings(snapshot)
        }
    }
    item {
        DodCard {
            val journal = snapshot.inbox?.journal
            val memberships = dodIncidentMemberships(journal)
            DodOpenIncidents(snapshot, inboxCurrent)
            if (memberships == null) {
                Text(stringResource(R.string.dod_health_journal_unavailable))
            } else {
                Text(stringResource(R.string.dod_health_journal_incidents, memberships.size))
                if (journal?.gap == true) {
                    Text(stringResource(R.string.dod_health_journal_gap), color = MaterialTheme.colorScheme.error)
                }
            }
        }
    }
    if (snapshot.probes == null) item { DodCard { Text(stringResource(R.string.dod_status_ipc_unknown)) } }
    snapshot.probes?.let { probes ->
        item { DodCard {
            DodHeading(stringResource(R.string.dod_status_ipc))
            Text(stringResource(R.string.dod_status_connected, dodValue(probes.connected)))
            Text(stringResource(R.string.dod_status_events, dodValue(probes.events), dodValue(probes.dropped)))
            Text(stringResource(R.string.dod_status_ipc_errors, dodValue(probes.rejected), dodValue(probes.decodeErrors)))
        } }
    }
}

@Composable
private fun DodOpenIncidents(snapshot: MobileDodSnapshot, inboxCurrent: Boolean) {
    val count = snapshot.openIncidentTotal(inboxCurrent)
    DodHeading(
        if (count == null) stringResource(R.string.dod_health_open_incidents_unknown)
        else stringResource(R.string.dod_health_open_incidents, count.toString()),
    )
}

@Composable
private fun DodRetainedFindings(snapshot: MobileDodSnapshot) {
    val total = snapshot.findingsRetainedTotal.takeIf {
        snapshot.source == "system" && snapshot.findingsState == "readable"
    }
    DodHeading(
        if (total == null) stringResource(R.string.dod_total_unknown)
        else stringResource(R.string.dod_total_retained, total.toString()),
    )
    val counts = snapshot.retainedSeverity()
    if (counts == null) {
        Text(stringResource(R.string.dod_health_retained_severity_unknown))
    } else {
        Text(stringResource(R.string.dod_health_severity_high, counts.critical.toString(), counts.high.toString()))
        Text(stringResource(
            R.string.dod_health_severity_rest, counts.medium.toString(), counts.low.toString(), counts.info.toString(),
        ))
        Text(stringResource(R.string.dod_health_severity_other, counts.other.toString()))
    }
}

@Composable
private fun DodRecentFindings(snapshot: MobileDodSnapshot) {
    DodRetainedFindings(snapshot)
    val page = dodFindingSummary(
        snapshot.source, snapshot.findingsState, snapshot.findingsComplete, snapshot.verifiedEmpty,
        snapshot.findings.map { it.severity },
    )
    when (page.scope) {
        DodFindingPageScope.Unavailable -> Text(stringResource(R.string.dod_health_findings_unavailable))
        DodFindingPageScope.VerifiedEmpty -> Text(stringResource(R.string.dod_health_findings_empty))
        DodFindingPageScope.Recent, DodFindingPageScope.Partial -> {
            val label = if (page.scope == DodFindingPageScope.Partial) {
                R.string.dod_health_findings_partial
            } else {
                R.string.dod_health_findings_page
            }
            DodHeading(stringResource(label, page.size))
            if (page.size > 0) {
                Text(stringResource(
                    R.string.dod_health_severity_high, page["critical"].toString(), page["high"].toString(),
                ))
                Text(stringResource(
                    R.string.dod_health_severity_rest, page["medium"].toString(),
                    page["low"].toString(), page["info"].toString(),
                ))
                if (page["other"] > 0) {
                    Text(stringResource(R.string.dod_health_severity_other, page["other"].toString()))
                }
            }
        }
    }
}

@Composable
internal fun dodValue(value: Any?): String = value?.toString() ?: stringResource(R.string.dod_status_unknown)

/** Plan order. A family without its own label follows, and a sensor without a reported family comes last. */
private val dodSensorGroupOrder = listOf(
    R.string.dod_detail_family_cpu, R.string.dod_detail_family_memory, R.string.dod_detail_family_thermal,
    R.string.dod_detail_family_gpu, R.string.dod_detail_family_block_io, R.string.dod_detail_family_process_cgroup,
    R.string.dod_detail_family_network, R.string.dod_detail_family_integrity, R.string.dod_detail_family_container,
    R.string.dod_detail_family_advisory, R.string.dod_detail_family_probe, R.string.dod_detail_family_sandbox,
    R.string.dod_health_family_other, R.string.dod_health_family_unknown,
)

/** The host sends "unknown" for a family code it does not know. No family at all means nobody reported one. */
internal fun dodSensorGroupLabel(family: String?): Int = when (family) {
    null -> R.string.dod_health_family_unknown
    "unknown" -> R.string.dod_health_family_other
    else -> dodSensorFamilyLabel(family) ?: R.string.dod_health_family_other
}

internal fun dodSensorGroups(sensors: List<MobileDodSensor>): List<Pair<Int, List<MobileDodSensor>>> =
    sensors.groupBy { dodSensorGroupLabel(it.detail?.family) }.toList()
        .sortedBy { (label, _) -> dodSensorGroupOrder.indexOf(label) }

private fun LazyListScope.sensors(
    snapshot: MobileDodSnapshot, focus: DodCoverageTarget?, onFindings: (String) -> Unit,
) {
    val selected = focus as? DodCoverageTarget.Sensor
    val active = snapshot.sensors.singleOrNull { it == selected?.row }
    if (active != null) item(key = active.id) {
        DodSensorCard(active, snapshot.healthStale, snapshot.source == "system", onFindings)
    } else if (selected != null && selected.row == null) item {
        DodCard { Text(stringResource(R.string.dod_inventory_missing, selected.id), color = MaterialTheme.colorScheme.error) }
    }
    if (focus is DodCoverageTarget.Drops) snapshot.probes?.let { probes ->
        item { DodCard {
            DodHeading(stringResource(R.string.dod_status_ipc))
            Text(stringResource(R.string.dod_status_events, dodValue(probes.events), dodValue(probes.dropped)))
        } }
    }
    item { DodCard {
        DodHeading(stringResource(R.string.dod_status_coverage))
        val coverage = snapshot.coverage.takeIf { snapshot.healthStale == false }
        Text(stringResource(R.string.dod_status_filesystem, dodStatus(coverage?.filesystem)))
        Text(stringResource(R.string.dod_status_advisory, dodStatus(coverage?.advisoryDb)))
        Text(stringResource(R.string.dod_status_docker, dodStatus(coverage?.dockerCgroupfs)))
        Text(stringResource(R.string.dod_status_listener, dodStatus(coverage?.ipcListener)))
        Text(stringResource(R.string.dod_status_sandbox, dodStatus(coverage?.landlock)))
        if (coverage?.requestedAbi != null || coverage?.effectiveAbi != null) {
            Text(stringResource(
                R.string.dod_status_abi, dodValue(coverage.requestedAbi), dodValue(coverage.effectiveAbi),
            ))
        }
    } }
    if (snapshot.sensorsTruncated) item { DodCard { Text(stringResource(R.string.dod_status_sensor_limit)) } }
    if (snapshot.sensors.isEmpty()) item { DodCard { Text(stringResource(R.string.dod_status_no_sensors, dodStatus(snapshot.health))) } }
    val inventory = dodSensorInventory(
        snapshot.source, snapshot.health, snapshot.healthStale, snapshot.sensorsTruncated,
        snapshot.expectedSensors, snapshot.sensors,
    )
    // The focused missing sensor already has its own card above.
    val missing = inventory?.missing.orEmpty().filterNot { selected?.row == null && it == selected?.id }
    if (inventory == null) item { DodCard { Text(stringResource(R.string.dod_health_expected_unknown)) } }
    else if (missing.isNotEmpty()) item { DodCard {
        missing.forEach { Text(stringResource(R.string.dod_inventory_missing, it), color = MaterialTheme.colorScheme.error) }
    } }
    dodSensorGroups(snapshot.sensors.filterNot { it == active }).forEach { (label, rows) ->
        item { Box(Modifier.padding(horizontal = 16.dp)) { DodHeading(stringResource(label)) } }
        items(rows, key = { it.id }) { sensor ->
            DodSensorCard(sensor, snapshot.healthStale, snapshot.source == "system", onFindings)
        }
    }
}

private fun LazyListScope.findings(
    snapshot: MobileDodSnapshot, replaySupported: Boolean, history: Boolean, after: MobileDodCursor?,
    sensor: String?, focused: MobileDodCursor?, requestedAt: Long, onClearFilter: () -> Unit,
    filter: DodFindingFilter, onFilter: (DodFindingFilter) -> Unit, label: (Int) -> String,
    onPage: (Boolean, MobileDodCursor?) -> Unit,
) {
    val feed = snapshot.feed.takeIf { history }
    val rows = if (history) feed?.rows.orEmpty() else snapshot.findings
    val visible = dodVisibleFindings(rows, sensor, filter, label).sortedByDescending {
        focused != null && it.instance == focused.instance && it.sequence == focused.sequence
    }
    if (sensor != null) item { DodCard {
        Text(stringResource(R.string.dod_sensor_filter, sensor, rows.count { it.sensor == sensor }))
        TextButton(onClick = onClearFilter) { Text(stringResource(R.string.dod_sensor_all)) }
    } }
    val next = feed?.let {
        dodHistoryContinuation(after?.historyCursor(), it.next?.historyCursor(), it.more, it.rows.size)
    }
    item {
        DodCard {
            if (history) {
                Text(
                    if (feed == null) stringResource(R.string.dod_status_history)
                    else stringResource(R.string.dod_status_history_page, rows.size),
                )
                if (feed == null) Text(stringResource(R.string.dod_status_history_unavailable))
                if (feed?.gap == true) Text(stringResource(R.string.dod_status_history_gap), color = MaterialTheme.colorScheme.error)
                if (feed?.more == false) Text(stringResource(R.string.dod_status_history_end))
                if (feed?.more == true && next == null) Text(stringResource(R.string.dod_status_history_restart))
                TextButton(onClick = { onPage(false, null) }) { Text(stringResource(R.string.dod_status_recent_findings)) }
                if (after != null) TextButton(onClick = { onPage(true, null) }) { Text(stringResource(R.string.dod_status_history_first)) }
                if (next != null) TextButton(onClick = { onPage(true, MobileDodCursor(next.instance, next.sequence)) }) {
                    Text(stringResource(R.string.dod_status_history_next))
                }
            } else {
                DodRecentFindings(snapshot)
                if (replaySupported && snapshot.source == "system") {
                    TextButton(onClick = { onPage(true, null) }) { Text(stringResource(R.string.dod_status_history_browse)) }
                }
            }
            if (rows.isEmpty() && feed != null) Text(stringResource(R.string.dod_status_history_empty, dodStatus(snapshot.findingsState)))
        }
    }
    if (rows.isNotEmpty() || filter.active) item(key = "dod-findings-search") {
        DodCard {
            DodInboxSearch(
                filter.search, { onFilter(filter.copy(search = it.take(160))) },
                DodSeverityFilter.entries, filter.severity, { onFilter(filter.copy(severity = it)) },
            ) { it.label }
            val feedback = Modifier.semantics { liveRegion = LiveRegionMode.Polite }
            if (rows.isNotEmpty() && visible.isEmpty()) {
                Text(stringResource(R.string.dod_findings_filter_hides, rows.size), feedback)
            } else if (rows.isNotEmpty() && filter.active) {
                Text(stringResource(R.string.dod_findings_filter_shown, visible.size, rows.size), feedback)
            }
            if (filter.active) TextButton(onClick = { onFilter(DodFindingFilter()) }) {
                Text(stringResource(R.string.dod_findings_filter_reset))
            }
        }
    }
    items(visible) { DodFindingCard(it, snapshot.asOfUnix, requestedAt) }
}

private fun MobileDodCursor.historyCursor() = DodHistoryCursor(instance, sequence)

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun DodJournalPaging(inbox: MobileDodInbox, onPage: (MobileDodJournalCursor?) -> Unit) {
    val journal = inbox.journal ?: return
    val start = journal.headSequence - journal.retainedTotal.toULong()
    Text(stringResource(R.string.dod_status_routing_events, journal.rows.size, journal.retainedTotal.toString()))
    if (journal.gap) Text(stringResource(R.string.dod_health_journal_gap), color = MaterialTheme.colorScheme.error)
    FlowRow {
        TextButton(onClick = { onPage(null) }) { Text(stringResource(R.string.dod_status_recent)) }
        TextButton(enabled = journal.retainedTotal > 0u,
            onClick = { onPage(MobileDodJournalCursor(inbox.ownerEpoch, start)) }) { Text(stringResource(R.string.dod_status_oldest)) }
        if (journal.more) TextButton(
            onClick = { onPage(MobileDodJournalCursor(inbox.ownerEpoch, journal.nextSequence)) },
        ) { Text(stringResource(R.string.dod_status_next)) }
    }
}

private fun LazyListScope.incidents(
    snapshot: MobileDodSnapshot, audit: DodDefenseAuditView, inboxCurrent: Boolean,
    onPage: (MobileDodJournalCursor?) -> Unit,
) {
    val inbox = snapshot.inbox
    val journal = inbox?.journal
    val groups = dodIncidentMemberships(journal).orEmpty()
    item { DodCard {
        DodOpenIncidents(snapshot, inboxCurrent)
        DodRetainedFindings(snapshot)
    } }
    item { DodCard {
        val membershipLabel = if (journal == null) {
            stringResource(R.string.dod_health_journal_unavailable)
        } else {
            stringResource(R.string.dod_health_journal_incidents, groups.size)
        }
        DodHeading(membershipLabel)
        if (inbox != null) DodJournalPaging(inbox, onPage)
    } }
    items(groups.entries.toList().asReversed(), key = { "incident:" + it.key }) { (id, rows) ->
        DodCard {
            DodHeading(stringResource(R.string.dod_status_incident, id.toString()))
            rows.mapNotNull { it.findingId }.distinct().forEach { Text(stringResource(R.string.dod_status_finding, it)) }
            Text(stringResource(R.string.dod_status_membership, dodTime(rows.last().atUnix)))
            var expanded by remember(inbox?.ownerEpoch, id) { mutableStateOf(false) }
            TextButton(onClick = { expanded = !expanded }) {
                Text(stringResource(if (expanded) R.string.dod_timeline_hide else R.string.dod_timeline_show))
            }
            if (expanded) {
                Text(stringResource(R.string.dod_timeline_partial), style = MaterialTheme.typography.bodySmall)
                dodIncidentTimeline(snapshot, id, audit.history).forEach { event ->
                    Text(dodTime(event.at), style = MaterialTheme.typography.labelSmall)
                    when (event) {
                        is DodTimelineEntry.Dispatch -> {
                            Text(dodStatus(event.row.kind))
                            event.row.findingId?.let { Text(stringResource(R.string.dod_status_finding, it)) }
                            event.row.jobId?.let { Text(stringResource(R.string.dod_status_job, it.toString())) }
                            event.row.detail?.let { Text(it) }
                        }
                        is DodTimelineEntry.Observation -> {
                            Text(stringResource(R.string.dod_status_producer_severity, dodStatus(event.row.severity)))
                            Text(event.row.rule)
                            Text(event.row.summary)
                        }
                        is DodTimelineEntry.Assessment -> {
                            Text(stringResource(R.string.dod_status_classification, dodStatus(event.row.classification)))
                            Text(stringResource(R.string.dod_status_model_severity, dodStatus(event.row.severity)))
                            Text(event.row.rationale)
                        }
                        is DodTimelineEntry.Answer -> DodReceiptCard(event.row)
                        is DodTimelineEntry.Enforcement -> DodDefenseAuditRow(event.row)
                    }
                }
            }
        }
    }
}

private fun LazyListScope.decisions(
    snapshot: MobileDodSnapshot, audit: DodDefenseAuditView,
    verdictBefore: MobileDodVerdictCursor?, onVerdictPage: (MobileDodVerdictCursor?) -> Unit,
    focused: MobileDodDefenseAuditRow?, dispatch: MobileDodDispatchEvent?, onPage: (MobileDodJournalCursor?) -> Unit,
) {
    val active = audit.history?.rows?.singleOrNull { it == focused }
    if (active != null) item { DodDefenseAuditRow(active) }
    val event = snapshot.inbox?.journal?.rows?.singleOrNull { it == dispatch }
    if (event != null) item(key = "dispatch:" + event.sequence) { DodDispatchCard(event) }
    item { DodCard {
        Text(stringResource(R.string.dod_status_warden, dodStatus(snapshot.warden)))
        Text(stringResource(R.string.dod_status_annotation))
    } }
    val inbox = snapshot.inbox
    inbox?.recentAnswers?.takeIf { it.isNotEmpty() }?.let { receipts ->
        item { DodCard { DodHeading(stringResource(R.string.dod_status_recent_answers)) } }
        items(receipts) { DodReceiptCard(it) }
    }
    inbox?.journal?.let { journal ->
        item { DodCard {
            DodHeading(stringResource(R.string.dod_status_dispatch_history))
            DodJournalPaging(inbox, onPage)
        } }
        items(journal.rows.asReversed().filterNot { it == event }, key = { "dispatch:" + it.sequence }) { DodDispatchCard(it) }
    }
    inbox?.takeIf { it.terminalCommitted != null || it.terminal.isNotEmpty() }?.let { page ->
        item { DodCard {
            DodHeading(stringResource(R.string.dod_status_triage_outcomes))
            page.terminalCommitted?.let { Text(stringResource(R.string.dod_status_committed, it.sequence.toString())) }
        } }
        items(page.terminal.asReversed(), key = { "terminal:${it.position.instance}:${it.position.sequence}" }) {
            DodTerminalCard(it)
        }
    }
    item { DodDefenseAuditSummary(audit.state, audit.history) }
    items(audit.history?.rows.orEmpty().filter { it != active }) { row -> DodDefenseAuditRow(row) }
    verdicts(snapshot, verdictBefore, onVerdictPage)
}

@Composable
private fun DodTerminalCard(row: MobileDodTerminalRow) {
    DodCard {
        DodHeading(dodStatus(row.state))
        Text(stringResource(R.string.dod_status_finding, row.findingId))
        row.recordDigest?.let { Text(stringResource(R.string.dod_status_record, it)) }
        row.representative?.let { Text(stringResource(R.string.dod_status_representative_finding, it)) }
        row.verdictSequence?.let {
            val label = if (row.representative != null) {
                R.string.dod_status_representative_verdict
            } else R.string.dod_status_model_verdict
            Text(stringResource(label, it.toString()))
        }
        row.verdictDigest?.let { Text(stringResource(R.string.dod_status_verdict_digest, it), style = MaterialTheme.typography.bodySmall) }
    }
}

private fun LazyListScope.verdicts(
    snapshot: MobileDodSnapshot, before: MobileDodVerdictCursor?, onPage: (MobileDodVerdictCursor?) -> Unit,
) {
    val page = snapshot.verdicts
    if (page == null) {
        item { DodCard { Text(stringResource(R.string.dod_status_verdict_history_missing)) } }
        return
    }
    if (page.state != "readable") {
        item { DodCard { Text(stringResource(R.string.dod_status_verdict_chain_missing)) } }
        return
    }
    item { DodCard {
        Text(stringResource(R.string.dod_status_verdict_count, page.rows.size, dodValue(page.retainedTotal)))
        if (page.cursorLost) Text(stringResource(R.string.dod_status_verdict_restart))
        if (before != null) TextButton(onClick = { onPage(null) }) { Text(stringResource(R.string.dod_status_recent_verdicts)) }
        page.nextBefore?.let { next ->
            TextButton(onClick = { onPage(next) }) { Text(stringResource(R.string.dod_status_older_verdicts)) }
        }
    } }
    if (page.rows.isEmpty() && !page.cursorLost) item { DodCard { Text(stringResource(R.string.dod_status_no_verdicts)) } }
    items(page.rows.asReversed(), key = { it.sequence.toString() }) { verdict ->
        var expanded by remember(verdict.verdictDigest) { mutableStateOf(false) }
        DodCard {
            DodHeading(stringResource(R.string.dod_status_classification, dodStatus(verdict.classification)))
            Text(stringResource(R.string.dod_status_model_severity, dodStatus(verdict.severity)))
            Text(stringResource(R.string.dod_status_finding, verdict.findingId))
            verdict.suggestedResponse?.let { Text(stringResource(R.string.dod_status_suggestion, dodStatus(it))) }
            Text(dodTime(verdict.createdUnix))
            TextButton(onClick = { expanded = !expanded }) {
                val label = if (expanded) R.string.dod_status_hide_rationale else R.string.dod_status_show_rationale
                DodFindingAction(label, verdict.findingId)
            }
            if (expanded) {
                Text(verdict.model ?: stringResource(R.string.dod_status_model_unknown))
                Text(verdict.rationale)
                Text(stringResource(R.string.dod_status_record, verdict.recordDigest), style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

private fun LazyListScope.operatorInbox(
    inbox: MobileDodInbox?, pagingSupported: Boolean, answerSupported: Boolean, answer: DodAnswerStatus,
    confirmationError: String?, receiptRequested: String?, receiptNotice: Int?, ready: Boolean, after: MobileDodQuestionCursor?,
    onPage: (MobileDodQuestionCursor?) -> Unit, focused: MobileDodTicket?, search: String, onSearch: (String) -> Unit,
    filter: DodInboxFilter, onFilter: (DodInboxFilter) -> Unit, onCheck: (String) -> Unit,
    label: (Int) -> String, onAnswer: (MobileDodQuestion, MobileDodAnswer) -> Unit,
) {
    val terms = dodSearchTerms(search)
    fun matches(kind: DodInboxFilter, vararg fields: String?): Boolean =
        (filter == DodInboxFilter.All || filter == kind) && dodTermsMatch(terms, *fields)

    val unresolved = answer.unresolved.filter {
        matches(DodInboxFilter.Unconfirmed, it.requestId, it.ticket.findingId, it.ticket.recordDigest)
    }
    val questions = inbox?.questions.orEmpty().filter {
        matches(DodInboxFilter.Open, it.ticket.findingId, it.ticket.recordDigest, it.severity,
            dodStatusLabel(it.severity)?.let(label), it.sensor, it.uid?.toString(), it.cgroupKid?.toString())
    }.sortedByDescending { it.ticket == focused }
    val receipts = inbox?.recentAnswers.orEmpty().filter {
        matches(DodInboxFilter.Answered, it.request.requestId, it.request.ticket.findingId, it.request.ticket.recordDigest,
            label(dodAnswerLabel(it.request.answer)), label(receiptDescription(it)))
    }
    item { DodCard {
        DodHeading(stringResource(R.string.dod_status_operator_inbox))
        if (inbox == null) Text(stringResource(R.string.dod_status_inbox_missing)) else {
            Text(stringResource(
                R.string.dod_status_inbox_counts,
                inbox.pendingTotal.toString(), inbox.queued.toString(), inbox.inFlight.toString(),
            ))
            DodInboxSearch(search, onSearch, DodInboxFilter.entries, filter, onFilter) { it.label }
            if (!inbox.sourceCurrent) Text(stringResource(R.string.dod_status_source_stale), color = MaterialTheme.colorScheme.error)
            if (inbox.skippedUnattributed > 0uL) Text(stringResource(R.string.dod_status_skipped, inbox.skippedUnattributed.toString()))
            if (inbox.questionGap) Text(stringResource(R.string.dod_status_questions_gap))
            if (after != null) TextButton(onClick = { onPage(null) }) { Text(stringResource(R.string.dod_status_first_page)) }
            val next = inbox.questionNext
            if (next != null) TextButton(onClick = { onPage(next) }) { Text(stringResource(R.string.dod_status_next_page)) }
            if (!pagingSupported && inbox.questions.size.toUInt() < inbox.pendingTotal) {
                Text(stringResource(R.string.dod_status_partial_questions))
            }
        }
        if (!answerSupported) Text(stringResource(R.string.dod_status_read_only))
        val feedback = Modifier.semantics { liveRegion = LiveRegionMode.Polite }
        confirmationError?.let { Text(it, feedback) }
        answer.messageRes?.let { Text(stringResource(it), feedback) }
        answer.receipt?.let { Text(stringResource(receiptDescription(it)), feedback) }
        if (answer.sending) Text(stringResource(R.string.dod_status_saving), feedback)
    } }
    if (inbox != null && unresolved.isEmpty() && questions.isEmpty() && receipts.isEmpty() &&
        (terms.isNotEmpty() || filter != DodInboxFilter.All)
    ) item { DodCard { Text(stringResource(R.string.dod_inbox_no_matches)) } }

    items(unresolved, key = { "unresolved:" + it.requestId }) { pending ->
        DodCard {
            Text(stringResource(R.string.dod_status_unconfirmed))
            Text(stringResource(R.string.dod_status_request, pending.requestId), style = MaterialTheme.typography.bodySmall)
            if (receiptRequested == pending.requestId && receiptNotice != null) {
                Text(stringResource(receiptNotice), Modifier.semantics { liveRegion = LiveRegionMode.Polite })
            }
            if (answer.checking == pending) Text(stringResource(R.string.dod_status_loading))
            TextButton(onClick = { onCheck(pending.requestId) }, enabled = !answer.sending && answer.checking == null) {
                val description = stringResource(R.string.dod_status_action_request, pending.requestId)
                Text(
                    stringResource(R.string.dod_status_check_receipt),
                    Modifier.clearAndSetSemantics { contentDescription = description },
                )
            }
        }
    }
    if (inbox == null) return
    val canAnswer = ready && answerSupported && inbox.sourceCurrent
    items(questions, key = { "question:" + it.ticket.ownerEpoch + ":" + it.ticket.revision }) { question ->
        DodQuestionCard(question, canAnswer && answer.mayAnswer(question.ticket)) { choice ->
            onAnswer(question, choice)
        }
    }

    if (receipts.isNotEmpty()) item { DodCard { DodHeading(stringResource(R.string.dod_status_recent_receipts)) } }
    items(receipts, key = { "receipt:" + it.request.requestId }) { DodReceiptCard(it) }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun <T> DodInboxSearch(
    search: String, onSearch: (String) -> Unit, options: List<T>, selected: T, onSelect: (T) -> Unit, label: (T) -> Int,
) {
    OutlinedTextField(
        value = search, onValueChange = onSearch, modifier = Modifier.fillMaxWidth(),
        label = { Text(stringResource(R.string.dod_inbox_search_page)) }, singleLine = true,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false),
    )
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        options.forEach { option ->
            FilterChip(selected = selected == option, onClick = { onSelect(option) }, label = { Text(stringResource(label(option))) })
        }
    }
}

@Composable
private fun DodHeading(text: String) {
    Text(text, Modifier.semantics { heading() }, style = MaterialTheme.typography.titleMedium)
}

@Composable
internal fun DodFindingAction(label: Int, findingId: String) {
    val text = stringResource(label)
    val description = stringResource(R.string.dod_status_action_finding, text, findingId)
    Text(text, Modifier.clearAndSetSemantics { contentDescription = description })
}

@Composable
internal fun DodCard(content: @Composable () -> Unit) {
    Surface(
        Modifier.fillMaxWidth().padding(horizontal = 12.dp),
        shape = RoundedCornerShape(16.dp),
        color = MaterialTheme.colorScheme.surfaceContainer,
    ) {
        Column(Modifier.padding(14.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) { content() }
    }
}

internal data class DodDefenseAuditView(
    val state: MobileDodDefenseAuditState,
    val history: MobileDodDefenseAudit? = null,
    val expiresInMillis: Long = 0L,
)

// The 30-second window in MobileDodSnapshot starts at publication. Count
// elapsed time on the phone without comparing the two devices' wall clocks.
internal fun dodDefenseAuditView(
    state: MobileDodDefenseAuditState,
    audit: MobileDodDefenseAudit?,
    asOfUnix: Long,
    elapsedMillis: Long,
): DodDefenseAuditView {
    if (state != MobileDodDefenseAuditState.VERIFIED) return DodDefenseAuditView(state)
    if (audit == null || audit.writtenUnix !in 0L..asOfUnix || elapsedMillis < 0L) {
        return DodDefenseAuditView(MobileDodDefenseAuditState.INVALID)
    }
    val ageSeconds = asOfUnix - audit.writtenUnix
    if (ageSeconds > 30L || elapsedMillis > (30L - ageSeconds) * 1_000L) {
        return DodDefenseAuditView(MobileDodDefenseAuditState.STALE)
    }
    // The Rust projection accepts a sample exactly at the boundary.
    return DodDefenseAuditView(state, audit, (30L - ageSeconds) * 1_000L - elapsedMillis + 1L)
}

@Composable
private fun rememberDefenseAudit(snapshot: MobileDodSnapshot, requestedAt: Long): DodDefenseAuditView {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    fun current() = dodDefenseAuditView(
        snapshot.defenseAuditState, snapshot.defenseAudit, snapshot.asOfUnix,
        android.os.SystemClock.elapsedRealtime() - requestedAt,
    )
    var view by remember(snapshot, requestedAt) { mutableStateOf(current()) }
    LaunchedEffect(snapshot, requestedAt, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            // A busy read keeps the last snapshot. Recheck on resume and
            // expire it even when the next successful read never arrives.
            val fresh = current()
            view = fresh
            if (fresh.expiresInMillis > 0L) {
                try {
                    delay(fresh.expiresInMillis)
                } finally {
                    // On pause, hide rows until resume has rechecked their age.
                    view = DodDefenseAuditView(MobileDodDefenseAuditState.STALE)
                }
            }
        }
    }
    return view
}

@Composable
private fun DodDefenseAuditSummary(state: MobileDodDefenseAuditState, verified: MobileDodDefenseAudit?) {
    DodCard {
        DodHeading(stringResource(R.string.dod_defense_audit))
        val label = when (state) {
            MobileDodDefenseAuditState.MISSING -> R.string.dod_defense_missing
            MobileDodDefenseAuditState.INVALID -> R.string.dod_defense_invalid
            MobileDodDefenseAuditState.STALE -> R.string.dod_defense_stale
            MobileDodDefenseAuditState.VERIFIED -> R.string.dod_defense_verified
        }
        Text(stringResource(label))
        verified?.let { audit ->
            Text(stringResource(R.string.dod_defense_written, dodTime(audit.writtenUnix)))
            if (audit.truncated) Text(stringResource(R.string.dod_defense_truncated))
            if (audit.rows.isEmpty()) Text(stringResource(R.string.dod_defense_empty))
        }
    }
}

@Composable
private fun DodDefenseAuditRow(row: MobileDodDefenseAuditRow) {
    DodCard {
        val action = when (row.action) {
            MobileDodDefenseAction.FREEZE -> R.string.dod_defense_freeze
            MobileDodDefenseAction.THAW -> R.string.dod_defense_thaw
            MobileDodDefenseAction.ISOLATE_NETWORK -> R.string.dod_defense_isolate
            MobileDodDefenseAction.LIFT_ISOLATION -> R.string.dod_defense_lift
            MobileDodDefenseAction.KILL_PROCESS_TREE -> R.string.dod_defense_kill
        }
        Text(stringResource(R.string.dod_defense_action_time, stringResource(action), dodTime(row.issuedUnix)))
        Text(stringResource(row.outcome.label))
        Text(stringResource(R.string.dod_defense_record, row.recordDigest), style = MaterialTheme.typography.bodySmall)
    }
}

private val MobileDodDefenseOutcome.label: Int get() = when (this) {
    MobileDodDefenseOutcome.DENIED -> R.string.dod_defense_denied
    MobileDodDefenseOutcome.OBSERVED_FROZEN -> R.string.dod_defense_observed_frozen
    MobileDodDefenseOutcome.OBSERVED_THAWED -> R.string.dod_defense_observed_thawed
    MobileDodDefenseOutcome.RECORDED_EXECUTION -> R.string.dod_defense_recorded_execution
    MobileDodDefenseOutcome.RECORDED_FAILURE -> R.string.dod_defense_recorded_failure
    MobileDodDefenseOutcome.NO_EFFECT -> R.string.dod_defense_no_effect
    MobileDodDefenseOutcome.UNRESOLVED -> R.string.dod_defense_unresolved
    MobileDodDefenseOutcome.RETIRED_UNRESOLVED -> R.string.dod_defense_retired_unresolved
    MobileDodDefenseOutcome.OBSERVED_ISOLATED -> R.string.dod_defense_observed_isolated
    MobileDodDefenseOutcome.OBSERVED_ISOLATION_LIFTED -> R.string.dod_defense_observed_isolation_lifted
    MobileDodDefenseOutcome.OBSERVED_PROCESSES_GONE -> R.string.dod_defense_observed_processes_gone
}

@Composable
private fun DodSensorCard(sensor: MobileDodSensor, stale: Boolean?, verified: Boolean, onFindings: (String) -> Unit) {
    if (sensor.state == "not_present") {
        val name = dodSensorFamilyLabel(sensor.detail?.family)?.let { stringResource(it) } ?: sensor.id
        val text = if (sensor.reason == "virtual_machine") R.string.dod_sensor_not_present_virtual else R.string.dod_sensor_not_present
        DodCard {
            Text(stringResource(text, name), color = MaterialTheme.colorScheme.onSurfaceVariant)
            if (stale != false) {
                Text(
                    stringResource(if (stale == true) R.string.dod_health_stale else R.string.dod_health_age_unknown),
                    style = MaterialTheme.typography.bodySmall,
                )
            }
        }
        return
    }
    DodCard {
        DodHeading(sensor.id)
        val state = when (stale) {
            true -> stringResource(R.string.dod_health_stale)
            null -> stringResource(R.string.dod_health_age_unknown)
            false -> null
        }
        val status = dodStatus(sensor.state)
        Text(if (state == null) status else stringResource(R.string.dod_status_sensor_age, status, state),
            color = if (stale != false || sensor.state != "bound") MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface)
        Text(stringResource(R.string.dod_status_readings, dodValue(sensor.readings), dodValue(sensor.errors)))
        Text(stringResource(R.string.dod_status_last_reading, dodTime(sensor.lastOkUnix)))
        sensor.reason?.let { Text(it) }
        DodSensorDetail(sensor)
        if (verified) TextButton(onClick = { onFindings(sensor.id) }) {
            Text(stringResource(R.string.dod_sensor_findings, sensor.id))
        }
    }
}

@Composable
private fun DodFindingCard(finding: MobileDodFinding, asOf: Long, requestedAt: Long) {
    DodCard {
        Text(
            stringResource(R.string.dod_status_producer_severity, dodStatus(finding.severity)),
            color = if (finding.severity in setOf("high", "critical")) {
                MaterialTheme.colorScheme.error
            } else MaterialTheme.colorScheme.onSurface,
        )
        DodHeading(finding.rule)
        Text(finding.summary)
        Text(stringResource(R.string.dod_status_basis, dodStatus(finding.basis)), style = MaterialTheme.typography.bodySmall)
        finding.sensor?.let { Text(stringResource(R.string.dod_status_sensor, it), style = MaterialTheme.typography.bodySmall) }
        finding.recordDigest?.let { Text(stringResource(R.string.dod_status_producer_digest, it), style = MaterialTheme.typography.bodySmall) }
        if (finding.scopeObfuscated) Text(stringResource(R.string.dod_status_withheld), style = MaterialTheme.typography.bodySmall)
        Text(dodTime(finding.observedUnix), style = MaterialTheme.typography.bodySmall)
        DodFindingAttribution(finding)
        DodLiveContainment(finding.containment, asOf, requestedAt)
    }
}

internal fun dodInstant(unix: Long?): String? =
    unix?.let { runCatching { java.time.Instant.ofEpochSecond(it).toString() }.getOrNull() }

@Composable
internal fun dodTime(unix: Long?): String = dodValue(dodInstant(unix))

internal fun dodAnswerLabel(answer: MobileDodAnswer): Int = when (answer) {
    MobileDodAnswer.ALLOW_CURRENT -> R.string.dod_answer_allow
    MobileDodAnswer.TREAT_AS_LOW -> R.string.dod_answer_low
    MobileDodAnswer.TREAT_NORMALLY -> R.string.dod_answer_normal
}

internal fun dodAnswerConfirmationTitle(answer: MobileDodAnswer): Int = when (answer) {
    MobileDodAnswer.ALLOW_CURRENT, MobileDodAnswer.TREAT_AS_LOW -> R.string.dod_answer_confirm_skip
    MobileDodAnswer.TREAT_NORMALLY -> R.string.dod_answer_confirm_normal
}

private fun receiptDescription(receipt: MobileDodAnswerReceipt): Int = when (receipt.disposition) {
    MobileDodDisposition.SKIPPED_CURRENT_TRIAGE -> R.string.dod_status_receipt_skipped
    MobileDodDisposition.TRIAGE_QUEUED -> R.string.dod_status_receipt_queued
    MobileDodDisposition.TRIAGE_NOT_QUEUED -> R.string.dod_status_receipt_not_queued
}

@Composable
private fun DodQuestionCard(question: MobileDodQuestion, enabled: Boolean, onAnswer: (MobileDodAnswer) -> Unit) {
    DodCard {
        DodHeading(stringResource(R.string.dod_status_question, dodStatus(question.severity)))
        Text(stringResource(R.string.dod_status_sensor_uid, question.sensor, dodValue(question.uid)))
        Text(stringResource(R.string.dod_status_cgroup, dodValue(question.cgroupKid)))
        Text(stringResource(R.string.dod_status_finding, question.ticket.findingId))
        Text(stringResource(R.string.dod_status_record, question.ticket.recordDigest), style = MaterialTheme.typography.bodySmall)
        Text(
            stringResource(R.string.dod_status_asked, dodTime(question.askedUnix), dodTime(question.expiresUnix)),
            style = MaterialTheme.typography.bodySmall,
        )
        Text(
            stringResource(
                R.string.dod_answer_skip_effect,
                stringResource(dodAnswerLabel(MobileDodAnswer.ALLOW_CURRENT)),
                stringResource(dodAnswerLabel(MobileDodAnswer.TREAT_AS_LOW)),
            ),
            style = MaterialTheme.typography.bodyMedium,
        )
        MobileDodAnswer.entries.forEach { answer ->
            TextButton(onClick = { onAnswer(answer) }, enabled = enabled) {
                DodFindingAction(dodAnswerLabel(answer), question.ticket.findingId)
            }
        }
    }
}

@Composable
private fun DodReceiptCard(receipt: MobileDodAnswerReceipt) {
    DodCard {
        DodHeading(stringResource(receiptDescription(receipt)))
        Text(stringResource(dodAnswerLabel(receipt.request.answer)))
        Text(stringResource(R.string.dod_status_finding, receipt.request.ticket.findingId), style = MaterialTheme.typography.bodySmall)
        Text(dodTime(receipt.acceptedUnix), style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun DodDispatchCard(row: MobileDodDispatchEvent) {
    DodCard {
        DodHeading(dodStatus(row.kind))
        row.detail?.let { Text(it) }
        row.severity?.let { Text(stringResource(R.string.dod_status_severity, dodStatus(it))) }
        row.findingId?.let { Text(stringResource(R.string.dod_status_finding, it)) }
        row.jobId?.let { Text(stringResource(R.string.dod_status_job, it.toString())) }
        row.relatedJobId?.let { Text(stringResource(R.string.dod_status_merged_into, it.toString())) }
        row.incidentId?.let { Text(stringResource(R.string.dod_status_incident, it.toString())) }
        Text(dodTime(row.atUnix), style = MaterialTheme.typography.bodySmall)
    }
}

// Display only. Keep the original protocol values for matching, paging and authorization.
// Future values from the server stay visible even when the app has no translation yet.
@Composable
internal fun dodStatus(value: String?): String =
    dodStatusLabel(value)?.let { stringResource(it) } ?: dodValue(value)

private fun dodStatusLabel(value: String?): Int? = when (value) {
    "unknown" -> R.string.dod_status_unknown
    "enabled" -> R.string.dod_status_enabled
    "disabled" -> R.string.dod_status_disabled
    "readable" -> R.string.dod_status_readable
    "unreadable" -> R.string.dod_status_unreadable
    "missing" -> R.string.dod_status_missing
    "bound" -> R.string.dod_status_bound
    "retrying" -> R.string.dod_status_retrying
    "degraded" -> R.string.dod_status_degraded
    "not_present" -> R.string.dod_status_not_present
    "available" -> R.string.dod_status_available
    "fresh" -> R.string.dod_status_fresh
    "not detected" -> R.string.dod_status_not_detected
    "unsupported" -> R.string.dod_status_not_supported
    "stale" -> R.string.dod_status_stale
    "fully enforced" -> R.string.dod_status_enforced
    "partially enforced" -> R.string.dod_status_partial_enforcement
    "not enforced" -> R.string.dod_status_not_enforced
    "setup failed" -> R.string.dod_status_setup_failed
    "direct observation" -> R.string.dod_status_observed
    "correlated observation" -> R.string.dod_status_correlated
    "inference" -> R.string.dod_status_inferred
    "critical" -> R.string.dod_status_critical
    "high" -> R.string.dod_status_high
    "medium" -> R.string.dod_status_medium
    "low" -> R.string.dod_status_low
    "info" -> R.string.dod_status_info
    "notice" -> R.string.dod_status_notice
    "queued" -> R.string.dod_status_queued
    "question-opened" -> R.string.dod_status_question_opened
    "question-withdrawn" -> R.string.dod_status_question_withdrawn
    "dropped" -> R.string.dod_status_dropped
    "starved" -> R.string.dod_status_starved
    "grouped" -> R.string.dod_status_grouped
    "merged" -> R.string.dod_status_merged
    "answer-saved" -> R.string.dod_status_saved
    "unattributed" -> R.string.dod_status_unattributed
    "source-gap" -> R.string.dod_status_source_gap
    "withdrawn" -> R.string.dod_status_withdrawn
    "failed" -> R.string.dod_status_failed
    "verdict" -> R.string.dod_status_verdict
    "benign" -> R.string.dod_status_benign
    "suspicious" -> R.string.dod_status_suspicious
    "confirmed" -> R.string.dod_status_confirmed
    "monitor" -> R.string.dod_status_monitor
    "escalate" -> R.string.dod_status_escalate
    "contain" -> R.string.dod_status_contain
    "dispatcher owner unavailable" -> R.string.dod_status_owner_missing
    "observation source or durable owner unavailable" -> R.string.dod_status_source_missing
    "explicit triage route available" -> R.string.dod_status_triage_route
    "notify only: triage model is not configured" -> R.string.dod_status_notify_model
    "notify only: configured watch mode" -> R.string.dod_status_notify_mode
    "notify only: configured watch mode (no new answerable questions)" -> R.string.dod_status_notify_no_questions
    "notify only: trusted Sentinel triage egress unavailable" -> R.string.dod_status_notify_egress
    else -> null
}
