package dev.harw.mobile

import androidx.annotation.StringRes
import androidx.compose.runtime.Composable
import androidx.compose.ui.platform.LocalConfiguration
import androidx.compose.ui.res.stringResource
import java.time.Instant
import java.time.ZoneId
import java.time.ZonedDateTime
import java.time.format.DateTimeFormatter
import java.time.format.FormatStyle

/** Short name of a rule. Null for an id this app does not know: the caller then shows the raw value. */
@StringRes
internal fun dodRuleTitle(rule: String?): Int? = when (rule) {
    "egress-flow" -> R.string.dod_look_rule_egress_flow_title
    "listener-new" -> R.string.dod_look_rule_listener_new_title
    "exec-writable-path" -> R.string.dod_look_rule_exec_writable_path_title
    "persistence-write" -> R.string.dod_look_rule_persistence_write_title
    "structure-drift" -> R.string.dod_look_rule_structure_drift_title
    "advisory-correlate" -> R.string.dod_look_rule_advisory_correlate_title
    "baseline-deviation" -> R.string.dod_look_rule_baseline_deviation_title
    "sensor-degraded" -> R.string.dod_look_rule_sensor_degraded_title
    "spool-degraded" -> R.string.dod_look_rule_spool_degraded_title
    "dispatch-starved" -> R.string.dod_look_rule_dispatch_starved_title
    else -> null
}

/** What a rule means, claiming no more than it proves. Null for an unknown id: the caller shows the raw value. */
@StringRes
internal fun dodRuleMeaning(rule: String?): Int? = when (rule) {
    "egress-flow" -> R.string.dod_look_rule_egress_flow_meaning
    "listener-new" -> R.string.dod_look_rule_listener_new_meaning
    "exec-writable-path" -> R.string.dod_look_rule_exec_writable_path_meaning
    "persistence-write" -> R.string.dod_look_rule_persistence_write_meaning
    "structure-drift" -> R.string.dod_look_rule_structure_drift_meaning
    "advisory-correlate" -> R.string.dod_look_rule_advisory_correlate_meaning
    "baseline-deviation" -> R.string.dod_look_rule_baseline_deviation_meaning
    "sensor-degraded" -> R.string.dod_look_rule_sensor_degraded_meaning
    "spool-degraded" -> R.string.dod_look_rule_spool_degraded_meaning
    "dispatch-starved" -> R.string.dod_look_rule_dispatch_starved_meaning
    else -> null
}

// The server sends some of these codes with hyphens and some with underscores.
private fun dodCode(value: String?): String? = value?.replace('-', '_')

/** What happened to a report. Null for an unknown code: the caller shows the raw value. */
@StringRes
internal fun dodOutcomeText(outcome: String?): Int? = when (dodCode(outcome)) {
    "notice" -> R.string.dod_look_outcome_notice
    "queued" -> R.string.dod_look_outcome_queued
    "question_opened" -> R.string.dod_look_outcome_question_opened
    "question_withdrawn", "withdrawn" -> R.string.dod_look_outcome_withdrawn
    "dropped" -> R.string.dod_look_outcome_dropped
    "starved" -> R.string.dod_look_outcome_starved
    "grouped" -> R.string.dod_look_outcome_grouped
    "merged" -> R.string.dod_look_outcome_merged
    "answer_saved" -> R.string.dod_look_outcome_answer_saved
    "unattributed" -> R.string.dod_look_outcome_unattributed
    "source_gap" -> R.string.dod_look_outcome_source_gap
    "failed" -> R.string.dod_look_outcome_failed
    "verdict" -> R.string.dod_look_outcome_verdict
    else -> null
}

/** Why something is missing or not working, as a full sentence. Null for an unknown code: the caller shows the raw value. */
@StringRes
internal fun dodReasonText(reason: String?): Int? = when (dodCode(reason)) {
    "other" -> R.string.dod_look_reason_other
    // Assessment of reports.
    "state_not_durable" -> R.string.dod_look_reason_state_not_durable
    "run_unsettled" -> R.string.dod_look_reason_run_unsettled
    "source_refused" -> R.string.dod_look_reason_source_refused
    // Gaps; the second names are the details of today's history rows.
    "missing_rows", "cursor_gap" -> R.string.dod_look_reason_missing_rows
    "unreadable_line" -> R.string.dod_look_reason_unreadable_line
    "legacy_coverage", "legacy_terminal_coverage" -> R.string.dod_look_reason_legacy_coverage
    "unrecorded", "unrecorded_gap" -> R.string.dod_look_reason_unrecorded
    // Origin of a report.
    "no_permission" -> R.string.dod_look_reason_no_permission
    "process_ended" -> R.string.dod_look_reason_process_ended
    "not_reported" -> R.string.dod_look_reason_not_reported
    "several_sources" -> R.string.dod_look_reason_several_sources
    "withheld" -> R.string.dod_look_reason_withheld
    "unverified_source" -> R.string.dod_look_reason_unverified_source
    // Sensors.
    "permanent" -> R.string.dod_look_reason_permanent
    "retries_exhausted" -> R.string.dod_look_reason_retries_exhausted
    "virtual_machine" -> R.string.dod_look_reason_virtual_machine
    "unsupported" -> R.string.dod_look_reason_unsupported
    "stale" -> R.string.dod_look_reason_stale
    "probe_degraded" -> R.string.dod_look_reason_probe_degraded
    else -> null
}

/** How a time is worded. An age is only given for the past hour, so clocks that differ never give a negative one. */
internal sealed interface DodWhen {
    data object Now : DodWhen
    data class Minutes(val count: Int) : DodWhen
    data class Today(val at: ZonedDateTime) : DodWhen
    data class Yesterday(val at: ZonedDateTime) : DodWhen
    data class On(val at: ZonedDateTime) : DodWhen
}

/** Both times are unix seconds. Null when the time is unknown or not a valid date. */
internal fun dodWhen(unix: Long?, now: Long, zone: ZoneId = ZoneId.systemDefault()): DodWhen? {
    if (unix == null) return null
    val (at, today) = runCatching {
        Instant.ofEpochSecond(unix).atZone(zone) to Instant.ofEpochSecond(now).atZone(zone)
    }.getOrNull() ?: return null
    // Both values are valid dates here, so the difference cannot overflow.
    val age = now - unix
    if (age in -60L..59L) return DodWhen.Now
    if (age in 60L..3599L) return DodWhen.Minutes((age / 60L).toInt())
    return when (today.toLocalDate().toEpochDay() - at.toLocalDate().toEpochDay()) {
        0L -> DodWhen.Today(at)
        1L -> DodWhen.Yesterday(at)
        else -> DodWhen.On(at)
    }
}

/** [dodWhen] in the language of the app. An unknown time says so. */
@Composable
internal fun dodWhenText(unix: Long?, now: Long): String {
    val locale = LocalConfiguration.current.locales[0]
    fun clock(at: ZonedDateTime) = DateTimeFormatter.ofLocalizedTime(FormatStyle.SHORT).withLocale(locale).format(at)
    return when (val time = dodWhen(unix, now)) {
        null -> dodTime(unix)
        DodWhen.Now -> stringResource(R.string.dod_look_time_now)
        is DodWhen.Minutes -> stringResource(R.string.dod_look_time_minutes, time.count)
        is DodWhen.Today -> stringResource(R.string.dod_look_time_today, clock(time.at))
        is DodWhen.Yesterday -> stringResource(R.string.dod_look_time_yesterday, clock(time.at))
        is DodWhen.On ->
            DateTimeFormatter.ofLocalizedDateTime(FormatStyle.MEDIUM, FormatStyle.SHORT).withLocale(locale).format(time.at)
    }
}
