package dev.harw.mobile

import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.foundation.lazy.items
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileDodJournalCursor

internal fun LazyListScope.dodIncidentsPage(
    page: DodPageContext, inboxCurrent: Boolean, onPage: (MobileDodJournalCursor?) -> Unit,
) {
    val snapshot = page.snapshot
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
                dodIncidentTimeline(snapshot, id, page.audit.history).forEach { event ->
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
