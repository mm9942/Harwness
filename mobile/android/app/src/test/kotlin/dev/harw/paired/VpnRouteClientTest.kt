package dev.harw.paired

import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner
import org.robolectric.RuntimeEnvironment
import org.robolectric.annotation.Config

@RunWith(RobolectricTestRunner::class)
@Config(sdk = [35])
class VpnRouteClientTest {
    @Test fun noConfiguredOrValidInstallPinMeansNoBind() {
        val app = RuntimeEnvironment.getApplication()
        var called = false
        for (pin in listOf("", "not-a-pin", "0".repeat(64), "a".repeat(64))) {
            // The test app is not an authenticated installed Harw companion.
            assertNull(trustedHarwInstall(app, pin))
            assertNull(VpnRouteClient.bind(app, pin) { called = true })
        }
        assertFalse(called)
    }
}
