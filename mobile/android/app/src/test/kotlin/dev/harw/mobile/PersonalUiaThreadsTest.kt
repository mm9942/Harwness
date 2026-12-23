package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileThreadRow

class PersonalUiaThreadsTest {
    private fun row(id: String?, archived: Boolean = false) = MobileThreadRow(id, id, null, null, archived)

    @Test
    fun theOpenMessageGoesBeforeTheLastSelection() {
        val rows = listOf(row(null), row("a"), row("b"))
        assertEquals("b", personalUiaThreadChoice(rows, "a", false, "b")?.thread?.id)
        assertEquals("a", personalUiaThreadChoice(rows, "a", false, null)?.thread?.id)
        assertNull(personalUiaThreadChoice(rows, null, false, null)?.thread)
        // A later page can still hold it.
        assertNull(personalUiaThreadChoice(rows, "c", true, null))
        // An open message keeps its conversation, also without a row.
        assertEquals("c", personalUiaThreadChoice(rows, null, false, "c")?.thread?.id)
    }

    @Test
    fun anArchivedOrMissingSelectionOpensTheMainConversation() {
        for (rows in listOf(listOf(row(null), row("a", archived = true)), listOf(row(null)))) {
            val choice = personalUiaThreadChoice(rows, "a", false, null)
            assertNull(choice?.thread)
            assertNotNull(choice?.notice)
        }
    }

    @Test
    fun theKeyOfTheMainConversationStays() {
        assertEquals(personalFollowUps("i"), personalUiaThreadFollowUps("i", null))
        assertEquals(personalFollowUps("i") + ":draft", personalUiaThreadDraft("i", null))
        assertEquals(personalFollowUps("i") + ":thread:t", personalUiaThreadFollowUps("i", "t"))
        assertEquals(personalFollowUps("i") + ":thread:t:draft", personalUiaThreadDraft("i", "t"))
    }

    @Test
    fun anUnknownTextLeavesTheSavedOne() {
        assertNull(personalUiaDraftText(settled = false, held = false, field = "x", followUp = "", replying = false))
        assertNull(personalUiaDraftText(settled = true, held = true, field = "x", followUp = "", replying = false))
        assertNull(personalUiaDraftText(settled = true, held = false, field = null, followUp = "", replying = false))
        assertEquals("", personalUiaDraftText(settled = true, held = false, field = "", followUp = "", replying = false))
        assertEquals("y", personalUiaDraftText(settled = true, held = false, field = null, followUp = "y", replying = true))
    }
}
