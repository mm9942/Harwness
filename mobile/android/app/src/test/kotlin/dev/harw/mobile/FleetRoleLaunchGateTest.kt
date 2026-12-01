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
        assertTrue(launch.retire(old.id))
        val next = checkNotNull(launch.offer("new origin"))
        assertFalse(launch.retire(old.id))
        assertFalse(launch.owns(old))
        assertTrue(launch.owns(next))
    }
}
