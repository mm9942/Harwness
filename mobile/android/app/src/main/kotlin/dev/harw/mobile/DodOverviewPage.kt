package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.foundation.clickable
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodSnapshot

internal enum class DodOverall(@StringRes val sentence: Int, val tone: DodTone) {
    ActNow(R.string.dod_overview_act_now, DodTone.Action),
    WorthALook(R.string.dod_overview_worth_a_look, DodTone.Attention),
    Working(R.string.dod_overview_working, DodTone.Good),
    NotKnown(R.string.dod_overview_not_known, DodTone.Neutral),
}

internal data class DodOverallState(
    val overall: DodOverall, @StringRes val reason: Int, @StringRes val advice: Int? = null,
)

// A missing overview below always means "not known", never zero.

internal data class DodSensorCounts(
    val working: Int, val attention: Int, val notConfigured: Int, val notAvailable: Int,
)

/** [proven] is false while a missing or silent sensor could go unnoticed. */
internal data class DodSensorOverview(val counts: DodSensorCounts, val failed: Int, val proven: Boolean)

internal data class DodQuestionOverview(val count: UInt, val urgent: Boolean)

/** Reports of the past day only. Older ones stay on their own page. */
internal data class DodReportOverview(val urgent: Int, val notable: Int)

private fun MobileDodSnapshot.sensorInventory(): DodSensorInventory? =
    dodSensorInventory(source, health, healthStale, sensorsTruncated, expectedSensors, sensors)

internal fun dodSensorOverview(snapshot: MobileDodSnapshot): DodSensorOverview? {
    if (snapshot.source != "system" || snapshot.health != "readable" || snapshot.healthStale != false) return null
    val sensors = snapshot.sensors
    val inventory = snapshot.sensorInventory()
    val missing = inventory?.missing?.size ?: 0
    if (sensors.isEmpty() && missing == 0) return null
    val expected = snapshot.expectedSensors.orEmpty().toSet()
    val groups = sensors.groupingBy(::dodSensorGroup).eachCount()
    val counts = DodSensorCounts(
        working = groups[DodSensorGroup.Working] ?: 0,
        attention = (groups[DodSensorGroup.NeedsAttention] ?: 0) + missing,
        notConfigured = groups[DodSensorGroup.NotConfigured] ?: 0,
        notAvailable = groups[DodSensorGroup.NotAvailable] ?: 0,
    )
    return DodSensorOverview(
        counts,
        // The sensors page also shows a missing one in red.
        failed = sensors.count { dodSensorTone(it, false, expected) == DodTone.Action } + missing,
        // As strict as the alerts: no list of expected sensors, no proof.
        proven = inventory != null && counts.working > 0 && sensors.none { it.coverageFault() },
    )
}

/** Whether the inbox still counts as current by the host's clock. */
internal fun dodInboxCurrent(snapshot: MobileDodSnapshot, nowUnix: Long): Boolean {
    val inbox = snapshot.inbox ?: return false
    return dodSampleRemaining(
        maxOf(snapshot.asOfUnix, inbox.asOfUnix), minOf(snapshot.asOfUnix, inbox.asOfUnix),
        (nowUnix - snapshot.asOfUnix) * 1_000L,
    ) > 0L
}

/** An open gap in the check does not hide a question here. It is already a source state of its own. */
internal fun dodQuestionOverview(snapshot: MobileDodSnapshot, nowUnix: Long, current: Boolean): DodQuestionOverview? {
    val inbox = snapshot.inbox ?: return null
    if (snapshot.source != "system" || !current || !inbox.sourceCurrent || inbox.questionGap) return null
    return DodQuestionOverview(
        inbox.pendingTotal,
        urgent = inbox.questions.any {
            it.expiresUnix > nowUnix && (it.severity == "critical" || it.severity == "high")
        },
    )
}

private val MobileDodSnapshot.provenEmpty: Boolean
    get() = source == "system" && verifiedEmpty && findingsState != "unreadable" && findings.isEmpty()

internal fun dodReportOverview(snapshot: MobileDodSnapshot, nowUnix: Long): DodReportOverview? {
    if (snapshot.source != "system") return null
    if (snapshot.provenEmpty) return DodReportOverview(0, 0)
    if (snapshot.findingsState != "readable") return null
    val rows = snapshot.findings
    // An older report with an open question comes in through the questions.
    val tones = rows.groupingBy { dodFindingTone(it.severity, it.observedUnix, nowUnix, open = false) }.eachCount()
    val overview = DodReportOverview(tones[DodTone.Action] ?: 0, tones[DodTone.Attention] ?: 0)
    if (overview.urgent > 0 || overview.notable > 0) return overview
    // Nothing important on this page is only an answer when the page hides nothing recent.
    val retained = snapshot.retainedSeverity()
    val important = rows.count { it.severity == "critical" || it.severity == "high" || it.severity == "medium" }
    val proven = snapshot.findingsComplete || rows.any { it.observedUnix < nowUnix - 86_400L } ||
        (retained != null && retained.critical + retained.high + retained.medium == important.toULong())
    return overview.takeIf { proven }
}

/** The one sentence of the overview: red before amber before unknown, and working only when everything is
 * proven. Dismissed warnings are no input, because dismissing hides the box and never changes the state.
 * While the page is [refreshing], the age of the kept data is no new warning. */
internal fun dodOverallState(
    sourceStates: List<DodSourceState>, sensors: DodSensorOverview?, questions: DodQuestionOverview?,
    reports: DodReportOverview?, refreshing: Boolean = false,
): DodOverallState {
    val worst = sourceStates.filter {
        it.kind != DodSourceKind.PastGap && !(refreshing && it.kind == DodSourceKind.HealthStale)
    }.maxByOrNull { it.rank }
    val red = when {
        worst != null && worst.rank >= DodRankAction -> worst.title
        reports != null && reports.urgent > 0 -> R.string.dod_overview_reason_report_urgent
        questions != null && questions.urgent -> R.string.dod_overview_reason_question_urgent
        sensors != null && sensors.failed > 0 -> R.string.dod_overview_reason_sensor_failed
        else -> null
    }
    if (red != null) return DodOverallState(DodOverall.ActNow, red)
    val amber = when {
        worst != null && worst.rank == DodRankAttention -> worst.title
        reports != null && reports.notable > 0 -> R.string.dod_overview_reason_report_notable
        questions != null && questions.count > 0u -> R.string.dod_overview_reason_question
        sensors != null && sensors.counts.attention > 0 -> R.string.dod_overview_reason_sensor_look
        else -> null
    }
    if (amber != null) return DodOverallState(DodOverall.WorthALook, amber)
    val unknown = when {
        worst == null -> R.string.dod_overview_reason_source_unknown
        worst.kind != DodSourceKind.Working -> worst.title
        sensors == null -> R.string.dod_overview_reason_sensors_unknown
        !sensors.proven -> R.string.dod_overview_reason_sensors_unproven
        questions == null -> R.string.dod_overview_reason_questions_unknown
        reports == null -> R.string.dod_overview_reason_reports_unknown
        else -> null
    }
    return when {
        unknown == null -> DodOverallState(DodOverall.Working, R.string.dod_overview_reason_working)
        refreshing -> DodOverallState(DodOverall.NotKnown, R.string.dod_overview_reason_refreshing)
        else -> DodOverallState(DodOverall.NotKnown, unknown, worst?.advice)
    }
}

internal fun dodNewestReports(snapshot: MobileDodSnapshot): List<MobileDodFinding> = snapshot.findings
    .sortedWith(compareByDescending<MobileDodFinding> { it.observedUnix }.thenByDescending { it.sequence }).take(3)

/** [alertControls] needs a connected server with a saved profile. [notice] and [assigned] are the parts of
 * the screen that belong below the sentence and its rows. */
internal fun LazyListScope.dodOverviewPage(
    page: DodPageContext, sensors: DodReportedSensors?, inboxCurrent: Boolean,
    alertControls: (@Composable () -> Unit)?,
    notice: (LazyListScope.() -> Unit)? = null, assigned: (LazyListScope.() -> Unit)? = null,
) {
    val snapshot = page.snapshot
    // The timer behind inboxCurrent starts one frame after each answer. The host's clock
    // bridges that frame, so the text does not flicker with every read.
    val current = inboxCurrent || dodInboxCurrent(snapshot, page.nowUnix)
    val sensorOverview = dodSensorOverview(snapshot)
    val questions = dodQuestionOverview(snapshot, page.nowUnix, current)
    val reports = dodReportOverview(snapshot, page.nowUnix)
    val sourceStates = dodSourceStates(snapshot, page.nowUnix)
    val state = dodOverallState(
        sourceStates, sensorOverview, questions, reports, refreshing = !page.fresh,
    )
    item(key = "dod-overall") {
        // Some reasons are headlines without a full stop, so the advice gets its own line.
        val repeatedHeadline = sourceStates.any { it.title == state.reason }
        val detail = listOfNotNull(
            state.reason.takeUnless { repeatedHeadline }?.let { stringResource(it) },
            state.advice?.let { stringResource(it) },
        )
        DodStatusSentence(stringResource(state.overall.sentence), state.overall.tone, detail = detail.joinToString("\n"))
    }
    item(key = "dod-overview-rows") {
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            DodSensorsRow(page, sensorOverview)
            DodQuestionsRow(page, questions)
            DodReportsRow(page, reports)
            val incidents = snapshot.openIncidentTotal(current)
            DodOverviewRowLine(
                page, DodSection.Incidents,
                if (incidents == null) stringResource(R.string.dod_status_incidents)
                else stringResource(R.string.dod_overview_row_incidents, incidents.toString()),
                DodTone.Neutral,
            )
        }
    }
    notice?.invoke(this)
    val newest = dodNewestReports(snapshot)
    if (newest.isNotEmpty()) item(key = "dod-overview-newest") {
        Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
            DodSectionTitle(stringResource(R.string.dod_overview_newest))
            DodCard { newest.forEach { DodNewestReport(page, it) } }
        }
    }
    assigned?.invoke(this)
    alertControls?.let { controls -> item(key = "dod-alert-controls") { DodCard(controls) } }
    item(key = "dod-overview-details") {
        DodCard { DodTechnicalDetails("dod-overview") { DodOverviewDetails(snapshot, sensors, current) } }
    }
}

@Composable
private fun DodOverviewRowLine(page: DodPageContext, section: DodSection, text: String, tone: DodTone) {
    DodStatusLine(
        text, tone, actionLabel = stringResource(R.string.dod_overview_row_open, stringResource(section.label)),
        onClick = { page.openSection(section) },
    )
}

@Composable
private fun DodSensorsRow(page: DodPageContext, sensors: DodSensorOverview?) = DodOverviewRowLine(
    page, DodSection.Sensors,
    if (sensors == null) stringResource(R.string.dod_overview_row_sensors_unknown)
    else stringResource(R.string.dod_overview_row_sensors, dodSensorCountsText(sensors.counts)),
    when {
        sensors == null -> DodTone.Neutral
        sensors.failed > 0 -> DodTone.Action
        sensors.counts.attention > 0 -> DodTone.Attention
        sensors.proven -> DodTone.Good
        else -> DodTone.Neutral
    },
)

@Composable
private fun DodQuestionsRow(page: DodPageContext, questions: DodQuestionOverview?) = DodOverviewRowLine(
    page, DodSection.Inbox, dodQuestionCountText(questions?.count),
    when {
        questions == null -> DodTone.Neutral
        questions.urgent -> DodTone.Action
        questions.count > 0u -> DodTone.Attention
        else -> DodTone.Neutral
    },
)

@Composable
private fun DodReportsRow(page: DodPageContext, reports: DodReportOverview?) {
    val snapshot = page.snapshot
    val total = if (snapshot.provenEmpty) 0uL else snapshot.findingsRetainedTotal.takeIf {
        snapshot.source == "system" && snapshot.findingsState == "readable"
    }
    DodOverviewRowLine(
        page, DodSection.Findings, dodReportCountText(total),
        when {
            reports == null -> DodTone.Neutral
            reports.urgent > 0 -> DodTone.Action
            reports.notable > 0 -> DodTone.Attention
            else -> DodTone.Neutral
        },
    )
}

/** Names the other groups only when they have a sensor. */
@Composable
internal fun dodSensorCountsText(counts: DodSensorCounts): String = listOfNotNull(
    pluralStringResource(R.plurals.dod_overview_sensors_working, counts.working, counts.working),
    if (counts.attention > 0) {
        pluralStringResource(R.plurals.dod_overview_sensors_attention, counts.attention, counts.attention)
    } else null,
    if (counts.notConfigured > 0) {
        pluralStringResource(R.plurals.dod_overview_sensors_not_configured, counts.notConfigured, counts.notConfigured)
    } else null,
    if (counts.notAvailable > 0) {
        pluralStringResource(R.plurals.dod_overview_sensors_not_available, counts.notAvailable, counts.notAvailable)
    } else null,
).joinToString(", ")

/** Null is unknown, zero is none. */
@Composable
internal fun dodQuestionCountText(count: UInt?): String = when (count) {
    null -> stringResource(R.string.dod_overview_row_questions_unknown)
    0u -> stringResource(R.string.dod_overview_row_questions_none)
    else -> stringResource(R.string.dod_overview_row_questions, count.toString())
}

/** Null is unknown, zero is none. */
@Composable
internal fun dodReportCountText(total: ULong?): String = when (total) {
    null -> stringResource(R.string.dod_overview_row_reports_unknown)
    0uL -> stringResource(R.string.dod_overview_row_reports_none)
    else -> stringResource(R.string.dod_overview_row_reports, total.toString())
}

@Composable
private fun DodNewestReport(page: DodPageContext, finding: MobileDodFinding) {
    val open = stringResource(R.string.dod_overview_newest_open)
    Column(
        Modifier.fillMaxWidth()
            .clickable(onClickLabel = open, role = Role.Button) { page.openFinding(finding.id) }
            .heightIn(min = 48.dp).padding(vertical = 4.dp),
        verticalArrangement = Arrangement.spacedBy(2.dp),
    ) {
        Text(
            dodRuleTitle(finding.rule)?.let { stringResource(it) } ?: dodVisibleText(finding.rule),
            style = MaterialTheme.typography.titleSmall,
        )
        Text(
            dodRuleMeaning(finding.rule)?.let { stringResource(it) } ?: dodVisibleText(finding.summary),
            style = MaterialTheme.typography.bodyMedium,
        )
        Text(
            dodWhenText(finding.observedUnix, page.nowUnix) + " · " +
                stringResource(R.string.dod_status_severity, dodStatus(finding.severity)),
            style = MaterialTheme.typography.bodySmall, color = MaterialTheme.colorScheme.onSurfaceVariant,
        )
    }
}

/** The raw values behind the sentence and the rows. */
@Composable
private fun DodOverviewDetails(snapshot: MobileDodSnapshot, sensors: DodReportedSensors?, inboxCurrent: Boolean) {
    Text(stringResource(if (snapshot.installed) R.string.dod_status_installed else R.string.dod_status_not_installed))
    Text(stringResource(R.string.dod_status_warden, dodStatus(snapshot.warden)))
    Text(stringResource(R.string.dod_status_snapshot, dodTime(snapshot.asOfUnix)))
    Text(stringResource(R.string.dod_status_health_export, dodStatus(snapshot.health)))
    Text(stringResource(R.string.dod_status_health_time, dodTime(snapshot.healthWrittenUnix)))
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
    val inventory = snapshot.sensorInventory()
    if (inventory == null) Text(stringResource(R.string.dod_health_expected_unknown))
    else {
        Text(stringResource(R.string.dod_inventory_count, inventory.present, inventory.expected))
        for (id in inventory.missing) Text(stringResource(R.string.dod_inventory_missing, id))
    }
    Text(stringResource(R.string.dod_status_findings_export, dodStatus(snapshot.findingsState)))
    DodRecentFindings(snapshot)
    val incidents = snapshot.openIncidentTotal(inboxCurrent)
    Text(
        if (incidents == null) stringResource(R.string.dod_overview_incidents_unknown)
        else stringResource(R.string.dod_health_open_incidents, incidents.toString()),
    )
    val journal = snapshot.inbox?.journal
    val memberships = dodIncidentMemberships(journal)
    if (memberships == null) Text(stringResource(R.string.dod_health_journal_unavailable))
    else {
        Text(stringResource(R.string.dod_health_journal_incidents, memberships.size))
        if (journal?.gap == true) Text(stringResource(R.string.dod_health_journal_gap))
    }
    val probes = snapshot.probes
    if (probes == null) Text(stringResource(R.string.dod_status_ipc_unknown))
    else {
        DodHeading(stringResource(R.string.dod_status_ipc))
        Text(stringResource(R.string.dod_status_connected, dodValue(probes.connected)))
        Text(stringResource(R.string.dod_status_events, dodValue(probes.events), dodValue(probes.dropped)))
        Text(stringResource(R.string.dod_status_ipc_errors, dodValue(probes.rejected), dodValue(probes.decodeErrors)))
    }
}

/** These cards need no snapshot, so they stay reachable without a connection. */
internal fun LazyListScope.dodOverviewServices(
    serversEligible: Boolean, serversOpen: Boolean, serversUnavailable: Boolean, onServers: () -> Unit,
    assignmentEnabled: Boolean, onAssignment: () -> Unit, wakeControls: (@Composable () -> Unit)?,
) {
    item(key = "dod-multi-node") {
        DodCard {
            OutlinedButton(enabled = serversEligible && !serversOpen, onClick = onServers) {
                Text(stringResource(R.string.dod_overview_servers_open))
            }
            if (!serversEligible) Text(stringResource(R.string.dod_overview_servers_required))
            else if (serversUnavailable) Text(stringResource(R.string.dod_multi_unverified))
        }
    }
    item(key = "dod-assistant-assignment") {
        DodCard {
            DodHeading(stringResource(R.string.uia_defense_title))
            Text(stringResource(R.string.uia_defense_summary))
            OutlinedButton(enabled = assignmentEnabled, onClick = onAssignment) {
                Text(stringResource(R.string.uia_defense_open))
            }
        }
    }
    // No card: these controls can also have nothing to show.
    wakeControls?.let { controls ->
        item(key = "dod-wake") { Column(Modifier.padding(horizontal = pageInset)) { controls() } }
    }
}
