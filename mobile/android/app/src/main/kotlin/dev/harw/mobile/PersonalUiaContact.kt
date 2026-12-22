package dev.harw.mobile

import android.os.SystemClock
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.rememberScrollState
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
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.unit.dp
import androidx.compose.ui.window.DialogProperties
import androidx.compose.ui.window.SecureFlagPolicy
import androidx.lifecycle.Lifecycle
import androidx.lifecycle.LifecycleEventObserver
import androidx.lifecycle.compose.LocalLifecycleOwner
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileContactChange as ContactChange
import uniffi.harw_mobile_ffi.MobileContactCommand as ContactCommand
import uniffi.harw_mobile_ffi.MobileContactMode as ContactMode
import uniffi.harw_mobile_ffi.MobileContactPage
import uniffi.harw_mobile_ffi.MobileContactResult as ContactResult
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaContactSlot = PersonalUiaSlot(management = { PersonalUiaContactRules(it) })

/** One answer with the time before its read. It owns the review of the next step. */
private class ContactRules(val reply: MobileContactPage, private val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun close() { reply.review?.close() }
}

private class ContactWindow {
    var page by mutableStateOf<ContactRules?>(null)
    var running by mutableStateOf<Job?>(null)
    /** A change is on its way. A preview counts too, because only the core tells them apart. */
    var writing by mutableStateOf(false)
    var status by mutableStateOf<Int?>(null)

    fun drop() {
        page?.close()
        page = null
    }
}

/** No saved state, automatic retry or background refresh. Less contact applies
 * at once. More contact shows its exact effect and needs a second step. */
@Composable
private fun PersonalUiaContactRules(props: PersonalUiaSlotProps) {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    var active by remember(access, entry.slot, entry.reference) { mutableStateOf<ContactWindow?>(null) }
    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.drop()
    }
    DisposableEffect(access, entry.slot, entry.reference, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = active?.writing == true
                close()
                if (interrupted) latest.onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            close()
        }
    }

    // `expected` is the page the owner acted on. Its review is used at most once.
    fun request(window: ContactWindow, command: ContactCommand, expected: ContactRules?) {
        if (active !== window || window.running != null || window.page !== expected ||
            !latest.current() || !latest.idle()) return
        val writing = command != ContactCommand.Inspect
        if (writing && (!latest.canChange() || expected?.reply?.review == null || expected.remaining() == 0L)) return
        val review = expected?.reply?.review?.takeIf { writing }
        window.page = null
        window.status = null
        window.writing = writing
        val failure = if (writing) R.string.uia_management_unconfirmed else R.string.uia_management_unavailable
        val started = SystemClock.elapsedRealtime()
        val job = jobs.launch(start = CoroutineStart.UNDISPATCHED) {
            var pending: MobileContactPage? = null
            try {
                val reply = access.contactRules(entry, command, review)
                pending = reply
                ensureActive()
                if (active !== window || !latest.current()) return@launch
                if (reply == null) {
                    window.status = failure
                    return@launch
                }
                when (val status = reply.status) {
                    Status.READY -> {
                        val next = ContactRules(reply, started)
                        when {
                            reply.result == null -> window.status = failure
                            next.remaining() == 0L ->
                                window.status = if (writing) failure else R.string.uia_contact_expired
                            else -> {
                                window.page = next
                                pending = null
                            }
                        }
                    }
                    Status.REVOKED, Status.REFRESH_REQUIRED -> {
                        close()
                        latest.onRetire(managementNotice(status, null))
                    }
                    Status.UNSUPPORTED, Status.DENIED -> window.status = R.string.uia_contact_unsupported
                    else -> window.status = managementNotice(status, null)
                }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (_: Exception) {
                if (active === window) window.status = failure
            } finally {
                pending?.review?.close()
                expected?.close()
                window.writing = false
                window.running = null
            }
        }
        if (job.isActive) window.running = job
    }

    OutlinedButton(enabled = props.idle() && active == null, onClick = {
        if (latest.idle() && latest.current() && active == null) {
            latest.onProtect()
            val window = ContactWindow()
            active = window
            request(window, ContactCommand.Inspect, null)
        }
    }) { Text(stringResource(R.string.uia_contact_title)) }
    val window = active ?: return
    if (!props.current()) return
    val page = window.page
    LaunchedEffect(window, page) {
        while (page != null && window.page === page) {
            val remaining = page.remaining()
            if (remaining == 0L) {
                window.drop()
                window.status = R.string.uia_contact_expired
                break
            }
            delay(minOf(1_000L, remaining))
        }
    }
    val result = page?.takeIf { it.remaining() > 0L }?.reply?.result
    val review = result as? ContactResult.Review
    val enabled = props.idle() && window.running == null
    val canChange = enabled && page?.reply?.review != null && props.canChange()
    AlertDialog(
        onDismissRequest = { if (!window.writing) close() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = {
            Text(stringResource(if (review == null) R.string.uia_contact_title else R.string.uia_contact_review_title))
        },
        text = {
            Column(
                Modifier.verticalScroll(rememberScrollState()),
                verticalArrangement = Arrangement.spacedBy(8.dp),
            ) {
                Text(props.name, style = MaterialTheme.typography.titleMedium)
                Text(stringResource(R.string.personal_uia_settings_coordinator, props.coordinator))
                if (window.running != null) {
                    Text(stringResource(R.string.uia_management_check))
                    return@Column
                }
                window.status?.let { Text(stringResource(it)) }
                when (result) {
                    is ContactResult.View -> {
                        ContactFacts(result)
                        if (result.writable) {
                            if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                            ContactChoices(result, canChange) { request(window, ContactCommand.Change(it), page) }
                        }
                    }
                    is ContactResult.Review -> Text(contactEffect(result.change))
                    is ContactResult.Applied -> {
                        Text(stringResource(R.string.uia_contact_applied))
                        // Absent means that nothing was counted.
                        result.withdrawn?.let {
                            Text(stringResource(R.string.uia_contact_withdrawn, it.toString()))
                        }
                    }
                    ContactResult.Unchanged -> Text(stringResource(R.string.uia_contact_unchanged))
                    ContactResult.Conflict -> Text(stringResource(R.string.uia_contact_conflict))
                    ContactResult.Protected -> Text(stringResource(R.string.uia_contact_protected))
                    null -> Unit
                }
                if (review == null) TextButton(
                    enabled = enabled, onClick = { request(window, ContactCommand.Inspect, page) },
                ) { Text(stringResource(R.string.uia_contact_refresh)) }
            }
        },
        confirmButton = {
            if (review != null) TextButton(
                enabled = canChange, onClick = { request(window, ContactCommand.Confirm, page) },
            ) { Text(stringResource(R.string.uia_contact_confirm)) }
        },
        dismissButton = {
            if (review != null) {
                TextButton(enabled = enabled, onClick = { request(window, ContactCommand.Inspect, page) }) {
                    Text(stringResource(R.string.uia_notes_discard))
                }
            } else {
                TextButton(enabled = !window.writing, onClick = ::close) {
                    Text(stringResource(R.string.review_close))
                }
            }
        },
    )
}

@Composable
private fun ContactFacts(rules: ContactResult.View) {
    val unset = stringResource(R.string.uia_contact_no_limit)
    Text(stringResource(R.string.uia_contact_mode, stringResource(rules.mode.contactLabel())))
    Text(stringResource(
        if (rules.researchInitiative) R.string.uia_contact_research_on else R.string.uia_contact_research_off,
    ))
    Text(stringResource(R.string.uia_contact_interval, rules.intervalHours.toString()))
    // An absent limit is unknown, never zero.
    Text(stringResource(R.string.uia_contact_daily_limit, rules.dailyLimit?.toString() ?: unset))
    Text(stringResource(R.string.uia_contact_weekly_limit, rules.weeklyLimit?.toString() ?: unset))
    val quiet = rules.quiet
    Text(if (quiet == null) stringResource(R.string.uia_contact_quiet_missing) else stringResource(
        R.string.uia_contact_quiet, quietMinuteLabel(quiet.fromMinute.toInt()),
        quietMinuteLabel(quiet.untilMinute.toInt()), quiet.timeZone,
    ))
    rules.pausedUntil?.let { Text(stringResource(R.string.uia_contact_paused, personalUiaTimestamp(it))) }
    Text(if (rules.topics == 0u) stringResource(R.string.uia_contact_no_topics) else stringResource(
        if (rules.moreTopics) R.string.uia_contact_topics_partial else R.string.uia_contact_topics,
        rules.topics.toString(), rules.mutedTopics.toString(),
    ))
    Text(stringResource(R.string.uia_contact_reminders_independent))
    if (!rules.writable) Text(stringResource(R.string.uia_contact_read_only))
}

private val contactIntervals = listOf<UShort>(24u, 48u, 72u, 168u, 720u)

@Composable
private fun ContactChoices(rules: ContactResult.View, enabled: Boolean, onChange: (ContactChange) -> Unit) {
    ContactMode.entries.filter { it != rules.mode }.forEach { mode ->
        OutlinedButton(enabled = enabled, onClick = { onChange(ContactChange.Mode(mode)) }) {
            Text(stringResource(R.string.uia_contact_set_mode, stringResource(mode.contactLabel())))
        }
    }
    OutlinedButton(enabled = enabled, onClick = { onChange(ContactChange.Research(!rules.researchInitiative)) }) {
        Text(stringResource(
            if (rules.researchInitiative) R.string.uia_contact_set_research_off
            else R.string.uia_contact_set_research_on,
        ))
    }
    contactIntervals.filter { it != rules.intervalHours }.forEach { hours ->
        OutlinedButton(enabled = enabled, onClick = { onChange(ContactChange.Interval(hours)) }) {
            Text(stringResource(R.string.uia_contact_set_interval, hours.toString()))
        }
    }
}

@Composable
private fun contactEffect(change: ContactChange): String = when (change) {
    is ContactChange.Mode -> stringResource(when (change.mode) {
        ContactMode.OFF -> R.string.uia_contact_confirm_off
        ContactMode.FOLLOW_UPS -> R.string.uia_contact_confirm_follow_ups
        ContactMode.PERSONAL -> R.string.uia_contact_confirm_personal
    })
    is ContactChange.Research -> stringResource(
        if (change.enabled) R.string.uia_contact_confirm_research else R.string.uia_contact_confirm_research_off,
    )
    is ContactChange.Interval -> stringResource(R.string.uia_contact_confirm_interval, change.hours.toString())
}

private fun ContactMode.contactLabel() = when (this) {
    ContactMode.OFF -> R.string.uia_contact_mode_off
    ContactMode.FOLLOW_UPS -> R.string.uia_contact_mode_follow_ups
    ContactMode.PERSONAL -> R.string.uia_contact_mode_personal
}
