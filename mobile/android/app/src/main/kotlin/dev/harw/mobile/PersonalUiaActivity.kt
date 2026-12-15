package dev.harw.mobile

import android.content.ContentResolver
import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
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
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityKind
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityReference
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityState
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityStatus

private const val MaxActivityReferenceBytes = 4096

internal fun readPersonalUiaActivityReference(input: InputStream): ByteArray {
    val bytes = ByteArray(MaxActivityReferenceBytes + 1)
    var size = 0
    while (size < bytes.size) {
        val count = input.read(bytes, size, bytes.size - size)
        if (count < 0) break
        require(count > 0) { "Empty read from activity reference" }
        size += count
    }
    require(size in 1..MaxActivityReferenceBytes) { "Invalid activity reference size" }
    return bytes.copyOf(size)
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
    onProtectActivity: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val resolver = LocalContext.current.contentResolver
    var picker by remember { mutableStateOf<ActivityRead?>(null) }
    var read by remember(connection, source, entry?.slot) { mutableStateOf<ActivityRead?>(null) }
    var observation by remember(connection, source, entry?.slot) {
        mutableStateOf<PersonalUiaActivityObservation<MobilePersonalUiaActivityReference>?>(null)
    }
    var failed by remember(connection, source, entry?.slot) {
        mutableStateOf<PersonalUiaActivityAnchor<MobilePersonalUiaActivityReference>?>(null)
    }
    val currentEnabled by rememberUpdatedState(enabled)
    val anchor = if (source != null) entry?.activityAnchor(source) else null
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val pending = picker
        picker = null
        if (uri != null && enabled && pending != null && pending.anchor.matches(anchor) &&
            connection.personalUiaActivityReferenceCurrent(pending.source, pending.entry)
        ) read = ActivityRead(pending.source, pending.entry, uri)
    }
    DisposableEffect(lifecycle, connection, source, entry?.slot) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                observation = null
                failed = null
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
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
            fun stillReading() = currentEnabled && read === pending && lifecycle.currentState == Lifecycle.State.RESUMED
            fun current() = stillReading() && connection.personalUiaActivityReferenceCurrent(pending.source, pending.entry)
            try {
                if (!current()) return@repeatOnLifecycle
                observation = null
                failed = null
                observation = readActivity(connection, resolver, pending, ::stillReading)
                if (current() && observation == null) failed = pending.anchor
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
    val available = selected && read == null && picker == null
    OutlinedButton(enabled = available, onClick = {
        if (source != null && connection.personalUiaActivityReferenceCurrent(source, entry)) {
            onProtectActivity()
            picker = ActivityRead(source, entry)
            launcher.launch(arrayOf("application/json", "text/plain", "application/octet-stream"))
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
        if (!current()) return null
        val document = withContext(Dispatchers.IO) {
            requireNotNull(resolver.openInputStream(uri)).use(::readPersonalUiaActivityReference)
        }
        val reference = try {
            if (!current()) return null
            visit.importActivity(document)
        } finally {
            document.fill(0)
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
