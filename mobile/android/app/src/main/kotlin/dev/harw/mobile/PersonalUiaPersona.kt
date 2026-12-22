package dev.harw.mobile

import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.res.stringResource
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileException

/** Receipt and job updates rebuild the entry without replacing its verified selection. */
internal class PersonalUiaPersonaSelection(private val slot: Any, private val reference: Any) {
    override fun equals(other: Any?) = other is PersonalUiaPersonaSelection &&
        slot === other.slot && reference === other.reference

    override fun hashCode() = 31 * System.identityHashCode(slot) + System.identityHashCode(reference)
}

private fun PersonalUiaEntry.personaSelection(expected: PersonalUiaSource) =
    if (source == expected) PersonalUiaPersonaSelection(slot, reference) else null

/** One user-initiated read for this foreground visit. Never saved or refreshed on resume. */
internal class PersonalUiaPersonaCheck {
    private var operation by mutableStateOf<Job?>(null)
    val busy get() = operation != null
    var revision by mutableStateOf<ULong?>(null)
        private set
    var failure by mutableStateOf<Int?>(null)
        private set

    fun clear() {
        operation?.cancel()
        operation = null
        revision = null
        failure = null
    }

    suspend fun read(current: () -> Boolean, fetch: suspend () -> ULong?) {
        if (busy || !current()) return
        val job = currentCoroutineContext().job
        job.ensureActive()
        operation = job
        revision = null
        failure = null
        try {
            val value = fetch()
            job.ensureActive()
            if (current()) {
                revision = value
                if (value == null) failure = R.string.personal_uia_persona_unavailable
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            if (job.isActive && current()) {
                failure = if (error is MobileException.Denied) R.string.personal_uia_persona_denied
                else R.string.personal_uia_persona_unavailable
            }
        } finally {
            if (operation === job) operation = null
        }
    }
}

@Composable
internal fun PersonalUiaPersonaAction(
    connection: HarwConnection,
    source: PersonalUiaSource,
    entry: PersonalUiaEntry,
    access: PersonalUiaAccess,
    idle: () -> Boolean,
    currentVisit: () -> Boolean,
    onProtect: () -> Unit,
) {
    val selection = entry.personaSelection(source) ?: return
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val scope = rememberCoroutineScope()
    val check = remember(lifecycle, connection, source, selection, access) { PersonalUiaPersonaCheck() }
    fun current() = lifecycle.currentState == Lifecycle.State.RESUMED && currentVisit() &&
        connection.personalUiaSelections.value.selected?.personaSelection(source) == selection &&
        connection.personalUiaActivityCurrent(source, entry)

    DisposableEffect(lifecycle, check) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) check.clear()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            check.clear()
        }
    }
    if (!current()) return
    TextButton(enabled = idle() && !check.busy, onClick = {
        if (idle() && current() && !check.busy) {
            onProtect()
            scope.launch(start = CoroutineStart.UNDISPATCHED) {
                check.read(::current) { access.personaRevision(entry) }
            }
        }
    }) { Text(stringResource(R.string.personal_uia_persona_check)) }
    PersonalUiaPersonaResult(check)
}

/** The outcome of one read. Only a confirmed zero is the installed original. */
@Composable
internal fun PersonalUiaPersonaResult(check: PersonalUiaPersonaCheck) {
    val version = check.revision
    val failure = check.failure
    val message = when {
        check.busy -> stringResource(R.string.personal_uia_persona_checking)
        failure != null -> stringResource(failure)
        version == 0uL -> stringResource(R.string.personal_uia_persona_original)
        version != null -> stringResource(R.string.personal_uia_persona_version, version.toString())
        else -> null
    }
    if (message != null) Text(message, style = MaterialTheme.typography.bodyMedium)
}
