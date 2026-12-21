package dev.harw.mobile

import java.io.ByteArrayInputStream
import java.io.InputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileWorkspacePin

class WorkspaceReaderTest {
    @Test
    fun onlyTheDedicatedPublicPinIsExportedAndFieldsCannotInjectToml() {
        val pin = MobileWorkspacePin("phone-ff", "aa".repeat(1952), "bb".repeat(32))
        val document = workspacePublicPin(pin)
        assertEquals(
            listOf(
                "# agent_fingerprint_hex = \"${pin.agentFingerprintHex}\"",
                "agent_node = \"phone-ff\"",
                "agent_public_key_hex = \"${pin.agentPublicKeyHex}\"",
            ), document.trimEnd().lines(),
        )
        assertFalse("session" in document)
        assertFalse("onion" in document)
        assertThrows(IllegalArgumentException::class.java) {
            workspacePublicPin(pin.copy(agentNode = "reader\"\nsession = \"other"))
        }
        assertThrows(IllegalArgumentException::class.java) { workspacePublicPin(pin.copy(agentPublicKeyHex = "00")) }
    }

    @Test
    fun importRequiresAnActualBoundedDocumentAndRejectsANonAdvancingProvider() {
        val exact = ByteArray(12 * 1024) { it.toByte() }
        assertArrayEquals(exact, readWorkspaceTarget(ByteArrayInputStream(exact)))
        for (invalid in listOf(ByteArray(0), exact + 1.toByte())) {
            assertThrows(IllegalArgumentException::class.java) { readWorkspaceTarget(ByteArrayInputStream(invalid)) }
        }
        val blocked = object : InputStream() {
            override fun read(): Int = 0
            override fun read(buffer: ByteArray, offset: Int, length: Int): Int = 0
        }
        assertThrows(IllegalArgumentException::class.java) { readWorkspaceTarget(blocked) }
    }

    @Test
    fun navigationNeverLeaksACountWithoutTheVerifiedForegroundName() {
        val projection = PersonalUiaBadge(7u, "UI", null, 900L)
        fun shortcut(name: String?) = homeShortcuts(
            true, false, false, selectedPersonalUiaName = name, selectedPersonalUiaBadge = projection,
        ).single { it.action == HomeAction.PersonalUia }
        assertNull(shortcut(null).badge)
        assertEquals(projection, shortcut("Verified").badge)
        assertEquals(0L, projection.remaining(899L))
        assertEquals(60_000L, projection.remaining(900L))
        assertEquals(1L, projection.remaining(60_899L))
        assertEquals(0L, projection.remaining(60_900L))
        assertTrue(projection.remaining(Long.MAX_VALUE) == 0L)
    }
}
