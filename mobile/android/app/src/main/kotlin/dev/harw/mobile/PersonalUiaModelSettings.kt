package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.selection.SelectionContainer
import androidx.compose.foundation.verticalScroll
import androidx.compose.material3.AlertDialog
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.DisposableEffect
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.rememberCoroutineScope
import androidx.compose.runtime.rememberUpdatedState
import androidx.compose.runtime.snapshotFlow
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import androidx.lifecycle.repeatOnLifecycle
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.job
import kotlinx.coroutines.launch
import kotlinx.coroutines.flow.collectLatest
import uniffi.harw_mobile_ffi.MobileException
import uniffi.harw_mobile_ffi.MobilePersonalUiaChoice
import uniffi.harw_mobile_ffi.MobilePersonalUiaModelChoice
import uniffi.harw_mobile_ffi.MobilePersonalUiaSelection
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
    onAskSetup: (() -> Boolean)? = null,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    fun current() = lifecycle.currentState == Lifecycle.State.RESUMED && currentVisit() &&
        connection.personalUiaActivityCurrent(source, entry) &&
        connection.personalUiaSelections.value.selected?.reference === entry.reference &&
        access.presentation()?.displayName == displayName
    PersonalUiaOwnerReviews(
        access, entry, displayName, source.profile.serverNodeId, ::current,
        idle = idle,
        canChange = canChange, onProtect = onProtect, onRetire = onRetire,
    )
    PersonalUiaWorkbench(
        access, entry, displayName, source.profile.serverNodeId, ::current,
        idle = idle,
        onProtect = onProtect, onRetire = onRetire,
    )
    PersonalUiaManagement(
        access, entry, displayName, source.profile.serverNodeId, ::current,
        idle = idle,
        canChange = canChange, onProtect = onProtect, onRetire = onRetire, onAskSetup = onAskSetup,
    )
}

/** A read-only label for the currently open named UIA. A missing grant never blocks chat. */
@Composable
internal fun PersonalUiaPrimaryModel(
    access: PersonalUiaAccess,
    entry: PersonalUiaEntry,
    refreshPending: () -> Boolean,
    currentVisit: () -> Boolean,
    modifier: Modifier = Modifier,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val current by rememberUpdatedState(currentVisit)
    val pending by rememberUpdatedState(refreshPending)
    val latestEntry by rememberUpdatedState(entry)
    // Receipt and work updates replace the entry object while retaining the
    // same selection. Only a different UIA binding should restart this read.
    val slot = entry.slot
    val reference = entry.reference
    var label by remember(access, slot, reference) { mutableStateOf<String?>(null) }
    LaunchedEffect(access, slot, reference, lifecycle) {
        lifecycle.repeatOnLifecycle(Lifecycle.State.RESUMED) {
            try {
                snapshotFlow { current() to pending() }.collectLatest { (isCurrent, refreshing) ->
                    label = null
                    if (refreshing || !isCurrent) return@collectLatest
                    val readEntry = latestEntry
                    if (readEntry.slot !== slot || readEntry.reference !== reference) return@collectLatest
                    var reply: MobilePersonalUiaSettings? = null
                    try {
                        reply = access.modelSettings(readEntry)
                        val choice = reply?.takeIf {
                            it.status == SettingsStatus.READY && it.configRevision != null && it.review != null
                        }?.current
                        if (current() && latestEntry.slot === slot && latestEntry.reference === reference &&
                            choice != null && choice.provider.isNotBlank() && choice.model.isNotBlank() &&
                            choice.provider.length <= 256 && choice.model.length <= 256 &&
                            choice.provider.none(Char::isISOControl) && choice.model.none(Char::isISOControl)
                        ) label = "${choice.provider} · ${choice.model}"
                    } catch (cancelled: CancellationException) {
                        throw cancelled
                    } catch (_: Exception) {
                        // The independent settings grant may be absent or unsupported.
                    } finally {
                        reply?.review?.close()
                    }
                }
            } finally {
                label = null
            }
        }
    }
    if (current()) label?.let {
        Text(stringResource(R.string.personal_uia_primary_model, it), modifier,
            maxLines = 1, overflow = TextOverflow.MiddleEllipsis,
            style = MaterialTheme.typography.labelMedium, color = MaterialTheme.colorScheme.onSurfaceVariant)
    }
}

/** A visit opened only for the settings dialog. [entry] never joins the saved selections or recovery. */
private class CloudUiaSettingsVisit(val access: PersonalUiaAccess, val entry: PersonalUiaEntry) {
    /** The shown name of this UIA may no longer match its configuration. */
    var dropNames = false
}

/** Owns the one temporary visit of the dialog and the job that uses it. */
private class CloudUiaSettingsState(private val connection: HarwConnection) {
    val session = PersonalUiaSettingsSession()
    var visit: CloudUiaSettingsVisit? = null
    var job by mutableStateOf<Job?>(null)
    val busy get() = job != null || session.busy
    var pending by mutableStateOf(false)

    fun close() {
        val closing = visit ?: return
        visit = null
        val reference = closing.entry.reference
        try {
            if (closing.dropNames) {
                connection.personalUiaSelections.value.entries.filter { it.reference.sameInstance(reference) }
                    .forEach { connection.retirePersonalUiaProjection(it.slot) }
            }
        } finally {
            closing.access.retire()
            reference.close()
        }
    }

    fun clear() {
        session.clear()
        job?.cancel()
        job = null
        close()
        pending = false
    }

    /** One action at a time. [clear] cancels it, and a cancelled action touches nothing afterwards. */
    fun launch(scope: CoroutineScope, action: suspend () -> Unit) {
        if (busy) return
        pending = false
        scope.launch(start = CoroutineStart.UNDISPATCHED) {
            val own = currentCoroutineContext().job
            job = own
            try {
                action()
            } finally {
                if (job === own) job = null
            }
        }
    }
}

/** Model and effort of the UIA chosen for a server. The change belongs to the UIA and
 * applies to every authorized device; the coordinator checks the right to make it. */
@Composable
internal fun CloudUiaModelSettings(
    connection: HarwConnection,
    source: PersonalUiaSource,
    choice: MobilePersonalUiaChoice,
    onProtect: () -> Unit,
    onChanged: () -> Unit,
) {
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val state = remember(connection, source, choice) { CloudUiaSettingsState(connection) }
    val session = state.session
    fun current() = lifecycle.currentState == Lifecycle.State.RESUMED && connection.personalUiaSourceCurrent(source)

    // After a model change a saved unconfirmed message could no longer be checked.
    suspend fun allowed(): Boolean = try {
        connection.canSelectPersonalUia(source)
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        false
    }

    suspend fun fetch(): MobilePersonalUiaSettings? {
        fun refused(status: SettingsStatus) = MobilePersonalUiaSettings(status, null, null, emptyList(), null)
        val access = try {
            connection.openPersonalUiaVisit(source, choice)
        } catch (_: MobileException.Revoked) {
            return refused(SettingsStatus.REVOKED)
        } catch (_: MobileException.Denied) {
            return refused(SettingsStatus.DENIED)
        } catch (_: MobileException.Busy) {
            return refused(SettingsStatus.BUSY)
        }
        if (access == null) return null
        var reference: MobilePersonalUiaSelection? = null
        var kept = false
        val visit = try {
            reference = access.reference()
            val scope = connection.state.value.personalUiaReceiptScope()
            if (reference == null || scope == null || !current()) return null
            CloudUiaSettingsVisit(
                access, PersonalUiaEntry(scope, reference, source = source, verifiedName = choice.displayName),
            ).also {
                // Held before the next suspension, so every way out can release it.
                state.visit = it
                kept = true
            }
        } finally {
            if (!kept) {
                access.retire()
                reference?.close()
            }
        }
        return access.modelSettings(visit.entry)
    }

    DisposableEffect(state, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) state.clear()
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            state.clear()
        }
    }
    OutlinedButton(enabled = !state.busy && !session.visible, onClick = {
        if (!session.visible && current()) state.launch(jobs) {
            val free = allowed()
            if (!current()) return@launch
            if (!free) {
                state.pending = true
                return@launch
            }
            onProtect()
            session.read(::current) { fetch() }
            currentCoroutineContext().ensureActive()
            if (session.data == null) {
                state.visit?.dropNames = personalSettingsRetire(session.status)
                state.close()
            }
        }
    }) { Text(stringResource(R.string.personal_uia_settings_title)) }
    if (state.pending && !session.visible) Text(stringResource(R.string.personal_uia_settings_pending))
    if (!session.visible || !current()) return
    val data = session.data
    val index = session.selected
    val proposed = index?.let { data?.choices?.getOrNull(it) }
    fun dismiss() {
        if (state.busy && session.data != null) return
        if (session.selected != null) {
            state.pending = false
            session.choose(null)
            return
        }
        // The reload replaces this row, so it waits until the result has been read.
        val retired = personalSettingsRetire(session.status)
        state.clear()
        if (retired) onChanged()
    }
    AlertDialog(
        onDismissRequest = ::dismiss,
        title = { Text(choice.displayName) },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(10.dp),
            ) {
                Text(stringResource(R.string.personal_uia_settings_coordinator, source.profile.serverNodeId))
                if (data == null) {
                    val status = session.status
                    Text(stringResource(status?.let(::personalSettingsNotice) ?: R.string.personal_uia_settings_loading))
                    if (status == SettingsStatus.DENIED || status == SettingsStatus.REVOKED) {
                        Text(stringResource(R.string.assistant_settings_cloud_grant_hint))
                        SelectionContainer {
                            Text(
                                stringResource(
                                    R.string.assistant_settings_cloud_grant_command, source.deviceNodeId, choice.instanceId,
                                ),
                                style = MaterialTheme.typography.bodySmall,
                            )
                        }
                    }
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
                        data.choices.forEachIndexed { choiceIndex, option ->
                            if (option != data.current) {
                                OutlinedButton(
                                    modifier = Modifier.fillMaxWidth(),
                                    enabled = !state.busy,
                                    onClick = {
                                        if (current() && !state.busy && data === session.data) session.choose(choiceIndex)
                                    },
                                ) { PersonalModelLabel(option) }
                            }
                        }
                    }
                    if (state.pending) Text(stringResource(R.string.personal_uia_settings_pending))
                }
            }
        },
        confirmButton = {
            if (proposed != null) TextButton(
                enabled = !state.busy,
                onClick = {
                    fun reviewed() = current() && session.selected == index && session.data === data
                    if (reviewed()) state.launch(jobs) {
                        val free = allowed()
                        val visit = state.visit
                        if (!reviewed() || visit == null) return@launch
                        if (!free) {
                            state.pending = true
                            return@launch
                        }
                        // Sent at most once. A lost reply is reported as unconfirmed.
                        session.apply(::current, { connection.personalUiaReceipts.value.isEmpty() }) { settings, chosen ->
                            // Set before sending: a pause during the call must drop the old names too.
                            visit.dropNames = true
                            visit.access.applyModelSettings(visit.entry, checkNotNull(settings.review), chosen)
                        }
                        currentCoroutineContext().ensureActive()
                        when (session.status) {
                            SettingsStatus.DENIED, SettingsStatus.UNSUPPORTED,
                            SettingsStatus.BUSY, SettingsStatus.UNAVAILABLE -> visit.dropNames = false
                            else -> Unit
                        }
                        if (session.data == null && state.visit === visit) state.close()
                    }
                },
            ) {
                Text(stringResource(if (state.busy) R.string.personal_uia_settings_saving else R.string.personal_uia_settings_apply))
            }
        },
        dismissButton = {
            TextButton(enabled = !state.busy || data == null, onClick = ::dismiss) {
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
