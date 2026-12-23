package dev.harw.mobile

import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.runtime.Composable
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import androidx.compose.ui.Modifier
import androidx.compose.ui.res.stringResource
import uniffi.harw_mobile_ffi.MobileDefenseCheckLimits as CheckLimits
import uniffi.harw_mobile_ffi.MobileDefenseCheckSource as CheckSource
import uniffi.harw_mobile_ffi.MobileDefenseChecks
import uniffi.harw_mobile_ffi.MobileDefenseChecksState as ChecksState
import uniffi.harw_mobile_ffi.MobileDefenseConfidence as Confidence
import uniffi.harw_mobile_ffi.MobileDefenseControl as Control
import uniffi.harw_mobile_ffi.MobileDefenseControlChange as ControlChange
import uniffi.harw_mobile_ffi.MobileDefenseDecision as StoredDecision
import uniffi.harw_mobile_ffi.MobileDefenseDecisionUse as DecisionUse
import uniffi.harw_mobile_ffi.MobileDefenseField as LearnedTopic
import uniffi.harw_mobile_ffi.MobileDefenseFieldAction as TopicAction
import uniffi.harw_mobile_ffi.MobileDefenseFieldValue as TopicValue
import uniffi.harw_mobile_ffi.MobileDefenseLearnedField as LearnedRow
import uniffi.harw_mobile_ffi.MobileDefenseLearning
import uniffi.harw_mobile_ffi.MobileDefenseLesson as Lesson
import uniffi.harw_mobile_ffi.MobileDefenseLessonKind as LessonKind
import uniffi.harw_mobile_ffi.MobileDefenseLessonOrigin as LessonOrigin
import uniffi.harw_mobile_ffi.MobileDefenseLessonSource as LessonSource
import uniffi.harw_mobile_ffi.MobileDefenseMissing as Reason
import uniffi.harw_mobile_ffi.MobileDefensePermittedChecks as PermittedChecks
import uniffi.harw_mobile_ffi.MobileDefenseSuggestionState as SuggestionState
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodUncertainty
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

// What the host accepts for the checks of one assignment.
private val CHECK_READS = 1u..12u
private val CHECK_SECONDS = 20u..90u
private val CHECK_BUDGET = 1u..24u
private const val WORDING_BYTES = 240

internal fun defenseFieldLabel(field: LearnedTopic): Int = when (field) {
    LearnedTopic.DECISION_PATTERN -> R.string.uia_defense_field_pattern
    LearnedTopic.WORKING_STYLE -> R.string.uia_defense_field_style
    LearnedTopic.REVIEW_FOCUS -> R.string.uia_defense_field_focus
    LearnedTopic.LIMITATION -> R.string.uia_defense_field_limitation
    LearnedTopic.INCIDENT_LESSON -> R.string.uia_defense_field_lesson
    LearnedTopic.POLICY_IMPROVEMENT -> R.string.uia_defense_field_improvement
}

internal fun defenseFieldDetail(field: LearnedTopic): Int = when (field) {
    LearnedTopic.DECISION_PATTERN -> R.string.uia_defense_field_pattern_detail
    LearnedTopic.WORKING_STYLE -> R.string.uia_defense_field_style_detail
    LearnedTopic.REVIEW_FOCUS -> R.string.uia_defense_field_focus_detail
    LearnedTopic.LIMITATION -> R.string.uia_defense_field_limitation_detail
    LearnedTopic.INCIDENT_LESSON -> R.string.uia_defense_field_lesson_detail
    LearnedTopic.POLICY_IMPROVEMENT -> R.string.uia_defense_field_improvement_detail
}

/** What an observation of this field can say. Empty for a field that holds lessons. */
internal fun defenseFieldValues(field: LearnedTopic): List<TopicValue> = when (field) {
    LearnedTopic.DECISION_PATTERN -> listOf(TopicValue.OBSERVED, TopicValue.ONE_OFF)
    LearnedTopic.WORKING_STYLE -> listOf(TopicValue.SUMMARY_FIRST, TopicValue.EVIDENCE_FIRST)
    LearnedTopic.REVIEW_FOCUS -> listOf(TopicValue.EXPLAIN_UNCERTAINTY, TopicValue.EXPLAIN_IMPACT)
    LearnedTopic.LIMITATION, LearnedTopic.INCIDENT_LESSON, LearnedTopic.POLICY_IMPROVEMENT -> emptyList()
}

internal fun defenseValueLabel(value: TopicValue): Int = when (value) {
    TopicValue.OBSERVED -> R.string.uia_defense_value_kind_observed
    TopicValue.ONE_OFF -> R.string.uia_defense_value_kind_one_off
    TopicValue.SUMMARY_FIRST -> R.string.uia_defense_value_kind_summary
    TopicValue.EVIDENCE_FIRST -> R.string.uia_defense_value_kind_evidence
    TopicValue.EXPLAIN_UNCERTAINTY -> R.string.uia_defense_value_kind_uncertainty
    TopicValue.EXPLAIN_IMPACT -> R.string.uia_defense_value_kind_impact
}

internal fun defenseUseLabel(usage: DecisionUse): Int = when (usage) {
    DecisionUse.NORMAL -> R.string.uia_defense_use_normal
    DecisionUse.PIN -> R.string.uia_defense_use_pin
    DecisionUse.IGNORE -> R.string.uia_defense_use_ignore
    DecisionUse.FORGET -> R.string.uia_defense_use_forget
}

/** One plain sentence. What cannot be verified never reads as nothing. */
internal fun defenseMissingLabel(reason: Reason): Int = when (reason) {
    Reason.LIMITS -> R.string.uia_defense_missing_limits
    Reason.DIAGNOSE_DUTY -> R.string.uia_defense_missing_diagnose_duty
    Reason.LEARN_DUTY -> R.string.uia_defense_missing_learn_duty
    Reason.DIAGNOSTIC_PERMISSION -> R.string.uia_defense_missing_permission
    Reason.PERMISSION_CHANGED -> R.string.uia_defense_missing_permission_changed
    Reason.PERMISSION_ENDED -> R.string.uia_defense_missing_permission_ended
    Reason.SOURCE_NOT_PERMITTED -> R.string.uia_defense_missing_source
    Reason.READ_NOT_PERMITTED -> R.string.uia_defense_missing_read
    Reason.CAPTURE_NOT_PERMITTED -> R.string.uia_defense_missing_capture
    Reason.QUERY_LIMIT -> R.string.uia_defense_missing_query_limit
    Reason.OTHER_DEVICE -> R.string.uia_defense_missing_other_device
    Reason.FIELD_NOT_ENABLED -> R.string.uia_defense_missing_field_off
    Reason.FIELD_ALREADY_ENABLED -> R.string.uia_defense_missing_field_on
    Reason.FIELD_PINNED -> R.string.uia_defense_missing_field_pinned
    Reason.FIELD_FULL -> R.string.uia_defense_missing_field_full
    Reason.LEADING_RULE_ONLY -> R.string.uia_defense_missing_leading_rule
    Reason.SINGLE_SENSORS -> R.string.uia_defense_missing_single_sensors
    Reason.ANSWER_RIGHT -> R.string.uia_defense_missing_answer_right
    Reason.ANSWER_UNKNOWN -> R.string.uia_defense_missing_answer_unknown
    Reason.PROTECTION_SOURCE -> R.string.uia_defense_missing_protection_source
    Reason.STORE_UNREADABLE -> R.string.uia_defense_missing_store_unreadable
    Reason.STORE_FULL -> R.string.uia_defense_missing_store_full
    Reason.UNCHANGED -> R.string.uia_defense_missing_unchanged
}

/** The reason behind a lesson. Only a known gap has a place for its name. */
internal fun defenseLessonLabel(kind: LessonKind): Int = when (kind) {
    is LessonKind.KnownGap -> R.string.uia_defense_lesson_gap
    LessonKind.FalseAlarm -> R.string.uia_defense_lesson_false_alarm
    LessonKind.LateCoverage -> R.string.uia_defense_lesson_late_coverage
    LessonKind.RecoveryHeld -> R.string.uia_defense_lesson_recovery_held
    LessonKind.RecoveryReopened -> R.string.uia_defense_lesson_recovery_reopened
    LessonKind.ReviewRule -> R.string.uia_defense_lesson_review_rule
    LessonKind.ImproveCoverage -> R.string.uia_defense_lesson_improve_coverage
    LessonKind.CheckRecovery -> R.string.uia_defense_lesson_check_recovery
}

internal fun defenseGapLabel(gap: MobileDodUncertainty): Int = when (gap) {
    MobileDodUncertainty.SOURCE_GAP -> R.string.dod_case_un_gap
    MobileDodUncertainty.SENSOR_UNBOUND -> R.string.dod_case_un_sensor
    MobileDodUncertainty.COVERAGE_INCOMPLETE -> R.string.dod_case_un_coverage
    MobileDodUncertainty.INDIRECT_BASIS -> R.string.dod_case_un_basis
    MobileDodUncertainty.TARGET_UNKNOWN -> R.string.dod_case_un_target
    MobileDodUncertainty.RECEIPT_UNRESOLVED -> R.string.dod_case_un_receipt
}

internal fun defenseOriginLabel(origin: LessonOrigin): Int = when (origin) {
    LessonOrigin.OPERATOR_DECISION -> R.string.uia_defense_origin_decision
    LessonOrigin.SENSOR_COVERAGE -> R.string.uia_defense_origin_coverage
    LessonOrigin.PROPOSAL -> R.string.uia_defense_origin_proposal
    LessonOrigin.DEFENSE_RECEIPT -> R.string.uia_defense_origin_receipt
    LessonOrigin.ASSESSMENT -> R.string.uia_defense_origin_assessment
    LessonOrigin.SECOND_OPINION -> R.string.uia_defense_origin_opinion
    LessonOrigin.RECOVERY_PLAN -> R.string.uia_defense_origin_recovery
}

internal fun defenseConfidenceLabel(confidence: Confidence): Int = when (confidence) {
    Confidence.CONFLICTING_EVIDENCE -> R.string.uia_defense_confidence_conflict
    Confidence.SINGLE_INCIDENT -> R.string.uia_defense_confidence_single
    Confidence.REPEATED_OBSERVATION -> R.string.uia_defense_confidence_repeated
}

internal fun defenseSuggestionLabel(state: SuggestionState): Int = when (state) {
    SuggestionState.OPEN -> R.string.uia_defense_suggestion_open
    SuggestionState.UPDATES_ACCEPTED -> R.string.uia_defense_suggestion_updates
    SuggestionState.DECLINED -> R.string.uia_defense_suggestion_declined
}

internal fun defenseChecksStateLabel(state: ChecksState): Int = when (state) {
    ChecksState.NOT_ALLOWED -> R.string.uia_defense_checks_state_none
    ChecksState.ALLOWED -> R.string.uia_defense_checks_state_allowed
    ChecksState.ENDED -> R.string.uia_defense_checks_state_ended
    ChecksState.UNKNOWN -> R.string.uia_defense_checks_state_unknown
}

/** Worded as a past fact, unlike the answer buttons. */
internal fun defenseAnswerLabel(answer: MobileDodAnswer): Int = when (answer) {
    MobileDodAnswer.ALLOW_CURRENT -> R.string.dod_case_ans_allow
    MobileDodAnswer.TREAT_AS_LOW -> R.string.dod_case_ans_low
    MobileDodAnswer.TREAT_NORMALLY -> R.string.dod_case_ans_normal
}

internal fun defenseControlLabel(change: ControlChange): Int = when (change) {
    is ControlChange.AllowChecks -> R.string.uia_defense_checks_title
    ControlChange.WithdrawChecks -> R.string.uia_defense_checks_withdraw
    is ControlChange.Field -> when (change.action) {
        TopicAction.ENABLE -> R.string.uia_defense_learned_enable
        TopicAction.DISABLE -> R.string.uia_defense_learned_disable
        TopicAction.PIN -> R.string.uia_defense_learned_pin
        TopicAction.UNPIN -> R.string.uia_defense_learned_unpin
        TopicAction.CLEAR -> R.string.uia_defense_learned_clear
    }
    is ControlChange.Observe -> R.string.uia_defense_learned_correct
    is ControlChange.AcceptLesson ->
        if (change.wording == null) R.string.uia_defense_learned_accept else R.string.uia_defense_learned_accept_own
    is ControlChange.DeclineLesson -> R.string.uia_defense_learned_decline
    is ControlChange.RewordLesson ->
        if (change.wording == null) R.string.uia_defense_learned_unword else R.string.uia_defense_learned_reword
    is ControlChange.RemoveLesson -> R.string.uia_defense_learned_remove
    is ControlChange.UseDecision -> R.string.uia_defense_learned_change_use
    is ControlChange.LearnAnswer -> R.string.uia_defense_learned_learn
}

/** What the change means, for its preview only. */
internal fun defenseControlEffect(change: ControlChange): Int = when (change) {
    is ControlChange.AllowChecks -> R.string.uia_defense_checks_preview_allow
    ControlChange.WithdrawChecks -> R.string.uia_defense_checks_preview_withdraw
    is ControlChange.Field -> when (change.action) {
        TopicAction.ENABLE -> R.string.uia_defense_learned_preview_enable
        TopicAction.DISABLE -> R.string.uia_defense_learned_preview_disable
        TopicAction.PIN -> R.string.uia_defense_learned_preview_pin
        TopicAction.UNPIN -> R.string.uia_defense_learned_preview_unpin
        TopicAction.CLEAR -> R.string.uia_defense_learned_preview_clear
    }
    is ControlChange.Observe -> R.string.uia_defense_learned_preview_observe
    is ControlChange.AcceptLesson ->
        if (change.wording == null) R.string.uia_defense_learned_preview_accept
        else R.string.uia_defense_learned_preview_accept_own
    is ControlChange.DeclineLesson -> R.string.uia_defense_learned_preview_decline
    is ControlChange.RewordLesson ->
        if (change.wording == null) R.string.uia_defense_learned_preview_unword
        else R.string.uia_defense_learned_preview_reword
    is ControlChange.RemoveLesson -> R.string.uia_defense_learned_preview_remove
    is ControlChange.UseDecision -> when (change.usage) {
        DecisionUse.NORMAL -> R.string.uia_defense_learned_preview_use_normal
        DecisionUse.PIN -> R.string.uia_defense_learned_preview_use_pin
        DecisionUse.IGNORE -> R.string.uia_defense_learned_preview_use_ignore
        DecisionUse.FORGET -> R.string.uia_defense_learned_preview_use_forget
    }
    is ControlChange.LearnAnswer -> R.string.uia_defense_learned_preview_learn
}

/** Only these allow or keep something until an end. */
internal fun defenseControlHasEnd(change: ControlChange): Boolean = when (change) {
    is ControlChange.AllowChecks, is ControlChange.Observe, is ControlChange.AcceptLesson,
    is ControlChange.LearnAnswer -> true
    is ControlChange.Field -> change.action == TopicAction.ENABLE
    ControlChange.WithdrawChecks, is ControlChange.DeclineLesson, is ControlChange.RewordLesson,
    is ControlChange.RemoveLesson, is ControlChange.UseDecision -> false
}

/** Text for a read or a preview without a result. Neither of them changes anything. */
internal fun defenseControlNotice(status: Status): Int = when (status) {
    Status.UNSUPPORTED -> R.string.uia_defense_work_not_available
    Status.DENIED -> R.string.uia_defense_refused
    Status.REVOKED, Status.REFRESH_REQUIRED -> R.string.uia_defense_conflict
    else -> managementNotice(status, null)
}

/** The reads of one check. Null if the choice names nothing to read or goes beyond the permission.
 * The server decides by the same rule. */
internal fun defenseCheckReads(limits: CheckLimits, permitted: PermittedChecks): UInt? {
    if ((limits.session && !permitted.session) || (limits.status && !permitted.status) ||
        (limits.progress && !permitted.progress) || (limits.capture && !permitted.capture)
    ) return null
    val chosen = limits.sources.map { position ->
        permitted.sources.singleOrNull { it.position == position } ?: return null
    }
    // A phone shares no session.
    if (chosen.isEmpty() || (limits.session && chosen.all { it.phone })) return null
    val reads = chosen.map { source ->
        listOf(limits.session && !source.phone, limits.status, limits.progress).count { it }
    }
    return if (reads.any { it == 0 }) null else reads.sum().toUInt()
}

internal fun defenseCheckLimitsReady(limits: CheckLimits, permitted: PermittedChecks): Boolean {
    val reads = defenseCheckReads(limits, permitted) ?: return false
    return reads <= limits.maxQueries && limits.maxQueries in CHECK_READS &&
        limits.maxSecs.toUInt() in CHECK_SECONDS && limits.budget.toUInt() in CHECK_BUDGET
}

/** One line in the form that the server stores. */
internal fun defenseWordingValid(text: String): Boolean =
    text.toByteArray(Charsets.UTF_8).size in 1..WORDING_BYTES && text == text.trim() && text.none { it.isISOControl() }

/** The observations that can be set or corrected for one shown decision, without the value it has now. */
internal fun defenseDecisionValues(page: MobileDefenseLearning, decision: UInt): List<Pair<LearnedTopic, List<TopicValue>>> {
    val row = page.decisions?.getOrNull(decision.toInt()) ?: return emptyList()
    if (row.usage == DecisionUse.IGNORE) return emptyList()
    return page.fields.filter { it.active && !it.pinned }.mapNotNull { field ->
        val shown = field.observations ?: return@mapNotNull null
        val current = shown.firstOrNull { it.decision == decision }?.value
        (field.field to (defenseFieldValues(field.field) - listOfNotNull(current).toSet())).takeIf { it.second.isNotEmpty() }
    }
}

/** The local choice for the checks. No source and no read is chosen beforehand, and positions of an
 * earlier permission are never taken over, because they name other sources there. */
internal class ChecksDraft(val page: MobileDefenseChecks) {
    private val start = page.current?.takeIf { it.namesShownSources }?.limits

    var sources by mutableStateOf(start?.sources.orEmpty())
    var session by mutableStateOf(start?.session == true)
    var status by mutableStateOf(start?.status == true)
    var progress by mutableStateOf(start?.progress == true)
    var reads by mutableStateOf((start?.maxQueries ?: 12u).toString())
    var seconds by mutableStateOf((start?.maxSecs ?: 45u.toUShort()).toString())
    var budget by mutableStateOf((start?.budget ?: 4u.toUShort()).toString())
    var capture by mutableStateOf(start?.capture == true)
    var escalate by mutableStateOf(start?.escalate ?: true)

    private fun chosen(offered: PermittedChecks, maxQueries: UInt, maxSecs: UInt, perDay: UInt) = CheckLimits(
        // Only what the form shows can be sent.
        sources = offered.sources.map { it.position }.filter { it in sources },
        session = session && offered.session, status = status && offered.status,
        progress = progress && offered.progress, maxQueries = maxQueries, maxSecs = maxSecs.toUShort(),
        budget = perDay.toUShort(), capture = capture && offered.capture, escalate = escalate,
    )

    /** The reads of one check, or null while the choice is incomplete. */
    fun needed(): UInt? = page.permitted?.let {
        defenseCheckReads(chosen(it, CHECK_READS.last, CHECK_SECONDS.first, CHECK_BUDGET.first), it)
    }

    /** Null while any entry is unfinished or not permitted. */
    fun control(): Control? {
        val offered = page.permitted ?: return null
        val limits = chosen(
            offered,
            defenseSeconds(reads, 1u, CHECK_READS) ?: return null,
            defenseSeconds(seconds, 1u, CHECK_SECONDS) ?: return null,
            defenseSeconds(budget, 1u, CHECK_BUDGET) ?: return null,
        )
        return if (defenseCheckLimitsReady(limits, offered)) Control.AllowChecks(limits) else null
    }
}

/** Which lesson the own words are for. */
internal sealed interface WordingTarget {
    data class Suggestion(val index: UInt) : WordingTarget
    data class Accepted(val field: LearnedTopic, val index: UInt) : WordingTarget
}

/** Own words for one lesson. They are never saved, and earlier ones never come back from the server. */
internal class WordingDraft(val lesson: Lesson, val target: WordingTarget) {
    var text by mutableStateOf("")

    /** Null while the text cannot be stored. */
    fun control(): Control? {
        val words = text.trim().takeIf(::defenseWordingValid) ?: return null
        return when (target) {
            is WordingTarget.Suggestion -> Control.AcceptLesson(target.index, words)
            is WordingTarget.Accepted -> Control.RewordLesson(target.field, target.index, words)
        }
    }
}

@Composable
private fun StepButton(label: Int, onClick: () -> Unit) {
    OutlinedButton(onClick = onClick, modifier = Modifier.fillMaxWidth()) { Text(stringResource(label)) }
}

@Composable
private fun SmallText(text: Int) {
    Text(stringResource(text), style = MaterialTheme.typography.bodySmall)
}

@Composable
private fun sourceText(source: CheckSource): String {
    val name = source.displayName?.let(::dodVisibleText)
        ?: stringResource(R.string.uia_defense_checks_source, source.position.toString())
    val kind = stringResource(if (source.phone) R.string.uia_defense_checks_phone else R.string.uia_defense_checks_server)
    return "$name ($kind)"
}

/** Null [sources] belong to an earlier permission and have no name here. */
@Composable
private fun CheckFacts(limits: CheckLimits, sources: List<CheckSource>?) {
    Fact(
        R.string.uia_defense_checks_sources,
        sources?.map { sourceText(it) }?.joinToString() ?: stringResource(R.string.uia_defense_checks_sources_earlier),
    )
    val reads = buildList {
        if (limits.session) add(R.string.uia_defense_checks_session)
        if (limits.status) add(R.string.uia_defense_checks_status)
        if (limits.progress) add(R.string.uia_defense_checks_progress)
    }
    Fact(R.string.uia_defense_checks_reads, reads.map { "• " + stringResource(it) }.joinToString("\n"))
    Fact(R.string.uia_defense_checks_max_reads, limits.maxQueries.toString())
    Fact(R.string.uia_defense_checks_seconds, limits.maxSecs.toString())
    Fact(R.string.uia_defense_checks_budget, limits.budget.toString())
    Text(stringResource(if (limits.capture) R.string.uia_defense_checks_capture else R.string.uia_defense_checks_capture_off))
    Text(stringResource(if (limits.escalate) R.string.uia_defense_checks_escalate else R.string.uia_defense_checks_escalate_off))
}

@Composable
internal fun DefenseMissingText(reasons: List<Reason>) {
    if (reasons.isEmpty()) return
    SectionHeading(stringResource(R.string.uia_defense_missing_title))
    reasons.forEach { Text("• " + stringResource(defenseMissingLabel(it))) }
}

/** Taking the permission back stays possible whatever is missing. */
@Composable
internal fun DefenseChecksPage(checks: MobileDefenseChecks, onChoose: () -> Unit, onControl: (Control) -> Unit) {
    SectionHeading(stringResource(R.string.uia_defense_checks_title))
    Fact(R.string.uia_defense_work_state, stringResource(defenseChecksStateLabel(checks.state)))
    val current = checks.current
    if (current != null) {
        val offered = checks.permitted?.sources.orEmpty().takeIf { current.namesShownSources }
        val named = offered?.filter { it.position in current.limits.sources }
        CheckFacts(current.limits, named?.takeIf { it.size == current.limits.sources.size })
        Fact(R.string.uia_defense_end, endText(current.until))
    }
    // Null reads as unknown, never as zero.
    DodFactRow(stringResource(R.string.uia_defense_checks_started), checks.started24h?.toString())
    DefenseMissingText(checks.missing)
    if (checks.permitted != null) {
        StepButton(if (current == null) R.string.uia_defense_checks_choose else R.string.uia_defense_checks_change, onChoose)
    }
    if (current != null) StepButton(R.string.uia_defense_checks_withdraw) { onControl(Control.WithdrawChecks) }
}

/** Offers only the sources and reads of the shown permission. */
@Composable
internal fun DefenseChecksForm(draft: ChecksDraft) {
    val permitted = draft.page.permitted ?: return
    SectionHeading(stringResource(R.string.uia_defense_checks_title))
    Text(stringResource(R.string.uia_defense_checks_preview_allow))
    if (draft.page.current?.namesShownSources == false) Text(stringResource(R.string.uia_defense_checks_sources_earlier))
    SectionHeading(stringResource(R.string.uia_defense_checks_sources))
    permitted.sources.forEach { source ->
        CheckRow(source.position in draft.sources, sourceText(source)) {
            draft.sources = if (it) draft.sources + source.position else draft.sources - source.position
        }
    }
    SectionHeading(stringResource(R.string.uia_defense_checks_reads))
    if (permitted.session) {
        CheckRow(draft.session, stringResource(R.string.uia_defense_checks_session)) { draft.session = it }
    }
    if (permitted.status) {
        CheckRow(draft.status, stringResource(R.string.uia_defense_checks_status)) { draft.status = it }
    }
    if (permitted.progress) {
        CheckRow(draft.progress, stringResource(R.string.uia_defense_checks_progress)) { draft.progress = it }
    }
    val needed = draft.needed()
    Text(
        if (needed == null) stringResource(R.string.uia_defense_checks_incomplete)
        else stringResource(R.string.uia_defense_checks_needed, needed.toString()),
    )
    SectionHeading(stringResource(R.string.uia_defense_limits))
    NumberField(stringResource(R.string.uia_defense_checks_max_reads), draft.reads, 1u, CHECK_READS) { draft.reads = it }
    NumberField(stringResource(R.string.uia_defense_checks_seconds), draft.seconds, 1u, CHECK_SECONDS) { draft.seconds = it }
    NumberField(stringResource(R.string.uia_defense_checks_budget), draft.budget, 1u, CHECK_BUDGET) { draft.budget = it }
    if (permitted.capture) {
        CheckRow(draft.capture, stringResource(R.string.uia_defense_checks_capture)) { draft.capture = it }
    }
    CheckRow(draft.escalate, stringResource(R.string.uia_defense_checks_escalate)) { draft.escalate = it }
}

@Composable
private fun ListState(rows: List<*>?) {
    when {
        rows == null -> Text(stringResource(R.string.uia_defense_learned_unknown))
        rows.isEmpty() -> Text(stringResource(R.string.uia_defense_learned_none))
    }
}

@Composable
private fun answerText(answer: MobileDodAnswer, unix: Long): String =
    listOf(stringResource(defenseAnswerLabel(answer)), dodNoticeTime(unix)).joinToString()

@Composable
private fun DecisionFacts(row: StoredDecision) {
    Fact(R.string.uia_defense_learned_answer, answerText(row.answer, row.decidedUnix))
    Fact(R.string.uia_defense_learned_use, stringResource(defenseUseLabel(row.usage)))
    if (row.ownText) SmallText(R.string.uia_defense_learned_own_words_exist)
}

@Composable
private fun originText(rows: List<LessonSource>): String = rows.map { row ->
    val time = row.observedUnix?.let { dodNoticeTime(it) } ?: stringResource(R.string.uia_defense_learned_no_time)
    listOf(stringResource(defenseOriginLabel(row.origin)), time).joinToString()
}.joinToString("\n")

/** Source, reason and confidence of one lesson. Its own wording never comes back from the server. */
@Composable
private fun LessonFacts(lesson: Lesson) {
    val label = defenseLessonLabel(lesson.kind)
    val kind = lesson.kind
    Text(if (kind is LessonKind.KnownGap) stringResource(label, stringResource(defenseGapLabel(kind.gap))) else stringResource(label))
    Fact(R.string.uia_defense_learned_confidence, stringResource(defenseConfidenceLabel(lesson.confidence)))
    Fact(R.string.uia_defense_learned_sources, originText(lesson.sources))
    if (lesson.conflicts.isNotEmpty()) Fact(R.string.uia_defense_learned_conflicts, originText(lesson.conflicts))
    if (lesson.incomplete) SmallText(R.string.uia_defense_learned_incomplete)
    Fact(R.string.uia_defense_learned_incident, dodVisibleText(lesson.incident))
    if (lesson.ownText) SmallText(R.string.uia_defense_learned_own_words_exist)
}

@Composable
private fun FieldSection(
    field: LearnedTopic, row: LearnedRow?, decisions: List<StoredDecision>?,
    onControl: (Control) -> Unit, onDecision: (UInt) -> Unit, onWording: (WordingDraft) -> Unit,
) {
    fun change(action: TopicAction) = onControl(Control.Field(field, action))
    SectionHeading(stringResource(defenseFieldLabel(field)))
    SmallText(defenseFieldDetail(field))
    if (row == null) {
        Text(stringResource(R.string.uia_defense_learned_off))
        StepButton(R.string.uia_defense_learned_enable) { change(TopicAction.ENABLE) }
        return
    }
    if (!row.active) Text(stringResource(R.string.uia_defense_learned_ended))
    Fact(R.string.uia_defense_end, endText(row.until))
    if (row.pinned) Text(stringResource(R.string.uia_defense_learned_protected))
    val open = row.active && !row.pinned
    if (defenseFieldValues(field).isNotEmpty()) {
        SmallText(R.string.uia_defense_learned_observations)
        ListState(row.observations)
        row.observations?.forEach { seen ->
            val position = seen.decision
            val answer = position?.let { decisions?.getOrNull(it.toInt()) }?.answer
            Fact(
                defenseValueLabel(seen.value),
                if (answer == null) dodNoticeTime(seen.decidedUnix) else answerText(answer, seen.decidedUnix),
            )
            if (open && position != null) StepButton(R.string.uia_defense_learned_correct) { onDecision(position) }
        }
    } else {
        SmallText(R.string.uia_defense_learned_lessons)
        ListState(row.lessons)
        row.lessons?.forEachIndexed { index, lesson ->
            LessonFacts(lesson)
            val position = index.toUInt()
            if (open) {
                StepButton(R.string.uia_defense_learned_reword) {
                    onWording(WordingDraft(lesson, WordingTarget.Accepted(field, position)))
                }
                if (lesson.ownText) {
                    StepButton(R.string.uia_defense_learned_unword) { onControl(Control.RewordLesson(field, position, null)) }
                }
            }
            if (row.active) {
                StepButton(R.string.uia_defense_learned_remove) { onControl(Control.RemoveLesson(field, position)) }
            }
        }
    }
    // The server switches an ended field on again only after it was switched off.
    if (row.active) {
        StepButton(if (row.pinned) R.string.uia_defense_learned_unpin else R.string.uia_defense_learned_pin) {
            change(if (row.pinned) TopicAction.UNPIN else TopicAction.PIN)
        }
        StepButton(R.string.uia_defense_learned_clear) { change(TopicAction.CLEAR) }
    }
    StepButton(R.string.uia_defense_learned_disable) { change(TopicAction.DISABLE) }
}

/** Everything that was learned under one assignment, with one step for each change. */
@Composable
internal fun DefenseLearningPage(
    page: MobileDefenseLearning, onControl: (Control) -> Unit, onDecision: (UInt) -> Unit,
    onWording: (WordingDraft) -> Unit,
) {
    SectionHeading(stringResource(R.string.uia_defense_learned_title))
    Text(stringResource(R.string.uia_defense_learned_never_answers))
    DefenseMissingText(page.missing)
    LearnedTopic.entries.forEach { field ->
        FieldSection(field, page.fields.firstOrNull { it.field == field }, page.decisions, onControl, onDecision, onWording)
    }

    SectionHeading(stringResource(R.string.uia_defense_learned_decisions))
    ListState(page.decisions)
    page.decisions?.forEachIndexed { index, row ->
        DecisionFacts(row)
        StepButton(R.string.uia_defense_learned_change_use) { onDecision(index.toUInt()) }
    }
    if (page.othersHidden) Text(stringResource(R.string.uia_defense_learned_others_hidden))

    SectionHeading(stringResource(R.string.uia_defense_learned_answers))
    Text(stringResource(R.string.uia_defense_learned_step))
    ListState(page.answers)
    page.answers?.forEachIndexed { index, row ->
        Fact(R.string.uia_defense_learned_answer, answerText(row.answer, row.decidedUnix))
        StepButton(R.string.uia_defense_learned_learn) { onControl(Control.LearnAnswer(index.toUInt())) }
    }

    SectionHeading(stringResource(R.string.uia_defense_learned_suggestions))
    ListState(page.suggestions)
    page.suggestions?.forEachIndexed { index, row ->
        val position = index.toUInt()
        Text(stringResource(defenseSuggestionLabel(row.state)), style = MaterialTheme.typography.labelLarge)
        LessonFacts(row.lesson)
        StepButton(R.string.uia_defense_learned_accept) { onControl(Control.AcceptLesson(position, null)) }
        StepButton(R.string.uia_defense_learned_accept_own) {
            onWording(WordingDraft(row.lesson, WordingTarget.Suggestion(position)))
        }
        if (row.state == SuggestionState.OPEN) {
            StepButton(R.string.uia_defense_learned_decline) { onControl(Control.DeclineLesson(position)) }
        }
    }
    if (page.omitted > 0u) Text(stringResource(R.string.uia_defense_learned_omitted, page.omitted.toString()))
}

/** What one stored decision is used for, and the observations about it. */
@Composable
internal fun DefenseDecisionPage(page: MobileDefenseLearning, decision: UInt, onControl: (Control) -> Unit) {
    val row = page.decisions?.getOrNull(decision.toInt()) ?: return
    SectionHeading(stringResource(R.string.uia_defense_learned_change_use))
    DecisionFacts(row)
    DecisionUse.entries.filter { it != row.usage }.forEach { usage ->
        StepButton(defenseUseLabel(usage)) { onControl(Control.UseDecision(decision, usage)) }
    }
    val values = defenseDecisionValues(page, decision)
    if (values.isNotEmpty()) SectionHeading(stringResource(R.string.uia_defense_learned_correct))
    values.forEach { (field, choices) ->
        val current = page.fields.firstOrNull { it.field == field }?.observations?.firstOrNull { it.decision == decision }
        Fact(
            defenseFieldLabel(field),
            stringResource(current?.let { defenseValueLabel(it.value) } ?: R.string.uia_defense_learned_none),
        )
        choices.forEach { value ->
            StepButton(defenseValueLabel(value)) { onControl(Control.Observe(decision, field, value)) }
        }
    }
    Text(stringResource(R.string.uia_defense_learned_never_answers))
}

@Composable
internal fun DefenseWordingForm(draft: WordingDraft) {
    SectionHeading(
        stringResource(
            when (draft.target) {
                is WordingTarget.Suggestion -> R.string.uia_defense_learned_accept_own
                is WordingTarget.Accepted -> R.string.uia_defense_learned_reword
            },
        ),
    )
    LessonFacts(draft.lesson)
    Text(stringResource(R.string.uia_defense_learned_own_words))
    val valid = draft.text.isEmpty() || defenseWordingValid(draft.text.trim())
    OutlinedTextField(
        value = draft.text, onValueChange = { draft.text = it }, modifier = Modifier.fillMaxWidth(),
        label = { Text(stringResource(R.string.uia_defense_learned_wording)) }, isError = !valid,
        supportingText = { Text(stringResource(R.string.uia_defense_learned_wording_error)) },
    )
}

/** Renders the change that the server has reviewed or confirmed and never the form. Only a [preview]
 * tells what it would mean, until when and what it replaces. */
@Composable
internal fun DefenseControlFacts(
    change: ControlChange, until: String? = null, replaces: Boolean = false, removed: UInt = 0u, preview: Boolean = false,
) {
    SectionHeading(stringResource(defenseControlLabel(change)))
    val learned = when (change) {
        is ControlChange.AllowChecks -> {
            CheckFacts(change.limits, change.sources)
            false
        }
        ControlChange.WithdrawChecks -> false
        is ControlChange.Field -> {
            Text(stringResource(defenseFieldLabel(change.field)))
            true
        }
        is ControlChange.Observe -> {
            Text(stringResource(defenseFieldLabel(change.field)))
            Fact(R.string.uia_defense_learned_answer, answerText(change.decision.answer, change.decision.decidedUnix))
            change.earlier?.let { Fact(R.string.uia_defense_learned_earlier, stringResource(defenseValueLabel(it))) }
            Fact(R.string.uia_defense_learned_value, stringResource(defenseValueLabel(change.value)))
            true
        }
        is ControlChange.AcceptLesson -> {
            LessonFacts(change.lesson)
            change.wording?.let { Fact(R.string.uia_defense_learned_wording, dodVisibleText(it)) }
            true
        }
        is ControlChange.DeclineLesson -> {
            LessonFacts(change.lesson)
            true
        }
        is ControlChange.RewordLesson -> {
            Text(stringResource(defenseFieldLabel(change.field)))
            LessonFacts(change.lesson)
            change.wording?.let { Fact(R.string.uia_defense_learned_wording, dodVisibleText(it)) }
            true
        }
        is ControlChange.RemoveLesson -> {
            Text(stringResource(defenseFieldLabel(change.field)))
            LessonFacts(change.lesson)
            true
        }
        is ControlChange.UseDecision -> {
            Fact(R.string.uia_defense_learned_answer, answerText(change.decision.answer, change.decision.decidedUnix))
            Fact(R.string.uia_defense_learned_earlier, stringResource(defenseUseLabel(change.decision.usage)))
            Fact(R.string.uia_defense_learned_use, stringResource(defenseUseLabel(change.usage)))
            true
        }
        is ControlChange.LearnAnswer -> {
            Fact(R.string.uia_defense_learned_answer, answerText(change.answer.answer, change.answer.decidedUnix))
            true
        }
    }
    if (!preview) return
    Text(stringResource(defenseControlEffect(change)))
    if (defenseControlHasEnd(change)) Fact(R.string.uia_defense_end, endText(until))
    if (replaces) Text(stringResource(R.string.uia_defense_control_replaces))
    if (removed > 0u) Text(stringResource(R.string.uia_defense_control_removed, removed.toString()))
    if (learned) Text(stringResource(R.string.uia_defense_learned_never_answers))
}
