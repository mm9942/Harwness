package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDefenseCheckLimits
import uniffi.harw_mobile_ffi.MobileDefenseCheckSource
import uniffi.harw_mobile_ffi.MobileDefenseChecks
import uniffi.harw_mobile_ffi.MobileDefenseChecksState
import uniffi.harw_mobile_ffi.MobileDefenseConfidence
import uniffi.harw_mobile_ffi.MobileDefenseControl as Control
import uniffi.harw_mobile_ffi.MobileDefenseControlChange as ControlChange
import uniffi.harw_mobile_ffi.MobileDefenseCurrentChecks
import uniffi.harw_mobile_ffi.MobileDefenseDecision
import uniffi.harw_mobile_ffi.MobileDefenseDecisionUse as DecisionUse
import uniffi.harw_mobile_ffi.MobileDefenseField as Topic
import uniffi.harw_mobile_ffi.MobileDefenseFieldAction as TopicAction
import uniffi.harw_mobile_ffi.MobileDefenseFieldValue as TopicValue
import uniffi.harw_mobile_ffi.MobileDefenseLearnedField
import uniffi.harw_mobile_ffi.MobileDefenseLearning
import uniffi.harw_mobile_ffi.MobileDefenseLesson
import uniffi.harw_mobile_ffi.MobileDefenseLessonKind
import uniffi.harw_mobile_ffi.MobileDefenseMissing as Reason
import uniffi.harw_mobile_ffi.MobileDefenseObservation
import uniffi.harw_mobile_ffi.MobileDefensePermittedChecks
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus as Status

class DodAssistantLearningTest {
    private val permitted = MobileDefensePermittedChecks(
        sources = listOf(MobileDefenseCheckSource(1u, false, "Server"), MobileDefenseCheckSource(2u, true, null)),
        session = true, status = true, progress = false, capture = false, until = null,
    )

    private fun limits(
        sources: List<UInt> = listOf(1u), session: Boolean = false, status: Boolean = true, progress: Boolean = false,
        queries: UInt = 12u, capture: Boolean = false,
    ) = MobileDefenseCheckLimits(
        sources = sources, session = session, status = status, progress = progress, maxQueries = queries,
        maxSecs = 45u.toUShort(), budget = 4u.toUShort(), capture = capture, escalate = true,
    )

    private fun page(current: MobileDefenseCurrentChecks? = null, offered: MobileDefensePermittedChecks? = permitted) =
        MobileDefenseChecks(MobileDefenseChecksState.NOT_ALLOWED, current, offered, null, emptyList())

    @Test
    fun readsFollowTheRuleOfTheServer() {
        assertEquals(1u, defenseCheckReads(limits(), permitted))
        // The phone shares no session, so it is read once and the server twice.
        assertEquals(3u, defenseCheckReads(limits(listOf(1u, 2u), session = true), permitted))
        assertNull(defenseCheckReads(limits(emptyList()), permitted))
        assertNull(defenseCheckReads(limits(listOf(3u)), permitted))
        assertNull(defenseCheckReads(limits(status = false), permitted))
        assertNull(defenseCheckReads(limits(listOf(2u), session = true), permitted))
        assertNull(defenseCheckReads(limits(listOf(1u, 2u), session = true, status = false), permitted))
        assertNull(defenseCheckReads(limits(progress = true), permitted))
        assertNull(defenseCheckReads(limits(capture = true), permitted))
        assertTrue(defenseCheckLimitsReady(limits(listOf(1u, 2u), session = true, queries = 3u), permitted))
        assertFalse(defenseCheckLimitsReady(limits(listOf(1u, 2u), session = true, queries = 2u), permitted))
        assertFalse(defenseCheckLimitsReady(limits(queries = 13u), permitted))
    }

    @Test
    fun nothingIsChosenBeforehandAndAnEarlierPermissionIsNeverTakenOver() {
        val fresh = ChecksDraft(page())
        assertTrue(fresh.sources.isEmpty())
        assertFalse(fresh.session || fresh.status || fresh.progress || fresh.capture)
        assertTrue(fresh.escalate)
        assertEquals(listOf("12", "45", "4"), listOf(fresh.reads, fresh.seconds, fresh.budget))
        assertNull(fresh.control())
        fresh.sources = listOf(1u)
        fresh.status = true
        assertEquals(Control.AllowChecks(limits()), fresh.control())
        val earlier = ChecksDraft(page(MobileDefenseCurrentChecks(limits(listOf(2u)), null, false)))
        assertTrue(earlier.sources.isEmpty())
        assertFalse(earlier.status)
        val same = ChecksDraft(page(MobileDefenseCurrentChecks(limits(listOf(2u)), null, true)))
        assertEquals(Control.AllowChecks(limits(listOf(2u))), same.control())
        assertNull(ChecksDraft(page(offered = null)).control())
    }

    @Test
    fun ownWordsAreOneTrimmedLineOfAtMost240Bytes() {
        assertTrue(defenseWordingValid("a".repeat(240)))
        assertFalse(defenseWordingValid("a".repeat(241)))
        assertTrue(defenseWordingValid("\u00e4".repeat(120)))
        assertFalse(defenseWordingValid("\u00e4".repeat(121)))
        for (text in listOf("", " a", "a ", "a\nb", "a\u0085")) assertFalse(defenseWordingValid(text))
        val lesson = MobileDefenseLesson(
            "0c", MobileDefenseLessonKind.FalseAlarm, emptyList(), emptyList(), false,
            MobileDefenseConfidence.SINGLE_INCIDENT, false,
        )
        val draft = WordingDraft(lesson, WordingTarget.Suggestion(1u))
        assertNull(draft.control())
        draft.text = " Ask first. "
        assertEquals(Control.AcceptLesson(1u, "Ask first."), draft.control())
    }

    @Test
    fun onlyOpenFieldsOfferAnotherValueForADecision() {
        fun field(topic: Topic, active: Boolean = true, pinned: Boolean = false, seen: List<MobileDefenseObservation>? = emptyList()) =
            MobileDefenseLearnedField(topic, active, pinned, null, seen, emptyList())
        fun page(use: DecisionUse, vararg fields: MobileDefenseLearnedField) = MobileDefenseLearning(
            fields.toList(), listOf(MobileDefenseDecision(MobileDodAnswer.TREAT_AS_LOW, 1L, use, false)), null, null, 0u, false, emptyList(),
        )
        val seen = listOf(MobileDefenseObservation(TopicValue.OBSERVED, 1L, 0u))
        assertEquals(
            listOf(Topic.DECISION_PATTERN to listOf(TopicValue.ONE_OFF)),
            defenseDecisionValues(page(DecisionUse.NORMAL, field(Topic.DECISION_PATTERN, seen = seen)), 0u),
        )
        val closed = page(
            DecisionUse.NORMAL, field(Topic.DECISION_PATTERN, active = false), field(Topic.WORKING_STYLE, pinned = true),
            field(Topic.REVIEW_FOCUS, seen = null), field(Topic.LIMITATION),
        )
        assertTrue(defenseDecisionValues(closed, 0u).isEmpty())
        assertTrue(defenseDecisionValues(page(DecisionUse.IGNORE, field(Topic.DECISION_PATTERN)), 0u).isEmpty())
        assertTrue(defenseDecisionValues(page(DecisionUse.NORMAL, field(Topic.DECISION_PATTERN)), 1u).isEmpty())
    }

    @Test
    fun everyReasonHasItsOwnSentenceAndAnOlderServerIsNamed() {
        assertEquals(Reason.entries.size, Reason.entries.map(::defenseMissingLabel).toSet().size)
        assertEquals(Topic.entries.size, Topic.entries.map(::defenseFieldLabel).toSet().size)
        assertEquals(R.string.uia_defense_work_not_available, defenseControlNotice(Status.UNSUPPORTED))
        assertEquals(R.string.uia_defense_conflict, defenseControlNotice(Status.REFRESH_REQUIRED))
        assertEquals(R.string.uia_defense_refused, defenseControlNotice(Status.DENIED))
    }

    @Test
    fun onlyAChangeThatAllowsSomethingShowsAnEnd() {
        for (action in TopicAction.entries) {
            assertEquals(action == TopicAction.ENABLE, defenseControlHasEnd(ControlChange.Field(Topic.LIMITATION, action)))
        }
        assertFalse(defenseControlHasEnd(ControlChange.WithdrawChecks))
        assertTrue(defenseControlHasEnd(ControlChange.AllowChecks(limits(), permitted.sources)))
    }
}
