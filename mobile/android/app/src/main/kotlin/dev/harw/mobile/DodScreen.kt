package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Card
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodQuery
import uniffi.harw_mobile_ffi.MobileDodQuestionCursor
import uniffi.harw_mobile_ffi.MobileDodRead
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileDodTerminalRow

internal enum class HomeDestination { Local, Cloud, Dod }

internal sealed interface DodReadResult {
    data class Ready(
        val value: MobileDodRead, val receiptRequested: String? = null,
        val observedAt: Long = android.os.SystemClock.elapsedRealtime(),
    ) : DodReadResult
    data object Unsupported : DodReadResult
    data object Unavailable : DodReadResult
    data object Busy : DodReadResult
}

@Composable
internal fun HomeDestinationSwitch(selected: HomeDestination, enabled: Boolean, onSelect: (HomeDestination) -> Unit) {
    Row(Modifier.fillMaxWidth().padding(horizontal = 12.dp), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        HomeDestination.entries.forEach { destination ->
            FilterChip(
                selected = selected == destination,
                onClick = { onSelect(destination) },
                enabled = enabled,
                label = { Text(when (destination) {
                    HomeDestination.Local -> stringResource(R.string.directory_local)
                    HomeDestination.Cloud -> stringResource(R.string.directory_cloud)
                    HomeDestination.Dod -> "DoD"
                }) },
                modifier = Modifier.weight(1f),
            )
        }
    }
}

private enum class DodSection { Overview, Sensors, Findings, Incidents, Decisions, Inbox }

@Composable
internal fun DodScreen(
    connection: HarwConnection, state: WorkspaceState, authorization: ApprovalAuthorization,
    route: DodRoute, modifier: Modifier = Modifier, routeCurrent: () -> Boolean,
) {
    val scope = dodAlertScope(state)
    var section by remember(route.visit) { mutableStateOf(if (route.inbox) DodSection.Inbox else DodSection.Overview) }
    var questionAfter by remember(scope, route.visit) { mutableStateOf<MobileDodQuestionCursor?>(null) }
    var journalAfter by remember(scope, route.visit) { mutableStateOf<MobileDodJournalCursor?>(null) }
    var refresh by remember { mutableStateOf(0) }
    var read by remember(scope, section, journalAfter, questionAfter) {
        mutableStateOf<DodReadResult>(DodReadResult.Unavailable)
    }
    var loading by remember(scope, section, journalAfter, questionAfter) { mutableStateOf(false) }
    var confirmationError by remember(scope, route.visit) { mutableStateOf<String?>(null) }
    val rawAnswerState by connection.dodAnswers.state.collectAsState()
    val answer = rawAnswerState.takeIf { it.scope == scope } ?: DodAnswerStatus()
    val currentRoute by rememberUpdatedState(routeCurrent)
    val ready = read as? DodReadResult.Ready
    val currentReady by rememberUpdatedState(ready)
    val snapshot = ready?.value?.snapshot
    val inbox = snapshot?.inbox
    val needsInbox = section in setOf(DodSection.Inbox, DodSection.Decisions, DodSection.Overview, DodSection.Incidents)
    val receiptRequestId = answer.receiptLookup(inbox?.answerScope)

    LaunchedEffect(scope, section, questionAfter, journalAfter, refresh, receiptRequestId) {
        if (scope == null) return@LaunchedEffect
        val query = MobileDodQuery(
            includeVerdicts = section == DodSection.Decisions,
            feed = null,
            includeInbox = needsInbox,
            journalAfter = journalAfter.takeIf { section == DodSection.Decisions || section == DodSection.Incidents },
            questionAfter = questionAfter.takeIf { section == DodSection.Inbox },
            receiptRequestId = receiptRequestId,
        )
        while (true) {
            loading = true
            val result = try { connection.readDod(scope, query) } finally { loading = false }
            if (result != DodReadResult.Busy) read = result
            delay(if (result == DodReadResult.Busy) 1_000 else 15_000)
        }
    }

    LaunchedEffect(scope, inbox, answer.pending, answer.sending) {
        if (scope == null || inbox == null) return@LaunchedEffect
        val receipt = answer.exactReceipt(inbox.answerScope, listOfNotNull(inbox.receipt) + inbox.recentAnswers)
        connection.dodAnswers.reconcile(scope, inbox.answerScope, receipt)
    }

    fun submit(question: MobileDodQuestion, choice: MobileDodAnswer) {
        if (scope == null || !currentRoute() || !questionCurrent(currentReady, question.ticket) ||
            !answer.loaded || answer.sending || answer.pending != null || authorization.busy) return
        val actorScope = currentReady?.value?.snapshot?.inbox?.answerScope ?: return
        val node = state.profile?.serverNodeId ?: return
        val request = MobileDodAnswerRequest(java.util.UUID.randomUUID().toString(), question.ticket, choice)
        confirmationError = null
        authorization.confirm("$node · ${answerLabel(choice)} · ${question.ticket.findingId}", title = "Confirm DoD triage answer") { error ->
            if (!currentRoute() || dodAlertScope(connection.state.value) != scope) return@confirm
            when {
                error != null -> confirmationError = error
                !questionCurrent(currentReady, request.ticket) ||
                    currentReady?.value?.snapshot?.inbox?.answerScope != actorScope ->
                    confirmationError = "This exact question is no longer current."
                else -> connection.dodAnswers.submit(scope, actorScope, request)
            }
        }
    }

    LazyColumn(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item { DodSectionSwitcher(state, section, loading, onRefresh = { refresh++ }) { section = it } }
        if (snapshot == null) {
            item { DodUnavailable(state, read, loading) }
        } else {
            item { DodSourceCard(snapshot) }
            when (section) {
                DodSection.Overview -> overview(snapshot)
                DodSection.Sensors -> sensors(snapshot)
                DodSection.Findings -> findings(snapshot)
                DodSection.Incidents -> incidents(inbox) { journalAfter = it }
                DodSection.Decisions -> decisions(snapshot) { journalAfter = it }
                DodSection.Inbox -> operatorInbox(
                    inbox, ready?.value?.pagingSupported == true,
                    ready?.value?.answerSupported == true && inbox?.answerScope != null, answer,
                    confirmationError, ready?.receiptRequested, !loading && !authorization.busy && scope != null && snapshot.healthStale == false &&
                        snapshot.source == "system", questionAfter, { questionAfter = it },
                    onRefresh = { refresh++ },
                    onAcknowledge = { pending -> scope?.let { connection.dodAnswers.acknowledgeUnknown(it, pending) } },
                    onAnswer = ::submit,
                )
            }
        }
    }
}

private fun questionCurrent(read: DodReadResult.Ready?, expected: MobileDodTicket): Boolean {
    val ready = read ?: return false
    val snapshot = ready.value.snapshot
    val inbox = snapshot.inbox ?: return false
    if (!ready.value.answerSupported || inbox.answerScope == null || !inbox.sourceCurrent || snapshot.healthStale != false ||
        snapshot.source != "system") return false
    val age = android.os.SystemClock.elapsedRealtime() - ready.observedAt
    if (age !in 0L..30_000L) return false
    return inbox.questions.any { it.ticket == expected && it.expiresUnix > inbox.asOfUnix + age / 1_000L }
}

@Composable
private fun DodSectionSwitcher(
    state: WorkspaceState, section: DodSection, loading: Boolean,
    onRefresh: () -> Unit, onSelection: (DodSection) -> Unit,
) {
    Column(Modifier.padding(horizontal = 12.dp)) {
        Row(Modifier.fillMaxWidth()) {
            val node = state.profile?.serverNodeId
            Text(if (state.online && node != null) node else "Cloud disconnected", Modifier.weight(1f),
                style = MaterialTheme.typography.titleMedium)
            TextButton(onClick = onRefresh, enabled = state.online && !loading) {
                Text(stringResource(R.string.unified_home_refresh))
            }
        }
        DodSection.entries.chunked(3).forEach { group ->
            Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                group.forEach { tab ->
                    FilterChip(selected = section == tab, onClick = { onSelection(tab) }, label = { Text(tab.name) })
                }
            }
        }
    }
}

@Composable
private fun DodUnavailable(state: WorkspaceState, read: DodReadResult, loading: Boolean) {
    DodCard {
        Text(when {
            loading -> "Loading security snapshot"
            !state.online -> "Connect an enrolled Cloud node to view DoD."
            read is DodReadResult.Unsupported || state.dodLinkGeneration == null ->
                "DoD read unavailable on this route or for this device."
            else -> "Security snapshot unavailable."
        })
    }
}

@Composable
private fun DodSourceCard(snapshot: MobileDodSnapshot) {
    DodCard {
        Text("Source · ${snapshot.source}")
        Text("Snapshot · ${dodTime(snapshot.asOfUnix)}")
        snapshot.healthWrittenUnix?.let { Text("Sensor health · ${dodTime(it)}") }
        snapshot.ownerStatus?.let { Text("Dispatcher · $it") }
        if (snapshot.source != "system") Text("Unverified export", color = MaterialTheme.colorScheme.error)
        if (snapshot.healthStale != false) Text("Sensor health stale or unknown", color = MaterialTheme.colorScheme.error)
        snapshot.inbox?.let { inbox ->
            if (!inbox.sourceCurrent) Text("Dispatcher source stale or unavailable", color = MaterialTheme.colorScheme.error)
            if (inbox.coverageGap) Text("Dispatcher source history has a gap", color = MaterialTheme.colorScheme.error)
        }
    }
}

private fun LazyListScope.overview(snapshot: MobileDodSnapshot) {
    item {
        DodCard {
            Text("Installation · " + if (snapshot.installed) "detected" else "not detected")
            Text("Warden enablement · ${snapshot.warden}")
            Text("Health export · ${snapshot.health}")
            Text("Reported sensors · ${snapshot.sensors.size}")
            Text("Bound · ${snapshot.sensors.count { it.state == "bound" }}")
            Text("Retrying, degraded or unknown · ${snapshot.sensors.count { it.state != "bound" }}")
            Text("Findings export · ${snapshot.findingsState}")
            Text("Recent findings · ${snapshot.findings.size}" + if (snapshot.findingsComplete) "" else " (partial page)")
            snapshot.inbox?.let { Text("Operator questions · ${it.pendingTotal} · queued ${it.queued}") }
        }
    }
    snapshot.probes?.let { probes ->
        item { DodCard {
            Text("Probe IPC", style = MaterialTheme.typography.titleMedium)
            Text("Connected · ${probes.connected}")
            Text("Events · ${probes.events} · Dropped ${probes.dropped}")
            Text("Rejected · ${probes.rejected} · Decode errors ${probes.decodeErrors}")
        } }
    }
}

private fun LazyListScope.sensors(snapshot: MobileDodSnapshot) {
    if (snapshot.sensors.isEmpty()) item { DodCard { Text("No sensor rows reported (${snapshot.health}).") } }
    items(snapshot.sensors, key = { it.id }) { DodSensorCard(it, snapshot.healthStale != false) }
}

private fun LazyListScope.findings(snapshot: MobileDodSnapshot) {
    if (!snapshot.findingsComplete) item { DodCard { Text("Recent bounded page. Older findings may be missing.") } }
    if (snapshot.findings.isEmpty()) item { DodCard { Text("No findings in this page (${snapshot.findingsState}).") } }
    items(snapshot.findings) { DodFindingCard(it) }
}

@Composable
private fun DodJournalPaging(inbox: MobileDodInbox, onPage: (MobileDodJournalCursor?) -> Unit) {
    val journal = inbox.journal ?: return
    val start = journal.headSequence - journal.retainedTotal.toULong()
    Text("Showing ${journal.rows.size} of ${journal.retainedTotal} retained routing events")
    if (journal.gap) Text("History changed. This page was reset.", color = MaterialTheme.colorScheme.error)
    Row {
        TextButton(onClick = { onPage(null) }) { Text("Recent") }
        TextButton(enabled = journal.retainedTotal > 0u,
            onClick = { onPage(MobileDodJournalCursor(inbox.ownerEpoch, start)) }) { Text("Oldest retained") }
        if (journal.more) TextButton(
            onClick = { onPage(MobileDodJournalCursor(inbox.ownerEpoch, journal.nextSequence)) },
        ) { Text("Next") }
    }
}

private fun LazyListScope.incidents(inbox: MobileDodInbox?, onPage: (MobileDodJournalCursor?) -> Unit) {
    val journal = inbox?.journal
    val groups = journal?.rows.orEmpty().filter { it.kind == "grouped" && it.incidentId != null }.groupBy { it.incidentId }
    item { DodCard {
        Text("Recent incident membership", style = MaterialTheme.typography.titleMedium)
        Text("Membership recorded in this routing page.")
        if (inbox != null) DodJournalPaging(inbox, onPage)
        if (journal == null) Text("Dispatcher history unavailable.")
        if (groups.isEmpty() && journal != null) Text("No membership events in this page.")
    } }
    items(groups.entries.toList().asReversed(), key = { "incident:" + it.key }) { (id, rows) ->
        DodCard {
            Text("Incident $id", style = MaterialTheme.typography.titleMedium)
            rows.mapNotNull { it.findingId }.distinct().forEach { Text("Finding · $it") }
            Text("Last membership event · ${dodTime(rows.last().atUnix)}")
        }
    }
}

private fun LazyListScope.decisions(snapshot: MobileDodSnapshot, onPage: (MobileDodJournalCursor?) -> Unit) {
    item { DodCard {
        Text("Warden enablement · ${snapshot.warden}")
        Text("Model verdicts are annotations. Verified containment requires independent evidence.")
    } }
    val inbox = snapshot.inbox
    inbox?.recentAnswers?.takeIf { it.isNotEmpty() }?.let { receipts ->
        item { DodCard { Text("Recent operator answers", style = MaterialTheme.typography.titleMedium) } }
        items(receipts) { DodReceiptCard(it) }
    }
    inbox?.journal?.let { journal ->
        item { DodCard {
            Text("Dispatcher history", style = MaterialTheme.typography.titleMedium)
            DodJournalPaging(inbox, onPage)
        } }
        items(journal.rows.asReversed(), key = { "dispatch:" + it.sequence }) { DodDispatchCard(it) }
    }
    inbox?.takeIf { it.terminalCommitted != null || it.terminal.isNotEmpty() }?.let { page ->
        item { DodCard {
            Text("Retained triage outcomes", style = MaterialTheme.typography.titleMedium)
            page.terminalCommitted?.let { Text("Committed through source sequence ${it.sequence}") }
        } }
        items(page.terminal.asReversed(), key = { "terminal:${it.position.instance}:${it.position.sequence}" }) {
            DodTerminalCard(it)
        }
    }
    verdicts(snapshot)
}

@Composable
private fun DodTerminalCard(row: MobileDodTerminalRow) {
    DodCard {
        Text(row.state, style = MaterialTheme.typography.titleMedium)
        Text("Finding · ${row.findingId}")
        row.recordDigest?.let { Text("Record · $it") }
        row.representative?.let { Text("Representative finding · $it") }
        row.verdictSequence?.let {
            val label = if (row.representative != null) "Representative verdict" else "Model verdict"
            Text("$label · $it")
        }
        row.verdictDigest?.let { Text("Verdict digest · $it", style = MaterialTheme.typography.bodySmall) }
    }
}

private fun LazyListScope.verdicts(snapshot: MobileDodSnapshot) {
    val page = snapshot.verdicts
    if (page == null) {
        item { DodCard { Text("Verdict history unavailable.") } }
        return
    }
    if (page.state != "readable") {
        item { DodCard { Text("Verdict chain unavailable or failed verification.") } }
        return
    }
    item { DodCard { Text("Showing ${page.rows.size} of ${page.retainedTotal ?: 0uL} retained model verdicts.") } }
    if (page.rows.isEmpty()) item { DodCard { Text("No persisted model verdicts. Triage may be unavailable.") } }
    items(page.rows.asReversed(), key = { it.sequence.toString() }) { verdict ->
        var expanded by remember(verdict.verdictDigest) { mutableStateOf(false) }
        DodCard {
            Text("Model authored · ${verdict.classification}", style = MaterialTheme.typography.titleMedium)
            Text("Model severity · ${verdict.severity}")
            Text("Finding · ${verdict.findingId}")
            verdict.suggestedResponse?.let { Text("Suggested response · $it") }
            Text(dodTime(verdict.createdUnix))
            TextButton(onClick = { expanded = !expanded }) { Text(if (expanded) "Hide rationale" else "Show rationale") }
            if (expanded) {
                Text(verdict.model ?: "Model unknown")
                Text(verdict.rationale)
                Text("Record · ${verdict.recordDigest}", style = MaterialTheme.typography.bodySmall)
            }
        }
    }
}

private fun LazyListScope.operatorInbox(
    inbox: MobileDodInbox?, pagingSupported: Boolean, answerSupported: Boolean, answer: DodAnswerStatus,
    confirmationError: String?, receiptRequested: String?, ready: Boolean, after: MobileDodQuestionCursor?,
    onPage: (MobileDodQuestionCursor?) -> Unit, onRefresh: () -> Unit,
    onAcknowledge: (MobileDodAnswerRequest) -> Unit, onAnswer: (MobileDodQuestion, MobileDodAnswer) -> Unit,
) {
    item { DodCard {
        Text("Operator inbox", style = MaterialTheme.typography.titleMedium)
        if (inbox == null) Text("Inbox unavailable.") else {
            Text("Pending · ${inbox.pendingTotal} · queued ${inbox.queued} · in flight ${inbox.inFlight}")
            Text("Showing ${inbox.questions.size} open questions")
            if (!inbox.sourceCurrent) Text("Source stale. Answers disabled.", color = MaterialTheme.colorScheme.error)
            if (inbox.skippedUnattributed > 0uL) Text("Skipped unattributed findings · ${inbox.skippedUnattributed}")
            if (inbox.questionGap) Text("Question history changed. Select the first page.")
            if (after != null) TextButton(onClick = { onPage(null) }) { Text("First page") }
            val next = inbox.questionNext
            if (next != null) TextButton(onClick = { onPage(next) }) { Text("Next page") }
            if (!pagingSupported && inbox.questions.size.toUInt() < inbox.pendingTotal) {
                Text("This node provides a partial page of open questions.")
            }
        }
        if (!answerSupported) Text("Read only. An independent answer grant is required.")
        Text("Answers affect triage for this occurrence.")
        confirmationError?.let { Text(it) }
        answer.message?.let { Text(it) }
        answer.receipt?.let { Text(receiptDescription(it)) }
        answer.pending?.let { pending ->
            Text(if (answer.sending) "Saving answer…" else "Answer outcome unconfirmed")
            if (!answer.sending) {
                TextButton(onClick = onRefresh) { Text("Check receipt") }
                if (inbox != null && inbox.receipt == null &&
                    (receiptRequested == pending.requestId || inbox.answerScope != answer.pendingAnswerScope)) {
                    Text("No exact receipt in this view. The previous answer may have been saved.")
                    TextButton(onClick = { onAcknowledge(pending) }) { Text("Acknowledge unknown outcome") }
                }
            }
        }
    } }
    if (inbox == null) return
    val canAnswer = ready && answerSupported && inbox.sourceCurrent && answer.loaded && !answer.sending && answer.pending == null
    items(inbox.questions, key = { "question:" + it.ticket.ownerEpoch + ":" + it.ticket.revision }) { question ->
        DodQuestionCard(question, canAnswer && answer.receipt?.request?.ticket != question.ticket) { choice ->
            onAnswer(question, choice)
        }
    }
    if (inbox.recentAnswers.isNotEmpty()) item { DodCard { Text("Recent durable receipts", style = MaterialTheme.typography.titleMedium) } }
    items(inbox.recentAnswers) { DodReceiptCard(it) }
}

@Composable
private fun DodCard(content: @Composable () -> Unit) {
    Card(Modifier.fillMaxWidth().padding(horizontal = 12.dp)) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) { content() }
    }
}

@Composable
private fun DodSensorCard(sensor: MobileDodSensor, stale: Boolean) {
    DodCard {
        Text(sensor.id, style = MaterialTheme.typography.titleMedium)
        Text(if (stale) "Stale · ${sensor.state}" else sensor.state,
            color = if (stale || sensor.state != "bound") MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface)
        Text("Readings: ${sensor.readings} · Errors: ${sensor.errors}")
        Text("Last successful reading: ${sensor.lastOkUnix?.let(::dodTime) ?: "Unknown"}")
        sensor.reason?.let { Text(it) }
    }
}

@Composable
private fun DodFindingCard(finding: MobileDodFinding) {
    DodCard {
        Text(finding.severity, color = if (finding.severity in setOf("high", "critical")) MaterialTheme.colorScheme.error else MaterialTheme.colorScheme.onSurface)
        Text(finding.rule, style = MaterialTheme.typography.titleMedium)
        Text(finding.summary)
        Text(dodTime(finding.observedUnix), style = MaterialTheme.typography.bodySmall)
    }
}

private fun dodTime(unix: Long): String =
    runCatching { java.time.Instant.ofEpochSecond(unix).toString() }.getOrDefault("Unknown")

private fun answerLabel(answer: MobileDodAnswer): String = when (answer) {
    MobileDodAnswer.ALLOW_CURRENT -> "Allow this occurrence"
    MobileDodAnswer.TREAT_AS_LOW -> "Treat as low"
    MobileDodAnswer.TREAT_NORMALLY -> "Triage normally"
}

private fun receiptDescription(receipt: MobileDodAnswerReceipt): String = when (receipt.disposition) {
    MobileDodDisposition.SKIPPED_CURRENT_TRIAGE -> "Answer saved · current triage skipped"
    MobileDodDisposition.TRIAGE_QUEUED -> "Answer saved · triage queued, not completed"
    MobileDodDisposition.TRIAGE_NOT_QUEUED -> "Answer saved · triage not queued"
}

@Composable
private fun DodQuestionCard(question: MobileDodQuestion, enabled: Boolean, onAnswer: (MobileDodAnswer) -> Unit) {
    DodCard {
        Text("Loopback egress question · ${question.severity}", style = MaterialTheme.typography.titleMedium)
        Text("Sensor: ${question.sensor} · UID: ${question.uid ?: "unknown"}")
        Text("Cgroup: ${question.cgroupKid ?: "unknown"}")
        Text("Finding: ${question.ticket.findingId}")
        Text("Record: ${question.ticket.recordDigest}", style = MaterialTheme.typography.bodySmall)
        Text("Asked: ${dodTime(question.askedUnix)} · expires: ${dodTime(question.expiresUnix)}", style = MaterialTheme.typography.bodySmall)
        MobileDodAnswer.entries.forEach { answer ->
            TextButton(onClick = { onAnswer(answer) }, enabled = enabled) { Text(answerLabel(answer)) }
        }
    }
}

@Composable
private fun DodReceiptCard(receipt: MobileDodAnswerReceipt) {
    DodCard {
        Text(receiptDescription(receipt), style = MaterialTheme.typography.titleMedium)
        Text(answerLabel(receipt.request.answer))
        Text("Finding: ${receipt.request.ticket.findingId}", style = MaterialTheme.typography.bodySmall)
        Text(dodTime(receipt.acceptedUnix), style = MaterialTheme.typography.bodySmall)
    }
}

@Composable
private fun DodDispatchCard(row: MobileDodDispatchEvent) {
    DodCard {
        Text(row.kind.replace('-', ' '), style = MaterialTheme.typography.titleMedium)
        row.detail?.let { Text(it) }
        row.severity?.let { Text("Severity: $it") }
        row.findingId?.let { Text("Finding: $it") }
        row.jobId?.let { Text("Job: $it") }
        row.relatedJobId?.let { Text("Merged into: $it") }
        row.incidentId?.let { Text("Incident: $it") }
        Text(dodTime(row.atUnix), style = MaterialTheme.typography.bodySmall)
    }
}
