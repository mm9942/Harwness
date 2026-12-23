package dev.harw.mobile

import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.ExperimentalLayoutApi
import androidx.compose.foundation.layout.FlowRow
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.selection.toggleable
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.material3.Checkbox
import androidx.compose.material3.FilterChip
import androidx.compose.material3.HorizontalDivider
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.Role
import androidx.compose.ui.text.input.KeyboardType
import androidx.compose.ui.unit.dp
import java.time.DayOfWeek
import java.time.Duration
import java.time.Instant
import java.time.LocalDate
import java.time.LocalDateTime
import java.time.ZoneId
import java.time.format.DateTimeFormatter
import java.time.format.ResolverStyle
import java.time.format.TextStyle
import java.util.Locale
import uniffi.harw_mobile_ffi.MobileAutomationChange as AutomationChange
import uniffi.harw_mobile_ffi.MobileAutomationEnd as RuleEnd
import uniffi.harw_mobile_ffi.MobileAutomationKind as Kind
import uniffi.harw_mobile_ffi.MobileAutomationRow as AutomationRow
import uniffi.harw_mobile_ffi.MobileAutomationRule as Rule
import uniffi.harw_mobile_ffi.MobileAutomationSource as NoteSource
import uniffi.harw_mobile_ffi.MobileAutomationStatus as RowStatus
import uniffi.harw_mobile_ffi.MobileAutomationStep as Step
import uniffi.harw_mobile_ffi.MobileAutomationTiming as Timing
import uniffi.harw_mobile_ffi.MobileAutomationView as AutomationPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaSchedule
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status
import uniffi.harw_mobile_ffi.MobileScheduleChange as Change
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerCommand as Command
import uniffi.harw_mobile_ffi.MobilePersonalUiaOwnerResult as Outcome
import uniffi.harw_mobile_ffi.MobileRunNowState
import uniffi.harw_mobile_ffi.MobileWeekday as Weekday

private val ownerTime = DateTimeFormatter.ofPattern("uuuu-MM-dd HH:mm", Locale.ROOT)
    .withResolverStyle(ResolverStyle.STRICT)
private val zoneName = Regex("[a-zA-Z0-9_+/-]{1,80}")

/** Never let atZone silently shift an alarm across a DST gap or pick an
 * arbitrary offset in a fold. The human can choose UTC explicitly. */
internal fun ownerInstant(text: String, zone: String): Instant? = runCatching {
    if (!zoneName.matches(zone) || text.length != 16) return null
    val date = LocalDateTime.parse(text, ownerTime)
    val offset = ZoneId.of(zone).rules.getValidOffsets(date).singleOrNull() ?: return null
    date.toInstant(offset)
}.getOrNull()

internal fun validReminderTimes(due: Instant?, expiry: Instant?, checked: String, until: String): Boolean {
    if (due == null || expiry == null) return false
    return runCatching {
        val now = Instant.parse(checked)
        due > now && due < expiry && expiry <= Instant.parse(until) &&
            Duration.between(now, expiry) <= Duration.ofDays(366)
    }.getOrDefault(false)
}

internal fun validSnooze(due: Instant?, previous: String?, checked: String, expiry: String): Boolean {
    if (due == null || previous == null) return false
    return runCatching {
        due > Instant.parse(previous) && due > Instant.parse(checked) && due < Instant.parse(expiry)
    }.getOrDefault(false)
}

private fun exactScheduleTime(time: String, zone: String): String = runCatching {
    val local = ownerTime.withZone(ZoneId.of(zone)).format(Instant.parse(time))
    "$local · $zone\n$time"
}.getOrDefault(time)

@Composable
private fun ScheduleField(
    value: String, title: Int, valid: Boolean = true,
    keyboard: KeyboardType = KeyboardType.Unspecified, change: (String) -> Unit,
) {
    OutlinedTextField(
        value = value, onValueChange = change, singleLine = true,
        label = { Text(stringResource(title)) },
        modifier = Modifier.fillMaxWidth(), isError = value.isNotEmpty() && !valid,
        keyboardOptions = KeyboardOptions(autoCorrectEnabled = false, keyboardType = keyboard),
    )
}

@Composable
private fun ScheduleGrantEnd(expiresAt: String) {
    Text(
        if (personalUiaGrantPermanent(expiresAt)) stringResource(R.string.uia_grant_permanent)
        else stringResource(R.string.schedule_grant_end, personalUiaTimestamp(expiresAt)),
    )
}

@Composable
internal fun ScheduleControls(result: Outcome.Schedules, actions: OwnerActions) {
    var selected by remember { mutableStateOf<Int?>(null) }
    var query by remember { mutableStateOf("") }
    val index = selected
    if (index != null) {
        val row = result.rows[index].row
        var text by remember { mutableStateOf("") }
        val due = ownerInstant(text, row.timeZone)
        val valid = validSnooze(due, row.nextDue, result.checkedAt, row.expiresAt)
        ScheduleSummary(row)
        Text(stringResource(R.string.schedule_snooze_rule, row.timeZone))
        ScheduleField(text, R.string.schedule_when, valid) {
            text = it
            actions.changed(it.isNotEmpty())
        }
        OutlinedButton(enabled = valid && actions.canChange, onClick = {
            if (due != null && valid) actions.load(Command.PreviewSnooze(index.toUInt(), due.toString()))
        }) { Text(stringResource(R.string.owner_preview)) }
        TextButton(onClick = {
            actions.changed(false)
            selected = null
        }) { Text(stringResource(R.string.uia_notes_discard)) }
        return
    }

    ScheduleGrantEnd(result.expiresAt)
    when (result.editor) {
        null -> OutlinedButton(enabled = actions.canChange, onClick = {
            actions.load(Command.Automation(Step.Open))
        }) { Text(stringResource(R.string.uia_automation_open)) }
        Status.UNAVAILABLE -> Text(stringResource(R.string.uia_automation_unreachable))
        else -> Text(stringResource(R.string.uia_automation_unsupported))
    }
    if (result.writable) {
        val valid = validNoteText(query, query = true)
        Text(stringResource(R.string.schedule_new_hint))
        ScheduleField(query, R.string.uia_notes_search, valid) { query = it }
        if (!valid) Text(stringResource(R.string.uia_notes_search_rule))
        OutlinedButton(enabled = valid && actions.canChange, onClick = {
            actions.load(Command.ReminderNotes(query))
        }) { Text(stringResource(R.string.schedule_pick_note)) }
    }
    if (result.rows.isEmpty()) Text(stringResource(R.string.uia_schedule_empty))
    result.rows.forEachIndexed { position, control ->
        HorizontalDivider()
        ScheduleSummary(control.row)
        if (control.busy) Text(stringResource(R.string.schedule_busy))
        if (control.canPause) OutlinedButton(enabled = actions.canChange, onClick = {
            actions.load(Command.PreviewSchedulePause(position.toUInt()))
        }) { Text(stringResource(R.string.schedule_pause)) }
        if (control.canCancel) OutlinedButton(enabled = actions.canChange, onClick = {
            actions.load(Command.PreviewScheduleCancel(position.toUInt()))
        }) { Text(stringResource(R.string.schedule_cancel)) }
        if (control.canSnooze) OutlinedButton(enabled = actions.canChange, onClick = {
            selected = position
        }) { Text(stringResource(R.string.schedule_snooze)) }
    }
    if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

@Composable
internal fun ReminderNotes(result: Outcome.ReminderNotes, actions: OwnerActions) {
    var selected by remember { mutableStateOf<Int?>(null) }
    val index = selected
    Text(stringResource(R.string.schedule_notebook, result.notebookRevision.toString()))
    if (index == null) {
        if (result.notes.isEmpty()) Text(stringResource(R.string.schedule_no_notes))
        result.notes.forEachIndexed { position, note ->
            HorizontalDivider()
            NoteSummary(note, showExcerpt = true)
            TextButton(enabled = actions.canChange, onClick = { selected = position }) {
                Text(stringResource(R.string.schedule_use, note.id))
            }
        }
        if (result.more) TextButton(onClick = { actions.load(Command.Next) }) {
            Text(stringResource(R.string.uia_notes_next_page))
        }
        return
    }

    var id by remember { mutableStateOf("") }
    var zone by remember { mutableStateOf(ZoneId.systemDefault().id) }
    var dueText by remember { mutableStateOf("") }
    var expiryText by remember { mutableStateOf("") }
    val due = ownerInstant(dueText, zone)
    val expiry = ownerInstant(expiryText, zone)
    val valid = validNoteId(id) && validReminderTimes(due, expiry, result.checkedAt, result.expiresAt)
    NoteSummary(result.notes[index], showExcerpt = true)
    Text(
        if (personalUiaGrantPermanent(result.expiresAt)) stringResource(R.string.schedule_times_hint_permanent)
        else stringResource(R.string.schedule_times_hint, personalUiaTimestamp(result.expiresAt)),
    )
    ScheduleField(id, R.string.schedule_id, validNoteId(id)) {
        id = it
        actions.changed(true)
    }
    if (!validNoteId(id)) Text(stringResource(R.string.uia_notes_id_rule))
    ScheduleField(zone, R.string.schedule_zone, zoneName.matches(zone) && runCatching { ZoneId.of(zone) }.isSuccess) {
        zone = it
        actions.changed(true)
    }
    ScheduleField(dueText, R.string.schedule_when, due != null) {
        dueText = it
        actions.changed(true)
    }
    ScheduleField(expiryText, R.string.schedule_expiry, expiry != null) {
        expiryText = it
        actions.changed(true)
    }
    if (!valid) Text(stringResource(R.string.schedule_time_rule))
    OutlinedButton(enabled = valid && actions.canChange, onClick = {
        if (valid && due != null && expiry != null) {
            actions.load(Command.PreviewReminder(index.toUInt(), id, due.toString(), zone, expiry.toString()))
        }
    }) { Text(stringResource(R.string.owner_preview)) }
    TextButton(onClick = {
        actions.changed(false)
        selected = null
    }) { Text(stringResource(R.string.uia_notes_discard)) }
}

@Composable
private fun scheduleIdentity(row: MobilePersonalUiaSchedule): String {
    val label = stringResource(R.string.uia_notes_revision, row.id, row.revision.toString())
    val kind = stringResource(row.kind.scheduleLabel())
    val status = stringResource(row.status.scheduleLabel())
    val prior = row.nextDue?.let { exactScheduleTime(it, row.timeZone) }.orEmpty()
    return "$label · $kind · $status\n$prior"
}

@Composable
internal fun SchedulePreview(result: Outcome.ScheduleReview, actions: OwnerActions) {
    val summary = when (val change = result.change) {
        is Change.Remind -> {
            val label = stringResource(R.string.schedule_create, change.id)
            val note = stringResource(R.string.uia_notes_revision, change.note, change.noteRevision.toString())
            val due = stringResource(R.string.uia_schedule_next, exactScheduleTime(change.dueAt, change.timeZone))
            val expires = stringResource(R.string.uia_schedule_until, exactScheduleTime(change.expiresAt, change.timeZone))
            val message = stringResource(R.string.schedule_message)
            "$label\n$note\n$due\n$expires\n\n$message\n${change.message}"
        }
        is Change.Snooze -> {
            val due = exactScheduleTime(change.dueAt, change.row.timeZone)
            scheduleIdentity(change.row) + "\n" + stringResource(R.string.schedule_move, due)
        }
        is Change.Pause -> scheduleIdentity(change.row) + "\n" + stringResource(R.string.uia_automation_pause_confirm)
        is Change.Cancel -> scheduleIdentity(change.row) + "\n" + stringResource(R.string.schedule_cancel_confirm)
    }
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.ConfirmSchedule, summary)
    }) { Text(stringResource(R.string.owner_review)) }
}

internal fun Step.changesSchedule(): Boolean = this == Step.Confirm

internal enum class TimingMode(val label: Int) {
    ONCE(R.string.uia_automation_mode_once),
    INTERVAL(R.string.uia_automation_mode_interval),
    DAILY(R.string.uia_automation_mode_daily),
    WEEKLY(R.string.uia_automation_mode_weekly),
    MONTHLY(R.string.uia_automation_mode_monthly);

    /** Reminders have an exact time. A research watch checks more than once. */
    fun suits(research: Boolean) = this != if (research) ONCE else INTERVAL
}

/** Unchecked text of the timing form. Only [timing] turns it into a request. */
internal data class TimingInput(
    val mode: TimingMode,
    val research: Boolean,
    val zone: String = ZoneId.systemDefault().id,
    val due: String = "",
    val expiry: String = "",
    val minutes: String = "",
    val runs: String = "",
    val time: String = "",
    val firstDay: String = "",
    val monthDay: String = "",
    val weekdays: Set<Weekday> = emptySet(),
    val byRuns: Boolean = false,
    val lastDay: String = "",
)

private fun zoneOf(text: String): ZoneId? =
    if (zoneName.matches(text)) runCatching { ZoneId.of(text) }.getOrNull() else null

private fun localTime(time: String, zone: String): String =
    runCatching { ownerTime.withZone(ZoneId.of(zone)).format(Instant.parse(time)) }.getOrDefault("")

/** A prefilled field has minute precision. Left as it is, it means the
 * stored instant and not its rounded form. */
private fun typedInstant(text: String, zone: String, stored: String?): Instant? =
    if (stored != null && text.isNotEmpty() && text == localTime(stored, zone)) Instant.parse(stored)
    else ownerInstant(text, zone)

private fun localDay(text: String): LocalDate? =
    if (text.length == 10) runCatching { LocalDate.parse(text) }.getOrNull() else null

private fun count(text: String, allowed: IntRange): Int? = text.toIntOrNull()?.takeIf { it in allowed }

/** The host plans at most 366 days ahead and never beyond the grant. */
private fun latestEnd(now: Instant, grantEnd: String): Instant =
    minOf(Instant.parse(grantEnd), now.plus(Duration.ofDays(366)))

private fun Timing.zone(): String = when (this) {
    is Timing.Once -> timeZone
    is Timing.Interval -> timeZone
    is Timing.Calendar -> timeZone
}

private fun Timing.endsAt(): String = when (this) {
    is Timing.Once -> expiresAt
    is Timing.Interval -> expiresAt
    is Timing.Calendar -> expiresAt
}

private fun Timing.startsAt(): String = when (this) {
    is Timing.Once -> dueAt
    is Timing.Interval -> firstDue
    is Timing.Calendar -> startsAt
}

/** Null if a value is missing or unusable. The host resolves the calendar. */
internal fun TimingInput.timing(checkedAt: String, grantEnd: String, previous: Timing? = null): Timing? = runCatching {
    val place = zoneOf(zone) ?: return null
    val now = Instant.parse(checkedAt)
    val limit = latestEnd(now, grantEnd)
    val stored = listOfNotNull(previous?.startsAt(), previous?.endsAt())
    fun exact(time: Instant) = stored.firstOrNull { Instant.parse(it) == time } ?: time.toString()
    // Only an empty field has a default. An unreadable end stays invalid.
    fun closing(default: Instant?): Instant? =
        if (expiry.isBlank()) default?.coerceAtMost(limit) else typedInstant(expiry, zone, previous?.endsAt())
    fun fits(start: Instant, end: Instant) = start < end && end > now && end <= limit
    when (mode) {
        TimingMode.ONCE -> {
            val start = typedInstant(due, zone, (previous as? Timing.Once)?.dueAt) ?: return null
            val end = closing(start.plus(Duration.ofDays(1))) ?: return null
            if (research || start <= now || !fits(start, end)) null
            else Timing.Once(exact(start), zone, exact(end))
        }
        TimingMode.INTERVAL -> {
            val first = (previous as? Timing.Interval)?.firstDue
            val start = typedInstant(due, zone, first) ?: return null
            val gap = count(minutes, 5..129_600) ?: return null
            val limitRuns = count(runs, 2..64) ?: return null
            val end = closing(null) ?: return null
            val known = start > now || (first != null && start == Instant.parse(first))
            if (!research || !known || !fits(start, end)) null
            else Timing.Interval(exact(start), zone, (gap * 60).toUInt(), limitRuns.toUShort(), exact(end))
        }
        TimingMode.DAILY, TimingMode.WEEKLY, TimingMode.MONTHLY -> {
            val prior = previous as? Timing.Calendar
            val wall = parseQuietMinute(time) ?: return null
            val rule = when (mode) {
                TimingMode.WEEKLY -> {
                    if (weekdays.isEmpty()) return null
                    Rule.Weekdays(Weekday.entries.filter { it in weekdays })
                }
                TimingMode.MONTHLY -> Rule.MonthDay((count(monthDay, 1..31) ?: return null).toUByte())
                else -> Rule.Daily
            }
            val start = if (firstDay.isBlank()) prior?.let { Instant.parse(it.startsAt) } ?: now
                else maxOf((localDay(firstDay) ?: return null).atStartOfDay(place).toInstant(), now)
            val finish: RuleEnd
            val end: Instant
            if (byRuns) {
                finish = RuleEnd.Count((count(runs, 2..if (research) 64 else 366) ?: return null).toUShort())
                end = closing(if (research) null else now.plus(Duration.ofDays(365))) ?: return null
            } else {
                val last = localDay(lastDay) ?: return null
                val kept = prior?.takeIf {
                    it.timeZone == zone && (it.end as? RuleEnd.Until)?.date == last.toString()
                }
                finish = RuleEnd.Until(last.toString())
                end = if (kept != null) Instant.parse(kept.expiresAt)
                    else last.plusDays(1).atStartOfDay(place).toInstant()
            }
            val jitter = prior?.jitterSeconds?.takeIf { research } ?: 0u
            if (!fits(start, end)) null
            else Timing.Calendar(zone, rule, wall.toUShort(), finish, jitter, exact(start), exact(end))
        }
    }
}.getOrNull()

internal fun Timing.input(research: Boolean): TimingInput = when (this) {
    is Timing.Once -> TimingInput(
        TimingMode.ONCE, research, timeZone,
        due = localTime(dueAt, timeZone), expiry = localTime(expiresAt, timeZone),
    )
    is Timing.Interval -> TimingInput(
        TimingMode.INTERVAL, research, timeZone,
        due = localTime(firstDue, timeZone), expiry = localTime(expiresAt, timeZone),
        // A rounded interval would silently change the schedule.
        minutes = if (seconds % 60u == 0u) (seconds / 60u).toString() else "",
        runs = maxRuns.toString(),
    )
    is Timing.Calendar -> {
        val rule = this.rule
        val end = this.end
        TimingInput(
            when (rule) {
                is Rule.Daily -> TimingMode.DAILY
                is Rule.Weekdays -> TimingMode.WEEKLY
                is Rule.MonthDay -> TimingMode.MONTHLY
            },
            research, timeZone,
            expiry = if (end is RuleEnd.Count) localTime(expiresAt, timeZone) else "",
            runs = if (end is RuleEnd.Count) end.runs.toString() else "",
            time = quietMinuteLabel(wallMinute.toInt()),
            monthDay = if (rule is Rule.MonthDay) rule.day.toString() else "",
            weekdays = if (rule is Rule.Weekdays) rule.days.toSet() else emptySet(),
            byRuns = end is RuleEnd.Count,
            lastDay = if (end is RuleEnd.Until) end.date else "",
        )
    }
}

/** An expired schedule never resumes without a new end. */
internal fun needsNewEnd(row: AutomationRow, checkedAt: String): Boolean =
    row.status == RowStatus.EXPIRED ||
        runCatching { Instant.parse(row.timing.endsAt()) <= Instant.parse(checkedAt) }.getOrDefault(true)

internal fun validNewEnd(end: Instant?, checkedAt: String, grantEnd: String): Boolean = end != null && runCatching {
    val now = Instant.parse(checkedAt)
    end > now && end <= latestEnd(now, grantEnd)
}.getOrDefault(false)

internal fun validResearchUrl(text: String): Boolean {
    if (text.length > 2048 || !text.startsWith("https://")) return false
    if (text.any { it !in '!'..'~' || it in "?#\\" }) return false
    val authority = text.removePrefix("https://").substringBefore('/')
    return authority.isNotEmpty() && '@' !in authority
}

internal fun validResearchTerm(text: String): Boolean =
    validOwnerText(text, 128, multiline = false) && text == text.trim()

private fun Kind.automationLabel() = when (this) {
    Kind.REMINDER -> R.string.uia_schedule_reminder
    Kind.RESEARCH -> R.string.uia_schedule_research
    Kind.SETUP_HEALTH -> R.string.uia_schedule_setup
    Kind.PERSONA_ANNIVERSARY -> R.string.uia_schedule_anniversary
    Kind.BRIEFING -> R.string.uia_automation_kind_briefing
    Kind.REFLECT -> R.string.uia_automation_kind_reflect
    Kind.GOAL_REVISIT -> R.string.uia_automation_kind_goal
    Kind.SURVEY -> R.string.uia_automation_kind_survey
}

private fun RowStatus.automationLabel() = when (this) {
    RowStatus.SCHEDULED -> R.string.uia_schedule_planned
    RowStatus.PAUSED -> R.string.uia_schedule_paused
    RowStatus.CANCELLED -> R.string.uia_schedule_cancelled
    RowStatus.FINISHED -> R.string.uia_schedule_finished
    RowStatus.EXPIRED -> R.string.uia_schedule_expired
    RowStatus.SOURCE_CHANGED -> R.string.uia_schedule_source_changed
    RowStatus.SOURCE_FORGOTTEN -> R.string.uia_automation_source_forgotten
    RowStatus.REVOKED -> R.string.uia_schedule_revoked
}

private fun RowStatus.explanation(): Int? = when (this) {
    RowStatus.PAUSED -> R.string.uia_automation_paused_hint
    RowStatus.EXPIRED -> R.string.uia_automation_expired_hint
    RowStatus.REVOKED -> R.string.uia_automation_revoked_hint
    RowStatus.SCHEDULED, RowStatus.CANCELLED, RowStatus.FINISHED,
    RowStatus.SOURCE_CHANGED, RowStatus.SOURCE_FORGOTTEN -> null
}

/** Whole minutes, with the remaining seconds only if there are any. */
private fun minuteLabel(seconds: UInt): String {
    val rest = seconds % 60u
    val whole = (seconds / 60u).toString()
    return if (rest == 0u) whole else whole + ":" + rest.toString().padStart(2, '0')
}

@Composable
private fun weekdayLabel(day: Weekday): String =
    DayOfWeek.of(day.ordinal + 1).getDisplayName(TextStyle.SHORT_STANDALONE, LocalConfiguration.current.locales[0])

@Composable
private fun noteLabel(source: NoteSource): String =
    stringResource(R.string.uia_automation_note, source.note, source.revision.toString())

@Composable
private fun notifyLabel(notify: Boolean): String =
    stringResource(if (notify) R.string.uia_automation_notify_on else R.string.uia_automation_notify_off)

/** A new end also replaces the last day of a calendar rule. */
@Composable
private fun timingText(timing: Timing, newEnd: String? = null): String {
    val until = if (newEnd == null)
        stringResource(R.string.uia_schedule_until, exactScheduleTime(timing.endsAt(), timing.zone()))
        else stringResource(R.string.uia_automation_new_end, exactScheduleTime(newEnd, timing.zone()))
    val lines = when (timing) {
        is Timing.Once -> listOf(
            stringResource(R.string.uia_automation_at_once, exactScheduleTime(timing.dueAt, timing.timeZone)),
        )
        is Timing.Interval -> listOf(
            stringResource(
                R.string.uia_automation_every_minutes, minuteLabel(timing.seconds), timing.maxRuns.toString(),
            ),
            stringResource(R.string.uia_automation_from, exactScheduleTime(timing.firstDue, timing.timeZone)),
        )
        is Timing.Calendar -> {
            val time = quietMinuteLabel(timing.wallMinute.toInt()) + " · " + timing.timeZone
            val rule = when (val rule = timing.rule) {
                is Rule.Daily -> stringResource(R.string.uia_automation_every_day, time)
                is Rule.Weekdays -> {
                    val days = rule.days.map { weekdayLabel(it) }.joinToString(", ")
                    stringResource(R.string.uia_automation_every_week, days, time)
                }
                is Rule.MonthDay -> stringResource(R.string.uia_automation_every_month, rule.day.toString(), time)
            }
            val end = when (val end = timing.end) {
                is RuleEnd.Until ->
                    if (newEnd == null) stringResource(R.string.uia_automation_until_day, end.date) else null
                is RuleEnd.Count -> stringResource(R.string.uia_automation_until_runs, end.runs.toString())
            }
            val start = stringResource(
                R.string.uia_automation_from, exactScheduleTime(timing.startsAt, timing.timeZone),
            )
            val delay = if (timing.jitterSeconds == 0u) null
                else stringResource(R.string.uia_automation_delay, minuteLabel(timing.jitterSeconds))
            listOfNotNull(rule, start, end, delay)
        }
    }
    return (lines + until).joinToString("\n")
}

@Composable
private fun AutomationIdentity(row: AutomationRow) {
    Text(
        stringResource(R.string.uia_notes_revision, row.id, row.revision.toString()),
        style = MaterialTheme.typography.titleSmall,
    )
    Text(stringResource(row.kind.automationLabel()) + " · " + stringResource(row.status.automationLabel()))
}

@Composable
private fun AutomationSummary(row: AutomationRow) {
    val zone = row.timing.zone()
    AutomationIdentity(row)
    row.status.explanation()?.let { Text(stringResource(it)) }
    Text(timingText(row.timing))
    Text(stringResource(R.string.uia_schedule_zone, zone, row.runs.toString()))
    row.nextDue?.let { Text(stringResource(R.string.uia_schedule_next, exactScheduleTime(it, zone))) }
    row.lastRunAt?.let { Text(stringResource(R.string.uia_schedule_previous, exactScheduleTime(it, zone))) }
    row.source?.let { Text(noteLabel(it)) }
    row.url?.let { Text(stringResource(R.string.uia_automation_page, it)) }
    row.term?.let { Text(stringResource(R.string.uia_automation_term_local, it)) }
    row.notifyChanges?.let { Text(notifyLabel(it)) }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun TimingForm(input: TimingInput, valid: Boolean, change: (TimingInput) -> Unit) {
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (mode in TimingMode.entries) {
            if (mode.suits(input.research)) FilterChip(
                selected = input.mode == mode, onClick = { change(input.copy(mode = mode)) },
                label = { Text(stringResource(mode.label)) },
            )
        }
    }
    ScheduleField(input.zone, R.string.schedule_zone, zoneOf(input.zone) != null) { change(input.copy(zone = it)) }
    when (input.mode) {
        TimingMode.ONCE -> DueField(input, change)
        TimingMode.INTERVAL -> {
            DueField(input, change)
            ScheduleField(
                input.minutes, R.string.uia_automation_minutes,
                count(input.minutes, 5..129_600) != null, KeyboardType.Number,
            ) { change(input.copy(minutes = it)) }
            RunsField(input, change)
        }
        TimingMode.DAILY, TimingMode.WEEKLY, TimingMode.MONTHLY -> {
            if (input.mode == TimingMode.WEEKLY) FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                for (day in Weekday.entries) {
                    val chosen = day in input.weekdays
                    FilterChip(
                        selected = chosen, label = { Text(weekdayLabel(day)) },
                        onClick = {
                            change(input.copy(weekdays = if (chosen) input.weekdays - day else input.weekdays + day))
                        },
                    )
                }
            }
            if (input.mode == TimingMode.MONTHLY) ScheduleField(
                input.monthDay, R.string.uia_automation_month_day,
                count(input.monthDay, 1..31) != null, KeyboardType.Number,
            ) { change(input.copy(monthDay = it)) }
            ScheduleField(input.time, R.string.uia_automation_time, parseQuietMinute(input.time) != null) {
                change(input.copy(time = it))
            }
            ScheduleField(input.firstDay, R.string.uia_automation_first_day, localDay(input.firstDay) != null) {
                change(input.copy(firstDay = it))
            }
            FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
                FilterChip(
                    selected = !input.byRuns, onClick = { change(input.copy(byRuns = false)) },
                    label = { Text(stringResource(R.string.uia_automation_end_day_choice)) },
                )
                FilterChip(
                    selected = input.byRuns, onClick = { change(input.copy(byRuns = true)) },
                    label = { Text(stringResource(R.string.uia_automation_end_runs_choice)) },
                )
            }
            if (input.byRuns) RunsField(input, change)
            else ScheduleField(input.lastDay, R.string.uia_automation_last_day, localDay(input.lastDay) != null) {
                change(input.copy(lastDay = it))
            }
        }
    }
    val dated = input.mode == TimingMode.ONCE || input.mode == TimingMode.INTERVAL || input.byRuns
    if (dated) {
        ScheduleField(input.expiry, R.string.schedule_expiry, ownerInstant(input.expiry, input.zone) != null) {
            change(input.copy(expiry = it))
        }
        if (!input.research) Text(stringResource(R.string.uia_automation_expiry_optional))
    }
    if (input.research) Text(stringResource(R.string.uia_automation_research_limit))
    if (!valid) Text(stringResource(R.string.uia_automation_timing_rule))
}

@Composable
private fun DueField(input: TimingInput, change: (TimingInput) -> Unit) =
    ScheduleField(input.due, R.string.schedule_when, ownerInstant(input.due, input.zone) != null) {
        change(input.copy(due = it))
    }

@Composable
private fun RunsField(input: TimingInput, change: (TimingInput) -> Unit) = ScheduleField(
    input.runs, R.string.uia_automation_runs,
    count(input.runs, 2..if (input.research) 64 else 366) != null, KeyboardType.Number,
) { change(input.copy(runs = it)) }

@Composable
private fun ResearchFields(url: String, term: String, changeUrl: (String) -> Unit, changeTerm: (String) -> Unit) {
    ScheduleField(url, R.string.uia_automation_url, validResearchUrl(url), KeyboardType.Uri, changeUrl)
    if (!validResearchUrl(url)) Text(stringResource(R.string.uia_automation_url_rule))
    ScheduleField(term, R.string.uia_automation_term, validResearchTerm(term), change = changeTerm)
    if (!validResearchTerm(term)) Text(stringResource(R.string.uia_automation_term_rule))
}

@Composable
private fun PreviewStep(enabled: Boolean, actions: OwnerActions, step: () -> Step?) {
    OutlinedButton(enabled = enabled && actions.canChange, onClick = {
        step()?.let { actions.load(Command.Automation(it)) }
    }) { Text(stringResource(R.string.owner_preview)) }
}

@Composable
private fun NoteSearch(title: Int, row: UInt?, actions: OwnerActions) {
    var query by remember { mutableStateOf("") }
    val valid = validNoteText(query, query = true)
    ScheduleField(query, R.string.uia_notes_search, valid) { query = it }
    if (!valid) Text(stringResource(R.string.uia_notes_search_rule))
    OutlinedButton(enabled = valid && actions.canChange, onClick = {
        actions.load(Command.Automation(Step.Notes(query, row)))
    }) { Text(stringResource(title)) }
}

private enum class EditPart { TIME, RESEARCH, NOTE, END }

private data class RowEdit(val index: Int, val part: EditPart)

@Composable
private fun TimeEditor(page: AutomationPage.Schedules, index: Int, actions: OwnerActions) {
    val row = page.rows[index]
    val before = remember { row.timing.input(row.kind == Kind.RESEARCH) }
    var input by remember { mutableStateOf(before) }
    val timing = input.timing(page.checkedAt, page.expiresAt, row.timing)
    TimingForm(input, timing != null) {
        input = it
        actions.changed(it != before)
    }
    PreviewStep(timing != null && timing != row.timing, actions) {
        timing?.let { Step.Edit(index.toUInt(), timing = it, url = null, term = null, notifyChanges = null) }
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun ResearchEditor(row: AutomationRow, index: Int, actions: OwnerActions) {
    var url by remember { mutableStateOf(row.url.orEmpty()) }
    var term by remember { mutableStateOf(row.term.orEmpty()) }
    // Null as long as the host did not report the setting and nothing is chosen.
    var notify by remember { mutableStateOf(row.notifyChanges) }
    val changed = url != row.url || term != row.term || notify != row.notifyChanges
    ResearchFields(
        url, term,
        changeUrl = {
            url = it
            actions.changed(true)
        },
        changeTerm = {
            term = it
            actions.changed(true)
        },
    )
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in listOf(true, false)) {
            FilterChip(
                selected = notify == choice, label = { Text(notifyLabel(choice)) },
                onClick = {
                    notify = choice
                    actions.changed(true)
                },
            )
        }
    }
    PreviewStep(changed && validResearchUrl(url) && validResearchTerm(term), actions) {
        Step.Edit(
            index.toUInt(), timing = null, url = url.takeIf { it != row.url },
            term = term.takeIf { it != row.term }, notifyChanges = notify.takeIf { it != row.notifyChanges },
        )
    }
}

@Composable
private fun EndEditor(page: AutomationPage.Schedules, index: Int, actions: OwnerActions) {
    var text by remember { mutableStateOf("") }
    val zone = page.rows[index].timing.zone()
    val end = ownerInstant(text, zone)
    val valid = validNewEnd(end, page.checkedAt, page.expiresAt)
    Text(stringResource(R.string.uia_automation_expired_hint))
    Text(stringResource(R.string.uia_schedule_zone, zone, page.rows[index].runs.toString()))
    ScheduleField(text, R.string.schedule_expiry, valid) {
        text = it
        actions.changed(it.isNotEmpty())
    }
    if (!valid) Text(stringResource(R.string.uia_automation_timing_rule))
    PreviewStep(valid, actions) { end?.let { Step.Resume(index.toUInt(), it.toString()) } }
}

@Composable
private fun AutomationSchedules(page: AutomationPage.Schedules, actions: OwnerActions) {
    var editing by remember { mutableStateOf<RowEdit?>(null) }
    val edit = editing
    ScheduleGrantEnd(page.expiresAt)
    if (edit != null) {
        val row = page.rows[edit.index]
        AutomationIdentity(row)
        when (edit.part) {
            EditPart.TIME -> TimeEditor(page, edit.index, actions)
            EditPart.RESEARCH -> ResearchEditor(row, edit.index, actions)
            EditPart.NOTE -> NoteSearch(R.string.uia_automation_change_note, edit.index.toUInt(), actions)
            EditPart.END -> EndEditor(page, edit.index, actions)
        }
        TextButton(onClick = {
            actions.changed(false)
            editing = null
        }) { Text(stringResource(R.string.uia_notes_discard)) }
        return
    }

    if (!page.reminders) Text(stringResource(R.string.uia_automation_no_reminders))
    if (!page.research) Text(stringResource(R.string.uia_automation_no_research))
    if (page.reminders || page.research) NoteSearch(R.string.uia_automation_new, null, actions)
    if (page.rows.isEmpty()) Text(stringResource(R.string.uia_automation_empty))
    page.rows.forEachIndexed { position, row ->
        HorizontalDivider()
        AutomationSummary(row)
        if (row.busy) Text(stringResource(R.string.schedule_busy))
        if (row.canEdit) {
            OutlinedButton(enabled = actions.canChange, onClick = {
                editing = RowEdit(position, EditPart.TIME)
            }) { Text(stringResource(R.string.uia_automation_change_time)) }
            if (row.kind == Kind.RESEARCH) OutlinedButton(enabled = actions.canChange, onClick = {
                editing = RowEdit(position, EditPart.RESEARCH)
            }) { Text(stringResource(R.string.uia_automation_change_research)) }
            OutlinedButton(enabled = actions.canChange, onClick = {
                editing = RowEdit(position, EditPart.NOTE)
            }) { Text(stringResource(R.string.uia_automation_change_note)) }
        }
        if (row.canResume) OutlinedButton(enabled = actions.canChange, onClick = {
            if (needsNewEnd(row, page.checkedAt)) {
                editing = RowEdit(position, EditPart.END)
            } else {
                actions.load(Command.Automation(Step.Resume(position.toUInt(), null)))
            }
        }) { Text(stringResource(R.string.uia_automation_resume)) }
        if (row.canRun) OutlinedButton(enabled = actions.canChange, onClick = {
            actions.load(Command.Automation(Step.RunNow(position.toUInt())))
        }) { Text(stringResource(R.string.uia_schedule_run_now)) }
        // A run can wait for exactly this answer, so a busy row still takes it.
        if (row.busy && row.pendingWebsites.isNotEmpty()) Text(stringResource(R.string.uia_schedule_run_website))
        for (host in row.pendingWebsites) {
            Text(stringResource(R.string.uia_automation_domains_waiting, host))
            for (allow in listOf(true, false)) OutlinedButton(enabled = actions.canChange, onClick = {
                actions.load(Command.Automation(Step.DecideWebsite(position.toUInt(), host, allow)))
            }) {
                Text(stringResource(
                    if (allow) R.string.uia_automation_domain_allow else R.string.uia_automation_domain_refuse, host,
                ))
            }
        }
    }
    if (page.more) TextButton(onClick = { actions.load(Command.Next) }) {
        Text(stringResource(R.string.uia_notes_next_page))
    }
}

@OptIn(ExperimentalLayoutApi::class)
@Composable
private fun AutomationNotes(page: AutomationPage.Notes, actions: OwnerActions) {
    val target = page.target
    var selected by remember { mutableStateOf<Int?>(null) }
    val index = selected
    if (target != null) AutomationIdentity(target)
    if (index == null) {
        if (page.notes.isEmpty()) Text(stringResource(R.string.schedule_no_notes))
        page.notes.forEachIndexed { position, note ->
            val used = target?.source == NoteSource(note.id, note.revision)
            HorizontalDivider()
            NoteSummary(note, showExcerpt = true)
            TextButton(enabled = actions.canChange && !used, onClick = {
                if (target == null) {
                    selected = position
                } else {
                    actions.load(Command.Automation(Step.UseNote(position.toUInt())))
                }
            }) {
                Text(
                    if (target == null) stringResource(R.string.schedule_use, note.id)
                    else stringResource(R.string.uia_automation_use_note),
                )
            }
        }
        if (page.more) TextButton(onClick = { actions.load(Command.Next) }) {
            Text(stringResource(R.string.uia_notes_next_page))
        }
        return
    }

    var id by remember { mutableStateOf("") }
    var url by remember { mutableStateOf("") }
    var term by remember { mutableStateOf("") }
    var notify by remember { mutableStateOf(true) }
    var input by remember {
        mutableStateOf(
            if (page.reminders) TimingInput(TimingMode.ONCE, research = false)
            else TimingInput(TimingMode.INTERVAL, research = true),
        )
    }
    val research = input.research
    val timing = input.timing(page.checkedAt, page.expiresAt)
    val complete = !research || (validResearchUrl(url) && validResearchTerm(term))
    NoteSummary(page.notes[index], showExcerpt = true)
    ScheduleGrantEnd(page.expiresAt)
    FlowRow(horizontalArrangement = Arrangement.spacedBy(6.dp)) {
        for (choice in listOf(false, true)) {
            if (if (choice) page.research else page.reminders) FilterChip(
                selected = research == choice,
                label = { Text(stringResource((if (choice) Kind.RESEARCH else Kind.REMINDER).automationLabel())) },
                onClick = {
                    val mode = input.mode.takeIf { it.suits(choice) }
                        ?: if (choice) TimingMode.INTERVAL else TimingMode.ONCE
                    input = input.copy(research = choice, mode = mode)
                    actions.changed(true)
                },
            )
        }
    }
    ScheduleField(id, R.string.schedule_id, validNoteId(id)) {
        id = it
        actions.changed(true)
    }
    if (!validNoteId(id)) Text(stringResource(R.string.uia_notes_id_rule))
    if (research) {
        ResearchFields(
            url, term,
            changeUrl = {
                url = it
                actions.changed(true)
            },
            changeTerm = {
                term = it
                actions.changed(true)
            },
        )
        Row(
            Modifier.fillMaxWidth().toggleable(notify, role = Role.Checkbox) {
                notify = it
                actions.changed(true)
            },
            verticalAlignment = Alignment.CenterVertically,
        ) {
            Checkbox(checked = notify, onCheckedChange = null)
            Text(stringResource(R.string.uia_automation_notify))
        }
    }
    TimingForm(input, timing != null) {
        input = it
        actions.changed(true)
    }
    PreviewStep(validNoteId(id) && complete && timing != null, actions) {
        timing?.let {
            if (research) Step.CreateResearch(index.toUInt(), id, url, term, it, notify)
            else Step.CreateReminder(index.toUInt(), id, it)
        }
    }
    TextButton(onClick = {
        actions.changed(false)
        selected = null
    }) { Text(stringResource(R.string.uia_notes_discard)) }
}

private fun AutomationChange.zone(): String = when (this) {
    is AutomationChange.CreateReminder -> timing.zone()
    is AutomationChange.CreateResearch -> timing.zone()
    is AutomationChange.Edit -> (timing ?: row.timing).zone()
    is AutomationChange.Resume -> row.timing.zone()
    is AutomationChange.DecideWebsite -> row.timing.zone()
    is AutomationChange.RunNow -> row.timing.zone()
}

/** The search term that applies after this change. */
private fun AutomationChange.searchTerm(): String? = when (this) {
    is AutomationChange.CreateReminder -> null
    is AutomationChange.CreateResearch -> term
    is AutomationChange.Edit -> term ?: row.term
    is AutomationChange.Resume -> row.term
    is AutomationChange.DecideWebsite -> null
    is AutomationChange.RunNow -> row.term
}

@Composable
private fun changeText(change: AutomationChange): String {
    val lines = mutableListOf<String>()
    when (change) {
        is AutomationChange.CreateReminder -> {
            lines += stringResource(R.string.uia_automation_create_reminder, change.id)
            lines += noteLabel(change.source)
            lines += timingText(change.timing)
        }
        is AutomationChange.CreateResearch -> {
            lines += stringResource(R.string.uia_automation_create_research, change.id)
            lines += noteLabel(change.source)
            lines += timingText(change.timing)
            lines += notifyLabel(change.notifyChanges)
        }
        is AutomationChange.Edit -> {
            val timing = change.timing
            val source = change.source
            val url = change.url
            val term = change.term
            val notify = change.notifyChanges
            lines += stringResource(R.string.uia_automation_edit, change.row.id, change.row.revision.toString())
            if (timing != null) lines += timingText(timing)
            if (source != null) lines += noteLabel(source)
            if (url != null) lines += stringResource(R.string.uia_automation_page, url)
            if (term != null) lines += stringResource(R.string.uia_automation_term_local, term)
            if (notify != null) lines += notifyLabel(notify)
        }
        is AutomationChange.Resume -> {
            lines += stringResource(
                R.string.uia_automation_resume_confirm, change.row.id, change.row.revision.toString(),
            )
            lines += timingText(change.row.timing, change.expiresAt)
        }
        is AutomationChange.DecideWebsite -> lines += stringResource(
            if (change.allow) R.string.uia_automation_website_allow_confirm else R.string.uia_automation_website_refuse_confirm,
            change.host, change.row.id,
        )
        is AutomationChange.RunNow -> {
            val row = change.row
            lines += stringResource(R.string.uia_schedule_run_confirm, row.id, row.revision.toString())
            lines += stringResource(R.string.uia_schedule_run_counts)
            row.nextDue?.let {
                lines += stringResource(R.string.uia_schedule_run_regular, exactScheduleTime(it, row.timing.zone()))
            }
            if (row.kind == Kind.SURVEY) lines += stringResource(R.string.uia_schedule_run_websites)
        }
    }
    return lines.joinToString("\n")
}

@Composable
private fun AutomationReview(page: AutomationPage.Review, actions: OwnerActions) {
    val change = page.change
    val zone = change.zone()
    val message = page.message
    val research = page.research
    val parts = mutableListOf(changeText(change))
    if (page.next.isNotEmpty()) parts += stringResource(R.string.uia_automation_next_runs) + "\n" +
        page.next.joinToString("\n") { exactScheduleTime(it, zone) }
    if (message != null) parts += stringResource(R.string.schedule_message) + "\n" + message
    if (research != null) {
        val interval = research.intervalSeconds
        val lines = mutableListOf(stringResource(R.string.uia_automation_page, research.url))
        lines += stringResource(R.string.uia_automation_method)
        lines += if (interval == null) stringResource(R.string.uia_automation_by_calendar)
            else stringResource(R.string.uia_automation_interval, minuteLabel(interval))
        lines += stringResource(
            R.string.uia_automation_requests, research.dailyRequests.toString(), research.dailyLimit.toString(),
        )
        lines += stringResource(R.string.uia_automation_approval_end, exactScheduleTime(research.endsAt, zone))
        change.searchTerm()?.let { lines += stringResource(R.string.uia_automation_term_local, it) }
        lines += stringResource(R.string.uia_automation_approval_warning)
        parts += lines.joinToString("\n")
    }
    val summary = parts.joinToString("\n\n")
    Text(summary)
    OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.Automation(Step.Confirm), summary)
    }) { Text(stringResource(R.string.owner_review)) }
}

/** An unconfirmed run is settled only by the identical request. */
@Composable
private fun ExtraRun(page: AutomationPage.RunNow, actions: OwnerActions) {
    val text = stringResource(when (page.state) {
        MobileRunNowState.UNAVAILABLE -> R.string.uia_schedule_run_unavailable
        MobileRunNowState.PROTECTED -> R.string.uia_schedule_run_protected
        MobileRunNowState.UNCONFIRMED -> R.string.uia_schedule_run_unconfirmed
    }, page.schedule)
    Text(text)
    if (page.state == MobileRunNowState.UNCONFIRMED) OutlinedButton(enabled = actions.canChange, onClick = {
        actions.review(Command.Automation(Step.Confirm), text)
    }) { Text(stringResource(R.string.uia_schedule_run_again)) }
}

@Composable
internal fun AutomationView(view: AutomationPage, actions: OwnerActions) {
    when (view) {
        is AutomationPage.Schedules -> AutomationSchedules(view, actions)
        is AutomationPage.Notes -> AutomationNotes(view, actions)
        is AutomationPage.Review -> AutomationReview(view, actions)
        is AutomationPage.Applied -> {
            Text(stringResource(R.string.owner_applied, view.row.revision.toString()))
            if (view.replay) Text(stringResource(R.string.uia_notes_replay))
            AutomationSummary(view.row)
            if (view.row.busy) Text(stringResource(R.string.uia_schedule_run_open))
        }
        is AutomationPage.RunNow -> ExtraRun(view, actions)
    }
}
