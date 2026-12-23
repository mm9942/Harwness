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
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.Job
import kotlinx.coroutines.delay
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import uniffi.harw_mobile_ffi.MobileContactChange as ContactChange
import uniffi.harw_mobile_ffi.MobileContactCommand as ContactCommand
import uniffi.harw_mobile_ffi.MobileContactLookBack as LookBack
import uniffi.harw_mobile_ffi.MobileContactLookBackSetting as LookBackSetting
import uniffi.harw_mobile_ffi.MobileContactMode as ContactMode
import uniffi.harw_mobile_ffi.MobileContactPage
import uniffi.harw_mobile_ffi.MobileContactResult as ContactResult
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

internal val personalUiaContactSlot = PersonalUiaSlot(
    management = { PersonalUiaContactRules(it) },
    message = { props, row -> PersonalUiaContactActions(props, row) },
)

/** One answer with the time before its read. It owns the review of the next step. */
internal class ContactRules(val reply: MobileContactPage, private val started: Long) {
    fun remaining() = remainingPersonalUiaGrant(started, reply.validForMillis, SystemClock.elapsedRealtime())
    fun close() { reply.review?.close() }
}

internal class ContactWindow {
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

/** `Inspect`, `Topics`, `Explain` and `Feedback` start without a review of a page before. */
private fun ContactCommand.needsReview() = this is ContactCommand.Change || this == ContactCommand.Confirm

/** At most one window with at most one request. No saved state, automatic retry
 * or background refresh. */
internal class ContactSession(
    private val access: PersonalUiaAccess,
    private val entry: PersonalUiaEntry,
    private val jobs: CoroutineScope,
    private val latest: () -> PersonalUiaSlotProps,
) {
    var active by mutableStateOf<ContactWindow?>(null)
        private set

    fun open(): ContactWindow? {
        if (!latest().idle() || !latest().current() || active != null) return null
        latest().onProtect()
        return ContactWindow().also { active = it }
    }

    fun close() {
        val window = active ?: return
        active = null
        window.running?.cancel()
        window.drop()
    }

    // `expected` is the page the owner acted on. Its review is used at most once.
    fun request(window: ContactWindow, command: ContactCommand, expected: ContactRules?) {
        if (active !== window || window.running != null || window.page !== expected ||
            !latest().current() || !latest().idle()) return
        val writing = command != ContactCommand.Inspect && command !is ContactCommand.Explain &&
            command !is ContactCommand.Topics
        if (writing && !latest().canChange()) return
        val reviewed = command.needsReview()
        if (reviewed && (expected?.reply?.review == null || expected.remaining() == 0L)) return
        val review = expected?.reply?.review?.takeIf { reviewed }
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
                if (active !== window || !latest().current()) return@launch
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
                        latest().onRetire(managementNotice(status, null))
                    }
                    Status.UNSUPPORTED, Status.DENIED -> window.status =
                        // The rules of this release were read just before the topics.
                        if (command is ContactCommand.Topics && status == Status.UNSUPPORTED) {
                            R.string.uia_contact_topics_unsupported
                        } else {
                            R.string.uia_contact_unsupported
                        }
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
}

/** Ends with the composition, another selection or a pause of the app. */
@Composable
internal fun rememberContactSession(props: PersonalUiaSlotProps): ContactSession {
    val access = props.access
    val entry = props.entry
    val latest by rememberUpdatedState(props)
    val lifecycle = LocalLifecycleOwner.current.lifecycle
    val jobs = rememberCoroutineScope()
    val session = remember(access, entry.slot, entry.reference) { ContactSession(access, entry, jobs) { latest } }
    DisposableEffect(session, lifecycle) {
        val observer = LifecycleEventObserver { _, event ->
            if (event == Lifecycle.Event.ON_PAUSE) {
                val interrupted = session.active?.writing == true
                session.close()
                if (interrupted) latest.onRetire(R.string.uia_management_unconfirmed)
            }
        }
        lifecycle.addObserver(observer)
        onDispose {
            lifecycle.removeObserver(observer)
            session.close()
        }
    }
    return session
}

/** Less contact applies at once. More contact shows its exact effect and needs
 * a second step. */
@Composable
private fun PersonalUiaContactRules(props: PersonalUiaSlotProps) {
    val session = rememberContactSession(props)
    OutlinedButton(enabled = props.idle() && session.active == null, onClick = {
        session.open()?.let { session.request(it, ContactCommand.Inspect, null) }
    }) { Text(stringResource(R.string.uia_contact_title)) }
    val window = session.active ?: return
    ContactDialog(props, session, window, R.string.uia_contact_title, ContactCommand.Inspect)
}

/** `again` reads the same view once more. Without `again` nothing is offered
 * twice. `ask` stands before the first request of a change. */
@Composable
internal fun ContactDialog(
    props: PersonalUiaSlotProps,
    session: ContactSession,
    window: ContactWindow,
    title: Int,
    again: ContactCommand?,
    ask: ContactAsk? = null,
) {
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
    // Only before the first request, so an unclear answer never offers it again.
    val question = ask?.takeIf { page == null && window.running == null && window.status == null }
    AlertDialog(
        onDismissRequest = { if (!window.writing) session.close() },
        properties = DialogProperties(securePolicy = SecureFlagPolicy.SecureOn, dismissOnClickOutside = false),
        title = {
            Text(stringResource(when {
                review == null -> title
                review.raises -> R.string.uia_contact_review_title
                else -> R.string.uia_contact_review_change
            }))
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
                question?.let { Text(stringResource(it.effect)) }
                when (result) {
                    is ContactResult.View -> {
                        ContactFacts(result)
                        if (result.writable) {
                            if (!props.canChange()) Text(stringResource(R.string.uia_management_pending))
                            ContactChoices(result, canChange) {
                                session.request(window, ContactCommand.Change(it), page)
                            }
                        }
                        if (again != null) OutlinedButton(enabled = enabled, onClick = {
                            session.request(window, ContactCommand.Topics(null), page)
                        }) { Text(stringResource(R.string.uia_contact_topics_title)) }
                    }
                    is ContactResult.Topics -> {
                        if (result.writable && !props.canChange()) {
                            Text(stringResource(R.string.uia_management_pending))
                        }
                        ContactTopics(result, canChange, enabled,
                            onChange = { session.request(window, ContactCommand.Change(it), page) },
                            onMore = { session.request(window, ContactCommand.Topics(it), page) })
                    }
                    is ContactResult.Reason -> ContactReason(result, page?.reply?.review != null, canChange) {
                        session.request(window, ContactCommand.Change(it), page)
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
                if (review == null && again != null) TextButton(
                    enabled = enabled, onClick = { session.request(window, again, page) },
                ) { Text(stringResource(R.string.uia_contact_refresh)) }
            }
        },
        confirmButton = {
            if (review != null) TextButton(
                enabled = canChange, onClick = { session.request(window, ContactCommand.Confirm, page) },
            ) {
                Text(stringResource(
                    if (review.raises) R.string.uia_contact_confirm else R.string.uia_contact_confirm_change,
                ))
            }
            if (question != null) TextButton(
                enabled = enabled && props.canChange(),
                onClick = { session.request(window, question.command, null) },
            ) { Text(stringResource(title)) }
        },
        dismissButton = {
            if (review != null && again != null) {
                TextButton(enabled = enabled, onClick = { session.request(window, again, page) }) {
                    Text(stringResource(R.string.uia_notes_discard))
                }
            } else {
                TextButton(enabled = !window.writing, onClick = session::close) {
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
    // The coordinator withholds the names here.
    rules.unmutable.forEachIndexed { index, topic ->
        OutlinedButton(enabled = enabled, onClick = { onChange(ContactChange.Unmute(topic)) }) {
            Text(stringResource(R.string.uia_contact_unmute_numbered, (index + 1).toString()))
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
    is ContactChange.Unmute -> stringResource(R.string.uia_contact_confirm_unmute)
    is ContactChange.AllowTopic -> namedEffect(change.label, R.string.uia_contact_confirm_allow_topic)
    is ContactChange.WithdrawTopic -> namedEffect(change.label, R.string.uia_contact_confirm_withdraw_topic)
    is ContactChange.LookBack -> change.setting?.let {
        val text = stringResource(
            R.string.uia_contact_confirm_look_back, quietMinuteLabel(it.fromMinute.toInt()), it.timeZone,
        )
        if (it.withTopics) text + "\n" + stringResource(R.string.uia_contact_look_back_topics) else text
    } ?: stringResource(R.string.uia_contact_confirm_look_back_off)
}

@Composable
private fun namedEffect(label: String?, effect: Int): String {
    val text = stringResource(effect)
    return label?.let { stringResource(R.string.uia_contact_reason_topic, it) + "\n" + text } ?: text
}

/** Names are foreign text and stay plain text. */
@Composable
private fun ContactTopics(
    topics: ContactResult.Topics,
    canChange: Boolean,
    enabled: Boolean,
    onChange: (ContactChange) -> Unit,
    onMore: (String) -> Unit,
) {
    Text(stringResource(R.string.uia_contact_topics_title), style = MaterialTheme.typography.titleMedium)
    if (topics.offers.isEmpty()) Text(stringResource(R.string.uia_contact_topics_none))
    topics.offers.forEach { row ->
        val name = row.label ?: stringResource(R.string.uia_contact_topic_gone)
        Text(stringResource(when {
            row.muted -> R.string.uia_contact_topic_muted
            row.allowed -> R.string.uia_contact_topic_allowed
            else -> R.string.uia_contact_topic_open
        }, name))
        if (row.canAllow) {
            OutlinedButton(enabled = canChange, onClick = {
                onChange(ContactChange.AllowTopic(row.id, row.label))
            }) { Text(stringResource(R.string.uia_contact_allow_topic, name)) }
        } else if (row.canWithdraw) {
            OutlinedButton(enabled = canChange, onClick = {
                onChange(ContactChange.WithdrawTopic(row.id, row.label))
            }) { Text(stringResource(R.string.uia_contact_withdraw_topic, name)) }
        }
    }
    topics.next?.let { next ->
        OutlinedButton(enabled = enabled, onClick = { onMore(next) }) {
            Text(stringResource(R.string.uia_contact_more_topics))
        }
    }
    when (val state = topics.lookBack) {
        // Unknown is not "off" and offers nothing.
        LookBack.Unknown -> Text(stringResource(R.string.uia_contact_look_back_unknown))
        LookBack.OtherDevice -> Text(stringResource(R.string.uia_contact_look_back_other))
        is LookBack.Off -> {
            Text(stringResource(R.string.uia_contact_look_back_off))
            LookBackModel(state.provider, state.model)
            if (state.canEnable) {
                val zone = java.time.ZoneId.systemDefault().id
                val start: UShort = 240u
                OutlinedButton(enabled = canChange, onClick = {
                    onChange(ContactChange.LookBack(LookBackSetting(start, zone, false)))
                }) {
                    Text(stringResource(R.string.uia_contact_look_back_enable, quietMinuteLabel(start.toInt())))
                }
            }
        }
        is LookBack.On -> {
            Text(stringResource(
                R.string.uia_contact_look_back_on,
                quietMinuteLabel(state.setting.fromMinute.toInt()), state.setting.timeZone,
            ))
            if (state.setting.withTopics) Text(stringResource(R.string.uia_contact_look_back_topics))
            LookBackModel(state.provider, state.model)
            if (topics.writable) {
                OutlinedButton(enabled = canChange, onClick = { onChange(ContactChange.LookBack(null)) }) {
                    Text(stringResource(R.string.uia_contact_look_back_disable))
                }
            }
        }
    }
    if (!topics.writable) Text(stringResource(R.string.uia_contact_read_only))
}

@Composable
private fun LookBackModel(provider: String?, model: String?) {
    if (provider != null && model != null) {
        Text(stringResource(R.string.uia_contact_look_back_model, model, provider))
    }
}

internal fun ContactMode.contactLabel() = when (this) {
    ContactMode.OFF -> R.string.uia_contact_mode_off
    ContactMode.FOLLOW_UPS -> R.string.uia_contact_mode_follow_ups
    ContactMode.PERSONAL -> R.string.uia_contact_mode_personal
}
