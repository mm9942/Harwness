package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class VpnAuthorizationTest {
    @Test fun setupWithNoHubOrSelectedAppsRequestsAndroidPermissionOnly() {
        val flow = VpnAuthorization()
        var launches = 0
        flow.request(VpnAction.Setup, { launches++; true }) { fail("approval is still pending") }
        assertEquals(1, launches)
        assertEquals(VpnAction.Setup, flow.finish(true, null))
        assertFalse(flow.pending)
    }

    @Test fun alreadyPreparedSetupCompletesWithoutStartingTheTunnel() {
        val flow = VpnAuthorization()
        var result: VpnAction? = null
        flow.request(VpnAction.Setup, { false }) { result = it }
        assertEquals(VpnAction.Setup, result)
        assertFalse(flow.pending)
    }

    @Test fun startAfterPermissionBelongsOnlyToTheOriginalProfileAndIsConsumedOnce() {
        val flow = VpnAuthorization()
        val start = VpnAction.Start("A", VpnProfileSettings(enabled = true, deviceWide = true))
        flow.request(start, { true }) { fail() }
        flow.request(VpnAction.Setup, { fail(); true }) { fail() }
        assertEquals(start, flow.finish(true, "A"))
        assertNull(flow.finish(true, "A"))
        flow.request(start, { true }) { fail() }
        assertEquals(VpnAction.Setup, flow.finish(true, "B"))
    }

    @Test fun cancelledAndFailedDialogsCanBeRetried() {
        val flow = VpnAuthorization()
        flow.request(VpnAction.Setup, { true }) { fail() }
        assertNull(flow.finish(false, null))
        assertThrows(IllegalStateException::class.java) {
            flow.request(VpnAction.Setup, { error("system refused dialog") }) { fail() }
        }
        assertFalse(flow.pending)
        var ready = false
        flow.request(VpnAction.Setup, { false }) { ready = true }
        assertTrue(ready)
    }
}
