package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.InputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test

class PersonalUiaDocumentDraftTest {
    @Test
    fun acceptsExactBoundAndPreservesLineBreaks() {
        val selected = "über\r\n\t".encodeToByteArray()
        assertArrayEquals(selected, readPersonalDocument(selected.inputStream(), selected.size))
    }

    @Test
    fun oversizedFileCannotBecomeAnApparentlyCompleteExcerpt() {
        val stream = ByteArrayInputStream(ByteArray(4096))
        val failed = runCatching { readPersonalDocument(stream, 2048) }
        assertTrue(failed.isFailure)
        assertEquals(2047, stream.available())
        assertTrue(runCatching { readPersonalDocument(ByteArray(0).inputStream(), 1) }.isFailure)
    }

    @Test
    fun brokenProviderCannotSpinOnAnEmptyRead() {
        val broken = object : InputStream() {
            override fun read(): Int = -1
            override fun read(b: ByteArray, off: Int, len: Int): Int = 0
        }
        assertTrue(runCatching { readPersonalDocument(broken, 2) }.isFailure)
    }

    @Test
    fun ownProvidersAndCrossUserSelectorsAreExcluded() {
        val app = "dev.harw.mobile"
        assertTrue(personalDocumentProviderAllowed("com.android.externalstorage.documents", app))
        for (blocked in listOf(null, "", "10@external", "%40", "$app.updates", "$app.cloudfiles", app.uppercase())) {
            assertFalse(personalDocumentProviderAllowed(blocked, app))
        }
    }

    @Test
    fun aPermitCannotReceiveOrSendAfterItsVisitRetires() {
        val permit = PersonalUiaComposerPermit()
        permit.invalidate()
        assertFalse(permit.consume())
        assertFalse(permit.acceptDocument("", "late"))
        assertTrue(permit.draft.isEmpty())
        val fresh = PersonalUiaComposerPermit()
        fresh.draft = "later edit"
        assertFalse(fresh.acceptDocument("", "older draft"))
        assertTrue(fresh.acceptDocument("later edit", "selected draft"))
        assertTrue(fresh.consume())
        assertFalse(fresh.acceptDocument("selected draft", "overwriting"))
        assertEquals("selected draft", fresh.draft)
    }
}
