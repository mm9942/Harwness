package dev.harw.mobile

import android.content.ContentResolver
import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext

private class WorkExportTicket(val source: PersonalUiaSource, val entry: PersonalUiaEntry, val destination: Uri? = null)

@Composable
internal fun PersonalUiaWorkExport(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    entry: PersonalUiaEntry?,
    enabled: Boolean,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val resolver = LocalContext.current.contentResolver
    val receipt = entry?.completedReceipt
    var picker by remember { mutableStateOf<WorkExportTicket?>(null) }
    var pending by remember(source, entry?.slot, receipt) { mutableStateOf<WorkExportTicket?>(null) }
    var notice by remember(source, entry?.slot, receipt) { mutableStateOf<Int?>(null) }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.CreateDocument("application/json")) { uri ->
        val ticket = picker
        picker = null
        if (uri != null && ticket != null && ticket.source == source && ticket.entry.slot === entry?.slot &&
            connection.personalUiaWorkExportCurrent(ticket.source, ticket.entry)
        ) pending = WorkExportTicket(ticket.source, ticket.entry, uri)
    }
    LaunchedEffect(lifecycle, pending, enabled) {
        if (!enabled) {
            pending = null
            return@LaunchedEffect
        }
        val ticket = pending ?: return@LaunchedEffect
        val destination = ticket.destination ?: return@LaunchedEffect
        var started = false
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            fun current() = lifecycle.currentState == Lifecycle.State.RESUMED &&
                connection.personalUiaWorkExportCurrent(ticket.source, ticket.entry)
            if (started || !current()) return@repeatOnLifecycle
            started = true
            notice = null
            try {
                val outcome = exportWorkReference(connection, resolver, ticket, destination, ::current)
                if (outcome != null && current()) notice = outcome
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (current()) notice = R.string.personal_uia_work_export_failed
            } finally {
                if (pending === ticket) pending = null
            }
        }
    }
    if (source != null && entry != null && connection.personalUiaWorkExportCurrent(source, entry)) {
        OutlinedButton(enabled = enabled && picker == null && pending == null, onClick = {
            if (lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaWorkExportCurrent(source, entry)) {
                picker = WorkExportTicket(source, entry)
                launcher.launch("harw-owner-work-reference.json")
            }
        }) { Text(stringResource(R.string.personal_uia_work_export)) }
    }
    notice?.let { Text(stringResource(it)) }
}

private suspend fun exportWorkReference(
    connection: HarwConnection,
    resolver: ContentResolver,
    ticket: WorkExportTicket,
    destination: Uri,
    current: () -> Boolean,
): Int? {
    val document = connection.exportPersonalUiaWorkReference(ticket.source, ticket.entry)
        ?: return R.string.personal_uia_work_export_failed
    try {
        if (!current()) return null
        val written = writeWorkReference(resolver, destination, document) {
            connection.personalUiaWorkExportCurrent(ticket.source, ticket.entry)
        }
        return R.string.personal_uia_work_export_done.takeIf { written }
    } finally {
        document.fill(0)
    }
}

private suspend fun writeWorkReference(
    resolver: ContentResolver,
    destination: Uri,
    document: ByteArray,
    current: () -> Boolean,
): Boolean = withContext(Dispatchers.IO) {
    ensureActive()
    if (!current()) return@withContext false
    requireNotNull(resolver.openOutputStream(destination, "wt")).use { stream ->
        ensureActive()
        if (!current()) return@withContext false
        stream.write(document)
    }
    true
}
