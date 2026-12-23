package dev.harw.mobile

import java.io.ByteArrayOutputStream
import java.io.DataOutputStream
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome

class DodLiveAlertsTest {
    private val source = DodSourceScope("pinned-source", "enrolled-device")
    private val scope = DodCheckpointScope("profile", source)

    @Test
    fun policiesSurviveRestartButNeverFollowAChangedPinDeviceOrProfile() {
        val kind = DodNotificationKind.Enforcement
        val changed = DodAlertPolicy().withEnabled(kind, false)
        val saved = DodAlertPolicies().replace(scope, changed).encode()
        val restored = DodAlertPolicies.decode(saved)
        assertEquals(changed, restored.get(scope))
        assertFalse(restored.get(scope).allows(kind))
        assertTrue(restored.get(scope).allows(DodNotificationKind.Question))
        assertTrue(restored.get(scope.copy(source = source.copy(profile = "another-pin"))).allows(kind))
        assertTrue(restored.get(scope.copy(source = source.copy(device = "another-device"))).allows(kind))
        assertTrue(restored.get(scope.copy(profileId = "another-profile")).allows(kind))
        assertFalse("pinned-source" in saved.decodeToString())
        assertThrows(IllegalArgumentException::class.java) { DodAlertPolicies.decode(saved + 0.toByte()) }
        assertThrows(IllegalArgumentException::class.java) { DodAlertPolicy(setOf(-1)) }
    }

    @Test
    fun baselineNeverAlertsButLaterOutcomesAndFreshRowsAreIndependentOfModelTriage() {
        val original = MobileDodDefenseAuditRow("ab".repeat(32), 20L,
            MobileDodDefenseAction.FREEZE, MobileDodDefenseOutcome.UNRESOLVED)
        val baseline = MobileDodDefenseAudit(22L, false, listOf(original))
        val tracker = DodDefenseTracker()
        assertNull(tracker.update(baseline))
        val saved = DodNotificationCheckpoints().record(scope,
            DodReconnectCheckpoint(null, null, tracker.checkpoint)).encode()
        assertFalse(original.recordDigest in saved.decodeToString())
        val restarted = DodDefenseTracker(DodNotificationCheckpoints.decode(saved).get(scope)?.defense)
        assertNull(restarted.update(baseline))
        assertNull(restarted.update(null))
        val resolved = original.copy(outcome = MobileDodDefenseOutcome.OBSERVED_FROZEN)
        val update = baseline.copy(writtenUnix = 25L, rows = listOf(resolved))
        assertEquals(resolved, restarted.update(update))
        assertEquals(resolved, restarted.active)
        assertNull(restarted.update(update))
        assertNull(restarted.update(baseline))
        assertNull(restarted.active)
        assertNull(restarted.update(update))
        val denied = original.copy(recordDigest = "cd".repeat(32), outcome = MobileDodDefenseOutcome.DENIED)
        assertEquals(denied, restarted.update(update.copy(writtenUnix = 26L, rows = listOf(denied, resolved))))
        assertNull(restarted.update(update.copy(writtenUnix = 27L, rows = emptyList())))
        assertNull(restarted.active)
    }

    @Test
    fun beta78RetainsMultipleFindingAndJournalPositionsAcrossTheFirstWrite() {
        val empty = scope.copy(profileId = "other")
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use {
            it.writeInt(1)
            it.writeInt(2)
            it.writeUTF(scope.key())
            it.writeBoolean(true)
            it.writeBoolean(true)
            it.writeUTF("producer")
            it.writeLong(-2L)
            it.writeBoolean(true)
            it.writeUTF("dispatch")
            it.writeLong(11L)
            it.writeUTF(empty.key())
            it.writeBoolean(true)
            it.writeBoolean(false)
            it.writeBoolean(false)
        }
        val loaded = DodNotificationCheckpoints.decode(bytes.toByteArray())
        val original = checkNotNull(loaded.get(scope))
        assertEquals("producer", original.finding?.position?.instance)
        assertEquals(ULong.MAX_VALUE - 1uL, original.finding?.position?.sequence)
        assertEquals(DodJournalPosition("dispatch", 11uL), original.journal)
        assertNull(original.defense)
        val current = DodNotificationCheckpoints.decode(loaded.encode())
        assertEquals(original, current.get(scope))
        assertEquals(DodFindingCheckpoint(null), current.get(empty)?.finding)
        assertNull(current.get(empty)?.journal)
        assertNull(current.get(empty)?.defense)
        assertNull(current.get(scope.copy(source = source.copy(device = "re-enrolled"))))
    }

    @Test
    fun oldEncryptedCheckpointPreservesTheOriginalJournalWithoutInventingDefenseHistory() {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use {
            it.writeInt(1)
            it.writeInt(1)
            it.writeUTF(scope.key())
            it.writeBoolean(false)
            it.writeBoolean(true)
            it.writeUTF("epoch")
            it.writeLong(9L)
        }
        val value = requireNotNull(DodNotificationCheckpoints.decode(bytes.toByteArray()).get(scope))
        assertEquals(DodJournalPosition("epoch", 9uL), value.journal)
        assertNull(value.defense)
    }

    @Test
    fun liveSamplesExpireIndependentlyAndIncludeTransitTime() {
        assertEquals(1L, dodSampleRemaining(100, 70, 0))
        assertEquals(0L, dodSampleRemaining(100, 70, 1))
        assertEquals(0L, dodSampleRemaining(100, 75, 5_001))
        assertEquals(20_000L, dodSampleRemaining(100, 95, 5_001))
        assertEquals(0L, dodSampleRemaining(100, null, 0))
        assertEquals(0L, dodSampleRemaining(100, 101, 0))
        assertEquals(0L, dodSampleRemaining(100, 100, -1))
        assertEquals(0L, dodSampleRemaining(Long.MAX_VALUE, 0, 0))
        assertEquals(0L, dodSampleRemaining(100, 89, 0, 10, 112))
        assertEquals(1_000L, dodSampleRemaining(100, 98, 1_000, 10, 102))
        assertEquals(0L, dodSampleRemaining(100, 98, 2_000, 10, 102))
        assertEquals(0L, dodSampleRemaining(100, 98, 0, 10, 100))
    }
}
