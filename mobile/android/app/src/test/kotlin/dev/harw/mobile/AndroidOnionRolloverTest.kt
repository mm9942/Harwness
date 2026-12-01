package dev.harw.mobile

import java.io.ByteArrayInputStream
import org.junit.Assert.assertEquals
import org.junit.Test

class AndroidOnionRolloverTest {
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
