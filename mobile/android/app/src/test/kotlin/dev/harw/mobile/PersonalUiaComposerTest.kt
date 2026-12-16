package dev.harw.mobile

import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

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
}
