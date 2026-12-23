package dev.harw.mobile

import android.net.Uri
import android.os.SystemClock
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import java.io.InputStream
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.runInterruptible
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalDocumentKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection
import uniffi.harw_mobile_ffi.personalDocumentDraft

private const val SelectionLifetimeMs = 5 * 60 * 1000L

/** Only a temporary URI can survive the Android picker. No raw bytes, file
 * path, submit proof or draft survive a backgrounded visit. */
internal class PersonalDocumentTicket(
    val source: PersonalUiaSource,
    private val slot: Any,
    private val selection: MobilePersonalUiaSelection,
    val kind: MobilePersonalDocumentKind,
) : AutoCloseable {
    private val expires = SystemClock.elapsedRealtime() + SelectionLifetimeMs
    private var closed = false
    var uri by mutableStateOf<Uri?>(null)
        internal set

    fun remaining() = (expires - SystemClock.elapsedRealtime()).coerceAtLeast(0)

    fun current(connection: HarwConnection): Boolean {
        if (closed || remaining() == 0L || !connection.personalUiaSourceCurrent(source)) return false
        val owner = connection.personalUiaSelections.value.selected ?: return false
        return owner.slot === slot && runCatching { selection.sameReference(owner.reference) }.getOrDefault(false)
    }

    override fun close() {
        if (!closed) {
            closed = true
            uri = null
            selection.close()
        }
    }
}

internal fun personalDocumentProviderAllowed(authority: String?, app: String): Boolean =
    !authority.isNullOrBlank() && '@' !in authority && '%' !in authority &&
        !authority.equals(app, ignoreCase = true) && !authority.startsWith("$app.", ignoreCase = true)

internal class PersonalDocumentPicker {
    var ticket by mutableStateOf<PersonalDocumentTicket?>(null)
        private set

    // A canceled or stale Activity result must be consumed before a new launch.
    private var awaitingResult = false

    fun begin(ticket: PersonalDocumentTicket, launch: (Array<String>) -> Unit): Boolean {
        if (awaitingResult || this.ticket != null) {
            ticket.close()
            return false
        }
        this.ticket = ticket
        awaitingResult = true
        return try {
            launch(when (ticket.kind) {
                MobilePersonalDocumentKind.FILE -> arrayOf("*/*")
                MobilePersonalDocumentKind.IMAGE -> arrayOf("image/jpeg", "image/png")
                MobilePersonalDocumentKind.TEXT -> arrayOf("text/plain")
            })
            true
        } catch (_: Exception) {
            awaitingResult = false
            clear(ticket)
            false
        }
    }

    fun finish(document: Uri?, connection: HarwConnection, applicationId: String) {
        if (!awaitingResult) return
        awaitingResult = false
        val pending = ticket ?: return
        if (document?.scheme != "content" || !personalDocumentProviderAllowed(document.authority, applicationId) ||
            !pending.current(connection)
        ) clear(pending) else pending.uri = document
    }

    fun clear(expected: PersonalDocumentTicket) {
        if (expected === ticket) {
            ticket = null
            expected.close()
        }
    }
}

/** The document has more bytes than the caller accepts. */
internal class PersonalDocumentTooLarge : IllegalArgumentException()

/** At most limit + 1 bytes are requested. An oversized selection is never
 * truncated into a different, apparently complete document. */
internal fun readPersonalDocument(input: InputStream, limit: Int): ByteArray {
    require(limit in 1..8 * 1024 * 1024)
    val storage = ByteArray(limit + 1)
    try {
        var count = 0
        while (count <= limit) {
            if (Thread.currentThread().isInterrupted) throw InterruptedException()
            val n = input.read(storage, count, storage.size - count)
            if (n < 0) break
            require(n > 0 && n <= storage.size - count)
            count += n
        }
        if (count > limit) throw PersonalDocumentTooLarge()
        require(count > 0)
        return storage.copyOf(count)
    } finally {
        storage.fill(0)
    }
}

@Composable
internal fun PendingPersonalDocument(picker: PersonalDocumentPicker) {
    val ticket = picker.ticket ?: return
    if (ticket.uri == null) return
    LaunchedEffect(ticket) {
        delay(ticket.remaining())
        picker.clear(ticket)
    }
    Text(
        stringResource(R.string.personal_document_waiting),
        style = MaterialTheme.typography.bodyMedium,
    )
    TextButton(onClick = { picker.clear(ticket) }) {
        Text(stringResource(R.string.personal_document_discard))
    }
}

private fun MobilePersonalDocumentKind.label(): Int = when (this) {
    MobilePersonalDocumentKind.FILE -> R.string.personal_document_file
    MobilePersonalDocumentKind.IMAGE -> R.string.personal_document_image
    MobilePersonalDocumentKind.TEXT -> R.string.personal_document_text
}

@Composable
internal fun PersonalDocumentControls(
    picker: PersonalDocumentPicker,
    connection: HarwConnection,
    source: PersonalUiaSource,
    visit: PersonalUiaAccess,
    permit: PersonalUiaComposerPermit,
    active: () -> Boolean,
    protect: () -> Unit,
    launchPicker: (Array<String>) -> Unit,
) {
    val resolver = LocalContext.current.contentResolver
    val scope = rememberCoroutineScope()
    var expanded by remember(permit) { mutableStateOf(false) }
    var reading by remember(permit) { mutableStateOf(false) }
    var failed by remember(permit) { mutableStateOf(false) }
    val ticket = picker.ticket
    fun live() = !permit.invalidated && !permit.used && active() &&
        visit.presents(source, connection.personalUiaSelections.value.selected) &&
        connection.personalUiaSourceCurrent(source)
    if (failed) Text(stringResource(R.string.personal_document_failed), color = MaterialTheme.colorScheme.error)

    if (ticket == null) {
        // The message has its own button for files then.
        if (permit.draft.isNotEmpty() || PersonalUiaFileDrafts.offers(visit)) return
        TextButton(onClick = { expanded = !expanded }, enabled = !reading) {
            Text(stringResource(R.string.personal_document_add))
        }
        if (!expanded) return
        Text(stringResource(R.string.personal_document_privacy), style = MaterialTheme.typography.bodyMedium)
        MobilePersonalDocumentKind.entries.forEach { kind ->
            OutlinedButton(onClick = {
                if (!live() || permit.draft.isNotEmpty() || reading) return@OutlinedButton
                val slot = connection.personalUiaSelections.value.selectedSlot ?: return@OutlinedButton
                protect()
                val choice = visit.reference() ?: return@OutlinedButton
                failed = !picker.begin(PersonalDocumentTicket(source, slot, choice, kind), launchPicker)
            }) { Text(stringResource(kind.label())) }
        }
        return
    }

    val uri = ticket.uri ?: return
    if (!ticket.current(connection)) return
    Text(stringResource(R.string.personal_document_privacy), style = MaterialTheme.typography.bodyMedium)
    Text(stringResource(ticket.kind.label()))
    OutlinedButton(enabled = !reading, onClick = {
        val existing = permit.draft
        fun valid() = picker.ticket === ticket && ticket.uri == uri && permit.draft == existing &&
            live() && ticket.current(connection)
        if (reading || !valid()) return@OutlinedButton
        protect()
        reading = true
        failed = false
        scope.launch {
            try {
                val draft = withContext(Dispatchers.IO) {
                    if (!withContext(Dispatchers.Main.immediate) { valid() }) return@withContext null
                    val limit = if (ticket.kind == MobilePersonalDocumentKind.TEXT) 2048 else 8 * 1024 * 1024
                    val bytes = runInterruptible {
                        requireNotNull(resolver.openInputStream(uri)).use { readPersonalDocument(it, limit) }
                    }
                    try {
                        ensureActive()
                        personalDocumentDraft(ticket.kind, bytes, existing)
                    } finally {
                        bytes.fill(0)
                    }
                }
                if (valid()) {
                    failed = draft == null || !permit.acceptDocument(existing, draft)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (valid()) failed = true
            } finally {
                reading = false
                picker.clear(ticket)
            }
        }
    }) { Text(stringResource(R.string.personal_document_review)) }
}
