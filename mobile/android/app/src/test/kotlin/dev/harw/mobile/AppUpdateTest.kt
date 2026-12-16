package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class AppUpdateTest {
    private val beta = AppReleaseChannel.Beta
    private val stable = AppReleaseChannel.Stable

    private fun offer(code: Int, channel: AppReleaseChannel = beta) =
        UpdateInfo(code, "v$code", "", "$UpdateBase/apk/$code.apk", "a".repeat(64), 100L, channel)

    @Test
    fun lateGetCannotClearOrDowngradeNewerEvent() {
        val latest = offer(74)
        assertEquals(latest, newestUpdate(beta, 73, null, latest))
        assertEquals(latest, newestUpdate(beta, 73, latest, offer(73)))
        assertEquals(latest, newestUpdate(beta, 72, latest, offer(73)))
        assertEquals(latest, newestUpdate(beta, 72, offer(73), latest))
        assertNull(newestUpdate(beta, 74, latest, offer(73)))
    }

    @Test
    fun betaRequiresExplicitChannelAndSwitchingBackNeverDowngrades() {
        assertEquals("$UpdateBase/v1/latest?channel=beta", beta.path("latest"))
        assertEquals("$UpdateBase/v1/events?channel=beta", beta.path("events"))
        assertNull(newestUpdate(stable, 61, null, offer(74)))
        assertNull(newestUpdate(stable, 73, offer(74), offer(61, stable)))
        assertEquals(offer(75, stable), newestUpdate(stable, 74, offer(75, stable), offer(76)))
    }

    @Test
    fun laterOnlyDefersTheSameVersionForOneDay() {
        val start = 1234L
        val end = start + 86_400_000L
        assertFalse(updateSnoozed(73, 73, 0, start))
        assertFalse(updateSnoozed(73, 73, start, start - 1))
        assertTrue(updateSnoozed(73, 73, start, end - 1))
        assertFalse(updateSnoozed(73, 73, start, end))
        assertFalse(updateSnoozed(74, 73, start, start + 1))
    }

    @Test
    fun manifestRetriesRecoverWithoutAnotherLifecycleStart() {
        var wait = 0L
        for (expected in listOf(30L, 60L, 120L, 240L, 300L, 300L)) {
            wait = nextUpdateCheckDelay(wait, succeeded = false)
            assertEquals(expected * 1_000L, wait)
        }
        val regular = nextUpdateCheckDelay(wait, succeeded = true)
        assertEquals(30 * 60_000L, regular)
        assertEquals(30_000L, nextUpdateCheckDelay(regular, succeeded = false))
    }

    @Test
    fun backgroundReleaseReplacesOldDownloadButRespectsLaterAndManualReopen() {
        val old = offer(76)
        val fresh = offer(77)
        val latest = newestUpdate(beta, 75, old, fresh)
        assertEquals(fresh, pendingUpdate(latest, old, snoozed = false, manual = false))
        assertNull(pendingUpdate(latest, old, snoozed = true, manual = false))
        assertNull(pendingUpdate(latest, null, snoozed = true, manual = false))
        val reopened = pendingUpdate(latest, null, snoozed = true, manual = true)
        assertEquals(fresh, reopened)
        assertEquals(fresh, pendingUpdate(latest, reopened, snoozed = true, manual = false))
        assertNull(pendingUpdate(null, reopened, snoozed = false, manual = false))
    }

    @Test
    fun stoppedStreamExitsAtHeartbeatAndNextStreamDeliversFreshManifest() {
        val received = mutableListOf<String>()
        var active = true
        val old = sequence {
            yield("event: update")
            yield("data: old")
            active = false
            yield(": ping")
            error("reader continued after stop")
        }
        consumeUpdateEvents(old, { active }) { received.add(it) }
        val fresh = sequenceOf(": ping", "", "data: ignored", "event: update", "data: fresh", "")
        consumeUpdateEvents(fresh, { true }) { received.add(it) }
        assertEquals(listOf("old", "fresh"), received)
    }
}
