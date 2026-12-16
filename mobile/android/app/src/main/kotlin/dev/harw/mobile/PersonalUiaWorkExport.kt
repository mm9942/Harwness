package dev.harw.mobile

import android.content.ContentResolver
import android.net.Uri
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
import java.io.OutputStream
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext

// Window memory only. Do not retain a displayed name, conversation, proof or document bytes.
internal typealias PersonalUiaWorkPicker = PersonalUiaExportPicker<PersonalUiaReceiptEntry, Uri>
internal typealias WorkExportTicket = PersonalUiaExportRequest<PersonalUiaReceiptEntry, Uri>

internal class PersonalUiaExportRequest<R : Any, D : Any>(
    val source: PersonalUiaSource,
    private val slot: Any,
    private val receipt: R,
) {
    var destination by mutableStateOf<D?>(null)
        internal set
    private var started = false

    fun matches(active: PersonalUiaSource?, selected: Any?, completed: R?) =
        source == active && slot === selected && receipt === completed

    fun claim(unlocked: Boolean): D? {
        val file = destination ?: return null
        if (!unlocked || started) return null
        started = true
        return file
    }
}

internal class PersonalUiaExportPicker<R : Any, D : Any> {
    var request by mutableStateOf<PersonalUiaExportRequest<R, D>?>(null)
        private set

    fun begin(source: PersonalUiaSource, slot: Any, receipt: R): Boolean {
        if (request != null) return false
        request = PersonalUiaExportRequest<R, D>(source, slot, receipt)
        return true
    }

    fun finish(destination: D?, current: (PersonalUiaExportRequest<R, D>) -> Boolean) {
        val pending = request ?: return
        if (pending.destination != null) return
        if (destination == null || !current(pending)) clear(pending)
        else pending.destination = destination
    }

    fun clear(expected: PersonalUiaExportRequest<R, D>) {
        if (request === expected) {
            expected.destination = null
            request = null
        }
    }
}

internal fun WorkExportTicket.current(connection: HarwConnection): Boolean {
    val selected = connection.personalUiaSelections.value.selected ?: return false
    return matches(personalUiaSource(connection.state.value), selected.slot, selected.completedReceipt) &&
        connection.personalUiaWorkExportCurrent(source, selected)
}

@Composable
internal fun PersonalUiaWorkExport(
    connection: HarwConnection,
    source: PersonalUiaSource,
    entry: PersonalUiaEntry,
    enabled: Boolean,
    picker: PersonalUiaWorkPicker,
    chooseFile: () -> Unit,
    unlocked: () -> Boolean,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val resolver = LocalContext.current.contentResolver
    val receipt = entry.completedReceipt
    val ticket = picker.request
    var notice by remember(source, entry.slot, receipt) { mutableStateOf<Int?>(null) }
    LaunchedEffect(lifecycle, ticket, ticket?.destination, enabled) {
        if (ticket == null || ticket.destination == null) return@LaunchedEffect
        if (!enabled || !ticket.matches(source, entry.slot, receipt)) {
            picker.clear(ticket)
            return@LaunchedEffect
        }
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            val destination = ticket.claim(unlocked()) ?: return@repeatOnLifecycle
            fun current() = lifecycle.currentState == Lifecycle.State.RESUMED && unlocked() &&
                picker.request === ticket && ticket.current(connection)
            try {
                if (!current()) return@repeatOnLifecycle
                notice = null
                val outcome = exportWorkReference(connection, resolver, ticket, entry, destination, ::current)
                if (outcome != null && current()) notice = outcome
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (current()) notice = R.string.personal_uia_work_export_failed
            } finally {
                picker.clear(ticket)
            }
        }
    }
    if (receipt != null && connection.personalUiaWorkExportCurrent(source, entry)) {
        OutlinedButton(enabled = enabled && ticket == null, onClick = {
            if (lifecycle.currentState == Lifecycle.State.RESUMED && unlocked() &&
                connection.personalUiaWorkExportCurrent(source, entry) && picker.begin(source, entry.slot, receipt)
            ) {
                try {
                    chooseFile()
                } catch (_: Exception) {
                    picker.finish(null) { false }
                    notice = R.string.personal_uia_work_export_failed
                }
            }
        }) { Text(stringResource(R.string.personal_uia_work_export)) }
    }
    notice?.let { Text(stringResource(it)) }
}

private suspend fun exportWorkReference(
    connection: HarwConnection,
    resolver: ContentResolver,
    ticket: WorkExportTicket,
    entry: PersonalUiaEntry,
    destination: Uri,
    current: () -> Boolean,
): Int? {
    val document = connection.exportPersonalUiaWorkReference(ticket.source, entry)
        ?: return R.string.personal_uia_work_export_failed
    try {
        if (!current()) return null
        val written = writeWorkReference(document, { withContext(Dispatchers.Main.immediate) { current() } }) {
            resolver.openOutputStream(destination, "wt")
        }
        return R.string.personal_uia_work_export_done.takeIf { written }
    } finally {
        document.fill(0)
    }
}

// Recheck PIN, foreground, route and receipt on both sides of the provider call.
internal suspend fun writeWorkReference(
    document: ByteArray,
    current: suspend () -> Boolean,
    open: () -> OutputStream?,
): Boolean = withContext(Dispatchers.IO) {
    ensureActive()
    if (!current()) return@withContext false
    requireNotNull(open()).use { stream ->
        ensureActive()
        if (!current()) return@withContext false
        stream.write(document)
    }
    true
}
