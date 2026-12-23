package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.shape.RoundedCornerShape
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Surface
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodSnapshot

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

/** Narrows only the rows of the loaded page. It never asks the host for more findings. */
internal fun dodVisibleFindings(
    rows: List<MobileDodFinding>, sensor: String?, filter: DodFindingFilter, label: (Int) -> String,
): List<MobileDodFinding> {
    val terms = dodSearchTerms(filter.search)
    return rows.filter {
        (sensor == null || it.sensor == sensor) && filter.severity.accepts(it.severity) &&
            dodTermsMatch(terms, it.id, it.rule, it.summary, it.severity, dodStatusLabel(it.severity)?.let(label),
                it.basis, dodStatusLabel(it.basis)?.let(label), it.sensor, it.recordDigest,
                dodRuleTitle(it.rule)?.let(label), *dodOriginSearchValues(it.origin, it.attribution).toTypedArray())
    }
}

/** Only a report from the past day or with an open question asks for attention. A time ahead of the clock is new. */
internal fun dodFindingTone(severity: String, observedUnix: Long, nowUnix: Long, open: Boolean): DodTone {
    val current = open || observedUnix >= nowUnix - 86_400L
    return when {
        !current -> DodTone.Neutral
        severity == "critical" || severity == "high" -> DodTone.Action
        severity == "medium" -> DodTone.Attention
        else -> DodTone.Neutral
    }
}

/** Without a loaded inbox nothing is known to be open. */
private fun MobileDodSnapshot.asksAbout(finding: MobileDodFinding, nowUnix: Long): Boolean {
    val digest = finding.recordDigest ?: return false
    return inbox?.questions.orEmpty().any {
        it.ticket.findingId == finding.id && it.ticket.recordDigest == digest && it.expiresUnix > nowUnix
    }
}

internal fun LazyListScope.dodFindingsPage(
    page: DodPageContext, replaySupported: Boolean, history: Boolean, after: MobileDodCursor?,
    sensor: String?, focused: MobileDodCursor?, onClearFilter: () -> Unit,
    filter: DodFindingFilter, onFilter: (DodFindingFilter) -> Unit, label: (Int) -> String,
    onPage: (Boolean, MobileDodCursor?) -> Unit,
) {
    val snapshot = page.snapshot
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
                if (feed?.gap == true) Text(stringResource(R.string.dod_status_history_gap))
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
    items(visible) { DodFindingCard(it, page, snapshot.asksAbout(it, page.nowUnix)) }
}

private fun MobileDodCursor.historyCursor() = DodHistoryCursor(instance, sequence)

@Composable
private fun DodFindingCard(finding: MobileDodFinding, page: DodPageContext, open: Boolean) {
    DodCard {
        DodSeverityBadge(finding.severity, dodFindingTone(finding.severity, finding.observedUnix, page.nowUnix, open))
        DodHeading(dodRuleTitle(finding.rule)?.let { stringResource(it) } ?: dodVisibleText(finding.rule))
        Text(dodRuleMeaning(finding.rule)?.let { stringResource(it) } ?: dodVisibleText(finding.summary))
        Text(dodWhenText(finding.observedUnix, page.nowUnix), style = MaterialTheme.typography.bodySmall)
        // The details show the full values.
        Text(
            dodOriginLine(finding.origin, finding.attribution), style = MaterialTheme.typography.bodySmall,
            maxLines = 2, overflow = TextOverflow.Ellipsis,
        )
        if (finding.containment != null) {
            DodLiveContainment(finding.containment, page.snapshot.asOfUnix, page.requestedAt)
        }
        // The finding rows have no list key. The identity keeps an open state from moving to another finding.
        var expanded by remember(finding.instance, finding.sequence, finding.id, finding.recordDigest) {
            mutableStateOf(false)
        }
        TextButton(onClick = { expanded = !expanded }) {
            DodFindingAction(
                if (expanded) R.string.dod_origin_details_hide else R.string.dod_origin_details_show, finding.id,
            )
        }
        if (expanded) DodFindingDetails(finding, page)
    }
}

@Composable
private fun DodSeverityBadge(severity: String, tone: DodTone) {
    val colors = MaterialTheme.colorScheme
    val (container, content) = when (tone) {
        DodTone.Action -> colors.errorContainer to colors.onErrorContainer
        DodTone.Attention -> colors.harwAttentionContainer to colors.harwOnAttentionContainer
        else -> colors.surfaceContainerHighest to colors.onSurface
    }
    Surface(shape = RoundedCornerShape(8.dp), color = container, contentColor = content) {
        Text(
            stringResource(R.string.dod_status_severity, dodStatus(severity)),
            Modifier.padding(horizontal = 8.dp, vertical = 2.dp), style = MaterialTheme.typography.labelMedium,
        )
    }
}

@Composable
private fun DodFindingDetails(finding: MobileDodFinding, page: DodPageContext) {
    val origin = finding.origin
    Column(Modifier.fillMaxWidth(), verticalArrangement = Arrangement.spacedBy(8.dp)) {
        DodOriginBlock(origin, finding.attribution, rule = finding.rule)
        // The block already names the sensor or says why it is missing. A second row could contradict it.
        if (origin?.facts.orEmpty().none { it.kind == "sensor" }) {
            finding.sensor?.let { DodFactRow(stringResource(R.string.dod_origin_sensor), dodVisibleText(it)) }
        }
        origin?.firstSeenUnix?.let {
            DodFactRow(stringResource(R.string.dod_origin_first_seen), dodWhenText(it, page.nowUnix))
        }
        origin?.occurrences?.let { DodFactRow(stringResource(R.string.dod_origin_occurrences), it.toString()) }
        DodFactRow(stringResource(R.string.dod_origin_original_text), dodVisibleText(finding.summary))
        if (finding.containment == null) DodLiveContainment(null, page.snapshot.asOfUnix, page.requestedAt)
        DodTechnicalDetails("finding:" + (finding.recordDigest ?: finding.id)) {
            val small = MaterialTheme.typography.bodySmall
            Text(stringResource(R.string.dod_status_finding, finding.id), style = small)
            Text(dodTime(finding.observedUnix), style = small)
            Text(stringResource(R.string.dod_status_basis, dodStatus(finding.basis)), style = small)
            finding.sensor?.let { Text(stringResource(R.string.dod_status_sensor, it), style = small) }
            finding.recordDigest?.let { Text(stringResource(R.string.dod_status_producer_digest, it), style = small) }
            if (finding.scopeObfuscated) Text(stringResource(R.string.dod_status_withheld), style = small)
            if (finding.attribution != null || dodOriginRows(origin) == null) DodFindingAttribution(finding.attribution)
        }
    }
}
