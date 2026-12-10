package dev.harw.mobile

import java.io.ByteArrayInputStream
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Test

class AndroidOnionRolloverTest {
    @Test
    fun `only the initial install may create an Onion journal without a floor`() {
        assertEquals(true, shouldProvisionOnionRollover(newRoleMarker = true, hasFloor = false))
        assertEquals(false, shouldProvisionOnionRollover(newRoleMarker = false, hasFloor = true))
        assertEquals(false, shouldProvisionOnionRollover(newRoleMarker = true, hasFloor = true))
    }

    @Test(expected = IllegalStateException::class)
    fun `existing opt-in cannot reset to genesis after losing its floor`() {
        shouldProvisionOnionRollover(newRoleMarker = false, hasFloor = false)
    }

    @Test
    fun `public role import accepts the exact UTF-8 bytes within the limit`() {
        val role = "{\"tenant\":\"München\"}"
        assertEquals(role, readOnionRolloverRole(ByteArrayInputStream(role.encodeToByteArray())))
    }

    @Test(expected = IllegalArgumentException::class)
    fun `public role import stops at the byte limit`() {
        readOnionRolloverRole(ByteArrayInputStream(ByteArray(16 * 1024 + 1) { 'x'.code.toByte() }))
    }

    @Test
    fun `recovery copies the exact bytes at the bundle limit`() {
        val bundle = ByteArray(2 * 1024 * 1024) { it.toByte() }
        assertArrayEquals(bundle, readOnionRolloverRecovery(ByteArrayInputStream(bundle), "invalid"))
    }

    @Test(expected = IllegalArgumentException::class)
    fun `recovery rejects files above the bundle limit`() {
        readOnionRolloverRecovery(ByteArrayInputStream(ByteArray(2 * 1024 * 1024 + 1)), "invalid")
    }

    @Test(expected = IllegalArgumentException::class)
    fun `recovery rejects empty files`() {
        readOnionRolloverRecovery(ByteArrayInputStream(ByteArray(0)), "invalid")
    }

    @Test
    fun `a crash may retain two consecutive checkpoint markers`() {
        requireConsecutiveRolloverMarkers(listOf(11uL, 12uL))
        requireConsecutiveRolloverMarkers(listOf(12uL))
    }

    @Test(expected = IllegalStateException::class)
    fun `divergent checkpoint markers require recovery`() {
        requireConsecutiveRolloverMarkers(listOf(11uL, 13uL))
    }

    @Test(expected = IllegalStateException::class)
    fun `duplicated checkpoint sequence requires recovery`() {
        requireConsecutiveRolloverMarkers(listOf(11uL, 11uL))
    }
}
