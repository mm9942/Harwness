package dev.harw.mobile

import androidx.compose.foundation.lazy.LazyListScope
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.ui.res.stringResource

/** [alertControls] needs a connected server with a saved profile. */
internal fun LazyListScope.dodOverviewPage(
    page: DodPageContext, sensors: DodReportedSensors?, inboxCurrent: Boolean,
    alertControls: (@Composable () -> Unit)?,
) {
    val snapshot = page.snapshot
    alertControls?.let { controls -> item(key = "dod-alert-controls") { DodCard(controls) } }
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

/** These cards need no snapshot, so they stay reachable without a connection. */
internal fun LazyListScope.dodOverviewServices(
    serversEligible: Boolean, serversOpen: Boolean, serversUnavailable: Boolean, onServers: () -> Unit,
    assignmentEnabled: Boolean, onAssignment: () -> Unit, wakeControls: (@Composable () -> Unit)?,
) {
    item(key = "dod-multi-node") {
        DodCard {
            OutlinedButton(enabled = serversEligible && !serversOpen, onClick = onServers) {
                Text(stringResource(R.string.dod_multi_open))
            }
            if (!serversEligible) Text(stringResource(R.string.dod_multi_required))
            else if (serversUnavailable) Text(stringResource(R.string.dod_multi_unverified))
        }
    }
    item(key = "dod-assistant-assignment") {
        DodCard {
            Text(stringResource(R.string.uia_defense_title))
            Text(stringResource(R.string.uia_defense_summary))
            OutlinedButton(enabled = assignmentEnabled, onClick = onAssignment) {
                Text(stringResource(R.string.uia_defense_open))
            }
        }
    }
    wakeControls?.let { controls -> item { controls() } }
}
