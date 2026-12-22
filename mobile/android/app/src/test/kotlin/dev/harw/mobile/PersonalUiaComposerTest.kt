package dev.harw.mobile

import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaSettingsStatus

class PersonalUiaComposerTest {
    @Test
    fun oneConfirmationOnlyConsumesTheCurrentPagePermit() {
        val firstPage = PersonalUiaComposerPermit()
        assertTrue(firstPage.consume())
        assertFalse(firstPage.consume())
        assertTrue(PersonalUiaComposerPermit().consume())
    }

    @Test
    fun messageBoundsCountUtf8WithoutRewritingText() {
        assertTrue(validPersonalUiaMessage("👩".repeat(1024)))
        assertFalse(validPersonalUiaMessage("👩".repeat(1025)))
        assertTrue(validPersonalUiaMessage("eins\n\tzwei"))
        assertFalse(validPersonalUiaMessage("\u0000"))
        assertFalse(validPersonalUiaMessage(" \n\t"))
        assertFalse(validPersonalUiaMessage("\uD800"))
    }

    @Test
    fun theWritingAreaNamesWhyWritingIsNotPossible() {
        fun writing(
            loaded: Boolean = true, outcomeOpen: Boolean = false, permitted: Boolean = false,
            interactive: Boolean = true, older: Boolean = false,
        ) = personalUiaWriting(loaded, outcomeOpen, permitted, interactive, older)
        assertEquals(PersonalUiaWriting.Hidden, writing(loaded = false))
        assertEquals(PersonalUiaWriting.Hidden, writing(outcomeOpen = true, permitted = true))
        assertEquals(PersonalUiaWriting.Ready, writing(permitted = true))
        assertEquals(PersonalUiaWriting.ReadOnly, writing())
        assertEquals(PersonalUiaWriting.Reading, writing(interactive = false))
        assertEquals(PersonalUiaWriting.Older, writing(older = true))
        assertEquals(PersonalUiaWriting.Older, writing(interactive = false, older = true))
    }

    @Test
    fun aRunningReplyTakesNextMessagesEvenWithAnOpenOutcome() {
        for (loaded in listOf(false, true)) for (outcomeOpen in listOf(false, true)) {
            assertEquals(
                PersonalUiaWriting.Queue,
                personalUiaWriting(loaded, outcomeOpen, permitted = false, interactive = false, older = false, replying = true),
            )
        }
    }

    @Test
    fun onlyALostAuthorityClosesTheVisitFromTheInbox() {
        for (status in MobilePersonalUiaSettingsStatus.entries) {
            val closes = status == MobilePersonalUiaSettingsStatus.REVOKED ||
                status == MobilePersonalUiaSettingsStatus.REFRESH_REQUIRED
            assertEquals(status.name, closes, personalUiaInboxCloses(status))
        }
    }

    @Test
    fun nextMessagesHaveTheSameBoundsAsDirectOnes() = runBlocking {
        val followUps = AssistantFollowUps(storage = null, ::validPersonalUiaMessage)
        followUps.load()
        assertTrue(followUps.add("x".repeat(4096)))
        assertFalse(followUps.add("x".repeat(4097)))
        assertFalse(followUps.add(" \n"))
        assertEquals(1, followUps.items.size)
    }

    @Test
    fun joinedDraftsKeepBothTextsOrNone() {
        assertEquals("eins", joinPersonalUiaDrafts("eins", ""))
        assertEquals("zwei", joinPersonalUiaDrafts(" ", "zwei"))
        assertEquals("eins\n\nzwei", joinPersonalUiaDrafts("eins", "zwei"))
        assertNull(joinPersonalUiaDrafts("x".repeat(4096), "zwei"))
    }
}
