package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.Card
import androidx.compose.material3.FilterChip
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.collectAsState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import kotlinx.coroutines.delay
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodFinding

internal const val OpenDodAction = "dev.harw.mobile.OPEN_DOD"
internal enum class HomeDestination { Local, Cloud, Dod }

internal sealed interface DodReadResult {
    data class Ready(val snapshot: MobileDodSnapshot, val feedSupported: Boolean = false, val answerSupported: Boolean = false) : DodReadResult
    data object Unsupported : DodReadResult
    data object Unavailable : DodReadResult
}

internal sealed interface DodAnswerResult {
    data class Accepted(val receipt: MobileDodAnswerReceipt) : DodAnswerResult
    data object Unavailable : DodAnswerResult
    data object Unknown : DodAnswerResult
}

internal data class DodFollowupScope(val profile: String, val device: String, val resetEpoch: Long)

internal data class RetainedDodAnswer(val scope: DodFollowupScope, val request: MobileDodAnswerRequest)

internal fun dodFollowupScope(state: WorkspaceState): DodFollowupScope? =
    dodAlertScope(state)?.let { DodFollowupScope(it.profile, it.device, state.sessionResetEpoch) }

@Composable
internal fun HomeDestinationSwitch(selected: HomeDestination, enabled: Boolean, onSelect: (HomeDestination) -> Unit) {
    Row(Modifier.fillMaxWidth().padding(horizontal = 12.dp), horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        HomeDestination.entries.forEach { destination ->
            FilterChip(
                selected = selected == destination,
                onClick = { onSelect(destination) },
                enabled = enabled,
                label = { Text(if (destination == HomeDestination.Dod) "DoD" else destination.name) },
                modifier = Modifier.weight(1f),
            )
        }
    }
}

private enum class DodSection { Overview, Sensors, Findings, Incidents, Decisions, Inbox }

@Composable
internal fun DodScreen(connection: HarwConnection, state: WorkspaceState, authorization: ApprovalAuthorization, startInInbox: Boolean = false, modifier: Modifier = Modifier) {
    // No disk cache. Invalidate synchronously when the connection scope changes.
    val generation = state.generation
    var read by remember(state.profile, state.deviceNodeId, generation, state.online) {
        mutableStateOf<DodReadResult>(DodReadResult.Unavailable)
    }
    var section by remember(startInInbox) { mutableStateOf(if (startInInbox) DodSection.Inbox else DodSection.Overview) }
    val scope = dodAlertScope(state)
    val jobs = rememberCoroutineScope()
    var inFlight by remember(scope) { mutableStateOf(false) }
    var checkingReceipt by remember(scope) { mutableStateOf(false) }
    val retained by connection.dodAnswerFollowup.collectAsState()
    val unresolved = retained?.takeIf { it.scope == dodFollowupScope(state) }?.request
    var lastReceipt by remember(scope) { mutableStateOf<MobileDodAnswerReceipt?>(null) }
    var answerMessage by remember(scope) { mutableStateOf<String?>(null) }
    var refresh by remember { mutableStateOf(0) }
    var loading by remember(generation, state.online) { mutableStateOf(false) }
    LaunchedEffect(connection, state.profile, state.deviceNodeId, generation, state.online, refresh, section) {
        if (!state.online || generation == null) return@LaunchedEffect
        while (true) {
            loading = true
            read = connection.readDod(generation, includeVerdicts = section == DodSection.Decisions,
                includeInbox = section in setOf(DodSection.Inbox, DodSection.Decisions, DodSection.Overview, DodSection.Incidents))
            loading = false
            delay(15_000)
        }
    }
    val snapshot = (read as? DodReadResult.Ready)?.snapshot?.takeIf { state.online && generation != null }
    val inbox = snapshot?.inbox
    val answerSupported = (read as? DodReadResult.Ready)?.answerSupported == true
    LaunchedEffect(connection, scope, unresolved, inFlight, refresh) {
        val expected = scope ?: return@LaunchedEffect
        val pending = unresolved ?: return@LaunchedEffect
        if (inFlight) return@LaunchedEffect
        checkingReceipt = true
        try {
            val receipt = connection.lookupDodReceipt(expected, pending)
            if (receipt != null) {
                lastReceipt = receipt
                answerMessage = receiptDescription(receipt)
            }
        } finally {
            checkingReceipt = false
        }
    }
    fun submit(request: MobileDodAnswerRequest) {
        val expected = scope ?: return
        if (!answerSupported || inFlight || unresolved != null || authorization.busy ||
            inbox?.sourceCurrent != true) return
        authorization.confirm(answerLabel(request.answer) + " · DoD triage only") { error ->
            if (error != null) {
                answerMessage = error
            } else {
                jobs.launch {
                    inFlight = true
                    answerMessage = null
                    try {
                        when (val result = connection.answerDod(expected, request)) {
                            is DodAnswerResult.Accepted -> {
                                lastReceipt = result.receipt
                                answerMessage = receiptDescription(result.receipt)
                            }
                            DodAnswerResult.Unavailable -> {
                                answerMessage = "Answer unavailable; no new request sent."
                            }
                            DodAnswerResult.Unknown -> {
                                answerMessage = "Outcome unknown. Check the durable receipt for this request."
                            }
                        }
                    } finally {
                        inFlight = false
                        refresh++
                    }
                }
            }
        }
    }
    LazyColumn(modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        item {
            Column(Modifier.padding(horizontal = 12.dp)) {
                Row(Modifier.fillMaxWidth()) {
                    Text("Detect · Orient · Defend", Modifier.weight(1f), style = MaterialTheme.typography.titleMedium)
                    TextButton(onClick = { refresh++ }, enabled = state.online && !loading) { Text("Refresh") }
                }
                Text(if (state.online) "Selected Cloud connection" else "Cloud disconnected")
                DodSection.entries.chunked(3).forEach { group ->
                    Row(horizontalArrangement = Arrangement.spacedBy(4.dp)) {
                        group.forEach { tab ->
                            FilterChip(selected = section == tab, onClick = { section = tab }, label = { Text(tab.name) })
                        }
                    }
                }
            }
        }
        if (snapshot == null) {
            item {
                DodCard {
                    Text(when {
                        loading -> "Loading security snapshot"
                        read is DodReadResult.Unsupported -> "DoD read not offered or not granted by this node."
                        !state.online -> "Connect an enrolled Cloud node to view DoD."
                        else -> "Security snapshot unavailable."
                    })
                    Text("Unavailable is not a healthy state.", style = MaterialTheme.typography.bodySmall)
                }
            }
        } else {
            item {
                DodCard {
                    Text("Source: ${snapshot.source}")
                    Text("Snapshot: ${dodTime(snapshot.asOfUnix)}")
                    if (snapshot.source != "system") Text("Unverified export", color = MaterialTheme.colorScheme.error)
                    if (snapshot.healthStale != false) Text("Sensor health stale or unknown", color = MaterialTheme.colorScheme.error)
                }
            }
            when (section) {
                DodSection.Overview -> {
                    item {
                        DodCard {
                            Text("Installation: " + if (snapshot.installed) "detected" else "not detected")
                            Text("Warden: ${snapshot.warden} (enablement, not action outcome)")
                            Text("Health export: ${snapshot.health}")
                            Text("Reported sensors: ${snapshot.sensors.size}")
                            Text("Bound: ${snapshot.sensors.count { it.state == "bound" }}")
                            Text("Retrying / degraded / unknown: ${snapshot.sensors.count { it.state != "bound" }}")
                            Text("Findings export: ${snapshot.findingsState}")
                            Text("Recent findings: ${snapshot.findings.size}" + if (snapshot.findingsComplete) "" else " (partial page)")
                            inbox?.let { Text("Operator questions: ${it.pendingTotal} · queued: ${it.queued}") }
                            TextButton(onClick = { section = DodSection.Inbox }) { Text("Open operator inbox") }
                        }
                    }
                    snapshot.probes?.let { probes ->
                        item { DodCard {
                            Text("Probe IPC", style = MaterialTheme.typography.titleMedium)
                            Text("Connected: ${probes.connected}")
                            Text("Events: ${probes.events} · Dropped: ${probes.dropped}")
                            Text("Rejected: ${probes.rejected} · Decode errors: ${probes.decodeErrors}")
                        } }
                    }
                }
                DodSection.Sensors -> {
                    if (snapshot.sensors.isEmpty()) item { DodCard { Text("No sensor rows reported (${snapshot.health}).") } }
                    items(snapshot.sensors, key = { it.id }) { DodSensorCard(it, snapshot.healthStale != false) }
                }
                DodSection.Findings -> {
                    if (!snapshot.findingsComplete) item { DodCard { Text("Recent bounded page; older findings may be missing.") } }
                    if (snapshot.findings.isEmpty()) item { DodCard { Text("No findings in this page (${snapshot.findingsState}).") } }
                    items(snapshot.findings) { DodFindingCard(it) }
                }
                DodSection.Incidents -> {
                    val journal = inbox?.journal
                    val groups = journal?.rows.orEmpty().filter { it.kind == "grouped" && it.incidentId != null }.groupBy { it.incidentId }
                    item { DodCard {
                        Text("Recent incident membership", style = MaterialTheme.typography.titleMedium)
                        Text("Derived only from retained dispatcher group events. Not an open/closed incident inventory.")
                        if (journal == null) Text("Dispatcher history unavailable.")
                        if (groups.isEmpty() && journal != null) Text("No incident membership events in this page.")
                    } }
                    items(groups.entries.toList().asReversed(), key = { "incident:" + it.key }) { (id, rows) ->
                        DodCard {
                            Text("Incident ${id}", style = MaterialTheme.typography.titleMedium)
                            rows.mapNotNull { it.findingId }.distinct().forEach { Text("Finding: $it") }
                            Text("Last membership event: ${dodTime(rows.last().atUnix)}")
                        }
                    }
                }
                DodSection.Decisions -> {
                    item { DodCard {
                        Text("Warden enablement: ${snapshot.warden}. No containment outcome inferred.")
                        Text("Model verdicts are annotations, never approval or enforcement.")
                    } }
                    item { DodDefenseAuditSummary(snapshot) }
                    snapshot.defenseAudit?.let { audit ->
                        items(audit.rows, key = { "defense:${it.recordDigest}:${it.action}" }) { row ->
                            DodCard {
                                val action = when (row.action) {
                                    MobileDodDefenseAction.FREEZE -> R.string.dod_defense_freeze
                                    MobileDodDefenseAction.THAW -> R.string.dod_defense_thaw
                                }
                                Text(stringResource(R.string.dod_defense_action_time,
                                    stringResource(action), dodTime(row.issuedUnix)))
                                Text(stringResource(row.outcome.label))
                                Text(stringResource(R.string.dod_defense_record, row.recordDigest),
                                    style = MaterialTheme.typography.bodySmall)
                            }
                        }
                    }
                    inbox?.recentAnswers?.takeIf { it.isNotEmpty() }?.let { receipts ->
                        item { DodCard { Text("Recent operator answers", style = MaterialTheme.typography.titleMedium) } }
                        items(receipts, key = { "answer:" + it.request.requestId }) { DodReceiptCard(it) }
                    }
                    inbox?.journal?.let { journal ->
                        item { DodCard {
                            Text("Dispatcher history", style = MaterialTheme.typography.titleMedium)
                            Text("Showing ${journal.rows.size} of ${journal.retainedTotal} retained events · head ${journal.headSequence}")
                            Text("Bounded routing history; older events may be missing.")
                        } }
                        items(journal.rows.asReversed(), key = { "dispatch:" + it.sequence }) { DodDispatchCard(it) }
                    }
                    val page = snapshot.verdicts
                    if (page == null) item { DodCard { Text("Verdict history not offered or still loading.") } }
                    else if (page.state != "readable") item { DodCard { Text("Verdict chain unavailable or failed verification.") } }
                    else {
                        item { DodCard { Text("Showing ${page.rows.size} of ${page.retainedTotal ?: 0uL} retained model verdicts.") } }
                        if (page.rows.isEmpty()) item { DodCard { Text("No persisted model verdicts. Triage may be unavailable.") } }
                        items(page.rows.asReversed(), key = { it.sequence.toString() }) { verdict ->
                            var expanded by remember(verdict.verdictDigest) { mutableStateOf(false) }
                            DodCard {
                                Text("Model authored · ${verdict.classification}", style = MaterialTheme.typography.titleMedium)
                                Text("Model severity: ${verdict.severity}")
                                Text("Finding: ${verdict.findingId}")
                                verdict.suggestedResponse?.let { Text("Suggested response (not executed): $it") }
                                Text(dodTime(verdict.createdUnix))
                                TextButton(onClick = { expanded = !expanded }) { Text(if (expanded) "Hide rationale" else "Show rationale") }
                                if (expanded) {
                                    Text(verdict.model ?: "Model unknown")
                                    Text(verdict.rationale)
                                    Text("Record: ${verdict.recordDigest}", style = MaterialTheme.typography.bodySmall)
                                }
                            }
                        }
                    }
                }
                DodSection.Inbox -> {
                    item { DodCard {
                        Text("Operator inbox", style = MaterialTheme.typography.titleMedium)
                        if (inbox == null) Text("Inbox not offered or unavailable.")
                        else {
                            Text("Pending: ${inbox.pendingTotal} · queued: ${inbox.queued} · in flight: ${inbox.inFlight}")
                            Text("Queue records are not completed model verdicts.")
                            if (!inbox.sourceCurrent) Text("Source stale; answers disabled.", color = MaterialTheme.colorScheme.error)
                            if (inbox.coverageGap) Text("Source coverage gap; history may be incomplete.", color = MaterialTheme.colorScheme.error)
                            if (inbox.skippedUnattributed > 0uL) Text("Skipped unattributed findings: ${inbox.skippedUnattributed}")
                            if (inbox.questions.size.toUInt() < inbox.pendingTotal) Text("Showing a bounded page of open questions.")
                        }
                        if (!answerSupported) Text("Read only: independent answer grant not negotiated.")
                        Text("These choices affect only the current triage occurrence, not firewall policy, containment or future findings.")
                        answerMessage?.let { Text(it) }
                        unresolved?.let { pending ->
                            Text("Unconfirmed request: ${pending.requestId}", style = MaterialTheme.typography.bodySmall)
                            TextButton(onClick = { refresh++ }, enabled = !checkingReceipt && !inFlight && scope != null) {
                                Text(if (checkingReceipt) "Checking receipt…" else "Check receipt")
                            }
                        }
                    } }
                    if (inbox != null) {
                        items(inbox.questions, key = { "question:" + it.ticket.ownerEpoch + ":" + it.ticket.revision }) { question ->
                            val alreadyAnswered = lastReceipt?.request?.ticket == question.ticket
                            DodQuestionCard(question, answerSupported && inbox.sourceCurrent && scope != null &&
                                !inFlight && !authorization.busy && unresolved == null && !alreadyAnswered) { answer ->
                                submit(MobileDodAnswerRequest(java.util.UUID.randomUUID().toString(), question.ticket, answer))
                            }
                        }
                        if (inbox.recentAnswers.isNotEmpty()) item { DodCard { Text("Recent durable receipts", style = MaterialTheme.typography.titleMedium) } }
                        items(inbox.recentAnswers, key = { "receipt:" + it.request.requestId }) { DodReceiptCard(it) }
                    }
                }
            }
        }
    }
}

@Composable
private fun DodCard(content: @Composable () -> Unit) {
    Card(Modifier.fillMaxWidth().padding(horizontal = 12.dp)) {
        Column(Modifier.padding(12.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) { content() }
    }
}

@Composable
private fun DodDefenseAuditSummary(snapshot: MobileDodSnapshot) {
    DodCard {
        Text(stringResource(R.string.dod_defense_audit), style = MaterialTheme.typography.titleMedium)
        val state = when (snapshot.defenseAuditState) {
            MobileDodDefenseAuditState.MISSING -> R.string.dod_defense_missing
            MobileDodDefenseAuditState.INVALID -> R.string.dod_defense_invalid
            MobileDodDefenseAuditState.STALE -> R.string.dod_defense_stale
            MobileDodDefenseAuditState.VERIFIED -> R.string.dod_defense_verified
        }
        Text(stringResource(state))
        snapshot.defenseAudit?.let { audit ->
            Text(stringResource(R.string.dod_defense_written, dodTime(audit.writtenUnix)))
            if (audit.truncated) Text(stringResource(R.string.dod_defense_truncated))
            if (audit.rows.isEmpty()) Text(stringResource(R.string.dod_defense_empty))
        }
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
