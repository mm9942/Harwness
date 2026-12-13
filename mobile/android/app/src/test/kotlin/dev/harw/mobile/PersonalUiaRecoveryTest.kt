package dev.harw.mobile

import kotlinx.coroutines.runBlocking
import kotlinx.coroutines.sync.Mutex
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ConnectionPhase
import uniffi.harw_mobile_ffi.ServerProfile

class PersonalUiaRecoveryTest {
    private val owner = PersonalUiaRecoveryOwner("saved-profile", "enrolled-device")
    private val profile = ServerProfile(version = 1u, label = "Gateway", serverNodeId = "owner", serverPublicKeyHex = "pin")

    @Test
    fun matchingProfileAndDeviceAreRequiredToUnwrapTheOpaquePayload() {
        val document = byteArrayOf(1, 2, 3)
        val encoded = PersonalUiaRecoveryEnvelope.encode(owner, document)
        assertArrayEquals(document, PersonalUiaRecoveryEnvelope.decode(encoded, owner))
        assertNull(PersonalUiaRecoveryEnvelope.decode(encoded, owner.copy(profileId = "other-profile")))
        assertNull(PersonalUiaRecoveryEnvelope.decode(encoded, owner.copy(device = "other-device")))
        assertThrows(IllegalArgumentException::class.java) { PersonalUiaRecoveryEnvelope.decode(encoded + 0.toByte(), owner) }
        assertThrows(IllegalArgumentException::class.java) { PersonalUiaRecoveryEnvelope.encode(owner, ByteArray(8193)) }
    }

    @Test
    fun generationChangeKeepsARecordButProfileDeviceAndRevocationFenceIt() {
        val current = WorkspaceState(profile = profile, deviceNodeId = owner.device, generation = 9L)
        assertFalse(current.invalidatesPersonalUiaRecovery(current.copy(generation = 10L)))
        assertTrue(current.invalidatesPersonalUiaRecovery(current.copy(profile = profile.copy(serverPublicKeyHex = "new-pin"))))
        assertTrue(current.invalidatesPersonalUiaRecovery(current.copy(deviceNodeId = "other")))
        assertTrue(current.invalidatesPersonalUiaRecovery(current.copy(sessionResetEpoch = 1L)))
        assertTrue(current.invalidatesPersonalUiaRecovery(current.copy(phase = ConnectionPhase.REVOKED)))
    }

    @Test
    fun purgeStopsAnOldWriteAndResetRefusesReading() = runBlocking {
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        val first = store.next()
        assertEquals(PersonalUiaRecoveryWrite.Recorded, store.replace(owner, byteArrayOf(1), first))
        disk.reset = true
        assertNull(store.read(owner, first))
        disk.reset = false
        val purged = store.next()
        store.clear(purged)
        assertEquals(PersonalUiaRecoveryWrite.Unchanged, store.replace(owner, byteArrayOf(2), first))
        assertNull(store.read(owner, purged))
    }

    @Test
    fun unavailableKeystoreDoesNotThrowIntoSendAndRetiresTheOldRecord() = runBlocking {
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        assertEquals(PersonalUiaRecoveryWrite.Recorded, store.replace(owner, byteArrayOf(1), store.next()))
        disk.failWrite = true
        val document = byteArrayOf(2)
        assertEquals(PersonalUiaRecoveryWrite.Volatile, store.replace(owner, document, store.next()))
        assertArrayEquals(byteArrayOf(0), document)
        assertFalse(store.available())
    }

    @Test
    fun coldImportCannotReplaceAnUnopenedRecoveryRecord() = runBlocking {
        val disk = MemoryDisk()
        val firstProcess = PersonalUiaRecoveryStore(disk, Mutex())
        val previous = byteArrayOf(5, 6)
        assertEquals(PersonalUiaRecoveryWrite.Recorded, firstProcess.replace(owner, previous.copyOf(), firstProcess.next()))
        val restarted = PersonalUiaRecoveryStore(disk, Mutex())
        val incoming = byteArrayOf(9)
        val attempt = restarted.next()
        assertEquals(PersonalUiaRecoveryWrite.Unchanged, restarted.replace(owner, incoming, attempt, requireEmpty = true))
        assertArrayEquals(byteArrayOf(0), incoming)
        assertArrayEquals(previous, restarted.read(owner, attempt))
        assertTrue(restarted.clear(restarted.next()))
        assertEquals(PersonalUiaRecoveryWrite.Recorded, restarted.replace(owner, byteArrayOf(9), restarted.next(), requireEmpty = true))
    }

    @Test
    fun failedResealKeepsTheOriginalEncryptedRecordForAnotherLookup() = runBlocking {
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        val original = byteArrayOf(1, 2)
        assertEquals(PersonalUiaRecoveryWrite.Recorded, store.replace(owner, original.copyOf(), store.next()))
        disk.failWrite = true
        val ticket = store.next()
        val pending = byteArrayOf(3)
        assertEquals(PersonalUiaRecoveryWrite.Unchanged, store.replace(owner, pending, ticket, preserveOnFailure = true))
        assertArrayEquals(byteArrayOf(0), pending)
        assertArrayEquals(original, store.read(owner, ticket))
    }

    @Test
    fun unresolvedReceiptOnlyPermitsTheSameSelectionOrAnExplicitReauthorization() {
        val selected = Any()
        val other = Any()
        assertTrue(personalUiaSelectionKeepsReceipt(null, other, sameReference = false, reauthorized = false))
        assertTrue(personalUiaSelectionKeepsReceipt(selected, selected, sameReference = true, reauthorized = false))
        assertFalse(personalUiaSelectionKeepsReceipt(selected, selected, sameReference = false, reauthorized = false))
        assertTrue(personalUiaSelectionKeepsReceipt(selected, selected, sameReference = false, reauthorized = true))
        assertFalse(personalUiaSelectionKeepsReceipt(selected, other, sameReference = true, reauthorized = true))
    }

    private class MemoryDisk : PersonalUiaRecoveryDisk {
        private var document: ByteArray? = null
        var reset = false
        var failWrite = false

        override fun hasPendingReset() = reset
        override fun hasPersonalUiaRecovery() = document != null
        override fun readPersonalUiaRecovery() = document?.copyOf()
        override fun writePersonalUiaRecovery(plain: ByteArray) {
            check(!failWrite)
            document = plain.copyOf()
        }
        override fun clearPersonalUiaRecovery() { document = null }
    }
}
