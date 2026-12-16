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
        assertArrayEquals(document, PersonalUiaRecoveryEnvelope.decode(encoded, owner)?.native)
        assertNull(PersonalUiaRecoveryEnvelope.decode(encoded, owner.copy(profileId = "other-profile")))
        assertNull(PersonalUiaRecoveryEnvelope.decode(encoded, owner.copy(device = "other-device")))
        assertThrows(IllegalArgumentException::class.java) { PersonalUiaRecoveryEnvelope.decode(encoded + 0.toByte(), owner) }
        assertThrows(IllegalArgumentException::class.java) { PersonalUiaRecoveryEnvelope.encode(owner, ByteArray(8193)) }
    }

    @Test
    fun cycleCheckpointIsBoundedAndNeverReplacesTheNativeReceipt() = runBlocking {
        val native = byteArrayOf(1, 2)
        val cycle = byteArrayOf(3, 4)
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        assertEquals(
            PersonalUiaRecoveryWrite.Recorded,
            store.replace(owner, native.copyOf(), store.next(), cycle = cycle),
        )
        val restarted = PersonalUiaRecoveryStore(disk, Mutex())
        val saved = requireNotNull(restarted.read(owner, restarted.current()))
        assertArrayEquals(native, saved.native)
        assertArrayEquals(cycle, saved.cycle)
        saved.clear()
        assertArrayEquals(ByteArray(2), saved.native)
        assertArrayEquals(ByteArray(2), saved.cycle)
        assertNull(restarted.read(owner.copy(device = "new"), restarted.current()))
        assertNull(restarted.read(owner.copy(profileId = "other"), restarted.current()))
        assertFalse(restarted.canReplaceUnopened(owner, restarted.current()) { true })
        assertEquals(
            PersonalUiaRecoveryWrite.Unchanged,
            restarted.replace(owner, native.copyOf(), restarted.next(), protectUnopened = true) { true },
        )
        val encoded = requireNotNull(disk.readPersonalUiaRecovery())
        assertThrows(IllegalArgumentException::class.java) {
            PersonalUiaRecoveryEnvelope.decode(encoded.copyOf(encoded.size - 1), owner)
        }
        assertThrows(IllegalArgumentException::class.java) {
            PersonalUiaRecoveryEnvelope.decode(encoded + 0.toByte(), owner)
        }
        for (invalid in listOf(ByteArray(0), ByteArray(8193))) {
            assertThrows(IllegalArgumentException::class.java) { PersonalUiaRecoveryEnvelope.encode(owner, native, invalid) }
        }
        disk.failWrite = true
        assertEquals(
            PersonalUiaRecoveryWrite.Unchanged,
            restarted.replace(owner, native.copyOf(), restarted.next(), cycle = byteArrayOf(9)),
        )
        assertArrayEquals(encoded, disk.readPersonalUiaRecovery())
    }

    @Test
    fun discardingALaterMessageKeepsTheCycleAcrossRestartWithoutDeletingTheCheckpoint() = runBlocking {
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        val pending = byteArrayOf(1, 2)
        val selection = byteArrayOf(1)
        val cycle = byteArrayOf(3, 4)
        assertEquals(
            PersonalUiaRecoveryWrite.Recorded,
            store.replace(owner, pending.copyOf(), store.next(), cycle = cycle),
        )
        suspend fun discard() = store.discardReceipt(keepCycle = true) { ticket ->
            store.replace(owner, selection.copyOf(), ticket, preserveOnFailure = true, cycle = cycle)
        }
        disk.failWrite = true
        assertFalse(discard())
        val unchanged = requireNotNull(store.read(owner, store.current()))
        assertArrayEquals(pending, unchanged.native)
        assertArrayEquals(cycle, unchanged.cycle)
        disk.failWrite = false
        assertTrue(discard())
        assertEquals(0, disk.clears)
        val restarted = PersonalUiaRecoveryStore(disk, Mutex())
        val saved = requireNotNull(restarted.read(owner, restarted.current()))
        assertArrayEquals(selection, saved.native)
        assertArrayEquals(cycle, saved.cycle)
        assertFalse(restarted.canReplaceUnopened(owner, restarted.current()) { true })
        assertNull(restarted.read(owner.copy(device = "other"), restarted.current()))
    }

    @Test
    fun receiptDiscardRejectsSupersededResealAndOnlyClearsAnUnprotectedMessage() = runBlocking {
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        val cycle = byteArrayOf(3)
        assertFalse(store.discardReceipt(keepCycle = true) { ticket ->
            store.replace(owner, byteArrayOf(1), ticket, cycle = cycle).also { store.next() }
        })
        assertArrayEquals(cycle, store.read(owner, store.current())?.cycle)
        assertEquals(0, disk.clears)
        assertEquals(PersonalUiaRecoveryWrite.Recorded, store.replace(owner, byteArrayOf(2), store.next()))
        assertTrue(store.discardReceipt(keepCycle = false) { error("no cycle") })
        assertEquals(1, disk.clears)
        assertFalse(store.available())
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
    fun coldWriteWithoutInspectionCannotReplaceAnUnopenedRecoveryRecord() = runBlocking {
        val disk = MemoryDisk()
        val firstProcess = PersonalUiaRecoveryStore(disk, Mutex())
        val previous = byteArrayOf(5, 6)
        assertEquals(PersonalUiaRecoveryWrite.Recorded, firstProcess.replace(owner, previous.copyOf(), firstProcess.next()))
        val restarted = PersonalUiaRecoveryStore(disk, Mutex())
        val incoming = byteArrayOf(9)
        val attempt = restarted.next()
        assertEquals(PersonalUiaRecoveryWrite.Unchanged, restarted.replace(owner, incoming, attempt, protectUnopened = true))
        assertArrayEquals(byteArrayOf(0), incoming)
        assertArrayEquals(previous, restarted.read(owner, attempt)?.native)
        assertTrue(restarted.clear(restarted.next()))
        assertEquals(PersonalUiaRecoveryWrite.Recorded, restarted.replace(owner, byteArrayOf(9), restarted.next(), protectUnopened = true))
    }

    @Test
    fun coldPickerCanReplaceAnOwnedSelectionWithoutOpeningIt() = runBlocking {
        val disk = MemoryDisk()
        val original = byteArrayOf(3, 5)
        disk.writePersonalUiaRecovery(PersonalUiaRecoveryEnvelope.encode(owner, original))
        val restarted = PersonalUiaRecoveryStore(disk, Mutex())
        var inspected: ByteArray? = null
        val inspect: (ByteArray) -> Boolean = {
            inspected = it
            it.contentEquals(original)
        }
        assertTrue(restarted.canReplaceUnopened(owner, restarted.current(), inspect))
        assertArrayEquals(ByteArray(2), inspected)
        val ticket = restarted.next()
        val incoming = byteArrayOf(9)
        assertEquals(
            PersonalUiaRecoveryWrite.Recorded,
            restarted.replace(owner, incoming, ticket, protectUnopened = true, selectionOnly = inspect),
        )
        assertArrayEquals(ByteArray(2), inspected)
        assertArrayEquals(ByteArray(1), incoming)
        assertArrayEquals(byteArrayOf(9), restarted.read(owner, ticket)?.native)
    }

    @Test
    fun pendingOrUnreadableRecoveryArrivingAfterPickerApprovalIsNeverOverwritten() = runBlocking {
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        val original = byteArrayOf(1)
        val inspect: (ByteArray) -> Boolean = { bytes ->
            check(bytes.first() != 3.toByte())
            bytes.contentEquals(original)
        }
        val protectedRecords = listOf(
            PersonalUiaRecoveryEnvelope.encode(owner, byteArrayOf(2)),
            PersonalUiaRecoveryEnvelope.encode(owner, byteArrayOf(3)),
            PersonalUiaRecoveryEnvelope.encode(owner.copy(device = "other"), original),
            byteArrayOf(1),
        )
        for (record in protectedRecords) {
            disk.writePersonalUiaRecovery(PersonalUiaRecoveryEnvelope.encode(owner, original))
            assertTrue(store.canReplaceUnopened(owner, store.current(), inspect))
            disk.writePersonalUiaRecovery(record)
            assertFalse(store.canReplaceUnopened(owner, store.current(), inspect))
            val incoming = byteArrayOf(4)
            assertEquals(
                PersonalUiaRecoveryWrite.Unchanged,
                store.replace(owner, incoming, store.next(), protectUnopened = true, selectionOnly = inspect),
            )
            assertArrayEquals(ByteArray(1), incoming)
            assertArrayEquals(record, disk.readPersonalUiaRecovery())
        }
    }

    @Test
    fun staleTicketOrFailedSaveLeavesTheColdSelectionIntact() = runBlocking {
        val disk = MemoryDisk()
        val store = PersonalUiaRecoveryStore(disk, Mutex())
        val original = PersonalUiaRecoveryEnvelope.encode(owner, byteArrayOf(1))
        disk.writePersonalUiaRecovery(original)
        suspend fun replace(bytes: ByteArray?, inspect: (ByteArray) -> Boolean) =
            store.replace(owner, bytes, store.next(), protectUnopened = true, selectionOnly = inspect)
        val stale = replace(byteArrayOf(2)) {
            store.next()
            true
        }
        assertEquals(PersonalUiaRecoveryWrite.Unchanged, stale)
        assertArrayEquals(original, disk.readPersonalUiaRecovery())
        assertEquals(PersonalUiaRecoveryWrite.Unchanged, replace(null) { true })
        assertArrayEquals(original, disk.readPersonalUiaRecovery())
        disk.failWrite = true
        assertEquals(PersonalUiaRecoveryWrite.Unchanged, replace(byteArrayOf(2)) { true })
        assertArrayEquals(original, disk.readPersonalUiaRecovery())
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
        assertArrayEquals(original, store.read(owner, ticket)?.native)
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
        var clears = 0

        override fun hasPendingReset() = reset
        override fun hasPersonalUiaRecovery() = document != null
        override fun readPersonalUiaRecovery() = document?.copyOf()
        override fun writePersonalUiaRecovery(plain: ByteArray) {
            check(!failWrite)
            document = plain.copyOf()
        }
        override fun clearPersonalUiaRecovery() {
            clears++
            document = null
        }
    }
}
