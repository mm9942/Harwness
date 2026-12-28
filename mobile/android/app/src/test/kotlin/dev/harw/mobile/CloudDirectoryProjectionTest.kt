package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class CloudDirectoryProjectionTest {
    private val observed = CloudDirectoryStamp(7, 100_000, 1_000_000)
    @Test fun sameBootWithinHourIsFresh() {
        assertTrue(observed.isFreshAt(CloudDirectoryStamp(7, 3_699_999, 4_599_999), 60))
    }
    @Test fun exactExpiryAndDisabledAreNotFresh() {
        assertFalse(observed.isFreshAt(CloudDirectoryStamp(7, 3_700_000, 4_600_000), 60))
        assertFalse(observed.isFreshAt(observed, 0))
    }
    @Test fun wrongBootAndClockRollbackFailClosed() {
        assertFalse(observed.isFreshAt(CloudDirectoryStamp(8, 100_000, 1_000_000), 60))
        assertFalse(observed.isFreshAt(CloudDirectoryStamp(7, 100_001, 999_999), 60))
        assertFalse(observed.isFreshAt(CloudDirectoryStamp(7, 99_999, 1_000_001), 60))
    }
    private val scope = "a".repeat(64)
    private val key = javax.crypto.spec.SecretKeySpec(ByteArray(32) { it.toByte() }, "AES")
    private fun slice(stamp: CloudDirectoryStamp = observed, complete: Boolean = false) =
        CloudDirectorySlice(stamp, complete, listOf(CloudDirectoryLabel("Synthetic retained session", "Read only")))

    @Test fun encryptedEnvelopeRoundTripsAndUsesFreshIv() {
        val projection = CloudDirectoryProjection(scope, sessions = slice())
        val a = CloudDirectoryEnvelope.seal(projection, key)
        val b = CloudDirectoryEnvelope.seal(projection, key)
        assertFalse(a.contentEquals(b))
        assertEquals(projection, CloudDirectoryEnvelope.open(a, scope, key))
        assertFalse(a.toString(Charsets.ISO_8859_1).contains("Synthetic retained session"))
    }
    @Test fun wrongScopeWrongKeyAndTamperAreRejected() {
        val encrypted = CloudDirectoryEnvelope.seal(CloudDirectoryProjection(scope, sessions = slice()), key)
        assertTrue(runCatching { CloudDirectoryEnvelope.open(encrypted, "b".repeat(64), key) }.isFailure)
        val otherKey = javax.crypto.spec.SecretKeySpec(ByteArray(32) { 99 }, "AES")
        assertTrue(runCatching { CloudDirectoryEnvelope.open(encrypted, scope, otherKey) }.isFailure)
        encrypted[encrypted.lastIndex] = (encrypted.last().toInt() xor 1).toByte()
        assertTrue(runCatching { CloudDirectoryEnvelope.open(encrypted, scope, key) }.isFailure)
    }
    @Test fun sectionsExpireIndependentlyAndEmptyIsARealObservation() {
        val recent = CloudDirectoryStamp(7, 3_690_000, 4_590_000)
        val now = CloudDirectoryStamp(7, 3_700_000, 4_600_000)
        val original = CloudDirectoryProjection(scope, sessions = slice(), projects = slice())
        val empty = CloudDirectorySlice(recent, true, emptyList())
        val replaced = original.replace(CloudDirectorySection.Projects, empty)
        val visible = replaced.visibleAt(now, 60)!!
        assertNull(visible.sessions)
        assertEquals(empty, visible.projects)
    }
    @Test fun invalidLifetimeAndOversizeRowsAreRejected() {
        assertFalse(observed.isFreshAt(observed, 999))
        assertTrue(runCatching { CloudDirectorySlice(observed, true, List(101) { CloudDirectoryLabel("x") }) }.isFailure)
        assertTrue(runCatching { CloudDirectoryEnvelope.open(ByteArray(CloudDirectoryEnvelope.MaxBytes + 1), scope, key) }.isFailure)
    }
    @Test fun extendingRetentionCannotReviveAnAlreadyExpiredObservation() {
        val old = CloudDirectoryProjection(scope, sessions = slice())
        val expired = CloudDirectoryStamp(7, 3_700_000, 4_600_000)
        assertNull(old.visibleAt(expired, 360))
        val before = CloudDirectoryStamp(7, 999_999, 1_899_999)
        assertNotNull(old.visibleAt(before, 60))
        assertNotNull(old.visibleAt(before, 15))
        assertNull(old.visibleAt(CloudDirectoryStamp(7, 1_000_000, 1_900_000), 15))
    }
}
