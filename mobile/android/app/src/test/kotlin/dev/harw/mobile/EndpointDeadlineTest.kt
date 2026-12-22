package dev.harw.mobile

import java.time.Instant
import java.time.ZoneId
import java.time.ZoneOffset
import java.util.Locale
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class EndpointDeadlineTest {
    /** harw_protocol::endpoint::MAX_LEASE_SECS */
    private val rustLimit = 600

    @Test
    fun thePreselectedDeadlineKeepsTheFormerFixedDuration() {
        assertTrue(DefaultEndpointShareMinutes in EndpointShareMinutes)
        assertEquals(600u.toUShort(), endpointShareSeconds(DefaultEndpointShareMinutes))
    }

    @Test
    fun everyOfferedDeadlineStaysWithinTheRustLimit() {
        assertEquals(EndpointShareMinutes.distinct().sorted(), EndpointShareMinutes)
        for (minutes in EndpointShareMinutes) {
            val seconds = checkNotNull(endpointShareSeconds(minutes)).toInt()
            assertEquals(minutes * 60, seconds)
            assertTrue(seconds in 1..rustLimit)
        }
    }

    @Test
    fun aDeadlineThatWasNotOfferedIsRefusedInsteadOfClamped() {
        for (minutes in listOf(Int.MIN_VALUE, -1, 0, 3, 11, 1_093, Int.MAX_VALUE)) {
            assertNull(endpointShareSeconds(minutes))
        }
    }

    @Test
    fun theShownEndFollowsTheChoiceTheClockAndTheZone() {
        val now = Instant.parse("2026-11-22T23:55:07Z").toEpochMilli()
        assertEquals("23:56:07", endpointShareEnd(1, now, Locale.GERMANY, ZoneOffset.UTC))
        assertEquals("00:05:07", endpointShareEnd(10, now, Locale.GERMANY, ZoneOffset.UTC))
        assertEquals("00:05:08", endpointShareEnd(10, now + 1_000L, Locale.GERMANY, ZoneOffset.UTC))
        assertEquals("01:05:07", endpointShareEnd(10, now, Locale.GERMANY, ZoneId.of("Europe/Berlin")))
    }
}
