package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodTicket

class DodNotificationsTest {
    private val ticket = MobileDodTicket("epoch", "finding", "digest", 2uL)
    private val page = DodQuestionFrame("epoch", true, 2u, setOf(1uL, 2uL))

    @Test
    fun openingBeyondTheVisiblePageCannotSelectAnOlderQuestion() {
        val partial = page.copy(pending = 3u)
        assertEquals(DodPendingPage(partial), dodQuestionDestination(partial, ticket, true, true))
        assertEquals(DodPendingPage(partial), dodQuestionDestination(partial, ticket, false, true))
        assertNull(dodQuestionDestination(partial, ticket, false, false))
    }

    @Test
    fun completePageLinksOnlyCurrentTicketsAndIgnoresDelayedJournalRows() {
        assertEquals(DodAlertDestination.Question(ticket), dodQuestionDestination(page, ticket, true, false))
        assertNull(dodQuestionDestination(page, ticket, false, true))
        assertNull(dodQuestionDestination(page.copy(current = false), ticket, true, true))
        assertNull(dodQuestionDestination(page, ticket.copy(ownerEpoch = "old"), true, true))
        assertNull(dodQuestionDestination(page, ticket.copy(revision = 3uL), true, true))
    }
}
