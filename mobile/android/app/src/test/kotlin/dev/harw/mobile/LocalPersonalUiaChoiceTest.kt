package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.LocalAssistantSetup
import uniffi.harw_mobile_ffi.UiaProfile

class LocalPersonalUiaChoiceTest {
    private val offline = WorkspaceState(local = true, setupPending = false)

    @Test
    fun localDefinitionsCanBeListedWithoutAConnectionOrDeviceEnrollment() {
        assertEquals(LocalPersonalUiaSource(null, 0L, null), offline.localPersonalUiaSource())
        assertNull(offline.copy(local = false).localPersonalUiaSource())
        assertNull(offline.copy(setupPending = true).localPersonalUiaSource())
        assertNull(offline.copy(forgetting = true).localPersonalUiaSource())
        assertNull(offline.copy(stopping = true).localPersonalUiaSource())
        assertNull(offline.copy(phase = ConnectionPhase.REVOKED).localPersonalUiaSource())
    }

    @Test
    fun aLocalReadCannotFollowAnIdentityResetOrReplacementHost() {
        val state = offline.copy(deviceNodeId = "phone", generation = 4L, phase = ConnectionPhase.CONNECTED)
        val source = state.localPersonalUiaSource()
        assertEquals(LocalPersonalUiaSource("phone", 0L, 4L), source)
        assertNotEquals(source, state.copy(deviceNodeId = "other").localPersonalUiaSource())
        assertNotEquals(source, state.copy(sessionResetEpoch = 1L).localPersonalUiaSource())
        assertNotEquals(source, state.copy(generation = 5L).localPersonalUiaSource())
    }

    @Test
    fun keepStoreOrderAndLegacyNamesWithoutSelectingAnAmbiguousDefinition() {
        val profiles = listOf(
            UiaProfile(id = "active@1", name = "Zoe", active = true),
            UiaProfile(id = "legacy@1", name = "", active = false),
            UiaProfile(id = "duplicate@1", name = "A", active = false),
            UiaProfile(id = "duplicate@1", name = "B", active = false),
            UiaProfile(id = " ", name = "Blank", active = false),
            UiaProfile(id = "other@1", name = "Zoe", active = false),
        )
        assertEquals(
            listOf(
                LocalPersonalUiaChoice("active@1", "Zoe"),
                LocalPersonalUiaChoice("legacy@1", ""),
                LocalPersonalUiaChoice("other@1", "Zoe"),
            ),
            localPersonalUiaChoices(profiles),
        )
    }

    private fun setup(uiaId: String?, name: String = "Ari", available: Boolean = true) =
        LocalAssistantSetup(uiaId, name, available, null, null)

    @Test
    fun anUnsetChoiceAndAMissingUiaStayDifferent() {
        assertEquals(LocalUiaSetting.NotSet, localUiaSetting(setup(null, available = false)))
        assertEquals(LocalUiaSetting.NotSet, localUiaSetting(setup(" ", available = false)))
        assertEquals(LocalUiaSetting.Missing, localUiaSetting(setup("ari", name = "", available = false)))
        assertEquals(LocalUiaSetting.Chosen(ari), localUiaSetting(setup("ari")))
        // The page names an unnamed UIA. The setting keeps the empty name.
        assertEquals(LocalUiaSetting.Chosen(LocalPersonalUiaChoice("ari", "")), localUiaSetting(setup("ari", name = "")))
    }

    private val ari = LocalPersonalUiaChoice("ari", "Ari")
    private val down = LocalUiaOpenHost(online = false, connecting = false, blocked = false, profile = null)
    private val connecting = down.copy(connecting = true)
    private val online = down.copy(online = true)
    private val ready = online.copy(profile = "one")

    private fun LocalUiaOpening.tap(
        previousLocal: Boolean = true, previousChosen: Boolean = true, profile: String? = null, epoch: Long? = null,
    ): LocalUiaOpenRequest = checkNotNull(begin(ari, true, previousLocal, previousChosen, profile, epoch))

    private fun stop(problem: LocalUiaOpenProblem) = LocalUiaOpenStep.Stop(problem)

    @Test
    fun theHostViewFollowsTheWorkspace() {
        assertEquals(down, offline.localUiaOpenHost(null))
        assertEquals(down, offline.copy(phase = ConnectionPhase.FAILED).localUiaOpenHost(null))
        assertEquals(connecting, offline.copy(phase = ConnectionPhase.CONNECTING).localUiaOpenHost(null))
        assertEquals(connecting, offline.copy(phase = ConnectionPhase.RECONNECTING).localUiaOpenHost(null))
        assertEquals(ready, offline.copy(phase = ConnectionPhase.CONNECTED).localUiaOpenHost("one"))
        assertTrue(offline.copy(phase = ConnectionPhase.REVOKED).localUiaOpenHost(null).blocked)
        assertTrue(offline.copy(setupPending = true).localUiaOpenHost(null).blocked)
        assertTrue(offline.copy(forgetting = true).localUiaOpenHost(null).blocked)
    }

    @Test
    fun aRunningHostOpensAtOnceAndOnlyOnce() {
        for (previousLocal in listOf(true, false)) {
            val opening = LocalUiaOpening()
            val request = opening.tap(previousLocal = previousLocal)
            assertNull(opening.begin(LocalPersonalUiaChoice("zoe", "Zoe"), true, true, true, null))
            assertSame(request, opening.pending)
            assertEquals(LocalUiaOpenStep.Open, opening.next(request, ready, 0L))
            assertTrue(opening.take(request))
            assertFalse(opening.take(request))
            assertNull(opening.pending)
            assertEquals(LocalUiaOpenStep.Wait(null), opening.next(request, ready, 0L))
        }
    }

    @Test
    fun cancelReturnsThePreviousTabAndEndsTheAutomaticOpen() {
        for (previousLocal in listOf(true, false)) {
            val opening = LocalUiaOpening()
            opening.autoOpen = true
            val visit = LocalUiaReminderVisit("one", "ari", 0L)
            opening.reminder = visit
            val request = opening.tap(previousLocal = previousLocal, previousChosen = !previousLocal)
            assertSame(request, opening.cancel())
            assertEquals(previousLocal, request.previousLocal)
            assertEquals(!previousLocal, request.previousChosen)
            assertNull(opening.pending)
            assertNull(opening.stopped)
            assertFalse(opening.autoOpen)
            assertSame(visit, opening.reminder)
            assertNull(opening.cancel())
            assertFalse(opening.take(request))
            assertFalse(opening.stop(request, LocalUiaOpenProblem.HostFailed, null))
            assertNull(opening.stopped)
        }
    }

    @Test
    fun aHostThatStartsLateStillOpens() {
        val opening = LocalUiaOpening()
        val request = opening.tap()
        // Also the FAILED phase of an earlier start looks like this.
        assertEquals(LocalUiaOpenStep.Wait(LocalUiaOpenLimitMs), opening.next(request, down, 1_000L))
        assertEquals(LocalUiaOpenStep.Wait(5_000L), opening.next(request, down, 11_000L))
        assertEquals(LocalUiaOpenStep.Wait(null), opening.next(request, connecting, 12_000L))
        // A visible start has no limit. The wait for the profile gets its own.
        assertEquals(LocalUiaOpenStep.Wait(LocalUiaOpenLimitMs), opening.next(request, online, 90_000L))
        assertEquals(LocalUiaOpenStep.Open, opening.next(request, ready, 91_000L))
    }

    @Test
    fun aStartThatFailsStopsWithoutWaiting() {
        val failed = stop(LocalUiaOpenProblem.HostFailed)
        for (seen in listOf(connecting, online)) {
            val opening = LocalUiaOpening()
            val request = opening.tap()
            opening.next(request, seen, 0L)
            assertEquals(failed, opening.next(request, down, 1L))
            assertTrue(opening.stop(request, LocalUiaOpenProblem.HostFailed, "reason"))
            val stopped = checkNotNull(opening.stopped)
            assertEquals(ari, stopped.choice)
            assertEquals("reason", stopped.detail)
            assertNull(opening.pending)
            // The next tap starts afresh.
            val again = opening.tap()
            assertNull(opening.stopped)
            assertEquals(LocalUiaOpenStep.Wait(LocalUiaOpenLimitMs), opening.next(again, down, 2L))
        }
        val opening = LocalUiaOpening()
        assertEquals(failed, opening.next(opening.tap(), down.copy(blocked = true), 0L))
    }

    @Test
    fun aHostWithoutProgressRunsIntoTheLimit() {
        for ((host, problem) in listOf(
            down to LocalUiaOpenProblem.HostFailed, online to LocalUiaOpenProblem.Unavailable,
        )) {
            val opening = LocalUiaOpening()
            val request = opening.tap()
            opening.next(request, host, 100L)
            assertEquals(LocalUiaOpenStep.Wait(1L), opening.next(request, host, 100L + LocalUiaOpenLimitMs - 1L))
            assertEquals(stop(problem), opening.next(request, host, 100L + LocalUiaOpenLimitMs))
        }
    }

    @Test
    fun anotherProfileOpensNothing() {
        val opening = LocalUiaOpening()
        val request = opening.tap(profile = "one")
        assertEquals(LocalUiaOpenStep.Open, opening.next(request, ready, 0L))
        assertEquals(stop(LocalUiaOpenProblem.ProfileChanged), opening.next(request, ready.copy(profile = "two"), 0L))
    }

    @Test
    fun aBuildWithoutThePrivateAssistantOpensNothing() {
        val opening = LocalUiaOpening()
        assertNull(opening.begin(ari, included = false, previousLocal = true, previousChosen = true, profile = "one"))
        assertNull(opening.pending)
        assertEquals(LocalUiaOpenProblem.NotIncluded, opening.stopped?.problem)
        assertEquals(ari, opening.stopped?.choice)
    }

    @Test
    fun anOutdatedReminderNamesNoUia() {
        val visit = LocalUiaReminderVisit("one", "ari", 3L)
        assertEquals(ari, localUiaReminderChoice(visit, listOf(LocalPersonalUiaChoice("zoe", "Zoe"), ari), 3L))
        assertNull(localUiaReminderChoice(visit, listOf(ari), 4L))
        assertNull(localUiaReminderChoice(visit, listOf(LocalPersonalUiaChoice("zoe", "Ari")), 3L))
        assertNull(localUiaReminderChoice(visit, null, 3L))
        val opening = LocalUiaOpening()
        val request = opening.tap(profile = visit.profile, epoch = visit.epoch)
        assertEquals(3L, request.epoch)
        assertEquals(stop(LocalUiaOpenProblem.ProfileChanged), opening.next(request, ready.copy(profile = "two"), 0L))
    }

    @Test
    fun aReminderIsTakenOnce() {
        val opening = LocalUiaOpening()
        val visit = LocalUiaReminderVisit("one", "ari", 0L)
        assertFalse(opening.takeReminder(visit))
        opening.reminder = visit
        assertFalse(opening.takeReminder(visit.copy(uiaId = "zoe")))
        assertTrue(opening.takeReminder(visit))
        assertNull(opening.reminder)
        assertFalse(opening.takeReminder(visit))
    }
}
