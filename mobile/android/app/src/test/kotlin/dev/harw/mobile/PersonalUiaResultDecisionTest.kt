package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileResultDecisionGap as Gap
import uniffi.harw_mobile_ffi.MobileResultDecisionKind as Decision
import uniffi.harw_mobile_ffi.MobileResultDecisionResult as Outcome
import uniffi.harw_mobile_ffi.MobileResultDecisionRow

class PersonalUiaResultDecisionTest {
    @Test
    fun everyGapHasItsOwnSentenceAndIsNeverAnEmptyResult() {
        val labels = Gap.entries.map { it.resultDecisionLabel() }
        assertEquals(6, labels.size)
        assertEquals(labels.size, labels.toSet().size)
        for (other in listOf(
            R.string.uia_result_decision_empty,
            R.string.uia_result_decision_empty_own,
            R.string.uia_result_decision_no_content,
            R.string.uia_result_decision_missing,
        )) assertFalse(other in labels)
    }

    @Test
    fun onlyAQuestionNeedsANote() {
        for (decision in Decision.entries) {
            assertEquals(decision != Decision.CLARIFICATION_REQUESTED, resultDecisionNoteValid(decision, ""))
            assertTrue(resultDecisionNoteValid(decision, "Which source?"))
        }
    }

    @Test
    fun aListWithoutTheNewFieldsReadsAsBefore() {
        val row = MobileResultDecisionRow(
            title = "Brief", from = null, updatedAt = "2026-12-01T10:00:00Z", decided = false,
        )
        assertNull(row.server)
        assertTrue(row.canOpen)
        val page = Outcome.Results(rows = listOf(row), partial = false)
        assertFalse(page.ownOnly)
        assertFalse(page.restricted)
    }
}
