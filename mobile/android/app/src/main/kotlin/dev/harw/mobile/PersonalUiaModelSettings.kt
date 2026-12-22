package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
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
import uniffi.harw_mobile_ffi.MobilePersonalUiaModelChoice
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettings
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as SettingsStatus

/** Keep only this foreground visit's approved options and one explicit review.
 * A write consumes the native review even if the host reply is interrupted. */
internal class PersonalUiaSettingsSession {
    private var operation by mutableStateOf<Job?>(null)
    val busy get() = operation != null
    var visible by mutableStateOf(false)
        private set
    var data by mutableStateOf<MobilePersonalUiaSettings?>(null)
        private set
    var selected by mutableStateOf<Int?>(null)
        private set
    var status by mutableStateOf<SettingsStatus?>(null)
        private set

    private fun release() {
        data?.review?.close()
        data = null
        selected = null
    }

    fun clear() {
        operation?.cancel()
        operation = null
        release()
        status = null
        visible = false
    }

    fun choose(index: Int?) {
        val options = data ?: return
        if (busy || (index != null && (index !in options.choices.indices || options.choices[index] == options.current))) return
        selected = index
    }

    suspend fun read(current: () -> Boolean, fetch: suspend () -> MobilePersonalUiaSettings?) {
        if (busy || visible || !current()) return
        val job = currentCoroutineContext().job
        job.ensureActive()
        operation = job
        visible = true
        var reply: MobilePersonalUiaSettings? = null
        try {
            reply = fetch()
            job.ensureActive()
            if (!current()) return
            status = reply?.status ?: SettingsStatus.UNAVAILABLE
            if (reply?.status == SettingsStatus.READY) {
                if (reply.review == null || reply.configRevision == null) {
                    status = SettingsStatus.UNAVAILABLE
                } else {
                    data = reply
                    reply = null
                }
            }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            if (job.isActive && current()) status = SettingsStatus.UNAVAILABLE
        } finally {
            reply?.review?.close()
            if (operation === job) {
                operation = null
                if (!current()) clear()
            }
        }
    }

    suspend fun apply(
        current: () -> Boolean,
        allowed: () -> Boolean,
        change: suspend (MobilePersonalUiaSettings, UInt) -> SettingsStatus,
    ) {
        val options = data ?: return
        val index = selected ?: return
        if (!visible || busy || options.review == null || !current() || !allowed() ||
            index !in options.choices.indices || options.choices[index] == options.current
        ) return
        val job = currentCoroutineContext().job
        job.ensureActive()
        operation = job
        try {
            val result = change(options, index.toUInt())
            job.ensureActive()
            if (current()) status = result
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            if (current() && job.isActive) status = SettingsStatus.UNCONFIRMED
        } finally {
            if (operation === job) {
                operation = null
                release()
                if (!current()) clear()
            }
        }
    }
}

internal fun personalSettingsNotice(status: SettingsStatus): Int = when (status) {
    SettingsStatus.READY -> R.string.personal_uia_settings_title
    SettingsStatus.APPLIED -> R.string.personal_uia_settings_applied
    SettingsStatus.UNSUPPORTED -> R.string.personal_uia_settings_unsupported
    SettingsStatus.DENIED -> R.string.personal_uia_settings_denied
    SettingsStatus.REVOKED -> R.string.personal_uia_settings_revoked
    SettingsStatus.BUSY -> R.string.personal_uia_settings_busy
    SettingsStatus.UNAVAILABLE -> R.string.personal_uia_settings_unavailable
    SettingsStatus.REFRESH_REQUIRED -> R.string.personal_uia_settings_stale
    SettingsStatus.UNCONFIRMED -> R.string.personal_uia_settings_unconfirmed
}

internal fun personalSettingsRetire(status: SettingsStatus?): Boolean = when (status) {
    SettingsStatus.APPLIED, SettingsStatus.UNCONFIRMED, SettingsStatus.REFRESH_REQUIRED, SettingsStatus.REVOKED -> true
    else -> false
}

@Composable
internal fun PersonalUiaModelSettings(
    connection: HarwConnection,
    source: PersonalUiaSource,
    entry: PersonalUiaEntry,
    access: PersonalUiaAccess,
    displayName: String,
    idle: () -> Boolean,
    currentVisit: () -> Boolean,
    canChange: () -> Boolean,
    onProtect: () -> Unit,
    onRetire: (Int) -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val session = remember(connection, source, access, entry.slot, entry.reference) { PersonalUiaSettingsSession() }
    fun current() = lifecycle.currentState == Lifecycle.State.RESUMED && currentVisit() &&
        connection.personalUiaActivityCurrent(source, entry) &&
        connection.personalUiaSelections.value.selected?.reference === entry.reference &&
        access.presentation()?.displayName == displayName
    fun retireIfNeeded() {
        val status = session.status ?: return
        if (current() && personalSettingsRetire(status)) onRetire(personalSettingsNotice(status))
    }
    DisposableEffect(session, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) session.clear()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            session.clear()
        }
    }
    PersonalUiaOwnerReviews(
        access, entry, displayName, source.profile.serverNodeId, ::current,
        idle = { idle() && !session.visible && !session.busy },
        canChange = canChange, onProtect = onProtect, onRetire = onRetire,
    )
    PersonalUiaWorkbench(
        access, entry, displayName, source.profile.serverNodeId, ::current,
        idle = { idle() && !session.visible && !session.busy },
        onProtect = onProtect, onRetire = onRetire,
    )
    PersonalUiaManagement(
        access, entry, displayName, source.profile.serverNodeId, ::current,
        idle = { idle() && !session.visible && !session.busy },
        canChange = canChange, onProtect = onProtect, onRetire = onRetire,
    )
    OutlinedButton(enabled = idle() && !session.busy, onClick = {
        if (idle() && current()) {
            onProtect()
            jobs.launch(start = CoroutineStart.UNDISPATCHED) {
                session.read(::current) { access.modelSettings(entry) }
                retireIfNeeded()
            }
        }
    }) { Text(stringResource(R.string.personal_uia_settings_title)) }
    if (!session.visible || !current()) return
    val data = session.data
    val index = session.selected
    val proposed = index?.let { data?.choices?.getOrNull(it) }
    fun dismiss() {
        if (session.busy && data != null) return
        if (index != null) session.choose(null) else session.clear()
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        title = { Text(displayName) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text(stringResource(R.string.personal_uia_settings_coordinator, source.profile.serverNodeId))
                if (data == null) {
                    Text(stringResource(session.status?.let(::personalSettingsNotice) ?: R.string.personal_uia_settings_loading))
                } else {
                    Text(stringResource(R.string.personal_uia_settings_revision, data.configRevision.toString()))
                    Text(stringResource(R.string.personal_uia_settings_current), style = MaterialTheme.typography.titleSmall)
                    data.current?.let { PersonalModelLabel(it) } ?: Text(stringResource(R.string.personal_uia_settings_unset))
                    if (proposed != null) {
                        Text(stringResource(R.string.personal_uia_settings_review), style = MaterialTheme.typography.titleSmall)
                        PersonalModelLabel(proposed)
                        Text(stringResource(R.string.personal_uia_settings_scope))
                    } else {
                        if (data.choices.none { it != data.current }) Text(stringResource(R.string.personal_uia_settings_empty))
                        data.choices.forEachIndexed { choiceIndex, choice ->
                            if (choice != data.current) {
                                OutlinedButton(
                                    modifier = Modifier.fillMaxWidth(),
                                    enabled = idle() && canChange() && !session.busy,
                                    onClick = {
                                        if (current() && idle() && canChange() && data === session.data) session.choose(choiceIndex)
                                    },
                                ) { PersonalModelLabel(choice) }
                            }
                        }
                    }
                    if (!canChange()) Text(stringResource(R.string.personal_uia_settings_pending))
                }
            }
        },
        confirmButton = {
            if (proposed != null) TextButton(
                enabled = idle() && canChange() && !session.busy,
                onClick = {
                    if (idle() && current() && session.selected == index && session.data === data) {
                        jobs.launch(start = CoroutineStart.UNDISPATCHED) {
                            session.apply(::current, { idle() && canChange() }) { reviewed, chosen ->
                                access.applyModelSettings(entry, checkNotNull(reviewed.review), chosen)
                            }
                            retireIfNeeded()
                        }
                    }
                },
            ) {
                Text(stringResource(if (session.busy) R.string.personal_uia_settings_saving else R.string.personal_uia_settings_apply))
            }
        },
        dismissButton = {
            TextButton(enabled = !session.busy || data == null, onClick = ::dismiss) {
                Text(stringResource(R.string.directory_cancel))
            }
        },
    )
}

@Composable
private fun PersonalModelLabel(choice: MobilePersonalUiaModelChoice) {
    Text(stringResource(
        R.string.personal_uia_settings_choice,
        choice.provider, choice.model, choice.effort ?: stringResource(R.string.personal_uia_settings_default),
    ))
}
