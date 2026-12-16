package dev.harw.mobile

import android.content.ContentResolver
import android.net.Uri
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.key
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import java.io.InputStream
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.isActive
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityState
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityStatus

private const val MaxActivityReferenceBytes = 4096

// A nullable reference represents a real slot with no previously selected job.
internal typealias PersonalUiaJobPicker = PersonalUiaDocumentPicker<MobilePersonalUiaActivityReference?, Uri>
internal typealias PersonalUiaJobRequest = PersonalUiaDocumentRequest<MobilePersonalUiaActivityReference?, Uri>

internal fun PersonalUiaJobRequest.currentJob(connection: HarwConnection): Boolean {
    val selected = connection.personalUiaSelections.value.selected ?: return false
    return matches(personalUiaSource(connection.state.value), selected.slot, selected.activity) &&
        connection.personalUiaActivityReferenceCurrent(source, selected)
}

internal fun readPersonalUiaActivityReference(input: InputStream): ByteArray {
    val bytes = ByteArray(MaxActivityReferenceBytes + 1)
    try {
        var size = 0
        while (size < bytes.size) {
            val count = input.read(bytes, size, bytes.size - size)
            if (count < 0) break
            require(count > 0) { "Empty read from activity reference" }
            size += count
        }
        require(size in 1..MaxActivityReferenceBytes) { "Invalid activity reference size" }
        return bytes.copyOf(size)
    } finally {
        bytes.fill(0)
    }
}

// The content provider can block during either open or read. Keep bytes in this
// scope until the verified visit accepts them, even on coroutine cancellation.
internal suspend fun <T : Any> importPersonalUiaJobDocument(
    current: suspend () -> Boolean,
    open: () -> InputStream?,
    accept: suspend (ByteArray) -> T?,
): T? = withContext(Dispatchers.IO) {
    ensureActive()
    if (!current()) return@withContext null
    requireNotNull(open()).use { stream ->
        ensureActive()
        if (!current()) return@withContext null
        val document = readPersonalUiaActivityReference(stream)
        try {
            ensureActive()
            if (current()) accept(document) else null
        } finally {
            document.fill(0)
        }
    }
}

private class ActivityRead(
    val source: PersonalUiaSource,
    val entry: PersonalUiaEntry,
    val document: Uri? = null,
    val reauthorize: Boolean = false,
) {
    val anchor = entry.activityAnchor(source)
}

@Composable
internal fun PersonalUiaActivityPanel(
    connection: HarwConnection,
    source: PersonalUiaSource?,
    entry: PersonalUiaEntry?,
    enabled: Boolean,
    picker: PersonalUiaJobPicker,
    chooseFile: () -> Unit,
    unlocked: () -> Boolean,
    onProtectActivity: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val resolver = LocalContext.current.contentResolver
    val ticket = picker.request
    var read by remember(connection, source, entry?.slot) { mutableStateOf<ActivityRead?>(null) }
    var observation by remember(connection, source, entry?.slot) {
        mutableStateOf<PersonalUiaActivityObservation<MobilePersonalUiaActivityReference>?>(null)
    }
    var failed by remember(connection, source, entry?.slot) {
        mutableStateOf<PersonalUiaActivityAnchor<MobilePersonalUiaActivityReference>?>(null)
    }
    val currentEnabled by rememberUpdatedState(enabled)
    val anchor = if (source != null) entry?.activityAnchor(source) else null
    LaunchedEffect(lifecycle, ticket, ticket?.document, source, entry?.slot, entry?.activity, enabled) {
        if (ticket == null || ticket.document == null) return@LaunchedEffect
        if (!enabled || source == null || entry == null || !ticket.matches(source, entry.slot, entry.activity)) {
            picker.clear(ticket)
            return@LaunchedEffect
        }
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            val uri = ticket.claim(unlocked()) ?: return@repeatOnLifecycle
            try {
                if (currentEnabled && read == null && picker.request === ticket && ticket.currentJob(connection)) {
                    onProtectActivity()
                    read = ActivityRead(source, entry, uri)
                }
            } finally {
                picker.clear(ticket)
            }
        }
    }
    DisposableEffect(lifecycle, connection, source, entry?.slot) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                read = null
                observation = null
                failed = null
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            read = null
        }
    }
    LaunchedEffect(lifecycle, connection, read, enabled) {
        if (!enabled) {
            read = null
            observation = null
            failed = null
            return@LaunchedEffect
        }
        val pending = read ?: return@LaunchedEffect
        var started = false
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            if (started) return@repeatOnLifecycle
            started = true
            val attempt = currentCoroutineContext()
            fun stillReading() = attempt.isActive && currentEnabled && read === pending && unlocked() &&
                lifecycle.currentState == Lifecycle.State.RESUMED
            fun current() = stillReading() && connection.personalUiaActivityReferenceCurrent(pending.source, pending.entry)
            try {
                if (!current()) return@repeatOnLifecycle
                observation = null
                failed = null
                val result = readActivity(connection, resolver, pending, ::stillReading)
                if (stillReading()) observation = result
                if (current() && result == null) failed = pending.anchor
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (current()) failed = pending.anchor
            } finally {
                if (read === pending) read = null
            }
        }
    }
    if (entry == null) return
    val selected = enabled && source != null && connection.personalUiaActivityReferenceCurrent(source, entry)
    val available = selected && read == null && ticket == null
    OutlinedButton(enabled = available, onClick = {
        if (source != null && unlocked() && lifecycle.currentState == Lifecycle.State.RESUMED &&
            currentEnabled && read == null && connection.personalUiaActivityReferenceCurrent(source, entry) &&
            picker.begin(source, entry.slot, entry.activity)
        ) {
            onProtectActivity()
            try {
                chooseFile()
            } catch (_: Exception) {
                picker.finish(null) { false }
                failed = anchor
            }
        }
    }) { Text(stringResource(R.string.personal_uia_activity_import)) }
    if (entry.activity != null) {
        OutlinedButton(enabled = available, onClick = {
            if (source != null && connection.personalUiaActivityReferenceCurrent(source, entry)) {
                onProtectActivity()
                read = ActivityRead(source, entry)
            }
        }) { Text(stringResource(R.string.personal_uia_activity_check)) }
        OutlinedButton(enabled = available, onClick = {
            if (source != null && connection.personalUiaActivityReferenceCurrent(source, entry)) {
                onProtectActivity()
                read = ActivityRead(source, entry, reauthorize = true)
            }
        }) { Text(stringResource(R.string.personal_uia_activity_reauthorize)) }
    }
    if (selected && read?.anchor?.matches(anchor) == true) {
        Text(stringResource(R.string.personal_uia_activity_checking))
    }
    if (available && failed?.matches(anchor) == true) Text(stringResource(R.string.personal_uia_activity_failed_read))
    observation?.let { result ->
        val status = result.visible(available, anchor) ?: return@let
        ActivityStatusText(status)
        if (source != null && status.completionNotice() != null) {
            key(connection, source, entry.slot, result) {
                CompletionNotice(connection, source, entry, result)
            }
        }
    }
}

@Composable
private fun CompletionNotice(
    connection: HarwConnection,
    source: PersonalUiaSource,
    entry: PersonalUiaEntry,
    result: PersonalUiaActivityObservation<MobilePersonalUiaActivityReference>,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    var acknowledge by remember { mutableStateOf(false) }
    var unread by remember { mutableStateOf(false) }
    var unavailable by remember { mutableStateOf(false) }
    fun current() = lifecycle.currentState == Lifecycle.State.RESUMED &&
        connection.personalUiaActivityReferenceCurrent(source, entry)

    LaunchedEffect(acknowledge) {
        if (!current()) return@LaunchedEffect
        val seen = connection.personalUiaCompletionSeen(source, entry, result, acknowledge)
        if (!current()) return@LaunchedEffect
        unread = seen == false
        unavailable = seen == null
    }
    if (unread) {
        StatusMessage(stringResource(R.string.personal_uia_activity_review_notice))
        OutlinedButton(enabled = !acknowledge, onClick = {
            if (current()) acknowledge = true
        }) { Text(stringResource(R.string.personal_uia_activity_mark_read)) }
    } else if (unavailable) {
        Text(stringResource(R.string.personal_uia_activity_read_marker_unavailable))
    }
}

private suspend fun readActivity(
    connection: HarwConnection,
    resolver: ContentResolver,
    pending: ActivityRead,
    stillReading: () -> Boolean,
): PersonalUiaActivityObservation<MobilePersonalUiaActivityReference>? {
    val uri = pending.document
    if (uri == null) {
        return connection.readSavedPersonalUiaActivity(pending.source, pending.entry, pending.reauthorize, stillReading)
    }

    fun current() = stillReading() && connection.personalUiaActivityReferenceCurrent(pending.source, pending.entry)
    val visit = connection.reopenPersonalUiaVisit(pending.source, pending.entry, activityOnly = true) ?: return null
    return try {
        // Reopening can verify a newer configuration or coordinator. An import
        // belongs only to the selection that originally opened the picker.
        if (!current() || visit.reference()?.use { it.sameReference(pending.entry.reference) } != true) return null
        val reference = importPersonalUiaJobDocument(
            current = { withContext(Dispatchers.Main.immediate) { current() } },
            open = { resolver.openInputStream(uri) },
        ) { document ->
            withContext(Dispatchers.Main.immediate) {
                if (current()) visit.importActivity(document) else null
            }
        } ?: return null
        if (!current()) return null
        val result = visit.activity(reference) ?: return null
        if (!current() || !connection.replacePersonalUiaActivity(pending.source, pending.entry, reference)) return null
        PersonalUiaActivityObservation(pending.entry.activityAnchor(pending.source, reference), result)
    } finally {
        visit.retire()
    }
}

@Composable
private fun ActivityStatusText(observed: MobilePersonalUiaActivityStatus) {
    val label = when (observed.state) {
        MobilePersonalUiaActivityState.PENDING -> R.string.personal_uia_activity_pending
        MobilePersonalUiaActivityState.READY -> R.string.personal_uia_activity_ready
        MobilePersonalUiaActivityState.RUNNING -> R.string.personal_uia_activity_running
        MobilePersonalUiaActivityState.OUTCOME_UNKNOWN -> R.string.personal_uia_activity_outcome_unknown
        MobilePersonalUiaActivityState.BLOCKED -> R.string.personal_uia_activity_blocked
        MobilePersonalUiaActivityState.COMPLETED -> R.string.personal_uia_activity_completed
        MobilePersonalUiaActivityState.FAILED -> R.string.personal_uia_activity_failed
        MobilePersonalUiaActivityState.TIMED_OUT -> R.string.personal_uia_activity_timed_out
        MobilePersonalUiaActivityState.CANCELLED -> R.string.personal_uia_activity_cancelled
    }
    val source = when (observed.kind) {
        MobilePersonalUiaActivityKind.INTENT_CYCLE -> R.string.personal_uia_activity_cycle_status
        MobilePersonalUiaActivityKind.WORK_DRIVER -> R.string.personal_uia_activity_work_driver_status
    }
    Text(stringResource(source, stringResource(label)))
    observed.workDriver?.let { work ->
        Text(stringResource(R.string.personal_uia_activity_work_driver_reference, work.displayCode, work.jobRevision.toString()))
        work.attemptEpoch?.let { attempt ->
            Text(stringResource(R.string.personal_uia_activity_work_driver_attempt, attempt.toString()))
        }
    }
    Text(stringResource(R.string.personal_uia_activity_updated, observed.updatedAt))
    observed.verifiedCriteria?.let { count ->
        Text(stringResource(R.string.personal_uia_activity_verified_criteria, count.toLong()))
        if (observed.requiresOwnerAcceptance) {
            Text(stringResource(R.string.personal_uia_activity_owner_acceptance))
        }
    }
}
