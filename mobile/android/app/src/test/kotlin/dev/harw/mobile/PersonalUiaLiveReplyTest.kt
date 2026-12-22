package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaHistoryPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaLiveEvent
import uniffi.harw_mobile_ffi.MobilePersonalUiaLiveStatus
import uniffi.harw_mobile_ffi.MobilePersonalUiaLiveUpdate
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole

class PersonalUiaLiveReplyTest {
    private fun update(
        vararg events: MobilePersonalUiaLiveEvent,
        status: MobilePersonalUiaLiveStatus = MobilePersonalUiaLiveStatus.FOLLOWING,
    ) = MobilePersonalUiaLiveUpdate(status, events.toList(), canStop = true, checkHistory = false)

    private fun page(last: MobilePersonalUiaMessageRole) = PersonalUiaHistoryView(
        MobilePersonalUiaHistoryPage(listOf(MobilePersonalUiaMessage(last, "text", false, null)), false), false, null, Any(),
    )

    private fun started(own: Boolean) = MobilePersonalUiaLiveEvent.Started(1uL, own)

    @Test
    fun aLostConnectionKeepsTheTextAndAnEndDropsIt() {
        val state = PersonalUiaLiveState()
        state.adopt(update(started(false), MobilePersonalUiaLiveEvent.Text("Hel")), null, false)
        state.adopt(update(status = MobilePersonalUiaLiveStatus.LOST), null, false)
        assertFalse(state.connected)
        state.adopt(update(MobilePersonalUiaLiveEvent.Text("lo")), null, false)
        assertEquals("Hello", state.turn?.text)
        state.adopt(update(status = MobilePersonalUiaLiveStatus.ENDED), null, false)
        assertNull(state.turn)
        assertFalse(state.canStop)
    }

    @Test
    fun aPageWithTheReplyHidesTheProvisionalText() {
        val before = page(MobilePersonalUiaMessageRole.ASSISTANT)
        val turn = PersonalUiaLiveTurn(1uL, own = true, sentHere = false, pageBefore = before)
        assertTrue(turn.visible(null))
        assertTrue(turn.visible(before))
        assertTrue(turn.visible(page(MobilePersonalUiaMessageRole.USER)))
        assertFalse(turn.visible(page(MobilePersonalUiaMessageRole.ASSISTANT)))
    }

    @Test
    fun longTextIsCutAtAWholeCharacterAndSaysSo() {
        val turn = PersonalUiaLiveTurn(1uL, own = true, sentHere = true, pageBefore = null)
        turn.append("\uD83D\uDC69" + "x".repeat(64 * 1024 - 1))
        assertTrue(turn.gap)
        assertEquals(64 * 1024 - 1, turn.text.length)
        assertTrue(turn.text.all { it == 'x' })
    }

    @Test
    fun onlyAStopWithoutASendHereHasItsOwnNotice() {
        val here = PersonalUiaLiveState()
        here.adopt(update(started(true)), null, sending = true)
        here.adopt(update(MobilePersonalUiaLiveEvent.Stopped), null, sending = false)
        assertNull(here.notice)
        val reopened = PersonalUiaLiveState()
        reopened.adopt(update(started(true)), null, sending = false)
        reopened.adopt(update(MobilePersonalUiaLiveEvent.Stopped), null, sending = false)
        assertEquals(R.string.assistant_follow_up_stopped, reopened.notice?.text)
    }

    @Test
    fun anUnknownProviderStatusIsNotShownAsANumber() {
        val state = PersonalUiaLiveState()
        state.adopt(update(started(true), MobilePersonalUiaLiveEvent.Failed("provider", null, "limit")), null, true)
        assertEquals("provider · limit", state.notice?.detail)
    }

    @Test
    fun onlyAFinishedTurnIsSettledByAPage() {
        val state = PersonalUiaLiveState()
        state.adopt(update(started(true)), null, true)
        state.settleFinished()
        assertNotNull(state.turn)
        state.adopt(update(MobilePersonalUiaLiveEvent.Committed), null, true)
        state.settleFinished()
        assertNull(state.turn)
    }

    @Test
    fun reconnectsSlowDownAndStayBounded() {
        val lost = MobilePersonalUiaLiveStatus.LOST
        val waits = listOf(1, 2, 3, 100).map { personalUiaLiveDelay(lost, it, sending = false) }
        assertEquals(listOf(2_000L, 4_000L, 8_000L, 60_000L), waits)
        val waiting = MobilePersonalUiaLiveStatus.WAITING
        assertEquals(2_000L, personalUiaLiveDelay(waiting, 0, sending = true))
        assertEquals(20_000L, personalUiaLiveDelay(waiting, 0, sending = false))
    }
}
