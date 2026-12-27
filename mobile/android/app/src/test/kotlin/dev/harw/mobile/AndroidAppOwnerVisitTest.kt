package dev.harw.mobile

import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.ServerProfile

class AndroidAppOwnerVisitTest {
    @Test fun onlyExactUnsharedCurrentSignerCanEnterReview() {
        val pin = "ab".repeat(32)
        val packageName = "example.synthetic"
        fun match(
            uid: Int = 10123, names: List<String> = listOf(packageName),
            shared: Boolean = false, signer: String = pin, expected: String = pin,
        ) = matchesAppCaller(uid, names, shared, 10123, signer, expected, packageName)
        assertTrue(match())
        assertTrue(matchesAppCaller(10123, listOf("example.reader"), false, 10123, pin, pin, "example.reader"))
        assertFalse(matchesAppCaller(10123, listOf(packageName), false, 10123, pin, pin, "example.reader"))
        assertFalse(match(uid = 10124))
        assertFalse(match(shared = true))
        assertFalse(match(names = listOf(packageName, "other")))
        assertFalse(match(names = emptyList()))
        assertFalse(match(names = listOf("other")))
        assertFalse(match(signer = "cd".repeat(32)))
        assertFalse(match(signer = "$pin,$pin"))
        assertFalse(match(signer = "", expected = ""))
        assertFalse(match(signer = "0".repeat(64), expected = "0".repeat(64)))
    }

    @Test fun aSavedProfileDoesNotSubstituteForAnActiveOnionVisit() {
        val cloud = WorkspaceState(
            profile = ServerProfile(1u, "Demo", "", "gateway", "abcd", onion = "demo.onion:443"),
            profileCatalog = SessionProfileCatalog(listOf(SavedSessionProfile("a", "{}")), "a"),
            deviceNodeId = "device", generation = 2L, setupPending = false,
            phase = ConnectionPhase.CONNECTED, overviewLink = "visit",
            activeRoute = ConnectionRoute.ONION,
        )
        val scope = cloud.appOwnerScope()
        assertNotNull(scope)
        assertNull(cloud.copy(local = true).appOwnerScope())
        assertNull(cloud.copy(forgetting = true).appOwnerScope())
        assertNull(cloud.copy(phase = ConnectionPhase.REVOKED).appOwnerScope())
        assertNull(cloud.copy(phase = ConnectionPhase.CONNECTING).appOwnerScope())
        assertNull(cloud.copy(activeRoute = ConnectionRoute.DIRECT).appOwnerScope())
        assertNull(cloud.copy(profileCatalog = SessionProfileCatalog()).appOwnerScope())
        assertNull(cloud.copy(overviewLink = null).appOwnerScope())
        assertNull(cloud.copy(deviceNodeId = null).appOwnerScope())
        assertNotEquals(scope, cloud.copy(generation = 3L).appOwnerScope())
        assertNotEquals(scope, cloud.copy(overviewLink = "replacement").appOwnerScope())
        assertNotEquals(scope, cloud.copy(sessionResetEpoch = 1L).appOwnerScope())
    }
}
