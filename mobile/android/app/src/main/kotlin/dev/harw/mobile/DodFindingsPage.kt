package dev.harw.mobile

import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.LiveRegionMode
import androidx.compose.ui.semantics.liveRegion
import androidx.compose.ui.semantics.semantics
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodFinding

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
                it.basis, dodStatusLabel(it.basis)?.let(label), it.sensor, it.recordDigest)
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
    items(visible) { DodFindingCard(it, snapshot.asOfUnix, page.requestedAt) }
}

private fun MobileDodCursor.historyCursor() = DodHistoryCursor(instance, sequence)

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
