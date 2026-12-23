package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ConnectionRoute
import uniffi.harw_mobile_ffi.MobileDodWakeState
import uniffi.harw_mobile_ffi.ServerProfile

/** Local value tests only. No Firebase initialization, credentials or sends. */
class DodWakeConsentTest {
    private val key = DodCheckpointScope("profile", DodSourceScope("pinned", "device")).key()
    private val authority = "ef".repeat(32)
    private val offer = MobileDodWakeState(authority, 0uL, null)
    private val reply = MobileDodWakeState(authority, 1uL, 86_500L)
    private val grant = checkNotNull(DodWakeGrant.accepted(key, offer, reply, 100L))
    private val hint = "ab".repeat(32)
    private val payload = mapOf("type" to "dod_wake", "version" to "1", "hint" to hint)

    @Test
    fun onlyTheSamePinnedActiveLinkAndProfileVisitCanUseAConsentPrompt() {
        val profile = ServerProfile(1u, "Node", "127.0.0.1:7410", "node", "abcd", onion = "test.onion")
        val row = SavedSessionProfile("profile", "{}")
        val active = WorkspaceState(
            profile = profile, profileCatalog = SessionProfileCatalog(listOf(row), row.id),
            deviceNodeId = "phone", generation = 7L, dodLinkGeneration = 35uL, setupPending = false,
            phase = ConnectionPhase.CONNECTED, activeRoute = ConnectionRoute.ONION,
        )
        val visit = checkNotNull(DodWakeVisit.of(active))
        for (invalid in listOf(
            active.copy(generation = null), active.copy(dodLinkGeneration = null),
            active.copy(profileCatalog = SessionProfileCatalog()), active.copy(profile = profile.copy(onion = null)),
            active.copy(deviceNodeId = null), active.copy(activeRoute = null), active.copy(local = true),
            active.copy(setupPending = true), active.copy(stopping = true), active.copy(forgetting = true),
            active.copy(phase = ConnectionPhase.DISCONNECTED), active.copy(phase = ConnectionPhase.REVOKED),
        )) assertNull(DodWakeVisit.of(invalid))
        for (changed in listOf(
            active.copy(generation = 8L), active.copy(dodLinkGeneration = 36uL), active.copy(sessionResetEpoch = 1L),
            active.copy(deviceNodeId = "other"), active.copy(profile = profile.copy(serverPublicKeyHex = "efab")),
        )) assertNotEquals(visit, DodWakeVisit.of(changed))
    }

    @Test
    fun onlyADataOnlyDeviceMessageFromTheConfiguredSenderIsAdmitted() {
        fun read(data: Map<String, String>, from: String? = "123", visible: Boolean = false) =
            dodWakeHint(data, from, "123", visible)
        assertEquals(hint, read(payload))
        assertNull(read(payload, "/topics/updates"))
        assertNull(read(payload, "456"))
        assertNull(read(payload, null))
        assertNull(read(payload, visible = true))
        assertNull(read(payload + ("node" to "untrusted")))
        assertNull(read(payload + ("url" to "harw://open")))
        assertNull(read(payload + ("type" to "update")))
        assertNull(read(payload + ("version" to "2")))
        for (field in payload.keys) assertNull(read(payload - field))
        for (bad in listOf("", hint.dropLast(1), hint + "0", hint.uppercase(), hint + "\n", "z".repeat(64))) {
            assertNull(read(payload + ("hint" to bad)))
        }
    }

    @Test
    fun explicitConsentCannotTransferToAnotherScopeRevisionGrantOrLongerLease() {
        assertTrue(grant.matches(key, reply, 100L))
        assertFalse(grant.matches(key, reply, 99L))
        assertFalse(grant.matches(key, reply, 86_500L))
        assertFalse(grant.matches(key, reply.copy(revision = 2uL), 101L))
        assertFalse(grant.matches(key, reply.copy(authority = hint), 101L))
        assertFalse(grant.matches(key, reply.copy(expiresUnix = null), 101L))
        val rotated = reply.copy(revision = 2uL)
        val accepted = checkNotNull(DodWakeGrant.accepted(key, reply, rotated, 101L, grant))
        assertEquals(grant.issued, accepted.issued)
        assertEquals(grant.expires, accepted.expires)
        assertNull(DodWakeGrant.accepted(key, reply, rotated.copy(expiresUnix = 86_501L), 101L, grant))
        assertNull(DodWakeGrant.accepted(key, reply, rotated.copy(authority = hint), 101L, grant))
        assertNull(DodWakeGrant.accepted(key, reply, rotated, 86_500L, grant))
        assertNull(DodWakeGrant.accepted(key, reply, reply, 101L, grant))
        assertNull(DodWakeGrant.accepted(key, offer, rotated, 100L))
        assertNull(DodWakeGrant.accepted(key, offer, reply.copy(expiresUnix = 86_501L), 100L))
        for (changed in listOf(
            DodCheckpointScope("other", DodSourceScope("pinned", "device")),
            DodCheckpointScope("profile", DodSourceScope("other-pin", "device")),
            DodCheckpointScope("profile", DodSourceScope("pinned", "re-enrolled")),
        )) {
            assertNull(DodWakeGrant.accepted(changed.key(), reply, rotated, 101L, grant))
        }
    }

    @Test
    fun rateLimitDeduplicationAndOneShotRouteSurviveProcessDeath() {
        val first = checkNotNull(DodWakeConsent(grant).receive(hint, 100L))
        val bytes = first.encode()
        assertFalse(hint in bytes.decodeToString())
        val restart = DodWakeConsent.decode(bytes)
        assertEquals(first, restart)
        assertNull(restart.receive(hint, 500L))
        assertNull(restart.receive("01".repeat(32), 159L))
        assertNull(restart.receive("01".repeat(32), 86_500L))
        val nonce = dodWakeLink(checkNotNull(first.notice))
        assertFalse(hint in nonce)
        assertNull(restart.consume(hint, 100L))
        assertNull(restart.consume(nonce + "?answer=yes", 100L))
        assertNull(restart.consume(nonce, 86_500L))
        val consumed = checkNotNull(restart.consume(nonce, 150L))
        assertNull(DodWakeConsent.decode(consumed.encode()).consume(nonce, 150L))
        val second = checkNotNull(restart.receive("01".repeat(32), 160L))
        assertNotEquals(first.notice, second.notice)
        assertNull(second.consume(nonce, 160L))
        val rotating = consumed.copy(rotate = true)
        assertNull(rotating.receive("02".repeat(32), 200L))
        assertNull(rotating.consume(nonce, 200L))
    }

    @Test
    fun boundedStateAndTokenValidationFailClosed() {
        var saved = DodWakeConsent(grant)
        repeat(128) { i ->
            saved = checkNotNull(saved.receive(i.toString(16).padStart(64, '0'), 100L + i * 60L))
        }
        assertEquals(64, saved.seen.size)
        val bytes = saved.encode()
        assertTrue(bytes.size <= MaxDodWakeBytes)
        assertEquals(saved, DodWakeConsent.decode(bytes))
        assertThrows(IllegalArgumentException::class.java) { DodWakeConsent.decode(bytes + 0.toByte()) }
        assertThrows(IllegalArgumentException::class.java) { DodWakeConsent.decode(ByteArray(MaxDodWakeBytes + 1)) }
        assertTrue(validDodWakeToken("A0._-:".repeat(6)))
        assertTrue(validDodWakeToken("f".repeat(4096)))
        for (bad in listOf("x".repeat(31), "x".repeat(4097), hint + "\n", " " + hint, hint + "/", hint + "ü")) {
            assertFalse(validDodWakeToken(bad))
        }
    }
}
