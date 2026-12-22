package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.OwnerStatusHubPin
import uniffi.harw_mobile_ffi.RoutePreference
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.SessionSnapshot
import uniffi.harw_mobile_ffi.TorBootstrap

class ConnectionRouteTest {
    private val vector = "2gzyxa5ihm7nsggfxnu52rck2vv4rvmdlkiu3zzui5du4xyclen53wid.onion:443"

    private fun profile(onion: String?) = ServerProfile(
        version = 1U,
        label = "Development",
        endpoint = "127.0.0.1:7410",
        serverNodeId = "node-a",
        serverPublicKeyHex = "01".repeat(1952),
        onion = onion,
    )

    private fun tor(percent: UInt = 45U, ready: Boolean = false, blocked: String? = null) =
        TorBootstrap(percent = percent, ready = ready, blocked = blocked, summary = "loading directory")

    @Test
    fun profileRoutesFollowTheProfile() {
        assertEquals(emptyList<ConnectionRoute>(), profileRoutes(null))
        assertEquals(listOf(ConnectionRoute.DIRECT), profileRoutes(profile(null)))
        assertEquals(
            listOf(ConnectionRoute.ONION, ConnectionRoute.DIRECT),
            profileRoutes(profile(vector)),
        )
    }

    @Test
    fun routeChoicesNeedMatchingProfileRoutes() {
        for (choice in RoutePreference.values()) {
            assertFalse(routeChoiceEnabled(choice, null))
        }
        assertFalse(routeChoiceEnabled(RoutePreference.ONION, profile(null)))
        assertTrue(routeChoiceEnabled(RoutePreference.DIRECT, profile(null)))
        assertTrue(routeChoiceEnabled(RoutePreference.ONION, profile(vector)))
        assertFalse(routeChoiceEnabled(RoutePreference.AUTO, profile(null)))
        assertTrue(routeChoiceEnabled(RoutePreference.AUTO, profile(vector)))
        val onionOnly = profile(vector).copy(endpoint = "")
        assertEquals(listOf(ConnectionRoute.ONION), profileRoutes(onionOnly))
        assertFalse(routeChoiceEnabled(RoutePreference.DIRECT, onionOnly))
        assertFalse(routeChoiceEnabled(RoutePreference.AUTO, onionOnly))
    }

    @Test
    fun aSavedVpnGatePreventsColdOrRetryFallbackToPreviouslyAuthorizedDirectIp() {
        val saved = profile(vector)
        for (prior in RoutePreference.entries) {
            assertNull(selectedChatRoute(saved, prior, worker = false, protectedRoute = true, bound = false))
            assertEquals(RoutePreference.ONION, selectedChatRoute(saved, prior, false, true, true))
            assertEquals(RoutePreference.ONION, selectedChatRoute(saved, prior, true, false, true))
            assertNull(selectedChatRoute(profile(null), prior, false, true, true))
            assertEquals(prior, selectedChatRoute(saved, prior, false, false, true))
        }
    }

    @Test
    fun vpnReadyMustNotReopenAnOldProfileOrAStoppedChat() {
        val a = SessionProfileVisit("A", 18)
        val b = SessionProfileVisit("B", 18)
        val next = a.copy(epoch = 19)
        assertTrue(shouldStartVpnChat(a, a, false, false, a, false))
        assertTrue(shouldStartVpnChat(a, a, false, true, null, false))
        for (other in listOf(b, next, null)) {
            assertFalse(shouldStartVpnChat(a, other, false, true, a, false))
            assertFalse(shouldStartVpnChat(a, a, false, false, other, false))
        }
        assertFalse(shouldStartVpnChat(a, a, true, true, a, false))
        assertFalse(shouldStartVpnChat(a, a, false, true, a, true))
        assertFalse(shouldStartVpnChat(null, null, false, true, null, false))
    }

    @Test
    fun badgeTextNamesTheRoute() {
        assertEquals(
            listOf(R.string.connection_setup_badge_connected, R.string.connection_setup_badge_route_onion),
            connectionBadgeLabels(ConnectionPhase.CONNECTED, false, ConnectionRoute.ONION),
        )
        assertEquals(
            listOf(R.string.connection_setup_badge_connected, R.string.connection_setup_badge_route_direct),
            connectionBadgeLabels(ConnectionPhase.CONNECTED, false, ConnectionRoute.DIRECT),
        )
        assertEquals(
            listOf(R.string.connection_setup_badge_connecting, R.string.connection_setup_badge_route_onion),
            connectionBadgeLabels(ConnectionPhase.CONNECTING, false, ConnectionRoute.ONION),
        )
        assertEquals(
            listOf(R.string.connection_setup_badge_connected),
            connectionBadgeLabels(ConnectionPhase.CONNECTED, false, null),
        )
        assertEquals(
            listOf(R.string.connection_setup_badge_stopping),
            connectionBadgeLabels(ConnectionPhase.CONNECTED, true, ConnectionRoute.ONION),
        )
        assertEquals(
            listOf(R.string.connection_setup_badge_failed),
            connectionBadgeLabels(ConnectionPhase.FAILED, false, ConnectionRoute.ONION),
        )
    }

    @Test
    fun torProgressTextDescribesBootstrap() {
        assertNull(torProgress(null, ConnectionPhase.CONNECTING, ConnectionRoute.ONION))
        assertEquals(
            TorProgress(R.string.connection_setup_tor_blocked, listOf("no network")),
            torProgress(tor(blocked = "no network"), ConnectionPhase.CONNECTING, ConnectionRoute.ONION),
        )
        assertEquals(
            TorProgress(R.string.connection_setup_tor_starting, listOf(45, "loading directory")),
            torProgress(tor(), ConnectionPhase.CONNECTING, ConnectionRoute.ONION),
        )
        assertEquals(
            TorProgress(R.string.connection_setup_tor_ready),
            torProgress(tor(100U, true), ConnectionPhase.CONNECTING, ConnectionRoute.ONION),
        )
        assertNull(torProgress(tor(100U, true), ConnectionPhase.CONNECTED, ConnectionRoute.ONION))
    }

    @Test
    fun missingOrMalformedScopedPreferenceNeverChoosesDirectOrAuto() {
        assertEquals(RoutePreference.ONION, storedProfileRoute(null))
        assertEquals(RoutePreference.ONION, storedProfileRoute("garbled"))
        assertEquals(RoutePreference.ONION, storedProfileRoute("direct"))
        assertEquals(RoutePreference.DIRECT, storedProfileRoute("DIRECT"))
        assertEquals(RoutePreference.AUTO, storedProfileRoute("AUTO"))
    }

    @Test
    fun statusHubVerificationAppliesOnlyToTheExactCurrentOnionConnection() {
        val hub = OwnerStatusHubPin(nodeId = "status-hub", publicKeyHex = "02".repeat(1952), onion = "hub.onion:443")
        val saved = profile(vector).copy(ownerStatusHub = hub)
        val verified = OwnerStatusHubVerification(saved, generation = 4L, resetEpoch = 8L)
        val connected = WorkspaceState(
            profile = saved,
            generation = 4L,
            sessionResetEpoch = 8L,
            phase = ConnectionPhase.CONNECTED,
            activeRoute = ConnectionRoute.ONION,
            ownerStatusHubVerification = verified,
        )
        assertTrue(verified.currentFor(connected))
        assertFalse(verified.currentFor(connected.copy(profile = saved.copy(ownerStatusHub = null))))
        assertFalse(verified.currentFor(connected.copy(profile = saved.copy(ownerStatusHub = hub.copy(publicKeyHex = "new")))))
        assertFalse(verified.currentFor(connected.copy(profile = saved.copy(onion = "replacement.onion:443"))))
        assertFalse(verified.currentFor(connected.copy(sessionResetEpoch = 9L)))
        assertFalse(verified.currentFor(connected.copy(generation = 5L)))
        assertFalse(verified.currentFor(connected.copy(phase = ConnectionPhase.RECONNECTING)))
        assertNull(connected.routeStatus(ConnectionRoute.DIRECT, null).ownerStatusHubVerification)
        assertNull(connected.connectionStatus(ConnectionPhase.RECONNECTING, null, false, null).ownerStatusHubVerification)
        assertNull(connected.clearSessions().ownerStatusHubVerification)
    }

    @Test
    fun settingsExplainHowToReachTheStatusCheckWithoutStartingARoute() {
        val saved = profile(vector).copy(
            ownerStatusHub = OwnerStatusHubPin(
                nodeId = "status-hub", publicKeyHex = "02".repeat(1952), onion = "hub.onion:443",
            ),
        )
        val connected = WorkspaceState(profile = saved, phase = ConnectionPhase.CONNECTED, activeRoute = ConnectionRoute.ONION)
        assertEquals(R.string.harw_route_status_hub_check_chat, ownerStatusHubInstruction(connected))
        for (unavailable in listOf(
            connected.copy(activeRoute = ConnectionRoute.DIRECT),
            connected.copy(phase = ConnectionPhase.RECONNECTING),
            connected.copy(stopping = true),
            connected.copy(local = true),
        )) {
            assertEquals(R.string.harw_route_status_hub_needs_onion, ownerStatusHubInstruction(unavailable))
        }
    }

    @Test
    fun aLateStatusReplyRequiresTheSameSelectedChatAndOnlineWindow() {
        val saved = profile(vector).copy(
            ownerStatusHub = OwnerStatusHubPin(
                nodeId = "status-hub", publicKeyHex = "02".repeat(1952), onion = "hub.onion:443",
            ),
        )
        fun targetFor(visit: String?) = OwnerStatusTarget(
            saved, generation = 4L, resetEpoch = 8L, deviceNodeId = "phone", sessionId = "session-a",
            attachmentVisit = visit,
        )
        val chat = SessionSnapshot(
            approvalVisit = "attachment-1", sessionId = "session-a", head = null, online = true,
            canSubmit = true, canApprove = false, canInterrupt = false, runningTurnId = null,
            lastTurnInterrupted = false, turnContext = null, transcript = emptyList(),
            liveText = "", liveReasoning = "", approvals = emptyList(), lastFailure = null,
            lastSyncMillis = null, detail = null, agents = emptyList(), jobs = emptyList(),
            reasoning = emptyList(), finished = emptyList(),
        )
        val connected = WorkspaceState(
            profile = saved, phase = ConnectionPhase.CONNECTED, activeRoute = ConnectionRoute.ONION,
            generation = 4L, sessionResetEpoch = 8L, deviceNodeId = "phone",
            windows = mapOf("session-a" to WindowState(chat, 4L)),
        )
        val target = targetFor(chat.approvalVisit)
        val verification = target.verificationFor(connected, stillSelected = true)
        assertTrue(verification?.currentFor(connected) == true)
        // The same chat can reattach without a new connection generation or a visible offline frame.
        for (visit in listOf("attachment-2", null)) {
            val next = connected.copy(windows = mapOf("session-a" to WindowState(chat.copy(approvalVisit = visit), 4L)))
            assertFalse(target.currentFor(next))
            assertNull(target.verificationFor(next, stillSelected = true))
            // The token is only compared for freshness. Native Observe checks still decide availability.
            assertTrue(targetFor(visit).currentFor(next))
        }
        // The previous window can remain attached after selecting another chat.
        assertNull(target.verificationFor(connected, stillSelected = false))
        for (changed in listOf(
            connected.copy(windows = emptyMap()),
            connected.copy(windows = mapOf("session-a" to WindowState(chat.copy(sessionId = "session-b"), 4L))),
            connected.copy(windows = mapOf("session-a" to WindowState(chat.copy(online = false), 4L))),
            connected.copy(windows = mapOf("session-a" to WindowState(chat, 3L))),
            connected.copy(deviceNodeId = "replacement"),
            connected.copy(activeRoute = ConnectionRoute.DIRECT),
            connected.copy(profile = saved.copy(ownerStatusHub = saved.ownerStatusHub?.copy(onion = "replacement.onion:443"))),
        )) {
            assertNull(target.verificationFor(changed, stillSelected = true))
        }
    }

    @Test
    fun consentKeyBindsBothLocatorsAndPinnedIdentityButNotLabel() {
        val saved = profile(vector)
        val key = saved.routePreferenceKey()
        assertEquals(key, saved.copy(label = "Renamed").routePreferenceKey())
        assertNotEquals(key, saved.copy(endpoint = "").routePreferenceKey())
        assertNotEquals(key, saved.copy(onion = null).routePreferenceKey())
        assertNotEquals(key, saved.copy(serverNodeId = "node-b").routePreferenceKey())
        assertNotEquals(key, saved.copy(serverPublicKeyHex = "02".repeat(1952)).routePreferenceKey())
    }
}
