package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test

class FleetRoleLaunchGateTest {
    @Test fun remoteOrRecreatedIntentCannotMountTheRole() {
        val launch = FleetRoleLaunchGate()
        assertNull(launch.claim("unheld"))
        val first = checkNotNull(launch.offer("exact origin"))
        assertEquals(first, launch.claim(first.id))
        assertNull(launch.claim(first.id))
        assertNull(FleetRoleLaunchGate().claim(first.id))
        assertNull(launch.offer("different origin"))
    }

    @Test fun retirementCannotStopAReplacementOrAllowAStaleStatus() {
        val launch = FleetRoleLaunchGate()
        val old = checkNotNull(launch.offer("old origin"))
        assertTrue(launch.finish(old, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))
        val next = checkNotNull(launch.offer("new origin"))
        assertFalse(launch.finish(old, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))
        assertFalse(launch.requestStop(old))
        assertFalse(launch.owns(old))
        assertTrue(launch.owns(next))
    }

    @Test fun withdrawalDuringBlockingStartupKeepsTheExactTicketUntilJoin() {
        val launch = FleetRoleLaunchGate()
        val ticket = checkNotNull(launch.offer("exact origin"))
        assertEquals(ticket, launch.claim(ticket.id))
        assertTrue(launch.beginNativeStart(ticket))
        assertTrue(launch.requestStop(ticket))
        assertFalse(launch.active(ticket))
        assertFalse(launch.finish(ticket, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))
        assertFalse(launch.finish(ticket, FleetRoleLaunchGate.Completion.NATIVE_JOINED))
        assertNull(launch.offer("replacement"))

        assertTrue(launch.nativeStartReturned(ticket, owner = true))
        assertFalse(launch.active(ticket))
        assertFalse(launch.finish(ticket, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))
        assertNull(launch.offer("replacement"))
        assertTrue(launch.finish(ticket, FleetRoleLaunchGate.Completion.NATIVE_JOINED))
        assertTrue(launch.offer("replacement") != null)
    }

    @Test fun deniedForegroundAndKnownNativeStartFailureReleaseOnlyTheirOwnTicket() {
        val launch = FleetRoleLaunchGate()
        val denied = checkNotNull(launch.offer("denied foreground start"))
        assertEquals(denied, launch.claim(denied.id))
        assertTrue(launch.finish(denied, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))

        val failed = checkNotNull(launch.offer("native startup fails"))
        assertEquals(failed, launch.claim(failed.id))
        assertTrue(launch.beginNativeStart(failed))
        assertFalse(launch.nativeStartReturned(denied, owner = false))
        assertTrue(launch.nativeStartReturned(failed, owner = false))
        assertTrue(launch.finish(failed, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))
    }

    @Test fun withdrawalBeforeForegroundDeliveryPreventsNativeStart() {
        val launch = FleetRoleLaunchGate()
        val ticket = checkNotNull(launch.offer("pending intent"))
        assertTrue(launch.requestStop(ticket))
        assertEquals(ticket, launch.claim(ticket.id))
        assertFalse(launch.beginNativeStart(ticket))
        assertTrue(launch.finish(ticket, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))
    }

    @Test fun uncertainStartupOrTeardownCannotReleaseTheRole() {
        for (ownerReturned in listOf(false, true)) {
            val launch = FleetRoleLaunchGate()
            val ticket = checkNotNull(launch.offer("uncertain owner"))
            assertEquals(ticket, launch.claim(ticket.id))
            assertTrue(launch.beginNativeStart(ticket))
            if (ownerReturned) assertTrue(launch.nativeStartReturned(ticket, owner = true))
            assertTrue(launch.markUnconfirmed(ticket))
            assertFalse(launch.active(ticket))
            assertFalse(launch.nativeStartReturned(ticket, owner = false))
            assertFalse(launch.finish(ticket, FleetRoleLaunchGate.Completion.NO_NATIVE_OWNER))
            assertFalse(launch.finish(ticket, FleetRoleLaunchGate.Completion.NATIVE_JOINED))
            assertNull(launch.offer("replacement"))
        }
    }
}
