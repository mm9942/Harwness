package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PersonalUiaOpenDecisionTest {
    private fun decide(
        choice: PersonalUiaChoiceState,
        openLocal: Boolean = false,
        autoOpen: Boolean = true,
        enabled: Boolean = true,
        opening: Boolean = false,
    ) = personalUiaOpenDecision(openLocal, choice, autoOpen, enabled, opening)

    @Test
    fun onlyAUsableChoiceOpensAndEveryOtherStateKeepsItsOwnMessage() {
        for (openLocal in listOf(true, false)) {
            assertEquals(PersonalUiaOpenDecision.Open, decide(PersonalUiaChoiceState.Ready, openLocal))
            assertEquals(PersonalUiaOpenDecision.Loading, decide(PersonalUiaChoiceState.Loading, openLocal))
            assertEquals(PersonalUiaOpenDecision.Failed, decide(PersonalUiaChoiceState.Failed, openLocal))
            assertEquals(PersonalUiaOpenDecision.Missing, decide(PersonalUiaChoiceState.Missing, openLocal))
            assertEquals(PersonalUiaOpenDecision.NotSet, decide(PersonalUiaChoiceState.NotSet, openLocal))
            for (choice in PersonalUiaChoiceState.entries) {
                assertEquals(PersonalUiaOpenDecision.Opening, decide(choice, openLocal, opening = true))
            }
        }
    }

    @Test
    fun onlyTheServerChoiceNeedsAConnection() {
        assertEquals(PersonalUiaOpenDecision.Unconnected, decide(PersonalUiaChoiceState.Unconnected))
        assertEquals(PersonalUiaOpenDecision.Failed, decide(PersonalUiaChoiceState.Unconnected, openLocal = true))
    }

    @Test
    fun withoutAnAutomaticOpenTheButtonStays() {
        assertEquals(PersonalUiaOpenDecision.Button, decide(PersonalUiaChoiceState.Ready, autoOpen = false))
        assertEquals(PersonalUiaOpenDecision.Button, decide(PersonalUiaChoiceState.Ready, enabled = false))
        assertEquals(PersonalUiaOpenDecision.Button, decide(PersonalUiaChoiceState.Ready, openLocal = true, autoOpen = false))
    }

    @Test
    fun aServerVisitOpensByItselfOnceAndNeverOverSomethingElse() {
        fun auto(
            opened: Boolean = false, alert: Boolean = false, returning: Boolean = false,
            document: Boolean = false, receipt: Boolean = false,
        ) = cloudUiaAutoOpen(opened, alert, returning, document, receipt)
        assertTrue(auto())
        // After a visit retired on screen, and after an alert, also a stale one.
        assertFalse(auto(opened = true))
        assertFalse(auto(alert = true))
        assertFalse(auto(returning = true))
        assertFalse(auto(document = true))
        assertFalse(auto(receipt = true))
    }

    @Test
    fun theEntryPointDecidesBetweenThePhoneAndTheServer() {
        for (viewingLocal in listOf(true, false)) {
            for (paired in listOf(true, false)) {
                fun local(from: PersonalUiaEntryPoint) = personalUiaOpensLocal(from, viewingLocal, paired)
                // A phone without a server has only its own UIA, also on the Cloud tab.
                assertEquals(viewingLocal || !paired, local(PersonalUiaEntryPoint.Home))
                // The setup page offers this while the server of a paired phone is offline.
                assertTrue(local(PersonalUiaEntryPoint.Setup))
                assertTrue(local(PersonalUiaEntryPoint.Reminder))
                for (from in listOf(
                    PersonalUiaEntryPoint.Alert, PersonalUiaEntryPoint.WorkExport,
                    PersonalUiaEntryPoint.JobImport, PersonalUiaEntryPoint.Document,
                )) {
                    assertFalse(local(from))
                }
            }
        }
    }
}
