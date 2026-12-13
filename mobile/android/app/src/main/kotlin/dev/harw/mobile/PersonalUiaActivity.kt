package dev.harw.mobile

import android.net.Uri
import androidx.activity.compose.rememberLauncherForActivityResult
import androidx.activity.result.contract.ActivityResultContracts
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.platform.LocalContext
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityState
import uniffi.harw_mobile_ffi.MobilePersonalUiaActivityStatus

private class ActivityRead(
    val source: PersonalUiaSource,
    val entry: PersonalUiaEntry,
    val document: Uri? = null,
    val reauthorize: Boolean = false,
)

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
    var read by remember(source, entry?.slot) { mutableStateOf<ActivityRead?>(null) }
    var status by remember(source, entry?.slot) { mutableStateOf<MobilePersonalUiaActivityStatus?>(null) }
    var failed by remember(source, entry?.slot) { mutableStateOf(false) }
    val launcher = rememberLauncherForActivityResult(ActivityResultContracts.OpenDocument()) { uri ->
        val pending = picker
        picker = null
        if (uri != null && pending != null && pending.source == source && pending.entry.slot === entry?.slot &&
            connection.personalUiaActivityCurrent(pending.source, pending.entry)
        ) read = ActivityRead(pending.source, pending.entry, uri)
    }
    DisposableEffect(lifecycle, source, entry?.slot) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                status = null
                failed = false
            }
        }
        lifecycle.addObserver(observer)
        onDispose { lifecycle.removeObserver(observer) }
    }
    LaunchedEffect(lifecycle, read, enabled) {
        if (!enabled) {
            read = null
            status = null
            failed = false
            return@LaunchedEffect
        }
        val pending = read ?: return@LaunchedEffect
        var started = false
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            fun current() = read === pending && lifecycle.currentState == Lifecycle.State.RESUMED &&
                connection.personalUiaActivityCurrent(pending.source, pending.entry)
            if (started || !current()) return@repeatOnLifecycle
            started = true
            status = null
            failed = false
            try {
                if (pending.document == null) {
                    val result = connection.readSavedPersonalUiaActivity(pending.source, pending.entry, pending.reauthorize)
                    if (current()) status = result
                } else {
                    val visit = connection.reopenPersonalUiaVisit(pending.source, pending.entry, activityOnly = true)
                    if (visit != null) {
                        try {
                            val document = withContext(Dispatchers.IO) {
                                requireNotNull(resolver.openInputStream(pending.document)).use(::readPersonalUiaSelection)
                            }
                            val reference = try { visit.importActivity(document) } finally { document.fill(0) }
                            val result = reference?.let { visit.activity(it) }
                            if (current() && result != null) {
                                connection.rememberPersonalUiaActivity(pending.source, pending.entry, reference)
                                status = result
                            }
                        } finally {
                            visit.retire()
                        }
                    }
                }
                if (current() && status == null) failed = true
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (current()) failed = true
            } finally {
                if (read === pending) read = null
            }
        }
    }
    if (entry == null) return
    val available = enabled && source != null && read == null && picker == null
    OutlinedButton(enabled = available, onClick = {
        if (source != null && connection.personalUiaActivityCurrent(source, entry)) {
            onProtectActivity()
            picker = ActivityRead(source, entry)
            launcher.launch(arrayOf("application/json", "text/plain", "application/octet-stream"))
        }
    }) { Text(stringResource(R.string.personal_uia_activity_import)) }
    if (entry.activity != null) {
        OutlinedButton(enabled = available, onClick = {
            if (source != null && connection.personalUiaActivityCurrent(source, entry)) {
                onProtectActivity()
                read = ActivityRead(source, entry)
            }
        }) { Text(stringResource(R.string.personal_uia_activity_check)) }
    }
    if (entry.activity != null) {
        OutlinedButton(enabled = available, onClick = {
            if (source != null && connection.personalUiaActivityCurrent(source, entry)) {
                onProtectActivity()
                read = ActivityRead(source, entry, reauthorize = true)
            }
        }) { Text(stringResource(R.string.personal_uia_activity_reauthorize)) }
    }
    if (read != null) Text(stringResource(R.string.personal_uia_activity_checking))
    if (failed) Text(stringResource(R.string.personal_uia_activity_failed_read))
    status?.let { observed ->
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
        Text(stringResource(label))
        Text(stringResource(R.string.personal_uia_activity_updated, observed.updatedAt))
        observed.verifiedCriteria?.let { count ->
            Text(stringResource(R.string.personal_uia_activity_verified_criteria, count.toLong()))
            if (observed.requiresOwnerAcceptance) {
                Text(stringResource(R.string.personal_uia_activity_owner_acceptance))
            }
        }
    }
}
